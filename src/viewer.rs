//! Native viewer: watches a share inside the app from an invite link.
//! Signaling is the native offer/answer flow (we send the offer, the host answers), so the host
//! needs no change: to it, the app is just one more viewer.

use anyhow::{Context, Result, anyhow};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use str0m::change::SdpAnswer;
use str0m::channel::ChannelId;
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

/// Gathering route for the offer this link generates: a LAN HTTP link is
/// same-network (host candidates only, no STUN wait); an Internet link goes
/// through the MQTT brokers and may cross networks, so it keeps reflexive
/// gathering (`crate::rtc::OfferRoute`).
fn offer_route(link: &Link) -> crate::rtc::OfferRoute {
    match link {
        Link::Lan { .. } => crate::rtc::OfferRoute::LanHttp,
        Link::Internet { .. } => crate::rtc::OfferRoute::Mqtt,
    }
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
    /// Watch start -> first frame delivered to the slot (2.3 measurement).
    pub entry_latency: Option<Duration>,
    /// Post-video drop -> next frame delivered (2.3 measurement).
    pub resume_latency: Option<Duration>,
    /// Effective decoder backend label (`DecBackend::display_name`); empty until the
    /// decode loop creates its decoder. Software labels stay software (2.2).
    pub decoder_backend: String,
    /// True only when an accelerated backend has demonstrably delivered a picture.
    pub decoder_accelerated: bool,
    /// Recent transfer costs (2.2 accounting, 2.3 measures p95 properly): download/
    /// mapping, CPU plane copy and their total, at full `Duration` resolution.
    /// Read `decode_download_p95` together with `decode_download_origin`: DXVA
    /// times a real GPU->RAM staging copy, VA-API times an appsink RAM map after
    /// the pipeline's internal (unmeasured) GPU->RAM download, and software
    /// times no download at all — there the zero is an unavailable placeholder,
    /// not proof of a free transfer.
    pub decode_download_origin: crate::media::decoder::DownloadOrigin,
    pub decode_download_p95: Duration,
    pub decode_copy_p95: Duration,
    pub decode_transfer_p95: Duration,
    /// Recent valid decode-cost samples (1.4), separate from the transfer
    /// costs above: `decode_origin` labels the engine segment that was
    /// timed (see `DecodeCostOrigin` — e.g. VA-API times push-to-output,
    /// not pure hardware decode), and `Unavailable` with a zero p95 means
    /// no valid sample was retained, never a free decode.
    pub decode_origin: crate::media::decoder::DecodeCostOrigin,
    pub decode_p95: Duration,
    pub decode_samples: usize,
    pub decode_latest: Option<Duration>,
    /// Sustained decode pressure right now (>14 ms/quadro por 2 s, só
    /// limpa após 10 s <11 ms): while true the host is asked — over the
    /// control channel, this peer only — to send the low layer.
    pub decode_pressure: bool,
    /// Process CPU % over the last sampling second (whole-process, one core = 100%).
    pub cpu_pct: f64,
    /// Decoder accounting counters behind the backend label above (2.2 report seam).
    pub decoder_attempted: String,
    pub decoder_frames: u64,
    pub decoder_accelerated_frames: u64,
    pub decoder_software_frames: u64,
    pub decoder_fallbacks: u32,
    pub decoder_samples: usize,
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
    tracker: Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    internet: bool,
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
        let internet = matches!(link, Link::Internet { .. });
        let tracker = Arc::new(Mutex::new(crate::stats::FrameLatencyTracker::new()));
        tracker.lock().unwrap().started(Instant::now());
        let mut w = Self {
            phase: Arc::new(Mutex::new(Phase::Connecting("Preparando conexão…".into()))),
            frame: Arc::default(),
            stats: Arc::default(),
            volume: Arc::new(AtomicU32::new(volume.to_bits())),
            presence_state: Arc::new(Mutex::new(None)),
            tracker: tracker.clone(),
            internet,
            stop: Arc::default(),
            thread: None,
        };
        let ctx = Ctx {
            phase: w.phase.clone(),
            frame: w.frame.clone(),
            stats: w.stats.clone(),
            volume: w.volume.clone(),
            presence_state: w.presence_state.clone(),
            tracker,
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

    pub fn is_internet(&self) -> bool {
        self.internet
    }

    /// True once a decoded frame has reached the slot (first-image stamped).
    pub fn has_delivered_frame(&self) -> bool {
        self.tracker.lock().unwrap().has_delivered()
    }

    // Latest presence classification recorded by the watch loop; the Internet
    // retry step consumes the per-attempt decision returned by `session`.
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
    tracker: Arc<Mutex<crate::stats::FrameLatencyTracker>>,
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
    /// Signaling was cut short because an authenticated Live hint became
    /// current mid-request (`relay::LiveHintRetry`): retry promptly, once
    /// per new clue, instead of the fixed wait / reconnect backoff. Only
    /// the Internet presence path produces it; never a terminal end state.
    LiveHint,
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
    /// A Live hint newly current during the aborted attempt: start the
    /// next attempt at once (no pause, no backoff increment). The gate
    /// only prompts on a genuinely new clue, so this cannot storm.
    PromptRetry,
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

/// Internet fixed-room policy: wait indefinitely until a first frame is
/// delivered, then reconnect without a retry cap. The bool in `res` is
/// "a frame was delivered to the slot this attempt", not ICE-connected;
/// retained/attempt hints never confirm on their own, so `_decision` does
/// not change the outcome. Refusal is terminal, cancellation stops.
pub(crate) fn step_watch_internet_retry(
    res: std::result::Result<(), (End, bool)>,
    _decision: crate::relay::RoomDecision,
    ever_delivered: &mut bool,
    retries: &mut u64,
) -> RetryStep {
    match res {
        Ok(()) | Err((End::Stopped, _)) => return RetryStep::Stop,
        Err((End::Wait(msg), delivered)) => {
            if delivered {
                *ever_delivered = true;
                *retries = 0;
            }
            return RetryStep::Wait(msg);
        }
        Err((End::Refused(msg), _)) => return RetryStep::End(End::Refused(msg)),
        // Prompt retry neither consumes nor resets the backoff counter:
        // the next ordinary failure resumes the normal cadence from here.
        Err((End::LiveHint, _)) => return RetryStep::PromptRetry,
        Err((_, delivered)) => {
            if delivered {
                *ever_delivered = true;
                *retries = 0;
            }
        }
    }
    if *ever_delivered {
        *retries = retries.saturating_add(1);
        return RetryStep::Retry(*retries);
    }
    RetryStep::Wait("Aguardando quem transmite…".into())
}

/// Saturating reconnect backoff: retry 0 counts as the 1st (2s, doubling to 30s).
pub(crate) fn internet_reconnect_delay(retries: u64) -> Duration {
    let exp = retries.saturating_sub(1).min(4);
    Duration::from_secs((2u64 << exp).min(30))
}

/// One pending pressure signal outbound: a monotonic per-session
/// sequence number plus its wire text, handed to the network thread
/// only when the channel is open. Regenerating `pending()` before a
/// successful `mark_sent` yields the same sequence (a failed/full
/// write retries the identical message), and marking an already-
/// superseded output is a no-op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PressureOut {
    pub(crate) seq: u64,
    pub(crate) active: bool,
    pub(crate) text: String,
}

/// Decode-pressure signal state shared between the decode thread
/// (producer: offers tracker edges) and the network thread (consumer:
/// sends each edge once over the control channel). `desired` is the
/// last tracker state offered this session, `sent` the last one the
/// channel accepted; an edge offered while the channel is still
/// opening is retained and sent on `ChannelOpen`. Repeated offers of
/// the same state are idempotent (nothing new becomes pending).
#[derive(Debug)]
pub(crate) struct PressureSink {
    session: String,
    desired: Option<bool>,
    sent: Option<bool>,
    next_seq: u64,
}

impl PressureSink {
    pub(crate) fn new(session: String) -> Self {
        Self {
            session,
            desired: None,
            sent: None,
            next_seq: 1,
        }
    }

    pub(crate) fn offer(&mut self, active: bool) {
        self.desired = Some(active);
    }

    pub(crate) fn pending(&self) -> Option<PressureOut> {
        let active = self.desired?;
        if self.sent == Some(active) {
            return None;
        }
        Some(PressureOut {
            seq: self.next_seq,
            active,
            text: crate::rtc::format_decode_pressure(&self.session, self.next_seq, active),
        })
    }

    pub(crate) fn mark_sent(&mut self, out: &PressureOut) {
        if out.seq == self.next_seq {
            self.sent = Some(out.active);
            self.next_seq = self.next_seq.saturating_add(1);
        }
    }
}

/// The session's pressure channel: its id in the offer the viewer made
/// plus the sink the decode thread offers tracker edges into. Created
/// fresh per `run` session (new channel id binding, new session token,
/// empty sink), so signals can never leak across sessions or peers.
/// The local preview path (`decode_loop`) has no link at all.
pub(crate) struct PressureLink {
    cid: ChannelId,
    sink: Arc<Mutex<PressureSink>>,
}

/// Delivers a decoded frame to the slot: stamps the latency tracker and marks
/// Live — except over a terminal Ended phase, which a late frame from the
/// decode thread must never overwrite.
pub(crate) fn note_frame_delivered(
    frame: &Arc<Mutex<Option<Nv12>>>,
    phase: &Arc<Mutex<Phase>>,
    tracker: &Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    decoded: Nv12,
    now: Instant,
) {
    *frame.lock().unwrap() = Some(decoded);
    tracker.lock().unwrap().frame_delivered(now);
    let mut phase = phase.lock().unwrap();
    if !matches!(*phase, Phase::Ended { .. }) {
        *phase = Phase::Live;
    }
}

fn watch_loop(ctx: &Ctx, link: &Link, name: &str, brokers: &[String]) {
    // LAN: a network blip reconnects a few times before the end screen (CP6).
    // Internet: waiting/reconnecting is unbounded (see step_watch_internet_retry).
    let mut retries = 0u64;
    let mut ever_live = false;
    let mut ever_delivered = false;
    let mut retries_internet = 0u64;
    // One gate per watch: every session begins a fresh attempt on it and
    // feeds it from all brokers plus flowing media, across retries.
    let presence_gate = match link {
        Link::Internet { .. } => Some(Arc::new(Mutex::new(crate::relay::PresenceGate::new()))),
        Link::Lan { .. } => None,
    };
    loop {
        let (res, decision) = session(ctx, link, name, brokers, presence_gate.clone());
        if let Some(d) = decision {
            *ctx.presence_state.lock().unwrap() = Some(d);
        }
        if matches!(link, Link::Internet { .. }) {
            let step = step_watch_internet_retry(
                res,
                decision.unwrap_or(crate::relay::RoomDecision::Waiting),
                &mut ever_delivered,
                &mut retries_internet,
            );
            match step {
                RetryStep::Stop => return,
                RetryStep::Wait(msg) => {
                    ctx.set(Phase::Connecting(msg));
                    // Pre-video waits probe on the fixed cadence. An authenticated
                    // wait answered after video (owner online, port holding) keeps
                    // its message but joins the growing post-video backoff instead
                    // of polling every 3 s forever; the tracker keeps the first drop.
                    let delay = if ever_delivered {
                        retries_internet = retries_internet.saturating_add(1);
                        ctx.tracker.lock().unwrap().disconnected(Instant::now());
                        internet_reconnect_delay(retries_internet)
                    } else {
                        Duration::from_secs(3)
                    };
                    if !pause(ctx, delay) {
                        return;
                    }
                }
                RetryStep::End(end) => return ctx.set(end_phase(end, link)),
                RetryStep::PromptRetry => {
                    // New Live clue mid-request: the next attempt starts now,
                    // not after the fixed 3 s wait nor the post-video backoff
                    // (up to 30 s). Cancellation still wins over the prompt.
                    if ever_delivered {
                        ctx.tracker.lock().unwrap().disconnected(Instant::now());
                    }
                    if ctx.stop.load(Relaxed) {
                        return;
                    }
                    ctx.set(Phase::Connecting("Aguardando quem transmite…".into()));
                }
                RetryStep::Retry(n) => {
                    let delay = internet_reconnect_delay(n);
                    ctx.tracker.lock().unwrap().disconnected(Instant::now());
                    ctx.set(Phase::Connecting(format!(
                        "Conexão caiu. Reconectando em {}s…",
                        delay.as_secs()
                    )));
                    if !pause(ctx, delay) {
                        return;
                    }
                }
            }
            continue;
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
            // Unreachable on LAN (no presence gate); keep the fixed cadence
            // defensively rather than ever spinning without a pause.
            RetryStep::PromptRetry => {
                ctx.set(Phase::Connecting("Aguardando quem transmite…".into()));
                if !pause(ctx, Duration::from_secs(3)) {
                    return;
                }
            }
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
        // Unreachable on the Internet path (PromptRetry intercepts it);
        // defensive wording only, should it ever reach a terminal screen.
        End::LiveHint => ("Não deu para entrar".into(), "Aguardando quem transmite…".into()),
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

/// Why signaling failed across all brokers, kept typed so the motive is not
/// lost between `signal`, `session_inner` and `watch_loop`: a Live hint that
/// became current mid-request must outrank the sibling cancellations it
/// caused, while any other failure keeps the first broker's error.
#[derive(Debug)]
pub(crate) enum SignalFailure {
    LiveHintRetry,
    Other(anyhow::Error),
}

/// Drains per-broker results in arrival order. The first authenticated
/// response wins. After a Live-hint abort the wait is bounded independently
/// of a sibling still connecting: `on_live_hint` fires at once (cancelling
/// the siblings, the same flag the user's stop feeds), then only results
/// already available are drained with `try_recv` — an authenticated response
/// already queued still wins over the hint, but a sibling whose Sender has
/// not sent yet (still in DNS/TCP/TLS `open`, before it can observe the
/// cancellation) never blocks the return. With no response the live-hint
/// abort outranks every other error; with no hint at all the historic
/// behaviour is kept: drain until every broker reported, and the first
/// error wins over later cancellations. An empty fan-out (no broker
/// configured) reports the historic message.
fn collect_signal_results(
    results: Receiver<anyhow::Result<serde_json::Value>>,
    on_live_hint: impl Fn(),
) -> std::result::Result<serde_json::Value, SignalFailure> {
    let mut first_err: Option<anyhow::Error> = None;
    loop {
        let r = match results.recv() {
            Ok(r) => r,
            // Every broker thread has reported (or none was configured).
            Err(_) => break,
        };
        match r {
            Ok(v) => return Ok(v),
            Err(e) if crate::relay::is_live_hint_retry(&e) => {
                on_live_hint();
                // Bounded wait after the hint: prioritize an authenticated
                // response already queued, without blocking on a slow
                // sibling Sender. `Empty` (still connecting) and
                // `Disconnected` both end the drain here.
                loop {
                    match results.try_recv() {
                        Ok(Ok(v)) => return Ok(v),
                        Ok(Err(e)) if crate::relay::is_live_hint_retry(&e) => {
                            on_live_hint();
                        }
                        Ok(Err(_)) => {}
                        Err(_) => break,
                    }
                }
                return Err(SignalFailure::LiveHintRetry);
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    Err(SignalFailure::Other(first_err.unwrap_or_else(|| {
        anyhow!("nenhum servidor de sinalização configurado")
    })))
}

/// Sends the offer body, returns the host's `res` JSON ({answer} or {error})
/// plus the presence gate for Internet links (`None` on LAN, which is
/// untouched). The gate is begun with this attempt's fresh viewer id and fed
/// by every broker thread; `session`/`run` keep feeding it with real media.
/// A mid-request Live hint aborts every broker at once and returns the typed
/// `relay::LiveHintRetry` error for the prompt-retry policy upstream.
pub(crate) fn signal(
    link: &Link,
    body: serde_json::Value,
    brokers: &[String],
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
    stop: &Arc<AtomicBool>,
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
            // Forward the viewer's own stop into the shared broker cancel:
            // closing the watch aborts signaling, not just the winner's losers.
            {
                let (fwd_cancel, fwd_stop) = (cancel.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !fwd_cancel.load(Relaxed) {
                        if fwd_stop.load(Relaxed) {
                            fwd_cancel.store(true, Relaxed);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                });
            }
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
            let hint_cancel = cancel.clone();
            let collected = collect_signal_results(rx, move || {
                hint_cancel.store(true, Relaxed);
            });
            cancel.store(true, Relaxed);
            match collected {
                Ok(v) => Ok((v["res"].clone(), Some(gate))),
                Err(SignalFailure::LiveHintRetry) => Err(crate::relay::live_hint_retry_error()),
                Err(SignalFailure::Other(e)) => Err(e),
            }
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

/// One connection attempt (Err carries why + "was live": ICE-connected on LAN,
/// a frame delivered to the slot on Internet) plus the presence classification
/// it produced (`None` on LAN), computed from the shared gate after signaling/media.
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

/// Production viewer config: H.264 High 4.2 (both constraint patterns)
/// with Opus audio and tight reordering for low latency. BWE/pacing are
/// sender-side on the host (`rtc::host_rtc_config`); this receiver side
/// carries its half of TWCC/NACK/RTX by negotiation: the str0m defaults
/// offer `transport-cc`/`nack` rtcp-fb and RTX `apt=` resend payloads
/// for video, and the receiver answers with TWCC arrival feedback and
/// NACK resend requests automatically once negotiated. Pinned together
/// with the host answer by `rtc`'s production-negotiation test.
pub(crate) fn viewer_rtc_config() -> RtcConfig {
    let mut rtc_cfg = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        // A lost audio packet held everything back for 15 packets (~300 ms): Opus PLC covers the gap.
        .set_reordering_size_audio(2)
        .set_reordering_timeout_audio(Some(Duration::from_millis(40)))
        // Tighter video reordering (default 30 packets can stall low-latency streams on a single drop).
        .set_reordering_size_video(8)
        .set_stats_interval(Some(Duration::from_secs(1)));
    // Offer the High 4.2 the host encoders emit (its answer keeps 64002a).
    crate::rtc::add_h264_high_4_2(&mut rtc_cfg);
    rtc_cfg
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
    let mut rtc = viewer_rtc_config().build(Instant::now());
    let sockets = crate::rtc::gather_candidates(&mut rtc, offer_route(link)).map_err(sig)?;
    let local_v6 = sockets
        .iter()
        .any(|s| s.local_addr().is_ok_and(|a| a.is_ipv6()));
    let mut api = rtc.sdp_api();
    let vmid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let amid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    // Optional control channel (1.4): viewer -> host decode-pressure
    // signals for this peer only. A host that never opens it (pre-1.4
    // builds ignore the application section) changes nothing about the
    // media negotiation or the watch.
    let pressure_link = PressureLink {
        cid: api.add_channel(crate::rtc::DECODE_PRESSURE_CHANNEL_LABEL.into()),
        sink: Arc::new(Mutex::new(PressureSink::new(
            crate::relay::new_viewer_id().0,
        ))),
    };
    let (offer, pending) = api.apply().ok_or_else(|| sig(anyhow!("oferta vazia")))?;
    ctx.set(Phase::Connecting("Falando com quem transmite…".into()));
    let token = match link {
        Link::Lan { token, .. } | Link::Internet { token, .. } => token,
    };
    let body = serde_json::json!({ "sdp": offer, "name": name, "t": token });
    let (res, gate) = match signal(link, body, brokers, gate, &ctx.stop) {
        Ok(v) => v,
        Err(e) => {
            // Cancellation outranks the prompt: closing the watch while a
            // Live hint lands must stop, not retry. The typed hint motive
            // otherwise survives as End::LiveHint for the prompt policy.
            return Err(if ctx.stop.load(Relaxed) {
                (End::Stopped, false)
            } else if crate::relay::is_live_hint_retry(&e) {
                (End::LiveHint, false)
            } else {
                sig(e)
            });
        }
    };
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
    run(
        ctx,
        rtc,
        sockets,
        vmid,
        amid,
        local_v6,
        remote_v6,
        matches!(link, Link::Internet { .. }),
        gate,
        pressure_link,
    )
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
    // Internet: Live and the returned bool come from a delivered frame, not ICE.
    internet: bool,
    gate: Option<Arc<Mutex<crate::relay::PresenceGate>>>,
    pressure_link: PressureLink,
) -> std::result::Result<(), (End, bool)> {
    let sockets: Vec<Arc<UdpSocket>> = sockets.into_iter().map(Arc::new).collect();
    let sock_map: Vec<(SocketAddr, Arc<UdpSocket>)> = sockets
        .iter()
        .filter_map(|s| s.local_addr().ok().map(|a| (a, s.clone())))
        .collect();
    let (tx, rx) = channel::<(crate::rtc::PacketBuf, SocketAddr, SocketAddr)>();
    crate::rtc::spawn_udp_readers(&sockets, move |d, s, t| tx.send((d, s, t)).is_ok())
        .map_err(|e| (End::Signal(format!("{e:#}")), false))?;

    // Decode off the network thread; a full channel drops the AU and asks for a keyframe.
    // Capacity matches the timed buffer's item bound (see VIDEO_CHANNEL_CAPACITY).
    let need_kf = Arc::new(AtomicBool::new(false));
    // (access unit, media-timeline ms): the decode thread spaces releases by
    // the media clock, not by arrival (see TimedBuffer).
    let (vtx, vrx) = sync_channel::<(Arc<[u8]>, Option<i64>)>(VIDEO_CHANNEL_CAPACITY);
    // Set by the decode thread when a frame reaches the slot this attempt;
    // reads back after the join below, so queued frames drained during the
    // join still count as delivered here.
    let frame_delivered_flag = Arc::new(AtomicBool::new(false));
    // Last frame handed to the slot this attempt (stall watchdog below).
    let last_frame_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let mut pressure_open = false;
    let decoder = {
        let (
            frame,
            phase,
            stats,
            stats2,
            tracker,
            stop,
            repaint,
            need_kf,
            flag,
            last_frame,
            pressure_sink,
        ) = (
            ctx.frame.clone(),
            ctx.phase.clone(),
            ctx.stats.clone(),
            ctx.stats.clone(),
            ctx.tracker.clone(),
            ctx.stop.clone(),
            ctx.repaint.clone(),
            need_kf.clone(),
            frame_delivered_flag.clone(),
            last_frame_at.clone(),
            pressure_link.sink.clone(),
        );
        std::thread::Builder::new()
            .name("instscreen-decode".into())
            .spawn(move || {
                decode_loop_inner(
                    vrx,
                    stats,
                    repaint,
                    need_kf,
                    VIEWER_BUFFER_DELAY,
                    Some(pressure_sink),
                    move |f| {
                        // A late queued frame after Cancel must not resurrect the
                        // watch: no slot write, no tracker stamp, no Live.
                        if stop.load(Relaxed) {
                            return;
                        }
                        let now = Instant::now();
                        if internet {
                            note_frame_delivered(&frame, &phase, &tracker, f, now);
                            flag.store(true, Relaxed);
                        } else {
                            *frame.lock().unwrap() = Some(f);
                            tracker.lock().unwrap().frame_delivered(now);
                        }
                        let (entry, resume) = {
                            let t = tracker.lock().unwrap();
                            (t.entry_latency(), t.resume_latency())
                        };
                        {
                            let mut st = stats2.lock().unwrap();
                            st.entry_latency = entry;
                            st.resume_latency = resume;
                        }
                        *last_frame.lock().unwrap() = Some(now);
                    },
                )
            })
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
    let mut connected_at: Option<Instant> = None;
    let mut disconnected_at: Option<Instant> = None;
    let mut decoder_dead = false;
    let mut last_kf = Instant::now() - Duration::from_secs(10);
    let mut bytes = 0u64;
    let mut media_cursor = MediaCursor::default();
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
                        if !connected {
                            connected_at = Some(Instant::now());
                        }
                        connected = true;
                        disconnected_at = None;
                        // LAN goes Live on ICE; Internet only on a delivered frame.
                        if !internet {
                            ctx.set(Phase::Live);
                        }
                    }
                    Event::MediaData(d) if d.mid == vmid => {
                        note_gate_media(&gate, &mut last_gate_media);
                        bytes += d.data.len() as u64;
                        if !d.contiguous && !decoder_dead {
                            need_kf.store(true, Relaxed);
                        }
                        if !decoder_dead {
                            let media_ms = media_cursor.stamp(d.time.numer(), d.time.denom());
                            match vtx.try_send((d.data, Some(media_ms))) {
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
                    Event::ChannelOpen(id, label)
                        if id == pressure_link.cid
                            && label == crate::rtc::DECODE_PRESSURE_CHANNEL_LABEL =>
                    {
                        pressure_open = true;
                    }
                    Event::ChannelClose(id) if id == pressure_link.cid => {
                        pressure_open = false;
                    }
                    _ => {}
                },
            }
        };
        // Decode-pressure signaling (1.4): send the decode thread's latest
        // tracker edge once the control channel is open. The sink lock is
        // only held to snapshot/mark the tiny message, never across the
        // channel write; a refused write leaves the same message pending
        // for the next pass. No channel (unsupported host) means the
        // watch proceeds exactly as before, ungated.
        if pressure_open {
            let out = pressure_link.sink.lock().unwrap().pending();
            if let Some(out) = out {
                let accepted = match rtc.channel(pressure_link.cid) {
                    Some(mut ch) => ch.write(false, out.text.as_bytes()).unwrap_or(false),
                    None => false,
                };
                if accepted {
                    pressure_link.sink.lock().unwrap().mark_sent(&out);
                }
            }
        }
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
        // Stall watchdog (Internet only; LAN keeps its legacy path): ICE can stay
        // connected while no frame reaches the slot — host frozen sending, or the
        // decode thread dead (decoder_dead stops the handoff). A static screen
        // resends every 200 ms, so 10 s without a delivered frame is a drop even
        // though ICE never disconnected; ending the session respawns the decoder
        // and re-enters the wait/retry policy, which stamps resume on delivery.
        if internet && connected {
            let idle_since = (*last_frame_at.lock().unwrap()).or(connected_at);
            if idle_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(10)) {
                break Err((End::Dropped, connected));
            }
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
    match result {
        Ok(()) => Ok(()),
        Err((e, _)) => Err((
            e,
            if internet {
                frame_delivered_flag.load(Relaxed)
            } else {
                connected
            },
        )),
    }
}

/// Native-viewer jitter buffer: hold encoded access units back by this much
/// before decoding, absorbing normal arrival variation. Encoded (not decoded)
/// frames are held, so the memory bound stays small; depth and bytes are
/// both capped, and the local preview path passes a zero delay instead.
pub(crate) const VIEWER_BUFFER_DELAY: Duration = Duration::from_millis(40);
const VIEWER_BUFFER_MAX_AUS: usize = 8;
/// Capacity of the bounded channel between the network thread and the decode
/// thread. It must be at least [`VIEWER_BUFFER_MAX_AUS`]: the reordering
/// release in str0m can hand several access units to `poll_output` in one
/// cycle (e.g. a NACKed packet arriving), and while the decoder is busy with
/// one AU (an IDR can take many frame times) nothing drains the channel — a
/// smaller capacity would drop AUs before the timed buffer ever sees them.
const VIDEO_CHANNEL_CAPACITY: usize = VIEWER_BUFFER_MAX_AUS;
const VIEWER_BUFFER_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Unwraps the RTP timeline of an incoming video feed into a monotonic
/// millisecond cursor. RTP timestamps are 32-bit and wrap every ~13 h at
/// 90 kHz; only deltas between consecutive access units matter here, so the
/// wrap is handled modulo 2^32 ticks. Deltas accumulate in ticks and convert
/// to milliseconds once per stamp: truncating each 60 fps interval on its own
/// (1500/90000 -> 16 ms) would lose ~0.67 ms per frame (~40 ms/s of drift).
#[derive(Default)]
struct MediaCursor {
    prev_ticks: Option<u64>,
    cursor_ticks: i64,
    denom: u32,
}

impl MediaCursor {
    fn stamp(&mut self, numer: u64, denom: u32) -> i64 {
        let ticks = numer & 0xffff_ffff;
        let Some(prev) = self.prev_ticks else {
            self.prev_ticks = Some(ticks);
            self.denom = denom.max(1);
            return 0;
        };
        self.prev_ticks = Some(ticks);
        let mut delta = (ticks.wrapping_sub(prev) & 0xffff_ffff) as i64;
        if delta >= 1 << 31 {
            delta -= 1 << 32;
        }
        self.cursor_ticks += delta;
        (self.cursor_ticks * 1_000) / i64::from(self.denom)
    }
}

/// FIFO of encoded access units released on the media timeline, not on
/// arrival: the first AU of a burst anchors the schedule at `arrival +
/// delay`, and each later AU is due at `anchor + (media - anchor_media)`,
/// so access units that arrive together (or jittered) still come out spaced
/// as recorded -- shifting every arrival by the same delay would keep the
/// jitter intact. Release times are clamped non-decreasing in queue order
/// (a late AU never overtakes the spacing of the ones ahead). The anchor
/// survives a drained queue, so an AU delayed by the network releases at its
/// media due time instead of waiting out a fresh cushion; only a media jump
/// far ahead of the receiver clock re-anchors. The cushion is also
/// drift-bounded (see `push`): when media elapsed since the anchor outruns
/// wall elapsed past the delay with the queue near the cap, the anchor
/// resets at the current AU instead of letting a faster sender clock grow
/// the queue to the cap and start rejecting fresh AUs.
/// Without a media time (local preview) the release stays
/// `arrival + delay`. Only the front release time needs checking.
struct TimedBuffer<T> {
    queue: std::collections::VecDeque<(Instant, usize, Option<i64>, T)>,
    buffered_bytes: usize,
    max_aus: usize,
    max_bytes: usize,
    delay: Duration,
    /// `(media_ms, due, arrival)` of the AU that anchored the schedule; the
    /// arrival stamps the wall-clock baseline for the drift check in `push`.
    anchor: Option<(i64, Instant, Instant)>,
    last_due: Option<Instant>,
}

impl<T> TimedBuffer<T> {
    fn new(delay: Duration) -> Self {
        Self::with_limits(delay, VIEWER_BUFFER_MAX_AUS, VIEWER_BUFFER_MAX_BYTES)
    }

    fn with_limits(delay: Duration, max_aus: usize, max_bytes: usize) -> Self {
        Self {
            queue: std::collections::VecDeque::new(),
            buffered_bytes: 0,
            max_aus,
            max_bytes,
            delay,
            anchor: None,
            last_due: None,
        }
    }

    /// Queues `item` for release on the media timeline (see the struct doc).
    /// False when the item alone or together with the queued ones would
    /// exceed either bound; the caller drops it and asks for a keyframe, as
    /// with a full channel.
    fn push(&mut self, now: Instant, item: T, size: usize, media_ms: Option<i64>) -> bool {
        if self.queue.len() >= self.max_aus
            || size > self.max_bytes
            || self.buffered_bytes + size > self.max_bytes
        {
            return false;
        }
        fn shift(base_media: i64, base_due: Instant, m: i64, now: Instant) -> Instant {
            let delta = m - base_media;
            let shifted = if delta >= 0 {
                base_due.checked_add(Duration::from_millis(delta as u64))
            } else {
                base_due.checked_sub(Duration::from_millis(delta.unsigned_abs()))
            };
            shifted.unwrap_or(now)
        }
        let mut due = match media_ms {
            Some(m) => {
                if self.queue.is_empty() {
                    // Keep the anchor across a drained queue: an AU delayed by
                    // the network is already due on the media timeline and must
                    // not wait out a fresh cushion. Only a due time far ahead
                    // of the receiver clock (media jump: restart, pause end)
                    // re-anchors with a fresh cushion.
                    match self.anchor {
                        Some((base_media, base_due, _)) => {
                            let cand = shift(base_media, base_due, m, now);
                            if cand > now + self.delay {
                                self.anchor = Some((m, now + self.delay, now));
                                now + self.delay
                            } else {
                                if cand <= now {
                                    // Late AU: release now and reset the
                                    // drift baseline at this AU.
                                    self.anchor = Some((m, cand, now));
                                }
                                cand
                            }
                        }
                        None => {
                            self.anchor = Some((m, now + self.delay, now));
                            now + self.delay
                        }
                    }
                } else {
                    let (base_media, base_due, base_arrival) = match self.anchor {
                        Some(a) => a,
                        None => {
                            self.anchor = Some((m, now + self.delay, now));
                            (m, now + self.delay, now)
                        }
                    };
                    // Clock-drift bound: media elapsed since the anchor minus
                    // wall elapsed since the anchor's arrival is the drift the
                    // sender clock accumulated against this receiver. When it
                    // passes the delay while the queue is already near the cap,
                    // re-anchor at this AU (queued items keep their dues; the
                    // last_due clamp below holds this one to the back of the
                    // queue, and the cushion returns to `delay` as they drain)
                    // instead of growing to the cap and rejecting fresh AUs,
                    // an IDR included. A pure arrival burst also counts up to
                    // its media span, but the reordering bursts the viewer
                    // actually gets (<=5 AUs) never bring the queue near the
                    // cap, so the len condition keeps them spaced as recorded.
                    let media_elapsed = Duration::from_millis((m - base_media).max(0) as u64);
                    let wall_elapsed = now.saturating_duration_since(base_arrival);
                    let drift = media_elapsed.saturating_sub(wall_elapsed);
                    if drift > self.delay && self.queue.len() + 2 >= self.max_aus {
                        self.anchor = Some((m, now + self.delay, now));
                        now + self.delay
                    } else {
                        shift(base_media, base_due, m, now)
                    }
                }
            }
            None => now + self.delay,
        };
        if let Some(last) = self.last_due {
            due = due.max(last);
        }
        self.last_due = Some(due);
        self.queue.push_back((due, size, media_ms, item));
        self.buffered_bytes += size;
        true
    }

    /// The oldest item if its release time has come.
    fn pop_due(&mut self, now: Instant) -> Option<T> {
        if self.queue.front().is_some_and(|(due, _, _, _)| *due <= now) {
            self.pop_oldest()
        } else {
            None
        }
    }

    /// The oldest item regardless of its release time (disconnect flush).
    fn pop_oldest(&mut self) -> Option<T> {
        let (_, size, _, item) = self.queue.pop_front()?;
        self.buffered_bytes -= size;
        Some(item)
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// How long until the front item is due (a long sleep when empty: the
    /// receive wakes us earlier on the next frame or on disconnect).
    fn wait_until_due(&self, now: Instant) -> Duration {
        self.queue
            .front()
            .map(|(due, _, _, _)| due.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(3600))
    }
}

pub fn decode_loop(
    rx: std::sync::mpsc::Receiver<(Arc<[u8]>, Option<i64>)>,
    frame: Arc<Mutex<Option<Nv12>>>,
    stats: Arc<Mutex<WatchStats>>,
    repaint: Repaint,
    need_kf: Arc<AtomicBool>,
) {
    // Local preview: same measuring loop, but no pressure link — a
    // preview has no remote host to signal and never controls anything.
    decode_loop_inner(
        rx,
        stats,
        repaint,
        need_kf,
        Duration::ZERO,
        None,
        move |f| {
            *frame.lock().unwrap() = Some(f);
        },
    );
}

/// 2.2 seam (kept separable from the loop on purpose): copies the decoder's effective
/// backend + bounded transfer snapshot into `WatchStats`. Called once at decoder
/// creation and on the existing one-second tick; no loop structure changes.
fn note_decoder_snapshot(
    stats: &Arc<Mutex<WatchStats>>,
    snap: crate::media::decoder::DecMetricsSnapshot,
    cpu_pct: Option<f64>,
) {
    let mut st = stats.lock().unwrap();
    st.decoder_backend = snap.backend.display_name().to_string();
    st.decoder_accelerated = snap.is_accelerated();
    st.decoder_attempted = snap
        .attempted
        .map(|b| b.display_name().to_string())
        .unwrap_or_default();
    st.decoder_frames = snap.frames;
    st.decoder_accelerated_frames = snap.accelerated_frames;
    st.decoder_software_frames = snap.software_frames;
    st.decoder_fallbacks = snap.fallbacks;
    st.decoder_samples = snap.samples;
    st.decode_download_origin = snap.download_origin;
    st.decode_download_p95 = snap.download_p95;
    st.decode_copy_p95 = snap.copy_p95;
    st.decode_transfer_p95 = snap.transfer_p95;
    st.decode_origin = snap.decode_origin;
    st.decode_p95 = snap.decode_p95;
    st.decode_samples = snap.decode_samples;
    st.decode_latest = snap.decode_latest;
    if let Some(cpu) = cpu_pct {
        st.cpu_pct = cpu;
    }
}

fn decode_loop_inner(
    rx: std::sync::mpsc::Receiver<(Arc<[u8]>, Option<i64>)>,
    stats: Arc<Mutex<WatchStats>>,
    repaint: Repaint,
    need_kf: Arc<AtomicBool>,
    buffer_delay: Duration,
    // `Some` only on the remote-watch path: tracker edges are offered to
    // the network thread for the control channel. `None` (local preview)
    // measures and reports locally, signals nothing.
    pressure: Option<Arc<Mutex<PressureSink>>>,
    mut deliver: impl FnMut(Nv12),
) {
    #[cfg(windows)]
    let _com = crate::audio::ComGuard::init();
    let mut dec = match Decoder::new() {
        Ok(d) => d,
        Err(e) => return eprintln!("[watch] decoder: {e:#}"),
    };
    let mut cpu_meter = crate::stats::CpuMeter::new();
    note_decoder_snapshot(&stats, dec.metrics(), None);
    // Fresh tracker (and fresh stats flag) per call = per session: a new
    // watch session re-earns pressure from zero instead of inheriting
    // the previous session's gate.
    let mut pressure_tracker = crate::stats::DecodePressureTracker::new();
    let mut seen_decode_seq = 0u64;
    stats.lock().unwrap().decode_pressure = false;
    let (mut n, mut mark, mut last_frame) = (0u32, Instant::now(), Instant::now());
    let mut seen_any = false;
    let mut last_size = (0u32, 0u32);
    // Encoded frames pass through the timed buffer first (zero delay on the
    // preview path). Delivery to the slot, repaint and every metric below
    // still happen together, at decode time, exactly as before; on
    // disconnect the buffer flushes in order so queued frames still count
    // as delivered during the join (the deliver closure itself guards
    // cancellation, so a flushed frame cannot resurrect a stopped watch
    // nor clear its last frame).
    let mut buffer = TimedBuffer::new(buffer_delay);
    let mut input_open = true;
    while input_open || !buffer.is_empty() {
        pressure_tracker.tick(Instant::now());
        match rx.recv_timeout(buffer.wait_until_due(Instant::now())) {
            Ok((au, media_ms)) => {
                let size = au.len();
                if !buffer.push(Instant::now(), au, size, media_ms) {
                    need_kf.store(true, Relaxed);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => input_open = false,
        }
        while let Some(au) = if input_open {
            buffer.pop_due(Instant::now())
        } else {
            buffer.pop_oldest()
        } {
            let r = dec.decode(&au, |f| {
                let now = Instant::now();
                let freeze = seen_any
                    && now.saturating_duration_since(last_frame) > Duration::from_millis(250);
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
                deliver(f);
                repaint();
            });
            if r.is_err() {
                need_kf.store(true, Relaxed);
            }
            // Feed the newest valid decode sample, if this call produced
            // one: the sample *value* was measured inside the engine,
            // before `on_frame` (no jitter-buffer wait, slot write,
            // repaint or presentation inside it, and no sample at all
            // when the call delivered no picture or its picture had no
            // isolatable segment); the tracker timestamp is this loop's
            // observation time, which only spaces the sustain windows.
            // A changed `decode_seq` is what marks the sample as new
            // (a fallback clears the retained window without rewinding
            // the sequence, so stale samples are never re-fed).
            if let Some((seq, cost)) = dec.latest_decode_sample()
                && seq != seen_decode_seq
            {
                seen_decode_seq = seq;
                if let Some(active) = pressure_tracker.on_sample(Some(cost), Instant::now()) {
                    stats.lock().unwrap().decode_pressure = active;
                    if let Some(sink) = &pressure {
                        sink.lock().unwrap().offer(active);
                    }
                }
            }
            let elapsed = mark.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let snap = dec.metrics();
                let cpu_pct = cpu_meter.sample();
                stats.lock().unwrap().fps = n as f32 / elapsed.as_secs_f32();
                note_decoder_snapshot(&stats, snap, Some(cpu_pct));
                stats.lock().unwrap().decode_pressure = pressure_tracker.active();
                (n, mark) = (0, Instant::now());
            }
        }
    }
    // Session over: no live pressure to report (the tracker and sink die
    // with this call; a new session starts both fresh).
    stats.lock().unwrap().decode_pressure = false;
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
    fn note_decoder_snapshot_carries_download_origin_to_watch_stats() {
        use crate::media::decoder::{
            DecBackend, DecMetricsTracker, DownloadOrigin, TransferTimings,
        };
        // VA-API seam: `download_p95` is the appsink RAM map, and the origin must
        // reach `WatchStats` beside it so the consumer cannot read it as GPU->RAM.
        let mut t = DecMetricsTracker::new(DecBackend::Vaapi, Some(DecBackend::Vaapi));
        for _ in 0..20 {
            t.note_frame(
                true,
                TransferTimings {
                    download: Duration::from_micros(40),
                    plane_copy: Duration::from_micros(200),
                },
            );
        }
        let stats = Arc::new(Mutex::new(WatchStats::default()));
        note_decoder_snapshot(&stats, t.snapshot(), None);
        {
            let st = stats.lock().unwrap();
            assert_eq!(
                st.decode_download_origin,
                DownloadOrigin::RamMapAfterInternalDownload
            );
            assert_eq!(st.decode_download_p95, Duration::from_micros(40));
            assert_eq!(st.decode_copy_p95, Duration::from_micros(200));
            assert_eq!(st.decode_transfer_p95, Duration::from_micros(240));
        }
        // Fallback: software samples must not inherit the VA-API origin; their
        // zero download is labelled unavailable, not a free transfer.
        t.note_fallback(DecBackend::OpenH264);
        t.note_frame(false, TransferTimings::default());
        note_decoder_snapshot(&stats, t.snapshot(), None);
        let st = stats.lock().unwrap();
        assert_eq!(st.decode_download_origin, DownloadOrigin::Unavailable);
        assert_eq!(st.decode_download_p95, Duration::ZERO);
        assert_eq!(st.decoder_samples, 1);
    }

    #[test]
    fn note_decoder_snapshot_carries_decode_cost_separate_from_transfer() {
        use crate::media::decoder::{
            DecBackend, DecMetricsTracker, DecodeCostOrigin, TransferTimings,
        };
        let mut t = DecMetricsTracker::new(DecBackend::Vaapi, Some(DecBackend::Vaapi));
        for _ in 0..20 {
            t.note_frame(
                true,
                TransferTimings {
                    download: Duration::from_micros(40),
                    plane_copy: Duration::from_micros(200),
                },
            );
            t.note_decode_sample(Duration::from_millis(15));
        }
        let stats = Arc::new(Mutex::new(WatchStats::default()));
        note_decoder_snapshot(&stats, t.snapshot(), None);
        {
            let st = stats.lock().unwrap();
            // Decode separado da transferência: 15 ms de decode não
            // infla download/copy/transfer (40/200/240 µs intactos).
            assert_eq!(st.decode_origin, DecodeCostOrigin::VaPushToOutput);
            assert_eq!(st.decode_p95, Duration::from_millis(15));
            assert_eq!(st.decode_samples, 20);
            assert_eq!(st.decode_latest, Some(Duration::from_millis(15)));
            assert_eq!(st.decode_download_p95, Duration::from_micros(40));
            assert_eq!(st.decode_copy_p95, Duration::from_micros(200));
            assert_eq!(st.decode_transfer_p95, Duration::from_micros(240));
            assert!(!st.decode_pressure);
        }
        // Quadro só com transferência (sem segmento de decode válido)
        // não cria nem move a amostra de decode exposta.
        t.note_frame(
            true,
            TransferTimings {
                download: Duration::from_micros(40),
                plane_copy: Duration::from_micros(200),
            },
        );
        note_decoder_snapshot(&stats, t.snapshot(), None);
        let st = stats.lock().unwrap();
        assert_eq!(st.decode_samples, 20);
        assert_eq!(st.decode_latest, Some(Duration::from_millis(15)));
        assert_eq!(st.decoder_frames, 21);
    }

    #[test]
    fn pressure_sink_is_idempotent_limited_and_sequence_bounded() {
        let mut sink = PressureSink::new("0123456789ab".into());
        assert_eq!(sink.pending(), None, "nada oferecido, nada pendente");
        // Borda oferecida antes do canal abrir fica retida para o envio.
        sink.offer(true);
        let on = sink.pending().expect("borda retida");
        assert_eq!(
            on,
            PressureOut {
                seq: 1,
                active: true,
                text: "idp1 0123456789ab 1 on".into(),
            }
        );
        // Re-gerar antes do envio produz a mesma mensagem (retry seguro).
        assert_eq!(sink.pending(), Some(on.clone()));
        sink.mark_sent(&on);
        assert_eq!(sink.pending(), None);
        // Ofertar o mesmo estado de novo é no-op (idempotente).
        sink.offer(true);
        assert_eq!(sink.pending(), None);
        // Transição contrária vira a próxima mensagem, com seq seguinte.
        sink.offer(false);
        let off = sink.pending().expect("recuperação pendente");
        assert_eq!((off.seq, off.active), (2, false));
        assert_eq!(off.text, "idp1 0123456789ab 2 off");
        // Marcar uma saída já superada (duplicata tardia) não avança nada.
        sink.mark_sent(&on);
        assert_eq!(sink.pending(), Some(off.clone()));
        sink.mark_sent(&off);
        assert_eq!(sink.pending(), None);
        sink.mark_sent(&off);
        assert_eq!(sink.pending(), None, "marcação duplicada é no-op");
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
    fn link_route_selects_lan_http_vs_mqtt_gathering() {
        // The link that generates the offer selects the gathering route: LAN
        // HTTP skips STUN (2.3), MQTT (fixed room or ephemeral invite, any
        // accepted link spelling) keeps reflexive collection. Together with
        // rtc::tests::lan_http_skips_stun_attempt_but_mqtt_collects_reflexive
        // this pins both ends of the LAN path and the untouched MQTT path.
        assert_eq!(
            offer_route(&parse_link(" http://192.168.0.5:8787/#t=abc ").unwrap()),
            crate::rtc::OfferRoute::LanHttp
        );
        for spelling in [
            "instscreen://sala/room1#t=tok",
            "instscreen://#s=room1&t=tok",
            "https://instscreen.com.br/#s=room1&t=tok",
        ] {
            assert_eq!(
                offer_route(&parse_link(spelling).unwrap()),
                crate::rtc::OfferRoute::Mqtt,
                "{spelling}"
            );
        }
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

    // ---- Sala fixa Internet: esperar/recuperar (objetivo 1.4, testes primeiro) ----
    // Nenhum código de produção neste bloco (step_watch_retry e os demais
    // testes ficam intactos). O seam mínimo esperado da implementação, que
    // watch_loop consumirá no lugar de presence_state apenas registrar, é:
    //
    //   pub(crate) fn step_watch_internet_retry(
    //       res: std::result::Result<(), (End, bool)>,
    //       decision: crate::relay::RoomDecision,
    //       ever_delivered: &mut bool,
    //       retries: &mut u64,
    //   ) -> RetryStep;
    //   pub(crate) fn internet_reconnect_delay(retries: u64) -> Duration;
    //   pub(crate) fn note_frame_delivered(
    //       frame: &Arc<Mutex<Option<Nv12>>>,
    //       phase: &Arc<Mutex<Phase>>,
    //       tracker: &Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    //       decoded: Nv12,
    //       now: Instant,
    //   );
    //
    // Semântica fixada: em `res`, o bool desta função é "quadro entregue ao
    // viewer nesta tentativa" (entrega do decode_loop em note_frame_delivered),
    // NÃO o ICE Connected que alimenta step_watch_retry na LAN; session/run
    // precisam evidenciar esse bool para links Internet. Ok/Stopped param
    // (cancelar encerra sem nova tentativa); Refused é terminal; Wait(msg)
    // volta a esperar com a mensagem. Erros restantes: havendo entrega
    // (ever_delivered), Retry(n) sem limite enquanto aberto, qualquer que
    // seja a decisão da vez; sem nenhum quadro entregue, toda falha
    // transitória (Signal/Ice/Dropped) volta Wait com qualquer decisão —
    // Waiting/Attempt (ausência, retido Online/Live) ou Live, inclusive logo
    // após a resposta válida que permitiu conectar: outra tentativa
    // cancelável, retries intacto e métrica de entrada vazia, nunca End.
    // Uma nova entrega zera retries e marca
    // ever_delivered, inclusive no ramo Wait. note_frame_delivered grava o
    // slot, carimba o tracker e marca Phase::Live: status e métrica nascem
    // da entrega ao slot; o ICE Connected de run() não marca mais Live.
    // internet_reconnect_delay é
    // saturating: 2s dobrando até o teto de 30s (retry 0 vale como o 1º).
    // watch_loop na Internet usa este passo, pausa Retry com esse delay (sem
    // "/3"), carimba disconnected() no tracker ao cair após entrega e nunca
    // limpa o slot do último quadro; na LAN, segue só com step_watch_retry.
    // Link::Internet continua sem distinguir sala fixa de efêmera (parser e
    // formatos intactos) e app/watch.rs não ganha teste: pintar o último
    // quadro sob o Connecting exige egui Ui/display, fica para a validação
    // visual da etapa 2.3. Ctx ganha o campo tracker do seam acima; o
    // fixture ctx_1_4 deste bloco o inicializa na implementação (uma linha).

    fn notice_1_4(
        instance: &str,
        revision: u64,
        kind: crate::relay::PresenceKind,
    ) -> crate::relay::PresenceNotice {
        crate::relay::PresenceNotice {
            instance: instance.into(),
            connection: 1,
            revision,
            kind,
            expires_at: 2_000,
        }
    }

    fn frame_1_4(w: u32, h: u32) -> Nv12 {
        Nv12 {
            w,
            h,
            stride: w,
            rows: h,
            data: vec![0; 8],
            pool: None,
        }
    }

    fn ctx_1_4(stopped: bool) -> Ctx {
        Ctx {
            phase: Arc::new(Mutex::new(Phase::Connecting(String::new()))),
            frame: Arc::default(),
            stats: Arc::default(),
            volume: Arc::new(AtomicU32::new(0)),
            presence_state: Arc::new(Mutex::new(None)),
            tracker: Arc::new(Mutex::new(crate::stats::FrameLatencyTracker::new())),
            stop: Arc::new(AtomicBool::new(stopped)),
            repaint: Arc::new(|| {}),
        }
    }

    // Falha transitória sem quadro entregue: sempre outra espera cancelável,
    // sem consumir o contador pós-vídeo nem marcar entrega.
    fn wait_without_frame_1_4(
        res: std::result::Result<(), (End, bool)>,
        decision: crate::relay::RoomDecision,
    ) {
        let mut ever_delivered = false;
        let mut retries = 0u64;
        let step = step_watch_internet_retry(res, decision, &mut ever_delivered, &mut retries);
        assert!(matches!(step, RetryStep::Wait(_)), "{step:?}");
        assert!(!ever_delivered);
        assert_eq!(retries, 0);
    }

    #[allow(clippy::type_complexity)]
    fn slot_and_tracker_1_4(
        t0: Instant,
    ) -> (
        Arc<Mutex<Option<Nv12>>>,
        Arc<Mutex<Phase>>,
        Arc<Mutex<crate::stats::FrameLatencyTracker>>,
    ) {
        let tracker = Arc::new(Mutex::new(crate::stats::FrameLatencyTracker::new()));
        tracker.lock().unwrap().started(t0);
        (
            Arc::default(),
            Arc::new(Mutex::new(Phase::Connecting("conectando".into()))),
            tracker,
        )
    }

    fn deliver_1_4(
        frame: &Arc<Mutex<Option<Nv12>>>,
        phase: &Arc<Mutex<Phase>>,
        tracker: &Arc<Mutex<crate::stats::FrameLatencyTracker>>,
        w: u32,
        h: u32,
        at: Instant,
    ) {
        note_frame_delivered(frame, phase, tracker, frame_1_4(w, h), at);
    }

    fn slot_size_1_4(frame: &Arc<Mutex<Option<Nv12>>>) -> Option<(u32, u32)> {
        frame.lock().unwrap().as_ref().map(|f| (f.w, f.h))
    }

    #[test]
    fn internet_absence_and_retained_hints_wait_without_video_or_end() {
        use crate::relay::{PresenceGate, PresenceKind, RoomDecision};
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        // Convite entrado antes de qualquer transmissão e sem presença:
        // sinalização sem resposta ou queda antes da imagem só renovam a
        // espera, quantas vezes for.
        assert_eq!(gate.decision(1_000), RoomDecision::Waiting);
        for _ in 0..4 {
            wait_without_frame_1_4(
                Err((End::Signal("sem resposta".into()), false)),
                gate.decision(1_000),
            );
        }
        wait_without_frame_1_4(Err((End::Dropped, false)), gate.decision(1_000));
        // App do dono aberto e ocioso: retido Online mantém a espera.
        gate.note_retained(
            "broker-a",
            &notice_1_4("instancia-a", 1, PresenceKind::Online),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Waiting);
        wait_without_frame_1_4(Err((End::Dropped, false)), gate.decision(1_000));
        // Retido Live só orienta a tentativa: não confirma, não produz vídeo
        // e não encerra a espera quando a sinalização não responde.
        gate.note_retained(
            "broker-a",
            &notice_1_4("instancia-a", 2, PresenceKind::Live),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Attempt);
        wait_without_frame_1_4(
            Err((End::Signal("sem resposta".into()), false)),
            gate.decision(1_000),
        );
        wait_without_frame_1_4(Err((End::Dropped, false)), gate.decision(1_000));
    }

    #[test]
    fn internet_only_valid_response_unlocks_connect_attempt() {
        use crate::relay::{PresenceGate, PresenceKind, RoomDecision};
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            "broker-a",
            &notice_1_4("instancia-a", 1, PresenceKind::Live),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Attempt);
        // Resposta autenticada de outra tentativa não confirma esta.
        gate.note_response(
            "broker-a",
            "attempt-antiga",
            &notice_1_4("instancia-a", 2, PresenceKind::Live),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Attempt);
        // Resposta válida da tentativa corrente confirma: a sessão pode
        // conectar (resposta -> accept_answer -> run/ICE).
        gate.note_response(
            "broker-a",
            "attempt-1",
            &notice_1_4("instancia-a", 2, PresenceKind::Live),
            1_000,
        );
        assert_eq!(gate.decision(1_000), RoomDecision::Live);
        // Connect permitido pela resposta válida, mas ainda sem nenhum quadro
        // entregue: falha transitória de ICE, sinalização ou queda programa
        // outra tentativa cancelável (Wait), nunca End — o espectador segue
        // na sala e volta a assistir sozinho quando a imagem chegar.
        for res in [
            Err((
                End::Ice {
                    local_v6: true,
                    remote_v6: false,
                },
                false,
            )),
            Err((End::Signal("sem resposta".into()), false)),
            Err((End::Dropped, false)),
        ] {
            wait_without_frame_1_4(res, RoomDecision::Live);
        }
        // O mesmo erro ICE sem resposta válida também continua em espera.
        wait_without_frame_1_4(
            Err((
                End::Ice {
                    local_v6: true,
                    remote_v6: false,
                },
                false,
            )),
            RoomDecision::Waiting,
        );
    }

    #[test]
    fn internet_first_image_is_first_frame_delivered_not_ice_or_packet() {
        let t0 = Instant::now();
        let (frame, phase, tracker) = slot_and_tracker_1_4(t0);
        // ICE connected / primeiro pacote H.264 passam por run() sem chamar
        // note_frame_delivered: nem slot, nem status Live, nem métrica nascem
        // deles. E a falha transitória de ICE antes da imagem só agenda outra
        // tentativa (Wait, sem consumir retries), nunca encerra a sala.
        wait_without_frame_1_4(
            Err((
                End::Ice {
                    local_v6: false,
                    remote_v6: false,
                },
                false,
            )),
            crate::relay::RoomDecision::Live,
        );
        assert!(matches!(*phase.lock().unwrap(), Phase::Connecting(_)));
        assert!(frame.lock().unwrap().is_none());
        assert_eq!(tracker.lock().unwrap().entry_latency(), None);
        assert!(!tracker.lock().unwrap().has_delivered());
        // A primeira imagem é o primeiro quadro do decode_loop entregue ao
        // slot do viewer: só aí nascem status Live e latência de entrada, e
        // o segundo quadro não move essa latência.
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            640,
            360,
            t0 + Duration::from_millis(1_200),
        );
        assert_eq!(slot_size_1_4(&frame), Some((640, 360)));
        assert_eq!(*phase.lock().unwrap(), Phase::Live);
        assert_eq!(
            tracker.lock().unwrap().entry_latency(),
            Some(Duration::from_millis(1_200))
        );
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            640,
            360,
            t0 + Duration::from_millis(1_250),
        );
        assert_eq!(
            tracker.lock().unwrap().entry_latency(),
            Some(Duration::from_millis(1_200))
        );
    }

    #[test]
    fn internet_drop_after_delivered_frame_keeps_last_and_retries_unbounded() {
        use crate::relay::RoomDecision;
        let t0 = Instant::now();
        let (frame, phase, tracker) = slot_and_tracker_1_4(t0);
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            640,
            360,
            t0 + Duration::from_millis(800),
        );
        let mut ever_delivered = false;
        let mut retries = 0u64;
        assert_eq!(
            step_watch_internet_retry(
                Err((End::Dropped, true)),
                RoomDecision::Live,
                &mut ever_delivered,
                &mut retries,
            ),
            RetryStep::Retry(1)
        );
        assert!(ever_delivered);
        // Dono fora ou tentativa frustrada: a decisão volta a Waiting/Attempt
        // (prova e mídia expiraram), mas o loop segue sozinho, sem teto de
        // tentativas, e o slot continua com o último quadro entregue.
        for n in 2..=12u64 {
            let decision = if n % 2 == 0 {
                RoomDecision::Waiting
            } else {
                RoomDecision::Attempt
            };
            assert_eq!(
                step_watch_internet_retry(
                    Err((End::Signal("sem resposta".into()), false)),
                    decision,
                    &mut ever_delivered,
                    &mut retries,
                ),
                RetryStep::Retry(n)
            );
            assert_eq!(
                slot_size_1_4(&frame),
                Some((640, 360)),
                "último quadro retido durante a reconexão"
            );
        }
        assert_eq!(retries, 12);
    }

    #[test]
    fn internet_new_owner_session_same_invite_resumes_without_user_input() {
        use crate::relay::RoomDecision;
        let t0 = Instant::now();
        let (frame, phase, tracker) = slot_and_tracker_1_4(t0);
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            640,
            360,
            t0 + Duration::from_millis(500),
        );
        let mut ever_delivered = false;
        let mut retries = 0u64;
        assert_eq!(
            step_watch_internet_retry(
                Err((End::Dropped, true)),
                RoomDecision::Live,
                &mut ever_delivered,
                &mut retries,
            ),
            RetryStep::Retry(1)
        );
        tracker
            .lock()
            .unwrap()
            .disconnected(t0 + Duration::from_secs(5));
        // Sessão do dono caiu: nova sinalização sem resposta não encerra.
        assert_eq!(
            step_watch_internet_retry(
                Err((End::Signal("sem resposta".into()), false)),
                RoomDecision::Waiting,
                &mut ever_delivered,
                &mut retries,
            ),
            RetryStep::Retry(2)
        );
        // Nova sessão do dono com o mesmo convite: o loop aberto entrega o
        // próximo quadro sem o usuário reentrar o link. A retomada é medida
        // a partir da queda; a latência de entrada fica a original.
        deliver_1_4(
            &frame,
            &phase,
            &tracker,
            800,
            450,
            t0 + Duration::from_secs(9),
        );
        assert_eq!(slot_size_1_4(&frame), Some((800, 450)));
        {
            let tracker = tracker.lock().unwrap();
            assert_eq!(tracker.entry_latency(), Some(Duration::from_millis(500)));
            assert_eq!(tracker.resume_latency(), Some(Duration::from_secs(4)));
        }
        // Entregar de novo zera o backoff para a próxima queda.
        assert_eq!(
            step_watch_internet_retry(
                Err((End::Dropped, true)),
                RoomDecision::Live,
                &mut ever_delivered,
                &mut retries,
            ),
            RetryStep::Retry(1)
        );
    }

    #[test]
    fn internet_explicit_refusal_is_terminal_and_cancellation_stops() {
        use crate::relay::RoomDecision;
        // Recusa explícita do dono é terminal em qualquer estado.
        for decision in [
            RoomDecision::Waiting,
            RoomDecision::Attempt,
            RoomDecision::Live,
        ] {
            let mut ever_delivered = true;
            let mut retries = 4u64;
            assert_eq!(
                step_watch_internet_retry(
                    Err((End::Refused("recusado pelo dono".into()), true)),
                    decision,
                    &mut ever_delivered,
                    &mut retries,
                ),
                RetryStep::End(End::Refused("recusado pelo dono".into()))
            );
        }
        // Cancelar (Drop/Parar) encerra sem nova tentativa, entregue ou não.
        for (decision, delivered) in [(RoomDecision::Waiting, false), (RoomDecision::Live, true)] {
            let mut ever_delivered = delivered;
            let mut retries = 0u64;
            assert_eq!(
                step_watch_internet_retry(
                    Err((End::Stopped, delivered)),
                    decision,
                    &mut ever_delivered,
                    &mut retries,
                ),
                RetryStep::Stop
            );
            assert_eq!(
                step_watch_internet_retry(Ok(()), decision, &mut ever_delivered, &mut retries,),
                RetryStep::Stop
            );
        }
        // Wait explícito do anfitrião segue esperando, com a mensagem dele;
        // uma entrega nesta tentativa vale para as próximas quedas.
        let mut ever_delivered = false;
        let mut retries = 3u64;
        assert_eq!(
            step_watch_internet_retry(
                Err((End::Wait("aguardando o dono".into()), true)),
                RoomDecision::Waiting,
                &mut ever_delivered,
                &mut retries,
            ),
            RetryStep::Wait("aguardando o dono".into())
        );
        assert!(ever_delivered);
        assert_eq!(retries, 0);
        // O pause que o loop usa entre tentativas não dorme com o viewer
        // fechado: stop já marcado retorna na primeira checagem.
        assert!(!pause(&ctx_1_4(true), Duration::from_secs(3_600)));
        assert!(pause(&ctx_1_4(false), Duration::ZERO));
    }

    #[test]
    fn internet_reconnect_backoff_grows_to_a_cap() {
        assert_eq!(internet_reconnect_delay(0), internet_reconnect_delay(1));
        assert_eq!(internet_reconnect_delay(1), Duration::from_secs(2));
        assert_eq!(internet_reconnect_delay(2), Duration::from_secs(4));
        assert_eq!(internet_reconnect_delay(3), Duration::from_secs(8));
        assert_eq!(internet_reconnect_delay(4), Duration::from_secs(16));
        assert_eq!(internet_reconnect_delay(5), Duration::from_secs(30));
        // Teto saturating: contagem alta não estoura nem passa do limite.
        assert_eq!(internet_reconnect_delay(1_024), Duration::from_secs(30));
        let mut previous = internet_reconnect_delay(1);
        for n in 2..=64u64 {
            let delay = internet_reconnect_delay(n);
            assert!(delay >= previous && delay <= Duration::from_secs(30));
            previous = delay;
        }
    }

    #[test]
    fn live_hint_prompts_immediately_without_consuming_backoff_or_ever_delivered() {
        use crate::relay::RoomDecision;
        // Antes do primeiro vídeo e depois dele, com qualquer contagem de
        // backoff: a pista nova ao vivo retenta já, sem gastar nem zerar
        // o contador e sem mexer no ever_delivered.
        for (delivered, retries0) in [(false, 0u64), (false, 5), (true, 7)] {
            let mut ever_delivered = delivered;
            let mut retries = retries0;
            assert_eq!(
                step_watch_internet_retry(
                    Err((End::LiveHint, false)),
                    RoomDecision::Attempt,
                    &mut ever_delivered,
                    &mut retries,
                ),
                RetryStep::PromptRetry,
                "pista ao vivo durante a request não espera 3s nem o backoff de até 30s"
            );
            assert_eq!(ever_delivered, delivered);
            assert_eq!(retries, retries0, "prompt não consome o backoff");
        }
        // Renovação/timeout seguem na política normal: antes do vídeo,
        // espera fixa; depois dele, o backoff a partir da contagem atual.
        let mut ever_delivered = false;
        let mut retries = 5u64;
        assert_eq!(
            step_watch_internet_retry(
                Err((End::Signal("sem resposta".into()), false)),
                RoomDecision::Waiting,
                &mut ever_delivered,
                &mut retries,
            ),
            RetryStep::Wait("Aguardando quem transmite…".into())
        );
        let mut ever_delivered = true;
        let mut retries = 7u64;
        assert_eq!(
            step_watch_internet_retry(
                Err((End::Signal("sem resposta".into()), false)),
                RoomDecision::Waiting,
                &mut ever_delivered,
                &mut retries,
            ),
            RetryStep::Retry(8),
            "timeout comum depois da pista volta ao backoff de onde parou"
        );
        // LAN nunca produz LiveHint, mas o passo LAN trata qualquer End
        // não-Wait/Refused pelo caminho de sempre (sem PromptRetry).
        let mut ever_live = false;
        let mut retries = 0u64;
        assert_eq!(
            step_watch_retry(Err((End::LiveHint, false)), &mut ever_live, &mut retries),
            RetryStep::End(End::LiveHint)
        );
    }

    #[test]
    fn signal_fan_in_live_hint_outranks_cancellations_but_available_response_wins() {
        use std::cell::Cell;
        let hinted = Cell::new(false);
        // A pista tipada não pode ser descartada pelos cancelamentos
        // concorrentes das threads irmãs (nem pelo último Err qualquer).
        let (tx, rx) = channel();
        tx.send(Err(anyhow!("cancelado"))).unwrap();
        tx.send(Err(crate::relay::live_hint_retry_error())).unwrap();
        tx.send(Err(anyhow!("cancelado"))).unwrap();
        drop(tx);
        let out = collect_signal_results(rx, || hinted.set(true));
        assert!(matches!(out, Err(SignalFailure::LiveHintRetry)));
        assert!(hinted.get(), "cancelamento prioritário disparado na pista");
        // Resposta autenticada já disponível vence mesmo chegando depois
        // do abort por pista: o fan-in drena em vez de retornar na pista.
        let (tx, rx) = channel();
        tx.send(Err(crate::relay::live_hint_retry_error())).unwrap();
        tx.send(Ok(serde_json::json!({ "res": { "answer": {} } })))
            .unwrap();
        tx.send(Err(anyhow!("cancelado"))).unwrap();
        drop(tx);
        let out = collect_signal_results(rx, || {});
        assert!(out.is_ok(), "resposta já disponível é aceita: {out:?}");
        // Sem pista, o primeiro erro dos brokers é o motivo reportado.
        let (tx, rx) = channel();
        tx.send(Err(anyhow!("broker-a fora"))).unwrap();
        tx.send(Err(anyhow!("cancelado"))).unwrap();
        drop(tx);
        let out = collect_signal_results(rx, || {});
        match out {
            Err(SignalFailure::Other(e)) => {
                assert!(e.to_string().contains("broker-a"), "motivo: {e:#}");
            }
            other => panic!("esperado Other do primeiro broker, obtido {other:?}"),
        }
        // Nenhum broker configurado: o motivo histórico é preservado.
        let (tx, rx) = channel();
        drop(tx);
        let out = collect_signal_results(rx, || {});
        match out {
            Err(SignalFailure::Other(e)) => {
                assert!(e.to_string().contains("nenhum servidor"), "motivo: {e:#}");
            }
            other => panic!("esperado Other padrão, obtido {other:?}"),
        }
    }

    // Irmão ainda conectando: segura o próprio Sender atrás de uma
    // barreira (canal local, sem rede nem sleep) até o teste liberá-lo.
    // Liberado, se o cancelamento já disparou, reporta como o broker real
    // reporta depois de `Conn::open`: erro "cancelado" daquela thread.
    // Roda o fan-in em thread própria e o observa com `recv_timeout`: o
    // retorno é confrontado com uma janela limitada, nunca com a conexão
    // do irmão. Nas duas vias (prompta ou timeout) a barreira é liberada
    // e as threads são juntadas, para o caminho vermelho não pendurar.
    // O `cancel` observado é o mesmo flag que em `signal` o callback da
    // pista marca e que o stop do usuário alimenta: cancelar continua
    // cancelando os irmãos.
    fn collect_with_still_connecting_sibling(
        queue_response: bool,
    ) -> (
        std::result::Result<serde_json::Value, SignalFailure>,
        Arc<AtomicBool>,
        bool,
    ) {
        use std::sync::Barrier;
        let (tx, rx) = channel::<Result<serde_json::Value>>();
        tx.send(Err(crate::relay::live_hint_retry_error())).unwrap();
        if queue_response {
            tx.send(Ok(serde_json::json!({ "res": { "answer": {} } })))
                .unwrap();
        }
        let sibling_tx = tx.clone();
        drop(tx);
        let barrier = Arc::new(Barrier::new(2));
        let cancel = Arc::new(AtomicBool::new(false));
        let sibling = {
            let barrier = barrier.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                barrier.wait();
                if cancel.load(Relaxed) {
                    let _ = sibling_tx.send(Err(anyhow!("cancelado")));
                }
            })
        };
        let (out_tx, out_rx) = channel();
        let collector = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                let out = collect_signal_results(rx, move || cancel.store(true, Relaxed));
                let _ = out_tx.send(out);
            })
        };
        let received = out_rx.recv_timeout(Duration::from_secs(2));
        let promptly = received.is_ok();
        barrier.wait();
        let _ = sibling.join();
        let _ = collector.join();
        let out = match received {
            Ok(out) => out,
            Err(_) => out_rx
                .recv()
                .expect("collector terminou sem reportar resultado"),
        };
        (out, cancel, promptly)
    }

    #[test]
    fn signal_fan_in_live_hint_abort_returns_within_bounded_window_while_sibling_still_connecting()
    {
        let (out, cancel, promptly) = collect_with_still_connecting_sibling(false);
        assert!(
            cancel.load(Relaxed),
            "abort por pista dispara o cancelamento dos irmãos"
        );
        assert!(
            matches!(out, Err(SignalFailure::LiveHintRetry)),
            "sem resposta, a pista tipada vence os cancelamentos: {out:?}"
        );
        assert!(
            promptly,
            "retorno em janela limitada sem esperar o irmão ainda conectando"
        );
    }

    #[test]
    fn signal_fan_in_live_hint_abort_keeps_already_available_response_while_sibling_still_connecting()
     {
        let (out, cancel, promptly) = collect_with_still_connecting_sibling(true);
        assert!(
            cancel.load(Relaxed),
            "abort por pista dispara o cancelamento dos irmãos"
        );
        assert!(
            promptly,
            "retorno em janela limitada sem esperar o irmão ainda conectando"
        );
        assert_eq!(
            out.expect("resposta já disponível não é descartada"),
            serde_json::json!({ "res": { "answer": {} } })
        );
    }

    // ---- 2.1: buffer nativo de 30-50 ms sobre a timeline de mídia ----
    // A saída é agendada pela timeline RTP/MediaData (alvo de 40 ms), não pela
    // chegada; a entrega ao slot continua sendo o carimbo de
    // note_frame_delivered (métricas na entrega).

    #[test]
    fn viewer_buffer_delay_is_between_30_and_50_ms() {
        assert!(VIEWER_BUFFER_DELAY >= Duration::from_millis(30));
        assert!(VIEWER_BUFFER_DELAY <= Duration::from_millis(50));
    }

    #[test]
    fn viewer_buffer_spaces_burst_by_media_time_not_arrival() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = TimedBuffer::with_limits(Duration::from_millis(40), 8, 1024);
        // Quatro AUs de mídia (0, 17, 33, 50 ms) chegam JUNTOS em t=100.
        // Deslocar cada chegada em +40 ms os soltaria todos juntos (jitter
        // intacto); a timeline de mídia os espaça de novo: saídas em
        // 140/157/173/190, intervalos iguais aos da mídia.
        for (id, m) in [(1u32, 0i64), (2, 17), (3, 33), (4, 50)] {
            assert!(b.push(at(100), id, 1, Some(m)));
        }
        assert_eq!(b.pop_due(at(139)), None, "nada sai antes do alvo");
        assert_eq!(b.pop_due(at(140)), Some(1));
        assert_eq!(b.pop_due(at(156)), None, "o segundo não sai junto");
        assert_eq!(b.pop_due(at(157)), Some(2));
        assert_eq!(b.pop_due(at(172)), None);
        assert_eq!(b.pop_due(at(173)), Some(3));
        assert_eq!(b.pop_due(at(189)), None);
        assert_eq!(b.pop_due(at(190)), Some(4));
        assert!(b.is_empty());
    }

    #[test]
    fn viewer_buffer_late_arrival_keeps_order_and_reanchors_after_gap() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = TimedBuffer::with_limits(Duration::from_millis(40), 8, 1024);
        assert!(b.push(at(0), 1u32, 1, Some(0))); // alvo em 40
        // Atrasados: o alvo já passou quando chegam; saem na chegada, em
        // ordem, sem ultrapassar o espaçamento de quem está na frente.
        assert!(b.push(at(70), 2u32, 1, Some(17)));
        assert!(b.push(at(75), 3u32, 1, Some(33)));
        assert_eq!(b.pop_due(at(40)), Some(1));
        assert_eq!(b.pop_due(at(70)), Some(2));
        assert_eq!(b.pop_due(at(75)), Some(3));
        // Gap (heartbeat/reconexão): fila vazia reancora com colchão novo,
        // mesmo com a mídia muito à frente da anterior.
        assert!(b.push(at(500), 4u32, 1, Some(1_000)));
        assert_eq!(b.pop_due(at(539)), None);
        assert_eq!(b.pop_due(at(540)), Some(4));
        assert!(b.is_empty());
    }

    #[test]
    fn media_cursor_unwraps_rtp_timestamps() {
        let mut c = MediaCursor::default();
        assert_eq!(c.stamp(90_000, 90_000), 0); // origem arbitrária: só deltas
        assert_eq!(c.stamp(90_000 + 1_500, 90_000), 16); // 1500 ticks = 16,6 ms
        assert_eq!(c.stamp(90_000 + 3_000, 90_000), 33); // acumulado: 33,3 ms
        // Wrap de 32 bits: a sequência continua monotônica.
        let mut c = MediaCursor::default();
        assert_eq!(c.stamp(0xffff_ffff - 900, 90_000), 0);
        assert_eq!(c.stamp(899, 90_000), 20); // 1800 ticks = 20 ms
        assert_eq!(c.stamp(899 + 1_500, 90_000), 36); // 3300 ticks = 36,6 ms
    }

    #[test]
    fn media_cursor_60_exact_frame_deltas_sum_to_1000ms() {
        // Regressão do truncamento por quadro: 60 x 1500 ticks a 90 kHz são
        // 90000 ticks = 1 s exatos, não 60 x 16 ms = 960 ms.
        let mut c = MediaCursor::default();
        assert_eq!(c.stamp(123_456, 90_000), 0);
        let mut last = 0;
        for i in 1..=60u64 {
            last = c.stamp(123_456 + i * 1_500, 90_000);
        }
        assert_eq!(last, 1_000);
        for i in 61..=120u64 {
            last = c.stamp(123_456 + i * 1_500, 90_000);
        }
        assert_eq!(last, 2_000);
    }

    #[test]
    fn viewer_buffer_stable_60fps_keeps_40ms_cushion_without_reanchor() {
        // Sequência estável de 60 fps (mídia e chegada juntas, 1500 ticks e
        // 16,67 ms por quadro): a fila nunca esvazia após o primeiro AU, logo
        // não há reancoragem -- cada saída fica exatamente no alvo de 40 ms
        // sobre a mídia (dentro da faixa de 30-50 ms), sem deriva em 2 s.
        let t0 = Instant::now();
        let mut cursor = MediaCursor::default();
        let mut b = TimedBuffer::with_limits(Duration::from_millis(40), 256, 1 << 20);
        let mut stamps = Vec::new();
        for i in 0..120u64 {
            let arrival = t0 + Duration::from_nanos(i * 1_000_000_000 / 60);
            let media = cursor.stamp(i * 1_500, 90_000);
            stamps.push(media);
            assert!(b.push(arrival, i as u32, 1, Some(media)));
        }
        assert_eq!(stamps[60], 1_000);
        assert_eq!(stamps[119], 1_983); // 119 x 1500 ticks = 1983,3 ms
        for (i, media) in stamps.iter().enumerate() {
            let due = t0 + Duration::from_millis(40) + Duration::from_millis(*media as u64);
            assert_eq!(b.pop_due(due - Duration::from_millis(1)), None, "frame {i}");
            assert_eq!(b.pop_due(due), Some(i as u32), "frame {i} no alvo");
        }
        assert!(b.is_empty());
    }

    #[test]
    fn viewer_buffer_is_bounded_and_flushes_oldest_on_disconnect() {
        let t0 = Instant::now();
        let mut by_count = TimedBuffer::with_limits(Duration::from_millis(40), 2, 1024);
        assert!(by_count.push(t0, 1u32, 1, None));
        assert!(by_count.push(t0, 2u32, 1, None));
        assert!(!by_count.push(t0, 3u32, 1, None), "teto de quadros");
        // Desconexão: o loop descarrega do mais antigo (preserva o último quadro).
        assert_eq!(by_count.pop_oldest(), Some(1));
        assert_eq!(by_count.pop_oldest(), Some(2));
        assert_eq!(by_count.pop_oldest(), None);
        let mut by_bytes = TimedBuffer::with_limits(Duration::from_millis(40), 8, 10);
        assert!(by_bytes.push(t0, 1u32, 6, None));
        assert!(!by_bytes.push(t0, 2u32, 5, None), "6+5 estoura os 10 B");
        assert!(by_bytes.push(t0, 3u32, 4, None), "6+4 cabe no teto");
        assert!(
            !by_bytes.push(t0, 4u32, 11, None),
            "um quadro sozinho maior que o teto"
        );
    }

    #[test]
    fn video_channel_absorbs_reordering_burst_without_drop() {
        // Reproducao do achado: com reordering de video, um pacote perdido que
        // volta via NACK libera varios AUs no mesmo ciclo de poll_output, e
        // enquanto o decode executa um IDR lento ninguem drena o canal. Uma
        // rajada de 5 AUs nao pode ser descartada antes do TimedBuffer.
        let (tx, _rx) = sync_channel::<(Arc<[u8]>, Option<i64>)>(VIDEO_CHANNEL_CAPACITY);
        for i in 0..5u8 {
            assert!(
                tx.try_send((Arc::from(vec![i]), Some(i64::from(i) * 17)))
                    .is_ok(),
                "AU {i} da rajada descartado pelo canal"
            );
        }
    }

    #[test]
    fn video_channel_stays_bounded_and_signals_loss_when_full() {
        // O teto de itens continua sendo o do buffer cronometrado, e o
        // overflow segue sinalizando perda (Full -> need_kf no chamador).
        let (tx, rx) = sync_channel::<(Arc<[u8]>, Option<i64>)>(VIDEO_CHANNEL_CAPACITY);
        for _ in 0..VIDEO_CHANNEL_CAPACITY {
            assert!(tx.try_send((Arc::from(vec![0u8]), None)).is_ok());
        }
        assert!(matches!(
            tx.try_send((Arc::from(vec![0u8]), None)),
            Err(TrySendError::Full(_))
        ));
        let mut count = 0usize;
        while rx.try_recv().is_ok() {
            count += 1;
        }
        assert!(
            count >= VIEWER_BUFFER_MAX_AUS,
            "canal aceita so {count} AUs"
        );
    }

    #[test]
    fn viewer_buffer_media_clock_drift_does_not_grow_cushion_to_cap() {
        // Relogio controlado: chegada estavel de 60 fps no relogio do receptor,
        // relogio de midia do transmissor 200 ppm mais rapido (1500,3 ticks de
        // 90 kHz por quadro). Em 10 min a deriva acumula ~120 ms: sem correcao
        // a fila cresce ate o teto de 8 AUs e passa a rejeitar AUs novos
        // (inclusive um IDR), mantendo os antigos parados.
        let t0 = Instant::now();
        let mut cursor = MediaCursor::default();
        let mut b = TimedBuffer::new(Duration::from_millis(40));
        let mut max_cushion = Duration::ZERO;
        for i in 0..36_000u64 {
            let arrival = t0 + Duration::from_nanos(i * 1_000_000_000 / 60);
            let ticks = (i * 15_003 + 5) / 10;
            let media = cursor.stamp(ticks, 90_000);
            assert!(
                b.push(arrival, i as u32, 1, Some(media)),
                "AU {i} rejeitado"
            );
            max_cushion = max_cushion.max(b.wait_until_due(arrival));
            while b.pop_due(arrival).is_some() {}
        }
        assert!(
            max_cushion <= Duration::from_millis(100),
            "colchao cresceu para {max_cushion:?} por deriva de relogio"
        );
    }

    #[test]
    fn viewer_buffer_late_au_after_gap_releases_without_fresh_cushion() {
        // Fila vazia nao pode descartar a ancora: um AU que atrasou na rede
        // (midia +17 ms, chegada em t=100) venceu em t=57 pela timeline; se a
        // fila reancora cega, ele fica mais 40 ms inteiros na fila.
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = TimedBuffer::with_limits(Duration::from_millis(40), 8, 1024);
        assert!(b.push(at(0), 1u32, 1, Some(0)));
        assert_eq!(b.pop_due(at(40)), Some(1));
        assert!(b.push(at(100), 2u32, 1, Some(17)));
        assert_eq!(b.pop_due(at(100)), Some(2));
    }

    #[test]
    fn lan_retry_policy_stays_the_bounded_one() {
        // Nunca ficou ao vivo: terminal imediato, como antes.
        let (mut ever_live, mut retries) = (false, 0u64);
        assert_eq!(
            step_watch_retry(
                Err((End::Signal("x".into()), false)),
                &mut ever_live,
                &mut retries,
            ),
            RetryStep::End(End::Signal("x".into()))
        );
        assert_eq!(
            step_watch_retry(Err((End::Dropped, false)), &mut ever_live, &mut retries),
            RetryStep::End(End::Dropped)
        );
        // Ao vivo e caiu: no máximo 3 retries, depois o fim com diagnóstico.
        let (mut ever_live, mut retries) = (false, 0u64);
        assert_eq!(
            step_watch_retry(Err((End::Dropped, true)), &mut ever_live, &mut retries),
            RetryStep::Retry(1)
        );
        assert!(ever_live);
        for n in 2..=3u64 {
            assert_eq!(
                step_watch_retry(Err((End::Dropped, false)), &mut ever_live, &mut retries,),
                RetryStep::Retry(n)
            );
        }
        assert_eq!(
            step_watch_retry(Err((End::Dropped, false)), &mut ever_live, &mut retries),
            RetryStep::End(End::Dropped)
        );
        // Ramos terminais/espera inalterados.
        let (mut ever_live, mut retries) = (true, 2u64);
        assert_eq!(
            step_watch_retry(
                Err((End::Refused("r".into()), true)),
                &mut ever_live,
                &mut retries,
            ),
            RetryStep::End(End::Refused("r".into()))
        );
        assert_eq!(
            step_watch_retry(Err((End::Stopped, true)), &mut ever_live, &mut retries,),
            RetryStep::Stop
        );
        assert_eq!(
            step_watch_retry(Ok(()), &mut ever_live, &mut retries),
            RetryStep::Stop
        );
        assert_eq!(
            step_watch_retry(
                Err((End::Wait("w".into()), false)),
                &mut ever_live,
                &mut retries,
            ),
            RetryStep::Wait("w".into())
        );
    }
}
