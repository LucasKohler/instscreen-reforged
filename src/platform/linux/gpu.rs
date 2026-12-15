//! Linux has no GPU device handle yet; the portable geometry helpers live in `crate::media::gpu`.

// Only tests reach the portable helpers through `crate::gpu` on Linux
// (`prop_tests`); production code uses `crate::media::gpu` directly.
#[cfg(test)]
pub(crate) use crate::media::gpu::*;

use anyhow::Result;

pub struct Gpu;

impl Gpu {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
}
