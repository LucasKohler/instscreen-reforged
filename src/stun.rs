//! Minimal STUN binding client (RFC 5389) to learn our public IPv4:port (srflx candidate).

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAGIC: u32 = 0x2112_A442;
pub const SERVERS: [&str; 3] = [
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.cloudflare.com:3478",
];

static CUSTOM_SERVERS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Overrides the STUN server list (empty restores `SERVERS`).
pub fn set_servers(servers: Vec<String>) {
    if let Ok(mut g) = CUSTOM_SERVERS.lock() {
        *g = servers;
    }
}

fn active_servers() -> Vec<String> {
    if let Ok(g) = CUSTOM_SERVERS.lock()
        && !g.is_empty()
    {
        return g.clone();
    }
    SERVERS.iter().map(|s| (*s).to_string()).collect()
}

/// True for a routable unicast address that can be advertised as an external ICE candidate.
/// Loopback, unspecified, private, CGNAT, link-local, multicast, broadcast and
/// documentation/TEST-NET ranges (including IPv4 TEST-NET and IPv6 2001:db8::/32) are rejected.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            let cgnat = o[0] == 100 && (64..128).contains(&o[1]);
            let this_net = o[0] == 0;
            let ietf_proto = o[0] == 192 && o[1] == 0 && o[2] == 0;
            let benchmark = o[0] == 198 && (o[1] == 18 || o[1] == 19);
            let six_to_four_relay = o[0] == 192 && o[1] == 88 && o[2] == 99;
            let reserved = o[0] >= 240;
            !(v.is_private()
                || v.is_link_local()
                || v.is_loopback()
                || v.is_unspecified()
                || v.is_multicast()
                || v.is_broadcast()
                || v.is_documentation()
                || cgnat
                || this_net
                || ietf_proto
                || benchmark
                || six_to_four_relay
                || reserved)
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let s = v.segments();
            let global_unicast = (s[0] & 0xe000) == 0x2000;
            let documentation = (s[0] == 0x2001 && s[1] == 0x0db8) || (s[0] & 0xfff0) == 0x3ff0;
            let link_local = (s[0] & 0xffc0) == 0xfe80;
            let site_local = (s[0] & 0xffc0) == 0xfec0;
            let unique_local = (s[0] & 0xfe00) == 0xfc00;
            global_unicast
                && !documentation
                && !v.is_loopback()
                && !v.is_unspecified()
                && !v.is_multicast()
                && !link_local
                && !site_local
                && !unique_local
        }
    }
}

pub fn request(txid: [u8; 12]) -> [u8; 20] {
    let mut m = [0u8; 20];
    m[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // Binding Request
    m[4..8].copy_from_slice(&MAGIC.to_be_bytes());
    m[8..20].copy_from_slice(&txid);
    m
}

/// Parses a Binding Success Response and returns XOR-MAPPED-ADDRESS (or MAPPED-ADDRESS).
pub fn parse_response(buf: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if buf.len() < 20
        || buf[0..2] != [0x01, 0x01]
        || buf[4..8] != MAGIC.to_be_bytes()
        || &buf[8..20] != txid
    {
        return None;
    }
    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let body = buf.get(20..20 + len)?;
    let mut i = 0;
    let mut mapped = None;
    while i + 4 <= body.len() {
        let ty = u16::from_be_bytes([body[i], body[i + 1]]);
        let l = u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize;
        let v = body.get(i + 4..i + 4 + l)?;
        if (ty == 0x0020 || ty == 0x0001) && v.len() >= 8 {
            let xor = ty == 0x0020;
            let mut port = u16::from_be_bytes([v[2], v[3]]);
            if xor {
                port ^= (MAGIC >> 16) as u16;
            }
            let ip = match v[1] {
                1 => {
                    let mut o = [v[4], v[5], v[6], v[7]];
                    if xor {
                        for (b, m) in o.iter_mut().zip(MAGIC.to_be_bytes()) {
                            *b ^= m;
                        }
                    }
                    IpAddr::V4(Ipv4Addr::from(o))
                }
                2 if v.len() >= 20 => {
                    let mut o: [u8; 16] = v[4..20].try_into().ok()?;
                    if xor {
                        let mut key = [0u8; 16];
                        key[..4].copy_from_slice(&MAGIC.to_be_bytes());
                        key[4..].copy_from_slice(txid);
                        for (b, k) in o.iter_mut().zip(key) {
                            *b ^= k;
                        }
                    }
                    IpAddr::V6(Ipv6Addr::from(o))
                }
                _ => return None,
            };
            let a = SocketAddr::new(ip, port);
            if xor {
                return Some(a);
            }
            mapped = Some(a);
        }
        i += 4 + ((l + 3) & !3);
    }
    mapped
}

/// Asks public STUN servers for our mapped address. Blocks up to `timeout`.
pub fn public_addr(sock: &UdpSocket, timeout: Duration) -> Option<SocketAddr> {
    let v4 = sock.local_addr().ok()?.is_ipv4();
    let txid: [u8; 12] = rand::random();
    let req = request(txid);
    let mut targets = Vec::new();
    for s in active_servers() {
        if let Ok(addrs) = s.to_socket_addrs() {
            for a in addrs.filter(|a| a.is_ipv4() == v4).take(1) {
                let _ = sock.send_to(&req, a);
                targets.push(a);
            }
        }
    }
    if targets.is_empty() {
        return None;
    }
    let start = Instant::now();
    let end = start + timeout;
    let retries = [start + timeout / 3, start + (timeout * 2) / 3];
    let mut next_retry = 0usize;
    let mut buf = [0u8; 512];
    let old = sock.read_timeout().ok().flatten();
    let mut result = None;
    while Instant::now() < end {
        let now = Instant::now();
        while next_retry < retries.len() && now >= retries[next_retry] {
            next_retry += 1;
            for &a in &targets {
                let _ = sock.send_to(&req, a);
            }
        }
        let next_wake = retries.get(next_retry).copied().unwrap_or(end).min(end);
        let _ = sock.set_read_timeout(Some(
            next_wake
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
        ));
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(a) = parse_response(&buf[..n], &txid)
                    && is_public_ip(a.ip())
                {
                    result = Some(a);
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset
                ) =>
            {
                // Keep waiting until deadline (Windows raises WSAECONNRESET on ICMP unreachable).
                continue;
            }
            Err(_) => break,
        }
    }
    let _ = sock.set_read_timeout(old);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn xor_mapped_v4() {
        let txid = [7u8; 12];
        let ip = [8u8, 8, 8, 8];
        let port: u16 = 54321;
        let mut attr = vec![0x00, 0x20, 0x00, 0x08, 0x00, 0x01];
        attr.extend_from_slice(&(port ^ 0x2112).to_be_bytes());
        for (b, m) in ip.iter().zip(MAGIC.to_be_bytes()) {
            attr.push(b ^ m);
        }
        let mut msg = vec![0x01, 0x01];
        msg.extend_from_slice(&(attr.len() as u16).to_be_bytes());
        msg.extend_from_slice(&MAGIC.to_be_bytes());
        msg.extend_from_slice(&txid);
        msg.extend_from_slice(&attr);
        assert_eq!(
            parse_response(&msg, &txid),
            Some("8.8.8.8:54321".parse().unwrap())
        );
        assert_eq!(parse_response(&msg, &[0u8; 12]), None);
    }

    #[test]
    fn public_address_validation_rejects_non_routable_and_documentation() {
        let v = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(is_public_ip(v("8.8.8.8")));
        assert!(is_public_ip(v("2804:14d:5c40::1")));
        for bad in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.2",
            "100.64.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "ff02::1",
            "2001:db8::1",
            "3fff::1",
            "::ffff:203.0.113.1",
        ] {
            assert!(!is_public_ip(v(bad)), "must reject {bad}");
        }
    }

    #[test]
    fn public_addr_answers_from_loopback_stun_server() {
        let server = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let server_addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 128];
            let (n, src) = server.recv_from(&mut buf).unwrap();
            assert!(n >= 20, "binding request");
            let txid: [u8; 12] = buf[8..20].try_into().unwrap();
            let ip = [8u8, 8, 8, 8];
            let port: u16 = 54321;
            let mut attr = vec![0x00, 0x20, 0x00, 0x08, 0x00, 0x01];
            attr.extend_from_slice(&(port ^ 0x2112).to_be_bytes());
            for (b, m) in ip.iter().zip(MAGIC.to_be_bytes()) {
                attr.push(b ^ m);
            }
            let mut msg = vec![0x01, 0x01];
            msg.extend_from_slice(&(attr.len() as u16).to_be_bytes());
            msg.extend_from_slice(&MAGIC.to_be_bytes());
            msg.extend_from_slice(&txid);
            msg.extend_from_slice(&attr);
            let _ = server.send_to(&msg, src);
        });
        let client = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        set_servers(vec![server_addr.to_string()]);
        let got = public_addr(&client, Duration::from_millis(500));
        set_servers(Vec::new());
        handle.join().unwrap();
        assert_eq!(got, Some("8.8.8.8:54321".parse().unwrap()));
    }

    #[test]
    fn xor_mapped_v6() {
        let txid = [9u8; 12];
        let ip: Ipv6Addr = "2804:14d:5c40:4bc4::11a8".parse().unwrap();
        let port: u16 = 60123;
        let mut key = [0u8; 16];
        key[..4].copy_from_slice(&MAGIC.to_be_bytes());
        key[4..].copy_from_slice(&txid);
        let mut attr = vec![0x00, 0x20, 0x00, 0x14, 0x00, 0x02];
        attr.extend_from_slice(&(port ^ 0x2112).to_be_bytes());
        for (b, k) in ip.octets().iter().zip(key) {
            attr.push(b ^ k);
        }
        let mut msg = vec![0x01, 0x01];
        msg.extend_from_slice(&(attr.len() as u16).to_be_bytes());
        msg.extend_from_slice(&MAGIC.to_be_bytes());
        msg.extend_from_slice(&txid);
        msg.extend_from_slice(&attr);
        assert_eq!(
            parse_response(&msg, &txid),
            Some(SocketAddr::new(IpAddr::V6(ip), port))
        );
    }
}
