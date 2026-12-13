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
