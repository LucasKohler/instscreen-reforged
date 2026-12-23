//! Portable webcam mode selection and local preview contracts.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One local webcam preview frame: tightly packed RGBA pixels plus a
/// monotonically increasing sequence number identifying the newest frame.
#[allow(dead_code)] // consumed by the live webcam toggle (task 1.1); contract pinned by tests
#[derive(Clone, Debug)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
    pub seq: u64,
}

#[allow(dead_code)] // consumed by the live webcam toggle (task 1.1); contract pinned by tests
impl PreviewFrame {
    /// Builds a frame only when the pixel buffer matches `width * height * 4`.
    pub fn new(width: u32, height: u32, rgba: impl Into<Arc<[u8]>>, seq: u64) -> Option<Self> {
        let rgba = rgba.into();
        Self::has_valid_shape(width, height, rgba.len()).then_some(Self {
            width,
            height,
            rgba,
            seq,
        })
    }

    fn has_valid_shape(width: u32, height: u32, rgba_len: usize) -> bool {
        width > 0
            && height > 0
            && (width as usize)
                .checked_mul(height as usize)
                .and_then(|pixels| pixels.checked_mul(4))
                == Some(rgba_len)
    }
}

/// Shared local preview buffer: the latest frame lives in the
/// `Arc<Mutex<Option<PreviewFrame>>>` handed to the UI, while `publish`
/// advances `seq` and `clear` releases the frame deterministically when
/// the webcam is switched off or the session exits.
#[allow(dead_code)] // consumed by the live webcam toggle (task 1.1); contract pinned by tests
#[derive(Clone, Debug, Default)]
pub struct WebcamPreviewSlot {
    frame: Arc<Mutex<Option<PreviewFrame>>>,
    seq: Arc<AtomicU64>,
}

#[allow(dead_code)] // consumed by the live webcam toggle (task 1.1); contract pinned by tests
impl WebcamPreviewSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Shared buffer contract read by the preview UI.
    pub fn frame_slot(&self) -> Arc<Mutex<Option<PreviewFrame>>> {
        self.frame.clone()
    }

    /// Validates and stores a new frame as the latest one; invalid shapes
    /// are rejected without touching the current frame or the sequence.
    pub fn publish(
        &self,
        width: u32,
        height: u32,
        rgba: impl Into<Arc<[u8]>>,
    ) -> Option<PreviewFrame> {
        let rgba = rgba.into();
        if !PreviewFrame::has_valid_shape(width, height, rgba.len()) {
            return None;
        }
        let mut slot = self.frame.lock().unwrap_or_else(|e| e.into_inner());
        let seq = self.seq.fetch_add(1, Relaxed) + 1;
        let frame = PreviewFrame {
            width,
            height,
            rgba,
            seq,
        };
        *slot = Some(frame.clone());
        Some(frame)
    }

    pub fn latest(&self) -> Option<PreviewFrame> {
        self.frame.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_active(&self) -> bool {
        self.frame
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Drops the current frame deterministically (webcam off / session exit).
    /// `seq` keeps advancing on the next publish so stale UI frames stay older.
    pub fn clear(&self) {
        let previous = self.frame.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(previous);
    }
}

/// Converts an NV12 picture (BT.709 limited range, possibly padded `stride`/`rows`)
/// into tightly packed RGBA pixels for the live webcam preview. Returns `None`
/// for layouts the decoder contract cannot safely address.
pub(crate) fn nv12_to_rgba(frame: &crate::decoder::Nv12) -> Option<Vec<u8>> {
    let w = usize::try_from(frame.w).ok()?;
    let h = usize::try_from(frame.h).ok()?;
    let stride = usize::try_from(frame.stride).ok()?;
    let rows = usize::try_from(frame.rows).ok()?;
    if w == 0 || h == 0 || stride < w || rows < h || stride & 1 != 0 || rows & 1 != 0 {
        return None;
    }
    let y_len = stride.checked_mul(rows)?;
    let uv_len = y_len / 2;
    let data_len = y_len.checked_add(uv_len)?;
    if frame.data.len() < data_len {
        return None;
    }
    let out_len = w.checked_mul(h)?.checked_mul(4)?;
    let mut rgba = vec![0u8; out_len];
    for row in 0..h {
        let y_row = row * stride;
        let uv_row = y_len + (row / 2) * stride;
        let out_row = row * w * 4;
        for col in 0..w {
            let y = i32::from(frame.data[y_row + col]);
            let uv = uv_row + (col / 2) * 2;
            let u = i32::from(frame.data[uv]) - 128;
            let v = i32::from(frame.data[uv + 1]) - 128;
            let c = (y - 16).max(0) * 1192;
            let r = ((c + 1836 * v + 512) >> 10).clamp(0, 255) as u8;
            let g = ((c - 218 * u - 546 * v + 512) >> 10).clamp(0, 255) as u8;
            let b = ((c + 2163 * u + 512) >> 10).clamp(0, 255) as u8;
            let out = out_row + col * 4;
            rgba[out] = r;
            rgba[out + 1] = g;
            rgba[out + 2] = b;
            rgba[out + 3] = 255;
        }
    }
    Some(rgba)
}

/// Preview frames are shown ~350 points wide: 640 px is enough even on a 2x display.
const PREVIEW_MIN_WIDTH: u32 = 640;

/// Averages k x k pixel blocks so the frame is as small as possible but still at least
/// [`PREVIEW_MIN_WIDTH`] wide (1080p -> 640x360). Uploading full 1080p RGBA to the UI texture
/// at camera rate costs ~250 MB/s for a thumbnail.
pub(crate) fn shrink_rgba(width: u32, height: u32, rgba: Arc<[u8]>) -> (u32, u32, Arc<[u8]>) {
    let k = (width / PREVIEW_MIN_WIDTH) as usize;
    if k < 2 || (height as usize) < k || !PreviewFrame::has_valid_shape(width, height, rgba.len()) {
        return (width, height, rgba);
    }
    let (out_w, out_h) = (width as usize / k, height as usize / k);
    let (stride, area) = (width as usize * 4, (k * k) as u32);
    let mut out = Vec::with_capacity(out_w * out_h * 4);
    let mut sums = vec![[0u32; 4]; out_w];
    for block_row in rgba.chunks_exact(stride * k).take(out_h) {
        sums.fill([0; 4]);
        for row in block_row.chunks_exact(stride) {
            for (sum, block) in sums.iter_mut().zip(row.chunks_exact(k * 4)) {
                for px in block.as_chunks::<4>().0 {
                    for (s, c) in sum.iter_mut().zip(px) {
                        *s += u32::from(*c);
                    }
                }
            }
        }
        out.extend(sums.iter().flatten().map(|s| (s / area) as u8));
    }
    (out_w as u32, out_h as u32, out.into())
}

/// Local webcam preview handle for the pre-live camera screen (Tela 02),
/// shared by both platform backends.
///
/// The worker publishes RGBA frames into the shared [`WebcamPreviewSlot`] and
/// records the first runtime failure in `error`. Dropping the handle signals
/// the worker to stop, runs the backend cancellation (if any), waits a bounded
/// time for the worker and clears the published frame.
type PreviewCancel = Box<dyn FnOnce() + Send>;
type PreviewCancelSlot = Arc<Mutex<Option<PreviewCancel>>>;

#[allow(dead_code)] // public pre-live API used by tests and Tela 02
pub struct WebcamPreview {
    slot: WebcamPreviewSlot,
    error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    publish_gate: Arc<Mutex<()>>,
    cancel: PreviewCancelSlot,
    /// Set once the worker touches the preview contract (registers a
    /// backend cancel, publishes, fails or polls stop). Kept for tests
    /// and diagnostics.
    engaged: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// See [`Self::releasing_in_background`].
    background_release: bool,
}

#[allow(dead_code)] // methods consumed by platform backends and pre-live preview tests
impl WebcamPreview {
    pub fn latest(&self) -> Option<PreviewFrame> {
        self.slot.latest()
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    pub(crate) fn spawn(
        slot: WebcamPreviewSlot,
        thread_name: &str,
        run: impl FnOnce(PreviewCtx) + Send + 'static,
    ) -> anyhow::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let publish_gate = Arc::new(Mutex::new(()));
        let cancel: PreviewCancelSlot = Arc::new(Mutex::new(None));
        let engaged = Arc::new(AtomicBool::new(false));
        let ctx = PreviewCtx {
            slot: slot.clone(),
            error: error.clone(),
            stop: stop.clone(),
            publish_gate: publish_gate.clone(),
            cancel: cancel.clone(),
            engaged: engaged.clone(),
        };
        let thread = std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || run(ctx))?;
        Ok(Self {
            slot,
            error,
            stop,
            publish_gate,
            cancel,
            engaged,
            thread: Some(thread),
            background_release: false,
        })
    }

    /// Drop signals the worker and returns without waiting for the camera to
    /// close. For backends where closing takes long and the next open copes
    /// with a camera that is still being released.
    pub(crate) fn releasing_in_background(mut self) -> Self {
        self.background_release = true;
        self
    }
}

impl Drop for WebcamPreview {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        {
            // Serialize the final publish/clear edge: no frame can land
            // after the deterministic clear below.
            let _gate = self.publish_gate.lock().unwrap_or_else(|e| e.into_inner());
            self.slot.clear();
        }
        let cancel = self.cancel.lock().unwrap_or_else(|e| e.into_inner()).take();
        let thread = self.thread.take();
        // Unblock the worker first when the backend registered a cancellation;
        // swallow its panics so Drop itself never unwinds.
        if let Some(cancel) = cancel {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cancel));
        }
        if self.background_release {
            return;
        }
        // The wait lets the next live capture reopen the camera, but it runs on
        // the UI thread: it is always bounded, because no backend can promise
        // that its cancellation really wakes the worker.
        let Ok(waiter) = std::thread::Builder::new()
            .name("instscreen-webcam-preview-drop".into())
            .spawn(move || {
                if let Some(thread) = thread {
                    let _ = thread.join();
                }
            })
        else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while !waiter.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if waiter.is_finished() {
            let _ = waiter.join();
        }
    }
}

/// Worker-side handle passed to each platform capture loop.
#[derive(Clone)]
#[allow(dead_code)] // methods consumed by each platform backend
pub(crate) struct PreviewCtx {
    slot: WebcamPreviewSlot,
    error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    publish_gate: Arc<Mutex<()>>,
    cancel: PreviewCancelSlot,
    engaged: Arc<AtomicBool>,
}

#[allow(dead_code)] // methods consumed by each platform backend
impl PreviewCtx {
    pub(crate) fn publish(
        &self,
        width: u32,
        height: u32,
        rgba: impl Into<Arc<[u8]>>,
    ) -> Option<PreviewFrame> {
        self.engaged.store(true, Relaxed);
        let (width, height, rgba) = shrink_rgba(width, height, rgba.into());
        let _gate = self.publish_gate.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.load(Relaxed) {
            return None;
        }
        self.slot.publish(width, height, rgba)
    }

    /// Registers the backend cancellation (e.g. media source shutdown)
    /// invoked once by `WebcamPreview::drop` to unblock a pending read.
    pub(crate) fn set_cancel(&self, cancel: impl FnOnce() + Send + 'static) {
        self.engaged.store(true, Relaxed);
        let mut slot = self.cancel.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.load(Relaxed) {
            drop(slot);
            cancel();
            return;
        }
        *slot = Some(Box::new(cancel));
    }

    pub(crate) fn clear_cancel(&self) {
        self.engaged.store(true, Relaxed);
        self.cancel.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    pub(crate) fn fail(&self, message: impl Into<String>) {
        self.engaged.store(true, Relaxed);
        let mut error = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if error.is_none() {
            *error = Some(message.into());
        }
        self.stop.store(true, Relaxed);
    }

    pub(crate) fn stop_requested(&self) -> bool {
        self.engaged.store(true, Relaxed);
        self.stop.load(Relaxed)
    }

    /// Sleeps up to `duration`, returning false as soon as stop is requested.
    pub(crate) fn sleep(&self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        loop {
            if self.stop_requested() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
        }
    }
}

/// Deterministic synthetic preview links used by cross-platform tests.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn test_preview(
    link: &str,
    slot: WebcamPreviewSlot,
) -> Option<anyhow::Result<WebcamPreview>> {
    match link {
        "test://webcam-ok" => Some(WebcamPreview::spawn(
            slot,
            "instscreen-webcam-preview-test",
            |ctx| {
                let rgba: Arc<[u8]> = vec![
                    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
                ]
                .into();
                while !ctx.stop_requested() {
                    ctx.publish(2, 2, rgba.clone());
                    if !ctx.sleep(Duration::from_millis(10)) {
                        break;
                    }
                }
            },
        )),
        "test://webcam-fail" => Some(WebcamPreview::spawn(
            slot,
            "instscreen-webcam-preview-fail-test",
            |ctx| {
                if ctx.sleep(Duration::from_millis(20)) {
                    ctx.fail("A webcam foi desconectada.");
                }
            },
        )),
        _ => None,
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn preview_shrinks_hd_frames_by_averaging_and_keeps_small_ones() {
        // Columns alternate 0 and 90 in every channel: each 3x3 average is 30 or 60.
        let rgba: Arc<[u8]> = (0..1920usize * 1080)
            .flat_map(|i| [if i % 1920 % 2 == 0 { 0 } else { 90 }; 4])
            .collect();
        let (w, h, small) = shrink_rgba(1920, 1080, rgba);
        assert_eq!((w, h, small.len()), (640, 360, 640 * 360 * 4));
        assert_eq!(small[..8], [30, 30, 30, 30, 60, 60, 60, 60]);

        let vga: Arc<[u8]> = vec![7; 640 * 480 * 4].into();
        let (w, h, same) = shrink_rgba(640, 480, vga.clone());
        assert_eq!((w, h), (640, 480));
        assert!(Arc::ptr_eq(&vga, &same));

        // A buffer that does not match its size is left for `publish` to reject.
        assert_eq!(shrink_rgba(1920, 1080, vec![0; 16].into()).2.len(), 16);
    }

    #[test]
    fn preview_frames_advance_seq_with_dimensions_and_rgba() {
        let slot = WebcamPreviewSlot::new();
        let shared = slot.frame_slot();
        assert!(shared.lock().unwrap().is_none());

        let first_rgba: Arc<[u8]> = vec![1, 2, 3, 4, 5, 6, 7, 8].into();
        let first = slot
            .publish(2, 1, first_rgba.clone())
            .expect("2x1 RGBA válido");
        assert_eq!((first.width, first.height, first.seq), (2, 1, 1));

        let seen = shared.lock().unwrap().clone().expect("quadro publicado");
        assert_eq!((seen.width, seen.height), (2, 1));
        assert_eq!(&*seen.rgba, &*first_rgba);

        let second_rgba: Arc<[u8]> = vec![9; 3 * 2 * 4].into();
        let second = slot
            .publish(3, 2, second_rgba.clone())
            .expect("3x2 RGBA válido");
        assert_eq!((second.width, second.height, second.seq), (3, 2, 2));

        let seen = shared.lock().unwrap().clone().expect("quadro mais recente");
        assert_eq!((seen.width, seen.height, seen.seq), (3, 2, 2));
        assert_eq!(&*seen.rgba, &*second_rgba);

        assert!(slot.publish(0, 1, Vec::<u8>::new()).is_none());
        assert!(slot.publish(2, 2, vec![0; 3]).is_none());
        assert_eq!(
            slot.latest()
                .expect("quadro inválido não substitui o válido")
                .seq,
            2
        );
        assert!(PreviewFrame::new(1, 1, vec![0; 3], 7).is_none());
        assert!(PreviewFrame::new(1, 1, vec![0; 4], 7).is_some());
    }

    fn nv12_frame(w: u32, h: u32, stride: u32, rows: u32, data: Vec<u8>) -> crate::decoder::Nv12 {
        crate::decoder::Nv12 {
            w,
            h,
            stride,
            rows,
            data,
            pool: None,
        }
    }

    #[test]
    fn nv12_to_rgba_converts_limited_range_black_white_and_color() {
        let black = nv12_frame(2, 2, 2, 2, vec![16, 16, 16, 16, 128, 128]);
        assert_eq!(
            nv12_to_rgba(&black).unwrap(),
            [0, 0, 0, 255].repeat(4),
            "preto limitado"
        );

        let white = nv12_frame(2, 2, 2, 2, vec![235, 235, 235, 235, 128, 128]);
        assert_eq!(
            nv12_to_rgba(&white).unwrap(),
            [255, 255, 255, 255].repeat(4),
            "branco limitado"
        );

        let red = nv12_frame(2, 2, 2, 2, vec![63, 63, 63, 63, 102, 240]);
        let rgba = nv12_to_rgba(&red).unwrap();
        for px in rgba.as_chunks::<4>().0 {
            assert!(px[0] >= 250, "canal R: {px:?}");
            assert!(px[1] <= 3, "canal G: {px:?}");
            assert!(px[2] <= 3, "canal B: {px:?}");
            assert_eq!(px[3], 255, "alpha opaco");
        }
    }

    #[test]
    fn nv12_to_rgba_crops_stride_and_rows_padding() {
        let mut data = vec![99u8; 24];
        data[..16].copy_from_slice(&[
            16, 235, 1, 1, // linha visível 0 + padding
            16, 235, 1, 1, // linha visível 1 + padding
            1, 1, 1, 1, // linha de padding do plano Y
            1, 1, 1, 1,
        ]);
        data[16] = 128;
        data[17] = 128;
        let frame = nv12_frame(2, 2, 4, 4, data);
        let rgba = nv12_to_rgba(&frame).expect("NV12 com padding válido");
        assert_eq!(rgba.len(), 2 * 2 * 4);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 255]);
        assert_eq!(&rgba[4..8], &[255, 255, 255, 255]);
        assert_eq!(&rgba[8..12], &[0, 0, 0, 255]);
        assert_eq!(&rgba[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn nv12_to_rgba_rejects_invalid_layouts() {
        let valid = nv12_frame(2, 2, 2, 2, vec![128; 6]);
        assert!(nv12_to_rgba(&valid).is_some());
        assert!(nv12_to_rgba(&nv12_frame(0, 2, 2, 2, vec![128; 6])).is_none());
        assert!(nv12_to_rgba(&nv12_frame(2, 0, 2, 2, vec![128; 6])).is_none());
        assert!(nv12_to_rgba(&nv12_frame(4, 2, 2, 2, vec![128; 6])).is_none());
        assert!(nv12_to_rgba(&nv12_frame(2, 4, 2, 2, vec![128; 6])).is_none());
        assert!(nv12_to_rgba(&nv12_frame(2, 2, 3, 2, vec![128; 9])).is_none());
        assert!(nv12_to_rgba(&nv12_frame(2, 2, 2, 3, vec![128; 9])).is_none());
        assert!(nv12_to_rgba(&nv12_frame(2, 2, 2, 2, vec![128; 5])).is_none());
    }

    #[test]
    fn preview_clears_deterministically_on_disable_and_release() {
        let slot = WebcamPreviewSlot::new();
        let shared = slot.frame_slot();
        let rgba: Arc<[u8]> = vec![4; 2 * 2 * 4].into();
        let weak = Arc::downgrade(&rgba);
        let published = slot.publish(2, 2, rgba).expect("RGBA válido");
        let previous_seq = published.seq;
        drop(published);
        assert!(
            weak.upgrade().is_some(),
            "frame vivo enquanto a webcam está ligada"
        );

        slot.clear();
        assert!(!slot.is_active());
        assert!(
            shared.lock().unwrap().is_none(),
            "sem frame residual ao desligar"
        );
        assert!(
            weak.upgrade().is_none(),
            "bytes do quadro liberados ao desligar"
        );

        let next = slot.publish(1, 1, vec![7, 8, 9, 10]).expect("RGBA válido");
        assert!(
            next.seq > previous_seq,
            "seq continua depois de religar: {} > {previous_seq}",
            next.seq
        );

        let next_weak = Arc::downgrade(&next.rgba);
        drop(next);
        drop(shared);
        drop(slot);
        assert!(
            next_weak.upgrade().is_none(),
            "sair libera o buffer e o último quadro"
        );
    }
}

#[cfg(test)]
mod preview_api_tests {
    use super::*;
    use std::sync::atomic::Ordering::Acquire;
    use std::time::{Duration, Instant};

    fn wait_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(value) = f() {
                return Some(value);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn webcam_preview_rejects_invalid_link() {
        let err = match crate::webcam::WebcamPreview::start("") {
            Ok(_) => panic!("link vazio deve falhar"),
            Err(e) => e,
        };
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn webcam_preview_publishes_latest_rgba_and_releases_on_drop() {
        let preview =
            crate::webcam::WebcamPreview::start("test://webcam-ok").expect("prévia sintética");
        assert_eq!(preview.error(), None);
        let frame = wait_until(Duration::from_secs(2), || preview.latest())
            .expect("primeiro quadro de prévia");
        assert!(frame.width > 0 && frame.height > 0);
        assert_eq!(
            frame.rgba.len(),
            frame.width as usize * frame.height as usize * 4
        );
        assert!(frame.seq >= 1);
        let first_seq = frame.seq;
        drop(frame);

        let next = wait_until(Duration::from_secs(2), || {
            preview.latest().filter(|f| f.seq > first_seq)
        })
        .expect("quadro seguinte");
        assert!(next.seq > first_seq);
        drop(next);

        let live = preview.latest().expect("quadro ativo");
        let live_weak = Arc::downgrade(&live.rgba);
        drop(live);
        assert!(
            live_weak.upgrade().is_some(),
            "bytes vivos enquanto a webcam está ligada"
        );
        let started = Instant::now();
        drop(preview);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Drop da prévia não pode travar"
        );
        assert!(
            live_weak.upgrade().is_none(),
            "bytes do quadro liberados no Drop"
        );
    }

    #[test]
    fn webcam_preview_reports_capture_failure() {
        let preview =
            crate::webcam::WebcamPreview::start("test://webcam-fail").expect("prévia sintética");
        let err = wait_until(Duration::from_secs(2), || preview.error())
            .expect("erro assíncrono da prévia");
        assert!(!err.is_empty());
        assert!(preview.latest().is_none());
    }

    #[test]
    fn webcam_preview_drop_is_bounded_when_worker_is_stuck() {
        let slot = WebcamPreviewSlot::new();
        let preview = WebcamPreview::spawn(slot, "test-stuck-preview", |_ctx| {
            std::thread::sleep(Duration::from_secs(5));
        })
        .expect("prévia sintética");
        let started = Instant::now();
        drop(preview);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Drop da prévia bloqueou a UI por {:?} com worker preso",
            started.elapsed()
        );
    }

    /// v1.1.0 regression: Media Foundation accepts the cancellation but the
    /// blocked read never returns. The UI thread must not wait forever.
    #[test]
    fn webcam_preview_drop_is_bounded_when_cancel_does_not_wake_worker() {
        let slot = WebcamPreviewSlot::new();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let preview = WebcamPreview::spawn(slot, "test-deaf-cancel-preview", move |ctx| {
            ctx.set_cancel(|| {});
            let _ = ready_tx.send(());
            std::thread::sleep(Duration::from_secs(5));
        })
        .expect("prévia sintética");
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let started = Instant::now();
        drop(preview);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Drop da prévia travou a UI por {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn webcam_preview_drop_cancels_blocked_worker_before_join() {
        let slot = WebcamPreviewSlot::new();
        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
        let worker_done = Arc::new(AtomicBool::new(false));
        let worker_done_in = worker_done.clone();
        let preview = WebcamPreview::spawn(slot, "test-cancel-preview", move |ctx| {
            ctx.set_cancel(move || {
                let _ = unblock_tx.send(());
            });
            let _ = unblock_rx.recv_timeout(Duration::from_secs(5));
            worker_done_in.store(true, std::sync::atomic::Ordering::Release);
        })
        .expect("prévia sintética");
        std::thread::sleep(Duration::from_millis(30));
        let started = Instant::now();
        drop(preview);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancelamento precisa desbloquear o worker e encerrar o Drop rapidamente ({:?})",
            started.elapsed()
        );
        assert!(
            worker_done.load(Acquire),
            "worker bloqueado só saiu depois do cancelamento do backend"
        );
    }

    #[test]
    fn webcam_preview_drop_is_bounded_when_engaged_without_registered_cancel() {
        let slot = WebcamPreviewSlot::new();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
        let preview = WebcamPreview::spawn(slot, "test-engaged-no-cancel-preview", move |ctx| {
            let _ = ctx.stop_requested();
            let _ = ready_tx.send(());
            let _ = unblock_rx.recv_timeout(Duration::from_secs(3));
        })
        .expect("prévia sintética");
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker engajado sem cancelamento registrado");
        let started = Instant::now();
        drop(preview);
        let elapsed = started.elapsed();
        let _ = unblock_tx.send(());
        assert!(
            elapsed < Duration::from_secs(2),
            "Drop da prévia bloqueou a UI por {elapsed:?} sem cancelamento registrado"
        );
    }

    #[test]
    fn webcam_preview_drop_waits_for_slow_cancel_and_releases_camera_lock() {
        let slot = WebcamPreviewSlot::new();
        let camera = Arc::new(Mutex::new(()));
        let camera_worker = camera.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel::<()>();
        let preview = WebcamPreview::spawn(slot, "test-slow-cancel-preview", move |ctx| {
            let _camera_guard = camera_worker.lock().unwrap();
            ctx.set_cancel(move || {
                std::thread::sleep(Duration::from_millis(1_200));
                let _ = cancel_tx.send(());
            });
            let _ = ready_tx.send(());
            let _ = cancel_rx.recv_timeout(Duration::from_secs(5));
        })
        .expect("prévia sintética");
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker segurou a câmera e registrou o cancelamento");
        assert!(
            camera.try_lock().is_err(),
            "pré-condição: worker segurando a câmera exclusiva"
        );
        let started = Instant::now();
        drop(preview);
        assert!(
            started.elapsed() >= Duration::from_millis(1_000),
            "Drop retornou antes do cancelamento lento concluir ({:?})",
            started.elapsed()
        );
        assert!(
            camera.try_lock().is_ok(),
            "câmera exclusiva ainda presa depois do Drop"
        );
    }
}
