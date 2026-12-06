//! Re-slices arbitrary-sized interleaved PCM chunks into exact fixed-size frames (10 ms mono
//! voice, 20 ms stereo screen audio), converting the channel count on the way. Pre-allocated:
//! pushing never allocates.

/// Converts and accumulates interleaved f32 samples, emitting every full output frame.
pub(crate) struct FrameSlicer {
    in_ch: usize,
    out_ch: usize,
    /// Sample frames per emitted frame (e.g. 480 for 10 ms at 48 kHz).
    frames: usize,
    cur: Vec<f32>,
}

impl FrameSlicer {
    /// `frames` sample frames of `out_ch` channels per output; input starts as `in_ch` channels.
    pub(crate) fn new(in_ch: usize, out_ch: usize, frames: usize) -> Self {
        let (in_ch, out_ch, frames) = (in_ch.max(1), out_ch.max(1), frames.max(1));
        Self {
            in_ch,
            out_ch,
            frames,
            cur: Vec::with_capacity(frames * out_ch),
        }
    }

    /// The input channel count changed (renegotiated format): drops the partial frame, which
    /// would otherwise mix two layouts.
    pub(crate) fn set_input_channels(&mut self, in_ch: usize) {
        let in_ch = in_ch.max(1);
        if in_ch != self.in_ch {
            self.in_ch = in_ch;
            self.cur.clear();
        }
    }

    /// Samples held back waiting for the rest of a frame.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        self.cur.len()
    }

    /// Feeds interleaved input (a trailing partial sample frame is ignored); `emit` receives each
    /// completed output frame (`frames * out_ch` samples) in order.
    pub(crate) fn push(&mut self, input: &[f32], mut emit: impl FnMut(&[f32])) {
        let full = self.frames * self.out_ch;
        for sample_frame in input.chunks_exact(self.in_ch) {
            self.convert(sample_frame);
            if self.cur.len() == full {
                emit(&self.cur);
                self.cur.clear();
            }
        }
    }

    /// Appends one input sample frame as `out_ch` samples.
    fn convert(&mut self, s: &[f32]) {
        let (i, o) = (self.in_ch, self.out_ch);
        if i == o {
            self.cur.extend_from_slice(s);
        } else if o == 1 {
            self.cur.push(s.iter().sum::<f32>() / i as f32);
        } else if i == 1 {
            self.cur.extend(std::iter::repeat_n(s[0], o));
        } else {
            // Different multichannel layouts: keep the leading channels, pad with silence.
            for c in 0..o {
                self.cur.push(s.get(c).copied().unwrap_or(0.0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn run(sl: &mut FrameSlicer, chunks: &[Vec<f32>]) -> Vec<f32> {
        let mut out = Vec::new();
        for c in chunks {
            sl.push(c, |f| out.extend_from_slice(f));
        }
        out
    }

    #[test]
    fn splits_exactly_across_chunks() {
        let mut sl = FrameSlicer::new(1, 1, 4);
        let mut frames: Vec<Vec<f32>> = Vec::new();
        for chunk in [&[1.0, 2.0][..], &[3.0, 4.0, 5.0], &[6.0, 7.0, 8.0, 9.0]] {
            sl.push(chunk, |f| frames.push(f.to_vec()));
        }
        assert_eq!(frames, [[1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0]]);
        assert_eq!(sl.pending(), 1);
    }

    #[test]
    fn downmixes_stereo_to_mono_by_average() {
        let mut sl = FrameSlicer::new(2, 1, 2);
        let out = run(&mut sl, &[vec![1.0, 0.0, 0.5, 0.5]]);
        assert_eq!(out, [0.5, 0.5]);
    }

    #[test]
    fn upmixes_mono_to_stereo_and_passes_stereo() {
        let mut up = FrameSlicer::new(1, 2, 2);
        assert_eq!(run(&mut up, &[vec![0.25, 0.75]]), [0.25, 0.25, 0.75, 0.75]);
        let mut same = FrameSlicer::new(2, 2, 1);
        assert_eq!(run(&mut same, &[vec![0.1, 0.2]]), [0.1, 0.2]);
    }

    #[test]
    fn channel_change_drops_the_partial_frame() {
        let mut sl = FrameSlicer::new(1, 1, 4);
        let _ = run(&mut sl, &[vec![1.0, 2.0]]);
        assert_eq!(sl.pending(), 2);
        sl.set_input_channels(2);
        assert_eq!(sl.pending(), 0);
        sl.set_input_channels(2);
        assert_eq!(
            run(&mut sl, &[vec![1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0]]),
            [1.0, 2.0, 3.0, 4.0]
        );
    }

    #[test]
    fn ignores_trailing_partial_sample_frame() {
        let mut sl = FrameSlicer::new(2, 2, 1);
        assert_eq!(run(&mut sl, &[vec![1.0, 2.0, 3.0]]), [1.0, 2.0]);
    }

    proptest! {
        /// Mono 480-sample frames: no sample is lost, duplicated or reordered, whatever the
        /// chunking.
        #[test]
        fn mono_frames_are_exact(sizes in proptest::collection::vec(0usize..2000, 0..12)) {
            let total: usize = sizes.iter().sum();
            let data: Vec<f32> = (0..total).map(|i| i as f32).collect();
            let mut chunks = Vec::new();
            let mut at = 0;
            for s in &sizes { chunks.push(data[at..at + s].to_vec()); at += s; }
            let mut sl = FrameSlicer::new(1, 1, 480);
            let mut n_frames = 0;
            let mut out = Vec::new();
            for c in &chunks {
                sl.push(c, |f| { prop_assert_eq_len(f.len(), 480); n_frames += 1; out.extend_from_slice(f); });
            }
            prop_assert_eq!(n_frames, total / 480);
            prop_assert_eq!(sl.pending(), total % 480);
            prop_assert_eq!(&out[..], &data[..n_frames * 480]);
        }

        /// Stereo 960-frame (20 ms) output stays L/R aligned for any chunking of whole sample frames.
        #[test]
        fn stereo_frames_stay_aligned(sizes in proptest::collection::vec(0usize..1500, 0..10)) {
            let total: usize = sizes.iter().sum();
            let data: Vec<f32> = (0..total * 2).map(|i| i as f32).collect();
            let mut sl = FrameSlicer::new(2, 2, 960);
            let mut out = Vec::new();
            let mut at = 0;
            for s in &sizes {
                sl.push(&data[at * 2..(at + s) * 2], |f| {
                    prop_assert_eq_len(f.len(), 1920);
                    out.extend_from_slice(f);
                });
                at += s;
            }
            let n = total / 960;
            prop_assert_eq!(&out[..], &data[..n * 1920]);
        }

        /// Downmix is the per-frame mean of the input channels.
        #[test]
        fn downmix_is_mean(l in proptest::collection::vec(-1.0f32..1.0, 1..200), shift in 0.0f32..0.5) {
            let st: Vec<f32> = l.iter().flat_map(|x| [*x, *x * 0.5 + shift]).collect();
            let mut sl = FrameSlicer::new(2, 1, l.len());
            let out = run(&mut sl, &[st]);
            prop_assert_eq!(out.len(), l.len());
            for (o, x) in out.iter().zip(&l) {
                let want = (x + (x * 0.5 + shift)) / 2.0;
                prop_assert!((o - want).abs() < 1e-6);
            }
        }
    }

    fn prop_assert_eq_len(got: usize, want: usize) {
        assert_eq!(got, want);
    }
}
