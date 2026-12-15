//! Linux H.264 decoder: Annex B access units -> NV12 in memory. Backend: VA-API through
//! GStreamer (`vah264dec`) when available, else the bundled Cisco openh264 (software). Portable
//! picture types live in `crate::media::decoder`; selection, the plane copy and the failure
//! state machine are pure code in `crate::media::vdec`.
//!
//! Override with `INSTSCREEN_DECODER=openh264|vaapi`. The VA path is latency tolerant: each
//! `decode` call pushes one access unit and delivers every picture that is ready, which may be
//! zero (parser / reorder delay) or several. It blocks briefly for output only while the decoder
//! has been answering pushes, so a live 1:1 stream keeps minimal latency. `flush` drains the
//! pictures still held back. If the pipeline cannot start, or fails repeatedly before ever
//! producing a picture, the decoder switches to openh264 for good.

pub(crate) use crate::media::decoder::*;

use crate::gst::gst_init;
use crate::media::decoder::{
    AuPendingTracker, DecMetricsSnapshot, DecMetricsTracker, DecodedOutput, TransferTimings,
    VaInFlight,
};
use crate::media::vdec::{
    DecBackend, DecOverride, FailTracker, OutputWatch, VA_DECODE_LAUNCH, copy_nv12_planes, has_idr,
    select_backend,
};
use anyhow::{Result, anyhow};
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use openh264::OpenH264API;
use openh264::decoder::{Decoder as OhDecoder, DecoderConfig, Flush};
use std::ffi::c_void;
use std::os::raw::{c_int, c_uchar};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long one `decode` call waits for output after a push while the decoder has been
/// answering pushes (steady state).
const VA_WAIT: Duration = Duration::from_millis(20);
/// First access unit on a fresh pipeline: the VA device may still be warming up. Not an error
/// when nothing comes out (a delaying decoder holds the first picture back).
const VA_FIRST_WAIT: Duration = Duration::from_millis(150);
/// Upper bound for the end-of-stream drain in `flush`.
#[cfg(test)]
const VA_DRAIN_MAX: Duration = Duration::from_secs(2);
/// Synthetic PTS step stamped on every pushed access unit (16.7 ms ≈ 60 fps
/// cadence); the PTS is the association key for decode-cost samples (see
/// `VaInFlight` in `media::decoder`).
const VA_PTS_STEP_NS: u64 = 16_666_667;
/// Upper bound on pushes awaiting their picture before the oldest association
/// is dropped (a picture that emerges later simply gets no sample). Far above
/// any reorder/DPB depth (≤16 frames) at any sane cadence.
const VA_MAX_IN_FLIGHT: usize = 512;
/// A picture emerging more than this long after its push was idle waiting
/// (paused stream), not decode work: no sample is charged for it.
const VA_MAX_SAMPLE_AGE: Duration = Duration::from_secs(10);
/// Bounds for the OpenH264 software engine's pending-submit tracking
/// (R5), mirroring the VA-API/MFT twins: far above any reorder/DPB
/// depth, and an age past which an emerging picture was idle-waiting
/// rather than decode work -- either way its token never resolves.
const SOFT_AU_MAX_IN_FLIGHT: usize = 512;
const SOFT_AU_MAX_AGE: Duration = Duration::from_secs(10);

enum Engine {
    Va(Box<VaDecoder>),
    Soft(SoftDecoder),
}

pub struct Decoder {
    engine: Engine,
    pool: Nv12Pool,
    metrics: DecMetricsTracker,
    /// Next submitter token for legacy `decode` calls (see
    /// `decode_tagged`): monotonic, never 0.
    next_au_token: u64,
}

fn soft_decoder() -> Result<OhDecoder> {
    // `num_threads` is deliberately left unset: openh264 documents it as crashing.
    let cfg = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
    OhDecoder::with_api_config(OpenH264API::from_source(), cfg)
        .map_err(|e| anyhow!("decoder H.264 indisponível: {e}"))
}

/// One software-decoded picture as the raw API handed it back: plane
/// pointers into the decoder's own buffers (valid only until the NEXT
/// decode/flush call -- callers convert before calling again), the
/// validated dimensions/strides, and the output timestamp exactly as
/// reported. `accept_token` marks the timestamp as proof-grade:
/// upstream defines `uiOutYuvTimeStamp` as valid only when
/// `iBufferStatus == 1`.
struct RawPicture {
    w: usize,
    h: usize,
    y: *const c_uchar,
    u: *const c_uchar,
    v: *const c_uchar,
    y_stride: usize,
    uv_stride: usize,
    out_ts: u64,
    accept_token: bool,
}

/// OpenH264 software engine (R5): the submitter token travels per
/// access unit in `SBufferInfo::uiInBsTimeStamp` (upstream preserves
/// it on submit into the picture's timestamp) and comes back in
/// `uiOutYuvTimeStamp` on the picture that effectively emerges --
/// delayed, reordered or drained by a flush, the identity is the
/// output's own timestamp resolved against the pending submits,
/// never the releasing submit (no FIFO guess). The safe wrapper
/// hides the output timestamp, so this twin drives `raw_api`
/// directly, preserving its semantics exactly: any non-zero native
/// state is an error, `iBufferStatus == 0` means no picture ready,
/// a null plane filters the picture out, and the explicit drain
/// queries the remaining count once and flushes that many times.
/// Plane bytes are copied (row by row, honouring the strides) by
/// the caller before the next raw call, since the pointers borrow
/// the decoder's DPB buffers.
struct SoftDecoder {
    oh: OhDecoder,
    pending: AuPendingTracker,
}

impl SoftDecoder {
    fn new() -> Result<Self> {
        Ok(Self {
            oh: soft_decoder()?,
            pending: AuPendingTracker::new(SOFT_AU_MAX_IN_FLIGHT, SOFT_AU_MAX_AGE),
        })
    }

    /// Records one submitter token just before its AU is handed to
    /// the decoder (the token doubles as the input timestamp).
    fn record_submit(&mut self, token: u64) {
        self.pending.record_submit(token, Instant::now());
    }

    /// Resolves the token of one delivered picture by its exact
    /// output timestamp: only a proof-grade timestamp (`accept_token`,
    /// non-zero) resolves, and only an exact, unambiguous, in-age
    /// pending submit -- anything else is honestly `None` (no proof
    /// is ever fabricated for a picture without a token).
    fn resolve_token(&mut self, pic: &RawPicture) -> Option<u64> {
        if !pic.accept_token || pic.out_ts == 0 {
            return None;
        }
        self.pending.resolve(Some(pic.out_ts), Instant::now())
    }

    /// Validates the raw output union and plane pointers into a
    /// [`RawPicture`]: a null plane filters the picture out (the
    /// safe wrapper's behaviour); dimensions, I420 format and
    /// strides outside the accepted envelope are an error, never
    /// a picture read on faith.
    fn picture(
        info: &openh264_sys2::SBufferInfo,
        dst: &[*mut c_uchar; 3],
        accept_token: bool,
    ) -> Result<Option<RawPicture>> {
        if dst.iter().any(|p| p.is_null()) {
            return Ok(None);
        }
        // SAFETY: `info` was just filled by a successful raw call on
        // this decoder, so the union holds the system-buffer view
        // (plain ints/array copied out -- no pointer is dereferenced
        // here, the plane pointers were validated above).
        let (w, h, format, y_stride, uv_stride) = unsafe {
            let sb = &info.UsrData.sSystemBuffer;
            (
                sb.iWidth,
                sb.iHeight,
                sb.iFormat,
                sb.iStride[0],
                sb.iStride[1],
            )
        };
        if format != openh264_sys2::videoFormatI420
            || w <= 0
            || h <= 0
            || w > (1 << 15)
            || h > (1 << 15)
        {
            return Err(anyhow!("quadro H.264 com dimensões inválidas"));
        }
        let (w, h) = (w as usize, h as usize);
        let (y_stride, uv_stride) = match (usize::try_from(y_stride), usize::try_from(uv_stride)) {
            (Ok(y), Ok(uv)) if y >= w && uv >= w.div_ceil(2) => (y, uv),
            _ => return Err(anyhow!("quadro H.264 com dimensões inválidas")),
        };
        Ok(Some(RawPicture {
            w,
            h,
            y: dst[0].cast_const(),
            u: dst[1].cast_const(),
            v: dst[2].cast_const(),
            y_stride,
            uv_stride,
            out_ts: info.uiOutYuvTimeStamp,
            accept_token,
        }))
    }

    /// Submits one AU with `stamp` as its input timestamp and returns
    /// the picture ready from this call, if any (`NoDelay`, like the
    /// safe wrapper): no picture (`Ok(None)`) when the decoder holds
    /// everything back, an error on any non-zero native state.
    fn decode_raw(&mut self, au: &[u8], stamp: u64) -> Result<Option<RawPicture>> {
        let len = c_int::try_from(au.len())
            .map_err(|_| anyhow!("unidade de acesso H.264 longa demais"))?;
        let mut info = openh264_sys2::SBufferInfo {
            uiInBsTimeStamp: stamp,
            ..Default::default()
        };
        let mut dst: [*mut c_uchar; 3] = [std::ptr::null_mut(); 3];
        // SAFETY: `au` outlives the call; `dst`/`info` are valid
        // out-pointers for the duration of the call; the decoder is
        // exclusively borrowed, and this call preserves its configuration.
        let state = unsafe {
            self.oh
                .raw_api()
                .decode_frame_no_delay(au.as_ptr(), len, dst.as_mut_ptr(), &mut info)
        };
        if state != 0 {
            return Err(anyhow!("falha ao decodificar H.264: {state}"));
        }
        if info.iBufferStatus != 1 {
            return Ok(None);
        }
        Self::picture(&info, &dst, true)
    }

    /// How many pictures the decoder still holds back, queried once
    /// (the safe wrapper's explicit-drain protocol).
    fn flush_count(&mut self) -> Result<c_int> {
        let mut remaining: c_int = 0;
        // SAFETY: `remaining` is a valid `c_int` out-pointer for the
        // duration of this read-only decoder query.
        let state = unsafe {
            self.oh.raw_api().get_option(
                openh264_sys2::DECODER_OPTION_NUM_OF_FRAMES_REMAINING_IN_BUFFER,
                (&raw mut remaining).cast::<c_void>(),
            )
        };
        if state != 0 {
            return Err(anyhow!(
                "falha ao consultar imagens retidas no decodificador H.264: {state}"
            ));
        }
        Ok(remaining)
    }

    /// Flushes one held picture, if the drain has one ready with
    /// valid planes. The output timestamp is proof-grade only when
    /// this call reports `iBufferStatus == 1` (see [`RawPicture`]).
    fn flush_raw(&mut self) -> Result<Option<RawPicture>> {
        let mut info = openh264_sys2::SBufferInfo::default();
        let mut dst: [*mut c_uchar; 3] = [std::ptr::null_mut(); 3];
        // SAFETY: `dst`/`info` are valid out-pointers for the call;
        // the decoder is exclusively borrowed and its configuration is preserved.
        let state = unsafe { self.oh.raw_api().flush_frame(dst.as_mut_ptr(), &mut info) };
        if state != 0 {
            return Err(anyhow!("falha ao esvaziar o decodificador H.264: {state}"));
        }
        Self::picture(&info, &dst, info.iBufferStatus == 1)
    }
}

fn has_va_decoder() -> bool {
    gst_init().is_ok() && gst::ElementFactory::find("vah264dec").is_some()
}

impl Decoder {
    pub fn new() -> Result<Self> {
        Self::with_override(DecOverride::from_env())
    }

    /// Like [`Decoder::new`] with an explicit backend override (tests, smoke runs).
    pub(crate) fn with_override(ov: DecOverride) -> Result<Self> {
        let pool: Nv12Pool = Arc::new(Mutex::new(Vec::with_capacity(4)));
        // Probe VA-API only when the override could actually select it (Auto/Vaapi):
        // forcing software must not pay for (or fail on) the GStreamer factory lookup.
        let accel = if matches!(ov, DecOverride::Auto | DecOverride::Vaapi) && has_va_decoder() {
            Some(DecBackend::Vaapi)
        } else {
            None
        };
        let want = select_backend(ov, accel, DecBackend::OpenH264);
        let mut attempted = None;
        let mut fell_back = false;
        let engine = match want {
            DecBackend::Vaapi => {
                attempted = Some(DecBackend::Vaapi);
                match VaDecoder::new() {
                    Ok(v) => Engine::Va(Box::new(v)),
                    Err(e) => {
                        eprintln!("[decoder] vah264dec indisponível: {e:#}; usando OpenH264");
                        fell_back = true;
                        Engine::Soft(SoftDecoder::new()?)
                    }
                }
            }
            _ => Engine::Soft(SoftDecoder::new()?),
        };
        let current = match engine {
            Engine::Va(_) => DecBackend::Vaapi,
            Engine::Soft(_) => DecBackend::OpenH264,
        };
        eprintln!("[decoder] {}", current.display_name());
        let mut metrics = DecMetricsTracker::new(current, attempted);
        if fell_back {
            metrics.note_fallback(DecBackend::OpenH264);
        }
        Ok(Self {
            engine,
            pool,
            metrics,
            next_au_token: 1,
        })
    }

    /// Backend in effect (engine label; see [`Decoder::metrics`] for proven output).
    /// Test-only: production reporting reads the metrics snapshot.
    #[cfg(test)]
    pub(crate) fn backend(&self) -> DecBackend {
        match self.engine {
            Engine::Va(_) => DecBackend::Vaapi,
            Engine::Soft(_) => DecBackend::OpenH264,
        }
    }

    /// Effective backend plus bounded transfer accounting (download vs plane copy).
    pub(crate) fn metrics(&self) -> DecMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Newest valid decode-cost sample as `(seq, cost)` (see
    /// `DecMetricsTracker::latest_decode_sample`); twin of the Windows
    /// decoder's method, identical API.
    #[allow(dead_code)] // production feeds per-output costs (R5); twin API kept
    pub(crate) fn latest_decode_sample(&self) -> Option<(u64, Duration)> {
        self.metrics.latest_decode_sample()
    }

    fn alloc_token(&mut self) -> u64 {
        let token = self.next_au_token;
        self.next_au_token = if token == u64::MAX { 1 } else { token + 1 };
        token
    }

    /// Feeds one access unit; calls `on_frame` for every picture that comes out. An `Err` means
    /// the stream is damaged or has not started at a keyframe: the caller should request one.
    #[cfg_attr(not(test), allow(dead_code))] // legacy callers/tests; the viewer uses decode_tagged (R5)
    pub fn decode(&mut self, au: &[u8], mut on_frame: impl FnMut(Nv12)) -> Result<()> {
        self.decode_tagged(au, None, |f, _out| on_frame(f))
    }

    /// [`decode`](Self::decode) with submitter-token tagging (R5):
    /// `token` (generated by the caller at submit, or allocated
    /// here when `None`) is recorded with the push and handed back
    /// on each output picture that emerges from it -- with that
    /// picture's own decode-cost sample (see [`DecodedOutput`]).
    /// The VA engine transports it by synthetic PTS; the OpenH264
    /// software engine transports it in the access unit's input
    /// timestamp and reads the effectively delivered picture's
    /// output timestamp back (see [`SoftDecoder`]) -- a picture
    /// whose timestamp is not proof-grade (or matches no pending
    /// submit) honestly carries `token: None` and can never be
    /// credited to an AU. Zero, one or many pictures per call, delayed or
    /// reordered emergence, failure/fallback (the VA engine and
    /// its pending set are replaced wholesale) and flush all keep
    /// the same rule: identity and cost come from the effective
    /// output, never from the releasing submit.
    pub fn decode_tagged(
        &mut self,
        au: &[u8],
        token: Option<u64>,
        mut on_frame: impl FnMut(Nv12, DecodedOutput),
    ) -> Result<()> {
        let token = match token {
            Some(t) => t,
            None => self.alloc_token(),
        };
        if let Engine::Va(va) = &mut self.engine {
            match va.decode(au, token, &self.pool, &mut self.metrics, &mut on_frame) {
                VaOutcome::Done => return Ok(()),
                VaOutcome::Err(e) => return Err(e),
                VaOutcome::GiveUp(e) => {
                    eprintln!("[decoder] vah264dec falhou repetidamente ({e:#}); usando OpenH264");
                    self.metrics.note_fallback(DecBackend::OpenH264);
                    self.engine = Engine::Soft(SoftDecoder::new()?);
                    // Err makes the caller request an IDR the software decoder can start from.
                    return Err(e);
                }
            }
        }
        let Engine::Soft(soft) = &mut self.engine else {
            return Ok(());
        };
        // The token doubles as this AU's input timestamp: recorded
        // as pending BEFORE the raw call, it resolves on whichever
        // picture later emerges carrying that exact output
        // timestamp (see `SoftDecoder::resolve_token`).
        soft.record_submit(token);
        // Decode segment (1.4): the elapsed synchronous decode call,
        // measured before conversion. Report it as per-AU evidence
        // only when the emitted timestamp also matches this submit.
        let decode_started = Instant::now();
        let pic = soft.decode_raw(au, token)?;
        let decode_segment = decode_started.elapsed();
        let Some(pic) = pic else {
            // With `NoFlush`, OpenH264 holds a picture back when the SPS
            // signals reorder buffering (the High-profile SPS does; the old
            // Constrained Baseline one did not): that access unit yields no
            // picture and the held one only emerges with the next AU, so at
            // stream end the last frame is lost and every frame lags by one.
            // Our streams carry no B-frames, so drain the held picture(s)
            // right away -- flushing outputs DPB pictures in display
            // order and keeps the references later P-frames need. Each
            // picture is converted (copied out of the DPB buffers)
            // before the next flush call, and carries its OWN output
            // timestamp's token, never this submit's.
            let remaining = soft.flush_count()?;
            let mut delivered = false;
            for _ in 0..remaining.max(0) {
                let Some(pic) = soft.flush_raw()? else {
                    continue;
                };
                // The first release supplies an aggregate timing.
                // Further drained pictures have no isolatable segment.
                let release_segment = decode_started.elapsed();
                let out_token = soft.resolve_token(&pic);
                let (frame, timings) = raw_to_nv12(&self.pool, &pic)?;
                self.metrics.note_frame(false, timings);
                let seq_cost = (!delivered).then(|| {
                    (
                        self.metrics.note_decode_sample(release_segment),
                        release_segment,
                    )
                });
                delivered = true;
                let cost = seq_cost.filter(|_| out_token == Some(token));
                on_frame(frame, DecodedOutput::new(out_token, cost));
            }
            return Ok(());
        };
        let out_token = soft.resolve_token(&pic);
        let (frame, timings) = raw_to_nv12(&self.pool, &pic)?;
        self.metrics.note_frame(false, timings);
        let seq = self.metrics.note_decode_sample(decode_segment);
        let cost = (out_token == Some(token)).then_some((seq, decode_segment));
        on_frame(frame, DecodedOutput::new(out_token, cost));
        Ok(())
    }

    /// Drains pictures the decoder still holds back (reordering, parser delay) at the end of a
    /// stream. The VA pipeline is ended with EOS and rebuilt lazily by the next keyframe.
    #[cfg(test)]
    pub fn flush(&mut self, mut on_frame: impl FnMut(Nv12)) -> Result<()> {
        let soft = match &mut self.engine {
            Engine::Va(va) => return va.flush(&self.pool, &mut self.metrics, &mut on_frame),
            Engine::Soft(soft) => soft,
        };
        // Legacy test-only drain: same flush protocol as the tagged
        // path (count queried once, each picture copied out before
        // the next flush). The callback carries no `DecodedOutput`,
        // so tokens resolve internally and are dropped with the
        // picture -- consumed, never credited to a later submit --
        // and no decode sample is noted (the elapsed drain wait is
        // not decode work isolatable to an AU).
        let remaining = soft.flush_count()?;
        for _ in 0..remaining.max(0) {
            let Some(pic) = soft.flush_raw()? else {
                continue;
            };
            let _ = soft.resolve_token(&pic);
            let (frame, timings) = raw_to_nv12(&self.pool, &pic)?;
            self.metrics.note_frame(false, timings);
            on_frame(frame);
        }
        Ok(())
    }
}

/// Raw openh264 picture -> NV12 in a pooled buffer, copying the
/// planes out of the decoder's DPB buffers row by row (the caller
/// runs this before the next raw call, which may overwrite them).
/// The conversion is pure CPU plane work: no separate download is
/// timed (the snapshot derives `Unavailable` from the OpenH264
/// backend, so the zero `download` field is a placeholder rather
/// than a measured free transfer) and the timed `i420_to_nv12` run
/// is plane copy.
fn raw_to_nv12(pool: &Nv12Pool, pic: &RawPicture) -> Result<(Nv12, TransferTimings)> {
    let (w, h) = (pic.w, pic.h);
    // SAFETY: the pointers/dimensions/strides were validated by
    // `SoftDecoder::picture` (non-null planes, positive bounded
    // dimensions, strides covering the visible plane widths) and
    // the buffers stay owned by the decoder -- unmodified since --
    // until the caller converts, before any next raw call. Each
    // slice stops at the last visible byte of its last row, never
    // reading stride padding past the plane's final row.
    let (Some(y_len), Some(uv_len)) = (
        (h - 1)
            .checked_mul(pic.y_stride)
            .and_then(|o| o.checked_add(w)),
        (h.div_ceil(2) - 1)
            .checked_mul(pic.uv_stride)
            .and_then(|o| o.checked_add(w.div_ceil(2))),
    ) else {
        return Err(anyhow!("quadro H.264 com dimensões inválidas"));
    };
    let (y, u, v) = unsafe {
        (
            std::slice::from_raw_parts(pic.y, y_len),
            std::slice::from_raw_parts(pic.u, uv_len),
            std::slice::from_raw_parts(pic.v, uv_len),
        )
    };
    let mut data = take_buf(pool);
    let started = Instant::now();
    let (stride, rows) = i420_to_nv12(w, h, y, pic.y_stride, u, v, pic.uv_stride, &mut data);
    let plane_copy = started.elapsed();
    if stride == 0 || rows == 0 {
        return Err(anyhow!("quadro H.264 com dimensões inválidas"));
    }
    Ok((
        Nv12 {
            w: w as u32,
            h: h as u32,
            stride: stride as u32,
            rows: rows as u32,
            data,
            pool: Some(pool.clone()),
        },
        TransferTimings {
            download: Duration::ZERO,
            plane_copy,
        },
    ))
}

fn take_buf(pool: &Nv12Pool) -> Vec<u8> {
    pool.lock()
        .ok()
        .and_then(|mut p| p.pop())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// VA-API (GStreamer) engine
// ---------------------------------------------------------------------------------------------

enum VaOutcome {
    Done,
    Err(anyhow::Error),
    /// Too many failures in a row: the caller replaces this engine with the software decoder.
    GiveUp(anyhow::Error),
}

struct VaDecoder {
    pipe: VaPipe,
    fails: FailTracker,
    /// Waiting for an IDR: nothing can be decoded before one (fresh start, restart, error).
    need_key: bool,
    got_frame: bool,
    pts: u64,
    /// Pushes whose picture has not come out yet, keyed by synthetic PTS and
    /// stamped with their appsink arrival instant by the sink-pad probe of
    /// the current pipeline: associates each delivered picture with its
    /// originating push (see `DecodeCostOrigin::VaPushToOutput`). Shared
    /// with the probe closure on the pipeline streaming thread; every lock
    /// on it is held only inside the store operations themselves, never
    /// across `push_buffer`, `try_pull_sample` or pipeline teardown.
    in_flight: Arc<Mutex<VaInFlight>>,
    watch: OutputWatch,
    /// Monotonic reference for the watch.
    epoch: Instant,
    /// The pipeline saw EOS (`flush`); rebuild it before the next push.
    stale: bool,
}

struct VaPipe {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
}

impl VaPipe {
    /// Builds one pipeline generation. Creating it is the in-flight restart
    /// boundary: the shared store moves to a fresh generation (old pushes
    /// forgotten, PTS restarts at zero) BEFORE the probe below is installed
    /// with the new generation number, so a late stamp from a replaced
    /// pipeline's probe — fired during or after its teardown — is refused
    /// instead of crossing into this generation. The store lock is released
    /// before the pipeline is set Playing and before any old pipeline is
    /// dropped by the caller (teardown never runs under the lock).
    fn new(in_flight: &Arc<Mutex<VaInFlight>>) -> Result<Self> {
        gst_init()?;
        let pipeline = gst::parse::launch(VA_DECODE_LAUNCH)
            .map_err(|e| anyhow!("pipeline vah264dec: {e}"))?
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
        let out_elem = by_name("out")?;
        let sink_pad = out_elem.static_pad("sink");
        let sink = out_elem
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("out não é AppSink"))?;
        let dec = by_name("dec")?;
        // Emit pictures as soon as they are decoded (no DPB bumping delay) and never drop on QoS.
        if dec.find_property("compliance").is_some() {
            dec.set_property_from_str("compliance", "flexible");
        }
        if dec.find_property("qos").is_some() {
            dec.set_property_from_str("qos", "false");
        }
        // Arrival stamp (1.4), at the real output boundary: a BUFFER pad
        // probe on the appsink sink pad fires on the pipeline streaming
        // thread as each finished buffer passes the pad — after vah264dec
        // (whose system-memory NV12 caps mean the current pipeline already
        // materialized NV12 in RAM before this point), before the appsink
        // retains the sample in its queue. Stamping here, rather than when
        // the decode loop later pulls the sample, keeps a busy loop
        // (copying the previous frame, running `on_frame`) from inflating
        // the decode sample with queue wait. The probe only reads the
        // buffer PTS and stamps the shared store under a short lock (a
        // poisoned lock simply drops the stamp: no unequivocal observation,
        // no sample) — it never pulls, pushes or blocks the stream. A
        // missing sink pad disables VA decode samples for this pipeline
        // rather than failing it: pictures keep flowing, none is timed.
        let generation = in_flight
            .lock()
            .map(|mut store| store.restart())
            .unwrap_or(0);
        match sink_pad {
            Some(pad) => {
                let stamps = Arc::clone(in_flight);
                let _probe_id = pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if let Some(buffer) = info.buffer()
                        && let Some(pts) = buffer.pts().map(|t| t.nseconds())
                        && let Ok(mut store) = stamps.lock()
                    {
                        store.record_arrival_in_generation(generation, pts, Instant::now());
                    }
                    gst::PadProbeReturn::Ok
                });
            }
            None => {
                eprintln!(
                    "[decoder] vah264dec: appsink sem sink pad; amostras de decode VA desabilitadas"
                );
            }
        }
        let this = Self {
            pipeline,
            src,
            sink,
        };
        // On any error below `this` is dropped, which sets the pipeline to Null.
        this.pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| anyhow!("vah264dec não entrou em PLAYING: {e}"))?;
        let (res, _, _) = this.pipeline.state(gst::ClockTime::from_seconds(3));
        res.map_err(|e| anyhow!("vah264dec falhou ao iniciar: {e}"))?;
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
}

impl Drop for VaPipe {
    fn drop(&mut self) {
        let _ = self.src.end_of_stream();
        let _ = self.pipeline.set_state(gst::State::Null);
        // Bounded wait: never hang the caller on a wedged driver.
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
    }
}

impl VaDecoder {
    fn new() -> Result<Self> {
        let in_flight = Arc::new(Mutex::new(VaInFlight::new(
            VA_MAX_IN_FLIGHT,
            VA_MAX_SAMPLE_AGE,
        )));
        Ok(Self {
            pipe: VaPipe::new(&in_flight)?,
            fails: FailTracker::default(),
            need_key: true,
            got_frame: false,
            pts: 0,
            in_flight,
            watch: OutputWatch::default(),
            epoch: Instant::now(),
            stale: false,
        })
    }

    /// Records one push in the shared store, tagged with the submitter's
    /// AU token (R5). The lock is released on return, before
    /// `push_buffer` runs — never held across the push. A poisoned
    /// store simply records nothing (that picture will sample none).
    fn record_push(&self, pts_ns: u64, at: Instant, token: u64) {
        if let Ok(mut store) = self.in_flight.lock() {
            store.record_push_tagged(pts_ns, at, Some(token));
        }
    }

    /// Consumes the originating push of one pulled picture and returns its
    /// submitter token and stamped decode sample (see
    /// `VaInFlight::take_output_tagged`): the cost is
    /// the arrival age recorded by the sink-pad probe, so `pulled_at` (the
    /// pull instant, captured by the caller right after `try_pull_sample`
    /// returns) never enters it. The lock is taken only after the pull has
    /// returned and released on return.
    fn take_output(
        &self,
        pts_ns: Option<u64>,
        pulled_at: Instant,
    ) -> (Option<u64>, Option<Duration>) {
        match self.in_flight.lock() {
            Ok(mut store) => store.take_output_tagged(pts_ns, pulled_at),
            Err(_) => (None, None),
        }
    }

    /// Records a failure: restarts the pipeline (flush) and asks the caller for a keyframe, or
    /// gives up when the streak is too long.
    fn failed(&mut self, e: anyhow::Error) -> VaOutcome {
        self.need_key = true;
        self.stale = false;
        self.watch.reset();
        self.pts = 0;
        // Only a decoder that never produced a picture is abandoned: once it has worked, a damaged
        // stream just restarts the pipeline and waits for the next keyframe.
        if !self.got_frame && self.fails.fail() {
            return VaOutcome::GiveUp(e);
        }
        // The replacement pipeline restarts the in-flight generation (see
        // `VaPipe::new`); assigning it drops the old pipeline — its probe
        // may still fire during that teardown, but only with the old
        // generation number, so every late stamp is refused.
        match VaPipe::new(&self.in_flight) {
            Ok(p) => {
                self.pipe = p;
                VaOutcome::Err(e)
            }
            Err(e2) => VaOutcome::GiveUp(e2.context(e)),
        }
    }

    fn decode(
        &mut self,
        au: &[u8],
        token: u64,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12, DecodedOutput),
    ) -> VaOutcome {
        let idr = has_idr(au);
        if self.need_key && !idr {
            return VaOutcome::Err(anyhow!("aguardando quadro-chave H.264"));
        }
        if idr {
            self.need_key = false;
        }
        if self.stale {
            // Rebuilt pipeline, new in-flight generation (see `VaPipe::new`).
            match VaPipe::new(&self.in_flight) {
                Ok(p) => {
                    self.pipe = p;
                    self.stale = false;
                    self.watch.reset();
                    self.pts = 0;
                }
                Err(e) => return VaOutcome::GiveUp(e),
            }
        }
        if let Some(err) = self.pipe.poll_error() {
            return self.failed(anyhow!("erro no pipeline vah264dec: {err}"));
        }
        self.watch.begin(self.epoch.elapsed());
        let mut buffer = gst::Buffer::from_slice(au.to_vec());
        let push_pts = self.pts;
        if let Some(b) = buffer.get_mut() {
            b.set_pts(gst::ClockTime::from_nseconds(push_pts));
        }
        self.pts += VA_PTS_STEP_NS;
        // Decode-cost association (1.4): record this push (PTS + instant)
        // BEFORE `push_buffer` (the store lock is released before the
        // push itself). The sample is charged later, to the picture whose
        // output PTS matches this push exactly and whose arrival the
        // sink-pad probe stamped — never to whatever an immediate pull
        // happens to return for this call, never to a neighbouring push
        // when the identity is unknown, and never at pull time (see
        // `DecodeCostOrigin::VaPushToOutput`).
        self.record_push(push_pts, Instant::now(), token);
        if let Err(e) = self.pipe.src.push_buffer(buffer) {
            return self.failed(anyhow!("push_buffer: {e:?}"));
        }
        let mut wait = if self.watch.is_fresh() {
            VA_FIRST_WAIT
        } else if self.watch.should_wait() {
            VA_WAIT
        } else {
            Duration::ZERO
        };
        let mut emitted = 0u32;
        while let Some(sample) = self
            .pipe
            .sink
            .try_pull_sample(gst::ClockTime::from_nseconds(wait.as_nanos() as u64))
        {
            wait = Duration::ZERO;
            // PTS association (1.4), consumed before `sample_to_nv12` so
            // the appsink map/plane copy (transfer) stays outside the
            // decode segment. `Instant::now()` here is only the pull
            // instant; the sample itself is the sink-pad arrival stamp of
            // the originating push (see `VaInFlight::take_output`) — the
            // picture may have been ready since that stamp while this loop
            // was copying the previous frame or running `on_frame`, and
            // that queue wait is not decode. No exact/unambiguous match
            // with an observed arrival (missing/unknown/duplicated/expired
            // PTS, or no stamp) means no sample — never this push's age
            // and never a neighbour's.
            let out_pts = sample.buffer().and_then(|b| b.pts()).map(|t| t.nseconds());
            let (out_token, cost) = self.take_output(out_pts, Instant::now());
            match sample_to_nv12(&sample, pool) {
                Ok((f, timings)) => {
                    emitted += 1;
                    // A picture out of vah264dec is proven accelerated output.
                    metrics.note_frame(true, timings);
                    let seq_cost = cost.map(|cost| (metrics.note_decode_sample(cost), cost));
                    // Identity and cost of THIS output (R5): the token
                    // resolved from the originating push by PTS, never
                    // this call's submit.
                    on_frame(f, DecodedOutput::new(out_token, seq_cost));
                }
                Err(e) => return self.failed(e),
            }
        }
        let silent = self.watch.on_push(emitted, self.epoch.elapsed());
        if emitted > 0 {
            self.fails.ok();
            self.got_frame = true;
            return VaOutcome::Done;
        }
        if let Some(err) = self.pipe.poll_error() {
            return self.failed(anyhow!("erro no pipeline vah264dec: {err}"));
        }
        if silent {
            return self.failed(anyhow!(
                "vah264dec não produziu imagens após várias unidades"
            ));
        }
        // No picture yet is not an error: the decoder may be holding frames back.
        VaOutcome::Done
    }

    /// Ends the stream: EOS through the pipeline, delivering every picture still inside, bounded
    /// by [`VA_DRAIN_MAX`]. The pipeline is rebuilt on the next keyframe.
    #[cfg(test)]
    fn flush(
        &mut self,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12),
    ) -> Result<()> {
        if self.stale || self.need_key || self.watch.lag() == 0 {
            return Ok(());
        }
        self.stale = true;
        self.need_key = true;
        let _ = self.pipe.src.end_of_stream();
        let deadline = Instant::now() + VA_DRAIN_MAX;
        loop {
            match self
                .pipe
                .sink
                .try_pull_sample(gst::ClockTime::from_mseconds(50))
            {
                Some(sample) => {
                    // Consume the PTS association: the picture leaves the
                    // in-flight set even on this drain path (its arrival was
                    // stamped at the appsink pad like any other), keeping
                    // the set consistent for the rebuild that follows.
                    let out_pts = sample.buffer().and_then(|b| b.pts()).map(|t| t.nseconds());
                    let _ = self.take_output(out_pts, Instant::now());
                    let (frame, timings) = sample_to_nv12(&sample, pool)?;
                    metrics.note_frame(true, timings);
                    // Still no decode sample: `flush` drains pictures the
                    // pipeline already holds back behind an EOS, so the
                    // elapsed drain wait is not decode cost attributable
                    // to the originating push. Consumption above only keeps
                    // the in-flight set consistent for the rebuild.
                    on_frame(frame);
                }
                None => {
                    if self.pipe.sink.is_eos() || self.pipe.poll_error().is_some() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        eprintln!("[decoder] vah264dec não terminou o esvaziamento a tempo");
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

/// VA sample -> NV12 in a pooled buffer, timed as reported to `TransferTimings`.
///
/// What `download` measures here is ONLY the appsink-side map that makes the
/// frame CPU-readable (`VideoFrameRef::from_buffer_ref_readable` on system
/// memory): the caps filter keeps no `memory:VAMemory`/DMABuf feature, so
/// `vah264dec` already downloaded the VA surface into system RAM inside the
/// pipeline before the sample reached the appsink. That GPU->RAM download is
/// not isolated by this timing and cannot be isolated without changing the
/// pipeline (VA-memory caps plus a separate, timed download element) — for
/// VA-API, `download_p95` therefore reads as map cost after an internal
/// download, not as the download cost itself; the snapshot derives the
/// `RamMapAfterInternalDownload` origin from the Vaapi backend so no consumer
/// can read it as `GpuToRam`. `plane_copy` is the strided plane copy into the
/// pooled buffer.
fn sample_to_nv12(sample: &gst::Sample, pool: &Nv12Pool) -> Result<(Nv12, TransferTimings)> {
    let buf = sample
        .buffer()
        .ok_or_else(|| anyhow!("amostra sem buffer"))?;
    let caps = sample.caps().ok_or_else(|| anyhow!("amostra sem caps"))?;
    let info = gst_video::VideoInfo::from_caps(caps)?;
    let map_started = Instant::now();
    let vf = gst_video::VideoFrameRef::from_buffer_ref_readable(buf, &info)
        .map_err(|e| anyhow!("quadro não legível pela CPU: {e}"))?;
    let strides = vf.plane_stride();
    let (ys, uvs) = (
        usize::try_from(strides[0]).unwrap_or(0),
        usize::try_from(strides[1]).unwrap_or(0),
    );
    let y = vf.plane_data(0).map_err(|e| anyhow!("plano Y: {e}"))?;
    let uv = vf.plane_data(1).map_err(|e| anyhow!("plano UV: {e}"))?;
    let (w, h) = (info.width() as usize, info.height() as usize);
    // Appsink-side map only (see fn doc), reported in the shared `download` field.
    let download = map_started.elapsed();
    let copy_started = Instant::now();
    let mut data = take_buf(pool);
    let (stride, rows) = copy_nv12_planes(y, ys, uv, uvs, w, h, &mut data)?;
    let plane_copy = copy_started.elapsed();
    Ok((
        Nv12 {
            w: w as u32,
            h: h as u32,
            stride: stride as u32,
            rows: rows as u32,
            data,
            pool: Some(pool.clone()),
        },
        TransferTimings {
            download,
            plane_copy,
        },
    ))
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
        let mut dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
        let mut frames = Vec::new();
        for n in 0..3u8 {
            let mut i420 = vec![128u8; w * h * 3 / 2];
            i420[..w * h].fill(180u8.saturating_add(n));
            let yuv = YUVBuffer::from_vec(i420, w, h);
            let au = enc.encode(&yuv).unwrap().to_vec();
            dec.decode(&au, |f| frames.push(f)).unwrap();
        }
        assert!(!frames.is_empty());
        // Software frames time no download: the zero p95 is labelled unavailable,
        // never a measured (free) GPU->RAM transfer.
        let snap = dec.metrics();
        assert_eq!(snap.download_origin, DownloadOrigin::Unavailable);
        assert_eq!(snap.download_p95, Duration::ZERO);
        assert!(snap.software_frames > 0);
        // Released pictures carry releasing-call decode segments.
        assert_eq!(snap.decode_origin, DecodeCostOrigin::SyncDecodeCall);
        assert!(snap.decode_samples > 0 && snap.decode_samples <= snap.frames as usize);
        assert!(snap.decode_latest.is_some());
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

    /// R5 regression: the OpenH264 software engine transports the
    /// AU token in the input timestamp and resolves it back from
    /// the EFFECTIVELY delivered picture's output timestamp --
    /// content (luma/dimensions) and token must agree per picture,
    /// and the token's own decode-cost sample must ride along.
    /// The fixture (openh264 encoder, no B-frames) delivers in
    /// submission order, so a FIFO guess would produce the same
    /// sequence: this proves the timestamp plumbing and the exact
    /// content association, while reorder resistance itself
    /// follows by construction (resolution is by output timestamp
    /// only; unknown/zero timestamps resolve nothing) and is NOT
    /// exercised here.
    #[cfg(target_os = "linux")]
    #[test]
    fn decode_tagged_openh264_resolves_token_from_output_timestamp() {
        use openh264::encoder::{Encoder, EncoderConfig};
        use openh264::formats::YUVBuffer;
        let mut enc_main =
            Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).unwrap();
        let mut enc_small =
            Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).unwrap();
        let mut dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
        // (source luma, token, width, height) per AU. Token 0 is
        // never proof: its picture must come back uncredited.
        let cases: [(u8, u64, usize, usize); 4] = [
            (60, 0, 64, 48),
            (90, 9001, 64, 48),
            (150, 9002, 64, 48),
            (210, 9003, 32, 24),
        ];
        // (resolved token, frame luma mean, frame dims, cost seq)
        let mut seen = Vec::new();
        for (luma, token, w, h) in cases {
            let mut i420 = vec![128u8; w * h * 3 / 2];
            i420[..w * h].fill(luma);
            let yuv = YUVBuffer::from_vec(i420, w, h);
            let au = if w == 64 {
                enc_main.encode(&yuv).unwrap().to_vec()
            } else {
                enc_small.encode(&yuv).unwrap().to_vec()
            };
            dec.decode_tagged(&au, Some(token), |f, out| {
                seen.push((
                    out.token,
                    luma_mean(&f.data, f.stride as usize, f.w as usize, f.h as usize),
                    (f.w, f.h),
                    out.cost.map(|(seq, _)| seq),
                ));
            })
            .unwrap();
        }
        let mut flushed = 0;
        dec.flush(|_| flushed += 1).unwrap();
        assert_eq!(flushed, 0, "every picture delivered through decode_tagged");
        assert_eq!(seen.len(), cases.len());
        // Exact association: each picture's content (distinct luma
        // per AU, distinct size on the last) matches the AU its
        // resolved token names; the token-0 picture is the only
        // uncredited one.
        let expected = [
            (None, 60.0, (64, 48)),
            (Some(9001), 90.0, (64, 48)),
            (Some(9002), 150.0, (64, 48)),
            (Some(9003), 210.0, (32, 24)),
        ];
        for ((token, mean, dims, cost), want) in seen.iter().zip(expected.iter()) {
            assert_eq!(token, &want.0, "resolved token");
            assert_eq!(dims, &want.2, "dims travel with the picture");
            assert_eq!(cost.is_some(), token.is_some(), "cost for token {token:?}");
            assert!(
                (mean - want.1).abs() < 10.0,
                "luma {mean} for token {token:?}, want {}",
                want.1
            );
        }
        // Cost rides the delivered picture: present, and its
        // lifetime sequence strictly increases in delivery order.
        let seqs: Vec<u64> = seen.iter().filter_map(|(_, _, _, seq)| *seq).collect();
        assert!(!seqs.is_empty(), "decode-cost samples ride the pictures");
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "cost seqs increasing: {seqs:?}"
        );
        let snap = dec.metrics();
        assert!(snap.decode_samples >= seqs.len());
        assert!(snap.decode_latest.is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn garbage_returns_err_without_panic() {
        let mut dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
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

    #[test]
    fn forced_software_backend_is_reported() {
        let dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
        assert_eq!(dec.backend(), DecBackend::OpenH264);
        // Software must never be reported as accelerated.
        let snap = dec.metrics();
        assert_eq!(snap.backend, DecBackend::OpenH264);
        assert_eq!(snap.attempted, None);
        assert!(!snap.accelerated_proven);
        assert!(!snap.is_accelerated());
        assert!(snap.backend.is_software());
        // The generic spelling resolves to the same Linux software backend.
        let dec = Decoder::with_override(DecOverride::Software).unwrap();
        assert_eq!(dec.backend(), DecBackend::OpenH264);
        assert_eq!(dec.metrics().attempted, None);
        assert_eq!(
            dec.metrics().download_origin,
            DownloadOrigin::Unavailable,
            "no picture yet: no download measured"
        );
    }

    #[test]
    fn forced_software_survives_garbage_streams() {
        let mut dec = Decoder::with_override(DecOverride::OpenH264).unwrap();
        for n in 0..64u8 {
            let junk: Vec<u8> = (0..200u32)
                .map(|i| (i as u8).wrapping_mul(n | 1).wrapping_add(n))
                .collect();
            let _ = dec.decode(&junk, |_| {});
            let _ = dec.decode(&[0, 0, 0, 1, 0x65, n, 1, 2, 3], |_| {});
            let _ = dec.decode(&[], |_| {});
        }
    }

    // -----------------------------------------------------------------------------------------
    // Live GPU tests (`just va-smoke`): need /dev/dri and gst-plugin-va.
    // -----------------------------------------------------------------------------------------

    use crate::encoder::{EncodedFrame, Encoder, EncoderConfig};
    use crate::media::venc::Override;

    fn luma_mean(y: &[u8], stride: usize, w: usize, h: usize) -> f64 {
        let mut sum = 0u64;
        for r in 0..h {
            sum += y[r * stride..r * stride + w]
                .iter()
                .map(|b| u64::from(*b))
                .sum::<u64>();
        }
        sum as f64 / (w * h) as f64
    }

    /// Encodes `n` frames of a live test pattern with the VA encoder. Returns each access unit
    /// with the luma mean of the source frame it came from.
    fn va_encode(w: u32, h: u32, n: usize, key_at: usize) -> Vec<(EncodedFrame, f64)> {
        use crate::capture::test_source::test_pattern;
        use gstreamer_video::prelude::*;
        gst_init().expect("gst init");
        let (tx, rx) = std::sync::mpsc::channel::<EncodedFrame>();
        let enc = Arc::new(
            Encoder::start_with(
                Override::Vaapi,
                EncoderConfig {
                    width: w,
                    height: h,
                    fps: 60,
                    bitrate: 8_000_000,
                    layer: crate::media::encoder::Layer::High,
                },
                move |f| {
                    let _ = tx.send(f);
                },
            )
            .expect("encoder"),
        );
        let means = Arc::new(Mutex::new(Vec::<(i64, f64)>::new()));
        let (enc2, means2) = (enc.clone(), means.clone());
        let cap = test_pattern(
            w,
            h,
            60,
            false,
            "ball",
            Box::new(move |frame, t| {
                let idx = {
                    let mut g = means2.lock().expect("means");
                    if g.len() >= n {
                        return;
                    }
                    let Ok(vf) = gst_video::VideoFrameRef::from_buffer_ref_readable(
                        frame.buffer.as_ref(),
                        &frame.info,
                    ) else {
                        return;
                    };
                    let stride = vf.plane_stride()[0] as usize;
                    let m = luma_mean(
                        vf.plane_data(0).expect("plane"),
                        stride,
                        w as usize,
                        h as usize,
                    );
                    g.push((t, m));
                    g.len() - 1
                };
                if idx == key_at {
                    enc2.force_keyframe();
                }
                enc2.push(frame.clone(), t);
            }),
        )
        .expect("test pattern");
        let deadline = Instant::now() + Duration::from_secs(30);
        while means.lock().expect("means").len() < n && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(700));
        drop(cap);
        drop(enc);
        let means = means.lock().expect("means").clone();
        rx.try_iter()
            .map(|f| {
                let m = means
                    .iter()
                    .find(|(t, _)| *t == f.capture_time)
                    .map(|(_, m)| *m)
                    .expect("capture_time maps to a source frame");
                (f, m)
            })
            .collect()
    }

    struct Run {
        sizes: Vec<(u32, u32, u32, u32)>,
        means: Vec<f64>,
        calls_with_frame: usize,
        max_ms: f64,
        mean_ms: f64,
    }

    fn run_decoder(ov: DecOverride, aus: &[(EncodedFrame, f64)]) -> (Run, DecBackend) {
        let mut dec = Decoder::with_override(ov).expect("decoder");
        let backend = dec.backend();
        let mut run = Run {
            sizes: vec![],
            means: vec![],
            calls_with_frame: 0,
            max_ms: 0.0,
            mean_ms: 0.0,
        };
        let mut total = 0.0;
        for (i, (au, _)) in aus.iter().enumerate() {
            let t = Instant::now();
            let before = run.means.len();
            dec.decode(&au.data, |f| {
                assert_eq!(f.data.len(), (f.stride * f.rows * 3 / 2) as usize);
                run.sizes.push((f.w, f.h, f.stride, f.rows));
                run.means.push(luma_mean(
                    &f.data,
                    f.stride as usize,
                    f.w as usize,
                    f.h as usize,
                ));
            })
            .unwrap_or_else(|e| panic!("decode of AU {i} failed: {e:#}"));
            run.calls_with_frame += usize::from(run.means.len() > before);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            total += ms;
            run.max_ms = run.max_ms.max(ms);
        }
        run.mean_ms = total / aus.len().max(1) as f64;
        (run, backend)
    }

    fn roundtrip_case(w: u32, h: u32, n: usize) {
        let aus = va_encode(w, h, n, 30);
        assert!(aus.len() >= n * 2 / 3, "only {} AUs", aus.len());
        assert!(aus[0].0.keyframe, "first AU is an IDR");
        assert!(
            aus.iter().filter(|a| a.0.keyframe).count() >= 2,
            "forced keyframe missing"
        );
        let (va, vb) = run_decoder(DecOverride::Vaapi, &aus);
        assert_eq!(vb, DecBackend::Vaapi, "VA decoder was not used");
        let (sw, _) = run_decoder(DecOverride::OpenH264, &aus);
        assert_eq!(va.means.len(), aus.len(), "VA must emit 1 picture per AU");
        assert_eq!(sw.means.len(), aus.len());
        let mut worst_src = 0f64;
        let mut worst_sw = 0f64;
        for (i, (_, src)) in aus.iter().enumerate() {
            assert_eq!(va.sizes[i].0, w);
            assert_eq!(va.sizes[i].1, h);
            assert_eq!(va.sizes[i].2, w, "stride");
            assert!(va.sizes[i].3 >= h, "rows");
            assert!((4.0..250.0).contains(&va.means[i]), "mean {}", va.means[i]);
            worst_src = worst_src.max((va.means[i] - src).abs());
            worst_sw = worst_sw.max((va.means[i] - sw.means[i]).abs());
        }
        println!(
            "{w}x{h} | AUs {:3} | VA out {:3} (calls w/ frame {:3}) | SW out {:3} | max|d src| {worst_src:5.2} | max|d SW| {worst_sw:5.2} | VA {:.2} ms avg {:.2} max | SW {:.2} ms avg",
            aus.len(),
            va.means.len(),
            va.calls_with_frame,
            sw.means.len(),
            va.mean_ms,
            va.max_ms,
            sw.mean_ms
        );
        assert!(worst_src < 8.0, "VA mean vs source: {worst_src}");
        assert!(worst_sw < 3.0, "VA mean vs software: {worst_sw}");
    }

    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_decode_roundtrip() {
        println!("size      | AUs | VA out | SW out | luma deltas | decode ms");
        roundtrip_case(1280, 720, 60);
        roundtrip_case(1920, 1080, 60);
    }

    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_decode_resolution_change() {
        let a = va_encode(1280, 720, 20, 1000);
        let b = va_encode(640, 360, 20, 1000);
        let mut dec = Decoder::with_override(DecOverride::Vaapi).expect("decoder");
        assert_eq!(dec.backend(), DecBackend::Vaapi);
        let mut sizes = Vec::new();
        for (au, _) in a.iter().chain(b.iter()) {
            dec.decode(&au.data, |f| {
                assert_eq!(f.data.len(), (f.stride * f.rows * 3 / 2) as usize);
                sizes.push((f.w, f.h));
            })
            .expect("decode");
        }
        assert_eq!(sizes.len(), a.len() + b.len());
        assert_eq!(sizes[0], (1280, 720));
        assert_eq!(*sizes.last().expect("frames"), (640, 360));
        assert_eq!(dec.backend(), DecBackend::Vaapi, "must not fall back");
        println!(
            "resolution change ok: {} frames at 1280x720 then {} at 640x360",
            sizes.iter().filter(|s| s.0 == 1280).count(),
            sizes.iter().filter(|s| s.0 == 640).count()
        );
    }

    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_decode_garbage_never_panics_and_recovers() {
        let aus = va_encode(640, 360, 15, 1000);
        let mut dec = Decoder::with_override(DecOverride::Vaapi).expect("decoder");
        // P-slice before any keyframe: must be an error (so the caller asks for an IDR).
        assert!(
            dec.decode(&[0, 0, 0, 1, 0x41, 0x9a, 0, 0x10, 0x20], |_| {})
                .is_err()
        );
        for n in 0..8u8 {
            let junk: Vec<u8> = (0..300u32)
                .map(|i| (i as u8).wrapping_mul(n | 1).wrapping_add(n))
                .collect();
            let _ = dec.decode(&junk, |_| {});
            let _ = dec.decode(&[0, 0, 0, 1, 0x65, n, 1, 2, 3, 4, 5, 6], |_| {});
        }
        // A real stream afterwards decodes (on VA, or on the software fallback).
        let mut got = 0;
        for (au, _) in &aus {
            let _ = dec.decode(&au.data, |_| got += 1);
        }
        println!(
            "after garbage: {got}/{} pictures, backend {:?}",
            aus.len(),
            dec.backend()
        );
        assert!(got >= aus.len() - 1, "stream did not recover: {got}");
    }

    // -----------------------------------------------------------------------------------------
    // Buffered (delaying) streams
    // -----------------------------------------------------------------------------------------

    const BW: u32 = 640;
    const BH: u32 = 360;
    const BFPS: u32 = 30;

    /// Source luma of frame `i`: constant per frame, distinct from its neighbours.
    fn src_luma(i: usize) -> u8 {
        16 + (3 * i as u32 % 220) as u8
    }

    fn flat_nv12(i: usize) -> gst::Buffer {
        let mut d = vec![src_luma(i); (BW * BH) as usize];
        d.extend([128u8, 128].repeat((BW * BH / 4) as usize));
        gst::Buffer::from_mut_slice(d)
    }

    /// Pulls every access unit (decode order) out of `appsink` until EOS.
    fn pull_aus(sink: &gst_app::AppSink) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(10)) {
            if let Some(b) = s.buffer().and_then(|b| b.map_readable().ok()) {
                out.push(b.as_slice().to_vec());
            }
        }
        out
    }

    fn appsink_of(p: &gst::Pipeline) -> gst_app::AppSink {
        p.by_name("out")
            .expect("appsink")
            .downcast::<gst_app::AppSink>()
            .expect("AppSink")
    }

    /// `n` flat frames through the OpenH264 encoder, muxed into an MP4 and demuxed back to
    /// access units, like the clip player reads a file.
    fn mp4_demuxed_aus(n: usize) -> Vec<Vec<u8>> {
        gst_init().expect("gst");
        let dir = std::env::temp_dir().join(format!("instscreen-dec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("clip.mp4");
        let (tx, rx) = std::sync::mpsc::channel::<EncodedFrame>();
        let enc = Encoder::start_with(
            Override::Software,
            EncoderConfig {
                width: BW,
                height: BH,
                fps: BFPS,
                bitrate: 2_000_000,
                layer: crate::media::encoder::Layer::High,
            },
            move |f| {
                let _ = tx.send(f);
            },
        )
        .expect("encoder");
        let mux = gst::parse::launch(&format!(
            "appsrc name=src format=time is-live=false ! h264parse ! mp4mux ! filesink location={}",
            path.display()
        ))
        .expect("mux")
        .downcast::<gst::Pipeline>()
        .expect("pipeline");
        let src = mux
            .by_name("src")
            .expect("appsrc")
            .downcast::<gst_app::AppSrc>()
            .expect("AppSrc");
        src.set_caps(Some(
            &gst::Caps::builder("video/x-h264")
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .field("framerate", gst::Fraction::new(BFPS as i32, 1))
                .build(),
        ));
        mux.set_state(gst::State::Playing).expect("playing");
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, BW, BH)
            .fps(gst::Fraction::new(BFPS as i32, 1))
            .build()
            .expect("info");
        let step = 10_000_000i64 / i64::from(BFPS);
        let dur = 1_000_000_000 / u64::from(BFPS);
        for i in 0..n {
            if i % BFPS as usize == 0 {
                enc.force_keyframe();
            }
            let frame = crate::gst::Frame::system(flat_nv12(i), info.clone()).expect("frame");
            enc.push(frame, 1_000_000 + i as i64 * step);
            let f = rx.recv_timeout(Duration::from_secs(10)).expect("encoded");
            let mut buf = gst::Buffer::from_slice(f.data.to_vec());
            {
                let b = buf.get_mut().expect("buffer");
                let t = gst::ClockTime::from_nseconds(i as u64 * dur);
                b.set_pts(t);
                b.set_dts(t);
                b.set_duration(gst::ClockTime::from_nseconds(dur));
            }
            src.push_buffer(buf).expect("push");
        }
        src.end_of_stream().expect("eos");
        let msg = mux.bus().expect("bus").timed_pop_filtered(
            gst::ClockTime::from_seconds(10),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        assert!(
            matches!(
                msg.as_ref().map(|m| m.view()),
                Some(gst::MessageView::Eos(_))
            ),
            "mux failed: {msg:?}"
        );
        let _ = mux.set_state(gst::State::Null);
        drop(enc);
        let demux = gst::parse::launch(&format!(
            "filesrc location={} ! qtdemux ! h264parse config-interval=-1 ! \
             video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=out sync=false",
            path.display()
        ))
        .expect("demux")
        .downcast::<gst::Pipeline>()
        .expect("pipeline");
        let sink = appsink_of(&demux);
        demux.set_state(gst::State::Playing).expect("playing");
        let aus = pull_aus(&sink);
        let _ = demux.set_state(gst::State::Null);
        let _ = std::fs::remove_dir_all(&dir);
        aus
    }

    /// `n` flat frames through `vah264enc` with B-frames, access units in decode order.
    fn bframe_aus(n: usize, bframes: u32, profile: &str) -> Vec<Vec<u8>> {
        gst_init().expect("gst");
        let p = gst::parse::launch(&format!(
            "appsrc name=src format=time caps=video/x-raw,format=NV12,width={BW},height={BH},framerate={BFPS}/1 ! \
             vah264enc b-frames={bframes} ref-frames=2 key-int-max=30 cabac=false rate-control=cqp ! \
             h264parse config-interval=-1 ! \
             video/x-h264,stream-format=byte-stream,alignment=au,profile={profile} ! \
             appsink name=out sync=false"
        ))
        .expect("enc pipeline")
        .downcast::<gst::Pipeline>()
        .expect("pipeline");
        let src = p
            .by_name("src")
            .expect("appsrc")
            .downcast::<gst_app::AppSrc>()
            .expect("AppSrc");
        let sink = appsink_of(&p);
        p.set_state(gst::State::Playing).expect("playing");
        let pusher = std::thread::spawn(move || {
            let dur = 1_000_000_000 / u64::from(BFPS);
            for i in 0..n {
                let mut b = flat_nv12(i);
                if let Some(m) = b.get_mut() {
                    m.set_pts(gst::ClockTime::from_nseconds(i as u64 * dur));
                    m.set_duration(gst::ClockTime::from_nseconds(dur));
                }
                if src.push_buffer(b).is_err() {
                    return;
                }
            }
            let _ = src.end_of_stream();
        });
        let aus = pull_aus(&sink);
        let _ = pusher.join();
        let _ = p.set_state(gst::State::Null);
        aus
    }

    struct Buffered {
        pictures: Vec<f64>,
        max_lag: usize,
        own_calls: usize,
        avg_ms: f64,
        first_ms: f64,
        backend: DecBackend,
    }

    /// Feeds `aus` one by one, then flushes. Tracks the in/out lag after every call.
    fn feed_buffered(aus: &[Vec<u8>]) -> Buffered {
        let mut dec = Decoder::with_override(DecOverride::Vaapi).expect("decoder");
        let mut r = Buffered {
            pictures: vec![],
            max_lag: 0,
            own_calls: 0,
            avg_ms: 0.0,
            first_ms: 0.0,
            backend: dec.backend(),
        };
        let mut total = 0.0;
        for (i, au) in aus.iter().enumerate() {
            let before = r.pictures.len();
            let t = Instant::now();
            let res = dec.decode(au, |f| {
                r.pictures.push(luma_mean(
                    &f.data,
                    f.stride as usize,
                    f.w as usize,
                    f.h as usize,
                ));
            });
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            if i == 0 {
                r.first_ms = ms;
            }
            total += ms;
            res.unwrap_or_else(|e| panic!("decode of AU {i} failed: {e:#}"));
            r.own_calls += usize::from(r.pictures.len() > before);
            r.max_lag = r.max_lag.max((i + 1).saturating_sub(r.pictures.len()));
        }
        dec.flush(|f| {
            r.pictures.push(luma_mean(
                &f.data,
                f.stride as usize,
                f.w as usize,
                f.h as usize,
            ));
        })
        .expect("flush");
        r.avg_ms = total / aus.len().max(1) as f64;
        r.backend = dec.backend();
        r
    }

    fn check_order(r: &Buffered, label: &str) {
        for (i, m) in r.pictures.iter().enumerate() {
            let want = f64::from(src_luma(i));
            assert!(
                (m - want).abs() < 6.0,
                "{label}: picture {i} luma {m} want {want}"
            );
        }
    }

    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn va_smoke_decode_buffered_stream() {
        println!(
            "stream            | AUs | pics | max lag | own-call % | fallback | first ms | avg ms"
        );
        let mut rows = Vec::new();
        let mp4 = mp4_demuxed_aus(90);
        assert!(mp4.len() >= 80, "demuxed only {} AUs", mp4.len());
        let r = feed_buffered(&mp4);
        check_order(&r, "mp4");
        rows.push(("mp4 (openh264)", mp4.len(), r));
        for (label, b, prof) in [
            ("vah264enc B=2 main", 2, "main"),
            ("vah264enc B=1 main", 1, "main"),
        ] {
            let aus = bframe_aus(90, b, prof);
            assert!(aus.len() >= 80, "{label}: encoded only {} AUs", aus.len());
            let r = feed_buffered(&aus);
            check_order(&r, label);
            rows.push((label, aus.len(), r));
        }
        // Live 1:1 low-latency stream: every call must return its own picture.
        let live = va_encode(1280, 720, 60, 1000);
        let live_aus: Vec<Vec<u8>> = live.iter().map(|(f, _)| f.data.to_vec()).collect();
        let r = feed_buffered(&live_aus);
        assert!(
            r.own_calls * 100 >= live_aus.len() * 95,
            "live latency: only {}/{} calls returned a picture",
            r.own_calls,
            live_aus.len()
        );
        rows.push(("live va 720p 1:1", live_aus.len(), r));
        for (label, aus, r) in &rows {
            println!(
                "{label:<17} | {aus:3} | {:4} | {:7} | {:10.0} | {:8} | {:8.1} | {:.2}",
                r.pictures.len(),
                r.max_lag,
                100.0 * r.own_calls as f64 / *aus as f64,
                r.backend != DecBackend::Vaapi,
                r.first_ms,
                r.avg_ms
            );
            assert_eq!(r.backend, DecBackend::Vaapi, "{label}: fell back");
            assert_eq!(r.pictures.len(), *aus, "{label}: pictures in != out");
        }
    }
}
