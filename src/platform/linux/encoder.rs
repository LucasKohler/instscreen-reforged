//! Linux H.264 encoder (stub until a backend lands). Portable types and Annex-B helpers live in
//! `crate::media::encoder`.

pub(crate) use crate::media::encoder::*;

use crate::gpu::Gpu;
use anyhow::{Result, bail};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

#[allow(dead_code)] // stub: constructed once an encoder backend lands
pub struct Encoder {
    pub name: String,
    pub dropped: Arc<AtomicU64>,
}

impl Encoder {
    pub fn start(
        _gpu: &Gpu,
        _cfg: EncoderConfig,
        _on_output: impl FnMut(EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        bail!("encoder de vídeo indisponível no Linux (ainda)")
    }

    pub fn set_bitrate(&self, _bps: u32) {}

    pub fn force_keyframe(&self) {}
}
