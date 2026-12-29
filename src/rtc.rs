//! WebRTC fan-out: one str0m `Rtc` per viewer, all fed from the SAME encoded frames (D6).
//! Media goes P2P (DTLS-SRTP); nothing passes through a server (N7).

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::ops::Deref;
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use str0m::bwe::{Bitrate, BweKind};

use crate::media::encoder::{Layer, Track};

use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::media::h264::{SpsProfile, classify_sps_profile, parse_sps_profile, profile_level_id};

/// Floor reference for the encoder target ceiling; admission itself
/// refuses a viewer only when no available layer fits the budget.
pub const MIN_KBPS: u32 = 1500;
/// Cap queued video frames per peer (2 frames ≈ 33 ms at 60 fps) so latency never piles up.
const MAX_QUEUED_VIDEO: usize = 2;
/// Max unsent bytes / age in str0m's SendQueue before dropping inter-frames to stay low-latency.
const MAX_SEND_QUEUE_BYTES: usize = 180_000;
const MAX_SEND_QUEUE_AGE: Duration = Duration::from_millis(100);
/// UDP send/receive kernel buffer size for WebRTC sockets (prevents Windows 64 KB drops on IDR bursts).
const WEBRTC_UDP_BUF_BYTES: i32 = 512 * 1024;

/// Recycled incoming UDP packet buffer (zero heap allocations per datagram in steady state).
pub struct PacketBuf {
    buf: Vec<u8>,
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Deref for PacketBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf
    }
}

impl Drop for PacketBuf {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.buf);
        if buf.capacity() >= 2048
            && let Ok(mut p) = self.pool.lock()
            && p.len() < 64
        {
            buf.clear();
            p.push(buf);
        }
    }
}

/// Tunes a Windows UDP socket for low-latency high-throughput media:
/// 1. Expands `SO_SNDBUF`/`SO_RCVBUF` so IDR keyframes and multi-peer bursts never drop in the kernel.
/// 2. Disables `SIO_UDP_CONNRESET` so an ICMP Port Unreachable from one peer never aborts `recv_from`.
#[cfg(windows)]
pub(crate) fn tune_udp_socket(sock: &UdpSocket, buf_bytes: i32) {
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
        fn WSAIoctl(
            s: usize,
            dw_io_control_code: u32,
            lpv_in_buffer: *const u8,
            cb_in_buffer: u32,
            lpv_out_buffer: *mut u8,
            cb_out_buffer: u32,
            lpcb_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
            lp_completion_routine: *const std::ffi::c_void,
        ) -> i32;
    }
    const SOL_SOCKET: i32 = 0xffff;
    const SO_SNDBUF: i32 = 0x1001;
    const SO_RCVBUF: i32 = 0x1002;
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;

    let raw = sock.as_raw_socket() as usize;
    let disable: u32 = 0; // FALSE
    let mut returned: u32 = 0;
    unsafe {
        let _ = setsockopt(
            raw,
            SOL_SOCKET,
            SO_SNDBUF,
            (&buf_bytes as *const i32).cast(),
            std::mem::size_of::<i32>() as i32,
        );
        let _ = setsockopt(
            raw,
            SOL_SOCKET,
            SO_RCVBUF,
            (&buf_bytes as *const i32).cast(),
            std::mem::size_of::<i32>() as i32,
        );
        let _ = WSAIoctl(
            raw,
            SIO_UDP_CONNRESET,
            (&disable as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            std::ptr::null(),
        );
    }
}

/// Linux twin of the Windows tuning: enlarges `SO_SNDBUF`/`SO_RCVBUF` (the kernel clamps to
/// `net.core.wmem_max`/`rmem_max`, which is fine). There is no `SIO_UDP_CONNRESET` equivalent to
/// disable: Linux only reports ICMP errors on *connected* UDP sockets, and ours are unconnected,
/// so a peer's Port Unreachable never aborts `recv_from`.
#[cfg(target_os = "linux")]
pub(crate) fn tune_udp_socket(sock: &UdpSocket, buf_bytes: i32) {
    use std::os::fd::AsRawFd;
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: valid fd borrowed from `sock`; the option value is a live i32 of the stated size.
        unsafe {
            let _ = libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                opt,
                (&buf_bytes as *const i32).cast(),
                std::mem::size_of::<i32>() as libc::socklen_t,
            );
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct PeerInfo {
    pub id: u64,
    pub name: String,
    pub connected: bool,
    /// "IPv6 direto", "IPv4 (hole punch)", "rede local"...
    pub route: String,
    pub rtt_ms: Option<u32>,
    pub bwe_kbps: Option<u32>,
    /// Layer this peer is (being switched to) receiving: `"alta"`/`"baixa"`.
    pub layer: Option<String>,
    /// Webcam-track layer this peer is receiving (`"alta"`/`"baixa"`),
    /// `None` when the peer negotiated no webcam track (etapa 3, 2.1).
    pub webcam_layer: Option<String>,
    pub loss_pct: Option<f32>,
    pub sent_kbps: u32,
    /// Last packet this viewer sent us (media feedback, STUN, control).
    #[serde(skip)]
    pub last_rx: Option<Instant>,
}

/// Silence after which a viewer is taken for gone when its own name asks to
/// come back to a full room; a live one sends feedback many times a second.
const SILENT_VIEWER: Duration = Duration::from_secs(3);

enum Msg {
    Packet {
        data: PacketBuf,
        source: SocketAddr,
        dest: SocketAddr,
    },
    /// `(au, capture_time_100ns, keyframe, decodable, layer)`:
    /// `decodable` is the Hub-apurado IDR+SPS+PPS verdict for this
    /// AU, reused by `run_peer`'s str0m-queue gate instead of
    /// rescanning the AU; `layer` is the AU's REAL layer, recorded
    /// by the hub at enqueue time. The peer loop's focus-delivery
    /// correlation trusts this enqueue-time layer, never the shared
    /// selector state it may read much later at write time (the
    /// selector settles at enqueue, ahead of the queued AUs the
    /// loop still has to write in order).
    Video(Arc<[u8]>, i64, bool, bool, Layer),
    /// Webcam-track twin of `Video` (same verdict/layer semantics,
    /// its own queue/selector/keyframe state in the peer loop).
    WebcamVideo(Arc<[u8]>, i64, bool, bool, Layer),
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    // fed by the audio capture backend; Linux one comes later
    Audio(Arc<[u8]>, u64),
    Close,
}

struct Peer {
    tx: Sender<Msg>,
    info: Arc<Mutex<PeerInfo>>,
    queued_video: Arc<AtomicUsize>,
    needs_kf: Arc<AtomicBool>,
    /// Set by `close_all`/`kick` BEFORE the `Msg::Close` is enqueued:
    /// the peer loop checks it before emitting and drops every media
    /// item already queued ahead of the Close, so release stops
    /// emission immediately instead of draining the backlog first.
    closed: Arc<AtomicBool>,
    /// Per-viewer layer selection (BWE policy), shared between the hub's
    /// routing (`send_video_layer`) and the peer thread feeding it BWE
    /// samples. One selector per peer: a congested viewer demotes alone.
    layer_sel: Arc<Mutex<LayerSelector>>,
    /// Webcam-track selector (etapa 3, 2.1): independent layer
    /// selection/pressure for the webcam track. Empty rates while the
    /// peer negotiated no webcam MID, so it accounts nothing.
    webcam_sel: Arc<Mutex<LayerSelector>>,
    /// Whether the peer's offer negotiated a webcam video MID. A
    /// screen-only viewer never accounts or receives webcam rates,
    /// even while the sender's camera is live.
    has_webcam_mid: bool,
    queued_webcam: Arc<AtomicUsize>,
    needs_kf_webcam: Arc<AtomicBool>,
    /// Monotonic origin of this peer's selector clock: the same
    /// `Instant` the peer loop reads its elapsed ms from, stamped
    /// here at registration so the hub routing path (`commit_admit`)
    /// and the loop (`tick`/pressure/`try_promote`) compare
    /// timestamps in ONE domain per peer. (The hub's own `created`
    /// would skew against a late joiner by its whole idle age.)
    started: Instant,
}

/// Callbacks from peers back into the session (keyframe requests).
pub type KeyframeFn = Arc<dyn Fn() + Send + Sync>;
/// Per-layer keyframe callback: force an IDR on one layer's encoder.
pub type LayerKeyframeFn = Arc<dyn Fn(Layer) + Send + Sync>;

/// Cap on how long the first ready peer of a near-simultaneous cohort waits
/// for the remaining admitted peers to finish connecting, so one IDR serves
/// the whole cohort instead of the first peer's IDR locking the encoder's
/// 1 s gate against the rest (the ~1.1 s tail in r56/r57). Bounds ONLY the
/// initial request, ONLY while a mate is still connecting (isolated peers
/// pay nothing); anchored at the first deferral, never extended by joiners.
/// Worst-case added latency: this cap, well under the 1 s gate it saves.
pub(crate) const INITIAL_IDR_DEFERRAL_CAP_MS: u64 = 250;

/// Single state for a peer's initial-keyframe lifecycle: returned by the
/// coalescer and kept as the peer loop's local state (no parallel bools).
/// `Idle`/`NoVideo` are local-loop states the coalescer never returns;
/// `Done` also covers "hub gone" (cancel without firing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Initial {
    /// Nothing asked yet.
    Idle,
    /// Asked; coalesced into the open cohort, waiting for mates or the cap.
    Pending,
    /// Forward one request to the encoder gate now (transient decision).
    Fire,
    /// Settled: fired by this peer or a mate, or the hub went away.
    Done,
    /// Connected without a negotiable video payload (local state only;
    /// see the exclusion in `run_peer`).
    NoVideo,
}

/// Real first-image readiness: ICE/DTLS connected (`Event::Connected`) AND
/// a video section negotiated with some negotiable H.264 payload type.
/// Existence only -- the PT actually chosen for sending is picked later
/// from the emitted SPS (see `sps_pt_choice`), so readiness must not
/// require a chosen PT or the cohort IDR (which produces that SPS)
/// could never fire: no IDR<->PT cycle.
fn initial_video_ready(connected: bool, has_negotiable_video_pt: bool) -> bool {
    connected && has_negotiable_video_pt
}

/// Coalesces only the FIRST keyframe request of each admitted peer,
/// PER LAYER: since 1.3 concurrent peers may be admitted on different
/// layers (High when it fits the 70% budget, Low otherwise), and each
/// layer has its own encoder `IdrGate`, so one layer's cohort IDR can
/// never serve a peer of the other layer. The encoder's `IdrGate` stays
/// the single limiter of emitted IDRs (at most one per second per layer,
/// clocked by real emissions); this only decides WHEN the initial
/// request is forwarded to `on_keyframe`: at once for an isolated peer,
/// or once when the last connecting mate OF THE SAME LAYER is ready /
/// the cap expires. Initial-class asks (peer not yet delivered a
/// keyframe) include its first PLI/FIR and congestion recovery --
/// forwarding those at once would emit the cohort IDR early and re-lock
/// the gate; recovery of an already-delivered peer, the preview and the
/// safety IDR bypass this unchanged. Caller-supplied monotonic ms
/// (synthetic in tests).
#[derive(Debug, Default)]
struct CohortState {
    /// Admitted peers of the current cohort generation not yet ready.
    /// Cleared when a cohort fires: leftovers of the expired cohort must
    /// not block the next cohort (see `fire_cohort`).
    waiting: Vec<u64>,
    /// Ready peers whose initial request is coalesced in the open cohort.
    pending: Vec<u64>,
    /// Peers whose initial request already fired (or was served by a mate).
    done: Vec<u64>,
    /// Admitted peers expired out of `waiting` by a cohort cap fire
    /// before ever asking: forgotten AS BLOCKERS of this layer (never
    /// in `waiting`, so the next cohort never pays the old cap behind
    /// them), but still distinguished from `done` -- admitted yet
    /// unserved, never consumed. A retarget to another layer migrates
    /// one into `waiting` there; its own first ask clears the marker
    /// here; `gone` clears it too, so a departed peer never resurrects.
    forgotten: Vec<u64>,
    /// Cohort deadline (ms); `Some` only while a cohort is open.
    deadline_ms: Option<u64>,
}

impl CohortState {
    /// Active-cohort registration (`waiting`/`pending`/`done`).
    /// `forgotten` is deliberately excluded: it blocks nobody.
    fn contains(&self, id: u64) -> bool {
        self.waiting.contains(&id) || self.pending.contains(&id) || self.done.contains(&id)
    }

    /// Drop every registration of `id` here; a cohort left with nobody
    /// pending is cancelled so a later peer never joins a stale deadline.
    fn detach(&mut self, id: u64) {
        self.waiting.retain(|p| *p != id);
        self.pending.retain(|p| *p != id);
        self.done.retain(|p| *p != id);
        self.forgotten.retain(|p| *p != id);
        if self.pending.is_empty() {
            self.deadline_ms = None;
        }
    }

    /// Closes the cohort: every pending peer is served by the single fire
    /// the caller is about to send through this layer's IDR gate.
    ///
    /// Peers still `waiting` when the cohort fires are leftovers of this
    /// expired cohort generation (e.g. a dead peer that never got ICE):
    /// they move to `forgotten` so the NEXT cohort of ready peers is
    /// released at once instead of paying another full deferral cap
    /// behind a peer that already missed its cohort. Forgetting is not
    /// `done`: a leftover that becomes ready later fires (or joins the
    /// then-open) cohort with its own initial IDR, exactly like a fresh
    /// admission, and `retargeted` still recognises the marker (it was
    /// admitted and never served) instead of classifying it `Unknown`.
    /// This changes only coalescing, never the ICE timeout or slot
    /// reservation.
    fn fire_cohort(&mut self) -> Initial {
        for id in self.pending.drain(..) {
            if !self.done.contains(&id) {
                self.done.push(id);
            }
        }
        self.deadline_ms = None;
        for id in self.waiting.drain(..) {
            if !self.done.contains(&id) && !self.forgotten.contains(&id) {
                self.forgotten.push(id);
            }
        }
        Initial::Fire
    }
}

#[derive(Debug, Default)]
struct InitialIdrCoalescer {
    high: CohortState,
    low: CohortState,
}

fn other_layer(layer: Layer) -> Layer {
    match layer {
        Layer::High => Layer::Low,
        Layer::Low => Layer::High,
    }
}

/// Outcome of migrating a peer's initial-cohort registration to a
/// new layer (see `InitialIdrCoalescer::retargeted`). The hub uses
/// it to decide who owes the new layer's IDR ask: an in-progress
/// cohort migrates and the peer loop's next ask follows the new
/// layer's cohort window (`Migrated` always waits for that window,
/// whatever caused the retarget), while a consumed cohort will
/// never be re-asked by that loop (its local state is already
/// `Done`), so the hub owes a direct gate request instead -- as it
/// does for `Unknown`, where a served peer absent from the
/// coalescer may likewise never re-ask and the hub assumes the
/// reacquisition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetargetOutcome {
    /// Cohort still in progress (waiting/pending, no initial IDR
    /// consumed), or an expired-cohort leftover still unserved
    /// (`forgotten`): registration migrated to `waiting` in the new
    /// layer (a forgotten peer retargeted to its own expired layer
    /// keeps its `forgotten` marker there instead -- see
    /// `retargeted`); the peer loop re-asks with the new effective
    /// layer. No hub direct ask is owed.
    Migrated,
    /// Initial IDR already consumed (`done` in either layer):
    /// detached with NO ghost registration in the new layer.
    Consumed,
    /// Unknown here (never admitted, or already `gone`): nothing
    /// migrated. Unlike a `forgotten` leftover, no unserved admission
    /// is remembered, so a served peer absent from the coalescer may
    /// never re-ask and the hub assumes the reacquisition.
    Unknown,
}

impl InitialIdrCoalescer {
    fn cohort_ref(&self, layer: Layer) -> &CohortState {
        match layer {
            Layer::High => &self.high,
            Layer::Low => &self.low,
        }
    }

    fn cohort_mut(&mut self, layer: Layer) -> &mut CohortState {
        match layer {
            Layer::High => &mut self.high,
            Layer::Low => &mut self.low,
        }
    }

    /// A peer was admitted (registered with the hub, before its thread ran)
    /// on `layer` -- the layer chosen at slot reservation. If the final
    /// admission layer differs (fallback or budget change during STUN/SDP),
    /// `retargeted` migrates the registration before the thread starts.
    fn admitted(&mut self, id: u64, layer: Layer) {
        self.cohort_mut(other_layer(layer)).detach(id);
        let cohort = self.cohort_mut(layer);
        cohort.forgotten.retain(|p| *p != id);
        if !cohort.contains(id) {
            cohort.waiting.push(id);
        }
    }

    /// The peer's final/effective layer became `new_layer` (insertion
    /// revalidation after STUN/SDP, or a forced retarget in
    /// `set_available_layers`): migrate its registration so it neither
    /// blocks the old layer's cohort nor is served by the old layer's
    /// IDR. Unknown ids (never admitted, or already `gone`) stay
    /// unknown. A peer still connecting/pending (pre-ICE migration, no
    /// initial IDR consumed yet) (re)joins `new_layer` as
    /// still-connecting, so its next real request is what opens/joins
    /// that layer's cohort.
    ///
    /// The same holds for a `forgotten` leftover: admitted, expired
    /// out of `waiting` when its old layer's cohort fired at the cap,
    /// but never asked and never served -- it is NOT `Unknown`.
    /// Migrating it to a different layer joins `waiting` there (a
    /// fresh destination generation: its next real request opens or
    /// joins that cohort), while migrating it to its OWN expired
    /// layer keeps the `forgotten` marker there instead of
    /// resurrecting a `waiting` blocker behind the old cap (e.g.
    /// insertion revalidation confirming the reserved layer).
    /// Either way the outcome is `Migrated`, so no hub direct ask is
    /// owed for a peer that has no first IDR yet: its eligible
    /// request -- never a pre-ICE hub ask spending the destination
    /// gate's window -- is what fires. `gone` clears the marker too,
    /// so a departed forgotten peer retargeted afterwards is
    /// `Unknown`, never a resurrected ghost.
    ///
    /// A peer whose initial IDR was already consumed (`done` in either
    /// layer) is NOT resurrected as a `waiting` ghost in the new
    /// layer: done in `new_layer` keeps that state, done only in the
    /// other layer detaches there and stays unknown here -- its next
    /// request (if its loop asks again for the new layer) fires/joins
    /// that cohort on its own, exactly like a forgotten leftover's
    /// request, and meanwhile it cannot delay the next peer's first
    /// IDR by a deferral cap.
    fn retargeted(&mut self, id: u64, new_layer: Layer) -> RetargetOutcome {
        let forgotten_in_new = self.cohort_ref(new_layer).forgotten.contains(&id);
        let forgotten_in_other = self
            .cohort_ref(other_layer(new_layer))
            .forgotten
            .contains(&id);
        if !self.cohort_ref(Layer::High).contains(id)
            && !self.cohort_ref(Layer::Low).contains(id)
            && !forgotten_in_new
            && !forgotten_in_other
        {
            return RetargetOutcome::Unknown;
        }
        let done_in_new = self.cohort_ref(new_layer).done.contains(&id);
        let done_in_other = self.cohort_ref(other_layer(new_layer)).done.contains(&id);
        self.cohort_mut(other_layer(new_layer)).detach(id);
        if done_in_new || done_in_other {
            // Consumed wins over any stray forgotten marker: served
            // peers are never unserved leftovers.
            self.cohort_mut(new_layer).forgotten.retain(|p| *p != id);
            return RetargetOutcome::Consumed;
        }
        if forgotten_in_new && !self.cohort_ref(new_layer).contains(id) {
            // Same expired layer: the marker (untouched by the detach
            // above, which only cleared the other layer) stays, and
            // no `waiting` ghost is resurrected behind the old cap.
            return RetargetOutcome::Migrated;
        }
        let cohort = self.cohort_mut(new_layer);
        cohort.forgotten.retain(|p| *p != id);
        if !cohort.contains(id) {
            cohort.waiting.push(id);
        }
        RetargetOutcome::Migrated
    }

    /// One ask from a really-ready peer (connected + negotiable video
    /// payload) for `layer` -- its effective layer at ask time: its
    /// first request, a re-ask while pending (peer-loop poll,
    /// undelivered PLI/recovery) -- all the same transition. Fires at
    /// once when nobody else of the same layer is connecting; otherwise
    /// joins (or opens) that layer's cohort without moving its deadline,
    /// and fires when the last mate of that layer is ready/gone or the
    /// cap expires, whichever comes first. A registration left in the
    /// other layer's cohort (the effective layer changed before this
    /// ask, e.g. a forced retarget the hub has not migrated yet) is
    /// detached there first, so the other layer's cohort never serves
    /// -- nor is blocked by -- this peer, and `Done` here only ever
    /// means an IDR of THIS layer was requested by the cohort.
    fn request(&mut self, id: u64, layer: Layer, now_ms: u64) -> Initial {
        if self.cohort_ref(layer).done.contains(&id) {
            return Initial::Done;
        }
        self.cohort_mut(other_layer(layer)).detach(id);
        let cohort = self.cohort_mut(layer);
        // First real ask (same layer, or the layer a retarget moved
        // this peer to): the unserved-leftover marker is spent -- from
        // here the peer is pending/done on this layer, so a later
        // retarget classifies by those states, never as forgotten.
        cohort.forgotten.retain(|p| *p != id);
        cohort.waiting.retain(|p| *p != id);
        if !cohort.pending.contains(&id) {
            if cohort.deadline_ms.is_none() {
                if cohort.waiting.is_empty() {
                    cohort.done.push(id);
                    return Initial::Fire;
                }
                cohort.deadline_ms = Some(now_ms.saturating_add(INITIAL_IDR_DEFERRAL_CAP_MS));
            }
            cohort.pending.push(id);
        }
        // Pending (new or re-ask): fire when the cohort is complete or the
        // anchored cap expires, whichever comes first.
        let due = cohort.deadline_ms.is_none_or(|deadline| now_ms >= deadline);
        if due || cohort.waiting.is_empty() {
            cohort.fire_cohort()
        } else {
            Initial::Pending
        }
    }

    /// The peer is gone for coalescing purposes: thread exit (close, kick,
    /// ICE failure), a failed admission after slot reservation (SDP, socket
    /// or spawn error), or exclusion of a connected peer that negotiated
    /// no video payload. It stops blocking its cohort (in whichever layer
    /// it is registered), and a cohort left with nobody pending is
    /// cancelled so a later peer never joins a stale deadline.
    fn gone(&mut self, id: u64) {
        self.high.detach(id);
        self.low.detach(id);
    }

    /// Open cohort deadline (ms) of `layer`, if any.
    fn deadline_ms(&self, layer: Layer) -> Option<u64> {
        self.cohort_ref(layer).deadline_ms
    }
}

/// Window after a keyframe ask is anchored during which a peer-local
/// recovery ask (PLI/FIR or congestion `needs_kf`) is suppressed.
const RECOVERY_SUPPRESS_MS: u64 = 500;

/// Recovery-ask suppression synchronized with cohort fulfillment.
///
/// The encoder's `IdrGate` stays the sole authority limiting emitted
/// IDRs (one per second per layer); this throttle only stops THIS peer
/// loop from asking twice for the IDR a cohort already produced. It is
/// anchored (`anchor`) when the cohort is served -- this peer learns
/// `Done`, by firing itself or via a mate -- and when a keyframe AU is
/// actually written to this peer, so an in-flight P-frame (processed
/// before the queued IDR) or a PLI generated before the IDR reached
/// the peer cannot trigger a second request right after the transition
/// to `Done`. Eligibility is the delivery split the call sites already
/// applied (`sent_keyframe || initial == Done`): an undelivered peer
/// still in its cohort is initial-class and never eligible here.
/// After the window a still-unmet ask fires normally, so a genuinely
/// lost cohort IDR is retried and real post-delivery recovery is
/// preserved. Caller-supplied monotonic ms (synthetic in tests).
#[derive(Debug, Default)]
struct RecoveryThrottle {
    last_anchor_ms: Option<u64>,
}

impl RecoveryThrottle {
    fn due(&self, now_ms: u64, eligible: bool) -> bool {
        eligible
            && self
                .last_anchor_ms
                .is_none_or(|t| now_ms.saturating_sub(t) > RECOVERY_SUPPRESS_MS)
    }

    /// Fire one recovery ask now if eligible and outside the window.
    /// The window re-anchors ONLY when the ask was actually forwarded
    /// (`request` returned true): a swallowed ask (no encoder gate
    /// recorded it) must not re-anchor and postpone the real retry
    /// by another window. Ineligible asks never fire nor anchor.
    fn try_fire(&mut self, now_ms: u64, eligible: bool, request: &mut dyn FnMut() -> bool) -> bool {
        if !self.due(now_ms, eligible) {
            return false;
        }
        if request() {
            self.anchor(now_ms);
            true
        } else {
            false
        }
    }

    /// Restart the suppression window at cohort fulfillment (served
    /// transition or actual keyframe delivery to this peer).
    fn anchor(&mut self, now_ms: u64) {
        self.last_anchor_ms = Some(now_ms);
    }
}

/// Sustained time the TWCC estimate must stay below the high layer's
/// bitrate before that peer (only that peer) is demoted to the low layer.
pub(crate) const LAYER_DOWN_SUSTAIN_MS: u64 = 2_000;
/// Sustained time with proven headroom (own TWCC probing at >= 125% of the
/// high layer's bitrate) before a low peer may be promoted back to high.
pub(crate) const LAYER_UP_SUSTAIN_MS: u64 = 10_000;
/// Required headroom over the high layer's bitrate to promote: 25% folga.
pub(crate) const LAYER_HEADROOM_PCT: u64 = 125;
/// A BWE sample older than this is expired: it proves neither congestion
/// nor headroom, so both sustain windows reset. `EstimateSmoother` in
/// str0m 0.26.0 does NOT re-emit a held estimate (it emits on change or
/// a deviation over 5% only), so freshness is NOT renewed by estimate events
/// alone: it is renewed either by a fresh measurable TWCC update or by
/// recent-feedback evidence from `Event::PeerStats` (see
/// `LayerSelector::on_peer_stats_feedback`). 5 s leaves several missed
/// 1 s stats/feedback rounds of margin; a longer silence expires.
pub(crate) const LAYER_SAMPLE_MAX_AGE_MS: u64 = 5_000;
/// Decode-retry backoff, per peer (authorized policy): a promotion
/// Low->High counts as a quick decode failure ONLY when decode
/// pressure demotes it within this window after its first
/// decodable AU was delivered to this peer (`commit_admit` of a
/// pending High switch; the delivery instant, never the switch
/// begin, anchors the window). The first attempt of a new peer is
/// never delayed (streak starts at zero), and neither BWE
/// demotions, `set_rates`/fallback retargets, a pressure cancel
/// before that first AU, nor the admission High layer can count:
/// only a pressure application that actually demotes a begun
/// promotion counts (`set_decode_pressure`).
pub(crate) const DECODE_PROMO_FAIL_WINDOW_MS: u64 = 10_000;
/// Continuous High time, since that first delivered AU and without
/// any new decode-pressure application, after which the failure
/// streak is recovered (reset to zero): the next quick failure
/// starts the ladder from the first rung again. Interrupting High
/// before this is neither success nor a decode failure by itself
/// (the streak is simply kept, with no new penalty).
pub(crate) const DECODE_PROMO_RECOVER_MS: u64 = 60_000;
/// Progressive minimum intervals between new promotion attempts
/// of the same peer, counted from the failure instant: the 1st
/// quick failure waits 30 s, then 60 s, 120 s, 240 s, and every
/// further consecutive quick failure waits the 300 s cap. The
/// interval composes with (never replaces) the standing locks:
/// observable relief, a fresh full TWCC proof and the upload
/// budget in `Hub::try_promote` must still all hold, and the
/// retry instant only makes the peer ELIGIBLE to be authorized.
pub(crate) const DECODE_PROMO_BACKOFF_MS: [u64; 5] = [30_000, 60_000, 120_000, 240_000, 300_000];

/// Backoff for the `streak`-th consecutive quick failure (1-based),
/// capped at the ladder's last rung.
fn decode_promo_backoff_ms(streak: u32) -> u64 {
    let rung = streak
        .saturating_sub(1)
        .min((DECODE_PROMO_BACKOFF_MS.len() - 1) as u32) as usize;
    DECODE_PROMO_BACKOFF_MS[rung]
}

/// Bitrates (kbps) of the layers actually being encoded, by tag.
/// `None` means that encoder does not exist in this session (honest
/// single-layer fallback: every peer stays on the sole layer).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LayerRates {
    pub high_kbps: Option<u32>,
    pub low_kbps: Option<u32>,
}

impl LayerRates {
    fn preferred(self) -> Layer {
        if self.high_kbps.is_some() {
            Layer::High
        } else {
            Layer::Low
        }
    }

    pub(crate) fn kbps(self, layer: Layer) -> Option<u32> {
        match layer {
            Layer::High => self.high_kbps,
            Layer::Low => self.low_kbps,
        }
    }

    fn contains(self, layer: Layer) -> bool {
        self.kbps(layer).is_some()
    }

    fn is_empty(self) -> bool {
        self.high_kbps.is_none() && self.low_kbps.is_none()
    }

    /// Effective bitrate (kbps) a new peer's BWE/pacer starts from:
    /// the high layer's rate when it exists, else the low (software
    /// fallback) rate, else the preset. Never the preset when a real
    /// encoded layer is known -- a software-only session must not
    /// start probing/pacing at the 1080p60 preset rate.
    fn effective_kbps(self, preset_kbps: u32) -> u32 {
        self.high_kbps
            .or(self.low_kbps)
            .unwrap_or(preset_kbps)
            .max(1)
    }

    /// 125% of the high rate, rounded up (the promotion goal).
    fn headroom_kbps(high_kbps: u32) -> u32 {
        (u64::from(high_kbps) * LAYER_HEADROOM_PCT)
            .div_ceil(100)
            .min(u64::from(u32::MAX)) as u32
    }
}

/// Label of the optional per-peer control data channel the native viewer
/// offers (1.4): viewer -> host decode-pressure only. Viewers that never
/// offer it (web viewer, pre-1.4 native builds) negotiate and watch
/// exactly as before, with no decode gate ever set.
pub(crate) const DECODE_PRESSURE_CHANNEL_LABEL: &str = "instscreen-decode-pressure";
/// Hard bound on one decode-pressure message: the wire form is a few
/// dozen bytes (`idp1 <session> <seq> <on|off>`); anything longer is not
/// our signal and is rejected before parsing.
pub(crate) const DECODE_PRESSURE_MAX_MESSAGE: usize = 96;
const DECODE_PRESSURE_WIRE_PREFIX: &str = "idp1";

/// One validated decode-pressure signal from a viewer: `session` bounds
/// it to one watch session of one peer connection, `seq` is a per-session
/// monotonic counter (duplicates and stale resends are idempotent no-ops
/// at `DecodePressureReceiver`), `active` is the viewer's sustained
/// decode-pressure state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DecodePressureMsg {
    pub session: String,
    pub seq: u64,
    pub active: bool,
}

/// Wire form of a pressure signal (text channel data, never binary).
/// The session token is generated by the viewer (`relay::new_viewer_id`:
/// lowercase hex); `parse_decode_pressure` revalidates everything on
/// receipt, so a malformed session here would simply never apply.
pub(crate) fn format_decode_pressure(session: &str, seq: u64, active: bool) -> String {
    format!(
        "{DECODE_PRESSURE_WIRE_PREFIX} {session} {seq} {}",
        if active { "on" } else { "off" }
    )
}

/// Strict parse of one pressure message: bounded length, text only,
/// exactly four single-space-separated fields, a lowercase-hex session
/// token of 8..=32 chars, and a canonical positive `seq` (no sign, no
/// leading zeros, no overflow). Anything else is not our signal.
pub(crate) fn parse_decode_pressure(data: &[u8], binary: bool) -> Option<DecodePressureMsg> {
    if binary || data.is_empty() || data.len() > DECODE_PRESSURE_MAX_MESSAGE {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let mut parts = text.split(' ');
    if parts.next()? != DECODE_PRESSURE_WIRE_PREFIX {
        return None;
    }
    let session = parts.next()?;
    if session.len() < 8
        || session.len() > 32
        || !session
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let seq_text = parts.next()?;
    if seq_text.is_empty()
        || seq_text.len() > 20
        || !seq_text.bytes().all(|b| b.is_ascii_digit())
        || (seq_text.len() > 1 && seq_text.starts_with('0'))
    {
        return None;
    }
    let seq: u64 = seq_text.parse().ok()?;
    if seq == 0 {
        return None;
    }
    let active = match parts.next()? {
        "on" => true,
        "off" => false,
        _ => return None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(DecodePressureMsg {
        session: session.to_string(),
        seq,
        active,
    })
}

/// Per-peer dedupe/binding for pressure signals on one peer connection:
/// the first accepted message binds the session, later messages from a
/// different session are ignored, and only a strictly advancing `seq`
/// is accepted (duplicates and stale resends are no-ops). Lives in
/// `run_peer` next to the selector it gates, so a signal can only ever
/// affect its own peer; disconnect drops the whole receiver with the
/// peer thread (the last gate state dies with the selector, the next
/// connection starts ungated).
#[derive(Debug, Default)]
struct DecodePressureReceiver {
    session: Option<String>,
    last_seq: u64,
}

impl DecodePressureReceiver {
    /// `Some(active)` when this message is fresh for the bound session
    /// (and must be applied, idempotently, to the selector); `None` for
    /// a duplicate, a stale sequence, or another session's signal.
    fn accept(&mut self, msg: DecodePressureMsg) -> Option<bool> {
        if let Some(session) = &self.session {
            if session != &msg.session {
                return None;
            }
        } else {
            self.session = Some(msg.session.clone());
        }
        if msg.seq <= self.last_seq {
            return None;
        }
        self.last_seq = msg.seq;
        Some(msg.active)
    }
}

/// Route one raw pressure message to exactly this peer's selector:
/// parse + dedupe first (stale/duplicate/wrong-session messages touch
/// nothing), then apply. Returns the layer an IDR is owed for when the
/// application begins/cancels a switch (see
/// `LayerSelector::set_decode_pressure`).
fn apply_decode_pressure(
    receiver: &mut DecodePressureReceiver,
    sel: &mut LayerSelector,
    data: &[u8],
    binary: bool,
    now_ms: u64,
) -> Option<Layer> {
    let msg = parse_decode_pressure(data, binary)?;
    let active = receiver.accept(msg)?;
    sel.set_decode_pressure(active, now_ms)
}

// ---------- focus layer requests (etapa 3, 2.2) ----------
//
// The same optional control channel carries the viewer's explicit
// per-track layer ask: when the viewer focuses a track it asks for
// that track's alta explicitly (and baixa for the screen it leaves),
// instead of waiting for a TWCC-proven promotion. The sender answers
// on the same channel with two acks echoing the ask's generation,
// both emitted from the sending path when the qualifying AU is
// actually written to this peer: a final classification ("alta sem
// espera pelo limitador" vs "limitador", see
// `focus_delivery_wait`) and a delivery confirmation naming that
// exact AU by its shared raw RTP timestamp identity (see
// `FocusDeliveredMsg`). The viewer completes its
// click-to-first-high-frame measurement only on the decoded frame
// carrying the acked identity, in either arrival order, stamped
// at that frame's decoded instant -- so successive clicks, queued
// low frames, and a late ack can never be misattributed.

pub(crate) const FOCUS_REQUEST_WIRE_PREFIX: &str = "ifc1";
pub(crate) const FOCUS_CLASS_WIRE_PREFIX: &str = "ifa1";
pub(crate) const FOCUS_DELIVERED_WIRE_PREFIX: &str = "ifd1";
/// Budget-evidence query (viewer -> sender) and its answer
/// (sender -> viewer): a solicitable, renewable proof of the
/// layer of the last AU actually written per track, independent
/// of the click ack above (see `BudgetQueryMsg`).
pub(crate) const BUDGET_QUERY_WIRE_PREFIX: &str = "ifq1";
pub(crate) const BUDGET_EVIDENCE_WIRE_PREFIX: &str = "ife1";
/// Hard bound on one focus-protocol message (all forms are short).
pub(crate) const FOCUS_MAX_MESSAGE: usize = 96;

fn track_from_name(s: &str) -> Option<Track> {
    match s {
        "tela" => Some(Track::Screen),
        "webcam" => Some(Track::Webcam),
        _ => None,
    }
}

fn layer_from_name(s: &str) -> Option<Layer> {
    match s {
        "alta" => Some(Layer::High),
        "baixa" => Some(Layer::Low),
        _ => None,
    }
}

fn parse_focus_session(s: &str) -> Option<&str> {
    (s.len() >= 8 && s.len() <= 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then_some(s)
}

fn parse_focus_num(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    let n: u64 = s.parse().ok()?;
    (n > 0).then_some(n)
}

/// One validated focus request from a viewer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FocusRequestMsg {
    pub session: String,
    pub seq: u64,
    pub generation: u64,
    pub track: Track,
    pub layer: Layer,
}

/// Wire form: `ifc1 <session> <seq> <generation> <tela|webcam> <alta|baixa>`.
pub(crate) fn format_focus_request(
    session: &str,
    seq: u64,
    generation: u64,
    track: Track,
    layer: Layer,
) -> String {
    format!(
        "{FOCUS_REQUEST_WIRE_PREFIX} {session} {seq} {generation} {} {}",
        track.name(),
        layer.name()
    )
}

pub(crate) fn parse_focus_request(data: &[u8], binary: bool) -> Option<FocusRequestMsg> {
    if binary || data.is_empty() || data.len() > FOCUS_MAX_MESSAGE {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let mut parts = text.split(' ');
    if parts.next()? != FOCUS_REQUEST_WIRE_PREFIX {
        return None;
    }
    let session = parse_focus_session(parts.next()?)?.to_string();
    let seq = parse_focus_num(parts.next()?)?;
    let generation = parse_focus_num(parts.next()?)?;
    let track = track_from_name(parts.next()?)?;
    let layer = layer_from_name(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(FocusRequestMsg {
        session,
        seq,
        generation,
        track,
        layer,
    })
}

/// Sender classification for one focus generation, decided at
/// delivery on the sending path (see `focus_delivery_wait`):
/// `Immediate` = no limiter wait (settled continuity, a decodable
/// AU available before the gate window opened, or the window
/// already open at ask time); `Limited` = the switch really had
/// to wait for the 1 s gate window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FocusClassMsg {
    pub session: String,
    pub generation: u64,
    pub track: Track,
    pub layer: Layer,
    pub wait: crate::stats::FocusWait,
}

/// Wire form: `ifa1 <session> <generation> <track> <layer> <imediato|limitador>`.
pub(crate) fn format_focus_class(msg: &FocusClassMsg) -> String {
    format!(
        "{FOCUS_CLASS_WIRE_PREFIX} {} {} {} {} {}",
        msg.session,
        msg.generation,
        msg.track.name(),
        msg.layer.name(),
        msg.wait.as_str()
    )
}

pub(crate) fn parse_focus_class(data: &[u8], binary: bool) -> Option<FocusClassMsg> {
    if binary || data.is_empty() || data.len() > FOCUS_MAX_MESSAGE {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let mut parts = text.split(' ');
    if parts.next()? != FOCUS_CLASS_WIRE_PREFIX {
        return None;
    }
    let session = parse_focus_session(parts.next()?)?.to_string();
    let generation = parse_focus_num(parts.next()?)?;
    let track = track_from_name(parts.next()?)?;
    let layer = layer_from_name(parts.next()?)?;
    let wait = crate::stats::FocusWait::parse(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(FocusClassMsg {
        session,
        generation,
        track,
        layer,
        wait,
    })
}

/// Delivery confirmation: the exact AU that qualifies for this
/// generation was actually written to this peer (peer-loop write
/// succeeded -- for a switch, its decodable AU; settled on the
/// layer, the first AU of the layer written after the ask). It
/// names that AU by its shared raw RTP timestamp so the viewer
/// can bind the ack to the one decoded frame carrying the same
/// identity, in either arrival order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FocusDeliveredMsg {
    pub session: String,
    pub generation: u64,
    pub track: Track,
    pub layer: Layer,
    /// AU identity: the 90 kHz RTP timestamp actually transmitted
    /// for this AU (mod 2^32, zero-extended into `i64`). Both sides
    /// read the same transported value -- the sender from the
    /// ticks it hands str0m (which truncates them into the header),
    /// the viewer from `MediaData.time` -- so a lost first AU can
    /// never shift the identity (see `RtpTimestampGuard`).
    pub rtp_ticks: i64,
}

/// Canonical decimal of the raw 32-bit RTP timestamp: unsigned,
/// no sign, no leading zeros (except `0` itself), at most
/// `u32::MAX`. A relative/negative tick count can never be a
/// transported identity and is rejected.
fn parse_focus_ticks(s: &str) -> Option<i64> {
    if s.is_empty()
        || s.len() > 10
        || !s.bytes().all(|b| b.is_ascii_digit())
        || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse::<u32>().ok().map(i64::from)
}

/// Wire form: `ifd1 <session> <generation> <track> <layer> <rtp_ticks>`.
pub(crate) fn format_focus_delivered(msg: &FocusDeliveredMsg) -> String {
    format!(
        "{FOCUS_DELIVERED_WIRE_PREFIX} {} {} {} {} {}",
        msg.session,
        msg.generation,
        msg.track.name(),
        msg.layer.name(),
        msg.rtp_ticks
    )
}

pub(crate) fn parse_focus_delivered(data: &[u8], binary: bool) -> Option<FocusDeliveredMsg> {
    if binary || data.is_empty() || data.len() > FOCUS_MAX_MESSAGE {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let mut parts = text.split(' ');
    if parts.next()? != FOCUS_DELIVERED_WIRE_PREFIX {
        return None;
    }
    let session = parse_focus_session(parts.next()?)?.to_string();
    let generation = parse_focus_num(parts.next()?)?;
    let track = track_from_name(parts.next()?)?;
    let layer = layer_from_name(parts.next()?)?;
    let rtp_ticks = parse_focus_ticks(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(FocusDeliveredMsg {
        session,
        generation,
        track,
        layer,
        rtp_ticks,
    })
}

/// One validated budget-evidence query from a viewer: ask, for
/// this track, which layer + RTP identity the most recently
/// WRITTEN AU carried. Wire form:
/// `ifq1 <session> <seq> <tela|webcam>`.
///
/// Contract (the smallest addition that makes budget proofs
/// renewable): queries ride the existing optional control
/// channel at the viewer's publish cadence (~1 Hz per published
/// track -- two short texts per second per viewer at most, and
/// only while a watch is publishing), carry their own strictly
/// advancing seq space, and are answered at most once per query
/// from the sender's last-written slot. No per-packet metadata:
/// the RTCP/RTP media path is untouched, and an old sender simply
/// ignores the unknown prefix (and an old viewer never queries,
/// so never receives evidence). Scope is this peer connection
/// only, exactly like the pressure and focus messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BudgetQueryMsg {
    pub session: String,
    pub seq: u64,
    pub track: Track,
}

pub(crate) fn format_budget_query(session: &str, seq: u64, track: Track) -> String {
    format!(
        "{BUDGET_QUERY_WIRE_PREFIX} {session} {seq} {}",
        track.name()
    )
}

pub(crate) fn parse_budget_query(data: &[u8], binary: bool) -> Option<BudgetQueryMsg> {
    if binary || data.is_empty() || data.len() > FOCUS_MAX_MESSAGE {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let mut parts = text.split(' ');
    if parts.next()? != BUDGET_QUERY_WIRE_PREFIX {
        return None;
    }
    let session = parse_focus_session(parts.next()?)?.to_string();
    let seq = parse_focus_num(parts.next()?)?;
    let track = track_from_name(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(BudgetQueryMsg {
        session,
        seq,
        track,
    })
}

/// Budget evidence answer: the exact AU just named by a query --
/// its REAL layer (the `au_layer` carried on the sender `Msg`
/// when it was written, whatever caused the switch: explicit
/// ask, TWCC, decode pressure) and the raw RTP timestamp
/// actually transmitted for it on this peer. Wire form:
/// `ife1 <session> <seq> <track> <layer> <rtp_ticks>` where
/// `seq` echoes the query being answered (ordering/dedupe on
/// the viewer is by the AU identity itself; a stale answer can
/// only ever pair with the snapshot of the AU it names).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BudgetEvidenceMsg {
    pub session: String,
    pub seq: u64,
    pub track: Track,
    pub layer: Layer,
    pub rtp_ticks: i64,
}

pub(crate) fn format_budget_evidence(msg: &BudgetEvidenceMsg) -> String {
    format!(
        "{BUDGET_EVIDENCE_WIRE_PREFIX} {} {} {} {} {}",
        msg.session,
        msg.seq,
        msg.track.name(),
        msg.layer.name(),
        msg.rtp_ticks
    )
}

pub(crate) fn parse_budget_evidence(data: &[u8], binary: bool) -> Option<BudgetEvidenceMsg> {
    if binary || data.is_empty() || data.len() > FOCUS_MAX_MESSAGE {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let mut parts = text.split(' ');
    if parts.next()? != BUDGET_EVIDENCE_WIRE_PREFIX {
        return None;
    }
    let session = parse_focus_session(parts.next()?)?.to_string();
    let seq = parse_focus_num(parts.next()?)?;
    let track = track_from_name(parts.next()?)?;
    let layer = layer_from_name(parts.next()?)?;
    let rtp_ticks = parse_focus_ticks(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(BudgetEvidenceMsg {
        session,
        seq,
        track,
        layer,
        rtp_ticks,
    })
}

/// Per-peer dedupe/binding for budget queries (same discipline
/// as [`FocusReceiver`], its own sequence space shared by both
/// tracks' queries from the one viewer sink): first accepted
/// message binds the session; only strictly advancing `seq`
/// applies. Answers are generated in query order, at most one
/// pending query per track (a newer query replaces the older).
#[derive(Debug, Default)]
struct BudgetReceiver {
    session: Option<String>,
    last_seq: u64,
}

impl BudgetReceiver {
    fn accept(&mut self, msg: &BudgetQueryMsg) -> bool {
        if let Some(session) = &self.session {
            if session != &msg.session {
                return false;
            }
        } else {
            self.session = Some(msg.session.clone());
        }
        if msg.seq <= self.last_seq {
            return false;
        }
        self.last_seq = msg.seq;
        true
    }
}

/// Answers one pending budget query from the track's
/// last-written slot (`(real Msg layer, actually-written RTP
/// identity)`), clearing the slot. With nothing written yet the
/// query stays pending (bounded: one per track) and a later
/// flush answers it with the first AU written after it -- still
/// a solicited proof, just naming a newer AU. This is the
/// renewable half of the contract: losing the proof AU (or its
/// answer) in transit blocks nothing, because the viewer's next
/// query gets a fresh answer naming a newer written AU.
pub(crate) fn budget_evidence_answer(
    pending: &mut Option<BudgetQueryMsg>,
    last_written: Option<(Layer, i64)>,
) -> Option<String> {
    let query = pending.as_ref()?;
    let (layer, rtp_ticks) = last_written?;
    let msg = BudgetEvidenceMsg {
        session: query.session.clone(),
        seq: query.seq,
        track: query.track,
        layer,
        rtp_ticks,
    };
    *pending = None;
    Some(format_budget_evidence(&msg))
}

/// Per-peer dedupe/binding for focus requests on one peer connection
/// (same discipline as [`DecodePressureReceiver`], its own sequence
/// space): first accepted message binds the session; only strictly
/// advancing `seq` applies.
#[derive(Debug, Default)]
struct FocusReceiver {
    session: Option<String>,
    last_seq: u64,
}

impl FocusReceiver {
    fn accept(&mut self, msg: &FocusRequestMsg) -> bool {
        if let Some(session) = &self.session {
            if session != &msg.session {
                return false;
            }
        } else {
            self.session = Some(msg.session.clone());
        }
        if msg.seq <= self.last_seq {
            return false;
        }
        self.last_seq = msg.seq;
        true
    }
}

/// 90 kHz RTP ticks of a capture timestamp (100 ns units), before
/// the 32-bit RTP wrap: the same conversion the peer loop writes
/// (`MediaTime::from_90khz(capture * 9 / 1000)` there).
pub(crate) fn rtp_ticks90(capture_time_100ns: i64) -> u64 {
    (capture_time_100ns.max(0) as u64) * 9 / 1000
}

/// Per-peer, per-track guard for the shared RTP timestamp of the
/// AUs actually written to this peer. There is deliberately NO
/// anchor and NO subtraction anywhere in the identity path: the
/// identity of an AU is the raw 90 kHz RTP timestamp transmitted
/// for it, mod 2^32 zero-extended -- exactly what str0m puts in
/// the header (`rebase(..).numer() as u32`) and what the viewer
/// reads back as `MediaData.time.numer()`. Both sides therefore
/// compute the same value for the same AU no matter which AUs
/// were lost in between (a lost first AU, a fresh receiver cursor
/// on reconnect): the transported value itself is the identity.
///
/// The one job this guard keeps is unambiguity on this peer/track
/// stream, which the relative playout timeline still needs.
/// Timestamps here must strictly increase mod 2^32 (signed-delta
/// sense, so the ~13 h wrap forward is untouched): a repeated or
/// backwards timestamp -- the same captured frame encoded by both
/// layers across a switch, or a straggler from the other encoder
/// -- is bumped to `last + 1`, and the bump is applied to the
/// ticks handed to str0m as well, so the header actually sent
/// carries the bumped value the ack will name. Without this a
/// low AU and the high AU replacing it could share one timestamp
/// and the viewer could match the ack to the wrong decoded frame.
#[derive(Debug, Default)]
pub(crate) struct RtpTimestampGuard {
    last: Option<u32>,
}

impl RtpTimestampGuard {
    /// Stamps one AU about to be written from its natural 90 kHz
    /// capture ticks. Returns `(ticks, identity)`: `ticks` is what
    /// the caller hands to str0m as the media time (natural ticks
    /// plus any guard bump, so truncating it to `u32` yields the
    /// identity), and `identity` is that transmitted timestamp
    /// zero-extended. Call only for an AU actually being written.
    pub(crate) fn stamp(&mut self, ticks90: u64) -> (u64, i64) {
        let natural = ticks90 as u32;
        let identity = match self.last {
            Some(last) if (natural.wrapping_sub(last) as i32) <= 0 => last.wrapping_add(1),
            _ => natural,
        };
        self.last = Some(identity);
        let bump = u64::from(identity.wrapping_sub(natural));
        (ticks90.wrapping_add(bump), i64::from(identity))
    }
}

/// Final wait classification for a delivered focus AU, decided on
/// the sending path at the moment the qualifying AU is written:
/// - settled continuity (the peer was already decoding the target
///   layer at ask time, so no IDR is owed and the written AU
///   continues a valid chain): `Immediate`, whatever the gate.
/// - a switch whose decodable AU is written BEFORE the ask-time
///   gate window opens (it became available in the sending path
///   without the limiter: spontaneous/in-flight IDR):
///   `Immediate` -- a closed window at ask time does not prove
///   the transition was limiter-delayed.
/// - gate window already open at ask time (an IDR could be forced
///   at once): `Immediate`.
/// - otherwise the decodable AU could only be emitted once the
///   window opened, so the limiter really delayed the transition:
///   `Limited`.
///
/// `gate_open_at` is `None` when no IDR was ever emitted on the
/// layer (window open). All instants are caller-supplied.
pub(crate) fn focus_delivery_wait(
    was_settled: bool,
    gate_open_at: Option<Instant>,
    ask_at: Instant,
    delivered_at: Instant,
) -> crate::stats::FocusWait {
    if was_settled {
        return crate::stats::FocusWait::Immediate;
    }
    match gate_open_at {
        None => crate::stats::FocusWait::Immediate,
        Some(open) if ask_at >= open => crate::stats::FocusWait::Immediate,
        Some(open) if delivered_at < open => crate::stats::FocusWait::Immediate,
        Some(_) => crate::stats::FocusWait::Limited,
    }
}

/// One track's pending focus delivery on the sending (peer-loop)
/// side: the newest ask for the track replaces any previous one
/// (successive clicks supersede; a stale generation never acks).
/// At ask time it snapshots whether the peer was already settled
/// on the target layer and when the layer's IDR gate window opens
/// (from the hub's real emission clock); at write time it decides
/// whether the written AU qualifies and how the wait classifies.
#[derive(Debug, Clone)]
pub(crate) struct FocusSenderPending {
    pub generation: u64,
    pub layer: Layer,
    pub was_settled: bool,
    pub gate_open_at: Option<Instant>,
    pub ask_at: Instant,
}

impl FocusSenderPending {
    /// A written AU (`rtp_ticks` = its shared raw RTP identity,
    /// `au_layer` = the AU's real layer carried from the hub at
    /// enqueue time). Returns `(wait, rtp_ticks)` when this AU
    /// qualifies as the generation's delivered AU: settled
    /// continuity qualifies on the first AU of the requested layer
    /// written after the ask (any AU -- the receiver's chain is
    /// already valid); a switch qualifies only on a decodable AU
    /// (`is_decodable_start`, enforced by the caller passing
    /// `decodable`); otherwise `None` and the pending ask stays.
    ///
    /// Qualification is keyed EXCLUSIVELY on the AU's own layer:
    /// an AU of any other layer written ahead of the target AU
    /// (a queued Low IDR written before the High IDR that settles
    /// the shared selector at enqueue time) never qualifies and
    /// never breaks the ask's settled snapshot. Reading the
    /// shared selector at write time would invert both facts:
    /// the selector already reads settled-on-target while the
    /// queued wrong-layer AU is still being written, and reads
    /// moved-off-target while a legitimately queued target AU
    /// (admitted before the move, ahead in the queue) is written.
    /// Queue order plus the hub's admission rules already make
    /// every queued target AU a valid chain piece, so the
    /// ask-time snapshot (`was_settled`) plus this AU's layer
    /// and decodability decide -- the two classification cases
    /// (settled continuity vs switch) are otherwise unchanged.
    pub(crate) fn on_written(
        &mut self,
        au_layer: Layer,
        decodable: bool,
        rtp_ticks: i64,
        delivered_at: Instant,
    ) -> Option<(crate::stats::FocusWait, i64)> {
        if au_layer != self.layer {
            return None;
        }
        if !self.was_settled && !decodable {
            return None;
        }
        Some((
            focus_delivery_wait(
                self.was_settled,
                self.gate_open_at,
                self.ask_at,
                delivered_at,
            ),
            rtp_ticks,
        ))
    }
}

/// Outcome of one explicit focus ask, determined together with
/// the selector mutation under the SAME selector guard that
/// performs it: settled (already on the target layer with no
/// switch pending when the mutation ran — continuity, first
/// written target-layer AU acks), begun (a switch to the target
/// was begun or retargeted — only its decodable AU acks), or
/// refused (pressure/budget/missing layer: nothing begun).
/// Snapshotting "settled" in a separate earlier lock acquisition
/// races the commit of a pending IDR: settled between the
/// snapshot and the mutation, the ask would misread as refused
/// and lose its continuity ack. The outcome names settled-ness
/// at mutation time; write-time correlation still keys only on
/// the written AU's own layer/identity, never on a fresh
/// selector read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusAskOutcome {
    Settled,
    Begun(Layer),
    Refused,
}

impl FocusAskOutcome {
    fn was_settled(self) -> bool {
        matches!(self, FocusAskOutcome::Settled)
    }

    fn begun_layer(self) -> Option<Layer> {
        match self {
            FocusAskOutcome::Begun(layer) => Some(layer),
            FocusAskOutcome::Settled | FocusAskOutcome::Refused => None,
        }
    }
}

/// Whether a focus ask leaves a pending delivery generation on
/// the sending path. Only a settled ask (continuity: the first
/// written AU of that layer acks, single-layer fallback
/// included) or one that actually began (or retargeted) a
/// switch may pend. A genuinely refused ask -- decode pressure,
/// upload budget, or a layer that does not exist -- leaves NO
/// generation behind: a later TWCC promotion (or any other
/// switch) delivering a decodable AU must never complete a
/// click the sender refused. Assigning the result (possibly
/// `None`) replaces any previous pending generation for the
/// track (newest click wins).
pub(crate) fn focus_pending_slot(
    outcome: FocusAskOutcome,
    pending: FocusSenderPending,
) -> Option<FocusSenderPending> {
    match outcome {
        FocusAskOutcome::Settled | FocusAskOutcome::Begun(_) => Some(pending),
        FocusAskOutcome::Refused => None,
    }
}

/// Retires one track's pending focus-delivery generation when
/// decode pressure cancels its pending High ask or demotes it
/// (`pressure_target` is the `set_decode_pressure` result: `Some`
/// only on that cancel/demote edge, `None` when pressure merely
/// holds the gate — a sole-layer pending High standing, a Low
/// ask in flight, or no switch at all). A cancelled click must
/// never be completed by a later TWCC promotion delivering a
/// decodable High AU, so its generation leaves the sending path
/// here. Callers pass only the affected track's slot: the other
/// track's generation is untouched.
pub(crate) fn clear_focus_pending_on_pressure(
    slot: &mut Option<FocusSenderPending>,
    pressure_target: Option<Layer>,
) {
    if pressure_target.is_some() && slot.as_ref().is_some_and(|p| p.layer == Layer::High) {
        *slot = None;
    }
}

/// Per-viewer layer selection with the network policy approved for 1.2:
/// demote after 2 s of TWCC estimates below the high layer's bitrate;
/// promote only after 10 s of fresh samples at >= 125% of that bitrate
/// (the peer's own probing, with desired held stably at that goal by
/// `rtc.bwe().set_bitrate` -- see `bwe_range`). Absent
/// or expired samples prove nothing: both sustain windows reset, so a
/// silent/stale estimate can neither demote on stale data nor promote
/// on assumed headroom. All times are a caller-supplied monotonic ms
/// clock (synthetic in tests). A switch completes only when the hub
/// routes a decodable AU (IDR+SPS+PPS) of the target layer (`admit`).
/// While a promotion to High is pending the current Low layer keeps
/// flowing (the focused source stays visible during the IDR-gate
/// wait); the moment the decodable High AU commits, Low is
/// superseded and dropped. While a demotion is pending the old
/// layer's tail is dropped instead. Either way the two bitstreams
/// are never interleaved into one receiver and no headerless
/// P-frame crosses a switch: the target layer only ever enters at
/// its decodable AU, in queue order.
///
/// What counts as evidence is bounded by what the locked str0m
/// 0.26.0 API actually offers (`bwe/api.rs`, `session.rs`
/// `poll_event`):
/// - `BweKind::Twcc { can_probe: false }` is emitted once when probing
///   is lost, carrying the *last reported* estimate. It proves the
///   loss, not a measurement: it invalidates both windows at once.
/// - The first `can_probe: true` after probing (re)appears is the
///   activation edge: str0m answers it with `bwe.last_estimate()`
///   (the `(true, _)` arm), i.e. the configured starting bitrate or
///   the estimate retained across the gap -- `can_probe` itself
///   "does not guarantee that feedback is arriving" (api.rs). That
///   edge sample is not evidence either; only subsequent
///   consecutive `can_probe: true` events, which str0m produces
///   from `poll_estimate` updates, are measurable samples.
/// - `BweKind::Remb` is the receiver's own estimate: it never proves
///   this sender's probing headroom, so it never feeds promotion
///   (or demotion) here. It still updates the displayed BWE in
///   `run_peer`, but the selector ignores it.
/// - A held estimate stays evidence while feedback is demonstrably
///   recent: str0m 0.26.0's `EstimateSmoother` does not re-emit an
///   unchanged estimate, so `Event::PeerStats` (1 s cadence, see
///   `host_rtc_config`) renews freshness when its
///   `egress_loss_fraction` is `Some`. That field is
///   `TwccSendRegister::loss(1 s)`: it filters to packets with a
///   recv_report inside the last second, so `Some` -- including
///   exactly 0.0 loss -- proves TWCC feedback arrived for recently
///   sent packets, while `None` proves nothing and renews nothing.
///   The estimate it renews is the one already *measured* through
///   the TWCC path above (`last_estimate_kbps`); `PeerStats.bwe_tx`
///   (the retained `last_estimate`, preset before any feedback) and
///   the retained RTT are never used as evidence. Feedback with no
///   measured estimate on record (preset/REMB/activation edge only)
///   renews nothing -- vacuous renewal is impossible here.
///
/// A producer change under the same layer tag is handled the same
/// way at routing time (see `admit`): only a decodable AU of the
/// new producer's generation opens the stream again.
#[derive(Debug)]
struct LayerSelector {
    rates: LayerRates,
    /// Layer whose bitstream this peer is actually decoding.
    current: Layer,
    /// Switch in flight: only a decodable AU of this layer passes
    /// to complete it (a pending promotion additionally keeps the
    /// current Low flowing until that commit -- see `would_admit`).
    pending: Option<Layer>,
    /// Producer generation whose decodable AU completes `pending`
    /// (learned from the first AU of the target layer seen while
    /// pending; `None` until one arrives). `0`/unstamped AUs never
    /// set it.
    pending_producer: Option<u64>,
    /// Producer generation this peer is decoding on `current`
    /// (the last committed AU's producer). `None` until a stamped AU
    /// has been committed.
    current_producer: Option<u64>,
    below_since: Option<u64>,
    headroom_since: Option<u64>,
    /// Last moment evidence was fresh: a measurable TWCC update, or
    /// recent-feedback renewal (`on_peer_stats_feedback`) paired with
    /// the already-measured estimate. Tick expiry clears it together
    /// with the estimate, and feedback arriving after a >5 s gap
    /// (before any tick) invalidates it the same way, so feedback
    /// alone can never resurrect an expired sample.
    last_evidence_ms: Option<u64>,
    last_estimate_kbps: Option<u32>,
    /// TWCC *capability* state, mirroring str0m's own
    /// `bwe_last_event` can_probe flag: true once a `can_probe: true`
    /// event has been seen, until a `can_probe: false` event. It is
    /// changed ONLY by those TWCC event edges (`on_twcc`), never by
    /// sample freshness (`tick`/`on_sample`): str0m re-emits its
    /// retained-estimate edge only on its false->true transition, so
    /// a sample gap with capability still true makes the next
    /// `can_probe: true` a fresh measurable update (whose window
    /// restarts via the >5 s gap rule), not a new edge. Conversely
    /// the activation edge carries no sample, so a `tick` right
    /// after it sees no fresh sample -- and must not re-arm the edge,
    /// or every event separated by a tick would be discarded as an
    /// edge and no window could ever start.
    twcc_capable: bool,
    /// Recovery gate: the hub dropped an AU this peer was entitled
    /// to because its local queue was full, or a pending switch was
    /// cancelled back to the current layer after its tail frames
    /// were dropped (see `set_rates`). AUs already queued ahead of
    /// the loss stay queued in order, but no new AU passes
    /// (`would_admit`) until a decodable AU of the effective layer
    /// is actually enqueued (`commit_admit` clears this); freeing
    /// queue space alone does not reopen the gate.
    awaiting_decodable: bool,
    /// TWCC proof complete (10 s at >=125% of high): a promotion is
    /// due but NOT begun. The hub may begin it (`begin_switch`) only
    /// when the 70% upload budget also fits the increase, atomically
    /// under the peers lock (see `Hub::try_promote`); until then this
    /// peer stays on Low and keeps probing. Cleared when the proof
    /// is lost (sample expiry/invalidation, estimate below headroom,
    /// high layer gone, decode-pressure activation) or when the
    /// switch begins.
    promotion_ready: bool,
    /// Decode-pressure gate (1.4): set by the viewer's own sustained
    /// decode-cost signal on this peer's control channel, cleared only
    /// by that viewer's later recovery signal. While set, this source
    /// never promotes the peer: activation invalidates any headroom
    /// window/proof at the edge and no TWCC headroom accumulates
    /// while the gate is active (`promotion_ready` stays false and
    /// `try_promote` refuses); setting it on a High peer begins the
    /// Low demotion at once, and setting it during a pending
    /// promotion cancels that switch back to Low (releasing its
    /// reserved budget increase). Clearing it switches nothing by
    /// itself and is the observable relief after which a NEW TWCC
    /// window may start: promotion still needs that fresh full 1.2
    /// proof (no time spent under pressure counts toward it) and the
    /// 1.3 budget authorization. This still cannot distinguish, from
    /// Low-side signals alone (relief + TWCC headroom), a viewer
    /// whose High decode genuinely recovered from one whose Low is
    /// merely cheap while High remains expensive under the same
    /// load -- both look identical until re-promotion. That
    /// ambiguity is NOT resolved by guessing: relief + fresh TWCC
    /// proof + budget still promote, but a promotion that decode
    /// pressure demotes again within
    /// [`DECODE_PROMO_FAIL_WINDOW_MS`] of its first delivered AU
    /// grows this peer's retry backoff (see the `promo_*` fields),
    /// so a viewer whose High decode never recovered stops paying
    /// a full-price High attempt every relief cycle. Survives
    /// `set_rates` (a producer/rate
    /// update is not evidence about this viewer's decoder), like the
    /// producer gate.
    decode_pressure: bool,
    /// Decode-retry backoff state (per peer, never persisted; a new
    /// peer's selector starts at zero -- the first attempt is never
    /// delayed). `promo_fail_streak` counts CONSECUTIVE quick
    /// failures (see [`DECODE_PROMO_FAIL_WINDOW_MS`]) in the current
    /// sequence; `promo_retry_after_ms` is the failure-anchored
    /// deadline before which `Hub::try_promote` refuses this peer's
    /// next promotion (the TWCC proof may already be complete by
    /// then -- the deadline only gates authorization, it never
    /// creates eligibility). The streak resets after
    /// [`DECODE_PROMO_RECOVER_MS`] of continuous High since the
    /// stint's first delivered AU with no intervening pressure
    /// application (`high_pressure_seen`); any other interruption
    /// of High keeps the streak untouched.
    promo_fail_streak: u32,
    promo_retry_after_ms: Option<u64>,
    /// A Low->High promotion was begun (`begin_switch` from Low)
    /// and not yet resolved: resolved by its first decodable AU
    /// feeding `promo_first_au_ms`, by a cancel before delivery
    /// (pressure/`set_rates` -- never counted), by the demotion
    /// back to Low committing, or by the 60 s recovery above.
    /// Admission/forced High never sets it, so it can never count
    /// as a failed promotion.
    promo_attempt_open: bool,
    /// Delivery instant (caller-supplied monotonic ms, the peer
    /// loop's clock) of the open promotion's first decodable AU.
    promo_first_au_ms: Option<u64>,
    /// Delivery instant of the current High stint's first
    /// decodable AU (admission, forced, promotion, or a cancelled
    /// demotion resumed via `awaiting_decodable`). Anchors the
    /// 60 s recovery; cleared when a demotion begins.
    high_since_ms: Option<u64>,
    /// Decode pressure was applied during the current High stint
    /// (e.g. held with no Low layer to demote to): that stint can
    /// never grant the 60 s recovery, however long it lasts.
    high_pressure_seen: bool,
}

impl LayerSelector {
    fn new(rates: LayerRates) -> Self {
        let preferred = rates.preferred();
        Self {
            rates,
            current: preferred,
            // Like UsableLayer's initial selection: the first AU this
            // peer may receive is the preferred layer's decodable one.
            pending: Some(preferred),
            pending_producer: None,
            current_producer: None,
            below_since: None,
            headroom_since: None,
            last_evidence_ms: None,
            last_estimate_kbps: None,
            twcc_capable: false,
            awaiting_decodable: false,
            promotion_ready: false,
            decode_pressure: false,
            promo_fail_streak: 0,
            promo_retry_after_ms: None,
            promo_attempt_open: false,
            promo_first_au_ms: None,
            high_since_ms: None,
            high_pressure_seen: false,
        }
    }

    /// Selector starting on `layer` (admission choice): current and
    /// pending are that layer, so the first AU admitted is its
    /// decodable one. A layer that does not exist in `rates` falls
    /// back to the preferred layer (admission only chooses layers
    /// present in `rates`, so this is just belt-and-braces).
    fn new_on(rates: LayerRates, layer: Layer) -> Self {
        let mut s = Self::new(rates);
        if rates.contains(layer) {
            s.current = layer;
            s.pending = Some(layer);
        }
        s
    }

    /// (Re)start this not-yet-streaming peer on `layer` at fresh
    /// `rates`: the admission revalidation at insertion point. No AU
    /// has been routed to this peer yet, so producer/evidence state
    /// resets cleanly and the first decodable AU of `layer` opens
    /// the stream.
    fn set_initial_layer(&mut self, rates: LayerRates, layer: Layer) {
        self.rates = rates;
        self.current = layer;
        self.pending = Some(layer);
        self.pending_producer = None;
        self.current_producer = None;
        self.below_since = None;
        self.headroom_since = None;
        self.promotion_ready = false;
        self.awaiting_decodable = false;
        // Not-yet-streaming peer: no promotion has begun or been
        // delivered, so no backoff state can exist yet either --
        // reset it with the rest for a clean insertion.
        self.promo_fail_streak = 0;
        self.promo_retry_after_ms = None;
        self.promo_attempt_open = false;
        self.promo_first_au_ms = None;
        self.high_since_ms = None;
        self.high_pressure_seen = false;
    }

    /// Bitrate (kbps) this peer contributes to the upload budget
    /// right now: a pending promotion already counts the high rate
    /// (the increase is reserved before the IDR is requested, so no
    /// concurrent admission/promotion can spend it), while a pending
    /// demotion keeps counting the layer still in use until the
    /// drop is confirmed at its decodable AU. Encoding both layers
    /// is not network traffic: only the layer routed to this one
    /// receiver counts, once.
    fn accounted_kbps(&self) -> u32 {
        match self.pending {
            Some(Layer::High) if self.current == Layer::Low => self
                .rates
                .kbps(Layer::High)
                .or_else(|| self.rates.kbps(self.current))
                .unwrap_or(0),
            _ => self
                .rates
                .kbps(self.current)
                .or_else(|| self.rates.kbps(self.effective()))
                .unwrap_or(0),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))] // read by the selector tests
    fn current(&self) -> Layer {
        self.current
    }

    /// Layer the peer should be receiving now (switch target while one
    /// is in flight): where IDR requests must aim.
    fn effective(&self) -> Layer {
        self.pending.unwrap_or(self.current)
    }

    fn sample_fresh(&self, now_ms: u64) -> bool {
        self.last_evidence_ms
            .is_some_and(|t| now_ms.saturating_sub(t) <= LAYER_SAMPLE_MAX_AGE_MS)
    }

    /// `(minimum, desired)` handed to str0m's BWE (`set_bitrate`):
    /// minimum is ALWAYS zero -- no layer-proportional padding floor.
    /// str0m's pacer otherwise pads sustained traffic up to
    /// `min(minimum, estimate)` per peer whenever media is active
    /// (in a static screen: pure upload waste, worst in single-layer
    /// sessions). With zero minimum only str0m's automatic 50 kbit/s
    /// target remains (NAT/RTX keepalive), and pacing at
    /// `1.1 x estimate` is untouched.
    ///
    /// Desired is STABLE and independent of `current`/`pending`:
    /// with both layers encoded it is 125% of high (the promotion
    /// goal), floored at the low layer's rate; in a
    /// single-layer session it is that sole layer's rate; with no
    /// layer encoded there is no range. Deliberately NOT raised on
    /// demotion: in str0m 0.26.0 `ProbeControl::handle_timeout`
    /// consumes a desired increase first
    /// (`prev_desired.replace(desired)`) before the pending queue,
    /// the cause-based probe gate (overuse / loss-limited suppress
    /// probing -- a different notion from the transport-capability
    /// `BweKind::Twcc.can_probe` flag) and the initial phase, so a
    /// one-shot rise at `begin_switch(Low)` either dies there --
    /// after which identical desired blocks `maybe_allocation`
    /// forever -- or, when already probeable, fires its burst into
    /// the very congestion that caused the drop, before Low's IDR
    /// lands. Holding desired constant removes that edge
    /// (`desired <= prev` never allocation-probes) and leaves
    /// discovery to the native controller, driven by estimator
    /// state alone: no BWE reset, no periodic desired swapping, no
    /// probe created by a switch of ours. Desired is also not a
    /// probe ceiling in str0m: clusters are capped at 2x desired
    /// and several kinds target multiples of the estimate instead.
    ///
    /// Native cadence in str0m 0.26.0 (`bwe/probe/control.rs`),
    /// whenever the estimator cause permits probing at all
    /// (`DelayBasedLimited` or loss-limited-but-increasing):
    /// initial clusters once at startup (3x and 6x the estimate,
    /// capped at 2x desired), then exponential follow-ups while the
    /// estimate keeps reaching >=70% of the last probe (target 2x
    /// estimate, 1.575x when loss-increasing, rounds spaced by the
    /// 1 s wait-for-result); periodic ALR probes every >=5 s while
    /// application-limited, at 2x desired; large-drop recovery only
    /// in ALR or within 3 s after ALR exit and within 5 s of the
    /// drop, at 85% of the pre-drop estimate; and, outside ALR, a
    /// stagnant probe at 2x estimate once the estimate has been
    /// unchanged for >=15 s (at most once per 15 s) while desired
    /// exceeds it. Limit to measure in 2.1: outside ALR there is a
    /// dead zone -- e.g. on Low at 2.5 Mbps with the estimate pinned
    /// by AIMD at 1.5x observed throughput (3.75 Mbps, i.e. sending
    /// is ~67% of the estimate, just above ALR's 65% media
    /// threshold) no ALR probe fires, so recovered headroom is only
    /// re-discovered by the 15 s stagnant probe (plus exponential
    /// follow-ups if the estimate actually climbs), on top of this
    /// selector's own 10 s promotion window. Real recovery latency
    /// is measured with a shaper in 2.1, not asserted here.
    fn bwe_range(&self) -> Option<(u32, u32)> {
        let desired = match (self.rates.high_kbps, self.rates.low_kbps) {
            (Some(high), Some(low)) => LayerRates::headroom_kbps(high).max(low),
            (Some(high), None) => high,
            (None, Some(low)) => low,
            (None, None) => return None,
        };
        Some((0, desired.max(1)))
    }

    /// Drop all sample evidence: both sustain windows and the sample
    /// freshness clock. Used when probing is lost (`can_probe: false`)
    /// and at the probing activation edge, neither of which carries a
    /// measurement (see the type docs).
    fn invalidate_samples(&mut self) {
        self.below_since = None;
        self.headroom_since = None;
        self.promotion_ready = false;
        self.last_evidence_ms = None;
        self.last_estimate_kbps = None;
    }

    /// One measurable TWCC sample (kbps): a consecutive
    /// `can_probe: true` update, already past the activation edge.
    /// Returns the switch target when this sample completes a sustain
    /// window. Expiry is applied *before* the new sample overwrites
    /// `last_evidence_ms`: a sample arriving after a >5 s gap with no
    /// intervening `tick` (and no `can_probe: false` edge) restarts
    /// both windows instead of completing them on data nobody
    /// measured in between.
    fn on_sample(&mut self, estimate_kbps: u32, now_ms: u64) -> Option<Layer> {
        if !self.sample_fresh(now_ms) {
            self.below_since = None;
            self.headroom_since = None;
            self.promotion_ready = false;
        }
        self.last_evidence_ms = Some(now_ms);
        self.last_estimate_kbps = Some(estimate_kbps);
        self.evaluate(now_ms)
    }

    /// One TWCC event, classified by the evidence it can carry (see
    /// the type docs): `can_probe: false` invalidates immediately,
    /// the first `can_probe: true` after an inactive period is the
    /// activation edge (initial/retained estimate, not evidence),
    /// and only consecutive `can_probe: true` updates are measurable.
    fn on_twcc(&mut self, estimate_kbps: u32, can_probe: bool, now_ms: u64) -> Option<Layer> {
        if !can_probe {
            self.invalidate_samples();
            self.twcc_capable = false;
            return None;
        }
        if !self.twcc_capable {
            self.twcc_capable = true;
            self.invalidate_samples();
            return None;
        }
        self.on_sample(estimate_kbps, now_ms)
    }

    /// One str0m egress-estimate event, bound straight into the policy
    /// (`run_peer` feeds every `Event::EgressBitrateEstimate` here):
    /// TWCC is classified by `on_twcc`; REMB never proves local
    /// probing, so it feeds no window and returns no switch (it may
    /// still be shown as the peer's reported BWE by the caller).
    /// `#[non_exhaustive]` kinds are ignored the same way.
    fn on_bwe_kind(&mut self, kind: &BweKind, now_ms: u64) -> Option<Layer> {
        match kind {
            BweKind::Twcc {
                estimate,
                can_probe,
            } => self.on_twcc((estimate.as_u64() / 1000) as u32, *can_probe, now_ms),
            _ => None,
        }
    }

    /// Recent-feedback renewal from `Event::PeerStats` (`run_peer`
    /// feeds every stats event here with only its
    /// `egress_loss_fraction`): `Some` (including 0.0) proves TWCC
    /// feedback for packets sent in the last second
    /// (`TwccSendRegister::loss` filters `recv_report.is_some()`
    /// inside the window), so the already-measured estimate stays
    /// fresh and its sustain window keeps counting through
    /// `EstimateSmoother` silence -- the estimate was measured when
    /// its TWCC event arrived, and feedback demonstrably continues.
    /// `None` renews nothing (tick expiry then owns invalidation).
    /// No measured estimate on record (preset, REMB, activation edge
    /// alone) or probing lost (`can_probe: false`): renews nothing,
    /// so retained `bwe_tx`/RTT can never fabricate a sample. A gap
    /// over 5 s with no intervening tick invalidates the held estimate
    /// and returns `None` (exactly what `tick` expiry would do):
    /// recent feedback proves packets are flowing again, but it is
    /// not a new measurement, so it must never resurrect the expired
    /// estimate -- only the next measurable TWCC update resumes
    /// evidence (`on_sample`, whose gap rule restarts the windows).
    /// Renewal here therefore never touches `twcc_capable`, which
    /// changes only on TWCC event edges.
    fn on_peer_stats_feedback(
        &mut self,
        egress_loss_fraction: Option<f32>,
        now_ms: u64,
    ) -> Option<Layer> {
        if egress_loss_fraction.is_none() || !self.twcc_capable {
            return None;
        }
        self.last_estimate_kbps?;
        if !self.sample_fresh(now_ms) {
            self.invalidate_samples();
            return None;
        }
        self.last_evidence_ms = Some(now_ms);
        self.evaluate(now_ms)
    }

    /// 60 s continuous-High recovery: clears streak/deadline and
    /// resolves any open promotion. Settled High only (a pending
    /// demotion already interrupted the stint); `checked_sub`
    /// keeps incoherent clocks from recovering. Called from
    /// `tick`, `evaluate`, and the head of `set_decode_pressure`.
    fn resolve_high_recovery(&mut self, now_ms: u64) {
        if self.current != Layer::High || self.pending.is_some() || self.high_pressure_seen {
            return;
        }
        let Some(since) = self.high_since_ms else {
            return;
        };
        let recovered = now_ms
            .checked_sub(since)
            .is_some_and(|d| d >= DECODE_PROMO_RECOVER_MS);
        if !recovered {
            return;
        }
        self.promo_fail_streak = 0;
        self.promo_retry_after_ms = None;
        self.promo_attempt_open = false;
        self.promo_first_au_ms = None;
    }

    /// Local retry filter for `run_peer`: proof ready and retry
    /// deadline (if any) reached. Pure read -- clears nothing;
    /// `Hub::try_promote` still revalidates under its locks.
    fn promotion_authorization_due(&self, now_ms: u64) -> bool {
        self.promotion_ready
            && self
                .promo_retry_after_ms
                .is_none_or(|deadline| now_ms >= deadline)
    }

    /// Periodic expiry check (peer loop): a sample that went stale
    /// resets both windows instead of letting them complete on data
    /// nobody is measuring anymore. Expiry owns ONLY sample validity
    /// (`invalidate_samples`): it never touches `twcc_capable`,
    /// which changes only on TWCC event edges. In particular the
    /// tick `run_peer` runs right after the activation edge (which
    /// left no sample) expires nothing and must not re-arm that
    /// edge; and after a >5 s silence the next `can_probe: true` is
    /// still str0m's fresh-update arm (capability never went false),
    /// measurable with its window restarted by `on_sample`'s gap
    /// rule (or by the expiry here if a tick already ran).
    fn tick(&mut self, now_ms: u64) -> Option<Layer> {
        self.resolve_high_recovery(now_ms);
        if !self.sample_fresh(now_ms) {
            self.invalidate_samples();
            return None;
        }
        self.evaluate(now_ms)
    }

    /// The hub dropped, for this peer alone, an AU that
    /// `would_admit` had passed because the peer's local queue was
    /// full: that AU is lost from this peer's chain, so every later
    /// AU depends on a gap until a decodable AU is enqueued.
    /// AUs already in the peer's channel are preserved ahead of
    /// the recovery AU; they are not touched here.
    fn note_hub_overflow(&mut self) {
        self.awaiting_decodable = true;
    }

    fn evaluate(&mut self, now_ms: u64) -> Option<Layer> {
        // A settled High may have crossed the 60 s recovery mark
        // since the last tick (sample/feedback paths land here
        // without an intervening tick in some interleavings).
        self.resolve_high_recovery(now_ms);
        if self.pending.is_some() || !self.sample_fresh(now_ms) {
            if !self.sample_fresh(now_ms) {
                self.promotion_ready = false;
            }
            return None;
        }
        // Decode-pressure belt: a High peer still decoding High while
        // its gate is set (gate set while the Low layer did not exist,
        // which has since appeared) demotes on the next evaluation.
        // The normal path is `set_decode_pressure`, which demotes (or
        // cancels a pending promotion) at signal time; this only covers
        // a gate that could not act when it was set.
        if self.decode_pressure && self.current == Layer::High {
            if self.rates.low_kbps.is_none() {
                self.below_since = None;
                self.headroom_since = None;
                self.promotion_ready = false;
                return None;
            }
            return self.begin_switch(Layer::Low);
        }
        let estimate = self.last_estimate_kbps?;
        let high = self.rates.high_kbps?;
        match self.current {
            Layer::High => {
                // A peer on High can never have a promotion due: any
                // stale flag (e.g. left by a forced Low -> High switch)
                // dies here instead of making `run_peer` spin on
                // `Hub::try_promote` every iteration.
                self.promotion_ready = false;
                self.headroom_since = None;
                if self.rates.low_kbps.is_none() {
                    self.below_since = None;
                    return None;
                }
                // No demotion to a rate that is not lower: when the
                // budget-capped applied High has dipped to/below
                // the sister Low's rate, switching to Low would
                // raise (or merely match) this peer's wire rate
                // instead of relieving congestion. Stay on High;
                // the decode-pressure path above is unaffected (it
                // trades resolution, not bitrate).
                if self.rates.low_kbps.is_some_and(|low| low >= high) {
                    self.below_since = None;
                    return None;
                }
                if estimate < high {
                    let since = *self.below_since.get_or_insert(now_ms);
                    if now_ms.saturating_sub(since) >= LAYER_DOWN_SUSTAIN_MS {
                        return self.begin_switch(Layer::Low);
                    }
                } else {
                    self.below_since = None;
                }
                None
            }
            Layer::Low => {
                self.below_since = None;
                // Decode gate (1.4): while pressure is active NO
                // headroom accumulates -- the window is held cleared
                // (activation already invalidated it; this belt makes
                // a sample/tick under the gate unable to re-open it),
                // so the TWCC window can only start at the first
                // evaluation after the gate clears (observable
                // relief) and must then run its full sustain there.
                if self.decode_pressure {
                    self.headroom_since = None;
                    self.promotion_ready = false;
                    return None;
                }
                if u64::from(estimate) * 100 >= u64::from(high) * LAYER_HEADROOM_PCT {
                    let since = *self.headroom_since.get_or_insert(now_ms);
                    if now_ms.saturating_sub(since) >= LAYER_UP_SUSTAIN_MS {
                        // TWCC proof complete: mark the promotion due
                        // (edge return, once) WITHOUT beginning it. The
                        // hub begins the switch only when the upload
                        // budget fits the increase (`Hub::try_promote`,
                        // under the peers lock); until then the peer
                        // stays on Low, keeps probing, and the tick
                        // retries authorization whenever budget frees.
                        let edge = !self.promotion_ready;
                        self.promotion_ready = true;
                        return edge.then_some(Layer::High);
                    }
                } else {
                    self.headroom_since = None;
                    self.promotion_ready = false;
                }
                None
            }
        }
    }

    /// Apply decode pressure (idempotent). Activation cancels a
    /// pending promotion or demotes settled High (owing a Low IDR;
    /// no switch when Low is absent) and invalidates TWCC proof;
    /// clearing never switches. This is the ONLY counting path: it
    /// counts when demoting a begun promotion delivered within
    /// [`DECODE_PROMO_FAIL_WINDOW_MS`] (`checked_sub`, so a
    /// `now_ms` earlier than delivery never counts). BWE and
    /// `set_rates` demotions resolve the attempt without counting.
    fn set_decode_pressure(&mut self, active: bool, now_ms: u64) -> Option<Layer> {
        self.decode_pressure = active;
        if !active {
            return None;
        }
        // Recovery first: a stint that already crossed 60 s
        // without pressure is a recovered sequence before this
        // application taints it (and this demote, landing >10 s
        // after delivery, counts neither way regardless).
        self.resolve_high_recovery(now_ms);
        if self.current == Layer::High {
            // This stint can no longer grant recovery, even when
            // no Low exists for the demotion below to land on.
            self.high_pressure_seen = true;
        }
        // Edge invalidation (see above): no headroom window or
        // promotion proof survives into the pressure episode, and
        // `evaluate` keeps it from re-opening while active. Repeat
        // applications re-assert the same cleared state.
        self.headroom_since = None;
        self.promotion_ready = false;
        if self.pending == Some(Layer::High) {
            if !self.rates.contains(Layer::Low) {
                // No Low to cancel/retarget to: hold the gate only
                // and leave the pending High standing (sole layer).
                return None;
            }
            if self.current == Layer::High {
                // Initial pending, not a promotion: current IS
                // High and no AU has been committed yet. Retarget
                // the pending selection itself to Low, so only a
                // decodable Low AU opens this peer's stream. The
                // admission High layer resolving here is never a
                // promotion attempt, so nothing can count.
                self.pending = Some(Layer::Low);
                self.pending_producer = None;
                self.below_since = None;
                self.headroom_since = None;
                self.promo_attempt_open = false;
                self.promo_first_au_ms = None;
                self.high_since_ms = None;
                self.awaiting_decodable = true;
                return Some(Layer::Low);
            }
            // Pending promotion from Low: cancel it back to Low.
            // Blocked BEFORE its first decodable AU: the attempt
            // resolves here and never counts as a quick failure
            // (the streak and any standing retry deadline are
            // untouched -- this attempt simply did not happen).
            self.pending = None;
            self.pending_producer = None;
            self.below_since = None;
            self.headroom_since = None;
            self.promo_attempt_open = false;
            self.promo_first_au_ms = None;
            self.awaiting_decodable = true;
            return Some(Layer::Low);
        }
        if self.current == Layer::High && self.pending.is_none() {
            // Only counting path: settled High that was a begun
            // promotion delivered within the fail window. Verdict
            // computed before `begin_switch` resolves the attempt;
            // applied only if the demotion actually begins.
            let quick_failure = self.promo_attempt_open
                && self.promo_first_au_ms.is_some_and(|t| {
                    now_ms
                        .checked_sub(t)
                        .is_some_and(|d| d <= DECODE_PROMO_FAIL_WINDOW_MS)
                });
            let started = self.begin_switch(Layer::Low);
            if started.is_some() && quick_failure {
                self.promo_fail_streak = self.promo_fail_streak.saturating_add(1);
                self.promo_retry_after_ms =
                    Some(now_ms.saturating_add(decode_promo_backoff_ms(self.promo_fail_streak)));
            }
            return started;
        }
        None
    }

    /// End the current High stint and resolve any open promotion
    /// attempt WITHOUT touching the failure streak/deadline: the
    /// stint clock is re-stamped only by the next decodable High AU
    /// actually enqueued (`commit_admit`), never carried across an
    /// interruption. Shared by the demotion in `begin_switch` and
    /// the forced retargets in `set_rates` that skip it, so neither
    /// path can leave a stale timestamp or attempt behind.
    fn clear_high_stint(&mut self) {
        self.promo_attempt_open = false;
        self.promo_first_au_ms = None;
        self.high_since_ms = None;
        self.high_pressure_seen = false;
    }

    fn begin_switch(&mut self, target: Layer) -> Option<Layer> {
        // The decode gate refuses promotion switches outright (the
        // accounting-level refusal is `try_promote`'s; this keeps any
        // other caller from beginning one either).
        if target == Layer::High && self.decode_pressure {
            return None;
        }
        if self.pending.is_some() || target == self.current || !self.rates.contains(target) {
            return None;
        }
        self.pending = Some(target);
        self.pending_producer = None;
        self.below_since = None;
        self.headroom_since = None;
        self.promotion_ready = false;
        // Promotion from Low opens an attempt; demotion resolves
        // it and ends the High stint, streak untouched (the
        // pressure path precomputes any quick-failure verdict).
        match target {
            Layer::High => {
                self.promo_attempt_open = true;
                self.promo_first_au_ms = None;
            }
            Layer::Low => self.clear_high_stint(),
        }
        Some(target)
    }

    /// Explicit viewer focus ask (etapa 3, 2.2): switch this track
    /// to `target` because the viewer focused it (alta) or unfocused
    /// it (baixa) — user intent, not BWE proof. The decode-pressure
    /// gate still refuses alta outright (the viewer's own decode
    /// telemetry outranks its focus click), a missing target layer
    /// refuses, and an in-flight switch to the other layer is
    /// RETARGETED (the newest click wins; the retargeted pending
    /// selection is owed its own IDR). Returns the layer an IDR is
    /// owed for when a switch is (being) begun; `None` when already
    /// settled on the target or refused.
    fn request_layer_explicit(&mut self, target: Layer) -> Option<Layer> {
        if target == Layer::High && self.decode_pressure {
            return None;
        }
        if !self.rates.contains(target) {
            return None;
        }
        if self.pending == Some(target) {
            return Some(target);
        }
        if self.pending.is_none() && target == self.current {
            return None;
        }
        if self.pending.is_some() {
            // Retarget the in-flight switch to the newest ask.
            self.pending = Some(target);
            self.pending_producer = None;
            self.below_since = None;
            self.headroom_since = None;
            self.promotion_ready = false;
            match target {
                Layer::High => {
                    self.promo_attempt_open = self.current == Layer::Low;
                    self.promo_first_au_ms = None;
                }
                Layer::Low => self.clear_high_stint(),
            }
            // The tail frames of the abandoned target were dropped
            // while pending: only a decodable AU of the new target
            // reopens this peer (recovery gate + its IDR ask).
            self.awaiting_decodable = true;
            return Some(target);
        }
        self.begin_switch(target)
    }

    /// `request_layer_explicit` plus its settled/begun/refused
    /// verdict, snapshot immediately before the mutation under
    /// this same guard (callers hold it across both): a pending
    /// IDR committing between a separate settled-read and this
    /// mutation settles the selector first, so the ask reads
    /// `Settled` (continuity) here instead of a stale `Refused`.
    /// Settled wins over a refusal return (sole-layer pressure
    /// hold): the layer is already being received, so its first
    /// written AU still acks the generation.
    fn request_layer_explicit_outcome(&mut self, target: Layer) -> FocusAskOutcome {
        let was_settled = self.pending.is_none() && self.current == target;
        let begun = self.request_layer_explicit(target);
        if was_settled {
            FocusAskOutcome::Settled
        } else if let Some(layer) = begun {
            FocusAskOutcome::Begun(layer)
        } else {
            FocusAskOutcome::Refused
        }
    }

    /// Encoded layers changed (session start, runtime encoder fallback):
    /// adopt the new rates, retargeting an in-flight switch whose layer
    /// vanished. When the current layer still exists the switch is
    /// CANCELLED back to it -- but recovery is only complete at the
    /// next decodable AU (IDR+SPS/PPS) of that layer: the overflow
    /// gate (`awaiting_decodable`) is armed and an IDR is owed
    /// (`Some(current)`), so P-frames must not resume on the mere
    /// cancellation. (On a cancelled demotion the old layer's tail
    /// was dropped while pending, breaking the chain outright; on
    /// a cancelled promotion Low kept flowing, and the gate is the
    /// same conservative re-opening -- queued AUs ahead of the
    /// recovery AU are preserved in order either way.) Otherwise
    /// the switch is forced to the
    /// sole/preferred layer. Returns the target an IDR must be
    /// requested for, when one is owed.
    ///
    /// A layer update alone neither creates nor clears a producer
    /// gate: when the effective layer still exists this returns with
    /// `pending`/`pending_producer` untouched, so a gate armed on
    /// delivery (first AU of a substitute producer, see
    /// `observe_producer`) survives the control loop's ~1 s-later
    /// `set_available_layers`. Producer identity is not part of the
    /// rates, and cancelling a switch here keeps `current_producer`:
    /// once the decodable recovery AU lands, the next AU of a
    /// different producer is gated at routing time as usual.
    fn set_rates(&mut self, rates: LayerRates) -> Option<Layer> {
        let was_active = !self.rates.is_empty();
        if rates.is_empty() {
            self.rates = rates;
            if was_active || self.pending.is_some() || self.current != Layer::Low {
                self.current = Layer::Low;
                self.pending = None;
                self.pending_producer = None;
                self.current_producer = None;
                self.below_since = None;
                self.headroom_since = None;
                self.last_evidence_ms = None;
                self.last_estimate_kbps = None;
                self.awaiting_decodable = false;
                self.promotion_ready = false;
                self.promo_attempt_open = false;
                self.promo_first_au_ms = None;
                self.clear_high_stint();
            }
            return None;
        }
        if !was_active {
            // A track that was absent/disabled just became available: start
            // a fresh forced selection at its preferred layer (or Low while
            // decode pressure is active) and owe an IDR for it.
            self.rates = rates;
            let target = if self.decode_pressure && rates.contains(Layer::Low) {
                Layer::Low
            } else if rates.contains(self.current) {
                self.current
            } else {
                rates.preferred()
            };
            self.current = target;
            self.pending = Some(target);
            self.pending_producer = None;
            self.current_producer = None;
            self.below_since = None;
            self.headroom_since = None;
            self.last_evidence_ms = None;
            self.last_estimate_kbps = None;
            self.awaiting_decodable = false;
            self.promotion_ready = false;
            self.promo_attempt_open = false;
            self.promo_first_au_ms = None;
            self.clear_high_stint();
            return Some(target);
        }
        let previous_high = self.rates.high_kbps;
        self.rates = rates;
        // A higher high rate raises the promotion threshold (125% of
        // it): any headroom window/proof accumulated against the
        // previous threshold no longer proves the new one -- clear
        // `headroom_since`/`promotion_ready` BEFORE the early return
        // below (this peer may sit on Low, whose effective layer
        // still exists) and before a `try_promote` racing this update
        // can authorize on the stale proof. The sample itself is
        // retained (`last_estimate_kbps`/`last_evidence_ms`): the
        // next evaluation can start a NEW window for the new
        // threshold at that moment, without crediting the time
        // already spent towards the old one. A decrease needs no
        // invalidation (the old proof was stricter), and an unchanged
        // rate (the control loop's repeated updates) clears nothing.
        let high_increased = rates
            .high_kbps
            .is_some_and(|new| previous_high.is_none_or(|old| new > old));
        if high_increased {
            self.headroom_since = None;
            self.promotion_ready = false;
        }
        if !self.rates.contains(Layer::High) {
            // Without a high layer no promotion can be due.
            self.promotion_ready = false;
        }
        // A promotion already BEGUN (`current == Low`, pending High,
        // increase reserved and IDR requested) is NOT covered by the
        // proof clearing above: the switch would otherwise complete
        // at the new rate with no 125%-of-new-high proof and no
        // budget recheck, its accounted rate jumping to the new high
        // unchecked. Cancel it safely while Low still exists: back to
        // Low with the same chain-recovery protocol as a cancelled
        // switch below (only a decodable Low AU reopens new P-frames;
        // an IDR is owed), the
        // reserved increase released at once, and a NEW TWCC proof +
        // budget authorization required for the new rate. Without Low
        // there is nowhere safe to cancel to: the pending switch
        // stands (sole-layer accounting has no alternative).
        if high_increased
            && self.current == Layer::Low
            && self.pending == Some(Layer::High)
            && self.rates.contains(Layer::Low)
        {
            self.pending = None;
            self.pending_producer = None;
            self.below_since = None;
            self.headroom_since = None;
            self.promotion_ready = false;
            // A rates cancel before delivery is never a decode
            // failure: the attempt resolves, the streak stands.
            self.promo_attempt_open = false;
            self.promo_first_au_ms = None;
            self.awaiting_decodable = true;
            return Some(Layer::Low);
        }
        // Decode-pressure gate held while Low did not exist: Low
        // appearing demotes now, without waiting for a TWCC
        // evaluation (the gate is the viewer's sustained decode
        // cost, not a network measurement, so sample freshness
        // must not strand this peer on High). The initial pending
        // `(High, Some(High))` retargets pending itself to Low; a
        // stable High begins the switch; a pending promotion from
        // Low is cancelled the same way `set_decode_pressure` does.
        if self.decode_pressure && self.rates.contains(Layer::Low) {
            match (self.current, self.pending) {
                (Layer::High, Some(Layer::High)) => {
                    self.pending = Some(Layer::Low);
                    self.pending_producer = None;
                    self.below_since = None;
                    self.headroom_since = None;
                    self.promotion_ready = false;
                    self.awaiting_decodable = true;
                    return Some(Layer::Low);
                }
                (Layer::High, None) => return self.begin_switch(Layer::Low),
                (Layer::Low, Some(Layer::High)) => {
                    // Gate-held cancel of a begun promotion, same
                    // as `set_decode_pressure`'s: before delivery,
                    // never counted (this fallback path never
                    // counts either way -- see there).
                    self.pending = None;
                    self.pending_producer = None;
                    self.below_since = None;
                    self.headroom_since = None;
                    self.promotion_ready = false;
                    self.promo_attempt_open = false;
                    self.promo_first_au_ms = None;
                    self.awaiting_decodable = true;
                    return Some(Layer::Low);
                }
                _ => {}
            }
        }
        if self.rates.contains(self.effective()) {
            return None;
        }
        // Forced retarget/cancellation below: any TWCC promotion proof
        // belongs to the layer arrangement that just vanished (e.g. a
        // forced Low -> High switch must not leave `promotion_ready`
        // stuck true spinning `try_promote` on a High peer).
        self.promotion_ready = false;
        self.below_since = None;
        self.headroom_since = None;
        self.pending_producer = None;
        // This forced retarget/cancel skips `begin_switch`, so it
        // must end the High stint and resolve any open promotion
        // attempt itself -- streak/deadline untouched (rates never
        // count, and a cancelled pending promotion from Low resolves
        // the same way). A High resumed afterwards, whether this
        // cancels back to it below or its first decodable AU
        // completes the forced switch, earns a fresh stint clock
        // only at that AU actually enqueued (`commit_admit`), never
        // the interrupted stint's timestamp: while awaiting that AU
        // there is no clock to recover on, and no stale
        // `promo_first_au_ms` for a later pressure demote to count.
        self.clear_high_stint();
        if self.rates.contains(self.current) {
            self.pending = None;
            // The dropped tail frames broke the chain: stay closed
            // until a decodable AU of the current layer is routed.
            self.awaiting_decodable = true;
            return Some(self.current);
        }
        let target = self.rates.preferred();
        self.pending = Some(target);
        if target == self.current {
            None
        } else {
            Some(target)
        }
    }

    /// Record the producer of an AU of the pending target layer
    /// before the routing decision for that same AU (the hub calls
    /// this serialized with delivery, under the peers lock). The
    /// first target AU fixes `pending_producer`; a later AU from a
    /// newer generation (a producer change while pending) moves it
    /// forward, while an older generation (the suppressed sibling
    /// in flight) never moves it back. Returns whether the pending
    /// producer moved forward to this AU's producer.
    fn observe_producer(&mut self, layer: Layer, producer: u64) -> bool {
        if producer == 0 || self.pending != Some(layer) {
            return false;
        }
        match self.pending_producer {
            None => {
                self.pending_producer = Some(producer);
                true
            }
            Some(known) if producer > known => {
                self.pending_producer = Some(producer);
                true
            }
            Some(_) => false,
        }
    }

    /// Hub routing decision for one AU, without mutating anything:
    /// true when this peer may receive it (the hub still has to pass
    /// its local queue limit before `commit_admit`). While a switch
    /// is pending only the target's decodable AU from the pending
    /// producer passes to complete it; every other AU (target
    /// P-frames, headerless keyframes, a straggler of the previous
    /// producer) is dropped for this peer alone -- with ONE
    /// continuation exception: a pending PROMOTION (current Low,
    /// pending High) keeps admitting the current Low layer, under
    /// the ordinary settled producer rules, until the decodable
    /// High AU actually commits the switch. The focused source
    /// therefore stays visible on Low during the IDR-gate wait
    /// instead of freezing; after the commit `current` is High
    /// and superseded Low AUs are dropped like any other layer,
    /// so no mixture is ever enqueued past the transition. A
    /// pending demotion has no such exception: the old layer's
    /// tail is dropped while its Low IDR is owed. With no switch
    /// pending, an AU of the current layer from a *different*
    /// producer than the one being decoded (the runtime-fallback
    /// substitute under the same tag) passes only when decodable
    /// (IDR+SPS+PPS): its P-frames reference a chain this receiver
    /// never got. Producer `0` (unstamped) cannot prove a change
    /// and behaves as before.
    ///
    /// On top of that, the hub-overflow gate (`note_hub_overflow`)
    /// blocks every non-decodable AU -- P-frames and headerless
    /// keyframes alike -- until a decodable AU of the effective
    /// layer is actually enqueued; a decodable AU still has to
    /// pass the layer/pending/producer rules below to do so. The
    /// gate binds the Low continuation too: while it is armed only
    /// a decodable Low AU reopens the chain (and `commit_admit`
    /// then clears it without completing the pending promotion).
    fn would_admit(&self, layer: Layer, producer: u64, decodable: bool) -> bool {
        if self.rates.is_empty() {
            return false;
        }
        if self.awaiting_decodable && !decodable {
            return false;
        }
        if let Some(target) = self.pending {
            if layer == target && decodable {
                return producer == 0
                    || self.pending_producer.is_none_or(|known| producer == known);
            }
            // Pending-promotion continuation: current Low keeps
            // flowing until the decodable High AU commits.
            if target == Layer::High && layer == Layer::Low && self.current == Layer::Low {
                return match (producer, self.current_producer) {
                    (0, _) | (_, None) => true,
                    (producer, Some(current)) if producer == current => true,
                    _ => decodable,
                };
            }
            return false;
        }
        if layer != self.current {
            return false;
        }
        match (producer, self.current_producer) {
            (0, _) | (_, None) => true,
            (producer, Some(current)) if producer == current => true,
            _ => decodable,
        }
    }

    /// Commit an AU the hub actually enqueued: completes a pending
    /// switch at its decodable target AU, tracks the producer, and
    /// reopens the overflow gate. A Low AU admitted under the
    /// pending-promotion continuation commits WITHOUT completing
    /// the switch (it only tracks the current producer and may
    /// clear the overflow gate); superseded Low AUs after the
    /// High commit never reach here. `now_ms` (peer's monotonic
    /// clock) stamps High stints (`promo_first_au_ms` only for a
    /// begun promotion); completing to Low ends the stint.
    fn commit_admit(
        &mut self,
        layer: Layer,
        producer: u64,
        decodable: bool,
        now_ms: u64,
    ) -> Option<Layer> {
        // Only an actually-enqueued decodable AU reopens the hub
        // overflow gate (callers commit only after a successful
        // enqueue; a queue-full drop never reaches here). Remember
        // whether recovery was owed so the caller can re-publish the
        // effectively routed layer once this AU lands.
        let was_awaiting = self.awaiting_decodable;
        if decodable {
            self.awaiting_decodable = false;
        }
        if self.pending == Some(layer) && decodable {
            self.current = layer;
            self.pending = None;
            self.pending_producer = None;
            self.below_since = None;
            self.headroom_since = None;
            // Completing a switch (begun or forced) consumes any
            // promotion proof: on High it would be stale, on Low a
            // fresh proof window must earn the next promotion.
            self.promotion_ready = false;
            match layer {
                Layer::High => {
                    self.high_since_ms = Some(now_ms);
                    self.high_pressure_seen = self.decode_pressure;
                    if self.promo_attempt_open {
                        self.promo_first_au_ms = Some(now_ms);
                    }
                }
                Layer::Low => self.clear_high_stint(),
            }
            if producer != 0 {
                self.current_producer = Some(producer);
            }
            return Some(layer);
        }
        // Settled tracking, plus the pending-promotion
        // continuation: a decodable Low AU of a NEW producer
        // admitted while High is pending becomes the producer
        // being decoded on Low, so its following P-frames pass
        // the producer gate instead of waiting for the next IDR.
        if (self.pending.is_none() || self.pending == Some(Layer::High))
            && layer == self.current
            && producer != 0
        {
            self.current_producer = Some(producer);
        }
        if was_awaiting && decodable && layer == self.current {
            // Recovery AU: re-publish `current`. A High resumed by
            // a cancelled demotion has no stint clock; this AU
            // starts its 60 s recovery. Not a begun promotion:
            // attempt state stays as the cancel left it.
            if layer == Layer::High && self.high_since_ms.is_none() {
                self.high_since_ms = Some(now_ms);
                self.high_pressure_seen = self.decode_pressure;
            }
            return Some(layer);
        }
        None
    }

    /// `observe_producer` + `would_admit` + `commit_admit` in one
    /// step, for callers that deliver unconditionally (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    fn admit(&mut self, layer: Layer, producer: u64, decodable: bool, now_ms: u64) -> bool {
        self.observe_producer(layer, producer);
        if !self.would_admit(layer, producer, decodable) {
            return false;
        }
        self.commit_admit(layer, producer, decodable, now_ms);
        true
    }
}

/// Tuned production host config: H.264 High 4.2 (both constraint
/// patterns) + Opus, TWCC BWE on with the preset as initial estimate
/// (str0m then also runs its leaky-bucket pacer at the estimate), and
/// unsmoothed estimates for the per-peer layer policy's own sustained
/// windows. Used by `Hub::accept_offer` and pinned by the negotiation
/// tests, so the tested config is the shipped one.
pub(crate) fn host_rtc_config(preset_kbps: u32) -> RtcConfig {
    let mut cfg = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        // BWE/TWCC + pacing ON (was `enable_bwe(None)`): without it there
        // is no egress estimate and no pacer. The backlog this could
        // create is bounded in `run_peer` (SendQueue shedding) and at
        // the hub (per-peer queue cap), so a congested peer sheds its
        // own inter-frames instead of lagging everyone.
        .enable_bwe(Some(Bitrate::kbps(u64::from(preset_kbps.max(1)))))
        .set_bwe_smoothing(false)
        .set_stats_interval(Some(Duration::from_secs(1)));
    add_h264_high_4_2(&mut cfg);
    cfg
}

/// How an offer reached the host (answerer) or was generated (native viewer):
/// the route alone selects the ICE gathering policy, never the SDP or token.
/// LAN HTTP is same-network, so server-reflexive candidates can only add the
/// ~1.5 s STUN wait (2.3); MQTT may cross networks/NAT, so reflexive
/// gathering stays on there when eligible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OfferRoute {
    /// Offer posted to the host's HTTP LAN endpoint (`POST /offer`).
    LanHttp,
    /// Offer carried by the MQTT brokers (fixed room or ephemeral invite).
    Mqtt,
}

impl OfferRoute {
    /// Whether this route attempts STUN to learn server-reflexive candidates.
    pub(crate) fn collects_reflexive_candidates(self) -> bool {
        matches!(self, OfferRoute::Mqtt)
    }
}

/// One in-flight admission's budget reservation: peer `id` is being
/// negotiated (STUN/SDP) onto `layer` at `kbps`, counted against the
/// 70% upload budget from reservation until the peer registers
/// (conversion under the peers lock) or the reservation is released
/// (negotiation failure, ejection at revalidation, spawn failure).
#[derive(Clone, Copy, Debug)]
struct Reservation {
    id: u64,
    layer: Layer,
    kbps: u32,
    /// Reserved webcam layer+kbps when this peer's offer negotiates
    /// a webcam MID (etapa 3, 2.1); `None` for screen-only peers.
    webcam: Option<(Layer, u32)>,
    /// Whether the screen track was negotiated at all (etapa 3,
    /// 2.1). A webcam-only reservation carries `has_screen: false`
    /// with `layer`/`kbps` unused (0), so screen repricing and
    /// accounting never price a track this peer does not have.
    has_screen: bool,
}

pub struct Hub {
    peers: Mutex<Vec<Peer>>,
    /// In-flight admissions (`accept_offer` between slot reservation
    /// and registration). Lock order hub-wide: `peers` ->
    /// `reservations` -> `layers` -> `layer_sel` -> `initial_idr`
    /// (a leaf: taken alone or after `layer_sel`, never before it)
    /// -> `info`; the reservations lock is only ever taken under
    /// `peers` (or alone as a leaf on guard drop), so admission,
    /// insertion conversion and promotion authorization serialize on
    /// `peers` and can never double-count or overrun the budget.
    /// Selector updates that retarget a peer and the coalescer
    /// classification that follows them are taken under the same
    /// `layer_sel` guard (see `apply_rates_to_registered` and
    /// `initial_request_effective`), so a retarget can never slip
    /// between a peer loop reading its effective layer and
    /// registering that read with the coalescer.
    reservations: Mutex<Vec<Reservation>>,
    /// Lock-free peer count so 60 fps video and 50 Hz audio skip locking/allocating with 0 viewers.
    peer_count: AtomicUsize,
    /// Names kicked this session: refused on (auto-)reconnect.
    banned: Mutex<Vec<String>>,
    /// Private: only names the streamer accepted get in; the others wait in `pending`.
    pub private: AtomicBool,
    allowed: Mutex<Vec<String>>,
    /// Names knocking (and when they last asked): their viewer asks again every few seconds.
    pending: Mutex<Vec<(String, Instant)>>,
    /// Media-admission gate shared with whoever arbitrates this hub's
    /// transmitter slot (owner/self lease or remote grant client):
    /// offers are only admitted while it is open, checked both at
    /// reservation and again at insertion under the peers lock, so an
    /// offer that entered before the grant was lost cannot register a
    /// peer after `close_all`. Leaf lock (`peers` -> `reservations`
    /// -> `media_gate`), held only to clone the `Arc`. Open by default
    /// (legacy/plain hubs); sessions wire their admission gate in
    /// before any listener starts.
    media_gate: Mutex<Arc<AtomicBool>>,
    next_id: AtomicU64,
    pub max_peers: Mutex<usize>,
    /// Upload budget in kbps (0 = unknown, rely on BWE only).
    pub upload_kbps: Mutex<u32>,
    pub preset_kbps: Mutex<u32>,
    on_keyframe: KeyframeFn,
    /// Per-layer keyframe callback (registered by the session once the
    /// pipeline's encoders exist); `None` falls back to `on_keyframe`.
    on_keyframe_layer: Mutex<Option<LayerKeyframeFn>>,
    /// Webcam-track twin of `on_keyframe_layer` (etapa 3, 2.1): its
    /// encoders have their own IDR gates, asked only for webcam
    /// layers; `None` never falls back to the screen callback.
    on_keyframe_webcam_layer: Mutex<Option<LayerKeyframeFn>>,
    /// Which tracks this session actually sends (`(screen, webcam)`;
    /// etapa 3, 2.1). Defaults to screen-only so legacy sessions and
    /// tests keep their exact behaviour until the session declares
    /// both tracks. Read at offer assignment/admission, so a peer
    /// is never priced for a track the sender does not have.
    sender_tracks: Mutex<(bool, bool)>,
    /// EFFECTIVE layers actually being encoded `(layer, kbps)`: the
    /// titular layer at the rate the session control loop has actually
    /// requested from its encoder (budget-capped, hysteresis-filtered;
    /// see `set_applied_titular_kbps`), the sister layer at its nominal
    /// configured rate. This is what admission, reservations, selector
    /// accounting and BWE thresholds price against. Set from the
    /// pipeline's encoder state at start/fallback (the plain
    /// `set_available_layers` resets it to nominal there; the control
    /// loop's atomic `set_available_layers_with_applied` instead
    /// publishes the titular's real applied/initial rate in the same
    /// snapshot, preserving it across a sister retirement) and
    /// refreshed on runtime fallback. Peers admitted
    /// before/without it get the preset-derived default from `Hub::new`.
    /// Lock order: `peers` before `layers` (peer registration and layer
    /// updates are serialized on `peers`, so a peer registering during
    /// STUN/SDP always snapshots the layers its insertion is atomic
    /// with -- see `insert_peer_reserved` and `set_available_layers`).
    layers: Mutex<Vec<(Layer, u32)>>,
    /// NOMINAL configured layers `(layer, kbps)` -- the rates the
    /// encoders were configured with (for a runtime-fallback titular:
    /// the software nominal ceiling, independent of its clamped
    /// initial rate), untouched by the control loop's applied-rate
    /// publishing. Only `target_kbps` reads these (as the
    /// recovery ceiling): without them a budget-capped sole-Low
    /// session could never climb back to its nominal rate when the
    /// upload recovers, because the effective Low rate would be the
    /// cap itself. Updated together with `layers`, in the same
    /// atomic snapshot, in `set_layers_snapshot` only.
    nominal_layers: Mutex<Vec<(Layer, u32)>>,
    /// EFFECTIVE webcam layers `(layer, kbps)` — the twin of
    /// `layers` for the webcam track (etapa 3, 2.1), empty until the
    /// session declares a webcam pipeline. Combined with the screen
    /// rates by admission/accounting, never substituted for them.
    webcam_layers: Mutex<Vec<(Layer, u32)>>,
    /// NOMINAL webcam layers (recovery ceilings), twin of
    /// `nominal_layers` for the webcam track.
    webcam_nominal_layers: Mutex<Vec<(Layer, u32)>>,
    qpc: QpcClock,
    /// First-image cohort state (see [`InitialIdrCoalescer`]).
    initial_idr: Mutex<InitialIdrCoalescer>,
    /// Webcam-track twin of `initial_idr`: first-image cohorts are
    /// per (track, layer), so a webcam cohort never spends the
    /// screen encoder gate's window (and vice versa).
    webcam_initial_idr: Mutex<InitialIdrCoalescer>,
    /// Last IDR emission instant per (track, layer) — slot
    /// `track*2 + layer` (Screen=0/Webcam=1, High=0/Low=1), stamped
    /// in `send_video_track` for every keyframe AU the encoders
    /// actually emit, before any peer-count/gate early-out. This is
    /// the hub-side mirror of each encoder `IdrGate`'s emission
    /// clock (the gate restarts only on emission, at most one IDR
    /// per [`IDR_MIN_INTERVAL_MS`](crate::media::encoder::IDR_MIN_INTERVAL_MS)
    /// per layer), and it snapshots when the gate window open
    /// for a focus ask (see `focus_gate_open_at`); the wait
    /// classification itself is decided at delivery on the
    /// sending path (see `focus_delivery_wait`). Leaf lock:
    /// taken alone, never held across callbacks.
    last_idr_emitted: Mutex<[Option<Instant>; 4]>,
    created: Instant,
}

fn idr_slot(track: Track, layer: Layer) -> usize {
    (match track {
        Track::Screen => 0,
        Track::Webcam => 1,
    }) * 2
        + match layer {
            Layer::High => 0,
            Layer::Low => 1,
        }
}

pub(crate) fn has_name(list: &[String], name: &str) -> bool {
    list.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// Slot reservation guard: releases the budget reservation, and
/// (while the cohort registration is still armed) unregisters the
/// peer from first-image coalescing. Armed at reservation; disarmed
/// only when the peer thread actually spawns (its exit then owns the
/// cleanup), so every early error return after reservation cancels
/// both registrations. In-flight slots need no separate counter:
/// the reservation record itself is counted, under the peers lock,
/// alongside the registered peers.
struct JoinGuard<'a> {
    armed: bool,
    cohort: Option<(&'a Hub, u64)>,
}
impl Drop for JoinGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Release the budget reservation too: every early error
            // after slot reservation (bad SDP, socket/spawn failure,
            // refused revalidation at insertion) frees the slot, the
            // cohort registration AND the accounted kbps. Idempotent:
            // insertion conversion already removed it on success.
            if let Some((hub, id)) = self.cohort {
                hub.release_reservation(id);
            }
        }
        if let Some((hub, id)) = self.cohort {
            hub.initial_gone(id);
        }
    }
}

impl Hub {
    pub fn new(
        preset_kbps: u32,
        upload_kbps: u32,
        max_peers: usize,
        on_keyframe: KeyframeFn,
    ) -> Arc<Self> {
        // Preset-derived default until the session reports the real
        // encoded layers: high at the preset rate, plus the capped low
        // sibling when the preset exceeds it (mirrors
        // `Preset::layer_plan`'s bitrate derivation). Effective and
        // nominal start identical.
        let default_layers = {
            let mut v = vec![(Layer::High, preset_kbps.max(1))];
            let low = (crate::media::encoder::SOFTWARE_LOW_BITRATE_BPS / 1000).min(preset_kbps);
            if low > 0 && low < preset_kbps {
                v.push((Layer::Low, low));
            }
            v
        };
        Arc::new(Self {
            peers: Mutex::new(Vec::new()),
            reservations: Mutex::new(Vec::new()),
            peer_count: AtomicUsize::new(0),
            banned: Mutex::new(Vec::new()),
            private: Default::default(),
            allowed: Mutex::new(Vec::new()),
            pending: Mutex::new(Vec::new()),
            media_gate: Mutex::new(Arc::new(AtomicBool::new(true))),
            next_id: AtomicU64::new(1),
            max_peers: Mutex::new(max_peers),
            upload_kbps: Mutex::new(upload_kbps),
            preset_kbps: Mutex::new(preset_kbps),
            on_keyframe,
            on_keyframe_layer: Mutex::new(None),
            on_keyframe_webcam_layer: Mutex::new(None),
            sender_tracks: Mutex::new((true, false)),
            layers: Mutex::new(default_layers.clone()),
            nominal_layers: Mutex::new(default_layers),
            webcam_layers: Mutex::new(Vec::new()),
            webcam_nominal_layers: Mutex::new(Vec::new()),
            qpc: QpcClock::new(),
            initial_idr: Mutex::new(InitialIdrCoalescer::default()),
            webcam_initial_idr: Mutex::new(InitialIdrCoalescer::default()),
            last_idr_emitted: Mutex::new([None; 4]),
            created: Instant::now(),
        })
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        self.peers
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.info.lock().unwrap().clone())
            .collect()
    }

    /// Registers a viewer with no connection behind it, only to draw the UI.
    /// The hub drops it on the next send once the returned guard is gone.
    #[cfg(test)]
    pub(crate) fn test_add_viewer(&self, info: PeerInfo) -> Box<dyn std::any::Any> {
        let (tx, rx) = std::sync::mpsc::channel();
        let selector = || Arc::new(Mutex::new(LayerSelector::new(LayerRates::default())));
        let mut peers = self.peers.lock().unwrap();
        peers.push(Peer {
            tx,
            info: Arc::new(Mutex::new(info)),
            queued_video: Arc::default(),
            needs_kf: Arc::default(),
            closed: Arc::default(),
            layer_sel: selector(),
            webcam_sel: selector(),
            has_webcam_mid: false,
            queued_webcam: Arc::default(),
            needs_kf_webcam: Arc::default(),
            started: Instant::now(),
        });
        self.peer_count.store(peers.len(), Relaxed);
        Box::new(rx)
    }

    pub fn len(&self) -> usize {
        self.peer_count.load(Relaxed)
    }

    /// Wires the shared media-admission gate: while the atomic is
    /// closed this hub admits no offer on any route (LAN HTTP, MQTT
    /// relay, joiner publisher) and `close_all` also drops every
    /// in-flight reservation, so admission and loss serialize on the
    /// peers lock.
    pub fn set_media_gate(&self, gate: Arc<AtomicBool>) {
        *self.media_gate.lock().unwrap() = gate;
    }

    /// The current media gate handle (the same atomic the admission
    /// owner flips when the grant is won/lost).
    pub fn media_gate_handle(&self) -> Arc<AtomicBool> {
        self.media_gate.lock().unwrap().clone()
    }

    /// Whether offers may be admitted right now (grant currently held).
    pub fn media_open(&self) -> bool {
        self.media_gate_handle().load(Relaxed)
    }

    /// Declare which tracks this session sends (`(screen, webcam)`;
    /// etapa 3, 2.1). Called by the session once its pipelines are
    /// up (a webcam pipeline that failed to start leaves the sender
    /// screen-only, loudly). Assignment of offered MIDs, admission
    /// pricing and the Opus gate all read this.
    pub fn set_sender_tracks(&self, screen: bool, webcam: bool) {
        *self.sender_tracks.lock().unwrap() = (screen, webcam);
    }

    /// `(has_screen, has_webcam)` for this sender (see
    /// `set_sender_tracks`).
    pub(crate) fn sender_tracks(&self) -> (bool, bool) {
        *self.sender_tracks.lock().unwrap()
    }

    pub(crate) fn has_screen_track(&self) -> bool {
        self.sender_tracks().0
    }

    /// Registers an admitted peer as still-connecting for first-image
    /// coalescing. Called at slot reservation in `accept_offer` -- before
    /// SDP parsing, STUN gathering or any socket work, with no lock held
    /// across the network -- so a peer that already holds a reserved slot
    /// blocks its cohort from the start instead of only appearing here
    /// after negotiation. Every path that drops the reservation without
    /// a running thread (guard drop on error, spawn failure) must call
    /// `initial_gone` for the same id; the thread exit path does too.
    fn initial_admitted(&self, id: u64, layer: Layer) {
        self.initial_idr.lock().unwrap().admitted(id, layer);
    }

    /// Webcam-track twin of `initial_admitted` (its own coalescer).
    fn initial_admitted_webcam(&self, id: u64, layer: Layer) {
        self.webcam_initial_idr.lock().unwrap().admitted(id, layer);
    }

    /// One initial-class ask from a really-ready peer for `layer` (see
    /// the coalescer): first request, pending re-ask, undelivered
    /// PLI/recovery -- one entry in that layer's cohort only.
    /// Production peer loops use `initial_request_effective` (atomic
    /// read + register); this explicit-layer form remains for tests.
    #[cfg_attr(not(test), allow(dead_code))]
    fn initial_request(&self, id: u64, layer: Layer) -> Initial {
        let now_ms = self.created.elapsed().as_millis() as u64;
        self.initial_idr.lock().unwrap().request(id, layer, now_ms)
    }

    /// Atomic initial-class ask for a peer loop: read the selector's
    /// effective layer AND register the ask in that layer's cohort
    /// under the SAME `layer_sel` guard (lock order
    /// `layer_sel` -> `initial_idr`, the hub-wide order; `peers` may
    /// already be held by callers on hub paths, never taken here).
    /// A concurrent hub retarget (`apply_rates_to_registered`, which
    /// holds the selector guard across `set_rates` + the coalescer
    /// migration) therefore serializes either entirely before this
    /// read -- the ask registers on the NEW layer -- or entirely
    /// after it -- the ask registers on the old layer; a retarget
    /// landing afterwards then either migrates that in-progress
    /// registration (the loop's next ask follows the new layer's
    /// cohort window) or, when the cohort was already consumed,
    /// owes the new layer's direct IDR request (fired after its
    /// locks drop).
    /// There is no interleaving where the loop registers a stale
    /// layer after the migration has already moved the registration.
    /// Both guards drop when this returns; the caller fires any
    /// `request_layer` callback only afterwards.
    fn initial_request_effective(
        &self,
        id: u64,
        sel: &Arc<Mutex<LayerSelector>>,
    ) -> (Layer, Initial) {
        let now_ms = self.created.elapsed().as_millis() as u64;
        let sel = sel.lock().unwrap();
        let layer = sel.effective();
        let initial = self.initial_idr.lock().unwrap().request(id, layer, now_ms);
        (layer, initial)
    }

    /// The peer no longer blocks its cohort (exit, failed admission, or
    /// connected without a negotiable video payload). Clears BOTH
    /// tracks' coalescers: a departed peer blocks neither cohort.
    fn initial_gone(&self, id: u64) {
        self.initial_gone_track(Track::Screen, id);
        self.initial_gone_track(Track::Webcam, id);
    }

    /// Per-track exclusion from a first-image cohort (a peer whose
    /// SCREEN section negotiated no video payload still blocks
    /// nothing in its webcam cohort, and vice versa).
    fn initial_gone_track(&self, track: Track, id: u64) {
        match track {
            Track::Screen => self.initial_idr.lock().unwrap().gone(id),
            Track::Webcam => self.webcam_initial_idr.lock().unwrap().gone(id),
        }
    }

    /// Webcam-track twin of `initial_request_effective` (same atomic
    /// read + register, its own coalescer).
    fn initial_request_effective_webcam(
        &self,
        id: u64,
        sel: &Arc<Mutex<LayerSelector>>,
    ) -> (Layer, Initial) {
        let now_ms = self.created.elapsed().as_millis() as u64;
        let sel = sel.lock().unwrap();
        let layer = sel.effective();
        if sel.rates.is_empty() {
            return (layer, Initial::Idle);
        }
        let initial = self
            .webcam_initial_idr
            .lock()
            .unwrap()
            .request(id, layer, now_ms);
        (layer, initial)
    }

    /// Time left until `layer`'s open cohort deferral cap expires, if
    /// any. `run_peer` caps its `recv_timeout` by this so the cap fires
    /// on time instead of overshooting by up to one extra 250 ms wake.
    fn initial_deadline_wait(&self, layer: Layer) -> Option<Duration> {
        let deadline_ms = self.initial_idr.lock().unwrap().deadline_ms(layer)?;
        let now_ms = self.created.elapsed().as_millis() as u64;
        Some(Duration::from_millis(deadline_ms.saturating_sub(now_ms)))
    }

    /// Webcam-track twin of `initial_deadline_wait`.
    fn initial_deadline_wait_webcam(&self, layer: Layer) -> Option<Duration> {
        let deadline_ms = self.webcam_initial_idr.lock().unwrap().deadline_ms(layer)?;
        let now_ms = self.created.elapsed().as_millis() as u64;
        Some(Duration::from_millis(deadline_ms.saturating_sub(now_ms)))
    }

    /// EFFECTIVE rates of the layers actually being encoded (titular
    /// at the applied rate, sister at nominal), for admission
    /// pricing of the chosen layer, new peers' selectors and the BWE
    /// `set_bitrate` range.
    pub(crate) fn layer_rates(&self) -> LayerRates {
        Self::rates_from_slice(&self.layers.lock().unwrap())
    }

    /// NOMINAL configured rates (encoder ceilings): the
    /// `target_kbps` recovery ceiling AND the admission/promotion
    /// floor -- a known budget that cannot hold the smallest
    /// nominal layer (the Low layer when it exists) admits nobody
    /// new, however far the titular's applied rate has dipped.
    /// Never announced as the applied/requested rate and never used
    /// for current accounting, which prices the effective rate.
    pub(crate) fn nominal_layer_rates(&self) -> LayerRates {
        Self::rates_from_slice(&self.nominal_layers.lock().unwrap())
    }

    /// EFFECTIVE rates of one track (see `layer_rates`).
    pub(crate) fn track_layer_rates(&self, track: Track) -> LayerRates {
        match track {
            Track::Screen => self.layer_rates(),
            Track::Webcam => Self::rates_from_slice(&self.webcam_layers.lock().unwrap()),
        }
    }

    /// NOMINAL rates of one track (see `nominal_layer_rates`).
    pub(crate) fn nominal_track_layer_rates(&self, track: Track) -> LayerRates {
        match track {
            Track::Screen => self.nominal_layer_rates(),
            Track::Webcam => Self::rates_from_slice(&self.webcam_nominal_layers.lock().unwrap()),
        }
    }

    fn rates_from_slice(layers: &[(Layer, u32)]) -> LayerRates {
        let mut rates = LayerRates::default();
        for (layer, kbps) in layers {
            match layer {
                Layer::High => rates.high_kbps = Some(*kbps),
                Layer::Low => rates.low_kbps = Some(*kbps),
            }
        }
        rates
    }

    /// Register a peer atomically with the layers snapshot: under the
    /// `peers` lock (the same lock `set_available_layers` serializes
    /// on), snapshot the currently encoded layers and retarget the
    /// peer's selector onto them before pushing it. A layers change
    /// landing between `accept_offer`'s build-time snapshot (before
    /// STUN/SDP) and this insertion therefore can never leave the new
    /// peer pending on a vanished layer with no recovery: it is
    /// inserted already on a layer that exists (or its forced
    /// retarget is returned so the caller asks for that layer's IDR).
    /// Also publishes the selector's effective layer as the peer's
    /// displayed layer. Lock order inside: peers -> layers ->
    /// layer_sel -> info, the hub-wide order. Returns the retarget an
    /// IDR is owed for (if the snapshot moved the selector) and the
    /// effective bitrate of that same snapshot, for resetting the new
    /// peer's initial BWE estimate atomically with registration.
    ///
    /// Test-only: production insertion always goes through
    /// `insert_peer_reserved` with the reservation `accept_offer`
    /// took before negotiation, so an unreserved insertion can
    /// never spend budget (or a slot) nobody accounted for.
    #[cfg(test)]
    fn insert_peer(&self, peer: Peer) -> (Option<Layer>, u32) {
        let mut peers = self.peers.lock().unwrap();
        let rates = Self::rates_from_slice(&self.layers.lock().unwrap());
        let effective_kbps = rates.effective_kbps(*self.preset_kbps.lock().unwrap());
        let retarget = {
            let mut sel = peer.layer_sel.lock().unwrap();
            let retarget = sel.set_rates(rates);
            peer.info.lock().unwrap().layer = Some(sel.effective().name().into());
            retarget
        };
        peers.push(peer);
        self.peer_count.store(peers.len(), Relaxed);
        (retarget, effective_kbps)
    }

    /// Release one in-flight admission's budget reservation (guard
    /// drop on early negotiation failure). Idempotent: conversion at
    /// insertion already removed it. When a reservation actually
    /// leaves, its freed budget may now fit a webcam previously skipped
    /// by registered peers, so reconsider them under the peers lock.
    fn release_reservation(&self, id: u64) {
        let targets = {
            let peers = self.peers.lock().unwrap();
            let mut reservations = self.reservations.lock().unwrap();
            let before = reservations.len();
            reservations.retain(|r| r.id != id);
            if reservations.len() == before {
                return;
            }
            self.reconsider_webcam_with_reservations(&peers, &mut reservations)
        };
        for target in targets {
            self.request_track_keyframe(Track::Webcam, target);
        }
    }

    /// Convert a reservation into a registered peer, revalidating
    /// availability and budget against the CURRENT upload and layer
    /// rates (both may have changed during STUN/SDP: upload updated
    /// by config/meter, runtime fallback removing a layer). Under
    /// the peers+reservations locks the reservation is removed and
    /// the peer inserted in the same critical section, so concurrent
    /// admissions/promotions see exactly one of them counted --
    /// never both, never neither. When the reserved layer vanished
    /// or no longer fits, the peer is admitted on the layer that
    /// does fit now (retarget returned for its IDR); when not even
    /// the smallest available layer fits (or the room filled/
    /// shrank), insertion is refused and the reservation stays
    /// released. Returns the retarget IDR owed (if the layer moved)
    /// and the inserted layer's rate (for the BWE reset).
    fn insert_peer_reserved(&self, peer: Peer, id: u64) -> Result<(Option<Layer>, u32), String> {
        let mut peers = self.peers.lock().unwrap();
        let mut reservations = self.reservations.lock().unwrap();
        let Some(pos) = reservations.iter().position(|r| r.id == id) else {
            // No reservation: refuse WITHOUT inserting -- the peer
            // holds no reserved slot/budget, so registering it here
            // would silently desync `peer_count`/accounted kbps
            // from every admission decision. Production always
            // arrives with the reservation taken in `accept_offer`.
            return Err("Admissão sem reserva orçamentária recusada.".into());
        };
        let reserved = reservations.remove(pos);
        let outcome = (|| -> Result<(Option<Layer>, u32), String> {
            // Revalidated under the peers+reservations locks, atomically
            // with the conversion: a grant lost (gate closed) or a
            // `close_all` that cleared reservations while STUN/SDP was in
            // flight can never leave this peer registered afterwards.
            if !self.media_open() {
                return Err("A transmissão não está admitida no momento.".into());
            }
            // Revalidate against CURRENT rates for exactly the tracks
            // this reservation negotiated (etapa 3, 2.1): the combined
            // choice prices screen+webcam against the one budget.
            let s_rates = Self::rates_from_slice(&self.layers.lock().unwrap());
            let s_nominal = Self::rates_from_slice(&self.nominal_layers.lock().unwrap());
            let w_rates = Self::rates_from_slice(&self.webcam_layers.lock().unwrap());
            let w_nominal = Self::rates_from_slice(&self.webcam_nominal_layers.lock().unwrap());
            let upload = *self.upload_kbps.lock().unwrap();
            let max = *self.max_peers.lock().unwrap();
            if peers.len() >= max {
                return Err(format!("A sala está cheia ({max} viewers)."));
            }
            let used = accounted_total(&peers, &reservations);
            let has_webcam_res = reserved.webcam.is_some() && peer.has_webcam_mid;
            // A screen+webcam offer reserved while the camera was OFF was
            // priced for screen only. If the camera became live during
            // STUN/SDP and this peer negotiated a webcam MID, reconcile
            // its webcam selector/accounting at admission completion,
            // within the same combined upload budget.
            let reconcile_webcam = !has_webcam_res && peer.has_webcam_mid && !w_rates.is_empty();
            let screen_choice = reserved.has_screen.then_some((s_rates, s_nominal));
            let webcam_choice =
                (has_webcam_res || reconcile_webcam).then_some((w_rates, w_nominal));
            let chosen = match choose_tracks(upload, used, screen_choice, webcam_choice) {
                Some(choice) => Some(choice),
                None if reconcile_webcam => choose_tracks(upload, used, screen_choice, None),
                None => None,
            };
            let Some((chosen_s, chosen_w)) = chosen else {
                return Err("O upload de quem transmite não comporta mais um viewer.".into());
            };
            let chosen_kbps = chosen_s.and_then(|l| s_rates.kbps(l)).unwrap_or(0);
            let retarget = if let Some(chosen) = chosen_s {
                let mut sel = peer.layer_sel.lock().unwrap();
                let before = sel.effective();
                sel.set_initial_layer(s_rates, chosen);
                peer.info.lock().unwrap().layer = Some(chosen.name().into());
                // The thread has not run yet, so its initial IDR will be
                // coalesced (and fired) in the FINAL layer's cohort:
                // migrate the reservation-time registration now, under
                // the same selector guard that just retargeted the
                // selector (peers -> reservations -> layer_sel ->
                // initial_idr), so no reader can observe the selector on
                // the new layer with the registration still on the old.
                // No IDR is requested here -- a pre-ICE ask would spend
                // the encoder gate's 1 s window before this peer can
                // receive anything.
                self.initial_idr.lock().unwrap().retargeted(id, chosen);
                (chosen != reserved.layer || before != chosen).then_some(chosen)
            } else {
                peer.layer_sel
                    .lock()
                    .unwrap()
                    .set_rates(LayerRates::default());
                peer.info.lock().unwrap().layer = None;
                None
            };
            if let Some(chosen) = chosen_w {
                // Webcam twin of the screen block above (its own selector
                // and coalescer; the peer loop's eligible initial ask
                // fires the final layer's cohort IDR). The caller reads
                // the effective layer back for its retarget IDR ask.
                if !has_webcam_res {
                    // Reconciled at insertion: the offer had not joined
                    // the webcam cohort while the camera was off.
                    self.initial_admitted_webcam(id, chosen);
                }
                let mut sel = peer.webcam_sel.lock().unwrap();
                sel.set_initial_layer(w_rates, chosen);
                peer.info.lock().unwrap().webcam_layer = Some(chosen.name().into());
                self.webcam_initial_idr
                    .lock()
                    .unwrap()
                    .retargeted(id, chosen);
            } else {
                peer.webcam_sel
                    .lock()
                    .unwrap()
                    .set_rates(LayerRates::default());
                peer.info.lock().unwrap().webcam_layer = None;
            }
            peers.push(peer);
            self.peer_count.store(peers.len(), Relaxed);
            Ok((retarget, chosen_kbps))
        })();
        match outcome {
            Ok(ok) => Ok(ok),
            Err(reason) => {
                // The reservation already left the accounting: the freed
                // budget may now fit a webcam skipped for registered peers,
                // even though this admission failed.
                let targets = self.reconsider_webcam_with_reservations(&peers, &mut reservations);
                drop(reservations);
                drop(peers);
                if !targets.is_empty() {
                    for target in targets {
                        self.request_track_keyframe(Track::Webcam, target);
                    }
                }
                Err(reason)
            }
        }
    }

    /// Authorize a TWCC-proven promotion (`promotion_ready`) against
    /// the upload budget, atomically with admissions and other
    /// promotions: everything runs under the `peers` lock, the same
    /// serialization point as reservation/conversion and routing
    /// commits, so two promotions (or a promotion and a new offer)
    /// can never spend the same saldo. Lock order peers ->
    /// reservations -> layer_sel matches every other path; the
    /// selector lock is only taken after the budget locks, never
    /// the reverse. On success the switch is begun BEFORE the
    /// caller requests the IDR and the peer's accounted rate
    /// becomes the high rate at once (reserved), until the decodable
    /// AU confirms it. Unknown upload (`0`) never promotes: a
    /// measured budget must fit the increase on top of the 1.2 TWCC
    /// proof. Returns `Some(High)` when begun.
    ///
    /// `now_ms` supplies the selector's caller clock and is only
    /// evaluated here, after every lock above is held: the proof is
    /// revalidated (sample freshness + estimate still >= 125% of the
    /// CURRENT high rate) at this atomic point, so a tick that read
    /// `promotion_ready` earlier cannot authorize on a sample that
    /// went stale -- or a threshold that rose (`set_rates` clears
    /// the proof, and the threshold check catches anything it
    /// missed) -- while this call waited on the peers lock. The
    /// closure must be a leaf (a clock read, no hub locks).
    fn try_promote(
        &self,
        peer_id: u64,
        sel: &Arc<Mutex<LayerSelector>>,
        now_ms: &dyn Fn() -> u64,
    ) -> Option<Layer> {
        self.try_promote_track(Track::Screen, peer_id, sel, now_ms)
    }

    /// Track-aware twin of `try_promote` (etapa 3, 2.1): the budget
    /// fit sums BOTH tracks of every other peer/reservation (the
    /// combined upload budget is never spent twice on the same
    /// capacity), plus the target peer's OTHER track, whose spend
    /// is real; only the promoting track's own current layer is
    /// excluded. The nominal floor is the promoting track's.
    fn try_promote_track(
        &self,
        track: Track,
        peer_id: u64,
        sel: &Arc<Mutex<LayerSelector>>,
        now_ms: &dyn Fn() -> u64,
    ) -> Option<Layer> {
        let peers = self.peers.lock().unwrap();
        let reservations = self.reservations.lock().unwrap();
        let upload = *self.upload_kbps.lock().unwrap();
        if upload == 0 {
            return None;
        }
        let budget = upload_budget_kbps(upload);
        // Nominal floor, same gate as admission: when the known
        // remaining budget cannot hold the smallest nominal layer (the Low
        // layer when it exists), no promotion is authorized either,
        // however far the titular's applied High rate has dipped
        // below that floor -- the peer stays on Low (existing
        // sessions are preserved, never switched by this gate).
        let nominal = self.nominal_track_layer_rates(track);
        let smallest_nominal = [nominal.high_kbps, nominal.low_kbps]
            .into_iter()
            .flatten()
            .min();
        // Accounted by everyone else (this peer's own current
        // contribution is added under its selector lock below). Both
        // tracks count: a peer's screen+webcam spend shares the one
        // upload budget. The target peer's OTHER track counts too
        // (it keeps spending while this track promotes); only its
        // promoting-track contribution is excluded.
        let mut others: u64 = reservations
            .iter()
            .map(|r| u64::from(r.kbps) + r.webcam.map(|(_, kbps)| u64::from(kbps)).unwrap_or(0))
            .sum();
        let mut found = false;
        for p in peers.iter() {
            let track_sel = match track {
                Track::Screen => &p.layer_sel,
                Track::Webcam => &p.webcam_sel,
            };
            let other_sel = match track {
                Track::Screen => &p.webcam_sel,
                Track::Webcam => &p.layer_sel,
            };
            let is_target = {
                let id = p.info.lock().unwrap().id;
                id == peer_id && Arc::ptr_eq(track_sel, sel)
            };
            if is_target {
                found = true;
                others += u64::from(other_sel.lock().unwrap().accounted_kbps());
            } else {
                others += u64::from(p.layer_sel.lock().unwrap().accounted_kbps())
                    + u64::from(p.webcam_sel.lock().unwrap().accounted_kbps());
            }
        }
        let saldo = budget.saturating_sub(others);
        if !found || smallest_nominal.is_some_and(|n| saldo < u64::from(n)) {
            return None;
        }
        let mut sel = sel.lock().unwrap();
        // Decode gate (1.4), revalidated at this atomic point like the
        // TWCC proof below: a pressure signal that landed while this
        // call waited on the peers lock must refuse the promotion (and
        // drop the due proof, which re-earns through `evaluate` once
        // the gate clears).
        if sel.decode_pressure {
            sel.promotion_ready = false;
            sel.headroom_since = None;
            return None;
        }
        // Decode-retry backoff: refuse new attempts until the
        // deadline, keeping the proof for revalidation below.
        // Composes with the budget fit; never grants eligibility.
        let now_ms = now_ms();
        if sel
            .promo_retry_after_ms
            .is_some_and(|retry_after| now_ms < retry_after)
        {
            return None;
        }
        if !sel.promotion_ready || sel.pending.is_some() || sel.current != Layer::Low {
            return None;
        }
        // Revalidate the proof under this lock, with the clock read
        // only now: stale sample -> invalidate exactly like tick
        // expiry; estimate below 125% of the current high (the rate
        // rose after the proof) -> drop the window and the proof.
        if !sel.sample_fresh(now_ms) {
            sel.invalidate_samples();
            return None;
        }
        let high = sel.rates.high_kbps?;
        let estimate = sel.last_estimate_kbps?;
        if u64::from(estimate) * 100 < u64::from(high) * LAYER_HEADROOM_PCT {
            sel.headroom_since = None;
            sel.promotion_ready = false;
            return None;
        }
        if others + u64::from(high) > budget {
            return None;
        }
        sel.begin_switch(Layer::High)
    }

    /// When `(track, layer)`'s IDR gate window opens, from the
    /// real emission clock stamped on the sending path
    /// (`send_video_track_at`): `Some(last_idr + 1 s)`, or `None`
    /// when no IDR was ever emitted (window open). This alone
    /// does NOT classify a focus wait -- an open window only
    /// means an IDR may be requested now, and a closed window
    /// does not prove a decodable AU cannot become available
    /// (settled continuity, spontaneous IDR). The peer loop
    /// snapshots this at ask time and classifies at delivery
    /// (see `focus_delivery_wait`).
    pub(crate) fn focus_gate_open_at(&self, track: Track, layer: Layer) -> Option<Instant> {
        let last = self.last_idr_emitted.lock().unwrap()[idr_slot(track, layer)];
        last.map(|t| t + Duration::from_millis(crate::media::encoder::IDR_MIN_INTERVAL_MS))
    }

    /// Authorize an explicit viewer focus ask (etapa 3, 2.2): user
    /// intent replaces the TWCC promotion proof, but the upload
    /// budget and the decode-pressure gate still bind. Alta needs
    /// the high rate to fit the 70% budget on top of every other
    /// peer/reservation and this peer's other track (unknown upload
    /// `0` allows the explicit ask — the viewer is looking at this
    /// track now, and admission already priced the session); baixa
    /// always fits. The switch itself is begun by
    /// `LayerSelector::request_layer_explicit` under the selector
    /// lock, and returns the settled/begun/refused verdict
    /// determined in the same selector-guard acquisition as the
    /// mutation itself. Lock order is unchanged (hub budget:
    /// peers -> reservations -> upload, then the target selector
    /// last): the settled snapshot is taken under that final
    /// guard and held across the budget/pressure checks and the
    /// `request_layer_explicit` mutation, so a pending IDR
    /// committing while the hub locks were being taken is seen
    /// as settled here — continuity, never a stale refusal.
    fn try_focus_track_outcome(
        &self,
        track: Track,
        peer_id: u64,
        sel: &Arc<Mutex<LayerSelector>>,
        target: Layer,
    ) -> FocusAskOutcome {
        if target == Layer::Low {
            return sel
                .lock()
                .unwrap()
                .request_layer_explicit_outcome(Layer::Low);
        }
        let peers = self.peers.lock().unwrap();
        let reservations = self.reservations.lock().unwrap();
        let upload = *self.upload_kbps.lock().unwrap();
        let budget = upload_budget_kbps(upload);
        let mut others: u64 = reservations
            .iter()
            .map(|r| u64::from(r.kbps) + r.webcam.map(|(_, kbps)| u64::from(kbps)).unwrap_or(0))
            .sum();
        let mut found = false;
        for p in peers.iter() {
            let track_sel = match track {
                Track::Screen => &p.layer_sel,
                Track::Webcam => &p.webcam_sel,
            };
            let other_sel = match track {
                Track::Screen => &p.webcam_sel,
                Track::Webcam => &p.layer_sel,
            };
            let is_target = {
                let id = p.info.lock().unwrap().id;
                id == peer_id && Arc::ptr_eq(track_sel, sel)
            };
            if is_target {
                found = true;
                others += u64::from(other_sel.lock().unwrap().accounted_kbps());
            } else {
                others += u64::from(p.layer_sel.lock().unwrap().accounted_kbps())
                    + u64::from(p.webcam_sel.lock().unwrap().accounted_kbps());
            }
        }
        // From here the target guard is held continuously to the
        // mutation; the settled snapshot cannot go stale inside
        // it (a commit needs this same guard).
        let mut sel = sel.lock().unwrap();
        let was_settled = sel.pending.is_none() && sel.current == target;
        if !found {
            // Not registered with the hub: no mutation (as before),
            // but a selector settled on the target still reads as
            // continuity under this guard, never as refused.
            return if was_settled {
                FocusAskOutcome::Settled
            } else {
                FocusAskOutcome::Refused
            };
        }
        if sel.decode_pressure {
            return if was_settled {
                FocusAskOutcome::Settled
            } else {
                FocusAskOutcome::Refused
            };
        }
        if upload > 0 {
            let Some(high) = sel.rates.high_kbps else {
                return if was_settled {
                    FocusAskOutcome::Settled
                } else {
                    FocusAskOutcome::Refused
                };
            };
            // Already accounted at High (settled or pending): the
            // ask spends nothing new.
            let already_high = sel.pending == Some(Layer::High)
                || (sel.pending.is_none() && sel.current == Layer::High);
            if !already_high && others + u64::from(high) > budget {
                return FocusAskOutcome::Refused;
            }
        }
        let begun = sel.request_layer_explicit(target);
        if was_settled {
            FocusAskOutcome::Settled
        } else if let Some(layer) = begun {
            FocusAskOutcome::Begun(layer)
        } else {
            FocusAskOutcome::Refused
        }
    }

    /// `(budget_kbps, accounted_kbps)` for stats: the 70% budget
    /// (`0` = unknown upload) and what is currently accounted
    /// (registered peers + in-flight reservations).
    pub(crate) fn budget_snapshot(&self) -> (u32, u32) {
        let peers = self.peers.lock().unwrap();
        let reservations = self.reservations.lock().unwrap();
        let upload = *self.upload_kbps.lock().unwrap();
        let budget = upload_budget_kbps(upload).min(u64::from(u32::MAX)) as u32;
        let used = accounted_total(&peers, &reservations).min(u64::from(u32::MAX)) as u32;
        (budget, used)
    }

    /// Reprice one in-flight reservation against `rates`: its layer
    /// at that layer's current (effective) rate, or the preferred
    /// layer at its rate when the reserved layer vanished (the layer
    /// insertion revalidation will retarget it to). Caller holds
    /// `peers` -> `reservations`.
    /// Track-aware twin: reprices only that track's reservation
    /// half (the other half keeps its reserved layer/rate).
    fn reprice_reservation_track(r: &mut Reservation, track: Track, rates: LayerRates) {
        match track {
            Track::Screen => {
                if !r.has_screen {
                    return;
                }
                if let Some(kbps) = rates.kbps(r.layer) {
                    r.kbps = kbps;
                } else {
                    let preferred = rates.preferred();
                    if let Some(kbps) = rates.kbps(preferred) {
                        r.layer = preferred;
                        r.kbps = kbps;
                    }
                }
            }
            Track::Webcam => {
                if rates.is_empty() {
                    r.webcam = None;
                    return;
                }
                if let Some((layer, kbps)) = r.webcam.as_mut() {
                    if let Some(k) = rates.kbps(*layer) {
                        *kbps = k;
                    } else {
                        let preferred = rates.preferred();
                        if let Some(k) = rates.kbps(preferred) {
                            *layer = preferred;
                            *kbps = k;
                        }
                    }
                }
            }
        }
    }

    /// Apply `rates` to every registered peer and reprice every
    /// in-flight reservation. Caller holds `peers` (and
    /// `reservations`) and has already stored the new layers
    /// snapshot. Each peer's selector guard is held across BOTH
    /// `set_rates` and the coalescer migration it may owe
    /// (`layer_sel` -> `initial_idr`, the hub-wide order): a peer
    /// loop's atomic initial ask (`initial_request_effective`, same
    /// order) serializes on the selector guard, so it can never
    /// register a stale layer after this migration has run, nor
    /// slip its registration into the gap between the two steps.
    /// Returns the deduped IDR targets owed, to be fired by the
    /// caller after every hub lock (and every selector guard here)
    /// drops. The peer id is read under `info` before the selector
    /// guard is taken, never while holding it.
    /// Track-aware twin of `apply_rates_to_registered` (etapa 3,
    /// 2.1): same atomicity, but only that track's selector,
    /// coalescer and reservation halves move. Peers that negotiated
    /// no such track carry empty rates there, so the update is a
    /// no-op for them (their selector stays empty).
    fn apply_rates_to_registered_track(
        &self,
        track: Track,
        peers: &[Peer],
        reservations: &mut [Reservation],
        rates: LayerRates,
    ) -> Vec<Layer> {
        for r in reservations.iter_mut() {
            Self::reprice_reservation_track(r, track, rates);
        }
        // Live webcam activation adds a real per-peer cost on top of
        // every screen/active webcam selector and reservation. Keep a
        // running accounted total so only peers that negotiated the
        // webcam MID activate, and only while the combined 70% upload
        // budget still fits (unknown upload `0` never gates).
        let webcam_upload = if track == Track::Webcam {
            *self.upload_kbps.lock().unwrap()
        } else {
            0
        };
        let webcam_budget = (webcam_upload != 0).then(|| upload_budget_kbps(webcam_upload));
        let mut used = if track == Track::Webcam {
            accounted_total(peers, reservations)
        } else {
            0
        };
        let mut targets: Vec<Layer> = Vec::new();
        for p in peers.iter() {
            let id = {
                let mut info = p.info.lock().unwrap();
                let id = info.id;
                if rates.is_empty() {
                    match track {
                        Track::Screen => info.layer = None,
                        Track::Webcam => info.webcam_layer = None,
                    }
                }
                id
            };
            let target = {
                let sel_arc = match track {
                    Track::Screen => &p.layer_sel,
                    Track::Webcam => &p.webcam_sel,
                };
                let mut sel = sel_arc.lock().unwrap();
                let applied = if track == Track::Webcam {
                    if !rates.is_empty() && !p.has_webcam_mid {
                        continue;
                    }
                    let before = sel.accounted_kbps();
                    if !rates.is_empty() && sel.rates.is_empty() {
                        let target = if sel.decode_pressure && rates.contains(Layer::Low) {
                            Layer::Low
                        } else if rates.contains(sel.current) {
                            sel.current
                        } else {
                            rates.preferred()
                        };
                        let cost = u64::from(rates.kbps(target).unwrap_or(0));
                        let fits =
                            webcam_budget.is_none_or(|budget| used.saturating_add(cost) <= budget);
                        if !fits {
                            continue;
                        }
                    }
                    let applied = sel.set_rates(rates);
                    let after = sel.accounted_kbps();
                    used = used
                        .saturating_sub(u64::from(before))
                        .saturating_add(u64::from(after));
                    applied
                } else {
                    sel.set_rates(rates)
                };
                applied.filter(|&target| {
                    let outcome = match track {
                        Track::Screen => self.initial_idr.lock().unwrap().retargeted(id, target),
                        Track::Webcam => self
                            .webcam_initial_idr
                            .lock()
                            .unwrap()
                            .retargeted(id, target),
                    };
                    // `Migrated` waits for the destination cohort's
                    // eligible moment whatever caused the retarget
                    // (fallback, decode pressure, rate change): the
                    // registration moved to `waiting` there and the
                    // peer loop -- still initial-class, not `Done` --
                    // re-asks with the new effective layer once it is
                    // really ready, so firing here would spend the
                    // destination encoder gate's 1 s window (pre-ICE,
                    // or ahead of still-connecting mates) and lock
                    // the cohort's own IDR out. The coalescer outcome,
                    // not a selector snapshot, decides: a selector
                    // whose initial `pending` was already consumed by
                    // an AU routed before `Connected` (and discarded
                    // by the peer thread) still migrates here.
                    // `Consumed` cannot re-ask (loop already `Done`)
                    // and `Unknown` may be a served peer absent from
                    // the coalescer that likewise never re-asks, so
                    // for both the hub owes the direct IDR. A
                    // `forgotten` peer is neither: admitted but never
                    // asked or served, it classifies `Migrated`, so
                    // no pre-ICE direct ask is fired for it here --
                    // its eligible loop ask fires the destination IDR.
                    outcome != RetargetOutcome::Migrated
                })
            };
            if let Some(target) = target
                && !targets.contains(&target)
            {
                targets.push(target);
            }
        }
        targets
    }

    /// Re-evaluate webcam activation for peers skipped for lack of
    /// upload budget after a peer/reservation left or budget was freed,
    /// even when the webcam rate snapshot itself did not change.
    /// Caller holds `peers`; reservations are taken here in hub lock
    /// order. Returns IDR targets to fire after dropping every lock.
    fn reconsider_webcam_after_budget_freed(&self, peers: &[Peer]) -> Vec<Layer> {
        let mut reservations = self.reservations.lock().unwrap();
        self.reconsider_webcam_with_reservations(peers, &mut reservations)
    }

    /// Shared body of `reconsider_webcam_after_budget_freed` for callers
    /// that already hold `peers` and `reservations` (hub lock order).
    fn reconsider_webcam_with_reservations(
        &self,
        peers: &[Peer],
        reservations: &mut [Reservation],
    ) -> Vec<Layer> {
        let rates = Self::rates_from_slice(&self.webcam_layers.lock().unwrap());
        if rates.is_empty() {
            return Vec::new();
        }
        self.apply_rates_to_registered_track(Track::Webcam, peers, reservations, rates)
    }

    /// The session reports the layers the pipeline is really encoding
    /// (at start and on runtime fallback): adopt them -- nominal AND
    /// effective, since a (re)created/fallback encoder starts at its
    /// configured rate -- in every peer's selector, repricing in-flight
    /// reservations, forcing a switch (with a deduped per-layer IDR
    /// request) for peers whose layer just vanished -- the
    /// single-layer software fallback therefore leaves every peer on
    /// that sole layer. This plain form resets every layer's
    /// effective rate to the given nominal:
    /// [`Hub::set_available_layers_with_applied`] is the form the
    /// control loop uses when the titular producer is unchanged and
    /// its applied rate must survive a layer-set change.
    #[cfg_attr(not(test), allow(dead_code))] // session uses the _with_applied form; tests pin this plain reset
    pub fn set_available_layers(&self, layers: &[(Layer, u32)]) {
        self.set_layers_snapshot(layers, None);
    }

    /// Like [`Hub::set_available_layers`], but the titular layer's
    /// EFFECTIVE rate is published in the same atomic snapshot as
    /// the nominal layers: `applied_titular` is the rate the titular
    /// encoder is really at in this tick (a preserved applied rate
    /// when the same producer stays titular across a sister-layer
    /// retirement, or the fallback substitute's real initial rate
    /// when the titular itself just fell back) -- clamped here to
    /// that layer's nominal ceiling, never announced above it. The
    /// nominal list remains the recovery ceiling `target_kbps`
    /// reads, so a sole-Low fallback whose initial rate sits below
    /// its nominal ceiling can still climb back when the budget
    /// recovers. Nominal snapshot, effective snapshot, peer
    /// selectors (BWE thresholds/range, accounting), reservation
    /// repricing and `budget_snapshot` therefore all reflect the
    /// same producer in the same tick; IDR asks owed by forced
    /// retargets are collected under the locks and fired only after
    /// every hub lock drops (no callback under a hub lock).
    pub(crate) fn set_available_layers_with_applied(
        &self,
        nominal_layers: &[(Layer, u32)],
        applied_titular: Option<(Layer, u32)>,
    ) {
        self.set_layers_snapshot(nominal_layers, applied_titular);
    }

    fn set_layers_snapshot(
        &self,
        nominal_layers: &[(Layer, u32)],
        applied_titular: Option<(Layer, u32)>,
    ) {
        self.set_layers_snapshot_track(Track::Screen, nominal_layers, applied_titular);
    }

    /// Webcam-track twin of `set_available_layers` (etapa 3, 2.1):
    /// publishes the webcam pipeline's layers to the webcam fields
    /// only — selectors, reservations and IDR asks of the screen
    /// track are untouched.
    #[cfg_attr(not(test), allow(dead_code))] // session publishes via the _with_applied form; tests pin this plain reset
    pub fn set_webcam_available_layers(&self, layers: &[(Layer, u32)]) {
        self.set_layers_snapshot_track(Track::Webcam, layers, None);
    }

    /// Webcam-track twin of `set_available_layers_with_applied`.
    pub(crate) fn set_webcam_available_layers_with_applied(
        &self,
        nominal_layers: &[(Layer, u32)],
        applied_titular: Option<(Layer, u32)>,
    ) {
        self.set_layers_snapshot_track(Track::Webcam, nominal_layers, applied_titular);
    }

    fn set_layers_snapshot_track(
        &self,
        track: Track,
        nominal_layers: &[(Layer, u32)],
        applied_titular: Option<(Layer, u32)>,
    ) {
        if nominal_layers.is_empty() && track != Track::Webcam {
            return;
        }
        let mut effective_layers = nominal_layers.to_vec();
        if let Some((layer, kbps)) = applied_titular
            && let Some((_, nominal_kbps)) = nominal_layers.iter().find(|(l, _)| *l == layer)
            && let Some(entry) = effective_layers.iter_mut().find(|(l, _)| *l == layer)
        {
            entry.1 = kbps.max(1).min((*nominal_kbps).max(1));
        }
        let rates = Self::rates_from_slice(&effective_layers);
        // Serialize with peer registration on the `peers` lock: update
        // both layers snapshots and apply the effective rates to
        // every registered peer while holding it, so a peer inserting
        // concurrently either lands before this update (and is
        // retargeted here) or after it (and snapshots the new layers
        // in `insert_peer_reserved`). No interleaving can strand a
        // peer on a vanished layer, and no reader can see the new
        // nominal ceiling with the stale effective rate (or the
        // reverse). IDR asks are collected (deduped per layer) and
        // fired after the locks drop, outside
        // `peers`/`layers`/`layer_sel`.
        let targets = {
            let peers = self.peers.lock().unwrap();
            let mut reservations = self.reservations.lock().unwrap();
            match track {
                Track::Screen => {
                    *self.layers.lock().unwrap() = effective_layers;
                    *self.nominal_layers.lock().unwrap() = nominal_layers.to_vec();
                }
                Track::Webcam => {
                    *self.webcam_layers.lock().unwrap() = effective_layers;
                    *self.webcam_nominal_layers.lock().unwrap() = nominal_layers.to_vec();
                }
            }
            self.apply_rates_to_registered_track(track, &peers, &mut reservations, rates)
        };
        for target in targets {
            self.request_track_keyframe(track, target);
        }
    }

    /// Publish the rate the session control loop has ACTUALLY
    /// requested from the titular layer's encoder (already clamped to
    /// that layer's nominal ceiling, hysteresis-filtered -- never a
    /// measured wire bitrate). Updates only that layer's EFFECTIVE
    /// rate: admission, in-flight reservations, registered selectors
    /// (accounting, BWE thresholds/range, demotion/promotion proof)
    /// and the CSV accounted snapshot all follow it, while the sister
    /// layer keeps its nominal rate and `nominal_layers` keeps the
    /// recovery ceiling for `target_kbps`. A rise revalidates pending
    /// promotions through `LayerSelector::set_rates` (a begun promotion
    /// to a now-pricier High is cancelled back to Low, IDR owed).
    /// No-op when the layer is not encoded or the rate is unchanged.
    #[cfg_attr(not(test), allow(dead_code))] // production publishes via the track twin; tests pin this form
    pub(crate) fn set_applied_titular_kbps(&self, layer: Layer, kbps: u32) {
        self.set_applied_titular_kbps_track(Track::Screen, layer, kbps);
    }

    /// Track-aware twin of `set_applied_titular_kbps` (etapa 3, 2.1):
    /// publishes only that track's titular applied rate.
    pub(crate) fn set_applied_titular_kbps_track(&self, track: Track, layer: Layer, kbps: u32) {
        let kbps = kbps.max(1);
        let targets = {
            let peers = self.peers.lock().unwrap();
            let mut reservations = self.reservations.lock().unwrap();
            let layers_m = match track {
                Track::Screen => &self.layers,
                Track::Webcam => &self.webcam_layers,
            };
            let rates = {
                let mut layers = layers_m.lock().unwrap();
                let Some(entry) = layers.iter_mut().find(|(l, _)| *l == layer) else {
                    return;
                };
                if entry.1 == kbps {
                    return;
                }
                entry.1 = kbps;
                Self::rates_from_slice(&layers)
            };
            self.apply_rates_to_registered_track(track, &peers, &mut reservations, rates)
        };
        for target in targets {
            self.request_track_keyframe(track, target);
        }
    }

    /// Register the per-layer keyframe callback (session wiring over the
    /// pipeline's encoder objects). Until registered, layer requests
    /// fall back to the legacy all-layers `on_keyframe`.
    pub fn set_on_keyframe_layer(&self, cb: LayerKeyframeFn) {
        *self.on_keyframe_layer.lock().unwrap() = Some(cb);
    }

    /// Register the webcam track's per-layer keyframe callback
    /// (etapa 3, 2.1). Unlike the screen callback it has NO legacy
    /// fallback: a webcam layer is only ever asked of the webcam
    /// encoders (returns false while unregistered).
    pub fn set_on_keyframe_webcam_layer(&self, cb: LayerKeyframeFn) {
        *self.on_keyframe_webcam_layer.lock().unwrap() = Some(cb);
    }

    /// Ask the encoder for an IDR of `layer`. Every ask is forwarded:
    /// the encoder's per-layer `IdrGate` is the sole coalescing point
    /// (a request only sets its pending force, and emission is capped
    /// at one IDR per second per layer clocked by real emissions), so
    /// a second peer's ask after an IDR was already emitted must reach
    /// the gate -- swallowing it here would leave that peer without a
    /// guaranteed future IDR and delay its first decodable frame.
    /// Requests the gate already accounts for (pending force or
    /// in-flight force) coalesce there into that one future IDR.
    /// Returns whether the request was handed to the encoder callback
    /// (always, today; kept so callers only re-anchor recovery
    /// suppression on asks that actually reached the gate).
    pub fn request_layer_keyframe(&self, layer: Layer) -> bool {
        self.request_track_keyframe(Track::Screen, layer)
    }

    /// Track-aware twin of `request_layer_keyframe` (etapa 3, 2.1):
    /// asks only that track's encoders. The screen track keeps the
    /// legacy all-layers fallback while unregistered; the webcam
    /// track never falls back to it (returns false).
    pub fn request_track_keyframe(&self, track: Track, layer: Layer) -> bool {
        // Clone the callback out and DROP the lock before invoking
        // it: a temporary guard in the `if let` scrutinee would live
        // through `cb(layer)` (lock order `on_keyframe_layer ->
        // encoder callbacks`), deadlocking any callback that
        // re-enters the hub (another layer request, re-registering
        // the callback). The `let` statement ends the guard's
        // lifetime first, in both branches.
        match track {
            Track::Screen => {
                let cb = self.on_keyframe_layer.lock().unwrap().clone();
                if let Some(cb) = cb {
                    cb(layer);
                } else {
                    (self.on_keyframe)();
                }
                true
            }
            Track::Webcam => {
                let cb = self.on_keyframe_webcam_layer.lock().unwrap().clone();
                match cb {
                    Some(cb) => {
                        cb(layer);
                        true
                    }
                    None => false,
                }
            }
        }
    }

    /// Bitrate the (high) encoder should use now.
    ///
    /// Per-viewer BWE deliberately does NOT feed this: the slowest
    /// viewer's estimate must never drag the high layer's rate down
    /// for everyone (1.2 demotes only that peer). Nor is the budget
    /// divided equally among viewers any more (the pre-1.3 rule made
    /// a viewer admitted on Low reduce the high peers' effective
    /// rate): the ceiling is the NOMINAL high layer rate (the preset,
    /// which also lets the encoder recover after an upload drop capped
    /// the applied rate), or the sole low layer's NOMINAL rate in a
    /// single-layer session, capped by the TOTAL 70% upload budget.
    /// Reading the nominal layers here (not the effective applied
    /// ones) is what lets a sole-Low encoder climb back to its
    /// configured rate when the upload recovers: the budget cap forms
    /// the applied rate, never the ceiling. Admission/promotion keep
    /// the summed EFFECTIVE layer rates within that budget peer by
    /// peer (see `choose_layer`/`try_promote`), gated by the nominal
    /// floor there, so this global ceiling never needs a per-viewer
    /// share and an existing session keeps its layer/rate here even
    /// when the budget admits nobody new.
    pub fn target_kbps(&self) -> u32 {
        let preset = *self.preset_kbps.lock().unwrap();
        let rates = self.nominal_layer_rates();
        let ceiling = if rates.high_kbps.is_some() {
            preset.max(1)
        } else {
            rates.effective_kbps(preset)
        };
        target_kbps(ceiling, *self.upload_kbps.lock().unwrap())
    }

    /// Bitrate the WEBCAM (high) encoder should use now (etapa 3,
    /// 2.1): its nominal ceiling capped by what remains of the
    /// TOTAL 70% upload budget after the screen titular's applied
    /// rate — the combined budget is one budget, so the webcam
    /// encoder never claims capacity the screen already spends.
    /// Without a screen track nothing is subtracted; unknown upload
    /// leaves the ceiling untouched (see
    /// `combined_webcam_encoded_kbps`).
    pub fn webcam_target_kbps(&self) -> u32 {
        let nominal = self.nominal_track_layer_rates(Track::Webcam);
        let Some(ceiling) = nominal.high_kbps.or(nominal.low_kbps) else {
            return 0;
        };
        let screen_applied = if self.has_screen_track() {
            self.layer_rates().high_kbps.unwrap_or(0)
        } else {
            0
        };
        combined_webcam_encoded_kbps(ceiling, *self.upload_kbps.lock().unwrap(), screen_applied)
    }

    #[cfg(test)]
    pub(crate) fn is_allowed(&self, name: &str) -> bool {
        has_name(&self.allowed.lock().unwrap(), name)
    }

    #[cfg(test)]
    pub(crate) fn is_banned(&self, name: &str) -> bool {
        has_name(&self.banned.lock().unwrap(), name)
    }

    pub fn kick(&self, id: u64) {
        let mut kicked = Vec::new();
        let targets = {
            let mut peers = self.peers.lock().unwrap();
            let before = peers.len();
            peers.retain(|p| {
                let info = p.info.lock().unwrap();
                let keep = info.id != id;
                if !keep {
                    kicked.push(info.name.clone());
                    p.closed.store(true, Relaxed);
                    let _ = p.tx.send(Msg::Close);
                }
                keep
            });
            self.peer_count.store(peers.len(), Relaxed);
            if peers.len() != before {
                self.reconsider_webcam_after_budget_freed(&peers)
            } else {
                Vec::new()
            }
        };
        for target in targets {
            self.request_track_keyframe(Track::Webcam, target);
        }
        if !kicked.is_empty() {
            let mut allowed = self.allowed.lock().unwrap();
            let mut banned = self.banned.lock().unwrap();
            for name in kicked {
                allowed.retain(|n| !n.eq_ignore_ascii_case(&name));
                if !has_name(&banned, &name) {
                    banned.push(name);
                }
            }
        }
    }

    /// A viewer that crashed or lost the network keeps its slot until ICE
    /// gives up (~25 s), so coming back to a full room was refused by its own
    /// ghost. Frees the slot of a same-named viewer that went silent.
    fn drop_silent_namesake(&self, name: &str) {
        let targets = {
            let mut peers = self.peers.lock().unwrap();
            let full = peers.len() + self.reservations.lock().unwrap().len()
                >= *self.max_peers.lock().unwrap();
            let ghost = peers.iter().position(|p| {
                let info = p.info.lock().unwrap();
                info.name.eq_ignore_ascii_case(name)
                    && info.last_rx.unwrap_or(p.started).elapsed() >= SILENT_VIEWER
            });
            let (true, Some(i)) = (full, ghost) else {
                return;
            };
            let ghost = peers.remove(i);
            ghost.closed.store(true, Relaxed);
            let _ = ghost.tx.send(Msg::Close);
            self.peer_count.store(peers.len(), Relaxed);
            self.reconsider_webcam_after_budget_freed(&peers)
        };
        for target in targets {
            self.request_track_keyframe(Track::Webcam, target);
        }
    }

    /// Private stream and `name` not accepted yet: keeps them in the waiting list and returns
    /// what their viewer shows while it asks again. None: let them in.
    pub fn knock(&self, name: &str) -> Option<String> {
        let name = clean_name(name);
        // Refused or kicked: accept_offer turns them away with the reason.
        if !self.private.load(Relaxed)
            || has_name(&self.allowed.lock().unwrap(), &name)
            || has_name(&self.banned.lock().unwrap(), &name)
        {
            return None;
        }
        let mut p = self.pending.lock().unwrap();
        p.retain(|(n, t)| !n.eq_ignore_ascii_case(&name) && t.elapsed() < Duration::from_secs(10));
        if p.len() < 20 {
            p.push((name, Instant::now()));
        }
        Some("Aguardando quem transmite aceitar você…".into())
    }

    /// Who is waiting to get in (a viewer that stopped asking for 10 s gave up).
    pub fn pending(&self) -> Vec<String> {
        let mut p = self.pending.lock().unwrap();
        p.retain(|(_, t)| t.elapsed() < Duration::from_secs(10));
        p.iter().map(|(n, _)| n.clone()).collect()
    }

    /// Accept (they get in on their next ask) or refuse (they are told, and stay out).
    pub fn answer(&self, name: &str, accept: bool) {
        self.pending
            .lock()
            .unwrap()
            .retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        let list = if accept { &self.allowed } else { &self.banned };
        let mut g = list.lock().unwrap();
        if !has_name(&g, name) {
            g.push(name.to_string());
        }
    }

    /// Public or private. Going private keeps whoever is already watching.
    pub fn set_private(&self, on: bool) {
        if on {
            let names = self.peers().into_iter().map(|p| p.name);
            let mut g = self.allowed.lock().unwrap();
            for n in names {
                if !has_name(&g, &n) {
                    g.push(n);
                }
            }
        }
        self.private.store(on, Relaxed);
    }

    pub fn close_all(&self) {
        let mut peers = self.peers.lock().unwrap();
        for p in peers.drain(..) {
            // Flag first, Close second: media already queued ahead of
            // the Close in this peer's channel is dropped by the loop
            // (closed check on the emission path), never emitted.
            p.closed.store(true, Relaxed);
            let _ = p.tx.send(Msg::Close);
        }
        // In-flight admissions die here too: clearing every
        // reservation under the same peers lock means an offer that
        // reserved before the close finds no reservation at insertion
        // (`insert_peer_reserved` refuses unreserved peers) and can
        // never register after the close. Lock order peers ->
        // reservations, as everywhere in the hub.
        self.reservations.lock().unwrap().clear();
        self.peer_count.store(0, Relaxed);
    }

    /// One encoded AU of `layer` from producer generation `producer`
    /// to each peer whose selector admits it: peers on the other
    /// layer never see it (bitstream isolation), a peer mid-switch
    /// sees only the target's decodable AU (plus, on a pending
    /// promotion, the current Low continuing until that commit),
    /// and a peer already
    /// decoding this layer from a previous producer (the runtime-
    /// fallback substitute under the same tag) sees only the new
    /// producer's decodable AU -- the producer change is identified
    /// here, on the delivery path under the peers lock, before the
    /// first substitute AU is routed, not by the control loop's
    /// ~1 s-later layer update (which never clears an armed gate).
    ///
    /// The per-peer queue cap applies to keyframes too: a peer whose
    /// queue is full sheds this AU alone (the others are unaffected),
    /// marks its own keyframe need for reacquisition, and the AU is
    /// *not* committed -- a decodable target AU dropped by this
    /// local limit does not complete a switch, so the peer keeps
    /// waiting for the next decodable AU of the target producer.
    /// Shedding also arms the selector's overflow gate
    /// (`note_hub_overflow`): AUs already queued for this peer are
    /// preserved, in order, ahead of the loss, but no later AU is
    /// enqueued for this peer -- P-frames, headerless keyframes, and
    /// even AUs arriving after queue space frees up -- until a
    /// decodable AU of its effective layer actually enters the
    /// queue (`commit_admit` clears the gate). Merely marking
    /// `needs_kf` would let the loop request a recovery IDR while
    /// dependent P-frames kept flowing past the gap. Audio/control
    /// messages never pass through this cap. The AU itself is
    /// shared behind one `Arc` -- one encode, zero extra copies (D6).
    #[cfg_attr(not(test), allow(dead_code))] // production routes via send_video_track; tests pin this legacy form
    pub fn send_video_layer(
        &self,
        data: Arc<[u8]>,
        capture_time_100ns: i64,
        keyframe: bool,
        layer: Layer,
        producer: u64,
    ) {
        self.send_video_track(
            Track::Screen,
            data,
            capture_time_100ns,
            keyframe,
            layer,
            producer,
        )
    }

    /// Track-aware twin of `send_video_layer` (etapa 3, 2.1): routes
    /// one AU of `track` through that track's selector, queue cap,
    /// keyframe-need flag and peer-info label. The media gate is
    /// checked first for every track — with the grant closed no AU
    /// of either track reaches any peer (the 1.2 fail-close).
    pub fn send_video_track(
        &self,
        track: Track,
        data: Arc<[u8]>,
        capture_time_100ns: i64,
        keyframe: bool,
        layer: Layer,
        producer: u64,
    ) {
        self.send_video_track_at(
            track,
            data,
            capture_time_100ns,
            keyframe,
            layer,
            producer,
            Instant::now(),
        );
    }

    /// `send_video_track` with the emission instant supplied by
    /// the caller (production passes `Instant::now()`; tests pass
    /// a synthetic clock so gate-window classification exercises
    /// controlled time with real AUs).
    #[allow(clippy::too_many_arguments)]
    fn send_video_track_at(
        &self,
        track: Track,
        data: Arc<[u8]>,
        capture_time_100ns: i64,
        keyframe: bool,
        layer: Layer,
        producer: u64,
        now: Instant,
    ) {
        // Real emission clock for the focus classification: every
        // emitted IDR restarts this layer's gate window whether or
        // not any peer is currently attached (the encoder gate does
        // the same), so stamp before every early-out below.
        if keyframe {
            let slot = idr_slot(track, layer);
            self.last_idr_emitted.lock().unwrap()[slot] = Some(now);
        }
        if self.peer_count.load(Relaxed) == 0 {
            return;
        }
        // Deadline/release on the send path itself: with the media
        // gate closed (grant lost or expiring) no AU reaches any
        // active peer, even in the window before `close_all` drains
        // them. New offers are refused at the same gate.
        if !self.media_open() {
            return;
        }
        let decodable = crate::media::encoder::is_decodable_start(keyframe, &data);
        let mut peers = self.peers.lock().unwrap();
        let mut removed = false;
        let mut budget_freed = false;
        peers.retain(|p| {
            if p.closed.load(Relaxed) {
                removed = true;
                return false;
            }
            let (sel_arc, queued, needs_kf) = match track {
                Track::Screen => (&p.layer_sel, &p.queued_video, &p.needs_kf),
                Track::Webcam => (&p.webcam_sel, &p.queued_webcam, &p.needs_kf_webcam),
            };
            let mut sel = sel_arc.lock().unwrap();
            sel.observe_producer(layer, producer);
            if !sel.would_admit(layer, producer, decodable) {
                // Dropped for this peer alone. An AU of the layer it
                // is (switching to) decoding that cannot pass yet --
                // a target P-frame, a straggler of the previous
                // producer, or a substitute's P-frame under the same
                // tag -- marks reacquisition; other layers' traffic
                // stays silent.
                if layer == sel.effective() {
                    needs_kf.store(true, Relaxed);
                }
                return true;
            }
            if queued.load(Relaxed) >= MAX_QUEUED_VIDEO {
                // This AU is lost from this peer's chain: gate every
                // later AU for this peer alone until a decodable AU
                // is actually enqueued (queued AUs are untouched).
                sel.note_hub_overflow();
                needs_kf.store(true, Relaxed);
                return true;
            }
            queued.fetch_add(1, Relaxed);
            let msg = match track {
                Track::Screen => {
                    Msg::Video(data.clone(), capture_time_100ns, keyframe, decodable, layer)
                }
                Track::Webcam => {
                    Msg::WebcamVideo(data.clone(), capture_time_100ns, keyframe, decodable, layer)
                }
            };
            if p.tx.send(msg).is_err() {
                queued.fetch_sub(1, Relaxed);
                removed = true;
                false
            } else {
                // Delivery stamp in THIS peer's selector-clock
                // domain (`Peer::started`, the origin the peer
                // loop reads elapsed ms from) -- the only domain
                // `set_decode_pressure`/`tick` timestamps can be
                // compared against without skew.
                let before_accounted = sel.accounted_kbps();
                if let Some(done) = sel.commit_admit(
                    layer,
                    producer,
                    decodable,
                    p.started.elapsed().as_millis() as u64,
                ) {
                    if sel.accounted_kbps() < before_accounted {
                        budget_freed = true;
                    }
                    match track {
                        Track::Screen => p.info.lock().unwrap().layer = Some(done.name().into()),
                        Track::Webcam => {
                            p.info.lock().unwrap().webcam_layer = Some(done.name().into())
                        }
                    }
                }
                true
            }
        });
        self.peer_count.store(peers.len(), Relaxed);
        let targets = if removed || budget_freed {
            self.reconsider_webcam_after_budget_freed(&peers)
        } else {
            Vec::new()
        };
        drop(peers);
        for target in targets {
            self.request_track_keyframe(Track::Webcam, target);
        }
    }

    /// Opus packet; `rtp_time` in 48 kHz units.
    #[cfg_attr(target_os = "linux", allow(dead_code))] // fed by the audio capture backend; Linux one comes later
    pub fn send_audio(&self, data: &[u8], rtp_time: u64) {
        if self.peer_count.load(Relaxed) == 0 {
            return;
        }
        if !self.media_open() {
            return;
        }
        let mut peers = self.peers.lock().unwrap();
        if peers.is_empty() {
            self.peer_count.store(0, Relaxed);
            return;
        }
        let data: Arc<[u8]> = Arc::from(data);
        let before = peers.len();
        peers.retain(|p| {
            !p.closed.load(Relaxed) && p.tx.send(Msg::Audio(data.clone(), rtp_time)).is_ok()
        });
        self.peer_count.store(peers.len(), Relaxed);
        let targets = if peers.len() != before {
            self.reconsider_webcam_after_budget_freed(&peers)
        } else {
            Vec::new()
        };
        drop(peers);
        for target in targets {
            self.request_track_keyframe(Track::Webcam, target);
        }
    }

    /// Takes a browser SDP offer (JSON `{type, sdp}`), returns the answer JSON. Spawns the peer.
    /// `route` is how the offer arrived (HTTP LAN vs MQTT brokers) and selects
    /// reflexive gathering for the answer (see `OfferRoute`).
    pub fn accept_offer(
        self: &Arc<Self>,
        offer_json: &str,
        name: &str,
        route: OfferRoute,
    ) -> Result<String> {
        let clean = clean_name(name);
        if has_name(&self.banned.lock().unwrap(), &clean) {
            bail!("Quem transmite removeu ou recusou você nesta transmissão.");
        }
        self.drop_silent_namesake(&clean);
        // Which offered video MIDs map to which sender track
        // (etapa 3, 2.1) decides what this peer is priced for: the
        // assignment reads the offer's own labels/order against the
        // tracks this session sends. An offer with no video section
        // at all keeps the legacy screen reservation.
        let (tx_screen, tx_webcam) = self.sender_tracks();
        let offered = parse_offered_video(offer_json);
        let mut assignment = assign_offered_tracks(tx_screen, tx_webcam, &offered);
        if assignment.is_empty() && offered.is_empty() && tx_screen {
            assignment = vec![(Track::Screen, String::new())];
        }
        let wants_screen = assignment.iter().any(|(t, _)| *t == Track::Screen);
        let wants_webcam = assignment.iter().any(|(t, _)| *t == Track::Webcam);
        let sendable_mids = offered_video_sendable_mids(offer_json);
        let wants_webcam = wants_webcam
            && assignment
                .iter()
                .any(|(t, mid)| *t == Track::Webcam && sendable_mids.contains(mid));
        // Atomically reserve a slot AND its budget layer(s) before
        // slow STUN gathering, so concurrent offers cannot exceed
        // max_peers or overspend the 70% upload budget. The choice
        // accounts registered peers at their accounted rates plus
        // every in-flight reservation, all under the peers lock.
        let (mut guard, id, reserved_layer, reserved_webcam) = {
            let peers = self.peers.lock().unwrap();
            let mut reservations = self.reservations.lock().unwrap();
            // No grant, no media: refused at reservation (and again at
            // insertion) before any socket/SDP work, on every route.
            if !self.media_open() {
                bail!("A transmissão não está admitida no momento.");
            }
            let rates = Self::rates_from_slice(&self.layers.lock().unwrap());
            let nominal = Self::rates_from_slice(&self.nominal_layers.lock().unwrap());
            let w_rates = Self::rates_from_slice(&self.webcam_layers.lock().unwrap());
            let w_nominal = Self::rates_from_slice(&self.webcam_nominal_layers.lock().unwrap());
            let wants_webcam = wants_webcam && !w_rates.is_empty();
            let active = peers.len() + reservations.len();
            let max = *self.max_peers.lock().unwrap();
            if active >= max {
                bail!("A sala está cheia ({max} viewers).");
            }
            let used = accounted_total(&peers, &reservations);
            let Some((chosen_s, chosen_w)) = choose_tracks(
                *self.upload_kbps.lock().unwrap(),
                used,
                wants_screen.then_some((rates, nominal)),
                wants_webcam.then_some((w_rates, w_nominal)),
            ) else {
                bail!("O upload de quem transmite não comporta mais um viewer.");
            };
            let chosen = chosen_s.unwrap_or(Layer::Low);
            let chosen_kbps = chosen_s.and_then(|l| rates.kbps(l)).unwrap_or(0);
            // Reserve the slot and its kbps (the reservation record
            // itself is the in-flight slot count) before releasing
            // admission to the next offer. The guard rolls both
            // back on any early error.
            let id = self.next_id.fetch_add(1, Relaxed);
            reservations.push(Reservation {
                id,
                layer: chosen,
                kbps: chosen_kbps,
                webcam: chosen_w.map(|l| (l, w_rates.kbps(l).unwrap_or(0))),
                has_screen: wants_screen,
            });
            if wants_screen {
                self.initial_admitted(id, chosen);
            }
            if let Some(wl) = chosen_w {
                self.initial_admitted_webcam(id, wl);
            }
            (
                JoinGuard {
                    armed: true,
                    cohort: Some((self, id)),
                },
                id,
                chosen,
                chosen_w,
            )
        };
        let offer: SdpOffer = serde_json::from_str(offer_json).context("oferta SDP inválida")?;
        // BWE/TWCC + pacer on (see `host_rtc_config`): the initial
        // estimate is the effective encoded layer's rate (high, else
        // the software-fallback low, else the preset -- never the
        // preset over a known sole low layer); per-peer estimates
        // drive layer selection in `run_peer`, never the global rate.
        let preset_kbps = *self.preset_kbps.lock().unwrap();
        let rates = self.layer_rates();
        let w_rates_snap = self.track_layer_rates(Track::Webcam);
        // Start BWE/pacing at the RESERVED layer's rate: a peer
        // admitted on Low must not probe from the high rate. If the
        // layers moved since reservation, insertion revalidation
        // resets the estimator to the inserted layer's rate. A
        // webcam-only peer probes from its webcam reservation.
        let initial_kbps = if wants_screen {
            rates
                .kbps(reserved_layer)
                .unwrap_or_else(|| rates.effective_kbps(preset_kbps))
        } else if let Some(wl) = reserved_webcam {
            w_rates_snap.kbps(wl).unwrap_or(preset_kbps)
        } else {
            rates.effective_kbps(preset_kbps)
        };
        let mut rtc = host_rtc_config(initial_kbps).build(Instant::now());

        let gathered = gather_candidates_managed(&mut rtc, route)?;
        let (sockets, mappings) = gathered.into_parts();
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| anyhow!("SDP: {e}"))?;
        let answer_json = serde_json::to_string(&answer)?;

        let layer_sel = Arc::new(Mutex::new(if wants_screen {
            LayerSelector::new_on(rates, reserved_layer)
        } else {
            LayerSelector::new(LayerRates::default())
        }));
        let webcam_sel = Arc::new(Mutex::new(match reserved_webcam {
            Some(wl) => LayerSelector::new_on(w_rates_snap, wl),
            None => LayerSelector::new(LayerRates::default()),
        }));
        let info = Arc::new(Mutex::new(PeerInfo {
            id,
            name: clean,
            layer: wants_screen.then(|| reserved_layer.name().into()),
            webcam_layer: reserved_webcam.map(|l| l.name().into()),
            ..Default::default()
        }));
        let queued_video = Arc::new(AtomicUsize::new(0));
        let queued_webcam = Arc::new(AtomicUsize::new(0));
        let needs_kf = Arc::new(AtomicBool::new(false));
        let needs_kf_webcam = Arc::new(AtomicBool::new(false));
        let assigned_mids = assign_offered_track_mids(tx_screen, tx_webcam, &offered);
        let has_webcam_mid = assigned_mids.iter().any(|(t, mid)| {
            *t == Track::Webcam && !mid.is_empty() && negotiated_video_can_send(&answer_json, mid)
        });
        let track_mids: Vec<(Track, Mid)> = assigned_mids
            .iter()
            .filter(|(_, mid)| !mid.is_empty())
            .map(|(t, mid)| (*t, Mid::from(mid.as_str())))
            .collect();
        let closed = Arc::new(AtomicBool::new(false));
        // The peer's selector-clock origin: stamped once here on
        // the `Peer` (hub routing commits read it) and handed to
        // the peer thread below (its loop reads elapsed ms from
        // the same instant), so both sides of every selector
        // timestamp comparison share one monotonic domain.
        let started = Instant::now();
        let (tx, rx) = channel::<Msg>();
        let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
        {
            let tx = tx.clone();
            spawn_udp_readers(&sockets, move |data, source, dest| {
                tx.send(Msg::Packet { data, source, dest }).is_ok()
            })?;
        }
        // Register the peer before spawning so fast exit cleanup can
        // never miss it, converting the reservation atomically and
        // revalidating layer availability + budget against the
        // current upload/layers (a fallback or upload change during
        // STUN/SDP retargets this peer onto a layer that exists and
        // fits, or refuses it here -- the guard then releases the
        // reservation and cohort registration). If the inserted
        // layer's rate moved, reset the (not yet connected) BWE
        // estimator to it: the build-time initial estimate must not
        // survive a layers change.
        let (_retarget, fresh_kbps) = match self.insert_peer_reserved(
            Peer {
                tx,
                info: info.clone(),
                queued_video: queued_video.clone(),
                needs_kf: needs_kf.clone(),
                closed: closed.clone(),
                layer_sel: layer_sel.clone(),
                webcam_sel: webcam_sel.clone(),
                has_webcam_mid,
                queued_webcam: queued_webcam.clone(),
                needs_kf_webcam: needs_kf_webcam.clone(),
                started,
            },
            id,
        ) {
            Ok(v) => v,
            Err(reason) => bail!(reason),
        };
        guard.armed = false;
        guard.cohort = None;
        let fresh_kbps = if wants_screen {
            fresh_kbps
        } else {
            let sel = webcam_sel.lock().unwrap();
            sel.rates.kbps(sel.effective()).unwrap_or(initial_kbps)
        };
        if fresh_kbps != initial_kbps && fresh_kbps > 0 {
            rtc.bwe().reset(Bitrate::kbps(u64::from(fresh_kbps)));
        }
        // No immediate IDR for a retargeted insertion: ICE has not
        // connected yet, and a pre-ICE ask would spend the encoder
        // gate's 1 s window on an AU this peer cannot receive yet.
        // `insert_peer_reserved` already migrated the coalescing
        // registration to the final layer, so the peer thread's
        // initial request (connected + negotiable) fires that layer's
        // cohort IDR at the right moment.
        let hub = Arc::downgrade(self);
        let hub_peer = hub.clone();
        let info2 = info.clone();
        let kf = self.on_keyframe.clone();
        let qpc = self.qpc;
        if let Err(e) = std::thread::Builder::new()
            .name("instscreen-peer".into())
            .spawn(move || {
                crate::prio::below_normal("Network");
                if let Err(e) = run_peer(
                    rtc,
                    sockets,
                    rx,
                    info2.clone(),
                    kf,
                    qpc,
                    queued_video,
                    needs_kf,
                    closed,
                    id,
                    hub_peer,
                    layer_sel,
                    started,
                    track_mids,
                    webcam_sel,
                    queued_webcam,
                    needs_kf_webcam,
                    mappings,
                ) {
                    eprintln!("[peer {id}] encerrado: {e:#}");
                }
                let i = info2.lock().unwrap().clone();
                log_connection(i.connected, &i.route, started.elapsed());
                if let Some(h) = hub.upgrade() {
                    h.initial_gone(id);
                    let targets = {
                        let mut peers = h.peers.lock().unwrap();
                        let before = peers.len();
                        peers.retain(|p| p.info.lock().unwrap().id != id);
                        h.peer_count.store(peers.len(), Relaxed);
                        if peers.len() != before {
                            h.reconsider_webcam_after_budget_freed(&peers)
                        } else {
                            Vec::new()
                        }
                    };
                    for target in targets {
                        h.request_track_keyframe(Track::Webcam, target);
                    }
                }
            })
        {
            let targets = {
                let mut peers = self.peers.lock().unwrap();
                let before = peers.len();
                peers.retain(|p| p.info.lock().unwrap().id != id);
                self.peer_count.store(peers.len(), Relaxed);
                if peers.len() != before {
                    self.reconsider_webcam_after_budget_freed(&peers)
                } else {
                    Vec::new()
                }
            };
            // No thread ran to cancel the registration on exit: do it
            // here (same cleanup as the thread-exit path), or the
            // orphaned id would block every later cohort up to the cap.
            self.initial_gone(id);
            for target in targets {
                self.request_track_keyframe(Track::Webcam, target);
            }
            return Err(e.into());
        }
        Ok(answer_json)
    }
}

/// Ends a connection telling the other side (RTCP BYE + DTLS close_notify), so
/// it reacts at once instead of waiting ICE out. `close` drops queued media, and
/// a lost goodbye only falls back to the usual timeouts.
pub(crate) fn say_goodbye(rtc: &mut Rtc, sock_map: &[(SocketAddr, Arc<UdpSocket>)]) {
    let _ = rtc.close();
    while let Ok(out) = rtc.poll_output() {
        match out {
            Output::Transmit(t) => {
                if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                    let _ = s.send_to(&t.contents, t.destination);
                }
            }
            Output::Timeout(_) => break,
            Output::Event(_) => {}
        }
    }
    rtc.disconnect();
}

/// Sockets plus the router mappings that must stay alive for the whole ICE session.
pub(crate) struct GatheredCandidates {
    sockets: Vec<UdpSocket>,
    mappings: Vec<crate::netcheck::PortMappingGuard>,
}

impl GatheredCandidates {
    pub(crate) fn into_parts(self) -> (Vec<UdpSocket>, Vec<crate::netcheck::PortMappingGuard>) {
        (self.sockets, self.mappings)
    }
}

/// Production candidate gathering: host candidates always; on Internet routes
/// IPv4 router mapping (UPnP-IGD/NAT-PMP/PCP) and STUN are both collected with
/// bounded budgets, so a mapped port that fails ICE never hides a STUN path on
/// another interface. LAN HTTP never waits for public discovery.
pub(crate) fn gather_candidates_managed(
    rtc: &mut Rtc,
    route: OfferRoute,
) -> Result<GatheredCandidates> {
    let sockets = bind_sockets()?;
    let mappings = add_local_candidates_managed(
        rtc,
        &sockets,
        route,
        &|sock, timeout| {
            let local = sock.local_addr().ok()?;
            crate::netcheck::map_udp_port(local, timeout)
        },
        &|sock, timeout| crate::stun::public_addr(sock, timeout),
    )?;
    Ok(GatheredCandidates { sockets, mappings })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlannedCandidate {
    addr: SocketAddr,
    base: SocketAddr,
    reflexive: bool,
    rank: u8,
}

/// Orders and de-duplicates local candidates. IPv6 hosts come first; mapped
/// srflx candidates precede STUN srflx candidates of the same family so str0m's
/// insertion-based local preference gives mapped ports higher priority while
/// keeping every non-redundant STUN candidate. Only candidates with the same
/// transport address and base are redundant.
fn plan_candidates(
    hosts: &[SocketAddr],
    mapped: &[Option<(SocketAddr, SocketAddr)>],
    reflexive: &[Option<(SocketAddr, SocketAddr)>],
) -> Vec<PlannedCandidate> {
    let mut planned = Vec::new();
    for addr in hosts {
        planned.push(PlannedCandidate {
            addr: *addr,
            base: *addr,
            reflexive: false,
            rank: if addr.is_ipv6() { 0 } else { 1 },
        });
    }
    for (ext, base) in mapped.iter().flatten() {
        if crate::stun::is_public_ip(ext.ip()) && ext != base {
            planned.push(PlannedCandidate {
                addr: *ext,
                base: *base,
                reflexive: true,
                rank: if ext.is_ipv6() { 2 } else { 3 },
            });
        }
    }
    for (ext, base) in reflexive.iter().flatten() {
        if crate::stun::is_public_ip(ext.ip()) && ext != base {
            planned.push(PlannedCandidate {
                addr: *ext,
                base: *base,
                reflexive: true,
                rank: if ext.is_ipv6() { 4 } else { 5 },
            });
        }
    }
    planned.sort_by_key(|c| c.rank);
    let mut seen = HashSet::new();
    planned.retain(|c| seen.insert((c.addr, c.base)));
    planned
}

/// Registers planned candidates in order so str0m's insertion-derived
/// priorities match the plan (mapped before STUN, IPv6 hosts first).
fn register_planned_candidates(rtc: &mut Rtc, planned: &[PlannedCandidate]) {
    for c in planned {
        let candidate = if c.reflexive {
            Candidate::server_reflexive(c.addr, c.base, "udp")
        } else {
            Candidate::host(c.addr, "udp")
        };
        if let Ok(candidate) = candidate {
            rtc.add_local_candidate(candidate);
        }
    }
}

fn add_local_candidates_managed<M, F>(
    rtc: &mut Rtc,
    sockets: &[UdpSocket],
    route: OfferRoute,
    map: &M,
    stun: &F,
) -> Result<Vec<crate::netcheck::PortMappingGuard>>
where
    M: Fn(&UdpSocket, Duration) -> Option<crate::netcheck::PortMappingGuard> + Sync,
    F: Fn(&UdpSocket, Duration) -> Option<SocketAddr> + Sync,
{
    if !route.collects_reflexive_candidates() {
        let mut locals = Vec::with_capacity(sockets.len());
        for s in sockets {
            locals.push(s.local_addr()?);
        }
        let planned = plan_candidates(&locals, &[], &[]);
        register_planned_candidates(rtc, &planned);
        return Ok(Vec::new());
    }
    struct Gathered {
        local: SocketAddr,
        mapped: Option<crate::netcheck::PortMappingGuard>,
        reflexive: Option<SocketAddr>,
    }
    let results: Vec<Gathered> = std::thread::scope(|sc| {
        let handles: Vec<_> = sockets
            .iter()
            .map(|s| {
                sc.spawn(move || {
                    let local = s.local_addr().ok()?;
                    let (mapped, reflexive) = std::thread::scope(|inner| {
                        let map_handle =
                            if local.is_ipv4() && !crate::stun::is_public_ip(local.ip()) {
                                Some(inner.spawn(|| map(s, crate::netcheck::MAPPING_TIMEOUT)))
                            } else {
                                None
                            };
                        let eligible = !(local.is_ipv4() && !is_private_or_cgnat(local.ip()).0);
                        let stun_handle = if eligible {
                            Some(inner.spawn(|| stun(s, STUN_TIMEOUT)))
                        } else {
                            None
                        };
                        let mapped = map_handle.and_then(|h| h.join().ok()).flatten();
                        let reflexive = stun_handle.and_then(|h| h.join().ok()).flatten();
                        (mapped, reflexive)
                    });
                    let mapped = mapped.filter(|g| {
                        let ext = g.external();
                        crate::stun::is_public_ip(ext.ip()) && ext != local
                    });
                    let reflexive =
                        reflexive.filter(|a| crate::stun::is_public_ip(a.ip()) && *a != local);
                    Some(Gathered {
                        local,
                        mapped,
                        reflexive,
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });
    let locals: Vec<SocketAddr> = results.iter().map(|r| r.local).collect();
    let mapped_pairs: Vec<Option<(SocketAddr, SocketAddr)>> = results
        .iter()
        .map(|r| r.mapped.as_ref().map(|g| (g.external(), r.local)))
        .collect();
    let reflex_pairs: Vec<Option<(SocketAddr, SocketAddr)>> = results
        .iter()
        .map(|r| r.reflexive.map(|a| (a, r.local)))
        .collect();
    let planned = plan_candidates(&locals, &mapped_pairs, &reflex_pairs);
    register_planned_candidates(rtc, &planned);
    Ok(results.into_iter().filter_map(|r| r.mapped).collect())
}

/// STUN discovery budget per socket, run in parallel with router mapping.
const STUN_TIMEOUT: Duration = Duration::from_millis(1500);

/// One reader thread per socket; `on_packet(data, source, dest)` returning false stops it.
/// A reader also stops once it holds the last reference to its socket (peer gone).
/// Recycles 2 KB buffers across packets so steady-state UDP reads perform zero heap allocations.
pub fn spawn_udp_readers(
    sockets: &[Arc<UdpSocket>],
    on_packet: impl Fn(PacketBuf, SocketAddr, SocketAddr) -> bool + Clone + Send + 'static,
) -> Result<()> {
    let pool: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::with_capacity(64)));
    for s in sockets {
        let s = s.clone();
        let on_packet = on_packet.clone();
        let pool = pool.clone();
        std::thread::Builder::new()
            .name("instscreen-udp".into())
            .spawn(move || {
                let dest = match s.local_addr() {
                    Ok(a) => a,
                    Err(_) => return,
                };
                let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
                let mut cur = vec![0u8; 2048];
                loop {
                    match s.recv_from(&mut cur) {
                        Ok((n, source)) => {
                            cur.truncate(n);
                            let mut next = pool
                                .lock()
                                .ok()
                                .and_then(|mut p| p.pop())
                                .unwrap_or_else(|| Vec::with_capacity(2048));
                            next.resize(2048, 0);
                            let pkt = PacketBuf {
                                buf: std::mem::replace(&mut cur, next),
                                pool: pool.clone(),
                            };
                            if !on_packet(pkt, source, dest) {
                                return;
                            }
                        }
                        // Timeouts, and on Windows ICMP port-unreachable (WSAECONNRESET): keep going.
                        Err(_) => {
                            if Arc::strong_count(&s) == 1 {
                                return;
                            }
                        }
                    }
                }
            })?;
    }
    Ok(())
}

/// Guard against `str0m` SendQueue bufferbloat: returns
/// `(should_send, request_kf)` and updates `awaiting_kf`.
///
/// Congestion sheds *every* video AU, keyframes included: letting
/// an IDR into an already over-age/over-bytes SendQueue (the old
/// `shed_video_frame(true, true)` accepted it) piles a large IDR
/// behind the backlog on every periodic/recovery IDR, so under a
/// persistent bottleneck IDRs could accumulate in str0m's queue
/// without bound while the pacer drains at the estimated rate.
/// A shed AU (keyframe or not) marks reacquisition, and while
/// `awaiting_kf` only a *decodable* AU (IDR+SPS+PPS, as computed by
/// the Hub and carried in `Msg::Video`) that passes the congestion
/// gate clears the state -- admitting the next AU only once the
/// queue has drained below the limit. A headerless keyframe
/// (`keyframe` at the encoder, `decodable == false` here) does NOT
/// clear it: after a shed -- including a shed decodable switch IDR
/// the Hub already committed -- the receiver never got the SPS/PPS
/// chain to decode from, so P-frames and headerless IDRs stay
/// blocked until a decodable AU actually enters the queue. Audio
/// and controls never pass through here.
pub(crate) fn shed_video_frame(
    congested: bool,
    decodable: bool,
    awaiting_kf: &mut bool,
) -> (bool, bool) {
    if congested {
        *awaiting_kf = true;
        (false, true)
    } else if *awaiting_kf && !decodable {
        (false, true)
    } else {
        *awaiting_kf = false;
        (true, false)
    }
}

/// The 70% upload budget in kbps; `0` upload is unknown and has no
/// known budget (`0` returned). Computed in u64: `u32::MAX * 7`
/// cannot overflow, and the floor is applied once here so every
/// consumer compares against the same exact budget.
pub(crate) fn upload_budget_kbps(upload: u32) -> u64 {
    if upload == 0 {
        0
    } else {
        upload as u64 * 7 / 10
    }
}

/// Encoder ceiling now: `ceiling` capped by the TOTAL 70% upload
/// budget (never divided among viewers -- admission/promotion place
/// each peer on a layer whose summed rates fit the budget, so a
/// viewer admitted on Low must not drag the high layer's rate down),
/// floored at `min(MIN_KBPS / 2, ceiling)`. Unknown upload (`0`)
/// leaves the ceiling untouched.
pub fn target_kbps(ceiling: u32, upload: u32) -> u32 {
    let floor = (MIN_KBPS / 2).min(ceiling);
    let cap = upload_budget_kbps(upload).min(u64::from(u32::MAX)) as u32;
    let t = if upload > 0 {
        ceiling.min(cap)
    } else {
        ceiling
    };
    t.max(floor)
}

/// Webcam encoder ceiling under the COMBINED upload budget (etapa
/// 3, 2.1): `webcam_ceiling` (its nominal high rate) capped by the
/// 70% budget minus what the screen titular already spends
/// (`screen_applied_kbps`), floored at the webcam low rate so the
/// track keeps encoding a real low rendition even when the screen
/// saturates the budget. Unknown upload (`0`) leaves the ceiling
/// untouched. Admission still enforces the summed per-peer spend;
/// this only keeps the producer's own rate inside the same budget.
pub fn combined_webcam_encoded_kbps(
    webcam_ceiling: u32,
    upload_kbps: u32,
    screen_applied_kbps: u32,
) -> u32 {
    use crate::media::pipeline::WEBCAM_LOW_KBPS;
    if upload_kbps == 0 {
        return webcam_ceiling;
    }
    let budget = upload_budget_kbps(upload_kbps).min(u64::from(u32::MAX)) as u32;
    let leftover = budget.saturating_sub(screen_applied_kbps);
    let floor = WEBCAM_LOW_KBPS.min(webcam_ceiling);
    webcam_ceiling.min(leftover.max(floor))
}

/// Layer a new peer is admitted on, given the kbps already accounted
/// (registered peers at their accounted layer rates plus in-flight
/// reservations), the EFFECTIVE encoded rates `rates` (titular at
/// its applied rate, sister at nominal) and the NOMINAL configured
/// rates `nominal`. Known upload: first the nominal floor -- the
/// remaining 70% budget must be able to hold the smallest nominal
/// layer that exists (the Low layer in a dual or Low-only session,
/// the sole layer otherwise); when it cannot, nobody new is
/// admitted, however far an applied titular rate has dipped below
/// that floor (admitting on the dipped rate would let a later
/// demotion/recovery land above the budget). Existing peers are
/// untouched by this gate. Past the floor: High when its effective
/// rate fits the remaining budget exactly or better, else Low when
/// it fits (existing peers keep their layer -- nothing is demoted
/// or reduced to make room), else refused (`None`) when no
/// available layer fits. Unknown upload (`0`): Low when a low layer
/// really exists, otherwise the sole available layer (never a
/// promised layer the session is not encoding) -- the nominal
/// floor is a known-budget policy and creates no rule there.
/// Availability for the choice itself is read from `rates`, so a
/// single-layer (software fallback) session only ever admits onto
/// that layer.
pub(crate) fn choose_layer(
    upload: u32,
    used_kbps: u64,
    rates: LayerRates,
    nominal: LayerRates,
) -> Option<Layer> {
    if upload == 0 {
        return if rates.contains(Layer::Low) {
            Some(Layer::Low)
        } else if rates.contains(Layer::High) {
            Some(Layer::High)
        } else {
            None
        };
    }
    let remaining = upload_budget_kbps(upload).saturating_sub(used_kbps);
    let smallest_nominal = [nominal.high_kbps, nominal.low_kbps]
        .into_iter()
        .flatten()
        .min();
    if smallest_nominal.is_some_and(|n| remaining < u64::from(n)) {
        return None;
    }
    for layer in [Layer::High, Layer::Low] {
        if let Some(kbps) = rates.kbps(layer)
            && u64::from(kbps) <= remaining
        {
            return Some(layer);
        }
    }
    None
}

/// Combined admission choice for a peer that may negotiate BOTH
/// tracks (etapa 3, 2.1): `(effective, nominal)` rates per
/// negotiated track (`None` = track not negotiated by this peer).
/// The budget is ONE 70% upload budget: the nominal floor is the
/// SUM of both tracks' smallest nominal layers, and the chosen
/// layers' effective sum must fit the remaining budget — the same
/// capacity is never promised twice, once per track. Preference
/// is screen-first (High screen + High webcam, then High screen +
/// Low webcam, then Low screen + High webcam, then both Low): the
/// screen is the primary content and the webcam is small. Unknown
/// upload (`0`) mirrors `choose_layer` per track (Low when it
/// exists, else the sole layer). A present track with no rates
/// refuses the whole admission (`None`).
/// One offered video section's identity hint from its
/// `a=msid:`/`a=label:` value: our viewer labels the screen track
/// `tela...` and the webcam track `webcam...` (etapa 3, 2.1).
fn track_hint(value: &str) -> Option<Track> {
    let v = value.to_ascii_lowercase();
    if v.contains("webcam") {
        Some(Track::Webcam)
    } else if v.contains("tela") || v.contains("screen") {
        Some(Track::Screen)
    } else {
        None
    }
}

fn extract_sdp(raw: &str) -> String {
    if raw.trim_start().starts_with('{') {
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|v| v.get("sdp").and_then(|s| s.as_str()).map(str::to_string))
            .unwrap_or_else(|| raw.to_string())
    } else {
        raw.to_string()
    }
}

/// Parse the video sections of an SDP offer (raw SDP text, or the
/// signalling JSON carrying it under `"sdp"`) into `(mid,
/// hint)` pairs in offer order. Pure text work — the assignment
/// below is unit-tested without a live negotiation, and labelled
/// sections are visible in the raw SDP the answer mirrors.
pub(crate) fn parse_offered_video(offer: &str) -> Vec<(String, Option<Track>)> {
    let sdp = extract_sdp(offer);
    let mut out: Vec<(String, Option<Track>)> = Vec::new();
    let mut cur: Option<(Option<String>, Option<Track>)> = None;
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some((mid, hint)) = cur.take()
                && let Some(mid) = mid
            {
                out.push((mid, hint));
            }
            let kind = rest.split_whitespace().next().unwrap_or("");
            cur = (kind == "video").then_some((None, None));
        } else if let Some((mid, hint)) = cur.as_mut() {
            if let Some(v) = line.strip_prefix("a=mid:") {
                *mid = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("a=msid:") {
                *hint = hint.or_else(|| track_hint(v));
            } else if let Some(v) = line.strip_prefix("a=label:") {
                *hint = hint.or_else(|| track_hint(v));
            }
        }
    }
    if let Some((mid, hint)) = cur.take()
        && let Some(mid) = mid
    {
        out.push((mid, hint));
    }
    out
}

/// Video MIDs an offer leaves able to receive media from this host:
/// the section must not be rejected (port 0) nor answer-inactive from
/// the viewer side (`inactive`/`sendonly`). A section merely present
/// in the offer but inactive must not price webcam budget.
pub(crate) fn offered_video_sendable_mids(offer: &str) -> Vec<String> {
    let sdp = extract_sdp(offer);
    let mut out = Vec::new();
    let mut cur: Option<(Option<String>, bool, bool)> = None;
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some((Some(mid), active, can_send)) = cur.take()
                && active
                && can_send
            {
                out.push(mid);
            }
            let mut fields = rest.split_whitespace();
            let kind = fields.next().unwrap_or("");
            let port = fields.next().unwrap_or("");
            cur = (kind == "video").then_some((None, port != "0" && !port.is_empty(), true));
        } else if let Some((mid, _active, can_send)) = cur.as_mut() {
            if let Some(v) = line.strip_prefix("a=mid:") {
                *mid = Some(v.trim().to_string());
            } else if line == "a=inactive" || line == "a=sendonly" {
                *can_send = false;
            } else if line == "a=recvonly" || line == "a=sendrecv" {
                *can_send = true;
            }
        }
    }
    if let Some((Some(mid), active, can_send)) = cur.take()
        && active
        && can_send
    {
        out.push(mid);
    }
    out
}

/// Whether the negotiated answer leaves this host able to send on the
/// video MID: not rejected (port 0) and direction `sendonly`/`sendrecv`
/// (never `inactive`/`recvonly`). Used to gate `has_webcam_mid` so an
/// inactive offered section never consumes webcam budget.
pub(crate) fn negotiated_video_can_send(answer: &str, mid: &str) -> bool {
    let sdp = extract_sdp(answer);
    let mut cur: Option<(String, bool, bool)> = None;
    let mut result = false;
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some((m, active, can_send)) = cur.take()
                && m == mid
            {
                result = active && can_send;
            }
            let mut fields = rest.split_whitespace();
            let kind = fields.next().unwrap_or("");
            let port = fields.next().unwrap_or("");
            cur =
                (kind == "video").then_some((String::new(), port != "0" && !port.is_empty(), true));
        } else if let Some((m, _active, can_send)) = cur.as_mut() {
            if let Some(v) = line.strip_prefix("a=mid:") {
                *m = v.trim().to_string();
            } else if line == "a=sendonly" || line == "a=sendrecv" {
                *can_send = true;
            } else if line == "a=recvonly" || line == "a=inactive" {
                *can_send = false;
            }
        }
    }
    if let Some((m, active, can_send)) = cur.take()
        && m == mid
    {
        result = active && can_send;
    }
    result
}

/// Assign offered video MIDs to the tracks this sender actually
/// sends (etapa 3, 2.1). Labelled sections name their track;
/// unlabelled sections fill the remaining tracks in offer order
/// (screen first) — so a legacy viewer offering one unlabelled
/// video section against a screen+webcam sender gets the SCREEN
/// track exactly as before, and a webcam-only sender's single
/// section lands on the webcam. Sections for tracks not sent, and
/// surplus sections, stay unassigned (never written).
pub(crate) fn assign_offered_tracks(
    has_screen: bool,
    has_webcam: bool,
    offered: &[(String, Option<Track>)],
) -> Vec<(Track, String)> {
    let available = |t: Track| match t {
        Track::Screen => has_screen,
        Track::Webcam => has_webcam,
    };
    let mut slots: Vec<Option<Track>> = vec![None; offered.len()];
    let mut taken = [false, false];
    let idx = |t: Track| match t {
        Track::Screen => 0,
        Track::Webcam => 1,
    };
    for (i, &(_, hint)) in offered.iter().enumerate() {
        if let Some(t) = hint
            && available(t)
            && !taken[idx(t)]
        {
            slots[i] = Some(t);
            taken[idx(t)] = true;
        }
    }
    for (i, &(_, hint)) in offered.iter().enumerate() {
        if hint.is_some() || slots[i].is_some() {
            continue;
        }
        for t in [Track::Screen, Track::Webcam] {
            if available(t) && !taken[idx(t)] {
                slots[i] = Some(t);
                taken[idx(t)] = true;
                break;
            }
        }
    }
    offered
        .iter()
        .zip(slots)
        .filter_map(|((mid, _), t)| t.map(|t| (t, mid.clone())))
        .collect()
}

/// MID assignment used to wire `run_peer` (not admission pricing). A
/// screen-only sender keeping webcam OFF still owns the viewer's
/// offered webcam section so a live `set_webcam_enabled(true)` can
/// start feeding that already-negotiated MID without renegotiation.
fn assign_offered_track_mids(
    has_screen: bool,
    has_webcam: bool,
    offered: &[(String, Option<Track>)],
) -> Vec<(Track, String)> {
    if has_screen && !has_webcam {
        assign_offered_tracks(true, true, offered)
    } else {
        assign_offered_tracks(has_screen, has_webcam, offered)
    }
}

pub(crate) fn choose_tracks(
    upload: u32,
    used_kbps: u64,
    screen: Option<(LayerRates, LayerRates)>,
    webcam: Option<(LayerRates, LayerRates)>,
) -> Option<(Option<Layer>, Option<Layer>)> {
    fn initial(rates: LayerRates) -> Option<Layer> {
        if rates.contains(Layer::Low) {
            Some(Layer::Low)
        } else if rates.contains(Layer::High) {
            Some(Layer::High)
        } else {
            None
        }
    }
    fn smallest(rates: LayerRates) -> Option<u32> {
        [rates.high_kbps, rates.low_kbps]
            .into_iter()
            .flatten()
            .min()
    }
    // A track whose effective rates are empty is disabled right now
    // (e.g. webcam turned off between assignment and admission lock):
    // price it as absent so its empty candidate list never refuses a
    // screen that fits on its own.
    let screen = screen.filter(|(eff, _)| !eff.is_empty());
    let webcam = webcam.filter(|(eff, _)| !eff.is_empty());
    if screen.is_none() && webcam.is_none() {
        return None;
    }
    if upload == 0 {
        let s = match &screen {
            Some((eff, _)) if initial(*eff).is_some() => initial(*eff),
            Some(_) => return None,
            None => None,
        };
        let w = match &webcam {
            Some((eff, _)) if initial(*eff).is_some() => initial(*eff),
            Some(_) => return None,
            None => None,
        };
        return Some((s, w));
    }
    let remaining = upload_budget_kbps(upload).saturating_sub(used_kbps);
    let floor: u64 = [screen, webcam]
        .iter()
        .flatten()
        .map(|(eff, nom)| {
            smallest(*nom)
                .or_else(|| smallest(*eff))
                .map(u64::from)
                .unwrap_or(0)
        })
        .sum();
    if remaining < floor {
        return None;
    }
    let candidates = |track: &Option<(LayerRates, LayerRates)>| -> Option<Vec<(Layer, u32)>> {
        track.as_ref().map(|(eff, _)| {
            [Layer::High, Layer::Low]
                .into_iter()
                .filter_map(|l| eff.kbps(l).map(|k| (l, k)))
                .collect()
        })
    };
    let s_cands = candidates(&screen);
    let w_cands = candidates(&webcam);
    match (&s_cands, &w_cands) {
        (Some(s), Some(w)) => {
            for &(sl, sk) in s {
                for &(wl, wk) in w {
                    if u64::from(sk) + u64::from(wk) <= remaining {
                        return Some((Some(sl), Some(wl)));
                    }
                }
            }
            None
        }
        (Some(s), None) => s
            .iter()
            .find(|&&(_, kbps)| u64::from(kbps) <= remaining)
            .map(|&(l, _)| (Some(l), None)),
        (None, Some(w)) => w
            .iter()
            .find(|&&(_, kbps)| u64::from(kbps) <= remaining)
            .map(|&(l, _)| (None, Some(l))),
        (None, None) => None,
    }
}

/// Admission gate for `accept_offer` (and its insertion-time
/// revalidation): peer-count room first, then the budget layer
/// choice. `Err` carries the refusal reason shown to the viewer.
#[cfg_attr(not(test), allow(dead_code))] // production admission is the combined `choose_tracks`; tests pin this legacy screen-only form
pub(crate) fn admission(
    active: usize,
    max: usize,
    upload: u32,
    used_kbps: u64,
    rates: LayerRates,
    nominal: LayerRates,
) -> Result<Layer, String> {
    if active >= max {
        return Err(format!("A sala está cheia ({max} viewers)."));
    }
    choose_layer(upload, used_kbps, rates, nominal)
        .ok_or_else(|| "O upload de quem transmite não comporta mais um viewer.".to_string())
}

/// Total kbps accounted against the budget: every registered peer at
/// its selector's accounted rate (pending promotion counts High,
/// pending demotion still counts the layer in use -- see
/// `LayerSelector::accounted_kbps`) plus every in-flight reservation.
/// Callers hold the `peers` lock (and usually `reservations`), which
/// serializes this against admission, insertion conversion and
/// promotion authorization.
fn accounted_total(peers: &[Peer], reservations: &[Reservation]) -> u64 {
    // Both tracks spend the one budget (etapa 3, 2.1): a peer with
    // screen+webcam accounts screen + webcam, never either alone.
    // Selectors for unnegotiated tracks carry empty rates and
    // account 0, so legacy peers are unaffected.
    peers
        .iter()
        .map(|p| {
            u64::from(p.layer_sel.lock().unwrap().accounted_kbps())
                + u64::from(p.webcam_sel.lock().unwrap().accounted_kbps())
        })
        .sum::<u64>()
        + reservations
            .iter()
            .map(|r| u64::from(r.kbps) + r.webcam.map(|(_, kbps)| u64::from(kbps)).unwrap_or(0))
            .sum::<u64>()
}

/// Local-only connection log for METRICS M2.1 (success rate in real use). No names, no IPs (N9).
fn log_connection(connected: bool, route: &str, dur: Duration) {
    use std::io::Write;
    let dir = crate::platform::paths::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("connections.csv");
    let new = !path.exists();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        if new {
            let _ = writeln!(f, "unix_time,connected,route,seconds");
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let line = format!("{ts},{},{},{}\n", connected as u8, route, dur.as_secs());
        let _ = f.write_all(line.as_bytes());
    }
}

fn clean_name(n: &str) -> String {
    let n: String = n.chars().filter(|c| !c.is_control()).take(24).collect();
    if n.trim().is_empty() {
        "Amigo".into()
    } else {
        n.trim().to_string()
    }
}

/// (is private/link-local/CGNAT, is NOT public)
fn is_private_or_cgnat(ip: IpAddr) -> (bool, bool) {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            let cgnat = o[0] == 100 && (64..128).contains(&o[1]);
            let p = v.is_private() || v.is_link_local() || cgnat || v.is_loopback();
            (p, p)
        }
        IpAddr::V6(v) => {
            let global = (v.segments()[0] & 0xe000) == 0x2000;
            (!global, !global)
        }
    }
}

/// Virtual host-only adapters (WSL, Hyper-V, VirtualBox, VMware, Docker) rarely carry real peer
/// routes and multiply idle UDP reader threads per peer. Skip them when real interfaces exist.
fn is_virtual_iface(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("vethernet")
        || n.contains("wsl")
        || n.contains("hyper-v")
        || n.contains("virtualbox")
        || n.contains("vmware")
        || n.contains("docker")
}

/// One UDP socket per usable local address (so str0m knows the exact local candidate).
fn bind_sockets() -> Result<Vec<UdpSocket>> {
    let mut primary = Vec::new();
    let mut fallback = Vec::new();
    let mut seen_ips = Vec::new();
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = iface.ip();
        if ip.is_loopback() || seen_ips.contains(&ip) {
            continue;
        }
        match ip {
            IpAddr::V4(v) if v.is_link_local() => continue,
            IpAddr::V6(v) if (v.segments()[0] & 0xe000) != 0x2000 => continue, // only global IPv6
            _ => {}
        }
        seen_ips.push(ip);
        if is_virtual_iface(&iface.name) {
            fallback.push(ip);
        } else {
            primary.push(ip);
        }
    }
    let ips = if primary.is_empty() {
        fallback
    } else {
        primary
    };
    let mut out = Vec::new();
    for ip in ips {
        if let Ok(s) = UdpSocket::bind(SocketAddr::new(ip, 0)) {
            tune_udp_socket(&s, WEBRTC_UDP_BUF_BYTES);
            out.push(s);
        }
    }
    if out.is_empty() {
        bail!("nenhuma interface de rede disponível");
    }
    Ok(out)
}

/// Maps capture timestamps (QPC, 100 ns) to `Instant`.
#[derive(Clone, Copy)]
struct QpcClock {
    base_instant: Instant,
    base_100ns: i64,
}

impl QpcClock {
    fn new() -> Self {
        Self {
            base_instant: Instant::now(),
            base_100ns: qpc_now_100ns(),
        }
    }
    fn instant(&self, t_100ns: i64) -> Instant {
        let d = t_100ns - self.base_100ns;
        if d >= 0 {
            self.base_instant + Duration::from_nanos(d as u64 * 100)
        } else {
            self.base_instant
                .checked_sub(Duration::from_nanos((-d) as u64 * 100))
                .unwrap_or(self.base_instant)
        }
    }
}

/// Monotonic capture/pacing clock in 100 ns units (QPC on Windows, CLOCK_MONOTONIC on Linux).
pub fn qpc_now_100ns() -> i64 {
    crate::platform::clock::now_100ns()
}

/// Defined legacy fallback (str0m's default High 3.1): only for a
/// High/Constrained High SPS, and only as this exact entry.
const LEGACY_HIGH_64001F: u32 = 0x64001f;

/// Full `profile-level-id` (`profile_idc | constraints | level_idc`)
/// packed from the SPS actually carried by this AU, if it carries one.
/// Read-only: the AU is sent exactly as encoded, never rewritten to
/// fit a profile label.
fn sps_profile_level_id(au: &[u8]) -> Option<u32> {
    parse_sps_profile(au).map(|(p, c, l)| profile_level_id(p, c, l))
}

/// Score for transporting the emitted SPS (`sps_plid`, full triple)
/// on one negotiated payload; `None` = cannot transport. Mode 1 is
/// required (mode 0 cannot FU-A-fragment our AUs) and the candidate
/// profile must be known. Tiers, each dominating the level bonus
/// (exact level, then higher, then lower):
/// - 100: candidate profile-level-id identical to the SPS.
/// - 80: same profile_idc AND same class ([`classify_sps_profile`]),
///   so `644c2a` is Constrained High and prefers `640c2a`; a plain
///   High SPS on a Constrained candidate (or vice versa, legacy
///   aside) scores `None` -- class must be coherent.
/// - 40: legacy `64001f`, only for a High/Constrained High SPS.
///
/// Everything else is incompatible: drop the AU, never relabel it.
fn h264_transportable_score(
    sps_plid: u32,
    packetization_mode_1: bool,
    candidate_plid: Option<u32>,
) -> Option<i32> {
    if !packetization_mode_1 {
        return None;
    }
    let candidate_plid = candidate_plid?;
    let sps_profile = sps_plid >> 16;
    let sps_class =
        classify_sps_profile((sps_profile & 0xff) as u8, ((sps_plid >> 8) & 0xff) as u8);
    let cand_profile = candidate_plid >> 16;
    let cand_class = classify_sps_profile(
        (cand_profile & 0xff) as u8,
        ((candidate_plid >> 8) & 0xff) as u8,
    );
    let tier = if candidate_plid == sps_plid {
        100
    } else if cand_profile == sps_profile && cand_class == sps_class {
        80
    } else if candidate_plid == LEGACY_HIGH_64001F
        && matches!(sps_class, SpsProfile::High | SpsProfile::ConstrainedHigh)
    {
        40
    } else {
        return None;
    };
    let (sps_level, cand_level) = (sps_plid & 0xff, candidate_plid & 0xff);
    let level_bonus = if cand_level == sps_level {
        10
    } else if cand_level > sps_level {
        5
    } else {
        2
    };
    Some(tier + level_bonus)
}

/// Adds packetization-mode=1 High at level 4.2 on top of str0m's default H264
/// list, whose best High entry is 64001f (level 3.1) -- scoring alone cannot
/// offer a level the configured list does not contain. Call after
/// `enable_h264(true)` (which rewrites the H264 entries) and before `build`.
///
/// Two entries, because str0m (following RFC 6184 table 5) treats the
/// constraint byte as part of the profile: `64002a` is plain High (pattern
/// 0x00) and `640c2a` is Constrained High (pattern 0x0c), and they only match
/// peers offering the same profile. The SPS constraint byte varies by
/// backend and by fallback (MF 257 accepted or refused, VA driver,
/// OpenH264), and SDP precedes the first frame, so both profiles are
/// offered and the sender picks between the negotiated entries from
/// the emitted SPS (see `Msg::Video` in `run_peer`), never from the
/// platform or the requested MF type. Keeping both entries also
/// preserves strict peers that offer only `640c..` and legacy peers
/// (e.g. only `64001f`): they still negotiate an entry instead of
/// failing. str0m matches by profile,
/// penalizes level distance, and keeps the locally configured level in the
/// answer: a native peer negotiates a 4.2 entry, a peer offering only 64001f
/// still negotiates that entry (SDP success then is no proof the 4.2 SPS
/// plays there -- compatibility with such peers stays open, see the tests).
pub(crate) fn add_h264_high_4_2(cfg: &mut RtcConfig) {
    let codecs = cfg.codec_config();
    codecs.add_h264(116.into(), Some(117.into()), true, 0x64002a);
    codecs.add_h264(126.into(), Some(113.into()), true, 0x640c2a);
}

/// First negotiated payload of a non-H.264 codec (Opus). H.264 is
/// deliberately NOT picked here: without an SPS there is no honest
/// profile preference (SDP precedes the first frame), and with one the
/// transportable choice is `pick_transportable_pt_for_sps`.
pub(crate) fn pick_pt(rtc: &mut Rtc, mid: Mid, codec: Codec) -> Option<Pt> {
    let w = rtc.writer(mid)?;
    w.payload_params()
        .find(|p| p.spec().codec == codec)
        .map(|p| p.pt())
}

/// Initial negotiability WITHOUT any SPS: a packetization-mode-1 H.264
/// payload was negotiated. Existence only, for cohort readiness --
/// this never selects the sending PT (mode 0 counts as not negotiable
/// because it cannot fragment our AUs; see
/// `h264_transportable_score`).
fn has_negotiable_h264_pt(rtc: &mut Rtc, mid: Mid) -> bool {
    let Some(w) = rtc.writer(mid) else {
        return false;
    };
    w.payload_params().any(|p| {
        let s = p.spec();
        s.codec == Codec::H264 && s.format.packetization_mode == Some(1)
    })
}

/// The effectively transportable payload for an observed SPS: the
/// best-scoring negotiated packetization-mode-1 entry (see
/// `h264_transportable_score`), or `None` when none is compatible
/// (the defined legacy entry included) -- callers must then drop the
/// AU unrewritten, never relabel it.
fn pick_transportable_pt_for_sps(rtc: &mut Rtc, mid: Mid, sps_plid: u32) -> Option<Pt> {
    let w = rtc.writer(mid)?;
    let mut best: Option<(i32, Pt)> = None;
    for p in w.payload_params() {
        let s = p.spec();
        if s.codec != Codec::H264 {
            continue;
        }
        let Some(score) = h264_transportable_score(
            sps_plid,
            s.format.packetization_mode == Some(1),
            s.format.profile_level_id,
        ) else {
            continue;
        };
        if best.map(|(b, _)| score > b).unwrap_or(true) {
            best = Some((score, p.pt()));
        }
    }
    best.map(|(_, pt)| pt)
}

/// Negotiated `profile-level-id` of a chosen payload type (for logs/tests).
fn pt_profile_level_id(rtc: &mut Rtc, mid: Mid, pt: Pt) -> Option<u32> {
    let w = rtc.writer(mid)?;
    w.payload_params()
        .find(|p| p.pt() == pt)
        .and_then(|p| p.spec().format.profile_level_id)
}

/// PT for sending, derived from the FULL SPS carried by this AU
/// (profile, constraints, level): `640c2a` picks the Constrained High
/// entry, plain-High `64002a` picks the plain entry, a Main SPS picks
/// a negotiated Main entry -- never a High one. An AU without SPS
/// keeps the current choice. Re-picking only ever switches among
/// already-negotiated PTs; when no negotiated payload can transport
/// the observed SPS (defined legacy `64001f` included), the choice is
/// `None` -- an explicit incompatible-profile drop. The previously
/// locked PT is NOT kept as a fallback in that case, and the AU itself
/// is sent exactly as encoded, never rewritten to fit a label.
/// The lock stores the full SPS profile-level-id, not its constraint
/// byte alone.
fn sps_pt_choice(
    rtc: &mut Rtc,
    mid: Mid,
    locked: Option<(Pt, u32)>,
    au: &[u8],
) -> Option<(Pt, u32)> {
    let Some(sps_plid) = sps_profile_level_id(au) else {
        return locked;
    };
    if locked.is_some_and(|(_, locked_plid)| locked_plid == sps_plid) {
        return locked;
    }
    pick_transportable_pt_for_sps(rtc, mid, sps_plid).map(|pt| (pt, sps_plid))
}

/// Per-peer SPS/PT state across AUs. `AwaitingSps` (nothing observed
/// yet) is deliberately distinct from `Incompatible` (an SPS was
/// observed but no negotiated packetization-mode-1 PT -- legacy entry
/// included -- can transport it): the latter drops AUs without a PT
/// and silences this peer's recovery asks, so an incompatible IDR
/// cannot be re-requested forever. Observation continues in both
/// non-`Ready` states, so a later compatible SPS (e.g. after a
/// mid-stream profile change) resumes sending on its freshly picked
/// PT -- never on a stale lock, never rewritten.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum SpsPtState {
    #[default]
    AwaitingSps,
    Ready {
        pt: Pt,
        sps_plid: u32,
    },
    Incompatible {
        sps_plid: u32,
    },
}

impl SpsPtState {
    fn locked(self) -> Option<(Pt, u32)> {
        match self {
            Self::Ready { pt, sps_plid } => Some((pt, sps_plid)),
            Self::AwaitingSps | Self::Incompatible { .. } => None,
        }
    }

    fn is_awaiting(self) -> bool {
        matches!(self, Self::AwaitingSps)
    }

    fn is_incompatible(self) -> bool {
        matches!(self, Self::Incompatible { .. })
    }

    /// Whether this peer may make a recovery ask (PLI/FIR or
    /// congestion `needs_kf`, queue-full marks included): only an
    /// observed incompatible SPS silences it. `AwaitingSps` (SPS
    /// still unknown) stays askable, preserving the initial IDR and
    /// normal awaiting recovery; the coalesced initial request is
    /// not gated here (it is one-shot and serves the whole cohort).
    fn can_request_recovery(self) -> bool {
        !self.is_incompatible()
    }

    /// Observe one AU through `sps_pt_choice` (reusing its scoring):
    /// returns true only on a state change, which is also the peer
    /// loop's log gate -- repeated identical incompatible SPSs change
    /// nothing and so do not re-log. While `Ready`, only keyframe AUs
    /// are observed (a STREAM_CHANGE surfaces on the next IDR); while
    /// awaiting/incompatible every AU is, so a future SPS is never
    /// missed. An AU without SPS changes nothing.
    fn observe_au(&mut self, rtc: &mut Rtc, mid: Mid, au: &[u8], keyframe: bool) -> bool {
        if matches!(self, Self::Ready { .. }) && !keyframe {
            return false;
        }
        let Some(sps_plid) = sps_profile_level_id(au) else {
            return false;
        };
        let next = match sps_pt_choice(rtc, mid, self.locked(), au) {
            Some((pt, sps_plid)) => Self::Ready { pt, sps_plid },
            None => Self::Incompatible { sps_plid },
        };
        let changed = next != *self;
        *self = next;
        changed
    }
}

/// Whether a `PeerStats` event demonstrates recent TWCC feedback.
/// In str0m 0.26.0 `egress_loss_fraction` is
/// `TwccSendRegister::loss(1 s, now)`, which counts only packets
/// with a recv_report whose send time is inside the last second:
/// `Some` (including exactly 0.0) proves feedback arrived for
/// recently sent packets; `None` renews nothing. `bwe_tx` is the
/// retained `last_estimate` (the configured preset before any
/// feedback) and `rtt` is retained from the most recently reported
/// packet -- neither demonstrates feedback, so neither is evidence.
/// Stats arrive on the 1 s interval set in `host_rtc_config`.
pub(crate) fn peer_stats_shows_recent_feedback(s: &str0m::stats::PeerStats) -> bool {
    s.egress_loss_fraction.is_some()
}

/// Brief-upgrade access from a peer thread: the `Arc` lives only inside
/// this helper (never retained past the call, so dropping the session
/// still closes the hub under live threads), and the caller fires
/// `on_keyframe` only after it drops. The effective layer is read and
/// the ask registered under the same selector guard (see
/// `Hub::initial_request_effective`), so no retarget can land between
/// the read and the registration. Dropped hub answers `Done` (cancel)
/// with the layer read standalone.
/// Webcam twin of `weak_initial_request_effective` (etapa 3, 2.1):
/// same atomic read+register against the webcam coalescer.
fn weak_initial_request_effective_webcam(
    hub: &Weak<Hub>,
    id: u64,
    sel: &Arc<Mutex<LayerSelector>>,
) -> (Layer, Initial) {
    match hub.upgrade() {
        Some(h) => h.initial_request_effective_webcam(id, sel),
        None => (sel.lock().unwrap().effective(), Initial::Done),
    }
}

fn weak_initial_request_effective(
    hub: &Weak<Hub>,
    id: u64,
    sel: &Arc<Mutex<LayerSelector>>,
) -> (Layer, Initial) {
    match hub.upgrade() {
        Some(h) => h.initial_request_effective(id, sel),
        None => (sel.lock().unwrap().effective(), Initial::Done),
    }
}

/// Sender track a newly added video section (`Event::MediaAdded` in
/// `run_peer`) feeds. An explicitly assigned MID always feeds its
/// assigned track -- screen included, whenever the assignment map
/// is non-empty (the normal labelled/two-track case). The legacy
/// screen fallback applies only when the WHOLE assignment map is
/// empty (a legacy offer the parser could not label): an MID absent
/// from a non-empty map is a section this sender does not fill and
/// feeds nothing, so it is never written. (This used to be one
/// `Some(Screen) | None if map.is_empty()` arm, whose guard binds
/// to BOTH alternatives -- an explicitly assigned screen MID could
/// therefore never install `video_mid`.)
fn media_added_video_track(track_mids: &[(Track, Mid)], mid: Mid) -> Option<Track> {
    match track_mids.iter().find(|(_, m)| *m == mid) {
        Some((track, _)) => Some(*track),
        None if track_mids.is_empty() => Some(Track::Screen),
        None => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_peer(
    mut rtc: Rtc,
    sockets: Vec<Arc<UdpSocket>>,
    rx: Receiver<Msg>,
    info: Arc<Mutex<PeerInfo>>,
    on_keyframe: KeyframeFn,
    qpc: QpcClock,
    queued_video: Arc<AtomicUsize>,
    needs_kf: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    peer_id: u64,
    hub: Weak<Hub>,
    layer_sel: Arc<Mutex<LayerSelector>>,
    // Selector-clock origin, stamped by `accept_offer` on the
    // `Peer` before the spawn: hub-side delivery commits
    // (`commit_admit`) and this loop's elapsed reads share it.
    started: Instant,
    // Etapa 3, 2.1: which negotiated MID carries which sender
    // track (empty = legacy offer the parser could not label:
    // the first video MID is the screen, as before). The webcam
    // track runs its own selector/queue/keyframe state below;
    // Opus audio is only ever written when a screen MID exists
    // (or the legacy empty assignment).
    track_mids: Vec<(Track, Mid)>,
    webcam_sel: Arc<Mutex<LayerSelector>>,
    queued_webcam: Arc<AtomicUsize>,
    needs_kf_webcam: Arc<AtomicBool>,
    // Router mappings stay alive until this peer loop exits.
    _mappings: Vec<crate::netcheck::PortMappingGuard>,
) -> Result<()> {
    // Per-layer IDR ask (forwarded by the hub to the encoder's
    // IdrGate, the sole limiter/coalescer), falling back to the
    // legacy all-layers callback when the hub is already gone.
    // Returns whether the ask reached the encoder gate, so recovery
    // suppression only re-anchors on forwarded asks.
    let request_layer = |layer: Layer| match hub.upgrade() {
        Some(h) => h.request_layer_keyframe(layer),
        None => {
            on_keyframe();
            true
        }
    };
    // Webcam twin: asks only the webcam encoders; with the hub gone
    // there is no legacy callback to fall back to (never the
    // screen's), so the ask simply does not forward.
    let request_webcam_layer = |layer: Layer| match hub.upgrade() {
        Some(h) => h.request_track_keyframe(Track::Webcam, layer),
        None => false,
    };
    let track_of_mid = |mid: Mid| track_mids.iter().find(|(_, m)| *m == mid).map(|(t, _)| *t);
    let peer_has_screen =
        track_mids.is_empty() || track_mids.iter().any(|(t, _)| *t == Track::Screen);
    let mut applied_bwe_range: Option<(u32, u32)> = None;
    let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
        .into_iter()
        .filter_map(|s| s.local_addr().ok().map(|a| (a, s)))
        .collect();
    let mut video_mid: Option<Mid> = None;
    // Optional viewer->host decode-pressure channel (1.4): identified by
    // label at `ChannelOpen`, deduped per session by `pressure_receiver`,
    // applied only to THIS peer's selector. Absent (no compliant viewer
    // channel) the peer simply never sets the gate.
    let mut pressure_channel: Option<str0m::channel::ChannelId> = None;
    let mut pressure_receiver = DecodePressureReceiver::default();
    let mut webcam_pressure_receiver = DecodePressureReceiver::default();
    // Focus asks (2.2) on the same channel: own dedupe receiver,
    // acks queued during event drain and flushed after the media
    // batch below, and one pending-delivery slot per track (the
    // newest generation wins; stale generations never ack).
    let mut focus_receiver = FocusReceiver::default();
    let mut focus_out: Vec<String> = Vec::new();
    let mut focus_screen_pending: Option<FocusSenderPending> = None;
    let mut focus_webcam_pending: Option<FocusSenderPending> = None;
    // Budget-evidence queries (R4): own receiver/seq space, one
    // pending query per track (newest replaces), answered after
    // the media batch from the last-written slot below -- the
    // real `Msg` layer + guard-stamped RTP of the newest AU
    // actually written to this peer, whatever switch (explicit,
    // TWCC, decode pressure) put it there.
    let mut budget_receiver = BudgetReceiver::default();
    let mut budget_out: Vec<String> = Vec::new();
    let mut screen_budget_query: Option<BudgetQueryMsg> = None;
    let mut webcam_budget_query: Option<BudgetQueryMsg> = None;
    let mut screen_last_written: Option<(Layer, i64)> = None;
    let mut webcam_last_written: Option<(Layer, i64)> = None;
    // Shared raw RTP timestamp guards (2.2): stamped on every AU
    // actually written to this peer, per track, so a focus ack
    // names the exact AU by the timestamp transmitted for it --
    // the same value the viewer reads back from `MediaData.time`,
    // with no per-side anchor that a lost AU could shift apart.
    let mut screen_rtp_guard = RtpTimestampGuard::default();
    let mut webcam_rtp_guard = RtpTimestampGuard::default();
    let mut video_sps = SpsPtState::AwaitingSps;
    let mut video_negotiable = false;
    // Webcam-track twins of the screen state below (etapa 3, 2.1):
    // independent SPS/PT lock, initial cohort, recovery throttle and
    // queue-shed gate, so neither track's keyframe needs can spend
    // or suppress the other's IDR asks.
    let mut webcam_mid: Option<Mid> = None;
    let mut webcam_sps = SpsPtState::AwaitingSps;
    let mut webcam_negotiable = false;
    let mut webcam_initial = Initial::Idle;
    let mut webcam_initial_layer = Layer::Low;
    let mut webcam_sent_keyframe = false;
    let mut webcam_recovery = RecoveryThrottle::default();
    let mut webcam_awaiting_kf = false;
    let mut audio: Option<(Mid, Pt)> = None;
    let mut connected = false;
    let mut awaiting_kf = false;
    let mut disconnected_at: Option<Instant> = None;
    let mut initial = Initial::Idle;
    // Layer of the latest initial ask: its cohort's deadline caps the
    // recv wait below while `Pending` (a retarget re-asks next pass).
    let mut initial_layer = Layer::Low;
    // True once a keyframe AU was actually written to this peer: splits
    // initial-class requests (coalesced) from delivered-peer recovery.
    let mut sent_keyframe = false;
    // Recovery-ask suppression anchored at cohort fulfillment
    // (see `RecoveryThrottle`); replaces the stale `last_kf` clock
    // that was never restarted when the cohort fired.
    let mut recovery = RecoveryThrottle::default();
    let mut sent_bytes = 0u64;
    let mut sent_mark = (Instant::now(), 0u64);
    // Kick str0m's ICE agent immediately (poll_timeout stays None until the first Timeout input,
    // which otherwise stalls ICE connectivity checks for the full 1 s stats interval).
    rtc.handle_input(Input::Timeout(started))?;
    loop {
        // Release wins over queued media: `close_all`/`kick` set this
        // flag before enqueueing `Msg::Close`, so a peer that wakes
        // with a backlog disconnects here instead of first draining
        // (and emitting) whatever sits ahead of the Close. The flush
        // below is the same disconnect path as the Close arm.
        if closed.load(Relaxed) {
            say_goodbye(&mut rtc, &sock_map);
            return Ok(());
        }
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(e) => match e {
                    // The viewer left: free its slot now, not when ICE expires.
                    Event::Closed => return Ok(()),
                    Event::Connected => {
                        connected = true;
                        disconnected_at = None;
                        info.lock().unwrap().connected = true;
                        // No keyframe request here: the initial request is
                        // coalesced after the output drain (see below), once
                        // a negotiable video payload is also known.
                    }
                    Event::MediaAdded(m) => {
                        if m.kind == MediaKind::Video {
                            match media_added_video_track(&track_mids, m.mid) {
                                Some(Track::Webcam) => {
                                    // Webcam section: remember its MID
                                    // and negotiability only (PT waits
                                    // for its first SPS-bearing AU,
                                    // exactly like the screen track).
                                    webcam_mid = Some(m.mid);
                                    webcam_negotiable = has_negotiable_h264_pt(&mut rtc, m.mid);
                                }
                                Some(Track::Screen) => {
                                    // SDP precedes the first frame: no SPS is observable
                                    // yet, so only remember the mid. The PT is picked
                                    // lazily from the first SPS-bearing AU in
                                    // `Msg::Video`; both High patterns are already in
                                    // the negotiated answer, so no renegotiation.
                                    video_mid = Some(m.mid);
                                    // Existence only (cohort readiness): some
                                    // packetization-mode-1 H.264 PT negotiated.
                                    // The sending PT is NOT chosen here: that
                                    // choice waits for the first SPS-bearing AU
                                    // (`sps_pt_choice`), so readiness never
                                    // waits on the SPS/IDR itself, and no
                                    // platform/default preference is guessed.
                                    video_negotiable = has_negotiable_h264_pt(&mut rtc, m.mid);
                                }
                                // A video section this sender does not
                                // fill (not assigned at admission) is
                                // never written.
                                _ => {}
                            }
                        } else if peer_has_screen {
                            // Opus belongs to the SCREEN track's PC
                            // audio (etapa 3, 2.1): a webcam-only peer
                            // never gets an audio writer.
                            audio = pick_pt(&mut rtc, m.mid, Codec::Opus).map(|pt| (m.mid, pt));
                        }
                    }
                    Event::KeyframeRequest(req_mid) => {
                        let now_ms = started.elapsed().as_millis() as u64;
                        if track_of_mid(req_mid.mid) == Some(Track::Webcam) {
                            // Webcam PLI/FIR: same delivery split and
                            // anchored suppression as the screen arm,
                            // against the webcam's own state/selector
                            // — a webcam PLI never asks the screen
                            // encoders (and vice versa below).
                            let eligible = webcam_sps.can_request_recovery()
                                && (webcam_sent_keyframe || webcam_initial == Initial::Done);
                            webcam_recovery.try_fire(now_ms, eligible, &mut || {
                                let layer = webcam_sel.lock().unwrap().effective();
                                request_webcam_layer(layer)
                            });
                        } else {
                            // PLI/FIR, split by delivery: a peer that already
                            // received a keyframe, or whose cohort already
                            // fired (`Done`), is recovery-eligible -- but the
                            // throttle is anchored at that cohort fulfillment
                            // (and at the keyframe delivery itself), so a PLI
                            // generated before the cohort IDR reached this
                            // peer cannot ask for a second IDR right after
                            // the transition to `Done`. A peer still waiting
                            // for its first frame is initial-class: the
                            // post-drain step below coalesces it instead of
                            // letting it emit the cohort's IDR early and
                            // re-lock the gate. The encoder's `IdrGate`
                            // remains the global one-IDR-per-second authority.
                            // An observed incompatible SPS silences this
                            // peer: its PLI/FIR cannot yield a transportable
                            // IDR while the profile stays incompatible.
                            let now_ms = started.elapsed().as_millis() as u64;
                            let eligible = video_sps.can_request_recovery()
                                && (sent_keyframe || initial == Initial::Done);
                            // PLI/FIR asks for the layer this peer is
                            // actually receiving (or switching to); the
                            // throttle re-anchors only if forwarded. The
                            // `layer_sel` guard is dropped (`let` ends its
                            // lifetime) BEFORE `request_layer` runs the
                            // encoder callback -- a guard temporary in the
                            // call argument would stay locked through it.
                            recovery.try_fire(now_ms, eligible, &mut || {
                                let layer = layer_sel.lock().unwrap().effective();
                                request_layer(layer)
                            });
                        }
                    }
                    Event::EgressBitrateEstimate(kind) => {
                        // Every egress estimate is shown as this peer's
                        // BWE, but only measurable TWCC updates feed
                        // its layer selector (`on_bwe_kind`): REMB is
                        // the receiver's estimate and never proves this
                        // sender's probing headroom; a TWCC
                        // `can_probe: false` (retained estimate) and
                        // the `can_probe: true` activation edge
                        // (initial/retained estimate, str0m 0.26.0
                        // `session.rs` `(true, _)` arm) invalidate /
                        // start no window -- see `LayerSelector`.
                        let shown = match &kind {
                            BweKind::Twcc { estimate, .. } | BweKind::Remb { estimate, .. } => {
                                Some((estimate.as_u64() / 1000) as u32)
                            }
                            _ => None,
                        };
                        if let Some(kbps) = shown {
                            info.lock().unwrap().bwe_kbps = Some(kbps);
                        }
                        let now_ms = started.elapsed().as_millis() as u64;
                        // `let` (not `if let` scrutinee): the
                        // `layer_sel` guard drops at the `;`, before
                        // any `request_layer` callback below.
                        let target = layer_sel.lock().unwrap().on_bwe_kind(&kind, now_ms);
                        // Only a demotion (switch already begun in
                        // the selector) requests an IDR here. A
                        // promotion target is only TWCC proof: the
                        // tick block below asks the hub to authorize
                        // it against the upload budget first.
                        if let Some(target) = target
                            && target == Layer::Low
                        {
                            // Displayed layer is NOT set here: it is
                            // published by the hub when the target's
                            // decodable AU is actually routed
                            // (`commit_admit`), never optimistically
                            // at switch begin (a cancelled switch
                            // would strand the label on the target).
                            request_layer(target);
                        }
                        // Webcam selector fed with the same sample
                        // (per-track demotion proof; the combined
                        // budget is enforced at promotion/admission).
                        let wtarget = webcam_sel.lock().unwrap().on_bwe_kind(&kind, now_ms);
                        if let Some(target) = wtarget
                            && target == Layer::Low
                        {
                            request_webcam_layer(target);
                        }
                    }
                    Event::PeerStats(s) => {
                        // Recent-feedback evidence for a held TWCC
                        // estimate lives here, not in the estimate
                        // events: `egress_loss_fraction` is `Some`
                        // only when TWCC reported packets sent in the
                        // last second (see `peer_stats_shows_recent_feedback`).
                        // `bwe_tx` (retained estimate, preset before
                        // any feedback) and the retained RTT prove
                        // nothing and are never fed to the selector.
                        let feedback = peer_stats_shows_recent_feedback(&s);
                        let loss_fraction = s.egress_loss_fraction;
                        {
                            let mut i = info.lock().unwrap();
                            if let Some(pair) = &s.selected_candidate_pair {
                                if let Some(rtt) = pair.current_round_trip_time {
                                    i.rtt_ms = Some(rtt.as_millis() as u32);
                                }
                                i.route = route_label(pair.local.addr, pair.remote.addr);
                            }
                            if let Some(rtt) = s.rtt {
                                i.rtt_ms = Some(rtt.as_millis() as u32);
                            }
                            i.loss_pct = s.egress_loss_fraction.map(|f| f * 100.0);
                        }
                        if feedback {
                            let now_ms = started.elapsed().as_millis() as u64;
                            // Same guard drop as the estimate arm:
                            // extracted in a `let`, dropped before
                            // `request_layer`.
                            let target = layer_sel
                                .lock()
                                .unwrap()
                                .on_peer_stats_feedback(loss_fraction, now_ms);
                            if let Some(target) = target
                                && target == Layer::Low
                            {
                                request_layer(target);
                            }
                            let wtarget = webcam_sel
                                .lock()
                                .unwrap()
                                .on_peer_stats_feedback(loss_fraction, now_ms);
                            if let Some(target) = wtarget
                                && target == Layer::Low
                            {
                                request_webcam_layer(target);
                            }
                        }
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        disconnected_at.get_or_insert_with(Instant::now);
                    }
                    Event::IceConnectionStateChange(
                        IceConnectionState::Connected | IceConnectionState::Completed,
                    ) => {
                        disconnected_at = None;
                    }
                    Event::ChannelOpen(id, label)
                        if pressure_channel.is_none() && label == DECODE_PRESSURE_CHANNEL_LABEL =>
                    {
                        pressure_channel = Some(id);
                    }
                    Event::ChannelData(d) if pressure_channel == Some(d.id) => {
                        // Focus ask first (2.2): explicit per-track layer
                        // request from this viewer. It never feeds the
                        // pressure selectors; its acks go back on this
                        // same channel, but only from the sending path
                        // below, once an AU qualifying for this ask is
                        // actually written -- settled or switching, no
                        // ack names a frame that does not exist yet.
                        // The ask only snapshots the gate state the
                        // delivery-time classification needs.
                        if let Some(msg) = parse_focus_request(&d.data, d.binary) {
                            if focus_receiver.accept(&msg) {
                                let sel_arc = match msg.track {
                                    Track::Screen => &layer_sel,
                                    Track::Webcam => &webcam_sel,
                                };
                                // Settled/begun/refused is decided
                                // by the mutation itself, under the
                                // same selector guard (hub budget
                                // lock order preserved inside
                                // `try_focus_track_outcome`): a
                                // pending IDR committing while the
                                // hub locks were taken settles the
                                // selector first, so this ask reads
                                // as continuity instead of a stale
                                // refusal. No earlier separate read,
                                // and no selector read at write time.
                                let outcome = match hub.upgrade() {
                                    Some(h) => h.try_focus_track_outcome(
                                        msg.track, peer_id, sel_arc, msg.layer,
                                    ),
                                    None => sel_arc
                                        .lock()
                                        .unwrap()
                                        .request_layer_explicit_outcome(msg.layer),
                                };
                                let gate_open_at = hub
                                    .upgrade()
                                    .and_then(|h| h.focus_gate_open_at(msg.track, msg.layer));
                                let pending_slot = match msg.track {
                                    Track::Screen => &mut focus_screen_pending,
                                    Track::Webcam => &mut focus_webcam_pending,
                                };
                                // A genuinely refused ask (pressure/
                                // budget/missing layer: not settled
                                // and nothing begun) leaves no
                                // generation behind -- a later TWCC
                                // promotion must not complete it. The
                                // settled case (incl. single-layer
                                // fallback on its sole layer) keeps
                                // its continuity ack.
                                *pending_slot = focus_pending_slot(
                                    outcome,
                                    FocusSenderPending {
                                        generation: msg.generation,
                                        layer: msg.layer,
                                        was_settled: outcome.was_settled(),
                                        gate_open_at,
                                        ask_at: Instant::now(),
                                    },
                                );
                                if let Some(layer) = outcome.begun_layer() {
                                    match msg.track {
                                        Track::Screen => {
                                            request_layer(layer);
                                        }
                                        Track::Webcam => {
                                            request_webcam_layer(layer);
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        // Budget-evidence query: solicited proof of
                        // the last written AU's real layer (never
                        // fed to any selector, never completing a
                        // click -- answering it is deferred to the
                        // post-batch flush, from the last-written
                        // slot, so the answer names an AU this peer
                        // loop has actually written).
                        if let Some(msg) = parse_budget_query(&d.data, d.binary) {
                            if budget_receiver.accept(&msg) {
                                match msg.track {
                                    Track::Screen => screen_budget_query = Some(msg),
                                    Track::Webcam => webcam_budget_query = Some(msg),
                                }
                            }
                            continue;
                        }
                        // Decode-pressure signal for this peer alone;
                        // timestamp taken under `layer_sel`, so it
                        // serializes with `commit_admit` stamps. The
                        // guard drops before any IDR callback below.
                        let target = {
                            let mut sel = layer_sel.lock().unwrap();
                            let now_ms = started.elapsed().as_millis() as u64;
                            apply_decode_pressure(
                                &mut pressure_receiver,
                                &mut sel,
                                &d.data,
                                d.binary,
                                now_ms,
                            )
                        };
                        // Same signal, webcam selector (its own dedupe
                        // receiver over the same seq stream): viewer
                        // decode overload gates both tracks, each
                        // demotion asking only its own encoders.
                        let wtarget = {
                            let mut sel = webcam_sel.lock().unwrap();
                            let now_ms = started.elapsed().as_millis() as u64;
                            apply_decode_pressure(
                                &mut webcam_pressure_receiver,
                                &mut sel,
                                &d.data,
                                d.binary,
                                now_ms,
                            )
                        };
                        // Pressure cancelling a pending High ask
                        // or demoting settled High (`Some` target)
                        // retires that track's delivery generation:
                        // a later TWCC promotion must not complete
                        // the cancelled click. Each track clears
                        // only its own slot; the other track's
                        // generation is isolated.
                        clear_focus_pending_on_pressure(&mut focus_screen_pending, target);
                        clear_focus_pending_on_pressure(&mut focus_webcam_pending, wtarget);
                        // Direct gate ask only on the delivery split
                        // PLI/recovery already use: delivered, or
                        // initial cohort already consumed (`Done`,
                        // whose loop will never re-ask). An
                        // undelivered peer still in its cohort is
                        // initial-class: the post-drain initial block
                        // re-asks the coalescer with the selector's
                        // new effective layer this same pass, so the
                        // demotion follows the cohort window instead
                        // of bypassing (and re-locking) it.
                        if let Some(layer) = target
                            && (sent_keyframe || initial == Initial::Done)
                        {
                            request_layer(layer);
                        }
                        if let Some(layer) = wtarget
                            && (webcam_sent_keyframe || webcam_initial == Initial::Done)
                        {
                            request_webcam_layer(layer);
                        }
                    }
                    Event::ChannelClose(id) if pressure_channel == Some(id) => {
                        // The channel is gone: no further signals can
                        // arrive on this connection. The gate state in
                        // the selector is kept (a vanished channel
                        // proves neither pressure nor recovery); if the
                        // peer itself goes away, both die with it.
                        pressure_channel = None;
                    }
                    _ => {}
                },
            }
        };
        if !connected && started.elapsed() > Duration::from_secs(30) {
            bail!("não conectou em 30 s");
        }
        if disconnected_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
            bail!("conexão perdida");
        }
        // Initial request, coalesced across the cohort (see the
        // coalescer). Readiness is connected + negotiable video payload
        // (existence only) -- never a chosen PT, which only the first
        // SPS-bearing AU (this cohort's IDR) can determine. Re-asked
        // every loop iteration; the `recv_timeout` below is capped by
        // the cohort deadline so the cap expires on time.
        // A peer connected without a negotiable video payload (fixed at
        // SDP) can never become ready: exclude it once instead of
        // letting it tax every later cohort the full cap. A late video
        // `MediaAdded` still asks below as a fresh (unregistered) id, so
        // exclusion can only cost this peer its blocking vote for one
        // cohort, never its first image.
        if connected && !video_negotiable && initial == Initial::Idle {
            initial = Initial::NoVideo;
            if let Some(h) = hub.upgrade() {
                h.initial_gone_track(Track::Screen, peer_id);
            }
        }
        if connected
            && !webcam_negotiable
            && webcam_initial == Initial::Idle
            && track_mids.iter().any(|(t, _)| *t == Track::Webcam)
        {
            webcam_initial = Initial::NoVideo;
            if let Some(h) = hub.upgrade() {
                h.initial_gone_track(Track::Webcam, peer_id);
            }
        }
        if initial != Initial::Done && initial_video_ready(connected, video_negotiable) {
            // Ask in the cohort of the layer this peer is EFFECTIVELY
            // receiving now (final admission layer, or a forced
            // retarget since): `Fire`/`Done` then only ever mean an
            // IDR of THAT layer was requested (by this peer or a
            // same-layer mate), which is exactly what may anchor the
            // recovery suppression below. The read and the cohort
            // registration happen under the SAME `layer_sel` guard
            // (`weak_initial_request_effective`): a hub retarget
            // landing between a bare read here and a separate
            // register call could otherwise strand this peer --
            // migrated to the new layer's cohort by the hub, then
            // registering (and firing) on the stale layer, which
            // detaches the new registration and leaves `Done` with
            // no request for the layer actually being received.
            // If the retarget instead lands after this registration,
            // its outcome decides (see `apply_rates_to_registered`):
            // a migrated in-progress cohort is re-asked on the new
            // layer next pass, a consumed one gets the hub's direct
            // request for the new layer.
            // Both locks drop when the helper returns, before any
            // `request_layer` callback below.
            let (layer, ask) = weak_initial_request_effective(&hub, peer_id, &layer_sel);
            initial_layer = layer;
            let now_ms = started.elapsed().as_millis() as u64;
            match ask {
                Initial::Fire => {
                    initial = Initial::Done;
                    recovery.anchor(now_ms);
                    // Fire the layer the cohort fired for -- not a
                    // re-read selector that may have retargeted since.
                    request_layer(layer);
                }
                Initial::Pending => initial = Initial::Pending,
                Initial::Done => {
                    initial = Initial::Done;
                    recovery.anchor(now_ms);
                }
                // The coalescer never returns these; keep the local state.
                Initial::Idle | Initial::NoVideo => {}
            }
        }
        // Webcam initial request: twin of the screen block above
        // against the webcam coalescer/selector (same atomicity:
        // read + register under the one `webcam_sel` guard).
        if webcam_initial != Initial::Done && initial_video_ready(connected, webcam_negotiable) {
            let (layer, ask) = weak_initial_request_effective_webcam(&hub, peer_id, &webcam_sel);
            webcam_initial_layer = layer;
            let now_ms = started.elapsed().as_millis() as u64;
            match ask {
                Initial::Fire => {
                    webcam_initial = Initial::Done;
                    webcam_recovery.anchor(now_ms);
                    request_webcam_layer(layer);
                }
                Initial::Pending => webcam_initial = Initial::Pending,
                Initial::Done => {
                    webcam_initial = Initial::Done;
                    webcam_recovery.anchor(now_ms);
                }
                Initial::Idle | Initial::NoVideo => {}
            }
        }
        // Congestion recovery: same delivery split and anchored
        // suppression as PLI above. In-flight P-frames processed
        // before the queued cohort IDR set `needs_kf` right after the
        // `Done` transition; the anchor (not this flag) decides, so
        // they cannot prompt a second IDR. Frames keep arriving, so a
        // genuinely lost IDR re-raises `needs_kf` and fires once the
        // window passes.
        if connected && needs_kf.swap(false, Relaxed) {
            // The mark is consumed either way: while incompatible it
            // (queue-full marks included) is discarded, not fired.
            let now_ms = started.elapsed().as_millis() as u64;
            let eligible =
                video_sps.can_request_recovery() && (sent_keyframe || initial == Initial::Done);
            // Same `layer_sel` drop before the callback as PLI above.
            recovery.try_fire(now_ms, eligible, &mut || {
                let layer = layer_sel.lock().unwrap().effective();
                request_layer(layer)
            });
        }
        // Webcam twin of the recovery block above (its own queue
        // mark, SPS state and throttle anchor).
        if connected && needs_kf_webcam.swap(false, Relaxed) {
            let now_ms = started.elapsed().as_millis() as u64;
            let eligible = webcam_sps.can_request_recovery()
                && (webcam_sent_keyframe || webcam_initial == Initial::Done);
            webcam_recovery.try_fire(now_ms, eligible, &mut || {
                let layer = webcam_sel.lock().unwrap().effective();
                request_webcam_layer(layer)
            });
        }
        // Layer-policy upkeep on the peer-loop cadence: expire stale
        // BWE samples (resetting both sustain windows) and keep str0m's
        // BWE range current (see `LayerSelector::bwe_range`): minimum
        // zero (no sustained padding floor) and a STABLE desired --
        // 125% of high with both layers encoded, the sole layer's rate
        // otherwise -- independent of current/pending, so a switch
        // never creates an allocation-probe edge and promotion
        // headroom is measured only by this peer's own probing (native
        // initial/exponential, periodic-ALR and stagnant clusters,
        // gated by estimator cause), never assumed. The tick's demotion
        // (if any) is applied this pass after the selector lock drops;
        // a due promotion is begun only by the hub's budget gate below,
        // then the range is read from the selector. `set_bitrate` is
        // called only on change (in str0m it re-baselines desired, and
        // the range changes only when the encoded layers/rates do).
        {
            let now_ms = started.elapsed().as_millis() as u64;
            let (target, promotion_due) = {
                let mut sel = layer_sel.lock().unwrap();
                let target = sel.tick(now_ms);
                let due = sel.promotion_authorization_due(now_ms);
                (target, due)
            };
            if let Some(Layer::Low) = target {
                request_layer(Layer::Low);
            }
            // Local retry filter (same lock as the tick): while the
            // deadline is ahead, no hub locks are taken at all. Due
            // promotions still revalidate under the hub locks.
            let clock = || started.elapsed().as_millis() as u64;
            if promotion_due
                && let Some(h) = hub.upgrade()
                && h.try_promote(peer_id, &layer_sel, &clock) == Some(Layer::High)
            {
                request_layer(Layer::High);
            }
            // Webcam tick twin: same local expiry, then the hub's
            // combined-budget gate authorizes a webcam promotion.
            {
                let now_ms = started.elapsed().as_millis() as u64;
                let (target, promotion_due) = {
                    let mut sel = webcam_sel.lock().unwrap();
                    let target = sel.tick(now_ms);
                    let due = sel.promotion_authorization_due(now_ms);
                    (target, due)
                };
                if let Some(Layer::Low) = target {
                    request_webcam_layer(Layer::Low);
                }
                let clock = || started.elapsed().as_millis() as u64;
                if promotion_due
                    && let Some(h) = hub.upgrade()
                    && h.try_promote_track(Track::Webcam, peer_id, &webcam_sel, &clock)
                        == Some(Layer::High)
                {
                    request_webcam_layer(Layer::High);
                }
            }
            // Combined BWE range (etapa 3, 2.1): one str0m probe
            // stream per connection (TWCC is per-connection), so
            // the desired is the SUM of both tracks' stable goals;
            // an unnegotiated track contributes nothing.
            let s_range = layer_sel.lock().unwrap().bwe_range();
            let w_range = webcam_sel.lock().unwrap().bwe_range();
            let range = match (s_range, w_range) {
                (Some((smin, sd)), Some((wmin, wd))) => Some((smin + wmin, sd + wd)),
                (a, b) => a.or(b),
            };
            if let Some(range) = range
                && applied_bwe_range != Some(range)
            {
                applied_bwe_range = Some(range);
                rtc.bwe().set_bitrate(
                    Bitrate::kbps(u64::from(range.0)),
                    Bitrate::kbps(u64::from(range.1)),
                );
            }
        }
        let now = Instant::now();
        if now >= timeout {
            rtc.handle_input(Input::Timeout(now))?;
            continue;
        }
        let wait = timeout
            .saturating_duration_since(now)
            .min(Duration::from_millis(250));
        // Cap the wait by the cohort deadline too: with no traffic the
        // next wake would otherwise overshoot the deferral cap by up to
        // one extra 250 ms interval instead of expiring on time.
        let mut wait = wait;
        if initial == Initial::Pending
            && let Some(d) = hub
                .upgrade()
                .and_then(|h| h.initial_deadline_wait(initial_layer))
        {
            wait = wait.min(d);
        }
        if webcam_initial == Initial::Pending
            && let Some(d) = hub
                .upgrade()
                .and_then(|h| h.initial_deadline_wait_webcam(webcam_initial_layer))
        {
            wait = wait.min(d);
        }
        let first = match rx.recv_timeout(wait) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let now = Instant::now();
        if first.is_none() {
            rtc.handle_input(Input::Timeout(now))?;
        } else {
            let mut next = first;
            let mut batch = 0usize;
            while let Some(msg) = next {
                match msg {
                    Msg::Packet { data, source, dest } => {
                        if let Ok(contents) = (&*data).try_into() {
                            let input = Input::Receive(
                                now,
                                Receive {
                                    proto: Protocol::Udp,
                                    source,
                                    destination: dest,
                                    contents,
                                },
                            );
                            if !closed.load(Relaxed) && rtc.accepts(&input) {
                                info.lock().unwrap().last_rx = Some(now);
                                rtc.handle_input(input)?;
                            }
                        }
                    }
                    Msg::Video(data, t, keyframe, decodable, au_layer) => {
                        queued_video.fetch_sub(1, Relaxed);
                        // Capture the FULL SPS before choosing (or
                        // re-choosing) the PT: only the emitted bytes
                        // prove profile/constraints/level (`640c2a` vs
                        // `64002a` vs a real Main, ...) -- never the
                        // platform, a static config, or the accepted MF
                        // type. Parse until locked, then only on keyframes
                        // (SPS lives on IDR AUs; a STREAM_CHANGE surfaces
                        // on the next IDR). Re-picking only switches among
                        // already-negotiated PTs: no renegotiation, no SPS
                        // rewriting; an incompatible SPS drops the AU.
                        // `observe_au` keeps AwaitingSps distinct from
                        // an observed incompatible SPS and reports only
                        // changes, so identical incompatible SPSs do not
                        // re-log (or re-arm recovery) here.
                        if !closed.load(Relaxed)
                            && connected
                            && let Some(mid) = video_mid
                            && video_sps.observe_au(&mut rtc, mid, &data, keyframe)
                        {
                            match video_sps.locked() {
                                Some((pt, sps_plid)) => {
                                    let plid = pt_profile_level_id(&mut rtc, mid, pt);
                                    eprintln!(
                                        "[rtc] PT H.264 pelo SPS profile-level-id={sps_plid:06x} pt-profile-level-id={} pt={pt:?} (sem renegociar nem reescrever SPS)",
                                        plid.map(|v| format!("{v:06x}"))
                                            .unwrap_or_else(|| "desconhecido".to_string())
                                    );
                                }
                                None => {
                                    if let SpsPtState::Incompatible { sps_plid: pl } = video_sps {
                                        eprintln!(
                                            "[rtc] SPS profile-level-id={pl:06x} sem payload H.264 mode 1 compatível nem legado 64001f negociado; AU descartada sem reescrever SPS"
                                        );
                                    }
                                    // Silence this peer: drop any
                                    // recovery mark already queued
                                    // (e.g. from a full queue);
                                    // later marks are consumed
                                    // without firing above.
                                    needs_kf.store(false, Relaxed);
                                }
                            }
                        }
                        if let (true, true, Some(mid), Some((pt, _))) = (
                            !closed.load(Relaxed),
                            connected,
                            video_mid,
                            video_sps.locked(),
                        ) {
                            // Guard against SendQueue bufferbloat: str0m's SendQueue is unbounded,
                            // so if unsent packets exceed 100 ms or 180 KB, shed every video AU
                            // (keyframes included, see `shed_video_frame`) and pass the next
                            // decodable AU only once the queue has drained. Audio below is
                            // never shed here.
                            let congested = rtc
                                .direct_api()
                                .stream_tx_by_mid(mid, None)
                                .and_then(|s| s.queue_info())
                                .is_some_and(|q| {
                                    q.byte_size() > MAX_SEND_QUEUE_BYTES
                                        || q.first_unsent().is_some_and(|t0| {
                                            now.saturating_duration_since(t0) > MAX_SEND_QUEUE_AGE
                                        })
                                });
                            // The Hub-apurado `decodable` (IDR+SPS+PPS)
                            // decides reopening after a shed -- a
                            // headerless keyframe does not (see
                            // `shed_video_frame`).
                            let (send_now, req_kf) =
                                shed_video_frame(congested, decodable, &mut awaiting_kf);
                            if req_kf {
                                needs_kf.store(true, Relaxed);
                            }
                            if send_now && let Some(w) = rtc.writer(mid) {
                                sent_bytes += data.len() as u64;
                                // Shared raw timestamp actually sent
                                // for this AU (guard-bumped on a repeat
                                // across a layer switch); the ack names
                                // this value, which is also the header
                                // the viewer receives for the AU.
                                let (media_ticks, rtp_ticks) =
                                    screen_rtp_guard.stamp(rtp_ticks90(t));
                                let rtp = MediaTime::from_90khz(media_ticks);
                                w.playout_delay(MediaTime::ZERO, MediaTime::ZERO).write(
                                    pt,
                                    qpc.instant(t),
                                    rtp,
                                    data,
                                )?;
                                // Budget-evidence source: this AU
                                // was just written -- remember its
                                // REAL layer (carried on the `Msg`)
                                // and the RTP identity transmitted
                                // for it, for the next solicited
                                // answer (explicit, TWCC and
                                // pressure-driven writes alike).
                                screen_last_written = Some((au_layer, rtp_ticks));
                                if keyframe {
                                    sent_keyframe = true;
                                    // Cohort fulfillment delivered to
                                    // this peer: anchor suppression so a
                                    // stale PLI generated before this IDR
                                    // arrived cannot ask for a second one.
                                    recovery.anchor(started.elapsed().as_millis() as u64);
                                }
                                // Focus delivery (2.2), decided HERE on
                                // the sending path: this AU was just
                                // written to the screen MID. Settled
                                // continuity qualifies on the first AU
                                // of the requested layer after the ask;
                                // a switch only on its decodable AU.
                                // Correlation keys on THIS AU's real
                                // layer (carried from enqueue) and its
                                // delivered RTP identity -- never on
                                // the shared selector, which settles
                                // at enqueue and may already read
                                // settled-on-target while a queued Low
                                // AU ahead of the High IDR is written
                                // first. The ack names THIS AU's
                                // identity, and the wait classification
                                // is final now -- stale generations
                                // never match.
                                let focus_ack = focus_screen_pending.as_mut().and_then(|p| {
                                    let (generation, layer) = (p.generation, p.layer);
                                    p.on_written(au_layer, decodable, rtp_ticks, Instant::now())
                                        .map(|(wait, ticks)| (generation, layer, wait, ticks))
                                });
                                if let Some((generation, layer, wait, rtp_ticks)) = focus_ack {
                                    focus_out.push(format_focus_class(&FocusClassMsg {
                                        session: focus_receiver.session.clone().unwrap_or_default(),
                                        generation,
                                        track: Track::Screen,
                                        layer,
                                        wait,
                                    }));
                                    focus_out.push(format_focus_delivered(&FocusDeliveredMsg {
                                        session: focus_receiver.session.clone().unwrap_or_default(),
                                        generation,
                                        track: Track::Screen,
                                        layer,
                                        rtp_ticks,
                                    }));
                                    focus_screen_pending = None;
                                }
                            }
                        } else if !closed.load(Relaxed)
                            && connected
                            && video_mid.is_some()
                            && video_sps.is_awaiting()
                        {
                            // No SPS-bearing AU yet (the first SDP preceded
                            // the first frames): pre-IDR frames are
                            // undecodable for this peer anyway; ask for IDR.
                            // With an incompatible SPS observed instead,
                            // this branch stays silent: asking again would
                            // only re-emit an equally incompatible IDR.
                            needs_kf.store(true, Relaxed);
                        }
                    }
                    Msg::WebcamVideo(data, t, keyframe, decodable, au_layer) => {
                        queued_webcam.fetch_sub(1, Relaxed);
                        // Webcam twin of `Msg::Video`: same SPS-first
                        // PT lock, queue-shed and cohort anchoring,
                        // against the webcam MID/state only.
                        if !closed.load(Relaxed)
                            && connected
                            && let Some(mid) = webcam_mid
                            && webcam_sps.observe_au(&mut rtc, mid, &data, keyframe)
                        {
                            match webcam_sps.locked() {
                                Some((pt, sps_plid)) => {
                                    let plid = pt_profile_level_id(&mut rtc, mid, pt);
                                    eprintln!(
                                        "[rtc] webcam PT H.264 pelo SPS profile-level-id={sps_plid:06x} pt-profile-level-id={} pt={pt:?} (sem renegociar nem reescrever SPS)",
                                        plid.map(|v| format!("{v:06x}"))
                                            .unwrap_or_else(|| "desconhecido".to_string())
                                    );
                                }
                                None => {
                                    if let SpsPtState::Incompatible { sps_plid: pl } = webcam_sps {
                                        eprintln!(
                                            "[rtc] webcam SPS profile-level-id={pl:06x} sem payload H.264 mode 1 compatível nem legado 64001f negociado; AU descartada sem reescrever SPS"
                                        );
                                    }
                                    needs_kf_webcam.store(false, Relaxed);
                                }
                            }
                        }
                        if let (true, true, Some(mid), Some((pt, _))) = (
                            !closed.load(Relaxed),
                            connected,
                            webcam_mid,
                            webcam_sps.locked(),
                        ) {
                            let congested = rtc
                                .direct_api()
                                .stream_tx_by_mid(mid, None)
                                .and_then(|s| s.queue_info())
                                .is_some_and(|q| {
                                    q.byte_size() > MAX_SEND_QUEUE_BYTES
                                        || q.first_unsent().is_some_and(|t0| {
                                            now.saturating_duration_since(t0) > MAX_SEND_QUEUE_AGE
                                        })
                                });
                            let (send_now, req_kf) =
                                shed_video_frame(congested, decodable, &mut webcam_awaiting_kf);
                            if req_kf {
                                needs_kf_webcam.store(true, Relaxed);
                            }
                            if send_now && let Some(w) = rtc.writer(mid) {
                                sent_bytes += data.len() as u64;
                                // Webcam twin of the screen stamp
                                // above: shared raw timestamp guard.
                                let (media_ticks, rtp_ticks) =
                                    webcam_rtp_guard.stamp(rtp_ticks90(t));
                                let rtp = MediaTime::from_90khz(media_ticks);
                                w.playout_delay(MediaTime::ZERO, MediaTime::ZERO).write(
                                    pt,
                                    qpc.instant(t),
                                    rtp,
                                    data,
                                )?;
                                // Webcam twin of the budget-evidence
                                // source above.
                                webcam_last_written = Some((au_layer, rtp_ticks));
                                if keyframe {
                                    webcam_sent_keyframe = true;
                                    webcam_recovery.anchor(started.elapsed().as_millis() as u64);
                                }
                                // Focus delivery (2.2) twin: decided on
                                // the sending path at write time on
                                // the webcam MID, keyed on this AU's
                                // real layer + delivered identity
                                // (never the shared selector, which
                                // settles at enqueue); ack names this
                                // AU's normalized identity.
                                let focus_ack = focus_webcam_pending.as_mut().and_then(|p| {
                                    let (generation, layer) = (p.generation, p.layer);
                                    p.on_written(au_layer, decodable, rtp_ticks, Instant::now())
                                        .map(|(wait, ticks)| (generation, layer, wait, ticks))
                                });
                                if let Some((generation, layer, wait, rtp_ticks)) = focus_ack {
                                    focus_out.push(format_focus_class(&FocusClassMsg {
                                        session: focus_receiver.session.clone().unwrap_or_default(),
                                        generation,
                                        track: Track::Webcam,
                                        layer,
                                        wait,
                                    }));
                                    focus_out.push(format_focus_delivered(&FocusDeliveredMsg {
                                        session: focus_receiver.session.clone().unwrap_or_default(),
                                        generation,
                                        track: Track::Webcam,
                                        layer,
                                        rtp_ticks,
                                    }));
                                    focus_webcam_pending = None;
                                }
                            }
                        } else if !closed.load(Relaxed)
                            && connected
                            && webcam_mid.is_some()
                            && webcam_sps.is_awaiting()
                        {
                            needs_kf_webcam.store(true, Relaxed);
                        }
                    }
                    Msg::Audio(data, rtp_time) => {
                        if let (true, true, Some((mid, pt))) =
                            (!closed.load(Relaxed), connected, audio)
                            && let Some(w) = rtc.writer(mid)
                        {
                            sent_bytes += data.len() as u64;
                            w.write(
                                pt,
                                now,
                                MediaTime::new(rtp_time, str0m::media::Frequency::FORTY_EIGHT_KHZ),
                                data,
                            )?;
                        }
                    }
                    Msg::Close => {
                        say_goodbye(&mut rtc, &sock_map);
                        return Ok(());
                    }
                }
                batch += 1;
                if batch >= 32 {
                    break;
                }
                next = rx.try_recv().ok();
            }
            let after = Instant::now();
            if after >= timeout {
                rtc.handle_input(Input::Timeout(after))?;
            }
        }
        // Focus acks (2.2): flush whatever the event drain and the
        // media batch queued onto this peer's control channel. The
        // generated packets leave with the next output drain; a
        // closed/absent channel simply drops the acks (the viewer's
        // tracker then never completes that generation, by design).
        if !focus_out.is_empty() {
            if let Some(cid) = pressure_channel
                && let Some(mut ch) = rtc.channel(cid)
            {
                for msg in focus_out.drain(..) {
                    let _ = ch.write(false, msg.as_bytes());
                }
            } else {
                focus_out.clear();
            }
        }
        // Budget-evidence answers: generated HERE, after the media
        // batch, from the last-written slots -- so an answer always
        // names an AU this loop actually wrote (including writes
        // from this batch), at its real `Msg` layer. Unanswered
        // queries (nothing written yet) stay pending, bounded at
        // one per track; a closed/absent channel drops answers
        // exactly like focus acks (the next query renews proof).
        if let Some(answer) = budget_evidence_answer(&mut screen_budget_query, screen_last_written)
        {
            budget_out.push(answer);
        }
        if let Some(answer) = budget_evidence_answer(&mut webcam_budget_query, webcam_last_written)
        {
            budget_out.push(answer);
        }
        if !budget_out.is_empty() {
            if let Some(cid) = pressure_channel
                && let Some(mut ch) = rtc.channel(cid)
            {
                for msg in budget_out.drain(..) {
                    let _ = ch.write(false, msg.as_bytes());
                }
            } else {
                budget_out.clear();
            }
        }
        if sent_mark.0.elapsed() >= Duration::from_secs(1) {
            let dt = sent_mark.0.elapsed().as_secs_f64();
            info.lock().unwrap().sent_kbps =
                ((sent_bytes - sent_mark.1) as f64 * 8.0 / 1000.0 / dt) as u32;
            sent_mark = (Instant::now(), sent_bytes);
        }
    }
}

pub fn route_label(local: SocketAddr, remote: SocketAddr) -> String {
    let (remote_private, _) = is_private_or_cgnat(remote.ip());
    match (local.is_ipv6(), remote_private) {
        (true, _) => "IPv6 direto".into(),
        (false, true) => "rede local".into(),
        (false, false) => "IPv4 (hole punch)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use str0m::media::Direction;

    struct FakeMapBackend {
        releases: Arc<AtomicUsize>,
    }

    impl crate::netcheck::MappingBackend for FakeMapBackend {
        fn renew(&self) -> bool {
            true
        }
        fn release(&self) {
            self.releases.fetch_add(1, Relaxed);
        }
    }

    #[derive(Debug)]
    struct SdpCandidate {
        priority: u32,
        addr: SocketAddr,
        typ: String,
    }

    fn offer_sdp(rtc: &mut Rtc) -> String {
        let mut api = rtc.sdp_api();
        api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, _pending) = api.apply().expect("offer");
        let value = serde_json::to_value(&offer).unwrap();
        value["sdp"].as_str().expect("SDP text").to_string()
    }

    fn sdp_candidates(sdp: &str) -> Vec<SdpCandidate> {
        sdp.lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("a=candidate:")?;
                let tokens: Vec<&str> = rest.split_whitespace().collect();
                if tokens.len() < 8 {
                    return None;
                }
                let priority = tokens[3].parse().ok()?;
                let ip: IpAddr = tokens[4].parse().ok()?;
                let port: u16 = tokens[5].parse().ok()?;
                let typ = tokens[7].to_string();
                Some(SdpCandidate {
                    priority,
                    addr: SocketAddr::new(ip, port),
                    typ,
                })
            })
            .collect()
    }

    fn candidate_named(cands: &[SdpCandidate], addr: SocketAddr) -> &SdpCandidate {
        cands
            .iter()
            .find(|c| c.addr == addr)
            .unwrap_or_else(|| panic!("missing candidate {addr}: {cands:?}"))
    }

    #[test]
    fn native_candidate_plan_confirms_sdp_priorities_and_bases() {
        let v6: SocketAddr = "[2804:14d:5c40::1]:5000".parse().unwrap();
        let v4: SocketAddr = "192.168.1.2:5000".parse().unwrap();
        let mapped: SocketAddr = "8.8.8.8:45000".parse().unwrap();
        let stun: SocketAddr = "1.1.1.1:54321".parse().unwrap();
        let planned = plan_candidates(
            &[v4, v6, v4],
            &[Some((mapped, v4)), Some((mapped, v4))],
            &[Some((stun, v4)), Some((mapped, v4)), Some((stun, v4))],
        );
        assert_eq!(planned.len(), 4, "only same addr+base duplicates removed");
        assert_eq!(planned[0].addr, v6);
        assert_eq!(planned[1].addr, v4);
        assert_eq!(planned[2].addr, mapped);
        assert_eq!(planned[3].addr, stun);

        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        let mut stored: Vec<String> = Vec::new();
        for c in &planned {
            let candidate = if c.reflexive {
                Candidate::server_reflexive(c.addr, c.base, "udp")
            } else {
                Candidate::host(c.addr, "udp")
            }
            .expect("candidate");
            let inserted = rtc.add_local_candidate(candidate).expect("registered");
            stored.push(format!(
                "{:?} {:?} {:?}",
                inserted.addr(),
                inserted,
                inserted.prio()
            ));
        }
        let sdp = offer_sdp(&mut rtc);
        let cands = sdp_candidates(&sdp);
        let c6 = candidate_named(&cands, v6);
        let c4 = candidate_named(&cands, v4);
        let cm = candidate_named(&cands, mapped);
        let cs = candidate_named(&cands, stun);
        assert_eq!(c6.typ, "host");
        assert_eq!(c4.typ, "host");
        assert_eq!(cm.typ, "srflx");
        assert_eq!(cs.typ, "srflx");
        assert!(
            c6.priority > c4.priority,
            "IPv6 direct preferred: {c6:?} vs {c4:?}"
        );
        assert!(
            c6.priority > cm.priority && c4.priority > cm.priority,
            "hosts above mapped: {c6:?} {c4:?} {cm:?}"
        );
        assert!(cm.priority > cs.priority, "mapped > STUN: {cm:?} vs {cs:?}");
        assert_eq!(stored.len(), 4, "stored={stored:?}");
        assert!(
            stored[2].contains(&format!("base={v4}")),
            "mapped registered with base: {stored:?}"
        );
        assert!(
            stored[3].contains(&format!("base={v4}")),
            "STUN registered with base: {stored:?}"
        );
    }

    #[test]
    fn native_gather_keeps_mapped_and_stun_and_releases_mapping() {
        let sockets = [UdpSocket::bind(("127.0.0.1", 0)).unwrap()];
        let external: SocketAddr = "8.8.8.8:45000".parse().unwrap();
        let reflexive: SocketAddr = "1.1.1.1:54321".parse().unwrap();
        let map_calls = AtomicUsize::new(0);
        let stun_calls = AtomicUsize::new(0);
        let releases = Arc::new(AtomicUsize::new(0));
        let map = |_s: &UdpSocket, _timeout: Duration| {
            map_calls.fetch_add(1, Relaxed);
            let guard = crate::netcheck::PortMappingGuard::from_backend(
                external,
                "test-router",
                Arc::new(FakeMapBackend {
                    releases: releases.clone(),
                }),
                crate::netcheck::MAPPING_LEASE,
            )
            .unwrap();
            Some(guard)
        };
        let stun = |_s: &UdpSocket, _timeout: Duration| {
            stun_calls.fetch_add(1, Relaxed);
            Some(reflexive)
        };
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        let mappings =
            add_local_candidates_managed(&mut rtc, &sockets, OfferRoute::Mqtt, &map, &stun)
                .unwrap();
        assert_eq!(map_calls.load(Relaxed), 1);
        assert_eq!(
            stun_calls.load(Relaxed),
            1,
            "STUN is not skipped for a mapping"
        );
        let sdp = offer_sdp(&mut rtc);
        let cands = sdp_candidates(&sdp);
        let cm = candidate_named(&cands, external);
        let cs = candidate_named(&cands, reflexive);
        assert_eq!(cm.typ, "srflx");
        assert_eq!(cs.typ, "srflx");
        assert!(
            cm.priority > cs.priority,
            "mapped higher than STUN: {cm:?} vs {cs:?}"
        );
        assert_eq!(mappings.len(), 1);
        drop(mappings);
        assert_eq!(releases.load(Relaxed), 1, "mapping released on close");
    }

    #[test]
    fn native_gather_falls_back_to_stun_when_router_has_no_answer() {
        let sockets = [UdpSocket::bind(("127.0.0.1", 0)).unwrap()];
        let map_calls = AtomicUsize::new(0);
        let stun_calls = AtomicUsize::new(0);
        let map = |_s: &UdpSocket, _timeout: Duration| {
            map_calls.fetch_add(1, Relaxed);
            None
        };
        let stun = |_s: &UdpSocket, _timeout: Duration| {
            stun_calls.fetch_add(1, Relaxed);
            Some("1.1.1.1:54321".parse().unwrap())
        };
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        let mappings =
            add_local_candidates_managed(&mut rtc, &sockets, OfferRoute::Mqtt, &map, &stun)
                .unwrap();
        assert_eq!(map_calls.load(Relaxed), 1);
        assert_eq!(stun_calls.load(Relaxed), 1);
        assert!(mappings.is_empty());
        let sdp = offer_sdp(&mut rtc);
        let cands = sdp_candidates(&sdp);
        let cs = candidate_named(&cands, "1.1.1.1:54321".parse().unwrap());
        assert_eq!(cs.typ, "srflx");
    }

    #[test]
    fn native_gather_discards_non_public_and_documentation_addresses() {
        let sockets = [
            UdpSocket::bind(("127.0.0.1", 0)).unwrap(),
            UdpSocket::bind(("127.0.0.1", 0)).unwrap(),
        ];
        // from_backend releases a non-public mapping and returns None; the
        // injected closures emulate a router/STUN returning reserved addresses.
        let releases = Arc::new(AtomicUsize::new(0));
        let map = |_s: &UdpSocket, _timeout: Duration| {
            crate::netcheck::PortMappingGuard::from_backend(
                "198.51.100.7:45000".parse().unwrap(),
                "test-router",
                Arc::new(FakeMapBackend {
                    releases: releases.clone(),
                }),
                crate::netcheck::MAPPING_LEASE,
            )
        };
        let stun = |_s: &UdpSocket, _timeout: Duration| Some("203.0.113.9:54321".parse().unwrap());
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        add_local_candidates_managed(&mut rtc, &sockets, OfferRoute::Mqtt, &map, &stun).unwrap();
        let sdp = offer_sdp(&mut rtc);
        assert!(!sdp.contains("typ srflx"), "no reserved candidate: {sdp}");
        assert_eq!(releases.load(Relaxed), 2, "invalid mappings released");
    }

    #[test]
    fn native_gather_dedupes_only_same_transport_address_and_base() {
        let external: SocketAddr = "8.8.8.8:45000".parse().unwrap();
        // Same external address and same base from mapping and STUN is redundant.
        let sockets = [UdpSocket::bind(("127.0.0.1", 0)).unwrap()];
        let releases = Arc::new(AtomicUsize::new(0));
        let map = |_s: &UdpSocket, _timeout: Duration| {
            let guard = crate::netcheck::PortMappingGuard::from_backend(
                external,
                "test-router",
                Arc::new(FakeMapBackend {
                    releases: releases.clone(),
                }),
                crate::netcheck::MAPPING_LEASE,
            )
            .unwrap();
            Some(guard)
        };
        let stun = |_s: &UdpSocket, _timeout: Duration| Some(external);
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        let mappings =
            add_local_candidates_managed(&mut rtc, &sockets, OfferRoute::Mqtt, &map, &stun)
                .unwrap();
        let sdp = offer_sdp(&mut rtc);
        let srflx: Vec<_> = sdp_candidates(&sdp)
            .into_iter()
            .filter(|c| c.typ == "srflx")
            .collect();
        assert_eq!(srflx.len(), 1, "same addr+base deduped: {sdp}");
        assert_eq!(mappings.len(), 1);
        drop(mappings);
        assert_eq!(releases.load(Relaxed), 1);

        // Same external address on two different bases is not redundant.
        let sockets = [
            UdpSocket::bind(("127.0.0.1", 0)).unwrap(),
            UdpSocket::bind(("127.0.0.1", 0)).unwrap(),
        ];
        let releases = Arc::new(AtomicUsize::new(0));
        let map = |_s: &UdpSocket, _timeout: Duration| {
            let guard = crate::netcheck::PortMappingGuard::from_backend(
                external,
                "test-router",
                Arc::new(FakeMapBackend {
                    releases: releases.clone(),
                }),
                crate::netcheck::MAPPING_LEASE,
            )
            .unwrap();
            Some(guard)
        };
        let stun = |_s: &UdpSocket, _timeout: Duration| None;
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        let mappings =
            add_local_candidates_managed(&mut rtc, &sockets, OfferRoute::Mqtt, &map, &stun)
                .unwrap();
        let sdp = offer_sdp(&mut rtc);
        let srflx: Vec<_> = sdp_candidates(&sdp)
            .into_iter()
            .filter(|c| c.typ == "srflx")
            .collect();
        assert_eq!(srflx.len(), 2, "different bases kept: {sdp}");
        assert_eq!(mappings.len(), 2);
        drop(mappings);
        assert_eq!(releases.load(Relaxed), 2, "all leases released");
    }

    #[test]
    fn native_gather_lan_http_skips_public_discovery_wait() {
        let sockets = [UdpSocket::bind(("127.0.0.1", 0)).unwrap()];
        let calls = AtomicUsize::new(0);
        let map = |_s: &UdpSocket, _timeout: Duration| {
            calls.fetch_add(1, Relaxed);
            None
        };
        let stun = |_s: &UdpSocket, _timeout: Duration| {
            calls.fetch_add(1, Relaxed);
            Some("1.1.1.1:54321".parse().unwrap())
        };
        let mut rtc = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        add_local_candidates_managed(&mut rtc, &sockets, OfferRoute::LanHttp, &map, &stun).unwrap();
        assert_eq!(calls.load(Relaxed), 0);
        let sdp = offer_sdp(&mut rtc);
        assert!(sdp.contains("typ host"));
        assert!(!sdp.contains("typ srflx"));
    }

    /// Proves the crypto provider selected for this platform (`wincrypto` on Windows,
    /// `rust-crypto` on Linux) is wired up: building an `Rtc` and an SDP offer needs the DTLS
    /// certificate, which panics at runtime when no provider feature matches the OS.
    #[test]
    fn str0m_rtc_constructs_with_crypto_provider() {
        let mut rtc = RtcConfig::new().build(Instant::now());
        let mut api = rtc.sdp_api();
        api.add_channel("probe".into());
        let (offer, _pending) = api.apply().expect("a data-channel offer");
        let json = serde_json::to_string(&offer).unwrap();
        assert!(json.contains("fingerprint"), "{json}");
    }

    #[test]
    fn bitrate_rule() {
        // Teto global: nunca dividido por espectadores -- só o orçamento
        // total de 70% do upload limita o teto nominal.
        assert_eq!(target_kbps(6000, 0), 6000); // upload desconhecido: teto cheio
        assert_eq!(target_kbps(6000, 20_000), 6000); // 14 Mbps de orçamento > teto
        assert_eq!(target_kbps(6000, 8_000), 5_600); // 70% de 8 Mbps, exato
        assert_eq!(target_kbps(6000, 1_000), MIN_KBPS / 2); // piso (orçamento 700 < 750)
        assert_eq!(target_kbps(400, 100), 400); // teto customizado abaixo do piso cheio
        assert_eq!(target_kbps(6000, 10_000_000), 6000); // sem overflow de u32
        assert_eq!(upload_budget_kbps(0), 0);
        assert_eq!(upload_budget_kbps(u32::MAX), u64::from(u32::MAX) * 7 / 10);
    }
    #[test]
    fn transportable_score_uses_full_sps_classification() {
        let score = |sps: u32, pm1: bool, cand: u32| h264_transportable_score(sps, pm1, Some(cand));
        let both = |sps: u32, a: u32, b: u32| (score(sps, true, a), score(sps, true, b));
        // Class must be coherent: plain High and Constrained High
        // never transport each other's SPS (exact class aside, the
        // only cross-class path is legacy 64001f, below).
        let (exact, plain) = both(0x64_0c_2a, 0x64_0c_2a, 0x64_00_2a);
        assert!(
            exact.is_some() && plain.is_none(),
            "640c2a SPS: {exact:?} vs {plain:?}"
        );
        let (exact, constrained) = both(0x64_00_2a, 0x64_00_2a, 0x64_0c_2a);
        assert!(
            exact.is_some() && constrained.is_none(),
            "High plano so com Constrained: {exact:?} vs {constrained:?}"
        );
        // 644c2a (the 0x0c bits plus 0x40) is Constrained High: it
        // prefers 640c2a, plain 64002a is incoherent, and an exact
        // 644c2a entry beats both.
        let (c640c, c6400) = both(0x64_4c_2a, 0x64_0c_2a, 0x64_00_2a);
        assert!(
            c640c.is_some() && c6400.is_none(),
            "644c2a SPS: {c640c:?} vs {c6400:?}"
        );
        let (c644c, _) = both(0x64_4c_2a, 0x64_4c_2a, 0x64_0c_2a);
        assert!(
            c644c > c640c,
            "644c2a exact vs 640c2a: {c644c:?} vs {c640c:?}"
        );
        // Level only breaks ties inside a tier: exact level, then a
        // higher level, then a lower one.
        let (hi, lo) = both(0x64_0c_2a, 0x64_0c_2a, 0x64_0c_28);
        assert!(hi > lo, "level tie-break: {hi:?} vs {lo:?}");
        let (above, below) = both(0x64_0c_28, 0x64_0c_2a, 0x64_0c_1f);
        assert!(
            above > below,
            "higher level beats lower: {above:?} vs {below:?}"
        );
        // A real Main SPS (4d4028) transports only as Main: never a
        // High entry, and the legacy fallback does not apply to it.
        let main_sps = 0x4d_40_28;
        let main = score(main_sps, true, 0x4d_40_1f);
        assert!(main.is_some(), "Main candidate must transport Main SPS");
        assert_eq!(
            score(main_sps, true, 0x64_00_2a),
            None,
            "64002a is not Main"
        );
        assert_eq!(
            score(main_sps, true, 0x64_0c_2a),
            None,
            "640c2a is not Main"
        );
        assert_eq!(
            score(main_sps, true, LEGACY_HIGH_64001F),
            None,
            "Main so com legado: legado nao vale para Main"
        );
        // Legacy preserved only for High/Constrained High SPS: below
        // a class-coherent entry for Constrained, class-coherent
        // itself for plain High.
        assert!(score(0x64_00_2a, true, LEGACY_HIGH_64001F).is_some());
        let legacy_high = score(0x64_0c_2a, true, LEGACY_HIGH_64001F);
        let same_class = score(0x64_0c_2a, true, 0x64_0c_28);
        assert!(
            same_class > legacy_high && legacy_high.is_some(),
            "640c28 vs legado: {same_class:?} vs {legacy_high:?}"
        );
        // Constrained Baseline is its own class, not Main/Baseline.
        let (cb, b) = both(0x42_e0_1f, 0x42_e0_1f, 0x42_00_1f);
        assert!(cb.is_some() && b.is_none(), "42e01f SPS: {cb:?} vs {b:?}");
        assert_eq!(score(0x42_e0_1f, true, 0x4d_40_2a), None);
        // Packetization-mode 0 (no FU-A for our fragmented AUs) is
        // never transportable, even on an exact or legacy match, and
        // neither is an entry without a profile-level-id.
        assert_eq!(score(0x64_0c_2a, false, 0x64_0c_2a), None);
        assert_eq!(score(main_sps, false, 0x4d_40_28), None);
        assert_eq!(score(0x64_0c_2a, false, LEGACY_HIGH_64001F), None);
        assert_eq!(h264_transportable_score(0x64_0c_2a, true, None), None);
    }

    #[test]
    fn sps_profile_level_id_reads_full_triple() {
        let au = |p: u8, c: u8, l: u8| [0, 0, 0, 1, 0x67, p, c, l, 0xaa];
        assert_eq!(sps_profile_level_id(&au(0x64, 0x4c, 0x2a)), Some(0x644c2a));
        assert_eq!(sps_profile_level_id(&au(0x64, 0x0c, 0x2a)), Some(0x640c2a));
        assert_eq!(sps_profile_level_id(&au(0x64, 0x00, 0x2a)), Some(0x64002a));
        assert_eq!(
            sps_profile_level_id(&au(0x4d, 0x40, 0x28)),
            Some(0x4d4028),
            "Main real"
        );
        assert_eq!(sps_profile_level_id(&[0, 0, 0, 1, 0x65, 1, 2]), None);
        assert_eq!(sps_profile_level_id(&[0, 0, 0, 1, 0x67, 0x64, 0x0c]), None);
        assert_eq!(sps_profile_level_id(&[]), None);
    }

    /// Production negotiation path: viewer config (session_inner's codec
    /// setup) offers, host config (accept_offer's) answers. The answer must
    /// advertise High 4.2 with packetization-mode=1, and the offerer must
    /// accept it.
    #[test]
    fn native_negotiation_advertises_high_4_2_pm1() {
        let mut viewer_cfg = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false);
        add_h264_high_4_2(&mut viewer_cfg);
        let mut viewer = viewer_cfg.build(Instant::now());
        let mut vapi = viewer.sdp_api();
        vapi.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = vapi.apply().expect("viewer offer");
        let mut host = host_rtc_config(9_000).build(Instant::now());
        let answer = host.sdp_api().accept_offer(offer).expect("host answer");
        let json = serde_json::to_string(&answer).unwrap();
        // Os dois padrões de constraints de perfil 100 são ofertados e
        // negociados (o byte varia por backend); ambos em mode 1 nível 4.2.
        assert!(json.contains("profile-level-id=64002a"), "{json}");
        assert!(json.contains("profile-level-id=640c2a"), "{json}");
        assert!(json.contains("packetization-mode=1"), "{json}");
        viewer
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("accept");
    }

    /// A peer offering only Constrained High (640c1f, constraints 0x0c -- the
    /// pattern Linux encoders emit) must negotiate our 640c2a entry: str0m
    /// treats plain High (64002a) and Constrained High (640c2a) as distinct
    /// profiles, so offering only one would leave such peers unmatched.
    #[test]
    fn constrained_high_peer_negotiates_640c2a() {
        let mut peer_cfg = RtcConfig::new().clear_codecs();
        peer_cfg
            .codec_config()
            .add_h264(102.into(), Some(103.into()), true, 0x640c1f);
        let mut peer = peer_cfg.build(Instant::now());
        let mut papi = peer.sdp_api();
        papi.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, _pending) = papi.apply().expect("peer offer");
        let mut host_cfg = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(None);
        add_h264_high_4_2(&mut host_cfg);
        let mut host = host_cfg.build(Instant::now());
        let answer = host.sdp_api().accept_offer(offer).expect("host answer");
        let json = serde_json::to_string(&answer).unwrap();
        assert!(json.contains("profile-level-id=640c2a"), "{json}");
    }

    /// Compatibility: a peer on str0m defaults only (best High = 64001f, like
    /// pre-2.1 native builds and generic WebRTC stacks) still negotiates --
    /// the host answers its 64001f entry instead of failing or forcing 4.2.
    #[test]
    fn default_peer_still_negotiates_h264() {
        let mut peer = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        let mut papi = peer.sdp_api();
        papi.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, _pending) = papi.apply().expect("peer offer");
        let mut host_cfg = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(None);
        add_h264_high_4_2(&mut host_cfg);
        let mut host = host_cfg.build(Instant::now());
        let answer = host.sdp_api().accept_offer(offer).expect("host answer");
        let json = serde_json::to_string(&answer).unwrap();
        assert!(json.contains("profile-level-id=64001f"), "{json}");
    }

    /// Taxas da webcam nos testes da 2.1: alta 2_500, baixa 600.
    fn webcam_rates() -> LayerRates {
        LayerRates {
            high_kbps: Some(2_500),
            low_kbps: Some(600),
        }
    }

    #[test]
    fn combined_budget_never_spends_same_capacity_twice() {
        // Etapa 3, 2.1: tela 9_000/2_500 + webcam 2_500/600 sob UM
        // orçamento de 70%. Upload 16_429 -> 11_500: tela alta +
        // webcam baixa = 9_600 cabe; tela alta + webcam alta =
        // 11_500 também cabe exato. Com 9_000 já ocupado por outro
        // peer, o restante (2_500) só comporta tela baixa + webcam
        // baixa (3_100)? Não: 2_500 < 3_100 -> recusa combinada,
        // mesmo cada faixa isolada cabendo no restante.
        let both = Some((both_rates(), both_rates()));
        let cam = Some((webcam_rates(), webcam_rates()));
        assert_eq!(
            choose_tracks(16_429, 0, both, cam),
            Some((Some(Layer::High), Some(Layer::High))),
            "9_000 + 2_500 = 11_500 exato no orçamento"
        );
        assert_eq!(
            choose_tracks(16_429, 9_000, both, cam),
            None,
            "restante 2_500 < piso somado 2_500+600=3_100: recusa, embora cada faixa isolada coubesse"
        );
        // Restante 3_100 exato (usado 8_400): as duas baixas somadas.
        assert_eq!(
            choose_tracks(16_429, 8_400, both, cam),
            Some((Some(Layer::Low), Some(Layer::Low)))
        );
        // Só webcam (sem tela negociada): preço só da webcam.
        assert_eq!(
            choose_tracks(16_429, 0, None, cam),
            Some((None, Some(Layer::High)))
        );
        // Upload desconhecido: baixa por faixa, como no legado.
        assert_eq!(
            choose_tracks(0, 999_999, both, cam),
            Some((Some(Layer::Low), Some(Layer::Low)))
        );
    }

    #[test]
    fn choose_tracks_admits_screen_when_webcam_disabled_between_reads() {
        let screen = Some((both_rates(), both_rates()));
        let disabled = Some((LayerRates::default(), LayerRates::default()));
        assert_eq!(
            choose_tracks(4_000, 0, screen, disabled),
            Some((Some(Layer::Low), None)),
            "orçamento 2_800 comporta a tela baixa (2_500), mas não tela+webcam (3_100)"
        );
        assert_eq!(
            choose_tracks(0, 0, screen, disabled),
            Some((Some(Layer::Low), None)),
            "upload desconhecido não pode recusar a tela por webcam já desligada"
        );
    }

    #[test]
    fn offered_video_assignment_labels_and_legacy_order() {
        // Identificação na negociação: rótulo manda; sem rótulo a
        // ordem legada vale (primeira seção = tela).
        let labelled = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:2\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=msid:- tela-track\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:1\r\na=msid:- webcam-track\r\n";
        let parsed = parse_offered_video(labelled);
        assert_eq!(
            assign_offered_tracks(true, true, &parsed),
            vec![
                (Track::Screen, "0".to_string()),
                (Track::Webcam, "1".to_string())
            ]
        );
        // Sessão só-webcam: a seção rotulada webcam é a dela; a de
        // tela fica sem atribuição (nunca escrita).
        assert_eq!(
            assign_offered_tracks(false, true, &parsed),
            vec![(Track::Webcam, "1".to_string())]
        );
        // Legado sem rótulos contra emissor com as duas faixas: a
        // única seção é a TELA (comportamento anterior intacto).
        let legacy = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\n";
        assert_eq!(
            assign_offered_tracks(true, true, &parse_offered_video(legacy)),
            vec![(Track::Screen, "0".to_string())]
        );
        // Duas seções sem rótulo: tela, depois webcam.
        let two = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:1\r\n";
        assert_eq!(
            assign_offered_tracks(true, true, &parse_offered_video(two)),
            vec![
                (Track::Screen, "0".to_string()),
                (Track::Webcam, "1".to_string())
            ]
        );
        // JSON de sinalização com o SDP dentro do campo `sdp`.
        let json = serde_json::json!({ "type": "offer", "sdp": labelled }).to_string();
        assert_eq!(parse_offered_video(&json), parsed);
    }

    #[test]
    fn media_added_video_track_explicit_screen_webcam_and_legacy() {
        // Regressão do caminho de produção do `MediaAdded`: com o
        // mapa de atribuição não vazio, o MID explicitamente
        // atribuído à tela instala a tela (a guarda do antigo
        // `Some(Screen) | None if map.is_empty()` valia para os dois
        // padrões e nunca casava o `Some(Screen)`), a webcam
        // explicitamente mapeada permanece webcam, e um MID fora do
        // mapa nunca escreve. O fallback legado (tela) só vale com
        // o mapa inteiro vazio.
        let screen = Mid::from("0");
        let webcam = Mid::from("1");
        let unknown = Mid::from("2");
        let assigned = [(Track::Screen, screen), (Track::Webcam, webcam)];
        assert_eq!(
            media_added_video_track(&assigned, screen),
            Some(Track::Screen),
            "MID atribuído à tela com mapa não vazio instala video_mid"
        );
        assert_eq!(
            media_added_video_track(&assigned, webcam),
            Some(Track::Webcam),
            "webcam explicitamente mapeada permanece"
        );
        assert_eq!(
            media_added_video_track(&assigned, unknown),
            None,
            "MID desconhecido com mapa não vazio jamais escreve"
        );
        // Sessão só-webcam: a seção da tela, não atribuída, não vira
        // tela por fallback algum.
        let webcam_only = [(Track::Webcam, webcam)];
        assert_eq!(
            media_added_video_track(&webcam_only, webcam),
            Some(Track::Webcam)
        );
        assert_eq!(media_added_video_track(&webcam_only, screen), None);
        // Legado: mapa inteiro vazio, a seção de vídeo é a tela.
        assert_eq!(
            media_added_video_track(&[], screen),
            Some(Track::Screen),
            "fallback legado preservado só com o mapa vazio"
        );
    }

    #[test]
    fn closed_gate_sends_no_webcam_au_and_audio_gate_holds() {
        // Porta de admissão fechada (perda de concessão): nenhuma AU
        // nova de NENHUMA faixa sai, e o caminho da webcam usa a sua
        // própria fila/contador (nunca a da tela).
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        let sel = LayerSelector::new(both_rates());
        let (rx, _queued, _needs, _info) = fake_peer(&hub, 7, sel, true, None);
        hub.set_media_gate(Arc::new(AtomicBool::new(false)));
        let au: Arc<[u8]> = Arc::from(vec![0u8; 8].into_boxed_slice());
        hub.send_video_track(Track::Webcam, au.clone(), 0, true, Layer::High, 1);
        hub.send_video_layer(au.clone(), 0, true, Layer::High, 1);
        hub.send_audio(&[1, 2, 3], 0);
        assert!(
            rx.try_recv().is_err(),
            "gate fechado: nada enfileirado para o peer"
        );
        let peers = hub.peers.lock().unwrap();
        assert_eq!(peers[0].queued_video.load(Relaxed), 0);
        assert_eq!(peers[0].queued_webcam.load(Relaxed), 0);
    }

    #[test]
    fn combined_webcam_ceiling_under_screen_spend() {
        // Teto do encoder da webcam sob o orçamento somado: tela
        // aplicando 9_000 de um orçamento de 11_500 deixa 2_500;
        // sem upload conhecido o teto da webcam fica intacto.
        assert_eq!(combined_webcam_encoded_kbps(2_500, 16_429, 9_000), 2_500);
        assert_eq!(
            combined_webcam_encoded_kbps(2_500, 16_429, 11_000),
            600,
            "piso da baixa preservado"
        );
        assert_eq!(combined_webcam_encoded_kbps(2_500, 0, 11_000), 2_500);
    }

    #[test]
    fn admission_rule() {
        // Sala cheia primeiro, orçamento depois (taxas 9_000/2_500).
        // Nestes casos o snapshot efetivo é o nominal (antes do tick
        // da taxa aplicada), então as duas listas coincidem.
        assert_eq!(
            admission(5, 5, 0, 0, both_rates(), both_rates()),
            Err("A sala está cheia (5 viewers).".to_string())
        );
        // Upload desconhecido: baixa dentro do limite de peers.
        assert_eq!(
            admission(2, 5, 0, 0, both_rates(), both_rates()),
            Ok(Layer::Low)
        );
        // Conhecido com folga para a alta: alta.
        assert_eq!(
            admission(0, 5, 20_000, 0, both_rates(), both_rates()),
            Ok(Layer::High)
        );
        // Restante só para a baixa (5_600: 9_000 não cabe, 2_500 cabe).
        assert_eq!(
            admission(0, 5, 8_000, 0, both_rates(), both_rates()),
            Ok(Layer::Low)
        );
        // Restante abaixo da menor camada: recusa.
        assert!(admission(0, 5, 3_000, 0, both_rates(), both_rates()).is_err()); // orçamento 2_100
        // Limites exatos de 70%: orçamento = usado + taxa, sem folga.
        assert_eq!(
            choose_layer(16_429, 9_000, both_rates(), both_rates()),
            Some(Layer::Low),
            "orçamento 11_500 = 9_000 + 2_500 exato"
        );
        assert_eq!(
            choose_layer(16_428, 9_000, both_rates(), both_rates()),
            None,
            "1 kbps abaixo"
        );
        assert_eq!(
            choose_layer(12_858, 0, both_rates(), both_rates()),
            Some(Layer::High)
        ); // 12_858*7/10 = 9_000 exato
        // Camada única: disponibilidade real, nunca camada inexistente.
        let low_only = LayerRates {
            high_kbps: None,
            low_kbps: Some(2_500),
        };
        assert_eq!(
            choose_layer(0, 999_999, low_only, low_only),
            Some(Layer::Low),
            "desconhecido: limite de peers, não de orçamento"
        );
        let high_only = LayerRates {
            high_kbps: Some(9_000),
            low_kbps: None,
        };
        assert_eq!(choose_layer(0, 0, high_only, high_only), Some(Layer::High));
        assert_eq!(choose_layer(10_000, 0, high_only, high_only), None); // 7_000 < 9_000: sem baixa para cair
        assert_eq!(choose_layer(3_571, 0, low_only, low_only), None); // orçamento 2_499 < 2_500
        assert_eq!(choose_layer(3_572, 0, low_only, low_only), Some(Layer::Low)); // orçamento 2_500 exato
    }
    #[test]
    fn names() {
        assert_eq!(clean_name("  "), "Amigo");
        assert_eq!(clean_name("a\u{7}b"), "ab");
        assert_eq!(clean_name(&"x".repeat(50)).len(), 24);
    }
    /// Regression (2.3 LAN/STUN): the route that carried the offer decides
    /// whether public discovery is attempted. LAN HTTP is same-network, so its
    /// offer/answer must use host candidates only and never pay the STUN wait;
    /// MQTT may cross networks, so it must still attempt mapping and STUN per
    /// eligible socket through the production gathering entry point. The
    /// lookups are injected and counted, so attempts are observed
    /// deterministically -- no public server, no timing threshold, no real
    /// interface needed (loopback sockets stand in for bound interfaces).
    #[test]
    fn lan_http_skips_stun_attempt_but_mqtt_collects_reflexive() {
        // One loopback socket per family that this host can bind; loopback
        // counts as private, so every socket is STUN-eligible on MQTT.
        let mut sockets = vec![UdpSocket::bind(("127.0.0.1", 0)).unwrap()];
        if let Ok(s6) = UdpSocket::bind(("::1", 0)) {
            sockets.push(s6);
        }
        let n_sockets = sockets.len();
        let n_v4 = sockets
            .iter()
            .filter(|s| s.local_addr().unwrap().is_ipv4())
            .count();
        for (route, expect_map, expect_stun, expect_srflx) in [
            (OfferRoute::LanHttp, 0usize, 0usize, false),
            (OfferRoute::Mqtt, n_v4, n_sockets, true),
        ] {
            let map_calls = AtomicUsize::new(0);
            let stun_calls = AtomicUsize::new(0);
            let map = |_s: &UdpSocket, _timeout: Duration| {
                map_calls.fetch_add(1, Relaxed);
                None
            };
            let stun = |s: &UdpSocket, _timeout: Duration| {
                stun_calls.fetch_add(1, Relaxed);
                let local = s.local_addr().ok()?;
                Some(if local.is_ipv6() {
                    "[2804:14d:5c40::1]:54321".parse().ok()?
                } else {
                    "1.1.1.1:54321".parse().ok()?
                })
            };
            let mut rtc = RtcConfig::new()
                .clear_codecs()
                .enable_h264(true)
                .build(Instant::now());
            add_local_candidates_managed(&mut rtc, &sockets, route, &map, &stun).unwrap();
            assert_eq!(
                map_calls.load(Relaxed),
                expect_map,
                "{route:?}: mapping attempts"
            );
            assert_eq!(
                stun_calls.load(Relaxed),
                expect_stun,
                "{route:?}: STUN attempts"
            );
            let sdp = offer_sdp(&mut rtc);
            // Local (host) collection is preserved on both routes.
            assert!(
                sdp.contains("typ host") && sdp.contains("127.0.0.1"),
                "{route:?}: host candidate missing: {sdp}"
            );
            assert_eq!(
                sdp.contains("typ srflx"),
                expect_srflx,
                "{route:?}: reflexive candidate presence: {sdp}"
            );
            if expect_srflx {
                assert!(sdp.contains("1.1.1.1"), "{route:?}: {sdp}");
                if sockets.iter().any(|s| s.local_addr().unwrap().is_ipv6()) {
                    assert!(sdp.contains("2804:14d:5c40::1"), "{route:?}: {sdp}");
                }
            }
        }
    }

    #[test]
    fn udp_tune_and_qpc_monotonic() {
        let s = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        tune_udp_socket(&s, 256 * 1024);
        let t0 = qpc_now_100ns();
        let t1 = qpc_now_100ns();
        assert!(t1 >= t0, "QPC moved backward: {t0} -> {t1}");
    }

    // ---- Primeira imagem da coorte (pedido inicial coalescido) ----
    // Relógio sintético em ms; o `IdrGate` do encoder segue sendo a única
    // autoridade de emissão (<=1 IDR/s por camada) -- estes testes cobrem só
    // QUANDO o pedido inicial de cada peer é encaminhado a ele. PLI/FIR e
    // recuperação por congestionamento de peer que ainda não recebeu um
    // keyframe são classe-inicial e coalescem junto; peer já entregue
    // mantém o bypass imediato anterior, assim como preview e o IDR
    // periódico de segurança. Prontidão = conectado + PT H.264 negociável
    // (existência), nunca o PT escolhido: escolhê-lo exige o SPS do IDR
    // que a própria coorte vai disparar.

    #[test]
    fn initial_readiness_requires_connected_and_negotiable_video_pt() {
        assert!(!initial_video_ready(false, false));
        assert!(!initial_video_ready(true, false));
        assert!(!initial_video_ready(false, true));
        assert!(initial_video_ready(true, true));
    }

    #[test]
    fn isolated_peer_fires_initial_immediately_without_deferral() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High);
        assert_eq!(c.request(1, Layer::High, 1_000), Initial::Fire);
        assert_eq!(c.request(1, Layer::High, 1_001), Initial::Done);
        assert_eq!(c.request(1, Layer::High, 1_002), Initial::Done);
    }

    #[test]
    fn near_simultaneous_cohort_fires_once_when_last_peer_ready() {
        let mut c = InitialIdrCoalescer::default();
        for id in [1u64, 2, 3] {
            c.admitted(id, Layer::High);
        }
        let mut fires = 0u32;
        assert_eq!(c.request(1, Layer::High, 1_000), Initial::Pending);
        assert_eq!(c.request(1, Layer::High, 1_080), Initial::Pending);
        assert_eq!(c.request(2, Layer::High, 1_080), Initial::Pending);
        if c.request(3, Layer::High, 1_150) == Initial::Fire {
            fires += 1;
        }
        assert_eq!(fires, 1);
        assert_eq!(c.request(1, Layer::High, 1_160), Initial::Done);
        assert_eq!(c.request(2, Layer::High, 1_160), Initial::Done);
        assert_eq!(c.request(1, Layer::High, 1_170), Initial::Done);
    }

    #[test]
    fn cohort_deadline_caps_deferral_and_is_never_extended_by_joiners() {
        assert_eq!(
            INITIAL_IDR_DEFERRAL_CAP_MS, 250,
            "orçamento de latência fixo"
        );
        let mut c = InitialIdrCoalescer::default();
        for id in [1u64, 2, 3, 4] {
            c.admitted(id, Layer::High);
        }
        assert_eq!(c.request(1, Layer::High, 0), Initial::Pending);
        assert_eq!(c.request(2, Layer::High, 200), Initial::Pending);
        assert_eq!(c.request(3, Layer::High, 249), Initial::Pending);
        assert_eq!(
            c.request(1, Layer::High, 249),
            Initial::Pending,
            "teto ainda não venceu"
        );
        assert_eq!(c.request(1, Layer::High, 250), Initial::Fire);
        assert_eq!(c.request(2, Layer::High, 251), Initial::Done);
        assert_eq!(c.request(3, Layer::High, 251), Initial::Done);
        assert_eq!(c.request(4, Layer::High, 1_300), Initial::Fire);
    }

    #[test]
    fn expired_cohort_releases_next_cohort_despite_dead_peer_and_late_peer_fires() {
        let mut c = InitialIdrCoalescer::default();
        // Peer 1 is admitted but never becomes ready (dead, no ICE):
        // within its own cohort generation it legitimately blocks.
        c.admitted(1, Layer::High);
        c.admitted(2, Layer::High);
        assert_eq!(c.request(2, Layer::High, 1_000), Initial::Pending);
        // A joiner during the open cohort does not extend the anchored
        // cap: the window still expires at 1_000 + 250.
        c.admitted(3, Layer::High);
        assert_eq!(c.request(3, Layer::High, 1_200), Initial::Pending);
        assert_eq!(
            c.request(2, Layer::High, 1_249),
            Initial::Pending,
            "teto ainda não venceu"
        );
        assert_eq!(
            c.request(2, Layer::High, 1_250),
            Initial::Fire,
            "coorte expira no teto"
        );
        assert_eq!(c.request(3, Layer::High, 1_251), Initial::Done);
        // The NEXT cohort is released early even though peer 1 (from
        // the expired cohort) still has no ICE: new peers 4 and 5 wait
        // only for each other, never another full cap behind peer 1.
        c.admitted(4, Layer::High);
        c.admitted(5, Layer::High);
        assert_eq!(c.request(4, Layer::High, 1_300), Initial::Pending);
        assert_eq!(
            c.request(4, Layer::High, 1_305),
            Initial::Pending,
            "burst repetido é idempotente"
        );
        assert_eq!(
            c.request(5, Layer::High, 1_310),
            Initial::Fire,
            "liberação cedo, sem teto novo"
        );
        assert_eq!(c.request(4, Layer::High, 1_320), Initial::Done);
        assert_eq!(c.request(5, Layer::High, 1_320), Initial::Done);
        // Peer 1 becomes ready late: forgotten as a blocker, not done,
        // so it can still request (and get) its own initial IDR.
        assert_eq!(c.request(1, Layer::High, 2_000), Initial::Fire);
        assert_eq!(c.request(1, Layer::High, 2_001), Initial::Done);
        // A late peer can also join a still-open next cohort and be
        // served by its single fire.
        c.admitted(7, Layer::High);
        c.admitted(8, Layer::High);
        assert_eq!(c.request(8, Layer::High, 3_000), Initial::Pending);
        assert_eq!(c.request(7, Layer::High, 3_100), Initial::Fire);
        assert_eq!(c.request(8, Layer::High, 3_101), Initial::Done);
    }

    #[test]
    fn peer_gone_unblocks_cohort_and_reconnect_gets_a_fresh_initial() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High);
        c.admitted(2, Layer::High);
        assert_eq!(c.request(1, Layer::High, 1_000), Initial::Pending);
        c.gone(2);
        assert_eq!(c.request(1, Layer::High, 1_060), Initial::Fire);
        c.admitted(3, Layer::High);
        assert_eq!(c.request(3, Layer::High, 2_000), Initial::Fire);
        c.gone(1);
        c.gone(3);
    }

    #[test]
    fn peer_gone_cancels_cohort_left_without_pending_peers() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High);
        c.admitted(2, Layer::High);
        assert_eq!(c.request(1, Layer::High, 0), Initial::Pending);
        c.gone(1);
        assert_eq!(c.request(2, Layer::High, 10), Initial::Fire);
    }

    #[test]
    fn new_admission_during_open_cohort_blocks_until_ready_or_cap() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High);
        c.admitted(2, Layer::High);
        assert_eq!(c.request(1, Layer::High, 1_000), Initial::Pending);
        c.gone(2);
        c.admitted(3, Layer::High);
        assert_eq!(c.request(1, Layer::High, 1_100), Initial::Pending);
        assert_eq!(c.request(3, Layer::High, 1_200), Initial::Fire);
        assert_eq!(c.request(1, Layer::High, 1_210), Initial::Done);
    }

    #[test]
    fn initial_ready_burst_is_idempotent_and_fires_once() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High);
        c.admitted(2, Layer::High);
        for t in [0u64, 10, 20, 30] {
            assert_eq!(c.request(1, Layer::High, t), Initial::Pending);
        }
        assert_eq!(
            c.cohort_ref(Layer::High).pending,
            vec![1],
            "um único pedido pendente por peer"
        );
        assert_eq!(c.request(2, Layer::High, 40), Initial::Fire);
        assert_eq!(c.request(2, Layer::High, 50), Initial::Done);
        assert_eq!(c.request(1, Layer::High, 50), Initial::Done);
    }

    #[test]
    fn spawn_failure_cleanup_cancels_the_registration() {
        let hub = Hub::new(4_000, 0, 5, Arc::new(|| {}));
        hub.initial_admitted(99, Layer::High);
        hub.initial_gone(99);
        hub.initial_admitted(1, Layer::High);
        assert_eq!(hub.initial_request(1, Layer::High), Initial::Fire);
    }

    #[test]
    fn slot_reserved_before_sdp_blocks_the_first_ready_peer() {
        // `accept_offer` registra o id na reserva da vaga (antes de parse
        // de SDP/REDE): um ingressante só reservado já bloqueia a coorte.
        let hub = Hub::new(4_000, 0, 5, Arc::new(|| {}));
        hub.initial_admitted(1, Layer::High); // reservado, SDP ainda em andamento
        hub.initial_admitted(2, Layer::High);
        assert_eq!(hub.initial_request(2, Layer::High), Initial::Pending);
        // Erro de SDP/network do reservado: o guard cancela o registro e
        // o peer pronto dispara sem esperar o teto.
        hub.initial_gone(1);
        assert_eq!(hub.initial_request(2, Layer::High), Initial::Fire);
    }

    #[test]
    fn initial_deadline_wait_counts_down_and_clears_on_fire() {
        let hub = Hub::new(4_000, 0, 5, Arc::new(|| {}));
        hub.initial_admitted(1, Layer::High);
        hub.initial_admitted(2, Layer::High);
        assert_eq!(hub.initial_request(1, Layer::High), Initial::Pending);
        let wait = hub.initial_deadline_wait(Layer::High).expect("cohort open");
        assert!(
            wait <= Duration::from_millis(INITIAL_IDR_DEFERRAL_CAP_MS),
            "wait {wait:?} exceeds the cap"
        );
        hub.initial_gone(2);
        assert_eq!(hub.initial_request(1, Layer::High), Initial::Fire);
        assert_eq!(hub.initial_deadline_wait(Layer::High), None);
    }

    #[test]
    fn connected_peer_without_video_payload_stops_blocking() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High);
        c.admitted(2, Layer::High);
        assert_eq!(c.request(1, Layer::High, 0), Initial::Pending);
        c.gone(2);
        assert_eq!(c.request(1, Layer::High, 10), Initial::Fire);
        assert_eq!(c.request(2, Layer::High, 20), Initial::Fire);
    }

    #[test]
    fn hub_initial_coalescer_and_weak_close_release_the_hub() {
        let hub = Hub::new(4_000, 0, 5, Arc::new(|| {}));
        let weak = Arc::downgrade(&hub);
        hub.initial_admitted(1, Layer::High);
        hub.initial_admitted(2, Layer::High);
        assert_eq!(hub.initial_request(1, Layer::High), Initial::Pending);
        hub.initial_gone(2);
        assert_eq!(hub.initial_request(1, Layer::High), Initial::Fire);
        // A via atômica do peer loop lê a camada efetiva sob o mesmo
        // guard do registro; com o hub caído ela responde `Done`
        // (cancelar) com a camada lida avulsamente.
        let sel = Arc::new(Mutex::new(selector_on(Layer::High, both_rates())));
        assert_eq!(
            weak_initial_request_effective(&weak, 9, &sel),
            (Layer::High, Initial::Fire)
        );
        drop(hub);
        assert!(weak.upgrade().is_none(), "Weak não pode reter o Hub");
        assert_eq!(
            weak_initial_request_effective(&weak, 1, &sel),
            (Layer::High, Initial::Done)
        );
    }

    /// Regressão da corrida de registro inicial no retarget: o loop
    /// lia a camada efetiva (High), soltava `layer_sel`, o hub
    /// retratava para Low migrando o registro pendente -- e o pedido
    /// inicial antigo, registrado com o snapshot obsoleto (High),
    /// detachava o registro da Low e podia disparar a High, deixando
    /// `Done` local sem nenhum pedido da camada efetiva. Leitura +
    /// registro agora são atômicos sob o mesmo guard
    /// (`initial_request_effective`): retratado ANTES do pedido, o
    /// pedido registra (e dispara) na Low, sem fantasma na High.
    #[test]
    fn initial_ask_after_retarget_registers_on_new_low_not_stale_high() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let hi_kf = Arc::new(AtomicUsize::new(0));
        let lo_kf = Arc::new(AtomicUsize::new(0));
        {
            let hi_kf = hi_kf.clone();
            let lo_kf = lo_kf.clone();
            hub.set_on_keyframe_layer(Arc::new(move |layer: Layer| match layer {
                Layer::High => {
                    hi_kf.fetch_add(1, Relaxed);
                }
                Layer::Low => {
                    lo_kf.fetch_add(1, Relaxed);
                }
            }));
        }
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        hub.initial_admitted(1, Layer::High);
        hub.initial_admitted(2, Layer::High); // mate ainda conectando na alta
        // Fallback remove a alta: o hub retrata o seletor para a baixa
        // e migra o registro pendente do peer 1 na mesma fronteira,
        // sem pedido direto -- quem pede a baixa é o pedido elegível
        // do loop abaixo, na janela da coorte dela.
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        assert_eq!(
            lo_kf.load(Relaxed),
            0,
            "retarget migrado não gasta o gate da baixa no ato"
        );
        assert_eq!(hi_kf.load(Relaxed), 0, "nenhum pedido direto da alta");
        // O pedido do peer loop (atômico leitura+registro) sai na
        // camada nova, nunca no snapshot High obsoleto.
        assert_eq!(
            hub.initial_request_effective(1, &sel),
            (Layer::Low, Initial::Fire),
            "pedido inicial registra e dispara na baixa efetiva"
        );
        {
            let c = hub.initial_idr.lock().unwrap();
            assert!(
                !c.cohort_ref(Layer::High).contains(1),
                "sem resto do peer 1 na coorte da alta"
            );
            assert!(
                c.cohort_ref(Layer::Low).done.contains(&1),
                "Done só na camada que o pedido efetivamente disparou"
            );
            assert!(
                c.cohort_ref(Layer::High).waiting.contains(&2),
                "mate da alta intacto como bloqueante"
            );
        }
        // Sem fantasma nem espera: o mate da alta dispara já (a baixa
        // do peer 1 não o bloqueia mais), e o próximo ingressante da
        // baixa também não paga teto atrás do peer 1.
        assert_eq!(hub.initial_request(2, Layer::High), Initial::Fire);
        hub.initial_admitted(3, Layer::Low);
        assert_eq!(hub.initial_request(3, Layer::Low), Initial::Fire);
    }

    /// O outro lado da fronteira atômica: o pedido inicial consome a
    /// coorte da alta ANTES do retarget. A migração não pode
    /// ressuscitar o peer como `waiting` fantasma da baixa (atrasaria
    /// o próximo peer em um teto inteiro); quem assume o pedido da
    /// nova camada é o hub, no pedido direto do retarget forçado.
    #[test]
    fn initial_cohort_consumed_before_retarget_hub_assumes_new_layer_request() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let hi_kf = Arc::new(AtomicUsize::new(0));
        let lo_kf = Arc::new(AtomicUsize::new(0));
        {
            let hi_kf = hi_kf.clone();
            let lo_kf = lo_kf.clone();
            hub.set_on_keyframe_layer(Arc::new(move |layer: Layer| match layer {
                Layer::High => {
                    hi_kf.fetch_add(1, Relaxed);
                }
                Layer::Low => {
                    lo_kf.fetch_add(1, Relaxed);
                }
            }));
        }
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        hub.initial_admitted(1, Layer::High);
        // Pedido atômico antes do retarget: coorte da alta consumida.
        assert_eq!(
            hub.initial_request_effective(1, &sel),
            (Layer::High, Initial::Fire)
        );
        // Retarget depois: o hub assume o pedido da baixa direto --
        // é ele, não um re-pedido do loop (já `Done` na alta), que
        // garante a primeira imagem na camada efetiva.
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        assert_eq!(
            lo_kf.load(Relaxed),
            1,
            "hub assume o pedido da baixa quando a coorte já foi consumida"
        );
        assert_eq!(hi_kf.load(Relaxed), 0, "retarget não pede a camada sumida");
        {
            let c = hub.initial_idr.lock().unwrap();
            assert!(
                !c.cohort_ref(Layer::Low).contains(1),
                "Done na alta não vira waiting fantasma na baixa"
            );
            assert!(!c.cohort_ref(Layer::High).contains(1));
        }
        // Próximo peer da baixa dispara já, sem teto fantasma; e o
        // retratado, se pedir a camada nova, pede o IDR dela.
        hub.initial_admitted(2, Layer::Low);
        assert_eq!(hub.initial_request(2, Layer::Low), Initial::Fire);
        assert_eq!(hub.initial_request(1, Layer::Low), Initial::Fire);
    }

    /// Fallback para Low-only com os dois peers ainda negociando
    /// ICE (admitidos na alta, nenhum pedido inicial elegível): a
    /// migração pré-ICE para qualquer causa -- aqui, a camada
    /// sumindo -- só move o registro para `waiting` na baixa.
    /// Nenhum pedido vai ao gate nesse ato (gastaria a janela de
    /// 1 s do encoder antes de qualquer peer poder receber); quem
    /// pede a baixa é a coorte dela, no momento elegível de cada
    /// peer, sem esperar esse gate.
    #[test]
    fn pre_ice_fallback_to_low_only_waits_for_destination_cohort() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| seen_cb.lock().unwrap().push(l)));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (rx1, q1, _kf1, info1) = fake_peer(
            &hub,
            1,
            LayerSelector::new_on(both_rates(), Layer::High),
            false,
            None,
        );
        let (rx2, q2, _kf2, info2) = fake_peer(
            &hub,
            2,
            LayerSelector::new_on(both_rates(), Layer::High),
            false,
            None,
        );
        hub.initial_admitted(1, Layer::High);
        hub.initial_admitted(2, Layer::High);
        // Ainda pré-ICE: registrados como connecting, sem requisição
        // inicial nem consumo do gate.
        assert!(seen.lock().unwrap().is_empty());
        {
            let c = hub.initial_idr.lock().unwrap();
            assert!(c.cohort_ref(Layer::High).contains(1));
            assert!(c.cohort_ref(Layer::High).contains(2));
        }
        let sel1 = hub.peers.lock().unwrap()[0].layer_sel.clone();
        let sel2 = hub.peers.lock().unwrap()[1].layer_sel.clone();
        // Fallback no meio da negociação: só a baixa resta.
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        assert!(
            seen.lock().unwrap().is_empty(),
            "migração pré-ICE não consome o gate da baixa"
        );
        {
            let c = hub.initial_idr.lock().unwrap();
            assert!(c.cohort_ref(Layer::Low).contains(1));
            assert!(c.cohort_ref(Layer::Low).contains(2));
            assert!(!c.cohort_ref(Layer::High).contains(1));
            assert!(!c.cohort_ref(Layer::High).contains(2));
        }
        for sel in [&sel1, &sel2] {
            let s = sel.lock().unwrap();
            assert_eq!(s.effective(), Layer::Low);
            assert_eq!(s.pending, Some(Layer::Low));
        }
        // Momento elegível (conectado + PT negociável, como no loop):
        // o primeiro coalesce na baixa e o segundo dispara a coorte
        // dela já -- sem esperar janela de gate gasta antes do ICE.
        assert_eq!(hub.initial_request(1, Layer::Low), Initial::Pending);
        assert_eq!(hub.initial_request(2, Layer::Low), Initial::Fire);
        assert_eq!(hub.initial_request(1, Layer::Low), Initial::Done);
        assert!(
            seen.lock().unwrap().is_empty(),
            "o retarget não pediu nada; quem dispara é o Fire da coorte"
        );
        // Rota isolada: alta e P da baixa barrados; o decodificável
        // da baixa abre os dois peers.
        hub.send_video_layer(au_bytes(71, true), 100, true, Layer::High, 0);
        hub.send_video_layer(au_bytes(72, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx1).is_empty());
        assert!(drain_video(&rx2).is_empty());
        q1.store(0, Relaxed);
        q2.store(0, Relaxed);
        let lo_dec = au_bytes(73, true);
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx1), vec![lo_dec.to_vec()]);
        assert_eq!(drain_video(&rx2), vec![lo_dec.to_vec()]);
        assert_eq!(info1.lock().unwrap().layer.as_deref(), Some("baixa"));
        assert_eq!(info2.lock().unwrap().layer.as_deref(), Some("baixa"));
    }

    /// Peer esquecido pelo teto, pré-ICE, retratado por fallback
    /// Low-only: dois admitidos na alta; o primeiro conecta e o cap
    /// de 250 ms libera a coorte esquecendo o segundo (ainda sem
    /// pedido). O primeiro SAI, então qualquer pedido direto da
    /// baixa só poderia vir da classificação errada do segundo:
    /// esquecido é `Migrated` (nunca `Unknown`), logo o hub NÃO
    /// dispara IDR pré-ICE; ao conectar, o pedido elegível do loop
    /// dispara a baixa uma vez e o fluxo decodificável abre.
    //
    /// (Com o primeiro ainda registrado e já `Done` na alta, o
    /// pedido direto da baixa seria legítimo -- caminho `Consumed`
    /// coberto em `initial_cohort_consumed_before_retarget_...`.)
    #[test]
    fn forgotten_pre_ice_peer_low_only_no_premature_idr_recovers_on_connect() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| seen_cb.lock().unwrap().push(l)));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(
            &hub,
            1,
            LayerSelector::new_on(both_rates(), Layer::High),
            false,
            None,
        );
        let (rx2, q2, _kf2, info2) = fake_peer(
            &hub,
            2,
            LayerSelector::new_on(both_rates(), Layer::High),
            false,
            None,
        );
        hub.initial_admitted(1, Layer::High);
        hub.initial_admitted(2, Layer::High);
        let sel2 = hub.peers.lock().unwrap()[1].layer_sel.clone();
        // Primeiro conecta; o teto libera e esquece o segundo pré-ICE
        // (relógio sintético do coalescer, como nos testes de coorte).
        {
            let mut c = hub.initial_idr.lock().unwrap();
            assert_eq!(c.request(1, Layer::High, 1_000), Initial::Pending);
            assert_eq!(c.request(1, Layer::High, 1_250), Initial::Fire);
            assert!(c.cohort_ref(Layer::High).waiting.is_empty());
            assert_eq!(c.cohort_ref(Layer::High).forgotten, vec![2]);
            assert!(c.cohort_ref(Layer::High).done.contains(&1));
        }
        // O primeiro sai (registro + lista de peers, como na saída da
        // thread): isolado o segundo, nenhum direto legítimo resta.
        hub.initial_gone(1);
        {
            let mut peers = hub.peers.lock().unwrap();
            peers.retain(|p| p.info.lock().unwrap().id != 1);
            hub.peer_count.store(peers.len(), Relaxed);
        }
        // Fallback forçado Low-only antes de o segundo conectar.
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        assert!(
            seen.lock().unwrap().is_empty(),
            "peer esquecido pré-ICE não gasta o gate da baixa no ato"
        );
        {
            let c = hub.initial_idr.lock().unwrap();
            assert_eq!(c.cohort_ref(Layer::Low).waiting, vec![2]);
            assert!(c.cohort_ref(Layer::Low).forgotten.is_empty());
            assert!(c.cohort_ref(Layer::High).forgotten.is_empty());
            assert!(!c.cohort_ref(Layer::High).contains(2));
        }
        assert_eq!(sel2.lock().unwrap().effective(), Layer::Low);
        assert_eq!(sel2.lock().unwrap().pending, Some(Layer::Low));
        // Repetição Low-only: sem pedido direto nem registro duplicado.
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(
            hub.initial_idr
                .lock()
                .unwrap()
                .cohort_ref(Layer::Low)
                .waiting,
            vec![2]
        );
        // Conecta: o pedido elegível do loop dispara a coorte da baixa
        // (no loop real, o `Fire` chama `request_layer` aqui).
        assert_eq!(
            hub.initial_request_effective(2, &sel2),
            (Layer::Low, Initial::Fire)
        );
        assert!(hub.request_layer_keyframe(Layer::Low));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Layer::Low],
            "IDR da baixa só no momento elegível, uma vez"
        );
        // Recuperação ao conectar: alta e P da baixa barrados; só o
        // decodificável da baixa abre o peer esquecido.
        hub.send_video_layer(au_bytes(91, true), 100, true, Layer::High, 0);
        hub.send_video_layer(au_bytes(92, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx2).is_empty());
        q2.store(0, Relaxed);
        let lo_dec = au_bytes(93, true);
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx2), vec![lo_dec.to_vec()]);
        assert_eq!(info2.lock().unwrap().layer.as_deref(), Some("baixa"));
    }

    /// R1-1: peers admitted CONCURRENTLY on different layers (1.3:
    /// High fits the budget for one, only Low for the other) must
    /// each get their OWN layer's cohort IDR. A Low fire must not
    /// mark the High peer `Done` (which would anchor its 500 ms
    /// recovery suppression with no High IDR ever requested), and a
    /// still-connecting High mate must not block the Low cohort.
    #[test]
    fn concurrent_high_low_cohorts_each_fire_their_own_layer() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High);
        c.admitted(2, Layer::High);
        c.admitted(3, Layer::Low);
        // High peer 1 opens the High cohort (mate 2 still connecting).
        assert_eq!(c.request(1, Layer::High, 1_000), Initial::Pending);
        // The sole Low peer fires at once: nobody else is connecting
        // ON LOW, the still-connecting High mate is irrelevant there.
        assert_eq!(c.request(3, Layer::Low, 1_010), Initial::Fire);
        assert_eq!(c.request(3, Layer::Low, 1_020), Initial::Done);
        // Peer 1 was NOT served by the Low fire: still pending in its
        // own cohort, NOT Done (no suppression anchor for it yet).
        assert_eq!(c.request(1, Layer::High, 1_030), Initial::Pending);
        // High mate ready: the High cohort fires its own IDR.
        assert_eq!(c.request(2, Layer::High, 1_040), Initial::Fire);
        assert_eq!(c.request(1, Layer::High, 1_050), Initial::Done);
        // Symmetric: a fresh Low peer is not Done from the High fire.
        c.admitted(4, Layer::Low);
        assert_eq!(c.request(4, Layer::Low, 1_060), Initial::Fire);
    }

    /// R1-1 (fallback durante o SDP): a peer admitted/reserved on
    /// High whose final admission layer becomes Low is migrated to
    /// the Low cohort at insertion -- it neither blocks the High
    /// cohort as a phantom waiter nor gets served by a High fire.
    #[test]
    fn retargeted_peer_leaves_old_cohort_and_joins_new_layer_waiting() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High); // reservado na alta
        c.admitted(2, Layer::High);
        assert_eq!(c.request(2, Layer::High, 1_000), Initial::Pending);
        // Fallback na negociação: o peer 1 passa para a baixa.
        c.retargeted(1, Layer::Low);
        c.admitted(3, Layer::Low);
        // A coorte da alta libera sem o peer 1 (peer 2 era o único
        // bloqueado por ele): dispara já, sem teto.
        assert_eq!(c.request(2, Layer::High, 1_010), Initial::Fire);
        // Na baixa, o peer 1 agora bloqueia como connecting até
        // ficar pronto -- e só então a coorte da baixa dispara.
        assert_eq!(c.request(3, Layer::Low, 1_020), Initial::Pending);
        assert_eq!(c.request(1, Layer::Low, 1_030), Initial::Fire);
        assert_eq!(c.request(3, Layer::Low, 1_040), Initial::Done);
        // Um peer que já estava Done na alta e é retratado não fica
        // Done na baixa: o IDR da alta não serve a nova camada.
        c.admitted(4, Layer::High);
        assert_eq!(c.request(4, Layer::High, 2_000), Initial::Fire);
        c.retargeted(4, Layer::Low);
        assert_eq!(c.request(4, Layer::Low, 2_010), Initial::Fire);
        // Retarget de id desconhecido não cria registro fantasma.
        c.retargeted(99, Layer::Low);
        assert!(!c.cohort_ref(Layer::Low).contains(99));
    }

    /// R2 (coorte inicial): peer já `Done` na alta (IDR inicial
    /// consumido) retratado para a baixa NÃO pode virar fantasma
    /// `waiting` da baixa -- ele atrasaria o primeiro IDR do próximo
    /// peer da baixa em um teto inteiro de 250 ms. O retrato
    /// pré-ICE de quem ainda não consumiu IDR continua migrando
    /// como `waiting` (teste acima).
    #[test]
    fn retargeted_peer_whose_initial_idr_was_consumed_does_not_block_next_low_peer() {
        let mut c = InitialIdrCoalescer::default();
        // Peer A na alta, IDR inicial já consumido.
        c.admitted(1, Layer::High);
        assert_eq!(c.request(1, Layer::High, 1_000), Initial::Fire);
        assert_eq!(c.request(1, Layer::High, 1_001), Initial::Done);
        // Retarget para a baixa (troca forçada de camadas depois do Done).
        c.retargeted(1, Layer::Low);
        assert!(
            !c.cohort_ref(Layer::Low).contains(1),
            "peer Done não ressuscita como waiting na nova camada"
        );
        // Peer B registrado na baixa: dispara já, sem esperar o teto.
        c.admitted(2, Layer::Low);
        assert_eq!(
            c.request(2, Layer::Low, 1_010),
            Initial::Fire,
            "primeiro IDR do próximo peer da baixa sai imediato"
        );
        assert_eq!(c.request(2, Layer::Low, 1_011), Initial::Done);
        // E o próprio peer retratado, se pedir a nova camada, pede o
        // IDR dela por conta própria (a alta não o serviu ali).
        assert_eq!(c.request(1, Layer::Low, 1_020), Initial::Fire);
    }

    /// Peer esquecido pelo teto: dois admitidos na alta, o primeiro
    /// conecta e a coorte dispara no cap de 250 ms -- o segundo,
    /// ainda pré-ICE e sem nenhum pedido, sai de `waiting` para
    /// `forgotten` (não `done`). Ele não prolonga o cap antigo (a
    /// próxima coorte da alta dispara já; retrato para a PRÓPRIA alta
    /// mantém o marcador, sem ressuscitar `waiting`), mas um retrato
    /// forçado para a baixa o migra como `waiting` lá -- `Migrated`,
    /// nunca `Unknown` -- e seu pedido elegível recebe o IDR da baixa
    /// coalescido. Servido, vira `Consumed` de novo.
    #[test]
    fn forgotten_peer_migrates_to_new_layer_without_prolonging_old_cap() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1, Layer::High);
        c.admitted(2, Layer::High); // pré-ICE, nunca pede
        assert_eq!(c.request(1, Layer::High, 1_000), Initial::Pending);
        assert_eq!(
            c.request(1, Layer::High, 1_250),
            Initial::Fire,
            "cap libera a coorte da alta"
        );
        assert!(c.cohort_ref(Layer::High).waiting.is_empty());
        assert_eq!(
            c.cohort_ref(Layer::High).forgotten,
            vec![2],
            "admitido sem primeiro pedido: esquecido, não consumido"
        );
        assert!(c.cohort_ref(Layer::High).done.contains(&1));
        assert!(!c.cohort_ref(Layer::High).done.contains(&2));
        // A próxima coorte da alta não paga o cap antigo atrás dele.
        c.admitted(3, Layer::High);
        assert_eq!(c.request(3, Layer::High, 1_300), Initial::Fire);
        // Retrato para a própria camada expirada: continua esquecido
        // (repetido, sem duplicar nem virar `waiting` fantasma).
        assert_eq!(c.retargeted(2, Layer::High), RetargetOutcome::Migrated);
        assert_eq!(c.retargeted(2, Layer::High), RetargetOutcome::Migrated);
        assert_eq!(c.cohort_ref(Layer::High).forgotten, vec![2]);
        assert!(c.cohort_ref(Layer::High).waiting.is_empty());
        // Retrato forçado para a baixa (fallback Low-only): migra como
        // `waiting` na geração nova, sem marcador esquecido residual.
        assert_eq!(c.retargeted(2, Layer::Low), RetargetOutcome::Migrated);
        assert_eq!(c.cohort_ref(Layer::Low).waiting, vec![2]);
        assert!(c.cohort_ref(Layer::High).forgotten.is_empty());
        assert!(c.cohort_ref(Layer::Low).forgotten.is_empty());
        assert_eq!(c.retargeted(2, Layer::Low), RetargetOutcome::Migrated);
        assert_eq!(
            c.cohort_ref(Layer::Low).waiting,
            vec![2],
            "repetição do retrato não duplica o registro"
        );
        // Momento elegível: a coorte da baixa coalesce os dois e o
        // peer esquecido recebe o IDR dela no próprio pedido.
        c.admitted(4, Layer::Low);
        assert_eq!(c.request(4, Layer::Low, 2_000), Initial::Pending);
        assert_eq!(c.request(2, Layer::Low, 2_100), Initial::Fire);
        assert_eq!(c.request(4, Layer::Low, 2_110), Initial::Done);
        // Já servido na baixa, novo retrato é `Consumed`, sem ghost.
        assert_eq!(c.retargeted(2, Layer::High), RetargetOutcome::Consumed);
        assert!(!c.cohort_ref(Layer::High).contains(2));
        assert!(!c.cohort_ref(Layer::Low).contains(2));
        assert!(c.cohort_ref(Layer::High).forgotten.is_empty());
        assert!(c.cohort_ref(Layer::Low).forgotten.is_empty());
    }

    /// Saída e repetição sem fantasma: peer esquecido migrado (ida e
    /// volta entre camadas, sem duplicar) que SAI (`gone`) tem o
    /// marcador esquecido limpo -- retratá-lo depois é `Unknown`, não
    /// ressurreição como `waiting`, e o próximo peer da baixa dispara
    /// já. Peer já servido e ausente (pós-`gone`) também é `Unknown`:
    /// só o esquecido ainda presente é `Migrated`.
    #[test]
    fn forgotten_peer_gone_and_repeated_retarget_leave_no_ghost() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(5, Layer::High);
        c.admitted(6, Layer::High);
        assert_eq!(c.request(5, Layer::High, 3_000), Initial::Pending);
        assert_eq!(c.request(5, Layer::High, 3_250), Initial::Fire);
        assert_eq!(c.cohort_ref(Layer::High).forgotten, vec![6]);
        // Ida e volta com repetição: sempre um único `waiting`, na
        // camada de destino, e nada na outra.
        assert_eq!(c.retargeted(6, Layer::Low), RetargetOutcome::Migrated);
        assert_eq!(c.cohort_ref(Layer::Low).waiting, vec![6]);
        assert_eq!(c.retargeted(6, Layer::High), RetargetOutcome::Migrated);
        assert_eq!(c.cohort_ref(Layer::High).waiting, vec![6]);
        assert!(c.cohort_ref(Layer::Low).waiting.is_empty());
        assert_eq!(c.retargeted(6, Layer::High), RetargetOutcome::Migrated);
        assert_eq!(c.cohort_ref(Layer::High).waiting, vec![6]);
        // Saiu: nenhum estado em camada alguma.
        c.gone(6);
        for layer in [Layer::High, Layer::Low] {
            let cohort = c.cohort_ref(layer);
            assert!(!cohort.waiting.contains(&6));
            assert!(!cohort.pending.contains(&6));
            assert!(!cohort.done.contains(&6));
            assert!(!cohort.forgotten.contains(&6));
        }
        assert_eq!(c.retargeted(6, Layer::Low), RetargetOutcome::Unknown);
        assert!(!c.cohort_ref(Layer::Low).contains(6));
        assert!(c.cohort_ref(Layer::Low).forgotten.is_empty());
        // Próximo peer da baixa: sem teto fantasma atrás do 6.
        c.admitted(7, Layer::Low);
        assert_eq!(c.request(7, Layer::Low, 4_000), Initial::Fire);
        // Servido e depois ausente (`gone`): `Unknown` preservado.
        c.admitted(8, Layer::High);
        assert_eq!(c.request(8, Layer::High, 5_000), Initial::Fire);
        c.gone(8);
        assert_eq!(c.retargeted(8, Layer::Low), RetargetOutcome::Unknown);
        assert!(!c.cohort_ref(Layer::Low).contains(8));
    }

    #[test]
    fn recovery_suppressed_after_cohort_done_until_window_then_real_recovery_fires() {
        assert_eq!(RECOVERY_SUPPRESS_MS, 500, "janela de supressão local fixa");
        let mut r = RecoveryThrottle::default();
        // Initial-class (not delivered, cohort not yet served) is never
        // eligible here and never anchors the window.
        assert!(!r.try_fire(9_999, false, &mut || true));
        // Cohort fires at 1_000: the transition to Done anchors.
        r.anchor(1_000);
        // Initial PLI right after Done, IDR not yet delivered: no
        // second IDR ask.
        assert!(
            !r.try_fire(1_100, true, &mut || true),
            "PLI inicial logo após Done suprimido"
        );
        // The cohort IDR is delivered to this peer at 1_400: delivery
        // re-anchors, synchronized with fulfillment.
        r.anchor(1_400);
        // In-flight P-frame / stale PLI at exactly +500 from delivery
        // is still suppressed (the pre-existing `> 500 ms` boundary).
        assert!(!r.try_fire(1_900, true, &mut || true));
        // Real posterior recovery: a PLI after the window fires once.
        assert!(
            r.try_fire(1_901, true, &mut || true),
            "recuperação real posterior preservada"
        );
        assert!(
            !r.try_fire(2_000, true, &mut || true),
            "burst seguinte suprimido"
        );
        assert!(
            r.try_fire(2_402, true, &mut || true),
            "501 ms após o pedido anterior dispara de novo"
        );
    }

    /// Um pedido de recuperação que NÃO foi encaminhado ao gate do
    /// encoder não pode re-ancorar a supressão: fazê-lo adiaria a
    /// nova tentativa real por outra janela inteira (o defeito de
    /// re-ancoragem em vão do dedupe antigo).
    #[test]
    fn recovery_unforwarded_ask_does_not_anchor() {
        let mut r = RecoveryThrottle::default();
        assert!(
            !r.try_fire(1_000, true, &mut || false),
            "pedido não encaminhado não dispara"
        );
        assert!(
            r.try_fire(1_001, true, &mut || true),
            "1 ms depois, ainda devido: nada foi ancorado"
        );
        assert!(
            !r.try_fire(1_501, true, &mut || true),
            "ancorado só pelo pedido encaminhado (+500 ms suprime)"
        );
        assert!(r.try_fire(1_502, true, &mut || true));
    }

    #[test]
    fn recovery_retries_a_lost_cohort_idr_after_the_window() {
        let mut r = RecoveryThrottle::default();
        r.anchor(1_000); // cohort served (Done), but the IDR never lands
        assert!(!r.try_fire(1_100, true, &mut || true));
        assert!(!r.try_fire(1_500, true, &mut || true), "fronteira > 500 ms");
        assert!(
            r.try_fire(1_501, true, &mut || true),
            "IDR perdido: nova tentativa após a janela"
        );
        assert!(!r.try_fire(1_600, true, &mut || true));
    }

    // ---- PT pelo SPS emitido, sobre SDP/writer reais ----

    /// Host `Rtc` after accepting a real offer, with the video `Mid`
    /// returned by the offerer's `add_media` (the same mid the host
    /// session keys its media by). The `MediaAdded` *event* is not used:
    /// str0m only polls it once media can flow (`ready_for_srtp`, i.e.
    /// after a real ICE/DTLS handshake), but `apply_offer` creates the
    /// session media and its negotiated remote PTs synchronously, so
    /// the real writer and its `payload_params` are available right
    /// after `accept_offer` -- which is all `pick_pt` reads.
    fn negotiated_host(native_both: bool) -> (Rtc, Mid) {
        let mut peer_cfg = RtcConfig::new().clear_codecs().enable_h264(true);
        if native_both {
            peer_cfg = peer_cfg.enable_opus(true, false);
            add_h264_high_4_2(&mut peer_cfg);
        }
        let mut peer = peer_cfg.build(Instant::now());
        let mut papi = peer.sdp_api();
        let mid = papi.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, _pending) = papi.apply().expect("peer offer");
        let mut host = host_rtc_config(9_000).build(Instant::now());
        host.sdp_api().accept_offer(offer).expect("host answer");
        assert!(
            host.writer(mid).is_some(),
            "writer must exist for the negotiated mid right after accept_offer"
        );
        (host, mid)
    }

    /// Real SDP negotiation with synthetic peer entries
    /// (`(pt, rtx_pt, packetization_mode_1, profile_level_id)`): the
    /// peer offers exactly these H.264 formats, the host answers with
    /// its production config unless `host_entries` replaces it.
    fn negotiated_pair(
        peer_entries: &[(u8, u8, bool, u32)],
        host_entries: Option<&[(u8, u8, bool, u32)]>,
    ) -> (Rtc, Mid) {
        let mut peer_cfg = RtcConfig::new().clear_codecs();
        for &(pt, rtx, pm1, plid) in peer_entries {
            peer_cfg
                .codec_config()
                .add_h264(pt.into(), Some(rtx.into()), pm1, plid);
        }
        let mut peer = peer_cfg.build(Instant::now());
        let mut papi = peer.sdp_api();
        let mid = papi.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, _pending) = papi.apply().expect("peer offer");
        let mut host_cfg = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(None);
        add_h264_high_4_2(&mut host_cfg);
        if let Some(entries) = host_entries {
            host_cfg = RtcConfig::new().clear_codecs().enable_opus(true, false);
            for &(pt, rtx, pm1, plid) in entries {
                host_cfg
                    .codec_config()
                    .add_h264(pt.into(), Some(rtx.into()), pm1, plid);
            }
        }
        let mut host = host_cfg.build(Instant::now());
        host.sdp_api().accept_offer(offer).expect("host answer");
        assert!(host.writer(mid).is_some(), "writer for negotiated mid");
        (host, mid)
    }

    /// Negotiated H.264 writer entries as `(pt, packetization_mode_1,
    /// profile_level_id)` -- the exact inputs of the transportable
    /// pick, read from the real writer.
    fn negotiated_h264_candidates(rtc: &mut Rtc, mid: Mid) -> Vec<(Pt, bool, Option<u32>)> {
        rtc.writer(mid)
            .expect("writer")
            .payload_params()
            .filter(|p| p.spec().codec == Codec::H264)
            .map(|p| {
                let s = p.spec();
                (
                    p.pt(),
                    s.format.packetization_mode == Some(1),
                    s.format.profile_level_id,
                )
            })
            .collect()
    }

    #[test]
    fn sender_pt_follows_emitted_sps_over_real_sdp() {
        let au = |c: u8| [0, 0, 0, 1, 0x67, 0x64, c, 0x2a, 0xaa];
        let (mut host, mid) = negotiated_host(true);
        // No SPS in the first frame: no PT can be chosen yet (`run_peer`
        // drops it and asks for IDR instead of guessing from the SDP).
        assert_eq!(
            sps_pt_choice(&mut host, mid, None, &[0, 0, 0, 1, 0x65, 0x88, 0x84]),
            None
        );
        // Constrained High emitted: only the 640c2a entry matches. The
        // lock stores the FULL SPS profile-level-id, not just constraints.
        let locked = sps_pt_choice(&mut host, mid, None, &au(0x0c)).expect("640c choice");
        assert_eq!(locked.1, 0x640c2a);
        assert_eq!(
            pt_profile_level_id(&mut host, mid, locked.0),
            Some(0x640c2a)
        );
        // Equivalent Constrained High bits (644c2a) still prefer the
        // 640c2a entry over plain 64002a.
        let locked = sps_pt_choice(&mut host, mid, Some(locked), &au(0x4c)).expect("644c choice");
        assert_eq!(locked.1, 0x644c2a);
        assert_eq!(
            pt_profile_level_id(&mut host, mid, locked.0),
            Some(0x640c2a),
            "644c2a deve preferir 640c2a"
        );
        // Plain-High fallback emitted (e.g. 257 refused, or a later IDR /
        // STREAM_CHANGE switches pattern): only the 64002a entry matches.
        let locked = sps_pt_choice(&mut host, mid, Some(locked), &au(0x00)).expect("6400 choice");
        assert_eq!(locked.1, 0x64002a);
        assert_eq!(
            pt_profile_level_id(&mut host, mid, locked.0),
            Some(0x64002a)
        );
        // Same SPS again keeps the choice; no SPS keeps it too.
        assert_eq!(
            sps_pt_choice(&mut host, mid, Some(locked), &au(0x00)),
            Some(locked)
        );
        assert_eq!(
            sps_pt_choice(&mut host, mid, Some(locked), &[0, 0, 0, 1, 0x41, 0x9a]),
            Some(locked)
        );
        // Legacy peer (only 64001f negotiated): best-effort keeps the sole
        // negotiated PT whatever the SPS says. SDP success here is NOT
        // proof the peer decodes the 4.2 SPS; compatibility stays open.
        let (mut host, mid) = negotiated_host(false);
        let locked = sps_pt_choice(&mut host, mid, None, &au(0x0c)).expect("legacy choice");
        assert_eq!(locked.1, 0x640c2a, "lock guarda o SPS observado");
        assert_eq!(
            pt_profile_level_id(&mut host, mid, locked.0),
            Some(0x64001f),
            "caminho legado definido preservado"
        );
    }

    #[test]
    fn main_sps_chooses_main_when_negotiated_never_high_over_real_sdp() {
        // Real negotiated Main (mode 1) entry; no High was offered.
        let (mut host, mid) = negotiated_pair(&[(96, 97, true, 0x4d402a)], None);
        let candidates = negotiated_h264_candidates(&mut host, mid);
        assert!(
            candidates
                .iter()
                .any(|(_, pm1, pl)| *pm1 && pl.is_some_and(|v| v >> 16 == 0x4d)),
            "Main mode 1 negociado esperado: {candidates:?}"
        );
        // Initial choice WITHOUT SPS is existence only (separate from
        // the transportable pick below).
        assert!(has_negotiable_h264_pt(&mut host, mid));
        // A real Main SPS (4d4028) chooses the Main entry, full stop.
        let au_main = [0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x28, 0xaa];
        let locked = sps_pt_choice(&mut host, mid, None, &au_main).expect("Main choice");
        assert_eq!(locked.1, 0x4d4028);
        let chosen_plid = pt_profile_level_id(&mut host, mid, locked.0).expect("chosen plid");
        assert_eq!(
            chosen_plid >> 16,
            0x4d,
            "Main nunca sai rotulado High: {chosen_plid:06x}"
        );
        // A later High SPS cannot reuse the Main lock either: with no
        // High (or legacy) entry negotiated the choice becomes None,
        // never the previously locked foreign-profile PT.
        let au_high = [0, 0, 0, 1, 0x67, 0x64, 0x0c, 0x2a, 0xaa];
        assert_eq!(
            sps_pt_choice(&mut host, mid, Some(locked), &au_high),
            None,
            "candidatos: {candidates:?}"
        );
    }

    #[test]
    fn incompatible_main_sps_over_high_only_is_dropped_not_relabelled() {
        // Only a modern Constrained High entry negotiated: no Main,
        // no legacy 64001f to fall back on.
        let (mut host, mid) = negotiated_pair(&[(102, 103, true, 0x640c2a)], None);
        let candidates = negotiated_h264_candidates(&mut host, mid);
        assert!(
            candidates
                .iter()
                .any(|(_, pm1, pl)| *pm1 && *pl == Some(0x640c2a)),
            "640c2a negociado esperado: {candidates:?}"
        );
        assert!(
            !candidates
                .iter()
                .any(|(_, _, pl)| *pl == Some(LEGACY_HIGH_64001F)),
            "sem legado nesta fixture: {candidates:?}"
        );
        let au_main = [0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x28, 0xaa];
        assert_eq!(
            sps_pt_choice(&mut host, mid, None, &au_main),
            None,
            "SPS Main incompatível deve ser descartado, não rotulado High: {candidates:?}"
        );
        // Plain High SPS with only a Constrained candidate: incoherent
        // class, dropped unrewritten (no same-profile fallback).
        let au_plain = [0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, 0xaa];
        assert_eq!(
            sps_pt_choice(&mut host, mid, None, &au_plain),
            None,
            "High plano so com Constrained: {candidates:?}"
        );
        // Sanity: a Constrained High SPS transports on the same writer.
        let au_high = [0, 0, 0, 1, 0x67, 0x64, 0x0c, 0x2a, 0xaa];
        let locked = sps_pt_choice(&mut host, mid, None, &au_high).expect("High choice");
        assert_eq!(
            pt_profile_level_id(&mut host, mid, locked.0),
            Some(0x640c2a)
        );
    }

    #[test]
    fn main_sps_with_only_legacy_entry_is_dropped_constrained_uses_legacy() {
        // Only the legacy 64001f entry negotiated.
        let (mut host, mid) = negotiated_pair(&[(102, 103, true, LEGACY_HIGH_64001F)], None);
        let candidates = negotiated_h264_candidates(&mut host, mid);
        assert!(
            candidates
                .iter()
                .any(|(_, pm1, pl)| *pm1 && *pl == Some(LEGACY_HIGH_64001F)),
            "legado negociado esperado: {candidates:?}"
        );
        // Main SPS: legacy does not apply outside High/Constrained.
        let au_main = [0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x28, 0xaa];
        assert_eq!(
            sps_pt_choice(&mut host, mid, None, &au_main),
            None,
            "Main so com legado deve ser descartado: {candidates:?}"
        );
        // Constrained High SPS: the defined legacy path is preserved.
        let au_constrained = [0, 0, 0, 1, 0x67, 0x64, 0x0c, 0x2a, 0xaa];
        let locked =
            sps_pt_choice(&mut host, mid, None, &au_constrained).expect("legacy p/ Constrained");
        assert_eq!(
            pt_profile_level_id(&mut host, mid, locked.0),
            Some(LEGACY_HIGH_64001F)
        );
        // Plain High SPS also rides the legacy entry (class-coherent).
        let au_plain = [0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, 0xaa];
        let locked =
            sps_pt_choice(&mut host, mid, Some(locked), &au_plain).expect("legacy p/ High");
        assert_eq!(
            pt_profile_level_id(&mut host, mid, locked.0),
            Some(LEGACY_HIGH_64001F)
        );
    }

    #[test]
    fn incompatible_sps_silences_recovery_until_compatible_sps_over_real_sdp() {
        // Only a Constrained High entry negotiated (no Main, no
        // legacy): a Main SPS is incompatible, a Constrained SPS is
        // the compatible resume point.
        let (mut host, mid) = negotiated_pair(&[(102, 103, true, 0x640c2a)], None);
        let au_compatible = [0, 0, 0, 1, 0x67, 0x64, 0x0c, 0x2a, 0xaa];
        let au_main = [0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x28, 0xaa];
        let au_p_frame = [0, 0, 0, 1, 0x41, 0x9a];

        let mut state = SpsPtState::AwaitingSps;
        let mut recovery = RecoveryThrottle::default();
        // Awaiting SPS (still unknown): asking is allowed -- the
        // initial IDR is what discovers the SPS -- and recovery is
        // not silenced by the SPS state.
        assert!(state.is_awaiting());
        assert!(state.can_request_recovery());
        assert!(recovery.try_fire(1_000, state.can_request_recovery(), &mut || true));
        // Compatible Constrained SPS: Ready on its negotiated PT.
        assert!(state.observe_au(&mut host, mid, &au_compatible, true));
        let (first_pt, first_plid) = state.locked().expect("compatible SPS locks PT");
        assert_eq!(first_plid, 0x640c2a);
        assert_eq!(
            pt_profile_level_id(&mut host, mid, first_pt),
            Some(0x640c2a)
        );
        // Mid-stream profile change to Main: incompatible now. The
        // old PT is not kept as a fallback (`locked()` None is what
        // makes the peer-loop write branch drop the AU), and recovery
        // stays silenced even after the window from 1_000 has passed.
        assert!(state.observe_au(&mut host, mid, &au_main, true));
        assert_eq!(state, SpsPtState::Incompatible { sps_plid: 0x4d4028 });
        assert_eq!(state.locked(), None, "sem PT antigo reutilizado");
        assert!(!state.can_request_recovery());
        assert!(!recovery.try_fire(1_601, state.can_request_recovery(), &mut || true));
        // Identical incompatible SPS again: no state change (the peer
        // loop logs only on change, so this is the log-dedupe gate).
        assert!(!state.observe_au(&mut host, mid, &au_main, true));
        // P-frame under the incompatible profile: still no PT (the AU
        // is discarded by the write branch), still silenced.
        assert!(!state.observe_au(&mut host, mid, &au_p_frame, false));
        assert_eq!(state.locked(), None);
        assert!(!recovery.try_fire(1_700, state.can_request_recovery(), &mut || true));
        // A compatible SPS arrives later (observation never stopped):
        // sending resumes on the freshly picked PT -- the same
        // negotiated entry, picked again, not a stale lock -- and
        // recovery fires again. At 1_801 the silenced asks at
        // 1_601/1_700 must not have anchored the throttle, or this
        // would still be inside their 500 ms window.
        assert!(state.observe_au(&mut host, mid, &au_compatible, true));
        let (resumed_pt, resumed_plid) = state.locked().expect("resume on the new SPS");
        assert_eq!(resumed_pt, first_pt);
        assert_eq!(resumed_plid, 0x640c2a);
        assert!(state.can_request_recovery());
        assert!(recovery.try_fire(1_801, state.can_request_recovery(), &mut || true));
    }

    #[test]
    fn mode0_payload_is_never_transportable_over_real_writer() {
        // Host negotiates Main ONLY as packetization-mode 0, plus a
        // mode-1 High entry. Fragmented AUs cannot use mode 0, and a
        // Main SPS must not fall through to the High entry either.
        let peer = [(96, 97, false, 0x4d402a), (102, 103, true, 0x640c2a)];
        let host_entries = [(120, 121, false, 0x4d402a), (126, 113, true, 0x640c2a)];
        let (mut host, mid) = negotiated_pair(&peer, Some(&host_entries));
        let candidates = negotiated_h264_candidates(&mut host, mid);
        assert!(
            candidates
                .iter()
                .any(|(_, pm1, pl)| !*pm1 && pl.is_some_and(|v| v >> 16 == 0x4d)),
            "Main mode 0 negociado esperado: {candidates:?}"
        );
        assert!(
            candidates
                .iter()
                .any(|(_, pm1, pl)| *pm1 && *pl == Some(0x640c2a)),
            "High mode 1 negociado esperado: {candidates:?}"
        );
        let au_main = [0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x28, 0xaa];
        assert_eq!(
            sps_pt_choice(&mut host, mid, None, &au_main),
            None,
            "mode 0 rejeitado e High não rotula Main: {candidates:?}"
        );
        // And without any mode-1 entry at all, initial negotiability
        // (existence only) is false: mode 0 alone is not negotiable.
        let (mut host0, mid0) = negotiated_pair(
            &[(96, 97, false, 0x4d402a)],
            Some(&[(120, 121, false, 0x4d402a)]),
        );
        assert!(
            !has_negotiable_h264_pt(&mut host0, mid0),
            "candidatos: {:?}",
            negotiated_h264_candidates(&mut host0, mid0)
        );
    }

    // ---- 1.2: seleção de camada por espectador ----

    fn both_rates() -> LayerRates {
        LayerRates {
            high_kbps: Some(9_000),
            low_kbps: Some(2_500),
        }
    }

    fn selector_on(layer: Layer, rates: LayerRates) -> LayerSelector {
        let mut s = LayerSelector::new(rates);
        if s.effective() == layer {
            assert!(s.admit(layer, 0, true, 0), "complete a seleção inicial");
        } else {
            s.current = layer;
            s.pending = None;
        }
        s
    }

    /// Selector already decoding `layer` from producer generation
    /// `producer` (as after a committed stamped AU).
    fn selector_on_producer(layer: Layer, producer: u64) -> LayerSelector {
        let mut s = selector_on(layer, both_rates());
        s.current_producer = Some(producer);
        s
    }

    /// One real-path TWCC event as `run_peer` drives it: the event
    /// into the selector, then the peer-loop `tick` at the same
    /// clock right after draining it. Every TWCC test event goes
    /// through here (or `bwe_step`), so a tick always separates
    /// consecutive events -- ticking after the activation edge
    /// must not discard the next update as another edge.
    fn twcc_step(s: &mut LayerSelector, kbps: u32, can_probe: bool, now_ms: u64) -> Option<Layer> {
        let from_event = s.on_twcc(kbps, can_probe, now_ms);
        let from_tick = s.tick(now_ms);
        assert!(
            from_event.is_none() || from_tick.is_none(),
            "evento e tick não disparam juntos em {now_ms} ms"
        );
        from_event.or(from_tick)
    }

    /// One real-path BWE event: `on_bwe_kind` plus the peer-loop
    /// `tick` right after it (same interleave as `twcc_step`).
    fn bwe_step(s: &mut LayerSelector, kind: &BweKind, now_ms: u64) -> Option<Layer> {
        let from_event = s.on_bwe_kind(kind, now_ms);
        let from_tick = s.tick(now_ms);
        assert!(
            from_event.is_none() || from_tick.is_none(),
            "evento BWE e tick não disparam juntos em {now_ms} ms"
        );
        from_event.or(from_tick)
    }

    /// Feed one measurable TWCC update on the real path: prime the
    /// `can_probe` activation edge first (same instant, never
    /// evidence by itself), then the measurable sample under
    /// test -- each followed by its peer-loop tick.
    fn measurable(s: &mut LayerSelector, kbps: u32, now_ms: u64) -> Option<Layer> {
        if !s.twcc_capable {
            assert_eq!(
                twcc_step(s, kbps, true, now_ms),
                None,
                "borda de ativação não é evidência"
            );
        }
        twcc_step(s, kbps, true, now_ms)
    }

    /// One real-path `Event::PeerStats` as `run_peer` drives it: only
    /// `egress_loss_fraction` reaches the selector (and only when
    /// `Some`, via `peer_stats_shows_recent_feedback`), then the
    /// peer-loop `tick` at the same clock. `None` loss renews nothing.
    fn stats_step(
        s: &mut LayerSelector,
        egress_loss_fraction: Option<f32>,
        now_ms: u64,
    ) -> Option<Layer> {
        let from_feedback = s.on_peer_stats_feedback(egress_loss_fraction, now_ms);
        let from_tick = s.tick(now_ms);
        assert!(
            from_feedback.is_none() || from_tick.is_none(),
            "feedback e tick não disparam juntos em {now_ms} ms"
        );
        from_feedback.or(from_tick)
    }

    /// Regressão do caminho real: `run_peer` roda `tick` logo
    /// depois de cada evento drenado. A borda de ativação não
    /// carrega amostra, então esse tick via a capacidade TWCC
    /// recém-ligada e cada evento seguinte virava "nova borda" --
    /// nenhuma janela começava. Estes eventos vão crus por
    /// `twcc_step` (sem re-primar a borda), com tick intercalado
    /// entre todos, incluindo ticks sem evento.
    #[test]
    fn layer_twcc_tick_between_every_event_still_starts_windows() {
        // Subida 10 s: borda inicial em 0, mensuráveis a partir de
        // 1_000, cada uma seguida de tick; ticks extras sem evento
        // entre a borda e a primeira mensurável não a desfazem.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(s.tick(0), None, "tick antes de qualquer evento");
        assert_eq!(twcc_step(&mut s, 12_000, true, 0), None, "borda inicial");
        assert!(s.twcc_capable, "borda liga a capacidade");
        assert_eq!(s.tick(500), None, "tick sem amostra após a borda");
        assert!(s.twcc_capable, "tick sem amostra mantém a capacidade");
        assert_eq!(
            twcc_step(&mut s, 12_000, true, 1_000),
            None,
            "1ª mensurável"
        );
        assert_eq!(twcc_step(&mut s, 12_000, true, 6_000), None);
        assert_eq!(twcc_step(&mut s, 12_000, true, 10_999), None);
        assert_eq!(
            twcc_step(&mut s, 12_000, true, 11_000),
            Some(Layer::High),
            "10 s da 1ª mensurável, com tick entre cada evento"
        );
        // Queda 2 s pelo mesmo caminho cru.
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(twcc_step(&mut s, 8_000, true, 0), None, "borda inicial");
        assert_eq!(s.tick(0), None);
        assert_eq!(twcc_step(&mut s, 8_000, true, 1_000), None, "abaixo: abre");
        assert_eq!(twcc_step(&mut s, 8_000, true, 2_999), None);
        assert_eq!(twcc_step(&mut s, 8_000, true, 3_000), Some(Layer::Low));
        // Perda/reconexão: `false` desliga a capacidade (tick
        // seguinte não a religa), a volta exige nova borda -- e
        // ticks após ela não a desfazem.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(twcc_step(&mut s, 12_000, true, 0), None, "borda");
        assert_eq!(twcc_step(&mut s, 12_000, true, 1_000), None, "janela abre");
        assert_eq!(twcc_step(&mut s, 12_000, false, 2_000), None, "perda");
        assert!(!s.twcc_capable, "can_probe:false desliga a capacidade");
        assert_eq!(
            twcc_step(&mut s, 12_000, true, 3_000),
            None,
            "borda de retorno"
        );
        assert!(s.twcc_capable);
        assert_eq!(twcc_step(&mut s, 12_000, true, 4_000), None, "nova janela");
        assert_eq!(twcc_step(&mut s, 12_000, true, 9_000), None);
        assert_eq!(twcc_step(&mut s, 12_000, true, 13_999), None);
        assert_eq!(twcc_step(&mut s, 12_000, true, 14_000), Some(Layer::High));
        // Gap > 5 s expirado por tick: a capacidade continua
        // ligada, então o próximo `true` é mensurável (não borda
        // descartada) e só reinicia a janela -- promoção 10 s
        // depois dele, não 10 s depois da mensurável seguinte.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(twcc_step(&mut s, 12_000, true, 0), None, "borda");
        assert_eq!(twcc_step(&mut s, 12_000, true, 1_000), None, "janela abre");
        assert_eq!(s.tick(7_000), None, "expirada: janela zerada");
        assert!(s.twcc_capable, "expiração não desliga a capacidade");
        assert_eq!(
            twcc_step(&mut s, 12_000, true, 7_000),
            None,
            "mensurável: reinicia"
        );
        assert_eq!(twcc_step(&mut s, 12_000, true, 12_000), None);
        assert_eq!(twcc_step(&mut s, 12_000, true, 16_999), None);
        assert_eq!(twcc_step(&mut s, 12_000, true, 17_000), Some(Layer::High));
    }

    #[test]
    fn layer_demote_after_2s_below_high_bitrate_only() {
        assert_eq!(LAYER_DOWN_SUSTAIN_MS, 2_000, "queda sustentada: 2 s");
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(measurable(&mut s, 8_000, 0), None);
        assert_eq!(
            measurable(&mut s, 8_000, 1_999),
            None,
            "ainda não sustentou 2 s"
        );
        assert_eq!(s.effective(), Layer::High);
        assert_eq!(measurable(&mut s, 8_000, 2_000), Some(Layer::Low));
        assert_eq!(s.effective(), Layer::Low);
        // Switch pending: samples never re-fire a second request.
        assert_eq!(measurable(&mut s, 1_000, 2_100), None);
        // A sample back at/above the high bitrate resets the window.
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(measurable(&mut s, 8_000, 0), None);
        assert_eq!(measurable(&mut s, 9_000, 1_000), None);
        assert_eq!(
            measurable(&mut s, 8_000, 1_500),
            None,
            "janela recomeça aqui"
        );
        assert_eq!(measurable(&mut s, 8_000, 3_499), None);
        assert_eq!(measurable(&mut s, 8_000, 3_500), Some(Layer::Low));
        // Exactly at the high bitrate is not below it.
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(measurable(&mut s, 9_000, 0), None);
        assert_eq!(measurable(&mut s, 9_000, 60_000), None);
    }

    #[test]
    fn layer_promote_after_10s_with_25pct_headroom_and_reset_on_loss() {
        assert_eq!(LAYER_UP_SUSTAIN_MS, 10_000, "subida sustentada: 10 s");
        assert_eq!(LAYER_HEADROOM_PCT, 125, "folga de 25% sobre a alta");
        // 11_250 kbps = exatamente 125% de 9_000. Amostras
        // mensuráveis a cada <= 5 s mantêm a janela fresca.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(measurable(&mut s, 11_250, 0), None);
        assert_eq!(measurable(&mut s, 11_250, 5_000), None);
        assert_eq!(measurable(&mut s, 11_250, 9_999), None);
        assert_eq!(measurable(&mut s, 11_250, 10_000), Some(Layer::High));
        // Perder a folga zera a janela: precisa de outros 10 s.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(measurable(&mut s, 11_250, 0), None);
        assert_eq!(
            measurable(&mut s, 11_249, 5_000),
            None,
            "1 kbps abaixo da folga"
        );
        assert_eq!(
            measurable(&mut s, 11_250, 6_000),
            None,
            "janela recomeça aqui"
        );
        assert_eq!(measurable(&mut s, 11_250, 11_000), None);
        assert_eq!(measurable(&mut s, 11_250, 15_999), None);
        assert_eq!(measurable(&mut s, 11_250, 16_000), Some(Layer::High));
        // Folga refere-se ao bitrate da alta, não à estimativa atual:
        // sondar só até o dobro da baixa (5_000) nunca promove.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(measurable(&mut s, 5_000, 0), None);
        assert_eq!(measurable(&mut s, 5_000, 60_000), None);
    }

    #[test]
    fn layer_absent_or_expired_sample_proves_no_headroom() {
        // Sem amostra alguma: nunca promove nem desce.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(s.tick(100_000), None);
        assert_eq!(s.effective(), Layer::Low);
        // Amostra fresca caduca com o tempo: a janela de 10 s zera.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(measurable(&mut s, 12_000, 0), None);
        assert_eq!(s.tick(4_000), None, "fresca, mas < 10 s");
        assert_eq!(s.tick(6_000), None, "expirada (>5 s): janela zerada");
        assert!(
            s.twcc_capable,
            "tick expirado zera a janela, não a capacidade TWCC"
        );
        assert_eq!(measurable(&mut s, 12_000, 6_000), None, "nova janela aqui");
        assert_eq!(measurable(&mut s, 12_000, 11_000), None);
        assert_eq!(measurable(&mut s, 12_000, 15_999), None);
        assert_eq!(measurable(&mut s, 12_000, 16_000), Some(Layer::High));
        // Idem para a queda: amostra expirada não sustenta descida.
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(measurable(&mut s, 1_000, 0), None);
        assert_eq!(s.tick(6_000), None, "expirada: janela zerada");
        assert_eq!(measurable(&mut s, 1_000, 6_000), None);
        assert_eq!(measurable(&mut s, 1_000, 7_999), None);
        assert_eq!(measurable(&mut s, 1_000, 8_000), Some(Layer::Low));
    }

    #[test]
    fn layer_new_sample_after_gap_over_5s_without_tick_restarts_window() {
        // Sem tick entre as amostras: a segunda amostra chega 9_999 ms
        // depois da primeira (> teto de 5_000 ms). Expirar ANTES de
        // sobrescrever `last_sample_ms` recomeça a janela nela;
        // sobrescrever primeiro completaria 10 s de uma janela que
        // ninguém mediu no intervalo.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(measurable(&mut s, 12_000, 0), None);
        assert_eq!(
            measurable(&mut s, 12_000, 9_999),
            None,
            "gap > 5 s: janela recomeça na amostra nova"
        );
        assert_eq!(
            measurable(&mut s, 12_000, 14_999),
            None,
            "4 s mais tarde: < 10 s"
        );
        assert_eq!(measurable(&mut s, 12_000, 19_998), None);
        assert_eq!(
            measurable(&mut s, 12_000, 19_999),
            Some(Layer::High),
            "10 s da nova janela (9_999..19_999), com amostras frescas"
        );
        // E o teto exato (5_000 ms) continua fresco: sem expiração.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(measurable(&mut s, 12_000, 0), None);
        assert_eq!(measurable(&mut s, 12_000, 5_000), None);
        assert_eq!(measurable(&mut s, 12_000, 10_000), Some(Layer::High));
    }

    /// A ligação política<->eventos (a mesma que `run_peer` faz com
    /// `Event::EgressBitrateEstimate`): só TWCC mensurável promove;
    /// REMB alto sem sondagem local nunca promove; `can_probe: false`
    /// zera na hora; a borda `can_probe: true` (estimativa inicial/
    /// retida do str0m 0.26.0) não inicia janela nenhuma.
    #[test]
    fn layer_bwe_event_flow_remb_never_promotes_probe_loss_and_edge_reset() {
        fn twcc(kbps: u64, can_probe: bool) -> BweKind {
            BweKind::Twcc {
                estimate: Bitrate::kbps(kbps),
                can_probe,
            }
        }
        fn remb(kbps: u64) -> BweKind {
            BweKind::Remb {
                estimate: Bitrate::kbps(kbps),
                mid: Mid::from("0"),
            }
        }
        // REMB muito acima de 125% por >10 s: o receptor acha que há
        // folga, mas isto não comprova sondagem local de subida.
        let mut s = selector_on(Layer::Low, both_rates());
        for t in [0, 2_000, 4_000, 6_000, 8_000, 10_000, 20_000] {
            assert_eq!(bwe_step(&mut s, &remb(99_999), t), None, "REMB em {t} ms");
            assert_eq!(s.effective(), Layer::Low);
        }
        // Borda can_probe:true com folga enorme, sozinha, não inicia
        // janela: a próxima mensurável é que começa a contar.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(
            bwe_step(&mut s, &twcc(99_999, true), 0),
            None,
            "borda: retida/inicial"
        );
        assert_eq!(
            bwe_step(&mut s, &twcc(99_999, true), 9_999),
            None,
            "1ª mensurável aqui"
        );
        assert_eq!(bwe_step(&mut s, &twcc(99_999, true), 14_999), None);
        assert_eq!(
            bwe_step(&mut s, &twcc(99_999, true), 19_999),
            Some(Layer::High)
        );
        // Pelas regras da API, TWCC mensurável (updates consecutivos
        // can_probe:true) com >=125% sustentado promove.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(
            bwe_step(&mut s, &twcc(9_000, true), 0),
            None,
            "borda inicial"
        );
        for t in [0, 4_000, 8_000] {
            assert_eq!(bwe_step(&mut s, &twcc(12_000, true), t), None);
        }
        assert_eq!(
            bwe_step(&mut s, &twcc(12_000, true), 10_000),
            Some(Layer::High)
        );
        // Perda de sondagem zera na hora, mesmo com estimativa
        // retida acima da folga; a volta exige nova borda + 10 s
        // de mensuráveis novas.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(bwe_step(&mut s, &twcc(12_000, true), 0), None, "borda");
        assert_eq!(
            bwe_step(&mut s, &twcc(12_000, true), 1_000),
            None,
            "mensurável: janela abre"
        );
        assert_eq!(
            bwe_step(&mut s, &twcc(12_000, false), 2_000),
            None,
            "can_probe:false invalida já"
        );
        assert_eq!(
            bwe_step(&mut s, &twcc(12_000, true), 3_000),
            None,
            "borda de retorno"
        );
        assert_eq!(
            bwe_step(&mut s, &twcc(12_000, true), 4_000),
            None,
            "nova janela aqui"
        );
        assert_eq!(bwe_step(&mut s, &twcc(12_000, true), 9_000), None);
        assert_eq!(bwe_step(&mut s, &twcc(12_000, true), 13_999), None);
        assert_eq!(
            bwe_step(&mut s, &twcc(12_000, true), 14_000),
            Some(Layer::High)
        );
        // can_probe:false também zera a janela de queda em curso.
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(bwe_step(&mut s, &twcc(8_000, true), 0), None, "borda");
        assert_eq!(
            bwe_step(&mut s, &twcc(8_000, true), 1_000),
            None,
            "abaixo: abre"
        );
        assert_eq!(
            bwe_step(&mut s, &twcc(8_000, false), 1_500),
            None,
            "perda zera"
        );
        assert_eq!(bwe_step(&mut s, &twcc(8_000, true), 2_000), None, "borda");
        assert_eq!(
            bwe_step(&mut s, &twcc(8_000, true), 2_500),
            None,
            "nova janela aqui"
        );
        assert_eq!(bwe_step(&mut s, &twcc(8_000, true), 4_499), None);
        assert_eq!(
            bwe_step(&mut s, &twcc(8_000, true), 4_500),
            Some(Layer::Low)
        );
    }

    /// Achado R1-1: o `EstimateSmoother` do str0m 0.26.0 silencia
    /// com a estimativa estável, então nenhuma janela de 10 s/2 s pode
    /// depender de eventos repetidos de estimativa. O caminho real
    /// (`run_peer`) renova a frescura pela evidência de feedback de
    /// `PeerStats` a cada ~1 s (`egress_loss_fraction = Some`, inclusive
    /// 0.0): a estimativa já medida via TWCC sustenta a janela até
    /// completá-la sem UM evento novo de estimativa.
    #[test]
    fn layer_held_estimate_sustained_by_recent_feedback_without_new_estimates() {
        // Subida: mensurável em 1_000 abre a janela; daí em diante só
        // PeerStats com feedback (Some(0.0) = feedback sem perda) e
        // ticks -- promoção exatamente 10 s após a mensurável.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(twcc_step(&mut s, 12_000, true, 0), None, "borda");
        assert_eq!(
            twcc_step(&mut s, 12_000, true, 1_000),
            None,
            "única mensurável: janela abre"
        );
        for t in (2_000..11_000).step_by(1_000) {
            assert_eq!(stats_step(&mut s, Some(0.0), t), None, "feedback em {t}");
            assert_eq!(s.effective(), Layer::Low);
        }
        assert_eq!(
            stats_step(&mut s, Some(0.0), 11_000),
            Some(Layer::High),
            "10 s da mensurável só renovados por feedback recente"
        );
        // Queda pelo mesmo caminho: mensurável abaixo em 1_000, depois
        // só feedback -- descida 2 s depois dela.
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(twcc_step(&mut s, 8_000, true, 0), None, "borda");
        assert_eq!(twcc_step(&mut s, 8_000, true, 1_000), None);
        assert_eq!(stats_step(&mut s, Some(0.25), 2_000), None);
        assert_eq!(
            stats_step(&mut s, Some(0.0), 2_999),
            None,
            "ainda sem sustentar 2 s"
        );
        assert_eq!(
            stats_step(&mut s, Some(0.0), 3_000),
            Some(Layer::Low),
            "2 s da mensurável sustentados por feedback"
        );
    }

    /// Sem feedback recente nada renova: `PeerStats` com
    /// `egress_loss_fraction = None` (nenhum pacote reportado na
    /// janela de 1 s) não estende a amostra, o tick expira a janela e
    /// um feedback que volta DEPOIS da expiração não a ressuscita -- a
    /// estimativa foi descartada e feedback sozinho não cria amostra
    /// (sem renovação no vazio). Nova mensurável recomeça do zero.
    #[test]
    fn layer_feedback_gap_expires_and_resumed_feedback_cannot_resurrect() {
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(twcc_step(&mut s, 12_000, true, 0), None, "borda");
        assert_eq!(twcc_step(&mut s, 12_000, true, 1_000), None, "janela abre");
        for t in (2_000..=6_000).step_by(1_000) {
            assert_eq!(stats_step(&mut s, None, t), None, "sem feedback em {t}");
        }
        assert_eq!(s.tick(6_001), None, "evidência expirada (>5 s)");
        assert!(s.twcc_capable, "expiração não desliga a capacidade");
        // Feedback volta, mas a estimativa medida foi descartada pelo
        // tick: 20 s de feedback sem mensurável nova não promovem.
        for t in (7_000..=27_000).step_by(1_000) {
            assert_eq!(
                stats_step(&mut s, Some(0.0), t),
                None,
                "feedback sem mensurável em {t} não ressuscita"
            );
            assert_eq!(s.effective(), Layer::Low);
        }
        // Nova mensurável (capacidade nunca caiu): janela nova completa
        // só com 10 s renovados por feedback.
        assert_eq!(twcc_step(&mut s, 12_000, true, 28_000), None);
        for t in (29_000..38_000).step_by(1_000) {
            assert_eq!(stats_step(&mut s, Some(0.0), t), None, "feedback em {t}");
        }
        assert_eq!(
            stats_step(&mut s, Some(0.0), 38_000),
            Some(Layer::High),
            "10 s da nova mensurável"
        );
    }

    /// Achado R2-2 (baixa): lacuna >5 s SEM `tick` intermediário e o
    /// `PeerStats` drenado antes do tick do loop -- `PeerStats` com
    /// feedback recente invalida a estimativa expirada e retorna
    /// `None`, em vez de renovar a frescura dela e completar a janela
    /// sobre dado que ninguém mediu no intervalo. Só uma mensurável
    /// TWCC nova retoma a evidência (a capacidade nunca caiu, então
    /// ela é mensurável direto, sem borda). Vale para as duas
    /// janelas: folga (subida) e abaixo-da-alta (descida).
    #[test]
    fn layer_peer_stats_gap_without_tick_invalidates_and_new_twcc_resumes() {
        // Subida: mensurável com folga em 1_000 abre a janela; stall
        // do loop até 11_001, quando o PeerStats chega ANTES de
        // qualquer tick. A estimativa expirada é descartada já.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(twcc_step(&mut s, 12_000, true, 0), None, "borda");
        assert_eq!(twcc_step(&mut s, 12_000, true, 1_000), None, "janela abre");
        assert_eq!(
            s.on_peer_stats_feedback(Some(0.0), 11_001),
            None,
            "feedback após >5 s sem tick não renova estimativa expirada"
        );
        assert_eq!(s.last_estimate_kbps, None, "estimativa expirada invalidada");
        assert_eq!(s.headroom_since, None, "janela de folga zerada");
        assert!(s.twcc_capable, "invalidação não desliga a capacidade");
        assert_eq!(s.tick(11_001), None);
        // Feedback retomado não ressuscita: 20 s dele sem mensurável
        // nova não promovem (no código antigo promovia 10 s após a
        // renovação indevida de 11_001).
        for t in (12_001..=31_001).step_by(1_000) {
            assert_eq!(
                stats_step(&mut s, Some(0.0), t),
                None,
                "feedback sem mensurável em {t} não ressuscita"
            );
            assert_eq!(s.effective(), Layer::Low);
        }
        // Mensurável TWCC nova retoma: janela nova de 10 s sustentada
        // só por feedback a partir dela.
        assert_eq!(twcc_step(&mut s, 12_000, true, 32_001), None, "nova janela");
        for t in (33_001..42_001).step_by(1_000) {
            assert_eq!(stats_step(&mut s, Some(0.0), t), None, "feedback em {t}");
        }
        assert_eq!(
            stats_step(&mut s, Some(0.0), 42_001),
            Some(Layer::High),
            "10 s da mensurável nova"
        );
        // Descida pelo mesmo caminho: mensurável abaixo em 1_000,
        // PeerStats em 7_001 sem tick prévio -- expirada, sem descida;
        // retomada só com mensurável nova (+2 s).
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(twcc_step(&mut s, 8_000, true, 0), None, "borda");
        assert_eq!(twcc_step(&mut s, 8_000, true, 1_000), None, "janela abre");
        assert_eq!(
            s.on_peer_stats_feedback(Some(0.0), 7_001),
            None,
            "feedback após >5 s sem tick não completa a descida"
        );
        assert_eq!(s.last_estimate_kbps, None, "estimativa expirada invalidada");
        assert_eq!(s.below_since, None, "janela de queda zerada");
        for t in (8_001..=27_001).step_by(1_000) {
            assert_eq!(stats_step(&mut s, Some(0.0), t), None, "feedback em {t}");
            assert_eq!(s.effective(), Layer::High);
        }
        assert_eq!(twcc_step(&mut s, 8_000, true, 28_001), None, "nova janela");
        assert_eq!(stats_step(&mut s, Some(0.0), 29_001), None);
        assert_eq!(
            stats_step(&mut s, Some(0.0), 30_001),
            Some(Layer::Low),
            "2 s da mensurável nova"
        );
    }

    /// Isolamento por peer na expiração: o stall >5 s de um peer
    /// invalida só a evidência DELE; o outro completa sua própria
    /// janela (descida em 2 s) no meio do stall alheio, e cada um
    /// retoma/promove só no seu relógio de mensuráveis. O alvo BWE
    /// dual é o mesmo (0, 125% da alta) nos dois, em qualquer camada.
    #[test]
    fn layer_expiration_and_resume_are_isolated_per_peer() {
        let mut stalled = selector_on(Layer::Low, both_rates());
        assert_eq!(twcc_step(&mut stalled, 12_000, true, 0), None, "borda A");
        assert_eq!(
            twcc_step(&mut stalled, 12_000, true, 1_000),
            None,
            "janela A abre"
        );
        let mut healthy = selector_on(Layer::High, both_rates());
        assert_eq!(twcc_step(&mut healthy, 8_000, true, 0), None, "borda B");
        assert_eq!(
            twcc_step(&mut healthy, 8_000, true, 1_000),
            None,
            "janela B abre"
        );
        // B recebe feedback e desce na sua janela de 2 s enquanto A
        // está em stall (nenhum evento em A entre 1_000 e 11_001).
        assert_eq!(stats_step(&mut healthy, Some(0.0), 2_000), None);
        assert_eq!(
            stats_step(&mut healthy, Some(0.0), 3_000),
            Some(Layer::Low),
            "B desce isolado"
        );
        assert!(
            healthy.admit(Layer::Low, 0, true, 3_000),
            "commit B na baixa"
        );
        assert_eq!(
            stalled.last_estimate_kbps,
            Some(12_000),
            "stall de A intacto: eventos de B não tocam A"
        );
        // O PeerStats atrasado de A invalida só A.
        assert_eq!(stalled.on_peer_stats_feedback(Some(0.0), 11_001), None);
        assert_eq!(stalled.last_estimate_kbps, None, "só A expirou");
        assert_eq!(healthy.effective(), Layer::Low, "B segue na baixa");
        assert_eq!(stalled.effective(), Layer::Low, "A não promoveu no stall");
        assert_eq!(stalled.bwe_range(), Some((0, 11_250)));
        assert_eq!(healthy.bwe_range(), Some((0, 11_250)));
        // A retoma com mensurável nova e promove 10 s depois dela;
        // B, sem mensuráveis novas, permanece na baixa.
        assert_eq!(twcc_step(&mut stalled, 12_000, true, 12_001), None);
        for t in (13_001..22_001).step_by(1_000) {
            assert_eq!(
                stats_step(&mut stalled, Some(0.0), t),
                None,
                "feedback em {t}"
            );
        }
        assert_eq!(
            stats_step(&mut stalled, Some(0.0), 22_001),
            Some(Layer::High),
            "A promove no seu relógio"
        );
        assert_eq!(healthy.effective(), Layer::Low, "B não é promovido junto");
    }

    /// Preset, REMB, borda `can_probe: true` e RTT/`bwe_tx` retidos nunca
    /// são estimativa medida: feedback recente sem uma mensurável TWCC
    /// prévia não abre janela nenhuma. E `can_probe: false` invalida na
    /// hora mesmo com feedback depois -- reconexão exige borda + nova
    /// mensurável, e só então o feedback sustenta a janela.
    #[test]
    fn layer_feedback_without_measured_estimate_never_promotes() {
        // Só a borda (estimativa retida/inicial do str0m) + feedback:
        // nenhuma amostra medida, nenhuma promoção.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(twcc_step(&mut s, 99_999, true, 0), None, "borda");
        for t in (1_000..=20_000).step_by(1_000) {
            assert_eq!(stats_step(&mut s, Some(0.0), t), None, "feedback em {t}");
            assert_eq!(s.effective(), Layer::Low);
        }
        // Só REMB alto + feedback: o receptor acha que há folga, mas
        // sondagem local alguma foi provada.
        fn remb(kbps: u64) -> BweKind {
            BweKind::Remb {
                estimate: Bitrate::kbps(kbps),
                mid: Mid::from("0"),
            }
        }
        let mut s = selector_on(Layer::Low, both_rates());
        for t in (0..=20_000).step_by(2_000) {
            assert_eq!(bwe_step(&mut s, &remb(99_999), t), None, "REMB em {t}");
            assert_eq!(stats_step(&mut s, Some(0.0), t), None, "feedback em {t}");
            assert_eq!(s.effective(), Layer::Low);
        }
        // Reconexão: can_probe:false zera; feedback com capacidade
        // desligada/inválida não renova; a borda de retorno tampouco.
        // Só a mensurável seguinte abre janela (sustentada por feedback).
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(twcc_step(&mut s, 12_000, true, 0), None, "borda");
        assert_eq!(
            twcc_step(&mut s, 12_000, true, 1_000),
            None,
            "mensurável: janela abre"
        );
        assert_eq!(twcc_step(&mut s, 12_000, false, 2_000), None, "perda");
        assert_eq!(
            stats_step(&mut s, Some(0.0), 3_000),
            None,
            "feedback com probing perdido não renova"
        );
        assert_eq!(
            twcc_step(&mut s, 99_999, true, 4_000),
            None,
            "borda de retorno"
        );
        assert_eq!(
            stats_step(&mut s, Some(0.0), 5_000),
            None,
            "borda não é mensurável: feedback não cria amostra"
        );
        assert_eq!(twcc_step(&mut s, 12_000, true, 6_000), None, "nova janela");
        for t in (7_000..16_000).step_by(1_000) {
            assert_eq!(stats_step(&mut s, Some(0.0), t), None, "feedback em {t}");
        }
        assert_eq!(
            stats_step(&mut s, Some(0.0), 16_000),
            Some(Layer::High),
            "10 s da mensurável pós-reconexão"
        );
    }

    /// A evidência em si é apenas `egress_loss_fraction`: `bwe_tx`
    /// (estimativa retida -- o preset antes de qualquer feedback) e o
    /// RTT retido com `loss = None` NÃO demonstram feedback; `loss`
    /// presente, inclusive exatamente 0.0, demonstra (pacotes enviados
    /// na última janela de 1 s foram reportados).
    #[test]
    fn peer_stats_feedback_evidence_is_loss_presence_only() {
        fn stats(loss: Option<f32>) -> str0m::stats::PeerStats {
            str0m::stats::PeerStats {
                peer_bytes_rx: 0,
                peer_bytes_tx: 0,
                bytes_rx: 0,
                bytes_tx: 0,
                timestamp: Instant::now(),
                bwe_tx: Some(Bitrate::kbps(99_999)),
                egress_loss_fraction: loss,
                ingress_loss_fraction: None,
                rtt: Some(Duration::from_millis(12)),
                selected_candidate_pair: None,
            }
        }
        assert!(
            !peer_stats_shows_recent_feedback(&stats(None)),
            "bwe_tx/RTT retidos sem loss presente não são evidência"
        );
        assert!(
            peer_stats_shows_recent_feedback(&stats(Some(0.0))),
            "zero perda com feedback reportado é evidência"
        );
        assert!(
            peer_stats_shows_recent_feedback(&stats(Some(0.5))),
            "perda reportada também é evidência de feedback"
        );
    }

    /// Achado R2-1 (média): o desejado é ESTÁVEL -- 125% da alta
    /// sempre que as duas camadas estão codificadas, independente de
    /// `current`/`pending` -- e o piso é sempre zero. Nenhuma
    /// transição (descida pendente, commit na baixa, volta) eleva
    /// `desired`: o `handle_timeout` do str0m consome o aumento
    /// (`prev_desired.replace`) antes dos gates de pending/causa/
    /// fase-inicial, então a subida única na descida morria ali ou
    /// disparava rajada no congestionamento. Sem borda, não há
    /// `maybe_allocation` a consumir nem piso proporcional: a
    /// descoberta de folga é do controlador nativo (inicial/
    /// exponencial, ALR periódico, stagnant), não de um gatilho
    /// nosso em `begin_switch`.
    #[test]
    fn layer_bwe_range_stable_desired_no_rise_on_switch_and_no_floor() {
        let mut s = selector_on(Layer::High, both_rates());
        let mut seen = vec![s.bwe_range()];
        assert_eq!(s.begin_switch(Layer::Low), Some(Layer::Low));
        seen.push(s.bwe_range());
        assert!(s.admit(Layer::Low, 0, true, 0), "commit na baixa");
        seen.push(s.bwe_range());
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        seen.push(s.bwe_range());
        assert!(s.admit(Layer::High, 0, true, 0), "commit na alta");
        seen.push(s.bwe_range());
        assert_eq!(s.begin_switch(Layer::Low), Some(Layer::Low));
        seen.push(s.bwe_range());
        assert!(s.admit(Layer::Low, 0, true, 0));
        seen.push(s.bwe_range());
        assert!(
            seen.iter().all(|r| *r == Some((0, 11_250))),
            "dual: (0, 125% da alta) idêntico em alta, pendente, \
             baixa e volta -- nenhum aumento de desejado, nenhum \
             piso proporcional: {seen:?}"
        );
        // Sessão de camada única: objetivo só da camada disponível
        // (nada acima para descobrir; nada de 125% em High-only).
        let high_only = LayerRates {
            high_kbps: Some(9_000),
            low_kbps: None,
        };
        assert_eq!(
            selector_on(Layer::High, high_only).bwe_range(),
            Some((0, 9_000))
        );
        let low_only = LayerRates {
            high_kbps: None,
            low_kbps: Some(2_500),
        };
        assert_eq!(
            selector_on(Layer::Low, low_only).bwe_range(),
            Some((0, 2_500))
        );
        assert_eq!(LayerSelector::new(LayerRates::default()).bwe_range(), None);
        // Arredonda para cima: 9_001 kbps x 125% = 11_251,25 -> 11_252,
        // na alta também (o alvo não depende da camada em uso).
        let odd = LayerRates {
            high_kbps: Some(9_001),
            low_kbps: Some(2_500),
        };
        assert_eq!(selector_on(Layer::Low, odd).bwe_range(), Some((0, 11_252)));
        assert_eq!(selector_on(Layer::High, odd).bwe_range(), Some((0, 11_252)));
        // O alvo só muda quando as CAMADAS CODIFICADAS mudam: dual ->
        // só-baixa (fallback) -> dual de novo. Nunca por switch.
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(s.set_rates(low_only), Some(Layer::Low));
        assert_eq!(s.bwe_range(), Some((0, 2_500)), "só-baixa codificada");
        assert_eq!(s.set_rates(both_rates()), None);
        assert_eq!(
            s.bwe_range(),
            Some((0, 11_250)),
            "dual codificado de novo: alvo estável volta"
        );
    }

    #[test]
    fn layer_effective_kbps_prefers_encoded_layers_over_preset() {
        // Fallback de software: sessão 1080p60 (preset 9_000) só-baixa
        // de 2_500 -- o BWE inicial nunca parte do preset.
        let low_only = LayerRates {
            high_kbps: None,
            low_kbps: Some(2_500),
        };
        assert_eq!(low_only.effective_kbps(9_000), 2_500);
        assert_eq!(both_rates().effective_kbps(9_000), 9_000);
        let high_only = LayerRates {
            high_kbps: Some(9_000),
            low_kbps: None,
        };
        assert_eq!(high_only.effective_kbps(2_500), 9_000);
        assert_eq!(LayerRates::default().effective_kbps(9_000), 9_000);
        assert_eq!(LayerRates::default().effective_kbps(0), 1, "nunca zero");
    }

    #[test]
    fn host_bwe_initial_bitrate_uses_effective_low_in_software_fallback() {
        // Sobre um `RtcConfig` real (o que `accept_offer` constrói):
        // sessão só-baixa de software parte de 2_500 kbps, nunca dos
        // 9_000 do preset 1080p60.
        let low_only = LayerRates {
            high_kbps: None,
            low_kbps: Some(2_500),
        };
        assert_eq!(
            host_rtc_config(low_only.effective_kbps(9_000)).bwe_initial_bitrate(),
            Some(Bitrate::kbps(2_500))
        );
        assert_eq!(
            host_rtc_config(both_rates().effective_kbps(9_000)).bwe_initial_bitrate(),
            Some(Bitrate::kbps(9_000))
        );
    }

    #[test]
    fn layer_single_layer_sessions_never_switch() {
        let high_only = LayerRates {
            high_kbps: Some(9_000),
            low_kbps: None,
        };
        let mut s = selector_on(Layer::High, high_only);
        assert_eq!(measurable(&mut s, 10, 0), None);
        assert_eq!(measurable(&mut s, 10, 100_000), None);
        assert_eq!(s.effective(), Layer::High);
        let low_only = LayerRates {
            high_kbps: None,
            low_kbps: Some(2_500),
        };
        let mut s = selector_on(Layer::Low, low_only);
        assert_eq!(measurable(&mut s, 999_999, 0), None);
        assert_eq!(measurable(&mut s, 999_999, 100_000), None);
        assert_eq!(s.effective(), Layer::Low);
    }

    #[test]
    fn layer_switch_completes_only_at_decodable_target_au() {
        let mut s = LayerSelector::new(both_rates()); // pending High
        assert!(!s.admit(Layer::Low, 0, true, 0));
        assert!(
            !s.admit(Layer::High, 0, false, 0),
            "P-frame / keyframe sem SPS"
        );
        assert!(s.admit(Layer::High, 0, true, 0), "IDR+SPS+PPS completa");
        assert_eq!(s.current(), Layer::High);
        assert!(
            !s.admit(Layer::Low, 0, true, 0),
            "outra camada nunca intercala"
        );
        assert!(s.admit(Layer::High, 0, false, 0));
        assert_eq!(s.begin_switch(Layer::Low), Some(Layer::Low));
        assert!(!s.admit(Layer::High, 0, true, 0), "cauda da camada antiga");
        assert!(
            !s.admit(Layer::Low, 0, false, 0),
            "P-frame da baixa não troca"
        );
        assert!(s.admit(Layer::Low, 0, true, 0));
        assert_eq!(s.current(), Layer::Low);
    }

    /// R1 (envio): com promoção pendente (baixa atual, troca para
    /// a alta começada), a baixa CONTINUA sendo entregue -- P-
    /// frames e IDR da cadeia atual -- até o AU decodificável da
    /// alta efetivamente entrar; P-frames da alta seguem barrados
    /// até lá. Após a transição a baixa superada é descartada
    /// (nem decodificável) e a alta flui assentada: nenhuma
    /// mistura de camadas é admitida. A descida pendente segue
    /// sem continuação (asserções originais acima intactas).
    #[test]
    fn pending_promotion_keeps_low_flowing_until_decodable_high_then_drops_low() {
        let mut s = selector_on_producer(Layer::Low, 7);
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        // Baixa atual durante a espera pelo IDR da alta.
        assert!(s.admit(Layer::Low, 7, false, 10), "P da baixa continua");
        assert!(s.admit(Layer::Low, 7, true, 20), "IDR da baixa continua");
        assert_eq!(s.current(), Layer::Low, "baixa não completa a promoção");
        assert_eq!(s.pending, Some(Layer::High));
        // Produtor novo na baixa: P barrado, decodificável reabre e
        // passa a ser o produtor decodificado (P seguintes passam).
        assert!(!s.admit(Layer::Low, 8, false, 30), "P de produtor novo");
        assert!(s.admit(Layer::Low, 8, true, 40), "decodificável reabre");
        assert!(s.admit(Layer::Low, 8, false, 50), "produtor novo rastreado");
        // Alta só entra no decodificável do produtor pendente.
        assert!(!s.admit(Layer::High, 9, false, 60), "P da alta barrado");
        assert!(s.admit(Layer::High, 9, true, 70), "IDR+SPS+PPS completa");
        assert_eq!(s.current(), Layer::High);
        assert_eq!(s.pending, None);
        // Transição feita: baixa superada nunca mais entra.
        assert!(
            !s.admit(Layer::Low, 8, true, 80),
            "baixa superada descartada"
        );
        assert!(!s.admit(Layer::Low, 8, false, 90));
        assert!(s.admit(Layer::High, 9, false, 100), "alta assentada flui");
    }

    fn au_bytes(tag: u8, decodable: bool) -> Arc<[u8]> {
        let mut v = vec![0, 0, 0, 1, 0x41, tag];
        if decodable {
            v = vec![
                0, 0, 0, 1, 0x67, 0x64, 0x0c, 0x2a, 0xaa, // SPS
                0, 0, 0, 1, 0x68, 0x01, // PPS
                0, 0, 0, 1, 0x65, tag, // IDR
            ];
        }
        Arc::from(v)
    }

    fn fake_peer(
        hub: &Hub,
        id: u64,
        sel: LayerSelector,
        connected: bool,
        bwe_kbps: Option<u32>,
    ) -> (
        Receiver<Msg>,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
        Arc<Mutex<PeerInfo>>,
    ) {
        let (tx, rx) = channel();
        let info = Arc::new(Mutex::new(PeerInfo {
            id,
            connected,
            bwe_kbps,
            layer: Some(sel.effective().name().into()),
            ..Default::default()
        }));
        let queued_video = Arc::new(AtomicUsize::new(0));
        let needs_kf = Arc::new(AtomicBool::new(false));
        hub.peers.lock().unwrap().push(Peer {
            tx,
            info: info.clone(),
            queued_video: queued_video.clone(),
            needs_kf: needs_kf.clone(),
            closed: Arc::new(AtomicBool::new(false)),
            layer_sel: Arc::new(Mutex::new(sel)),
            webcam_sel: Arc::new(Mutex::new(LayerSelector::new(LayerRates::default()))),
            has_webcam_mid: true,
            queued_webcam: Arc::new(AtomicUsize::new(0)),
            needs_kf_webcam: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
        });
        hub.peer_count
            .store(hub.peers.lock().unwrap().len(), Relaxed);
        (rx, queued_video, needs_kf, info)
    }

    #[test]
    fn returning_viewer_replaces_only_its_own_silent_ghost() {
        let hub = Hub::new(4000, 0, 2, Arc::new(|| {}));
        let join = |id, name: &str, silent_secs| {
            let sel = LayerSelector::new(LayerRates::default());
            let (rx, _, _, info) = fake_peer(&hub, id, sel, true, None);
            let mut info = info.lock().unwrap();
            info.name = name.into();
            info.last_rx = Instant::now().checked_sub(Duration::from_secs(silent_secs));
            rx
        };
        let names = || {
            let mut n: Vec<_> = hub.peers().into_iter().map(|p| p.name).collect();
            n.sort();
            n
        };
        let ana = join(1, "Ana", 10);
        hub.drop_silent_namesake("Ana");
        assert_eq!(names(), ["Ana"], "sobra vaga: ninguém sai");
        let _bia = join(2, "Bia", 0);
        hub.drop_silent_namesake("Rui");
        hub.drop_silent_namesake("Bia");
        assert_eq!(
            names(),
            ["Ana", "Bia"],
            "outro nome ou conexão viva não sai"
        );
        hub.drop_silent_namesake("ana");
        assert_eq!(names(), ["Bia"]);
        assert!(matches!(ana.try_recv(), Ok(Msg::Close)));
        assert_eq!(hub.peer_count.load(Relaxed), 1);
    }

    /// Unregistered peer for insertion tests (mirrors the Peer
    /// `accept_offer` builds before `insert_peer_reserved`).
    fn bare_peer(id: u64, sel: LayerSelector) -> (Peer, Receiver<Msg>, Arc<Mutex<PeerInfo>>) {
        let (tx, rx) = channel();
        let info = Arc::new(Mutex::new(PeerInfo {
            id,
            layer: Some(sel.effective().name().into()),
            ..Default::default()
        }));
        (
            Peer {
                tx,
                info: info.clone(),
                queued_video: Arc::new(AtomicUsize::new(0)),
                needs_kf: Arc::new(AtomicBool::new(false)),
                closed: Arc::new(AtomicBool::new(false)),
                layer_sel: Arc::new(Mutex::new(sel)),
                webcam_sel: Arc::new(Mutex::new(LayerSelector::new(LayerRates::default()))),
                has_webcam_mid: true,
                queued_webcam: Arc::new(AtomicUsize::new(0)),
                needs_kf_webcam: Arc::new(AtomicBool::new(false)),
                started: Instant::now(),
            },
            rx,
            info,
        )
    }

    fn accounted(hub: &Hub) -> u32 {
        hub.budget_snapshot().1
    }

    /// Drive a registered peer's selector to TWCC-ready (10 s at
    /// >=125% of high) on the real measurable path.
    fn make_promotion_ready(hub: &Hub, idx: usize) {
        let sel_arc = hub.peers.lock().unwrap()[idx].layer_sel.clone();
        let mut sel = sel_arc.lock().unwrap();
        assert_eq!(measurable(&mut sel, 12_000, 0), None);
        assert_eq!(measurable(&mut sel, 12_000, 5_000), None);
        assert_eq!(measurable(&mut sel, 12_000, 10_000), Some(Layer::High));
        assert!(sel.promotion_ready, "prova TWCC completa");
        assert_eq!(
            sel.effective(),
            Layer::Low,
            "prova não começa a troca sozinha"
        );
    }

    fn drain_video(rx: &Receiver<Msg>) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Msg::Video(data, ..) = msg {
                out.push(data.to_vec());
            }
        }
        out
    }

    #[test]
    fn hub_routes_each_layer_to_its_peer_isolated() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let (rx_hi, q_hi, _, _) =
            fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let (rx_lo, q_lo, _, _) =
            fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        let hi_p = au_bytes(1, false);
        let lo_p = au_bytes(2, false);
        hub.send_video_layer(hi_p.clone(), 100, false, Layer::High, 0);
        hub.send_video_layer(lo_p.clone(), 100, false, Layer::Low, 0);
        assert_eq!(drain_video(&rx_hi), vec![hi_p.to_vec()], "alta só para um");
        assert_eq!(
            drain_video(&rx_lo),
            vec![lo_p.to_vec()],
            "baixa só para outro"
        );
        // Peer da baixa sobe: só o AU decodificável da alta o alcança.
        q_lo.store(0, Relaxed);
        q_hi.store(0, Relaxed);
        {
            let peers = hub.peers.lock().unwrap();
            assert_eq!(
                peers[1].layer_sel.lock().unwrap().begin_switch(Layer::High),
                Some(Layer::High)
            );
        }
        let hi_p2 = au_bytes(3, false);
        // IDR sem SPS/PPS: keyframe, mas não decodificável para troca.
        let hi_idr_bare: Arc<[u8]> = Arc::from([0, 0, 0, 1, 0x65, 4].as_slice());
        let hi_dec = au_bytes(5, true);
        hub.send_video_layer(hi_p2.clone(), 200, false, Layer::High, 0);
        q_hi.store(0, Relaxed); // consumo simulado (thread do peer drenaria)
        hub.send_video_layer(hi_idr_bare.clone(), 200, true, Layer::High, 0);
        q_hi.store(0, Relaxed);
        hub.send_video_layer(hi_dec.clone(), 200, true, Layer::High, 0);
        assert_eq!(
            drain_video(&rx_hi),
            vec![hi_p2.to_vec(), hi_idr_bare.to_vec(), hi_dec.to_vec()],
            "peer da alta recebe tudo da alta"
        );
        assert_eq!(
            drain_video(&rx_lo),
            vec![hi_dec.to_vec()],
            "peer que sobe recebe só o AU decodificável alvo (sem intercalar)"
        );
        let info_lo = hub.peers().into_iter().nth(1).unwrap();
        assert_eq!(info_lo.layer.as_deref(), Some("alta"));
    }

    #[test]
    fn hub_saturated_peer_sheds_alone_others_continue() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let (rx_a, q_a, kf_a, _) =
            fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let (rx_b, q_b, _, _) =
            fake_peer(&hub, 2, selector_on(Layer::High, both_rates()), true, None);
        q_a.store(MAX_QUEUED_VIDEO, Relaxed); // A congestionado/parado
        let p1 = au_bytes(11, false);
        hub.send_video_layer(p1.clone(), 300, false, Layer::High, 0);
        assert!(
            drain_video(&rx_a).is_empty(),
            "A cheio: inter-frame descartado"
        );
        assert!(kf_a.load(Relaxed), "A marca a própria necessidade de IDR");
        assert_eq!(
            drain_video(&rx_b),
            vec![p1.to_vec()],
            "B continua recebendo"
        );
        // Keyframe também é barrado pela fila cheia, em qualquer
        // quantidade: IDRs repetidos sob congestionamento não
        // acumulam além do teto, e A marca a própria reaquisição.
        // B (saudável) segue recebendo cada um.
        for tag in [12u8, 13, 14] {
            kf_a.store(false, Relaxed);
            q_b.store(0, Relaxed);
            let dec = au_bytes(tag, true);
            hub.send_video_layer(dec.clone(), 400, true, Layer::High, 0);
            assert!(
                drain_video(&rx_a).is_empty(),
                "A cheio: IDR {tag} descartado pelo limite local"
            );
            assert!(
                kf_a.load(Relaxed),
                "IDR {tag} descartado marca reaquisição de A"
            );
            assert_eq!(
                drain_video(&rx_b),
                vec![dec.to_vec()],
                "B saudável recebe o IDR {tag}"
            );
        }
        assert_eq!(
            q_a.load(Relaxed),
            MAX_QUEUED_VIDEO,
            "nenhum IDR congestionado entrou na fila de A"
        );
        // Retomada do peer: liberada a fila, o próximo AU
        // decodificável volta a chegar para A (e para B).
        q_a.store(0, Relaxed);
        q_b.store(0, Relaxed);
        let dec = au_bytes(15, true);
        hub.send_video_layer(dec.clone(), 500, true, Layer::High, 0);
        assert_eq!(drain_video(&rx_a), vec![dec.to_vec()], "A retomado");
        assert_eq!(drain_video(&rx_b), vec![dec.to_vec()]);
    }

    /// Overflow da fila local perde UM AU da cadeia do peer: os
    /// AUs já enfileirados são preservados em ordem, mas nenhum AU
    /// novo entra para esse peer -- nem P-frame com espaço liberado,
    /// nem IDR headerless, nem depois de um decodificável também
    /// derrubado pela fila cheia -- até um AU decodificável entrar
    /// de fato. O peer saudável não é afetado (isolamento).
    #[test]
    fn hub_queue_overflow_gates_peer_until_next_decodable_au() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let (rx_a, q_a, kf_a, _) =
            fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let (rx_b, q_b, kf_b, _) =
            fake_peer(&hub, 2, selector_on(Layer::High, both_rates()), true, None);
        let awaiting_a = |hub: &Hub| {
            hub.peers.lock().unwrap()[0]
                .layer_sel
                .lock()
                .unwrap()
                .awaiting_decodable
        };
        // A acumula p1/p2 na fila (teto); B consome a cada envio.
        let p1 = au_bytes(41, false);
        let p2 = au_bytes(42, false);
        hub.send_video_layer(p1.clone(), 100, false, Layer::High, 0);
        assert_eq!(drain_video(&rx_b), vec![p1.to_vec()]);
        q_b.store(0, Relaxed);
        hub.send_video_layer(p2.clone(), 100, false, Layer::High, 0);
        assert_eq!(drain_video(&rx_b), vec![p2.to_vec()]);
        q_b.store(0, Relaxed);
        assert_eq!(q_a.load(Relaxed), MAX_QUEUED_VIDEO);
        assert!(!awaiting_a(&hub));
        // p3 se perde na fila cheia de A: só A perde e arma o gate.
        let p3 = au_bytes(43, false);
        hub.send_video_layer(p3.clone(), 100, false, Layer::High, 0);
        assert_eq!(
            drain_video(&rx_b),
            vec![p3.to_vec()],
            "B saudável recebe p3"
        );
        assert!(!kf_b.load(Relaxed), "B não marca reaquisição");
        q_b.store(0, Relaxed);
        assert!(kf_a.load(Relaxed), "A marca a própria reaquisição");
        assert!(awaiting_a(&hub), "overflow arma o gate de A");
        // Os já enfileirados ficam preservados, em ordem, à frente
        // da perda; o consumo deles libera espaço -- mas não o gate.
        assert_eq!(
            drain_video(&rx_a),
            vec![p1.to_vec(), p2.to_vec()],
            "AUs enfileirados preservados em ordem antes da perda"
        );
        q_a.store(0, Relaxed);
        kf_a.store(false, Relaxed);
        let p4 = au_bytes(44, false);
        hub.send_video_layer(p4.clone(), 200, false, Layer::High, 0);
        assert!(
            drain_video(&rx_a).is_empty(),
            "espaço liberado não admite P posterior à perda"
        );
        assert!(kf_a.load(Relaxed), "P barrado marca reaquisição de A");
        assert_eq!(drain_video(&rx_b), vec![p4.to_vec()], "B continua com p4");
        q_b.store(0, Relaxed);
        // IDR headerless (keyframe sem SPS/PPS) não reabre o gate.
        let bare_idr: Arc<[u8]> = Arc::from([0, 0, 0, 1, 0x65, 45].as_slice());
        hub.send_video_layer(bare_idr.clone(), 200, true, Layer::High, 0);
        assert!(drain_video(&rx_a).is_empty(), "headerless não reabre");
        assert_eq!(drain_video(&rx_b), vec![bare_idr.to_vec()]);
        q_b.store(0, Relaxed);
        assert!(awaiting_a(&hub));
        // Um decodificável derrubado pela fila cheia também não
        // limpa o gate nem é comitado: segue barrando.
        let dec46 = au_bytes(46, true);
        q_a.store(MAX_QUEUED_VIDEO, Relaxed);
        hub.send_video_layer(dec46.clone(), 300, true, Layer::High, 0);
        assert!(
            drain_video(&rx_a).is_empty(),
            "decodificável com fila cheia cai"
        );
        assert_eq!(drain_video(&rx_b), vec![dec46.to_vec()]);
        q_b.store(0, Relaxed);
        assert!(
            awaiting_a(&hub),
            "decodificável descartado não limpa o gate"
        );
        q_a.store(0, Relaxed);
        let p5 = au_bytes(47, false);
        hub.send_video_layer(p5.clone(), 300, false, Layer::High, 0);
        assert!(
            drain_video(&rx_a).is_empty(),
            "P ainda barrado após o descarte"
        );
        assert_eq!(drain_video(&rx_b), vec![p5.to_vec()]);
        q_b.store(0, Relaxed);
        // O próximo decodificável que entra limpa o gate; daí em
        // diante a cadeia de A flui outra vez. B nunca parou.
        let dec48 = au_bytes(48, true);
        hub.send_video_layer(dec48.clone(), 400, true, Layer::High, 0);
        assert_eq!(
            drain_video(&rx_a),
            vec![dec48.to_vec()],
            "decodificável reabre A"
        );
        assert_eq!(drain_video(&rx_b), vec![dec48.to_vec()]);
        q_a.store(0, Relaxed);
        q_b.store(0, Relaxed);
        assert!(!awaiting_a(&hub), "gate limpo no AU enfileirado");
        let p6 = au_bytes(49, false);
        hub.send_video_layer(p6.clone(), 400, false, Layer::High, 0);
        assert_eq!(
            drain_video(&rx_a),
            vec![p6.to_vec()],
            "P volta a fluir para A"
        );
        assert_eq!(drain_video(&rx_b), vec![p6.to_vec()]);
        assert!(!kf_b.load(Relaxed), "B saudável nunca marcou reaquisição");
    }

    /// AU decodificável-alvo descartado pela fila cheia NÃO conclui
    /// a troca: o peer segue pendente (e convocando reaquisição)
    /// até um decodificável-alvo entrar de fato na fila dele; o peer
    /// saudável na camada alvo não é afetado.
    #[test]
    fn hub_decodable_target_dropped_by_full_queue_does_not_complete_switch() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let (rx_a, q_a, kf_a, _) =
            fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let (rx_b, q_b, _, _) =
            fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        {
            let peers = hub.peers.lock().unwrap();
            assert_eq!(
                peers[0].layer_sel.lock().unwrap().begin_switch(Layer::Low),
                Some(Layer::Low)
            );
        }
        q_a.store(MAX_QUEUED_VIDEO, Relaxed);
        for tag in [21u8, 22] {
            let dec = au_bytes(tag, true);
            q_b.store(0, Relaxed);
            hub.send_video_layer(dec.clone(), 600, true, Layer::Low, 0);
            assert!(
                drain_video(&rx_a).is_empty(),
                "alvo decodificável {tag} descartado: fila de A cheia"
            );
            assert!(kf_a.load(Relaxed), "A marca reaquisição");
            assert_eq!(
                drain_video(&rx_b),
                vec![dec.to_vec()],
                "saudável da baixa recebe o IDR {tag} (isolamento)"
            );
            let (current, effective) = {
                let peers = hub.peers.lock().unwrap();
                let sel = peers[0].layer_sel.lock().unwrap();
                (sel.current(), sel.effective())
            };
            assert_eq!(current, Layer::High, "troca não concluída no AU descartado");
            assert_eq!(effective, Layer::Low, "troca segue pendente para a baixa");
            kf_a.store(false, Relaxed);
        }
        // Fila liberada: P da baixa continua barrado (pendente) e o
        // próximo decodificável conclui a troca para A.
        q_a.store(0, Relaxed);
        let p_lo = au_bytes(23, false);
        hub.send_video_layer(p_lo.clone(), 700, false, Layer::Low, 0);
        assert!(
            drain_video(&rx_a).is_empty(),
            "pendente: P da baixa não passa"
        );
        // Nem um IDR de troca headerless: sem SPS/PPS ele não
        // completa a troca nem limpa o gate de overflow armado
        // pelos descartes acima.
        let bare_lo: Arc<[u8]> = Arc::from([0, 0, 0, 1, 0x65, 25].as_slice());
        hub.send_video_layer(bare_lo, 700, true, Layer::Low, 0);
        assert!(
            drain_video(&rx_a).is_empty(),
            "IDR de troca headerless não reabre para A"
        );
        let dec = au_bytes(24, true);
        hub.send_video_layer(dec.clone(), 700, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx_a), vec![dec.to_vec()]);
        let (current, effective) = {
            let peers = hub.peers.lock().unwrap();
            let sel = peers[0].layer_sel.lock().unwrap();
            (sel.current(), sel.effective())
        };
        assert_eq!((current, effective), (Layer::Low, Layer::Low));
    }

    /// Troca de produtor sob a mesma tag (fallback em runtime da
    /// titular alta -> substituta baixa de software): o peer já
    /// aberto na baixa recebe P-frames do substituto antes do IDR;
    /// esses P nunca passam, e só o IDR+SPS/PPS do substituto abre
    /// a nova cadeia. O update de camadas do loop de controle
    /// (~1 s depois) não desfaz o gate armado na entrega.
    #[test]
    fn hub_producer_change_same_tag_gates_substitute_until_decodable() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let (rx_lo, q_lo, kf_lo, _) =
            fake_peer(&hub, 1, selector_on_producer(Layer::Low, 1), true, None);
        let (rx_hi, q_hi, _, _) =
            fake_peer(&hub, 2, selector_on_producer(Layer::High, 2), true, None);
        // Baixa aberta na produtora original (geração 1): flui normal.
        let orig_p = au_bytes(31, false);
        hub.send_video_layer(orig_p.clone(), 100, false, Layer::Low, 1);
        assert_eq!(drain_video(&rx_lo), vec![orig_p.to_vec()]);
        q_lo.store(0, Relaxed);
        // A substituta (geração 3) começa a produzir Low: seus
        // P-frames são barrados antes de qualquer update de camada.
        let sub_p = au_bytes(32, false);
        hub.send_video_layer(sub_p.clone(), 200, false, Layer::Low, 3);
        assert!(
            drain_video(&rx_lo).is_empty(),
            "P do substituto antes do IDR nunca passa para quem já está na baixa"
        );
        assert!(kf_lo.load(Relaxed), "descontinuidade marca reaquisição");
        // O loop de controle anuncia a camada única ~1 s depois: o
        // update não desfaz o gate (P seguinte continua barrado) e
        // pede o IDR da baixa exatamente uma vez (dedupe).
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| {
            seen2.lock().unwrap().push(l);
        }));
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        assert_eq!(*seen.lock().unwrap(), vec![Layer::Low]);
        hub.send_video_layer(sub_p.clone(), 300, false, Layer::Low, 3);
        assert!(
            drain_video(&rx_lo).is_empty(),
            "gate sobrevive ao update de camadas até o IDR decodificável"
        );
        let sub_p2 = au_bytes(34, false);
        hub.send_video_layer(sub_p2.clone(), 500, false, Layer::Low, 3);
        assert!(
            drain_video(&rx_lo).is_empty(),
            "P do substituto segue barrado até o IDR dele"
        );
        // IDR+SPS+PPS do substituto: abre a nova cadeia e flui daí em diante.
        let sub_dec = au_bytes(35, true);
        hub.send_video_layer(sub_dec.clone(), 600, true, Layer::Low, 3);
        assert_eq!(
            drain_video(&rx_lo),
            vec![sub_dec.to_vec()],
            "só o decodificável do substituto abre"
        );
        // O peer da alta, pendente para a baixa desde o anúncio, é
        // completado pelo MESMO decodificável do substituto -- e só
        // por ele (nenhum AU de baixa anterior chegou até ele).
        assert_eq!(
            drain_video(&rx_hi),
            vec![sub_dec.to_vec()],
            "peer da alta só recebe o decodificável do substituto"
        );
        q_lo.store(0, Relaxed);
        q_hi.store(0, Relaxed);
        hub.send_video_layer(sub_p2.clone(), 700, false, Layer::Low, 3);
        assert_eq!(
            drain_video(&rx_lo),
            vec![sub_p2.to_vec()],
            "cadeia do substituto aberta: P seguinte flui"
        );
        assert_eq!(drain_video(&rx_hi), vec![sub_p2.to_vec()]);
        // Isolamento: nenhum dos dois volta a ver a alta extinta.
        q_hi.store(0, Relaxed);
        q_lo.store(0, Relaxed);
        let hi_p = au_bytes(36, false);
        hub.send_video_layer(hi_p.clone(), 800, false, Layer::High, 2);
        assert!(drain_video(&rx_hi).is_empty(), "alta extinta não volta");
        let sub_dec2 = au_bytes(37, true);
        hub.send_video_layer(sub_dec2.clone(), 900, true, Layer::Low, 3);
        assert_eq!(
            drain_video(&rx_hi),
            vec![sub_dec2.to_vec()],
            "decodificável do substituto completa a troca do peer da alta"
        );
        assert_eq!(drain_video(&rx_lo), vec![sub_dec2.to_vec()]);
    }

    /// Achado R1-2 (TOCTOU): `accept_offer` monta o seletor com o
    /// snapshot de camadas lido ANTES do STUN/SDP; uma troca de
    /// disponibilidade nesse intervalo não pode deixar o peer novo
    /// pendente numa camada extinta (tela preta). `insert_peer`
    /// snapshot as camadas sob o mesmo lock `peers` que serializa
    /// `set_available_layers`, retratando o peer já na inserção.
    #[test]
    fn hub_insert_peer_snapshots_layers_changed_during_join() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| {
            seen2.lock().unwrap().push(l);
        }));
        // Seletor montado no início do accept_offer (antes do STUN):
        // [High, Low], pendente na alta.
        let (tx, rx) = channel();
        let info = Arc::new(Mutex::new(PeerInfo {
            id: 9,
            layer: Some("alta".into()),
            ..Default::default()
        }));
        let peer = Peer {
            tx,
            info: info.clone(),
            queued_video: Arc::new(AtomicUsize::new(0)),
            needs_kf: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(false)),
            layer_sel: Arc::new(Mutex::new(LayerSelector::new(both_rates()))),
            webcam_sel: Arc::new(Mutex::new(LayerSelector::new(LayerRates::default()))),
            has_webcam_mid: true,
            queued_webcam: Arc::new(AtomicUsize::new(0)),
            needs_kf_webcam: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
        };
        // Durante a negociação, a alta some (fallback para software).
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        assert!(seen.lock().unwrap().is_empty(), "sem peers, nada a pedir");
        // A inserção retargeta na hora: camada efetiva baixa, label
        // publicado, e o retarget devolvido para o IDR da baixa.
        assert_eq!(hub.insert_peer(peer), (Some(Layer::Low), 2_500));
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("baixa"));
        {
            let peers = hub.peers.lock().unwrap();
            assert_eq!(
                peers[0].layer_sel.lock().unwrap().effective(),
                Layer::Low,
                "inserido já na camada existente"
            );
        }
        // Sem tela preta: alta extinta não chega, P da baixa não passa
        // antes do IDR, e o decodificável da baixa abre o fluxo.
        hub.send_video_layer(au_bytes(61, true), 100, true, Layer::High, 0);
        hub.send_video_layer(au_bytes(62, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty());
        let lo_dec = au_bytes(63, true);
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(
            drain_video(&rx),
            vec![lo_dec.to_vec()],
            "peer novo flui na baixa desde a inserção"
        );
    }

    /// Achado R1-3: troca High->Low pendente (cauda da alta já
    /// descartada, cadeia de referência quebrada) e a baixa some
    /// (`set_available_layers` só-alta). O cancelamento NÃO pode
    /// reabrir o fluxo no P-frame seguinte: exige IDR novo da alta
    /// (pedido ao encoder), só um AU decodificável (IDR+SPS/PPS)
    /// reabre, e o label publicado volta a ser "alta" nesse momento
    /// de roteamento -- não antes.
    #[test]
    fn hub_cancelled_switch_recovers_current_only_at_decodable_au() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| {
            seen2.lock().unwrap().push(l);
        }));
        let (rx, q, kf, info) =
            fake_peer(&hub, 1, selector_on_producer(Layer::High, 1), true, None);
        // Troca para a baixa começa: cauda+P da alta são descartados.
        {
            let peers = hub.peers.lock().unwrap();
            assert_eq!(
                peers[0].layer_sel.lock().unwrap().begin_switch(Layer::Low),
                Some(Layer::Low)
            );
        }
        info.lock().unwrap().layer = Some("baixa".into());
        let hi_p = au_bytes(71, false);
        hub.send_video_layer(hi_p.clone(), 100, false, Layer::High, 1);
        assert!(drain_video(&rx).is_empty(), "pendente: cauda da alta cai");
        // A baixa irmã falha sozinha: cancelamento com IDR da alta.
        hub.set_available_layers(&[(Layer::High, 9_000)]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Layer::High],
            "cancelamento deve pedir IDR da camada atual"
        );
        // P-frame da alta (mesma produtora) continua barrado: a
        // referência dele nunca chegou ao decodificador.
        hub.send_video_layer(hi_p.clone(), 200, false, Layer::High, 1);
        assert!(
            drain_video(&rx).is_empty(),
            "P pós-cancelamento sem IDR não pode passar"
        );
        assert!(kf.load(Relaxed), "barreira marca reaquisição");
        // IDR sem SPS/PPS tampouco reabre.
        let bare_idr: Arc<[u8]> = Arc::from([0, 0, 0, 1, 0x65, 72].as_slice());
        hub.send_video_layer(bare_idr, 300, true, Layer::High, 1);
        assert!(drain_video(&rx).is_empty(), "headerless não reabre");
        assert_eq!(
            info.lock().unwrap().layer.as_deref(),
            Some("baixa"),
            "label só muda quando o AU decodificável é roteado"
        );
        // IDR+SPS/PPS da alta: reabre a cadeia e publica "alta".
        q.store(0, Relaxed);
        let hi_dec = au_bytes(73, true);
        hub.send_video_layer(hi_dec.clone(), 400, true, Layer::High, 1);
        assert_eq!(drain_video(&rx), vec![hi_dec.to_vec()]);
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("alta"));
        q.store(0, Relaxed);
        hub.send_video_layer(hi_p.clone(), 500, false, Layer::High, 1);
        assert_eq!(
            drain_video(&rx),
            vec![hi_p.to_vec()],
            "cadeia recuperada: P seguinte flui"
        );
    }

    /// Achado R1-5: dois pedidos de IDR da mesma camada separados por
    /// uma emissão (< 1 s) -- o segundo (de outro peer) NÃO pode ser
    /// engolido por um dedupe do hub antes do `IdrGate`: ele entra
    /// como força pendente no gate e sai 1 s após a emissão anterior,
    /// sem a espera extra do throttle de recuperação reancorado.
    #[test]
    fn hub_forwards_second_idr_request_after_emission_to_idr_gate() {
        use crate::media::encoder::IdrGate;
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let gate: Arc<Mutex<IdrGate>> = Arc::new(Mutex::new(IdrGate::new()));
        let gate_cb = gate.clone();
        hub.set_on_keyframe_layer(Arc::new(move |_layer: Layer| {
            gate_cb.lock().unwrap().request();
        }));
        // Peer A pede em t=0; o encoder emite o IDR em t=40 ms.
        assert!(hub.request_layer_keyframe(Layer::Low));
        {
            let mut g = gate.lock().unwrap();
            assert!(g.poll(0), "primeira força aprovada");
            g.note_emitted(40, true);
        }
        // Peer B pede a mesma camada em t=200 ms: encaminhado ao gate
        // (o dedupe antigo retornava false aqui e o pedido se perdia).
        assert!(
            hub.request_layer_keyframe(Layer::Low),
            "pedido pós-emissão deve alcançar o IdrGate"
        );
        let mut g = gate.lock().unwrap();
        assert!(!g.poll(200), "janela de 1 s da emissão ainda fechada");
        assert!(!g.poll(1_039));
        assert!(
            g.poll(1_040),
            "força pendente do peer B sai 1 s após a emissão em t=40"
        );
    }

    /// Achado R2-3 (baixa): o callback de camada roda sem lock nosso
    /// preso -- nem `on_keyframe_layer` (o temporário no scrutinee
    /// do `if let` antigo em `request_layer_keyframe` vivia até o
    /// fim do bloco, através de `cb(layer)`), nem `layer_sel` nos
    /// pontos de `run_peer` (todos extraídos em `let` antes de
    /// `request_layer`, inclusive closures e condicionais; o grep
    /// por `request_layer(layer_sel.lock` é a trava estrutural
    /// desses). Aqui o callback reentra no hub -- troca o callback
    /// e pede outra camada -- o que deadlockaria com o lock preso.
    /// Em thread com timeout: uma regressão falha este teste em vez
    /// de travar a suíte inteira.
    #[test]
    fn hub_layer_callback_runs_without_hub_locks_held() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let (tx, rx) = channel();
        let weak = Arc::downgrade(&hub);
        let reentered = Arc::new(AtomicBool::new(false));
        let reentered_cb = reentered.clone();
        hub.set_on_keyframe_layer(Arc::new(move |layer| {
            if !reentered_cb.swap(true, Relaxed) {
                let Some(h) = weak.upgrade() else { return };
                h.set_on_keyframe_layer(Arc::new(|_| {}));
                assert!(h.request_layer_keyframe(Layer::High));
            }
            let _ = tx.send(layer);
        }));
        let (done_tx, done_rx) = channel();
        let hub_thread = hub.clone();
        std::thread::spawn(move || {
            let _ = done_tx.send(hub_thread.request_layer_keyframe(Layer::Low));
        });
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "callback reentrante não pode travar no lock do callback"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(Layer::Low),
            "pedido externo chegou ao callback"
        );
    }

    #[test]
    fn hub_single_layer_fallback_forces_sole_output_and_forwards_idr_requests() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| seen2.lock().unwrap().push(l)));
        let (rx, _, _, _) = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        // Runtime fallback: só resta a baixa em software.
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Layer::Low],
            "IDR da camada única"
        );
        // Sem dedupe no hub: todo pedido é encaminhado ao IdrGate do
        // encoder (único ponto de coalescência/limite); repetido e
        // outra camada passam.
        assert!(
            hub.request_layer_keyframe(Layer::Low),
            "repetido encaminhado ao gate"
        );
        assert!(
            hub.request_layer_keyframe(Layer::High),
            "outra camada passa"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Layer::Low, Layer::Low, Layer::High]
        );
        // Saída única: alta decodificável nem chega; baixa só no AU alvo.
        hub.send_video_layer(au_bytes(21, true), 500, true, Layer::High, 0);
        hub.send_video_layer(au_bytes(22, false), 500, false, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty());
        let lo_dec = au_bytes(23, true);
        hub.send_video_layer(lo_dec.clone(), 500, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![lo_dec.to_vec()]);
        hub.send_video_layer(au_bytes(24, true), 600, true, Layer::High, 0);
        assert!(drain_video(&rx).is_empty(), "alta não volta sem o encoder");
    }

    #[test]
    fn hub_high_rate_ignores_slowest_peer_bwe() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let (_rx, _, _, _) = fake_peer(
            &hub,
            1,
            selector_on(Layer::Low, both_rates()),
            true,
            Some(500),
        );
        let (_rx2, _, _, _) = fake_peer(
            &hub,
            2,
            selector_on(Layer::High, both_rates()),
            true,
            Some(9_500),
        );
        assert_eq!(
            hub.target_kbps(),
            9_000,
            "peer lento não derruba a alta global"
        );
        *hub.upload_kbps.lock().unwrap() = 10_000;
        assert_eq!(
            hub.target_kbps(),
            7_000,
            "só o orçamento total de 70% do upload limita (sem dividir por 2)"
        );
    }

    // ---- 1.3: admissão pelo orçamento de 70% ----

    /// Reserva em voo vira registro sem dupla contagem: durante o
    /// STUN/SDP os kbps contam uma vez (reserva); na inserção passam
    /// a contar uma vez (peer registrado). O novo na baixa não muda
    /// camada, taxa contabilizada nem teto do encoder de quem já
    /// está na alta.
    #[test]
    fn admission_reservation_conversion_counts_once_and_keeps_high_peer() {
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {})); // orçamento 11_500 exato
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (_rx_hi, _, _, info_hi) =
            fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        assert_eq!(accounted(&hub), 9_000);
        assert_eq!(hub.target_kbps(), 9_000);
        // Reserva da oferta em voo: baixa (só ela cabe nos 2_500 restantes).
        hub.reservations.lock().unwrap().push(Reservation {
            id: 2,
            layer: Layer::Low,
            kbps: 2_500,
            webcam: None,
            has_screen: true,
        });
        assert_eq!(
            accounted(&hub),
            11_500,
            "reserva conta durante a negociação"
        );
        // Conversão na inserção: reserva sai, peer entra -- total igual.
        let (peer, _rx_lo, info_lo) = bare_peer(2, LayerSelector::new_on(both_rates(), Layer::Low));
        let (retarget, kbps) = hub.insert_peer_reserved(peer, 2).expect("converte");
        assert_eq!(retarget, None);
        assert_eq!(kbps, 2_500);
        assert!(hub.reservations.lock().unwrap().is_empty());
        assert_eq!(accounted(&hub), 11_500, "sem dupla contagem na conversão");
        assert_eq!(hub.peers().len(), 2);
        assert_eq!(info_lo.lock().unwrap().layer.as_deref(), Some("baixa"));
        // Quem já estava na alta: mesma camada, mesma taxa, mesmo teto.
        assert_eq!(info_hi.lock().unwrap().layer.as_deref(), Some("alta"));
        {
            let peers = hub.peers.lock().unwrap();
            let sel = peers[0].layer_sel.lock().unwrap();
            assert_eq!(sel.current(), Layer::High);
            assert_eq!(sel.accounted_kbps(), 9_000);
        }
        assert_eq!(hub.target_kbps(), 9_000, "novo na baixa não reduz a alta");
        assert_eq!(hub.budget_snapshot(), (11_500, 11_500));
    }

    /// Revalidação na inserção: o upload cai durante o STUN/SDP e a
    /// menor camada não cabe mais -- inserção recusada, reserva
    /// liberada, peer existente intacto (rollback completo).
    #[test]
    fn insert_revalidates_upload_drop_and_releases_reservation() {
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        hub.reservations.lock().unwrap().push(Reservation {
            id: 2,
            layer: Layer::Low,
            kbps: 2_500,
            webcam: None,
            has_screen: true,
        });
        assert_eq!(accounted(&hub), 11_500);
        // Upload medido cai para 10 Mbps (orçamento 7_000 < 9_000 + 2_500).
        *hub.upload_kbps.lock().unwrap() = 10_000;
        let (peer, _rx, _info) = bare_peer(2, LayerSelector::new_on(both_rates(), Layer::Low));
        let err = hub.insert_peer_reserved(peer, 2).unwrap_err();
        assert!(err.contains("não comporta"), "{err}");
        assert_eq!(hub.peers().len(), 1, "inserção recusada não registra");
        assert!(
            hub.reservations.lock().unwrap().is_empty(),
            "reserva liberada"
        );
        assert_eq!(accounted(&hub), 9_000, "saldo do peer da alta intacto");
    }

    /// Inserção sem reserva (caminho que `accept_offer` nunca toma):
    /// recusada sem registrar -- `peer_count`, peers e kbps
    /// contabilizados ficam exatamente como estavam.
    #[test]
    fn insert_peer_reserved_without_reservation_refuses_and_counts_nothing() {
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        assert_eq!(hub.len(), 1);
        assert_eq!(accounted(&hub), 9_000);
        let (peer, _rx, _info) = bare_peer(99, LayerSelector::new_on(both_rates(), Layer::Low));
        let err = hub.insert_peer_reserved(peer, 99).unwrap_err();
        assert!(err.contains("reserva"), "{err}");
        assert_eq!(hub.peers().len(), 1, "inserção sem reserva não registra");
        assert_eq!(hub.len(), 1, "peer_count inalterado");
        assert_eq!(accounted(&hub), 9_000, "orçamento inalterado");
        assert!(hub.reservations.lock().unwrap().is_empty());
    }

    /// Fallback durante o SDP: a alta some entre a reserva e a
    /// inserção; o peer entra na única camada existente (baixa de
    /// software), com retarget para o IDR dela, e só o decodificável
    /// da baixa abre o fluxo. Upload aqui é desconhecido além disso.
    #[test]
    fn insert_revalidates_fallback_during_negotiation() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        hub.reservations.lock().unwrap().push(Reservation {
            id: 3,
            layer: Layer::High,
            kbps: 9_000,
            webcam: None,
            has_screen: true,
        });
        hub.set_available_layers(&[(Layer::Low, 2_500)]); // runtime fallback no meio
        let (peer, rx, info) = bare_peer(3, LayerSelector::new_on(both_rates(), Layer::High));
        let (retarget, kbps) = hub.insert_peer_reserved(peer, 3).expect("entra na baixa");
        assert_eq!(retarget, Some(Layer::Low));
        assert_eq!(kbps, 2_500);
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("baixa"));
        assert_eq!(accounted(&hub), 2_500);
        hub.send_video_layer(au_bytes(81, true), 100, true, Layer::High, 0);
        hub.send_video_layer(au_bytes(82, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty());
        let lo_dec = au_bytes(83, true);
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![lo_dec.to_vec()]);
    }

    /// R1-1 no caminho real: peer reservado na alta (registrado na
    /// coorte da alta na reserva), fallback para só-baixa durante o
    /// STUN/SDP e inserção retratada para a baixa. A thread ainda não
    /// rodou: a migração na inserção tem de deixar o peer só
    /// bloqueável pela coorte da BAIXA (mate pela baixa que ainda
    /// conecta), nunca pela alta -- e seu primeiro pedido dispara
    /// a coorte da camada final.
    #[test]
    fn insertion_after_sdp_fallback_coalesces_on_final_low_layer() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        hub.initial_admitted(3, Layer::High); // reserva da vaga, camada reservada
        hub.initial_admitted(6, Layer::High); // outro ingressante, ainda na alta
        hub.reservations.lock().unwrap().push(Reservation {
            id: 3,
            layer: Layer::High,
            kbps: 9_000,
            webcam: None,
            has_screen: true,
        });
        // Runtime fallback no meio do SDP: só a baixa de software resta.
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        let (peer, _rx, _info) = bare_peer(3, LayerSelector::new_on(both_rates(), Layer::High));
        let (retarget, kbps) = hub.insert_peer_reserved(peer, 3).expect("entra na baixa");
        assert_eq!(kbps, 2_500);
        // A reserva foi reprecificada para a preferida no fallback,
        // então a camada final já é a reservada corrente; o retarget
        // de seletor continua visível quando ela diverge da reserva.
        let _ = retarget;
        // Mate pela baixa ainda conectando bloqueia a coorte da baixa;
        // o ingressante pela alta (6), não.
        hub.initial_admitted(4, Layer::Low);
        assert_eq!(hub.initial_request(3, Layer::Low), Initial::Pending);
        hub.initial_gone(4);
        assert_eq!(
            hub.initial_request(3, Layer::Low),
            Initial::Fire,
            "primeiro pedido coalesce na camada final (baixa), sem esperar a alta"
        );
        assert_eq!(hub.initial_request(3, Layer::Low), Initial::Done);
    }

    /// Regressão (bloqueador 3): com o gate de mídia fechado a oferta
    /// é recusada na reserva; uma oferta que reservou e terminou
    /// depois de `close_all` (que limpa as reservas sob o mesmo lock)
    /// nunca registra peer vivo; gate fechado na inserção também
    /// recusa — admissão e fechamento serializam no lock de peers.
    #[test]
    fn closed_gate_and_close_all_never_leave_peer_alive_from_inflight_offer() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        hub.set_media_gate(Arc::new(AtomicBool::new(false)));
        let err = hub
            .accept_offer("not-json", "Convidado", OfferRoute::LanHttp)
            .unwrap_err();
        assert!(err.to_string().contains("admitida"), "{err}");
        assert!(hub.reservations.lock().unwrap().is_empty());
        assert!(hub.peers().is_empty());
        // Gate reabre: reserva em voo e `close_all` no meio — a
        // inserção tardia encontra a reserva limpa e é recusada.
        hub.set_media_gate(Arc::new(AtomicBool::new(true)));
        hub.reservations.lock().unwrap().push(Reservation {
            id: 7,
            layer: Layer::High,
            kbps: 9_000,
            webcam: None,
            has_screen: true,
        });
        hub.close_all();
        assert!(
            hub.reservations.lock().unwrap().is_empty(),
            "close limpa reservas"
        );
        let (peer, _rx, _info) = bare_peer(7, LayerSelector::new_on(both_rates(), Layer::High));
        let err = hub.insert_peer_reserved(peer, 7).unwrap_err();
        assert!(err.contains("reserva"), "{err}");
        assert!(hub.peers().is_empty(), "nenhum peer vivo após o close");
        // Reserva nova com o gate fechado na inserção: recusada também.
        hub.reservations.lock().unwrap().push(Reservation {
            id: 8,
            layer: Layer::High,
            kbps: 9_000,
            webcam: None,
            has_screen: true,
        });
        hub.set_media_gate(Arc::new(AtomicBool::new(false)));
        let (peer, _rx, _info) = bare_peer(8, LayerSelector::new_on(both_rates(), Layer::High));
        let err = hub.insert_peer_reserved(peer, 8).unwrap_err();
        assert!(err.contains("admitida"), "{err}");
        assert!(hub.peers().is_empty());
    }

    /// Gate fechado no caminho de envio: peer ativo não recebe AU nem
    /// áudio enquanto a concessão não vale; `close_all` marca o peer
    /// fechado ANTES do `Msg::Close` para o loop descartar o que já
    /// estava enfileirado à frente dele, em vez de emitir a fila.
    #[test]
    fn closed_gate_blocks_send_path_and_close_all_flags_queued_media() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        let gate = Arc::new(AtomicBool::new(false));
        hub.set_media_gate(gate.clone());
        let (rx, _q, _kf, _info) =
            fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        hub.send_video_layer(au_bytes(71, true), 100, true, Layer::High, 0);
        hub.send_audio(&[1, 2, 3], 0);
        assert!(
            drain_video(&rx).is_empty(),
            "gate fechado não enfileira vídeo para peer ativo"
        );
        assert!(
            rx.try_recv().is_err(),
            "gate fechado não enfileira áudio para peer ativo"
        );
        // Gate aberto: o mesmo envio volta a fluir.
        gate.store(true, Relaxed);
        let queued = au_bytes(73, true);
        hub.send_video_layer(queued.clone(), 100, true, Layer::High, 0);
        assert_eq!(drain_video(&rx), vec![queued.to_vec()]);
        // Um AU enfileirado e ainda não drenado + close_all: a flag
        // fechada é o que manda o loop descartá-lo.
        let pending = au_bytes(74, true);
        hub.send_video_layer(pending, 100, true, Layer::High, 0);
        let closed = hub.peers.lock().unwrap()[0].closed.clone();
        hub.close_all();
        assert!(closed.load(Relaxed), "close_all marca o peer fechado");
        assert!(hub.peers().is_empty());
        hub.send_video_layer(au_bytes(75, true), 100, true, Layer::High, 0);
        let mut saw_close = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, Msg::Close) {
                saw_close = true;
            }
        }
        assert!(saw_close, "Msg::Close enfileirado após a flag");
        assert!(
            rx.try_recv().is_err(),
            "nenhum envio novo entra depois do close_all"
        );
    }

    /// Oferta que falha cedo (SDP inválido) libera vaga, coorte e
    /// reserva orçamentária: nada fica contabilizado depois do erro.
    #[test]
    fn failed_offer_releases_slot_cohort_and_reservation() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        let err = hub
            .accept_offer("not-json", "Convidado", OfferRoute::LanHttp)
            .unwrap_err();
        assert!(err.to_string().contains("SDP"), "{err}");
        assert!(hub.reservations.lock().unwrap().is_empty());
        assert!(hub.peers().is_empty());
        assert_eq!(accounted(&hub), 0);
    }

    /// Promoção: prova TWCC sozinha nunca começa a troca. Com saldo
    /// para um só, o primeiro reserva o aumento antes do IDR e o
    /// segundo (e uma nova admissão) ficam barrados pelo mesmo
    /// saldo; a saída de quem reservou libera e o segundo promove
    /// sem nova prova; só o AU decodificável da alta confirma.
    #[test]
    fn promotion_gate_reserves_increase_and_competes_for_same_saldo() {
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {})); // orçamento 11_500
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (rx_a, q_a, _, info_a) =
            fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let (rx_b, q_b, _, info_b) =
            fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        let sel_a = hub.peers.lock().unwrap()[0].layer_sel.clone();
        let sel_b = hub.peers.lock().unwrap()[1].layer_sel.clone();
        make_promotion_ready(&hub, 0);
        make_promotion_ready(&hub, 1);
        assert_eq!(accounted(&hub), 5_000);
        // Primeiro: reserva o aumento (5_000 -> 11_500) já no gate.
        assert_eq!(hub.try_promote(1, &sel_a, &|| 10_000), Some(Layer::High));
        assert_eq!(accounted(&hub), 11_500, "aumento reservado antes do IDR");
        // Mesmo saldo para o segundo e para uma nova oferta: barrados.
        assert_eq!(hub.try_promote(2, &sel_b, &|| 10_000), None);
        assert_eq!(
            choose_layer(
                16_429,
                u64::from(accounted(&hub)),
                both_rates(),
                both_rates()
            ),
            None
        );
        assert_eq!(
            sel_b.lock().unwrap().effective(),
            Layer::Low,
            "segundo segue na baixa sondando"
        );
        // A sai antes do IDR: a reserva é liberada pela remoção e o
        // segundo promove com a prova TWCC que já tinha (sem borda nova).
        {
            let mut peers = hub.peers.lock().unwrap();
            peers.retain(|p| p.info.lock().unwrap().id != 1);
        }
        assert_eq!(accounted(&hub), 2_500);
        assert_eq!(hub.try_promote(2, &sel_b, &|| 10_000), Some(Layer::High));
        assert_eq!(accounted(&hub), 9_000);
        // Recuperação no AU decodificável: P da alta não passa nem
        // completa; IDR+SPS/PPS da alta completa e publica "alta".
        hub.send_video_layer(au_bytes(91, false), 100, false, Layer::High, 0);
        assert!(
            drain_video(&rx_b).is_empty(),
            "P da alta pendente não passa"
        );
        assert_eq!(info_b.lock().unwrap().layer.as_deref(), Some("baixa"));
        let hi_dec = au_bytes(92, true);
        hub.send_video_layer(hi_dec.clone(), 100, true, Layer::High, 0);
        assert_eq!(drain_video(&rx_b), vec![hi_dec.to_vec()]);
        assert_eq!(info_b.lock().unwrap().layer.as_deref(), Some("alta"));
        assert_eq!(accounted(&hub), 9_000);
        let _ = (rx_a, q_a, q_b, info_a);
    }

    /// Upload desconhecido nunca promove -- mesmo com a prova TWCC
    /// completa -- até haver orçamento medido que caiba a alta.
    #[test]
    fn promotion_requires_measured_budget_besides_twcc() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        make_promotion_ready(&hub, 0);
        assert_eq!(
            hub.try_promote(1, &sel, &|| 10_000),
            None,
            "sem medição, sem promoção"
        );
        assert_eq!(sel.lock().unwrap().effective(), Layer::Low);
        // Medição chega e cabe: a mesma prova promove.
        *hub.upload_kbps.lock().unwrap() = 20_000;
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), Some(Layer::High));
        assert_eq!(accounted(&hub), 9_000);
    }

    // ---- 1.4: sinal de pressão de decode por espectador ----

    fn pressure_msg(session: &str, seq: u64, active: bool) -> DecodePressureMsg {
        DecodePressureMsg {
            session: session.to_string(),
            seq,
            active,
        }
    }

    // ---- Foco explícito 2.2: protocolo, seletor, classificação ----

    #[test]
    fn focus_wire_roundtrips_and_parsing_is_strict() {
        let wire = format_focus_request("0123456789ab", 3, 9, Track::Webcam, Layer::High);
        assert_eq!(wire, "ifc1 0123456789ab 3 9 webcam alta");
        assert_eq!(
            parse_focus_request(wire.as_bytes(), false),
            Some(FocusRequestMsg {
                session: "0123456789ab".into(),
                seq: 3,
                generation: 9,
                track: Track::Webcam,
                layer: Layer::High,
            })
        );
        let class = FocusClassMsg {
            session: "0123456789ab".into(),
            generation: 9,
            track: Track::Screen,
            layer: Layer::High,
            wait: crate::stats::FocusWait::Limited,
        };
        assert_eq!(
            format_focus_class(&class),
            "ifa1 0123456789ab 9 tela alta limitador"
        );
        assert_eq!(
            parse_focus_class(format_focus_class(&class).as_bytes(), false),
            Some(class)
        );
        let delivered = FocusDeliveredMsg {
            session: "0123456789ab".into(),
            generation: 9,
            track: Track::Screen,
            layer: Layer::High,
            rtp_ticks: 42_000,
        };
        assert_eq!(
            parse_focus_delivered(format_focus_delivered(&delivered).as_bytes(), false),
            Some(delivered.clone())
        );
        // The raw timestamp spans the whole u32: the maximum value
        // round-trips too (an identity near the wrap is ordinary).
        let at_max = FocusDeliveredMsg {
            rtp_ticks: i64::from(u32::MAX),
            ..delivered.clone()
        };
        let wire_max = format_focus_delivered(&at_max);
        assert!(wire_max.ends_with(" 4294967295"), "{wire_max}");
        assert_eq!(
            parse_focus_delivered(wire_max.as_bytes(), false),
            Some(at_max)
        );
        // A identidade do AU é obrigatória e canônica: sem ticks,
        // com ticks não numéricos/com zero à esquerda, extras ou
        // binário, o ack não nomeia AU algum e é rejeitado.
        for bad in [
            "ifd1 0123456789ab 9 tela alta",
            "ifd1 0123456789ab 9 tela alta abc",
            "ifd1 0123456789ab 9 tela alta 0042000",
            "ifd1 0123456789ab 9 tela alta 42000 extra",
            "ifd1 0123456789ab 9 tela alta -",
            // Identidade é o timestamp bruto u32: sinal, relativo
            // negativo e estouro de faixa nunca são aceitos.
            "ifd1 0123456789ab 9 tela alta -42000",
            "ifd1 0123456789ab 9 tela alta -0",
            "ifd1 0123456789ab 9 tela alta 4294967296",
            "ifd1 0123456789ab 9 tela alta 9999999999",
        ] {
            assert_eq!(parse_focus_delivered(bad.as_bytes(), false), None, "{bad}");
        }
        assert_eq!(
            parse_focus_delivered(b"ifd1 0123456789ab 9 tela alta 42000", true),
            None
        );
        // Estrito: binário, seq/gen zero ou com zero à esquerda, faixa/
        // camada/wait desconhecidos, campos extras e sessão não-hex.
        for bad in [
            "ifc1 0123456789ab 0 9 webcam alta",
            "ifc1 0123456789ab 03 9 webcam alta",
            "ifc1 0123456789ab 3 9 camera alta",
            "ifc1 0123456789ab 3 9 webcam media",
            "ifc1 0123456789ab 3 9 webcam alta extra",
            "ifc1 ZZZZ00001111 3 9 webcam alta",
            "ifc1 abc 3 9 webcam alta",
        ] {
            assert_eq!(parse_focus_request(bad.as_bytes(), false), None, "{bad}");
        }
        assert_eq!(parse_focus_request(wire.as_bytes(), true), None);
        assert_eq!(
            parse_focus_class(b"ifa1 0123456789ab 9 tela alta", false),
            None
        );
        assert_eq!(
            parse_focus_class(b"ifa1 0123456789ab 9 tela alta depois", false),
            None
        );
        assert_eq!(
            parse_focus_delivered(b"ifa1 0123456789ab 9 tela alta", false),
            None
        );
    }

    #[test]
    fn budget_query_wire_roundtrips_and_rejects_malformed() {
        let text = format_budget_query("0123456789ab", 7, Track::Webcam);
        assert_eq!(text, "ifq1 0123456789ab 7 webcam");
        assert_eq!(
            parse_budget_query(text.as_bytes(), false),
            Some(BudgetQueryMsg {
                session: "0123456789ab".into(),
                seq: 7,
                track: Track::Webcam,
            })
        );
        assert_eq!(parse_budget_query(text.as_bytes(), true), None, "binário");
        for bad in [
            "ifq1 0123456789ab 7",
            "ifq1 0123456789ab 7 webcam extra",
            "ifq1 0123 7 webcam",
            "ifq1 0123456789ab -1 webcam",
            "ifq1 0123456789ab 7 media",
            "ife1 0123456789ab 7 webcam",
            "",
        ] {
            assert_eq!(
                parse_budget_query(bad.as_bytes(), false),
                None,
                "rejeita {bad:?}"
            );
        }
        // Sessão/seq binds no receiver: estranha ou repetida/atrasada
        // nunca aplica; a outra faixa consome o mesmo espaço de seq.
        let mut rx = BudgetReceiver::default();
        let q = |session: &str, seq: u64, track: Track| BudgetQueryMsg {
            session: session.into(),
            seq,
            track,
        };
        assert!(rx.accept(&q("0123456789ab", 1, Track::Screen)));
        assert!(
            !rx.accept(&q("0123456789ab", 1, Track::Screen)),
            "seq repetido"
        );
        assert!(
            !rx.accept(&q("0123456789ab", 0, Track::Webcam)),
            "seq atrasado"
        );
        assert!(
            !rx.accept(&q("999999999999", 9, Track::Screen)),
            "sessão estranha"
        );
        assert!(rx.accept(&q("0123456789ab", 2, Track::Webcam)));
    }

    #[test]
    fn budget_evidence_wire_roundtrips_and_answers_from_last_written() {
        let msg = BudgetEvidenceMsg {
            session: "0123456789ab".into(),
            seq: 3,
            track: Track::Screen,
            layer: Layer::Low,
            rtp_ticks: 1_499,
        };
        let text = format_budget_evidence(&msg);
        assert_eq!(text, "ife1 0123456789ab 3 tela baixa 1499");
        assert_eq!(parse_budget_evidence(text.as_bytes(), false), Some(msg));
        assert_eq!(parse_budget_evidence(text.as_bytes(), true), None);
        for bad in [
            "ife1 0123456789ab 3 tela baixa",
            "ife1 0123456789ab 3 tela baixa 1499 extra",
            "ife1 0123456789ab 3 tela baixa -1499",
            "ife1 0123456789ab 3 tela media -1499",
            "ife1 0123456789ab 3 tela baixa abc",
            "ifq1 0123456789ab 3 tela baixa 1499",
        ] {
            assert_eq!(
                parse_budget_evidence(bad.as_bytes(), false),
                None,
                "rejeita {bad:?}"
            );
        }
        // Sem AU escrito a consulta fica pendente (bounded, uma por
        // faixa); escrito o primeiro AU, o flush responde nomeando
        // camada real + RTP dele e libera o slot.
        let query = BudgetQueryMsg {
            session: "0123456789ab".into(),
            seq: 4,
            track: Track::Screen,
        };
        let mut pending = Some(query.clone());
        assert_eq!(budget_evidence_answer(&mut pending, None), None);
        assert_eq!(pending, Some(query));
        let answer = budget_evidence_answer(&mut pending, Some((Layer::High, 9_000)));
        assert_eq!(
            answer.as_deref(),
            Some("ife1 0123456789ab 4 tela alta 9000")
        );
        assert_eq!(pending, None);
        assert_eq!(
            budget_evidence_answer(&mut pending, Some((Layer::Low, 9_500))),
            None
        );
    }

    #[test]
    fn focus_receiver_binds_session_and_needs_fresh_seq() {
        let mut recv = FocusReceiver::default();
        let msg = |session: &str, seq: u64| FocusRequestMsg {
            session: session.into(),
            seq,
            generation: seq,
            track: Track::Screen,
            layer: Layer::High,
        };
        assert!(recv.accept(&msg("aaaa00001111", 1)));
        assert!(
            !recv.accept(&msg("aaaa00001111", 1)),
            "duplicata não reaplica"
        );
        assert!(
            !recv.accept(&msg("bbbb00002222", 2)),
            "outra sessão ignorada"
        );
        assert!(recv.accept(&msg("aaaa00001111", 2)));
    }

    #[test]
    fn focus_explicit_switch_bypasses_twcc_proof_but_not_pressure_or_missing_layer() {
        // Sem prova TWCC alguma: a intenção do clique começa a troca.
        let mut sel = selector_on(Layer::Low, both_rates());
        assert_eq!(sel.request_layer_explicit(Layer::High), Some(Layer::High));
        assert_eq!(sel.pending, Some(Layer::High));
        // Clique sucessivo para a baixa retargeta a troca em curso.
        assert_eq!(sel.request_layer_explicit(Layer::Low), Some(Layer::Low));
        assert_eq!(sel.pending, Some(Layer::Low));
        // Já assentado na camada: nada devido.
        let mut settled = selector_on(Layer::High, both_rates());
        assert_eq!(settled.request_layer_explicit(Layer::High), None);
        // Gate de decode do viewer recusa alta mesmo explícita.
        let mut gated = selector_on(Layer::Low, both_rates());
        gated.decode_pressure = true;
        assert_eq!(gated.request_layer_explicit(Layer::High), None);
        assert_eq!(gated.pending, None);
        // Camada inexistente (só baixa codificada) recusa.
        let low_only = LayerRates {
            high_kbps: None,
            low_kbps: Some(600),
        };
        let mut sel = selector_on(Layer::Low, low_only);
        assert_eq!(sel.request_layer_explicit(Layer::High), None);
    }

    #[test]
    fn hub_focus_gate_open_at_from_real_idr_emissions_per_layer() {
        // Relógio sintético dirigido pelo teste, AUs reais
        // (decodificáveis de verdade) pelo caminho de envio do Hub.
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let t0 = Instant::now();
        // Sem nenhuma emissão: janela aberta (None).
        assert_eq!(hub.focus_gate_open_at(Track::Screen, Layer::High), None);
        // Hub sem peers: a emissão carimba mesmo assim (relógio do gate).
        hub.send_video_track_at(
            Track::Screen,
            au_bytes(1, true),
            0,
            true,
            Layer::High,
            0,
            t0,
        );
        assert_eq!(
            hub.focus_gate_open_at(Track::Screen, Layer::High),
            Some(t0 + Duration::from_millis(1_000)),
            "janela abre 1 s após a emissão"
        );
        // Outra camada/faixa não é afetada pela emissão da alta da tela.
        assert_eq!(hub.focus_gate_open_at(Track::Screen, Layer::Low), None);
        assert_eq!(hub.focus_gate_open_at(Track::Webcam, Layer::High), None);
        // AU não-chave não carimba.
        hub.send_video_track_at(
            Track::Webcam,
            au_bytes(2, false),
            0,
            false,
            Layer::High,
            0,
            t0 + Duration::from_millis(100),
        );
        assert_eq!(hub.focus_gate_open_at(Track::Webcam, Layer::High), None);
    }

    #[test]
    fn focus_delivery_wait_separates_available_from_limiter_delayed() {
        use crate::stats::FocusWait;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let open = Some(at(1_000)); // janela do gate abre aos 1000 ms
        // Já assentado na alta: continuidade válida, nenhum IDR
        // devido -- imediato MESMO com a janela fechada.
        assert_eq!(
            focus_delivery_wait(true, open, at(100), at(120)),
            FocusWait::Immediate
        );
        // Troca com alta decodificável disponível ANTES da abertura
        // (IDR espontâneo/em voo no caminho de envio): a janela
        // fechada no pedido não atrasou a entrega.
        assert_eq!(
            focus_delivery_wait(false, open, at(100), at(500)),
            FocusWait::Immediate,
            "decodificável entregue antes da janela abrir"
        );
        // Janela já aberta no pedido: IDR forçável de imediato.
        assert_eq!(
            focus_delivery_wait(false, open, at(1_500), at(1_520)),
            FocusWait::Immediate
        );
        // Sem emissão alguma: janela aberta.
        assert_eq!(
            focus_delivery_wait(false, None, at(100), at(120)),
            FocusWait::Immediate
        );
        // Pedido dentro da janela fechada, decodificável só sai
        // quando ela abre: o limitador realmente atrasou.
        assert_eq!(
            focus_delivery_wait(false, open, at(100), at(1_000)),
            FocusWait::Limited,
            "entrega na abertura = espera real pelo limitador"
        );
        assert_eq!(
            focus_delivery_wait(false, open, at(100), at(1_600)),
            FocusWait::Limited
        );
    }

    #[test]
    fn focus_sender_pending_acks_only_written_qualifying_au() {
        use crate::stats::FocusWait;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Já na alta (assentado): o PRIMEIRO AU alto realmente
        // escrito após o pedido qualifica -- inclusive um P-frame,
        // cuja cadeia o receptor já decodifica -- e nomeia esse AU.
        let mut settled = FocusSenderPending {
            generation: 3,
            layer: Layer::High,
            was_settled: true,
            gate_open_at: Some(at(1_000)),
            ask_at: at(100),
        };
        assert_eq!(
            settled.on_written(Layer::High, false, 7_500, at(117)),
            Some((FocusWait::Immediate, 7_500)),
            "continuidade assentada: imediato mesmo com gate fechado"
        );
        // Trocando da baixa: P-frame alto escrito não qualifica
        // (sem decodificação inicial válida); só o decodificável.
        let mut switching = FocusSenderPending {
            generation: 4,
            layer: Layer::High,
            was_settled: false,
            gate_open_at: Some(at(1_000)),
            ask_at: at(100),
        };
        assert_eq!(
            switching.on_written(Layer::High, false, 7_500, at(117)),
            None
        );
        assert_eq!(
            switching.on_written(Layer::High, true, 9_000, at(500)),
            Some((FocusWait::Immediate, 9_000)),
            "decodificável antes da janela: disponível, sem espera"
        );
        // Troca cujo decodificável só sai quando a janela abre:
        // a classificação de espera real segue sendo limitador.
        let mut limited = FocusSenderPending {
            generation: 6,
            layer: Layer::High,
            was_settled: false,
            gate_open_at: Some(at(1_000)),
            ask_at: at(100),
        };
        assert_eq!(
            limited.on_written(Layer::High, true, 10_500, at(1_200)),
            Some((FocusWait::Limited, 10_500)),
            "decodificável só na abertura: espera real pelo limitador"
        );
        // AU de OUTRA camada escrito antes do AU alvo (ex.: IDR
        // Low enfileirado antes do IDR High, escrito depois que o
        // seletor compartilhado já assentou na alta no enqueue):
        // nunca qualifica -- nem decodificável -- e NÃO quebra a
        // continuidade assentada fotografada no pedido; o P-frame
        // alto seguinte qualifica como assentado.
        let mut queued_low_first = FocusSenderPending {
            generation: 5,
            layer: Layer::High,
            was_settled: true,
            gate_open_at: Some(at(1_000)),
            ask_at: at(100),
        };
        assert_eq!(
            queued_low_first.on_written(Layer::Low, true, 9_000, at(200)),
            None,
            "IDR Low anterior na fila nunca é o AU entregue da alta"
        );
        assert_eq!(
            queued_low_first.on_written(Layer::High, false, 10_500, at(210)),
            Some((FocusWait::Immediate, 10_500)),
            "continuidade assentada sobrevive ao AU Low escrito antes"
        );
    }

    #[test]
    fn rtp_timestamp_guard_names_the_transmitted_timestamp() {
        // Sem âncora: a identidade é o próprio timestamp que o
        // str0m truncaria no cabeçalho (mod 2^32), nunca ticks
        // relativos ao primeiro AU escrito. Origem arbitrária e
        // grande (relógio de captura longo) não vira zero nem
        // desloca os seguintes -- um AU perdido no caminho não
        // pode mudar o nome dos demais.
        let mut g = RtpTimestampGuard::default();
        let t0 = 7 * (1u64 << 32) + 42_000;
        assert_eq!(g.stamp(t0), (t0, 42_000), "primeiro AU nomeia a si mesmo");
        assert_eq!(g.stamp(t0 + 1_500), (t0 + 1_500, 43_500));
        assert_eq!(g.stamp(t0 + 3_000), (t0 + 3_000, 45_000));
        // Conversão de captura segue travada em zero no negativo.
        assert_eq!(rtp_ticks90(-1), 0, "captura negativa trava em zero");
    }

    #[test]
    fn rtp_timestamp_guard_bumps_repeated_and_backwards_switch_timestamps() {
        // Baixa assentada, depois a troca para a alta: o mesmo
        // quadro capturado foi codificado pelas duas camadas, e o
        // AU alto de troca repetiria o timestamp 11_500 já enviado
        // na baixa. O guarda bumpa o enviado (e o nomeado no ack)
        // para 11_501, inequívoco nesta sessão/faixa; o próximo
        // natural (11_501) colide com o bump e bumpa junto, e um
        // straggler atrasado do outro encoder nunca volta no tempo.
        let mut g = RtpTimestampGuard::default();
        assert_eq!(g.stamp(10_000), (10_000, 10_000));
        assert_eq!(g.stamp(11_500), (11_500, 11_500), "baixa assentada");
        assert_eq!(
            g.stamp(11_500),
            (11_501, 11_501),
            "alta do mesmo quadro: repetido bumpa no envio"
        );
        assert_eq!(
            g.stamp(11_501),
            (11_502, 11_502),
            "natural seguinte colide com o bump e bumpa junto"
        );
        assert_eq!(
            g.stamp(11_000),
            (11_503, 11_503),
            "straggler anterior nunca retrocede o stream"
        );
        assert_eq!(g.stamp(13_000), (13_000, 13_000), "avanço normal intacto");
    }

    #[test]
    fn rtp_timestamp_guard_wraps_forward_without_confusing_identities() {
        // O wrap de 32 bits para a frente é avanço normal (delta
        // positivo mod 2^32): não bumpa, e a identidade crua
        // recebida do outro lado é o valor truncado pós-wrap.
        let max = u64::from(u32::MAX);
        let mut g = RtpTimestampGuard::default();
        assert_eq!(
            g.stamp(max - 1_500),
            (max - 1_500, i64::from(u32::MAX) - 1_500)
        );
        assert_eq!(g.stamp(max), (max, i64::from(u32::MAX)));
        assert_eq!(
            g.stamp(max + 1_500),
            (max + 1_500, 1_499),
            "pós-wrap: identidade é o truncado, sem bump"
        );
        assert_eq!(
            g.stamp(max + 1_500),
            (max + 1_501, 1_500),
            "repetido após o wrap bumpa o truncado"
        );
        // Bump exatamente na borda: último nomeia MAX, repetido
        // vira 0 (wrapping_add), e é esse 0 que vai ao cabeçalho.
        let mut g = RtpTimestampGuard::default();
        assert_eq!(g.stamp(max), (max, i64::from(u32::MAX)));
        assert_eq!(g.stamp(max), (max + 1, 0), "bump na borda embrulha para 0");
    }

    #[test]
    fn hub_try_focus_high_needs_budget_but_low_always_fits() {
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        // Peer em baixa (2_500) + outro na alta (9_000): orçamento
        // 11_500 cheio -> foco explícito na alta é recusado.
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        let sel_lo = hub.peers.lock().unwrap()[1].layer_sel.clone();
        assert_eq!(
            hub.try_focus_track_outcome(Track::Screen, 2, &sel_lo, Layer::High),
            FocusAskOutcome::Refused
        );
        assert_eq!(sel_lo.lock().unwrap().pending, None);
        // Sem o peer da alta, o mesmo pedido explícito começa a troca.
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        assert_eq!(
            hub.try_focus_track_outcome(Track::Screen, 2, &sel, Layer::High),
            FocusAskOutcome::Begun(Layer::High)
        );
        assert_eq!(sel.lock().unwrap().pending, Some(Layer::High));
        // Baixa explícita retargeta mesmo com orçamento cheio.
        assert_eq!(
            hub.try_focus_track_outcome(Track::Screen, 2, &sel, Layer::Low),
            FocusAskOutcome::Begun(Layer::Low)
        );
    }

    /// R1 (foco): pedido recusado (orçamento cheio, que é o mesmo
    /// `None` de pressão/camada ausente) não deixa geração pendurada
    /// no caminho de entrega -- nem a já assentada é afetada. A
    /// promoção TWCC posterior que viesse a entregar a alta não
    /// completa a geração recusada (slot `None` no write), enquanto
    /// o caso assentado mantém slot e confirma no primeiro AU.
    #[test]
    fn focus_refused_ask_leaves_no_generation_for_later_twcc_promotion() {
        let mk = |generation: u64| FocusSenderPending {
            generation,
            layer: Layer::High,
            was_settled: false,
            gate_open_at: None,
            ask_at: Instant::now(),
        };
        // Tabela do slot: recusado -> nada pendurado; assentado
        // preserva; begun pendura.
        assert!(focus_pending_slot(FocusAskOutcome::Refused, mk(1)).is_none());
        assert!(focus_pending_slot(FocusAskOutcome::Settled, mk(1)).is_some());
        assert!(focus_pending_slot(FocusAskOutcome::Begun(Layer::High), mk(1)).is_some());
        // Orçamento cheio: o hub recusa de verdade.
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        let sel_lo = hub.peers.lock().unwrap()[1].layer_sel.clone();
        let outcome = hub.try_focus_track_outcome(Track::Screen, 2, &sel_lo, Layer::High);
        assert_eq!(outcome, FocusAskOutcome::Refused, "orçamento cheio recusa");
        assert_eq!(outcome.begun_layer(), None);
        let mut slot = focus_pending_slot(outcome, mk(7));
        assert!(slot.is_none(), "recusado não pendura geração");
        // O peer da alta sai: uma promoção TWCC FUTURA do mesmo
        // peer começa e entrega o IDR da alta -- sem ACK obsoleto,
        // porque o slot recusado não existe no caminho de entrega.
        hub.peers
            .lock()
            .unwrap()
            .retain(|p| p.info.lock().unwrap().id != 1);
        make_promotion_ready(&hub, 0);
        assert_eq!(hub.try_promote(2, &sel_lo, &|| 10_000), Some(Layer::High));
        assert_eq!(sel_lo.lock().unwrap().pending, Some(Layer::High));
        let ack = slot
            .as_mut()
            .and_then(|p| p.on_written(Layer::High, true, 9_000, Instant::now()));
        assert_eq!(ack, None, "promoção futura não conclui geração recusada");
        // Pressão de decode: mesmo `None`, mesmo slot vazio.
        let mut gated = selector_on(Layer::Low, both_rates());
        gated.decode_pressure = true;
        assert_eq!(gated.request_layer_explicit(Layer::High), None);
        assert_eq!(
            gated.request_layer_explicit_outcome(Layer::High),
            FocusAskOutcome::Refused
        );
        assert!(focus_pending_slot(FocusAskOutcome::Refused, mk(8)).is_none());
    }

    /// R2 (foco): a pressão que cancela a promoção pendente (ou
    /// rebaixa a alta assentada) retira a geração de delivery da
    /// faixa afetada — uma promoção TWCC nova, posterior, não
    /// completa o clique cancelado. A outra faixa fica isolada e
    /// pressão sem troca preserva o slot.
    #[test]
    fn decode_pressure_retires_cancelled_focus_generation_both_tracks() {
        use crate::stats::FocusWait;
        let mk = |generation: u64, layer: Layer, was_settled: bool| FocusSenderPending {
            generation,
            layer,
            was_settled,
            gate_open_at: None,
            ask_at: Instant::now(),
        };
        for track in [Track::Screen, Track::Webcam] {
            // Um slot por faixa, como no `run_peer`.
            let mut screen_slot = Some(mk(70, Layer::High, false));
            let mut webcam_slot = Some(mk(71, Layer::High, false));
            let mut sel = selector_on(Layer::Low, both_rates());
            // Pedido de alta pendente: clique begun, geração no slot.
            assert_eq!(sel.request_layer_explicit(Layer::High), Some(Layer::High));
            assert_eq!(sel.pending, Some(Layer::High));
            // A pressão cancela a pendente de volta à baixa.
            let target = sel.set_decode_pressure(true, 10_000);
            assert_eq!(target, Some(Layer::Low), "pressão cancela a pendente");
            assert_eq!(sel.pending, None, "pendente cancelada");
            match track {
                Track::Screen => clear_focus_pending_on_pressure(&mut screen_slot, target),
                Track::Webcam => clear_focus_pending_on_pressure(&mut webcam_slot, target),
            }
            // Só a faixa afetada perde a geração; a outra segue dona
            // da sua (isolamento entre faixas).
            match track {
                Track::Screen => {
                    assert!(screen_slot.is_none());
                    assert_eq!(webcam_slot.as_ref().unwrap().generation, 71);
                }
                Track::Webcam => {
                    assert!(webcam_slot.is_none());
                    assert_eq!(screen_slot.as_ref().unwrap().generation, 70);
                }
            }
            let mut affected_slot = match track {
                Track::Screen => screen_slot.clone(),
                Track::Webcam => webcam_slot.clone(),
            };
            // Pressão alivia, prova TWCC nova completa e uma promoção
            // NOVA começa, entregando o IDR da alta: sem ACK, porque
            // a geração do clique cancelado saiu do caminho de entrega.
            assert_eq!(sel.set_decode_pressure(false, 10_000), None);
            assert_eq!(measurable(&mut sel, 12_000, 20_000), None);
            assert_eq!(measurable(&mut sel, 12_000, 25_000), None);
            assert_eq!(measurable(&mut sel, 12_000, 30_000), Some(Layer::High));
            assert!(sel.promotion_ready);
            assert_eq!(sel.begin_switch(Layer::High), Some(Layer::High));
            let ack = affected_slot
                .as_mut()
                .and_then(|p| p.on_written(Layer::High, true, 9_000, Instant::now()));
            assert_eq!(ack, None, "promoção nova não fecha clique cancelado");
        }
        // Rebaixar por pressão a alta já assentada também retira.
        let mut sel = selector_on(Layer::High, both_rates());
        let mut slot = Some(mk(72, Layer::High, true));
        let target = sel.set_decode_pressure(true, 0);
        assert_eq!(target, Some(Layer::Low));
        clear_focus_pending_on_pressure(&mut slot, target);
        assert!(slot.is_none(), "rebaixamento retira a geração");
        // Sem troca nenhuma (já na baixa): pressão só segura o gate
        // e a geração de baixa da faixa fica intacta.
        let mut sel = selector_on(Layer::Low, both_rates());
        let mut slot = Some(mk(73, Layer::Low, true));
        assert_eq!(sel.set_decode_pressure(true, 0), None);
        clear_focus_pending_on_pressure(&mut slot, None);
        let ack = slot
            .as_mut()
            .unwrap()
            .on_written(Layer::Low, false, 5_000, Instant::now());
        assert_eq!(ack, Some((FocusWait::Immediate, 5_000)));
    }

    /// R2 (foco): o IDR pendente que assenta entre a leitura
    /// separada antiga e o lock do pedido faz o pedido concorrente
    /// sair `Settled` (continuidade), não `Refused` — com ACK
    /// entregue pela MID da faixa, na camada e com a identidade
    /// RTP do próprio AU da alta (nunca a da baixa enfileirada).
    /// A baixa continua fluindo durante a pendência.
    #[test]
    fn focus_ask_racing_pending_idr_commit_reads_settled_and_acks_own_au() {
        use crate::stats::FocusWait;
        for track in [Track::Screen, Track::Webcam] {
            let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
            hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
            let (rx, _q, _kf, _info) =
                fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
            if track == Track::Webcam {
                hub.peers.lock().unwrap()[0].webcam_sel =
                    Arc::new(Mutex::new(selector_on(Layer::Low, both_rates())));
            }
            let sel_arc = match track {
                Track::Screen => hub.peers.lock().unwrap()[0].layer_sel.clone(),
                Track::Webcam => hub.peers.lock().unwrap()[0].webcam_sel.clone(),
            };
            // Promoção já pendente: o pedido novo ainda não assenta.
            assert_eq!(
                sel_arc.lock().unwrap().request_layer_explicit(Layer::High),
                Some(Layer::High)
            );
            // A leitura separada antiga veria "não assentado" aqui e,
            // combinada ao `None` pós-commit, perderia a geração.
            let stale_was_settled = {
                let s = sel_arc.lock().unwrap();
                s.pending.is_none() && s.current == Layer::High
            };
            assert!(!stale_was_settled);
            // O IDR pendente assenta no enqueue ANTES de o pedido
            // obter o lock (baixa fluindo à frente durante a espera).
            let t = 1_000_000i64;
            hub.send_video_track(track, au_bytes(41, true), t, true, Layer::Low, 0);
            hub.send_video_track(track, au_bytes(42, true), t, true, Layer::High, 0);
            {
                let s = sel_arc.lock().unwrap();
                assert_eq!(s.current(), Layer::High, "seletor assentou no enqueue");
                assert_eq!(s.pending, None);
            }
            let outcome = hub.try_focus_track_outcome(track, 1, &sel_arc, Layer::High);
            assert_eq!(outcome, FocusAskOutcome::Settled);
            assert_eq!(outcome.begun_layer(), None);
            let mut slot = focus_pending_slot(
                outcome,
                FocusSenderPending {
                    generation: 11,
                    layer: Layer::High,
                    was_settled: outcome.was_settled(),
                    gate_open_at: None,
                    ask_at: Instant::now(),
                },
            );
            assert!(slot.is_some(), "continuidade pendura geração");
            // Dreno em ordem de fila: MID da faixa certa, camada real
            // de cada AU; a baixa à frente nunca confirma e a alta
            // nomeia a SUA identidade (bump do guarda no mesmo tick).
            let mut guard = RtpTimestampGuard::default();
            let mut seen: Vec<(&str, Layer, bool)> = Vec::new();
            let mut acks = Vec::new();
            while let Ok(msg) = rx.try_recv() {
                let (mid_name, au_layer, decodable, ct) = match msg {
                    Msg::Video(_, ct, _key, decodable, layer) => ("tela", layer, decodable, ct),
                    Msg::WebcamVideo(_, ct, _key, decodable, layer) => {
                        ("webcam", layer, decodable, ct)
                    }
                    _ => panic!("só vídeo neste canal"),
                };
                seen.push((mid_name, au_layer, decodable));
                let (_ticks, identity) = guard.stamp(rtp_ticks90(ct));
                if let Some(ack) = slot
                    .as_mut()
                    .and_then(|p| p.on_written(au_layer, decodable, identity, Instant::now()))
                {
                    acks.push(ack);
                }
            }
            let expected_mid = match track {
                Track::Screen => "tela",
                Track::Webcam => "webcam",
            };
            assert_eq!(
                seen,
                vec![
                    (expected_mid, Layer::Low, true),
                    (expected_mid, Layer::High, true)
                ]
            );
            assert_eq!(acks, vec![(FocusWait::Immediate, 9_001)]);
        }
    }

    /// R1 (foco): IDR Low enfileirado antes do IDR High é escrito
    /// antes dele MESMO DEPOIS que o seletor compartilhado já
    /// assentou na alta (o commit acontece no enqueue, no hub).
    /// A correlação usa a camada real carregada no `Msg` e a
    /// identidade RTP entregue pelo guarda: o Low nunca confirma
    /// a geração, o High confirma nomeando o SEU timestamp
    /// (bumpado pelo guarda, distinto do da baixa).
    #[test]
    fn focus_delivered_correlates_by_au_layer_despite_selector_settling_at_enqueue() {
        use crate::stats::FocusWait;
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        let (rx, _q, _kf, _info) =
            fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel_arc = hub.peers.lock().unwrap()[0].layer_sel.clone();
        // Pedido de foco começa a promoção (ainda não assentado).
        assert_eq!(
            sel_arc.lock().unwrap().request_layer_explicit(Layer::High),
            Some(Layer::High)
        );
        let mut pending = FocusSenderPending {
            generation: 9,
            layer: Layer::High,
            was_settled: false,
            gate_open_at: None,
            ask_at: Instant::now(),
        };
        // Mesmo instante de captura nas duas camadas.
        let t = 1_000_000i64;
        hub.send_video_layer(au_bytes(31, true), t, true, Layer::Low, 0);
        {
            let s = sel_arc.lock().unwrap();
            assert_eq!(s.current(), Layer::Low, "baixa continua, promoção pendente");
            assert_eq!(s.pending, Some(Layer::High));
        }
        hub.send_video_layer(au_bytes(32, true), t, true, Layer::High, 0);
        {
            let s = sel_arc.lock().unwrap();
            assert_eq!(s.current(), Layer::High, "seletor assentou no enqueue");
            assert_eq!(s.pending, None);
        }
        // Escrita em ordem de fila, como o `run_peer`: Low primeiro
        // (apesar do seletor já assentado), High depois.
        let mut guard = RtpTimestampGuard::default();
        let mut acks = Vec::new();
        let mut seen_layers = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            let Msg::Video(_, ct, _key, decodable, au_layer) = msg else {
                panic!("só vídeo neste canal");
            };
            seen_layers.push(au_layer);
            let (_ticks, identity) = guard.stamp(rtp_ticks90(ct));
            if let Some(ack) = pending.on_written(au_layer, decodable, identity, Instant::now()) {
                acks.push(ack);
            }
        }
        assert_eq!(seen_layers, vec![Layer::Low, Layer::High]);
        // 1_000_000 em 100 ns = 9_000 ticks de 90 kHz; o High do
        // mesmo quadro bumpa para 9_001 no guarda -- é esse o
        // nome entregue, nunca o 9_000 da baixa.
        assert_eq!(acks, vec![(FocusWait::Immediate, 9_001)]);
        // Transição completa no enqueue: baixa posterior nem entra.
        hub.send_video_layer(au_bytes(33, true), t + 1_667, true, Layer::Low, 0);
        assert!(rx.try_recv().is_err(), "baixa superada descartada");
    }

    #[test]
    fn decode_pressure_message_parsing_is_strict_and_bounded() {
        let wire = format_decode_pressure("0123456789ab", 7, true);
        assert_eq!(
            parse_decode_pressure(wire.as_bytes(), false),
            Some(pressure_msg("0123456789ab", 7, true))
        );
        let off = format_decode_pressure("0123456789ab", 8, false);
        assert_eq!(
            parse_decode_pressure(off.as_bytes(), false),
            Some(pressure_msg("0123456789ab", 8, false))
        );
        // Binário, vazio, oversized (>96) e não-UTF8 nunca são o sinal.
        assert_eq!(parse_decode_pressure(wire.as_bytes(), true), None);
        assert_eq!(parse_decode_pressure(b"", false), None);
        assert_eq!(parse_decode_pressure(&[0xff; 8], false), None);
        let mut oversized = wire.clone();
        oversized.push_str(&" ".repeat(100));
        assert_eq!(parse_decode_pressure(oversized.as_bytes(), false), None);
        // Forma errada: prefixo, campos extras/faltantes, espaços duplos
        // ou trailing, estado desconhecido/maiúsculo.
        for bad in [
            "idp2 0123456789ab 7 on",
            "idp1 0123456789ab 7",
            "idp1 0123456789ab 7 on extra",
            "idp1 0123456789ab 7 on ",
            "idp1  0123456789ab 7 on",
            " idp1 0123456789ab 7 on",
            "idp1 0123456789ab 7 yes",
            "idp1 0123456789ab 7 ON",
            "idp1 0123456789ab 7 on\n",
        ] {
            assert_eq!(
                parse_decode_pressure(bad.as_bytes(), false),
                None,
                "{bad:?}"
            );
        }
        // Sessão: só hex minúsculo, 8..=32.
        for bad_session in ["0123456", "0123456789ABCDEF", "0123456789ag", ""] {
            let bad = format!("idp1 {bad_session} 7 on");
            assert_eq!(
                parse_decode_pressure(bad.as_bytes(), false),
                None,
                "sessão {bad_session:?}"
            );
        }
        let long_session = "a".repeat(33);
        let bad = format!("idp1 {long_session} 7 on");
        assert_eq!(parse_decode_pressure(bad.as_bytes(), false), None);
        assert!(parse_decode_pressure(b"idp1 abcdef12 7 on", false).is_some());
        // Seq: positivo canônico, sem sinal/zeros à esquerda/overflow.
        for bad_seq in ["0", "01", "+1", "-1", "1.0", "x", "99999999999999999999"] {
            let bad = format!("idp1 0123456789ab {bad_seq} on");
            assert_eq!(
                parse_decode_pressure(bad.as_bytes(), false),
                None,
                "seq {bad_seq:?}"
            );
        }
    }

    #[test]
    fn decode_pressure_receiver_binds_session_and_ignores_replays() {
        let mut r = DecodePressureReceiver::default();
        assert_eq!(r.accept(pressure_msg("sessao-a1", 1, true)), Some(true));
        // Duplicata exata e replay com estado trocado no mesmo seq: no-op.
        assert_eq!(r.accept(pressure_msg("sessao-a1", 1, true)), None);
        assert_eq!(r.accept(pressure_msg("sessao-a1", 1, false)), None);
        // Outra sessão no mesmo canal: ignorada, sem mover o seq.
        assert_eq!(r.accept(pressure_msg("sessao-b2", 99, false)), None);
        // Seq avançando da sessão vinculada aplica; seq velho não.
        assert_eq!(r.accept(pressure_msg("sessao-a1", 3, false)), Some(false));
        assert_eq!(r.accept(pressure_msg("sessao-a1", 2, true)), None);
        assert_eq!(r.accept(pressure_msg("sessao-a1", 4, true)), Some(true));
    }

    #[test]
    fn decode_pressure_signal_routes_only_to_its_peer() {
        let mut sel_a = selector_on(Layer::High, both_rates());
        let mut sel_b = selector_on(Layer::High, both_rates());
        let mut recv_a = DecodePressureReceiver::default();
        let mut recv_b = DecodePressureReceiver::default();
        // A's viewer signals pressure on A's peer connection: only A demotes.
        let wire_a = format_decode_pressure("aaaa00001111", 1, true);
        assert_eq!(
            apply_decode_pressure(&mut recv_a, &mut sel_a, wire_a.as_bytes(), false, 0),
            Some(Layer::Low)
        );
        assert!(sel_a.decode_pressure);
        assert_eq!(sel_a.effective(), Layer::Low);
        // B's own session reports no pressure: B untouched, still High.
        let wire_b = format_decode_pressure("bbbb00002222", 1, false);
        assert_eq!(
            apply_decode_pressure(&mut recv_b, &mut sel_b, wire_b.as_bytes(), false, 0),
            None
        );
        assert!(!sel_b.decode_pressure);
        assert_eq!(sel_b.current(), Layer::High);
        // Replay of A's wire (duplicate) is a no-op at the receiver.
        assert_eq!(
            apply_decode_pressure(&mut recv_a, &mut sel_a, wire_a.as_bytes(), false, 0),
            None
        );
        assert_eq!(sel_a.effective(), Layer::Low);
        // Malformed/binary traffic touches nothing.
        assert_eq!(
            apply_decode_pressure(&mut recv_b, &mut sel_b, wire_a.as_bytes(), true, 0),
            None
        );
        assert_eq!(
            apply_decode_pressure(&mut recv_b, &mut sel_b, b"lixo", false, 0),
            None
        );
        assert!(!sel_b.decode_pressure);
    }

    #[test]
    fn decode_pressure_demotes_high_only_at_decodable_low_au() {
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(s.set_decode_pressure(true, 0), Some(Layer::Low));
        assert_eq!(s.effective(), Layer::Low, "demotion begun, IDR owed");
        // Idempotente enquanto a demotion está em voo: nada de novo.
        assert_eq!(s.set_decode_pressure(true, 0), None);
        assert_eq!(s.effective(), Layer::Low);
        // Trocas só no AU válido da camada alvo: alta (mesmo decodificável)
        // e P da baixa não passam; o IDR+SPS/PPS da baixa completa.
        assert!(!s.admit(Layer::High, 0, true, 0));
        assert!(!s.admit(Layer::Low, 0, false, 0));
        assert_eq!(s.current(), Layer::High, "ainda não trocou");
        assert!(s.admit(Layer::Low, 0, true, 0));
        assert_eq!(s.current(), Layer::Low);
        assert_eq!(s.effective(), Layer::Low);
        // Limpar a pressão não promove ninguém sozinho.
        assert_eq!(s.set_decode_pressure(false, 0), None);
        assert!(!s.decode_pressure);
        assert_eq!(s.effective(), Layer::Low);
        // Reaplicar a pressão sobre a baixa não deve nada.
        assert_eq!(s.set_decode_pressure(true, 0), None);
        assert_eq!(s.effective(), Layer::Low);
    }

    #[test]
    fn decode_pressure_cancels_pending_promotion_and_releases_budget() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (rx, _q, _kf, _info) =
            fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        make_promotion_ready(&hub, 0);
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), Some(Layer::High));
        assert_eq!(accounted(&hub), 9_000, "aumento reservado no gate");
        // Pressão chega com a promoção pendente (IDR da alta a caminho):
        // cancela a troca, libera o orçamento reservado e deve um IDR da baixa.
        assert_eq!(
            sel.lock().unwrap().set_decode_pressure(true, 10_000),
            Some(Layer::Low)
        );
        assert_eq!(accounted(&hub), 2_500, "reserva da promoção liberada");
        {
            let s = sel.lock().unwrap();
            assert!(s.decode_pressure);
            assert!(!s.promotion_ready);
            assert_eq!(s.effective(), Layer::Low);
            assert_eq!(
                s.promo_fail_streak, 0,
                "bloqueio antes da entrega não conta"
            );
            assert_eq!(s.promo_retry_after_ms, None);
        }
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), None);
        // A cauda da baixa foi descartada durante a pendência: P da baixa
        // não retoma a cadeia; só o próximo AU decodificável da baixa.
        hub.send_video_layer(au_bytes(21, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty(), "P da baixa barrado pelo gate");
        let dec = au_bytes(22, true);
        hub.send_video_layer(dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![dec.to_vec()]);
        assert_eq!(accounted(&hub), 2_500);
    }

    #[test]
    fn decode_gate_blocks_promotion_until_cleared_then_network_rules_decide() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        // Janela de folga TWCC aberta ANTES da pressão (5 s a 12_000):
        // a borda de ativação do gate a invalida junto com qualquer
        // prova -- tempo sob pressão não conta para a recuperação.
        assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 0), None);
        assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 5_000), None);
        assert_eq!(
            sel.lock().unwrap().headroom_since,
            Some(0),
            "janela aberta antes da borda"
        );
        // Pressão sobre peer já na baixa: nenhum IDR devido, só o gate.
        assert_eq!(sel.lock().unwrap().set_decode_pressure(true, 5_000), None);
        {
            let s = sel.lock().unwrap();
            assert_eq!(s.headroom_since, None, "borda invalida a janela de folga");
            assert!(!s.promotion_ready, "borda invalida a prova");
        }
        // Sob pressão a folga NÃO acumula: 10 s mensuráveis não abrem
        // janela, não completam prova, e nada começa -- nem pelo
        // seletor, nem direto, nem pelo gate do hub.
        for t in [10_000, 15_000, 20_000] {
            assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, t), None);
            let mut s = sel.lock().unwrap();
            assert_eq!(s.headroom_since, None, "sem acumular sob pressão em {t}");
            assert!(!s.promotion_ready, "gate segura a promoção em {t}");
            assert_eq!(s.begin_switch(Layer::High), None, "nem direto começa");
        }
        assert_eq!(hub.try_promote(1, &sel, &|| 20_000), None);
        assert_eq!(sel.lock().unwrap().effective(), Layer::Low);
        // Limpar o gate (alívio observável), sozinho, não troca nada
        // nem promove com a prova gasta sob pressão...
        assert_eq!(sel.lock().unwrap().set_decode_pressure(false, 20_000), None);
        assert_eq!(sel.lock().unwrap().effective(), Layer::Low);
        // ...a janela TWCC só começa na primeira avaliação após a
        // limpeza e precisa dos 10 s inteiros a partir dela (aqui o
        // tick em 20_000 ancora a janela nova na amostra retida, sem
        // crédito pelos 20 s sob pressão).
        assert_eq!(sel.lock().unwrap().tick(20_000), None);
        assert_eq!(
            sel.lock().unwrap().headroom_since,
            Some(20_000),
            "janela nova ancorada só após o alívio"
        );
        assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 25_000), None);
        assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 29_999), None);
        assert!(
            !sel.lock().unwrap().promotion_ready,
            "9_999 ms pós-alívio ainda não bastam"
        );
        assert_eq!(
            measurable(&mut sel.lock().unwrap(), 12_000, 30_000),
            Some(Layer::High),
            "10 s inteiros pós-alívio completam a prova nova"
        );
        assert!(sel.lock().unwrap().promotion_ready);
        *hub.upload_kbps.lock().unwrap() = 0;
        assert_eq!(
            hub.try_promote(1, &sel, &|| 30_000),
            None,
            "sem orçamento medido, o gate de rede continua mandando"
        );
        *hub.upload_kbps.lock().unwrap() = 20_000;
        assert_eq!(hub.try_promote(1, &sel, &|| 30_000), Some(Layer::High));
    }

    /// Simulação integrada (tracker de decode do espectador +
    /// seletor/hub do host) do ciclo do achado R1: High cara
    /// (16 ms/quadro decodificando) e Low barata (5 ms) sob a MESMA
    /// carga, com BWE/TWCC sempre suficiente (12_000 >= 125% de
    /// 9_000). Amostras de decode a cada 100 ms pela camada
    /// efetivamente decodificada (o AU decodificável do alvo
    /// completa a troca no mesmo passo, como o IDR pedido faria);
    /// mensuráveis TWCC a cada 1 s. `high_after_promotion_ms` é o
    /// custo de decode da alta DEPOIS da primeira re-promoção:
    /// 16 = a carga continuou; 5 = a pressão genuinamente melhorou.
    /// Retorna os instantes (ms do relógio sintético) de demotes,
    /// alívios, promotes e keyframes pedidos, mais a camada final.
    struct CycleRun {
        demotes: Vec<u64>,
        clears: Vec<u64>,
        promotes: Vec<u64>,
        keyframes: Vec<(u64, Layer)>,
        final_layer: Layer,
    }

    fn simulate_expensive_high_cheap_low_cycle(high_after_promotion_ms: u64) -> CycleRun {
        let hub = Hub::new(9_000, 40_000, 5, Arc::new(|| {})); // orçamento 28_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        let mut tracker = crate::stats::DecodePressureTracker::new();
        let t0 = Instant::now();
        let mut demotes = Vec::new();
        let mut clears = Vec::new();
        let mut promotes = Vec::new();
        let mut keyframes = Vec::new();
        let mut promoted_once = false;
        let mut t: u64 = 0;
        while t <= 120_000 {
            // 1) Decode: custo da camada decodificada neste passo;
            //    bordas do tracker vão ao seletor (alívio = clear).
            let current = sel.lock().unwrap().current();
            let cost_ms = match current {
                Layer::Low => 5,
                Layer::High if promoted_once => high_after_promotion_ms,
                Layer::High => 16,
            };
            if let Some(active) = tracker.on_sample(
                Some(Duration::from_millis(cost_ms)),
                t0 + Duration::from_millis(t),
            ) {
                if active {
                    let owed = sel.lock().unwrap().set_decode_pressure(true, t);
                    if let Some(layer) = owed {
                        keyframes.push((t, layer));
                        assert!(
                            sel.lock().unwrap().admit(layer, 0, true, t),
                            "AU decodificável do alvo completa a troca"
                        );
                        demotes.push(t);
                    }
                } else {
                    clears.push(t);
                    assert_eq!(sel.lock().unwrap().set_decode_pressure(false, t), None);
                    assert_eq!(
                        sel.lock().unwrap().headroom_since,
                        None,
                        "alívio limpa a janela: ela só abre na avaliação seguinte"
                    );
                }
            }
            // 2) TWCC a cada 1 s; como no `run_peer`, o filtro
            //    local só chama o hub com a prova devida (prazo
            //    vencido) -- o retry sai no prazo, sem borda nova.
            if t.is_multiple_of(1_000) {
                let _ = measurable(&mut sel.lock().unwrap(), 12_000, t);
            }
            if sel.lock().unwrap().promotion_authorization_due(t)
                && hub.try_promote(1, &sel, &|| t) == Some(Layer::High)
            {
                keyframes.push((t, Layer::High));
                assert!(sel.lock().unwrap().admit(Layer::High, 0, true, t));
                promotes.push(t);
                promoted_once = true;
            }
            if demotes.len() >= 3 {
                break;
            }
            if promoted_once && high_after_promotion_ms < 14 && t >= promotes[0] + 30_000 {
                break;
            }
            t += 100;
        }
        let final_layer = sel.lock().unwrap().current();
        CycleRun {
            demotes,
            clears,
            promotes,
            keyframes,
            final_layer,
        }
    }

    /// Evidência do ciclo High-cara/Low-barata (R1) e da hipótese
    /// que resta: com a janela TWCC recomeçando só após o alívio
    /// observável, a re-promoção exige os 10 s inteiros DEPOIS da
    /// limpeza da pressão (antes ela saía na hora, sobre folga
    /// acumulada sob pressão), porque os sinais na Low (decode
    /// 5 ms limpando a pressão + TWCC com folga) são
    /// indistinguíveis entre "a alta continua cara sob a mesma
    /// carga" e "a pressão melhorou de verdade": as duas
    /// simulações abaixo são idênticas até a primeira re-promoção
    /// e só divergem quando o decode da alta volta a ser
    /// observado. A política autorizada para essa ambiguidade é
    /// o backoff progressivo de retry de decode: a primeira
    /// re-promoção sai normal (prova nova integral pós-alívio);
    /// se a pressão demote-la em até 10 s da primeira entrega, a
    /// próxima tentativa do MESMO peer espera o piso da escada
    /// (30 s da falha), e assim por diante -- a recuperação
    /// genuína (run B) promove uma vez e fica, sem penalidade.
    #[test]
    fn expensive_high_cheap_low_cycle_reearns_twcc_window_after_relief() {
        let run_a = simulate_expensive_high_cheap_low_cycle(16);
        let (demotes_a, clears_a, promotes_a, kfs_a, final_a) = (
            &run_a.demotes,
            &run_a.clears,
            &run_a.promotes,
            &run_a.keyframes,
            run_a.final_layer,
        );
        let run_b = simulate_expensive_high_cheap_low_cycle(5);
        let (demotes_b, clears_b, promotes_b, kfs_b, final_b) = (
            &run_b.demotes,
            &run_b.clears,
            &run_b.promotes,
            &run_b.keyframes,
            run_b.final_layer,
        );
        // Até a primeira re-promoção as duas cargas são
        // indistinguíveis por sinal: mesmos instantes de demote,
        // alívio e promote, mesmos IDRs pedidos (baixa, depois alta).
        assert_eq!(demotes_a[0], demotes_b[0]);
        assert_eq!(clears_a[0], clears_b[0]);
        assert_eq!(promotes_a[0], promotes_b[0], "mesma prova pós-alívio");
        assert_eq!(&kfs_a[..2], &kfs_b[..2], "mesmos keyframes até promover");
        assert_eq!(kfs_a[0], (demotes_a[0], Layer::Low));
        assert_eq!(kfs_a[1], (promotes_a[0], Layer::High));
        // Primeira re-promoção: janela TWCC inteira medida depois
        // da limpeza (grade de 1 s), nunca sobre folga acumulada
        // enquanto a pressão estava ativa -- e sem penalidade,
        // porque a alta inicial era admissão, não promoção.
        let first_window = promotes_a[0] - clears_a[0];
        assert!(
            (LAYER_UP_SUSTAIN_MS..LAYER_UP_SUSTAIN_MS + 2_000).contains(&first_window),
            "janela TWCC pós-alívio medida: {first_window} ms (queria ~{LAYER_UP_SUSTAIN_MS})"
        );
        assert!(
            promotes_a[0] - demotes_a[0] >= 19_000,
            "permanece na baixa: {} ms (10 s de alívio do tracker + janela nova)",
            promotes_a[0] - demotes_a[0]
        );
        // A re-promoção demovida pela pressão ~2 s após a entrega
        // é a 1ª falha rápida: a próxima tentativa só sai no piso
        // da escada (30 s da falha), mesmo com alívio+janela TWCC
        // completos muito antes (~20 s) -- a folga recente não
        // fura o intervalo, só o cumpre sem nova espera depois.
        let retry_gap = promotes_a[1] - demotes_a[1];
        assert!(
            (30_000..31_000).contains(&retry_gap),
            "retry após falha rápida: {retry_gap} ms (queria o piso de 30 s)"
        );
        assert!(
            promotes_a[1] - clears_a[1] >= 19_000,
            "pós-alívio também espera a janela encher dentro do piso"
        );
        // Hipótese restante (mesma carga): o ciclo se repete -- a
        // alta continua a 16 ms, a pressão reativa 2 s após voltar e
        // demote de novo, por várias transições.
        assert_eq!(demotes_a.len(), 3, "ciclo repetido: {demotes_a:?}");
        assert_eq!(promotes_a.len(), 2, "duas re-promoções: {promotes_a:?}");
        assert_eq!(final_a, Layer::Low);
        for (t, layer) in kfs_a {
            assert!(
                demotes_a.contains(t) && *layer == Layer::Low
                    || promotes_a.contains(t) && *layer == Layer::High,
                "todo IDR pedido é de uma transição observada em {t}"
            );
        }
        // Recuperação genuína (pressão melhora): a mesma promoção
        // (com seu keyframe da alta) agora fica -- decode da alta a
        // 5 ms nunca reativa a pressão nos 30 s seguintes.
        assert_eq!(
            demotes_b.len(),
            1,
            "sem nova demote após a recuperação: {demotes_b:?}"
        );
        assert_eq!(promotes_b.len(), 1);
        assert_eq!(final_b, Layer::High);
    }

    /// Uma promoção Low->High entregue em `delivered_ms` e demovida
    /// pela pressão em `pressure_ms`, com o AU decodificável da
    /// baixa completando a demote no mesmo passo e o alívio
    /// liberando o gate em seguida (como o tracker faria na baixa
    /// barata). Relógio sintético único, passado explicitamente.
    fn promo_quick_fail(s: &mut LayerSelector, delivered_ms: u64, pressure_ms: u64) {
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        assert!(s.admit(Layer::High, 0, true, delivered_ms));
        assert_eq!(s.set_decode_pressure(true, pressure_ms), Some(Layer::Low));
        assert!(s.admit(Layer::Low, 0, true, pressure_ms));
        assert_eq!(s.set_decode_pressure(false, pressure_ms), None);
        assert_eq!(s.current(), Layer::Low);
    }

    /// Promoção entregue em 40_000 sobre uma sequência com streak 1
    /// (falha rápida em 5_000, prazo 35_000), forçada para só-baixa
    /// e cancelada de volta para só-alta aguardando o AU
    /// decodificável da retomada, antes de qualquer AU da baixa.
    /// Os retornos de `set_rates` são os IDR devidos (baixa, depois
    /// alta); nenhum AU de retomada foi enfileirado ainda.
    fn promo_forced_low_only_then_high_only_awaiting() -> LayerSelector {
        let mut s = selector_on(Layer::Low, both_rates());
        promo_quick_fail(&mut s, 0, 5_000);
        assert_eq!(s.promo_fail_streak, 1);
        assert_eq!(s.promo_retry_after_ms, Some(35_000));
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        assert!(s.admit(Layer::High, 0, true, 40_000));
        assert!(s.promo_attempt_open);
        assert_eq!(s.promo_first_au_ms, Some(40_000));
        assert_eq!(s.high_since_ms, Some(40_000));
        // Só-baixa forçada pula `begin_switch`: a stint e a
        // tentativa antigas não podem sobreviver à transição, e a
        // sequência (streak/prazo) segue intacta -- rates nunca conta.
        assert_eq!(
            s.set_rates(LayerRates {
                high_kbps: None,
                low_kbps: Some(2_500),
            }),
            Some(Layer::Low),
            "IDR da baixa devido na transição forçada"
        );
        assert_eq!(s.current(), Layer::High, "troca só completa no AU da baixa");
        assert_eq!(s.effective(), Layer::Low);
        assert_eq!(s.high_since_ms, None, "stint interrompida não herda");
        assert!(!s.high_pressure_seen);
        assert!(!s.promo_attempt_open, "tentativa resolvida sem contar");
        assert_eq!(s.promo_first_au_ms, None);
        assert_eq!(s.promo_fail_streak, 1, "rates não mexem na sequência");
        assert_eq!(s.promo_retry_after_ms, Some(35_000));
        // Só-alta antes do AU da baixa: cancela a descida forçada e
        // deve um IDR da alta; só o AU decodificável enfileirado
        // reabre a cadeia (caminho já existente da retomada via
        // `awaiting_decodable`).
        assert_eq!(
            s.set_rates(LayerRates {
                high_kbps: Some(9_000),
                low_kbps: None,
            }),
            Some(Layer::High),
            "IDR da alta devido no cancelamento"
        );
        assert_eq!(s.current(), Layer::High);
        assert_eq!(s.pending, None);
        assert!(s.awaiting_decodable);
        assert_eq!(s.high_since_ms, None);
        assert!(!s.promo_attempt_open);
        assert_eq!(s.promo_first_au_ms, None);
        s
    }

    /// Escada progressiva da política autorizada: falhas rápidas
    /// consecutivas do mesmo peer esperam 30/60/120/240 s e então
    /// o teto de 300 s (duas vezes conferido), sempre contados do
    /// instante da falha. Peer novo parte sem penalidade.
    #[test]
    fn decode_promo_quick_failures_ladder_30_60_120_240_300_cap() {
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(s.promo_fail_streak, 0, "peer novo sem penalidade");
        assert_eq!(s.promo_retry_after_ms, None);
        let expected = [30_000u64, 60_000, 120_000, 240_000, 300_000, 300_000];
        let mut t = 0u64;
        for (i, backoff) in expected.iter().enumerate() {
            let pressure = t + 5_000; // 5 s após a entrega: dentro da janela
            promo_quick_fail(&mut s, t, pressure);
            assert_eq!(s.promo_fail_streak, i as u32 + 1, "sequência de falhas");
            assert_eq!(
                s.promo_retry_after_ms,
                Some(pressure + backoff),
                "{}ª falha rápida espera {} ms a partir da falha",
                i + 1,
                backoff
            );
            // Um tick no prazo não mexe no prazo nem troca nada.
            t = pressure + backoff;
            assert_eq!(s.tick(t), None);
            assert_eq!(s.promo_retry_after_ms, Some(t));
        }
    }

    /// Fronteiras da contagem: só a pressão que demote uma
    /// promoção já entregue em até 10 s conta. Exatamente 10 s
    /// conta; 10_001 ms não (nem sucesso nem falha); interromper
    /// a alta aos 30 s pela pressão mantém a sequência sem novo
    /// prazo; demote por BWE, cancelamento por rates antes da
    /// entrega e a alta de admissão nunca contam.
    #[test]
    fn decode_promo_fail_window_boundaries_and_non_counting_interruptions() {
        // Exatamente na borda dos 10 s: conta.
        let mut s = selector_on(Layer::Low, both_rates());
        promo_quick_fail(&mut s, 100_000, 110_000);
        assert_eq!(s.promo_fail_streak, 1, "10 s cravados contam");
        assert_eq!(s.promo_retry_after_ms, Some(140_000));
        // 10_001 ms após a entrega: demote, mas não conta nem zera.
        let mut s = selector_on(Layer::Low, both_rates());
        promo_quick_fail(&mut s, 100_000, 110_001);
        assert_eq!(s.promo_fail_streak, 0, "fora da janela não é falha rápida");
        assert_eq!(s.promo_retry_after_ms, None);
        // Sequência com uma falha: interromper a alta aos 30 s
        // (fora da janela, antes dos 60 s) pela pressão não soma
        // nem recupera -- o prazo anterior segue o único vigente.
        let mut s = selector_on(Layer::Low, both_rates());
        promo_quick_fail(&mut s, 0, 5_000);
        assert_eq!(s.promo_retry_after_ms, Some(35_000));
        promo_quick_fail(&mut s, 40_000, 70_000);
        assert_eq!(
            s.promo_fail_streak, 1,
            "interrupção aos 30 s não é sucesso nem falha"
        );
        assert_eq!(s.promo_retry_after_ms, Some(35_000), "sem prazo novo");
        // Demote por BWE 5 s após a entrega: nunca conta.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        assert!(s.admit(Layer::High, 0, true, 200_000));
        assert_eq!(measurable(&mut s, 1_000, 200_000), None);
        assert_eq!(
            measurable(&mut s, 1_000, 202_000),
            Some(Layer::Low),
            "2 s abaixo da alta demove por BWE"
        );
        assert!(s.admit(Layer::Low, 0, true, 202_000));
        assert_eq!(s.promo_fail_streak, 0, "BWE não conta");
        assert_eq!(s.promo_retry_after_ms, None);
        assert!(!s.promo_attempt_open);
        // Cancelamento por rates (alta sobe) antes da entrega: nunca conta.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        assert_eq!(
            s.set_rates(LayerRates {
                high_kbps: Some(16_000),
                low_kbps: Some(2_500),
            }),
            Some(Layer::Low)
        );
        assert_eq!(s.promo_fail_streak, 0, "rates não contam");
        assert_eq!(s.promo_retry_after_ms, None);
        assert!(!s.promo_attempt_open);
        // Pressão antes da entrega (promoção pendente): nunca conta.
        let mut s = selector_on(Layer::Low, both_rates());
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        assert_eq!(s.set_decode_pressure(true, 3_000), Some(Layer::Low));
        assert_eq!(
            s.promo_fail_streak, 0,
            "bloqueio antes da entrega não conta"
        );
        assert_eq!(s.promo_retry_after_ms, None);
        // Alta de admissão demovida pela pressão: nunca conta.
        let mut s = selector_on(Layer::High, both_rates());
        assert_eq!(s.set_decode_pressure(true, 5_000), Some(Layer::Low));
        assert!(s.admit(Layer::Low, 0, true, 5_000));
        assert_eq!(s.promo_fail_streak, 0, "admissão não é promoção");
        assert_eq!(s.promo_retry_after_ms, None);
    }

    /// Recuperação: 60 s contínuos de alta desde a primeira
    /// entrega, sem nova pressão, zeram a sequência (a escada
    /// recomeça do piso); 59_999 ms ainda não bastam. Pressão
    /// aplicada durante a stint (gate retido sem baixa) impede a
    /// recuperação daquela stint e, sem demote, nunca conta.
    #[test]
    fn decode_promo_stable_high_60s_recovers_and_pressure_in_stint_blocks_it() {
        let mut s = selector_on(Layer::Low, both_rates());
        promo_quick_fail(&mut s, 0, 5_000);
        promo_quick_fail(&mut s, 40_000, 45_000);
        assert_eq!(s.promo_fail_streak, 2);
        assert_eq!(s.promo_retry_after_ms, Some(105_000));
        // Terceira promoção entregue em 110_000, estável desde então.
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        assert!(s.admit(Layer::High, 0, true, 110_000));
        assert_eq!(s.tick(169_999), None);
        assert_eq!(
            s.promo_fail_streak, 2,
            "59_999 ms de alta estável não recuperam"
        );
        assert_eq!(s.tick(170_000), None);
        assert_eq!(
            s.promo_fail_streak, 0,
            "60 s contínuos recuperam a sequência"
        );
        assert_eq!(s.promo_retry_after_ms, None);
        assert!(!s.promo_attempt_open);
        // Pressão tardia demove sem contar contra a sequência
        // recuperada, e a escada recomeça do primeiro degrau.
        assert_eq!(s.set_decode_pressure(true, 175_000), Some(Layer::Low));
        assert!(s.admit(Layer::Low, 0, true, 175_000));
        assert_eq!(s.set_decode_pressure(false, 175_000), None);
        assert_eq!(s.promo_fail_streak, 0);
        promo_quick_fail(&mut s, 180_000, 185_000);
        assert_eq!(s.promo_fail_streak, 1);
        assert_eq!(
            s.promo_retry_after_ms,
            Some(215_000),
            "piso da escada de novo"
        );
        // Pressão na stint sem baixa para demotar: sem contagem e
        // sem recuperação naquela stint, por mais longa que seja.
        let mut s = selector_on(Layer::Low, both_rates());
        promo_quick_fail(&mut s, 0, 5_000);
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        assert!(s.admit(Layer::High, 0, true, 40_000));
        assert_eq!(
            s.set_rates(LayerRates {
                high_kbps: Some(9_000),
                low_kbps: None,
            }),
            None,
            "fallback só-alta: a alta vigente fica"
        );
        assert_eq!(
            s.set_decode_pressure(true, 45_000),
            None,
            "sem baixa, sem demote"
        );
        assert_eq!(s.promo_fail_streak, 1, "sem demote não há contagem");
        assert_eq!(s.tick(101_000), None);
        assert_eq!(s.promo_fail_streak, 1, "pressão na stint impede os 60 s");
        assert_eq!(
            s.set_rates(both_rates()),
            Some(Layer::Low),
            "gate retido demove"
        );
        assert!(s.admit(Layer::Low, 0, true, 101_000));
        assert_eq!(
            s.promo_fail_streak, 1,
            "demote de fallback também não conta"
        );
    }

    /// Retomada de alta por cancelamento de demote aguardando
    /// decodificável: `begin_switch(Low)` limpa o relógio da stint;
    /// o primeiro AU decodificável da alta reabre a cadeia e abre
    /// outro período contínuo de 60 s -- sem virar promoção
    /// voluntária (nunca conta como falha rápida).
    #[test]
    fn decode_promo_cancelled_bwe_demote_resumes_high_and_restarts_recovery_clock() {
        let resumed_high = || {
            let mut s = selector_on(Layer::Low, both_rates());
            promo_quick_fail(&mut s, 0, 5_000);
            assert_eq!(s.promo_fail_streak, 1);
            assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
            assert!(s.admit(Layer::High, 0, true, 40_000));
            assert_eq!(measurable(&mut s, 1_000, 40_000), None);
            assert_eq!(measurable(&mut s, 1_000, 42_000), Some(Layer::Low));
            assert_eq!(s.high_since_ms, None, "o demote encerra a stint");
            // A baixa some antes do primeiro AU dela: `set_rates`
            // cancela a descida de volta à alta aguardando.
            assert_eq!(
                s.set_rates(LayerRates {
                    high_kbps: Some(9_000),
                    low_kbps: None,
                }),
                Some(Layer::High)
            );
            assert!(s.awaiting_decodable);
            assert!(!s.admit(Layer::High, 0, false, 43_000), "P barrado");
            assert!(s.admit(Layer::High, 0, true, 44_000), "cadeia reabre");
            s
        };
        let mut s = resumed_high();
        assert_eq!(s.current(), Layer::High);
        assert!(!s.awaiting_decodable);
        assert_eq!(s.high_since_ms, Some(44_000), "relógio desde a retomada");
        assert!(!s.promo_attempt_open, "retomada não é promoção voluntária");
        assert_eq!(s.promo_first_au_ms, None, "sem herdar a entrega antiga");
        assert_eq!(s.tick(103_999), None);
        assert_eq!(
            s.promo_fail_streak, 1,
            "59_999 ms desde a retomada não recuperam"
        );
        assert_eq!(s.promo_retry_after_ms, Some(35_000));
        assert_eq!(s.tick(104_000), None);
        assert_eq!(s.promo_fail_streak, 0, "60 s desde a retomada recuperam");
        assert_eq!(s.promo_retry_after_ms, None);
        // Logo após retomar, pressão demove sem contar: não foi
        // promoção voluntária, mesmo a 5 s da reabertura.
        let mut s = resumed_high();
        assert_eq!(s.set_rates(both_rates()), None);
        assert_eq!(s.set_decode_pressure(true, 49_000), Some(Layer::Low));
        assert_eq!(s.promo_fail_streak, 1, "retomada forçada nunca conta");
        assert_eq!(s.promo_retry_after_ms, Some(35_000), "sem prazo novo");
    }

    /// Transição forçada só-baixa (achado agy): a retomada cancelada
    /// antes do AU da baixa não herda o carimbo da stint interrompida.
    /// Esperando o decodificável, os 60 s da promoção antiga
    /// (40_000) não zeram a sequência em 100_000; com a retomada
    /// enfileirada em 45_000, a fronteira real é 105_000.
    #[test]
    fn decode_promo_forced_low_only_does_not_recover_while_awaiting_or_early_after_resume() {
        let mut s = promo_forced_low_only_then_high_only_awaiting();
        assert!(
            !s.admit(Layer::High, 0, false, 44_500),
            "P barrado enquanto awaiting"
        );
        assert_eq!(s.tick(100_000), None);
        assert_eq!(
            s.promo_fail_streak, 1,
            "100_000 esperando não recupera pela stint antiga"
        );
        assert_eq!(s.promo_retry_after_ms, Some(35_000));
        assert_eq!(s.high_since_ms, None, "tick não carimba stint nova");
        // Instância distinta (relógio monotônico): a retomada em
        // 45_000 carimba a stint só nesse AU enfileirado, e a
        // recuperação só sai 60 s DEPOIS dela.
        let mut s = promo_forced_low_only_then_high_only_awaiting();
        assert!(s.admit(Layer::High, 0, true, 45_000), "cadeia reabre");
        assert!(!s.awaiting_decodable);
        assert_eq!(
            s.high_since_ms,
            Some(45_000),
            "relógio desde a retomada, não desde a promoção"
        );
        assert!(!s.promo_attempt_open);
        assert_eq!(s.promo_first_au_ms, None);
        assert!(!s.high_pressure_seen);
        assert_eq!(s.tick(104_999), None);
        assert_eq!(
            s.promo_fail_streak, 1,
            "59_999 ms desde a retomada não recuperam"
        );
        assert_eq!(s.promo_retry_after_ms, Some(35_000));
        assert_eq!(s.tick(105_000), None);
        assert_eq!(s.promo_fail_streak, 0, "60 s desde a retomada recuperam");
        assert_eq!(s.promo_retry_after_ms, None);
    }

    /// Transição forçada só-baixa (achado agy), teste distinto: a
    /// baixa reaparece e a pressão em 49_000 demove sem contar --
    /// nem com a retomada já enfileirada (9 s após a entrega antiga
    /// de 40_000, que pela leitura velha contaria), nem enquanto a
    /// retomada ainda é devida via `awaiting_decodable`.
    #[test]
    fn decode_promo_forced_low_only_resume_pressure_at_49s_never_counts() {
        let mut s = promo_forced_low_only_then_high_only_awaiting();
        assert!(s.admit(Layer::High, 0, true, 45_000));
        assert_eq!(
            s.set_rates(both_rates()),
            None,
            "baixa reaparece, a alta vigente fica"
        );
        assert_eq!(
            s.set_decode_pressure(true, 49_000),
            Some(Layer::Low),
            "IDR da baixa devido na demote por pressão"
        );
        assert_eq!(
            s.promo_fail_streak, 1,
            "retomada forçada nunca conta como falha rápida"
        );
        assert_eq!(s.promo_retry_after_ms, Some(35_000), "sem prazo novo");
        assert!(s.admit(Layer::Low, 0, true, 49_000));
        assert_eq!(s.current(), Layer::Low);
        assert_eq!(s.promo_fail_streak, 1);
        assert_eq!(s.promo_retry_after_ms, Some(35_000));
        // Ainda awaiting, sem AU de retomada: idem.
        let mut s = promo_forced_low_only_then_high_only_awaiting();
        assert_eq!(s.set_rates(both_rates()), None);
        assert!(s.awaiting_decodable);
        assert_eq!(s.set_decode_pressure(true, 49_000), Some(Layer::Low));
        assert_eq!(
            s.promo_fail_streak, 1,
            "tentativa antiga não conta mesmo awaiting"
        );
        assert_eq!(s.promo_retry_after_ms, Some(35_000), "sem prazo novo");
        assert!(!s.promo_attempt_open);
        assert_eq!(s.promo_first_au_ms, None);
    }

    /// Timestamps incoerentes nunca contam nem recuperam:
    /// pressão antes da entrega (`checked_sub`) não é falha
    /// rápida, e tick anterior ao carimbo da stint não recupera.
    #[test]
    fn decode_promo_incoherent_timestamps_never_count_or_recover() {
        let mut s = selector_on(Layer::Low, both_rates());
        promo_quick_fail(&mut s, 0, 5_000);
        assert_eq!(s.begin_switch(Layer::High), Some(Layer::High));
        assert!(s.admit(Layer::High, 0, true, 100_000));
        assert_eq!(s.tick(99_999), None);
        assert_eq!(
            s.promo_fail_streak, 1,
            "tick anterior à entrega não recupera"
        );
        assert_eq!(s.set_decode_pressure(true, 99_000), Some(Layer::Low));
        assert_eq!(s.promo_fail_streak, 1, "antes da entrega não conta");
        assert_eq!(s.promo_retry_after_ms, Some(35_000));
    }

    /// O gate de retry no `try_promote`, em composição com as
    /// travas existentes: dentro do prazo nenhuma autorização
    /// sai (a prova TWCC completa e fresca é mantida); no prazo
    /// exato quem decide volta a ser o orçamento medido; a
    /// entrega do primeiro AU decodificável fecha a promoção.
    #[test]
    fn decode_promo_retry_gate_blocks_until_deadline_then_budget_decides() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {})); // orçamento 14_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (rx, q, _kf, info) =
            fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        // Falha rápida sintética: entregue em 0, demovida em 5_000;
        // piso de 30 s -> retry_after 35_000.
        promo_quick_fail(&mut sel.lock().unwrap(), 0, 5_000);
        assert_eq!(sel.lock().unwrap().promo_retry_after_ms, Some(35_000));
        // Folga TWCC recente: a prova completa em 15_000 (janela
        // nova pós-alívio) e segue fresca até o prazo, como o loop
        // real semeando mensuráveis -- dentro do prazo, nada sai.
        assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 5_000), None);
        assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 10_000), None);
        assert_eq!(
            measurable(&mut sel.lock().unwrap(), 12_000, 15_000),
            Some(Layer::High)
        );
        for t in [20_000, 25_000, 30_000, 34_000] {
            assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, t), None);
        }
        assert!(
            sel.lock().unwrap().promotion_ready,
            "prova completa e fresca"
        );
        assert_eq!(
            hub.try_promote(1, &sel, &|| 34_999),
            None,
            "1 ms antes do prazo o retry segura"
        );
        assert!(
            sel.lock().unwrap().promotion_ready,
            "a trava de retry não gasta a prova"
        );
        // No prazo exato, o orçamento volta a mandar: 12_000 de
        // upload (8_400 de orçamento) não comportam a alta de
        // 9_000 sozinha; restaurado 20_000, autoriza.
        *hub.upload_kbps.lock().unwrap() = 12_000;
        assert_eq!(
            hub.try_promote(1, &sel, &|| 35_000),
            None,
            "orçamento insuficiente"
        );
        *hub.upload_kbps.lock().unwrap() = 20_000;
        assert_eq!(
            hub.try_promote(1, &sel, &|| 35_000),
            Some(Layer::High),
            "vencido o prazo, a prova recente promove"
        );
        // Entrega: P da alta barrado na troca; o IDR+SPS/PPS fecha.
        hub.send_video_layer(au_bytes(71, false), 100, false, Layer::High, 0);
        assert!(drain_video(&rx).is_empty(), "P da alta barrado na troca");
        q.store(0, Relaxed);
        let hi_dec = au_bytes(72, true);
        hub.send_video_layer(hi_dec.clone(), 100, true, Layer::High, 0);
        assert_eq!(drain_video(&rx), vec![hi_dec.to_vec()]);
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("alta"));
        assert_eq!(sel.lock().unwrap().current(), Layer::High);
    }

    /// Filtro local de prazo: antes do deadline o loop nem chama
    /// o hub (prova intacta); chamado diretamente, o hub segue
    /// revalidando sob seus locks e só autoriza no prazo.
    #[test]
    fn decode_promo_local_filter_defers_hub_until_deadline_and_hub_revalidates() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {})); // orçamento 14_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        promo_quick_fail(&mut sel.lock().unwrap(), 0, 5_000);
        assert!(
            !sel.lock().unwrap().promotion_authorization_due(100_000),
            "sem prova, nada devido"
        );
        assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 5_000), None);
        assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 10_000), None);
        assert_eq!(
            measurable(&mut sel.lock().unwrap(), 12_000, 15_000),
            Some(Layer::High)
        );
        for t in [20_000, 25_000, 30_000] {
            assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, t), None);
        }
        {
            let s = sel.lock().unwrap();
            assert!(s.promotion_ready);
            assert!(
                !s.promotion_authorization_due(34_999),
                "antes do prazo, sem hub"
            );
            assert!(s.promotion_authorization_due(35_000), "no prazo, devido");
            assert!(s.promotion_ready, "ler o filtro não gasta a prova");
        }
        assert_eq!(
            hub.try_promote(1, &sel, &|| 34_999),
            None,
            "hub revalida sob lock"
        );
        assert!(sel.lock().unwrap().promotion_ready, "prova mantida");
        assert_eq!(
            hub.try_promote(1, &sel, &|| 35_000),
            Some(Layer::High),
            "no prazo o hub autoriza"
        );
    }

    /// Isolamento por peer: a penalidade de um espectador nunca
    /// atrasa o outro, e um peer novo (sem sequência) promove na
    /// primeira prova; o penalizado só volta no seu prazo e com
    /// prova TWCC fresca própria.
    #[test]
    fn decode_promo_backoff_is_isolated_and_new_peer_unpenalized() {
        let hub = Hub::new(9_000, 40_000, 5, Arc::new(|| {})); // orçamento 28_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        let sel_a = hub.peers.lock().unwrap()[0].layer_sel.clone();
        let sel_b = hub.peers.lock().unwrap()[1].layer_sel.clone();
        promo_quick_fail(&mut sel_a.lock().unwrap(), 0, 5_000);
        // Ambos com prova TWCC fresca completa em 16_000.
        for sel in [&sel_a, &sel_b] {
            assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 6_000), None);
            assert_eq!(measurable(&mut sel.lock().unwrap(), 12_000, 11_000), None);
            assert_eq!(
                measurable(&mut sel.lock().unwrap(), 12_000, 16_000),
                Some(Layer::High)
            );
        }
        assert_eq!(
            hub.try_promote(1, &sel_a, &|| 20_000),
            None,
            "A está no retry da própria falha"
        );
        assert_eq!(
            hub.try_promote(2, &sel_b, &|| 20_000),
            Some(Layer::High),
            "B, sem sequência, promove na primeira prova"
        );
        assert!(sel_b.lock().unwrap().admit(Layer::High, 0, true, 20_000));
        assert_eq!(
            sel_a.lock().unwrap().current(),
            Layer::Low,
            "A segue na baixa"
        );
        assert_eq!(sel_a.lock().unwrap().promo_retry_after_ms, Some(35_000));
        // A só promove com o prazo vencido E prova fresca nova
        // (a de 16_000 expirou): janela TWCC própria de 34_000..
        assert_eq!(measurable(&mut sel_a.lock().unwrap(), 12_000, 34_000), None);
        assert_eq!(measurable(&mut sel_a.lock().unwrap(), 12_000, 39_000), None);
        assert_eq!(
            measurable(&mut sel_a.lock().unwrap(), 12_000, 44_000),
            Some(Layer::High)
        );
        assert_eq!(hub.try_promote(1, &sel_a, &|| 44_000), Some(Layer::High));
        assert_eq!(sel_b.lock().unwrap().current(), Layer::High, "B intacto");
    }

    /// Simulação sintética sustentada: duas sessões com a mesma
    /// carga do achado R1 (decode 16 ms na alta, 5 ms na baixa,
    /// TWCC sempre suficiente), 30 min sintéticos sem espera real.
    /// A sessão A começa em 0; a B entra aos 600 s, fresca. Cada
    /// passo espelha os caminhos reais: amostras do tracker do
    /// espectador -> pressão no seletor, AU decodificável
    /// fechando a troca no mesmo passo, mensuráveis TWCC a cada
    /// 1 s e autorização tentada a cada volta como no `run_peer`.
    struct PromoSim {
        sel: Arc<Mutex<LayerSelector>>,
        tracker: crate::stats::DecodePressureTracker,
        demotes: Vec<u64>,
        promotes: Vec<u64>,
        keyframes: Vec<(u64, Layer)>,
    }

    impl PromoSim {
        fn new(sel: Arc<Mutex<LayerSelector>>) -> Self {
            Self {
                sel,
                tracker: crate::stats::DecodePressureTracker::new(),
                demotes: Vec::new(),
                promotes: Vec::new(),
                keyframes: Vec::new(),
            }
        }

        fn step(&mut self, hub: &Hub, id: u64, t: u64, t0: Instant) {
            let cost_ms = match self.sel.lock().unwrap().current() {
                Layer::High => 16,
                Layer::Low => 5,
            };
            if let Some(active) = self.tracker.on_sample(
                Some(Duration::from_millis(cost_ms)),
                t0 + Duration::from_millis(t),
            ) {
                if active {
                    let owed = self.sel.lock().unwrap().set_decode_pressure(true, t);
                    if let Some(layer) = owed {
                        self.keyframes.push((t, layer));
                        assert!(self.sel.lock().unwrap().admit(layer, 0, true, t));
                        self.demotes.push(t);
                    }
                } else {
                    assert_eq!(self.sel.lock().unwrap().set_decode_pressure(false, t), None);
                }
            }
            if t.is_multiple_of(1_000) {
                let _ = measurable(&mut self.sel.lock().unwrap(), 12_000, t);
            }
            if self.sel.lock().unwrap().promotion_authorization_due(t)
                && hub.try_promote(id, &self.sel, &|| t) == Some(Layer::High)
            {
                self.keyframes.push((t, Layer::High));
                assert!(self.sel.lock().unwrap().admit(Layer::High, 0, true, t));
                self.promotes.push(t);
            }
        }

        /// Intervalos entre cada demote e a promoção seguinte.
        fn retry_gaps(&self) -> Vec<u64> {
            self.promotes
                .iter()
                .zip(self.demotes.iter())
                .map(|(p, d)| p - d)
                .collect()
        }
    }

    #[test]
    fn decode_promo_backoff_ladder_over_thirty_synthetic_minutes_two_sessions() {
        let hub = Hub::new(9_000, 40_000, 5, Arc::new(|| {})); // orçamento 28_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let _ = fake_peer(&hub, 2, selector_on(Layer::High, both_rates()), true, None);
        let sel_a = hub.peers.lock().unwrap()[0].layer_sel.clone();
        let sel_b = hub.peers.lock().unwrap()[1].layer_sel.clone();
        let t0 = Instant::now();
        let mut a = PromoSim::new(sel_a);
        let mut b = PromoSim::new(sel_b);
        let mut t = 0u64;
        while t <= 1_800_000 {
            a.step(&hub, 1, t, t0);
            if t >= 600_000 {
                b.step(&hub, 2, t, t0);
            }
            t += 100;
        }
        // A: a primeira promoção sai pela prova normal (a alta
        // inicial era admissão); daí em diante cada falha rápida
        // (~2 s após a entrega) espaça a próxima tentativa pela
        // escada inteira, com o teto de 300 s repetido até o fim
        // dos 30 min -- tentativas seguem acontecendo, sem virar
        // permanentes nem reverter ao ciclo rápido de ~20 s.
        let gaps_a = a.retry_gaps();
        assert!(
            gaps_a.len() >= 7,
            "tentativas possíveis em 30 min: {} intervalos {gaps_a:?}",
            gaps_a.len()
        );
        for (gap, expected) in gaps_a[1..].iter().zip(
            [30_000u64, 60_000, 120_000, 240_000]
                .iter()
                .chain(std::iter::repeat(&300_000u64)),
        ) {
            assert!(
                (*expected..*expected + 1_000).contains(gap),
                "intervalo {gap} ms (queria ~{expected} ms)"
            );
        }
        // B entrou fresca aos 600 s, quando A já estava no teto:
        // seus dois primeiros intervalos são os pisos da escada
        // nova, sem herdar a penalidade da sessão A.
        let gaps_b = b.retry_gaps();
        assert!(gaps_b.len() >= 3, "B cicla por conta própria: {gaps_b:?}");
        assert!(
            (30_000..31_000).contains(&gaps_b[1]),
            "primeiro retry de B: {} ms",
            gaps_b[1]
        );
        assert!(
            (60_000..61_000).contains(&gaps_b[2]),
            "segundo retry de B: {} ms",
            gaps_b[2]
        );
        assert!(b.demotes[0] >= 600_000, "B só existe a partir dos 600 s");
        // IDRs: exatamente um pedido por transição observada, da
        // camada da transição, nunca um a mais (sem sondagem
        // temporizada por baixo do backoff).
        for sim in [&a, &b] {
            assert_eq!(
                sim.keyframes.len(),
                sim.demotes.len() + sim.promotes.len(),
                "um IDR por transição"
            );
            for (t, layer) in &sim.keyframes {
                assert!(
                    sim.demotes.contains(t) && *layer == Layer::Low
                        || sim.promotes.contains(t) && *layer == Layer::High,
                    "IDR sem transição em {t}"
                );
            }
        }
    }

    /// Sem sondagem temporizada nem teto: 16 ms de decode inalterados
    /// por 2 h sintéticas (muito além de qualquer teto de 30 min)
    /// nunca tornam uma promoção devida -- nem uma única vez -- e o
    /// sink do espectador não reenvia nada sob condições idênticas.
    /// O retorno é só por alívio observável: 5 ms sustentados
    /// limpam o sinal na borda de 10 s, e então headroom TWCC
    /// fresco + orçamento + AU decodificável promovem.
    #[test]
    fn decode_gate_has_no_timed_reprobe_beyond_two_hours_and_recovers_on_relief() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (rx, q, _kf, info) =
            fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        // Lado do espectador com as peças reais: tracker + sink;
        // lado do host com parse/dedupe reais do canal.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tracker = crate::stats::DecodePressureTracker::new();
        let mut sink = crate::viewer::PressureSink::new("0123456789ab".into());
        let mut receiver = DecodePressureReceiver::default();
        let mut edge = None;
        for ms in (0..=2_000).step_by(100) {
            edge = tracker.on_sample(Some(Duration::from_millis(16)), at(ms));
        }
        assert_eq!(edge, Some(true), "16 ms sustentados ativam");
        sink.offer(true);
        let on = sink.pending().expect("on retido para o canal");
        {
            let mut s = sel.lock().unwrap();
            assert_eq!(
                apply_decode_pressure(&mut receiver, &mut s, on.text.as_bytes(), false, 2_000),
                None,
                "já na baixa: só arma o gate"
            );
            assert!(s.decode_pressure);
        }
        sink.mark_sent(&on);
        assert_eq!(sink.pending(), None);
        // 2 h sintéticas a 16 ms, com headroom TWCC fresco o tempo
        // todo: nenhuma promoção devida, nenhuma borda nova.
        let mut now_ms = 4_000u64;
        while now_ms <= 7_200_000 {
            {
                let mut s = sel.lock().unwrap();
                assert_eq!(measurable(&mut s, 12_000, now_ms), None);
                assert!(!s.promotion_ready, "gate segura em {now_ms} ms");
                assert_eq!(s.effective(), Layer::Low);
            }
            assert_eq!(
                tracker.on_sample(Some(Duration::from_millis(16)), at(now_ms)),
                None
            );
            assert!(tracker.active());
            now_ms += 4_000;
        }
        assert_eq!(
            sink.pending(),
            None,
            "sem reenvio periódico sob condições idênticas"
        );
        for checkpoint in [1_800_000u64, 3_600_000, 7_200_000] {
            assert_eq!(
                hub.try_promote(1, &sel, &|| checkpoint),
                None,
                "além do teto de 30 min e em 2 h: nada devido"
            );
        }
        // Alívio observável: 5 ms sustentados limpam em exatamente
        // 10 s de amostras abaixo do limiar.
        let mut edge = None;
        for k in 1..=101u64 {
            edge = tracker.on_sample(Some(Duration::from_millis(5)), at(7_200_000 + k * 100));
            if k < 101 {
                assert_eq!(edge, None, "{k} amostras de alívio ainda não limpam");
            }
        }
        assert_eq!(edge, Some(false));
        sink.offer(false);
        let off = sink.pending().expect("off de recuperação");
        assert_eq!((off.seq, off.active), (2, false));
        {
            let mut s = sel.lock().unwrap();
            assert_eq!(
                apply_decode_pressure(&mut receiver, &mut s, off.text.as_bytes(), false, 7_210_100),
                None,
                "limpar o gate sozinho não troca nada"
            );
            assert!(!s.decode_pressure);
            assert_eq!(s.effective(), Layer::Low);
        }
        sink.mark_sent(&off);
        assert_eq!(sink.pending(), None);
        // Headroom fresco: a lacuna do alívio reinicia a janela
        // TWCC, que exige seus 10 s inteiros de novo.
        let fresh = 7_210_100u64;
        for offset in [0u64, 4_000, 8_000] {
            assert_eq!(
                measurable(&mut sel.lock().unwrap(), 12_000, fresh + offset),
                None
            );
            assert!(!sel.lock().unwrap().promotion_ready);
        }
        assert_eq!(
            measurable(&mut sel.lock().unwrap(), 12_000, fresh + 10_000),
            Some(Layer::High)
        );
        assert!(sel.lock().unwrap().promotion_ready);
        assert_eq!(
            hub.try_promote(1, &sel, &|| fresh + 10_000),
            Some(Layer::High)
        );
        hub.send_video_layer(au_bytes(61, false), 100, false, Layer::High, 0);
        assert!(drain_video(&rx).is_empty(), "P da alta barrado na troca");
        q.store(0, Relaxed);
        let hi_dec = au_bytes(62, true);
        hub.send_video_layer(hi_dec.clone(), 100, true, Layer::High, 0);
        assert_eq!(drain_video(&rx), vec![hi_dec.to_vec()]);
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("alta"));
        assert_eq!(sel.lock().unwrap().current(), Layer::High);
    }

    #[test]
    fn decode_pressure_gate_and_isolation_hold_under_load() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (rx_a, q_a, kf_a, _) =
            fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let (rx_b, q_b, _, _) =
            fake_peer(&hub, 2, selector_on(Layer::High, both_rates()), true, None);
        let sel_a = hub.peers.lock().unwrap()[0].layer_sel.clone();
        assert_eq!(
            sel_a.lock().unwrap().set_decode_pressure(true, 0),
            Some(Layer::Low)
        );
        // Sob carga: fila de A cheia derruba até o IDR decodificável da
        // baixa (não completa a troca) e arma a recuperação; B, saudável,
        // segue recebendo a alta sem falhar uma unidade.
        q_a.store(MAX_QUEUED_VIDEO, Relaxed);
        let lo_dec = au_bytes(31, true);
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert!(
            drain_video(&rx_a).is_empty(),
            "IDR derrubado pela fila cheia"
        );
        assert!(kf_a.load(Relaxed), "A marca a própria reaquisição");
        let hi_p = au_bytes(32, false);
        hub.send_video_layer(hi_p.clone(), 100, false, Layer::High, 0);
        assert_eq!(
            drain_video(&rx_b),
            vec![hi_p.to_vec()],
            "B isolado da carga"
        );
        // Espaço liberado não reabre o gate: só AU decodificável da baixa
        // efetiva destrava A — P da baixa continua barrado.
        q_a.store(0, Relaxed);
        q_b.store(0, Relaxed);
        hub.send_video_layer(au_bytes(33, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx_a).is_empty(), "gate mantido sob carga");
        let hi_p2 = au_bytes(34, false);
        hub.send_video_layer(hi_p2.clone(), 100, false, Layer::High, 0);
        assert_eq!(drain_video(&rx_b), vec![hi_p2.to_vec()]);
        assert!(
            sel_a.lock().unwrap().decode_pressure,
            "gate segue até o sinal limpar"
        );
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx_a), vec![lo_dec.to_vec()]);
        q_a.store(0, Relaxed);
        let lo_p = au_bytes(35, false);
        hub.send_video_layer(lo_p.clone(), 100, false, Layer::Low, 0);
        assert_eq!(
            drain_video(&rx_a),
            vec![lo_p.to_vec()],
            "cadeia da baixa retomada no decodificável"
        );
    }

    #[test]
    fn decode_pressure_single_layer_fallback_holds_gate_without_switch() {
        // Só a baixa existe (fallback software): pressão não deve nada e
        // a promoção segue impossível pela disponibilidade real.
        let low_only = LayerRates {
            high_kbps: None,
            low_kbps: Some(2_500),
        };
        let mut s = selector_on(Layer::Low, low_only);
        assert_eq!(s.set_decode_pressure(true, 0), None);
        assert!(s.decode_pressure);
        assert_eq!(s.effective(), Layer::Low);
        assert_eq!(s.set_decode_pressure(false, 0), None);
        // Só a alta existe: não há 720p30 para pedir — gate fica armado
        // sem troca, e quando a baixa aparece a avaliação a bloqueia.
        let high_only = LayerRates {
            high_kbps: Some(9_000),
            low_kbps: None,
        };
        let mut s = selector_on(Layer::High, high_only);
        assert_eq!(s.set_decode_pressure(true, 0), None);
        assert!(s.decode_pressure);
        assert_eq!(
            s.effective(),
            Layer::High,
            "sem camada, sem troca inventada"
        );
        assert_eq!(
            s.set_rates(both_rates()),
            Some(Layer::Low),
            "baixa aparece: o gate retido demote na hora, sem depender de TWCC"
        );
        assert_eq!(s.effective(), Layer::Low);
        assert!(
            !s.admit(Layer::High, 0, true, 0),
            "alta barrada até o AU decodificável da baixa"
        );
        assert!(!s.admit(Layer::Low, 0, false, 0), "P da baixa barrado");
        assert!(s.admit(Layer::Low, 0, true, 0));
        assert_eq!(s.current(), Layer::Low);
    }

    /// Regressão: High-only, pressão antes do primeiro AU, coorte
    /// já consumida (`Fire`/`Done`, IDR da alta ainda não escrito
    /// neste peer), depois a baixa aparece sem nenhuma TWCC. O
    /// pedido inicial da alta não pode servir a baixa e o loop do
    /// peer nunca volta a pedir (`Initial::Done`): o hub deve um
    /// pedido PRÓPRIO de Low via gate, após liberar os locks, sem
    /// fantasma no coalescer, com alta e P da baixa barrados até o
    /// AU decodificável da baixa.
    #[test]
    fn decode_pressure_before_first_au_retargets_low_when_cohort_consumed() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        let seen: Arc<Mutex<Vec<(Layer, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let weak = Arc::downgrade(&hub);
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| {
            // O pedido próprio só pode sair depois que os locks do
            // hub caíram: `try_lock` aqui falharia se disparasse sob lock.
            let locks_free = weak
                .upgrade()
                .map(|h| h.peers.try_lock().is_ok())
                .unwrap_or(false);
            seen_cb.lock().unwrap().push((l, locks_free));
        }));
        let high_only_rates = LayerRates {
            high_kbps: Some(9_000),
            low_kbps: None,
        };
        hub.set_available_layers(&[(Layer::High, 9_000)]);
        let (rx, q, _kf, info) = fake_peer(
            &hub,
            1,
            LayerSelector::new_on(high_only_rates, Layer::High),
            true,
            None,
        );
        hub.initial_admitted(1, Layer::High);
        assert_eq!(hub.initial_request(1, Layer::High), Initial::Fire);
        assert_eq!(hub.initial_request(1, Layer::High), Initial::Done);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        {
            let mut s = sel.lock().unwrap();
            assert_eq!((s.current(), s.pending), (Layer::High, Some(Layer::High)));
            assert_eq!(
                s.set_decode_pressure(true, 0),
                None,
                "High-only: gate retido, pending inicial intacto"
            );
            assert!(s.decode_pressure);
            assert_eq!(s.effective(), Layer::High);
        }
        // Um IDR da baixa que chegou antes da publicação da baixa
        // não serve: foi descartado para este peer.
        hub.send_video_layer(au_bytes(41, true), 100, true, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty());
        q.store(0, Relaxed);
        // A baixa aparece sem TWCC nenhuma: o gate retido demote já.
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(Layer::Low, true)],
            "pedido próprio da baixa via gate, após liberar os locks"
        );
        {
            let coalescer = hub.initial_idr.lock().unwrap();
            assert!(!coalescer.cohort_ref(Layer::High).contains(1));
            assert!(
                !coalescer.cohort_ref(Layer::Low).contains(1),
                "coorte consumida não vira fantasma waiting na baixa"
            );
        }
        {
            let s = sel.lock().unwrap();
            assert_eq!(s.effective(), Layer::Low);
            assert_eq!(s.pending, Some(Layer::Low));
        }
        hub.send_video_layer(au_bytes(42, true), 100, true, Layer::High, 0);
        hub.send_video_layer(au_bytes(43, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty(), "alta e P da baixa barrados");
        q.store(0, Relaxed);
        let lo_dec = au_bytes(44, true);
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![lo_dec.to_vec()]);
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("baixa"));
        let lo_p = au_bytes(45, false);
        hub.send_video_layer(lo_p.clone(), 100, false, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![lo_p.to_vec()]);
    }

    /// Mesmo circuito com a coorte AINDA pendente: a migração é só
    /// do registro no coalescer (sem pedido direto via gate) e o
    /// pedido segue a janela da coorte da baixa -- quem dispara é
    /// o `Fire` da coorte, não o hub.
    #[test]
    fn decode_pressure_before_first_au_migrates_with_pending_cohort() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| seen_cb.lock().unwrap().push(l)));
        let high_only_rates = LayerRates {
            high_kbps: Some(9_000),
            low_kbps: None,
        };
        hub.set_available_layers(&[(Layer::High, 9_000)]);
        let (rx, q, _kf, _info) = fake_peer(
            &hub,
            1,
            LayerSelector::new_on(high_only_rates, Layer::High),
            true,
            None,
        );
        let _ = fake_peer(
            &hub,
            2,
            LayerSelector::new_on(high_only_rates, Layer::High),
            true,
            None,
        );
        hub.initial_admitted(1, Layer::High);
        hub.initial_admitted(2, Layer::High);
        assert_eq!(
            hub.initial_request(1, Layer::High),
            Initial::Pending,
            "coorte da alta aberta pelo mate ainda conectando"
        );
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        assert_eq!(sel.lock().unwrap().set_decode_pressure(true, 0), None);
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        assert!(
            seen.lock().unwrap().is_empty(),
            "coorte em andamento: migração só, nenhum pedido direto via gate"
        );
        {
            let coalescer = hub.initial_idr.lock().unwrap();
            assert!(
                !coalescer.cohort_ref(Layer::High).contains(1),
                "saiu da alta"
            );
            assert!(
                coalescer.cohort_ref(Layer::Low).contains(1),
                "registrado como connecting na baixa"
            );
            assert!(coalescer.cohort_ref(Layer::High).contains(2));
        }
        {
            let s = sel.lock().unwrap();
            assert_eq!(s.effective(), Layer::Low);
            assert_eq!(s.pending, Some(Layer::Low));
        }
        // Um mate conecta na baixa: o re-pedido do peer (próxima
        // volta do loop) segue a janela dessa coorte.
        let _ = fake_peer(
            &hub,
            3,
            LayerSelector::new_on(both_rates(), Layer::Low),
            true,
            None,
        );
        hub.initial_admitted(3, Layer::Low);
        assert_eq!(
            hub.initial_request(1, Layer::Low),
            Initial::Pending,
            "janela da coorte da baixa manda, sem disparo imediato"
        );
        assert_eq!(hub.initial_request(3, Layer::Low), Initial::Fire);
        assert_eq!(hub.initial_request(1, Layer::Low), Initial::Done);
        assert!(seen.lock().unwrap().is_empty());
        hub.send_video_layer(au_bytes(51, true), 100, true, Layer::High, 0);
        hub.send_video_layer(au_bytes(52, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty(), "alta e P da baixa barrados");
        q.store(0, Relaxed);
        let lo_dec = au_bytes(53, true);
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![lo_dec.to_vec()]);
    }

    /// Variação pré-ICE do circuito acima: o hub roteia um AU
    /// decodificável da alta ANTES de `Connected` -- o `commit_admit`
    /// limpa o `pending` inicial do seletor, mas a thread do peer
    /// descartaria esse AU (nunca vira `sent_keyframe`) e nenhum
    /// pedido inicial elegível aconteceu, então a coorte NÃO foi
    /// consumida. Pressão de decode posterior (gate retido sem
    /// baixa) e o aparecimento da baixa via `set_rates` têm de
    /// seguir a classificação do coalescer (`Migrated`), não o
    /// snapshot do seletor já sem `pending` High: migração só, sem
    /// pedido direto da baixa.
    #[test]
    fn decode_low_after_pre_ice_high_au_consumed_selector_pending_still_migrates_cohort() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| seen_cb.lock().unwrap().push(l)));
        let high_only_rates = LayerRates {
            high_kbps: Some(9_000),
            low_kbps: None,
        };
        hub.set_available_layers(&[(Layer::High, 9_000)]);
        let (rx, q, _kf, info) = fake_peer(
            &hub,
            1,
            LayerSelector::new_on(high_only_rates, Layer::High),
            false,
            None,
        );
        hub.initial_admitted(1, Layer::High);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        // High enfileirado antes do ICE limpa o pending do seletor,
        // mas a coorte segue intacta: nenhum pedido elegível houve.
        let hi_dec = au_bytes(61, true);
        hub.send_video_layer(hi_dec.clone(), 100, true, Layer::High, 0);
        assert_eq!(
            drain_video(&rx),
            vec![hi_dec.to_vec()],
            "hub enfileirou o AU pré-ICE (a thread o descartaria sem Connected)"
        );
        q.store(0, Relaxed); // a thread baixa a fila ao receber, mesmo descartando
        {
            let s = sel.lock().unwrap();
            assert_eq!((s.current(), s.pending), (Layer::High, None));
        }
        {
            let c = hub.initial_idr.lock().unwrap();
            assert!(
                c.cohort_ref(Layer::High).contains(1),
                "coorte não consumida: só `waiting`, nenhum pedido feito"
            );
        }
        // Pressão de decode posterior, sem baixa codificada: gate
        // retido; quando a baixa aparece, o retarget é do `set_rates`.
        assert_eq!(sel.lock().unwrap().set_decode_pressure(true, 0), None);
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        assert!(
            seen.lock().unwrap().is_empty(),
            "Migrated manda: nenhum pedido direto da baixa no retarget"
        );
        {
            let c = hub.initial_idr.lock().unwrap();
            assert!(c.cohort_ref(Layer::Low).contains(1));
            assert!(!c.cohort_ref(Layer::High).contains(1));
        }
        {
            let s = sel.lock().unwrap();
            assert_eq!(s.effective(), Layer::Low);
            assert_eq!(s.pending, Some(Layer::Low));
        }
        // Momento elegível na coorte de destino: peer sozinho dispara já.
        assert_eq!(hub.initial_request(1, Layer::Low), Initial::Fire);
        assert!(seen.lock().unwrap().is_empty());
        // Alta e P da baixa barrados; só o decodificável da baixa abre.
        hub.send_video_layer(au_bytes(62, true), 100, true, Layer::High, 0);
        hub.send_video_layer(au_bytes(63, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty(), "alta e P da baixa barrados");
        q.store(0, Relaxed);
        let lo_dec = au_bytes(64, true);
        hub.send_video_layer(lo_dec.clone(), 100, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![lo_dec.to_vec()]);
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("baixa"));
        q.store(0, Relaxed);
        let lo_p = au_bytes(65, false);
        hub.send_video_layer(lo_p.clone(), 100, false, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![lo_p.to_vec()]);
    }

    /// A alta sobe entre a prova TWCC e a autorização: a prova foi
    /// calculada para o limiar anterior (125% de 9_000) e não vale
    /// para o novo (125% de 16_000) -- nem o tempo já decorrido
    /// conta para a janela nova, embora a amostra retida possa
    /// começá-la. Orçamento folgado de propósito: a recusa é da
    /// prova, não do saldo.
    #[test]
    fn promotion_proof_invalidated_when_high_rate_rises_before_authorization() {
        let hub = Hub::new(9_000, 40_000, 5, Arc::new(|| {})); // orçamento 28_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        make_promotion_ready(&hub, 0); // 12_000 >= 125% de 9_000, prova em t=10_000
        // Entre o tick que leu `promotion_ready` e a autorização, a
        // taxa da alta sobe: nada disso pode promover.
        hub.set_available_layers(&[(Layer::High, 16_000), (Layer::Low, 2_500)]);
        assert!(
            !sel.lock().unwrap().promotion_ready,
            "prova do limiar anterior invalidada na troca de taxa"
        );
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), None);
        assert_eq!(sel.lock().unwrap().effective(), Layer::Low);
        assert_eq!(accounted(&hub), 2_500);
        // A amostra retida inicia outra janela do zero para o novo
        // limiar: 10 s inteiros de novo, sem crédito do tempo anterior.
        {
            let mut s = sel.lock().unwrap();
            assert_eq!(measurable(&mut s, 21_000, 11_000), None);
            assert_eq!(measurable(&mut s, 21_000, 16_000), None);
            assert_eq!(
                measurable(&mut s, 21_000, 20_999),
                None,
                "9_999 ms da janela nova não basta"
            );
            assert!(!s.promotion_ready);
            assert_eq!(measurable(&mut s, 21_000, 21_000), Some(Layer::High));
        }
        assert_eq!(hub.try_promote(1, &sel, &|| 21_000), Some(Layer::High));
        assert_eq!(accounted(&hub), 16_000);
    }

    /// Corrida tick -> autorização: o tick leu `promotion_ready`
    /// com a amostra fresca, mas o lock de peers atrasou a
    /// autorização para além da validade de 5 s. A revalidação no
    /// ponto atômico (relógio lido sob os locks) nega e invalida.
    #[test]
    fn promotion_stale_sample_at_authorization_is_denied() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        make_promotion_ready(&hub, 0); // última evidência em t=10_000
        assert_eq!(
            hub.try_promote(1, &sel, &|| 15_001),
            None,
            "amostra expirada na autorização não promove"
        );
        assert!(
            !sel.lock().unwrap().promotion_ready,
            "prova expirada é invalidada no ponto atômico"
        );
        assert_eq!(sel.lock().unwrap().effective(), Layer::Low);
    }

    /// R1-3: a alta sobe DEPOIS da autorização da promoção (troca já
    /// pendente, IDR pedido, aumento reservado) mas ANTES do AU
    /// decodificável. A promoção tem de ser cancelada com segurança:
    /// volta para a baixa com IDR dela, o custo reservado liberado,
    /// nenhum P da baixa passa até o decodificável de recuperação, e
    /// uma NOVA prova (10 s a >=125% da nova alta) + nova autorização
    /// são exigidas -- a prova do limiar antigo não completa a troca.
    #[test]
    fn pending_promotion_cancelled_when_high_rises_before_idr() {
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {})); // orçamento 11_500
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| seen2.lock().unwrap().push(l)));
        let (rx, q, _, info) =
            fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        make_promotion_ready(&hub, 0);
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), Some(Layer::High));
        assert_eq!(accounted(&hub), 9_000, "aumento reservado antes do IDR");
        // A taxa da alta sobe entre a autorização e o IDR.
        hub.set_available_layers(&[(Layer::High, 16_000), (Layer::Low, 2_500)]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Layer::Low],
            "cancelamento deve pedir o IDR da baixa"
        );
        {
            let s = sel.lock().unwrap();
            assert_eq!(s.current(), Layer::Low);
            assert_eq!(s.effective(), Layer::Low, "promoção pendente cancelada");
            assert!(!s.promotion_ready, "sem prova stale do limiar antigo");
        }
        assert_eq!(accounted(&hub), 2_500, "custo do aumento liberado");
        // Recuperação de cadeia: P da baixa NÃO passa (a cauda foi
        // descartada enquanto a alta estava pendente); só o AU
        // decodificável da baixa reabre e publica "baixa".
        hub.send_video_layer(au_bytes(97, false), 100, false, Layer::Low, 0);
        assert!(drain_video(&rx).is_empty(), "P pós-cancelamento barrado");
        q.store(0, Relaxed);
        let lo_dec = au_bytes(98, true);
        hub.send_video_layer(lo_dec.clone(), 200, true, Layer::Low, 0);
        assert_eq!(drain_video(&rx), vec![lo_dec.to_vec()]);
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("baixa"));
        // Nova prova + novo saldo exigidos: nem upload maior autoriza
        // sem a prova nova completa para 125% de 16_000.
        *hub.upload_kbps.lock().unwrap() = 40_000; // orçamento 28_000
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), None);
        {
            let mut s = sel.lock().unwrap();
            assert_eq!(measurable(&mut s, 21_000, 11_000), None);
            assert_eq!(measurable(&mut s, 21_000, 16_000), None);
            assert_eq!(measurable(&mut s, 21_000, 21_000), Some(Layer::High));
        }
        assert_eq!(hub.try_promote(1, &sel, &|| 21_000), Some(Layer::High));
        assert_eq!(accounted(&hub), 16_000);
    }

    /// R1-3 pelo caminho da taxa APLICADA (session): a recuperação do
    /// upload sobe a taxa de fato solicitada ao encoder titular entre
    /// a autorização e o IDR -- o mesmo cancelamento tem de ocorrer,
    /// sem completar a promoção ao preço novo sem prova nova.
    #[test]
    fn pending_promotion_cancelled_when_applied_high_rises() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {})); // orçamento 14_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| seen2.lock().unwrap().push(l)));
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        make_promotion_ready(&hub, 0);
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), Some(Layer::High));
        hub.set_applied_titular_kbps(Layer::High, 12_000);
        assert_eq!(*seen.lock().unwrap(), vec![Layer::Low]);
        {
            let s = sel.lock().unwrap();
            assert_eq!(s.effective(), Layer::Low);
            assert!(!s.promotion_ready && s.headroom_since.is_none());
        }
        assert_eq!(accounted(&hub), 2_500, "reserva do aumento liberada");
    }

    /// R1-4: `promotion_ready` não pode ficar preso em `true` após
    /// uma troca FORÇADA Low -> High (a baixa some): o peer completa
    /// a troca na alta, e o loop do peer nunca lê a prova stale para
    /// girar em `try_promote` a cada iteração.
    #[test]
    fn forced_low_to_high_switch_clears_promotion_ready() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (rx, _q, _, info) =
            fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        make_promotion_ready(&hub, 0);
        assert!(sel.lock().unwrap().promotion_ready);
        // A baixa some sozinha: troca forçada para a alta.
        hub.set_available_layers(&[(Layer::High, 9_000)]);
        {
            let s = sel.lock().unwrap();
            assert_eq!(s.effective(), Layer::High);
            assert!(!s.promotion_ready, "prova limpa já na troca forçada");
        }
        let hi_dec = au_bytes(99, true);
        hub.send_video_layer(hi_dec.clone(), 100, true, Layer::High, 0);
        assert_eq!(drain_video(&rx), vec![hi_dec.to_vec()]);
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("alta"));
        assert!(
            !sel.lock().unwrap().promotion_ready,
            "sem prova stale após completar na alta"
        );
    }

    /// R1-5: reservas em voo são reprecificadas quando as camadas
    /// mudam durante o STUN/SDP -- a camada reservada ao preço novo
    /// quando ela ainda existe, a preferida quando a reservada some.
    /// `budget_snapshot` (CSV) e admissões concorrentes veem o preço
    /// corrente, nunca o da camada extinta; a revalidação na inserção
    /// continua sendo a autoridade final.
    #[test]
    fn layer_changes_reprice_inflight_reservations() {
        let hub = Hub::new(9_000, 16_429, 5, Arc::new(|| {})); // orçamento 11_500
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        hub.reservations.lock().unwrap().push(Reservation {
            id: 7,
            layer: Layer::High,
            kbps: 9_000,
            webcam: None,
            has_screen: true,
        });
        hub.reservations.lock().unwrap().push(Reservation {
            id: 8,
            layer: Layer::Low,
            kbps: 2_500,
            webcam: None,
            has_screen: true,
        });
        assert_eq!(hub.budget_snapshot(), (11_500, 11_500));
        // Fallback de runtime no meio do SDP: a alta some.
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        {
            let reservations = hub.reservations.lock().unwrap();
            assert_eq!(reservations.len(), 2);
            assert_eq!(
                (reservations[0].layer, reservations[0].kbps),
                (Layer::Low, 2_500),
                "reserva da alta extinta migra para a preferida ao preço dela"
            );
            assert_eq!(
                (reservations[1].layer, reservations[1].kbps),
                (Layer::Low, 2_500)
            );
        }
        assert_eq!(accounted(&hub), 5_000, "snapshot já vê o preço novo");
        // A taxa da baixa sobe (reconfiguração): reservas acompanham.
        hub.set_available_layers(&[(Layer::Low, 3_000)]);
        assert_eq!(accounted(&hub), 6_000);
    }

    /// R1-2/R1-5: publicar a taxa APLICADA do titular reprecifica a
    /// reserva dessa camada e preserva a irmã ao preço nominal.
    #[test]
    fn applied_titular_publish_reprices_reservation_and_spares_sister() {
        let hub = Hub::new(9_000, 20_000, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        hub.reservations.lock().unwrap().push(Reservation {
            id: 7,
            layer: Layer::High,
            kbps: 9_000,
            webcam: None,
            has_screen: true,
        });
        hub.reservations.lock().unwrap().push(Reservation {
            id: 8,
            layer: Layer::Low,
            kbps: 2_500,
            webcam: None,
            has_screen: true,
        });
        hub.set_applied_titular_kbps(Layer::High, 7_000);
        {
            let reservations = hub.reservations.lock().unwrap();
            assert_eq!(
                (reservations[0].layer, reservations[0].kbps),
                (Layer::High, 7_000)
            );
            assert_eq!(
                (reservations[1].layer, reservations[1].kbps),
                (Layer::Low, 2_500),
                "irmã intacta ao preço nominal"
            );
        }
        assert_eq!(accounted(&hub), 9_500);
    }

    /// R1-2: a taxa que o loop de controle de fato pediu ao encoder
    /// titular (orçamento de 70% abaixo do preset) é a que o Hub
    /// precifica -- admissão deixa de forçar o primeiro espectador
    /// para a baixa, `accounted`/CSV não estouram o orçamento, o
    /// limiar TWCC/BWE do peer na alta usa a taxa aplicada, e a
    /// recuperação volta ao teto nominal quando o upload sobe.
    #[test]
    fn applied_titular_rate_drives_admission_accounting_bwe_and_recovery() {
        let hub = Hub::new(9_000, 10_000, 5, Arc::new(|| {})); // orçamento 7_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let sel_hi = hub.peers.lock().unwrap()[0].layer_sel.clone();
        let (_, _q_lo, _, _) =
            fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        let sel_lo = hub.peers.lock().unwrap()[1].layer_sel.clone();
        // Antes da sincronização: nominal 9_000 > orçamento 7_000.
        assert_eq!(hub.target_kbps(), 7_000, "loop pede 7_000 ao titular");
        assert_eq!(accounted(&hub), 11_500);
        hub.set_applied_titular_kbps(Layer::High, 7_000);
        // Admissão: a alta aplicada cabe no orçamento -- o primeiro
        // espectador não é mais forçado à baixa pelo preço nominal.
        assert_eq!(
            choose_layer(10_000, 0, hub.layer_rates(), hub.nominal_layer_rates()),
            Some(Layer::High)
        );
        // Contabilização/CSV: alta aplicada + irmã nominal, sem o
        // estouro aparente de 2_000 sobre o orçamento.
        assert_eq!(sel_hi.lock().unwrap().accounted_kbps(), 7_000);
        assert_eq!(
            sel_lo.lock().unwrap().accounted_kbps(),
            2_500,
            "irmã segue ao preço nominal dela"
        );
        assert_eq!(hub.budget_snapshot().1, 9_500);
        // BWE do peer na alta: desired = 125% da APLICADA (8_750), e
        // uma banda sustentada de 8_000 já não o rebaixa (a 9_000
        // nominais rebaixaria em 2 s).
        assert_eq!(sel_hi.lock().unwrap().bwe_range(), Some((0, 8_750)));
        {
            let mut s = sel_hi.lock().unwrap();
            assert_eq!(measurable(&mut s, 8_000, 0), None);
            assert_eq!(measurable(&mut s, 8_000, 2_000), None);
            assert_eq!(measurable(&mut s, 8_000, 5_000), None);
            assert_eq!(
                s.effective(),
                Layer::High,
                "8_000 >= 7_000 aplicados: sem queda"
            );
        }
        assert_eq!(hub.target_kbps(), 7_000);
        // Recuperação: o teto nominal (preset) volta quando o upload
        // sobe -- a taxa aplicada publicada não trava o teto.
        *hub.upload_kbps.lock().unwrap() = 20_000;
        assert_eq!(hub.target_kbps(), 9_000);
    }

    /// R1-2 no ramo Low-único: publicar a taxa aplicada da baixa
    /// (capada pelo orçamento) não pode travar o teto nominal -- ao
    /// upload voltar, `target_kbps` recupera os 2_500 configurados.
    #[test]
    fn low_only_applied_rate_recovers_to_nominal_ceiling() {
        let hub = Hub::new(9_000, 2_500, 5, Arc::new(|| {})); // orçamento 1_750
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        let _ = fake_peer(
            &hub,
            1,
            selector_on(
                Layer::Low,
                LayerRates {
                    high_kbps: None,
                    low_kbps: Some(2_500),
                },
            ),
            true,
            None,
        );
        assert_eq!(hub.target_kbps(), 1_750, "orçamento capa o pedido");
        hub.set_applied_titular_kbps(Layer::Low, 1_750);
        assert_eq!(accounted(&hub), 1_750);
        assert_eq!(hub.target_kbps(), 1_750);
        // Upload volta: o teto é o nominal configurado, não o cap de 1_750.
        *hub.upload_kbps.lock().unwrap() = 100_000;
        assert_eq!(
            hub.target_kbps(),
            2_500,
            "recuperação de Low único ao nominal, sem travar no aplicado"
        );
        hub.set_applied_titular_kbps(Layer::Low, 2_500);
        assert_eq!(accounted(&hub), 2_500);
    }

    /// R2 (1.3) dual: upload 3_000 / orçamento 2_100, High nominal
    /// 9_000 e Low nominal 2_500. Antes do tick a admissão já é
    /// recusada; depois que o tick publica a aplicada da titular
    /// (2_100), ela CONTINUA recusada -- o piso nominal (2_500)
    /// não cabe no orçamento, e admitir pela aplicada admitiria
    /// quem uma queda de BWE jogaria para uma Low de 2_500
    /// (rebaixamento para taxa maior). O peer já ativo na alta é
    /// preservado a 2_100 e seu BWE não desce para a Low mais cara.
    #[test]
    fn dual_budget_below_nominal_low_refuses_after_tick_and_blocks_rate_raising_demotion() {
        let hub = Hub::new(9_000, 3_000, 5, Arc::new(|| {})); // orçamento 2_100
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let sel_hi = hub.peers.lock().unwrap()[0].layer_sel.clone();
        // Antes do tick: efetiva = nominal, nem a baixa cabe.
        assert_eq!(
            choose_layer(3_000, 0, hub.layer_rates(), hub.nominal_layer_rates()),
            None,
            "antes do tick: orçamento 2_100 < Low nominal 2_500"
        );
        // Tick do loop de controle: pede o teto capado pelo orçamento.
        let target = hub.target_kbps();
        assert_eq!(target, 2_100, "tick capa o pedido ao orçamento de 70%");
        hub.set_applied_titular_kbps(Layer::High, target);
        // Publicação honesta: aplicada 2_100 na titular, irmã e tetos
        // nominais intactos -- nunca o nominal anunciado como aplicado.
        assert_eq!(
            hub.layer_rates(),
            LayerRates {
                high_kbps: Some(2_100),
                low_kbps: Some(2_500),
            }
        );
        assert_eq!(hub.nominal_layer_rates(), both_rates());
        // Depois do tick: recusada mesmo com saldo 0 usado -- sem o
        // piso nominal, a alta aplicada de 2_100 caberia e admitiria.
        assert_eq!(
            choose_layer(3_000, 0, hub.layer_rates(), hub.nominal_layer_rates()),
            None,
            "depois do tick: piso nominal da baixa continua barrando admissão nova"
        );
        assert!(admission(0, 5, 3_000, 0, hub.layer_rates(), hub.nominal_layer_rates()).is_err());
        // Orçamento desconhecido: nenhuma política nova (baixa, como antes).
        assert_eq!(
            choose_layer(0, 999_999, hub.layer_rates(), hub.nominal_layer_rates()),
            Some(Layer::Low)
        );
        // Sessão existente preservada: mesma alta, mesma conta aplicada.
        assert_eq!(accounted(&hub), 2_100);
        assert_eq!(sel_hi.lock().unwrap().effective(), Layer::High);
        // Inserção real de reserva em voo revalidada depois do tick: recusa.
        hub.reservations.lock().unwrap().push(Reservation {
            id: 2,
            layer: Layer::High,
            kbps: 2_100,
            webcam: None,
            has_screen: true,
        });
        let (peer, _rx, _info) = bare_peer(
            2,
            selector_on(
                Layer::High,
                LayerRates {
                    high_kbps: Some(2_100),
                    low_kbps: Some(2_500),
                },
            ),
        );
        let err = hub.insert_peer_reserved(peer, 2).unwrap_err();
        assert!(err.contains("não comporta"), "{err}");
        assert_eq!(hub.peers().len(), 1, "inserção recusada não registra");
        assert!(hub.reservations.lock().unwrap().is_empty());
        assert_eq!(accounted(&hub), 2_100, "peer existente intacto");
        // BWE: desejado estável sobre a alta APLICADA (125% de 2_100),
        // sempre >= mínimo 0; banda sustentada abaixo de 2_100 NÃO
        // desce para a baixa de 2_500 (seria subir a taxa).
        {
            let mut s = sel_hi.lock().unwrap();
            let range = s.bwe_range().expect("camadas codificadas");
            assert_eq!(range, (0, 2_625));
            let deeper_cap = selector_on(
                Layer::High,
                LayerRates {
                    high_kbps: Some(1_050),
                    low_kbps: Some(2_500),
                },
            );
            assert_eq!(deeper_cap.bwe_range(), Some((0, 2_500)));
            assert_eq!(measurable(&mut s, 1_000, 0), None);
            assert_eq!(measurable(&mut s, 1_000, 2_000), None);
            assert_eq!(measurable(&mut s, 1_000, 5_000), None);
            assert_eq!(
                s.effective(),
                Layer::High,
                "sem rebaixamento para taxa maior (2_500 > 2_100)"
            );
        }
    }

    /// R2 (1.3) promoção: no mesmo orçamento insuficiente, a prova
    /// TWCC completa não promove -- nem com a alta aplicada de 2_100
    /// cabendo sozinha no saldo efetivo: o piso nominal barra a
    /// promoção enquanto o orçamento não comporta a baixa nominal.
    /// Quando o orçamento volta a comportá-la (antes do próximo
    /// tick), a mesma prova promove.
    #[test]
    fn dual_budget_below_nominal_low_blocks_promotion_despite_applied_high_fitting() {
        let hub = Hub::new(9_000, 3_000, 5, Arc::new(|| {})); // orçamento 2_100
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        hub.set_applied_titular_kbps(Layer::High, hub.target_kbps());
        assert_eq!(hub.layer_rates().high_kbps, Some(2_100));
        make_promotion_ready(&hub, 0);
        assert_eq!(
            hub.try_promote(1, &sel, &|| 10_000),
            None,
            "piso nominal: orçamento 2_100 < Low nominal 2_500 barra a promoção"
        );
        assert_eq!(sel.lock().unwrap().effective(), Layer::Low);
        assert_eq!(accounted(&hub), 2_500, "peer existente segue na baixa");
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        *hub.upload_kbps.lock().unwrap() = 6_572; // saldo do peer: 2_100
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), None);
        assert_eq!(accounted(&hub), 5_000);
        // O saldo volta a comportar a baixa nominal antes do próximo tick.
        *hub.upload_kbps.lock().unwrap() = 7_143; // saldo do peer: 2_500
        assert_eq!(hub.try_promote(1, &sel, &|| 10_000), Some(Layer::High));
    }

    /// R2 (1.3) só-baixa: nominal 2_500, upload 1_500 / orçamento
    /// 1_050. Depois que o tick publica a aplicada da baixa (1_050),
    /// admissão nova continua recusada pelo piso nominal; o viewer
    /// já ativo é preservado a 1_050 e o BWE segue (0, 1_050),
    /// desejado >= mínimo, sem troca alguma (camada única).
    #[test]
    fn low_only_budget_below_nominal_refuses_after_tick_and_preserves_existing() {
        let low_only = LayerRates {
            high_kbps: None,
            low_kbps: Some(2_500),
        };
        let hub = Hub::new(9_000, 1_500, 5, Arc::new(|| {})); // orçamento 1_050
        hub.set_available_layers(&[(Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, low_only), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        assert_eq!(
            choose_layer(1_500, 0, hub.layer_rates(), hub.nominal_layer_rates()),
            None,
            "antes do tick: orçamento 1_050 < nominal 2_500"
        );
        let target = hub.target_kbps();
        assert_eq!(target, 1_050, "tick capa o pedido ao orçamento de 70%");
        hub.set_applied_titular_kbps(Layer::Low, target);
        assert_eq!(
            hub.layer_rates(),
            LayerRates {
                high_kbps: None,
                low_kbps: Some(1_050),
            },
            "aplicada honesta publicada, teto nominal separado"
        );
        assert_eq!(hub.nominal_layer_rates(), low_only);
        assert_eq!(
            choose_layer(1_500, 0, hub.layer_rates(), hub.nominal_layer_rates()),
            None,
            "depois do tick: sem o piso nominal, a aplicada de 1_050 admitiria"
        );
        assert_eq!(accounted(&hub), 1_050, "sessão existente preservada");
        assert_eq!(sel.lock().unwrap().effective(), Layer::Low);
        // Inserção real após o tick: recusada, nada registrado.
        hub.reservations.lock().unwrap().push(Reservation {
            id: 2,
            layer: Layer::Low,
            kbps: 1_050,
            webcam: None,
            has_screen: true,
        });
        let (peer, _rx, _info) = bare_peer(
            2,
            selector_on(
                Layer::Low,
                LayerRates {
                    high_kbps: None,
                    low_kbps: Some(1_050),
                },
            ),
        );
        let err = hub.insert_peer_reserved(peer, 2).unwrap_err();
        assert!(err.contains("não comporta"), "{err}");
        assert_eq!(hub.peers().len(), 1);
        assert!(hub.reservations.lock().unwrap().is_empty());
        assert_eq!(accounted(&hub), 1_050);
        // BWE no caso 1_500: mínimo 0, desejado = aplicada da camada
        // única, desejado >= mínimo; nenhuma amostra troca nada.
        {
            let mut s = sel.lock().unwrap();
            let range = s.bwe_range().expect("camada codificada");
            assert_eq!(range, (0, 1_050));
            assert!(range.1 >= range.0, "desejado >= mínimo");
            assert_eq!(measurable(&mut s, 500, 0), None);
            assert_eq!(measurable(&mut s, 500, 2_000), None);
            assert_eq!(measurable(&mut s, 500, 5_000), None);
            assert_eq!(s.effective(), Layer::Low);
        }
    }

    /// R2 (1.3) caso suficiente: orçamento de 70% comporta a baixa
    /// nominal -- antes do tick admite na baixa pelo nominal, depois
    /// do tick admite na alta pela aplicada (comportamento R1
    /// preservado), a queda para a baixa reduz a taxa, e a
    /// recuperação volta ao teto nominal quando o upload volta.
    #[test]
    fn sufficient_budget_preserves_admission_demotion_and_recovery_after_tick() {
        let hub = Hub::new(9_000, 10_000, 5, Arc::new(|| {})); // orçamento 7_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        assert_eq!(
            choose_layer(10_000, 0, hub.layer_rates(), hub.nominal_layer_rates()),
            Some(Layer::Low),
            "antes do tick: saldo só para a baixa nominal"
        );
        let target = hub.target_kbps();
        assert_eq!(target, 7_000);
        hub.set_applied_titular_kbps(Layer::High, target);
        assert_eq!(
            choose_layer(10_000, 0, hub.layer_rates(), hub.nominal_layer_rates()),
            Some(Layer::High),
            "depois do tick: alta aplicada cabe e o piso nominal também"
        );
        // Queda de BWE troca para a baixa REDUZINDO a taxa (2_500 < 7_000).
        {
            let mut s = selector_on(
                Layer::High,
                LayerRates {
                    high_kbps: Some(7_000),
                    low_kbps: Some(2_500),
                },
            );
            assert_eq!(measurable(&mut s, 6_000, 0), None);
            assert_eq!(
                measurable(&mut s, 6_000, 2_000),
                Some(Layer::Low),
                "troca para a baixa sem subir taxa continua ocorrendo"
            );
        }
        // Recuperação ao teto nominal intacta.
        *hub.upload_kbps.lock().unwrap() = 20_000;
        assert_eq!(hub.target_kbps(), 9_000);
        hub.set_applied_titular_kbps(Layer::High, 9_000);
        assert_eq!(
            choose_layer(20_000, 0, hub.layer_rates(), hub.nominal_layer_rates()),
            Some(Layer::High)
        );
        assert_eq!(hub.nominal_layer_rates(), both_rates());
    }

    /// Regressão (revisão etapa 2.1-3): a irmã Low VA é aposentada
    /// (runtime de software ao lado da High saudável some do estado)
    /// enquanto a titular High permanece o MESMO produtor, aplicada
    /// abaixo do nominal pelo orçamento. Publicar o novo conjunto
    /// nominal NÃO pode zerar a efetiva da High no nominal: sem novo
    /// pedido ao encoder, Hub/BWE/reserva/`budget_snapshot` seguem
    /// precificando os 7_000 aplicados (o teto nominal de 9_000 fica
    /// só no snapshot nominal, para a recuperação via `target_kbps`).
    #[test]
    fn sister_retirement_preserves_applied_high_in_hub_snapshot() {
        let hub = Hub::new(9_000, 10_000, 5, Arc::new(|| {})); // orçamento 7_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let seen: Arc<Mutex<Vec<Layer>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        hub.set_on_keyframe_layer(Arc::new(move |l: Layer| seen2.lock().unwrap().push(l)));
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let sel_hi = hub.peers.lock().unwrap()[0].layer_sel.clone();
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        let sel_lo = hub.peers.lock().unwrap()[1].layer_sel.clone();
        // Loop de controle aplicou 7_000 de fato à titular (orçamento).
        hub.set_applied_titular_kbps(Layer::High, 7_000);
        assert_eq!(sel_hi.lock().unwrap().bwe_range(), Some((0, 8_750)));
        hub.reservations.lock().unwrap().push(Reservation {
            id: 7,
            layer: Layer::High,
            kbps: 7_000,
            webcam: None,
            has_screen: true,
        });
        // Tick em que a irmã sai do estado: nominal só-alta, mesma
        // titular aplicada -- um único snapshot atômico.
        hub.set_available_layers_with_applied(&[(Layer::High, 9_000)], Some((Layer::High, 7_000)));
        assert_eq!(
            hub.layer_rates(),
            LayerRates {
                high_kbps: Some(7_000),
                low_kbps: None,
            },
            "efetiva da titular preservada, nunca o nominal fingido"
        );
        assert_eq!(
            hub.nominal_layer_rates().high_kbps,
            Some(9_000),
            "teto nominal intacto no snapshot nominal do mesmo tick"
        );
        // Estimador/contabilidade: peer da alta segue a 7_000 (sem o
        // salto para 9_000 que invalidaria provas e inflaria o BWE);
        // peer da baixa extinta é forçado à alta ao preço aplicado.
        assert_eq!(sel_hi.lock().unwrap().accounted_kbps(), 7_000);
        assert_eq!(sel_hi.lock().unwrap().rates.high_kbps, Some(7_000));
        assert_eq!(sel_lo.lock().unwrap().accounted_kbps(), 7_000);
        assert_eq!(*seen.lock().unwrap(), vec![Layer::High]);
        // Reserva em voo e snapshot do CSV: preço aplicado corrente.
        assert_eq!(hub.reservations.lock().unwrap()[0].kbps, 7_000);
        assert_eq!(
            accounted(&hub),
            21_000,
            "7_000 x (alta + forçado + reserva)"
        );
        // Recuperação: o teto continua sendo o nominal/preset.
        assert_eq!(hub.target_kbps(), 7_000, "orçamento ainda capa em 7_000");
        *hub.upload_kbps.lock().unwrap() = 20_000;
        assert_eq!(
            hub.target_kbps(),
            9_000,
            "teto nominal de recuperação intacto"
        );
    }

    /// Regressão (revisão etapa 2.1-3): fallback VA -> OpenH264 do
    /// PRÓPRIO titular. O snapshot nominal é o teto de software
    /// (2_500) mas a efetiva publicada é a inicial real clampada
    /// (1_000, a taxa que o substituto de fato arrancou) -- a baixa
    /// fica única e o nominal nunca é anunciado como aplicado. Com
    /// o orçamento de volta, `target_kbps` lê o teto nominal do
    /// MESMO snapshot e a subida até ele é a regra existente
    /// (`set_applied_titular_kbps` após pedido real ao encoder).
    #[test]
    fn titular_fallback_publishes_initial_below_nominal_and_recovers() {
        let hub = Hub::new(9_000, 1_429, 5, Arc::new(|| {})); // orçamento 1_000
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let sel = hub.peers.lock().unwrap()[0].layer_sel.clone();
        hub.set_available_layers_with_applied(&[(Layer::Low, 2_500)], Some((Layer::Low, 1_000)));
        assert_eq!(
            hub.nominal_layer_rates(),
            LayerRates {
                high_kbps: None,
                low_kbps: Some(2_500),
            },
            "baixa única, teto nominal de software no snapshot nominal"
        );
        assert_eq!(
            hub.layer_rates(),
            LayerRates {
                high_kbps: None,
                low_kbps: Some(1_000),
            },
            "efetiva = inicial real do substituto, não o nominal"
        );
        assert_eq!(sel.lock().unwrap().accounted_kbps(), 1_000);
        assert_eq!(sel.lock().unwrap().bwe_range(), Some((0, 1_000)));
        assert_eq!(accounted(&hub), 1_000);
        assert_eq!(
            hub.target_kbps(),
            1_000,
            "orçamento do fallback capa a inicial"
        );
        // Orçamento volta: o teto é o nominal 2_500 do mesmo snapshot,
        // não a inicial congelada em 1_000.
        *hub.upload_kbps.lock().unwrap() = 100_000;
        assert_eq!(hub.target_kbps(), 2_500, "recuperação até o teto nominal");
        hub.set_applied_titular_kbps(Layer::Low, 2_500);
        assert_eq!(accounted(&hub), 2_500);
        assert_eq!(sel.lock().unwrap().bwe_range(), Some((0, 2_500)));
    }

    /// Demotion conserva a contribuição da alta até a queda ser
    /// confirmada num AU decodificável efetivamente enfileirado:
    /// decodificável derrubado pela fila cheia não libera saldo.
    #[test]
    fn demotion_keeps_accounted_until_decodable_confirms() {
        let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (rx, q, _, info) = fake_peer(&hub, 1, selector_on_producer(Layer::High, 1), true, None);
        assert_eq!(accounted(&hub), 9_000);
        {
            let peers = hub.peers.lock().unwrap();
            assert_eq!(
                peers[0].layer_sel.lock().unwrap().begin_switch(Layer::Low),
                Some(Layer::Low)
            );
        }
        assert_eq!(
            accounted(&hub),
            9_000,
            "queda pendente ainda conta a alta em uso"
        );
        q.store(MAX_QUEUED_VIDEO, Relaxed);
        hub.send_video_layer(au_bytes(95, true), 100, true, Layer::Low, 1);
        assert!(drain_video(&rx).is_empty());
        assert_eq!(
            accounted(&hub),
            9_000,
            "decodificável derrubado não confirma a queda"
        );
        q.store(0, Relaxed);
        let lo_dec = au_bytes(96, true);
        hub.send_video_layer(lo_dec.clone(), 200, true, Layer::Low, 1);
        assert_eq!(drain_video(&rx), vec![lo_dec.to_vec()]);
        assert_eq!(
            accounted(&hub),
            2_500,
            "queda confirmada no AU decodificável"
        );
        assert_eq!(info.lock().unwrap().layer.as_deref(), Some("baixa"));
    }

    #[test]
    fn shed_video_frame_congested_keyframe_is_shed_and_marks_reacquisition() {
        // Segundo argumento é o `decodable` apurado pelo Hub
        // (IDR+SPS+PPS em `Msg::Video`): um keyframe headerless
        // chega aqui como `false`, como um P-frame.
        let mut awaiting = false;
        // Congestionado: IDR decodificável também é descartado
        // (sem bypass) e marca reaquisição; repetir sob gargalo
        // persistente não deixa passar nenhum IDR para a fila.
        for _ in 0..3 {
            assert_eq!(shed_video_frame(true, true, &mut awaiting), (false, true));
            assert!(awaiting);
            assert_eq!(shed_video_frame(true, false, &mut awaiting), (false, true));
            assert!(awaiting);
        }
        // Sem congestionamento, não-decodificável segue barrado
        // aguardando o próximo AU decodificável; só ele limpa.
        // Aqui `false` cobre tanto o P-frame quanto o IDR
        // headerless que a antiga chave `keyframe` liberava.
        assert_eq!(shed_video_frame(false, false, &mut awaiting), (false, true));
        assert!(awaiting, "headerless/P não reabre a fila");
        assert_eq!(shed_video_frame(false, true, &mut awaiting), (true, false));
        assert!(!awaiting);
        // Fluxo saudável passa direto (P incluso, sem estar awaiting).
        assert_eq!(shed_video_frame(false, false, &mut awaiting), (true, false));
        // IDR de troca decodificável descartado pela fila
        // congestionada (o Hub já o comitou): nem o headerless
        // seguinte nem os P dele passam -- só um novo decodificável
        // com a fila drenada reabre o transporte.
        let mut awaiting = false;
        assert_eq!(shed_video_frame(true, true, &mut awaiting), (false, true));
        assert!(awaiting);
        assert_eq!(
            shed_video_frame(false, false, &mut awaiting),
            (false, true),
            "IDR headerless não libera awaiting_kf"
        );
        assert_eq!(shed_video_frame(false, false, &mut awaiting), (false, true));
        assert_eq!(shed_video_frame(true, true, &mut awaiting), (false, true));
        assert!(awaiting);
        assert_eq!(shed_video_frame(false, true, &mut awaiting), (true, false));
        assert!(!awaiting);
    }

    /// Production negotiation over real str0m sessions: the viewer
    /// config (`viewer_rtc_config`, as shipped) offers and the host
    /// config (`host_rtc_config`, as shipped) answers TWCC + NACK +
    /// RTX (`apt=`), and the negotiated H.264 payloads carry the
    /// transport-cc/NACK feedback flags with a resend PT.
    #[test]
    fn production_negotiation_carries_twcc_nack_rtx() {
        assert_eq!(
            host_rtc_config(9_000).bwe_initial_bitrate(),
            Some(Bitrate::kbps(9_000)),
            "BWE ligado com a estimativa inicial do preset"
        );
        let mut viewer = crate::viewer::viewer_rtc_config().build(Instant::now());
        let mut vapi = viewer.sdp_api();
        let vmid = vapi.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        vapi.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let (offer, pending) = vapi.apply().expect("viewer offer");
        let offer_json = serde_json::to_string(&offer).unwrap();
        for needle in ["transport-cc", "nack", "apt="] {
            assert!(
                offer_json.contains(needle),
                "oferta sem {needle}: {offer_json}"
            );
        }
        let mut host = host_rtc_config(9_000).build(Instant::now());
        let answer = host.sdp_api().accept_offer(offer).expect("host answer");
        let answer_json = serde_json::to_string(&answer).unwrap();
        for needle in [
            "transport-cc",
            "nack",
            "apt=",
            "profile-level-id=64002a",
            "packetization-mode=1",
        ] {
            assert!(
                answer_json.contains(needle),
                "resposta sem {needle}: {answer_json}"
            );
        }
        viewer
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("accept");
        let w = host.writer(vmid).expect("host writer");
        assert!(
            w.payload_params().any(|p| {
                let s = p.spec();
                s.codec == Codec::H264
                    && s.format.packetization_mode == Some(1)
                    && p.fb_transport_cc()
                    && p.fb_nack()
                    && p.resend().is_some()
            }),
            "nenhum payload H.264 negociado com TWCC+NACK+RTX"
        );
    }

    /// Par real em loopback para o teste SCTP abaixo: viewer de
    /// produção (`viewer_rtc_config` + canal de pressão ofertado)
    /// contra host de produção (`host_rtc_config`), bombeando UDP de
    /// verdade entre os dois `Rtc` -- ICE, DTLS e SCTP reais, sem
    /// provedor externo. Sockets não-bloqueantes: `WouldBlock` encerra
    /// o lote de leitura e devolve o controle à fase de transmissão.
    struct PressureLoopbackPair {
        host: Rtc,
        viewer: Rtc,
        host_sock: Arc<UdpSocket>,
        viewer_sock: Arc<UdpSocket>,
        viewer_cid: str0m::channel::ChannelId,
        host_cid: Option<str0m::channel::ChannelId>,
        host_connected: bool,
        viewer_connected: bool,
        viewer_open: bool,
        sel: LayerSelector,
        receiver: DecodePressureReceiver,
        applied: Vec<bool>,
        started: Instant,
        // Loopback de mídia (identidade RTP): MID de vídeo do
        // viewer, timestamps (numer, denom) dos `MediaData`
        // recebidos e a chave para descartar transmissões do
        // host (perda inicial simulada no envio).
        video_mid: Mid,
        viewer_media: Vec<(u64, u32)>,
        drop_host_transmits: bool,
    }

    impl PressureLoopbackPair {
        fn new() -> Self {
            let host_sock = Arc::new(UdpSocket::bind(("127.0.0.1", 0)).unwrap());
            let viewer_sock = Arc::new(UdpSocket::bind(("127.0.0.1", 0)).unwrap());
            // Non-blocking is load-bearing: `pump_side` drains with
            // `recv_from` in a loop and must reach the transmit phase;
            // `WouldBlock` ends the read batch (a blocking socket
            // would hang the test inside that loop forever).
            host_sock.set_nonblocking(true).unwrap();
            viewer_sock.set_nonblocking(true).unwrap();
            let mut viewer = crate::viewer::viewer_rtc_config().build(Instant::now());
            viewer.add_local_candidate(
                Candidate::host(viewer_sock.local_addr().unwrap(), "udp").unwrap(),
            );
            let mut vapi = viewer.sdp_api();
            let video_mid = vapi.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
            vapi.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
            let viewer_cid = vapi.add_channel(DECODE_PRESSURE_CHANNEL_LABEL.into());
            let (offer, pending) = vapi.apply().expect("viewer offer");
            let mut host = host_rtc_config(9_000).build(Instant::now());
            host.add_local_candidate(
                Candidate::host(host_sock.local_addr().unwrap(), "udp").unwrap(),
            );
            let answer = host.sdp_api().accept_offer(offer).expect("host answer");
            viewer
                .sdp_api()
                .accept_answer(pending, answer)
                .expect("accept answer");
            Self {
                host,
                viewer,
                host_sock,
                viewer_sock,
                viewer_cid,
                host_cid: None,
                host_connected: false,
                viewer_connected: false,
                viewer_open: false,
                sel: selector_on(Layer::High, both_rates()),
                receiver: DecodePressureReceiver::default(),
                applied: Vec::new(),
                started: Instant::now(),
                video_mid,
                viewer_media: Vec::new(),
                drop_host_transmits: false,
            }
        }

        fn ready(&self) -> bool {
            self.host_connected
                && self.viewer_connected
                && self.host_cid.is_some()
                && self.viewer_open
        }

        fn pump(&mut self) {
            self.pump_side(true);
            self.pump_side(false);
        }

        fn pump_side(&mut self, host_side: bool) {
            let sock = if host_side {
                self.host_sock.clone()
            } else {
                self.viewer_sock.clone()
            };
            let mut buf = [0u8; 2048];
            {
                let rtc = if host_side {
                    &mut self.host
                } else {
                    &mut self.viewer
                };
                // `WouldBlock` (non-blocking socket) exits the `while let`
                // and ends this side's read batch.
                while let Ok((n, source)) = sock.recv_from(&mut buf) {
                    let dest = sock.local_addr().unwrap();
                    let contents = buf[..n].try_into().unwrap();
                    let input = Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: dest,
                            contents,
                        },
                    );
                    if rtc.accepts(&input) {
                        let _ = rtc.handle_input(input);
                    }
                }
                let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            }
            // Perda inicial simulada (teste de mídia): descartar
            // as transmissões do host sem tirá-las da fila do
            // str0m -- o pacote sai do host, nunca chega ao viewer.
            let drop_tx = host_side && self.drop_host_transmits;
            let mut events = Vec::new();
            {
                let rtc = if host_side {
                    &mut self.host
                } else {
                    &mut self.viewer
                };
                loop {
                    match rtc.poll_output() {
                        Ok(Output::Transmit(t)) => {
                            if !drop_tx {
                                let _ = sock.send_to(&t.contents, t.destination);
                            }
                        }
                        Ok(Output::Timeout(_)) => break,
                        Ok(Output::Event(e)) => events.push(e),
                        Err(_) => break,
                    }
                }
            }
            for e in events {
                self.on_event(host_side, e);
            }
        }

        fn on_event(&mut self, host_side: bool, e: Event) {
            match e {
                Event::Connected => {
                    if host_side {
                        self.host_connected = true;
                    } else {
                        self.viewer_connected = true;
                    }
                }
                Event::ChannelOpen(id, label) if label == DECODE_PRESSURE_CHANNEL_LABEL => {
                    if host_side {
                        self.host_cid = Some(id);
                    } else {
                        self.viewer_open = true;
                    }
                }
                Event::ChannelData(d) if host_side && self.host_cid == Some(d.id) => {
                    // O mesmo caminho de `run_peer`: parse estrito +
                    // dedupe + aplicação só neste seletor. A borda
                    // aplicada é registrada pela transição do gate
                    // (o retorno de `apply_decode_pressure` é o IDR
                    // devido, não o estado).
                    let was = self.sel.decode_pressure;
                    let now_ms = self.started.elapsed().as_millis() as u64;
                    let _ = apply_decode_pressure(
                        &mut self.receiver,
                        &mut self.sel,
                        &d.data,
                        d.binary,
                        now_ms,
                    );
                    if self.sel.decode_pressure != was {
                        self.applied.push(self.sel.decode_pressure);
                    }
                }
                Event::MediaData(d) if !host_side && d.mid == self.video_mid => {
                    self.viewer_media.push((d.time.numer(), d.time.denom()));
                }
                _ => {}
            }
        }

        fn write_pressure(&mut self, sink: &mut crate::viewer::PressureSink) -> bool {
            if !self.viewer_open {
                return false;
            }
            let Some(out) = sink.pending() else {
                return false;
            };
            let accepted = match self.viewer.channel(self.viewer_cid) {
                Some(mut ch) => ch.write(false, out.text.as_bytes()).unwrap_or(false),
                None => false,
            };
            if accepted {
                sink.mark_sent(&out);
            }
            accepted
        }

        /// Escreve um AU sintético decodificável do host com os
        /// ticks de mídia dados, pelo writer negociado real.
        fn write_video(&mut self, pt: Pt, ticks90: u64, tag: u8) -> bool {
            let Some(w) = self.host.writer(self.video_mid) else {
                return false;
            };
            w.playout_delay(MediaTime::ZERO, MediaTime::ZERO)
                .write(
                    pt,
                    Instant::now(),
                    MediaTime::from_90khz(ticks90),
                    au_bytes(tag, true),
                )
                .is_ok()
        }
    }

    fn pump_until_pair(
        a: &mut PressureLoopbackPair,
        b: &mut PressureLoopbackPair,
        timeout: Duration,
        mut done: impl FnMut(&PressureLoopbackPair, &PressureLoopbackPair) -> bool,
        mut each: impl FnMut(&mut PressureLoopbackPair, &mut PressureLoopbackPair),
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            each(a, b);
            a.pump();
            b.pump();
            if done(a, b) {
                return true;
            }
            if Instant::now() >= deadline {
                return done(a, b);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// R1: o sinal de pressão atravessa UDP/ICE, DTLS e SCTP reais
    /// (loopback) até `ChannelOpen`/`Channel::write`/`ChannelData`,
    /// vale só para o peer que enviou (on demote, off limpa sem
    /// promover) e o peer controle, sem sinal algum, fica intacto.
    #[test]
    fn decode_pressure_travels_real_sctp_loopback_peer_isolated() {
        let mut a = PressureLoopbackPair::new();
        let mut b = PressureLoopbackPair::new();
        assert!(
            pump_until_pair(
                &mut a,
                &mut b,
                Duration::from_secs(15),
                |a, b| { a.ready() && b.ready() },
                |_, _| {}
            ),
            "ICE/DTLS/SCTP em loopback não abriram para os dois peers"
        );
        // ON: só o peer A sinaliza.
        let mut sink_a = crate::viewer::PressureSink::new("aaaa00001111".into());
        sink_a.offer(true);
        assert!(
            pump_until_pair(
                &mut a,
                &mut b,
                Duration::from_secs(15),
                |a, _| a.applied == [true],
                |a, _| {
                    a.write_pressure(&mut sink_a);
                },
            ),
            "on não chegou ao host pela SCTP: {:?}",
            a.applied
        );
        assert!(a.sel.decode_pressure, "host A registrou o gate");
        assert_eq!(a.sel.effective(), Layer::Low, "A demoveu sob pressão");
        assert!(!b.sel.decode_pressure, "controle sem sinal: intacto");
        assert_eq!(b.sel.effective(), Layer::High);
        assert!(b.applied.is_empty(), "nada vazou para o peer controle");
        // OFF: limpa o gate de A sem promover ninguém sozinho.
        sink_a.offer(false);
        assert!(
            pump_until_pair(
                &mut a,
                &mut b,
                Duration::from_secs(15),
                |a, _| a.applied == [true, false],
                |a, _| {
                    a.write_pressure(&mut sink_a);
                },
            ),
            "off não chegou ao host pela SCTP: {:?}",
            a.applied
        );
        assert!(!a.sel.decode_pressure, "off limpou o gate de A");
        assert_eq!(a.sel.effective(), Layer::Low, "clear não promove sozinho");
        assert!(!a.sel.promotion_ready);
        assert!(a.sel.headroom_since.is_none());
        assert!(!b.sel.decode_pressure);
        assert_eq!(b.sel.effective(), Layer::High);
        assert!(b.applied.is_empty());
    }

    /// Loopback str0m real (ICE/DTLS/SRTP): timestamps arbitrários
    /// de 90 kHz perto do wrap de 32 bits atravessam o transporte e
    /// o viewer lê em `MediaData.time` exatamente o valor truncado
    /// que o sender nomeia -- inclusive com o primeiro AU perdido
    /// na borda de envio (sem âncora, nada desloca). Sem mídia ou
    /// serviço externo: AUs sintéticos pelo writer negociado.
    #[test]
    fn focus_rtp_identity_travels_str0m_loopback_after_initial_loss() {
        let mut pair = PressureLoopbackPair::new();
        {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !pair.ready() && Instant::now() < deadline {
                pair.pump();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(pair.ready(), "par em loopback não abriu");
        // PT do AU sintético (SPS 640c2a de `au_bytes`) no writer real.
        let pt = negotiated_h264_candidates(&mut pair.host, pair.video_mid)
            .into_iter()
            .find_map(|(pt, _pm1, plid)| (plid == Some(0x640c2a)).then_some(pt))
            .expect("PT 640c2a negociado para o AU sintético");
        // Ticks naturais cruzando o wrap; o sender guarda/anuncia
        // o truncado transmitido para cada AU.
        let max = u64::from(u32::MAX);
        let seq = [max - 1_500, max, max + 1_500, max + 3_000];
        let mut sender = RtpTimestampGuard::default();
        let sent: Vec<(u64, i64)> = seq.iter().map(|t| sender.stamp(*t)).collect();
        // Primeiro AU: escrito pelo host, transmissões descartadas
        // na borda -- perda inicial simulada.
        assert!(
            pair.write_video(pt, sent[0].0, 1),
            "host aceita o primeiro AU no writer real"
        );
        pair.drop_host_transmits = true;
        for _ in 0..10 {
            pair.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        pair.drop_host_transmits = false;
        for (i, (placed, _id)) in sent[1..].iter().enumerate() {
            assert!(
                pair.write_video(pt, *placed, (i + 2) as u8),
                "host aceita o AU {i} no writer real"
            );
        }
        // O viewer recebe os AUs seguintes (o RTX pode ressuscitar
        // o primeiro depois; a identidade crua não depende disso).
        let deadline = Instant::now() + Duration::from_secs(15);
        let received = |pair: &PressureLoopbackPair| {
            sent[1..].iter().all(|(_, id)| {
                pair.viewer_media
                    .iter()
                    .any(|(n, d)| *d == 90_000 && (*n & 0xffff_ffff) as i64 == *id)
            })
        };
        while !received(&pair) && Instant::now() < deadline {
            pair.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            received(&pair),
            "viewer não viu os timestamps do sender; vistos: {:?}",
            pair.viewer_media
        );
        // Pós-wrap: sender nomeia 1499. O receptor do str0m pode
        // devolver o numer já desembrulado (> u32, como os vistos
        // abaixo); mascarando mod 2^32 -- como o `MediaCursor` faz
        // -- é o mesmo 1499 que o sender enviou e nomeou.
        assert_eq!(sent[2].1, 1_499);
        assert!(
            pair.viewer_media
                .iter()
                .any(|(n, d)| *d == 90_000 && (*n & 0xffff_ffff) == 1_499),
            "numer pós-wrap mascarado = 1499 presente; vistos: {:?}",
            pair.viewer_media
        );
    }

    /// Hub + `run_peer` (o caminho de produção do `MediaAdded`)
    /// contra um viewer real em loopback UDP: ICE/DTLS reais, o
    /// mapa de atribuição derivado da oferta real parseada, AUs
    /// decodificáveis entrando pelo `Hub::send_video_track` e mídia
    /// chegando ao `Rtc` do viewer pelas seções negociadas.
    struct MediaAddedLoopback {
        hub: Arc<Hub>,
        viewer: Rtc,
        viewer_sock: Arc<UdpSocket>,
        screen_mid: Mid,
        webcam_mid: Option<Mid>,
        unknown_mid: Option<Mid>,
        viewer_connected: bool,
        received: Vec<(Mid, Vec<u8>)>,
        received_time: Vec<(Mid, i64)>,
        control_cid: Option<str0m::channel::ChannelId>,
        control_open: bool,
        control_data: Vec<String>,
        layer_sel: Arc<Mutex<LayerSelector>>,
        next_t: i64,
        peer_thread: Option<std::thread::JoinHandle<()>>,
    }

    impl MediaAddedLoopback {
        fn new(video_sections: usize, legacy_empty_assignment: bool, with_channel: bool) -> Self {
            Self::new_with_tracks(
                video_sections,
                legacy_empty_assignment,
                with_channel,
                true,
                true,
            )
        }

        fn new_with_tracks(
            video_sections: usize,
            legacy_empty_assignment: bool,
            with_channel: bool,
            tx_screen: bool,
            tx_webcam: bool,
        ) -> Self {
            let host_sock = Arc::new(UdpSocket::bind(("127.0.0.1", 0)).unwrap());
            let viewer_sock = Arc::new(UdpSocket::bind(("127.0.0.1", 0)).unwrap());
            viewer_sock.set_nonblocking(true).unwrap();
            let mut viewer = crate::viewer::viewer_rtc_config().build(Instant::now());
            viewer.add_local_candidate(
                Candidate::host(viewer_sock.local_addr().unwrap(), "udp").unwrap(),
            );
            let mut vapi = viewer.sdp_api();
            let mut video_mids = Vec::new();
            for _ in 0..video_sections {
                video_mids.push(vapi.add_media(
                    MediaKind::Video,
                    Direction::RecvOnly,
                    None,
                    None,
                    None,
                ));
            }
            vapi.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
            let control_cid =
                with_channel.then(|| vapi.add_channel(DECODE_PRESSURE_CHANNEL_LABEL.into()));
            let (offer, pending) = vapi.apply().expect("viewer offer");
            // A atribuição que `Hub::accept_offer` derivaria desta
            // oferta real (parse + atribuição de produção), salvo no
            // cenário legado, onde o mapa chega vazio a `run_peer`.
            let offer_json = serde_json::to_string(&offer).unwrap();
            let assignment =
                assign_offered_track_mids(tx_screen, tx_webcam, &parse_offered_video(&offer_json));
            let track_mids: Vec<(Track, Mid)> = if legacy_empty_assignment {
                Vec::new()
            } else {
                assignment
                    .iter()
                    .filter(|(_, mid)| !mid.is_empty())
                    .map(|(t, mid)| (*t, Mid::from(mid.as_str())))
                    .collect()
            };
            let mut host = host_rtc_config(9_000).build(Instant::now());
            host.add_local_candidate(
                Candidate::host(host_sock.local_addr().unwrap(), "udp").unwrap(),
            );
            let answer = host.sdp_api().accept_offer(offer).expect("host answer");
            viewer
                .sdp_api()
                .accept_answer(pending, answer)
                .expect("viewer accept answer");

            let hub = Hub::new(9_000, 0, 5, Arc::new(|| {}));
            hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
            if tx_webcam {
                hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
            } else {
                hub.set_webcam_available_layers(&[]);
            }
            hub.set_sender_tracks(tx_screen, tx_webcam);
            let layer_sel = Arc::new(Mutex::new(LayerSelector::new_on(both_rates(), Layer::High)));
            let webcam_sel = Arc::new(Mutex::new(if tx_webcam {
                LayerSelector::new_on(webcam_rates(), Layer::High)
            } else {
                LayerSelector::new(LayerRates::default())
            }));
            let (tx, rx) = channel::<Msg>();
            let tx_readers = tx.clone();
            let queued_video = Arc::new(AtomicUsize::new(0));
            let queued_webcam = Arc::new(AtomicUsize::new(0));
            let needs_kf = Arc::new(AtomicBool::new(false));
            let needs_kf_webcam = Arc::new(AtomicBool::new(false));
            let closed = Arc::new(AtomicBool::new(false));
            let info = Arc::new(Mutex::new(PeerInfo {
                id: 42,
                name: "loopback".into(),
                layer: Some(Layer::High.name().into()),
                webcam_layer: tx_webcam.then(|| Layer::High.name().into()),
                ..Default::default()
            }));
            let started = Instant::now();
            let has_webcam_mid = track_mids.iter().any(|(t, _)| *t == Track::Webcam);
            hub.peers.lock().unwrap().push(Peer {
                tx,
                info: info.clone(),
                queued_video: queued_video.clone(),
                needs_kf: needs_kf.clone(),
                closed: closed.clone(),
                layer_sel: layer_sel.clone(),
                webcam_sel: webcam_sel.clone(),
                has_webcam_mid,
                queued_webcam: queued_webcam.clone(),
                needs_kf_webcam: needs_kf_webcam.clone(),
                started,
            });
            hub.peer_count.store(1, Relaxed);
            let sockets: Vec<Arc<UdpSocket>> = vec![host_sock];
            spawn_udp_readers(&sockets, move |data, source, dest| {
                tx_readers.send(Msg::Packet { data, source, dest }).is_ok()
            })
            .expect("udp readers");
            let hub_weak = Arc::downgrade(&hub);
            let harness_layer_sel = layer_sel.clone();
            let qpc = hub.qpc;
            let peer_thread = std::thread::Builder::new()
                .name("instscreen-test-peer".into())
                .spawn(move || {
                    let _ = run_peer(
                        host,
                        sockets,
                        rx,
                        info,
                        Arc::new(|| {}),
                        qpc,
                        queued_video,
                        needs_kf,
                        closed,
                        42,
                        hub_weak,
                        layer_sel,
                        started,
                        track_mids,
                        webcam_sel,
                        queued_webcam,
                        needs_kf_webcam,
                        Vec::new(),
                    );
                })
                .expect("spawn run_peer");
            Self {
                hub,
                viewer,
                viewer_sock,
                screen_mid: video_mids[0],
                webcam_mid: video_mids.get(1).copied(),
                unknown_mid: video_mids.get(2).copied(),
                viewer_connected: false,
                received: Vec::new(),
                received_time: Vec::new(),
                control_cid,
                control_open: false,
                control_data: Vec::new(),
                layer_sel: harness_layer_sel,
                next_t: qpc_now_100ns(),
                peer_thread: Some(peer_thread),
            }
        }

        fn received_on(&self, mid: Mid) -> bool {
            self.received
                .iter()
                .any(|(m, data)| *m == mid && !data.is_empty())
        }

        fn received_mids(&self) -> Vec<Mid> {
            self.received.iter().map(|(m, _)| *m).collect()
        }

        #[allow(dead_code)]
        fn send_au(&mut self, track: Track) {
            self.send_au_layer(track, Layer::High);
        }

        fn send_au_layer(&mut self, track: Track, layer: Layer) {
            let t = self.next_t;
            self.next_t += 166_667; // ~60 fps em unidades de 100 ns
            let tag = match track {
                Track::Screen => 0x51,
                Track::Webcam => 0x52,
            };
            self.hub
                .send_video_track(track, au_bytes(tag, true), t, true, layer, 1);
        }

        fn wait_until(&mut self, timeout: Duration, mut done: impl FnMut(&Self) -> bool) -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                self.pump_viewer();
                if done(self) {
                    return true;
                }
                if Instant::now() >= deadline {
                    return done(self);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn write_control(&mut self, text: &str) -> bool {
            let Some(cid) = self.control_cid else {
                return false;
            };
            match self.viewer.channel(cid) {
                Some(mut ch) => ch.write(false, text.as_bytes()).unwrap_or(false),
                None => false,
            }
        }

        fn evidences(&self) -> Vec<BudgetEvidenceMsg> {
            self.control_data
                .iter()
                .filter_map(|t| parse_budget_evidence(t.as_bytes(), false))
                .collect()
        }

        /// Reenvia AUs decodificáveis da faixa (como um encoder a
        /// ~30 fps) bombeando o viewer até a mídia chegar no MID
        /// esperado da faixa ou o prazo estourar.
        fn wait_for_au(&mut self, track: Track) -> bool {
            self.wait_for_au_layer_timeout(track, Layer::High, Duration::from_secs(15))
        }

        fn wait_for_au_layer_timeout(
            &mut self,
            track: Track,
            layer: Layer,
            timeout: Duration,
        ) -> bool {
            let target = match track {
                Track::Screen => self.screen_mid,
                Track::Webcam => self.webcam_mid.expect("seção de webcam negociada"),
            };
            let deadline = Instant::now() + timeout;
            let mut last_send: Option<Instant> = None;
            loop {
                self.pump_viewer();
                if self.received_on(target) {
                    return true;
                }
                if Instant::now() >= deadline {
                    return self.received_on(target);
                }
                let due = last_send.is_none_or(|t| t.elapsed() >= Duration::from_millis(33));
                if self.viewer_connected && due {
                    self.send_au_layer(track, layer);
                    last_send = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn pump_for(&mut self, duration: Duration) {
            let deadline = Instant::now() + duration;
            while Instant::now() < deadline {
                self.pump_viewer();
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn close(&mut self) {
            self.hub.close_all();
            if let Some(thread) = self.peer_thread.take() {
                let _ = thread.join();
            }
        }

        fn pump_viewer(&mut self) {
            let sock = self.viewer_sock.clone();
            let mut buf = [0u8; 2048];
            while let Ok((n, source)) = sock.recv_from(&mut buf) {
                let dest = sock.local_addr().unwrap();
                let contents = buf[..n].try_into().unwrap();
                let input = Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: dest,
                        contents,
                    },
                );
                if self.viewer.accepts(&input) {
                    let _ = self.viewer.handle_input(input);
                }
            }
            let _ = self.viewer.handle_input(Input::Timeout(Instant::now()));
            let mut events = Vec::new();
            loop {
                match self.viewer.poll_output() {
                    Ok(Output::Transmit(t)) => {
                        let _ = sock.send_to(&t.contents, t.destination);
                    }
                    Ok(Output::Timeout(_)) => break,
                    Ok(Output::Event(e)) => events.push(e),
                    Err(_) => break,
                }
            }
            for e in events {
                self.on_viewer_event(e);
            }
        }

        fn on_viewer_event(&mut self, e: Event) {
            match e {
                Event::Connected => self.viewer_connected = true,
                Event::MediaData(d) => {
                    self.received.push((d.mid, d.data.to_vec()));
                    self.received_time.push((d.mid, d.time.numer() as i64));
                }
                Event::ChannelOpen(id, _) if Some(id) == self.control_cid => {
                    self.control_open = true;
                }
                Event::ChannelData(d) if Some(d.id) == self.control_cid => {
                    if !d.binary
                        && let Ok(text) = std::str::from_utf8(&d.data)
                    {
                        self.control_data.push(text.to_string());
                    }
                }
                _ => {}
            }
        }
    }

    impl Drop for MediaAddedLoopback {
        fn drop(&mut self) {
            self.hub.close_all();
            if let Some(thread) = self.peer_thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Quem encerra avisa o outro lado: sem a despedida, o viewer ficava 10 s
    /// "ao vivo" numa imagem congelada e a vaga de quem saía durava ~25 s.
    #[test]
    fn both_sides_notice_a_goodbye_at_once() {
        let connected = || {
            let mut pair = MediaAddedLoopback::new_with_tracks(1, false, true, true, false);
            // Uma sessão de verdade: com o canal de controle ainda abrindo,
            // o str0m engole a despedida e valem os prazos de sempre.
            assert!(pair.wait_until(Duration::from_secs(10), |p| p.control_open));
            assert!(pair.wait_for_au(Track::Screen));
            pair
        };
        let mut pair = connected();
        pair.hub.close_all();
        assert!(
            pair.wait_until(Duration::from_secs(2), |p| !p.viewer.is_alive()),
            "o viewer percebe o fim da transmissão"
        );
        let mut pair = connected();
        let addr = pair.viewer_sock.local_addr().unwrap();
        let socks = [(addr, pair.viewer_sock.clone())];
        say_goodbye(&mut pair.viewer, &socks);
        assert!(
            pair.wait_until(Duration::from_secs(2), |p| p
                .peer_thread
                .as_ref()
                .unwrap()
                .is_finished()),
            "o host percebe a saída do viewer"
        );
    }

    /// Regressão ponta a ponta do bug do MID de tela atribuído
    /// (Windows físico: viewer conectava, 0x0/0 fps nas duas
    /// faixas, encoder a 60 fps): Hub -> `run_peer` -> UDP/ICE/DTLS
    /// -> viewer real, com o mapa de atribuição não vazio derivado
    /// da oferta. O AU de tela chega no MID da tela, o de webcam no
    /// da webcam, a seção excedente não atribuída nunca recebe
    /// mídia e, com o mapa vazio (legado), a única seção de vídeo
    /// é a tela.
    #[test]
    fn hub_assigned_screen_and_webcam_mids_reach_viewer_loopback() {
        let mut assigned = MediaAddedLoopback::new(3, false, false);
        let unknown = assigned.unknown_mid.expect("terceira seção");
        assert!(
            assigned.wait_for_au(Track::Screen),
            "AU de tela com MID atribuído nunca chegou ao viewer (recebidos: {:?}, conectado: {})",
            assigned.received_mids(),
            assigned.viewer_connected
        );
        assert!(
            assigned.wait_for_au(Track::Webcam),
            "AU de webcam com MID atribuído nunca chegou ao viewer (recebidos: {:?})",
            assigned.received_mids()
        );
        assigned.pump_for(Duration::from_millis(250));
        assert!(
            !assigned.received_on(unknown),
            "MID desconhecido com mapa não vazio recebeu mídia: {:?}",
            assigned.received_mids()
        );
        assigned.close();

        let mut legacy = MediaAddedLoopback::new(1, true, false);
        assert!(
            legacy.wait_for_au(Track::Screen),
            "fallback legado (mapa vazio) perdeu a tela (recebidos: {:?}, conectado: {})",
            legacy.received_mids(),
            legacy.viewer_connected
        );
        legacy.close();
    }

    #[test]
    fn webcam_off_then_live_enable_reaches_connected_viewer() {
        let mut live = MediaAddedLoopback::new_with_tracks(2, false, false, true, false);
        assert!(
            live.wait_for_au(Track::Screen),
            "tela precisava fluir antes do toggle (recebidos: {:?})",
            live.received_mids()
        );
        let webcam_mid = live.webcam_mid.expect("viewer ofereceu duas seções");
        assert!(
            !live.received_on(webcam_mid),
            "webcam desligada não pode receber mídia (recebidos: {:?})",
            live.received_mids()
        );
        assert_eq!(
            live.hub.sender_tracks(),
            (true, false),
            "pré-condição: webcam desligada na admissão"
        );

        // Mesma sequência de `Session::set_webcam_enabled(true)`:
        // taxas/camadas efetivas primeiro, depois o flag de faixa ativa.
        live.hub
            .set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        live.hub.set_sender_tracks(true, true);
        assert!(
            live.wait_for_au_layer_timeout(Track::Webcam, Layer::Low, Duration::from_secs(3)),
            "viewer conectado com webcam OFF não recebeu a faixa ligada ao vivo (recebidos: {:?})",
            live.received_mids()
        );
        live.close();
    }

    #[test]
    fn webcam_disable_clears_accounting_and_frees_admission_budget() {
        let hub = Hub::new(9_000, 7_300, 5, Arc::new(|| {}));
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        let budget = upload_budget_kbps(7_300).min(u64::from(u32::MAX)) as u32;
        let (_, used_before) = hub.budget_snapshot();
        assert_eq!(used_before, 2_500 + 600, "tela baixa + webcam baixa");
        assert!(
            budget.saturating_sub(used_before) < 2_500,
            "antes de desligar não sobra orçamento para uma nova tela baixa"
        );

        hub.set_webcam_available_layers(&[]);
        assert_eq!(
            hub.budget_snapshot(),
            (budget, 2_500),
            "desligar webcam precisa zerar a contabilização dela"
        );
        assert!(
            budget.saturating_sub(2_500) >= 2_500,
            "depois de desligar, o orçamento liberado admite nova tela baixa"
        );
        let peers = hub.peers.lock().unwrap();
        let p = &peers[0];
        assert_eq!(p.webcam_sel.lock().unwrap().accounted_kbps(), 0);
        assert_eq!(p.info.lock().unwrap().webcam_layer, None);
    }

    #[test]
    fn webcam_activation_accounts_only_negotiated_mids_within_upload_budget() {
        let hub = Hub::new(9_000, 7_300, 5, Arc::new(|| {})); // orçamento 5_110
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        {
            let mut peers = hub.peers.lock().unwrap();
            assert!(peers[0].has_webcam_mid, "peer 1 negociou MID de webcam");
            peers[1].has_webcam_mid = false;
        }
        assert_eq!(accounted(&hub), 5_000, "duas telas baixas de 2_500");

        // 5_000 + 600 > 5_110: nem o peer com MID de webcam pode
        // ativar; o peer só-tela jamais entra na conta da webcam.
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        assert_eq!(
            hub.budget_snapshot(),
            (5_110, 5_000),
            "ativação da webcam não pode estourar o orçamento nem contar peer só-tela"
        );
        {
            let peers = hub.peers.lock().unwrap();
            assert_eq!(peers[0].webcam_sel.lock().unwrap().accounted_kbps(), 0);
            assert_eq!(peers[1].webcam_sel.lock().unwrap().accounted_kbps(), 0);
        }

        // Com saldo exato (orçamento 5_600), só o peer que negociou
        // o MID recebe a taxa baixa de 600; o só-tela segue zerado.
        *hub.upload_kbps.lock().unwrap() = 8_000;
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        assert_eq!(hub.budget_snapshot(), (5_600, 5_600));
        {
            let peers = hub.peers.lock().unwrap();
            let cam = peers[0].webcam_sel.lock().unwrap();
            assert_eq!(cam.effective(), Layer::Low);
            assert_eq!(cam.accounted_kbps(), 600);
            assert_eq!(peers[1].webcam_sel.lock().unwrap().accounted_kbps(), 0);
        }
    }

    #[test]
    fn inactive_webcam_offer_section_does_not_consume_webcam_budget() {
        let hub = Hub::new(9_000, 9_000, 5, Arc::new(|| {})); // orçamento 6_300
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        hub.set_sender_tracks(true, true);
        let mut viewer = crate::viewer::viewer_rtc_config().build(Instant::now());
        let mut vapi = viewer.sdp_api();
        vapi.add_media(
            MediaKind::Video,
            Direction::RecvOnly,
            Some("-".into()),
            Some("tela-track".into()),
            None,
        );
        vapi.add_media(
            MediaKind::Video,
            Direction::Inactive,
            Some("-".into()),
            Some("webcam-track".into()),
            None,
        );
        let (offer, _pending) = vapi.apply().expect("viewer offer");
        let offer_json = serde_json::to_string(&offer).unwrap();
        assert!(
            offer_json.contains("inactive"),
            "pré-condição: seção de webcam inativa na oferta: {offer_json}"
        );
        let result = hub.accept_offer(&offer_json, "Viewer", OfferRoute::LanHttp);
        let snapshot = hub.budget_snapshot();
        let (has_webcam_mid, webcam_accounted) = {
            let peers = hub.peers.lock().unwrap();
            match peers.first() {
                Some(p) => (
                    p.has_webcam_mid,
                    p.webcam_sel.lock().unwrap().accounted_kbps(),
                ),
                None => (false, 0),
            }
        };
        hub.close_all();
        result.expect("seção inativa não pode recusar a admissão da tela");
        assert_eq!(
            snapshot,
            (6_300, 2_500),
            "somente a tela baixa deve consumir orçamento; webcam inativa fica de fora"
        );
        assert!(
            !has_webcam_mid,
            "seção inativa não é MID de webcam negociável"
        );
        assert_eq!(webcam_accounted, 0);
    }

    #[test]
    fn webcam_skipped_peer_is_reconsidered_when_another_peer_leaves() {
        let hub = Hub::new(9_000, 7_300, 5, Arc::new(|| {})); // orçamento 5_110
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        assert_eq!(
            accounted(&hub),
            5_000,
            "duas telas baixas ocupam o orçamento"
        );
        {
            let peers = hub.peers.lock().unwrap();
            assert_eq!(peers[0].webcam_sel.lock().unwrap().accounted_kbps(), 0);
        }
        hub.kick(2);
        assert_eq!(
            accounted(&hub),
            3_100,
            "ao sair o segundo viewer, a webcam baixa (600) do primeiro precisa caber"
        );
        {
            let peers = hub.peers.lock().unwrap();
            assert_eq!(peers.len(), 1);
            let cam = peers[0].webcam_sel.lock().unwrap();
            assert_eq!(cam.effective(), Layer::Low);
            assert_eq!(cam.accounted_kbps(), 600);
        }
    }

    #[test]
    fn admission_reconciles_webcam_for_negotiated_mid_enabled_during_negotiation() {
        let hub = Hub::new(9_000, 7_300, 5, Arc::new(|| {})); // orçamento 5_110
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        hub.initial_admitted(2, Layer::Low);
        hub.reservations.lock().unwrap().push(Reservation {
            id: 2,
            layer: Layer::Low,
            kbps: 2_500,
            webcam: None,
            has_screen: true,
        });
        assert_eq!(accounted(&hub), 2_500, "oferta reservou só a tela");

        // Durante o STUN/SDP a câmera liga, na ordem de Session:
        // taxas/camadas efetivas primeiro, depois o flag de faixa ativa.
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        hub.set_sender_tracks(true, true);
        assert_eq!(
            hub.reservations.lock().unwrap()[0].webcam,
            None,
            "a reserva antiga só-tela não é reprecificada retroativamente"
        );

        let (mut peer, _rx, _info) = bare_peer(2, selector_on(Layer::Low, both_rates()));
        peer.has_webcam_mid = true;
        let (retarget, kbps) = hub
            .insert_peer_reserved(peer, 2)
            .expect("admissão reconcilia a webcam já ativa para o MID negociado");
        assert_eq!(retarget, None);
        assert_eq!(kbps, 2_500);
        assert_eq!(
            hub.budget_snapshot(),
            (5_110, 5_000),
            "tela baixa 2_500 + webcam alta 2_500 escolhidas por choose_tracks dentro do orçamento"
        );
        {
            let peers = hub.peers.lock().unwrap();
            let p = &peers[0];
            let cam = p.webcam_sel.lock().unwrap();
            assert_eq!(cam.effective(), Layer::High);
            assert_eq!(cam.accounted_kbps(), 2_500);
            assert_eq!(p.info.lock().unwrap().webcam_layer.as_deref(), Some("alta"));
        }
    }

    /// R4: quando o AU decodificável da baixa confirma o downgrade de
    /// uma tela na alta via `send_video` (`commit_admit`), o orçamento
    /// liberado precisa reavaliar na hora a webcam que ficara de fora
    /// -- sem remover peer nem mexer nas taxas.
    #[test]
    fn screen_downgrade_commit_reconsiders_webcam_budget() {
        let hub = Hub::new(9_000, 16_572, 5, Arc::new(|| {})); // orçamento 11_600
        let webcam_kfs = Arc::new(Mutex::new(Vec::new()));
        {
            let seen = webcam_kfs.clone();
            hub.set_on_keyframe_webcam_layer(Arc::new(move |layer: Layer| {
                seen.lock().unwrap().push(layer)
            }));
        }
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let (_rx_hi, _q_hi, _kf_hi, _info_hi) =
            fake_peer(&hub, 1, selector_on(Layer::High, both_rates()), true, None);
        let (_rx_lo, _q_lo, _kf_lo, _info_lo) =
            fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        assert_eq!(
            hub.budget_snapshot(),
            (11_600, 11_500),
            "duas telas ocupam 9_000 + 2_500 e a webcam de 600 fica de fora"
        );
        {
            let peers = hub.peers.lock().unwrap();
            for (idx, p) in peers.iter().enumerate() {
                assert_eq!(
                    p.webcam_sel.lock().unwrap().accounted_kbps(),
                    0,
                    "webcam do peer {} ainda fora do orçamento",
                    idx + 1
                );
            }
        }
        // A tela da alta inicia o downgrade para a baixa; o AU
        // decodificável da baixa confirma a troca no commit_admit.
        let sel_hi = hub.peers.lock().unwrap()[0].layer_sel.clone();
        assert_eq!(
            sel_hi.lock().unwrap().set_decode_pressure(true, 0),
            Some(Layer::Low)
        );
        hub.send_video_layer(au_bytes(1, true), 100, true, Layer::Low, 0);
        assert_eq!(
            hub.budget_snapshot(),
            (11_600, 6_200),
            "telas caem para 2_500 + 2_500 e as webcams de 600 entram sem remover peer"
        );
        {
            let peers = hub.peers.lock().unwrap();
            for (idx, p) in peers.iter().enumerate() {
                let cam = p.webcam_sel.lock().unwrap();
                assert_eq!(cam.effective(), Layer::Low, "webcam do peer {}", idx + 1);
                assert_eq!(cam.accounted_kbps(), 600, "webcam do peer {}", idx + 1);
            }
        }
        assert_eq!(
            *webcam_kfs.lock().unwrap(),
            vec![Layer::Low],
            "IDR da webcam reavaliada pedido ao encoder"
        );
    }

    /// R4: uma admissão recusada por orçamento depois de já remover a
    /// reserva deixa o saldo livre; a webcam que estava de fora nos
    /// peers existentes precisa ser reavaliada imediatamente, no
    /// próprio caminho de recusa.
    #[test]
    fn refused_insertion_after_reservation_removal_reconsiders_webcam_budget() {
        let hub = Hub::new(9_000, 11_000, 5, Arc::new(|| {})); // orçamento 7_700
        let webcam_kfs = Arc::new(Mutex::new(Vec::new()));
        {
            let seen = webcam_kfs.clone();
            hub.set_on_keyframe_webcam_layer(Arc::new(move |layer: Layer| {
                seen.lock().unwrap().push(layer)
            }));
        }
        hub.set_available_layers(&[(Layer::High, 9_000), (Layer::Low, 2_500)]);
        let _ = fake_peer(&hub, 1, selector_on(Layer::Low, both_rates()), true, None);
        let _ = fake_peer(&hub, 2, selector_on(Layer::Low, both_rates()), true, None);
        hub.reservations.lock().unwrap().push(Reservation {
            id: 3,
            layer: Layer::Low,
            kbps: 2_500,
            webcam: None,
            has_screen: true,
        });
        hub.set_webcam_available_layers(&[(Layer::High, 2_500), (Layer::Low, 600)]);
        assert_eq!(
            hub.budget_snapshot(),
            (7_700, 7_500),
            "duas telas (5_000) + reserva (2_500) não deixam caber a webcam de 600"
        );
        // O upload medido cai durante o STUN/SDP: orçamento 6_300.
        *hub.upload_kbps.lock().unwrap() = 9_000;
        let (mut peer, _rx, _info) = bare_peer(3, selector_on(Layer::Low, both_rates()));
        peer.has_webcam_mid = false;
        let err = hub.insert_peer_reserved(peer, 3).unwrap_err();
        assert!(err.contains("não comporta"), "{err}");
        assert_eq!(hub.peers().len(), 2, "terceira tela recusada não registra");
        assert!(
            hub.reservations.lock().unwrap().is_empty(),
            "reserva removida na recusa"
        );
        assert_eq!(
            hub.budget_snapshot(),
            (6_300, 6_200),
            "após remover a reserva sobram 1_300; as webcams de 600 dos peers entram"
        );
        {
            let peers = hub.peers.lock().unwrap();
            for (idx, p) in peers.iter().enumerate() {
                let cam = p.webcam_sel.lock().unwrap();
                assert_eq!(cam.effective(), Layer::Low, "webcam do peer {}", idx + 1);
                assert_eq!(cam.accounted_kbps(), 600, "webcam do peer {}", idx + 1);
            }
        }
        assert_eq!(
            *webcam_kfs.lock().unwrap(),
            vec![Layer::Low],
            "IDR da webcam reavaliada pedido ao encoder"
        );
    }

    /// R4: a evidência de orçamento atravessa SCTP real de loopback
    /// e nomeia o último AU ESCRITO pelo `run_peer` de produção --
    /// camada real carregada no `Msg` (aqui: hub passando a enviar
    /// a baixa, como TWCC/pressão fariam) e o timestamp RTP
    /// efetivamente transmitido (presente entre os tempos
    /// recebidos pelo viewer naquela faixa). Uma segunda consulta
    /// renova a prova nomeando um AU mais novo; nenhuma mensagem
    /// de clique (`ifc1`/`ifa1`/`ifd1`) trafega neste caminho.
    #[test]
    fn budget_evidence_travels_real_sctp_loopback_from_last_written_au() {
        let mut lb = MediaAddedLoopback::new(2, false, true);
        assert!(
            lb.wait_until(Duration::from_secs(15), |lb| lb.control_open
                && lb.viewer_connected),
            "canal de controle não abriu em loopback (aberto: {}, conectado: {})",
            lb.control_open,
            lb.viewer_connected
        );
        assert!(lb.wait_for_au(Track::Screen), "AU de tela nunca chegou");
        // Consulta 1: resposta nomeia um AU alto escrito, com o
        // RTP transmitido dele.
        assert!(lb.write_control(&format_budget_query("5e5510000001", 1, Track::Screen)));
        assert!(
            lb.wait_until(Duration::from_secs(15), |lb| {
                lb.evidences().iter().any(|e| {
                    e.track == Track::Screen
                        && e.layer == Layer::High
                        && lb
                            .received_time
                            .iter()
                            .any(|(m, t)| *m == lb.screen_mid && *t == e.rtp_ticks)
                })
            }),
            "evidência alta com RTP transmitido nunca chegou: {:?}",
            lb.control_data
        );
        let first = lb
            .evidences()
            .into_iter()
            .find(|e| e.track == Track::Screen && e.layer == Layer::High)
            .expect("evidência alta");
        assert_eq!(first.session, "5e5510000001");
        assert_eq!(first.seq, 1);
        // Troca real da camada escrita, dirigida pela pressão de
        // decode como em produção (o seletor do peer despromove;
        // o hub passa a admitir o decodificável da baixa; o
        // `run_peer` o escreve com a camada do `Msg`): a próxima
        // consulta é respondida com a baixa de um AU novo.
        lb.layer_sel
            .lock()
            .unwrap()
            .set_decode_pressure(true, 1_000);
        for _ in 0..3 {
            lb.send_au_layer(Track::Screen, Layer::Low);
            lb.pump_for(Duration::from_millis(60));
        }
        assert!(lb.write_control(&format_budget_query("5e5510000001", 2, Track::Screen)));
        assert!(
            lb.wait_until(Duration::from_secs(15), |lb| {
                lb.evidences().iter().any(|e| {
                    e.seq == 2
                        && e.layer == Layer::Low
                        && e.rtp_ticks != first.rtp_ticks
                        && lb
                            .received_time
                            .iter()
                            .any(|(m, t)| *m == lb.screen_mid && *t == e.rtp_ticks)
                })
            }),
            "evidência baixa renovada nunca chegou: {:?}",
            lb.control_data
        );
        // O ack de clique permanece intocado: nada de
        // ifc1/ifa1/ifd1 neste caminho (nem asks foram feitos).
        assert!(
            lb.control_data
                .iter()
                .all(|t| !t.starts_with(FOCUS_DELIVERED_WIRE_PREFIX)
                    && !t.starts_with(FOCUS_CLASS_WIRE_PREFIX)
                    && !t.starts_with(FOCUS_REQUEST_WIRE_PREFIX)),
            "canal de clique contaminado: {:?}",
            lb.control_data
        );
        lb.close();
    }

    /// Compatibilidade do canal de pressão (1.4): o espectador nativo
    /// real (`viewer_rtc_config` como embarcado) oferece o canal de
    /// controle junto da mídia; o host de produção responde com a seção
    /// de aplicação/SCTP e o ofertante aceita a resposta — mídia e
    /// TWCC inalterados, sem renegociação. (Espectadores sem o canal
    /// seguem cobertos por `production_negotiation_carries_twcc_nack_rtx`,
    /// cuja oferta não cria canal algum.)
    #[test]
    fn native_pressure_channel_negotiates_with_host() {
        let mut viewer = crate::viewer::viewer_rtc_config().build(Instant::now());
        let mut vapi = viewer.sdp_api();
        let vmid = vapi.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        vapi.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let cid = vapi.add_channel(DECODE_PRESSURE_CHANNEL_LABEL.into());
        let (offer, pending) = vapi.apply().expect("viewer offer with channel");
        let offer_json = serde_json::to_string(&offer).unwrap();
        assert!(offer_json.contains("sctp"), "{offer_json}");
        let mut host = host_rtc_config(9_000).build(Instant::now());
        let answer = host.sdp_api().accept_offer(offer).expect("host answer");
        let answer_json = serde_json::to_string(&answer).unwrap();
        assert!(answer_json.contains("sctp"), "{answer_json}");
        for needle in ["profile-level-id=64002a", "packetization-mode=1"] {
            assert!(answer_json.contains(needle), "{answer_json}");
        }
        viewer
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("accept answer with channel");
        assert!(host.writer(vmid).is_some(), "mídia negociada como antes");
        let _ = cid;
    }
}
