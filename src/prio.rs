//! Thread priority and active-session timer resolution: the game always wins (PRD §3).

use std::sync::atomic::{AtomicUsize, Ordering};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

static HIGH_RES_USERS: AtomicUsize = AtomicUsize::new(0);

/// RAII guard for 1 ms Windows timer resolution. Held ONLY while actively streaming, watching, or
/// in a voice call — never when idle in the tray — so `recv_timeout` and WebRTC pacing fire on
/// 1 ms boundaries instead of Windows' default 15.6 ms quantum.
pub struct HighResTimer;

impl HighResTimer {
    pub fn acquire() -> Self {
        if HIGH_RES_USERS.fetch_add(1, Ordering::AcqRel) == 0 {
            unsafe {
                let _ = timeBeginPeriod(1);
            }
        }
        Self
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if HIGH_RES_USERS.fetch_sub(1, Ordering::AcqRel) == 1 {
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

pub fn below_normal(_role: &str) {
    // MMCSS was considered (PRD §7) but its "Capture" task boosts priority above normal, which
    // competes with the game; plain BELOW_NORMAL is what we want. The GPU encoder block does the work.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}
