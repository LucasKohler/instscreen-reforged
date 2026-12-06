//! Linux webcam capture (stub until V4L2/PipeWire lands). The portable mode picker lives in
//! `crate::media::webcam`.

#[cfg(test)]
pub(crate) use crate::media::webcam::*;

use crate::capture::Source;

pub fn list() -> Vec<Source> {
    Vec::new()
}
