//! Portable video presets.

use super::encoder::{
    EncoderConfig, Layer, LayerSpec, SOFTWARE_LOW_BITRATE_BPS, software_low_config,
};
use super::gpu::fit_size;

/// Screen low layer: a real 360p30 rendition of the same capture, used
/// by screen thumbnails and the focused-track fallback. The bitrate is
/// the 720p30 software ceiling scaled by the quarter pixel area of 360p
/// (2.5 Mbps / 4 = 0.625 Mbps).
const SCREEN_LOW_HEIGHT: u32 = 360;
const SCREEN_LOW_FPS: u32 = 30;
const SCREEN_LOW_BITRATE_BPS: u32 = SOFTWARE_LOW_BITRATE_BPS / 4;

/// Webcam high layer ceiling: the camera's best mode up to 1080p
/// (see `crate::media::webcam::pick_best_mode`).
pub const WEBCAM_MAX_HEIGHT: u32 = 1080;
/// Webcam high frame-rate ceiling: talking-head video at 30 fps.
pub const WEBCAM_MAX_FPS: u32 = 30;
/// Webcam high bitrate at 1080p30 (scaled down for smaller modes).
pub const WEBCAM_HIGH_KBPS: u32 = 2500;
/// Webcam low layer: a real 360p30 rendition of the same capture.
pub const WEBCAM_LOW_HEIGHT: u32 = 360;
pub const WEBCAM_LOW_FPS: u32 = 30;
pub const WEBCAM_LOW_KBPS: u32 = 600;

/// Webcam high bitrate (kbps) for a mode of `width`x`height`: the
/// 1080p30 reference scaled by pixel area, clamped to a sane floor
/// and ceiling so a small camera never claims the full rate.
pub fn webcam_high_kbps(width: u32, height: u32) -> u32 {
    let area = u64::from(width) * u64::from(height);
    let full = 1920u64 * 1080;
    let scaled = u64::from(WEBCAM_HIGH_KBPS) * area / full.max(1);
    (scaled as u32).clamp(400, WEBCAM_HIGH_KBPS)
}

/// Layers actually started for a SECONDARY webcam pipeline (screen
/// already running), given which hardware encoder starts succeeded.
/// The low layer is attempted first so the fourth-session limit
/// (screen high+low, webcam high+low needed) degrades the webcam to
/// its low layer alone instead of eliminating it, and a missing low
/// layer is never papered over with a software encoder here (the
/// caller fails the track loudly). Returned in plan order (high
/// first) like every other plan. Test-only: the twins claim sessions
/// inline and tests pin this decision table.
#[cfg(test)]
pub fn secondary_started_layers(
    low_ok: bool,
    high_ok: bool,
    low: super::encoder::LayerSpec,
    high: super::encoder::LayerSpec,
) -> Vec<super::encoder::LayerSpec> {
    let mut out = Vec::new();
    if high_ok {
        out.push(high);
    }
    if low_ok {
        out.push(low);
    }
    out
}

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
                kbps: 12000,
            },
        ),
        (
            "1440p · 60",
            Preset {
                height: 1440,
                fps: 60,
                kbps: 16000,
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
    /// and, when it is not already identical, a real [`Layer::Low`]
    /// capped at 360p30 (`SCREEN_LOW_HEIGHT`/`SCREEN_LOW_FPS`, bitrate
    /// scaled to 0.625 Mbps for screen text). This is the layer screen
    /// thumbnails and the focused-track fallback actually decode to.
    /// A preset already at or below the low cap collapses to the single
    /// high layer, so small/test presets keep their old behaviour.
    pub fn layer_plan(&self, src_w: u32, src_h: u32) -> Vec<LayerSpec> {
        let preset_h = self.height.max(2);
        let (hi_w, hi_h) = fit_size(src_w, src_h, preset_h);
        let hi_fps = self.fps.max(1);
        let high = LayerSpec::new(Layer::High, self.encoder_config(hi_w, hi_h));
        let low_h = preset_h.min(SCREEN_LOW_HEIGHT);
        let (low_w, low_hpx) = fit_size(src_w, src_h, low_h);
        let low_fps = hi_fps.min(SCREEN_LOW_FPS);
        if (low_w, low_hpx, low_fps) == (hi_w, hi_h, hi_fps) {
            return vec![high];
        }
        let low = LayerSpec::new(
            Layer::Low,
            EncoderConfig {
                width: low_w,
                height: low_hpx,
                fps: low_fps,
                bitrate: SCREEN_LOW_BITRATE_BPS.min(self.kbps.saturating_mul(1000).max(1)),
                layer: Layer::Low,
            },
        );
        vec![high, low]
    }

    /// The webcam track's two layers (etapa 3, 2.1): high is the
    /// camera's best mode capped at 1080p30 (`WEBCAM_MAX_HEIGHT` /
    /// `WEBCAM_MAX_FPS`, bitrate scaled by area) and low is a real
    /// 360p30 rendition of the same capture. The webcam is an
    /// independent track: both rates are fixed at 30 fps here, so
    /// the SCREEN preset's chosen fps never drags the webcam (low
    /// included) below 30 when the camera can deliver it. A camera
    /// whose best mode already fits inside the low cap collapses to
    /// ONE layer tagged `Low` (the low rendition itself): selectable
    /// as the thumbnails'/fallback layer without encoding the same
    /// picture twice.
    pub fn webcam_layer_plan(&self, src_w: u32, src_h: u32) -> Vec<LayerSpec> {
        let (hi_w, hi_h) = fit_size(src_w, src_h, WEBCAM_MAX_HEIGHT);
        let high = LayerSpec::new(
            Layer::High,
            EncoderConfig {
                width: hi_w,
                height: hi_h,
                fps: WEBCAM_MAX_FPS,
                bitrate: webcam_high_kbps(hi_w, hi_h).saturating_mul(1000),
                layer: Layer::High,
            },
        );
        let (low_w, low_h) = fit_size(src_w, src_h, WEBCAM_LOW_HEIGHT);
        let low = LayerSpec::new(
            Layer::Low,
            EncoderConfig {
                width: low_w,
                height: low_h,
                fps: WEBCAM_LOW_FPS,
                bitrate: WEBCAM_LOW_KBPS.saturating_mul(1000),
                layer: Layer::Low,
            },
        );
        if (low_w, low_h) == (hi_w, hi_h) {
            return vec![low];
        }
        vec![high, low]
    }

    /// The single layer offered when no GPU encoder is available: the
    /// preset itself capped by [`software_low_config`] (never above
    /// 720p30 / 2.5 Mbps), tagged [`Layer::Low`]. It deliberately does
    /// not reuse the hardware 360p30 low layer: software H.264's ceiling
    /// is 720p30 regardless of the hardware plan.
    pub fn software_layer_plan(&self, src_w: u32, src_h: u32) -> Vec<LayerSpec> {
        let plan = self.layer_plan(src_w, src_h);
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
        // VBV de 2 quadros a 60 fps, em bytes (unidade do MF): 12 Mbps -> 50_000 B.
        assert_eq!(vbv_buffer_bytes(cfg.bitrate, cfg.fps), 50_000);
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
    fn layer_plan_1080p60_derives_360p30_low_from_same_source() {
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
        assert_eq!(plan[0].cfg.bitrate, 12_000_000);
        assert_eq!(plan[1].layer, Layer::Low);
        assert_eq!(
            (plan[1].width(), plan[1].height(), plan[1].fps()),
            (640, 360, 30)
        );
        assert_eq!(plan[1].cfg.bitrate, SCREEN_LOW_BITRATE_BPS);
        // Fonte 800x600: alta mantém o tamanho da fonte; baixa cabe em
        // 360p mantendo a proporção (480x360), sem upscale.
        let small = p.layer_plan(800, 600);
        assert_eq!((small[0].width(), small[0].height()), (800, 600));
        assert_eq!(
            (small[1].width(), small[1].height(), small[1].fps()),
            (480, 360, 30)
        );
        assert_eq!(small[1].cfg.bitrate, SCREEN_LOW_BITRATE_BPS);
    }

    #[test]
    fn modo_leve_thumbnails360_uses_real_360p30_screen_low_layer() {
        let p = Preset::ALL
            .iter()
            .map(|(_, p)| *p)
            .find(|p| p.height == 1080 && p.fps == 60)
            .expect("1080p60");
        let plan = p.layer_plan(1920, 1080);
        let low = plan
            .iter()
            .find(|s| s.layer == Layer::Low)
            .expect("camada baixa de tela");
        assert_eq!(
            (low.width(), low.height(), low.fps()),
            (640, 360, 30),
            "Thumbnails360 precisa de uma baixa 360p30 real"
        );
        assert!(low.height() <= 360);
        assert!(low.fps() <= 30);
        assert!(
            low.cfg.bitrate > 0 && low.cfg.bitrate <= SOFTWARE_LOW_BITRATE_BPS / 2,
            "bitrate proporcional ao 360p30, não o teto de 720p30: {}",
            low.cfg.bitrate
        );
    }

    #[test]
    fn layer_plan_collapses_when_preset_already_at_the_low_cap() {
        for p in [
            Preset {
                height: 360,
                fps: 30,
                kbps: 625,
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
        // 720p30 e 720p60: a alta fica em 720p e a baixa desce para 360p30.
        for (fps, kbps) in [(30, 2500), (60, 4000)] {
            let p = Preset {
                height: 720,
                fps,
                kbps,
            };
            let plan = p.layer_plan(1920, 1080);
            assert_eq!(plan.len(), 2, "{p:?}");
            assert_eq!(
                (plan[1].width(), plan[1].height(), plan[1].fps()),
                (640, 360, 30)
            );
            assert_eq!(plan[1].cfg.bitrate, SCREEN_LOW_BITRATE_BPS);
        }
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
    fn webcam_plan_high_is_best_mode_up_to_1080p30_and_low_is_real_360p30() {
        // Preset 1080p60 não vaza para a webcam: alta é o melhor modo
        // até 1080p a no máximo 30 fps; baixa é 360p30 de verdade
        // (tamanho e cadência do encoder, não só rótulo).
        let p = Preset::ALL[2].1;
        let plan = p.webcam_layer_plan(1920, 1080);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].layer, Layer::High);
        assert_eq!(
            (plan[0].width(), plan[0].height(), plan[0].fps()),
            (1920, 1080, 30)
        );
        assert_eq!(plan[0].cfg.bitrate, 2_500_000);
        assert_eq!(plan[1].layer, Layer::Low);
        assert_eq!(
            (plan[1].width(), plan[1].height(), plan[1].fps()),
            (640, 360, 30)
        );
        assert_eq!(plan[1].cfg.bitrate, WEBCAM_LOW_KBPS * 1000);
        // Câmera 720p: alta fica no tamanho dela (sem upscale), taxa escala.
        let plan = p.webcam_layer_plan(1280, 720);
        assert_eq!((plan[0].width(), plan[0].height()), (1280, 720));
        assert_eq!(plan[0].cfg.bitrate, webcam_high_kbps(1280, 720) * 1000);
        assert!(
            plan[0].cfg.bitrate < 2_500_000,
            "720p não cobra taxa de 1080p"
        );
        // Câmera 4K: alta capa em 1080p (melhor modo até 1080p).
        let plan = p.webcam_layer_plan(3840, 2160);
        assert_eq!((plan[0].width(), plan[0].height()), (1920, 1080));
        // Câmera 360p30: uma camada só (baixa == alta).
        let plan = p.webcam_layer_plan(640, 360);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].fps(), 30);
        assert_eq!(webcam_high_kbps(1920, 1080), WEBCAM_HIGH_KBPS);
        assert_eq!(webcam_high_kbps(320, 180), 400, "piso da taxa alta");
    }

    #[test]
    fn secondary_fourth_session_failure_keeps_only_real_low() {
        // Quarta sessão de encoder indisponível: a webcam secundária
        // degrada para só a baixa 360p30 (nunca some, nunca vira
        // software), mantendo a ordem do plano (alta primeiro).
        let p = Preset::ALL[2].1;
        let plan = p.webcam_layer_plan(1920, 1080);
        let (high, low) = (plan[0], plan[1]);
        let started = secondary_started_layers(true, false, low, high);
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].layer, Layer::Low);
        assert_eq!(
            (started[0].width(), started[0].height(), started[0].fps()),
            (640, 360, 30)
        );
        assert_eq!(secondary_started_layers(true, true, low, high).len(), 2);
        assert_eq!(secondary_started_layers(false, true, low, high), vec![high]);
        assert!(
            secondary_started_layers(false, false, low, high).is_empty(),
            "sem hardware: faixa falha explicitamente, sem software silencioso"
        );
    }

    #[test]
    fn webcam_plan_screen_preset_fps_never_drags_webcam_below_30() {
        // Regressão da 2.1 (correção Linux): a taxa escolhida para a
        // TELA é o fps do preset compartilhado, mas a webcam é uma
        // faixa independente — nenhum preset de tela pode reduzir a
        // baixa da webcam abaixo de 30 fps (nem inflar a alta acima).
        for fps in [1, 15, 30, 60, 240] {
            let p = Preset {
                height: 1080,
                fps,
                kbps: 9000,
            };
            let plan = p.webcam_layer_plan(1920, 1080);
            assert_eq!(plan.len(), 2, "preset de tela a {fps} fps");
            assert_eq!(plan[0].layer, Layer::High);
            assert_eq!(plan[0].fps(), 30, "alta com preset de tela a {fps} fps");
            assert_eq!(plan[1].layer, Layer::Low);
            assert_eq!(plan[1].fps(), 30, "baixa com preset de tela a {fps} fps");
        }
    }

    #[test]
    fn webcam_plan_single_mode_fitting_low_is_one_selectable_low_layer() {
        // Regressão da 2.1 (correção Linux): um único modo de câmera
        // que cabe na baixa (<=360p) colapsa para UMA camada só — sem
        // dupla codificação da mesma imagem — mas etiquetada `Low`,
        // para continuar selecionável como baixa (miniaturas não
        // ampliadas e fallback) a 30 fps qualquer que seja o preset
        // de tela.
        use crate::media::encoder::{EncoderKind, EncoderState};
        for fps in [15, 30, 60] {
            let p = Preset {
                height: 1080,
                fps,
                kbps: 9000,
            };
            for (w, h) in [(640, 360), (320, 180), (352, 288)] {
                let plan = p.webcam_layer_plan(w, h);
                assert_eq!(plan.len(), 1, "{w}x{h} com preset de tela a {fps} fps");
                assert_eq!(plan[0].layer, Layer::Low, "{w}x{h}");
                assert_eq!(plan[0].cfg.layer, Layer::Low, "{w}x{h}");
                assert_eq!(
                    (plan[0].width(), plan[0].height(), plan[0].fps()),
                    (w, h, 30),
                    "{w}x{h} com preset de tela a {fps} fps"
                );
                assert_eq!(plan[0].cfg.bitrate, WEBCAM_LOW_KBPS * 1000, "{w}x{h}");
                // Titular/fallback: a camada única é a utilizável.
                let state = EncoderState::new(EncoderKind::Hardware, String::new(), &plan, false);
                assert_eq!(state.usable_layer(), Some(Layer::Low), "{w}x{h}");
                assert_eq!(state.layer_info(Layer::Low).map(|i| i.fps), Some(30));
            }
        }
        // Logo acima da baixa continua havendo as duas camadas.
        let p = Preset::ALL[2].1;
        let plan = p.webcam_layer_plan(1280, 720);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[1].layer, Layer::Low);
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
