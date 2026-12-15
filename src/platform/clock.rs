//! Monotonic clock in 100 ns units: the timebase of capture timestamps, RTP pacing and A/V sync.

/// Monotonic time in 100 ns units. Windows: `QueryPerformanceCounter` (same clock as WGC's
/// `SystemRelativeTime`); Linux: `CLOCK_MONOTONIC`.
#[cfg(windows)]
pub fn now_100ns() -> i64 {
    use std::sync::OnceLock;
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    static FREQ: OnceLock<i64> = OnceLock::new();
    let f = *FREQ.get_or_init(|| {
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1)
    });
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    (c as i128 * 10_000_000 / f as i128) as i64
}

#[cfg(target_os = "linux")]
pub fn now_100ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid out-pointer; CLOCK_MONOTONIC always exists on Linux.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    // Casts: `time_t`/`c_long` are narrower than i64 on 32-bit Linux.
    #[allow(clippy::unnecessary_cast)]
    {
        ts.tv_sec as i64 * 10_000_000 + ts.tv_nsec as i64 / 100
    }
}

/// Seconds since the Unix epoch (0 if the system clock is before it). Shared by config,
/// relay topics/timestamps and community message timestamps.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn clock_is_monotonic_and_ticks_in_100ns() {
        let a = super::now_100ns();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = super::now_100ns();
        assert!(b > a);
        // 20 ms = 200_000 ticks; allow generous scheduler slack.
        assert!((150_000..5_000_000).contains(&(b - a)), "{}", b - a);
    }

    #[test]
    fn now_secs_is_current_unix_time() {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let got = super::now_secs();
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(got > 0);
        assert!(
            (before..=after).contains(&got),
            "{before} <= {got} <= {after}"
        );
    }
}
