//! Platform-neutral media building blocks. The per-OS modules (`capture`, `encoder`, `playback`,
//! ...) `pub use` these, so `crate::encoder::nals`, `crate::playback::mix` etc. resolve on both
//! Windows and Linux without duplicating logic.

pub mod audio;
pub mod capture;
pub mod decoder;
pub mod encoder;
#[cfg(target_os = "linux")]
pub mod frames;
pub mod gpu;
// Pure SPS inspection: used by the Linux encoders and by the Windows MF
// encoder's first-AU classification log, so it compiles on both targets.
pub mod h264;
pub mod pipeline;
pub mod playback;
// Pure PipeWire matching logic: production only on Linux, but its unit tests must run on both
// targets (same pattern as `vdec` below).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod pwmatch;
// On Windows only the staging copy is used in production (the VA launch string and state
// machines are Linux-only there); their tests still run on both platforms.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod vdec;
#[cfg(target_os = "linux")]
pub mod venc;
pub mod webcam;
