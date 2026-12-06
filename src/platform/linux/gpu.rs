//! Linux has no GPU device handle yet; the portable geometry helpers live in `crate::media::gpu`.

pub(crate) use crate::media::gpu::*;

use anyhow::Result;

pub struct Gpu;

impl Gpu {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
}
