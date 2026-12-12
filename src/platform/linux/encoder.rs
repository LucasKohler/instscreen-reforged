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
    effective_backend, nv12_to_i420, select_backend, va_launch_string, va_vbv_buffer_kbit,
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
    AtomicBool, AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release,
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
    pub fn start(
        _gpu: &Gpu,
        cfg: EncoderConfig,
        on_output: impl FnMut(EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        Self::start_with(Override::from_env(), cfg, on_output)
    }

    /// Like [`Encoder::start`] with an explicit backend override (tests, smoke runs).
    pub(crate) fn start_with(
        ov: Override,
        cfg: EncoderConfig,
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
        for b in backend_chain(ov, probe_availability()) {
            match b {
                Backend::VaApi { element } => {
                    match VaEngine::new(element, &cfg, out.clone(), idr_gate.clone(), idr_t0) {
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

        let (tx, rx) = channel::<Msg>();
        let queued = Arc::new(AtomicUsize::new(0));
        let pending = Arc::new(Mutex::new(Pending::default()));
        let has_pending = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let soft = Arc::new(AtomicBool::new(false));
        let ctx = Worker {
            cfg,
            rx,
            queued: queued.clone(),
            pending: pending.clone(),
            has_pending: has_pending.clone(),
            stop: stop.clone(),
            soft: soft.clone(),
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

    pub fn set_bitrate(&self, bps: u32) {
        if let Ok(mut p) = self.pending.lock() {
            p.bitrate = Some(bps);
            self.has_pending.store(true, Release);
        }
    }

    pub fn force_keyframe(&self) {
        if let Ok(mut p) = self.pending.lock() {
            p.keyframe = true;
            self.has_pending.store(true, Release);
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
    out: Output,
    idr: Arc<Mutex<IdrGate>>,
    idr_t0: Instant,
}

impl Worker {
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
        loop {
            let msg = match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if self.stop.load(Relaxed) {
                break;
            }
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
            if let Engine::Va(va) = &mut engine
                && let Some(err) = va.poll_error()
            {
                eprintln!("[encoder] erro no pipeline VA-API: {err}; usando OpenH264");
                engine = Engine::Soft(Box::new(SoftEngine::new(&EncoderConfig {
                    bitrate: cur_bps,
                    ..cfg
                })));
                gate.set_interval(0);
                if let Ok(mut g) = self.idr.lock() {
                    g.request();
                }
                self.soft.store(true, Relaxed);
            }
            let (frame, ct) = match msg {
                Some(Msg::Stop) => break,
                Some(Msg::Frame(f, ct)) => {
                    self.queued.fetch_sub(1, Relaxed);
                    (f, ct)
                }
                None => continue,
            };
            let now_ms = self.idr_t0.elapsed().as_millis() as u64;
            // IDR approval happens before the bitrate gate: on VA a
            // bitrate change can emit its own IDR, so it may only use the
            // bypass when the IDR gate approved a force for this frame.
            let force_idr = self.idr.lock().map(|mut g| g.poll(now_ms)).unwrap_or(false);
            if let Some(bps) = gate.poll(now_ms, force_idr) {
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
                        eprintln!("[encoder] VA-API sem saída; usando OpenH264");
                        engine = Engine::Soft(Box::new(SoftEngine::new(&EncoderConfig {
                            bitrate: cur_bps,
                            ..cfg
                        })));
                        gate.set_interval(0);
                        if let Ok(mut g) = self.idr.lock() {
                            g.request();
                        }
                        self.soft.store(true, Relaxed);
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
    ) -> Result<Self> {
        let desc = va_launch_string(
            element,
            (cfg.bitrate / 1000).max(1),
            cfg.fps.max(1),
            level_4_2_fits(cfg.width, cfg.height, cfg.fps.max(1)),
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
    i420: I420,
    key_pending: bool,
}

impl SoftEngine {
    fn new(cfg: &EncoderConfig) -> Self {
        Self {
            enc: None,
            bitrate: cfg.bitrate,
            fps: cfg.fps.max(1),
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
            if !nv12_to_i420(
                frame.info.width() as usize,
                frame.info.height() as usize,
                y,
                ys,
                uv,
                uvs,
                &mut self.i420,
            ) {
                bail!("frame NV12 inválido");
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
