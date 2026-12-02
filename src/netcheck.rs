//! Upload speed check: POSTs a few MB to Cloudflare's public speed-test endpoint (no account,
//! no personal data — only random bytes). Used to size the per-viewer bitrate (D6).

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const HOST: &str = "speed.cloudflare.com";
const BYTES: usize = 8 * 1024 * 1024;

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
