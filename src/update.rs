//! Self-update from GitHub Releases. One anonymous request at startup (no ids, generic agent);
//! a newer release only shows a button. On click: download the .exe over HTTPS, check its size
//! and the SHA-256 GitHub publishes, swap it in place of the running one, start it.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

const LATEST: &str = "https://api.github.com/repos/eduardotai/instscreen/releases/latest";
const ASSET: &str = "instscreen.exe";
const MAX_EXE: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
    size: usize,
    /// hex SHA-256 from GitHub's asset `digest` ("sha256:…"), when present.
    sha256: Option<String>,
}

fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim_start_matches('v').split('.').map(|p| p.parse().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// The latest release if it is newer than `current`.
fn newer(json: &Value, current: &str) -> Option<Release> {
    let tag = json["tag_name"].as_str()?;
    if parse_version(tag)? <= parse_version(current)? {
        return None;
    }
    let asset = json["assets"]
        .as_array()?
        .iter()
        .find(|a| a["name"] == ASSET)?;
    let url = asset["browser_download_url"].as_str()?;
    if !url.starts_with("https://github.com/eduardotai/instscreen/releases/download/") {
        return None; // only our own release files
    }
    Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        url: url.to_string(),
        size: asset["size"].as_u64()? as usize,
        sha256: asset["digest"]
            .as_str()
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(|h| h.to_ascii_lowercase()),
    })
}

/// A newer release, if any (None on any network trouble: it's only a hint).
pub fn check() -> Option<Release> {
    let (_, body, _) = crate::preview::get(LATEST, 256 * 1024).ok()?;
    newer(
        &serde_json::from_slice(&body).ok()?,
        env!("CARGO_PKG_VERSION"),
    )
}

/// The new .exe, only if its size and SHA-256 match what GitHub published.
fn download(r: &Release) -> Result<Vec<u8>> {
    let (_, exe, _) = crate::preview::get(&r.url, MAX_EXE).context("não deu para baixar")?;
    if exe.len() != r.size {
        bail!("download incompleto ({} de {} bytes)", exe.len(), r.size);
    }
    if let Some(want) = &r.sha256 {
        if crate::community::hex(&Sha256::digest(&exe)) != *want {
            bail!("o arquivo baixado não confere com o publicado (SHA-256)");
        }
    }
    Ok(exe)
}

/// Downloads, verifies and swaps in the new .exe, then starts it. The caller then exits.
pub fn install(r: &Release) -> Result<()> {
    let exe = download(r)?;
    let me = std::env::current_exe()?;
    let new = me.with_extension("new.exe");
    let old = me.with_extension("old.exe");
    std::fs::write(&new, &exe).context("sem permissão para gravar ao lado do app")?;
    let _ = std::fs::remove_file(&old);
    // Windows lets a running .exe be renamed, not overwritten.
    std::fs::rename(&me, &old)?;
    if let Err(e) = std::fs::rename(&new, &me) {
        let _ = std::fs::rename(&old, &me); // put the working version back
        return Err(e.into());
    }
    std::process::Command::new(&me).spawn()?;
    Ok(())
}

/// Removes the previous version left by an update (it was still running then).
pub fn cleanup() {
    if let Ok(me) = std::env::current_exe() {
        let _ = std::fs::remove_file(me.with_extension("old.exe"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "rede: baixa a release publicada"]
    fn real_release_downloads_and_verifies() {
        let (_, body, _) = crate::preview::get(LATEST, 256 * 1024).unwrap();
        let r = newer(&serde_json::from_slice(&body).unwrap(), "0.0.1").unwrap();
        assert!(r.sha256.is_some(), "GitHub publishes the digest");
        assert_eq!(download(&r).unwrap().len(), r.size);
        let bad = Release { sha256: Some("00".into()), ..r };
        assert!(download(&bad).is_err(), "a mismatching file is refused");
    }

    #[test]
    fn picks_only_newer_own_release() {
        let j = |tag: &str, url: &str| {
            serde_json::json!({"tag_name": tag, "assets": [
                {"name": "outro.zip", "browser_download_url": "https://github.com/x", "size": 1},
                {"name": "instscreen.exe", "browser_download_url": url, "size": 15,
                 "digest": "sha256:ABCD"}
            ]})
        };
        let ok = "https://github.com/eduardotai/instscreen/releases/download/v0.5.0/instscreen.exe";
        let r = newer(&j("v0.5.0", ok), "0.4.1").unwrap();
        assert_eq!(
            (r.version.as_str(), r.size, r.sha256.as_deref()),
            ("0.5.0", 15, Some("abcd"))
        );
        assert!(newer(&j("v0.4.1", ok), "0.4.1").is_none(), "same version");
        assert!(newer(&j("v0.3.9", ok), "0.4.1").is_none(), "older");
        assert!(
            newer(&j("v0.10.0", ok), "0.9.9").is_some(),
            "numeric, not text order"
        );
        assert!(newer(&j("v9.0.0", "https://evil.example/instscreen.exe"), "0.4.1").is_none());
        assert!(newer(&j("lixo", ok), "0.4.1").is_none());
    }
}
