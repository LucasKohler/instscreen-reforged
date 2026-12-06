//! Linux clipboard media (stub; Wave 1 reads images/files via the Wayland clipboard).
//! Payload types live in `crate::media::clipboard_img`.

pub(crate) use crate::media::clipboard_img::*;

use eframe::egui::ColorImage;
use std::path::Path;

/// Fast non-locking check: does the clipboard hold a file list or image? Always false for now.
pub fn has_clipboard_media() -> bool {
    false
}

pub fn read_clipboard_media() -> Option<ClipboardPayload> {
    None
}

/// Encodes an `egui::ColorImage` to PNG. No encoder on Linux yet.
pub fn encode_color_image_png(_img: &ColorImage) -> Option<Vec<u8>> {
    None
}

/// Decodes a local image file to `egui::ColorImage`. No decoder on Linux yet.
pub fn decode_file_to_color_image(_path: &Path) -> Option<ColorImage> {
    None
}
