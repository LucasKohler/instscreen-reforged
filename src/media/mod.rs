//! Platform-neutral media building blocks. The per-OS modules (`capture`, `encoder`, `playback`,
//! ...) `pub use` these, so `crate::encoder::nals`, `crate::playback::mix` etc. resolve on both
//! Windows and Linux without duplicating logic.

pub mod audio;
pub mod capture;
pub mod clip;
pub mod clipboard_img;
pub mod decoder;
pub mod encoder;
#[cfg(target_os = "linux")]
pub mod frames;
pub mod gpu;
pub mod pipeline;
pub mod playback;
#[cfg(target_os = "linux")]
pub mod pwmatch;
pub mod thumb;
pub mod webcam;
