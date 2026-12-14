//! Linux H.264 encoder: VA-API through GStreamer (`vah264lpenc` / `vah264enc`), with the bundled
//! OpenH264 as software fallback. Same surface as the Windows Media Foundation encoder plus
//! `push` of GStreamer [`Frame`]s. Portable types and Annex-B helpers live in
//! `crate::media::encoder`; backend selection, the bitrate gate and format conversion are pure
//! code in `crate::media::venc`.
//!
//! Clock domains: the `capture_time` given to `push` (`platform::clock::now_100ns`) is the only
//! timestamp that reaches `EncodedFrame::capture_time`. GStreamer PTS is internal (capture time
//! relative to the first frame) and only used to match each output access unit back to its input.
//!
//! Key frames: `key-int-max` is 1024 (the property maximum; 0 would mean an automatic periodic
//! GOP), so IDRs happen on demand (`force_keyframe`) and at start, like the Windows encoder.
//! Every request, from any viewer, coalesces in the shared `IdrGate` (at most one IDR per
//! second per layer, safety IDR about 10 s after the last emission).

pub(crate) use crate::media::encoder::*;
pub(crate) use crate::media::venc::Backend;

use crate::gpu::Gpu;
use crate::gst::{Frame, gst_init};
use crate::media::h264::{is_constrained_baseline, is_high_profile, parse_sps_profile};
use crate::media::venc::{
    Availability, BITRATE_GATE_MS, BitrateGate, I420, Override, PtsMap, backend_chain,
    effective_backend, nv12_to_i420, nv12_to_i420_scaled, select_backend, va_launch_string,
    va_vbv_buffer_kbit,
};
use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Encoder as OhEncoder, EncoderConfig as OhConfig, FrameRate, FrameType,
    IntraFramePeriod, Profile, RateControlMode, UsageType,
};
use std::ffi::c_void;
use std::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed,
    Ordering::Release,
};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Pending {
    bitrate: Option<u32>,
    keyframe: bool,
}

enum Msg {
    Frame(Frame, i64),
    Stop,
}

type Output = Arc<Mutex<Box<dyn FnMut(EncodedFrame) + Send>>>;

fn emit(out: &Output, f: EncodedFrame) {
    if let Ok(mut cb) = out.lock() {
        (*cb)(f);
    }
}

pub struct Encoder {
    tx: Option<Sender<Msg>>,
    queued: Arc<AtomicUsize>,
    pending: Arc<Mutex<Pending>>,
    has_pending: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    backend: Backend,
    /// Bitrate ceiling (`set_bitrate` clamp) of the config the worker
    /// encodes at *now*: lowered to the software-low NOMINAL ceiling
    /// when VA-API gives up -- independent of the fallback's real
    /// initial rate -- so session rate control can never push the
    /// fallback past its ceiling but can always climb back to it.
    max_bitrate: Arc<AtomicU32>,
    /// Output shape the worker encodes at *now* (shared with the
    /// worker, which rewrites it on a runtime fallback). The whole
    /// `LayerInfo` -- start/initial rate AND nominal ceiling -- is
    /// published under this one lock, so a snapshot never mixes the
    /// new fallback layer/initial rate with the old hardware ceiling
    /// (or vice versa): nominal and applied always come from the
    /// same producer at the same tick.
    effective: Arc<Mutex<LayerInfo>>,
    /// Raised by the worker when a VA-API encoder fell back to OpenH264 at runtime. `name` keeps
    /// the engine chosen at start (API parity with Windows); `backend()` and `display_name()`
    /// report the live one.
    soft: Arc<AtomicBool>,
    pub name: String,
    pub dropped: Arc<AtomicU64>,
}

/// Which backend the picker (and the capture side) should plan for: honours
/// `INSTSCREEN_ENCODER` and the VA elements present in the GStreamer registry.
#[cfg_attr(not(test), allow(dead_code))] // lets the capture side plan VA vs system memory (part B)
pub(crate) fn probe_backend() -> Backend {
    if gst_init().is_err() {
        return Backend::OpenH264;
    }
    select_backend(Override::from_env(), probe_availability())
}

fn probe_availability() -> Availability {
    let has = |n: &str| gst::ElementFactory::find(n).is_some();
    Availability {
        vah264lpenc: has("vah264lpenc"),
        vah264enc: has("vah264enc"),
    }
}

impl Encoder {
    // API parity with the Windows twin; the Linux pipeline starts layers
    // via `start_with_input` and tests via `start_with`.
    #[allow(dead_code)]
    pub fn start(
        _gpu: &Gpu,
        cfg: EncoderConfig,
        on_output: impl FnMut(EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        Self::start_with(Override::from_env(), cfg, on_output)
    }

    /// Like [`Encoder::start`] with an explicit backend override (tests, smoke runs).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn start_with(
        ov: Override,
        cfg: EncoderConfig,
        on_output: impl FnMut(EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        Self::start_with_input(ov, cfg, None, false, None, on_output)
    }

    /// `start_with` plus an input-size hint for pipelines that derive a
    /// scaled-down layer from capture-sized frames: when `input_size`
    /// differs from the encoder's output size, the VA launch inserts a
    /// scale segment (`vapostproc` for VA-memory input, `videoscale`
    /// otherwise -- `input_va`) scaling to this encoder's own output
    /// size (`cfg`), and the software engine scales NV12 in
    /// `nv12_to_i420_scaled`. Through the normal `start_with` the input
    /// is assumed to already match the output size. `soft` optionally
    /// supplies the runtime-fallback flag the worker raises (the
    /// pipeline pre-creates it for a low sibling so its sink/feeding
    /// can retire the layer the moment this encoder falls alone).
    pub(crate) fn start_with_input(
        ov: Override,
        cfg: EncoderConfig,
        input_size: Option<(u32, u32)>,
        input_va: bool,
        soft: Option<Arc<AtomicBool>>,
        on_output: impl FnMut(EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        if cfg.width < 2
            || cfg.height < 2
            || !cfg.width.is_multiple_of(2)
            || !cfg.height.is_multiple_of(2)
        {
            bail!("tamanho de saída inválido: {}x{}", cfg.width, cfg.height);
        }
        gst_init()?;
        let out: Output = Arc::new(Mutex::new(Box::new(on_output)));
        // One IDR gate per encoder/layer, shared by the worker thread and the
        // VA output callback (which stamps emissions on its own thread).
        let idr_gate = Arc::new(Mutex::new(IdrGate::new()));
        let idr_t0 = Instant::now();
        let mut init = Init::Soft;
        let mut backend = Backend::OpenH264;
        let scale_hint = input_size
            .filter(|&(w, h)| (w, h) != (cfg.width, cfg.height))
            .map(|(w, h)| (w, h, cfg.width, cfg.height, input_va));
        for b in backend_chain(ov, probe_availability()) {
            match b {
                Backend::VaApi { element } => {
                    match VaEngine::new(
                        element,
                        &cfg,
                        out.clone(),
                        idr_gate.clone(),
                        idr_t0,
                        scale_hint,
                    ) {
                        Ok(e) => {
                            init = Init::Va(Box::new(e));
                            backend = b;
                            break;
                        }
                        Err(e) => eprintln!("[encoder] {element} indisponível: {e:#}"),
                    }
                }
                Backend::OpenH264 => break,
            }
        }
        // No hardware encoder was obtained (VA elements absent — forced
        // Vaapi — or every VA init really refused after the probe said
        // present): the software engine must not inherit a high config.
        // It encodes the capped software-low config instead (≤720p30,
        // tagged Low); the pipeline additionally detects the OpenH264
        // backend and restarts as the sole software layer so capture
        // sizing and heartbeat cadence match. An explicit Software
        // override keeps the caller's config untouched (tests/fixtures
        // that encode synthetic high modes on purpose).
        let cfg = if backend == Backend::OpenH264 && ov != Override::Software {
            software_fallback_config(cfg, cfg.bitrate)
        } else {
            cfg
        };
        let effective = Arc::new(Mutex::new(LayerInfo::from(LayerSpec::new(cfg.layer, cfg))));
        let max_bitrate = Arc::new(AtomicU32::new(cfg.bitrate.max(1)));

        let (tx, rx) = channel::<Msg>();
        let queued = Arc::new(AtomicUsize::new(0));
        let pending = Arc::new(Mutex::new(Pending::default()));
        let has_pending = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let soft = soft.unwrap_or_default();
        let ctx = Worker {
            cfg,
            rx,
            queued: queued.clone(),
            pending: pending.clone(),
            has_pending: has_pending.clone(),
            stop: stop.clone(),
            soft: soft.clone(),
            effective: effective.clone(),
            max_bitrate: max_bitrate.clone(),
            out,
            idr: idr_gate,
            idr_t0,
        };
        let thread = std::thread::Builder::new()
            .name("instscreen-encoder".into())
            .spawn(move || ctx.run(init))
            .context("falha ao iniciar a thread do encoder")?;
        Ok(Self {
            tx: Some(tx),
            queued,
            pending,
            has_pending,
            stop,
            thread: Some(thread),
            backend,
            max_bitrate,
            effective,
            soft,
            name: backend.display_name(),
            dropped: Default::default(),
        })
    }

    /// The engine currently producing frames (OpenH264 after a runtime fallback).
    pub fn backend(&self) -> Backend {
        effective_backend(self.backend, self.soft.load(Acquire))
    }

    /// Label of the live engine, for the UI and the companion (unlike `name`, it follows a
    /// runtime VA-API -> OpenH264 fallback).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn display_name(&self) -> String {
        self.backend().display_name()
    }

    /// Engine class actually producing this encoder's frames (API
    /// parity with the Windows twin): VA-API until it gives up, then
    /// software.
    pub fn kind(&self) -> EncoderKind {
        match self.backend() {
            Backend::VaApi { .. } => EncoderKind::Hardware,
            Backend::OpenH264 => EncoderKind::Software,
        }
    }

    /// Shape this encoder encodes at now (API parity with the Windows
    /// twin): the start config until a runtime fallback rewrites it to
    /// the capped software-low config. `bitrate` is the real rate
    /// the (fallback) engine starts at and `nominal_bitrate` the
    /// independent ceiling future requests may climb to -- both
    /// read from the one published snapshot.
    pub fn effective_info(&self) -> LayerInfo {
        *self.effective.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Output layer this encoder currently produces (API parity).
    #[allow(dead_code)]
    pub fn layer(&self) -> Layer {
        self.effective_info().layer
    }

    /// True once a VA-API encoder gave up and the worker switched to OpenH264: the capture then
    /// has to deliver system-memory frames.
    pub(crate) fn soft_flag(&self) -> Arc<AtomicBool> {
        self.soft.clone()
    }

    /// Non-blocking: at most 2 frames ever wait for the encoder; the rest are counted in
    /// `dropped`.
    pub(crate) fn push(&self, frame: Frame, capture_time: i64) {
        if let Some(tx) = &self.tx {
            if self.queued.load(Relaxed) >= 2 {
                self.dropped.fetch_add(1, Relaxed);
                return;
            }
            self.queued.fetch_add(1, Relaxed);
            if tx.send(Msg::Frame(frame, capture_time)).is_err() {
                self.queued.fetch_sub(1, Relaxed);
            }
        }
    }

    /// Session rate control for this layer, clamped to its NOMINAL
    /// ceiling (`max_bitrate`: the hub target derives from the
    /// possibly higher preset, and a capped low/software layer must
    /// never exceed its own ceiling -- but after a runtime fallback
    /// that ceiling is the software nominal, so a request may climb
    /// back to it from the fallback's lower initial rate).
    pub fn set_bitrate(&self, bps: u32) {
        if let Ok(mut p) = self.pending.lock() {
            p.bitrate = Some(bps.min(self.max_bitrate.load(Relaxed).max(1)));
            self.has_pending.store(true, Release);
        }
    }

    pub fn force_keyframe(&self) {
        if let Ok(mut p) = self.pending.lock() {
            p.keyframe = true;
            self.has_pending.store(true, Release);
        }
    }

    /// Asks the worker thread to stop (dropping the VA pipeline) without
    /// joining it: the pipeline's drop path signals every layer first,
    /// then the last `Arc<Encoder>` drop joins. Idempotent; `Drop`
    /// repeats the same signal before joining.
    pub(crate) fn request_stop(&self) {
        self.stop.store(true, Relaxed);
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Stop);
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Msg::Stop);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Worker thread
// ---------------------------------------------------------------------------------------------

enum Init {
    Va(Box<VaEngine>),
    Soft,
}

enum Engine {
    Va(Box<VaEngine>),
    Soft(Box<SoftEngine>),
}

struct Worker {
    cfg: EncoderConfig,
    rx: Receiver<Msg>,
    queued: Arc<AtomicUsize>,
    pending: Arc<Mutex<Pending>>,
    has_pending: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    soft: Arc<AtomicBool>,
    effective: Arc<Mutex<LayerInfo>>,
    max_bitrate: Arc<AtomicU32>,
    out: Output,
    idr: Arc<Mutex<IdrGate>>,
    idr_t0: Instant,
}

impl Worker {
    /// Moves a queued mailbox request into the gate (and a keyframe ask
    /// into the IdrGate). Called once per worker tick before encoding.
    fn drain_pending(&self, gate: &mut BitrateGate) {
        if self.has_pending.swap(false, Acquire)
            && let Ok(mut p) = self.pending.lock()
        {
            let p = std::mem::take(&mut *p);
            if let Some(b) = p.bitrate {
                gate.request(b);
            }
            if p.keyframe
                && let Ok(mut g) = self.idr.lock()
            {
                g.request();
            }
        }
    }

    /// VA-API gave up (`poll_error`/stalled): switch this encoder to
    /// the capped software-low config at the current rate — never a
    /// software engine at the high config. The fallback's INITIAL
    /// rate is the real current rate clamped to the software space
    /// (`fb.bitrate`, what the new OpenH264 engine starts at), kept
    /// strictly separate from the NOMINAL ceiling
    /// (`software_fallback_nominal_bps`: the software-low cap of the
    /// original config, independent of the current rate). Registering
    /// the initial rate as the ceiling would freeze recovery forever
    /// whenever the budget had capped the hardware rate below the
    /// ceiling (e.g. applied 1 Mbps of a 2.5 Mbps ceiling); instead
    /// the ceiling above is published in `max_bitrate` (the
    /// `set_bitrate` clamp) and in the effective snapshot's
    /// `nominal_bitrate`, while `bitrate` carries the initial rate.
    /// Publishes the new effective shape (initial + ceiling, one
    /// snapshot) and the ceiling *before* raising `soft`, so any
    /// observer that sees the fallback also sees the low shape with
    /// both rates. Returns the fallback config (initial rate, for
    /// the caller to build the engine at) and the nominal ceiling
    /// (the worker's future-request clamp).
    ///
    /// The cutover also discards every VA-era rate still in flight:
    /// the value retained in `gate` under the VA 2 s window and any
    /// bitrate sitting in the `pending` mailbox. Both fallbacks call
    /// this with their gate, so neither `poll_error` nor `stalled`
    /// can apply an obsolete rate to the software engine on the next
    /// tick while `cur_bps`/`effective` still report the initial
    /// rate. Requests linearized after the cutover are preserved
    /// (see the lock comment below).
    fn adopt_software_fallback(
        &self,
        cur_bps: u32,
        gate: &mut BitrateGate,
    ) -> (EncoderConfig, u32) {
        let fb = software_fallback_config(self.cfg, cur_bps);
        let ceiling_bps = software_fallback_nominal_bps(self.cfg);
        // Cutover is atomic against producers: holding the mailbox
        // lock across publication makes a producer's `set_bitrate`
        // linearize either before this block (its bitrate sits in
        // the mailbox or was already drained into the gate: VA-era,
        // discarded here) or after it (clamped to the new ceiling,
        // read under the same lock in `set_bitrate`, and kept for
        // the next tick). Lock order pending -> effective/idr
        // matches `drain_pending`.
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        pending.bitrate = None;
        // A pre-cutover keyframe ask is not lost: it is folded into
        // the unconditional fallback IDR requested below (the new
        // OpenH264 encoder starts with an IDR in any case). Leaving
        // it in the mailbox would only buy a second, spurious IDR
        // when the next tick drains it again.
        pending.keyframe = false;
        self.has_pending.store(false, Release);
        if let Ok(mut eff) = self.effective.lock() {
            *eff = LayerInfo {
                layer: fb.layer,
                width: fb.width,
                height: fb.height,
                fps: fb.fps,
                bitrate: fb.bitrate,
                nominal_bitrate: ceiling_bps,
            };
        }
        self.max_bitrate.store(ceiling_bps.max(1), Release);
        // Rebuild the gate instead of merely zeroing its interval: a
        // fresh gate also drops the retained pending rate and its
        // last-apply time, so the next tick applies nothing and a
        // fresh post-fallback request is not throttled by the VA
        // window either (the software path is unthrottled).
        *gate = BitrateGate::new(0);
        if let Ok(mut g) = self.idr.lock() {
            g.request();
        }
        self.soft.store(true, Release);
        (fb, ceiling_bps)
    }

    fn run(self, init: Init) {
        crate::prio::below_normal("Capture");
        let cfg = self.cfg;
        let mut engine = match init {
            Init::Va(e) => Engine::Va(e),
            Init::Soft => Engine::Soft(Box::new(SoftEngine::new(&cfg))),
        };
        // Radeonsi emits an extra IDR on every runtime bitrate change: coalesce on VA. The
        // software path changes the rate in place, so it is not throttled (until it has to
        // recreate the encoder, see `SoftEngine::set_bitrate`).
        let mut gate = BitrateGate::new(match engine {
            Engine::Va(_) => BITRATE_GATE_MS,
            Engine::Soft(_) => 0,
        });
        let mut cur_bps = cfg.bitrate;
        // Nominal ceiling future bitrate requests clamp to: the
        // configured rate at start, the software-low NOMINAL ceiling
        // after a runtime fallback (independent of the fallback's
        // real initial rate in `cur_bps`, so recovery up to the
        // ceiling stays possible; requests queued before the switch
        // are discarded with the VA-era gate/mailbox at the cutover,
        // and later ones clamp to it below, never past it).
        let mut eff_ceiling_bps = cfg.bitrate;
        // After a fallback to a lower fps, decimate pushed frames to the
        // new cadence on the shared capture clock (timestamps of the
        // frames that are encoded are preserved exactly); the bounded
        // queue (2) and heartbeat pushes are untouched.
        let mut fb_cadence: Option<crate::media::pipeline::Cadence> = None;
        loop {
            let msg = match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if self.stop.load(Relaxed) {
                break;
            }
            self.drain_pending(&mut gate);
            if let Engine::Va(va) = &mut engine
                && let Some(err) = va.poll_error()
            {
                eprintln!(
                    "[encoder] erro no pipeline VA-API: {err}; usando OpenH264 (baixa até 720p30)"
                );
                let (fb, ceiling_bps) = self.adopt_software_fallback(cur_bps, &mut gate);
                engine = Engine::Soft(Box::new(SoftEngine::new(&fb)));
                eff_ceiling_bps = ceiling_bps;
                cur_bps = fb.bitrate;
                if fb.fps < cfg.fps {
                    fb_cadence = Some(crate::media::pipeline::Cadence::new(fb.fps));
                }
            }
            let (frame, ct) = match msg {
                Some(Msg::Stop) => break,
                Some(Msg::Frame(f, ct)) => {
                    self.queued.fetch_sub(1, Relaxed);
                    (f, ct)
                }
                None => continue,
            };
            if let Some(cad) = &mut fb_cadence
                && !cad.accept(ct)
            {
                continue;
            }
            let now_ms = self.idr_t0.elapsed().as_millis() as u64;
            // IDR approval happens before the bitrate gate: on VA a
            // bitrate change can emit its own IDR, so it may only use the
            // bypass when the IDR gate approved a force for this frame.
            let force_idr = self.idr.lock().map(|mut g| g.poll(now_ms)).unwrap_or(false);
            if let Some(bps) = gate.poll(now_ms, force_idr) {
                // Clamp to the live config's NOMINAL ceiling: a fresh
                // request must not push the software low past its cap,
                // and a later recovery request may climb all the way to
                // that ceiling (not just to the fallback's initial
                // rate). (A request queued before a runtime fallback
                // never reaches here: the cutover discards it.)
                let bps = bps.min(eff_ceiling_bps.max(1));
                cur_bps = bps;
                match &mut engine {
                    Engine::Va(va) => va.set_bitrate(bps),
                    Engine::Soft(s) => {
                        if !s.set_bitrate(bps) {
                            gate.set_interval(BITRATE_GATE_MS);
                        }
                    }
                }
            }
            if force_idr {
                match &mut engine {
                    Engine::Va(va) => va.force_keyframe(),
                    Engine::Soft(s) => s.force_keyframe(),
                }
            }
            match &mut engine {
                Engine::Va(va) => {
                    if let Err(e) = va.push(&frame, ct, &cfg) {
                        eprintln!("[encoder] push VA-API: {e:#}");
                    }
                    if va.stalled() {
                        eprintln!("[encoder] VA-API sem saída; usando OpenH264 (baixa até 720p30)");
                        let (fb, ceiling_bps) = self.adopt_software_fallback(cur_bps, &mut gate);
                        engine = Engine::Soft(Box::new(SoftEngine::new(&fb)));
                        eff_ceiling_bps = ceiling_bps;
                        cur_bps = fb.bitrate;
                        if fb.fps < cfg.fps {
                            fb_cadence = Some(crate::media::pipeline::Cadence::new(fb.fps));
                        }
                    }
                }
                Engine::Soft(s) => match s.encode(&frame, ct) {
                    Ok(Some(f)) => {
                        let emitted_ms = self.idr_t0.elapsed().as_millis() as u64;
                        if let Ok(mut g) = self.idr.lock() {
                            g.note_emitted(emitted_ms, has_idr(&f.data));
                        }
                        emit(&self.out, f);
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("[encoder] OpenH264: {e:#}"),
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// VA-API (GStreamer) engine
// ---------------------------------------------------------------------------------------------

struct VaEngine {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    enc: gst::Element,
    sink: gst_app::AppSink,
    map: Arc<Mutex<PtsMap<Instant>>>,
    produced: Arc<AtomicU64>,
    caps: Option<gst::Caps>,
    first_ct: Option<i64>,
    last_pts: u64,
    pushed: u64,
    first_push: Option<Instant>,
    fps: u32,
}

/// Only the typed `gst::PARAM_FLAG_MUTABLE_PLAYING` bit counts: a
/// property that is merely `gst::PARAM_FLAG_CONTROLLABLE` is not mutable
/// in PLAYING, while one carrying only `MUTABLE_PLAYING` (no
/// `CONTROLLABLE`) is -- that is the `cpb-size` case the VA encoders
/// declare. Pure over the raw flag bits so the matrix is unit-tested
/// without a GPU or a live element.
fn mutable_in_playing_flags(flags: gst::glib::ParamFlags) -> bool {
    flags.contains(gst::PARAM_FLAG_MUTABLE_PLAYING)
}

/// True when `enc` declares property `name` mutable in PLAYING. The bit
/// is the typed root constant `gst::PARAM_FLAG_MUTABLE_PLAYING` of the
/// pinned gstreamer 0.25 binding (generated from the Gst GIR,
/// ultimately `GST_PARAM_MUTABLE_PLAYING` in `gst/gstparam.h`) -- not a
/// hand-computed `1 << 9` derived from `G_PARAM_USER_SHIFT`, and not a
/// `ParamFlags` bitflags type (the pinned binding exposes these root
/// constants directly). Read from the live ParamSpec so older element
/// variants without the declaration are never written in PLAYING, and a
/// property that does not exist is never mutable (existence check
/// preserved: `is_some_and` short-circuits on `find_property` returning
/// `None`).
fn property_mutable_in_playing(enc: &gst::Element, name: &str) -> bool {
    use gstreamer::glib::prelude::*;
    enc.find_property(name)
        .is_some_and(|spec| mutable_in_playing_flags(spec.flags()))
}

impl VaEngine {
    fn new(
        element: &str,
        cfg: &EncoderConfig,
        out: Output,
        idr: Arc<Mutex<IdrGate>>,
        idr_t0: Instant,
        scale: Option<(u32, u32, u32, u32, bool)>,
    ) -> Result<Self> {
        let desc = va_launch_string(
            element,
            (cfg.bitrate / 1000).max(1),
            cfg.fps.max(1),
            level_4_2_fits(cfg.width, cfg.height, cfg.fps.max(1)),
            scale,
        );
        let pipeline = gst::parse::launch(&desc)
            .map_err(|e| anyhow!("pipeline {element}: {e}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("descrição não é um pipeline"))?;
        let by_name = |n: &str| {
            pipeline
                .by_name(n)
                .ok_or_else(|| anyhow!("elemento {n} ausente"))
        };
        let src = by_name("src")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow!("src não é AppSrc"))?;
        let enc = by_name("enc")?;
        // `vah264enc` received its 2-frame VBV (`cpb-size`, kbit) in the launch
        // string. For an element without it there (the low-power encoder), set
        // the same property here when it exposes one -- still before PLAYING,
        // since a runtime change in PLAYING is not assumed to be accepted.
        if element != "vah264enc" && enc.find_property("cpb-size").is_some() {
            enc.set_property(
                "cpb-size",
                va_vbv_buffer_kbit((cfg.bitrate / 1000).max(1), cfg.fps.max(1)),
            );
        }
        let sink = by_name("out")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("out não é AppSink"))?;
        let map = Arc::new(Mutex::new(PtsMap::<Instant>::new(64)));
        let produced = Arc::new(AtomicU64::new(0));
        let (map2, produced2, idr2) = (map.clone(), produced.clone(), idr.clone());
        let layer = cfg.layer;
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let Some(buf) = sample.buffer() else {
                        return Ok(gst::FlowSuccess::Ok);
                    };
                    let data: Arc<[u8]> = {
                        let m = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                        Arc::from(m.as_slice())
                    };
                    let keyframe = !buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let pts = buf.pts().map(|t| t.nseconds());
                    let Some((capture_time, t_in)) =
                        map2.lock().ok().and_then(|mut m| m.take(pts))
                    else {
                        return Ok(gst::FlowSuccess::Ok);
                    };
                    if produced2.fetch_add(1, Relaxed) == 0 {
                        match parse_sps_profile(&data) {
                            Some((p, c, l)) => eprintln!(
                                "[encoder] primeiro AU: perfil H.264 {p} (constraints {c:#04x}, nível {l}){}",
                                if is_high_profile(p, c) {
                                    ""
                                } else if is_constrained_baseline(p, c) {
                                    " — ainda Constrained Baseline"
                                } else {
                                    " — NÃO é High"
                                }
                            ),
                            None => eprintln!("[encoder] primeiro AU sem SPS"),
                        }
                    }
                    if let Ok(mut g) = idr2.lock() {
                        // Only a real IDR slice restarts the gate clock, not
                        // the generic DELTA_UNIT-derived flag.
                        g.note_emitted(idr_t0.elapsed().as_millis() as u64, has_idr(&data));
                    }
                    emit(
                        &out,
                        EncodedFrame {
                            data,
                            capture_time,
                            keyframe,
                            encode_ms: t_in.elapsed().as_secs_f32() * 1000.0,
                            layer,
                            producer: 0,
                        },
                    );
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let this = Self {
            pipeline,
            src,
            enc,
            sink,
            map,
            produced,
            caps: None,
            first_ct: None,
            last_pts: 0,
            pushed: 0,
            first_push: None,
            fps: cfg.fps.max(1),
        };
        // On any error below `this` is dropped, which sets the pipeline to Null.
        this.pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| anyhow!("{element} não entrou em PLAYING: {e}"))?;
        let (res, _, _) = this.pipeline.state(gst::ClockTime::from_seconds(3));
        res.map_err(|e| anyhow!("{element} falhou ao iniciar: {e}"))?;
        Ok(this)
    }

    fn poll_error(&self) -> Option<String> {
        let bus = self.pipeline.bus()?;
        let msg = bus.pop_filtered(&[gst::MessageType::Error])?;
        match msg.view() {
            gst::MessageView::Error(e) => Some(format!(
                "{} ({})",
                e.error(),
                e.debug().map(|d| d.to_string()).unwrap_or_default()
            )),
            _ => None,
        }
    }

    /// No output after a few frames and a few seconds: the VA device is not really working.
    fn stalled(&self) -> bool {
        self.produced.load(Relaxed) == 0
            && self.pushed >= 30
            && self
                .first_push
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(3))
    }

    fn set_bitrate(&self, bps: u32) {
        // `bitrate` is a guint in kbps and mutable in PLAYING on both va encoders.
        if self.enc.find_property("bitrate").is_some() {
            self.enc.set_property("bitrate", (bps / 1000).max(1));
        }
        // Keep the VBV at two frames of the NEW rate. Upstream current
        // `vah264enc` declares `cpb-size` with `GST_PARAM_MUTABLE_PLAYING`
        // and its setter requests a reconfigure, so a PLAYING-time write is
        // taken on the next reconfigure with no pipeline recreate. Older
        // variants may lack the flag; check it at runtime and skip the write
        // there, leaving the initial two-frame sizing in effect (looser at
        // a lower rate, tighter at a higher one).
        if property_mutable_in_playing(&self.enc, "cpb-size") {
            self.enc.set_property(
                "cpb-size",
                va_vbv_buffer_kbit((bps / 1000).max(1), self.fps),
            );
        }
    }

    fn force_keyframe(&self) {
        let ev = gst_video::DownstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        if let Some(pad) = self.enc.static_pad("sink") {
            let _ = pad.send_event(ev);
        }
    }

    fn push(&mut self, frame: &Frame, ct: i64, cfg: &EncoderConfig) -> Result<()> {
        let fps = cfg.fps.max(1);
        if self
            .caps
            .as_ref()
            .is_none_or(|c| !c.is_strictly_equal(&frame.caps))
        {
            let mut caps = frame.caps.copy();
            caps.make_mut()
                .set("framerate", gst::Fraction::new(fps as i32, 1));
            self.src.set_caps(Some(&caps));
            self.caps = Some(frame.caps.clone());
        }
        let first = *self.first_ct.get_or_insert(ct);
        let raw = (ct - first).max(0) as u64 * 100;
        let pts = if self.pushed > 0 && raw <= self.last_pts {
            self.last_pts + 1
        } else {
            raw
        };
        // Shallow copy: shares the (possibly VA/DMA-BUF) memory, only the metadata is ours.
        let mut buffer = frame.buffer.copy();
        {
            let b = buffer
                .get_mut()
                .ok_or_else(|| anyhow!("buffer não gravável"))?;
            b.set_pts(gst::ClockTime::from_nseconds(pts));
            b.set_duration(gst::ClockTime::from_nseconds(1_000_000_000 / fps as u64));
        }
        self.last_pts = pts;
        self.pushed += 1;
        let now = Instant::now();
        self.first_push.get_or_insert(now);
        if let Ok(mut m) = self.map.lock() {
            m.push(pts, ct, now);
        }
        self.src
            .push_buffer(buffer)
            .map_err(|e| anyhow!("push_buffer: {e:?}"))?;
        Ok(())
    }
}

impl Drop for VaEngine {
    fn drop(&mut self) {
        self.sink
            .set_callbacks(gst_app::AppSinkCallbacks::builder().build());
        let _ = self.pipeline.set_state(gst::State::Null);
        // Bounded wait: never hang the encoder thread on a wedged driver.
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
        if let Ok(mut m) = self.map.lock() {
            m.clear();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// OpenH264 (software) engine
// ---------------------------------------------------------------------------------------------

struct SoftEngine {
    enc: Option<OhEncoder>,
    bitrate: u32,
    fps: u32,
    /// Output size this engine encodes at: frames arriving larger (the
    /// capture-sized input of a scaled-down layer) are scaled into it
    /// during the NV12 -> I420 conversion.
    w: usize,
    h: usize,
    layer: Layer,
    i420: I420,
    key_pending: bool,
}

impl SoftEngine {
    fn new(cfg: &EncoderConfig) -> Self {
        Self {
            enc: None,
            bitrate: cfg.bitrate,
            fps: cfg.fps.max(1),
            w: cfg.width as usize,
            h: cfg.height as usize,
            layer: cfg.layer,
            i420: I420::default(),
            key_pending: false,
        }
    }

    /// Screen-content encoder requesting `Profile::High` (no B-frames),
    /// asserted from the emitted SPS by the tests below; the AU is sent
    /// as encoded (never rewritten) and the sender derives its PT from
    /// those SPS bytes. The bundled OpenH264 API exposes target and
    /// maximum bitrate, but no configurable VBV depth (the spec
    /// exception for this fallback); it uses rate control and frame
    /// skipping. The level stays automatic (the library picks the
    /// smallest level the mode requires, 4.2 at 1080p60 -- verified by
    /// `openh264_1080p60_sps_is_constrained_high_4_2`).
    /// `intra_frame_period` stays 0
    /// ("auto" = only the first IDR), so further IDRs happen on demand only. Frame skipping must
    /// stay on: OpenH264 cannot enforce the target bitrate without it (a skipped frame yields no
    /// access unit, which only happens when the rate budget is exceeded, e.g. right after an IDR).
    fn make(&self) -> Result<OhEncoder> {
        let cfg = OhConfig::new()
            .bitrate(BitRate::from_bps(self.bitrate))
            .max_frame_rate(FrameRate::from_hz(self.fps as f32))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .profile(Profile::High)
            .skip_frames(true)
            .adaptive_quantization(false)
            .background_detection(false)
            .intra_frame_period(IntraFramePeriod::auto());
        OhEncoder::with_api_config(OpenH264API::from_source(), cfg)
            .map_err(|e| anyhow!("OpenH264 indisponível: {e}"))
    }

    fn force_keyframe(&mut self) {
        match &mut self.enc {
            Some(e) => e.force_intra_frame(),
            None => self.key_pending = true,
        }
    }

    /// Changes the target rate in place (`ENCODER_OPTION_BITRATE` + `MAX_BITRATE`, no IDR).
    /// Returns false when the library refused and the encoder had to be recreated (which
    /// restarts the stream with an IDR, so the caller throttles such changes).
    fn set_bitrate(&mut self, bps: u32) -> bool {
        self.bitrate = bps;
        let Some(enc) = &mut self.enc else {
            return true;
        };
        let mut info = openh264_sys2::SBitrateInfo {
            iLayer: openh264_sys2::SPATIAL_LAYER_ALL,
            iBitrate: bps.min(i32::MAX as u32) as i32,
        };
        let p = (&raw mut info).cast::<c_void>();
        // SAFETY: the encoder is initialised (it has encoded a frame) and `info` is the
        // `SBitrateInfo` these two options expect; it outlives both calls.
        let ok = unsafe {
            let api = enc.raw_api();
            api.set_option(openh264_sys2::ENCODER_OPTION_MAX_BITRATE, p) == 0
                && api.set_option(openh264_sys2::ENCODER_OPTION_BITRATE, p) == 0
        };
        if !ok {
            self.enc = None;
            self.key_pending = true;
        }
        ok
    }

    fn encode(&mut self, frame: &Frame, ct: i64) -> Result<Option<EncodedFrame>> {
        let t0 = Instant::now();
        {
            let vf = gst_video::VideoFrameRef::from_buffer_ref_readable(
                frame.buffer.as_ref(),
                &frame.info,
            )
            .map_err(|e| anyhow!("frame não legível pela CPU: {e}"))?;
            let strides = vf.plane_stride();
            let (ys, uvs) = (
                usize::try_from(strides[0]).unwrap_or(0),
                usize::try_from(strides[1]).unwrap_or(0),
            );
            let y = vf.plane_data(0).map_err(|e| anyhow!("plano Y: {e}"))?;
            let uv = vf.plane_data(1).map_err(|e| anyhow!("plano UV: {e}"))?;
            let (fw, fh) = (frame.info.width() as usize, frame.info.height() as usize);
            let ok = if (fw, fh) == (self.w, self.h) {
                nv12_to_i420(fw, fh, y, ys, uv, uvs, &mut self.i420)
            } else {
                nv12_to_i420_scaled(fw, fh, y, ys, uv, uvs, self.w, self.h, &mut self.i420)
            };
            if !ok {
                bail!(
                    "frame NV12 inválido para {}x{} (veio {fw}x{fh})",
                    self.w,
                    self.h
                );
            }
        }
        if self.enc.is_none() {
            self.enc = Some(self.make()?);
            // A fresh encoder starts with an IDR anyway.
            self.key_pending = false;
        }
        let enc = self.enc.as_mut().ok_or_else(|| anyhow!("sem encoder"))?;
        if std::mem::take(&mut self.key_pending) {
            enc.force_intra_frame();
        }
        let bs = enc
            .encode(&self.i420)
            .map_err(|e| anyhow!("falha ao codificar: {e}"))?;
        let ft = bs.frame_type();
        if matches!(ft, FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }
        let data = bs.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(EncodedFrame {
            data: Arc::from(data),
            capture_time: ct,
            keyframe: matches!(ft, FrameType::IDR),
            encode_ms: t0.elapsed().as_secs_f32() * 1000.0,
            layer: self.layer,
            producer: 0,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::Decoder;
    use crate::media::h264::{
        is_constrained_high, is_constrained_high_4_2, is_high_profile, parse_sps_profile,
    };
    use crate::platform::clock::now_100ns;
    use std::sync::mpsc;

    const W: u32 = 320;
    const H: u32 = 180;
    const STEP: i64 = 166_667;
    const BASE: i64 = 9_000_000_000_000;

    fn cfg(w: u32, h: u32, bitrate: u32) -> EncoderConfig {
        EncoderConfig {
            width: w,
            height: h,
            fps: 60,
            bitrate,
            layer: Layer::High,
        }
    }

    /// Synthetic NV12 frame in system memory: moving gradient so P frames are not empty.
    fn synth(w: u32, h: u32, i: u32) -> Frame {
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, w, h)
            .fps(gst::Fraction::new(60, 1))
            .build()
            .expect("video info");
        let mut data = vec![0u8; info.size()];
        let ysz = (w * h) as usize;
        // Static textured background plus a small moving square: P frames stay small and the
        // encoder's scene-change detection does not turn every frame into an IDR.
        for (k, px) in data[..ysz].iter_mut().enumerate() {
            let (x, y) = (k as u32 % w, k as u32 / w);
            let bg = (x.wrapping_mul(3) ^ y.wrapping_mul(5)) as u8 / 4 + 40;
            let sx = (i * 7) % (w - 32);
            *px = if x >= sx && x < sx + 32 && (40..72).contains(&y) {
                235
            } else {
                bg
            };
        }
        for px in data[ysz..].iter_mut() {
            *px = 128;
        }
        Frame::system(gst::Buffer::from_mut_slice(data), info).expect("frame")
    }

    fn start_soft(w: u32, h: u32, bitrate: u32) -> (Encoder, mpsc::Receiver<EncodedFrame>) {
        gst_init().expect("gst init");
        let (tx, rx) = mpsc::channel();
        let enc = Encoder::start_with(Override::Software, cfg(w, h, bitrate), move |f| {
            let _ = tx.send(f);
        })
        .expect("start");
        (enc, rx)
    }

    fn next(rx: &mpsc::Receiver<EncodedFrame>) -> EncodedFrame {
        rx.recv_timeout(Duration::from_secs(10)).expect("output")
    }

    #[test]
    fn openh264_roundtrip_through_our_decoder() {
        let (enc, rx) = start_soft(W, H, 8_000_000);
        assert_eq!(enc.backend(), Backend::OpenH264);
        assert_eq!(enc.name, "OpenH264 (software)");
        let mut dec =
            Decoder::with_override(crate::media::vdec::DecOverride::OpenH264).expect("decoder");
        let mut decoded = 0;
        let mut keys = 0;
        for i in 0..10u32 {
            let ct = BASE + i as i64 * STEP;
            enc.push(synth(W, H, i), ct);
            let f = next(&rx);
            // Clock domain: output carries exactly the capture time we pushed.
            assert_eq!(f.capture_time, ct);
            assert_eq!(f.layer, Layer::High);
            if i == 0 {
                assert!(f.keyframe, "first frame must be an IDR");
                let (p, c, l) = parse_sps_profile(&f.data).expect("SPS in first AU");
                assert_eq!(p, 100, "High profile_idc");
                assert!(
                    is_constrained_high(p, c),
                    "OpenH264 SPS constraints {c:#04x} level {l}: esperado Constrained High (0x0c)"
                );
                eprintln!(
                    "openh264 SPS constraints {c:#04x} level {l} high={}",
                    is_high_profile(p, c)
                );
            }
            keys += f.keyframe as u32;
            dec.decode(&f.data, |pic| {
                assert_eq!((pic.w, pic.h), (W, H));
                decoded += 1;
            })
            .expect("decode");
        }
        assert!(keys >= 1);
        assert_eq!(decoded, 10);
        assert_eq!(enc.dropped.load(Relaxed), 0);
    }

    /// Baixa de software alimentada com quadros da captura em tamanho maior:
    /// o SoftEngine escala NV12->I420 para o tamanho da camada e o AU sai
    /// 640x360 com a camada Low carimbada e o capture_time intacto.
    #[test]
    fn openh264_scales_capture_frames_down_to_low_layer() {
        gst_init().expect("gst init");
        let (tx, rx) = mpsc::channel();
        let low_cfg = EncoderConfig {
            width: 640,
            height: 360,
            fps: 30,
            bitrate: 1_500_000,
            layer: Layer::Low,
        };
        let enc = Encoder::start_with(Override::Software, low_cfg, move |f| {
            let _ = tx.send(f);
        })
        .expect("start low");
        assert_eq!(enc.backend(), Backend::OpenH264);
        let mut dec =
            Decoder::with_override(crate::media::vdec::DecOverride::OpenH264).expect("decoder");
        for i in 0..6u32 {
            let ct = BASE + i as i64 * STEP;
            enc.push(synth(1280, 720, i), ct);
            let f = next(&rx);
            assert_eq!(f.capture_time, ct);
            assert_eq!(f.layer, Layer::Low);
            let mut pics = 0;
            dec.decode(&f.data, |pic| {
                pics += 1;
                assert_eq!((pic.w, pic.h), (640, 360), "baixa sai no tamanho dela");
            })
            .expect("decode");
            assert_eq!(pics, 1);
        }
    }

    /// 1.1 ponta a ponta no nível do encoder: a MESMA captura (mesmos
    /// frames, mesmos capture_time) alimenta dois encoders independentes
    /// -- alta 640x360@60 e baixa 320x180@30 com cadência dizimando -- e
    /// cada saída carrega sua camada, o timestamp comum e o seu tamanho.
    /// (O OpenH264 real faz os dois papéis aqui: backend sintético/forçado,
    /// sem VA; a escala 640->320 é a mesma que o pipeline faz na baixa.)
    #[test]
    fn two_layers_from_same_capture_keep_clock_and_cadence() {
        use crate::media::pipeline::Cadence;
        gst_init().expect("gst init");
        let (tx_h, rx_h) = mpsc::channel();
        let (tx_l, rx_l) = mpsc::channel();
        let hi = Encoder::start_with(Override::Software, cfg(640, 360, 4_000_000), move |f| {
            let _ = tx_h.send(f);
        })
        .expect("start high");
        let lo_cfg = EncoderConfig {
            width: 320,
            height: 180,
            fps: 30,
            // Preset rate of the low layer: high enough that OpenH264's
            // frame skipping never eats an AU this test waits for.
            bitrate: 2_500_000,
            layer: Layer::Low,
        };
        let lo = Encoder::start_with(Override::Software, lo_cfg, move |f| {
            let _ = tx_l.send(f);
        })
        .expect("start low");

        let mut cadence = Cadence::new(30);
        let mut hi_ts: Vec<i64> = Vec::new();
        let mut lo_ts: Vec<i64> = Vec::new();
        let mut dec_hi = Decoder::with_override(crate::media::vdec::DecOverride::OpenH264)
            .expect("decoder high");
        let mut dec_lo =
            Decoder::with_override(crate::media::vdec::DecOverride::OpenH264).expect("decoder low");
        for i in 0..60u32 {
            let ct = BASE + i as i64 * STEP;
            let frame = synth(640, 360, i);
            hi.push(frame.clone(), ct);
            let hf = next(&rx_h);
            assert_eq!(hf.layer, Layer::High);
            assert_eq!(hf.capture_time, ct);
            hi_ts.push(ct);
            if i == 0 {
                let mut pics = 0;
                dec_hi
                    .decode(&hf.data, |pic| {
                        pics += 1;
                        assert_eq!((pic.w, pic.h), (640, 360));
                    })
                    .expect("decode high");
                assert_eq!(pics, 1);
            }
            if cadence.accept(ct) {
                lo.push(frame, ct);
                let lf = next(&rx_l);
                assert_eq!(lf.layer, Layer::Low);
                // Mesmo relógio: o AU da baixa nasce do mesmo quadro da alta.
                assert_eq!(lf.capture_time, ct);
                lo_ts.push(ct);
                if lo_ts.len() == 1 {
                    assert!(lf.keyframe);
                    let mut pics = 0;
                    dec_lo
                        .decode(&lf.data, |pic| {
                            pics += 1;
                            assert_eq!((pic.w, pic.h), (320, 180));
                        })
                        .expect("decode low");
                    assert_eq!(pics, 1);
                }
            }
        }
        assert_eq!(hi_ts.len(), 60);
        assert!(
            (28..31).contains(&lo_ts.len()),
            "baixa a ~30 fps de 60: {}",
            lo_ts.len()
        );
        assert!(
            lo_ts.iter().all(|t| hi_ts.contains(t)),
            "timestamps da baixa ⊆ alta"
        );
        assert!(lo_ts.windows(2).all(|w| w[1] > w[0]));
    }

    /// O caminho real do fallback OpenH264 não tem knob de nível: a biblioteca
    /// escolhe o menor nível que o modo exige. A 1080p60 isso é o 4.2 -- o SPS
    /// emitido pelo caminho de produção (SoftEngine) tem que dizer isso.
    #[test]
    fn openh264_1080p60_sps_is_constrained_high_4_2() {
        let (enc, rx) = start_soft(1920, 1080, 9_000_000);
        assert_eq!(enc.backend(), Backend::OpenH264);
        enc.push(synth(1920, 1080, 0), BASE);
        let f = next(&rx);
        assert!(f.keyframe, "first frame must be an IDR");
        let (p, c, l) = parse_sps_profile(&f.data).expect("SPS in first AU");
        assert_eq!(p, 100, "High profile_idc");
        assert!(is_high_profile(p, c));
        assert_eq!(l, 42, "level_idc 4.2 at 1080p60 (constraints {c:#04x})");
        assert!(
            is_constrained_high_4_2(p, c, l),
            "OpenH264 SPS não é Constrained High 4.2 (constraints {c:#04x})"
        );
    }

    #[test]
    fn force_keyframe_arrives_within_two_frames() {
        // 2.1: teto de 1 IDR/s em tempo real. O pedido no quadro 6 (poucos ms
        // após o IDR inicial) fica coalescido no portão e sai quando a janela
        // de 1 s abre; seguimos alimentando quadros, com pausas curtas para o
        // relógio andar, até o IDR chegar. Sem o portão ele viria no quadro 6/7.
        let (enc, rx) = start_soft(W, H, 8_000_000);
        let mut keys = Vec::new();
        let mut forced = false;
        for i in 0..12u32 {
            if i == 6 {
                enc.force_keyframe();
            }
            enc.push(synth(W, H, i), BASE + i as i64 * STEP);
            let k = next(&rx).keyframe;
            forced |= i >= 6 && k;
            keys.push(k);
        }
        assert!(keys[0]);
        assert!(!keys[1..6].iter().any(|k| *k), "unexpected IDR: {keys:?}");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut i = 12u32;
        while !forced && Instant::now() < deadline {
            enc.push(synth(W, H, i), BASE + i as i64 * STEP);
            forced |= next(&rx).keyframe;
            i += 1;
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(forced, "no IDR within ~1 s of the request: {keys:?}");
    }

    #[test]
    fn set_bitrate_in_place_keeps_stream_decodable_without_idr() {
        let (enc, rx) = start_soft(W, H, 4_000_000);
        let mut dec =
            Decoder::with_override(crate::media::vdec::DecOverride::OpenH264).expect("decoder");
        let mut keys = Vec::new();
        for i in 0..10u32 {
            if i == 4 {
                enc.set_bitrate(1_000_000);
            }
            enc.push(synth(W, H, i), BASE + i as i64 * STEP);
            let f = next(&rx);
            keys.push(f.keyframe);
            dec.decode(&f.data, |_| {}).expect("decode");
        }
        assert!(
            !keys[1..].iter().any(|k| *k),
            "bitrate change emitted IDR: {keys:?}"
        );
    }

    #[test]
    fn queue_cap_counts_drops() {
        let (enc, rx) = start_soft(1280, 720, 4_000_000);
        let frame = synth(1280, 720, 0);
        for i in 0..50u32 {
            enc.push(frame.clone(), BASE + i as i64 * STEP);
        }
        assert!(
            enc.dropped.load(Relaxed) >= 40,
            "dropped = {}",
            enc.dropped.load(Relaxed)
        );
        // Whatever was accepted still comes out; drop must not hang.
        let _ = next(&rx);
        drop(enc);
    }

    #[test]
    fn probe_backend_is_consistent_with_override() {
        // Whatever the machine has, a probe never panics and names a coherent backend.
        let b = probe_backend();
        assert!(b.display_name().contains("H.264") || b == Backend::OpenH264);
    }

    /// Transição em runtime (sem GPU): adotar o fallback publica a forma
    /// baixa capada (≤720p30) antes de levantar `soft` — nunca um
    /// OpenH264 na config alta. A taxa INICIAL do substituto é a atual
    /// clampada ao espaço de software; o TETO nominal (`max_bitrate`,
    /// clamp de `set_bitrate`, e `nominal_bitrate` do snapshot) é o
    /// cap de software da config original, independente da atual:
    /// uma atual de 1 Mbps NÃO congela o teto em 1 Mbps (a recuperação
    /// até 2,5 Mbps continua possível pela regra existente).
    #[test]
    fn adopt_software_fallback_caps_shape_and_ceiling() {
        gst_init().expect("gst init");
        let hi = cfg(1920, 1080, 9_000_000);
        let effective = Arc::new(Mutex::new(LayerInfo::from(LayerSpec::new(Layer::High, hi))));
        let max_bitrate = Arc::new(AtomicU32::new(9_000_000));
        let soft = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = channel::<Msg>();
        let out: Output = Arc::new(Mutex::new(
            Box::new(|_| {}) as Box<dyn FnMut(EncodedFrame) + Send>
        ));
        let worker = Worker {
            cfg: hi,
            rx,
            queued: Arc::new(AtomicUsize::new(0)),
            pending: Arc::new(Mutex::new(Pending::default())),
            has_pending: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            soft: soft.clone(),
            effective: effective.clone(),
            max_bitrate: max_bitrate.clone(),
            out,
            idr: Arc::new(Mutex::new(IdrGate::new())),
            idr_t0: Instant::now(),
        };
        let mut gate = BitrateGate::new(BITRATE_GATE_MS);
        let (fb, ceiling) = worker.adopt_software_fallback(9_000_000, &mut gate);
        assert_eq!((fb.width, fb.height, fb.fps), (1280, 720, 30));
        assert_eq!(fb.bitrate, 2_500_000);
        assert_eq!(ceiling, 2_500_000);
        assert_eq!(fb.layer, Layer::Low);
        assert!(soft.load(Acquire));
        assert_eq!(max_bitrate.load(Relaxed), 2_500_000, "teto acompanhou");
        let eff = effective.lock().unwrap();
        assert_eq!(eff.layer, Layer::Low);
        assert_eq!((eff.width, eff.height, eff.fps), (1280, 720, 30));
        assert_eq!(
            (eff.bitrate, eff.nominal_bitrate),
            (2_500_000, 2_500_000),
            "snapshot único: inicial e teto no mesmo tick/produtor"
        );
        drop(eff);
        // Taxa atual ABAIXO do teto: preservada como inicial (nunca
        // ampliada), mas o teto nominal NÃO desce com ela -- um pedido
        // futuro de recuperação clampado ao teto segue até 2,5 Mbps.
        let (fb, ceiling) = worker.adopt_software_fallback(1_000_000, &mut gate);
        assert_eq!(fb.bitrate, 1_000_000, "inicial real clampada");
        assert_eq!(ceiling, 2_500_000, "teto nominal independente");
        assert_eq!(
            max_bitrate.load(Relaxed),
            2_500_000,
            "max_bitrate não congela na inicial: recuperação possível"
        );
        assert_eq!(
            2_500_000u32.min(max_bitrate.load(Relaxed).max(1)),
            2_500_000,
            "o clamp de set_bitrate admite a subida até o teto"
        );
        let eff = effective.lock().unwrap();
        assert_eq!(
            (eff.bitrate, eff.nominal_bitrate),
            (1_000_000, 2_500_000),
            "snapshot separa inicial aplicada do teto nominal"
        );
    }

    /// Fixture sintético (sem GPU/GStreamer) da transição VA -> OpenH264:
    /// um `Worker` parado (a thread nunca roda) e um `Encoder` manuais
    /// partilhando mailbox/teto/snapshot, para exercitar os produtores
    /// reais (`set_bitrate`/`force_keyframe` do `Encoder`) e o dreno real
    /// (`Worker::drain_pending`) sem pipeline VA. É o teste de TRANSIÇÃO
    /// dos dois sítios de fallback (`poll_error` e `stalled` chamam o
    /// mesmo `adopt_software_fallback` com o gate); não é o Arch sintético
    /// (software puro do dia a dia) nem a GPU física (`va_smoke`, ignorado).
    struct FallbackFixture {
        worker: Worker,
        enc: Arc<Encoder>,
        pending: Arc<Mutex<Pending>>,
        has_pending: Arc<AtomicBool>,
        max_bitrate: Arc<AtomicU32>,
        effective: Arc<Mutex<LayerInfo>>,
        soft: Arc<AtomicBool>,
        idr: Arc<Mutex<IdrGate>>,
    }

    fn fallback_fixture() -> FallbackFixture {
        let hi = cfg(1920, 1080, 9_000_000);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let has_pending = Arc::new(AtomicBool::new(false));
        let effective = Arc::new(Mutex::new(LayerInfo::from(LayerSpec::new(Layer::High, hi))));
        let max_bitrate = Arc::new(AtomicU32::new(9_000_000));
        let soft = Arc::new(AtomicBool::new(false));
        let idr = Arc::new(Mutex::new(IdrGate::new()));
        let (_tx, rx) = channel::<Msg>();
        let out: Output = Arc::new(Mutex::new(
            Box::new(|_| {}) as Box<dyn FnMut(EncodedFrame) + Send>
        ));
        let worker = Worker {
            cfg: hi,
            rx,
            queued: Arc::new(AtomicUsize::new(0)),
            pending: pending.clone(),
            has_pending: has_pending.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            soft: soft.clone(),
            effective: effective.clone(),
            max_bitrate: max_bitrate.clone(),
            out,
            idr: idr.clone(),
            idr_t0: Instant::now(),
        };
        let enc = Arc::new(Encoder {
            tx: None,
            queued: Arc::new(AtomicUsize::new(0)),
            pending: pending.clone(),
            has_pending: has_pending.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            backend: Backend::VaApi {
                element: "vah264enc",
            },
            max_bitrate: max_bitrate.clone(),
            effective: effective.clone(),
            soft: soft.clone(),
            name: "VA-API H.264 (vah264enc)".into(),
            dropped: Default::default(),
        });
        FallbackFixture {
            worker,
            enc,
            pending,
            has_pending,
            max_bitrate,
            effective,
            soft,
            idr,
        }
    }

    impl FallbackFixture {
        /// (bitrate, keyframe, has_pending) ainda na mailbox.
        fn mailbox(&self) -> (Option<u32>, bool, bool) {
            let p = self.pending.lock().unwrap();
            (p.bitrate, p.keyframe, self.has_pending.load(Acquire))
        }

        /// Gate VA de 2 s com `applied` já aplicado em t=0, pelo caminho
        /// real: produtor -> mailbox -> dreno -> poll.
        fn va_gate_with_applied(&self, applied: u32) -> BitrateGate {
            let mut gate = BitrateGate::new(BITRATE_GATE_MS);
            self.enc.set_bitrate(applied);
            self.worker.drain_pending(&mut gate);
            assert_eq!(gate.poll(0, false), Some(applied));
            gate
        }

        /// Põe `bps` na mailbox, drena para o gate e confirma que a
        /// janela VA de 2 s ainda o retém em t=100 ms.
        fn queue_retained(&self, gate: &mut BitrateGate, bps: u32) {
            self.enc.set_bitrate(bps);
            self.worker.drain_pending(gate);
            assert_eq!(gate.poll(100, false), None, "janela VA retém");
        }

        fn effective_rates(&self) -> (u32, u32) {
            let eff = self.effective.lock().unwrap();
            (eff.bitrate, eff.nominal_bitrate)
        }
    }

    /// Reprodução do parecer: 1400 aplicada, 2500 pendente sob a janela
    /// VA de 2 s, fallback para 1400 — o próximo tick não pode aplicar
    /// a 2500 obsoleta (com `set_interval(0)` ela sairia já). Nem a
    /// cópia ainda só na mailbox pode reaparecer. `cur_bps` inicial,
    /// `effective` e a taxa real (o `SoftEngine` nasce em `fb.bitrate`
    /// nos dois sítios) ficam todos em 1400.
    #[test]
    fn fallback_no_stale_pending_next_tick_1400_applied() {
        let f = fallback_fixture();
        let mut gate = f.va_gate_with_applied(1_400_000);
        f.queue_retained(&mut gate, 2_500_000);
        f.enc.set_bitrate(2_500_000);
        assert_eq!(f.mailbox(), (Some(2_500_000), false, true));

        let (fb, ceiling) = f.worker.adopt_software_fallback(1_400_000, &mut gate);

        assert_eq!(fb.bitrate, 1_400_000, "inicial do fallback");
        assert_eq!(ceiling, 2_500_000, "teto nominal");
        assert_eq!(f.effective_rates(), (1_400_000, 2_500_000));
        assert_eq!(f.max_bitrate.load(Relaxed), 2_500_000);
        assert!(f.soft.load(Acquire));
        assert_eq!(
            f.mailbox(),
            (None, false, false),
            "mailbox da geração VA descartada"
        );

        f.worker.drain_pending(&mut gate);
        assert_eq!(gate.poll(100, false), None, "próximo tick quieto");
        assert_eq!(gate.poll(10_000, false), None, "nem tarde");
    }

    /// Caso inverso: 2500 aplicada, 1400 pendente — o fallback para
    /// 2500 (inicial == teto aqui) e a 1400 obsoleta não pode arrastar
    /// o encoder para baixo. Um pedido válido DEPOIS da publicação,
    /// esse sim, aplica já (sem a janela VA antiga).
    #[test]
    fn fallback_discards_inverse_pending_then_applies_fresh_request() {
        let f = fallback_fixture();
        let mut gate = f.va_gate_with_applied(2_500_000);
        f.queue_retained(&mut gate, 1_400_000);
        f.enc.set_bitrate(1_400_000);

        let (fb, ceiling) = f.worker.adopt_software_fallback(2_500_000, &mut gate);
        assert_eq!((fb.bitrate, ceiling), (2_500_000, 2_500_000));
        assert_eq!(f.effective_rates(), (2_500_000, 2_500_000));

        f.worker.drain_pending(&mut gate);
        assert_eq!(gate.poll(100, false), None, "1400 obsoleta não aplica");
        assert_eq!(gate.poll(10_000, false), None);

        f.enc.set_bitrate(1_400_000);
        f.worker.drain_pending(&mut gate);
        assert_eq!(gate.poll(200, false), Some(1_400_000));
    }

    /// Recuperação até o teto nominal: um pedido posterior acima do
    /// teto é clampado pelo produtor (`max_bitrate`) ao teto de
    /// software e aplica — a inicial menor (1400) não congela a taxa.
    #[test]
    fn fallback_fresh_request_climbs_to_nominal_ceiling() {
        let f = fallback_fixture();
        let mut gate = f.va_gate_with_applied(1_400_000);
        let (fb, ceiling) = f.worker.adopt_software_fallback(1_400_000, &mut gate);
        assert_eq!((fb.bitrate, ceiling), (1_400_000, 2_500_000));

        f.enc.set_bitrate(9_000_000);
        assert_eq!(
            f.mailbox(),
            (Some(2_500_000), false, true),
            "produtor clampado ao teto"
        );
        f.worker.drain_pending(&mut gate);
        let applied = gate.poll(100, false).expect("pedido posterior aplica");
        assert_eq!(applied, ceiling);
    }

    /// Ordem concorrente/publicação (determinística): produtor noutra
    /// thread DEPOIS da publicação escreve na mailbox partilhada e o
    /// pedido não se perde. (Antes da publicação, ver a mailbox
    /// descartada nos testes acima: a linearização é a aquisição do
    /// lock da mailbox, que o corte mantém durante a publicação.)
    #[test]
    fn fallback_keeps_request_from_thread_after_publication() {
        let f = fallback_fixture();
        let mut gate = f.va_gate_with_applied(1_400_000);
        f.queue_retained(&mut gate, 2_500_000);
        let _ = f.worker.adopt_software_fallback(1_400_000, &mut gate);

        let enc = f.enc.clone();
        let producer = std::thread::spawn(move || enc.set_bitrate(2_500_000));
        producer.join().expect("produtor");

        f.worker.drain_pending(&mut gate);
        assert_eq!(gate.poll(100, false), Some(2_500_000));
    }

    /// IDR: o pedido pré-fallback na mailbox é dobrado no IDR
    /// incondicional do fallback (aprovado uma vez, sem ressuscitar no
    /// dreno seguinte); um `force_keyframe` posterior à publicação
    /// chega ao `IdrGate` pela mailbox e não se perde.
    #[test]
    fn fallback_folds_pending_keyframe_and_keeps_later_ones() {
        let f = fallback_fixture();
        let mut gate = f.va_gate_with_applied(1_400_000);
        f.queue_retained(&mut gate, 2_500_000);
        f.enc.force_keyframe();
        assert_eq!(f.mailbox(), (None, true, true));

        let _ = f.worker.adopt_software_fallback(1_400_000, &mut gate);

        assert_eq!(f.mailbox(), (None, false, false));
        {
            let mut idr = f.idr.lock().unwrap();
            assert!(idr.poll(0), "IDR do fallback/pedido dobrado");
            idr.note_emitted(0, true);
        }
        f.worker.drain_pending(&mut gate);
        {
            let mut idr = f.idr.lock().unwrap();
            assert!(!idr.poll(100), "sem segundo IDR");
        }

        f.enc.force_keyframe();
        f.worker.drain_pending(&mut gate);
        let mut idr = f.idr.lock().unwrap();
        assert!(!idr.poll(500), "coalescido na janela de 1 s");
        assert!(idr.poll(1_000), "pedido posterior não perdido");
    }

    /// Recusa de VA no startup depois do probe (determinística sem VA:
    /// Vaapi forçado sem elementos cai para OpenH264) — o encoder sai
    /// como baixa de software capada, nunca como alta em software.
    /// Com VA presente o backend é VA e o teste pula (va_smoke cobre).
    #[test]
    fn vaapi_without_va_caps_to_software_low_instead_of_high() {
        gst_init().expect("gst init");
        let (tx, rx) = mpsc::channel();
        let enc = Encoder::start_with(
            Override::Vaapi,
            EncoderConfig {
                width: 640,
                height: 360,
                fps: 60,
                bitrate: 9_000_000,
                layer: Layer::High,
            },
            move |f| {
                let _ = tx.send(f);
            },
        )
        .expect("start");
        if enc.backend() != Backend::OpenH264 {
            eprintln!("VA presente: caminho VA coberto pelos va_smoke");
            return;
        }
        assert_eq!(enc.kind(), EncoderKind::Software);
        let info = enc.effective_info();
        assert_eq!(info.layer, Layer::Low);
        assert_eq!((info.width, info.height, info.fps), (640, 360, 30));
        assert_eq!(info.bitrate, 2_500_000);
        let mut dec =
            Decoder::with_override(crate::media::vdec::DecOverride::OpenH264).expect("decoder");
        for i in 0..4u32 {
            let ct = BASE + i as i64 * STEP;
            enc.push(synth(640, 360, i), ct);
            let f = next(&rx);
            assert_eq!(f.layer, Layer::Low);
            assert_eq!(f.capture_time, ct, "timestamp preservado");
            if i == 0 {
                assert!(f.keyframe, "primeiro AU é IDR");
            }
            let mut pics = 0;
            dec.decode(&f.data, |pic| {
                pics += 1;
                assert_eq!((pic.w, pic.h), (640, 360));
            })
            .expect("decode");
            assert_eq!(pics, 1);
        }
    }

    /// Live GPU test: the label follows the runtime fallback flag the worker raises.
    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_runtime_fallback_label() {
        gst_init().expect("gst init");
        let enc =
            Encoder::start_with(Override::Vaapi, cfg(W, H, 1_000_000), |_| {}).expect("start");
        assert!(matches!(enc.backend(), Backend::VaApi { .. }));
        assert!(enc.display_name().starts_with("VA-API H.264"));
        enc.soft.store(true, Release); // what the worker does when VA gives up
        assert_eq!(enc.backend(), Backend::OpenH264);
        assert_eq!(enc.display_name(), "OpenH264 (software)");
        assert!(enc.name.starts_with("VA-API"), "start-time name is kept");
    }

    #[test]
    fn rejects_odd_sizes() {
        gst_init().expect("gst init");
        assert!(Encoder::start_with(Override::Software, cfg(321, 180, 1_000_000), |_| {}).is_err());
    }

    /// Flag matrix for the PLAYING-time `cpb-size` write, no GPU needed:
    /// `PARAM_FLAG_CONTROLLABLE` alone must never be treated as mutable
    /// in PLAYING, while `PARAM_FLAG_MUTABLE_PLAYING` alone must be. The
    /// bits under test are the typed root constants
    /// `gst::PARAM_FLAG_CONTROLLABLE` / `gst::PARAM_FLAG_MUTABLE_PLAYING`
    /// of the pinned gstreamer 0.25 binding (source: the binding
    /// generated from the Gst GIR / `GST_PARAM_MUTABLE_PLAYING` in
    /// `gst/gstparam.h`), not a hand-computed `1 << 9` and not any
    /// `ParamFlags` bitflags type.
    #[test]
    fn mutable_in_playing_flags_depends_only_on_gst_mutable_playing() {
        let controllable_only = gst::PARAM_FLAG_CONTROLLABLE;
        assert!(
            !mutable_in_playing_flags(controllable_only),
            "CONTROLLABLE alone is not mutable in PLAYING"
        );
        assert!(!mutable_in_playing_flags(gst::glib::ParamFlags::empty()));
        let mutable_only = gst::PARAM_FLAG_MUTABLE_PLAYING;
        assert!(
            mutable_in_playing_flags(mutable_only),
            "MUTABLE_PLAYING alone allows the cpb-size update in PLAYING"
        );
        assert!(mutable_in_playing_flags(mutable_only | controllable_only));
    }

    #[test]
    fn pipeline_with_test_source_encodes_and_drops_cleanly() {
        use crate::capture::test_source::source;
        use crate::pipeline::{Preset, VideoPipeline};
        let (tx, rx) = mpsc::channel();
        let preset = Preset {
            height: 180,
            fps: 30,
            kbps: 500,
        };
        let pipe = VideoPipeline::start_inner(
            Arc::new(Gpu::new().expect("gpu")),
            &source(320, 180),
            preset,
            false,
            Some(Override::Software),
            move |f| {
                let _ = tx.send((f.keyframe, f.capture_time));
            },
        )
        .expect("pipeline");
        assert_eq!((pipe.out_w, pipe.out_h), (320, 180));
        let t_start = now_100ns();
        let (first_key, first_t) = rx.recv_timeout(Duration::from_secs(10)).expect("frame");
        assert!(first_key);
        assert!(
            first_t >= t_start - 50_000_000,
            "capture time in the clock domain"
        );
        for _ in 0..4 {
            rx.recv_timeout(Duration::from_secs(10)).expect("frame");
        }
        assert!(pipe.stats.captured.load(Relaxed) >= 5);
        drop(pipe);
    }

    /// Live GPU test: needs /dev/dri and gst-plugin-va. `just va-smoke`.
    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_encode_idr_bitrate() {
        use crate::capture::test_source::test_pattern;
        gst_init().expect("gst init");
        let (w, h, n) = (1280u32, 720u32, 90usize);
        let (tx, rx) = mpsc::channel::<EncodedFrame>();
        let enc = Arc::new(
            Encoder::start_with(Override::Vaapi, cfg(w, h, 4_000_000), move |f| {
                let _ = tx.send(f);
            })
            .expect("start"),
        );
        assert!(
            matches!(enc.backend(), Backend::VaApi { .. }),
            "backend is {:?}",
            enc.backend()
        );
        println!("encoder: {}", enc.name);
        let times = Arc::new(Mutex::new(Vec::<i64>::new()));
        let (enc2, times2) = (enc.clone(), times.clone());
        let cap = test_pattern(
            w,
            h,
            60,
            false,
            "snow",
            Box::new(move |frame, t| {
                let idx = {
                    let mut g = times2.lock().expect("times");
                    if g.len() >= n {
                        return;
                    }
                    g.push(t);
                    g.len() - 1
                };
                if idx == 30 {
                    enc2.force_keyframe();
                }
                if idx == 45 {
                    enc2.set_bitrate(1_000_000);
                }
                enc2.push(frame.clone(), t);
            }),
        )
        .expect("test pattern");
        let deadline = Instant::now() + Duration::from_secs(20);
        while times.lock().expect("times").len() < n && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(500));
        drop(cap);
        let ts = times.lock().expect("times").clone();
        let t_drop = Instant::now();
        let enc = Arc::try_unwrap(enc).ok().expect("sole owner");
        drop(enc);
        assert!(t_drop.elapsed() < Duration::from_secs(5), "slow drop");
        let outs: Vec<EncodedFrame> = rx.try_iter().collect();
        assert!(ts.len() >= n, "only {} frames captured", ts.len());
        println!("frame  size   key");
        let mut rows: Vec<(usize, usize, bool)> = Vec::new();
        for f in &outs {
            let idx = ts
                .iter()
                .position(|t| *t == f.capture_time)
                .expect("capture_time maps back to a pushed frame (clock domain)");
            rows.push((idx, f.data.len(), f.keyframe));
            println!(
                "{idx:5} {:6} {}",
                f.data.len(),
                if f.keyframe { "IDR" } else { "" }
            );
        }
        assert!(rows.len() >= 60, "only {} AUs", rows.len());
        let first = &outs[0];
        assert!(first.keyframe);
        let (p, c, l) = parse_sps_profile(&first.data).expect("SPS");
        assert_eq!(p, 100, "High profile_idc");
        assert!(is_high_profile(p, c), "constraint flags {c:#04x}");
        assert_eq!(l, 42, "caps fixam level 4.2 quando o modo cabe nele");
        // Pedido no quadro 30 (~0,5 s): o teto de 1 IDR/s adia para ~1 s (quadro ~60).
        let near = rows.iter().find(|r| r.2 && (59..=75).contains(&r.0));
        assert!(near.is_some(), "no IDR near 1 s gate opening: {rows:?}");
        // Bitrate drop.
        let mean = |lo: usize, hi: usize| {
            let v: Vec<usize> = rows
                .iter()
                .filter(|r| !r.2 && r.0 >= lo && r.0 < hi)
                .map(|r| r.1)
                .collect();
            v.iter().sum::<usize>() as f64 / v.len().max(1) as f64
        };
        let (before, after) = (mean(10, 30), mean(60, 90));
        println!("mean AU size frames 10-29: {before:.0} B, frames 60-89: {after:.0} B");
        assert!(after < before * 0.5, "after {after} vs before {before}");
        let idrs: Vec<usize> = rows.iter().filter(|r| r.2).map(|r| r.0).collect();
        println!("IDR frames: {idrs:?}");
    }

    /// Live GPU test with VA memory frames (vapostproc) pushed straight into the encoder.
    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_va_memory_input() {
        use crate::capture::test_source::test_pattern;
        gst_init().expect("gst init");
        let (tx, rx) = mpsc::channel::<EncodedFrame>();
        let enc = Arc::new(
            Encoder::start_with(Override::Vaapi, cfg(1280, 720, 4_000_000), move |f| {
                let _ = tx.send(f);
            })
            .expect("start"),
        );
        let enc2 = enc.clone();
        let cap = test_pattern(
            1280,
            720,
            60,
            true,
            "ball",
            Box::new(move |frame, t| {
                assert!(frame.is_gpu_memory());
                enc2.push(frame.clone(), t);
            }),
        )
        .expect("test pattern");
        let first = next(&rx);
        assert!(first.keyframe);
        for _ in 0..20 {
            next(&rx);
        }
        drop(cap);
        drop(enc);
    }
}
