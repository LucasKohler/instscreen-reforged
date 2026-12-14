//! Portable software mixer behind every audio-out backend.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::audio::RATE;

/// Interleaved stereo samples per millisecond.
pub(crate) const PER_MS: usize = RATE as usize * 2 / 1000;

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

#[derive(Default)]
pub(crate) struct Src {
    pub(crate) id: u32,
    pub(crate) q: VecDeque<f32>,
    pub(crate) primed: bool,
    /// Per-source gain (etapa 3, 2.2): 1.0 = unity. Applied at mix
    /// time on top of the master volume, so one origin's Opus can be
    /// ducked/muted in the mix without touching its queue. `0.0` in
    /// the zeroed default would silence a fresh source, so sources
    /// are constructed with unity gain (see `push_from`).
    pub(crate) gain: f32,
}

pub(crate) type Mix = Arc<Mutex<Vec<Src>>>;

pub struct Playback {
    pub(crate) srcs: Mix,
    pub(crate) tuning: Tuning,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) thread: Option<JoinHandle<()>>,
}

impl Playback {
    pub fn push_from(&self, id: u32, pcm: &[f32]) {
        let mut srcs = self.srcs.lock().unwrap();
        let i = match srcs.iter().position(|s| s.id == id) {
            Some(i) => i,
            None => {
                srcs.push(Src {
                    id,
                    gain: 1.0,
                    ..Default::default()
                });
                srcs.len() - 1
            }
        };
        let q = &mut srcs[i].q;
        q.extend(pcm);
        trim(q, self.tuning);
    }

    /// Sets one source's mix gain (0.0..=1.0, clamped): the sender
    /// side of the per-origin volume the multi-origin viewer exposes.
    /// An unknown source is registered at unity first so the gain is
    /// remembered when its first samples arrive; the queue itself is
    /// never discarded, so unmuting resumes the buffered audio.
    pub fn set_source_gain(&self, id: u32, gain: f32) {
        let mut srcs = self.srcs.lock().unwrap();
        let gain = gain.clamp(0.0, 1.0);
        match srcs.iter_mut().find(|s| s.id == id) {
            Some(s) => s.gain = gain,
            None => srcs.push(Src {
                id,
                gain,
                ..Default::default()
            }),
        }
    }
}

/// Keeps latency bounded: if more than max is queued (clock drift, a burst after a stall), drop to target.
pub(crate) fn trim(b: &mut VecDeque<f32>, t: Tuning) {
    if b.len() > t.max_ms * PER_MS {
        let cut = (b.len() - t.target_ms * PER_MS) & !1; // keep L/R aligned
        b.drain(..cut);
    }
}

/// Sums every primed source into `out` using contiguous `VecDeque` slices (SIMD-friendly).
/// Returns `true` if any active audio was written, or `false` if pure silence (in which case
/// `out` is untouched so WASAPI can pass `AUDCLNT_BUFFERFLAGS_SILENT` with zero memory writes).
pub(crate) fn mix_active(srcs: &mut [Src], out: &mut [f32], target: usize, vol: f32) -> bool {
    let silent = vol <= 0.0;
    let mut wrote = false;
    for s in srcs.iter_mut() {
        if !s.primed && s.q.len() >= target {
            s.primed = true;
        }
        if !s.primed {
            continue;
        }
        let take = s.q.len().min(out.len());
        let gain = s.gain.max(0.0);
        if !silent && take > 0 && gain > 0.0 {
            if !wrote {
                out.fill(0.0);
                wrote = true;
            }
            let (a, b) = s.q.as_slices();
            let n1 = a.len().min(take);
            for (o, &v) in out[..n1].iter_mut().zip(&a[..n1]) {
                *o += v * gain;
            }
            let n2 = take - n1;
            if n2 > 0 {
                for (o, &v) in out[n1..take].iter_mut().zip(&b[..n2]) {
                    *o += v * gain;
                }
            }
        }
        s.q.drain(..take);
        if s.q.is_empty() {
            s.primed = false;
        }
    }
    if wrote {
        for o in out.iter_mut() {
            *o = (*o * vol).clamp(-1.0, 1.0);
        }
    }
    wrote
}

/// Sums every primed source into `out` (zero-filled on silence).
#[cfg(test)]
pub(crate) fn mix(srcs: &mut [Src], out: &mut [f32], target: usize, vol: f32) {
    if !mix_active(srcs, out, target, vol) {
        out.fill(0.0);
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
            gain: 1.0,
        };
        let mut srcs = vec![src(1, 4, 0.25), src(2, 4, 0.5), src(3, 1, 0.9)];
        let mut out = [0f32; 4];
        mix(&mut srcs, &mut out, 2, 1.0);
        assert_eq!(out, [0.75; 4]); // 3 is below the cushion: silent, not choppy
        assert!(!srcs[0].primed && !srcs[2].primed && srcs[2].q.len() == 1);
        let mut loud = vec![src(1, 2, 0.9), src(2, 2, 0.9)];
        mix(&mut loud, &mut out[..2], 2, 1.0);
        assert_eq!(out[..2], [1.0, 1.0]); // clipped, never wraps
    }
    #[test]
    fn mix_handles_wrapped_ring_and_zero_volume() {
        // Force VecDeque wrap-around so `as_slices()` returns two non-empty slices.
        let mut q = VecDeque::with_capacity(8);
        for i in 0..6 {
            q.push_back(i as f32);
        }
        q.drain(..4); // head moved forward
        for v in [0.25, 0.5, 0.75, 0.25] {
            q.push_back(v); // wraps around end of ring buffer
        }
        let (a, b) = q.as_slices();
        assert!(!a.is_empty() && !b.is_empty(), "expected wrapped VecDeque");
        let mut srcs = vec![Src {
            id: 1,
            q,
            primed: true,
            gain: 1.0,
        }];
        let mut out = [9.0f32; 6];
        mix(&mut srcs, &mut out, 2, 0.5);
        assert_eq!(
            out,
            [2.0f32, 2.5, 0.125, 0.25, 0.375, 0.125].map(|v| v.clamp(-1.0, 1.0))
        );
        assert!(srcs[0].q.is_empty() && !srcs[0].primed);

        // Zero volume still drains primed queue without emitting audio.
        let mut silent = vec![Src {
            id: 2,
            q: VecDeque::from([0.8, 0.8, 0.8, 0.8]),
            primed: true,
            gain: 1.0,
        }];
        let mut out2 = [1.0f32; 2];
        mix(&mut silent, &mut out2, 2, 0.0);
        assert_eq!(out2, [0.0, 0.0]);
        assert_eq!(silent[0].q.len(), 2);
    }
    #[test]
    fn per_source_gain_scales_and_mutes_independently() {
        // Ganho por origem (2.2): cada fonte escala/muta sozinha, sem
        // descartar a fila — voltar o ganho retoma o áudio bufferizado.
        let src = |id: u32, v: f32, gain: f32| Src {
            id,
            q: VecDeque::from([v, v, v, v]),
            primed: true,
            gain,
        };
        let mut srcs = vec![src(1, 0.4, 0.5), src(2, 0.4, 1.0), src(3, 0.4, 0.0)];
        let mut out = [0f32; 4];
        assert!(mix_active(&mut srcs, &mut out, 2, 1.0));
        assert_eq!(out, [0.6; 4], "0.4*0.5 + 0.4*1.0 + 0 (muda) = 0.6");
        // Fonte muda drena a fila sem soar (não acumula atraso ao reabrir).
        assert!(srcs[2].q.is_empty());
    }
    #[test]
    fn set_source_gain_registers_unknown_source_and_clamps() {
        let pb = Playback {
            srcs: Arc::default(),
            tuning: STREAM,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        };
        pb.set_source_gain(7, 0.25);
        pb.set_source_gain(7, 2.0); // clamp 1.0
        pb.set_source_gain(8, -1.0); // clamp 0.0
        let srcs = pb.srcs.lock().unwrap();
        assert_eq!(srcs.len(), 2);
        assert_eq!(srcs[0].gain, 1.0);
        assert_eq!(srcs[1].gain, 0.0);
    }
}
