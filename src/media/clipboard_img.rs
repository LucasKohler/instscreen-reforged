//! Portable clipboard payload types.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg_attr(target_os = "linux", allow(dead_code))] // constructed by the Windows backend; Linux backend comes later
/// Content read directly from the Windows clipboard.
pub enum ClipboardPayload {
    /// Existing files copied from Windows Explorer (`CF_HDROP`).
    Files(Vec<PathBuf>),
    /// PNG bytes (either directly from the `"PNG"` clipboard format or converted from DIB/DIBV5).
    ImagePng(Vec<u8>),
}

/// Generates a unique filename for a pasted clipboard image.
pub fn paste_image_name() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let ts = crate::community::now_secs();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    if n == 0 {
        format!("imagem-{ts}.png")
    } else {
        format!("imagem-{ts}-{n}.png")
    }
}
