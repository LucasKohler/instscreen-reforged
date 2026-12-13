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
}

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
    pub(crate) fn latest_decode_sample(&self) -> Option<(u64, Duration)> {
        self.metrics.latest_decode_sample()
    }

    /// Feeds one access unit; calls `on_frame` for every picture that comes out. An `Err`
    /// means the stream is damaged, has not started at a keyframe, or the accelerated
    /// engine was just abandoned for software: the caller should request an IDR.
    pub fn decode(&mut self, au: &[u8], mut on_frame: impl FnMut(Nv12)) -> Result<()> {
        match &mut self.engine {
            Engine::Soft(s) => s.decode(au, &self.pool, &mut self.metrics, &mut on_frame),
            Engine::Dxva(dx) => match dx.decode(au, &self.pool, &mut self.metrics, &mut on_frame) {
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
            },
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
    _mf: MfGuard,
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
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12),
    ) -> Result<()> {
        unsafe {
            let may_reuse = self.fmt.input_may_reuse();
            let sample = fill_input_sample(&mut self.in_sample, au, may_reuse)?;
            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(e.into());
                }
                self.drain(pool, metrics, on_frame)?;
                self.mft.ProcessInput(0, &sample, 0)?;
            }
        }
        self.drain(pool, metrics, on_frame)
    }

    fn drain(
        &mut self,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12),
    ) -> Result<()> {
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
                // `ProcessOutput` call. It becomes a decode sample only
                // if this call actually yields a picture below —
                // NEED_MORE_INPUT/STREAM_CHANGE/error iterations and
                // sample-less successes produce none. Input filling and
                // `ProcessInput` are outside it, as is the plane copy.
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
                    metrics.note_decode_sample(decode_segment);
                    on_frame(f);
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

struct DxvaDecoder {
    // Field order = drop order: MFT first, then the manager/device, `_mf` (MFShutdown) last.
    mft: IMFTransform,
    in_sample: Option<(IMFSample, IMFMediaBuffer, u32)>,
    out_pool: Vec<(ID3D11Texture2D, IMFSample)>,
    out_next: usize,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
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
            let mut d = Self {
                mft,
                in_sample: None,
                out_pool: Vec::new(),
                out_next: 0,
                staging: None,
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
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12),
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
        on_frame: &mut impl FnMut(Nv12),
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
            let (returned, result, decode_segment) = unsafe {
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(supplied),
                    ..Default::default()
                }];
                let mut status = 0u32;
                // Decode segment for this iteration (1.4): the elapsed
                // `ProcessOutput` call, charged only when the sample it
                // produced survives verification/copy below and is
                // delivered. GPU completion surfacing at the staging
                // `Map` stays in the download leg, not here.
                let output_started = Instant::now();
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                let decode_segment = output_started.elapsed();
                let [o] = out;
                drop(std::mem::ManuallyDrop::into_inner(o.pEvents));
                (
                    std::mem::ManuallyDrop::into_inner(o.pSample),
                    r,
                    decode_segment,
                )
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
            match self.copy_surface(&sample, decode_segment, pool, metrics, on_frame) {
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

    /// Verifies one output sample really is a D3D11 NV12 surface, stages it to RAM
    /// (timed as download) and copies the visible crop into a pooled NV12 (timed as
    /// plane copy). Any verification failure is a DXVA refusal, not a software picture.
    fn copy_surface(
        &mut self,
        sample: &IMFSample,
        decode_segment: Duration,
        pool: &Nv12Pool,
        metrics: &mut DecMetricsTracker,
        on_frame: &mut impl FnMut(Nv12),
    ) -> std::result::Result<(), DxvaOutcome> {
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

        // Download: staging copy (respecting the subresource the DXGI buffer named,
        // whole surface) plus the Map that synchronizes it. This is the effective
        // GPU->RAM transfer; the CPU plane copy below is measured apart from it.
        let download_started = Instant::now();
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
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let staged = unsafe {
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
        metrics.note_decode_sample(decode_segment);
        on_frame(frame);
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
             fallbacks={} download_origin={:?} download_p95={:?} copy_p95={:?} transfer_p95={:?} sizes={:?}",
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
            sizes,
        );
        assert!(!sizes.is_empty(), "fixture produced no pictures");
        assert!(sizes.contains(&(320, 180)), "first size missing: {sizes:?}");
        assert_eq!(sizes.last(), Some(&(256, 144)), "format change not decoded");
        assert_eq!(snap.attempted, Some(DecBackend::Dxva));
        assert_eq!(snap.frames as usize, sizes.len());
        // Every delivered picture on either MFT engine carries its
        // `ProcessOutput` decode segment (retained window is not full
        // for this fixture's handful of frames).
        assert_eq!(snap.decode_origin, DecodeCostOrigin::MftProcessOutput);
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
        }
    }
}
