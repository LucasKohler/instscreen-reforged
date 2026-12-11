//! Native viewer: watches a share inside the app from an invite link.
//! Signaling is the native offer/answer flow (we send the offer, the host answers), so the host
//! needs no change: to it, the app is just one more viewer.

use anyhow::{Context, Result, anyhow};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use str0m::change::SdpAnswer;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, RtcConfig};

use crate::decoder::{Decoder, Nv12};
use crate::playback::Playback;

#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    /// `http://ip:port/#t=TOKEN` (host LAN offer endpoint).
    Lan { addr: String, token: String },
    /// `instscreen://sala/ROOM#t=TOKEN` (signaling through the MQTT brokers).
    /// Legacy `instscreen://#s=ROOM&t=TOKEN` and `https://…/#s=ROOM&t=TOKEN`
    /// links are still accepted for compatibility.
    Internet { room: String, token: String },
}

pub fn parse_link(s: &str) -> Result<Link> {
    let s = s.trim();
    if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        anyhow::bail!("Link inválido.");
    }
    let (base, frag) = s
        .split_once('#')
        .context("Esse link não parece do instScreen (falta o código da sala).")?;
    // Canonical form: exactly one id segment in the path (`sala/<id>`) and
    // exactly one non-empty `t=` in the fragment. A legacy `s=` field, a
    // duplicated `t=`, an extra path segment or an empty id/token are all
    // ambiguous, so they are rejected instead of first-wins. Controls and
    // whitespace were already rejected above for every form.
    let canonical_prefix = "instscreen://sala/";
    if base
        .get(..canonical_prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(canonical_prefix))
    {
        let id = &base[canonical_prefix.len()..];
        if id.is_empty() || id.contains('/') || id.contains('?') || frag.contains('#') {
            anyhow::bail!("Link inválido.");
        }
        let mut token: Option<&str> = None;
        for field in frag.split('&') {
            if field.starts_with("s=") {
                anyhow::bail!("Link inválido.");
            }
            if let Some(t) = field.strip_prefix("t=") {
                if token.is_some() {
                    anyhow::bail!("Link inválido.");
                }
                token = Some(t);
            }
        }
        let token = token
            .filter(|t| !t.is_empty())
            .context("Link incompleto: falta o código da sala.")?;
        return Ok(Link::Internet {
            room: id.to_string(),
            token: token.to_string(),
        });
    }
    let kv = |k: &str| {
        frag.split('&')
            .find_map(|p| p.strip_prefix(&format!("{k}=")))
            .map(String::from)
    };
    let token = kv("t")
        .filter(|t| !t.is_empty())
        .context("Link incompleto: falta o código da sala.")?;
    if let Some(room) = kv("s") {
        let native_invite =
            base.is_empty() || base.eq_ignore_ascii_case(crate::relay::INVITE_PREFIX);
        if room.is_empty()
            || (!native_invite && !base.starts_with("https://") && !base.starts_with("http://"))
        {
            anyhow::bail!("Link inválido.");
        }
        return Ok(Link::Internet { room, token });
    }
    let addr = base
        .strip_prefix("http://")
        .context("Link de rede local inválido.")?
        .trim_end_matches('/')
        .to_string();
    if addr.is_empty() {
        anyhow::bail!("Link de rede local inválido.");
    }
    Ok(Link::Lan { addr, token })
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Connecting(String),
    Live,
    Ended { title: String, text: String },
}

#[derive(Clone, Debug, Default)]
pub struct WatchStats {
    pub w: u32,
    pub h: u32,
    pub fps: f32,
    pub kbps: u32,
    pub rtt_ms: Option<u32>,
    pub route: String,
    pub freezes: u32,
}

/// A running watch. Drop it to leave.
pub struct Watch {
    pub phase: Arc<Mutex<Phase>>,
    /// Newest decoded picture, taken by the renderer.
    pub frame: Arc<Mutex<Option<Nv12>>>,
    pub stats: Arc<Mutex<WatchStats>>,
    /// 0..1 as f32 bits.
    pub volume: Arc<AtomicU32>,
    presence_state: Arc<Mutex<Option<crate::relay::RoomDecision>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

impl Watch {
    pub fn start(
        link: &str,
        name: &str,
        brokers: Vec<String>,
        volume: f32,
        repaint: Repaint,
    ) -> Result<Self> {
        let link = parse_link(link)?;
        let mut w = Self {
            phase: Arc::new(Mutex::new(Phase::Connecting("Preparando conexão…".into()))),
            frame: Arc::default(),
            stats: Arc::default(),
            volume: Arc::new(AtomicU32::new(volume.to_bits())),
            presence_state: Arc::new(Mutex::new(None)),
            stop: Arc::default(),
            thread: None,
        };
        let ctx = Ctx {
            phase: w.phase.clone(),
            frame: w.frame.clone(),
            stats: w.stats.clone(),
            volume: w.volume.clone(),
            presence_state: w.presence_state.clone(),
            stop: w.stop.clone(),
            repaint,
        };
        let name = name.to_string();
        let thread = std::thread::Builder::new()
            .name("instscreen-watch".into())
            .spawn(move || watch_loop(&ctx, &link, &name, &brokers))?;
        w.thread = Some(thread);
        Ok(w)
    }

    pub fn phase(&self) -> Phase {
        self.phase.lock().unwrap().clone()
    }

    // Latest presence classification recorded by the watch loop at the
    // reconnection point (1.4 retry/wait consumes it; 1.3 does not act on it).
    #[allow(dead_code)]
    pub(crate) fn presence_decision(&self) -> Option<crate::relay::RoomDecision> {
        *self.presence_state.lock().unwrap()
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 1.0).to_bits(), Relaxed);
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Don't join: signaling can block for up to 20 s and this runs on the UI thread.
        // The thread sees `stop` at its next step and cleans up by itself.
        self.stop.store(true, Relaxed);
        self.thread.take();
    }
}

struct Ctx {
    phase: Arc<Mutex<Phase>>,
    frame: Arc<Mutex<Option<Nv12>>>,
    stats: Arc<Mutex<WatchStats>>,
    volume: Arc<AtomicU32>,
    presence_state: Arc<Mutex<Option<crate::relay::RoomDecision>>>,
    stop: Arc<AtomicBool>,
    repaint: Repaint,
}

impl Ctx {
    fn set(&self, p: Phase) {
        *self.phase.lock().unwrap() = p;
        (self.repaint)();
    }
}

/// User-facing end states (same wording as the web viewer).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    Refused(String),
    /// A private stream: waiting for the streamer to let us in (we ask again).
    Wait(String),
    Signal(String),
    Ice {
        local_v6: bool,
        remote_v6: bool,
    },
    Dropped,
    Stopped,
}

/// True if the SDP contains at least one IPv6 `a=candidate:` (checks field 4, the IP address,
/// not the whole line — `"a=candidate:"` itself contains `:`).
pub(crate) fn sdp_has_ipv6(sdp: &str) -> bool {
    sdp.lines().any(|l| {
        l.starts_with("a=candidate:")
            && l.split_whitespace()
                .nth(4)
                .is_some_and(|ip| ip.contains(':'))
    })
}

/// Sleeps `d` unless the viewer is closed meanwhile (then false).
fn pause(ctx: &Ctx, d: Duration) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if ctx.stop.load(Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RetryStep {
    Stop,
    Wait(String),
    End(End),
    Retry(u64),
}

pub(crate) fn step_watch_retry(
    res: std::result::Result<(), (End, bool)>,
    ever_live: &mut bool,
    retries: &mut u64,
) -> RetryStep {
    let end = match res {
        Ok(()) | Err((End::Stopped, _)) => return RetryStep::Stop,
        Err((End::Wait(msg), _)) => return RetryStep::Wait(msg),
        Err((End::Refused(msg), _)) => return RetryStep::End(End::Refused(msg)),
        Err((e, was_live)) => {
            if was_live {
                *ever_live = true;
                *retries = 0;
            }
            e
        }
    };
    if !*ever_live || *retries >= 3 {
        return RetryStep::End(end);
    }
    *retries += 1;
    RetryStep::Retry(*retries)
}

fn watch_loop(ctx: &Ctx, link: &Link, name: &str, brokers: &[String]) {
    // Network blip: reconnect by ourselves a few times before showing the end screen (CP6).
    let mut retries = 0u64;
    let mut ever_live = false;
    // One gate per watch: every session begins a fresh attempt on it and
    // feeds it from all brokers plus flowing media, across retries.
    let presence_gate = match link {
        Link::Internet { .. } => Some(Arc::new(Mutex::new(crate::relay::PresenceGate::new()))),
        Link::Lan { .. } => None,
    };
    loop {
        let (res, decision) = session(ctx, link, name, brokers, presence_gate.clone());
        if let Some(decision) = decision {
            // Recorded where 1.4 retry/wait will consume it, right before the
            // existing retry step below; the step itself is unchanged in 1.3.
            *ctx.presence_state.lock().unwrap() = Some(decision);
        }
        match step_watch_retry(res, &mut ever_live, &mut retries) {
            RetryStep::Stop => return,
            RetryStep::Wait(msg) => {
                ctx.set(Phase::Connecting(msg));
                if !pause(ctx, Duration::from_secs(3)) {
                    return;
                }
            }
            RetryStep::End(end) => return ctx.set(end_phase(end, link)),
            RetryStep::Retry(n) => {
                ctx.set(Phase::Connecting(format!(
                    "Conexão caiu. Reconectando ({n}/3)…"
                )));
                if !pause(ctx, Duration::from_secs(2 * n)) {
                    return;
                }
            }
        }
    }
}

pub(crate) fn end_phase(e: End, link: &Link) -> Phase {
    let (title, text) = match e {
        End::Refused(t) | End::Wait(t) => ("Não deu para entrar".into(), t),
        End::Signal(detail) => (
            "Não foi possível falar com quem transmite".into(),
            match link {
                Link::Internet { .. } => format!(
                    "O serviço de sinalização não respondeu. A transmissão pode ter parado, ou o link é antigo. ({detail})"
                ),
                Link::Lan { .. } => format!("O PC de quem transmite não respondeu nesta rede. ({detail})"),
            },
        ),
        End::Ice {
            local_v6,
            remote_v6,
        } => (
            "Não foi possível conectar".into(),
            match (local_v6, remote_v6) {
                (true, true) => "A conexão direta entre as duas redes foi bloqueada (firewall do Windows, antivírus ou firewall IPv6 do roteador, mesmo com IPv6 nos dois lados). Confira o firewall nos dois PCs.",
                (false, true) => "Seu PC/roteador está sem IPv6 (quem transmite tem), e o CGNAT/NAT da operadora bloqueou a conexão direta por IPv4. Ative o IPv6 no seu roteador.",
                (true, false) => "Quem transmite está sem IPv6 (seu PC tem), e o CGNAT/NAT da operadora bloqueou a conexão direta por IPv4. Quem transmite precisa ativar o IPv6 no roteador.",
                (false, false) => "Nenhum dos dois lados tem IPv6, e a conexão direta por IPv4 foi bloqueada (CGNAT, firewall ou NAT restritivo). Os dois lados precisam ativar o IPv6 no roteador.",
            }
            .into(),
        ),
        End::Dropped | End::Stopped => (
            "A transmissão terminou".into(),
            "Quem transmite parou, te removeu da sala, ou a conexão caiu.".into(),
        ),
    };
    Phase::Ended { title, text }
}

/// Sends the offer body, returns the host's `res` JSON ({answer} or {error})
/// plus the presence gate for Internet links (`None` on LAN, which is
/// untouched). The gate is begun with this attempt's fresh viewer id and fed
/// by every broker thread; `session`/`run` keep feeding it with real media.
pub(crate) fn signal(
    link: &Link,
    body: serde_json::Value,
    brokers: &[String],
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
) -> Result<(
    serde_json::Value,
    Option<Arc<Mutex<crate::relay::PresenceGate>>>,
)> {
    match link {
        Link::Lan { addr, .. } => Ok((http_post(addr, "/offer", &body.to_string())?, None)),
        Link::Internet { room, token } => {
            // Ask through every broker at once with ONE shared (vid, ts)
            // so the host deduplicates and never spawns duplicate peers; first reply wins.
            // The vid is generated fresh here, so every attempt correlates anew.
            let (vid, ts) = crate::relay::new_viewer_id();
            let gate =
                gate.unwrap_or_else(|| Arc::new(Mutex::new(crate::relay::PresenceGate::new())));
            gate.lock().unwrap().begin_attempt(&vid);
            let cancel = Arc::new(AtomicBool::new(false));
            let (tx, rx) = channel();
            for b in brokers {
                let (tx, b, room, token, body, vid, gate_thread, cancel) = (
                    tx.clone(),
                    b.clone(),
                    room.clone(),
                    token.clone(),
                    body.clone(),
                    vid.clone(),
                    gate.clone(),
                    cancel.clone(),
                );
                std::thread::spawn(move || {
                    let _ = tx.send(crate::relay::viewer_request_with_gate(
                        &b,
                        &room,
                        &token,
                        &vid,
                        ts,
                        body,
                        Duration::from_secs(20),
                        Some(&cancel),
                        gate_thread,
                    ));
                });
            }
            drop(tx);
            let mut last = anyhow!("nenhum servidor de sinalização configurado");
            for r in rx {
                match r {
                    Ok(v) => {
                        cancel.store(true, Relaxed);
                        return Ok((v["res"].clone(), Some(gate)));
                    }
                    Err(e) => last = e,
                }
            }
            Err(last)
        }
    }
}

fn http_post(addr: &str, path: &str, body: &str) -> Result<serde_json::Value> {
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
    let mut tcp = None;
    let mut last_err = None;
    for sa in addrs {
        match TcpStream::connect_timeout(&sa, Duration::from_secs(5)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut s = tcp.ok_or_else(|| {
        last_err
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow!("endereço inválido"))
    })?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut resp = String::new();
    s.take(256 * 1024).read_to_string(&mut resp)?;
    let json = resp
        .split_once("\r\n\r\n")
        .map(|x| x.1)
        .context("resposta HTTP inválida")?;
    Ok(serde_json::from_str(json)?)
}

/// One connection attempt (Err carries (why, was it live)) plus the presence
/// classification it produced (`None` on LAN), computed from the shared gate
/// after signaling/media so `watch_loop` can record it for 1.4.
fn session(
    ctx: &Ctx,
    link: &Link,
    name: &str,
    brokers: &[String],
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
) -> (
    std::result::Result<(), (End, bool)>,
    Option<crate::relay::RoomDecision>,
) {
    let gate_for_decision = gate.clone();
    let res = session_inner(ctx, link, name, brokers, gate);
    let decision = gate_for_decision.map(|g| {
        g.lock()
            .unwrap()
            .decision(crate::platform::clock::now_secs())
    });
    (res, decision)
}

fn session_inner(
    ctx: &Ctx,
    link: &Link,
    name: &str,
    brokers: &[String],
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
) -> std::result::Result<(), (End, bool)> {
    let sig = |e: anyhow::Error| (End::Signal(format!("{e:#}")), false);
    let _timer = crate::prio::HighResTimer::acquire();
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        // A lost audio packet held everything back for 15 packets (~300 ms): Opus PLC covers the gap.
        .set_reordering_size_audio(2)
        .set_reordering_timeout_audio(Some(Duration::from_millis(40)))
        // Tighter video reordering (default 30 packets can stall low-latency streams on a single drop).
        .set_reordering_size_video(8)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .build(Instant::now());
    let sockets = crate::rtc::gather_candidates(&mut rtc).map_err(sig)?;
    let local_v6 = sockets
        .iter()
        .any(|s| s.local_addr().is_ok_and(|a| a.is_ipv6()));
    let mut api = rtc.sdp_api();
    let vmid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let amid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    let (offer, pending) = api.apply().ok_or_else(|| sig(anyhow!("oferta vazia")))?;
    ctx.set(Phase::Connecting("Falando com quem transmite…".into()));
    let token = match link {
        Link::Lan { token, .. } | Link::Internet { token, .. } => token,
    };
    let body = serde_json::json!({ "sdp": offer, "name": name, "t": token });
    let (res, gate) = signal(link, body, brokers, gate).map_err(sig)?;
    if let Some(w) = res["wait"].as_str() {
        return Err((End::Wait(w.chars().take(80).collect()), false));
    }
    if let Some(e) = res["error"].as_str() {
        return Err((End::Refused(e.to_string()), false));
    }
    let remote_v6 = res["answer"]["sdp"].as_str().is_some_and(sdp_has_ipv6);
    let answer: SdpAnswer =
        serde_json::from_value(res["answer"].clone()).map_err(|e| sig(e.into()))?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .map_err(|e| sig(anyhow!("SDP: {e}")))?;
    if ctx.stop.load(Relaxed) {
        return Err((End::Stopped, false));
    }
    ctx.set(Phase::Connecting("Abrindo conexão direta…".into()));
    run(ctx, rtc, sockets, vmid, amid, local_v6, remote_v6, gate)
}

fn note_gate_media(gate: &Option<Arc<Mutex<crate::relay::PresenceGate>>>, last: &mut Instant) {
    if let Some(gate) = gate
        && last.elapsed() >= Duration::from_secs(1)
    {
        gate.lock()
            .unwrap()
            .note_media(crate::platform::clock::now_secs());
        *last = Instant::now();
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    ctx: &Ctx,
    mut rtc: str0m::Rtc,
    sockets: Vec<UdpSocket>,
    vmid: Mid,
    amid: Mid,
    local_v6: bool,
    remote_v6: bool,
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
) -> std::result::Result<(), (End, bool)> {
    let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
    let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
        .iter()
        .filter_map(|s| s.local_addr().ok().map(|a| (a, s.clone())))
        .collect();
    let (tx, rx) = channel::<(crate::rtc::PacketBuf, SocketAddr, SocketAddr)>();
    crate::rtc::spawn_udp_readers(&sockets, move |d, s, t| tx.send((d, s, t)).is_ok())
        .map_err(|e| (End::Signal(format!("{e:#}")), false))?;

    // Decode off the network thread; a full queue (2 frames ≈ 33 ms) drops the frame and asks for a keyframe.
    let need_kf = Arc::new(AtomicBool::new(false));
    let (vtx, vrx) = sync_channel::<Arc<[u8]>>(2);
    let decoder = {
        let (frame, stats, repaint, need_kf) = (
            ctx.frame.clone(),
            ctx.stats.clone(),
            ctx.repaint.clone(),
            need_kf.clone(),
        );
        std::thread::Builder::new()
            .name("instscreen-decode".into())
            .spawn(move || decode_loop(vrx, frame, stats, repaint, need_kf))
            .map_err(|e| (End::Signal(e.to_string()), false))?
    };
    let audio = Playback::start(ctx.volume.clone(), crate::playback::STREAM)
        .map_err(|e| eprintln!("[watch] sem áudio: {e:#}"))
        .ok();
    let mut opus = rusty_opus::OpusDecoder::new(48_000, 2).ok();
    let mut pcm = vec![0f32; 5760 * 2];

    let started = Instant::now();
    // Kick str0m's ICE agent immediately so connectivity checks don't stall waiting for the first
    // rx timeout / stats tick.
    if rtc.handle_input(Input::Timeout(started)).is_err() {
        drop(vtx);
        let _ = decoder.join();
        return Err((
            End::Ice {
                local_v6,
                remote_v6,
            },
            false,
        ));
    }
    let mut connected = false;
    let mut disconnected_at: Option<Instant> = None;
    let mut decoder_dead = false;
    let mut last_kf = Instant::now() - Duration::from_secs(10);
    let mut bytes = 0u64;
    let mut mark = Instant::now();
    let mut last_gate_media = Instant::now() - Duration::from_secs(10);
    let result = loop {
        if ctx.stop.load(Relaxed) {
            rtc.disconnect();
            while let Ok(out) = rtc.poll_output() {
                match out {
                    Output::Transmit(t) => {
                        if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                            let _ = s.send_to(&t.contents, t.destination);
                        }
                    }
                    Output::Timeout(_) => break,
                    Output::Event(_) => {}
                }
            }
            break Err((End::Stopped, connected));
        }
        let timeout = loop {
            let out = match rtc.poll_output() {
                Ok(o) => o,
                Err(_) => break None,
            };
            match out {
                Output::Timeout(t) => break Some(t),
                Output::Transmit(t) => {
                    if let Some((_, s)) = sock_map.iter().find(|(a, _)| *a == t.source) {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(e) => match e {
                    Event::Connected => {
                        connected = true;
                        disconnected_at = None;
                        ctx.set(Phase::Live);
                    }
                    Event::MediaData(d) if d.mid == vmid => {
                        note_gate_media(&gate, &mut last_gate_media);
                        bytes += d.data.len() as u64;
                        if !d.contiguous && !decoder_dead {
                            need_kf.store(true, Relaxed);
                        }
                        if !decoder_dead {
                            match vtx.try_send(d.data) {
                                Ok(()) => {}
                                Err(TrySendError::Full(_)) => need_kf.store(true, Relaxed),
                                Err(TrySendError::Disconnected(_)) => {
                                    decoder_dead = true;
                                    need_kf.store(false, Relaxed);
                                }
                            }
                        }
                    }
                    Event::MediaData(d) if d.mid == amid => {
                        note_gate_media(&gate, &mut last_gate_media);
                        bytes += d.data.len() as u64;
                        if let (Some(dec), Some(out)) = (opus.as_mut(), audio.as_ref()) {
                            if !d.contiguous
                                && let Ok(n) = dec.decode(&[], 960, &mut pcm)
                            {
                                out.push(&pcm[..n * 2]);
                            }
                            if let Ok(n) = dec.decode(&d.data, 5760, &mut pcm) {
                                out.push(&pcm[..n * 2]);
                            }
                        }
                    }
                    Event::PeerStats(s) => {
                        let mut st = ctx.stats.lock().unwrap();
                        if let Some(pair) = &s.selected_candidate_pair {
                            if let Some(r) = pair.current_round_trip_time {
                                st.rtt_ms = Some(r.as_millis() as u32);
                            }
                            st.route = crate::rtc::route_label(pair.local.addr, pair.remote.addr);
                        }
                        if let Some(r) = s.rtt {
                            st.rtt_ms = Some(r.as_millis() as u32);
                        }
                    }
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
        let Some(timeout) = timeout else {
            break Err((
                if connected {
                    End::Dropped
                } else {
                    End::Ice {
                        local_v6,
                        remote_v6,
                    }
                },
                connected,
            ));
        };
        if disconnected_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
            break Err((
                if connected {
                    End::Dropped
                } else {
                    End::Ice {
                        local_v6,
                        remote_v6,
                    }
                },
                connected,
            ));
        }
        if !connected && started.elapsed() > Duration::from_secs(20) {
            break Err((
                End::Ice {
                    local_v6,
                    remote_v6,
                },
                false,
            ));
        }
        if connected
            && !decoder_dead
            && need_kf.load(Relaxed)
            && last_kf.elapsed() > Duration::from_millis(500)
            && let Some(mut w) = rtc.writer(vmid)
            && w.request_keyframe(None, KeyframeRequestKind::Pli).is_ok()
        {
            need_kf.store(false, Relaxed);
            last_kf = Instant::now();
        }
        if mark.elapsed() >= Duration::from_secs(1) {
            let mut st = ctx.stats.lock().unwrap();
            st.kbps = (bytes as f64 * 8.0 / 1000.0 / mark.elapsed().as_secs_f64()) as u32;
            (bytes, mark) = (0, Instant::now());
        }
        let now = Instant::now();
        if now >= timeout {
            if rtc.handle_input(Input::Timeout(now)).is_err() {
                break Err((
                    if connected {
                        End::Dropped
                    } else {
                        End::Ice {
                            local_v6,
                            remote_v6,
                        }
                    },
                    connected,
                ));
            }
            continue;
        }
        let wait = timeout
            .saturating_duration_since(now)
            .min(Duration::from_millis(100));
        let ok = match rx.recv_timeout(wait) {
            Ok(first) => {
                let batch_now = Instant::now();
                let mut cur = Some(first);
                let mut batch = 0usize;
                let mut all_ok = true;
                while let Some((data, source, destination)) = cur {
                    if let Ok(contents) = (&*data).try_into() {
                        let input = Input::Receive(
                            batch_now,
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination,
                                contents,
                            },
                        );
                        if rtc.accepts(&input) && rtc.handle_input(input).is_err() {
                            all_ok = false;
                            break;
                        }
                    }
                    batch += 1;
                    if batch >= 32 {
                        break;
                    }
                    cur = rx.try_recv().ok();
                }
                if all_ok {
                    let after = Instant::now();
                    if after >= timeout && rtc.handle_input(Input::Timeout(after)).is_err() {
                        all_ok = false;
                    }
                }
                all_ok
            }
            Err(RecvTimeoutError::Timeout) => {
                rtc.handle_input(Input::Timeout(Instant::now())).is_ok()
            }
            Err(RecvTimeoutError::Disconnected) => false,
        };
        if !ok {
            break Err((
                if connected {
                    End::Dropped
                } else {
                    End::Ice {
                        local_v6,
                        remote_v6,
                    }
                },
                connected,
            ));
        }
    };
    drop(vtx);
    let _ = decoder.join();
    result
}

pub fn decode_loop(
    rx: std::sync::mpsc::Receiver<Arc<[u8]>>,
    frame: Arc<Mutex<Option<Nv12>>>,
    stats: Arc<Mutex<WatchStats>>,
    repaint: Repaint,
    need_kf: Arc<AtomicBool>,
) {
    #[cfg(windows)]
    let _com = crate::audio::ComGuard::init();
    let mut dec = match Decoder::new() {
        Ok(d) => d,
        Err(e) => return eprintln!("[watch] decoder: {e:#}"),
    };
    let (mut n, mut mark, mut last_frame) = (0u32, Instant::now(), Instant::now());
    let mut seen_any = false;
    let mut last_size = (0u32, 0u32);
    for au in rx {
        let r = dec.decode(&au, |f| {
            let now = Instant::now();
            let freeze =
                seen_any && now.saturating_duration_since(last_frame) > Duration::from_millis(250);
            let size_changed = (f.w, f.h) != last_size;
            if size_changed || freeze {
                let mut st = stats.lock().unwrap();
                if size_changed {
                    (st.w, st.h) = (f.w, f.h);
                    last_size = (f.w, f.h);
                }
                if freeze {
                    st.freezes += 1;
                }
            }
            seen_any = true;
            last_frame = now;
            n += 1;
            *frame.lock().unwrap() = Some(f);
            repaint();
        });
        if r.is_err() {
            need_kf.store(true, Relaxed);
        }
        let elapsed = mark.elapsed();
        if elapsed >= Duration::from_secs(1) {
            stats.lock().unwrap().fps = n as f32 / elapsed.as_secs_f32();
            (n, mark) = (0, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn links() {
        // Canonical intermediate invite: no published page, same fragment fields.
        assert_eq!(
            parse_link("instscreen://#s=room1&t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        // Fragment-only paste reuses the same representation.
        assert_eq!(
            parse_link("#s=room1&t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        assert_eq!(
            parse_link("https://instscreen.com.br/#s=room1&t=tok&n=Ana").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        // Old GitHub Pages links still open in the app.
        assert_eq!(
            parse_link("https://eduardotai.github.io/instscreen/#s=room1&t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        assert_eq!(
            parse_link("https://x.github.io/instscreen/#s=room1&t=tok&n=Ana").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
        assert_eq!(
            parse_link(" http://192.168.0.5:8787/#t=abc ").unwrap(),
            Link::Lan {
                addr: "192.168.0.5:8787".into(),
                token: "abc".into()
            }
        );
        assert!(parse_link("https://example.com").is_err());
        assert!(parse_link("https://x/#s=r&t=").is_err());
        assert!(parse_link("javascript:alert(1)#s=r&t=k").is_err());
        assert!(parse_link("ftp://x/#s=r&t=k").is_err());
        assert!(parse_link("instscreen://#s=&t=k").is_err());
        assert!(parse_link("https://x/#s=&t=k").is_err());
        assert!(parse_link("http://192.168.0.5:8787\r\n/#t=abc").is_err());
    }

    #[test]
    fn links_reject_incomplete_forms() {
        // Generic incompleteness, independent of the invite shape: a missing token
        // (distinct from the empty `t=` already covered in `links`), a token-only
        // paste with no room/addr, an empty LAN addr, and interior whitespace
        // (leading/trailing whitespace is trimmed, see `links`).
        assert!(parse_link("instscreen://#s=room1").is_err());
        assert!(parse_link("http://192.168.0.5:8787/#").is_err());
        assert!(parse_link("#t=abc").is_err());
        assert!(parse_link("192.168.0.5:8787/#t=abc").is_err());
        assert!(parse_link("http:///#t=abc").is_err());
        assert!(parse_link("instscreen://#s=room1&t=to ken").is_err());
    }

    #[test]
    fn canonical_sala_link_parses_id_and_token_intact() {
        assert_eq!(
            parse_link("instscreen://sala/room1#t=tok").unwrap(),
            Link::Internet {
                room: "room1".into(),
                token: "tok".into()
            }
        );
    }

    #[test]
    fn canonical_sala_link_rejects_missing_duplicated_or_ambiguous_fields() {
        // Absent ID or token in the canonical form.
        assert!(parse_link("instscreen://sala/#t=tok").is_err());
        assert!(parse_link("instscreen://sala/room1#").is_err());
        assert!(parse_link("instscreen://sala/room1#t=").is_err());
        // Duplicated token field is ambiguous, never first-wins.
        assert!(parse_link("instscreen://sala/room1#t=tok&t=tok2").is_err());
        // Room named twice: path segment and legacy fragment field.
        assert!(parse_link("instscreen://sala/room1#s=room2&t=tok").is_err());
        // Extra path segment makes the ID ambiguous.
        assert!(parse_link("instscreen://sala/room1/extra#t=tok").is_err());
    }

    #[test]
    fn detects_ipv6_candidates_accurately() {
        let ipv4_only = "v=0\r\n\
            a=candidate:1 1 udp 2122260223 192.168.0.28 50000 typ host\r\n\
            a=candidate:2 1 udp 1686052607 177.192.7.129 4500 typ srflx raddr 0.0.0.0 rport 0\r\n";
        assert!(!sdp_has_ipv6(ipv4_only));

        let with_v6 = "v=0\r\n\
            a=candidate:1 1 udp 2122260223 192.168.0.28 50000 typ host\r\n\
            a=candidate:2 1 udp 2130706431 2804:14d:5c40:4bc4::11a8 50001 typ host\r\n";
        assert!(sdp_has_ipv6(with_v6));
        assert!(!sdp_has_ipv6(""));
    }

    #[test]
    fn ice_error_distinguishes_ipv6_sides() {
        let link = Link::Internet {
            room: "r".into(),
            token: "t".into(),
        };
        let msg = |local_v6, remote_v6| match end_phase(
            End::Ice {
                local_v6,
                remote_v6,
            },
            &link,
        ) {
            Phase::Ended { text, .. } => text,
            other => panic!("unexpected phase: {other:?}"),
        };
        assert!(msg(true, true).contains("IPv6 nos dois lados"));
        assert!(msg(false, true).contains("Seu PC/roteador está sem IPv6"));
        assert!(msg(true, false).contains("Quem transmite está sem IPv6"));
        assert!(msg(false, false).contains("Nenhum dos dois lados tem IPv6"));
    }
}
