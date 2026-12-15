//! Upload speed check: POSTs a few MB to Cloudflare's public speed-test endpoint (no account,
//! no personal data — only random bytes). Used to size the per-viewer bitrate (D6).
//!
//! Also owns the bounded, in-process UPnP-IGD and NAT-PMP/PCP port mapping used by ICE
//! gathering on the Internet route. No third-party router crate is required: the wire
//! protocols are small and keeping them here makes them testable against a loopback router
//! and keeps both Windows and Linux builds on the same dependency graph.

use anyhow::{Context, Result, bail};
use chunked_transfer::Decoder as ChunkedDecoder;
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event as XmlEvent;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{
    AtomicBool, AtomicU16, AtomicU64, Ordering::AcqRel, Ordering::Acquire, Ordering::Relaxed,
    Ordering::Release,
};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const HOST: &str = "speed.cloudflare.com";
const BYTES: usize = 8 * 1024 * 1024;

/// Lifetime requested for every port mapping. Renewed in the background while the session owns
/// the mapping, and explicitly removed when the guard is dropped (close, error or cancellation).
pub(crate) const MAPPING_LEASE: Duration = Duration::from_secs(3600);
/// Total budget for router discovery + mapping on one socket. The STUN fallback has its own
/// bounded budget and only runs when no valid mapping was obtained. This explicit
/// deadline covers the fast NAT-PMP/PCP probes, the full SSDP MX window and the
/// separate HTTP control budget even when the gateway never answers.
pub(crate) const MAPPING_TIMEOUT: Duration = Duration::from_millis(3500);
/// Longest a single UDP protocol reply (NAT-PMP/PCP) or SOAP step may wait.
const PROTOCOL_STEP_TIMEOUT: Duration = Duration::from_millis(250);
/// SSDP M-SEARCH advertises `MX: 1`, so discovery must allow at least one full second
/// after the quick NAT-PMP/PCP probes.
const SSDP_WINDOW: Duration = Duration::from_secs(1);
/// Separate budget reserved for UPnP description/SOAP HTTP control exchanges.
const UPNP_HTTP_BUDGET: Duration = Duration::from_secs(2);
/// Minimum delay between PCP retries/renewals (RFC 6887).
const PCP_MIN_RETRY: Duration = Duration::from_secs(4);
/// At most one initial external port plus three alternatives on UPnP error 718.
const MAX_UPNP_PORT_ATTEMPTS: u16 = 4;
const RELEASE_TIMEOUT: Duration = Duration::from_millis(180);
const MAX_HTTP_BYTES: usize = 256 * 1024;
const NAT_PMP_PORT: u16 = 5351;
const SSDP_ADDR: &str = "239.255.255.250:1900";

pub fn measure_upload_mbps() -> Result<f32> {
    let addrs: Vec<_> = (HOST, 443)
        .to_socket_addrs()
        .context("sem internet")?
        .collect();
    let mut tcp = None;
    for a in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&a, Duration::from_secs(5)) {
            tcp = Some(s);
            break;
        }
    }
    let tcp = tcp.context("sem internet")?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut tls = native_tls::TlsConnector::new()?.connect(HOST, tcp)?;
    let head = format!(
        "POST /__up HTTP/1.1\r\nHost: {HOST}\r\nUser-Agent: instscreen\r\nContent-Type: application/octet-stream\r\nContent-Length: {BYTES}\r\nConnection: close\r\n\r\n"
    );
    tls.write_all(head.as_bytes())?;
    let chunk = vec![0x5au8; 64 * 1024];
    let start = Instant::now();
    let mut sent = 0;
    while sent < BYTES {
        let n = chunk.len().min(BYTES - sent);
        tls.write_all(&chunk[..n])?;
        sent += n;
    }
    tls.flush()?;
    // The server answers once it received everything: that's our end time.
    let mut first = [0u8; 12];
    tls.read_exact(&mut first)?;
    let secs = start.elapsed().as_secs_f32();
    if !first.starts_with(b"HTTP/1.1 2") && !first.starts_with(b"HTTP/1.0 2") {
        bail!("resposta inesperada do teste de velocidade");
    }
    Ok(BYTES as f32 * 8.0 / 1e6 / secs.max(0.01))
}

/// One active router mapping. Implementations are idempotent enough to be called from the
/// renewal thread and then once from `Drop` after the thread is joined.
pub(crate) trait MappingBackend: Send + Sync {
    /// Refresh the mapping keeping the same external port. Returns whether the router accepted.
    fn renew(&self) -> bool;
    /// Remove/release the mapping. Best effort and bounded.
    fn release(&self);
    /// Delay before the next renewal attempt. `None` stops renewing permanently
    /// (for example after the granted endpoint changed and the lease was cleaned).
    fn renewal_delay(&self, fallback: Duration) -> Option<Duration> {
        Some(fallback)
    }
}

/// RAII owner of a port mapping. Keeps the mapping alive (renewal thread) while the ICE session
/// uses it, and releases it on every exit path via `Drop`.
type StopSignal = Arc<(Mutex<bool>, Condvar)>;

pub(crate) struct PortMappingGuard {
    external: SocketAddr,
    protocol: &'static str,
    backend: Arc<dyn MappingBackend>,
    stop: Option<(StopSignal, JoinHandle<()>)>,
}

impl PortMappingGuard {
    /// Builds a guard only for a public external address; a non-routable/private address is
    /// discarded and the freshly created router mapping is immediately released.
    pub(crate) fn from_backend(
        external: SocketAddr,
        protocol: &'static str,
        backend: Arc<dyn MappingBackend>,
        lease: Duration,
    ) -> Option<Self> {
        if !crate::stun::is_public_ip(external.ip()) {
            backend.release();
            return None;
        }
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let interval = lease
            .checked_div(2)
            .unwrap_or(lease)
            .max(Duration::from_millis(50));
        let initial_wait = backend.renewal_delay(interval).unwrap_or(interval);
        let thread_backend = backend.clone();
        let thread_stop = stop.clone();
        let handle = std::thread::Builder::new()
            .name("instscreen-portmap".into())
            .spawn(move || {
                let (lock, cv) = &*thread_stop;
                let mut wait = initial_wait.max(Duration::from_millis(1));
                loop {
                    let mut stopped = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                    if *stopped {
                        break;
                    }
                    let (next, _) = match cv.wait_timeout(stopped, wait) {
                        Ok(v) => v,
                        Err(_) => return,
                    };
                    stopped = next;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    let renewed = thread_backend.renew();
                    let next_delay = if renewed {
                        thread_backend.renewal_delay(interval)
                    } else {
                        let backoff = wait
                            .min(Duration::from_secs(30))
                            .max(Duration::from_millis(100));
                        thread_backend.renewal_delay(backoff)
                    };
                    let Some(next_delay) = next_delay else {
                        break;
                    };
                    wait = next_delay.max(Duration::from_millis(1));
                }
            })
            .ok();
        Some(Self {
            external,
            protocol,
            backend,
            stop: handle.map(|h| (stop, h)),
        })
    }

    pub(crate) fn external(&self) -> SocketAddr {
        self.external
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn protocol(&self) -> &'static str {
        self.protocol
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn renew_now(&self) -> bool {
        self.backend.renew()
    }
}

impl Drop for PortMappingGuard {
    fn drop(&mut self) {
        if let Some((stop, handle)) = self.stop.take() {
            if let Ok(mut stopped) = stop.0.lock() {
                *stopped = true;
            }
            stop.1.notify_all();
            let _ = handle.join();
        }
        self.backend.release();
    }
}

/// Maps the ICE UDP socket's local port on the router that serves its interface.
/// Returns `None` on an IPv6/public socket, missing gateway, unsupported router or invalid result.
pub(crate) fn map_udp_port(local: SocketAddr, timeout: Duration) -> Option<PortMappingGuard> {
    let IpAddr::V4(local_ip) = local.ip() else {
        return None;
    };
    let gateway = default_gateway_v4(local_ip)?;
    map_udp_port_via_gateway(local, gateway, timeout)
}

fn is_transient_socket_error(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::WouldBlock
            | ErrorKind::TimedOut
            | ErrorKind::Interrupted
            | ErrorKind::ConnectionReset
    )
}

fn lease_renewal_interval(lifetime_secs: u32) -> Duration {
    let lifetime = Duration::from_secs(u64::from(lifetime_secs.max(1)));
    lifetime
        .checked_div(2)
        .unwrap_or(lifetime)
        .max(Duration::from_millis(50))
}

fn pcp_renewal_interval(lifetime_secs: u32) -> Duration {
    lease_renewal_interval(lifetime_secs).max(PCP_MIN_RETRY)
}

/// Tries NAT-PMP, PCP and UPnP-IGD sequentially inside one explicit deadline.
/// The quick NAT-PMP/PCP probes never compete for the same lease; UPnP gets a
/// full SSDP MX window plus separate HTTP control time from the remaining budget.
fn map_udp_port_via_gateway(
    local: SocketAddr,
    gateway: Ipv4Addr,
    timeout: Duration,
) -> Option<PortMappingGuard> {
    let deadline = Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let pmp_gateway = SocketAddr::new(IpAddr::V4(gateway), NAT_PMP_PORT);
    let pmp_timeout = PROTOCOL_STEP_TIMEOUT.min(remaining());
    if !pmp_timeout.is_zero()
        && let Some(g) = nat_pmp_map(local, pmp_gateway, pmp_timeout)
    {
        return Some(g);
    }
    let pcp_timeout = PROTOCOL_STEP_TIMEOUT.min(remaining());
    if !pcp_timeout.is_zero()
        && let Some(g) = pcp_map(local, pmp_gateway, pcp_timeout)
    {
        return Some(g);
    }
    let rem = remaining();
    if rem.is_zero() {
        return None;
    }
    upnp_map(local, gateway, rem)
}

/// Resolves the IPv4 default gateway for the interface that owns `local`.
#[cfg(target_os = "linux")]
fn default_gateway_v4(local: Ipv4Addr) -> Option<Ipv4Addr> {
    let target = IpAddr::V4(local);
    let iface = if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find(|i| i.ip() == target)?
        .name;
    let table = std::fs::read_to_string("/proc/net/route").ok()?;
    let mut best: Option<(u32, Ipv4Addr)> = None;
    for line in table.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 || cols[0] != iface {
            continue;
        }
        let Ok(dest) = u32::from_str_radix(cols[1], 16) else {
            continue;
        };
        let Ok(flags) = u32::from_str_radix(cols[3], 16) else {
            continue;
        };
        let Ok(metric) = cols[6].parse::<u32>() else {
            continue;
        };
        if dest != 0 || (flags & 0x3) != 0x3 {
            continue;
        }
        let Ok(gw) = u32::from_str_radix(cols[2], 16) else {
            continue;
        };
        let ip = Ipv4Addr::from(gw.to_le_bytes());
        if ip.is_unspecified() || ip.is_loopback() {
            continue;
        }
        if best.is_none_or(|(m, _)| metric < m) {
            best = Some((metric, ip));
        }
    }
    best.map(|(_, ip)| ip)
}

#[cfg(windows)]
fn default_gateway_v4(local: Ipv4Addr) -> Option<Ipv4Addr> {
    #[repr(C)]
    struct MibIpForwardRow {
        fields: [u32; 14],
    }
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetBestRoute(
            dw_dest_addr: u32,
            dw_source_addr: u32,
            p_best_route: *mut MibIpForwardRow,
        ) -> u32;
    }
    let mut row = MibIpForwardRow { fields: [0; 14] };
    // The source address is passed in network byte order, matching SOCKADDR_IN.sin_addr.
    let src = u32::from_ne_bytes(local.octets());
    // SAFETY: `row` is a valid writable MIB_IPFORWARDROW; GetBestRoute only writes to it.
    let ret = unsafe { GetBestRoute(0, src, &mut row) };
    if ret != 0 {
        return None;
    }
    // dwForwardNextHop is field index 3 and is stored in network byte order.
    let next_hop = Ipv4Addr::from(row.fields[3].to_ne_bytes());
    (!next_hop.is_unspecified() && !next_hop.is_loopback()).then_some(next_hop)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn default_gateway_v4(_local: Ipv4Addr) -> Option<Ipv4Addr> {
    None
}

// ---------------------------------------------------------------------------
// NAT-PMP (RFC 6886)

struct NatPmpBackend {
    local: SocketAddr,
    gateway: SocketAddr,
    external_port: AtomicU16,
    timeout: Duration,
    stopped: AtomicBool,
    next_delay_ms: AtomicU64,
}

impl NatPmpBackend {
    fn exchange(&self, request: &[u8], timeout: Duration) -> Option<Vec<u8>> {
        let sock = UdpSocket::bind(SocketAddr::new(self.local.ip(), 0)).ok()?;
        let _ = sock.set_read_timeout(Some(timeout.max(Duration::from_millis(1))));
        let _ = sock.send_to(request, self.gateway);
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 512];
        while Instant::now() < deadline {
            let rem = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            let _ = sock.set_read_timeout(Some(rem));
            match sock.recv_from(&mut buf) {
                Ok((n, src)) => {
                    if src.ip() != self.gateway.ip() {
                        continue;
                    }
                    return Some(buf[..n].to_vec());
                }
                Err(e) if is_transient_socket_error(e.kind()) => continue,
                Err(_) => break,
            }
        }
        None
    }

    fn note_success(&self, lifetime_secs: u32) {
        let delay = lease_renewal_interval(lifetime_secs);
        self.next_delay_ms
            .store(delay.as_millis().min(u128::from(u64::MAX)) as u64, Relaxed);
    }

    fn note_failure(&self) {
        self.next_delay_ms.store(0, Relaxed);
    }

    fn cleanup_and_stop(&self) {
        if !self.stopped.swap(true, AcqRel) {
            self.delete_mapping();
        }
    }

    fn send_map(&self, external_port: u16, lifetime_secs: u32) -> bool {
        if self.stopped.load(Acquire) {
            return false;
        }
        let mut req = [0u8; 12];
        req[1] = 1; // UDP mapping opcode
        let internal = self.local.port();
        req[4..6].copy_from_slice(&internal.to_be_bytes());
        req[6..8].copy_from_slice(&external_port.to_be_bytes());
        req[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());
        let Some(resp) = self.exchange(&req, self.timeout) else {
            self.note_failure();
            return false;
        };
        if resp.len() < 16 || resp[0] != 0 || resp[1] != 129 {
            self.note_failure();
            return false;
        }
        let result = u16::from_be_bytes([resp[2], resp[3]]);
        if result != 0 {
            self.note_failure();
            return false;
        }
        let internal_resp = u16::from_be_bytes([resp[8], resp[9]]);
        let external_resp = u16::from_be_bytes([resp[10], resp[11]]);
        let lifetime_resp = u32::from_be_bytes([resp[12], resp[13], resp[14], resp[15]]);
        if internal_resp != internal {
            self.note_failure();
            return false;
        }
        if external_resp != external_port || lifetime_resp == 0 {
            // The granted endpoint changed (the SDP is now stale) or the
            // router dropped the lease. Clean our mapping once and stop
            // renewing instead of recreating it in a loop.
            self.cleanup_and_stop();
            return false;
        }
        self.note_success(lifetime_resp);
        true
    }

    fn delete_mapping(&self) {
        let mut req = [0u8; 12];
        req[1] = 1;
        let internal = self.local.port();
        req[4..6].copy_from_slice(&internal.to_be_bytes());
        // RFC 6886 §3.4: external port 0 and lifetime 0 delete the mapping
        // for this internal port/protocol while keeping the internal port.
        req[6..8].copy_from_slice(&0u16.to_be_bytes());
        req[8..12].copy_from_slice(&0u32.to_be_bytes());
        let _ = self.exchange(&req, self.timeout.min(RELEASE_TIMEOUT));
    }
}

impl MappingBackend for NatPmpBackend {
    fn renew(&self) -> bool {
        self.send_map(
            self.external_port.load(Relaxed),
            MAPPING_LEASE.as_secs() as u32,
        )
    }

    fn release(&self) {
        if !self.stopped.swap(true, AcqRel) {
            self.delete_mapping();
        }
    }

    fn renewal_delay(&self, fallback: Duration) -> Option<Duration> {
        if self.stopped.load(Acquire) {
            return None;
        }
        let ms = self.next_delay_ms.load(Relaxed);
        if ms > 0 {
            Some(Duration::from_millis(ms))
        } else {
            Some(fallback)
        }
    }
}

fn nat_pmp_external_ip(
    local: SocketAddr,
    gateway: SocketAddr,
    timeout: Duration,
) -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind(SocketAddr::new(local.ip(), 0)).ok()?;
    // External Address request: version 0, opcode 0 (exactly two bytes).
    let req = [0u8, 0];
    let _ = sock.send_to(&req, gateway);
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 512];
    while Instant::now() < deadline {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let _ = sock.set_read_timeout(Some(rem));
        match sock.recv_from(&mut buf) {
            Ok((n, src)) if src.ip() == gateway.ip() && n >= 12 => {
                if buf[0] == 0 && buf[1] == 128 && u16::from_be_bytes([buf[2], buf[3]]) == 0 {
                    return Some(Ipv4Addr::new(buf[8], buf[9], buf[10], buf[11]));
                }
                return None;
            }
            Ok(_) => continue,
            Err(e) if is_transient_socket_error(e.kind()) => continue,
            Err(_) => break,
        }
    }
    None
}

/// NAT-PMP mapping with an explicit gateway (also used by deterministic router tests).
pub(crate) fn nat_pmp_map(
    local: SocketAddr,
    gateway: SocketAddr,
    timeout: Duration,
) -> Option<PortMappingGuard> {
    if !local.is_ipv4() {
        return None;
    }
    let sock = UdpSocket::bind(SocketAddr::new(local.ip(), 0)).ok()?;
    let mut req = [0u8; 12];
    req[1] = 1;
    req[4..6].copy_from_slice(&local.port().to_be_bytes());
    req[6..8].copy_from_slice(&local.port().to_be_bytes());
    req[8..12].copy_from_slice(&(MAPPING_LEASE.as_secs() as u32).to_be_bytes());
    let _ = sock.set_read_timeout(Some(timeout.max(Duration::from_millis(1))));
    let _ = sock.send_to(&req, gateway);
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 512];
    let mut mapped = None;
    while Instant::now() < deadline {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let _ = sock.set_read_timeout(Some(rem));
        match sock.recv_from(&mut buf) {
            Ok((n, src)) if src.ip() == gateway.ip() && n >= 16 => {
                if buf[0] == 0 && buf[1] == 129 {
                    let result = u16::from_be_bytes([buf[2], buf[3]]);
                    if result != 0 {
                        return None;
                    }
                    let internal = u16::from_be_bytes([buf[8], buf[9]]);
                    let external = u16::from_be_bytes([buf[10], buf[11]]);
                    let lifetime = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
                    if internal == local.port() && external != 0 && lifetime > 0 {
                        mapped = Some((external, lifetime));
                        break;
                    }
                    let mut del = [0u8; 12];
                    del[1] = 1;
                    del[4..6].copy_from_slice(&local.port().to_be_bytes());
                    let _ = sock.send_to(&del, gateway);
                    return None;
                }
            }
            Ok(_) => continue,
            Err(e) if is_transient_socket_error(e.kind()) => continue,
            Err(_) => break,
        }
    }
    let (external_port, lifetime_secs) = mapped?;
    let backend = Arc::new(NatPmpBackend {
        local,
        gateway,
        external_port: AtomicU16::new(external_port),
        timeout: timeout.min(PROTOCOL_STEP_TIMEOUT),
        stopped: AtomicBool::new(false),
        next_delay_ms: AtomicU64::new(
            lease_renewal_interval(lifetime_secs)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        ),
    });
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        backend.release();
        return None;
    }
    let Some(ip) = nat_pmp_external_ip(local, gateway, remaining) else {
        backend.release();
        return None;
    };
    let lease = Duration::from_secs(u64::from(lifetime_secs.max(1)));
    PortMappingGuard::from_backend(
        SocketAddr::new(IpAddr::V4(ip), external_port),
        "NAT-PMP",
        backend,
        lease,
    )
}

// ---------------------------------------------------------------------------
// PCP (RFC 6887) MAP opcode

fn ipv4_mapped_v6(ip: Ipv4Addr) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[10] = 0xff;
    out[11] = 0xff;
    out[12..16].copy_from_slice(&ip.octets());
    out
}

fn decode_pcp_ip(bytes: &[u8]) -> Option<IpAddr> {
    if bytes.len() < 16 {
        return None;
    }
    if bytes[..10].iter().all(|b| *b == 0) && bytes[10] == 0xff && bytes[11] == 0xff {
        let ip = Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]);
        return (!ip.is_unspecified()).then_some(IpAddr::V4(ip));
    }
    let octets: [u8; 16] = bytes[..16].try_into().ok()?;
    let ip = Ipv6Addr::from(octets);
    (!ip.is_unspecified()).then_some(IpAddr::V6(ip))
}

fn pcp_map_packet_full(
    local_ip: Ipv4Addr,
    nonce: &[u8; 12],
    internal_port: u16,
    external_port: u16,
    suggested_external_ip: Option<Ipv4Addr>,
    lifetime_secs: u32,
) -> [u8; 60] {
    let mut p = [0u8; 60];
    p[0] = 2; // version
    p[1] = 1; // R=0, MAP opcode
    p[4..8].copy_from_slice(&lifetime_secs.to_be_bytes());
    p[8..24].copy_from_slice(&ipv4_mapped_v6(local_ip));
    p[24..36].copy_from_slice(nonce);
    p[36] = 17; // UDP
    p[40..42].copy_from_slice(&internal_port.to_be_bytes());
    p[42..44].copy_from_slice(&external_port.to_be_bytes());
    if let Some(ip) = suggested_external_ip {
        p[44..60].copy_from_slice(&ipv4_mapped_v6(ip));
    }
    p
}

#[cfg_attr(not(test), allow(dead_code))]
fn pcp_map_packet(
    local_ip: Ipv4Addr,
    nonce: &[u8; 12],
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
) -> [u8; 60] {
    pcp_map_packet_full(
        local_ip,
        nonce,
        internal_port,
        external_port,
        Some(Ipv4Addr::UNSPECIFIED),
        lifetime_secs,
    )
}

struct PcpResult {
    lifetime_secs: u32,
    external_port: u16,
    external_ip: IpAddr,
}

fn parse_pcp_map_response(buf: &[u8], nonce: &[u8; 12], local_port: u16) -> Option<PcpResult> {
    if buf.len() < 60 || buf[0] != 2 || buf[1] != 0x81 {
        return None;
    }
    // Response header: byte 2 reserved, byte 3 result code.
    if buf[3] != 0 {
        return None;
    }
    let lifetime_secs = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if &buf[24..36] != nonce {
        return None;
    }
    if buf[36] != 17 {
        return None;
    }
    let internal_port = u16::from_be_bytes([buf[40], buf[41]]);
    let external_port = u16::from_be_bytes([buf[42], buf[43]]);
    if internal_port != local_port || external_port == 0 {
        return None;
    }
    let external_ip = decode_pcp_ip(&buf[44..60])?;
    Some(PcpResult {
        lifetime_secs,
        external_port,
        external_ip,
    })
}

struct PcpBackend {
    local: SocketAddr,
    gateway: SocketAddr,
    nonce: [u8; 12],
    external_ip: IpAddr,
    external_port: AtomicU16,
    timeout: Duration,
    stopped: AtomicBool,
    next_delay_ms: AtomicU64,
}

impl PcpBackend {
    fn note_success(&self, lifetime_secs: u32) {
        let delay = pcp_renewal_interval(lifetime_secs);
        self.next_delay_ms
            .store(delay.as_millis().min(u128::from(u64::MAX)) as u64, Relaxed);
    }

    fn note_failure(&self) {
        self.next_delay_ms.store(0, Relaxed);
    }

    fn cleanup_and_stop(&self) {
        if !self.stopped.swap(true, AcqRel) {
            self.delete_mapping();
        }
    }

    fn send_map(&self, lifetime_secs: u32) -> bool {
        if self.stopped.load(Acquire) {
            return false;
        }
        let IpAddr::V4(local_ip) = self.local.ip() else {
            self.note_failure();
            return false;
        };
        let IpAddr::V4(external_ip) = self.external_ip else {
            self.note_failure();
            return false;
        };
        let external_port = self.external_port.load(Relaxed);
        let req = pcp_map_packet_full(
            local_ip,
            &self.nonce,
            self.local.port(),
            external_port,
            Some(external_ip),
            lifetime_secs,
        );
        let Some(resp) = pcp_exchange(self.local, self.gateway, &req, self.timeout) else {
            self.note_failure();
            return false;
        };
        let Some(parsed) = parse_pcp_map_response(&resp, &self.nonce, self.local.port()) else {
            self.note_failure();
            return false;
        };
        let endpoint_matches = matches!(parsed.external_ip, IpAddr::V4(ip) if !ip.is_unspecified())
            && parsed.external_ip == self.external_ip
            && parsed.external_port == external_port
            && parsed.lifetime_secs > 0;
        if !endpoint_matches {
            // The granted endpoint/family changed or the lease vanished, so
            // the announced SDP is stale. Clean our mapping once and stop.
            self.cleanup_and_stop();
            return false;
        }
        self.note_success(parsed.lifetime_secs);
        true
    }

    fn delete_mapping(&self) {
        let IpAddr::V4(local_ip) = self.local.ip() else {
            return;
        };
        // RFC 6887 §15.1: delete sends lifetime 0 with all-zero external
        // address and port, keeping internal port, protocol and nonce.
        let req = pcp_map_packet_full(local_ip, &self.nonce, self.local.port(), 0, None, 0);
        let _ = pcp_exchange(
            self.local,
            self.gateway,
            &req,
            self.timeout.min(RELEASE_TIMEOUT),
        );
    }
}

impl MappingBackend for PcpBackend {
    fn renew(&self) -> bool {
        self.send_map(MAPPING_LEASE.as_secs() as u32)
    }

    fn release(&self) {
        if !self.stopped.swap(true, AcqRel) {
            self.delete_mapping();
        }
    }

    fn renewal_delay(&self, fallback: Duration) -> Option<Duration> {
        if self.stopped.load(Acquire) {
            return None;
        }
        let ms = self.next_delay_ms.load(Relaxed);
        let delay = if ms > 0 {
            Duration::from_millis(ms)
        } else {
            fallback
        };
        Some(delay.max(PCP_MIN_RETRY))
    }
}

fn pcp_exchange(
    local: SocketAddr,
    gateway: SocketAddr,
    req: &[u8],
    timeout: Duration,
) -> Option<Vec<u8>> {
    let sock = UdpSocket::bind(SocketAddr::new(local.ip(), 0)).ok()?;
    let _ = sock.send_to(req, gateway);
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 512];
    while Instant::now() < deadline {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let _ = sock.set_read_timeout(Some(rem));
        match sock.recv_from(&mut buf) {
            Ok((n, src)) if src.ip() == gateway.ip() && n >= 4 && buf[0] == 2 && buf[1] == 0x81 => {
                return Some(buf[..n].to_vec());
            }
            Ok(_) => continue,
            Err(e) if is_transient_socket_error(e.kind()) => continue,
            Err(_) => break,
        }
    }
    None
}

/// PCP mapping with explicit gateway (also exercised by deterministic tests).
pub(crate) fn pcp_map(
    local: SocketAddr,
    gateway: SocketAddr,
    timeout: Duration,
) -> Option<PortMappingGuard> {
    if !local.is_ipv4() {
        return None;
    }
    let nonce: [u8; 12] = rand::random();
    let IpAddr::V4(local_ip) = local.ip() else {
        return None;
    };
    let req = pcp_map_packet_full(
        local_ip,
        &nonce,
        local.port(),
        local.port(),
        Some(Ipv4Addr::UNSPECIFIED),
        MAPPING_LEASE.as_secs() as u32,
    );
    let resp = pcp_exchange(local, gateway, &req, timeout)?;
    let parsed = parse_pcp_map_response(&resp, &nonce, local.port())?;
    if parsed.lifetime_secs == 0
        || !matches!(parsed.external_ip, IpAddr::V4(ip) if !ip.is_unspecified())
    {
        let delete = pcp_map_packet_full(local_ip, &nonce, local.port(), 0, None, 0);
        let _ = pcp_exchange(local, gateway, &delete, timeout.min(RELEASE_TIMEOUT));
        return None;
    }
    let backend = Arc::new(PcpBackend {
        local,
        gateway,
        nonce,
        external_ip: parsed.external_ip,
        external_port: AtomicU16::new(parsed.external_port),
        timeout: timeout.min(PROTOCOL_STEP_TIMEOUT),
        stopped: AtomicBool::new(false),
        next_delay_ms: AtomicU64::new(
            pcp_renewal_interval(parsed.lifetime_secs)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        ),
    });
    let lease = Duration::from_secs(u64::from(parsed.lifetime_secs.max(1)));
    PortMappingGuard::from_backend(
        SocketAddr::new(parsed.external_ip, parsed.external_port),
        "PCP",
        backend,
        lease,
    )
}

// ---------------------------------------------------------------------------
// UPnP-IGD (SSDP discovery + SOAP control)

const SSDP_SEARCH: &str = concat!(
    "M-SEARCH * HTTP/1.1\r\n",
    "HOST: 239.255.255.250:1900\r\n",
    "MAN: \"ssdp:discover\"\r\n",
    "MX: 1\r\n",
    "ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n",
    "\r\n"
);

struct IgdService {
    service_type: String,
    control_url: String,
}

#[cfg(target_os = "linux")]
fn set_multicast_if(sock: &UdpSocket, local: Ipv4Addr) {
    use std::os::fd::AsRawFd;
    let addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(local.octets()),
    };
    // SAFETY: valid socket fd and a live in_addr value of the stated size.
    unsafe {
        let _ = libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&addr as *const libc::in_addr).cast(),
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        );
    }
}

#[cfg(windows)]
fn set_multicast_if(sock: &UdpSocket, local: Ipv4Addr) {
    use std::os::windows::io::AsRawSocket;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
    }
    let raw = sock.as_raw_socket() as usize;
    let addr = u32::from_ne_bytes(local.octets());
    // SAFETY: valid socket handle and a 4-byte in_addr value.
    unsafe {
        let _ = setsockopt(
            raw,
            0, // IPPROTO_IP
            9, // IP_MULTICAST_IF
            (&addr as *const u32).cast(),
            4,
        );
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn set_multicast_if(_sock: &UdpSocket, _local: Ipv4Addr) {}

fn header_value(message: &str, name: &str) -> Option<String> {
    for line in message.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(name) {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn ssdp_location(local: Ipv4Addr, gateway: Ipv4Addr, timeout: Duration) -> Option<String> {
    let dest: SocketAddr = SSDP_ADDR.parse().ok()?;
    ssdp_location_to(local, gateway, dest, timeout)
}

fn ssdp_location_to(
    local: Ipv4Addr,
    gateway: Ipv4Addr,
    dest: SocketAddr,
    timeout: Duration,
) -> Option<String> {
    if timeout.is_zero() {
        return None;
    }
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(local), 0)).ok()?;
    if dest.ip().is_multicast() {
        set_multicast_if(&sock, local);
    }
    let _ = sock.send_to(SSDP_SEARCH.as_bytes(), dest);
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let _ = sock.set_read_timeout(Some(rem));
        match sock.recv_from(&mut buf) {
            Ok((n, src)) if src.ip() == IpAddr::V4(gateway) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                let first = text.lines().next().unwrap_or_default();
                if (first.starts_with("HTTP/1.1 200") || first.starts_with("HTTP/1.0 200"))
                    && let Some(loc) = header_value(&text, "location")
                {
                    return Some(loc);
                }
            }
            Ok(_) => continue,
            Err(e) if is_transient_socket_error(e.kind()) => continue,
            Err(_) => break,
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UpnpUrl {
    addr: SocketAddr,
    host_header: String,
    path: String,
}

/// Parses an HTTP authority restricted to the literal IPv4 gateway (never DNS).
fn parse_gateway_authority(authority: &str, gateway: Ipv4Addr) -> Option<(Ipv4Addr, u16)> {
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        if h.contains(':') || p.is_empty() {
            return None;
        }
        (h, p.parse::<u16>().ok()?)
    } else {
        (authority, 80)
    };
    if port == 0 {
        return None;
    }
    let ip = host.parse::<Ipv4Addr>().ok()?;
    (ip == gateway).then_some((ip, port))
}

fn upnp_url(ip: Ipv4Addr, port: u16, path: String) -> UpnpUrl {
    UpnpUrl {
        addr: SocketAddr::new(IpAddr::V4(ip), port),
        host_header: format!("{ip}:{port}"),
        path,
    }
}

fn normalize_path(path: &str) -> String {
    let (path_only, query) = match path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path, None),
    };
    let trailing_slash = path_only.ends_with('/');
    let mut parts = Vec::new();
    for part in path_only.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    let mut out = format!("/{}", parts.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    out
}

fn resolve_relative_path(base_path: &str, reference: &str) -> String {
    if reference.starts_with('/') {
        return normalize_path(reference);
    }
    let base_path = base_path.split(['?', '#']).next().unwrap_or("/");
    let dir = base_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    if dir.is_empty() {
        normalize_path(&format!("/{reference}"))
    } else {
        normalize_path(&format!("{dir}/{reference}"))
    }
}

/// Resolves an absolute or relative UPnP URL, requiring its authority to be the
/// chosen SSDP gateway IPv4 literal. Relative URLs inherit the validated base
/// authority; absolute URLs may use the same IP with a different port.
fn resolve_upnp_url(base: Option<&UpnpUrl>, raw: &str, gateway: Ipv4Addr) -> Option<UpnpUrl> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("http://") {
        let split = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..split];
        let (ip, port) = parse_gateway_authority(authority, gateway)?;
        let tail = &rest[split..];
        let raw_path = if tail.is_empty() || tail.starts_with('#') {
            "/".to_string()
        } else if tail.starts_with('?') {
            format!("/{tail}")
        } else {
            tail.split('#').next().unwrap_or("/").to_string()
        };
        return Some(upnp_url(ip, port, normalize_path(&raw_path)));
    }
    if raw.contains("://") {
        return None;
    }
    match base {
        Some(base) => {
            let IpAddr::V4(ip) = base.addr.ip() else {
                return None;
            };
            if ip != gateway {
                return None;
            }
            let path = resolve_relative_path(&base.path, raw);
            Some(upnp_url(ip, base.addr.port(), path))
        }
        None => {
            let path = resolve_relative_path("/", raw);
            Some(upnp_url(gateway, 80, path))
        }
    }
}

fn resolve_xml_ref(reference: &quick_xml::events::BytesRef<'_>) -> Option<char> {
    match reference.resolve_char_ref() {
        Ok(Some(ch)) => Some(ch),
        Ok(None) => match reference.as_ref() {
            b"amp" => Some('&'),
            b"lt" => Some('<'),
            b"gt" => Some('>'),
            b"quot" => Some('"'),
            b"apos" => Some('\''),
            _ => None,
        },
        Err(_) => None,
    }
}

fn tag_value(xml: &str, tag: &str) -> Option<String> {
    let wanted = tag.as_bytes();
    let mut reader = XmlReader::from_str(xml);
    let mut depth = 0usize;
    let mut target_depth: Option<usize> = None;
    let mut out = String::new();
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                depth += 1;
                if target_depth.is_none() && e.local_name().as_ref().eq_ignore_ascii_case(wanted) {
                    target_depth = Some(depth);
                    out.clear();
                }
            }
            Ok(XmlEvent::Empty(e)) => {
                if target_depth.is_none() && e.local_name().as_ref().eq_ignore_ascii_case(wanted) {
                    return Some(String::new());
                }
            }
            Ok(XmlEvent::Text(e)) if target_depth.is_some() => {
                out.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(XmlEvent::GeneralRef(e)) => {
                let ch = resolve_xml_ref(&e)?;
                if target_depth.is_some() {
                    out.push(ch);
                }
            }
            Ok(XmlEvent::CData(e)) if target_depth.is_some() => {
                out.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(XmlEvent::End(_)) => {
                if let Some(td) = target_depth
                    && depth == td
                {
                    return Some(out.trim().to_string());
                }
                depth = depth.saturating_sub(1);
            }
            Ok(XmlEvent::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
    }
}

#[allow(dead_code)]
fn decode_xml_entities(text: &str) -> Option<String> {
    Some(
        text.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"),
    )
}

type IgdDescription = (Option<String>, Vec<IgdService>);

fn parse_igd_description(xml: &str) -> Option<IgdDescription> {
    let mut reader = XmlReader::from_str(xml);
    let mut depth = 0usize;
    let mut text_buf: Vec<String> = Vec::new();
    let mut url_base: Option<String> = None;
    let mut services = Vec::new();
    let mut in_service = false;
    let mut service_type = String::new();
    let mut control_url = String::new();
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                depth += 1;
                let local = e.local_name();
                if local.as_ref().eq_ignore_ascii_case(b"service") {
                    in_service = true;
                    service_type.clear();
                    control_url.clear();
                }
                text_buf.push(String::new());
            }
            Ok(XmlEvent::Empty(_)) => {}
            Ok(XmlEvent::Text(e)) => {
                if let Some(buf) = text_buf.last_mut() {
                    buf.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(XmlEvent::GeneralRef(e)) => {
                let ch = resolve_xml_ref(&e)?;
                if let Some(buf) = text_buf.last_mut() {
                    buf.push(ch);
                }
            }
            Ok(XmlEvent::CData(e)) => {
                if let Some(buf) = text_buf.last_mut() {
                    buf.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(XmlEvent::End(e)) => {
                let local = e.local_name();
                let name = local.as_ref();
                let text = text_buf.pop().unwrap_or_default().trim().to_string();
                if name.eq_ignore_ascii_case(b"URLBase") {
                    if url_base.is_none() && !text.is_empty() {
                        url_base = Some(text);
                    }
                } else if in_service && name.eq_ignore_ascii_case(b"serviceType") {
                    service_type = text;
                } else if in_service && name.eq_ignore_ascii_case(b"controlURL") {
                    control_url = text;
                } else if name.eq_ignore_ascii_case(b"service") {
                    if !service_type.is_empty() || !control_url.is_empty() {
                        services.push(IgdService {
                            service_type: service_type.clone(),
                            control_url: control_url.clone(),
                        });
                    }
                    in_service = false;
                    service_type.clear();
                    control_url.clear();
                }
                depth = depth.saturating_sub(1);
            }
            Ok(XmlEvent::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }
    let _ = depth;
    Some((url_base, services))
}

fn eligible_igd_services(services: Vec<IgdService>) -> Vec<IgdService> {
    let mut wanip = Vec::new();
    let mut wanppp = Vec::new();
    for service in services {
        if service.control_url.trim().is_empty() {
            continue;
        }
        let valid_service = |prefix| {
            service
                .service_type
                .strip_prefix(prefix)
                .is_some_and(|version| {
                    !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit())
                })
        };
        if valid_service("urn:schemas-upnp-org:service:WANIPConnection:") {
            wanip.push(service);
        } else if valid_service("urn:schemas-upnp-org:service:WANPPPConnection:") {
            wanppp.push(service);
        }
    }
    wanip.extend(wanppp);
    wanip
}

#[cfg_attr(not(test), allow(dead_code))]
fn parse_igd_service(xml: &str) -> Option<IgdService> {
    let (_, services) = parse_igd_description(xml)?;
    eligible_igd_services(services).into_iter().next()
}

struct HttpReader {
    stream: TcpStream,
    deadline: Instant,
    max_bytes: usize,
    read_bytes: usize,
}

impl Read for HttpReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.read_bytes >= self.max_bytes {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "http response exceeds limit",
            ));
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(ErrorKind::TimedOut, "http deadline"));
        }
        self.stream
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        let cap = (self.max_bytes - self.read_bytes).min(buf.len());
        loop {
            match self.stream.read(&mut buf[..cap]) {
                Ok(n) => {
                    self.read_bytes += n;
                    return Ok(n);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

struct StrictChunkReader<R> {
    inner: R,
    saw_eof: Arc<AtomicBool>,
}

impl<R: Read> Read for StrictChunkReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            self.saw_eof.store(true, Relaxed);
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "truncated chunked response",
            ));
        }
        Ok(n)
    }
}

fn has_chunked_encoding(head: &str) -> bool {
    head.lines().skip(1).any(|line| {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
    })
}

fn http_exchange(
    addr: SocketAddr,
    host_header: &str,
    method: &str,
    path: &str,
    extra_headers: &str,
    body: &str,
    timeout: Duration,
) -> Option<(u16, String)> {
    // One deadline covers connect, write and every read of the exchange.
    let deadline = Instant::now() + timeout.max(Duration::from_millis(1));
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let conn_timeout = remaining();
    if conn_timeout.is_zero() {
        return None;
    }
    let mut stream = TcpStream::connect_timeout(&addr, conn_timeout).ok()?;
    let write_timeout = remaining();
    if write_timeout.is_zero() {
        return None;
    }
    let _ = stream.set_write_timeout(Some(write_timeout));
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n{extra_headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let _ = stream.flush();
    let reader = HttpReader {
        stream,
        deadline,
        max_bytes: MAX_HTTP_BYTES,
        read_bytes: 0,
    };
    let mut reader = BufReader::new(reader);
    let mut head_bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => {
                head_bytes.push(byte[0]);
                if head_bytes.len() >= 4 && head_bytes[head_bytes.len() - 4..] == *b"\r\n\r\n" {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let head_text = std::str::from_utf8(&head_bytes).ok()?;
    let head = head_text.strip_suffix("\r\n\r\n").unwrap_or(head_text);
    let code = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    if has_chunked_encoding(head) {
        let saw_eof = Arc::new(AtomicBool::new(false));
        let strict = StrictChunkReader {
            inner: reader,
            saw_eof: saw_eof.clone(),
        };
        let mut decoder = ChunkedDecoder::new(strict);
        let mut body = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match decoder.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if body.len().saturating_add(n) > MAX_HTTP_BYTES {
                        return None;
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
        if saw_eof.load(Acquire) {
            return None;
        }
        return Some((code, String::from_utf8_lossy(&body).into_owned()));
    }
    if let Some(len) = content_length(head) {
        if len > MAX_HTTP_BYTES || head_bytes.len().saturating_add(len) > MAX_HTTP_BYTES {
            return None;
        }
        let mut body = vec![0u8; len];
        if reader.read_exact(&mut body).is_err() {
            return None;
        }
        return Some((code, String::from_utf8_lossy(&body).into_owned()));
    }
    // No explicit framing: read until the server closes; timeouts and the
    // byte limit are truncation errors, not a successful partial response.
    let mut body = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if body.len().saturating_add(n) > MAX_HTTP_BYTES {
                    return None;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some((code, String::from_utf8_lossy(&body).into_owned()))
}

#[allow(dead_code)]
fn split_http(buf: &[u8]) -> Option<(&str, &str)> {
    let text = std::str::from_utf8(buf).ok()?;
    text.split_once("\r\n\r\n")
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    })
}

#[derive(Debug, PartialEq, Eq)]
enum SoapReply {
    Ok(String),
    UpnpError(u16),
    Failed,
}

fn soap_call(
    addr: SocketAddr,
    host_header: &str,
    path: &str,
    service_type: &str,
    action: &str,
    body_xml: &str,
    timeout: Duration,
) -> SoapReply {
    let envelope = format!(
        concat!(
            "<?xml version=\"1.0\"?>",
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" ",
            "s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">",
            "<s:Body><u:{action} xmlns:u=\"{service}\">{body}</u:{action}></s:Body></s:Envelope>"
        ),
        action = action,
        service = service_type,
        body = body_xml
    );
    let headers = format!(
        "Content-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{service_type}#{action}\"\r\n"
    );
    let Some((code, body)) = http_exchange(
        addr,
        host_header,
        "POST",
        path,
        &headers,
        &envelope,
        timeout,
    ) else {
        return SoapReply::Failed;
    };
    if let Some(error_code) =
        tag_value(&body, "errorCode").and_then(|s| s.trim().parse::<u16>().ok())
    {
        return SoapReply::UpnpError(error_code);
    }
    if code != 200 || body.contains("UPnPError") {
        return SoapReply::Failed;
    }
    SoapReply::Ok(body)
}

struct UpnpBackend {
    local: SocketAddr,
    gateway: Ipv4Addr,
    control: UpnpUrl,
    service_type: String,
    external_port: u16,
    timeout: Duration,
    lease_lost: AtomicBool,
}

impl UpnpBackend {
    fn target(&self) -> Option<(SocketAddr, &str, &str)> {
        let IpAddr::V4(ip) = self.control.addr.ip() else {
            return None;
        };
        (ip == self.gateway).then_some((
            self.control.addr,
            &self.control.host_header,
            self.control.path.as_str(),
        ))
    }

    fn soap_reply(&self, action: &str, body: &str, timeout: Duration) -> SoapReply {
        let Some((addr, host_header, path)) = self.target() else {
            return SoapReply::Failed;
        };
        soap_call(
            addr,
            host_header,
            path,
            &self.service_type,
            action,
            body,
            timeout,
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn soap(&self, action: &str, body: &str, timeout: Duration) -> Option<String> {
        match self.soap_reply(action, body, timeout) {
            SoapReply::Ok(body) => Some(body),
            _ => None,
        }
    }

    fn add_mapping_body(&self) -> String {
        format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{}</NewExternalPort><NewProtocol>UDP</NewProtocol><NewInternalPort>{}</NewInternalPort><NewInternalClient>{}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>instscreen</NewPortMappingDescription><NewLeaseDuration>{}</NewLeaseDuration>",
            self.external_port,
            self.local.port(),
            self.local.ip(),
            MAPPING_LEASE.as_secs()
        )
    }

    fn add_mapping_reply(&self, timeout: Duration) -> SoapReply {
        self.soap_reply("AddPortMapping", &self.add_mapping_body(), timeout)
    }

    #[allow(dead_code)]
    fn add_mapping(&self, timeout: Duration) -> Option<String> {
        match self.add_mapping_reply(timeout) {
            SoapReply::Ok(body) => Some(body),
            _ => None,
        }
    }

    fn get_external_ip(&self, timeout: Duration) -> Option<String> {
        self.soap("GetExternalIPAddress", "", timeout)
    }

    fn delete_mapping(&self) {
        let body = format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{}</NewExternalPort><NewProtocol>UDP</NewProtocol>",
            self.external_port
        );
        let _ = self.soap(
            "DeletePortMapping",
            &body,
            self.timeout.min(RELEASE_TIMEOUT),
        );
    }
}

impl MappingBackend for UpnpBackend {
    fn renew(&self) -> bool {
        if self.lease_lost.load(Acquire) {
            return false;
        }
        match self.add_mapping_reply(self.timeout) {
            SoapReply::Ok(_) => true,
            SoapReply::UpnpError(718) => {
                // Another client now owns the external port: this lease is no
                // longer ours, so stop renewing and never delete it on drop.
                self.lease_lost.store(true, Release);
                false
            }
            _ => false,
        }
    }

    fn release(&self) {
        if !self.lease_lost.load(Acquire) {
            self.delete_mapping();
        }
    }

    fn renewal_delay(&self, fallback: Duration) -> Option<Duration> {
        if self.lease_lost.load(Acquire) {
            None
        } else {
            Some(fallback)
        }
    }
}

fn upnp_map(local: SocketAddr, gateway: Ipv4Addr, timeout: Duration) -> Option<PortMappingGuard> {
    let IpAddr::V4(local_ip) = local.ip() else {
        return None;
    };
    if timeout.is_zero() {
        return None;
    }
    let deadline = Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    // Give SSDP a full MX window; anything left (including the reserved HTTP
    // budget) is then used for description/SOAP control.
    let location = ssdp_location(local_ip, gateway, remaining().min(SSDP_WINDOW))?;
    let rem = remaining();
    if rem.is_zero() {
        return None;
    }
    upnp_map_from_location(local, &location, gateway, rem)
}

/// Negotiates a UPnP IGD mapping from an already discovered description URL.
/// Kept separate from SSDP discovery so the SOAP exchange can be exercised on
/// loopback. Every URL authority must be the chosen gateway IPv4 literal; no
/// DNS is performed and relative URLs inherit the validated base authority.
fn upnp_map_from_location(
    local: SocketAddr,
    location: &str,
    gateway: Ipv4Addr,
    timeout: Duration,
) -> Option<PortMappingGuard> {
    let IpAddr::V4(_) = local.ip() else {
        return None;
    };
    let deadline = Instant::now() + timeout.max(Duration::from_millis(1));
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let location = resolve_upnp_url(None, location, gateway)?;
    let rem = remaining();
    if rem.is_zero() {
        return None;
    }
    let (code, desc) = http_exchange(
        location.addr,
        &location.host_header,
        "GET",
        &location.path,
        "",
        "",
        rem.min(UPNP_HTTP_BUDGET),
    )?;
    if code != 200 {
        return None;
    }
    let (url_base, services) = parse_igd_description(&desc)?;
    let mut base = location.clone();
    if let Some(raw_base) = url_base.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        base = resolve_upnp_url(Some(&location), raw_base, gateway)?;
    }
    for service in eligible_igd_services(services) {
        let Some(control) = resolve_upnp_url(Some(&base), &service.control_url, gateway) else {
            continue;
        };
        let rem = remaining();
        if rem.is_zero() {
            break;
        }
        if let Some(guard) =
            negotiate_upnp_service(local, gateway, control, &service.service_type, rem)
        {
            return Some(guard);
        }
    }
    None
}

fn negotiate_upnp_service(
    local: SocketAddr,
    gateway: Ipv4Addr,
    control: UpnpUrl,
    service_type: &str,
    timeout: Duration,
) -> Option<PortMappingGuard> {
    if timeout.is_zero() {
        return None;
    }
    let deadline = Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    // On SOAP 718 (conflict) try a bounded number of alternative external
    // ports while keeping the same local socket/internal port. No Delete is
    // issued unless one of our AddPortMapping calls actually succeeded.
    let mut selected: Option<UpnpBackend> = None;
    for attempt in 0..MAX_UPNP_PORT_ATTEMPTS {
        let rem = remaining();
        if rem.is_zero() {
            break;
        }
        let external_port = local.port().wrapping_add(attempt);
        if external_port == 0 {
            continue;
        }
        let backend = UpnpBackend {
            local,
            gateway,
            control: control.clone(),
            service_type: service_type.to_string(),
            external_port,
            timeout: PROTOCOL_STEP_TIMEOUT,
            lease_lost: AtomicBool::new(false),
        };
        match backend.add_mapping_reply(rem.min(PROTOCOL_STEP_TIMEOUT)) {
            SoapReply::Ok(_) => {
                selected = Some(backend);
                break;
            }
            SoapReply::UpnpError(718) => continue,
            _ => return None,
        }
    }
    let backend = selected?;
    let rem = remaining();
    if rem.is_zero() {
        backend.delete_mapping();
        return None;
    }
    let Some(body) = backend.get_external_ip(rem.min(PROTOCOL_STEP_TIMEOUT)) else {
        backend.delete_mapping();
        return None;
    };
    let Some(IpAddr::V4(external_ip)) =
        tag_value(&body, "NewExternalIPAddress").and_then(|s| s.trim().parse::<IpAddr>().ok())
    else {
        backend.delete_mapping();
        return None;
    };
    let external_port = backend.external_port;
    let backend = Arc::new(backend);
    PortMappingGuard::from_backend(
        SocketAddr::new(IpAddr::V4(external_ip), external_port),
        "UPnP-IGD",
        backend,
        MAPPING_LEASE,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    struct FakeRouter {
        addr: SocketAddr,
        release_rx: mpsc::Receiver<(u16, u16, u32)>,
        map_count: Arc<AtomicUsize>,
    }

    impl FakeRouter {
        fn start(internal_expected: u16, external_port: u16, external_ip: [u8; 4]) -> Self {
            let sock = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let addr = sock.local_addr().unwrap();
            let (tx, release_rx) = mpsc::channel();
            let map_count = Arc::new(AtomicUsize::new(0));
            let map_count_thread = map_count.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                while let Ok((n, src)) = sock.recv_from(&mut buf) {
                    if n < 2 || buf[0] != 0 {
                        continue;
                    }
                    match buf[1] {
                        0 if n == 2 => {
                            let mut resp = [0u8; 12];
                            resp[1] = 128;
                            resp[8..12].copy_from_slice(&external_ip);
                            let _ = sock.send_to(&resp, src);
                        }
                        // Strict request lengths: 12 bytes for a UDP mapping
                        // request/delete, 2 bytes for External Address.
                        1 if n == 12 => {
                            let internal = u16::from_be_bytes([buf[4], buf[5]]);
                            let requested = u16::from_be_bytes([buf[6], buf[7]]);
                            let lifetime = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
                            if internal != internal_expected {
                                continue;
                            }
                            if lifetime == 0 {
                                let _ = tx.send((internal, requested, lifetime));
                                // keep waiting for possible other tests' release? break after this test's
                                break;
                            }
                            map_count_thread.fetch_add(1, Relaxed);
                            let mut resp = [0u8; 16];
                            resp[1] = 129;
                            resp[8..10].copy_from_slice(&internal.to_be_bytes());
                            resp[10..12].copy_from_slice(&external_port.to_be_bytes());
                            resp[12..16].copy_from_slice(&lifetime.to_be_bytes());
                            let _ = sock.send_to(&resp, src);
                        }
                        _ => {}
                    }
                }
            });
            Self {
                addr,
                release_rx,
                map_count,
            }
        }
    }

    #[test]
    fn nat_pmp_maps_different_external_port_renews_and_releases() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = FakeRouter::start(local.port(), 45000, [8, 8, 8, 8]);
        let guard = nat_pmp_map(local, router.addr, Duration::from_millis(500)).expect("mapped");
        assert_eq!(guard.external(), "8.8.8.8:45000".parse().unwrap());
        assert_eq!(guard.protocol(), "NAT-PMP");
        assert_ne!(guard.external().port(), local.port());
        assert!(guard.renew_now(), "renewal keeps the mapping valid");
        assert_eq!(router.map_count.load(Relaxed), 2);
        drop(guard);
        let (internal, requested, lifetime) = router
            .release_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("release packet");
        assert_eq!(internal, local.port());
        assert_eq!(requested, 0, "delete uses external port zero");
        assert_eq!(lifetime, 0);
    }

    #[test]
    fn nat_pmp_external_address_requires_exactly_two_bytes() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = FakeRouter::start(local.port(), 45000, [8, 8, 8, 8]);

        // The strict router rejects the legacy four-byte External Address request.
        let probe = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        probe
            .set_read_timeout(Some(Duration::from_millis(120)))
            .unwrap();
        probe.send_to(&[0u8, 0, 0, 0], router.addr).unwrap();
        let mut buf = [0u8; 32];
        assert!(
            probe.recv_from(&mut buf).is_err(),
            "four-byte External Address request must not be answered"
        );

        assert_eq!(
            nat_pmp_external_ip(local, router.addr, Duration::from_millis(500)),
            Some(Ipv4Addr::new(8, 8, 8, 8)),
            "two-byte [0,0] request gets the External Address response"
        );
    }

    struct ChangingNatPmpRouter {
        addr: SocketAddr,
        deletes_rx: mpsc::Receiver<(u16, u16, u32)>,
    }

    impl ChangingNatPmpRouter {
        fn start(internal_expected: u16) -> Self {
            let sock = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
            let addr = sock.local_addr().unwrap();
            let (tx, deletes_rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                let mut maps = 0u32;
                while let Ok((n, src)) = sock.recv_from(&mut buf) {
                    if n < 2 || buf[0] != 0 {
                        continue;
                    }
                    match buf[1] {
                        0 if n == 2 => {
                            let mut resp = [0u8; 12];
                            resp[1] = 128;
                            resp[8..12].copy_from_slice(&[8, 8, 8, 8]);
                            let _ = sock.send_to(&resp, src);
                        }
                        1 if n == 12 => {
                            let internal = u16::from_be_bytes([buf[4], buf[5]]);
                            let requested = u16::from_be_bytes([buf[6], buf[7]]);
                            let lifetime = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
                            if internal != internal_expected {
                                continue;
                            }
                            if lifetime == 0 {
                                let _ = tx.send((internal, requested, lifetime));
                                let mut resp = [0u8; 16];
                                resp[1] = 129;
                                resp[8..10].copy_from_slice(&internal.to_be_bytes());
                                resp[10..12].copy_from_slice(&requested.to_be_bytes());
                                let _ = sock.send_to(&resp, src);
                                continue;
                            }
                            maps += 1;
                            let granted: u16 = if maps == 1 { 45000 } else { 45001 };
                            let mut resp = [0u8; 16];
                            resp[1] = 129;
                            resp[8..10].copy_from_slice(&internal.to_be_bytes());
                            resp[10..12].copy_from_slice(&granted.to_be_bytes());
                            resp[12..16].copy_from_slice(&lifetime.to_be_bytes());
                            let _ = sock.send_to(&resp, src);
                        }
                        _ => {}
                    }
                }
            });
            Self { addr, deletes_rx }
        }
    }

    #[test]
    fn nat_pmp_renewal_with_new_port_cleans_lease_and_stops() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = ChangingNatPmpRouter::start(local.port());
        let guard = nat_pmp_map(local, router.addr, Duration::from_millis(500)).expect("mapped");
        assert_eq!(guard.external(), "8.8.8.8:45000".parse().unwrap());
        assert!(
            !guard.renew_now(),
            "endpoint change is not reported as a successful renewal"
        );
        let (internal, deleted, lifetime) = router
            .deletes_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("changed lease cleaned");
        assert_eq!(internal, local.port());
        assert_eq!(deleted, 0, "NAT-PMP delete uses external port zero");
        assert_eq!(lifetime, 0);
        assert!(!guard.renew_now(), "stopped mapping is not recreated");
        assert!(
            router
                .deletes_rx
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "no recreation or second delete loop"
        );
        drop(guard);
        assert!(
            router
                .deletes_rx
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "already cleaned lease is not deleted again on drop"
        );
    }

    #[derive(Debug)]
    struct PcpDelete {
        internal: u16,
        external_port: u16,
        lifetime: u32,
        external_ip: [u8; 16],
        nonce: [u8; 12],
    }

    struct ChangingPcpRouter {
        addr: SocketAddr,
        deletes_rx: mpsc::Receiver<PcpDelete>,
    }

    impl ChangingPcpRouter {
        fn start() -> Self {
            let sock = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
            let addr = sock.local_addr().unwrap();
            let (tx, deletes_rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                let mut maps = 0u32;
                while let Ok((n, src)) = sock.recv_from(&mut buf) {
                    if n < 44 || buf[0] != 2 || buf[1] != 1 {
                        continue;
                    }
                    let lifetime = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    let nonce: [u8; 12] = buf[24..36].try_into().unwrap();
                    let internal = u16::from_be_bytes([buf[40], buf[41]]);
                    let requested = u16::from_be_bytes([buf[42], buf[43]]);
                    let mut resp = [0u8; 60];
                    resp[0] = 2;
                    resp[1] = 0x81;
                    resp[4..8].copy_from_slice(&lifetime.to_be_bytes());
                    resp[24..36].copy_from_slice(&nonce);
                    resp[36] = 17;
                    resp[40..42].copy_from_slice(&internal.to_be_bytes());
                    if lifetime == 0 {
                        let external_ip: [u8; 16] = buf[44..60].try_into().unwrap();
                        let _ = tx.send(PcpDelete {
                            internal,
                            external_port: requested,
                            lifetime,
                            external_ip,
                            nonce,
                        });
                        resp[42..44].copy_from_slice(&requested.to_be_bytes());
                        let _ = sock.send_to(&resp, src);
                        continue;
                    }
                    maps += 1;
                    let granted: u16 = if maps == 1 { 45000 } else { 45001 };
                    resp[42..44].copy_from_slice(&granted.to_be_bytes());
                    resp[44..60].copy_from_slice(&ipv4_mapped_v6(Ipv4Addr::new(8, 8, 8, 8)));
                    let _ = sock.send_to(&resp, src);
                }
            });
            Self { addr, deletes_rx }
        }
    }

    #[test]
    fn pcp_renewal_with_new_port_cleans_lease_and_stops() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = ChangingPcpRouter::start();
        let guard = pcp_map(local, router.addr, Duration::from_millis(500)).expect("mapped");
        assert_eq!(guard.external(), "8.8.8.8:45000".parse().unwrap());
        assert!(
            !guard.renew_now(),
            "endpoint change is not reported as a successful renewal"
        );
        let delete = router
            .deletes_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("changed lease cleaned");
        assert_eq!(delete.internal, local.port());
        assert_eq!(
            delete.external_port, 0,
            "PCP delete uses external port zero"
        );
        assert_eq!(delete.lifetime, 0);
        assert_eq!(
            delete.external_ip, [0u8; 16],
            "PCP delete uses zero address"
        );
        assert_ne!(delete.nonce, [0u8; 12], "delete keeps the mapping nonce");
        assert!(!guard.renew_now(), "stopped mapping is not recreated");
        assert!(
            router
                .deletes_rx
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "no recreation or second delete loop"
        );
        drop(guard);
        assert!(
            router
                .deletes_rx
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "already cleaned lease is not deleted again on drop"
        );
    }

    #[test]
    fn nat_pmp_discards_non_public_external_address_and_releases_mapping() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = FakeRouter::start(local.port(), 45000, [192, 168, 1, 10]);
        let guard = nat_pmp_map(local, router.addr, Duration::from_millis(500));
        assert!(guard.is_none(), "private mapped address must be discarded");
        let (internal, requested, lifetime) = router
            .release_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("invalid mapping released");
        assert_eq!(internal, local.port());
        assert_eq!(requested, 0);
        assert_eq!(lifetime, 0);
    }

    struct CountingBackend {
        renews: AtomicUsize,
        releases: AtomicUsize,
    }

    impl MappingBackend for CountingBackend {
        fn renew(&self) -> bool {
            self.renews.fetch_add(1, Relaxed);
            true
        }
        fn release(&self) {
            self.releases.fetch_add(1, Relaxed);
        }
    }

    #[test]
    fn port_mapping_guard_renews_while_held_and_releases_once_on_drop() {
        let backend = Arc::new(CountingBackend {
            renews: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
        });
        let guard = PortMappingGuard::from_backend(
            "8.8.8.8:45000".parse().unwrap(),
            "test",
            backend.clone(),
            Duration::from_millis(120),
        )
        .expect("public mapping");
        let deadline = Instant::now() + Duration::from_secs(2);
        while backend.renews.load(Relaxed) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            backend.renews.load(Relaxed) >= 1,
            "lease renewed while in use"
        );
        assert_eq!(backend.releases.load(Relaxed), 0);
        drop(guard);
        assert_eq!(backend.releases.load(Relaxed), 1, "released exactly once");
    }

    #[test]
    fn pcp_parses_mapped_ipv4_and_rejects_invalid_nonce() {
        let nonce = [9u8; 12];
        let mut resp = pcp_map_packet(Ipv4Addr::new(127, 0, 0, 1), &nonce, 5000, 5000, 3600);
        resp[1] = 0x81;
        resp[24..36].copy_from_slice(&nonce);
        resp[40..42].copy_from_slice(&5000u16.to_be_bytes());
        resp[42..44].copy_from_slice(&45001u16.to_be_bytes());
        resp[44..60].copy_from_slice(&ipv4_mapped_v6(Ipv4Addr::new(8, 8, 8, 8)));
        let parsed = parse_pcp_map_response(&resp, &nonce, 5000).expect("parsed");
        assert_eq!(parsed.external_port, 45001);
        assert_eq!(parsed.external_ip, IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)));
        let mut wrong = nonce;
        wrong[0] ^= 1;
        assert!(parse_pcp_map_response(&resp, &wrong, 5000).is_none());
    }

    #[test]
    fn upnp_description_prefers_wanipconnection_and_resolves_relative_control() {
        let xml = r#"<root><device><serviceList>
            <service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:2&#10;invalid</serviceType><controlURL>/invalid</controlURL></service>
            <service><serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType><controlURL>/ppp</controlURL></service>
            <service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:2</serviceType><controlURL>/ctl/IPConn</controlURL></service>
        </serviceList></device></root>"#;
        let service = parse_igd_service(xml).expect("service");
        assert!(service.service_type.contains("WANIPConnection:2"));
        let gateway = Ipv4Addr::new(192, 168, 1, 1);
        let base = resolve_upnp_url(None, "http://192.168.1.1:5000/rootDesc.xml", gateway)
            .expect("base URL");
        let control = resolve_upnp_url(Some(&base), &service.control_url, gateway)
            .expect("relative control URL");
        assert_eq!(control.addr, "192.168.1.1:5000".parse().unwrap());
        assert_eq!(control.path, "/ctl/IPConn");
    }

    #[test]
    fn upnp_url_requires_gateway_ip_but_allows_relative_and_other_port() {
        let gateway = Ipv4Addr::new(192, 168, 1, 1);
        let base = resolve_upnp_url(None, "http://192.168.1.1:5000/rootDesc.xml", gateway)
            .expect("gateway URL");
        assert_eq!(
            resolve_upnp_url(Some(&base), "/ctl/IPConn", gateway)
                .unwrap()
                .path,
            "/ctl/IPConn"
        );
        assert_eq!(
            resolve_upnp_url(Some(&base), "ctl/IPConn", gateway)
                .unwrap()
                .path,
            "/ctl/IPConn"
        );
        let other_port = resolve_upnp_url(Some(&base), "http://192.168.1.1:6000/ctl", gateway)
            .expect("same IP with a different port");
        assert_eq!(other_port.addr, "192.168.1.1:6000".parse().unwrap());
        assert!(
            resolve_upnp_url(None, "http://192.168.1.2:5000/rootDesc.xml", gateway).is_none(),
            "foreign LOCATION IPv4 rejected"
        );
        assert!(
            resolve_upnp_url(Some(&base), "http://192.168.1.2:6000/ctl", gateway).is_none(),
            "foreign controlURL IPv4 rejected"
        );
        assert!(
            resolve_upnp_url(None, "http://router.local:5000/rootDesc.xml", gateway).is_none(),
            "hostnames are rejected without DNS"
        );
        assert!(resolve_upnp_url(Some(&base), "/invalid\r\npath", gateway).is_none());
    }

    struct FakeIgd {
        addr: SocketAddr,
        actions: Arc<Mutex<Vec<String>>>,
        bodies: Arc<Mutex<Vec<String>>>,
    }

    impl FakeIgd {
        fn start(conflict: bool) -> Self {
            Self::start_with("127.0.0.1", conflict, None, false)
        }

        fn start_with(
            bind_addr: &str,
            conflict: bool,
            control_url: Option<String>,
            fail_get_ip: bool,
        ) -> Self {
            let listener = std::net::TcpListener::bind((bind_addr, 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            let actions = Arc::new(Mutex::new(Vec::new()));
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let actions_t = actions.clone();
            let bodies_t = bodies.clone();
            let control_url = control_url.unwrap_or_else(|| "/ctl/IPConn".to_string());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut content_len = 0usize;
                    let mut header_end = None;
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => raw.extend_from_slice(&buf[..n]),
                        }
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            content_len = content_length(&head).unwrap_or(0);
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let Some(end) = header_end else { continue };
                    let head = String::from_utf8_lossy(&raw[..end]).to_string();
                    let body = String::from_utf8_lossy(&raw[end..]).to_string();
                    let first = head.lines().next().unwrap_or_default();
                    let (method, path) = if first.starts_with("GET ") {
                        ("GET", first.split_whitespace().nth(1).unwrap_or("/"))
                    } else {
                        ("POST", first.split_whitespace().nth(1).unwrap_or("/"))
                    };
                    let action = if method == "GET" {
                        "GET".to_string()
                    } else if body.contains("AddPortMapping") {
                        "AddPortMapping".to_string()
                    } else if body.contains("GetExternalIPAddress") {
                        "GetExternalIPAddress".to_string()
                    } else if body.contains("DeletePortMapping") {
                        "DeletePortMapping".to_string()
                    } else {
                        "unknown".to_string()
                    };
                    actions_t
                        .lock()
                        .unwrap()
                        .push(format!("{method} {path} {action}"));
                    bodies_t.lock().unwrap().push(body.clone());
                    let (code, response_body) = if method == "GET" {
                        (
                            200,
                            format!(
                                r#"<root><device><serviceList><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>{control_url}</controlURL></service></serviceList></device></root>"#
                            ),
                        )
                    } else if action == "AddPortMapping" && conflict {
                        (
                            500,
                            r#"<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>718</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#.to_string(),
                        )
                    } else if action == "GetExternalIPAddress" && fail_get_ip {
                        (
                            500,
                            r#"<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>501</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#.to_string(),
                        )
                    } else if action == "GetExternalIPAddress" {
                        (
                            200,
                            r#"<s:Envelope><s:Body><u:GetExternalIPAddressResponse><NewExternalIPAddress>8.8.8.8</NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>"#.to_string(),
                        )
                    } else {
                        (
                            200,
                            r#"<s:Envelope><s:Body><u:Response/></s:Body></s:Envelope>"#
                                .to_string(),
                        )
                    };
                    let status = if code == 200 {
                        "200 OK"
                    } else {
                        "500 Internal Server Error"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                        response_body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                addr,
                actions,
                bodies,
            }
        }
    }

    #[test]
    fn upnp_xml_parser_handles_entities_numeric_refs_and_literal_cdata() {
        let xml = r#"<root><device><URLBase>http://127.0.0.1:5000/base&amp;v1&#47;</URLBase><serviceList><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:2</serviceType><controlURL>ctl&#47;ip?q=1&amp;r=2</controlURL></service></serviceList></device></root>"#;
        let (url_base, services) = parse_igd_description(xml).expect("description");
        assert_eq!(url_base.as_deref(), Some("http://127.0.0.1:5000/base&v1/"));
        assert_eq!(services[0].control_url, "ctl/ip?q=1&r=2");

        let cdata_xml = r#"<root><device><URLBase><![CDATA[http://127.0.0.1:5000/base&amp;v1]]></URLBase><serviceList><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:2</serviceType><controlURL><![CDATA[ctl/a&amp;b]]></controlURL></service></serviceList></device></root>"#;
        let (url_base, services) = parse_igd_description(cdata_xml).expect("cdata description");
        assert_eq!(
            url_base.as_deref(),
            Some("http://127.0.0.1:5000/base&amp;v1")
        );
        assert_eq!(services[0].control_url, "ctl/a&amp;b");

        assert_eq!(
            tag_value(r#"<x><v> 8.8.8.8&#10;</v></x>"#, "v").as_deref(),
            Some("8.8.8.8")
        );
        assert_eq!(
            tag_value(r#"<x><v><![CDATA[a&amp;b&#10;]]></v></x>"#, "v").as_deref(),
            Some("a&amp;b&#10;")
        );
        assert_eq!(
            tag_value(r#"<x><v>a&amp;b&#x63;</v></x>"#, "v").as_deref(),
            Some("a&bc")
        );
        assert!(tag_value(r#"<x><v>&unknown;</v></x>"#, "v").is_none());
        assert!(parse_igd_description(r#"<root>&unknown;</root>"#).is_none());
    }

    #[test]
    fn upnp_fake_igd_receives_decoded_control_path_and_literal_cdata_path() {
        let local = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let igd = FakeIgd::start_with(
            "127.0.0.1",
            false,
            Some(" /ctl/a&amp;b/&#x63; ".to_string()),
            false,
        );
        let location = format!("http://{}/rootDesc.xml", igd.addr);
        let guard = upnp_map_from_location(
            local,
            &location,
            Ipv4Addr::LOCALHOST,
            Duration::from_secs(2),
        )
        .expect("decoded control path");
        assert_eq!(
            guard.external(),
            SocketAddr::new("8.8.8.8".parse().unwrap(), local.port())
        );
        drop(guard);
        let actions = igd.actions.lock().unwrap().clone();
        assert!(
            actions
                .iter()
                .any(|a| a == "POST /ctl/a&b/c AddPortMapping"),
            "decoded entities reach the path: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|a| a == "POST /ctl/a&b/c DeletePortMapping"),
            "cleanup uses the same decoded path: {actions:?}"
        );

        let local_cdata = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let igd_cdata = FakeIgd::start_with(
            "127.0.0.1",
            false,
            Some(" <![CDATA[/ctl/a&amp;b]]> ".to_string()),
            false,
        );
        let location_cdata = format!("http://{}/rootDesc.xml", igd_cdata.addr);
        let guard_cdata = upnp_map_from_location(
            local_cdata,
            &location_cdata,
            Ipv4Addr::LOCALHOST,
            Duration::from_secs(2),
        )
        .expect("literal cdata control path");
        assert_eq!(
            guard_cdata.external(),
            SocketAddr::new("8.8.8.8".parse().unwrap(), local_cdata.port())
        );
        drop(guard_cdata);
        let actions_cdata = igd_cdata.actions.lock().unwrap().clone();
        assert!(
            actions_cdata
                .iter()
                .any(|a| a == "POST /ctl/a&amp;b AddPortMapping"),
            "CDATA entities stay literal: {actions_cdata:?}"
        );
        assert!(
            actions_cdata
                .iter()
                .any(|a| a == "POST /ctl/a&amp;b DeletePortMapping"),
            "cleanup uses the literal CDATA path: {actions_cdata:?}"
        );
    }

    #[test]
    fn upnp_soap_negotiation_on_loopback_releases_only_own_lease() {
        let local = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let igd = FakeIgd::start(false);
        let location = format!("http://{}/rootDesc.xml", igd.addr);
        let guard = upnp_map_from_location(
            local,
            &location,
            Ipv4Addr::LOCALHOST,
            Duration::from_secs(2),
        )
        .expect("SOAP mapping negotiated");
        assert_eq!(
            guard.external(),
            SocketAddr::new("8.8.8.8".parse().unwrap(), local.port())
        );
        assert_eq!(guard.protocol(), "UPnP-IGD");
        drop(guard);
        let actions = igd.actions.lock().unwrap().clone();
        assert_eq!(actions.len(), 4, "actions: {actions:?}");
        assert!(actions[0].ends_with("GET"));
        assert!(actions[1].ends_with("AddPortMapping"));
        assert!(actions[2].ends_with("GetExternalIPAddress"));
        assert!(actions[3].ends_with("DeletePortMapping"));
        let bodies = igd.bodies.lock().unwrap().clone();
        let delete = bodies
            .iter()
            .find(|b| b.contains("DeletePortMapping"))
            .unwrap();
        assert!(delete.contains(&format!(
            "<NewExternalPort>{}</NewExternalPort>",
            local.port()
        )));
        assert!(delete.contains("<NewProtocol>UDP</NewProtocol>"));

        let local2 = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let conflict = FakeIgd::start(true);
        let location2 = format!("http://{}/rootDesc.xml", conflict.addr);
        assert!(
            upnp_map_from_location(
                local2,
                &location2,
                Ipv4Addr::LOCALHOST,
                Duration::from_secs(2)
            )
            .is_none(),
            "conflict must not yield a guard"
        );
        let conflict_actions = conflict.actions.lock().unwrap().clone();
        assert!(
            conflict_actions
                .iter()
                .all(|a| !a.ends_with("DeletePortMapping")),
            "must not delete a pre-existing lease: {conflict_actions:?}"
        );
    }

    #[test]
    fn upnp_rejects_foreign_location_and_control_url_ip() {
        let local = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let gateway = Ipv4Addr::LOCALHOST;

        // LOCATION naming another IPv4 is rejected before any connection.
        let location_server = FakeIgd::start_with("0.0.0.0", false, None, false);
        let foreign_location = format!(
            "http://127.0.0.2:{}/rootDesc.xml",
            location_server.addr.port()
        );
        assert!(
            upnp_map_from_location(
                local,
                &foreign_location,
                gateway,
                Duration::from_millis(400)
            )
            .is_none()
        );
        assert!(
            location_server.actions.lock().unwrap().is_empty(),
            "must not connect to a LOCATION outside the gateway IP"
        );
        let hostname_location = format!(
            "http://localhost:{}/rootDesc.xml",
            location_server.addr.port()
        );
        assert!(
            upnp_map_from_location(
                local,
                &hostname_location,
                gateway,
                Duration::from_millis(400)
            )
            .is_none()
        );
        assert!(
            location_server.actions.lock().unwrap().is_empty(),
            "LOCATION hostnames must be rejected without DNS"
        );

        // controlURL naming another IPv4 is rejected before any SOAP call.
        let foreign_control = FakeIgd::start_with("0.0.0.0", false, None, false);
        let foreign_control_url = format!(
            "http://127.0.0.2:{}/ctl/IPConn",
            foreign_control.addr.port()
        );
        let desc_server = FakeIgd::start_with("127.0.0.1", false, Some(foreign_control_url), false);
        let location = format!("http://127.0.0.1:{}/rootDesc.xml", desc_server.addr.port());
        assert!(
            upnp_map_from_location(local, &location, gateway, Duration::from_millis(400)).is_none()
        );
        let desc_actions = desc_server.actions.lock().unwrap().clone();
        assert!(desc_actions.iter().any(|a| a.ends_with("GET")));
        assert!(
            desc_actions.iter().all(|a| !a.ends_with("AddPortMapping")),
            "must not issue SOAP after rejecting controlURL: {desc_actions:?}"
        );
        assert!(
            foreign_control.actions.lock().unwrap().is_empty(),
            "must not connect to a controlURL outside the gateway IP"
        );
    }

    #[test]
    fn upnp_same_ip_different_control_port_cleans_up_on_failure() {
        let local = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let gateway = Ipv4Addr::LOCALHOST;
        let control = FakeIgd::start_with("127.0.0.1", false, None, true);
        let control_url = format!("http://127.0.0.1:{}/ctl/IPConn", control.addr.port());
        let desc = FakeIgd::start_with("127.0.0.1", false, Some(control_url), false);
        assert_ne!(desc.addr.port(), control.addr.port());
        let location = format!("http://127.0.0.1:{}/rootDesc.xml", desc.addr.port());
        assert!(
            upnp_map_from_location(local, &location, gateway, Duration::from_secs(2)).is_none(),
            "GetExternalIPAddress failure must drop the mapping"
        );
        let actions = control.actions.lock().unwrap().clone();
        assert!(
            actions.iter().any(|a| a.ends_with("AddPortMapping")),
            "control port accepted: {actions:?}"
        );
        assert!(
            actions.iter().any(|a| a.ends_with("DeletePortMapping")),
            "cleanup targets the same control port: {actions:?}"
        );
    }

    #[test]
    fn http_exchange_uses_one_deadline_across_slow_reads() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            std::thread::sleep(Duration::from_millis(150));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc");
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(800));
        });
        let start = Instant::now();
        let result = http_exchange(
            addr,
            "127.0.0.1",
            "GET",
            "/",
            "",
            "",
            Duration::from_millis(220),
        );
        let elapsed = start.elapsed();
        assert!(result.is_none(), "incomplete response must time out");
        assert!(
            elapsed < Duration::from_millis(360),
            "deadline must cover the whole exchange, took {elapsed:?}"
        );
    }

    #[test]
    fn ssdp_accepts_delayed_response_inside_mx_window_and_has_http_budget() {
        assert!(SSDP_WINDOW >= Duration::from_secs(1));
        assert!(MAPPING_TIMEOUT >= PROTOCOL_STEP_TIMEOUT * 2 + SSDP_WINDOW + UPNP_HTTP_BUDGET);
        let responder = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let dest = responder.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let (n, src) = responder.recv_from(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            assert!(request.contains("MX: 1"), "request: {request}");
            std::thread::sleep(Duration::from_millis(650));
            let response = "HTTP/1.1 200 OK\r\nLOCATION: http://127.0.0.1:9/rootDesc.xml\r\n\r\n";
            let _ = responder.send_to(response.as_bytes(), src);
        });
        let start = Instant::now();
        let location =
            ssdp_location_to(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST, dest, SSDP_WINDOW)
                .expect("delayed SSDP response inside MX");
        assert_eq!(location, "http://127.0.0.1:9/rootDesc.xml");
        assert!(start.elapsed() >= Duration::from_millis(600));
        assert!(start.elapsed() < Duration::from_millis(1100));
        server.join().unwrap();
    }

    #[test]
    fn mapping_collection_honors_explicit_deadline_when_gateway_is_silent() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let start = Instant::now();
        let guard =
            map_udp_port_via_gateway(local, Ipv4Addr::LOCALHOST, Duration::from_millis(150));
        assert!(guard.is_none());
        assert!(
            start.elapsed() < Duration::from_millis(600),
            "explicit total deadline must bound silent gateway: {:?}",
            start.elapsed()
        );
    }

    struct StrictPcpRouter {
        addr: SocketAddr,
        seen: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl StrictPcpRouter {
        fn start() -> Self {
            let sock = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
            let addr = sock.local_addr().unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_t = seen.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                let mut maps = 0u32;
                while let Ok((n, src)) = sock.recv_from(&mut buf) {
                    if n < 4 || buf[0] != 2 || buf[1] != 1 {
                        continue;
                    }
                    seen_t.lock().unwrap().push(buf[..n].to_vec());
                    let lifetime = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    let nonce: [u8; 12] = buf[24..36].try_into().unwrap();
                    let internal = u16::from_be_bytes([buf[40], buf[41]]);
                    let mut resp = [0u8; 60];
                    resp[0] = 2;
                    resp[1] = 0x81;
                    resp[24..36].copy_from_slice(&nonce);
                    resp[36] = 17;
                    resp[40..42].copy_from_slice(&internal.to_be_bytes());
                    let granted_lifetime: u32 = if lifetime == 0 {
                        0
                    } else {
                        maps += 1;
                        match maps {
                            1 => 3600,
                            2 => 120,
                            _ => 4,
                        }
                    };
                    resp[4..8].copy_from_slice(&granted_lifetime.to_be_bytes());
                    if granted_lifetime > 0 {
                        resp[42..44].copy_from_slice(&45000u16.to_be_bytes());
                        resp[44..60].copy_from_slice(&ipv4_mapped_v6(Ipv4Addr::new(8, 8, 8, 8)));
                    }
                    let _ = sock.send_to(&resp, src);
                }
            });
            Self { addr, seen }
        }
    }

    #[test]
    fn pcp_wire_uses_ipv4_suggestion_and_strict_renewal_delete_fields() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = StrictPcpRouter::start();
        let guard = pcp_map(local, router.addr, Duration::from_millis(500)).expect("mapped");
        assert_eq!(guard.external(), "8.8.8.8:45000".parse().unwrap());
        let initial_delay = guard
            .backend
            .renewal_delay(Duration::from_secs(1800))
            .expect("active");
        assert_eq!(initial_delay, Duration::from_secs(1800));
        assert!(guard.renew_now());
        let shortened = guard
            .backend
            .renewal_delay(Duration::from_secs(1800))
            .expect("active");
        assert_eq!(shortened, Duration::from_secs(60), "uses granted 120s");
        assert!(guard.renew_now());
        let minimum = guard
            .backend
            .renewal_delay(Duration::from_secs(1800))
            .expect("active");
        assert_eq!(minimum, PCP_MIN_RETRY, "PCP retry floor is 4s");
        drop(guard);

        let seen = router.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 4, "initial + 2 renewals + delete");
        let nonce: [u8; 12] = seen[0][24..36].try_into().unwrap();
        let local_ip = Ipv4Addr::LOCALHOST;
        for req in &seen[..3] {
            assert_eq!(req[0], 2);
            assert_eq!(req[1], 1);
            assert_eq!(req[36], 17);
            assert_eq!(u16::from_be_bytes([req[40], req[41]]), local.port());
            assert_eq!(&req[24..36], &nonce);
            assert_eq!(&req[8..24], &ipv4_mapped_v6(local_ip));
        }
        assert_eq!(
            &seen[0][44..60],
            &ipv4_mapped_v6(Ipv4Addr::UNSPECIFIED),
            "initial MAP suggests ::ffff:0.0.0.0"
        );
        assert_eq!(u16::from_be_bytes([seen[1][42], seen[1][43]]), 45000);
        assert_eq!(
            &seen[1][44..60],
            &ipv4_mapped_v6(Ipv4Addr::new(8, 8, 8, 8)),
            "renewal reports granted IPv4"
        );
        let delete = &seen[3];
        assert_eq!(
            u32::from_be_bytes([delete[4], delete[5], delete[6], delete[7]]),
            0
        );
        assert_eq!(u16::from_be_bytes([delete[42], delete[43]]), 0);
        assert_eq!(&delete[44..60], &[0u8; 16]);
        assert_eq!(u16::from_be_bytes([delete[40], delete[41]]), local.port());
        assert_eq!(&delete[24..36], &nonce);
    }

    #[test]
    fn pcp_incompatible_family_is_released_and_not_advertised() {
        let sock = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let gateway = sock.local_addr().unwrap();
        let deletes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let deletes_t = deletes.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while let Ok((n, src)) = sock.recv_from(&mut buf) {
                if n < 44 || buf[0] != 2 || buf[1] != 1 {
                    continue;
                }
                let lifetime = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let nonce: [u8; 12] = buf[24..36].try_into().unwrap();
                let internal = u16::from_be_bytes([buf[40], buf[41]]);
                let mut resp = [0u8; 60];
                resp[0] = 2;
                resp[1] = 0x81;
                resp[24..36].copy_from_slice(&nonce);
                resp[36] = 17;
                resp[40..42].copy_from_slice(&internal.to_be_bytes());
                if lifetime == 0 {
                    deletes_t.lock().unwrap().push(buf[..n].to_vec());
                } else {
                    resp[4..8].copy_from_slice(&3600u32.to_be_bytes());
                    resp[42..44].copy_from_slice(&45000u16.to_be_bytes());
                    let ipv6 = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
                    resp[44..60].copy_from_slice(&ipv6.octets());
                }
                let _ = sock.send_to(&resp, src);
            }
        });
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        assert!(
            pcp_map(local, gateway, Duration::from_millis(500)).is_none(),
            "incompatible IPv6 grant must not be advertised"
        );
        let deletes = deletes.lock().unwrap().clone();
        assert_eq!(deletes.len(), 1, "incompatible grant is deleted");
        let delete = &deletes[0];
        assert_eq!(
            u32::from_be_bytes([delete[4], delete[5], delete[6], delete[7]]),
            0
        );
        assert_eq!(u16::from_be_bytes([delete[42], delete[43]]), 0);
        assert_eq!(&delete[44..60], &[0u8; 16]);
        assert_eq!(u16::from_be_bytes([delete[40], delete[41]]), local.port());
    }

    #[test]
    fn http_exchange_chunked_fragmented_terminates_without_eof() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            stream.flush().unwrap();
            for piece in [
                b"5\r\nhe".as_slice(),
                b"llo\r\n6\r\n world\r\n".as_slice(),
                b"0\r\n\r\n".as_slice(),
            ] {
                stream.write_all(piece).unwrap();
                stream.flush().unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
            // Keep the connection open beyond the client deadline: the client
            // must stop at the chunk terminator instead of waiting for EOF.
            std::thread::sleep(Duration::from_millis(500));
        });
        let start = Instant::now();
        let (code, body) = http_exchange(
            addr,
            "127.0.0.1",
            "GET",
            "/",
            "",
            "",
            Duration::from_millis(260),
        )
        .expect("chunked response");
        assert_eq!(code, 200);
        assert_eq!(body, "hello world");
        assert!(
            start.elapsed() < Duration::from_millis(220),
            "must terminate at chunk terminator, took {:?}",
            start.elapsed()
        );
        server.join().unwrap();
    }

    #[test]
    fn http_exchange_chunked_accepts_close_after_terminator() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ndone\r\n0\r\n\r\n",
                )
                .unwrap();
            let _ = stream.flush();
        });
        let (code, body) = http_exchange(
            addr,
            "127.0.0.1",
            "GET",
            "/",
            "",
            "",
            Duration::from_millis(500),
        )
        .expect("complete chunked response");
        assert_eq!(code, 200);
        assert_eq!(body, "done");
        server.join().unwrap();
    }

    #[test]
    fn http_exchange_rejects_truncated_responses_and_oversized_length() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let responses: [&[u8]; 3] = [
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel",
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc",
                b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n",
            ];
            for response in responses {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(response);
                    let _ = stream.flush();
                }
            }
        });
        for _ in 0..3 {
            let result = http_exchange(
                addr,
                "127.0.0.1",
                "GET",
                "/",
                "",
                "",
                Duration::from_millis(300),
            );
            assert!(result.is_none(), "truncated/oversized response rejected");
        }
        server.join().unwrap();
    }

    #[test]
    fn http_exchange_reads_close_delimited_body() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nclose body");
            let _ = stream.flush();
        });
        let (code, body) = http_exchange(
            addr,
            "127.0.0.1",
            "GET",
            "/",
            "",
            "",
            Duration::from_millis(500),
        )
        .expect("close-delimited body");
        assert_eq!(code, 200);
        assert_eq!(body, "close body");
    }

    #[test]
    fn upnp_namespace_urlbase_and_wanip_falls_back_to_wanppp() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let actions_t = actions.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut content_len = 0usize;
                let mut header_end = None;
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                    }
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        content_len = content_length(&head).unwrap_or(0);
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_len
                    {
                        break;
                    }
                }
                let Some(end) = header_end else { continue };
                let head = String::from_utf8_lossy(&raw[..end]).to_string();
                let body = String::from_utf8_lossy(&raw[end..]).to_string();
                let first = head.lines().next().unwrap_or_default();
                let method = if first.starts_with("GET ") {
                    "GET"
                } else {
                    "POST"
                };
                let path = first.split_whitespace().nth(1).unwrap_or("/");
                let action = if method == "GET" {
                    "GET"
                } else if body.contains("AddPortMapping") {
                    "AddPortMapping"
                } else if body.contains("GetExternalIPAddress") {
                    "GetExternalIPAddress"
                } else if body.contains("DeletePortMapping") {
                    "DeletePortMapping"
                } else {
                    "unknown"
                };
                actions_t
                    .lock()
                    .unwrap()
                    .push(format!("{method} {path} {action}"));
                let (code, response_body) = if method == "GET" {
                    (
                        200,
                        format!(
                            r#"<ns:root xmlns:ns="urn:schemas-upnp-org:device-1-0"><ns:device><ns:URLBase>http://{addr}/base/</ns:URLBase><ns:serviceList><ns:service><ns:serviceType>urn:schemas-upnp-org:service:WANIPConnection:2</ns:serviceType><ns:controlURL>ctl/ip</ns:controlURL></ns:service><ns:service><ns:serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</ns:serviceType><ns:controlURL>ppp</ns:controlURL></ns:service></ns:serviceList></ns:device></ns:root>"#
                        ),
                    )
                } else if path == "/base/ctl/ip" && action == "AddPortMapping" {
                    (
                        500,
                        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><e:errorCode xmlns:e="urn:schemas-upnp-org:control-1-0">501</e:errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#
                            .to_string(),
                    )
                } else if action == "GetExternalIPAddress" {
                    (
                        200,
                        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" xmlns:u="urn:schemas-upnp-org:service:WANPPPConnection:1"><s:Body><u:GetExternalIPAddressResponse><u:NewExternalIPAddress>8.8.8.8</u:NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>"#
                            .to_string(),
                    )
                } else if action == "AddPortMapping" {
                    (
                        200,
                        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" xmlns:u="urn:schemas-upnp-org:service:WANPPPConnection:1"><s:Body><u:AddPortMappingResponse/></s:Body></s:Envelope>"#
                            .to_string(),
                    )
                } else {
                    (
                        200,
                        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:Response/></s:Body></s:Envelope>"#
                            .to_string(),
                    )
                };
                let status = if code == 200 {
                    "200 OK"
                } else {
                    "500 Internal Server Error"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        let local = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let location = format!("http://{addr}/rootDesc.xml");
        let guard = upnp_map_from_location(
            local,
            &location,
            Ipv4Addr::LOCALHOST,
            Duration::from_secs(2),
        )
        .expect("WANPPP fallback after inactive WANIP");
        assert_eq!(guard.protocol(), "UPnP-IGD");
        assert_eq!(
            guard.external(),
            SocketAddr::new("8.8.8.8".parse().unwrap(), local.port())
        );
        drop(guard);
        let actions = actions.lock().unwrap().clone();
        assert!(
            actions.iter().any(|a| a == "GET /rootDesc.xml GET"),
            "actions: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|a| a == "POST /base/ctl/ip AddPortMapping"),
            "URLBase plus relative controlURL: {actions:?}"
        );
        assert!(
            actions.iter().any(|a| a == "POST /base/ppp AddPortMapping"),
            "WANPPP mapping after WANIP failure: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|a| a == "POST /base/ppp GetExternalIPAddress"),
            "actions: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|a| a == "POST /base/ppp DeletePortMapping"),
            "actions: {actions:?}"
        );
    }

    #[derive(Clone, Copy)]
    enum FakeAddOutcome {
        Ok,
        UpnpError(u16),
        TransportFailure,
    }

    struct ConflictOnceIgd {
        addr: SocketAddr,
        bodies: Arc<Mutex<Vec<String>>>,
    }

    impl ConflictOnceIgd {
        fn start(conflicts: usize, fail_get_ip: bool) -> Self {
            Self::start_with(
                move |add_calls| {
                    if add_calls <= conflicts {
                        FakeAddOutcome::UpnpError(718)
                    } else {
                        FakeAddOutcome::Ok
                    }
                },
                fail_get_ip,
            )
        }

        fn start_renewal_718() -> Self {
            Self::start_with(
                |add_calls| {
                    if add_calls > 1 {
                        FakeAddOutcome::UpnpError(718)
                    } else {
                        FakeAddOutcome::Ok
                    }
                },
                false,
            )
        }

        fn start_transport_failure_once() -> Self {
            Self::start_with(
                |add_calls| {
                    if add_calls == 2 {
                        FakeAddOutcome::TransportFailure
                    } else {
                        FakeAddOutcome::Ok
                    }
                },
                false,
            )
        }

        fn start_with(
            add_outcome: impl Fn(usize) -> FakeAddOutcome + Send + 'static,
            fail_get_ip: bool,
        ) -> Self {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
            let bodies_t = bodies.clone();
            std::thread::spawn(move || {
                let mut add_calls = 0usize;
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut content_len = 0usize;
                    let mut header_end = None;
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => raw.extend_from_slice(&buf[..n]),
                        }
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            content_len = content_length(&head).unwrap_or(0);
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let Some(end) = header_end else { continue };
                    let head = String::from_utf8_lossy(&raw[..end]).to_string();
                    let body = String::from_utf8_lossy(&raw[end..]).to_string();
                    bodies_t.lock().unwrap().push(body.clone());
                    let first = head.lines().next().unwrap_or_default();
                    let method = if first.starts_with("GET ") {
                        "GET"
                    } else {
                        "POST"
                    };
                    let (code, response_body) = if method == "GET" {
                        (
                            200,
                            r#"<root><device><serviceList><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>/ctl</controlURL></service></serviceList></device></root>"#
                                .to_string(),
                        )
                    } else if body.contains("AddPortMapping") {
                        add_calls += 1;
                        match add_outcome(add_calls) {
                            FakeAddOutcome::TransportFailure => {
                                // Close without a response so the client sees a transport failure.
                                continue;
                            }
                            FakeAddOutcome::UpnpError(error_code) => (
                                500,
                                format!(
                                    r#"<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>{error_code}</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#
                                ),
                            ),
                            FakeAddOutcome::Ok => (
                                200,
                                r#"<s:Envelope><s:Body><u:AddPortMappingResponse/></s:Body></s:Envelope>"#
                                    .to_string(),
                            ),
                        }
                    } else if body.contains("GetExternalIPAddress") {
                        if fail_get_ip {
                            (
                                500,
                                r#"<s:Envelope><s:Body><s:Fault><detail><UPnPError><e:errorCode>501</e:errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#
                                    .to_string(),
                            )
                        } else {
                            (
                                200,
                                r#"<s:Envelope><s:Body><u:GetExternalIPAddressResponse><NewExternalIPAddress>8.8.8.8</NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>"#
                                    .to_string(),
                            )
                        }
                    } else {
                        (
                            200,
                            r#"<s:Envelope><s:Body><u:Response/></s:Body></s:Envelope>"#
                                .to_string(),
                        )
                    };
                    let status = if code == 200 {
                        "200 OK"
                    } else {
                        "500 Internal Server Error"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                        response_body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self { addr, bodies }
        }
    }

    #[test]
    fn upnp_soap_718_tries_alternative_port_and_cleans_only_own_lease() {
        let local = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let alt = {
            let next = local.port().wrapping_add(1);
            if next == 0 {
                local.port().wrapping_add(2)
            } else {
                next
            }
        };
        let igd = ConflictOnceIgd::start(1, false);
        let location = format!("http://{}/rootDesc.xml", igd.addr);
        let guard = upnp_map_from_location(
            local,
            &location,
            Ipv4Addr::LOCALHOST,
            Duration::from_secs(2),
        )
        .expect("mapping on alternative external port");
        assert_eq!(
            guard.external(),
            SocketAddr::new("8.8.8.8".parse().unwrap(), alt)
        );
        drop(guard);
        let bodies = igd.bodies.lock().unwrap().clone();
        let adds: Vec<_> = bodies
            .iter()
            .filter(|b| b.contains("AddPortMapping"))
            .collect();
        assert_eq!(adds.len(), 2, "one 718 attempt plus one success");
        for body in &adds {
            assert!(
                body.contains(&format!(
                    "<NewInternalPort>{}</NewInternalPort>",
                    local.port()
                )),
                "same internal port: {body}"
            );
        }
        assert!(adds[0].contains(&format!(
            "<NewExternalPort>{}</NewExternalPort>",
            local.port()
        )));
        assert!(adds[1].contains(&format!("<NewExternalPort>{alt}</NewExternalPort>")));
        let deletes: Vec<_> = bodies
            .iter()
            .filter(|b| b.contains("DeletePortMapping"))
            .collect();
        assert_eq!(deletes.len(), 1);
        assert!(
            deletes[0].contains(&format!("<NewExternalPort>{alt}</NewExternalPort>")),
            "delete uses the lease we created: {}",
            deletes[0]
        );

        // Alternative port picked, then GetExternalIPAddress fails: cleanup
        // must delete only the alternative lease we just created.
        let local2 = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let alt2 = {
            let next = local2.port().wrapping_add(1);
            if next == 0 {
                local2.port().wrapping_add(2)
            } else {
                next
            }
        };
        let igd2 = ConflictOnceIgd::start(1, true);
        let location2 = format!("http://{}/rootDesc.xml", igd2.addr);
        assert!(
            upnp_map_from_location(
                local2,
                &location2,
                Ipv4Addr::LOCALHOST,
                Duration::from_secs(2)
            )
            .is_none()
        );
        let bodies2 = igd2.bodies.lock().unwrap().clone();
        let deletes2: Vec<_> = bodies2
            .iter()
            .filter(|b| b.contains("DeletePortMapping"))
            .collect();
        assert_eq!(deletes2.len(), 1);
        assert!(deletes2[0].contains(&format!("<NewExternalPort>{alt2}</NewExternalPort>")));

        // All attempts conflict: no lease belongs to the app, so no Delete.
        let local3 = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let igd3 = ConflictOnceIgd::start(100, false);
        let location3 = format!("http://{}/rootDesc.xml", igd3.addr);
        assert!(
            upnp_map_from_location(
                local3,
                &location3,
                Ipv4Addr::LOCALHOST,
                Duration::from_secs(2)
            )
            .is_none()
        );
        let bodies3 = igd3.bodies.lock().unwrap().clone();
        let adds3 = bodies3
            .iter()
            .filter(|b| b.contains("AddPortMapping"))
            .count();
        assert_eq!(adds3, MAX_UPNP_PORT_ATTEMPTS as usize);
        assert!(
            bodies3.iter().all(|b| !b.contains("DeletePortMapping")),
            "must not delete a pre-existing lease on 718"
        );
    }

    #[test]
    fn upnp_718_on_renewal_forgets_lease_and_skips_delete_on_drop() {
        let local = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let igd = ConflictOnceIgd::start_renewal_718();
        let location = format!("http://{}/rootDesc.xml", igd.addr);
        let guard = upnp_map_from_location(
            local,
            &location,
            Ipv4Addr::LOCALHOST,
            Duration::from_secs(2),
        )
        .expect("initial mapping succeeds");
        assert_eq!(
            guard.external(),
            SocketAddr::new("8.8.8.8".parse().unwrap(), local.port())
        );
        assert!(!guard.renew_now(), "718 renewal means the lease is lost");
        assert!(
            guard
                .backend
                .renewal_delay(Duration::from_secs(1))
                .is_none(),
            "renewal loop stops after 718"
        );
        assert!(!guard.renew_now(), "a lost lease must not be recreated");
        drop(guard);
        let bodies = igd.bodies.lock().unwrap().clone();
        let adds = bodies
            .iter()
            .filter(|b| b.contains("AddPortMapping"))
            .count();
        assert_eq!(adds, 2, "initial Add plus one renewal attempt only");
        assert!(
            bodies.iter().all(|b| !b.contains("DeletePortMapping")),
            "must not delete a lease that no longer belongs to the app"
        );
    }

    #[test]
    fn upnp_transport_failure_on_renewal_is_retried_and_lease_still_cleaned() {
        let local = UdpSocket::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let igd = ConflictOnceIgd::start_transport_failure_once();
        let location = format!("http://{}/rootDesc.xml", igd.addr);
        let guard = upnp_map_from_location(
            local,
            &location,
            Ipv4Addr::LOCALHOST,
            Duration::from_secs(2),
        )
        .expect("initial mapping succeeds");
        assert!(!guard.renew_now(), "transport failure is not a renewal");
        assert!(
            guard
                .backend
                .renewal_delay(Duration::from_secs(1))
                .is_some(),
            "transport failure remains recoverable"
        );
        assert!(
            guard.renew_now(),
            "next renewal succeeds after transport failure"
        );
        drop(guard);
        let bodies = igd.bodies.lock().unwrap().clone();
        let adds = bodies
            .iter()
            .filter(|b| b.contains("AddPortMapping"))
            .count();
        assert_eq!(adds, 3, "initial Add + failed renewal + successful renewal");
        let deletes: Vec<_> = bodies
            .iter()
            .filter(|b| b.contains("DeletePortMapping"))
            .collect();
        assert_eq!(deletes.len(), 1, "own lease still cleaned on drop");
        assert!(deletes[0].contains(&format!(
            "<NewExternalPort>{}</NewExternalPort>",
            local.port()
        )));
    }
}
