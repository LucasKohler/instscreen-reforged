//! Portable clip-player state and resampling helpers.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
#[cfg(any(windows, test))]
use std::time::{Duration, Instant};

/// RGBA picture: (width, height, pixels).
pub type Frame = (usize, usize, Vec<u8>);

/// What the UI and the player thread share.
#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) frame: Mutex<Option<Frame>>,
    pub(crate) error: Mutex<Option<String>>,
    pub(crate) stop: AtomicBool,
    pub(crate) done: AtomicBool,
    pub(crate) paused: AtomicBool,
    /// Jump here (ms) on the next loop turn.
    pub(crate) seek: Mutex<Option<u64>>,
    pub(crate) pos_ms: AtomicU64,
    pub(crate) dur_ms: AtomicU64,
}

pub struct Clip {
    pub(crate) sh: Arc<Shared>,
    /// 0..1 as f32 bits, read by the speakers on every buffer fill.
    pub volume: Arc<AtomicU32>,
}

impl Clip {
    /// The newest picture not drawn yet.
    pub fn take(&self) -> Option<Frame> {
        self.sh.frame.lock().ok()?.take()
    }

    /// Playback/codec error, if opening or decoding failed.
    pub fn error(&self) -> Option<String> {
        self.sh.error.lock().ok()?.clone()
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

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Converts a seek position in milliseconds to 100-ns Media Foundation ticks without overflow.
pub(crate) fn seek_target_100ns(ms: u64) -> i64 {
    (ms as i64).saturating_mul(10_000)
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Computes wall-clock deadline offset from `(anchor_wall, anchor_ts)` without Instant underflow.
pub(crate) fn schedule_due(
    anchor_wall: Instant,
    anchor_ts: i64,
    target_100ns: i64,
) -> Option<Instant> {
    let delta_100ns = target_100ns.saturating_sub(anchor_ts);
    if delta_100ns > 0 {
        Some(anchor_wall + Duration::from_nanos((delta_100ns as u64).saturating_mul(100)))
    } else {
        None
    }
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Downmix one interleaved frame of `ch` channels into stereo (L, R).
#[inline]
pub(crate) fn downmix_frame(pcm: &[f32], f: usize, ch: usize) -> (f32, f32) {
    let base = f * ch;
    match ch {
        0 => (0.0, 0.0),
        1 => {
            let s = pcm[base];
            (s, s)
        }
        2 => (pcm[base], pcm[base + 1]),
        3..=5 => {
            // FL, FR, FC, [LFE, ...]
            let c = pcm[base + 2] * 0.707_106_77;
            (
                (pcm[base] + c).clamp(-1.0, 1.0),
                (pcm[base + 1] + c).clamp(-1.0, 1.0),
            )
        }
        _ => {
            // 5.1+ standard WAV/MF order: FL, FR, FC, LFE, BL/SL, BR/SR
            let c = pcm[base + 2] * 0.707_106_77;
            let sl = pcm[base + 4] * 0.5;
            let sr = pcm[base + 5] * 0.5;
            (
                (pcm[base] + c + sl).clamp(-1.0, 1.0),
                (pcm[base + 1] + c + sr).clamp(-1.0, 1.0),
            )
        }
    }
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Stateful linear resampler to 48 kHz stereo using exact rational phase (zero drift).
#[derive(Default)]
pub(crate) struct Resampler {
    /// Next output sample position in units of `1 / 48_000` input frames.
    phase_num: u64,
    last_rate: u32,
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
impl Resampler {
    #[cfg(windows)]
    pub(crate) fn reset(&mut self) {
        self.phase_num = 0;
    }

    pub(crate) fn resample_48k_stereo_into(
        &mut self,
        pcm: &[f32],
        ch: usize,
        rate: u32,
        out: &mut Vec<f32>,
    ) {
        out.clear();
        let ch = ch.max(1);
        let frames = pcm.len() / ch;
        if frames == 0 {
            return;
        }
        let rate = rate.max(1);
        if self.last_rate != rate {
            self.phase_num = 0;
            self.last_rate = rate;
        }
        const OUT_RATE: u64 = 48_000;
        let step = rate as u64;
        let limit = frames as u64 * OUT_RATE;
        let est = limit.saturating_sub(self.phase_num).div_ceil(step) as usize * 2;
        out.reserve(est);
        let mut pos = self.phase_num;
        while pos < limit {
            let i0 = (pos / OUT_RATE) as usize;
            let i1 = (i0 + 1).min(frames - 1);
            let frac = (pos % OUT_RATE) as f32 / OUT_RATE as f32;
            let (l0, r0) = downmix_frame(pcm, i0, ch);
            let (l1, r1) = downmix_frame(pcm, i1, ch);
            out.push(l0 + (l1 - l0) * frac);
            out.push(r0 + (r1 - r0) * frac);
            pos += step;
        }
        self.phase_num = pos - limit;
    }
}

/// Stateless helper for tests and one-shot conversions.
#[cfg(test)]
fn to_48k_stereo(pcm: &[f32], ch: usize, rate: u32) -> Vec<f32> {
    let mut out = Vec::new();
    Resampler::default().resample_48k_stereo_into(pcm, ch, rate, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample() {
        assert_eq!(
            to_48k_stereo(&[1.0, 2.0], 1, 48_000),
            vec![1.0, 1.0, 2.0, 2.0]
        );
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
