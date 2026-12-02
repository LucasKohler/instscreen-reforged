//! Audio out: decoded Opus (48 kHz stereo f32) -> default speakers via WASAPI.
//! One small jitter buffer per source (each voice-chat member, or the one stream), mixed on output:
//! a source starts playing at `target`, and is cut back to `target` when it grows past `max`.

use anyhow::{Context, Result, anyhow};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::audio::{ComGuard, Event, RATE, wave_format};

/// Interleaved stereo samples per millisecond.
const PER_MS: usize = RATE as usize * 2 / 1000;

#[derive(Clone, Copy)]
pub struct Tuning {
    pub target_ms: usize,
    pub max_ms: usize,
    /// WASAPI shared-mode buffer.
    pub device_ms: usize,
}

/// Screen share: smooth over the internet.
pub const STREAM: Tuning = Tuning {
    target_ms: 40,
    max_ms: 100,
    device_ms: 10,
};
/// Voice chat: 10 ms Opus frames, two frames of cushion, a tight cap.
pub const VOICE: Tuning = Tuning {
    target_ms: 20,
    max_ms: 80,
    device_ms: 10,
};

#[derive(Default)]
struct Src {
    id: u32,
    q: VecDeque<f32>,
    primed: bool,
}

type Mix = Arc<Mutex<Vec<Src>>>;

pub struct Playback {
    srcs: Mix,
    tuning: Tuning,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Playback {
    /// `volume`: 0..1 as f32 bits, read on every buffer fill.
    pub fn start(volume: Arc<AtomicU32>, tuning: Tuning) -> Result<Self> {
        let srcs: Mix = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (b, s, v) = (srcs.clone(), stop.clone(), volume);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let thread = std::thread::Builder::new()
            .name("instscreen-playback".into())
            .spawn(move || {
                if let Err(e) = run(&b, &s, &v, tuning, &ready_tx) {
                    let _ = ready_tx.try_send(Err(anyhow!("{e:#}")));
                    eprintln!("[playback] parou: {e:#}");
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("thread de áudio morreu"))??;
        Ok(Self {
            srcs,
            tuning,
            stop,
            thread: Some(thread),
        })
    }

    /// No sound card: every 20 ms the mix goes to `out` (stereo, 1920 samples). Used to send a
    /// voice room to a browser.
    pub fn start_virtual(
        tuning: Tuning,
        mut out: impl FnMut(&[f32]) + Send + 'static,
    ) -> Result<Self> {
        let srcs: Mix = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (b, s) = (srcs.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("instscreen-mix".into())
            .spawn(move || {
                crate::prio::below_normal("Audio");
                let mut next = std::time::Instant::now();
                let mut buf = vec![0f32; 20 * PER_MS];
                while !s.load(Relaxed) {
                    let now = std::time::Instant::now();
                    // Cap catch-up burst after sleep/stall to at most 3 frames (60 ms).
                    if now.saturating_duration_since(next) > std::time::Duration::from_millis(60) {
                        next = now - std::time::Duration::from_millis(40);
                    }
                    while now >= next {
                        mix(
                            &mut b.lock().unwrap(),
                            &mut buf,
                            tuning.target_ms * PER_MS,
                            1.0,
                        );
                        out(&buf);
                        next += std::time::Duration::from_millis(20);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(3));
                }
            })?;
        Ok(Self {
            srcs,
            tuning,
            stop,
            thread: Some(thread),
        })
    }

    pub fn push(&self, pcm: &[f32]) {
        self.push_from(0, pcm);
    }

    pub fn push_from(&self, id: u32, pcm: &[f32]) {
        let mut srcs = self.srcs.lock().unwrap();
        let i = match srcs.iter().position(|s| s.id == id) {
            Some(i) => i,
            None => {
                srcs.push(Src {
                    id,
                    ..Default::default()
                });
                srcs.len() - 1
            }
        };
        let q = &mut srcs[i].q;
        q.extend(pcm);
        trim(q, self.tuning);
    }

    pub fn remove(&self, id: u32) {
        self.srcs.lock().unwrap().retain(|s| s.id != id);
    }
}

/// Keeps latency bounded: if more than max is queued (clock drift, a burst after a stall), drop to target.
fn trim(b: &mut VecDeque<f32>, t: Tuning) {
    if b.len() > t.max_ms * PER_MS {
        let cut = (b.len() - t.target_ms * PER_MS) & !1; // keep L/R aligned
        b.drain(..cut);
    }
}

/// Sums every primed source into `out`. A source that runs dry rebuilds its cushion first.
fn mix(srcs: &mut [Src], out: &mut [f32], target: usize, vol: f32) {
    out.fill(0.0);
    for s in srcs.iter_mut() {
        if !s.primed && s.q.len() >= target {
            s.primed = true;
        }
        if !s.primed {
            continue;
        }
        for o in out.iter_mut() {
            *o += s.q.pop_front().unwrap_or(0.0);
        }
        if s.q.is_empty() {
            s.primed = false;
        }
    }
    for o in out.iter_mut() {
        *o = (*o * vol).clamp(-1.0, 1.0);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    srcs: &Mutex<Vec<Src>>,
    stop: &AtomicBool,
    volume: &AtomicU32,
    tuning: Tuning,
    ready: &std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    crate::prio::below_normal("Audio");
    let _com = ComGuard::init();
    let mut signaled_ready = false;
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        // Reopens on the new device when the person picks another output or the endpoint hot-swaps.
        while !stop.load(Relaxed) {
            let generation = crate::audio::OUT_GEN.load(Relaxed);
            let open_res = (|| -> Result<(IAudioClient, Event, IAudioRenderClient, u32)> {
                let dev =
                    crate::audio::open_device(&en, &crate::audio::OUT_DEVICE, eRender, eConsole)
                        .context("sem saída de áudio")?;
                let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
                let event = Event(CreateEventW(None, false, false, None)?);
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                        tuning.device_ms as i64 * 10_000,
                        0,
                        &wave_format(),
                        None,
                    )
                    .context("IAudioClient::Initialize (saída)")?;
                client.SetEventHandle(event.0)?;
                let render: IAudioRenderClient = client.GetService()?;
                let size = client.GetBufferSize()?;
                client.Start()?;
                Ok((client, event, render, size))
            })();
            let (client, event, render, size) = match open_res {
                Ok(v) => v,
                Err(e) if !signaled_ready => return Err(e),
                Err(_) => {
                    // Device temporarily absent after unplug: wait and retry until a device returns.
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    continue;
                }
            };
            if !signaled_ready {
                let _ = ready.try_send(Ok(()));
                signaled_ready = true;
            }
            let mut loop_err: Option<windows::core::Error> = None;
            while !stop.load(Relaxed) && crate::audio::OUT_GEN.load(Relaxed) == generation {
                let _ = WaitForSingleObject(event.0, 50);
                let pad = match client.GetCurrentPadding() {
                    Ok(p) => p,
                    Err(e) => {
                        loop_err = Some(e);
                        break;
                    }
                };
                let free = size.saturating_sub(pad);
                if free == 0 {
                    continue;
                }
                let p = match render.GetBuffer(free) {
                    Ok(p) => p as *mut f32,
                    Err(e) => {
                        loop_err = Some(e);
                        break;
                    }
                };
                let out = std::slice::from_raw_parts_mut(p, free as usize * 2);
                let vol = f32::from_bits(volume.load(Relaxed));
                mix(
                    &mut srcs.lock().unwrap(),
                    out,
                    tuning.target_ms * PER_MS,
                    vol,
                );
                if let Err(e) = render.ReleaseBuffer(free, 0) {
                    loop_err = Some(e);
                    break;
                }
            }
            let _ = client.Stop();
            drop(event);
            if let Some(e) = loop_err {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }
                return Err(e.into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trim_keeps_latency_bounded() {
        let max = STREAM.max_ms * PER_MS;
        let mut b: VecDeque<f32> = (0..max + 101).map(|i| i as f32).collect();
        trim(&mut b, STREAM);
        assert!(b.len() <= STREAM.target_ms * PER_MS + 1);
        assert_eq!(b.len() % 2, (max + 101) % 2); // L/R pairs untouched
        let mut small: VecDeque<f32> = (0..10).map(|i| i as f32).collect();
        trim(&mut small, STREAM);
        assert_eq!(small.len(), 10);
    }
    #[test]
    fn mixes_sources_and_waits_for_cushion() {
        let src = |id, n, v| Src {
            id,
            q: std::iter::repeat_n(v, n).collect(),
            primed: false,
        };
        let mut srcs = vec![src(1, 4, 0.25), src(2, 4, 0.5), src(3, 1, 0.9)];
        let mut out = [0f32; 4];
        mix(&mut srcs, &mut out, 2, 1.0);
        assert_eq!(out, [0.75; 4]); // 3 is below the cushion: silent, not choppy
        assert!(!srcs[0].primed && srcs[2].primed == false && srcs[2].q.len() == 1);
        let mut loud = vec![src(1, 2, 0.9), src(2, 2, 0.9)];
        mix(&mut loud, &mut out[..2], 2, 1.0);
        assert_eq!(out[..2], [1.0, 1.0]); // clipped, never wraps
    }
}
