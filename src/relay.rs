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
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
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
        }
    }

    pub(crate) fn begin_attempt(&mut self, attempt: &str) {
        self.attempt = Some(attempt.to_string());
        self.last_media = None;
        // Proofs belong to one attempt; hints may inform the next attempt.
        self.proofs.clear();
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
}

impl PresenceHandle {
    pub(crate) fn new(instance: String, kind: PresenceKind) -> Self {
        Self {
            shared: Arc::new(Mutex::new(PresenceShared {
                instance,
                kind,
                revision: 1,
            })),
        }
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

// ---------- simulated MQTT broker for tests (loopback WebSocket) ----------

/// Test-only in-process MQTT broker over loopback WebSocket: echoes the
/// `mqtt` subprotocol, answers CONNECT/SUBSCRIBE/PINGREQ with the MQTT
/// decoder already in this module, records every PUBLISH with its RETAIN
/// flag and the Will registered at CONNECT, and suppresses that Will
/// after DISCONNECT (publishing it only on abrupt drop). It does not
/// route between clients: tests read the recorded/retained publishes
/// directly. No internet, GPU or display is involved.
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
        // One outbound queue per accepted socket, fed by `publish` tests.
        outbound: Mutex<Vec<Sender<Vec<u8>>>>,
        registered_wills: Mutex<Vec<(String, Vec<u8>, bool)>>,
        connects: AtomicUsize,
        disconnects: AtomicUsize,
    }

    pub(crate) struct SimulatedBroker {
        url: String,
        state: Arc<BrokerState>,
        stop: Arc<AtomicBool>,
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
                if let Some((topic, payload)) = mqtt_parse_publish(flags, body) {
                    record_publish(state, &topic, &payload, flags & 1 != 0);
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

    fn client_thread(state: Arc<BrokerState>, stream: TcpStream, outbound: Receiver<Vec<u8>>) {
        // The accept loop polls a nonblocking listener; accepted sockets
        // inherit that mode on Windows, which would make every later read
        // fail with WouldBlock. The broker session itself blocks.
        let _ = stream.set_nonblocking(false);
        if let Ok(socket) = stream.try_clone() {
            state.clients.lock().unwrap().push(socket);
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
                        if handle_packet(&state, &mut will, &mut ws, ty, flags, &body) {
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
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind simulated broker");
            let port = listener.local_addr().unwrap().port();
            let state = Arc::new(BrokerState {
                recorded: Mutex::new(Vec::new()),
                retained: Mutex::new(BTreeMap::new()),
                clients: Mutex::new(Vec::new()),
                outbound: Mutex::new(Vec::new()),
                registered_wills: Mutex::new(Vec::new()),
                connects: AtomicUsize::new(0),
                disconnects: AtomicUsize::new(0),
            });
            let stop = Arc::new(AtomicBool::new(false));
            let thread_state = state.clone();
            let thread_stop = stop.clone();
            let accept_thread = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let s = thread_state.clone();
                            let (out_tx, out_rx) = channel();
                            s.outbound.lock().unwrap().push(out_tx);
                            std::thread::spawn(move || client_thread(s, stream, out_rx));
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
            for tx in self.state.outbound.lock().unwrap().iter() {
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
        Self::open_with_will(url, topics, None)
    }

    fn open_with_will(
        url: &str,
        topics: &[String],
        will: Option<(&str, &[u8], bool)>,
    ) -> Result<Self> {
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
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
        let (mut ws, _) =
            tungstenite::client_tls(req, tcp).map_err(|e| anyhow!("conectar {url}: {e}"))?;
        set_timeout(&ws, Some(Duration::from_secs(5)));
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
        match c.read_packet_raw()? {
            Some((2, _, body)) if body.get(1) == Some(&0) => {}
            other => bail!("CONNACK inesperado: {other:?}"),
        }
        for (i, topic) in topics.iter().enumerate() {
            let pid = (i as u16) + 1;
            c.ws.send(Message::binary(mqtt_subscribe(pid, topic)))?;
            // Wait for SUBACK (type 9) so callers never race SUBSCRIBE vs PUBLISH.
            let sub_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < sub_deadline {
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
                    None => bail!("tempo esgotado aguardando SUBACK"),
                }
            }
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
}

impl Relay {
    /// Presence state of this publisher: flipping the kind reuses these same
    /// host loops, which publish/renew the new revision on every broker.
    pub(crate) fn presence(&self) -> PresenceHandle {
        self.presence.clone()
    }

    pub fn start(cfg: RelayConfig, room: &Room, handler: Handler) -> Result<Self> {
        // A relay started for a live session announces `Live` with its handler.
        Self::start_inner(cfg, room, PresenceKind::Live, Some(handler))
    }

    /// Publisher without a capture yet (the GUI owner idling in `Online`):
    /// announces `initial` on every broker and admits nothing until
    /// `set_handler` installs the capture handler.
    pub(crate) fn start_with_presence(
        cfg: RelayConfig,
        room: &Room,
        initial: PresenceKind,
    ) -> Result<Self> {
        Self::start_inner(cfg, room, initial, None)
    }

    /// Installs (or, with `None`, removes) the capture handler. Only the slot
    /// is locked, and only to swap the `Arc`; the host loops clone it out
    /// before calling, so the lock is never held during `handle_offer`.
    pub(crate) fn set_handler(&self, handler: Option<Handler>) {
        *self.handler.lock().unwrap() = handler;
    }

    fn start_inner(
        cfg: RelayConfig,
        room: &Room,
        initial: PresenceKind,
        handler: Option<Handler>,
    ) -> Result<Self> {
        if cfg.brokers.is_empty() {
            bail!("nenhum broker configurado");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let key = key_for(&room.token);
        let connected = Arc::new(Mutex::new(vec![false; cfg.brokers.len()]));
        let presence = PresenceHandle::new(new_presence_instance(), initial);
        let handler_slot = Arc::new(Mutex::new(handler));
        // Offers can arrive through several brokers at once; answer each viewer only once.
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut threads = Vec::new();
        for (i, url) in cfg.brokers.iter().enumerate() {
            let (url, thread_stop, handler, connected, seen, presence) = (
                url.clone(),
                stop.clone(),
                handler_slot.clone(),
                connected.clone(),
                seen.clone(),
                presence.clone(),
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
        Ok(Self {
            stop,
            threads,
            connected,
            presence,
            handler: handler_slot,
        })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn host_loop(
    url: &str,
    room: &str,
    token: &str,
    key: &[u8; 32],
    handler: &Mutex<Option<Handler>>,
    stop: &AtomicBool,
    seen: &Mutex<Vec<String>>,
    presence: &PresenceHandle,
    connection_generation: u64,
    set_connected: &dyn Fn(bool),
) -> Result<()> {
    let mut sub_day = utc_day(now_secs());
    let mut sub_pid = 4u16;
    // Subscribe to today's v2 topic, yesterday's v2 topic (smooth UTC midnight rollover),
    // and legacy v1 topic so older clients can still connect during rollout.
    let topics = vec![
        topic_host_v2(token, sub_day),
        topic_host_v2(token, sub_day.saturating_sub(1)),
        topic_host(room),
    ];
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
    let mut c = Conn::open_with_will(url, &topics, Some((&will_topic, &will_payload, true)))?;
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
            c.ws.send(Message::binary(mqtt_subscribe(
                sub_pid,
                &topic_host_v2(token, sub_day),
            )))?;
            // Presence uses a stable topic, so UTC midnight needs no presence
            // republication or cleanup; renewals below simply continue.
        }
        {
            let (instance, kind, revision) = presence.snapshot();
            let published_key = (kind, revision);
            let due = presence_published_key != Some(published_key)
                || presence_published_at.is_some_and(|t| t.elapsed() >= PRESENCE_RENEW_AFTER);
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
        // No capture installed (owner publisher idling in `Online`): do not
        // admit and do not mark the viewer as seen — a retry after the
        // capture starts must still be answerable. The slot lock is released
        // here; `handle_offer` runs below on its own thread, lock-free.
        let Some(handler) = handler.lock().unwrap().clone() else {
            continue;
        };
        {
            let mut s = seen.lock().unwrap();
            let dedupe = format!("{}:{}", env.v, env.ts);
            if s.contains(&dedupe) {
                continue;
            }
            s.push(dedupe);
            if s.len() > 256 {
                s.remove(0);
            }
        }
        let (handler, key, tx) = (handler, *key, reply_tx.clone());
        let reply_topic = if is_v2 {
            let prefix = pub_topic.strip_suffix("/h").unwrap_or(&pub_topic);
            format!("{prefix}/v/{}", env.v)
        } else {
            topic_viewer(room, &env.v)
        };
        let vid = env.v.clone();
        let presence_resp = presence.clone();
        std::thread::spawn(move || {
            let (status, json) = handler(&env.body.to_string());
            let resp_ts = now_secs();
            let res: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
            let mut resp = serde_json::json!({ "ts": resp_ts, "status": status, "res": res });
            if is_v2 {
                // Presence proof for this very response: correlated to the
                // viewer id/attempt and to this envelope's timestamp, sealed
                // below with the exact reply topic as AAD. Legacy v1 replies
                // keep their exact previous shape (no metadata).
                let (instance, kind, revision) = presence_resp.snapshot();
                let notice = PresenceNotice {
                    instance,
                    connection: connection_generation,
                    revision,
                    kind,
                    expires_at: resp_ts.saturating_add(PRESENCE_TTL_SECS),
                };
                resp["presence"] = serde_json::json!({
                    "v": vid,
                    "ts": resp_ts,
                    "i": notice.instance,
                    "c": notice.connection,
                    "r": notice.revision,
                    "k": presence_kind_str(notice.kind),
                    "e": notice.expires_at,
                });
            }
            let bytes = if is_v2 {
                seal_aad(&key, reply_topic.as_bytes(), resp.to_string().as_bytes())
            } else {
                seal(&key, resp.to_string().as_bytes())
            };
            let _ = tx.send((reply_topic, bytes));
        });
    }
    // Graceful stop (shutdown/rotation): publish a sealed offline event
    // scoped to this connection (viewers remove/tombstone only that triple,
    // never a successor publisher on the same stable topic), then send
    // DISCONNECT so the broker discards the Will instead of publishing it.
    // On a dropped network this is unreachable and the hint just expires.
    if stop.load(Relaxed) {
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
fn feed_presence_publish(
    gate: &Arc<Mutex<PresenceGate>>,
    key: &[u8; 32],
    broker: &str,
    topic: &str,
    payload: &[u8],
    now: u64,
    retained: bool,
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
        false
    } else {
        let became_live = gate.note_notice(broker, &notice, now, false);
        became_live && !retained
    }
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
    gate.lock().unwrap().begin_attempt(vid);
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
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    let key = key_for(token);
    let day = utc_day(ts);
    let t_v2_h = topic_host_v2(token, day);
    let t_v2_v = topic_viewer_v2(token, day, vid);
    let t_v1_h = topic_host(room);
    let t_v1_v = topic_viewer(room, vid);
    // Stable presence topic: retained hints and Wills stay reachable across
    // UTC midnights (signaling topics above remain daily-rotating).
    let presence_topics = [topic_presence(token)];
    let topics = [t_v2_v.clone(), t_v1_v.clone(), presence_topics[0].clone()];
    let mut c = Conn::open(url, &topics)?;
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("cancelado");
    }
    let env = Envelope {
        v: vid.to_string(),
        ts,
        body,
    };
    let env_bytes = serde_json::to_vec(&env)?;
    // Always try v2 first (opaque daily topic + topic bound as AEAD AAD).
    c.ws.send(Message::binary(mqtt_publish(
        &t_v2_h,
        &seal_aad(&key, t_v2_h.as_bytes(), &env_bytes),
    )))?;
    let started = Instant::now();
    let end = started + timeout;
    let mut fell_back_v1 = false;
    while Instant::now() < end {
        if cancel.is_some_and(|c| c.load(Relaxed)) {
            bail!("cancelado");
        }
        // Only fall back to legacy v1 if an older host did not respond to v2 within 4 seconds.
        if !fell_back_v1 && started.elapsed() >= Duration::from_secs(4) {
            fell_back_v1 = true;
            let _ = c.ws.send(Message::binary(mqtt_publish(
                &t_v1_h,
                &seal(&key, &env_bytes),
            )));
        }
        if let Some((3, flags, body)) = c.read_packet()?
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
                let prompt_retry = feed_presence_publish(
                    &gate,
                    &key,
                    url,
                    &pub_topic,
                    &p,
                    now_secs(),
                    flags & 0x01 != 0,
                );
                if prompt_retry {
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
                return Ok(v);
            }
        }
    }
    Err(anyhow!("sem resposta do host"))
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
}
