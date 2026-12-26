//! "Todo o PC, menos estes apps": the whole PC minus the captures of the excluded apps.
//!
//! Windows only excludes one process tree per loopback capture, so the excluded apps are
//! captured on their own and subtracted from the whole. Both captures carry the same float
//! samples, so the subtraction is exact once they are aligned. They start at different times but
//! always a whole number of 10 ms packets apart. The packet timestamps are up to ~1.2 packets off,
//! so they only narrow the lag to a few candidates; the one that cancels the most sound wins.

/// Frames in one 10 ms loopback packet.
const BLOCK: usize = 480;
const CHANNELS: usize = 2;
/// Candidate lags on each side of what the timestamps say, in packets.
const REACH: i64 = 2;
const LAGS: usize = 2 * REACH as usize + 1;
/// How long the PC audio waits, so that every candidate of the excluded apps has arrived. Always
/// applied, so an app that opens or closes does not shift the audio already playing.
const HOLD: usize = 3 * BLOCK;
/// Past this, a capture that stopped delivering is not waited for.
const PATIENCE: usize = 8 * BLOCK;
/// "Not in the PC audio": the guess that competes with the lags.
const ABSENT: usize = LAGS;
/// Neighbouring samples are alike, so a packet holds about this many times less evidence.
const ALIKE: f64 = 20.0;
/// Doubt at which a guess is ruled out. Low enough that a clear sound overturns it in one packet:
/// the lag can change midway, without the timestamps showing it.
const RULED_OUT: f64 = 12.0;
/// Packet energy below which it says nothing about the lag.
const FAINT: f64 = 1e-7;

/// Samples of one capture, addressed by frame position. Process loopback always reports position
/// 0, so the frames are counted here and the timestamps tell when packets were lost.
#[derive(Default)]
pub(crate) struct Stream {
    /// Position of the first frame still held.
    start: i64,
    pcm: Vec<f32>,
    /// When frame 0 was captured, in 100 ns units.
    epoch: i64,
    fed: bool,
}

impl Stream {
    /// Adds a packet; `None` samples are silence. `time` is its timestamp in 100 ns units.
    pub(crate) fn push(&mut self, time: u64, frames: usize, samples: Option<&[f32]>) {
        let time = time as i64;
        // 1 frame at 48 kHz = 10^7 / 48000 = 625/3 units.
        let ahead = (time - self.epoch) as f64 * 3.0 / 625.0 - self.end() as f64;
        let lost = (ahead / BLOCK as f64).round() * BLOCK as f64;
        if self.fed && (1.0..=f64::from(crate::audio::RATE)).contains(&lost) {
            self.pcm
                .resize(self.pcm.len() + lost as usize * CHANNELS, 0.0);
        }
        self.fed = true;
        self.epoch = time - self.end() * 625 / 3;
        match samples {
            Some(samples) => self.pcm.extend_from_slice(samples),
            None => self.pcm.resize(self.pcm.len() + frames * CHANNELS, 0.0),
        }
    }

    fn end(&self) -> i64 {
        self.start + (self.pcm.len() / CHANNELS) as i64
    }

    fn block(&self, at: i64) -> Option<&[f32]> {
        let from = usize::try_from(at - self.start).ok()? * CHANNELS;
        self.pcm.get(from..from + BLOCK * CHANNELS)
    }

    fn forget_before(&mut self, at: i64) {
        let frames = (at - self.start).clamp(0, self.end() - self.start);
        self.pcm.drain(..frames as usize * CHANNELS);
        self.start += frames;
    }
}

/// One excluded app.
pub(crate) struct Excluded {
    pub(crate) stream: Stream,
    /// Middle candidate lag, in frames: its position minus the PC audio's.
    anchor: Option<i64>,
    /// How much less likely than the best one each guess is (log-likelihood): the lags, `ABSENT`.
    doubt: [f64; LAGS + 1],
}

impl Excluded {
    fn new() -> Self {
        Self {
            stream: Stream::default(),
            anchor: None,
            doubt: [0.0; LAGS + 1],
        }
    }

    /// Re-reads the timestamps, keeping the lag already learned unless the capture restarted.
    fn update_anchor(&mut self, pc: &Stream) {
        if !self.stream.fed {
            return;
        }
        let frames = (pc.epoch - self.stream.epoch) as f64 * 3.0 / 625.0;
        let block = BLOCK as f64;
        if self
            .anchor
            .is_none_or(|a| (a as f64 - frames).abs() > (REACH + 2) as f64 * block)
        {
            self.anchor = Some((frames / block).round() as i64 * BLOCK as i64);
            self.doubt = [0.0; LAGS + 1];
        }
    }

    fn lag(&self, i: usize) -> Option<i64> {
        Some(self.anchor? + (i as i64 - REACH) * BLOCK as i64)
    }

    /// Whether everything the block at `at` may need has arrived.
    fn covers(&self, at: i64) -> bool {
        self.lag(LAGS - 1)
            .is_some_and(|lag| self.stream.end() >= at + lag + BLOCK as i64)
    }

    fn subtract(&mut self, at: i64, out: &mut [f32]) {
        self.learn(at, out);
        let best = (0..LAGS)
            .min_by(|&a, &b| self.doubt[a].total_cmp(&self.doubt[b]))
            .unwrap_or(0);
        if self.doubt[best] >= self.doubt[ABSENT] {
            return; // subtracting would add it instead
        }
        if let Some(app) = self.lag(best).and_then(|lag| self.stream.block(at + lag)) {
            for (o, &a) in out.iter_mut().zip(app) {
                *o -= a;
            }
        }
        // Keep candidates on both sides of the right lag, in case it moves again.
        let sure = (0..=LAGS).all(|i| i == best || self.doubt[i] >= RULED_OUT);
        if sure && best == 0 {
            self.recenter(-1);
        } else if sure && best == LAGS - 1 {
            self.recenter(1);
        }
    }

    fn recenter(&mut self, blocks: i64) {
        self.anchor = self.anchor.map(|a| a + blocks * BLOCK as i64);
        if blocks < 0 {
            self.doubt[..LAGS].rotate_right(1);
        } else {
            self.doubt[..LAGS].rotate_left(1);
        }
    }

    /// Weighs each guess by the energy it would leave in this packet of PC audio.
    fn learn(&mut self, at: i64, pc: &[f32]) {
        let before: f64 = pc.iter().map(|&o| f64::from(o) * f64::from(o)).sum();
        let mut left = [before; LAGS + 1];
        let mut loudest = 0f64;
        for (i, left) in left[..LAGS].iter_mut().enumerate() {
            let Some(app) = self.lag(i).and_then(|lag| self.stream.block(at + lag)) else {
                return;
            };
            let mut energy = 0f64;
            *left = 0.0;
            for (&o, &a) in pc.iter().zip(app) {
                energy += f64::from(a) * f64::from(a);
                *left += (f64::from(o) - f64::from(a)).powi(2);
            }
            loudest = loudest.max(energy);
        }
        if loudest < FAINT {
            return;
        }
        let least = left.iter().copied().fold(f64::INFINITY, f64::min);
        let unit = 2.0 * ALIKE * (least / pc.len() as f64).max(f64::MIN_POSITIVE);
        for (doubt, left) in self.doubt.iter_mut().zip(left) {
            *doubt += ((left - least) / unit).min(2.0 * RULED_OUT);
        }
        let best = self.doubt.iter().copied().fold(f64::INFINITY, f64::min);
        for doubt in &mut self.doubt {
            *doubt = (*doubt - best).min(RULED_OUT);
        }
    }
}

/// The PC audio and the excluded apps to take out of it.
#[derive(Default)]
pub(crate) struct Subtractor {
    pub(crate) pc: Stream,
    pub(crate) excluded: Vec<(u32, Excluded)>,
    next: i64,
}

impl Subtractor {
    pub(crate) fn add(&mut self, pid: u32) {
        self.excluded.push((pid, Excluded::new()));
    }

    pub(crate) fn remove(&mut self, pid: u32) {
        self.excluded.retain(|(p, _)| *p != pid);
    }

    /// Moves the audio that is ready to `out`, without the excluded apps.
    pub(crate) fn pump(&mut self, out: &mut Vec<f32>) {
        for (_, app) in &mut self.excluded {
            app.update_anchor(&self.pc);
        }
        while self.pc.end() >= self.next + (BLOCK + HOLD) as i64 {
            let at = self.next;
            let late = self.pc.end() >= at + (BLOCK + PATIENCE) as i64;
            if !late && !self.excluded.iter().all(|(_, app)| app.covers(at)) {
                break;
            }
            let Some(block) = self.pc.block(at) else {
                break;
            };
            let from = out.len();
            out.extend_from_slice(block);
            for (_, app) in &mut self.excluded {
                app.subtract(at, &mut out[from..]);
            }
            self.next += BLOCK as i64;
        }
        self.pc.forget_before(self.next);
        for (_, app) in &mut self.excluded {
            if let Some(first) = app.lag(0) {
                app.stream.forget_before(self.next + first - BLOCK as i64);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICKS: u64 = 100_000; // 10 ms

    fn noise(seed: u32, frames: usize, amp: f32) -> Vec<f32> {
        let mut s = seed;
        (0..frames * CHANNELS)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s as f32 / u32::MAX as f32 * 2.0 - 1.0) * amp
            })
            .collect()
    }

    fn tone(frames: usize, amp: f32) -> Vec<f32> {
        (0..frames * CHANNELS)
            .map(|i| ((i / CHANNELS) as f32 * 0.0288).sin() * amp)
            .collect()
    }

    /// Talks for 300 ms, pauses for 200 ms.
    fn speech(seed: u32, blocks: usize, amp: f32) -> Vec<f32> {
        let mut v = noise(seed, blocks * BLOCK, amp);
        for (i, b) in v.chunks_mut(BLOCK * CHANNELS).enumerate() {
            if i % 50 >= 30 {
                b.fill(0.0);
            }
        }
        v
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len().max(1) as f32).sqrt()
    }

    /// Feeds block `i` of the timeline to a stream that opened at `opened`, with its timestamps
    /// `skew` ticks off.
    fn feed(s: &mut Stream, i: usize, opened: usize, skew: i64, all: &[f32]) {
        if i < opened {
            return;
        }
        let n = BLOCK * CHANNELS;
        let time = (1_000_000 + i as i64 * TICKS as i64 + skew) as u64;
        s.push(time, BLOCK, Some(&all[i * n..(i + 1) * n]));
    }

    fn sum(parts: &[&[f32]]) -> Vec<f32> {
        (0..parts[0].len())
            .map(|i| parts.iter().map(|p| p[i]).sum())
            .collect()
    }

    #[test]
    fn two_calls_vanish_and_the_game_is_untouched() {
        let blocks = 300;
        let game = tone(blocks * BLOCK, 0.3);
        let (a, b) = (speech(7, blocks, 0.2), speech(99, blocks, 0.1));
        let pc = sum(&[&game, &a, &b]);
        // Timestamp errors measured on Windows: -555 to +410 frames.
        for (skew_a, skew_b) in [(0, 0), (85_000, -115_000), (-115_000, 85_000)] {
            let mut s = Subtractor::default();
            s.add(1);
            s.add(2);
            let mut out = Vec::new();
            for i in 0..blocks {
                feed(&mut s.pc, i, 3, 0, &pc);
                feed(&mut s.excluded[0].1.stream, i, 0, skew_a, &a);
                feed(&mut s.excluded[1].1.stream, i, 40, skew_b, &b);
                s.pump(&mut out);
            }
            let skip = 3 * BLOCK * CHANNELS;
            // The second capture opens at block 40.
            let settled = 45 * BLOCK * CHANNELS;
            let left: Vec<f32> = out[settled - skip..]
                .iter()
                .zip(&game[settled..])
                .map(|(o, g)| o - g)
                .collect();
            assert!(left.len() > 200 * BLOCK * CHANNELS);
            assert!(rms(&left) < 1e-6, "sobrou voz: {}", rms(&left));
        }
    }

    #[test]
    fn a_quiet_call_under_a_loud_game_still_vanishes() {
        let blocks = 200;
        let game = noise(5, blocks * BLOCK, 0.6);
        let call = speech(7, blocks, 0.05);
        let pc = sum(&[&game, &call]);
        let mut s = Subtractor::default();
        s.add(1);
        let mut out = Vec::new();
        for i in 0..blocks {
            feed(&mut s.pc, i, 0, 0, &pc);
            feed(&mut s.excluded[0].1.stream, i, 0, 90_000, &call);
            s.pump(&mut out);
        }
        let settled = 50 * BLOCK * CHANNELS;
        let left: Vec<f32> = out[settled..]
            .iter()
            .zip(&game[settled..])
            .map(|(o, g)| o - g)
            .collect();
        assert!(rms(&left) < 1e-6, "sobrou voz: {}", rms(&left));
    }

    #[test]
    fn an_app_that_is_not_in_the_pc_audio_is_not_added_to_it() {
        let blocks = 100;
        let game = tone(blocks * BLOCK, 0.3);
        let absent = noise(3, blocks * BLOCK, 0.3);
        let mut s = Subtractor::default();
        s.add(1);
        let mut out = Vec::new();
        for i in 0..blocks {
            feed(&mut s.pc, i, 0, 0, &game);
            feed(&mut s.excluded[0].1.stream, i, 0, 0, &absent);
            s.pump(&mut out);
        }
        assert_eq!(out, game[..out.len()]);
    }

    #[test]
    fn a_dead_capture_delays_the_game_but_never_stops_it() {
        let blocks = 100;
        let game = tone(blocks * BLOCK, 0.3);
        let quiet = vec![0.0; game.len()];
        let mut s = Subtractor::default();
        s.add(1); // never delivers
        s.add(2); // stops at block 30
        let mut out = Vec::new();
        for i in 0..blocks {
            feed(&mut s.pc, i, 0, 0, &game);
            if i < 30 {
                feed(&mut s.excluded[1].1.stream, i, 0, 0, &quiet);
            }
            s.pump(&mut out);
        }
        assert_eq!(out.len(), (blocks * BLOCK - PATIENCE) * CHANNELS);
        assert_eq!(out, game[..out.len()]);
    }

    #[test]
    fn opening_and_closing_an_app_keeps_the_audio_continuous() {
        let blocks = 120;
        let game = tone(blocks * BLOCK, 0.3);
        let quiet = vec![0.0; game.len()];
        let mut s = Subtractor::default();
        let mut out = Vec::new();
        for i in 0..blocks {
            if i == 40 {
                s.add(1);
            }
            if i == 80 {
                s.remove(1);
            }
            feed(&mut s.pc, i, 0, 0, &game);
            if let Some((_, app)) = s.excluded.first_mut() {
                feed(&mut app.stream, i, 40, 0, &quiet);
            }
            s.pump(&mut out);
        }
        assert_eq!(out.len(), (blocks * BLOCK - HOLD) * CHANNELS);
        assert_eq!(out, game[..out.len()]);
    }

    #[test]
    fn a_lag_that_moves_unannounced_is_followed_at_once() {
        let blocks = 260;
        let game = tone(blocks * BLOCK, 0.3);
        let call = noise(7, blocks * BLOCK, 0.2);
        let pc = sum(&[&game, &call]);
        let n = BLOCK * CHANNELS;
        // The app's samples come `shift` blocks earlier or later than their timestamps say.
        for shift in [-1i64, 1] {
            let mut s = Subtractor::default();
            s.add(1);
            let mut out = Vec::new();
            for i in 0..blocks - 4 {
                feed(&mut s.pc, i, 0, 0, &pc);
                let moved = (i as i64 / 50 * shift).max(-(i as i64)) + i as i64;
                let from = moved.min(blocks as i64 - 1) as usize * n;
                let time = 1_000_000 + i as u64 * TICKS;
                s.excluded[0]
                    .1
                    .stream
                    .push(time, BLOCK, Some(&call[from..from + n]));
                s.pump(&mut out);
            }
            let leaked = out
                .chunks_exact(n)
                .zip(game.chunks_exact(n))
                .filter(|(o, g)| o.iter().zip(*g).any(|(o, g)| (o - g).abs() > 1e-3))
                .count();
            assert!(out.len() / n > 240, "{}", out.len() / n);
            assert!(leaked <= 8, "deslocamento {shift}: {leaked} blocos com voz");
        }
    }

    #[test]
    fn dropped_packets_do_not_break_the_alignment() {
        let blocks = 200;
        let game = tone(blocks * BLOCK, 0.3);
        let call = speech(7, blocks, 0.2);
        let pc = sum(&[&game, &call]);
        let mut s = Subtractor::default();
        s.add(1);
        let mut out = Vec::new();
        for i in 0..blocks {
            if !(100..110).contains(&i) {
                feed(&mut s.pc, i, 0, 0, &pc);
            }
            feed(&mut s.excluded[0].1.stream, i, 0, 70_000, &call);
            s.pump(&mut out);
        }
        let after = 120 * BLOCK * CHANNELS;
        let left: Vec<f32> = out[after..]
            .iter()
            .zip(&game[after..])
            .map(|(o, g)| o - g)
            .collect();
        assert!(rms(&left) < 1e-6, "sobrou voz: {}", rms(&left));
    }
}
