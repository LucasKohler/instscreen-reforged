//! Short UI sounds for the server (message, join/leave, mute/deafen), synthesized once as WAV
//! and played asynchronously by Windows. Never touches the capture/encode path.

use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sound {
    Message,
    Join,
    Leave,
    Mute,
    Unmute,
    Deafen,
    Undeafen,
}

const RATE: u32 = 44_100;

/// (frequency Hz, duration ms) notes played back to back.
fn notes(s: Sound) -> &'static [(f32, u32)] {
    match s {
        Sound::Message => &[(988.0, 55), (1319.0, 85)],
        Sound::Join => &[(659.0, 70), (988.0, 110)],
        Sound::Leave => &[(988.0, 70), (659.0, 110)],
        Sound::Mute => &[(523.0, 70), (392.0, 70)],
        Sound::Unmute => &[(392.0, 70), (523.0, 70)],
        Sound::Deafen => &[(440.0, 60), (330.0, 60), (262.0, 80)],
        Sound::Undeafen => &[(262.0, 60), (330.0, 60), (440.0, 80)],
    }
}

/// 16-bit mono PCM WAV of soft sine notes (5 ms fades, so no clicks).
fn wav(s: Sound) -> Vec<u8> {
    let mut pcm: Vec<i16> = vec![];
    for &(f, ms) in notes(s) {
        let n = RATE * ms / 1000;
        let fade = (RATE / 200) as f32;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let env = (i as f32 / fade).min((n - i) as f32 / fade).min(1.0);
            let x = (t * f * std::f32::consts::TAU).sin() * env * 0.22;
            pcm.push((x * i16::MAX as f32) as i16);
        }
    }
    let data = (pcm.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + data as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes()); // PCM
    w.extend_from_slice(&1u16.to_le_bytes()); // mono
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data.to_le_bytes());
    for x in pcm {
        w.extend_from_slice(&x.to_le_bytes());
    }
    w
}

pub fn play(s: Sound) {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    use windows::core::PCWSTR;
    const ALL: [Sound; 7] = [
        Sound::Message,
        Sound::Join,
        Sound::Leave,
        Sound::Mute,
        Sound::Unmute,
        Sound::Deafen,
        Sound::Undeafen,
    ];
    // SND_ASYNC reads the buffer after we return: it must live for the whole run.
    static CACHE: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| ALL.iter().map(|&s| wav(s)).collect());
    let Some(i) = ALL.iter().position(|&x| x == s) else {
        return;
    };
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(cache[i].as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

/// Turns successive server states into the sounds to play (new messages, people joining or
/// leaving our voice channel, us joining or leaving one).
#[derive(Default)]
pub struct Watcher {
    seen_seq: Option<u64>,
    vc: Option<u32>,
    peers: Vec<u32>,
}

impl Watcher {
    pub fn events(&mut self, st: &crate::voice::State) -> Vec<Sound> {
        let Some(info) = &st.server else {
            return vec![];
        };
        let mut out = vec![];
        // History already on the server when we arrived stays silent.
        let seen = *self.seen_seq.get_or_insert(info.latest);
        let fresh = st.msgs.iter().filter(|m| m.seq > seen);
        if fresh.clone().any(|m| m.uid != st.uid) {
            out.push(Sound::Message);
        }
        if let Some(last) = fresh.map(|m| m.seq).max() {
            self.seen_seq = Some(last);
        }
        let mut peers: Vec<u32> = st
            .members
            .iter()
            .filter(|m| st.voice_ch.is_some() && m.vc == st.voice_ch)
            .map(|m| m.ssrc)
            .collect();
        peers.sort_unstable();
        if st.voice_ch != self.vc {
            out.push(if st.voice_ch.is_some() {
                Sound::Join
            } else {
                Sound::Leave
            });
        } else if peers.iter().any(|p| !self.peers.contains(p)) {
            out.push(Sound::Join);
        } else if self.peers.iter().any(|p| !peers.contains(p)) {
            out.push(Sound::Leave);
        }
        self.vc = st.voice_ch;
        self.peers = peers;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::{Line, Member, Phase, ServerInfo, State};
    use std::time::Instant;

    fn member(ssrc: u32, vc: Option<u32>) -> Member {
        Member {
            ssrc,
            name: "x".into(),
            muted: false,
            last_voice: None,
            vc,
            stream: None,
            seen: Instant::now(),
        }
    }

    fn line(seq: u64, uid: &str) -> Line {
        Line {
            seq,
            ch: 1,
            uid: uid.into(),
            ts: 0,
            cid: 0,
            name: "x".into(),
            text: "oi".into(),
            file: None,
            embed: None,
        }
    }

    #[test]
    fn watcher_events() {
        let mut st = State {
            phase: Phase::Live,
            members: vec![member(1, Some(9))],
            ping_ms: None,
            me_speaking: false,
            route: String::new(),
            server: Some(ServerInfo {
                name: "s".into(),
                channels: vec![],
                latest: 2,
            }),
            msgs: vec![line(1, "a"), line(2, "a")],
            voice_ch: None,
            uid: "me".into(),
            mic_error: None,
        };
        let mut w = Watcher::default();
        assert!(w.events(&st).is_empty(), "old history is silent");
        st.msgs.push(line(3, "me"));
        assert!(w.events(&st).is_empty(), "our own message is silent");
        st.msgs.push(line(4, "a"));
        assert_eq!(w.events(&st), vec![Sound::Message]);
        assert!(w.events(&st).is_empty(), "each message once");
        st.voice_ch = Some(9);
        assert_eq!(w.events(&st), vec![Sound::Join], "we joined");
        st.members.push(member(2, Some(9)));
        st.members.push(member(3, Some(5)));
        assert_eq!(
            w.events(&st),
            vec![Sound::Join],
            "someone joined our channel"
        );
        st.members.retain(|m| m.ssrc != 1);
        assert_eq!(w.events(&st), vec![Sound::Leave]);
        st.voice_ch = None;
        assert_eq!(w.events(&st), vec![Sound::Leave], "we left");
        st.members.push(member(4, None));
        assert!(w.events(&st).is_empty(), "not in voice: no join sounds");
    }

    #[test]
    fn wav_header_matches_data() {
        let w = wav(Sound::Message);
        assert_eq!(&w[..4], b"RIFF");
        let data = u32::from_le_bytes(w[40..44].try_into().unwrap()) as usize;
        assert_eq!(w.len(), 44 + data);
        let samples: u32 = notes(Sound::Message)
            .iter()
            .map(|n| RATE * n.1 / 1000)
            .sum();
        assert_eq!(data, samples as usize * 2);
    }
}
