//! Per-second stats for METRICS.md (`--stats-csv`). One line per second.

use std::fs::File;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;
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
    pub target_kbps: u32,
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
                    "t_s,fps_captured,fps_encoded,dropped_total,encode_ms_p50,encode_ms_p99,kbps,target_kbps,cpu_pct,ram_mb,peers"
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
                "{:.1},{:.1},{:.1},{},{:.2},{:.2},{:.0},{},{:.2},{:.1},{}",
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
                snap.peers
            );
        }
        *s.last.lock().unwrap() = snap.clone();
        snap
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pct() {
        let mut v = vec![5.0, 1.0, 3.0, 2.0, 4.0];
        assert_eq!(super::percentile(&mut v, 0.5), 3.0);
        assert_eq!(super::percentile(&mut v, 0.99), 5.0);
        assert_eq!(super::percentile(&mut [], 0.5), 0.0);
    }
}
