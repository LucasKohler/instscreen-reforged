//! Voice room host: one friend's app forwards everyone's voice (an SFU that never decodes).
//! Voice and presence are end-to-end encrypted with the room key, so the forwarder only routes bytes.
//! Friends reach the host's PC the same way the screen share does: STUN + an encrypted address
//! exchange through the MQTT brokers, then both sides send first (UDP hole punch).
//!
//! Datagram: [VERSION][kind][room id: 16 bytes][payload]
//! - JOIN (payload = 8-byte cookie): the first one gets a CHALLENGE back; echoing the cookie
//!   registers the address. The cookie proves the sender really receives at that address, so a
//!   spoofed source can't aim the room's traffic at a third party.
//! - VOICE / HELLO / BYE: forwarded as-is to every other member.
//! - ECHO: back to the sender only ("hear yourself through the host" test).
//! - REQ (member -> host) / RES (host -> member): the server's text side (community.rs), sealed.
//! - PING: echoed as-is (round trip), same size.
//! - FPUT / FGET (member -> host) and FDATA (host -> member): attachment chunks, see files.rs.
//! - Anything else from an unregistered address (member expired) gets a CHALLENGE; the client
//!   answers with a JOIN, so a seat heals by itself.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::community::{Community, To};
use crate::relay::{Cipher, Relay, RelayConfig};
use crate::session::Room;

pub const VERSION_V1: u8 = 1;
/// v2 binds the 18-byte header (`[version][kind][room_id]`) as AEAD AAD on encrypted packets.
pub const VERSION: u8 = 2;

pub fn version_ok(v: u8) -> bool {
    v == VERSION || v == VERSION_V1
}
pub const VOICE: u8 = 1;
pub const HELLO: u8 = 2;
pub const PING: u8 = 3;
pub const ECHO: u8 = 4;
pub const BYE: u8 = 5;
pub const CHALLENGE: u8 = 6;
pub const JOIN: u8 = 7;
pub const REQ: u8 = 8;
pub const RES: u8 = 9;
/// Attachment chunks (files.rs).
pub const FPUT: u8 = 10;
pub const FGET: u8 = 11;
pub const FDATA: u8 = 12;

pub const HEADER: usize = 18;
pub const DEFAULT_PORT: u16 = 47800;
const MAX_PACKET: usize = 1400;
const MAX_MEMBERS: usize = 25;
/// Clients say HELLO every second; a few missed ones and the seat is freed.
const EXPIRE: Duration = Duration::from_secs(5);

pub type RoomId = [u8; 16];

/// Room id on the wire and the E2E key, both from the token (the host never needs more).
pub fn room_id(token: &str) -> RoomId {
    Sha256::digest(format!("instscreen-voz-sala:{token}").as_bytes())[..16]
        .try_into()
        .unwrap()
}

pub fn room_key(token: &str) -> [u8; 32] {
    Sha256::digest(format!("instscreen-voz-chave:{token}").as_bytes()).into()
}

pub fn header(kind: u8, room: &RoomId) -> Vec<u8> {
    let mut p = Vec::with_capacity(HEADER + 64);
    p.push(VERSION);
    p.push(kind);
    p.extend_from_slice(room);
    p
}

/// Builds a v2 datagram binding the 18-byte header as AEAD AAD.
pub fn seal_packet(cipher: &Cipher, kind: u8, room: &RoomId, plain: &[u8]) -> Vec<u8> {
    let mut p = header(kind, room);
    let sealed = cipher.seal_aad(&p[..HEADER], plain);
    p.extend(sealed);
    p
}

/// Opens a v2 (AAD-bound) or legacy v1 encrypted datagram.
pub fn open_packet(cipher: &Cipher, pkt: &[u8]) -> Option<Vec<u8>> {
    if pkt.len() <= HEADER {
        return None;
    }
    match pkt[0] {
        VERSION => cipher.open_aad(&pkt[..HEADER], &pkt[HEADER..]),
        VERSION_V1 => cipher.open(&pkt[HEADER..]),
        _ => None,
    }
}

/// The invite: opens the server in a browser, and the app accepts the same link.
#[cfg(test)]
pub fn code(room: &Room) -> String {
    code_with_url(room, crate::relay::DEFAULT_VIEWER_URL)
}

pub fn code_with_url(room: &Room, viewer_url: &str) -> String {
    let base = if viewer_url.trim().is_empty() {
        crate::relay::DEFAULT_VIEWER_URL
    } else {
        viewer_url.trim()
    };
    let sep = if base.ends_with('/') { "" } else { "/" };
    format!("{base}{sep}servidor.html#s={}&t={}", room.id, room.token)
}

struct Member {
    addr: SocketAddr,
    seen: Instant,
    /// Known voice channel from HELLO: `None` = unknown (legacy/pre-hello), `Some(None)` = text only,
    /// `Some(Some(ch))` = in voice channel `ch`.
    vc: Option<Option<u32>>,
}

/// What `route_into` asks the socket loop to send without cloning the incoming packet.
pub enum RouteAction {
    None,
    /// Send the incoming packet slice `&pkt` as-is to every address in `out_addrs`.
    ForwardSelf,
    /// Send the freshly built `out_reply` (e.g. CHALLENGE) to `src`.
    ReplySrc,
}

/// The forwarding rules, without sockets (tested below).
pub struct Forwarder {
    room: RoomId,
    members: Vec<Member>,
    /// Keyed SipHash, random keys per run: the cookie is a MAC of the address.
    secret: RandomState,
}

impl Forwarder {
    pub fn new(room: RoomId) -> Self {
        Self {
            room,
            members: vec![],
            secret: RandomState::new(),
        }
    }

    fn cookie(&self, addr: SocketAddr) -> [u8; 8] {
        
        
        self.secret.hash_one(addr).to_le_bytes()
    }

    fn write_challenge(&self, ver: u8, src: SocketAddr, out: &mut Vec<u8>) {
        out.clear();
        out.push(ver);
        out.push(CHALLENGE);
        out.extend_from_slice(&self.room);
        out.extend_from_slice(&self.cookie(src));
    }

    /// Updates a joined member's voice channel so `VOICE` packets are only fanned out to peers
    /// in the same voice channel (saving massive host upload for text-only & multi-channel servers).
    pub fn set_vc(&mut self, addr: SocketAddr, vc: Option<u32>) {
        if let Some(m) = self.members.iter_mut().find(|m| m.addr == addr) {
            m.vc = Some(vc);
        }
    }

    /// Allocation-free routing into caller-owned scratch buffers. Also reports whether `src` is a
    /// registered member after processing, avoiding extra mutex acquisitions in `Host::run`.
    pub fn route_into(
        &mut self,
        now: Instant,
        src: SocketAddr,
        pkt: &[u8],
        out_addrs: &mut Vec<SocketAddr>,
        out_reply: &mut Vec<u8>,
    ) -> (RouteAction, bool) {
        out_addrs.clear();
        if pkt.len() < HEADER
            || pkt.len() > MAX_PACKET
            || !version_ok(pkt[0])
            || pkt[2..HEADER] != self.room
        {
            return (RouteAction::None, false);
        }
        let ver = pkt[0];
        let kind = pkt[1];
        if kind == PING {
            out_addrs.push(src);
            return (RouteAction::ForwardSelf, false);
        }
        let member = self.members.iter().position(|m| m.addr == src);
        if kind == JOIN {
            if pkt.len() != HEADER + 8 {
                return (RouteAction::None, member.is_some());
            }
            if pkt[HEADER..] != self.cookie(src) {
                self.write_challenge(ver, src, out_reply);
                return (RouteAction::ReplySrc, member.is_some());
            }
            match member {
                Some(i) => self.members[i].seen = now,
                None if self.members.len() < MAX_MEMBERS => self.members.push(Member {
                    addr: src,
                    seen: now,
                    vc: None,
                }),
                None => {}
            }
            return (RouteAction::None, true);
        }
        let Some(i) = member else {
            // Never answer with more bytes than were sent (no amplification).
            if kind == BYE || pkt.len() < HEADER + 8 {
                return (RouteAction::None, false);
            }
            self.write_challenge(ver, src, out_reply);
            return (RouteAction::ReplySrc, false);
        };
        self.members[i].seen = now;
        let sender_vc = self.members[i].vc;
        let action = match kind {
            ECHO => {
                out_addrs.push(src);
                RouteAction::ForwardSelf
            }
            VOICE => {
                // Only fan out voice to members in the same voice channel (or unknown/legacy).
                if sender_vc != Some(None) {
                    for m in &self.members {
                        if m.addr == src {
                            continue;
                        }
                        let match_vc = match (sender_vc, m.vc) {
                            (_, Some(None)) => false,
                            (Some(Some(sv)), Some(Some(mv))) => sv == mv,
                            _ => true,
                        };
                        if match_vc {
                            out_addrs.push(m.addr);
                        }
                    }
                }
                if out_addrs.is_empty() {
                    RouteAction::None
                } else {
                    RouteAction::ForwardSelf
                }
            }
            HELLO | BYE => {
                for m in &self.members {
                    if m.addr != src {
                        out_addrs.push(m.addr);
                    }
                }
                if out_addrs.is_empty() {
                    RouteAction::None
                } else {
                    RouteAction::ForwardSelf
                }
            }
            _ => RouteAction::None,
        };
        let still_member = if kind == BYE {
            self.members.remove(i);
            false
        } else {
            true
        };
        (action, still_member)
    }

    /// Where one datagram goes: (destination, bytes) pairs (convenience wrapper for tests).
    #[cfg(test)]
    pub fn route(
        &mut self,
        now: Instant,
        src: SocketAddr,
        pkt: &[u8],
    ) -> Vec<(SocketAddr, Vec<u8>)> {
        let mut addrs = Vec::new();
        let mut reply = Vec::new();
        match self.route_into(now, src, pkt, &mut addrs, &mut reply).0 {
            RouteAction::None => vec![],
            RouteAction::ForwardSelf => addrs.into_iter().map(|a| (a, pkt.to_vec())).collect(),
            RouteAction::ReplySrc => vec![(src, reply)],
        }
    }

    pub fn is_member(&self, addr: SocketAddr) -> bool {
        self.members.iter().any(|m| m.addr == addr)
    }

    pub fn members(&self) -> Vec<SocketAddr> {
        self.members.iter().map(|m| m.addr).collect()
    }

    pub fn remove(&mut self, addr: SocketAddr) {
        self.members.retain(|m| m.addr != addr);
    }

    pub fn expire(&mut self, now: Instant) {
        self.members.retain(|m| now.duration_since(m.seen) < EXPIRE);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.members.len()
    }
}

enum FileJob {
    Put {
        fid: crate::files::FileId,
        idx: u32,
        sealed: Vec<u8>,
    },
    Get {
        src: SocketAddr,
        fid: crate::files::FileId,
        idx: u32,
        count: u16,
    },
    Req {
        src: SocketAddr,
        req: serde_json::Value,
    },
}

/// A hosted server. Drop it to close it.
pub struct VoiceHost {
    pub room: Room,
    pub port: u16,
    viewer_url: String,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    _relay: Relay,
}

impl VoiceHost {
    pub fn start(
        port: u16,
        brokers: Vec<String>,
        community: Arc<Mutex<Community>>,
    ) -> Result<Self> {
        Self::start_with_url(
            port,
            brokers,
            crate::relay::DEFAULT_VIEWER_URL.to_string(),
            community,
        )
    }

    pub fn start_with_url(
        port: u16,
        brokers: Vec<String>,
        viewer_url: String,
        community: Arc<Mutex<Community>>,
    ) -> Result<Self> {
        let room = community.lock().unwrap().room();
        // IPv4 on a fixed port (so it can be forwarded on the router by hand), IPv6 on the same one.
        let last_port = port.saturating_add(9);
        let (v4, port) = (port..=last_port)
            .find_map(|p| UdpSocket::bind(("0.0.0.0", p)).ok().map(|s| (s, p)))
            .with_context(|| format!("nenhuma porta UDP livre entre {port} e {last_port}"))?;
        let mut sockets = vec![Arc::new(v4)];
        if let Ok(s) = UdpSocket::bind(("::", port)) {
            sockets.push(Arc::new(s));
        }
        let public = crate::stun::public_addr(&sockets[0], Duration::from_millis(700));
        let initial_cands = candidates(port, public);
        if initial_cands.is_empty() {
            bail!("nenhuma rede disponível");
        }
        let cands = Arc::new(Mutex::new(initial_cands));

        let rid = room_id(&room.token);
        let fwd = Arc::new(Mutex::new(Forwarder::new(rid)));
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = vec![];
        let key = room_key(&room.token);
        let cipher = Cipher::new(&key);
        let uids = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let (smute, banned) = {
            let c = community.lock().unwrap();
            (
                Arc::new(Mutex::new(c.smute.clone())),
                Arc::new(Mutex::new(c.banned.clone())),
            )
        };

        // Dedicated file worker so disk I/O (FPUT/FGET/fnew/fhave) never stalls 10 ms voice forwarding.
        let (file_tx, file_rx) = sync_channel::<FileJob>(512);
        {
            let (all, stop, cipher) = (sockets.clone(), stop.clone(), cipher.clone());
            threads.push(
                std::thread::Builder::new()
                    .name("instscreen-anexos-host".into())
                    .spawn(move || {
                        crate::prio::below_normal("Network");
                        let mut store = crate::files::Store::open();
                        let mut last_purge = Instant::now();
                        let send = |dst: SocketAddr, bytes: &[u8]| {
                            if let Some(s) = all.iter().find(|s| family(s) == dst.is_ipv4()) {
                                let _ = s.send_to(bytes, dst);
                            }
                        };
                        let reply = |dst: SocketAddr, v: &serde_json::Value| {
                            let p = seal_packet(&cipher, RES, &rid, v.to_string().as_bytes());
                            send(dst, &p);
                        };
                        while !stop.load(Relaxed) {
                            match file_rx.recv_timeout(Duration::from_millis(250)) {
                                Ok(FileJob::Put { fid, idx, sealed }) => {
                                    if let Some(st) = store.as_mut() {
                                        st.put_with(&cipher, fid, idx, &sealed);
                                    }
                                }
                                Ok(FileJob::Get {
                                    src,
                                    fid,
                                    idx,
                                    count,
                                }) => {
                                    let Some(st) = store.as_ref() else { continue };
                                    let got = st.get(&fid, idx, count);
                                    if got.is_empty() && !st.exists(&fid) {
                                        let id = crate::community::hex(&fid);
                                        reply(src, &serde_json::json!({ "op": "fgone", "id": id }));
                                        continue;
                                    }
                                    for (i, sealed) in got {
                                        let mut out = header(FDATA, &rid);
                                        out.extend_from_slice(&fid);
                                        out.extend(i.to_be_bytes());
                                        out.extend(sealed);
                                        send(src, &out);
                                    }
                                }
                                Ok(FileJob::Req { src, req }) => {
                                    if let Some(r) = store.as_mut().and_then(|st| st.handle(&req)) {
                                        reply(src, &r);
                                    }
                                }
                                Err(RecvTimeoutError::Timeout) => {}
                                Err(RecvTimeoutError::Disconnected) => break,
                            }
                            if last_purge.elapsed() >= Duration::from_secs(30) {
                                last_purge = Instant::now();
                                if let Some(st) = store.as_mut() {
                                    st.purge_now();
                                }
                            }
                        }
                    })?,
            );
        }

        for (i, s) in sockets.iter().enumerate() {
            let (s, all, fwd, stop, com) = (
                s.clone(),
                sockets.clone(),
                fwd.clone(),
                stop.clone(),
                community.clone(),
            );
            let host = Host {
                all,
                fwd,
                com,
                file_tx: file_tx.clone(),
                uids: uids.clone(),
                smute: smute.clone(),
                banned: banned.clone(),
                cipher: cipher.clone(),
                // One thread announces the server state, so members don't get it twice.
                announce: i == 0,
            };
            threads.push(
                std::thread::Builder::new()
                    .name("instscreen-voz-host".into())
                    .spawn(move || {
                        crate::prio::below_normal("Network");
                        host.run(&s, &stop);
                    })?,
            );
        }

        // Saves the history off the voice threads (at most once a second + on close),
        // and periodically refreshes STUN public IPv4 every 60 s so NAT rebinding stays healthy.
        {
            let (com, stop, cands, v4_sock) = (
                community.clone(),
                stop.clone(),
                cands.clone(),
                sockets[0].clone(),
            );
            threads.push(
                std::thread::Builder::new()
                    .name("instscreen-servidor-salva".into())
                    .spawn(move || {
                        let mut last_stun = Instant::now();
                        loop {
                            let last = stop.load(Relaxed);
                            let snap = {
                                let mut c = com.lock().unwrap();
                                std::mem::take(&mut c.dirty).then(|| c.clone())
                            };
                            if let Some(c) = snap {
                                c.save_owned(); // the voice threads never wait on the disk (no double clone)
                            }
                            if last {
                                break;
                            }
                            if last_stun.elapsed() >= Duration::from_secs(60) {
                                last_stun = Instant::now();
                                if let Some(pub_v4) =
                                    crate::stun::public_addr(&v4_sock, Duration::from_millis(500))
                                {
                                    let updated = candidates(port, Some(pub_v4));
                                    if !updated.is_empty() {
                                        *cands.lock().unwrap() = updated;
                                    }
                                }
                            }
                            for _ in 0..10 {
                                if stop.load(Relaxed) {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(100));
                            }
                        }
                    })?,
            );
        }

        let web_active = Arc::new(AtomicUsize::new(0));
        let invite = code_with_url(&room, &viewer_url);
        let handler: crate::relay::Handler = {
            let (token, sockets, room, invite, cands, stop, web_active) = (
                room.token.clone(),
                sockets.clone(),
                rid,
                invite,
                cands.clone(),
                stop.clone(),
                web_active,
            );
            let local = SocketAddr::from(([127, 0, 0, 1], port));
            Arc::new(move |body: &str| {
                let Ok(req) = serde_json::from_str::<serde_json::Value>(body) else {
                    return (400, r#"{"error":"pedido inválido"}"#.into());
                };
                if !crate::signal::token_eq(req["t"].as_str().unwrap_or(""), &token) {
                    return (403, r#"{"error":"Código de sala inválido."}"#.into());
                }
                // A browser: WebRTC offer, served by a bridge client inside this app.
                if req["sdp"].is_object() {
                    return match crate::web_bridge::accept(
                        &req["sdp"],
                        invite.clone(),
                        local,
                        stop.clone(),
                        web_active.clone(),
                    ) {
                        Ok(answer) => (200, format!(r#"{{"answer":{answer}}}"#)),
                        Err(e) => (
                            409,
                            serde_json::json!({ "error": format!("{e:#}") }).to_string(),
                        ),
                    };
                }
                // Open our NAT toward the friend: their JOINs can come in after this.
                let mut punch = header(PING, &room);
                punch.extend_from_slice(&[0; 8]);
                for a in parse_addrs(&req["addrs"]) {
                    if let Some(s) = sockets.iter().find(|s| family(s) == a.is_ipv4()) {
                        for _ in 0..3 {
                            let _ = s.send_to(&punch, a);
                        }
                    }
                }
                let list = cands.lock().unwrap().clone();
                (200, serde_json::json!({ "addrs": list }).to_string())
            })
        };
        let relay = Relay::start(
            RelayConfig {
                brokers,
                viewer_url: viewer_url.clone(),
            },
            &room,
            handler,
        )?;
        Ok(Self {
            room,
            port,
            viewer_url,
            stop,
            threads,
            _relay: relay,
        })
    }

    pub fn code(&self) -> String {
        code_with_url(&self.room, &self.viewer_url)
    }

    /// Where the host's own app joins its room.
    pub fn local_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }
}

impl Drop for VoiceHost {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn family(s: &UdpSocket) -> bool {
    s.local_addr().map(|a| a.is_ipv4()).unwrap_or(true)
}

struct Host {
    all: Vec<Arc<UdpSocket>>,
    fwd: Arc<Mutex<Forwarder>>,
    com: Arc<Mutex<Community>>,
    /// Dedicated disk worker queue for attachments.
    file_tx: SyncSender<FileJob>,
    /// The id each member's address signed in with (from the `auth` in its requests).
    uids: Arc<Mutex<std::collections::HashMap<SocketAddr, String>>>,
    /// Server-muted & banned ids (copies of community's, so voice never waits on history lock).
    smute: Arc<Mutex<Vec<String>>>,
    banned: Arc<Mutex<Vec<String>>>,
    cipher: Cipher,
    announce: bool,
}

impl Host {
    fn send(&self, dst: SocketAddr, bytes: &[u8]) {
        if let Some(s) = self.all.iter().find(|s| family(s) == dst.is_ipv4()) {
            let _ = s.send_to(bytes, dst);
        }
    }

    fn reply(&self, dst: &[SocketAddr], v: &serde_json::Value) {
        let room = self.fwd.lock().unwrap().room;
        let p = seal_packet(&self.cipher, RES, &room, v.to_string().as_bytes());
        for d in dst {
            self.send(*d, &p);
        }
    }

    fn run(&self, sock: &UdpSocket, stop: &AtomicBool) {
        let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
        let mut buf = [0u8; 2048];
        let mut out_addrs: Vec<SocketAddr> = Vec::with_capacity(MAX_MEMBERS);
        let mut out_reply: Vec<u8> = Vec::with_capacity(HEADER + 16);
        let mut sweep = Instant::now();
        while !stop.load(Relaxed) {
            // Errors include Windows' ICMP "port unreachable" (WSAECONNRESET) after a peer leaves: keep going.
            if let Ok((n, src)) = sock.recv_from(&mut buf) {
                let pkt = &buf[..n];
                let mut hello_vc: Option<Option<u32>> = None;
                let (action, is_mem) = {
                    let mut fwd = self.fwd.lock().unwrap();
                    let was_mem = fwd.is_member(src);
                    // Only filter joined members: unregistered addresses still reach Forwarder::route_into
                    // so expired seats receive CHALLENGE and self-heal.
                    if was_mem && self.inspect_drop(src, pkt, &mut hello_vc) {
                        continue;
                    }
                    if let Some(vc) = hello_vc {
                        fwd.set_vc(src, vc);
                    }
                    fwd.route_into(Instant::now(), src, pkt, &mut out_addrs, &mut out_reply)
                };
                match action {
                    RouteAction::None => {}
                    RouteAction::ForwardSelf => {
                        for &dst in &out_addrs {
                            self.send(dst, pkt);
                        }
                    }
                    RouteAction::ReplySrc => self.send(src, &out_reply),
                }
                if is_mem && pkt.len() > HEADER {
                    match pkt[1] {
                        REQ => self.request(src, pkt),
                        FPUT | FGET => self.file(src, pkt[1], &pkt[HEADER..]),
                        _ => {}
                    }
                }
            }
            if sweep.elapsed() >= Duration::from_secs(1) {
                sweep = Instant::now();
                let members = {
                    let mut f = self.fwd.lock().unwrap();
                    f.expire(sweep);
                    f.members()
                };
                self.uids.lock().unwrap().retain(|a, _| members.contains(a));
                if self.announce {
                    let info = self.com.lock().unwrap().info();
                    self.reply(&members, &info);
                }
            }
        }
    }

    fn request(&self, src: SocketAddr, pkt: &[u8]) {
        let Some(req) = open_packet(&self.cipher, pkt)
            .and_then(|p| serde_json::from_slice::<serde_json::Value>(&p).ok())
        else {
            return;
        };
        if matches!(req["op"].as_str(), Some("fnew" | "fhave")) {
            let _ = self.file_tx.try_send(FileJob::Req { src, req });
            return;
        }
        if let Some(a) = req["auth"].as_str().filter(|a| a.len() >= 16) {
            let u = crate::community::uid(a);
            let mut map = self.uids.lock().unwrap();
            // Bind uid once per socket address; reject spoofing another uid from the same address.
            match map.get(&src) {
                Some(existing) if existing != &u => return,
                None => {
                    map.insert(src, u);
                }
                Some(_) => {}
            }
        }
        let replies = {
            let mut c = self.com.lock().unwrap();
            let r = c.handle(&req);
            *self.smute.lock().unwrap() = c.smute.clone();
            *self.banned.lock().unwrap() = c.banned.clone();
            r
        };
        for (to, v) in replies {
            let evict = matches!(v["op"].as_str(), Some("kicked" | "banned"));
            let dst = match to {
                To::All => self.fwd.lock().unwrap().members(),
                To::Me => vec![src],
                To::Uid(u) => {
                    let ids = self.uids.lock().unwrap();
                    self.fwd
                        .lock()
                        .unwrap()
                        .members()
                        .into_iter()
                        .filter(|a| ids.get(a) == Some(&u))
                        .collect()
                }
            };
            self.reply(&dst, &v);
            if evict {
                let mut f = self.fwd.lock().unwrap();
                let mut ids = self.uids.lock().unwrap();
                for a in dst {
                    f.remove(a);
                    ids.remove(&a);
                }
            }
        }
    }

    /// Presence must carry the id its sender signed in with; unauthenticated, server-muted,
    /// or banned members' voice goes nowhere. Also extracts the member's voice channel from
    /// authenticated HELLO packets for channel-scoped voice forwarding.
    fn inspect_drop(&self, src: SocketAddr, pkt: &[u8], hello_vc: &mut Option<Option<u32>>) -> bool {
        if pkt.len() < HEADER || !matches!(pkt[1], HELLO | VOICE) {
            return false;
        }
        let id = self.uids.lock().unwrap().get(&src).cloned();
        if let Some(u) = &id
            && self.banned.lock().unwrap().contains(u)
        {
            return true;
        }
        if pkt[1] == VOICE {
            return match id {
                None => true, // must sign in via `hi` before sending voice
                Some(u) => self.smute.lock().unwrap().contains(&u),
            };
        }
        if let Some(j) = open_packet(&self.cipher, pkt)
            .filter(|p| p.len() > 4)
            .and_then(|p| serde_json::from_slice::<serde_json::Value>(&p[4..]).ok())
        {
            let claimed = j["uid"].as_str();
            if claimed.is_some() && claimed != id.as_deref() {
                return true;
            }
            *hello_vc = Some(j["vc"].as_u64().map(|c| c as u32));
        }
        false
    }
}

impl Host {
    /// Queues an attachment chunk store (FPUT) or read (FGET) on the dedicated disk worker.
    fn file(&self, src: SocketAddr, kind: u8, p: &[u8]) {
        let Some((fid, idx)) = crate::files::parse_id(p) else {
            return;
        };
        if kind == FPUT {
            let _ = self.file_tx.try_send(FileJob::Put {
                fid,
                idx,
                sealed: p[12..].to_vec(),
            });
            return;
        }
        let count = p
            .get(12..14)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .unwrap_or(1);
        let _ = self.file_tx.try_send(FileJob::Get {
            src,
            fid,
            idx,
            count,
        });
    }
}

/// Addresses friends can try, best first: LAN, global IPv6, public IPv4 (from STUN).
pub fn candidates(port: u16, public_v4: Option<SocketAddr>) -> Vec<String> {
    let mut out: Vec<String> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip) if ip.is_private() => Some(SocketAddr::from((ip, port)).to_string()),
            IpAddr::V6(ip) if (ip.segments()[0] & 0xe000) == 0x2000 => {
                Some(SocketAddr::from((ip, port)).to_string())
            }
            _ => None,
        })
        .collect();
    out.extend(public_v4.map(|a| a.to_string()));
    out.dedup();
    out
}

/// At most 8 addresses from a JSON list; junk is skipped.
pub fn parse_addrs(v: &serde_json::Value) -> Vec<SocketAddr> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str()?.parse().ok())
                .take(8)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(kind: u8, room: &RoomId, payload: &[u8]) -> Vec<u8> {
        let mut p = header(kind, room);
        p.extend_from_slice(payload);
        p
    }

    fn join(f: &mut Forwarder, now: Instant, addr: SocketAddr) {
        let room = f.room;
        let out = f.route(now, addr, &pkt(JOIN, &room, &[0; 8]));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1[1], CHALLENGE);
        assert_eq!(out[0].1.len(), HEADER + 8); // never bigger than the request
        let cookie = out[0].1[HEADER..].to_vec();
        assert!(f.route(now, addr, &pkt(JOIN, &room, &cookie)).is_empty());
    }

    #[test]
    fn forwards_only_to_joined_members() {
        let room = room_id("tok");
        let mut f = Forwarder::new(room);
        let now = Instant::now();
        let (a, b, x): (SocketAddr, SocketAddr, SocketAddr) = (
            "1.1.1.1:1".parse().unwrap(),
            "[2001:db8::2]:2".parse().unwrap(),
            "9.9.9.9:9".parse().unwrap(),
        );
        join(&mut f, now, a);
        join(&mut f, now, b);
        let voice = pkt(VOICE, &room, &[42; 60]);
        assert_eq!(f.route(now, a, &voice), vec![(b, voice.clone())]);
        // A stranger (or a spoofed source) only gets a small challenge; nothing is forwarded.
        let out = f.route(now, x, &pkt(VOICE, &room, &[1; 60]));
        assert_eq!((out.len(), out[0].0, out[0].1[1]), (1, x, CHALLENGE));
        assert_eq!(
            f.route(now, x, &pkt(JOIN, &room, &[1; 8]))[0].1[1],
            CHALLENGE
        ); // wrong cookie
        assert_eq!(f.len(), 2);
        // Other rooms and junk are ignored.
        assert!(
            f.route(now, a, &pkt(VOICE, &room_id("outra"), &[0; 60]))
                .is_empty()
        );
        assert!(f.route(now, a, &[1, 2, 3]).is_empty());
        assert!(f.route(now, a, &pkt(VOICE, &room, &[0; 1500])).is_empty());
        // Echo and ping go back to the sender only.
        let e = pkt(ECHO, &room, &[5; 30]);
        assert_eq!(f.route(now, a, &e), vec![(a, e)]);
        let p = pkt(PING, &room, &[0; 8]);
        assert_eq!(f.route(now, x, &p), vec![(x, p)]);
        // BYE is forwarded and frees the seat.
        let bye = pkt(BYE, &room, &[3; 40]);
        assert_eq!(f.route(now, a, &bye), vec![(b, bye)]);
        assert!(f.route(now, b, &voice).is_empty());
        assert_eq!(f.len(), 1);
        f.expire(now + EXPIRE);
        assert_eq!(f.len(), 0);
    }

    #[test]
    fn voice_forwarded_only_within_same_channel() {
        let room = room_id("tok");
        let mut f = Forwarder::new(room);
        let now = Instant::now();
        let (a, b, c, text_only): (SocketAddr, SocketAddr, SocketAddr, SocketAddr) = (
            "1.1.1.1:1".parse().unwrap(),
            "2.2.2.2:2".parse().unwrap(),
            "3.3.3.3:3".parse().unwrap(),
            "4.4.4.4:4".parse().unwrap(),
        );
        for x in [a, b, c, text_only] {
            join(&mut f, now, x);
        }
        f.set_vc(a, Some(2));
        f.set_vc(b, Some(2));
        f.set_vc(c, Some(3));
        f.set_vc(text_only, None);
        let voice = pkt(VOICE, &room, &[42; 60]);
        let dsts: Vec<SocketAddr> = f.route(now, a, &voice).into_iter().map(|(d, _)| d).collect();
        assert_eq!(dsts, vec![b]);
        // Text-only user's HELLO still reaches everyone.
        let hello = pkt(HELLO, &room, &[9; 30]);
        assert_eq!(f.route(now, text_only, &hello).len(), 3);
    }

    #[test]
    fn addrs_and_code() {
        let v = serde_json::json!(["1.2.3.4:5", "lixo", 7, "[::1]:9"]);
        assert_eq!(parse_addrs(&v).len(), 2);
        let room = Room {
            id: "abc".into(),
            token: "xyz".into(),
        };
        let invite = code(&room);
        assert_eq!(
            invite,
            "https://instscreen.com.br/servidor.html#s=abc&t=xyz"
        );
        assert_eq!(
            code_with_url(&room, ""),
            "https://instscreen.com.br/servidor.html#s=abc&t=xyz"
        );
        match crate::viewer::parse_link(&invite).unwrap() {
            crate::viewer::Link::Internet { room, token } => {
                assert_eq!((room, token), ("abc".into(), "xyz".into()))
            }
            l => panic!("{l:?}"),
        }
    }

    #[test]
    fn v2_header_aad_rejects_kind_tampering_and_accepts_v1() {
        let room = room_id("secret-token");
        let cipher = Cipher::new(&room_key("secret-token"));
        let mut p = seal_packet(&cipher, VOICE, &room, b"audio-bytes");
        assert_eq!(p[0], VERSION);
        assert_eq!(open_packet(&cipher, &p).as_deref(), Some(&b"audio-bytes"[..]));
        // Changing packet kind (VOICE -> HELLO) must fail AEAD authentication.
        p[1] = HELLO;
        assert!(open_packet(&cipher, &p).is_none());
        // Legacy v1 packet still opens for backwards compatibility.
        let mut v1 = vec![VERSION_V1, VOICE];
        v1.extend_from_slice(&room);
        v1.extend(cipher.seal(b"legacy"));
        assert_eq!(open_packet(&cipher, &v1).as_deref(), Some(&b"legacy"[..]));
    }
}
