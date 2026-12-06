//! Link previews (title, description, picture), fetched by the SENDER's app only: friends who
//! read the message never contact the site, so only the sender's IP is seen by it. The preview
//! travels sealed like any message; its picture is a regular attachment (files.rs).

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::community::clean;
use crate::files::FileRef;

const MAX_HTML: usize = 512 * 1024;
const MAX_IMAGE: usize = 3 * 1024 * 1024;
const MAX_VIDEO: usize = 16 * 1024 * 1024;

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
    /// A video (mp4) playable in the chat; `img` is its poster.
    #[serde(default)]
    pub vid: Option<FileRef>,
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
            .filter(|f| f.fid().is_some() && f.is_image() && f.size <= MAX_IMAGE as u64)
            .map(|mut f| {
                f.name = clean(&f.name, 120);
                f
            });
        self.vid = self
            .vid
            .filter(|f| f.fid().is_some() && f.ext() == "mp4" && f.size <= MAX_VIDEO as u64)
            .map(|mut f| {
                f.name = clean(&f.name, 120);
                f
            });
        (!self.ti.is_empty() || !self.d.is_empty() || self.img.is_some() || self.vid.is_some())
            .then_some(self)
    }
}

/// Rejects private, loopback, link-local, CGNAT, multicast, and documentation IPs (SSRF guard).
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            let cgnat = o[0] == 100 && (64..128).contains(&o[1]);
            let this_net = o[0] == 0;
            let ietf_proto = o[0] == 192 && o[1] == 0 && o[2] == 0;
            let benchmark = o[0] == 198 && (o[1] == 18 || o[1] == 19);
            let reserved = o[0] >= 240;
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_broadcast()
                || v.is_documentation()
                || v.is_unspecified()
                || v.is_multicast()
                || cgnat
                || this_net
                || ietf_proto
                || benchmark
                || reserved)
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let seg = v.segments();
            let global_unicast = (seg[0] & 0xe000) == 0x2000;
            let doc = seg[0] == 0x2001 && seg[1] == 0x0db8;
            global_unicast && !doc
        }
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
pub(crate) fn split_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else {
        (false, url.strip_prefix("http://")?)
    };
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = path.split('#').next().unwrap_or("/");
    if path.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let path = if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    // Strip user:pass@ BEFORE parsing :port so a password colon is never mistaken for a port.
    let hostport = authority.rsplit('@').next()?;
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(rest) = hostport.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        let port = if let Some(p) = tail.strip_prefix(':') {
            p.parse().ok()?
        } else if tail.is_empty() {
            default_port
        } else {
            return None;
        };
        (format!("[{addr}]"), port)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_string(), p.parse().ok()?)
    } else {
        (hostport.to_string(), default_port)
    };
    let ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'));
    ok.then_some((https, host, port, path))
}

/// Resolves a link found in a page against the page's address.
pub(crate) fn join(base: &str, link: &str) -> Option<String> {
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

pub(crate) fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// GET with redirects and SSRF protection: (content type, body, final url).
pub(crate) fn get(url: &str, max: usize) -> Result<(String, Vec<u8>, String)> {
    let mut url = url.to_string();
    let mut was_https = false;
    for _ in 0..4 {
        let (https, host, port, path) = split_url(&url).context("link inválido")?;
        if was_https && !https {
            bail!("redirecionamento inseguro (https para http)");
        }
        was_https = was_https || https;
        let host_bare = host.trim_matches(['[', ']']);
        let addrs: Vec<_> = (host_bare, port)
            .to_socket_addrs()
            .context("site não encontrado")?
            .collect();
        if addrs.is_empty() {
            bail!("site não encontrado");
        }
        if addrs.iter().any(|a| !is_public_ip(a.ip())) {
            bail!("endereço privado bloqueado");
        }
        let mut tcp = None;
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(4)) {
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
                .unwrap_or_else(|| anyhow!("sem conexão"))
        })?;
        tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(5)))?;
        let host_hdr = if (https && port == 443) || (!https && port == 80) {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        // Sites like YouTube put og: tags past 512 KB unless the client looks like a link unfurler.
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: facebookexternalhit/1.1 (compatible; instScreenBot/1.0)\r\n\
             Accept: text/html,image/*;q=0.9,*/*;q=0.1\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
        );
        let mut raw = vec![];
        let read = |s: &mut dyn Read, raw: &mut Vec<u8>| {
            let _ = s.take((max + 64 * 1024) as u64).read_to_end(raw);
        };
        if https {
            let mut tls = native_tls::TlsConnector::new()?.connect(host_bare, tcp)?;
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

pub(crate) fn entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if let Some(semi) = rest[1..].find(';').filter(|&n| n <= 10) {
            let ent = &rest[1..1 + semi];
            let decoded = match ent {
                "quot" => Some("\"".to_string()),
                "apos" => Some("'".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "nbsp" => Some(" ".to_string()),
                "amp" => Some("&".to_string()),
                "mdash" => Some("—".to_string()),
                "ndash" => Some("–".to_string()),
                e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                e if e.starts_with('#') => e[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(rep) = decoded {
                out.push_str(&rep);
                rest = &rest[2 + semi..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

/// Finds the closing `>` of an HTML tag, ignoring `>` inside quoted attribute values.
pub(crate) fn find_tag_end(s: &str) -> usize {
    let mut quote: Option<u8> = None;
    for (i, b) in s.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return i,
            None => {}
        }
    }
    s.len()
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
pub(crate) fn parse_meta(html: &str) -> (String, String, String, Option<String>) {
    let low = html.to_ascii_lowercase();
    let (mut site, mut title, mut desc, mut image) =
        (String::new(), String::new(), String::new(), None);
    let mut from = 0;
    while let Some(i) = low[from..].find("<meta") {
        let start = from + i;
        let end = start + find_tag_end(&html[start..]);
        let tag = &html[start..end];
        from = (end + 1).min(low.len());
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
    if title.is_empty()
        && let (Some(a), Some(b)) = (low.find("<title"), low.find("</title>"))
        && let Some(gt) = low[a..].find('>')
        && a + gt < b
    {
        title = entities(html[a + gt + 1..b].trim());
    }
    (site, title, desc, image)
}

/// The post id of an X/Twitter link (`x.com/<user>/status/<id>`).
fn x_status(url: &str) -> Option<&str> {
    let (_, host, _, path) = split_url(url)?;
    let host = host
        .trim_start_matches("www.")
        .trim_start_matches("mobile.");
    if !matches!(
        host,
        "x.com" | "twitter.com" | "fxtwitter.com" | "vxtwitter.com"
    ) {
        return None;
    }
    let id = url
        .split("/status/")
        .nth(1)?
        .split(['/', '?', '#'])
        .next()?;
    (!path.is_empty() && !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()))
        .then_some(id)
}

/// X pages show nothing to unfurlers; its embed API has the post, poster and mp4 files.
fn fetch_x(url: &str, id: &str, upload: &dyn Fn(&[u8], &str) -> Option<FileRef>) -> Option<Embed> {
    let api = format!("https://cdn.syndication.twimg.com/tweet-result?id={id}&token=a");
    let (_, body, _) = get(&api, MAX_HTML).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let user = &v["user"];
    let text = v["text"].as_str().unwrap_or_default();
    // The trailing t.co link is the media itself.
    let text = match text.rfind("https://t.co/") {
        Some(i) if !text[i..].contains(' ') => text[..i].trim_end(),
        _ => text,
    };
    let media = &v["mediaDetails"][0];
    let img = media["media_url_https"]
        .as_str()
        .and_then(|u| get(u, MAX_IMAGE).ok())
        .and_then(|(t, b, _)| picture(&b, &t, upload));
    // The best mp4 that should fit (bitrate × duration), then checked for real.
    let secs = media["video_info"]["duration_millis"]
        .as_f64()
        .unwrap_or(30_000.0)
        / 1000.0;
    let mut mp4s: Vec<(f64, &str)> = media["video_info"]["variants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| x["content_type"] == "video/mp4")
        .filter_map(|x| Some((x["bitrate"].as_f64().unwrap_or(0.0), x["url"].as_str()?)))
        .collect();
    mp4s.sort_by(|a, b| b.0.total_cmp(&a.0));
    let pick = mp4s
        .iter()
        .find(|(br, _)| br * secs / 8.0 < MAX_VIDEO as f64 * 0.8)
        .or(mp4s.last());
    let vid = pick
        .and_then(|(_, u)| get(u, MAX_VIDEO + 1).ok())
        .filter(|(_, b, _)| b.len() <= MAX_VIDEO) // longer = cut off, unplayable
        .and_then(|(_, b, _)| upload(&b, "video.mp4"));
    let screen = user["screen_name"].as_str().unwrap_or_default();
    if screen.is_empty() && text.is_empty() && img.is_none() && vid.is_none() {
        return None;
    }
    let ti = if screen.is_empty() {
        user["name"].as_str().unwrap_or_default().to_string()
    } else {
        format!("{} (@{screen})", user["name"].as_str().unwrap_or_default())
    };
    Embed {
        u: url.into(),
        s: "X".into(),
        ti,
        d: text.into(),
        img,
        vid,
    }
    .sanitized()
}

/// Uploads a picture, only if Windows can actually decode it.
fn picture(
    bytes: &[u8],
    ctype: &str,
    upload: &dyn Fn(&[u8], &str) -> Option<FileRef>,
) -> Option<FileRef> {
    let ext = match ctype.split(';').next()?.trim() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return None,
    };
    let tmp =
        std::env::temp_dir().join(format!("instscreen-previa-{}.{ext}", rand::random::<u32>()));
    std::fs::write(&tmp, bytes).ok()?;
    let ok = crate::thumb::decode(&tmp, true).is_some();
    let _ = std::fs::remove_file(&tmp);
    ok.then(|| upload(bytes, &format!("previa.{ext}")))?
}

/// Fetches the preview of `url`. `upload` stores the picture (and an X video) as attachments.
pub fn fetch(url: &str, upload: &dyn Fn(&[u8], &str) -> Option<FileRef>) -> Option<Embed> {
    if let Some(e) = x_status(url).and_then(|id| fetch_x(url, id, upload)) {
        return Some(e);
    }
    let (ctype, body, final_url) = get(url, MAX_HTML).ok()?;
    let host = split_url(&final_url).map(|u| u.1).unwrap_or_default();
    let e = if ctype.starts_with("image/") {
        let img_bytes = if body.len() >= MAX_HTML {
            get(&final_url, MAX_IMAGE)
                .map(|(_, b, _)| b)
                .unwrap_or(body)
        } else {
            body
        };
        Embed {
            u: url.into(),
            s: host,
            img: picture(&img_bytes, &ctype, upload),
            ..Default::default()
        }
    } else if ctype.starts_with("text/html") || ctype.is_empty() {
        let (site, title, desc, image) = parse_meta(&String::from_utf8_lossy(&body));
        let img = image
            .and_then(|i| join(&final_url, &i))
            .and_then(|i| get(&i, MAX_IMAGE).ok())
            .and_then(|(t, b, _)| picture(&b, &t, upload));
        Embed {
            u: url.into(),
            s: if site.is_empty() { host } else { site },
            ti: title,
            d: desc,
            img,
            vid: None,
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
        assert_eq!(x_status("https://x.com/a/status/123/video/1"), Some("123"));
        assert_eq!(x_status("https://twitter.com/a/status/9?s=20"), Some("9"));
        assert_eq!(x_status("https://evil.com/a/status/123"), None);
        assert_eq!(x_status("https://x.com/a/status/12a"), None);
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
        let e = fetch(
            "https://x.com/114514ipbs/status/2126680982069915776/video/1",
            &up,
        )
        .unwrap();
        eprintln!("{e:?}");
        assert!(e.ti.contains("@114514ipbs") && e.vid.is_some());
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

    #[test]
    fn ssrf_url_and_html_edge_cases() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        // Public vs private/loopback/CGNAT/ULA/IPv4-mapped IPv6.
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_public_ip(IpAddr::V6(
            "2001:4860:4860::8888".parse().unwrap()
        )));
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public_ip(IpAddr::V6("fc00::1".parse().unwrap())));
        assert!(!is_public_ip(IpAddr::V6("fe80::1".parse().unwrap())));
        assert!(!is_public_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert!(is_public_ip(IpAddr::V6(
            "::ffff:93.184.216.34".parse().unwrap()
        )));

        // URL parsing with userinfo, IPv6 brackets, and CRLF rejection.
        assert_eq!(
            split_url("https://user:pass@example.com/a"),
            Some((true, "example.com".into(), 443, "/a".into()))
        );
        assert_eq!(
            split_url("https://[2001:4860::1]:8443/x"),
            Some((true, "[2001:4860::1]".into(), 8443, "/x".into()))
        );
        assert_eq!(
            join("https://[2001:4860::1]:8443/x", "/y").as_deref(),
            Some("https://[2001:4860::1]:8443/y")
        );
        assert!(split_url("https://example.com/a\r\nX-Inject: 1").is_none());

        // Quoted '>' inside attributes and numeric HTML entities.
        let html = r#"<meta property="og:title" content="A > B &#x1F600; &#65;">"#;
        assert_eq!(parse_meta(html).1, "A > B 😀 A");
    }
}
