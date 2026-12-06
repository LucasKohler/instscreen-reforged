//! Discord migration: copies a Discord server's text/voice channels, recent messages, and
//! attachments into the hosted server, through the official API with a bot the owner adds to
//! their Discord server. Attachments are downloaded and stored encrypted locally so expiring
//! Discord CDN links keep working. The bot token is used for this import only and never saved.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use crate::community::{Community, seal_msg, seal_text};
use crate::files::{FileRef, MAX_FILE, Store};
use crate::relay::Cipher;

/// shortcut: newest 1000 messages per channel; raise it (it's only API calls) if people need more.
const MAX_PER_CHANNEL: usize = 1000;
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

#[derive(Debug)]
pub struct Imported {
    pub channels: usize,
    pub msgs: usize,
    pub files: usize,
    pub skipped: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DiscordAttachment {
    pub(crate) url: String,
    pub(crate) name: String,
    pub(crate) size: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParsedMessage {
    pub(crate) author: String,
    pub(crate) name: String,
    pub(crate) text: String,
    pub(crate) attachments: Vec<DiscordAttachment>,
}

/// One request/response on an open connection.
fn exchange(
    s: &mut (impl Read + Write),
    host: &str,
    auth: Option<&str>,
    path: &str,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    if let Some(token) = auth {
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bot {token}\r\n\
             User-Agent: DiscordBot (https://github.com, 1.0)\r\nAccept-Encoding: identity\r\n\
             Connection: close\r\n\r\n"
        )?;
    } else {
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {host}\r\n\
             User-Agent: instScreen/0.8\r\nAccept-Encoding: identity\r\n\
             Connection: close\r\n\r\n"
        )?;
    }
    let mut raw = vec![];
    // Servers may close without TLS close_notify: keep what arrived (bounded).
    if let Err(e) = s.take(max_bytes).read_to_end(&mut raw)
        && raw.is_empty()
    {
        return Err(e.into());
    }
    Ok(raw)
}

fn connect_tls(host: &str, read_timeout: Duration) -> Result<native_tls::TlsStream<TcpStream>> {
    let addrs: Vec<_> = (host, 443)
        .to_socket_addrs()
        .with_context(|| format!("sem conexão com {host}"))?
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
            .unwrap_or_else(|| anyhow!("sem conexão com {host}"))
    })?;
    tcp.set_read_timeout(Some(read_timeout))?;
    tcp.set_write_timeout(Some(Duration::from_secs(15)))?;
    Ok(native_tls::TlsConnector::new()?.connect(host, tcp)?)
}

/// GET on the Discord API: (status, JSON body). Waits out rate limits by itself.
/// `local`: a plain-HTTP stand-in for discord.com (tests).
fn get(local: Option<SocketAddr>, token: &str, path: &str) -> Result<(u16, Value)> {
    let api_path = format!("/api/v10{path}");
    for _ in 0..8 {
        let raw = match local {
            None => {
                let mut tls = connect_tls("discord.com", Duration::from_secs(30))?;
                exchange(
                    &mut tls,
                    "discord.com",
                    Some(token),
                    &api_path,
                    16 * 1024 * 1024,
                )?
            }
            Some(a) => exchange(
                &mut TcpStream::connect_timeout(&a, Duration::from_secs(5))?,
                "discord.com",
                Some(token),
                &api_path,
                16 * 1024 * 1024,
            )?,
        };
        let (status, body) = parse_http(&raw)?;
        let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if status == 429 {
            let wait = json["retry_after"].as_f64().unwrap_or(1.0).clamp(0.1, 60.0);
            std::thread::sleep(Duration::from_secs_f64(wait));
            continue;
        }
        return Ok((status, json));
    }
    bail!("o Discord está limitando os pedidos; tente de novo em alguns minutos")
}

/// Splits an allowed Discord CDN URL into `(host, path_and_query)`.
/// Rejects non-HTTPS, credentials, control characters, and non-Discord hosts (SSRF defense).
fn parse_cdn_url(url: &str, allow_local: bool) -> Option<(String, String)> {
    if url.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return None;
    }
    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if allow_local {
        url.strip_prefix("http://")?
    } else {
        return None;
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.contains('@') || authority.is_empty() {
        return None;
    }
    let host = authority.split(':').next()?.to_ascii_lowercase();
    let allowed = matches!(host.as_str(), "cdn.discordapp.com" | "media.discordapp.net")
        || (allow_local && matches!(host.as_str(), "127.0.0.1" | "localhost"));
    allowed.then(|| (host, path.to_string()))
}

/// Downloads a Discord CDN attachment (bounded to `MAX_FILE`).
fn download_attachment(local: Option<SocketAddr>, url: &str) -> Option<Vec<u8>> {
    let (host, path) = parse_cdn_url(url, local.is_some())?;
    let max_http = MAX_FILE + 64 * 1024;
    let raw = match local {
        None => {
            let mut tls = connect_tls(&host, Duration::from_secs(20)).ok()?;
            exchange(&mut tls, &host, None, &path, max_http).ok()?
        }
        Some(a) => {
            let mut tcp = TcpStream::connect_timeout(&a, Duration::from_secs(5)).ok()?;
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
            exchange(&mut tcp, &host, None, &path, max_http).ok()?
        }
    };
    let (status, body) = parse_http(&raw).ok()?;
    if status != 200 || body.is_empty() || body.len() as u64 > MAX_FILE {
        return None;
    }
    Some(body)
}

/// Status and body of an HTTP/1.1 response (plain or chunked).
pub(crate) fn parse_http(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("resposta HTTP inválida")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("resposta HTTP sem status")?;
    let mut body = &raw[split + 4..];
    let is_chunked = head.lines().any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim() == "transfer-encoding" && v.split(',').any(|t| t.trim() == "chunked")
        })
    });
    if !is_chunked {
        return Ok((status, body.to_vec()));
    }
    let mut out = vec![];
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("chunk inválido")?;
        let size_hex = String::from_utf8_lossy(&body[..line_end]);
        let size = usize::from_str_radix(size_hex.split(';').next().unwrap_or("").trim(), 16)
            .context("chunk inválido")?;
        if size == 0 {
            return Ok((status, out));
        }
        let start = line_end.checked_add(2).context("chunk inválido")?;
        let end = start.checked_add(size).context("chunk inválido")?;
        let next = end.checked_add(2).context("chunk inválido")?;
        let chunk = body.get(start..end).context("chunk cortado")?;
        out.extend_from_slice(chunk);
        body = body.get(next..).unwrap_or(&[]);
    }
}

fn snowflake_secs(id: &str) -> u64 {
    id.parse::<u64>()
        .map(|n| ((n >> 22) + DISCORD_EPOCH_MS) / 1000)
        .unwrap_or(0)
}

fn filename_from_url(url: &str) -> String {
    let no_q = url.split('?').next().unwrap_or(url);
    no_q.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("anexo")
        .to_string()
}

/// Parses a regular message or reply; None for joins, pins, or empty entries.
pub(crate) fn message(m: &Value) -> Option<ParsedMessage> {
    if !matches!(m["type"].as_u64(), Some(0 | 19)) {
        return None;
    }
    let a = &m["author"];
    let name = a["global_name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| a["username"].as_str().filter(|s| !s.trim().is_empty()))
        .unwrap_or("Discord")
        .to_string();
    let text = m["content"].as_str().unwrap_or("").to_string();
    let mut attachments = Vec::new();
    for at in m["attachments"].as_array().into_iter().flatten() {
        if let Some(url) = at["url"].as_str() {
            let fname = at["filename"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| filename_from_url(url));
            attachments.push(DiscordAttachment {
                url: url.to_string(),
                name: fname,
                size: at["size"].as_u64(),
            });
        }
    }
    if text.trim().is_empty() && attachments.is_empty() {
        return None;
    }
    Some(ParsedMessage {
        author: a["id"].as_str().unwrap_or("").to_string(),
        name,
        text,
        attachments,
    })
}

/// Splits text into pieces whose JSON form stays small enough to seal into one packet
/// (even with a 24-char multi-byte UTF-8 author name).
pub(crate) fn chunks(text: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for c in text.chars() {
        let cur = out.last_mut().unwrap();
        cur.push(c);
        if serde_json::to_string(cur).map(|j| j.len()).unwrap_or(0) > 320 {
            cur.pop();
            out.push(c.to_string());
        }
    }
    out.retain(|s| !s.is_empty());
    out
}

/// Copies the Discord server into `com`, downloading attachments into the encrypted local store
/// and sealing every message with the room `key`. The caller saves `com` afterwards.
pub fn import(
    token: &str,
    guild: &str,
    com: &Mutex<Community>,
    key: &[u8; 32],
    progress: &dyn Fn(String),
) -> Result<Imported> {
    import_from(None, None, token, guild, com, key, progress)
}

pub(crate) fn import_from(
    local: Option<SocketAddr>,
    store_dir: Option<PathBuf>,
    token: &str,
    guild: &str,
    com: &Mutex<Community>,
    key: &[u8; 32],
    progress: &dyn Fn(String),
) -> Result<Imported> {
    let token = token.trim();
    let guild = guild.trim();
    // Both go into an HTTP request: no spaces or line breaks can sneak in.
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
        bail!("Token do bot inválido.");
    }
    if guild.is_empty() || !guild.chars().all(|c| c.is_ascii_digit()) {
        bail!(
            "O ID do servidor do Discord é só números (Discord: botão direito no servidor → Copiar ID)."
        );
    }
    progress("Lendo os canais…".into());
    let (status, list) = get(local, token, &format!("/guilds/{guild}/channels"))?;
    match status {
        200 => {}
        401 => bail!("Token do bot inválido."),
        403 | 404 => bail!("O bot não está nesse servidor do Discord (ou o ID está errado)."),
        s => bail!("O Discord respondeu {s}."),
    }
    let raw_channels = list.as_array().context("lista de canais inválida")?;
    let cat_pos: HashMap<&str, i64> = raw_channels
        .iter()
        .filter(|c| c["type"].as_u64() == Some(4))
        .filter_map(|c| Some((c["id"].as_str()?, c["position"].as_i64().unwrap_or(0))))
        .collect();
    let mut channels: Vec<&Value> = raw_channels
        .iter()
        .filter(|c| matches!(c["type"].as_u64(), Some(0 | 2 | 5)))
        .collect();
    channels.sort_by_key(|c| {
        let cp = c["parent_id"]
            .as_str()
            .and_then(|id| cat_pos.get(id).copied())
            .unwrap_or(-1);
        (cp, c["position"].as_i64().unwrap_or(0))
    });

    let mut done = Imported {
        channels: 0,
        msgs: 0,
        files: 0,
        skipped: vec![],
    };
    let mut store = match store_dir {
        Some(dir) => Store::at(dir),
        None => Store::open(),
    };
    let cipher = Cipher::new(key);

    // Everything is fetched first and only then added in one go: an error halfway (network,
    // rate limit) leaves the server untouched, so trying again never duplicates channels.
    // (name, voice, [(author uid, sealed, ts)])
    type StagedChannel = (String, bool, Vec<(String, String, u64)>);
    let mut staged: Vec<StagedChannel> = vec![];
    for c in channels {
        let name = c["name"].as_str().unwrap_or("canal").to_string();
        let voice = c["type"].as_u64() == Some(2);
        let mut msgs = vec![];
        if !voice {
            let cid = c["id"].as_str().unwrap_or("");
            let mut all: Vec<Value> = vec![];
            let mut before = String::new();
            while all.len() < MAX_PER_CHANNEL {
                progress(format!("#{name}: {} mensagens…", all.len()));
                let page = if before.is_empty() {
                    format!("/channels/{cid}/messages?limit=100")
                } else {
                    format!("/channels/{cid}/messages?limit=100&before={before}")
                };
                let (status, v) = get(local, token, &page)?;
                if status != 200 {
                    done.skipped.push(format!("#{name} (o bot não pode ler)"));
                    break;
                }
                let batch = v.as_array().cloned().unwrap_or_default();
                let Some(last) = batch.last() else { break };
                before = last["id"].as_str().unwrap_or("").to_string();
                let n = batch.len();
                all.extend(batch);
                if n < 100 {
                    break;
                }
            }
            for m in all.iter().rev() {
                let Some(parsed) = message(m) else {
                    continue;
                };
                let ts = snowflake_secs(m["id"].as_str().unwrap_or(""));
                let uid = format!("discord:{}", parsed.author);
                let mut text = parsed.text;
                let mut saved_files: Vec<FileRef> = Vec::new();
                for at in &parsed.attachments {
                    let too_big = at.size.is_some_and(|s| s > MAX_FILE);
                    let stored = if !too_big
                        && let Some(st) = store.as_mut()
                        && let Some(bytes) = download_attachment(local, &at.url)
                    {
                        st.store_bytes(&cipher, &at.name, &bytes).ok()
                    } else {
                        None
                    };
                    if let Some(fref) = stored {
                        done.files += 1;
                        saved_files.push(fref);
                    } else {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&at.url);
                    }
                }
                let text_parts = chunks(&text);
                if saved_files.is_empty() {
                    for part in text_parts {
                        msgs.push((uid.clone(), seal_text(key, &parsed.name, &part), ts));
                    }
                } else if text_parts.is_empty() {
                    for fref in &saved_files {
                        msgs.push((
                            uid.clone(),
                            seal_msg(key, &parsed.name, "", Some(fref), None),
                            ts,
                        ));
                    }
                } else {
                    // Attach the first downloaded file to the last text chunk; any extra files
                    // become clean follow-up messages under the same author and timestamp.
                    let last_idx = text_parts.len() - 1;
                    for (idx, part) in text_parts.into_iter().enumerate() {
                        let fref = (idx == last_idx).then(|| &saved_files[0]);
                        msgs.push((
                            uid.clone(),
                            seal_msg(key, &parsed.name, &part, fref, None),
                            ts,
                        ));
                    }
                    for fref in saved_files.iter().skip(1) {
                        msgs.push((
                            uid.clone(),
                            seal_msg(key, &parsed.name, "", Some(fref), None),
                            ts,
                        ));
                    }
                }
            }
        }
        staged.push((name, voice, msgs));
    }
    let mut c = com.lock().unwrap();
    for (name, voice, msgs) in staged {
        let Some(ch) = c.add_channel(&name, voice) else {
            done.skipped.push(format!("{name} (limite de canais)"));
            continue;
        };
        done.channels += 1;
        for (uid, sealed, ts) in msgs {
            if c.append(ch, &uid, &sealed, 0, ts).is_some() {
                done.msgs += 1;
            }
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_plain_and_chunked() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n[1]";
        assert_eq!(parse_http(plain).unwrap(), (200, b"[1]".to_vec()));
        let chunked =
            b"HTTP/1.1 429 Too Many\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3;x=1\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_http(chunked).unwrap(), (429, b"{\"a\":1}".to_vec()));
        assert!(parse_http(b"lixo").is_err());
        let overflow =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabc\r\n";
        assert!(parse_http(overflow).is_err());
    }

    #[test]
    fn messages_and_time() {
        // Discord's own example snowflake: 2016-04-30 11:18:25 UTC.
        assert_eq!(snowflake_secs("175928847299117063"), 1_462_015_105);
        let m = serde_json::json!({
            "type": 0, "content": "oi", "author": {"id": "9", "username": "bia", "global_name": "Bia"},
            "attachments": [{"url": "https://cdn.discordapp.com/x.png", "filename": "x.png", "size": 42}]
        });
        let p = message(&m).unwrap();
        assert_eq!(
            (p.author.as_str(), p.name.as_str(), p.text.as_str()),
            ("9", "Bia", "oi")
        );
        assert_eq!(p.attachments.len(), 1);
        assert_eq!(p.attachments[0].name, "x.png");
        let empty_gn = serde_json::json!({
            "type": 0, "content": "oi", "author": {"id": "9", "username": "bia", "global_name": ""},
            "attachments": []
        });
        let p2 = message(&empty_gn).unwrap();
        assert_eq!(
            (p2.author.as_str(), p2.name.as_str(), p2.text.as_str()),
            ("9", "bia", "oi")
        );
        assert!(message(&serde_json::json!({"type": 7, "content": "entrou"})).is_none());
        assert!(parse_cdn_url("https://cdn.discordapp.com/attachments/1/2/a.png", false).is_some());
        assert!(
            parse_cdn_url("https://media.discordapp.net/attachments/1/2/a.png", false).is_some()
        );
        assert!(parse_cdn_url("https://evil.example/a.png", false).is_none());
        assert!(parse_cdn_url("http://cdn.discordapp.com/a.png", false).is_none());
        let parts = chunks(&"a\"".repeat(500));
        assert!(parts.len() > 2 && parts.concat() == "a\"".repeat(500));
        for p in &parts {
            let sealed = seal_text(&[1; 32], &"N".repeat(24), p);
            assert_eq!(
                crate::community::open_text(&[1; 32], &sealed).unwrap().1,
                *p,
                "no piece is cut"
            );
        }
    }

    /// The whole import against a local stand-in for the Discord API: auth header, paging,
    /// a rate limit, a channel the bot can't read, attachment download into encrypted store,
    /// ordering and sealing.
    #[test]
    fn imports_from_a_fake_discord() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let cdn_url = format!("http://127.0.0.1:{}/cdn/foto.png", addr.port());
        let cdn_url_clone = cdn_url.clone();
        let msg = |id: u64, who: &str, text: &str| {
            serde_json::json!({"id": id.to_string(), "type": 0, "content": text,
                "author": {"id": who, "username": who}, "attachments": []})
        };
        std::thread::spawn(move || {
            let mut limited = false;
            for req in server.incoming_requests() {
                let url = req.url().to_string();
                if url == "/cdn/foto.png" {
                    let _ = req.respond(
                        tiny_http::Response::from_data(b"PNGDATA12345".to_vec())
                            .with_status_code(200),
                    );
                    continue;
                }
                let auth_ok = req
                    .headers()
                    .iter()
                    .any(|h| h.field.equiv("Authorization") && h.value == "Bot tok.en");
                let (code, body) = if !auth_ok {
                    (401, serde_json::json!({"message": "401"}))
                } else if url == "/api/v10/guilds/123/channels" {
                    (
                        200,
                        serde_json::json!([
                            {"id": "12", "type": 0, "name": "secreto", "position": 3},
                            {"id": "10", "type": 0, "name": "geral-dc", "position": 1},
                            {"id": "11", "type": 2, "name": "Call", "position": 2},
                            {"id": "13", "type": 4, "name": "categoria", "position": 0},
                        ]),
                    )
                } else if url == "/api/v10/channels/10/messages?limit=100" && !limited {
                    limited = true;
                    (429, serde_json::json!({"retry_after": 0.05}))
                } else if url == "/api/v10/channels/10/messages?limit=100" {
                    // newest first, like Discord: ids 300 down to 201 (300 carries an attachment)
                    let mut arr: Vec<Value> = (201..=300)
                        .rev()
                        .map(|i| msg(i << 22, "ana", &format!("m{i}")))
                        .collect();
                    arr[0]["attachments"] = serde_json::json!([{
                        "url": cdn_url_clone,
                        "filename": "foto.png",
                        "size": 12
                    }]);
                    (200, serde_json::Value::Array(arr))
                } else if url.starts_with("/api/v10/channels/10/messages?limit=100&before=") {
                    (
                        200,
                        serde_json::Value::Array(
                            (101..=200)
                                .rev()
                                .map(|i| msg(i << 22, "beto", &format!("m{i}")))
                                .take(50)
                                .collect(),
                        ),
                    )
                } else if url == "/api/v10/guilds/999/channels" {
                    (
                        200,
                        serde_json::json!([
                            {"id": "20", "type": 0, "name": "baixa", "position": 0},
                            {"id": "21", "type": 0, "name": "trava", "position": 1},
                        ]),
                    )
                } else if url.starts_with("/api/v10/channels/20/") {
                    (200, serde_json::json!([msg(5 << 22, "ana", "oi")]))
                } else if url.starts_with("/api/v10/channels/21/") {
                    (429, serde_json::json!({"retry_after": 0.1})) // until the importer gives up
                } else {
                    (403, serde_json::json!({"message": "Missing Access"}))
                };
                let _ = req.respond(
                    tiny_http::Response::from_string(body.to_string()).with_status_code(code),
                );
            }
        });
        let store_dir =
            std::env::temp_dir().join(format!("instscreen-dc-att-{}", rand::random::<u32>()));
        let com = Mutex::new(Community::default());
        let key = [5u8; 32];
        let bad = import_from(
            Some(addr),
            Some(store_dir.clone()),
            "outro",
            "123",
            &com,
            &key,
            &|_| {},
        );
        assert!(bad.unwrap_err().to_string().contains("Token"));
        let done = import_from(
            Some(addr),
            Some(store_dir.clone()),
            "tok.en",
            "123",
            &com,
            &key,
            &|_| {},
        )
        .unwrap();
        assert_eq!(done.channels, 3, "text + voice channels, no categories");
        assert_eq!(done.msgs, 150);
        assert_eq!(done.files, 1, "downloaded and stored encrypted attachment");
        assert_eq!(
            done.skipped,
            vec!["#secreto (o bot não pode ler)".to_string()]
        );
        let c = com.lock().unwrap();
        let names: Vec<&str> = c.channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["geral", "Voz", "geral-dc", "Call", "secreto"]);
        let first = crate::community::open_text(&key, &c.msgs[0].sealed).unwrap();
        let last = crate::community::open_msg(&key, &c.msgs[149].sealed).unwrap();
        assert_eq!(first, ("beto".into(), "m151".into()), "oldest first");
        assert_eq!((last.name.as_str(), last.text.as_str()), ("ana", "m300"));
        let fref = last.file.expect("attachment stored as FileRef");
        assert_eq!((fref.name.as_str(), fref.size), ("foto.png", 12));
        // Verify the host encrypted store holds the attachment and decrypts back to original bytes.
        let st = Store::at(store_dir.clone()).unwrap();
        let fid = fref.fid().unwrap();
        let got = st.get(&fid, 0, 1);
        assert_eq!(got.len(), 1);
        assert_eq!(
            crate::files::open_chunk(&key, &fid, 0, &got[0].1).as_deref(),
            Some(&b"PNGDATA12345"[..])
        );
        assert_eq!(c.msgs[0].uid, "discord:beto");
        assert_eq!(
            c.msgs[0].ts,
            ((151u64 << 22 >> 22) + DISCORD_EPOCH_MS) / 1000
        );
        assert!(
            !serde_json::to_string(&c.msgs).unwrap().contains("m300"),
            "stored sealed"
        );
        let (chs, msgs) = (c.channels.len(), c.msgs.len());
        drop(c);
        let fail = import_from(
            Some(addr),
            Some(store_dir.clone()),
            "tok.en",
            "999",
            &com,
            &key,
            &|_| {},
        );
        assert!(fail.is_err(), "rate limited for good");
        let c = com.lock().unwrap();
        assert_eq!(
            (c.channels.len(), c.msgs.len()),
            (chs, msgs),
            "a failed import changes nothing: retrying never duplicates"
        );
        let _ = std::fs::remove_dir_all(store_dir);
    }
}
