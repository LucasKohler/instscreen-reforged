//! OS abstraction layer for the small, genuinely platform-specific pieces (clock, directories).
//! The big media modules (`capture`, `encoder`, `playback`, ...) are selected
//! in `main.rs`: the Windows implementation lives next to them in `src/`, the Linux twin in
//! `src/platform/linux/`, and the portable parts both share live in `src/media/`.

pub mod clock;
pub mod paths;
#[cfg(windows)]
pub mod windows_activation;

/// Validates a link received from OS activation or a local control channel.
/// Accepts every invite format the native viewer accepts (canonical
/// `instscreen://sala/…`, legacy native/https links and LAN links). The error
/// text is safe to show and never carries the link or its token.
pub(crate) fn activation_link(raw: &str) -> Result<String, String> {
    let link = raw.trim();
    crate::viewer::parse_link(link)
        .map(|_| link.to_string())
        .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn activation_accepts_canonical_legacy_and_cli_links() {
        let token = "TokenFicticio123";
        let canonical = format!("instscreen://sala/sala-ficticia#t={token}");
        assert_eq!(super::activation_link(&canonical), Ok(canonical.clone()));
        for link in [
            format!("instscreen://#s=sala-ficticia&t={token}"),
            format!("https://instscreen.example/#s=sala-ficticia&t={token}"),
            format!("http://192.168.0.2:8787/#t={token}"),
            format!("#s=sala-ficticia&t={token}"),
        ] {
            assert_eq!(super::activation_link(&link), Ok(link), "formato legado");
        }
        assert_eq!(
            super::activation_link(&format!("  {canonical}  ")),
            Ok(canonical)
        );
    }

    #[test]
    fn invalid_activation_uri_errors_without_echoing_the_token() {
        let token = "TokenFicticioSecreto456";
        for bad in [
            format!("instscreen://sala/sala-ficticia#t={token}&t=outro"),
            format!("instscreen://sala/sala-ficticia#t={token} extra"),
            format!("instscreen://sala/sala-ficticia/extra#t={token}"),
            format!("instscreen://#s=&t={token}"),
            "instscreen://sala/sala-ficticia#t=".to_string(),
            "instscreen://".to_string(),
            format!("instscreen://sala/sala-ficticia#t={token}\nmais"),
        ] {
            let err = super::activation_link(&bad).expect_err("URI inválida");
            assert!(!err.is_empty());
            assert!(!err.contains(token), "erro vazou o token: {err}");
        }
    }
}
