//! Linux image previews (stub: no in-process decoder yet). The helper wire format is shared in
//! `crate::media::thumb`.

#[cfg(test)]
pub(crate) use crate::media::thumb::*;

use std::path::Path;

/// RGBA preview (w, h, pixels) of an image file. Always `None` on Linux for now.
pub fn decode(_path: &Path, _is_image: bool) -> Option<(usize, usize, Vec<u8>)> {
    None
}

/// Child-process entrypoint for `instscreen thumb <path>`.
pub fn run_helper(_path: &Path) -> anyhow::Result<()> {
    anyhow::bail!("prévia de imagem indisponível no Linux (ainda)")
}
