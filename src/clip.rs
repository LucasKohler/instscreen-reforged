//! Plays a downloaded video (mp4) inside the chat: Media Foundation's Source Reader decodes it
//! to RGB frames (for an egui texture) and float PCM (to the speakers), paced by the wall clock.

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{HSTRING, Interface};

use crate::playback::{Playback, Tuning};

/// RGBA picture: (width, height, pixels).
pub type Frame = (usize, usize, Vec<u8>);

/// Audio is handed to the speakers this early, so it comes out with its picture.
const LEAD: Duration = Duration::from_millis(120);
const OUT: Tuning = Tuning {
    target_ms: 60,
    max_ms: 600,
    device_ms: 20,
};

pub struct Clip {
    frame: Arc<Mutex<Option<Frame>>>,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl Clip {
    pub fn play(path: std::path::PathBuf, ctx: eframe::egui::Context) -> Self {
        let frame = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (f, s, d) = (frame.clone(), stop.clone(), done.clone());
        let _ = std::thread::Builder::new()
            .name("instscreen-video".into())
            .spawn(move || {
                if let Err(e) = run(&path, &f, &s, &ctx) {
                    eprintln!("video {}: {e:#}", path.display());
                }
                d.store(true, Relaxed);
                ctx.request_repaint();
            });
        Self { frame, stop, done }
    }

    /// The newest picture not drawn yet.
    pub fn take(&self) -> Option<Frame> {
        self.frame.lock().ok()?.take()
    }

    pub fn finished(&self) -> bool {
        self.done.load(Relaxed)
    }
}

impl Drop for Clip {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

/// Next sample of one stream: (time in 100 ns, sample); None at the end.
fn read(r: &IMFSourceReader, stream: u32) -> Option<(i64, IMFSample)> {
    loop {
        let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
        unsafe {
            r.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))
                .ok()?
        };
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return None;
        }
        if let Some(s) = s {
            return Some((ts, s));
        }
    }
}

fn run(
    path: &std::path::Path,
    frame: &Mutex<Option<Frame>>,
    stop: &AtomicBool,
    ctx: &eframe::egui::Context,
) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("atributos")?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)
            .context("vídeo ilegível")?;

        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        r.SetCurrentMediaType(VIDEO, None, &t)
            .context("formato de vídeo não suportado")?;
        let size = r.GetCurrentMediaType(VIDEO)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);

        // A clip without sound (or an unreadable track) still plays, silently.
        let a = MFCreateMediaType()?;
        a.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        a.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        let sound = r.SetCurrentMediaType(AUDIO, None, &a).ok().and_then(|_| {
            let t = r.GetCurrentMediaType(AUDIO).ok()?;
            let ch = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).ok()?.max(1) as usize;
            let rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).ok()?;
            let out = Playback::start(Arc::new(AtomicU32::new(1f32.to_bits())), OUT).ok()?;
            Some((ch, rate, out))
        });

        let start = Instant::now();
        let at = |ts: i64| start + Duration::from_nanos(ts.max(0) as u64 * 100);
        let mut v = read(&r, VIDEO);
        let mut au = sound.as_ref().and_then(|_| read(&r, AUDIO));
        while !stop.load(Relaxed) {
            // Whichever is due first: the next picture, or the next bit of sound (LEAD early).
            let audio_first = match (&v, &au) {
                (None, None) => break,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (Some((tv, _)), Some((ta, _))) => at(*ta) - LEAD < at(*tv),
            };
            let (ts, s) = if audio_first { au.as_ref() } else { v.as_ref() }.unwrap();
            let due = if audio_first { at(*ts) - LEAD } else { at(*ts) };
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait.min(Duration::from_millis(50)));
                continue; // re-checks stop
            }
            let buf = s.ConvertToContiguousBuffer()?;
            if audio_first {
                let (ch, rate, out) = sound.as_ref().unwrap();
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                let pcm = std::slice::from_raw_parts(p as *const f32, len as usize / 4).to_vec();
                buf.Unlock()?;
                out.push(&to_48k_stereo(&pcm, *ch, *rate));
                au = read(&r, AUDIO);
            } else {
                let rgba = match buf.cast::<IMF2DBuffer>() {
                    Ok(b2) => {
                        let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
                        b2.Lock2D(&mut p, &mut pitch)?;
                        let px = copy_bgrx(p, pitch as isize, w, h);
                        b2.Unlock2D()?;
                        px
                    }
                    Err(_) => {
                        let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                        buf.Lock(&mut p, None, Some(&mut len))?;
                        let px = if len as usize >= w * h * 4 {
                            copy_bgrx(p, (w * 4) as isize, w, h)
                        } else {
                            vec![]
                        };
                        buf.Unlock()?;
                        px
                    }
                };
                if !rgba.is_empty() {
                    if let Ok(mut f) = frame.lock() {
                        *f = Some((w, h, rgba));
                    }
                    ctx.request_repaint();
                }
                v = read(&r, VIDEO);
            }
        }
        if sound.is_some() && !stop.load(Relaxed) {
            std::thread::sleep(LEAD); // let the last bit of sound play out
        }
        Ok(())
    }
}

/// BGRX rows (`pitch` may be negative for bottom-up) -> RGBA.
unsafe fn copy_bgrx(p: *const u8, pitch: isize, w: usize, h: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = unsafe { std::slice::from_raw_parts(p.offset(y as isize * pitch), w * 4) };
        for px in row.chunks_exact(4) {
            out.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    out
}

/// Interleaved PCM of any rate/channel count -> 48 kHz stereo (nearest-sample resampling).
fn to_48k_stereo(pcm: &[f32], ch: usize, rate: u32) -> Vec<f32> {
    let frames = pcm.len() / ch;
    let n = frames * 48_000 / rate.max(1) as usize;
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let f = (i * rate as usize / 48_000).min(frames.saturating_sub(1));
        let l = pcm[f * ch];
        let r = if ch > 1 { pcm[f * ch + 1] } else { l };
        out.extend_from_slice(&[l, r]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample() {
        assert_eq!(to_48k_stereo(&[1.0, 2.0], 1, 48_000), vec![1.0, 1.0, 2.0, 2.0]);
        assert_eq!(to_48k_stereo(&[0.5; 441 * 2], 2, 44_100).len(), 480 * 2);
        assert!(to_48k_stereo(&[], 2, 44_100).is_empty());
    }

    #[test]
    #[ignore = "toca o mp4 em INSTSCREEN_MP4"]
    fn plays_file() {
        let path = std::env::var("INSTSCREEN_MP4").unwrap().into();
        let c = Clip::play(path, eframe::egui::Context::default());
        let mut frames = 0;
        while !c.finished() {
            if let Some((w, h, px)) = c.take() {
                assert_eq!(px.len(), w * h * 4);
                frames += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        eprintln!("{frames} quadros");
        assert!(frames > 10);
    }
}
