//! Portable video presets.

use super::encoder::EncoderConfig;

/// Static screen: repeat the last frame at 5 fps (200 ms in 100 ns units).
pub const HEARTBEAT_100NS: i64 = 2_000_000;

/// True when the last captured frame is older than the heartbeat interval
/// (zero/negative stamp means no frame captured yet). Shared by both
/// pipeline twins so a static screen keeps resending its last frame.
pub fn heartbeat_due(last_100ns: i64, now_100ns: i64) -> bool {
    last_100ns > 0 && now_100ns - last_100ns > HEARTBEAT_100NS
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Preset {
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
}

impl Preset {
    pub const ALL: [(&'static str, Preset); 4] = [
        (
            "720p · 30",
            Preset {
                height: 720,
                fps: 30,
                kbps: 2500,
            },
        ),
        (
            "720p · 60",
            Preset {
                height: 720,
                fps: 60,
                kbps: 4000,
            },
        ),
        (
            "1080p · 60",
            Preset {
                height: 1080,
                fps: 60,
                kbps: 9000,
            },
        ),
        (
            "1440p · 60",
            Preset {
                height: 1440,
                fps: 60,
                kbps: 10000,
            },
        ),
    ];

    /// Encoder configuration for an output size through this preset: the one
    /// real config path both pipeline twins build their encoder from. The
    /// preset bitrate is only the ceiling -- the session caps it by capacity
    /// (per-viewer BWE and upload/N) through `Hub::target_kbps`.
    pub fn encoder_config(&self, width: u32, height: u32) -> EncoderConfig {
        EncoderConfig {
            width,
            height,
            fps: self.fps.max(1),
            bitrate: self.kbps.saturating_mul(1000),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoder::{level_4_2_fits, vbv_buffer_bytes};

    // Caminho real de configuração: Preset::ALL -> encoder_config (o mesmo
    // helper que os dois pipelines usam) -> bitrate/VBV/nível do encoder.
    // 8-12 Mbps só no modo 1080p60; modos menores ficam como estavam.
    #[test]
    fn preset_1080p60_uses_8_to_12_mbps_only_for_that_mode() {
        let p1080 = Preset::ALL
            .iter()
            .map(|(_, p)| p)
            .find(|p| p.height == 1080 && p.fps == 60)
            .expect("preset 1080p60");
        assert!(
            (8_000..=12_000).contains(&p1080.kbps),
            "kbps={}",
            p1080.kbps
        );
        let cfg = p1080.encoder_config(1920, 1080);
        assert_eq!((cfg.width, cfg.height, cfg.fps), (1920, 1080, 60));
        assert!(
            (8_000_000..=12_000_000).contains(&cfg.bitrate),
            "bitrate={}",
            cfg.bitrate
        );
        // VBV de 2 quadros a 60 fps, em bytes (unidade do MF): 9 Mbps -> 37_500 B.
        assert_eq!(vbv_buffer_bytes(cfg.bitrate, cfg.fps), 37_500);
        assert!(level_4_2_fits(cfg.width, cfg.height, cfg.fps));
        let p720 = Preset::ALL
            .iter()
            .map(|(_, p)| p)
            .find(|p| p.height == 720 && p.fps == 30)
            .expect("preset 720p30");
        assert_eq!(p720.kbps, 2500);
        assert!(p720.encoder_config(1280, 720).bitrate < 8_000_000);
    }

    #[test]
    fn heartbeat_due_after_200ms_without_new_frame() {
        assert!(!heartbeat_due(0, 10_000_000), "sem frame ainda");
        assert!(!heartbeat_due(1_000_000, 1_000_000));
        assert!(!heartbeat_due(1_000_000, 3_000_000), "exatos 200 ms");
        assert!(heartbeat_due(1_000_000, 3_000_001));
    }
}
