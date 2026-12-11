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

/// Minimum spacing between IDR emissions on one layer (all requesters summed).
pub const IDR_MIN_INTERVAL_MS: u64 = 1_000;
/// Safety IDR: force one when the last emitted IDR is about this old.
pub const IDR_SAFETY_INTERVAL_MS: u64 = 10_000;
/// How long an approved force may stay unemitted before it may be approved again.
const IDR_FORCE_TIMEOUT_MS: u64 = 2_000;
/// VBV depth in frames, for every backend (converted into each backend's unit).
#[cfg(any(windows, test))]
pub const VBV_FRAMES: u64 = 2;

/// VBV buffer size for two frames, in bytes (the Media Foundation
/// `AVEncCommonBufferSize` unit). VA-API uses kbit instead (see `media::venc`).
#[cfg(any(windows, test))] // only the Windows backend (and tests) uses bytes.
pub fn vbv_buffer_bytes(bitrate_bps: u32, fps: u32) -> u32 {
    let fps = u64::from(fps.max(1));
    let bytes = u64::from(bitrate_bps) * VBV_FRAMES / (fps * 8);
    bytes.clamp(1, u64::from(u32::MAX)) as u32
}

/// True when the mode fits H.264 level 4.2 limits (8704 macroblocks/frame,
/// 522240 macroblocks/s). Modes above it leave the level to the driver.
pub fn level_4_2_fits(width: u32, height: u32, fps: u32) -> bool {
    let mb_frame = u64::from(width).div_ceil(16) * u64::from(height).div_ceil(16);
    mb_frame <= 8_704 && mb_frame * u64::from(fps.max(1)) <= 522_240
}

/// Global IDR gate for one encoder/layer: sums keyframe requests from every
/// viewer (PLI/FIR), the local preview and the safety timer, and approves at
/// most one forced IDR per [`IDR_MIN_INTERVAL_MS`], restarting its clock only
/// when an IDR is actually emitted ([`IdrGate::note_emitted`]) -- never at
/// request or approval time. Requests inside the window coalesce into one
/// pending force; a safety force is due about [`IDR_SAFETY_INTERVAL_MS`]
/// after the last emission. All times are a caller-supplied monotonic ms
/// clock (synthetic in tests, a thread-local `Instant` epoch in production).
///
/// The owner polls it once per frame being encoded: `true` means "make this
/// frame an IDR". An approval suppresses further approvals until the IDR is
/// emitted or [`IDR_FORCE_TIMEOUT_MS`] passes without one (dropped frame or a
/// driver that ignored the force); in that case the request is still unmet,
/// so the next poll approves a retry instead of forgetting it.
#[derive(Debug, Default)]
pub struct IdrGate {
    last_emitted_ms: Option<u64>,
    pending: bool,
    force_in_flight_since: Option<u64>,
}

impl IdrGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// One viewer/preview asking for a keyframe. Bursts coalesce: this only
    /// marks a pending request, however many times it is called.
    pub fn request(&mut self) {
        self.pending = true;
    }

    /// True when the next encoded frame should be forced to IDR: a pending
    /// request or the safety timer, with the 1 s window open.
    pub fn poll(&mut self, now_ms: u64) -> bool {
        if let Some(since) = self.force_in_flight_since {
            if now_ms.saturating_sub(since) < IDR_FORCE_TIMEOUT_MS {
                return false;
            }
            // Approved but never emitted: the viewer is still waiting for a
            // decodable picture, so keep the request pending and retry below
            // (the 1 s window is still open: `last_emitted_ms` did not move).
            self.force_in_flight_since = None;
            self.pending = true;
        }
        let window_open = self
            .last_emitted_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= IDR_MIN_INTERVAL_MS);
        if !window_open {
            return false;
        }
        if self.pending || self.safety_due(now_ms) {
            self.pending = false;
            self.force_in_flight_since = Some(now_ms);
            true
        } else {
            false
        }
    }

    /// Records the emission of an encoded frame. Only an IDR restarts the
    /// clock, and it also satisfies any pending request (whoever caused it).
    pub fn note_emitted(&mut self, now_ms: u64, keyframe: bool) {
        if keyframe {
            self.last_emitted_ms = Some(now_ms);
            self.pending = false;
            self.force_in_flight_since = None;
        }
    }

    fn safety_due(&self, now_ms: u64) -> bool {
        self.last_emitted_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= IDR_SAFETY_INTERVAL_MS)
    }
}

pub struct EncodedFrame {
    /// Annex-B H.264 access unit (start codes), SPS/PPS included on keyframes.
    /// Shared across WebRTC peers and self-preview with zero extra copies.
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

/// True when the access unit carries an IDR slice (NAL type 5) -- unlike the
/// generic "keyframe" flags several backends expose (MF CleanPoint, the VA
/// DELTA_UNIT flag), an IDR is the picture a viewer can actually start
/// decoding from, so only it restarts the [`IdrGate`] clock and satisfies a
/// pending request.
pub fn has_idr(data: &[u8]) -> bool {
    nals(data).any(|(t, _)| t == 5)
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

    // ---- 2.1: teto global de 1 IDR/s por camada + segurança ~10 s ----
    // Relógio sintético em ms dirigido pelos testes; `request` soma PLI/FIR
    // de todos os espectadores (e o pedido de preview/segurança passa pelo
    // mesmo portão no encoder), `note_emitted` é chamado na emissão real.

    #[test]
    fn idr_burst_from_many_viewers_coalesces_to_one_per_second() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true); // IDR inicial da sessão
        for t in (100..1_000).step_by(100) {
            g.request();
            assert!(!g.poll(t), "rajada em {t} ms não pode furar o teto");
        }
        g.request();
        assert!(g.poll(1_000), "a rajada coalescida sai 1 s após a emissão");
        g.request();
        assert!(!g.poll(1_100), "com a força já aprovada/em voo, nada novo");
        g.note_emitted(1_100, true);
        g.request();
        assert!(!g.poll(2_099));
        assert!(g.poll(2_100));
    }

    #[test]
    fn idr_clock_restarts_at_emission_not_at_request() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        g.request();
        assert!(!g.poll(900));
        assert!(g.poll(1_000), "aprovado 1 s após a emissão anterior");
        // O IDR só sai 900 ms depois (latência do encoder): o relógio é da emissão.
        g.note_emitted(1_900, true);
        g.request();
        assert!(!g.poll(2_500), "1,5 s do pedido, mas só 600 ms da emissão");
        assert!(!g.poll(2_899));
        assert!(g.poll(2_900));
    }

    #[test]
    fn idr_safety_fires_about_10s_after_last_emission() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        assert!(!g.poll(9_999), "sem pedido e sem segurança vencida");
        assert!(g.poll(10_000));
        g.note_emitted(10_400, true); // emissão atrasada empurra a próxima
        assert!(!g.poll(20_399));
        assert!(g.poll(20_400));
    }

    #[test]
    fn spontaneous_idr_satisfies_pending_request() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        g.request();
        assert!(!g.poll(500));
        g.note_emitted(600, true); // troca de cena / recriação do encoder
        assert!(!g.poll(1_600), "pedido já atendido por este IDR");
        g.request();
        assert!(g.poll(1_600), "pedido novo, janela aberta");
    }

    #[test]
    fn idr_force_timeout_allows_retry_when_encoder_ignores_force() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        g.request();
        assert!(g.poll(1_000));
        assert!(!g.poll(2_999), "força de 1 s atrás ainda pode estar em voo");
        // Sem emissão e sem pedido novo: o pedido original continua não
        // atendido, então o timeout aprova a nova tentativa.
        assert!(g.poll(3_000), "2 s sem emissão: tenta de novo");
        assert!(!g.poll(3_100), "nova tentativa em voo");
        g.note_emitted(3_200, true);
        g.request();
        assert!(!g.poll(4_199));
        assert!(
            g.poll(4_200),
            "relógio reiniciou na emissão da nova tentativa"
        );
    }

    #[test]
    fn non_idr_keyframe_does_not_restart_clock_or_satisfy_request() {
        // Um quadro-chave genérico (sem slice IDR) não serve para decodificar
        // do zero: quem chamou `note_emitted` deve passar `has_idr(au)`.
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        g.request();
        assert!(!g.poll(500));
        g.note_emitted(600, false); // keyframe genérico, não-IDR
        assert!(!g.poll(999), "o relógio continua o do IDR de t=0");
        assert!(g.poll(1_000), "pedido segue pendente e sai na janela");
    }

    #[test]
    fn has_idr_detects_nal_type_5_only() {
        assert!(has_idr(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 9]));
        assert!(!has_idr(&[0, 0, 0, 1, 0x41, 9, 9])); // slice não-IDR
        assert!(!has_idr(&[]));
    }

    #[test]
    fn vbv_buffer_is_two_frames_in_bytes() {
        assert_eq!(vbv_buffer_bytes(9_000_000, 60), 37_500);
        assert_eq!(vbv_buffer_bytes(2_500_000, 30), 20_833);
        assert_eq!(vbv_buffer_bytes(9_000_000, 0), 9_000_000 * 2 / 8);
    }

    #[test]
    fn level_4_2_fits_only_modes_within_its_limits() {
        assert!(level_4_2_fits(1920, 1080, 60));
        assert!(level_4_2_fits(1280, 720, 60));
        assert!(level_4_2_fits(1920, 1080, 30));
        assert!(!level_4_2_fits(2560, 1440, 60), "1440p60 exige nível maior");
        assert!(
            !level_4_2_fits(1920, 1080, 120),
            "1080p120 passa do teto de MB/s"
        );
    }
}
