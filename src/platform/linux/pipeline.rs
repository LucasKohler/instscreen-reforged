//! Linux video pipeline: capture (NV12 GStreamer frames) -> H.264 encoders, same public API and
//! semantics as the Windows pipeline. The portable `Preset` lives in `crate::media::pipeline`.
//!
//! One capture feeds every effective layer (1.1): the capture scales to the
//! high (or sole) layer's size, each layer has its own independent encoder
//! gated by its own cadence on the shared capture clock, and a scaled-down
//! layer's encoder scales the capture-sized frames itself (VA launch
//! `videoscale`/`vapostproc` segment, or NV12 scaling in the OpenH264
//! engine). When no VA encoder is available the probe selects the single
//! software layer (capped at 720p30, OpenH264). The sink receives every
//! layer tagged; the session forwards only the usable one to RTC.

pub(crate) use crate::media::pipeline::*;

use crate::capture::{Capture, Source};
use crate::encoder::{
    Backend, EncodedFrame, Encoder, EncoderState, Layer, LayerInfo, LayerRuntime, LayerSpec,
    ProducerGenerations, Track, UsableLayer, next_producer_id, software_low_config,
};
use crate::gpu::Gpu;
use crate::gst::Frame;
use crate::media::venc::Override;
use crate::stats::Stats;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::sync::{Arc, Mutex};

/// Per-layer state shared between the capture callback and the heartbeat
/// thread: the last frame (re-sent on a static screen) and the cadence
/// decimator for this layer.
struct LayerShared {
    last: Option<(Frame, i64)>,
    cadence: Cadence,
}

pub struct VideoPipeline {
    // Field order = drop order: stop capture + heartbeat first, then drain the encoders.
    capture: Capture,
    heartbeat: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    /// Usable (primary) encoder -- the one the current RTC sender consumes.
    pub encoder: Arc<Encoder>,
    /// Every effective layer's encoder, in plan order.
    pub encoders: Vec<Arc<Encoder>>,
    /// The one delivery lock every encoder sink wrapper serializes on:
    /// the session arms a layer switch under it (see
    /// [`VideoPipeline::arm_usable_switch`]), so arming can never land
    /// between a sibling AU's suppression check and its delivery.
    shared_sink: SharedSink,
    /// The high encoder's runtime-fallback flag, kept when a low sibling
    /// exists: a switch is only armed once this is raised (monotonic),
    /// which is what makes the sibling's in-lock check decisive.
    high_fell_back: Option<Arc<AtomicBool>>,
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
        // Stop every layer's encoder thread (dropping its VA pipeline)
        // now; the fields below (capture first, then the encoder
        // `Arc`s) finish the teardown and each `Encoder::drop` joins.
        for enc in &self.encoders {
            enc.request_stop();
        }
    }
}

/// A low sibling of a healthy high encoder is retired the moment either
/// producer falls back: the high falling makes its own object the sole
/// low producer (the sibling must never interleave), and the sibling
/// falling alone leaves it encoding software from VA-memory frames the
/// capture (kept on the healthy VA path) cannot feed it. The titular
/// (`retire_when_soft == false`) is never retired this way — its
/// fallback is the single-software-low path.
fn layer_retired(
    retire_when_soft: bool,
    own_soft: &AtomicBool,
    high_soft: Option<&AtomicBool>,
) -> bool {
    retire_when_soft && (own_soft.load(Acquire) || high_soft.is_some_and(|flag| flag.load(Acquire)))
}

type SharedSink = Arc<Mutex<Box<dyn FnMut(&EncodedFrame) + Send>>>;

/// Sink wrapper for one encoder thread. Stats count only the usable
/// encoder *object* (the high encoder, or the sole software-low after
/// a startup restart) — after a runtime fallback that same object
/// produces the low stream, so metrics follow the sent stream across
/// the switch. Every other layer's access units still reach the
/// shared sink tagged with theirs, except a low sibling suppressed
/// once either fallback flag in `suppress_if` is raised: the high
/// encoder falling back makes that object the sole low producer (the
/// sibling's bitstream must never be interleaved into it), and the
/// sibling falling alone retires its layer (no emission).
///
/// The suppression check runs *inside* the shared-sink lock, together
/// with the delivery it guards, and the session arms its layer switch
/// under that same lock only once the fallback flag is raised (see
/// [`arm_usable_switch`] / [`VideoPipeline::arm_usable_switch`]). A
/// sibling AU already in flight therefore resolves one of two safe
/// ways: it is delivered before the switch is armed (the gate still
/// selects the old layer and drops it), or after (its in-lock check
/// now sees the raised flag and it never reaches the gate) — it can
/// neither complete the armed switch nor be interleaved into the
/// substitute stream that follows.
/// Shared cell holding one encoder sink's stats switch: whether
/// this encoder OBJECT is the usable one. Decided only after the
/// start outcomes are known (see `finalize_sink_roles`), because
/// a Low encoder started first (secondary claim order) cannot
/// know at creation whether a High sibling will also start.
type CountCell = Arc<AtomicBool>;

/// Shared cell holding one encoder sink's suppression flags,
/// consulted at delivery time under the shared-sink lock. The
/// list itself is finalized after the start outcomes are known
/// (see `finalize_sink_roles`): a Low started first starts with
/// an empty list (sole usable layer: never suppressed) and only
/// gains `[high_soft, own_soft]` if a High sibling really
/// started.
type SuppressFlags = Arc<Mutex<Vec<Arc<AtomicBool>>>>;

fn count_cell(count: bool) -> CountCell {
    Arc::new(AtomicBool::new(count))
}

fn suppress_flags(flags: Vec<Arc<AtomicBool>>) -> SuppressFlags {
    Arc::new(Mutex::new(flags))
}

/// Finalize every started encoder sink's role once the start
/// outcomes are known, keyed by LAYER (never by start order --
/// claim order is secondary-Low-first, primary-High-first, and
/// both must wire identically):
/// - stats count only the usable encoder object (the High object
///   when it started, else the sole started layer); a runtime
///   fallback keeps counting because the object (and its cell)
///   stays the same;
/// - the Low sibling's sink suppresses on `[high_soft,
///   own_soft]` only when a High sibling really started (sole
///   Low: empty list, its own fallback substitute still
///   delivers); the High titular's sink is never suppressed
///   (in particular a Low fallback alone can never suppress a
///   healthy High).
fn finalize_sink_roles(
    roles: &[(Layer, CountCell, SuppressFlags)],
    usable: Layer,
    has_high: bool,
    high_soft: &Arc<AtomicBool>,
    low_soft: &Arc<AtomicBool>,
) {
    for (layer, count, suppress) in roles {
        count.store(*layer == usable, Release);
        if *layer == Layer::Low
            && has_high
            && let Ok(mut flags) = suppress.lock()
        {
            *flags = vec![high_soft.clone(), low_soft.clone()];
        }
    }
}

/// Capture geometry/memory for a started layer set, decided from
/// the PLAN plus which backends really started (pure; no GPU):
/// if any started encoder is VA-API, the capture keeps the plan
/// geometry -- the plan's High size when the plan has one, else
/// its sole layer -- with VA memory. Every VA encoder then
/// declares that capture geometry as its input
/// (`encoder_input_for`): the High encoder takes it directly
/// and a scaled-down Low encoder scales it in its VA launch
/// segment, in BOTH claim orders and also when only Low rose
/// (fourth session refused for High). A single-Low plan has
/// capture == Low, so no scale segment and no fourth session
/// is ever attempted. With no VA encoder started (software
/// plan / startup restart) the capture takes the sole started
/// layer's own size in system memory.
fn capture_target_for(
    plan: &[LayerSpec],
    started: &[(LayerSpec, bool)],
) -> crate::capture::CaptureTarget {
    if started.iter().any(|(_, va)| *va) {
        let spec = plan
            .iter()
            .find(|s| s.layer == Layer::High)
            .unwrap_or(&plan[0]);
        crate::capture::CaptureTarget {
            out_w: spec.width(),
            out_h: spec.height(),
            va_memory: true,
        }
    } else {
        let spec = &started[0].0;
        crate::capture::CaptureTarget {
            out_w: spec.width(),
            out_h: spec.height(),
            va_memory: false,
        }
    }
}

/// `(input_size, input_va)` for one VA encoder under the capture
/// geometry above: equal to its own output size means no scale
/// segment (`None`, false); smaller output means the encoder
/// receives plan-capture-sized VA frames and scales down
/// (`Some(capture)`, true -- `vapostproc` segment). Pure.
fn encoder_input_for(spec: LayerSpec, cap_w: u32, cap_h: u32) -> (Option<(u32, u32)>, bool) {
    if (spec.width(), spec.height()) == (cap_w, cap_h) {
        (None, false)
    } else {
        (Some((cap_w, cap_h)), true)
    }
}

/// Whether a started layer retires its feeding/emission when a
/// fallback flag rises: only a Low sibling of a really-started
/// High, in either claim order; the titular (High object, or a
/// sole Low) never retires this way.
fn layer_retires_when_soft(layer: Layer, started_layers: &[Layer]) -> bool {
    layer == Layer::Low && started_layers.contains(&Layer::High)
}

fn encoder_sink(
    stats: Arc<Stats>,
    count_stats: CountCell,
    shared: &SharedSink,
    suppress_if: SuppressFlags,
    producer_id: u64,
    generations: Arc<Mutex<ProducerGenerations>>,
) -> impl FnMut(EncodedFrame) + Send + 'static {
    let shared = shared.clone();
    move |mut f| {
        if let Ok(mut cb) = shared.lock() {
            let suppressed = suppress_if
                .lock()
                .map(|flags| flags.iter().any(|flag| flag.load(Acquire)))
                .unwrap_or(false);
            if suppressed {
                return;
            }
            // Producer-discontinuity signalling, serialized with
            // delivery (and with the sister-suppression check above)
            // on this same lock: the substitute producer's first AU
            // is stamped with a new generation before the session
            // sink (the RTC router) can route it, and a suppressed
            // sibling AU never reaches the stamp at all.
            if let Ok(mut g) = generations.lock() {
                f.producer = g.stamp(producer_id, f.layer);
            }
            if count_stats.load(Acquire) {
                stats.on_encoded(f.data.len(), f.encode_ms, f.keyframe);
            }
            cb(&f);
        }
    }
}

/// Arm the session gate's switch to `target` serialized with delivery:
/// acquires the shared-sink lock every encoder wrapper delivers under,
/// so a sibling AU in flight is fully consumed (check + gate) before
/// the switch becomes pending — or, if it arrives after, its in-lock
/// suppression check sees the fallback. When `titular_fell_back` is
/// the high encoder's (monotonic) fallback flag and it is not raised
/// yet, arming is a no-op: the session retries on its next tick, and
/// by then any sibling check that runs after the armed switch also
/// observes the raised flag. (The flag can lag the published low
/// shape by a few instructions in the encoder worker; arming on the
/// shape alone would open exactly the window this guard closes.)
fn arm_usable_switch(
    shared: &SharedSink,
    gate: &UsableLayer,
    target: Layer,
    titular_fell_back: Option<&Arc<AtomicBool>>,
) {
    match shared.lock() {
        Ok(_cb) => {
            if titular_fell_back.is_some_and(|flag| !flag.load(Acquire)) {
                return;
            }
            gate.request_switch(target);
        }
        // Poisoned lock: arming late is still better than never.
        Err(_) => gate.request_switch(target),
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

    /// One independent track's pipeline (etapa 3, 2.1; Windows twin
    /// has the same API): `track` picks the layer plan (screen preset
    /// plan vs webcam best-mode/360p30 plan) and `secondary` marks
    /// the webcam riding beside an already-running screen pipeline.
    /// A secondary claims its low VA layer first and never falls
    /// back to OpenH264: a refused fourth session keeps only the
    /// real 360p30 low layer (explicit log), and no hardware layer
    /// at all fails the track loudly.
    pub fn start_for(
        gpu: Arc<Gpu>,
        src: &Source,
        preset: Preset,
        cursor: bool,
        track: Track,
        secondary: bool,
        sink: impl FnMut(&EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        Self::start_inner_for(gpu, src, preset, cursor, None, track, secondary, sink)
    }

    /// `ov`: explicit encoder backend override (tests only); `None`
    /// honours `INSTSCREEN_ENCODER`. Test-only API: production entry
    /// points are `start` / `start_for` above, which call
    /// `start_inner_for` directly — keeping this wrapper out of the
    /// binary is what removes the dead-code redundancy.
    #[cfg(test)]
    pub(crate) fn start_inner(
        gpu: Arc<Gpu>,
        src: &Source,
        preset: Preset,
        cursor: bool,
        ov: Option<Override>,
        sink: impl FnMut(&EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        Self::start_inner_for(gpu, src, preset, cursor, ov, Track::Screen, false, sink)
    }

    #[allow(clippy::too_many_arguments)] // one knob per pipeline dimension, like the Windows twin
    fn start_inner_for(
        gpu: Arc<Gpu>,
        src: &Source,
        preset: Preset,
        cursor: bool,
        ov: Option<Override>,
        track: Track,
        secondary: bool,
        sink: impl FnMut(&EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        let stats = Arc::new(Stats::default());
        // Portal first: the real size of a portal pick is only known once the user chose.
        let stream = crate::capture::acquire_stream(src, cursor)?;
        let (src_w, src_h) = match stream.as_ref().and_then(|s| s.size) {
            Some(wh) => wh,
            None => crate::capture::source_size(src)?,
        };
        if src_w < 2 || src_h < 2 {
            anyhow::bail!("A janela está minimizada ou sem tamanho válido.");
        }
        // Selection-time backend decision: with no VA encoder available
        // (probe or forced software) the plan collapses to the single
        // capped software layer; otherwise both hardware layers derive
        // from the same capture. A secondary track never takes the
        // software plan: it is hardware-only (see `start_for`), so
        // forcing the hardware plan here makes a VA-less machine fail
        // its first start below into the explicit secondary refusal.
        let use_software_plan = !secondary
            && match ov {
                Some(Override::Software) => true,
                Some(Override::Vaapi) => false,
                _ => crate::encoder::probe_backend() == Backend::OpenH264,
            };
        let plan = if secondary || track == Track::Webcam {
            preset.webcam_layer_plan(src_w, src_h)
        } else if use_software_plan {
            preset.software_layer_plan(src_w, src_h)
        } else {
            preset.layer_plan(src_w, src_h)
        };
        // The webcam is an independent track (2.1): its capture runs
        // at the webcam plan's own rate (30 fps), never at the screen
        // preset's chosen fps, so a low screen rate cannot drag the
        // webcam low below 30 when the camera can deliver it.
        let fps = if secondary || track == Track::Webcam {
            plan.iter()
                .map(|s| s.fps())
                .max()
                .unwrap_or_else(|| preset.fps.max(1))
        } else {
            preset.fps.max(1)
        };
        // The capture scales to the high layer when there is one (else the
        // sole layer); scaled-down layers scale from those frames encoder-side.
        let capture_spec = plan
            .iter()
            .find(|s| s.layer == Layer::High)
            .unwrap_or(&plan[0]);
        let (cap_w, cap_h) = (capture_spec.width(), capture_spec.height());

        let shared_sink: SharedSink = Arc::new(Mutex::new(Box::new(sink)));
        let generations = Arc::new(Mutex::new(ProducerGenerations::new()));
        let mut started: Vec<(LayerSpec, Arc<Encoder>)> = Vec::new();
        // Per-layer runtime-fallback flags, created UP FRONT (keyed
        // by layer, never by start order) and handed to whichever
        // start claims that layer: a sink created for the first
        // encoder can then observe the REAL High encoder's flag
        // even when High is only started afterwards (secondary
        // Low-first claim order). Sink roles (stats/suppression
        // cells) are recorded per started encoder and finalized
        // by layer once every start outcome is known (see
        // `finalize_sink_roles`).
        let high_soft_flag = Arc::new(AtomicBool::new(false));
        let low_soft_flag = Arc::new(AtomicBool::new(false));
        let mut sink_roles: Vec<(Layer, CountCell, SuppressFlags)> = Vec::new();
        if use_software_plan {
            // Screen: the software plan's sole capped layer. Webcam:
            // the plan's real low rendition (360p30, or the single
            // collapsed Low) capped as software — never the high
            // plan running on OpenH264 (mirrors the Windows twin's
            // hardware-failure fallback below).
            let spec = if track == Track::Webcam {
                let base = plan
                    .iter()
                    .find(|s| s.layer == Layer::Low)
                    .unwrap_or(&plan[0]);
                LayerSpec::new(Layer::Low, software_low_config(base.cfg))
            } else {
                plan[0]
            };
            let count = count_cell(false);
            let suppress = suppress_flags(vec![]);
            let enc = Encoder::start_with_input(
                Override::Software,
                spec.cfg,
                None,
                false,
                None,
                encoder_sink(
                    stats.clone(),
                    count.clone(),
                    &shared_sink,
                    suppress.clone(),
                    next_producer_id(),
                    generations.clone(),
                ),
            )?;
            started.push((spec, Arc::new(enc)));
            sink_roles.push((spec.layer, count, suppress));
        } else {
            // Hardware plan: the primary (high) encoder first; a
            // secondary track claims its LOW layer first instead, so
            // a refused fourth session degrades it to low-only (see
            // `start_for`). The probe only proves VA elements exist;
            // the real init below is the authority — an OpenH264
            // backend here means VA refused, and the hardware plan
            // must never run on software.
            //
            // Capture/scale/caps in BOTH claim orders (the capture
            // target is finalized from the plan + outcomes by
            // `capture_target_for`): whenever any VA encoder starts,
            // the capture delivers plan-geometry VA frames (plan
            // High size, else the sole layer) and EVERY VA encoder
            // declares that geometry as its input via
            // `encoder_input_for` -- equal means a direct feed, a
            // smaller Low output means a `vapostproc` scale segment
            // in its launch. So a Low started first (secondary)
            // already expects capture-sized VA input: if the High
            // VA sibling then comes up, capture is High-sized and
            // Low scales it; if High is refused (fourth session),
            // capture STAYS plan-sized and Low still scales it as
            // the sole layer. A single-Low plan needs no scale
            // segment and attempts no fourth session at all. Roles
            // (titular/sibling, flags, stats, suppression, retire)
            // are keyed by layer and finalized after the outcomes
            // are known, never by which encoder happened to start
            // first.
            let first_spec = if secondary {
                plan.iter()
                    .find(|s| s.layer == Layer::Low)
                    .copied()
                    .unwrap_or(plan[0])
            } else {
                plan[0]
            };
            let (first_input, first_input_va) = encoder_input_for(first_spec, cap_w, cap_h);
            let first_soft = if first_spec.layer == Layer::High {
                high_soft_flag.clone()
            } else {
                low_soft_flag.clone()
            };
            let first_count = count_cell(false);
            let first_suppress = suppress_flags(vec![]);
            let first = Encoder::start_with_input(
                ov.unwrap_or_else(Override::from_env),
                first_spec.cfg,
                first_input,
                first_input_va,
                Some(first_soft),
                encoder_sink(
                    stats.clone(),
                    first_count.clone(),
                    &shared_sink,
                    first_suppress.clone(),
                    next_producer_id(),
                    generations.clone(),
                ),
            );
            match first {
                Ok(enc) if matches!(enc.backend(), Backend::VaApi { .. }) => {
                    let first = Arc::new(enc);
                    started.push((first_spec, first));
                    sink_roles.push((first_spec.layer, first_count.clone(), first_suppress));
                    // Siblings are best-effort: a layer whose VA init
                    // refuses is omitted (healthy sibling preserved
                    // and reported as the only effective layer, never
                    // as software). Once the high encoder falls back at
                    // runtime it becomes the sole low producer, so the
                    // low sibling is suppressed from then on (feeding
                    // stops in the capture/heartbeat paths, emission
                    // here). A sibling falling alone at runtime is
                    // likewise retired (feeding + emission, see
                    // `layer_retired`) while the healthy high keeps
                    // the VA capture. All of that is wired by layer in
                    // `finalize_sink_roles` + `layer_retires_when_soft`
                    // once the outcomes are known: the first-started
                    // encoder's sink starts unsuppressed and uncounted
                    // here, so whatever claimed its session first, the
                    // High object ends up titular (never suppressed,
                    // counts stats) and the Low sibling suppressed by
                    // `[high_soft, own_soft]` only if High really
                    // started (a Low fallback alone can never suppress
                    // a healthy High, and a sole Low's substitute
                    // still delivers).
                    for spec in plan.iter().filter(|s| **s != first_spec) {
                        let (input_size, input_va) = encoder_input_for(*spec, cap_w, cap_h);
                        let own_soft = if spec.layer == Layer::High {
                            high_soft_flag.clone()
                        } else {
                            low_soft_flag.clone()
                        };
                        let count = count_cell(false);
                        let suppress = suppress_flags(vec![]);
                        let res = Encoder::start_with_input(
                            ov.unwrap_or_else(Override::from_env),
                            spec.cfg,
                            input_size,
                            input_va,
                            Some(own_soft),
                            encoder_sink(
                                stats.clone(),
                                count.clone(),
                                &shared_sink,
                                suppress.clone(),
                                next_producer_id(),
                                generations.clone(),
                            ),
                        );
                        match res {
                            Ok(enc) if matches!(enc.backend(), Backend::VaApi { .. }) => {
                                started.push((*spec, Arc::new(enc)));
                                sink_roles.push((spec.layer, count, suppress));
                            }
                            Ok(enc) => {
                                drop(enc);
                                eprintln!(
                                    "[pipeline] camada {} sem VA-API ao iniciar, seguindo sem ela",
                                    spec.layer.name()
                                );
                            }
                            Err(e) => eprintln!(
                                "[pipeline] camada {} indisponível, seguindo sem ela: {e:#}",
                                spec.layer.name()
                            ),
                        }
                    }
                }
                first => {
                    if secondary {
                        // No software fallback for a secondary track:
                        // try the high VA layer alone (explicit log),
                        // else fail the track loudly — the screen
                        // pipeline beside it keeps running untouched.
                        let why = match first {
                            Ok(enc) => {
                                drop(enc);
                                "sem encoder de GPU ao iniciar".to_string()
                            }
                            Err(e) => format!("encoder de GPU recusou ao iniciar: {e:#}"),
                        };
                        let high_spec = plan.iter().find(|s| s.layer == Layer::High).copied();
                        let started_high = match high_spec {
                            Some(spec) if spec != first_spec => {
                                let (input, input_va) = encoder_input_for(spec, cap_w, cap_h);
                                let count = count_cell(false);
                                let suppress = suppress_flags(vec![]);
                                Encoder::start_with_input(
                                    Override::Vaapi,
                                    spec.cfg,
                                    input,
                                    input_va,
                                    Some(high_soft_flag.clone()),
                                    encoder_sink(
                                        stats.clone(),
                                        count.clone(),
                                        &shared_sink,
                                        suppress.clone(),
                                        next_producer_id(),
                                        generations.clone(),
                                    ),
                                )
                                .ok()
                                .filter(|enc| matches!(enc.backend(), Backend::VaApi { .. }))
                                .map(|enc| (spec, Arc::new(enc), count, suppress))
                            }
                            _ => None,
                        };
                        match started_high {
                            Some((spec, enc, count, suppress)) => {
                                eprintln!(
                                    "[pipeline] webcam: camada baixa indisponível ({why}); seguindo só na alta"
                                );
                                started.push((spec, enc));
                                sink_roles.push((spec.layer, count, suppress));
                            }
                            None => {
                                anyhow::bail!(
                                    "webcam: nenhum encoder de hardware disponível para a faixa (sem fallback de software): {why}"
                                )
                            }
                        }
                    } else {
                        // Real VA refusal at startup (probe-detected but init
                        // failed, forced Vaapi without VA, or a start error):
                        // discard whatever came up and restart as the single
                        // capped software-low layer.
                        let why = match first {
                            Ok(enc) => {
                                drop(enc);
                                "sem encoder de GPU ao iniciar".to_string()
                            }
                            Err(e) => format!("encoder de GPU recusou ao iniciar: {e:#}"),
                        };
                        eprintln!("[pipeline] {why}; usando software H.264 até 720p30");
                        let spec = if track == Track::Webcam {
                            let base = plan
                                .iter()
                                .find(|s| s.layer == Layer::Low)
                                .unwrap_or(&plan[0]);
                            LayerSpec::new(Layer::Low, software_low_config(base.cfg))
                        } else {
                            preset.software_layer_plan(src_w, src_h)[0]
                        };
                        let count = count_cell(false);
                        let suppress = suppress_flags(vec![]);
                        let enc = Encoder::start_with_input(
                            Override::Software,
                            spec.cfg,
                            None,
                            false,
                            None,
                            encoder_sink(
                                stats.clone(),
                                count.clone(),
                                &shared_sink,
                                suppress.clone(),
                                next_producer_id(),
                                generations.clone(),
                            ),
                        )?;
                        started.push((spec, Arc::new(enc)));
                        sink_roles.push((spec.layer, count, suppress));
                    }
                }
            }
        }

        let usable_idx = started
            .iter()
            .position(|(s, _)| s.layer == Layer::High)
            .unwrap_or(0);
        let (usable_spec, encoder) = started[usable_idx].clone();
        // Roles by layer now that every start outcome is known
        // (before capture can flow a single frame): the High
        // object is titular wherever it was claimed, the Low
        // sibling suppresses on the real flags only if High
        // really started, and stats follow the usable object.
        let has_high_started = started.iter().any(|(s, _)| s.layer == Layer::High);
        finalize_sink_roles(
            &sink_roles,
            usable_spec.layer,
            has_high_started,
            &high_soft_flag,
            &low_soft_flag,
        );
        let (out_w, out_h) = (usable_spec.width(), usable_spec.height());
        let encoder_state = EncoderState::from_runtimes(
            &started
                .iter()
                .map(|(spec, enc)| LayerRuntime {
                    info: LayerInfo::from(*spec),
                    kind: enc.kind(),
                    name: enc.display_name(),
                })
                .collect::<Vec<_>>(),
        );
        let encoders: Vec<Arc<Encoder>> = started.iter().map(|(_, e)| e.clone()).collect();
        // Capture geometry/memory from the plan + started backends
        // (see `capture_target_for`): plan geometry with VA memory
        // when any VA encoder started (both claim orders, and
        // Low-only too), else the sole software layer's size in
        // system memory (software plan / startup restart).
        let capture_started: Vec<(LayerSpec, bool)> = started
            .iter()
            .map(|(s, e)| (*s, matches!(e.backend(), Backend::VaApi { .. })))
            .collect();
        let target = capture_target_for(&plan, &capture_started);

        struct LayerRt {
            encoder: Arc<Encoder>,
            shared: Arc<Mutex<LayerShared>>,
            /// This encoder's own runtime-fallback flag (shared with its
            /// worker; for a low sibling it is the pre-created flag its
            /// sink suppression also read).
            soft: Arc<AtomicBool>,
            /// Low sibling of a healthy high encoder: retire this layer
            /// when either fallback flag rises (see `layer_retired`) —
            /// feeding stops in capture and heartbeat alike.
            retire_when_soft: bool,
        }
        // Retirement is by LAYER, not start index: the Low sibling
        // retires whenever a High really started -- including a
        // secondary pipeline where Low claimed its session first
        // (index 0); the High titular object never retires, and a
        // sole Low has nothing to retire for. `high_soft` below
        // then observes the REAL High encoder's flag (its
        // pre-created layer flag), arming the session switch guard
        // in both claim orders.
        let started_layers: Vec<Layer> = started.iter().map(|(s, _)| s.layer).collect();
        let layer_rts: Vec<LayerRt> = started
            .iter()
            .map(|(spec, enc)| LayerRt {
                encoder: enc.clone(),
                shared: Arc::new(Mutex::new(LayerShared {
                    last: None,
                    cadence: Cadence::new(spec.fps()),
                })),
                soft: enc.soft_flag(),
                retire_when_soft: layer_retires_when_soft(spec.layer, &started_layers),
            })
            .collect();
        let high_soft = started
            .iter()
            .find(|(s, _)| s.layer == Layer::High)
            .filter(|_| layer_rts.iter().any(|rt| rt.retire_when_soft))
            .map(|(_, e)| e.soft_flag());
        let shared_layers: Vec<Arc<Mutex<LayerShared>>> =
            layer_rts.iter().map(|rt| rt.shared.clone()).collect();

        let suppress_hb: Vec<(bool, Arc<AtomicBool>)> = layer_rts
            .iter()
            .map(|rt| (rt.retire_when_soft, rt.soft.clone()))
            .collect();
        let high_soft_hb = high_soft.clone();
        let high_fell_back = high_soft.clone();
        let st2 = stats.clone();
        let mut prio_set = false;
        let on_frame = Box::new(move |frame: &Frame, t: i64| {
            if !prio_set {
                crate::prio::below_normal("Capture");
                prio_set = true;
            }
            st2.captured.fetch_add(1, Relaxed);
            if frame.info.width() < 2 || frame.info.height() < 2 {
                return;
            }
            for rt in &layer_rts {
                if layer_retired(rt.retire_when_soft, &rt.soft, high_soft.as_deref()) {
                    continue;
                }
                let accepted = rt.shared.lock().unwrap().cadence.accept(t);
                if !accepted {
                    continue;
                }
                if let Ok(mut l) = rt.shared.lock() {
                    l.last = Some((frame.clone(), t));
                }
                rt.encoder.push(frame.clone(), t);
            }
        });
        let capture = Capture::start(
            &gpu,
            src,
            fps,
            target,
            stream,
            encoder.soft_flag(),
            on_frame,
        )?;
        let stop = Arc::new(AtomicBool::new(false));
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
                    for ((shared, enc), (retire, own_soft)) in shared_layers
                        .iter()
                        .zip(encoders_hb.iter())
                        .zip(suppress_hb.iter())
                    {
                        if layer_retired(*retire, own_soft, high_soft_hb.as_deref()) {
                            continue;
                        }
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
                            enc.push(frame, now);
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
            high_fell_back,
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
        self.capture.closed.load(Relaxed)
    }

    /// Always `None` here: the Linux webcam opens inside `start`, which returns the failure.
    pub fn open_error(&self) -> Option<String> {
        None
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
    /// serialized with AU delivery on the shared-sink lock (see the
    /// free [`arm_usable_switch`]): a low-sibling AU in flight when the
    /// high encoder fell back can never satisfy the switch, and the
    /// switch only completes at the substitute producer's first
    /// decodable AU. No-op until the fallback flag is raised (the
    /// session retries on its next control tick).
    pub fn arm_usable_switch(&self, gate: &UsableLayer, target: Layer) {
        arm_usable_switch(
            &self.shared_sink,
            gate,
            target,
            self.high_fell_back.as_ref(),
        )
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
    use crate::capture::test_source::source;
    use crate::pipeline::Preset;
    use std::sync::mpsc;
    use std::time::Duration;

    type Seen = (Layer, i64, bool);

    /// Software-forced pipeline: single low layer at the source size, state
    /// flagging the fallback (the warning the 1.2 screen shows), frames
    /// tagged `Low` with increasing capture times.
    #[test]
    fn software_pipeline_is_single_low_layer_with_warning_state() {
        let (tx, rx) = mpsc::channel::<Seen>();
        let preset = Preset {
            height: 720,
            fps: 30,
            kbps: 2500,
        };
        let pipe = VideoPipeline::start_inner(
            Arc::new(Gpu::new().expect("gpu")),
            &source(640, 360),
            preset,
            false,
            Some(Override::Software),
            move |f| {
                let _ = tx.send((f.layer, f.capture_time, f.keyframe));
            },
        )
        .expect("pipeline");
        assert_eq!((pipe.out_w, pipe.out_h), (640, 360));
        assert!(pipe.encoder_state.software_fallback);
        assert_eq!(
            pipe.encoder_state.warning(),
            Some(crate::encoder::SOFTWARE_FALLBACK_WARNING)
        );
        assert_eq!(pipe.encoder_state.layers.len(), 1);
        assert_eq!(pipe.encoder_state.layers[0].layer, Layer::Low);
        assert_eq!(pipe.encoder_state.usable_layer(), Some(Layer::Low));
        let first = rx.recv_timeout(Duration::from_secs(10)).expect("frame");
        assert_eq!(first.0, Layer::Low);
        assert!(first.2, "primeiro AU é IDR");
        let mut prev = first.1;
        for _ in 0..2 {
            let f = rx.recv_timeout(Duration::from_secs(10)).expect("frame");
            assert_eq!(f.0, Layer::Low);
            assert!(f.1 > prev, "timestamps crescentes");
            prev = f.1;
        }
        drop(pipe);
    }

    /// Startup VA refusal, deterministic on a machine without VA
    /// elements: forced Vaapi + preset 1080p60 must collapse to the
    /// single capped software-low layer (720p30 ceiling, warning
    /// state) — never OpenH264 running the high plan — and every AU
    /// reaching the sink is that low layer. Skipped where VA exists
    /// (there the ignored `va_smoke` tests cover the VA path instead).
    #[test]
    fn forced_vaapi_without_va_is_single_software_low_never_high() {
        if crate::encoder::probe_backend() != Backend::OpenH264 {
            eprintln!("VA presente: wiring de duas camadas coberto pelos va_smoke");
            return;
        }
        let (tx, rx) = mpsc::channel::<Seen>();
        let preset = Preset {
            height: 1080,
            fps: 60,
            kbps: 9000,
        };
        let pipe = VideoPipeline::start_inner(
            Arc::new(Gpu::new().expect("gpu")),
            &source(640, 360),
            preset,
            false,
            Some(Override::Vaapi),
            move |f| {
                let _ = tx.send((f.layer, f.capture_time, f.keyframe));
            },
        )
        .expect("pipeline");
        assert_eq!(
            pipe.encoder_state.layers.len(),
            1,
            "{:#?}",
            pipe.encoder_state
        );
        assert_eq!(pipe.encoder_state.layers[0].layer, Layer::Low);
        assert_eq!(
            (
                pipe.encoder_state.layers[0].width,
                pipe.encoder_state.layers[0].height,
                pipe.encoder_state.layers[0].fps
            ),
            (640, 360, 30)
        );
        assert_eq!(
            pipe.encoder_state.kind,
            crate::encoder::EncoderKind::Software
        );
        assert_eq!(pipe.encoder_state.name, "OpenH264 (software)");
        assert!(pipe.encoder_state.software_fallback);
        assert_eq!(
            pipe.encoder_state.warning(),
            Some(crate::encoder::SOFTWARE_FALLBACK_WARNING)
        );
        assert_eq!(pipe.encoder_state.usable_layer(), Some(Layer::Low));
        assert_eq!((pipe.out_w, pipe.out_h), (640, 360));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut seen: Vec<(i64, bool)> = Vec::new();
        while std::time::Instant::now() < deadline {
            if let Ok((layer, ct, key)) = rx.recv_timeout(Duration::from_millis(200)) {
                assert_eq!(layer, Layer::Low, "só a baixa de software sai");
                seen.push((ct, key));
            }
        }
        assert!(seen.len() >= 10, "baixa: {} AUs em 2s", seen.len());
        assert!(seen[0].1, "primeiro AU da baixa é IDR");
        assert!(
            seen.windows(2).all(|w| w[1].0 > w[0].0),
            "timestamps crescentes"
        );
        drop(pipe);
    }

    /// Corrida do delta 1.1, determinística: um AU da irmã baixa já em
    /// voo (passou pelo check de supressão e está pausado dentro do
    /// callback, antes do gate da sessão consumir) não pode completar a
    /// troca quando a titular cai em runtime e a sessão arma a troca
    /// nesse intervalo; só o primeiro IDR+SPS+PPS da produtora
    /// substituta (o mesmo objeto da alta, agora baixa de software)
    /// completa a troca, e um AU posterior da irmã nem chega ao sink.
    /// Canais/barreiras sincronizam cada passo — nenhuma espera por tempo.
    #[test]
    fn sister_in_flight_cannot_complete_switch_after_titular_fallback() {
        const IDR_SPS_PPS: &[u8] = &[
            0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9,
        ];
        const P_AU: &[u8] = &[0, 0, 0, 1, 0x41, 9];
        fn au(layer: Layer, keyframe: bool, nals: &[u8], ct: i64) -> EncodedFrame {
            EncodedFrame {
                data: Arc::from(nals),
                capture_time: ct,
                keyframe,
                encode_ms: 0.0,
                layer,
                producer: 0,
            }
        }
        type Rec = Vec<(Layer, i64, bool, u64)>;
        let gate = Arc::new(UsableLayer::new()); // padrão selecionado High
        let fell_back = Arc::new(AtomicBool::new(false));
        let delivered: Arc<Mutex<Rec>> = Arc::new(Mutex::new(Vec::new()));
        let forwarded: Arc<Mutex<Rec>> = Arc::new(Mutex::new(Vec::new()));
        let pause = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let shared: SharedSink = {
            let (gate, delivered, forwarded, pause) = (
                gate.clone(),
                delivered.clone(),
                forwarded.clone(),
                pause.clone(),
            );
            Arc::new(Mutex::new(Box::new(move |f: &EncodedFrame| {
                delivered
                    .lock()
                    .unwrap()
                    .push((f.layer, f.capture_time, f.keyframe, f.producer));
                // Pausa determinística entre o check da irmã (já feito,
                // sob o lock) e o consumo pelo gate, como na corrida real.
                if pause.swap(false, Relaxed) {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                if gate.accept_frame(f) {
                    forwarded.lock().unwrap().push((
                        f.layer,
                        f.capture_time,
                        f.keyframe,
                        f.producer,
                    ));
                }
            })))
        };
        let stats = Arc::new(Stats::default());
        let generations = Arc::new(Mutex::new(ProducerGenerations::new()));
        let mut titular = encoder_sink(
            stats.clone(),
            count_cell(true),
            &shared,
            suppress_flags(vec![]),
            101,
            generations.clone(),
        );
        let mut sister = encoder_sink(
            stats.clone(),
            count_cell(false),
            &shared,
            suppress_flags(vec![fell_back.clone()]),
            102,
            generations.clone(),
        );

        // Caminho saudável: alta vai, irmã baixa chega ao sink mas o gate
        // (selecionando a alta) a descarta — nunca intercaladas.
        titular(au(Layer::High, false, P_AU, 10));
        sister(au(Layer::Low, true, IDR_SPS_PPS, 11));
        assert_eq!(
            *forwarded.lock().unwrap(),
            vec![(Layer::High, 10, false, 1)]
        );
        // Armar antes do flag de fallback da titular é no-op (a sessão
        // tenta de novo no próximo tick): a janela entre a forma baixa
        // publicada e o flag não abre a troca para a irmã.
        arm_usable_switch(&shared, &gate, Layer::Low, Some(&fell_back));
        assert_eq!(gate.pending(), None);
        assert_eq!(gate.get(), Layer::High);

        // A irmã já em voo: passa o check, entra no callback e pausa lá,
        // segurando o lock do sink, antes do gate consumir o AU.
        pause.store(true, Relaxed);
        let sister_thread = std::thread::spawn({
            let (shared, fell_back, stats, generations) = (
                shared.clone(),
                fell_back.clone(),
                stats.clone(),
                generations.clone(),
            );
            move || {
                // A irmã em voo tem o próprio sink (a closure do sink da
                // thread principal segue viva para as tentativas seguintes),
                // mas o mesmo objeto produtor (102) e o mesmo registro de
                // gerações da irmã principal.
                let mut sister = encoder_sink(
                    stats,
                    count_cell(false),
                    &shared,
                    suppress_flags(vec![fell_back]),
                    102,
                    generations,
                );
                sister(au(Layer::Low, true, IDR_SPS_PPS, 100));
            }
        });
        entered_rx.recv().expect("irmã pausada no callback");
        // A titular cai em runtime (flag levantado) e a sessão tenta armar
        // a troca nesse intervalo: o lock está com a irmã, então o
        // armamento serializa depois que ela for consumida.
        fell_back.store(true, Relaxed);
        let (trying_tx, trying_rx) = mpsc::channel::<()>();
        let arm_thread = std::thread::spawn({
            let (shared, gate, fell_back) = (shared.clone(), gate.clone(), fell_back.clone());
            move || {
                let _ = trying_tx.send(());
                arm_usable_switch(&shared, &gate, Layer::Low, Some(&fell_back));
            }
        });
        trying_rx
            .recv()
            .expect("armamento tentado com a irmã em voo");
        release_tx.send(()).expect("libera a irmã");
        sister_thread.join().expect("thread da irmã");
        arm_thread.join().expect("thread de armamento");
        // A irmã foi consumida com o gate ainda na alta: o IDR dela NÃO
        // completou a troca; a troca segue armada para a substituta.
        assert_eq!(gate.get(), Layer::High);
        assert_eq!(gate.pending(), Some(Layer::Low));
        assert_eq!(
            *forwarded.lock().unwrap(),
            vec![(Layer::High, 10, false, 1)]
        );
        // A irmã em voo foi carimbada sob o lock com a geração dela
        // para Low (2); a substituta stampa uma geração nova (3).
        assert_eq!(
            delivered.lock().unwrap()[2],
            (Layer::Low, 100, true, 2),
            "irmã em voo: geração antiga de Low"
        );

        // Primeiro IDR+SPS+PPS da produtora substituta: passa e troca.
        titular(au(Layer::Low, true, IDR_SPS_PPS, 200));
        assert_eq!(gate.get(), Layer::Low);
        assert_eq!(gate.pending(), None);
        assert_eq!(
            *forwarded.lock().unwrap(),
            vec![(Layer::High, 10, false, 1), (Layer::Low, 200, true, 3)]
        );

        // Tentativa posterior da irmã: suprimida no pipeline (check sob o
        // lock), nem chega ao sink/consumo — não intercala na substituta
        // nem mesmo com o gate já selecionando Low.
        let delivered_len = delivered.lock().unwrap().len();
        sister(au(Layer::Low, true, IDR_SPS_PPS, 300));
        assert_eq!(delivered.lock().unwrap().len(), delivered_len);
        assert_eq!(
            *forwarded.lock().unwrap(),
            vec![(Layer::High, 10, false, 1), (Layer::Low, 200, true, 3)]
        );
        // E a substituta segue fluindo no caminho saudável pós-troca.
        titular(au(Layer::Low, false, P_AU, 201));
        assert_eq!(
            *forwarded.lock().unwrap(),
            vec![
                (Layer::High, 10, false, 1),
                (Layer::Low, 200, true, 3),
                (Layer::Low, 201, false, 3)
            ]
        );
    }

    /// Queda isolada da baixa VA com a alta saudável (R1): a captura VA
    /// fica (a flag da titular nem sobe), mas a camada baixa é retirada
    /// de verdade — `layer_retired` barra alimentação (captura +
    /// heartbeat) e o sink suprime a emissão dos seus AUs; a alta segue
    /// fluindo intacta e o fallback único da titular não é afetado.
    #[test]
    fn low_sibling_alone_fallback_retires_feeding_and_emission() {
        let high_soft = AtomicBool::new(false);
        let own_soft = AtomicBool::new(false);
        // Saudável: nada retirado.
        assert!(!layer_retired(true, &own_soft, Some(&high_soft)));
        // Só a baixa caiu: retirada pela própria flag.
        own_soft.store(true, Relaxed);
        assert!(layer_retired(true, &own_soft, Some(&high_soft)));
        // A titular nunca é retirada por este caminho (fallback único).
        assert!(!layer_retired(false, &own_soft, Some(&high_soft)));
        own_soft.store(false, Relaxed);
        // Só a titular caiu: irmã retirada pela flag da alta.
        high_soft.store(true, Relaxed);
        assert!(layer_retired(true, &own_soft, Some(&high_soft)));
        assert!(!layer_retired(false, &own_soft, Some(&high_soft)));

        // Emissão: sink da baixa suprime após a própria queda; o da
        // titular (sem flags) segue entregando.
        let delivered: Arc<Mutex<Vec<(Layer, i64)>>> = Arc::new(Mutex::new(Vec::new()));
        let shared: SharedSink = {
            let delivered = delivered.clone();
            Arc::new(Mutex::new(Box::new(move |f: &EncodedFrame| {
                delivered.lock().unwrap().push((f.layer, f.capture_time));
            })))
        };
        let stats = Arc::new(Stats::default());
        let generations = Arc::new(Mutex::new(ProducerGenerations::new()));
        let own_flag = Arc::new(AtomicBool::new(false));
        let mut titular = encoder_sink(
            stats.clone(),
            count_cell(true),
            &shared,
            suppress_flags(vec![]),
            101,
            generations.clone(),
        );
        let mut sister = encoder_sink(
            stats.clone(),
            count_cell(false),
            &shared,
            suppress_flags(vec![own_flag.clone()]),
            102,
            generations,
        );
        let au = |layer: Layer, ct: i64| EncodedFrame {
            data: Arc::from(&[0u8, 0, 0, 1, 0x41, 9][..]),
            capture_time: ct,
            keyframe: false,
            encode_ms: 0.0,
            layer,
            producer: 0,
        };
        sister(au(Layer::Low, 10));
        assert_eq!(*delivered.lock().unwrap(), vec![(Layer::Low, 10)]);
        own_flag.store(true, Relaxed);
        sister(au(Layer::Low, 11));
        assert_eq!(
            *delivered.lock().unwrap(),
            vec![(Layer::Low, 10)],
            "AU da baixa caída nem chega ao sink"
        );
        titular(au(Layer::High, 12));
        assert_eq!(
            *delivered.lock().unwrap(),
            vec![(Layer::Low, 10), (Layer::High, 12)]
        );
    }

    /// R1 (Linux VA): capture/scale por plano nas DUAS ordens de
    /// subida e quando só a Low sobe (sem acesso a GPU: decisão
    /// pura sobre `LayerSpec`+backend). Alguma VA iniciada =>
    /// captura na geometria do plano (alta do plano) com memória
    /// VA; cada encoder declara essa geometria como entrada
    /// (`encoder_input_for`): direta na alta, com segmento de
    /// escala na baixa. Só-Low VA mantém a geometria do plano
    /// para a sua escala funcionar; plano só-Low é captura==Low
    /// (nenhum segmento, nenhuma quarta sessão); sem VA, a
    /// captura é o tamanho da camada de software única em
    /// memória de sistema.
    #[test]
    fn capture_and_scale_plan_for_both_orders_and_low_only() {
        let preset = Preset {
            height: 1080,
            fps: 60,
            kbps: 9000,
        };
        let plan = preset.webcam_layer_plan(1920, 1080);
        let (high, low) = (plan[0], plan[1]);
        assert_eq!((high.width(), high.height()), (1920, 1080));
        assert_eq!((low.width(), low.height()), (640, 360));
        let geom = |t: crate::capture::CaptureTarget| (t.out_w, t.out_h, t.va_memory);
        // Secundária Low primeiro, alta VA sobe depois (e a ordem
        // inversa primária): mesma captura do plano, VA.
        assert_eq!(
            geom(capture_target_for(&plan, &[(low, true), (high, true)])),
            (1920, 1080, true)
        );
        assert_eq!(
            geom(capture_target_for(&plan, &[(high, true), (low, true)])),
            (1920, 1080, true)
        );
        // Só a Low VA sobe (quarta sessão recusada para a alta):
        // a captura NÃO encolhe para a baixa -- continua a
        // geometria do plano, e a baixa a escala no segmento VA.
        assert_eq!(
            geom(capture_target_for(&plan, &[(low, true)])),
            (1920, 1080, true),
            "só-Low VA: geometria do plano para o segmento de escala"
        );
        // Entradas declaradas pelos encoders sob essa captura.
        assert_eq!(encoder_input_for(high, 1920, 1080), (None, false));
        assert_eq!(
            encoder_input_for(low, 1920, 1080),
            (Some((1920, 1080)), true),
            "baixa recebe geometria VA da captura e escala"
        );
        // Plano só-Low (modo 360p): captura é a própria baixa.
        let plan360 = preset.webcam_layer_plan(640, 360);
        assert_eq!(plan360.len(), 1);
        assert_eq!(plan360[0].layer, Layer::Low);
        assert_eq!(
            geom(capture_target_for(&plan360, &[(plan360[0], true)])),
            (640, 360, true)
        );
        assert_eq!(encoder_input_for(plan360[0], 640, 360), (None, false));
        // Sem VA (fallback de software): tamanho da camada única.
        let sw = LayerSpec::new(Layer::Low, software_low_config(low.cfg));
        assert_eq!(
            geom(capture_target_for(&plan, &[(sw, false)])),
            (sw.width(), sw.height(), false)
        );
        // Aposentadoria por CAMADA nas duas ordens; titular e
        // camada única nunca se aposentam por este caminho.
        assert!(layer_retires_when_soft(
            Layer::Low,
            &[Layer::Low, Layer::High]
        ));
        assert!(layer_retires_when_soft(
            Layer::Low,
            &[Layer::High, Layer::Low]
        ));
        assert!(!layer_retires_when_soft(
            Layer::High,
            &[Layer::Low, Layer::High]
        ));
        assert!(!layer_retires_when_soft(Layer::Low, &[Layer::Low]));
    }

    fn sink_au(layer: Layer, ct: i64) -> EncodedFrame {
        EncodedFrame {
            data: Arc::from(&[0u8, 0, 0, 1, 0x41, 9][..]),
            capture_time: ct,
            keyframe: false,
            encode_ms: 0.0,
            layer,
            producer: 0,
        }
    }

    /// R1 (Linux VA): papéis finalizados por CAMADA, não pela
    /// ordem de subida. Low secundária iniciada primeiro + alta
    /// VA depois: a alta é a titular (conta stats, nunca é
    /// suprimida -- nem pela queda só da Low, que observa a flag
    /// da Low, nem pela própria queda) e a baixa só é suprimida
    /// pelas flags reais `[high_soft, own]` depois que a alta
    /// existe. Com só a Low iniciada, ela é a utilizável:
    /// conta stats e a sua substituta de software entrega mesmo
    /// com a própria flag levantada.
    #[test]
    fn sink_roles_finalize_by_layer_not_start_order() {
        let delivered: Arc<Mutex<Vec<(Layer, i64)>>> = Arc::new(Mutex::new(Vec::new()));
        let shared: SharedSink = {
            let delivered = delivered.clone();
            Arc::new(Mutex::new(Box::new(move |f: &EncodedFrame| {
                delivered.lock().unwrap().push((f.layer, f.capture_time));
            })))
        };
        let stats = Arc::new(Stats::default());
        let generations = Arc::new(Mutex::new(ProducerGenerations::new()));
        let high_soft = Arc::new(AtomicBool::new(false));
        let low_soft = Arc::new(AtomicBool::new(false));
        // Ordem de subida secundária: Low primeiro, alta depois.
        let roles: Vec<(Layer, CountCell, SuppressFlags)> = vec![
            (Layer::Low, count_cell(false), suppress_flags(vec![])),
            (Layer::High, count_cell(false), suppress_flags(vec![])),
        ];
        let mut low_sink = encoder_sink(
            stats.clone(),
            roles[0].1.clone(),
            &shared,
            roles[0].2.clone(),
            102,
            generations.clone(),
        );
        let mut high_sink = encoder_sink(
            stats.clone(),
            roles[1].1.clone(),
            &shared,
            roles[1].2.clone(),
            101,
            generations.clone(),
        );
        finalize_sink_roles(&roles, Layer::High, true, &high_soft, &low_soft);
        assert!(!roles[0].1.load(Relaxed), "stats só no objeto alta");
        assert!(roles[1].1.load(Relaxed));
        assert_eq!(
            roles[0].2.lock().unwrap().len(),
            2,
            "baixa suprime com as duas flags reais"
        );
        assert!(
            roles[1].2.lock().unwrap().is_empty(),
            "titular nunca suprimido"
        );
        // Ambas entregam; só a alta conta.
        low_sink(sink_au(Layer::Low, 1));
        high_sink(sink_au(Layer::High, 2));
        assert_eq!(stats.encoded.load(Relaxed), 1);
        // Queda SÓ da baixa: a alta saudável NÃO é suprimida.
        low_soft.store(true, Relaxed);
        high_sink(sink_au(Layer::High, 3));
        low_sink(sink_au(Layer::Low, 4));
        assert_eq!(stats.encoded.load(Relaxed), 2);
        // Queda da alta: a baixa irmã é suprimida; a substituta
        // da titular (mesmo objeto) segue entregando e contando.
        low_soft.store(false, Relaxed);
        high_soft.store(true, Relaxed);
        low_sink(sink_au(Layer::Low, 5));
        high_sink(sink_au(Layer::High, 6));
        assert_eq!(stats.encoded.load(Relaxed), 3);
        assert_eq!(
            *delivered.lock().unwrap(),
            vec![
                (Layer::Low, 1),
                (Layer::High, 2),
                (Layer::High, 3),
                (Layer::High, 6)
            ]
        );
    }

    /// R1 (Linux VA): só a Low VA subiu (alta recusada) -- ela é
    /// a camada utilizável: conta stats, sem supressão (a própria
    /// queda vira entrega de software, nunca suprimida por si mesma).
    #[test]
    fn sink_roles_low_only_counts_and_delivers_own_fallback() {
        let delivered: Arc<Mutex<Vec<(Layer, i64)>>> = Arc::new(Mutex::new(Vec::new()));
        let shared: SharedSink = {
            let delivered = delivered.clone();
            Arc::new(Mutex::new(Box::new(move |f: &EncodedFrame| {
                delivered.lock().unwrap().push((f.layer, f.capture_time));
            })))
        };
        let stats = Arc::new(Stats::default());
        let generations = Arc::new(Mutex::new(ProducerGenerations::new()));
        let high_soft = Arc::new(AtomicBool::new(false));
        let low_soft = Arc::new(AtomicBool::new(false));
        let roles: Vec<(Layer, CountCell, SuppressFlags)> =
            vec![(Layer::Low, count_cell(false), suppress_flags(vec![]))];
        let mut low_sink = encoder_sink(
            stats.clone(),
            roles[0].1.clone(),
            &shared,
            roles[0].2.clone(),
            102,
            generations,
        );
        finalize_sink_roles(&roles, Layer::Low, false, &high_soft, &low_soft);
        assert!(roles[0].1.load(Relaxed), "baixa única conta");
        assert!(
            roles[0].2.lock().unwrap().is_empty(),
            "baixa única sem supressão"
        );
        low_soft.store(true, Relaxed);
        low_sink(sink_au(Layer::Low, 1));
        assert_eq!(*delivered.lock().unwrap(), vec![(Layer::Low, 1)]);
        assert_eq!(stats.encoded.load(Relaxed), 1);
    }
}
