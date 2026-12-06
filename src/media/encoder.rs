//! Portable (platform-neutral) encoder types and Annex-B helpers.

use std::sync::Arc;

#[cfg_attr(target_os = "linux", allow(dead_code))] // constructed by the Windows backend; Linux backend comes later
#[derive(Clone, Copy, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

pub struct EncodedFrame {
    /// Annex-B H.264 access unit (start codes), SPS/PPS included on keyframes.
    /// Shared across WebRTC peers, replay buffer, and self-preview with zero extra copies.
    pub data: Arc<[u8]>,
    /// Capture timestamp, 100 ns units (same clock as WGC SystemRelativeTime / QPC).
    pub capture_time: i64,
    pub keyframe: bool,
    /// Time spent inside the encoder for this frame.
    pub encode_ms: f32,
}

/// Zero-allocation iterator over NAL units of an Annex-B buffer: yields (nal_type, payload incl. header).
pub fn nals(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    // Fast skip-by-3 Annex-B start code (`00 00 01`) finder: if `slice[i + 2] > 1`,
    // neither `i`, `i + 1`, nor `i + 2` can start a `00 00 01` code (~3x faster on compressed H.264).
    let find_sc = |slice: &[u8], from: usize| -> Option<usize> {
        let len = slice.len();
        let mut i = from;
        while i + 3 <= len {
            let b2 = slice[i + 2];
            if b2 > 1 {
                i += 3;
            } else if b2 == 1 {
                if slice[i] == 0 && slice[i + 1] == 0 {
                    return Some(i);
                }
                i += 3;
            } else {
                // b2 == 0: could be the 1st or 2nd zero of a start code at i+1 or i+2.
                i += 1;
            }
        }
        None
    };
    let mut next_start = find_sc(data, 0).map(|i| i + 3);
    std::iter::from_fn(move || {
        loop {
            let s = next_start?;
            let next_sc = find_sc(data, s);
            next_start = next_sc.map(|i| i + 3);
            let mut e = next_sc.unwrap_or(data.len());
            while e > s && data[e - 1] == 0 {
                e -= 1;
            }
            if s < e {
                return Some((data[s] & 0x1f, &data[s..e]));
            }
        }
    })
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
pub(crate) fn has_sps(data: &[u8]) -> bool {
    nals(data).any(|(t, _)| t == 7)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nal_split() {
        let d = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9,
        ];
        let v: Vec<_> = nals(&d).collect();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], (7, &[0x67, 1, 2][..]));
        assert_eq!(v[1], (8, &[0x68, 3][..]));
        assert_eq!(v[2], (5, &[0x65, 9, 9][..]));
        assert!(has_sps(&d));
    }
    #[test]
    fn nal_split_edge_cases() {
        // Empty, no start codes, 0x01 inside payload, 0x00 0x01 non-start-code, trailing zeros
        assert_eq!(nals(&[]).count(), 0);
        assert_eq!(nals(&[1, 2, 3, 4, 0, 1, 0, 0]).count(), 0);
        let d = [
            0, 0, 1, 0x67, 0x01, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x01, 0x65, 0xff, 0x00, 0x00,
        ];
        let v: Vec<_> = nals(&d).collect();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], (7, &[0x67, 0x01, 0x00, 0x01, 0x02][..]));
        assert_eq!(v[1], (5, &[0x65, 0xff][..]));
    }
}
