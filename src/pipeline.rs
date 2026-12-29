//! capture (WGC) -> GPU convert (NV12) -> hardware encoders, all on the GPU.
//!
//! One capture feeds every effective layer (1.1): each layer has its own
//! converter (output size) and its own independent H.264 encoder, gated by
//! its own cadence on the shared capture clock, so the 720p30 sibling is
//! decimated from the same frames the 1080p60 primary encodes. When no GPU
//! encoder starts, the pipeline falls back to the single software layer
//! (capped at 720p30, system-memory frames read back through staging).
//! The sink receives every layer's access units tagged with their layer;
//! the session forwards only the usable one to the current RTC sender.

pub(crate) use crate::media::pipeline::*;

use anyhow::Result;
use std::sync::atomic::Ordering::{Acquire, Relaxed};
use std::sync::{Arc, Mutex};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

use crate::capture::{Capture, Source};
use crate::encoder::{
    EncodedFrame, Encoder, EncoderState, Layer, LayerSpec, ProducerGenerations, Track, UsableLayer,
    next_producer_id, software_low_config,
};
use crate::gpu::{Converter, Gpu, SendCom};
use crate::media::vdec::copy_nv12_staging;
use crate::stats::Stats;

/// One converted NV12 picture on its way to a layer's encoder: a GPU ring
/// texture for the hardware MFT, or tightly packed system-memory bytes
/// (read back through staging) for the synchronous software MFT.
#[derive(Clone)]
enum ConvertedFrame {
    Gpu(Arc<SendCom<ID3D11Texture2D>>),
    Sys(Arc<[u8]>),
}

fn push_converted(enc: &Encoder, frame: &ConvertedFrame, t: i64) {
    match frame {
        ConvertedFrame::Gpu(tex) => enc.push(tex.clone(), t),
        ConvertedFrame::Sys(bytes) => enc.push_system(bytes.clone(), t),
    }
}

/// Per-layer state shared between the capture callback and the heartbeat
/// thread: the last converted frame (re-sent on a static screen so new
/// viewers still get a keyframe) and the cadence decimator. The cadence is
/// advanced only by frames this layer actually encodes.
struct LayerShared {
    last: Option<(ConvertedFrame, i64)>,
    cadence: Cadence,
}

/// Staging texture for the software readback at one layer's output size.
fn staging_texture(gpu: &Gpu, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe {
        gpu.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
    }
    Ok(tex.unwrap())
}

/// Copies one converted NV12 texture into system memory through the
/// staging texture (tightly packed, `w*h*3/2` bytes) for the sync MFT.
fn readback_nv12(
    gpu: &Gpu,
    staging: &ID3D11Texture2D,
    tex: &ID3D11Texture2D,
    w: u32,
    h: u32,
) -> Option<Arc<[u8]>> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let mapped_ok = unsafe {
        gpu.context.CopyResource(staging, tex);
        gpu.context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .is_ok()
    };
    if !mapped_ok {
        return None;
    }
    let pitch = mapped.RowPitch as usize;
    let copied = (|| {
        let total = pitch.checked_mul((h as usize).checked_mul(3)? / 2)?;
        let ptr = mapped.pData as *const u8;
        if ptr.is_null() {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, total) };
        let mut data = Vec::with_capacity((w as usize) * (h as usize) * 3 / 2);
        copy_nv12_staging(slice, pitch, h as usize, w as usize, h as usize, &mut data).ok()?;
        Some(Arc::from(data))
    })();
    unsafe {
        gpu.context.Unmap(staging, 0);
    }
    copied
}

pub struct VideoPipeline {
    // Field order = drop order: stop capture + heartbeat first, then drain the encoders.
    capture: Capture,
    heartbeat: Option<std::thread::JoinHandle<()>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    /// Usable (primary) encoder -- the one the current RTC sender consumes.
    pub encoder: Arc<Encoder>,
    /// Every effective layer's encoder, in plan order (primary first when
    /// hardware serves both layers).
    pub encoders: Vec<Arc<Encoder>>,
    /// The one delivery lock every encoder sink wrapper serializes on:
    /// the session arms a layer switch under it (see
    /// [`VideoPipeline::arm_usable_switch`]), so no AU can be in flight
    /// between the gate's arming and its own consumption.
    shared_sink: SharedSink,
    /// Effective backend + layers for the session screen (1.2).
    pub encoder_state: EncoderState,
    pub stats: Arc<Stats>,
    pub out_w: u32,
    pub out_h: u32,
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(h) = self.heartbeat.take() {
            h.thread().unpark();
            let _ = h.join();
        }
        // Stop every layer's encoder thread/MFT now; the fields below
        // (capture first, then the encoder `Arc`s) finish the teardown
        // and each `Encoder::drop` joins its thread.
        for enc in &self.encoders {
            enc.request_stop();
        }
    }
}

type SharedSink = Arc<Mutex<Box<dyn FnMut(&EncodedFrame) + Send>>>;

/// The layer whose frames the encode stats count: the High layer
/// when a High encoder actually started, otherwise the sole
/// started layer (a lone hardware Low, or the single software
/// fallback). Keyed on what REALLY started, never on the plan:
/// with only Low hardware up, counting planned-High would count
/// nothing at all.
fn stats_source_layer(started_layers: &[Layer]) -> Layer {
    if started_layers.contains(&Layer::High) {
        Layer::High
    } else {
        started_layers[0]
    }
}

/// Sink wrapper for one encoder thread: stats count only the usable
/// layer (so fps/encode stats describe the sent stream), while
/// every layer's access units reach the shared sink tagged with
/// their layer. The usable layer lives in a shared cell because
/// the sinks are created while the encoders start, before which
/// of them actually come up is known; the cell is set to
/// [`stats_source_layer`] immediately after the start outcomes
/// are known (no frames flow before capture starts), so each
/// frame is counted at most once -- by the layer that really
/// started as usable, High or the sole Low/fallback.
fn encoder_sink(
    stats: Arc<Stats>,
    usable: Arc<Mutex<Layer>>,
    shared: &SharedSink,
    producer_id: u64,
    generations: Arc<Mutex<ProducerGenerations>>,
) -> impl FnMut(EncodedFrame) + Send + 'static {
    let shared = shared.clone();
    move |mut f| {
        let counted = usable.lock().map(|u| f.layer == *u).unwrap_or(false);
        if counted {
            stats.on_encoded(f.data.len(), f.encode_ms, f.keyframe);
        }
        if let Ok(mut cb) = shared.lock() {
            // Producer-discontinuity signalling, serialized with
            // delivery on this same lock: the generation is assigned
            // in delivery order and stamped before the session sink
            // (the RTC router) can route the AU.
            if let Ok(mut g) = generations.lock() {
                f.producer = g.stamp(producer_id, f.layer);
            }
            cb(&f);
        }
    }
}

impl VideoPipeline {
    pub fn start(
        gpu: Arc<Gpu>,
        src: &Source,
        preset: Preset,
        cursor: bool,
        sink: impl FnMut(&EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        Self::start_for(gpu, src, preset, cursor, Track::Screen, false, sink)
    }

    /// One independent track's pipeline (etapa 3, 2.1): `track` picks
    /// the layer plan (screen preset plan vs webcam best-mode/360p30
    /// plan) and `secondary` marks the webcam riding beside an
    /// already-running screen pipeline. A secondary starts its low
    /// hardware layer first and never falls back to a software
    /// encoder: when the fourth encoder session is refused the
    /// webcam keeps only its real 360p30 low layer (explicit log),
    /// and when no hardware layer starts at all the track fails
    /// loudly instead of silently spending CPU. A primary keeps the
    /// established explicit software fallback when no GPU encoder
    /// serves it.
    pub fn start_for(
        gpu: Arc<Gpu>,
        src: &Source,
        preset: Preset,
        cursor: bool,
        track: Track,
        secondary: bool,
        sink: impl FnMut(&EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        let stats = Arc::new(Stats::default());
        let (src_w, src_h) = crate::capture::source_size(src)?;
        if src_w < 2 || src_h < 2 {
            anyhow::bail!("A janela está minimizada ou sem tamanho válido.");
        }
        let hw_plan = if track == Track::Webcam {
            preset.webcam_layer_plan(src_w, src_h)
        } else {
            preset.layer_plan(src_w, src_h)
        };
        // The webcam is an independent track (2.1): its capture runs
        // at the webcam plan's own rate (30 fps), never at the screen
        // preset's chosen fps, so a low screen rate cannot drag the
        // webcam low below 30 when the camera can deliver it. The
        // screen track keeps the preset rate (adaptive FPS included).
        let fps = if track == Track::Webcam {
            hw_plan
                .iter()
                .map(|s| s.fps())
                .max()
                .unwrap_or_else(|| preset.fps.max(1))
        } else {
            preset.fps.max(1)
        };
        // Planned usable layer, only the cell's initial value: the
        // sinks are built during the start attempts below, but the
        // cell is corrected to the layer that REALLY started
        // (`stats_source_layer`) before capture ever flows -- with
        // only Low hardware up, Low frames must be the counted ones.
        let hw_usable = hw_plan
            .iter()
            .find(|s| s.layer == Layer::High)
            .map(|s| s.layer)
            .unwrap_or(hw_plan[0].layer);
        let stats_usable = Arc::new(Mutex::new(hw_usable));
        let shared_sink: SharedSink = Arc::new(Mutex::new(Box::new(sink)));
        let generations = Arc::new(Mutex::new(ProducerGenerations::new()));

        // Hardware first for every planned layer, each best-effort
        // after the first success (a session with only one layer still
        // works). A secondary track attempts its LOW layer first, so
        // a refused fourth encoder session degrades the webcam to
        // its real low layer instead of eliminating it. Only a
        // primary with no hardware layer at all takes the established
        // explicit software fallback (single capped layer); a
        // secondary fails loudly instead (see `start_for`).
        let mut attempt_order: Vec<usize> = (0..hw_plan.len()).collect();
        if secondary {
            attempt_order.sort_by_key(|&i| hw_plan[i].layer != Layer::Low);
        }
        let mut started: Vec<(LayerSpec, Arc<Encoder>)> = Vec::new();
        let mut hw_err: Option<anyhow::Error> = None;
        for idx in attempt_order {
            let spec = hw_plan[idx];
            match Encoder::start(
                &gpu.device,
                spec.cfg,
                encoder_sink(
                    stats.clone(),
                    stats_usable.clone(),
                    &shared_sink,
                    next_producer_id(),
                    generations.clone(),
                ),
            ) {
                Ok(enc) => started.push((spec, Arc::new(enc))),
                Err(e) => {
                    if secondary && spec.layer == Layer::High {
                        eprintln!(
                            "[pipeline] webcam: sessão de encoder indisponível para a alta; seguindo só na baixa 360p30: {e:#}"
                        );
                    } else {
                        eprintln!(
                            "[pipeline] camada {} indisponível, seguindo sem ela: {e:#}",
                            spec.layer.name()
                        );
                    }
                    hw_err = Some(e);
                }
            }
        }
        if started.is_empty() {
            if secondary {
                anyhow::bail!(
                    "webcam: nenhum encoder de hardware disponível para a faixa (sem fallback de software)"
                );
            }
            let spec = if track == Track::Webcam {
                let base = hw_plan
                    .iter()
                    .find(|s| s.layer == Layer::Low)
                    .unwrap_or(&hw_plan[0]);
                LayerSpec::new(Layer::Low, software_low_config(base.cfg))
            } else {
                preset.software_layer_plan(src_w, src_h)[0]
            };
            eprintln!(
                "[pipeline] sem encoder de GPU ({:#}); usando software H.264 até 720p30",
                hw_err
                    .as_ref()
                    .map(|e| format!("{e:#}"))
                    .unwrap_or_default()
            );
            let enc = Encoder::start_software(
                spec.cfg,
                encoder_sink(
                    stats.clone(),
                    stats_usable.clone(),
                    &shared_sink,
                    next_producer_id(),
                    generations.clone(),
                ),
            )?;
            started.push((spec, Arc::new(enc)));
        }
        // Plan order (high first, the usable layer) regardless of the
        // order the hardware sessions were claimed in.
        started.sort_by_key(|(s, _)| s.layer == Layer::Low);

        let usable_idx = started
            .iter()
            .position(|(s, _)| s.layer == Layer::High)
            .unwrap_or(0);
        let (usable_spec, encoder) = started[usable_idx].clone();
        // Stats follow the layer that really started (High when
        // up, else the sole Low hardware or software fallback),
        // counted once per frame -- before capture can flow.
        let started_layers: Vec<Layer> = started.iter().map(|(s, _)| s.layer).collect();
        *stats_usable.lock().unwrap() = stats_source_layer(&started_layers);
        let (out_w, out_h) = (usable_spec.width(), usable_spec.height());
        let encoder_state = EncoderState::new(
            encoder.kind(),
            encoder.name.clone(),
            &started.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            encoder.kind().is_software(),
        );
        let encoders: Vec<Arc<Encoder>> = started.iter().map(|(_, e)| e.clone()).collect();

        // Per-layer runtime owned by the capture callback: converter sized
        // to the layer, cadence on the shared capture clock, and (software
        // only) the staging texture for the CPU readback.
        struct LayerRt {
            spec: LayerSpec,
            encoder: Arc<Encoder>,
            converter: Converter,
            shared: Arc<Mutex<LayerShared>>,
            staging: Option<Arc<SendCom<ID3D11Texture2D>>>,
        }
        let mut layer_rts: Vec<LayerRt> = Vec::new();
        for (spec, enc) in &started {
            let staging = if enc.kind().is_software() {
                eprintln!(
                    "[pipeline] camada {} em software ({}x{}@{}): readback via staging",
                    spec.layer.name(),
                    spec.width(),
                    spec.height(),
                    spec.fps()
                );
                Some(Arc::new(SendCom(staging_texture(
                    &gpu,
                    spec.width(),
                    spec.height(),
                )?)))
            } else {
                None
            };
            layer_rts.push(LayerRt {
                spec: *spec,
                encoder: enc.clone(),
                converter: Converter::new(&gpu, src_w, src_h, spec.width(), spec.height(), fps)?,
                shared: Arc::new(Mutex::new(LayerShared {
                    last: None,
                    cadence: Cadence::new(spec.fps()),
                })),
                staging,
            });
        }

        let shared_layers: Vec<Arc<Mutex<LayerShared>>> =
            layer_rts.iter().map(|rt| rt.shared.clone()).collect();
        let st2 = stats.clone();
        let g = gpu.clone();
        let mut prio_set = false;
        let on_frame = Box::new(move |tex: &ID3D11Texture2D, t: i64| {
            if !prio_set {
                crate::prio::below_normal("Capture");
                prio_set = true;
            }
            st2.captured.fetch_add(1, Relaxed);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };
            if desc.Width < 2 || desc.Height < 2 {
                return;
            }
            for rt in &mut layer_rts {
                // Cadence gate before any GPU work: the low layer converts
                // and encodes only the frames its cadence accepts.
                let accepted = rt.shared.lock().unwrap().cadence.accept(t);
                if !accepted {
                    continue;
                }
                if desc.Width != rt.converter.in_w || desc.Height != rt.converter.in_h {
                    match Converter::new(
                        &g,
                        desc.Width,
                        desc.Height,
                        rt.spec.width(),
                        rt.spec.height(),
                        fps,
                    ) {
                        Ok(n) => rt.converter = n,
                        Err(e) => {
                            eprintln!("[pipeline] resize falhou: {e:#}");
                            continue;
                        }
                    }
                }
                match rt.converter.convert(tex) {
                    Ok(Some(nv12)) => {
                        let frame = if let Some(staging) = &rt.staging {
                            match readback_nv12(
                                &g,
                                &staging.0,
                                &nv12.0,
                                rt.spec.width(),
                                rt.spec.height(),
                            ) {
                                Some(bytes) => ConvertedFrame::Sys(bytes),
                                None => {
                                    eprintln!("[pipeline] readback NV12 falhou");
                                    continue;
                                }
                            }
                        } else {
                            ConvertedFrame::Gpu(nv12)
                        };
                        rt.shared.lock().unwrap().last = Some((frame.clone(), t));
                        push_converted(&rt.encoder, &frame, t);
                    }
                    Ok(None) => {
                        // Every ring texture is still in use by the encoder: drop without overwriting.
                        rt.encoder.dropped.fetch_add(1, Relaxed);
                    }
                    Err(e) => eprintln!("[pipeline] convert: {e:#}"),
                }
            }
        });
        let capture = Capture::start(&gpu, src, fps, cursor, on_frame)?;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop2, encoders_hb) = (stop.clone(), encoders.clone());
        let heartbeat = std::thread::Builder::new()
            .name("instscreen-heartbeat".into())
            .spawn(move || {
                crate::prio::below_normal("Capture");
                while !stop2.load(Relaxed) {
                    std::thread::park_timeout(std::time::Duration::from_millis(100));
                    if stop2.load(Relaxed) {
                        break;
                    }
                    let now = crate::rtc::qpc_now_100ns();
                    for (shared, enc) in shared_layers.iter().zip(encoders_hb.iter()) {
                        let frame = {
                            let mut sh = shared.lock().unwrap();
                            let due = sh
                                .last
                                .as_ref()
                                .is_some_and(|(_, t)| heartbeat_due(*t, now))
                                && sh.cadence.accept(now);
                            if due {
                                sh.last.as_mut().map(|(frame, t)| {
                                    *t = now;
                                    frame.clone()
                                })
                            } else {
                                None
                            }
                        };
                        if let Some(frame) = frame {
                            push_converted(enc, &frame, now);
                        }
                    }
                }
            })?;
        Ok(Self {
            capture,
            heartbeat: Some(heartbeat),
            stop,
            encoder,
            encoders,
            shared_sink,
            encoder_state,
            stats,
            out_w,
            out_h,
        })
    }

    pub fn set_fps(&self, fps: u32) {
        self.capture.set_fps(fps);
    }

    pub fn set_cursor(&self, on: bool) {
        self.capture.set_cursor(on);
    }

    pub fn source_closed(&self) -> bool {
        self.capture.closed.load(Acquire)
    }

    /// Why the source never opened, once `source_closed` is true (webcam only).
    pub fn open_error(&self) -> Option<String> {
        self.capture.open_error()
    }

    pub fn dropped(&self) -> u64 {
        self.encoders.iter().map(|e| e.dropped.load(Relaxed)).sum()
    }

    /// Keyframe request for every effective layer (each encoder coalesces
    /// its own requests in its IDR gate, at most one IDR/s per layer).
    pub fn force_keyframe(&self) {
        for enc in &self.encoders {
            enc.force_keyframe();
        }
    }

    /// Arm a runtime switch of the session's sending gate to `target`,
    /// serialized with AU delivery on the shared-sink lock: the switch
    /// becomes pending only when no AU is between its production check
    /// and the gate's consumption, and it then completes only at the
    /// first decodable AU of the new layer. (Windows encoders have no
    /// runtime fallback today; the twin keeps the same API and the same
    /// serialization boundary as Linux.)
    pub fn arm_usable_switch(&self, gate: &UsableLayer, target: Layer) {
        match self.shared_sink.lock() {
            Ok(_cb) => gate.request_switch(target),
            Err(_) => gate.request_switch(target),
        }
    }

    /// Session rate control, applied to the usable layer (clamped inside
    /// the encoder to that layer's configured ceiling).
    pub fn set_bitrate(&self, bps: u32) {
        self.encoder.set_bitrate(bps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    fn frame(layer: Layer) -> EncodedFrame {
        EncodedFrame {
            data: Arc::from(&[0u8, 0, 0, 1, 0x41, 9][..]),
            capture_time: 0,
            keyframe: false,
            encode_ms: 1.0,
            layer,
            producer: 0,
        }
    }

    /// R1 (stats Windows): a fonte dos contadores é a camada que
    /// REALMENTE subiu -- alta quando as duas sobem, a baixa quando
    /// só ela sobe (hardware ou fallback de software) -- e cada
    /// quadro conta uma única vez, só na camada utilizável.
    #[test]
    fn stats_count_the_started_usable_layer_once() {
        // Seleção a partir das camadas efetivamente iniciadas.
        assert_eq!(
            stats_source_layer(&[Layer::High, Layer::Low]),
            Layer::High,
            "duas camadas: alta"
        );
        assert_eq!(
            stats_source_layer(&[Layer::Low]),
            Layer::Low,
            "só a baixa de hardware subiu: baixa"
        );
        assert_eq!(
            stats_source_layer(&[Layer::High]),
            Layer::High,
            "só a alta subiu: alta"
        );
        // O sink conta só a camada da célula, uma vez por quadro.
        let stats = Arc::new(Stats::default());
        let usable = Arc::new(Mutex::new(Layer::High));
        let shared: SharedSink = Arc::new(Mutex::new(Box::new(|_: &EncodedFrame| {})));
        let generations = Arc::new(Mutex::new(ProducerGenerations::new()));
        let mut sink = encoder_sink(
            stats.clone(),
            usable.clone(),
            &shared,
            101,
            generations.clone(),
        );
        sink(frame(Layer::High));
        sink(frame(Layer::Low));
        assert_eq!(stats.encoded.load(Relaxed), 1, "só a alta conta");
        // Só a baixa subiu: a célula vira Low e os quadros dela
        // passam a contar (uma vez), os da alta não contam mais.
        *usable.lock().unwrap() = stats_source_layer(&[Layer::Low]);
        sink(frame(Layer::Low));
        sink(frame(Layer::Low));
        sink(frame(Layer::High));
        assert_eq!(stats.encoded.load(Relaxed), 3, "baixa conta, alta não");
        assert_eq!(stats.bytes.load(Relaxed), 3 * 6, "bytes só dos contados");
    }
}
