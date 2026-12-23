//! Internet signaling through public MQTT-over-WebSocket brokers (no account, R$ 0 — D13/N11).
//! Every message is AES-256-GCM encrypted with a key derived from the room token, so the broker
//! only sees opaque bytes; only SDP/ICE ever travels here, never media (N7).
//! The broker list is configurable: a future fixed-price VPS can run its own mosquitto (PRD §7.1).

use aes_gcm::aead::{Aead, AeadInOut, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::platform::clock::now_secs;
use crate::session::Room;

/// Answers one signaling request body (JSON) with (status, JSON). Runs on its own thread.
pub type Handler = Arc<dyn Fn(&str) -> (u16, String) + Send + Sync>;

pub const DEFAULT_BROKERS: [&str; 3] = [
    "wss://broker.emqx.io:8084/mqtt",
    "wss://broker.hivemq.com:8884/mqtt",
    "wss://test.mosquitto.org:8081/mqtt",
];

/// Public reserve broker (approved 15/12/2026): encrypted presence and
/// signaling only. It is implicit ONLY for the unchanged default list; a
/// user-edited broker list never gains it.
pub const RESERVE_BROKER: &str = "wss://broker.connectmq.com:8084/mqtt";

/// Reserve activation policy: all three primary brokers failed, or 5 s
/// without an authenticated negotiation reply. The delay is anchored at the
/// attempt start, not at connection completion, so slow DNS/TCP cannot
/// stretch it. Once activated, a returning primary never resets the state.
pub(crate) const RESERVE_AFTER: Duration = Duration::from_secs(5);

/// Internal routing plan. The production entry point derives it from the
/// configured broker list (`AppConfig::brokers`): exact default list => the
/// three primaries plus the reserve; anything else => the list as-is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BrokerPlan {
    pub primaries: Vec<String>,
    pub reserve: Option<String>,
}

impl BrokerPlan {
    pub(crate) fn from_configured(brokers: &[String]) -> Self {
        let is_default = uses_default_brokers(brokers);
        Self {
            primaries: brokers.to_vec(),
            reserve: is_default.then(|| RESERVE_BROKER.to_string()),
        }
    }

    pub(crate) fn routes(&self) -> Vec<String> {
        let mut routes = self.primaries.clone();
        if let Some(reserve) = &self.reserve {
            routes.push(reserve.clone());
        }
        routes
    }

    pub(crate) fn is_primary(&self, url: &str) -> bool {
        self.primaries.iter().any(|primary| primary == url)
    }

    /// True only for the implicit reserve route: a URL explicitly listed by
    /// the user is always an ordinary primary, even when it names ConnectMQ.
    pub(crate) fn is_implicit_reserve(&self, url: &str) -> bool {
        self.reserve.as_deref() == Some(url) && !self.is_primary(url)
    }
}

/// True only for the shipped default broker list.
pub(crate) fn uses_default_brokers(brokers: &[String]) -> bool {
    brokers.len() == DEFAULT_BROKERS.len()
        && brokers
            .iter()
            .zip(DEFAULT_BROKERS.iter())
            .all(|(configured, default)| configured == default)
}
/// Canonical prefix of the native invite: `instscreen://sala/<id>#t=<token>`.
/// The native viewer reads the id from the path and the token from the fragment
/// and signals through the brokers, so no published page is involved. The old
/// `instscreen://#s=<id>&t=<token>` form is still parsed for compatibility.
pub const INVITE_PREFIX: &str = "instscreen://";

#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub brokers: Vec<String>,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            brokers: DEFAULT_BROKERS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl RelayConfig {
    pub fn link(&self, room: &Room) -> String {
        format!("{INVITE_PREFIX}sala/{}#t={}", room.id, room.token)
    }

    /// Effective signaling routes for this configuration. The reserve broker
    /// appears only for the exact default primary list; a custom list stays
    /// exactly as configured.
    pub(crate) fn broker_plan(&self) -> BrokerPlan {
        BrokerPlan::from_configured(&self.brokers)
    }
}

pub fn utc_day(secs: u64) -> u64 {
    secs / 86_400
}

/// Lowercase hex encoding. Shared by the updater (SHA-256 digests) and community sealed boxes.
pub fn hex(b: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for &x in b {
        out.push(LUT[(x >> 4) as usize] as char);
        out.push(LUT[(x & 0x0f) as usize] as char);
    }
    out
}

/// Opaque daily-rotating topic tag derived from the room token: observers on public brokers
/// cannot read the room id or correlate server activity across days.
pub fn topic_tag_v2(token: &str, day: u64) -> String {
    let h = Sha256::digest(format!("instscreen-v2-topic:{token}:{day}").as_bytes());
    hex(&h[..8])
}

pub fn topic_host_v2(token: &str, day: u64) -> String {
    format!("instscreen/v2/{}/h", topic_tag_v2(token, day))
}

pub fn topic_viewer_v2(token: &str, day: u64, vid: &str) -> String {
    format!("instscreen/v2/{}/v/{vid}", topic_tag_v2(token, day))
}

/// Demarcated media-offer topic of ONE transmitter joining the room
/// (its identity is its public key):
/// `instscreen/v2/<room-tag>/<tx-tag>/h`. A joiner publisher subscribes
/// ONLY here — never the owner's v2 host topic and never legacy v1 —
/// so an offer addressed to the owner can never be answered (or
/// wait-stalled) by a joiner, and a legacy viewer asking the owner is
/// never frustrated by a joiner's gate. Discovery for the 2.2 viewer:
/// subscribe the wildcard presence pattern `instscreen/v2/+/p`, open
/// each notice with the room key and that topic as AAD; a transmitter
/// notice carries `instance` = transmitter identity and `Live` only
/// while its grant is held (`topic_transmitter_presence`), from which
/// this topic derives with the day's room tag. Layout/focus selection
/// among discovered transmitters is 2.2's, not this transport's.
pub(crate) fn topic_transmitter_host_v2(token: &str, day: u64, identity: &str) -> String {
    let h = Sha256::digest(format!("instscreen-v2-txhost:{token}:{identity}").as_bytes());
    format!(
        "instscreen/v2/{}/{}/h",
        topic_tag_v2(token, day),
        hex(&h[..8])
    )
}

pub fn topic_host(room: &str) -> String {
    format!("instscreen/v1/{room}/h")
}

pub fn topic_viewer(room: &str, vid: &str) -> String {
    format!("instscreen/v1/{room}/v/{vid}")
}

/// Stable presence topic (the v2 signaling topics stay daily-rotating). The tag
/// uses its own derivation domain, so it is opaque to broker observers and never
/// equals (or reveals) the signal topic tag, the room id, or the token; sealed
/// payloads bind this exact topic as AAD. Stability keeps a Will registered at
/// CONNECT reachable by subscribers across any number of UTC midnights.
pub(crate) fn topic_presence(token: &str) -> String {
    let h = Sha256::digest(format!("instscreen-v2-presence:{token}").as_bytes());
    format!("instscreen/v2/{}/p", hex(&h[..8]))
}

// ---------- crypto (sealed broker envelopes; AAD binds the v2 topic) ----------

/// Pre-expanded AES-256-GCM cipher: avoids recomputing the AES key schedule on every 10 ms voice
/// packet or 1 KB attachment chunk.
#[derive(Clone)]
pub struct Cipher(Aes256Gcm);

impl Cipher {
    pub fn new(key: &[u8; 32]) -> Self {
        Self(Aes256Gcm::new_from_slice(key).expect("32-byte key"))
    }

    /// Appends `[nonce: 12][ciphertext][tag: 16]` directly onto `out` in place (zero temp allocs).
    pub fn seal_append(&self, aad: &[u8], plain: &[u8], out: &mut Vec<u8>) {
        let nonce_bytes: [u8; 12] = rand::random();
        let nonce = aes_gcm::Nonce::try_from(&nonce_bytes[..]).expect("12-byte nonce");
        out.reserve(12 + plain.len() + 16);
        out.extend_from_slice(&nonce_bytes);
        let ct_start = out.len();
        out.extend_from_slice(plain);
        let tag = self
            .0
            .encrypt_inout_detached(&nonce, aad, (&mut out[ct_start..]).into())
            .expect("encrypt");
        out.extend_from_slice(tag.as_slice());
    }

    /// Decrypts `sealed` into caller-owned `out` in place (zero heap allocations in steady state).
    pub fn open_into(&self, aad: &[u8], sealed: &[u8], out: &mut Vec<u8>) -> bool {
        out.clear();
        if sealed.len() < 12 + 16 {
            return false;
        }
        let Ok(nonce) = aes_gcm::Nonce::try_from(&sealed[..12]) else {
            return false;
        };
        let tag_start = sealed.len() - 16;
        let Ok(tag) = aes_gcm::Tag::try_from(&sealed[tag_start..]) else {
            return false;
        };
        out.extend_from_slice(&sealed[12..tag_start]);
        if self
            .0
            .decrypt_inout_detached(&nonce, aad, out.as_mut_slice().into(), &tag)
            .is_err()
        {
            out.clear();
            return false;
        }
        true
    }

    pub fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + plain.len() + 16);
        self.seal_append(b"", plain, &mut out);
        out
    }

    pub fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 12 + 16 {
            return None;
        }
        let mut out = Vec::with_capacity(sealed.len() - 28);
        self.open_into(b"", sealed, &mut out).then_some(out)
    }

    pub fn seal_aad(&self, aad: &[u8], plain: &[u8]) -> Vec<u8> {
        let nonce_bytes: [u8; 12] = rand::random();
        let nonce = aes_gcm::Nonce::try_from(&nonce_bytes[..]).expect("12-byte nonce");
        let mut out = Vec::with_capacity(12 + plain.len() + 16);
        out.extend_from_slice(&nonce_bytes);
        out.extend(
            self.0
                .encrypt(&nonce, Payload { msg: plain, aad })
                .expect("encrypt"),
        );
        out
    }

    pub fn open_aad(&self, aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 12 + 16 {
            return None;
        }
        let nonce = aes_gcm::Nonce::try_from(&sealed[..12]).ok()?;
        self.0
            .decrypt(
                &nonce,
                Payload {
                    msg: &sealed[12..],
                    aad,
                },
            )
            .ok()
    }
}

pub fn key_for(token: &str) -> [u8; 32] {
    Sha256::digest(format!("instscreen-v1:{token}").as_bytes()).into()
}

pub fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    Cipher::new(key).seal(plain)
}

pub fn open(key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    Cipher::new(key).open(sealed)
}

pub fn seal_aad(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> Vec<u8> {
    Cipher::new(key).seal_aad(aad, plain)
}

pub fn open_aad(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    Cipher::new(key).open_aad(aad, sealed)
}

// ---------- room presence (decision gate + sealed notices) ----------

/// Lifetime of one sealed presence hint. The host renews the same revision well
/// inside this window, so a dropped host (or broker) lets the hint expire on its
/// own while renewed hints stay valid.
pub(crate) const PRESENCE_TTL_SECS: u64 = 60;
const PRESENCE_RENEW_AFTER: Duration = Duration::from_secs(20);
/// Media arriving this recently still counts as flowing for gate decisions.
const PRESENCE_MEDIA_TTL_SECS: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresenceKind {
    Online,
    Live,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PresenceNotice {
    pub instance: String,
    pub connection: u64,
    pub revision: u64,
    pub kind: PresenceKind,
    pub expires_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoomDecision {
    Waiting,
    Attempt,
    Live,
}

fn presence_kind_str(kind: PresenceKind) -> &'static str {
    match kind {
        PresenceKind::Online => "online",
        PresenceKind::Live => "live",
    }
}

fn presence_kind_parse(s: &str) -> Option<PresenceKind> {
    match s {
        "online" => Some(PresenceKind::Online),
        "live" => Some(PresenceKind::Live),
        _ => None,
    }
}

/// Epoch encoded at the front of host-generated instance ids
/// (`<epoch-nanos:020>-<random:016x>`). Other ids (synthetic tests) have epoch 0
/// and order by revision alone. Election never uses arrival order: a newer
/// epoch wins even though the newer instance's revision counter restarted.
fn presence_instance_epoch(instance: &str) -> u64 {
    let Some((epoch, rand)) = instance.split_once('-') else {
        return 0;
    };
    if epoch.len() != 20
        || rand.len() != 16
        || !epoch.bytes().all(|b| b.is_ascii_digit())
        || !rand.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return 0;
    }
    epoch.parse().unwrap_or(0)
}

fn presence_order_key(notice: &PresenceNotice) -> (u64, u64, String) {
    (
        presence_instance_epoch(&notice.instance),
        notice.revision,
        notice.instance.clone(),
    )
}

/// Fresh host instance identity: its start epoch (sortable) plus a random suffix.
/// It only ever travels inside AEAD-sealed presence payloads.
pub(crate) fn new_presence_instance() -> String {
    let epoch_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    format!("{epoch_nanos:020}-{:016x}", rand::random::<u64>())
}

/// One broker's retained/live hint. Hints only ever prompt an attempt.
struct PresenceSource {
    order_key: (u64, u64, String),
    connection: u64,
    kind: PresenceKind,
    expires_at: u64,
}

/// An authenticated response proof for the current attempt, kept apart from
/// hints: it has its own source and expiry, is never migrated between brokers
/// or connections, and is never renewed by a retained announcement.
struct PresenceProof {
    order_key: (u64, u64, String),
    connection: u64,
    expires_at: u64,
}

/// Bound on LWT/graceful-offline tombstones kept per gate.
const MAX_PRESENCE_TOMBSTONES: usize = 128;

/// Outcome of the reserve attempt that runs beside primary negotiation.
#[derive(Debug, Clone)]
pub(crate) enum ReserveOutcome {
    Response(serde_json::Value),
    LiveHint,
    Failed,
}

/// One signaling attempt's reserve coordination. All primary request
/// threads share this handle through the attempt's [`PresenceGate`]: the
/// third default primary registers it, the reserve connection subscribes
/// immediately (ready before the 5 s trigger), and any winner wakes the
/// waiting threads. The state is monotonic: all-primary failure and timeout
/// latch activation; a returning primary never resets them.
#[derive(Debug)]
pub(crate) struct NegotiationAttempt {
    plan: BrokerPlan,
    started: Instant,
    state: Mutex<NegotiationState>,
}

#[derive(Debug, Default)]
struct NegotiationState {
    failed_primaries: HashSet<String>,
    triggered: bool,
    outcome: Option<ReserveOutcome>,
    // Live notices first observed by the reserve before its offer; the shared
    // gate deduplicates the same notice on primaries, so they consume these
    // markers to still rearm their retry.
    pending_primary_live: Vec<(String, u64, u64)>,
}

impl NegotiationAttempt {
    fn new(plan: BrokerPlan) -> Self {
        Self {
            plan,
            started: Instant::now(),
            state: Mutex::new(NegotiationState::default()),
        }
    }

    fn plan(&self) -> BrokerPlan {
        self.plan.clone()
    }

    fn note_primary_failed(&self, url: &str) {
        if !self.plan.is_primary(url) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        state.failed_primaries.insert(url.to_string());
        if !self.plan.primaries.is_empty()
            && self
                .plan
                .primaries
                .iter()
                .all(|primary| state.failed_primaries.contains(primary))
        {
            state.triggered = true;
        }
    }

    /// True when the reserve may be used: all primaries failed (latched) or
    /// 5 s elapsed since the attempt began. The effective plan already
    /// decided whether a reserve exists, so no registration order or
    /// per-URL classification participates here.
    fn should_activate(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if !state.triggered && self.started.elapsed() >= RESERVE_AFTER {
            state.triggered = true;
        }
        state.triggered
    }

    fn set_outcome(&self, outcome: ReserveOutcome) {
        let mut state = self.state.lock().unwrap();
        if state.outcome.is_none() {
            state.outcome = Some(outcome);
        }
    }

    fn outcome(&self) -> Option<ReserveOutcome> {
        self.state.lock().unwrap().outcome.clone()
    }

    fn arm_primary_live_retry(&self, notice: &PresenceNotice) {
        if notice.kind != PresenceKind::Live {
            return;
        }
        let key = (notice.instance.clone(), notice.connection, notice.revision);
        let mut state = self.state.lock().unwrap();
        if !state.pending_primary_live.contains(&key) {
            state.pending_primary_live.push(key);
        }
    }

    fn take_primary_live_retry(&self, notice: &PresenceNotice) -> bool {
        if notice.kind != PresenceKind::Live {
            return false;
        }
        let key = (notice.instance.clone(), notice.connection, notice.revision);
        let mut state = self.state.lock().unwrap();
        let Some(pos) = state.pending_primary_live.iter().position(|k| k == &key) else {
            return false;
        };
        state.pending_primary_live.swap_remove(pos);
        true
    }
}

/// Per-broker presence policy for one fixed room. Retained/live announcements are
/// only hints; only a fresh, AEAD-proven response correlated to the current
/// attempt confirms `Live`. Revision marks host-issued state changes (renewals
/// reuse it with a later expiry), connection is a per-broker generation, and
/// expiry is evaluated independently at decision time. Media still arriving is
/// never ended by an MQTT hint.
pub(crate) struct PresenceGate {
    attempt: Option<String>,
    hints: BTreeMap<String, PresenceSource>,
    proofs: BTreeMap<String, PresenceProof>,
    generations: BTreeMap<(String, String), u64>,
    instance_revisions: BTreeMap<String, u64>,
    dead: HashSet<(String, String, u64)>,
    dead_queue: VecDeque<(String, String, u64)>,
    best: Option<(u64, u64, String)>,
    last_media: Option<u64>,
    plan: Option<BrokerPlan>,
    #[cfg(test)]
    test_plan: Option<BrokerPlan>,
    negotiation: Option<Arc<NegotiationAttempt>>,
}

impl PresenceGate {
    pub(crate) fn new() -> Self {
        Self {
            attempt: None,
            hints: BTreeMap::new(),
            proofs: BTreeMap::new(),
            generations: BTreeMap::new(),
            instance_revisions: BTreeMap::new(),
            dead: HashSet::new(),
            dead_queue: VecDeque::new(),
            best: None,
            last_media: None,
            plan: None,
            #[cfg(test)]
            test_plan: None,
            negotiation: None,
        }
    }

    /// Test seam: use local simulated brokers as the configured plan
    /// (primaries + reserve) without touching global state.
    #[cfg(test)]
    pub(crate) fn set_test_plan(&mut self, plan: BrokerPlan) {
        self.test_plan = Some(plan.clone());
        self.plan = Some(plan);
    }

    pub(crate) fn negotiation(&self) -> Option<Arc<NegotiationAttempt>> {
        self.negotiation.clone()
    }

    fn plan_for(&self, brokers: &[String]) -> BrokerPlan {
        #[cfg(test)]
        if let Some(plan) = &self.test_plan
            && plan.primaries == brokers
        {
            return plan.clone();
        }
        BrokerPlan::from_configured(brokers)
    }

    /// Begins one attempt from the effective configured broker list and
    /// returns its literal routes (the implicit reserve only for the exact
    /// unchanged default list).
    pub(crate) fn begin_attempt_for_brokers(
        &mut self,
        attempt: &str,
        brokers: &[String],
    ) -> Vec<String> {
        let plan = self.plan_for(brokers);
        self.plan = Some(plan.clone());
        self.begin_attempt_inner(attempt, plan.clone());
        plan.routes()
    }

    #[allow(dead_code)]
    pub(crate) fn begin_attempt(&mut self, attempt: &str) {
        // Legacy direct entry point without an effective broker list: no
        // implicit reserve is assumed. Production attempts always go through
        // `begin_attempt_for_brokers` (or a test plan installed above).
        let plan = self.plan.clone().unwrap_or(BrokerPlan {
            primaries: Vec::new(),
            reserve: None,
        });
        self.begin_attempt_inner(attempt, plan);
    }

    fn begin_attempt_inner(&mut self, attempt: &str, plan: BrokerPlan) {
        self.attempt = Some(attempt.to_string());
        self.last_media = None;
        // Proofs belong to one attempt; hints may inform the next attempt.
        self.proofs.clear();
        self.negotiation = Some(Arc::new(NegotiationAttempt::new(plan)));
    }

    #[cfg(test)]
    pub(crate) fn note_retained(&mut self, broker: &str, notice: &PresenceNotice, now: u64) {
        let _ = self.note_notice(broker, notice, now, false);
    }

    pub(crate) fn note_lwt(
        &mut self,
        broker: &str,
        instance: &str,
        connection: u64,
        _revision: u64,
        _now: u64,
    ) {
        // Strictly scoped: only the hint/proof whose (broker, instance,
        // connection) matches are removed, and this generation is tombstoned
        // on that broker so it can never revive. A Will never promotes the
        // global ordering, never clears another broker's hint, and never
        // invalidates another broker's proof. Its revision/expiry were frozen
        // at CONNECT, so neither is consulted.
        let triple = (broker.to_string(), instance.to_string(), connection);
        if self.dead.insert(triple.clone()) {
            self.dead_queue.push_back(triple);
            while self.dead_queue.len() > MAX_PRESENCE_TOMBSTONES {
                if let Some(old) = self.dead_queue.pop_front() {
                    self.dead.remove(&old);
                }
            }
        }
        if self
            .hints
            .get(broker)
            .is_some_and(|s| s.order_key.2 == instance && s.connection == connection)
        {
            self.hints.remove(broker);
        }
        if self
            .proofs
            .get(broker)
            .is_some_and(|p| p.order_key.2 == instance && p.connection == connection)
        {
            self.proofs.remove(broker);
        }
    }

    pub(crate) fn note_response(
        &mut self,
        broker: &str,
        attempt: &str,
        notice: &PresenceNotice,
        now: u64,
    ) {
        if self.attempt.as_deref() != Some(attempt) {
            return;
        }
        let confirmed = notice.kind == PresenceKind::Live;
        self.note_notice(broker, notice, now, confirmed);
    }

    pub(crate) fn note_media(&mut self, now: u64) {
        self.last_media = Some(self.last_media.map_or(now, |t| t.max(now)));
    }

    pub(crate) fn decision(&self, now: u64) -> RoomDecision {
        if self
            .last_media
            .is_some_and(|t| now.saturating_sub(t) <= PRESENCE_MEDIA_TTL_SECS)
        {
            return RoomDecision::Live;
        }
        // A still-valid authenticated proof for this attempt confirms Live on
        // its own validity, whatever divergent hints arrived meanwhile.
        if self.proofs.values().any(|p| now <= p.expires_at) {
            return RoomDecision::Live;
        }
        let mut live_hint = false;
        for source in self.hints.values() {
            if now > source.expires_at || source.kind != PresenceKind::Live {
                continue;
            }
            live_hint = true;
        }
        if live_hint {
            RoomDecision::Attempt
        } else {
            RoomDecision::Waiting
        }
    }

    /// The global ordering watermark only suppresses older hints while it is
    /// backed by a current hint or proof. Once the hint that raised it has
    /// expired (or been removed by its own connection's LWT) and no proof is
    /// still valid, the watermark lapses so a later instance — even one whose
    /// start epoch is lower — can be considered on its own renewed notices.
    /// Within-instance revision monotonicity and LWT tombstones are untouched.
    fn expire_watermark(&mut self, now: u64) {
        let Some(best) = self.best.clone() else {
            return;
        };
        let hint_current = self
            .hints
            .values()
            .any(|s| s.order_key == best && now <= s.expires_at);
        let proof_current = self.proofs.values().any(|p| now <= p.expires_at);
        if !hint_current && !proof_current {
            self.best = None;
        }
    }

    /// Applies one notice; returns true when it newly installed a current
    /// `Live` hint (its order key was not already a current Live hint on any
    /// broker), so renewals and cross-broker duplicates return false.
    fn note_notice(
        &mut self,
        broker: &str,
        notice: &PresenceNotice,
        now: u64,
        confirmed: bool,
    ) -> bool {
        if now > notice.expires_at {
            return false;
        }
        let gen_key = (broker.to_string(), notice.instance.clone());
        if self
            .dead
            .contains(&(gen_key.0.clone(), gen_key.1.clone(), notice.connection))
        {
            return false;
        }
        // Connection generations are monotonic per (broker, instance): a delayed
        // announcement from an earlier generation can neither reassociate a
        // hint/proof nor resurrect that generation.
        if self
            .generations
            .get(&gen_key)
            .is_some_and(|&g| notice.connection < g)
        {
            return false;
        }
        let key = presence_order_key(notice);
        // Revisions are monotonic within one instance: a delayed notice from
        // this same instance cannot go below the highest revision already
        // accepted for it (as hint or proof, on any broker).
        if self
            .instance_revisions
            .get(&notice.instance)
            .is_some_and(|&r| notice.revision < r)
        {
            return false;
        }
        // A fresh Live order key that no current hint carries yet is new
        // information for the active wait; a renewal of the same key is not.
        let had_live_key = self
            .hints
            .values()
            .any(|s| s.order_key == key && s.kind == PresenceKind::Live && now <= s.expires_at);
        self.expire_watermark(now);
        // Hints obey the global ordering watermark (a newer instance retires
        // older hints). A corroborated response does not: a fresh response
        // from another instance confirms even below that watermark, while
        // the same-instance check above still bars stale responses.
        let below_best = self.best.as_ref().is_some_and(|best| key < *best);
        if below_best && !confirmed {
            return false;
        }
        if confirmed && self.proofs.get(broker).is_some_and(|p| p.order_key > key) {
            return false;
        }
        if !below_best && self.best.as_ref() != Some(&key) {
            self.best = Some(key.clone());
            // Advancing the ordering retires older hints only; proofs already
            // obtained for this attempt are separate and survive.
            self.hints.retain(|_, source| source.order_key >= key);
        }
        self.instance_revisions
            .insert(notice.instance.clone(), notice.revision);
        let prev_generation = self.generations.insert(gen_key.clone(), notice.connection);
        if prev_generation.is_some_and(|g| notice.connection > g) {
            self.prune_dead_before(broker, &gen_key.1, notice.connection);
        }
        // Update this broker's hint (renewals extend only the hint), unless
        // this is a below-watermark proof, which must not displace the
        // hint ordering established by the retained announcements. The order
        // key follows the notice: after the watermark lapses, this broker's
        // hint may still carry a retired instance's key, and an LWT for the
        // new instance must match the hint it actually replaced.
        if !below_best {
            if let Some(source) = self.hints.get_mut(broker) {
                // Only a renewal of the same source (same order key and
                // connection) extends the hint's deadline, and never shrinks
                // it (idempotent duplicates, as with proofs). A superior
                // source replacing this broker's hint — newer identity,
                // revision, or connection — takes the new notice's own
                // deadline wholesale, even when shorter than the old hint's.
                let same_source = source.order_key == key && source.connection == notice.connection;
                source.order_key = key.clone();
                source.connection = notice.connection;
                source.kind = notice.kind;
                source.expires_at = if same_source {
                    source.expires_at.max(notice.expires_at)
                } else {
                    notice.expires_at
                };
            } else {
                self.hints.insert(
                    broker.to_string(),
                    PresenceSource {
                        order_key: key.clone(),
                        connection: notice.connection,
                        kind: notice.kind,
                        expires_at: notice.expires_at,
                    },
                );
            }
        }
        if confirmed {
            // Store/refresh the proof for this broker only, under its own
            // validity. A duplicate from the same source may extend it; a
            // newer generation/revision replaces it wholesale.
            let expires_at = match self.proofs.get(broker) {
                Some(p) if p.order_key == key && p.connection == notice.connection => {
                    p.expires_at.max(notice.expires_at)
                }
                _ => notice.expires_at,
            };
            self.proofs.insert(
                broker.to_string(),
                PresenceProof {
                    order_key: key,
                    connection: notice.connection,
                    expires_at,
                },
            );
        }
        !below_best && notice.kind == PresenceKind::Live && !had_live_key
    }

    fn prune_dead_before(&mut self, broker: &str, instance: &str, connection: u64) {
        self.dead
            .retain(|(b, i, c)| !(b == broker && i == instance && *c < connection));
        self.dead_queue = self
            .dead_queue
            .drain(..)
            .filter(|(b, i, c)| !(b == broker && i == instance && *c < connection))
            .collect();
    }
}

impl Default for PresenceGate {
    fn default() -> Self {
        Self::new()
    }
}

// ---------- transmitter admission (Etapa 3, 1.2): owner-arbitrated slots ----------
//
// The seam below (`TransmitterArbiter`/`AdmissionGate`) is the unsigned core
// pinned by the 1.1 tests: pure grant arithmetic over an injected clock.
// Production never exposes it bare. The owner's relay wraps it in
// `OwnerAdmission`, which (a) signs every emitted decision with the owner's
// private key (the room token only encrypts; it cannot authenticate the
// owner), (b) verifies each participant request/renew/release against the
// requester's own key before touching the arbiter, (c) persists the current
// grants BEFORE emitting any of them, and (d) quarantines a restarted epoch:
// grants seeded from the persisted snapshot keep their slots blocked until
// their own expiry plus a clock-margin, and the previous epoch can never be
// renewed by the new one. Clients additionally stop at a conservative local
// monotonic deadline taken at receipt, so retention, duplication or
// reordering of a signed grant cannot extend its life.

pub(crate) const MAX_TRANSMITTER_SLOTS: usize = 4;
/// Lifetime of one admission grant. Renewals reuse the same attempt with a
/// higher revision and a fresh expiry inside this bound.
pub(crate) const ADMISSION_TTL_SECS: u64 = 90;
/// Extra clock-skew margin a restarted owner waits past the last seeded
/// grant's expiry before emitting anything new (and the most a client may
/// be ahead of the arbiter's clock when a signed expiry is accepted).
pub(crate) const ADMISSION_CLOCK_MARGIN_SECS: u64 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum TransmitterSource {
    Screen,
    Webcam,
}

impl TransmitterSource {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            TransmitterSource::Screen => "screen",
            TransmitterSource::Webcam => "webcam",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "screen" => Some(TransmitterSource::Screen),
            "webcam" => Some(TransmitterSource::Webcam),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AdmissionRequest {
    pub identity: String,
    pub attempt: String,
    pub source: TransmitterSource,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AdmissionGrant {
    pub identity: String,
    pub attempt: String,
    pub authority: String,
    pub revision: u64,
    pub expires_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AdmissionDecision {
    Waiting,
    Granted(AdmissionGrant),
    RoomFull,
}

/// One persisted arbiter entry: the issued grant plus the sources holding
/// its slot. Written before emission so a restarted owner can seed the
/// slots its previous epoch still had outstanding.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AdmissionGrantRecord {
    pub grant: AdmissionGrant,
    pub sources: Vec<TransmitterSource>,
}

#[derive(Clone)]
struct ArbiterEntry {
    grant: AdmissionGrant,
    sources: HashSet<TransmitterSource>,
}

/// The single admission authority of one room epoch. Serialized by the
/// caller's lock (the owner relay shares it behind one `Mutex`): concurrent
/// requests for the last slot are decided one at a time, peer any arrival
/// order. One slot per identity; screen+webcam of the same identity share
/// it until the last source releases or the grant expires unrenewed.
#[derive(Clone)]
pub(crate) struct TransmitterArbiter {
    authority: String,
    ttl_secs: u64,
    entries: BTreeMap<String, ArbiterEntry>,
    last_revision: BTreeMap<String, u64>,
    /// Wire-only correlation state (consulted solely by `request_wire`;
    /// the pure/local `request` path keeps its legacy semantics, so a
    /// local same-attempt re-admission after release still works):
    /// the attempt most recently accepted per identity, attempts a
    /// newer attempt superseded (or a release emptied), per-source
    /// release tombstones keyed `(identity, attempt, source)`, and the
    /// highest accepted monotonic window per `(identity, attempt)`.
    /// Tombstone/stale horizons are the grant's own expiry plus the
    /// fixed clock margin — beyond that a wire envelope can no longer
    /// pass the publisher's freshness check anyway.
    latest_attempt: BTreeMap<String, String>,
    stale_attempts: BTreeMap<(String, String), u64>,
    released_attempts: BTreeMap<(String, String, String), u64>,
    attempt_windows: BTreeMap<(String, String), u64>,
}

impl TransmitterArbiter {
    #[allow(dead_code)]
    pub(crate) fn new(authority: &str) -> Self {
        Self::with_ttl(authority, ADMISSION_TTL_SECS)
    }

    pub(crate) fn with_ttl(authority: &str, ttl_secs: u64) -> Self {
        Self {
            authority: authority.to_string(),
            ttl_secs,
            entries: BTreeMap::new(),
            last_revision: BTreeMap::new(),
            latest_attempt: BTreeMap::new(),
            stale_attempts: BTreeMap::new(),
            released_attempts: BTreeMap::new(),
            attempt_windows: BTreeMap::new(),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn authority(&self) -> &str {
        &self.authority
    }

    fn prune(&mut self, now: u64) {
        // Uma tentativa que expira sem release também fica bloqueada
        // no caminho de fio até `expires_at + margem`: a duplicada
        // assinada entregue tarde por outro broker (frescor do
        // envelope aceita até a margem) não pode reocupar a vaga
        // depois que uma sucessora assumiu e liberou. O registro
        // stale cai no mesmo horizonte, então o histórico não
        // cresce sem limite — só tentativas emitidas dentro da
        // janela de validade+entrega ficam retidas.
        let expired: Vec<AdmissionGrant> = self
            .entries
            .values()
            .filter(|e| now > e.grant.expires_at)
            .map(|e| e.grant.clone())
            .collect();
        self.entries.retain(|_, e| now <= e.grant.expires_at);
        for grant in &expired {
            self.mark_attempt_stale(grant);
        }
        self.stale_attempts.retain(|_, until| now <= *until);
        self.released_attempts.retain(|_, until| now <= *until);
        // A known window only matters while its attempt is latest or
        // still blocked as stale/released; afterwards it can lapse.
        let mut live: HashSet<(String, String)> = self
            .latest_attempt
            .iter()
            .map(|(identity, attempt)| (identity.clone(), attempt.clone()))
            .collect();
        live.extend(self.stale_attempts.keys().cloned());
        live.extend(
            self.released_attempts
                .keys()
                .map(|(identity, attempt, _)| (identity.clone(), attempt.clone())),
        );
        self.attempt_windows.retain(|key, _| live.contains(key));
    }

    /// Horizon of a wire tombstone/stale mark: the grant's signed
    /// expiry plus the fixed clock margin.
    fn wire_blocked_until(expires_at: u64) -> u64 {
        expires_at.saturating_add(ADMISSION_CLOCK_MARGIN_SECS)
    }

    fn mark_attempt_stale(&mut self, grant: &AdmissionGrant) {
        self.stale_attempts.insert(
            (grant.identity.clone(), grant.attempt.clone()),
            Self::wire_blocked_until(grant.expires_at),
        );
        if self.latest_attempt.get(&grant.identity) == Some(&grant.attempt) {
            self.latest_attempt.remove(&grant.identity);
        }
    }

    /// Next monotonic revision for one identity (kept across release and
    /// expiry, so a delayed grant of an older cycle can never look current).
    fn bump_revision(&mut self, identity: &str, at_least: u64) -> u64 {
        let slot = self.last_revision.entry(identity.to_string()).or_insert(0);
        *slot = (*slot).max(at_least).saturating_add(1);
        *slot
    }

    /// Fresh grant for `req` under this authority, or the identity's current
    /// grant when it already holds its slot. A new attempt from an identity
    /// that still holds the slot (restarted session, second source) reuses
    /// the slot with a fresh revision/expiry; a duplicate attempt returns
    /// the very same grant.
    pub(crate) fn request(
        &mut self,
        _broker: &str,
        req: &AdmissionRequest,
        now: u64,
    ) -> AdmissionDecision {
        self.prune(now);
        if self.entries.contains_key(&req.identity) {
            let current = self.entries.get(&req.identity).expect("present").clone();
            self.entries
                .get_mut(&req.identity)
                .expect("present")
                .sources
                .insert(req.source);
            if current.grant.attempt == req.attempt {
                return AdmissionDecision::Granted(current.grant);
            }
            // Legacy local path only: a newer attempt supersedes the
            // held one here (the wire path never reaches this branch
            // with a distinct attempt — see `request_wire`). The older
            // attempt becomes stale, so its delayed wire duplicates
            // can no longer overwrite this entry.
            self.mark_attempt_stale(&current.grant);
            self.latest_attempt
                .insert(req.identity.clone(), req.attempt.clone());
            self.stale_attempts
                .remove(&(req.identity.clone(), req.attempt.clone()));
            let revision = self.bump_revision(&req.identity, current.grant.revision);
            let entry = self.entries.get_mut(&req.identity).expect("present");
            entry.grant = AdmissionGrant {
                identity: req.identity.clone(),
                attempt: req.attempt.clone(),
                authority: self.authority.clone(),
                revision,
                expires_at: now.saturating_add(self.ttl_secs),
            };
            return AdmissionDecision::Granted(entry.grant.clone());
        }
        if self.entries.len() >= MAX_TRANSMITTER_SLOTS {
            return AdmissionDecision::RoomFull;
        }
        self.latest_attempt
            .insert(req.identity.clone(), req.attempt.clone());
        // O caminho local puro concede de novo (semântica legada):
        // a tentativa admitida agora deixa de contar como stale para
        // um refresh de fio posterior dentro desta concessão viva.
        self.stale_attempts
            .remove(&(req.identity.clone(), req.attempt.clone()));
        let revision = self.bump_revision(&req.identity, 0);
        let grant = AdmissionGrant {
            identity: req.identity.clone(),
            attempt: req.attempt.clone(),
            authority: self.authority.clone(),
            revision,
            expires_at: now.saturating_add(self.ttl_secs),
        };
        self.entries.insert(
            req.identity.clone(),
            ArbiterEntry {
                grant: grant.clone(),
                sources: HashSet::from([req.source]),
            },
        );
        AdmissionDecision::Granted(grant)
    }

    /// Wire-path request (`handle_admission`): the same pure decision,
    /// but correlated with the authenticated attempt ordering and the
    /// monotonic window of the burst being answered — the signals a
    /// duplicated broker delivery cannot forge past the identity
    /// signature. A request is refused (`Waiting`, i.e. emit nothing)
    /// when its `(identity, attempt, source)` was released (tombstone),
    /// when its attempt was superseded by a newer accepted attempt or
    /// seen before under a different latest attempt, or when its
    /// window reorders below the highest accepted window of the same
    /// attempt. A distinct attempt arriving while another attempt of
    /// the same identity holds the slot NEVER supersedes it here
    /// (`Waiting`, emit nothing), whatever its window: `window_seq`
    /// restarts in every new client process, so window order across
    /// attempts proves nothing about succession (an old attempt may
    /// carry window 50, a restarted successor window 1, and a second
    /// process presenting the same identity could carry any window at
    /// all). The active attempt is kept until its correlated release
    /// or expiry frees the slot; only then is a distinct attempt
    /// admitted. A never-before-seen old attempt delivered late by
    /// another broker therefore can neither replace the active grant
    /// nor block its renewal. Wall-clock timestamps never order
    /// distinct attempts here either. A same-burst duplicate delivered by
    /// another broker while the grant is held is a refresh: it returns
    /// the current grant unchanged. The pure legacy `request` above is
    /// untouched
    /// (including `RoomFull` when the room is full), and local
    /// re-admission with the same attempt keeps working through it;
    /// only the wire path is replay-blocked. When the room is full
    /// and the identity holds no entry, `RoomFull` still wins over the
    /// tombstone check, mirroring the pure path's legacy answer.
    pub(crate) fn request_wire(
        &mut self,
        broker: &str,
        req: &AdmissionRequest,
        now: u64,
        window: u64,
    ) -> AdmissionDecision {
        self.prune(now);
        let present = self.entries.contains_key(&req.identity);
        if !present && self.entries.len() >= MAX_TRANSMITTER_SLOTS {
            return AdmissionDecision::RoomFull;
        }
        let attempt_key = (req.identity.clone(), req.attempt.clone());
        if self.released_attempts.contains_key(&(
            req.identity.clone(),
            req.attempt.clone(),
            req.source.as_str().to_string(),
        )) {
            return AdmissionDecision::Waiting;
        }
        if self.stale_attempts.contains_key(&attempt_key) {
            return AdmissionDecision::Waiting;
        }
        if let Some(latest) = self.latest_attempt.get(&req.identity)
            && latest != &req.attempt
            && self.attempt_windows.contains_key(&attempt_key)
        {
            return AdmissionDecision::Waiting;
        }
        if window > 0
            && let Some(highest) = self.attempt_windows.get(&attempt_key)
            && window < *highest
        {
            return AdmissionDecision::Waiting;
        }
        // Distinct attempt, active slot held: always wait. No window
        // comparison can prove succession across attempts (the
        // sequence restarts per client process, and another process
        // may present the same identity), so the held attempt keeps
        // its grant — and its renewal — until the correlated release
        // or expiry frees the slot. The same attempt (either source)
        // falls through to the refresh below.
        if let Some(current) = self.entries.get(&req.identity)
            && current.grant.attempt != req.attempt
        {
            return AdmissionDecision::Waiting;
        }
        let decision = self.request(broker, req, now);
        if window > 0 && matches!(decision, AdmissionDecision::Granted(_)) {
            let highest = self.attempt_windows.entry(attempt_key).or_insert(0);
            *highest = (*highest).max(window);
        }
        decision
    }

    /// Correlated release (production path): frees the source only
    /// when the presented grant is EXACTLY the entry's current grant
    /// — same identity, attempt, authority epoch, revision and
    /// expiry (all fields of the signed grant). A delayed/duplicated
    /// release from an older attempt (or an older revision of the
    /// same attempt, already renewed) therefore frees nothing: the
    /// check and the removal happen together under the caller's lock,
    /// so a new attempt of the same device is never evicted by the
    /// old attempt's goodbye. Signature verification stays with the
    /// caller; this is the atomic match against live arbiter state.
    pub(crate) fn release_source_grant(
        &mut self,
        grant: &AdmissionGrant,
        source: TransmitterSource,
        now: u64,
    ) -> bool {
        self.prune(now);
        let (emptied, removed) = match self.entries.get_mut(&grant.identity) {
            Some(entry)
                if entry.grant.authority == grant.authority
                    && entry.grant.attempt == grant.attempt
                    && entry.grant.revision == grant.revision
                    && entry.grant.expires_at == grant.expires_at =>
            {
                let removed = entry.sources.remove(&source);
                (entry.sources.is_empty(), removed)
            }
            _ => return false,
        };
        if removed {
            // Wire tombstone for this exact (attempt, source): a
            // delayed duplicate delivered by another broker after the
            // release must not reoccupy the slot (see `request_wire`).
            self.released_attempts.insert(
                (
                    grant.identity.clone(),
                    grant.attempt.clone(),
                    source.as_str().to_string(),
                ),
                Self::wire_blocked_until(grant.expires_at),
            );
        }
        if emptied {
            self.entries.remove(&grant.identity);
            self.mark_attempt_stale(grant);
        }
        true
    }

    pub(crate) fn release_source(&mut self, identity: &str, source: TransmitterSource, now: u64) {
        self.prune(now);
        let mut released_grant: Option<AdmissionGrant> = None;
        let emptied = match self.entries.get_mut(identity) {
            Some(entry) => {
                if entry.sources.remove(&source) {
                    released_grant = Some(entry.grant.clone());
                }
                entry.sources.is_empty()
            }
            None => false,
        };
        if let Some(grant) = &released_grant {
            self.released_attempts.insert(
                (
                    identity.to_string(),
                    grant.attempt.clone(),
                    source.as_str().to_string(),
                ),
                Self::wire_blocked_until(grant.expires_at),
            );
        }
        if emptied {
            self.entries.remove(identity);
            if let Some(grant) = &released_grant {
                self.mark_attempt_stale(grant);
            }
        }
    }

    /// Extends the presented grant when it is the identity's current grant
    /// at the expiry boundary (`now <= expires_at`). A delayed duplicate
    /// renew of an already-superseded revision of the SAME attempt
    /// returns the current grant unchanged; a grant from another
    /// authority (previous epoch — including a seeded placeholder of
    /// that epoch, whose authority only matches the presented old
    /// grant, never this arbiter's), a different attempt, an invented
    /// higher revision, or an expired slot never renews. The authority
    /// and attempt checks run BEFORE any lower-revision handling, so a
    /// stale renew can never be answered with another attempt's grant.
    pub(crate) fn renew(&mut self, grant: &AdmissionGrant, now: u64) -> Option<AdmissionGrant> {
        self.prune(now);
        if grant.authority != self.authority {
            return None;
        }
        let current = self.entries.get(&grant.identity)?;
        if current.grant.attempt != grant.attempt {
            return None;
        }
        if current.grant.authority != self.authority {
            return None;
        }
        if grant.revision > current.grant.revision {
            return None;
        }
        if grant.revision < current.grant.revision {
            return Some(current.grant.clone());
        }
        let revision = self.bump_revision(&grant.identity, current.grant.revision);
        let entry = self.entries.get_mut(&grant.identity).expect("present");
        entry.grant.revision = revision;
        entry.grant.expires_at = now.saturating_add(self.ttl_secs);
        Some(entry.grant.clone())
    }

    #[allow(dead_code)]
    pub(crate) fn occupied(&self, now: u64) -> usize {
        self.entries
            .values()
            .filter(|e| now <= e.grant.expires_at)
            .count()
    }

    /// Current unexpired entries as persistable records (deterministic order).
    pub(crate) fn records(&self, now: u64) -> Vec<AdmissionGrantRecord> {
        self.entries
            .values()
            .filter(|e| now <= e.grant.expires_at)
            .map(|e| {
                let mut sources: Vec<TransmitterSource> = e.sources.iter().copied().collect();
                sources.sort_by_key(|s| s.as_str());
                AdmissionGrantRecord {
                    grant: e.grant.clone(),
                    sources,
                }
            })
            .collect()
    }

    /// Seeds slots a previous epoch had issued (persisted before emission)
    /// as occupied-but-not-renewable placeholders: their grants keep the
    /// identity's slot until their own expiry, and `renew` on them fails
    /// here because their authority differs from this arbiter's.
    pub(crate) fn seed(&mut self, records: &[AdmissionGrantRecord], now: u64) {
        for record in records {
            let grant = &record.grant;
            if now > grant.expires_at || grant.identity.is_empty() {
                continue;
            }
            let slot = self
                .last_revision
                .entry(grant.identity.clone())
                .or_insert(0);
            *slot = (*slot).max(grant.revision);
            if !self.entries.contains_key(&grant.identity) {
                self.latest_attempt
                    .insert(grant.identity.clone(), grant.attempt.clone());
            }
            self.entries
                .entry(grant.identity.clone())
                .or_insert(ArbiterEntry {
                    grant: grant.clone(),
                    sources: record.sources.iter().copied().collect(),
                });
        }
    }
}

/// Requester-side correlation: only a signed-then-verified grant for the
/// current attempt (checked by the caller) may be noted here. Presence
/// hints never reach this gate.
pub(crate) struct AdmissionGate {
    attempt: Option<String>,
    grant: Option<AdmissionGrant>,
    room_full: bool,
}

impl AdmissionGate {
    pub(crate) fn new() -> Self {
        Self {
            attempt: None,
            grant: None,
            room_full: false,
        }
    }

    pub(crate) fn begin_attempt(&mut self, attempt: &str) {
        self.attempt = Some(attempt.to_string());
        self.grant = None;
        self.room_full = false;
    }

    #[allow(dead_code)] // synthetic seam: production uses note_grant_authenticated
    pub(crate) fn note_grant(&mut self, _broker: &str, grant: &AdmissionGrant, now: u64) {
        // Synthetic seam (injected clocks in pure tests): the wall
        // expiry still filters here. The production path uses
        // `note_grant_authenticated`, which never consults the local
        // wall clock — only the signed duration anchored on the
        // monotonic deadline bounds a grant's life there.
        if now > grant.expires_at {
            return;
        }
        self.note_grant_authenticated(grant);
    }

    /// Production correlation: a signed-then-verified grant for the
    /// current attempt is recorded regardless of the local wall
    /// clock versus the owner's `expires_at`. Clock skew within (or
    /// beyond) the envelope tolerance must neither wait forever
    /// (client ahead past `expires_at`) nor drop the grant at the
    /// skewed wall expiry ahead of the authenticated monotonic
    /// renewal; the caller anchors that monotonic deadline from the
    /// signed duration (`expires_at - issued_at`) instead.
    pub(crate) fn note_grant_authenticated(&mut self, grant: &AdmissionGrant) {
        if self.attempt.as_deref() != Some(grant.attempt.as_str()) {
            return;
        }
        if let Some(current) = &self.grant
            && (grant.revision < current.revision
                || (grant.revision == current.revision
                    && current.identity == grant.identity
                    && current.authority == grant.authority))
        {
            return;
        }
        self.grant = Some(grant.clone());
    }

    /// The grant recorded for the current attempt, with no wall-clock
    /// expiry applied (the production decision is monotonic-only;
    /// `decision(now)` remains the synthetic seam above).
    pub(crate) fn current_grant(&self) -> Option<AdmissionGrant> {
        self.grant.clone()
    }

    pub(crate) fn has_room_full(&self) -> bool {
        self.room_full
    }

    pub(crate) fn note_room_full(&mut self, _broker: &str, attempt: &str, _now: u64) {
        if self.attempt.as_deref() == Some(attempt) {
            self.room_full = true;
        }
    }

    #[allow(dead_code)] // synthetic seam: production derives from the monotonic deadline
    pub(crate) fn decision(&self, now: u64) -> AdmissionDecision {
        if let Some(grant) = &self.grant
            && now <= grant.expires_at
        {
            return AdmissionDecision::Granted(grant.clone());
        }
        if self.room_full {
            return AdmissionDecision::RoomFull;
        }
        AdmissionDecision::Waiting
    }
}

impl Default for AdmissionGate {
    fn default() -> Self {
        Self::new()
    }
}

// ---------- admission signatures (p256 ECDSA over SHA-256) ----------
//
// The room token AES-encrypts every envelope, but every participant holds
// that token, so encryption cannot prove the owner issued a grant. Grants
// and refusals are therefore signed with the owner's private key (kept only
// in the local config, never in an invite); invites carry the public key as
// the optional fragment field `k=` so a transmitter can verify the anchor
// it was given. Legacy links without `k=` still watch as before; they
// simply cannot admit a transmitter. Each transmitter likewise signs its
// requests/renewals/releases with its own keypair, whose public key IS its
// identity, so a participant cannot renew, release or capture another
// identity's slot.

pub(crate) type SigningKey = p256::ecdsa::SigningKey;

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

pub(crate) fn new_signing_key() -> SigningKey {
    loop {
        let scalar: [u8; 32] = rand::random();
        if let Ok(key) = SigningKey::from_slice(&scalar) {
            return key;
        }
    }
}

pub(crate) fn signing_key_from_hex(s: &str) -> Option<SigningKey> {
    let bytes = hex_decode(s.trim())?;
    SigningKey::from_slice(&bytes).ok()
}

pub(crate) fn signing_key_hex(key: &SigningKey) -> String {
    hex(&key.to_bytes())
}

pub(crate) fn valid_signing_key_hex(s: &str) -> bool {
    signing_key_from_hex(s).is_some()
}

pub(crate) fn pubkey_hex(key: &SigningKey) -> String {
    hex(key.verifying_key().to_sec1_point(true).as_bytes())
}

pub(crate) fn pubkey_hex_from_private_hex(s: &str) -> Option<String> {
    signing_key_from_hex(s).map(|key| pubkey_hex(&key))
}

fn verifying_key_from_hex(s: &str) -> Option<p256::ecdsa::VerifyingKey> {
    let bytes = hex_decode(s.trim())?;
    p256::ecdsa::VerifyingKey::from_sec1_bytes(&bytes).ok()
}

pub(crate) fn valid_pubkey_hex(s: &str) -> bool {
    verifying_key_from_hex(s).is_some()
}

fn sign_hex(key: &SigningKey, message: &str) -> String {
    use p256::ecdsa::signature::Signer as _;
    let signature: p256::ecdsa::Signature = key.sign(message.as_bytes());
    hex(&signature.to_bytes())
}

fn verify_hex(pubhex: &str, message: &str, signature_hex: &str) -> bool {
    use p256::ecdsa::signature::Verifier as _;
    let Some(vk) = verifying_key_from_hex(pubhex) else {
        return false;
    };
    let Some(bytes) = hex_decode(signature_hex.trim()) else {
        return false;
    };
    let Ok(signature) = p256::ecdsa::Signature::from_slice(&bytes) else {
        return false;
    };
    vk.verify(message.as_bytes(), &signature).is_ok()
}

pub(crate) fn grant_signing_message(room: &str, grant: &AdmissionGrant) -> String {
    format!(
        "instscreen-adm-v1|grant|{room}|{}|{}|{}|{}|{}",
        grant.authority, grant.attempt, grant.identity, grant.revision, grant.expires_at
    )
}

pub(crate) fn room_full_signing_message(
    room: &str,
    authority: &str,
    attempt: &str,
    identity: &str,
) -> String {
    format!("instscreen-adm-v1|full|{room}|{authority}|{attempt}|{identity}")
}

pub(crate) fn deny_signing_message(
    room: &str,
    authority: &str,
    attempt: &str,
    identity: &str,
    revision: u64,
    expires_at: u64,
) -> String {
    format!(
        "instscreen-adm-v1|deny|{room}|{authority}|{attempt}|{identity}|{revision}|{expires_at}"
    )
}

pub(crate) fn request_signing_message(room: &str, req: &AdmissionRequest, ts: u64) -> String {
    format!(
        "instscreen-adm-req-v1|{room}|{}|{}|{}|{ts}",
        req.attempt,
        req.identity,
        req.source.as_str()
    )
}

pub(crate) fn renew_signing_message(room: &str, grant: &AdmissionGrant, ts: u64) -> String {
    format!(
        "instscreen-adm-ren-v1|{room}|{}|{}|{}|{}|{}|{ts}",
        grant.authority, grant.attempt, grant.identity, grant.revision, grant.expires_at
    )
}

#[allow(dead_code)] // legacy shape kept for reference; production releases are grant-correlated (v2)
pub(crate) fn release_signing_message(
    room: &str,
    identity: &str,
    source: TransmitterSource,
    ts: u64,
) -> String {
    format!(
        "instscreen-adm-rel-v1|{room}|{identity}|{}|{ts}",
        source.as_str()
    )
}

// Correlated variants (blocker fix): every production request, renewal
// and release binds a requester nonce + monotonic window (request/
// renew) or the full grant (release: attempt, authority epoch,
// revision, expiry), so a captured or delayed message can neither
// extend a grant nor free a newer attempt's slot. The v1 shapes above
// stay as the legacy fallback only.

pub(crate) fn request_signing_message2(
    room: &str,
    req: &AdmissionRequest,
    ts: u64,
    nonce: &str,
    window: u64,
) -> String {
    format!(
        "instscreen-adm-req-v2|{room}|{}|{}|{}|{ts}|{window}|{nonce}",
        req.attempt,
        req.identity,
        req.source.as_str()
    )
}

pub(crate) fn renew_signing_message2(
    room: &str,
    grant: &AdmissionGrant,
    ts: u64,
    nonce: &str,
    window: u64,
) -> String {
    format!(
        "instscreen-adm-ren-v2|{room}|{}|{}|{}|{}|{}|{ts}|{window}|{nonce}",
        grant.authority, grant.attempt, grant.identity, grant.revision, grant.expires_at
    )
}

pub(crate) fn release_signing_message2(
    room: &str,
    grant: &AdmissionGrant,
    source: TransmitterSource,
    ts: u64,
) -> String {
    format!(
        "instscreen-adm-rel-v2|{room}|{}|{}|{}|{}|{}|{}|{ts}",
        grant.authority,
        grant.attempt,
        grant.identity,
        grant.revision,
        grant.expires_at,
        source.as_str()
    )
}

/// Owner emission attestation: binds one grant issuance/renewal to the
/// requester's nonce + monotonic window and to the issuance instant,
/// so the client can anchor a conservative monotonic deadline of
/// `expires_at - issued_at` (signed duration) minus a fixed 2 s margin
/// at FIRST receipt — independent of the client's wall clock, and
/// never extended by a duplicate, a reordered older emission (its
/// window was superseded/consumed), or a replayed envelope.
pub(crate) fn emission_signing_message(
    room: &str,
    grant: &AdmissionGrant,
    issued_at: u64,
    nonce: &str,
    window: u64,
) -> String {
    format!(
        "instscreen-adm-emit-v1|grant|{room}|{}|{}|{}|{}|{}|{issued_at}|{window}|{nonce}",
        grant.authority, grant.attempt, grant.identity, grant.revision, grant.expires_at
    )
}

pub(crate) fn full_emission_signing_message(
    room: &str,
    authority: &str,
    attempt: &str,
    identity: &str,
    issued_at: u64,
    nonce: &str,
    window: u64,
) -> String {
    format!(
        "instscreen-adm-emit-v1|full|{room}|{authority}|{attempt}|{identity}|{issued_at}|{window}|{nonce}"
    )
}

pub(crate) fn deny_emission_signing_message(
    room: &str,
    grant: &AdmissionGrant,
    issued_at: u64,
    nonce: &str,
    window: u64,
) -> String {
    format!(
        "instscreen-adm-emit-v1|deny|{room}|{}|{}|{}|{}|{}|{issued_at}|{window}|{nonce}",
        grant.authority, grant.attempt, grant.identity, grant.revision, grant.expires_at
    )
}

pub(crate) fn sign_grant(key: &SigningKey, room: &str, grant: &AdmissionGrant) -> String {
    sign_hex(key, &grant_signing_message(room, grant))
}

pub(crate) fn verify_grant_signature(
    pubhex: &str,
    room: &str,
    grant: &AdmissionGrant,
    signature_hex: &str,
) -> bool {
    verify_hex(pubhex, &grant_signing_message(room, grant), signature_hex)
}

pub(crate) fn sign_room_full(
    key: &SigningKey,
    room: &str,
    authority: &str,
    attempt: &str,
    identity: &str,
) -> String {
    sign_hex(
        key,
        &room_full_signing_message(room, authority, attempt, identity),
    )
}

pub(crate) fn verify_room_full_signature(
    pubhex: &str,
    room: &str,
    authority: &str,
    attempt: &str,
    identity: &str,
    signature_hex: &str,
) -> bool {
    verify_hex(
        pubhex,
        &room_full_signing_message(room, authority, attempt, identity),
        signature_hex,
    )
}

/// Links extra fields on `RelayConfig`: the signed invite carries the
/// owner's public key in the fragment (`&k=<pubhex>`). Plain `link` keeps
/// the legacy shape exactly.
impl RelayConfig {
    pub fn link_with_pubkey(&self, room: &Room, pubhex: &str) -> String {
        format!(
            "{INVITE_PREFIX}sala/{}#t={}&k={}",
            room.id, room.token, pubhex
        )
    }
}

/// Parses a joinable invite for a would-be transmitter: room pair plus the
/// owner public-key anchor (`k=`), which legacy watch-only links lack.
pub(crate) fn parse_join_link(link: &str) -> Result<(Room, String)> {
    let link = link.trim();
    if link.is_empty() || link.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("Link inválido.");
    }
    let (base, frag) = link
        .split_once('#')
        .context("Esse link não parece do instScreen (falta o código da sala).")?;
    let canonical = "instscreen://sala/";
    let mut token: Option<&str> = None;
    let mut anchor: Option<&str> = None;
    for field in frag.split('&') {
        if let Some(t) = field.strip_prefix("t=") {
            if token.is_some() {
                bail!("Link inválido.");
            }
            token = Some(t);
        } else if let Some(k) = field.strip_prefix("k=") {
            if anchor.is_some() {
                bail!("Link inválido.");
            }
            anchor = Some(k);
        }
    }
    let token = token
        .filter(|t| !t.is_empty())
        .context("Link incompleto: falta o código da sala.")?;
    let anchor = anchor
        .filter(|k| valid_pubkey_hex(k))
        .context("Link sem a âncora do dono (k=): não dá para verificar a admissão. Peça um link novo para quem transmite.")?;
    let room_id = if base.len() >= canonical.len()
        && base[..canonical.len()].eq_ignore_ascii_case(canonical)
    {
        let id = &base[canonical.len()..];
        if id.is_empty() || id.contains('/') || id.contains('?') {
            bail!("Link inválido.");
        }
        id.to_string()
    } else {
        frag.split('&')
            .find_map(|p| p.strip_prefix("s="))
            .filter(|s| !s.is_empty())
            .context("Link incompleto: falta o código da sala.")?
            .to_string()
    };
    Ok((
        Room {
            id: room_id,
            token: token.to_string(),
        },
        anchor.to_string(),
    ))
}

/// Per-transmitter presence topic: stable per (token, identity), opaque to
/// broker observers like the room presence topic.
pub(crate) fn topic_transmitter_presence(token: &str, identity: &str) -> String {
    let h = Sha256::digest(format!("instscreen-v2-txpresence:{token}:{identity}").as_bytes());
    format!("instscreen/v2/{}/p", hex(&h[..8]))
}

/// Wildcard every room-presence topic shares (`instscreen/v2/<tag>/p`):
/// the owner's room-presence topic and each joiner transmitter's
/// per-identity topic both match. A discovery subscription opens each
/// publish with the room key and the publish's own topic as AAD, so
/// only notices sealed for THIS room pass — other rooms' publishes on
/// the wildcard never open and are dropped before they can group.
pub(crate) const PRESENCE_WILDCARD: &str = "instscreen/v2/+/p";

/// Grouping key of the room owner in an [`OriginRegistry`]: the owner
/// publishes from an ephemeral per-epoch instance id, so all owner
/// epochs group under one slot (a restart supersedes the previous
/// epoch's entry instead of leaving a phantom second owner).
pub(crate) const OWNER_ORIGIN_KEY: &str = "owner";

/// One discovered transmitter origin of a room (etapa 3, 2.2): the
/// owner (grouped under [`OWNER_ORIGIN_KEY`]) or one joiner identity
/// (its public key). `identity` is the sealed notice's instance. A
/// notice grants nothing by itself — presence is discovery only;
/// media still requires a direct offer the origin admits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredOrigin {
    pub key: String,
    pub identity: String,
    pub owner: bool,
    pub live: bool,
    pub expires_at: u64,
    pub revision: u64,
    pub connection: u64,
}

/// Host topic an offer to this origin must be published on: the
/// owner's v2 host topic, or the joiner's demarcated transmitter
/// host topic derived from its identity. Computed for the signaling
/// day at offer time (topics rotate daily).
pub(crate) fn origin_host_topic(token: &str, day: u64, owner: bool, identity: &str) -> String {
    if owner {
        topic_host_v2(token, day)
    } else {
        topic_transmitter_host_v2(token, day, identity)
    }
}

/// Deduplicated, expiring registry of one room's transmitter origins,
/// fed from every broker at once (the same notice arriving retained
/// and live on several brokers collapses to ONE entry). Pure policy
/// over a caller-supplied `now` (epoch seconds): a notice is accepted
/// only while unexpired and at least as new as the entry it would
/// replace (presence order key: epoch, revision, instance); an
/// offline/Will tombstones its (origin, connection) generation so a
/// delayed duplicate can never resurrect it; expired entries purge on
/// read. `Online` notices register the origin as known-but-not-live:
/// discovery records them, media offers go only to `live` origins.
#[derive(Default)]
pub(crate) struct OriginRegistry {
    by_key: std::collections::BTreeMap<String, DiscoveredOrigin>,
    dead: std::collections::HashMap<String, u64>,
}

impl OriginRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn key_for(owner: bool, instance: &str) -> String {
        if owner {
            OWNER_ORIGIN_KEY.to_string()
        } else {
            instance.to_string()
        }
    }

    /// Applies one authenticated notice. Returns true when the stored
    /// entry changed (new origin, or a strictly newer notice won).
    pub(crate) fn note(&mut self, owner: bool, notice: &PresenceNotice, now: u64) -> bool {
        if now > notice.expires_at {
            return false;
        }
        let key = Self::key_for(owner, &notice.instance);
        if self.dead.get(&key).is_some_and(|&c| notice.connection <= c) {
            return false;
        }
        let fresh = DiscoveredOrigin {
            key: key.clone(),
            identity: notice.instance.clone(),
            owner,
            live: notice.kind == PresenceKind::Live,
            expires_at: notice.expires_at,
            revision: notice.revision,
            connection: notice.connection,
        };
        match self.by_key.get(&key) {
            Some(old)
                if Self::is_current(old, now)
                    && presence_order_key(notice) < presence_order_key(&old_notice(old)) =>
            {
                false
            }
            Some(old) if old.identity == fresh.identity && old.revision == fresh.revision => {
                // Renewal/duplicate of the same notice: only a later
                // expiry moves the entry (idempotent across brokers).
                if fresh.expires_at <= old.expires_at && fresh.live == old.live {
                    return false;
                }
                let entry = self.by_key.get_mut(&key).expect("checked above");
                entry.expires_at = entry.expires_at.max(fresh.expires_at);
                entry.live = entry.live || fresh.live;
                entry.connection = fresh.connection;
                true
            }
            _ => {
                self.by_key.insert(key, fresh);
                true
            }
        }
    }

    fn is_current(entry: &DiscoveredOrigin, now: u64) -> bool {
        now <= entry.expires_at
    }

    /// A Will / graceful-offline for one (origin, connection): removes
    /// the entry only when it still carries that exact generation and
    /// tombstones the generation against delayed duplicates. Returns
    /// true when an entry was removed.
    pub(crate) fn note_offline(&mut self, owner: bool, instance: &str, connection: u64) -> bool {
        let key = Self::key_for(owner, instance);
        let dead = self.dead.entry(key.clone()).or_insert(connection);
        *dead = (*dead).max(connection);
        match self.by_key.get(&key) {
            Some(e) if e.identity == instance && e.connection == connection => {
                self.by_key.remove(&key);
                true
            }
            _ => false,
        }
    }

    /// Drops every entry whose sealed lifetime has passed at `now`.
    pub(crate) fn purge(&mut self, now: u64) {
        self.by_key.retain(|_, e| now <= e.expires_at);
    }

    /// Every unexpired discovered origin, owner first, then by
    /// identity — the grouping order the viewer lays cells out in.
    pub(crate) fn origins(&mut self, now: u64) -> Vec<DiscoveredOrigin> {
        self.purge(now);
        let mut out: Vec<DiscoveredOrigin> = self.by_key.values().cloned().collect();
        out.sort_by(|a, b| {
            b.owner
                .cmp(&a.owner)
                .then_with(|| a.identity.cmp(&b.identity))
        });
        out
    }

    /// Unexpired origins currently announcing `Live` — the only ones
    /// an offer may be sent to. Presence alone still grants no media:
    /// the origin's hub admits or refuses the offer itself.
    pub(crate) fn live_origins(&mut self, now: u64) -> Vec<DiscoveredOrigin> {
        self.origins(now).into_iter().filter(|o| o.live).collect()
    }
}

fn old_notice(entry: &DiscoveredOrigin) -> PresenceNotice {
    PresenceNotice {
        instance: entry.identity.clone(),
        connection: entry.connection,
        revision: entry.revision,
        kind: if entry.live {
            PresenceKind::Live
        } else {
            PresenceKind::Online
        },
        expires_at: entry.expires_at,
    }
}

/// Long-lived per-room origin discovery (etapa 3, 2.2): one thread per
/// broker subscribes the presence wildcard and feeds the shared
/// [`OriginRegistry`] with every notice this room's key opens
/// (owner + joiner transmitters), reconnecting on dropout until
/// stopped. Retained notices seed the registry at subscribe time, so
/// already-live origins appear without waiting for a renewal.
/// Dropping the handle stops the threads (they notice within a read
/// timeout and exit; nothing joins them on the UI thread).
pub(crate) struct OriginDiscovery {
    pub registry: Arc<Mutex<OriginRegistry>>,
    stop: Arc<AtomicBool>,
}

impl OriginDiscovery {
    pub(crate) fn start(brokers: &[String], token: &str) -> Self {
        Self::start_with_plan(BrokerPlan::from_configured(brokers).routes(), token)
    }

    fn start_with_plan(routes: Vec<String>, token: &str) -> Self {
        let registry = Arc::new(Mutex::new(OriginRegistry::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let owner_topic = topic_presence(token);
        for broker in routes {
            let (registry, stop, token, owner_topic, broker) = (
                registry.clone(),
                stop.clone(),
                token.to_string(),
                owner_topic.clone(),
                broker.clone(),
            );
            std::thread::Builder::new()
                .name("instscreen-discover".into())
                .spawn(move || {
                    let key = key_for(&token);
                    while !stop.load(Relaxed) {
                        let mut conn = match Conn::open(&broker, &[PRESENCE_WILDCARD.to_string()]) {
                            Ok(c) => c,
                            Err(_) => {
                                // Reconnect cadence without ever
                                // blocking shutdown for long.
                                let until = Instant::now() + Duration::from_secs(2);
                                while !stop.load(Relaxed) && Instant::now() < until {
                                    std::thread::sleep(Duration::from_millis(100));
                                }
                                continue;
                            }
                        };
                        loop {
                            if stop.load(Relaxed) {
                                return;
                            }
                            match conn.read_packet() {
                                Ok(Some((3, flags, body))) => {
                                    let Some((topic, payload)) = mqtt_parse_publish(flags, &body)
                                    else {
                                        continue;
                                    };
                                    let Some((notice, will, offline)) =
                                        open_presence_notice(&key, &topic, &payload)
                                    else {
                                        continue;
                                    };
                                    let owner = topic == owner_topic;
                                    let mut reg = registry.lock().unwrap();
                                    if will || offline {
                                        reg.note_offline(
                                            owner,
                                            &notice.instance,
                                            notice.connection,
                                        );
                                    } else {
                                        reg.note(owner, &notice, now_secs());
                                    }
                                }
                                Ok(_) => {}
                                Err(_) => break,
                            }
                        }
                    }
                })
                .expect("spawn origin discovery thread");
        }
        Self { registry, stop }
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Relaxed);
    }
}

impl Drop for OriginDiscovery {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Production admission authority of one owner epoch: wraps the arbiter
/// with signing, persist-before-emit and restart quarantine. `Pending`
/// means "emit nothing" (quarantined, or the snapshot could not be
/// persisted); the requester simply keeps waiting.
pub(crate) type AdmissionPersist = Arc<dyn Fn(&[AdmissionGrantRecord]) -> Result<()> + Send + Sync>;

pub(crate) struct OwnerAdmissionConfig {
    pub signer: Option<SigningKey>,
    pub seeded: Vec<AdmissionGrantRecord>,
    /// Explicit quarantine floor (epoch seconds): issuance stays
    /// `Pending` until this instant even when no seeded grant implies
    /// it — used when a persisted snapshot cannot prove the room empty
    /// (missing after initialization, corrupt, unreadable), so the
    /// floor is the maximum grant validity plus clock margin. `0`
    /// means no explicit floor.
    pub blocked_until: u64,
    pub persist: Option<AdmissionPersist>,
    pub ttl_secs: u64,
    pub clock_margin_secs: u64,
}

impl OwnerAdmissionConfig {
    pub(crate) fn ephemeral() -> Self {
        Self {
            signer: None,
            seeded: Vec::new(),
            blocked_until: 0,
            persist: None,
            ttl_secs: ADMISSION_TTL_SECS,
            clock_margin_secs: ADMISSION_CLOCK_MARGIN_SECS,
        }
    }
}

#[derive(Debug)]
pub(crate) enum AdmissionOutcome {
    Pending,
    Decision(AdmissionDecision),
}

pub(crate) struct OwnerAdmission {
    room_id: String,
    epoch: String,
    signer: SigningKey,
    pubhex: String,
    arbiter: Mutex<TransmitterArbiter>,
    blocked_until: u64,
    /// The previous epoch had this very owner transmitting: only this
    /// process can hold that slot, so taking it back exceeds no cap and
    /// does not wait out the quarantine that protects other people's.
    own_slot: bool,
    /// Other people's seeded grants: kept in every snapshot written
    /// during the quarantine, so a second restart still respects them.
    foreign_seeds: Vec<AdmissionGrantRecord>,
    persist: Option<AdmissionPersist>,
    ttl_secs: u64,
    /// In-life epoch-seconds clock (production: wall time at install
    /// plus monotonic elapsed — see `install_monotonic_life_clock`).
    /// When set, every in-life slot decision (prune, revoke, renew,
    /// quarantine, occupancy) reads THIS clock instead of the wall
    /// `now` callers pass in, so a forward wall-clock jump cannot
    /// expire live 90 s grants early and reuse their slots while
    /// the holders still run on their monotonic deadlines. The
    /// `now` arguments keep their meaning for authorities without
    /// a life clock (tests inject them directly) and for the
    /// construction-time snapshot seeding, which stays on the wall
    /// clock across restarts.
    life_clock: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
}

impl OwnerAdmission {
    pub(crate) fn new(room_id: &str, epoch: String, cfg: OwnerAdmissionConfig, now: u64) -> Self {
        let signer = cfg.signer.unwrap_or_else(new_signing_key);
        let pubhex = pubkey_hex(&signer);
        let mut arbiter = TransmitterArbiter::with_ttl(&epoch, cfg.ttl_secs);
        arbiter.seed(&cfg.seeded, now);
        // An unproven snapshot (explicit floor) frees nobody, owner included.
        let own_slot =
            cfg.blocked_until <= now && cfg.seeded.iter().any(|r| r.grant.identity == pubhex);
        let mut foreign_seeds = cfg.seeded;
        if own_slot {
            // The previous epoch's placeholder can never be renewed: drop it
            // so the owner draws a fresh grant (its revision stays monotonic).
            arbiter.entries.remove(&pubhex);
            foreign_seeds.retain(|r| r.grant.identity != pubhex);
        }
        // Quarantine floor from EVERY other seeded grant, computed before
        // any `now` filter: a grant already expired by this epoch's
        // local clock can still be live for a peer whose clock lags
        // (the previous epoch's clock may also have run ahead), so
        // filtering by `now` first would shorten the quarantine
        // below `expires_at + clock_margin`. Grants long expired
        // need no special case: their floor is simply in the past.
        // Piso a partir do instante do restart quando TODA concessão
        // semeada já venceu na parede: um salto de parede (+300s) ou
        // uma suspensão durante a vida não move o relógio de vida
        // (âncora monotônica boa), então `expires_at` persistido pode
        // estar no passado da parede com os titulares ainda vivos
        // no prazo monotônico deles — inclusive com salto depois da
        // última emissão. Nesse caso a parede não prova morte:
        // nenhum grant novo antes de restart + TTL máximo + margem.
        // Se a última expiração semeada ainda está no futuro da
        // parede, o salto ocorrido está limitado por ela e
        // `expires_at + margem` já cobre os prazos monotônicos.
        let restart_floor = match foreign_seeds.iter().map(|r| r.grant.expires_at).max() {
            Some(latest) if latest <= now => now
                .saturating_add(cfg.ttl_secs)
                .saturating_add(cfg.clock_margin_secs),
            _ => 0,
        };
        let blocked_until = foreign_seeds
            .iter()
            .map(|r| r.grant.expires_at.saturating_add(cfg.clock_margin_secs))
            .max()
            .unwrap_or(0)
            .max(cfg.blocked_until)
            .max(restart_floor);
        let ttl_secs = cfg.ttl_secs;
        Self {
            room_id: room_id.to_string(),
            epoch,
            signer,
            pubhex,
            arbiter: Mutex::new(arbiter),
            blocked_until,
            own_slot,
            foreign_seeds,
            persist: cfg.persist,
            ttl_secs,
            life_clock: None,
        }
    }

    /// Installs the in-life clock every slot decision will read
    /// (tests inject a controlled clock here; production uses
    /// `install_monotonic_life_clock`).
    pub(crate) fn set_life_clock(&mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) {
        self.life_clock = Some(clock);
    }

    /// Production life clock: the wall-clock reading at install plus
    /// monotonic elapsed since install. It starts aligned with the
    /// wall clock (so signed expiries and emission `issued_at` stay
    /// comparable) and then advances only monotonically — a wall
    /// jump in either direction never stretches or shrinks a live
    /// grant's remaining life, matching the holders' own anchored
    /// monotonic deadlines. A restart discards the anchor and the
    /// next authority seeds from the wall clock again, as before.
    pub(crate) fn install_monotonic_life_clock(&mut self) {
        let base_wall = now_secs();
        let base_mono = Instant::now();
        self.set_life_clock(Arc::new(move || {
            base_wall.saturating_add(base_mono.elapsed().as_secs())
        }));
    }

    /// The installed life clock, when any.
    pub(crate) fn life_clock_handle(&self) -> Option<Arc<dyn Fn() -> u64 + Send + Sync>> {
        self.life_clock.clone()
    }

    /// Effective in-life `now`: the life clock when installed, else
    /// the caller-supplied `now` (wall in production paths that never
    /// installed one, a controlled fake in tests).
    fn effective_now(&self, now: u64) -> u64 {
        match &self.life_clock {
            Some(clock) => clock(),
            None => now,
        }
    }

    /// Current epoch second on this authority's in-life clock (the
    /// wall clock when no life clock is installed). Emission
    /// attestations must use this — never a raw wall reading — so
    /// `expires_at - issued_at` stays the signed TTL the life clock
    /// actually granted, even under a wall jump.
    pub(crate) fn epoch_now(&self) -> u64 {
        self.effective_now(now_secs())
    }

    pub(crate) fn pubhex(&self) -> &str {
        &self.pubhex
    }

    pub(crate) fn epoch(&self) -> &str {
        &self.epoch
    }

    #[allow(dead_code)]
    pub(crate) fn blocked_until(&self) -> u64 {
        self.blocked_until
    }

    pub(crate) fn quarantined(&self, now: u64) -> bool {
        self.effective_now(now) < self.blocked_until
    }

    #[allow(dead_code)]
    pub(crate) fn occupied(&self, now: u64) -> usize {
        let now = self.effective_now(now);
        self.arbiter.lock().unwrap().occupied(now)
    }

    /// Whether `identity` must still wait for the previous epoch's grants.
    fn held_back(&self, identity: &str, now: u64) -> bool {
        self.quarantined(now) && !(self.own_slot && identity == self.pubhex)
    }

    fn persist(&self, records: &[AdmissionGrantRecord], now: u64) -> Result<()> {
        let Some(p) = &self.persist else {
            return Ok(());
        };
        let mut all = records.to_vec();
        if self.quarantined(now) {
            for seed in &self.foreign_seeds {
                if !all.iter().any(|r| r.grant.identity == seed.grant.identity) {
                    all.push(seed.clone());
                }
            }
        }
        p(&all)
    }

    pub(crate) fn request(
        &self,
        broker: &str,
        req: &AdmissionRequest,
        now: u64,
    ) -> AdmissionOutcome {
        let now = self.effective_now(now);
        if self.held_back(&req.identity, now) {
            return AdmissionOutcome::Pending;
        }
        let mut arbiter = self.arbiter.lock().unwrap();
        let backup = arbiter.clone();
        let before = arbiter.records(now);
        let decision = arbiter.request(broker, req, now);
        if matches!(decision, AdmissionDecision::Granted(_)) {
            let after = arbiter.records(now);
            if after != before && self.persist(&after, now).is_err() {
                *arbiter = backup;
                return AdmissionOutcome::Pending;
            }
        }
        AdmissionOutcome::Decision(decision)
    }

    /// Wire-path request (authenticated envelope carrying its
    /// monotonic window): same persist-before-emit discipline as
    /// `request`, decided by the arbiter's replay-correlated
    /// `request_wire` instead of the pure local path.
    pub(crate) fn request_wire(
        &self,
        broker: &str,
        req: &AdmissionRequest,
        now: u64,
        window: u64,
    ) -> AdmissionOutcome {
        let now = self.effective_now(now);
        if self.quarantined(now) {
            return AdmissionOutcome::Pending;
        }
        let mut arbiter = self.arbiter.lock().unwrap();
        let backup = arbiter.clone();
        let before = arbiter.records(now);
        let decision = arbiter.request_wire(broker, req, now, window);
        if matches!(decision, AdmissionDecision::Granted(_)) {
            let after = arbiter.records(now);
            if after != before && self.persist(&after, now).is_err() {
                *arbiter = backup;
                return AdmissionOutcome::Pending;
            }
        }
        AdmissionOutcome::Decision(decision)
    }

    pub(crate) fn renew(&self, grant: &AdmissionGrant, now: u64) -> AdmissionOutcome {
        let now = self.effective_now(now);
        if self.held_back(&grant.identity, now) {
            return AdmissionOutcome::Pending;
        }
        let mut arbiter = self.arbiter.lock().unwrap();
        let backup = arbiter.clone();
        let before = arbiter.records(now);
        match arbiter.renew(grant, now) {
            Some(renewed) => {
                let after = arbiter.records(now);
                if after != before && self.persist(&after, now).is_err() {
                    *arbiter = backup;
                    return AdmissionOutcome::Pending;
                }
                AdmissionOutcome::Decision(AdmissionDecision::Granted(renewed))
            }
            None => AdmissionOutcome::Decision(AdmissionDecision::Waiting),
        }
    }

    #[allow(dead_code)] // legacy identity-only release; production uses release_grant
    pub(crate) fn release(&self, identity: &str, source: TransmitterSource, now: u64) {
        let now = self.effective_now(now);
        let mut arbiter = self.arbiter.lock().unwrap();
        let before = arbiter.records(now);
        arbiter.release_source(identity, source, now);
        let after = arbiter.records(now);
        if after != before {
            let _ = self.persist(&after, now);
        }
    }

    /// Grant-correlated release: the exact-match check against the
    /// live entry runs under the arbiter lock in the same critical
    /// section as the removal — a stale attempt/revision release
    /// frees nothing even though the caller may legitimately have
    /// received that older grant earlier.
    pub(crate) fn release_grant(
        &self,
        grant: &AdmissionGrant,
        source: TransmitterSource,
        now: u64,
    ) -> bool {
        let now = self.effective_now(now);
        let mut arbiter = self.arbiter.lock().unwrap();
        let before = arbiter.records(now);
        let released = arbiter.release_source_grant(grant, source, now);
        let after = arbiter.records(now);
        if after != before {
            let _ = self.persist(&after, now);
        }
        released
    }

    pub(crate) fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    /// The owner's own capture slot (identity = owner's public key). The
    /// same persist rules apply, and so does the quarantine unless the
    /// owner is only taking back the slot it already held (`own_slot`).
    pub(crate) fn admit_self(
        &self,
        attempt: &str,
        source: TransmitterSource,
        now: u64,
    ) -> AdmissionDecision {
        let req = AdmissionRequest {
            identity: self.pubhex.clone(),
            attempt: attempt.to_string(),
            source,
        };
        match self.request("local", &req, now) {
            AdmissionOutcome::Decision(d) => d,
            AdmissionOutcome::Pending => AdmissionDecision::Waiting,
        }
    }

    #[allow(dead_code)] // superseded by CaptureLease::release (grant-correlated)
    pub(crate) fn release_self(&self, source: TransmitterSource, now: u64) {
        self.release(&self.pubhex.clone(), source, now);
    }

    pub(crate) fn sign_grant(&self, grant: &AdmissionGrant) -> String {
        sign_grant(&self.signer, &self.room_id, grant)
    }

    pub(crate) fn sign_room_full(&self, attempt: &str, identity: &str) -> String {
        sign_room_full(&self.signer, &self.room_id, &self.epoch, attempt, identity)
    }

    /// Emission attestation over a grant issuance/renewal bound to
    /// the requester's nonce/window (see `emission_signing_message`).
    pub(crate) fn sign_emission(
        &self,
        grant: &AdmissionGrant,
        issued_at: u64,
        nonce: &str,
        window: u64,
    ) -> String {
        sign_hex(
            &self.signer,
            &emission_signing_message(&self.room_id, grant, issued_at, nonce, window),
        )
    }

    pub(crate) fn sign_full_emission(
        &self,
        attempt: &str,
        identity: &str,
        issued_at: u64,
        nonce: &str,
        window: u64,
    ) -> String {
        sign_hex(
            &self.signer,
            &full_emission_signing_message(
                &self.room_id,
                &self.epoch,
                attempt,
                identity,
                issued_at,
                nonce,
                window,
            ),
        )
    }

    pub(crate) fn sign_deny_emission(
        &self,
        grant: &AdmissionGrant,
        issued_at: u64,
        nonce: &str,
        window: u64,
    ) -> String {
        sign_hex(
            &self.signer,
            &deny_emission_signing_message(&self.room_id, grant, issued_at, nonce, window),
        )
    }

    #[allow(dead_code)]
    pub(crate) fn sign_deny(&self, grant: &AdmissionGrant) -> String {
        sign_hex(
            &self.signer,
            &deny_signing_message(
                &self.room_id,
                &self.epoch,
                &grant.attempt,
                &grant.identity,
                grant.revision,
                grant.expires_at,
            ),
        )
    }
}

/// The owner's own capture lease over an `OwnerAdmission`: holds the
/// self grant, renews it well inside its TTL on a background thread,
/// and fail-closes the media gate (invoking `on_lost`, which closes
/// the session hub's routes and peers) the moment a renewal is
/// refused or persistence keeps failing past the conservative
/// deadline (`expires_at - 2s`) — always before the arbiter could
/// prune the entry at expiry and reuse the slot, so the four-slot cap
/// holds for the capture's whole life. The retry variant (captures
/// already running) also keeps asking through restart quarantine/
/// full room with the gate closed; the one-shot admit holds nothing
/// on refusal. `release` closes
/// locally first (gate + `on_lost`) and only then frees the slot with
/// the exact current grant.
pub(crate) struct CaptureLease {
    authority: Arc<OwnerAdmission>,
    gate: Arc<AtomicBool>,
    /// Epoch-seconds source for every deadline decision. Production
    /// reuses the authority's installed life clock when it has one
    /// (wall-aligned monotonic — a wall jump neither expires the
    /// self grant early nor stretches it), falling back to the wall
    /// clock; tests inject a controlled clock so the
    /// fail-close-before-reuse invariant is pinned deterministically
    /// instead of racing real time on a loaded runner.
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    inner: Mutex<CaptureLeaseInner>,
    self_weak: Mutex<Option<std::sync::Weak<CaptureLease>>>,
}

struct CaptureLeaseInner {
    grant: Option<AdmissionGrant>,
    attempt: String,
    source: TransmitterSource,
    generation: u64,
    lost: bool,
    on_lost: Option<AdmissionCallback>,
    thread: Option<JoinHandle<()>>,
    /// Independent deadline watchdog: closes the gate at the
    /// conservative deadline even while the renewer thread is
    /// blocked inside a persist (holding the arbiter lock), so the
    /// slot can never be reused under a still-open gate.
    watchdog: Option<JoinHandle<()>>,
    /// Generation the renewer thread was spawned for: an alive
    /// thread from an older generation (watchdog/fail bumped it and
    /// the thread has not exited yet) must not satisfy `ensure` —
    /// a successor needs a fresh renewer+watchdog pair.
    thread_generation: u64,
    /// Exact grants a stale-generation holder (or a release) has
    /// retired: a successor must never republish one of these — the
    /// retiring holder frees it in the arbiter, and a later admit
    /// simply draws a fresh revision instead. Pruned once expired.
    retired: Vec<AdmissionGrant>,
}

impl CaptureLease {
    pub(crate) fn start(authority: Arc<OwnerAdmission>, gate: Arc<AtomicBool>) -> Arc<Self> {
        let clock = authority
            .life_clock_handle()
            .unwrap_or_else(|| Arc::new(now_secs));
        Self::start_with_clock(authority, gate, clock)
    }

    pub(crate) fn start_with_clock(
        authority: Arc<OwnerAdmission>,
        gate: Arc<AtomicBool>,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Arc<Self> {
        let lease = Arc::new(Self {
            authority,
            gate,
            clock,
            inner: Mutex::new(CaptureLeaseInner {
                grant: None,
                attempt: "dono-captura".to_string(),
                source: TransmitterSource::Screen,
                generation: 0,
                lost: false,
                on_lost: None,
                thread: None,
                watchdog: None,
                thread_generation: 0,
                retired: Vec::new(),
            }),
            self_weak: Mutex::new(None),
        });
        *lease.self_weak.lock().unwrap() = Some(Arc::downgrade(&lease));
        lease
    }

    pub(crate) fn gate(&self) -> Arc<AtomicBool> {
        self.gate.clone()
    }

    /// Registers the media-loss callback (close routes + peers). If
    /// the lease already fail-closed before registration, the
    /// callback replays immediately so no loss is ever dropped.
    pub(crate) fn set_on_lost(&self, cb: AdmissionCallback) {
        let replay = {
            let mut inner = self.inner.lock().unwrap();
            inner.on_lost = Some(cb.clone());
            inner.lost
        };
        if replay {
            cb();
        }
    }

    /// Admits (or re-checks) the self slot ONCE: a grant opens the
    /// gate and starts the renewer; a refusal (quarantine/full)
    /// keeps the gate closed and holds NOTHING — the caller was told
    /// and decides when to ask again (a background retry here would
    /// silently grab a freed slot for a capture that never started).
    pub(crate) fn admit_self(&self, attempt: &str, source: TransmitterSource) -> AdmissionDecision {
        self.admit_inner(attempt, source, false)
    }

    /// Like `admit_self`, but for a capture that is ALREADY running
    /// (session-owned relay, local no-internet lease): refusals
    /// retry in the background until the slot is won, then renewals
    /// take over. The gate stays closed throughout the wait.
    pub(crate) fn admit_self_retry(
        &self,
        attempt: &str,
        source: TransmitterSource,
    ) -> AdmissionDecision {
        self.admit_inner(attempt, source, true)
    }

    fn prune_retired(inner: &mut CaptureLeaseInner, now: u64) {
        inner.retired.retain(|g| now <= g.expires_at);
    }

    /// Marks one exact grant retired (true when newly marked): its
    /// holder frees it in the arbiter after the lock drops, and no
    /// publisher may adopt it in between — a successor that already
    /// drew this exact grant from the arbiter is refused here and
    /// draws a fresh revision on its next ask instead of publishing
    /// a slot that is being freed under it.
    fn retire_locked(inner: &mut CaptureLeaseInner, grant: &AdmissionGrant) -> bool {
        if inner.retired.contains(grant) {
            return false;
        }
        inner.retired.push(grant.clone());
        true
    }

    fn admit_inner(
        &self,
        attempt: &str,
        source: TransmitterSource,
        retry: bool,
    ) -> AdmissionDecision {
        // The authority call below runs OUTSIDE `inner` (it may persist
        // to disk); snapshot the generation first so a release (or a
        // respawn) landing during that call is detected at publish:
        // this caller then retires its just-drawn grant instead of
        // resurrecting a closed lease or abandoning the slot.
        let generation = self.inner.lock().unwrap().generation;
        let now = (self.clock)();
        let decision = self.authority.admit_self(attempt, source, now);
        let mut result = decision.clone();
        let mut release_after: Vec<AdmissionGrant> = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap();
            Self::prune_retired(&mut inner, now);
            let current_gen = inner.generation == generation;
            if current_gen {
                inner.attempt = attempt.to_string();
                inner.source = source;
            }
            match &decision {
                AdmissionDecision::Granted(grant) => {
                    if inner.retired.contains(grant) {
                        // Already retired by the racing holder/release
                        // that drew it first: never republish.
                        if inner.grant.is_none() {
                            self.gate.store(false, Relaxed);
                        }
                        result = AdmissionDecision::Waiting;
                    } else if !current_gen {
                        // A release intervened while the authority call
                        // ran: this caller lost the race. Retire the
                        // exact grant drawn (unless a successor already
                        // adopted that very grant, in which case the
                        // slot is the successor's and neither the gate
                        // nor the arbiter entry may be touched here).
                        if inner.grant.as_ref() != Some(grant) {
                            Self::retire_locked(&mut inner, grant);
                            release_after.push(grant.clone());
                            if inner.grant.is_none() {
                                self.gate.store(false, Relaxed);
                            }
                        }
                        result = AdmissionDecision::Waiting;
                    } else if inner.grant.is_none()
                        && (self.clock)()
                            >= grant.expires_at.saturating_sub(self.conservative_margin())
                    {
                        // The authority call blocked past the drawn
                        // grant's conservative deadline: never publish
                        // an open gate on a grant already vencido.
                        // Retire and free it below; the caller may ask
                        // again for a fresh one.
                        self.gate.store(false, Relaxed);
                        Self::retire_locked(&mut inner, grant);
                        release_after.push(grant.clone());
                        result = AdmissionDecision::Waiting;
                    } else {
                        let newer = match &inner.grant {
                            None => true,
                            Some(current) => grant.revision >= current.revision,
                        };
                        if newer {
                            inner.grant = Some(grant.clone());
                        }
                        inner.lost = false;
                        if self.ensure_thread_locked(&mut inner) {
                            self.gate.store(true, Relaxed);
                        } else {
                            // The renewer did not start: never publish an
                            // open gate nobody will renew or fail-close.
                            // The arbiter grant is retired and released
                            // below (after the lock drops) and the caller
                            // sees a plain refusal it may retry, holding
                            // no slot.
                            self.gate.store(false, Relaxed);
                            if let Some(taken) = inner.grant.take() {
                                Self::retire_locked(&mut inner, &taken);
                                release_after.push(taken);
                            }
                            result = AdmissionDecision::Waiting;
                        }
                    }
                }
                _ => {
                    if current_gen {
                        self.gate.store(false, Relaxed);
                        if retry {
                            let _ = self.ensure_thread_locked(&mut inner);
                        }
                    } else if inner.grant.is_none() {
                        // Stale refusal: a successor holding the slot
                        // keeps its gate/thread; only an empty lease
                        // is (already) closed.
                        self.gate.store(false, Relaxed);
                    }
                }
            }
        }
        for grant in &release_after {
            self.authority.release_grant(grant, source, (self.clock)());
        }
        result
    }

    /// Stops the renewer, closes the gate locally (callback first:
    /// routes/peers close) and only then frees the slot with the
    /// exact grant held. A renewer/admit racing this release outside
    /// the lock finds its generation invalidated: it retires and
    /// frees the grant IT just drew (the current one, never this
    /// release's already-taken predecessor), and the taken grant is
    /// retired here so no successor can republish it while the
    /// arbiter entry is being freed — the next admit draws a fresh
    /// revision and is never hit by this release.
    /// Conservative fail-close margin before `expires_at`: the
    /// fixed 2 s of the pending-renewal path, capped at half the
    /// TTL so synthetic short TTLs keep a renewal window between
    /// the scheduled half-life renewal and this deadline.
    fn conservative_margin(&self) -> u64 {
        (self.authority.ttl_secs() / 2).clamp(1, 2)
    }

    /// Independent deadline watchdog for this generation: while the
    /// renewer may be blocked in a persist past expiry (the arbiter
    /// lock is held across that I/O), this thread alone closes the
    /// media gate at the conservative deadline, takes the held
    /// grant, invalidates the generation and fires `on_lost` once.
    /// The blocked renewer then finds its generation stale on
    /// return and frees the grant it drew instead of reopening a
    /// vencido grant. A successor generation (fresh grant) is never
    /// touched: the check and the take happen under `inner`.
    fn run_watchdog(&self, generation: u64) {
        loop {
            std::thread::sleep(Duration::from_millis(20));
            let cb = {
                let mut inner = self.inner.lock().unwrap();
                if !self.current(generation, &inner) {
                    return;
                }
                let Some(grant) = inner.grant.clone() else {
                    // No current grant to guard: leave only when the
                    // renewer is also gone; while it lives (retry
                    // acquisition), stay for the grant it publishes.
                    if inner.thread.as_ref().is_some_and(|t| t.is_finished()) {
                        return;
                    }
                    continue;
                };
                // A current grant keeps the watchdog responsible for
                // its conservative deadline even when the renewer
                // thread has finished unexpectedly: do not retire on
                // `thread.is_finished()` while a grant stands.
                let now = (self.clock)();
                if now < grant.expires_at.saturating_sub(self.conservative_margin()) {
                    continue;
                }
                Self::prune_retired(&mut inner, now);
                if let Some(held) = inner.grant.take() {
                    Self::retire_locked(&mut inner, &held);
                }
                inner.lost = true;
                inner.generation += 1;
                self.gate.store(false, Relaxed);
                inner.on_lost.clone()
            };
            if let Some(cb) = cb {
                cb();
            }
            return;
        }
    }

    pub(crate) fn release(&self) {
        let now = (self.clock)();
        let (grant, source, cb, thread, watchdog) = {
            let mut inner = self.inner.lock().unwrap();
            inner.generation += 1;
            Self::prune_retired(&mut inner, now);
            let grant = inner.grant.take();
            if let Some(taken) = &grant {
                Self::retire_locked(&mut inner, taken);
            }
            inner.lost = false;
            (
                grant,
                inner.source,
                inner.on_lost.clone(),
                inner.thread.take(),
                inner.watchdog.take(),
            )
        };
        self.gate.store(false, Relaxed);
        if let Some(cb) = &cb {
            cb();
        }
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        // The generation bump above already retired the watchdog;
        // joining keeps no stray thread behind a released lease.
        if let Some(watchdog) = watchdog {
            let _ = watchdog.join();
        }
        if let Some(grant) = &grant {
            self.authority.release_grant(grant, source, (self.clock)());
        }
    }

    /// Ensures the renewer thread is running; `false` when it could not
    /// be started (spawn refused, or the lease is no longer reachable
    /// through its weak self-reference). Callers must not open the
    /// gate on `false`.
    fn ensure_thread_locked(&self, inner: &mut CaptureLeaseInner) -> bool {
        if inner.thread.as_ref().is_some_and(|t| !t.is_finished())
            && inner.thread_generation == inner.generation
        {
            return true;
        }
        inner.thread.take(); // drop the finished handle, if any
        inner.watchdog.take(); // idem: the generation bump retires it
        inner.generation += 1;
        let generation = inner.generation;
        let Some(me) = self
            .self_weak
            .lock()
            .unwrap()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        else {
            return false;
        };
        let weak = Arc::downgrade(&me);
        match std::thread::Builder::new()
            .name("instscreen-owner-lease".into())
            .spawn(move || {
                if let Some(lease) = weak.upgrade() {
                    lease.run(generation);
                }
            }) {
            Ok(handle) => {
                inner.thread = Some(handle);
                inner.thread_generation = generation;
                // Same generation, independent thread: it fail-closes
                // at the conservative deadline even if the renewer
                // thread blocks inside a persist past expiry. The
                // watchdog is mandatory: without it a renewer blocked
                // in persist could keep the gate open past the
                // deadline while its slot is reused, so a spawn
                // failure invalidates this generation (the renewer
                // spawned above cannot publish while this lock is
                // held, so it sees the bump and exits) and refuses
                // here — callers must not open the gate on `false`.
                let watchdog_weak = Arc::downgrade(&me);
                match std::thread::Builder::new()
                    .name("instscreen-owner-watchdog".into())
                    .spawn(move || {
                        if let Some(lease) = watchdog_weak.upgrade() {
                            lease.run_watchdog(generation);
                        }
                    }) {
                    Ok(handle) => {
                        inner.watchdog = Some(handle);
                        true
                    }
                    Err(e) => {
                        eprintln!("[admissão] vigilante de prazo do dono indisponível: {e:#}");
                        inner.generation += 1;
                        false
                    }
                }
            }
            Err(e) => {
                eprintln!("[admissão] renovador da concessão do dono indisponível: {e:#}");
                false
            }
        }
    }

    fn current(&self, generation: u64, inner: &CaptureLeaseInner) -> bool {
        inner.generation == generation
    }

    /// Sleeps in short slices, returning false when the lease
    /// generation moved on (released / superseded).
    fn sleep_while_current(&self, generation: u64, dur: Duration) -> bool {
        let mut remaining = dur;
        while remaining > Duration::ZERO {
            let slice = remaining.min(Duration::from_millis(100));
            std::thread::sleep(slice);
            remaining -= slice;
            if !self.current(generation, &self.inner.lock().unwrap()) {
                return false;
            }
        }
        true
    }

    fn run(&self, generation: u64) {
        loop {
            let (grant, attempt, source) = {
                let inner = self.inner.lock().unwrap();
                if !self.current(generation, &inner) {
                    return;
                }
                (inner.grant.clone(), inner.attempt.clone(), inner.source)
            };
            let Some(grant) = grant else {
                // Quarantine / room full / not yet admitted: keep
                // trying; the gate stays closed meanwhile. The grant
                // is drawn outside `inner`; if this generation was
                // released meanwhile, the fresh grant is retired and
                // freed below (never abandoned in the arbiter, and
                // never freed when a successor already adopted that
                // exact grant).
                let now = (self.clock)();
                match self.authority.admit_self(&attempt, source, now) {
                    AdmissionDecision::Granted(fresh) => {
                        let mut stale_release: Option<AdmissionGrant> = None;
                        let mut stale = false;
                        {
                            let mut inner = self.inner.lock().unwrap();
                            Self::prune_retired(&mut inner, now);
                            if !self.current(generation, &inner) {
                                stale = true;
                                if inner.grant.as_ref() != Some(&fresh)
                                    && Self::retire_locked(&mut inner, &fresh)
                                {
                                    stale_release = Some(fresh.clone());
                                }
                            } else if inner.retired.contains(&fresh) {
                                stale = true;
                            } else if (self.clock)()
                                >= fresh.expires_at.saturating_sub(self.conservative_margin())
                            {
                                // Drawn before a long block but already
                                // vencido at publish: retire/free it and
                                // end this generation instead of opening
                                // the gate on an expired grant.
                                stale = true;
                                inner.generation += 1;
                                if Self::retire_locked(&mut inner, &fresh) {
                                    stale_release = Some(fresh.clone());
                                }
                            } else {
                                let newer = match &inner.grant {
                                    None => true,
                                    Some(current) => fresh.revision >= current.revision,
                                };
                                if newer {
                                    inner.grant = Some(fresh);
                                }
                                inner.lost = false;
                                self.gate.store(true, Relaxed);
                            }
                        }
                        if let Some(grant) = &stale_release {
                            self.authority.release_grant(grant, source, (self.clock)());
                        }
                        if stale {
                            return;
                        }
                    }
                    _ => {
                        if !self.sleep_while_current(generation, Duration::from_millis(500)) {
                            return;
                        }
                    }
                }
                continue;
            };
            let now = (self.clock)();
            let ttl = self.authority.ttl_secs().max(1);
            let remaining = grant.expires_at.saturating_sub(now);
            let renew_within = (ttl / 2).max(2).min(ttl);
            if remaining > renew_within {
                // Short slices: the renewal (and the fail-close at
                // `expires_at - 2s` when persistence keeps failing)
                // must land prompt even on a loaded runner, while the
                // entry still counts against the cap.
                if !self.sleep_while_current(generation, Duration::from_millis(50)) {
                    return;
                }
                continue;
            }
            // Renewal due (or overdue): renew now. The renewed grant
            // is drawn outside `inner`; if this generation was
            // released meanwhile, that NEW grant is retired and freed
            // below — the racing release's taken predecessor can no
            // longer match the arbiter entry, and abandoning the
            // renewal would strand the slot until expiry.
            let outcome = self.authority.renew(&grant, now);
            let mut fail = false;
            let mut cb = None;
            let mut stale_release: Option<AdmissionGrant> = None;
            let mut stale = false;
            {
                let mut inner = self.inner.lock().unwrap();
                Self::prune_retired(&mut inner, now);
                if !self.current(generation, &inner) {
                    stale = true;
                    if let AdmissionOutcome::Decision(AdmissionDecision::Granted(renewed)) =
                        &outcome
                        && inner.grant.as_ref() != Some(renewed)
                        && Self::retire_locked(&mut inner, renewed)
                    {
                        stale_release = Some(renewed.clone());
                    }
                } else {
                    match outcome {
                        AdmissionOutcome::Decision(AdmissionDecision::Granted(renewed)) => {
                            if inner.retired.contains(&renewed) {
                                stale = true;
                            } else {
                                // Re-read the clock after the (possibly
                                // blocked) renew: a grant that landed at
                                // or past its conservative deadline is
                                // already vencido — retire and free it,
                                // fail closed, never reopen the gate on
                                // it. The watchdog covers the window
                                // while this thread was still blocked.
                                let after = (self.clock)();
                                let late = after
                                    >= renewed
                                        .expires_at
                                        .saturating_sub(self.conservative_margin());
                                if late {
                                    Self::retire_locked(&mut inner, &renewed);
                                    stale_release = Some(renewed.clone());
                                    fail = true;
                                } else if renewed.revision >= grant.revision {
                                    inner.grant = Some(renewed);
                                    inner.lost = false;
                                    self.gate.store(true, Relaxed);
                                } else {
                                    inner.lost = false;
                                    self.gate.store(true, Relaxed);
                                }
                            }
                        }
                        AdmissionOutcome::Decision(_) => fail = true,
                        AdmissionOutcome::Pending => {
                            // Persistence/quarantine rollback: the grant
                            // still stands until its expiry, so retry —
                            // but fail closed at the conservative
                            // deadline, before the arbiter can prune and
                            // reuse the slot at expiry. Re-read the
                            // clock after the (possibly blocked) persist
                            // instead of trusting `now` taken before it,
                            // against the same margin the watchdog and
                            // the publish paths use.
                            let after = (self.clock)();
                            fail = after
                                >= grant.expires_at.saturating_sub(self.conservative_margin());
                        }
                    }
                    if fail {
                        inner.grant = None;
                        inner.lost = true;
                        // Invalidate this generation (like the
                        // watchdog): a successor admitted before this
                        // thread exits must spawn a fresh pair via
                        // `ensure_thread_locked`, not reuse this one.
                        inner.generation += 1;
                        self.gate.store(false, Relaxed);
                        cb = inner.on_lost.clone();
                    }
                }
            }
            if let Some(grant) = &stale_release {
                self.authority.release_grant(grant, source, (self.clock)());
            }
            if stale {
                return;
            }
            if fail {
                if let Some(cb) = cb {
                    cb();
                }
                return;
            }
            if !self.sleep_while_current(generation, Duration::from_millis(50)) {
                return;
            }
        }
    }
}

fn presence_notice_from_fields(
    instance: &str,
    connection: u64,
    revision: u64,
    kind: &str,
    expires_at: u64,
) -> Option<PresenceNotice> {
    if instance.is_empty() || instance.len() > 128 || instance.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(PresenceNotice {
        instance: instance.to_string(),
        connection,
        revision,
        kind: presence_kind_parse(kind)?,
        expires_at,
    })
}

/// Seals a presence notice (announcement or Will payload) with the presence topic
/// itself as AAD. Tokens and room ids never appear on the broker.
pub(crate) fn seal_presence_notice(
    key: &[u8; 32],
    topic: &str,
    notice: &PresenceNotice,
    will: bool,
) -> Vec<u8> {
    seal_presence_wire(key, topic, notice, will, false)
}

/// Seals a graceful-offline event scoped to one (instance, connection): on
/// normal shutdown the host publishes this instead of clearing the topic, so
/// a successor publisher on the same stable topic is never erased.
pub(crate) fn seal_presence_offline(
    key: &[u8; 32],
    topic: &str,
    notice: &PresenceNotice,
) -> Vec<u8> {
    seal_presence_wire(key, topic, notice, false, true)
}

fn seal_presence_wire(
    key: &[u8; 32],
    topic: &str,
    notice: &PresenceNotice,
    will: bool,
    offline: bool,
) -> Vec<u8> {
    let plain = serde_json::json!({
        "i": notice.instance,
        "c": notice.connection,
        "r": notice.revision,
        "k": presence_kind_str(notice.kind),
        "e": notice.expires_at,
        "w": will,
        "off": offline,
    });
    seal_aad(key, topic.as_bytes(), plain.to_string().as_bytes())
}

pub(crate) fn open_presence_notice(
    key: &[u8; 32],
    topic: &str,
    payload: &[u8],
) -> Option<(PresenceNotice, bool, bool)> {
    let plain = open_aad(key, topic.as_bytes(), payload)?;
    let v: serde_json::Value = serde_json::from_slice(&plain).ok()?;
    let notice = presence_notice_from_fields(
        v.get("i")?.as_str()?,
        v.get("c")?.as_u64()?,
        v.get("r")?.as_u64()?,
        v.get("k")?.as_str()?,
        v.get("e")?.as_u64()?,
    )?;
    let will = v.get("w").and_then(|w| w.as_bool()).unwrap_or(false);
    let offline = v.get("off").and_then(|o| o.as_bool()).unwrap_or(false);
    Some((notice, will, offline))
}

/// Extracts the presence proof attached to a v2 response envelope. It is only
/// accepted when it echoes this attempt's viewer id and the envelope's own
/// timestamp; the exact reply-topic AAD was already verified by the caller.
pub(crate) fn presence_notice_from_response(
    envelope: &serde_json::Value,
    vid: &str,
) -> Option<PresenceNotice> {
    let p = envelope.get("presence")?;
    if p.get("v")?.as_str()? != vid || p.get("ts")?.as_u64()? != envelope.get("ts")?.as_u64()? {
        return None;
    }
    presence_notice_from_fields(
        p.get("i")?.as_str()?,
        p.get("c")?.as_u64()?,
        p.get("r")?.as_u64()?,
        p.get("k")?.as_str()?,
        p.get("e")?.as_u64()?,
    )
}

/// Host-side presence state shared by every broker thread of one `Relay`. The
/// host loops publish/renew it, so integrations only flip the kind (e.g.
/// `Online` while the app is open without a capture) instead of running a
/// parallel announcement loop. Revision advances only on a change.
#[derive(Clone)]
pub(crate) struct PresenceHandle {
    shared: Arc<Mutex<PresenceShared>>,
}

struct PresenceShared {
    instance: String,
    kind: PresenceKind,
    revision: u64,
    /// Joiner publishers ride the same host topics without owning the room
    /// presence slot: with this off they publish no retained hint and
    /// register no Will on the shared presence topic.
    enabled: bool,
}

impl PresenceHandle {
    #[allow(dead_code)]
    pub(crate) fn new(instance: String, kind: PresenceKind) -> Self {
        Self::with_enabled(instance, kind, true)
    }

    pub(crate) fn with_enabled(instance: String, kind: PresenceKind, enabled: bool) -> Self {
        Self {
            shared: Arc::new(Mutex::new(PresenceShared {
                instance,
                kind,
                revision: 1,
                enabled,
            })),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.shared.lock().unwrap().enabled
    }

    pub(crate) fn set_kind(&self, kind: PresenceKind) {
        let mut shared = self.shared.lock().unwrap();
        if shared.kind != kind {
            shared.kind = kind;
            shared.revision = shared.revision.saturating_add(1);
        }
    }

    fn snapshot(&self) -> (String, PresenceKind, u64) {
        let shared = self.shared.lock().unwrap();
        (shared.instance.clone(), shared.kind, shared.revision)
    }
}

// ---------- transmitter client (joining another owner's room) ----------

pub(crate) type AdmissionCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TransmitterState {
    Waiting,
    Granted(AdmissionGrant),
    RoomFull,
}

pub(crate) struct TransmitterClientConfig {
    pub brokers: Vec<String>,
    pub room: Room,
    /// Owner public-key anchor from the invite (`k=`): grants and refusals
    /// are only ever accepted when signed by this key.
    pub owner_pubhex: String,
    /// This transmitter's own keypair; its public key is the identity.
    pub identity_key: Arc<SigningKey>,
    pub sources: Vec<TransmitterSource>,
    pub on_granted: AdmissionCallback,
    pub on_lost: AdmissionCallback,
    /// How often an unanswered request is re-sent on every broker.
    pub request_retry: Duration,
}

struct ClientShared {
    brokers: Vec<String>,
    reserve_index: Option<usize>,
    primary_count: usize,
    reserve_active: AtomicBool,
    auth_reply_seq: AtomicU64,
    room: Room,
    room_key: [u8; 32],
    owner_pubhex: String,
    identity_key: Arc<SigningKey>,
    identity: String,
    on_granted: AdmissionCallback,
    on_lost: AdmissionCallback,
    request_retry: Duration,
    stop: Arc<AtomicBool>,
    attempt: Mutex<String>,
    claim: Mutex<String>,
    gate: Arc<Mutex<AdmissionGate>>,
    /// Shared media gate for the session hub: open only while this
    /// client holds a grant whose conservative monotonic deadline has
    /// not passed. Flipped at the exact state transition (manager or
    /// deadline watchdog), never by broker I/O completing.
    media_gate: Arc<AtomicBool>,
    deadline: Mutex<Option<(String, u64, Instant, Instant)>>,
    sources: Mutex<Vec<TransmitterSource>>,
    state: Mutex<TransmitterState>,
    /// Latest accepted grant (for the correlated release on exit).
    last_grant: Mutex<Option<AdmissionGrant>>,
    /// Monotonic requester windows + the nonces issued for them:
    /// every emission must echo one still-valid (window, nonce) pair.
    /// A window stays valid for at most the fixed 2 s margin, so even
    /// a delayed accepted emission anchors its deadline no later
    /// than the grant's signed expiry.
    window_seq: Mutex<u64>,
    outstanding: Mutex<VecDeque<(u64, String, Instant)>>,
    accepted_window: Mutex<u64>,
    /// Serializes attempt/revision/deadline analysis with the state
    /// transition: the manager's snapshot-and-apply and the watchdog's
    /// deadline revocation (including attempt rotation) can never
    /// interleave, so a `Granted` computed before the deadline can
    /// never be applied after the revocation reopened media.
    transition_lock: Mutex<()>,
}

struct PendingOpen {
    id: u64,
    claim: String,
    day: u64,
    cancel: Arc<AtomicBool>,
}

struct ClientBroker {
    url: String,
    is_reserve: bool,
    failed_once: bool,
    conn: Option<Conn>,
    opening: Option<PendingOpen>,
    claim_used: String,
    day_used: u64,
    last_ping: Instant,
    next_try: Instant,
}

impl ClientBroker {
    fn mark_connected(&mut self, conn: Conn, claim: &str, day: u64) {
        self.conn = Some(conn);
        // A reconnected primary clears the historical failure evidence so the
        // reserve trigger reflects current unavailability, not past outages.
        self.failed_once = false;
        self.claim_used = claim.to_string();
        self.day_used = day;
        self.last_ping = Instant::now();
    }

    /// Reconciles open/pending connections with the current claim/day route.
    /// A planned rotation closes/cancels the old route without recording a
    /// primary connectivity failure.
    fn rotate_if_stale(&mut self, claim: &str, day: u64) {
        if self.conn.is_some() && (self.claim_used != claim || self.day_used != day) {
            self.conn = None;
            self.failed_once = false;
        }
        if let Some(pending) = self.opening.as_ref()
            && (pending.claim != claim || pending.day != day)
        {
            pending.cancel.store(true, Relaxed);
            self.opening = None;
        }
    }

    fn unavailable(&self) -> bool {
        self.failed_once && self.conn.is_none()
    }
}

fn all_primaries_unavailable(brokers: &[ClientBroker], primary_count: usize) -> bool {
    primary_count > 0
        && brokers.len() >= primary_count
        && brokers[..primary_count]
            .iter()
            .all(ClientBroker::unavailable)
}

/// Long-lived admission client of one transmitter session. One manager
/// thread owns a broker connection per configured broker, sends signed
/// requests/renewals, verifies signed decisions against the invite anchor
/// before they can touch the gate, and stops the session's media (via the
/// callbacks) the moment the grant expires, is refused on renewal, the
/// attempt rotates, or every broker is lost. A verified grant additionally
/// gets a conservative local monotonic deadline: media stops that much
/// earlier than the wall-clock expiry, so a retained, duplicated or
/// reordered copy can never extend it.
pub(crate) struct TransmitterClient {
    shared: Arc<ClientShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
    watchdog: Mutex<Option<JoinHandle<()>>>,
}

/// Exactly-once media transition won under the shared state lock.
enum StateTransition {
    Gained,
    Lost,
}

/// One manager derivation, already applied under `transition_lock`:
/// the effective state after validation, the transition it won (if
/// any), whether the anchored deadline had passed (and the attempt
/// was rotated in the same critical section), and whether a renewal
/// of the effective grant is due — all read from the authenticated
/// monotonic deadline, never from the merged wall clock.
struct ManagerDerivation {
    state: TransmitterState,
    transition: Option<StateTransition>,
    renew_due: bool,
}

impl TransmitterClient {
    pub(crate) fn start(cfg: TransmitterClientConfig) -> Arc<Self> {
        let plan = BrokerPlan::from_configured(&cfg.brokers);
        Self::start_with_plan(cfg, plan)
    }

    #[cfg(test)]
    pub(crate) fn start_with_test_plan(
        cfg: TransmitterClientConfig,
        plan: BrokerPlan,
    ) -> Arc<Self> {
        Self::start_with_plan(cfg, plan)
    }

    fn start_with_plan(cfg: TransmitterClientConfig, plan: BrokerPlan) -> Arc<Self> {
        let identity = pubkey_hex(&cfg.identity_key);
        let routes = plan.routes();
        let reserve_index = plan.reserve.as_ref().map(|_| routes.len() - 1);
        let primary_count = plan.primaries.len();
        let (attempt, claim) = (new_attempt_id(), new_viewer_id().0);
        let gate = Arc::new(Mutex::new(AdmissionGate::new()));
        gate.lock().unwrap().begin_attempt(&attempt);
        let shared = Arc::new(ClientShared {
            room_key: key_for(&cfg.room.token),
            brokers: routes,
            reserve_index,
            primary_count,
            reserve_active: AtomicBool::new(false),
            auth_reply_seq: AtomicU64::new(0),
            room: cfg.room,
            owner_pubhex: cfg.owner_pubhex,
            identity_key: cfg.identity_key,
            identity,
            on_granted: cfg.on_granted,
            on_lost: cfg.on_lost,
            request_retry: cfg.request_retry,
            stop: Arc::new(AtomicBool::new(false)),
            attempt: Mutex::new(attempt),
            claim: Mutex::new(claim),
            gate,
            media_gate: Arc::new(AtomicBool::new(false)),
            deadline: Mutex::new(None),
            sources: Mutex::new(cfg.sources),
            state: Mutex::new(TransmitterState::Waiting),
            last_grant: Mutex::new(None),
            window_seq: Mutex::new(0),
            outstanding: Mutex::new(VecDeque::new()),
            accepted_window: Mutex::new(0),
            transition_lock: Mutex::new(()),
        });
        let thread_shared = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("instscreen-tx-admission".into())
            .spawn(move || transmitter_manager(thread_shared))
            .expect("spawn transmitter admission thread");
        // Deadline watchdog: applies the already-anchored conservative
        // deadline on its own cadence, so a manager blocked in a
        // multi-second `Conn::open` (or a broker write) cannot keep
        // the gate — and live peers — open past `stop_at`. If this
        // spawn ever fails the manager still enforces the deadline
        // every loop iteration before touching the network.
        let watchdog_shared = shared.clone();
        let watchdog = std::thread::Builder::new()
            .name("instscreen-tx-deadline".into())
            .spawn(move || transmitter_deadline_watchdog(watchdog_shared))
            .map_err(|e| {
                eprintln!("[admissão] vigilante de prazo do transmissor indisponível: {e:#}");
                e
            })
            .ok();
        Arc::new(Self {
            shared,
            thread: Mutex::new(Some(spawned)),
            watchdog: Mutex::new(watchdog),
        })
    }

    #[allow(dead_code)]
    pub(crate) fn identity(&self) -> &str {
        &self.shared.identity
    }

    /// The shared media gate handle: sessions wire this atomic into
    /// their hub so new offers AND the active-peer send path obey the
    /// conservative deadline the moment it passes, independent of any
    /// broker I/O still in flight in the manager thread.
    pub(crate) fn media_gate_handle(&self) -> Arc<AtomicBool> {
        self.shared.media_gate.clone()
    }

    pub(crate) fn state(&self) -> TransmitterState {
        self.shared.state.lock().unwrap().clone()
    }

    #[allow(dead_code)]
    pub(crate) fn is_granted(&self) -> bool {
        matches!(self.state(), TransmitterState::Granted(_))
            && match *self.shared.deadline.lock().unwrap() {
                Some((_, _, stop_at, _)) => Instant::now() < stop_at,
                None => false,
            }
    }

    /// Starts a fresh attempt (the UI's "try again" after a signed room
    /// full, or the manager's own rotation after a conservative deadline):
    /// the old grant stops counting at once and every broker re-asks.
    pub(crate) fn retry(&self) {
        let was_granted = {
            let state = self.shared.state.lock().unwrap();
            matches!(&*state, TransmitterState::Granted(_))
        };
        self.shared.rotate_attempt();
        if was_granted {
            (self.shared.on_lost)();
        }
    }
}

/// How long a teardown on the UI thread waits for the brokers' goodbye.
const GOODBYE_WAIT: Duration = Duration::from_millis(500);

impl Drop for TransmitterClient {
    fn drop(&mut self) {
        // The manager sees the stop flag, publishes its signed releases and
        // the offline presence, then exits; joining keeps that best-effort
        // exit inside the session teardown.
        // Bounded: a broker write can block for 5 s and this runs on the UI
        // thread; past the wait the manager finishes the exit on its own.
        self.shared.stop.store(true, Relaxed);
        if let Some(thread) = self.thread.lock().unwrap().take() {
            let deadline = Instant::now() + GOODBYE_WAIT;
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if let Some(watchdog) = self.watchdog.lock().unwrap().take() {
            let _ = watchdog.join();
        }
    }
}

fn new_attempt_id() -> String {
    format!("{:016x}", rand::random::<u64>())
}

impl ClientShared {
    /// Re-validates a derived state against the CURRENT attempt,
    /// gate grant and anchored monotonic deadline. A `Granted`
    /// captured before a watchdog revocation/rotation fails here
    /// (new attempt, cleared gate, `deadline` gone or passed) and is
    /// downgraded to `Waiting` instead of reopening media; a stale
    /// `RoomFull` whose gate flag a rotation cleared downgrades too.
    fn validated_derived(&self, derived: TransmitterState) -> TransmitterState {
        match derived {
            TransmitterState::Granted(grant) => {
                let attempt_ok = self.attempt.lock().unwrap().as_str() == grant.attempt;
                let gate_ok = self.gate.lock().unwrap().current_grant().as_ref() == Some(&grant);
                let deadline_ok = matches!(
                    self.deadline.lock().unwrap().clone(),
                    Some((ref a, r, stop_at, _))
                        if *a == grant.attempt && r == grant.revision && Instant::now() < stop_at
                );
                if attempt_ok && gate_ok && deadline_ok {
                    TransmitterState::Granted(grant)
                } else {
                    TransmitterState::Waiting
                }
            }
            TransmitterState::RoomFull => {
                if self.gate.lock().unwrap().has_room_full() {
                    TransmitterState::RoomFull
                } else {
                    TransmitterState::Waiting
                }
            }
            TransmitterState::Waiting => TransmitterState::Waiting,
        }
    }

    /// Applies `derived` as the new shared state (caller holds
    /// `transition_lock`): validates it against the current
    /// attempt/deadline, flips the media gate and reports the
    /// transition only when the Granted edge actually flips —
    /// manager and deadline watchdog serialize through the transition
    /// lock, so `on_granted`/`on_lost` fire exactly once per won or
    /// lost grant and a late pre-revocation `Granted` can never
    /// reopen a rotated attempt. Returns the effective state.
    fn apply_derived_state_locked(
        &self,
        derived: TransmitterState,
    ) -> (TransmitterState, Option<StateTransition>) {
        let effective = self.validated_derived(derived);
        let mut state = self.state.lock().unwrap();
        let was_granted = matches!(&*state, TransmitterState::Granted(_));
        let is_granted = matches!(&effective, TransmitterState::Granted(_));
        *state = effective.clone();
        let transition = match (was_granted, is_granted) {
            (false, true) => {
                self.media_gate.store(true, Relaxed);
                Some(StateTransition::Gained)
            }
            (true, false) => {
                self.media_gate.store(false, Relaxed);
                Some(StateTransition::Lost)
            }
            _ => None,
        };
        (effective, transition)
    }

    /// Serialized entry point for applying a state derived elsewhere
    /// (e.g. a manager snapshot captured before a revocation): the
    /// validation and the transition happen in one critical section
    /// with attempt rotation, so the captured value is re-checked
    /// against the state that is current at apply time.
    #[allow(dead_code)] // exercised directly by the late-application regression test
    fn apply_derived_state(
        &self,
        derived: TransmitterState,
    ) -> (TransmitterState, Option<StateTransition>) {
        let _serial = self.transition_lock.lock().unwrap();
        self.apply_derived_state_locked(derived)
    }

    /// The manager's per-iteration snapshot-and-apply, serialized
    /// with watchdog revocation/rotation: gate grant, room-full flag
    /// and the anchored deadline are read, the state derived
    /// (monotonic deadline only — the wall-clock `expires_at` is
    /// never consulted on this path) and applied, all under
    /// `transition_lock`. A passed deadline rotates the attempt in
    /// the same section before the lock is released.
    fn derive_and_apply(&self, any_conn: bool) -> ManagerDerivation {
        let _serial = self.transition_lock.lock().unwrap();
        let gate_grant = self.gate.lock().unwrap().current_grant();
        let room_full = self.gate.lock().unwrap().has_room_full();
        let deadline = self.deadline.lock().unwrap().clone();
        let mut derived = TransmitterState::Waiting;
        let mut deadline_passed = false;
        if let Some(grant) = &gate_grant {
            match &deadline {
                Some((attempt, revision, stop_at, _))
                    if attempt == &grant.attempt && *revision == grant.revision && any_conn =>
                {
                    if Instant::now() < *stop_at {
                        derived = TransmitterState::Granted(grant.clone());
                    } else {
                        deadline_passed = true;
                    }
                }
                Some(_) => deadline_passed = true,
                None => {}
            }
        } else if room_full {
            derived = TransmitterState::RoomFull;
        }
        let was_granted_derived = matches!(derived, TransmitterState::Granted(_));
        let (effective, transition) = self.apply_derived_state_locked(derived);
        if was_granted_derived
            && matches!(effective, TransmitterState::Waiting)
            && deadline.is_some()
        {
            // The deadline passed between derivation and validation
            // inside this same section: rotate here, not next loop.
            deadline_passed = true;
        }
        let renew_due = match (&effective, &deadline) {
            (TransmitterState::Granted(grant), Some((attempt, revision, _, renew_at)))
                if attempt == &grant.attempt && *revision == grant.revision =>
            {
                Instant::now() >= *renew_at
            }
            _ => false,
        };
        let mut state = effective;
        if deadline_passed && self.deadline.lock().unwrap().clone() == deadline {
            self.rotate_attempt_locked();
            state = self.state.lock().unwrap().clone();
        }
        ManagerDerivation {
            state,
            transition,
            renew_due,
        }
    }

    /// Fail-closes media at the anchored conservative deadline
    /// (`stop_at`) the moment it passes, whoever calls first — the
    /// manager each loop iteration, or the watchdog while the manager
    /// is blocked in network I/O. The gate flips and the attempt
    /// rotates here, so no new offer, no send-path AU and no reopened
    /// peer can ride the lost grant afterwards.
    fn enforce_conservative_deadline(&self) {
        // Serialized with the manager's snapshot-and-apply: the
        // deadline check, the Granted-edge loss and the rotation are
        // one critical section, so no manager derivation captured
        // before `stop_at` can be applied afterwards.
        let won = {
            let _serial = self.transition_lock.lock().unwrap();
            let Some((attempt, revision, stop_at, _)) = self.deadline.lock().unwrap().clone()
            else {
                return;
            };
            if Instant::now() < stop_at {
                return;
            }
            let granted = {
                let mut state = self.state.lock().unwrap();
                let granted = matches!(
                    &*state,
                    TransmitterState::Granted(g) if g.attempt == attempt && g.revision == revision
                );
                if granted {
                    *state = TransmitterState::Waiting;
                    self.media_gate.store(false, Relaxed);
                }
                granted
            };
            if granted {
                self.rotate_attempt_locked();
            }
            granted
        };
        if won {
            (self.on_lost)();
        }
    }

    /// Signed deny as ONE transition block with the watchdog: under
    /// `transition_lock`, revalidate attempt AND revision against
    /// current state — a deny verified before a watchdog revocation
    /// (or before a successor grant landed) is stale here and must
    /// neither rotate the successor attempt nor fire a second
    /// `on_lost`. Only the exact granted (attempt, revision) loses;
    /// a still-current attempt without that grant simply rotates.
    /// Returns true exactly when this call won the loss edge.
    fn apply_signed_deny(&self, attempt: &str, revision: u64) -> bool {
        let won = {
            let _serial = self.transition_lock.lock().unwrap();
            if self.attempt.lock().unwrap().as_str() != attempt {
                return false;
            }
            let (matching, other_granted) = {
                let state = self.state.lock().unwrap();
                match &*state {
                    TransmitterState::Granted(g) => {
                        let matching = g.attempt == attempt && g.revision == revision;
                        (matching, !matching)
                    }
                    _ => (false, false),
                }
            };
            if other_granted {
                // A newer/different grant of this attempt already
                // landed: this deny is obsolete, preserve it.
                return false;
            }
            self.rotate_attempt_locked();
            matching
        };
        if won {
            (self.on_lost)();
        }
        won
    }

    fn rotate_attempt(&self) {
        let _serial = self.transition_lock.lock().unwrap();
        self.rotate_attempt_locked();
    }

    /// Rotation with `transition_lock` already held (manager
    /// derivation, watchdog enforcement): callers must serialize
    /// through `rotate_attempt` instead of calling this directly.
    fn rotate_attempt_locked(&self) {
        self.media_gate.store(false, Relaxed);
        let attempt = new_attempt_id();
        *self.claim.lock().unwrap() = new_viewer_id().0;
        *self.attempt.lock().unwrap() = attempt.clone();
        self.gate.lock().unwrap().begin_attempt(&attempt);
        *self.deadline.lock().unwrap() = None;
        *self.last_grant.lock().unwrap() = None;
        self.outstanding.lock().unwrap().clear();
        *self.state.lock().unwrap() = TransmitterState::Waiting;
    }

    /// Next monotonic window + fresh nonce for one request/renewal
    /// burst. Windows issued within the last 2 s stay answerable
    /// (several brokers/retries may be in flight), older ones lapse:
    /// a delayed emission answering a lapsed window can no longer be
    /// accepted, which bounds any accepted delay below the margin.
    fn next_outstanding(&self) -> (u64, String) {
        let window = {
            let mut seq = self.window_seq.lock().unwrap();
            *seq += 1;
            *seq
        };
        let nonce = format!("{:016x}", rand::random::<u64>());
        let mut outstanding = self.outstanding.lock().unwrap();
        outstanding.retain(|(_, _, at)| at.elapsed() <= Duration::from_secs(2));
        outstanding.push_back((window, nonce.clone(), Instant::now()));
        while outstanding.len() > 64 {
            outstanding.pop_front();
        }
        (window, nonce)
    }

    /// True when `(window, nonce)` was issued, is still inside its
    /// 2 s validity, and no newer window was accepted yet; consuming
    /// it (grant/full/deny emission accepted) bars every replay of
    /// that burst and every older burst reordered after it.
    fn consume_outstanding(&self, window: u64, nonce: &str) -> bool {
        let mut outstanding = self.outstanding.lock().unwrap();
        outstanding.retain(|(_, _, at)| at.elapsed() <= Duration::from_secs(2));
        if !outstanding
            .iter()
            .any(|(w, n, _)| *w == window && n == nonce)
        {
            return false;
        }
        let mut accepted = self.accepted_window.lock().unwrap();
        if window <= *accepted {
            return false;
        }
        *accepted = window;
        drop(accepted);
        outstanding.retain(|(w, _, _)| *w > window);
        true
    }

    fn seal_envelope(&self, topic: &str, ts: u64, body: serde_json::Value) -> Vec<u8> {
        let env = Envelope {
            v: self.claim.lock().unwrap().clone(),
            ts,
            body,
        };
        seal_aad(
            &self.room_key,
            topic.as_bytes(),
            &serde_json::to_vec(&env).expect("envelope"),
        )
    }

    fn admission_route_ready(&self, brokers: &[ClientBroker]) -> bool {
        let reserve_active = self.reserve_active.load(Relaxed);
        brokers
            .iter()
            .any(|broker| broker.conn.is_some() && (!broker.is_reserve || reserve_active))
    }

    fn send_all(
        &self,
        brokers: &mut [ClientBroker],
        topic: &str,
        payload: &[u8],
        retained: bool,
        include_inactive_reserve: bool,
    ) -> bool {
        let reserve_active = self.reserve_active.load(Relaxed);
        let mut sent_any = false;
        for broker in brokers {
            if broker.is_reserve && !include_inactive_reserve && !reserve_active {
                continue;
            }
            if let Some(conn) = broker.conn.as_mut() {
                let packet = if retained {
                    mqtt_publish_retained(topic, payload)
                } else {
                    mqtt_publish(topic, payload)
                };
                if conn.ws.send(Message::binary(packet)).is_err() {
                    broker.conn = None;
                    broker.failed_once = true;
                    broker.next_try = Instant::now() + Duration::from_secs(1);
                } else {
                    sent_any = true;
                }
            }
        }
        sent_any
    }

    fn send_request(&self, brokers: &mut [ClientBroker]) -> bool {
        if !self.admission_route_ready(brokers) {
            return false;
        }
        let ts = now_secs();
        let day = utc_day(ts);
        let topic = topic_host_v2(&self.room.token, day);
        let attempt = self.attempt.lock().unwrap().clone();
        let (window, nonce) = self.next_outstanding();
        let mut sent_any = false;
        for source in self.sources.lock().unwrap().iter().copied() {
            let req = AdmissionRequest {
                identity: self.identity.clone(),
                attempt: attempt.clone(),
                source,
            };
            let sig = sign_hex(
                &self.identity_key,
                &request_signing_message2(&self.room.id, &req, ts, &nonce, window),
            );
            let body = serde_json::json!({
                "adm": "req", "identity": req.identity, "attempt": attempt,
                "source": source.as_str(), "sig": sig,
                "nonce": nonce, "window": window,
            });
            let payload = self.seal_envelope(&topic, ts, body);
            sent_any |= self.send_all(brokers, &topic, &payload, false, false);
        }
        sent_any
    }

    fn send_renew(&self, brokers: &mut [ClientBroker], grant: &AdmissionGrant) -> bool {
        if !self.admission_route_ready(brokers) {
            return false;
        }
        let ts = now_secs();
        let topic = topic_host_v2(&self.room.token, utc_day(ts));
        let (window, nonce) = self.next_outstanding();
        let sig = sign_hex(
            &self.identity_key,
            &renew_signing_message2(&self.room.id, grant, ts, &nonce, window),
        );
        let body = serde_json::json!({
            "adm": "renew", "grant": grant_json(grant), "sig": sig,
            "nonce": nonce, "window": window,
        });
        let payload = self.seal_envelope(&topic, ts, body);
        self.send_all(brokers, &topic, &payload, false, false)
    }

    /// Signed release bound to the exact grant held (attempt,
    /// authority epoch, revision, expiry): the owner matches it
    /// against the live entry under the arbiter lock, so a delayed
    /// duplicate of an old attempt can never free the slot a new
    /// attempt of this same device now holds.
    fn send_release_one(
        &self,
        brokers: &mut [ClientBroker],
        source: TransmitterSource,
        grant: &AdmissionGrant,
    ) {
        let ts = now_secs();
        let topic = topic_host_v2(&self.room.token, utc_day(ts));
        let sig = sign_hex(
            &self.identity_key,
            &release_signing_message2(&self.room.id, grant, source, ts),
        );
        let body = serde_json::json!({
            "adm": "rel", "identity": self.identity, "source": source.as_str(),
            "grant": grant_json(grant), "sig": sig,
        });
        let payload = self.seal_envelope(&topic, ts, body);
        // A release frees the exact held grant; it is not an admission and
        // does not activate the reserve, but should reach an already
        // connected reserve even if the primary routes are down/changed.
        self.send_all(brokers, &topic, &payload, false, true);
    }

    fn publish_presence(
        &self,
        brokers: &mut [ClientBroker],
        kind: PresenceKind,
        offline: bool,
        revision: u64,
    ) {
        let topic = topic_transmitter_presence(&self.room.token, &self.identity);
        let notice = PresenceNotice {
            instance: self.identity.clone(),
            connection: 1,
            revision,
            kind,
            expires_at: now_secs().saturating_add(PRESENCE_TTL_SECS),
        };
        let payload = if offline {
            seal_presence_offline(&self.room_key, &topic, &notice)
        } else {
            seal_presence_notice(&self.room_key, &topic, &notice, false)
        };
        self.send_all(brokers, &topic, &payload, true, true);
    }

    fn handle_reply(&self, topic: &str, payload: &[u8], broker: &str) {
        let claim = self.claim.lock().unwrap().clone();
        if !topic.ends_with(&format!("/v/{claim}")) {
            return;
        }
        let Some(plain) = open_aad(&self.room_key, topic.as_bytes(), payload) else {
            return;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&plain) else {
            return;
        };
        let Some(res) = value.get("res") else { return };
        let now = now_secs();
        let field = |name: &str| {
            res.get(name)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        };
        // Emission correlation shared by every decision: the owner
        // attests (separate signature) the issuance instant and the
        // exact nonce/monotonic window of the burst it answers.
        let nonce = field("nonce");
        let window = res.get("window").and_then(|v| v.as_u64()).unwrap_or(0);
        let issued_at = res.get("issued_at").and_then(|v| v.as_u64()).unwrap_or(0);
        match res.get("adm").and_then(|v| v.as_str()) {
            Some("grant") => {
                let Some(grant) = res.get("grant").and_then(grant_from_json) else {
                    return;
                };
                // Signed duration only: the client's wall clock never
                // stretches (or shrinks) the remaining life.
                let Some(duration) = grant.expires_at.checked_sub(issued_at) else {
                    return;
                };
                if grant.identity != self.identity
                    || grant.attempt != *self.attempt.lock().unwrap()
                    || duration == 0
                    || duration > ADMISSION_TTL_SECS + ADMISSION_CLOCK_MARGIN_SECS
                    || !verify_grant_signature(
                        &self.owner_pubhex,
                        &self.room.id,
                        &grant,
                        &field("sig"),
                    )
                    || !verify_hex(
                        &self.owner_pubhex,
                        &emission_signing_message(&self.room.id, &grant, issued_at, &nonce, window),
                        &field("esig"),
                    )
                    || !self.consume_outstanding(window, &nonce)
                {
                    return;
                }
                // Authenticated monotonic path only: the local wall
                // clock is never compared with the owner's
                // `expires_at` here (a skewed client clock would
                // wait forever or drop the grant before renewal);
                // the deadline anchored below from the signed
                // duration is the sole production bound.
                self.gate.lock().unwrap().note_grant_authenticated(&grant);
                self.auth_reply_seq.fetch_add(1, Relaxed);
                // Anchor the monotonic deadline at FIRST receipt of
                // this revision, from the signed duration minus the
                // fixed 2 s margin. A duplicate of the same revision
                // (even arriving later) and any lower revision never
                // move it; only a strictly newer accepted emission
                // re-anchors.
                let received = Instant::now();
                let span = Duration::from_secs(duration);
                let stop_at = received + span.saturating_sub(Duration::from_secs(2));
                let renew_at = received + span / 2;
                {
                    let mut deadline = self.deadline.lock().unwrap();
                    let replace = match &*deadline {
                        None => true,
                        Some((attempt, revision, _, _)) => {
                            attempt != &grant.attempt || grant.revision > *revision
                        }
                    };
                    if replace {
                        *deadline =
                            Some((grant.attempt.clone(), grant.revision, stop_at, renew_at));
                    }
                }
                {
                    let mut last = self.last_grant.lock().unwrap();
                    let replace = match &*last {
                        None => true,
                        Some(current) => {
                            current.attempt != grant.attempt || grant.revision >= current.revision
                        }
                    };
                    if replace {
                        *last = Some(grant);
                    }
                }
            }
            Some("full") => {
                let (authority, attempt, identity) =
                    (field("authority"), field("attempt"), field("identity"));
                if identity == self.identity
                    && verify_room_full_signature(
                        &self.owner_pubhex,
                        &self.room.id,
                        &authority,
                        &attempt,
                        &identity,
                        &field("sig"),
                    )
                    && verify_hex(
                        &self.owner_pubhex,
                        &full_emission_signing_message(
                            &self.room.id,
                            &authority,
                            &attempt,
                            &identity,
                            issued_at,
                            &nonce,
                            window,
                        ),
                        &field("esig"),
                    )
                    && self.consume_outstanding(window, &nonce)
                {
                    self.gate
                        .lock()
                        .unwrap()
                        .note_room_full(broker, &attempt, now);
                    self.auth_reply_seq.fetch_add(1, Relaxed);
                }
            }
            Some("deny") => {
                let (authority, attempt, identity) =
                    (field("authority"), field("attempt"), field("identity"));
                let revision = res.get("revision").and_then(|v| v.as_u64()).unwrap_or(0);
                let expires_at = res.get("expires_at").and_then(|v| v.as_u64()).unwrap_or(0);
                let message = deny_signing_message(
                    &self.room.id,
                    &authority,
                    &attempt,
                    &identity,
                    revision,
                    expires_at,
                );
                let presented = AdmissionGrant {
                    identity: identity.clone(),
                    attempt: attempt.clone(),
                    authority: authority.clone(),
                    revision,
                    expires_at,
                };
                // Read into a plain bool first: no lock guard may be
                // live across the block below, which rotates the
                // attempt under `transition_lock`.
                let attempt_current = *self.attempt.lock().unwrap() == attempt;
                if identity == self.identity
                    && attempt_current
                    && verify_hex(&self.owner_pubhex, &message, &field("sig"))
                    && verify_hex(
                        &self.owner_pubhex,
                        &deny_emission_signing_message(
                            &self.room.id,
                            &presented,
                            issued_at,
                            &nonce,
                            window,
                        ),
                        &field("esig"),
                    )
                    && self.consume_outstanding(window, &nonce)
                {
                    // A signed deny ends this attempt in the same
                    // serialized transition block as the watchdog:
                    // attempt/revision are revalidated under
                    // `transition_lock` at apply time, so a deny that
                    // raced a watchdog revocation (or a successor
                    // grant) loses nothing twice and preserves the
                    // successor; the exact granted edge fires
                    // `on_lost` exactly once here.
                    self.apply_signed_deny(&attempt, revision);
                    self.auth_reply_seq.fetch_add(1, Relaxed);
                }
            }
            _ => {}
        }
    }
}

/// Applies the anchored conservative deadline on a short cadence,
/// independently of the manager thread: `Conn::open` can block for
/// seconds per broker/address (the closing margin is only 2 s), and
/// media must stop at `stop_at` whether or not that call returned.
fn transmitter_deadline_watchdog(client: Arc<ClientShared>) {
    while !client.stop.load(Relaxed) {
        client.enforce_conservative_deadline();
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn transmitter_manager(client: Arc<ClientShared>) {
    let mut brokers: Vec<ClientBroker> = client
        .brokers
        .iter()
        .enumerate()
        .map(|(index, url)| ClientBroker {
            url: url.clone(),
            is_reserve: Some(index) == client.reserve_index,
            failed_once: false,
            conn: None,
            opening: None,
            claim_used: String::new(),
            day_used: 0,
            last_ping: Instant::now(),
            next_try: Instant::now(),
        })
        .collect();
    let (open_tx, open_rx) = channel::<(usize, u64, Result<Conn>)>();
    let mut next_open_id: u64 = 0;
    let mut last_request: Option<Instant> = None;
    let mut last_renew: Option<Instant> = None;
    let mut last_presence: Option<Instant> = None;
    let mut presence_kind: Option<PresenceKind> = None;
    let mut presence_revision: u64 = 1;
    let mut last_reply_seq: u64 = 0;
    let mut answered_waiting_since: Option<Instant> = None;
    let mut last_connected_count: usize = 0;
    while !client.stop.load(Relaxed) {
        // The deadline is applied BEFORE any blocking network I/O
        // below (and by the watchdog while this thread is inside it):
        // a pending `Conn::open` must never stretch a lost grant.
        client.enforce_conservative_deadline();
        let now_wall = now_secs();
        let day = utc_day(now_wall);
        let claim = client.claim.lock().unwrap().clone();
        while let Ok((index, id, result)) = open_rx.try_recv() {
            let Some(broker) = brokers.get_mut(index) else {
                continue;
            };
            let Some(pending) = broker.opening.as_ref() else {
                continue;
            };
            if pending.id != id {
                continue;
            }
            let pending = broker.opening.take().unwrap();
            if client.stop.load(Relaxed)
                || pending.claim != claim
                || pending.day != day
                || broker.conn.is_some()
            {
                continue;
            }
            match result {
                Ok(conn) => broker.mark_connected(conn, &claim, day),
                Err(_) => {
                    broker.failed_once = true;
                    broker.next_try = Instant::now() + Duration::from_secs(2);
                }
            }
        }
        for (index, broker) in brokers.iter_mut().enumerate() {
            broker.rotate_if_stale(&claim, day);
            if broker.conn.is_none()
                && broker.opening.is_none()
                && Instant::now() >= broker.next_try
            {
                let topics = vec![
                    topic_viewer_v2(&client.room.token, day, &claim),
                    topic_viewer_v2(&client.room.token, day.saturating_sub(1), &claim),
                ];
                next_open_id = next_open_id.wrapping_add(1);
                let id = next_open_id;
                let cancel = Arc::new(AtomicBool::new(false));
                let thread_cancel = cancel.clone();
                let thread_url = broker.url.clone();
                let thread_tx = open_tx.clone();
                let spawned = std::thread::Builder::new()
                    .name("instscreen-tx-open".into())
                    .spawn(move || {
                        let result = Conn::open_cancellable(&thread_url, &topics, &thread_cancel);
                        let _ = thread_tx.send((index, id, result));
                    });
                match spawned {
                    Ok(_) => {
                        broker.opening = Some(PendingOpen {
                            id,
                            claim: claim.clone(),
                            day,
                            cancel,
                        });
                    }
                    Err(_) => {
                        broker.failed_once = true;
                        broker.next_try = Instant::now() + Duration::from_secs(2);
                    }
                }
            }
        }
        for broker in &mut brokers {
            let url = broker.url.clone();
            let mut dropped = false;
            if let Some(conn) = broker.conn.as_mut() {
                match conn.read_packet() {
                    Ok(Some((3, flags, body))) => {
                        if let Some((topic, payload)) = mqtt_parse_publish(flags, &body) {
                            client.handle_reply(&topic, &payload, &url);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => dropped = true,
                }
                if !dropped && broker.last_ping.elapsed() > Duration::from_secs(20) {
                    let _ = conn.ws.send(Message::binary(vec![0xC0, 0x00]));
                    broker.last_ping = Instant::now();
                }
            }
            if dropped {
                broker.conn = None;
                broker.failed_once = true;
                broker.next_try = Instant::now() + Duration::from_secs(1);
            }
        }
        let reply_seq = client.auth_reply_seq.load(Relaxed);
        if reply_seq != last_reply_seq {
            last_reply_seq = reply_seq;
            answered_waiting_since = None;
        }
        let all_primaries_failed = all_primaries_unavailable(&brokers, client.primary_count);
        let reserve_newly_active =
            if client.reserve_index.is_some() && !client.reserve_active.load(Relaxed) {
                let no_reply_due =
                    answered_waiting_since.is_some_and(|since| since.elapsed() >= RESERVE_AFTER);
                let activate = all_primaries_failed || no_reply_due;
                if activate {
                    client.reserve_active.store(true, Relaxed);
                }
                activate
            } else {
                false
            };
        if reserve_newly_active {
            last_request = None;
            last_renew = None;
        }
        let any_conn = brokers.iter().any(|b| b.conn.is_some());
        let admission_ready = client.admission_route_ready(&brokers);
        let connected_count = brokers.iter().filter(|b| b.conn.is_some()).count();
        let connections_changed = connected_count != last_connected_count;
        last_connected_count = connected_count;
        // Serialized snapshot-and-apply (monotonic deadline only, no
        // wall-clock expiry): derivation, validation, transition and
        // any deadline rotation happen under `transition_lock`, so a
        // watchdog revocation cannot land between analysis and apply.
        // Exactly-once: only the serialized winner of the Granted edge
        // reports it here; the watchdog reports its own win itself.
        let derivation = client.derive_and_apply(any_conn);
        let derived = derivation.state.clone();
        match derivation.transition {
            Some(StateTransition::Lost) => {
                (client.on_lost)();
                presence_kind = None;
            }
            Some(StateTransition::Gained) => (client.on_granted)(),
            None => {}
        }
        match &derived {
            TransmitterState::Waiting => {
                if admission_ready
                    && last_request.is_none_or(|t| t.elapsed() >= client.request_retry)
                    && client.send_request(&mut brokers)
                {
                    last_request = Some(Instant::now());
                    if answered_waiting_since.is_none() {
                        answered_waiting_since = Some(Instant::now());
                    }
                }
            }
            TransmitterState::Granted(grant) => {
                if derivation.renew_due
                    && admission_ready
                    && last_renew.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                    && client.send_renew(&mut brokers, grant)
                {
                    last_renew = Some(Instant::now());
                    if answered_waiting_since.is_none() {
                        answered_waiting_since = Some(Instant::now());
                    }
                }
            }
            TransmitterState::RoomFull => {}
        }
        let desired = if matches!(derived, TransmitterState::Granted(_)) {
            PresenceKind::Live
        } else {
            PresenceKind::Online
        };
        let renew_due = last_presence.is_none_or(|t| t.elapsed() >= PRESENCE_RENEW_AFTER);
        if any_conn && (connections_changed || presence_kind != Some(desired) || renew_due) {
            if presence_kind != Some(desired) {
                presence_revision = presence_revision.saturating_add(1);
            }
            client.publish_presence(&mut brokers, desired, false, presence_revision);
            presence_kind = Some(desired);
            last_presence = Some(Instant::now());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for broker in &mut brokers {
        if let Some(pending) = broker.opening.take() {
            pending.cancel.store(true, Relaxed);
        }
    }
    // Stop: signed releases bound to the exact grant held free the
    // slot at the owner at once (no grant held, nothing to free),
    // and the sealed offline retires this transmitter's presence.
    // The session closes its routes/peers before this runs (its drop
    // order), so media is already stopped when the slot frees.
    if let Some(grant) = client.last_grant.lock().unwrap().clone() {
        for source in client.sources.lock().unwrap().iter().copied() {
            client.send_release_one(&mut brokers, source, &grant);
        }
    }
    client.publish_presence(&mut brokers, PresenceKind::Online, true, presence_revision);
}

// ---------- simulated MQTT broker for tests (loopback WebSocket) ----------

/// Test-only in-process MQTT broker over loopback WebSocket: echoes the
/// `mqtt` subprotocol, answers CONNECT/SUBSCRIBE/PINGREQ with the MQTT
/// decoder already in this module, records every PUBLISH with its RETAIN
/// flag and the Will registered at CONNECT, and suppresses that Will
/// after DISCONNECT (publishing it only on abrupt drop). Client publishes
/// are routed to every other connected client (subscriptions untracked;
/// receivers ignore foreign topics), and tests may also read the
/// recorded/retained publishes or inject publishes directly. No internet,
/// GPU or display is involved.
#[cfg(test)]
pub(crate) mod simulated_broker {
    use super::*;
    use std::net::{Shutdown, TcpListener};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Debug)]
    pub(crate) struct RecordedPublish {
        pub topic: String,
        pub payload: Vec<u8>,
        #[allow(dead_code)]
        pub retain: bool,
    }

    struct BrokerState {
        recorded: Mutex<Vec<RecordedPublish>>,
        retained: Mutex<BTreeMap<String, Vec<u8>>>,
        // Shutdown clones of every accepted socket, closed on Drop.
        clients: Mutex<Vec<TcpStream>>,
        // One outbound queue per accepted socket, fed by `publish` tests
        // and by publish routing between clients (id, queue).
        outbound: Mutex<Vec<(u64, Sender<Vec<u8>>)>>,
        next_client_id: std::sync::atomic::AtomicU64,
        registered_wills: Mutex<Vec<(String, Vec<u8>, bool)>>,
        connects: AtomicUsize,
        disconnects: AtomicUsize,
        drop_replies: AtomicBool,
        hold_handshake: AtomicBool,
        mute_publishes: AtomicBool,
    }

    pub(crate) struct SimulatedBroker {
        url: String,
        state: Arc<BrokerState>,
        stop: Arc<AtomicBool>,
        reject: Arc<AtomicBool>,
        accept_thread: Option<JoinHandle<()>>,
    }

    fn read_mqtt_str(body: &[u8], pos: &mut usize) -> Option<String> {
        let len = u16::from_be_bytes([*body.get(*pos)?, *body.get(*pos + 1)?]) as usize;
        *pos += 2;
        let raw = body.get(*pos..*pos + len)?;
        *pos += len;
        String::from_utf8(raw.to_vec()).ok()
    }

    fn record_publish(state: &BrokerState, topic: &str, payload: &[u8], retain: bool) {
        state.recorded.lock().unwrap().push(RecordedPublish {
            topic: topic.to_string(),
            payload: payload.to_vec(),
            retain,
        });
        if retain {
            let mut retained = state.retained.lock().unwrap();
            if payload.is_empty() {
                retained.remove(topic);
            } else {
                retained.insert(topic.to_string(), payload.to_vec());
            }
        }
    }

    #[allow(clippy::result_large_err)]
    fn echo_mqtt_subprotocol(
        request: &tungstenite::http::Request<()>,
        mut response: tungstenite::http::Response<()>,
    ) -> std::result::Result<
        tungstenite::http::Response<()>,
        tungstenite::http::Response<Option<String>>,
    > {
        if let Some(protocol) = request.headers().get("Sec-WebSocket-Protocol") {
            response
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", protocol.clone());
        }
        Ok(response)
    }

    /// Returns true when the connection must close (DISCONNECT received).
    fn handle_packet(
        state: &BrokerState,
        sender_id: u64,
        will: &mut Option<(String, Vec<u8>, bool)>,
        ws: &mut WebSocket<TcpStream>,
        ty: u8,
        flags: u8,
        body: &[u8],
    ) -> bool {
        match ty {
            1 => {
                // CONNECT: parse the Will (topic + payload) registered here.
                let mut pos = 10;
                let _client_id = read_mqtt_str(body, &mut pos);
                let connect_flags = body.get(7).copied().unwrap_or(0);
                if connect_flags & 0x04 != 0 {
                    let will_retain = connect_flags & 0x20 != 0;
                    let will_topic = read_mqtt_str(body, &mut pos);
                    let will_payload = body.get(pos..pos + 2).and_then(|len| {
                        let len = u16::from_be_bytes([len[0], len[1]]) as usize;
                        body.get(pos + 2..pos + 2 + len).map(|p| p.to_vec())
                    });
                    if let (Some(topic), Some(payload)) = (will_topic, will_payload) {
                        *will = Some((topic.clone(), payload.clone(), will_retain));
                        state
                            .registered_wills
                            .lock()
                            .unwrap()
                            .push((topic, payload, will_retain));
                    }
                }
                state.connects.fetch_add(1, Ordering::Relaxed);
                let _ = ws.send(Message::binary(vec![0x20, 0x02, 0x00, 0x00])); // CONNACK
                false
            }
            8 => {
                // SUBSCRIBE: echo the packet id in a SUBACK (topics are not
                // tracked; tests read recorded publishes directly).
                let pid = [
                    body.first().copied().unwrap_or(0),
                    body.get(1).copied().unwrap_or(0),
                ];
                let _ = ws.send(Message::binary(vec![0x90, 0x03, pid[0], pid[1], 0x00]));
                false
            }
            3 => {
                if state.mute_publishes.load(Ordering::Relaxed) {
                    return false;
                }
                if let Some((topic, payload)) = mqtt_parse_publish(flags, body) {
                    record_publish(state, &topic, &payload, flags & 1 != 0);
                    // Route to every other connected client, as a real
                    // broker would to its subscribers (subscriptions are
                    // not tracked; receivers ignore foreign topics).
                    if !(state.drop_replies.load(Ordering::Relaxed) && topic.contains("/v/")) {
                        let packet = if flags & 1 != 0 {
                            mqtt_publish_retained(&topic, &payload)
                        } else {
                            mqtt_publish(&topic, &payload)
                        };
                        for (id, tx) in state.outbound.lock().unwrap().iter() {
                            if *id != sender_id {
                                let _ = tx.send(packet.clone());
                            }
                        }
                    }
                }
                false
            }
            12 => {
                let _ = ws.send(Message::binary(vec![0xD0, 0x00])); // PINGRESP
                false
            }
            14 => {
                state.disconnects.fetch_add(1, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    fn client_thread(
        state: Arc<BrokerState>,
        id: u64,
        stream: TcpStream,
        outbound: Receiver<Vec<u8>>,
    ) {
        // The accept loop polls a nonblocking listener; accepted sockets
        // inherit that mode on Windows, which would make every later read
        // fail with WouldBlock. The broker session itself blocks.
        let _ = stream.set_nonblocking(false);
        if let Ok(socket) = stream.try_clone() {
            state.clients.lock().unwrap().push(socket);
        }
        while state.hold_handshake.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let Ok(mut ws) = tungstenite::accept_hdr(stream, echo_mqtt_subprotocol) else {
            return;
        };
        // Short read timeout so queued test publishes are flushed between
        // reads; partial frames survive WouldBlock exactly as on the client.
        let _ = ws
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(50)));
        let mut will: Option<(String, Vec<u8>, bool)> = None;
        let mut graceful = false;
        let mut buf = Vec::new();
        'read: loop {
            while let Ok(bytes) = outbound.try_recv() {
                let _ = ws.send(Message::binary(bytes));
            }
            match ws.read() {
                Ok(Message::Binary(bytes)) => {
                    buf.extend_from_slice(&bytes);
                    while let Some((ty, flags, body)) = mqtt_next(&mut buf) {
                        if handle_packet(&state, id, &mut will, &mut ws, ty, flags, &body) {
                            graceful = true;
                            break 'read;
                        }
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = ws.send(Message::Pong(payload));
                }
                Ok(Message::Pong(_)) => {}
                Ok(_) => continue,
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
        if !graceful && let Some((topic, payload, retain)) = will {
            record_publish(&state, &topic, &payload, retain);
        }
    }

    impl SimulatedBroker {
        pub(crate) fn start() -> Self {
            Self::start_with_reject(false)
        }

        /// Listener bound but dropping every connection until `set_reject(false)`:
        /// lets one URL fail first and later "return" without changing ports.
        pub(crate) fn start_rejecting() -> Self {
            Self::start_with_reject(true)
        }

        pub(crate) fn set_reject(&self, reject: bool) {
            self.reject.store(reject, Ordering::Relaxed);
        }

        pub(crate) fn set_drop_replies(&self, drop: bool) {
            self.state.drop_replies.store(drop, Ordering::Relaxed);
        }

        pub(crate) fn set_hold_handshake(&self, hold: bool) {
            self.state.hold_handshake.store(hold, Ordering::Relaxed);
        }

        pub(crate) fn set_mute_publishes(&self, mute: bool) {
            self.state.mute_publishes.store(mute, Ordering::Relaxed);
        }

        pub(crate) fn drop_clients(&self) {
            for socket in self.state.clients.lock().unwrap().iter() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }

        fn start_with_reject(reject: bool) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind simulated broker");
            let port = listener.local_addr().unwrap().port();
            let state = Arc::new(BrokerState {
                recorded: Mutex::new(Vec::new()),
                retained: Mutex::new(BTreeMap::new()),
                clients: Mutex::new(Vec::new()),
                outbound: Mutex::new(Vec::new()),
                next_client_id: std::sync::atomic::AtomicU64::new(1),
                registered_wills: Mutex::new(Vec::new()),
                connects: AtomicUsize::new(0),
                disconnects: AtomicUsize::new(0),
                drop_replies: AtomicBool::new(false),
                hold_handshake: AtomicBool::new(false),
                mute_publishes: AtomicBool::new(false),
            });
            let stop = Arc::new(AtomicBool::new(false));
            let reject = Arc::new(AtomicBool::new(reject));
            let thread_state = state.clone();
            let thread_stop = stop.clone();
            let thread_reject = reject.clone();
            let accept_thread = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if thread_reject.load(Ordering::Relaxed) {
                                drop(stream);
                                continue;
                            }
                            let s = thread_state.clone();
                            let (out_tx, out_rx) = channel();
                            let id = s
                                .next_client_id
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            s.outbound.lock().unwrap().push((id, out_tx));
                            std::thread::spawn(move || client_thread(s, id, stream, out_rx));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url: format!("ws://127.0.0.1:{port}/mqtt"),
                state,
                stop,
                reject,
                accept_thread: Some(accept_thread),
            }
        }

        pub(crate) fn url(&self) -> String {
            self.url.clone()
        }

        /// Test-only fan-out: queue one PUBLISH packet to every connected
        /// client with the given RETAIN flag (subscriptions are not tracked;
        /// the integrated tests use a single viewer client). A retained
        /// publish also updates the retained store echoed by `retained`.
        pub(crate) fn publish(&self, topic: &str, payload: &[u8], retain: bool) {
            if retain {
                let mut retained = self.state.retained.lock().unwrap();
                if payload.is_empty() {
                    retained.remove(topic);
                } else {
                    retained.insert(topic.to_string(), payload.to_vec());
                }
            }
            let packet = if retain {
                mqtt_publish_retained(topic, payload)
            } else {
                mqtt_publish(topic, payload)
            };
            for (_, tx) in self.state.outbound.lock().unwrap().iter() {
                let _ = tx.send(packet.clone());
            }
        }

        pub(crate) fn recorded(&self) -> Vec<RecordedPublish> {
            self.state.recorded.lock().unwrap().clone()
        }

        pub(crate) fn retained(&self, topic: &str) -> Option<Vec<u8>> {
            self.state.retained.lock().unwrap().get(topic).cloned()
        }

        pub(crate) fn registered_wills(&self) -> Vec<(String, Vec<u8>, bool)> {
            self.state.registered_wills.lock().unwrap().clone()
        }

        pub(crate) fn connect_count(&self) -> usize {
            self.state.connects.load(Ordering::Relaxed)
        }

        pub(crate) fn disconnect_count(&self) -> usize {
            self.state.disconnects.load(Ordering::Relaxed)
        }

        /// Polls `predicate` for up to 2s (short loopback bound, no network waits).
        pub(crate) fn wait_for(&self, description: &str, mut predicate: impl FnMut(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if predicate(self) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("broker MQTT simulado: tempo esgotado aguardando {description}");
        }
    }

    impl Drop for SimulatedBroker {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.accept_thread.take() {
                let _ = t.join();
            }
            for socket in self.state.clients.lock().unwrap().iter() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
    }

    /// Decrypts a recorded presence payload with a fictitious token.
    pub(crate) fn presence_notice_for(
        token: &str,
        payload: &[u8],
    ) -> Option<(PresenceNotice, bool, bool)> {
        open_presence_notice(&key_for(token), &topic_presence(token), payload)
    }
}

// ---------- minimal MQTT 3.1.1 ----------

fn put_len(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let mut b = (n % 128) as u8;
        n /= 128;
        if n > 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn packet(header: u8, body: Vec<u8>) -> Vec<u8> {
    let mut p = vec![header];
    put_len(&mut p, body.len());
    p.extend(body);
    p
}

fn mqtt_connect_packet(
    client_id: &str,
    keepalive: u16,
    will: Option<(&str, &[u8], bool)>,
) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, "MQTT");
    b.push(4); // protocol level 3.1.1
    let mut flags = 0x02; // clean session
    if let Some((_, _, will_retain)) = will {
        flags |= 0x04; // Will flag, QoS 0
        if will_retain {
            flags |= 0x20;
        }
    }
    b.push(flags);
    b.extend_from_slice(&keepalive.to_be_bytes());
    put_str(&mut b, client_id);
    if let Some((will_topic, will_payload, _)) = will {
        put_str(&mut b, will_topic);
        // MQTT 3.1.1 §3.1.3.3: Will Message length (u16 BE) before the bytes.
        // Internal payloads are short; fail loudly instead of truncating.
        let will_len = u16::try_from(will_payload.len()).expect("Will Message excede u16");
        b.extend_from_slice(&will_len.to_be_bytes());
        b.extend_from_slice(will_payload);
    }
    packet(0x10, b)
}

pub fn mqtt_connect(client_id: &str, keepalive: u16) -> Vec<u8> {
    mqtt_connect_packet(client_id, keepalive, None)
}

pub fn mqtt_connect_with_will(
    client_id: &str,
    keepalive: u16,
    will_topic: &str,
    will_payload: &[u8],
    will_retain: bool,
) -> Vec<u8> {
    mqtt_connect_packet(
        client_id,
        keepalive,
        Some((will_topic, will_payload, will_retain)),
    )
}

pub fn mqtt_subscribe(id: u16, topic: &str) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    put_str(&mut b, topic);
    b.push(0);
    packet(0x82, b)
}

fn mqtt_publish_packet(header: u8, topic: &str, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, topic);
    b.extend_from_slice(payload);
    packet(header, b)
}

pub fn mqtt_publish(topic: &str, payload: &[u8]) -> Vec<u8> {
    mqtt_publish_packet(0x30, topic, payload)
}

pub fn mqtt_publish_retained(topic: &str, payload: &[u8]) -> Vec<u8> {
    mqtt_publish_packet(0x31, topic, payload)
}

/// Pops one complete MQTT packet from `buf`: (type, flags, body).
pub fn mqtt_next(buf: &mut Vec<u8>) -> Option<(u8, u8, Vec<u8>)> {
    if buf.len() < 2 {
        return None;
    }
    let (mut len, mut mul, mut i) = (0usize, 1usize, 1usize);
    loop {
        let b = *buf.get(i)?;
        len += (b & 0x7f) as usize * mul;
        i += 1;
        if b & 0x80 == 0 {
            break;
        }
        mul *= 128;
        if i > 4 {
            buf.clear();
            return None;
        }
    }
    if buf.len() < i + len {
        return None;
    }
    let (ty, flags) = (buf[0] >> 4, buf[0] & 0x0f);
    let body = buf[i..i + len].to_vec();
    buf.drain(..i + len);
    Some((ty, flags, body))
}

/// PUBLISH body -> (topic, payload). QoS 0 only (no packet id).
pub fn mqtt_parse_publish(flags: u8, body: &[u8]) -> Option<(String, Vec<u8>)> {
    let tl = u16::from_be_bytes([*body.first()?, *body.get(1)?]) as usize;
    let topic = String::from_utf8(body.get(2..2 + tl)?.to_vec()).ok()?;
    let mut rest = 2 + tl;
    if (flags >> 1) & 3 > 0 {
        rest += 2;
    }
    Some((topic, body.get(rest..)?.to_vec()))
}

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

struct Conn {
    ws: Ws,
    buf: Vec<u8>,
    // Complete packets read while waiting for SUBACKs (e.g. retained presence),
    // delivered in order by `read_packet` once the connection is open.
    pending: VecDeque<(u8, u8, Vec<u8>)>,
}

impl Conn {
    fn open(url: &str, topics: &[String]) -> Result<Self> {
        Self::open_inner(url, topics, None, None)
    }

    fn open_with_will(
        url: &str,
        topics: &[String],
        will: Option<(&str, &[u8], bool)>,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        Self::open_inner(url, topics, will, Some(cancel))
    }

    fn open_cancellable(url: &str, topics: &[String], cancel: &AtomicBool) -> Result<Self> {
        Self::open_inner(url, topics, None, Some(cancel))
    }

    fn open_inner(
        url: &str,
        topics: &[String],
        will: Option<(&str, &[u8], bool)>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self> {
        let cancelled = || cancel.is_some_and(|c| c.load(Relaxed));
        if cancelled() {
            bail!("cancelado");
        }
        let mut req = tungstenite::client::IntoClientRequest::into_client_request(url)?;
        req.headers_mut()
            .insert("Sec-WebSocket-Protocol", "mqtt".parse()?);
        let uri = req.uri();
        let host = uri
            .host()
            .ok_or_else(|| anyhow!("URL de broker sem host: {url}"))?;
        let is_tls = uri
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("wss"));
        let port = uri.port_u16().unwrap_or(if is_tls { 443 } else { 80 });
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .with_context(|| format!("resolver {host}:{port}"))?
            .collect();
        let mut tcp = None;
        let mut last_err = None;
        for addr in addrs {
            if cancelled() {
                bail!("cancelado");
            }
            match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            last_err
                .map(anyhow::Error::from)
                .unwrap_or_else(|| anyhow!("sem endereço para {host}:{port}"))
        })?;
        if cancelled() {
            bail!("cancelado");
        }
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let (mut ws, _) =
            tungstenite::client_tls(req, tcp).map_err(|e| anyhow!("conectar {url}: {e}"))?;
        if cancelled() {
            bail!("cancelado");
        }
        // Cancellable opens poll in short slices so cancellation is observed
        // during CONNACK/SUBACK waits; ordinary opens keep the 5 s timeout.
        if cancel.is_some() {
            set_timeout(&ws, Some(Duration::from_millis(100)));
        } else {
            set_timeout(&ws, Some(Duration::from_secs(5)));
        }
        let id = format!("is-{:016x}", rand::random::<u64>());
        let connect = match will {
            Some((will_topic, will_payload, will_retain)) => {
                mqtt_connect_with_will(&id, 30, will_topic, will_payload, will_retain)
            }
            None => mqtt_connect(&id, 30),
        };
        ws.send(Message::binary(connect))?;
        let mut c = Conn {
            ws,
            buf: Vec::new(),
            pending: VecDeque::new(),
        };
        let conn_deadline = Instant::now() + Duration::from_secs(5);
        let connack = loop {
            if cancelled() {
                bail!("cancelado");
            }
            match c.read_packet_raw()? {
                Some(pkt) => break Some(pkt),
                None if cancel.is_some() && Instant::now() < conn_deadline => continue,
                None => break None,
            }
        };
        match connack {
            Some((2, _, body)) if body.get(1) == Some(&0) => {}
            other => bail!("CONNACK inesperado: {other:?}"),
        }
        for (i, topic) in topics.iter().enumerate() {
            if cancelled() {
                bail!("cancelado");
            }
            let pid = (i as u16) + 1;
            c.ws.send(Message::binary(mqtt_subscribe(pid, topic)))?;
            // Wait for SUBACK (type 9) so callers never race SUBSCRIBE vs PUBLISH.
            let sub_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if cancelled() {
                    bail!("cancelado");
                }
                if Instant::now() >= sub_deadline {
                    bail!("tempo esgotado aguardando SUBACK");
                }
                match c.read_packet_raw()? {
                    Some((9, _, body)) if body.len() >= 3 && body[0..2] == pid.to_be_bytes() => {
                        if body[2] == 0x80 {
                            bail!("SUBSCRIBE recusado pelo broker");
                        }
                        break;
                    }
                    Some(pkt) => {
                        c.pending.push_back(pkt);
                        continue;
                    }
                    None if cancel.is_some() => continue,
                    None => bail!("tempo esgotado aguardando SUBACK"),
                }
            }
        }
        if cancelled() {
            bail!("cancelado");
        }
        set_timeout(&c.ws, Some(Duration::from_millis(250)));
        Ok(c)
    }

    /// Ok(None) on read timeout. Packets queued during `open` come first, in order.
    fn read_packet(&mut self) -> Result<Option<(u8, u8, Vec<u8>)>> {
        if let Some(pkt) = self.pending.pop_front() {
            return Ok(Some(pkt));
        }
        self.read_packet_raw()
    }

    /// Same as `read_packet` with a shorter socket wait, restoring the normal
    /// 250 ms timeout afterwards. Used to drain already-queued frames without
    /// requiring an idle window before publishing.
    fn read_packet_with_timeout(&mut self, timeout: Duration) -> Result<Option<(u8, u8, Vec<u8>)>> {
        if let Some(pkt) = self.pending.pop_front() {
            return Ok(Some(pkt));
        }
        if let Some(pkt) = mqtt_next(&mut self.buf) {
            return Ok(Some(pkt));
        }
        set_timeout(&self.ws, Some(timeout));
        let res = self.read_packet_raw();
        set_timeout(&self.ws, Some(Duration::from_millis(250)));
        res
    }

    fn read_packet_raw(&mut self) -> Result<Option<(u8, u8, Vec<u8>)>> {
        loop {
            if let Some(p) = mqtt_next(&mut self.buf) {
                return Ok(Some(p));
            }
            match self.ws.read() {
                Ok(Message::Binary(b)) => self.buf.extend_from_slice(&b),
                Ok(Message::Close(_)) => bail!("broker fechou"),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn set_timeout(ws: &Ws, t: Option<Duration>) {
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(t);
        }
        MaybeTlsStream::NativeTls(s) => {
            let _ = s.get_ref().set_read_timeout(t);
        }
        _ => {}
    }
}

// ---------- host side ----------

#[derive(serde::Serialize, serde::Deserialize)]
struct Envelope {
    /// viewer id (reply topic)
    v: String,
    ts: u64,
    body: serde_json::Value,
}

pub struct Relay {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    pub connected: Arc<Mutex<Vec<bool>>>,
    presence: PresenceHandle,
    handler: Arc<Mutex<Option<Handler>>>,
    /// Owner admission authority of this publisher (absent on joiner
    /// publishers, whose media gate is the session's transmitter client).
    admission: Option<Arc<OwnerAdmission>>,
    /// Whether this publisher may currently answer media offers. Owner
    /// publishers hold it only while the owner's own capture grant is
    /// valid; legacy publishers are granted at start.
    media_granted: Arc<AtomicBool>,
    /// The owner's self-capture lease over `admission` (renewals,
    /// fail-close before slot reuse); absent on joiner publishers.
    lease: Option<Arc<CaptureLease>>,
}

impl Relay {
    /// Presence state of this publisher: flipping the kind reuses these same
    /// host loops, which publish/renew the new revision on every broker.
    pub(crate) fn presence(&self) -> PresenceHandle {
        self.presence.clone()
    }

    #[allow(dead_code)]
    pub fn start(cfg: RelayConfig, room: &Room, handler: Handler) -> Result<Self> {
        // A relay started for a live session announces `Live` with its handler.
        Self::start_inner(
            cfg,
            room,
            PresenceKind::Live,
            Some(handler),
            Some(OwnerAdmissionConfig::ephemeral()),
            true,
            true,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_test_plan(
        plan: BrokerPlan,
        room: &Room,
        handler: Handler,
    ) -> Result<Self> {
        Self::start_inner_with_plan(
            plan,
            room,
            PresenceKind::Live,
            Some(handler),
            Some(OwnerAdmissionConfig::ephemeral()),
            true,
            true,
            None,
        )
    }

    /// Live session publisher whose room authority is supplied by the
    /// caller (the persisted owner key, seeded grants and snapshot writer
    /// of the fixed room; ephemeral otherwise). The publisher admits its
    /// own capture slot before any media offer can be answered.
    pub(crate) fn start_with_admission(
        cfg: RelayConfig,
        room: &Room,
        handler: Handler,
        authority: OwnerAdmissionConfig,
    ) -> Result<Self> {
        Self::start_inner(
            cfg,
            room,
            PresenceKind::Live,
            Some(handler),
            Some(authority),
            true,
            true,
            None,
        )
    }

    /// Publisher of a transmitter joining somebody else's room: it carries
    /// media offers for its own session but owns no room presence and no
    /// admission authority. It subscribes ONLY to this transmitter's
    /// demarcated host topic (`topic_transmitter_host_v2`, derived
    /// from its identity) — never the owner's host topic or legacy v1 —
    /// so it can never answer, or wait-stall, an offer addressed to the
    /// owner. The session's transmitter client gates the handler until
    /// the room owner's signed grant arrives.
    pub(crate) fn start_joiner(
        cfg: RelayConfig,
        room: &Room,
        handler: Handler,
        identity: &str,
    ) -> Result<Self> {
        Self::start_inner(
            cfg,
            room,
            PresenceKind::Online,
            Some(handler),
            None,
            false,
            false,
            Some(identity.to_string()),
        )
    }

    /// Publisher without a capture yet (the GUI owner idling in `Online`):
    /// announces `initial` on every broker and admits nothing until
    /// `set_handler` installs the capture handler.
    #[allow(dead_code)]
    pub(crate) fn start_with_presence(
        cfg: RelayConfig,
        room: &Room,
        initial: PresenceKind,
    ) -> Result<Self> {
        Self::start_inner(
            cfg,
            room,
            initial,
            None,
            Some(OwnerAdmissionConfig::ephemeral()),
            false,
            true,
            None,
        )
    }

    /// Owner publisher carrying the room's admission authority even while
    /// `Online` without a capture: requests are arbitrated and signed from
    /// the first moment; only media offers wait for the capture grant.
    pub(crate) fn start_with_presence_admission(
        cfg: RelayConfig,
        room: &Room,
        initial: PresenceKind,
        authority: OwnerAdmissionConfig,
    ) -> Result<Self> {
        Self::start_inner(cfg, room, initial, None, Some(authority), false, true, None)
    }

    /// This publisher's admission authority, when it owns the room.
    #[allow(dead_code)]
    pub(crate) fn admission(&self) -> Option<Arc<OwnerAdmission>> {
        self.admission.clone()
    }

    /// Invite link carrying this publisher's owner public-key anchor when
    /// it owns the room; the legacy link otherwise.
    pub(crate) fn invite_link(&self, room: &Room) -> String {
        let cfg = RelayConfig {
            brokers: Vec::new(),
        };
        match &self.admission {
            Some(authority) => cfg.link_with_pubkey(room, authority.pubhex()),
            None => cfg.link(room),
        }
    }

    /// Admits (or re-checks) this publisher's own capture slot under its
    /// authority and keeps it renewed for the capture's whole life
    /// (the lease thread fail-closes the gate, and any registered
    /// media-loss callback, before the slot could ever be reused).
    /// Anything but `Granted` keeps every media route closed while
    /// presence/handler stay untouched and no slot is held (the
    /// caller decides when to ask again).
    pub(crate) fn admit_capture(&self) -> AdmissionDecision {
        let Some(lease) = &self.lease else {
            self.media_granted.store(true, Relaxed);
            return AdmissionDecision::Granted(AdmissionGrant {
                identity: String::new(),
                attempt: String::new(),
                authority: String::new(),
                revision: 0,
                expires_at: now_secs(),
            });
        };
        lease.admit_self("dono-captura", TransmitterSource::Screen)
    }

    /// Releases this publisher's capture slot: the lease closes the
    /// media gate and any registered callback (routes/peers) BEFORE
    /// freeing the slot with the exact grant held.
    pub(crate) fn release_capture(&self) {
        match &self.lease {
            Some(lease) => lease.release(),
            None => self.media_granted.store(false, Relaxed),
        }
    }

    /// The shared media gate handle (sessions wire the same atomic
    /// into their hub, so LAN HTTP honors the owner's grant too).
    pub(crate) fn media_gate_handle(&self) -> Arc<AtomicBool> {
        self.media_granted.clone()
    }

    /// Registers the callback fired when the capture grant is lost
    /// (renewal refused / persistence failing past the conservative
    /// deadline): sessions close their hub (every peer) through it.
    /// Replays immediately if the loss already happened.
    pub(crate) fn set_on_media_lost(&self, cb: AdmissionCallback) {
        if let Some(lease) = &self.lease {
            lease.set_on_lost(cb);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn media_granted(&self) -> bool {
        self.media_granted.load(Relaxed)
    }

    /// Installs (or, with `None`, removes) the capture handler. Only the slot
    /// is locked, and only to swap the `Arc`; the host loops clone it out
    /// before calling, so the lock is never held during `handle_offer`.
    pub(crate) fn set_handler(&self, handler: Option<Handler>) {
        *self.handler.lock().unwrap() = handler;
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        cfg: RelayConfig,
        room: &Room,
        initial: PresenceKind,
        handler: Option<Handler>,
        authority_cfg: Option<OwnerAdmissionConfig>,
        self_admit: bool,
        presence_enabled: bool,
        joiner_identity: Option<String>,
    ) -> Result<Self> {
        Self::start_inner_with_plan(
            cfg.broker_plan(),
            room,
            initial,
            handler,
            authority_cfg,
            self_admit,
            presence_enabled,
            joiner_identity,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner_with_plan(
        plan: BrokerPlan,
        room: &Room,
        initial: PresenceKind,
        handler: Option<Handler>,
        authority_cfg: Option<OwnerAdmissionConfig>,
        self_admit: bool,
        presence_enabled: bool,
        joiner_identity: Option<String>,
    ) -> Result<Self> {
        let routes = plan.routes();
        if routes.is_empty() {
            bail!("nenhum broker configurado");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let key = key_for(&room.token);
        let connected = Arc::new(Mutex::new(vec![false; routes.len()]));
        let presence =
            PresenceHandle::with_enabled(new_presence_instance(), initial, presence_enabled);
        // The admission epoch is this publisher's presence instance: a
        // restarted owner always arbitrates as a new epoch, and its grants
        // are bound to it by signature.
        let admission = authority_cfg.map(|acfg| {
            let epoch = presence.snapshot().0;
            // Seeding above stays on the wall clock (restart semantics);
            // from here on the authority decides slot reuse on its
            // monotonic life clock, so a wall jump cannot expire live
            // grants early. The capture lease below reuses this clock.
            let mut authority = OwnerAdmission::new(&room.id, epoch, acfg, now_secs());
            authority.install_monotonic_life_clock();
            Arc::new(authority)
        });
        let (media_granted, lease) = match &admission {
            Some(authority) => {
                let gate = Arc::new(AtomicBool::new(false));
                let lease = CaptureLease::start(authority.clone(), gate.clone());
                (gate, Some(lease))
            }
            None => (Arc::new(AtomicBool::new(true)), None),
        };
        let handler_slot = Arc::new(Mutex::new(handler));
        // Offers can arrive through several brokers at once; run the handler
        // once per authenticated offer and deliver that same response on every
        // route that received it.
        let seen: Arc<Mutex<HostOfferBook>> = Arc::default();
        let mut threads = Vec::new();
        for (i, url) in routes.iter().enumerate() {
            let (
                url,
                thread_stop,
                handler,
                connected,
                seen,
                presence,
                admission,
                media,
                joiner_identity,
            ) = (
                url.clone(),
                stop.clone(),
                handler_slot.clone(),
                connected.clone(),
                seen.clone(),
                presence.clone(),
                admission.clone(),
                media_granted.clone(),
                joiner_identity.clone(),
            );
            let room_id = room.id.clone();
            let token = room.token.clone();
            let spawned = std::thread::Builder::new()
                .name("instscreen-relay".into())
                .spawn(move || {
                    let mut backoff = Duration::from_secs(1);
                    let mut conn_generation = 0u64;
                    while !thread_stop.load(Relaxed) {
                        let started = Instant::now();
                        let was_ok = AtomicBool::new(false);
                        conn_generation = conn_generation.saturating_add(1);
                        let r = host_loop(
                            &url,
                            &room_id,
                            &token,
                            &key,
                            &handler,
                            &thread_stop,
                            &seen,
                            &presence,
                            &admission,
                            &media,
                            &joiner_identity,
                            i,
                            conn_generation,
                            &|ok| {
                                if ok {
                                    was_ok.store(true, Relaxed);
                                }
                                connected.lock().unwrap()[i] = ok
                            },
                        );
                        connected.lock().unwrap()[i] = false;
                        if was_ok.load(Relaxed) && started.elapsed() > Duration::from_secs(15) {
                            backoff = Duration::from_secs(1);
                        }
                        if let Err(e) = r {
                            eprintln!("[relay] {url}: {e:#}");
                        }
                        let until = Instant::now() + backoff;
                        while Instant::now() < until && !thread_stop.load(Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                });
            match spawned {
                Ok(handle) => threads.push(handle),
                Err(e) => {
                    // Never leave already-spawned broker threads orphaned on
                    // the shared stop flag nobody will ever set again.
                    stop.store(true, Relaxed);
                    for t in threads.drain(..) {
                        let _ = t.join();
                    }
                    return Err(e.into());
                }
            }
        }
        let relay = Self {
            stop,
            threads,
            connected,
            presence,
            handler: handler_slot,
            admission,
            media_granted,
            lease,
        };
        if self_admit && relay.admission.is_some() {
            // This publisher already carries a running capture
            // (handler installed): retry through quarantine/full in
            // the background instead of a one-shot check.
            if let Some(lease) = &relay.lease {
                lease.admit_self_retry("dono-captura", TransmitterSource::Screen);
            }
        }
        Ok(relay)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        // The capture lease stops first (gate closed, media-loss
        // callback fired, slot freed with the exact grant): the
        // persisted snapshot then reflects that this epoch's own
        // capture ended, while other transmitters' grants stay
        // seeded/quarantined for the next epoch.
        if let Some(lease) = &self.lease {
            lease.release();
        }
        // Only a connected route has a goodbye to publish. One still opening
        // (up to 5 s per address with the broker unreachable) sees `stop` and
        // ends by itself: this drop runs on the UI thread.
        let deadline = Instant::now() + GOODBYE_WAIT;
        for (i, t) in self.threads.drain(..).enumerate() {
            while !t.is_finished() && self.connected.lock().unwrap()[i] && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // A route still ending must not keep the session's hub alive.
        self.set_handler(None);
    }
}

struct HostOfferTarget {
    route: (usize, u64),
    reply_topic: String,
    key: [u8; 32],
    is_v2: bool,
    vid: String,
    presence: PresenceHandle,
    tx: Sender<(String, Vec<u8>)>,
}

struct HostOfferEntry {
    result: Option<(u16, String, u64)>,
    waiters: Vec<HostOfferTarget>,
    delivered: HashSet<(usize, u64)>,
}

#[derive(Default)]
struct HostOfferBook {
    entries: BTreeMap<String, HostOfferEntry>,
    order: VecDeque<String>,
}

enum HostOfferAccept {
    Run,
    Waiting,
    Ignored,
    Reply(HostOfferTarget, (u16, String, u64)),
}

impl HostOfferBook {
    fn remember(&mut self, key: String, entry: HostOfferEntry) {
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
        while self.order.len() > 256 {
            let Some(pos) = self.order.iter().position(|queued| {
                self.entries
                    .get(queued)
                    .is_some_and(|entry| entry.result.is_some())
            }) else {
                break;
            };
            let Some(old) = self.order.remove(pos) else {
                break;
            };
            self.entries.remove(&old);
        }
    }

    fn accept(&mut self, key: &str, target: HostOfferTarget) -> HostOfferAccept {
        if let Some(entry) = self.entries.get_mut(key) {
            let route = target.route;
            if let Some(result) = &entry.result {
                return if entry.delivered.insert(route) {
                    HostOfferAccept::Reply(target, result.clone())
                } else {
                    HostOfferAccept::Ignored
                };
            }
            if entry.waiters.iter().any(|waiter| waiter.route == route) {
                return HostOfferAccept::Ignored;
            }
            entry.waiters.push(target);
            return HostOfferAccept::Waiting;
        }
        self.remember(
            key.to_string(),
            HostOfferEntry {
                result: None,
                waiters: vec![target],
                delivered: HashSet::new(),
            },
        );
        HostOfferAccept::Run
    }

    fn complete(
        &mut self,
        key: &str,
        result: (u16, String, u64),
    ) -> Option<((u16, String, u64), Vec<HostOfferTarget>)> {
        let entry = self.entries.get_mut(key)?;
        if entry.result.is_none() {
            entry.result = Some(result);
        }
        let result = entry.result.clone()?;
        let mut targets = Vec::new();
        for target in std::mem::take(&mut entry.waiters) {
            if entry.delivered.insert(target.route) {
                targets.push(target);
            }
        }
        (!targets.is_empty()).then_some((result, targets))
    }
}

fn send_host_response(target: &HostOfferTarget, status: u16, json: &str, resp_ts: u64) {
    let res: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    let mut resp = serde_json::json!({ "ts": resp_ts, "status": status, "res": res });
    if target.is_v2 {
        // Presence proof for this very response, sealed with this route's
        // exact reply topic as AAD and carrying this route's presence.
        let (instance, kind, revision) = target.presence.snapshot();
        let notice = PresenceNotice {
            instance,
            connection: target.route.1,
            revision,
            kind,
            expires_at: resp_ts.saturating_add(PRESENCE_TTL_SECS),
        };
        resp["presence"] = serde_json::json!({
            "v": target.vid,
            "ts": resp_ts,
            "i": notice.instance,
            "c": notice.connection,
            "r": notice.revision,
            "k": presence_kind_str(notice.kind),
            "e": notice.expires_at,
        });
    }
    let bytes = if target.is_v2 {
        seal_aad(
            &target.key,
            target.reply_topic.as_bytes(),
            resp.to_string().as_bytes(),
        )
    } else {
        seal(&target.key, resp.to_string().as_bytes())
    };
    let _ = target.tx.send((target.reply_topic.clone(), bytes));
}

#[allow(clippy::too_many_arguments)]
fn host_loop(
    url: &str,
    room: &str,
    token: &str,
    key: &[u8; 32],
    handler: &Mutex<Option<Handler>>,
    stop: &AtomicBool,
    seen: &Arc<Mutex<HostOfferBook>>,
    presence: &PresenceHandle,
    admission: &Option<Arc<OwnerAdmission>>,
    media_granted: &AtomicBool,
    joiner_identity: &Option<String>,
    route_index: usize,
    connection_generation: u64,
    set_connected: &dyn Fn(bool),
) -> Result<()> {
    let mut sub_day = utc_day(now_secs());
    let mut sub_pid = 4u16;
    // Owner publishers subscribe today's + yesterday's v2 host topic
    // (smooth UTC midnight rollover) and legacy v1. A joiner publisher
    // subscribes ONLY its demarcated transmitter topics (today +
    // yesterday) — never the owner's topics, never v1.
    let host_topics = |day: u64| -> Vec<String> {
        match joiner_identity {
            Some(identity) => vec![
                topic_transmitter_host_v2(token, day, identity),
                topic_transmitter_host_v2(token, day.saturating_sub(1), identity),
            ],
            None => vec![
                topic_host_v2(token, day),
                topic_host_v2(token, day.saturating_sub(1)),
                topic_host(room),
            ],
        }
    };
    let topics = host_topics(sub_day);
    // Last Will prepared at CONNECT: sealed for this connection's generation
    // with the presence snapshot/revision as of now. Later renewals and state
    // changes on this connection reuse the same generation; viewers accept
    // this Will for that generation regardless of its frozen revision/expiry.
    let will_topic = topic_presence(token);
    let (will_instance, will_kind, will_revision) = presence.snapshot();
    let will_notice = PresenceNotice {
        instance: will_instance,
        connection: connection_generation,
        revision: will_revision,
        kind: will_kind,
        expires_at: now_secs().saturating_add(PRESENCE_TTL_SECS),
    };
    let will_payload = seal_presence_notice(key, &will_topic, &will_notice, true);
    let mut c = Conn::open_with_will(
        url,
        &topics,
        presence
            .enabled()
            .then_some((&will_topic, &will_payload, true)),
        stop,
    )?;
    set_connected(true);
    let (reply_tx, reply_rx): (Sender<(String, Vec<u8>)>, Receiver<_>) = channel();
    let mut last_ping = Instant::now();
    let mut awaiting_pong: Option<Instant> = None;
    let mut presence_published_at: Option<Instant> = None;
    let mut presence_published_key: Option<(PresenceKind, u64)> = None;
    while !stop.load(Relaxed) {
        let cur_day = utc_day(now_secs());
        if cur_day != sub_day {
            sub_day = cur_day;
            sub_pid = sub_pid.wrapping_add(1).max(1);
            let today = match joiner_identity {
                Some(identity) => topic_transmitter_host_v2(token, sub_day, identity),
                None => topic_host_v2(token, sub_day),
            };
            c.ws.send(Message::binary(mqtt_subscribe(sub_pid, &today)))?;
            // Presence uses a stable topic, so UTC midnight needs no presence
            // republication or cleanup; renewals below simply continue.
        }
        {
            let (instance, kind, revision) = presence.snapshot();
            let published_key = (kind, revision);
            let due = presence.enabled()
                && (presence_published_key != Some(published_key)
                    || presence_published_at.is_some_and(|t| t.elapsed() >= PRESENCE_RENEW_AFTER));
            if due {
                let topic = topic_presence(token);
                let notice = PresenceNotice {
                    instance,
                    connection: connection_generation,
                    revision,
                    kind,
                    expires_at: now_secs().saturating_add(PRESENCE_TTL_SECS),
                };
                let sealed = seal_presence_notice(key, &topic, &notice, false);
                c.ws.send(Message::binary(mqtt_publish_retained(&topic, &sealed)))?;
                presence_published_at = Some(Instant::now());
                presence_published_key = Some(published_key);
            }
        }
        while let Ok((topic, payload)) = reply_rx.try_recv() {
            c.ws.send(Message::binary(mqtt_publish(&topic, &payload)))?;
        }
        if let Some(sent_at) = awaiting_pong
            && sent_at.elapsed() > Duration::from_secs(10)
        {
            bail!("broker não respondeu PINGREQ");
        }
        if awaiting_pong.is_none() && last_ping.elapsed() > Duration::from_secs(20) {
            c.ws.send(Message::binary(vec![0xC0, 0x00]))?;
            last_ping = Instant::now();
            awaiting_pong = Some(last_ping);
        }
        let Some((ty, flags, body)) = c.read_packet()? else {
            continue;
        };
        if ty == 13 {
            awaiting_pong = None;
            continue;
        }
        if ty != 3 {
            continue;
        }
        let Some((pub_topic, payload)) = mqtt_parse_publish(flags, &body) else {
            continue;
        };
        // Demarcation enforced here too, not only by subscription: a
        // joiner publisher ignores owner/legacy topics and an owner
        // publisher ignores transmitter topics, even if a broker ever
        // delivered a publish beyond the exact subscriptions.
        if !host_topics(sub_day).iter().any(|t| t == &pub_topic) {
            continue;
        }
        let is_v2 = pub_topic.starts_with("instscreen/v2/");
        let Some(plain) = (if is_v2 {
            open_aad(key, pub_topic.as_bytes(), &payload)
        } else {
            open(key, &payload)
        }) else {
            continue;
        }; // not for us / tampered
        let Ok(env) = serde_json::from_slice::<Envelope>(&plain) else {
            continue;
        };
        if now_secs().abs_diff(env.ts) > 120
            || env.v.is_empty()
            || env.v.len() > 32
            || !env.v.chars().all(|c| c.is_ascii_alphanumeric())
        {
            continue; // stale replay or junk
        }
        let reply_topic = if is_v2 {
            let prefix = pub_topic.strip_suffix("/h").unwrap_or(&pub_topic);
            format!("{prefix}/v/{}", env.v)
        } else {
            topic_viewer(room, &env.v)
        };
        // Transmitter admission is arbitrated here, before the capture
        // handler exists: the authority lives in this publisher even while
        // it announces `Online` with no capture. Participant messages are
        // verified against the sender's own key inside; anything else
        // falls through to the media path below.
        if let Some(authority) = admission
            && handle_admission(authority, url, room, &env, &reply_topic, key, &reply_tx)
        {
            continue;
        }
        // No capture installed (owner publisher idling in `Online`): do not
        // admit and do not mark the viewer as seen — a retry after the
        // capture starts must still be answerable. The slot lock is released
        // here; `handle_offer` runs below on its own thread, lock-free.
        let Some(handler) = handler.lock().unwrap().clone() else {
            continue;
        };
        // No media route opens without this publisher's own valid capture
        // grant (owner publishers): the offer is not answered and not
        // deduplicated, so the same viewer retry can succeed once the
        // grant is held. Joiner publishers carry no authority and gate in
        // their session handler instead.
        if admission.is_some() && !media_granted.load(Relaxed) {
            continue;
        }
        let target = HostOfferTarget {
            route: (route_index, connection_generation),
            reply_topic: reply_topic.clone(),
            key: *key,
            is_v2,
            vid: env.v.clone(),
            presence: presence.clone(),
            tx: reply_tx.clone(),
        };
        let dedupe = format!("{}:{}", env.v, env.ts);
        let accept = seen.lock().unwrap().accept(&dedupe, target);
        match accept {
            HostOfferAccept::Run => {
                let (handler, book, queued_key, body_text) =
                    (handler, seen.clone(), dedupe, env.body.to_string());
                std::thread::spawn(move || {
                    let (status, json) = handler(&body_text);
                    let resp_ts = now_secs();
                    let completed = book
                        .lock()
                        .unwrap()
                        .complete(&queued_key, (status, json, resp_ts));
                    if let Some((result, targets)) = completed {
                        for target in targets {
                            send_host_response(&target, result.0, &result.1, result.2);
                        }
                    }
                });
            }
            HostOfferAccept::Reply(target, result) => {
                send_host_response(&target, result.0, &result.1, result.2);
            }
            HostOfferAccept::Waiting | HostOfferAccept::Ignored => {}
        }
    }
    // Graceful stop (shutdown/rotation): publish a sealed offline event
    // (presence-disabled joiner publishers publish nothing here).
    // scoped to this connection (viewers remove/tombstone only that triple,
    // never a successor publisher on the same stable topic), then send
    // DISCONNECT so the broker discards the Will instead of publishing it.
    // On a dropped network this is unreachable and the hint just expires.
    if stop.load(Relaxed) && presence.enabled() {
        let (instance, kind, revision) = presence.snapshot();
        let topic = topic_presence(token);
        let notice = PresenceNotice {
            instance,
            connection: connection_generation,
            revision,
            kind,
            expires_at: now_secs().saturating_add(PRESENCE_TTL_SECS),
        };
        let sealed = seal_presence_offline(key, &topic, &notice);
        let _ =
            c.ws.send(Message::binary(mqtt_publish_retained(&topic, &sealed)));
        let _ = c.ws.send(Message::binary(vec![0xE0, 0x00]));
    }
    Ok(())
}

fn grant_json(grant: &AdmissionGrant) -> serde_json::Value {
    serde_json::json!({
        "identity": grant.identity,
        "attempt": grant.attempt,
        "authority": grant.authority,
        "revision": grant.revision,
        "expires_at": grant.expires_at,
    })
}

fn grant_from_json(v: &serde_json::Value) -> Option<AdmissionGrant> {
    Some(AdmissionGrant {
        identity: v.get("identity")?.as_str()?.to_string(),
        attempt: v.get("attempt")?.as_str()?.to_string(),
        authority: v.get("authority")?.as_str()?.to_string(),
        revision: v.get("revision")?.as_u64()?,
        expires_at: v.get("expires_at")?.as_u64()?,
    })
}

/// Answers one already-decrypted admission envelope on the owner's
/// publisher. Returns false when the body is not an admission message at
/// all (media path). Every participant message is verified against the
/// sender's own identity key first — the identity IS its public key — so
/// nobody can request, renew or release against another identity's slot.
/// Decisions are signed with the owner key and bound to this room/epoch.
#[allow(clippy::too_many_arguments)]
fn handle_admission(
    admission: &OwnerAdmission,
    broker: &str,
    room: &str,
    env: &Envelope,
    reply_topic: &str,
    key: &[u8; 32],
    tx: &Sender<(String, Vec<u8>)>,
) -> bool {
    let Some(kind) = env.body.get("adm").and_then(|v| v.as_str()) else {
        return false;
    };
    // In-life admission decisions and emission attestations run on
    // the authority's life clock (wall-aligned monotonic in
    // production), never on a raw wall reading: a forward wall jump
    // must not expire live grants early, and `issued_at` must stay
    // on the same clock as the `expires_at` it is subtracted from
    // by the holder. The envelope freshness check upstream (in the
    // publisher loop) deliberately stays on the wall clock.
    let now = admission.epoch_now();
    let field = |name: &str| {
        env.body
            .get(name)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    // Requester correlation echoed into every emission attestation.
    let nonce = field("nonce");
    let window = env.body.get("window").and_then(|v| v.as_u64()).unwrap_or(0);
    let respond = |res: serde_json::Value| {
        let resp = serde_json::json!({ "ts": now, "status": 200, "res": res });
        let _ = tx.send((
            reply_topic.to_string(),
            seal_aad(key, reply_topic.as_bytes(), resp.to_string().as_bytes()),
        ));
    };
    match kind {
        "req" => {
            let (identity, attempt, sig) = (field("identity"), field("attempt"), field("sig"));
            let Some(source) = TransmitterSource::parse(&field("source")) else {
                return true;
            };
            let req = AdmissionRequest {
                identity: identity.clone(),
                attempt: attempt.clone(),
                source,
            };
            let signed = if nonce.is_empty() && window == 0 {
                request_signing_message(room, &req, env.ts)
            } else {
                request_signing_message2(room, &req, env.ts, &nonce, window)
            };
            if !verify_hex(&identity, &signed, &sig) {
                return true;
            }
            match admission.request_wire(broker, &req, now, window) {
                AdmissionOutcome::Pending => {}
                AdmissionOutcome::Decision(AdmissionDecision::Granted(grant)) => {
                    let sig = admission.sign_grant(&grant);
                    let esig = admission.sign_emission(&grant, now, &nonce, window);
                    respond(serde_json::json!({
                        "adm": "grant", "grant": grant_json(&grant), "sig": sig,
                        "esig": esig, "issued_at": now, "nonce": nonce, "window": window,
                    }));
                }
                AdmissionOutcome::Decision(AdmissionDecision::RoomFull) => {
                    let sig = admission.sign_room_full(&attempt, &identity);
                    let esig =
                        admission.sign_full_emission(&attempt, &identity, now, &nonce, window);
                    respond(serde_json::json!({
                        "adm": "full", "authority": admission.epoch(),
                        "attempt": attempt, "identity": identity, "sig": sig,
                        "esig": esig, "issued_at": now, "nonce": nonce, "window": window,
                    }));
                }
                AdmissionOutcome::Decision(AdmissionDecision::Waiting) => {}
            }
        }
        "renew" => {
            let Some(grant) = env.body.get("grant").and_then(grant_from_json) else {
                return true;
            };
            let signed = if nonce.is_empty() && window == 0 {
                renew_signing_message(room, &grant, env.ts)
            } else {
                renew_signing_message2(room, &grant, env.ts, &nonce, window)
            };
            if !verify_hex(&grant.identity, &signed, &field("sig")) {
                return true;
            }
            match admission.renew(&grant, now) {
                AdmissionOutcome::Pending => {}
                AdmissionOutcome::Decision(AdmissionDecision::Granted(renewed)) => {
                    let sig = admission.sign_grant(&renewed);
                    let esig = admission.sign_emission(&renewed, now, &nonce, window);
                    respond(serde_json::json!({
                        "adm": "grant", "grant": grant_json(&renewed), "sig": sig,
                        "esig": esig, "issued_at": now, "nonce": nonce, "window": window,
                    }));
                }
                AdmissionOutcome::Decision(_) => {
                    let sig = admission.sign_deny(&grant);
                    let esig = admission.sign_deny_emission(&grant, now, &nonce, window);
                    respond(serde_json::json!({
                        "adm": "deny", "authority": admission.epoch(),
                        "attempt": grant.attempt, "identity": grant.identity,
                        "revision": grant.revision, "expires_at": grant.expires_at, "sig": sig,
                        "esig": esig, "issued_at": now, "nonce": nonce, "window": window,
                    }));
                }
            }
        }
        "rel" => {
            let identity = field("identity");
            let Some(source) = TransmitterSource::parse(&field("source")) else {
                return true;
            };
            // Grant-correlated only: a release that does not present
            // the exact current grant (attempt/epoch/revision/expiry)
            // frees nothing — the match runs inside the arbiter lock
            // in `release_grant`, so a delayed duplicate from an old
            // attempt cannot evict a new attempt of the same device.
            let Some(grant) = env.body.get("grant").and_then(grant_from_json) else {
                return true;
            };
            if grant.identity == identity
                && verify_hex(
                    &identity,
                    &release_signing_message2(room, &grant, source, env.ts),
                    &field("sig"),
                )
            {
                admission.release_grant(&grant, source, now);
            }
        }
        _ => {}
    }
    true
}

/// Generates a viewer id + timestamp pair so multiple brokers share one deduplication key.
pub fn new_viewer_id() -> (String, u64) {
    (
        format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff),
        now_secs(),
    )
}

/// Typed abort reason for `viewer_request_with_gate`: a Live hint became
/// current during the active wait, so this offer (sent before the host went
/// live) will not be answered. Callers downcast it with
/// `is_live_hint_retry` instead of losing the motive in a generic error:
/// fan-in must outrank sibling cancellations with it, and the watch loop
/// retries promptly (once per new clue) rather than on the normal wait /
/// reconnect-backoff cadence. Renewals, timeouts and cancellations keep
/// their ordinary anyhow errors and policy.
#[derive(Debug)]
pub(crate) struct LiveHintRetry;

impl std::fmt::Display for LiveHintRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "presença ao vivo durante a espera; nova tentativa")
    }
}

impl std::error::Error for LiveHintRetry {}

pub(crate) fn live_hint_retry_error() -> anyhow::Error {
    anyhow::Error::new(LiveHintRetry)
}

pub(crate) fn is_live_hint_retry(err: &anyhow::Error) -> bool {
    err.downcast_ref::<LiveHintRetry>().is_some()
}

/// Typed real timeout after an offer was actually published and its route
/// stayed operational waiting for the host response. Distinct from reserve
/// unavailability or a reserve that never activated/sent, which use generic
/// errors; the display preserves the historic "sem resposta do host".
#[derive(Debug)]
pub(crate) struct HostResponseTimeout;

impl std::fmt::Display for HostResponseTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sem resposta do host")
    }
}

impl std::error::Error for HostResponseTimeout {}

pub(crate) fn host_response_timeout_error() -> anyhow::Error {
    anyhow::Error::new(HostResponseTimeout)
}

pub(crate) fn is_host_response_timeout(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HostResponseTimeout>().is_some()
}

enum PresenceRetryRoute<'a> {
    None,
    Arm(&'a NegotiationAttempt),
    Consume(&'a NegotiationAttempt),
}

/// Feeds one authenticated presence publish into the gate. Returns true when
/// a non-retained publish newly makes a `Live` hint current during an active
/// wait, so the caller can cut the current request short and retry promptly
/// instead of ignoring the hint until the request expires. A retained
/// publish (RETAIN=1, e.g. the replay delivered on subscribe) never
/// interrupts the current offer — not even an `Online`→`Live` transition
/// over a currently known `Online` hint: it only updates the hint, so the
/// authenticated response correlated to the current attempt remains who
/// confirms. Renewals of the same revision and cross-broker duplicates of a
/// hint already current likewise return false (no retry storm). A hint
/// never confirms anything here: only the authenticated response proof does.
///
/// The optional retry route acts under the same gate lock as the presence
/// update, so a Live first observed by the inactive reserve is armed before
/// the primary can process the duplicate, and the primary consumes that
/// marker before releasing the lock: the deduplicated copy cannot miss it.
#[allow(clippy::too_many_arguments)]
fn feed_presence_publish_routed(
    gate: &Arc<Mutex<PresenceGate>>,
    key: &[u8; 32],
    broker: &str,
    topic: &str,
    payload: &[u8],
    now: u64,
    retained: bool,
    route: PresenceRetryRoute<'_>,
) -> bool {
    let Some((notice, will, offline)) = open_presence_notice(key, topic, payload) else {
        return false;
    };
    let mut gate = gate.lock().unwrap();
    if will || offline {
        gate.note_lwt(
            broker,
            &notice.instance,
            notice.connection,
            notice.revision,
            now,
        );
        return false;
    }
    let became_live = gate.note_notice(broker, &notice, now, false);
    let mut prompt_retry = became_live && !retained;
    match route {
        PresenceRetryRoute::None => {}
        PresenceRetryRoute::Arm(attempt) => {
            if prompt_retry {
                attempt.arm_primary_live_retry(&notice);
            }
        }
        PresenceRetryRoute::Consume(attempt) => {
            if !prompt_retry
                && !retained
                && notice.kind == PresenceKind::Live
                && now <= notice.expires_at
                && attempt.take_primary_live_retry(&notice)
            {
                prompt_retry = true;
            }
        }
    }
    prompt_retry
}

#[cfg(test)]
fn feed_presence_publish(
    gate: &Arc<Mutex<PresenceGate>>,
    key: &[u8; 32],
    broker: &str,
    topic: &str,
    payload: &[u8],
    now: u64,
    retained: bool,
) -> bool {
    feed_presence_publish_routed(
        gate,
        key,
        broker,
        topic,
        payload,
        now,
        retained,
        PresenceRetryRoute::None,
    )
}

/// Sends `body` on one broker using a shared `(vid, ts)` so the host deduplicates parallel requests,
/// and aborts early if `cancel` is set by another winning broker.
#[allow(clippy::too_many_arguments)]
pub fn viewer_request_with_vid(
    url: &str,
    room: &str,
    token: &str,
    vid: &str,
    ts: u64,
    body: serde_json::Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<serde_json::Value> {
    let gate = Arc::new(Mutex::new(PresenceGate::new()));
    let brokers = [url.to_string()];
    gate.lock()
        .unwrap()
        .begin_attempt_for_brokers(vid, &brokers);
    viewer_request_with_gate(url, room, token, vid, ts, body, timeout, cancel, gate)
}

/// Same request as `viewer_request_with_vid`, but feeding the shared presence
/// gate from retained/live announcements, Wills, and the authenticated v2
/// response proof of this attempt. Responses without metadata (older hosts)
/// are accepted exactly as before; they simply do not confirm presence.
#[allow(clippy::too_many_arguments)]
pub(crate) fn viewer_request_with_gate(
    url: &str,
    room: &str,
    token: &str,
    vid: &str,
    ts: u64,
    body: serde_json::Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    gate: Arc<Mutex<PresenceGate>>,
) -> Result<serde_json::Value> {
    viewer_request_target(
        url, room, token, vid, ts, body, timeout, cancel, gate, None, true, true,
    )
}

/// Request addressed to ONE discovered origin (etapa 3, 2.2):
/// `host_topic` overrides the owner's v2 host topic (a joiner
/// transmitter's demarcated topic, computed by the caller for this
/// attempt's day); `subscribe_presence` keeps the owner-presence
/// gate feeding/prompt-retry (owner targets only — an owner going
/// Live must never abort an offer addressed to a joiner);
/// `allow_v1` keeps the legacy v1 fallback (owner route only: a
/// demarcated transmitter topic has no v1 twin, and falling back
/// could be answered by the wrong origin). `None`/`true`/`true`
/// reproduces the historic owner request exactly.
#[allow(clippy::too_many_arguments)]
pub(crate) fn viewer_request_target(
    url: &str,
    room: &str,
    token: &str,
    vid: &str,
    ts: u64,
    body: serde_json::Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    gate: Arc<Mutex<PresenceGate>>,
    host_topic: Option<String>,
    subscribe_presence: bool,
    allow_v1: bool,
) -> Result<serde_json::Value> {
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    let attempt = gate.lock().unwrap().negotiation();
    if let Some(attempt) = &attempt
        && attempt.plan().is_implicit_reserve(url)
    {
        return viewer_request_reserve(
            attempt.clone(),
            url,
            room,
            token,
            vid,
            ts,
            body,
            timeout,
            cancel,
            gate,
            host_topic,
            subscribe_presence,
            allow_v1,
        );
    }
    let is_primary = attempt
        .as_ref()
        .is_some_and(|attempt| attempt.plan().is_primary(url));
    viewer_request_primary(
        url,
        room,
        token,
        vid,
        ts,
        body,
        timeout,
        cancel,
        gate,
        host_topic,
        subscribe_presence,
        allow_v1,
        attempt,
        is_primary,
    )
}

#[allow(clippy::too_many_arguments)]
fn viewer_request_primary(
    url: &str,
    room: &str,
    token: &str,
    vid: &str,
    ts: u64,
    body: serde_json::Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    gate: Arc<Mutex<PresenceGate>>,
    host_topic: Option<String>,
    subscribe_presence: bool,
    allow_v1: bool,
    attempt: Option<Arc<NegotiationAttempt>>,
    is_primary: bool,
) -> Result<serde_json::Value> {
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    let key = key_for(token);
    let day = utc_day(ts);
    let t_v2_h = host_topic.unwrap_or_else(|| topic_host_v2(token, day));
    let t_v2_v = topic_viewer_v2(token, day, vid);
    let t_v1_h = topic_host(room);
    let t_v1_v = topic_viewer(room, vid);
    // Stable presence topic: retained hints and Wills stay reachable across
    // UTC midnights (signaling topics above remain daily-rotating).
    let presence_topics: Vec<String> = if subscribe_presence {
        vec![topic_presence(token)]
    } else {
        Vec::new()
    };
    let mut topics = vec![t_v2_v.clone()];
    if allow_v1 {
        topics.push(t_v1_v.clone());
    }
    topics.extend(presence_topics.iter().cloned());
    let mut c = match Conn::open(url, &topics) {
        Ok(c) => c,
        Err(e) => {
            if is_primary && let Some(attempt) = &attempt {
                attempt.note_primary_failed(url);
            }
            return Err(e);
        }
    };
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    if let Some(attempt) = &attempt {
        match attempt.outcome() {
            Some(ReserveOutcome::Response(v)) => return Ok(v),
            Some(ReserveOutcome::LiveHint) => return Err(live_hint_retry_error()),
            _ => {}
        }
    }
    let env = Envelope {
        v: vid.to_string(),
        ts,
        body,
    };
    let env_bytes = serde_json::to_vec(&env)?;
    // Always try v2 first (opaque daily topic + topic bound as AEAD AAD).
    if let Err(e) = c.ws.send(Message::binary(mqtt_publish(
        &t_v2_h,
        &seal_aad(&key, t_v2_h.as_bytes(), &env_bytes),
    ))) {
        if is_primary && let Some(attempt) = &attempt {
            attempt.note_primary_failed(url);
        }
        return Err(e.into());
    }
    let started = Instant::now();
    let end = started + timeout;
    let mut fell_back_v1 = false;
    while Instant::now() < end {
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("cancelado");
        }
        if let Some(attempt) = &attempt {
            match attempt.outcome() {
                Some(ReserveOutcome::Response(v)) => return Ok(v),
                Some(ReserveOutcome::LiveHint) => return Err(live_hint_retry_error()),
                _ => {}
            }
        }
        // Only fall back to legacy v1 if an older host did not respond to v2 within 4 seconds.
        if allow_v1 && !fell_back_v1 && started.elapsed() >= Duration::from_secs(4) {
            fell_back_v1 = true;
            let _ = c.ws.send(Message::binary(mqtt_publish(
                &t_v1_h,
                &seal(&key, &env_bytes),
            )));
        }
        let packet = match c.read_packet() {
            Ok(packet) => packet,
            Err(e) => {
                if is_primary && let Some(attempt) = &attempt {
                    attempt.note_primary_failed(url);
                }
                return Err(e);
            }
        };
        if let Some((3, flags, body)) = packet
            && let Some((pub_topic, p)) = mqtt_parse_publish(flags, &body)
        {
            if presence_topics.contains(&pub_topic) {
                // A Live hint newly current during this active wait (the host
                // went live after this offer was sent, so this offer will not
                // be answered) cuts the request short: cancelling makes the
                // sibling broker threads bail at once, and the watch loop's
                // next attempt — with a fresh viewer id, still deduplicated
                // across brokers — promptly gets the authenticated response.
                // Renewals/duplicates return false, so no offer storm.
                let retained = flags & 0x01 != 0;
                let prompt_retry = match attempt.as_deref() {
                    Some(attempt) => feed_presence_publish_routed(
                        &gate,
                        &key,
                        url,
                        &pub_topic,
                        &p,
                        now_secs(),
                        retained,
                        PresenceRetryRoute::Consume(attempt),
                    ),
                    None => feed_presence_publish_routed(
                        &gate,
                        &key,
                        url,
                        &pub_topic,
                        &p,
                        now_secs(),
                        retained,
                        PresenceRetryRoute::None,
                    ),
                };
                if prompt_retry {
                    if let Some(attempt) = &attempt {
                        attempt.set_outcome(ReserveOutcome::LiveHint);
                    }
                    if let Some(c) = cancel {
                        c.store(true, Relaxed);
                    }
                    return Err(live_hint_retry_error());
                }
                continue;
            }
            let plain = if pub_topic == t_v2_v {
                open_aad(&key, t_v2_v.as_bytes(), &p)
            } else if pub_topic == t_v1_v {
                open(&key, &p)
            } else {
                None
            };
            if let Some(plain) = plain
                && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&plain)
                && v.get("res").is_some()
            {
                if pub_topic == t_v2_v
                    && let Some(notice) = presence_notice_from_response(&v, vid)
                {
                    gate.lock()
                        .unwrap()
                        .note_response(url, vid, &notice, now_secs());
                }
                if let Some(attempt) = &attempt {
                    attempt.set_outcome(ReserveOutcome::Response(v.clone()));
                }
                return Ok(v);
            }
        }
    }
    if is_primary && let Some(attempt) = &attempt {
        attempt.note_primary_failed(url);
    }
    Err(host_response_timeout_error())
}

#[allow(clippy::too_many_arguments)]
fn viewer_request_reserve(
    attempt: Arc<NegotiationAttempt>,
    url: &str,
    room: &str,
    token: &str,
    vid: &str,
    ts: u64,
    body: serde_json::Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    gate: Arc<Mutex<PresenceGate>>,
    host_topic: Option<String>,
    subscribe_presence: bool,
    allow_v1: bool,
) -> Result<serde_json::Value> {
    let key = key_for(token);
    let day = utc_day(ts);
    let t_v2_h = host_topic.unwrap_or_else(|| topic_host_v2(token, day));
    let t_v2_v = topic_viewer_v2(token, day, vid);
    let t_v1_h = topic_host(room);
    let t_v1_v = topic_viewer(room, vid);
    let presence_topics: Vec<String> = if subscribe_presence {
        vec![topic_presence(token)]
    } else {
        Vec::new()
    };
    let mut topics = vec![t_v2_v.clone()];
    if allow_v1 {
        topics.push(t_v1_v.clone());
    }
    topics.extend(presence_topics.iter().cloned());
    let env = Envelope {
        v: vid.to_string(),
        ts,
        body,
    };
    let env_bytes = serde_json::to_vec(&env)?;
    let end = Instant::now() + timeout;
    enum ReservePublish {
        Continue,
        Response(serde_json::Value),
        LiveHint,
    }
    // One forwarding path for every publish received by the reserve: pre-offer
    // presence is consumed/armed atomically (both drain and normal reads),
    // pre-offer replies are discarded, and post-offer replies/Live hints act.
    let handle_publish = |pub_topic: &str, payload: &[u8], retained: bool, sent: bool| {
        if presence_topics.iter().any(|topic| topic == pub_topic) {
            let route = if sent {
                PresenceRetryRoute::None
            } else {
                PresenceRetryRoute::Arm(attempt.as_ref())
            };
            let prompt_retry = feed_presence_publish_routed(
                &gate,
                &key,
                url,
                pub_topic,
                payload,
                now_secs(),
                retained,
                route,
            );
            return if sent && prompt_retry {
                ReservePublish::LiveHint
            } else {
                ReservePublish::Continue
            };
        }
        if !sent {
            return ReservePublish::Continue;
        }
        let plain = if pub_topic == t_v2_v {
            open_aad(&key, t_v2_v.as_bytes(), payload)
        } else if pub_topic == t_v1_v {
            open(&key, payload)
        } else {
            None
        };
        if let Some(plain) = plain
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&plain)
            && v.get("res").is_some()
        {
            if pub_topic == t_v2_v
                && let Some(notice) = presence_notice_from_response(&v, vid)
            {
                gate.lock()
                    .unwrap()
                    .note_response(url, vid, &notice, now_secs());
            }
            return ReservePublish::Response(v);
        }
        ReservePublish::Continue
    };
    let mut conn: Option<Conn> = None;
    let mut last_connect: Option<Instant> = None;
    let mut last_ping: Option<Instant> = None;
    let mut sent = false;
    let mut offer_started: Option<Instant> = None;
    let mut fell_back_v1 = false;
    while Instant::now() < end {
        if let Some(outcome) = attempt.outcome() {
            match outcome {
                ReserveOutcome::Response(v) => return Ok(v),
                ReserveOutcome::LiveHint => return Err(live_hint_retry_error()),
                ReserveOutcome::Failed => return Err(anyhow!("reserva indisponível")),
            }
        }
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("cancelado");
        }
        if conn.is_none() && last_connect.is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            last_connect = Some(Instant::now());
            // Subscribe as soon as the attempt starts so the reserve is ready
            // before the 5 s trigger and can receive the host's encrypted
            // presence (mirrored on all routes).
            if let Ok(c) = Conn::open(url, &topics) {
                conn = Some(c);
                last_ping = None;
                sent = false;
                offer_started = None;
                fell_back_v1 = false;
            } else {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
        }
        let mut drop_conn = false;
        if let Some(c) = conn.as_mut() {
            let activate = !sent && attempt.should_activate();
            if !activate && !sent && last_ping.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                last_ping = Some(Instant::now());
                if c.ws.send(Message::binary(vec![0xC0, 0x00])).is_err() {
                    drop_conn = true;
                }
            }
            if !drop_conn {
                if activate {
                    // Drain only frames already queued/received before
                    // publishing: bounded so continuous pre-offer traffic can
                    // neither starve the offer nor require a 250 ms idle read.
                    let drain_deadline = Instant::now() + Duration::from_millis(50);
                    loop {
                        match c.read_packet_with_timeout(Duration::from_millis(5)) {
                            Ok(Some((3, flags, body))) => {
                                if let Some((pub_topic, p)) = mqtt_parse_publish(flags, &body) {
                                    match handle_publish(&pub_topic, &p, flags & 0x01 != 0, sent) {
                                        ReservePublish::Continue => {}
                                        ReservePublish::Response(v) => {
                                            attempt
                                                .set_outcome(ReserveOutcome::Response(v.clone()));
                                            return Ok(v);
                                        }
                                        ReservePublish::LiveHint => {
                                            attempt.set_outcome(ReserveOutcome::LiveHint);
                                            if let Some(c) = cancel {
                                                c.store(true, Relaxed);
                                            }
                                            return Err(live_hint_retry_error());
                                        }
                                    }
                                }
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => break,
                            Err(_) => {
                                drop_conn = true;
                                break;
                            }
                        }
                        if Instant::now() >= drain_deadline {
                            break;
                        }
                    }
                    if !drop_conn
                        && !cancel.is_some_and(|c| c.load(Relaxed))
                        && attempt.outcome().is_none()
                    {
                        if c.ws
                            .send(Message::binary(mqtt_publish(
                                &t_v2_h,
                                &seal_aad(&key, t_v2_h.as_bytes(), &env_bytes),
                            )))
                            .is_err()
                        {
                            drop_conn = true;
                        } else {
                            sent = true;
                            offer_started = Some(Instant::now());
                        }
                    }
                } else {
                    // Presence is consumed as soon as the subscription is
                    // ready, including before the offer is published. A reply
                    // read before the offer exists is drained without being
                    // accepted.
                    match c.read_packet() {
                        Ok(Some((3, flags, body))) => {
                            if let Some((pub_topic, p)) = mqtt_parse_publish(flags, &body) {
                                match handle_publish(&pub_topic, &p, flags & 0x01 != 0, sent) {
                                    ReservePublish::Continue => {}
                                    ReservePublish::Response(v) => {
                                        attempt.set_outcome(ReserveOutcome::Response(v.clone()));
                                        return Ok(v);
                                    }
                                    ReservePublish::LiveHint => {
                                        attempt.set_outcome(ReserveOutcome::LiveHint);
                                        if let Some(c) = cancel {
                                            c.store(true, Relaxed);
                                        }
                                        return Err(live_hint_retry_error());
                                    }
                                }
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {}
                        Err(_) => drop_conn = true,
                    }
                }
            }
            if !drop_conn
                && sent
                && allow_v1
                && !fell_back_v1
                && offer_started.is_some_and(|t| t.elapsed() >= Duration::from_secs(4))
            {
                fell_back_v1 = true;
                let _ = c.ws.send(Message::binary(mqtt_publish(
                    &t_v1_h,
                    &seal(&key, &env_bytes),
                )));
            }
        }
        if drop_conn {
            conn = None;
            last_connect = None;
            last_ping = None;
            sent = false;
            offer_started = None;
            fell_back_v1 = false;
        }
        if conn.is_none() {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    attempt.set_outcome(ReserveOutcome::Failed);
    if sent && conn.is_some() {
        Err(host_response_timeout_error())
    } else if conn.is_some() {
        Err(anyhow!("reserva não ativou: oferta não publicada"))
    } else {
        Err(anyhow!("reserva indisponível"))
    }
}

/// Test helper / CLI: acts as a viewer — sends `body` and waits for the host's reply.
pub fn viewer_request(
    url: &str,
    room: &str,
    token: &str,
    body: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value> {
    let (vid, ts) = new_viewer_id();
    viewer_request_with_vid(url, room, token, &vid, ts, body, timeout, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    // ---- Descoberta de origens 2.2: registro deduplicado ----

    fn notice(
        instance: &str,
        revision: u64,
        kind: PresenceKind,
        expires_at: u64,
    ) -> PresenceNotice {
        PresenceNotice {
            instance: instance.into(),
            connection: 1,
            revision,
            kind,
            expires_at,
        }
    }

    #[test]
    fn origin_registry_dedups_across_brokers_and_groups_by_transmitter() {
        let mut reg = super::OriginRegistry::new();
        let now = 1_000u64;
        let owner_live = notice("epoca-1-instance", 2, PresenceKind::Live, now + 60);
        assert!(reg.note(true, &owner_live, now));
        // Duplicata (outro broker, mesmo aviso): sem mudança.
        assert!(!reg.note(true, &owner_live, now));
        // Joiner: identidade = instance; agrupado separado do dono.
        let tx = notice("identidade-joiner", 1, PresenceKind::Live, now + 60);
        assert!(reg.note(false, &tx, now));
        let all = reg.origins(now);
        assert_eq!(all.len(), 2, "uma entrada por transmissor, sem duplicatas");
        assert!(all[0].owner, "dono primeiro na ordem de agrupamento");
        assert_eq!(all[1].identity, "identidade-joiner");
        assert_eq!(reg.live_origins(now).len(), 2);
        // Renovação estende o prazo sem duplicar.
        let renewed = notice("identidade-joiner", 1, PresenceKind::Live, now + 120);
        assert!(reg.note(false, &renewed, now));
        assert_eq!(reg.origins(now).len(), 2);
        assert_eq!(
            reg.live_origins(now + 90).len(),
            1,
            "só o joiner renovado segue"
        );
    }

    #[test]
    fn origin_registry_expires_and_offline_tombstones_generation() {
        let mut reg = super::OriginRegistry::new();
        let now = 5_000u64;
        let tx = notice("tx-a", 3, PresenceKind::Live, now + 60);
        assert!(reg.note(false, &tx, now));
        assert_eq!(
            reg.live_origins(now + 61).len(),
            0,
            "expirado some da descoberta"
        );
        // Offline da geração corrente remove na hora...
        let tx2 = notice("tx-a", 4, PresenceKind::Live, now + 60);
        assert!(reg.note(false, &tx2, now));
        assert!(reg.note_offline(false, "tx-a", 1));
        assert!(reg.origins(now).is_empty());
        // ...e duplicata atrasada da mesma geração não ressuscita.
        assert!(!reg.note(false, &tx2, now));
        assert!(reg.origins(now).is_empty());
    }

    #[test]
    fn origin_registry_online_is_discovered_but_not_live_and_owner_epochs_supersede() {
        let mut reg = super::OriginRegistry::new();
        let now = 10_000u64;
        let online = notice("epoca-antiga----1", 1, PresenceKind::Online, now + 60);
        assert!(reg.note(true, &online, now));
        assert_eq!(reg.origins(now).len(), 1, "Online é descoberta registrada");
        assert!(
            reg.live_origins(now).is_empty(),
            "mas presença sozinha não concede mídia"
        );
        // Nova época do dono (instance nova) substitui a antiga no slot único.
        let live = notice("epoca-nova------2", 1, PresenceKind::Live, now + 60);
        assert!(reg.note(true, &live, now));
        let all = reg.origins(now);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].identity, "epoca-nova------2");
        assert!(all[0].live);
    }

    #[test]
    fn origin_host_topics_split_owner_and_joiner() {
        let token = "token-da-sala";
        let day = 20_000u64;
        assert_eq!(
            super::origin_host_topic(token, day, true, "epoca-1"),
            super::topic_host_v2(token, day)
        );
        assert_eq!(
            super::origin_host_topic(token, day, false, "identidade-joiner"),
            super::topic_transmitter_host_v2(token, day, "identidade-joiner")
        );
        assert_ne!(
            super::origin_host_topic(token, day, true, "epoca-1"),
            super::origin_host_topic(token, day, false, "identidade-joiner"),
            "oferta ao joiner nunca cai na topic do dono"
        );
    }

    #[test]
    fn crypto_roundtrip() {
        let k = key_for("abc");
        let s = seal(&k, b"hello");
        assert_eq!(open(&k, &s).as_deref(), Some(&b"hello"[..]));
        assert!(open(&key_for("abd"), &s).is_none());
        let mut t = s.clone();
        *t.last_mut().unwrap() ^= 1;
        assert!(open(&k, &t).is_none());
    }
    #[test]
    fn crypto_in_place_reuse() {
        let c = Cipher::new(&key_for("reuse-key"));
        let mut wire = Vec::with_capacity(128);
        let mut plain = Vec::with_capacity(128);
        for msg in [b"".as_slice(), b"a", b"voice-10ms-payload-0123456789"] {
            wire.clear();
            wire.extend_from_slice(&[0xAA, 0xBB]); // caller header prefix
            c.seal_append(b"hdr", msg, &mut wire);
            assert_eq!(&wire[..2], &[0xAA, 0xBB]);
            assert!(
                !c.open_into(b"other", &wire[2..], &mut plain),
                "AAD is bound"
            );
            assert!(c.open_into(b"hdr", &wire[2..], &mut plain));
            assert_eq!(plain.as_slice(), msg);
        }
        // Tampered tag must fail and clear output buffer
        *wire.last_mut().unwrap() ^= 0x80;
        assert!(!c.open_into(b"hdr", &wire[2..], &mut plain));
        assert!(plain.is_empty());
    }
    #[test]
    fn mqtt_framing() {
        let p = mqtt_publish("a/b", &vec![7u8; 300]);
        let mut buf = p.clone();
        buf.extend_from_slice(&[0xD0, 0x00]); // PINGRESP after it
        let (ty, flags, body) = mqtt_next(&mut buf).unwrap();
        assert_eq!(ty, 3);
        let (topic, payload) = mqtt_parse_publish(flags, &body).unwrap();
        assert_eq!(topic, "a/b");
        assert_eq!(payload.len(), 300);
        assert_eq!(mqtt_next(&mut buf).map(|x| x.0), Some(13));
        assert!(mqtt_next(&mut buf).is_none());
        // partial packet waits for more bytes
        let mut part = p[..10].to_vec();
        assert!(mqtt_next(&mut part).is_none());
        assert_eq!(part.len(), 10);
    }
    #[test]
    fn hex_encodes_lowercase() {
        assert_eq!(hex(&[]), "");
        assert_eq!(hex(&[0, 255, 16]), "00ff10");
        assert_eq!(hex(&[0xab, 0xcd]), "abcd");
    }
    #[test]
    fn known_key() {
        // SHA-256("instscreen-v1:abc") must stay stable: it derives every room key.
        let k = key_for("abc");
        assert_eq!(k.len(), 32);
    }
    #[test]
    fn v2_aad_and_daily_topics() {
        let k = key_for("tok123");
        let t1 = topic_host_v2("tok123", 20_000);
        let t2 = topic_host_v2("tok123", 20_001);
        assert!(t1.starts_with("instscreen/v2/") && t1.ends_with("/h"));
        assert_ne!(t1, t2, "topic rotates every UTC day");
        assert!(!t1.contains("tok123"), "token never appears in clear");
        let sealed = seal_aad(&k, t1.as_bytes(), b"offer");
        assert_eq!(
            open_aad(&k, t1.as_bytes(), &sealed).as_deref(),
            Some(&b"offer"[..])
        );
        assert!(
            open_aad(&k, t2.as_bytes(), &sealed).is_none(),
            "wrong topic AAD must fail"
        );
        assert!(open(&k, &sealed).is_none(), "missing AAD must fail");
    }
    #[test]
    fn default_invite_link_is_native_and_keeps_fragment_fields() {
        let cfg = RelayConfig::default();
        let room = Room {
            id: "sala".into(),
            token: "segredo".into(),
        };
        let link = cfg.link(&room);
        assert_eq!(link, "instscreen://sala/sala#t=segredo");
        assert!(
            !link.starts_with("http://") && !link.starts_with("https://"),
            "invite must not depend on a published page: {link}"
        );
    }

    // ---- Regressão: presença da sala fixa (objetivo 1.3, testes primeiro) ----
    // Nenhum código de produção neste bloco. O seam mínimo esperado da
    // implementação (funções privadas/pub(crate) em relay.rs, sem API pública
    // nova nem formato de fio imposto aqui) é:
    //
    //   pub(crate) enum PresenceKind { Online, Live }
    //   pub(crate) struct PresenceNotice {
    //       pub instance: String,    // identidade da instância do dono
    //       pub connection: u64,     // geração da conexão naquele broker
    //       pub revision: u64,       // revisão de estado, monotônica
    //       pub kind: PresenceKind,
    //       pub expires_at: u64,     // validade injetável (segundos)
    //   }
    //   pub(crate) enum RoomDecision { Waiting, Attempt, Live }
    //   pub(crate) struct PresenceGate { /* privado */ }
    //   impl PresenceGate {
    //       pub(crate) fn new() -> Self;
    //       pub(crate) fn begin_attempt(&mut self, attempt: &str);
    //       pub(crate) fn note_retained(&mut self, broker: &str,
    //           notice: &PresenceNotice, now: u64);
    //       pub(crate) fn note_lwt(&mut self, broker: &str, instance: &str,
    //           connection: u64, revision: u64, now: u64);
    //       pub(crate) fn note_response(&mut self, broker: &str, attempt: &str,
    //           notice: &PresenceNotice, now: u64);
    //       pub(crate) fn note_media(&mut self, now: u64);
    //       pub(crate) fn decision(&self, now: u64) -> RoomDecision;
    //   }
    //   pub fn mqtt_connect_with_will(client_id: &str, keepalive: u16,
    //       will_topic: &str, will_payload: &[u8], will_retain: bool) -> Vec<u8>;
    //   pub fn mqtt_publish_retained(topic: &str, payload: &[u8]) -> Vec<u8>;
    //
    // Semântica que os casos abaixo fixam: presença retida Online mantém
    // Waiting e retida Live só vira Attempt (nunca confirma). Só uma resposta
    // nova, autenticada (o chamador só alimenta o gate após Cipher::open_aad
    // com o tópico do viewer como AAD, como viewer_request_with_vid já faz) e
    // relativa à tentativa corrente confirma Live, por qualquer broker.
    // Revisão maior de outra instância aposenta a anterior; revisão anterior
    // ou duplicada não reaplica estado. LWT só vale para a conexão que o
    // registrou naquele broker. Sem resposta nova, presença expirada volta a
    // Waiting, salvo mídia ainda chegando. Os wrappers mqtt_connect e
    // mqtt_publish atuais ficam intactos (sem Will, sem retain).

    const BROKER_A: &str = "broker-a-sintetico";
    const BROKER_B: &str = "broker-b-sintetico";
    const NOW: u64 = 1_000;

    fn presence_notice(
        instance: &str,
        connection: u64,
        revision: u64,
        kind: PresenceKind,
    ) -> PresenceNotice {
        PresenceNotice {
            instance: instance.into(),
            connection,
            revision,
            kind,
            expires_at: NOW + 1_000,
        }
    }

    #[test]
    fn retained_online_idle_waits_and_retained_live_only_prompts_attempt() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        // App aberto sem transmissão: presença retida online mantém a espera.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 1, PresenceKind::Online),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "online e idle: espectador aguarda"
        );
        // Anúncio retido ao vivo apenas orienta a tentativa, sem confirmar.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 2, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Attempt,
            "retido ao vivo orienta a tentativa"
        );
        assert_ne!(
            gate.decision(NOW),
            RoomDecision::Live,
            "retido nunca confirma ao vivo sozinho"
        );
    }

    #[test]
    fn fresh_response_on_b_confirms_despite_old_retained_and_lwt_from_a() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // LWT de A derruba a pista daquela conexão, mas não bloqueia B.
        gate.note_lwt(BROKER_A, "instancia-a", 1, 1, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "LWT da conexão corrente de A derruba a pista de A"
        );
        gate.note_response(
            BROKER_B,
            "attempt-1",
            &presence_notice("instancia-a", 1, 2, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "resposta nova autenticada em qualquer broker confirma"
        );
        // Retido antigo atrasado de A não rebaixa o estado confirmado.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "anúncio retido antigo não derruba a confirmação"
        );
    }

    #[test]
    fn delayed_lwt_from_old_connection_ignores_new_connection_even_on_same_broker() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        // Reconexão no mesmo broker: nova geração de conexão substitui a antiga.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 2, 2, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        gate.note_lwt(BROKER_A, "instancia-a", 1, 1, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Attempt,
            "LWT atrasado da conexão antiga não invalida a nova conexão"
        );
        gate.note_response(
            BROKER_A,
            "attempt-1",
            &presence_notice("instancia-a", 2, 3, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        gate.note_lwt(BROKER_A, "instancia-a", 1, 1, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "LWT atrasado da conexão antiga não derruba sessão confirmada"
        );
    }

    #[test]
    fn abrupt_offline_on_last_connection_waits_unless_media_is_still_flowing() {
        // Sem mídia: offline abrupto na última conexão volta a aguardar.
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_response(
            BROKER_A,
            "attempt-1",
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        gate.note_lwt(BROKER_A, "instancia-a", 1, 1, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "LWT da última conexão, sem mídia, volta a aguardar"
        );

        // Com mídia ainda chegando no mesmo instante, a sessão se preserva.
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_response(
            BROKER_A,
            "attempt-1",
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        gate.note_media(NOW);
        gate.note_lwt(BROKER_A, "instancia-a", 1, 1, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "mídia em curso preserva a sessão apesar do LWT"
        );

        // LWT de um broker não derruba enquanto a fonte confirmada é outro;
        // quando cai a última fonte, volta a aguardar.
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        gate.note_response(
            BROKER_B,
            "attempt-1",
            &presence_notice("instancia-a", 1, 2, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        gate.note_lwt(BROKER_A, "instancia-a", 1, 1, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "LWT de A não derruba a fonte confirmada por B"
        );
        gate.note_lwt(BROKER_B, "instancia-a", 1, 2, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "caindo a última fonte confirmada, volta a aguardar"
        );
    }

    #[test]
    fn expired_presence_without_new_response_or_media_waits_again() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        let mut hint = presence_notice("instancia-a", 1, 1, PresenceKind::Live);
        hint.expires_at = NOW + 10;
        gate.note_retained(BROKER_A, &hint, NOW);
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Waiting,
            "validade expirada sem resposta nova: aguarda de novo"
        );

        // Também vale depois de confirmado, sem resposta nova nem mídia.
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        let mut live = presence_notice("instancia-a", 1, 1, PresenceKind::Live);
        live.expires_at = NOW + 10;
        gate.note_response(BROKER_A, "attempt-1", &live, NOW);
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Waiting,
            "confirmado mas expirado, sem resposta nova: aguarda"
        );
    }

    #[test]
    fn duplicates_stale_revisions_and_retired_instance_do_not_reapply_state() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 7, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // Duplicada: mesmo estado, sem reaplicar.
        gate.note_retained(
            BROKER_B,
            &presence_notice("instancia-a", 1, 7, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // Revisão anterior da mesma instância não rebaixa a pista atual.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 6, PresenceKind::Online),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Attempt,
            "revisão anterior não reaplica estado"
        );
        // Instância nova em revisão maior aposenta a anterior.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-b", 1, 8, PresenceKind::Online),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "instância nova online substitui a pista da aposentada"
        );
        // Aviso atrasado da instância aposentada não ressuscita a pista.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 7, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "instância aposentada não reaplica estado"
        );
    }

    #[test]
    fn stale_or_uncorrelated_responses_do_not_confirm_live() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 10, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // Resposta de outra tentativa (sem correlação com a corrente).
        gate.note_response(
            BROKER_B,
            "attempt-antiga",
            &presence_notice("instancia-a", 1, 11, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Attempt,
            "resposta sem correlação com a tentativa atual não confirma"
        );
        // Resposta da tentativa atual, mas de revisão anterior à pista vigente.
        gate.note_response(
            BROKER_B,
            "attempt-1",
            &presence_notice("instancia-a", 1, 9, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Attempt,
            "resposta de revisão anterior não confirma"
        );
        // A resposta nova e correlata confirma; duplicada é inofensiva.
        let notice = presence_notice("instancia-a", 1, 12, PresenceKind::Live);
        gate.note_response(BROKER_B, "attempt-1", &notice, NOW);
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        gate.note_response(BROKER_A, "attempt-1", &notice, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "resposta duplicada não muda o estado confirmado"
        );

        // Sem tentativa corrente, nenhuma resposta confirma.
        let mut gate = PresenceGate::new();
        gate.note_response(
            BROKER_A,
            "attempt-1",
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "sem tentativa corrente não há correlação"
        );
    }

    #[test]
    fn lower_order_instance_response_confirms_despite_newer_other_instance_hint() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        // Pista retida de outra instancia, de ordem maior (revisao 9), chega
        // antes: por si so, apenas orienta a tentativa.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-b", 1, 9, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // Resposta nova, correlata a tentativa atual e com validade corrente,
        // da instancia de ordem menor (revisao 5) confirma por qualquer
        // broker; a pista retida de outra instancia nao bloqueia. (O caso de
        // resposta antiga da mesma instancia continua rejeitado acima.)
        gate.note_response(
            BROKER_B,
            "attempt-1",
            &presence_notice("instancia-a", 1, 5, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "resposta correlata confirma apesar da pista retida de ordem maior"
        );
    }

    #[test]
    fn lwt_from_a_with_newer_instance_and_revision_removes_only_a_not_b_confirmation() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 5, PresenceKind::Live),
            NOW,
        );
        gate.note_response(
            BROKER_B,
            "attempt-1",
            &presence_notice("instancia-a", 1, 5, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        // LWT de A com instancia/revisao superiores: retira somente o que era
        // de A; a confirmacao nova vinda de B continua valendo.
        gate.note_lwt(BROKER_A, "instancia-b", 1, 9, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "LWT superior de A nao derruba a confirmacao de B"
        );
        // O Will da conexao registrada por A retira apenas a sua pista.
        gate.note_lwt(BROKER_A, "instancia-a", 1, 5, NOW);
        // So o LWT da propria fonte confirmada derruba a sessao.
        gate.note_lwt(BROKER_B, "instancia-a", 1, 5, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "LWT da fonte confirmada em B volta a aguardar"
        );
    }

    #[test]
    fn newer_retained_from_a_informs_attempt_without_erasing_b_confirmation() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_response(
            BROKER_B,
            "attempt-1",
            &presence_notice("instancia-a", 1, 5, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        // Anuncio retido mais novo de A entra como pista de tentativa, mas
        // nao apaga a confirmacao nova ja obtida por B.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 6, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "retido mais novo de A nao apaga a confirmacao de B"
        );
        // Caindo B, resta a pista mais nova de A apenas como tentativa.
        gate.note_lwt(BROKER_B, "instancia-a", 1, 5, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Attempt,
            "sem B, a pista de A informa tentativa sem confirmar"
        );
    }

    #[test]
    fn delayed_equal_revision_earlier_connection_cannot_reassociate_or_drop_confirmation() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        // Broker A ja na geracao de conexao 2, mesma revisao 5.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 2, 5, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        gate.note_response(
            BROKER_A,
            "attempt-1",
            &presence_notice("instancia-a", 2, 5, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        // Anuncio atrasado da geracao anterior (1) na mesma revisao nao pode
        // reassociar a confirmacao a geracao antiga.
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 5, PresenceKind::Live),
            NOW,
        );
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "retido atrasado da geracao anterior nao reassocia a confirmacao"
        );
        // Nem o LWT dessa geracao antiga derruba a sessao da geracao atual.
        gate.note_lwt(BROKER_A, "instancia-a", 1, 5, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "LWT da geracao anterior nao derruba a confirmacao atual"
        );
        // O LWT da geracao confirmada, sim, encerra.
        gate.note_lwt(BROKER_A, "instancia-a", 2, 5, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Waiting,
            "LWT da geracao confirmada volta a aguardar"
        );
    }

    #[test]
    fn sealed_response_with_invalid_aead_does_not_confirm_live() {
        let token = "token-ficticio-presenca";
        let cipher = Cipher::new(&key_for(token));
        let topic = topic_viewer_v2(token, 20_000, "attempt-1");
        let notice = presence_notice("instancia-a", 1, 2, PresenceKind::Live);
        let sealed = cipher.seal_aad(topic.as_bytes(), b"resposta-autenticada");

        let feed = |gate: &mut PresenceGate, payload: &[u8]| {
            if cipher.open_aad(topic.as_bytes(), payload).is_some() {
                gate.note_response(BROKER_B, "attempt-1", &notice, NOW);
            }
        };

        // Selada válida para o tópico do viewer da tentativa: confirma.
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        feed(&mut gate, &sealed);
        assert_eq!(gate.decision(NOW), RoomDecision::Live);

        // Gate com apenas a pista retida, para as tentativas inválidas abaixo.
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);

        // Tag adulterada: o Cipher rejeita e o gate nem é alimentado.
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 0x80;
        assert!(
            cipher.open_aad(topic.as_bytes(), &tampered).is_none(),
            "tag adulterada rejeitada pelo AEAD"
        );
        feed(&mut gate, &tampered);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Attempt,
            "AEAD inválida não confirma ao vivo"
        );

        // Selada para o tópico de outra tentativa: AAD vinculada ao tópico barra.
        let other_topic = topic_viewer_v2(token, 20_000, "attempt-2");
        let sealed_other = cipher.seal_aad(other_topic.as_bytes(), b"resposta-autenticada");
        assert!(
            cipher.open_aad(topic.as_bytes(), &sealed_other).is_none(),
            "AAD de outro tópico rejeitada"
        );
        feed(&mut gate, &sealed_other);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Attempt,
            "resposta selada para outro tópico não confirma"
        );

        // Chave errada não abre; o legado v1 sem AAD segue abrindo como legado,
        // mas nunca como resposta v2 vinculada ao tópico.
        let wrong = Cipher::new(&key_for("token-ficticio-errado"));
        assert!(wrong.open_aad(topic.as_bytes(), &sealed).is_none());
        let legacy = cipher.seal(b"resposta-autenticada");
        assert_eq!(
            cipher.open(&legacy).as_deref(),
            Some(&b"resposta-autenticada"[..]),
            "Cipher legado v1 preservado"
        );
        assert!(cipher.open_aad(topic.as_bytes(), &legacy).is_none());
    }

    #[test]
    fn mqtt_connect_with_will_sets_will_bits_and_preserves_plain_connect() {
        fn read_str(body: &[u8], pos: &mut usize) -> Vec<u8> {
            let len = u16::from_be_bytes([body[*pos], body[*pos + 1]]) as usize;
            *pos += 2;
            let s = body[*pos..*pos + len].to_vec();
            *pos += len;
            s
        }
        let pkt = mqtt_connect_with_will("cliente-teste", 30, "presenca/topico", b"offline", true);
        let mut buf = pkt;
        let (ty, _flags, body) = mqtt_next(&mut buf).unwrap();
        assert_eq!(ty, 1, "CONNECT");
        assert_eq!(&body[2..6], b"MQTT");
        assert_eq!(body[6], 4, "MQTT 3.1.1");
        assert_eq!(
            body[7],
            0x02 | 0x04 | 0x20,
            "clean session + Will + Will Retain, Will QoS 0"
        );
        assert_eq!(&body[8..10], &30u16.to_be_bytes(), "keepalive");
        let mut pos = 10;
        assert_eq!(read_str(&body, &mut pos), b"cliente-teste".to_vec());
        assert_eq!(read_str(&body, &mut pos), b"presenca/topico".to_vec());
        // Will Message (MQTT 3.1.1 seção 3.1.3.3): comprimento u16 big-endian,
        // payload em seguida e nada depois dele no CONNECT.
        let will_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2;
        assert_eq!(will_len, b"offline".len(), "comprimento do Will Message");
        assert_eq!(&body[pos..pos + will_len], b"offline");
        assert_eq!(pos + will_len, body.len(), "nada depois do Will Message");

        // Sem retain no Will, so o bit Will liga; payload binario (zeros e
        // bytes invalidos em UTF-8) atravessa intacto no mesmo formato.
        let bin_payload: &[u8] = &[0x00, 0xff, 0xfe, 0x80, 0x00, b'x'];
        let pkt =
            mqtt_connect_with_will("cliente-teste", 30, "presenca/topico", bin_payload, false);
        let mut buf = pkt;
        let (_ty, _flags, body) = mqtt_next(&mut buf).unwrap();
        assert_eq!(body[7], 0x02 | 0x04, "Will sem retain");
        let mut pos = 10;
        assert_eq!(read_str(&body, &mut pos), b"cliente-teste".to_vec());
        assert_eq!(read_str(&body, &mut pos), b"presenca/topico".to_vec());
        let will_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2;
        assert_eq!(will_len, bin_payload.len());
        assert_eq!(&body[pos..pos + will_len], bin_payload);
        assert_eq!(
            pos + will_len,
            body.len(),
            "nada depois do Will Message binario"
        );

        // Wrapper atual preservado: CONNECT limpo, sem Will.
        let pkt = mqtt_connect("cliente-teste", 30);
        let mut buf = pkt;
        let (ty, _flags, body) = mqtt_next(&mut buf).unwrap();
        assert_eq!(ty, 1);
        assert_eq!(body[7], 0x02, "mqtt_connect atual não ganha Will");
        let mut pos = 10;
        assert_eq!(read_str(&body, &mut pos), b"cliente-teste".to_vec());
        assert_eq!(pos, body.len(), "sem campos de Will no wrapper atual");
    }

    #[test]
    fn mqtt_publish_retained_sets_retain_bit_and_preserves_plain_publish() {
        let pkt = mqtt_publish_retained("presenca/topico", b"payload-retido");
        assert_eq!(pkt[0], 0x31, "PUBLISH com retain");
        let mut buf = pkt;
        let (ty, flags, body) = mqtt_next(&mut buf).unwrap();
        assert_eq!(ty, 3);
        assert_eq!(flags, 0x01, "bit retain ligado");
        let (topic, payload) = mqtt_parse_publish(flags, &body).unwrap();
        assert_eq!(topic, "presenca/topico");
        assert_eq!(payload, b"payload-retido");

        // Wrapper atual preservado: PUBLISH sem retain (QoS 0).
        let plain = mqtt_publish("presenca/topico", b"payload-retido");
        assert_eq!(plain[0], 0x30, "mqtt_publish atual não ganha retain");
    }

    // ---- Revisão agy (etapa 1.6): Live durante a espera e expiração do watermark ----

    fn epoch_instance(epoch: u64, seed: u64) -> String {
        format!("{epoch:020}-{seed:016x}")
    }

    #[test]
    fn live_transition_during_wait_prompts_once_renewal_duplicate_and_lwt_do_not() {
        let token = "token-sintetico-live";
        let key = key_for(token);
        let topic = topic_presence(token);
        let gate = Arc::new(Mutex::new(PresenceGate::new()));
        gate.lock().unwrap().begin_attempt("attempt-1");
        let feed = |broker: &str, notice: &PresenceNotice, now: u64, retained: bool, will: bool| {
            let payload = seal_presence_notice(&key, &topic, notice, will);
            feed_presence_publish(&gate, &key, broker, &topic, &payload, now, retained)
        };
        // Retido Online no início da espera: sem nova tentativa, aguarda.
        let online = presence_notice("instancia-a", 1, 1, PresenceKind::Online);
        assert!(!feed(BROKER_A, &online, NOW, true, false));
        assert_eq!(gate.lock().unwrap().decision(NOW), RoomDecision::Waiting);
        // Transição Online -> Live durante a janela ativa: orienta a nova
        // tentativa já (antes só valia ao expirar a request), mas a dica
        // autenticada não confirma ao vivo sozinha.
        let live = presence_notice("instancia-a", 1, 2, PresenceKind::Live);
        assert!(feed(BROKER_A, &live, NOW + 1, false, false));
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 1),
            RoomDecision::Attempt,
            "dica ao vivo orienta a tentativa sem confirmar"
        );
        // Renovação da mesma revisão (expiry maior) não dispara outra oferta.
        let mut renewal = live.clone();
        renewal.expires_at = NOW + 2_000;
        assert!(!feed(BROKER_A, &renewal, NOW + 2, false, false));
        // Duplicata cross-broker da mesma dica já corrente também não dispara;
        // a nova tentativa continua com o mesmo (vid, ts) deduplicado.
        assert!(!feed(BROKER_B, &live, NOW + 3, false, false));
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 3),
            RoomDecision::Attempt
        );
        // Payload adulterado nem abre: não alimenta o gate nem dispara.
        let mut tampered = seal_presence_notice(
            &key,
            &topic,
            &presence_notice("instancia-a", 1, 3, PresenceKind::Live),
            false,
        );
        *tampered.last_mut().unwrap() ^= 0x80;
        assert!(!feed_presence_publish(
            &gate,
            &key,
            BROKER_A,
            &topic,
            &tampered,
            NOW + 4,
            false,
        ));
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 4),
            RoomDecision::Attempt
        );
        // LWT isolado: conexão errada e broker errado não derrubam a dica;
        // só o LWT da própria conexão em cada broker remove a sua.
        let wrong_conn = presence_notice("instancia-a", 99, 2, PresenceKind::Live);
        assert!(!feed(BROKER_A, &wrong_conn, NOW + 5, false, true));
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 5),
            RoomDecision::Attempt
        );
        let will_a = presence_notice("instancia-a", 1, 2, PresenceKind::Live);
        assert!(!feed(BROKER_A, &will_a, NOW + 6, false, true));
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 6),
            RoomDecision::Attempt,
            "LWT de A não remove a dica de B"
        );
        assert!(!feed(BROKER_B, &will_a, NOW + 7, false, true));
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 7),
            RoomDecision::Waiting
        );
    }

    #[test]
    fn retained_live_replay_does_not_prompt_but_online_transition_or_live_publish_does() {
        let token = "token-sintetico-replay";
        let key = key_for(token);
        let topic = topic_presence(token);
        // Replay retido da subscrição no início da espera: a request corrente
        // segue até a resposta autenticada, sem ciclo extra de ofertas.
        let gate = Arc::new(Mutex::new(PresenceGate::new()));
        gate.lock().unwrap().begin_attempt("attempt-1");
        let live1 = presence_notice("instancia-a", 1, 1, PresenceKind::Live);
        let payload = seal_presence_notice(&key, &topic, &live1, false);
        assert!(!feed_presence_publish(
            &gate, &key, BROKER_A, &topic, &payload, NOW, true,
        ));
        assert_eq!(gate.lock().unwrap().decision(NOW), RoomDecision::Attempt);
        // Com Online corrente conhecido, o Live seguinte é a transição
        // Online -> Live; mas, RETIDO (RETAIN=1), jamais interrompe a
        // oferta corrente: só atualiza a dica para Attempt. Quem confirma
        // é a resposta autenticada correlata à tentativa corrente.
        let gate = Arc::new(Mutex::new(PresenceGate::new()));
        gate.lock().unwrap().begin_attempt("attempt-1");
        let online = presence_notice("instancia-a", 1, 1, PresenceKind::Online);
        let payload = seal_presence_notice(&key, &topic, &online, false);
        assert!(!feed_presence_publish(
            &gate, &key, BROKER_A, &topic, &payload, NOW, true,
        ));
        let live2 = presence_notice("instancia-a", 1, 2, PresenceKind::Live);
        let payload = seal_presence_notice(&key, &topic, &live2, false);
        assert!(
            !feed_presence_publish(&gate, &key, BROKER_A, &topic, &payload, NOW + 1, true,),
            "Live retido nunca interrompe a oferta corrente, mesmo após Online"
        );
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 1),
            RoomDecision::Attempt,
            "Live retido atualiza a dica sem confirmar nem interromper"
        );
        gate.lock().unwrap().note_response(
            BROKER_B,
            "attempt-1",
            &presence_notice("instancia-a", 1, 3, PresenceKind::Live),
            NOW + 2,
        );
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 2),
            RoomDecision::Live,
            "resposta autenticada correlata vence após o Live retido"
        );
        // Primeira publicação ao vivo da espera (sem dica anterior alguma):
        // não é replay retido, orienta a nova tentativa.
        let gate = Arc::new(Mutex::new(PresenceGate::new()));
        gate.lock().unwrap().begin_attempt("attempt-1");
        let payload = seal_presence_notice(&key, &topic, &live1, false);
        assert!(feed_presence_publish(
            &gate, &key, BROKER_A, &topic, &payload, NOW, false,
        ));
    }

    #[test]
    fn retained_live_after_online_from_other_broker_does_not_interrupt_but_response_wins() {
        let token = "token-sintetico-replay-outro-broker";
        let key = key_for(token);
        let topic = topic_presence(token);
        let gate = Arc::new(Mutex::new(PresenceGate::new()));
        gate.lock().unwrap().begin_attempt("attempt-1");
        // Online retido chega por B e mantém a espera.
        let online = presence_notice("instancia-a", 1, 1, PresenceKind::Online);
        let payload = seal_presence_notice(&key, &topic, &online, false);
        assert!(!feed_presence_publish(
            &gate, &key, BROKER_B, &topic, &payload, NOW, true,
        ));
        assert_eq!(gate.lock().unwrap().decision(NOW), RoomDecision::Waiting);
        // Live retido chega por A: atualiza a dica, mas jamais interrompe a
        // oferta corrente só porque há um Online retido de outro broker.
        let live = presence_notice("instancia-a", 1, 2, PresenceKind::Live);
        let payload = seal_presence_notice(&key, &topic, &live, false);
        assert!(
            !feed_presence_publish(&gate, &key, BROKER_A, &topic, &payload, NOW + 1, true,),
            "Live retido (RETAIN=1) não interrompe por Online de outro broker"
        );
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 1),
            RoomDecision::Attempt,
            "dica atualizada orienta a próxima tentativa sem confirmar"
        );
        // A resposta autenticada correlata à tentativa corrente é quem vence.
        gate.lock().unwrap().note_response(
            BROKER_B,
            "attempt-1",
            &presence_notice("instancia-a", 1, 3, PresenceKind::Live),
            NOW + 2,
        );
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 2),
            RoomDecision::Live,
            "resposta autenticada correlata confirma"
        );
    }

    #[test]
    fn retained_live_after_online_from_previous_attempt_does_not_interrupt_current_offer() {
        let token = "token-sintetico-replay-tentativa-anterior";
        let key = key_for(token);
        let topic = topic_presence(token);
        let gate = Arc::new(Mutex::new(PresenceGate::new()));
        gate.lock().unwrap().begin_attempt("attempt-1");
        // Online retido da tentativa anterior: a dica sobrevive à troca de
        // tentativa (só provas são por tentativa), mas segue só Online.
        let online = presence_notice("instancia-a", 1, 1, PresenceKind::Online);
        let payload = seal_presence_notice(&key, &topic, &online, false);
        assert!(!feed_presence_publish(
            &gate, &key, BROKER_A, &topic, &payload, NOW, true,
        ));
        gate.lock().unwrap().begin_attempt("attempt-2");
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 1),
            RoomDecision::Waiting,
            "dica Online herdada da tentativa anterior mantém a espera"
        );
        // O replay retido do Live na nova tentativa não interrompe a oferta
        // corrente por causa desse Online herdado.
        let live = presence_notice("instancia-a", 1, 2, PresenceKind::Live);
        let payload = seal_presence_notice(&key, &topic, &live, false);
        assert!(
            !feed_presence_publish(&gate, &key, BROKER_A, &topic, &payload, NOW + 1, true,),
            "Live retido não interrompe por Online de tentativa anterior"
        );
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 1),
            RoomDecision::Attempt
        );
        // Controle não retido preservado: a próxima transição Live não
        // retida (revisão nova) interrompe a tentativa corrente.
        let live3 = presence_notice("instancia-a", 1, 3, PresenceKind::Live);
        let payload = seal_presence_notice(&key, &topic, &live3, false);
        assert!(
            feed_presence_publish(&gate, &key, BROKER_A, &topic, &payload, NOW + 2, false,),
            "Live não retido segue interrompendo a oferta corrente"
        );
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 2),
            RoomDecision::Attempt
        );
    }

    #[test]
    fn dropping_a_publisher_does_not_wait_for_a_broker_that_never_answers() {
        use simulated_broker::SimulatedBroker;
        // O publicador é encerrado na thread da janela ("Novo link", troca de
        // broker, sair do app): preso na abertura, segurava ~4,4 s.
        let broker = SimulatedBroker::start();
        broker.set_hold_handshake(true);
        let handler: Handler = Arc::new(|_: &str| (200, String::new()));
        let held = Arc::downgrade(&handler);
        let relay = Relay::start(
            RelayConfig {
                brokers: vec![broker.url()],
            },
            &Room::generate(),
            handler,
        )
        .expect("publicador");
        std::thread::sleep(Duration::from_millis(200));
        let t = Instant::now();
        drop(relay);
        let dropped = t.elapsed();
        broker.set_hold_handshake(false);
        assert!(
            dropped < Duration::from_secs(1),
            "o encerramento esperou o broker: {dropped:?}"
        );
        assert!(
            held.upgrade().is_none(),
            "a rota que ainda encerra não pode segurar a sessão"
        );
    }

    #[test]
    fn live_publish_during_active_request_aborts_promptly_with_typed_retry() {
        use simulated_broker::SimulatedBroker;
        // Broker MQTT sintético em loopback: a request do espectador está
        // ativa (oferta enviada, sem resposta) quando o dono publica Online
        // e em seguida Live; o abort tipado chega na hora, não no timeout.
        let broker = SimulatedBroker::start();
        let token = "token-sintetico-integrado";
        let room = "sala-sintetica";
        let key = key_for(token);
        let presence_topic = topic_presence(token);
        let (vid, ts) = new_viewer_id();
        let gate = Arc::new(Mutex::new(PresenceGate::new()));
        gate.lock().unwrap().begin_attempt(&vid);
        let cancel = Arc::new(AtomicBool::new(false));
        let (url, gate_thread, cancel_thread) = (broker.url(), gate.clone(), cancel.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let res = viewer_request_with_gate(
                &url,
                room,
                token,
                &vid,
                ts,
                serde_json::json!({ "sdp": "oferta-sintetica" }),
                Duration::from_secs(10),
                Some(&cancel_thread),
                gate_thread,
            );
            let _ = tx.send(res);
        });
        let host_topic = topic_host_v2(token, utc_day(ts));
        broker.wait_for("oferta do espectador", |b| {
            b.recorded().iter().any(|p| p.topic == host_topic)
        });
        let live_notice = |kind: PresenceKind, revision: u64| PresenceNotice {
            instance: "instancia-integrada".to_string(),
            connection: 1,
            revision,
            kind,
            expires_at: now_secs().saturating_add(PRESENCE_TTL_SECS),
        };
        broker.publish(
            &presence_topic,
            &seal_presence_notice(
                &key,
                &presence_topic,
                &live_notice(PresenceKind::Online, 1),
                false,
            ),
            false,
        );
        std::thread::sleep(Duration::from_millis(150));
        broker.publish(
            &presence_topic,
            &seal_presence_notice(
                &key,
                &presence_topic,
                &live_notice(PresenceKind::Live, 2),
                false,
            ),
            false,
        );
        // Timeout de 10s da request: o abort tipado chega bem antes disso.
        let res = rx
            .recv_timeout(Duration::from_secs(4))
            .expect("abort deve chegar na janela ativa, não no timeout");
        let err = res.expect_err("publicação ao vivo não é resposta autenticada");
        assert!(
            is_live_hint_retry(&err),
            "motivo propagado tipado, obtido: {err:#}"
        );
        assert!(cancel.load(Relaxed), "cancel das threads irmãs marcado");
        assert_eq!(
            gate.lock().unwrap().decision(now_secs()),
            RoomDecision::Attempt,
            "dica ao vivo orienta a nova tentativa sem confirmar"
        );
    }

    #[test]
    fn watermark_lapses_after_hint_expires_so_smaller_epoch_instance_counts() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        let newer = epoch_instance(200, 0xaaaa);
        let older = epoch_instance(100, 0xbbbb);
        let mut hint_newer = presence_notice(&newer, 1, 1, PresenceKind::Live);
        hint_newer.expires_at = NOW + 10;
        gate.note_retained(BROKER_A, &hint_newer, NOW);
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // Enquanto a dica mais nova está corrente, o aviso da instância de
        // epoch menor continua suprimido pelo watermark.
        let hint_older1 = presence_notice(&older, 1, 1, PresenceKind::Live);
        gate.note_retained(BROKER_A, &hint_older1, NOW + 5);
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Waiting,
            "dica suprimida enquanto corrente não sobrevive à expiração da outra"
        );
        // Expirada a dica anterior, a instância nova de epoch menor volta a
        // ser considerada pelas suas próprias publicações renovadas.
        let hint_older2 = presence_notice(&older, 1, 2, PresenceKind::Live);
        gate.note_retained(BROKER_A, &hint_older2, NOW + 11);
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Attempt,
            "epoch menor conta após expirar a dica do watermark"
        );
        // Monotonicidade dentro da instância segue valendo após a queda do
        // watermark: revisão atrasada dela não reaplica estado.
        gate.note_retained(
            BROKER_A,
            &presence_notice(&older, 1, 1, PresenceKind::Online),
            NOW + 12,
        );
        assert_eq!(gate.decision(NOW + 12), RoomDecision::Attempt);
        // LWT remove somente a sua conexão: a errada nada derruba, a nova
        // geração substitui a antiga e só o LWT dela encerra a dica.
        gate.note_lwt(BROKER_A, &older, 99, 2, NOW + 12);
        assert_eq!(gate.decision(NOW + 12), RoomDecision::Attempt);
        gate.note_retained(
            BROKER_A,
            &presence_notice(&older, 2, 3, PresenceKind::Live),
            NOW + 13,
        );
        assert_eq!(gate.decision(NOW + 13), RoomDecision::Attempt);
        gate.note_lwt(BROKER_A, &older, 1, 3, NOW + 14);
        assert_eq!(
            gate.decision(NOW + 14),
            RoomDecision::Attempt,
            "LWT da geração antiga não derruba a nova"
        );
        gate.note_lwt(BROKER_A, &older, 2, 3, NOW + 15);
        assert_eq!(gate.decision(NOW + 15), RoomDecision::Waiting);
    }

    #[test]
    fn current_proof_keeps_watermark_suppression_after_hint_expires() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        let newer = epoch_instance(200, 0xaaaa);
        let older = epoch_instance(100, 0xbbbb);
        let oldest = epoch_instance(50, 0xcccc);
        let mut hint_newer = presence_notice(&newer, 1, 1, PresenceKind::Live);
        hint_newer.expires_at = NOW + 10;
        gate.note_retained(BROKER_A, &hint_newer, NOW);
        // Resposta autenticada correlata de epoch menor confirma (prova) e
        // não desloca a dica; a prova corrente mantém o watermark vivo.
        let proof = presence_notice(&older, 1, 1, PresenceKind::Live);
        gate.note_response(BROKER_B, "attempt-1", &proof, NOW + 1);
        assert_eq!(gate.decision(NOW + 1), RoomDecision::Live);
        // Expirada a dica mais nova, a dica da instância mais antiga ainda é
        // suprimida enquanto a prova estiver corrente.
        let hint_oldest1 = presence_notice(&oldest, 1, 1, PresenceKind::Live);
        gate.note_retained(BROKER_A, &hint_oldest1, NOW + 11);
        assert_eq!(gate.decision(NOW + 11), RoomDecision::Live);
        // Caindo só a prova da sua conexão, a supressão cai junto: se a dica
        // antiga tivesse entrado, restaria Attempt em vez de Waiting.
        gate.note_lwt(BROKER_B, &older, 1, 1, NOW + 11);
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Waiting,
            "sem prova nem dica correntes, o watermark não suprime mais"
        );
        let hint_oldest2 = presence_notice(&oldest, 1, 2, PresenceKind::Live);
        gate.note_retained(BROKER_A, &hint_oldest2, NOW + 11);
        assert_eq!(gate.decision(NOW + 11), RoomDecision::Attempt);
    }

    // ---- Revisão agy (etapa 1.8): prazo da dica substituída por fonte superior ----
    // Ao trocar a dica de um broker por identidade/conexão/revisão superior,
    // o prazo é o do aviso novo, mesmo menor que o da dica antiga; só a
    // renovação da mesma fonte (mesma tupla) estende o prazo por max().

    #[test]
    fn superior_connection_hint_with_shorter_expiry_expires_by_its_own_deadline() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        // Dica longa na conexão 1 (prazo padrão do helper: NOW + 1_000).
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 5, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // Mesma identidade/revisão, conexão superior (2) com prazo menor:
        // a dica substituída expira pelo prazo da nova conexão, não pelo
        // prazo maior herdado da conexão anterior.
        let mut superior = presence_notice("instancia-a", 2, 5, PresenceKind::Live);
        superior.expires_at = NOW + 10;
        gate.note_retained(BROKER_A, &superior, NOW);
        assert_eq!(gate.decision(NOW + 10), RoomDecision::Attempt);
        // Isolamento de LWT intacto: o Will da conexão antiga e o de outro
        // broker não derrubam a dica da conexão superior.
        gate.note_lwt(BROKER_A, "instancia-a", 1, 5, NOW + 1);
        assert_eq!(
            gate.decision(NOW + 1),
            RoomDecision::Attempt,
            "LWT da conexão antiga não derruba a conexão superior"
        );
        gate.note_lwt(BROKER_B, "instancia-a", 2, 5, NOW + 1);
        assert_eq!(
            gate.decision(NOW + 1),
            RoomDecision::Attempt,
            "LWT de outro broker não derruba a dica de A"
        );
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Waiting,
            "conexão superior expira pelo próprio prazo menor"
        );
    }

    #[test]
    fn superior_revision_hint_with_shorter_expiry_expires_by_its_own_deadline() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        gate.note_retained(
            BROKER_A,
            &presence_notice("instancia-a", 1, 1, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // Revisão superior da mesma fonte, com prazo menor que a dica antiga.
        let mut superior = presence_notice("instancia-a", 1, 2, PresenceKind::Live);
        superior.expires_at = NOW + 10;
        gate.note_retained(BROKER_A, &superior, NOW);
        assert_eq!(gate.decision(NOW + 10), RoomDecision::Attempt);
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Waiting,
            "revisão superior expira pelo próprio prazo menor"
        );
    }

    #[test]
    fn superior_identity_hint_with_shorter_expiry_expires_by_its_own_deadline() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        let older = epoch_instance(100, 0xbbbb);
        let newer = epoch_instance(200, 0xaaaa);
        gate.note_retained(
            BROKER_A,
            &presence_notice(&older, 1, 9, PresenceKind::Live),
            NOW,
        );
        assert_eq!(gate.decision(NOW), RoomDecision::Attempt);
        // Identidade superior (epoch maior), mesmo com revisão menor, com
        // prazo menor que a dica da identidade antiga.
        let mut superior = presence_notice(&newer, 1, 1, PresenceKind::Live);
        superior.expires_at = NOW + 10;
        gate.note_retained(BROKER_A, &superior, NOW);
        assert_eq!(gate.decision(NOW + 10), RoomDecision::Attempt);
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Waiting,
            "identidade superior expira pelo próprio prazo menor"
        );
    }

    #[test]
    fn same_source_renewal_extends_hint_expiry_idempotently() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        let mut hint = presence_notice("instancia-a", 1, 1, PresenceKind::Live);
        hint.expires_at = NOW + 10;
        gate.note_retained(BROKER_A, &hint, NOW);
        assert_eq!(gate.decision(NOW + 10), RoomDecision::Attempt);
        // Renovação da mesma fonte (mesma identidade/conexão/revisão)
        // estende o prazo da dica além do original.
        let mut renewal = hint.clone();
        renewal.expires_at = NOW + 100;
        gate.note_retained(BROKER_A, &renewal, NOW + 5);
        // Duplicata tardia da mesma fonte com prazo menor não encolhe o
        // prazo já estendido (extensão idempotente, como nas provas).
        let mut duplicate = hint.clone();
        duplicate.expires_at = NOW + 20;
        gate.note_retained(BROKER_A, &duplicate, NOW + 6);
        assert_eq!(
            gate.decision(NOW + 50),
            RoomDecision::Attempt,
            "renovação estende e duplicata menor não encolhe"
        );
        assert_eq!(gate.decision(NOW + 100), RoomDecision::Attempt);
        assert_eq!(
            gate.decision(NOW + 101),
            RoomDecision::Waiting,
            "prazo estendido cumpre a própria expiração"
        );
    }

    #[test]
    fn current_proof_outranks_short_lived_superior_hint_until_proof_expires() {
        let mut gate = PresenceGate::new();
        gate.begin_attempt("attempt-1");
        // Prova correlata longa em B (revisão 5, prazo padrão NOW + 1_000).
        let proof = presence_notice("instancia-a", 1, 5, PresenceKind::Live);
        gate.note_response(BROKER_B, "attempt-1", &proof, NOW);
        assert_eq!(gate.decision(NOW), RoomDecision::Live);
        // Dica superior (revisão 6) em A, de prazo curto: entra como dica,
        // mas não apaga a prova corrente de B.
        let mut superior = presence_notice("instancia-a", 1, 6, PresenceKind::Live);
        superior.expires_at = NOW + 10;
        gate.note_retained(BROKER_A, &superior, NOW);
        assert_eq!(
            gate.decision(NOW),
            RoomDecision::Live,
            "dica superior curta não derruba a prova corrente"
        );
        assert_eq!(
            gate.decision(NOW + 11),
            RoomDecision::Live,
            "expirada a dica curta, a prova corrente ainda confirma"
        );
        assert_eq!(
            gate.decision(NOW + 1_001),
            RoomDecision::Waiting,
            "expirada a prova e a dica, volta a aguardar"
        );
    }

    // ---- Etapa 3 (1.1): admissão de transmissores — testes primeiro ----
    // Nenhum código de produção neste bloco. O seam mínimo esperado da
    // implementação (1.2; tipos pub(crate) em relay.rs, ao lado do
    // PresenceGate, sem API pública nova nem formato de fio imposto aqui)
    // é:
    //
    //   pub(crate) const MAX_TRANSMITTER_SLOTS: usize = 4;
    //   #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    //   pub(crate) enum TransmitterSource { Screen, Webcam }
    //   #[derive(Clone, Debug, PartialEq, Eq)]
    //   pub(crate) struct AdmissionRequest {
    //       pub identity: String, // identidade estável do transmissor na sessão
    //       pub attempt: String, // correlação da tentativa corrente
    //       pub source: TransmitterSource,
    //   }
    //   #[derive(Clone, Debug, PartialEq, Eq)]
    //   pub(crate) struct AdmissionGrant {
    //       pub identity: String,
    //       pub attempt: String, // tentativa que esta concessão confirma
    //       pub authority: String, // instância ativa do dono que concedeu
    //       pub revision: u64, // monotônica por identidade a cada concessão/renovação
    //       pub expires_at: u64, // prazo em segundos; válida enquanto now <= expires_at
    //   }
    //   #[derive(Clone, Debug, PartialEq, Eq)]
    //   pub(crate) enum AdmissionDecision { Waiting, Granted(AdmissionGrant), RoomFull }
    //   pub(crate) struct TransmitterArbiter { /* privado */ }
    //   impl TransmitterArbiter {
    //       pub(crate) fn new(authority: &str) -> Self;
    //       pub(crate) fn request(&mut self, broker: &str,
    //           req: &AdmissionRequest, now: u64) -> AdmissionDecision;
    //       pub(crate) fn release_source(&mut self, identity: &str,
    //           source: TransmitterSource, now: u64);
    //       pub(crate) fn renew(&mut self, grant: &AdmissionGrant,
    //           now: u64) -> Option<AdmissionGrant>;
    //       pub(crate) fn occupied(&self, now: u64) -> usize;
    //   }
    //   pub(crate) struct AdmissionGate { /* privado */ }
    //   impl AdmissionGate {
    //       pub(crate) fn new() -> Self;
    //       pub(crate) fn begin_attempt(&mut self, attempt: &str);
    //       pub(crate) fn note_grant(&mut self, broker: &str,
    //           grant: &AdmissionGrant, now: u64);
    //       pub(crate) fn note_room_full(&mut self, broker: &str,
    //           attempt: &str, now: u64);
    //       pub(crate) fn decision(&self, now: u64) -> AdmissionDecision;
    //   }
    //
    // Semântica que os casos abaixo fixam (política aprovada na proposta da
    // etapa 3): só a instância ativa do dono concede, no máximo quatro
    // concessões correntes, uma por identidade; tela e webcam da mesma
    // identidade dividem a vaga, que só libera com a última fonte ou com o
    // prazo vencido sem renovação. Pedido duplicado (mesma tentativa, outro
    // broker) devolve a mesma concessão; concessão atrasada de revisão
    // menor nunca regride a corrente. Presença de broker (inclusive
    // divergente entre brokers, via PresenceGate) apenas informa
    // disponibilidade: sem resposta correlata do dono o solicitante aguarda
    // (Waiting); só concessão correlata e corrente admite, e recusa
    // correlata responde RoomFull. O relógio é sempre o `now` injetado.

    fn admission_request(
        identity: &str,
        attempt: &str,
        source: TransmitterSource,
    ) -> AdmissionRequest {
        AdmissionRequest {
            identity: identity.into(),
            attempt: attempt.into(),
            source,
        }
    }

    fn admission_grant(
        identity: &str,
        attempt: &str,
        authority: &str,
        revision: u64,
        expires_at: u64,
    ) -> AdmissionGrant {
        AdmissionGrant {
            identity: identity.into(),
            attempt: attempt.into(),
            authority: authority.into(),
            revision,
            expires_at,
        }
    }

    fn expect_granted(decision: AdmissionDecision) -> AdmissionGrant {
        match decision {
            AdmissionDecision::Granted(grant) => grant,
            other => panic!("esperava concessão, obtido: {other:?}"),
        }
    }

    fn arbiter_with_three_grants(authority: &str) -> TransmitterArbiter {
        let mut arbiter = TransmitterArbiter::new(authority);
        for identity in ["transmissor-a", "transmissor-b", "transmissor-c"] {
            let attempt = format!("attempt-{identity}");
            let decision = arbiter.request(
                BROKER_A,
                &admission_request(identity, &attempt, TransmitterSource::Screen),
                NOW,
            );
            assert!(
                matches!(decision, AdmissionDecision::Granted(_)),
                "três primeiras identidades admitidas: {identity}"
            );
        }
        arbiter
    }

    #[test]
    fn four_distinct_identities_are_granted_fifth_is_room_full_and_competes_after_exit() {
        assert_eq!(MAX_TRANSMITTER_SLOTS, 4, "teto aprovado da sala");
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        for identity in [
            "transmissor-a",
            "transmissor-b",
            "transmissor-c",
            "transmissor-d",
        ] {
            let attempt = format!("attempt-{identity}");
            let grant = expect_granted(arbiter.request(
                BROKER_A,
                &admission_request(identity, &attempt, TransmitterSource::Screen),
                NOW,
            ));
            assert_eq!(grant.identity, identity);
            assert_eq!(grant.authority, "dono-epoch-100");
        }
        assert_eq!(arbiter.occupied(NOW), 4);
        let fifth = admission_request("transmissor-e", "attempt-e1", TransmitterSource::Screen);
        assert_eq!(
            arbiter.request(BROKER_B, &fifth, NOW),
            AdmissionDecision::RoomFull,
            "quinta identidade recebe sala cheia"
        );
        assert_eq!(arbiter.occupied(NOW), 4, "recusa não reserva vaga");
        arbiter.release_source("transmissor-b", TransmitterSource::Screen, NOW);
        assert_eq!(arbiter.occupied(NOW), 3, "saída libera a vaga");
        let retry = admission_request("transmissor-e", "attempt-e2", TransmitterSource::Screen);
        let grant_e = expect_granted(arbiter.request(BROKER_A, &retry, NOW));
        assert_eq!(grant_e.identity, "transmissor-e");
        assert_eq!(arbiter.occupied(NOW), 4);
        // Quem saiu e volta depois compete do zero: sem vaga, sala cheia.
        let back = admission_request("transmissor-b", "attempt-b2", TransmitterSource::Screen);
        assert_eq!(
            arbiter.request(BROKER_A, &back, NOW),
            AdmissionDecision::RoomFull
        );
    }

    #[test]
    fn screen_and_webcam_of_same_identity_share_one_slot_until_last_source_releases() {
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let screen_req =
            admission_request("transmissor-a", "attempt-a-tela", TransmitterSource::Screen);
        let grant_screen = expect_granted(arbiter.request(BROKER_A, &screen_req, NOW));
        assert_eq!(grant_screen.identity, "transmissor-a");
        let webcam_req = admission_request(
            "transmissor-a",
            "attempt-a-webcam",
            TransmitterSource::Webcam,
        );
        let grant_webcam = expect_granted(arbiter.request(BROKER_B, &webcam_req, NOW));
        assert_eq!(grant_webcam.identity, "transmissor-a");
        assert_eq!(
            arbiter.occupied(NOW),
            1,
            "tela e webcam da mesma identidade contam uma vaga"
        );
        for identity in ["transmissor-b", "transmissor-c", "transmissor-d"] {
            let attempt = format!("attempt-{identity}");
            expect_granted(arbiter.request(
                BROKER_A,
                &admission_request(identity, &attempt, TransmitterSource::Screen),
                NOW,
            ));
        }
        assert_eq!(arbiter.occupied(NOW), 4);
        let fifth = admission_request("transmissor-e", "attempt-e", TransmitterSource::Screen);
        assert_eq!(
            arbiter.request(BROKER_A, &fifth, NOW),
            AdmissionDecision::RoomFull,
            "com a identidade dividindo a vaga, a quinta fica de fora"
        );
        // Liberar só a tela não libera a vaga: a webcam segue transmitindo.
        arbiter.release_source("transmissor-a", TransmitterSource::Screen, NOW);
        assert_eq!(arbiter.occupied(NOW), 4, "webcam restante segura a vaga");
        assert!(
            arbiter.renew(&grant_webcam, NOW + 1).is_some(),
            "vaga da fonte restante continua renovável"
        );
        assert_eq!(
            arbiter.request(BROKER_A, &fifth, NOW + 1),
            AdmissionDecision::RoomFull
        );
        // Liberada a última fonte, a vaga abre para a quinta.
        arbiter.release_source("transmissor-a", TransmitterSource::Webcam, NOW + 1);
        assert_eq!(arbiter.occupied(NOW + 1), 3);
        let grant_e = expect_granted(arbiter.request(BROKER_A, &fifth, NOW + 1));
        assert_eq!(grant_e.identity, "transmissor-e");
    }

    #[test]
    fn duplicate_request_via_other_broker_returns_same_grant_and_late_duplicate_gets_no_slot() {
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let req = admission_request("transmissor-a", "attempt-a1", TransmitterSource::Screen);
        let grant = expect_granted(arbiter.request(BROKER_A, &req, NOW));
        // Duplicada entregue por outro broker: mesma concessão, uma vaga só.
        assert_eq!(
            arbiter.request(BROKER_B, &req, NOW),
            AdmissionDecision::Granted(grant.clone())
        );
        assert_eq!(arbiter.occupied(NOW), 1, "duplicação não ocupa duas vagas");
        // A sai; outros quatro ocupam a sala; a duplicada atrasada volta.
        arbiter.release_source("transmissor-a", TransmitterSource::Screen, NOW);
        for identity in [
            "transmissor-b",
            "transmissor-c",
            "transmissor-d",
            "transmissor-e",
        ] {
            let attempt = format!("attempt-{identity}");
            expect_granted(arbiter.request(
                BROKER_A,
                &admission_request(identity, &attempt, TransmitterSource::Screen),
                NOW,
            ));
        }
        assert_eq!(
            arbiter.request(BROKER_B, &req, NOW + 1),
            AdmissionDecision::RoomFull,
            "duplicada atrasada após a saída não retoma vaga em sala cheia"
        );
        assert_eq!(arbiter.occupied(NOW + 1), 4);
    }

    #[test]
    fn wire_duplicate_after_release_cannot_reoccupy_slot_until_new_attempt() {
        // Achado (3), ordem release -> duplicada: a mesma requisição
        // entregue por outro broker é refresh enquanto a concessão
        // vive; depois do release, a duplicada atrasada não reocupa
        // a vaga (tombstone attempt+source no caminho de fio), nem
        // com a sala cheia deixa de responder RoomFull como o legado
        // puro exige — só uma tentativa nova volta a admitir.
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let req1 = admission_request("transmissor-a", "attempt-a1", TransmitterSource::Screen);
        let grant1 = expect_granted(arbiter.request_wire(BROKER_A, &req1, NOW, 1));
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req1, NOW, 1),
            AdmissionDecision::Granted(grant1.clone()),
            "refresh da mesma requisição por outro broker devolve a mesma concessão"
        );
        assert_eq!(arbiter.occupied(NOW), 1);
        assert!(arbiter.release_source_grant(&grant1, TransmitterSource::Screen, NOW));
        assert_eq!(arbiter.occupied(NOW), 0);
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req1, NOW + 1, 1),
            AdmissionDecision::Waiting,
            "duplicada pós-release não reocupa a vaga no caminho de fio"
        );
        assert_eq!(arbiter.occupied(NOW + 1), 0);
        for identity in [
            "transmissor-b",
            "transmissor-c",
            "transmissor-d",
            "transmissor-e",
        ] {
            let attempt = format!("attempt-{identity}");
            expect_granted(arbiter.request_wire(
                BROKER_A,
                &admission_request(identity, &attempt, TransmitterSource::Screen),
                NOW + 1,
                1,
            ));
        }
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req1, NOW + 2, 1),
            AdmissionDecision::RoomFull,
            "sala cheia preserva o RoomFull do teste puro legado"
        );
        arbiter.release_source("transmissor-e", TransmitterSource::Screen, NOW + 2);
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req1, NOW + 2, 1),
            AdmissionDecision::Waiting,
            "fora da sala cheia o tombstone volta a bloquear a duplicada"
        );
        let req2 = admission_request("transmissor-a", "attempt-a2", TransmitterSource::Screen);
        let grant2 = expect_granted(arbiter.request_wire(BROKER_A, &req2, NOW + 2, 2));
        assert_eq!(grant2.attempt, "attempt-a2");
        assert!(grant2.revision > grant1.revision);
        assert_eq!(arbiter.occupied(NOW + 2), 4);
    }

    #[test]
    fn wire_delayed_old_attempt_cannot_overwrite_newer_attempt_or_its_renewal() {
        // Achado (3), ordem inversa sob a regra mais estrita: com A1
        // ativa, A2 (tentativa distinta) NÃO a sucede — nem com
        // janela maior, porque `window_seq` reinicia por processo e
        // janela entre tentativas não prova sucessão. A1 segue dona:
        // refresh idempotente, renovação com revisão nova. Só o
        // release correlato de A1 abre a vaga para A2; a partir daí a
        // requisição atrasada de A1 não sobrescreve A2, o refresh de
        // A2 devolve a concessão corrente e a renovação de A2 recebe
        // a concessão de A2 — nunca a de A1.
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let req1 = admission_request("transmissor-a", "attempt-a1", TransmitterSource::Screen);
        let grant1 = expect_granted(arbiter.request_wire(BROKER_A, &req1, NOW, 1));
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req1, NOW, 1),
            AdmissionDecision::Granted(grant1.clone()),
            "refresh prévio da mesma requisição é idempotente"
        );
        let req2 = admission_request("transmissor-a", "attempt-a2", TransmitterSource::Screen);
        assert_eq!(
            arbiter.request_wire(BROKER_A, &req2, NOW, 2),
            AdmissionDecision::Waiting,
            "tentativa distinta aguarda a ativa, mesmo com janela maior"
        );
        assert_eq!(
            arbiter.request_wire(BROKER_A, &req2, NOW, 99),
            AdmissionDecision::Waiting,
            "janela muito maior também não prova sucessão entre tentativas"
        );
        assert_eq!(arbiter.occupied(NOW), 1);
        // A1 continua dona: renovação concede revisão nova de A1 e o
        // refresh da mesma tentativa devolve a concessão corrente.
        let renewed1 = arbiter
            .renew(&grant1, NOW + 1)
            .expect("renovação de A1 concede enquanto aguarda A2");
        assert_eq!(renewed1.attempt, "attempt-a1");
        assert_eq!(renewed1.authority, "dono-epoch-100");
        assert!(renewed1.revision > grant1.revision);
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req1, NOW + 1, 1),
            AdmissionDecision::Granted(renewed1.clone()),
            "refresh de A1 devolve a concessão corrente de A1"
        );
        assert_eq!(
            arbiter.request_wire(BROKER_A, &req2, NOW + 1, 99),
            AdmissionDecision::Waiting,
            "A2 continua aguardando com A1 ativa e renovada"
        );
        // Release correlato abre a vaga; A2 é admitida com revisão
        // fresca e volta a ser a dona.
        assert!(arbiter.release_source_grant(&renewed1, TransmitterSource::Screen, NOW + 1));
        assert_eq!(arbiter.occupied(NOW + 1), 0);
        let grant2 = expect_granted(arbiter.request_wire(BROKER_A, &req2, NOW + 2, 2));
        assert_eq!(grant2.attempt, "attempt-a2");
        assert!(grant2.revision > renewed1.revision);
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req1, NOW + 2, 1),
            AdmissionDecision::Waiting,
            "tentativa antiga atrasada não sobrescreve A2"
        );
        assert_eq!(arbiter.occupied(NOW + 2), 1);
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req2, NOW + 2, 2),
            AdmissionDecision::Granted(grant2.clone()),
            "refresh da mesma requisição de A2 devolve a concessão corrente"
        );
        let renewed = arbiter
            .renew(&grant2, NOW + 2)
            .expect("renovação de A2 concede");
        assert_eq!(renewed.attempt, "attempt-a2");
        assert_eq!(renewed.authority, "dono-epoch-100");
        assert!(renewed.revision > grant2.revision);
        assert_eq!(
            arbiter.renew(&grant1, NOW + 2),
            None,
            "renovação da tentativa antiga não recebe a concessão nova"
        );
        assert_eq!(
            arbiter.request_wire(BROKER_A, &req2, NOW + 2, 1),
            AdmissionDecision::Waiting,
            "janela reordenada abaixo da aceita para a mesma tentativa não refresca"
        );
        assert_eq!(arbiter.occupied(NOW + 2), 1);
    }

    #[test]
    fn wire_unseen_old_attempt_delivered_late_cannot_supplant_active_attempt() {
        // Entrega fora de ordem (brief atualizado): A2 confirmada via
        // broker A; o broker B entrega A1 pela PRIMEIRA vez depois —
        // tentativa nunca vista no árbitro, janela menor que a da
        // ativa. A1 não substitui a concessão de A2, não bloqueia sua
        // renovação nem toma a vaga; as duas fontes da MESMA tentativa
        // seguem uma vaga só, e após o release correlato a vaga abre.
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let req_a2_screen =
            admission_request("transmissor-a", "attempt-a2", TransmitterSource::Screen);
        let grant2 = expect_granted(arbiter.request_wire(BROKER_A, &req_a2_screen, NOW, 2));
        assert_eq!(grant2.attempt, "attempt-a2");

        let req_a1 = admission_request("transmissor-a", "attempt-a1", TransmitterSource::Screen);
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req_a1, NOW, 1),
            AdmissionDecision::Waiting,
            "A1 atrasada nunca vista não substitui A2"
        );
        assert_eq!(arbiter.occupied(NOW), 1);

        // Renovação de A2 continua intacta depois da entrega atrasada.
        let renewed = arbiter
            .renew(&grant2, NOW + 1)
            .expect("renovação de A2 concede");
        assert_eq!(renewed.attempt, "attempt-a2");
        assert!(renewed.revision > grant2.revision);
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req_a2_screen, NOW + 1, 2),
            AdmissionDecision::Granted(renewed.clone()),
            "refresh de A2 devolve a concessão corrente"
        );

        // Segunda fonte da mesma tentativa: mesma vaga, sem nova vaga.
        let req_a2_webcam =
            admission_request("transmissor-a", "attempt-a2", TransmitterSource::Webcam);
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req_a2_webcam, NOW + 1, 3),
            AdmissionDecision::Granted(renewed.clone())
        );
        assert_eq!(
            arbiter.occupied(NOW + 1),
            1,
            "screen+webcam de A2: uma vaga"
        );
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req_a1, NOW + 1, 1),
            AdmissionDecision::Waiting,
            "A1 continua sem efeito com A2 ativa"
        );

        // Release correlato das duas fontes libera; tentativa nova
        // volta a ser admitida na vaga.
        assert!(arbiter.release_source_grant(&renewed, TransmitterSource::Webcam, NOW + 1));
        assert!(arbiter.release_source_grant(&renewed, TransmitterSource::Screen, NOW + 1));
        assert_eq!(arbiter.occupied(NOW + 1), 0);
        let later = expect_granted(arbiter.request_wire(BROKER_A, &req_a1, NOW + 2, 4));
        assert_eq!(later.attempt, "attempt-a1");
        assert_eq!(arbiter.occupied(NOW + 2), 1);
    }

    #[test]
    fn wire_restarted_client_sequence_waits_for_expiry_then_recovers() {
        // A sequência de janelas reinicia no novo processo: tentativa
        // nova com janela 1 diante da ativa (janela 50 do processo
        // anterior) NÃO prova sucessão — espera sem perturbar a
        // ativa — e só é admitida depois que a anterior expira.
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let req_old =
            admission_request("transmissor-a", "attempt-antiga", TransmitterSource::Screen);
        let grant_old = expect_granted(arbiter.request_wire(BROKER_A, &req_old, NOW, 50));
        let req_new = admission_request(
            "transmissor-a",
            "attempt-reiniciada",
            TransmitterSource::Screen,
        );
        assert_eq!(
            arbiter.request_wire(BROKER_A, &req_new, NOW, 1),
            AdmissionDecision::Waiting,
            "janela reiniciada não prova sucessão sobre a ativa"
        );
        let renewed = arbiter
            .renew(&grant_old, NOW + 1)
            .expect("ativa renova sem ser perturbada");
        assert_eq!(renewed.attempt, "attempt-antiga");
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req_new, NOW + 1, 1),
            AdmissionDecision::Waiting,
        );
        // Renovação em NOW+1 expira em NOW+91; depois disso a vaga
        // abre e a tentativa reiniciada é admitida (recuperação).
        let grant_new = expect_granted(arbiter.request_wire(BROKER_A, &req_new, NOW + 92, 1));
        assert_eq!(grant_new.attempt, "attempt-reiniciada");
        assert_eq!(arbiter.occupied(NOW + 92), 1);
    }

    #[test]
    fn wire_expired_attempt_stays_blocked_until_margin_after_successor_release() {
        // Achado R2 (1): A1 pedida em t=1000 expira em 1090. Sem
        // release, a expiração precisa deixar a tentativa bloqueada
        // no caminho de fio até expiry + margem (120s) — janela em
        // que a duplicada assinada ainda pode chegar por outro
        // broker. A2 assume depois da expiração e libera; a
        // duplicada tardia de A1 não reocupa vaga zumbi, e depois
        // do horizonte o registro stale cai (histórico limitado).
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let req_a1 = admission_request("transmissor-a", "attempt-a1", TransmitterSource::Screen);
        let grant1 = expect_granted(arbiter.request_wire(BROKER_A, &req_a1, NOW, 1));
        assert_eq!(grant1.expires_at, NOW + 90, "expiração em t=1090");
        // Depois da expiração a vaga abre para a tentativa nova.
        let req_a2 = admission_request("transmissor-a", "attempt-a2", TransmitterSource::Screen);
        let grant2 = expect_granted(arbiter.request_wire(BROKER_A, &req_a2, NOW + 91, 1));
        assert_eq!(grant2.attempt, "attempt-a2");
        assert_eq!(arbiter.occupied(NOW + 91), 1);
        assert!(arbiter.release_source_grant(&grant2, TransmitterSource::Screen, NOW + 92));
        assert_eq!(arbiter.occupied(NOW + 92), 0);
        // Entrega tardia da duplicada de A1 (mesma janela assinada)
        // dentro da margem pós-expiração: bloqueada, sem vaga zumbi.
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req_a1, NOW + 150, 1),
            AdmissionDecision::Waiting,
            "duplicada de tentativa expirada não reocupa após A2 liberar"
        );
        assert_eq!(arbiter.occupied(NOW + 150), 0, "nenhuma vaga zumbi");
        assert_eq!(
            arbiter.request_wire(BROKER_B, &req_a1, NOW + 210, 1),
            AdmissionDecision::Waiting,
            "no limite expiry+120 a tentativa expirada ainda está bloqueada"
        );
        assert_eq!(arbiter.occupied(NOW + 210), 0);
        // Além do horizonte o histórico de tentativas expira com a
        // janela (sem crescimento sem limite): uma requisição nova
        // de A1, com janela fresca de um burst novo, volta a ser
        // arbitrada normalmente. (A duplicada antiga, com ts de
        // t=1000, o frescor de envelope do publisher já rejeita
        // muito antes deste ponto; aqui o árbitro é puro.)
        let later = expect_granted(arbiter.request_wire(BROKER_A, &req_a1, NOW + 211, 7));
        assert_eq!(later.attempt, "attempt-a1");
        assert_eq!(arbiter.occupied(NOW + 211), 1);
    }

    #[test]
    fn admission_gate_ignores_stale_attempt_and_lower_revision_grants() {
        let mut gate = AdmissionGate::new();
        gate.begin_attempt("attempt-1");
        let stale_attempt = admission_grant("transmissor-a", "attempt-0", "dono-1", 1, NOW + 100);
        gate.note_grant(BROKER_A, &stale_attempt, NOW);
        assert_eq!(
            gate.decision(NOW),
            AdmissionDecision::Waiting,
            "concessão de outra tentativa não admite"
        );
        let current = admission_grant("transmissor-a", "attempt-1", "dono-1", 2, NOW + 100);
        gate.note_grant(BROKER_B, &current, NOW);
        assert_eq!(
            gate.decision(NOW),
            AdmissionDecision::Granted(current.clone())
        );
        // Reordenação: revisão menor atrasada não regride a concessão corrente.
        let delayed = admission_grant("transmissor-a", "attempt-1", "dono-1", 1, NOW + 50);
        gate.note_grant(BROKER_A, &delayed, NOW + 1);
        assert_eq!(
            gate.decision(NOW + 1),
            AdmissionDecision::Granted(current.clone()),
            "atrasada de revisão menor não derruba nem encolhe a corrente"
        );
        // Duplicada da corrente por outro broker: mesma concessão.
        gate.note_grant(BROKER_A, &current, NOW + 2);
        assert_eq!(
            gate.decision(NOW + 2),
            AdmissionDecision::Granted(current.clone())
        );
        // Nova tentativa limpa a anterior; concessão velha não vaza para ela.
        gate.begin_attempt("attempt-2");
        assert_eq!(gate.decision(NOW + 2), AdmissionDecision::Waiting);
        gate.note_grant(BROKER_B, &current, NOW + 2);
        assert_eq!(
            gate.decision(NOW + 2),
            AdmissionDecision::Waiting,
            "tentativa anterior não vaza para a nova"
        );
    }

    #[test]
    fn concurrent_requests_for_last_slot_grant_exactly_one_under_either_arrival_order() {
        // Entrega concorrente: o árbitro único serializa os dois pedidos;
        // qualquer ordem de chegada deixa exatamente uma concessão na
        // quarta vaga, nunca duas.
        let req_e = admission_request("transmissor-e", "attempt-e", TransmitterSource::Screen);
        let req_f = admission_request("transmissor-f", "attempt-f", TransmitterSource::Screen);
        let mut first = arbiter_with_three_grants("dono-epoch-100");
        let grant_e = expect_granted(first.request(BROKER_A, &req_e, NOW));
        assert_eq!(grant_e.identity, "transmissor-e");
        assert_eq!(
            first.request(BROKER_B, &req_f, NOW),
            AdmissionDecision::RoomFull
        );
        assert_eq!(first.occupied(NOW), 4);
        let mut second = arbiter_with_three_grants("dono-epoch-100");
        let grant_f = expect_granted(second.request(BROKER_B, &req_f, NOW));
        assert_eq!(grant_f.identity, "transmissor-f");
        assert_eq!(
            second.request(BROKER_A, &req_e, NOW),
            AdmissionDecision::RoomFull
        );
        assert_eq!(second.occupied(NOW), 4);
    }

    #[test]
    fn divergent_broker_presence_never_grants_without_correlated_owner_response() {
        // Presença divergente entre brokers: A vê o dono ao vivo (retido),
        // B o vê apenas online. Isso só orienta a tentativa no
        // PresenceGate (Attempt); sem a resposta do dono, a admissão do
        // solicitante permanece Waiting.
        let mut arbiter = arbiter_with_three_grants("dono-epoch-100");
        let mut presence = PresenceGate::new();
        presence.begin_attempt("attempt-e");
        presence.note_retained(
            BROKER_A,
            &presence_notice("dono-epoch-100", 1, 1, PresenceKind::Live),
            NOW,
        );
        presence.note_retained(
            BROKER_B,
            &presence_notice("dono-epoch-100", 1, 1, PresenceKind::Online),
            NOW,
        );
        assert_eq!(presence.decision(NOW), RoomDecision::Attempt);
        let mut gate = AdmissionGate::new();
        gate.begin_attempt("attempt-e");
        assert_eq!(
            gate.decision(NOW),
            AdmissionDecision::Waiting,
            "divergência de presença não concede vaga"
        );
        // Partição parcial: B perde sua pista; a de A continua só como dica.
        presence.note_lwt(BROKER_B, "dono-epoch-100", 1, 1, NOW);
        assert_eq!(presence.decision(NOW), RoomDecision::Attempt);
        assert_eq!(gate.decision(NOW), AdmissionDecision::Waiting);
        // O dono responde correlato por B: a concessão admite apesar da
        // divergência, e ocupa exatamente a quarta vaga.
        let req_e = admission_request("transmissor-e", "attempt-e", TransmitterSource::Screen);
        let grant = expect_granted(arbiter.request(BROKER_B, &req_e, NOW));
        gate.note_grant(BROKER_B, &grant, NOW);
        assert_eq!(
            gate.decision(NOW),
            AdmissionDecision::Granted(grant),
            "resposta correlata do dono admite, dica de broker não"
        );
        assert_eq!(arbiter.occupied(NOW), 4);
    }

    #[test]
    fn without_owner_response_admission_waits_until_correlated_room_full() {
        // F está particionado do dono: A entrega presença retida ao vivo,
        // B entrega LWT; nenhuma resposta correlata chega ao gate de F.
        let mut arbiter = arbiter_with_three_grants("dono-epoch-100");
        let req_e = admission_request("transmissor-e", "attempt-e", TransmitterSource::Screen);
        expect_granted(arbiter.request(BROKER_A, &req_e, NOW));
        let mut presence = PresenceGate::new();
        presence.begin_attempt("attempt-f");
        presence.note_retained(
            BROKER_A,
            &presence_notice("dono-epoch-100", 1, 1, PresenceKind::Live),
            NOW,
        );
        presence.note_lwt(BROKER_B, "dono-epoch-100", 1, 1, NOW);
        assert_eq!(
            presence.decision(NOW),
            RoomDecision::Attempt,
            "pista retida de A só orienta a tentativa"
        );
        let mut gate = AdmissionGate::new();
        gate.begin_attempt("attempt-f");
        assert_eq!(
            gate.decision(NOW),
            AdmissionDecision::Waiting,
            "particionado, sem resposta do dono: aguarda"
        );
        // Recusa sem correlação não decide; a correlata expõe sala cheia.
        gate.note_room_full(BROKER_B, "attempt-e", NOW);
        assert_eq!(
            gate.decision(NOW),
            AdmissionDecision::Waiting,
            "sala cheia sem correlação não decide"
        );
        let req_f = admission_request("transmissor-f", "attempt-f", TransmitterSource::Screen);
        assert_eq!(
            arbiter.request(BROKER_B, &req_f, NOW),
            AdmissionDecision::RoomFull
        );
        gate.note_room_full(BROKER_B, "attempt-f", NOW);
        assert_eq!(gate.decision(NOW), AdmissionDecision::RoomFull);
        assert_eq!(
            gate.decision(NOW + 5),
            AdmissionDecision::RoomFull,
            "recusa correlata persiste até nova tentativa"
        );
    }

    #[test]
    fn renewal_extends_grant_and_unrenewed_expiry_frees_the_slot() {
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let req_a = admission_request("transmissor-a", "attempt-a", TransmitterSource::Screen);
        let grant = expect_granted(arbiter.request(BROKER_A, &req_a, NOW));
        let expires = grant.expires_at;
        // Renovação no limite ainda é válida (now <= expires_at, como no
        // gate de presença) e estende o prazo com revisão maior.
        let renewed = arbiter
            .renew(&grant, expires)
            .expect("renovar no limite da validade concede");
        assert_eq!(renewed.identity, grant.identity);
        assert_eq!(renewed.authority, grant.authority);
        assert_eq!(renewed.attempt, grant.attempt);
        assert!(
            renewed.revision > grant.revision,
            "renovação avança a revisão"
        );
        assert!(renewed.expires_at > expires, "renovação estende o prazo");
        assert_eq!(
            arbiter.occupied(expires + 1),
            1,
            "renovada, a vaga sobrevive ao prazo original"
        );
        // Renovação duplicada/atrasada da concessão antiga não regride.
        assert_eq!(arbiter.renew(&grant, expires + 1), Some(renewed.clone()));
        // Sem renovação: vencido o prazo, a concessão se perde, a vaga
        // libera e só um pedido novo volta a admitir.
        let mut expiring = TransmitterArbiter::new("dono-epoch-100");
        let req_b = admission_request("transmissor-b", "attempt-b", TransmitterSource::Screen);
        let stale = expect_granted(expiring.request(BROKER_A, &req_b, NOW));
        assert_eq!(expiring.occupied(stale.expires_at), 1);
        assert_eq!(
            expiring.renew(&stale, stale.expires_at + 1),
            None,
            "concessão perdida não renova"
        );
        assert_eq!(
            expiring.occupied(stale.expires_at + 1),
            0,
            "prazo vencido libera a vaga"
        );
        let req_c = admission_request("transmissor-c", "attempt-c", TransmitterSource::Screen);
        let reclaimed = expect_granted(expiring.request(BROKER_B, &req_c, stale.expires_at + 1));
        assert_eq!(reclaimed.identity, "transmissor-c");
        // No solicitante, a concessão vencida volta a aguardar.
        let mut gate = AdmissionGate::new();
        gate.begin_attempt("attempt-b");
        gate.note_grant(BROKER_A, &stale, NOW);
        assert_eq!(
            gate.decision(stale.expires_at),
            AdmissionDecision::Granted(stale.clone())
        );
        assert_eq!(
            gate.decision(stale.expires_at + 1),
            AdmissionDecision::Waiting,
            "concessão vencida não admite mais"
        );
    }

    #[test]
    fn restarted_owner_authority_rejects_old_grants_and_rearbitrates_from_zero() {
        let mut before = TransmitterArbiter::new("dono-epoch-100");
        let req_a = admission_request("transmissor-a", "attempt-a", TransmitterSource::Screen);
        let old = expect_granted(before.request(BROKER_A, &req_a, NOW));
        assert_eq!(old.authority, "dono-epoch-100");
        // Dono reinicia: nova instância ativa, sem herdar concessões.
        let mut after = TransmitterArbiter::new("dono-epoch-200");
        assert_eq!(after.occupied(NOW), 0);
        assert_eq!(
            after.renew(&old, NOW),
            None,
            "concessão da autoridade anterior não renova na autoridade nova"
        );
        let req_a2 = admission_request("transmissor-a", "attempt-a2", TransmitterSource::Screen);
        let fresh = expect_granted(after.request(BROKER_A, &req_a2, NOW));
        assert_eq!(fresh.authority, "dono-epoch-200");
        assert_eq!(after.occupied(NOW), 1);
        // O árbitro anterior segue isolado, com a concessão dele renovável.
        assert!(before.renew(&old, NOW).is_some());
        assert_eq!(before.occupied(NOW), 1);
    }

    // ---- Etapa 3 (1.2): assinatura, autoridade persistida e integração ----

    #[test]
    fn renew_requires_own_authority_and_current_attempt_before_lower_revision() {
        // Achado (5): a autoridade própria e a tentativa corrente são
        // exigidas antes de qualquer tratamento de revisão anterior.
        // Um seed da época anterior casa autoridade só com a
        // concessão antiga apresentada — nunca com a do árbitro novo.
        let mut seeded_arbiter = TransmitterArbiter::with_ttl("dono-epoch-2", 90);
        let old = admission_grant("transmissor-a", "attempt-a1", "dono-epoch-1", 5, NOW + 90);
        seeded_arbiter.seed(
            &[AdmissionGrantRecord {
                grant: old.clone(),
                sources: vec![TransmitterSource::Screen],
            }],
            NOW,
        );
        assert_eq!(seeded_arbiter.occupied(NOW), 1, "seed segura a vaga");
        assert_eq!(seeded_arbiter.occupied(NOW + 90), 1, "vaga vale no limite");
        assert_eq!(
            seeded_arbiter.renew(&old, NOW),
            None,
            "seed de época anterior nunca renova na autoridade nova"
        );
        assert_eq!(
            seeded_arbiter.renew(&old, NOW + 90),
            None,
            "nem na janela de fronteira (now == expires_at)"
        );
        assert_eq!(seeded_arbiter.renew(&old, NOW + 91), None);
        assert_eq!(seeded_arbiter.occupied(NOW + 91), 0);
        let forged_new =
            admission_grant("transmissor-a", "attempt-a1", "dono-epoch-2", 1, NOW + 90);
        assert_eq!(
            seeded_arbiter.renew(&forged_new, NOW),
            None,
            "concessão da autoridade nova não renova placeholder semeado"
        );
        // Tentativa divergente com revisão menor: devolução proibida.
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let grant1 = expect_granted(arbiter.request(
            BROKER_A,
            &admission_request("transmissor-a", "attempt-a1", TransmitterSource::Screen),
            NOW,
        ));
        let grant2 = expect_granted(arbiter.request(
            BROKER_A,
            &admission_request("transmissor-a", "attempt-a2", TransmitterSource::Screen),
            NOW,
        ));
        assert_eq!(
            arbiter.renew(&grant1, NOW),
            None,
            "renovação de A1 não recebe (nem como duplicada) a concessão de A2"
        );
        let renewed = arbiter.renew(&grant2, NOW).expect("A2 renova");
        assert_eq!(
            arbiter.renew(&grant2, NOW),
            Some(renewed.clone()),
            "duplicada atrasada da MESMA tentativa devolve a corrente"
        );
        // Fronteira: no limite exato renova; um segundo depois, não.
        let boundary = arbiter
            .renew(&renewed, renewed.expires_at)
            .expect("renovar em now == expires_at concede");
        assert!(boundary.expires_at > renewed.expires_at);
        assert_eq!(arbiter.renew(&boundary, boundary.expires_at + 1), None);
    }

    #[test]
    fn restarted_owner_quarantine_floor_is_computed_before_now_filter() {
        // Achado (2) + R2 (2): com o relógio local já em t=1095,
        // concessões até t=1090 não podem ser filtradas antes da
        // margem — e, vencidas na parede no restart, também não
        // provam titulares mortos (salto/suspensão com relógio de
        // vida bom): o piso é o restart + TTL + margem = 1305,
        // nunca só 1090 + 120 = 1210.
        let seeded = vec![AdmissionGrantRecord {
            grant: admission_grant("identidade-x", "tent-x", "dono-epoch-antigo", 1, 1090),
            sources: vec![TransmitterSource::Screen],
        }];
        let cfg = OwnerAdmissionConfig {
            signer: Some(new_signing_key()),
            seeded,
            blocked_until: 0,
            persist: None,
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        let authority =
            OwnerAdmission::new("sala-quarentena-1095", "dono-epoch-novo".into(), cfg, 1095);
        assert_eq!(authority.blocked_until(), 1305);
        assert!(authority.quarantined(1095));
        assert!(authority.quarantined(1209));
        assert!(authority.quarantined(1210));
        assert!(authority.quarantined(1304));
        assert!(!authority.quarantined(1305));
        assert_eq!(
            authority.admit_self("captura", TransmitterSource::Screen, 1095),
            AdmissionDecision::Waiting,
            "emissão segue suspensa na quarentena estendida"
        );
        assert_eq!(
            authority.admit_self("captura", TransmitterSource::Screen, 1210),
            AdmissionDecision::Waiting,
            "nem no piso antigo expiry+margem a emissão reabre"
        );
        assert!(matches!(
            authority.admit_self("captura", TransmitterSource::Screen, 1305),
            AdmissionDecision::Granted(_)
        ));
    }

    #[test]
    fn crashed_owner_takes_its_own_slot_back_without_waiting() {
        // O app do dono caiu transmitindo: a vaga dele no snapshot só pode
        // ser dele mesmo, então ele volta na hora e a renovação funciona. As
        // vagas dos outros continuam de quarentena, inclusive no snapshot
        // regravado durante ela (uma segunda queda ainda as respeita).
        let owner = new_signing_key();
        let owner_pub = pubkey_hex(&owner);
        let record = |identity: &str, attempt: &str| AdmissionGrantRecord {
            grant: admission_grant(identity, attempt, "dono-epoch-antigo", 7, NOW + 50),
            sources: vec![TransmitterSource::Screen],
        };
        let own = record(&owner_pub, "dono-captura");
        let friend = record("identidade-amigo", "tent-amigo");
        let store: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let start = |seeded: Vec<AdmissionGrantRecord>, blocked_until: u64, now: u64| {
            let cfg = OwnerAdmissionConfig {
                signer: Some(owner.clone()),
                seeded,
                blocked_until,
                persist: Some(snapshot_persist(store.clone())),
                ttl_secs: 90,
                clock_margin_secs: 120,
            };
            OwnerAdmission::new(room_id_for_quarantine(), "dono-epoch-novo".into(), cfg, now)
        };
        let guest = admission_request("identidade-nova", "tent-nova", TransmitterSource::Screen);
        // Sozinho na sala, com a concessão antiga ainda no prazo ou já vencida.
        for now in [NOW, NOW + 500] {
            let alone = start(vec![own.clone()], 0, now);
            assert!(
                !alone.quarantined(now),
                "sem vaga de terceiros não há o que esperar"
            );
            assert!(matches!(
                alone.admit_self("dono-captura", TransmitterSource::Screen, now),
                AdmissionDecision::Granted(_)
            ));
        }
        // Com um amigo transmitindo: o dono volta, ninguém novo entra.
        let shared = start(vec![own.clone(), friend.clone()], 0, NOW);
        let AdmissionDecision::Granted(grant) =
            shared.admit_self("dono-captura", TransmitterSource::Screen, NOW)
        else {
            panic!("o dono retoma a própria vaga");
        };
        assert_eq!(grant.authority, "dono-epoch-novo");
        assert!(grant.revision > own.grant.revision);
        assert!(matches!(
            shared.renew(&grant, NOW + 60),
            AdmissionOutcome::Decision(AdmissionDecision::Granted(_))
        ));
        assert!(matches!(
            shared.request(BROKER_A, &guest, NOW + 60),
            AdmissionOutcome::Pending
        ));
        assert!(
            store.lock().unwrap().contains(&friend),
            "a vaga do amigo segue registrada mesmo vencida na parede"
        );
        // Snapshot sem prova (piso explícito): nem o dono passa.
        assert_eq!(
            start(vec![own], u64::MAX, NOW).admit_self(
                "dono-captura",
                TransmitterSource::Screen,
                NOW
            ),
            AdmissionDecision::Waiting
        );
    }

    #[test]
    fn restarted_owner_after_wall_jump_quarantines_from_restart_instant() {
        // Achado R2 (2): relógio de vida bom emite quatro grants
        // (expiry de vida t=1090) e a parede salta +300s; o dono
        // reinicia 5s depois (parede t=1305). Os expires_at
        // persistidos estão atrás da parede, mas os titulares
        // seguem vivos no prazo monotônico — nenhum grant novo
        // pode coexistir com eles: piso = restart + TTL + margem.
        // O mesmo vale com o salto DEPOIS da última emissão
        // (renovação em t=1055, expiry 1145; salto e restart em
        // t=1365): o piso nasce do instante do restart, não da
        // última emissão conhecida.
        let seeded4 = |expires_at: u64| {
            (0..4)
                .map(|i| AdmissionGrantRecord {
                    grant: admission_grant(
                        &format!("identidade-{i}"),
                        &format!("tent-{i}"),
                        "dono-epoch-antigo",
                        1,
                        expires_at,
                    ),
                    sources: vec![TransmitterSource::Screen],
                })
                .collect::<Vec<_>>()
        };
        let cfg = |seeded: Vec<AdmissionGrantRecord>| OwnerAdmissionConfig {
            signer: Some(new_signing_key()),
            seeded,
            blocked_until: 0,
            persist: None,
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        // Salto +300s seguido dos quatro grants, restart 5s depois.
        let restart = NOW + 305;
        let authority = OwnerAdmission::new(
            "sala-salto-parede",
            "dono-epoch-novo".into(),
            cfg(seeded4(NOW + 90)),
            restart,
        );
        assert_eq!(
            authority.blocked_until(),
            restart + 210,
            "piso do restart: TTL máximo + margem, mesmo com expiry na parede vencido"
        );
        for i in 0..4 {
            let req = admission_request(
                &format!("identidade-nova-{i}"),
                "tent-nova",
                TransmitterSource::Screen,
            );
            assert!(
                matches!(
                    authority.request(BROKER_A, &req, restart + 209),
                    AdmissionOutcome::Pending
                ),
                "nenhum dos quatro grants antigos coexiste com novo antes do piso"
            );
        }
        assert_eq!(
            authority.admit_self("captura", TransmitterSource::Screen, restart + 209),
            AdmissionDecision::Waiting,
        );
        // Só no piso o epoch novo arbitra — titular monotônico já
        // demonstrou morte por TTL+margem a partir do restart.
        assert!(matches!(
            authority.admit_self("captura", TransmitterSource::Screen, restart + 210),
            AdmissionDecision::Granted(_)
        ));
        // Salto depois da última emissão (expiry de vida 1145).
        let restart2 = NOW + 365;
        let authority2 = OwnerAdmission::new(
            "sala-salto-tardio",
            "dono-epoch-novo".into(),
            cfg(seeded4(NOW + 145)),
            restart2,
        );
        assert_eq!(authority2.blocked_until(), restart2 + 210);
        let req = admission_request("identidade-nova", "tent-nova", TransmitterSource::Screen);
        assert!(matches!(
            authority2.request(BROKER_A, &req, restart2),
            AdmissionOutcome::Pending
        ));
        assert!(matches!(
            authority2.request(BROKER_A, &req, restart2 + 210),
            AdmissionOutcome::Decision(AdmissionDecision::Granted(_))
        ));
    }

    #[test]
    fn signed_grant_binds_room_epoch_attempt_identity_revision_and_deadline() {
        let owner = new_signing_key();
        let owner_pub = pubkey_hex(&owner);
        let transmitter = new_signing_key();
        let transmitter_pub = pubkey_hex(&transmitter);
        let room = "sala-assinatura";
        let grant = admission_grant(&transmitter_pub, "tent-1", "dono-epoch-1", 3, NOW + 90);
        let signature = sign_grant(&owner, room, &grant);
        assert!(verify_grant_signature(&owner_pub, room, &grant, &signature));
        // Qualquer campo adulterado quebra a verificação: reter, duplicar ou
        // reordenar uma mensagem não estende nem transfere a concessão.
        let mut tampered = grant.clone();
        tampered.identity = pubkey_hex(&new_signing_key());
        assert!(!verify_grant_signature(
            &owner_pub, room, &tampered, &signature
        ));
        let mut tampered = grant.clone();
        tampered.attempt = "tent-2".into();
        assert!(!verify_grant_signature(
            &owner_pub, room, &tampered, &signature
        ));
        let mut tampered = grant.clone();
        tampered.authority = "dono-epoch-2".into();
        assert!(!verify_grant_signature(
            &owner_pub, room, &tampered, &signature
        ));
        let mut tampered = grant.clone();
        tampered.revision += 1;
        assert!(!verify_grant_signature(
            &owner_pub, room, &tampered, &signature
        ));
        let mut tampered = grant.clone();
        tampered.expires_at += 90;
        assert!(!verify_grant_signature(
            &owner_pub, room, &tampered, &signature
        ));
        assert!(!verify_grant_signature(
            &owner_pub,
            "outra-sala",
            &grant,
            &signature
        ));
        // Participante não forja concessão do dono nem captura a alheia.
        let forged = sign_grant(&transmitter, room, &grant);
        assert!(!verify_grant_signature(&owner_pub, room, &grant, &forged));
        // Sala cheia autenticada vincula sala/autoridade/tentativa/identidade.
        let full = sign_room_full(&owner, room, "dono-epoch-1", "tent-1", &transmitter_pub);
        assert!(verify_room_full_signature(
            &owner_pub,
            room,
            "dono-epoch-1",
            "tent-1",
            &transmitter_pub,
            &full
        ));
        assert!(!verify_room_full_signature(
            &owner_pub,
            room,
            "dono-epoch-1",
            "tent-2",
            &transmitter_pub,
            &full
        ));
        assert!(!verify_room_full_signature(
            &owner_pub,
            room,
            "dono-epoch-1",
            "tent-1",
            &transmitter_pub,
            &signature
        ));
        // Pedido só vale assinado pela chave da própria identidade.
        let req = admission_request(&transmitter_pub, "tent-1", TransmitterSource::Screen);
        let request_sig = sign_hex(&transmitter, &request_signing_message(room, &req, NOW));
        assert!(verify_hex(
            &transmitter_pub,
            &request_signing_message(room, &req, NOW),
            &request_sig
        ));
        let mut swapped = req.clone();
        swapped.source = TransmitterSource::Webcam;
        assert!(!verify_hex(
            &transmitter_pub,
            &request_signing_message(room, &swapped, NOW),
            &request_sig
        ));
        let foreign_sig = sign_hex(&owner, &request_signing_message(room, &req, NOW));
        assert!(!verify_hex(
            &transmitter_pub,
            &request_signing_message(room, &req, NOW),
            &foreign_sig
        ));
        // Chave em hex: ida e volta, e lixo não vira chave.
        let hex_key = signing_key_from_hex(&signing_key_hex(&transmitter)).expect("hex válido");
        assert_eq!(pubkey_hex(&hex_key), transmitter_pub);
        assert!(signing_key_from_hex("lixo").is_none());
        assert!(signing_key_from_hex("abcd").is_none());
        // Convite: o legado segue só para assistir; o assinado carrega k=.
        let room_obj = Room {
            id: room.into(),
            token: "token-sala".into(),
        };
        let cfg = RelayConfig {
            brokers: Vec::new(),
        };
        let legacy = cfg.link(&room_obj);
        assert!(
            parse_join_link(&legacy).is_err(),
            "legado não habilita transmissão"
        );
        assert!(matches!(
            crate::viewer::parse_link(&legacy),
            Ok(crate::viewer::Link::Internet { .. })
        ));
        let signed = cfg.link_with_pubkey(&room_obj, &owner_pub);
        let (parsed, anchor) = parse_join_link(&signed).expect("convite assinado");
        assert_eq!(parsed, room_obj);
        assert_eq!(anchor, owner_pub);
    }

    #[test]
    fn owner_authority_quarantines_seeded_grants_and_persists_before_emitting() {
        let owner = new_signing_key();
        let seeded: Vec<AdmissionGrantRecord> = (0..4)
            .map(|i| AdmissionGrantRecord {
                grant: admission_grant(
                    &format!("identidade-{i}"),
                    &format!("tent-{i}"),
                    "dono-epoch-antigo",
                    1,
                    NOW + 50,
                ),
                sources: vec![TransmitterSource::Screen],
            })
            .collect();
        let stored: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = stored.clone();
        let cfg = OwnerAdmissionConfig {
            signer: Some(owner.clone()),
            seeded: seeded.clone(),
            blocked_until: 0,
            persist: Some(Arc::new(move |records: &[AdmissionGrantRecord]| {
                *sink.lock().unwrap() = records.to_vec();
                Ok(())
            })),
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        let authority =
            OwnerAdmission::new(room_id_for_quarantine(), "dono-epoch-novo".into(), cfg, NOW);
        // Quarentena: até o último prazo semeado + margem de relógio.
        assert_eq!(authority.blocked_until(), NOW + 170);
        assert_eq!(authority.occupied(NOW), 4, "quatro vagas do epoch anterior");
        let fifth = admission_request("identidade-5", "tent-5", TransmitterSource::Screen);
        assert!(matches!(
            authority.request(BROKER_A, &fifth, NOW),
            AdmissionOutcome::Pending
        ));
        assert!(matches!(
            authority.renew(&seeded[0].grant, NOW),
            AdmissionOutcome::Pending
        ));
        // Nem a auto-vaga do dono escapa da quarentena.
        assert_eq!(
            authority.admit_self("captura", TransmitterSource::Screen, NOW),
            AdmissionDecision::Waiting
        );
        // Vencidos e com margem, o epoch novo rearbitra do zero.
        match authority.request(BROKER_A, &fifth, NOW + 170) {
            AdmissionOutcome::Decision(AdmissionDecision::Granted(grant)) => {
                assert_eq!(grant.authority, "dono-epoch-novo");
                assert_eq!(grant.expires_at, NOW + 170 + 90);
            }
            other => panic!("esperava concessão do epoch novo, obtido: {other:?}"),
        }
        assert_eq!(authority.occupied(NOW + 170), 1);
        // Persistir antes de emitir: o snapshot guardado já contém a vaga nova.
        assert!(
            stored
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.grant.identity == "identidade-5"),
            "concessão emitida estava persistida antes da emissão"
        );
        // Concessão do epoch anterior nunca renova no novo.
        assert!(matches!(
            authority.renew(&seeded[0].grant, NOW + 170),
            AdmissionOutcome::Decision(AdmissionDecision::Waiting)
        ));
        // Falha de persistência: nada é emitido nem retido (rollback).
        let failing = OwnerAdmissionConfig {
            signer: Some(owner),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: Some(Arc::new(|_| Err(anyhow::anyhow!("disco cheio")))),
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        let blocked = OwnerAdmission::new(
            room_id_for_quarantine(),
            "dono-epoch-novo".into(),
            failing,
            NOW,
        );
        let req = admission_request("identidade-x", "tent-x", TransmitterSource::Screen);
        assert!(matches!(
            blocked.request(BROKER_A, &req, NOW),
            AdmissionOutcome::Pending
        ));
        assert_eq!(
            blocked.occupied(NOW),
            0,
            "sem persistir, nenhuma vaga retida"
        );
    }

    fn room_id_for_quarantine() -> &'static str {
        "sala-quarentena"
    }

    #[test]
    fn owner_authority_explicit_quarantine_floor_blocks_until_max_validity() {
        // Snapshot que não prova sala vazia: sem nenhuma concessão
        // semeada, o piso explícito segura a emissão até a validade
        // máxima + margem — nem a auto-vaga do dono escapa.
        let cfg = OwnerAdmissionConfig {
            signer: Some(new_signing_key()),
            seeded: Vec::new(),
            blocked_until: NOW + 210,
            persist: None,
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        let authority =
            OwnerAdmission::new(room_id_for_quarantine(), "dono-epoch-novo".into(), cfg, NOW);
        assert_eq!(authority.blocked_until(), NOW + 210);
        let req = admission_request("identidade-x", "tent-x", TransmitterSource::Screen);
        assert!(matches!(
            authority.request(BROKER_A, &req, NOW + 209),
            AdmissionOutcome::Pending
        ));
        assert_eq!(
            authority.admit_self("captura", TransmitterSource::Screen, NOW + 209),
            AdmissionDecision::Waiting
        );
        match authority.request(BROKER_A, &req, NOW + 210) {
            AdmissionOutcome::Decision(AdmissionDecision::Granted(_)) => {}
            other => panic!("pós-quarentena concede, obtido: {other:?}"),
        }
    }

    fn snapshot_persist(store: Arc<Mutex<Vec<AdmissionGrantRecord>>>) -> AdmissionPersist {
        Arc::new(move |records: &[AdmissionGrantRecord]| {
            *store.lock().unwrap() = records.to_vec();
            Ok(())
        })
    }

    fn wait_transmitter(
        client: &TransmitterClient,
        timeout: Duration,
        what: &str,
        pred: impl Fn(&TransmitterState) -> bool,
    ) -> TransmitterState {
        let start = Instant::now();
        loop {
            let state = client.state();
            if pred(&state) {
                return state;
            }
            assert!(start.elapsed() <= timeout, "{what}: estado final {state:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn transmitter_client(
        broker: &simulated_broker::SimulatedBroker,
        room: &Room,
        owner_pub: &str,
    ) -> (
        Arc<TransmitterClient>,
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::AtomicUsize;
        let key = Arc::new(new_signing_key());
        let identity = pubkey_hex(&key);
        let granted = Arc::new(AtomicUsize::new(0));
        let lost = Arc::new(AtomicUsize::new(0));
        let (g, l) = (granted.clone(), lost.clone());
        let client = TransmitterClient::start(TransmitterClientConfig {
            brokers: vec![broker.url()],
            room: room.clone(),
            owner_pubhex: owner_pub.to_string(),
            identity_key: key,
            sources: vec![TransmitterSource::Screen],
            on_granted: Arc::new(move || {
                g.fetch_add(1, Relaxed);
            }),
            on_lost: Arc::new(move || {
                l.fetch_add(1, Relaxed);
            }),
            request_retry: Duration::from_millis(250),
        });
        (client, identity, granted, lost)
    }

    #[test]
    fn authenticated_owner_grants_four_transmitters_over_real_brokers() {
        use simulated_broker::SimulatedBroker;
        let broker = SimulatedBroker::start();
        let room = Room {
            id: "sala-integracao".into(),
            token: "token-integracao".into(),
        };
        let owner_key = new_signing_key();
        let owner_pub = pubkey_hex(&owner_key);
        let store: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        // Cadência de relógio do teste: TTL de 8s (produção: 90s).
        // Com 3s o prazo monotônico conservador do cliente
        // (duração - 2s = 1s) vencia ANTES da renovação automática
        // (duração/2 = 1,5s): sob carga (runner Linux) o primeiro
        // cliente rodava a tentativa e a vaga oscilava, e a sala
        // media 3 em vez de 4 sem nenhuma falha de produção. Com
        // 8s renovar em +4s antecede o prazo conservador em +6s com
        // folga para a entrega pelo broker, como em produção.
        let cfg = OwnerAdmissionConfig {
            signer: Some(owner_key),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: Some(snapshot_persist(store.clone())),
            ttl_secs: 8,
            clock_margin_secs: 1,
        };
        let relay = Relay::start_with_presence_admission(
            RelayConfig {
                brokers: vec![broker.url()],
            },
            &room,
            PresenceKind::Online,
            cfg,
        )
        .expect("publisher do dono");
        // O convite do publisher Online já é o assinado (k= da âncora).
        let (_, anchor) = parse_join_link(&relay.invite_link(&room)).expect("convite assinado");
        assert_eq!(anchor, owner_pub);
        let mut clients = Vec::new();
        for _ in 0..4 {
            let (client, identity, granted, _lost) = transmitter_client(&broker, &room, &owner_pub);
            wait_transmitter(&client, Duration::from_secs(5), "concessão", |s| {
                matches!(s, TransmitterState::Granted(_))
            });
            assert!(granted.load(Relaxed) >= 1, "callback de concessão disparou");
            clients.push((client, identity));
        }
        let authority = relay.admission().expect("autoridade do dono");
        // Sincroniza pelo estado esperado: os quatro clientes já
        // reportaram Granted, mas a contagem do árbitro é lida com
        // prazo — se a produção nunca alcançar as quatro vagas, o
        // prazo estoura a asserção abaixo em vez de mascará-la.
        let occupied_deadline = Instant::now() + Duration::from_secs(5);
        while authority.occupied(now_secs()) != 4 {
            assert!(
                Instant::now() < occupied_deadline,
                "quatro transmissores ocupam as quatro vagas"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(authority.occupied(now_secs()), 4);
        // A vaga do dono também conta no teto: sala cheia recusa a captura
        // e a mídia do dono não abre sem concessão.
        assert_eq!(relay.admit_capture(), AdmissionDecision::RoomFull);
        assert!(!relay.media_granted());
        // Quinta identidade: espera a recusa autenticada, sem mídia.
        let (fifth, _id5, granted5, _lost5) = transmitter_client(&broker, &room, &owner_pub);
        wait_transmitter(&fifth, Duration::from_secs(5), "sala cheia", |s| {
            matches!(s, TransmitterState::RoomFull)
        });
        assert_eq!(granted5.load(Relaxed), 0, "sem concessão, sem callback");
        // A saída de um transmissor libera a vaga para nova tentativa.
        let (first_client, first_identity) = clients.remove(0);
        drop(first_client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while authority.occupied(now_secs()) != 3 {
            assert!(
                Instant::now() < deadline,
                "saída de {first_identity} libera a vaga"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        fifth.retry();
        let granted_state =
            wait_transmitter(&fifth, Duration::from_secs(5), "nova concessão", |s| {
                matches!(s, TransmitterState::Granted(_))
            });
        let (first_revision, granted_at) = match granted_state {
            TransmitterState::Granted(grant) => (grant.revision, Instant::now()),
            other => panic!("esperava concessão, obtido: {other:?}"),
        };
        // Renovação automática: além do prazo original (8s) a concessão
        // segue viva com revisão maior, sem nova tentativa manual.
        wait_transmitter(&fifth, Duration::from_secs(16), "renovação", |s| {
            granted_at.elapsed() > Duration::from_millis(8_200)
                && matches!(s, TransmitterState::Granted(g) if g.revision > first_revision)
        });
        // Perda dos brokers: para de transmitir e sai do estado concedido.
        let lost_before = _lost5.load(Relaxed);
        drop(broker);
        wait_transmitter(&fifth, Duration::from_secs(5), "perda dos brokers", |s| {
            !matches!(s, TransmitterState::Granted(_))
        });
        assert!(
            _lost5.load(Relaxed) > lost_before,
            "callback de perda disparou"
        );
        drop(fifth);
        for (client, _) in clients {
            drop(client);
        }
        drop(relay);
    }

    #[test]
    fn owner_life_clock_wall_jump_neither_expires_grants_nor_reuses_slots() {
        // Salto de parede para frente em vida: o relógio de vida
        // injetável (monotônico em produção) continua avançando só
        // com o tempo decorrido, então os grants de 90s NÃO expiram
        // cedo, a quarta vaga não é reusada por uma quinta identidade
        // e a renovação segue concedendo no relógio de vida — mesmo
        // recebendo `now` de parede saltado em todas as chamadas.
        // Sem relógio real: o relógio de vida é um falso controlado
        // pelo teste, avançado só quando o teste avança. O frescor
        // de envelopes (camada do publisher) segue no relógio de
        // parede, intocado, e a semeadura pós-reinício também.
        let fake_life = Arc::new(Mutex::new(NOW));
        let store: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let cfg = OwnerAdmissionConfig {
            signer: Some(new_signing_key()),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: Some(snapshot_persist(store.clone())),
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        let mut authority =
            OwnerAdmission::new("sala-relogio-vida", "dono-epoca-vida".into(), cfg, NOW);
        {
            let fake_life = fake_life.clone();
            authority.set_life_clock(Arc::new(move || *fake_life.lock().unwrap()));
        }
        let granted = |outcome: AdmissionOutcome| match outcome {
            AdmissionOutcome::Decision(AdmissionDecision::Granted(g)) => g,
            other => panic!("esperava concessão, obtido: {other:?}"),
        };
        let req_a = admission_request("identidade-a", "tent-a", TransmitterSource::Screen);
        let grant_a = granted(authority.request(BROKER_A, &req_a, NOW));
        assert_eq!(grant_a.expires_at, NOW + 90);
        for identity in ["identidade-b", "identidade-c", "identidade-d"] {
            let req = admission_request(
                identity,
                &format!("tent-{identity}"),
                TransmitterSource::Screen,
            );
            granted(authority.request(BROKER_A, &req, NOW));
        }
        // Parede salta 1000s; o relógio de vida continua em NOW.
        let wall_jump = NOW + 1000;
        assert_eq!(
            authority.occupied(wall_jump),
            4,
            "salto de parede não expira os quatro grants vivos"
        );
        let fifth = admission_request("identidade-e", "tent-e", TransmitterSource::Screen);
        match authority.request(BROKER_A, &fifth, wall_jump) {
            AdmissionOutcome::Decision(AdmissionDecision::RoomFull) => {}
            other => panic!("quinta recusada sob salto de parede, obtido: {other:?}"),
        }
        // A renovação sob o salto concede no relógio de vida: nova
        // revisão, expiração de vida (NOW+90), persistida assim.
        let renewed = granted(authority.renew(&grant_a, wall_jump));
        assert_eq!(renewed.attempt, "tent-a");
        assert!(renewed.revision > grant_a.revision);
        assert_eq!(renewed.expires_at, NOW + 90);
        assert!(
            store
                .lock()
                .unwrap()
                .iter()
                .all(|r| r.grant.expires_at == NOW + 90),
            "snapshot persistido no relógio de vida, não na parede saltada"
        );
        // Só a passagem monotônica (relógio de vida além da
        // expiração) libera a vaga — o `now` de parede pode voltar.
        *fake_life.lock().unwrap() = NOW + 91;
        granted(authority.request(BROKER_A, &fifth, NOW));
        assert_eq!(authority.occupied(NOW), 1);
    }

    #[test]
    fn stale_correlated_release_never_frees_new_attempt_or_revision() {
        // Regressão (bloqueador 2): o release carrega tentativa,
        // autoridade, revisão e validade da concessão apresentada, e
        // só libera com casamento exato sob o lock do árbitro. Um
        // release atrasado/duplicado de uma tentativa ou revisão
        // anterior — mesmo recebido legitimamente — não desocupa a
        // vaga da tentativa nova do mesmo dispositivo.
        let owner = new_signing_key();
        let store: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let cfg = OwnerAdmissionConfig {
            signer: Some(owner),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: Some(snapshot_persist(store)),
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        let authority = OwnerAdmission::new("sala-release", "dono-epoca-1".into(), cfg, NOW);
        let req1 = admission_request("identidade-x", "tent-1", TransmitterSource::Screen);
        let grant1 = expect_granted(match authority.request(BROKER_A, &req1, NOW) {
            AdmissionOutcome::Decision(d) => d,
            other => panic!("esperava concessão, obtido: {other:?}"),
        });
        let grant2 = expect_granted(match authority.renew(&grant1, NOW + 1) {
            AdmissionOutcome::Decision(d) => d,
            other => panic!("esperava renovação, obtido: {other:?}"),
        });
        assert!(grant2.revision > grant1.revision);
        // Release da revisão anterior (clientes que a receberam antes
        // da renovação) não libera a vaga renovada.
        assert!(!authority.release_grant(&grant1, TransmitterSource::Screen, NOW + 2));
        assert_eq!(authority.occupied(NOW + 2), 1, "revisão velha não libera");
        // Nova tentativa do mesmo dispositivo substitui a concessão.
        let req2 = admission_request("identidade-x", "tent-2", TransmitterSource::Screen);
        let grant3 = expect_granted(match authority.request(BROKER_A, &req2, NOW + 3) {
            AdmissionOutcome::Decision(d) => d,
            other => panic!("esperava concessão da nova tentativa, obtido: {other:?}"),
        });
        assert_eq!(grant3.attempt, "tent-2");
        // Release atrasado da tentativa antiga (e da sua renovação)
        // não pode desocupar a vaga da tentativa nova.
        assert!(!authority.release_grant(&grant2, TransmitterSource::Screen, NOW + 4));
        assert!(!authority.release_grant(&grant1, TransmitterSource::Screen, NOW + 4));
        assert_eq!(authority.occupied(NOW + 4), 1, "tentativa nova segue dona");
        // Autoridade trocada (epoch) também não libera.
        let mut forged = grant3.clone();
        forged.authority = "dono-epoca-0".into();
        assert!(!authority.release_grant(&forged, TransmitterSource::Screen, NOW + 5));
        assert_eq!(authority.occupied(NOW + 5), 1);
        // O release exato da concessão corrente libera uma vez; o
        // duplicado é inócuo.
        assert!(authority.release_grant(&grant3, TransmitterSource::Screen, NOW + 6));
        assert_eq!(authority.occupied(NOW + 6), 0);
        assert!(!authority.release_grant(&grant3, TransmitterSource::Screen, NOW + 7));
        assert_eq!(authority.occupied(NOW + 7), 0);
    }

    #[test]
    fn owner_capture_lease_renews_beyond_ttl_and_fail_closes_before_slot_reuse() {
        // Regressão (bloqueador 1): a captura do dono ocupa a sua vaga
        // por toda a vida — renovada antes do TTL, nunca liberada por
        // expiração silenciosa com três vagas abertas depois e uma
        // quinta pedida. Se a persistência da renovação passa a
        // falhar, a mídia para (gate fechado + callback) ANTES de o
        // árbitro prugar a concessão e reusar o lugar.
        use simulated_broker::SimulatedBroker;
        let broker = SimulatedBroker::start();
        let room = Room {
            id: "sala-dono".into(),
            token: "token-dono".into(),
        };
        let owner_key = new_signing_key();
        let store: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let persist: AdmissionPersist = {
            let (store, fail) = (store.clone(), fail.clone());
            Arc::new(move |records: &[AdmissionGrantRecord]| {
                if fail.load(Relaxed) {
                    return Err(anyhow::anyhow!("disco cheio"));
                }
                *store.lock().unwrap() = records.to_vec();
                Ok(())
            })
        };
        let cfg = OwnerAdmissionConfig {
            signer: Some(owner_key),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: Some(persist),
            ttl_secs: 3,
            clock_margin_secs: 1,
        };
        let relay = Relay::start_with_presence_admission(
            RelayConfig {
                brokers: vec![broker.url()],
            },
            &room,
            PresenceKind::Online,
            cfg,
        )
        .expect("publisher do dono");
        let authority = relay.admission().expect("autoridade do dono");
        let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lost_cb = lost.clone();
        relay.set_on_media_lost(Arc::new(move || {
            lost_cb.fetch_add(1, Relaxed);
        }));
        let first = match relay.admit_capture() {
            AdmissionDecision::Granted(g) => g,
            other => panic!("captura do dono admitida, obtido: {other:?}"),
        };
        assert!(relay.media_granted());
        // Renovação automática: revisão maior antes do prazo original.
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let renewed =
                store.lock().unwrap().iter().any(|r| {
                    r.grant.identity == first.identity && r.grant.revision > first.revision
                });
            if renewed {
                break;
            }
            assert!(Instant::now() < deadline, "renovação da captura do dono");
            std::thread::sleep(Duration::from_millis(50));
        }
        // Além do TTL original: a vaga do dono segue ocupada e a mídia
        // segue aberta; três vagas abrem e a quinta é recusada.
        while now_secs() <= first.expires_at {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(relay.media_granted(), "captura segue admitida após o TTL");
        assert_eq!(lost.load(Relaxed), 0, "sem perda durante renovações boas");
        for identity in ["identidade-b", "identidade-c", "identidade-d"] {
            let req = admission_request(
                identity,
                &format!("tent-{identity}"),
                TransmitterSource::Screen,
            );
            match authority.request(BROKER_A, &req, now_secs()) {
                AdmissionOutcome::Decision(AdmissionDecision::Granted(_)) => {}
                other => panic!("{identity} admitido, obtido: {other:?}"),
            }
        }
        assert_eq!(authority.occupied(now_secs()), 4);
        let fifth = admission_request("identidade-e", "tent-e", TransmitterSource::Screen);
        match authority.request(BROKER_A, &fifth, now_secs()) {
            AdmissionOutcome::Decision(AdmissionDecision::RoomFull) => {}
            other => panic!("quinta recusada com sala cheia, obtido: {other:?}"),
        }
        // Persistência da renovação falha: a mídia para antes de o
        // árbitro liberar/reusar o lugar do dono.
        fail.store(true, Relaxed);
        let deadline = Instant::now() + Duration::from_secs(8);
        while relay.media_granted() {
            assert!(
                Instant::now() < deadline,
                "gate fecha com persistência falhando"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let occupied_at_close = authority.occupied(now_secs());
        assert_eq!(
            occupied_at_close, 4,
            "mídia parou enquanto o árbitro ainda contava a vaga do dono"
        );
        assert!(lost.load(Relaxed) >= 1, "callback de perda disparou");
        drop(relay);
    }

    #[test]
    fn owner_lease_fail_closes_at_controlled_deadline_before_slot_reuse() {
        // Deterministic version of the fail-close invariant (the
        // wall-clock integration test above flakes under load): a
        // controlled clock advances ONLY when the test advances it,
        // so when persistence starts failing the gate must close
        // while the fake now is still `expires_at - 2` — owner entry
        // counted, fifth identity still refused — and the slot only
        // becomes reusable after the fake expiry passes.
        let fake_now = Arc::new(Mutex::new(1_000_000u64));
        let clock_writer = fake_now.clone();
        let clock: Arc<dyn Fn() -> u64 + Send + Sync> =
            Arc::new(move || *clock_writer.lock().unwrap());
        let now = || *fake_now.lock().unwrap();
        let store: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let persist: AdmissionPersist = {
            let (store, fail) = (store.clone(), fail.clone());
            Arc::new(move |records: &[AdmissionGrantRecord]| {
                if fail.load(Relaxed) {
                    return Err(anyhow::anyhow!("disco cheio"));
                }
                *store.lock().unwrap() = records.to_vec();
                Ok(())
            })
        };
        let cfg = OwnerAdmissionConfig {
            signer: Some(new_signing_key()),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: Some(persist),
            ttl_secs: 6,
            clock_margin_secs: 1,
        };
        let authority = Arc::new(OwnerAdmission::new(
            "sala-dono-relogio",
            "dono-epoch-relogio".into(),
            cfg,
            now(),
        ));
        let gate = Arc::new(AtomicBool::new(false));
        let lease = CaptureLease::start_with_clock(authority.clone(), gate.clone(), clock);
        let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lost_cb = lost.clone();
        lease.set_on_lost(Arc::new(move || {
            lost_cb.fetch_add(1, Relaxed);
        }));
        let first = expect_granted(lease.admit_self("dono-captura", TransmitterSource::Screen));
        assert!(gate.load(Relaxed), "gate abre com a concessão");
        fn wait_until(what: &str, mut pred: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // Advance into the renewal window (ttl 6: renewal is due at
        // `expires_at - 3`), still with slack before the
        // conservative deadline (`expires_at - 2`), so the watchdog
        // cannot fire before the renewer persists; the fake clock
        // only moves when this test moves it. The renewer persists
        // a higher revision with a fresh expiry under it.
        *fake_now.lock().unwrap() = first.expires_at - 3;
        wait_until("renovação persistida sob o relógio controlado", || {
            store
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.grant.identity == first.identity && r.grant.revision > first.revision)
        });
        let renewed_expiry = store.lock().unwrap()[0].grant.expires_at;
        assert_eq!(renewed_expiry, first.expires_at - 3 + 6);
        assert!(gate.load(Relaxed));
        // Three more transmitters fill the room under the same fake now.
        for identity in ["identidade-b", "identidade-c", "identidade-d"] {
            let req = admission_request(
                identity,
                &format!("tent-{identity}"),
                TransmitterSource::Screen,
            );
            match authority.request(BROKER_A, &req, now()) {
                AdmissionOutcome::Decision(AdmissionDecision::Granted(_)) => {}
                other => panic!("{identity} admitido, obtido: {other:?}"),
            }
        }
        assert_eq!(authority.occupied(now()), 4);
        // Persistence of the next renewal fails: advance only to the
        // renewal window of the owner's current grant. The gate must
        // close there — fake now still 2 s before its expiry — while
        // the arbiter still counts the owner's slot and refuses a
        // fifth identity.
        fail.store(true, Relaxed);
        *fake_now.lock().unwrap() = renewed_expiry - 2;
        wait_until("gate fecha na janela de renovação", || {
            !gate.load(Relaxed)
        });
        assert_eq!(now(), renewed_expiry - 2, "fechou antes da expiração");
        assert_eq!(
            authority.occupied(now()),
            4,
            "mídia parou enquanto a vaga do dono ainda contava"
        );
        let fifth = admission_request("identidade-e", "tent-e", TransmitterSource::Screen);
        match authority.request(BROKER_A, &fifth, now()) {
            AdmissionOutcome::Decision(AdmissionDecision::RoomFull) => {}
            other => panic!("quinta recusada antes da expiração, obtido: {other:?}"),
        }
        assert!(lost.load(Relaxed) >= 1, "callback de perda disparou");
        // Only after the fake expiry passes may the slot be reused
        // (persistence healthy again so the new grant can emit).
        fail.store(false, Relaxed);
        *fake_now.lock().unwrap() = renewed_expiry + 1;
        match authority.request(BROKER_A, &fifth, now()) {
            AdmissionOutcome::Decision(AdmissionDecision::Granted(_)) => {}
            other => panic!("reuso só após a expiração, obtido: {other:?}"),
        }
        lease.release();
    }

    /// Persist closure for the lease race tests: records every
    /// snapshot and, once armed, blocks ONE persist call until the
    /// test releases it — pausing the renewer/admit deterministically
    /// between drawing a grant from the arbiter and publishing it
    /// under the lease lock, exactly where a racing release lands.
    struct BlockingPersistState {
        records: Vec<AdmissionGrantRecord>,
        block_next: bool,
        entered: bool,
        released: bool,
    }

    type BlockingLeaseRig = (
        Arc<OwnerAdmission>,
        Arc<CaptureLease>,
        Arc<AtomicBool>,
        Arc<Mutex<u64>>,
        Arc<Mutex<BlockingPersistState>>,
        Arc<std::sync::Condvar>,
    );

    fn lease_with_blocking_persist(
        seeded: Vec<AdmissionGrantRecord>,
        blocked_until: u64,
        ttl_secs: u64,
        clock_margin_secs: u64,
        start_now: u64,
    ) -> BlockingLeaseRig {
        let state = Arc::new(Mutex::new(BlockingPersistState {
            records: Vec::new(),
            block_next: false,
            entered: false,
            released: false,
        }));
        let cond = Arc::new(std::sync::Condvar::new());
        let persist: AdmissionPersist = {
            let (state, cond) = (state.clone(), cond.clone());
            Arc::new(move |records: &[AdmissionGrantRecord]| {
                let mut st = state.lock().unwrap();
                st.records = records.to_vec();
                if st.block_next {
                    st.block_next = false;
                    st.entered = true;
                    cond.notify_all();
                    while !st.released {
                        st = cond.wait(st).unwrap();
                    }
                }
                Ok(())
            })
        };
        let authority = Arc::new(OwnerAdmission::new(
            "sala-corrida-sintetica",
            "dono-epoch-corrida".into(),
            OwnerAdmissionConfig {
                signer: Some(new_signing_key()),
                seeded,
                blocked_until,
                persist: Some(persist),
                ttl_secs,
                clock_margin_secs,
            },
            start_now,
        ));
        let fake_now = Arc::new(Mutex::new(start_now));
        let clock: Arc<dyn Fn() -> u64 + Send + Sync> = {
            let fake_now = fake_now.clone();
            Arc::new(move || *fake_now.lock().unwrap())
        };
        let gate = Arc::new(AtomicBool::new(false));
        let lease = CaptureLease::start_with_clock(authority.clone(), gate.clone(), clock);
        (authority, lease, gate, fake_now, state, cond)
    }

    fn arm_blocking_persist(state: &Mutex<BlockingPersistState>) {
        let mut st = state.lock().unwrap();
        st.block_next = true;
        st.entered = false;
        st.released = false;
    }

    fn wait_persist_entered(state: &Mutex<BlockingPersistState>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.lock().unwrap().entered {
            assert!(Instant::now() < deadline, "persist bloqueado esperado");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn release_blocking_persist(state: &Mutex<BlockingPersistState>, cond: &std::sync::Condvar) {
        state.lock().unwrap().released = true;
        cond.notify_all();
    }

    #[test]
    fn owner_lease_release_racing_renewal_frees_the_renewed_grant() {
        // Corrida no ponto de renovação: o renovador desenha a
        // concessão renovada e trava no persist; o release fecha a
        // mídia primeiro (gate + callback) e só então a renovação
        // completa — a geração inválida libera a concessão NOVA que
        // acabou de desenhar (nunca abandona a vaga até expirar nem
        // solta só a predecessora obsoleta), e a captura sucessora
        // no mesmo lease recebe revisão fresca, intacta.
        let (authority, lease, gate, fake_now, persist_state, persist_cond) =
            lease_with_blocking_persist(Vec::new(), 0, 90, 120, NOW);
        let (lost_tx, lost_rx) = std::sync::mpsc::channel::<()>();
        lease.set_on_lost(Arc::new(move || {
            let _ = lost_tx.send(());
        }));
        let first = expect_granted(lease.admit_self("dono-captura", TransmitterSource::Screen));
        assert!(gate.load(Relaxed));
        assert_eq!(authority.occupied(NOW), 1);

        // Renewal due with slack before the conservative deadline
        // (`expires_at - 2`): the watchdog cannot fire before the
        // proof below that the renewer is blocked in persist.
        let renewal_now = first.expires_at - 10;
        arm_blocking_persist(&persist_state);
        *fake_now.lock().unwrap() = renewal_now;
        wait_persist_entered(&persist_state);

        let lease2 = lease.clone();
        let releaser = std::thread::spawn(move || lease2.release());
        lost_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("release fecha a mídia antes de liberar a vaga");
        assert!(!gate.load(Relaxed), "mídia fechada com renovação em voo");
        release_blocking_persist(&persist_state, &persist_cond);
        releaser.join().unwrap();

        assert!(!gate.load(Relaxed));
        assert_eq!(
            authority.occupied(renewal_now),
            0,
            "concessão renovada liberada na hora, sem esperar expirar"
        );
        assert!(
            persist_state.lock().unwrap().records.is_empty(),
            "snapshot persistido sem a concessão do dono"
        );

        let second = expect_granted(lease.admit_self("dono-captura", TransmitterSource::Screen));
        assert!(
            second.revision > first.revision,
            "sucessora com revisão fresca"
        );
        assert!(gate.load(Relaxed));
        assert_eq!(authority.occupied(renewal_now), 1);
        lease.release();
        assert!(!gate.load(Relaxed));
        assert_eq!(authority.occupied(renewal_now), 0);
    }

    #[test]
    fn owner_lease_watchdog_closes_gate_while_renewal_persist_blocked_past_deadline() {
        // Achado R2 (4): a renovação do dono trava no persist
        // (segurando o lock do árbitro) e o relógio injetado passa
        // do prazo conservador. O watchdog independente fecha o
        // gate e dispara on_lost ANTES de o persist completar;
        // quando a renovação finalmente volta, o grant vencido é
        // liberado sem reabrir a mídia, e o concorrente pela
        // quarta vaga só entra depois — com o gate já fechado.
        let (authority, lease, gate, fake_now, persist_state, persist_cond) =
            lease_with_blocking_persist(Vec::new(), 0, 90, 120, NOW);
        let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lost_cb = lost.clone();
        lease.set_on_lost(Arc::new(move || {
            lost_cb.fetch_add(1, Relaxed);
        }));
        let first = expect_granted(lease.admit_self("dono-captura", TransmitterSource::Screen));
        assert!(gate.load(Relaxed));
        // Três outros titulares: o dono segura a quarta vaga.
        for identity in ["identidade-b", "identidade-c", "identidade-d"] {
            let req = admission_request(identity, "tent-outra", TransmitterSource::Screen);
            match authority.request(BROKER_A, &req, NOW) {
                AdmissionOutcome::Decision(AdmissionDecision::Granted(_)) => {}
                other => panic!("titular preparatório concede, obtido: {other:?}"),
            }
        }
        assert_eq!(authority.occupied(NOW), 4);
        // Separação determinística dos instantes: primeiro só até
        // a renovação devida (expires-10, com folga antes do limiar
        // conservador expires-2), espera-se o persist bloqueado e
        // só então cruza-se o deadline — para expires-1, antes de
        // qualquer expiração, para os três outros titulares
        // (vencem em expires_at) seguirem contando até o
        // concorrente conquistar a vaga liberada pelo grant vencido.
        let renewal_now = first.expires_at - 10;
        let deadline_now = first.expires_at - 1;
        arm_blocking_persist(&persist_state);
        *fake_now.lock().unwrap() = renewal_now;
        wait_persist_entered(&persist_state);
        assert!(gate.load(Relaxed), "watchdog não dispara antes do deadline");
        assert_eq!(lost.load(Relaxed), 0);
        let competitor = {
            let authority = authority.clone();
            let req = admission_request("identidade-e", "tent-e", TransmitterSource::Screen);
            std::thread::spawn(move || {
                // O concorrente segue tentando no mesmo instante
                // `deadline_now`: enquanto o grant vencido não é
                // liberado, esbarra nos quatro titulares (ou trava
                // na fila do lock do árbitro durante o persist); só
                // conquista a vaga quando ela abre — com os três
                // outros ainda válidos nesse instante. Repetir não
                // depende de qual thread vence o lock ao fim do
                // persist.
                let until = Instant::now() + Duration::from_secs(5);
                loop {
                    let outcome = authority.request(BROKER_A, &req, deadline_now);
                    if matches!(
                        outcome,
                        AdmissionOutcome::Decision(AdmissionDecision::Granted(_))
                    ) || Instant::now() >= until
                    {
                        return outcome;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        // Só agora o relógio cruza o limiar conservador (expires-2),
        // parando em expires-1 com o persist ainda travado: o
        // watchdog fecha o gate sem esperar o I/O completar, e os
        // três outros titulares ainda não expiraram.
        *fake_now.lock().unwrap() = deadline_now;
        let deadline = Instant::now() + Duration::from_secs(5);
        while gate.load(Relaxed) || lost.load(Relaxed) == 0 {
            assert!(
                Instant::now() < deadline,
                "watchdog fecha o gate no deadline com persist bloqueado"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lost.load(Relaxed), 1, "on_lost uma vez, pelo watchdog");
        assert!(
            !persist_state.lock().unwrap().released,
            "gate fechou antes de o persist bloquear completar"
        );
        release_blocking_persist(&persist_state, &persist_cond);
        // O concorrente só conquista a vaga depois disso — e o grant
        // renovado vencido nunca reabre o gate do dono.
        let outcome = competitor.join().unwrap();
        assert!(matches!(
            outcome,
            AdmissionOutcome::Decision(AdmissionDecision::Granted(_))
        ));
        assert_eq!(
            authority.occupied(deadline_now),
            4,
            "três titulares preservados até expires-1 e a vaga do dono liberada ao concorrente"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(!gate.load(Relaxed), "grant vencido não reabre a mídia");
        assert_eq!(lost.load(Relaxed), 1, "perda sinalizada exatamente uma vez");
        // Sucessora no mesmo lease admite fresca e só então reabre:
        // o relógio avança além da expiração original dos titulares
        // preparatórios (o concorrente, admitido em expires-1, segue
        // contando) para a vaga da sucessora existir.
        *fake_now.lock().unwrap() = first.expires_at + 5;
        let successor = expect_granted(lease.admit_self("dono-captura", TransmitterSource::Screen));
        assert!(successor.revision > first.revision);
        assert!(gate.load(Relaxed));
        lease.release();
        assert!(!gate.load(Relaxed));
    }

    #[test]
    fn owner_lease_release_racing_acquire_frees_the_fresh_grant() {
        // Corrida no ponto de aquisição do renovador (tentativa em
        // retry atrás da quarentena): ao liberar o relógio, o
        // renovador desenha a concessão fresca e trava no persist;
        // o release fecha a mídia primeiro e, ao completar, a
        // concessão fresca já foi liberada por quem a desenhou —
        // nenhuma vaga abandonada, sucessor intacto.
        let seeded = vec![AdmissionGrantRecord {
            grant: admission_grant(
                "identidade-anterior",
                "attempt-anterior",
                "dono-epoch-anterior",
                1,
                NOW + 1000,
            ),
            sources: vec![TransmitterSource::Screen],
        }];
        let (authority, lease, gate, fake_now, persist_state, persist_cond) =
            lease_with_blocking_persist(seeded, 0, 90, 120, NOW);
        let (lost_tx, lost_rx) = std::sync::mpsc::channel::<()>();
        lease.set_on_lost(Arc::new(move || {
            let _ = lost_tx.send(());
        }));
        assert_eq!(
            lease.admit_self_retry("dono-captura", TransmitterSource::Screen),
            AdmissionDecision::Waiting,
            "quarentena do epoch anterior recusa a aquisição"
        );
        assert!(!gate.load(Relaxed));

        arm_blocking_persist(&persist_state);
        *fake_now.lock().unwrap() = NOW + 1000 + 121;
        wait_persist_entered(&persist_state);

        let lease2 = lease.clone();
        let releaser = std::thread::spawn(move || lease2.release());
        lost_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("release fecha a mídia antes de liberar a vaga");
        assert!(!gate.load(Relaxed));
        release_blocking_persist(&persist_state, &persist_cond);
        releaser.join().unwrap();

        assert!(!gate.load(Relaxed));
        assert_eq!(
            authority.occupied(NOW + 1000 + 121),
            0,
            "concessão fresca liberada, não abandonada no árbitro"
        );
        assert!(persist_state.lock().unwrap().records.is_empty());

        let successor = expect_granted(lease.admit_self("dono-captura", TransmitterSource::Screen));
        assert!(gate.load(Relaxed));
        assert_eq!(authority.occupied(NOW + 1000 + 121), 1);
        lease.release();
        assert!(!gate.load(Relaxed));
        assert_eq!(authority.occupied(NOW + 1000 + 121), 0);
        let _ = successor;
    }

    #[test]
    fn owner_lease_release_racing_admit_frees_drawn_grant_and_keeps_gate_closed() {
        // Corrida no ponto de aquisição do chamador: admit_self
        // desenha a concessão e trava no persist; o release (outra
        // thread) roda por completo primeiro — gate fechado,
        // callback disparado — e o admit, ao publicar, encontra a
        // geração invalidada: libera a concessão exata que desenhou,
        // responde recusa e não ressuscita o lease.
        let (authority, lease, gate, _fake_now, persist_state, persist_cond) =
            lease_with_blocking_persist(Vec::new(), 0, 90, 120, NOW);
        let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lost_cb = lost.clone();
        lease.set_on_lost(Arc::new(move || {
            lost_cb.fetch_add(1, Relaxed);
        }));
        arm_blocking_persist(&persist_state);
        let lease2 = lease.clone();
        let admitted = std::thread::spawn(move || {
            lease2.admit_self("dono-captura", TransmitterSource::Screen)
        });
        wait_persist_entered(&persist_state);

        lease.release();
        assert_eq!(
            lost.load(Relaxed),
            1,
            "callback do release disparou primeiro"
        );
        assert!(!gate.load(Relaxed));
        release_blocking_persist(&persist_state, &persist_cond);
        let decision = admitted.join().unwrap();
        assert_eq!(
            decision,
            AdmissionDecision::Waiting,
            "admit vencido pelo release não ressuscita o lease"
        );
        assert!(!gate.load(Relaxed));
        assert_eq!(
            authority.occupied(NOW),
            0,
            "nenhuma vaga retida pelo admit vencido"
        );
        assert!(persist_state.lock().unwrap().records.is_empty());

        let successor = expect_granted(lease.admit_self("dono-captura", TransmitterSource::Screen));
        assert!(gate.load(Relaxed));
        assert_eq!(authority.occupied(NOW), 1);
        lease.release();
        assert!(!gate.load(Relaxed));
        assert_eq!(authority.occupied(NOW), 0);
        let _ = successor;
    }

    #[test]
    fn owner_lease_without_renewer_never_opens_gate_or_holds_slot() {
        // Renewer cannot start (no reachable self-reference stands in
        // for a refused spawn): the gate never publishes open, the
        // arbiter grant is released, and a later retry with the
        // renewer available admits normally.
        let cfg = OwnerAdmissionConfig {
            signer: Some(new_signing_key()),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: None,
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        let authority = Arc::new(OwnerAdmission::new(
            "sala-sem-renovador",
            "dono-epoch-sem-renovador".into(),
            cfg,
            now_secs(),
        ));
        let gate = Arc::new(AtomicBool::new(false));
        let lease = CaptureLease::start(authority.clone(), gate.clone());
        *lease.self_weak.lock().unwrap() = None;
        assert_eq!(
            lease.admit_self("dono-captura", TransmitterSource::Screen),
            AdmissionDecision::Waiting,
            "sem renovador, a admissão é uma recusa explícita"
        );
        assert!(!gate.load(Relaxed), "gate nunca abre sem renovador");
        assert_eq!(
            authority.occupied(now_secs()),
            0,
            "nenhuma vaga retida sem renovador"
        );
        *lease.self_weak.lock().unwrap() = Some(Arc::downgrade(&lease));
        assert!(matches!(
            lease.admit_self("dono-captura", TransmitterSource::Screen),
            AdmissionDecision::Granted(_)
        ));
        assert!(gate.load(Relaxed));
        lease.release();
        assert!(!gate.load(Relaxed));
    }

    #[test]
    fn joiner_publisher_answers_only_on_demarcated_transmitter_topic() {
        // Regressão (bloqueador 4): o publisher joiner usa só o seu
        // tópico demarcado por origem — nunca o host do dono nem o
        // legado v1 — então não oferece a mídia do joiner a quem pediu
        // a do dono nem frustra o viewer legado com wait concorrente.
        use simulated_broker::SimulatedBroker;
        let broker = SimulatedBroker::start();
        let room = Room {
            id: "sala-joiner".into(),
            token: "token-joiner".into(),
        };
        assert_ne!(
            topic_transmitter_host_v2(&room.token, 20_000, "identidade-joiner"),
            topic_host_v2(&room.token, 20_000)
        );
        assert_ne!(
            topic_transmitter_host_v2(&room.token, 20_000, "identidade-joiner"),
            topic_host(&room.id)
        );
        let owner_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let owner_handler: Handler = {
            let calls = owner_calls.clone();
            Arc::new(move |_: &str| {
                calls.fetch_add(1, Relaxed);
                (200, "{}".into())
            })
        };
        let owner = Relay::start_with_presence_admission(
            RelayConfig {
                brokers: vec![broker.url()],
            },
            &room,
            PresenceKind::Online,
            OwnerAdmissionConfig {
                signer: Some(new_signing_key()),
                seeded: Vec::new(),
                blocked_until: 0,
                persist: None,
                ttl_secs: 90,
                clock_margin_secs: 120,
            },
        )
        .expect("publisher do dono");
        assert!(matches!(
            owner.admit_capture(),
            AdmissionDecision::Granted(_)
        ));
        owner.set_handler(Some(owner_handler));
        let joiner_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let joiner_handler: Handler = {
            let calls = joiner_calls.clone();
            Arc::new(move |_: &str| {
                calls.fetch_add(1, Relaxed);
                (200, "{}".into())
            })
        };
        let joiner = Relay::start_joiner(
            RelayConfig {
                brokers: vec![broker.url()],
            },
            &room,
            joiner_handler,
            "identidade-joiner",
        )
        .expect("publisher joiner");
        // Publicar só depois dos dois loops assinados no broker.
        let connected = Instant::now() + Duration::from_secs(5);
        while !owner.connected.lock().unwrap().iter().all(|c| *c)
            || !joiner.connected.lock().unwrap().iter().all(|c| *c)
        {
            assert!(Instant::now() < connected, "publishers conectados");
            std::thread::sleep(Duration::from_millis(25));
        }
        let key = key_for(&room.token);
        let day = utc_day(now_secs());
        let offer = |vid: &str, topic: &str, v2: bool| {
            let env = Envelope {
                v: vid.to_string(),
                ts: now_secs(),
                body: serde_json::json!({ "sdp": "oferta-sintetica" }),
            };
            let plain = serde_json::to_vec(&env).unwrap();
            let payload = if v2 {
                seal_aad(&key, topic.as_bytes(), &plain)
            } else {
                seal(&key, &plain)
            };
            broker.publish(topic, &payload, false);
        };
        offer("donoa1", &topic_host_v2(&room.token, day), true);
        offer("donob2", &topic_host(&room.id), false);
        offer(
            "joinera3",
            &topic_transmitter_host_v2(&room.token, day, "identidade-joiner"),
            true,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(owner_calls.load(Relaxed) == 2 && joiner_calls.load(Relaxed) == 1) {
            assert!(
                Instant::now() < deadline,
                "dono {} (esperado 2), joiner {} (esperado 1)",
                owner_calls.load(Relaxed),
                joiner_calls.load(Relaxed)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            owner_calls.load(Relaxed),
            2,
            "dono responde v2 + legado, nada do joiner"
        );
        assert_eq!(
            joiner_calls.load(Relaxed),
            1,
            "joiner responde só no seu tópico"
        );
        drop(joiner);
        drop(owner);
    }

    #[test]
    fn client_deadline_ignores_forged_window_and_duplicate_emissions() {
        // Regressão (bloqueador 5): cada emissão nova correlação por
        // nonce + janela monotônica do solicitante, e o deadline
        // monotônico âncora na duração ASSINADA (expires-issued)
        // menos 2 s na primeira recepção da revisão — duplicada,
        // reordenada ou com relógio atrasado nunca estende.
        use simulated_broker::SimulatedBroker;
        let broker = SimulatedBroker::start();
        let room = Room {
            id: "sala-janela".into(),
            token: "token-janela".into(),
        };
        let owner_key = new_signing_key();
        let owner_pub = pubkey_hex(&owner_key);
        let store: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let cfg = OwnerAdmissionConfig {
            signer: Some(owner_key.clone()),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: Some(snapshot_persist(store)),
            ttl_secs: 90,
            clock_margin_secs: 120,
        };
        let relay = Relay::start_with_presence_admission(
            RelayConfig {
                brokers: vec![broker.url()],
            },
            &room,
            PresenceKind::Online,
            cfg,
        )
        .expect("publisher do dono");
        let (client, _identity, _granted, _lost) = transmitter_client(&broker, &room, &owner_pub);
        let granted = wait_transmitter(&client, Duration::from_secs(5), "concessão", |s| {
            matches!(s, TransmitterState::Granted(_))
        });
        let grant = match granted {
            TransmitterState::Granted(g) => g,
            other => panic!("esperava concessão, obtido: {other:?}"),
        };
        let deadline1 = client.shared.deadline.lock().unwrap().clone();
        let (attempt1, revision1, stop1, _) = deadline1.expect("deadline ancorado");
        assert_eq!(attempt1, grant.attempt);
        assert_eq!(revision1, grant.revision);
        let claim = client.shared.claim.lock().unwrap().clone();
        let topic = topic_viewer_v2(&room.token, utc_day(now_secs()), &claim);
        let key = key_for(&room.token);
        let publish_res = |res: serde_json::Value| {
            let resp = serde_json::json!({ "ts": now_secs(), "status": 200, "res": res });
            broker.publish(
                &topic,
                &seal_aad(&key, topic.as_bytes(), resp.to_string().as_bytes()),
                false,
            );
        };
        // Emissão forjada com revisão maior mas janela/nonce alheios:
        // assinatura do dono válida, correlação inválida — recusada.
        let forged = AdmissionGrant {
            revision: grant.revision + 50,
            expires_at: now_secs().saturating_add(90),
            ..grant.clone()
        };
        publish_res(serde_json::json!({
            "adm": "grant", "grant": grant_json(&forged),
            "sig": sign_grant(&owner_key, &room.id, &forged),
            "esig": sign_hex(&owner_key, &emission_signing_message(&room.id, &forged, forged.expires_at - 90, "nonce-alheio", 999_999)),
            "issued_at": forged.expires_at - 90, "nonce": "nonce-alheio", "window": 999_999,
        }));
        std::thread::sleep(Duration::from_millis(500));
        let after_forged = client.shared.deadline.lock().unwrap().clone();
        assert_eq!(
            after_forged.map(|d| (d.0, d.1, d.2)),
            Some((attempt1.clone(), revision1, stop1)),
            "janela alheia não move o deadline"
        );
        // Duplicada exata da emissão real gravada no broker: mesmo
        // resultado — o deadline nunca re-ancora na duplicada.
        let recorded = broker
            .recorded()
            .into_iter()
            .rfind(|r| r.topic == topic)
            .expect("emissão real gravada")
            .payload;
        broker.publish(&topic, &recorded, false);
        std::thread::sleep(Duration::from_millis(500));
        let deadline2 = client.shared.deadline.lock().unwrap().clone();
        assert_eq!(
            deadline2.as_ref().map(|d| d.2),
            Some(stop1),
            "duplicada não estende o deadline"
        );
        assert_eq!(deadline2.as_ref().map(|d| d.1), Some(revision1));
        drop(client);
        drop(relay);
    }

    fn client_shared_for_deadline_tests(
        attempt: &str,
        granted: Arc<std::sync::atomic::AtomicUsize>,
        lost: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Arc<ClientShared> {
        let identity_key = Arc::new(new_signing_key());
        let identity = pubkey_hex(&identity_key);
        let gate = Arc::new(Mutex::new(AdmissionGate::new()));
        gate.lock().unwrap().begin_attempt(attempt);
        Arc::new(ClientShared {
            brokers: Vec::new(),
            reserve_index: None,
            primary_count: 0,
            reserve_active: AtomicBool::new(false),
            auth_reply_seq: AtomicU64::new(0),
            room: Room {
                id: "sala-prazo-deterministico".into(),
                token: "token-prazo-deterministico".into(),
            },
            room_key: key_for("token-prazo-deterministico"),
            owner_pubhex: pubkey_hex(&new_signing_key()),
            identity_key,
            identity,
            on_granted: Arc::new(move || {
                granted.fetch_add(1, Relaxed);
            }),
            on_lost: Arc::new(move || {
                lost.fetch_add(1, Relaxed);
            }),
            request_retry: Duration::from_millis(250),
            stop: Arc::new(AtomicBool::new(false)),
            attempt: Mutex::new(attempt.to_string()),
            claim: Mutex::new("claim-deterministico".into()),
            gate,
            media_gate: Arc::new(AtomicBool::new(false)),
            deadline: Mutex::new(None),
            sources: Mutex::new(vec![TransmitterSource::Screen]),
            state: Mutex::new(TransmitterState::Waiting),
            last_grant: Mutex::new(None),
            window_seq: Mutex::new(0),
            outstanding: Mutex::new(VecDeque::new()),
            accepted_window: Mutex::new(0),
            transition_lock: Mutex::new(()),
        })
    }

    #[test]
    fn manager_late_granted_captured_before_watchdog_revocation_never_reopens_media() {
        // Achado (1), determinístico: o manager deriva Granted(A1)
        // antes de T; o watchdog revoga e rotaciona depois de T; na
        // retomada, aplicar o Granted capturado não pode reabrir a
        // mídia com deadline=None na tentativa nova.
        let granted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shared = client_shared_for_deadline_tests("attempt-a1", granted, lost.clone());
        let grant = AdmissionGrant {
            identity: shared.identity.clone(),
            attempt: "attempt-a1".into(),
            authority: "dono-epoch-prazo".into(),
            revision: 3,
            expires_at: NOW + 90,
        };
        shared.gate.lock().unwrap().note_grant_authenticated(&grant);
        let stop_at = Instant::now() + Duration::from_secs(60);
        let renew_at = Instant::now() + Duration::from_secs(30);
        *shared.deadline.lock().unwrap() = Some((grant.attempt.clone(), 3, stop_at, renew_at));
        let derivation = shared.derive_and_apply(true);
        assert!(matches!(
            derivation.state,
            TransmitterState::Granted(ref g) if g.attempt == "attempt-a1"
        ));
        assert!(matches!(
            derivation.transition,
            Some(StateTransition::Gained)
        ));
        assert!(shared.media_gate.load(Relaxed), "mídia aberta antes de T");
        let captured = derivation.state.clone();
        // T passa e o watchdog vence a corrida: revoga e rotaciona.
        *shared.deadline.lock().unwrap() = Some((
            grant.attempt.clone(),
            3,
            Instant::now() - Duration::from_secs(1),
            renew_at,
        ));
        shared.enforce_conservative_deadline();
        assert_eq!(lost.load(Relaxed), 1, "perda sinalizada pelo watchdog");
        assert!(!shared.media_gate.load(Relaxed));
        assert!(shared.deadline.lock().unwrap().is_none());
        let rotated_attempt = shared.attempt.lock().unwrap().clone();
        assert_ne!(rotated_attempt, "attempt-a1");
        // O manager retoma e aplica o Granted capturado antes de T.
        let (effective, transition) = shared.apply_derived_state(captured);
        assert!(matches!(effective, TransmitterState::Waiting));
        assert!(
            transition.is_none(),
            "nenhuma transição na aplicação tardia"
        );
        assert!(!shared.media_gate.load(Relaxed), "mídia não reabre");
        assert!(matches!(
            *shared.state.lock().unwrap(),
            TransmitterState::Waiting
        ));
        assert_eq!(*shared.attempt.lock().unwrap(), rotated_attempt);
        assert!(shared.deadline.lock().unwrap().is_none());
        let after = shared.derive_and_apply(true);
        assert!(matches!(after.state, TransmitterState::Waiting));
        assert!(after.transition.is_none());
        assert!(!shared.media_gate.load(Relaxed));
    }

    #[test]
    fn signed_deny_and_watchdog_lose_grant_once_in_either_order() {
        // Achado R2 (5): deny assinado e watchdog de deadline são o
        // MESMO bloco de transição — revalidam tentativa/revisão
        // sob `transition_lock` e disparam `on_lost` uma única vez.
        // Ordem A (deny → watchdog): o deny vence, o watchdog
        // seguinte não encontra deadline nem redespara; a
        // sucessora concedida depois segue intacta.
        // Ordem B (watchdog → deny): o watchdog vence e rotaciona;
        // o deny atrasado da tentativa antiga é stale no bloco e
        // preserva a tentativa sucessora já concedida.
        fn granted_pair(shared: &ClientShared, attempt: &str, revision: u64) -> AdmissionGrant {
            let grant = AdmissionGrant {
                identity: shared.identity.clone(),
                attempt: attempt.to_string(),
                authority: "dono-epoch-prazo".into(),
                revision,
                expires_at: NOW + 90,
            };
            shared.gate.lock().unwrap().note_grant_authenticated(&grant);
            *shared.deadline.lock().unwrap() = Some((
                grant.attempt.clone(),
                revision,
                Instant::now() + Duration::from_secs(30),
                Instant::now() + Duration::from_secs(15),
            ));
            let derivation = shared.derive_and_apply(true);
            assert!(matches!(derivation.state, TransmitterState::Granted(_)));
            assert!(shared.media_gate.load(Relaxed));
            grant
        }
        // Ordem A: deny primeiro (revisão errada não derruba).
        let lost_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shared_a = client_shared_for_deadline_tests(
            "attempt-a1",
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            lost_a.clone(),
        );
        let grant_a = granted_pair(&shared_a, "attempt-a1", 3);
        assert!(
            !shared_a.apply_signed_deny("attempt-a1", 99),
            "revisão divergente é stale"
        );
        assert_eq!(lost_a.load(Relaxed), 0);
        assert_eq!(*shared_a.attempt.lock().unwrap(), "attempt-a1");
        assert!(shared_a.media_gate.load(Relaxed));
        assert!(shared_a.apply_signed_deny("attempt-a1", grant_a.revision));
        assert_eq!(lost_a.load(Relaxed), 1, "deny vencedor sinaliza uma vez");
        assert!(!shared_a.media_gate.load(Relaxed));
        assert!(shared_a.deadline.lock().unwrap().is_none());
        let successor_a = shared_a.attempt.lock().unwrap().clone();
        assert_ne!(successor_a, "attempt-a1");
        shared_a.enforce_conservative_deadline();
        assert_eq!(
            lost_a.load(Relaxed),
            1,
            "watchdog depois do deny não redespara"
        );
        assert_eq!(*shared_a.attempt.lock().unwrap(), successor_a);
        let grant_succ_a = granted_pair(&shared_a, &successor_a, 1);
        assert!(
            shared_a.media_gate.load(Relaxed),
            "sucessora concede intacta"
        );
        assert!(matches!(
            *shared_a.state.lock().unwrap(),
            TransmitterState::Granted(ref g) if *g == grant_succ_a
        ));
        // Ordem B: watchdog primeiro, deny atrasado depois.
        let lost_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shared_b = client_shared_for_deadline_tests(
            "attempt-a1",
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            lost_b.clone(),
        );
        let grant_b = granted_pair(&shared_b, "attempt-a1", 3);
        *shared_b.deadline.lock().unwrap() = Some((
            grant_b.attempt.clone(),
            3,
            Instant::now() - Duration::from_secs(1),
            Instant::now(),
        ));
        shared_b.enforce_conservative_deadline();
        assert_eq!(
            lost_b.load(Relaxed),
            1,
            "watchdog vencedor sinaliza uma vez"
        );
        assert!(!shared_b.media_gate.load(Relaxed));
        let successor_b = shared_b.attempt.lock().unwrap().clone();
        assert_ne!(successor_b, "attempt-a1");
        let grant_succ_b = granted_pair(&shared_b, &successor_b, 1);
        assert!(shared_b.media_gate.load(Relaxed));
        assert!(
            !shared_b.apply_signed_deny("attempt-a1", grant_b.revision),
            "deny da tentativa rotacionada é stale no bloco"
        );
        assert_eq!(
            lost_b.load(Relaxed),
            1,
            "deny atrasado não redespara on_lost"
        );
        assert_eq!(
            *shared_b.attempt.lock().unwrap(),
            successor_b,
            "deny atrasado preserva a tentativa sucessora"
        );
        assert!(
            shared_b.media_gate.load(Relaxed),
            "mídia da sucessora intacta"
        );
        assert!(matches!(
            *shared_b.state.lock().unwrap(),
            TransmitterState::Granted(ref g) if *g == grant_succ_b
        ));
    }

    #[test]
    fn production_derivation_uses_only_monotonic_deadline_under_divergent_clock() {
        // Achado (4): emissão do dono em NOW, expires_at=NOW+90. Um
        // cliente +91s veria o relógio de parede já vencido na
        // emissão; um cliente +50s derrubaria a concessão aos 40s
        // reais, antes da renovação monotônica em 45s. O caminho de
        // produção usa só o prazo monotônico autenticado; o seam
        // sintético `decision(now)` mantém as asserções de parede.
        let granted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shared = client_shared_for_deadline_tests("attempt-a1", granted, lost);
        let expires_at = NOW + 90;
        let grant = AdmissionGrant {
            identity: shared.identity.clone(),
            attempt: "attempt-a1".into(),
            authority: "dono-epoch-prazo".into(),
            revision: 3,
            expires_at,
        };
        shared.gate.lock().unwrap().note_grant_authenticated(&grant);
        let stop_at = Instant::now() + Duration::from_secs(88);
        let renew_at = Instant::now() + Duration::from_secs(45);
        *shared.deadline.lock().unwrap() = Some((grant.attempt.clone(), 3, stop_at, renew_at));
        assert_eq!(
            shared.gate.lock().unwrap().decision(expires_at + 1),
            AdmissionDecision::Waiting,
            "seam sintético: parede vencida (cliente +91s) aguarda"
        );
        let derivation = shared.derive_and_apply(true);
        assert!(matches!(derivation.state, TransmitterState::Granted(_)));
        assert!(matches!(
            derivation.transition,
            Some(StateTransition::Gained)
        ));
        assert!(!derivation.renew_due, "renovação monotônica só em +45s");
        assert!(shared.media_gate.load(Relaxed));
        // Aos 40s reais o cliente +50s já passou expires_at na parede,
        // mas a renovação em 45s ainda não venceu: segue concedido.
        let again = shared.derive_and_apply(true);
        assert!(matches!(again.state, TransmitterState::Granted(_)));
        assert!(again.transition.is_none());
        assert!(!again.renew_due);
        assert!(shared.media_gate.load(Relaxed));
        // Só o stop_at monotônico derruba — e rotaciona na mesma seção.
        *shared.deadline.lock().unwrap() = Some((
            grant.attempt.clone(),
            3,
            Instant::now() - Duration::from_secs(1),
            renew_at,
        ));
        let expired = shared.derive_and_apply(true);
        assert!(matches!(expired.state, TransmitterState::Waiting));
        assert!(matches!(expired.transition, Some(StateTransition::Lost)));
        assert!(!shared.media_gate.load(Relaxed));
        assert!(shared.deadline.lock().unwrap().is_none());
        assert_ne!(*shared.attempt.lock().unwrap(), "attempt-a1");
    }

    #[test]
    fn client_deadline_watchdog_fails_close_exactly_once_without_broker_io() {
        // The anchored deadline is applied independently of broker
        // I/O: with no brokers at all (nothing to block on), passing
        // `stop_at` flips the shared media gate shut, rotates the
        // attempt and fires `on_lost` exactly once — the manager and
        // the watchdog race through the same state lock, so only the
        // winner of the Granted edge ever signals the loss.
        let lost = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lost_cb = lost.clone();
        let client = TransmitterClient::start(TransmitterClientConfig {
            brokers: Vec::new(),
            room: Room {
                id: "sala-prazo".into(),
                token: "token-prazo".into(),
            },
            owner_pubhex: pubkey_hex(&new_signing_key()),
            identity_key: Arc::new(new_signing_key()),
            sources: vec![TransmitterSource::Screen],
            on_granted: Arc::new(|| {}),
            on_lost: Arc::new(move || {
                lost_cb.fetch_add(1, Relaxed);
            }),
            request_retry: Duration::from_millis(250),
        });
        let grant = AdmissionGrant {
            identity: client.identity().to_string(),
            attempt: client.shared.attempt.lock().unwrap().clone(),
            authority: "dono-epoch-prazo".into(),
            revision: 7,
            expires_at: now_secs() + 90,
        };
        *client.shared.state.lock().unwrap() = TransmitterState::Granted(grant.clone());
        client.media_gate_handle().store(true, Relaxed);
        *client.shared.deadline.lock().unwrap() = Some((
            grant.attempt.clone(),
            grant.revision,
            Instant::now() + Duration::from_millis(50),
            Instant::now() + Duration::from_secs(30),
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while lost.load(Relaxed) == 0 {
            assert!(Instant::now() < deadline, "perda no prazo");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(lost.load(Relaxed), 1, "perda sinalizada uma única vez");
        assert!(
            !client.media_gate_handle().load(Relaxed),
            "gate do cliente fechado no deadline"
        );
        assert!(!matches!(client.state(), TransmitterState::Granted(_)));
        drop(client);
    }

    #[test]
    fn restarted_owner_quarantines_previous_epoch_grants_under_partition() {
        use simulated_broker::SimulatedBroker;
        let broker = SimulatedBroker::start();
        let room = Room {
            id: "sala-reinicio".into(),
            token: "token-reinicio".into(),
        };
        let owner_key = new_signing_key();
        let owner_pub = pubkey_hex(&owner_key);
        let store: Arc<Mutex<Vec<AdmissionGrantRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let first_cfg = || OwnerAdmissionConfig {
            signer: Some(owner_key.clone()),
            seeded: Vec::new(),
            blocked_until: 0,
            persist: Some(snapshot_persist(store.clone())),
            ttl_secs: 3,
            clock_margin_secs: 1,
        };
        let relay1 = Relay::start_with_presence_admission(
            RelayConfig {
                brokers: vec![broker.url()],
            },
            &room,
            PresenceKind::Online,
            first_cfg(),
        )
        .expect("publisher do dono (epoch 1)");
        let (client_a, _id_a, _g_a, _l_a) = transmitter_client(&broker, &room, &owner_pub);
        wait_transmitter(
            &client_a,
            Duration::from_secs(5),
            "concessão inicial",
            |s| matches!(s, TransmitterState::Granted(_)),
        );
        assert!(
            !store.lock().unwrap().is_empty(),
            "concessão persistida antes da emissão"
        );
        drop(relay1); // dono reinicia; partição até o novo publisher subir
        let seeded = store.lock().unwrap().clone();
        let mut second_cfg = first_cfg();
        second_cfg.seeded = seeded;
        let relay2 = Relay::start_with_presence_admission(
            RelayConfig {
                brokers: vec![broker.url()],
            },
            &room,
            PresenceKind::Online,
            second_cfg,
        )
        .expect("publisher do dono (epoch 2)");
        let blocked_until = relay2.admission().expect("autoridade").blocked_until();
        let (client_e, _id_e, _g_e, _l_e) = transmitter_client(&broker, &room, &owner_pub);
        // Durante a quarentena nenhuma concessão nova é emitida; depois
        // dela, a quinta identidade conclui a admissão no epoch novo.
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            match client_e.state() {
                TransmitterState::Granted(_) => {
                    assert!(
                        now_secs() >= blocked_until,
                        "concessão não sai durante a quarentena"
                    );
                    break;
                }
                _ => assert!(Instant::now() < deadline, "admissão pós-quarentena"),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let occupied = relay2.admission().expect("autoridade").occupied(now_secs());
        assert!(
            occupied <= MAX_TRANSMITTER_SLOTS,
            "teto respeitado: {occupied}"
        );
        drop(client_e);
        drop(client_a);
        drop(relay2);
    }

    fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !pred() {
            assert!(
                Instant::now() < deadline,
                "tempo esgotado aguardando {what}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn synthetic_answer_handler() -> Handler {
        Arc::new(|_body: &str| {
            (
                200,
                serde_json::json!({
                    "answer": { "type": "answer", "sdp": "resposta-sintetica" }
                })
                .to_string(),
            )
        })
    }

    fn reserve_test_plan(primaries: Vec<String>, reserve: &str) -> BrokerPlan {
        BrokerPlan {
            primaries,
            reserve: Some(reserve.to_string()),
        }
    }

    fn reserve_test_gate(plan: &BrokerPlan) -> Arc<Mutex<PresenceGate>> {
        let mut gate = PresenceGate::new();
        gate.set_test_plan(plan.clone());
        Arc::new(Mutex::new(gate))
    }

    #[test]
    fn reserve_negotiates_when_all_primaries_are_unavailable() {
        use simulated_broker::SimulatedBroker;
        // Primários rejeitando o handshake WebSocket: indisponíveis sem
        // depender da internet nem de portas efêmeras soltas.
        let p1 = SimulatedBroker::start_rejecting();
        let p2 = SimulatedBroker::start_rejecting();
        let p3 = SimulatedBroker::start_rejecting();
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-reserva-fora".into(),
            token: "token-reserva-fora".into(),
        };
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve.url());
        let host = Relay::start_with_test_plan(plan.clone(), &room, synthetic_answer_handler())
            .expect("host com plano de reserva");
        wait_until("host conectar à reserva", Duration::from_secs(3), || {
            host.connected.lock().unwrap()[3]
        });
        let gate = reserve_test_gate(&plan);
        let stop = Arc::new(AtomicBool::new(false));
        let target = None;
        let started = Instant::now();
        let (answer, returned_gate) = crate::viewer::signal(
            &crate::viewer::Link::Internet {
                room: room.id.clone(),
                token: room.token.clone(),
            },
            serde_json::json!({ "sdp": "oferta-so-reserva" }),
            &plan.primaries,
            Some(gate),
            &stop,
            &target,
        )
        .expect("negociação pela reserva com primários indisponíveis");
        assert_eq!(answer["answer"]["type"], "answer");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "ativação imediata com os três primários falhando: {:?}",
            started.elapsed()
        );
        let day = utc_day(now_secs());
        let host_topic = topic_host_v2(&room.token, day);
        wait_until("oferta gravada na reserva", Duration::from_secs(2), || {
            reserve.recorded().iter().any(|p| p.topic == host_topic)
        });
        assert!(
            returned_gate.is_some(),
            "gate de presença devolvido pelo caminho Internet"
        );
        assert_eq!(
            returned_gate.unwrap().lock().unwrap().decision(now_secs()),
            RoomDecision::Live,
            "resposta autenticada pela reserva confirma presença"
        );
        drop(host);
    }

    #[test]
    fn reserve_waits_five_seconds_of_mute_primaries_then_negotiates() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start();
        let p3 = SimulatedBroker::start();
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-reserva-mudo".into(),
            token: "token-reserva-mudo".into(),
        };
        // Host só na reserva: os primários aceitam conexão mas ficam mudos
        // (nenhum responde oferta).
        let host = Relay::start(
            RelayConfig {
                brokers: vec![reserve.url()],
            },
            &room,
            synthetic_answer_handler(),
        )
        .expect("host só na reserva");
        wait_until("host na reserva", Duration::from_secs(3), || {
            host.connected.lock().unwrap()[0]
        });
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve.url());
        let gate = reserve_test_gate(&plan);
        let stop = Arc::new(AtomicBool::new(false));
        let target = None;
        let started = Instant::now();
        let (answer, _) = crate::viewer::signal(
            &crate::viewer::Link::Internet {
                room: room.id.clone(),
                token: room.token.clone(),
            },
            serde_json::json!({ "sdp": "oferta-apos-cinco" }),
            &plan.primaries,
            Some(gate),
            &stop,
            &target,
        )
        .expect("negociação pela reserva após 5 s mudos");
        let elapsed = started.elapsed();
        assert_eq!(answer["answer"]["type"], "answer");
        assert!(
            elapsed >= RESERVE_AFTER - Duration::from_millis(250),
            "reserva não pode ser acionada antes de 5 s: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "reserva deve entrar logo após 5 s: {elapsed:?}"
        );
        let day = utc_day(now_secs());
        let host_topic = topic_host_v2(&room.token, day);
        assert!(
            p1.recorded().iter().any(|p| p.topic == host_topic),
            "oferta foi enviada também ao primário mudo (conectado)"
        );
        wait_until("oferta na reserva", Duration::from_secs(1), || {
            reserve.recorded().iter().any(|p| p.topic == host_topic)
        });
        drop(host);
    }

    #[test]
    fn invalid_primary_reply_does_not_cancel_reserve_trigger() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start();
        let p3 = SimulatedBroker::start();
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-resposta-invalida".into(),
            token: "token-resposta-invalida".into(),
        };
        let host = Relay::start(
            RelayConfig {
                brokers: vec![reserve.url()],
            },
            &room,
            synthetic_answer_handler(),
        )
        .expect("host só na reserva");
        wait_until("host na reserva", Duration::from_secs(3), || {
            host.connected.lock().unwrap()[0]
        });
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve.url());
        let gate = reserve_test_gate(&plan);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (brokers_thread, room_thread, token_thread, gate_thread, stop_thread) = (
            plan.primaries.clone(),
            room.id.clone(),
            room.token.clone(),
            gate,
            stop.clone(),
        );
        std::thread::spawn(move || {
            let target = None;
            let res = crate::viewer::signal(
                &crate::viewer::Link::Internet {
                    room: room_thread,
                    token: token_thread,
                },
                serde_json::json!({ "sdp": "oferta-resposta-invalida" }),
                &brokers_thread,
                Some(gate_thread),
                &stop_thread,
                &target,
            );
            let _ = tx.send(res);
        });
        let day = utc_day(now_secs());
        let host_topic = topic_host_v2(&room.token, day);
        wait_until("oferta no primário", Duration::from_secs(2), || {
            p1.recorded().iter().any(|p| p.topic == host_topic)
        });
        let offer_payload = p1
            .recorded()
            .into_iter()
            .find(|p| p.topic == host_topic)
            .expect("oferta gravada")
            .payload;
        let key = key_for(&room.token);
        let plain = open_aad(&key, host_topic.as_bytes(), &offer_payload)
            .expect("oferta cifrada abre com AAD do tópico");
        let env: Envelope = serde_json::from_slice(&plain).expect("envelope da oferta");
        let reply_topic = topic_viewer_v2(&room.token, utc_day(env.ts), &env.v);
        p1.publish(&reply_topic, b"resposta-invalida-nao-cifrada", false);
        let started = Instant::now();
        let (answer, _) = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("resultado da negociação")
            .expect("reserva ainda negocia após resposta inválida");
        assert_eq!(answer["answer"]["type"], "answer");
        assert!(
            started.elapsed() >= RESERVE_AFTER - Duration::from_millis(500),
            "resposta inválida não antecipa nem cancela o gatilho: {:?}",
            started.elapsed()
        );
        assert!(
            reserve.recorded().iter().any(|p| p.topic == host_topic),
            "reserva recebeu a oferta após o gatilho"
        );
        drop(host);
    }

    #[test]
    fn returning_primary_does_not_reset_activated_reserve_state() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start_rejecting();
        let p2 = SimulatedBroker::start_rejecting();
        let p3 = SimulatedBroker::start_rejecting();
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-primario-volta".into(),
            token: "token-primario-volta".into(),
        };
        let owner_key = new_signing_key();
        let owner_pub = pubkey_hex(&owner_key);
        let host = Relay::start_with_presence_admission(
            RelayConfig {
                brokers: vec![reserve.url()],
            },
            &room,
            PresenceKind::Online,
            OwnerAdmissionConfig {
                signer: Some(owner_key),
                seeded: Vec::new(),
                blocked_until: 0,
                persist: None,
                ttl_secs: 90,
                clock_margin_secs: 120,
            },
        )
        .expect("host só na reserva");
        wait_until("host na reserva", Duration::from_secs(3), || {
            host.connected.lock().unwrap()[0]
        });
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve.url());
        let identity_key = Arc::new(new_signing_key());
        let client = TransmitterClient::start_with_test_plan(
            TransmitterClientConfig {
                brokers: plan.primaries.clone(),
                room: room.clone(),
                owner_pubhex: owner_pub,
                identity_key,
                sources: vec![TransmitterSource::Screen],
                on_granted: Arc::new(|| {}),
                on_lost: Arc::new(|| {}),
                request_retry: Duration::from_millis(200),
            },
            plan,
        );
        wait_transmitter(
            &client,
            Duration::from_secs(5),
            "concessão pela reserva",
            |s| matches!(s, TransmitterState::Granted(_)),
        );
        assert!(
            client.shared.reserve_active.load(Relaxed),
            "todos os primários falharam: reserva ativada"
        );
        // O primário volta a aceitar conexões: o cliente reconecta nele, mas
        // o estado já ativado da reserva não é reiniciado.
        p1.set_reject(false);
        wait_until("retorno do primário", Duration::from_secs(5), || {
            p1.connect_count() > 0
        });
        assert!(
            client.shared.reserve_active.load(Relaxed),
            "primário voltando não desativa a reserva"
        );
        assert!(
            matches!(client.state(), TransmitterState::Granted(_)),
            "concessão obtida pela reserva permanece ativa"
        );
        drop(client);
        drop(host);
    }

    #[test]
    fn same_presence_notice_across_primary_and_reserve_is_deduplicated() {
        let token = "token-sintetico-dedup-reserva";
        let key = key_for(token);
        let topic = topic_presence(token);
        let gate = Arc::new(Mutex::new(PresenceGate::new()));
        gate.lock().unwrap().begin_attempt("attempt-1");
        let live = PresenceNotice {
            instance: "instancia-reserva".into(),
            connection: 1,
            revision: 1,
            kind: PresenceKind::Live,
            expires_at: NOW + 60,
        };
        let payload = seal_presence_notice(&key, &topic, &live, false);
        assert!(
            feed_presence_publish(&gate, &key, BROKER_A, &topic, &payload, NOW, false),
            "primeira rota instala a dica Live e interrompe a oferta corrente"
        );
        assert!(
            !feed_presence_publish(
                &gate,
                &key,
                RESERVE_BROKER,
                &topic,
                &payload,
                NOW + 1,
                false,
            ),
            "mesmo aviso pela reserva não dispara segunda transição"
        );
        assert_eq!(
            gate.lock().unwrap().decision(NOW + 1),
            RoomDecision::Attempt,
            "dica única orienta Attempt sem duplicar estado"
        );
    }

    #[test]
    fn custom_broker_list_never_gains_the_reserve() {
        use simulated_broker::SimulatedBroker;
        assert!(uses_default_brokers(
            &DEFAULT_BROKERS
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        ));
        assert!(!uses_default_brokers(&[DEFAULT_BROKERS[0].to_string()]));
        assert!(!uses_default_brokers(&[DEFAULT_BROKERS[1].to_string()]));
        // Lista editada que usa literalmente a URL da reserva continua
        // literal: é primária, não ganha uma segunda cópia nem espera 5 s.
        let explicit_reserve = vec![RESERVE_BROKER.to_string()];
        let explicit_plan = BrokerPlan::from_configured(&explicit_reserve);
        assert!(explicit_plan.reserve.is_none());
        assert_eq!(explicit_plan.routes(), explicit_reserve);
        assert!(explicit_plan.is_primary(RESERVE_BROKER));
        assert!(!explicit_plan.is_implicit_reserve(RESERVE_BROKER));
        let mut explicit_gate = PresenceGate::new();
        let explicit_routes =
            explicit_gate.begin_attempt_for_brokers("attempt-custom-reserve", &explicit_reserve);
        assert_eq!(explicit_routes, explicit_reserve);
        let attempt = explicit_gate.negotiation().expect("tentativa criada");
        assert!(attempt.plan().is_primary(RESERVE_BROKER));
        assert!(!attempt.plan().is_implicit_reserve(RESERVE_BROKER));
        // Lista editada com a reserva no meio também permanece literal.
        let custom = SimulatedBroker::start();
        let custom_list = vec![custom.url(), RESERVE_BROKER.to_string()];
        let plan = BrokerPlan::from_configured(&custom_list);
        assert!(plan.reserve.is_none(), "lista editada não ganha reserva");
        assert_eq!(plan.routes(), custom_list);
        let mut gate = PresenceGate::new();
        assert_eq!(
            gate.begin_attempt_for_brokers("attempt-custom", &custom_list),
            custom_list
        );
        let custom_list = vec![custom.url()];
        let plan = BrokerPlan::from_configured(&custom_list);
        assert_eq!(plan.routes(), custom_list);
        let room = Room {
            id: "sala-custom".into(),
            token: "token-custom".into(),
        };
        let host = Relay::start(
            RelayConfig {
                brokers: custom_list.clone(),
            },
            &room,
            synthetic_answer_handler(),
        )
        .expect("host custom");
        wait_until("host custom", Duration::from_secs(3), || {
            host.connected.lock().unwrap()[0]
        });
        let stop = Arc::new(AtomicBool::new(false));
        let target = None;
        let (answer, _) = crate::viewer::signal(
            &crate::viewer::Link::Internet {
                room: room.id.clone(),
                token: room.token.clone(),
            },
            serde_json::json!({ "sdp": "oferta-custom" }),
            &custom_list,
            None,
            &stop,
            &target,
        )
        .expect("negociação na lista custom");
        assert_eq!(answer["answer"]["type"], "answer");
        assert_eq!(
            custom.connect_count(),
            2,
            "apenas host e espectador no broker custom; nenhum quarto broker"
        );
        drop(host);
    }

    #[test]
    fn duplicate_offer_during_processing_gets_same_response_on_both_routes() {
        let token = "token-oferta-em-processamento";
        let key = key_for(token);
        let vid = "vid-duplicado";
        let topic = topic_viewer_v2(token, utc_day(1_000), vid);
        let presence = PresenceHandle::new("instancia-host".into(), PresenceKind::Live);
        let (tx1, rx1) = channel();
        let (tx2, rx2) = channel();
        let target = |route, tx| HostOfferTarget {
            route,
            reply_topic: topic.clone(),
            key,
            is_v2: true,
            vid: vid.into(),
            presence: presence.clone(),
            tx,
        };
        let mut book = HostOfferBook::default();
        assert!(matches!(
            book.accept("vid:ts", target((0, 7), tx1)),
            HostOfferAccept::Run
        ));
        assert!(matches!(
            book.accept("vid:ts", target((1, 9), tx2)),
            HostOfferAccept::Waiting
        ));
        let body = serde_json::json!({
            "answer": { "type": "answer", "sdp": "mesma-resposta" }
        })
        .to_string();
        let (result, targets) = book
            .complete("vid:ts", (200, body, 1_234))
            .expect("resposta concluída para as duas rotas");
        assert_eq!(targets.len(), 2);
        for waiter in &targets {
            send_host_response(waiter, result.0, &result.1, result.2);
        }
        let (topic1, payload1) = rx1.try_recv().expect("resposta na rota primária");
        let (topic2, payload2) = rx2.try_recv().expect("resposta na rota reserva");
        assert_eq!(topic1, topic);
        assert_eq!(topic2, topic);
        let plain1 = open_aad(&key, topic1.as_bytes(), &payload1).expect("AAD rota 1");
        let plain2 = open_aad(&key, topic2.as_bytes(), &payload2).expect("AAD rota 2");
        let value1: serde_json::Value = serde_json::from_slice(&plain1).unwrap();
        let value2: serde_json::Value = serde_json::from_slice(&plain2).unwrap();
        assert_eq!(value1["res"]["answer"]["sdp"], "mesma-resposta");
        assert_eq!(value1["res"], value2["res"]);
        assert_eq!(value1["ts"], 1_234);
        assert_eq!(value2["ts"], 1_234);
        assert_eq!(value1["presence"]["c"], 7, "presença da rota primária");
        assert_eq!(value2["presence"]["c"], 9, "presença da rota reserva");
        // Nova conexão da mesma rota após conclusão recebe a resposta
        // guardada sem reexecutar o handler.
        let (tx3, rx3) = channel();
        let accept = book.accept("vid:ts", target((0, 8), tx3));
        let HostOfferAccept::Reply(waiter, stored) = accept else {
            panic!("rota reconectada deveria receber a resposta guardada");
        };
        assert_eq!(stored, result);
        send_host_response(&waiter, stored.0, &stored.1, stored.2);
        let (topic3, payload3) = rx3.try_recv().expect("resposta na reconexão");
        let plain3 = open_aad(&key, topic3.as_bytes(), &payload3).expect("AAD rota 3");
        let value3: serde_json::Value = serde_json::from_slice(&plain3).unwrap();
        assert_eq!(value3["res"], value1["res"]);
        assert_eq!(value3["presence"]["c"], 8);
    }

    #[test]
    fn reordered_default_list_does_not_gain_reserve() {
        let mut reordered: Vec<String> = DEFAULT_BROKERS
            .iter()
            .map(|broker| broker.to_string())
            .collect();
        reordered.swap(0, 1);
        let plan = BrokerPlan::from_configured(&reordered);
        assert!(plan.reserve.is_none(), "ordem alterada não é o padrão");
        assert_eq!(plan.routes(), reordered);
        for url in &reordered {
            assert!(plan.is_primary(url));
            assert!(!plan.is_implicit_reserve(url));
        }
        let mut gate = PresenceGate::new();
        let routes = gate.begin_attempt_for_brokers("attempt-reordered", &reordered);
        assert_eq!(routes, reordered);
        assert!(
            !routes.iter().any(|url| url == RESERVE_BROKER),
            "reordenar os padrões não acrescenta a reserva"
        );
    }

    #[test]
    fn primary_lost_reply_reserve_answers_same_sdp_with_single_handler_run() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start_rejecting();
        let p3 = SimulatedBroker::start_rejecting();
        let reserve = SimulatedBroker::start();
        // Respostas publicadas pelo host para /v/ morrem neste broker: a
        // oferta primária chega ao host, o retorno não chega ao espectador.
        p1.set_drop_replies(true);
        let room = Room {
            id: "sala-retorno-perdido".into(),
            token: "token-retorno-perdido".into(),
        };
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve.url());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let handler: Handler = Arc::new(move |_body: &str| {
            handler_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (
                200,
                serde_json::json!({
                    "answer": { "type": "answer", "sdp": "resposta-unica-handler" }
                })
                .to_string(),
            )
        });
        let host = Relay::start_with_test_plan(plan.clone(), &room, handler)
            .expect("host com primário e reserva");
        wait_until(
            "host no primário e na reserva",
            Duration::from_secs(4),
            || {
                let connected = host.connected.lock().unwrap();
                connected[0] && connected[3]
            },
        );
        let gate = reserve_test_gate(&plan);
        let stop = Arc::new(AtomicBool::new(false));
        let target = None;
        let started = Instant::now();
        let (answer, _) = crate::viewer::signal(
            &crate::viewer::Link::Internet {
                room: room.id.clone(),
                token: room.token.clone(),
            },
            serde_json::json!({ "sdp": "oferta-retorno-perdido" }),
            &plan.primaries,
            Some(gate),
            &stop,
            &target,
        )
        .expect("resposta pela reserva após retorno perdido do primário");
        assert_eq!(answer["answer"]["type"], "answer");
        assert_eq!(answer["answer"]["sdp"], "resposta-unica-handler");
        assert!(
            started.elapsed() >= RESERVE_AFTER - Duration::from_millis(500),
            "reserva só responde após o gatilho: {:?}",
            started.elapsed()
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "handler executou uma única vez para a oferta repetida"
        );
        assert!(
            p1.recorded().iter().any(|p| p.topic.contains("/v/")),
            "primário recebeu a resposta do host, depois descartada"
        );
        wait_until("resposta na reserva", Duration::from_secs(2), || {
            reserve.recorded().iter().any(|p| p.topic.contains("/v/"))
        });
        drop(host);
    }

    fn silent_tcp_broker() -> (String, Arc<AtomicBool>, JoinHandle<()>) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind silent broker");
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut held = Vec::new();
            while !thread_stop.load(Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        held.push(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            drop(held);
        });
        (format!("ws://127.0.0.1:{port}/mqtt"), stop, handle)
    }

    #[test]
    fn slow_primary_open_does_not_block_reserve_admission_or_grant() {
        use simulated_broker::SimulatedBroker;
        let (slow1, stop1, thread1) = silent_tcp_broker();
        let (slow2, stop2, thread2) = silent_tcp_broker();
        let (slow3, stop3, thread3) = silent_tcp_broker();
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-abertura-lenta".into(),
            token: "token-abertura-lenta".into(),
        };
        let owner_key = new_signing_key();
        let owner_pub = pubkey_hex(&owner_key);
        let host = Relay::start_with_presence_admission(
            RelayConfig {
                brokers: vec![reserve.url()],
            },
            &room,
            PresenceKind::Online,
            OwnerAdmissionConfig {
                signer: Some(owner_key),
                seeded: Vec::new(),
                blocked_until: 0,
                persist: None,
                ttl_secs: 90,
                clock_margin_secs: 120,
            },
        )
        .expect("host só na reserva");
        wait_until("host na reserva", Duration::from_secs(3), || {
            host.connected.lock().unwrap()[0]
        });
        let plan = reserve_test_plan(vec![slow1, slow2, slow3], &reserve.url());
        let identity_key = Arc::new(new_signing_key());
        let identity = pubkey_hex(&identity_key);
        let granted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let granted_calls = granted.clone();
        let started = Instant::now();
        let client = TransmitterClient::start_with_test_plan(
            TransmitterClientConfig {
                brokers: plan.primaries.clone(),
                room: room.clone(),
                owner_pubhex: owner_pub,
                identity_key,
                sources: vec![TransmitterSource::Screen],
                on_granted: Arc::new(move || {
                    granted_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
                on_lost: Arc::new(|| {}),
                request_retry: Duration::from_millis(200),
            },
            plan,
        );
        // A reserva fica pronta e anuncia presença cifrada logo, mesmo com
        // os três primários presos na abertura (Conn::open bloqueante).
        let presence_topic = topic_transmitter_presence(&room.token, &identity);
        wait_until(
            "presença do transmissor na reserva",
            Duration::from_secs(2),
            || reserve.retained(&presence_topic).is_some(),
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "presença na reserva não espera os primários: {:?}",
            started.elapsed()
        );
        let day = utc_day(now_secs());
        let host_topic = topic_host_v2(&room.token, day);
        wait_until(
            "pedido de admissão na reserva",
            Duration::from_secs(7),
            || reserve.recorded().iter().any(|p| p.topic == host_topic),
        );
        let request_at = started.elapsed();
        assert!(
            request_at >= RESERVE_AFTER - Duration::from_millis(500),
            "oferta implícita só depois do gatilho: {request_at:?}"
        );
        wait_transmitter(
            &client,
            Duration::from_secs(4),
            "concessão válida pela reserva com primários lentos",
            |s| matches!(s, TransmitterState::Granted(_)),
        );
        assert!(client.shared.reserve_active.load(Relaxed));
        assert_eq!(
            granted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "grant aplicado uma vez"
        );
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "abertura lenta dos primários não atrasa a reserva: {:?}",
            started.elapsed()
        );
        drop(client);
        drop(host);
        stop1.store(true, Relaxed);
        stop2.store(true, Relaxed);
        stop3.store(true, Relaxed);
        let _ = thread1.join();
        let _ = thread2.join();
        let _ = thread3.join();
    }

    #[test]
    fn reserve_mirrors_encrypted_presence_and_signaling() {
        use simulated_broker::SimulatedBroker;
        let primary = [
            SimulatedBroker::start_rejecting(),
            SimulatedBroker::start_rejecting(),
            SimulatedBroker::start_rejecting(),
        ];
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-cifrada-reserva".into(),
            token: "token-cifrado-reserva".into(),
        };
        let plan = reserve_test_plan(
            primary.iter().map(SimulatedBroker::url).collect(),
            &reserve.url(),
        );
        let host = Relay::start_with_test_plan(plan.clone(), &room, synthetic_answer_handler())
            .expect("host com reserva");
        wait_until("host conectar à reserva", Duration::from_secs(4), || {
            host.connected.lock().unwrap()[3]
        });
        let presence_topic = topic_presence(&room.token);
        wait_until(
            "presença retida na reserva",
            Duration::from_secs(3),
            || reserve.retained(&presence_topic).is_some(),
        );
        let presence_payload = reserve.retained(&presence_topic).unwrap();
        let (notice, _, _) = simulated_broker::presence_notice_for(&room.token, &presence_payload)
            .expect("presença na reserva decifra com a chave da sala");
        assert_eq!(notice.kind, PresenceKind::Live);
        let raw_presence = String::from_utf8_lossy(&presence_payload);
        assert!(!raw_presence.contains(&room.token));
        assert!(!raw_presence.contains(&room.id));
        assert!(!raw_presence.contains("live"));
        let wills = reserve.registered_wills();
        let will = wills
            .iter()
            .find(|(topic, _, _)| topic == &presence_topic)
            .expect("LWT na reserva usa tópico de presença");
        assert!(
            simulated_broker::presence_notice_for(&room.token, &will.1).is_some(),
            "LWT também é presença cifrada"
        );
        let gate = reserve_test_gate(&plan);
        let stop = Arc::new(AtomicBool::new(false));
        let target = None;
        let (answer, returned_gate) = crate::viewer::signal(
            &crate::viewer::Link::Internet {
                room: room.id.clone(),
                token: room.token.clone(),
            },
            serde_json::json!({ "sdp": "oferta-cifrada-sintetica" }),
            &plan.primaries,
            Some(gate),
            &stop,
            &target,
        )
        .expect("negociação cifrada");
        assert_eq!(answer["answer"]["type"], "answer");
        let day = utc_day(now_secs());
        let host_topic = topic_host_v2(&room.token, day);
        wait_until("oferta cifrada na reserva", Duration::from_secs(2), || {
            reserve.recorded().iter().any(|p| p.topic == host_topic)
        });
        let key = key_for(&room.token);
        let offer_payload = reserve
            .recorded()
            .into_iter()
            .find(|p| p.topic == host_topic)
            .expect("oferta na reserva")
            .payload;
        let plain_offer = open_aad(&key, host_topic.as_bytes(), &offer_payload)
            .expect("oferta da reserva decifra com AAD do tópico");
        let env: Envelope = serde_json::from_slice(&plain_offer).expect("envelope");
        assert_eq!(env.body["sdp"], "oferta-cifrada-sintetica");
        assert!(!String::from_utf8_lossy(&offer_payload).contains("oferta-cifrada-sintetica"));
        let reply_topic = topic_viewer_v2(&room.token, utc_day(env.ts), &env.v);
        let reply = reserve
            .recorded()
            .into_iter()
            .find(|p| p.topic == reply_topic)
            .expect("resposta cifrada publicada na reserva");
        let plain_reply = open_aad(&key, reply_topic.as_bytes(), &reply.payload)
            .expect("resposta cifrada decifra com AAD do tópico do espectador");
        let reply_json: serde_json::Value =
            serde_json::from_slice(&plain_reply).expect("JSON da resposta");
        assert_eq!(reply_json["res"]["answer"]["type"], "answer");
        assert!(!String::from_utf8_lossy(&reply.payload).contains("resposta-sintetica"));
        assert_eq!(
            returned_gate.unwrap().lock().unwrap().decision(now_secs()),
            RoomDecision::Live,
            "resposta autenticada confirma presença Live (AAD/notificação)"
        );
        drop(host);
    }

    #[test]
    fn reserve_connected_first_does_not_delay_healthy_primary_admission() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start_rejecting();
        let p3 = SimulatedBroker::start_rejecting();
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-reserva-antes".into(),
            token: "token-reserva-antes".into(),
        };
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve.url());
        let host = Relay::start_with_test_plan(plan.clone(), &room, synthetic_answer_handler())
            .expect("host com reserva");
        wait_until(
            "host no primário e na reserva",
            Duration::from_secs(4),
            || {
                let connected = host.connected.lock().unwrap();
                connected[0] && connected[3]
            },
        );
        let (_, owner_pub) = parse_join_link(&host.invite_link(&room)).expect("âncora do dono");
        // Segura o handshake do primário saudável: só a reserva fica
        // conectada primeiro. O primário é liberado logo em seguida.
        p1.set_hold_handshake(true);
        let identity_key = Arc::new(new_signing_key());
        let identity = pubkey_hex(&identity_key);
        let client = TransmitterClient::start_with_test_plan(
            TransmitterClientConfig {
                brokers: plan.primaries.clone(),
                room: room.clone(),
                owner_pubhex: owner_pub,
                identity_key,
                sources: vec![TransmitterSource::Screen],
                on_granted: Arc::new(|| {}),
                on_lost: Arc::new(|| {}),
                request_retry: Duration::from_secs(5),
            },
            plan.clone(),
        );
        let presence_topic = topic_transmitter_presence(&room.token, &identity);
        wait_until(
            "presença do transmissor na reserva conectada primeiro",
            Duration::from_secs(3),
            || reserve.retained(&presence_topic).is_some(),
        );
        assert!(
            p1.connect_count() == 1,
            "o cliente ainda não conectou no primário segurado"
        );
        let released_at = Instant::now();
        p1.set_hold_handshake(false);
        wait_transmitter(
            &client,
            Duration::from_secs(2),
            "concessão imediata no primário recuperado",
            |s| matches!(s, TransmitterState::Granted(_)),
        );
        assert!(
            released_at.elapsed() < Duration::from_secs(2),
            "primeira tentativa não espera o retry de 5 s: {:?}",
            released_at.elapsed()
        );
        assert!(
            !client.shared.reserve_active.load(Relaxed),
            "resposta autenticada pontual mantém a reserva inativa"
        );
        let host_topic = topic_host_v2(&room.token, utc_day(now_secs()));
        assert!(
            !reserve.recorded().iter().any(|p| p.topic == host_topic),
            "reserva inativa não recebeu a admissão"
        );
        drop(client);
        drop(host);
    }

    #[test]
    fn recovered_primary_then_claim_rotation_keeps_reserve_inactive() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start();
        let p3 = SimulatedBroker::start();
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-primario-recuperado".into(),
            token: "token-primario-recuperado".into(),
        };
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve.url());
        let host = Relay::start_with_test_plan(plan.clone(), &room, synthetic_answer_handler())
            .expect("host com reserva");
        wait_until("host nas quatro rotas", Duration::from_secs(4), || {
            host.connected.lock().unwrap().iter().all(|c| *c)
        });
        let (_, owner_pub) = parse_join_link(&host.invite_link(&room)).expect("âncora do dono");
        let identity_key = Arc::new(new_signing_key());
        let identity = pubkey_hex(&identity_key);
        let client = TransmitterClient::start_with_test_plan(
            TransmitterClientConfig {
                brokers: plan.primaries.clone(),
                room: room.clone(),
                owner_pubhex: owner_pub,
                identity_key,
                sources: vec![TransmitterSource::Screen],
                on_granted: Arc::new(|| {}),
                on_lost: Arc::new(|| {}),
                request_retry: Duration::from_millis(200),
            },
            plan.clone(),
        );
        wait_transmitter(&client, Duration::from_secs(5), "concessão inicial", |s| {
            matches!(s, TransmitterState::Granted(_))
        });
        let presence_topic = topic_transmitter_presence(&room.token, &identity);
        for broker in [&p1, &p2, &p3, &reserve] {
            wait_until(
                "presença do transmissor em todas as rotas",
                Duration::from_secs(4),
                || broker.retained(&presence_topic).is_some(),
            );
        }
        // Falha de conectividade transitória no primário, seguida de
        // reconexão bem-sucedida (limpa a evidência histórica).
        let recorded_before = p1.recorded().len();
        p1.drop_clients();
        wait_until(
            "primário reconectado pelo transmissor",
            Duration::from_secs(5),
            || {
                p1.recorded()
                    .iter()
                    .skip(recorded_before)
                    .any(|p| p.topic == presence_topic)
            },
        );
        wait_until(
            "host reconectado no primário",
            Duration::from_secs(4),
            || host.connected.lock().unwrap()[0],
        );
        // Os outros dois primários ficam fora; o primário recuperado segue
        // conectado, então a reserva não pode ativar.
        for broker in [&p2, &p3] {
            broker.set_reject(true);
            broker.drop_clients();
        }
        std::thread::sleep(Duration::from_millis(1200));
        assert!(
            !client.shared.reserve_active.load(Relaxed),
            "reserva ainda inativa com o primário recuperado conectado"
        );
        let (attempt_before, grant_before) = match client.state() {
            TransmitterState::Granted(g) => (g.attempt.clone(), g),
            other => panic!("esperava concessão antes da rotação, obtido: {other:?}"),
        };
        let authority = host.admission().expect("autoridade do dono");
        assert!(
            authority.release_grant(&grant_before, TransmitterSource::Screen, now_secs()),
            "concessão anterior encerrada antes da rotação"
        );
        // A rotação de claim (mesmo caminho da rotação de dia) fecha a
        // conexão planejadamente e não pode contar como falha de primário.
        client.retry();
        wait_transmitter(
            &client,
            Duration::from_secs(5),
            "nova concessão após rotação de claim",
            |s| matches!(s, TransmitterState::Granted(g) if g.attempt != attempt_before),
        );
        assert!(
            !client.shared.reserve_active.load(Relaxed),
            "rotação de claim/dia não ativa a reserva"
        );
        drop(client);
        drop(host);
    }

    #[test]
    fn route_rotation_clears_connectivity_failure_for_claim_and_day() {
        use simulated_broker::SimulatedBroker;
        let sim = SimulatedBroker::start();
        let url = sim.url();
        // Reconexão bem-sucedida limpa a evidência histórica de falha.
        let mut broker = ClientBroker {
            url: url.clone(),
            is_reserve: false,
            failed_once: true,
            conn: None,
            opening: None,
            claim_used: String::new(),
            day_used: 0,
            last_ping: Instant::now(),
            next_try: Instant::now(),
        };
        assert!(broker.unavailable());
        let conn = Conn::open(&url, &[]).expect("conexão sintética");
        broker.mark_connected(conn, "claim-a", 10);
        assert!(!broker.unavailable(), "reconexão limpa failed_once");
        // Rotação de claim não classifica falha e limpa evidência antiga.
        broker.failed_once = true;
        broker.rotate_if_stale("claim-b", 10);
        assert!(broker.conn.is_none());
        assert!(!broker.failed_once && !broker.unavailable());
        // Rotação de dia pelo mesmo caminho.
        let conn = Conn::open(&url, &[]).expect("conexão sintética");
        broker.mark_connected(conn, "claim-b", 10);
        broker.failed_once = true;
        broker.rotate_if_stale("claim-b", 11);
        assert!(broker.conn.is_none());
        assert!(!broker.failed_once && !broker.unavailable());
        // O gatilho só dispara quando todos os primários estão atualmente
        // indisponíveis.
        let failed = |is_reserve: bool| ClientBroker {
            url: url.clone(),
            is_reserve,
            failed_once: true,
            conn: None,
            opening: None,
            claim_used: String::new(),
            day_used: 0,
            last_ping: Instant::now(),
            next_try: Instant::now(),
        };
        let mut all_failed = vec![failed(false), failed(false), failed(false), failed(true)];
        assert!(all_primaries_unavailable(&all_failed, 3));
        all_failed[0].failed_once = false;
        assert!(!all_primaries_unavailable(&all_failed, 3));
        // Um broker conectado em rotação antiga fecha sem virar falha.
        let conn = Conn::open(&url, &[]).expect("conexão sintética");
        broker.mark_connected(conn, "claim-b", 11);
        let mut brokers = vec![broker, failed(false), failed(false), failed(true)];
        assert!(!all_primaries_unavailable(&brokers, 3));
        brokers[0].rotate_if_stale("claim-c", 11);
        assert!(brokers[0].conn.is_none());
        assert!(!brokers[0].failed_once);
        assert!(!all_primaries_unavailable(&brokers, 3));
    }

    #[test]
    fn reserve_consumes_online_then_live_before_offer_with_mute_primaries() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start();
        let p3 = SimulatedBroker::start();
        let reserve = SimulatedBroker::start();
        let reserve_url = reserve.url();
        let room = Room {
            id: "sala-online-live".into(),
            token: "token-online-live".into(),
        };
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve_url);
        let gate = reserve_test_gate(&plan);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (brokers_t, room_t, gate_t, stop_t) = (
            plan.primaries.clone(),
            room.clone(),
            gate.clone(),
            stop.clone(),
        );
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let target = None;
            let res = crate::viewer::signal(
                &crate::viewer::Link::Internet {
                    room: room_t.id.clone(),
                    token: room_t.token.clone(),
                },
                serde_json::json!({ "sdp": "oferta-online-live" }),
                &brokers_t,
                Some(gate_t),
                &stop_t,
                &target,
            );
            let _ = tx.send(res);
        });
        wait_until(
            "espectador conectado à reserva",
            Duration::from_secs(3),
            || reserve.connect_count() >= 1,
        );
        let key = key_for(&room.token);
        let topic = topic_presence(&room.token);
        let expires_at = now_secs() + 120;
        let online_payload = seal_presence_notice(
            &key,
            &topic,
            &PresenceNotice {
                instance: "instancia-pre-oferta".into(),
                connection: 1,
                revision: 1,
                kind: PresenceKind::Online,
                expires_at,
            },
            false,
        );
        // Repete até o espectador ter assinado e consumido a presença Online
        // bem antes do gatilho de 5 s.
        let online_deadline = Instant::now() + Duration::from_secs(2);
        while !gate
            .lock()
            .unwrap()
            .hints
            .get(&reserve_url)
            .is_some_and(|s| s.kind == PresenceKind::Online)
        {
            assert!(
                Instant::now() < online_deadline,
                "Online consumido antes da oferta"
            );
            reserve.publish(&topic, &online_payload, true);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            started.elapsed() < RESERVE_AFTER - Duration::from_millis(500),
            "Online consumido antes do gatilho: {:?}",
            started.elapsed()
        );
        let live_payload = seal_presence_notice(
            &key,
            &topic,
            &PresenceNotice {
                instance: "instancia-pre-oferta".into(),
                connection: 1,
                revision: 2,
                kind: PresenceKind::Live,
                expires_at,
            },
            false,
        );
        let live_deadline = Instant::now() + Duration::from_secs(2);
        while !gate
            .lock()
            .unwrap()
            .hints
            .get(&reserve_url)
            .is_some_and(|s| s.kind == PresenceKind::Live)
        {
            assert!(
                Instant::now() < live_deadline,
                "Live consumido antes da oferta"
            );
            reserve.publish(&topic, &live_payload, false);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            started.elapsed() < RESERVE_AFTER - Duration::from_millis(400),
            "Online->Live consumidos antes do gatilho: {:?}",
            started.elapsed()
        );
        let host_topic = topic_host_v2(&room.token, utc_day(now_secs()));
        wait_until(
            "oferta publicada após o gatilho",
            Duration::from_secs(8),
            || reserve.recorded().iter().any(|p| p.topic == host_topic),
        );
        assert!(
            started.elapsed() >= RESERVE_AFTER - Duration::from_millis(500),
            "gatilho aprovado de 5 s preservado: {:?}",
            started.elapsed()
        );
        let offer_payload = reserve
            .recorded()
            .into_iter()
            .find(|p| p.topic == host_topic)
            .expect("oferta gravada")
            .payload;
        let plain =
            open_aad(&key, host_topic.as_bytes(), &offer_payload).expect("oferta decifra com AAD");
        let env: Envelope = serde_json::from_slice(&plain).expect("envelope da oferta");
        let reply_topic = topic_viewer_v2(&room.token, utc_day(env.ts), &env.v);
        let response = serde_json::json!({
            "ts": now_secs(), "status": 200,
            "res": { "answer": { "type": "answer", "sdp": "resposta-online-live" } }
        });
        reserve.publish(
            &reply_topic,
            &seal_aad(
                &key,
                reply_topic.as_bytes(),
                response.to_string().as_bytes(),
            ),
            false,
        );
        let (answer, _) = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("resultado da negociação")
            .expect("oferta recém-enviada não foi cancelada");
        assert_eq!(answer["answer"]["sdp"], "resposta-online-live");
        assert!(
            reserve
                .recorded()
                .iter()
                .filter(|p| p.topic == host_topic)
                .count()
                == 1,
            "uma única oferta, sem retry em loop"
        );
        let _ = handle.join();
    }

    #[test]
    fn reserve_ignores_response_read_before_offer_is_sent() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start();
        let p3 = SimulatedBroker::start();
        let reserve = SimulatedBroker::start();
        let reserve_url = reserve.url();
        let room = Room {
            id: "sala-resposta-antes".into(),
            token: "token-resposta-antes".into(),
        };
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve_url);
        let gate = reserve_test_gate(&plan);
        let vid = "vid-antes-da-oferta";
        let ts = now_secs();
        gate.lock()
            .unwrap()
            .begin_attempt_for_brokers(vid, &plan.primaries);
        let attempt = gate.lock().unwrap().negotiation().expect("tentativa");
        let (tx, rx) = channel();
        let (reserve_t, room_t, gate_t) = (reserve_url.clone(), room.clone(), gate.clone());
        let started = Instant::now();
        std::thread::spawn(move || {
            let res = viewer_request_reserve(
                attempt,
                &reserve_t,
                &room_t.id,
                &room_t.token,
                vid,
                ts,
                serde_json::json!({ "sdp": "oferta-depois" }),
                Duration::from_secs(10),
                None,
                gate_t,
                None,
                true,
                true,
            );
            let _ = tx.send(res);
        });
        wait_until("reserva conectada", Duration::from_secs(3), || {
            reserve.connect_count() >= 1
        });
        let key = key_for(&room.token);
        let reply_topic = topic_viewer_v2(&room.token, utc_day(ts), vid);
        let stale = serde_json::json!({
            "ts": now_secs(), "status": 200,
            "res": { "answer": { "type": "answer", "sdp": "resposta-antes-da-oferta" } }
        });
        let stale_payload = seal_aad(&key, reply_topic.as_bytes(), stale.to_string().as_bytes());
        let stale_until = Instant::now() + Duration::from_millis(800);
        while Instant::now() < stale_until {
            reserve.publish(&reply_topic, &stale_payload, false);
            std::thread::sleep(Duration::from_millis(25));
        }
        let host_topic = topic_host_v2(&room.token, utc_day(ts));
        wait_until(
            "oferta enviada após o gatilho",
            Duration::from_secs(7),
            || reserve.recorded().iter().any(|p| p.topic == host_topic),
        );
        assert!(
            started.elapsed() >= RESERVE_AFTER - Duration::from_millis(500),
            "oferta só depois do gatilho: {:?}",
            started.elapsed()
        );
        let fresh = serde_json::json!({
            "ts": now_secs(), "status": 200,
            "res": { "answer": { "type": "answer", "sdp": "resposta-depois-da-oferta" } }
        });
        reserve.publish(
            &reply_topic,
            &seal_aad(&key, reply_topic.as_bytes(), fresh.to_string().as_bytes()),
            false,
        );
        let value = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("resultado da reserva")
            .expect("resposta posterior à oferta aceita");
        assert_eq!(
            value["res"]["answer"]["sdp"], "resposta-depois-da-oferta",
            "resposta lida antes da oferta foi descartada"
        );
    }

    #[test]
    fn release_uses_connected_inactive_reserve_and_frees_slot() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start_rejecting();
        let p3 = SimulatedBroker::start_rejecting();
        let reserve = SimulatedBroker::start();
        let room = Room {
            id: "sala-release-reserva".into(),
            token: "token-release-reserva".into(),
        };
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve.url());
        let host = Relay::start_with_test_plan(plan.clone(), &room, synthetic_answer_handler())
            .expect("host com reserva");
        wait_until(
            "host no primário e na reserva",
            Duration::from_secs(4),
            || {
                let connected = host.connected.lock().unwrap();
                connected[0] && connected[3]
            },
        );
        wait_until(
            "concessão própria do host",
            Duration::from_secs(3),
            || host.media_granted(),
        );
        let authority = host.admission().expect("autoridade do dono");
        let baseline = authority.occupied(now_secs());
        let (_, owner_pub) = parse_join_link(&host.invite_link(&room)).expect("âncora do dono");
        let identity_key = Arc::new(new_signing_key());
        let client = TransmitterClient::start_with_test_plan(
            TransmitterClientConfig {
                brokers: plan.primaries.clone(),
                room: room.clone(),
                owner_pubhex: owner_pub,
                identity_key,
                sources: vec![TransmitterSource::Screen],
                on_granted: Arc::new(|| {}),
                on_lost: Arc::new(|| {}),
                request_retry: Duration::from_millis(200),
            },
            plan.clone(),
        );
        wait_transmitter(
            &client,
            Duration::from_secs(5),
            "concessão via primário",
            |s| matches!(s, TransmitterState::Granted(_)),
        );
        wait_until(
            "transmissor também conectado à reserva",
            Duration::from_secs(3),
            || reserve.connect_count() >= 2,
        );
        assert!(
            !client.shared.reserve_active.load(Relaxed),
            "reserva conectada porém inativa"
        );
        wait_until(
            "vaga do transmissor ocupada",
            Duration::from_secs(2),
            || authority.occupied(now_secs()) > baseline,
        );
        let before = authority.occupied(now_secs());
        // Primários fora para o release: p2/p3 rejeitam e p1 continua com o
        // socket aberto (sem falha de conexão), mas descarta publicações do
        // transmissor; só a reserva conectada pode entregar o release.
        p1.set_mute_publishes(true);
        let host_topic = topic_host_v2(&room.token, utc_day(now_secs()));
        drop(client);
        wait_until("vaga liberada via reserva", Duration::from_secs(4), || {
            authority.occupied(now_secs()) < before
        });
        assert_eq!(
            authority.occupied(now_secs()),
            before - 1,
            "release liberou exatamente a vaga do transmissor"
        );
        let key = key_for(&room.token);
        let mut saw_release = false;
        let mut saw_request = false;
        for published in reserve
            .recorded()
            .into_iter()
            .filter(|p| p.topic == host_topic)
        {
            let plain = open_aad(&key, host_topic.as_bytes(), &published.payload)
                .expect("envelope de admissão na reserva");
            let value: serde_json::Value = serde_json::from_slice(&plain).expect("JSON");
            match value["body"]["adm"].as_str() {
                Some("rel") => saw_release = true,
                Some("req") => saw_request = true,
                _ => {}
            }
        }
        assert!(saw_release, "release assinado saiu pela reserva conectada");
        assert!(
            !saw_request,
            "release não transformou a reserva inativa em admissão"
        );
        drop(host);
    }

    #[test]
    fn reserve_publishes_offer_under_continuous_pre_offer_traffic() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start();
        let p3 = SimulatedBroker::start();
        let reserve = SimulatedBroker::start();
        let reserve_url = reserve.url();
        let room = Room {
            id: "sala-trafego-continuo".into(),
            token: "token-trafego-continuo".into(),
        };
        let host = Relay::start(
            RelayConfig {
                brokers: vec![reserve_url.clone()],
            },
            &room,
            synthetic_answer_handler(),
        )
        .expect("host só na reserva");
        wait_until("host na reserva", Duration::from_secs(3), || {
            host.connected.lock().unwrap()[0]
        });
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve_url);
        let gate = reserve_test_gate(&plan);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (brokers_t, room_t, gate_t, stop_t) = (
            plan.primaries.clone(),
            room.clone(),
            gate.clone(),
            stop.clone(),
        );
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let target = None;
            let res = crate::viewer::signal(
                &crate::viewer::Link::Internet {
                    room: room_t.id.clone(),
                    token: room_t.token.clone(),
                },
                serde_json::json!({ "sdp": "oferta-trafego-continuo" }),
                &brokers_t,
                Some(gate_t),
                &stop_t,
                &target,
            );
            let _ = tx.send(res);
        });
        wait_until(
            "espectador conectado à reserva",
            Duration::from_secs(3),
            || reserve.connect_count() >= 1,
        );
        let key = key_for(&room.token);
        let presence_topic = topic_presence(&room.token);
        let noise_payload = seal_presence_notice(
            &key,
            &presence_topic,
            &PresenceNotice {
                instance: "instancia-trafego-continuo".into(),
                connection: 1,
                revision: 1,
                kind: PresenceKind::Online,
                expires_at: now_secs() + 120,
            },
            false,
        );
        let day = utc_day(now_secs());
        let host_topic = topic_host_v2(&room.token, day);
        // Tráfego contínuo (sem janela ociosa de 250 ms) desde antes do
        // gatilho até a oferta ser publicada na reserva.
        let offer_deadline = Instant::now() + Duration::from_secs(8);
        while !reserve.recorded().iter().any(|p| p.topic == host_topic) {
            reserve.publish(&presence_topic, &noise_payload, true);
            assert!(
                Instant::now() < offer_deadline,
                "reserva deve publicar a oferta sob tráfego contínuo"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            started.elapsed() >= RESERVE_AFTER - Duration::from_millis(500),
            "critério de 5 s preservado sob tráfego contínuo: {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < RESERVE_AFTER + Duration::from_secs(1),
            "publicação não pode exigir janela ociosa: {:?}",
            started.elapsed()
        );
        let (answer, _) = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("resultado da negociação sob tráfego contínuo")
            .expect("host responde à oferta publicada na reserva");
        assert_eq!(answer["answer"]["type"], "answer");
        assert_eq!(
            reserve
                .recorded()
                .iter()
                .filter(|p| p.topic == host_topic)
                .count(),
            1,
            "uma única oferta publicada"
        );
        handle.join().unwrap();
        drop(host);
    }

    #[test]
    fn live_first_on_inactive_reserve_rearms_primary_retry_when_duplicate_is_deduped() {
        use simulated_broker::SimulatedBroker;
        let p1 = SimulatedBroker::start();
        let p2 = SimulatedBroker::start_rejecting();
        let p3 = SimulatedBroker::start_rejecting();
        let reserve = SimulatedBroker::start();
        let reserve_url = reserve.url();
        let room = Room {
            id: "sala-live-reserva-inativa".into(),
            token: "token-live-reserva-inativa".into(),
        };
        let plan = reserve_test_plan(vec![p1.url(), p2.url(), p3.url()], &reserve_url);
        let gate = reserve_test_gate(&plan);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (brokers_t, room_t, gate_t, stop_t) = (
            plan.primaries.clone(),
            room.clone(),
            gate.clone(),
            stop.clone(),
        );
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let target = None;
            let res = crate::viewer::signal(
                &crate::viewer::Link::Internet {
                    room: room_t.id.clone(),
                    token: room_t.token.clone(),
                },
                serde_json::json!({ "sdp": "oferta-live-reserva-inativa" }),
                &brokers_t,
                Some(gate_t),
                &stop_t,
                &target,
            );
            let _ = tx.send(res);
        });
        let host_topic = topic_host_v2(&room.token, utc_day(now_secs()));
        wait_until(
            "primário ativo com oferta enviada e reserva conectada",
            Duration::from_secs(4),
            || reserve.connect_count() >= 1 && p1.recorded().iter().any(|p| p.topic == host_topic),
        );
        let key = key_for(&room.token);
        let presence_topic = topic_presence(&room.token);
        let live_payload = seal_presence_notice(
            &key,
            &presence_topic,
            &PresenceNotice {
                instance: "instancia-live-reserva".into(),
                connection: 1,
                revision: 1,
                kind: PresenceKind::Live,
                expires_at: now_secs() + 120,
            },
            false,
        );
        // A reserva inativa lê o Live primeiro e registra a dica no gate
        // compartilhado; a cópia que chega ao primário é deduplicada.
        reserve.publish(&presence_topic, &live_payload, false);
        wait_until(
            "dica Live registrada pela reserva",
            Duration::from_secs(2),
            || {
                gate.lock()
                    .unwrap()
                    .hints
                    .get(&reserve_url)
                    .is_some_and(|s| s.kind == PresenceKind::Live)
            },
        );
        p1.publish(&presence_topic, &live_payload, false);
        let res = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("retry primário rearmado pela reserva inativa");
        let err = match res {
            Err(e) => e,
            Ok((v, _)) => panic!("dica Live não é resposta autenticada: {v}"),
        };
        assert!(
            is_live_hint_retry(&err),
            "motivo tipado de retry, obtido: {err:#}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "retry veio antes do gatilho de ativação: {:?}",
            started.elapsed()
        );
        assert!(
            !reserve.recorded().iter().any(|p| p.topic == host_topic),
            "dica Live não antecipa a oferta nem a ativação da reserva"
        );
        assert_eq!(
            gate.lock().unwrap().decision(now_secs()),
            RoomDecision::Attempt,
            "dica orienta Attempt sem confirmar Live"
        );
        handle.join().unwrap();
    }

    #[test]
    fn primary_published_timeout_is_typed_host_response_timeout() {
        use simulated_broker::SimulatedBroker;
        let broker = SimulatedBroker::start();
        let room = Room {
            id: "sala-timeout-primario".into(),
            token: "token-timeout-primario".into(),
        };
        let (vid, ts) = new_viewer_id();
        let started = Instant::now();
        let err = viewer_request_with_vid(
            &broker.url(),
            &room.id,
            &room.token,
            &vid,
            ts,
            serde_json::json!({ "sdp": "oferta-timeout-primario" }),
            Duration::from_millis(300),
            None,
        )
        .expect_err("primário sem resposta deve expirar");
        assert!(
            is_host_response_timeout(&err),
            "timeout real após envio é tipado: {err:#}"
        );
        assert_eq!(err.to_string(), "sem resposta do host");
        let host_topic = topic_host_v2(&room.token, utc_day(ts));
        assert!(
            broker.recorded().iter().any(|p| p.topic == host_topic),
            "oferta foi publicada antes do timeout"
        );
        assert!(started.elapsed() >= Duration::from_millis(250));
    }

    #[test]
    fn reserve_timeout_is_typed_only_when_published_and_online() {
        use simulated_broker::SimulatedBroker;
        let room = Room {
            id: "sala-timeout-reserva".into(),
            token: "token-timeout-reserva".into(),
        };
        let primaries = vec![
            "ws://127.0.0.1:1/primario-1".to_string(),
            "ws://127.0.0.1:1/primario-2".to_string(),
            "ws://127.0.0.1:1/primario-3".to_string(),
        ];
        let run_reserve = |reserve_url: &str,
                           plan: &BrokerPlan,
                           timeout: Duration,
                           trigger: bool|
         -> anyhow::Error {
            let gate = reserve_test_gate(plan);
            let vid = "vid-timeout-reserva";
            let ts = now_secs();
            gate.lock()
                .unwrap()
                .begin_attempt_for_brokers(vid, &plan.primaries);
            let attempt = gate.lock().unwrap().negotiation().expect("tentativa");
            if trigger {
                for primary in &plan.primaries {
                    attempt.note_primary_failed(primary);
                }
            }
            viewer_request_reserve(
                attempt,
                reserve_url,
                &room.id,
                &room.token,
                vid,
                ts,
                serde_json::json!({ "sdp": "oferta-timeout-reserva" }),
                timeout,
                None,
                gate,
                None,
                true,
                true,
            )
            .expect_err("reserva sem resposta deve expirar")
        };

        // Nunca abriu: erro genérico, nunca timeout tipado.
        let closed = SimulatedBroker::start_rejecting();
        let plan = reserve_test_plan(primaries.clone(), &closed.url());
        let err_never_open = run_reserve(&closed.url(), &plan, Duration::from_millis(250), false);
        assert!(
            !is_host_response_timeout(&err_never_open),
            "reserva que nunca abriu não emite timeout tipado: {err_never_open:#}"
        );
        assert_ne!(err_never_open.to_string(), "sem resposta do host");

        // Conectada mas sem ativar/publicar: erro genérico distinto.
        let reserve = SimulatedBroker::start();
        let plan = reserve_test_plan(primaries.clone(), &reserve.url());
        let err_never_active =
            run_reserve(&reserve.url(), &plan, Duration::from_millis(250), false);
        assert!(
            !is_host_response_timeout(&err_never_active),
            "reserva que nunca ativou não emite timeout tipado: {err_never_active:#}"
        );
        assert_ne!(err_never_active.to_string(), "sem resposta do host");
        assert_ne!(err_never_open.to_string(), err_never_active.to_string());

        // Publicou e seguiu operacional aguardando resposta: timeout tipado.
        let reserve = SimulatedBroker::start();
        let plan = reserve_test_plan(primaries.clone(), &reserve.url());
        let host_topic = topic_host_v2(&room.token, utc_day(now_secs()));
        let err_timeout = run_reserve(&reserve.url(), &plan, Duration::from_millis(300), true);
        assert!(
            is_host_response_timeout(&err_timeout),
            "reserva que publicou e aguardou expira tipada: {err_timeout:#}"
        );
        assert_eq!(err_timeout.to_string(), "sem resposta do host");
        assert!(reserve.recorded().iter().any(|p| p.topic == host_topic));

        // Publicou mas ficou indisponível depois: nunca vira timeout tipado.
        let reserve = SimulatedBroker::start();
        let plan = reserve_test_plan(primaries.clone(), &reserve.url());
        let reserve_url = reserve.url();
        let host_topic = topic_host_v2(&room.token, utc_day(now_secs()));
        let gate = reserve_test_gate(&plan);
        let vid = "vid-timeout-reserva-offline";
        let ts = now_secs();
        gate.lock()
            .unwrap()
            .begin_attempt_for_brokers(vid, &plan.primaries);
        let attempt = gate.lock().unwrap().negotiation().expect("tentativa");
        for primary in &plan.primaries {
            attempt.note_primary_failed(primary);
        }
        let (tx, rx) = channel();
        let room_id = room.id.clone();
        let room_token = room.token.clone();
        std::thread::spawn(move || {
            let res = viewer_request_reserve(
                attempt,
                &reserve_url,
                &room_id,
                &room_token,
                vid,
                ts,
                serde_json::json!({ "sdp": "oferta-reserva-offline" }),
                Duration::from_secs(1),
                None,
                gate,
                None,
                true,
                true,
            );
            let _ = tx.send(res);
        });
        wait_until(
            "oferta publicada antes de cair",
            Duration::from_secs(2),
            || reserve.recorded().iter().any(|p| p.topic == host_topic),
        );
        reserve.set_reject(true);
        reserve.drop_clients();
        let err_offline = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("resultado da reserva offline")
            .expect_err("reserva offline não responde");
        assert!(
            !is_host_response_timeout(&err_offline),
            "reserva que ficou indisponível não emite timeout tipado: {err_offline:#}"
        );
        assert_ne!(err_offline.to_string(), "sem resposta do host");
    }
}
