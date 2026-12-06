//! Linux clip player (stub). State, seeking and resampling are shared in `crate::media::clip`.

pub(crate) use crate::media::clip::*;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

impl Clip {
    /// No video decoder on Linux yet: the clip reports the error and finishes immediately.
    pub fn play(path: std::path::PathBuf, ctx: eframe::egui::Context, volume: f32) -> Self {
        let sh = Arc::new(Shared::default());
        eprintln!("video {}: indisponível no Linux (ainda)", path.display());
        if let Ok(mut err) = sh.error.lock() {
            *err = Some("indisponível no Linux (ainda)".into());
        }
        sh.done.store(true, Relaxed);
        ctx.request_repaint();
        Self {
            sh,
            volume: Arc::new(AtomicU32::new(volume.to_bits())),
        }
    }
}
