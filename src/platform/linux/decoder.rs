//! Linux H.264 decoder: Annex B access units -> NV12 in memory, via the bundled Cisco openh264
//! (software decode). Portable picture types live in `crate::media::decoder`.

pub(crate) use crate::media::decoder::*;

use anyhow::{Result, anyhow};
use openh264::OpenH264API;
use openh264::decoder::{Decoder as OhDecoder, DecoderConfig, Flush};
use openh264::formats::YUVSource;
use std::sync::{Arc, Mutex};

pub struct Decoder {
    inner: OhDecoder,
    pool: Nv12Pool,
}

impl Decoder {
    pub fn new() -> Result<Self> {
        // `num_threads` is deliberately left unset: openh264 documents it as crashing.
        let cfg = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
        let inner = OhDecoder::with_api_config(OpenH264API::from_source(), cfg)
            .map_err(|e| anyhow!("decoder H.264 indisponível: {e}"))?;
        Ok(Self {
            inner,
            pool: Arc::new(Mutex::new(Vec::with_capacity(4))),
        })
    }

    /// Feeds one access unit; calls `on_frame` for every picture that comes out. An `Err` means
    /// the stream is damaged or has not started at a keyframe: the caller should request one.
    pub fn decode(&mut self, au: &[u8], mut on_frame: impl FnMut(Nv12)) -> Result<()> {
        let pic = self
            .inner
            .decode(au)
            .map_err(|e| anyhow!("falha ao decodificar H.264: {e}"))?;
        let Some(pic) = pic else {
            return Ok(());
        };
        let (w, h) = pic.dimensions();
        let (ys, us, vs) = pic.strides();
        let mut data = self
            .pool
            .lock()
            .ok()
            .and_then(|mut p| p.pop())
            .unwrap_or_default();
        let (stride, rows) =
            i420_to_nv12(w, h, pic.y(), ys, pic.u(), pic.v(), us.max(vs), &mut data);
        if stride == 0 || rows == 0 {
            return Err(anyhow!("quadro H.264 com dimensões inválidas"));
        }
        on_frame(Nv12 {
            w: w as u32,
            h: h as u32,
            stride: stride as u32,
            rows: rows as u32,
            data,
            pool: Some(self.pool.clone()),
        });
        Ok(())
    }
}

/// Converts planar I420 into the NV12 layout the renderer expects: a Y plane of
/// `stride * rows` bytes followed by an interleaved UV plane of `stride * rows / 2` bytes.
/// `stride` and `rows` are the visible size rounded up to even (so odd sizes stay valid);
/// the padding is zero luma / neutral chroma. Never indexes out of bounds: short or missing
/// source rows are padded too. Returns `(stride, rows)`, or `(0, 0)` for an empty picture.
#[allow(clippy::too_many_arguments)]
pub(crate) fn i420_to_nv12(
    w: usize,
    h: usize,
    y: &[u8],
    y_stride: usize,
    u: &[u8],
    v: &[u8],
    uv_stride: usize,
    out: &mut Vec<u8>,
) -> (usize, usize) {
    out.clear();
    if w == 0 || h == 0 || w > (1 << 15) || h > (1 << 15) {
        return (0, 0);
    }
    let stride = (w + 1) & !1;
    let rows = (h + 1) & !1;
    let (cw, ch) = (stride / 2, rows / 2);
    out.resize(stride * rows * 3 / 2, 0);
    let (yp, uvp) = out.split_at_mut(stride * rows);
    for r in 0..h {
        let src = y.get(r * y_stride..).unwrap_or(&[]);
        let n = w.min(src.len());
        yp[r * stride..r * stride + n].copy_from_slice(&src[..n]);
    }
    for r in 0..ch {
        let (ur, vr) = (
            u.get(r * uv_stride..).unwrap_or(&[]),
            v.get(r * uv_stride..).unwrap_or(&[]),
        );
        let row = &mut uvp[r * stride..(r + 1) * stride];
        for c in 0..cw {
            row[2 * c] = ur.get(c).copied().unwrap_or(128);
            row[2 * c + 1] = vr.get(c).copied().unwrap_or(128);
        }
    }
    (stride, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn converts_even_picture_exactly() {
        // 4x2 picture: Y stride 6 (2 bytes of padding), chroma 2x1 stride 3.
        let y = [1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99];
        let (u, v) = ([10, 11, 99], [20, 21, 99]);
        let mut out = Vec::new();
        let (s, r) = i420_to_nv12(4, 2, &y, 6, &u, &v, 3, &mut out);
        assert_eq!((s, r), (4, 2));
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 11, 21]);
    }

    #[test]
    fn odd_size_is_padded_to_even() {
        let y = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        let (u, v) = ([50, 51], [60, 61]);
        let mut out = Vec::new();
        let (s, r) = i420_to_nv12(3, 3, &y, 3, &u, &v, 2, &mut out);
        assert_eq!((s, r), (4, 4));
        assert_eq!(out.len(), 4 * 4 * 3 / 2);
        assert_eq!(&out[..4], &[1, 2, 3, 0]);
        assert_eq!(&out[12..16], &[0; 4]);
        assert_eq!(&out[16..20], &[50, 60, 51, 61]);
        // Missing chroma row is neutral.
        assert_eq!(&out[20..24], &[128; 4]);
    }

    #[test]
    fn empty_or_huge_is_rejected_and_short_input_is_safe() {
        let mut out = vec![1, 2, 3];
        assert_eq!(i420_to_nv12(0, 4, &[], 0, &[], &[], 0, &mut out), (0, 0));
        assert!(out.is_empty());
        assert_eq!(
            i420_to_nv12(1 << 20, 2, &[], 0, &[], &[], 0, &mut out),
            (0, 0)
        );
        let (s, r) = i420_to_nv12(8, 8, &[1, 2], 8, &[], &[], 4, &mut out);
        assert_eq!((s, r, out.len()), (8, 8, 96));
    }

    proptest! {
        #[test]
        fn prop_i420_to_nv12_layout(
            w in 1usize..40, h in 1usize..40, pad in 0usize..8, upad in 0usize..4, seed in any::<u8>(),
        ) {
            let ys = w + pad;
            let cw = w.div_ceil(2);
            let uvs = cw + upad;
            let ch = h.div_ceil(2);
            let y: Vec<u8> = (0..ys * h).map(|i| (i as u8).wrapping_add(seed)).collect();
            let u: Vec<u8> = (0..uvs * ch).map(|i| (i as u8).wrapping_mul(3).wrapping_add(seed)).collect();
            let v: Vec<u8> = (0..uvs * ch).map(|i| (i as u8).wrapping_mul(5).wrapping_add(seed)).collect();
            let mut out = Vec::new();
            let (s, r) = i420_to_nv12(w, h, &y, ys, &u, &v, uvs, &mut out);
            prop_assert_eq!(s % 2, 0);
            prop_assert_eq!(r % 2, 0);
            prop_assert!(s >= w && r >= h);
            prop_assert_eq!(out.len(), s * r * 3 / 2);
            for row in 0..h {
                prop_assert_eq!(&out[row * s..row * s + w], &y[row * ys..row * ys + w]);
            }
            for row in 0..ch {
                for c in 0..cw {
                    prop_assert_eq!(out[s * r + row * s + 2 * c], u[row * uvs + c]);
                    prop_assert_eq!(out[s * r + row * s + 2 * c + 1], v[row * uvs + c]);
                }
            }
            // The renderer's layout check accepts every output.
            prop_assert!(crate::video::nv12_upload_layout(w as u32, h as u32, s as u32, r as u32, out.len()).is_some());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn encode_decode_round_trip() {
        use openh264::encoder::{Encoder, EncoderConfig};
        use openh264::formats::YUVBuffer;
        let (w, h) = (64usize, 48usize);
        let mut enc =
            Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut frames = Vec::new();
        for n in 0..3u8 {
            let mut i420 = vec![128u8; w * h * 3 / 2];
            i420[..w * h].fill(180u8.saturating_add(n));
            let yuv = YUVBuffer::from_vec(i420, w, h);
            let au = enc.encode(&yuv).unwrap().to_vec();
            dec.decode(&au, |f| frames.push(f)).unwrap();
        }
        assert!(!frames.is_empty());
        for f in &frames {
            assert_eq!((f.w, f.h), (64, 48));
            assert_eq!(f.data.len(), (f.stride * f.rows * 3 / 2) as usize);
            let luma = f.data[(f.stride * 10 + 10) as usize];
            assert!((150..=210).contains(&luma), "luma {luma}");
        }
        // Dropped frames return their buffers to the pool for reuse.
        drop(frames);
        assert!(!dec.pool.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn garbage_returns_err_without_panic() {
        let mut dec = Decoder::new().unwrap();
        let mut got = 0;
        // A P-slice before any keyframe, then noise: errors or empty, never a panic.
        let _ = dec.decode(&[0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x10, 0x20], |_| got += 1);
        let _ = dec.decode(&[0xff; 64], |_| got += 1);
        assert!(
            dec.decode(&[0, 0, 0, 1, 0x41, 1, 2, 3, 4, 5, 6, 7], |_| got += 1)
                .is_err()
        );
        assert_eq!(got, 0);
    }
}
