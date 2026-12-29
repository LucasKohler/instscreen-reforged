//! Webcam as a stream source: Media Foundation's Source Reader hands RGB32 frames that we upload
//! into one BGRA texture, so the rest of the pipeline (convert + encode) is the same as for WGC.

pub(crate) use crate::media::webcam::*;

use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::sync::atomic::{
    AtomicBool, AtomicI64,
    Ordering::{Relaxed, Release},
};
use std::sync::{Arc, Mutex};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, PWSTR};

use crate::audio::ComGuard;
use crate::capture::{OnFrame, Source};
use crate::encoder::MfGuard;
use crate::gpu::{Gpu, SendCom};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Caller must hold `ComGuard` and `MfGuard`.
fn devices_in_mf() -> Result<Vec<IMFActivate>> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("atributos")?;
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        let (mut list, mut n) = (std::ptr::null_mut(), 0u32);
        MFEnumDeviceSources(&attrs, &mut list, &mut n)?;
        if list.is_null() {
            return Ok(vec![]);
        }
        let out = std::slice::from_raw_parts_mut(list, n as usize)
            .iter_mut()
            .filter_map(|a| a.take())
            .collect();
        CoTaskMemFree(Some(list as _));
        Ok(out)
    }
}

fn string(a: &IMFActivate, key: &GUID) -> Option<String> {
    unsafe {
        let (mut p, mut len) = (PWSTR::null(), 0u32);
        a.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

pub fn list() -> Vec<Source> {
    let _com = ComGuard::init();
    let Ok(_mf) = MfGuard::init() else {
        return vec![];
    };
    devices_in_mf()
        .unwrap_or_default()
        .iter()
        .filter_map(|a| {
            Some(Source::Webcam {
                name: string(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)?,
                link: string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)?,
            })
        })
        .collect()
}

/// Some cameras drop off the device list for 1-3 s after being closed, so stop -> start
/// (or the size probe right before streaming) retries instead of failing.
fn open(link: &str) -> Result<(IMFSourceReader, u32, u32, isize)> {
    open_until(link, || false)
}

/// Opens the camera with a cancellable retry loop.
fn open_until(link: &str, stop: impl Fn() -> bool) -> Result<(IMFSourceReader, u32, u32, isize)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if stop() {
            bail!("prévia da webcam cancelada");
        }
        match open_once(link) {
            Err(_) if std::time::Instant::now() < deadline => {
                let nap_until = std::time::Instant::now() + std::time::Duration::from_millis(250);
                while std::time::Instant::now() < nap_until {
                    if stop() {
                        bail!("prévia da webcam cancelada");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            r => return r,
        }
    }
}

/// Opens the camera at its largest mode up to 1080p (then highest fps), delivering RGB32.
fn open_once(link: &str) -> Result<(IMFSourceReader, u32, u32, isize)> {
    let act = devices_in_mf()?
        .into_iter()
        .find(|a| {
            string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).as_deref()
                == Some(link)
        })
        .ok_or_else(|| anyhow!("webcam desconectada"))?;
    unsafe {
        let src: IMFMediaSource = act.ActivateObject().context("webcam em uso ou bloqueada")?;
        let reader_res = (|| -> Result<IMFSourceReader> {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.context("atributos")?;
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            Ok(MFCreateSourceReaderFromMediaSource(&src, &attrs)?)
        })();
        let r = match reader_res {
            Ok(r) => r,
            Err(e) => {
                let _ = src.Shutdown();
                return Err(e);
            }
        };

        let mut candidates: Vec<((u64, u32), IMFMediaType)> = Vec::new();
        for i in 0.. {
            let Ok(t) = r.GetNativeMediaType(VIDEO, i) else {
                break;
            };
            let (Ok(size), Ok(rate)) = (
                t.GetUINT64(&MF_MT_FRAME_SIZE),
                t.GetUINT64(&MF_MT_FRAME_RATE),
            ) else {
                continue;
            };
            let area = (size >> 32) * (size & 0xffff_ffff);
            let fps = ((rate >> 32) / (rate & 0xffff_ffff).max(1)) as u32;
            candidates.push(((area, fps), t));
        }
        let keys: Vec<(u64, u32)> = candidates.iter().map(|(k, _)| *k).collect();
        if let Some(idx) = pick_best_mode(&keys) {
            r.SetCurrentMediaType(VIDEO, None, &candidates[idx].1)?;
        }
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        r.SetCurrentMediaType(VIDEO, None, &t)
            .context("formato da webcam não suportado")?;
        let (w, h, stride) = current_format(&r)?;
        SIZES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(link.to_string(), (w, h));
        Ok((r, w, h, stride))
    }
}

unsafe fn current_format(r: &IMFSourceReader) -> Result<(u32, u32, isize)> {
    unsafe {
        let cur = r.GetCurrentMediaType(VIDEO)?;
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = ((size >> 32) as u32, (size & 0xffff_ffff) as u32);
        let stride = cur
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| s as i32 as isize)
            .unwrap_or((w * 4) as isize);
        Ok((w, h, stride))
    }
}

/// Frame size of each camera already opened, by link. The mode choice is deterministic, and
/// opening + closing a camera just to read its size takes ~0.7 s on the UI thread.
static SIZES: Mutex<BTreeMap<String, (u32, u32)>> = Mutex::new(BTreeMap::new());

/// Makes `size` answer for a camera that does not exist, so only the opening fails.
#[cfg(test)]
pub(crate) fn set_test_size(link: &str, size: (u32, u32)) {
    SIZES.lock().unwrap().insert(link.to_string(), size);
}

pub fn size(link: &str) -> Result<(u32, u32)> {
    let known = SIZES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(link)
        .copied();
    // An unplugged camera still fails: `Cam::start` opens the real device right after this.
    if let Some(size) = known {
        return Ok(size);
    }
    // The reader closes on this worker: closing takes longer than opening and nobody waits for it.
    let link = link.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("instscreen-webcam-size".into())
        .spawn(move || {
            let _com = ComGuard::init();
            let _mf = match MfGuard::init() {
                Ok(g) => g,
                Err(e) => {
                    let _ = tx.send(Err(e.into()));
                    return;
                }
            };
            let _ = match open(&link) {
                Ok((_reader, w, h, _)) => tx.send(Ok((w, h))),
                Err(e) => tx.send(Err(e)),
            };
        })?;
    rx.recv().map_err(|_| anyhow!("webcam: thread morreu"))?
}

/// Reader thread; stops (and releases the camera) on drop.
pub struct Cam {
    stop: Arc<AtomicBool>,
    /// Frame callback, taken by `drop`: no frame is delivered after that.
    sink: Arc<Mutex<Option<OnFrame>>>,
    error: Arc<Mutex<Option<String>>>,
}

impl Drop for Cam {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        // Waits only for a frame being delivered right now, never for ReadSample or for closing
        // the camera (~0.8 s in the driver): both finish on the worker.
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(sink);
    }
}

impl Cam {
    /// Returns at once: opening the camera takes ~0.4 s and stays on the worker. A failure sets
    /// `open_error` and then `closed`.
    pub fn start(
        gpu: &Gpu,
        link: &str,
        fps: u32,
        on_frame: OnFrame,
        closed: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (dev, ctx) = (SendCom(gpu.device.clone()), SendCom(gpu.context.clone()));
        let link = link.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let sink = Arc::new(Mutex::new(Some(on_frame)));
        let sink2 = sink.clone();
        let error = Arc::new(Mutex::new(None));
        let error2 = error.clone();
        std::thread::Builder::new()
            .name("instscreen-webcam".into())
            .spawn(move || {
                crate::prio::below_normal("Capture");
                let fail = |e: anyhow::Error| {
                    *error2.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{e:#}"));
                    closed.store(true, Release);
                };
                let _com = ComGuard::init();
                let _mf = match MfGuard::init() {
                    Ok(g) => g,
                    Err(e) => return fail(e.into()),
                };
                let (dev, ctx) = (&dev, &ctx);
                let (r, mut w, mut h, mut stride) = match open(&link) {
                    Ok(v) => v,
                    Err(e) => return fail(e),
                };
                let mut tex = match texture(&dev.0, w, h) {
                    Ok(t) => t,
                    Err(e) => return fail(e),
                };
                let interval = 10_000_000 / fps.max(1) as i64;
                let due = AtomicI64::new(0);
                // Scratch flip buffer allocated lazily only for bottom-up webcam buffers.
                let mut px: Vec<u8> = Vec::new();
                while !stop2.load(Relaxed) {
                    let (mut flags, mut s) = (0u32, None);
                    let ok = unsafe {
                        r.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut s))
                    };
                    if ok.is_err()
                        || flags
                            & (MF_SOURCE_READERF_ERROR.0 as u32
                                | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)
                            != 0
                    {
                        closed.store(true, Relaxed); // unplugged or taken by another app
                        break;
                    }
                    if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0
                        && let Ok((nw, nh, ns)) = unsafe { current_format(&r) }
                    {
                        if nw >= 2 && nh >= 2 && (nw != w || nh != h) {
                            if let Ok(nt) = texture(&dev.0, nw, nh) {
                                (w, h, stride, tex) = (nw, nh, ns, nt);
                                px.clear();
                            }
                        } else {
                            stride = ns;
                        }
                    }
                    let Some(s) = s else { continue };
                    let t = crate::rtc::qpc_now_100ns();
                    if !crate::capture::limiter_accept(&due, t, interval) {
                        continue;
                    }
                    if unsafe { upload_sample(&ctx.0, &tex, &s, &mut px, w, h, stride) }.is_err() {
                        continue;
                    }
                    match sink2.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                        Some(on_frame) => on_frame(&tex, t),
                        None => break,
                    }
                }
            })?;
        Ok(Self { stop, sink, error })
    }

    /// Why the camera could not be opened, if it could not.
    pub fn open_error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn texture(dev: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        ..Default::default()
    };
    let mut tex = None;
    unsafe { dev.CreateTexture2D(&desc, None, Some(&mut tex))? };
    tex.context("textura da webcam")
}

/// Uploads an MF RGB32 sample directly to `tex` when top-down (zero intermediate CPU copy),
/// or flips into `scratch` first when the buffer is bottom-up (negative pitch).
unsafe fn upload_sample(
    ctx: &ID3D11DeviceContext,
    tex: &ID3D11Texture2D,
    s: &IMFSample,
    scratch: &mut Vec<u8>,
    w: u32,
    h: u32,
    default_stride: isize,
) -> Result<()> {
    let row = (w * 4) as usize;
    unsafe {
        let buf = s.ConvertToContiguousBuffer()?;
        let (p, pitch, b2) = match windows::core::Interface::cast::<IMF2DBuffer>(&buf) {
            Ok(b2) => {
                let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
                b2.Lock2D(&mut p, &mut pitch)?;
                if p.is_null() || pitch.unsigned_abs() < w * 4 {
                    let _ = b2.Unlock2D();
                    return Err(anyhow!("frame inválido"));
                }
                (p, pitch as isize, Some(b2))
            }
            Err(_) => {
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                let abs_stride = default_stride.unsigned_abs().max(row);
                if p.is_null() || (len as usize) < abs_stride * h as usize {
                    buf.Unlock()?;
                    return Err(anyhow!("frame curto"));
                }
                let start = if default_stride < 0 {
                    p.add(abs_stride * (h as usize - 1))
                } else {
                    p
                };
                (
                    start,
                    if default_stride < 0 {
                        -(abs_stride as isize)
                    } else {
                        abs_stride as isize
                    },
                    None,
                )
            }
        };
        if pitch >= row as isize {
            ctx.UpdateSubresource(tex, 0, None, p as _, pitch as u32, 0);
        } else {
            let need = row * h as usize;
            if scratch.len() != need {
                scratch.resize(need, 0);
            }
            for y in 0..h as usize {
                let src = std::slice::from_raw_parts(p.offset(y as isize * pitch), row);
                scratch[y * row..(y + 1) * row].copy_from_slice(src);
            }
            ctx.UpdateSubresource(tex, 0, None, scratch.as_ptr() as _, w * 4, 0);
        }
        match b2 {
            Some(b2) => b2.Unlock2D()?,
            None => buf.Unlock()?,
        }
    }
    Ok(())
}

/// Converts one MF RGB32 sample (BGRA/BGRX memory layout, possibly bottom-up) into
/// tightly packed top-down RGBA pixels.
#[allow(dead_code)]
unsafe fn sample_to_rgba(s: &IMFSample, w: u32, h: u32, default_stride: isize) -> Result<Vec<u8>> {
    let row = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow!("largura inválida"))?;
    if w == 0 || h == 0 || default_stride.unsigned_abs() < row {
        bail!("frame inválido");
    }
    let len = row
        .checked_mul(h as usize)
        .ok_or_else(|| anyhow!("tamanho inválido"))?;
    unsafe {
        let buf = s.ConvertToContiguousBuffer()?;
        let (p, pitch, b2) = match windows::core::Interface::cast::<IMF2DBuffer>(&buf) {
            Ok(b2) => {
                let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
                b2.Lock2D(&mut p, &mut pitch)?;
                if p.is_null() || pitch.unsigned_abs() < w * 4 {
                    let _ = b2.Unlock2D();
                    return Err(anyhow!("frame inválido"));
                }
                (p, pitch as isize, Some(b2))
            }
            Err(_) => {
                let (mut p, mut len_buf) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len_buf))?;
                let abs_stride = default_stride.unsigned_abs().max(row);
                if p.is_null() || (len_buf as usize) < abs_stride * h as usize {
                    let _ = buf.Unlock();
                    return Err(anyhow!("frame curto"));
                }
                let start = if default_stride < 0 {
                    p.add(abs_stride * (h as usize - 1))
                } else {
                    p
                };
                (
                    start,
                    if default_stride < 0 {
                        -(abs_stride as isize)
                    } else {
                        abs_stride as isize
                    },
                    None,
                )
            }
        };
        let mut out = vec![0u8; len];
        for y in 0..h as usize {
            let src = std::slice::from_raw_parts(p.offset(y as isize * pitch), row);
            let dst = &mut out[y * row..(y + 1) * row];
            let (src_px, _) = src.as_chunks::<4>();
            let (dst_px, _) = dst.as_chunks_mut::<4>();
            for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        }
        let unlock = match b2 {
            Some(b2) => b2.Unlock2D().map_err(anyhow::Error::from),
            None => buf.Unlock().map_err(anyhow::Error::from),
        };
        unlock?;
        Ok(out)
    }
}

#[allow(dead_code)] // public pre-live preview API for Tela 02 and contract tests
impl WebcamPreview {
    /// Starts a local RGBA preview for `link` (a Device Source symbolic link).
    pub fn start(link: &str) -> Result<Self> {
        Self::start_with_slot(link, WebcamPreviewSlot::new())
    }

    fn start_with_slot(link: &str, slot: WebcamPreviewSlot) -> Result<Self> {
        #[cfg(test)]
        if let Some(result) = test_preview(link, slot.clone()) {
            return result;
        }
        if link.trim().is_empty() {
            bail!("caminho de webcam inválido");
        }
        let link = link.to_string();
        let preview = WebcamPreview::spawn(slot, "instscreen-webcam-preview", move |ctx| {
            crate::prio::below_normal("Capture");
            let _com = ComGuard::init();
            let _mf = match MfGuard::init() {
                Ok(g) => g,
                Err(e) => {
                    ctx.fail(format!("{e:#}"));
                    return;
                }
            };
            let (r, mut w, mut h, mut stride) = match open_until(&link, || ctx.stop_requested()) {
                Ok(v) => v,
                Err(e) => {
                    if !ctx.stop_requested() {
                        ctx.fail(format!("{e:#}"));
                    }
                    return;
                }
            };
            if ctx.stop_requested() {
                return;
            }
            // No `set_cancel` here: `IMFMediaSource::Shutdown` does not wake a pending
            // synchronous `ReadSample`, so shutting the camera down from the UI thread left this
            // worker blocked forever and froze the app. The stop flag is seen at the next frame;
            // releasing the reader then shuts the camera down.
            while !ctx.stop_requested() {
                let (mut flags, mut s) = (0u32, None);
                let ok =
                    unsafe { r.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut s)) };
                if ctx.stop_requested() {
                    break;
                }
                if ok.is_err()
                    || flags
                        & (MF_SOURCE_READERF_ERROR.0 as u32
                            | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)
                        != 0
                {
                    ctx.fail("A webcam foi desconectada.");
                    break;
                }
                if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0
                    && let Ok((nw, nh, ns)) = unsafe { current_format(&r) }
                    && nw > 0
                    && nh > 0
                {
                    (w, h, stride) = (nw, nh, ns);
                }
                let Some(s) = s else { continue };
                if ctx.stop_requested() {
                    break;
                }
                if let Ok(rgba) = unsafe { sample_to_rgba(&s, w, h, stride) } {
                    ctx.publish(w, h, rgba);
                }
            }
        })?;
        // Closing the camera takes ~0.8 s in the driver; `open_until` retries meanwhile.
        Ok(preview.releasing_in_background())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn webcam_preview_start_is_non_blocking_and_publishes_open_failure() {
        let started = std::time::Instant::now();
        let preview = super::WebcamPreview::start("instscreen-no-such-camera")
            .expect("prévia inicia em background sem esperar retries/abertura");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "start bloqueou a UI por {:?} durante a abertura",
            started.elapsed()
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(7);
        let error = loop {
            if let Some(e) = preview.error() {
                break e;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "falha de abertura não foi publicada em last_error"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(
            error.to_ascii_lowercase().contains("desconectada"),
            "erro inesperado: {error}"
        );
        let dropped = std::time::Instant::now();
        drop(preview);
        assert!(
            dropped.elapsed() < std::time::Duration::from_secs(2),
            "Drop da prévia bloqueou por {:?}",
            dropped.elapsed()
        );
    }

    /// Needs a camera: `cargo test webcam -- --ignored`.
    #[test]
    #[ignore]
    fn webcam_delivers_frames() {
        let cams = super::list();
        let Some(super::Source::Webcam { link, .. }) = cams.first() else {
            panic!("nenhuma webcam");
        };
        let gpu = crate::gpu::Gpu::new().unwrap();
        let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let n2 = n.clone();
        let closed = std::sync::Arc::new(super::AtomicBool::new(false));
        let cb = Box::new(move |_: &super::ID3D11Texture2D, _| {
            n2.fetch_add(1, super::Relaxed);
        });
        let cam = super::Cam::start(&gpu, link, 30, cb, closed).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        drop(cam);
        assert!(n.load(super::Relaxed) > 10, "{cams:?}");
    }

    #[test]
    #[ignore]
    fn webcam_encodes() {
        let src = super::list().into_iter().next().expect("nenhuma webcam");
        let gpu = std::sync::Arc::new(crate::gpu::Gpu::new().unwrap());
        let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let n2 = n.clone();
        let preset = crate::pipeline::Preset::ALL[0].1;
        let p = crate::pipeline::VideoPipeline::start(gpu, &src, preset, false, move |_| {
            n2.fetch_add(1, super::Relaxed);
        })
        .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        drop(p);
        assert!(n.load(super::Relaxed) > 10);
    }

    #[test]
    fn cam_open_failure_is_reported_without_blocking_the_caller() {
        use std::time::{Duration, Instant};
        let Ok(gpu) = crate::gpu::Gpu::new() else {
            eprintln!("skip: sem GPU");
            return;
        };
        let closed = std::sync::Arc::new(super::AtomicBool::new(false));
        let cb = Box::new(|_: &super::ID3D11Texture2D, _| panic!("quadro sem câmera"));
        let cam = super::Cam::start(&gpu, "webcam-inexistente", 30, cb, closed.clone())
            .expect("a falha de abertura não volta por aqui");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !closed.load(std::sync::atomic::Ordering::Acquire) {
            assert!(Instant::now() < deadline, "a falha não foi publicada");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cam.open_error().is_some());
    }

    /// Needs a camera: `cargo test webcam_preview_cycles -- --ignored --nocapture`.
    /// Mirrors the UI thread (STA, no message pump while dropping).
    #[test]
    #[ignore]
    fn webcam_preview_cycles_never_block_the_ui_thread() {
        use std::time::{Duration, Instant};
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
        }
        let t = Instant::now();
        let cams = super::list();
        println!("list: {:?}", t.elapsed());
        let Some(super::Source::Webcam { link, .. }) = cams.first() else {
            panic!("nenhuma webcam");
        };
        // 0 ms: dropped while opening; the others: dropped while streaming.
        for wait_ms in [1500u64, 0, 200, 800, 2500, 1500] {
            let t = Instant::now();
            let preview = super::WebcamPreview::start(link).unwrap();
            let start = t.elapsed();
            let mut first = None;
            let mut size = (0, 0);
            while t.elapsed() < Duration::from_millis(wait_ms) {
                if let Some(f) = preview.latest() {
                    first.get_or_insert_with(|| t.elapsed());
                    size = (f.width, f.height);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let seq = preview.latest().map(|f| f.seq);
            let error = preview.error();
            let t = Instant::now();
            drop(preview);
            let dropped = t.elapsed();
            println!(
                "wait {wait_ms} ms: start {start:?}, first {first:?}, {size:?}, seq {seq:?}, err {error:?}, drop {dropped:?}"
            );
            assert!(
                dropped < Duration::from_millis(50),
                "Drop bloqueou a UI por {dropped:?}"
            );
        }
        // Prévia -> ao vivo: a captura reabre a câmera logo depois do Drop.
        let preview = super::WebcamPreview::start(link).unwrap();
        while preview.latest().is_none() && preview.error().is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let t = Instant::now();
        drop(preview);
        println!("handover drop {:?}", t.elapsed());
        let gpu = crate::gpu::Gpu::new().unwrap();
        for round in 0..3 {
            let t = Instant::now();
            println!("size {:?} em {:?}", super::size(link), t.elapsed());
            let t = Instant::now();
            let closed = std::sync::Arc::new(super::AtomicBool::new(false));
            let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
            let n2 = n.clone();
            let cb = Box::new(move |_: &super::ID3D11Texture2D, _| {
                n2.fetch_add(1, super::Relaxed);
            });
            let cam = super::Cam::start(&gpu, link, 30, cb, closed.clone()).unwrap();
            let started = t.elapsed();
            println!("Cam::start {started:?}");
            assert!(
                started < Duration::from_millis(50),
                "Cam::start bloqueou a UI por {started:?}"
            );
            std::thread::sleep(Duration::from_secs(3));
            println!("round {round}: frames {n:?} closed {closed:?}");
            let t = Instant::now();
            drop(cam);
            let dropped = t.elapsed();
            println!("Cam::drop {dropped:?}");
            assert!(n.load(super::Relaxed) > 0, "a captura não recebeu quadros");
            assert!(!closed.load(super::Relaxed), "a câmera caiu na passagem");
            assert!(
                dropped < Duration::from_millis(50),
                "Cam::drop bloqueou a UI por {dropped:?}"
            );
        }
    }
}
