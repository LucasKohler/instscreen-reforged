//! Thread priority: the game always wins (PRD §3).

use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

pub fn below_normal(_role: &str) {
    // MMCSS was considered (PRD §7) but its "Capture" task boosts priority above normal, which
    // competes with the game; plain BELOW_NORMAL is what we want. The GPU encoder block does the work.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}
