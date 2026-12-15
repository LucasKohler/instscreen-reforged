//! Signaling: how a viewer's SDP offer reaches the host. Only SDP/ICE travels here, never media.
//! - LAN: the host accepts `POST /offer` itself (HttpServer, native viewer only; no page is served).
//! - Internet: encrypted messages through a public MQTT-over-WebSocket broker (Relay, see relay.rs).

use anyhow::{Result, bail};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::rtc::{Hub, OfferRoute};

pub use crate::relay::{Relay, RelayConfig};

pub struct HttpServer {
    server: Arc<tiny_http::Server>,
    thread: Option<JoinHandle<()>>,
    pub port: u16,
}

#[derive(serde::Deserialize)]
struct OfferReq {
    sdp: serde_json::Value,
    #[serde(default)]
    name: String,
    t: String,
}

/// Constant-time compare so the token can't be guessed byte by byte.
pub fn token_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Handles one signaling request (shared by HTTP and relay). Returns (status, json).
/// `route` is the transport that delivered this request (HTTP LAN vs MQTT
/// brokers), passed explicitly by the caller: it selects reflexive gathering
/// for the answer and is never inferred from the SDP or token.
pub fn handle_offer(hub: &Arc<Hub>, token: &str, body: &str, route: OfferRoute) -> (u16, String) {
    let req: OfferReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return (400, r#"{"error":"pedido inválido"}"#.into()),
    };
    if !token_eq(&req.t, token) {
        return (
            403,
            r#"{"error":"Link inválido ou expirado. Peça um link novo para quem transmite."}"#
                .into(),
        );
    }
    // No transmitter grant, no media on any route: LAN HTTP offers are
    // held at the door (the hub re-checks at reservation/insertion, so
    // an offer racing a loss still cannot register a peer).
    if !hub.media_open() {
        return (
            200,
            "{\"wait\":\"Aguardando admissão de quem transmite…\"}".into(),
        );
    }
    if let Some(wait) = hub.knock(&req.name) {
        return (200, serde_json::json!({ "wait": wait }).to_string());
    }
    match hub.accept_offer(&req.sdp.to_string(), &req.name, route) {
        Ok(answer) => (200, format!(r#"{{"answer":{answer}}}"#)),
        Err(e) => (
            409,
            serde_json::json!({ "error": e.to_string() }).to_string(),
        ),
    }
}

const MAX_HTTP_WORKERS: usize = 32;

struct WorkerGuard(Arc<AtomicUsize>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

impl HttpServer {
    pub fn start(port: u16, hub: Arc<Hub>, token: String) -> Result<Self> {
        let last_port = port.saturating_add(9);
        let mut server = None;
        for p in port..=last_port {
            if let Ok(s) = tiny_http::Server::http(("0.0.0.0", p)) {
                server = Some((s, p));
                break;
            }
        }
        let Some((server, port)) = server else {
            bail!("nenhuma porta livre entre {port} e {last_port}")
        };
        let server = Arc::new(server);
        let s2 = server.clone();
        let active = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::Builder::new()
            .name("instscreen-http".into())
            .spawn(move || {
                for mut req in s2.incoming_requests() {
                    if active.fetch_add(1, Relaxed) >= MAX_HTTP_WORKERS {
                        active.fetch_sub(1, Relaxed);
                        let resp = tiny_http::Response::from_string(
                            r#"{"error":"muitos pedidos simultâneos"}"#,
                        )
                        .with_status_code(503);
                        let _ = req.respond(resp);
                        continue;
                    }
                    let hub = hub.clone();
                    let token = token.clone();
                    let guard = WorkerGuard(active.clone());
                    let _ = std::thread::Builder::new()
                        .name("instscreen-http-req".into())
                        .spawn(move || {
                            let _guard = guard;
                            let path = req.url().split('?').next().unwrap_or("/").to_string();
                            let (status, body, ctype) = match (req.method(), path.as_str()) {
                                (tiny_http::Method::Post, "/offer") => {
                                    let mut body = String::new();
                                    if std::io::Read::read_to_string(
                                        &mut std::io::Read::take(req.as_reader(), 256 * 1024),
                                        &mut body,
                                    )
                                    .is_err()
                                    {
                                        (400, "{}".into(), "application/json")
                                    } else {
                                        let (s, b) =
                                            handle_offer(&hub, &token, &body, OfferRoute::LanHttp);
                                        (s, b, "application/json")
                                    }
                                }
                                _ => (404, "não encontrado".into(), "text/plain; charset=utf-8"),
                            };
                            let resp = tiny_http::Response::from_string(body)
                                .with_status_code(status)
                                .with_header(
                                    tiny_http::Header::from_bytes("Content-Type", ctype).unwrap(),
                                )
                                .with_header(
                                    tiny_http::Header::from_bytes("Cache-Control", "no-store")
                                        .unwrap(),
                                );
                            let _ = req.respond(resp);
                        });
                }
            })?;
        Ok(Self {
            server,
            thread: Some(thread),
            port,
        })
    }

    pub fn lan_links(&self, token: &str) -> Vec<String> {
        let mut v: Vec<String> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| match i.ip() {
                IpAddr::V4(ip) if ip.is_private() => {
                    Some(format!("http://{ip}:{}/#t={token}", self.port))
                }
                _ => None,
            })
            .collect();
        v.sort();
        v.dedup();
        v
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn token() {
        assert!(super::token_eq("abc", "abc"));
        assert!(!super::token_eq("abc", "abd"));
        assert!(!super::token_eq("abc", "ab"));
    }

    #[test]
    fn private_stream_waits_for_the_streamer() {
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        let ask = |name: &str| {
            let body =
                serde_json::json!({ "sdp": {"type":"offer","sdp":"x"}, "name": name, "t": "tok" });
            let (_, r) =
                super::handle_offer(&hub, "tok", &body.to_string(), super::OfferRoute::Mqtt);
            serde_json::from_str::<serde_json::Value>(&r).unwrap()
        };
        // Public: straight to the offer (this junk one fails there, not at the door).
        assert!(ask("Ana")["wait"].is_null());
        hub.set_private(true);
        assert!(ask("Ana")["wait"].is_string(), "private: wait at the door");
        assert!(ask("Bia")["wait"].is_string());
        assert_eq!(hub.pending(), ["Ana", "Bia"]);
        hub.answer("Ana", true);
        hub.answer("Bia", false);
        assert!(hub.pending().is_empty());
        let a = ask("Ana");
        assert!(
            a["wait"].is_null() && a["error"].as_str().unwrap().contains("SDP"),
            "accepted: in"
        );
        assert!(
            ask("Bia")["error"].as_str().unwrap().contains("recusou"),
            "refused: told so"
        );
        hub.set_private(false);
        assert!(ask("Rui")["wait"].is_null(), "public again: anyone");
    }

    #[test]
    fn closed_media_gate_holds_offer_on_every_route() {
        // Regressão (bloqueador 1, rota LAN): sem concessão a oferta é
        // segurada na porta e nenhum peer é admitido; reabrindo o
        // gate, a mesma oferta volta a alcançar o hub (SDP inválido).
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        let body =
            serde_json::json!({ "sdp": {"type":"offer","sdp":"x"}, "name": "Ana", "t": "tok" })
                .to_string();
        let ask = |route| super::handle_offer(&hub, "tok", &body, route);
        hub.set_media_gate(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )));
        for route in [super::OfferRoute::LanHttp, super::OfferRoute::Mqtt] {
            let (status, resp) = ask(route);
            let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(status, 200);
            assert!(v["wait"].is_string(), "{route:?}: {resp}");
            assert!(hub.peers().is_empty(), "{route:?} não admite sem concessão");
        }
        hub.set_media_gate(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            true,
        )));
        let (_, resp) = ask(super::OfferRoute::LanHttp);
        assert!(
            resp.contains("SDP"),
            "com o gate aberto a oferta alcança o hub: {resp}"
        );
    }

    #[test]
    fn lan_http_serves_offer_only_no_pages() {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        let srv = super::HttpServer::start(18787, hub, "tok".into()).expect("bind LAN test port");
        let get = |path: &str| -> (u16, String, String) {
            let mut s = None;
            for i in 0..30 {
                match TcpStream::connect(("127.0.0.1", srv.port)) {
                    Ok(c) => {
                        s = Some(c);
                        break;
                    }
                    Err(_) if i + 1 < 30 => {
                        std::thread::sleep(std::time::Duration::from_millis(20))
                    }
                    Err(e) => panic!("connect LAN test server: {e}"),
                }
            }
            let mut s = s.expect("connect");
            write!(s, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).unwrap();
            let raw = String::from_utf8_lossy(&buf);
            let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let ctype = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("content-type:"))
                .unwrap_or("")
                .to_string();
            (status, ctype, body.to_string())
        };
        // No web page, script, or asset routes remain; only the native offer endpoint.
        for path in ["/", "/index.html", "/relay.js", "/landing.css"] {
            let (st, _, _) = get(path);
            assert_eq!(st, 404, "{path} must not be served");
        }
        // POST /offer reaches handle_offer: a junk SDP with the right token fails at SDP
        // (409), proving the native LAN signaling path without any browser page.
        let body =
            serde_json::json!({ "sdp": {"type":"offer","sdp":"x"}, "name": "Ana", "t": "tok" })
                .to_string();
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).expect("connect");
        write!(
            s,
            "POST /offer HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let raw = String::from_utf8_lossy(&raw);
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        assert_eq!(
            status, 409,
            "junk offer reaches the hub and fails SDP: {resp_body}"
        );
        assert!(resp_body.contains("SDP"), "hub error surfaces: {resp_body}");
        let _ = srv;
    }
}
