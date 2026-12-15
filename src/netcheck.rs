//! Upload speed check: POSTs a few MB to Cloudflare's public speed-test endpoint (no account,
//! no personal data — only random bytes). Used to size the per-viewer bitrate (D6).
//!
//! Also owns the bounded, in-process UPnP-IGD and NAT-PMP/PCP port mapping used by ICE
//! gathering on the Internet route. No third-party router crate is required: the wire
//! protocols are small and keeping them here makes them testable against a loopback router
//! and keeps both Windows and Linux builds on the same dependency graph.

use anyhow::{Context, Result, bail};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const HOST: &str = "speed.cloudflare.com";
const BYTES: usize = 8 * 1024 * 1024;

/// Lifetime requested for every port mapping. Renewed in the background while the session owns
/// the mapping, and explicitly removed when the guard is dropped (close, error or cancellation).
pub(crate) const MAPPING_LEASE: Duration = Duration::from_secs(3600);
/// Total budget for router discovery + mapping on one socket. The STUN fallback has its own
/// bounded budget and only runs when no valid mapping was obtained.
pub(crate) const MAPPING_TIMEOUT: Duration = Duration::from_millis(900);
/// Longest a single UDP protocol reply (NAT-PMP/PCP) or SSDP/HTTP step may wait.
const PROTOCOL_STEP_TIMEOUT: Duration = Duration::from_millis(250);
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
        let thread_backend = backend.clone();
        let thread_stop = stop.clone();
        let handle = std::thread::Builder::new()
            .name("instscreen-portmap".into())
            .spawn(move || {
                let (lock, cv) = &*thread_stop;
                let mut stopped = match lock.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                let mut wait = interval;
                while !*stopped {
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
                    wait = if renewed {
                        interval
                    } else {
                        interval
                            .min(Duration::from_secs(30))
                            .max(Duration::from_millis(100))
                    };
                    stopped = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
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

/// Tries NAT-PMP, PCP and UPnP-IGD in that order, each inside the shared time budget.
fn map_udp_port_via_gateway(
    local: SocketAddr,
    gateway: Ipv4Addr,
    timeout: Duration,
) -> Option<PortMappingGuard> {
    let start = Instant::now();
    let remaining = |start: Instant| timeout.saturating_sub(start.elapsed());
    let pmp_gateway = SocketAddr::new(IpAddr::V4(gateway), NAT_PMP_PORT);
    let step = PROTOCOL_STEP_TIMEOUT.min(timeout);
    if let Some(g) = nat_pmp_map(local, pmp_gateway, step) {
        return Some(g);
    }
    let rem = remaining(start);
    if !rem.is_zero()
        && let Some(g) = pcp_map(local, pmp_gateway, PROTOCOL_STEP_TIMEOUT.min(rem))
    {
        return Some(g);
    }
    let rem = remaining(start);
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
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
        None
    }

    fn send_map(&self, external_port: u16, lifetime_secs: u32) -> bool {
        let mut req = [0u8; 12];
        req[1] = 1; // UDP mapping opcode
        let internal = self.local.port();
        req[4..6].copy_from_slice(&internal.to_be_bytes());
        req[6..8].copy_from_slice(&external_port.to_be_bytes());
        req[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());
        let Some(resp) = self.exchange(&req, self.timeout) else {
            return false;
        };
        if resp.len() < 16 || resp[0] != 0 || resp[1] != 129 {
            return false;
        }
        let result = u16::from_be_bytes([resp[2], resp[3]]);
        if result != 0 {
            return false;
        }
        let internal_resp = u16::from_be_bytes([resp[8], resp[9]]);
        let external_resp = u16::from_be_bytes([resp[10], resp[11]]);
        let lifetime_resp = u32::from_be_bytes([resp[12], resp[13], resp[14], resp[15]]);
        if internal_resp != internal || lifetime_resp == 0 {
            return false;
        }
        if external_resp != external_port {
            // The router granted a different endpoint; release that new lease
            // explicitly instead of losing the only reference to it.
            self.delete_port(external_resp);
            return false;
        }
        true
    }

    fn delete_port(&self, external_port: u16) {
        let mut req = [0u8; 12];
        req[1] = 1;
        let internal = self.local.port();
        req[4..6].copy_from_slice(&internal.to_be_bytes());
        req[6..8].copy_from_slice(&external_port.to_be_bytes());
        // lifetime remains 0: delete mapping.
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
        self.delete_port(self.external_port.load(Relaxed));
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
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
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
                    return None;
                }
            }
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    let (external_port, lifetime_secs) = mapped?;
    let backend = Arc::new(NatPmpBackend {
        local,
        gateway,
        external_port: AtomicU16::new(external_port),
        timeout: timeout.min(PROTOCOL_STEP_TIMEOUT),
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
        return Some(IpAddr::V4(Ipv4Addr::new(
            bytes[12], bytes[13], bytes[14], bytes[15],
        )));
    }
    let octets: [u8; 16] = bytes[..16].try_into().ok()?;
    let ip = Ipv6Addr::from(octets);
    (!ip.is_unspecified()).then_some(IpAddr::V6(ip))
}

fn pcp_map_packet(
    local_ip: Ipv4Addr,
    nonce: &[u8; 12],
    internal_port: u16,
    external_port: u16,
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
    p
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
    if internal_port != local_port || external_port == 0 || lifetime_secs == 0 {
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
}

impl PcpBackend {
    fn send_map(&self, lifetime_secs: u32) -> bool {
        let IpAddr::V4(local_ip) = self.local.ip() else {
            return false;
        };
        let external_port = self.external_port.load(Relaxed);
        let req = pcp_map_packet(
            local_ip,
            &self.nonce,
            self.local.port(),
            external_port,
            lifetime_secs,
        );
        let Some(resp) = pcp_exchange(self.local, self.gateway, &req, self.timeout) else {
            return false;
        };
        let Some(parsed) = parse_pcp_map_response(&resp, &self.nonce, self.local.port()) else {
            return false;
        };
        if parsed.external_port != external_port || parsed.external_ip != self.external_ip {
            // PCP granted a different endpoint; delete the new lease by its
            // granted port instead of dropping the only reference to it.
            self.delete_port(parsed.external_port);
            return false;
        }
        true
    }

    fn delete_port(&self, external_port: u16) {
        let IpAddr::V4(local_ip) = self.local.ip() else {
            return;
        };
        let req = pcp_map_packet(local_ip, &self.nonce, self.local.port(), external_port, 0);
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
        self.delete_port(self.external_port.load(Relaxed));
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
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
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
    let req = pcp_map_packet(
        local_ip,
        &nonce,
        local.port(),
        local.port(),
        MAPPING_LEASE.as_secs() as u32,
    );
    let resp = pcp_exchange(local, gateway, &req, timeout)?;
    let parsed = parse_pcp_map_response(&resp, &nonce, local.port())?;
    let backend = Arc::new(PcpBackend {
        local,
        gateway,
        nonce,
        external_ip: parsed.external_ip,
        external_port: AtomicU16::new(parsed.external_port),
        timeout: timeout.min(PROTOCOL_STEP_TIMEOUT),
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
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(local), 0)).ok()?;
    set_multicast_if(&sock, local);
    let dest: SocketAddr = SSDP_ADDR.parse().ok()?;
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
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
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
    if raw.is_empty() {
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

fn tag_value(xml: &str, tag: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let open = format!("<{}>", tag.to_ascii_lowercase());
    let close = format!("</{}>", tag.to_ascii_lowercase());
    let start = lower.find(&open)? + open.len();
    let end = start + lower[start..].find(&close)?;
    Some(decode_xml_entities(xml.get(start..end)?.trim()).unwrap_or_default())
}

fn decode_xml_entities(text: &str) -> Option<String> {
    Some(
        text.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"),
    )
}

fn parse_igd_service(xml: &str) -> Option<IgdService> {
    let lower = xml.to_ascii_lowercase();
    let mut pos = 0usize;
    let mut ppp_fallback: Option<IgdService> = None;
    while let Some(rel) = lower[pos..].find("<service>") {
        let start = pos + rel;
        let Some(end_rel) = lower[start..].find("</service>") else {
            break;
        };
        let end = start + end_rel + "</service>".len();
        let block = &xml[start..end];
        let service_type = tag_value(block, "serviceType").unwrap_or_default();
        let control_url = tag_value(block, "controlURL").unwrap_or_default();
        if !control_url.is_empty() {
            let service = IgdService {
                service_type: service_type.clone(),
                control_url,
            };
            if service_type.contains("WANIPConnection") {
                return Some(service);
            }
            if service_type.contains("WANPPPConnection") && ppp_fallback.is_none() {
                ppp_fallback = Some(service);
            }
        }
        pos = end;
    }
    ppp_fallback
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
    let _ = stream.set_read_timeout(Some(write_timeout));
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n{extra_headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let _ = stream.flush();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if buf.len() >= MAX_HTTP_BYTES {
            break;
        }
        let rem = remaining();
        if rem.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(rem.max(Duration::from_millis(1))));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some((head, body)) = split_http(&buf)
                    && let Some(len) = content_length(head)
                    && body.len() >= len
                {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                break;
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n")?;
    if let Some(len) = content_length(head)
        && body.len() < len
    {
        return None;
    }
    let code = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    Some((code, body.to_string()))
}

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

fn soap_call(
    addr: SocketAddr,
    host_header: &str,
    path: &str,
    service_type: &str,
    action: &str,
    body_xml: &str,
    timeout: Duration,
) -> Option<String> {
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
    let (code, body) = http_exchange(
        addr,
        host_header,
        "POST",
        path,
        &headers,
        &envelope,
        timeout,
    )?;
    if code != 200 || body.contains("UPnPError") || body.contains("<errorCode>") {
        return None;
    }
    Some(body)
}

struct UpnpBackend {
    local: SocketAddr,
    gateway: Ipv4Addr,
    control: UpnpUrl,
    service_type: String,
    external_port: u16,
    timeout: Duration,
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

    fn soap(&self, action: &str, body: &str, timeout: Duration) -> Option<String> {
        let (addr, host_header, path) = self.target()?;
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

    fn add_mapping_body(&self) -> String {
        format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{}</NewExternalPort><NewProtocol>UDP</NewProtocol><NewInternalPort>{}</NewInternalPort><NewInternalClient>{}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>instscreen</NewPortMappingDescription><NewLeaseDuration>{}</NewLeaseDuration>",
            self.external_port,
            self.local.port(),
            self.local.ip(),
            MAPPING_LEASE.as_secs()
        )
    }

    fn add_mapping(&self, timeout: Duration) -> Option<String> {
        self.soap("AddPortMapping", &self.add_mapping_body(), timeout)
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
        self.add_mapping(self.timeout).is_some()
    }

    fn release(&self) {
        self.delete_mapping();
    }
}

fn upnp_map(local: SocketAddr, gateway: Ipv4Addr, timeout: Duration) -> Option<PortMappingGuard> {
    let IpAddr::V4(local_ip) = local.ip() else {
        return None;
    };
    let start = Instant::now();
    let remaining = || timeout.saturating_sub(start.elapsed());
    let location = ssdp_location(local_ip, gateway, remaining().min(timeout / 2))?;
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
    let start = Instant::now();
    let remaining = || timeout.saturating_sub(start.elapsed());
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
        rem.min(timeout / 2),
    )?;
    if code != 200 {
        return None;
    }
    let service = parse_igd_service(&desc)?;
    let control = resolve_upnp_url(Some(&location), &service.control_url, gateway)?;
    let backend_template = UpnpBackend {
        local,
        gateway,
        control,
        service_type: service.service_type.clone(),
        external_port: local.port(),
        timeout: PROTOCOL_STEP_TIMEOUT,
    };
    let rem = remaining();
    if rem.is_zero() {
        return None;
    }
    // Only after this AddPortMapping succeeds is there a lease owned by the app;
    // failures before it (including a conflict with a pre-existing mapping) must
    // never issue DeletePortMapping.
    backend_template.add_mapping(rem.min(PROTOCOL_STEP_TIMEOUT))?;
    let rem = remaining();
    if rem.is_zero() {
        backend_template.delete_mapping();
        return None;
    }
    let Some(body) = backend_template.get_external_ip(rem.min(PROTOCOL_STEP_TIMEOUT)) else {
        backend_template.delete_mapping();
        return None;
    };
    let Some(external_ip) =
        tag_value(&body, "NewExternalIPAddress").and_then(|s| s.parse::<IpAddr>().ok())
    else {
        backend_template.delete_mapping();
        return None;
    };
    if !external_ip.is_ipv4() {
        backend_template.delete_mapping();
        return None;
    }
    let backend = Arc::new(backend_template);
    PortMappingGuard::from_backend(
        SocketAddr::new(external_ip, local.port()),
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
        release_rx: mpsc::Receiver<(u16, u32)>,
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
                            let lifetime = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
                            if internal != internal_expected {
                                continue;
                            }
                            if lifetime == 0 {
                                let _ = tx.send((internal, lifetime));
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
        let (internal, lifetime) = router
            .release_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("release packet");
        assert_eq!(internal, local.port());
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
        deletes_rx: mpsc::Receiver<(u16, u16)>,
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
                                let _ = tx.send((internal, requested));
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
    fn nat_pmp_renewal_with_new_port_releases_new_lease() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = ChangingNatPmpRouter::start(local.port());
        let guard = nat_pmp_map(local, router.addr, Duration::from_millis(500)).expect("mapped");
        assert_eq!(guard.external(), "8.8.8.8:45000".parse().unwrap());
        assert!(
            !guard.renew_now(),
            "endpoint change is not reported as a successful renewal"
        );
        let (internal, deleted) = router
            .deletes_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("new granted lease released");
        assert_eq!(internal, local.port());
        assert_eq!(deleted, 45001, "delete targets the newly granted port");
        drop(guard);
        let (_, old) = router
            .deletes_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("old lease released on drop");
        assert_eq!(old, 45000);
    }

    struct ChangingPcpRouter {
        addr: SocketAddr,
        deletes_rx: mpsc::Receiver<u16>,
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
                        let _ = tx.send(requested);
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
    fn pcp_renewal_with_new_port_releases_new_lease() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = ChangingPcpRouter::start();
        let guard = pcp_map(local, router.addr, Duration::from_millis(500)).expect("mapped");
        assert_eq!(guard.external(), "8.8.8.8:45000".parse().unwrap());
        assert!(
            !guard.renew_now(),
            "endpoint change is not reported as a successful renewal"
        );
        let deleted = router
            .deletes_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("new granted lease released");
        assert_eq!(deleted, 45001, "delete targets the newly granted port");
        drop(guard);
        let old = router
            .deletes_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("old lease released on drop");
        assert_eq!(old, 45000);
    }

    #[test]
    fn nat_pmp_discards_non_public_external_address_and_releases_mapping() {
        let ice = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let local = ice.local_addr().unwrap();
        let router = FakeRouter::start(local.port(), 45000, [192, 168, 1, 10]);
        let guard = nat_pmp_map(local, router.addr, Duration::from_millis(500));
        assert!(guard.is_none(), "private mapped address must be discarded");
        let (internal, lifetime) = router
            .release_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("invalid mapping released");
        assert_eq!(internal, local.port());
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
}
