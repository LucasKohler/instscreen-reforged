//! Per-second stats for METRICS.md (`--stats-csv`). One line per second.

use std::fs::File;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows::Win32::Foundation::FILETIME;
#[cfg(windows)]
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
#[cfg(windows)]
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

#[derive(Default)]
pub struct Stats {
    pub captured: AtomicU64,
    pub encoded: AtomicU64,
    pub bytes: AtomicU64,
    pub keyframes: AtomicU64,
    encode_ms: Mutex<Vec<f32>>,
    /// Latest snapshot, for the UI.
    pub last: Mutex<Snapshot>,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub t: f64,
    pub fps_captured: f64,
    pub fps_encoded: f64,
    pub dropped: u64,
    pub encode_p50: f32,
    pub encode_p99: f32,
    pub kbps: f64,
    pub cpu_pct: f64,
    pub ram_mb: f64,
    pub peers: usize,
    /// Rate REQUESTED from the titular encoder (applied, clamped,
    /// hysteresis-filtered by the session control loop) -- the target
    /// handed to the encoder, never a measured wire bitrate (that is
    /// `kbps`, from encoded bytes).
    pub target_kbps: u32,
    /// 70% of the known session upload (`0` = upload unknown).
    pub upload_budget_kbps: u32,
    /// kbps accounted against the budget at sample time: registered
    /// peers at their layer rates plus in-flight offer reservations.
    pub accounted_kbps: u32,
}

pub(crate) const MAX_ENCODE_SAMPLES: usize = 4096;

impl Stats {
    #[cfg(test)]
    pub(crate) fn encode_ms_len(&self) -> usize {
        self.encode_ms.lock().map(|v| v.len()).unwrap_or(0)
    }

    pub fn on_encoded(&self, bytes: usize, encode_ms: f32, key: bool) {
        self.encoded.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes as u64, Relaxed);
        if key {
            self.keyframes.fetch_add(1, Relaxed);
        }
        if let Ok(mut v) = self.encode_ms.lock()
            && v.len() < MAX_ENCODE_SAMPLES
        {
            v.push(encode_ms);
        }
    }
}

pub fn percentile(v: &mut [f32], p: f32) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f32::total_cmp);
    let p = p.clamp(0.0, 1.0);
    let i = ((v.len() - 1) as f32 * p).round() as usize;
    v[i.min(v.len() - 1)]
}

/// Percentile of `Duration` samples at full resolution: a sub-millisecond copy
/// (the common case for a plane copy) reports its real microseconds instead of
/// being truncated to whole milliseconds and reading as 0 ms. Empty input is
/// `Duration::ZERO` ("no samples yet"), callers that care check the sample count.
pub(crate) fn percentile_duration(samples: &[Duration], p: f32) -> Duration {
    if samples.is_empty() {
        return Duration::ZERO;
    }
    let mut v: Vec<Duration> = samples.to_vec();
    v.sort();
    let p = p.clamp(0.0, 1.0);
    let i = ((v.len() as f32 * p).ceil() as usize).saturating_sub(1);
    v[i.min(v.len() - 1)]
}

/// Process CPU percentage between successive [`CpuMeter::sample`] calls (100% =
/// one whole core). The viewer polls this once a second from its decode loop;
/// the host `Sampler` keeps its own accounting for the CSV.
pub(crate) struct CpuMeter {
    last_t: Instant,
    last_cpu: u64,
    cores: f64,
}

impl CpuMeter {
    pub(crate) fn new() -> Self {
        Self {
            last_t: Instant::now(),
            last_cpu: process_cpu_100ns(),
            cores: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .max(1) as f64,
        }
    }

    /// CPU % since the previous sample (the first sample measures since `new`).
    pub(crate) fn sample(&mut self) -> f64 {
        let now = Instant::now();
        let cpu = process_cpu_100ns();
        let dt = now.duration_since(self.last_t).as_secs_f64();
        let pct = if dt > 0.0 {
            cpu.saturating_sub(self.last_cpu) as f64 / 1e7 / dt / self.cores * 100.0
        } else {
            0.0
        };
        (self.last_t, self.last_cpu) = (now, cpu);
        pct
    }
}

#[cfg(windows)]
fn filetime(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

#[cfg(windows)]
fn process_cpu_100ns() -> u64 {
    let (mut c, mut e, mut k, mut u) = Default::default();
    unsafe {
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    filetime(k) + filetime(u)
}

#[cfg(windows)]
pub fn ram_mb() -> f64 {
    let mut m = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut m, m.cb);
    }
    m.WorkingSetSize as f64 / 1_048_576.0
}

/// Kernel + user CPU time of this process in 100 ns units (`getrusage`).
#[cfg(target_os = "linux")]
fn process_cpu_100ns() -> u64 {
    // SAFETY: `ru` is a valid out-pointer for RUSAGE_SELF.
    let ru = unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) != 0 {
            return 0;
        }
        ru
    };
    let tv = |t: libc::timeval| t.tv_sec as u64 * 10_000_000 + t.tv_usec as u64 * 10;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// Resident set size in MiB (`/proc/self/statm`: resident pages x page size).
#[cfg(target_os = "linux")]
pub fn ram_mb() -> f64 {
    let pages = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .unwrap_or(0);
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    (pages * page) as f64 / 1_048_576.0
}

/// Samples every second; `extra` fills peers/target/dropped. Writes CSV if `csv` is set.
pub struct Sampler {
    start: Instant,
    last_t: Instant,
    last_cpu: u64,
    last_cap: u64,
    last_enc: u64,
    last_bytes: u64,
    csv: Option<File>,
    cores: f64,
    scratch: Vec<f32>,
}

impl Sampler {
    pub fn new(csv: Option<&str>) -> std::io::Result<Self> {
        let csv = match csv {
            Some(p) => {
                let mut f = File::create(p)?;
                writeln!(
                    f,
                    "t_s,fps_captured,fps_encoded,dropped_total,encode_ms_p50,encode_ms_p99,kbps,target_kbps,cpu_pct,ram_mb,peers,upload_budget_kbps,accounted_kbps"
                )?;
                Some(f)
            }
            None => None,
        };
        let now = Instant::now();
        Ok(Self {
            start: now,
            last_t: now,
            last_cpu: process_cpu_100ns(),
            last_cap: 0,
            last_enc: 0,
            last_bytes: 0,
            csv,
            cores: std::thread::available_parallelism()
                .map(|n| n.get() as f64)
                .unwrap_or(1.0),
            scratch: Vec::with_capacity(128),
        })
    }

    pub fn sample(&mut self, s: &Stats, dropped: u64, peers: usize, target_kbps: u32) -> Snapshot {
        self.sample_with_budget(s, dropped, peers, target_kbps, 0, 0)
    }

    /// [`Sampler::sample`] plus the hub's admission budget snapshot
    /// (70% upload budget and accounted kbps); `sample` keeps the
    /// bench/no-hub callers at zero budget.
    pub fn sample_with_budget(
        &mut self,
        s: &Stats,
        dropped: u64,
        peers: usize,
        target_kbps: u32,
        upload_budget_kbps: u32,
        accounted_kbps: u32,
    ) -> Snapshot {
        let now = Instant::now();
        let dt = now.duration_since(self.last_t).as_secs_f64().max(1e-3);
        let cpu = process_cpu_100ns();
        let (cap, enc, bytes) = (
            s.captured.load(Relaxed),
            s.encoded.load(Relaxed),
            s.bytes.load(Relaxed),
        );
        self.scratch.clear();
        if let Ok(mut guard) = s.encode_ms.lock() {
            std::mem::swap(&mut self.scratch, &mut *guard);
        }
        let snap = Snapshot {
            t: now.duration_since(self.start).as_secs_f64(),
            fps_captured: cap.saturating_sub(self.last_cap) as f64 / dt,
            fps_encoded: enc.saturating_sub(self.last_enc) as f64 / dt,
            dropped,
            encode_p50: percentile(&mut self.scratch, 0.5),
            encode_p99: percentile(&mut self.scratch, 0.99),
            kbps: bytes.saturating_sub(self.last_bytes) as f64 * 8.0 / 1000.0 / dt,
            cpu_pct: cpu.saturating_sub(self.last_cpu) as f64 / 1e7 / dt / self.cores * 100.0,
            ram_mb: ram_mb(),
            peers,
            target_kbps,
            upload_budget_kbps,
            accounted_kbps,
        };
        (
            self.last_t,
            self.last_cpu,
            self.last_cap,
            self.last_enc,
            self.last_bytes,
        ) = (now, cpu, cap, enc, bytes);
        if let Some(f) = &mut self.csv {
            let _ = writeln!(
                f,
                "{:.1},{:.1},{:.1},{},{:.2},{:.2},{:.0},{},{:.2},{:.1},{},{},{}",
                snap.t,
                snap.fps_captured,
                snap.fps_encoded,
                snap.dropped,
                snap.encode_p50,
                snap.encode_p99,
                snap.kbps,
                snap.target_kbps,
                snap.cpu_pct,
                snap.ram_mb,
                snap.peers,
                snap.upload_budget_kbps,
                snap.accounted_kbps
            );
        }
        *s.last.lock().unwrap() = snap.clone();
        snap
    }
}

/// Decode-cost sample strictly above this (`>`, equality does not count)
/// is evidence of sustained decode pressure.
pub(crate) const DECODE_COST_HIGH: Duration = Duration::from_millis(14);
/// Decode-cost sample strictly below this (`<`, equality does not count)
/// is evidence of recovery headroom.
pub(crate) const DECODE_COST_LOW: Duration = Duration::from_millis(11);
/// How long samples must stay strictly above [`DECODE_COST_HIGH`] before
/// decode pressure activates.
pub(crate) const DECODE_PRESSURE_SUSTAIN: Duration = Duration::from_secs(2);
/// How long samples must stay strictly below [`DECODE_COST_LOW`] before
/// active decode pressure clears.
pub(crate) const DECODE_RECOVERY_SUSTAIN: Duration = Duration::from_secs(10);
/// A valid decode sample older than this proves nothing: both sustain
/// windows reset. Decode samples arrive per delivered picture (tens of
/// ms apart even for a static screen resending every ~200 ms), so 1 s
/// without a valid sample is a genuine evidence gap, not a slow frame.
pub(crate) const DECODE_SAMPLE_MAX_AGE: Duration = Duration::from_secs(1);

/// Sustained decode-pressure state for one watch session (1.4).
///
/// Fed one valid decode-cost sample per delivered picture (see
/// `DecMetricsTracker::note_decode_sample` for what a sample timed; the
/// caller supplies the observation instant), it activates only after
/// [`DECODE_PRESSURE_SUSTAIN`] of samples strictly above
/// [`DECODE_COST_HIGH`] and clears only after [`DECODE_RECOVERY_SUSTAIN`]
/// of samples strictly below [`DECODE_COST_LOW`] — strict inequalities,
/// so equality (14 ms / 11 ms) and anything in the neutral band between
/// them breaks both windows instead of counting toward either. A sample
/// arriving after a >[`DECODE_SAMPLE_MAX_AGE`] gap (and each `tick` past
/// that age) resets both windows before evaluating, so a sustain can
/// never complete on evidence nobody measured in between; an active
/// pressure, however, is retained across gaps and absences — stale
/// silence neither activates nor clears it, only fresh below-threshold
/// samples clear it. `on_sample(None, ..)` (a delivered picture without
/// a valid decode segment) counts for nothing and refreshes nothing.
/// Transitions are edge returns: `Some(true)` once on activation,
/// `Some(false)` once on clearing, `None` otherwise. `reset` is the
/// session boundary: a new session starts inactive with empty windows
/// and must re-earn activation.
#[derive(Debug, Default)]
pub(crate) struct DecodePressureTracker {
    pressure_active: bool,
    above_since: Option<Instant>,
    below_since: Option<Instant>,
    last_valid_at: Option<Instant>,
    last_cost: Option<Duration>,
}

impl DecodePressureTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn active(&self) -> bool {
        self.pressure_active
    }

    #[cfg_attr(not(test), allow(dead_code))] // asserted by the tracker tests
    pub(crate) fn last_cost(&self) -> Option<Duration> {
        self.last_cost
    }

    /// Session reset: inactive again, every window and freshness stamp
    /// forgotten. Production sessions get a fresh tracker per decode
    /// loop; this is the explicit boundary for any reused tracker.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn reset(&mut self) {
        self.pressure_active = false;
        self.above_since = None;
        self.below_since = None;
        self.last_valid_at = None;
        self.last_cost = None;
    }

    fn expire_stale(&mut self, at: Instant) {
        if self
            .last_valid_at
            .is_some_and(|t| at.saturating_duration_since(t) > DECODE_SAMPLE_MAX_AGE)
        {
            self.above_since = None;
            self.below_since = None;
        }
    }

    /// Periodic expiry check: a gap with no arriving sample resets both
    /// sustain windows. Never toggles `pressure_active` by itself.
    pub(crate) fn tick(&mut self, at: Instant) {
        self.expire_stale(at);
    }

    /// One observed sample (`None` = picture without a valid decode
    /// segment: ignored entirely). Returns the new state on a transition.
    pub(crate) fn on_sample(&mut self, cost: Option<Duration>, at: Instant) -> Option<bool> {
        let cost = cost?;
        // A gap since the last valid sample restarts both windows before
        // this sample is judged (the sample itself may start a new one).
        self.expire_stale(at);
        self.last_valid_at = Some(at);
        self.last_cost = Some(cost);
        if cost > DECODE_COST_HIGH {
            self.below_since = None;
            if self.pressure_active {
                return None;
            }
            let since = *self.above_since.get_or_insert(at);
            if at.saturating_duration_since(since) >= DECODE_PRESSURE_SUSTAIN {
                self.pressure_active = true;
                self.above_since = None;
                return Some(true);
            }
            return None;
        }
        if cost < DECODE_COST_LOW {
            self.above_since = None;
            if !self.pressure_active {
                return None;
            }
            let since = *self.below_since.get_or_insert(at);
            if at.saturating_duration_since(since) >= DECODE_RECOVERY_SUSTAIN {
                self.pressure_active = false;
                self.below_since = None;
                return Some(false);
            }
            return None;
        }
        // Neutral band, equality included: sustained means continuous.
        self.above_since = None;
        self.below_since = None;
        None
    }
}

/// Why a focus switch to the high layer may have to wait for its first
/// high frame, as classified by the SENDER on the sending path when
/// the qualifying AU is actually written (the only side that knows
/// both its IDR gate state and whether a decodable AU became
/// available without waiting for the gate): `Immediate` is "alta sem
/// espera pelo limitador" -- the peer was already settled on the
/// layer (its decode chain is valid, no IDR owed), a decodable AU
/// was available before the gate window opened, or the window was
/// already open at ask time so an IDR could be forced at once;
/// `Limited` is "limitador" -- a switch that really had to wait for
/// the 1 s gate window to open before its decodable AU could be
/// emitted. The viewer never infers this locally: it only records
/// the classification the sender echoes back for the exact focus
/// generation (and AU identity) it asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusWait {
    Immediate,
    Limited,
}

impl FocusWait {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            FocusWait::Immediate => "imediato",
            FocusWait::Limited => "limitador",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "imediato" => Some(FocusWait::Immediate),
            "limitador" => Some(FocusWait::Limited),
            _ => None,
        }
    }
}

/// Observable identity of one access unit, shared by sender and
/// viewer: the per-session focus token, the track key, and the
/// AU's raw RTP timestamp (90 kHz ticks mod 2^32, zero-extended
/// -- the transported value itself, with no per-side anchor for
/// a lost AU to shift; see `RtpTimestampGuard` in `rtc` and
/// `MediaCursor` in `viewer`). The delivery ack names exactly
/// one AU by this identity and the decoded frame carries the
/// same identity, so the two halves of the measurement can be
/// combined in either arrival order and a still-queued low frame
/// can never be mistaken for the high one. The sender guard
/// keeps the transmitted timestamp unambiguous per peer/track
/// (a layer switch reusing a capture bumps instead of
/// repeating); the pending generation, checked on the ack and
/// classification, bounds the identity to this click, so the
/// 2^32 wrap (~13 h at 90 kHz) can never resurrect a stale
/// candidate from the retained recent history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AuIdentity {
    pub session: std::sync::Arc<str>,
    pub key: &'static str,
    pub rtp_ticks: i64,
}

/// One decode-cost observation bound to the exact AU that was
/// decoded to measure it, produced by the decode loop in the same
/// iteration that delivered that AU's picture (never assembled at
/// publish time from independent latest-cost/latest-layer reads,
/// which could name different frames). `identity` is `None` only
/// on paths without RTP identity (local preview): such a sample
/// can feed decode pressure but can never become budget proof.
/// `fps` is the decode loop's segment-local estimate at that AU
/// (media-timeline spacing of recent AUs of this track/session,
/// reset on a segment/size change), so a cost-per-second derived
/// from this snapshot never inherits another layer's or session's
/// rate. `sample_seq` is the decoder's lifetime valid-sample
/// counter at that AU (only advances on a real valid sample).
/// `fps_stable` marks that this estimate already rests on
/// several consistent spacings of the CURRENT cadence regime
/// (the first frame, and the first frames after a size or
/// cadence change, are unstable): a cost-per-second formed from
/// an unstable fps can badly understate the real one (a 60 fps
/// segment still carrying the previous layer's 30 fps estimate
/// bills half its true cost), so unbiased recovery credit
/// requires it (see [`ProvenAuSample::stable_cost_per_sec`]).
#[derive(Clone, Debug)]
pub(crate) struct AuDecodeSnapshot {
    pub identity: Option<AuIdentity>,
    pub cost: Duration,
    pub sample_seq: u64,
    pub fps: f64,
    pub fps_stable: bool,
}

/// Full identity of one counted sample for freshness/baseline
/// comparisons: session token + decoder sample counter + raw RTP
/// ticks. A reconnected session legitimately repeats both the
/// counter (a fresh decoder restarts it) and the raw ticks (a
/// fresh sender clock starts over), so neither alone can tell a
/// new session's sample from the old session's -- the triple can.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SampleKey {
    pub session: std::sync::Arc<str>,
    pub seq: u64,
    pub rtp_ticks: i64,
}

/// A decode sample the SENDER has proven belongs to one layer:
/// the budget evidence named this exact AU identity (session +
/// track + raw RTP ticks actually written), and the snapshot
/// above was produced by decoding that same AU. Cost and fps are
/// that snapshot's own -- never the latest publish-time cost
/// paired with a layer resolved for some other frame, and never
/// a layer inferred from the last explicit ask, the desired
/// layer or a settled label. Autonomous sender changes (TWCC
/// demotion/promotion, decode pressure) reach this proof through
/// the same evidence, keyed on the layer of the AU actually
/// written (carried on the sender's `Msg`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProvenAuSample {
    pub identity: AuIdentity,
    pub layer: crate::media::encoder::Layer,
    pub decode_ms: f64,
    pub fps: f64,
    /// The snapshot's fps rests on a stable cadence regime
    /// (see [`AuDecodeSnapshot::fps_stable`]). Without it the
    /// fps may still describe the PREVIOUS layer/segment (the
    /// layers may share a resolution, so no size reset ever
    /// fires), and a cost-per-second built on it underestimates.
    pub fps_stable: bool,
    pub sample_seq: u64,
}

impl ProvenAuSample {
    pub(crate) fn sample_key(&self) -> SampleKey {
        SampleKey {
            session: self.identity.session.clone(),
            seq: self.sample_seq,
            rtp_ticks: self.identity.rtp_ticks,
        }
    }

    /// Cost per wall second from THIS snapshot's own cost and fps
    /// (the same AU both numbers were measured on).
    pub(crate) fn cost_per_sec(&self) -> f64 {
        (self.decode_ms.max(0.0) * self.fps.max(0.0)).min(f64::MAX / 2.0)
    }

    /// [`cost_per_sec`](Self::cost_per_sec) only when this sample
    /// can honestly bill a per-second cost for recovery: a
    /// strictly positive, finite per-frame cost under a VALID
    /// (positive, finite) and STABLE fps. A first frame (fps 0),
    /// a just-switched segment (fps still the old layer's
    /// cadence) or any non-finite value yields `None` -- callers
    /// must then bill the recorded reference (no credit), never
    /// the understated product: that is the conservative
    /// fallback that cannot manufacture a restore.
    pub(crate) fn stable_cost_per_sec(&self) -> Option<f64> {
        (self.fps_stable
            && self.decode_ms.is_finite()
            && self.decode_ms > 0.0
            && self.fps.is_finite()
            && self.fps > 0.0)
            .then(|| self.cost_per_sec())
    }
}

/// One completed focus measurement: click (`begin`) to the decoded
/// instant of the exact AU the sender confirmed delivered (see
/// [`FocusLatencyTracker`]). The latency is stamped at that AU's
/// decoded/displayable instant, never at the ack's arrival.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FocusRecord {
    pub generation: u64,
    pub key: String,
    pub latency: Duration,
    pub wait: Option<FocusWait>,
    /// Raw RTP timestamp (mod 2^32) of the AU that completed the measure.
    pub rtp_ticks: i64,
}

struct PendingFocus {
    generation: u64,
    key: String,
    at: Instant,
    wait: Option<FocusWait>,
    /// Identity of the AU the sender confirmed was written for
    /// this generation, once its ack has arrived.
    delivered: Option<AuIdentity>,
    /// Bounded FIFO of decoded-frame identities seen while this
    /// switch is pending, with their decoded instants. The acked AU
    /// may decode before its ack arrives (RTP overtaking SCTP), so
    /// candidates are retained and matched by identity.
    decoded: std::collections::VecDeque<(AuIdentity, Instant)>,
}

/// How many decoded-frame candidates a pending switch retains for
/// a late delivery ack (~2 s at 60 fps). Only the acked identity
/// can complete the measure; older candidates evict first.
const FOCUS_DECODED_CANDIDATES: usize = 128;

/// Click-to-first-high-frame measurement for viewer focus switches
/// (etapa 3, 2.2). A switch is identified by (generation, track key):
/// `begin` supersedes any pending switch, so successive focus clicks
/// can never attribute a late frame (or a late sender ack) of an old
/// generation to the new one. Completion additionally requires ALL
/// of: the sender's final wait classification for this generation,
/// its delivered confirmation naming one exact AU identity, and a
/// decoded frame carrying that same identity. The three can arrive
/// in any order (the ack may overtake queued low frames, or the
/// high frame may decode before the ack lands); whichever arrives
/// last completes the measurement, but the latency is always the
/// decoded instant of the acked AU minus the click — never the
/// ack's arrival. Frames of the still-visible low layer, stale
/// generations, and AUs written before the ask never complete it.
/// The sender's classification is recorded verbatim and kept
/// apart: [`last_immediate`](Self::last_immediate) is the
/// no-limiter-wait bucket (meta <1 s),
/// [`last_limited`](Self::last_limited) the separate limiter-wait
/// bucket.
#[derive(Default)]
pub(crate) struct FocusLatencyTracker {
    pending: Option<PendingFocus>,
    last_immediate: Option<Duration>,
    last_limited: Option<Duration>,
    last: Option<FocusRecord>,
}

impl FocusLatencyTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A focus click asking generation `generation` for `key`'s high
    /// layer at `at`. Any previous pending switch is superseded: its
    /// acks and frames stop matching from here on.
    pub(crate) fn begin(&mut self, generation: u64, key: &str, at: Instant) {
        self.pending = Some(PendingFocus {
            generation,
            key: key.to_string(),
            at,
            wait: None,
            delivered: None,
            decoded: std::collections::VecDeque::new(),
        });
    }

    fn pending_matches(&self, generation: u64, key: &str) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.generation == generation && p.key == key)
    }

    /// The sender classified the wait for this generation at
    /// delivery time on the sending path (see `FocusWait`). Stale
    /// generations and other tracks are ignored. Returns the
    /// completed record when this classification was the last of
    /// the three inputs the pending switch was waiting for.
    pub(crate) fn note_classified(
        &mut self,
        generation: u64,
        key: &str,
        wait: FocusWait,
    ) -> Option<FocusRecord> {
        if !self.pending_matches(generation, key) {
            return None;
        }
        if let Some(p) = self.pending.as_mut() {
            p.wait = Some(wait);
        }
        self.try_complete()
    }

    /// Whether a classification for (generation, key) would be
    /// accepted right now (lets callers update pending UI state
    /// without completing the measure themselves).
    pub(crate) fn accepts_classified(&self, generation: u64, key: &str) -> bool {
        self.pending_matches(generation, key)
    }

    /// The sender confirmed the exact AU `identity` was written to
    /// this viewer for this generation. The identity's track must
    /// be the pending switch's track; the decoded frame carrying
    /// it may already be retained or may arrive later. Returns the
    /// completed record when this ack was the last missing input.
    pub(crate) fn note_delivered(
        &mut self,
        generation: u64,
        key: &str,
        identity: AuIdentity,
    ) -> Option<FocusRecord> {
        if !self.pending_matches(generation, key) || identity.key != key {
            return None;
        }
        if let Some(p) = self.pending.as_mut() {
            p.delivered = Some(identity);
        }
        self.try_complete()
    }

    /// A frame was decoded on `key` at `at`, carrying the identity
    /// of the AU that produced it (`None` on paths without RTP
    /// identity, e.g. local preview -- those never complete a
    /// remote focus measure). The candidate is retained by
    /// identity; completion happens only when the acked AU's
    /// identity matches a retained candidate, so low-layer frames
    /// decoded during the wait -- before or after the ack --
    /// never complete the high-layer measurement.
    pub(crate) fn on_decoded_frame(
        &mut self,
        key: &str,
        identity: Option<AuIdentity>,
        at: Instant,
    ) -> Option<FocusRecord> {
        let identity = identity?;
        if identity.key != key {
            return None;
        }
        let p = self.pending.as_mut()?;
        if p.key != key {
            return None;
        }
        // The same raw timestamp decoded again means a second AU
        // carried it (another layer's AU of the same captured
        // frame, from a sender without the timestamp guard): the
        // older candidate is superseded by the latest decoded AU
        // with that identity, never matched first-in.
        p.decoded.retain(|(id, _)| id != &identity);
        if p.decoded.len() >= FOCUS_DECODED_CANDIDATES {
            p.decoded.pop_front();
        }
        p.decoded.push_back((identity, at));
        self.try_complete()
    }

    /// Completes (and clears) the pending switch when classification,
    /// delivered identity, and a decoded candidate with that exact
    /// identity are all present. Latency runs from the click to the
    /// candidate's decoded instant -- whichever input arrived last
    /// triggers this, but the ack's arrival never moves the stamp.
    fn try_complete(&mut self) -> Option<FocusRecord> {
        let p = self.pending.as_ref()?;
        let delivered = p.delivered.as_ref()?;
        let wait = p.wait?;
        let decoded_at = p
            .decoded
            .iter()
            .find(|(id, _)| id == delivered)
            .map(|(_, at)| *at)?;
        let (generation, key, begin_at, rtp_ticks) =
            (p.generation, p.key.clone(), p.at, delivered.rtp_ticks);
        let _ = self.pending.take().expect("checked above");
        let record = FocusRecord {
            generation,
            key,
            latency: decoded_at.saturating_duration_since(begin_at),
            wait: Some(wait),
            rtp_ticks,
        };
        match wait {
            FocusWait::Immediate => self.last_immediate = Some(record.latency),
            FocusWait::Limited => self.last_limited = Some(record.latency),
        }
        self.last = Some(record.clone());
        Some(record)
    }

    /// Wait classification of the pending switch for `key`, if one is
    /// in flight (inner `None` = sender has not classified yet).
    pub(crate) fn pending_wait(&self, key: &str) -> Option<Option<FocusWait>> {
        let p = self.pending.as_ref()?;
        (p.key == key).then_some(p.wait)
    }

    pub(crate) fn last_immediate(&self) -> Option<Duration> {
        self.last_immediate
    }

    pub(crate) fn last_limited(&self) -> Option<Duration> {
        self.last_limited
    }

    /// Abandons the pending switch without completing it (its
    /// generation will never ack again — e.g. the decode budget
    /// reduced the focus to the low layer). Completed buckets stay.
    pub(crate) fn cancel_pending(&mut self) {
        self.pending = None;
    }
}

/// Aggregate decode-cost budget across every received track (etapa 3,
/// 2.2): the sum of per-track decode costs (`decode_ms` per decoded
/// frame × its fps = ms of decode work per wall second) must fit a
/// budget; over budget, degradation walks down a fixed ladder —
/// thumbnails lose frames / pause FIRST, and only when the focused
/// track alone still busts the budget does the focus itself drop
/// (the sender's low layer, 360p30 for a screen share, requested as
/// the last resort). Recovery walks back up one rung at a time and
/// only after consecutive evaluations comfortably under the budget,
/// so a borderline load cannot flap pause/resume every second.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DecodeLevel {
    #[default]
    Normal,
    ThumbnailsPaused,
    FocusReduced,
}

/// Degradation ladder of the summed decode budget (etapa 6, 9.1 / 3.2):
/// 1. existing low layer of screen thumbnails goes to 360p30;
/// 2. thumbnail webcams are paused;
/// 3. last resort: the focused track drops to its low layer (360p30; 3.2 card).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ModoLeveStep {
    #[default]
    Normal,
    Thumbnails360,
    ThumbnailsWebcamsPaused,
    FocusReduced,
}

impl ModoLeveStep {
    fn level(self) -> DecodeLevel {
        match self {
            ModoLeveStep::Normal => DecodeLevel::Normal,
            ModoLeveStep::Thumbnails360 | ModoLeveStep::ThumbnailsWebcamsPaused => {
                DecodeLevel::ThumbnailsPaused
            }
            ModoLeveStep::FocusReduced => DecodeLevel::FocusReduced,
        }
    }

    fn down(self) -> Self {
        match self {
            ModoLeveStep::Normal => ModoLeveStep::Thumbnails360,
            ModoLeveStep::Thumbnails360 => ModoLeveStep::ThumbnailsWebcamsPaused,
            ModoLeveStep::ThumbnailsWebcamsPaused | ModoLeveStep::FocusReduced => {
                ModoLeveStep::FocusReduced
            }
        }
    }

    fn up(self) -> Option<Self> {
        match self {
            ModoLeveStep::Normal => None,
            ModoLeveStep::Thumbnails360 => Some(ModoLeveStep::Normal),
            ModoLeveStep::ThumbnailsWebcamsPaused => Some(ModoLeveStep::Thumbnails360),
            ModoLeveStep::FocusReduced => Some(ModoLeveStep::ThumbnailsWebcamsPaused),
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            ModoLeveStep::Normal => "normal",
            ModoLeveStep::Thumbnails360 => "miniaturas em 360p30",
            ModoLeveStep::ThumbnailsWebcamsPaused => "webcams das miniaturas pausadas",
            ModoLeveStep::FocusReduced => "modo leve ativado · foco em 360p30",
        }
    }
}

/// Minimum interval between two automatic recovery steps (9.1).
const DECODE_RISE_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// One track's current decode cost for [`DecodeBudgetTracker`]:
/// `key` identifies the track, `is_focus` marks the (single)
/// protected track. `decode_ms`/`fps` are the LATEST decoded
/// snapshot's per-frame cost and window fps (the measured load
/// used to shed thumbnails; `0.0` = no valid sample yet) -- they
/// carry no layer claim by themselves.
///
/// `proven` is the newest snapshot the sender has proven belongs
/// to a layer (a budget-evidence answer naming that exact AU,
/// paired with the snapshot produced by decoding it; see
/// [`ProvenAuSample`]). ALL recovery testimony -- the recorded
/// high reference, the same-layer baseline and every fresh-sample
/// credit in `FocusReduced` -- is read exclusively from `proven`:
/// an unproven (`None`) sample still counts its measured load
/// toward the total, but it never establishes a baseline and
/// never credits an improvement. Layer is never derived from
/// resolution/fps either: modes of the two layers may coincide,
/// so only the sender's written-AU evidence labels a sample.
#[derive(Clone, Debug)]
pub(crate) struct TrackCost {
    pub key: String,
    pub is_focus: bool,
    pub decode_ms: f64,
    pub fps: f64,
    pub proven: Option<ProvenAuSample>,
}

/// The degradation plan computed for this evaluation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DecodePlan {
    pub level: DecodeLevel,
    /// Non-focus track keys to pause (empty unless thumbnails are
    /// being shed). The focused track is never in this list.
    pub paused_keys: Vec<String>,
    /// True only at [`DecodeLevel::FocusReduced`]: ask the sender
    /// for the focus track's low layer (360p30 screen / 360p30
    /// webcam) as the last resort.
    pub reduce_focus: bool,
    /// Measured total (latest cost per track at its retained fps).
    pub total_ms_per_sec: f64,
    /// Prospective total with the focused track billed at the cost
    /// returning to the high layer would impose (see
    /// [`DecodeBudgetTracker`]): while the focus is reduced this
    /// stays at the recorded high reference -- scaled only by a
    /// sustained per-frame improvement measured under the SAME
    /// low layer, or replaced by a genuinely observed high cost --
    /// so a cheap low-layer total never fabricates recovery.
    /// Equal to `total_ms_per_sec` whenever the focus is not reduced.
    pub prospective_total_ms_per_sec: f64,
    /// The explicit room focus this plan was computed for (the
    /// single visually focused track key, set by the UI layer —
    /// never derived from the sender layer asks). `None` until a
    /// room focus is declared / after its owner retires.
    pub focus_key: Option<String>,
    /// Budget focus epoch the plan was computed at: bumped on
    /// every explicit focus swap, so a caller holding an older
    /// plan can tell it is stale and must not apply its pauses
    /// (above all not to the newly focused track).
    pub focus_epoch: u64,
    /// Monotonic evaluation counter: bumped on every accepted
    /// publish, so an older plan from ANOTHER evaluation at the
    /// same focus epoch is still recognized as outdated.
    pub plan_seq: u64,
}

/// Default aggregate decode budget: 500 ms of decode work per wall
/// second summed over every decoded track. One 1080p60 hardware
/// decode costs a few ms/frame (≤ ~360 ms/s); software or weak-GPU
/// multi-track viewing crosses this quickly, which is exactly when
/// thumbnails must shed before the focus does.
pub(crate) const DECODE_BUDGET_DEFAULT_MS_PER_SEC: f64 = 500.0;
/// Recovery needs the total under this fraction of the budget for
/// this many consecutive evaluations before stepping back up.
const DECODE_RECOVERY_FRACTION: f64 = 0.6;
const DECODE_RECOVERY_EVALUATIONS: u32 = 2;
/// Freshness window for FocusReduced recovery credit, at the
/// ~1 Hz publish cadence: a credited fresh proven sample keeps
/// the streak alive only if the NEXT fresh credit lands within
/// this gap. One lost proof (about two publish intervals, plus
/// interleaved publishes from other owners inside the same
/// seconds) still recovers; a stale/non-renewed sample
/// republished across a longer hot spell cannot join an old
/// credit to a later fresh one -- after the gap the streak
/// restarts from the next fresh sample, and the already-counted
/// sample stays counted (republishing it never re-earns credit).
/// Inside the gap, a tick whose CURRENT load (latest per-frame
/// cost at the proven snapshot's cadence) evidences pressure
/// above the recovery fraction likewise invalidates the streak
/// at once, sample consumed -- the window forgives a lost or
/// delayed proof, never an observed regression.
pub(crate) const DECODE_RECOVERY_CREDIT_MAX_GAP: Duration = Duration::from_secs(5);

/// Per-focus high-cost reference recorded when the budget first
/// reduces the focus: the cost the focus imposed at entry, keyed
/// by the focused track, so recovery can be judged prospectively
/// (what returning to high would cost) instead of by the cheap
/// low-layer samples the reduction itself produces.
#[derive(Clone, Debug)]
struct FocusHighRef {
    key: String,
    entry_cost_per_sec: f64,
    entry_sample: Option<SampleKey>,
}

#[derive(Default)]
struct FocusAgg {
    key: Option<String>,
    cost: f64,
    decode_ms: f64,
    proven: Option<ProvenAuSample>,
}

#[derive(Debug)]
pub(crate) struct DecodeBudgetTracker {
    budget_ms_per_sec: f64,
    level: DecodeLevel,
    recovery_streak: u32,
    /// Recorded high reference for the currently reduced focus.
    focus_ref: Option<FocusHighRef>,
    /// Per-frame decode cost of the first genuinely decoded
    /// low-layer sample seen after entering `FocusReduced` (the
    /// same-layer baseline improvements are measured against;
    /// it never moves down, so the reduction's own first cheap
    /// samples cannot become their own evidence of improvement).
    /// The whole proven sample is kept (identity + fps too): the
    /// baseline is only comparable to a later sample of the SAME
    /// session and layer, and a new session's first low sample
    /// must re-establish it instead of inheriting this one.
    low_baseline: Option<ProvenAuSample>,
    /// Identity of the last fresh proven focus sample counted
    /// toward FocusReduced recovery (repeated publishes of one
    /// stale sample count once, never as sustained evidence;
    /// the session inside the key stops a restarted decoder
    /// counter / repeated raw RTP ticks from looking fresh).
    /// Consumption is MONOTONIC per session (see
    /// `consumed_watermark`): this identity is never un-marked
    /// by an absence, a streak expiry or an over-threshold
    /// tick, so a frozen proof can never be re-credited when
    /// the load later eases again.
    recovery_sample: Option<SampleKey>,
    /// Highest `sample_seq` ever consumed as recovery/baseline
    /// testimony in one pinned session: any later proven sample
    /// of that session at or below the watermark is already
    /// consumed, even if it is not the most recent consumed
    /// identity. The decoder counter is lifetime-monotonic per
    /// track/session, so one watermark replaces an unbounded
    /// consumed set; a different session restarts the count
    /// and is judged on its own samples.
    consumed_watermark: Option<(std::sync::Arc<str>, u64)>,
    /// Evaluation instant of the last fresh sample that
    /// incremented the FocusReduced recovery streak. A streak
    /// whose last credit is older than
    /// [`DECODE_RECOVERY_CREDIT_MAX_GAP`] expires (see there);
    /// keyed to evaluations of this tracker, which publishes
    /// at ~1 Hz per owner.
    recovery_credit_at: Option<Instant>,
    /// Explicit visual focus key this tracker is bound to (the
    /// room selection, set authoritatively by the shared budget
    /// or derived from a present focus entry by `evaluate`).
    /// The prospective reference is only valid while the bound
    /// key stays the reference's key: a swap re-decides the new
    /// focus by its current costs, while a temporary absence of
    /// the bound focus (entry missing from one evaluation) keeps
    /// the reference and discards only frame/session testimony
    /// (recovery streak, counted sample and low baseline).
    bound_focus_key: Option<String>,
    bound_focus_known: bool,
    /// Opt-in summed-budget ladder of 9.1 (enabled by the watch UI for
    /// the room viewing session; the legacy per-focus ladder above
    /// stays the default for standalone tracker unit tests).
    modo_leve: bool,
    modo_leve_step: ModoLeveStep,
    last_rise_at: Option<Instant>,
    manual_override: bool,
}

impl Default for DecodeBudgetTracker {
    fn default() -> Self {
        Self::new(DECODE_BUDGET_DEFAULT_MS_PER_SEC)
    }
}

impl DecodeBudgetTracker {
    pub(crate) fn new(budget_ms_per_sec: f64) -> Self {
        Self {
            budget_ms_per_sec: budget_ms_per_sec.max(1.0),
            level: DecodeLevel::Normal,
            recovery_streak: 0,
            focus_ref: None,
            low_baseline: None,
            recovery_sample: None,
            consumed_watermark: None,
            recovery_credit_at: None,
            bound_focus_key: None,
            bound_focus_known: false,
            modo_leve: false,
            modo_leve_step: ModoLeveStep::Normal,
            last_rise_at: None,
            manual_override: false,
        }
    }

    /// Tracker already on the 9.1 ladder: screen thumbnails 360p30,
    /// then thumbnail webcams paused, then focused track's low layer.
    #[cfg(test)]
    pub(crate) fn new_modo_leve(budget_ms_per_sec: f64) -> Self {
        let mut tracker = Self::new(budget_ms_per_sec);
        tracker.enable_modo_leve();
        tracker
    }

    pub(crate) fn enable_modo_leve(&mut self) {
        if self.modo_leve {
            return;
        }
        self.modo_leve = true;
        self.modo_leve_step = ModoLeveStep::Normal;
        self.level = DecodeLevel::Normal;
        self.recovery_streak = 0;
        self.last_rise_at = None;
        self.manual_override = false;
        self.clear_focus_prospective();
    }

    pub(crate) fn engage_manual_override(&mut self) {
        self.manual_override = true;
        self.modo_leve_step = ModoLeveStep::Normal;
        self.level = DecodeLevel::Normal;
        self.recovery_streak = 0;
        self.last_rise_at = None;
    }

    pub(crate) fn clear_manual_override(&mut self) {
        self.manual_override = false;
    }

    pub(crate) fn manual_override_active(&self) -> bool {
        self.manual_override
    }

    pub(crate) fn modo_leve_step(&self) -> ModoLeveStep {
        self.modo_leve_step
    }

    /// Back to a fresh tracker: no degradation level retained and no
    /// recovery credit carried (the shared-budget reset when the
    /// last contributing watch leaves the room view). `manual_override`
    /// is PRESERVED: leaving Assistir calls `clear_manual_override`
    /// explicitly before the last watch retires, while a reset caused
    /// by replacing/reconnecting the last owner must not end the
    /// user's manual choice.
    pub(crate) fn reset(&mut self) {
        self.level = DecodeLevel::Normal;
        self.recovery_streak = 0;
        self.clear_focus_prospective();
        self.bound_focus_key = None;
        self.bound_focus_known = false;
        self.modo_leve_step = ModoLeveStep::Normal;
        self.last_rise_at = None;
    }

    /// Binds the tracker to an explicitly swapped visual focus:
    /// recovery credit and the prospective record of the previous
    /// focus are retired at once, so the next evaluation decides
    /// the new focus by its current costs (a hot new focus gains
    /// its own reference there; one that fits alone is not
    /// reduced). A session removal of the bound focus does NOT
    /// call this (the visual key is unchanged), so its reference
    /// survives the absence and a reconnect reclaims it.
    pub(crate) fn note_explicit_focus(&mut self, key: Option<&str>) {
        if self.bound_focus_known && self.bound_focus_key.as_deref() != key {
            self.recovery_streak = 0;
            self.clear_focus_prospective();
        }
        self.bound_focus_key = key.map(str::to_string);
        self.bound_focus_known = true;
    }

    fn clear_focus_prospective(&mut self) {
        self.focus_ref = None;
        self.low_baseline = None;
        self.recovery_sample = None;
        self.consumed_watermark = None;
        self.recovery_credit_at = None;
    }

    /// Marks one proven sample consumed, monotonically for its
    /// session: the counted identity advances to it and the
    /// per-session watermark rises to its `sample_seq`. A
    /// sample at or below the watermark is already consumed and
    /// moves nothing back -- consumption is never un-done by an
    /// absence, a streak expiry or an over-threshold tick
    /// (only a focus swap/reset/new reduction entry, which
    /// retire the whole prospective record, start marking
    /// again from the new spell's entry sample).
    fn consume_sample(&mut self, key: &SampleKey) {
        if let Some((session, watermark)) = &self.consumed_watermark
            && session == &key.session
            && key.seq < *watermark
        {
            return;
        }
        self.recovery_sample = Some(key.clone());
        match &mut self.consumed_watermark {
            Some((session, watermark)) if *session == key.session => {
                *watermark = (*watermark).max(key.seq);
            }
            slot => *slot = Some((key.session.clone(), key.seq)),
        }
    }

    /// Whether this proven sample was already consumed (the
    /// counted identity itself, or anything at/below the
    /// session watermark) and therefore can never count as a
    /// fresh recovery credit again in this spell.
    fn sample_consumed(&self, p: &ProvenAuSample) -> bool {
        Some(&p.sample_key()) == self.recovery_sample.as_ref()
            || matches!(
                &self.consumed_watermark,
                Some((session, watermark))
                    if *session == p.identity.session && p.sample_seq <= *watermark
            )
    }

    /// Invalidates every piece of per-sample testimony while
    /// KEEPING the recorded high reference (its cost per second
    /// is the prospective yardstick for the same visual focus):
    /// recovery streak, same-layer baseline and the reference's
    /// entry-sample identity die at once. The consumed-sample
    /// marking (`recovery_sample` + watermark) deliberately
    /// SURVIVES: consumption is monotonic per session/focus, so
    /// a proof already counted in the dead/absent spell can
    /// never be re-credited when the focus returns; a new
    /// session's samples carry a new session identity (and a
    /// restarted counter judged against its own watermark).
    /// Called the moment the focus owner's session ends -- even
    /// if no publish happens during the absence -- so a reconnect
    /// can never inherit a streak earned on the dead session's
    /// samples, replay a baseline measured under its costs, or
    /// mistake its restarted sample counter / repeated raw RTP
    /// ticks for fresh evidence. Recovery must be re-earned with
    /// proven samples of the new session.
    pub(crate) fn invalidate_sample_testimony(&mut self) {
        self.recovery_streak = 0;
        self.low_baseline = None;
        // recovery_sample / consumed_watermark intentionally kept:
        // consumed proofs stay consumed across the absence.
        self.recovery_credit_at = None;
        if let Some(reference) = &mut self.focus_ref {
            reference.entry_sample = None;
        }
    }

    /// Session-cycle invalidation scoped to the reduced focus:
    /// only a reference belonging to `owner` loses its sample
    /// testimony when that owner's session ends (another owner's
    /// session cycle cannot touch a focus it does not own).
    pub(crate) fn invalidate_sample_testimony_for_owner(&mut self, owner: &str) {
        if self
            .focus_ref
            .as_ref()
            .is_some_and(|r| r.key.starts_with(owner))
        {
            self.invalidate_sample_testimony();
        }
    }

    /// Drops the prospective record of a focus whose owner retired
    /// for good (a session removal of the same connection keeps
    /// it, so a reconnecting watch reclaims its focus together
    /// with the reference its recovery will be judged against).
    pub(crate) fn clear_focus_prospective_for_owner(&mut self, owner: &str) {
        if self
            .focus_ref
            .as_ref()
            .is_some_and(|r| r.key.starts_with(owner))
        {
            self.clear_focus_prospective();
            self.recovery_streak = 0;
        }
    }

    fn plan(&self, tracks: &[TrackCost], total: f64, prospective_total: f64) -> DecodePlan {
        let paused_keys = match self.level {
            DecodeLevel::Normal => Vec::new(),
            _ => tracks
                .iter()
                .filter(|t| !t.is_focus)
                .map(|t| t.key.clone())
                .collect(),
        };
        DecodePlan {
            level: self.level,
            paused_keys,
            reduce_focus: self.level == DecodeLevel::FocusReduced,
            total_ms_per_sec: total,
            prospective_total_ms_per_sec: prospective_total,
            focus_key: None,
            focus_epoch: 0,
            plan_seq: 0,
        }
    }

    /// Plan for the 9.1 ladder: step 1 keeps every thumbnail decoding
    /// (screen thumbnails' existing low layer is the 360p30 reduction),
    /// step 2 pauses only thumbnail webcams, step 3 additionally lowers
    /// the focused track to its low (360p30 screen) layer.
    fn plan_modo_leve(&self, tracks: &[TrackCost], total: f64, step: ModoLeveStep) -> DecodePlan {
        let paused_keys = match step {
            ModoLeveStep::Normal | ModoLeveStep::Thumbnails360 => Vec::new(),
            ModoLeveStep::ThumbnailsWebcamsPaused | ModoLeveStep::FocusReduced => tracks
                .iter()
                .filter(|t| !t.is_focus && t.key.ends_with("webcam"))
                .map(|t| t.key.clone())
                .collect(),
        };
        DecodePlan {
            level: step.level(),
            paused_keys,
            reduce_focus: step == ModoLeveStep::FocusReduced,
            total_ms_per_sec: total,
            prospective_total_ms_per_sec: total,
            focus_key: None,
            focus_epoch: 0,
            plan_seq: 0,
        }
    }

    fn evaluate_modo_leve(&mut self, tracks: &[TrackCost], at: Instant) -> DecodePlan {
        let total: f64 = tracks.iter().map(Self::cost_of).sum();
        if self.manual_override {
            self.modo_leve_step = ModoLeveStep::Normal;
            self.level = DecodeLevel::Normal;
            self.recovery_streak = 0;
            return self.plan_modo_leve(tracks, total, ModoLeveStep::Normal);
        }
        if total > self.budget_ms_per_sec {
            self.recovery_streak = 0;
            self.modo_leve_step = self.modo_leve_step.down();
            self.level = self.modo_leve_step.level();
            return self.plan_modo_leve(tracks, total, self.modo_leve_step);
        }
        if total <= self.budget_ms_per_sec * DECODE_RECOVERY_FRACTION {
            self.recovery_streak = self
                .recovery_streak
                .saturating_add(1)
                .min(DECODE_RECOVERY_EVALUATIONS);
            let interval_ok = self
                .last_rise_at
                .is_none_or(|last| at.saturating_duration_since(last) >= DECODE_RISE_MIN_INTERVAL);
            if self.recovery_streak >= DECODE_RECOVERY_EVALUATIONS && interval_ok {
                if let Some(up) = self.modo_leve_step.up() {
                    self.modo_leve_step = up;
                    self.level = up.level();
                    self.recovery_streak = 0;
                    self.last_rise_at = Some(at);
                } else {
                    self.recovery_streak = 0;
                }
            }
        } else {
            self.recovery_streak = 0;
        }
        self.plan_modo_leve(tracks, total, self.modo_leve_step)
    }

    fn cost_of(t: &TrackCost) -> f64 {
        (t.decode_ms.max(0.0) * t.fps.max(0.0)).min(f64::MAX / 2.0)
    }

    /// Aggregate of the (single) focused entry: its key, measured
    /// cost, per-frame cost and proven sample. With no focus entry
    /// the cost is 0 and the proven sample is `None`; multiple
    /// focus entries (never in production) only keep a proven
    /// sample when they all carry the identical one.
    fn focus_agg(tracks: &[TrackCost]) -> FocusAgg {
        let mut agg = FocusAgg::default();
        for t in tracks.iter().filter(|t| t.is_focus) {
            if agg.key.is_none() {
                agg.key = Some(t.key.clone());
                agg.proven = t.proven.clone();
            } else if agg.proven != t.proven {
                agg.proven = None;
            }
            agg.cost += Self::cost_of(t);
            agg.decode_ms += t.decode_ms.max(0.0);
        }
        agg
    }

    /// The high reference recorded at reduction entry: at LEAST
    /// the measured cost that triggered the reduction (the
    /// entry's own `focus.cost`), and at least a proven high
    /// snapshot's own stable cost-per-second (snapshot cost x
    /// snapshot fps -- the same AU measured both) when that is
    /// higher. A cheap proven high from earlier can therefore
    /// never lower the yardstick below the hot entry that
    /// actually forced the reduction (a stale 120 ms/s proof
    /// followed by a 720 ms/s entry records 720, not 120), and
    /// the same applies on a hot focus swap, which records its
    /// reference through this same entry point. A proven high
    /// whose fps is invalid/unstable contributes nothing. Any
    /// other entry (proven low, or no proof at all) bills the
    /// entry's measured cost, exactly as before, so entering
    /// over a low or unproven sample cannot wedge the level.
    /// The entry sample identity (when proven) is what the later
    /// baseline must differ from.
    fn entry_reference(focus: &FocusAgg) -> Option<FocusHighRef> {
        let key = focus.key.clone()?;
        let entry_cost_per_sec = match &focus.proven {
            Some(p) if p.layer == crate::media::encoder::Layer::High => {
                match p.stable_cost_per_sec() {
                    Some(proven_cost) => focus.cost.max(proven_cost),
                    None => focus.cost,
                }
            }
            _ => focus.cost,
        };
        Some(FocusHighRef {
            key,
            entry_cost_per_sec,
            entry_sample: focus.proven.as_ref().map(|p| p.sample_key()),
        })
    }

    /// What the focus would cost if the high layer were restored
    /// now, under the recorded reference, bound to the explicit
    /// focus `explicit_key`: a proven high sample bills at that
    /// snapshot's own STABLE cost-per-second; a proven low sample
    /// bills at the reference scaled by its proven
    /// cost-per-second improvement against the same-layer
    /// baseline (clamped to the reference -- scaled from the
    /// baseline onward, never crediting the entry-to-baseline
    /// transition itself, and equally applicable when the
    /// reduction was entered over a low sample, so a low entry
    /// cannot wedge the level); anything else -- no proof, a
    /// baseline from another session, or a sample/baseline whose
    /// fps is invalid or not yet stable -- bills at the full
    /// reference. The layer cadence therefore always comes from
    /// comparable evidence: each snapshot's cost-per-second
    /// uses its OWN stable fps, so a 30 -> 60 fps change inside
    /// the same layer (same resolution, no size reset) is billed
    /// at the new cadence instead of silently keeping the old
    /// layer's cheaper one, and scaling compares whole
    /// per-second costs (a halved per-frame cost at double the
    /// fps is the same load, no improvement). When either side
    /// has no stable fps the fallback is the full reference --
    /// conservative, never an underestimate that could credit a
    /// restore. A bound focus temporarily absent from the
    /// entries still bills at the full reference (its
    /// hypothetical restore cost), never at zero. Without a
    /// reference bound to this focus the measured cost is the
    /// only estimate available.
    fn prospective_focus_cost(&self, focus: &FocusAgg, explicit_key: Option<&str>) -> f64 {
        let Some(reference) = &self.focus_ref else {
            return focus.cost;
        };
        if explicit_key != Some(reference.key.as_str()) {
            return focus.cost;
        }
        if focus.key.as_deref() != Some(reference.key.as_str()) {
            return reference.entry_cost_per_sec;
        }
        match &focus.proven {
            Some(p) => self.projected_focus_cost(
                reference,
                p.layer,
                p.stable_cost_per_sec(),
                &p.identity.session,
            ),
            _ => reference.entry_cost_per_sec,
        }
    }

    /// The one comparable projection from a per-second focus cost
    /// to the prospective high cost, shared by the PROVEN
    /// snapshot evidence (`prospective_focus_cost`) and by the
    /// CURRENT latest load (`current_focus_prospective_cost`):
    /// a high-layer cost bills at itself; a low-layer cost bills
    /// at the reference scaled by its improvement against the
    /// same-session same-layer baseline (clamped to the
    /// reference); anything not honestly billable (no stable
    /// cadence, no comparable baseline) bills at the full
    /// reference. Reusing this exact projection for the current
    /// load is what keeps a frozen cheap proof from masking a
    /// regression: the latest per-frame cost is run through the
    /// same yardstick the proof was scaled with.
    fn projected_focus_cost(
        &self,
        reference: &FocusHighRef,
        layer: crate::media::encoder::Layer,
        cost_per_sec: Option<f64>,
        session: &std::sync::Arc<str>,
    ) -> f64 {
        match layer {
            crate::media::encoder::Layer::High => {
                cost_per_sec.unwrap_or(reference.entry_cost_per_sec)
            }
            crate::media::encoder::Layer::Low => match (&self.low_baseline, cost_per_sec) {
                (Some(baseline), Some(cost)) if baseline.identity.session == *session => {
                    match baseline.stable_cost_per_sec() {
                        Some(base_cost) if base_cost > 0.0 => {
                            reference.entry_cost_per_sec * (cost / base_cost).min(1.0)
                        }
                        _ => reference.entry_cost_per_sec,
                    }
                }
                _ => reference.entry_cost_per_sec,
            },
        }
    }

    /// What the focus would cost on restore if the CURRENT
    /// latest per-frame cost (`focus.decode_ms`, which may
    /// already have regressed past the frozen proven snapshot)
    /// were the evidence: the same comparable projection as
    /// [`prospective_focus_cost`](Self::prospective_focus_cost),
    /// billed at the proven snapshot's own cadence. `None` when
    /// there is no reference/proof/stable cadence to project
    /// with -- the prospective total's own fallback (full
    /// reference) then governs the streak reset instead.
    fn current_focus_prospective_cost(&self, focus: &FocusAgg) -> Option<f64> {
        let reference = self.focus_ref.as_ref()?;
        let p = focus.proven.as_ref()?;
        p.stable_cost_per_sec()?;
        let current = (p.fps.max(0.0) * focus.decode_ms.max(0.0)).min(f64::MAX / 2.0);
        Some(self.projected_focus_cost(reference, p.layer, Some(current), &p.identity.session))
    }

    fn prospective_total(&self, total: f64, focus: &FocusAgg, explicit_key: Option<&str>) -> f64 {
        (total - focus.cost + self.prospective_focus_cost(focus, explicit_key)).max(0.0)
    }

    /// The current level's plan over `tracks` WITHOUT advancing
    /// recovery or degradation (a peek for stale publishers that
    /// must be ignored without driving the ladder).
    pub(crate) fn current_plan(&self, tracks: &[TrackCost]) -> DecodePlan {
        let total: f64 = tracks.iter().map(Self::cost_of).sum();
        if self.modo_leve {
            let step = if self.manual_override {
                ModoLeveStep::Normal
            } else {
                self.modo_leve_step
            };
            return self.plan_modo_leve(tracks, total, step);
        }
        let focus = Self::focus_agg(tracks);
        let explicit_key: Option<&str> = match (&focus.key, self.bound_focus_known) {
            (Some(key), _) => Some(key),
            (None, true) => self.bound_focus_key.as_deref(),
            (None, false) => None,
        };
        // A peek must not resurrect a reference the bound focus
        // has swapped away from: when a focus entry is present it
        // IS the derived explicit key, so a stale reference for
        // another key bills measured costs here.
        let prospective = self.prospective_total(total, &focus, explicit_key);
        self.plan(tracks, total, prospective)
    }

    /// One evaluation over the current per-track costs. Upgrades are
    /// immediate (over budget sheds this pass); downgrades need
    /// [`DECODE_RECOVERY_EVALUATIONS`] consecutive evaluations under
    /// [`DECODE_RECOVERY_FRACTION`] of the budget and step up one
    /// rung at a time. The focused track is shed last: thumbnails
    /// pause whenever the SUM busts the budget, and the focus drops
    /// only when the focus track alone busts it -- a healthy focus
    /// is never reduced for thumbnail load alone.
    ///
    /// While `FocusReduced`, recovery is judged on the
    /// PROSPECTIVE total (see [`DecodePlan::prospective_total_ms_per_sec`]),
    /// never on the measured low-layer total: the level cannot be
    /// left merely because the reduced focus fits (the sum may
    /// still bust the budget through the thumbnails), nor because
    /// the low layer sits under 60% -- under a stationary load the
    /// prospective stays at the recorded high reference and the
    /// level holds indefinitely, with exactly one downgrade. It
    /// steps up only after the prospective total stays under the
    /// recovery fraction for [`DECODE_RECOVERY_EVALUATIONS`]
    /// evaluations carrying FRESH PROVEN focus samples (a sample
    /// identity not counted before: session + decoder counter +
    /// raw RTP ticks of the actually decoded AU), which requires
    /// either genuinely proven high samples or a sustained
    /// per-frame improvement under the same low layer against
    /// its baseline. Unproven samples never count.
    #[cfg_attr(not(test), allow(dead_code))] // direct-tracker tests drive this seam
    pub(crate) fn evaluate(&mut self, tracks: &[TrackCost]) -> DecodePlan {
        self.evaluate_inner(tracks, None, Instant::now())
    }

    /// [`evaluate`](Self::evaluate) at an explicit evaluation
    /// instant: the FocusReduced recovery-credit freshness
    /// window ([`DECODE_RECOVERY_CREDIT_MAX_GAP`]) is measured
    /// between these instants. Production publishes pass the
    /// wall clock (`evaluate`/the shared budget); tests drive
    /// deterministic publish times through here.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn evaluate_at(&mut self, tracks: &[TrackCost], at: Instant) -> DecodePlan {
        self.evaluate_inner(tracks, None, at)
    }

    /// [`DecodeBudgetTracker::evaluate`] bound to the shared
    /// budget's explicit visual focus: `Some(key)` is the room's
    /// protected track (kept across a session removal, so a
    /// temporary absence of its entry retains -- but never
    /// advances -- the recorded reference), `None` is an
    /// explicitly unclaimed focus. A key different from the
    /// previously bound one is a swap: the old reference and
    /// recovery credit retire and the new focus is decided by
    /// its current costs in this same evaluation.
    pub(crate) fn evaluate_with_explicit_focus(
        &mut self,
        tracks: &[TrackCost],
        explicit_key: Option<&str>,
        at: Instant,
    ) -> DecodePlan {
        self.evaluate_inner(tracks, Some(explicit_key), at)
    }

    fn evaluate_inner(
        &mut self,
        tracks: &[TrackCost],
        explicit_override: Option<Option<&str>>,
        at: Instant,
    ) -> DecodePlan {
        if self.modo_leve {
            return self.evaluate_modo_leve(tracks, at);
        }
        let total: f64 = tracks.iter().map(Self::cost_of).sum();
        let focus = Self::focus_agg(tracks);
        // The explicit focus for this evaluation: authoritative
        // from the shared budget when given, else derived from a
        // present focus entry, else the previously bound key (a
        // tracks snapshot without the focus entry is a temporary
        // absence, not a swap to nobody).
        let explicit_key: Option<String> = match explicit_override {
            Some(key) => key.map(str::to_string),
            None => match &focus.key {
                Some(key) => Some(key.clone()),
                None if self.bound_focus_known => self.bound_focus_key.clone(),
                None => None,
            },
        };
        if self.bound_focus_known && explicit_key != self.bound_focus_key {
            // Focus swap: previous-focus testimony (reference,
            // baseline, counted sample, streak) retires here;
            // the reduction below re-decides the new focus.
            self.recovery_streak = 0;
            self.clear_focus_prospective();
        }
        self.bound_focus_key = explicit_key.clone();
        self.bound_focus_known = true;
        if self.level == DecodeLevel::FocusReduced {
            let ref_matches = self
                .focus_ref
                .as_ref()
                .is_some_and(|reference| explicit_key.as_deref() == Some(reference.key.as_str()));
            if self.focus_ref.is_some() && !ref_matches {
                self.clear_focus_prospective();
            }
            if self.focus_ref.is_none() {
                // No reference bound to the current focus (a swap
                // just retired the previous one, or it was
                // cleared when its owner retired): decide THIS
                // focus by its current measured cost. A hot new
                // focus gains its own reference at its current
                // cost; one that fits alone is not reduced, even
                // when the room total still busts the budget
                // through the thumbnails. With no focus entry to
                // judge, the level steps down one rung and the
                // next evaluations re-decide from measured costs.
                self.recovery_streak = 0;
                self.recovery_sample = None;
                self.consumed_watermark = None;
                self.recovery_credit_at = None;
                let present_matches =
                    explicit_key.is_some() && focus.key.as_deref() == explicit_key.as_deref();
                if present_matches && focus.cost > self.budget_ms_per_sec {
                    self.focus_ref = Self::entry_reference(&focus);
                    self.low_baseline = None;
                    // The entry sample is testimony for the
                    // reference, never a recovery sample: consumed
                    // from this spell's start, watermark included.
                    if let Some(entry) =
                        self.focus_ref.as_ref().and_then(|r| r.entry_sample.clone())
                    {
                        self.consume_sample(&entry);
                    }
                } else {
                    self.level = DecodeLevel::ThumbnailsPaused;
                }
                let prospective = self.prospective_total(total, &focus, explicit_key.as_deref());
                return self.plan(tracks, total, prospective);
            }
            let focus_present =
                explicit_key.is_some() && focus.key.as_deref() == explicit_key.as_deref();
            if !focus_present {
                // Temporary absence of the bound focus (its
                // session was removed, another owner publishes):
                // the reference survives because the visual key
                // did not change, but frame/session testimony
                // does not -- streak and the same-layer baseline
                // reset (the consumed-sample marking survives
                // monotonically, so a frozen proof from before
                // the absence can never count on return), so a
                // reconnect must re-earn recovery with fresh
                // samples. Nothing here can count toward recovery.
                self.invalidate_sample_testimony();
                let prospective = self.prospective_total(total, &focus, explicit_key.as_deref());
                return self.plan(tracks, total, prospective);
            }
            // Freshness window: a streak credit not renewed by
            // a fresh sample within the gap expires before this
            // evaluation is judged, so a stale proof carried
            // across a long hot spell (republished unchanged
            // while the latest cost regressed) cannot join the
            // next fresh sample as its second sustained credit.
            // The counted sample identity is kept: that stale
            // sample must not become \"fresh\" again merely by
            // being republished after the gap.
            if self.recovery_streak > 0
                && self.recovery_credit_at.is_some_and(|last| {
                    at.saturating_duration_since(last) > DECODE_RECOVERY_CREDIT_MAX_GAP
                })
            {
                self.recovery_streak = 0;
                self.recovery_credit_at = None;
            }
            // A baseline recorded under a dead session (the
            // session cycle normally invalidates it at removal;
            // this guards a missed cycle): a proven sample from
            // a different session can never be scaled against it.
            let baseline_session_changed = matches!(
                (&self.low_baseline, &focus.proven),
                (Some(baseline), Some(p)) if baseline.identity.session != p.identity.session
            );
            if baseline_session_changed {
                self.invalidate_sample_testimony();
            }
            // Establish the same-layer baseline once, from the
            // first PROVEN low sample decoded AFTER the reduction
            // was entered (its full sample identity differs from
            // the entry sample's) whose cost-per-second is
            // honestly billable: a valid, STABLE fps is required,
            // because an unstable first low sample (its fps
            // still the high layer's cadence, or no fps at all)
            // would make every later ratio incomparable. Samples
            // from the entry pass, the decoder transition still
            // in flight, every unproven cheap sample and every
            // unstable-fps sample count for nothing -- a later
            // stable low sample establishes the baseline instead
            // -- and the baseline itself yields scale 1. This
            // holds whatever layer the reduction was entered
            // over, so entering over a low sample is judged
            // against a genuinely comparable low baseline.
            if self.low_baseline.is_none()
                && let Some(proven) = &focus.proven
                && proven.layer == crate::media::encoder::Layer::Low
                && proven.stable_cost_per_sec().is_some()
                && !self.sample_consumed(proven)
            {
                self.consume_sample(&proven.sample_key());
                self.low_baseline = Some(proven.clone());
            }
            if baseline_session_changed && let Some(proven) = &focus.proven {
                // A new session may set its baseline immediately, but it earns
                // recovery credit only on subsequent samples.
                self.consume_sample(&proven.sample_key());
            }
            let prospective = self.prospective_total(total, &focus, explicit_key.as_deref());
            // Sustained means fresh PROVEN evidence: re-publishing
            // the same decoded sample (interleaved publishes from
            // other owners included) never advances the streak,
            // and an unproven sample never credits an improvement
            // at all -- it resets the streak like an over-budget
            // pass, even when the reference itself sits under the
            // recovery fraction.
            let fresh_proven = match &focus.proven {
                Some(p) if p.sample_seq > 0 && p.stable_cost_per_sec().is_some() => {
                    !self.sample_consumed(p)
                }
                _ => false,
            };
            // Current-load pressure between proofs (R5 gap, R6
            // projection): the prospective total above bills the
            // focus at the PROVEN snapshot, so a stale cheap proof
            // still being republished can keep the prospective
            // cheap while the LATEST decoded cost
            // (`focus.decode_ms`) has already regressed -- and a
            // fresh cheap proof landing inside the freshness gap
            // would then join the old credit through that hot
            // tick. The honest current load runs the latest
            // per-frame cost through the SAME comparable
            // projection (`current_focus_prospective_cost`): at
            // the proven snapshot's OWN stable fps (the window
            // fps inside `focus.cost` may still carry the
            // previous cadence), then scaled against the
            // same-layer baseline exactly as the proof was --
            // so a frozen 2 ms proof (prospective 200 against a
            // 180 ms/s baseline and a 600 reference) whose
            // current cost is back at the baseline charge
            // (6-9 ms at 30 fps: raw 180-270, projected
            // 600-900) invalidates the streak, with the
            // thumbnail load (`total - focus.cost`) included.
            // When that current prospective sits above the
            // recovery fraction, the sustained sequence is
            // invalidated here -- streak and credit instant die,
            // and the proven sample carried by this tick is
            // consumed, so republishing it later cannot count
            // as fresh. A benign republish of the counted sample
            // (latest cost still the proven one, current
            // prospective at or under the fraction) neither
            // counts (not fresh, above) nor invalidates: the
            // streak survives until it expires.
            let current_pressure =
                self.current_focus_prospective_cost(&focus)
                    .is_some_and(|current_focus| {
                        (total - focus.cost + current_focus).max(0.0)
                            > self.budget_ms_per_sec * DECODE_RECOVERY_FRACTION
                    });
            if current_pressure {
                self.recovery_streak = 0;
                self.recovery_credit_at = None;
                if let Some(p) = &focus.proven {
                    let key = p.sample_key();
                    self.consume_sample(&key);
                }
            } else if prospective <= self.budget_ms_per_sec * DECODE_RECOVERY_FRACTION
                && fresh_proven
            {
                self.recovery_streak = self.recovery_streak.saturating_add(1);
                self.recovery_credit_at = Some(at);
                if let Some(p) = &focus.proven {
                    let key = p.sample_key();
                    self.consume_sample(&key);
                }
                if self.recovery_streak >= DECODE_RECOVERY_EVALUATIONS {
                    self.recovery_streak = 0;
                    self.level = DecodeLevel::ThumbnailsPaused;
                    self.clear_focus_prospective();
                }
            } else if focus.proven.is_none()
                || prospective > self.budget_ms_per_sec * DECODE_RECOVERY_FRACTION
            {
                // Over-threshold or unproven tick: the streak
                // dies, but the presented proven sample stays
                // CONSUMED (never un-marked, above): when the
                // load later eases (e.g. a thumbnail pressure
                // tick falls back under the fraction) the same
                // frozen proof cannot count as fresh again.
                // With no proof this tick, the previously
                // consumed marking is likewise kept.
                self.recovery_streak = 0;
                if let Some(p) = &focus.proven {
                    let key = p.sample_key();
                    self.consume_sample(&key);
                }
                self.recovery_credit_at = None;
            }
            return self.plan(tracks, total, prospective);
        }
        let prospective = self.prospective_total(total, &focus, explicit_key.as_deref());
        if total > self.budget_ms_per_sec {
            self.recovery_streak = 0;
            self.recovery_sample = None;
            self.consumed_watermark = None;
            self.recovery_credit_at = None;
            if focus.cost > self.budget_ms_per_sec {
                self.level = DecodeLevel::FocusReduced;
                // Record the per-focus prospective reference at
                // entry (thumbnails first is preserved above: a
                // focus that fits alone never reaches this rung).
                self.focus_ref = Self::entry_reference(&focus);
                self.low_baseline = None;
                // The entry sample is testimony for the
                // reference, never the first recovery sample:
                // consumed from this spell's start.
                if let Some(entry) = self.focus_ref.as_ref().and_then(|r| r.entry_sample.clone()) {
                    self.consume_sample(&entry);
                }
            } else {
                self.level = DecodeLevel::ThumbnailsPaused;
                self.clear_focus_prospective();
            }
            return self.plan(tracks, total, prospective);
        }
        // At or under budget (and not reduced, so prospective is
        // the measured total): count recovery toward Normal.
        if prospective <= self.budget_ms_per_sec * DECODE_RECOVERY_FRACTION {
            self.recovery_streak = self.recovery_streak.saturating_add(1);
        } else {
            self.recovery_streak = 0;
        }
        if self.recovery_streak >= DECODE_RECOVERY_EVALUATIONS {
            self.recovery_streak = 0;
            self.level = DecodeLevel::Normal;
        }
        self.plan(tracks, total, prospective)
    }
}

/// Room-wide aggregate decode budget (R1): ONE budget per room
/// viewing, summing every track of every origin the viewer has
/// open — not one budget per origin. Each watch publishes its own
/// tracks under an owner prefix (`"w<id>:"`, track keys carry it);
/// every publish re-evaluates the shared tracker over the latest
/// entry of every owner, so the plan always reflects the whole
/// room: thumbnails of every origin shed before the single
/// explicitly focused pair, and the focus drops only when that
/// focused track alone busts the budget.
///
/// The protected track is an EXPLICIT room selection
/// (`set_focus_key`: the UI's visually focused origin/track),
/// stored here and applied to every entry under the same lock as
/// the evaluation — never derived from the per-track `is_focus`
/// a publisher sends nor from the desired sender layer. That
/// matters twice over: (a) the budget's last-resort layer
/// reduction lowers the focused track's desired layer, after
/// which a desired-derived protection would vanish and the
/// visually focused pair could be paused as a thumbnail; and
/// (b) between two origins' periodic publishes a stale
/// per-origin `is_focus` could expose two protected tracks (or
/// none) across a focus swap — here the swap rewrites every
/// entry's protection atomically, in both publish orders. Each
/// plan is stamped with the focus key/epoch it was computed at
/// so a caller can refuse to apply an obsolete plan's pauses.
///
/// Accounts are session-scoped: a watch session publishes only
/// under the token `begin_owner_session` issued it.
/// `remove_owner_session` (session end) drops that session's
/// entries but keeps the explicit focus (the same watch may
/// reconnect and reclaim it); `retire_owner` (watch dropped:
/// closed, replaced on reconnect, session over for good) drops
/// everything of the owner AND clears its focus claim. A late
/// publish from a retired/ended session is ignored wholesale —
/// it cannot resurrect entries nor advance the tracker — while
/// a fresh session of the same owner publishes under its new
/// token. When the last owner is retired for good, the tracker
/// resets so the next room viewing starts clean at `Normal`
/// with no stale recovery credit; a mere session removal (the
/// same watch reconnecting, with the visual focus key
/// unchanged) keeps the tracker, reference included, even
/// while the registry is momentarily empty. A standalone watch
/// is the degenerate case:
/// its entries are the whole registry, and the ladder behaves
/// exactly like the per-watch tracker did.
///
/// Paused tracks decode nothing, so their real periodic entries
/// report `fps = 0`: for a key the last plan paused, the budget
/// substitutes an fps only when it is COMPARABLE to the entry
/// being billed -- the proven snapshot's own fps when there is
/// one, else the retained fps recorded under the same proven
/// layer and session (an fps inherited from another layer or a
/// dead session is never billed). That keeps the cost the track
/// would impose if resumed from zeroing the room total and
/// manufacturing recovery credit -- under the same load the
/// level then stays put (no pause/resume flap), and recovery
/// still steps up when the measured costs genuinely fall. On the
/// 9.1 modo_leve ladder paused thumbnail webcams are instead left
/// at `fps = 0`, so their retained cost never counts toward the
/// active sum that decides the focus reduction.
///
/// The same anti-fabrication applies to a reduced focus (R2):
/// the tracker records a per-focus prospective reference at
/// reduction entry and judges recovery on the prospective total
/// (see [`DecodeBudgetTracker::evaluate`]), so the cheap
/// low-layer samples — however far under the budget they sit —
/// cannot by themselves rearm a restore under a stationary
/// load. Removing a session or retiring an owner (focused or
/// not) bumps the plan sequence, invalidating any plan still in
/// transit without a republish; a session removal keeps the
/// explicit focus and its prospective record, so the same
/// connection reconnecting reclaims both.
pub(crate) struct SharedDecodeBudget {
    state: Mutex<SharedDecodeBudgetState>,
}

/// Retained fps for the paused-track substitution, tagged with
/// the proven layer/session it was recorded under so it can only
/// ever be billed to an entry proven to be the same (see the
/// substitution rule in `publish`).
struct RetainedFps {
    fps: f64,
    layer: Option<crate::media::encoder::Layer>,
    session: std::sync::Arc<str>,
}

impl RetainedFps {
    fn of(track: &TrackCost) -> Self {
        let (layer, session) = match &track.proven {
            Some(p) => (Some(p.layer), p.identity.session.clone()),
            None => (None, std::sync::Arc::from("")),
        };
        Self {
            fps: track.fps,
            layer,
            session,
        }
    }

    fn compatible_with(&self, track: &TrackCost) -> bool {
        let (layer, session) = match &track.proven {
            Some(p) => (Some(p.layer), p.identity.session.clone()),
            None => (None, std::sync::Arc::from("")),
        };
        self.layer == layer && self.session == session
    }
}

struct SharedDecodeBudgetState {
    tracker: DecodeBudgetTracker,
    entries: std::collections::BTreeMap<String, TrackCost>,
    /// The single explicitly protected track key (room visual
    /// focus), independent of any desired sender layer.
    focus_key: Option<String>,
    /// Bumped on every focus swap (including retire-clearing).
    focus_epoch: u64,
    /// Active publish token per owner (absent = retired/ended:
    /// its publishes are ignored).
    sessions: std::collections::BTreeMap<String, u64>,
    /// Last session token issued per owner (monotonic, so a new
    /// session never collides with a retired token).
    owner_gens: std::collections::BTreeMap<String, u64>,
    /// Last positive fps reported per track key (retained-fps
    /// substitution for paused tracks, see type docs).
    last_fps: std::collections::BTreeMap<String, RetainedFps>,
    /// Paused keys of the last evaluated plan.
    paused_keys: Vec<String>,
    /// Accepted-evaluation counter stamped into every plan.
    plan_seq: u64,
    /// Owners retired for good (watch dropped): a late
    /// `begin_owner_session` from their dying thread must never
    /// reactivate the account (token `0` is never issued).
    retired: std::collections::BTreeSet<String>,
}

impl Default for SharedDecodeBudget {
    fn default() -> Self {
        Self::new(DECODE_BUDGET_DEFAULT_MS_PER_SEC)
    }
}

impl SharedDecodeBudget {
    pub(crate) fn new(budget_ms_per_sec: f64) -> Self {
        Self {
            state: Mutex::new(SharedDecodeBudgetState {
                tracker: DecodeBudgetTracker::new(budget_ms_per_sec),
                entries: std::collections::BTreeMap::new(),
                focus_key: None,
                focus_epoch: 0,
                sessions: std::collections::BTreeMap::new(),
                owner_gens: std::collections::BTreeMap::new(),
                last_fps: std::collections::BTreeMap::new(),
                paused_keys: Vec::new(),
                plan_seq: 0,
                retired: std::collections::BTreeSet::new(),
            }),
        }
    }

    /// Turns on the 9.1 summed-budget ladder (screen thumbnails 360p30,
    /// thumbnail webcams paused, focused track's low layer) for this room
    /// viewing session. Idempotent so every watch sync can call it.
    pub(crate) fn enable_modo_leve_ladder(&self) {
        self.state.lock().unwrap().tracker.enable_modo_leve();
    }

    pub(crate) fn engage_manual_override(&self) {
        self.state.lock().unwrap().tracker.engage_manual_override();
    }

    pub(crate) fn clear_manual_override(&self) {
        self.state.lock().unwrap().tracker.clear_manual_override();
    }

    pub(crate) fn manual_override_active(&self) -> bool {
        self.state.lock().unwrap().tracker.manual_override_active()
    }

    pub(crate) fn modo_leve_step(&self) -> ModoLeveStep {
        self.state.lock().unwrap().tracker.modo_leve_step()
    }

    /// Opens a publish session for `owner` and returns its token.
    /// Only publishes carrying the current token are accepted.
    pub(crate) fn begin_owner_session(&self, owner: &str) -> u64 {
        let mut state = self.state.lock().unwrap();
        if state.retired.contains(owner) {
            // Watch already dropped (stop + retire raced ahead of
            // this begin): never reactivate its account.
            return 0;
        }
        let token_gen = state.owner_gens.get(owner).copied().unwrap_or(0) + 1;
        state.owner_gens.insert(owner.to_string(), token_gen);
        if state.sessions.contains_key(owner) {
            // A live session replaced without its removal ever
            // landing: the old session's entries, retained fps
            // and sample testimony die with it right here (the
            // recorded reference for the same visual focus is
            // kept), so the new session's first publish can
            // never bill or credit anything from its predecessor.
            state.tracker.invalidate_sample_testimony_for_owner(owner);
            Self::drop_owner_entries(&mut state, owner, false);
        }
        state.sessions.insert(owner.to_string(), token_gen);
        token_gen
    }

    /// Atomically swaps the room's explicit protected track:
    /// every stored entry's protection is rewritten under the
    /// budget lock, so the next evaluation — whichever origin
    /// publishes first after the swap — sees exactly this one
    /// protected key and no other. Idempotent for the same key.
    pub(crate) fn set_focus_key(&self, key: Option<String>) {
        let mut state = self.state.lock().unwrap();
        if state.focus_key == key {
            return;
        }
        state.focus_key = key;
        state.focus_epoch = state.focus_epoch.saturating_add(1);
        Self::sync_entry_focus(&mut state);
        let bound = state.focus_key.clone();
        state.tracker.note_explicit_focus(bound.as_deref());
    }

    /// Swaps the explicit focus (epoch bump when it changes) and
    /// runs `apply` under the SAME lock, so a plan being applied
    /// concurrently either lands entirely before the swap or is
    /// rejected as stale after it — never in between. Lock order:
    /// budget first, then whatever `apply` locks (the watch's
    /// focus state); `apply` must not call back into the budget.
    pub(crate) fn swap_focus<F>(&self, key: Option<String>, apply: F)
    where
        F: FnOnce(),
    {
        let mut state = self.state.lock().unwrap();
        if state.focus_key != key {
            state.focus_key = key;
            state.focus_epoch = state.focus_epoch.saturating_add(1);
            Self::sync_entry_focus(&mut state);
            let bound = state.focus_key.clone();
            state.tracker.note_explicit_focus(bound.as_deref());
        }
        apply();
    }

    /// Runs `apply` under the budget lock only when `plan` is
    /// still the current one: the owner's session token is the
    /// active one and the plan's seq/epoch/key all match the
    /// registry. A plan from an older evaluation (same focus or
    /// not) or from before a focus swap is rejected whole.
    pub(crate) fn apply_plan<F>(
        &self,
        owner: &str,
        session: u64,
        plan: &DecodePlan,
        apply: F,
    ) -> bool
    where
        F: FnOnce(),
    {
        let mut state = self.state.lock().unwrap();
        if state.sessions.get(owner) != Some(&session)
            || state.plan_seq != plan.plan_seq
            || state.focus_epoch != plan.focus_epoch
            || state.focus_key != plan.focus_key
        {
            return false;
        }
        // Applying the pause immediately zeroes the paused entries' billed
        // cost so an interleaved publish from another origin (the focused
        // watch publishing before the paused track reports fps 0) no longer
        // sums stale paused webcam cost against the budget. Only the
        // applying owner's own entries are zeroed: another owner's paused
        // track keeps billing until that owner applies its slice of the
        // plan, so a focused publish cannot fabricate recovery credit.
        if state.tracker.modo_leve {
            for key in &plan.paused_keys {
                if key.starts_with(owner)
                    && let Some(entry) = state.entries.get_mut(key)
                {
                    entry.fps = 0.0;
                }
            }
        }
        apply();
        true
    }

    pub(crate) fn focus_key(&self) -> Option<String> {
        self.state.lock().unwrap().focus_key.clone()
    }

    #[cfg(test)]
    pub(crate) fn focus_epoch(&self) -> u64 {
        self.state.lock().unwrap().focus_epoch
    }

    fn sync_entry_focus(state: &mut SharedDecodeBudgetState) {
        let focus = state.focus_key.clone();
        for entry in state.entries.values_mut() {
            entry.is_focus = focus.as_deref() == Some(entry.key.as_str());
        }
    }

    fn stamp(plan: &mut DecodePlan, state: &SharedDecodeBudgetState) {
        plan.focus_key = state.focus_key.clone();
        plan.focus_epoch = state.focus_epoch;
        plan.plan_seq = state.plan_seq;
    }

    /// Replaces `owner`'s entries with `tracks` (keys must carry the
    /// owner prefix) and evaluates the room total. The explicit
    /// focus key overrides every entry's `is_focus` under this
    /// lock. A publish whose `session` is not the owner's active
    /// token (ended/retired connection) is ignored: no entry is
    /// stored and the tracker is not advanced; the returned plan
    /// merely peeks at the current registry. Re-publishing the
    /// same costs returns the same plan, so callers can re-apply
    /// the paused set on every pass without flapping.
    pub(crate) fn publish(&self, owner: &str, session: u64, tracks: Vec<TrackCost>) -> DecodePlan {
        self.publish_at(owner, session, tracks, Instant::now())
    }

    /// [`publish`](Self::publish) at an explicit evaluation instant:
    /// tests drive the 5 s minimum interval between recovery rises
    /// deterministically through here.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn publish_at(
        &self,
        owner: &str,
        session: u64,
        tracks: Vec<TrackCost>,
        at: Instant,
    ) -> DecodePlan {
        let mut state = self.state.lock().unwrap();
        if state.sessions.get(owner) != Some(&session) {
            let all: Vec<TrackCost> = state.entries.values().cloned().collect();
            let mut plan = state.tracker.current_plan(&all);
            Self::stamp(&mut plan, &state);
            return plan;
        }
        state.entries.retain(|key, _| !key.starts_with(owner));
        let prev_paused = state.paused_keys.clone();
        for mut track in tracks {
            if track.fps > 0.0 {
                state
                    .last_fps
                    .insert(track.key.clone(), RetainedFps::of(&track));
            } else if prev_paused.iter().any(|k| k == &track.key) && !state.tracker.modo_leve {
                // Paused last pass (legacy ladder): this track decoded
                // nothing, so fps 0 is the pause talking, not a load
                // drop. Bill it at a comparable fps only (see type
                // docs): its proven snapshot's own fps first, else the
                // retained fps recorded under the same proven
                // layer/session. On the 9.1 ladder paused webcams are
                // deliberately left at fps 0 so the active sum is what
                // decides whether the budget still busts and forces the
                // focus reduction.
                if let Some(p) = &track.proven
                    && p.fps > 0.0
                {
                    track.fps = p.fps;
                } else if let Some(retained) = state.last_fps.get(&track.key)
                    && retained.compatible_with(&track)
                {
                    track.fps = retained.fps;
                }
            }
            track.is_focus = state.focus_key.as_deref() == Some(track.key.as_str());
            state.entries.insert(track.key.clone(), track);
        }
        let present: Vec<String> = state
            .entries
            .keys()
            .filter(|key| key.starts_with(owner))
            .cloned()
            .collect();
        state
            .last_fps
            .retain(|key, _| !key.starts_with(owner) || present.iter().any(|k| k == key));
        let all: Vec<TrackCost> = state.entries.values().cloned().collect();
        let bound = state.focus_key.clone();
        let mut plan = state
            .tracker
            .evaluate_with_explicit_focus(&all, bound.as_deref(), at);
        state.plan_seq = state.plan_seq.saturating_add(1);
        Self::stamp(&mut plan, &state);
        state.paused_keys = plan.paused_keys.clone();
        plan
    }

    /// Ends one publish session (connection attempt over): its
    /// entries and retained-fps records leave, its token stops
    /// being accepted, and its sample testimony (baseline,
    /// streak) is invalidated at once -- even if nothing
    /// publishes during the absence; the consumed-sample
    /// marking survives monotonically per session. The explicit
    /// focus claim (and the recorded prospective reference
    /// cost) is KEPT — the same watch reconnecting opens a new
    /// session and reclaims the same visual focus without a UI
    /// round-trip, re-earning recovery from new-session samples.
    /// Removing a session
    /// bumps `plan_seq`, so a plan computed before the removal
    /// and still in transit is rejected by `apply_plan` at once,
    /// with no republish needed to supersede it. A call with a
    /// stale token (already retired) is a no-op and bumps nothing.
    pub(crate) fn remove_owner_session(&self, owner: &str, session: u64) {
        let mut state = self.state.lock().unwrap();
        if state.sessions.get(owner) != Some(&session) {
            return;
        }
        state.sessions.remove(owner);
        state.plan_seq = state.plan_seq.saturating_add(1);
        // The dead session's sample testimony dies NOW, even if
        // nobody publishes during the absence: baseline, streak
        // and the reference's entry identity are invalidated at
        // once (consumed-sample marking kept), while the
        // reference cost itself (and the explicit focus)
        // survives for the reconnect.
        state.tracker.invalidate_sample_testimony_for_owner(owner);
        // A session removal is a temporary absence, not a
        // departure: even when this was the registry's last
        // entry the tracker (level, bound focus and recorded
        // reference) is kept, so the same watch reconnecting
        // reclaims its reduction judgement instead of starting
        // from a fabricated Normal.
        Self::drop_owner_entries(&mut state, owner, false);
    }

    /// Retires `owner` for good (its watch was dropped: closed,
    /// replaced on reconnect, or the session ended for good):
    /// entries leave, the token is revoked so the old connection
    /// can never republish persistent entries, and the explicit
    /// focus claim is cleared (epoch bump) when it was this
    /// owner's. Retiring also bumps `plan_seq` -- for the focused
    /// AND for any non-focused owner -- so a plan still in transit
    /// from before the retirement is rejected by `apply_plan`
    /// immediately, without needing a republish to supersede it
    /// (the focused case additionally loses its epoch). A repeat
    /// retire of an already-retired owner that owns nothing bumps
    /// nothing. When the last owner leaves, the tracker resets.
    pub(crate) fn retire_owner(&self, owner: &str) {
        let mut state = self.state.lock().unwrap();
        let already_retired = state.retired.contains(owner);
        let had_session = state.sessions.contains_key(owner);
        let had_entries = state.entries.keys().any(|key| key.starts_with(owner));
        let had_focus = state
            .focus_key
            .as_deref()
            .is_some_and(|key| key.starts_with(owner));
        state.retired.insert(owner.to_string());
        state.sessions.remove(owner);
        state.tracker.clear_focus_prospective_for_owner(owner);
        Self::drop_owner_entries(&mut state, owner, true);
        if had_focus {
            state.focus_key = None;
            state.focus_epoch = state.focus_epoch.saturating_add(1);
            state.tracker.note_explicit_focus(None);
        }
        if !already_retired || had_session || had_entries || had_focus {
            state.plan_seq = state.plan_seq.saturating_add(1);
        }
    }

    fn drop_owner_entries(state: &mut SharedDecodeBudgetState, owner: &str, reset_if_empty: bool) {
        state.entries.retain(|key, _| !key.starts_with(owner));
        state.last_fps.retain(|key, _| !key.starts_with(owner));
        state.paused_keys.retain(|key| !key.starts_with(owner));
        if reset_if_empty && state.entries.is_empty() && state.sessions.is_empty() {
            state.tracker.reset();
            state.paused_keys.clear();
            state.last_fps.clear();
        }
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.state.lock().unwrap().entries.len()
    }
}

/// First-image and resume latencies for a watch: stamped only when a decoded
/// frame is delivered to the viewer slot, never on ICE or first packet.
pub(crate) struct FrameLatencyTracker {
    start: Option<Instant>,
    entry: Option<Duration>,
    resume_from: Option<Instant>,
    resume: Option<Duration>,
    delivered: bool,
}

impl FrameLatencyTracker {
    pub(crate) fn new() -> Self {
        Self {
            start: None,
            entry: None,
            resume_from: None,
            resume: None,
            delivered: false,
        }
    }

    pub(crate) fn started(&mut self, at: Instant) {
        self.start = Some(at);
    }

    pub(crate) fn frame_delivered(&mut self, at: Instant) {
        if !self.delivered {
            self.delivered = true;
            if let Some(start) = self.start {
                self.entry = Some(at.saturating_duration_since(start));
            }
        }
        if let Some(from) = self.resume_from.take() {
            self.resume = Some(at.saturating_duration_since(from));
        }
    }

    pub(crate) fn disconnected(&mut self, at: Instant) {
        if self.delivered && self.resume_from.is_none() {
            self.resume_from = Some(at);
        }
    }

    pub(crate) fn entry_latency(&self) -> Option<Duration> {
        self.entry
    }

    pub(crate) fn resume_latency(&self) -> Option<Duration> {
        self.resume
    }

    pub(crate) fn has_delivered(&self) -> bool {
        self.delivered
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[test]
    fn pct() {
        let mut v = vec![5.0, 1.0, 3.0, 2.0, 4.0];
        assert_eq!(super::percentile(&mut v, 0.5), 3.0);
        assert_eq!(super::percentile(&mut v, 0.99), 5.0);
        assert_eq!(super::percentile(&mut [], 0.5), 0.0);
    }

    #[test]
    fn duration_percentile_keeps_sub_millisecond_resolution() {
        let samples: Vec<Duration> = (1..=100u64).map(Duration::from_micros).collect();
        assert_eq!(
            super::percentile_duration(&samples, 0.5),
            Duration::from_micros(50)
        );
        assert_eq!(
            super::percentile_duration(&samples, 0.95),
            Duration::from_micros(95)
        );
        assert_eq!(
            super::percentile_duration(&samples, 1.0),
            Duration::from_micros(100)
        );
        // A flat 250 µs stream must not read as 0 ms at any percentile.
        let flat = vec![Duration::from_micros(250); 8];
        assert_eq!(
            super::percentile_duration(&flat, 0.95),
            Duration::from_micros(250)
        );
        assert!(super::percentile_duration(&flat, 0.95) > Duration::ZERO);
        assert_eq!(super::percentile_duration(&[], 0.95), Duration::ZERO);
    }

    #[test]
    fn sample_with_budget_carries_admission_budget_and_accounted() {
        // Orçamento de admissão (70% do upload) e kbps contabilizados
        // viajam no snapshot; o `sample` sem hub fica em zero.
        let mut sampler = super::Sampler::new(None).unwrap();
        let stats = super::Stats::default();
        let snap = sampler.sample_with_budget(&stats, 0, 2, 9_000, 11_500, 11_500);
        assert_eq!(snap.upload_budget_kbps, 11_500);
        assert_eq!(snap.accounted_kbps, 11_500);
        assert_eq!(snap.target_kbps, 9_000);
        let plain = sampler.sample(&stats, 0, 0, 2_500);
        assert_eq!(plain.upload_budget_kbps, 0);
        assert_eq!(plain.accounted_kbps, 0);
    }

    // R1-6: escrita REAL em arquivo CSV -- cabeçalho e linha com as
    // 13 colunas na ordem declarada, incluindo as novas
    // `upload_budget_kbps`/`accounted_kbps` e o `target_kbps`
    // efetivamente aplicado (que o loop de controle publica).
    #[test]
    fn csv_file_written_with_budget_columns_and_applied_target() {
        let unique = format!(
            "instscreen-stats-csv-test-{}-{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let path = std::env::temp_dir().join(unique);
        let stats = super::Stats::default();
        {
            let mut sampler = super::Sampler::new(path.to_str()).unwrap();
            let snap = sampler.sample_with_budget(&stats, 3, 2, 7_000, 7_000, 9_500);
            assert_eq!(snap.target_kbps, 7_000);
        }
        let content = std::fs::read_to_string(&path).expect("csv escrito");
        let _ = std::fs::remove_file(&path);
        let mut lines = content.lines();
        let header: Vec<&str> = lines.next().expect("cabeçalho").split(',').collect();
        assert_eq!(
            header,
            vec![
                "t_s",
                "fps_captured",
                "fps_encoded",
                "dropped_total",
                "encode_ms_p50",
                "encode_ms_p99",
                "kbps",
                "target_kbps",
                "cpu_pct",
                "ram_mb",
                "peers",
                "upload_budget_kbps",
                "accounted_kbps"
            ],
            "cabeçalho CSV completo e ordenado"
        );
        let row: Vec<&str> = lines.next().expect("linha de dados").split(',').collect();
        assert_eq!(row.len(), header.len(), "linha casa o cabeçalho: {row:?}");
        assert_eq!(row[3], "3", "dropped_total");
        assert_eq!(row[7], "7000", "target_kbps aplicado");
        assert_eq!(row[10], "2", "peers");
        assert_eq!(row[11], "7000", "upload_budget_kbps");
        assert_eq!(row[12], "9500", "accounted_kbps");
        assert!(lines.next().is_none(), "uma única linha de dados");
    }

    // ---- Foco: clique -> primeiro quadro em alta (etapa 3, 2.2) ----
    // Classificação final vem do sender no caminho de envio;
    // conclusão exige ack nomeando a identidade do AU alto + quadro
    // decodificado com a MESMA identidade, em qualquer ordem de
    // chegada. Foco sucessivo invalida ack e candidatos antigos.

    fn au(key: &'static str, rtp_ticks: i64) -> super::AuIdentity {
        super::AuIdentity {
            session: "sessao0001".into(),
            key,
            rtp_ticks,
        }
    }

    #[test]
    fn focus_latency_immediate_bucket_and_low_frames_never_complete() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tr = super::FocusLatencyTracker::new();
        tr.begin(1, "tela", at(0));
        assert_eq!(tr.pending_wait("tela"), Some(None));
        assert!(tr.accepts_classified(1, "tela"));
        // ACK adiantado (SCTP ultrapassa o RTP): nomeia o AU alto
        // de ticks 9000, ainda não decodificado. A baixa já
        // enfileirada decodifica DEPOIS do ack (ticks 4500) e não
        // pode completar a troca -- identidade diferente.
        assert_eq!(
            tr.note_delivered(1, "tela", au("tela", 9_000)),
            None,
            "sem classificação final nem quadro alto ainda"
        );
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 4_500)), at(300)),
            None,
            "baixa já enfileirada nunca completa, mesmo pós-ack"
        );
        assert_eq!(
            tr.note_classified(1, "tela", super::FocusWait::Immediate),
            None,
            "falta o quadro alto decodificado"
        );
        assert_eq!(
            tr.pending_wait("tela"),
            Some(Some(super::FocusWait::Immediate))
        );
        // Outra faixa decodificada não completa a troca desta.
        assert_eq!(
            tr.on_decoded_frame("webcam", Some(au("webcam", 9_000)), at(500)),
            None
        );
        // O AU alto nomeado decodifica em 800 ms: instante real de
        // saída, não o da chegada tardia/adiantada do ACK.
        let rec = tr
            .on_decoded_frame("tela", Some(au("tela", 9_000)), at(800))
            .expect("completa");
        assert_eq!(rec.latency, Duration::from_millis(800));
        assert!(rec.latency < Duration::from_secs(1), "meta <1 s (2.3)");
        assert_eq!(rec.wait, Some(super::FocusWait::Immediate));
        assert_eq!(rec.rtp_ticks, 9_000);
        assert_eq!(tr.last_immediate(), Some(Duration::from_millis(800)));
        assert_eq!(tr.last_limited(), None);
        // Quadro seguinte não re-completa a mesma troca.
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 10_500)), at(900)),
            None
        );
    }

    #[test]
    fn focus_high_decoded_before_ack_completes_at_decoded_instant() {
        // RTP alto chega antes do ACK: o quadro decodifica em
        // 300 ms, o ACK só desembarca em 900 ms. A latência é a do
        // quadro (300 ms), não a da chegada tardia do ACK.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tr = super::FocusLatencyTracker::new();
        tr.begin(1, "tela", at(0));
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 9_000)), at(300)),
            None,
            "sem ack/classificação o candidato só fica retido"
        );
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 4_500)), at(350)),
            None,
            "baixa tardia também não completa"
        );
        assert_eq!(
            tr.note_classified(1, "tela", super::FocusWait::Immediate),
            None,
            "ainda falta o ack de entrega"
        );
        let rec = tr
            .note_delivered(1, "tela", au("tela", 9_000))
            .expect("ack completa com o candidato retido");
        assert_eq!(
            rec.latency,
            Duration::from_millis(300),
            "instante real de saída do quadro, não do ACK aos 900 ms"
        );
        assert_eq!(tr.last_immediate(), Some(Duration::from_millis(300)));
    }

    #[test]
    fn focus_latency_limited_bucket_is_recorded_separately() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tr = super::FocusLatencyTracker::new();
        tr.begin(7, "webcam", at(1_000));
        assert_eq!(
            tr.note_classified(7, "webcam", super::FocusWait::Limited),
            None
        );
        assert_eq!(tr.note_delivered(7, "webcam", au("webcam", 20_000)), None);
        let rec = tr
            .on_decoded_frame("webcam", Some(au("webcam", 20_000)), at(2_600))
            .expect("completa");
        assert_eq!(rec.latency, Duration::from_millis(1_600));
        assert_eq!(tr.last_limited(), Some(Duration::from_millis(1_600)));
        assert_eq!(
            tr.last_immediate(),
            None,
            "espera de limitador não contamina o bucket imediato"
        );
    }

    #[test]
    fn focus_duplicate_rtp_timestamp_from_layer_switch_matches_latest_au() {
        // Origem sem a guarda de timestamp: baixa e alta do mesmo
        // quadro capturado chegam com o MESMO timestamp cru (9000).
        // As duas decodificam antes do ack; o ack nomeia 9000 e a
        // medida é a da alta (a mais recente), nunca a da baixa
        // retida primeiro.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tr = super::FocusLatencyTracker::new();
        tr.begin(1, "tela", at(0));
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 9_000)), at(300)),
            None,
            "baixa com o timestamp repetido decodifica primeiro"
        );
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 9_000)), at(800)),
            None,
            "alta com o mesmo timestamp decodifica depois, sem ack ainda"
        );
        assert_eq!(
            tr.note_classified(1, "tela", super::FocusWait::Immediate),
            None
        );
        let rec = tr
            .note_delivered(1, "tela", au("tela", 9_000))
            .expect("ack completa com o AU mais recente daquele timestamp");
        assert_eq!(
            rec.latency,
            Duration::from_millis(800),
            "alta aos 800 ms, não a baixa aos 300 ms"
        );
        assert_eq!(rec.rtp_ticks, 9_000);
        assert_eq!(tr.last_immediate(), Some(Duration::from_millis(800)));
    }

    #[test]
    fn focus_rtp_wrap_keeps_recent_frames_distinct() {
        // Histórico recente através do wrap de 32 bits: o AU em
        // u32::MAX e o primeiro pós-wrap (1499) são candidatos
        // distintos; o ack pós-wrap casa só com o dele, no
        // instante decodificado dele.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tr = super::FocusLatencyTracker::new();
        tr.begin(3, "tela", at(0));
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 4_294_967_295)), at(100)),
            None
        );
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 1_499)), at(200)),
            None
        );
        assert_eq!(
            tr.note_delivered(3, "tela", au("tela", 1_499)),
            None,
            "sem classificação ainda"
        );
        let rec = tr
            .note_classified(3, "tela", super::FocusWait::Limited)
            .expect("só o pós-wrap completa");
        assert_eq!(rec.latency, Duration::from_millis(200));
        assert_eq!(rec.rtp_ticks, 1_499);
        assert_eq!(tr.last_limited(), Some(Duration::from_millis(200)));
        assert_eq!(tr.last_immediate(), None);
    }

    #[test]
    fn focus_successive_clicks_never_attribute_stale_generation() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tr = super::FocusLatencyTracker::new();
        tr.begin(1, "tela", at(0));
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 9_000)), at(50)),
            None
        );
        // Segundo clique supersede: ack/quadro da geração 1 não valem
        // nem como candidatos da geração 2.
        tr.begin(2, "webcam", at(100));
        assert_eq!(
            tr.note_delivered(1, "tela", au("tela", 9_000)),
            None,
            "geração antiga ignorada"
        );
        assert_eq!(
            tr.note_classified(1, "tela", super::FocusWait::Limited),
            None
        );
        assert!(!tr.accepts_classified(1, "tela"));
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 9_000)), at(200)),
            None,
            "quadro antigo não é candidato da webcam/gen 2"
        );
        assert_eq!(
            tr.on_decoded_frame("webcam", Some(au("webcam", 30_000)), at(200)),
            None,
            "sem ack da gen 2"
        );
        assert_eq!(
            tr.note_classified(2, "webcam", super::FocusWait::Limited),
            None
        );
        let rec = tr
            .note_delivered(2, "webcam", au("webcam", 30_000))
            .expect("gen 2 completa com o candidato retido");
        assert_eq!(rec.generation, 2);
        assert_eq!(rec.latency, Duration::from_millis(100));
        assert_eq!(tr.last_limited(), Some(Duration::from_millis(100)));
        assert_eq!(tr.last_immediate(), None, "gen 1 nunca completou");
    }

    #[test]
    fn focus_successive_click_same_track_old_au_never_matches_new_ack() {
        // Mesmo track, clique sucessivo: o AU alto antigo (ticks
        // 9000) decodifica depois do novo clique, mas o ACK da
        // gen 2 nomeia o AU novo (ticks 12000) -- só ele completa.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tr = super::FocusLatencyTracker::new();
        tr.begin(1, "tela", at(0));
        tr.begin(2, "tela", at(200));
        assert_eq!(tr.note_delivered(2, "tela", au("tela", 12_000)), None);
        assert_eq!(
            tr.note_classified(2, "tela", super::FocusWait::Immediate),
            None
        );
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 9_000)), at(250)),
            None,
            "AU da geração antiga não casa com o ack novo"
        );
        let rec = tr
            .on_decoded_frame("tela", Some(au("tela", 12_000)), at(600))
            .expect("AU novo completa a gen 2");
        assert_eq!(rec.generation, 2);
        assert_eq!(rec.latency, Duration::from_millis(400));
        assert_eq!(rec.rtp_ticks, 12_000);
    }

    #[test]
    fn focus_tracker_cancel_pending_never_completes() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut tr = super::FocusLatencyTracker::new();
        tr.begin(1, "tela", at(0));
        tr.note_classified(1, "tela", super::FocusWait::Immediate);
        tr.note_delivered(1, "tela", au("tela", 9_000));
        // O orçamento de decode reduziu o foco: a troca pendente é
        // abandonada e o quadro seguinte não completa nada.
        tr.cancel_pending();
        assert_eq!(tr.pending_wait("tela"), None);
        assert_eq!(
            tr.on_decoded_frame("tela", Some(au("tela", 9_000)), at(10)),
            None
        );
        assert_eq!(tr.last_immediate(), None);
    }

    // ---- Orçamento agregado de decode (etapa 3, 2.2) ----

    fn cost(key: &str, focus: bool, ms: f64, fps: f64) -> super::TrackCost {
        super::TrackCost {
            key: key.into(),
            is_focus: focus,
            decode_ms: ms,
            fps,
            proven: None,
        }
    }

    /// A proven sample on the default test session: raw RTP ticks
    /// derive from `sample_seq`, so re-publishing the same seq is
    /// the same sample (same identity) and a fresh seq is a fresh
    /// AU -- exactly the production identity discipline.
    fn layered_cost(
        key: &str,
        focus: bool,
        ms: f64,
        fps: f64,
        observed_layer: Option<crate::media::encoder::Layer>,
        sample_seq: u64,
    ) -> super::TrackCost {
        layered_cost_in(
            key,
            focus,
            ms,
            fps,
            observed_layer,
            sample_seq,
            "sessao-teste",
            1_500,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn layered_cost_in(
        key: &str,
        focus: bool,
        ms: f64,
        fps: f64,
        observed_layer: Option<crate::media::encoder::Layer>,
        sample_seq: u64,
        session: &str,
        rtp_step: i64,
    ) -> super::TrackCost {
        let track_key: &'static str = if key.ends_with("webcam") {
            "webcam"
        } else {
            "tela"
        };
        super::TrackCost {
            key: key.into(),
            is_focus: focus,
            decode_ms: ms,
            fps,
            proven: observed_layer.map(|layer| super::ProvenAuSample {
                identity: super::AuIdentity {
                    session: session.into(),
                    key: track_key,
                    rtp_ticks: (sample_seq as i64).saturating_mul(rtp_step),
                },
                layer,
                decode_ms: ms,
                fps,
                fps_stable: fps > 0.0,
                sample_seq,
            }),
        }
    }

    /// `layered_cost` with explicit fps stability on the proven
    /// sample (R5): the track-level measured cost/fps stay as
    /// given, only the proven snapshot's stability flag varies
    /// (first frame / just-switched cadence).
    #[allow(clippy::too_many_arguments)]
    fn layered_fps_stable(
        key: &str,
        focus: bool,
        ms: f64,
        fps: f64,
        fps_stable: bool,
        observed_layer: Option<crate::media::encoder::Layer>,
        sample_seq: u64,
    ) -> super::TrackCost {
        let mut track = layered_cost(key, focus, ms, fps, observed_layer, sample_seq);
        if let Some(p) = &mut track.proven {
            p.fps_stable = fps_stable;
        }
        track
    }

    #[test]
    fn decode_budget_under_budget_stays_normal() {
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let tracks = vec![
            cost("tela", true, 4.0, 60.0),
            cost("webcam", false, 2.0, 30.0),
        ];
        let plan = b.evaluate(&tracks); // 240 + 60 = 300 <= 500
        assert_eq!(plan.level, super::DecodeLevel::Normal);
        assert!(plan.paused_keys.is_empty());
        assert!(!plan.reduce_focus);
    }

    #[test]
    fn decode_budget_sheds_thumbnails_before_focus() {
        let mut b = super::DecodeBudgetTracker::new(500.0);
        // Foco 240 ms/s sozinho cabe; soma com miniaturas estoura.
        let tracks = vec![
            cost("tela", true, 4.0, 60.0),
            cost("webcam-a", false, 6.0, 30.0),
            cost("tela-b", false, 6.0, 30.0),
        ];
        let plan = b.evaluate(&tracks); // 240+180+180=600 > 500
        assert_eq!(plan.level, super::DecodeLevel::ThumbnailsPaused);
        assert_eq!(plan.paused_keys, vec!["webcam-a", "tela-b"]);
        assert!(
            !plan.paused_keys.contains(&"tela".to_string()),
            "foco nunca pausa primeiro"
        );
        assert!(!plan.reduce_focus, "foco só reduz como último recurso");
    }

    #[test]
    fn decode_budget_reduces_focus_only_when_focus_alone_busts() {
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let tracks = vec![
            cost("tela", true, 15.0, 60.0),
            cost("webcam", false, 1.0, 30.0),
        ];
        let plan = b.evaluate(&tracks); // foco sozinho: 900 > 500
        assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
        assert!(plan.reduce_focus);
        assert_eq!(
            plan.paused_keys,
            vec!["webcam"],
            "miniaturas seguem pausadas junto"
        );
    }

    #[test]
    fn decode_budget_recovers_one_rung_at_a_time_without_flapping() {
        use crate::media::encoder::Layer;
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 15.0, 60.0, Some(Layer::High), 1)]; // 900
        assert_eq!(b.evaluate(&hot).level, super::DecodeLevel::FocusReduced);
        // Camada baixa estacionária (4 ms/quadro): a média medida é
        // 240 ms/s, mas é a baseline da MESMA camada — o custo
        // prospectivo segue na referência alta (900) e nada sobe,
        // por mais avaliações que se repitam.
        for seq in 2..5 {
            let low = vec![layered_cost("tela", true, 4.0, 60.0, Some(Layer::Low), seq)];
            assert_eq!(
                b.evaluate(&low).level,
                super::DecodeLevel::FocusReduced,
                "baixa estacionária não rearma restore (seq {seq})"
            );
        }
        // Melhora sustentada sob a mesma baixa: 1 ms/quadro é 1/4
        // da baseline, logo o prospectivo cai para 225 <= 300.
        // A 1ª amostra fresca conta 1; repetir a MESMA `sample_seq`
        // não conta de novo; a próxima fresca sobe um degrau.
        let improved =
            |seq: u64| vec![layered_cost("tela", true, 1.0, 60.0, Some(Layer::Low), seq)];
        assert_eq!(
            b.evaluate(&improved(5)).level,
            super::DecodeLevel::FocusReduced,
            "1ª amostra fresca melhorada"
        );
        assert_eq!(
            b.evaluate(&improved(5)).level,
            super::DecodeLevel::FocusReduced,
            "mesma amostra republlicada não fabrica sustentação"
        );
        assert_eq!(
            b.evaluate(&improved(6)).level,
            super::DecodeLevel::ThumbnailsPaused,
            "sobe 1 degrau"
        );
        // Restaurada a alta (225 medidos, como projetado), o degrau
        // seguinte re-ganha o crédito do zero.
        let high = vec![layered_cost("tela", true, 3.75, 60.0, Some(Layer::High), 7)];
        assert_eq!(
            b.evaluate(&high).level,
            super::DecodeLevel::ThumbnailsPaused,
            "precisa re-ganhar"
        );
        assert_eq!(b.evaluate(&high).level, super::DecodeLevel::Normal);
    }

    #[test]
    fn decode_budget_no_samples_never_sheds() {
        let mut b = super::DecodeBudgetTracker::default();
        let tracks = vec![
            cost("tela", true, 0.0, 60.0),
            cost("webcam", false, 0.0, 30.0),
        ];
        let plan = b.evaluate(&tracks);
        assert_eq!(plan.level, super::DecodeLevel::Normal);
        assert_eq!(plan.total_ms_per_sec, 0.0);
    }

    #[test]
    fn modo_leve_ladder_degrades_screen_thumbnails_then_webcams_then_focus() {
        use super::{DecodeLevel, ModoLeveStep};
        let mut b = super::DecodeBudgetTracker::new_modo_leve(500.0);
        // Foco 240 cabe sozinho; a soma com as miniaturas estoura 500.
        let hot = vec![
            cost("w1:tela", true, 4.0, 60.0),    // 240
            cost("w2:tela", false, 3.0, 60.0),   // 180 (miniatura de tela)
            cost("w2:webcam", false, 6.0, 30.0), // 180 (webcam de miniatura)
        ];
        let first = b.evaluate(&hot);
        assert_eq!(b.modo_leve_step(), ModoLeveStep::Thumbnails360);
        assert_eq!(first.level, DecodeLevel::ThumbnailsPaused);
        assert!(
            first.paused_keys.is_empty(),
            "degrau 1 não pausa nem webcam"
        );
        assert!(!first.reduce_focus);

        let second = b.evaluate(&hot);
        assert_eq!(b.modo_leve_step(), ModoLeveStep::ThumbnailsWebcamsPaused);
        assert_eq!(
            second.paused_keys,
            vec!["w2:webcam"],
            "degrau 2 só pausa webcams"
        );
        assert!(!second.paused_keys.contains(&"w2:tela".to_string()));
        assert!(!second.reduce_focus);

        let third = b.evaluate(&hot);
        assert_eq!(b.modo_leve_step(), ModoLeveStep::FocusReduced);
        assert_eq!(third.level, DecodeLevel::FocusReduced);
        assert!(
            third.reduce_focus,
            "degrau 3 baixa o foco para a baixa 360p30"
        );
        assert_eq!(third.paused_keys, vec!["w2:webcam"]);
    }

    #[test]
    fn modo_leve_thumbnails360_matches_real_360p30_screen_layer() {
        use super::{DecodeLevel, ModoLeveStep};
        use crate::media::encoder::Layer;
        use crate::media::pipeline::Preset;
        let p = Preset::ALL
            .iter()
            .map(|(_, p)| *p)
            .find(|p| p.height == 1080 && p.fps == 60)
            .expect("1080p60");
        let low = p
            .layer_plan(1920, 1080)
            .into_iter()
            .find(|s| s.layer == Layer::Low)
            .expect("camada baixa de tela");
        assert_eq!(
            (low.width(), low.height(), low.fps()),
            (640, 360, 30),
            "o degrau Thumbnails360 tem de corresponder à baixa real"
        );
        let mut b = super::DecodeBudgetTracker::new_modo_leve(500.0);
        let hot = vec![
            cost("w1:tela", true, 4.0, 60.0),  // 240 cabe sozinho
            cost("w2:tela", false, 5.0, 60.0), // 300 -> soma 540 > 500
        ];
        let first = b.evaluate(&hot);
        assert_eq!(b.modo_leve_step(), ModoLeveStep::Thumbnails360);
        assert_eq!(first.level, DecodeLevel::ThumbnailsPaused);
        assert!(
            first.paused_keys.is_empty(),
            "degrau 1 mantém a miniatura de tela decodificando na baixa 360p30"
        );
        assert!(!first.reduce_focus);
        assert_eq!(ModoLeveStep::Thumbnails360.label(), "miniaturas em 360p30");
        assert_eq!(
            ModoLeveStep::FocusReduced.label(),
            "modo leve ativado · foco em 360p30"
        );
    }

    #[test]
    fn modo_leve_paused_webcam_cost_does_not_force_focus_reduction() {
        use super::{DecodeLevel, ModoLeveStep};
        let t0 = Instant::now();
        let budget = super::SharedDecodeBudget::default();
        budget.enable_modo_leve_ladder();
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        // 400 ms/s nas telas + 150 ms/s na webcam secundária = 550 > 500.
        budget.publish_at("w1:", sa, vec![room_cost("w1", "tela", true, 400.0)], t0);
        let first = budget.publish_at("w2:", sb, vec![room_cost("w2", "webcam", false, 150.0)], t0);
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        assert!(!first.reduce_focus);
        let second =
            budget.publish_at("w2:", sb, vec![room_cost("w2", "webcam", false, 150.0)], t0);
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
        assert_eq!(second.paused_keys, vec!["w2:webcam"]);

        // Webcam pausada não decodifica e publica fps 0: o custo retido
        // dela não pode entrar na soma que decide baixar o foco.
        let paused = super::TrackCost {
            key: "w2:webcam".to_string(),
            is_focus: false,
            decode_ms: 150.0 / 60.0,
            fps: 0.0,
            proven: None,
        };
        let third = budget.publish_at("w2:", sb, vec![paused], t0);
        assert!(
            (third.total_ms_per_sec - 400.0).abs() < 0.001,
            "só a carga ativa (400 ms/s) conta: {}",
            third.total_ms_per_sec
        );
        assert_eq!(third.level, DecodeLevel::ThumbnailsPaused);
        assert!(!third.reduce_focus, "webcam pausada não derruba o foco");
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
        assert_eq!(third.paused_keys, vec!["w2:webcam"]);
    }

    #[test]
    fn apply_plan_zeroes_paused_fps_only_for_the_applying_owner() {
        use super::ModoLeveStep;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let budget = super::SharedDecodeBudget::default();
        budget.enable_modo_leve_ladder();
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let focus_cost = || vec![room_cost("w1", "tela", true, 250.0)];
        let cam_cost = || vec![room_cost("w2", "webcam", false, 300.0)];

        // 250 ms/s no foco + 300 ms/s na webcam secundária = 550 > 500.
        budget.publish_at("w1:", s1, focus_cost(), at(0));
        let down = budget.publish_at("w2:", s2, cam_cost(), at(0));
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        assert!(down.paused_keys.is_empty());

        let paused = budget.publish_at("w1:", s1, focus_cost(), at(0));
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
        assert_eq!(paused.paused_keys, vec!["w2:webcam"]);

        // w1 aplica o plano e volta a publicar antes de w2 aplicar sua pausa:
        // a webcam de w2 continua sendo cobrada e o tracker não recupera,
        // nem depois da janela de recuperação.
        assert!(budget.apply_plan("w1:", s1, &paused, || {}));
        let after_a = budget.publish_at("w1:", s1, focus_cost(), at(1_000));
        assert!(
            (after_a.total_ms_per_sec - 550.0).abs() < 0.001,
            "o custo de w2:webcam segue contabilizado até w2 aplicar a pausa: {}",
            after_a.total_ms_per_sec
        );
        assert_ne!(
            budget.modo_leve_step(),
            ModoLeveStep::Thumbnails360,
            "w1 aplicar a pausa de w2 não pode dar crédito de recuperação"
        );
        assert!(budget.apply_plan("w1:", s1, &after_a, || {}));
        let after_b = budget.publish_at("w1:", s1, focus_cost(), at(7_000));
        assert!(
            (after_b.total_ms_per_sec - 550.0).abs() < 0.001,
            "o custo de w2:webcam permanece após a janela de recuperação: {}",
            after_b.total_ms_per_sec
        );
        assert_ne!(
            budget.modo_leve_step(),
            ModoLeveStep::Thumbnails360,
            "nem após a janela de recuperação o tracker sobe antes de w2 pausar"
        );
        assert!(budget.apply_plan("w1:", s1, &after_b, || {}));

        // Só quando w2 aplica a própria pausa o custo dela sai do orçamento.
        assert!(budget.apply_plan("w2:", s2, &after_b, || {}));
        let cool1 = budget.publish_at("w1:", s1, focus_cost(), at(8_000));
        assert!(
            (cool1.total_ms_per_sec - 250.0).abs() < 0.001,
            "o custo de w2:webcam some após w2 aplicar a pausa: {}",
            cool1.total_ms_per_sec
        );
        assert_ne!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        budget.publish_at("w1:", s1, focus_cost(), at(9_000));
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused,
            "1º degrau recuperado após w2 aplicar a pausa"
        );
        budget.publish_at("w1:", s1, focus_cost(), at(14_000));
        assert_ne!(
            budget.modo_leve_step(),
            ModoLeveStep::Thumbnails360,
            "2ª subida exige nova janela de 5 s"
        );
        let cool4 = budget.publish_at("w1:", s1, focus_cost(), at(20_000));
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::Thumbnails360,
            "recupera até Thumbnails360 depois de w2 aplicar a pausa"
        );
        assert!(cool4.paused_keys.is_empty());
    }

    #[test]
    fn modo_leve_manual_override_survives_last_owner_retire_until_cleared() {
        use super::{DecodeLevel, ModoLeveStep};
        let t0 = Instant::now();
        let budget = super::SharedDecodeBudget::default();
        budget.enable_modo_leve_ladder();
        let session = budget.begin_owner_session("w1:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        budget.engage_manual_override();
        let hot = vec![room_cost("w1", "tela", true, 600.0)];
        let under = budget.publish_at("w1:", session, hot.clone(), t0);
        assert_eq!(under.level, DecodeLevel::Normal);
        assert!(budget.manual_override_active());

        // Aposentar o último owner esvazia entries/sessions e chama
        // tracker.reset() via drop_owner_entries: o override precisa ficar.
        budget.retire_owner("w1:");
        assert_eq!(budget.entry_count(), 0);
        assert!(
            budget.manual_override_active(),
            "reset do último owner não pode limpar manual_override"
        );

        // Nova sessão quente continua protegida pelo override ativo.
        let next = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w2:tela".to_string()));
        let hot2 = vec![room_cost("w2", "tela", true, 600.0)];
        let still = budget.publish_at("w2:", next, hot2.clone(), t0);
        assert_eq!(still.level, DecodeLevel::Normal);
        assert!(!still.reduce_focus);
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Normal);

        // Só clear_manual_override (ao sair de Assistir) encerra o override.
        budget.clear_manual_override();
        assert!(!budget.manual_override_active());
        let back = budget.publish_at("w2:", next, hot2, t0);
        assert_eq!(back.level, DecodeLevel::ThumbnailsPaused);
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
    }

    #[test]
    fn modo_leve_recovery_needs_two_60pct_evals_and_five_seconds_between_rises() {
        use super::{DecodeLevel, ModoLeveStep};
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = super::DecodeBudgetTracker::new_modo_leve(500.0);
        let hot = vec![cost("w1:tela", true, 10.0, 60.0)]; // 600 > 500
        assert_eq!(
            b.evaluate_at(&hot, at(0)).level,
            DecodeLevel::ThumbnailsPaused
        );
        assert_eq!(
            b.evaluate_at(&hot, at(0)).level,
            DecodeLevel::ThumbnailsPaused
        );
        assert_eq!(b.evaluate_at(&hot, at(0)).level, DecodeLevel::FocusReduced);
        assert_eq!(b.modo_leve_step(), ModoLeveStep::FocusReduced);

        let cool = vec![cost("w1:tela", true, 200.0 / 60.0, 60.0)]; // 200 <= 60% de 500
        assert_eq!(
            b.evaluate_at(&cool, at(1_000)).level,
            DecodeLevel::FocusReduced,
            "1 avaliação em 60% não sobe"
        );
        assert_eq!(
            b.evaluate_at(&cool, at(2_000)).level,
            DecodeLevel::ThumbnailsPaused
        );
        assert_eq!(b.modo_leve_step(), ModoLeveStep::ThumbnailsWebcamsPaused);
        assert_eq!(
            b.evaluate_at(&cool, at(3_000)).level,
            DecodeLevel::ThumbnailsPaused,
            "1ª avaliação depois da subida não sobe"
        );
        assert_eq!(
            b.evaluate_at(&cool, at(4_000)).level,
            DecodeLevel::ThumbnailsPaused,
            "2 avaliações em 60% mas < 5 s desde a subida anterior não sobe"
        );
        assert_eq!(
            b.evaluate_at(&cool, at(8_000)).level,
            DecodeLevel::ThumbnailsPaused
        );
        assert_eq!(b.modo_leve_step(), ModoLeveStep::Thumbnails360);
        assert_eq!(
            b.evaluate_at(&cool, at(9_000)).level,
            DecodeLevel::ThumbnailsPaused,
            "1ª avaliação depois da 2ª subida não sobe"
        );
        assert_eq!(
            b.evaluate_at(&cool, at(10_000)).level,
            DecodeLevel::ThumbnailsPaused,
            "2 avaliações mas < 5 s desde a 2ª subida não sobe"
        );
        assert_eq!(b.evaluate_at(&cool, at(13_000)).level, DecodeLevel::Normal);
        assert_eq!(b.modo_leve_step(), ModoLeveStep::Normal);
    }

    #[test]
    fn modo_leve_manual_override_suspends_automatic_until_cleared_on_leave() {
        use super::{DecodeLevel, ModoLeveStep};
        let t0 = Instant::now();
        let budget = super::SharedDecodeBudget::default();
        budget.enable_modo_leve_ladder();
        let session = budget.begin_owner_session("w1:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let hot = vec![room_cost("w1", "tela", true, 600.0)];
        assert_eq!(
            budget.publish_at("w1:", session, hot.clone(), t0).level,
            DecodeLevel::ThumbnailsPaused
        );
        assert_eq!(
            budget.publish_at("w1:", session, hot.clone(), t0).level,
            DecodeLevel::ThumbnailsPaused
        );
        let last = budget.publish_at("w1:", session, hot.clone(), t0);
        assert_eq!(last.level, DecodeLevel::FocusReduced);
        assert!(last.reduce_focus);
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::FocusReduced);

        budget.engage_manual_override();
        assert!(budget.manual_override_active());
        for _ in 0..3 {
            let plan = budget.publish_at("w1:", session, hot.clone(), t0);
            assert_eq!(
                plan.level,
                DecodeLevel::Normal,
                "override suspende o automático"
            );
            assert!(plan.paused_keys.is_empty());
            assert!(!plan.reduce_focus);
        }
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Normal);

        // Sair de Assistir chama clear_manual_override antes de aposentar o
        // último watch; aí sim a próxima sessão volta a degradar.
        budget.clear_manual_override();
        assert!(!budget.manual_override_active());
        budget.retire_owner("w1:");
        assert!(!budget.manual_override_active());
        let next = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w2:tela".to_string()));
        let fresh = budget.publish_at("w2:", next, vec![room_cost("w2", "tela", true, 600.0)], t0);
        assert_eq!(fresh.level, DecodeLevel::ThumbnailsPaused);
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
    }

    // ---- Orçamento compartilhado da sala (R1): soma de todas as
    // origens, miniaturas antes do único foco efetivo, sem fallback
    // de foco para origem fora de foco, remoção/reconexão limpam. ----

    fn room_cost(owner: &str, track: &str, focus: bool, ms_per_sec: f64) -> super::TrackCost {
        // decode_ms x fps = a carga pedida (220 ms/s etc.).
        super::TrackCost {
            key: format!("{owner}:{track}"),
            is_focus: focus,
            decode_ms: ms_per_sec / 60.0,
            fps: 60.0,
            proven: None,
        }
    }

    #[test]
    fn room_budget_sums_all_origins_thumbnails_first_single_focus() {
        // Cargas 220+220+220+50+50 = 760 ms/s > 500, vindas de três
        // donos (origens): só degrada quando o dono da 3ª publica.
        let budget = super::SharedDecodeBudget::default();
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        let s3 = budget.begin_owner_session("w3:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let plan_a = budget.publish(
            "w1:",
            s1,
            vec![
                room_cost("w1", "tela", true, 220.0),
                room_cost("w1", "webcam", false, 50.0),
            ],
        );
        assert_eq!(plan_a.level, super::DecodeLevel::Normal, "270 cabe");
        assert_eq!(plan_a.focus_key.as_deref(), Some("w1:tela"));
        let plan_b = budget.publish("w2:", s2, vec![room_cost("w2", "tela", false, 220.0)]);
        assert_eq!(plan_b.level, super::DecodeLevel::Normal, "490 cabe");
        let plan = budget.publish(
            "w3:",
            s3,
            vec![
                room_cost("w3", "tela", false, 220.0),
                room_cost("w3", "webcam", false, 50.0),
            ],
        );
        assert!(
            (plan.total_ms_per_sec - 760.0).abs() < 0.001,
            "soma das cinco cargas: {}",
            plan.total_ms_per_sec
        );
        assert_eq!(plan.level, super::DecodeLevel::ThumbnailsPaused);
        assert!(
            !plan.reduce_focus,
            "foco sozinho (220) cabe: miniaturas primeiro"
        );
        assert_eq!(
            plan.paused_keys,
            vec!["w1:webcam", "w2:tela", "w3:tela", "w3:webcam"],
            "todas as miniaturas de todas as origens, nunca o par focado"
        );
        assert!(!plan.paused_keys.contains(&"w1:tela".to_string()));
        // Reaplicação idempotente: republicar o mesmo dono devolve o
        // mesmo plano (pausas reaplicadas sem flap).
        let again = budget.publish(
            "w3:",
            s3,
            vec![
                room_cost("w3", "tela", false, 220.0),
                room_cost("w3", "webcam", false, 50.0),
            ],
        );
        assert_eq!(again.level, plan.level);
        assert_eq!(again.paused_keys, plan.paused_keys);
        assert_eq!(budget.entry_count(), 5);
    }

    #[test]
    fn room_budget_out_of_focus_origin_screen_is_not_immune() {
        // Origem fora de foco não ganha foco por fallback: sem
        // seleção explícita da sala, a tela dela pausa como qualquer
        // miniatura e nada pede redução de foco — nem mesmo uma
        // faixa que se declare `is_focus` manualmente (o orçamento
        // ignora o flag do publicador e só honra a chave explícita).
        let budget = super::SharedDecodeBudget::default();
        let s9 = budget.begin_owner_session("w9:");
        let plan = budget.publish(
            "w9:",
            s9,
            vec![
                room_cost("w9", "tela", true, 300.0),
                room_cost("w9", "webcam", false, 300.0),
            ],
        );
        assert_eq!(plan.level, super::DecodeLevel::ThumbnailsPaused);
        assert!(!plan.reduce_focus);
        assert!(plan.paused_keys.contains(&"w9:tela".to_string()));
        assert!(plan.paused_keys.contains(&"w9:webcam".to_string()));
    }

    #[test]
    fn room_budget_remove_owner_recovers_and_last_owner_resets() {
        let budget = super::SharedDecodeBudget::default();
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        let s3 = budget.begin_owner_session("w3:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        budget.publish("w1:", s1, vec![room_cost("w1", "tela", true, 220.0)]);
        budget.publish(
            "w2:",
            s2,
            vec![
                room_cost("w2", "tela", false, 220.0),
                room_cost("w2", "webcam", false, 220.0),
            ],
        );
        let hot = budget.publish("w3:", s3, vec![room_cost("w3", "tela", false, 220.0)]);
        assert_eq!(hot.level, super::DecodeLevel::ThumbnailsPaused);
        // Fechar uma origem remove as contas dela; a recuperação
        // anda um degrau por avaliações confortáveis seguidas.
        budget.remove_owner_session("w2:", s2);
        assert_eq!(budget.entry_count(), 2);
        // Publicar de novo (a origem restante reavalia com a soma
        // nova: 440 > 60% de 500, sem crédito de recuperação).
        let mid = budget.publish("w1:", s1, vec![room_cost("w1", "tela", true, 220.0)]);
        assert_eq!(mid.level, super::DecodeLevel::ThumbnailsPaused);
        budget.remove_owner_session("w3:", s3);
        let cool1 = budget.publish("w1:", s1, vec![room_cost("w1", "tela", true, 220.0)]);
        assert_eq!(cool1.level, super::DecodeLevel::ThumbnailsPaused, "1ª ok");
        assert!(cool1.paused_keys.is_empty(), "só há o foco agora");
        let cool2 = budget.publish("w1:", s1, vec![room_cost("w1", "tela", true, 220.0)]);
        assert_eq!(cool2.level, super::DecodeLevel::Normal, "recuperou");
        assert!(cool2.paused_keys.is_empty());
        // Último dono sai: registro vazio zera o tracker — a próxima
        // sala não herda nível nem crédito de recuperação.
        let hot2_budget = super::SharedDecodeBudget::default();
        let h1 = hot2_budget.begin_owner_session("w1:");
        hot2_budget.set_focus_key(Some("w1:tela".to_string()));
        hot2_budget.publish("w1:", h1, vec![room_cost("w1", "tela", true, 900.0)]);
        let reduced = hot2_budget.publish("w1:", h1, vec![room_cost("w1", "tela", true, 900.0)]);
        assert_eq!(reduced.level, super::DecodeLevel::FocusReduced);
        hot2_budget.retire_owner("w1:");
        assert_eq!(hot2_budget.entry_count(), 0);
        let h2 = hot2_budget.begin_owner_session("w2:");
        let fresh = hot2_budget.publish("w2:", h2, vec![room_cost("w2", "tela", true, 100.0)]);
        assert_eq!(fresh.level, super::DecodeLevel::Normal);
    }

    #[test]
    fn room_budget_standalone_single_watch_ladder_unchanged() {
        // Uso standalone preservado: um único dono no registro e a
        // escada conhecida (normal -> miniaturas -> foco reduzido).
        let budget = super::SharedDecodeBudget::default();
        let s1 = budget.begin_owner_session("w1:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let normal = budget.publish(
            "w1:",
            s1,
            vec![
                room_cost("w1", "tela", true, 240.0),
                room_cost("w1", "webcam", false, 60.0),
            ],
        );
        assert_eq!(normal.level, super::DecodeLevel::Normal);
        let shed = budget.publish(
            "w1:",
            s1,
            vec![
                room_cost("w1", "tela", true, 240.0),
                room_cost("w1", "webcam", false, 360.0),
            ],
        );
        assert_eq!(shed.level, super::DecodeLevel::ThumbnailsPaused);
        assert_eq!(shed.paused_keys, vec!["w1:webcam"]);
        let reduced = budget.publish(
            "w1:",
            s1,
            vec![
                room_cost("w1", "tela", true, 900.0),
                room_cost("w1", "webcam", false, 60.0),
            ],
        );
        assert_eq!(reduced.level, super::DecodeLevel::FocusReduced);
        assert!(reduced.reduce_focus);
    }

    // ---- Regressão R1 (orquestrador): proteção vem da seleção
    // visual explícita da sala, não da camada desejada nem do
    // `is_focus` que cada origem publica. Todas as entradas abaixo
    // publicam `is_focus = false` de propósito. ----

    fn room_entry(key: &str, decode_ms: f64, fps: f64) -> super::TrackCost {
        super::TrackCost {
            key: key.to_string(),
            is_focus: false,
            decode_ms,
            fps,
            proven: None,
        }
    }

    #[test]
    fn explicit_focus_protection_survives_sender_layer_reduction() {
        // Foco visual sobre o orçamento: a tela focada sozinha
        // estoura (900 ms/s) e o plano reduz a camada dela (last
        // resort). Na publicação seguinte ela já chega como camada
        // baixa (custo menor, `is_focus` nenhum) — mas a seleção
        // explícita continua a mesma e ela NÃO vira miniatura
        // pausável, enquanto a miniatura quente da outra origem
        // segue pausada.
        let budget = super::SharedDecodeBudget::default();
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        budget.publish("w2:", sb, vec![room_entry("w2:tela", 8.0, 60.0)]); // 480
        let hot = budget.publish(
            "w1:",
            sa,
            vec![
                room_entry("w1:tela", 15.0, 60.0), // 900: foco sozinho estoura
                room_entry("w1:webcam", 1.0, 30.0),
            ],
        );
        assert_eq!(hot.level, super::DecodeLevel::FocusReduced);
        assert!(hot.reduce_focus);
        assert_eq!(hot.focus_key.as_deref(), Some("w1:tela"));
        assert!(
            !hot.paused_keys.contains(&"w1:tela".to_string()),
            "foco reduzido não é pausado"
        );
        // Camada baixa pedida e entregue: custo do foco cai para
        // 60 ms/s, mas a soma segue > 500 pelas miniaturas. O nível
        // NÃO sai de FocusReduced só porque o foco reduzido cabe:
        // a redução só sai quando o custo prospectivo da alta
        // (referência 900 + 480 + 30) cair de forma sustentada.
        let next = budget.publish(
            "w1:",
            sa,
            vec![
                room_entry("w1:tela", 2.0, 30.0), // camada baixa, sem flag
                room_entry("w1:webcam", 1.0, 30.0),
            ],
        );
        assert_eq!(next.level, super::DecodeLevel::FocusReduced);
        assert!(next.reduce_focus);
        assert!(
            !next.paused_keys.contains(&"w1:tela".to_string()),
            "a faixa visualmente focada continua protegida após o reduce"
        );
        assert!(next.paused_keys.contains(&"w2:tela".to_string()));
        assert_eq!(next.focus_key.as_deref(), Some("w1:tela"));
    }

    // ---- R2: custo prospectivo do foco reduzido ----
    // 600 (foco alto) + 100 (miniatura) estoura 500 só pelo foco:
    // um único downgrade para FocusReduced. A camada baixa medida
    // em seguida (450+100 ou 180+100) é estacionária: publicações
    // intercaladas dos dois donos por tempo suficiente nunca
    // restauram a alta, porque o prospectivo segue na referência
    // de 600 enquanto o medido cai.

    fn reduced_room_plans(
        low_decode_ms: f64,
        low_fps: f64,
        rounds: usize,
    ) -> Vec<super::DecodePlan> {
        use crate::media::encoder::Layer;
        let budget = super::SharedDecodeBudget::default();
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let thumb = |paused: bool| {
            layered_cost(
                "w2:tela",
                false,
                100.0 / 60.0,
                if paused { 0.0 } else { 60.0 },
                None,
                0,
            )
        };
        budget.publish("w2:", s2, vec![thumb(false)]);
        // Foco alto 600 sozinho estoura os 500: único downgrade.
        let mut plans = vec![budget.publish(
            "w1:",
            s1,
            vec![layered_cost(
                "w1:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        )];
        for seq in (2u64..).take(rounds) {
            plans.push(budget.publish(
                "w1:",
                s1,
                vec![layered_cost(
                    "w1:tela",
                    true,
                    low_decode_ms,
                    low_fps,
                    Some(Layer::Low),
                    seq,
                )],
            ));
            // Publicação intercalada da miniatura (pausada: fps 0,
            // faturada pelo fps retido, 100 ms/s).
            plans.push(budget.publish("w2:", s2, vec![thumb(true)]));
        }
        plans
    }

    #[test]
    fn reduced_focus_measured_450_plus_100_never_exits_focus_reduced() {
        // 600+100 -> 450+100: o foco reduzido cabe sozinho nos 500,
        // mas a soma medida (550) segue acima do teto. Sair de
        // FocusReduced aqui restauraria a alta e flaparia.
        let plans = reduced_room_plans(15.0, 30.0, 8);
        assert_eq!(plans[0].level, super::DecodeLevel::FocusReduced);
        let downgrades = plans
            .windows(2)
            .filter(|w| {
                w[0].level != super::DecodeLevel::FocusReduced
                    && w[1].level == super::DecodeLevel::FocusReduced
            })
            .count();
        assert_eq!(downgrades, 0, "já nasce reduzido: nenhum outro downgrade");
        for plan in &plans {
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
            assert!(plan.reduce_focus);
            assert_eq!(plan.paused_keys, vec!["w2:tela".to_string()]);
            assert!(
                (plan.prospective_total_ms_per_sec - 700.0).abs() < 0.001,
                "prospectivo segue na referência alta: {}",
                plan.prospective_total_ms_per_sec
            );
        }
        // O medido de fato caiu para 550, abaixo do prospectivo.
        assert!((plans[1].total_ms_per_sec - 550.0).abs() < 0.001);
    }

    #[test]
    fn reduced_focus_measured_180_plus_100_below_60pct_never_restores() {
        // 600+100 -> 180+100: o medido (280) fica abaixo dos 60% —
        // pela regra antiga restauraria em 2 avaliações. O custo
        // reduzido não fabrica recuperação: prospectivo é 600+100.
        let plans = reduced_room_plans(6.0, 30.0, 8);
        for plan in &plans {
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
            assert!(plan.reduce_focus);
        }
        assert!((plans[1].total_ms_per_sec - 280.0).abs() < 0.001);
        assert!(
            (plans[1].prospective_total_ms_per_sec - 700.0).abs() < 0.001,
            "prospectivo na referência, não no medido barato"
        );
    }

    #[test]
    fn reduced_focus_recovers_when_prospective_high_cost_falls_sustained() {
        use crate::media::encoder::Layer;
        let budget = super::SharedDecodeBudget::default();
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let thumb = |paused: bool| {
            layered_cost(
                "w2:tela",
                false,
                100.0 / 60.0,
                if paused { 0.0 } else { 60.0 },
                None,
                0,
            )
        };
        budget.publish("w2:", s2, vec![thumb(false)]);
        budget.publish(
            "w1:",
            s1,
            vec![layered_cost(
                "w1:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        // Baixa estacionária 180 (6 ms/quadro @30): baseline da camada.
        for seq in 2..5u64 {
            let plan = budget.publish(
                "w1:",
                s1,
                vec![layered_cost(
                    "w1:tela",
                    true,
                    6.0,
                    30.0,
                    Some(Layer::Low),
                    seq,
                )],
            );
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
            budget.publish("w2:", s2, vec![thumb(true)]);
        }
        // Melhora real sob a mesma baixa: 1,5 ms/quadro (1/4 da
        // baseline) projeta a alta em 150; prospectivo 250 <= 300.
        let improved = |seq: u64| {
            budget.publish(
                "w1:",
                s1,
                vec![layered_cost(
                    "w1:tela",
                    true,
                    1.5,
                    30.0,
                    Some(Layer::Low),
                    seq,
                )],
            )
        };
        let first = improved(5);
        assert_eq!(
            first.level,
            super::DecodeLevel::FocusReduced,
            "1ª fresca conta"
        );
        assert!((first.prospective_total_ms_per_sec - 250.0).abs() < 0.001);
        assert!((first.total_ms_per_sec - 145.0).abs() < 0.001);
        // Repetir a mesma amostra (seq 5) e intercalar a miniatura
        // não fabrica a 2ª evidência.
        assert_eq!(improved(5).level, super::DecodeLevel::FocusReduced);
        budget.publish("w2:", s2, vec![thumb(true)]);
        assert_eq!(
            improved(5).level,
            super::DecodeLevel::FocusReduced,
            "amostra repetida não sustenta recuperação"
        );
        assert_eq!(
            improved(6).level,
            super::DecodeLevel::ThumbnailsPaused,
            "2ª fresca sustentada sobe um degrau (restore)"
        );
        // Alta restaurada medindo o prospectivo (150): Normal em
        // mais duas avaliações confortáveis, sem flap.
        let high = |seq: u64| {
            budget.publish(
                "w1:",
                s1,
                vec![layered_cost(
                    "w1:tela",
                    true,
                    2.5,
                    60.0,
                    Some(Layer::High),
                    seq,
                )],
            )
        };
        assert_eq!(high(7).level, super::DecodeLevel::ThumbnailsPaused);
        let normal = high(8);
        assert_eq!(normal.level, super::DecodeLevel::Normal);
        assert!(normal.paused_keys.is_empty());
    }

    #[test]
    fn reduced_focus_unknown_layer_and_observed_high_paths() {
        use crate::media::encoder::Layer;
        // Camada desconhecida: o medido barato nunca é aceito como
        // melhora — prospectivo fica na referência.
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let entry = |ms: f64, fps: f64, layer: Option<Layer>, seq: u64| {
            vec![
                layered_cost("tela", true, ms, fps, layer, seq),
                layered_cost("web", false, 100.0 / 60.0, 60.0, None, 0),
            ]
        };
        assert_eq!(
            b.evaluate(&entry(10.0, 60.0, None, 1)).level,
            super::DecodeLevel::FocusReduced
        );
        for seq in 2..8u64 {
            let plan = b.evaluate(&entry(6.0, 30.0, None, seq));
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "seq {seq}");
            assert!(
                (plan.prospective_total_ms_per_sec - 700.0).abs() < 0.001,
                "desconhecido fatura na referência"
            );
        }
        // Alta genuinamente observada (clique do usuário restaurou):
        // o medido volta a ser a evidência, com amostras frescas.
        let mut b = super::DecodeBudgetTracker::new(500.0);
        assert_eq!(
            b.evaluate(&entry(10.0, 60.0, Some(Layer::High), 1)).level,
            super::DecodeLevel::FocusReduced
        );
        assert_eq!(
            b.evaluate(&entry(3.0, 60.0, Some(Layer::High), 2)).level,
            super::DecodeLevel::FocusReduced,
            "1ª fresca em alta"
        );
        assert_eq!(
            b.evaluate(&entry(3.0, 60.0, Some(Layer::High), 2)).level,
            super::DecodeLevel::FocusReduced,
            "repetida não conta"
        );
        assert_eq!(
            b.evaluate(&entry(3.0, 60.0, Some(Layer::High), 3)).level,
            super::DecodeLevel::ThumbnailsPaused,
            "280 prospectivos sustentados sobem"
        );
    }

    // ---- R3 (2): redução que começa sobre a baixa não trava ----
    // Entrada já em Low custando >500: a referência é o custo de
    // entrada (conservadora) e a baseline é a primeira baixa
    // fresca DEPOIS da entrada (seq != seq de entrada, escala 1
    // nela mesma -- a transição não se credita). Melhora
    // sustentada na mesma baixa (2 amostras frescas) recupera
    // um degrau sem flapping; repetir a mesma amostra não conta.

    #[test]
    fn decode_budget_entry_over_low_recovers_on_sustained_same_low_improvement() {
        use crate::media::encoder::Layer;
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let low = |ms: f64, fps: f64, seq: u64| {
            vec![layered_cost("tela", true, ms, fps, Some(Layer::Low), seq)]
        };
        // Entrada sobre a baixa: 20 ms/quadro @30 = 600 ms/s sozinho.
        let entry = b.evaluate(&low(20.0, 30.0, 1));
        assert_eq!(entry.level, super::DecodeLevel::FocusReduced);
        assert!(entry.reduce_focus);
        // Baseline comparável: primeira baixa fresca após a
        // entrada, mesma carga -- prospectivo segue na referência.
        let baseline = b.evaluate(&low(20.0, 30.0, 2));
        assert_eq!(baseline.level, super::DecodeLevel::FocusReduced);
        assert!((baseline.prospective_total_ms_per_sec - 600.0).abs() < 0.001);
        // Melhora sustentada na mesma baixa: 5 ms/quadro é 1/4 da
        // baseline, prospectivo 150 <= 300. A 1ª amostra fresca
        // conta; repetir a MESMA `sample_seq` não; a próxima sobe.
        let improved = b.evaluate(&low(5.0, 30.0, 3));
        assert_eq!(
            improved.level,
            super::DecodeLevel::FocusReduced,
            "1ª fresca"
        );
        assert!((improved.prospective_total_ms_per_sec - 150.0).abs() < 0.001);
        assert_eq!(
            b.evaluate(&low(5.0, 30.0, 3)).level,
            super::DecodeLevel::FocusReduced,
            "amostra repetida não sustenta recuperação"
        );
        assert_eq!(
            b.evaluate(&low(5.0, 30.0, 4)).level,
            super::DecodeLevel::ThumbnailsPaused,
            "2ª fresca na mesma baixa recupera um degrau"
        );
        // Sem flapping: a alta restaurada medindo o prospectivo
        // (300 ms/s) segue para Normal, nunca volta a reduzir.
        let high = |seq: u64| {
            vec![layered_cost(
                "tela",
                true,
                5.0,
                60.0,
                Some(Layer::High),
                seq,
            )]
        };
        assert_eq!(
            b.evaluate(&high(5)).level,
            super::DecodeLevel::ThumbnailsPaused
        );
        assert_eq!(b.evaluate(&high(6)).level, super::DecodeLevel::Normal);
    }

    // ---- R3 (3): redução/referência vinculadas ao foco ----

    #[test]
    fn room_focus_swap_to_hot_focus_gains_its_own_reference() {
        use crate::media::encoder::Layer;
        let budget = super::SharedDecodeBudget::default();
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        // B entra como miniatura (350) antes da troca.
        budget.publish(
            "w2:",
            sb,
            vec![layered_cost(
                "w2:tela",
                false,
                350.0 / 60.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        // A em foco estoura sozinho (600): reduz com referência de A.
        let reduced_a = budget.publish(
            "w1:",
            sa,
            vec![layered_cost(
                "w1:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        assert_eq!(reduced_a.level, super::DecodeLevel::FocusReduced);
        // Troca A->B: quem decide agora é B pelos custos atuais.
        budget.set_focus_key(Some("w2:tela".to_string()));
        let hot_b = budget.publish(
            "w2:",
            sb,
            vec![layered_cost(
                "w2:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                2,
            )],
        );
        assert_eq!(
            hot_b.level,
            super::DecodeLevel::FocusReduced,
            "B quente reduz"
        );
        assert!(hot_b.reduce_focus);
        assert_eq!(hot_b.focus_key.as_deref(), Some("w2:tela"));
        assert!(!hot_b.paused_keys.contains(&"w2:tela".to_string()));
        assert!(hot_b.paused_keys.contains(&"w1:tela".to_string()));
        // A referência nova é a de B (600), não a aposentada de A:
        // a baixa estacionária de B nunca promove, por mais
        // amostras frescas baratas que se publiquem.
        budget.publish("w1:", sa, Vec::new());
        for seq in 3..6u64 {
            let plan = budget.publish(
                "w2:",
                sb,
                vec![layered_cost(
                    "w2:tela",
                    true,
                    6.0,
                    30.0,
                    Some(Layer::Low),
                    seq,
                )],
            );
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "seq {seq}");
            assert!(
                (plan.prospective_total_ms_per_sec - 600.0).abs() < 0.001,
                "prospectivo na referência de B: {}",
                plan.prospective_total_ms_per_sec
            );
        }
        // E a melhora sustentada sob a baixa de B tem baseline
        // própria: recupera um degrau com 2 amostras frescas.
        let improved = |seq: u64| {
            budget.publish(
                "w2:",
                sb,
                vec![layered_cost(
                    "w2:tela",
                    true,
                    1.5,
                    30.0,
                    Some(Layer::Low),
                    seq,
                )],
            )
        };
        assert_eq!(improved(6).level, super::DecodeLevel::FocusReduced);
        assert_eq!(
            improved(6).level,
            super::DecodeLevel::FocusReduced,
            "repetida não conta"
        );
        assert_eq!(improved(7).level, super::DecodeLevel::ThumbnailsPaused);
    }

    #[test]
    fn room_focus_swap_to_fitting_focus_does_not_reduce() {
        use crate::media::encoder::Layer;
        let budget = super::SharedDecodeBudget::default();
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        budget.publish(
            "w2:",
            sb,
            vec![layered_cost(
                "w2:tela",
                false,
                350.0 / 60.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        let reduced_a = budget.publish(
            "w1:",
            sa,
            vec![layered_cost(
                "w1:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        assert_eq!(reduced_a.level, super::DecodeLevel::FocusReduced);
        // Troca para B, que cabe sozinho (350): com miniaturas em
        // 200 a soma estoura (550 > 500), mas B NÃO reduz -- quem
        // shed é a miniatura, como sempre.
        budget.set_focus_key(Some("w2:tela".to_string()));
        let plan = budget.publish(
            "w1:",
            sa,
            vec![layered_cost("w1:tela", false, 200.0 / 60.0, 60.0, None, 1)],
        );
        assert_eq!(plan.level, super::DecodeLevel::ThumbnailsPaused);
        assert!(
            !plan.reduce_focus,
            "B 350 ms/s com miniaturas 200 não reduz"
        );
        assert!((plan.total_ms_per_sec - 550.0).abs() < 0.001);
        assert!((plan.prospective_total_ms_per_sec - 550.0).abs() < 0.001);
        assert_eq!(plan.paused_keys, vec!["w1:tela".to_string()]);
        // Republicar não reintroduz a redução de A sobre B.
        let again = budget.publish(
            "w2:",
            sb,
            vec![layered_cost(
                "w2:tela",
                true,
                350.0 / 60.0,
                60.0,
                Some(Layer::High),
                2,
            )],
        );
        assert_eq!(again.level, super::DecodeLevel::ThumbnailsPaused);
        assert!(!again.reduce_focus);
    }

    #[test]
    fn room_temporary_absence_other_publish_reconnect_keeps_reference() {
        use crate::media::encoder::Layer;
        let budget = super::SharedDecodeBudget::default();
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let thumb = || vec![layered_cost("w2:tela", false, 100.0 / 60.0, 60.0, None, 0)];
        budget.publish("w2:", sb, thumb());
        let reduced = budget.publish(
            "w1:",
            sa,
            vec![layered_cost(
                "w1:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        assert_eq!(reduced.level, super::DecodeLevel::FocusReduced);
        assert!((reduced.prospective_total_ms_per_sec - 700.0).abs() < 0.001);
        // Ausência temporária do dono focado (reconexão a caminho):
        // a chave visual não muda e a referência de A sobrevive,
        // inclusive faturando o prospectivo enquanto A some.
        budget.remove_owner_session("w1:", sa);
        assert_eq!(budget.focus_key().as_deref(), Some("w1:tela"));
        let during = budget.publish("w2:", sb, thumb());
        assert_eq!(
            during.level,
            super::DecodeLevel::FocusReduced,
            "ausência não reduz"
        );
        assert!(
            (during.prospective_total_ms_per_sec - 700.0).abs() < 0.001,
            "referência de A faturada na ausência: {}",
            during.prospective_total_ms_per_sec
        );
        assert_eq!(during.paused_keys, vec!["w2:tela".to_string()]);
        // Sessão velha não republica nem com baixa barata.
        budget.publish(
            "w1:",
            sa,
            vec![layered_cost(
                "w1:tela",
                true,
                1.0,
                30.0,
                Some(Layer::Low),
                99,
            )],
        );
        assert_eq!(budget.entry_count(), 1, "só a miniatura de w2");
        // Reconexão (nova sessão, mesmo dono/foco): a referência
        // continua a mesma e a retomada re-earned com amostras
        // frescas da sessão nova -- baseline se refaz, streak não
        // herda nada da sessão velha.
        let sa2 = budget.begin_owner_session("w1:");
        let back = budget.publish(
            "w1:",
            sa2,
            vec![layered_cost(
                "w1:tela",
                true,
                6.0,
                30.0,
                Some(Layer::Low),
                2,
            )],
        );
        assert_eq!(back.level, super::DecodeLevel::FocusReduced);
        assert!(
            (back.prospective_total_ms_per_sec - 700.0).abs() < 0.001,
            "referência conservada na reconexão: {}",
            back.prospective_total_ms_per_sec
        );
        let improved = |seq: u64| {
            budget.publish(
                "w1:",
                sa2,
                vec![layered_cost(
                    "w1:tela",
                    true,
                    1.5,
                    30.0,
                    Some(Layer::Low),
                    seq,
                )],
            )
        };
        assert_eq!(
            improved(3).level,
            super::DecodeLevel::FocusReduced,
            "1ª fresca da sessão nova"
        );
        assert_eq!(
            improved(3).level,
            super::DecodeLevel::FocusReduced,
            "repetida não conta"
        );
        assert_eq!(
            improved(4).level,
            super::DecodeLevel::ThumbnailsPaused,
            "retomada funciona após a ausência"
        );
    }

    #[test]
    fn room_session_removal_alone_keeps_reference_for_reconnect() {
        use crate::media::encoder::Layer;
        let budget = super::SharedDecodeBudget::default();
        let sa = budget.begin_owner_session("w1:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let reduced = budget.publish(
            "w1:",
            sa,
            vec![layered_cost(
                "w1:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        assert_eq!(reduced.level, super::DecodeLevel::FocusReduced);
        // Único dono sai de sessão: registro vazio não zera o
        // tracker -- remoção de sessão é ausência temporária,
        // não aposentadoria (aposentar é `retire_owner`).
        budget.remove_owner_session("w1:", sa);
        assert_eq!(budget.entry_count(), 0);
        assert_eq!(budget.focus_key().as_deref(), Some("w1:tela"));
        let sa2 = budget.begin_owner_session("w1:");
        let back = budget.publish(
            "w1:",
            sa2,
            vec![layered_cost(
                "w1:tela",
                true,
                6.0,
                30.0,
                Some(Layer::Low),
                2,
            )],
        );
        assert_eq!(back.level, super::DecodeLevel::FocusReduced);
        assert!((back.prospective_total_ms_per_sec - 600.0).abs() < 0.001);
    }

    #[test]
    fn reconnect_without_interim_publish_kills_stale_testimony_keeps_reference() {
        use crate::media::encoder::Layer;
        // R4: a sessão morre com baseline da baixa estabelecido e
        // streak = 1 já ganho (1ª amostra melhorada). NENHUMA
        // publicação acontece durante a ausência. A reconexão
        // repete contador de amostras E ticks RTP crus da sessão
        // velha -- mesmo assim nada do testimony velho pode
        // contar: a referência (600) fica, baseline/streak/sample
        // renascem das amostras provadas da sessão nova.
        let budget = super::SharedDecodeBudget::default();
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        let thumb = || vec![layered_cost("w2:tela", false, 100.0 / 60.0, 60.0, None, 0)];
        budget.publish("w2:", sb, thumb());
        let sess = |ms: f64, fps: f64, layer: Layer, seq: u64, session: &str| {
            vec![layered_cost_in(
                "w1:tela",
                true,
                ms,
                fps,
                Some(layer),
                seq,
                session,
                1_500,
            )]
        };
        let reduced = budget.publish("w1:", sa, sess(10.0, 60.0, Layer::High, 1, "sessao-a"));
        assert_eq!(reduced.level, super::DecodeLevel::FocusReduced);
        // Baseline da baixa (6 ms) + 1ª amostra melhorada (1,5 ms):
        // streak 1 na sessão velha.
        let base = budget.publish("w1:", sa, sess(6.0, 30.0, Layer::Low, 2, "sessao-a"));
        assert_eq!(base.level, super::DecodeLevel::FocusReduced);
        let first = budget.publish("w1:", sa, sess(1.5, 30.0, Layer::Low, 3, "sessao-a"));
        assert_eq!(first.level, super::DecodeLevel::FocusReduced, "1ª fresca");
        assert!(first.prospective_total_ms_per_sec <= 300.0);
        // Sessão morre e NADA publica na ausência.
        budget.remove_owner_session("w1:", sa);
        assert_eq!(budget.focus_key().as_deref(), Some("w1:tela"));
        let sa2 = budget.begin_owner_session("w1:");
        // Mesmos seq (2, 3) e mesmos ticks da sessão velha, mas
        // sessão nova: a 1ª amostra baixa só ESTABELECE a baseline
        // nova (escala 1, prospectivo na referência 700=600+100);
        // se o streak/baseline velhos sobrevivessem, esta seria a
        // 2ª fresca e recuperaria na hora.
        let back = budget.publish("w1:", sa2, sess(6.0, 30.0, Layer::Low, 2, "sessao-b"));
        assert_eq!(
            back.level,
            super::DecodeLevel::FocusReduced,
            "baseline velha não pode fabricar a 2ª evidência"
        );
        assert!(
            (back.prospective_total_ms_per_sec - 700.0).abs() < 0.001,
            "referência conservada, escala 1 na baseline nova: {}",
            back.prospective_total_ms_per_sec
        );
        // Melhora sustentada NOVO: 1ª fresca conta 1 -- não recupera;
        // repetir a mesma identidade não conta; a próxima sobe.
        let improved = budget.publish("w1:", sa2, sess(1.5, 30.0, Layer::Low, 3, "sessao-b"));
        assert_eq!(
            improved.level,
            super::DecodeLevel::FocusReduced,
            "só a 1ª da sessão nova"
        );
        assert!((improved.prospective_total_ms_per_sec - 250.0).abs() < 0.001);
        let repeated = budget.publish("w1:", sa2, sess(1.5, 30.0, Layer::Low, 3, "sessao-b"));
        assert_eq!(
            repeated.level,
            super::DecodeLevel::FocusReduced,
            "repetida não conta"
        );
        let recovered = budget.publish("w1:", sa2, sess(1.5, 30.0, Layer::Low, 4, "sessao-b"));
        assert_eq!(recovered.level, super::DecodeLevel::ThumbnailsPaused);
    }

    #[test]
    fn unproven_samples_never_establish_baseline_or_credit_recovery() {
        use crate::media::encoder::Layer;
        // R4: custo barato SEM prova (camada desconhecida) nunca
        // vira baseline nem crédito -- nem mesmo quando a
        // referência, sozinha, já cabe no limiar. A primeira
        // amostra PROVADA baixa estabelece a baseline nela mesma
        // (escala 1), e só a melhora sustentada depois dela sobe.
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 10.0, 60.0, Some(Layer::High), 1)];
        assert_eq!(b.evaluate(&hot).level, super::DecodeLevel::FocusReduced);
        // Barato e fresco, mas sem prova: prospectivo na referência.
        for seq in 2..5u64 {
            let cheap_unknown = vec![cost("tela", true, 1.0, 30.0)];
            let plan = b.evaluate(&cheap_unknown);
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "seq {seq}");
            assert!(
                (plan.prospective_total_ms_per_sec - 600.0).abs() < 0.001,
                "desconhecida fatura na referência: {}",
                plan.prospective_total_ms_per_sec
            );
            let _ = seq;
        }
        // Primeira provada baixa JÁ barata (1,5 ms): vira baseline
        // (escala 1) -- o barato pré-prova não a precedeu.
        let proven_cheap = vec![layered_cost("tela", true, 1.5, 30.0, Some(Layer::Low), 5)];
        let base = b.evaluate(&proven_cheap);
        assert_eq!(base.level, super::DecodeLevel::FocusReduced);
        assert!((base.prospective_total_ms_per_sec - 600.0).abs() < 0.001);
        // Progresso real contra ESSA baseline: 1ª conta, repetida
        // não, próxima sobe um degrau.
        let better = vec![layered_cost("tela", true, 0.75, 30.0, Some(Layer::Low), 6)];
        assert_eq!(b.evaluate(&better).level, super::DecodeLevel::FocusReduced);
        assert_eq!(b.evaluate(&better).level, super::DecodeLevel::FocusReduced);
        let better2 = vec![layered_cost("tela", true, 0.75, 30.0, Some(Layer::Low), 7)];
        assert_eq!(
            b.evaluate(&better2).level,
            super::DecodeLevel::ThumbnailsPaused
        );
    }

    #[test]
    fn proven_high_bills_at_snapshot_fps_not_latest_window_fps() {
        use crate::media::encoder::Layer;
        // R4 (fps comparável): a amostra provada alta traz seu
        // próprio fps do snapshot (30); o fps de janela da
        // publicação (60, herdado da taxa corrente) só entra no
        // total medido que DISPARA a redução. A referência de
        // entrada é o MÁXIMO entre o disparo (600) e o custo/s
        // do snapshot provado (300) -- R5: nunca abaixo do
        // disparo -- e a recuperação em alta genuína projeta o
        // custo/s estável do snapshot provado (300), nunca o
        // fps de janela herdado.
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let entry = vec![super::TrackCost {
            key: "tela".into(),
            is_focus: true,
            decode_ms: 10.0,
            fps: 60.0,
            proven: Some(super::ProvenAuSample {
                identity: super::AuIdentity {
                    session: "sessao-teste".into(),
                    key: "tela",
                    rtp_ticks: 1_500,
                },
                layer: Layer::High,
                decode_ms: 10.0,
                fps: 30.0,
                fps_stable: true,
                sample_seq: 1,
            }),
        }];
        assert_eq!(b.evaluate(&entry).level, super::DecodeLevel::FocusReduced);
        let high = |seq: u64| {
            vec![super::TrackCost {
                key: "tela".into(),
                is_focus: true,
                decode_ms: 10.0,
                fps: 60.0,
                proven: Some(super::ProvenAuSample {
                    identity: super::AuIdentity {
                        session: "sessao-teste".into(),
                        key: "tela",
                        rtp_ticks: (seq as i64) * 1_500,
                    },
                    layer: Layer::High,
                    decode_ms: 10.0,
                    fps: 30.0,
                    fps_stable: true,
                    sample_seq: seq,
                }),
            }]
        };
        let first = b.evaluate(&high(2));
        assert!(
            (first.prospective_total_ms_per_sec - 300.0).abs() < 0.001,
            "prospectivo do snapshot provado: {}",
            first.prospective_total_ms_per_sec
        );
        assert_eq!(first.level, super::DecodeLevel::FocusReduced, "1ª fresca");
        assert_eq!(b.evaluate(&high(2)).level, super::DecodeLevel::FocusReduced);
        assert_eq!(
            b.evaluate(&high(3)).level,
            super::DecodeLevel::ThumbnailsPaused
        );
    }

    // ---- R5 (1): a referência de entrada nunca fica abaixo do
    // custo que disparou a redução, mesmo com uma prova High
    // anterior barata no snapshot. ----

    #[test]
    fn r5_entry_reference_never_below_hot_entry_with_cheap_proven_high() {
        use crate::media::encoder::Layer;
        // Prova High antiga barata (A = 120 ms/s: 2 ms x 60) ainda
        // é a provada quando o custo ATUAL dispara (720 = 12 x 60).
        // A referência registrada é >= 720, não os 120 de A.
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let mut entry = layered_cost("tela", true, 12.0, 60.0, Some(Layer::High), 1);
        if let Some(p) = &mut entry.proven {
            p.decode_ms = 2.0; // snapshot provado antigo: 2x60 = 120
        }
        let plan = b.evaluate(&[entry]);
        assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
        // Baixa estacionária fresca (6 ms @30): baseline escala 1 e
        // o prospectivo fica na referência >= 720 -- sem restore
        // falso, por mais amostras frescas que cheguem.
        for seq in 2..7u64 {
            let low = vec![layered_cost("tela", true, 6.0, 30.0, Some(Layer::Low), seq)];
            let plan = b.evaluate(&low);
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "seq {seq}");
            assert!(
                (plan.prospective_total_ms_per_sec - 720.0).abs() < 0.001,
                "referência >= disparo (720), não a prova barata (120): {}",
                plan.prospective_total_ms_per_sec
            );
        }
    }

    #[test]
    fn r5_hot_focus_swap_reference_never_below_hot_entry() {
        use crate::media::encoder::Layer;
        // Troca quente: B entra em foco custando 720 com prova
        // High barata antiga (120) -- a referência de B é >= 720.
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let mut hot_b = layered_cost("w2:tela", true, 12.0, 60.0, Some(Layer::High), 1);
        if let Some(p) = &mut hot_b.proven {
            p.decode_ms = 2.0;
        }
        let plan = b.evaluate_with_explicit_focus(&[hot_b], Some("w2:tela"), Instant::now());
        assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
        let mut low = layered_cost("w2:tela", true, 6.0, 30.0, Some(Layer::Low), 2);
        low.is_focus = true;
        let plan = b.evaluate_with_explicit_focus(&[low], Some("w2:tela"), Instant::now());
        assert!(
            (plan.prospective_total_ms_per_sec - 720.0).abs() < 0.001,
            "referência da troca quente >= 720: {}",
            plan.prospective_total_ms_per_sec
        );
    }

    // ---- R5 (3): High sem fps válido/estável não credita;
    // cadência comparável ou fallback conservador. ----

    #[test]
    fn r5_high_without_valid_or_stable_fps_never_credits_recovery() {
        use crate::media::encoder::Layer;
        // Entrada quente estável: referência 900 (15 ms x 60).
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 15.0, 60.0, Some(Layer::High), 1)];
        assert_eq!(b.evaluate(&hot).level, super::DecodeLevel::FocusReduced);
        // High barata com fps ZERO (primeiro quadro): custo/s
        // ingênuo seria 0 -- fatura na referência, nunca restaura.
        for seq in 2..6u64 {
            let zero_fps = vec![layered_fps_stable(
                "tela",
                true,
                1.0,
                0.0,
                false,
                Some(Layer::High),
                seq,
            )];
            let plan = b.evaluate(&zero_fps);
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "seq {seq}");
            assert!(
                (plan.prospective_total_ms_per_sec - 900.0).abs() < 0.001,
                "fps zero fatura na referência: {}",
                plan.prospective_total_ms_per_sec
            );
        }
        // High barata com fps INSTÁVEL (cadência herdada da camada
        // anterior, mesma dimensão): 3 ms a fps "30" fingiria
        // 90 ms/s; sem estabilidade fatura na referência.
        for seq in 6..10u64 {
            let unstable = vec![layered_fps_stable(
                "tela",
                true,
                3.0,
                30.0,
                false,
                Some(Layer::High),
                seq,
            )];
            let plan = b.evaluate(&unstable);
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "seq {seq}");
            assert!(
                (plan.prospective_total_ms_per_sec - 900.0).abs() < 0.001,
                "fps instável fatura na referência: {}",
                plan.prospective_total_ms_per_sec
            );
        }
    }

    #[test]
    fn r5_low_cadence_change_30_to_60_never_bills_below_real() {
        use crate::media::encoder::Layer;
        // Baseline baixa ESTÁVEL a 30 fps (4 ms = 120 ms/s).
        // Amostra a 60 fps com 2 ms/quadro tem o MESMO custo/s
        // (120): a escala por custo/s é 1 -- nenhuma melhora é
        // creditada pela cadência dobrada na mesma dimensão.
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 15.0, 60.0, Some(Layer::High), 1)];
        assert_eq!(b.evaluate(&hot).level, super::DecodeLevel::FocusReduced);
        let base = vec![layered_cost("tela", true, 4.0, 30.0, Some(Layer::Low), 2)];
        let plan = b.evaluate(&base);
        assert!((plan.prospective_total_ms_per_sec - 900.0).abs() < 0.001);
        for seq in 3..6u64 {
            let doubled = vec![layered_cost("tela", true, 2.0, 60.0, Some(Layer::Low), seq)];
            let plan = b.evaluate(&doubled);
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "seq {seq}");
            assert!(
                (plan.prospective_total_ms_per_sec - 900.0).abs() < 0.001,
                "30->60 mesma dimensão não usa custo abaixo do real: {}",
                plan.prospective_total_ms_per_sec
            );
        }
        // Melhora REAL de custo/s (0,5 ms @60 = 30, um quarto da
        // baseline de 120): escala 1/4, prospectivo 225 <= 300.
        let genuine = |seq: u64| vec![layered_cost("tela", true, 0.5, 60.0, Some(Layer::Low), seq)];
        let first = b.evaluate(&genuine(6));
        assert!(
            (first.prospective_total_ms_per_sec - 225.0).abs() < 0.001,
            "escala por custo/s da baseline: {}",
            first.prospective_total_ms_per_sec
        );
        assert_eq!(first.level, super::DecodeLevel::FocusReduced, "1ª fresca");
        assert_eq!(
            b.evaluate(&genuine(7)).level,
            super::DecodeLevel::ThumbnailsPaused
        );
    }

    #[test]
    fn r5_unstable_low_never_establishes_baseline() {
        use crate::media::encoder::Layer;
        // Primeira baixa com fps instável (herdado da alta) NÃO
        // vira baseline: a escala segue 1 na referência até uma
        // baixa estável chegar e se estabelecer nela mesma.
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 15.0, 60.0, Some(Layer::High), 1)];
        assert_eq!(b.evaluate(&hot).level, super::DecodeLevel::FocusReduced);
        let unstable = vec![layered_fps_stable(
            "tela",
            true,
            6.0,
            60.0,
            false,
            Some(Layer::Low),
            2,
        )];
        let plan = b.evaluate(&unstable);
        assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
        assert!((plan.prospective_total_ms_per_sec - 900.0).abs() < 0.001);
        // Baixa estável cara estabelece a baseline (escala 1).
        let stable_base = vec![layered_cost("tela", true, 6.0, 30.0, Some(Layer::Low), 3)];
        let plan = b.evaluate(&stable_base);
        assert!((plan.prospective_total_ms_per_sec - 900.0).abs() < 0.001);
        // Melhora sustentada contra ESSA baseline recupera.
        let better = |seq: u64| vec![layered_cost("tela", true, 1.5, 30.0, Some(Layer::Low), seq)];
        assert_eq!(
            b.evaluate(&better(4)).level,
            super::DecodeLevel::FocusReduced
        );
        assert_eq!(
            b.evaluate(&better(5)).level,
            super::DecodeLevel::ThumbnailsPaused
        );
    }

    // ---- R5 (4): frescor/janela do crédito de recuperação a
    // 1 Hz -- prova velha através de onda quente não junta dois
    // créditos; perda de uma prova não impede a genuína. ----

    #[test]
    fn r5_stale_proof_across_hot_spell_does_not_join_two_credits() {
        use crate::media::encoder::Layer;
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 15.0, 60.0, Some(Layer::High), 1)];
        assert_eq!(
            b.evaluate_at(&hot, at(0)).level,
            super::DecodeLevel::FocusReduced
        );
        // 1º crédito genuíno: High estável barata fresca (3x60=180).
        let cheap = |seq: u64| {
            vec![layered_cost(
                "tela",
                true,
                3.0,
                60.0,
                Some(Layer::High),
                seq,
            )]
        };
        assert_eq!(
            b.evaluate_at(&cheap(2), at(1)).level,
            super::DecodeLevel::FocusReduced,
            "1ª fresca conta 1"
        );
        // Onda quente: a última prova (seq 2, barata) segue sendo
        // REPUBLICADA enquanto o custo medido regrediu para 720.
        // O prospectivo pela prova velha fica barato, mas o crédito
        // não é renovado -- e expira após a janela de frescor.
        let mut hot_stale = vec![layered_cost("tela", true, 12.0, 60.0, Some(Layer::High), 2)];
        // proven segue a amostra barata seq2 (3 ms); o medido é quente.
        hot_stale[0].proven.as_mut().expect("provada").decode_ms = 3.0;
        for s in 2..8u64 {
            let plan = b.evaluate_at(&hot_stale, at(s));
            assert_eq!(
                plan.level,
                super::DecodeLevel::FocusReduced,
                "t+{s}s quente"
            );
        }
        // Nova queda aos t+8s: NÃO junta com o crédito de t+1s --
        // conta só 1 (ainda reduzido), e republicar a velha seq2
        // não renova nada.
        assert_eq!(
            b.evaluate_at(&hot_stale, at(8)).level,
            super::DecodeLevel::FocusReduced
        );
        assert_eq!(
            b.evaluate_at(&cheap(3), at(9)).level,
            super::DecodeLevel::FocusReduced,
            "fresca nova conta só 1"
        );
        // Segunda fresca dentro da janela completa a recuperação.
        assert_eq!(
            b.evaluate_at(&cheap(4), at(10)).level,
            super::DecodeLevel::ThumbnailsPaused
        );
    }

    #[test]
    fn r5_genuine_recovery_survives_one_lost_proof() {
        use crate::media::encoder::Layer;
        // Uma prova perdida no caminho (publicação sem prova)
        // zera o crédito corrente, mas a recuperação genuína
        // segue possível: amostras frescas novas reconstroem o
        // sustentado do zero, sem wedge.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 15.0, 60.0, Some(Layer::High), 1)];
        assert_eq!(
            b.evaluate_at(&hot, at(0)).level,
            super::DecodeLevel::FocusReduced
        );
        let cheap = |seq: u64| {
            vec![layered_cost(
                "tela",
                true,
                3.0,
                60.0,
                Some(Layer::High),
                seq,
            )]
        };
        assert_eq!(
            b.evaluate_at(&cheap(2), at(1)).level,
            super::DecodeLevel::FocusReduced,
            "1ª fresca"
        );
        let lost = vec![cost("tela", true, 3.0, 60.0)];
        assert_eq!(
            b.evaluate_at(&lost, at(2)).level,
            super::DecodeLevel::FocusReduced,
            "prova perdida não credita"
        );
        assert_eq!(
            b.evaluate_at(&cheap(3), at(3)).level,
            super::DecodeLevel::FocusReduced,
            "recomeça do zero: 1ª fresca nova"
        );
        assert_eq!(
            b.evaluate_at(&cheap(4), at(4)).level,
            super::DecodeLevel::ThumbnailsPaused,
            "recuperação genuína após a perda"
        );
    }

    #[test]
    fn r5_hot_tick_between_cheap_proofs_breaks_sequence_inside_freshness_gap() {
        use crate::media::encoder::Layer;
        // Lacuna R5 dentro da janela de 5 s: a prova barata
        // repassada conserva o crédito, mas um tick QUENTE entre
        // provas (último custo medido regredido, prova ainda a
        // barata) invalida a sequência na hora -- o prospectivo
        // mascarado pela prova velha não pode deixar duas provas
        // baratas se juntarem através dele. Reenvio benigno da
        // mesma amostra (medido barato) não conta como nova nem
        // invalida; a recuperação volta a exigir duas provas
        // NOVAS e consecutivas.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 15.0, 60.0, Some(Layer::High), 1)];
        assert_eq!(
            b.evaluate_at(&hot, at(0)).level,
            super::DecodeLevel::FocusReduced
        );
        let cheap = |seq: u64| {
            vec![layered_cost(
                "tela",
                true,
                3.0,
                60.0,
                Some(Layer::High),
                seq,
            )]
        };
        // 1º crédito (seq 2) e reenvio benigno dela: não conta.
        assert_eq!(
            b.evaluate_at(&cheap(2), at(1)).level,
            super::DecodeLevel::FocusReduced
        );
        assert_eq!(
            b.evaluate_at(&cheap(2), at(2)).level,
            super::DecodeLevel::FocusReduced,
            "reenvio benigno não é amostra nova"
        );
        // Prova perdida dentro da janela zera o crédito (R5) e a
        // seq 3 recomeça do zero/também 1ª fresca.
        let lost = vec![cost("tela", true, 3.0, 60.0)];
        assert_eq!(
            b.evaluate_at(&lost, at(3)).level,
            super::DecodeLevel::FocusReduced
        );
        assert_eq!(
            b.evaluate_at(&cheap(3), at(4)).level,
            super::DecodeLevel::FocusReduced,
            "seq 3: 1ª fresca nova"
        );
        assert_eq!(
            b.evaluate_at(&cheap(3), at(5)).level,
            super::DecodeLevel::FocusReduced
        );
        // Tick quente em t+6 (dentro dos 5 s do crédito de t+4):
        // medido 720, prova ainda a seq 3 barata (evidência
        // atrasada). O prospectivo segue barato (180) -- é o
        // mascaramento -- mas a carga corrente na cadência da
        // prova é 720 > 300: sequência invalidada.
        let mut hot_stale = vec![layered_cost("tela", true, 12.0, 60.0, Some(Layer::High), 3)];
        hot_stale[0].proven.as_mut().expect("provada").decode_ms = 3.0;
        let plan = b.evaluate_at(&hot_stale, at(6));
        assert_eq!(
            plan.level,
            super::DecodeLevel::FocusReduced,
            "tick quente segura"
        );
        assert!(
            (plan.prospective_total_ms_per_sec - 180.0).abs() < 0.001,
            "prospectivo mascarado pela prova velha: {}",
            plan.prospective_total_ms_per_sec
        );
        assert!(
            (plan.total_ms_per_sec - 720.0).abs() < 0.001,
            "medido quente: {}",
            plan.total_ms_per_sec
        );
        // Republicar a seq 3 barata depois do tick quente não a
        // ressuscita como fresca (consumida); a seq 4, ainda
        // dentro da janela do crédito original, conta só 1.
        assert_eq!(
            b.evaluate_at(&cheap(3), at(7)).level,
            super::DecodeLevel::FocusReduced
        );
        assert_eq!(
            b.evaluate_at(&cheap(4), at(8)).level,
            super::DecodeLevel::FocusReduced,
            "1ª prova nova após o tick quente (não junta com a seq 3)"
        );
        // Segunda prova nova e consecutiva recupera um degrau.
        assert_eq!(
            b.evaluate_at(&cheap(5), at(9)).level,
            super::DecodeLevel::ThumbnailsPaused,
            "duas novas consecutivas recuperam"
        );
    }

    #[test]
    fn r6_frozen_cheap_probe_current_load_projection_invalidates_streak() {
        use crate::media::encoder::Layer;
        // R6 (1): orçamento 500, limiar de recuperação 300,
        // referência alta 600, baseline Low 180 (6 ms x 30) e
        // prova Low barata congelada (2 ms @30, prospectivo 200).
        // Se a carga ATUAL volta a 6-9 ms @30 -- custo bruto
        // 180-270, abaixo do limiar -- o prospectivo pela prova
        // congelada segue barato, mas a projeção comparável da
        // carga corrente volta a 600 (escala 1 contra a
        // baseline): o streak tem de invalidar na hora. Uma
        // prova nova barata sozinha depois disso só conta 1.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        for current_ms in [6.0, 9.0] {
            let mut b = super::DecodeBudgetTracker::new(500.0);
            let hot = vec![layered_cost("tela", true, 10.0, 60.0, Some(Layer::High), 1)];
            assert_eq!(
                b.evaluate_at(&hot, at(0)).level,
                super::DecodeLevel::FocusReduced,
                "corrente {current_ms}: entrada quente"
            );
            // Baseline Low estacionária: 6 ms @30 = 180; escala 1.
            let baseline = vec![layered_cost("tela", true, 6.0, 30.0, Some(Layer::Low), 2)];
            let plan = b.evaluate_at(&baseline, at(1));
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
            assert!((plan.prospective_total_ms_per_sec - 600.0).abs() < 0.001);
            // Prova barata genuína (2 ms @30 = 60; prospectivo
            // 600 x 60/180 = 200 <= 300): 1º crédito dentro da
            // janela de 5 s.
            let probe = vec![layered_cost("tela", true, 2.0, 30.0, Some(Layer::Low), 3)];
            let plan = b.evaluate_at(&probe, at(2));
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "1ª fresca");
            assert!((plan.prospective_total_ms_per_sec - 200.0).abs() < 0.001);
            // Carga atual regredida com a prova CONGELADA em 2 ms:
            // o prospectivo mascarado segue 200, mas a projeção
            // corrente volta a >= 600 e invalida o streak.
            let mut regressed = vec![layered_cost(
                "tela",
                true,
                current_ms,
                30.0,
                Some(Layer::Low),
                3,
            )];
            regressed[0].proven.as_mut().expect("provada").decode_ms = 2.0;
            let plan = b.evaluate_at(&regressed, at(3));
            assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
            assert!(
                (plan.prospective_total_ms_per_sec - 200.0).abs() < 0.001,
                "prospectivo segue mascarado pela prova: {}",
                plan.prospective_total_ms_per_sec
            );
            assert!(
                (plan.total_ms_per_sec - current_ms * 30.0).abs() < 0.001,
                "medido corrente: {}",
                plan.total_ms_per_sec
            );
            // Uma prova nova barata sozinha NÃO restaura: conta
            // só 1 (o streak anterior morreu no tick regredido).
            let fresh = vec![layered_cost("tela", true, 2.0, 30.0, Some(Layer::Low), 4)];
            assert_eq!(
                b.evaluate_at(&fresh, at(4)).level,
                super::DecodeLevel::FocusReduced,
                "corrente {current_ms}: prova nova sozinha não restaura"
            );
            // A segunda nova e consecutiva recupera um degrau:
            // a recuperação genuína não está travada.
            let fresh2 = vec![layered_cost("tela", true, 2.0, 30.0, Some(Layer::Low), 5)];
            assert_eq!(
                b.evaluate_at(&fresh2, at(5)).level,
                super::DecodeLevel::ThumbnailsPaused,
                "corrente {current_ms}: duas novas sustentam"
            );
        }
    }

    #[test]
    fn r6_consumed_probe_never_revives_after_thumbnail_pressure() {
        use crate::media::encoder::Layer;
        // R6 (3): prova consumida marcada monotonicamente -- um
        // tick com prospectivo acima do limiar pela miniatura
        // (110 ms/s) zera o streak SEM desmarcar a prova; quando
        // a miniatura volta a 90 ms/s a mesma prova congelada
        // não pode reviver como fresca. Só provas novas contam.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let tracks = |focus_ms: f64, seq: u64, layer: crate::media::encoder::Layer, thumb: f64| {
            vec![
                layered_cost("tela", true, focus_ms, 30.0, Some(layer), seq),
                layered_cost("web", false, thumb / 60.0, 60.0, None, 0),
            ]
        };
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![
            layered_cost("tela", true, 10.0, 60.0, Some(Layer::High), 1),
            layered_cost("web", false, 50.0 / 60.0, 60.0, None, 0),
        ];
        assert_eq!(
            b.evaluate_at(&hot, at(0)).level,
            super::DecodeLevel::FocusReduced
        );
        // Baseline 180 (6x30); prospectivo 600 + 50.
        assert_eq!(
            b.evaluate_at(&tracks(6.0, 2, Layer::Low, 50.0), at(1))
                .level,
            super::DecodeLevel::FocusReduced
        );
        // Prova barata (2x30): prospectivo 200 + 50 = 250 <= 300,
        // 1º crédito (consumida).
        let plan = b.evaluate_at(&tracks(2.0, 3, Layer::Low, 50.0), at(2));
        assert_eq!(plan.level, super::DecodeLevel::FocusReduced, "1ª fresca");
        assert!((plan.prospective_total_ms_per_sec - 250.0).abs() < 0.001);
        // Pressão de miniatura: prospectivo 200 + 110 = 310 > 300.
        // Streak morre, prova segue consumida.
        let plan = b.evaluate_at(&tracks(2.0, 3, Layer::Low, 110.0), at(3));
        assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
        assert!((plan.prospective_total_ms_per_sec - 310.0).abs() < 0.001);
        // Miniatura volta a 90 (prospectivo 290 <= 300) com a
        // MESMA prova congelada: não revive.
        assert_eq!(
            b.evaluate_at(&tracks(2.0, 3, Layer::Low, 90.0), at(4))
                .level,
            super::DecodeLevel::FocusReduced,
            "prova velha republicada não conta"
        );
        // Prova nova: só a 1ª (se a velha tivesse revivido em
        // t+4, esta seria a 2ª e restauraria aqui).
        assert_eq!(
            b.evaluate_at(&tracks(2.0, 4, Layer::Low, 90.0), at(5))
                .level,
            super::DecodeLevel::FocusReduced,
            "só a 1ª prova nova conta"
        );
        assert_eq!(
            b.evaluate_at(&tracks(2.0, 5, Layer::Low, 90.0), at(6))
                .level,
            super::DecodeLevel::ThumbnailsPaused,
            "duas provas novas sustentam a recuperação"
        );
    }

    #[test]
    fn r6_consumed_probe_never_revives_after_absence() {
        use crate::media::encoder::Layer;
        // R6 (3): ausência temporária do foco zera streak e
        // baseline, mas NÃO desmarca a prova já consumida nem
        // nada abaixo do watermark da sessão. No retorno, a
        // baseline se restabelece numa amostra nova e provas
        // velhas republicadas nunca creditam de novo.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut b = super::DecodeBudgetTracker::new(500.0);
        let hot = vec![layered_cost("tela", true, 10.0, 60.0, Some(Layer::High), 1)];
        assert_eq!(
            b.evaluate_at(&hot, at(0)).level,
            super::DecodeLevel::FocusReduced
        );
        let baseline = vec![layered_cost("tela", true, 6.0, 30.0, Some(Layer::Low), 2)];
        assert_eq!(
            b.evaluate_at(&baseline, at(1)).level,
            super::DecodeLevel::FocusReduced
        );
        // Prova barata consumida: 1º crédito (seq 3).
        let probe = vec![layered_cost("tela", true, 2.0, 30.0, Some(Layer::Low), 3)];
        assert_eq!(
            b.evaluate_at(&probe, at(2)).level,
            super::DecodeLevel::FocusReduced
        );
        // Ausência: só a miniatura publica (foco explícito segue
        // "tela" pelo vínculo anterior).
        let absent = vec![layered_cost("web", false, 100.0 / 60.0, 60.0, None, 0)];
        assert_eq!(
            b.evaluate_at(&absent, at(3)).level,
            super::DecodeLevel::FocusReduced,
            "referência sobrevive à ausência"
        );
        // Retorno na carga da baseline antiga (seq 4, 6x30):
        // restabelece a baseline nela mesma, sem crédito.
        let back = vec![layered_cost("tela", true, 6.0, 30.0, Some(Layer::Low), 4)];
        let plan = b.evaluate_at(&back, at(4));
        assert_eq!(plan.level, super::DecodeLevel::FocusReduced);
        assert!((plan.prospective_total_ms_per_sec - 600.0).abs() < 0.001);
        // Prova nova barata sozinha não restaura: 1º crédito.
        let fresh = vec![layered_cost("tela", true, 2.0, 30.0, Some(Layer::Low), 5)];
        assert_eq!(
            b.evaluate_at(&fresh, at(5)).level,
            super::DecodeLevel::FocusReduced,
            "pequena prova nova sozinha não restaura"
        );
        // Republicar a velha seq 3 (abaixo do watermark 5, já
        // consumida antes da ausência) não é a 2ª fresca.
        assert_eq!(
            b.evaluate_at(&probe, at(6)).level,
            super::DecodeLevel::FocusReduced,
            "prova velha não revive após ausência"
        );
        let fresh2 = vec![layered_cost("tela", true, 2.0, 30.0, Some(Layer::Low), 6)];
        assert_eq!(
            b.evaluate_at(&fresh2, at(7)).level,
            super::DecodeLevel::ThumbnailsPaused,
            "segunda prova nova consecutiva recupera"
        );
    }

    #[test]
    fn low_baseline_after_absence_needs_an_unconsumed_sample() {
        use crate::media::encoder::Layer;

        for (entry_layer, old_cost) in [(Layer::High, 12.0), (Layer::High, 2.0), (Layer::Low, 20.0)]
        {
            let start = Instant::now();
            let at = |second| start + Duration::from_secs(second);
            let low = |cost, seq| {
                [layered_cost(
                    "tela",
                    true,
                    cost,
                    30.0,
                    Some(Layer::Low),
                    seq,
                )]
            };
            let mut budget = super::DecodeBudgetTracker::new(500.0);
            let entered = if entry_layer == Layer::High {
                [layered_cost("tela", true, 10.0, 60.0, Some(Layer::High), 1)]
            } else {
                low(old_cost, 1)
            };
            assert_eq!(
                budget.evaluate_at(&entered, at(0)).level,
                super::DecodeLevel::FocusReduced
            );

            let replay = if entry_layer == Layer::High {
                budget.evaluate_at(&low(6.0, 2), at(1));
                let sample = low(old_cost, 3);
                budget.evaluate_at(&sample, at(2));
                sample
            } else {
                entered
            };
            budget.evaluate_at(&[], at(3));
            let replayed = budget.evaluate_at(&replay, at(4));
            assert_eq!(replayed.level, super::DecodeLevel::FocusReduced);
            assert!(
                budget.low_baseline.is_none(),
                "baseline recycled {entry_layer:?} at {old_cost} ms"
            );

            budget.evaluate_at(&low(5.5, 4), at(5));
            assert_eq!(budget.low_baseline.as_ref().unwrap().sample_seq, 4);
            assert_eq!(
                budget.evaluate_at(&low(2.0, 5), at(6)).level,
                super::DecodeLevel::FocusReduced
            );
            assert_eq!(
                budget.evaluate_at(&low(2.0, 6), at(7)).level,
                super::DecodeLevel::ThumbnailsPaused
            );
        }
    }

    #[test]
    fn owner_removal_invalidates_in_transit_plan_without_republish() {
        use std::cell::Cell;
        let budget = super::SharedDecodeBudget::default();
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        let s3 = budget.begin_owner_session("w3:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        budget.publish("w1:", s1, vec![room_cost("w1", "tela", true, 220.0)]);
        budget.publish("w2:", s2, vec![room_cost("w2", "tela", false, 220.0)]);
        // Plano calculado antes da saída de w3 (não focado), ainda
        // em trânsito para aplicação pelas miniaturas.
        let in_transit = budget.publish("w3:", s3, vec![room_cost("w3", "tela", false, 220.0)]);
        assert_eq!(in_transit.level, super::DecodeLevel::ThumbnailsPaused);
        budget.remove_owner_session("w3:", s3);
        // A invalidação é imediata, sem republicar nada: o plano
        // pré-saída não aplica nem pelo dono restante válido.
        let applied = Cell::new(false);
        let ok = budget.apply_plan("w2:", s2, &in_transit, || applied.set(true));
        assert!(
            !ok && !applied.get(),
            "plano pré-saída rejeitado sem republish"
        );
        assert_eq!(
            budget.focus_key().as_deref(),
            Some("w1:tela"),
            "remoção de outro dono não perde o foco"
        );
        // A próxima publicação avalia a sala sem w3 e volta a valer.
        let fresh = budget.publish("w1:", s1, vec![room_cost("w1", "tela", true, 220.0)]);
        assert!(fresh.plan_seq > in_transit.plan_seq);
        let applied = Cell::new(false);
        assert!(budget.apply_plan("w2:", s2, &fresh, || applied.set(true)));
        assert!(applied.get());
        // Retirar dono não focado invalida do mesmo jeito.
        let in_transit2 = budget.publish("w2:", s2, vec![room_cost("w2", "tela", false, 220.0)]);
        budget.retire_owner("w2:");
        let applied = Cell::new(false);
        assert!(!budget.apply_plan("w1:", s1, &in_transit2, || applied.set(true)));
        assert!(!applied.get());
        assert_eq!(budget.focus_key().as_deref(), Some("w1:tela"));
    }

    #[test]
    fn focused_session_removal_keeps_focus_and_prospective_for_new_session() {
        use crate::media::encoder::Layer;
        use std::cell::Cell;
        let budget = super::SharedDecodeBudget::default();
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        budget.publish(
            "w2:",
            s2,
            vec![layered_cost("w2:tela", false, 100.0 / 60.0, 60.0, None, 0)],
        );
        let reduced = budget.publish(
            "w1:",
            s1,
            vec![layered_cost(
                "w1:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        assert_eq!(reduced.level, super::DecodeLevel::FocusReduced);
        // Desconexão do dono focado (mesma conexão vai reconectar):
        // o plano em trânsito aplicado pela miniatura é invalidado,
        // mas foco e referência prospectiva sobrevivem.
        budget.remove_owner_session("w1:", s1);
        assert_eq!(budget.focus_key().as_deref(), Some("w1:tela"));
        let applied = Cell::new(false);
        assert!(!budget.apply_plan("w2:", s2, &reduced, || applied.set(true)));
        assert!(!applied.get());
        // Sessão antiga não republica; a nova publica e reconquista.
        budget.publish(
            "w1:",
            s1,
            vec![layered_cost(
                "w1:tela",
                true,
                10.0,
                60.0,
                Some(Layer::High),
                1,
            )],
        );
        assert_eq!(budget.entry_count(), 1, "token morto não republica");
        let s1b = budget.begin_owner_session("w1:");
        let back = budget.publish(
            "w1:",
            s1b,
            vec![layered_cost(
                "w1:tela",
                true,
                6.0,
                30.0,
                Some(Layer::Low),
                2,
            )],
        );
        assert_eq!(back.level, super::DecodeLevel::FocusReduced);
        assert_eq!(back.focus_key.as_deref(), Some("w1:tela"));
        assert!(
            !back.paused_keys.contains(&"w1:tela".to_string()),
            "foco recuperado continua protegido"
        );
        assert_eq!(back.paused_keys, vec!["w2:tela".to_string()]);
        assert!(
            (back.prospective_total_ms_per_sec - 700.0).abs() < 0.001,
            "referência prospectiva sobrevive à reconexão: {}",
            back.prospective_total_ms_per_sec
        );
        // Remoção com token velho (no-op) não invalida plano fresco.
        budget.remove_owner_session("w1:", s1);
        let applied = Cell::new(false);
        assert!(budget.apply_plan("w2:", s2, &back, || applied.set(true)));
        assert!(applied.get());
    }

    #[test]
    fn explicit_focus_swap_is_atomic_in_both_publish_orders() {
        // Troca A→B: exatamente uma faixa protegida, não importa
        // quem publica primeiro depois da troca — a troca reescreve
        // a proteção das entradas já registradas sob o lock.
        let budget = super::SharedDecodeBudget::default();
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        let a_entries = || {
            vec![
                room_entry("w1:tela", 5.0, 60.0), // 300
                room_entry("w1:webcam", 1.0, 30.0),
            ]
        };
        let b_entries = || vec![room_entry("w2:tela", 5.0, 60.0)]; // 300 → soma 630
        budget.set_focus_key(Some("w1:tela".to_string()));
        budget.publish("w1:", sa, a_entries());
        let plan = budget.publish("w2:", sb, b_entries());
        assert_eq!(plan.level, super::DecodeLevel::ThumbnailsPaused);
        assert!(!plan.paused_keys.contains(&"w1:tela".to_string()));
        assert!(plan.paused_keys.contains(&"w2:tela".to_string()));
        let epoch_a = plan.focus_epoch;
        // Ordem 1: B publica primeiro logo após a troca. A entrada
        // antiga de A (`is_focus` já reescrito) perde a proteção
        // neste mesmo plano — nenhuma faixa dupla exposta.
        budget.set_focus_key(Some("w2:tela".to_string()));
        assert!(budget.focus_epoch() > epoch_a, "troca avança a época");
        let plan = budget.publish("w2:", sb, b_entries());
        assert_eq!(plan.focus_key.as_deref(), Some("w2:tela"));
        assert!(
            !plan.paused_keys.contains(&"w2:tela".to_string()),
            "B é a única protegida"
        );
        assert!(
            plan.paused_keys.contains(&"w1:tela".to_string()),
            "A perde a proteção sem esperar republicar"
        );
        let plan = budget.publish("w1:", sa, a_entries());
        assert!(!plan.paused_keys.contains(&"w2:tela".to_string()));
        assert!(plan.paused_keys.contains(&"w1:tela".to_string()));
        // Ordem 2: volta para A e A publica primeiro.
        budget.set_focus_key(Some("w1:tela".to_string()));
        let plan = budget.publish("w1:", sa, a_entries());
        assert!(!plan.paused_keys.contains(&"w1:tela".to_string()));
        assert!(
            plan.paused_keys.contains(&"w2:tela".to_string()),
            "B perde a proteção já na publicação de A"
        );
        // Troca idempotente: mesma chave não avança a época.
        let epoch = budget.focus_epoch();
        budget.set_focus_key(Some("w1:tela".to_string()));
        assert_eq!(budget.focus_epoch(), epoch);
    }

    #[test]
    fn retired_session_cannot_republish_but_new_session_can() {
        // Fechar/reconectar: depois da remoção, a conexão antiga
        // (token morto) não ressuscita entradas persistentes nem
        // avança o tracker; uma nova sessão do mesmo dono publica
        // normalmente e reconquista o foco visual retido.
        let budget = super::SharedDecodeBudget::default();
        let s1 = budget.begin_owner_session("w1:");
        let s2 = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        budget.publish("w2:", s2, vec![room_entry("w2:tela", 4.0, 60.0)]);
        let hot = budget.publish(
            "w1:",
            s1,
            vec![
                room_entry("w1:tela", 4.0, 60.0),
                room_entry("w1:webcam", 4.0, 60.0),
            ],
        );
        assert_eq!(hot.level, super::DecodeLevel::ThumbnailsPaused); // 720
        // Fim da sessão (reconexão do mesmo watch): entradas fora,
        // foco explícito retido para a próxima sessão reivindicá-lo.
        budget.remove_owner_session("w1:", s1);
        assert_eq!(budget.entry_count(), 1);
        assert_eq!(budget.focus_key().as_deref(), Some("w1:tela"));
        let stale = budget.publish(
            "w1:",
            s1,
            vec![
                room_entry("w1:tela", 4.0, 60.0),
                room_entry("w1:webcam", 4.0, 60.0),
            ],
        );
        assert_eq!(budget.entry_count(), 1, "sessão morta não republica");
        // O plano devolvido é só uma espiada no registro atual: o
        // tracker NÃO avançou (segue no nível anterior até uma
        // publicação válida reavaliar a soma — 240 ms/s agora).
        assert_eq!(stale.level, super::DecodeLevel::ThumbnailsPaused);
        // Nova sessão do mesmo dono: publica e o foco retido vale.
        let s1b = budget.begin_owner_session("w1:");
        assert_ne!(s1b, s1);
        let back = budget.publish(
            "w1:",
            s1b,
            vec![
                room_entry("w1:tela", 4.0, 60.0),
                room_entry("w1:webcam", 4.0, 60.0),
            ],
        );
        assert_eq!(back.level, super::DecodeLevel::ThumbnailsPaused);
        assert!(!back.paused_keys.contains(&"w1:tela".to_string()));
        assert!(back.paused_keys.contains(&"w1:webcam".to_string()));
        // Drop do watch aposenta o dono: foco reivindicado some e
        // nem a sessão então vigente republica.
        budget.retire_owner("w1:");
        assert_eq!(budget.focus_key(), None);
        assert_eq!(budget.entry_count(), 1);
        budget.publish("w1:", s1b, vec![room_entry("w1:tela", 4.0, 60.0)]);
        assert_eq!(budget.entry_count(), 1, "dono aposentado não republica");
        // Token inexistente idem.
        budget.publish("w9:", 77, vec![room_entry("w9:tela", 4.0, 60.0)]);
        assert_eq!(budget.entry_count(), 1);
    }

    #[test]
    fn begin_after_retire_never_reactivates_account_or_focus() {
        // Stop + retire (drop do watch) correndo na frente do
        // `begin_owner_session` da thread moribunda: a conta não
        // reativa e a seleção de outro watch fica intacta.
        let budget = super::SharedDecodeBudget::default();
        let s2 = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w2:tela".to_string()));
        budget.publish("w2:", s2, vec![room_entry("w2:tela", 4.0, 60.0)]);
        budget.retire_owner("w1:");
        assert_eq!(budget.begin_owner_session("w1:"), 0, "token inválido");
        budget.publish("w1:", 0, vec![room_entry("w1:tela", 4.0, 60.0)]);
        assert_eq!(budget.entry_count(), 1, "conta morta não volta");
        assert_eq!(budget.focus_key().as_deref(), Some("w2:tela"));
        // Fim de sessão (reconexão do mesmo watch) NÃO aposenta:
        // a próxima sessão do dono continua válida.
        budget.remove_owner_session("w2:", s2);
        assert_ne!(budget.begin_owner_session("w2:"), 0);
    }

    #[test]
    fn periodic_paused_zero_fps_entries_do_not_flap_recovery() {
        // Entradas periódicas reais: faixa pausada não decodifica,
        // logo publica fps 0. Sob a MESMA carga o nível não pode
        // alternar pausa/retomada: o custo retido (último fps real)
        // mantém a soma quente e nenhum crédito de recuperação é
        // fabricado pela própria pausa. Com carga genuinamente
        // menor, a histerese recupera um degrau por vez.
        let budget = super::SharedDecodeBudget::default();
        let sa = budget.begin_owner_session("w1:");
        let sb = budget.begin_owner_session("w2:");
        budget.set_focus_key(Some("w1:tela".to_string()));
        // decode_ms tal que, a 60 fps, cada faixa custa 220 ms/s.
        let hot_a = |paused_webcam: bool| {
            vec![
                room_entry("w1:tela", 220.0 / 60.0, 60.0),
                room_entry(
                    "w1:webcam",
                    220.0 / 60.0,
                    if paused_webcam { 0.0 } else { 60.0 },
                ),
            ]
        };
        let hot_b = |paused: bool| {
            vec![
                room_entry("w2:tela", 220.0 / 60.0, if paused { 0.0 } else { 60.0 }),
                room_entry("w2:webcam", 220.0 / 60.0, if paused { 0.0 } else { 60.0 }),
            ]
        };
        budget.publish("w1:", sa, hot_a(false));
        let hot = budget.publish("w2:", sb, hot_b(false)); // 880 ms/s
        assert_eq!(hot.level, super::DecodeLevel::ThumbnailsPaused);
        assert_eq!(hot.paused_keys.len(), 3);
        // Ciclos seguintes sob a mesma carga: pausadas com fps 0.
        for _ in 0..6 {
            budget.publish("w1:", sa, hot_a(true));
            let plan = budget.publish("w2:", sb, hot_b(true));
            assert_eq!(
                plan.level,
                super::DecodeLevel::ThumbnailsPaused,
                "sem alternância pausa/retomada sob a mesma carga"
            );
            assert_eq!(plan.paused_keys.len(), 3);
            assert!((plan.total_ms_per_sec - 880.0).abs() < 0.001);
        }
        // Carga menor de verdade (decode_ms /4 em todas; as pausadas
        // seguem fps 0 e faturam pelo fps retido): 55x4 = 220 <= 300.
        let cool_a = |paused_webcam: bool| {
            vec![
                room_entry("w1:tela", 55.0 / 60.0, 60.0),
                room_entry(
                    "w1:webcam",
                    55.0 / 60.0,
                    if paused_webcam { 0.0 } else { 60.0 },
                ),
            ]
        };
        let cool_b = |paused: bool| {
            vec![
                room_entry("w2:tela", 55.0 / 60.0, if paused { 0.0 } else { 60.0 }),
                room_entry("w2:webcam", 55.0 / 60.0, if paused { 0.0 } else { 60.0 }),
            ]
        };
        budget.publish("w1:", sa, cool_a(true));
        let c1 = budget.publish("w2:", sb, cool_b(true));
        assert_eq!(c1.level, super::DecodeLevel::ThumbnailsPaused, "1ª ok");
        budget.publish("w1:", sa, cool_a(true));
        let c2 = budget.publish("w2:", sb, cool_b(true));
        assert_eq!(c2.level, super::DecodeLevel::Normal, "recuperou");
        assert!(c2.paused_keys.is_empty());
        // Retomadas decodificando na carga menor: fica normal.
        budget.publish("w1:", sa, cool_a(false));
        let resumed = budget.publish("w2:", sb, cool_b(false));
        assert_eq!(resumed.level, super::DecodeLevel::Normal);
    }

    #[test]
    fn cpu_meter_samples_are_finite() {
        let mut meter = super::CpuMeter::new();
        let first = meter.sample();
        assert!(first.is_finite() && first >= 0.0);
        let second = meter.sample();
        assert!(second.is_finite() && second >= 0.0);
    }

    // ---- Primeira imagem e retomada (objetivo 1.4, testes primeiro) ----
    // Nenhum código de produção neste bloco (pct fica intacto). O seam
    // mínimo esperado da implementação, dono único no Ctx do viewer
    // (Arc<Mutex<FrameLatencyTracker>>, com started() em Watch::start,
    // frame_delivered() apenas na entrega do decode_loop e disconnected()
    // no watch_loop ao consumir a queda após uma entrega), é:
    //
    //   pub(crate) struct FrameLatencyTracker { /* privado */ }
    //   impl FrameLatencyTracker {
    //       pub(crate) fn new() -> Self;
    //       pub(crate) fn started(&mut self, at: Instant);
    //       pub(crate) fn frame_delivered(&mut self, at: Instant);
    //       pub(crate) fn disconnected(&mut self, at: Instant);
    //       pub(crate) fn entry_latency(&self) -> Option<Duration>;
    //       pub(crate) fn resume_latency(&self) -> Option<Duration>;
    //       pub(crate) fn has_delivered(&self) -> bool;
    //   }
    //
    // Semântica fixada: não há método para ICE Connected nem para o primeiro
    // pacote H.264 — só frame_delivered completa a latência de entrada
    // (started -> primeiro entregue, uma única vez). disconnected() antes da
    // primeira entrega não arma retomada; disconnected() repetido sem quadro
    // entre elas não move o relógio (vale a primeira queda). A retomada
    // (queda -> próximo entregue) é métrica separada e não sobrescreve a de
    // entrada; entrega sem started deixa entry_latency None, mas resume.
    // A validação nativa da etapa 2.3 medirá assim: carimbo de entrada na
    // abertura do Watch pelo convite (antes do dono transmitir), primeira
    // imagem no frame_delivered que tira o slot de None, depois parada e
    // reinício da sessão do dono com o mesmo convite sem reentrada do
    // usuário — retomada do disconnected() da queda até o frame_delivered
    // da nova sessão, lendo entry_latency()/resume_latency() do tracker.

    #[test]
    fn entry_latency_completes_once_on_first_delivered_frame() {
        let t0 = Instant::now();
        let at = |millis: u64| t0 + Duration::from_millis(millis);
        let mut tracker = super::FrameLatencyTracker::new();
        assert_eq!(tracker.entry_latency(), None);
        assert_eq!(tracker.resume_latency(), None);
        assert!(!tracker.has_delivered());
        tracker.started(at(0));
        // ICE conectado e primeiro pacote H.264 já passaram neste ponto;
        // sem frame_delivered, a primeira imagem ainda não foi medida.
        assert_eq!(tracker.entry_latency(), None);
        tracker.frame_delivered(at(900));
        assert_eq!(tracker.entry_latency(), Some(Duration::from_millis(900)));
        assert!(tracker.has_delivered());
        tracker.frame_delivered(at(950));
        assert_eq!(
            tracker.entry_latency(),
            Some(Duration::from_millis(900)),
            "latência de entrada é a do primeiro quadro, não do último"
        );
    }

    #[test]
    fn resume_latency_is_distinct_from_entry_and_keeps_first_drop() {
        let t0 = Instant::now();
        let at = |millis: u64| t0 + Duration::from_millis(millis);
        let mut tracker = super::FrameLatencyTracker::new();
        tracker.started(at(0));
        tracker.frame_delivered(at(1_000));
        assert_eq!(tracker.entry_latency(), Some(Duration::from_secs(1)));
        tracker.disconnected(at(10_000));
        assert_eq!(tracker.resume_latency(), None);
        assert_eq!(tracker.entry_latency(), Some(Duration::from_secs(1)));
        tracker.frame_delivered(at(14_500));
        assert_eq!(tracker.resume_latency(), Some(Duration::from_millis(4_500)));
        assert_eq!(tracker.entry_latency(), Some(Duration::from_secs(1)));
        // Quadro comum seguinte não move a retomada já medida.
        tracker.frame_delivered(at(16_000));
        assert_eq!(tracker.resume_latency(), Some(Duration::from_millis(4_500)));
        // Nova queda seguida de tentativa frustrada (outro disconnected sem
        // quadro no meio): a retomada começa na primeira queda.
        tracker.disconnected(at(20_000));
        tracker.disconnected(at(23_000));
        tracker.frame_delivered(at(24_000));
        assert_eq!(tracker.resume_latency(), Some(Duration::from_secs(4)));
        assert_eq!(tracker.entry_latency(), Some(Duration::from_secs(1)));
    }

    #[test]
    fn disconnect_before_first_frame_does_not_arm_resume() {
        let t0 = Instant::now();
        let at = |millis: u64| t0 + Duration::from_millis(millis);
        let mut tracker = super::FrameLatencyTracker::new();
        tracker.started(at(0));
        // Falha de ICE antes de qualquer imagem não é uma "queda" de vídeo.
        tracker.disconnected(at(2_000));
        tracker.frame_delivered(at(5_000));
        assert_eq!(tracker.entry_latency(), Some(Duration::from_secs(5)));
        assert_eq!(tracker.resume_latency(), None);
        tracker.disconnected(at(9_000));
        tracker.frame_delivered(at(10_000));
        assert_eq!(tracker.resume_latency(), Some(Duration::from_secs(1)));
        // Entrega sem started (produção sempre chama started em Watch::start):
        // entrada fica desconhecida, mas a retomada continua mensurável.
        let mut tracker = super::FrameLatencyTracker::new();
        tracker.frame_delivered(at(100));
        assert_eq!(tracker.entry_latency(), None);
        assert!(tracker.has_delivered());
        tracker.disconnected(at(300));
        tracker.frame_delivered(at(800));
        assert_eq!(tracker.resume_latency(), Some(Duration::from_millis(500)));
    }

    // ---- Pressão de decode sustentada (1.4): relógio sintético ----
    // >14 ms por 2 s ativa; <11 ms por 10 s limpa. Igualdade não conta
    // para nenhum lado; lacuna/ausência zera as janelas sem alternar o
    // estado; reset de sessão rearma do zero.

    fn pressure_tracker_1_4() -> (super::DecodePressureTracker, Instant) {
        (super::DecodePressureTracker::new(), Instant::now())
    }

    fn above_ms() -> Duration {
        Duration::from_millis(15)
    }

    fn below_ms() -> Duration {
        Duration::from_millis(10)
    }

    /// Alimenta amostras a cada 100 ms de `from_ms` até `to_ms` (inclusivo).
    fn feed_1_4(
        t: &mut super::DecodePressureTracker,
        t0: Instant,
        cost: Duration,
        from_ms: u64,
        to_ms: u64,
    ) -> Option<bool> {
        let mut edge = None;
        let mut ms = from_ms;
        while ms <= to_ms {
            edge = t.on_sample(Some(cost), t0 + Duration::from_millis(ms));
            ms += 100;
        }
        edge
    }

    #[test]
    fn decode_pressure_activates_only_after_2s_strictly_above_14ms() {
        let (mut t, t0) = pressure_tracker_1_4();
        assert!(!t.active());
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 0, 1_900), None);
        assert!(!t.active(), "1,9 s acima ainda não ativa");
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(1_999)),
            None
        );
        assert!(!t.active());
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_secs(2)),
            Some(true),
            "exatamente 2 s de amostras acima ativa na borda"
        );
        assert!(t.active());
        // Sem nova borda enquanto a pressão continua.
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 2_100, 3_000), None);
        assert!(t.active());
        assert_eq!(t.last_cost(), Some(above_ms()));
    }

    #[test]
    fn decode_pressure_equality_never_counts_on_either_side() {
        let (mut t, t0) = pressure_tracker_1_4();
        // Exatamente 14 ms para sempre: nunca ativa.
        assert_eq!(
            feed_1_4(&mut t, t0, Duration::from_millis(14), 0, 5_000),
            None
        );
        assert!(!t.active());
        // Uma amostra em 14 ms no meio quebra a janela "acima" em curso.
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 5_100, 6_000), None);
        assert_eq!(
            t.on_sample(
                Some(Duration::from_millis(14)),
                t0 + Duration::from_millis(6_100)
            ),
            None
        );
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 6_200, 8_100), None);
        assert!(!t.active(), "a igualdade zerou a janela: só 1,9 s novos");
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(8_200)),
            Some(true)
        );
        // Recuperação: exatamente 11 ms não conta como "abaixo" e quebra
        // a janela de recuperação em curso.
        assert_eq!(feed_1_4(&mut t, t0, below_ms(), 8_300, 13_300), None);
        assert_eq!(
            t.on_sample(
                Some(Duration::from_millis(11)),
                t0 + Duration::from_millis(13_400)
            ),
            None
        );
        assert_eq!(feed_1_4(&mut t, t0, below_ms(), 13_500, 23_400), None);
        assert!(t.active(), "9,9 s novos após a igualdade ainda não limpam");
        assert_eq!(
            t.on_sample(Some(below_ms()), t0 + Duration::from_millis(23_500)),
            Some(false),
            "10 s estritos abaixo de 11 ms limpam na borda"
        );
        assert!(!t.active());
    }

    #[test]
    fn decode_pressure_clears_only_after_10s_strictly_below_11ms() {
        let (mut t, t0) = pressure_tracker_1_4();
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 0, 2_000), Some(true));
        assert!(t.active());
        // Faixa neutra (11..=14) não limpa nem avança a recuperação.
        assert_eq!(
            feed_1_4(&mut t, t0, Duration::from_millis(12), 2_100, 4_000),
            None
        );
        assert!(t.active());
        assert_eq!(feed_1_4(&mut t, t0, below_ms(), 4_100, 14_000), None);
        assert!(t.active(), "9,9 s abaixo ainda não limpam");
        assert_eq!(
            t.on_sample(Some(below_ms()), t0 + Duration::from_millis(14_100)),
            Some(false),
            "10 s estritos abaixo limpam exatamente na borda"
        );
        assert!(!t.active());
        // Depois de limpa, abaixo de novo não gera borda.
        assert_eq!(feed_1_4(&mut t, t0, below_ms(), 14_200, 15_000), None);
    }

    #[test]
    fn decode_pressure_oscillation_around_thresholds_restarts_windows() {
        let (mut t, t0) = pressure_tracker_1_4();
        // Acima, neutro, acima: a neutra zera a janela — oscilar em torno
        // de 14/11 ms nunca sustenta 2 s contínuos.
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 0, 1_500), None);
        assert_eq!(
            t.on_sample(
                Some(Duration::from_millis(12)),
                t0 + Duration::from_millis(1_600)
            ),
            None
        );
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 1_700, 3_600), None);
        assert!(!t.active(), "só 1,9 s contínuos após a oscilação");
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(3_700)),
            Some(true)
        );
        // Na recuperação, uma amostra alta no meio zera os 10 s abaixo.
        assert_eq!(feed_1_4(&mut t, t0, below_ms(), 3_800, 8_800), None);
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(8_900)),
            None
        );
        assert_eq!(feed_1_4(&mut t, t0, below_ms(), 9_000, 18_900), None);
        assert!(t.active(), "9,9 s novos após a nova alta não limpam");
        assert_eq!(
            t.on_sample(Some(below_ms()), t0 + Duration::from_millis(19_000)),
            Some(false)
        );
    }

    #[test]
    fn decode_pressure_gap_and_absence_reset_windows_but_keep_state() {
        let (mut t, t0) = pressure_tracker_1_4();
        // Ausência total de quadro/amostra: nada ativa, nada limpa.
        t.tick(t0 + Duration::from_secs(60));
        assert!(!t.active());
        assert_eq!(t.on_sample(None, t0 + Duration::from_secs(60)), None);
        assert!(!t.active());
        assert_eq!(t.last_cost(), None, "amostra inválida não refresca nada");
        // Lacuna > idade máxima entre amostras válidas: a janela recomeça
        // na amostra nova, sem completar os 2 s sobre o buraco.
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 60_100, 61_000), None);
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(62_500)),
            None,
            "lacuna de 1,5 s reiniciou a janela nesta amostra"
        );
        assert!(!t.active());
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 62_600, 64_400), None);
        assert!(!t.active(), "1,9 s desde o reinício ainda não ativa");
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(64_500)),
            Some(true)
        );
        // Pressão ativa + ausência longa: continua ativa (silêncio não é
        // prova de recuperação) e a janela de recuperação recomeça.
        assert_eq!(feed_1_4(&mut t, t0, below_ms(), 64_600, 69_600), None);
        t.tick(t0 + Duration::from_millis(75_000));
        assert!(t.active(), "tick expirado não limpa a pressão");
        assert_eq!(feed_1_4(&mut t, t0, below_ms(), 75_100, 85_000), None);
        assert!(t.active(), "9,9 s de amostras novas não bastam");
        assert_eq!(
            t.on_sample(Some(below_ms()), t0 + Duration::from_millis(85_100)),
            Some(false)
        );
    }

    #[test]
    fn decode_pressure_tick_expiry_and_invalid_samples_do_not_progress() {
        let (mut t, t0) = pressure_tracker_1_4();
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 0, 1_000), None);
        // Quadro sem segmento válido no meio: ignorado (não conta, não
        // quebra a continuidade por si só).
        assert_eq!(t.on_sample(None, t0 + Duration::from_millis(1_100)), None);
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(1_200)),
            None
        );
        // Tick após >1 s sem amostra válida expira a janela em curso.
        t.tick(t0 + Duration::from_millis(2_300));
        assert!(!t.active());
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 2_400, 4_300), None);
        assert!(!t.active(), "janela reiniciada pelo tick: 1,9 s não bastam");
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(4_400)),
            Some(true)
        );
    }

    #[test]
    fn decode_pressure_reset_rearms_from_scratch() {
        let (mut t, t0) = pressure_tracker_1_4();
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 0, 2_000), Some(true));
        assert!(t.active());
        t.reset();
        assert!(!t.active(), "reset de sessão limpa a pressão na hora");
        assert_eq!(t.last_cost(), None);
        // Sessão nova precisa re-ganhar os 2 s completos.
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 2_100, 4_000), None);
        assert!(!t.active());
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(4_100)),
            Some(true)
        );
        // Reset com janela em curso também a descarta.
        let (mut t, t0) = pressure_tracker_1_4();
        assert_eq!(feed_1_4(&mut t, t0, above_ms(), 0, 1_900), None);
        t.reset();
        assert_eq!(
            t.on_sample(Some(above_ms()), t0 + Duration::from_millis(2_000)),
            None,
            "sem o reset, esta amostra completaria os 2 s"
        );
        assert!(!t.active());
    }
}
