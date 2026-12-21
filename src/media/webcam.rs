//! Portable webcam mode selection and local preview contracts.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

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
        let mut slot = self.frame.lock().unwrap();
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
        self.frame.lock().unwrap().clone()
    }

    pub fn is_active(&self) -> bool {
        self.frame.lock().unwrap().is_some()
    }

    /// Drops the current frame deterministically (webcam off / session exit).
    /// `seq` keeps advancing on the next publish so stale UI frames stay older.
    pub fn clear(&self) {
        let previous = self.frame.lock().unwrap().take();
        drop(previous);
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
