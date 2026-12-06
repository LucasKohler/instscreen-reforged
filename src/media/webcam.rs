//! Portable webcam mode selection.

/// Picks the largest webcam mode up to 1080p (then highest fps), or the smallest mode if all exceed 1080p.
#[cfg(any(windows, target_os = "linux", test))] // Windows + Linux backends (and tests)
pub(crate) fn pick_best_mode(modes: &[(u64, u32)]) -> Option<usize> {
    let mut best_hd: Option<((u64, u32), usize)> = None;
    let mut smallest: Option<((u64, u32), usize)> = None;
    for (idx, &(area, fps)) in modes.iter().enumerate() {
        if area <= 1920 * 1080 {
            if best_hd.as_ref().is_none_or(|(k, _)| (area, fps) > *k) {
                best_hd = Some(((area, fps), idx));
            }
        } else if smallest.as_ref().is_none_or(|(k, _)| area < k.0) {
            smallest = Some(((area, fps), idx));
        }
    }
    best_hd.or(smallest).map(|(_, idx)| idx)
}
