//! Link previews (title, description, picture), fetched by the SENDER's app only: friends who
//! read the message never contact the site, so only the sender's IP is seen by it. The preview
//! travels sealed like any message; its picture is a regular attachment (files.rs).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::community::clean;
use crate::files::FileRef;

const MAX_HTML: usize = 512 * 1024;
const MAX_IMAGE: usize = 3 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Embed {
    /// The link.
    pub u: String,
    /// Site name, title, description.
    #[serde(default)]
    pub s: String,
    #[serde(default)]
    pub ti: String,
    #[serde(default)]
    pub d: String,
    #[serde(default)]
    pub img: Option<FileRef>,
}

impl Embed {
    /// Someone else's box: keep only what is well formed and short.
    pub fn sanitized(mut self) -> Option<Self> {
        let ok = (self.u.starts_with("https://") || self.u.starts_with("http://"))
            && self.u.len() <= 400
            && !self.u.chars().any(|c| c.is_whitespace() || c.is_control());
        if !ok {
            return None;
        }
        self.s = clean(&self.s, 40);
        self.ti = clean(&self.ti, 100);
        self.d = clean(&self.d.replace('\n', " "), 160);
        self.img = self
            .img
            .filter(|f| f.fid().is_some() && f.is_image() && f.size <= MAX_IMAGE as u64);
        (!self.ti.is_empty() || !self.d.is_empty() || self.img.is_some()).then_some(self)
    }
}

/// The first http(s) link in a message.
pub fn first_link(text: &str) -> Option<String> {
    let start = ["https://", "http://"]
        .iter()
        .filter_map(|p| text.find(p))
        .min()?;
    let tail = &text[start..];
    let end = tail
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
        .unwrap_or(tail.len());
    let url = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '\'']);
    url.split_once("://")
        .is_some_and(|(_, h)| !h.is_empty())
        .then(|| url.to_string())
}

/// (scheme is https, host, port, path)
fn split_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else {
        (false, url.strip_prefix("http://")?)
    };
    let (hostport, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = path.split('#').next().unwrap_or("/");
    let path = if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || hostport.starts_with('[') => {
            (h.to_string(), p.parse().ok()?)
        }
        _ => (hostport.to_string(), if https { 443 } else { 80 }),
    };
    let host = host.rsplit('@').next()?.to_string(); // never send user:pass@
    let ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'));
    ok.then_some((https, host, port, path))
}

/// Resolves a link found in a page against the page's address.
fn join(base: &str, link: &str) -> Option<String> {
    let link = link.trim();
    if link.starts_with("https://") || link.starts_with("http://") {
        return Some(link.to_string());
    }
    let (https, host, port, path) = split_url(base)?;
    let origin = format!(
        "{}://{host}{}",
        if https { "https" } else { "http" },
        if (https && port == 443) || (!https && port == 80) {
            String::new()
        } else {
            format!(":{port}")
        }
    );
    Some(if let Some(rest) = link.strip_prefix("//") {
        format!("{}://{rest}", if https { "https" } else { "http" })
    } else if link.starts_with('/') {
        format!("{origin}{link}")
    } else {
        let dir = path.split('?').next().unwrap_or("/");
        let dir = &dir[..dir.rfind('/').map(|i| i + 1).unwrap_or(1)];
        format!("{origin}{dir}{link}")
    })
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// GET with redirects: (content type, body, final url).
pub(crate) fn get(url: &str, max: usize) -> Result<(String, Vec<u8>, String)> {
    let mut url = url.to_string();
    for _ in 0..4 {
        let (https, host, port, path) = split_url(&url).context("link inválido")?;
        let addr = (host.trim_matches(['[', ']']), port)
            .to_socket_addrs()?
            .next()
            .context("site não encontrado")?;
        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(4))?;
        tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
        // Sites like YouTube put og: tags past 512 KB unless the client looks like a link unfurler.
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: facebookexternalhit/1.1 (compatible; instScreenBot/1.0)\r\n\
             Accept: text/html,image/*;q=0.9,*/*;q=0.1\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
        );
        let mut raw = vec![];
        let read = |s: &mut dyn Read, raw: &mut Vec<u8>| {
            let _ = s.take((max + 64 * 1024) as u64).read_to_end(raw);
        };
        if https {
            let mut tls =
                native_tls::TlsConnector::new()?.connect(host.trim_matches(['[', ']']), tcp)?;
            tls.write_all(req.as_bytes())?;
            read(&mut tls, &mut raw);
        } else {
            let mut tcp = tcp;
            tcp.write_all(req.as_bytes())?;
            read(&mut tcp, &mut raw);
        }
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .context("resposta inválida")?;
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if (300..400).contains(&status) {
            url = join(
                &url,
                header(&head, "location").context("redirecionamento sem destino")?,
            )
            .context("redirecionamento inválido")?;
            continue;
        }
        if status != 200 {
            bail!("o site respondeu {status}");
        }
        let ctype = header(&head, "content-type")
            .unwrap_or("")
            .to_ascii_lowercase();
        // Truncated bodies are fine for HTML (the head is what matters), not for chunked framing.
        let (_, mut body) =
            crate::discord::parse_http(&raw).unwrap_or((200, raw[split + 4..].to_vec()));
        body.truncate(max);
        return Ok((ctype, body, url));
    }
    bail!("redirecionamentos demais")
}

fn entities(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// Value of attribute `name` in one tag.
fn attr(tag: &str, name: &str) -> Option<String> {
    let low = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = low[from..].find(name) {
        let at = from + i;
        from = at + name.len();
        let before_ok = at == 0 || low.as_bytes()[at - 1].is_ascii_whitespace();
        let rest = low[from..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let vstart = tag.len() - rest.len() + 1;
        let v = tag[vstart..].trim_start();
        let q = v.chars().next()?;
        return Some(entities(if q == '"' || q == '\'' {
            v[1..].split(q).next()?
        } else {
            v.split(|c: char| c.is_whitespace() || c == '>').next()?
        }));
    }
    None
}

/// (site, title, description, image url) from a page's <meta> tags and <title>.
fn parse_meta(html: &str) -> (String, String, String, Option<String>) {
    let low = html.to_ascii_lowercase();
    let (mut site, mut title, mut desc, mut image) =
        (String::new(), String::new(), String::new(), None);
    let mut from = 0;
    while let Some(i) = low[from..].find("<meta") {
        let start = from + i;
        let end = low[start..]
            .find('>')
            .map(|e| start + e)
            .unwrap_or(low.len());
        let tag = &html[start..end];
        from = end;
        let key = attr(tag, "property")
            .or_else(|| attr(tag, "name"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some(val) = attr(tag, "content") else {
            continue;
        };
        match key.as_str() {
            "og:site_name" => site = val,
            "og:title" | "twitter:title" if title.is_empty() => title = val,
            "og:description" | "twitter:description" | "description" if desc.is_empty() => {
                desc = val
            }
            "og:image" | "og:image:url" | "twitter:image" if image.is_none() => image = Some(val),
            _ => {}
        }
    }
    if title.is_empty() {
        if let (Some(a), Some(b)) = (low.find("<title"), low.find("</title>")) {
            if let Some(gt) = low[a..].find('>') {
                if a + gt < b {
                    title = entities(html[a + gt + 1..b].trim());
                }
            }
        }
    }
    (site, title, desc, image)
}

/// Fetches the preview of `url`. `upload` stores the picture as an attachment.
pub fn fetch(url: &str, upload: &dyn Fn(&[u8], &str) -> Option<FileRef>) -> Option<Embed> {
    let (ctype, body, final_url) = get(url, MAX_HTML).ok()?;
    let host = split_url(&final_url).map(|u| u.1).unwrap_or_default();
    let picture = |bytes: &[u8], ctype: &str| -> Option<FileRef> {
        let ext = match ctype.split(';').next()?.trim() {
            "image/png" => "png",
            "image/jpeg" | "image/jpg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            _ => return None,
        };
        // Only a picture Windows can actually decode goes up.
        let tmp =
            std::env::temp_dir().join(format!("instscreen-previa-{}.{ext}", rand::random::<u32>()));
        std::fs::write(&tmp, bytes).ok()?;
        let ok = crate::thumb::decode(&tmp, true).is_some();
        let _ = std::fs::remove_file(&tmp);
        ok.then(|| upload(bytes, &format!("previa.{ext}")))?
    };
    let e = if ctype.starts_with("image/") {
        Embed {
            u: url.into(),
            s: host,
            img: picture(&body, &ctype),
            ..Default::default()
        }
    } else if ctype.starts_with("text/html") || ctype.is_empty() {
        let (site, title, desc, image) = parse_meta(&String::from_utf8_lossy(&body));
        let img = image
            .and_then(|i| join(&final_url, &i))
            .and_then(|i| get(&i, MAX_IMAGE).ok())
            .and_then(|(t, b, _)| picture(&b, &t));
        Embed {
            u: url.into(),
            s: if site.is_empty() { host } else { site },
            ti: title,
            d: desc,
            img,
        }
    } else {
        return None;
    };
    e.sanitized()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_and_urls() {
        let html = r#"<html><head><title>Fallback</title>
            <meta property="og:title" content="Jogo &amp; Cia">
            <meta name='description' content='Um "teste"'>
            <META PROPERTY="og:image" CONTENT="/img/a.png"/>
            <meta property="og:site_name" content="Site"></head>"#;
        let (s, t, d, i) = parse_meta(html);
        assert_eq!(
            (s.as_str(), t.as_str(), d.as_str()),
            ("Site", "Jogo & Cia", "Um \"teste\"")
        );
        assert_eq!(
            join("https://a.com/x/y?z", &i.unwrap()).unwrap(),
            "https://a.com/img/a.png"
        );
        assert_eq!(parse_meta("<title>Só título</title>").1, "Só título");
        assert_eq!(
            join("https://a.com/x/y", "b.png").unwrap(),
            "https://a.com/x/b.png"
        );
        assert_eq!(
            join("http://a.com:8080/", "//cdn.b/c").unwrap(),
            "http://cdn.b/c"
        );
        assert_eq!(
            split_url("https://u:p@site.com:8443/a?b#c"),
            Some((true, "site.com".into(), 8443, "/a?b".into()))
        );
        assert_eq!(split_url("https://site.com?q=1").unwrap().3, "/?q=1");
        assert!(split_url("https://bad host/").is_none());
        assert_eq!(
            first_link("veja: https://a.b/c!"),
            Some("https://a.b/c".into())
        );
        assert_eq!(first_link("nada aqui"), None);
    }

    #[test]
    #[ignore = "rede: busca um site de verdade"]
    fn real_site() {
        let up = |b: &[u8], n: &str| {
            eprintln!("imagem {n}: {} bytes", b.len());
            Some(FileRef {
                id: "0102030405060708".into(),
                name: n.into(),
                size: b.len() as u64,
            })
        };
        let e = fetch("https://www.rust-lang.org/", &up).unwrap();
        eprintln!("{e:?}");
        assert!(!e.ti.is_empty());
        let e = fetch("https://www.youtube.com/watch?v=BX9PcmFGJ90", &up).unwrap();
        eprintln!("{e:?}");
        assert!(!e.ti.is_empty() && e.img.is_some());
    }

    #[test]
    fn sanitize() {
        let e = Embed {
            u: "javascript:alert(1)".into(),
            ti: "x".into(),
            ..Default::default()
        };
        assert!(e.sanitized().is_none());
        let e = Embed {
            u: "https://a.b".into(),
            ..Default::default()
        };
        assert!(e.sanitized().is_none(), "nothing to show");
        let e = Embed {
            u: "https://a.b".into(),
            ti: "t".repeat(500),
            ..Default::default()
        };
        assert_eq!(e.sanitized().unwrap().ti.chars().count(), 100);
    }
}
