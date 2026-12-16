//! Self-update from GitHub Releases. One anonymous request at startup (no ids, generic agent);
//! a newer release only shows a button. On click: download the .exe over HTTPS, check its size
//! and the SHA-256 GitHub publishes, swap it in place of the running one, start it.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
#[cfg(any(windows, test))]
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

const LATEST: &str = "https://api.github.com/repos/LucasKohler/instscreen-reforged/releases/latest";
const ASSET: &str = "instscreen.exe";
pub(crate) const MAX_EXE: usize = 64 * 1024 * 1024;
#[cfg(target_os = "linux")]
const RELEASES_PAGE: &str = "https://github.com/LucasKohler/instscreen-reforged/releases";

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
    size: usize,
    /// Mandatory hex SHA-256 from GitHub's asset `digest` ("sha256:…").
    sha256: String,
}

pub(crate) fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim_start_matches('v').split('.').map(|p| p.parse().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

pub(crate) fn allowed_github_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    matches!(
        h.as_str(),
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    ) || h.ends_with(".githubusercontent.com")
}

// ---------- shared HTTP helpers (also used by preview and Discord) ----------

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

/// Dedicated HTTPS-only download for GitHub Releases: checks domain on every redirect,
/// forbids HTTP downgrade, uses a real User-Agent, and propagates I/O errors cleanly.
fn download_https(url: &str, max: usize) -> Result<Vec<u8>> {
    let mut url = url.to_string();
    for _ in 0..6 {
        let (https, host, port, path) = split_url(&url).context("URL de atualização inválida")?;
        if !https || !allowed_github_host(&host) {
            bail!("host de atualização não autorizado: {host}");
        }
        let addrs: Vec<_> = (host.as_str(), port)
            .to_socket_addrs()
            .context("sem conexão com o GitHub")?
            .collect();
        if addrs.is_empty() || addrs.iter().any(|a| !is_public_ip(a.ip())) {
            bail!("endereço inválido para atualização");
        }
        let mut tcp = None;
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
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
                .unwrap_or_else(|| anyhow!("sem conexão com o GitHub"))
        })?;
        tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut tls = native_tls::TlsConnector::new()?.connect(&host, tcp)?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: instScreen/{}\r\n\
             Accept: application/vnd.github+json, application/octet-stream\r\n\
             Accept-Encoding: identity\r\nConnection: close\r\n\r\n",
            env!("CARGO_PKG_VERSION")
        );
        tls.write_all(req.as_bytes())?;
        let mut raw = Vec::new();
        if let Err(e) = tls.take((max + 64 * 1024) as u64).read_to_end(&mut raw)
            && raw.is_empty()
        {
            return Err(e.into());
        }
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .context("resposta HTTP inválida")?;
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
            bail!("GitHub respondeu {status}");
        }
        let (_, body) = parse_http(&raw)?;
        if body.len() > max {
            bail!("arquivo de atualização grande demais");
        }
        return Ok(body);
    }
    bail!("redirecionamentos demais ao baixar atualização")
}

/// The latest release if it is newer than `current` and carries a valid SHA-256 digest.
pub(crate) fn newer(json: &Value, current: &str) -> Option<Release> {
    let tag = json["tag_name"].as_str()?;
    if parse_version(tag)? <= parse_version(current)? {
        return None;
    }
    let asset = json["assets"]
        .as_array()?
        .iter()
        .find(|a| a["name"] == ASSET)?;
    let url = asset["browser_download_url"].as_str()?;
    if !url.starts_with("https://github.com/LucasKohler/instscreen-reforged/releases/download/") {
        return None; // only our own release files
    }
    let size = usize::try_from(asset["size"].as_u64()?).ok()?;
    if size == 0 || size > MAX_EXE {
        return None;
    }
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|h| h.to_ascii_lowercase())?;
    Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        url: url.to_string(),
        size,
        sha256,
    })
}

/// A newer release, if any (None on any network trouble: it's only a hint).
pub fn check() -> Option<Release> {
    let body = download_https(LATEST, 256 * 1024).ok()?;
    newer(
        &serde_json::from_slice(&body).ok()?,
        env!("CARGO_PKG_VERSION"),
    )
}

/// Lowercase hex SHA-256 of `bytes`, using the shared hex encoding from `relay`.
#[cfg(any(windows, test))]
fn sha256_hex(bytes: &[u8]) -> String {
    crate::relay::hex(&Sha256::digest(bytes))
}

/// The download digest check: Ok only when the SHA-256 of `bytes` matches.
#[cfg(any(windows, test))]
fn verify_sha256(bytes: &[u8], expected: &str) -> Result<()> {
    if sha256_hex(bytes) != expected {
        bail!("o arquivo baixado não confere com o publicado (SHA-256)");
    }
    Ok(())
}

/// The new .exe, only if its size and SHA-256 match what GitHub published.
#[cfg(any(windows, test))]
fn download(r: &Release) -> Result<Vec<u8>> {
    let exe = download_https(&r.url, MAX_EXE).context("não deu para baixar")?;
    if exe.len() != r.size {
        bail!("download incompleto ({} de {} bytes)", exe.len(), r.size);
    }
    verify_sha256(&exe, &r.sha256)?;
    Ok(exe)
}

/// Self-update replaces a Windows `.exe`; on Linux the user installs the new version themselves.
#[cfg(target_os = "linux")]
pub fn install(_r: &Release) -> Result<()> {
    bail!("Atualização automática indisponível no Linux; baixe a nova versão em {RELEASES_PAGE}")
}

/// Downloads, verifies and swaps in the new .exe, then starts it. The caller then exits.
#[cfg(windows)]
pub fn install(r: &Release) -> Result<()> {
    let exe = download(r)?;
    let me = std::env::current_exe()?;
    let new = me.with_extension("new.exe");
    let old = me.with_extension("old.exe");
    std::fs::write(&new, &exe).context("sem permissão para gravar ao lado do app")?;
    let _ = std::fs::remove_file(&old);
    // Windows lets a running .exe be renamed, not overwritten.
    if let Err(e) = std::fs::rename(&me, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&new, &me) {
        let _ = std::fs::rename(&old, &me); // put the working version back
        let _ = std::fs::remove_file(&new);
        return Err(e.into());
    }
    std::process::Command::new(&me)
        .arg("--wait-pid")
        .arg(std::process::id().to_string())
        .spawn()?;
    Ok(())
}

/// Linux never leaves update leftovers.
#[cfg(target_os = "linux")]
pub fn cleanup() {}

/// Removes the previous version left by an update (it was still running then).
#[cfg(windows)]
pub fn cleanup() {
    if let Ok(me) = std::env::current_exe() {
        let _ = std::fs::remove_file(me.with_extension("old.exe"));
        let _ = std::fs::remove_file(me.with_extension("new.exe"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "rede: baixa a release publicada"]
    fn real_release_downloads_and_verifies() {
        let body = download_https(LATEST, 256 * 1024).unwrap();
        let r = newer(&serde_json::from_slice(&body).unwrap(), "0.0.1").unwrap();
        assert_eq!(r.sha256.len(), 64, "GitHub publishes the digest");
        assert_eq!(download(&r).unwrap().len(), r.size);
        let bad = Release {
            sha256: "00".into(),
            ..r
        };
        assert!(download(&bad).is_err(), "a mismatching file is refused");
    }

    #[test]
    fn http_helpers_cover_redirects_public_ip_and_chunked() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        // Public-IP guard: IPv4, IPv6 and IPv4-mapped IPv6 verdicts (SSRF + update).
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_public_ip(IpAddr::V6(
            "2001:4860:4860::8888".parse().unwrap()
        )));
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public_ip(IpAddr::V6("fc00::1".parse().unwrap())));
        assert!(!is_public_ip(IpAddr::V6("2001:db8::1".parse().unwrap())));
        assert!(is_public_ip(IpAddr::V6(
            "::ffff:93.184.216.34".parse().unwrap()
        )));
        assert!(!is_public_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert_eq!(
            is_public_ip(IpAddr::V6(Ipv4Addr::new(8, 8, 8, 8).to_ipv6_mapped())),
            is_public_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
        );
        // URL split: userinfo must not fool the port parser; CRLF is rejected.
        assert_eq!(
            split_url("https://u:p@site.com:8443/a?b#c"),
            Some((true, "site.com".into(), 8443, "/a?b".into()))
        );
        assert_eq!(
            split_url("https://[2001:4860::1]:8443/x"),
            Some((true, "[2001:4860::1]".into(), 8443, "/x".into()))
        );
        assert_eq!(split_url("https://site.com?q=1").unwrap().3, "/?q=1");
        assert!(split_url("https://example.com/a\r\nX-Inject: 1").is_none());
        // Join used for redirect targets (absolute, protocol-relative, relative).
        assert_eq!(
            join("https://a.com/x/y", "https://b.com/z").unwrap(),
            "https://b.com/z"
        );
        assert_eq!(
            join("http://a.com:8080/", "//cdn.b/c").unwrap(),
            "http://cdn.b/c"
        );
        assert_eq!(
            join("https://a.com/x/y?q=1", "z.png").unwrap(),
            "https://a.com/x/z.png"
        );
        assert_eq!(
            join("https://[2001:4860::1]:8443/x", "/y").as_deref(),
            Some("https://[2001:4860::1]:8443/y")
        );
        // Header lookup is case-insensitive and trims; missing headers are None.
        let head = "HTTP/1.1 302 Found\r\nLocation:  /next \r\ncontent-type: text/html";
        assert_eq!(header(head, "location"), Some("/next"));
        assert_eq!(header(head, "Content-Type"), Some("text/html"));
        assert_eq!(header(head, "x-missing"), None);
        // Plain and chunked bodies, plus overflow/truncated chunk rejection.
        assert_eq!(
            parse_http(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n[1]").unwrap(),
            (200, b"[1]".to_vec())
        );
        let chunked =
            b"HTTP/1.1 429 Too Many\r\nTransfer-Encoding: gzip, chunked\r\n\r\n4;ext=1\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_http(chunked).unwrap(), (429, b"{\"a\":1}".to_vec()));
        assert!(parse_http(b"lixo").is_err());
        let overflow =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabc\r\n";
        assert!(parse_http(overflow).is_err());
        // The exact digest comparison the updater performs, against known vectors.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // The same check download() runs: altered content is refused, matching content passes.
        let digest = sha256_hex(b"abc");
        assert!(verify_sha256(b"abc", &digest).is_ok());
        assert!(
            verify_sha256(b"abd", &digest).is_err(),
            "altered content is refused by the download check"
        );
    }

    #[test]
    fn picks_only_newer_own_release() {
        let setup = "https://github.com/LucasKohler/instscreen-reforged/releases/download/v0.5.0/instscreen-setup.exe";
        let j = |tag: &str, url: &str| {
            serde_json::json!({"tag_name": tag, "assets": [
                {"name": "outro.zip", "browser_download_url": "https://github.com/x", "size": 1},
                {"name": "instscreen-setup.exe", "browser_download_url": setup, "size": 4096,
                 "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111"},
                {"name": "instscreen.exe", "browser_download_url": url, "size": 15,
                 "digest": "sha256:ABCD"}
            ]})
        };
        let ok = "https://github.com/LucasKohler/instscreen-reforged/releases/download/v0.5.0/instscreen.exe";
        let r = newer(&j("v0.5.0", ok), "0.4.1").unwrap();
        assert_eq!(r.url, ok, "o update escolhe o executável, não o instalador");
        assert_eq!(
            (r.version.as_str(), r.size, r.sha256.as_str()),
            ("0.5.0", 15, "abcd")
        );
        assert!(newer(&j("v0.4.1", ok), "0.4.1").is_none(), "same version");
        assert!(newer(&j("v0.3.9", ok), "0.4.1").is_none(), "older");
        assert!(
            newer(&j("v0.10.0", ok), "0.9.9").is_some(),
            "numeric, not text order"
        );
        assert!(newer(&j("v9.0.0", "https://evil.example/instscreen.exe"), "0.4.1").is_none());
        assert!(newer(&j("lixo", ok), "0.4.1").is_none());
        // Missing SHA-256 digest must be rejected.
        let no_digest = serde_json::json!({"tag_name": "v9.0.0", "assets": [
            {"name": "instscreen.exe", "browser_download_url": ok, "size": 15}
        ]});
        assert!(newer(&no_digest, "0.4.1").is_none());
        // The installer alone is never a substitute for the update executable.
        let only_installer = serde_json::json!({"tag_name": "v9.0.0", "assets": [
            {"name": "instscreen-setup.exe", "browser_download_url": setup, "size": 4096,
             "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111"}
        ]});
        assert!(newer(&only_installer, "0.4.1").is_none());
    }

    #[test]
    fn release_fixture_with_installer_picks_exe_and_verifies_its_sha256() {
        let exe = b"fixture instscreen.exe binary";
        let installer = b"fixture instscreen-setup.exe binary";
        let exe_sha = sha256_hex(exe);
        let setup_sha = sha256_hex(installer);
        assert_ne!(exe_sha, setup_sha);

        let release = serde_json::json!({
            "tag_name": "v0.11.0",
            "assets": [
                {
                    "name": "instscreen-setup.exe",
                    "browser_download_url": "https://github.com/LucasKohler/instscreen-reforged/releases/download/v0.11.0/instscreen-setup.exe",
                    "size": installer.len(),
                    "digest": format!("sha256:{setup_sha}")
                },
                {
                    "name": "instscreen.exe",
                    "browser_download_url": "https://github.com/LucasKohler/instscreen-reforged/releases/download/v0.11.0/instscreen.exe",
                    "size": exe.len(),
                    "digest": format!("sha256:{exe_sha}")
                }
            ]
        });
        let picked = newer(&release, "0.10.1").expect("release mais nova");
        assert!(picked.url.ends_with("/instscreen.exe"));
        assert_eq!(picked.size, exe.len());
        assert_eq!(picked.sha256, exe_sha);
        assert!(verify_sha256(exe, &picked.sha256).is_ok());
        assert!(
            verify_sha256(installer, &picked.sha256).is_err(),
            "o hash do instalador não pode validar o executável"
        );
    }

    #[test]
    fn windows_package_declares_per_user_protocol_and_release_artifacts() {
        let iss = include_str!("../packaging/windows/instscreen.iss");
        for contract in [
            "PrivilegesRequired=lowest",
            "DefaultDirName={localappdata}\\Programs\\instScreen",
            "Software\\Classes\\instscreen",
            "shell\\open\\command",
            "LicenseFile=..\\..\\LICENSE",
            "DestName: \"LICENSE.txt\"",
            "CurUninstallStepChanged",
            "RegQueryStringValue",
            "RegDeleteKeyIncludingSubkeys",
            "InstalledProtocolCommand",
        ] {
            assert!(
                iss.contains(contract),
                "instalador fora do contrato: {contract}"
            );
        }
        let quoted_command = "ValueData: \"\"\"{app}\\instscreen.exe\"\" \"\"%1\"\"\"";
        assert!(
            iss.contains(quoted_command),
            "comando do protocolo precisa citar executável e URI"
        );
        assert!(
            !iss.contains("SignTool"),
            "instalador não é assinado nesta etapa"
        );
        assert!(!iss.contains("PrivilegesRequired=admin"));
        assert!(!iss.contains("uninsdeletekey"));

        let release = include_str!("../.github/workflows/release.yml");
        for contract in [
            "packaging\\windows\\instscreen.iss",
            "sha256sum instscreen.exe instscreen-setup.exe instscreen-linux-x86_64.tar.gz > SHA256SUMS.txt",
            "instscreen.exe instscreen-setup.exe instscreen-linux-x86_64.tar.gz SHA256SUMS.txt",
        ] {
            assert!(
                release.contains(contract),
                "release fora do contrato: {contract}"
            );
        }
    }
}
