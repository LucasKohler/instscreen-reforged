//! Linux screen capture (stub until the Wayland/PipeWire backend lands). Portable types and
//! helpers live in `crate::media::capture`.

pub(crate) use crate::media::capture::*;

use crate::gpu::Gpu;
use anyhow::{Result, bail};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Called for every captured frame: the frame handle plus its capture time in 100 ns units.
/// No frame type exists on Linux yet.
pub type OnFrame = Box<dyn FnMut(&(), i64) + Send>;

pub fn monitors() -> Vec<Source> {
    Vec::new()
}

/// Small RGBA snapshot of a monitor for the source picker. Not available on Linux yet.
pub fn monitor_thumbnail(_device: &str, _w: u32, _h: u32, _tw: u32) -> Option<(Vec<u8>, u32, u32)> {
    None
}

pub fn windows_list() -> Vec<Source> {
    Vec::new()
}

pub fn source_size(_src: &Source) -> Result<(u32, u32)> {
    bail!("captura de tela indisponível no Linux (ainda)")
}

/// The active foreground window plus its executable name. Not available on Linux yet.
pub fn foreground_window() -> Option<(Source, Option<String>)> {
    None
}

pub struct Capture {
    pub closed: Arc<AtomicBool>,
}

impl Capture {
    pub fn start(
        _gpu: &Gpu,
        _src: &Source,
        _fps: u32,
        _cursor: bool,
        _on_frame: OnFrame,
    ) -> Result<Self> {
        bail!("captura de tela indisponível no Linux (ainda)")
    }

    pub fn set_fps(&self, _fps: u32) {}

    pub fn set_cursor(&self, _on: bool) {}
}
