//! Native viewer: watches a share inside the app from an invite link.
//! Signaling is the native offer/answer flow (we send the offer, the host answers), so the host
//! needs no change: to it, the app is just one more viewer.

use anyhow::{Context, Result, anyhow};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::channel::ChannelId;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, RtcConfig};

use crate::conexao::{
    Connection, Diagnostic, Event as ConnectionEvent, FailureKind, RetryAction, ScheduledRetry,
    State as ConnectionState,
};
use crate::decoder::{Decoder, Nv12};
use crate::playback::Playback;
use crate::relay::RoomDecision;

#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    /// `http://ip:port/#t=TOKEN` (host LAN offer endpoint).
    Lan { addr: String, token: String },
    /// `instscreen://sala/ROOM#t=TOKEN` (signaling through the MQTT brokers).
    /// Legacy `instscreen://#s=ROOM&t=TOKEN` and `https://…/#s=ROOM&t=TOKEN`
    /// links are still accepted for compatibility.
    Internet { room: String, token: String },
}

pub fn parse_link(s: &str) -> Result<Link> {
    let s = s.trim();
    if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        anyhow::bail!("Link inválido.");
    }
    let (base, frag) = s
        .split_once('#')
        .context("Esse link não parece do instScreen (falta o código da sala).")?;
    // Canonical form: exactly one id segment in the path (`sala/<id>`) and
    // exactly one non-empty `t=` in the fragment. A legacy `s=` field, a
    // duplicated `t=`, an extra path segment or an empty id/token are all
    // ambiguous, so they are rejected instead of first-wins. Controls and
    // whitespace were already rejected above for every form.
    let canonical_prefix = "instscreen://sala/";
    if base
        .get(..canonical_prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(canonical_prefix))
    {
        let id = &base[canonical_prefix.len()..];
        if id.is_empty() || id.contains('/') || id.contains('?') || frag.contains('#') {
            anyhow::bail!("Link inválido.");
        }
        let mut token: Option<&str> = None;
        for field in frag.split('&') {
            if field.starts_with("s=") {
                anyhow::bail!("Link inválido.");
            }
            if let Some(t) = field.strip_prefix("t=") {
                if token.is_some() {
                    anyhow::bail!("Link inválido.");
                }
                token = Some(t);
            }
        }
        let token = token
            .filter(|t| !t.is_empty())
            .context("Link incompleto: falta o código da sala.")?;
        return Ok(Link::Internet {
            room: id.to_string(),
            token: token.to_string(),
        });
    }
    let kv = |k: &str| {
        frag.split('&')
            .find_map(|p| p.strip_prefix(&format!("{k}=")))
            .map(String::from)
    };
    let token = kv("t")
        .filter(|t| !t.is_empty())
        .context("Link incompleto: falta o código da sala.")?;
    if let Some(room) = kv("s") {
        let native_invite =
            base.is_empty() || base.eq_ignore_ascii_case(crate::relay::INVITE_PREFIX);
        if room.is_empty()
            || (!native_invite && !base.starts_with("https://") && !base.starts_with("http://"))
        {
            anyhow::bail!("Link inválido.");
        }
        return Ok(Link::Internet { room, token });
    }
    let addr = base
        .strip_prefix("http://")
        .context("Link de rede local inválido.")?
        .trim_end_matches('/')
        .to_string();
    if addr.is_empty() {
        anyhow::bail!("Link de rede local inválido.");
    }
    Ok(Link::Lan { addr, token })
}

/// Gathering route for the offer this link generates: a LAN HTTP link is
/// same-network (host candidates only, no STUN wait); an Internet link goes
/// through the MQTT brokers and may cross networks, so it keeps reflexive
/// gathering (`crate::rtc::OfferRoute`).
fn offer_route(link: &Link) -> crate::rtc::OfferRoute {
    match link {
        Link::Lan { .. } => crate::rtc::OfferRoute::LanHttp,
        Link::Internet { .. } => crate::rtc::OfferRoute::Mqtt,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Connecting(String),
    Live,
    Ended { title: String, text: String },
}

#[derive(Clone, Debug, Default)]
pub struct WatchStats {
    pub w: u32,
    pub h: u32,
    pub fps: f32,
    pub kbps: u32,
    pub rtt_ms: Option<u32>,
    pub route: String,
    pub freezes: u32,
    /// Watch start -> first frame delivered to the slot (2.3 measurement).
    pub entry_latency: Option<Duration>,
    /// Post-video drop -> next frame delivered (2.3 measurement).
    pub resume_latency: Option<Duration>,
    /// Effective decoder backend label (`DecBackend::display_name`); empty until the
    /// decode loop creates its decoder. Software labels stay software (2.2).
    pub decoder_backend: String,
    /// True only when an accelerated backend has demonstrably delivered a picture.
    pub decoder_accelerated: bool,
    /// Recent transfer costs (2.2 accounting, 2.3 measures p95 properly): download/
    /// mapping, CPU plane copy and their total, at full `Duration` resolution.
    /// Read `decode_download_p95` together with `decode_download_origin`: DXVA
    /// times a real GPU->RAM staging copy, VA-API times an appsink RAM map after
    /// the pipeline's internal (unmeasured) GPU->RAM download, and software
    /// times no download at all — there the zero is an unavailable placeholder,
    /// not proof of a free transfer.
    pub decode_download_origin: crate::media::decoder::DownloadOrigin,
    pub decode_download_p95: Duration,
    pub decode_copy_p95: Duration,
    pub decode_transfer_p95: Duration,
    /// Recent valid decode-cost samples (1.4), separate from the transfer
    /// costs above: `decode_origin` labels the engine segment that was
    /// timed (see `DecodeCostOrigin` — e.g. VA-API times push-to-output,
    /// not pure hardware decode), and `Unavailable` with a zero p95 means
    /// no valid sample was retained, never a free decode.
    pub decode_origin: crate::media::decoder::DecodeCostOrigin,
    pub decode_p95: Duration,
    pub decode_samples: usize,
    pub decode_latest: Option<Duration>,
    /// Lifetime sample counter behind `decode_latest` (the same
    /// seq every per-AU snapshot carries): lets the budget
    /// publish pick the NEWEST current cost between the stats
    /// poll and the retained snapshot, instead of preferring a
    /// stale retained snapshot over a recent uncovered output.
    pub decode_latest_seq: u64,
    /// Sustained decode pressure right now (>14 ms/quadro por 2 s, só
    /// limpa após 10 s <11 ms): while true the host is asked — over the
    /// control channel, this peer only — to send the low layer.
    pub decode_pressure: bool,
    /// Process CPU % over the last sampling second (whole-process, one core = 100%).
    pub cpu_pct: f64,
    /// Decoder accounting counters behind the backend label above (2.2 report seam).
    pub decoder_attempted: String,
    pub decoder_frames: u64,
    pub decoder_accelerated_frames: u64,
    pub decoder_software_frames: u64,
    pub decoder_fallbacks: u32,
    pub decoder_samples: usize,
    /// Focus-switch latency, "IDR já disponível" bucket (2.2): click
    /// to first decoded high frame when the sender classified the
    /// wait as immediate (gate window open). Meta <1 s (2.3).
    pub focus_latency_immediate: Option<Duration>,
    /// Same measurement for the separate limiter-wait bucket: the
    /// sender classified the ask as limited by its 1 s IDR gate,
    /// and the low layer stayed visible during the wait.
    pub focus_latency_limited: Option<Duration>,
    /// Classification of the currently pending focus switch for
    /// this stats slot (`"imediato"`/`"limitador"`, empty until the
    /// sender answers). Never inferred locally.
    pub focus_pending: String,
    /// Aggregate decode budget level across this watch's tracks
    /// (`"normal"`/`"miniaturas pausadas"`/`"foco reduzido"`), 2.2.
    pub decode_budget_level: String,
    /// Aggregate decode cost in ms per wall second at the last
    /// budget evaluation (sum over tracks of latest × fps).
    pub decode_total_ms_per_sec: f64,
}

/// One independently-negotiated video track of a watch (etapa 3,
/// 2.2): the sender's screen share or its webcam, told apart by the
/// negotiated MID (labelled `a=msid` in the offer, mirrored in the
/// answer). A watch offers both; a sender fills only the tracks it
/// has, so a legacy/screen-only sender lights up just `Screen` and
/// a webcam-only sender just `Webcam`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrackKind {
    Screen,
    Webcam,
}

impl TrackKind {
    pub fn media_track(self) -> crate::media::encoder::Track {
        match self {
            TrackKind::Screen => crate::media::encoder::Track::Screen,
            TrackKind::Webcam => crate::media::encoder::Track::Webcam,
        }
    }

    /// Wire/UI key (`"tela"`/`"webcam"`, the sender's track names).
    pub fn key(self) -> &'static str {
        self.media_track().name()
    }

    pub(crate) fn idx(self) -> usize {
        match self {
            TrackKind::Screen => 0,
            TrackKind::Webcam => 1,
        }
    }

    /// The other track kind.
    pub fn other(self) -> Self {
        match self {
            TrackKind::Screen => TrackKind::Webcam,
            TrackKind::Webcam => TrackKind::Screen,
        }
    }
}

/// Which discovered origin a watch is addressed to (2.2): the room
/// owner (default route) or one joiner transmitter identity, whose
/// offer goes to its demarcated host topic. `None` on the watch
/// means the historic owner route (LAN and legacy Internet links).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginTarget {
    pub identity: String,
    pub owner: bool,
}

/// One pending focus-layer ask outbound: a monotonic per-session
/// sequence plus its wire text, handed to the network thread only
/// when the channel is open (same discipline as `PressureOut`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FocusOut {
    pub seq: u64,
    pub generation: u64,
    pub text: String,
}

/// One pending budget-evidence query outbound (see
/// `BudgetEvidence` in `rtc`): the viewer asks the sender, at
/// publish cadence, to name the layer of the AU it most recently
/// wrote per track. Own sequence space, same session token and
/// the same send-only-when-open discipline as [`FocusOut`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BudgetQueryOut {
    pub seq: u64,
    pub track: TrackKind,
    pub text: String,
}

/// Focus-ask state of ONE watch session (one peer connection):
/// mirrors the sender `FocusReceiver` binding — one session token,
/// strictly advancing seq, regenerated per connection attempt so a
/// reconnect re-offers the current desired layers under a fresh
/// session with the SAME click generation.
#[derive(Debug)]
pub(crate) struct FocusSink {
    session: String,
    next_seq: u64,
    queue: std::collections::VecDeque<FocusOut>,
    next_budget_seq: u64,
    budget_queue: std::collections::VecDeque<BudgetQueryOut>,
}

impl FocusSink {
    pub(crate) fn new(session: String) -> Self {
        Self {
            session,
            next_seq: 1,
            queue: std::collections::VecDeque::new(),
            next_budget_seq: 1,
            budget_queue: std::collections::VecDeque::new(),
        }
    }

    /// Queues one ask behind any unsent ones (a focus click queues
    /// alta for the clicked track AND baixa for the track it leaves;
    /// neither may overwrite the other). Sequence numbers are
    /// assigned at queue time and never reused this session.
    pub(crate) fn offer(
        &mut self,
        generation: u64,
        track: TrackKind,
        layer: crate::media::encoder::Layer,
    ) {
        let text = crate::rtc::format_focus_request(
            &self.session,
            self.next_seq,
            generation,
            track.media_track(),
            layer,
        );
        self.queue.push_back(FocusOut {
            seq: self.next_seq,
            generation,
            text,
        });
        self.next_seq = self.next_seq.saturating_add(1);
    }

    pub(crate) fn pending(&self) -> Option<FocusOut> {
        self.queue.front().cloned()
    }

    pub(crate) fn mark_sent(&mut self, out: &FocusOut) {
        if self.queue.front().is_some_and(|p| p.seq == out.seq) {
            self.queue.pop_front();
        }
    }

    /// Queues one budget-evidence query for `track`, coalesced
    /// to at most [`BUDGET_QUERY_PER_TRACK_MAX`] pending per
    /// track (R5): queries are renewable and each answer names
    /// the sender's then-last written AU, so a backlog of stale
    /// queries buys nothing -- excess offers while two are
    /// already pending are dropped without burning a sequence
    /// number. This bounds the queue (and any burst when a
    /// channel opens late) no matter how long it stayed shut;
    /// the click queue above is deliberately untouched. Queries
    /// are the renewable budget proof: the sender answers each
    /// with the real layer + RTP identity of the last AU it
    /// actually wrote, so a lost proof AU is simply superseded
    /// by the next query's answer -- unlike a click ack, nothing
    /// here is one-shot, and nothing here can complete a click
    /// measurement.
    pub(crate) fn offer_budget_query(&mut self, track: TrackKind) {
        if self
            .budget_queue
            .iter()
            .filter(|q| q.track == track)
            .count()
            >= BUDGET_QUERY_PER_TRACK_MAX
        {
            return;
        }
        let text = crate::rtc::format_budget_query(
            &self.session,
            self.next_budget_seq,
            track.media_track(),
        );
        self.budget_queue.push_back(BudgetQueryOut {
            seq: self.next_budget_seq,
            track,
            text,
        });
        self.next_budget_seq = self.next_budget_seq.saturating_add(1);
    }

    /// Suspends budget-evidence queries (R5): drops every
    /// pending query. Called when the control channel closes
    /// (or is absent on a legacy sender): while suspended the
    /// publish pass offers nothing, and a channel that opens
    /// later starts from the bounded fresh offers only -- never
    /// a burst of queries queued while it was shut. The click
    /// queue and pressure state are untouched.
    pub(crate) fn clear_budget_queries(&mut self) {
        self.budget_queue.clear();
    }

    #[cfg(test)]
    pub(crate) fn pending_budget_count(&self) -> usize {
        self.budget_queue.len()
    }

    pub(crate) fn pending_budget(&self) -> Option<BudgetQueryOut> {
        self.budget_queue.front().cloned()
    }

    pub(crate) fn mark_budget_sent(&mut self, out: &BudgetQueryOut) {
        if self.budget_queue.front().is_some_and(|p| p.seq == out.seq) {
            self.budget_queue.pop_front();
        }
    }
}

/// Focus state shared by the UI thread (`Watch::focus_track`), the
/// network thread (sends asks, receives sender acks) and the decode
/// threads (complete the measurement on the first decoded frame
/// after the delivery ack). One per `Watch`, across reconnects:
/// the generation only ever advances, and the per-session sink is
/// re-registered by each new connection attempt.
pub(crate) struct SharedFocus {
    generation: u64,
    /// Visual preference per track (what `focus`/`set_low` ask
    /// for), kept apart from the budget restriction below: a
    /// budget-reduced focus track still prefers High here, so an
    /// event sync dedupes against the preference and never
    /// re-promotes it while the restriction stands.
    desired: [Option<crate::media::encoder::Layer>; 2],
    /// Budget restriction per track: while set, the layer offered
    /// to the sender is Low whatever the preference says.
    restricted: [bool; 2],
    tracker: crate::stats::FocusLatencyTracker,
    sink: Option<Arc<Mutex<FocusSink>>>,
    /// Recently decoded AU snapshots per track (cost + identity +
    /// seq + fps bound to the AU that produced them, recorded by
    /// the decode loop), retained so a budget-evidence answer
    /// arriving after its AU decoded still pairs with that exact
    /// snapshot (RTP overtaking SCTP, as in the click tracker).
    decoded_snapshots: [std::collections::VecDeque<crate::stats::AuDecodeSnapshot>; 2],
    /// Newest decoded snapshot per track REGARDLESS of identity
    /// correlation (R6): the CURRENT aggregate decode cost the
    /// budget publish bills, kept strictly separate from the
    /// per-AU evidence above -- an output whose token never
    /// resolved still measured real decode work, and must move
    /// the current cost even though it can never prove a layer.
    /// Retired with the evidence on a new ask/session (a new
    /// segment starts its own current cost from fresh outputs).
    latest_current: [Option<crate::stats::AuDecodeSnapshot>; 2],
    /// Sender budget evidence per track: (exact AU identity, the
    /// real layer of that AU as written, from the sender's
    /// `Msg`). Retained so evidence arriving BEFORE its AU
    /// decodes can pair when the snapshot appears. This -- never
    /// the desired/effective layer, never the last explicit ask
    /// generation, never a settled label -- is the only source
    /// of layer provenance for a budget sample.
    budget_evidence:
        [std::collections::VecDeque<(crate::stats::AuIdentity, crate::media::encoder::Layer)>; 2],
    /// Highest generation ever offered (across sink registrations
    /// that re-offer under the current generation), so a fresh ask
    /// never reuses a generation an earlier ask already spent.
    last_asked_generation: u64,
}

/// How many decoded AU snapshots (and, separately, budget
/// evidence answers) a track retains for pairing in either
/// arrival order (~2 s at 60 fps), mirroring the focus latency
/// tracker's candidate bound. Both deques are hard-bounded:
/// older entries evict first, and an evicted-or-lost proof AU is
/// simply superseded by the next solicited answer.
const DECODED_SNAPSHOTS_RETAINED: usize = 128;
const BUDGET_EVIDENCE_RETAINED: usize = 128;
/// Pending budget-evidence queries retained per track (R5):
/// one in flight plus one queued is ample at the 1 Hz publish
/// cadence (the answer names whatever AU was last written when
/// the sender reads the query, so older pending queries are
/// already stale). See `FocusSink::offer_budget_query`.
const BUDGET_QUERY_PER_TRACK_MAX: usize = 2;

impl SharedFocus {
    fn new() -> Self {
        Self {
            generation: 0,
            desired: [None, None],
            restricted: [false, false],
            tracker: crate::stats::FocusLatencyTracker::new(),
            sink: None,
            decoded_snapshots: Default::default(),
            latest_current: Default::default(),
            budget_evidence: Default::default(),
            last_asked_generation: 0,
        }
    }

    /// The layer actually offered to the sender: the preference,
    /// forced to Low while the budget restricts the track.
    fn effective_layer(&self, kind: TrackKind) -> Option<crate::media::encoder::Layer> {
        use crate::media::encoder::Layer;
        if self.restricted[kind.idx()] {
            Some(Layer::Low)
        } else {
            self.desired[kind.idx()]
        }
    }

    /// Allocates the next ask generation: strictly past every
    /// generation ever offered, including sink re-offers that
    /// spend `generation.max(1)` without allocating.
    fn alloc_generation(&mut self) -> u64 {
        self.generation = self
            .generation
            .max(self.last_asked_generation)
            .saturating_add(1)
            .max(1);
        self.generation
    }

    /// Retires every piece of layer evidence for one track: the
    /// retained decoded snapshots and the budget-evidence
    /// answers. Evidence is bound to the ask and session that
    /// produced it -- frames decoded before a new ask (or in a
    /// previous sink session) name AUs of the old segment, so
    /// they must never prove the new one, and a proven layer
    /// from before the transition must never be published
    /// against samples decoded after it (a cheap low sample
    /// labelled with the stale high layer, or the reverse,
    /// would fabricate recovery). Until a solicited answer
    /// pairs with a snapshot decoded after the transition, the
    /// track's proven sample is honestly absent.
    fn retire_track_evidence(&mut self, kind: TrackKind) {
        let idx = kind.idx();
        self.decoded_snapshots[idx].clear();
        self.latest_current[idx] = None;
        self.budget_evidence[idx].clear();
    }

    fn retire_all_evidence(&mut self) {
        for kind in [TrackKind::Screen, TrackKind::Webcam] {
            self.retire_track_evidence(kind);
        }
    }

    /// Records one ask actually entered into the sink. Every
    /// entry retires the track's previous evidence first: the
    /// new ask supersedes any paired snapshot/evidence of the
    /// ask before it, whatever layer or generation that was.
    /// The ask's layer itself is NEVER recorded as provenance:
    /// only a solicited budget-evidence answer naming the exact
    /// decoded AU can label a sample (see `proven_snapshot_of`).
    fn note_ask(&mut self, generation: u64, kind: TrackKind, _layer: crate::media::encoder::Layer) {
        self.last_asked_generation = self.last_asked_generation.max(generation);
        self.retire_track_evidence(kind);
    }

    /// One decoded AU snapshot (cost/identity/seq/fps from the
    /// decode loop, produced with that AU's picture): retain it
    /// for pairing with a budget-evidence answer in either
    /// arrival order. Snapshots without RTP identity never
    /// enter (nothing could ever prove them), and a repeated
    /// identity keeps only the latest decoded AU carrying it.
    pub(crate) fn note_decode_snapshot(
        &mut self,
        kind: TrackKind,
        snapshot: crate::stats::AuDecodeSnapshot,
    ) {
        if snapshot
            .identity
            .as_ref()
            .is_some_and(|identity| identity.key != kind.key())
        {
            return;
        }
        let idx = kind.idx();
        // Current aggregate cost first (R6): EVERY decoded
        // picture with a valid segment moves it, correlated or
        // not -- only a strictly newer sample_seq replaces the
        // retained one, so an older snapshot can never overwrite
        // a recent uncovered output's cost.
        let slot = &mut self.latest_current[idx];
        if slot
            .as_ref()
            .is_none_or(|current| snapshot.sample_seq >= current.sample_seq)
        {
            *slot = Some(snapshot.clone());
        }
        // Per-AU evidence second: only identity-bearing
        // snapshots can ever pair with a sender answer.
        let Some(identity) = &snapshot.identity else {
            return;
        };
        let decoded = &mut self.decoded_snapshots[idx];
        decoded.retain(|s| s.identity.as_ref() != Some(identity));
        if decoded.len() >= DECODED_SNAPSHOTS_RETAINED {
            decoded.pop_front();
        }
        decoded.push_back(snapshot);
    }

    /// The sender's budget-evidence answer: AU `identity` was
    /// written to this viewer at `layer` (the real layer carried
    /// on the sender's `Msg` for that AU -- the same answer
    /// whether the switch that put it there was explicit, TWCC
    /// or decode pressure). Retained for pairing with the
    /// snapshot of that exact AU, decoded before or after this
    /// answer. Fully independent of the click latency tracker:
    /// an evidence answer can never complete a click measure,
    /// and the click ack (`ifd1`) never labels a budget sample.
    /// The session token is part of the identity itself, so an
    /// answer from a dead session can never pair with this
    /// session's snapshots (the caller also checks it against
    /// the live sink's session). Returns false with no live sink
    /// (a dead session's late answer is dropped, never retained)
    /// or for other tracks.
    pub(crate) fn note_budget_evidence(
        &mut self,
        kind: TrackKind,
        identity: crate::stats::AuIdentity,
        layer: crate::media::encoder::Layer,
    ) -> bool {
        if self.sink.is_none() || identity.key != kind.key() {
            return false;
        }
        let idx = kind.idx();
        let evidence = &mut self.budget_evidence[idx];
        evidence.retain(|(id, _)| id != &identity);
        if evidence.len() >= BUDGET_EVIDENCE_RETAINED {
            evidence.pop_front();
        }
        evidence.push_back((identity, layer));
        true
    }

    /// The newest decoded snapshot on `kind` whose exact identity
    /// a budget-evidence answer has proven, as one bound sample
    /// (see `ProvenAuSample`): layer from the sender's answer for
    /// THAT AU, cost/fps/seq from THAT AU's snapshot. `None` when
    /// no retained snapshot is proven -- the budget then treats
    /// the sample as unproven (it still counts measured load, it
    /// never credits recovery).
    pub(crate) fn proven_snapshot_of(
        &self,
        kind: TrackKind,
    ) -> Option<crate::stats::ProvenAuSample> {
        let idx = kind.idx();
        for snapshot in self.decoded_snapshots[idx].iter().rev() {
            let Some(identity) = &snapshot.identity else {
                continue;
            };
            if let Some((_, layer)) = self.budget_evidence[idx]
                .iter()
                .find(|(evidence_id, _)| evidence_id == identity)
            {
                return Some(crate::stats::ProvenAuSample {
                    identity: identity.clone(),
                    layer: *layer,
                    decode_ms: snapshot.cost.as_secs_f64() * 1_000.0,
                    fps: snapshot.fps,
                    fps_stable: snapshot.fps_stable,
                    sample_seq: snapshot.sample_seq,
                });
            }
        }
        None
    }

    /// The newest decoded snapshot on `kind`, proven or not
    /// and correlated or not (`latest_current`): the CURRENT
    /// measured-cost source for the budget publish's total.
    /// This is aggregate load only -- layer evidence is read
    /// exclusively from `proven_snapshot_of` (R6 separation).
    pub(crate) fn latest_snapshot_of(
        &self,
        kind: TrackKind,
    ) -> Option<crate::stats::AuDecodeSnapshot> {
        self.latest_current[kind.idx()].clone()
    }

    /// Registers the live session's sink and re-offers the current
    /// effective layers (same generation, fresh session/seq). A
    /// new sink is a new session: evidence from the previous
    /// session retires before anything is re-offered, so a
    /// delayed ack or a reused RTP timestamp from the old
    /// connection can never inherit proof in this one -- only
    /// this session's budget evidence paired with an AU decoded
    /// in this session, resolves a layer again. The click tracker is untouched
    /// (its by-AU correlation across a re-offer is intentional).
    fn register_sink(&mut self, sink: Arc<Mutex<FocusSink>>) {
        self.retire_all_evidence();
        self.sink = Some(sink.clone());
        let generation = self.generation;
        let mut sink = sink.lock().unwrap();
        for kind in [TrackKind::Screen, TrackKind::Webcam] {
            if let Some(layer) = self.effective_layer(kind) {
                let generation = generation.max(1);
                sink.offer(generation, kind, layer);
                self.note_ask(generation, kind, layer);
            }
        }
    }

    fn unregister_sink(&mut self, sink: &Arc<Mutex<FocusSink>>) {
        if self.sink.as_ref().is_some_and(|s| Arc::ptr_eq(s, sink)) {
            self.sink = None;
            // Session over: its asks can no longer be acked and
            // its evidence belongs to the dead connection.
            self.retire_all_evidence();
        }
    }

    /// A focus click: `kind` gets alta, the other track gets baixa,
    /// under one fresh generation. The click instant starts the
    /// latency measurement; the previous pending switch is
    /// superseded inside the tracker.
    fn focus(&mut self, kind: TrackKind) {
        use crate::media::encoder::Layer;
        let generation = self.alloc_generation();
        self.desired[kind.other().idx()] = Some(Layer::Low);
        self.desired[kind.idx()] = Some(Layer::High);
        // An explicit click supersedes any budget restriction: the
        // next budget pass re-reduces if still over budget.
        self.restricted = [false, false];
        // Both tracks change ask below: previous observed/acked
        // evidence retires now (also when no sink is live to
        // enter the asks into).
        self.retire_all_evidence();
        self.tracker.begin(generation, kind.key(), Instant::now());
        if let Some(sink) = self.sink.clone() {
            let mut sink = sink.lock().unwrap();
            sink.offer(generation, kind, Layer::High);
            sink.offer(generation, kind.other(), Layer::Low);
        }
        // The ask state is recorded with or without a live sink,
        // so no stale generation can ack-match after the click.
        self.note_ask(generation, kind, Layer::High);
        self.note_ask(generation, kind.other(), Layer::Low);
    }

    /// Standalone default claim (no UI click will ever arrive):
    /// `kind` becomes the recoverable High preference that a
    /// later budget `reduce` only restricts and a `restore`
    /// returns to High. The displaced track drops to Low only
    /// when it already held a preference (the webcam-fallback
    /// case): at startup the other track keeps the sender
    /// default, preserving initialization exactly as before.
    /// Unlike `focus` this fabricates NO click sample: the
    /// latency tracker is cleared, never begun, so no focus
    /// latency is measured for a selection nobody clicked. With
    /// a live sink the asks are entered at a fresh generation (a
    /// webcam-fallback claim mid-session switches the sender);
    /// without one they are stored and re-offered by
    /// `register_sink`.
    fn claim_default(&mut self, kind: TrackKind) {
        use crate::media::encoder::Layer;
        if self.desired[kind.other().idx()].is_some() {
            self.desired[kind.other().idx()] = Some(Layer::Low);
        }
        self.desired[kind.idx()] = Some(Layer::High);
        self.restricted = [false, false];
        self.retire_all_evidence();
        self.tracker.cancel_pending();
        let generation = self.alloc_generation();
        if let Some(sink) = self.sink.clone() {
            let mut sink = sink.lock().unwrap();
            sink.offer(generation, kind, Layer::High);
            if self.desired[kind.other().idx()].is_some() {
                sink.offer(generation, kind.other(), Layer::Low);
            }
        }
        self.note_ask(generation, kind, Layer::High);
        if self.desired[kind.other().idx()].is_some() {
            self.note_ask(generation, kind.other(), Layer::Low);
        }
    }

    /// Unfocuses `kind`: asks for its low layer when it is not
    /// already the desired one (deduplicated — a repeated sync
    /// sends nothing and bumps no generation). A pending focus
    /// measurement on this track is abandoned; one on the other
    /// track is untouched. The desired layer is stored even with
    /// no live sink, so session registration re-offers it (the
    /// newly discovered / reconnecting non-focused origin thus
    /// starts at low on both tracks instead of the sender's
    /// default high). Returns true when a new ask was entered.
    fn set_low(&mut self, kind: TrackKind) -> bool {
        use crate::media::encoder::Layer;
        if self.desired[kind.idx()] == Some(Layer::Low) && !self.restricted[kind.idx()] {
            return false;
        }
        // A budget-restricted track is already effectively low:
        // only the preference drops (silently, so a later recovery
        // cannot resurrect it) and no ask is entered.
        let was_effective_low = self.effective_layer(kind) == Some(Layer::Low);
        self.desired[kind.idx()] = Some(Layer::Low);
        self.restricted[kind.idx()] = false;
        if self.tracker.pending_wait(kind.key()).is_some() {
            self.tracker.cancel_pending();
        }
        if was_effective_low {
            // The effective layer and its ask did not change
            // (still the budget's low ask): its evidence, if any
            // resolved, still names the current request.
            return false;
        }
        self.retire_track_evidence(kind);
        let generation = self.alloc_generation();
        if let Some(sink) = &self.sink {
            sink.lock().unwrap().offer(generation, kind, Layer::Low);
        }
        self.note_ask(generation, kind, Layer::Low);
        true
    }

    /// Decode-budget restriction (last resort): forces the
    /// effective layer to Low at a fresh generation, abandoning
    /// the pending click measurement. The visual preference is
    /// untouched. IDEMPOTENT on the restriction flag: repeated
    /// evaluations enter nothing, and once lifted a later
    /// `FocusReduced` spell restricts again (re-evaluation).
    /// Returns true when a new ask was entered.
    fn reduce(&mut self, kind: TrackKind) -> bool {
        use crate::media::encoder::Layer;
        if self.restricted[kind.idx()] || self.effective_layer(kind) == Some(Layer::Low) {
            return false;
        }
        // Retire the pre-reduction observation (often a
        // confirmed High) before the low ask exists: published
        // samples from here on are the low layer's, and must
        // never carry the old layer's name -- even if this
        // ask's ack is lost or its named AU never decodes.
        self.retire_track_evidence(kind);
        let generation = self.alloc_generation();
        self.restricted[kind.idx()] = true;
        self.tracker.cancel_pending();
        if let Some(sink) = &self.sink {
            sink.lock().unwrap().offer(generation, kind, Layer::Low);
        }
        self.note_ask(generation, kind, Layer::Low);
        true
    }

    /// Budget recovery: lifts every restriction, re-offering the
    /// preference (High) at a fresh generation where the
    /// effective layer rises. No click measurement is begun or
    /// replaced — recovery is not a click. Returns true when a
    /// High ask was entered.
    fn restore(&mut self) -> bool {
        use crate::media::encoder::Layer;
        let mut entered = false;
        for kind in [TrackKind::Screen, TrackKind::Webcam] {
            if !self.restricted[kind.idx()] {
                continue;
            }
            self.restricted[kind.idx()] = false;
            if self.desired[kind.idx()] == Some(Layer::High) {
                self.retire_track_evidence(kind);
                let generation = self.alloc_generation();
                if let Some(sink) = &self.sink {
                    sink.lock().unwrap().offer(generation, kind, Layer::High);
                }
                self.note_ask(generation, kind, Layer::High);
                entered = true;
            } else if self.desired[kind.idx()].is_none() {
                // No preference to re-offer: the old low ask is
                // gone with the restriction, so its evidence
                // retires with it.
                self.retire_track_evidence(kind);
            }
            // Desired Low: the effective layer stays Low under
            // the still-current low ask, evidence included.
        }
        entered
    }
}

/// Pause decision for one track of THIS watch under a room
/// budget plan (R1): the explicit visual focus is never paused,
/// and a plan computed before the last focus swap (`epoch_current`
/// false — its epoch no longer matches the budget's) is obsolete:
/// applying its pauses could freeze the newly focused track, so
/// only the current-focus guard applies and every other track
/// keeps its current flag until the next fresh publish.
fn budget_pause_decision(
    plan: &crate::stats::DecodePlan,
    epoch_current: bool,
    current_focus: Option<&str>,
    own_key: &str,
    currently_paused: bool,
) -> bool {
    if current_focus == Some(own_key) {
        return false;
    }
    if !epoch_current {
        return currently_paused;
    }
    plan.paused_keys.iter().any(|k| k == own_key)
}

/// Layer-reduction decision for one track of THIS watch (R1):
/// only a fresh plan (same focus epoch) at `FocusReduced` may
/// reduce, and only the track that is STILL the explicit visual
/// focus — a stale plan must never lower the layer of whatever
/// happens to be focused now, nor of a track focus already left.
fn budget_reduce_decision(
    plan: &crate::stats::DecodePlan,
    epoch_current: bool,
    current_focus: Option<&str>,
    own_key: &str,
) -> bool {
    epoch_current
        && plan.level == crate::stats::DecodeLevel::FocusReduced
        && plan.reduce_focus
        && current_focus == Some(own_key)
}

/// Per-track slots of a watch (2.2): the decoded picture, its own
/// stats (decode loop writes them exactly like the historic single
/// track did), whether the sender has produced media on the track
/// yet, and whether the aggregate decode budget currently pauses
/// it (thumbnails shed before the focus).
#[derive(Clone)]
pub struct TrackHandle {
    pub frame: Arc<Mutex<Option<Nv12>>>,
    pub stats: Arc<Mutex<WatchStats>>,
    present: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    /// Keyframe needed: set when a paused track resumes (its AUs
    /// were dropped while paused, so the decoder chain is stale)
    /// and consumed by the network thread's PLI ask. Living on
    /// the handle lets the UI focus swap request the IDR too.
    need_kf: Arc<AtomicBool>,
}

impl TrackHandle {
    fn new() -> Self {
        Self {
            frame: Arc::default(),
            stats: Arc::default(),
            present: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            need_kf: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn present(&self) -> bool {
        self.present.load(Relaxed)
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Relaxed)
    }
}

/// One focus switch on a watch's own tracks: sender asks via
/// `SharedFocus::focus`, and a previously budget-paused newly
/// focused track resumes at once, asking for a fresh keyframe
/// (its paused AUs were discarded). Callers hold the budget lock
/// (via `swap_focus`) so no plan application can interleave.
fn focus_switch(focus_state: &Arc<Mutex<SharedFocus>>, tracks: &[TrackHandle; 2], kind: TrackKind) {
    focus_state.lock().unwrap().focus(kind);
    let track = &tracks[kind.idx()];
    if track.paused.swap(false, Relaxed) {
        track.need_kf.store(true, Relaxed);
    }
}

/// Standalone default claim on a watch's own tracks: the same
/// unpause/keyframe care as a focus switch, but through
/// `SharedFocus::claim_default` -- recoverable preferences with
/// no fabricated click measurement. Callers hold the budget lock
/// (via `swap_focus`).
fn default_switch(
    focus_state: &Arc<Mutex<SharedFocus>>,
    tracks: &[TrackHandle; 2],
    kind: TrackKind,
) {
    focus_state.lock().unwrap().claim_default(kind);
    let track = &tracks[kind.idx()];
    if track.paused.swap(false, Relaxed) {
        track.need_kf.store(true, Relaxed);
    }
}

/// Applies this watch's slice of a room plan atomically: the
/// budget lock validates session + plan seq/epoch/key and runs
/// the closure in the same critical section, so a focus swap
/// either lands first (stale plan rejected whole: no pause, no
/// reduction, no restore) or waits until the flags and the
/// reduce/restore effect below are in. Returns whether applied.
fn apply_budget_plan(
    budget: &crate::stats::SharedDecodeBudget,
    owner: &str,
    session: u64,
    plan: &crate::stats::DecodePlan,
    tracks: &[TrackHandle; 2],
    focus_state: &Arc<Mutex<SharedFocus>>,
) -> bool {
    let own_keys = [
        format!("{owner}{}", TrackKind::Screen.key()),
        format!("{owner}{}", TrackKind::Webcam.key()),
    ];
    budget.apply_plan(owner, session, plan, || {
        for kind in [TrackKind::Screen, TrackKind::Webcam] {
            let idx = kind.idx();
            let should_pause = budget_pause_decision(
                plan,
                true,
                plan.focus_key.as_deref(),
                &own_keys[idx],
                tracks[idx].paused.load(Relaxed),
            );
            if tracks[idx].paused.load(Relaxed) != should_pause {
                tracks[idx].paused.store(should_pause, Relaxed);
                if !should_pause {
                    tracks[idx].need_kf.store(true, Relaxed);
                }
            }
            if should_pause {
                // Paused tracks decode nothing and publish fps 0 so the
                // decode budget stops billing their stale positive rate.
                tracks[idx].stats.lock().unwrap().fps = 0.0;
            }
        }
        let mut focus_state = focus_state.lock().unwrap();
        if plan.level == crate::stats::DecodeLevel::FocusReduced {
            for kind in [TrackKind::Screen, TrackKind::Webcam] {
                if budget_reduce_decision(
                    plan,
                    true,
                    plan.focus_key.as_deref(),
                    &own_keys[kind.idx()],
                ) {
                    focus_state.reduce(kind);
                }
            }
        } else {
            focus_state.restore();
        }
    })
}

/// Coherent connection state + preserved diagnostic for one UI frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionStatus {
    pub(crate) state: ConnectionState,
    pub(crate) diagnostic: Option<Diagnostic>,
}

/// A running watch. Drop it to leave.
pub struct Watch {
    pub phase: Arc<Mutex<Phase>>,
    pub stats: Arc<Mutex<WatchStats>>,
    /// 0..1 as f32 bits. This watch's origin gain: the app derives
    /// it per origin (stream volume × master), and the sender's
    /// per-source mix gain in `media::playback` composes with it.
    pub volume: Arc<AtomicU32>,
    tracks: [TrackHandle; 2],
    /// Set when the sender demonstrably never fills the screen
    /// section (webcam-only origin): the UI hides the screen cell.
    screen_absent: Arc<AtomicBool>,
    focus_state: Arc<Mutex<SharedFocus>>,
    target: Option<OriginTarget>,
    presence_state: Arc<Mutex<Option<crate::relay::RoomDecision>>>,
    tracker: Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    internet: bool,
    stop: Arc<AtomicBool>,
    /// Pure direct-connection state shared with the watch loop (screen 3.1).
    connection: Arc<Mutex<Connection>>,
    /// Real attempt progress shared with the watch loop (screen 2.2):
    /// authenticated SDP (signaling) and the DTLS/ICE `Event::Connected`.
    attempt_meta: Arc<Mutex<AttemptMeta>>,
    dtls_connected: Arc<AtomicBool>,
    attempt_first_frame: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Room-wide decode budget account (R1): the shared registry
    /// this watch publishes its tracks into, keyed by `budget_owner`.
    budget: Arc<crate::stats::SharedDecodeBudget>,
    budget_owner: String,
}

/// Unique per-`Watch` budget owner ids (`"w<id>:"` prefixes).
static NEXT_WATCH_BUDGET_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

impl Watch {
    pub fn start(
        link: &str,
        name: &str,
        brokers: Vec<String>,
        volume: f32,
        repaint: Repaint,
    ) -> Result<Self> {
        Self::start_with_target(link, name, brokers, volume, repaint, None)
    }

    /// Watch addressed to one discovered origin (2.2): a joiner
    /// transmitter target signals its demarcated host topic instead
    /// of the owner's (presence discovery itself lives in
    /// `relay::OriginDiscovery`; this watch only connects). The
    /// watch gets a budget of its own (standalone viewing).
    pub fn start_with_target(
        link: &str,
        name: &str,
        brokers: Vec<String>,
        volume: f32,
        repaint: Repaint,
        target: Option<OriginTarget>,
    ) -> Result<Self> {
        // Standalone budget (no room): this single watch claims
        // the screen track as its explicit budget focus up front
        // (the app's room path passes a shared budget instead and
        // declares the focus from its own visual selection).
        Self::start_inner(
            link,
            name,
            brokers,
            volume,
            repaint,
            target,
            Arc::new(crate::stats::SharedDecodeBudget::default()),
            true,
        )
    }

    /// Like [`Watch::start_with_target`], but publishing decode costs
    /// into the caller's shared room budget (R1): every watch of one
    /// room viewing passes the same `Arc`, so the 500 ms/s budget
    /// sums all origins instead of applying per origin. Closing,
    /// dropping or replacing this watch removes its accounts.
    pub fn start_with_budget(
        link: &str,
        name: &str,
        brokers: Vec<String>,
        volume: f32,
        repaint: Repaint,
        target: Option<OriginTarget>,
        budget: Arc<crate::stats::SharedDecodeBudget>,
    ) -> Result<Self> {
        Self::start_inner(link, name, brokers, volume, repaint, target, budget, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        link: &str,
        name: &str,
        brokers: Vec<String>,
        volume: f32,
        repaint: Repaint,
        target: Option<OriginTarget>,
        budget: Arc<crate::stats::SharedDecodeBudget>,
        standalone: bool,
    ) -> Result<Self> {
        let link = parse_link(link)?;
        let internet = matches!(link, Link::Internet { .. });
        let tracker = Arc::new(Mutex::new(crate::stats::FrameLatencyTracker::new()));
        tracker.lock().unwrap().started(Instant::now());
        let tracks = [TrackHandle::new(), TrackHandle::new()];
        let budget_owner = format!("w{}:", NEXT_WATCH_BUDGET_ID.fetch_add(1, Relaxed));
        let attempt_meta = Arc::new(Mutex::new(AttemptMeta::default()));
        let dtls_connected = Arc::new(AtomicBool::new(false));
        let attempt_first_frame = Arc::new(AtomicBool::new(false));
        let mut w = Self {
            phase: Arc::new(Mutex::new(Phase::Connecting("Preparando conexão…".into()))),
            stats: Arc::default(),
            volume: Arc::new(AtomicU32::new(volume.to_bits())),
            tracks,
            screen_absent: Arc::new(AtomicBool::new(false)),
            focus_state: Arc::new(Mutex::new(SharedFocus::new())),
            target,
            presence_state: Arc::new(Mutex::new(None)),
            tracker: tracker.clone(),
            internet,
            stop: Arc::default(),
            connection: Arc::new(Mutex::new(Connection::new())),
            attempt_meta: attempt_meta.clone(),
            dtls_connected: dtls_connected.clone(),
            attempt_first_frame: attempt_first_frame.clone(),
            thread: None,
            budget: budget.clone(),
            budget_owner: budget_owner.clone(),
        };
        let ctx = Ctx {
            phase: w.phase.clone(),
            stats: w.stats.clone(),
            volume: w.volume.clone(),
            tracks: w.tracks.clone(),
            screen_absent: w.screen_absent.clone(),
            focus_state: w.focus_state.clone(),
            target: w.target.clone(),
            presence_state: w.presence_state.clone(),
            tracker,
            stop: w.stop.clone(),
            connection: w.connection.clone(),
            attempt_meta,
            dtls_connected,
            attempt_first_frame,
            repaint,
            budget,
            budget_owner,
            standalone,
        };
        if standalone {
            // No UI selection will ever arrive: claim the primary
            // track (screen; the worker corrects to webcam once
            // the screen's absence is confirmed) together with
            // its recoverable preference, so a budget reduction
            // of the default focus restores to High on recovery
            // alone. The room path declares its focus from the
            // visual selection instead (see `focus_track`).
            ctx.claim_standalone_default();
        }
        let name = name.to_string();
        let thread = std::thread::Builder::new()
            .name("instscreen-watch".into())
            .spawn(move || watch_loop(&ctx, &link, &name, &brokers))?;
        w.thread = Some(thread);
        Ok(w)
    }

    pub fn phase(&self) -> Phase {
        self.phase.lock().unwrap().clone()
    }

    pub fn is_internet(&self) -> bool {
        self.internet
    }

    /// True once a decoded frame has reached the slot (first-image stamped).
    pub fn has_delivered_frame(&self) -> bool {
        self.tracker.lock().unwrap().has_delivered()
    }

    /// Real progress of the current attempt for the 2.2 checklist: only
    /// authenticated signaling, the ICE/DTLS connected event and a decoded
    /// frame ever advance a step.
    pub(crate) fn connection_progress(&self) -> ConnectionProgress {
        ConnectionProgress {
            signaling: self.attempt_meta.lock().unwrap().sdp_authenticated,
            dtls: self.dtls_connected.load(Relaxed),
            first_frame: self.attempt_first_frame.load(Relaxed),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_set_progress(&self, signaling: bool, dtls: bool, first_frame: bool) {
        self.attempt_meta.lock().unwrap().sdp_authenticated = signaling;
        self.dtls_connected.store(dtls, Relaxed);
        self.attempt_first_frame.store(first_frame, Relaxed);
        if first_frame {
            let now = Instant::now();
            let mut tracker = self.tracker.lock().unwrap();
            tracker.started(now);
            tracker.frame_delivered(now);
        }
    }

    #[cfg(test)]
    pub(crate) fn test_reset_progress(&self) {
        *self.attempt_meta.lock().unwrap() = AttemptMeta::default();
        self.dtls_connected.store(false, Relaxed);
        self.attempt_first_frame.store(false, Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn test_initial_ice_failure(&self) {
        self.connection.lock().unwrap().observe(
            ConnectionEvent::IceFailed {
                local_v6: false,
                remote_v6: false,
            },
            Instant::now(),
        );
    }

    #[cfg(test)]
    pub(crate) fn test_no_transmitter(&self) {
        self.connection
            .lock()
            .unwrap()
            .observe(ConnectionEvent::NoTransmitter, Instant::now());
    }

    #[cfg(test)]
    pub(crate) fn test_before_sdp(&self) {
        self.connection
            .lock()
            .unwrap()
            .observe(ConnectionEvent::BeforeSdp, Instant::now());
    }

    /// Observable direct-connection state consumed by the connection screen (3.1).
    #[cfg(test)]
    pub(crate) fn connection_state(&self) -> ConnectionState {
        self.connection.lock().unwrap().state().clone()
    }

    /// State plus the preserved last diagnostic captured under one lock, so the
    /// UI never pairs a retry deadline with a diagnostic from another state.
    pub(crate) fn connection_status(&self) -> ConnectionStatus {
        let connection = self.connection.lock().unwrap();
        ConnectionStatus {
            state: connection.state().clone(),
            diagnostic: connection.diagnostic().cloned(),
        }
    }

    /// Manual "try again": advances a pending ICE retry immediately, once.
    /// Never starts a parallel attempt; while one is active this is a no-op.
    /// Leaving the 3.1 error screen immediately announces the next attempt (2.2)
    /// instead of waiting for the retry-wait thread to tick.
    pub(crate) fn retry_now(&self) -> RetryAction {
        let action = self.manual_retry();
        if matches!(action, RetryAction::Start { .. }) {
            let mut phase = self.phase.lock().unwrap();
            if matches!(*phase, Phase::Ended { .. }) {
                *phase = Phase::Connecting(PREPARING_PHASE.into());
            }
        }
        action
    }

    /// Module API spelling of the manual action (same semantics as `retry_now`).
    pub(crate) fn manual_retry(&self) -> RetryAction {
        self.connection.lock().unwrap().manual_retry()
    }

    // Latest presence classification recorded by the watch loop; the Internet
    // retry step consumes the per-attempt decision returned by `session`.
    #[allow(dead_code)]
    pub(crate) fn presence_decision(&self) -> Option<crate::relay::RoomDecision> {
        *self.presence_state.lock().unwrap()
    }

    /// Inert watch fixture shared with other modules' tests: no signaling
    /// thread, no sockets and no decode accounts, only in-memory state.
    #[cfg(test)]
    pub(crate) fn test_watch(owner: &str, budget: Arc<crate::stats::SharedDecodeBudget>) -> Self {
        Watch {
            phase: Arc::new(Mutex::new(Phase::Connecting(String::new()))),
            stats: Arc::default(),
            volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            tracks: [TrackHandle::new(), TrackHandle::new()],
            screen_absent: Arc::new(AtomicBool::new(false)),
            focus_state: Arc::new(Mutex::new(SharedFocus::new())),
            target: None,
            presence_state: Arc::new(Mutex::new(None)),
            tracker: Arc::new(Mutex::new(crate::stats::FrameLatencyTracker::new())),
            internet: false,
            stop: Arc::default(),
            connection: Arc::new(Mutex::new(Connection::new())),
            attempt_meta: Arc::new(Mutex::new(AttemptMeta::default())),
            dtls_connected: Arc::new(AtomicBool::new(false)),
            attempt_first_frame: Arc::new(AtomicBool::new(false)),
            thread: None,
            budget,
            budget_owner: owner.to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_set_track_present(&self, kind: TrackKind, present: bool) {
        self.tracks[kind.idx()]
            .present
            .store(present, std::sync::atomic::Ordering::Relaxed);
    }

    /// Test seam: proves `layer` for a decoded AU on `kind` exactly as
    /// the sender budget evidence + decode snapshot pairing does.
    #[cfg(test)]
    pub(crate) fn test_prove_layer(&self, kind: TrackKind, layer: crate::media::encoder::Layer) {
        let sink = Arc::new(Mutex::new(FocusSink::new("sessao-teste".into())));
        let mut fs = self.focus_state.lock().unwrap();
        fs.register_sink(sink);
        let identity = crate::stats::AuIdentity {
            session: "sessao-teste".into(),
            key: kind.key(),
            rtp_ticks: 1,
        };
        assert!(fs.note_budget_evidence(kind, identity.clone(), layer));
        fs.note_decode_snapshot(
            kind,
            crate::stats::AuDecodeSnapshot {
                identity: Some(identity),
                cost: Duration::ZERO,
                fps: 60.0,
                fps_stable: true,
                sample_seq: 1,
            },
        );
        assert_eq!(fs.proven_snapshot_of(kind).map(|p| p.layer), Some(layer));
    }

    /// Test seam: completes the pending focus switch through the real
    /// `FocusLatencyTracker` contract (classification + delivered AU
    /// identity + decoded frame) using the click timestamp already registered
    /// by `focus_track`; no latency is injected.
    #[cfg(test)]
    pub(crate) fn test_complete_pending_focus_switch(
        &self,
        kind: TrackKind,
        wait: crate::stats::FocusWait,
    ) {
        let mut fs = self.focus_state.lock().unwrap();
        let generation = fs.generation.max(1);
        let key = kind.key();
        let identity = crate::stats::AuIdentity {
            session: "sessao-teste".into(),
            key,
            rtp_ticks: 1,
        };
        let end = Instant::now();
        assert!(fs.tracker.note_classified(generation, key, wait).is_none());
        assert!(
            fs.tracker
                .note_delivered(generation, key, identity.clone())
                .is_none()
        );
        let record = fs
            .tracker
            .on_decoded_frame(key, Some(identity), end)
            .expect("focus record completes");
        assert_eq!(record.wait, Some(wait));
        drop(fs);
        apply_focus_record(&self.tracks[kind.idx()].stats, &record);
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 1.0).to_bits(), Relaxed);
    }

    /// The origin this watch is addressed to (`None` = owner route).
    pub fn target(&self) -> Option<&OriginTarget> {
        self.target.as_ref()
    }

    /// Slots of one negotiated track (frame, stats, presence).
    pub fn track(&self, kind: TrackKind) -> &TrackHandle {
        &self.tracks[kind.idx()]
    }

    /// True when the sender produced media on this track (a filled
    /// MID) — a screen-only origin never lights up its webcam.
    pub fn track_present(&self, kind: TrackKind) -> bool {
        self.tracks[kind.idx()].present()
    }

    /// True when the origin demonstrably has no screen track
    /// (webcam-only sender): the UI shows only the webcam cell.
    pub fn screen_absent(&self) -> bool {
        self.screen_absent.load(Relaxed)
    }

    /// Focuses `kind`: asks the sender explicitly for this track's
    /// high layer and for the other track's low layer, starting the
    /// click-to-first-high-frame measurement under a fresh
    /// generation. On this track the low layer stays visible until
    /// the sender's delivery ack + first decoded high frame complete
    /// the measurement.
    /// This watch's room-budget track key for `kind` (the unit
    /// the budget's explicit focus selection names).
    pub(crate) fn budget_track_key(&self, kind: TrackKind) -> String {
        format!("{}{}", self.budget_owner, kind.key())
    }

    pub fn focus_track(&self, kind: TrackKind) {
        // Budget lock first, focus state inside it (`swap_focus`):
        // a worker applying a plan either finished before this
        // swap or sees the new epoch and rejects its stale plan.
        // The app also declares the focus on every sync, covering
        // the deduped no-ask case.
        let key = self.budget_track_key(kind);
        self.budget.swap_focus(Some(key), || {
            focus_switch(&self.focus_state, &self.tracks, kind)
        });
    }

    /// Asks the sender for this track's low layer (the origin is
    /// out of focus, or this track is its non-emphasized one),
    /// deduplicated against the currently desired layer: a track
    /// already at low sends nothing. Returns true when a new low
    /// ask was entered.
    pub fn set_low_layer(&self, kind: TrackKind) -> bool {
        self.focus_state.lock().unwrap().set_low(kind)
    }

    /// Visual preference layer of a track (alta when focused),
    /// ignoring any budget restriction: a reduced focus track
    /// still reports High here, which is what keeps event syncs
    /// from re-promoting it while the budget restricts it.
    pub fn desired_layer(&self, kind: TrackKind) -> Option<crate::media::encoder::Layer> {
        self.focus_state.lock().unwrap().desired[kind.idx()]
    }

    /// Effective layer currently in force for `kind` on this watch:
    /// the sender-proven layer when evidence pairs with a decoded AU,
    /// otherwise the visual/budget effective ask. Consumed by the
    /// 2.5 HUD and 2.6 quality panel; never a hardcoded label.
    /// The layer of the newest decoded AU the sender has proven for
    /// `kind` (budget evidence paired with that AU's decode snapshot),
    /// or `None` while no decoded AU carries sender proof. This is the
    /// actual delivered/decoded layer indicator, never derived from
    /// resolution/fps.
    pub fn delivered_layer(&self, kind: TrackKind) -> Option<crate::media::encoder::Layer> {
        self.focus_state
            .lock()
            .unwrap()
            .proven_snapshot_of(kind)
            .map(|p| p.layer)
    }

    pub fn effective_layer(&self, kind: TrackKind) -> Option<crate::media::encoder::Layer> {
        let fs = self.focus_state.lock().unwrap();
        fs.proven_snapshot_of(kind)
            .map(|p| p.layer)
            .or_else(|| fs.effective_layer(kind))
    }

    /// Sender-classified wait of the pending focus switch on
    /// `kind` (`None` = no switch pending or not yet classified).
    pub fn focus_pending_wait(&self, kind: TrackKind) -> Option<Option<crate::stats::FocusWait>> {
        self.focus_state
            .lock()
            .unwrap()
            .tracker
            .pending_wait(kind.key())
    }

    /// Last completed focus-switch latencies by sender bucket:
    /// (IDR already available, IDR-limiter wait). Display only —
    /// each was stamped at that track's first decoded high frame
    /// after the sender's delivery ack for its generation.
    pub fn focus_latencies(
        &self,
        kind: TrackKind,
    ) -> (Option<std::time::Duration>, Option<std::time::Duration>) {
        let _ = kind;
        let t = self.focus_state.lock().unwrap();
        (t.tracker.last_immediate(), t.tracker.last_limited())
    }
}

/// Last step before the process exits: asks every watch to leave and gives the
/// connected ones a moment to say goodbye, so the transmitter frees their slot
/// at once. Dropping a `Watch` alone never waits (see its `Drop`).
pub(crate) fn leave_before_exit<'a>(watches: impl Iterator<Item = &'a Watch> + Clone) {
    for w in watches.clone() {
        w.stop.store(true, Relaxed);
    }
    let deadline = Instant::now() + Duration::from_millis(300);
    let leaving = |w: &Watch| {
        w.dtls_connected.load(Relaxed) && w.thread.as_ref().is_some_and(|t| !t.is_finished())
    };
    while Instant::now() < deadline && watches.clone().any(leaving) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Don't join: signaling can block for up to 20 s and this runs on the UI thread.
        // The thread sees `stop` at its next step and cleans up by itself.
        self.stop.store(true, Relaxed);
        self.thread.take();
        // Room decode budget (R1): a closed/replaced watch leaves
        // no accounts behind and its publish token is revoked, so
        // the still-dying connection thread can never republish
        // persistent entries (or reclaim the focus) after the drop.
        self.budget.retire_owner(&self.budget_owner);
    }
}

/// Facts about the attempt that just ran, recorded by `session_inner` once
/// the remote SDP was authenticated; absent before that (signaling/wait).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AttemptMeta {
    pub(crate) sdp_authenticated: bool,
    #[allow(dead_code)]
    pub(crate) local_v6: bool,
    #[allow(dead_code)]
    pub(crate) remote_v6: bool,
}

/// Observable stages of one connection attempt, derived only from real
/// events: authenticated signaling, ICE/DTLS connected, decoded first frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ConnectionProgress {
    pub(crate) signaling: bool,
    pub(crate) dtls: bool,
    pub(crate) first_frame: bool,
}

struct Ctx {
    phase: Arc<Mutex<Phase>>,
    stats: Arc<Mutex<WatchStats>>,
    volume: Arc<AtomicU32>,
    presence_state: Arc<Mutex<Option<crate::relay::RoomDecision>>>,
    tracker: Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    stop: Arc<AtomicBool>,
    connection: Arc<Mutex<Connection>>,
    attempt_meta: Arc<Mutex<AttemptMeta>>,
    dtls_connected: Arc<AtomicBool>,
    attempt_first_frame: Arc<AtomicBool>,
    repaint: Repaint,
    tracks: [TrackHandle; 2],
    screen_absent: Arc<AtomicBool>,
    focus_state: Arc<Mutex<SharedFocus>>,
    target: Option<OriginTarget>,
    budget: Arc<crate::stats::SharedDecodeBudget>,
    budget_owner: String,
    /// Standalone watch (own budget, no UI selection): the worker
    /// itself keeps the primary track protected.
    standalone: bool,
}

impl Ctx {
    fn set(&self, p: Phase) {
        *self.phase.lock().unwrap() = p;
        (self.repaint)();
    }

    /// Standalone only: claim the screen as the protected
    /// primary at startup, TOGETHER with the recoverable
    /// preference behind it (`SharedFocus::claim_default`), so a
    /// later budget reduction of the default focus can be
    /// restored to High by `restore` alone -- no click ever
    /// registers the preference. Room watches never self-declare
    /// (the UI owns the focus). Returns true when claimed.
    fn claim_standalone_default(&self) -> bool {
        if !self.standalone {
            return false;
        }
        let key = format!("{}{}", self.budget_owner, TrackKind::Screen.key());
        // Lock order is budget -> focus everywhere: the two
        // probes run sequentially, each released before the next
        // lock is taken, never budget-inside-focus (a focus swap
        // holds budget while taking focus, so the reverse order
        // could deadlock).
        let already_bound = self.budget.focus_key().as_deref() == Some(key.as_str());
        let already_desired = {
            use crate::media::encoder::Layer;
            self.focus_state.lock().unwrap().desired[TrackKind::Screen.idx()] == Some(Layer::High)
        };
        if already_bound && already_desired {
            return false;
        }
        let focus_state = self.focus_state.clone();
        let tracks = self.tracks.clone();
        self.budget.swap_focus(Some(key), || {
            default_switch(&focus_state, &tracks, TrackKind::Screen)
        });
        true
    }

    /// Standalone only: once the screen's absence is confirmed,
    /// move the protected primary from screen to the webcam.
    /// Room watches never self-declare (the UI owns the focus).
    /// The move is a default claim like the startup one (same
    /// unpause/keyframe care, recoverable High preference) but
    /// registers no click measurement. Returns true when the
    /// claim moved.
    fn claim_webcam_primary(&self) -> bool {
        if !self.standalone || !self.screen_absent.load(Relaxed) {
            return false;
        }
        let key = format!("{}{}", self.budget_owner, TrackKind::Webcam.key());
        if self.budget.focus_key().as_deref() == Some(key.as_str()) {
            return false;
        }
        self.budget.swap_focus(Some(key), || {
            default_switch(&self.focus_state, &self.tracks, TrackKind::Webcam)
        });
        true
    }
}

/// User-facing end states (same wording as the web viewer).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    Refused(String),
    /// A private stream: waiting for the streamer to let us in (we ask again).
    Wait(String),
    Signal(String),
    /// Host did not answer the offer inside the relay response window.
    SignalTimeout(String),
    /// Host or local SDP parsing rejected the offer/answer.
    SdpRejected(String),
    Ice {
        local_v6: bool,
        remote_v6: bool,
    },
    /// Signaling was cut short because an authenticated Live hint became
    /// current mid-request (`relay::LiveHintRetry`): retry promptly, once
    /// per new clue, instead of the fixed wait / reconnect backoff. Only
    /// the Internet presence path produces it; never a terminal end state.
    LiveHint,
    /// ICE stayed connected but no frame reached the slot (video watchdog:
    /// frozen sender or dead decoder). Recovery keeps the stage-3 retry
    /// counter without publishing an ICE timeout diagnostic.
    Stalled,
    /// Local/transport failure that does not demonstrate an ICE timeout.
    Transport,
    Dropped,
    Stopped,
}

/// True if the SDP contains at least one IPv6 `a=candidate:` (checks field 4, the IP address,
/// not the whole line — `"a=candidate:"` itself contains `:`).
pub(crate) fn sdp_has_ipv6(sdp: &str) -> bool {
    sdp.lines().any(|l| {
        l.starts_with("a=candidate:")
            && l.split_whitespace()
                .nth(4)
                .is_some_and(|ip| ip.contains(':'))
    })
}

/// Sleeps `d` unless the viewer is closed meanwhile (then false).
fn pause(ctx: &Ctx, d: Duration) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if ctx.stop.load(Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RetryStep {
    Stop,
    Wait(String),
    End(End),
    Retry(u64),
}

pub(crate) fn step_watch_retry(
    res: std::result::Result<(), (End, bool)>,
    ever_live: &mut bool,
    retries: &mut u64,
) -> RetryStep {
    let end = match res {
        Ok(()) | Err((End::Stopped, _)) => return RetryStep::Stop,
        Err((End::Wait(msg), _)) => return RetryStep::Wait(msg),
        Err((End::Refused(msg), _)) => return RetryStep::End(End::Refused(msg)),
        Err((e, was_live)) => {
            if was_live {
                *ever_live = true;
                *retries = 0;
            }
            e
        }
    };
    if !*ever_live || *retries >= 3 {
        return RetryStep::End(end);
    }
    *retries += 1;
    RetryStep::Retry(*retries)
}

/// Saturating reconnect backoff: retry 0 counts as the 1st (2s, doubling to 30s).
pub(crate) fn internet_reconnect_delay(retries: u64) -> Duration {
    crate::conexao::retry_delay(retries)
}

/// One pending pressure signal outbound: a monotonic per-session
/// sequence number plus its wire text, handed to the network thread
/// only when the channel is open. Regenerating `pending()` before a
/// successful `mark_sent` yields the same sequence (a failed/full
/// write retries the identical message), and marking an already-
/// superseded output is a no-op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PressureOut {
    pub(crate) seq: u64,
    pub(crate) active: bool,
    pub(crate) text: String,
}

/// Decode-pressure signal state shared between the decode thread
/// (producer: offers tracker edges) and the network thread (consumer:
/// sends each edge once over the control channel). `desired` is the
/// last tracker state offered this session, `sent` the last one the
/// channel accepted; an edge offered while the channel is still
/// opening is retained and sent on `ChannelOpen`. Repeated offers of
/// the same state are idempotent (nothing new becomes pending).
#[derive(Debug)]
pub(crate) struct PressureSink {
    session: String,
    desired: Option<bool>,
    sent: Option<bool>,
    next_seq: u64,
}

impl PressureSink {
    pub(crate) fn new(session: String) -> Self {
        Self {
            session,
            desired: None,
            sent: None,
            next_seq: 1,
        }
    }

    pub(crate) fn offer(&mut self, active: bool) {
        self.desired = Some(active);
    }

    pub(crate) fn pending(&self) -> Option<PressureOut> {
        let active = self.desired?;
        if self.sent == Some(active) {
            return None;
        }
        Some(PressureOut {
            seq: self.next_seq,
            active,
            text: crate::rtc::format_decode_pressure(&self.session, self.next_seq, active),
        })
    }

    pub(crate) fn mark_sent(&mut self, out: &PressureOut) {
        if out.seq == self.next_seq {
            self.sent = Some(out.active);
            self.next_seq = self.next_seq.saturating_add(1);
        }
    }
}

/// The session's pressure channel: its id in the offer the viewer made
/// plus the sink the decode thread offers tracker edges into. Created
/// fresh per `run` session (new channel id binding, new session token,
/// empty sink), so signals can never leak across sessions or peers.
/// The local preview path (`decode_loop`) has no link at all.
pub(crate) struct PressureLink {
    cid: ChannelId,
    sink: Arc<Mutex<PressureSink>>,
}

/// The session's focus channel binding (2.2): same control channel
/// as pressure (one channel id), its own sink. Cloneable so the
/// session can unregister exactly this sink when `run` ends.
#[derive(Clone)]
pub(crate) struct FocusLink {
    cid: ChannelId,
    sink: Arc<Mutex<FocusSink>>,
}

/// Labels the offered video sections for the 2.1 sender assignment:
/// first video section `a=msid:- tela-track`, second
/// `a=msid:- webcam-track`, inserted right after each section's
/// `a=mid:` line. Pure text work (the str0m pending state is
/// untouched — only the wire SDP changes), so a webcam-only sender
/// assigns its track to the labelled webcam section instead of
/// guessing from order, while a legacy sender still fills the first
/// section as the screen exactly as before.
///
/// Exactly one `a=msid:` per video section: sections that already
/// carry one (the structured `add_media` track/stream ids, when
/// str0m writes an `msid` for a recvonly section) have that line
/// replaced by the canonical label instead of gaining a second.
fn label_offer_video_tracks(sdp: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut video_idx = 0usize;
    let mut in_video = false;
    let mut labelled = false;
    for raw in sdp.split('\n') {
        let line = raw.trim_end_matches('\r');
        if line.starts_with("m=") {
            in_video = line.starts_with("m=video");
            labelled = false;
            if in_video {
                video_idx += 1;
            }
        }
        if in_video && line.starts_with("a=msid:") {
            // Replaced by the canonical label emitted after `a=mid:`
            // below; never duplicated.
            continue;
        }
        out.push(line.to_string());
        if in_video && !labelled && line.starts_with("a=mid:") {
            let label = if video_idx <= 1 {
                "tela-track"
            } else {
                "webcam-track"
            };
            out.push(format!("a=msid:- {label}"));
            labelled = true;
        }
    }
    let mut joined = out.join("\r\n");
    if sdp.ends_with('\n') && !joined.ends_with("\r\n") {
        joined.push_str("\r\n");
    }
    joined
}

/// One video section of an answer SDP: its MID, the track hint from
/// its mirrored `a=msid:`/`a=label:` line (or the `msid:`/`cname:`
/// half of its `a=ssrc:` lines), and whether the section is active
/// (non-zero port — a rejected/unfilled section answers with port 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AnswerVideoSection {
    pub mid: String,
    pub hint: Option<TrackKind>,
    pub active: bool,
}

fn answer_track_hint(value: &str) -> Option<TrackKind> {
    let v = value.to_ascii_lowercase();
    if v.contains("webcam") {
        Some(TrackKind::Webcam)
    } else if v.contains("tela") || v.contains("screen") {
        Some(TrackKind::Screen)
    } else {
        None
    }
}

pub(crate) fn parse_answer_video_sections(sdp: &str) -> Vec<AnswerVideoSection> {
    let mut out = Vec::new();
    let mut cur: Option<AnswerVideoSection> = None;
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some(s) = cur.take()
                && !s.mid.is_empty()
            {
                out.push(s);
            }
            let mut fields = rest.split_whitespace();
            let kind = fields.next().unwrap_or("");
            let port = fields.next().unwrap_or("");
            cur = (kind == "video").then_some(AnswerVideoSection {
                mid: String::new(),
                hint: None,
                active: port != "0" && !port.is_empty(),
            });
        } else if let Some(s) = cur.as_mut() {
            if let Some(v) = line.strip_prefix("a=mid:") {
                s.mid = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("a=msid:") {
                s.hint = s.hint.or_else(|| answer_track_hint(v));
            } else if let Some(v) = line.strip_prefix("a=label:") {
                s.hint = s.hint.or_else(|| answer_track_hint(v));
            } else if line.starts_with("a=ssrc:") {
                // str0m's host answer carries the mirrored track id
                // on the sending side's ssrc lines (`... msid:<stream>
                // <track>` and `cname:<track>`) rather than a section
                // `a=msid:` line; the label is the same either way.
                s.hint = s.hint.or_else(|| answer_track_hint(line));
            }
        }
    }
    if let Some(s) = cur.take()
        && !s.mid.is_empty()
    {
        out.push(s);
    }
    out
}

/// Assigns answer video MIDs to tracks: labelled ACTIVE sections
/// name their track; unlabelled active sections fill the remaining
/// tracks in offer order (screen first — the legacy path); when no
/// active section parses at all, the offered MIDs are returned in
/// order. Inactive (port 0) sections are never assigned media.
pub(crate) fn assign_answer_tracks(
    sections: &[AnswerVideoSection],
    offered: [Mid; 2],
) -> Vec<(TrackKind, Mid)> {
    let mut assigned: Vec<(TrackKind, Mid)> = Vec::new();
    let mut taken = [false, false];
    for s in sections.iter().filter(|s| s.active) {
        if let Some(kind) = s.hint
            && !taken[kind.idx()]
        {
            taken[kind.idx()] = true;
            assigned.push((kind, Mid::from(s.mid.as_str())));
        }
    }
    for s in sections.iter().filter(|s| s.active && s.hint.is_none()) {
        for kind in [TrackKind::Screen, TrackKind::Webcam] {
            if !taken[kind.idx()] {
                taken[kind.idx()] = true;
                assigned.push((kind, Mid::from(s.mid.as_str())));
                break;
            }
        }
    }
    if assigned.is_empty() {
        assigned.push((TrackKind::Screen, offered[0]));
        assigned.push((TrackKind::Webcam, offered[1]));
    }
    assigned
}

/// True when the answer itself proves there is no screen track: a
/// labelled screen section answered inactive (port 0) while the
/// webcam section is active — a webcam-only sender.
fn answer_sections_screen_absent(sections: &[AnswerVideoSection]) -> bool {
    let screen_dead = sections
        .iter()
        .any(|s| s.hint == Some(TrackKind::Screen) && !s.active);
    let webcam_live = sections
        .iter()
        .any(|s| s.hint == Some(TrackKind::Webcam) && s.active);
    screen_dead && webcam_live
}

/// Delivers a decoded frame to the slot: stamps the latency tracker and marks
/// Live — except over a terminal Ended phase, which a late frame from the
/// decode thread must never overwrite.
pub(crate) fn note_frame_delivered(
    frame: &Arc<Mutex<Option<Nv12>>>,
    phase: &Arc<Mutex<Phase>>,
    tracker: &Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    decoded: Nv12,
    now: Instant,
) {
    *frame.lock().unwrap() = Some(decoded);
    tracker.lock().unwrap().frame_delivered(now);
    let mut phase = phase.lock().unwrap();
    if !matches!(*phase, Phase::Ended { .. }) {
        *phase = Phase::Live;
    }
}

/// Outcome of one Internet attempt once its real result was fed to the pure
/// connection module.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InternetAttemptOutcome {
    Stop,
    Terminal(End),
    Wait {
        msg: String,
        delivered: bool,
    },
    PromptRetry,
    WaitBeforeSdp {
        delivered: bool,
        live_present: bool,
    },
    IceRetry {
        retry: ScheduledRetry,
        delivered: bool,
    },
}

fn observe_ice_failure(
    connection: &mut Connection,
    local_v6: bool,
    remote_v6: bool,
    delivered: bool,
    now: Instant,
) -> InternetAttemptOutcome {
    // A frame delivered on this attempt establishes the session even if its
    // decode thread signal lands right before the failure is observed here.
    if delivered && !matches!(connection.state(), ConnectionState::Established) {
        connection.observe(ConnectionEvent::FirstFrame, now);
    }
    connection.observe(
        ConnectionEvent::IceFailed {
            local_v6,
            remote_v6,
        },
        now,
    );
    let retry = match connection.state() {
        ConnectionState::Retrying(retry) => retry.clone(),
        _ => unreachable!("IceFailed always schedules a retry"),
    };
    InternetAttemptOutcome::IceRetry { retry, delivered }
}

/// Whether a signaling error can demonstrate transmitter absence: only an
/// owner/legacy Internet route (the one that subscribes to room presence) that
/// actually sent an offer to a connected broker and waited the full host
/// response window. Connection/DNS/TLS failures, a local pre-signaling error,
/// and plain errors carrying the old text only cannot prove absence.
fn absence_diagnosable(
    target: &Option<OriginTarget>,
    signal_error: Option<&anyhow::Error>,
) -> bool {
    target.as_ref().is_none_or(|t| t.owner)
        && signal_error.is_some_and(crate::relay::is_host_response_timeout)
}

/// `RoomDecision::Waiting` is the presence gate's default (fresh gate, no
/// observation yet), so it only means confirmed absence when this attempt was
/// eligible to prove it. Otherwise the failure stays a pre-SDP transient.
fn filtered_presence_decision(
    decision: Option<RoomDecision>,
    absence_eligible: bool,
) -> Option<RoomDecision> {
    match decision {
        Some(RoomDecision::Waiting) if !absence_eligible => None,
        other => other,
    }
}

/// Presence classification of one finished attempt. A non-owner target is a
/// joiner transmitter discovered live by the room; its direct offer route has
/// no owner-presence subscription, so the shared gate stays at its raw default
/// (`Waiting`, no evidence of its own). Any pre-SDP signaling failure
/// (`Signal`, `SignalTimeout`, `SdpRejected`) after that offer was published
/// is known-live signaling failure, not absence and not an empty pre-SDP room
/// retry.
pub(crate) fn presence_decision_for_attempt(
    target: &Option<OriginTarget>,
    res: &std::result::Result<(), (End, bool)>,
    raw_decision: Option<RoomDecision>,
    absence_eligible: bool,
) -> Option<RoomDecision> {
    if let Some(decision) = filtered_presence_decision(raw_decision, absence_eligible) {
        return Some(decision);
    }
    let live_secondary_presdp_failure = target.as_ref().is_some_and(|t| !t.owner)
        && matches!(
            res,
            Err((
                End::Signal(_) | End::SignalTimeout(_) | End::SdpRejected(_),
                _
            ))
        );
    live_secondary_presdp_failure.then_some(RoomDecision::Attempt)
}

/// Feeds a real Internet session result to the pure connection module.
///
/// Only a real ICE failure/timeout after authenticated SDP becomes an ICE
/// diagnostic (initial before the first delivered frame, reconnection after
/// it). A video stall with ICE connected, local/transport errors, signaling
/// errors and legacy generic drops never become ICE failures; an absent
/// transmitter waits without error. A `Waiting` decision only reaches this
/// point when `session` confirmed it through [`absence_diagnosable`].
pub(crate) fn observe_internet_attempt_with_decision(
    connection: &mut Connection,
    res: std::result::Result<(), (End, bool)>,
    meta: AttemptMeta,
    decision: Option<RoomDecision>,
    now: Instant,
) -> InternetAttemptOutcome {
    let transient = |connection: &mut Connection, delivered| {
        connection.observe(ConnectionEvent::BeforeSdp, now);
        InternetAttemptOutcome::WaitBeforeSdp {
            delivered,
            live_present: false,
        }
    };
    match res {
        Ok(()) | Err((End::Stopped, _)) => InternetAttemptOutcome::Stop,
        Err((End::Refused(msg), _)) => InternetAttemptOutcome::Terminal(End::Refused(msg)),
        // Authenticated host reply (online/slot): preserve the host message
        // and keep waiting without inventing an ICE failure.
        Err((End::Wait(msg), delivered)) => {
            connection.observe(ConnectionEvent::BeforeSdp, now);
            InternetAttemptOutcome::Wait { msg, delivered }
        }
        Err((End::LiveHint, _)) => InternetAttemptOutcome::PromptRetry,
        Err((
            End::Ice {
                local_v6,
                remote_v6,
            },
            delivered,
        )) if meta.sdp_authenticated => {
            observe_ice_failure(connection, local_v6, remote_v6, delivered, now)
        }
        Err((End::Ice { .. }, delivered)) => transient(connection, delivered),
        Err((End::Signal(_) | End::SignalTimeout(_) | End::SdpRejected(_), delivered)) => {
            match decision {
                // Discovery expired in the room without any transmitter indication:
                // wait as no transmitter, never as an ICE timeout.
                Some(RoomDecision::Waiting) => {
                    connection.observe(ConnectionEvent::NoTransmitter, now);
                    InternetAttemptOutcome::Wait {
                        msg: "Aguardando quem transmite…".into(),
                        delivered,
                    }
                }
                // Retained Live hint (Attempt) or confirmed Live indicates a
                // transmitter; a signaling failure before SDP is a pre-SDP issue,
                // not absence and never an ICE failure. Preserve whether the
                // origin was already present so recovery can surface a terminal
                // 3.1 error instead of looping silently in 2.2 before any video.
                Some(RoomDecision::Attempt | RoomDecision::Live) if !meta.sdp_authenticated => {
                    connection.observe(ConnectionEvent::BeforeSdp, now);
                    InternetAttemptOutcome::WaitBeforeSdp {
                        delivered,
                        live_present: true,
                    }
                }
                Some(RoomDecision::Attempt | RoomDecision::Live) | None => {
                    transient(connection, delivered)
                }
            }
        }
        // The session loop classifies the cause before returning: a video
        // stall with ICE connected, local/transport errors and legacy generic
        // drops are transient recoveries, not ICE timeouts.
        Err((End::Stalled | End::Transport | End::Dropped, delivered)) => {
            transient(connection, delivered)
        }
    }
}

#[cfg(test)]
pub(crate) fn observe_internet_attempt(
    connection: &mut Connection,
    res: std::result::Result<(), (End, bool)>,
    meta: AttemptMeta,
    now: Instant,
) -> InternetAttemptOutcome {
    observe_internet_attempt_with_decision(connection, res, meta, None, now)
}

/// Stage-3 Internet retry state carried across attempts by the live watch loop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct InternetRetryState {
    pub(crate) ever_delivered: bool,
    pub(crate) retries: u64,
}

/// What the live loop must do after one Internet attempt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InternetRecovery {
    Stop,
    Terminal(End),
    Wait {
        msg: String,
        delay: Duration,
        dropped_after_video: bool,
    },
    PromptRetry {
        dropped_after_video: bool,
    },
    IceRetry {
        retry: ScheduledRetry,
        delivered: bool,
        dropped_after_video: bool,
    },
}

fn ice_retry_message(retry: &ScheduledRetry) -> String {
    let diagnostic = &retry.diagnostic;
    match diagnostic.kind {
        FailureKind::Initial => format!(
            "Falha na conexão direta ({}, tentativa {}). Tentando de novo em {}s…",
            diagnostic.code.as_str(),
            diagnostic.attempt,
            retry.delay.as_secs()
        ),
        FailureKind::Reconnection => format!(
            "Conexão caiu. Reconectando em {}s… (tentativa {})",
            retry.delay.as_secs(),
            diagnostic.attempt
        ),
    }
}

/// Production Internet policy: feeds the attempt result to the pure connection
/// module and derives the retry/backoff action the watch loop executes.
///
/// Shared with the tests so the stage-3 scenarios exercise the same logic that
/// runs in `watch_loop`. Non-ICE recoveries keep the stage-3 reconnection
/// counter and delay without publishing a firewall/CGNAT ICE reason.
pub(crate) fn recover_internet_attempt_with_decision(
    connection: &mut Connection,
    res: std::result::Result<(), (End, bool)>,
    meta: AttemptMeta,
    decision: Option<RoomDecision>,
    state: &mut InternetRetryState,
    now: Instant,
) -> InternetRecovery {
    let signal_failure_end = match &res {
        Err((End::Signal(detail), _)) => Some(End::Signal(detail.clone())),
        Err((End::SignalTimeout(detail), _)) => Some(End::SignalTimeout(detail.clone())),
        Err((End::SdpRejected(detail), _)) => Some(End::SdpRejected(detail.clone())),
        _ => None,
    };
    match observe_internet_attempt_with_decision(connection, res, meta, decision, now) {
        InternetAttemptOutcome::Stop => InternetRecovery::Stop,
        InternetAttemptOutcome::Terminal(end) => InternetRecovery::Terminal(end),
        InternetAttemptOutcome::PromptRetry => InternetRecovery::PromptRetry {
            dropped_after_video: state.ever_delivered,
        },
        InternetAttemptOutcome::Wait { msg, delivered } => {
            if delivered {
                state.ever_delivered = true;
                state.retries = 0;
            }
            if state.ever_delivered {
                state.retries = state.retries.saturating_add(1);
                let delay = internet_reconnect_delay(state.retries);
                InternetRecovery::Wait {
                    msg,
                    delay,
                    dropped_after_video: true,
                }
            } else {
                InternetRecovery::Wait {
                    msg,
                    delay: Duration::from_secs(3),
                    dropped_after_video: false,
                }
            }
        }
        InternetAttemptOutcome::WaitBeforeSdp {
            delivered,
            live_present,
        } => {
            if delivered {
                state.ever_delivered = true;
                state.retries = 0;
            }
            if state.ever_delivered {
                state.retries = state.retries.saturating_add(1);
                let delay = internet_reconnect_delay(state.retries);
                InternetRecovery::Wait {
                    msg: format!("Conexão caiu. Reconectando em {}s…", delay.as_secs()),
                    delay,
                    dropped_after_video: true,
                }
            } else if live_present {
                // Origin already announced Live but initial signaling failed
                // or expired before SDP: leave the silent 2.2 loop and reach
                // 3.1 preserving the typed cause (host timeout vs SDP
                // rejection), its description and code line, with TENTAR DE
                // NOVO.
                InternetRecovery::Terminal(signal_failure_end.unwrap_or_else(|| {
                    End::Signal("A sinalização falhou antes do SDP com a origem ao vivo.".into())
                }))
            } else {
                InternetRecovery::Wait {
                    msg: "Aguardando quem transmite…".into(),
                    delay: Duration::from_secs(3),
                    dropped_after_video: false,
                }
            }
        }
        InternetAttemptOutcome::IceRetry { retry, delivered } => {
            if delivered {
                state.ever_delivered = true;
                state.retries = 0;
            }
            InternetRecovery::IceRetry {
                retry,
                delivered,
                dropped_after_video: state.ever_delivered,
            }
        }
    }
}

const PREPARING_PHASE: &str = "Preparando conexão…";

/// Leaves a wait/reconnect delay: announces the new attempt and requests a
/// repaint before the caller gathers candidates, so the stale wait message
/// never survives into the next attempt.
fn prepare_attempt_phase(ctx: &Ctx) {
    ctx.set(Phase::Connecting(PREPARING_PHASE.into()));
}

/// Records the DTLS/ICE connected event for the 2.2 checklist.
fn note_dtls_connected(ctx: &Ctx) {
    if !ctx.dtls_connected.swap(true, Relaxed) {
        (ctx.repaint)();
    }
}

/// Handles the transport connected event: marks the secure stage only;
/// entering Live waits for the first decoded frame on both transports.
fn note_connected(ctx: &Ctx) {
    note_dtls_connected(ctx);
}

/// Production decoded-frame callback shared by LAN and Internet: stores the
/// frame, advances the real 2.2 video stage and marks Live on the first one.
#[allow(clippy::too_many_arguments)]
fn note_track_frame_delivered(
    internet: bool,
    frame: &Arc<Mutex<Option<Nv12>>>,
    phase: &Arc<Mutex<Phase>>,
    tracker: &Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    attempt_first_frame: &Arc<AtomicBool>,
    connection: &Arc<Mutex<Connection>>,
    decoded: Nv12,
    now: Instant,
) {
    let first = !attempt_first_frame.swap(true, Relaxed);
    note_frame_delivered(frame, phase, tracker, decoded, now);
    if internet && first {
        connection
            .lock()
            .unwrap()
            .observe(ConnectionEvent::FirstFrame, now);
    }
}

#[cfg(test)]
pub(crate) fn recover_internet_attempt(
    connection: &mut Connection,
    res: std::result::Result<(), (End, bool)>,
    meta: AttemptMeta,
    state: &mut InternetRetryState,
    now: Instant,
) -> InternetRecovery {
    recover_internet_attempt_with_decision(connection, res, meta, None, state, now)
}

/// Waits for a scheduled ICE retry deadline, a manual retry that already moved
/// the state to `Trying`, or cancellation. Never starts an attempt itself.
fn wait_for_scheduled_retry(ctx: &Ctx, next_at: Instant) -> bool {
    enum Step {
        Ready,
        Wait(Duration),
    }
    loop {
        if ctx.stop.load(Relaxed) {
            return false;
        }
        let step = {
            let mut connection = ctx.connection.lock().unwrap();
            match connection.state().clone() {
                ConnectionState::Trying { .. } => Step::Ready,
                ConnectionState::Retrying(_) => {
                    let now = Instant::now();
                    if now >= next_at {
                        if matches!(connection.poll(now), RetryAction::Start { .. }) {
                            Step::Ready
                        } else {
                            Step::Wait(Duration::from_millis(1))
                        }
                    } else {
                        Step::Wait(
                            next_at
                                .saturating_duration_since(now)
                                .min(Duration::from_millis(100)),
                        )
                    }
                }
                _ => Step::Ready,
            }
        };
        match step {
            Step::Ready => {
                prepare_attempt_phase(ctx);
                return true;
            }
            Step::Wait(delay) => {
                if ctx.stop.load(Relaxed) {
                    return false;
                }
                std::thread::sleep(delay.max(Duration::from_millis(1)));
            }
        }
    }
}

fn watch_loop(ctx: &Ctx, link: &Link, name: &str, brokers: &[String]) {
    // LAN: a network blip reconnects a few times before the end screen (CP6).
    // Internet: waiting/reconnecting is unbounded and scheduled by the pure
    // connection module (ICE failures) with pre-SDP waits kept at 3 s.
    let mut retries = 0u64;
    let mut ever_live = false;
    let mut internet_state = InternetRetryState::default();
    // One gate per watch: every session begins a fresh attempt on it and
    // feeds it from all brokers plus flowing media, across retries.
    let presence_gate = match link {
        Link::Internet { .. } => Some(Arc::new(Mutex::new(crate::relay::PresenceGate::new()))),
        Link::Lan { .. } => None,
    };
    loop {
        let (res, decision) = session(ctx, link, name, brokers, presence_gate.clone());
        *ctx.presence_state.lock().unwrap() = decision;
        if ctx.stop.load(Relaxed) {
            return;
        }
        if matches!(link, Link::Internet { .. }) {
            let meta = *ctx.attempt_meta.lock().unwrap();
            let now = Instant::now();
            let recovery = {
                let mut connection = ctx.connection.lock().unwrap();
                recover_internet_attempt_with_decision(
                    &mut connection,
                    res,
                    meta,
                    decision,
                    &mut internet_state,
                    now,
                )
            };
            match recovery {
                InternetRecovery::Stop => return,
                InternetRecovery::Terminal(end) => return ctx.set(end_phase(end, link)),
                InternetRecovery::Wait {
                    msg,
                    delay,
                    dropped_after_video,
                } => {
                    if dropped_after_video {
                        ctx.tracker.lock().unwrap().disconnected(now);
                    }
                    ctx.set(Phase::Connecting(msg));
                    if !pause(ctx, delay) {
                        return;
                    }
                    ctx.connection.lock().unwrap().begin_attempt();
                    prepare_attempt_phase(ctx);
                }
                InternetRecovery::PromptRetry {
                    dropped_after_video,
                } => {
                    // New Live clue mid-request: the next attempt starts now,
                    // not after the fixed 3 s wait nor the post-video backoff
                    // (up to 30 s). Cancellation still wins over the prompt.
                    if dropped_after_video {
                        ctx.tracker.lock().unwrap().disconnected(Instant::now());
                    }
                    if ctx.stop.load(Relaxed) {
                        return;
                    }
                    ctx.connection.lock().unwrap().begin_attempt();
                    prepare_attempt_phase(ctx);
                }
                InternetRecovery::IceRetry {
                    retry,
                    dropped_after_video,
                    ..
                } => {
                    if dropped_after_video {
                        ctx.tracker.lock().unwrap().disconnected(now);
                    }
                    if retry.diagnostic.kind == FailureKind::Initial && !dropped_after_video {
                        // Initial direct-connection failure: screen 3.1 shows
                        // the real diagnostic code and a manual retry. The
                        // scheduled wait still runs; leaving it (auto or via
                        // retry_now) moves the phase back to Connecting (2.2).
                        ctx.set(Phase::Ended {
                            title: "Não deu para conectar".into(),
                            text: retry.diagnostic.reason.into(),
                        });
                    } else {
                        let msg = ice_retry_message(&retry);
                        ctx.set(Phase::Connecting(msg));
                    }
                    if !wait_for_scheduled_retry(ctx, retry.next_at) {
                        return;
                    }
                    ctx.connection.lock().unwrap().begin_attempt();
                }
            }
            continue;
        }
        match step_watch_retry(res, &mut ever_live, &mut retries) {
            RetryStep::Stop => return,
            RetryStep::Wait(msg) => {
                ctx.set(Phase::Connecting(msg));
                if !pause(ctx, Duration::from_secs(3)) {
                    return;
                }
                prepare_attempt_phase(ctx);
            }
            RetryStep::End(end) => return ctx.set(end_phase(end, link)),
            RetryStep::Retry(n) => {
                ctx.set(Phase::Connecting(format!(
                    "Conexão caiu. Reconectando ({n}/3)…"
                )));
                if !pause(ctx, Duration::from_secs(2 * n)) {
                    return;
                }
                prepare_attempt_phase(ctx);
            }
        }
    }
}

pub(crate) const SIGNAL_TIMEOUT_CODE: &str = "SIGNAL-TIMEOUT";
pub(crate) const SDP_REJECTED_CODE: &str = "SDP-REJECTED";
pub(crate) const SIGNAL_TIMEOUT_DESCRIPTION: &str =
    "O PC de quem transmite não respondeu à oferta de conexão dentro do tempo limite.";
pub(crate) const SDP_REJECTED_DESCRIPTION: &str =
    "Quem transmite rejeitou a oferta de conexão (SDP inválido ou incompatível).";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SignalCause {
    HostTimeout,
    SdpRejected,
}

fn signal_cause_from_detail(detail: &str) -> Option<SignalCause> {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("sdp")
        || lower.contains("oferta inválida")
        || lower.contains("oferta invalida")
    {
        Some(SignalCause::SdpRejected)
    } else if lower.contains("sem resposta do host") {
        Some(SignalCause::HostTimeout)
    } else {
        // A generic timeout such as "tempo esgotado aguardando SUBACK" is
        // the broker failing before the offer was published, not the
        // transmitter failing to answer it.
        None
    }
}

pub(crate) fn signal_failure_code_for_text(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if text.contains(SDP_REJECTED_DESCRIPTION)
        || lower.contains("sdp")
        || lower.contains("oferta inválida")
        || lower.contains("oferta invalida")
    {
        Some(SDP_REJECTED_CODE)
    } else if text.contains(SIGNAL_TIMEOUT_DESCRIPTION) || lower.contains("sem resposta do host") {
        Some(SIGNAL_TIMEOUT_CODE)
    } else {
        None
    }
}

fn signal_end_phase(cause: Option<SignalCause>, detail: &str, link: &Link) -> (String, String) {
    let title = "Não foi possível falar com quem transmite".to_string();
    let text = match cause {
        Some(SignalCause::HostTimeout) => format!("{SIGNAL_TIMEOUT_DESCRIPTION} ({detail})"),
        Some(SignalCause::SdpRejected) => format!("{SDP_REJECTED_DESCRIPTION} ({detail})"),
        None => match link {
            Link::Internet { .. } => format!(
                "O serviço de sinalização não respondeu. A transmissão pode ter parado, ou o link é antigo. ({detail})"
            ),
            Link::Lan { .. } => {
                format!("O PC de quem transmite não respondeu nesta rede. ({detail})")
            }
        },
    };
    (title, text)
}

pub(crate) fn end_phase(e: End, link: &Link) -> Phase {
    let (title, text) = match e {
        End::Refused(t) | End::Wait(t) => ("Não deu para entrar".into(), t),
        // Unreachable on the Internet path (PromptRetry intercepts it);
        // defensive wording only, should it ever reach a terminal screen.
        End::LiveHint => (
            "Não deu para entrar".into(),
            "Aguardando quem transmite…".into(),
        ),
        End::Signal(detail) => {
            let cause = signal_cause_from_detail(&detail);
            signal_end_phase(cause, &detail, link)
        }
        End::SignalTimeout(detail) => {
            signal_end_phase(Some(SignalCause::HostTimeout), &detail, link)
        }
        End::SdpRejected(detail) => signal_end_phase(Some(SignalCause::SdpRejected), &detail, link),
        End::Ice {
            local_v6,
            remote_v6,
        } => (
            "Não foi possível conectar".into(),
            crate::conexao::ice_reason(local_v6, remote_v6).into(),
        ),
        End::Dropped | End::Stalled | End::Transport | End::Stopped => (
            "A transmissão terminou".into(),
            "Quem transmite parou, te removeu da sala, ou a conexão caiu.".into(),
        ),
    };
    Phase::Ended { title, text }
}

/// Why signaling failed across all brokers, kept typed so the motive is not
/// lost between `signal`, `session_inner` and `watch_loop`: a Live hint that
/// became current mid-request must outrank the sibling cancellations it
/// caused, while otherwise the typed host-response timeout or the first
/// broker's error is preserved.
#[derive(Debug)]
pub(crate) enum SignalFailure {
    LiveHintRetry,
    Other(anyhow::Error),
}

/// Drains per-broker results in arrival order. The first authenticated
/// response wins. After a Live-hint abort the wait is bounded independently
/// of a sibling still connecting: `on_live_hint` fires at once (cancelling
/// the siblings, the same flag the user's stop feeds), then only results
/// already available are drained with `try_recv` — an authenticated response
/// already queued still wins over the hint, but a sibling whose Sender has
/// not sent yet (still in DNS/TCP/TLS `open`, before it can observe the
/// cancellation) never blocks the return. With no response the live-hint
/// abort outranks every other error; with no hint at all the historic
/// behaviour is kept: drain until every broker reported, preserve a typed
/// host-response timeout from any operational broker even when a transport
/// error arrives later, and otherwise keep the first error over later
/// cancellations. An empty fan-out (no broker configured) reports the
/// historic message.
fn collect_signal_results(
    results: Receiver<anyhow::Result<serde_json::Value>>,
    on_live_hint: impl Fn(),
) -> std::result::Result<serde_json::Value, SignalFailure> {
    let mut first_err: Option<anyhow::Error> = None;
    let mut host_timeout_err: Option<anyhow::Error> = None;
    loop {
        let r = match results.recv() {
            Ok(r) => r,
            // Every broker thread has reported (or none was configured).
            Err(_) => break,
        };
        match r {
            Ok(v) => return Ok(v),
            Err(e) if crate::relay::is_live_hint_retry(&e) => {
                on_live_hint();
                // Bounded wait after the hint: prioritize an authenticated
                // response already queued, without blocking on a slow
                // sibling Sender. `Empty` (still connecting) and
                // `Disconnected` both end the drain here.
                loop {
                    match results.try_recv() {
                        Ok(Ok(v)) => return Ok(v),
                        Ok(Err(e)) if crate::relay::is_live_hint_retry(&e) => {
                            on_live_hint();
                        }
                        Ok(Err(_)) => {}
                        Err(_) => break,
                    }
                }
                return Err(SignalFailure::LiveHintRetry);
            }
            Err(e) => {
                if crate::relay::is_host_response_timeout(&e) {
                    if host_timeout_err.is_none() {
                        host_timeout_err = Some(e);
                    }
                } else if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    Err(SignalFailure::Other(
        host_timeout_err
            .or(first_err)
            .unwrap_or_else(|| anyhow!("nenhum servidor de sinalização configurado")),
    ))
}

/// Sends the offer body, returns the host's `res` JSON ({answer} or {error})
/// plus the presence gate for Internet links (`None` on LAN, which is
/// untouched). The gate is begun with this attempt's fresh viewer id and fed
/// by every broker thread; `session`/`run` keep feeding it with real media.
/// A mid-request Live hint aborts every broker at once and returns the typed
/// `relay::LiveHintRetry` error for the prompt-retry policy upstream.
pub(crate) fn signal(
    link: &Link,
    body: serde_json::Value,
    brokers: &[String],
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
    stop: &Arc<AtomicBool>,
    target: &Option<OriginTarget>,
) -> Result<(
    serde_json::Value,
    Option<Arc<Mutex<crate::relay::PresenceGate>>>,
)> {
    match link {
        Link::Lan { addr, .. } => Ok((http_post(addr, "/offer", &body.to_string())?, None)),
        Link::Internet { room, token } => {
            // Ask through every broker at once with ONE shared (vid, ts)
            // so the host deduplicates and never spawns duplicate peers; first reply wins.
            // The vid is generated fresh here, so every attempt correlates anew.
            let (vid, ts) = crate::relay::new_viewer_id();
            // Per-origin route (2.2): a joiner target signs its
            // demarcated host topic for this attempt's day, with no
            // owner-presence subscription (an owner Live hint must
            // never abort this offer) and no legacy v1 fallback (the
            // demarcated topic has no v1 twin). Owner/legacy targets
            // keep the historic route exactly.
            let (host_topic, subscribe_presence, allow_v1) = match target {
                Some(t) if !t.owner => (
                    Some(crate::relay::origin_host_topic(
                        token,
                        crate::relay::utc_day(ts),
                        false,
                        &t.identity,
                    )),
                    false,
                    false,
                ),
                _ => (None, true, true),
            };
            let gate =
                gate.unwrap_or_else(|| Arc::new(Mutex::new(crate::relay::PresenceGate::new())));
            let routes = gate
                .lock()
                .unwrap()
                .begin_attempt_for_brokers(&vid, brokers);
            let cancel = Arc::new(AtomicBool::new(false));
            // Forward the viewer's own stop into the shared broker cancel:
            // closing the watch aborts signaling, not just the winner's losers.
            {
                let (fwd_cancel, fwd_stop) = (cancel.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !fwd_cancel.load(Relaxed) {
                        if fwd_stop.load(Relaxed) {
                            fwd_cancel.store(true, Relaxed);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                });
            }
            let (tx, rx) = channel();
            for b in routes {
                let (tx, b, room, token, body, vid, gate_thread, cancel, host_topic) = (
                    tx.clone(),
                    b.clone(),
                    room.clone(),
                    token.clone(),
                    body.clone(),
                    vid.clone(),
                    gate.clone(),
                    cancel.clone(),
                    host_topic.clone(),
                );
                std::thread::spawn(move || {
                    let _ = tx.send(crate::relay::viewer_request_target(
                        &b,
                        &room,
                        &token,
                        &vid,
                        ts,
                        body,
                        Duration::from_secs(20),
                        Some(&cancel),
                        gate_thread,
                        host_topic,
                        subscribe_presence,
                        allow_v1,
                    ));
                });
            }
            drop(tx);
            let hint_cancel = cancel.clone();
            let collected = collect_signal_results(rx, move || {
                hint_cancel.store(true, Relaxed);
            });
            cancel.store(true, Relaxed);
            match collected {
                Ok(v) => Ok((v["res"].clone(), Some(gate))),
                Err(SignalFailure::LiveHintRetry) => Err(crate::relay::live_hint_retry_error()),
                Err(SignalFailure::Other(e)) => Err(e),
            }
        }
    }
}

fn http_post(addr: &str, path: &str, body: &str) -> Result<serde_json::Value> {
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
    let mut tcp = None;
    let mut last_err = None;
    for sa in addrs {
        match TcpStream::connect_timeout(&sa, Duration::from_secs(5)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut s = tcp.ok_or_else(|| {
        last_err
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow!("endereço inválido"))
    })?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut resp = String::new();
    s.take(256 * 1024).read_to_string(&mut resp)?;
    let json = resp
        .split_once("\r\n\r\n")
        .map(|x| x.1)
        .context("resposta HTTP inválida")?;
    Ok(serde_json::from_str(json)?)
}

/// One connection attempt (Err carries why + "was live": a frame delivered to
/// the slot, on both LAN and Internet) plus the presence classification
/// it produced (`None` on LAN), computed from the shared gate after signaling/media.
fn session(
    ctx: &Ctx,
    link: &Link,
    name: &str,
    brokers: &[String],
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
) -> (
    std::result::Result<(), (End, bool)>,
    Option<crate::relay::RoomDecision>,
) {
    let gate_for_decision = gate.clone();
    let (res, absence_eligible) = session_inner(ctx, link, name, brokers, gate);
    let raw_decision = gate_for_decision.map(|g| {
        g.lock()
            .unwrap()
            .decision(crate::platform::clock::now_secs())
    });
    let decision = presence_decision_for_attempt(&ctx.target, &res, raw_decision, absence_eligible);
    (res, decision)
}

/// Production viewer config: H.264 High 4.2 (both constraint patterns)
/// with Opus audio and tight reordering for low latency. BWE/pacing are
/// sender-side on the host (`rtc::host_rtc_config`); this receiver side
/// carries its half of TWCC/NACK/RTX by negotiation: the str0m defaults
/// offer `transport-cc`/`nack` rtcp-fb and RTX `apt=` resend payloads
/// for video, and the receiver answers with TWCC arrival feedback and
/// NACK resend requests automatically once negotiated. Pinned together
/// with the host answer by `rtc`'s production-negotiation test.
pub(crate) fn viewer_rtc_config() -> RtcConfig {
    let mut rtc_cfg = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        // A lost audio packet held everything back for 15 packets (~300 ms): Opus PLC covers the gap.
        .set_reordering_size_audio(2)
        .set_reordering_timeout_audio(Some(Duration::from_millis(40)))
        // Tighter video reordering (default 30 packets can stall low-latency streams on a single drop).
        .set_reordering_size_video(8)
        .set_stats_interval(Some(Duration::from_secs(1)));
    // Offer the High 4.2 the host encoders emit (its answer keeps 64002a).
    crate::rtc::add_h264_high_4_2(&mut rtc_cfg);
    rtc_cfg
}

/// The media section of the production offer: one recvonly video
/// MID per sender track (2.1 contract, screen first, webcam
/// second) plus recvonly audio and the optional control channel.
/// The video sections carry their track/stream ids structured
/// (`tela-track`/`webcam-track` on stream `-`): when str0m writes
/// an `a=msid:` for a recvonly section the wire label comes from
/// here; when it does not, `offer_request_body` supplies the same
/// single label in text. Returns the MIDs in offer order and the
/// control channel id.
fn add_offer_media(api: &mut str0m::change::SdpApi<'_>) -> (Mid, Mid, Mid, ChannelId) {
    let screen_mid = api.add_media(
        MediaKind::Video,
        Direction::RecvOnly,
        Some("-".into()),
        Some("tela-track".into()),
        None,
    );
    let webcam_mid = api.add_media(
        MediaKind::Video,
        Direction::RecvOnly,
        Some("-".into()),
        Some("webcam-track".into()),
        None,
    );
    let amid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    let cid = api.add_channel(crate::rtc::DECODE_PRESSURE_CHANNEL_LABEL.into());
    (screen_mid, webcam_mid, amid, cid)
}

/// The request body for one built offer: `{"sdp": <native
/// SdpOffer>, "name": .., "t": ..}` — the same envelope the web
/// viewer sends, because the host deserializes the `sdp` property
/// AS an `SdpOffer` (`signal.rs` forwards `req.sdp.to_string()`,
/// `rtc::Hub::accept_offer` parses an `{type, sdp}` object; a raw
/// SDP string there fails with "oferta SDP inválida"). Only the
/// offer object's `sdp` text is touched (labelled by
/// `label_offer_video_tracks`, exactly one msid per video
/// section); the `pending` from `apply()` is never reconstructed,
/// so `accept_answer` consumes it intact.
fn offer_request_body(offer: &SdpOffer, name: &str, token: &str) -> serde_json::Value {
    let labelled = label_offer_video_tracks(&offer.to_string());
    let mut sdp = serde_json::to_value(offer).unwrap_or(serde_json::Value::Null);
    if !sdp.is_object() {
        sdp = serde_json::json!({});
    }
    sdp["sdp"] = serde_json::Value::String(labelled);
    if sdp.get("type").is_none() {
        sdp["type"] = serde_json::json!("offer");
    }
    serde_json::json!({ "sdp": sdp, "name": name, "t": token })
}

fn session_inner(
    ctx: &Ctx,
    link: &Link,
    name: &str,
    brokers: &[String],
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
) -> (std::result::Result<(), (End, bool)>, bool) {
    let mut absence_eligible = false;
    let res = session_inner_attempt(ctx, link, name, brokers, gate, &mut absence_eligible);
    (res, absence_eligible)
}

fn session_inner_attempt(
    ctx: &Ctx,
    link: &Link,
    name: &str,
    brokers: &[String],
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
    absence_eligible: &mut bool,
) -> std::result::Result<(), (End, bool)> {
    let sig = |e: anyhow::Error| {
        let detail = format!("{e:#}");
        if crate::relay::is_host_response_timeout(&e) {
            (End::SignalTimeout(detail), false)
        } else {
            (End::Signal(detail), false)
        }
    };
    prepare_attempt_phase(ctx);
    *ctx.attempt_meta.lock().unwrap() = AttemptMeta::default();
    ctx.dtls_connected.store(false, Relaxed);
    ctx.attempt_first_frame.store(false, Relaxed);
    let _timer = crate::prio::HighResTimer::acquire();
    let mut rtc = viewer_rtc_config().build(Instant::now());
    let gathered =
        crate::rtc::gather_candidates_managed(&mut rtc, offer_route(link)).map_err(sig)?;
    let (sockets, mappings) = gathered.into_parts();
    let local_v6 = sockets
        .iter()
        .any(|s| s.local_addr().is_ok_and(|a| a.is_ipv6()));
    let mut api = rtc.sdp_api();
    // One recvonly video MID per sender track (2.1 contract): screen
    // first, webcam second, labelled per section (`a=msid`) so the
    // sender assigns each MID to the right track even when it only
    // has one of them; a legacy sender fills just the first,
    // exactly as before.
    let (screen_mid, webcam_mid, amid, control_cid) = add_offer_media(&mut api);
    // Optional control channel (1.4): viewer -> host decode-pressure
    // signals for this peer only. A host that never opens it (pre-1.4
    // builds ignore the application section) changes nothing about the
    // media negotiation or the watch.
    let control_session = crate::relay::new_viewer_id().0;
    let pressure_link = PressureLink {
        cid: control_cid,
        sink: Arc::new(Mutex::new(PressureSink::new(control_session.clone()))),
    };
    // Focus asks ride the same control channel (2.2), under the same
    // per-session token (the sender binds each protocol separately).
    let focus_link = FocusLink {
        cid: pressure_link.cid,
        sink: Arc::new(Mutex::new(FocusSink::new(control_session))),
    };
    let (offer, pending) = api.apply().ok_or_else(|| sig(anyhow!("oferta vazia")))?;
    ctx.set(Phase::Connecting("Falando com quem transmite…".into()));
    let token = match link {
        Link::Lan { token, .. } | Link::Internet { token, .. } => token,
    };
    let body = offer_request_body(&offer, name, token);
    let (res, gate) = match signal(link, body, brokers, gate, &ctx.stop, &ctx.target) {
        Ok(v) => v,
        Err(e) => {
            // Cancellation outranks the prompt: closing the watch while a
            // Live hint lands must stop, not retry. The typed hint motive
            // otherwise survives as End::LiveHint for the prompt policy.
            return Err(if ctx.stop.load(Relaxed) {
                (End::Stopped, false)
            } else if crate::relay::is_live_hint_retry(&e) {
                (End::LiveHint, false)
            } else {
                *absence_eligible = absence_diagnosable(&ctx.target, Some(&e));
                sig(e)
            });
        }
    };
    if let Some(w) = res["wait"].as_str() {
        return Err((End::Wait(w.chars().take(80).collect()), false));
    }
    if let Some(e) = res["error"].as_str() {
        let msg = e.to_string();
        let end = match signal_cause_from_detail(&msg) {
            Some(SignalCause::SdpRejected) => End::SdpRejected(msg),
            Some(SignalCause::HostTimeout) => End::SignalTimeout(msg),
            None => End::Refused(msg),
        };
        return Err((end, false));
    }
    let remote_v6 = res["answer"]["sdp"].as_str().is_some_and(sdp_has_ipv6);
    let answer: SdpAnswer = serde_json::from_value(res["answer"].clone())
        .map_err(|e| (End::SdpRejected(format!("SDP: {e}")), false))?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .map_err(|e| (End::SdpRejected(format!("SDP: {e}")), false))?;
    {
        let mut meta = ctx.attempt_meta.lock().unwrap();
        meta.sdp_authenticated = true;
        meta.local_v6 = local_v6;
        meta.remote_v6 = remote_v6;
    }
    if ctx.stop.load(Relaxed) {
        return Err((End::Stopped, false));
    }
    // MID -> track from the answer's own labels (mirrored msid),
    // falling back to offered order (screen, webcam) for unlabelled
    // legacy answers.
    let answer_sdp = res["answer"]["sdp"].as_str().unwrap_or_default();
    let sections = parse_answer_video_sections(answer_sdp);
    let track_mids = assign_answer_tracks(&sections, [screen_mid, webcam_mid]);
    if answer_sections_screen_absent(&sections) {
        ctx.screen_absent.store(true, Relaxed);
        // SDP-confirmed absence is the earliest fallback trigger:
        // move the standalone claim before the sink registers, so
        // the webcam is offered (and budget-protected) as primary
        // from the first session ask, not only after 3 s in `run`
        // (whose first-confirmation edge this store already took).
        ctx.claim_webcam_primary();
    }
    ctx.set(Phase::Connecting("Abrindo conexão direta…".into()));
    // Register this session's focus sink: desired layers from any
    // earlier click are re-offered under the fresh session.
    ctx.focus_state
        .lock()
        .unwrap()
        .register_sink(focus_link.sink.clone());
    let result = run(
        ctx,
        rtc,
        sockets,
        track_mids,
        amid,
        local_v6,
        remote_v6,
        matches!(link, Link::Internet { .. }),
        gate,
        pressure_link,
        focus_link.clone(),
        mappings,
    );
    ctx.focus_state
        .lock()
        .unwrap()
        .unregister_sink(&focus_link.sink);
    result
}

fn note_gate_media(gate: &Option<Arc<Mutex<crate::relay::PresenceGate>>>, last: &mut Instant) {
    if let Some(gate) = gate
        && last.elapsed() >= Duration::from_secs(1)
    {
        gate.lock()
            .unwrap()
            .note_media(crate::platform::clock::now_secs());
        *last = Instant::now();
    }
}

/// One decoded-channel item: the AU, its media-timeline ms (for
/// the timed buffer), and its shared raw RTP identity (for the
/// focus measurement; `None` only on paths without RTP).
type AuItem = (Arc<[u8]>, Option<i64>, Option<crate::stats::AuIdentity>);

/// Applies one completed focus record to a track's stats slot:
/// the latency lands in the bucket the sender classified, and
/// the pending label clears. Called from whichever thread
/// received the last of the three completion inputs (decode
/// thread on the matching decoded frame, or network thread on
/// the ack/classification that arrives after it).
fn apply_focus_record(stats: &Arc<Mutex<WatchStats>>, rec: &crate::stats::FocusRecord) {
    let mut st = stats.lock().unwrap();
    match rec.wait {
        Some(crate::stats::FocusWait::Immediate) => {
            st.focus_latency_immediate = Some(rec.latency);
        }
        Some(crate::stats::FocusWait::Limited) => {
            st.focus_latency_limited = Some(rec.latency);
        }
        None => {}
    }
    st.focus_pending.clear();
}

/// Spawns one track's decode thread on its first AU (lazy: a
/// screen-only sender never pays for a second hardware decoder).
/// The deliver closure stamps the shared latency tracker, completes
/// any sender-acked focus switch on this track's first decoded
/// frame, and mirrors entry/resume into both the track stats and
/// the aggregate watch stats.
#[allow(clippy::too_many_arguments)]
fn spawn_track_decoder(
    ctx: &Ctx,
    kind: TrackKind,
    rx: std::sync::mpsc::Receiver<AuItem>,
    flag: Arc<AtomicBool>,
    last_frame: Arc<Mutex<Option<Instant>>>,
    pressure_sink: Arc<Mutex<PressureSink>>,
    internet: bool,
) -> std::result::Result<JoinHandle<()>, (End, bool)> {
    let handle = ctx.tracks[kind.idx()].clone();
    let (frame, track_stats, agg_stats, phase, tracker, stop, connection, repaint, focus_state) = (
        handle.frame.clone(),
        handle.stats.clone(),
        ctx.stats.clone(),
        ctx.phase.clone(),
        ctx.tracker.clone(),
        ctx.stop.clone(),
        ctx.connection.clone(),
        ctx.repaint.clone(),
        ctx.focus_state.clone(),
    );
    std::thread::Builder::new()
        .name(format!("instscreen-decode-{}", kind.key()))
        .spawn(move || {
            let snapshot_focus = focus_state.clone();
            decode_loop_inner(
                rx,
                track_stats.clone(),
                repaint,
                handle.need_kf.clone(),
                VIEWER_BUFFER_DELAY,
                Some(pressure_sink),
                Some(handle.paused.clone()),
                move |snapshot| {
                    // Per-AU decode snapshot (cost/identity/seq/fps
                    // bound at decode time): retained by the focus
                    // state for pairing with budget evidence in
                    // either arrival order. Carries no layer claim
                    // -- only the sender's evidence can prove one.
                    snapshot_focus
                        .lock()
                        .unwrap()
                        .note_decode_snapshot(kind, snapshot);
                },
                move |f, identity| {
                    if stop.load(Relaxed) {
                        return;
                    }
                    let now = Instant::now();
                    note_track_frame_delivered(
                        internet,
                        &frame,
                        &phase,
                        &tracker,
                        &flag,
                        &connection,
                        f,
                        now,
                    );
                    // Focus measurement: this decoded frame is a
                    // candidate by AU identity. It completes the
                    // pending switch only when the sender's final
                    // classification and delivery ack name this
                    // exact AU -- low frames decoded during the
                    // wait never match that identity. Budget layer
                    // provenance deliberately does NOT ride this
                    // path: it comes from solicited budget evidence
                    // paired with the decode snapshot (above).
                    {
                        let mut focus_state = focus_state.lock().unwrap();
                        if let Some(rec) =
                            focus_state
                                .tracker
                                .on_decoded_frame(kind.key(), identity, now)
                        {
                            drop(focus_state);
                            apply_focus_record(&track_stats, &rec);
                        }
                    }
                    let (entry, resume) = {
                        let t = tracker.lock().unwrap();
                        (t.entry_latency(), t.resume_latency())
                    };
                    {
                        let mut st = agg_stats.lock().unwrap();
                        st.entry_latency = entry;
                        st.resume_latency = resume;
                    }
                    *last_frame.lock().unwrap() = Some(now);
                },
            )
        })
        .map_err(|e| (End::Signal(e.to_string()), false))
}

/// Cause selected by the session loop at the point that actually knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunFailure {
    /// ICE did not connect within the setup window.
    IceTimeout,
    /// ICE disconnected for the grace period (or entered Failed).
    IceLost,
    /// ICE stayed connected but no frame reached the slot (video watchdog).
    VideoStall,
    /// Local/transport error that does not demonstrate an ICE timeout.
    Transport,
}

fn ice_disconnect_expired(disconnected_at: Option<Instant>, now: Instant) -> bool {
    disconnected_at.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(4))
}

fn attempt_end(
    internet: bool,
    connected: bool,
    failure: RunFailure,
    local_v6: bool,
    remote_v6: bool,
) -> End {
    match failure {
        RunFailure::IceTimeout | RunFailure::IceLost if internet => End::Ice {
            local_v6,
            remote_v6,
        },
        RunFailure::VideoStall => End::Stalled,
        RunFailure::Transport if internet => End::Transport,
        _ if connected => End::Dropped,
        _ => End::Ice {
            local_v6,
            remote_v6,
        },
    }
}

fn video_watchdog_expired(
    _internet: bool,
    connected: bool,
    ice_disconnected: bool,
    idle_since: Option<Instant>,
    now: Instant,
) -> bool {
    connected
        && !ice_disconnected
        && idle_since.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(10))
}

/// True when this watch has at least one present track and every present track
/// is currently paused by the decode budget: no media is expected, so the
/// video stall watchdog must not interpret the intentional pause as loss.
fn stream_paused_by_budget(tracks: &[TrackHandle; 2]) -> bool {
    let mut any_present = false;
    for track in tracks {
        if track.present() {
            any_present = true;
            if !track.paused() {
                return false;
            }
        }
    }
    any_present
}

/// Advances the watchdog's pause state for one loop turn. While all present
/// tracks are budget-paused, and on the turn they resume, the idle clock is
/// refreshed so the pause duration is not counted as stall and the resume
/// gets a fresh 10 s grace window.
fn budget_pause_watchdog_step(
    tracks: &[TrackHandle; 2],
    last_frame_at: &Arc<Mutex<Option<Instant>>>,
    was_paused: &mut bool,
    now: Instant,
) -> bool {
    let paused = stream_paused_by_budget(tracks);
    if paused || *was_paused {
        *last_frame_at.lock().unwrap() = Some(now);
    }
    *was_paused = paused;
    paused
}

fn video_watchdog_expired_with_pause(
    internet: bool,
    connected: bool,
    ice_disconnected: bool,
    idle_since: Option<Instant>,
    now: Instant,
    budget_paused: bool,
) -> bool {
    !budget_paused && video_watchdog_expired(internet, connected, ice_disconnected, idle_since, now)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn run(
    ctx: &Ctx,
    mut rtc: str0m::Rtc,
    sockets: Vec<UdpSocket>,
    track_mids: Vec<(TrackKind, Mid)>,
    amid: Mid,
    local_v6: bool,
    remote_v6: bool,
    // Internet: Live and the returned bool come from a delivered frame, not ICE.
    internet: bool,
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
    pressure_link: PressureLink,
    focus_link: FocusLink,
    // Router mappings stay alive until this session loop exits (including errors/cancel).
    _mappings: Vec<crate::netcheck::PortMappingGuard>,
) -> std::result::Result<(), (End, bool)> {
    let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
    let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
        .iter()
        .filter_map(|s| s.local_addr().ok().map(|a| (a, s.clone())))
        .collect();
    let (tx, rx) = channel::<(crate::rtc::PacketBuf, SocketAddr, SocketAddr)>();
    crate::rtc::spawn_udp_readers(&sockets, move |d, s, t| tx.send((d, s, t)).is_ok())
        .map_err(|e| (End::Signal(format!("{e:#}")), false))?;

    // Decode off the network thread, one channel + keyframe flag per
    // track (2.2); a full channel drops the AU and asks for a
    // keyframe on that track. Capacity matches the timed buffer's
    // item bound (see VIDEO_CHANNEL_CAPACITY). Decode threads spawn
    // lazily on each track's first AU (see `spawn_track_decoder`).
    // (access unit, media-timeline ms): each decode thread spaces
    // releases by its track's media clock, not by arrival.
    let mut vtx: [Option<std::sync::mpsc::SyncSender<AuItem>>; 2] = [None, None];
    let mut vrx: [Option<std::sync::mpsc::Receiver<AuItem>>; 2] = [None, None];
    for slot in vtx.iter_mut().zip(vrx.iter_mut()) {
        let (txv, rxv) = sync_channel::<AuItem>(VIDEO_CHANNEL_CAPACITY);
        *slot.0 = Some(txv);
        *slot.1 = Some(rxv);
    }
    let mut decoders: [Option<JoinHandle<()>>; 2] = [None, None];
    let mut decoder_dead = [false, false];
    // Set by the decode thread when a frame reaches the slot this attempt;
    // shared with the UI checklist so each attempt starts at 0% without
    // clearing the separate last-frame latch used for transient retention.
    let frame_delivered_flag = ctx.attempt_first_frame.clone();
    // Last frame handed to the slot this attempt (stall watchdog below).
    let last_frame_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let mut watchdog_was_paused = false;
    let mut pressure_open = false;
    let audio = Playback::start(ctx.volume.clone(), crate::playback::STREAM)
        .map_err(|e| eprintln!("[watch] sem áudio: {e:#}"))
        .ok();
    // This watch is one origin: its Opus is source 0 of its own mix,
    // at unity per-source gain (the per-origin gain rides the volume
    // atomic above; the app composes multi-origin audibility).
    if let Some(out) = audio.as_ref() {
        out.set_source_gain(0, 1.0);
    }
    let mut opus = rusty_opus::OpusDecoder::new(48_000, 2).ok();
    let mut pcm = vec![0f32; 5760 * 2];

    let started = Instant::now();
    // Kick str0m's ICE agent immediately so connectivity checks don't stall waiting for the first
    // rx timeout / stats tick.
    if rtc.handle_input(Input::Timeout(started)).is_err() {
        drop(vtx);
        for d in decoders.iter_mut() {
            if let Some(d) = d.take() {
                let _ = d.join();
            }
        }
        return Err((
            attempt_end(internet, false, RunFailure::Transport, local_v6, remote_v6),
            false,
        ));
    }
    let mut connected = false;
    let mut connected_at: Option<Instant> = None;
    let mut disconnected_at: Option<Instant> = None;
    let kf_instant = Instant::now() - Duration::from_secs(10);
    let mut last_kf = [kf_instant, kf_instant];
    let mut bytes = 0u64;
    let mut track_bytes = [0u64; 2];
    let mut media_cursor = [MediaCursor::default(), MediaCursor::default()];
    // This connection attempt's focus session token (immutable in
    // the sink): stamped into every received AU's identity.
    let focus_session: Arc<str> = focus_link.sink.lock().unwrap().session.clone().into();
    // Room decode budget (R1): this session publishes into the
    // shared registry (see `Ctx::budget`); stale pauses from a
    // previous session of this watch never carry over — the new
    // decoders start unpaused and the first evaluation reapplies
    // whatever the room plan says. Presence and the measured-cost
    // fields are likewise this attempt's alone: nothing from the
    // dead session (its fps, latest cost or frame counter) may
    // be republished before this session's own decode produces
    // fresh snapshots.
    for track in &ctx.tracks {
        track.paused.store(false, Relaxed);
        track.need_kf.store(false, Relaxed);
        track.present.store(false, Relaxed);
        let mut st = track.stats.lock().unwrap();
        st.decode_latest = None;
        st.decode_latest_seq = 0;
        st.fps = 0.0;
        st.decoder_frames = 0;
    }
    // Session token (0 when the watch was already dropped): only
    // publishes under the active token count, and a dropped
    // watch's late begin never reactivates its account.
    let budget_session = ctx.budget.begin_owner_session(&ctx.budget_owner);
    let mut mark = Instant::now();
    let mut last_gate_media = Instant::now() - Duration::from_secs(10);
    let result = loop {
        if ctx.stop.load(Relaxed) {
            crate::rtc::say_goodbye(&mut rtc, &sock_map);
            break Err((End::Stopped, connected));
        }
        let timeout = loop {
            let out = match rtc.poll_output() {
                Ok(o) => o,
                Err(_) => break None,
            };
            match out {
                Output::Timeout(t) => break Some(t),
                Output::Transmit(t) => {
                    if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(e) => match e {
                    // The transmitter said goodbye: leave the frozen image now.
                    Event::Closed => break None,
                    Event::Connected => {
                        if !connected {
                            connected_at = Some(Instant::now());
                        }
                        connected = true;
                        note_connected(ctx);
                        disconnected_at = None;
                    }
                    Event::MediaAdded(m) if track_mids.iter().any(|(_, mid)| *mid == m.mid) => {
                        if let Some((kind, _)) = track_mids.iter().find(|(_, mid)| *mid == m.mid) {
                            ctx.tracks[kind.idx()].present.store(true, Relaxed);
                        }
                    }
                    Event::MediaData(d) if track_mids.iter().any(|(_, mid)| *mid == d.mid) => {
                        note_gate_media(&gate, &mut last_gate_media);
                        bytes += d.data.len() as u64;
                        let (kind, _) = track_mids
                            .iter()
                            .find(|(_, mid)| *mid == d.mid)
                            .expect("checked");
                        let idx = kind.idx();
                        ctx.tracks[idx].present.store(true, Relaxed);
                        track_bytes[idx] += d.data.len() as u64;
                        // Lazy decode thread on this track's first AU.
                        if decoders[idx].is_none() && !decoder_dead[idx] {
                            match vrx[idx].take() {
                                Some(rx_track) => match spawn_track_decoder(
                                    ctx,
                                    *kind,
                                    rx_track,
                                    frame_delivered_flag.clone(),
                                    last_frame_at.clone(),
                                    pressure_link.sink.clone(),
                                    internet,
                                ) {
                                    Ok(handle) => decoders[idx] = Some(handle),
                                    Err(e) => {
                                        decoder_dead[idx] = true;
                                        let _ = e;
                                    }
                                },
                                None => decoder_dead[idx] = true,
                            }
                        }
                        if !d.contiguous && !decoder_dead[idx] {
                            ctx.tracks[idx].need_kf.store(true, Relaxed);
                        }
                        if !decoder_dead[idx]
                            && let Some(tx_track) = vtx[idx].as_ref()
                        {
                            let (media_ms, rtp_ticks) =
                                media_cursor[idx].stamp_full(d.time.numer(), d.time.denom());
                            // Focus AU identity (2.2): session + track +
                            // the raw RTP timestamp carried through the
                            // channel and timed buffer to the decoded
                            // frame. Only a 90 kHz video timeline can
                            // match the sender's transmitted values.
                            let identity =
                                (d.time.denom() == 90_000).then(|| crate::stats::AuIdentity {
                                    session: focus_session.clone(),
                                    key: kind.key(),
                                    rtp_ticks,
                                });
                            match tx_track.try_send((d.data, Some(media_ms), identity)) {
                                Ok(()) => {}
                                Err(TrySendError::Full(_)) => {
                                    ctx.tracks[idx].need_kf.store(true, Relaxed)
                                }
                                Err(TrySendError::Disconnected(_)) => {
                                    decoder_dead[idx] = true;
                                    ctx.tracks[idx].need_kf.store(false, Relaxed);
                                }
                            }
                        }
                    }
                    Event::MediaData(d) if d.mid == amid => {
                        note_gate_media(&gate, &mut last_gate_media);
                        bytes += d.data.len() as u64;
                        if let (Some(dec), Some(out)) = (opus.as_mut(), audio.as_ref()) {
                            if !d.contiguous
                                && let Ok(n) = dec.decode(&[], 960, &mut pcm)
                            {
                                out.push_from(0, &pcm[..n * 2]);
                            }
                            if let Ok(n) = dec.decode(&d.data, 5760, &mut pcm) {
                                out.push_from(0, &pcm[..n * 2]);
                            }
                        }
                    }
                    Event::PeerStats(s) => {
                        let mut st = ctx.stats.lock().unwrap();
                        if let Some(pair) = &s.selected_candidate_pair {
                            if let Some(r) = pair.current_round_trip_time {
                                st.rtt_ms = Some(r.as_millis() as u32);
                            }
                            st.route = crate::rtc::route_label(pair.local.addr, pair.remote.addr);
                        }
                        if let Some(r) = s.rtt {
                            st.rtt_ms = Some(r.as_millis() as u32);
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
                        if id == pressure_link.cid
                            && label == crate::rtc::DECODE_PRESSURE_CHANNEL_LABEL =>
                    {
                        pressure_open = true;
                    }
                    Event::ChannelClose(id) if id == pressure_link.cid => {
                        pressure_open = false;
                        // Mesmo canal do foco (R5): canal fechado
                        // suspende as consultas de orçamento -- a
                        // fila pendente cai aqui e a publicação não
                        // oferece outras enquanto fechado/ausente
                        // (canal legado nunca abre: fila vazia, sem
                        // rajada ao abrir). Fila de clique e pressão
                        // mantêm a semântica anterior.
                        focus_link.sink.lock().unwrap().clear_budget_queries();
                    }
                    Event::ChannelData(d) if d.id == focus_link.cid => {
                        // Sender acks for focus asks (2.2): the final
                        // classification and the delivery confirmation
                        // naming one exact AU identity, both bound to
                        // (session, generation, track). They may land
                        // before or after that AU's decoded frame;
                        // whichever input arrives last completes the
                        // measurement HERE, at the retained decoded
                        // instant. Stale generations/sessions are
                        // ignored by the tracker.
                        let session_ok = focus_link.sink.lock().unwrap().session.clone();
                        if let Some(class) = crate::rtc::parse_focus_class(&d.data, d.binary) {
                            if class.session == session_ok {
                                let kind = match class.track {
                                    crate::media::encoder::Track::Screen => TrackKind::Screen,
                                    crate::media::encoder::Track::Webcam => TrackKind::Webcam,
                                };
                                let mut focus_state = ctx.focus_state.lock().unwrap();
                                let accepted = focus_state
                                    .tracker
                                    .accepts_classified(class.generation, kind.key());
                                if let Some(rec) = focus_state.tracker.note_classified(
                                    class.generation,
                                    kind.key(),
                                    class.wait,
                                ) {
                                    drop(focus_state);
                                    apply_focus_record(&ctx.tracks[kind.idx()].stats, &rec);
                                } else if accepted {
                                    ctx.tracks[kind.idx()].stats.lock().unwrap().focus_pending =
                                        class.wait.as_str().to_string();
                                }
                            }
                        } else if let Some(ev) =
                            crate::rtc::parse_budget_evidence(&d.data, d.binary)
                            && ev.session == session_ok
                        {
                            // Budget evidence (renewable, solicited):
                            // the sender names the real layer of the
                            // last AU it actually wrote. Paired by
                            // exact identity with the decode snapshot
                            // of that AU (either arrival order) it
                            // becomes the track's proven sample.
                            // Deliberately NOT fed to the click
                            // tracker: an evidence answer can never
                            // complete (or widen) a click measure.
                            let kind = match ev.track {
                                crate::media::encoder::Track::Screen => TrackKind::Screen,
                                crate::media::encoder::Track::Webcam => TrackKind::Webcam,
                            };
                            let identity = crate::stats::AuIdentity {
                                session: Arc::from(ev.session.as_str()),
                                key: kind.key(),
                                rtp_ticks: ev.rtp_ticks,
                            };
                            ctx.focus_state
                                .lock()
                                .unwrap()
                                .note_budget_evidence(kind, identity, ev.layer);
                        } else if let Some(del) =
                            crate::rtc::parse_focus_delivered(&d.data, d.binary)
                            && del.session == session_ok
                        {
                            let kind = match del.track {
                                crate::media::encoder::Track::Screen => TrackKind::Screen,
                                crate::media::encoder::Track::Webcam => TrackKind::Webcam,
                            };
                            let identity = crate::stats::AuIdentity {
                                session: Arc::from(del.session.as_str()),
                                key: kind.key(),
                                rtp_ticks: del.rtp_ticks,
                            };
                            // Click ack ONLY: it completes (or not)
                            // the latency measure via the tracker.
                            // It deliberately does not label any
                            // budget sample -- that provenance comes
                            // solely from solicited budget evidence.
                            let mut focus_state = ctx.focus_state.lock().unwrap();
                            if let Some(rec) = focus_state.tracker.note_delivered(
                                del.generation,
                                kind.key(),
                                identity,
                            ) {
                                drop(focus_state);
                                apply_focus_record(&ctx.tracks[kind.idx()].stats, &rec);
                            }
                        }
                    }
                    _ => {}
                },
            }
        };
        // Decode-pressure signaling (1.4): send the decode thread's latest
        // tracker edge once the control channel is open. The sink lock is
        // only held to snapshot/mark the tiny message, never across the
        // channel write; a refused write leaves the same message pending
        // for the next pass. No channel (unsupported host) means the
        // watch proceeds exactly as before, ungated.
        if pressure_open {
            let out = pressure_link.sink.lock().unwrap().pending();
            if let Some(out) = out {
                let accepted = match rtc.channel(pressure_link.cid) {
                    Some(mut ch) => ch.write(false, out.text.as_bytes()).unwrap_or(false),
                    None => false,
                };
                if accepted {
                    pressure_link.sink.lock().unwrap().mark_sent(&out);
                }
            }
            // Focus asks (2.2): flush the queued alta/baixa pair (and
            // any budget reduction) in order; a refused write leaves
            // the same message at the queue head for the next pass.
            for _ in 0..8 {
                let out = focus_link.sink.lock().unwrap().pending();
                let Some(out) = out else { break };
                let accepted = match rtc.channel(focus_link.cid) {
                    Some(mut ch) => ch.write(false, out.text.as_bytes()).unwrap_or(false),
                    None => false,
                };
                if !accepted {
                    break;
                }
                focus_link.sink.lock().unwrap().mark_sent(&out);
            }
            // Budget-evidence queries (1 Hz from the publish pass):
            // same discipline, own queue/seq space. An old sender
            // simply ignores them (unknown wire prefix), and this
            // viewer then stays unproven -- conservative, never
            // fabricated.
            for _ in 0..8 {
                let out = focus_link.sink.lock().unwrap().pending_budget();
                let Some(out) = out else { break };
                let accepted = match rtc.channel(focus_link.cid) {
                    Some(mut ch) => ch.write(false, out.text.as_bytes()).unwrap_or(false),
                    None => false,
                };
                if !accepted {
                    break;
                }
                focus_link.sink.lock().unwrap().mark_budget_sent(&out);
            }
        }
        let Some(timeout) = timeout else {
            break Err((
                attempt_end(
                    internet,
                    connected,
                    RunFailure::Transport,
                    local_v6,
                    remote_v6,
                ),
                connected,
            ));
        };
        let now = Instant::now();
        let watchdog_paused =
            budget_pause_watchdog_step(&ctx.tracks, &last_frame_at, &mut watchdog_was_paused, now);
        if ice_disconnect_expired(disconnected_at, now) {
            break Err((
                attempt_end(
                    internet,
                    connected,
                    RunFailure::IceLost,
                    local_v6,
                    remote_v6,
                ),
                connected,
            ));
        }
        if !connected && now.saturating_duration_since(started) > Duration::from_secs(20) {
            break Err((
                attempt_end(internet, false, RunFailure::IceTimeout, local_v6, remote_v6),
                false,
            ));
        }
        // Stall watchdog (Internet and LAN): ICE can stay connected while no
        // frame reaches the slot — host frozen sending, or the decode thread
        // dead (decoder_dead stops the handoff). A static screen resends every
        // 200 ms, so 10 s without a delivered frame is a drop even though ICE
        // never disconnected; LAN also must not sit in 2.2 forever awaiting a
        // first frame. Ending the session respawns the decoder and re-enters
        // the wait/retry policy, which stamps resume on delivery. The session
        // loop selects `End::Stalled` (not an ICE failure) here.
        // While ICE reported Disconnected its 4 s reconnection grace owns the
        // outcome: the video watchdog must not cut that grace short.
        let idle_since = (*last_frame_at.lock().unwrap()).or(connected_at);
        if video_watchdog_expired_with_pause(
            internet,
            connected,
            disconnected_at.is_some(),
            idle_since,
            now,
            watchdog_paused,
        ) {
            break Err((
                attempt_end(
                    internet,
                    connected,
                    RunFailure::VideoStall,
                    local_v6,
                    remote_v6,
                ),
                connected,
            ));
        }
        for kind in [TrackKind::Screen, TrackKind::Webcam] {
            let idx = kind.idx();
            let Some((_, mid)) = track_mids.iter().find(|(k, _)| *k == kind) else {
                continue;
            };
            if connected
                && !decoder_dead[idx]
                && ctx.tracks[idx].need_kf.load(Relaxed)
                && last_kf[idx].elapsed() > Duration::from_millis(500)
                && let Some(mut w) = rtc.writer(*mid)
                && w.request_keyframe(None, KeyframeRequestKind::Pli).is_ok()
            {
                ctx.tracks[idx].need_kf.store(false, Relaxed);
                last_kf[idx] = Instant::now();
            }
        }
        // Webcam-only origin: once connected and the webcam track is
        // producing while the screen track never appeared, the
        // screen section is demonstrably unfilled — hide its cell.
        if connected
            && ctx.tracks[TrackKind::Webcam.idx()].present()
            && !ctx.tracks[TrackKind::Screen.idx()].present()
            && connected_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(3))
            && !ctx.screen_absent.swap(true, Relaxed)
        {
            // First confirmation: a standalone watch moves its
            // protected primary to the webcam (room watches are
            // corrected by the UI sync instead).
            ctx.claim_webcam_primary();
        }
        if mark.elapsed() >= Duration::from_secs(1) {
            let elapsed = mark.elapsed();
            // Per-track kbps into each track's own stats.
            for kind in [TrackKind::Screen, TrackKind::Webcam] {
                let idx = kind.idx();
                ctx.tracks[idx].stats.lock().unwrap().kbps =
                    (track_bytes[idx] as f64 * 8.0 / 1000.0 / elapsed.as_secs_f64()) as u32;
                track_bytes[idx] = 0;
            }
            // Room decode budget (R1, was per-watch 2.2): publish
            // this origin's tracks into the shared registry — the
            // plan sums every origin of the room view, sheds every
            // thumbnail before the single explicitly focused pair,
            // and only reduces that focus as the last resort. The
            // protected track is the budget's explicit focus key
            // (the UI's visual selection), NOT this watch's desired
            // layers: after a budget reduction lowers the focused
            // track to its low layer, a desired-derived protection
            // would vanish on this next pass and the focused pair
            // could be paused as a thumbnail. The budget applies
            // the explicit key under its own lock at publish time
            // (overriding the flag sent here), so a focus swap
            // racing this pass is still honored atomically.
            // A paused track decodes nothing and reports fps 0;
            // the budget bills previously paused keys at their
            // last real fps so the pause cannot fake recovery.
            let own_key = |kind: TrackKind| format!("{}{}", ctx.budget_owner, kind.key());
            let mut queried_kinds: Vec<TrackKind> = Vec::new();
            let costs: Vec<crate::stats::TrackCost> = [TrackKind::Screen, TrackKind::Webcam]
                .into_iter()
                .filter_map(|kind| {
                    // One coherent read per track, nested focus ->
                    // stats: the proven pairing (sender budget
                    // evidence for that exact AU identity, with
                    // THAT AU's snapshot cost/fps/seq) and the
                    // current aggregate cost (newest decoded
                    // snapshot, correlated or not, vs the metrics
                    // poll latest by seq -- see `published_decode_ms`)
                    // come from the SAME focus-state read. The
                    // budget lock is NOT
                    // taken here: `publish` applies the explicit
                    // focus key under its own lock after these
                    // guards are dropped (lock order budget ->
                    // focus, never the reverse), so `is_focus` is a
                    // placeholder the budget overwrites.
                    let paused = ctx.tracks[kind.idx()].paused.load(Relaxed);
                    let focus_state = ctx.focus_state.lock().unwrap();
                    let proven = focus_state.proven_snapshot_of(kind);
                    let latest = focus_state.latest_snapshot_of(kind);
                    let st = ctx.tracks[kind.idx()].stats.lock().unwrap();
                    (ctx.tracks[kind.idx()].present() || st.decoder_frames > 0).then(|| {
                        queried_kinds.push(kind);
                        crate::stats::TrackCost {
                            key: own_key(kind),
                            is_focus: false,
                            // Current aggregate cost, separated
                            // from the per-AU proof below (R6):
                            // the newer of the retained current
                            // snapshot (correlated or not) and
                            // the metrics poll's latest sample
                            // by seq -- a stale snapshot never
                            // shadows a recent uncovered output,
                            // and a cost-less latest output
                            // conserves the last current cost.
                            decode_ms: published_decode_ms(
                                latest.as_ref(),
                                st.decode_latest,
                                st.decode_latest_seq,
                            ),
                            fps: if paused { 0.0 } else { st.fps as f64 },
                            proven,
                        }
                    })
                })
                .collect();
            // Renewable budget proof: ask the sender (once per
            // published track per publish pass, ~1 Hz) to name the
            // layer of the last AU it actually wrote. The answer
            // pairs with a decoded snapshot by exact identity in
            // either arrival order; a lost answer or a lost proof
            // AU is superseded by the next pass's answer instead
            // of wedging recovery forever. While the control
            // channel is closed/absent the offers are suspended
            // outright (R5; the sink also coalesces to at most
            // two pending per track), so a legacy sender without
            // the channel never accumulates a queue.
            if pressure_open {
                let mut sink = focus_link.sink.lock().unwrap();
                for kind in &queried_kinds {
                    sink.offer_budget_query(*kind);
                }
            }
            let plan = ctx.budget.publish(&ctx.budget_owner, budget_session, costs);
            // Atomic apply: session/seq/epoch validated under the
            // budget lock with the pauses and the reduce/restore
            // effect inside the same transition. A stale plan is
            // rejected whole; flags converge on the next publish.
            let _ = apply_budget_plan(
                &ctx.budget,
                &ctx.budget_owner,
                budget_session,
                &plan,
                &ctx.tracks,
                &ctx.focus_state,
            );
            // Aggregate stats mirror the primary (screen, else
            // webcam) track, preserving route/budget fields.
            let primary = if ctx.tracks[TrackKind::Screen.idx()].stats.lock().unwrap().w > 0 {
                TrackKind::Screen
            } else {
                TrackKind::Webcam
            };
            let primary_stats = ctx.tracks[primary.idx()].stats.lock().unwrap().clone();
            let mut st = ctx.stats.lock().unwrap();
            let (route, rtt_ms) = (st.route.clone(), st.rtt_ms);
            *st = primary_stats;
            st.route = route;
            st.rtt_ms = rtt_ms;
            st.kbps = (bytes as f64 * 8.0 / 1000.0 / elapsed.as_secs_f64()) as u32;
            st.decode_pressure = ctx
                .tracks
                .iter()
                .any(|t| t.stats.lock().unwrap().decode_pressure);
            st.decode_budget_level = match plan.level {
                crate::stats::DecodeLevel::Normal => "normal".to_string(),
                crate::stats::DecodeLevel::ThumbnailsPaused => "miniaturas pausadas".to_string(),
                crate::stats::DecodeLevel::FocusReduced => "foco reduzido".to_string(),
            };
            st.decode_total_ms_per_sec = plan.total_ms_per_sec;
            (bytes, mark) = (0, Instant::now());
        }
        let now = Instant::now();
        if now >= timeout {
            if rtc.handle_input(Input::Timeout(now)).is_err() {
                break Err((
                    attempt_end(
                        internet,
                        connected,
                        RunFailure::Transport,
                        local_v6,
                        remote_v6,
                    ),
                    connected,
                ));
            }
            continue;
        }
        let wait = timeout
            .saturating_duration_since(now)
            .min(Duration::from_millis(100));
        let ok = match rx.recv_timeout(wait) {
            Ok(first) => {
                let batch_now = Instant::now();
                let mut cur = Some(first);
                let mut batch = 0usize;
                let mut all_ok = true;
                while let Some((data, source, destination)) = cur {
                    if let Ok(contents) = (&*data).try_into() {
                        let input = Input::Receive(
                            batch_now,
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination,
                                contents,
                            },
                        );
                        if rtc.accepts(&input) && rtc.handle_input(input).is_err() {
                            all_ok = false;
                            break;
                        }
                    }
                    batch += 1;
                    if batch >= 32 {
                        break;
                    }
                    cur = rx.try_recv().ok();
                }
                if all_ok {
                    let after = Instant::now();
                    if after >= timeout && rtc.handle_input(Input::Timeout(after)).is_err() {
                        all_ok = false;
                    }
                }
                all_ok
            }
            Err(RecvTimeoutError::Timeout) => {
                rtc.handle_input(Input::Timeout(Instant::now())).is_ok()
            }
            Err(RecvTimeoutError::Disconnected) => false,
        };
        if !ok {
            break Err((
                attempt_end(
                    internet,
                    connected,
                    RunFailure::Transport,
                    local_v6,
                    remote_v6,
                ),
                connected,
            ));
        }
    };
    drop(vtx);
    for d in decoders.iter_mut() {
        if let Some(d) = d.take() {
            let _ = d.join();
        }
    }
    // Session boundary (R1): this attempt's decode accounts leave
    // the room registry and its publish token is revoked (a late
    // publish from this dying attempt is ignored), and no pause
    // outlives the session — a reconnect re-publishes and
    // re-evaluates from zero instead of inheriting stale costs or
    // a frozen thumbnail. The explicit focus claim is retained
    // for the same watch's next session.
    ctx.budget
        .remove_owner_session(&ctx.budget_owner, budget_session);
    for track in &ctx.tracks {
        track.paused.store(false, Relaxed);
    }
    match result {
        Ok(()) => Ok(()),
        Err((e, _)) => Err((e, frame_delivered_flag.load(Relaxed))),
    }
}

/// Native-viewer jitter buffer: hold encoded access units back by this much
/// before decoding, absorbing normal arrival variation. Encoded (not decoded)
/// frames are held, so the memory bound stays small; depth and bytes are
/// both capped, and the local preview path passes a zero delay instead.
pub(crate) const VIEWER_BUFFER_DELAY: Duration = Duration::from_millis(40);
const VIEWER_BUFFER_MAX_AUS: usize = 8;
/// Capacity of the bounded channel between the network thread and the decode
/// thread. It must be at least [`VIEWER_BUFFER_MAX_AUS`]: the reordering
/// release in str0m can hand several access units to `poll_output` in one
/// cycle (e.g. a NACKed packet arriving), and while the decoder is busy with
/// one AU (an IDR can take many frame times) nothing drains the channel — a
/// smaller capacity would drop AUs before the timed buffer ever sees them.
const VIDEO_CHANNEL_CAPACITY: usize = VIEWER_BUFFER_MAX_AUS;
const VIEWER_BUFFER_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Unwraps the RTP timeline of an incoming video feed into a monotonic
/// millisecond cursor. RTP timestamps are 32-bit and wrap every ~13 h at
/// 90 kHz; only deltas between consecutive access units matter here, so the
/// wrap is handled modulo 2^32 ticks. Deltas accumulate in ticks and convert
/// to milliseconds once per stamp: truncating each 60 fps interval on its own
/// (1500/90000 -> 16 ms) would lose ~0.67 ms per frame (~40 ms/s of drift).
#[derive(Default)]
struct MediaCursor {
    prev_ticks: Option<u64>,
    cursor_ticks: i64,
    denom: u32,
}

impl MediaCursor {
    #[cfg_attr(not(test), allow(dead_code))] // tests pin the ms-only form; production uses stamp_full
    fn stamp(&mut self, numer: u64, denom: u32) -> i64 {
        self.stamp_full(numer, denom).0
    }

    /// Like [`stamp`](Self::stamp) but also returns the AU's
    /// focus identity: the raw RTP timestamp itself, mod 2^32
    /// zero-extended -- the exact value the sender transmitted
    /// for this AU and names in its delivery ack (see
    /// `RtpTimestampGuard` in `rtc`). The identity is
    /// deliberately NOT this cursor's unwrapped relative ticks:
    /// the cursor starts at the first AU *received*, so a lost
    /// first AU would shift every relative identity apart from
    /// the sender's. The raw transported value cannot drift.
    /// The media-ms timeline stays relative/unwrapped exactly as
    /// before (first received AU is 0, wrap handled by deltas).
    fn stamp_full(&mut self, numer: u64, denom: u32) -> (i64, i64) {
        let ticks = numer & 0xffff_ffff;
        let identity = ticks as i64;
        let Some(prev) = self.prev_ticks else {
            self.prev_ticks = Some(ticks);
            self.denom = denom.max(1);
            return (0, identity);
        };
        self.prev_ticks = Some(ticks);
        let mut delta = (ticks.wrapping_sub(prev) & 0xffff_ffff) as i64;
        if delta >= 1 << 31 {
            delta -= 1 << 32;
        }
        self.cursor_ticks += delta;
        (
            (self.cursor_ticks * 1_000) / i64::from(self.denom),
            identity,
        )
    }
}

/// FIFO of encoded access units released on the media timeline, not on
/// arrival: the first AU of a burst anchors the schedule at `arrival +
/// delay`, and each later AU is due at `anchor + (media - anchor_media)`,
/// so access units that arrive together (or jittered) still come out spaced
/// as recorded -- shifting every arrival by the same delay would keep the
/// jitter intact. Release times are clamped non-decreasing in queue order
/// (a late AU never overtakes the spacing of the ones ahead). The anchor
/// survives a drained queue, so an AU delayed by the network releases at its
/// media due time instead of waiting out a fresh cushion; only a media jump
/// far ahead of the receiver clock re-anchors. The cushion is also
/// drift-bounded (see `push`): when media elapsed since the anchor outruns
/// wall elapsed past the delay with the queue near the cap, the anchor
/// resets at the current AU instead of letting a faster sender clock grow
/// the queue to the cap and start rejecting fresh AUs.
/// Without a media time (local preview) the release stays
/// `arrival + delay`. Only the front release time needs checking.
struct TimedBuffer<T> {
    queue: std::collections::VecDeque<(Instant, usize, Option<i64>, T)>,
    buffered_bytes: usize,
    max_aus: usize,
    max_bytes: usize,
    delay: Duration,
    /// `(media_ms, due, arrival)` of the AU that anchored the schedule; the
    /// arrival stamps the wall-clock baseline for the drift check in `push`.
    anchor: Option<(i64, Instant, Instant)>,
    last_due: Option<Instant>,
}

impl<T> TimedBuffer<T> {
    fn new(delay: Duration) -> Self {
        Self::with_limits(delay, VIEWER_BUFFER_MAX_AUS, VIEWER_BUFFER_MAX_BYTES)
    }

    fn with_limits(delay: Duration, max_aus: usize, max_bytes: usize) -> Self {
        Self {
            queue: std::collections::VecDeque::new(),
            buffered_bytes: 0,
            max_aus,
            max_bytes,
            delay,
            anchor: None,
            last_due: None,
        }
    }

    /// Queues `item` for release on the media timeline (see the struct doc).
    /// False when the item alone or together with the queued ones would
    /// exceed either bound; the caller drops it and asks for a keyframe, as
    /// with a full channel.
    fn push(&mut self, now: Instant, item: T, size: usize, media_ms: Option<i64>) -> bool {
        if self.queue.len() >= self.max_aus
            || size > self.max_bytes
            || self.buffered_bytes + size > self.max_bytes
        {
            return false;
        }
        fn shift(base_media: i64, base_due: Instant, m: i64, now: Instant) -> Instant {
            let delta = m - base_media;
            let shifted = if delta >= 0 {
                base_due.checked_add(Duration::from_millis(delta as u64))
            } else {
                base_due.checked_sub(Duration::from_millis(delta.unsigned_abs()))
            };
            shifted.unwrap_or(now)
        }
        let mut due = match media_ms {
            Some(m) => {
                if self.queue.is_empty() {
                    // Keep the anchor across a drained queue: an AU delayed by
                    // the network is already due on the media timeline and must
                    // not wait out a fresh cushion. Only a due time far ahead
                    // of the receiver clock (media jump: restart, pause end)
                    // re-anchors with a fresh cushion.
                    match self.anchor {
                        Some((base_media, base_due, _)) => {
                            let cand = shift(base_media, base_due, m, now);
                            if cand > now + self.delay {
                                self.anchor = Some((m, now + self.delay, now));
                                now + self.delay
                            } else {
                                if cand <= now {
                                    // Late AU: release now and reset the
                                    // drift baseline at this AU.
                                    self.anchor = Some((m, cand, now));
                                }
                                cand
                            }
                        }
                        None => {
                            self.anchor = Some((m, now + self.delay, now));
                            now + self.delay
                        }
                    }
                } else {
                    let (base_media, base_due, base_arrival) = match self.anchor {
                        Some(a) => a,
                        None => {
                            self.anchor = Some((m, now + self.delay, now));
                            (m, now + self.delay, now)
                        }
                    };
                    // Clock-drift bound: media elapsed since the anchor minus
                    // wall elapsed since the anchor's arrival is the drift the
                    // sender clock accumulated against this receiver. When it
                    // passes the delay while the queue is already near the cap,
                    // re-anchor at this AU (queued items keep their dues; the
                    // last_due clamp below holds this one to the back of the
                    // queue, and the cushion returns to `delay` as they drain)
                    // instead of growing to the cap and rejecting fresh AUs,
                    // an IDR included. A pure arrival burst also counts up to
                    // its media span, but the reordering bursts the viewer
                    // actually gets (<=5 AUs) never bring the queue near the
                    // cap, so the len condition keeps them spaced as recorded.
                    let media_elapsed = Duration::from_millis((m - base_media).max(0) as u64);
                    let wall_elapsed = now.saturating_duration_since(base_arrival);
                    let drift = media_elapsed.saturating_sub(wall_elapsed);
                    if drift > self.delay && self.queue.len() + 2 >= self.max_aus {
                        self.anchor = Some((m, now + self.delay, now));
                        now + self.delay
                    } else {
                        shift(base_media, base_due, m, now)
                    }
                }
            }
            None => now + self.delay,
        };
        if let Some(last) = self.last_due {
            due = due.max(last);
        }
        self.last_due = Some(due);
        self.queue.push_back((due, size, media_ms, item));
        self.buffered_bytes += size;
        true
    }

    /// The oldest item if its release time has come.
    fn pop_due(&mut self, now: Instant) -> Option<T> {
        if self.queue.front().is_some_and(|(due, _, _, _)| *due <= now) {
            self.pop_oldest()
        } else {
            None
        }
    }

    /// The oldest item regardless of its release time (disconnect flush).
    fn pop_oldest(&mut self) -> Option<T> {
        let (_, size, _, item) = self.queue.pop_front()?;
        self.buffered_bytes -= size;
        Some(item)
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// How long until the front item is due (a long sleep when empty: the
    /// receive wakes us earlier on the next frame or on disconnect).
    fn wait_until_due(&self, now: Instant) -> Duration {
        self.queue
            .front()
            .map(|(due, _, _, _)| due.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(3600))
    }
}

pub fn decode_loop(
    rx: std::sync::mpsc::Receiver<(Arc<[u8]>, Option<i64>)>,
    frame: Arc<Mutex<Option<Nv12>>>,
    stats: Arc<Mutex<WatchStats>>,
    repaint: Repaint,
    need_kf: Arc<AtomicBool>,
) {
    // Local preview: same measuring loop, but no pressure link — a
    // preview has no remote host to signal and never controls anything.
    // The public channel keeps its historic item shape (callers in
    // `session` own it); preview AUs carry no RTP identity, so a
    // forwarder stamps `None` -- the focus tracker never sees them.
    let (tx, adapted) = std::sync::mpsc::channel::<AuItem>();
    std::thread::spawn(move || {
        while let Ok((au, media_ms)) = rx.recv() {
            if tx.send((au, media_ms, None)).is_err() {
                break;
            }
        }
    });
    decode_loop_inner(
        adapted,
        stats,
        repaint,
        need_kf,
        Duration::ZERO,
        None,
        None,
        // Preview AUs carry no RTP identity, so no snapshot could
        // ever be proven: the sink is a no-op sink.
        |_snapshot| {},
        move |f, _identity| {
            *frame.lock().unwrap() = Some(f);
        },
    );
}

/// The CURRENT aggregate decode cost (ms/frame) the budget
/// publish bills for one track (R6), separated from per-AU
/// evidence: `current` is the newest retained decoded snapshot
/// (correlated or not) and `stats_latest`/`stats_seq` are the
/// decoder metrics poll's latest valid sample with its lifetime
/// seq. The NEWER of the two by sample seq wins -- a recent
/// uncovered output (20 ms, seq ahead) is never shadowed by an
/// older retained snapshot (3 ms), and a track whose recent
/// outputs carried no snapshot at all still publishes its
/// current cost from the metrics poll. An output with no valid
/// segment notes neither source, so the last current cost is
/// conserved rather than zeroed.
fn published_decode_ms(
    current: Option<&crate::stats::AuDecodeSnapshot>,
    stats_latest: Option<Duration>,
    stats_seq: u64,
) -> f64 {
    let from_snapshot = current.map(|s| (s.sample_seq, s.cost.as_secs_f64() * 1_000.0));
    let from_stats = stats_latest.map(|d| (stats_seq, d.as_secs_f64() * 1_000.0));
    match (from_snapshot, from_stats) {
        (Some((snapshot_seq, snapshot_ms)), Some((poll_seq, poll_ms))) => {
            if poll_seq > snapshot_seq {
                poll_ms
            } else {
                snapshot_ms
            }
        }
        (Some((_, snapshot_ms)), None) => snapshot_ms,
        (None, Some((_, poll_ms))) => poll_ms,
        (None, None) => 0.0,
    }
}

/// 2.2 seam (kept separable from the loop on purpose): copies the decoder's effective
/// backend + bounded transfer snapshot into `WatchStats`. Called once at decoder
/// creation and on the existing one-second tick; no loop structure changes.
fn note_decoder_snapshot(
    stats: &Arc<Mutex<WatchStats>>,
    snap: crate::media::decoder::DecMetricsSnapshot,
    cpu_pct: Option<f64>,
) {
    let mut st = stats.lock().unwrap();
    st.decoder_backend = snap.backend.display_name().to_string();
    st.decoder_accelerated = snap.is_accelerated();
    st.decoder_attempted = snap
        .attempted
        .map(|b| b.display_name().to_string())
        .unwrap_or_default();
    st.decoder_frames = snap.frames;
    st.decoder_accelerated_frames = snap.accelerated_frames;
    st.decoder_software_frames = snap.software_frames;
    st.decoder_fallbacks = snap.fallbacks;
    st.decoder_samples = snap.samples;
    st.decode_download_origin = snap.download_origin;
    st.decode_download_p95 = snap.download_p95;
    st.decode_copy_p95 = snap.copy_p95;
    st.decode_transfer_p95 = snap.transfer_p95;
    st.decode_origin = snap.decode_origin;
    st.decode_p95 = snap.decode_p95;
    st.decode_samples = snap.decode_samples;
    st.decode_latest = snap.decode_latest;
    st.decode_latest_seq = snap.decode_seq;
    if let Some(cpu) = cpu_pct {
        st.cpu_pct = cpu;
    }
}

/// Spacings of one consistent cadence regime required before a
/// snapshot's fps counts as stable evidence (R5): the first
/// frame has none, a size change restarts the count, and a
/// cadence jump (30 -> 60 fps at the SAME size -- no size reset
/// fires, and the previous layer's cheaper cadence would
/// otherwise understate the new segment) restarts it too. At
/// 30-60 fps three spacings are ~50-100 ms of evidence.
const SNAPSHOT_FPS_STABLE_SPACINGS: u32 = 3;

/// One step of the segment-local fps estimate for a decoded-AU
/// snapshot, from the media-timeline spacing of consecutive
/// AUs of this track (the sender's own capture spacing, so it
/// tracks the rate of the segment actually being decoded).
/// Returns the new estimate and the number of consistent
/// spacings behind it in the CURRENT cadence regime: the first
/// spacing seeds the estimate with count 1; a spacing whose
/// instant rate jumps by more than 1.5x (or below 2/3) restarts
/// the regime at the new instant with count 1 instead of
/// blending two layers' cadences; consistent spacings EMA-blend
/// and advance the count. No media time, no previous frame, or
/// a non-positive spacing (duplicate/resent/reordered media
/// time) leaves estimate and count untouched. The caller resets
/// both on a frame-size change. This fps never labels a layer
/// -- it only makes the snapshot's own cost-per-second
/// comparable to itself, and only once stable (see
/// [`AuDecodeSnapshot::fps_stable`](crate::stats::AuDecodeSnapshot)).
fn snapshot_fps_step(
    prev_media_ms: Option<i64>,
    media_ms: Option<i64>,
    current: Option<f64>,
    samples: u32,
) -> (Option<f64>, u32) {
    let (Some(prev), Some(media)) = (prev_media_ms, media_ms) else {
        return (current, samples);
    };
    let Some(delta_ms) = media.checked_sub(prev) else {
        return (current, samples);
    };
    if delta_ms <= 0 {
        return (current, samples);
    }
    let instant = 1_000.0 / delta_ms as f64;
    match current {
        None => (Some(instant), 1),
        Some(f) if instant < f * 2.0 / 3.0 || instant > f * 1.5 => (Some(instant), 1),
        Some(f) => (Some(f * 0.75 + instant * 0.25), samples.saturating_add(1)),
    }
}

/// Resets the snapshot-fps segment on a frame-size change
/// (R6): fps estimate, consistent-spacing count and previous
/// media time are ALL discarded on the change frame itself,
/// seeded only with that frame's own media time (when it
/// resolved one) as the new segment's first timestamp. The
/// decode loop calls this for every size-changed output
/// BEFORE the cost-gated snapshot block -- even when that
/// output carries no valid decode sample and no resolved
/// token -- so the next measured frame of the new resolution
/// can never be credited with the old segment's cadence, and
/// stability must be re-earned from spacings inside the new
/// segment alone.
fn reset_snapshot_fps_on_size_change(
    fps: &mut Option<f64>,
    samples: &mut u32,
    last_media_ms: &mut Option<i64>,
    media_ms: Option<i64>,
) {
    *fps = None;
    *samples = 0;
    *last_media_ms = media_ms;
}

/// What the decode loop knows about one submitted AU, retained
/// until the decoder hands back the picture it produces (R5):
/// the AU's raw RTP identity (for click/budget correlation) and
/// its media-timeline ms (for the snapshot fps spacing).
#[derive(Clone)]
struct AuSubmitInfo {
    identity: Option<crate::stats::AuIdentity>,
    media_ms: Option<i64>,
}

/// Pending submits awaiting their effective output, keyed by
/// the token generated at submit and returned by the decoder
/// on the picture (see `DecodedOutput` in `media::decoder`).
/// Resolution is by EXACT token only: a picture emerging calls
/// later or out of order resolves its ORIGINATING submit,
/// several outputs per call each consume their own entry, and
/// a missing/unknown token (no transport channel, an output
/// the engine could not correlate, or an evicted entry)
/// resolves nothing -- never a FIFO guess at the oldest submit.
/// Hard-bounded (oldest evicted): submits whose picture never
/// emerges (dropped/paused/errored) simply age out.
#[derive(Default)]
struct AuSubmitPendings {
    entries: std::collections::VecDeque<(u64, AuSubmitInfo)>,
}

const AU_SUBMIT_PENDINGS_MAX: usize = 256;

impl AuSubmitPendings {
    fn submit(&mut self, token: u64, info: AuSubmitInfo) {
        self.entries.retain(|(t, _)| *t != token);
        if self.entries.len() >= AU_SUBMIT_PENDINGS_MAX {
            self.entries.pop_front();
        }
        self.entries.push_back((token, info));
    }

    fn resolve(&mut self, token: Option<u64>) -> Option<AuSubmitInfo> {
        let token = token?;
        let pos = self.entries.iter().position(|(t, _)| *t == token)?;
        self.entries.remove(pos).map(|(_, info)| info)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_loop_inner(
    rx: std::sync::mpsc::Receiver<AuItem>,
    stats: Arc<Mutex<WatchStats>>,
    repaint: Repaint,
    need_kf: Arc<AtomicBool>,
    buffer_delay: Duration,
    // `Some` only on the remote-watch path: tracker edges are offered to
    // the network thread for the control channel. `None` (local preview)
    // measures and reports locally, signals nothing.
    pressure: Option<Arc<Mutex<PressureSink>>>,
    // `Some` only on the remote-watch path: while the aggregate
    // decode budget pauses this track (thumbnail shedding, 2.2),
    // AUs are dropped here instead of decoded; the last delivered
    // picture stays in the slot. Resuming re-locks via the network
    // thread's keyframe ask. `None` (preview) never pauses.
    paused: Option<Arc<AtomicBool>>,
    // Receives one snapshot per OUTPUT picture that produced a
    // valid decode sample, built at that picture with its own
    // cost/seq and the identity/media of the submit it emerged
    // from (resolved by token -- R5; identity + cost + seq +
    // segment fps bound together on the effective output).
    // The remote path retains them for budget-evidence pairing;
    // the preview path passes a no-op (no RTP identity there).
    mut on_decode_snapshot: impl FnMut(crate::stats::AuDecodeSnapshot),
    // The deliver closure also receives the producing submit's
    // identity as resolved on this effective output (`None` on
    // the preview path or when the decoder could not correlate
    // the picture) -- this is the instant/identity the focus
    // measurement reads.
    mut deliver: impl FnMut(Nv12, Option<crate::stats::AuIdentity>),
) {
    #[cfg(windows)]
    let _com = crate::audio::ComGuard::init();
    let mut dec = match Decoder::new() {
        Ok(d) => d,
        Err(e) => return eprintln!("[watch] decoder: {e:#}"),
    };
    let mut cpu_meter = crate::stats::CpuMeter::new();
    note_decoder_snapshot(&stats, dec.metrics(), None);
    // Fresh tracker (and fresh stats flag) per call = per session: a new
    // watch session re-earns pressure from zero instead of inheriting
    // the previous session's gate.
    let mut pressure_tracker = crate::stats::DecodePressureTracker::new();
    stats.lock().unwrap().decode_pressure = false;
    let (mut n, mut mark, mut last_frame) = (0u32, Instant::now(), Instant::now());
    let mut seen_any = false;
    let mut last_size = (0u32, 0u32);
    // Per-output snapshot fps state (see `snapshot_fps_step`):
    // fresh per decode-loop call = per session, reset on a size
    // change or a cadence jump.
    let mut snapshot_fps: Option<f64> = None;
    let mut snapshot_fps_samples: u32 = 0;
    let mut snapshot_last_media: Option<i64> = None;
    // Submit-side pending AU info by decoder token (R5): fresh
    // per decode-loop call = per session; the decoder returns
    // the token on each effective output picture.
    let mut au_pendings = AuSubmitPendings::default();
    let mut next_au_token: u64 = 1;
    // Encoded frames pass through the timed buffer first (zero delay on the
    // preview path). Delivery to the slot, repaint and every metric below
    // still happen together, at decode time, exactly as before; on
    // disconnect the buffer flushes in order so queued frames still count
    // as delivered during the join (the deliver closure itself guards
    // cancellation, so a flushed frame cannot resurrect a stopped watch
    // nor clear its last frame).
    let mut buffer = TimedBuffer::new(buffer_delay);
    let mut input_open = true;
    while input_open || !buffer.is_empty() {
        pressure_tracker.tick(Instant::now());
        if paused.as_ref().is_some_and(|p| p.load(Relaxed)) {
            let mut st = stats.lock().unwrap();
            if st.fps != 0.0 {
                st.fps = 0.0;
            }
            drop(st);
            n = 0;
            mark = Instant::now();
        }
        match rx.recv_timeout(buffer.wait_until_due(Instant::now())) {
            Ok((au, media_ms, identity)) => {
                let size = au.len();
                if !buffer.push(Instant::now(), (au, media_ms, identity), size, media_ms) {
                    need_kf.store(true, Relaxed);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => input_open = false,
        }
        while let Some((au, au_media_ms, identity)) = if input_open {
            buffer.pop_due(Instant::now())
        } else {
            buffer.pop_oldest()
        } {
            if paused.as_ref().is_some_and(|p| p.load(Relaxed)) {
                // Decode budget shed this thumbnail (2.2): drop the
                // AU without decoding; the slot keeps its last
                // picture and no pressure sample is fabricated. A
                // paused track publishes fps 0 (never the stale
                // positive rate from before the pause).
                stats.lock().unwrap().fps = 0.0;
                n = 0;
                mark = Instant::now();
                continue;
            }
            // Submit-side tagging (R5): this AU gets a fresh token,
            // recorded with its identity/media BEFORE the call. The
            // decoder hands the token back on the effective output
            // picture(s) it produces -- zero, one or many, possibly
            // calls later or out of order -- and identity, media
            // spacing and decode cost below all come from THAT
            // output, never from this releasing submit.
            let token = next_au_token;
            next_au_token = if token == u64::MAX { 1 } else { token + 1 };
            au_pendings.submit(
                token,
                AuSubmitInfo {
                    identity: identity.clone(),
                    media_ms: au_media_ms,
                },
            );
            let r = dec.decode_tagged(&au, Some(token), |f, out| {
                let resolved = au_pendings.resolve(out.token);
                let out_identity = resolved.as_ref().and_then(|i| i.identity.clone());
                let out_media_ms = resolved.as_ref().and_then(|i| i.media_ms);
                let now = Instant::now();
                let freeze = seen_any
                    && now.saturating_duration_since(last_frame) > Duration::from_millis(250);
                let size_changed = (f.w, f.h) != last_size;
                if size_changed || freeze {
                    let mut st = stats.lock().unwrap();
                    if size_changed {
                        (st.w, st.h) = (f.w, f.h);
                        last_size = (f.w, f.h);
                    }
                    if freeze {
                        st.freezes += 1;
                    }
                }
                // Size-change reset on THIS frame (R6), outside
                // the cost gate below: an output with no valid
                // sample and/or no resolved token still ends the
                // old segment's cadence here, so the next
                // measured frame of the new size starts clean.
                if size_changed {
                    reset_snapshot_fps_on_size_change(
                        &mut snapshot_fps,
                        &mut snapshot_fps_samples,
                        &mut snapshot_last_media,
                        out_media_ms,
                    );
                }
                seen_any = true;
                last_frame = now;
                n += 1;
                deliver(f, out_identity.clone());
                repaint();
                // Per-output decode evidence (R5): pressure and the
                // budget snapshot feed from THIS picture's own cost
                // (measured inside the engine before delivery: no
                // jitter-buffer wait, slot write, repaint or
                // presentation inside it), bound to THIS picture's
                // resolved originating AU. A picture the decoder
                // could not correlate carries no identity and can
                // never become budget proof, however cheap it was.
                if let Some((seq, cost)) = out.cost {
                    if let Some(active) = pressure_tracker.on_sample(Some(cost), Instant::now()) {
                        stats.lock().unwrap().decode_pressure = active;
                        if let Some(sink) = &pressure {
                            sink.lock().unwrap().offer(active);
                        }
                    }
                    let (fps, samples) = snapshot_fps_step(
                        snapshot_last_media,
                        out_media_ms,
                        snapshot_fps,
                        snapshot_fps_samples,
                    );
                    snapshot_fps = fps;
                    snapshot_fps_samples = samples;
                    if out_media_ms.is_some_and(|m| snapshot_last_media.is_none_or(|p| m > p)) {
                        snapshot_last_media = out_media_ms;
                    }
                    on_decode_snapshot(crate::stats::AuDecodeSnapshot {
                        identity: out_identity,
                        cost,
                        sample_seq: seq,
                        fps: fps.unwrap_or(0.0),
                        fps_stable: samples >= SNAPSHOT_FPS_STABLE_SPACINGS,
                    });
                }
            });
            if r.is_err() {
                need_kf.store(true, Relaxed);
            }
            let elapsed = mark.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let snap = dec.metrics();
                let cpu_pct = cpu_meter.sample();
                stats.lock().unwrap().fps = n as f32 / elapsed.as_secs_f32();
                note_decoder_snapshot(&stats, snap, Some(cpu_pct));
                stats.lock().unwrap().decode_pressure = pressure_tracker.active();
                (n, mark) = (0, Instant::now());
            }
        }
    }
    // Session over: no live pressure to report (the tracker and sink die
    // with this call; a new session starts both fresh).
    stats.lock().unwrap().decode_pressure = false;
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan_at(
        level: crate::stats::DecodeLevel,
        paused: &[&str],
        focus_key: Option<&str>,
        epoch: u64,
    ) -> crate::stats::DecodePlan {
        crate::stats::DecodePlan {
            level,
            paused_keys: paused.iter().map(|s| s.to_string()).collect(),
            reduce_focus: level == crate::stats::DecodeLevel::FocusReduced,
            total_ms_per_sec: 0.0,
            prospective_total_ms_per_sec: 0.0,
            focus_key: focus_key.map(str::to_string),
            focus_epoch: epoch,
            plan_seq: 0,
        }
    }

    #[test]
    fn budget_pause_decision_never_pauses_focus_from_stale_plan() {
        use crate::stats::DecodeLevel;
        // Plano computado quando A (w1:tela) era o foco: pausa B.
        let stale = plan_at(
            DecodeLevel::ThumbnailsPaused,
            &["w2:tela"],
            Some("w1:tela"),
            1,
        );
        // A troca A→B já aconteceu (época 2, foco atual B) quando
        // este plano obsoleto iria aplicar: B JAMAIS pausa por ele,
        // mesmo ele listando B; A não-foco mantém a flag atual.
        assert!(!budget_pause_decision(
            &stale,
            false,
            Some("w2:tela"),
            "w2:tela",
            true
        ));
        assert!(!budget_pause_decision(
            &stale,
            false,
            Some("w2:tela"),
            "w2:tela",
            false
        ));
        assert!(budget_pause_decision(
            &stale,
            false,
            Some("w2:tela"),
            "w1:tela",
            true
        ));
        assert!(!budget_pause_decision(
            &stale,
            false,
            Some("w2:tela"),
            "w1:tela",
            false
        ));
        // Plano fresco honra a lista, exceto o foco explícito —
        // inclusive um plano que liste o foco por engano.
        let fresh = plan_at(
            DecodeLevel::ThumbnailsPaused,
            &["w2:tela", "w1:tela"],
            Some("w1:tela"),
            2,
        );
        assert!(budget_pause_decision(
            &fresh,
            true,
            Some("w1:tela"),
            "w2:tela",
            false
        ));
        assert!(!budget_pause_decision(
            &fresh,
            true,
            Some("w1:tela"),
            "w1:tela",
            true
        ));
        // Sem foco explícito declarado, vale a lista do plano fresco.
        let no_focus = plan_at(DecodeLevel::ThumbnailsPaused, &["w9:tela"], None, 3);
        assert!(budget_pause_decision(
            &no_focus, true, None, "w9:tela", false
        ));
    }

    #[test]
    fn budget_reduce_decision_requires_fresh_plan_and_true_focus() {
        use crate::stats::DecodeLevel;
        let reduced = plan_at(DecodeLevel::FocusReduced, &["w2:tela"], Some("w1:tela"), 4);
        // Só o par explicitamente focado, e só com o plano fresco.
        assert!(budget_reduce_decision(
            &reduced,
            true,
            Some("w1:tela"),
            "w1:tela"
        ));
        assert!(!budget_reduce_decision(
            &reduced,
            true,
            Some("w1:tela"),
            "w2:tela"
        ));
        assert!(!budget_reduce_decision(
            &reduced,
            false,
            Some("w2:tela"),
            "w2:tela"
        ));
        assert!(!budget_reduce_decision(
            &reduced,
            true,
            Some("w2:tela"),
            "w1:tela"
        ));
        // Fora de FocusReduced ninguém reduz por este caminho.
        let shed = plan_at(DecodeLevel::ThumbnailsPaused, &[], Some("w1:tela"), 4);
        assert!(!budget_reduce_decision(
            &shed,
            true,
            Some("w1:tela"),
            "w1:tela"
        ));
    }

    #[test]
    fn shared_focus_reduce_is_idempotent() {
        use crate::media::encoder::Layer;
        let mut f = SharedFocus::new();
        f.focus(TrackKind::Screen);
        assert_eq!(f.desired[TrackKind::Screen.idx()], Some(Layer::High));
        let generation = f.generation;
        // Primeiro reduce (orçamento, último recurso): entra o ask
        // de baixa efetiva, mas a preferência visual segue alta.
        assert!(f.reduce(TrackKind::Screen));
        assert_eq!(f.desired[TrackKind::Screen.idx()], Some(Layer::High));
        assert_eq!(
            f.effective_layer(TrackKind::Screen),
            Some(Layer::Low),
            "efetiva é a baixa do orçamento"
        );
        assert!(f.generation > generation);
        let gen_after = f.generation;
        // Repetir sob o mesmo plano/época não entra nada de novo:
        // sem bump de geração, sem novo ask ao remetente.
        assert!(!f.reduce(TrackKind::Screen));
        assert!(!f.reduce(TrackKind::Screen));
        assert_eq!(f.generation, gen_after);
        // Trocar o foco para a webcam (alta nela) volta a ser
        // reduzível uma vez só.
        f.focus(TrackKind::Webcam);
        assert!(f.reduce(TrackKind::Webcam));
        assert!(!f.reduce(TrackKind::Webcam));
    }

    fn cost_at(owner: &str, kind: TrackKind, ms_per_sec: f64) -> crate::stats::TrackCost {
        crate::stats::TrackCost {
            key: format!("{owner}{}", kind.key()),
            is_focus: false,
            decode_ms: ms_per_sec / 60.0,
            fps: 60.0,
            proven: None,
        }
    }

    /// One published entry exactly as the periodic publish loop
    /// builds it, simulating the production inputs it now reads:
    /// one decoded AU snapshot with the given cost/fps/seq (the
    /// decode thread's per-AU record), plus -- when the sender
    /// has already proven a layer for this track -- the solicited
    /// budget-evidence answer for that new AU at the same proven
    /// layer (the sender still writing that layer, answering the
    /// next query). A repeated `sample_seq` reuses the latest
    /// snapshot's identity (the same sample re-published); a
    /// placeholder snapshot left by `observe_layer` (seq 0) is
    /// replaced in place by this AU's real cost/seq. The entry's
    /// recovery testimony comes from the focus state's proven
    /// pairing, never from a layer label carried alongside.
    fn observed_cost_at(
        ctx: &Ctx,
        kind: TrackKind,
        decode_ms: f64,
        fps: f64,
        sample_seq: u64,
    ) -> crate::stats::TrackCost {
        let proven = {
            let mut focus_state = ctx.focus_state.lock().unwrap();
            let current_layer = focus_state.proven_snapshot_of(kind).map(|p| p.layer);
            let latest = focus_state.latest_snapshot_of(kind);
            let identity = match &latest {
                Some(s) if s.sample_seq == 0 || s.sample_seq == sample_seq => s
                    .identity
                    .clone()
                    .expect("snapshots in tests always carry identity"),
                Some(s) => {
                    let prev = s.identity.clone().expect("identity");
                    crate::stats::AuIdentity {
                        session: prev.session.clone(),
                        key: kind.key(),
                        rtp_ticks: prev.rtp_ticks + 100,
                    }
                }
                None => crate::stats::AuIdentity {
                    session: "sessao-teste".into(),
                    key: kind.key(),
                    rtp_ticks: (sample_seq as i64).saturating_mul(1_500),
                },
            };
            if let Some(layer) = current_layer {
                focus_state.note_budget_evidence(kind, identity.clone(), layer);
            }
            focus_state.note_decode_snapshot(
                kind,
                crate::stats::AuDecodeSnapshot {
                    identity: Some(identity),
                    cost: Duration::from_secs_f64(decode_ms / 1_000.0),
                    sample_seq,
                    fps,
                    fps_stable: fps > 0.0,
                },
            );
            focus_state.proven_snapshot_of(kind)
        };
        crate::stats::TrackCost {
            key: format!("{}{}", ctx.budget_owner, kind.key()),
            is_focus: false,
            decode_ms,
            fps,
            proven,
        }
    }

    /// Simulates the sender's solicited budget-evidence answer
    /// naming AU `rtp_ticks` at `expected`, pairing with a
    /// placeholder decoded snapshot for that AU (cost/seq filled
    /// in by the next `observed_cost_at` publish, which replaces
    /// the placeholder in place): the production path that proves
    /// a layer (never a bare desired/effective/ask guess, and
    /// never the click ack). The generation argument is kept for
    /// call-site readability of the simulated switch; provenance
    /// deliberately does not read it.
    fn observe_layer(
        ctx: &Ctx,
        kind: TrackKind,
        _generation: u64,
        rtp_ticks: i64,
        expected: crate::media::encoder::Layer,
    ) {
        let identity = crate::stats::AuIdentity {
            session: "sessao-teste".into(),
            key: kind.key(),
            rtp_ticks,
        };
        let mut focus_state = ctx.focus_state.lock().unwrap();
        assert!(
            focus_state.note_budget_evidence(kind, identity.clone(), expected),
            "evidência em {}",
            kind.key()
        );
        focus_state.note_decode_snapshot(
            kind,
            crate::stats::AuDecodeSnapshot {
                identity: Some(identity),
                cost: Duration::ZERO,
                sample_seq: 0,
                fps: 0.0,
                fps_stable: false,
            },
        );
        assert_eq!(
            focus_state.proven_snapshot_of(kind).map(|p| p.layer),
            Some(expected)
        );
    }

    fn drain_focus_sink(sink: &Arc<Mutex<FocusSink>>) -> Vec<String> {
        let mut out = Vec::new();
        let mut sink = sink.lock().unwrap();
        while let Some(p) = sink.pending() {
            out.push(p.text.clone());
            sink.mark_sent(&p);
        }
        out
    }

    #[test]
    fn shared_focus_reduction_keeps_preference_and_restores_after_recovery() {
        use crate::media::encoder::Layer;
        fn drain(sink: &Arc<Mutex<FocusSink>>) -> Vec<String> {
            let mut out = Vec::new();
            let mut sink = sink.lock().unwrap();
            while let Some(p) = sink.pending() {
                out.push(p.text.clone());
                sink.mark_sent(&p);
            }
            out
        }
        let mut f = SharedFocus::new();
        let sink = Arc::new(Mutex::new(FocusSink::new("0123456789ab".into())));
        f.register_sink(sink.clone());
        f.focus(TrackKind::Screen);
        assert_eq!(
            drain(&sink),
            [
                "ifc1 0123456789ab 1 1 tela alta",
                "ifc1 0123456789ab 2 1 webcam baixa"
            ]
        );
        assert!(f.tracker.pending_wait("tela").is_some());
        // Orçamento reduz: baixa efetiva, preferência alta intacta
        // (é ela que impede um sync por evento de re-promover).
        assert!(f.reduce(TrackKind::Screen));
        assert_eq!(drain(&sink), ["ifc1 0123456789ab 3 2 tela baixa"]);
        assert_eq!(f.desired[TrackKind::Screen.idx()], Some(Layer::High));
        assert_eq!(f.effective_layer(TrackKind::Screen), Some(Layer::Low));
        assert!(f.tracker.pending_wait("tela").is_none());
        assert!(!f.reduce(TrackKind::Screen));
        assert!(drain(&sink).is_empty());
        // Recuperação do orçamento: a preferência volta a valer
        // sem iniciar nem substituir medição nenhuma.
        assert!(f.restore());
        assert_eq!(drain(&sink), ["ifc1 0123456789ab 4 3 tela alta"]);
        assert!(f.tracker.pending_wait("tela").is_none());
        assert_eq!(f.effective_layer(TrackKind::Screen), Some(Layer::High));
        // Reavaliação legítima: novo FocusReduced restringe de novo.
        assert!(f.reduce(TrackKind::Screen));
        assert_eq!(drain(&sink), ["ifc1 0123456789ab 5 4 tela baixa"]);
        // Tirar o foco enquanto restrito: a preferência cai sem
        // ask novo (já está baixa) e a recuperação não ressuscita.
        assert!(!f.set_low(TrackKind::Screen));
        assert!(drain(&sink).is_empty());
        assert_eq!(f.desired[TrackKind::Screen.idx()], Some(Layer::Low));
        assert!(!f.restore());
        assert!(drain(&sink).is_empty());
    }

    #[test]
    fn stale_plan_after_focus_swap_cannot_pause_new_focus_or_reduce_old() {
        use crate::media::encoder::Layer;
        let budget = Arc::new(crate::stats::SharedDecodeBudget::default());
        let wa = Watch::test_watch("w1:", budget.clone());
        let wb = Watch::test_watch("w2:", budget.clone());
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        wa.focus_track(TrackKind::Screen);
        budget.publish("w2:", sb, vec![cost_at("w2:", TrackKind::Screen, 300.0)]);
        // Plano capturado com o foco em A: FocusReduced, B pausada.
        let stale = budget.publish(
            "w1:",
            sa,
            vec![
                cost_at("w1:", TrackKind::Screen, 900.0),
                cost_at("w1:", TrackKind::Webcam, 60.0),
            ],
        );
        assert_eq!(stale.level, crate::stats::DecodeLevel::FocusReduced);
        assert!(stale.paused_keys.contains(&"w2:tela".to_string()));
        assert_eq!(stale.focus_key.as_deref(), Some("w1:tela"));
        // Clique A->B entre o cálculo e a aplicação: B estava
        // pausada; o clique a despausa e pede IDR (AUs descartados).
        wb.tracks[TrackKind::Screen.idx()]
            .paused
            .store(true, Relaxed);
        wb.focus_track(TrackKind::Screen);
        assert!(!wb.tracks[TrackKind::Screen.idx()].paused());
        assert!(wb.tracks[TrackKind::Screen.idx()].need_kf.load(Relaxed));
        wa.set_low_layer(TrackKind::Screen);
        let gen_a = wa.focus_state.lock().unwrap().generation;
        // O plano obsoleto chega tarde nos dois caminhos.
        assert!(!apply_budget_plan(
            &budget,
            "w2:",
            sb,
            &stale,
            &wb.tracks,
            &wb.focus_state
        ));
        assert!(
            !wb.tracks[TrackKind::Screen.idx()].paused(),
            "B segue despausada"
        );
        assert!(!apply_budget_plan(
            &budget,
            "w1:",
            sa,
            &stale,
            &wa.tracks,
            &wa.focus_state
        ));
        let fa = wa.focus_state.lock().unwrap();
        assert_eq!(fa.generation, gen_a, "nenhum reduce obsoleto entrou");
        assert_eq!(fa.effective_layer(TrackKind::Screen), Some(Layer::Low));
        drop(fa);
        assert_eq!(wa.desired_layer(TrackKind::Screen), Some(Layer::Low));
        assert_eq!(wb.desired_layer(TrackKind::Screen), Some(Layer::High));
    }

    #[test]
    fn outdated_plan_from_same_focus_evaluation_is_rejected() {
        let budget = Arc::new(crate::stats::SharedDecodeBudget::default());
        let wa = Watch::test_watch("w1:", budget.clone());
        let wb = Watch::test_watch("w2:", budget.clone());
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        wa.focus_track(TrackKind::Screen);
        budget.publish("w2:", sb, vec![cost_at("w2:", TrackKind::Screen, 300.0)]);
        let costs_a = || {
            vec![
                cost_at("w1:", TrackKind::Screen, 300.0),
                cost_at("w1:", TrackKind::Webcam, 300.0),
            ]
        };
        let p1 = budget.publish("w1:", sa, costs_a());
        let p2 = budget.publish("w1:", sa, costs_a());
        assert_eq!(p1.focus_epoch, p2.focus_epoch, "mesmo foco");
        assert!(p2.plan_seq > p1.plan_seq, "avaliações distintas");
        assert_eq!(p1.level, crate::stats::DecodeLevel::ThumbnailsPaused);
        // p1, já substituída por p2, não pausa mais nada.
        assert!(!apply_budget_plan(
            &budget,
            "w2:",
            sb,
            &p1,
            &wb.tracks,
            &wb.focus_state
        ));
        assert!(!wb.tracks[TrackKind::Screen.idx()].paused());
        // A vigente pausa a miniatura; a recuperação a retoma
        // pedindo IDR.
        assert!(apply_budget_plan(
            &budget,
            "w2:",
            sb,
            &p2,
            &wb.tracks,
            &wb.focus_state
        ));
        assert!(wb.tracks[TrackKind::Screen.idx()].paused());
        let cool_a = vec![
            cost_at("w1:", TrackKind::Screen, 60.0),
            cost_at("w1:", TrackKind::Webcam, 60.0),
        ];
        let cool_b = vec![cost_at("w2:", TrackKind::Screen, 60.0)];
        budget.publish("w1:", sa, cool_a);
        budget.publish("w2:", sb, cool_b.clone());
        let recovered = budget.publish("w2:", sb, cool_b);
        assert_eq!(recovered.level, crate::stats::DecodeLevel::Normal);
        assert!(apply_budget_plan(
            &budget,
            "w2:",
            sb,
            &recovered,
            &wb.tracks,
            &wb.focus_state
        ));
        assert!(!wb.tracks[TrackKind::Screen.idx()].paused());
        assert!(
            wb.tracks[TrackKind::Screen.idx()].need_kf.load(Relaxed),
            "retomada após pausa pede IDR"
        );
    }

    #[test]
    fn standalone_primary_protects_screen_then_webcam_after_confirmed_absence() {
        let mut ctx = ctx_1_4(false);
        ctx.standalone = true;
        // O claim inicial de produção do standalone (start_inner):
        // foco explícito de tela E preferência recuperável alta,
        // sem clique medido fabricado.
        assert!(ctx.claim_standalone_default());
        assert!(!ctx.claim_standalone_default(), "claim inicial idempotente");
        {
            use crate::media::encoder::Layer;
            let f = ctx.focus_state.lock().unwrap();
            assert_eq!(f.desired[TrackKind::Screen.idx()], Some(Layer::High));
            // A outra faixa segue no padrão do remetente na
            // inicialização (sem preferência até um claim mover).
            assert_eq!(f.desired[TrackKind::Webcam.idx()], None);
            assert!(f.tracker.pending_wait("tela").is_none());
            assert_eq!(f.tracker.last_immediate(), None);
            assert_eq!(f.tracker.last_limited(), None);
        }
        let session = ctx.budget.begin_owner_session("w0:");
        let costs = || {
            vec![
                cost_at("w0:", TrackKind::Screen, 300.0),
                cost_at("w0:", TrackKind::Webcam, 300.0),
            ]
        };
        let plan = ctx.budget.publish("w0:", session, costs());
        assert_eq!(plan.level, crate::stats::DecodeLevel::ThumbnailsPaused);
        assert!(!plan.paused_keys.contains(&"w0:tela".to_string()));
        assert!(plan.paused_keys.contains(&"w0:webcam".to_string()));
        assert!(!ctx.claim_webcam_primary(), "sem ausência confirmada");
        ctx.screen_absent.store(true, Relaxed);
        assert!(ctx.claim_webcam_primary());
        let epoch = ctx.budget.focus_epoch();
        assert!(!ctx.claim_webcam_primary(), "idempotente");
        assert_eq!(ctx.budget.focus_epoch(), epoch);
        let plan = ctx.budget.publish("w0:", session, costs());
        assert_eq!(plan.focus_key.as_deref(), Some("w0:webcam"));
        assert!(plan.paused_keys.contains(&"w0:tela".to_string()));
        assert!(!plan.paused_keys.contains(&"w0:webcam".to_string()));
        // Watch de sala nunca se autodeclara: a seleção é da UI.
        let room = ctx_1_4(false);
        room.budget.set_focus_key(Some("w0:tela".into()));
        room.screen_absent.store(true, Relaxed);
        assert!(!room.claim_webcam_primary());
        assert_eq!(room.budget.focus_key().as_deref(), Some("w0:tela"));
    }

    #[test]
    fn budget_proof_pairs_decode_snapshot_and_evidence_by_exact_au() {
        use crate::media::encoder::Layer;
        let au = |rtp_ticks: i64| crate::stats::AuIdentity {
            session: "sessao-teste".into(),
            key: "tela",
            rtp_ticks,
        };
        let snap = |rtp_ticks: i64, ms: u64, seq: u64| crate::stats::AuDecodeSnapshot {
            identity: Some(au(rtp_ticks)),
            cost: Duration::from_millis(ms),
            sample_seq: seq,
            fps: 30.0,
            fps_stable: true,
        };
        let proven_layer =
            |f: &SharedFocus| f.proven_snapshot_of(TrackKind::Screen).map(|p| p.layer);
        let mut f = SharedFocus::new();
        let sink = Arc::new(Mutex::new(FocusSink::new("0123456789ab".into())));
        f.register_sink(sink);
        f.focus(TrackKind::Screen);
        assert_eq!(proven_layer(&f), None);
        // Decode BEFORE evidence (RTP overtakes SCTP): retained,
        // but a decoded identity alone proves no layer.
        f.note_decode_snapshot(TrackKind::Screen, snap(9_000, 12, 1));
        assert_eq!(proven_layer(&f), None);
        assert!(f.note_budget_evidence(TrackKind::Screen, au(9_000), Layer::Low));
        let p = f.proven_snapshot_of(TrackKind::Screen).expect("par criado");
        assert_eq!(p.layer, Layer::Low);
        assert_eq!(p.decode_ms, 12.0);
        assert_eq!(p.sample_seq, 1);
        assert_eq!(p.identity, au(9_000));
        // Evidence BEFORE decode: retained until its AU decodes;
        // the previously proven AU still reports meanwhile.
        assert!(f.note_budget_evidence(TrackKind::Screen, au(9_500), Layer::High));
        assert_eq!(
            proven_layer(&f),
            Some(Layer::Low),
            "evidência sem decode ainda não prova"
        );
        f.note_decode_snapshot(TrackKind::Screen, snap(9_500, 4, 2));
        let p = f.proven_snapshot_of(TrackKind::Screen).expect("par criado");
        assert_eq!(p.layer, Layer::High);
        assert_eq!(p.decode_ms, 4.0);
        // An answer naming an AU that never decodes here (lost in
        // transit) proves nothing new; the next decoded AU stays
        // unproven until a later answer names IT (renewable, not
        // wedged): the last proven pair keeps reporting meanwhile.
        assert!(f.note_budget_evidence(TrackKind::Screen, au(9_800), Layer::Low));
        f.note_decode_snapshot(TrackKind::Screen, snap(9_900, 6, 3));
        assert_eq!(
            proven_layer(&f),
            Some(Layer::High),
            "decode sem evidência correspondente não prova camada"
        );
        assert!(f.note_budget_evidence(TrackKind::Screen, au(9_900), Layer::Low));
        assert_eq!(proven_layer(&f), Some(Layer::Low));
        // A new ask retires provenance: snapshots/evidence from
        // before it are dropped, and a late decoded AU alone
        // (no evidence yet) proves nothing.
        f.focus(TrackKind::Webcam);
        assert_eq!(proven_layer(&f), None);
        f.note_decode_snapshot(TrackKind::Screen, snap(10_100, 5, 4));
        assert_eq!(proven_layer(&f), None);
    }

    #[test]
    fn standalone_screen_default_reduces_stationary_then_restores_without_click() {
        use crate::media::encoder::Layer;
        let mut ctx = ctx_1_4(false);
        ctx.standalone = true;
        assert!(ctx.claim_standalone_default());
        let sink = Arc::new(Mutex::new(FocusSink::new("0123456789ab".into())));
        ctx.focus_state.lock().unwrap().register_sink(sink.clone());
        assert_eq!(
            drain_focus_sink(&sink),
            ["ifc1 0123456789ab 1 1 tela alta"],
            "só a alta do foco default; a outra faixa segue o padrão do remetente"
        );
        // Nenhum clique foi registrado pelo claim default.
        {
            let f = ctx.focus_state.lock().unwrap();
            assert!(f.tracker.pending_wait("tela").is_none());
            assert_eq!(f.tracker.last_immediate(), None);
            assert_eq!(f.tracker.last_limited(), None);
        }
        let session = ctx.budget.begin_owner_session("w0:");
        observe_layer(&ctx, TrackKind::Screen, 1, 100, Layer::High);
        let publish = |screen_ms: f64, screen_fps: f64, screen_seq: u64, webcam_fps: f64| {
            ctx.budget.publish(
                "w0:",
                session,
                vec![
                    observed_cost_at(&ctx, TrackKind::Screen, screen_ms, screen_fps, screen_seq),
                    observed_cost_at(&ctx, TrackKind::Webcam, 100.0 / 60.0, webcam_fps, 1),
                ],
            )
        };
        let apply = |plan: &crate::stats::DecodePlan| {
            apply_budget_plan(
                &ctx.budget,
                &ctx.budget_owner,
                session,
                plan,
                &ctx.tracks,
                &ctx.focus_state,
            )
        };
        // 600 + 100: o foco sozinho estoura — um único reduce.
        let hot = publish(10.0, 60.0, 1, 60.0);
        assert_eq!(hot.level, crate::stats::DecodeLevel::FocusReduced);
        assert!(apply(&hot));
        assert_eq!(
            drain_focus_sink(&sink),
            ["ifc1 0123456789ab 2 2 tela baixa"]
        );
        {
            let f = ctx.focus_state.lock().unwrap();
            assert_eq!(f.desired[TrackKind::Screen.idx()], Some(Layer::High));
            assert_eq!(f.effective_layer(TrackKind::Screen), Some(Layer::Low));
        }
        observe_layer(&ctx, TrackKind::Screen, 2, 200, Layer::Low);
        // Baixa estacionária 180 + 100 (miniatura pausada, fps 0
        // faturado pelo retido): prospectivo segue 700, nenhum
        // restore e nenhum ask novo, por mais publicações.
        for seq in 2..8u64 {
            let plan = publish(6.0, 30.0, seq, 0.0);
            assert_eq!(
                plan.level,
                crate::stats::DecodeLevel::FocusReduced,
                "seq {seq}"
            );
            assert!((plan.total_ms_per_sec - 280.0).abs() < 0.001);
            assert!((plan.prospective_total_ms_per_sec - 700.0).abs() < 0.001);
            assert!(apply(&plan));
            assert!(
                drain_focus_sink(&sink).is_empty(),
                "seq {seq}: sem novo ask"
            );
        }
        // Melhora sustentada sob a mesma baixa (1,5 ms/quadro):
        // prospectivo 150+100=250; amostra repetida não conta.
        let improved = publish(1.5, 30.0, 8, 0.0);
        assert_eq!(improved.level, crate::stats::DecodeLevel::FocusReduced);
        assert!((improved.prospective_total_ms_per_sec - 250.0).abs() < 0.001);
        assert!(apply(&improved));
        let repeated = publish(1.5, 30.0, 8, 0.0);
        assert_eq!(repeated.level, crate::stats::DecodeLevel::FocusReduced);
        assert!(apply(&repeated));
        assert!(drain_focus_sink(&sink).is_empty());
        let recovered = publish(1.5, 30.0, 9, 0.0);
        assert_eq!(recovered.level, crate::stats::DecodeLevel::ThumbnailsPaused);
        assert!(apply(&recovered));
        // Restore devolve a alta efetiva pela preferência do claim
        // default — sem clique nem amostra de latência fabricados.
        assert_eq!(drain_focus_sink(&sink), ["ifc1 0123456789ab 3 3 tela alta"]);
        {
            let f = ctx.focus_state.lock().unwrap();
            assert_eq!(f.effective_layer(TrackKind::Screen), Some(Layer::High));
            assert!(f.tracker.pending_wait("tela").is_none());
            assert_eq!(f.tracker.last_immediate(), None);
            assert_eq!(f.tracker.last_limited(), None);
        }
        observe_layer(&ctx, TrackKind::Screen, 3, 300, Layer::High);
        // Alta restaurada medindo o prospectivo: Normal sem flap.
        let mid = publish(2.5, 60.0, 10, 60.0);
        assert_eq!(mid.level, crate::stats::DecodeLevel::ThumbnailsPaused);
        assert!(apply(&mid));
        let normal = publish(2.5, 60.0, 11, 0.0);
        assert_eq!(normal.level, crate::stats::DecodeLevel::Normal);
        assert!(apply(&normal));
        assert!(!ctx.tracks[TrackKind::Webcam.idx()].paused());
    }

    #[test]
    fn standalone_webcam_only_default_fallback_reduce_and_restore_without_click() {
        use crate::media::encoder::Layer;
        let mut ctx = ctx_1_4(false);
        ctx.standalone = true;
        assert!(ctx.claim_standalone_default());
        let sink = Arc::new(Mutex::new(FocusSink::new("0123456789ab".into())));
        ctx.focus_state.lock().unwrap().register_sink(sink.clone());
        assert_eq!(drain_focus_sink(&sink), ["ifc1 0123456789ab 1 1 tela alta"]);
        assert!(!ctx.claim_webcam_primary(), "sem ausência confirmada");
        // Ausência de tela confirmada: o claim muda para a webcam
        // (fallback preservado), ainda sem clique medido.
        ctx.screen_absent.store(true, Relaxed);
        assert!(ctx.claim_webcam_primary());
        assert_eq!(
            drain_focus_sink(&sink),
            [
                "ifc1 0123456789ab 2 2 webcam alta",
                "ifc1 0123456789ab 3 2 tela baixa"
            ]
        );
        {
            let f = ctx.focus_state.lock().unwrap();
            assert_eq!(f.desired[TrackKind::Webcam.idx()], Some(Layer::High));
            assert_eq!(f.desired[TrackKind::Screen.idx()], Some(Layer::Low));
            assert!(f.tracker.pending_wait("webcam").is_none());
        }
        let session = ctx.budget.begin_owner_session("w0:");
        observe_layer(&ctx, TrackKind::Webcam, 2, 100, Layer::High);
        let publish = |decode_ms: f64, fps: f64, seq: u64| {
            ctx.budget.publish(
                "w0:",
                session,
                vec![observed_cost_at(
                    &ctx,
                    TrackKind::Webcam,
                    decode_ms,
                    fps,
                    seq,
                )],
            )
        };
        let apply = |plan: &crate::stats::DecodePlan| {
            apply_budget_plan(
                &ctx.budget,
                &ctx.budget_owner,
                session,
                plan,
                &ctx.tracks,
                &ctx.focus_state,
            )
        };
        // Webcam focada 600 estoura sozinha: reduce único.
        let hot = publish(10.0, 60.0, 1);
        assert_eq!(hot.level, crate::stats::DecodeLevel::FocusReduced);
        assert_eq!(hot.focus_key.as_deref(), Some("w0:webcam"));
        assert!(apply(&hot));
        assert_eq!(
            drain_focus_sink(&sink),
            ["ifc1 0123456789ab 4 3 webcam baixa"]
        );
        observe_layer(&ctx, TrackKind::Webcam, 3, 200, Layer::Low);
        for seq in 2..8u64 {
            let plan = publish(6.0, 30.0, seq);
            assert_eq!(
                plan.level,
                crate::stats::DecodeLevel::FocusReduced,
                "seq {seq}"
            );
            assert!((plan.prospective_total_ms_per_sec - 600.0).abs() < 0.001);
            assert!(apply(&plan));
            assert!(drain_focus_sink(&sink).is_empty());
        }
        // Melhora sustentada sob a mesma baixa restaura a alta da
        // webcam pela preferência do claim — sem clique fabricado.
        assert_eq!(
            publish(1.5, 30.0, 8).level,
            crate::stats::DecodeLevel::FocusReduced
        );
        assert_eq!(
            publish(1.5, 30.0, 8).level,
            crate::stats::DecodeLevel::FocusReduced
        );
        let recovered = publish(1.5, 30.0, 9);
        assert_eq!(recovered.level, crate::stats::DecodeLevel::ThumbnailsPaused);
        assert!(apply(&recovered));
        assert_eq!(
            drain_focus_sink(&sink),
            ["ifc1 0123456789ab 5 4 webcam alta"]
        );
        {
            let f = ctx.focus_state.lock().unwrap();
            assert_eq!(f.effective_layer(TrackKind::Webcam), Some(Layer::High));
            assert_eq!(f.desired[TrackKind::Webcam.idx()], Some(Layer::High));
            assert!(f.tracker.pending_wait("webcam").is_none());
            assert_eq!(f.tracker.last_immediate(), None);
            assert_eq!(f.tracker.last_limited(), None);
        }
        observe_layer(&ctx, TrackKind::Webcam, 4, 300, Layer::High);
        assert_eq!(
            publish(2.5, 60.0, 10).level,
            crate::stats::DecodeLevel::ThumbnailsPaused
        );
        assert_eq!(
            publish(2.5, 60.0, 11).level,
            crate::stats::DecodeLevel::Normal
        );
    }

    // ---- R3 (1): evidência aposentada nas transições/sink ----

    /// Alta comprovada, depois o orçamento reduz. A partir daí
    /// nenhuma amostra está comprovada até uma evidência
    /// solicitada nomear um AU efetivamente decodificado: baixa
    /// barata decodificando sem evidência, ou evidência nomeando
    /// um AU que nunca decodifica, publica amostra não comprovada
    /// e NUNCA promove -- por mais amostras reais frescas que
    /// haja. Mas a perda não trava: a próxima resposta nomeando
    /// um AU decodificado posterior destrava a recuperação pelo
    /// caminho honesto.
    #[test]
    fn reduce_retires_confirmed_high_lost_evidence_au_never_promotes_but_next_answer_recovers() {
        use crate::media::encoder::Layer;
        let mut ctx = ctx_1_4(false);
        ctx.standalone = true;
        assert!(ctx.claim_standalone_default());
        let sink = Arc::new(Mutex::new(FocusSink::new("0123456789ab".into())));
        ctx.focus_state.lock().unwrap().register_sink(sink.clone());
        assert_eq!(drain_focus_sink(&sink), ["ifc1 0123456789ab 1 1 tela alta"]);
        let session = ctx.budget.begin_owner_session("w0:");
        observe_layer(&ctx, TrackKind::Screen, 1, 100, Layer::High);
        let au = |rtp_ticks: i64| crate::stats::AuIdentity {
            session: "sessao-teste".into(),
            key: TrackKind::Screen.key(),
            rtp_ticks,
        };
        let publish = |decode_ms: f64, fps: f64, seq: u64| {
            ctx.budget.publish(
                "w0:",
                session,
                vec![observed_cost_at(
                    &ctx,
                    TrackKind::Screen,
                    decode_ms,
                    fps,
                    seq,
                )],
            )
        };
        let apply = |plan: &crate::stats::DecodePlan| {
            apply_budget_plan(
                &ctx.budget,
                &ctx.budget_owner,
                session,
                plan,
                &ctx.tracks,
                &ctx.focus_state,
            )
        };
        // 600 sozinho estoura: um único reduce para a baixa (gen 2).
        let hot = publish(10.0, 60.0, 1);
        assert_eq!(hot.level, crate::stats::DecodeLevel::FocusReduced);
        assert!(apply(&hot));
        assert_eq!(
            drain_focus_sink(&sink),
            ["ifc1 0123456789ab 2 2 tela baixa"]
        );
        // A alta recém-comprovada aposentou no instante do reduce:
        // nada do que decodificar agora pode usar o nome dela.
        assert_eq!(
            ctx.focus_state
                .lock()
                .unwrap()
                .proven_snapshot_of(TrackKind::Screen),
            None,
            "transição aposenta a prova anterior"
        );
        // Baixa barata decodifica com amostras reais frescas, mas
        // nenhuma evidência respondeu (resposta perdida): amostra
        // não comprovada, prospectivo na referência (600), nenhum
        // restore, por >2 amostras. (Nenhum ack de clique é
        // simulado em todo este teste: a recuperação abaixo,
        // quando acontece, é só pela evidência.)
        for seq in [2u64, 3] {
            let plan = publish(6.0, 30.0, seq);
            assert_eq!(
                plan.level,
                crate::stats::DecodeLevel::FocusReduced,
                "seq {seq} sem evidência"
            );
            assert!((plan.prospective_total_ms_per_sec - 600.0).abs() < 0.001);
            assert!(apply(&plan));
            assert!(drain_focus_sink(&sink).is_empty(), "seq {seq}: sem restore");
        }
        // A evidência chega nomeando o AU 200, que nunca decodifica
        // (perdido em trânsito): evidência sem decode não prova
        // camada nenhuma.
        {
            let mut f = ctx.focus_state.lock().unwrap();
            assert!(f.note_budget_evidence(TrackKind::Screen, au(200), Layer::Low));
            assert_eq!(f.proven_snapshot_of(TrackKind::Screen), None);
        }
        for seq in [4u64, 5, 6] {
            let plan = publish(6.0, 30.0, seq);
            assert_eq!(
                plan.level,
                crate::stats::DecodeLevel::FocusReduced,
                "seq {seq}: AU nomeado ausente não prova baixa"
            );
            assert!((plan.prospective_total_ms_per_sec - 600.0).abs() < 0.001);
            assert!(apply(&plan));
            assert!(drain_focus_sink(&sink).is_empty(), "seq {seq}: sem restore");
        }
        // A próxima resposta nomeia um AU posterior que de fato
        // decodificou (identidade do snapshot da seq 6: a primeira
        // pós-reduce partiu de 3000 e cada publish andou 100): só
        // então a baixa está comprovada, e a recuperação volta a
        // funcionar pelo caminho honesto (baseline da baixa +
        // melhora sustentada) -- a perda anterior não travou nada.
        {
            let mut f = ctx.focus_state.lock().unwrap();
            assert!(f.note_budget_evidence(TrackKind::Screen, au(3_300), Layer::Low));
            assert_eq!(
                f.proven_snapshot_of(TrackKind::Screen).map(|p| p.layer),
                Some(Layer::Low)
            );
        }
        let baseline = publish(6.0, 30.0, 7);
        assert_eq!(baseline.level, crate::stats::DecodeLevel::FocusReduced);
        assert!(apply(&baseline));
        let improved = publish(1.5, 30.0, 8);
        assert_eq!(improved.level, crate::stats::DecodeLevel::FocusReduced);
        assert!(apply(&improved));
        let recovered = publish(1.5, 30.0, 9);
        assert_eq!(recovered.level, crate::stats::DecodeLevel::ThumbnailsPaused);
        assert!(apply(&recovered));
        assert_eq!(drain_focus_sink(&sink), ["ifc1 0123456789ab 3 3 tela alta"]);
    }

    /// Reconexão: o ciclo do sink aposenta prova e evidência da
    /// sessão anterior. Uma evidência atrasada da sessão velha
    /// (mesmos ticks RTP reutilizados) não herda prova alguma --
    /// e um quadro da sessão nova com os mesmos ticks não casa
    /// com ela, porque a identidade inclui a sessão. Só
    /// evidência+decode da sessão nova resolvem; repetir o RTP
    /// da sessão nova sob a MESMA identidade também não prova
    /// nada sem evidência nova nomeando aquele AU.
    #[test]
    fn interleaved_high_12ms_then_low_never_baselines_on_stale_high() {
        use crate::media::encoder::Layer;
        let mut ctx = ctx_1_4(false);
        ctx.standalone = true;
        assert!(ctx.claim_standalone_default());
        let sink = Arc::new(Mutex::new(FocusSink::new("0123456789ab".into())));
        ctx.focus_state.lock().unwrap().register_sink(sink.clone());
        assert_eq!(drain_focus_sink(&sink), ["ifc1 0123456789ab 1 1 tela alta"]);
        let session = ctx.budget.begin_owner_session("w0:");
        let publish = |decode_ms: f64, fps: f64, seq: u64| {
            ctx.budget.publish(
                "w0:",
                session,
                vec![observed_cost_at(
                    &ctx,
                    TrackKind::Screen,
                    decode_ms,
                    fps,
                    seq,
                )],
            )
        };
        let apply = |plan: &crate::stats::DecodePlan| {
            apply_budget_plan(
                &ctx.budget,
                &ctx.budget_owner,
                session,
                plan,
                &ctx.tracks,
                &ctx.focus_state,
            )
        };
        // High comprovada a 12ms/frame: referência 12*60 = 720.
        observe_layer(&ctx, TrackKind::Screen, 1, 100, Layer::High);
        let hot = publish(12.0, 60.0, 1);
        assert_eq!(hot.level, crate::stats::DecodeLevel::FocusReduced);
        assert!((hot.prospective_total_ms_per_sec - 720.0).abs() < 0.001);
        assert!(apply(&hot));
        assert_eq!(
            drain_focus_sink(&sink),
            ["ifc1 0123456789ab 2 2 tela baixa"]
        );
        // Primeiro Low comprovado (6ms): a baseline nasce DELE,
        // nunca do custo High de 12ms ainda presente no campo de
        // último custo medido. Prospectivo segue 720 (6/6), não
        // 720*(6/12)=360 nem 6ms*30fps como "melhora".
        observe_layer(&ctx, TrackKind::Screen, 2, 200, Layer::Low);
        let first_low = publish(6.0, 30.0, 2);
        assert!((first_low.prospective_total_ms_per_sec - 720.0).abs() < 0.001);
        assert!(apply(&first_low));
        assert!(drain_focus_sink(&sink).is_empty());
        // Low a 4ms: prospectivo 720*(4/6)=480 contra a baseline
        // de 6ms. Com a baseline errada (12ms stale) seria 240.
        let better_low = publish(4.0, 30.0, 3);
        assert!((better_low.prospective_total_ms_per_sec - 480.0).abs() < 0.001);
        assert!(apply(&better_low));
        assert!(
            drain_focus_sink(&sink).is_empty(),
            "1 amostra melhorada: sem restore"
        );
    }

    #[test]
    fn sink_reconnect_same_rtp_ticks_delayed_evidence_inherits_no_proof() {
        use crate::media::encoder::Layer;
        let au = |session: &str, rtp_ticks: i64| crate::stats::AuIdentity {
            session: session.into(),
            key: TrackKind::Screen.key(),
            rtp_ticks,
        };
        let mut f = SharedFocus::new();
        let sink1 = Arc::new(Mutex::new(FocusSink::new("111111111111".into())));
        f.register_sink(sink1.clone());
        f.focus(TrackKind::Screen); // geração 1: tela alta
        let snap = |identity: crate::stats::AuIdentity, seq: u64| crate::stats::AuDecodeSnapshot {
            identity: Some(identity),
            cost: Duration::from_millis(10),
            sample_seq: seq,
            fps: 60.0,
            fps_stable: true,
        };
        let proven = |f: &SharedFocus| f.proven_snapshot_of(TrackKind::Screen);
        let old = au("111111111111", 9_000);
        f.note_decode_snapshot(TrackKind::Screen, snap(old.clone(), 1));
        assert!(f.note_budget_evidence(TrackKind::Screen, old.clone(), Layer::High));
        assert_eq!(proven(&f).map(|p| p.layer), Some(Layer::High));
        // Fim da sessão: prova, evidência e snapshots aposentados
        // com ela.
        f.unregister_sink(&sink1);
        assert_eq!(proven(&f), None);
        assert!(
            !f.note_budget_evidence(TrackKind::Screen, old.clone(), Layer::High),
            "sem sink vivo nenhuma evidência resolve camada"
        );
        // Sessão nova (mesma geração reofertada em `focus`).
        let sink2 = Arc::new(Mutex::new(FocusSink::new("222222222222".into())));
        f.register_sink(sink2);
        assert_eq!(proven(&f), None, "reconexão não herda a alta comprovada");
        // Evidência atrasada da sessão velha, com os mesmos ticks:
        // a identidade inclui a sessão morta, não casa com nada
        // desta sessão.
        assert!(f.note_budget_evidence(TrackKind::Screen, old, Layer::High));
        assert_eq!(proven(&f), None);
        // Decode da sessão nova com os MESMOS ticks RTP: sessão
        // diferente da evidência velha, não casa com ela.
        let new_same_ticks = au("222222222222", 9_000);
        f.note_decode_snapshot(TrackKind::Screen, snap(new_same_ticks.clone(), 2));
        assert_eq!(
            proven(&f),
            None,
            "mesmo RTP em sessão nova não herda a evidência atrasada"
        );
        // Prova genuína da sessão nova (evidência + decode dela,
        // em qualquer ordem) resolve.
        let genuine = au("222222222222", 9_500);
        assert!(f.note_budget_evidence(TrackKind::Screen, genuine.clone(), Layer::High));
        assert_eq!(proven(&f), None);
        f.note_decode_snapshot(TrackKind::Screen, snap(genuine.clone(), 3));
        assert_eq!(proven(&f).map(|p| p.layer), Some(Layer::High));
        // Repetir o RTP sob a mesma identidade de sessão, sem
        // evidência nova nomeando esse AU, também não prova: o
        // snapshot repetido não é pareado.
        let retained_valid = proven(&f).expect("prova genuína");
        f.note_decode_snapshot(TrackKind::Screen, snap(au("222222222222", 9_000), 4));
        assert_eq!(
            proven(&f).map(|p| (p.layer, p.sample_seq)),
            Some((retained_valid.layer, 3)),
            "decode repetido sem evidência nova não prova nada novo"
        );
    }

    #[test]
    fn links() {
        // Canonical intermediate invite: no published page, same fragment fields.
        assert_eq!(
            parse_link("instscreen://#s=room1&t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        // Fragment-only paste reuses the same representation.
        assert_eq!(
            parse_link("#s=room1&t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        assert_eq!(
            parse_link("https://instscreen.com.br/#s=room1&t=tok&n=Ana").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        // Old GitHub Pages links still open in the app.
        assert_eq!(
            parse_link("https://eduardotai.github.io/instscreen/#s=room1&t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        assert_eq!(
            parse_link("https://x.github.io/instscreen/#s=room1&t=tok&n=Ana").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        assert_eq!(
            parse_link(" http://192.168.0.5:8787/#t=abc ").unwrap(),
            Link::Lan {
                addr: "192.168.0.5:8787".into(),
                token: "abc".into()
            }
        );
        assert!(parse_link("https://example.com").is_err());
        assert!(parse_link("https://x/#s=r&t=").is_err());
        assert!(parse_link("javascript:alert(1)#s=r&t=k").is_err());
        assert!(parse_link("ftp://x/#s=r&t=k").is_err());
        assert!(parse_link("instscreen://#s=&t=k").is_err());
        assert!(parse_link("https://x/#s=&t=k").is_err());
        assert!(parse_link("http://192.168.0.5:8787\r\n/#t=abc").is_err());
    }

    // ---- 2.2: oferta rotulada e atribuição pela resposta ----

    #[test]
    fn label_offer_marks_screen_then_webcam_sections() {
        let offer = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:2\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:1\r\n";
        let labelled = label_offer_video_tracks(offer);
        let sections = parse_answer_video_sections(&labelled);
        assert_eq!(
            sections,
            vec![
                AnswerVideoSection {
                    mid: "0".into(),
                    hint: Some(TrackKind::Screen),
                    active: true
                },
                AnswerVideoSection {
                    mid: "1".into(),
                    hint: Some(TrackKind::Webcam),
                    active: true
                },
            ]
        );
        // Áudio/mail não ganha rótulo; ordem e CRLF preservados.
        assert_eq!(labelled.matches("a=msid:-").count(), 2);
        assert!(labelled.ends_with("\r\n"));
    }

    #[test]
    fn label_offer_replaces_existing_video_msid_without_duplicating() {
        // Se a API estruturada emitir msid numa seção recvonly, a
        // rotulagem em texto substitui (nunca duplica), mantendo um
        // msid por seção de vídeo.
        let offer = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=msid:stream-id tela-track\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:1\r\n";
        let labelled = label_offer_video_tracks(offer);
        assert_eq!(
            labelled.matches("a=msid:- tela-track").count(),
            1,
            "{labelled}"
        );
        assert_eq!(
            labelled.matches("a=msid:- webcam-track").count(),
            1,
            "{labelled}"
        );
        assert_eq!(labelled.matches("a=msid:").count(), 2, "{labelled}");
    }

    /// Produces the offer through the production path
    /// (`viewer_rtc_config` + `add_offer_media` + `apply` +
    /// `offer_request_body`), hands the body to a real host exactly
    /// like signaling does (the `sdp` property serialized the way
    /// `signal.rs` forwards it, parsed AS an `SdpOffer` the way
    /// `rtc::Hub::accept_offer` does), answers with the production
    /// host config and completes the viewer's `accept_answer` on
    /// the untouched pending. No mocked offer JSON and no
    /// hand-written SDP: every byte is str0m's.
    struct ProducedOffer {
        body: serde_json::Value,
        screen_mid: Mid,
        webcam_mid: Mid,
        answer_sdp: String,
        answer_sections: Vec<AnswerVideoSection>,
    }

    fn produce_and_negotiate() -> ProducedOffer {
        let mut viewer = viewer_rtc_config().build(Instant::now());
        let mut vapi = viewer.sdp_api();
        let (screen_mid, webcam_mid, _amid, _cid) = add_offer_media(&mut vapi);
        let (offer, pending) = vapi.apply().expect("production offer");
        let body = offer_request_body(&offer, "Ana", "tok");
        // Host entry, exactly as production signaling delivers it.
        let host_offer: SdpOffer = serde_json::from_str(&body["sdp"].to_string())
            .expect("host parses the sdp property as an SdpOffer");
        let mut host = crate::rtc::host_rtc_config(9_000).build(Instant::now());
        let answer = host
            .sdp_api()
            .accept_offer(host_offer)
            .expect("host answer");
        let answer_sdp = serde_json::to_value(&answer).expect("answer value")["sdp"]
            .as_str()
            .expect("answer sdp text")
            .to_string();
        viewer
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("viewer accept_answer on the untouched pending");
        ProducedOffer {
            body,
            screen_mid,
            webcam_mid,
            answer_sections: parse_answer_video_sections(&answer_sdp),
            answer_sdp,
        }
    }

    #[test]
    fn production_offer_body_carries_native_sdp_offer_envelope() {
        let produced = produce_and_negotiate();
        let body = &produced.body;
        // Same envelope as the web viewer: `sdp` is the native offer
        // object, not a raw SDP string (the Windows "oferta SDP
        // inválida" regression), and name/token ride along intact.
        assert!(body["sdp"].is_object(), "sdp envelope: {body}");
        assert_eq!(body["sdp"]["type"], "offer");
        assert_eq!(body["name"], "Ana");
        assert_eq!(body["t"], "tok");
        let offer_sdp = body["sdp"]["sdp"].as_str().expect("offer sdp text");
        // Exactly one canonical msid per video section, screen first.
        assert_eq!(
            offer_sdp.matches("a=msid:- tela-track").count(),
            1,
            "{offer_sdp}"
        );
        assert_eq!(
            offer_sdp.matches("a=msid:- webcam-track").count(),
            1,
            "{offer_sdp}"
        );
        // One a=msid: per VIDEO section (audio carries its own
        // generated id and does not count here).
        let mut in_video = false;
        let mut video_msid = 0usize;
        for line in offer_sdp.lines() {
            if line.starts_with("m=") {
                in_video = line.starts_with("m=video");
            } else if in_video && line.starts_with("a=msid:") {
                video_msid += 1;
            }
        }
        assert_eq!(video_msid, 2, "{offer_sdp}");
        let offer_sections = parse_answer_video_sections(offer_sdp);
        assert_eq!(offer_sections.len(), 2, "{offer_sections:?}");
        assert_eq!(offer_sections[0].hint, Some(TrackKind::Screen));
        assert_eq!(offer_sections[1].hint, Some(TrackKind::Webcam));
        assert_eq!(
            Mid::from(offer_sections[0].mid.as_str()),
            produced.screen_mid
        );
        assert_eq!(
            Mid::from(offer_sections[1].mid.as_str()),
            produced.webcam_mid
        );
        // Host-side assignment over the real offer, both tracks sent.
        let offered = crate::rtc::parse_offered_video(&body["sdp"].to_string());
        let both = crate::rtc::assign_offered_tracks(true, true, &offered);
        assert_eq!(both.len(), 2, "{both:?}");
        assert_eq!(both[0].0, crate::media::encoder::Track::Screen);
        assert_eq!(both[0].1, offer_sections[0].mid);
        assert_eq!(both[1].0, crate::media::encoder::Track::Webcam);
        assert_eq!(both[1].1, offer_sections[1].mid);
        // Viewer-side assignment over the real answer (mirrored
        // labels, both sections active): screen and webcam keep the
        // MIDs they were offered on. `accept_answer` already ran
        // inside `produce_and_negotiate`, on the untouched pending.
        let viewer_both = assign_answer_tracks(
            &produced.answer_sections,
            [produced.screen_mid, produced.webcam_mid],
        );
        assert_eq!(
            viewer_both,
            vec![
                (TrackKind::Screen, produced.screen_mid),
                (TrackKind::Webcam, produced.webcam_mid)
            ]
        );
    }

    #[test]
    fn production_offer_assigns_webcam_alone_when_sender_has_no_screen() {
        let produced = produce_and_negotiate();
        let body = &produced.body;
        let offered = crate::rtc::parse_offered_video(&body["sdp"].to_string());
        let webcam_only = crate::rtc::assign_offered_tracks(false, true, &offered);
        assert_eq!(webcam_only.len(), 1, "{webcam_only:?}");
        assert_eq!(webcam_only[0].0, crate::media::encoder::Track::Webcam);
        assert_eq!(Mid::from(webcam_only[0].1.as_str()), produced.webcam_mid);
        // E o inverso: remetente só-tela atribui só a seção da tela.
        // (A célula oculta no viewer depende do rótulo espelhado na
        // RESPOSTA do host — correção do MID do servidor em outra
        // worktree; aqui a oferta real já decide cada lado.)
        let screen_only = crate::rtc::assign_offered_tracks(true, false, &offered);
        assert_eq!(screen_only.len(), 1, "{screen_only:?}");
        assert_eq!(screen_only[0].0, crate::media::encoder::Track::Screen);
        assert_eq!(Mid::from(screen_only[0].1.as_str()), produced.screen_mid);
    }

    #[test]
    fn answer_sections_read_hint_from_ssrc_msid_lines() {
        // Hosts whose answer carries the mirrored track id only on
        // the ssrc lines (`msid:`/`cname:`) still label the section.
        let sdp = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=ssrc:111 cname:tela-track\r\na=ssrc:111 msid:- tela-track\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:1\r\na=ssrc:222 msid:- webcam-track\r\n";
        let sections = parse_answer_video_sections(sdp);
        assert_eq!(sections.len(), 2, "{sections:?}");
        assert_eq!(sections[0].hint, Some(TrackKind::Screen));
        assert_eq!(sections[1].hint, Some(TrackKind::Webcam));
    }

    #[test]
    fn assign_answer_uses_labels_then_offer_order_and_skips_inactive() {
        let offered = [Mid::from("0"), Mid::from("1")];
        // Webcam-only sender: seção de tela inativa (porta 0), webcam rotulada ativa.
        let sections = vec![
            AnswerVideoSection {
                mid: "0".into(),
                hint: Some(TrackKind::Screen),
                active: false,
            },
            AnswerVideoSection {
                mid: "1".into(),
                hint: Some(TrackKind::Webcam),
                active: true,
            },
        ];
        assert_eq!(
            assign_answer_tracks(&sections, offered),
            vec![(TrackKind::Webcam, Mid::from("1"))]
        );
        assert!(answer_sections_screen_absent(&sections));
        // Legado sem rótulos: ordem da oferta (tela primeiro).
        let legacy = vec![
            AnswerVideoSection {
                mid: "0".into(),
                hint: None,
                active: true,
            },
            AnswerVideoSection {
                mid: "1".into(),
                hint: None,
                active: true,
            },
        ];
        assert_eq!(
            assign_answer_tracks(&legacy, offered),
            vec![
                (TrackKind::Screen, Mid::from("0")),
                (TrackKind::Webcam, Mid::from("1"))
            ]
        );
        assert!(!answer_sections_screen_absent(&legacy));
        // Resposta vazia/ilegível: volta às MIDs oferecidas em ordem.
        assert_eq!(
            assign_answer_tracks(&[], offered),
            vec![
                (TrackKind::Screen, Mid::from("0")),
                (TrackKind::Webcam, Mid::from("1"))
            ]
        );
        // Tela legada única ativa: sem webcam atribuída.
        let one = vec![AnswerVideoSection {
            mid: "0".into(),
            hint: None,
            active: true,
        }];
        assert_eq!(
            assign_answer_tracks(&one, offered),
            vec![(TrackKind::Screen, Mid::from("0"))]
        );
    }

    #[test]
    fn focus_sink_queues_alta_and_baixa_without_overwrite() {
        let mut sink = FocusSink::new("0123456789ab".into());
        sink.offer(1, TrackKind::Webcam, crate::media::encoder::Layer::High);
        sink.offer(1, TrackKind::Screen, crate::media::encoder::Layer::Low);
        let first = sink.pending().expect("alta na fila");
        assert_eq!(first.text, "ifc1 0123456789ab 1 1 webcam alta");
        assert_eq!(
            sink.pending(),
            Some(first.clone()),
            "regerar antes do envio é idempotente"
        );
        sink.mark_sent(&first);
        let second = sink.pending().expect("baixa preservada atrás da alta");
        assert_eq!(second.text, "ifc1 0123456789ab 2 1 tela baixa");
        sink.mark_sent(&second);
        assert_eq!(sink.pending(), None);
    }

    #[test]
    fn shared_focus_set_low_dedups_and_cancels_only_its_track() {
        use crate::media::encoder::Layer;
        fn drain(sink: &Arc<Mutex<FocusSink>>) -> Vec<String> {
            let mut out = Vec::new();
            let mut sink = sink.lock().unwrap();
            while let Some(p) = sink.pending() {
                out.push(p.text.clone());
                sink.mark_sent(&p);
            }
            out
        }
        let mut f = SharedFocus::new();
        let sink = Arc::new(Mutex::new(FocusSink::new("0123456789ab".into())));
        f.register_sink(sink.clone());
        f.focus(TrackKind::Webcam);
        assert_eq!(
            drain(&sink),
            [
                "ifc1 0123456789ab 1 1 webcam alta",
                "ifc1 0123456789ab 2 1 tela baixa"
            ]
        );
        assert!(
            f.tracker.pending_wait("webcam").is_some(),
            "medição da webcam pendente"
        );
        // Tela já está em baixa: dedup não envia nada e não cancela
        // a medição pendente da webcam.
        assert!(!f.set_low(TrackKind::Screen));
        assert!(drain(&sink).is_empty());
        assert!(f.tracker.pending_wait("webcam").is_some());
        // Tirar a webcam do foco: um único pedido de baixa (gen 2)
        // e a medição dela é abandonada.
        assert!(f.set_low(TrackKind::Webcam));
        assert_eq!(drain(&sink), ["ifc1 0123456789ab 3 2 webcam baixa"]);
        assert_eq!(
            f.desired[TrackKind::Webcam.idx()],
            Some(Layer::Low),
            "baixa desejada registrada"
        );
        assert!(f.tracker.pending_wait("webcam").is_none());
        // Repetir o sync não bumpa geração: o próximo foco é a gen 3.
        assert!(!f.set_low(TrackKind::Webcam));
        assert!(drain(&sink).is_empty());
        f.focus(TrackKind::Screen);
        assert_eq!(
            drain(&sink),
            [
                "ifc1 0123456789ab 4 3 tela alta",
                "ifc1 0123456789ab 5 3 webcam baixa"
            ]
        );
        assert!(
            f.tracker.pending_wait("tela").is_some(),
            "medição inicia na faixa clicada"
        );
    }

    #[test]
    fn shared_focus_set_low_before_sink_is_reoffered_on_register() {
        // Origem recém-descoberta/fora do foco: a baixa é gravada
        // como desejada antes de existir sessão e reofertada no
        // registro do sink, em vez de nascer na alta padrão.
        let mut f = SharedFocus::new();
        assert!(f.set_low(TrackKind::Webcam));
        assert!(!f.set_low(TrackKind::Webcam), "dedup antes da sessão");
        let sink = Arc::new(Mutex::new(FocusSink::new("0123456789ab".into())));
        f.register_sink(sink.clone());
        let p = sink.lock().unwrap().pending().expect("baixa reofertada");
        assert_eq!(p.text, "ifc1 0123456789ab 1 1 webcam baixa");
    }

    #[test]
    fn note_decoder_snapshot_carries_download_origin_to_watch_stats() {
        use crate::media::decoder::{
            DecBackend, DecMetricsTracker, DownloadOrigin, TransferTimings,
        };
        // VA-API seam: `download_p95` is the appsink RAM map, and the origin must
        // reach `WatchStats` beside it so the consumer cannot read it as GPU->RAM.
        let mut t = DecMetricsTracker::new(DecBackend::Vaapi, Some(DecBackend::Vaapi));
        for _ in 0..20 {
            t.note_frame(
                true,
                TransferTimings {
                    download: Duration::from_micros(40),
                    plane_copy: Duration::from_micros(200),
                },
            );
        }
        let stats = Arc::new(Mutex::new(WatchStats::default()));
        note_decoder_snapshot(&stats, t.snapshot(), None);
        {
            let st = stats.lock().unwrap();
            assert_eq!(
                st.decode_download_origin,
                DownloadOrigin::RamMapAfterInternalDownload
            );
            assert_eq!(st.decode_download_p95, Duration::from_micros(40));
            assert_eq!(st.decode_copy_p95, Duration::from_micros(200));
            assert_eq!(st.decode_transfer_p95, Duration::from_micros(240));
        }
        // Fallback: software samples must not inherit the VA-API origin; their
        // zero download is labelled unavailable, not a free transfer.
        t.note_fallback(DecBackend::OpenH264);
        t.note_frame(false, TransferTimings::default());
        note_decoder_snapshot(&stats, t.snapshot(), None);
        let st = stats.lock().unwrap();
        assert_eq!(st.decode_download_origin, DownloadOrigin::Unavailable);
        assert_eq!(st.decode_download_p95, Duration::ZERO);
        assert_eq!(st.decoder_samples, 1);
    }

    #[test]
    fn note_decoder_snapshot_carries_decode_cost_separate_from_transfer() {
        use crate::media::decoder::{
            DecBackend, DecMetricsTracker, DecodeCostOrigin, TransferTimings,
        };
        let mut t = DecMetricsTracker::new(DecBackend::Vaapi, Some(DecBackend::Vaapi));
        for _ in 0..20 {
            t.note_frame(
                true,
                TransferTimings {
                    download: Duration::from_micros(40),
                    plane_copy: Duration::from_micros(200),
                },
            );
            t.note_decode_sample(Duration::from_millis(15));
        }
        let stats = Arc::new(Mutex::new(WatchStats::default()));
        note_decoder_snapshot(&stats, t.snapshot(), None);
        {
            let st = stats.lock().unwrap();
            // Decode separado da transferência: 15 ms de decode não
            // infla download/copy/transfer (40/200/240 µs intactos).
            assert_eq!(st.decode_origin, DecodeCostOrigin::VaPushToOutput);
            assert_eq!(st.decode_p95, Duration::from_millis(15));
            assert_eq!(st.decode_samples, 20);
            assert_eq!(st.decode_latest, Some(Duration::from_millis(15)));
            assert_eq!(st.decode_latest_seq, 20, "seq do poll acompanha a amostra");
            assert_eq!(st.decode_download_p95, Duration::from_micros(40));
            assert_eq!(st.decode_copy_p95, Duration::from_micros(200));
            assert_eq!(st.decode_transfer_p95, Duration::from_micros(240));
            assert!(!st.decode_pressure);
        }
        // Quadro só com transferência (sem segmento de decode válido)
        // não cria nem move a amostra de decode exposta.
        t.note_frame(
            true,
            TransferTimings {
                download: Duration::from_micros(40),
                plane_copy: Duration::from_micros(200),
            },
        );
        note_decoder_snapshot(&stats, t.snapshot(), None);
        let st = stats.lock().unwrap();
        assert_eq!(st.decode_samples, 20);
        assert_eq!(st.decode_latest, Some(Duration::from_millis(15)));
        assert_eq!(st.decoder_frames, 21);
    }

    #[test]
    fn pressure_sink_is_idempotent_limited_and_sequence_bounded() {
        let mut sink = PressureSink::new("0123456789ab".into());
        assert_eq!(sink.pending(), None, "nada oferecido, nada pendente");
        // Borda oferecida antes do canal abrir fica retida para o envio.
        sink.offer(true);
        let on = sink.pending().expect("borda retida");
        assert_eq!(
            on,
            PressureOut {
                seq: 1,
                active: true,
                text: "idp1 0123456789ab 1 on".into(),
            }
        );
        // Re-gerar antes do envio produz a mesma mensagem (retry seguro).
        assert_eq!(sink.pending(), Some(on.clone()));
        sink.mark_sent(&on);
        assert_eq!(sink.pending(), None);
        // Ofertar o mesmo estado de novo é no-op (idempotente).
        sink.offer(true);
        assert_eq!(sink.pending(), None);
        // Transição contrária vira a próxima mensagem, com seq seguinte.
        sink.offer(false);
        let off = sink.pending().expect("recuperação pendente");
        assert_eq!((off.seq, off.active), (2, false));
        assert_eq!(off.text, "idp1 0123456789ab 2 off");
        // Marcar uma saída já superada (duplicata tardia) não avança nada.
        sink.mark_sent(&on);
        assert_eq!(sink.pending(), Some(off.clone()));
        sink.mark_sent(&off);
        assert_eq!(sink.pending(), None);
        sink.mark_sent(&off);
        assert_eq!(sink.pending(), None, "marcação duplicada é no-op");
    }

    #[test]
    fn links_reject_incomplete_forms() {
        // Generic incompleteness, independent of the invite shape: a missing token
        // (distinct from the empty `t=` already covered in `links`), a token-only
        // paste with no room/addr, an empty LAN addr, and interior whitespace
        // (leading/trailing whitespace is trimmed, see `links`).
        assert!(parse_link("instscreen://#s=room1").is_err());
        assert!(parse_link("http://192.168.0.5:8787/#").is_err());
        assert!(parse_link("#t=abc").is_err());
        assert!(parse_link("192.168.0.5:8787/#t=abc").is_err());
        assert!(parse_link("http:///#t=abc").is_err());
        assert!(parse_link("instscreen://#s=room1&t=to ken").is_err());
    }

    #[test]
    fn canonical_sala_link_parses_id_and_token_intact() {
        assert_eq!(
            parse_link("instscreen://sala/room1#t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
    }

    #[test]
    fn link_route_selects_lan_http_vs_mqtt_gathering() {
        // The link that generates the offer selects the gathering route: LAN
        // HTTP skips STUN (2.3), MQTT (fixed room or ephemeral invite, any
        // accepted link spelling) keeps reflexive collection. Together with
        // rtc::tests::lan_http_skips_stun_attempt_but_mqtt_collects_reflexive
        // this pins both ends of the LAN path and the untouched MQTT path.
        assert_eq!(
            offer_route(&parse_link(" http://192.168.0.5:8787/#t=abc ").unwrap()),
            crate::rtc::OfferRoute::LanHttp
        );
        for spelling in [
            "instscreen://sala/room1#t=tok",
            "instscreen://#s=room1&t=tok",
            "https://instscreen.com.br/#s=room1&t=tok",
        ] {
            assert_eq!(
                offer_route(&parse_link(spelling).unwrap()),
                crate::rtc::OfferRoute::Mqtt,
                "{spelling}"
            );
        }
    }

    #[test]
    fn canonical_sala_link_rejects_missing_duplicated_or_ambiguous_fields() {
        // Absent ID or token in the canonical form.
        assert!(parse_link("instscreen://sala/#t=tok").is_err());
        assert!(parse_link("instscreen://sala/room1#").is_err());
        assert!(parse_link("instscreen://sala/room1#t=").is_err());
        // Duplicated token field is ambiguous, never first-wins.
        assert!(parse_link("instscreen://sala/room1#t=tok&t=tok2").is_err());
        // Room named twice: path segment and legacy fragment field.
        assert!(parse_link("instscreen://sala/room1#s=room2&t=tok").is_err());
        // Extra path segment makes the ID ambiguous.
        assert!(parse_link("instscreen://sala/room1/extra#t=tok").is_err());
    }

    #[test]
    fn detects_ipv6_candidates_accurately() {
        let ipv4_only = "v=0\r\n\
            a=candidate:1 1 udp 2122260223 192.168.0.28 50000 typ host\r\n\
            a=candidate:2 1 udp 1686052607 177.192.7.129 4500 typ srflx raddr 0.0.0.0 rport 0\r\n";
        assert!(!sdp_has_ipv6(ipv4_only));

        let with_v6 = "v=0\r\n\
            a=candidate:1 1 udp 2122260223 192.168.0.28 50000 typ host\r\n\
            a=candidate:2 1 udp 2130706431 2804:14d:5c40:4bc4::11a8 50001 typ host\r\n";
        assert!(sdp_has_ipv6(with_v6));
        assert!(!sdp_has_ipv6(""));
    }

    #[test]
    fn ice_error_distinguishes_ipv6_sides() {
        let link = Link::Internet {
            room: "r".into(),
            token: "t".into(),
        };
        let msg = |local_v6, remote_v6| match end_phase(
            End::Ice {
                local_v6,
                remote_v6,
            },
            &link,
        ) {
            Phase::Ended { text, .. } => text,
            other => panic!("unexpected phase: {other:?}"),
        };
        assert!(msg(true, true).contains("IPv6 nos dois lados"));
        assert!(msg(false, true).contains("Seu PC/roteador está sem IPv6"));
        assert!(msg(true, false).contains("Quem transmite está sem IPv6"));
        assert!(msg(false, false).contains("Nenhum dos dois lados tem IPv6"));
    }

    // ---- Sala fixa Internet: esperar/recuperar (objetivo 1.4) ----
    // Os cenários da etapa 3 exercitam `recover_internet_attempt`, a mesma
    // política que o `watch_loop` executa em produção. O bool de `res` é
    // "quadro entregue ao slot nesta tentativa" (não ICE Connected); ICE real
    // vira diagnóstico inicial/reconexão, enquanto watchdog de vídeo, erro
    // local/transporte e sinalização preservam o retry/contagem da etapa 3
    // sem publicar motivo de firewall/CGNAT. note_frame_delivered continua
    // gravando slot, tracker e Phase::Live; o ICE Connected não marca Live.

    fn notice_1_4(
        instance: &str,
        revision: u64,
        kind: crate::relay::PresenceKind,
    ) -> crate::relay::PresenceNotice {
        crate::relay::PresenceNotice {
            instance: instance.into(),
            connection: 1,
            revision,
            kind,
            expires_at: 2_000,
        }
    }

    fn frame_1_4(w: u32, h: u32) -> Nv12 {
        Nv12 {
            w,
            h,
            stride: w,
            rows: h,
            data: vec![0; 8],
            pool: None,
        }
    }

    fn ctx_1_4(stopped: bool) -> Ctx {
        Ctx {
            phase: Arc::new(Mutex::new(Phase::Connecting(String::new()))),
            stats: Arc::default(),
            volume: Arc::new(AtomicU32::new(0)),
            presence_state: Arc::new(Mutex::new(None)),
            tracker: Arc::new(Mutex::new(crate::stats::FrameLatencyTracker::new())),
            stop: Arc::new(AtomicBool::new(stopped)),
            connection: Arc::new(Mutex::new(Connection::new())),
            attempt_meta: Arc::new(Mutex::new(AttemptMeta::default())),
            dtls_connected: Arc::new(AtomicBool::new(false)),
            attempt_first_frame: Arc::new(AtomicBool::new(false)),
            repaint: Arc::new(|| {}),
            tracks: [TrackHandle::new(), TrackHandle::new()],
            screen_absent: Arc::new(AtomicBool::new(false)),
            focus_state: Arc::new(Mutex::new(SharedFocus::new())),
            target: None,
            budget: Arc::new(crate::stats::SharedDecodeBudget::default()),
            budget_owner: "w0:".into(),
            standalone: false,
        }
    }

    fn internet_meta_1_4() -> AttemptMeta {
        AttemptMeta {
            sdp_authenticated: true,
            local_v6: false,
            remote_v6: false,
        }
    }

    // Falha transitória sem quadro entregue (não-ICE): sempre outra espera
    // cancelável, sem consumir o contador pós-vídeo nem marcar entrega.
    fn wait_without_frame_1_4(res: std::result::Result<(), (End, bool)>) {
        let mut connection = Connection::new();
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt(
            &mut connection,
            res,
            internet_meta_1_4(),
            &mut state,
            Instant::now(),
        );
        match recovery {
            InternetRecovery::Wait {
                delay,
                dropped_after_video,
                ..
            } => {
                assert_eq!(delay, Duration::from_secs(3));
                assert!(!dropped_after_video);
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert!(!state.ever_delivered);
        assert_eq!(state.retries, 0);
        assert_eq!(connection.diagnostic(), None);
    }

    // ICE real antes do primeiro quadro: diagnóstico inicial, sem entrega e
    // com retry agendado (2s na primeira tentativa).
    fn initial_ice_retry_1_4(res: std::result::Result<(), (End, bool)>) -> ScheduledRetry {
        let mut connection = Connection::new();
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt(
            &mut connection,
            res,
            internet_meta_1_4(),
            &mut state,
            Instant::now(),
        );
        let InternetRecovery::IceRetry {
            retry,
            delivered,
            dropped_after_video,
        } = recovery
        else {
            panic!("expected IceRetry, got {recovery:?}");
        };
        assert!(!delivered);
        assert!(!dropped_after_video);
        assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
        assert_eq!(retry.diagnostic.attempt, 1);
        assert_eq!(retry.delay, Duration::from_secs(2));
        assert!(!state.ever_delivered);
        assert_eq!(state.retries, 0);
        assert!(matches!(connection.state(), ConnectionState::Retrying(_)));
        retry
    }

    #[allow(clippy::type_complexity)]
    fn slot_and_tracker_1_4(
        t0: Instant,
    ) -> (
        Arc<Mutex<Option<Nv12>>>,
        Arc<Mutex<Phase>>,
        Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    ) {
        let tracker = Arc::new(Mutex::new(crate::stats::FrameLatencyTracker::new()));
        tracker.lock().unwrap().started(t0);
        (
            Arc::default(),
            Arc::new(Mutex::new(Phase::Connecting("conectando".into()))),
            tracker,
        )
    }

    fn deliver_1_4(
        frame: &Arc<Mutex<Option<Nv12>>>,
        phase: &Arc<Mutex<Phase>>,
        tracker: &Arc<Mutex<crate::stats::FrameLatencyTracker>>,
        w: u32,
        h: u32,
        at: Instant,
    ) {
        note_frame_delivered(frame, phase, tracker, frame_1_4(w, h), at);
    }

    fn slot_size_1_4(frame: &Arc<Mutex<Option<Nv12>>>) -> Option<(u32, u32)> {
        frame.lock().unwrap().as_ref().map(|f| (f.w, f.h))
    }

    #[test]
    fn internet_absence_and_retained_hints_wait_without_video_or_end() {
        use crate::relay::{PresenceGate, PresenceKind, RoomDecision};
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        // Convite entrado antes de qualquer transmissão e sem presença:
        // sinalização sem resposta ou queda antes da imagem só renovam a
        // espera, quantas vezes for.
        assert_eq!(gate.decision(1_000), RoomDecision::Waiting);
        for _ in 0..4 {
            wait_without_frame_1_4(Err((End::Signal("sem resposta".into()), false)));
        }
        wait_without_frame_1_4(Err((End::Dropped, false)));
        // App do dono aberto e ocioso: retido Online mantém a espera.
        gate.note_retained(
            "broker-a",
            &notice_1_4("instancia-a", 1, PresenceKind::Online),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Waiting);
        wait_without_frame_1_4(Err((End::Dropped, false)));
        // Retido Live só orienta a tentativa: não confirma, não produz vídeo
        // e não encerra a espera quando a sinalização não responde.
        gate.note_retained(
            "broker-a",
            &notice_1_4("instancia-a", 2, PresenceKind::Live),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Attempt);
        wait_without_frame_1_4(Err((End::Signal("sem resposta".into()), false)));
        wait_without_frame_1_4(Err((End::Dropped, false)));
    }

    #[test]
    fn internet_only_valid_response_unlocks_connect_attempt() {
        use crate::relay::{PresenceGate, PresenceKind, RoomDecision};
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            "broker-a",
            &notice_1_4("instancia-a", 1, PresenceKind::Live),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Attempt);
        // Resposta autenticada de outra tentativa não confirma esta.
        gate.note_response(
            "broker-a",
            "attempt-antiga",
            &notice_1_4("instancia-a", 2, PresenceKind::Live),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Attempt);
        // Resposta válida da tentativa corrente confirma: a sessão pode
        // conectar (resposta -> accept_answer -> run/ICE).
        gate.note_response(
            "broker-a",
            "attempt-1",
            &notice_1_4("instancia-a", 2, PresenceKind::Live),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Live);
        // Connect permitido pela resposta válida, mas ainda sem nenhum quadro
        // entregue: ICE real vira diagnóstico inicial (retry agendado);
        // sinalização ou queda transitória seguem esperando, nunca End — o
        // espectador segue na sala e volta a assistir sozinho quando a imagem
        // chegar.
        for res in [
            Err((End::Signal("sem resposta".into()), false)),
            Err((End::Dropped, false)),
        ] {
            wait_without_frame_1_4(res);
        }
        let ice = Err((
            End::Ice {
                local_v6: true,
                remote_v6: false,
            },
            false,
        ));
        let retry = initial_ice_retry_1_4(ice);
        assert_eq!(retry.diagnostic.code.as_str(), "ICE-TIMEOUT");
        // O mesmo erro ICE sem resposta válida também gera diagnóstico inicial.
        let ice = Err((
            End::Ice {
                local_v6: true,
                remote_v6: false,
            },
            false,
        ));
        assert_eq!(initial_ice_retry_1_4(ice).diagnostic.attempt, 1);
    }

    #[test]
    fn internet_first_image_is_first_frame_delivered_not_ice_or_packet() {
        let t0 = Instant::now();
        let (frame, phase, tracker) = slot_and_tracker_1_4(t0);
        // ICE connected / primeiro pacote H.264 passam por run() sem chamar
        // note_frame_delivered: nem slot, nem status Live, nem métrica nascem
        // deles. A falha ICE real antes da imagem agenda retry inicial sem
        // entregar nem encerrar a sala.
        let retry = initial_ice_retry_1_4(Err((
            End::Ice {
                local_v6: false,
                remote_v6: false,
            },
            false,
        )));
        assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
        assert!(matches!(*phase.lock().unwrap(), Phase::Connecting(_)));
        assert!(frame.lock().unwrap().is_none());
        assert_eq!(tracker.lock().unwrap().entry_latency(), None);
        assert!(!tracker.lock().unwrap().has_delivered());
        // A primeira imagem é o primeiro quadro do decode_loop entregue ao
        // slot do viewer: só aí nascem status Live e latência de entrada, e
        // o segundo quadro não move essa latência.
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            640,
            360,
            t0 + Duration::from_millis(1_200),
        );
        assert_eq!(slot_size_1_4(&frame), Some((640, 360)));
        assert_eq!(*phase.lock().unwrap(), Phase::Live);
        assert_eq!(
            tracker.lock().unwrap().entry_latency(),
            Some(Duration::from_millis(1_200))
        );
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            640,
            360,
            t0 + Duration::from_millis(1_250),
        );
        assert_eq!(
            tracker.lock().unwrap().entry_latency(),
            Some(Duration::from_millis(1_200))
        );
    }

    #[test]
    fn internet_drop_after_delivered_frame_keeps_last_and_retries_unbounded() {
        let t0 = Instant::now();
        let (frame, phase, tracker) = slot_and_tracker_1_4(t0);
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            640,
            360,
            t0 + Duration::from_millis(800),
        );
        let mut connection = Connection::new();
        connection.observe(ConnectionEvent::FirstFrame, t0 + Duration::from_millis(800));
        let mut state = InternetRetryState::default();
        let now = t0 + Duration::from_millis(800);
        // Watchdog com ICE conectado (decoder morto): recupera pelo backoff
        // da etapa 3, sem publicar ICE-TIMEOUT nem motivo de firewall/CGNAT.
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((End::Stalled, true)),
            internet_meta_1_4(),
            &mut state,
            now,
        );
        match recovery {
            InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } => {
                assert_eq!(delay, Duration::from_secs(2));
                assert!(dropped_after_video);
                assert_eq!(msg, "Conexão caiu. Reconectando em 2s…");
                assert!(!msg.contains("ICE-TIMEOUT"));
                assert!(!msg.contains("CGNAT"));
                assert!(!msg.contains("firewall"));
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert!(state.ever_delivered);
        assert_eq!(state.retries, 1);
        assert_eq!(connection.diagnostic(), None);
        // Dono fora ou tentativa frustrada: o loop segue sozinho, sem teto de
        // tentativas, e o slot continua com o último quadro entregue.
        for n in 2..=12u64 {
            let recovery = recover_internet_attempt(
                &mut connection,
                Err((End::Signal("sem resposta".into()), false)),
                internet_meta_1_4(),
                &mut state,
                now + Duration::from_secs(n),
            );
            let InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } = recovery
            else {
                panic!("expected Wait, got {recovery:?}");
            };
            assert!(dropped_after_video);
            assert_eq!(state.retries, n);
            assert_eq!(delay, internet_reconnect_delay(n));
            assert!(msg.contains(&format!("{}s", delay.as_secs())));
            assert!(!msg.contains("ICE-TIMEOUT"));
            assert!(!msg.contains("CGNAT"));
            assert!(!msg.contains("firewall"));
            assert_eq!(connection.diagnostic(), None);
            assert_eq!(
                slot_size_1_4(&frame),
                Some((640, 360)),
                "último quadro retido durante a reconexão"
            );
        }
        assert_eq!(state.retries, 12);
    }

    #[test]
    fn ice_connected_frozen_video_recovers_without_ice_timeout() {
        let t0 = Instant::now();
        // O watchdog dispara com transporte conectado (Internet e LAN) e
        // escolhe VideoStall; a sessão converte isso em End::Stalled, nunca
        // em End::Ice.
        assert!(video_watchdog_expired(
            true,
            true,
            false,
            Some(t0),
            t0 + Duration::from_secs(10)
        ));
        assert!(!video_watchdog_expired(
            true,
            true,
            false,
            Some(t0),
            t0 + Duration::from_millis(9_999)
        ));
        assert!(
            video_watchdog_expired(false, true, false, Some(t0), t0 + Duration::from_secs(10)),
            "LAN conectada sem primeiro quadro também precisa do watchdog"
        );
        assert!(!video_watchdog_expired(
            false,
            true,
            false,
            Some(t0),
            t0 + Duration::from_millis(9_999)
        ));
        let end = attempt_end(true, true, RunFailure::VideoStall, false, false);
        assert_eq!(end, End::Stalled);
        let lan_end = attempt_end(false, true, RunFailure::VideoStall, false, false);
        assert_eq!(
            lan_end,
            End::Stalled,
            "LAN conectada sem primeiro quadro termina como stall, não ICE"
        );
        let mut lan_live = false;
        let mut lan_retries = 0u64;
        assert_eq!(
            step_watch_retry(Err((lan_end, false)), &mut lan_live, &mut lan_retries),
            RetryStep::End(End::Stalled),
            "falha inicial na LAN sem primeiro quadro vai para 3.1, sem loop em 2.2"
        );
        let phase = end_phase(
            End::Stalled,
            &Link::Lan {
                addr: "192.168.0.10:9000".into(),
                token: "t".into(),
            },
        );
        assert!(matches!(phase, Phase::Ended { .. }));
        let mut connection = Connection::new();
        connection.observe(ConnectionEvent::FirstFrame, t0 + Duration::from_secs(1));
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((end, true)),
            internet_meta_1_4(),
            &mut state,
            t0 + Duration::from_secs(11),
        );
        match recovery {
            InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } => {
                assert!(dropped_after_video);
                assert_eq!(delay, Duration::from_secs(2));
                assert!(!msg.contains("ICE-TIMEOUT"));
                assert!(!msg.contains("CGNAT"));
                assert!(!msg.contains("firewall"));
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert!(state.ever_delivered);
        assert_eq!(state.retries, 1);
        assert_eq!(connection.diagnostic(), None);
    }

    #[test]
    fn ice_disconnected_grace_blocks_video_watchdog_until_ice_loss() {
        let t0 = Instant::now();
        let last_frame = Some(t0);
        let disconnected_at = Some(t0 + Duration::from_secs(7));
        let watchdog_at = t0 + Duration::from_secs(10);
        // Last frame at t0, ICE Disconnected at t0+7s: at t0+10s the 10 s
        // watchdog age is reached, but the 4 s ICE reconnection window is
        // still running, so the watchdog must not fire.
        assert!(!ice_disconnect_expired(disconnected_at, watchdog_at));
        assert!(!video_watchdog_expired(
            true,
            true,
            disconnected_at.is_some(),
            last_frame,
            watchdog_at
        ));
        // At t0+11s the 4 s ICE window expires: the verdict is ICE lost,
        // never a video stall, even though the frame is 11 s old.
        let lost_at = t0 + Duration::from_secs(11);
        assert!(ice_disconnect_expired(disconnected_at, lost_at));
        let end = attempt_end(true, true, RunFailure::IceLost, false, false);
        assert_eq!(
            end,
            End::Ice {
                local_v6: false,
                remote_v6: false,
            }
        );
        assert_ne!(end, End::Stalled);
    }

    #[test]
    fn real_ice_loss_after_frame_is_reconnection() {
        let t0 = Instant::now();
        let end = attempt_end(true, true, RunFailure::IceLost, true, false);
        assert_eq!(
            end,
            End::Ice {
                local_v6: true,
                remote_v6: false,
            }
        );
        let mut connection = Connection::new();
        connection.observe(ConnectionEvent::FirstFrame, t0 + Duration::from_secs(1));
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((end, true)),
            internet_meta_1_4(),
            &mut state,
            t0 + Duration::from_secs(5),
        );
        let InternetRecovery::IceRetry {
            retry,
            delivered,
            dropped_after_video,
        } = recovery
        else {
            panic!("expected IceRetry, got {recovery:?}");
        };
        assert!(delivered);
        assert!(dropped_after_video);
        assert_eq!(retry.diagnostic.kind, FailureKind::Reconnection);
        assert_eq!(retry.diagnostic.code.as_str(), "ICE-TIMEOUT");
        assert_eq!(retry.diagnostic.attempt, 1);
        assert_eq!(retry.delay, Duration::from_secs(2));
        assert!(state.ever_delivered);
        assert_eq!(state.retries, 0);
    }

    #[test]
    fn local_transport_failure_without_ice_evidence_is_not_ice_timeout() {
        let t0 = Instant::now();
        let end = attempt_end(true, true, RunFailure::Transport, false, false);
        assert_eq!(end, End::Transport);
        let mut connection = Connection::new();
        connection.observe(ConnectionEvent::FirstFrame, t0 + Duration::from_secs(1));
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((end, true)),
            internet_meta_1_4(),
            &mut state,
            t0 + Duration::from_secs(5),
        );
        match recovery {
            InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } => {
                assert!(dropped_after_video);
                assert_eq!(delay, Duration::from_secs(2));
                assert!(msg.starts_with("Conexão caiu."));
                assert!(!msg.contains("ICE-TIMEOUT"));
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert_eq!(state.retries, 1);
        assert_eq!(connection.diagnostic(), None);
    }

    #[test]
    fn internet_new_owner_session_same_invite_resumes_without_user_input() {
        let t0 = Instant::now();
        let (frame, phase, tracker) = slot_and_tracker_1_4(t0);
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            640,
            360,
            t0 + Duration::from_millis(500),
        );
        let mut connection = Connection::new();
        connection.observe(ConnectionEvent::FirstFrame, t0 + Duration::from_millis(500));
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((End::Stalled, true)),
            internet_meta_1_4(),
            &mut state,
            t0 + Duration::from_millis(500),
        );
        match recovery {
            InternetRecovery::Wait {
                delay,
                dropped_after_video,
                ..
            } => {
                assert_eq!(delay, Duration::from_secs(2));
                assert!(dropped_after_video);
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert_eq!(state.retries, 1);
        tracker
            .lock()
            .unwrap()
            .disconnected(t0 + Duration::from_secs(5));
        // Sessão do dono caiu: nova sinalização sem resposta não encerra.
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((End::Signal("sem resposta".into()), false)),
            internet_meta_1_4(),
            &mut state,
            t0 + Duration::from_secs(5),
        );
        match recovery {
            InternetRecovery::Wait {
                delay,
                dropped_after_video,
                ..
            } => {
                assert_eq!(delay, Duration::from_secs(4));
                assert!(dropped_after_video);
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert_eq!(state.retries, 2);
        // Nova sessão do dono com o mesmo convite: o loop aberto entrega o
        // próximo quadro sem o usuário reentrar o link. A retomada é medida
        // a partir da queda; a latência de entrada fica a original.
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            800,
            450,
            t0 + Duration::from_secs(9),
        );
        connection.observe(ConnectionEvent::FirstFrame, t0 + Duration::from_secs(9));
        assert_eq!(slot_size_1_4(&frame), Some((800, 450)));
        {
            let tracker = tracker.lock().unwrap();
            assert_eq!(tracker.entry_latency(), Some(Duration::from_millis(500)));
            assert_eq!(tracker.resume_latency(), Some(Duration::from_secs(4)));
        }
        // Entregar de novo zera o backoff para a próxima queda.
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((End::Stalled, true)),
            internet_meta_1_4(),
            &mut state,
            t0 + Duration::from_secs(9),
        );
        match recovery {
            InternetRecovery::Wait {
                delay,
                dropped_after_video,
                ..
            } => {
                assert_eq!(delay, Duration::from_secs(2));
                assert!(dropped_after_video);
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert_eq!(state.retries, 1);
    }

    #[test]
    fn internet_explicit_refusal_is_terminal_and_cancellation_stops() {
        // Recusa explícita do dono é terminal em qualquer estado.
        for _ in 0..3 {
            let mut connection = Connection::new();
            let mut state = InternetRetryState {
                ever_delivered: true,
                retries: 4,
            };
            assert_eq!(
                recover_internet_attempt(
                    &mut connection,
                    Err((End::Refused("recusado pelo dono".into()), true)),
                    internet_meta_1_4(),
                    &mut state,
                    Instant::now(),
                ),
                InternetRecovery::Terminal(End::Refused("recusado pelo dono".into()))
            );
        }
        // Cancelar (Drop/Parar) encerra sem nova tentativa, entregue ou não.
        for delivered in [false, true] {
            let mut connection = Connection::new();
            let mut state = InternetRetryState {
                ever_delivered: delivered,
                retries: 0,
            };
            assert_eq!(
                recover_internet_attempt(
                    &mut connection,
                    Err((End::Stopped, delivered)),
                    internet_meta_1_4(),
                    &mut state,
                    Instant::now(),
                ),
                InternetRecovery::Stop
            );
            assert_eq!(
                recover_internet_attempt(
                    &mut connection,
                    Ok(()),
                    internet_meta_1_4(),
                    &mut state,
                    Instant::now(),
                ),
                InternetRecovery::Stop
            );
        }
        // Wait explícito do anfitrião preserva a mensagem; uma entrega nesta
        // tentativa marca entrega e, após vídeo, entra no backoff pós-vídeo.
        let mut connection = Connection::new();
        let mut state = InternetRetryState {
            ever_delivered: false,
            retries: 3,
        };
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((End::Wait("aguardando o dono".into()), true)),
            internet_meta_1_4(),
            &mut state,
            Instant::now(),
        );
        match recovery {
            InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } => {
                assert_eq!(msg, "aguardando o dono");
                assert_eq!(delay, Duration::from_secs(2));
                assert!(dropped_after_video);
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert!(state.ever_delivered);
        assert_eq!(state.retries, 1);
        assert_eq!(connection.diagnostic(), None);
        // O pause que o loop usa entre tentativas não dorme com o viewer
        // fechado: stop já marcado retorna na primeira checagem.
        assert!(!pause(&ctx_1_4(true), Duration::from_secs(3_600)));
        assert!(pause(&ctx_1_4(false), Duration::ZERO));
    }

    #[test]
    fn internet_reconnect_backoff_grows_to_a_cap() {
        assert_eq!(internet_reconnect_delay(0), internet_reconnect_delay(1));
        assert_eq!(internet_reconnect_delay(1), Duration::from_secs(2));
        assert_eq!(internet_reconnect_delay(2), Duration::from_secs(4));
        assert_eq!(internet_reconnect_delay(3), Duration::from_secs(8));
        assert_eq!(internet_reconnect_delay(4), Duration::from_secs(16));
        assert_eq!(internet_reconnect_delay(5), Duration::from_secs(30));
        // Teto saturating: contagem alta não estoura nem passa do limite.
        assert_eq!(internet_reconnect_delay(1_024), Duration::from_secs(30));
        let mut previous = internet_reconnect_delay(1);
        for n in 2..=64u64 {
            let delay = internet_reconnect_delay(n);
            assert!(delay >= previous && delay <= Duration::from_secs(30));
            previous = delay;
        }
    }

    #[test]
    fn live_hint_prompts_immediately_without_consuming_backoff_or_ever_delivered() {
        // Antes do primeiro vídeo e depois dele, com qualquer contagem de
        // backoff: a pista nova ao vivo retenta já, sem gastar nem zerar
        // o contador e sem mexer no ever_delivered.
        for (delivered, retries0) in [(false, 0u64), (false, 5), (true, 7)] {
            let mut connection = Connection::new();
            let mut state = InternetRetryState {
                ever_delivered: delivered,
                retries: retries0,
            };
            assert_eq!(
                recover_internet_attempt(
                    &mut connection,
                    Err((End::LiveHint, false)),
                    internet_meta_1_4(),
                    &mut state,
                    Instant::now(),
                ),
                InternetRecovery::PromptRetry {
                    dropped_after_video: delivered,
                },
                "pista ao vivo durante a request não espera 3s nem o backoff de até 30s"
            );
            assert_eq!(state.ever_delivered, delivered);
            assert_eq!(state.retries, retries0, "prompt não consome o backoff");
            assert_eq!(connection.diagnostic(), None);
        }
        // Renovação/timeout seguem na política normal: antes do vídeo,
        // espera fixa; depois dele, o backoff a partir da contagem atual.
        let mut connection = Connection::new();
        let mut state = InternetRetryState {
            ever_delivered: false,
            retries: 5,
        };
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((End::Signal("sem resposta".into()), false)),
            internet_meta_1_4(),
            &mut state,
            Instant::now(),
        );
        match recovery {
            InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } => {
                assert_eq!(msg, "Aguardando quem transmite…");
                assert_eq!(delay, Duration::from_secs(3));
                assert!(!dropped_after_video);
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert_eq!(state.retries, 5);
        let mut connection = Connection::new();
        connection.observe(ConnectionEvent::FirstFrame, Instant::now());
        let mut state = InternetRetryState {
            ever_delivered: true,
            retries: 7,
        };
        let recovery = recover_internet_attempt(
            &mut connection,
            Err((End::Signal("sem resposta".into()), false)),
            internet_meta_1_4(),
            &mut state,
            Instant::now(),
        );
        match recovery {
            InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } => {
                assert!(dropped_after_video);
                assert_eq!(state.retries, 8);
                assert_eq!(delay, internet_reconnect_delay(8));
                assert_eq!(
                    msg,
                    format!("Conexão caiu. Reconectando em {}s…", delay.as_secs())
                );
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert_eq!(connection.diagnostic(), None);
        // LAN nunca produz LiveHint, mas o passo LAN trata qualquer End
        // não-Wait/Refused pelo caminho de sempre (sem PromptRetry).
        let mut ever_live = false;
        let mut retries = 0u64;
        assert_eq!(
            step_watch_retry(Err((End::LiveHint, false)), &mut ever_live, &mut retries),
            RetryStep::End(End::LiveHint)
        );
    }

    #[test]
    fn signal_fan_in_preserves_typed_host_timeout_across_mixed_errors() {
        use crate::relay::{host_response_timeout_error, is_host_response_timeout};
        for timeout_first in [true, false] {
            let (tx, rx) = channel();
            if timeout_first {
                tx.send(Err(host_response_timeout_error())).unwrap();
                tx.send(Err(anyhow!("broker-b: conexão recusada"))).unwrap();
            } else {
                tx.send(Err(anyhow!("broker-a: conexão recusada"))).unwrap();
                tx.send(Err(host_response_timeout_error())).unwrap();
            }
            drop(tx);
            let out = collect_signal_results(rx, || {});
            match out {
                Err(SignalFailure::Other(e)) => {
                    assert!(
                        is_host_response_timeout(&e),
                        "timeout tipado preservado (timeout_first={timeout_first}): {e:#}"
                    );
                }
                other => panic!(
                    "esperado Other com timeout tipado (timeout_first={timeout_first}), obtido {other:?}"
                ),
            }
        }

        // Authenticated response and Live hint keep precedence over the
        // mixed typed-timeout/transport failures.
        let (tx, rx) = channel();
        tx.send(Err(host_response_timeout_error())).unwrap();
        tx.send(Err(anyhow!("transporte"))).unwrap();
        tx.send(Ok(serde_json::json!({ "res": { "answer": {} } })))
            .unwrap();
        drop(tx);
        assert!(collect_signal_results(rx, || {}).is_ok());
        let hinted = std::cell::Cell::new(false);
        let (tx, rx) = channel();
        tx.send(Err(host_response_timeout_error())).unwrap();
        tx.send(Err(anyhow!("transporte"))).unwrap();
        tx.send(Err(crate::relay::live_hint_retry_error())).unwrap();
        drop(tx);
        let out = collect_signal_results(rx, || hinted.set(true));
        assert!(matches!(out, Err(SignalFailure::LiveHintRetry)));
        assert!(hinted.get(), "pista dispara cancelamento dos irmãos");

        // A plain textual timeout without the typed marker is not promoted:
        // the historic first-error rule still applies.
        for plain_first in [true, false] {
            let (tx, rx) = channel();
            if plain_first {
                tx.send(Err(anyhow!("sem resposta do host"))).unwrap();
                tx.send(Err(anyhow!("broker-b: transporte"))).unwrap();
            } else {
                tx.send(Err(anyhow!("broker-a: transporte"))).unwrap();
                tx.send(Err(anyhow!("sem resposta do host"))).unwrap();
            }
            drop(tx);
            let out = collect_signal_results(rx, || {});
            match out {
                Err(SignalFailure::Other(e)) => {
                    assert!(
                        !is_host_response_timeout(&e),
                        "texto comum não vira timeout tipado: {e:#}"
                    );
                    let expected = if plain_first {
                        "sem resposta do host"
                    } else {
                        "broker-a"
                    };
                    assert!(
                        e.to_string().contains(expected),
                        "primeiro erro histórico preservado: {e:#}"
                    );
                }
                other => panic!("esperado Other, obtido {other:?}"),
            }
        }
    }

    #[test]
    fn signal_fan_in_live_hint_outranks_cancellations_but_available_response_wins() {
        use std::cell::Cell;
        let hinted = Cell::new(false);
        // A pista tipada não pode ser descartada pelos cancelamentos
        // concorrentes das threads irmãs (nem pelo último Err qualquer).
        let (tx, rx) = channel();
        tx.send(Err(anyhow!("cancelado"))).unwrap();
        tx.send(Err(crate::relay::live_hint_retry_error())).unwrap();
        tx.send(Err(anyhow!("cancelado"))).unwrap();
        drop(tx);
        let out = collect_signal_results(rx, || hinted.set(true));
        assert!(matches!(out, Err(SignalFailure::LiveHintRetry)));
        assert!(hinted.get(), "cancelamento prioritário disparado na pista");
        // Resposta autenticada já disponível vence mesmo chegando depois
        // do abort por pista: o fan-in drena em vez de retornar na pista.
        let (tx, rx) = channel();
        tx.send(Err(crate::relay::live_hint_retry_error())).unwrap();
        tx.send(Ok(serde_json::json!({ "res": { "answer": {} } })))
            .unwrap();
        tx.send(Err(anyhow!("cancelado"))).unwrap();
        drop(tx);
        let out = collect_signal_results(rx, || {});
        assert!(out.is_ok(), "resposta já disponível é aceita: {out:?}");
        // Sem pista, o primeiro erro dos brokers é o motivo reportado.
        let (tx, rx) = channel();
        tx.send(Err(anyhow!("broker-a fora"))).unwrap();
        tx.send(Err(anyhow!("cancelado"))).unwrap();
        drop(tx);
        let out = collect_signal_results(rx, || {});
        match out {
            Err(SignalFailure::Other(e)) => {
                assert!(e.to_string().contains("broker-a"), "motivo: {e:#}");
            }
            other => panic!("esperado Other do primeiro broker, obtido {other:?}"),
        }
        // Nenhum broker configurado: o motivo histórico é preservado.
        let (tx, rx) = channel();
        drop(tx);
        let out = collect_signal_results(rx, || {});
        match out {
            Err(SignalFailure::Other(e)) => {
                assert!(e.to_string().contains("nenhum servidor"), "motivo: {e:#}");
            }
            other => panic!("esperado Other padrão, obtido {other:?}"),
        }
    }

    // Irmão ainda conectando: segura o próprio Sender atrás de uma
    // barreira (canal local, sem rede nem sleep) até o teste liberá-lo.
    // Liberado, se o cancelamento já disparou, reporta como o broker real
    // reporta depois de `Conn::open`: erro "cancelado" daquela thread.
    // Roda o fan-in em thread própria e o observa com `recv_timeout`: o
    // retorno é confrontado com uma janela limitada, nunca com a conexão
    // do irmão. Nas duas vias (prompta ou timeout) a barreira é liberada
    // e as threads são juntadas, para o caminho vermelho não pendurar.
    // O `cancel` observado é o mesmo flag que em `signal` o callback da
    // pista marca e que o stop do usuário alimenta: cancelar continua
    // cancelando os irmãos.
    fn collect_with_still_connecting_sibling(
        queue_response: bool,
    ) -> (
        std::result::Result<serde_json::Value, SignalFailure>,
        Arc<AtomicBool>,
        bool,
    ) {
        use std::sync::Barrier;
        let (tx, rx) = channel::<Result<serde_json::Value>>();
        tx.send(Err(crate::relay::live_hint_retry_error())).unwrap();
        if queue_response {
            tx.send(Ok(serde_json::json!({ "res": { "answer": {} } })))
                .unwrap();
        }
        let sibling_tx = tx.clone();
        drop(tx);
        let barrier = Arc::new(Barrier::new(2));
        let cancel = Arc::new(AtomicBool::new(false));
        let sibling = {
            let barrier = barrier.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                barrier.wait();
                if cancel.load(Relaxed) {
                    let _ = sibling_tx.send(Err(anyhow!("cancelado")));
                }
            })
        };
        let (out_tx, out_rx) = channel();
        let collector = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                let out = collect_signal_results(rx, move || cancel.store(true, Relaxed));
                let _ = out_tx.send(out);
            })
        };
        let received = out_rx.recv_timeout(Duration::from_secs(2));
        let promptly = received.is_ok();
        barrier.wait();
        let _ = sibling.join();
        let _ = collector.join();
        let out = match received {
            Ok(out) => out,
            Err(_) => out_rx
                .recv()
                .expect("collector terminou sem reportar resultado"),
        };
        (out, cancel, promptly)
    }

    #[test]
    fn signal_fan_in_live_hint_abort_returns_within_bounded_window_while_sibling_still_connecting()
    {
        let (out, cancel, promptly) = collect_with_still_connecting_sibling(false);
        assert!(
            cancel.load(Relaxed),
            "abort por pista dispara o cancelamento dos irmãos"
        );
        assert!(
            matches!(out, Err(SignalFailure::LiveHintRetry)),
            "sem resposta, a pista tipada vence os cancelamentos: {out:?}"
        );
        assert!(
            promptly,
            "retorno em janela limitada sem esperar o irmão ainda conectando"
        );
    }

    #[test]
    fn signal_fan_in_live_hint_abort_keeps_already_available_response_while_sibling_still_connecting()
     {
        let (out, cancel, promptly) = collect_with_still_connecting_sibling(true);
        assert!(
            cancel.load(Relaxed),
            "abort por pista dispara o cancelamento dos irmãos"
        );
        assert!(
            promptly,
            "retorno em janela limitada sem esperar o irmão ainda conectando"
        );
        assert_eq!(
            out.expect("resposta já disponível não é descartada"),
            serde_json::json!({ "res": { "answer": {} } })
        );
    }

    // ---- 2.1: buffer nativo de 30-50 ms sobre a timeline de mídia ----
    // A saída é agendada pela timeline RTP/MediaData (alvo de 40 ms), não pela
    // chegada; a entrega ao slot continua sendo o carimbo de
    // note_frame_delivered (métricas na entrega).

    #[test]
    fn viewer_buffer_delay_is_between_30_and_50_ms() {
        assert!(VIEWER_BUFFER_DELAY >= Duration::from_millis(30));
        assert!(VIEWER_BUFFER_DELAY <= Duration::from_millis(50));
    }

    #[test]
    fn viewer_buffer_spaces_burst_by_media_time_not_arrival() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = TimedBuffer::with_limits(Duration::from_millis(40), 8, 1024);
        // Quatro AUs de mídia (0, 17, 33, 50 ms) chegam JUNTOS em t=100.
        // Deslocar cada chegada em +40 ms os soltaria todos juntos (jitter
        // intacto); a timeline de mídia os espaça de novo: saídas em
        // 140/157/173/190, intervalos iguais aos da mídia.
        for (id, m) in [(1u32, 0i64), (2, 17), (3, 33), (4, 50)] {
            assert!(b.push(at(100), id, 1, Some(m)));
        }
        assert_eq!(b.pop_due(at(139)), None, "nada sai antes do alvo");
        assert_eq!(b.pop_due(at(140)), Some(1));
        assert_eq!(b.pop_due(at(156)), None, "o segundo não sai junto");
        assert_eq!(b.pop_due(at(157)), Some(2));
        assert_eq!(b.pop_due(at(172)), None);
        assert_eq!(b.pop_due(at(173)), Some(3));
        assert_eq!(b.pop_due(at(189)), None);
        assert_eq!(b.pop_due(at(190)), Some(4));
        assert!(b.is_empty());
    }

    #[test]
    fn viewer_buffer_late_arrival_keeps_order_and_reanchors_after_gap() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = TimedBuffer::with_limits(Duration::from_millis(40), 8, 1024);
        assert!(b.push(at(0), 1u32, 1, Some(0))); // alvo em 40
        // Atrasados: o alvo já passou quando chegam; saem na chegada, em
        // ordem, sem ultrapassar o espaçamento de quem está na frente.
        assert!(b.push(at(70), 2u32, 1, Some(17)));
        assert!(b.push(at(75), 3u32, 1, Some(33)));
        assert_eq!(b.pop_due(at(40)), Some(1));
        assert_eq!(b.pop_due(at(70)), Some(2));
        assert_eq!(b.pop_due(at(75)), Some(3));
        // Gap (heartbeat/reconexão): fila vazia reancora com colchão novo,
        // mesmo com a mídia muito à frente da anterior.
        assert!(b.push(at(500), 4u32, 1, Some(1_000)));
        assert_eq!(b.pop_due(at(539)), None);
        assert_eq!(b.pop_due(at(540)), Some(4));
        assert!(b.is_empty());
    }

    // ---- R5 (2)(3)(5): saída efetiva por token, cadência
    // estável e coalescência de consultas de orçamento ----

    #[test]
    fn r5_submit_pendings_resolve_delayed_reordered_outputs_by_token() {
        // A submetido, depois B e C: a saída de B emerge durante a
        // chamada de C (atrasada/reordenada), várias saídas por
        // chamada -- cada uma resolve a SUA origem, nunca a do
        // submit que liberou a chamada.
        let info = |ticks: i64, media_ms: i64| AuSubmitInfo {
            identity: Some(crate::stats::AuIdentity {
                session: "sessao-teste".into(),
                key: "tela",
                rtp_ticks: ticks,
            }),
            media_ms: Some(media_ms),
        };
        let mut p = AuSubmitPendings::default();
        p.submit(1, info(9_000, 0)); // A
        p.submit(2, info(10_500, 16)); // B
        p.submit(3, info(12_000, 33)); // C
        // Saída sem token correlato: nada resolve, nada é
        // consumido (nunca FIFO no mais antigo).
        assert!(p.resolve(None).is_none());
        assert!(
            p.resolve(Some(99)).is_none(),
            "token desconhecido não resolve"
        );
        assert_eq!(p.len(), 3);
        // B sai primeiro (atrasado): identidade e mídia de B.
        let b = p.resolve(Some(2)).expect("B resolve");
        assert_eq!(b.identity.expect("identidade").rtp_ticks, 10_500);
        assert_eq!(b.media_ms, Some(16));
        // A sai depois, ainda como A; consumido não resolve de novo.
        let a = p.resolve(Some(1)).expect("A resolve");
        assert_eq!(a.identity.expect("identidade").rtp_ticks, 9_000);
        assert!(p.resolve(Some(1)).is_none());
        let c = p.resolve(Some(3)).expect("C resolve");
        assert_eq!(c.identity.expect("identidade").rtp_ticks, 12_000);
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn r5_submit_pendings_are_bounded_and_evict_oldest() {
        let info = AuSubmitInfo {
            identity: None,
            media_ms: None,
        };
        let mut p = AuSubmitPendings::default();
        for token in 1..=300u64 {
            p.submit(token, info.clone());
        }
        assert_eq!(p.len(), AU_SUBMIT_PENDINGS_MAX);
        assert!(p.resolve(Some(1)).is_none(), "evictado nunca resolve");
        assert!(p.resolve(Some(300)).is_some(), "mais novo resolve");
    }

    #[test]
    fn r5_snapshot_fps_first_frame_unstable_and_cadence_jump_resets() {
        // Primeiro quadro: sem espaçamento, fps ausente/instável.
        let (fps, samples) = snapshot_fps_step(None, Some(0), None, 0);
        assert_eq!((fps, samples), (None, 0));
        // Regime ~60: estável só após os espaçamentos mínimos.
        let (fps, s1) = snapshot_fps_step(Some(0), Some(16), fps, samples);
        assert_eq!(s1, 1);
        let (fps, s2) = snapshot_fps_step(Some(16), Some(33), fps, s1);
        assert_eq!(s2, 2);
        let (fps, s3) = snapshot_fps_step(Some(33), Some(50), fps, s2);
        assert_eq!(s3, 3);
        assert!(fps.is_some_and(|f| f > 55.0), "fps ~60: {fps:?}");
        // Espaçamento duplicado/reordenado não mexe em nada.
        assert_eq!(snapshot_fps_step(Some(50), Some(50), fps, s3), (fps, s3));
        assert_eq!(snapshot_fps_step(Some(50), Some(40), fps, s3), (fps, s3));
        // Queda para ~30 (33 ms): regime reinicia instável com o
        // fps novo (nunca mistura cadências no EMA).
        let (fps30, s1) = snapshot_fps_step(Some(50), Some(83), fps, s3);
        assert_eq!(s1, 1);
        assert!(
            fps30.is_some_and(|f| (29.5..31.5).contains(&f)),
            "{fps30:?}"
        );
        let (fps30, s2) = snapshot_fps_step(Some(83), Some(116), fps30, s1);
        let (fps30, s3) = snapshot_fps_step(Some(116), Some(149), fps30, s2);
        assert_eq!(s3, 3);
        // 30 -> 60 na MESMA dimensão: reinicia no instante 62,5 --
        // nunca usa custo abaixo do real herdando o 30 anterior.
        let (fps60, s1) = snapshot_fps_step(Some(149), Some(165), fps30, s3);
        assert_eq!(s1, 1, "transição instável: sem crédito");
        assert_eq!(fps60, Some(62.5));
        let (fps60, s2) = snapshot_fps_step(Some(165), Some(181), fps60, s1);
        let (fps60, s3) = snapshot_fps_step(Some(181), Some(198), fps60, s2);
        assert_eq!(s3, 3, "estável de novo na cadência nova");
        assert!(fps60.is_some_and(|f| f > 55.0), "{fps60:?}");
    }

    #[test]
    fn r6_size_change_resets_snapshot_fps_even_without_cost_or_token() {
        // R6 (2): mudança de tamanho no primeiro quadro SEM custo
        // (sem amostra válida) ou sem token resolvido ainda
        // assim apaga fps/contagem/tempo anterior NAQUELE quadro:
        // o próximo quadro medido da nova resolução exige
        // cadência nova, nunca herda a do segmento antigo.
        // Segmento antigo ~60 fps estável (3 espaçamentos).
        let (mut fps, mut samples) = snapshot_fps_step(None, Some(0), None, 0);
        let mut last = Some(0);
        for media in [16, 33, 50] {
            let (f, s) = snapshot_fps_step(last, Some(media), fps, samples);
            fps = f;
            samples = s;
            last = Some(media);
        }
        assert_eq!(samples, 3);
        assert!(fps.is_some_and(|f| f > 55.0));
        // Quadro da mudança sem custo (mídia resolvida, 1000):
        // reset imediato, semeado só com o tempo do quadro novo.
        reset_snapshot_fps_on_size_change(&mut fps, &mut samples, &mut last, Some(1_000));
        assert_eq!((fps, samples, last), (None, 0, Some(1_000)));
        // Próximo quadro COM custo (30 fps na nova resolução):
        // um espaçamento só -- instável, sem crédito de cadência.
        let (fps, samples) = snapshot_fps_step(last, Some(1_033), fps, samples);
        assert_eq!(samples, 1, "exige cadência nova: 1 espaçamento não credita");
        assert!(samples < SNAPSHOT_FPS_STABLE_SPACINGS);
        assert!(fps.is_some_and(|f| (29.0..31.5).contains(&f)), "{fps:?}");
        // Estável só após os espaçamentos do segmento novo.
        let (fps, s2) = snapshot_fps_step(Some(1_033), Some(1_066), fps, samples);
        let (_, s3) = snapshot_fps_step(Some(1_066), Some(1_099), fps, s2);
        assert_eq!(s3, SNAPSHOT_FPS_STABLE_SPACINGS);
        // Variante sem token: mídia não resolvida apaga também o
        // tempo anterior -- o próximo passo nem fps tem.
        let (mut fps, mut samples) = (Some(60.0), 3);
        let mut last = Some(50);
        reset_snapshot_fps_on_size_change(&mut fps, &mut samples, &mut last, None);
        assert_eq!((fps, samples, last), (None, 0, None));
        assert_eq!(
            snapshot_fps_step(last, Some(83), fps, samples),
            (None, 0),
            "sem tempo anterior do segmento novo, nada a creditar"
        );
    }

    #[test]
    fn r6_current_cost_separate_from_evidence_and_newest_by_seq_wins() {
        // R6 (4): custo corrente agregado separado da evidência
        // por AU. Saída sem identidade (sem correlação) ainda
        // move o custo corrente; snapshot velho barato (3 ms)
        // nunca sombreia custo recente (20 ms) do poll; sem
        // snapshot nenhum, o custo corrente publica do poll; e
        // uma saída sem custo conserva o último custo atual.
        let snap = |identity: Option<crate::stats::AuIdentity>, ms: u64, seq: u64| {
            crate::stats::AuDecodeSnapshot {
                identity,
                cost: Duration::from_millis(ms),
                sample_seq: seq,
                fps: 30.0,
                fps_stable: true,
            }
        };
        let au = crate::stats::AuIdentity {
            session: "sessao-teste".into(),
            key: "tela",
            rtp_ticks: 9_000,
        };
        let old_cheap = snap(Some(au.clone()), 3, 5);
        let mut f = SharedFocus::new();
        f.note_decode_snapshot(TrackKind::Screen, old_cheap.clone());
        let latest = f.latest_snapshot_of(TrackKind::Screen).expect("atual");
        assert_eq!(latest.cost, Duration::from_millis(3));
        // Saída recente SEM correlação: 20 ms, seq 9. Move o
        // custo corrente, mas nunca vira evidência por AU.
        f.note_decode_snapshot(TrackKind::Screen, snap(None, 20, 9));
        let latest = f.latest_snapshot_of(TrackKind::Screen).expect("atual");
        assert_eq!(latest.cost, Duration::from_millis(20));
        assert_eq!(latest.sample_seq, 9);
        assert!(
            f.proven_snapshot_of(TrackKind::Screen).is_none(),
            "sem evidência do remetente, nada provado"
        );
        // Snapshot velho (seq 5) vs poll recente (seq 9): vence o
        // recente, nunca o snapshot velho de 3 ms.
        assert_eq!(
            published_decode_ms(Some(&old_cheap), Some(Duration::from_millis(20)), 9),
            20.0
        );
        // Poll velho vs snapshot recente: vence o snapshot.
        assert_eq!(
            published_decode_ms(Some(&latest), Some(Duration::from_millis(3)), 5),
            20.0
        );
        // Últimas saídas sem snapshot: publica o custo corrente
        // do poll mesmo assim.
        assert_eq!(
            published_decode_ms(None, Some(Duration::from_millis(20)), 9),
            20.0
        );
        // Saída subsequente sem custo não nota nada novo: o
        // último custo atual é conservado, não zerado.
        assert_eq!(published_decode_ms(Some(&latest), None, 0), 20.0);
        assert_eq!(published_decode_ms(None, None, 0), 0.0);
    }

    #[test]
    fn r5_budget_queries_coalesce_per_track_and_suspend_on_close() {
        use crate::media::encoder::Layer;
        let mut sink = FocusSink::new("sessao-teste".into());
        // Clique na fila de foco: nunca tocado pela coalescência.
        sink.offer(1, TrackKind::Screen, Layer::High);
        // Canal fechado/ausente por muitos ticks de publicação
        // (1 Hz): a fila fica limitada a duas por faixa, sem rajada
        // acumulada para quando o canal abrir.
        for _ in 0..50 {
            sink.offer_budget_query(TrackKind::Screen);
            sink.offer_budget_query(TrackKind::Webcam);
        }
        assert_eq!(sink.pending_budget_count(), 4, "no máximo 2 por faixa");
        // Enviando uma libera vaga para a próxima daquela faixa,
        // ainda limitada.
        let first = sink.pending_budget().expect("consulta pendente");
        sink.mark_budget_sent(&first);
        sink.offer_budget_query(first.track);
        assert_eq!(sink.pending_budget_count(), 4);
        // Canal fecha: suspende/limpa as consultas pendentes; a
        // fila de clique segue intacta.
        sink.clear_budget_queries();
        assert_eq!(sink.pending_budget_count(), 0);
        assert!(sink.pending().is_some(), "fila de clique intacta");
        assert_eq!(sink.pending().expect("clique").generation, 1);
        // Reaberto, ofertas novas voltam limitadas.
        sink.offer_budget_query(TrackKind::Screen);
        sink.offer_budget_query(TrackKind::Screen);
        sink.offer_budget_query(TrackKind::Screen);
        assert_eq!(sink.pending_budget_count(), 2);
    }

    #[test]
    fn media_cursor_unwraps_rtp_timestamps() {
        let mut c = MediaCursor::default();
        assert_eq!(c.stamp(90_000, 90_000), 0); // origem arbitrária: só deltas
        assert_eq!(c.stamp(90_000 + 1_500, 90_000), 16); // 1500 ticks = 16,6 ms
        assert_eq!(c.stamp(90_000 + 3_000, 90_000), 33); // acumulado: 33,3 ms
        // Wrap de 32 bits: a sequência continua monotônica.
        let mut c = MediaCursor::default();
        assert_eq!(c.stamp(0xffff_ffff - 900, 90_000), 0);
        assert_eq!(c.stamp(899, 90_000), 20); // 1800 ticks = 20 ms
        assert_eq!(c.stamp(899 + 1_500, 90_000), 36); // 3300 ticks = 36,6 ms
    }

    #[test]
    fn media_cursor_identity_is_shared_raw_timestamp_after_first_au_loss() {
        // Sender e viewer usam o timestamp RTP bruto transmitido
        // (mod 2^32), sem âncora em nenhum dos lados: perder o
        // primeiro AU escrito -- ou um cursor novo começar no meio
        // da sessão -- não desloca a identidade dos AUs recebidos,
        // embora a timeline de playout continue relativa ao
        // primeiro AU RECEBIDO (ms 0 no segundo AU escrito aqui).
        let seq = [900_000u64, 901_500, 903_000, 904_500];
        let mut sender = crate::rtc::RtpTimestampGuard::default();
        let sent: Vec<(u64, i64)> = seq.iter().map(|t| sender.stamp(*t)).collect();
        // O primeiro AU se perde entre sender e viewer.
        let mut cursor = MediaCursor::default();
        let mut received_ms = Vec::new();
        for (placed, identity) in &sent[1..] {
            let (ms, recv_identity) = cursor.stamp_full(placed & 0xffff_ffff, 90_000);
            assert_eq!(
                recv_identity, *identity,
                "identidade crua do AU {placed} confere mesmo sem o primeiro"
            );
            received_ms.push(ms);
        }
        assert_eq!(
            received_ms,
            vec![0, 16, 33],
            "playout relativo preservado: começa no primeiro recebido"
        );
        assert_eq!(
            sent[1].1, 901_500,
            "identidade não é relativa ao AU perdido"
        );
    }

    #[test]
    fn focus_identity_survives_first_au_loss_and_rtp_wrap_to_decoded_frame() {
        // Caso completo sender -> viewer -> tracker cruzando o
        // wrap de 32 bits COM o primeiro AU perdido: o ack nomeia
        // o AU alto pós-wrap pelo timestamp que o sender enviou
        // (truncado), o cursor do viewer produz o mesmo valor do
        // `numer` recebido, e só o quadro decodificado DESSE AU
        // completa a medida, no instante decodificado dele.
        let max = u64::from(u32::MAX);
        let seq = [max - 1_500, max, max + 1_500, max + 3_000];
        let mut sender = crate::rtc::RtpTimestampGuard::default();
        let sent: Vec<(u64, i64)> = seq.iter().map(|t| sender.stamp(*t)).collect();
        assert_eq!(
            sent[2].1, 1_499,
            "sender: AU pós-wrap nomeado pelo truncado"
        );
        // Viewer: primeiro AU perdido; cursor novo vê a partir do segundo.
        let mut cursor = MediaCursor::default();
        let mut received: Vec<(i64, i64)> = Vec::new(); // (playout ms, identidade)
        for (placed, identity) in &sent[1..] {
            let (ms, recv_identity) = cursor.stamp_full(placed & 0xffff_ffff, 90_000);
            assert_eq!(recv_identity, *identity, "AU {placed}: viewer != sender");
            received.push((ms, recv_identity));
        }
        assert_eq!(received[0].1, i64::from(u32::MAX));
        assert_eq!(received[1].1, 1_499, "viewer lê o mesmo pós-wrap do sender");
        // Tracker: clique na geração 9; a baixa ainda em voo
        // decodifica depois do ack e nunca completa; o AU alto
        // nomeado decodifica aos 800 ms e é ele quem carimba.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let au = |rtp_ticks: i64| crate::stats::AuIdentity {
            session: "sessao0001".into(),
            key: "tela",
            rtp_ticks,
        };
        let mut tr = crate::stats::FocusLatencyTracker::new();
        tr.begin(9, "tela", at(0));
        assert_eq!(
            tr.note_delivered(9, "tela", au(sent[2].1)),
            None,
            "ack adiantado nomeia o AU alto pós-wrap"
        );
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au(received[0].1)), at(300)),
            None,
            "baixa pré-wrap decodificada pós-ack não completa"
        );
        assert_eq!(
            tr.note_classified(9, "tela", crate::stats::FocusWait::Immediate),
            None,
            "falta o quadro alto decodificado"
        );
        let rec = tr
            .on_decoded_frame("tela", Some(au(received[1].1)), at(800))
            .expect("AU alto pós-wrap completa com o ack do sender");
        assert_eq!(
            rec.latency,
            Duration::from_millis(800),
            "tempo final do AU certo"
        );
        assert_eq!(rec.rtp_ticks, 1_499);
        assert_eq!(rec.wait, Some(crate::stats::FocusWait::Immediate));
        assert_eq!(tr.last_immediate(), Some(Duration::from_millis(800)));
        assert_eq!(tr.last_limited(), None);
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au(received[2].1)), at(900)),
            None,
            "AU seguinte não re-completa"
        );
    }

    #[test]
    fn media_cursor_60_exact_frame_deltas_sum_to_1000ms() {
        // Regressão do truncamento por quadro: 60 x 1500 ticks a 90 kHz são
        // 90000 ticks = 1 s exatos, não 60 x 16 ms = 960 ms.
        let mut c = MediaCursor::default();
        assert_eq!(c.stamp(123_456, 90_000), 0);
        let mut last = 0;
        for i in 1..=60u64 {
            last = c.stamp(123_456 + i * 1_500, 90_000);
        }
        assert_eq!(last, 1_000);
        for i in 61..=120u64 {
            last = c.stamp(123_456 + i * 1_500, 90_000);
        }
        assert_eq!(last, 2_000);
    }

    #[test]
    fn viewer_buffer_stable_60fps_keeps_40ms_cushion_without_reanchor() {
        // Sequência estável de 60 fps (mídia e chegada juntas, 1500 ticks e
        // 16,67 ms por quadro): a fila nunca esvazia após o primeiro AU, logo
        // não há reancoragem -- cada saída fica exatamente no alvo de 40 ms
        // sobre a mídia (dentro da faixa de 30-50 ms), sem deriva em 2 s.
        let t0 = Instant::now();
        let mut cursor = MediaCursor::default();
        let mut b = TimedBuffer::with_limits(Duration::from_millis(40), 256, 1 << 20);
        let mut stamps = Vec::new();
        for i in 0..120u64 {
            let arrival = t0 + Duration::from_nanos(i * 1_000_000_000 / 60);
            let media = cursor.stamp(i * 1_500, 90_000);
            stamps.push(media);
            assert!(b.push(arrival, i as u32, 1, Some(media)));
        }
        assert_eq!(stamps[60], 1_000);
        assert_eq!(stamps[119], 1_983); // 119 x 1500 ticks = 1983,3 ms
        for (i, media) in stamps.iter().enumerate() {
            let due = t0 + Duration::from_millis(40) + Duration::from_millis(*media as u64);
            assert_eq!(b.pop_due(due - Duration::from_millis(1)), None, "frame {i}");
            assert_eq!(b.pop_due(due), Some(i as u32), "frame {i} no alvo");
        }
        assert!(b.is_empty());
    }

    #[test]
    fn viewer_buffer_is_bounded_and_flushes_oldest_on_disconnect() {
        let t0 = Instant::now();
        let mut by_count = TimedBuffer::with_limits(Duration::from_millis(40), 2, 1024);
        assert!(by_count.push(t0, 1u32, 1, None));
        assert!(by_count.push(t0, 2u32, 1, None));
        assert!(!by_count.push(t0, 3u32, 1, None), "teto de quadros");
        // Desconexão: o loop descarrega do mais antigo (preserva o último quadro).
        assert_eq!(by_count.pop_oldest(), Some(1));
        assert_eq!(by_count.pop_oldest(), Some(2));
        assert_eq!(by_count.pop_oldest(), None);
        let mut by_bytes = TimedBuffer::with_limits(Duration::from_millis(40), 8, 10);
        assert!(by_bytes.push(t0, 1u32, 6, None));
        assert!(!by_bytes.push(t0, 2u32, 5, None), "6+5 estoura os 10 B");
        assert!(by_bytes.push(t0, 3u32, 4, None), "6+4 cabe no teto");
        assert!(
            !by_bytes.push(t0, 4u32, 11, None),
            "um quadro sozinho maior que o teto"
        );
    }

    #[test]
    fn video_channel_absorbs_reordering_burst_without_drop() {
        // Reproducao do achado: com reordering de video, um pacote perdido que
        // volta via NACK libera varios AUs no mesmo ciclo de poll_output, e
        // enquanto o decode executa um IDR lento ninguem drena o canal. Uma
        // rajada de 5 AUs nao pode ser descartada antes do TimedBuffer.
        let (tx, _rx) = sync_channel::<(Arc<[u8]>, Option<i64>)>(VIDEO_CHANNEL_CAPACITY);
        for i in 0..5u8 {
            assert!(
                tx.try_send((Arc::from(vec![i]), Some(i64::from(i) * 17)))
                    .is_ok(),
                "AU {i} da rajada descartado pelo canal"
            );
        }
    }

    #[test]
    fn video_channel_stays_bounded_and_signals_loss_when_full() {
        // O teto de itens continua sendo o do buffer cronometrado, e o
        // overflow segue sinalizando perda (Full -> need_kf no chamador).
        let (tx, rx) = sync_channel::<(Arc<[u8]>, Option<i64>)>(VIDEO_CHANNEL_CAPACITY);
        for _ in 0..VIDEO_CHANNEL_CAPACITY {
            assert!(tx.try_send((Arc::from(vec![0u8]), None)).is_ok());
        }
        assert!(matches!(
            tx.try_send((Arc::from(vec![0u8]), None)),
            Err(TrySendError::Full(_))
        ));
        let mut count = 0usize;
        while rx.try_recv().is_ok() {
            count += 1;
        }
        assert!(
            count >= VIEWER_BUFFER_MAX_AUS,
            "canal aceita so {count} AUs"
        );
    }

    #[test]
    fn viewer_buffer_media_clock_drift_does_not_grow_cushion_to_cap() {
        // Relogio controlado: chegada estavel de 60 fps no relogio do receptor,
        // relogio de midia do transmissor 200 ppm mais rapido (1500,3 ticks de
        // 90 kHz por quadro). Em 10 min a deriva acumula ~120 ms: sem correcao
        // a fila cresce ate o teto de 8 AUs e passa a rejeitar AUs novos
        // (inclusive um IDR), mantendo os antigos parados.
        let t0 = Instant::now();
        let mut cursor = MediaCursor::default();
        let mut b = TimedBuffer::new(Duration::from_millis(40));
        let mut max_cushion = Duration::ZERO;
        for i in 0..36_000u64 {
            let arrival = t0 + Duration::from_nanos(i * 1_000_000_000 / 60);
            let ticks = (i * 15_003 + 5) / 10;
            let media = cursor.stamp(ticks, 90_000);
            assert!(
                b.push(arrival, i as u32, 1, Some(media)),
                "AU {i} rejeitado"
            );
            max_cushion = max_cushion.max(b.wait_until_due(arrival));
            while b.pop_due(arrival).is_some() {}
        }
        assert!(
            max_cushion <= Duration::from_millis(100),
            "colchao cresceu para {max_cushion:?} por deriva de relogio"
        );
    }

    #[test]
    fn viewer_buffer_late_au_after_gap_releases_without_fresh_cushion() {
        // Fila vazia nao pode descartar a ancora: um AU que atrasou na rede
        // (midia +17 ms, chegada em t=100) venceu em t=57 pela timeline; se a
        // fila reancora cega, ele fica mais 40 ms inteiros na fila.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = TimedBuffer::with_limits(Duration::from_millis(40), 8, 1024);
        assert!(b.push(at(0), 1u32, 1, Some(0)));
        assert_eq!(b.pop_due(at(40)), Some(1));
        assert!(b.push(at(100), 2u32, 1, Some(17)));
        assert_eq!(b.pop_due(at(100)), Some(2));
    }

    #[test]
    fn lan_retry_policy_stays_the_bounded_one() {
        // Nunca ficou ao vivo: terminal imediato, como antes.
        let (mut ever_live, mut retries) = (false, 0u64);
        assert_eq!(
            step_watch_retry(
                Err((End::Signal("x".into()), false)),
                &mut ever_live,
                &mut retries,
            ),
            RetryStep::End(End::Signal("x".into()))
        );
        assert_eq!(
            step_watch_retry(Err((End::Dropped, false)), &mut ever_live, &mut retries),
            RetryStep::End(End::Dropped)
        );
        // Ao vivo e caiu: no máximo 3 retries, depois o fim com diagnóstico.
        let (mut ever_live, mut retries) = (false, 0u64);
        assert_eq!(
            step_watch_retry(Err((End::Dropped, true)), &mut ever_live, &mut retries),
            RetryStep::Retry(1)
        );
        assert!(ever_live);
        for n in 2..=3u64 {
            assert_eq!(
                step_watch_retry(Err((End::Dropped, false)), &mut ever_live, &mut retries,),
                RetryStep::Retry(n)
            );
        }
        assert_eq!(
            step_watch_retry(Err((End::Dropped, false)), &mut ever_live, &mut retries),
            RetryStep::End(End::Dropped)
        );
        // Ramos terminais/espera inalterados.
        let (mut ever_live, mut retries) = (true, 2u64);
        assert_eq!(
            step_watch_retry(
                Err((End::Refused("r".into()), true)),
                &mut ever_live,
                &mut retries,
            ),
            RetryStep::End(End::Refused("r".into()))
        );
        assert_eq!(
            step_watch_retry(Err((End::Stopped, true)), &mut ever_live, &mut retries,),
            RetryStep::Stop
        );
        assert_eq!(
            step_watch_retry(Ok(()), &mut ever_live, &mut retries),
            RetryStep::Stop
        );
        assert_eq!(
            step_watch_retry(
                Err((End::Wait("w".into()), false)),
                &mut ever_live,
                &mut retries,
            ),
            RetryStep::Wait("w".into())
        );
    }

    #[test]
    fn internet_absent_transmitter_waits_without_error_or_retry() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        let outcome = observe_internet_attempt_with_decision(
            &mut connection,
            Err((End::Signal("sem resposta".into()), false)),
            AttemptMeta::default(),
            Some(RoomDecision::Waiting),
            t0,
        );
        assert_eq!(
            outcome,
            InternetAttemptOutcome::Wait {
                msg: "Aguardando quem transmite…".into(),
                delivered: false,
            }
        );
        assert_eq!(connection.state(), &ConnectionState::NoTransmitter);
        assert_eq!(connection.diagnostic(), None);
        assert_eq!(
            connection.poll(t0 + Duration::from_secs(60)),
            RetryAction::None
        );
        assert_eq!(connection.manual_retry(), RetryAction::None);
        assert_eq!(
            connection.begin_attempt(),
            RetryAction::Start { attempt: 1 }
        );
        assert_eq!(connection.state(), &ConnectionState::Trying { attempt: 1 });
    }

    #[test]
    fn room_decision_exposes_no_transmitter_and_distinguishes_wait_and_pre_sdp() {
        use crate::relay::RoomDecision;
        let t0 = Instant::now();
        // Discovery expired with no transmitter indication (End::Signal +
        // RoomDecision::Waiting): expose NoTransmitter, never ICE.
        let mut connection = Connection::new();
        let outcome = observe_internet_attempt_with_decision(
            &mut connection,
            Err((End::Signal("sem resposta".into()), false)),
            AttemptMeta::default(),
            Some(RoomDecision::Waiting),
            t0,
        );
        assert_eq!(
            outcome,
            InternetAttemptOutcome::Wait {
                msg: "Aguardando quem transmite…".into(),
                delivered: false,
            }
        );
        assert_eq!(connection.state(), &ConnectionState::NoTransmitter);
        assert_eq!(connection.diagnostic(), None);
        assert_eq!(connection.manual_retry(), RetryAction::None);
        let mut connection = Connection::new();
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt_with_decision(
            &mut connection,
            Err((End::Signal("sem resposta".into()), false)),
            AttemptMeta::default(),
            Some(RoomDecision::Waiting),
            &mut state,
            t0,
        );
        match recovery {
            InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } => {
                assert_eq!(msg, "Aguardando quem transmite…");
                assert_eq!(delay, Duration::from_secs(3));
                assert!(!dropped_after_video);
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert_eq!(connection.state(), &ConnectionState::NoTransmitter);
        assert_eq!(connection.diagnostic(), None);

        // A retained Live hint (Attempt) or confirmed Live signals a
        // transmitter: the same signaling failure is a pre-SDP issue, still
        // not an ICE failure and not absence.
        for decision in [RoomDecision::Attempt, RoomDecision::Live] {
            let mut connection = Connection::new();
            let outcome = observe_internet_attempt_with_decision(
                &mut connection,
                Err((End::Signal("sem resposta".into()), false)),
                AttemptMeta::default(),
                Some(decision),
                t0,
            );
            assert_eq!(
                outcome,
                InternetAttemptOutcome::WaitBeforeSdp {
                    delivered: false,
                    live_present: true,
                }
            );
            assert_eq!(connection.state(), &ConnectionState::BeforeSdp);
            assert_eq!(connection.diagnostic(), None);
            assert_eq!(connection.manual_retry(), RetryAction::None);
            let mut state = InternetRetryState::default();
            let recovery = recover_internet_attempt_with_decision(
                &mut connection,
                Err((End::Signal("sem resposta".into()), false)),
                AttemptMeta::default(),
                Some(decision),
                &mut state,
                t0,
            );
            assert!(
                matches!(recovery, InternetRecovery::Terminal(End::Signal(_))),
                "live origin pre-SDP failure reaches 3.1 instead of silent 2.2: {recovery:?}"
            );
        }

        // Authenticated End::Wait (host online/slot) keeps its own message
        // and waits, irrespective of the presence decision; it is not a
        // pre-SDP signaling error.
        let mut connection = Connection::new();
        let outcome = observe_internet_attempt_with_decision(
            &mut connection,
            Err((End::Wait("aguardando o dono".into()), false)),
            AttemptMeta::default(),
            Some(RoomDecision::Attempt),
            t0,
        );
        assert_eq!(
            outcome,
            InternetAttemptOutcome::Wait {
                msg: "aguardando o dono".into(),
                delivered: false,
            }
        );
        assert_eq!(connection.state(), &ConnectionState::BeforeSdp);
        assert_eq!(connection.diagnostic(), None);
        let mut connection = Connection::new();
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt_with_decision(
            &mut connection,
            Err((End::Wait("aguardando o dono".into()), false)),
            AttemptMeta::default(),
            Some(RoomDecision::Live),
            &mut state,
            t0,
        );
        match recovery {
            InternetRecovery::Wait {
                msg,
                delay,
                dropped_after_video,
            } => {
                assert_eq!(msg, "aguardando o dono");
                assert_eq!(delay, Duration::from_secs(3));
                assert!(!dropped_after_video);
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert_eq!(connection.state(), &ConnectionState::BeforeSdp);
    }

    #[test]
    fn waiting_is_absence_only_after_owner_presence_timeout() {
        use crate::relay::{PresenceGate, RoomDecision};
        let t0 = Instant::now();
        let timeout = crate::relay::host_response_timeout_error();
        let plain_timeout_text = anyhow::anyhow!("sem resposta do host");
        let offline = anyhow::anyhow!("resolver broker:443: falha de rede");
        let local_other = anyhow::anyhow!("cancelado");

        // Owner/legacy route + connected broker that waited the full request
        // timeout with a Waiting gate: real absence, keep the normal
        // NoTransmitter wait (no error, no retry action).
        for target in [
            None,
            Some(OriginTarget {
                identity: "dono".into(),
                owner: true,
            }),
        ] {
            assert!(absence_diagnosable(&target, Some(&timeout)));
            let mut gate = PresenceGate::new();
            gate.begin_attempt("attempt-1");
            let raw = Some(gate.decision(1_000));
            assert_eq!(raw, Some(RoomDecision::Waiting));
            let decision = filtered_presence_decision(raw, true);
            assert_eq!(decision, Some(RoomDecision::Waiting));
            let mut connection = Connection::new();
            let outcome = observe_internet_attempt_with_decision(
                &mut connection,
                Err((End::Signal("sem resposta do host".into()), false)),
                AttemptMeta::default(),
                decision,
                t0,
            );
            assert_eq!(
                outcome,
                InternetAttemptOutcome::Wait {
                    msg: "Aguardando quem transmite…".into(),
                    delivered: false,
                }
            );
            assert_eq!(connection.state(), &ConnectionState::NoTransmitter);
            assert_eq!(connection.diagnostic(), None);
            assert_eq!(connection.manual_retry(), RetryAction::None);
        }

        // Offline/connection failures, local pre-signaling errors, and a
        // plain error that merely repeats the historic timeout text without
        // the typed marker prove nothing about the room, so the gate's
        // default Waiting is filtered to None and the attempt stays a pre-SDP
        // transient, never NoTransmitter.
        assert!(!crate::relay::is_host_response_timeout(&plain_timeout_text));
        assert!(!absence_diagnosable(&None, None));
        assert!(!absence_diagnosable(&None, Some(&offline)));
        assert!(!absence_diagnosable(&None, Some(&local_other)));
        assert!(!absence_diagnosable(&None, Some(&plain_timeout_text)));

        // A non-owner (joiner transmitter) origin has no room-presence
        // subscription at all: even a full timeout cannot diagnose absence.
        let joiner = Some(OriginTarget {
            identity: "tx-joiner".into(),
            owner: false,
        });
        assert!(!absence_diagnosable(&joiner, Some(&timeout)));
        assert!(!absence_diagnosable(&joiner, None));

        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        let raw = Some(gate.decision(1_000));
        assert_eq!(raw, Some(RoomDecision::Waiting));
        for (target, err) in [
            (&None, None),
            (&None, Some(&offline)),
            (&None, Some(&plain_timeout_text)),
            (&joiner, Some(&timeout)),
        ] {
            let eligible = absence_diagnosable(target, err);
            assert!(!eligible);
            let decision = filtered_presence_decision(raw, eligible);
            assert_eq!(decision, None);
            let mut connection = Connection::new();
            let mut state = InternetRetryState::default();
            let recovery = recover_internet_attempt_with_decision(
                &mut connection,
                Err((End::Signal("falha local".into()), false)),
                AttemptMeta::default(),
                decision,
                &mut state,
                t0,
            );
            match recovery {
                InternetRecovery::Wait {
                    msg,
                    delay,
                    dropped_after_video,
                } => {
                    assert_eq!(msg, "Aguardando quem transmite…");
                    assert_eq!(delay, Duration::from_secs(3));
                    assert!(!dropped_after_video);
                }
                other => panic!("expected Wait, got {other:?}"),
            }
            assert_eq!(connection.state(), &ConnectionState::BeforeSdp);
            assert_eq!(connection.diagnostic(), None);
            assert_eq!(connection.manual_retry(), RetryAction::None);
            assert_eq!(state.retries, 0);
        }

        // ICE failure after authenticated SDP keeps its own rule regardless
        // of the presence filtering: initial diagnostic + scheduled retry.
        let meta = AttemptMeta {
            sdp_authenticated: true,
            ..AttemptMeta::default()
        };
        let mut connection = Connection::new();
        let outcome = observe_internet_attempt_with_decision(
            &mut connection,
            Err((
                End::Ice {
                    local_v6: false,
                    remote_v6: false,
                },
                false,
            )),
            meta,
            None,
            t0,
        );
        let InternetAttemptOutcome::IceRetry { retry, .. } = outcome else {
            panic!("expected IceRetry, got {outcome:?}");
        };
        assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
        assert_eq!(retry.diagnostic.code.as_str(), "ICE-TIMEOUT");
        assert_eq!(retry.delay, Duration::from_secs(2));
    }

    #[test]
    fn secondary_live_signal_and_sdp_failures_reach_terminal_31_instead_of_waiting() {
        use crate::relay::RoomDecision;
        let t0 = Instant::now();
        let target = Some(OriginTarget {
            identity: "tx-secundario".into(),
            owner: false,
        });
        let link = Link::Internet {
            room: "sala".into(),
            token: "t".into(),
        };
        let cases: [fn() -> End; 2] = [
            || End::Signal("SUBACK timeout".into()),
            || End::SdpRejected("SDP inválido".into()),
        ];
        for failure in cases {
            let label = format!("{:?}", failure());
            // Origem secundária descoberta ao vivo: o gate cru fica em
            // Waiting sem evidência própria (absence_eligible = false).
            let res = Err((failure(), false));
            let decision =
                presence_decision_for_attempt(&target, &res, Some(RoomDecision::Waiting), false);
            assert_eq!(
                decision,
                Some(RoomDecision::Attempt),
                "erro pré-SDP de transmissor secundário ao vivo não pode ser ausência: {label}"
            );

            // Cadeia real: observe classifica como pré-SDP com origem viva
            // (nunca NoTransmitter) e a recuperação chega ao erro 3.1 com a
            // causa tipada, sem voltar à espera por transmissor.
            let mut connection = Connection::new();
            let outcome = observe_internet_attempt_with_decision(
                &mut connection,
                Err((failure(), false)),
                AttemptMeta::default(),
                decision,
                t0,
            );
            assert_eq!(
                outcome,
                InternetAttemptOutcome::WaitBeforeSdp {
                    delivered: false,
                    live_present: true,
                }
            );
            assert_eq!(connection.state(), &ConnectionState::BeforeSdp);
            assert_eq!(connection.diagnostic(), None);

            let mut connection = Connection::new();
            let mut state = InternetRetryState::default();
            let recovery = recover_internet_attempt_with_decision(
                &mut connection,
                Err((failure(), false)),
                AttemptMeta::default(),
                decision,
                &mut state,
                t0,
            );
            let InternetRecovery::Terminal(end) = recovery else {
                panic!("expected terminal 3.1 error for {label}, got {recovery:?}");
            };
            assert_eq!(
                end,
                failure(),
                "a causa tipada chega preservada ao 3.1: {label}"
            );
            let Phase::Ended { title, text } = end_phase(end, &link) else {
                panic!("expected ended phase (3.1) for {label}");
            };
            assert!(!title.is_empty());
            assert!(
                !text.contains("Aguardando quem transmite"),
                "erro 3.1 não pode voltar à espera por transmissor: {text}"
            );
        }
    }

    #[test]
    fn connection_status_keeps_failed_diagnostic_while_trying_and_resets_on_frame() {
        let t0 = Instant::now();
        let budget = Arc::new(crate::stats::SharedDecodeBudget::default());
        let watch = Watch::test_watch("w0:", budget);
        watch.connection.lock().unwrap().observe(
            ConnectionEvent::IceFailed {
                local_v6: false,
                remote_v6: false,
            },
            t0,
        );
        let status = watch.connection_status();
        assert!(matches!(status.state, ConnectionState::Retrying(_)));
        let diag = status.diagnostic.expect("retrying diagnostic");
        assert_eq!(
            (diag.kind, diag.code, diag.attempt),
            (FailureKind::Initial, crate::conexao::IceCode::Timeout, 1)
        );

        // Retry becomes an active attempt: the failed diagnostic stays
        // visible, but manual retry is no longer available.
        assert_eq!(watch.retry_now(), RetryAction::Start { attempt: 2 });
        let status = watch.connection_status();
        assert_eq!(status.state, ConnectionState::Trying { attempt: 2 });
        let diag = status.diagnostic.expect("preserved diagnostic");
        assert_eq!((diag.attempt, diag.reason.contains("CGNAT")), (1, true));
        assert_eq!(watch.manual_retry(), RetryAction::None);
        assert_eq!(
            watch.connection_status().state,
            ConnectionState::Trying { attempt: 2 }
        );

        // First frame resets the diagnostic visibility.
        watch
            .connection
            .lock()
            .unwrap()
            .observe(ConnectionEvent::FirstFrame, t0 + Duration::from_secs(1));
        let status = watch.connection_status();
        assert_eq!(status.state, ConnectionState::Established);
        assert_eq!(status.diagnostic, None);
    }

    #[test]
    fn lan_stays_connecting_until_first_frame_and_marks_checklist_progress() {
        let ctx = ctx_1_4(false);
        *ctx.phase.lock().unwrap() = Phase::Connecting("Abrindo conexão direta…".into());
        let now = Instant::now();
        note_connected(&ctx);
        assert!(
            matches!(*ctx.phase.lock().unwrap(), Phase::Connecting(_)),
            "ICE/DTLS Connected must not enter the player or complete the video step"
        );
        assert!(ctx.dtls_connected.load(Relaxed), "secure stage marked");
        assert!(
            !ctx.attempt_first_frame.load(Relaxed),
            "first-frame checklist step waits for a decoded frame"
        );
        let first = Nv12 {
            w: 640,
            h: 360,
            stride: 640,
            rows: 360,
            data: vec![0; 8],
            pool: None,
        };
        note_track_frame_delivered(
            false,
            &ctx.tracks[TrackKind::Screen.idx()].frame,
            &ctx.phase,
            &ctx.tracker,
            &ctx.attempt_first_frame,
            &ctx.connection,
            first,
            now + Duration::from_millis(50),
        );
        assert_eq!(
            *ctx.phase.lock().unwrap(),
            Phase::Live,
            "the first decoded frame enters the player"
        );
        assert!(
            ctx.attempt_first_frame.load(Relaxed),
            "the video checklist step completes on the first decoded frame"
        );
        assert!(ctx.tracker.lock().unwrap().has_delivered());
    }

    #[test]
    fn connection_progress_advances_only_with_real_stages() {
        let budget = Arc::new(crate::stats::SharedDecodeBudget::default());
        let watch = Watch::test_watch("w-progress:", budget);
        assert_eq!(
            watch.connection_progress(),
            ConnectionProgress::default(),
            "nothing advanced before signaling"
        );

        watch.test_set_progress(true, false, false);
        let p = watch.connection_progress();
        assert!(p.signaling && !p.dtls && !p.first_frame);

        watch.test_set_progress(true, true, false);
        let p = watch.connection_progress();
        assert!(p.signaling && p.dtls && !p.first_frame);

        watch.test_set_progress(true, true, true);
        let p = watch.connection_progress();
        assert!(p.signaling && p.dtls && p.first_frame);

        // A new attempt clears every 2.2 progress step (no inherited 100%
        // latch), while the last-frame latch stays true on its own track so a
        // transient loss keeps the last picture under RECONECTANDO.
        watch.test_reset_progress();
        let p = watch.connection_progress();
        assert!(
            !p.signaling && !p.dtls && !p.first_frame,
            "new attempt must not inherit the previous 100% checklist"
        );
        assert!(
            watch.has_delivered_frame(),
            "last delivered frame remains available for transient retention"
        );
    }

    #[test]
    fn manual_retry_from_initial_error_leaves_error_screen_immediately() {
        let budget = Arc::new(crate::stats::SharedDecodeBudget::default());
        let watch = Watch::test_watch("w-retry-phase:", budget);
        watch.connection.lock().unwrap().observe(
            ConnectionEvent::IceFailed {
                local_v6: false,
                remote_v6: false,
            },
            Instant::now(),
        );
        *watch.phase.lock().unwrap() = Phase::Ended {
            title: "Não deu para conectar".into(),
            text: "falhou".into(),
        };
        assert_eq!(watch.retry_now(), RetryAction::Start { attempt: 2 });
        assert_eq!(
            watch.phase(),
            Phase::Connecting(PREPARING_PHASE.into()),
            "retry must repaint 2.2 instead of staying on 3.1 until the next wait tick"
        );
    }

    #[test]
    fn dtls_connected_advances_progress_and_requests_repaint() {
        let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = repaints.clone();
        let mut ctx = ctx_1_4(false);
        ctx.repaint = Arc::new(move || {
            counter.fetch_add(1, Relaxed);
        });
        assert!(!ctx.dtls_connected.load(Relaxed));
        note_dtls_connected(&ctx);
        assert!(ctx.dtls_connected.load(Relaxed));
        assert!(
            repaints.load(Relaxed) >= 1,
            "DTLS connected must request a repaint for the 2.2 checklist"
        );
    }

    #[test]
    fn retry_delay_exit_updates_phase_and_repaints_for_auto_and_manual() {
        let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = repaints.clone();
        let mut ctx = ctx_1_4(false);
        ctx.repaint = Arc::new(move || {
            counter.fetch_add(1, Relaxed);
        });
        // Automatic: scheduled deadline already due when the wait exits.
        let past = Instant::now() - Duration::from_secs(10);
        ctx.connection.lock().unwrap().observe(
            ConnectionEvent::IceFailed {
                local_v6: false,
                remote_v6: false,
            },
            past,
        );
        let next_at = match ctx.connection.lock().unwrap().state().clone() {
            ConnectionState::Retrying(retry) => retry.next_at,
            other => panic!("expected Retrying, got {other:?}"),
        };
        *ctx.phase.lock().unwrap() = Phase::Connecting("Tentando de novo em 2s…".into());
        assert!(wait_for_scheduled_retry(&ctx, next_at));
        assert_eq!(
            ctx.connection.lock().unwrap().state(),
            &ConnectionState::Trying { attempt: 2 }
        );
        assert_eq!(
            *ctx.phase.lock().unwrap(),
            Phase::Connecting(PREPARING_PHASE.into())
        );
        assert!(
            repaints.load(Relaxed) >= 1,
            "auto delay exit requests repaint"
        );

        // Manual: the click already moved Retrying to Trying before the wait
        // observes it; exiting the wait updates the phase and repaints too.
        let mut connection = Connection::new();
        let now = Instant::now();
        connection.observe(
            ConnectionEvent::IceFailed {
                local_v6: false,
                remote_v6: false,
            },
            now,
        );
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 2 });
        let next_at = now + Duration::from_secs(2);
        let before = repaints.load(Relaxed);
        *ctx.connection.lock().unwrap() = connection;
        *ctx.phase.lock().unwrap() = Phase::Connecting("Tentando de novo em 2s…".into());
        assert!(wait_for_scheduled_retry(&ctx, next_at));
        assert_eq!(
            *ctx.phase.lock().unwrap(),
            Phase::Connecting(PREPARING_PHASE.into())
        );
        assert!(
            repaints.load(Relaxed) > before,
            "manual delay exit requests repaint"
        );
    }

    #[test]
    fn authenticated_sdp_without_direct_route_is_initial_ice_failure() {
        // Real production offer/answer over str0m authenticates the SDP; the
        // direct route then fails before any frame (e.g. double CGNAT).
        let produced = produce_and_negotiate();
        let remote_v6 = sdp_has_ipv6(&produced.answer_sdp);
        let meta = AttemptMeta {
            sdp_authenticated: true,
            local_v6: false,
            remote_v6,
        };
        let t0 = Instant::now();
        let end = attempt_end(true, false, RunFailure::IceTimeout, false, remote_v6);
        assert_eq!(
            end,
            End::Ice {
                local_v6: false,
                remote_v6,
            }
        );
        let mut connection = Connection::new();
        let outcome = observe_internet_attempt(&mut connection, Err((end, false)), meta, t0);
        let InternetAttemptOutcome::IceRetry { retry, delivered } = outcome else {
            panic!("expected IceRetry, got {outcome:?}");
        };
        assert!(!delivered);
        assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
        assert_eq!(retry.diagnostic.code.as_str(), "ICE-TIMEOUT");
        assert_eq!(retry.diagnostic.attempt, 1);
        assert_eq!(retry.delay, Duration::from_secs(2));
        assert_eq!(retry.next_at, t0 + Duration::from_secs(2));
        assert!(retry.diagnostic.reason.contains("CGNAT"));
        assert!(retry.diagnostic.reason.contains("firewall"));
        assert!(retry.diagnostic.reason.contains("NAT restritivo"));
        assert!(matches!(connection.state(), ConnectionState::Retrying(_)));
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 2 });
    }

    #[test]
    fn ice_failure_before_and_after_first_frame_classifies_and_resets_counter() {
        let t0 = Instant::now();
        let meta = AttemptMeta {
            sdp_authenticated: true,
            local_v6: false,
            remote_v6: false,
        };
        let failed = |delivered| {
            Err((
                End::Ice {
                    local_v6: false,
                    remote_v6: false,
                },
                delivered,
            ))
        };
        let mut connection = Connection::new();
        let outcome = observe_internet_attempt(&mut connection, failed(false), meta, t0);
        let InternetAttemptOutcome::IceRetry { retry, .. } = outcome else {
            panic!("expected IceRetry, got {outcome:?}");
        };
        assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
        assert_eq!(retry.diagnostic.attempt, 1);
        assert_eq!(retry.delay, Duration::from_secs(2));
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 2 });
        let outcome = observe_internet_attempt(
            &mut connection,
            failed(false),
            meta,
            t0 + Duration::from_secs(2),
        );
        let InternetAttemptOutcome::IceRetry { retry, .. } = outcome else {
            panic!("expected IceRetry, got {outcome:?}");
        };
        assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
        assert_eq!(retry.diagnostic.attempt, 2);
        assert_eq!(retry.delay, Duration::from_secs(4));

        // First frame delivered on the next attempt establishes the session
        // and resets the streak; a later loss is a reconnection attempt 1.
        connection.observe(ConnectionEvent::FirstFrame, t0 + Duration::from_secs(10));
        assert_eq!(connection.state(), &ConnectionState::Established);
        assert_eq!(connection.diagnostic(), None);
        let outcome = observe_internet_attempt(
            &mut connection,
            failed(true),
            meta,
            t0 + Duration::from_secs(20),
        );
        let InternetAttemptOutcome::IceRetry { retry, delivered } = outcome else {
            panic!("expected IceRetry, got {outcome:?}");
        };
        assert!(delivered);
        assert_eq!(retry.diagnostic.kind, FailureKind::Reconnection);
        assert_eq!(retry.diagnostic.attempt, 1);
        assert_eq!(retry.delay, Duration::from_secs(2));
        assert_eq!(retry.next_at, t0 + Duration::from_secs(22));
    }

    #[test]
    fn backoff_counter_grows_to_30s_cap_and_first_frame_resets_it() {
        let t0 = Instant::now();
        let meta = AttemptMeta {
            sdp_authenticated: true,
            local_v6: true,
            remote_v6: true,
        };
        let mut connection = Connection::new();
        let mut now = t0;
        for (attempt, delay_s) in [(1u64, 2u64), (2, 4), (3, 8), (4, 16), (5, 30), (6, 30)] {
            let outcome = observe_internet_attempt(
                &mut connection,
                Err((
                    End::Ice {
                        local_v6: true,
                        remote_v6: true,
                    },
                    false,
                )),
                meta,
                now,
            );
            let InternetAttemptOutcome::IceRetry { retry, .. } = outcome else {
                panic!("expected IceRetry, got {outcome:?}");
            };
            assert_eq!(retry.diagnostic.attempt, attempt);
            assert_eq!(retry.delay, Duration::from_secs(delay_s));
            assert_eq!(retry.next_at, now + retry.delay);
            connection.manual_retry();
            now += Duration::from_secs(60);
        }
        connection.observe(ConnectionEvent::FirstFrame, now);
        let outcome = observe_internet_attempt(
            &mut connection,
            Err((
                End::Ice {
                    local_v6: true,
                    remote_v6: true,
                },
                true,
            )),
            meta,
            now + Duration::from_secs(1),
        );
        let InternetAttemptOutcome::IceRetry { retry, .. } = outcome else {
            panic!("expected IceRetry, got {outcome:?}");
        };
        assert_eq!(retry.diagnostic.kind, FailureKind::Reconnection);
        assert_eq!(retry.diagnostic.attempt, 1);
        assert_eq!(retry.delay, Duration::from_secs(2));
    }

    #[test]
    fn manual_retry_is_single_flight_and_watch_exposes_state_and_action() {
        use std::sync::Barrier;
        let t0 = Instant::now();
        let shared = Arc::new(Mutex::new(Connection::new()));
        shared.lock().unwrap().observe(
            ConnectionEvent::IceFailed {
                local_v6: false,
                remote_v6: false,
            },
            t0,
        );
        let barrier = Arc::new(Barrier::new(8));
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let shared = shared.clone();
                let barrier = barrier.clone();
                let starts = starts.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    if matches!(
                        shared.lock().unwrap().manual_retry(),
                        RetryAction::Start { .. }
                    ) {
                        starts.fetch_add(1, Relaxed);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(starts.load(Relaxed), 1, "manual retry starts exactly once");
        assert_eq!(
            *shared.lock().unwrap().state(),
            ConnectionState::Trying { attempt: 2 }
        );

        let budget = Arc::new(crate::stats::SharedDecodeBudget::default());
        let watch = Watch::test_watch("w0:", budget);
        assert_eq!(
            watch.connection_state(),
            ConnectionState::Trying { attempt: 1 }
        );
        assert_eq!(watch.manual_retry(), RetryAction::None);
        watch.connection.lock().unwrap().observe(
            ConnectionEvent::IceFailed {
                local_v6: false,
                remote_v6: false,
            },
            t0,
        );
        let ConnectionState::Retrying(retry) = watch.connection_state() else {
            panic!("expected pending retry");
        };
        assert_eq!(
            (retry.diagnostic.kind, retry.diagnostic.attempt),
            (FailureKind::Initial, 1)
        );
        assert_eq!(watch.retry_now(), RetryAction::Start { attempt: 2 });
        assert_eq!(watch.manual_retry(), RetryAction::None);
        assert_eq!(
            watch.connection_state(),
            ConnectionState::Trying { attempt: 2 }
        );
    }

    #[test]
    fn cancellation_stops_and_never_schedules_retry() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        assert_eq!(
            observe_internet_attempt(
                &mut connection,
                Err((End::Stopped, false)),
                AttemptMeta::default(),
                t0,
            ),
            InternetAttemptOutcome::Stop
        );
        assert_eq!(
            observe_internet_attempt(&mut connection, Ok(()), AttemptMeta::default(), t0,),
            InternetAttemptOutcome::Stop
        );
        assert_eq!(connection.state(), &ConnectionState::Trying { attempt: 1 });
        // Stop flag breaks a scheduled wait immediately (no extra attempt).
        let mut ctx = ctx_1_4(false);
        ctx.connection = Arc::new(Mutex::new(connection));
        ctx.stop.store(true, Relaxed);
        assert!(!wait_for_scheduled_retry(
            &ctx,
            t0 + Duration::from_secs(30)
        ));
    }

    #[test]
    fn lan_route_and_bounded_retry_stay_unchanged() {
        assert!(matches!(
            attempt_end(false, false, RunFailure::Transport, false, false),
            End::Ice { .. }
        ));
        assert_eq!(
            offer_route(&Link::Lan {
                addr: "192.168.0.10:9000".into(),
                token: "t".into(),
            }),
            crate::rtc::OfferRoute::LanHttp
        );
        let mut ever_live = false;
        let mut retries = 0u64;
        assert_eq!(
            step_watch_retry(Err((End::Dropped, true)), &mut ever_live, &mut retries),
            RetryStep::Retry(1)
        );
        assert!(ever_live);
        for n in 2..=3u64 {
            assert_eq!(
                step_watch_retry(Err((End::Dropped, false)), &mut ever_live, &mut retries),
                RetryStep::Retry(n)
            );
        }
        assert_eq!(
            step_watch_retry(Err((End::Dropped, false)), &mut ever_live, &mut retries),
            RetryStep::End(End::Dropped)
        );
    }

    #[test]
    fn paused_secondary_webcam_publishes_zero_fps_in_production_budget_path() {
        use crate::stats::{DecodeLevel, ModoLeveStep, SharedDecodeBudget, TrackCost};
        let budget = std::sync::Arc::new(SharedDecodeBudget::new(500.0));
        budget.enable_modo_leve_ladder();
        let focus = Watch::test_watch("w1:", budget.clone());
        let thumb = Watch::test_watch("w2:", budget.clone());
        focus.test_set_track_present(TrackKind::Screen, true);
        thumb.test_set_track_present(TrackKind::Webcam, true);
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".into()));
        // Medidas reais publicadas antes da pausa: foco 400 ms/s + webcam 150 ms/s.
        {
            let mut st = focus.track(TrackKind::Screen).stats.lock().unwrap();
            st.decode_latest = Some(Duration::from_millis(400) / 60);
            st.decode_latest_seq = 1;
            st.fps = 60.0;
        }
        {
            let mut st = thumb.track(TrackKind::Webcam).stats.lock().unwrap();
            st.decode_latest = Some(Duration::from_millis(150) / 30);
            st.decode_latest_seq = 1;
            st.fps = 30.0;
        }
        let cost = |key: &str, watch: &Watch, kind: TrackKind| {
            let st = watch.track(kind).stats.lock().unwrap().clone();
            TrackCost {
                key: key.into(),
                is_focus: false,
                decode_ms: published_decode_ms(None, st.decode_latest, st.decode_latest_seq),
                fps: st.fps as f64,
                proven: None,
            }
        };
        let first = budget.publish_at(
            "w1:",
            s1,
            vec![cost("w1:tela", &focus, TrackKind::Screen)],
            Instant::now(),
        );
        assert_eq!(first.level, DecodeLevel::Normal);
        let second = budget.publish_at(
            "w2:",
            s2,
            vec![cost("w2:webcam", &thumb, TrackKind::Webcam)],
            Instant::now(),
        );
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        assert!(!second.reduce_focus);
        let paused_plan = budget.publish_at(
            "w2:",
            s2,
            vec![cost("w2:webcam", &thumb, TrackKind::Webcam)],
            Instant::now(),
        );
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
        assert_eq!(paused_plan.paused_keys, vec!["w2:webcam"]);
        assert!(apply_budget_plan(
            &budget,
            "w2:",
            s2,
            &paused_plan,
            &thumb.tracks,
            &thumb.focus_state,
        ));
        assert!(thumb.track(TrackKind::Webcam).paused());
        let paused_fps = thumb.track(TrackKind::Webcam).stats.lock().unwrap().fps;
        assert_eq!(
            paused_fps, 0.0,
            "a pausa do orçamento zera o fps publicado da webcam pausada"
        );
        // Próximo passe periódico usa o mesmo custo publicado pelo decoder real
        // (fps da TrackHandle, já zerado pela pausa) e não pode cobrar a webcam.
        let third = budget.publish_at(
            "w2:",
            s2,
            vec![cost("w2:webcam", &thumb, TrackKind::Webcam)],
            Instant::now(),
        );
        assert!(
            (third.total_ms_per_sec - 400.0).abs() < 0.001,
            "só o foco ativo conta no orçamento: {}",
            third.total_ms_per_sec
        );
        assert_eq!(third.level, DecodeLevel::ThumbnailsPaused);
        assert!(!third.reduce_focus);
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
    }

    #[test]
    fn interleaved_focus_publish_after_webcam_pause_ignores_stale_webcam_cost() {
        use crate::media::encoder::Layer;
        use crate::stats::{DecodeLevel, ModoLeveStep, SharedDecodeBudget, TrackCost};
        use std::sync::Arc;
        let budget = Arc::new(SharedDecodeBudget::new(500.0));
        budget.enable_modo_leve_ladder();
        let focus = Watch::test_watch("w1:", budget.clone());
        let thumb = Watch::test_watch("w2:", budget.clone());
        focus.test_set_track_present(TrackKind::Screen, true);
        thumb.test_set_track_present(TrackKind::Webcam, true);
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        focus.focus_track(TrackKind::Screen);
        {
            let mut st = focus.track(TrackKind::Screen).stats.lock().unwrap();
            st.decode_latest = Some(Duration::from_millis(400) / 60);
            st.decode_latest_seq = 1;
            st.fps = 60.0;
        }
        {
            let mut st = thumb.track(TrackKind::Webcam).stats.lock().unwrap();
            st.decode_latest = Some(Duration::from_millis(150) / 30);
            st.decode_latest_seq = 1;
            st.fps = 30.0;
        }
        let cost = |key: &str, watch: &Watch, kind: TrackKind| {
            let st = watch.track(kind).stats.lock().unwrap().clone();
            TrackCost {
                key: key.into(),
                is_focus: false,
                decode_ms: published_decode_ms(None, st.decode_latest, st.decode_latest_seq),
                fps: st.fps as f64,
                proven: None,
            }
        };
        let first = budget.publish_at(
            "w1:",
            s1,
            vec![cost("w1:tela", &focus, TrackKind::Screen)],
            Instant::now(),
        );
        assert_eq!(first.level, DecodeLevel::Normal);
        let down = budget.publish_at(
            "w2:",
            s2,
            vec![cost("w2:webcam", &thumb, TrackKind::Webcam)],
            Instant::now(),
        );
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        assert!(!down.reduce_focus);
        let paused_plan = budget.publish_at(
            "w2:",
            s2,
            vec![cost("w2:webcam", &thumb, TrackKind::Webcam)],
            Instant::now(),
        );
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
        assert_eq!(paused_plan.paused_keys, vec!["w2:webcam"]);
        assert!(apply_budget_plan(
            &budget,
            "w2:",
            s2,
            &paused_plan,
            &thumb.tracks,
            &thumb.focus_state,
        ));
        assert!(thumb.track(TrackKind::Webcam).paused());
        // Foco publica logo depois, antes de a webcam pausada publicar fps 0.
        let interleaved = budget.publish_at(
            "w1:",
            s1,
            vec![cost("w1:tela", &focus, TrackKind::Screen)],
            Instant::now(),
        );
        assert!(
            (interleaved.total_ms_per_sec - 400.0).abs() < 0.001,
            "a webcam pausada não pode seguir cobrando 150 ms/s: {}",
            interleaved.total_ms_per_sec
        );
        assert_eq!(interleaved.level, DecodeLevel::ThumbnailsPaused);
        assert!(
            !interleaved.reduce_focus,
            "foco não pode ser reduzido pela webcam já pausada: {interleaved:?}"
        );
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
        assert!(apply_budget_plan(
            &budget,
            "w1:",
            s1,
            &interleaved,
            &focus.tracks,
            &focus.focus_state,
        ));
        assert_eq!(
            focus.effective_layer(TrackKind::Screen),
            Some(Layer::High),
            "o foco continua na camada alta"
        );
    }

    #[test]
    fn lan_watchdog_does_not_end_stalled_while_modo_leve_pauses_webcam() {
        use crate::stats::{ModoLeveStep, SharedDecodeBudget, TrackCost};
        use std::sync::Arc;
        use std::sync::atomic::Ordering::Relaxed;
        let budget = Arc::new(SharedDecodeBudget::new(500.0));
        budget.enable_modo_leve_ladder();
        let focus = Watch::test_watch("w1:", budget.clone());
        let thumb = Watch::test_watch("w2:", budget.clone());
        focus.test_set_track_present(TrackKind::Screen, true);
        // Secundário só-webcam: a tela nunca aparece; a webcam é a única track presente.
        thumb.test_set_track_present(TrackKind::Webcam, true);
        assert!(!thumb.track_present(TrackKind::Screen));
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".into()));
        {
            let mut st = focus.track(TrackKind::Screen).stats.lock().unwrap();
            st.decode_latest = Some(Duration::from_millis(400) / 60);
            st.decode_latest_seq = 1;
            st.fps = 60.0;
        }
        {
            let mut st = thumb.track(TrackKind::Webcam).stats.lock().unwrap();
            st.decode_latest = Some(Duration::from_millis(150) / 30);
            st.decode_latest_seq = 1;
            st.fps = 30.0;
        }
        let cost = |key: &str, watch: &Watch, kind: TrackKind| {
            let st = watch.track(kind).stats.lock().unwrap().clone();
            TrackCost {
                key: key.into(),
                is_focus: false,
                decode_ms: published_decode_ms(None, st.decode_latest, st.decode_latest_seq),
                fps: st.fps as f64,
                proven: None,
            }
        };
        let first = budget.publish_at(
            "w1:",
            s1,
            vec![cost("w1:tela", &focus, TrackKind::Screen)],
            Instant::now(),
        );
        assert_eq!(first.level, crate::stats::DecodeLevel::Normal);
        budget.publish_at(
            "w2:",
            s2,
            vec![cost("w2:webcam", &thumb, TrackKind::Webcam)],
            Instant::now(),
        );
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        let paused_plan = budget.publish_at(
            "w2:",
            s2,
            vec![cost("w2:webcam", &thumb, TrackKind::Webcam)],
            Instant::now(),
        );
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
        assert_eq!(paused_plan.paused_keys, vec!["w2:webcam"]);
        assert!(apply_budget_plan(
            &budget,
            "w2:",
            s2,
            &paused_plan,
            &thumb.tracks,
            &thumb.focus_state,
        ));
        assert!(thumb.track(TrackKind::Webcam).paused());

        let t0 = Instant::now();
        let last_frame_at = Arc::new(Mutex::new(Some(t0)));
        let mut was_paused = false;
        let during = t0 + Duration::from_secs(11);
        let paused_now =
            budget_pause_watchdog_step(&thumb.tracks, &last_frame_at, &mut was_paused, during);
        assert!(paused_now, "webcam-only secondary is intentionally paused");
        let idle = (*last_frame_at.lock().unwrap()).or(Some(t0));
        assert!(
            !video_watchdog_expired_with_pause(false, true, false, idle, during, paused_now),
            "LAN estável com webcam pausada pelo Modo Leve não pode virar End::Stalled"
        );

        // Retomada: o temporizador reinicia no instante da retomada.
        thumb.track(TrackKind::Webcam).paused.store(false, Relaxed);
        let resumed_at = during + Duration::from_secs(1);
        let paused_now =
            budget_pause_watchdog_step(&thumb.tracks, &last_frame_at, &mut was_paused, resumed_at);
        assert!(!paused_now);
        let resumed_idle = (*last_frame_at.lock().unwrap()).unwrap();
        assert_eq!(
            resumed_idle, resumed_at,
            "retomar zera o relógio do watchdog no instante da retomada"
        );
        assert!(!video_watchdog_expired_with_pause(
            false,
            true,
            false,
            Some(resumed_idle),
            resumed_at + Duration::from_secs(9),
            paused_now,
        ));
        assert!(video_watchdog_expired_with_pause(
            false,
            true,
            false,
            Some(resumed_idle),
            resumed_at + Duration::from_secs(11),
            paused_now,
        ));
        assert!(matches!(
            attempt_end(false, true, RunFailure::VideoStall, false, false),
            End::Stalled
        ));
    }

    #[test]
    fn live_origin_initial_failure_preserves_distinct_signal_causes() {
        use crate::relay::RoomDecision;
        let link = Link::Internet {
            room: "sala".into(),
            token: "t".into(),
        };
        let render = |end: End| {
            let mut connection = Connection::new();
            let mut state = InternetRetryState::default();
            let recovery = recover_internet_attempt_with_decision(
                &mut connection,
                Err((end, false)),
                AttemptMeta::default(),
                Some(RoomDecision::Live),
                &mut state,
                Instant::now(),
            );
            let InternetRecovery::Terminal(end) = recovery else {
                panic!("expected terminal error for live presence, got {recovery:?}");
            };
            let Phase::Ended { title, text } = end_phase(end, &link) else {
                panic!("expected ended phase");
            };
            (title, text)
        };
        let timeout = render(End::Signal("sem resposta do host".into()));
        let rejected = render(End::Signal("SDP: oferta inválida".into()));
        assert_ne!(
            timeout.1, rejected.1,
            "host timeout e rejeição SDP precisam de descrições distintas"
        );
        assert!(
            timeout.1.to_lowercase().contains("tempo limite"),
            "host timeout preserva a causa: {}",
            timeout.1
        );
        assert!(
            rejected.1.to_lowercase().contains("sdp"),
            "rejeição SDP preserva a causa: {}",
            rejected.1
        );
        assert_eq!(
            signal_failure_code_for_text(&timeout.1),
            Some("SIGNAL-TIMEOUT")
        );
        assert_eq!(
            signal_failure_code_for_text(&rejected.1),
            Some("SDP-REJECTED")
        );
        assert_eq!(
            render(End::SignalTimeout("sem resposta do host".into())),
            timeout,
            "causa tipada de host timeout mantém descrição e código"
        );
        assert_eq!(
            render(End::SdpRejected("SDP: oferta inválida".into())),
            rejected,
            "causa tipada de rejeição SDP mantém descrição e código"
        );
    }
}
