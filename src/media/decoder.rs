//! Portable decoded-picture types shared by every decoder backend.

use std::sync::{Arc, Mutex};

/// Recycled NV12 byte buffers (avoids ~185 MB/s heap churn at 1080p60).
pub type Nv12Pool = Arc<Mutex<Vec<Vec<u8>>>>;

/// One decoded picture. Y plane = `stride * rows` bytes, then the interleaved UV plane.
/// Dropping returns its backing buffer to `pool` for reuse.
pub struct Nv12 {
    /// Visible size.
    pub w: u32,
    pub h: u32,
    pub stride: u32,
    /// Coded rows of the Y plane (≥ h; 1080p decodes as 1088).
    pub rows: u32,
    pub data: Vec<u8>,
    pub(crate) pool: Option<Nv12Pool>,
}

impl Drop for Nv12 {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let buf = std::mem::take(&mut self.data);
            if buf.capacity() > 0
                && let Ok(mut p) = pool.lock()
                && p.len() < 4
            {
                p.push(buf);
            }
        }
    }
}
