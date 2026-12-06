//! GStreamer glue shared by the Linux capture and encoder: one-time init and the frame contract.

use anyhow::{Result, anyhow};
use gstreamer as gst;
use gstreamer_video as gst_video;
use std::sync::OnceLock;

/// Initialises GStreamer once per process. Safe to call from any thread, any number of times.
pub(crate) fn gst_init() -> Result<()> {
    static INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| gst::init().map_err(|e| e.to_string()))
        .clone()
        .map_err(|e| anyhow!("GStreamer indisponível: {e}"))
}

/// One NV12 picture, already scaled to the encoder's output size.
///
/// `buffer` is either system memory or VA/DMA-BUF memory; `caps` carries the memory feature
/// (`memory:VAMemory` / `memory:DMABuf`) so the encoder can set matching appsrc caps. Cloning is
/// a refcount bump (never copies pixels).
#[derive(Clone)]
pub struct Frame {
    pub buffer: gst::Buffer,
    pub info: gst_video::VideoInfo,
    pub caps: gst::Caps,
}

impl Frame {
    /// Wraps a system-memory NV12 buffer.
    #[cfg_attr(not(test), allow(dead_code))] // used by the encoder tests and the capture backend
    pub fn system(buffer: gst::Buffer, info: gst_video::VideoInfo) -> Result<Self> {
        let caps = info.to_caps()?;
        Ok(Self { buffer, info, caps })
    }

    #[cfg_attr(not(test), allow(dead_code))] // used by the capture backend (part B)
    /// Builds a frame from an appsink sample (any memory type).
    pub fn from_sample(sample: &gst::Sample) -> Result<Self> {
        let buffer = sample
            .buffer_owned()
            .ok_or_else(|| anyhow!("amostra sem buffer"))?;
        let caps = sample
            .caps_owned()
            .ok_or_else(|| anyhow!("amostra sem caps"))?;
        let info = gst_video::VideoInfo::from_caps(&caps)?;
        Ok(Self { buffer, info, caps })
    }

    #[cfg_attr(not(test), allow(dead_code))] // used by the capture backend (part B)
    /// True when the pixels live in VA / DMA-BUF memory (not mappable by the CPU path).
    pub fn is_gpu_memory(&self) -> bool {
        self.caps
            .features(0)
            .is_some_and(|f| f.contains("memory:VAMemory") || f.contains("memory:DMABuf"))
    }
}
