//! Short UI sounds for the server (message, join/leave, mute/deafen), synthesized once as WAV
//! and played asynchronously by Windows. Never touches the capture/encode path.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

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

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
const RATE: u32 = 44_100;
const WASAPI_RATE: u32 = 48_000;

/// (frequency Hz, duration ms) notes played back to back.
fn notes(s: Sound) -> &'static [(f32, u32)] {
    match s {
        Sound::Message => &[(988.0, 55), (1319.0, 85)],
        Sound::Join => &[(659.0, 70), (988.0, 110)],
        Sound::Leave => &[(988.0, 70), (659.0, 110)],
        // Mic: one quick high blip pair. Headphones: low, slower, with gaps (0 Hz = silence).
        Sound::Mute => &[(880.0, 45), (659.0, 70)],
        Sound::Unmute => &[(659.0, 45), (880.0, 70)],
        Sound::Deafen => &[(294.0, 110), (0.0, 45), (196.0, 160)],
        Sound::Undeafen => &[(196.0, 110), (0.0, 45), (294.0, 160)],
    }
}

/// 48 kHz stereo float PCM for the WASAPI notification mixer (follows `audio::OUT_DEVICE` and overlaps cleanly).
pub(crate) fn pcm_48k_stereo(s: Sound) -> Vec<f32> {
    let mut out = Vec::new();
    for &(f, ms) in notes(s) {
        let n = WASAPI_RATE * ms / 1000;
        let fade = (WASAPI_RATE / 200) as f32;
        for i in 0..n {
            let t = i as f32 / WASAPI_RATE as f32;
            let env = (i as f32 / fade).min((n - i) as f32 / fade).min(1.0);
            let x = (t * f * std::f32::consts::TAU).sin() * env * 0.22;
            out.push(x);
            out.push(x);
        }
    }
    out
}

/// 16-bit mono PCM WAV of soft sine notes (5 ms fades, so no clicks).
#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
pub(crate) fn wav(s: Sound) -> Vec<u8> {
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

static NEXT_SRC: AtomicU32 = AtomicU32::new(1);

fn wasapi_player() -> Option<&'static Mutex<Option<crate::playback::Playback>>> {
    static PLAYER: OnceLock<Mutex<Option<crate::playback::Playback>>> = OnceLock::new();
    let m = PLAYER.get_or_init(|| {
        let vol = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let tuning = crate::playback::Tuning {
            target_ms: 10,
            max_ms: 800,
            device_ms: 20,
        };
        Mutex::new(crate::playback::Playback::start(vol, tuning).ok())
    });
    Some(m)
}

/// Reopens the UI sound player when the user changes the output device.
pub fn reset_output() {
    if let Some(m) = wasapi_player()
        && let Ok(mut g) = m.lock()
    {
        *g = None;
        let vol = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let tuning = crate::playback::Tuning {
            target_ms: 10,
            max_ms: 800,
            device_ms: 20,
        };
        *g = crate::playback::Playback::start(vol, tuning).ok();
    }
}

pub fn play(s: Sound) {
    const ALL: [Sound; 7] = [
        Sound::Message,
        Sound::Join,
        Sound::Leave,
        Sound::Mute,
        Sound::Unmute,
        Sound::Deafen,
        Sound::Undeafen,
    ];
    let Some(i) = ALL.iter().position(|&x| x == s) else {
        return;
    };
    static PCM: OnceLock<Vec<Vec<f32>>> = OnceLock::new();
    let pcm = PCM.get_or_init(|| ALL.iter().map(|&x| pcm_48k_stereo(x)).collect());
    if let Some(m) = wasapi_player()
        && let Ok(g) = m.lock()
        && let Some(p) = g.as_ref()
    {
        let id = NEXT_SRC.fetch_add(1, Relaxed);
        // Clean up older slot id so the mixer table stays bounded.
        p.remove(id.wrapping_sub(8));
        p.push_from(id, &pcm[i]);
        #[cfg_attr(not(windows), allow(clippy::needless_return))]
        return;
    }
    // Fallback to Windows PlaySoundW if WASAPI is unavailable (no fallback on Linux).
    #[cfg(windows)]
    {
        use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
        use windows::core::PCWSTR;
        static CACHE: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| ALL.iter().map(|&x| wav(x)).collect());
        unsafe {
            let _ = PlaySoundW(
                PCWSTR(cache[i].as_ptr() as *const u16),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }
}

/// Something to tell the user: a sound plus the line shown on screen.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Event {
    pub sound: Sound,
    pub text: String,
    /// Text channel of a message (None for voice events).
    pub ch: Option<u32>,
    /// Who sent a direct message (None otherwise).
    pub dm: Option<String>,
}

fn ev(sound: Sound, text: String) -> Event {
    Event {
        sound,
        text,
        ch: None,
        dm: None,
    }
}

/// Turns successive server states into notifications (new messages, people joining or
/// leaving our voice channel, us joining or leaving one).
#[derive(Default)]
pub struct Watcher {
    seen_seq: Option<u64>,
    /// Last DM seq seen (set once the DMs already there have arrived), friend requests seen.
    seen_dm: Option<u64>,
    requests_init: bool,
    requests: Vec<String>,
    vc: Option<u32>,
    /// (ssrc, name) of who is in our voice channel.
    peers: Vec<(u32, String)>,
}

impl Watcher {
    pub fn events(&mut self, st: &crate::voice::State) -> Vec<Event> {
        let Some(info) = &st.server else {
            return vec![];
        };
        let mut out = vec![];
        // History already on the server when we arrived stays silent.
        let seen = *self.seen_seq.get_or_insert(info.latest);
        let fresh = st.msgs.iter().filter(|m| m.seq > seen);
        let blocked = |u: &str| st.rel.bl.iter().any(|b| b == u);
        // Skip empty-text link-preview follow-up boxes so a link doesn't chime twice.
        if let Some(m) = fresh.clone().rfind(|m| {
            m.uid != st.uid && !blocked(&m.uid) && (!m.text.is_empty() || m.file.is_some())
        }) {
            let ch = info.channels.iter().find(|c| c.id == m.ch);
            let body = if m.text.is_empty() && m.file.is_some() {
                "enviou um arquivo".to_string()
            } else {
                m.text.chars().take(80).collect()
            };
            out.push(Event {
                sound: Sound::Message,
                text: match ch {
                    Some(c) => format!("{} em #{}: {body}", m.name, c.name),
                    None => format!("{}: {body}", m.name),
                },
                ch: Some(m.ch),
                dm: None,
            });
        }
        if let Some(last) = fresh.map(|m| m.seq).max() {
            self.seen_seq = Some(last);
        }
        // DMs already on the server when we arrived stay silent: wait for the first full sync.
        if st.dm_have >= st.dl {
            let seen = *self
                .seen_dm
                .get_or_insert(st.dms.last().map(|m| m.seq).unwrap_or(0));
            let new = st.dms.iter().filter(|m| m.seq > seen);
            if let Some(m) = new.clone().rfind(|m| {
                m.uid != st.uid && !blocked(&m.uid) && (!m.text.is_empty() || m.file.is_some())
            }) {
                let body: String = match m.text.as_str() {
                    "" => "enviou um arquivo".into(),
                    t => t.chars().take(80).collect(),
                };
                out.push(Event {
                    sound: Sound::Message,
                    text: format!("{} (mensagem direta): {body}", m.name),
                    ch: None,
                    dm: Some(m.uid.clone()),
                });
            }
            if let Some(last) = new.map(|m| m.seq).max() {
                self.seen_dm = Some(last);
            }
        }
        if !self.requests_init {
            self.requests_init = true;
            self.requests = st.rel.inc.clone();
        } else {
            for u in st.rel.inc.iter().filter(|u| !self.requests.contains(u)) {
                out.push(ev(
                    Sound::Message,
                    format!("{} quer ser seu amigo", st.name_of(u)),
                ));
            }
            self.requests = st.rel.inc.clone();
        }
        let peers: Vec<(u32, String)> = st
            .members
            .iter()
            .filter(|m| st.voice_ch.is_some() && m.vc == st.voice_ch)
            .map(|m| (m.ssrc, m.name.clone()))
            .collect();
        let has = |v: &[(u32, String)], s: u32| v.iter().any(|p| p.0 == s);
        if st.voice_ch != self.vc {
            out.push(if st.voice_ch.is_some() {
                ev(Sound::Join, "Você entrou na chamada".into())
            } else {
                ev(Sound::Leave, "Você saiu da chamada".into())
            });
        } else {
            for p in peers.iter().filter(|p| !has(&self.peers, p.0)) {
                out.push(ev(Sound::Join, format!("{} entrou na chamada", p.1)));
            }
            for p in self.peers.iter().filter(|p| !has(&peers, p.0)) {
                out.push(ev(Sound::Leave, format!("{} saiu da chamada", p.1)));
            }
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

    fn member(ssrc: u32, vc: Option<u32>) -> Member {
        Member {
            ssrc,
            name: "x".into(),
            vc,
            ..Default::default()
        }
    }

    fn line(seq: u64, uid: &str) -> Line {
        Line {
            seq,
            ch: 1,
            uid: uid.into(),
            name: "x".into(),
            text: "oi".into(),
            ..Default::default()
        }
    }

    fn state(latest: u64, voice_ch: Option<u32>) -> State {
        State {
            phase: Phase::Live,
            server: Some(ServerInfo {
                name: "s".into(),
                channels: vec![],
                latest,
                dl: 0,
            }),
            voice_ch,
            uid: "me".into(),
            ..Default::default()
        }
    }

    #[test]
    fn watcher_events() {
        let mut st = State {
            members: vec![member(1, Some(9))],
            msgs: vec![line(1, "a"), line(2, "a")].into(),
            ..state(2, None)
        };
        let mut w = Watcher::default();
        let sounds = |w: &mut Watcher, st: &State| -> Vec<Sound> {
            w.events(st).into_iter().map(|e| e.sound).collect()
        };
        assert!(sounds(&mut w, &st).is_empty(), "old history is silent");
        std::sync::Arc::make_mut(&mut st.msgs).push(line(3, "me"));
        assert!(sounds(&mut w, &st).is_empty(), "our own message is silent");
        std::sync::Arc::make_mut(&mut st.msgs).push(line(4, "a"));
        assert_eq!(sounds(&mut w, &st), vec![Sound::Message]);
        assert!(sounds(&mut w, &st).is_empty(), "each message once");
        st.rel.bl.push("b".into());
        std::sync::Arc::make_mut(&mut st.msgs).push(line(5, "b"));
        assert!(
            sounds(&mut w, &st).is_empty(),
            "nothing from someone blocked"
        );
        st.voice_ch = Some(9);
        assert_eq!(sounds(&mut w, &st), vec![Sound::Join], "we joined");
        st.members.push(member(2, Some(9)));
        st.members.push(member(3, Some(5)));
        assert_eq!(
            sounds(&mut w, &st),
            vec![Sound::Join],
            "someone joined our channel"
        );
        st.members.retain(|m| m.ssrc != 1);
        assert_eq!(sounds(&mut w, &st), vec![Sound::Leave]);
        st.voice_ch = None;
        assert_eq!(sounds(&mut w, &st), vec![Sound::Leave], "we left");
        st.members.push(member(4, None));
        assert!(
            sounds(&mut w, &st).is_empty(),
            "not in voice: no join sounds"
        );
    }

    #[test]
    fn watcher_dms_and_requests() {
        // Two old DMs still on their way: silent once they arrive.
        let mut st = State {
            dl: 2,
            ..state(0, None)
        };
        let mut w = Watcher::default();
        assert!(w.events(&st).is_empty());
        st.dms = vec![line(1, "a"), line(2, "a")].into();
        st.dm_have = 2;
        assert!(w.events(&st).is_empty(), "old DMs are silent");
        std::sync::Arc::make_mut(&mut st.dms).push(Line {
            to: "me".into(),
            ..line(3, "a")
        });
        st.dm_have = 3;
        let e = w.events(&st);
        assert_eq!(
            (e[0].text.as_str(), e[0].dm.as_deref()),
            ("x (mensagem direta): oi", Some("a"))
        );
        st.rel.inc.push("abcdefabcdef".into());
        assert_eq!(w.events(&st)[0].text, "#abcdef quer ser seu amigo");
        assert!(w.events(&st).is_empty(), "each request once");
    }

    #[test]
    fn watcher_texts() {
        let mut st = state(0, Some(9));
        let mut w = Watcher::default();
        w.events(&st);
        st.members.push(Member {
            name: "Ana".into(),
            ..member(2, Some(9))
        });
        std::sync::Arc::make_mut(&mut st.msgs).push(line(1, "a"));
        let e = w.events(&st);
        assert_eq!(e[0].text, "x: oi");
        assert_eq!(e[0].ch, Some(1));
        assert_eq!(e[1].text, "Ana entrou na chamada");
        st.members.clear();
        assert_eq!(w.events(&st)[0].text, "Ana saiu da chamada");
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
