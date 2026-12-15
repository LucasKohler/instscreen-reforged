//! Native viewer: H.264 (Annex B) -> NV12 in memory, via the Microsoft Media Foundation decoder.
//!
//! Two engines behind one API (aligned with the Linux VA-API/OpenH264 twin):
//! - DXVA: the Microsoft H.264 decoder MFT driven through a D3D11 hardware device and its
//!   `IMFDXGIDeviceManager`. Output samples must be DXGI surfaces; each surface is copied
//!   into a reusable staging texture (`CopySubresourceRegion`, respecting the returned
//!   subresource index) and mapped to RAM. A picture only counts as accelerated when the
//!   MFT demonstrably handed back a D3D11 texture — never on init or selection alone.
//! - Software: the same MFT with no D3D11 manager, decoding straight into memory buffers.
//!
//! Both engines honor the stream-info flags: an input sample is only reused when
//! `MFT_INPUT_STREAM_DOES_NOT_ADDREF` says the MFT will not retain it (otherwise a
//! fresh sample per AU), and output samples are client-supplied unless
//! `MFT_OUTPUT_STREAM_PROVIDES_SAMPLES` says the MFT allocates them itself
//! (`CAN_PROVIDE_SAMPLES` alone keeps the client path). The DXVA staging size is
//! derived from `RowPitch` times the verified staging height, never `DepthPitch`.
//!
//! DXVA decode-cost evidence (1.4): `ProcessOutput` only proves GPU submission — under
//! load it returns in ~0.5–2 ms while completion lands at the staging `Map` (18–22 ms),
//! so the ProcessOutput duration is NOT the DXVA decode sample. Instead one D3D11 event
//! query is inserted in the command stream right after `ProcessOutput` returns the
//! surface, BEFORE the staging copy is enqueued, and the copy+flush are issued next;
//! only then is the event polled (bounded) before the staging `Map`: the sample is the
//! span from the `ProcessOutput` start until the event signals completion of the
//! submitted decode work (see `DecodeCostOrigin::DxvaGpuCompletion` in
//! `media::decoder`). Enqueueing the copy before polling is load-bearing, not cosmetic:
//! on the RTX 4070 Ti bench polling an event flushed ahead of any copy observed
//! 148–163 ms per frame at <2 ms readback and ~7 fps — the wait was measuring driver
//! progress starved of the very command that drives it, not decode work. With `End`
//! ordered ahead of the copy in the stream, the event still precedes every readback
//! command, so no copy/`Map`/presentation time is inside the sample, while the copy's
//! own submission guarantees the decode pipeline is actually driven before anyone
//! waits. No query, a timeout or an API error yields no sample for that picture, never
//! the fast submission time and never the wait's own elapsed time dressed up as a
//! duration; the evidence gate (see `DxvaEvidence`) also stops polling after such a
//! failure instead of re-buying the bounded wait on every following frame, so an
//! incompatible or wedged query cannot recreate a per-frame stall — delivery continues
//! through the staging `Map` exactly as it did before this evidence existed, with the
//! absence of a sample reported as `Unavailable`, distinct from a measured fast decode.
//! Entering that absence (timeout into cooldown, hard error into dead) also invalidates
//! the retained decode window: the snapshot and `latest_decode_sample` stop publishing
//! the previous valid series as current until the next observed completion starts a
//! fresh window (the lifetime sample sequence is not reset, and no sample is fabricated
//! in its place; transfer metrics are untouched — see
//! `DecMetricsTracker::invalidate_decode_window` in `media::decoder`).
//! The MF software engine decodes synchronously inside `ProcessOutput`, so its sample
//! remains that call (plus that AU's own `ProcessInput`, credited only to the picture
//! whose returned token is the input's owner token -- never FIFO to the first drained
//! picture, which may belong to a previous AU).
//!
//! If DXVA is refused at init, or its output stops being a DXGI surface mid-stream, the
//! decoder falls back to the software engine for good and returns an error for the access
//! unit in hand, so the caller goes back to asking for an IDR (cancellation semantics of
//! the caller's loop are untouched: `decode` stays a single synchronous call per AU).

pub(crate) use crate::media::decoder::*;

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

use crate::encoder::MfGuard;
use crate::gpu::Gpu;
use crate::media::vdec::copy_nv12_staging;

/// Output geometry negotiated with the MFT: coded size (what surfaces are allocated at)
/// plus the visible crop (the aperture, when the stream carries one).
struct OutFormat {
    w: u32,
    h: u32,
    coded_w: u32,
    coded_h: u32,
    stride: u32,
    rows: u32,
    out_size: u32,
    /// `dwFlags` from `GetInputStreamInfo` (`MFT_INPUT_STREAM_INFO`, raw bits).
    in_flags: u32,
    /// `dwFlags` from `GetOutputStreamInfo` (`MFT_OUTPUT_STREAM_INFO`, raw bits).
    out_flags: u32,
}

impl OutFormat {
    /// True only when the MFT promises not to retain input samples
    /// (`MFT_INPUT_STREAM_DOES_NOT_ADDREF`): the one case where rewriting the
    /// cached input sample after `ProcessInput` returns is contract-safe.
    fn input_may_reuse(&self) -> bool {
        input_may_reuse_sample(self.in_flags)
    }

    /// True when the MFT allocates output samples itself
    /// (`MFT_OUTPUT_STREAM_PROVIDES_SAMPLES`); the client must pass none and
    /// must not build a surface pool the MFT will never write into.
    fn output_provides_samples(&self) -> bool {
        output_provides_samples(self.out_flags)
    }

    /// Inverse of `output_provides_samples`. `CAN_PROVIDE_SAMPLES` alone does
    /// not appear here: it merely permits the MFT to provide samples, so the
    /// client-supplied sample/pool path stays in effect.
    fn client_supplies_output(&self) -> bool {
        !self.output_provides_samples()
    }
}

/// `MFT_INPUT_STREAM_DOES_NOT_ADDREF` is the documented signal that an input
/// sample may be reused once `ProcessInput` returns. Its absence (including
/// an unknown flag word, read as 0) means the MFT may retain the sample, so
/// the next access unit needs a fresh one — in both engines.
fn input_may_reuse_sample(in_flags: u32) -> bool {
    in_flags & (MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32) != 0
}

/// `MFT_OUTPUT_STREAM_PROVIDES_SAMPLES`: the MFT allocates output samples.
fn output_provides_samples(out_flags: u32) -> bool {
    out_flags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0
}

/// Byte length of one mapped NV12 staging texture, derived only from the
/// mapping's `RowPitch` and the verified staging dimensions (`coded_w` /
/// `coded_h`): `pitch` must cover the coded width, the coded height must be
/// even, and every multiplication is checked. `DepthPitch` is deliberately
/// not consulted — for a 2D texture it does not bound the mapped buffer, so
/// comparing the derived size against it would reject valid mappings (and
/// trusting a large one would license overreads). Safe only where the caller
/// retains the NV12 type and this geometry: here the staging texture is
/// created at the verified source dimensions and re-described before its
/// height is trusted (see `DxvaDecoder::copy_surface`).
fn staging_nv12_len(pitch: usize, coded_w: u32, coded_h: u32) -> Result<usize> {
    if coded_w == 0 || coded_h == 0 {
        bail!("DXVA: staging NV12 sem geometria codificada válida");
    }
    if !coded_h.is_multiple_of(2) {
        bail!("DXVA: altura codificada ímpar {coded_h} em textura NV12");
    }
    if pitch < coded_w as usize {
        bail!("DXVA: RowPitch {pitch} menor que a largura codificada {coded_w}");
    }
    let eff_h = coded_h as usize;
    let y_len = pitch
        .checked_mul(eff_h)
        .ok_or_else(|| anyhow!("DXVA: pitch x altura NV12 transbordou"))?;
    let uv_len = pitch
        .checked_mul(eff_h / 2)
        .ok_or_else(|| anyhow!("DXVA: pitch x altura UV transbordou"))?;
    y_len
        .checked_add(uv_len)
        .ok_or_else(|| anyhow!("DXVA: tamanho NV12 derivado transbordou"))
}

/// Finds the NV12 output type, selects it, and reads back the resulting geometry.
/// Fails when the MFT offers no NV12 output at all.
fn select_output(mft: &IMFTransform) -> Result<OutFormat> {
    unsafe {
        for i in 0.. {
            let t = mft
                .GetOutputAvailableType(0, i)
                .map_err(|_| anyhow!("decoder sem saída NV12"))?;
            if t.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default() != MFVideoFormat_NV12 {
                continue;
            }
            mft.SetOutputType(0, &t, 0)?;
            let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let (mut coded_w, mut coded_h) = ((size >> 32) as u32, size as u32);
            let stride = t
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|s| s as i32)
                .unwrap_or(0)
                .unsigned_abs();
            let rows = coded_h;
            let (mut w, mut h) = (coded_w, coded_h);
            let mut area = MFVideoArea::default();
            if t.GetBlob(
                &MF_MT_MINIMUM_DISPLAY_APERTURE,
                std::slice::from_raw_parts_mut(
                    &mut area as *mut _ as *mut u8,
                    std::mem::size_of::<MFVideoArea>(),
                ),
                None,
            )
            .is_ok()
                && area.Area.cx > 0
                && area.Area.cy > 0
            {
                (w, h) = (area.Area.cx as u32, area.Area.cy as u32);
            }
            if coded_w == 0 {
                coded_w = stride;
            }
            if coded_h == 0 {
                coded_h = rows;
            }
            if w == 0 || h == 0 || coded_w == 0 || coded_h == 0 {
                return Err(anyhow!("decoder sem geometria NV12 válida"));
            }
            let out_info = mft.GetOutputStreamInfo(0).ok();
            let out_size = out_info.as_ref().map(|i| i.cbSize).unwrap_or(0);
            let out_flags = out_info.as_ref().map(|i| i.dwFlags).unwrap_or(0);
            // Unknown input flags read as 0, which the helpers treat as
            // "may retain" (fresh sample) — the safe direction. The output
            // flag word comes from the same query as `cbSize` above; 0 keeps
            // the client-supplied sample path this code has always used.
            let mut in_info = MFT_INPUT_STREAM_INFO::default();
            let in_flags = if mft.GetInputStreamInfo(0, &mut in_info).is_ok() {
                in_info.dwFlags
            } else {
                0
            };
            return Ok(OutFormat {
                w,
                h,
                coded_w,
                coded_h,
                stride: if stride == 0 { coded_w } else { stride },
                rows,
                out_size,
                in_flags,
                out_flags,
            });
        }
        unreachable!()
    }
}

enum Engine {
    Dxva(Box<DxvaDecoder>),
    Soft(Box<SoftDecoder>),
}

pub struct Decoder {
    engine: Engine,
    pool: Nv12Pool,
    metrics: DecMetricsTracker,
    /// Next submitter token for legacy `decode` calls (see
    /// `decode_tagged`): monotonic, never 0.
    next_au_token: u64,
}

/// Bounds for the MFT twins' pending-submit tracking (R5): far
/// above any reorder/DPB depth at any sane cadence, and an age
/// bound past which an emerging picture was idle-waiting, not
/// decode -- either way its token simply never resolves.
const MF_AU_MAX_IN_FLIGHT: usize = 512;
const MF_AU_MAX_AGE: Duration = Duration::from_secs(10);

impl Decoder {
    /// Call on a thread with COM initialized.
    pub fn new() -> Result<Self> {
        Self::with_override(DecOverride::from_env())
    }

    /// Like [`Decoder::new`] with an explicit backend override (tests, smoke runs). A DXVA
    /// refusal at init lands on the software engine, never on an error.
    pub(crate) fn with_override(ov: DecOverride) -> Result<Self> {
        let pool: Nv12Pool = Arc::new(Mutex::new(Vec::with_capacity(4)));
        let want = select_backend(ov, Some(DecBackend::Dxva), DecBackend::MfSoftware);
        let (engine, metrics) = match want {
            DecBackend::Dxva => match DxvaDecoder::new() {
                Ok(dx) => (
                    Engine::Dxva(Box::new(dx)),
                    DecMetricsTracker::new(DecBackend::Dxva, Some(DecBackend::Dxva)),
                ),
                Err(e) => {
                    eprintln!(
                        "[decoder] DXVA/D3D11 indisponível: {e:#}; usando Media Foundation (software)"
                    );
                    let mut m =
                        DecMetricsTracker::new(DecBackend::MfSoftware, Some(DecBackend::Dxva));
                    m.note_fallback(DecBackend::MfSoftware);
                    (Engine::Soft(Box::new(SoftDecoder::new()?)), m)
                }
            },
            _ => (
                Engine::Soft(Box::new(SoftDecoder::new()?)),
                DecMetricsTracker::new(DecBackend::MfSoftware, None),
            ),
        };
        let current = match engine {
            Engine::Dxva(_) => DecBackend::Dxva,
            Engine::Soft(_) => DecBackend::MfSoftware,
        };
        eprintln!("[decoder] {}", current.display_name());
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
            Engine::Dxva(_) => DecBackend::Dxva,
            Engine::Soft(_) => DecBackend::MfSoftware,
        }
    }

    /// Effective backend plus bounded transfer accounting (download vs plane copy).
    pub(crate) fn metrics(&self) -> DecMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Newest valid decode-cost sample as `(seq, cost)` (see
    /// `DecMetricsTracker::latest_decode_sample`); twin of the Linux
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

    /// Feeds one access unit; calls `on_frame` for every picture that comes out. An `Err`
    /// means the stream is damaged, has not started at a keyframe, or the accelerated
    /// engine was just abandoned for software: the caller should request an IDR.
    #[cfg_attr(not(test), allow(dead_code))] // legacy callers/tests; the viewer uses decode_tagged (R5)
    pub fn decode(&mut self, au: &[u8], mut on_frame: impl FnMut(Nv12)) -> Result<()> {
        self.decode_tagged(au, None, |f, _out| on_frame(f))
    }

    /// [`decode`](Self::decode) with submitter-token tagging (R5):
    /// `token` (generated by the caller at submit, or allocated
    /// here when `None`) is stamped on the input sample and handed
    /// back on each output picture that carries it through the
    /// MFT, resolved against the pending submits still recorded
    /// at that output -- with that picture's own decode-cost
    /// sample (see [`DecodedOutput`]). Zero, one or many pictures
    /// per call, delayed or reordered emergence, failure (the
    /// `Err`/fallback path drops the engine and its pending set
    /// with it) and flush all keep the same rule: identity and
    /// cost come from the effective output, never from the
    /// releasing submit. Certification note: this relies on the
    /// MFT preserving input sample times on its outputs (the
    /// Linux VA twin relies on PTS the same way); where times
    /// are not preserved the output token never resolves and no
    /// identity is credited -- verify on DXVA/MF hardware via
    /// the decoder smoke tests.
    pub fn decode_tagged(
        &mut self,
        au: &[u8],
        token: Option<u64>,
        on_frame: impl FnMut(Nv12, DecodedOutput),
    ) -> Result<()> {
        let token = match token {
            Some(t) => t,
            None => self.alloc_token(),
        };
        self.decode_with_token(au, token, on_frame)
    }

    fn decode_with_token(
        &mut self,
        au: &[u8],
        token: u64,
        mut on_frame: impl FnMut(Nv12, DecodedOutput),
    ) -> Result<()> {
        match &mut self.engine {
            Engine::Soft(s) => s.decode(au, token, &self.pool, &mut self.metrics, &mut on_frame),
            Engine::Dxva(dx) => {
                match dx.decode(au, token, &self.pool, &mut self.metrics, &mut on_frame) {
                    DxvaOutcome::Done => Ok(()),
                    DxvaOutcome::Err(e) => Err(e),
                    DxvaOutcome::GiveUp(e) => {
                        eprintln!(
                            "[decoder] DXVA/D3D11 falhou durante o uso ({e:#}); usando Media Foundation (software)"
                        );
                        self.metrics.note_fallback(DecBackend::MfSoftware);
                        self.engine = Engine::Soft(Box::new(SoftDecoder::new()?));
                        Err(e)
                    }
                }
            }
        }
    }
}

fn low_latency(mft: &IMFTransform) {
    // CRITICAL for glass-to-glass latency: CLSID_MSH264DecoderMFT buffers 4-16 frames
    // (66-267 ms) unless MF_LOW_LATENCY is set on the MFT's own IMFAttributes BEFORE
    // SetInputType/SetOutputType (ICodecAPI alone is ignored on several Windows builds).
    unsafe {
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }
    }
    if let Ok(c) = mft.cast::<ICodecAPI>() {
        crate::encoder::set_codec(
            &c,
            &CODECAPI_AVLowLatencyMode,
            crate::encoder::var_bool(true),
        );
    }
}

fn set_input_h264(mft: &IMFTransform) -> Result<()> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mft.SetInputType(0, &t, 0)?;
        Ok(())
    }
}

/// Fills an input sample with one AU and returns it ready for `ProcessInput`.
/// The accept/drain dance around `ProcessInput` stays in each engine, where
/// the draining differs. With `may_reuse` false (the MFT may retain samples:
/// no `MFT_INPUT_STREAM_DOES_NOT_ADDREF`) a fresh sample is allocated per AU
/// and never cached, so rewriting it can never corrupt a retained slice.
fn fill_input_sample(
    cache: &mut Option<(IMFSample, IMFMediaBuffer, u32)>,
    au: &[u8],
    may_reuse: bool,
) -> Result<IMFSample> {
    unsafe {
        let need = (au.len() as u32).max(1);
        if !may_reuse {
            *cache = None;
        }
        let (sample, buf) = match cache {
            Some((s, b, cap)) if *cap >= need => (s.clone(), b.clone()),
            _ => {
                let cap = need.next_power_of_two().max(64 * 1024);
                let b = MFCreateMemoryBuffer(cap)?;
                let s = MFCreateSample()?;
                s.AddBuffer(&b)?;
                if may_reuse {
                    *cache = Some((s.clone(), b.clone(), cap));
                }
                (s, b)
            }
        };
        let mut ptr = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None)?;
        if !ptr.is_null() && !au.is_empty() {
            std::ptr::copy_nonoverlapping(au.as_ptr(), ptr, au.len());
        }
        buf.Unlock()?;
        buf.SetCurrentLength(au.len() as u32)?;
        Ok(sample)
    }
}

// ---------------------------------------------------------------------------------------------
// Software engine: the original no-manager path, decoding into memory buffers.
// ---------------------------------------------------------------------------------------------

struct SoftDecoder {
    // Field order = drop order: MFT and buffers release BEFORE `_mf` calls MFShutdown().
    mft: IMFTransform,
    in_sample: Option<(IMFSample, IMFMediaBuffer, u32)>,
    out_sample: Option<(IMFSample, IMFMediaBuffer, u32)>,
    fmt: OutFormat,
    /// Pending submits awaiting their picture, keyed by the
    /// token stamped as the input sample time (R5; see
    /// `AuPendingTracker` in `media::decoder`).
    au_pending: AuPendingTracker,
    _mf: MfGuard,
}

/// One `ProcessInput` cost bound to its OWNER token (R6): the
/// submitter token stamped on the input sample. A drain may
/// release pictures of EARLIER submits before the owner's own
/// picture emerges; the input cost belongs solely to the
/// picture whose returned (resolved) token is the owner --
/// never inferred by drain order (FIFO) onto a previous AU.
#[derive(Clone, Copy, Debug)]
struct InputCostPending {
    token: u64,
    cost: Duration,
}

/// Drains the pending input credit token-exactly: `charge`
/// adds the input cost only when the picture's resolved token
/// is the owner token (spending the credit once); pictures of
/// other submits -- or with no resolved token, where the owner
/// cannot be isolated -- keep their measured output cost only
/// and the credit stays pending for the owner's picture. A
/// credit still pending when the drain ends is dropped with
/// the drain (never carried onto a later call's picture).
#[derive(Clone, Copy, Debug)]
struct InputCostCredit {
    pending: Option<InputCostPending>,
}

impl InputCostCredit {
    fn new(pending: Option<InputCostPending>) -> Self {
        Self { pending }
    }

    fn charge(&mut self, resolved_token: Option<u64>, decode_segment: Duration) -> Duration {
        match self.pending {
            Some(p) if resolved_token == Some(p.token) => {
                self.pending = None;
                decode_segment + p.cost
            }
            _ => decode_segment,
        }
    }
}

impl SoftDecoder {
    fn new() -> Result<Self> {
        unsafe {
            let mf = MfGuard::init()?;
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("decoder H.264 do Windows indisponível")?;
            low_latency(&mft);
            set_input_h264(&mft)?;
            let fmt = select_output(&mft)?;
            eprintln!(
                "[decoder] MF software: flags MFT entrada=0x{:x} saida=0x{:x}",
                fmt.in_flags, fmt.out_flags
            );
            let mut d = Self {
                mft,
                in_sample: None,
                out_sample: None,
                fmt,
                au_pending: AuPendingTracker::new(MF_AU_MAX_IN_FLIGHT, MF_AU_MAX_AGE),
                _mf: mf,
            };
            d.begin()?;
            Ok(d)
        }
    }

    fn begin(&mut self) -> Result<()> {
        unsafe {
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(())
        }
    }

    fn decode(
        &mut self,
        au: &[u8],
        token: u64,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12, DecodedOutput),
    ) -> Result<()> {
        unsafe {
            let may_reuse = self.fmt.input_may_reuse();
            let sample = fill_input_sample(&mut self.in_sample, au, may_reuse)?;
            // AU identity transport (R5): stamp the submitter token
            // as the sample time and record the submit BEFORE
            // ProcessInput. The token comes back via the output
            // sample's time; a sample time the MFT does not
            // preserve resolves nothing at the output (never a
            // FIFO guess).
            let _ = sample.SetSampleTime(token as i64);
            self.au_pending.record_submit(token, Instant::now());
            // Real ProcessInput cost (1.4, token-bound in R6):
            // queueing work done here must not vanish from the
            // decode segment when this same call goes on to
            // release this AU's picture, but it belongs ONLY to
            // that AU: it is credited inside the following drain
            // solely to the picture whose resolved token is this
            // submit's token. Pictures drained before it (the
            // not-accepting drain below, or earlier queued
            // submits emerging first in the final drain) keep
            // their measured output cost with no extra -- never
            // a FIFO guess at the first drained picture. If the
            // owner's picture never emerges in this drain the
            // credit is dropped with it (never charged to a
            // later call's picture).
            let input_started = Instant::now();
            let input_credit = match self.mft.ProcessInput(0, &sample, 0) {
                Ok(()) => Some(InputCostPending {
                    token,
                    cost: input_started.elapsed(),
                }),
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    self.drain(pool, metrics, on_frame, None)?;
                    let retry_started = Instant::now();
                    self.mft.ProcessInput(0, &sample, 0)?;
                    Some(InputCostPending {
                        token,
                        cost: retry_started.elapsed(),
                    })
                }
                Err(e) => return Err(e.into()),
            };
            self.drain(pool, metrics, on_frame, input_credit)
        }
    }

    fn drain(
        &mut self,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12, DecodedOutput),
        input_credit: Option<InputCostPending>,
    ) -> Result<()> {
        // Same-submit ProcessInput segment (see `decode`):
        // credited token-exactly inside the loop below, spent
        // by the owner's picture only, dropped at drain end.
        let mut input_credit = InputCostCredit::new(input_credit);
        loop {
            unsafe {
                // PROVIDES_SAMPLES: the MFT allocates the output sample, so
                // pass none and read back the returned one. Anything else
                // (including CAN_PROVIDE_SAMPLES alone) keeps the cached
                // client-supplied buffer below.
                let mut supplied_buf = None;
                let supplied = if self.fmt.client_supplies_output() {
                    let want = self.fmt.out_size.max(1);
                    let (s, b) = match &self.out_sample {
                        Some((s, b, cap)) if *cap >= want => (s.clone(), b.clone()),
                        _ => {
                            let b = MFCreateMemoryBuffer(want)?;
                            let s = MFCreateSample()?;
                            s.AddBuffer(&b)?;
                            self.out_sample = Some((s.clone(), b.clone(), want));
                            (s, b)
                        }
                    };
                    b.SetCurrentLength(0)?;
                    supplied_buf = Some(b);
                    Some(s)
                } else {
                    None
                };
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(supplied),
                    ..Default::default()
                }];
                let mut status = 0u32;
                // Decode segment for this iteration (1.4): the elapsed
                // `ProcessOutput` call (synchronous CPU decode here). It
                // becomes a decode sample only if this call actually yields
                // a picture below — NEED_MORE_INPUT/STREAM_CHANGE/error
                // iterations and sample-less successes produce none. The
                // owner's picture additionally carries the same-submit
                // `ProcessInput` segment, token-exactly (see `decode`);
                // earlier submits' pictures keep their own measured
                // output segment alone. Input filling and the plane
                // copy stay outside.
                let output_started = Instant::now();
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                let decode_segment = output_started.elapsed();
                let [o] = out;
                drop(std::mem::ManuallyDrop::into_inner(o.pEvents));
                let returned = std::mem::ManuallyDrop::into_inner(o.pSample);
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.fmt = select_output(&self.mft)?; // first IDR (or a resolution change)
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
                if self.fmt.w == 0 || self.fmt.h == 0 || self.fmt.rows == 0 {
                    continue;
                }
                // The returned sample is authoritative: under PROVIDES_SAMPLES
                // it is the only sample there is; otherwise it is the one just
                // filled (or its replacement).
                let returned_buf = match &returned {
                    Some(s) => s.GetBufferByIndex(0).ok(),
                    None => None,
                };
                // Effective-output identity (R5): this output's sample
                // time names its originating submit, resolved against
                // the pending set NOW -- a stale time on a reused
                // client sample names an already-consumed submit and
                // resolves nothing.
                let out_token = returned
                    .as_ref()
                    .and_then(|s| s.GetSampleTime().ok())
                    .and_then(|t| u64::try_from(t).ok());
                let resolved_token = self.au_pending.resolve(out_token, Instant::now());
                let read_buf = match returned_buf.or(supplied_buf) {
                    Some(b) => b,
                    None => return Err(anyhow!("decoder: ProcessOutput sem amostra")),
                };
                let mut p = std::ptr::null_mut();
                let mut len = 0u32;
                read_buf.Lock(&mut p, None, Some(&mut len))?;
                let need = (self.fmt.stride as usize) * (self.fmt.rows as usize) * 3 / 2;
                let mut plane_copy = Duration::ZERO;
                let frame = if !p.is_null() && need > 0 && len as usize >= need {
                    let mut data = pool
                        .lock()
                        .ok()
                        .and_then(|mut pool| pool.pop())
                        .unwrap_or_default();
                    data.clear();
                    let started = Instant::now();
                    data.extend_from_slice(std::slice::from_raw_parts(p, need));
                    plane_copy = started.elapsed();
                    Some(Nv12 {
                        w: self.fmt.w,
                        h: self.fmt.h,
                        stride: self.fmt.stride,
                        rows: self.fmt.rows,
                        data,
                        pool: Some(pool.clone()),
                    })
                } else {
                    None
                };
                read_buf.Unlock()?;
                if let Some(f) = frame {
                    metrics.note_frame(
                        false,
                        TransferTimings {
                            // Software decodes straight into a memory buffer: no
                            // separate download is timed, so this zero is a
                            // placeholder (the snapshot labels it Unavailable
                            // from the MfSoftware backend), not a free transfer.
                            download: Duration::ZERO,
                            plane_copy,
                        },
                    );
                    let segment = input_credit.charge(resolved_token, decode_segment);
                    let seq = metrics.note_decode_sample(segment);
                    on_frame(f, DecodedOutput::new(resolved_token, Some((seq, segment))));
                }
            }
        }
    }
}

impl Drop for SoftDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        // `mft` and `out_sample` drop right after this, before `_mf` runs MFShutdown().
    }
}

// ---------------------------------------------------------------------------------------------
// DXVA engine: same MFT with a D3D11 device manager, surfaces staged to RAM by us.
// ---------------------------------------------------------------------------------------------

enum DxvaOutcome {
    Done,
    /// This AU failed (damaged stream, pre-keyframe): the caller asks for an IDR; the
    /// DXVA engine stays in effect.
    Err(anyhow::Error),
    /// The driver refused DXVA output (init-only surfaces never materialized, a memory
    /// buffer came back, staging failed): abandon DXVA for the software engine.
    GiveUp(anyhow::Error),
}

fn give_up<E: std::fmt::Display>(e: E) -> DxvaOutcome {
    DxvaOutcome::GiveUp(anyhow!("DXVA recusado: {e}"))
}

/// Surfaces the MFT writes decoded pictures into (rotated, never reused until copied out).
const DXVA_POOL: usize = 4;

/// Bound on waiting for the per-frame completion event after the staging copy has
/// been enqueued and flushed, before the staging `Map` (see the module docs):
/// generous against slow completions (~20 ms under load), yet bounded so a wedged
/// query cannot stall the decode thread here — the staging `Map` still synchronizes
/// exactly as it did before this evidence existed. This bound is spent at most once
/// per evidence attempt: after a timeout the gate in [`DxvaEvidence`] suppresses
/// further waits (see `DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES`), so an event that
/// never signals cannot charge this wait to every frame.
const DXVA_COMPLETION_WAIT: Duration = Duration::from_millis(250);

/// Delivered pictures to skip evidence polling after one completion timeout before
/// the event is tried again: ~1 minute at 60 fps, i.e. at most one bounded retest
/// wait per minute of delivered pictures. A timeout means this query/driver pairing
/// did not signal within `DXVA_COMPLETION_WAIT` even with the staging copy flushed;
/// re-waiting on the next frame would only re-buy that stall per frame (the R2
/// finding), while never retrying would lose the genuine GPU-load signal forever
/// after one transient wedge. A hard `GetData` error is not retried at all (the gate
/// goes `Dead`, as before).
const DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES: u32 = 3600;

/// Pause between two event polls while waiting for GPU completion. Sleeping
/// (never `spin_loop`) keeps a ~20 ms completion wait from burning a core for
/// every frame; the resulting observation granularity is far below the
/// completion spans this evidence exists to distinguish.
const DXVA_COMPLETION_POLL_INTERVAL: Duration = Duration::from_micros(500);

/// `D3D11_ASYNC_GETDATA_DONOTFLUSH` bit for `GetData` polls: `0x1`.
///
/// Attempt 1 passed `0x1` believing it was `DONOTWAIT`; it is DONOTFLUSH,
/// and the mislabel hid the real hazard: with DONOTFLUSH `GetData` itself
/// must not flush, so the `End` inserted for this frame could sit in the
/// (immediate) context's command buffer — never submitted to the GPU —
/// while the poll waited for it. Progress is therefore guaranteed explicitly
/// instead: `copy_surface` enqueues the staging copy right behind the `End`
/// and then calls `Flush()`, submitting `End`+copy together, and only then
/// does polling start (with DONOTFLUSH, so repeated polls do not re-flush an
/// already-submitted buffer). Enqueueing the copy first is also what drives
/// the MFT's decode pipeline on this host (see the module docs): polling a
/// merely flushed `End` ahead of any copy measured 148–163 ms of starved
/// driver progress per frame. The `DONOTWAIT` bit (`0x2`) is deliberately
/// not used for this event query: on this host's runtime (NVIDIA, exercised
/// by the DXVA smoke fixture) `GetData(..., 0x2)` returns `E_INVALIDARG`
/// (0x80070057) for a `D3D11_QUERY_EVENT`, while the DONOTFLUSH poll below
/// reports not-ready as `S_FALSE`/`DXGI_ERROR_WAS_STILL_DRAWING` and ready
/// as `S_OK` with `BOOL TRUE` — the combination [`dxva_event_poll`] reads.
/// <https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ne-d3d11-d3d11_async_getdata_flag>
const DXVA_GETDATA_DONOTFLUSH: u32 = 0x0000_0001;

/// One poll of an armed D3D11 event query, classified (see
/// [`dxva_event_poll`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DxvaEventPoll {
    /// The GPU signalled completion of everything submitted before the event.
    Ready,
    /// Not signalled yet: keep waiting (bounded by the caller's deadline).
    Pending,
    /// The query call itself failed: no completion evidence exists.
    Failed,
}

/// Classifies one `GetData` call on a `D3D11_QUERY_EVENT` query.
///
/// In windows 0.62 `GetData` converts its `HRESULT` with `HRESULT::ok()`,
/// which also accepts `S_FALSE`: a not-ready result therefore arrives as
/// `Ok(())`, indistinguishable from `S_OK` by the `Result` alone. For an
/// event query the `BOOL` written to the out-buffer is the second half of
/// the signal — ready is `S_OK` **and** `BOOL TRUE` — so success is only
/// `Ready` when `signaled` is true; `Ok` with `BOOL FALSE` (including the
/// `S_FALSE` collapse, whose buffer we pre-zero) is `Pending`. A
/// `DXGI_ERROR_WAS_STILL_DRAWING` error is likewise `Pending`; any other
/// error is `Failed` regardless of the buffer (failed calls write nothing
/// trustworthy).
fn dxva_event_poll(result: Result<(), i32>, signaled: bool) -> DxvaEventPoll {
    match result {
        Ok(()) if signaled => DxvaEventPoll::Ready,
        Ok(()) => DxvaEventPoll::Pending,
        Err(code) if code == DXGI_ERROR_WAS_STILL_DRAWING.0 => DxvaEventPoll::Pending,
        Err(_) => DxvaEventPoll::Failed,
    }
}

/// Outcome of the bounded completion wait built on [`wait_for_dxva_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DxvaEventWait {
    /// Observed completion, as the span from the wait's start instant.
    Ready(Duration),
    /// The deadline passed while still pending: completion was NOT observed
    /// before the staging readback, so no decode sample may be taken.
    TimedOut,
    /// A poll returned `Failed`: no completion evidence exists.
    Failed,
}

/// Bounded wait for one armed event query: poll, and while `Pending` sleep
/// `poll_interval` (never spin) until `timeout` from `started` elapses.
///
/// This is the exact loop `DxvaDecoder::poll_completion` runs, with the
/// single `GetData` call factored into `poll_once` so tests drive the same
/// state machine (pending → ready, pending → timeout, error) with fake
/// poll results. Production passes a closure performing one
/// `GetData(DONOTFLUSH)` poll (after the staging copy's explicit `Flush`
/// behind the `End`) classified by [`dxva_event_poll`].
fn wait_for_dxva_event(
    started: Instant,
    timeout: Duration,
    poll_interval: Duration,
    mut poll_once: impl FnMut() -> DxvaEventPoll,
) -> DxvaEventWait {
    let deadline = started + timeout;
    loop {
        match poll_once() {
            DxvaEventPoll::Ready => return DxvaEventWait::Ready(started.elapsed()),
            DxvaEventPoll::Failed => return DxvaEventWait::Failed,
            DxvaEventPoll::Pending => {
                if Instant::now() >= deadline {
                    return DxvaEventWait::TimedOut;
                }
                std::thread::sleep(poll_interval);
            }
        }
    }
}

/// Availability gate for the per-frame completion evidence: whether the next
/// picture may spend a bounded poll at all, and what a failed poll does to
/// that permission. The gate exists because a bounded wait that is re-bought
/// every frame is itself a cadence bug when the event does not signal (never
/// signalled, wedged query, driver that only progresses on the staging copy):
///
/// - `Active`: the next picture arms the query and may poll it.
/// - `CoolingDown(n)`: the last attempt timed out; the next `n` delivered
///   pictures skip polling entirely (no wait, no sample — `Unavailable`,
///   never a fabricated duration), then the gate reopens for one retest.
/// - `Dead`: evidence is not available for this decoder (query creation
///   failed, or a `GetData` poll returned a hard error): never polled again.
///   Pictures keep flowing through the staging `Map` as before this evidence
///   existed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DxvaEvidenceGate {
    Active,
    CoolingDown(u32),
    Dead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DxvaEvidence {
    gate: DxvaEvidenceGate,
}

impl DxvaEvidence {
    /// `available` is whether an event query could be created at init; without
    /// one there is nothing to poll and the gate starts `Dead`.
    fn new(available: bool) -> Self {
        Self {
            gate: if available {
                DxvaEvidenceGate::Active
            } else {
                DxvaEvidenceGate::Dead
            },
        }
    }

    fn should_poll(&self) -> bool {
        self.gate == DxvaEvidenceGate::Active
    }

    /// Completion was observed: evidence stays (or becomes) usable.
    fn note_ready(&mut self) {
        if self.gate != DxvaEvidenceGate::Dead {
            self.gate = DxvaEvidenceGate::Active;
        }
    }

    /// The bounded wait expired without a signal: stop polling for
    /// `DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES` delivered pictures instead of
    /// re-buying the wait per frame. The wedged query itself is dropped by the
    /// caller, so a stale late signal can never become a later frame's evidence.
    fn note_timeout(&mut self) {
        if self.gate != DxvaEvidenceGate::Dead {
            self.gate = DxvaEvidenceGate::CoolingDown(DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES);
        }
    }

    /// A poll hard-failed: evidence is unavailable for good (delivery is
    /// unaffected: the staging `Map` still synchronizes).
    fn note_failure(&mut self) {
        self.gate = DxvaEvidenceGate::Dead;
    }

    /// One delivered picture went by without polling (cooldown or dead): count
    /// it against the cooldown. Expiry reopens the gate for exactly one retest
    /// attempt on a following picture; `Dead` never reopens.
    fn note_skipped_frame(&mut self) {
        if let DxvaEvidenceGate::CoolingDown(left) = self.gate {
            self.gate = if left <= 1 {
                DxvaEvidenceGate::Active
            } else {
                DxvaEvidenceGate::CoolingDown(left - 1)
            };
        }
    }
}

/// Outcome of one picture's completion-evidence attempt (see
/// [`dxva_completion`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DxvaCompletion {
    /// The event signalled: the span from the attempt's start instant to the
    /// signal is a genuine decode-completion duration (readback commands sit
    /// behind the event in the stream, so none of their time is inside it).
    Observed(Duration),
    /// The deadline passed still pending: no completion was proven, so no
    /// duration may be reported — in particular not the elapsed wait.
    TimedOut,
    /// A poll hard-failed: no completion evidence exists.
    Failed,
    /// The gate did not allow polling this picture (cooldown or dead): the
    /// poll closure was not called at all.
    Unavailable,
}

/// One picture's completion attempt through the evidence gate: when the gate
/// is closed, count the skipped frame and return `Unavailable` without
/// touching `poll_once` (so a timed-out event costs one bounded wait, then
/// cooldown frames at full cadence, not a wait per frame); when open, run
/// [`wait_for_dxva_event`] and fold the outcome back into the gate (ready
/// stays usable, timeout cools down, hard error kills evidence). This is the
/// exact decision `DxvaDecoder::poll_completion` runs, with the single
/// `GetData` call factored into `poll_once` so tests drive genuine
/// completion, repeated timeout and error with fake poll results.
fn dxva_completion(
    evidence: &mut DxvaEvidence,
    started: Instant,
    timeout: Duration,
    poll_interval: Duration,
    poll_once: impl FnMut() -> DxvaEventPoll,
) -> DxvaCompletion {
    if !evidence.should_poll() {
        evidence.note_skipped_frame();
        return DxvaCompletion::Unavailable;
    }
    match wait_for_dxva_event(started, timeout, poll_interval, poll_once) {
        DxvaEventWait::Ready(cost) => {
            evidence.note_ready();
            DxvaCompletion::Observed(cost)
        }
        DxvaEventWait::TimedOut => {
            evidence.note_timeout();
            DxvaCompletion::TimedOut
        }
        DxvaEventWait::Failed => {
            evidence.note_failure();
            DxvaCompletion::Failed
        }
    }
}

/// Syncs the retained decode window with one picture's evidence outcome:
/// `Observed` leaves the window untouched (the caller appends its sample,
/// so a window cleared when unavailability began restarts from that first
/// new valid observation), while `TimedOut` (into `CoolingDown`) and
/// `Failed` (into `Dead`) invalidate it — the previous valid series must
/// not keep being published (p95/origin/latest) as current evidence while
/// no completion is being observed. `Unavailable` invalidates idempotently:
/// during cooldown/dead the window is already empty, and this also covers
/// `Dead` entered just before the poll in `signal_completion` (lazy query
/// recreation failure at a retest), whose first outcome is `Unavailable`.
/// The lifetime decode sequence and the transfer window are not touched
/// (see `DecMetricsTracker::invalidate_decode_window`).
fn invalidate_decode_window_for_unavailable_outcome(
    metrics: &mut DecMetricsTracker,
    outcome: DxvaCompletion,
) {
    if matches!(
        outcome,
        DxvaCompletion::TimedOut | DxvaCompletion::Failed | DxvaCompletion::Unavailable
    ) {
        metrics.invalidate_decode_window();
    }
}

struct DxvaDecoder {
    // Field order = drop order: MFT first, then the manager/device, `_mf` (MFShutdown) last.
    mft: IMFTransform,
    in_sample: Option<(IMFSample, IMFMediaBuffer, u32)>,
    out_pool: Vec<(ID3D11Texture2D, IMFSample)>,
    out_next: usize,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    /// Per-frame GPU-completion event query (see the module docs); `None` when
    /// creation failed, while the evidence gate cools down after a timeout, or
    /// after a hard `GetData` error killed it (`DxvaEvidenceGate::Dead`), in
    /// which case DXVA pictures get no decode sample.
    event_query: Option<ID3D11Query>,
    event_evidence: DxvaEvidence,
    /// Whether `signal_completion` armed the query for the picture in
    /// flight. Polling an unarmed query could read a stale signal as fresh
    /// completion evidence, so it yields none.
    event_armed: bool,
    /// Pending submits awaiting their picture, keyed by the token
    /// stamped as the input sample time (R5; see `AuPendingTracker`
    /// in `media::decoder`). Dropped with the engine on fallback.
    au_pending: AuPendingTracker,
    fmt: OutFormat,
    _manager: IMFDXGIDeviceManager,
    _gpu: Gpu,
    _mf: MfGuard,
}

impl DxvaDecoder {
    fn new() -> Result<Self> {
        unsafe {
            let mf = MfGuard::init()?;
            // Our own hardware D3D11 device (VIDEO_SUPPORT is required for DXVA). The
            // manager is reset against exactly this device, and the MFT is told about the
            // manager before any media type is set — that ordering is what makes the MFT
            // produce DXGI surfaces instead of memory buffers.
            let gpu = Gpu::new().context("device D3D11 de hardware para DXVA")?;
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager =
                manager.ok_or_else(|| anyhow!("MFCreateDXGIDeviceManager sem manager"))?;
            manager
                .ResetDevice(&gpu.device, token)
                .context("IMFDXGIDeviceManager recusou o device D3D11")?;
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("decoder H.264 do Windows indisponível")?;
            low_latency(&mft);
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("decoder recusou o manager D3D11 (DXVA)")?;
            set_input_h264(&mft)?;
            let fmt = select_output(&mft)?;
            eprintln!(
                "[decoder] DXVA flags MFT entrada=0x{:x} saida=0x{:x}",
                fmt.in_flags, fmt.out_flags
            );
            let event_query = Self::create_event_query(&gpu.device);
            let event_evidence = DxvaEvidence::new(event_query.is_some());
            let mut d = Self {
                mft,
                in_sample: None,
                out_pool: Vec::new(),
                out_next: 0,
                staging: None,
                event_query,
                event_evidence,
                event_armed: false,
                au_pending: AuPendingTracker::new(MF_AU_MAX_IN_FLIGHT, MF_AU_MAX_AGE),
                fmt,
                _manager: manager,
                _gpu: gpu,
                _mf: mf,
            };
            d.begin()?;
            Ok(d)
        }
    }

    fn begin(&mut self) -> Result<()> {
        unsafe {
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(())
        }
    }

    fn set_output(&mut self) -> Result<()> {
        // Resolution/format change: the negotiated geometry changed, so every cached
        // surface and the staging texture (sized for the old geometry) are invalid.
        self.fmt = select_output(&self.mft)?;
        self.out_pool.clear();
        self.out_next = 0;
        self.staging = None;
        Ok(())
    }

    fn ensure_pool(&mut self) -> Result<()> {
        if !self.out_pool.is_empty() {
            return Ok(());
        }
        let device = &self._gpu.device;
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: self.fmt.coded_w,
            Height: self.fmt.coded_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DECODER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut pool = Vec::with_capacity(DXVA_POOL);
        for _ in 0..DXVA_POOL {
            let mut tex = None;
            // Some drivers accept a plain default texture where BIND_DECODER is refused.
            if unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.is_err() {
                desc.BindFlags = 0;
                unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                    .context("DXVA: textura de saída NV12")?;
                desc.BindFlags = D3D11_BIND_DECODER.0 as u32;
            }
            let tex: ID3D11Texture2D =
                tex.ok_or_else(|| anyhow!("DXVA: textura de saída vazia"))?;
            let buf = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &tex, 0, false) }?;
            let sample = unsafe { MFCreateSample() }?;
            unsafe { sample.AddBuffer(&buf) }?;
            pool.push((tex, sample));
        }
        self.out_pool = pool;
        self.out_next = 0;
        Ok(())
    }

    /// The staging texture for one surface geometry; rebuilt only when the verified
    /// texture dimensions change (steady-state streams reuse it for every picture).
    fn staging_for(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        if let Some((tex, tw, th)) = &self.staging
            && *tw == w
            && *th == h
        {
            return Ok(tex.clone());
        }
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
            self._gpu
                .device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .context("DXVA: staging NV12")?;
        }
        let tex: ID3D11Texture2D = tex.ok_or_else(|| anyhow!("DXVA: staging vazio"))?;
        self.staging = Some((tex.clone(), w, h));
        Ok(tex)
    }

    fn decode(
        &mut self,
        au: &[u8],
        token: u64,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12, DecodedOutput),
    ) -> DxvaOutcome {
        // Fresh per AU when the MFT may retain input samples (no
        // DOES_NOT_ADDREF); the cached sample is only rewritten when reuse
        // is contract-safe. Retrying below re-presents this same, still
        // unaccepted sample unchanged.
        let may_reuse = self.fmt.input_may_reuse();
        let sample = match fill_input_sample(&mut self.in_sample, au, may_reuse) {
            Ok(s) => s,
            Err(e) => return DxvaOutcome::Err(e),
        };
        // AU identity transport (R5): stamp the submitter token as
        // the sample time and record the submit BEFORE
        // ProcessInput (the not-accepting retry below re-presents
        // the same stamped sample; recorded once). An output whose
        // sample time the MFT did not preserve resolves nothing.
        let _ = unsafe { sample.SetSampleTime(token as i64) };
        self.au_pending.record_submit(token, Instant::now());
        // A not-accepting MFT is drained first (delivering whatever it holds), then the
        // same AU is presented again — mirroring the software engine exactly.
        match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                match self.drain(pool, metrics, on_frame) {
                    DxvaOutcome::Done => {}
                    other => return other,
                }
                if let Err(e2) = unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                    return DxvaOutcome::Err(e2.into());
                }
            }
            Err(e) => return DxvaOutcome::Err(e.into()),
        }
        self.drain(pool, metrics, on_frame)
    }

    fn drain(
        &mut self,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12, DecodedOutput),
    ) -> DxvaOutcome {
        loop {
            // One output attempt. Every refusal below abandons DXVA (GiveUp): a driver
            // that stops handing back DXGI surfaces would otherwise have its software
            // pictures misreported as accelerated.
            // PROVIDES_SAMPLES: the MFT allocates outputs, so pass none and
            // do not even create the pool — its BIND_DECODER textures would
            // only add a creation surface the driver can refuse (and the MFT
            // would never write into them). CAN_PROVIDE_SAMPLES keeps the pool.
            let supplied = if self.fmt.client_supplies_output() {
                match self.next_surface() {
                    Ok(s) => Some(s),
                    Err(e) => {
                        return give_up(anyhow!("DXVA: pool de superfícies de saída: {e:#}"));
                    }
                }
            } else {
                None
            };
            // Two segments per iteration (1.4): `submission` is the elapsed
            // `ProcessOutput` call (GPU submission only — fast even when the
            // GPU is still decoding) and `output_started` is its start, from
            // which the completion evidence is measured in `copy_surface`
            // (see the module docs). Neither is charged yet: a sample exists
            // only if this iteration's picture is verified and delivered.
            let output_started = Instant::now();
            let (returned, result, submission) = unsafe {
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(supplied),
                    ..Default::default()
                }];
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                let submission = output_started.elapsed();
                let [o] = out;
                drop(std::mem::ManuallyDrop::into_inner(o.pEvents));
                (std::mem::ManuallyDrop::into_inner(o.pSample), r, submission)
            };
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return DxvaOutcome::Done,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Err(e2) = self.set_output() {
                        return give_up(e2);
                    }
                    continue;
                }
                Err(e) => {
                    return give_up(anyhow!("DXVA: ProcessOutput recusou a saída: {e}"));
                }
            }
            let Some(sample) = returned else {
                return give_up(anyhow!("DXVA: ProcessOutput sem amostra"));
            };
            // `copy_surface` arms the completion event behind the MFT's submitted
            // decode work (see the module docs), enqueues the staging copy right
            // behind it, flushes both together and only then polls — before `Map`.
            match self.copy_surface(&sample, submission, output_started, pool, metrics, on_frame) {
                Ok(()) => {}
                Err(o) => return o,
            }
        }
    }

    fn next_surface(&mut self) -> Result<IMFSample> {
        self.ensure_pool()?;
        let idx = self.out_next % self.out_pool.len();
        self.out_next = self.out_next.wrapping_add(1);
        Ok(self.out_pool[idx].1.clone())
    }

    /// Creates the per-frame completion event query on the decoder's device.
    /// Failure is not fatal: DXVA keeps decoding, its pictures simply carry
    /// no decode-cost sample (honest absence over a fabricated fast sample).
    fn create_event_query(device: &ID3D11Device) -> Option<ID3D11Query> {
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut query = None;
        match unsafe { device.CreateQuery(std::ptr::addr_of!(desc), Some(&mut query)) } {
            Ok(()) => query,
            Err(e) => {
                eprintln!(
                    "[decoder] DXVA: query de evento D3D11 indisponível ({e}); quadros sem amostra de decode"
                );
                None
            }
        }
    }

    /// Inserts the completion event in the GPU command stream (see the module
    /// docs), right behind the MFT's submitted decode work. Called from
    /// `copy_surface` immediately before the staging copy is enqueued, so the
    /// stream order is decode → `End` → copy: the event signals decode
    /// completion and excludes every readback command behind it. No flush
    /// happens here — `End` alone only queues the query in the immediate
    /// context; the flush the caller issues right after enqueueing the copy
    /// submits `End`+copy together, guaranteeing both reach the GPU (and the
    /// MFT pipeline is driven by that copy) before anyone polls. Lazily
    /// recreates the query when the evidence gate is open (a timeout dropped
    /// it; the gate stays closed through the cooldown, so no wedged query is
    /// recreated to be re-waited on); a creation failure or a hard `GetData`
    /// error disables evidence for good (`DxvaEvidenceGate::Dead`).
    fn signal_completion(&mut self) {
        self.event_armed = false;
        if !self.event_evidence.should_poll() {
            return;
        }
        if self.event_query.is_none() {
            self.event_query = Self::create_event_query(&self._gpu.device);
            if self.event_query.is_none() {
                self.event_evidence.note_failure();
                return;
            }
        }
        if let Some(q) = &self.event_query {
            // `End` on an event query places it in the command stream right
            // behind the MFT's submitted decode work: the GPU signals it only
            // once everything before it completed.
            unsafe {
                self._gpu.context.End(q);
            }
            self.event_armed = true;
        }
    }

    /// Bounded wait for the armed event, through the evidence gate; returns
    /// the span from `output_started` until the GPU signalled completion, or
    /// `None` (no evidence: gate closed, no query, timeout, or API error —
    /// never the wait's elapsed time and never submission time). Called from
    /// `copy_surface` after the staging copy behind the `End` has been
    /// enqueued and the buffer flushed, and before the staging `Map`: the
    /// copy's submission is what drives decode progress on this host, the
    /// event still precedes the copy in the stream so no readback time is
    /// inside the returned span, and the wait itself replaces the stall the
    /// staging `Map` used to take, so delivery cadence is unchanged when the
    /// event signals. A timeout drops the query and closes the gate for a
    /// cooldown of delivered pictures (`DxvaEvidence`): a wedged query is
    /// never re-polled (a stale late signal cannot become the next frame's
    /// evidence) and the bounded wait is not re-bought per frame. A hard
    /// error disables evidence for good. Either unavailability (timeout,
    /// hard error, or a gate already closed) also invalidates the retained
    /// decode window in `metrics` (see
    /// [`invalidate_decode_window_for_unavailable_outcome`]), so the last
    /// valid series is not published as current during the outage; the
    /// next observed completion starts a fresh window. Polling sleeps
    /// between `GetData` calls (see [`wait_for_dxva_event`]) — no per-frame spin.
    /// <https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11devicecontext-getdata>
    fn poll_completion(
        &mut self,
        output_started: Instant,
        metrics: &mut DecMetricsTracker,
    ) -> Option<Duration> {
        let armed = self.event_armed;
        self.event_armed = false;
        let query = self.event_query.clone();
        let context = self._gpu.context.clone();
        // An open gate with nothing armed has no evidence to observe (query
        // creation failed at `signal_completion`, which also closed the gate);
        // a closed gate still counts this picture as a skipped frame inside
        // `dxva_completion`, without calling the poll closure at all.
        if self.event_evidence.should_poll() && (!armed || query.is_none()) {
            return None;
        }
        let mut last_error: Option<i32> = None;
        let outcome = dxva_completion(
            &mut self.event_evidence,
            output_started,
            DXVA_COMPLETION_WAIT,
            DXVA_COMPLETION_POLL_INTERVAL,
            || {
                let Some(query) = &query else {
                    return DxvaEventPoll::Failed;
                };
                // BOOL FALSE pre-zeroed on every poll: `GetData` reports
                // not-ready as `S_FALSE`, which windows 0.62's `ok()`
                // collapses into `Ok(())` without writing the buffer — the
                // untouched false is then Pending, never a fabricated Ready.
                // A ready event query returns `S_OK` and writes TRUE (see
                // `dxva_event_poll`). DONOTFLUSH (0x1) keeps this poll from
                // re-flushing the command buffer the staging copy's `Flush()`
                // already submitted (`End`+copy together): progress is
                // guaranteed there, before any poll, so the query can never
                // sit unsubmitted while we wait for it.
                let mut signaled: i32 = 0;
                let r = unsafe {
                    context.GetData(
                        query,
                        Some(&mut signaled as *mut i32 as *mut c_void),
                        std::mem::size_of::<i32>() as u32,
                        DXVA_GETDATA_DONOTFLUSH,
                    )
                };
                dxva_event_poll(
                    r.map_err(|e| {
                        last_error = Some(e.code().0);
                        e.code().0
                    }),
                    signaled != 0,
                )
            },
        );
        invalidate_decode_window_for_unavailable_outcome(metrics, outcome);
        match outcome {
            DxvaCompletion::Observed(cost) => Some(cost),
            DxvaCompletion::TimedOut => {
                self.event_query = None;
                None
            }
            DxvaCompletion::Failed => {
                eprintln!(
                    "[decoder] DXVA: GetData do evento de conclusão falhou (HRESULT 0x{:08x}); evidência suspensa",
                    last_error.unwrap_or_default() as u32
                );
                self.event_query = None;
                None
            }
            DxvaCompletion::Unavailable => None,
        }
    }

    /// Verifies one output sample really is a D3D11 NV12 surface, stages it to RAM
    /// (timed as download) and copies the visible crop into a pooled NV12 (timed as
    /// plane copy). Any verification failure is a DXVA refusal, not a software picture.
    fn copy_surface(
        &mut self,
        sample: &IMFSample,
        submission: Duration,
        output_started: Instant,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12, DecodedOutput),
    ) -> std::result::Result<(), DxvaOutcome> {
        // Effective-output identity (R5), resolved at THIS output:
        // the returned sample's time names its originating submit.
        let out_token = unsafe { sample.GetSampleTime() }
            .ok()
            .and_then(|t| u64::try_from(t).ok());
        let resolved_token = self.au_pending.resolve(out_token, Instant::now());
        let buffer = unsafe { sample.GetBufferByIndex(0) }
            .map_err(|e| give_up(anyhow!("DXVA: amostra sem buffer: {e}")))?;
        let dxgi = buffer.cast::<IMFDXGIBuffer>().map_err(|_| {
            give_up(anyhow!(
                "DXVA: saída não é superfície DXGI (decoder em software); voltando ao software"
            ))
        })?;
        let subresource = unsafe { dxgi.GetSubresourceIndex() }
            .map_err(|e| give_up(anyhow!("DXVA: sem índice de subrecurso: {e}")))?;
        // GetResource hands back an owned COM reference through a raw out-pointer;
        // from_raw adopts that single reference (no extra AddRef, no double release).
        let mut raw: *mut c_void = std::ptr::null_mut();
        unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
            .map_err(|e| give_up(anyhow!("DXVA: GetResource da superfície falhou: {e}")))?;
        if raw.is_null() {
            return Err(give_up(anyhow!("DXVA: GetResource devolveu ponteiro nulo")));
        }
        let tex: ID3D11Texture2D = unsafe { <ID3D11Texture2D as Interface>::from_raw(raw) };
        let (desc_w, desc_h) = unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if desc.Format != DXGI_FORMAT_NV12 {
                return Err(give_up(anyhow!(
                    "DXVA: textura de saída não é NV12 (formato {:?})",
                    desc.Format.0
                )));
            }
            if desc.Width == 0 || desc.Height == 0 || desc.MipLevels == 0 {
                return Err(give_up(anyhow!("DXVA: textura de saída sem dimensões")));
            }
            let subs = (desc.ArraySize as u64) * (desc.MipLevels as u64);
            if u64::from(subresource) >= subs {
                return Err(give_up(anyhow!(
                    "DXVA: subrecurso {subresource} fora da textura"
                )));
            }
            // Only mip level 0 carries the coded picture; a higher mip has different
            // (halved) dimensions and neither the staging box nor the NV12 derivation
            // below would describe it, so it is a driver refusal, not a crop.
            let mip = subresource % desc.MipLevels;
            if mip != 0 {
                return Err(give_up(anyhow!(
                    "DXVA: subrecurso {subresource} é o mip {mip}, não a imagem codificada (mip 0)"
                )));
            }
            if desc.Width < self.fmt.w || desc.Height < self.fmt.h {
                return Err(give_up(anyhow!(
                    "DXVA: textura {}x{} menor que o crop {}x{}",
                    desc.Width,
                    desc.Height,
                    self.fmt.w,
                    self.fmt.h
                )));
            }
            (desc.Width, desc.Height)
        };

        // Staging is resolved before the completion event is armed (below), so
        // texture creation/lookup time never sits ahead of the `End` in the
        // command stream; steady-state streams reuse the cached texture.
        let staging = self.staging_for(desc_w, desc_h).map_err(give_up)?;
        // The height trusted below is this staging texture's own, re-read
        // from its descriptor — not the source surface's word for it.
        let (stage_w, stage_h) = unsafe {
            let mut sdesc = D3D11_TEXTURE2D_DESC::default();
            staging.GetDesc(&mut sdesc);
            if sdesc.Format != DXGI_FORMAT_NV12
                || sdesc.Width == 0
                || sdesc.Height == 0
                || sdesc.MipLevels == 0
                || sdesc.ArraySize == 0
            {
                return Err(give_up(anyhow!("DXVA: staging de saída não é NV12")));
            }
            (sdesc.Width, sdesc.Height)
        };
        if (stage_w, stage_h) != (desc_w, desc_h) {
            return Err(give_up(anyhow!(
                "DXVA: staging {stage_w}x{stage_h} difere da superfície {desc_w}x{desc_h}"
            )));
        }
        let staging_res: ID3D11Resource = staging
            .cast()
            .map_err(|e| give_up(anyhow!("DXVA: staging não é recurso: {e}")))?;
        let src_res: ID3D11Resource = tex
            .cast()
            .map_err(|e| give_up(anyhow!("DXVA: saída não é recurso: {e}")))?;
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: desc_w,
            bottom: desc_h,
            back: 1,
        };
        // Completion evidence (1.4), in stream order decode → `End` → staging
        // copy → `Map` (see the module docs). The event is armed first, then the
        // copy (respecting the subresource the DXGI buffer named, whole surface)
        // is enqueued right behind it and both are flushed together: issuing the
        // copy is what drives decode progress on this host, while the event
        // ahead of it still signals decode completion with no readback time
        // inside the span. The event is then polled (bounded, gated) BEFORE the
        // `Map`, so the span from the `ProcessOutput` start to the signal is the
        // decode sample; verification above (microseconds of COM calls) sits
        // inside it, the staging copy/`Map` below does not. `None` = no evidence
        // obtained (gate closed, no query, timeout, API error), so the staging
        // `Map` still synchronizes as it always did — but no decode sample is
        // fabricated from submission time or from the wait's elapsed time either,
        // and the poll invalidates the retained window while evidence is
        // unavailable (see `invalidate_decode_window_for_unavailable_outcome`).
        self.signal_completion();
        unsafe {
            self._gpu.context.CopySubresourceRegion(
                &staging_res,
                0,
                0,
                0,
                0,
                &src_res,
                subresource,
                Some(&src_box),
            );
            self._gpu.context.Flush();
        }
        let completion = self.poll_completion(output_started, metrics);
        // Download: the staging copy plus the `Map` that synchronizes it — the
        // effective GPU->RAM transfer, timed apart from the CPU plane copy below.
        // Its clock starts when the completion evidence resolved (the signal
        // instant when observed, so no decode wait is inside it; the poll's
        // return otherwise), never before the copy was enqueued: with completion
        // observed the copy behind the event is just executing, and this leg
        // measures its remainder plus the `Map`, not the decode that preceded it.
        let download_started = match completion {
            Some(cost) => output_started + cost,
            None => Instant::now(),
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let staged = unsafe {
            self._gpu
                .context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        };
        if let Err(e) = staged {
            return Err(give_up(anyhow!("DXVA: Map do staging falhou: {e}")));
        }
        let download = download_started.elapsed();
        let pitch = mapped.RowPitch as usize;
        // Plane copy: the CPU copy of the visible crop out of the mapped staging rows.
        // Timed here, inside the mapping, and returned alongside the picture so the
        // recorded split stays honest (download above excluded this work).
        // The mapped size is derived, never trusted from DepthPitch: for a
        // Texture2D that field does not bound the mapped buffer. The NV12
        // plane sizes come from RowPitch times the verified staging height
        // (mip 0, even), with checked arithmetic in `staging_nv12_len`.
        // All of this runs inside the closure so every failure path still Unmaps below.
        let copied = (|| -> Result<(Nv12, Duration)> {
            let data_ptr = mapped.pData as *mut u8;
            if data_ptr.is_null() {
                bail!("DXVA: staging mapeado inválido");
            }
            let total = staging_nv12_len(pitch, stage_w, stage_h)?;
            let slice = unsafe { std::slice::from_raw_parts(data_ptr, total) };
            let mut data = pool
                .lock()
                .ok()
                .and_then(|mut p| p.pop())
                .unwrap_or_default();
            let copy_started = Instant::now();
            let (stride, rows) = copy_nv12_staging(
                slice,
                pitch,
                stage_h as usize,
                self.fmt.w as usize,
                self.fmt.h as usize,
                &mut data,
            )?;
            let plane_copy = copy_started.elapsed();
            Ok((
                Nv12 {
                    w: self.fmt.w,
                    h: self.fmt.h,
                    stride: stride as u32,
                    rows: rows as u32,
                    data,
                    pool: Some(pool.clone()),
                },
                plane_copy,
            ))
        })();
        unsafe {
            self._gpu.context.Unmap(&staging, 0);
        }
        let (frame, plane_copy) = copied.map_err(give_up)?;
        metrics.note_frame(
            true,
            TransferTimings {
                download,
                plane_copy,
            },
        );
        // Only observed GPU completion counts as a DXVA decode sample (see
        // the module docs); submission time alone never reaches the tracker.
        // The sample rides THIS output (R5), with the token resolved
        // above from the same returned sample.
        let seq_cost = gpu_completion_decode_sample(submission, completion)
            .map(|cost| (metrics.note_decode_sample(cost), cost));
        on_frame(frame, DecodedOutput::new(resolved_token, seq_cost));
        Ok(())
    }
}

impl Drop for DxvaDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        // `mft`, pool, staging, manager and device drop before `_mf`'s MFShutdown().
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Focal MFT-contract tests (no GPU/COM needed): the scenarios the old
    /// cache-and-supply-always code got wrong — an MFT that retains input
    /// samples, one that provides its own outputs, and a Texture2D mapping
    /// whose `DepthPitch` does not bound the buffer.
    #[test]
    fn input_sample_reuse_requires_does_not_addref() {
        let does_not_addref = MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32;
        let other_flags = (MFT_INPUT_STREAM_WHOLE_SAMPLES.0
            | MFT_INPUT_STREAM_SINGLE_SAMPLE_PER_BUFFER.0
            | MFT_INPUT_STREAM_FIXED_SAMPLE_SIZE.0) as u32;
        assert!(!input_may_reuse_sample(0));
        assert!(!input_may_reuse_sample(other_flags));
        assert!(input_may_reuse_sample(does_not_addref));
        assert!(input_may_reuse_sample(does_not_addref | other_flags));
    }

    #[test]
    fn output_provides_samples_gates_client_pool_can_provide_does_not() {
        let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
        let can_provide = MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32;
        // The client pool/sample path is the negation of this flag
        // (`OutFormat::client_supplies_output`): it stays for plain and
        // CAN_PROVIDE-only streams, and only PROVIDES_SAMPLES drops it.
        assert!(!output_provides_samples(0));
        assert!(!output_provides_samples(can_provide));
        assert!(output_provides_samples(provides));
        assert!(output_provides_samples(provides | can_provide));
    }

    #[test]
    fn staging_nv12_len_comes_from_rowpitch_and_verified_height() {
        // DepthPitch is not an input to this derivation: a Texture2D mapping
        // with DepthPitch 0 (or below the plane total) must not reject the
        // verified staging texture whose pitch and height are given here.
        assert_eq!(
            staging_nv12_len(2048, 1920, 1080).unwrap(),
            2048 * 1080 * 3 / 2
        );
        assert_eq!(staging_nv12_len(1920, 1920, 1080).unwrap(), 1920 * 1620);
    }

    #[test]
    fn dxva_event_poll_reads_s_false_and_bool_together() {
        // The windows 0.62 `GetData` trap: `HRESULT::ok()` accepts S_FALSE,
        // so a not-ready poll arrives as `Ok(())` — ready is only S_OK
        // together with a TRUE BOOL in the out-buffer (pre-zeroed per poll
        // by the caller, so the S_FALSE path leaves FALSE behind).
        assert_eq!(
            dxva_event_poll(Ok(()), false),
            DxvaEventPoll::Pending,
            "S_FALSE collapsed by ok(), BOOL FALSE: pending, never Ready"
        );
        assert_eq!(dxva_event_poll(Ok(()), true), DxvaEventPoll::Ready);
        // WAS_STILL_DRAWING is pending too, whatever the buffer holds.
        assert_eq!(
            dxva_event_poll(Err(DXGI_ERROR_WAS_STILL_DRAWING.0), false),
            DxvaEventPoll::Pending
        );
        assert_eq!(
            dxva_event_poll(Err(DXGI_ERROR_WAS_STILL_DRAWING.0), true),
            DxvaEventPoll::Pending
        );
        // Any other error fabricates no evidence, even with a stale TRUE.
        assert_eq!(
            dxva_event_poll(Err(0x8000_4005u32 as i32), true),
            DxvaEventPoll::Failed
        );
        assert_eq!(
            dxva_event_poll(Err(0x8000_4005u32 as i32), false),
            DxvaEventPoll::Failed
        );
        // The flag is DONOTFLUSH (0x1), paired with the explicit `Flush()`
        // after enqueueing the staging copy behind the `End` in `copy_surface`
        // (progress guarantee); the
        // DONOTWAIT bit (0x2) is never set — this host's runtime rejects
        // `GetData(..., 0x2)` on an event query with E_INVALIDARG, as the
        // DXVA smoke fixture demonstrated against attempt 1's successor.
        assert_eq!(DXVA_GETDATA_DONOTFLUSH, 0x0000_0001);
        assert_eq!(
            DXVA_GETDATA_DONOTFLUSH,
            D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32
        );
        assert_eq!(DXVA_GETDATA_DONOTFLUSH & 0x0000_0002, 0);
    }

    #[test]
    fn dxva_completion_wait_ready_timeout_and_error() {
        // The same bounded wait `poll_completion` runs, driven by fake
        // GetData classifications: pending (S_FALSE/BOOL FALSE, then
        // WAS_STILL_DRAWING) until the event signals.
        let started = Instant::now();
        let mut seq = vec![
            dxva_event_poll(Ok(()), false),
            dxva_event_poll(Err(DXGI_ERROR_WAS_STILL_DRAWING.0), false),
            dxva_event_poll(Ok(()), true),
        ]
        .into_iter();
        let outcome = wait_for_dxva_event(
            started,
            Duration::from_secs(5),
            Duration::from_millis(1),
            || seq.next().unwrap_or(DxvaEventPoll::Pending),
        );
        assert!(
            matches!(outcome, DxvaEventWait::Ready(_)),
            "pending polls followed by TRUE must observe completion: {outcome:?}"
        );
        // Never signalled: the deadline ends the wait with TimedOut (no
        // sample may be taken from submission time instead), after polling
        // more than once — the loop sleeps between polls, it does not spin
        // or give up on the first pending result.
        let mut calls = 0u32;
        let outcome = wait_for_dxva_event(
            Instant::now(),
            Duration::from_millis(30),
            Duration::from_millis(5),
            || {
                calls += 1;
                dxva_event_poll(Ok(()), false)
            },
        );
        assert_eq!(outcome, DxvaEventWait::TimedOut);
        assert!(calls >= 2, "pending must be re-polled until the deadline");
        // A hard GetData error ends the wait immediately as Failed.
        let mut calls = 0u32;
        let outcome = wait_for_dxva_event(
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(1),
            || {
                calls += 1;
                dxva_event_poll(Err(0x8000_4005u32 as i32), false)
            },
        );
        assert_eq!(outcome, DxvaEventWait::Failed);
        assert_eq!(calls, 1, "errors are not retried until the deadline");
    }

    #[test]
    fn dxva_completion_observed_span_is_genuine_completion() {
        // Pending polls (with the production sleep between them) followed by a
        // signal: the observed span runs from the attempt's start (the
        // ProcessOutput start in production) to the signal — the genuine
        // completion duration, which the submission-only segment must not
        // replace. The gate stays open for the next picture.
        let mut evidence = DxvaEvidence::new(true);
        let mut seq = vec![
            DxvaEventPoll::Pending,
            DxvaEventPoll::Pending,
            DxvaEventPoll::Ready,
        ]
        .into_iter();
        let outcome = dxva_completion(
            &mut evidence,
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(5),
            || seq.next().unwrap_or(DxvaEventPoll::Pending),
        );
        let DxvaCompletion::Observed(cost) = outcome else {
            panic!("pending polls followed by a signal must observe completion: {outcome:?}");
        };
        assert!(
            cost >= Duration::from_millis(5),
            "observed span must cover the pending polls, got {cost:?}"
        );
        assert!(cost < Duration::from_secs(5));
        // A known submission segment below the observed span keeps the span;
        // the completion is never replaced by the fast submission time.
        assert_eq!(
            gpu_completion_decode_sample(Duration::from_millis(1), Some(cost)),
            Some(cost)
        );
        assert!(evidence.should_poll(), "ready keeps evidence usable");
    }

    #[test]
    fn dxva_completion_timeout_is_not_repeated_per_frame() {
        // The event never signals (incompatible/wedged query): the first
        // picture pays the one bounded wait and gets NO duration (the elapsed
        // wait is not a completion proof), then the gate closes — following
        // pictures do not poll or wait at all, so delivery cadence is the
        // staging Map's alone, never a fresh 250 ms-class wait per frame.
        let mut evidence = DxvaEvidence::new(true);
        let outcome = dxva_completion(
            &mut evidence,
            Instant::now(),
            Duration::from_millis(30),
            Duration::from_millis(5),
            || DxvaEventPoll::Pending,
        );
        assert_eq!(outcome, DxvaCompletion::TimedOut);
        assert_eq!(
            evidence.gate,
            DxvaEvidenceGate::CoolingDown(DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES)
        );
        // Would-be-ready polls on the next pictures are never even consulted.
        let mut calls = 0u32;
        for _ in 0..10 {
            let outcome = dxva_completion(
                &mut evidence,
                Instant::now(),
                Duration::from_secs(5),
                Duration::from_millis(1),
                || {
                    calls += 1;
                    DxvaEventPoll::Ready
                },
            );
            assert_eq!(outcome, DxvaCompletion::Unavailable);
        }
        assert_eq!(calls, 0, "cooldown frames must not poll the event");
        assert!(!evidence.should_poll());
        // The cooldown counts delivered pictures: after exactly that many
        // skipped frames the gate reopens for one retest, which can observe
        // completion again (evidence is cooled down, not lost for good).
        for _ in 10..DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES {
            let outcome = dxva_completion(
                &mut evidence,
                Instant::now(),
                Duration::from_secs(5),
                Duration::from_millis(1),
                || {
                    calls += 1;
                    DxvaEventPoll::Ready
                },
            );
            assert_eq!(outcome, DxvaCompletion::Unavailable);
        }
        assert_eq!(calls, 0);
        assert!(evidence.should_poll(), "cooldown expiry reopens the gate");
        let outcome = dxva_completion(
            &mut evidence,
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(1),
            || {
                calls += 1;
                DxvaEventPoll::Ready
            },
        );
        assert!(matches!(outcome, DxvaCompletion::Observed(_)));
        assert_eq!(calls, 1, "the retest polls exactly once until ready");
        assert!(evidence.should_poll());
    }

    #[test]
    fn dxva_completion_error_and_missing_query_disable_evidence() {
        // A hard poll error ends evidence for good: no sample, and no later
        // picture re-polls (however many frames go by) — delivery continues
        // through the Map with the absence reported as Unavailable.
        let mut evidence = DxvaEvidence::new(true);
        let mut calls = 0u32;
        let outcome = dxva_completion(
            &mut evidence,
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(1),
            || {
                calls += 1;
                DxvaEventPoll::Failed
            },
        );
        assert_eq!(outcome, DxvaCompletion::Failed);
        assert_eq!(calls, 1, "errors are not retried until a deadline");
        assert_eq!(evidence.gate, DxvaEvidenceGate::Dead);
        for _ in 0..DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES + 10 {
            let outcome = dxva_completion(
                &mut evidence,
                Instant::now(),
                Duration::from_secs(5),
                Duration::from_millis(1),
                || {
                    calls += 1;
                    DxvaEventPoll::Ready
                },
            );
            assert_eq!(outcome, DxvaCompletion::Unavailable);
        }
        assert_eq!(calls, 1, "dead evidence is never polled again");
        assert!(!evidence.should_poll());
        // No query could be created at init: evidence starts dead, pictures
        // simply carry no sample (distinct from a measured fast decode).
        let mut evidence = DxvaEvidence::new(false);
        let outcome = dxva_completion(
            &mut evidence,
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(1),
            || {
                calls += 1;
                DxvaEventPoll::Ready
            },
        );
        assert_eq!(outcome, DxvaCompletion::Unavailable);
        assert_eq!(calls, 1);
    }

    #[test]
    fn r6_software_process_input_credits_only_owner_token_not_drained_previous_au() {
        // R6 (5): o drain do submit B libera primeiro a foto de
        // A (token anterior) e só depois a de B. O tempo de
        // ProcessInput(B) é só de B: A e saídas sem correlação
        // conservam o custo medido de saída, sem o extra; B soma
        // o seu uma única vez.
        let mut credit = InputCostCredit::new(Some(InputCostPending {
            token: 2, // B
            cost: Duration::from_millis(5),
        }));
        // Foto de A drenada antes de B: só os 10 ms de saída.
        assert_eq!(
            credit.charge(Some(1), Duration::from_millis(10)),
            Duration::from_millis(10),
            "ProcessInput(B) nunca aparece em A"
        );
        // Saída sem token resolvido: não isolável, sem crédito.
        assert_eq!(
            credit.charge(None, Duration::from_millis(10)),
            Duration::from_millis(10)
        );
        // A foto do dono B: saída (7 ms) + input dele (5 ms).
        assert_eq!(
            credit.charge(Some(2), Duration::from_millis(7)),
            Duration::from_millis(12),
            "ProcessInput soma só no dono"
        );
        // Crédito gasto: segunda foto do mesmo token não repete.
        assert_eq!(
            credit.charge(Some(2), Duration::from_millis(7)),
            Duration::from_millis(7)
        );
    }

    #[test]
    fn dxva_timeout_cooldown_and_failure_invalidate_retained_decode_window() {
        // Amostras validas -> timeout/cooldown -> retomada, e erro duro:
        // a serie retida nao pode seguir publicada como atual
        // (DxvaGpuCompletion/p95/latest) enquanto a evidencia esta
        // indisponivel, e a retomada comeca janela nova sem resetar o
        // seq que o viewer usa nem forjar amostra durante a ausencia.
        // O par dxva_completion + invalidate_..._outcome e exatamente o
        // que poll_completion roda por quadro; note_frame abaixo
        // representa a entrega que segue durante a indisponibilidade.
        fn seeded_tracker() -> DecMetricsTracker {
            let mut t = DecMetricsTracker::new(DecBackend::Dxva, Some(DecBackend::Dxva));
            for _ in 0..20 {
                t.note_frame(
                    true,
                    TransferTimings {
                        download: Duration::from_micros(900),
                        plane_copy: Duration::from_micros(100),
                    },
                );
                t.note_decode_sample(Duration::from_millis(20));
            }
            t
        }
        let transfer = TransferTimings {
            download: Duration::from_micros(900),
            plane_copy: Duration::from_micros(100),
        };

        // --- Timeout -> cooldown -> retomada ---
        let mut tracker = seeded_tracker();
        let mut evidence = DxvaEvidence::new(true);
        let s = tracker.snapshot();
        assert_eq!(s.decode_origin, DecodeCostOrigin::DxvaGpuCompletion);
        assert_eq!(s.decode_p95, Duration::from_millis(20));
        assert_eq!(s.decode_latest, Some(Duration::from_millis(20)));
        assert_eq!(
            tracker.latest_decode_sample(),
            Some((20, Duration::from_millis(20)))
        );
        let outcome = dxva_completion(
            &mut evidence,
            Instant::now(),
            Duration::from_millis(30),
            Duration::from_millis(5),
            || DxvaEventPoll::Pending,
        );
        assert_eq!(outcome, DxvaCompletion::TimedOut);
        invalidate_decode_window_for_unavailable_outcome(&mut tracker, outcome);
        let s = tracker.snapshot();
        assert_eq!(s.decode_origin, DecodeCostOrigin::Unavailable);
        assert_eq!(s.decode_samples, 0);
        assert_eq!(s.decode_latest, None);
        assert_eq!(s.decode_p95, Duration::ZERO);
        assert_eq!(tracker.latest_decode_sample(), None);
        assert_eq!(s.decode_seq, 20, "seq nao reseta: sem amostra forjada");
        assert_eq!(s.fallbacks, 0, "invalidacao nao e fallback");
        assert_eq!(s.samples, 20, "transferencia intacta");
        assert_eq!(s.download_origin, DownloadOrigin::GpuToRam);
        assert_eq!(s.download_p95, Duration::from_micros(900));
        assert_eq!(s.transfer_p95, Duration::from_micros(1000));
        // Cooldown inteiro: quadros entregues nao polam, nao amostram
        // decode e nao ressuscitam a janela antiga; seq segue parado.
        let mut polls = 0u32;
        for _ in 0..DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES {
            let outcome = dxva_completion(
                &mut evidence,
                Instant::now(),
                Duration::from_secs(5),
                Duration::from_millis(1),
                || {
                    polls += 1;
                    DxvaEventPoll::Ready
                },
            );
            assert_eq!(outcome, DxvaCompletion::Unavailable);
            invalidate_decode_window_for_unavailable_outcome(&mut tracker, outcome);
            tracker.note_frame(true, transfer);
        }
        assert_eq!(polls, 0, "cooldown nao pola o evento");
        let s = tracker.snapshot();
        assert_eq!(s.decode_origin, DecodeCostOrigin::Unavailable);
        assert_eq!(s.decode_latest, None);
        assert_eq!(s.decode_seq, 20);
        assert_eq!(
            s.frames,
            20 + u64::from(DXVA_COMPLETION_TIMEOUT_COOLDOWN_FRAMES)
        );
        assert!(evidence.should_poll(), "expirado o cooldown, retesta");
        // Retomada: a primeira observacao valida inicia janela nova —
        // uma unica amostra (a observada agora), seq incrementado.
        let outcome = dxva_completion(
            &mut evidence,
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(1),
            || DxvaEventPoll::Ready,
        );
        invalidate_decode_window_for_unavailable_outcome(&mut tracker, outcome);
        let DxvaCompletion::Observed(cost) = outcome else {
            panic!("retomada deve observar conclusao: {outcome:?}");
        };
        if let Some(sample) = gpu_completion_decode_sample(Duration::ZERO, Some(cost)) {
            tracker.note_decode_sample(sample);
        }
        let s = tracker.snapshot();
        assert_eq!(s.decode_origin, DecodeCostOrigin::DxvaGpuCompletion);
        assert_eq!(s.decode_samples, 1, "janela reiniciada, sem a serie antiga");
        assert_eq!(s.decode_latest, Some(cost));
        assert_eq!(s.decode_p95, cost);
        assert_eq!(s.decode_seq, 21);
        assert_eq!(tracker.latest_decode_sample(), Some((21, cost)));

        // --- Erro duro -> morto ---
        let mut tracker = seeded_tracker();
        let mut evidence = DxvaEvidence::new(true);
        let outcome = dxva_completion(
            &mut evidence,
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(1),
            || DxvaEventPoll::Failed,
        );
        assert_eq!(outcome, DxvaCompletion::Failed);
        invalidate_decode_window_for_unavailable_outcome(&mut tracker, outcome);
        let s = tracker.snapshot();
        assert_eq!(evidence.gate, DxvaEvidenceGate::Dead);
        assert_eq!(s.decode_origin, DecodeCostOrigin::Unavailable);
        assert_eq!(s.decode_samples, 0);
        assert_eq!(s.decode_latest, None);
        assert_eq!(s.decode_p95, Duration::ZERO);
        assert_eq!(tracker.latest_decode_sample(), None);
        assert_eq!(s.decode_seq, 20, "seq nao reseta no erro duro");
        assert_eq!(s.fallbacks, 0);
        assert_eq!(s.transfer_p95, Duration::from_micros(1000));
        let mut polls = 0u32;
        for _ in 0..10 {
            let outcome = dxva_completion(
                &mut evidence,
                Instant::now(),
                Duration::from_secs(5),
                Duration::from_millis(1),
                || {
                    polls += 1;
                    DxvaEventPoll::Ready
                },
            );
            assert_eq!(outcome, DxvaCompletion::Unavailable);
            invalidate_decode_window_for_unavailable_outcome(&mut tracker, outcome);
            tracker.note_frame(true, transfer);
        }
        assert_eq!(polls, 0, "evidencia morta nunca volta a polar");
        let s = tracker.snapshot();
        assert_eq!(s.decode_origin, DecodeCostOrigin::Unavailable);
        assert_eq!(s.decode_seq, 20);
        assert_eq!(s.frames, 30);
    }

    #[test]
    fn staging_nv12_len_rejects_untrusted_geometry() {
        assert!(staging_nv12_len(1919, 1920, 1080).is_err()); // pitch < coded width
        assert!(staging_nv12_len(1920, 1920, 1081).is_err()); // odd coded height
        assert!(staging_nv12_len(1920, 0, 1080).is_err());
        assert!(staging_nv12_len(1920, 1920, 0).is_err());
        assert!(staging_nv12_len(usize::MAX, 1920, 1080).is_err()); // overflow
    }

    #[test]
    fn forced_software_backends_report_mf_software() {
        let _com = crate::audio::ComGuard::init();
        for ov in [
            DecOverride::MfSoftware,
            DecOverride::Software,
            DecOverride::OpenH264,
        ] {
            let dec = Decoder::with_override(ov).expect("software decoder");
            assert_eq!(dec.backend(), DecBackend::MfSoftware, "{ov:?}");
            let snap = dec.metrics();
            assert_eq!(snap.backend, DecBackend::MfSoftware);
            assert_eq!(snap.attempted, None, "{ov:?} must not attempt DXVA");
            assert!(!snap.accelerated_proven);
            assert!(!snap.is_accelerated(), "software is never GPU");
            assert!(snap.backend.is_software());
            // No picture yet: no download measured, origin unavailable.
            assert_eq!(snap.download_origin, DownloadOrigin::Unavailable);
            assert_eq!(snap.decode_origin, DecodeCostOrigin::Unavailable);
            assert_eq!(snap.decode_samples, 0);
            assert_eq!(snap.decode_latest, None);
        }
    }

    #[test]
    fn dxva_attempt_is_honest_before_any_picture() {
        let _com = crate::audio::ComGuard::init();
        // Init refusal (no GPU/driver) must land on software with the attempt recorded;
        // a successful init is only "tentative" until a DXGI surface actually arrives.
        let mut dec = Decoder::with_override(DecOverride::Dxva).expect("decoder");
        let snap = dec.metrics();
        assert_eq!(snap.attempted, Some(DecBackend::Dxva));
        assert_eq!(snap.frames, 0);
        if snap.backend == DecBackend::MfSoftware {
            assert_eq!(snap.fallbacks, 1, "init refusal is one fallback");
            assert!(!snap.is_accelerated());
        } else {
            assert_eq!(snap.backend, DecBackend::Dxva);
            assert!(!snap.accelerated_proven, "init alone proves nothing");
            assert!(!snap.is_accelerated());
        }
        // Garbage before any keyframe: error or silence, never a misclaimed picture.
        let mut got = 0u64;
        let _ = dec.decode(&[0, 0, 0, 1, 0x41, 0x9a, 0, 0x10, 0x20], |_| got += 1);
        let snap = dec.metrics();
        assert_eq!(snap.frames, got, "metrics count exactly delivered pictures");
        if snap.backend.is_software() {
            assert_eq!(snap.accelerated_frames, 0);
            assert!(!snap.is_accelerated());
        }
        if got > 0 && snap.backend == DecBackend::Dxva {
            assert!(
                snap.accelerated_proven,
                "DXVA pictures come from DXGI surfaces"
            );
        }
    }

    /// Why a fixture could not be produced: `NoHardware` is a genuine absence (no usable
    /// adapter/hardware encoder on this machine — the smoke test skips), `Broken` is a
    /// programming error in the fixture preparation itself (the smoke test fails loudly).
    enum FixtureError {
        NoHardware(String),
        Broken(String),
    }

    /// Encodes `n` solid frames with the hardware MF encoder (the Linux VA smoke tests'
    /// Windows twin); the returned access units start with the encoder's first IDR. The
    /// upload staging texture is a plain STAGING resource, so it is filled with
    /// `Map(D3D11_MAP_WRITE)` — WRITE_DISCARD would only be legal on a DYNAMIC resource.
    fn encode_fixture(w: u32, h: u32, n: usize) -> std::result::Result<Vec<Vec<u8>>, FixtureError> {
        use crate::encoder::{Encoder, EncoderConfig};
        use crate::gpu::{Gpu, SendCom};
        let gpu = Gpu::new()
            .map_err(|e| FixtureError::NoHardware(format!("Gpu::new (device D3D11): {e:#}")))?;
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let enc = Encoder::start(
            &gpu.device,
            EncoderConfig {
                width: w,
                height: h,
                fps: 30,
                bitrate: 2_000_000,
                layer: crate::media::encoder::Layer::High,
            },
            move |f| {
                let _ = tx.send(f.data.to_vec());
            },
        )
        .map_err(|e| {
            FixtureError::NoHardware(format!("Encoder::start (encoder H.264 de hardware): {e:#}"))
        })?;
        // One reusable NV12 texture filled through a staging upload.
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { gpu.device.CreateTexture2D(&tex_desc, None, Some(&mut tex)) }.map_err(|e| {
            FixtureError::Broken(format!("CreateTexture2D da textura da fixture: {e}"))
        })?;
        let tex: ID3D11Texture2D =
            tex.ok_or_else(|| FixtureError::Broken("textura da fixture vazia".into()))?;
        let stage_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..tex_desc
        };
        let mut stage = None;
        unsafe {
            gpu.device
                .CreateTexture2D(&stage_desc, None, Some(&mut stage))
        }
        .map_err(|e| FixtureError::Broken(format!("CreateTexture2D do staging da fixture: {e}")))?;
        let stage: ID3D11Texture2D =
            stage.ok_or_else(|| FixtureError::Broken("staging da fixture vazio".into()))?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            gpu.context
                .Map(&stage, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .map_err(|e| {
                    FixtureError::Broken(format!("Map WRITE do staging da fixture: {e}"))
                })?;
            let pitch = mapped.RowPitch as usize;
            let rows_total = h as usize + (h as usize) / 2;
            let data_ptr = mapped.pData as *mut u8;
            // DepthPitch does not bound a Texture2D mapping; the staging
            // texture created above is w x h NV12, so pitch must cover its
            // width and the rows written below stay within
            // pitch * rows_total of that verified texture.
            if data_ptr.is_null() || pitch < w as usize {
                gpu.context.Unmap(&stage, 0);
                return Err(FixtureError::Broken(format!(
                    "Map WRITE invalido: pitch {pitch}, largura {w}"
                )));
            }
            for row in 0..rows_total {
                let base = data_ptr.add(row * pitch);
                std::ptr::write_bytes(base, 128u8, w as usize);
            }
            gpu.context.Unmap(&stage, 0);
            gpu.context.CopyResource(&tex, &stage);
        }
        let tex = Arc::new(SendCom(tex));
        for i in 0..n {
            enc.push(tex.clone(), i as i64 * 333_333);
        }
        let mut aus = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while aus.len() < n && Instant::now() < deadline {
            if let Ok(au) = rx.recv_timeout(Duration::from_millis(200)) {
                aus.push(au);
            }
        }
        drop(enc);
        if aus.is_empty() {
            Err(FixtureError::Broken(
                "encoder da fixture nao produziu nenhum AU em 15 s".into(),
            ))
        } else {
            Ok(aus)
        }
    }

    /// Native Windows DXVA exercise: encode a controlled fixture, decode it (DXVA or the
    /// software fallback — never a software picture labelled GPU), then decode a second
    /// fixture at another size through the same decoder (format change). Fixture
    /// preparation failures fail the test (only a genuinely absent adapter/encoder skips).
    /// This test is not ignored: it runs in the normal suite on Windows. To watch it work
    /// on this machine run `cargo test dxva_smoke -- --nocapture` (it prints, per access
    /// unit, the exact stage where a driver refusal happens, plus backend and p95s), and
    /// exercise the forced software path in the app with `INSTSCREEN_DECODER=mfsoftware`
    /// (or `software`); `INSTSCREEN_DECODER=dxva` forces the accelerated attempt, which
    /// falls back by itself when the driver refuses.
    ///
    /// Certifying the 1.4 completion evidence on real DXVA hardware: run this smoke
    /// test, then load the GPU (or decode larger frames) and compare: the DXVA
    /// `decode_p95` (event-query completion) must rise with real decode work while
    /// any residual submission-only timing would stay ~0.5–2 ms; the staging
    /// `download_p95` must drop back to copy+Map only once completion is observed.
    /// The event is ordered ahead of the staging copy in the stream and polled
    /// after that copy is enqueued+flushed, before `Map` (see the module docs):
    /// polling a merely flushed `End` ahead of any copy was the bench regression
    /// (148–163 ms samples at <2 ms readback, ~7 fps on the RTX 4070 Ti), so this
    /// smoke also bounds the fixture's `decode_p95` well below that signature —
    /// genuine completion of these tiny frames is milliseconds, and a ≥100 ms
    /// sample here is driver-progress waiting, not decode work. Deterministic
    /// logic coverage lives in `media::decoder` tests
    /// (`gpu_completion_decode_sample`) and in the `dxva_event_poll` /
    /// `wait_for_dxva_event` / `dxva_completion` tests above; on a machine where
    /// DXVA stays in effect, this smoke proves the query path signals and every
    /// delivered DXVA picture carries a completion sample.
    #[test]
    fn dxva_smoke_decodes_fixture_or_falls_back_honestly() {
        let _com = crate::audio::ComGuard::init();
        let fixture = |w: u32, h: u32| -> Option<Vec<Vec<u8>>> {
            match encode_fixture(w, h, 6) {
                Ok(aus) => Some(aus),
                Err(FixtureError::NoHardware(reason)) => {
                    eprintln!(
                        "[dxva-smoke] sem hardware utilizavel nesta maquina ({reason}); pulando"
                    );
                    None
                }
                Err(FixtureError::Broken(reason)) => {
                    panic!("[dxva-smoke] fixture quebrada na preparacao: {reason}")
                }
            }
        };
        let Some(aus_a) = fixture(320, 180) else {
            return;
        };
        let Some(aus_b) = fixture(256, 144) else {
            return;
        };
        let mut dec = Decoder::with_override(DecOverride::Dxva).expect("decoder");
        let init = dec.metrics();
        eprintln!(
            "[dxva-smoke] init: backend={} tentativa={:?} provado={} fallbacks={}",
            init.backend.display_name(),
            init.attempted,
            init.accelerated_proven,
            init.fallbacks,
        );
        let mut sizes: Vec<(u32, u32)> = Vec::new();
        let feed = |label: &str,
                    dec: &mut Decoder,
                    aus: &[Vec<u8>],
                    sizes: &mut Vec<(u32, u32)>| {
            for (i, au) in aus.iter().enumerate() {
                let before = sizes.len();
                let outcome = match dec.decode(au, |f| {
                    assert_eq!(f.data.len(), (f.stride * f.rows * 3 / 2) as usize);
                    sizes.push((f.w, f.h));
                }) {
                    Ok(()) => "ok".to_string(),
                    Err(e) => format!("erro: {e:#}"),
                };
                let snap = dec.metrics();
                eprintln!(
                    "[dxva-smoke] {label} AU {i}: {outcome}; quadros={} backend={} provado={} fallbacks={}",
                    sizes.len() - before,
                    snap.backend.display_name(),
                    snap.accelerated_proven,
                    snap.fallbacks,
                );
            }
        };
        feed("A", &mut dec, &aus_a, &mut sizes);
        let after_a = dec.metrics();
        if after_a.backend.is_software() {
            // The driver refused DXVA at init or on some AU of segment A (possibly the
            // very first): replay A from its IDR and prove the software engine takes over.
            eprintln!(
                "[dxva-smoke] fallback software apos A (tentativa {:?}, fallbacks {}); repetindo A do IDR",
                after_a.attempted, after_a.fallbacks,
            );
            let before = sizes.len();
            feed("A-replay", &mut dec, &aus_a, &mut sizes);
            assert!(
                sizes.len() > before,
                "fallback nao decodificou apos novo IDR do segmento A (tamanhos: {sizes:?})"
            );
            assert_eq!(sizes.last(), Some(&(320, 180)));
            let now = dec.metrics();
            assert!(
                now.software_frames > after_a.software_frames,
                "quadro pos-fallback nao contado como software"
            );
        }
        // Format change on the same decoder instance.
        feed("B", &mut dec, &aus_b, &mut sizes);
        if sizes.last() != Some(&(256, 144)) {
            // A fallback taken at the resolution boundary consumes that stream's first
            // IDR path; replay segment B from its IDR on the software engine.
            eprintln!("[dxva-smoke] repetindo B do IDR apos a mudanca de formato");
            let before = sizes.len();
            feed("B-replay", &mut dec, &aus_b, &mut sizes);
            assert!(
                sizes.len() > before,
                "nenhum quadro apos novo IDR do segmento B (tamanhos: {sizes:?})"
            );
        }
        let snap = dec.metrics();
        eprintln!(
            "[dxva-smoke] backend={} attempted={:?} proven={} frames={} accel={} sw={} \
             fallbacks={} download_origin={:?} download_p95={:?} copy_p95={:?} transfer_p95={:?} \
             decode_origin={:?} decode_p95={:?} decode_latest={:?} sizes={:?}",
            snap.backend.display_name(),
            snap.attempted,
            snap.accelerated_proven,
            snap.frames,
            snap.accelerated_frames,
            snap.software_frames,
            snap.fallbacks,
            snap.download_origin,
            snap.download_p95,
            snap.copy_p95,
            snap.transfer_p95,
            snap.decode_origin,
            snap.decode_p95,
            snap.decode_latest,
            sizes,
        );
        assert!(!sizes.is_empty(), "fixture produced no pictures");
        assert!(sizes.contains(&(320, 180)), "first size missing: {sizes:?}");
        assert_eq!(sizes.last(), Some(&(256, 144)), "format change not decoded");
        assert_eq!(snap.attempted, Some(DecBackend::Dxva));
        assert_eq!(snap.frames as usize, sizes.len());
        // Every delivered picture on either MFT engine carries a decode
        // sample (retained window is not full for this fixture's handful of
        // frames): ProcessOutput(+ProcessInput) on the software engine, GPU
        // completion evidence on DXVA — never bare DXVA submission time.
        if snap.backend.is_software() {
            assert_eq!(snap.decode_origin, DecodeCostOrigin::MftProcessOutput);
        } else {
            assert_eq!(snap.decode_origin, DecodeCostOrigin::DxvaGpuCompletion);
        }
        assert_eq!(snap.decode_samples, sizes.len());
        assert!(snap.decode_latest.is_some());
        if snap.backend.is_software() {
            assert!(!snap.is_accelerated(), "software must not claim GPU");
            assert!(!snap.accelerated_proven);
            assert!(
                snap.fallbacks >= 1,
                "tentativa DXVA terminou em software sem fallback registrado"
            );
            // Software samples carry no timed download; the retained zero must
            // not be read as a measured GPU->RAM transfer of any backend.
            assert_eq!(snap.download_origin, DownloadOrigin::Unavailable);
        } else {
            assert!(
                snap.accelerated_proven,
                "DXVA claimed without a DXGI surface"
            );
            assert!(snap.is_accelerated());
            assert!(snap.accelerated_frames > 0);
            // DXVA downloads really are the staging GPU->RAM leg.
            assert_eq!(snap.download_origin, DownloadOrigin::GpuToRam);
            // Regression guard for the starved-wait signature (see the module
            // docs): genuine completion of this 320x180/256x144 fixture is
            // milliseconds; the pre-fix poll-before-copy ordering measured
            // 148-163 ms per frame on the live 1080p bench. A p95 at that scale
            // here means the wait is measuring driver progress, not decode.
            assert!(
                snap.decode_p95 < Duration::from_millis(100),
                "DXVA fixture decode_p95 {:?} has the starved-wait signature, not genuine tiny-frame decode",
                snap.decode_p95
            );
        }
    }
}
