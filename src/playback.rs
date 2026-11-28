//! Native viewer audio: decoded Opus (48 kHz stereo f32) -> default speakers via WASAPI.
//! A small jitter buffer: start playing at TARGET, cut back to TARGET when it grows past MAX.

use anyhow::{Context, Result, anyhow};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::audio::{RATE, wave_format};

/// Interleaved stereo samples per millisecond.
const PER_MS: usize = RATE as usize * 2 / 1000;
const TARGET: usize = 60 * PER_MS;
const MAX: usize = 160 * PER_MS;

pub struct Playback {
    buf: Arc<Mutex<VecDeque<f32>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Playback {
    /// `volume`: 0..1 as f32 bits, read on every buffer fill.
    pub fn start(volume: Arc<AtomicU32>) -> Result<Self> {
        let buf: Arc<Mutex<VecDeque<f32>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (b, s, v) = (buf.clone(), stop.clone(), volume);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let thread = std::thread::Builder::new()
            .name("instscreen-playback".into())
            .spawn(move || {
                if let Err(e) = run(&b, &s, &v, &ready_tx) {
                    let _ = ready_tx.try_send(Err(anyhow!("{e:#}")));
                    eprintln!("[playback] parou: {e:#}");
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("thread de áudio morreu"))??;
        Ok(Self {
            buf,
            stop,
            thread: Some(thread),
        })
    }

    pub fn push(&self, pcm: &[f32]) {
        let mut b = self.buf.lock().unwrap();
        b.extend(pcm);
        trim(&mut b);
    }
}

/// Keeps latency bounded: if more than MAX is queued (clock drift, a burst after a stall), drop to TARGET.
fn trim(b: &mut VecDeque<f32>) {
    if b.len() > MAX {
        let cut = (b.len() - TARGET) & !1; // keep L/R aligned
        b.drain(..cut);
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
    buf: &Mutex<VecDeque<f32>>,
    stop: &AtomicBool,
    volume: &AtomicU32,
    ready: &std::sync::mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("sem saída de áudio")?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let event = CreateEventW(None, false, false, None)?;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000, // 20 ms device buffer
                0,
                &wave_format(),
                None,
            )
            .context("IAudioClient::Initialize (saída)")?;
        client.SetEventHandle(event)?;
        let render: IAudioRenderClient = client.GetService()?;
        let size = client.GetBufferSize()?;
        client.Start()?;
        let _ = ready.try_send(Ok(()));
        let mut primed = false;
        while !stop.load(Relaxed) {
            let _ = WaitForSingleObject(event, 50);
            let free = size - client.GetCurrentPadding()?;
            if free == 0 {
                continue;
            }
            let p = render.GetBuffer(free)? as *mut f32;
            let out = std::slice::from_raw_parts_mut(p, free as usize * 2);
            let vol = f32::from_bits(volume.load(Relaxed));
            let mut b = buf.lock().unwrap();
            if !primed && b.len() >= TARGET {
                primed = true;
            }
            for s in out.iter_mut() {
                *s = if primed {
                    b.pop_front().map(|x| x * vol).unwrap_or(0.0)
                } else {
                    0.0
                };
            }
            if b.is_empty() {
                primed = false; // underrun: rebuild the cushion before playing again
            }
            drop(b);
            render.ReleaseBuffer(free, 0)?;
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn trim_keeps_latency_bounded() {
        let mut b: std::collections::VecDeque<f32> =
            (0..super::MAX + 101).map(|i| i as f32).collect();
        super::trim(&mut b);
        assert!(b.len() <= super::TARGET + 1);
        assert_eq!(b.len() % 2, (super::MAX + 101) % 2); // L/R pairs untouched
        let mut small: std::collections::VecDeque<f32> = (0..10).map(|i| i as f32).collect();
        super::trim(&mut small);
        assert_eq!(small.len(), 10);
    }
}
