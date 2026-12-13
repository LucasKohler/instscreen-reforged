//! Portable video presets.

use super::encoder::{
    EncoderConfig, Layer, LayerSpec, SOFTWARE_LOW_BITRATE_BPS, SOFTWARE_MAX_FPS,
    SOFTWARE_MAX_HEIGHT, software_low_config,
};
use super::gpu::fit_size;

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
            layer: Layer::High,
        }
    }

    /// The two hardware layers this preset derives from one capture: the
    /// preset itself as [`Layer::High`] (1080p60 for the default preset)
    /// and, when it is not already identical, a [`Layer::Low`] capped at
    /// 720p30 ([`SOFTWARE_MAX_HEIGHT`]/[`SOFTWARE_MAX_FPS`], 2.5 Mbps).
    /// A preset already at or below the low cap collapses to the single
    /// high layer, so small/test presets keep their old behaviour.
    pub fn layer_plan(&self, src_w: u32, src_h: u32) -> Vec<LayerSpec> {
        let preset_h = self.height.max(2);
        let (hi_w, hi_h) = fit_size(src_w, src_h, preset_h);
        let hi_fps = self.fps.max(1);
        let high = LayerSpec::new(Layer::High, self.encoder_config(hi_w, hi_h));
        let low_h = preset_h.min(SOFTWARE_MAX_HEIGHT);
        let (low_w, low_hpx) = fit_size(src_w, src_h, low_h);
        let low_fps = hi_fps.min(SOFTWARE_MAX_FPS);
        if (low_w, low_hpx, low_fps) == (hi_w, hi_h, hi_fps) {
            return vec![high];
        }
        let low = LayerSpec::new(
            Layer::Low,
            EncoderConfig {
                width: low_w,
                height: low_hpx,
                fps: low_fps,
                bitrate: SOFTWARE_LOW_BITRATE_BPS.min(self.kbps.saturating_mul(1000).max(1)),
                layer: Layer::Low,
            },
        );
        vec![high, low]
    }

    /// The single layer offered when no GPU encoder is available: the
    /// plan's low layer when there is one, otherwise the preset itself
    /// capped by [`software_low_config`] (never above 720p30).
    pub fn software_layer_plan(&self, src_w: u32, src_h: u32) -> Vec<LayerSpec> {
        let plan = self.layer_plan(src_w, src_h);
        if let Some(low) = plan.iter().find(|s| s.layer == Layer::Low) {
            return vec![*low];
        }
        vec![LayerSpec::new(Layer::Low, software_low_config(plan[0].cfg))]
    }
}

/// Decimates a capture-time series to a target cadence (the low layer's
/// 30 fps out of a 60 fps capture, heartbeat resends included). Same
/// accumulator-peeking semantics as the capture limiter: `due` advances
/// by exactly one interval per accepted frame, a long gap restarts the
/// schedule from the frame, and a small tolerance absorbs jitter.
/// Timestamps are the shared capture clock (100 ns units), so the low
/// layer keeps the exact `capture_time` of the frame it was derived from.
#[derive(Debug, Clone)]
pub struct Cadence {
    interval: i64,
    due: i64,
}

impl Cadence {
    pub fn new(fps: u32) -> Self {
        Self {
            interval: 10_000_000 / i64::from(fps.max(1)),
            due: 0,
        }
    }

    /// True when a frame stamped `t` (100 ns) is due for this cadence.
    pub fn accept(&mut self, t: i64) -> bool {
        let tolerance = self.interval / 8;
        if t + tolerance < self.due {
            return false;
        }
        self.due = if t - self.due > self.interval {
            t + self.interval
        } else {
            self.due + self.interval
        };
        true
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

    // ---- 1.1: plano de camadas derivado da mesma captura ----

    #[test]
    fn layer_plan_1080p60_derives_720p30_low_from_same_source() {
        let p = Preset::ALL
            .iter()
            .map(|(_, p)| *p)
            .find(|p| p.height == 1080 && p.fps == 60)
            .expect("1080p60");
        let plan = p.layer_plan(1920, 1080);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].layer, Layer::High);
        assert_eq!(
            (plan[0].width(), plan[0].height(), plan[0].fps()),
            (1920, 1080, 60)
        );
        assert_eq!(plan[0].cfg.bitrate, 9_000_000);
        assert_eq!(plan[1].layer, Layer::Low);
        assert_eq!(
            (plan[1].width(), plan[1].height(), plan[1].fps()),
            (1280, 720, 30)
        );
        assert_eq!(plan[1].cfg.bitrate, SOFTWARE_LOW_BITRATE_BPS);
        // Fonte menor que 720p: as duas ficam no tamanho da fonte, sem upscale.
        let small = p.layer_plan(800, 600);
        assert_eq!((small[0].width(), small[0].height()), (800, 600));
        assert_eq!(
            (small[1].width(), small[1].height(), small[1].fps()),
            (800, 600, 30)
        );
    }

    #[test]
    fn layer_plan_collapses_when_preset_already_at_the_low_cap() {
        for p in [
            Preset {
                height: 720,
                fps: 30,
                kbps: 2500,
            },
            Preset {
                height: 180,
                fps: 15,
                kbps: 500,
            },
        ] {
            let plan = p.layer_plan(1920, 1080);
            assert_eq!(plan.len(), 1, "{p:?} não precisa de segunda camada");
            assert_eq!(plan[0].layer, Layer::High);
        }
        // 720p60: mesma resolução, cadências distintas -> duas camadas.
        let p60 = Preset {
            height: 720,
            fps: 60,
            kbps: 4000,
        };
        let plan = p60.layer_plan(1920, 1080);
        assert_eq!(plan.len(), 2);
        assert_eq!(
            (plan[1].width(), plan[1].height(), plan[1].fps()),
            (1280, 720, 30)
        );
        assert_eq!(plan[1].cfg.bitrate, SOFTWARE_LOW_BITRATE_BPS);
    }

    #[test]
    fn software_plan_is_single_layer_capped_at_720p30() {
        let p1080 = Preset::ALL[2].1;
        let sw = p1080.software_layer_plan(2560, 1440);
        assert_eq!(sw.len(), 1);
        assert_eq!(sw[0].layer, Layer::Low);
        assert_eq!(
            (sw[0].width(), sw[0].height(), sw[0].fps()),
            (1280, 720, 30)
        );
        // Preset já dentro do teto: camada única preserva o tamanho.
        let p720 = Preset::ALL[0].1;
        let sw720 = p720.software_layer_plan(1920, 1080);
        assert_eq!(sw720.len(), 1);
        assert_eq!(
            (sw720[0].width(), sw720[0].height(), sw720[0].fps()),
            (1280, 720, 30)
        );
    }

    #[test]
    fn cadence_decimates_60_to_30_on_the_capture_clock() {
        // Captura a 60 fps (intervalo 166667 em 100ns): a baixa sai a cada
        // 2 quadros, com o capture_time exato do quadro de origem.
        let step = 10_000_000 / 60;
        let mut c = Cadence::new(30);
        let base = 9_000_000_000_000;
        let accepted: Vec<i64> = (0..60)
            .map(|i| base + i * step)
            .filter(|&t| c.accept(t))
            .collect();
        assert!(
            (28..=31).contains(&accepted.len()),
            "{} quadros em 1 s",
            accepted.len()
        );
        assert!(
            accepted.windows(2).all(|w| w[1] > w[0]),
            "timestamps crescentes"
        );
        assert_eq!(accepted[0], base, "primeiro quadro da captura entra");
        // Heartbeat: após 200 ms parado, um reenvio é aceito na hora.
        assert!(c.accept(base + 60 * step + 2_000_000));
    }

    #[test]
    fn cadence_passes_source_at_or_below_target_rate() {
        let step = 10_000_000 / 30;
        let mut c = Cadence::new(30);
        let base = 5_000_000_000;
        let accepted = (0..30).filter(|&i| c.accept(base + i * step)).count();
        assert!(
            accepted >= 28,
            "fonte já a 30 fps não pode ser dizimada: {accepted}"
        );
    }

    #[test]
    fn heartbeat_due_after_200ms_without_new_frame() {
        assert!(!heartbeat_due(0, 10_000_000), "sem frame ainda");
        assert!(!heartbeat_due(1_000_000, 1_000_000));
        assert!(!heartbeat_due(1_000_000, 3_000_000), "exatos 200 ms");
        assert!(heartbeat_due(1_000_000, 3_000_001));
    }
}
