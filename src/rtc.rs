//! WebRTC fan-out: one str0m `Rtc` per viewer, all fed from the SAME encoded frames (D6).
//! Media goes P2P (DTLS-SRTP); nothing passes through a server (N7).

use anyhow::{Context, Result, anyhow, bail};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::ops::Deref;
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use str0m::bwe::BweKind;
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::media::h264::{SpsProfile, classify_sps_profile, parse_sps_profile, profile_level_id};

/// Minimum per-viewer bitrate; below this a new viewer is refused (CP4, M4.7).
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
    pub loss_pct: Option<f32>,
    pub sent_kbps: u32,
}

enum Msg {
    Packet {
        data: PacketBuf,
        source: SocketAddr,
        dest: SocketAddr,
    },
    Video(Arc<[u8]>, i64, bool),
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
}

/// Callbacks from peers back into the session (keyframe requests).
pub type KeyframeFn = Arc<dyn Fn() + Send + Sync>;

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

/// Coalesces only the FIRST keyframe request of each admitted peer.
/// The encoder's `IdrGate` stays the single limiter of emitted IDRs (at
/// most one per second per layer, clocked by real emissions); this only
/// decides WHEN the initial request is forwarded to `on_keyframe`: at once
/// for an isolated peer, or once when the last connecting mate is ready /
/// the cap expires. Initial-class asks (peer not yet delivered a keyframe)
/// include its first PLI/FIR and congestion recovery -- forwarding those
/// at once would emit the cohort IDR early and re-lock the gate; recovery
/// of an already-delivered peer, the preview and the safety IDR bypass
/// this unchanged. Caller-supplied monotonic ms (synthetic in tests).
#[derive(Debug, Default)]
struct InitialIdrCoalescer {
    /// Admitted peers of the current cohort generation not yet ready.
    /// Cleared when a cohort fires: leftovers of the expired cohort must
    /// not block the next cohort (see `fire_cohort`).
    waiting: Vec<u64>,
    /// Ready peers whose initial request is coalesced in the open cohort.
    pending: Vec<u64>,
    /// Peers whose initial request already fired (or was served by a mate).
    done: Vec<u64>,
    /// Cohort deadline (ms); `Some` only while a cohort is open.
    deadline_ms: Option<u64>,
}

impl InitialIdrCoalescer {
    /// A peer was admitted (registered with the hub, before its thread ran).
    fn admitted(&mut self, id: u64) {
        if !self.waiting.contains(&id) && !self.pending.contains(&id) && !self.done.contains(&id) {
            self.waiting.push(id);
        }
    }

    /// One ask from a really-ready peer (connected + negotiable video
    /// payload): its first request, a re-ask while pending (peer-loop
    /// poll, undelivered PLI/recovery) -- all the same transition. Fires
    /// at once when nobody else is connecting; otherwise joins (or opens)
    /// the cohort without moving its deadline, and fires when the last
    /// mate is ready/gone or the cap expires, whichever comes first.
    fn request(&mut self, id: u64, now_ms: u64) -> Initial {
        if self.done.contains(&id) {
            return Initial::Done;
        }
        self.waiting.retain(|p| *p != id);
        if !self.pending.contains(&id) {
            if self.deadline_ms.is_none() {
                if self.waiting.is_empty() {
                    self.done.push(id);
                    return Initial::Fire;
                }
                self.deadline_ms = Some(now_ms.saturating_add(INITIAL_IDR_DEFERRAL_CAP_MS));
            }
            self.pending.push(id);
        }
        // Pending (new or re-ask): fire when the cohort is complete or the
        // anchored cap expires, whichever comes first.
        let due = self.deadline_ms.is_none_or(|deadline| now_ms >= deadline);
        if due || self.waiting.is_empty() {
            self.fire_cohort()
        } else {
            Initial::Pending
        }
    }

    /// The peer is gone for coalescing purposes: thread exit (close, kick,
    /// ICE failure), a failed admission after slot reservation (SDP, socket
    /// or spawn error), or exclusion of a connected peer that negotiated
    /// no video payload. It stops blocking its cohort, and a cohort left
    /// with nobody pending is cancelled so a later peer never joins a
    /// stale deadline.
    fn gone(&mut self, id: u64) {
        self.waiting.retain(|p| *p != id);
        self.pending.retain(|p| *p != id);
        self.done.retain(|p| *p != id);
        if self.pending.is_empty() {
            self.deadline_ms = None;
        }
    }

    /// Closes the cohort: every pending peer is served by the single fire
    /// the caller is about to send through the encoder's IDR gate.
    ///
    /// Peers still `waiting` when the cohort fires are leftovers of this
    /// expired cohort generation (e.g. a dead peer that never got ICE):
    /// they are forgotten as blockers so the NEXT cohort of ready peers
    /// is released at once instead of paying another full deferral cap
    /// behind a peer that already missed its cohort. Forgetting is not
    /// `done`: a leftover that becomes ready later is unknown to
    /// `request` and so fires (or joins the then-open) cohort with its
    /// own initial IDR, exactly like a fresh admission. This changes
    /// only coalescing, never the ICE timeout or slot reservation.
    fn fire_cohort(&mut self) -> Initial {
        for id in self.pending.drain(..) {
            if !self.done.contains(&id) {
                self.done.push(id);
            }
        }
        self.deadline_ms = None;
        self.waiting.clear();
        Initial::Fire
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

    /// Fire one recovery ask now if eligible and outside the window;
    /// firing re-anchors the window. Ineligible asks never anchor.
    fn try_fire(&mut self, now_ms: u64, eligible: bool) -> bool {
        if self.due(now_ms, eligible) {
            self.last_anchor_ms = Some(now_ms);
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

pub struct Hub {
    peers: Mutex<Vec<Peer>>,
    /// Lock-free peer count so 60 fps video and 50 Hz audio skip locking/allocating with 0 viewers.
    peer_count: AtomicUsize,
    /// In-flight `accept_offer` calls (closes admission TOCTOU race during STUN gathering).
    joining: AtomicUsize,
    /// Names kicked this session: refused on (auto-)reconnect.
    banned: Mutex<Vec<String>>,
    /// Private: only names the streamer accepted get in; the others wait in `pending`.
    pub private: AtomicBool,
    allowed: Mutex<Vec<String>>,
    /// Names knocking (and when they last asked): their viewer asks again every few seconds.
    pending: Mutex<Vec<(String, Instant)>>,
    next_id: AtomicU64,
    pub max_peers: Mutex<usize>,
    /// Upload budget in kbps (0 = unknown, rely on BWE only).
    pub upload_kbps: Mutex<u32>,
    pub preset_kbps: Mutex<u32>,
    on_keyframe: KeyframeFn,
    qpc: QpcClock,
    /// First-image cohort state (see [`InitialIdrCoalescer`]).
    initial_idr: Mutex<InitialIdrCoalescer>,
    created: Instant,
}

pub(crate) fn has_name(list: &[String], name: &str) -> bool {
    list.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// Slot reservation guard: releases the `joining` count, and (while the
/// cohort registration is still armed) unregisters the peer from
/// first-image coalescing. Armed at reservation; disarmed only when the
/// peer thread actually spawns (its exit then owns the cleanup), so every
/// early error return after reservation cancels both registrations.
struct JoinGuard<'a> {
    joining: &'a AtomicUsize,
    armed: bool,
    cohort: Option<(&'a Hub, u64)>,
}
impl Drop for JoinGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.joining.fetch_sub(1, Relaxed);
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
        Arc::new(Self {
            peers: Mutex::new(Vec::new()),
            peer_count: AtomicUsize::new(0),
            joining: AtomicUsize::new(0),
            banned: Mutex::new(Vec::new()),
            private: Default::default(),
            allowed: Mutex::new(Vec::new()),
            pending: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            max_peers: Mutex::new(max_peers),
            upload_kbps: Mutex::new(upload_kbps),
            preset_kbps: Mutex::new(preset_kbps),
            on_keyframe,
            qpc: QpcClock::new(),
            initial_idr: Mutex::new(InitialIdrCoalescer::default()),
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

    pub fn len(&self) -> usize {
        self.peer_count.load(Relaxed)
    }

    /// Registers an admitted peer as still-connecting for first-image
    /// coalescing. Called at slot reservation in `accept_offer` -- before
    /// SDP parsing, STUN gathering or any socket work, with no lock held
    /// across the network -- so a peer that already holds a reserved slot
    /// blocks its cohort from the start instead of only appearing here
    /// after negotiation. Every path that drops the reservation without
    /// a running thread (guard drop on error, spawn failure) must call
    /// `initial_gone` for the same id; the thread exit path does too.
    fn initial_admitted(&self, id: u64) {
        self.initial_idr.lock().unwrap().admitted(id);
    }

    /// One initial-class ask from a really-ready peer (see the coalescer):
    /// first request, pending re-ask, undelivered PLI/recovery -- one entry.
    fn initial_request(&self, id: u64) -> Initial {
        let now_ms = self.created.elapsed().as_millis() as u64;
        self.initial_idr.lock().unwrap().request(id, now_ms)
    }

    /// The peer no longer blocks its cohort (exit, failed admission, or
    /// connected without a negotiable video payload).
    fn initial_gone(&self, id: u64) {
        self.initial_idr.lock().unwrap().gone(id);
    }

    /// Time left until the open cohort's deferral cap expires, if any.
    /// `run_peer` caps its `recv_timeout` by this so the cap fires on
    /// time instead of overshooting by up to one extra 250 ms wake.
    fn initial_deadline_wait(&self) -> Option<Duration> {
        let deadline_ms = self.initial_idr.lock().unwrap().deadline_ms?;
        let now_ms = self.created.elapsed().as_millis() as u64;
        Some(Duration::from_millis(deadline_ms.saturating_sub(now_ms)))
    }

    /// Bitrate the encoder should use now (D6, D8).
    pub fn target_kbps(&self) -> u32 {
        let peers = self.peers();
        let bwes: Vec<Option<u32>> = peers
            .iter()
            .filter(|p| p.connected)
            .map(|p| p.bwe_kbps)
            .collect();
        target_kbps(
            *self.preset_kbps.lock().unwrap(),
            &bwes,
            *self.upload_kbps.lock().unwrap(),
            bwes.len(),
        )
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
        {
            let mut peers = self.peers.lock().unwrap();
            peers.retain(|p| {
                let info = p.info.lock().unwrap();
                let keep = info.id != id;
                if !keep {
                    kicked.push(info.name.clone());
                    let _ = p.tx.send(Msg::Close);
                }
                keep
            });
            self.peer_count.store(peers.len(), Relaxed);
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
            let _ = p.tx.send(Msg::Close);
        }
        self.peer_count.store(0, Relaxed);
    }

    /// Same encoded access unit to every peer: one encode, zero extra copies (D6).
    pub fn send_video(&self, data: Arc<[u8]>, capture_time_100ns: i64, keyframe: bool) {
        if self.peer_count.load(Relaxed) == 0 {
            return;
        }
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|p| {
            if !keyframe && p.queued_video.load(Relaxed) >= MAX_QUEUED_VIDEO {
                p.needs_kf.store(true, Relaxed);
                return true;
            }
            p.queued_video.fetch_add(1, Relaxed);
            if p.tx
                .send(Msg::Video(data.clone(), capture_time_100ns, keyframe))
                .is_err()
            {
                p.queued_video.fetch_sub(1, Relaxed);
                false
            } else {
                true
            }
        });
        self.peer_count.store(peers.len(), Relaxed);
    }

    /// Opus packet; `rtp_time` in 48 kHz units.
    #[cfg_attr(target_os = "linux", allow(dead_code))] // fed by the audio capture backend; Linux one comes later
    pub fn send_audio(&self, data: &[u8], rtp_time: u64) {
        if self.peer_count.load(Relaxed) == 0 {
            return;
        }
        let mut peers = self.peers.lock().unwrap();
        if peers.is_empty() {
            self.peer_count.store(0, Relaxed);
            return;
        }
        let data: Arc<[u8]> = Arc::from(data);
        peers.retain(|p| p.tx.send(Msg::Audio(data.clone(), rtp_time)).is_ok());
        self.peer_count.store(peers.len(), Relaxed);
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
        // Atomically reserve a slot before slow STUN gathering so concurrent offers cannot exceed max_peers.
        let (mut guard, id) = {
            let peers = self.peers.lock().unwrap();
            let active = peers.len() + self.joining.load(Relaxed);
            if let Some(reason) = admission(
                active,
                *self.max_peers.lock().unwrap(),
                *self.upload_kbps.lock().unwrap(),
            ) {
                bail!(reason);
            }
            // Reserve the slot and register the joiner before releasing
            // admission to the next offer. The guard rolls back both.
            let id = self.next_id.fetch_add(1, Relaxed);
            self.initial_admitted(id);
            self.joining.fetch_add(1, Relaxed);
            (
                JoinGuard {
                    joining: &self.joining,
                    armed: true,
                    cohort: Some((self, id)),
                },
                id,
            )
        };
        let offer: SdpOffer = serde_json::from_str(offer_json).context("oferta SDP inválida")?;
        // No BWE: its pacer queues up to ~2 s when the encoder overshoots the estimate. We prefer loss to lag.
        let mut rtc_cfg = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(None)
            .set_stats_interval(Some(Duration::from_secs(1)));
        // Offer the High 4.2 the encoders actually emit (see the helper).
        add_h264_high_4_2(&mut rtc_cfg);
        let mut rtc = rtc_cfg.build(Instant::now());

        let sockets = gather_candidates(&mut rtc, route)?;
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| anyhow!("SDP: {e}"))?;
        let answer_json = serde_json::to_string(&answer)?;

        let info = Arc::new(Mutex::new(PeerInfo {
            id,
            name: clean,
            ..Default::default()
        }));
        let queued_video = Arc::new(AtomicUsize::new(0));
        let needs_kf = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel::<Msg>();
        let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
        {
            let tx = tx.clone();
            spawn_udp_readers(&sockets, move |data, source, dest| {
                tx.send(Msg::Packet { data, source, dest }).is_ok()
            })?;
        }
        // Register the peer before spawning so fast exit cleanup can never miss it.
        {
            let mut peers = self.peers.lock().unwrap();
            peers.push(Peer {
                tx,
                info: info.clone(),
                queued_video: queued_video.clone(),
                needs_kf: needs_kf.clone(),
            });
            self.peer_count.store(peers.len(), Relaxed);
            guard.armed = false;
            guard.cohort = None;
            self.joining.fetch_sub(1, Relaxed);
        }
        let hub = Arc::downgrade(self);
        let hub_peer = hub.clone();
        let info2 = info.clone();
        let kf = self.on_keyframe.clone();
        let qpc = self.qpc;
        if let Err(e) = std::thread::Builder::new()
            .name("instscreen-peer".into())
            .spawn(move || {
                crate::prio::below_normal("Network");
                let started = Instant::now();
                if let Err(e) = run_peer(
                    rtc,
                    sockets,
                    rx,
                    info2.clone(),
                    kf,
                    qpc,
                    queued_video,
                    needs_kf,
                    id,
                    hub_peer,
                ) {
                    eprintln!("[peer {id}] encerrado: {e:#}");
                }
                let i = info2.lock().unwrap().clone();
                log_connection(i.connected, &i.route, started.elapsed());
                if let Some(h) = hub.upgrade() {
                    h.initial_gone(id);
                    let mut peers = h.peers.lock().unwrap();
                    peers.retain(|p| p.info.lock().unwrap().id != id);
                    h.peer_count.store(peers.len(), Relaxed);
                }
            })
        {
            let mut peers = self.peers.lock().unwrap();
            peers.retain(|p| p.info.lock().unwrap().id != id);
            self.peer_count.store(peers.len(), Relaxed);
            // No thread ran to cancel the registration on exit: do it
            // here (same cleanup as the thread-exit path), or the
            // orphaned id would block every later cohort up to the cap.
            drop(peers);
            self.initial_gone(id);
            return Err(e.into());
        }
        Ok(answer_json)
    }
}

/// Binds one socket per usable interface and adds host candidates (plus
/// server-reflexive ones when `route` collects them) to `rtc`.
/// Shared by the host (answerer) and the native viewer (offerer).
pub fn gather_candidates(rtc: &mut Rtc, route: OfferRoute) -> Result<Vec<UdpSocket>> {
    let sockets = bind_sockets()?;
    add_local_candidates(rtc, &sockets, route, &|sock, timeout| {
        crate::stun::public_addr(sock, timeout)
    })?;
    Ok(sockets)
}

/// Adds a host candidate for every socket and, only on routes that collect
/// reflexive candidates (`OfferRoute::collects_reflexive_candidates`), a
/// server-reflexive one from `lookup`. The lookup is injected so tests can
/// count attempts deterministically instead of depending on a public STUN
/// server answering. STUN runs on all usable sockets in parallel (returns
/// on first reply; max 1500 ms) with the pre-2.3 eligibility rule intact:
/// IPv4 learns the NAT/CGNAT mapping, IPv6 discovers NAT66/NPTv6 mappings,
/// and an already-public IPv4 address skips the lookup.
fn add_local_candidates<F>(
    rtc: &mut Rtc,
    sockets: &[UdpSocket],
    route: OfferRoute,
    lookup: &F,
) -> Result<()>
where
    F: Fn(&UdpSocket, Duration) -> Option<SocketAddr> + Sync,
{
    let srflx: Vec<Option<SocketAddr>> = if route.collects_reflexive_candidates() {
        std::thread::scope(|sc| {
            let hs: Vec<_> = sockets
                .iter()
                .map(|s| {
                    sc.spawn(move || {
                        let local = s.local_addr().ok()?;
                        if local.is_ipv4() && !is_private_or_cgnat(local.ip()).0 {
                            return None;
                        }
                        lookup(s, Duration::from_millis(1500)).filter(|p| *p != local)
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().ok().flatten()).collect()
        })
    } else {
        vec![None; sockets.len()]
    };
    for (s, public) in sockets.iter().zip(srflx) {
        let local = s.local_addr()?;
        if let Ok(c) = Candidate::host(local, "udp") {
            rtc.add_local_candidate(c);
        }
        if let Some(public) = public
            && let Ok(c) = Candidate::server_reflexive(public, local, "udp")
        {
            rtc.add_local_candidate(c);
        }
    }
    Ok(())
}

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

/// Guard against `str0m` SendQueue bufferbloat: returns `(should_send, request_kf)` and updates `awaiting_kf`.
pub(crate) fn shed_video_frame(
    congested: bool,
    keyframe: bool,
    awaiting_kf: &mut bool,
) -> (bool, bool) {
    if congested && !keyframe {
        *awaiting_kf = true;
        (false, true)
    } else if *awaiting_kf && !keyframe {
        (false, true)
    } else {
        *awaiting_kf = false;
        (true, false)
    }
}

/// min(preset, worst connected peer's BWE, 70% of upload / N), never below min(MIN_KBPS/2, preset).
pub fn target_kbps(preset: u32, bwes: &[Option<u32>], upload: u32, n: usize) -> u32 {
    let floor = (MIN_KBPS / 2).min(preset);
    let mut t = preset;
    for b in bwes.iter().flatten() {
        t = t.min((*b).max(floor));
    }
    if upload > 0 && n > 0 {
        let cap = (upload as u64 * 7 / 10 / n as u64).min(u32::MAX as u64) as u32;
        t = t.min(cap);
    }
    t.max(floor)
}

pub fn admission(n: usize, max: usize, upload: u32) -> Option<String> {
    if n >= max {
        return Some(format!("A sala está cheia ({max} viewers)."));
    }
    if upload > 0 && (upload as u64 * 7 / 10 / (n as u64 + 1)) < MIN_KBPS as u64 {
        return Some("O upload de quem transmite não comporta mais um viewer.".into());
    }
    None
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

/// Brief-upgrade access from a peer thread: the `Arc` lives only inside
/// this helper (never retained past the call, so dropping the session
/// still closes the hub under live threads), and the caller fires
/// `on_keyframe` only after it drops. Dropped hub answers `Done` (cancel).
fn weak_initial_request(hub: &Weak<Hub>, id: u64) -> Initial {
    match hub.upgrade() {
        Some(h) => h.initial_request(id),
        None => Initial::Done,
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
    peer_id: u64,
    hub: Weak<Hub>,
) -> Result<()> {
    let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
        .into_iter()
        .filter_map(|s| s.local_addr().ok().map(|a| (a, s)))
        .collect();
    let mut video_mid: Option<Mid> = None;
    let mut video_sps = SpsPtState::AwaitingSps;
    let mut video_negotiable = false;
    let mut audio: Option<(Mid, Pt)> = None;
    let mut connected = false;
    let mut awaiting_kf = false;
    let mut disconnected_at: Option<Instant> = None;
    let mut initial = Initial::Idle;
    // True once a keyframe AU was actually written to this peer: splits
    // initial-class requests (coalesced) from delivered-peer recovery.
    let mut sent_keyframe = false;
    // Recovery-ask suppression anchored at cohort fulfillment
    // (see `RecoveryThrottle`); replaces the stale `last_kf` clock
    // that was never restarted when the cohort fired.
    let mut recovery = RecoveryThrottle::default();
    let mut sent_bytes = 0u64;
    let mut sent_mark = (Instant::now(), 0u64);
    let started = Instant::now();
    // Kick str0m's ICE agent immediately (poll_timeout stays None until the first Timeout input,
    // which otherwise stalls ICE connectivity checks for the full 1 s stats interval).
    rtc.handle_input(Input::Timeout(started))?;
    loop {
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(e) => match e {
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
                        } else {
                            audio = pick_pt(&mut rtc, m.mid, Codec::Opus).map(|pt| (m.mid, pt));
                        }
                    }
                    Event::KeyframeRequest(_) => {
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
                        if recovery.try_fire(now_ms, eligible) {
                            on_keyframe();
                        }
                    }
                    Event::EgressBitrateEstimate(
                        BweKind::Twcc { estimate, .. } | BweKind::Remb { estimate, .. },
                    ) => {
                        info.lock().unwrap().bwe_kbps = Some((estimate.as_u64() / 1000) as u32);
                    }
                    Event::PeerStats(s) => {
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
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        disconnected_at.get_or_insert_with(Instant::now);
                    }
                    Event::IceConnectionStateChange(
                        IceConnectionState::Connected | IceConnectionState::Completed,
                    ) => {
                        disconnected_at = None;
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
                h.initial_gone(peer_id);
            }
        }
        if initial != Initial::Done && initial_video_ready(connected, video_negotiable) {
            // Anchor recovery suppression at the cohort-served
            // transition, whichever peer fired it: `Fire` (this peer
            // sends the single request) and `Done` (a mate fired it;
            // learned here on the next poll) both mean the cohort IDR
            // is already on its way to this peer.
            let now_ms = started.elapsed().as_millis() as u64;
            match weak_initial_request(&hub, peer_id) {
                Initial::Fire => {
                    initial = Initial::Done;
                    recovery.anchor(now_ms);
                    on_keyframe();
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
            if recovery.try_fire(now_ms, eligible) {
                on_keyframe();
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
        let wait = if initial == Initial::Pending {
            match hub.upgrade().and_then(|h| h.initial_deadline_wait()) {
                Some(deadline_wait) => wait.min(deadline_wait),
                None => wait,
            }
        } else {
            wait
        };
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
                            if rtc.accepts(&input) {
                                rtc.handle_input(input)?;
                            }
                        }
                    }
                    Msg::Video(data, t, keyframe) => {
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
                        if connected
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
                        if let (true, Some(mid), Some((pt, _))) =
                            (connected, video_mid, video_sps.locked())
                        {
                            // Guard against SendQueue bufferbloat: str0m's SendQueue is unbounded,
                            // so if unsent packets exceed 100 ms or 180 KB, shed inter-frames and
                            // wait for a fresh keyframe once the queue drains.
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
                                shed_video_frame(congested, keyframe, &mut awaiting_kf);
                            if req_kf {
                                needs_kf.store(true, Relaxed);
                            }
                            if send_now && let Some(w) = rtc.writer(mid) {
                                sent_bytes += data.len() as u64;
                                let rtp = MediaTime::from_90khz((t.max(0) as u64) * 9 / 1000);
                                w.playout_delay(MediaTime::ZERO, MediaTime::ZERO).write(
                                    pt,
                                    qpc.instant(t),
                                    rtp,
                                    data,
                                )?;
                                if keyframe {
                                    sent_keyframe = true;
                                    // Cohort fulfillment delivered to
                                    // this peer: anchor suppression so a
                                    // stale PLI generated before this IDR
                                    // arrived cannot ask for a second one.
                                    recovery.anchor(started.elapsed().as_millis() as u64);
                                }
                            }
                        } else if connected && video_mid.is_some() && video_sps.is_awaiting() {
                            // No SPS-bearing AU yet (the first SDP preceded
                            // the first frames): pre-IDR frames are
                            // undecodable for this peer anyway; ask for IDR.
                            // With an incompatible SPS observed instead,
                            // this branch stays silent: asking again would
                            // only re-emit an equally incompatible IDR.
                            needs_kf.store(true, Relaxed);
                        }
                    }
                    Msg::Audio(data, rtp_time) => {
                        if let (true, Some((mid, pt))) = (connected, audio)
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
                        rtc.disconnect();
                        while let Ok(out) = rtc.poll_output() {
                            match out {
                                Output::Transmit(t) => {
                                    if let Some((_, s)) =
                                        sock_map.iter().find(|(a, _)| *a == t.source)
                                    {
                                        let _ = s.send_to(&t.contents, t.destination);
                                    }
                                }
                                Output::Timeout(_) => break,
                                Output::Event(_) => {}
                            }
                        }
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
        assert_eq!(target_kbps(6000, &[], 0, 0), 6000);
        assert_eq!(target_kbps(6000, &[Some(9000), Some(3000)], 0, 2), 3000); // worst peer wins
        assert_eq!(target_kbps(6000, &[None], 20000, 4), 3500); // 70% of 20 Mbps / 4
        assert_eq!(target_kbps(6000, &[Some(100)], 0, 1), MIN_KBPS / 2); // floor
        assert_eq!(target_kbps(400, &[Some(100)], 0, 1), 400); // custom preset below MIN_KBPS/2
        assert_eq!(target_kbps(6000, &[None], 10_000_000, 1), 6000); // no u32 overflow on huge upload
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
        let mut host_cfg = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(None);
        add_h264_high_4_2(&mut host_cfg);
        let mut host = host_cfg.build(Instant::now());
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

    #[test]
    fn admission_rule() {
        assert!(admission(5, 5, 0).is_some());
        assert!(admission(2, 5, 0).is_none());
        assert!(admission(3, 5, 8000).is_some()); // 5.6 Mbps / 4 = 1.4 < 1.5
        assert!(admission(2, 5, 8000).is_none()); // 5.6 / 3 = 1.87
    }
    #[test]
    fn names() {
        assert_eq!(clean_name("  "), "Amigo");
        assert_eq!(clean_name("a\u{7}b"), "ab");
        assert_eq!(clean_name(&"x".repeat(50)).len(), 24);
    }
    /// Regression (2.3 LAN/STUN): the route that carried the offer decides
    /// whether reflexive gathering is even attempted. LAN HTTP is same-
    /// network, so its offer/answer must use host candidates only and never
    /// pay the ~1.5 s STUN wait; MQTT may cross networks, so it must still
    /// attempt the lookup per eligible socket. The lookup is injected and
    /// counted, so the attempt itself is observed deterministically -- no
    /// public STUN server, no timing threshold, no real interface needed
    /// (loopback sockets stand in for the bound per-interface ones).
    #[test]
    fn lan_http_skips_stun_attempt_but_mqtt_collects_reflexive() {
        // One loopback socket per family that this host can bind; loopback
        // counts as private, so every socket is STUN-eligible on MQTT.
        let mut sockets = vec![UdpSocket::bind(("127.0.0.1", 0)).unwrap()];
        if let Ok(s6) = UdpSocket::bind(("::1", 0)) {
            sockets.push(s6);
        }
        let n_sockets = sockets.len();
        for (route, expect_attempts, expect_srflx) in [
            (OfferRoute::LanHttp, 0usize, false),
            (OfferRoute::Mqtt, n_sockets, true),
        ] {
            let calls = AtomicUsize::new(0);
            let lookup = |s: &UdpSocket, _timeout: Duration| {
                calls.fetch_add(1, Relaxed);
                // Synthetic public mapping (TEST-NET ranges): the family
                // follows the socket, exactly like a STUN answer would.
                let local = s.local_addr().ok()?;
                Some(if local.is_ipv6() {
                    "[2001:db8::1]:54321".parse().ok()?
                } else {
                    "203.0.113.9:54321".parse().ok()?
                })
            };
            let mut rtc = RtcConfig::new()
                .clear_codecs()
                .enable_h264(true)
                .build(Instant::now());
            add_local_candidates(&mut rtc, &sockets, route, &lookup).unwrap();
            assert_eq!(
                calls.load(Relaxed),
                expect_attempts,
                "{route:?}: STUN attempts"
            );
            let mut api = rtc.sdp_api();
            api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
            let (offer, _pending) = api.apply().expect("offer");
            let sdp = serde_json::to_string(&offer).unwrap();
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
                assert!(sdp.contains("203.0.113.9"), "{route:?}: {sdp}");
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
        c.admitted(1);
        assert_eq!(c.request(1, 1_000), Initial::Fire);
        assert_eq!(c.request(1, 1_001), Initial::Done);
        assert_eq!(c.request(1, 1_002), Initial::Done);
    }

    #[test]
    fn near_simultaneous_cohort_fires_once_when_last_peer_ready() {
        let mut c = InitialIdrCoalescer::default();
        for id in [1u64, 2, 3] {
            c.admitted(id);
        }
        let mut fires = 0u32;
        assert_eq!(c.request(1, 1_000), Initial::Pending);
        assert_eq!(c.request(1, 1_080), Initial::Pending);
        assert_eq!(c.request(2, 1_080), Initial::Pending);
        if c.request(3, 1_150) == Initial::Fire {
            fires += 1;
        }
        assert_eq!(fires, 1);
        assert_eq!(c.request(1, 1_160), Initial::Done);
        assert_eq!(c.request(2, 1_160), Initial::Done);
        assert_eq!(c.request(1, 1_170), Initial::Done);
    }

    #[test]
    fn cohort_deadline_caps_deferral_and_is_never_extended_by_joiners() {
        assert_eq!(
            INITIAL_IDR_DEFERRAL_CAP_MS, 250,
            "orçamento de latência fixo"
        );
        let mut c = InitialIdrCoalescer::default();
        for id in [1u64, 2, 3, 4] {
            c.admitted(id);
        }
        assert_eq!(c.request(1, 0), Initial::Pending);
        assert_eq!(c.request(2, 200), Initial::Pending);
        assert_eq!(c.request(3, 249), Initial::Pending);
        assert_eq!(c.request(1, 249), Initial::Pending, "teto ainda não venceu");
        assert_eq!(c.request(1, 250), Initial::Fire);
        assert_eq!(c.request(2, 251), Initial::Done);
        assert_eq!(c.request(3, 251), Initial::Done);
        assert_eq!(c.request(4, 1_300), Initial::Fire);
    }

    #[test]
    fn expired_cohort_releases_next_cohort_despite_dead_peer_and_late_peer_fires() {
        let mut c = InitialIdrCoalescer::default();
        // Peer 1 is admitted but never becomes ready (dead, no ICE):
        // within its own cohort generation it legitimately blocks.
        c.admitted(1);
        c.admitted(2);
        assert_eq!(c.request(2, 1_000), Initial::Pending);
        // A joiner during the open cohort does not extend the anchored
        // cap: the window still expires at 1_000 + 250.
        c.admitted(3);
        assert_eq!(c.request(3, 1_200), Initial::Pending);
        assert_eq!(
            c.request(2, 1_249),
            Initial::Pending,
            "teto ainda não venceu"
        );
        assert_eq!(c.request(2, 1_250), Initial::Fire, "coorte expira no teto");
        assert_eq!(c.request(3, 1_251), Initial::Done);
        // The NEXT cohort is released early even though peer 1 (from
        // the expired cohort) still has no ICE: new peers 4 and 5 wait
        // only for each other, never another full cap behind peer 1.
        c.admitted(4);
        c.admitted(5);
        assert_eq!(c.request(4, 1_300), Initial::Pending);
        assert_eq!(
            c.request(4, 1_305),
            Initial::Pending,
            "burst repetido é idempotente"
        );
        assert_eq!(
            c.request(5, 1_310),
            Initial::Fire,
            "liberação cedo, sem teto novo"
        );
        assert_eq!(c.request(4, 1_320), Initial::Done);
        assert_eq!(c.request(5, 1_320), Initial::Done);
        // Peer 1 becomes ready late: forgotten as a blocker, not done,
        // so it can still request (and get) its own initial IDR.
        assert_eq!(c.request(1, 2_000), Initial::Fire);
        assert_eq!(c.request(1, 2_001), Initial::Done);
        // A late peer can also join a still-open next cohort and be
        // served by its single fire.
        c.admitted(7);
        c.admitted(8);
        assert_eq!(c.request(8, 3_000), Initial::Pending);
        assert_eq!(c.request(7, 3_100), Initial::Fire);
        assert_eq!(c.request(8, 3_101), Initial::Done);
    }

    #[test]
    fn peer_gone_unblocks_cohort_and_reconnect_gets_a_fresh_initial() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1);
        c.admitted(2);
        assert_eq!(c.request(1, 1_000), Initial::Pending);
        c.gone(2);
        assert_eq!(c.request(1, 1_060), Initial::Fire);
        c.admitted(3);
        assert_eq!(c.request(3, 2_000), Initial::Fire);
        c.gone(1);
        c.gone(3);
    }

    #[test]
    fn peer_gone_cancels_cohort_left_without_pending_peers() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1);
        c.admitted(2);
        assert_eq!(c.request(1, 0), Initial::Pending);
        c.gone(1);
        assert_eq!(c.request(2, 10), Initial::Fire);
    }

    #[test]
    fn new_admission_during_open_cohort_blocks_until_ready_or_cap() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1);
        c.admitted(2);
        assert_eq!(c.request(1, 1_000), Initial::Pending);
        c.gone(2);
        c.admitted(3);
        assert_eq!(c.request(1, 1_100), Initial::Pending);
        assert_eq!(c.request(3, 1_200), Initial::Fire);
        assert_eq!(c.request(1, 1_210), Initial::Done);
    }

    #[test]
    fn initial_ready_burst_is_idempotent_and_fires_once() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1);
        c.admitted(2);
        for t in [0u64, 10, 20, 30] {
            assert_eq!(c.request(1, t), Initial::Pending);
        }
        assert_eq!(c.pending, vec![1], "um único pedido pendente por peer");
        assert_eq!(c.request(2, 40), Initial::Fire);
        assert_eq!(c.request(2, 50), Initial::Done);
        assert_eq!(c.request(1, 50), Initial::Done);
    }

    #[test]
    fn spawn_failure_cleanup_cancels_the_registration() {
        let hub = Hub::new(4_000, 0, 5, Arc::new(|| {}));
        hub.initial_admitted(99);
        hub.initial_gone(99);
        hub.initial_admitted(1);
        assert_eq!(hub.initial_request(1), Initial::Fire);
    }

    #[test]
    fn slot_reserved_before_sdp_blocks_the_first_ready_peer() {
        // `accept_offer` registra o id na reserva da vaga (antes de parse
        // de SDP/REDE): um ingressante só reservado já bloqueia a coorte.
        let hub = Hub::new(4_000, 0, 5, Arc::new(|| {}));
        hub.initial_admitted(1); // reservado, SDP ainda em andamento
        hub.initial_admitted(2);
        assert_eq!(hub.initial_request(2), Initial::Pending);
        // Erro de SDP/network do reservado: o guard cancela o registro e
        // o peer pronto dispara sem esperar o teto.
        hub.initial_gone(1);
        assert_eq!(hub.initial_request(2), Initial::Fire);
    }

    #[test]
    fn initial_deadline_wait_counts_down_and_clears_on_fire() {
        let hub = Hub::new(4_000, 0, 5, Arc::new(|| {}));
        hub.initial_admitted(1);
        hub.initial_admitted(2);
        assert_eq!(hub.initial_request(1), Initial::Pending);
        let wait = hub.initial_deadline_wait().expect("cohort open");
        assert!(
            wait <= Duration::from_millis(INITIAL_IDR_DEFERRAL_CAP_MS),
            "wait {wait:?} exceeds the cap"
        );
        hub.initial_gone(2);
        assert_eq!(hub.initial_request(1), Initial::Fire);
        assert_eq!(hub.initial_deadline_wait(), None);
    }

    #[test]
    fn connected_peer_without_video_payload_stops_blocking() {
        let mut c = InitialIdrCoalescer::default();
        c.admitted(1);
        c.admitted(2);
        assert_eq!(c.request(1, 0), Initial::Pending);
        c.gone(2);
        assert_eq!(c.request(1, 10), Initial::Fire);
        assert_eq!(c.request(2, 20), Initial::Fire);
    }

    #[test]
    fn hub_initial_coalescer_and_weak_close_release_the_hub() {
        let hub = Hub::new(4_000, 0, 5, Arc::new(|| {}));
        let weak = Arc::downgrade(&hub);
        hub.initial_admitted(1);
        hub.initial_admitted(2);
        assert_eq!(hub.initial_request(1), Initial::Pending);
        hub.initial_gone(2);
        assert_eq!(hub.initial_request(1), Initial::Fire);
        drop(hub);
        assert!(weak.upgrade().is_none(), "Weak não pode reter o Hub");
        assert_eq!(weak_initial_request(&weak, 1), Initial::Done);
    }

    #[test]
    fn recovery_suppressed_after_cohort_done_until_window_then_real_recovery_fires() {
        assert_eq!(RECOVERY_SUPPRESS_MS, 500, "janela de supressão local fixa");
        let mut r = RecoveryThrottle::default();
        // Initial-class (not delivered, cohort not yet served) is never
        // eligible here and never anchors the window.
        assert!(!r.try_fire(9_999, false));
        // Cohort fires at 1_000: the transition to Done anchors.
        r.anchor(1_000);
        // Initial PLI right after Done, IDR not yet delivered: no
        // second IDR ask.
        assert!(
            !r.try_fire(1_100, true),
            "PLI inicial logo após Done suprimido"
        );
        // The cohort IDR is delivered to this peer at 1_400: delivery
        // re-anchors, synchronized with fulfillment.
        r.anchor(1_400);
        // In-flight P-frame / stale PLI at exactly +500 from delivery
        // is still suppressed (the pre-existing `> 500 ms` boundary).
        assert!(!r.try_fire(1_900, true));
        // Real posterior recovery: a PLI after the window fires once.
        assert!(
            r.try_fire(1_901, true),
            "recuperação real posterior preservada"
        );
        assert!(!r.try_fire(2_000, true), "burst seguinte suprimido");
        assert!(
            r.try_fire(2_402, true),
            "501 ms após o pedido anterior dispara de novo"
        );
    }

    #[test]
    fn recovery_retries_a_lost_cohort_idr_after_the_window() {
        let mut r = RecoveryThrottle::default();
        r.anchor(1_000); // cohort served (Done), but the IDR never lands
        assert!(!r.try_fire(1_100, true));
        assert!(!r.try_fire(1_500, true), "fronteira > 500 ms");
        assert!(
            r.try_fire(1_501, true),
            "IDR perdido: nova tentativa após a janela"
        );
        assert!(!r.try_fire(1_600, true));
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
        let mut host_cfg = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .enable_bwe(None);
        add_h264_high_4_2(&mut host_cfg);
        let mut host = host_cfg.build(Instant::now());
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
        assert!(recovery.try_fire(1_000, state.can_request_recovery()));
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
        assert!(!recovery.try_fire(1_601, state.can_request_recovery()));
        // Identical incompatible SPS again: no state change (the peer
        // loop logs only on change, so this is the log-dedupe gate).
        assert!(!state.observe_au(&mut host, mid, &au_main, true));
        // P-frame under the incompatible profile: still no PT (the AU
        // is discarded by the write branch), still silenced.
        assert!(!state.observe_au(&mut host, mid, &au_p_frame, false));
        assert_eq!(state.locked(), None);
        assert!(!recovery.try_fire(1_700, state.can_request_recovery()));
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
        assert!(recovery.try_fire(1_801, state.can_request_recovery()));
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
}
