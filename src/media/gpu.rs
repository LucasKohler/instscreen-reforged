//! Portable geometry helpers shared by every GPU/convert backend.

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Letterbox destination rect `(dx, dy, dw, dh)` inside `out_w × out_h`, even-aligned for NV12.
pub(crate) fn letterbox_rect(in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> (i32, i32, i32, i32) {
    let scale = f64::min(out_w as f64 / in_w as f64, out_h as f64 / in_h as f64);
    let dw = (((in_w as f64 * scale) as i32) & !1)
        .max(2)
        .min(out_w as i32);
    let dh = (((in_h as f64 * scale) as i32) & !1)
        .max(2)
        .min(out_h as i32);
    let (dx, dy) = (
        ((out_w as i32 - dw) / 2) & !1,
        ((out_h as i32 - dh) / 2) & !1,
    );
    (dx, dy, dw, dh)
}

/// Output size for a target height, keeping the source aspect, rounded to even numbers (>= 2).
pub fn fit_size(src_w: u32, src_h: u32, target_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || target_h == 0 {
        return (2, 2);
    }
    let h = target_h.min(src_h).max(2);
    let w = ((src_w as u64 * h as u64) / src_h as u64) as u32;
    ((w & !1).max(2), (h & !1).max(2))
}

#[cfg(test)]
mod tests {
    #[test]
    fn fit() {
        assert_eq!(super::fit_size(2560, 1440, 1080), (1920, 1080));
        assert_eq!(super::fit_size(1920, 1080, 1440), (1920, 1080));
        assert_eq!(super::fit_size(3440, 1440, 720), (1720, 720));
        assert_eq!(super::fit_size(1001, 563, 720), (1000, 562));
    }
}
