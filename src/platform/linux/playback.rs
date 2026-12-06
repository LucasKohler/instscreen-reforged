//! Linux audio output. `start` (real device) is a stub until the PipeWire backend lands;
//! `start_virtual`, the mixer and jitter buffers are the portable ones in `crate::media::playback`.

pub(crate) use crate::media::playback::*;

use anyhow::{Result, bail};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

impl Playback {
    /// `volume`: 0..1 as f32 bits, read on every buffer fill.
    pub fn start(_volume: Arc<AtomicU32>, _tuning: Tuning) -> Result<Self> {
        bail!("saída de áudio indisponível no Linux (ainda)")
    }
}
