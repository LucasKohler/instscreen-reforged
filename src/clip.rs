//! Plays a downloaded video (mp4, mov, wmv...) inside the chat, with pause, seek and volume: Media Foundation's Source Reader decodes it
//! to RGB frames (for an egui texture) and float PCM (to the speakers), paced by the wall clock.

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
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

/// What the UI and the player thread share.
#[derive(Default)]
struct Shared {
    frame: Mutex<Option<Frame>>,
    stop: AtomicBool,
    done: AtomicBool,
    paused: AtomicBool,
    /// Jump here (ms) on the next loop turn.
    seek: Mutex<Option<u64>>,
    pos_ms: AtomicU64,
    dur_ms: AtomicU64,
}

pub struct Clip {
    sh: Arc<Shared>,
    /// 0..1 as f32 bits, read by the speakers on every buffer fill.
    pub volume: Arc<AtomicU32>,
}

impl Clip {
    pub fn play(path: std::path::PathBuf, ctx: eframe::egui::Context, volume: f32) -> Self {
        let sh = Arc::new(Shared::default());
        let volume = Arc::new(AtomicU32::new(volume.to_bits()));
        let (s, vol) = (sh.clone(), volume.clone());
        let _ = std::thread::Builder::new()
            .name("instscreen-video".into())
            .spawn(move || {
                if let Err(e) = run(&path, &s, vol, &ctx) {
                    eprintln!("video {}: {e:#}", path.display());
                }
                s.done.store(true, Relaxed);
                ctx.request_repaint();
            });
        Self { sh, volume }
    }

    /// The newest picture not drawn yet.
    pub fn take(&self) -> Option<Frame> {
        self.sh.frame.lock().ok()?.take()
    }

    pub fn finished(&self) -> bool {
        self.sh.done.load(Relaxed)
    }

    pub fn paused(&self) -> bool {
        self.sh.paused.load(Relaxed)
    }

    pub fn set_paused(&self, p: bool) {
        self.sh.paused.store(p, Relaxed);
    }

    /// (position, duration) in seconds; duration 0 while unknown.
    pub fn times(&self) -> (f32, f32) {
        let ms = |a: &AtomicU64| a.load(Relaxed) as f32 / 1000.0;
        (ms(&self.sh.pos_ms), ms(&self.sh.dur_ms))
    }

    pub fn seek(&self, secs: f32) {
        let ms = (secs.max(0.0) * 1000.0) as u64;
        self.sh.pos_ms.store(ms, Relaxed);
        if let Ok(mut s) = self.sh.seek.lock() {
            *s = Some(ms);
        }
    }
}

impl Drop for Clip {
    fn drop(&mut self) {
        self.sh.stop.store(true, Relaxed);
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
    sh: &Shared,
    volume: Arc<AtomicU32>,
    ctx: &eframe::egui::Context,
) -> Result<()> {
    let (frame, stop) = (&sh.frame, &sh.stop);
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
            let out = Playback::start(volume, OUT).ok()?;
            Some((ch, rate, out))
        });

        if let Ok(d) = r.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) {
            sh.dur_ms.store(u64::try_from(&d).unwrap_or(0) / 10_000, Relaxed);
        }
        let flush = || {
            if let Some((_, _, out)) = &sound {
                out.remove(0); // drop queued sound (pause, seek)
            }
        };
        // Wall clock of media time 0; moves forward while paused and on seeks.
        let mut start = Instant::now();
        let at = |start: Instant, ts: i64| start + Duration::from_nanos(ts.max(0) as u64 * 100);
        let mut v = read(&r, VIDEO);
        let mut au = sound.as_ref().and_then(|_| read(&r, AUDIO));
        // After a seek: sound before here is skipped (the reader lands on the keyframe before).
        let mut skip_to = 0i64;
        while !stop.load(Relaxed) {
            let jump = sh.seek.lock().ok().and_then(|mut s| s.take());
            if let Some(ms) = jump {
                let ts = ms as i64 * 10_000;
                r.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from(ts))?;
                flush();
                v = read(&r, VIDEO);
                au = sound.as_ref().and_then(|_| read(&r, AUDIO));
                skip_to = ts;
                start = Instant::now() - Duration::from_millis(ms);
                continue;
            }
            if sh.paused.load(Relaxed) {
                flush();
                let t = Instant::now();
                std::thread::sleep(Duration::from_millis(30));
                start += t.elapsed();
                continue;
            }
            // Whichever is due first: the next picture, or the next bit of sound (LEAD early).
            let audio_first = match (&v, &au) {
                (None, None) => break,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (Some((tv, _)), Some((ta, _))) => at(start, *ta) - LEAD < at(start, *tv),
            };
            let (ts, s) = if audio_first { au.as_ref() } else { v.as_ref() }.unwrap();
            let due = if audio_first { at(start, *ts) - LEAD } else { at(start, *ts) };
            if audio_first && *ts < skip_to {
                au = read(&r, AUDIO);
                continue;
            }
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
                sh.pos_ms.store((*ts).max(0) as u64 / 10_000, Relaxed);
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
        let c = Clip::play(path, eframe::egui::Context::default(), 1.0);
        std::thread::sleep(Duration::from_millis(500));
        let (_, dur) = c.times();
        assert!(dur > 1.0, "duração {dur}");
        // Pause holds the position; a seek near the end jumps there.
        c.set_paused(true);
        std::thread::sleep(Duration::from_millis(100));
        let held = c.times().0;
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(c.times().0, held);
        c.seek(dur - 1.0);
        c.set_paused(false);
        std::thread::sleep(Duration::from_millis(300));
        assert!(c.times().0 >= dur - 3.0, "seek: {:?}", c.times());
        let mut frames = 0;
        while !c.finished() {
            if let Some((w, h, px)) = c.take() {
                assert_eq!(px.len(), w * h * 4);
                frames += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        eprintln!("{frames} quadros");
        assert!(frames > 5);
    }
}
