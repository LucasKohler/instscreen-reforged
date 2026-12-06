//! Linux video pipeline (stub): capture -> encoder, same public API as the Windows pipeline.
//! The portable `Preset` lives in `crate::media::pipeline`.

pub(crate) use crate::media::pipeline::*;

use crate::capture::{Capture, Source};
use crate::encoder::{EncodedFrame, Encoder, EncoderConfig};
use crate::gpu::{Gpu, fit_size};
use crate::stats::Stats;
use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

pub struct VideoPipeline {
    capture: Capture,
    pub encoder: Arc<Encoder>,
    pub stats: Arc<Stats>,
    pub out_w: u32,
    pub out_h: u32,
}

impl VideoPipeline {
    /// Fails today because `source_size`/`Capture::start`/`Encoder::start` do on Linux.
    pub fn start(
        gpu: Arc<Gpu>,
        src: &Source,
        preset: Preset,
        cursor: bool,
        sink: impl FnMut(&EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        let stats = Arc::new(Stats::default());
        let (src_w, src_h) = crate::capture::source_size(src)?;
        let fps = preset.fps.max(1);
        let (out_w, out_h) = fit_size(src_w, src_h, preset.height.max(2));
        let cfg = EncoderConfig {
            width: out_w,
            height: out_h,
            fps,
            bitrate: preset.kbps.saturating_mul(1000),
        };
        let st = stats.clone();
        let mut sink = sink;
        let encoder = Arc::new(Encoder::start(&gpu, cfg, move |f| {
            st.on_encoded(f.data.len(), f.encode_ms, f.keyframe);
            sink(&f);
        })?);
        let capture = Capture::start(&gpu, src, fps, cursor, Box::new(|_, _| {}))?;
        Ok(Self {
            capture,
            encoder,
            stats,
            out_w,
            out_h,
        })
    }

    pub fn set_fps(&self, fps: u32) {
        self.capture.set_fps(fps);
    }

    pub fn set_cursor(&self, on: bool) {
        self.capture.set_cursor(on);
    }

    pub fn source_closed(&self) -> bool {
        self.capture.closed.load(Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.encoder.dropped.load(Relaxed)
    }
}
