//! Linux audio capture (stub until the PipeWire backend lands). Portable parts live in
//! `crate::media::audio`.

pub(crate) use crate::media::audio::*;

use crate::rtc::Hub;
use anyhow::{Result, bail};
use std::sync::Arc;

/// Per-app/system audio capture handle. `start` fails until a backend exists, which `Session`
/// treats as "continue without audio".
#[allow(dead_code)] // stub: constructed once the PipeWire backend lands
pub struct AudioCapture;

impl AudioCapture {
    pub fn start(mode: AudioMode, hub: Arc<Hub>) -> Result<Option<Self>> {
        let _ = hub;
        if mode == AudioMode::Off {
            return Ok(None);
        }
        bail!("captura de áudio indisponível no Linux (ainda)")
    }
}

/// All processes: (pid, parent pid, exe name). Not enumerated on Linux yet.
pub fn processes() -> Vec<(u32, u32, String)> {
    Vec::new()
}

/// Processes wrongly counted as `pid`'s children (a Windows process-loopback quirk): none on Linux.
pub fn adopted(_pid: u32) -> Vec<String> {
    Vec::new()
}

/// Active microphones (`render` false) or outputs (true): (endpoint id, friendly name).
pub fn endpoints(_render: bool) -> Vec<(String, String)> {
    Vec::new()
}
