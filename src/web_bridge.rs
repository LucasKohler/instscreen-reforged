//! Browser members (web/servidor.html). The page talks WebRTC to the host's app; here a regular
//! server client (voice.rs) joins the host's own server on the browser's behalf:
//! - the browser's mic arrives as Opus/RTP, is decoded and fed to that client as its microphone;
//! - the room's mix (only the browser user's voice channel) goes back as one Opus track;
//! - channels, members, messages, and attachments travel as JSON over the data channel.
//!
//! Browser <-> this PC is DTLS-encrypted; the browser user trusts the host's app as their client.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::community::clean;
use crate::files::{FileRef, MAX_FILE};
use crate::voice::{Dest, Mic, Phase, Voice};

const MAX_WEB_BRIDGES: usize = 16;
pub(crate) const MAX_SNAPSHOT_BYTES: usize = 28 * 1024;
/// Raw bytes per DataChannel attachment chunk (12 KB raw -> 16 KB base64, well below SCTP cap).
const WEB_FILE_CHUNK: usize = 12 * 1024;
/// Maximum concurrent downloads triggered by one browser tab.
const MAX_WEB_FETCHES: usize = 2;

struct BridgeGuard(Arc<AtomicUsize>);
impl Drop for BridgeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

enum Ev {
    Packet {
        data: crate::rtc::PacketBuf,
        source: SocketAddr,
        dest: SocketAddr,
    },
    /// One 20 ms Opus packet of the room mix, for the browser.
    Out(Vec<u8>),
    /// Completed attachment download ready to stream to the browser over the data channel.
    FileReady {
        id: String,
        res: Result<Vec<u8>, String>,
    },
}

struct WebUpload {
    uid: String,
    ch: u32,
    name: String,
    expected_size: usize,
    text: String,
    data: Vec<u8>,
}

/// Answers a browser's offer and serves it on its own thread. `code`/`local`: our own server.
pub fn accept(
    offer: &Value,
    code: String,
    local: SocketAddr,
    host_stop: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
) -> Result<String> {
    if active.fetch_add(1, Relaxed) >= MAX_WEB_BRIDGES {
        active.fetch_sub(1, Relaxed);
        bail!("membros pelo navegador no limite ({MAX_WEB_BRIDGES})");
    }
    let guard = BridgeGuard(active);
    let offer: SdpOffer = serde_json::from_value(offer.clone()).context("oferta SDP inválida")?;
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_opus(true, false)
        // Same as the viewer: don't stall the browser's mic for ~300 ms on one lost packet.
        .set_reordering_size_audio(2)
        .set_reordering_timeout_audio(Some(std::time::Duration::from_millis(40)))
        .build(Instant::now());
    let sockets = crate::rtc::gather_candidates(&mut rtc)?;
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| anyhow!("SDP: {e}"))?;
    let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
    let (tx, rx) = channel::<Ev>();
    {
        let tx = tx.clone();
        crate::rtc::spawn_udp_readers(&sockets, move |data, source, dest| {
            tx.send(Ev::Packet { data, source, dest }).is_ok()
        })?;
    }
    std::thread::Builder::new()
        .name("instscreen-web".into())
        .spawn(move || {
            let _guard = guard;
            crate::prio::below_normal("Network");
            if let Err(e) = Bridge::new(code, local, host_stop).run(rtc, &sockets, rx, tx) {
                eprintln!("[web] encerrado: {e:#}");
            }
        })?;
    Ok(serde_json::to_string(&answer)?)
}

struct Bridge {
    code: String,
    local: SocketAddr,
    host_stop: Arc<AtomicBool>,
    voice: Option<Voice>,
    in_vc: Arc<AtomicBool>,
    /// Bounded browser mic -> client mic (10 ms mono frames); drops when not in voice.
    feed_tx: SyncSender<Vec<f32>>,
    feed_rx: Option<Receiver<Vec<f32>>>,
    dec: rusty_opus::OpusDecoder,
    mic_buf: Vec<f32>,
    pcm: Vec<f32>,
    /// Highest seq sent to the browser, the edit counter it has seen, deletions sent.
    sent: u64,
    edits: u64,
    gone: usize,
    pending_error: Option<String>,
    /// Queued JSON control/file messages to flush cleanly over the data channel.
    dc_queue: VecDeque<String>,
    /// Active attachment download count (capped to MAX_WEB_FETCHES).
    fetching: Arc<AtomicUsize>,
    /// In-progress file upload from the browser (max 1 at a time).
    upload: Option<WebUpload>,
}

/// Pure snapshot projection from `voice::State` + bridge cursors (`eea432d`, `73fa3d2`).
/// Returns `(json, next_sent, next_edits, next_gone, ended)` without mutating cursors until send succeeds.
pub(crate) fn build_snapshot_from_state(
    st: &crate::voice::State,
    sent: u64,
    edits: u64,
    gone_cursor: usize,
    muted: bool,
) -> (Value, u64, u64, usize, bool) {
    let line = |l: &crate::voice::Line| {
        let embed = l
            .embed
            .as_ref()
            .map(|e| json!({ "u": e.u, "s": e.s, "ti": e.ti, "d": e.d }));
        let reacts: Vec<Value> = l
            .reacts
            .iter()
            .map(|(e, who)| json!({ "e": e, "n": who.len() }))
            .collect();
        let file = l.file.as_ref().map(|f| {
            json!({
                "id": f.id,
                "name": f.name,
                "size": f.size,
                "img": f.is_image(),
                "vid": f.is_video(),
            })
        });
        json!({
            "seq": l.seq,
            "ch": l.ch,
            "uid": l.uid,
            "ts": l.ts,
            "name": l.name,
            "text": l.text,
            "file": file,
            "edited": l.edited,
            "reacts": reacts,
            "embed": embed,
        })
    };
    let start = st.msgs.partition_point(|l| l.seq <= sent);
    let mut lines = Vec::new();
    let mut approx = 0usize;
    let mut next_sent = sent;
    for l in st.msgs[start..].iter().take(120) {
        let v = line(l);
        let sz = v.to_string().len();
        if !lines.is_empty() && approx + sz > MAX_SNAPSHOT_BYTES {
            break;
        }
        approx += sz;
        next_sent = l.seq;
        lines.push(v);
    }
    // Edited lines we already sent; a line edited before it was sent goes as is.
    let patch: Vec<Value> = if st.edits > edits {
        st.msgs[..start]
            .iter()
            .filter(|l| l.rev > edits)
            .map(line)
            .collect()
    } else {
        vec![]
    };
    let next_edits = st.edits;
    let gone = st.deleted[gone_cursor.min(st.deleted.len())..].to_vec();
    let next_gone = st.deleted.len();
    let members: Vec<Value> = st
        .members
        .iter()
        .filter(|m| m.st != "inv" || m.vc.is_some())
        .map(|m| {
            let smute = st.smute.contains(&m.uid);
            let streams: Vec<&str> = m.streams.iter().map(|s| s.0.as_str()).collect();
            json!({
                "name": m.name,
                "vc": m.vc,
                "muted": m.muted,
                "smute": smute,
                "speaking": m.speaking(),
                "st": m.st,
                "bio": m.bio,
                "stream": m.stream(),
                "streams": streams,
            })
        })
        .collect();
    let me_smute = st.smute.contains(&st.uid);
    let ended = matches!(st.phase, Phase::Ended(_));
    let snap = json!({
        "op": "state",
        "live": st.phase == Phase::Live,
        "ended": ended,
        "phase": match &st.phase { Phase::Connecting(m) | Phase::Ended(m) => m.clone(), Phase::Live => String::new() },
        "server": st.server.as_ref().map(|s| json!({ "name": s.name, "channels": s.channels })),
        "members": members,
        "me": { "uid": st.uid, "voice_ch": st.voice_ch, "speaking": st.me_speaking, "muted": muted, "smute": me_smute },
        "ping": st.ping_ms,
        "lines": lines,
        "patch": patch,
        "gone": gone,
    });
    (snap, next_sent, next_edits, next_gone, ended)
}

impl Bridge {
    fn new(code: String, local: SocketAddr, host_stop: Arc<AtomicBool>) -> Self {
        let (feed_tx, feed_rx) = sync_channel(16);
        Self {
            code,
            local,
            host_stop,
            voice: None,
            in_vc: Arc::new(AtomicBool::new(false)),
            feed_tx,
            feed_rx: Some(feed_rx),
            dec: rusty_opus::OpusDecoder::new(48_000, 1).expect("opus 48k mono"),
            mic_buf: vec![0f32; 5760],
            pcm: vec![],
            sent: 0,
            edits: 0,
            gone: 0,
            pending_error: None,
            dc_queue: VecDeque::new(),
            fetching: Arc::new(AtomicUsize::new(0)),
            upload: None,
        }
    }

    fn enqueue(&mut self, v: Value) {
        self.dc_queue.push_back(v.to_string());
    }

    /// One command from the page.
    fn command(&mut self, data: &[u8], out: &Sender<Ev>) {
        let Ok(v) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        match (v["op"].as_str(), &self.voice) {
            (Some("hello"), None) => {
                let name = match clean(v["name"].as_str().unwrap_or(""), 24) {
                    n if n.is_empty() => "Amigo".to_string(),
                    n => n,
                };
                let auth = v["auth"].as_str().unwrap_or("");
                if !(16..=64).contains(&auth.len())
                    || !auth.chars().all(|c| c.is_ascii_alphanumeric())
                {
                    self.pending_error = Some("Identidade do navegador inválida.".into());
                    return;
                }
                let Some(feed) = self.feed_rx.take() else {
                    return;
                };
                let out = out.clone();
                let in_vc = self.in_vc.clone();
                let mut enc =
                    match rusty_opus::OpusEncoder::new(48_000, 1, rusty_opus::Application::Voip) {
                        Ok(e) => e,
                        Err(_) => {
                            self.pending_error = Some("Erro no codec de voz do host.".into());
                            return;
                        }
                    };
                enc.bitrate_bps = 64_000;
                let mut packet = vec![0u8; 1500];
                let mut mono = vec![0f32; 960];
                let speaker: crate::voice::Speaker = Box::new(move |stereo: &[f32]| {
                    // Skip encoding/sending 50 pkt/s of silence when the browser is not in voice.
                    if !in_vc.load(Relaxed) {
                        return;
                    }
                    for (m, lr) in mono.iter_mut().zip(stereo.as_chunks::<2>().0) {
                        *m = (lr[0] + lr[1]) * 0.5;
                    }
                    if let Ok(n) = enc.encode(&mono, 960, &mut packet) {
                        let _ = out.send(Ev::Out(packet[..n].to_vec()));
                    }
                });
                match Voice::join(
                    &self.code,
                    &name,
                    auth,
                    vec![],
                    Some(self.local),
                    Mic::Feed(Arc::new(Mutex::new(feed))),
                    1.0,
                    Arc::new(|| {}),
                    Some(speaker),
                ) {
                    Ok(voice) => self.voice = Some(voice),
                    Err(e) => {
                        eprintln!("[web] cliente: {e:#}");
                        self.pending_error = Some(format!("{e:#}"));
                    }
                }
            }
            (Some("post"), Some(voice)) => {
                if let (Some(ch), Some(text)) = (v["ch"].as_u64(), v["text"].as_str()) {
                    voice.post(&Dest::Ch(ch as u32), text);
                }
            }
            (Some("voice"), Some(voice)) => {
                let ch = v["ch"].as_u64().map(|c| c as u32);
                self.in_vc.store(ch.is_some(), Relaxed);
                if ch.is_none() {
                    voice.set_stream(vec![]);
                }
                voice.set_voice(ch);
            }
            (Some("stream"), Some(voice)) => {
                if self.in_vc.load(Relaxed) {
                    voice.set_stream(parse_streams(&v["links"]));
                } else {
                    voice.set_stream(vec![]);
                }
            }
            (Some("mute"), Some(voice)) => voice
                .muted
                .store(v["on"].as_bool().unwrap_or(false), Relaxed),
            (Some("fget"), Some(voice)) => {
                let id = v["id"].as_str().unwrap_or("").to_string();
                let name = clean(v["name"].as_str().unwrap_or("arquivo"), 60);
                let size = v["size"].as_u64().unwrap_or(0);
                let fref = FileRef {
                    id: id.clone(),
                    name,
                    size,
                };
                if fref.fid().is_none() || size == 0 || size > MAX_FILE {
                    self.enqueue(json!({ "op": "ferr", "id": id, "error": "Anexo inválido." }));
                    return;
                }
                if self.fetching.fetch_add(1, Relaxed) >= MAX_WEB_FETCHES {
                    self.fetching.fetch_sub(1, Relaxed);
                    self.enqueue(json!({ "op": "ferr", "id": id, "error": "Aguarde os downloads em andamento." }));
                    return;
                }
                let out = out.clone();
                let fetching = self.fetching.clone();
                voice.fetch_bytes_async(fref, move |res| {
                    fetching.fetch_sub(1, Relaxed);
                    let _ = out.send(Ev::FileReady { id, res });
                });
            }
            (Some("fup_start"), Some(_)) => {
                let uid = clean(v["uid"].as_str().unwrap_or(""), 32);
                let ch = v["ch"].as_u64().unwrap_or(0) as u32;
                let name = clean(v["name"].as_str().unwrap_or("arquivo"), 60);
                let size = v["size"].as_u64().unwrap_or(0);
                let text = clean(v["text"].as_str().unwrap_or(""), crate::community::MAX_TEXT);
                if uid.is_empty() || ch == 0 || size == 0 || size > MAX_FILE {
                    self.enqueue(json!({ "op": "fup_err", "uid": uid, "error": "Arquivo inválido ou maior que 25 MB." }));
                    return;
                }
                self.upload = Some(WebUpload {
                    uid,
                    ch,
                    name: if name.is_empty() {
                        "arquivo".into()
                    } else {
                        name
                    },
                    expected_size: size as usize,
                    text,
                    data: Vec::with_capacity((size as usize).min(256 * 1024)),
                });
            }
            (Some("fup_chunk"), Some(_)) => {
                let uid = v["uid"].as_str().unwrap_or("");
                let b64 = v["b64"].as_str().unwrap_or("");
                let Some(up) = self.upload.as_mut().filter(|u| u.uid == uid) else {
                    return;
                };
                match b64_decode(b64) {
                    Some(bytes) if up.data.len() + bytes.len() <= up.expected_size => {
                        up.data.extend_from_slice(&bytes);
                    }
                    _ => {
                        let uid = up.uid.clone();
                        self.upload = None;
                        self.enqueue(json!({ "op": "fup_err", "uid": uid, "error": "Pedaço de envio inválido." }));
                    }
                }
            }
            (Some("fup_end"), Some(voice)) => {
                let uid = v["uid"].as_str().unwrap_or("");
                let Some(up) = self.upload.take() else {
                    return;
                };
                if up.uid != uid || up.data.len() != up.expected_size {
                    self.enqueue(
                        json!({ "op": "fup_err", "uid": uid, "error": "Envio incompleto." }),
                    );
                    return;
                }
                voice.send_bytes(Dest::Ch(up.ch), up.name, move || Ok(up.data), up.text);
                self.enqueue(json!({ "op": "fup_ok", "uid": up.uid }));
            }
            _ => {}
        }
    }

    fn queue_file_chunks(&mut self, id: String, res: Result<Vec<u8>, String>) {
        match res {
            Ok(bytes) => {
                let total = bytes.len().div_ceil(WEB_FILE_CHUNK).max(1);
                for (i, chunk) in bytes.chunks(WEB_FILE_CHUNK).enumerate() {
                    self.enqueue(json!({
                        "op": "fdata",
                        "id": id,
                        "i": i,
                        "n": total,
                        "b64": b64_encode(chunk),
                    }));
                }
            }
            Err(error) => {
                self.enqueue(json!({ "op": "ferr", "id": id, "error": error }));
            }
        }
    }

    /// Browser mic packet -> 10 ms frames for the client (only while in a voice channel).
    fn mic(&mut self, opus: &[u8]) {
        if !self.in_vc.load(Relaxed) {
            self.pcm.clear();
            return;
        }
        if let Ok(n) = self.dec.decode(opus, 5760, &mut self.mic_buf) {
            self.pcm.extend_from_slice(&self.mic_buf[..n]);
        }
        while self.pcm.len() >= 480 {
            let frame: Vec<f32> = self.pcm.drain(..480).collect();
            let _ = self.feed_tx.try_send(frame);
        }
    }

    /// Builds a snapshot and returns `(json, next_sent, next_edits, next_gone, ended)`.
    /// Cursor state is committed by the caller ONLY after `c.write(...)` succeeds.
    fn build_snapshot(&self) -> Option<(Value, u64, u64, usize, bool)> {
        let v = self.voice.as_ref()?;
        let st = v.state();
        self.in_vc.store(st.voice_ch.is_some(), Relaxed);
        let muted = v.muted.load(Relaxed);
        Some(build_snapshot_from_state(
            &st,
            self.sent,
            self.edits,
            self.gone,
            muted,
        ))
    }

    fn run(
        mut self,
        mut rtc: Rtc,
        sockets: &[Arc<UdpSocket>],
        rx: Receiver<Ev>,
        out: Sender<Ev>,
    ) -> Result<()> {
        let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
            .iter()
            .filter_map(|s| s.local_addr().ok().map(|a| (a, s.clone())))
            .collect();
        let mut chan: Option<ChannelId> = None;
        let mut audio: Option<(Mid, Pt)> = None;
        let mut connected = false;
        let mut disconnected_at: Option<Instant> = None;
        let started = Instant::now();
        let mut rtp = 0u64;
        let mut last_push = Instant::now();
        let mut last_dc_flush = Instant::now();
        // Kick str0m's ICE agent immediately so connectivity checks don't wait on rx timeout.
        rtc.handle_input(Input::Timeout(started))?;
        loop {
            if self.host_stop.load(Relaxed) {
                rtc.disconnect();
                return Ok(());
            }
            let timeout = loop {
                match rtc.poll_output()? {
                    Output::Timeout(t) => break t,
                    Output::Transmit(t) => {
                        if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                            let _ = s.send_to(&t.contents, t.destination);
                        }
                    }
                    Output::Event(e) => match e {
                        Event::Connected => {
                            connected = true;
                            disconnected_at = None;
                        }
                        Event::MediaAdded(m) if m.kind == MediaKind::Audio => {
                            audio = crate::rtc::pick_pt(&mut rtc, m.mid, Codec::Opus)
                                .map(|pt| (m.mid, pt));
                        }
                        Event::ChannelOpen(id, _) => chan = Some(id),
                        Event::ChannelData(d) => self.command(&d.data, &out),
                        Event::MediaData(d) if audio.is_some_and(|(mid, _)| mid == d.mid) => {
                            self.mic(&d.data)
                        }
                        Event::ChannelClose(_) => return Ok(()),
                        Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                            disconnected_at.get_or_insert_with(Instant::now);
                        }
                        Event::IceConnectionStateChange(
                            IceConnectionState::Connected | IceConnectionState::Completed,
                        ) => {
                            disconnected_at = None;
                        }
                        _ => {}
                    },
                }
            };
            if !connected && started.elapsed() > Duration::from_secs(30) {
                return Err(anyhow!("o navegador não conectou em 30 s"));
            }
            if disconnected_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
                return Ok(());
            }
            if let Some(id) = chan
                && let Some(err) = self.pending_error.take()
                && let Some(mut c) = rtc.channel(id)
            {
                let msg = json!({ "op": "error", "text": err });
                let _ = c.write(false, msg.to_string().as_bytes());
            }
            // Pace queued attachment chunks so DataChannel transfers never stall voice audio.
            if !self.dc_queue.is_empty()
                && last_dc_flush.elapsed() >= Duration::from_millis(12)
                && let Some(id) = chan
                && let Some(mut c) = rtc.channel(id)
            {
                last_dc_flush = Instant::now();
                for _ in 0..3 {
                    let Some(front) = self.dc_queue.front() else {
                        break;
                    };
                    if c.write(false, front.as_bytes()).is_ok() {
                        self.dc_queue.pop_front();
                    } else {
                        break;
                    }
                }
            }
            let now = Instant::now();
            if now >= timeout {
                rtc.handle_input(Input::Timeout(now))?;
                continue;
            }
            let max_wait = if self.dc_queue.is_empty() { 50 } else { 12 };
            let wait = timeout
                .saturating_duration_since(now)
                .min(Duration::from_millis(max_wait));
            match rx.recv_timeout(wait) {
                Ok(Ev::Packet { data, source, dest }) => {
                    if let Ok(contents) = (&*data).try_into() {
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: dest,
                                contents,
                            },
                        );
                        if rtc.accepts(&input) {
                            rtc.handle_input(input)?;
                        }
                    }
                }
                Ok(Ev::Out(opus)) => {
                    if let (true, Some((mid, pt))) = (connected, audio)
                        && let Some(w) = rtc.writer(mid)
                    {
                        w.write(
                            pt,
                            Instant::now(),
                            MediaTime::new(rtp, Frequency::FORTY_EIGHT_KHZ),
                            opus,
                        )?;
                    }
                    rtp += 960;
                }
                Ok(Ev::FileReady { id, res }) => self.queue_file_chunks(id, res),
                Err(RecvTimeoutError::Timeout) => {
                    rtc.handle_input(Input::Timeout(Instant::now()))?
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            if last_push.elapsed() >= Duration::from_millis(300) {
                last_push = Instant::now();
                if let Some(id) = chan
                    && let Some((v, next_sent, next_edits, next_gone, ended)) =
                        self.build_snapshot()
                    && let Some(mut c) = rtc.channel(id)
                    && c.write(false, v.to_string().as_bytes()).is_ok()
                {
                    self.sent = next_sent;
                    self.edits = next_edits;
                    self.gone = next_gone;
                    if ended {
                        rtc.disconnect();
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Validates stream links sent by a browser member (`op: "stream"`).
/// Only genuine instScreen viewer links (capped at 4, ≤ 256 chars) are forwarded to the room.
pub(crate) fn parse_streams(v: &Value) -> Vec<(String, u32)> {
    let Some(arr) = v.as_array() else {
        return vec![];
    };
    let mut out = Vec::new();
    for item in arr.iter().take(4) {
        let (url, n) = match item {
            Value::String(s) => (s.as_str(), 0u32),
            Value::Object(m) => (
                m.get("url").and_then(|u| u.as_str()).unwrap_or(""),
                m.get("n").and_then(|x| x.as_u64()).unwrap_or(0).min(99) as u32,
            ),
            _ => continue,
        };
        if url.len() <= 256
            && crate::viewer::parse_link(url).is_ok()
            && !out.iter().any(|(u, _)| u == url)
        {
            out.push((url.to_string(), n));
        }
    }
    out
}

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ENC[((n >> 18) & 63) as usize] as char);
        out.push(B64_ENC[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64_ENC[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ENC[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn b64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for q in bytes.as_chunks::<4>().0 {
        let a = val(q[0])?;
        let b = val(q[1])?;
        let pad2 = q[2] == b'=';
        let pad3 = q[3] == b'=';
        if pad2 && !pad3 {
            return None;
        }
        let c = if pad2 { 0 } else { val(q[2])? };
        let d = if pad3 { 0 } else { val(q[3])? };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xFF) as u8);
        if !pad2 {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if !pad3 {
            out.push((n & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_streams_validates_and_caps() {
        let v = json!([
            { "url": "https://eduardotai.github.io/instscreen/#s=room1&t=tok123", "n": 2 },
            "https://eduardotai.github.io/instscreen/#s=room2&t=tok456",
            "javascript:alert(1)",
            "https://example.com/no-token",
            { "url": "https://eduardotai.github.io/instscreen/#s=room1&t=tok123", "n": 5 },
        ]);
        let res = parse_streams(&v);
        assert_eq!(res.len(), 2);
        assert_eq!(
            res[0],
            (
                "https://eduardotai.github.io/instscreen/#s=room1&t=tok123".to_string(),
                2
            )
        );
        assert_eq!(
            res[1],
            (
                "https://eduardotai.github.io/instscreen/#s=room2&t=tok456".to_string(),
                0
            )
        );
    }

    #[test]
    fn base64_roundtrip_and_invalid() {
        for sample in [
            &b""[..],
            &b"a"[..],
            &b"ab"[..],
            &b"abc"[..],
            &b"hello instScreen \x00\xff\x7f"[..],
        ] {
            let enc = b64_encode(sample);
            assert_eq!(b64_decode(&enc).as_deref(), Some(sample));
        }
        assert_eq!(b64_encode(b"Man"), "TWFu");
        assert_eq!(b64_encode(b"Ma"), "TWE=");
        assert_eq!(b64_encode(b"M"), "TQ==");
        assert!(b64_decode("abc").is_none());
        assert!(b64_decode("ab=a").is_none());
        assert!(b64_decode("!!!!").is_none());
    }

    #[test]
    fn queue_file_chunks_splits_and_handles_errors() {
        let mut b = Bridge::new(
            String::new(),
            "127.0.0.1:47800".parse().unwrap(),
            Arc::new(AtomicBool::new(false)),
        );
        let payload: Vec<u8> = (0..(WEB_FILE_CHUNK * 2 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        b.queue_file_chunks("0123456789abcdef".into(), Ok(payload.clone()));
        assert_eq!(b.dc_queue.len(), 3);
        let mut rebuilt = Vec::new();
        for (idx, msg) in b.dc_queue.iter().enumerate() {
            let v: Value = serde_json::from_str(msg).unwrap();
            assert_eq!(v["op"], "fdata");
            assert_eq!(v["i"], idx);
            assert_eq!(v["n"], 3);
            rebuilt.extend(b64_decode(v["b64"].as_str().unwrap()).unwrap());
        }
        assert_eq!(rebuilt, payload);

        b.dc_queue.clear();
        b.queue_file_chunks("deadbeef00000000".into(), Err("sumiu".into()));
        assert_eq!(b.dc_queue.len(), 1);
        let err: Value = serde_json::from_str(&b.dc_queue[0]).unwrap();
        assert_eq!(err["op"], "ferr");
        assert_eq!(err["error"], "sumiu");
    }
}
