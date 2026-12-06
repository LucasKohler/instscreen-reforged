//! Pure pieces of the Linux video decoder: backend selection, the GStreamer launch string, the
//! failure-streak state machine and the NV12 plane copy.

use crate::media::encoder::nals;
use anyhow::{Result, bail};

/// Which engine turns H.264 access units into pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecBackend {
    /// GStreamer `vah264dec` (VA-API hardware decode, output downloaded to system memory).
    Vaapi,
    /// The bundled Cisco OpenH264 (software).
    OpenH264,
}

impl DecBackend {
    pub fn display_name(&self) -> &'static str {
        match self {
            DecBackend::Vaapi => "VA-API H.264 (vah264dec)",
            DecBackend::OpenH264 => "OpenH264 (software)",
        }
    }
}

/// `INSTSCREEN_DECODER` override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecOverride {
    Auto,
    OpenH264,
    Vaapi,
}

impl DecOverride {
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("openh264" | "software" | "sw") => DecOverride::OpenH264,
            Some("vaapi" | "va") => DecOverride::Vaapi,
            _ => DecOverride::Auto,
        }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("INSTSCREEN_DECODER").ok().as_deref())
    }
}

/// Picks the backend: an explicit `openh264` wins; otherwise VA when `vah264dec` exists.
pub fn select_decoder(ov: DecOverride, has_vah264dec: bool) -> DecBackend {
    match ov {
        DecOverride::OpenH264 => DecBackend::OpenH264,
        DecOverride::Vaapi | DecOverride::Auto if has_vah264dec => DecBackend::Vaapi,
        DecOverride::Vaapi | DecOverride::Auto => DecBackend::OpenH264,
    }
}

/// Decode pipeline for `vah264dec`. The raw-video caps filter has no memory feature, which keeps
/// the output in system memory (the decoder downloads from VA surfaces itself).
pub const VA_DECODE_LAUNCH: &str = "appsrc name=src is-live=true format=time block=false \
     caps=video/x-h264,stream-format=byte-stream,alignment=au ! \
     h264parse ! vah264dec name=dec ! video/x-raw,format=NV12 ! \
     appsink name=out sync=false max-buffers=8 drop=false";

/// True when the access unit contains an IDR slice (NAL type 5).
pub fn has_idr(au: &[u8]) -> bool {
    nals(au).any(|(t, _)| t == 5)
}

/// Consecutive failures (bus errors, or an IDR that produced nothing) tolerated before the VA
/// decoder is abandoned for good.
pub const MAX_VA_FAILURES: u32 = 3;

/// Tracks the VA failure streak. A decoded picture resets it.
#[derive(Debug, Default)]
pub struct FailTracker {
    streak: u32,
}

impl FailTracker {
    pub fn ok(&mut self) {
        self.streak = 0;
    }

    /// Records a failure; true when the streak reached [`MAX_VA_FAILURES`] and the caller must
    /// switch to the software decoder.
    pub fn fail(&mut self) -> bool {
        self.streak = self.streak.saturating_add(1);
        self.streak >= MAX_VA_FAILURES
    }
}

/// Copies the visible `w x h` NV12 picture out of strided source planes into `out`, producing
/// the layout the renderer expects: a Y plane of `stride * rows` bytes followed by the
/// interleaved UV plane of `stride * rows / 2`. `stride` / `rows` are `w` / `h` rounded up to
/// even (odd sizes keep a zero luma / neutral chroma padding column or row). Source padding
/// (strides larger than `w`, coded height larger than `h`) is skipped. Returns `(stride, rows)`.
/// Never reads past the slices: a plane too short for the picture is an error.
pub fn copy_nv12_planes(
    src_y: &[u8],
    y_stride: usize,
    src_uv: &[u8],
    uv_stride: usize,
    w: usize,
    h: usize,
    out: &mut Vec<u8>,
) -> Result<(usize, usize)> {
    out.clear();
    if w == 0 || h == 0 || w > (1 << 15) || h > (1 << 15) {
        bail!("dimensões inválidas {w}x{h}");
    }
    let stride = (w + 1) & !1;
    let rows = (h + 1) & !1;
    let ch = rows / 2;
    if y_stride < w || uv_stride < stride {
        bail!("stride menor que a largura");
    }
    // The last row of each plane only needs its visible bytes.
    let y_need = (h - 1) * y_stride + w;
    let uv_need = (ch - 1) * uv_stride + stride;
    if src_y.len() < y_need || src_uv.len() < uv_need {
        bail!("planos NV12 curtos demais para {w}x{h}");
    }
    out.resize(stride * rows * 3 / 2, 0);
    let (yp, uvp) = out.split_at_mut(stride * rows);
    for r in 0..h {
        yp[r * stride..r * stride + w].copy_from_slice(&src_y[r * y_stride..r * y_stride + w]);
    }
    for r in 0..ch {
        uvp[r * stride..(r + 1) * stride]
            .copy_from_slice(&src_uv[r * uv_stride..r * uv_stride + stride]);
    }
    Ok((stride, rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn override_parsing() {
        assert_eq!(DecOverride::parse(None), DecOverride::Auto);
        assert_eq!(
            DecOverride::parse(Some(" OpenH264 ")),
            DecOverride::OpenH264
        );
        assert_eq!(DecOverride::parse(Some("vaapi")), DecOverride::Vaapi);
        assert_eq!(DecOverride::parse(Some("nonsense")), DecOverride::Auto);
    }

    #[test]
    fn backend_selection() {
        use DecOverride as O;
        assert_eq!(select_decoder(O::Auto, true), DecBackend::Vaapi);
        assert_eq!(select_decoder(O::Auto, false), DecBackend::OpenH264);
        assert_eq!(select_decoder(O::Vaapi, true), DecBackend::Vaapi);
        assert_eq!(select_decoder(O::Vaapi, false), DecBackend::OpenH264);
        assert_eq!(select_decoder(O::OpenH264, true), DecBackend::OpenH264);
    }

    #[test]
    fn launch_string_keeps_system_memory_nv12() {
        assert!(VA_DECODE_LAUNCH.contains("vah264dec name=dec ! video/x-raw,format=NV12 !"));
        assert!(VA_DECODE_LAUNCH.contains("h264parse"));
        assert!(VA_DECODE_LAUNCH.contains("appsink name=out sync=false"));
    }

    #[test]
    fn idr_detection() {
        assert!(has_idr(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 9]));
        assert!(!has_idr(&[0, 0, 0, 1, 0x41, 9, 9]));
        assert!(!has_idr(&[]));
    }

    #[test]
    fn fail_tracker_trips_at_limit_and_resets() {
        let mut t = FailTracker::default();
        assert!(!t.fail());
        assert!(!t.fail());
        t.ok();
        assert!(!t.fail());
        assert!(!t.fail());
        assert!(t.fail());
    }

    #[test]
    fn copies_padded_picture_exactly() {
        // 4x2 visible, Y stride 6 and 4 coded rows, UV stride 8.
        let y = [
            1, 2, 3, 4, 9, 9, 5, 6, 7, 8, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9,
        ];
        let uv = [10, 20, 11, 21, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9];
        let mut out = vec![7; 3];
        let (s, r) = copy_nv12_planes(&y, 6, &uv, 8, 4, 2, &mut out).unwrap();
        assert_eq!((s, r), (4, 2));
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 11, 21]);
    }

    #[test]
    fn odd_size_is_padded_and_short_planes_error() {
        let y = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        let uv = [50, 60, 51, 61, 70, 80, 71, 81];
        let mut out = Vec::new();
        let (s, r) = copy_nv12_planes(&y, 3, &uv, 4, 3, 3, &mut out).unwrap();
        assert_eq!((s, r), (4, 4));
        assert_eq!(&out[..4], &[1, 2, 3, 0]);
        assert_eq!(&out[12..16], &[0; 4]);
        assert_eq!(&out[16..20], &[50, 60, 51, 61]);
        assert_eq!(&out[20..24], &[70, 80, 71, 81]);
        assert!(copy_nv12_planes(&y[..8], 3, &uv, 4, 3, 3, &mut out).is_err());
        assert!(copy_nv12_planes(&y, 3, &uv[..7], 4, 3, 3, &mut out).is_err());
        assert!(copy_nv12_planes(&y, 2, &uv, 4, 3, 3, &mut out).is_err());
        assert!(copy_nv12_planes(&y, 3, &uv, 4, 0, 3, &mut out).is_err());
        assert!(copy_nv12_planes(&[], 0, &[], 0, 1 << 20, 2, &mut out).is_err());
    }

    proptest! {
        #[test]
        fn prop_copy_is_exact(
            w in 1usize..48, h in 1usize..48, ypad in 0usize..9, uvpad in 0usize..9,
            hpad in 0usize..9, seed in any::<u8>(),
        ) {
            let stride = (w + 1) & !1;
            let rows = (h + 1) & !1;
            let (ys, uvs) = (w + ypad, stride + uvpad);
            let (yrows, uvrows) = (h + hpad, rows / 2 + hpad / 2);
            let y: Vec<u8> = (0..ys * yrows).map(|i| (i as u8).wrapping_add(seed)).collect();
            let uv: Vec<u8> = (0..uvs * uvrows).map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed)).collect();
            let mut out = Vec::new();
            let (s, r) = copy_nv12_planes(&y, ys, &uv, uvs, w, h, &mut out).unwrap();
            prop_assert_eq!((s, r), (stride, rows));
            prop_assert_eq!(out.len(), s * r * 3 / 2);
            for row in 0..h {
                prop_assert_eq!(&out[row * s..row * s + w], &y[row * ys..row * ys + w]);
                prop_assert!(out[row * s + w..(row + 1) * s].iter().all(|b| *b == 0));
            }
            for row in h..r {
                prop_assert!(out[row * s..(row + 1) * s].iter().all(|b| *b == 0));
            }
            for row in 0..r / 2 {
                prop_assert_eq!(&out[s * r + row * s..s * r + (row + 1) * s], &uv[row * uvs..row * uvs + s]);
            }
            prop_assert!(crate::video::nv12_upload_layout(w as u32, h as u32, s as u32, r as u32, out.len()).is_some());
        }

        #[test]
        fn prop_short_or_garbage_never_panics(
            w in 0usize..40, h in 0usize..40, ys in 0usize..60, uvs in 0usize..60,
            y in proptest::collection::vec(any::<u8>(), 0..2000),
            uv in proptest::collection::vec(any::<u8>(), 0..1000),
        ) {
            let mut out = Vec::new();
            if let Ok((s, r)) = copy_nv12_planes(&y, ys, &uv, uvs, w, h, &mut out) {
                prop_assert_eq!(out.len(), s * r * 3 / 2);
            }
        }
    }
}
