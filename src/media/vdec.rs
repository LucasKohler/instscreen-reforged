//! Pure pieces shared by the video decoders: the GStreamer launch string, the
//! failure-streak state machine, the silence watch and the NV12 plane/staging copies.
//! Backend selection and reporting live in [`crate::media::decoder`] and are re-exported
//! here so the historic `crate::media::vdec::DecBackend` paths keep resolving.

use crate::media::encoder::nals;
use anyhow::{Result, bail};
use std::time::Duration;

#[cfg(any(not(windows), test))]
pub use crate::media::decoder::{DecBackend, DecOverride, select_backend};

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

/// Silence needed before the VA pipeline is declared wedged and restarted: at least this many
/// consecutive access units pushed with no picture out (H.264 holds back at most 16 frames in
/// the DPB, so a healthy decoder never stays silent this long) ...
pub const MAX_SILENT_AUS: u32 = 20;
/// ... and at least this much time without any picture. Both are required: bursts of access
/// units (file playback) outrun the asynchronous decoder without anything being wrong.
pub const MIN_SILENT: Duration = Duration::from_millis(400);
/// When more than this many access units are in flight, `decode` blocks briefly for output even
/// after a miss, so a burst of pushes cannot run arbitrarily far ahead of the decoder.
pub const LAG_BACKPRESSURE: u32 = 4;

/// Watches the one-in, N-out relation of the VA decoder. Decoders may hold pictures back
/// (reordering, parser or DPB delay), so "no picture yet" is only an error after
/// [`MAX_SILENT_AUS`] pushes and [`MIN_SILENT`] with nothing out. Also drives the adaptive wait:
/// a call blocks briefly for output only while the decoder has been answering pushes.
#[derive(Debug, Default, Clone)]
pub struct OutputWatch {
    pushed: u64,
    emitted: u64,
    silent: u32,
    last_hit: bool,
    /// Time of the last picture, or of the first push when none came out yet.
    progress_at: Option<Duration>,
}

impl OutputWatch {
    /// Forgets everything (fresh or restarted pipeline).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// True before the first access unit of a fresh pipeline (device warm-up may be slow).
    pub fn is_fresh(&self) -> bool {
        self.pushed == 0
    }

    /// True when a short blocking wait for output is worth its latency: the decoder has been
    /// answering pushes (or has not produced anything yet), or too many units are in flight.
    pub fn should_wait(&self) -> bool {
        self.emitted == 0 || self.last_hit || self.lag() > LAG_BACKPRESSURE
    }

    /// Call right before a push, with a monotonic clock reading.
    pub fn begin(&mut self, now: Duration) {
        self.progress_at.get_or_insert(now);
    }

    /// Records one push that made `emitted` pictures come out. Returns true when the silence
    /// thresholds are exceeded and the pipeline must be restarted.
    pub fn on_push(&mut self, emitted: u32, now: Duration) -> bool {
        self.pushed = self.pushed.saturating_add(1);
        self.emitted = self.emitted.saturating_add(u64::from(emitted));
        self.last_hit = emitted > 0;
        if emitted > 0 {
            self.silent = 0;
            self.progress_at = Some(now);
            return false;
        }
        self.silent = self.silent.saturating_add(1);
        let since = now.saturating_sub(self.progress_at.unwrap_or(now));
        self.silent >= MAX_SILENT_AUS && since >= MIN_SILENT
    }

    /// Access units pushed whose picture has not come out yet.
    pub fn lag(&self) -> u32 {
        u32::try_from(self.pushed.saturating_sub(self.emitted)).unwrap_or(u32::MAX)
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

/// Copies the visible `w x h` crop out of a mapped NV12 staging texture: one contiguous
/// mapping whose rows are `pitch` bytes apart, Y plane first (`pitch * coded_h` bytes),
/// then the interleaved UV plane. This is the DXVA/D3D11 staging layout (and, with
/// `pitch == stride`, the same split a GStreamer VA download presents plane-wise).
/// `coded_h` is the texture's coded height, not the visible crop: the UV offset must be
/// computed from the coded height or every chroma row shifts. Never reads past `mapped`:
/// a mapping too short for the coded planes is an error, as is a pitch below the crop.
/// Windows production uses it for the DXVA staging copy; Linux compiles it for tests only.
#[cfg(any(windows, test))]
pub fn copy_nv12_staging(
    mapped: &[u8],
    pitch: usize,
    coded_h: usize,
    w: usize,
    h: usize,
    out: &mut Vec<u8>,
) -> Result<(usize, usize)> {
    if coded_h == 0 || coded_h > (1 << 15) {
        bail!("altura codificada inválida {coded_h}");
    }
    let uv_offset = pitch
        .checked_mul(coded_h)
        .ok_or_else(|| anyhow::anyhow!("pitch NV12 sem espaço para {pitch}x{coded_h}"))?;
    if uv_offset > mapped.len() {
        bail!("staging NV12 curto demais para {w}x{h}");
    }
    let (y, uv) = mapped.split_at(uv_offset);
    copy_nv12_planes(y, pitch, uv, pitch, w, h, out)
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
        assert_eq!(
            select_backend(O::Auto, Some(DecBackend::Vaapi), DecBackend::OpenH264),
            DecBackend::Vaapi
        );
        assert_eq!(
            select_backend(O::Auto, None, DecBackend::OpenH264),
            DecBackend::OpenH264
        );
        assert_eq!(
            select_backend(O::Vaapi, Some(DecBackend::Vaapi), DecBackend::OpenH264),
            DecBackend::Vaapi
        );
        assert_eq!(
            select_backend(O::Vaapi, None, DecBackend::OpenH264),
            DecBackend::OpenH264
        );
        assert_eq!(
            select_backend(O::OpenH264, Some(DecBackend::Vaapi), DecBackend::OpenH264),
            DecBackend::OpenH264
        );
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

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn watch_tolerates_delay_but_not_silence() {
        let mut w = OutputWatch::default();
        assert!(w.is_fresh() && w.should_wait());
        // A decoder holding back two frames: nothing, nothing, then one per push.
        w.begin(ms(0));
        assert!(!w.on_push(0, ms(10)));
        assert!(!w.on_push(0, ms(20)));
        assert!(!w.is_fresh());
        assert_eq!(w.lag(), 2);
        for i in 0..50 {
            assert!(!w.on_push(1, ms(30 + i)));
        }
        assert_eq!(w.lag(), 2);
        assert!(w.should_wait());
        // Silence trips only with both enough units and enough time since the last picture.
        let t0 = 100;
        for i in 0..MAX_SILENT_AUS - 1 {
            assert!(!w.on_push(0, ms(t0 + 100 * u64::from(i))));
        }
        assert!(w.on_push(0, ms(t0 + 100 * u64::from(MAX_SILENT_AUS))));
        w.reset();
        w.begin(ms(0));
        for _ in 0..MAX_SILENT_AUS - 1 {
            assert!(!w.on_push(0, ms(1000)));
        }
        // A picture resets the streak.
        assert!(!w.on_push(3, ms(1001)));
        assert!(!w.on_push(0, ms(5000)));
        assert_eq!(w.lag(), MAX_SILENT_AUS - 2);
    }

    #[test]
    fn watch_burst_of_pushes_is_not_silence() {
        // Far more units than the limit, all within a few ms (a file feeding a slow decoder).
        let mut w = OutputWatch::default();
        w.begin(ms(0));
        for i in 0..200 {
            assert!(!w.on_push(0, ms(i / 10)));
        }
        // Slow trickle: enough time but too few units.
        let mut w = OutputWatch::default();
        w.begin(ms(0));
        for i in 0..MAX_SILENT_AUS - 1 {
            assert!(!w.on_push(0, ms(10_000 + u64::from(i))));
        }
    }

    #[test]
    fn watch_waits_on_backpressure_after_a_miss() {
        let mut w = OutputWatch::default();
        w.begin(ms(0));
        w.on_push(1, ms(1));
        w.on_push(0, ms(2));
        assert!(!w.should_wait());
        for i in 0..LAG_BACKPRESSURE {
            w.on_push(0, ms(3 + u64::from(i)));
        }
        assert!(w.lag() > LAG_BACKPRESSURE);
        assert!(w.should_wait());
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
    fn staging_copy_respects_pitch_coded_height_and_crop() {
        // Staging texture: pitch 8, coded height 4 (visible crop 4x2 at the top-left),
        // so UV starts at byte 32 — not at the visible 4*2 = 8.
        let mut mapped = vec![9u8; 8 * 4 * 3 / 2];
        // Y rows (4 coded rows, 4 visible bytes each + padding).
        for r in 0..4 {
            for c in 0..4 {
                mapped[r * 8 + c] = 10 + (r * 4 + c) as u8;
            }
        }
        // UV rows start at 32: 2 coded UV rows at pitch 8.
        for r in 0..2 {
            for c in 0..4 {
                mapped[32 + r * 8 + c] = 100 + (r * 4 + c) as u8;
            }
        }
        let mut out = Vec::new();
        let (s, r) = copy_nv12_staging(&mapped, 8, 4, 4, 2, &mut out).unwrap();
        assert_eq!((s, r), (4, 2));
        assert_eq!(out, [10, 11, 12, 13, 14, 15, 16, 17, 100, 101, 102, 103]);
        // Short mappings and undersized pitches error instead of reading past the map.
        assert!(copy_nv12_staging(&mapped[..20], 8, 4, 4, 2, &mut out).is_err());
        assert!(copy_nv12_staging(&mapped, 8, 4, 4, 2, &mut out).is_ok());
        assert!(copy_nv12_staging(&mapped, 2, 4, 4, 2, &mut out).is_err());
        assert!(copy_nv12_staging(&mapped, 8, 0, 4, 2, &mut out).is_err());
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
        fn prop_watch_never_panics_and_trips_only_on_silence(
            steps in proptest::collection::vec((0u32..4, 0u64..300), 0..300),
        ) {
            let mut w = OutputWatch::default();
            let (mut run, mut now, mut last_pic) = (0u32, 0u64, 0u64);
            w.begin(Duration::ZERO);
            for (n, dt) in steps {
                now += dt;
                let tripped = w.on_push(n, Duration::from_millis(now));
                if n > 0 {
                    run = 0;
                    last_pic = now;
                } else {
                    run += 1;
                }
                prop_assert_eq!(tripped, n == 0 && run >= MAX_SILENT_AUS && now - last_pic >= 400);
                prop_assert!(u64::from(w.lag()) <= 1 << 40);
                if tripped {
                    w.reset();
                    w.begin(Duration::from_millis(now));
                    run = 0;
                    last_pic = now;
                }
            }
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
