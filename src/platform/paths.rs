//! Per-user directories. Always absolute-ish and never `Option`: if the OS offers no location the
//! fallback is `<temp>/instscreen`, so persistence never silently turns into a no-op.
//!
//! Windows uses `%APPDATA%\instScreen` and `%LOCALAPPDATA%\instScreen`.
//! Linux follows XDG (`~/.config/instscreen`, ...).

use std::path::PathBuf;

fn fallback() -> PathBuf {
    std::env::temp_dir().join("instscreen")
}

/// Settings and secrets (`config.json`, `servidor.json`).
#[cfg(windows)]
pub fn config_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(|a| PathBuf::from(a).join("instScreen"))
        .unwrap_or_else(fallback)
}

/// Persistent app data (uploaded attachments store, local connection log).
#[cfg(windows)]
pub fn data_dir() -> PathBuf {
    config_dir()
}

/// Re-downloadable data (downloaded attachments).
#[cfg(windows)]
pub fn cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|a| PathBuf::from(a).join("instScreen"))
        .unwrap_or_else(fallback)
}

#[cfg(target_os = "linux")]
pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("instscreen"))
        .unwrap_or_else(fallback)
}

#[cfg(target_os = "linux")]
pub fn data_dir() -> PathBuf {
    dirs::data_dir()
        .map(|d| d.join("instscreen"))
        .unwrap_or_else(fallback)
}

#[cfg(target_os = "linux")]
pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .map(|d| d.join("instscreen"))
        .unwrap_or_else(fallback)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dirs_are_absolute_and_never_panic() {
        for (name, d) in [
            ("config", super::config_dir()),
            ("data", super::data_dir()),
            ("cache", super::cache_dir()),
        ] {
            assert!(d.is_absolute(), "{name}: {}", d.display());
            assert!(d.components().count() > 1, "{name}");
            #[cfg(target_os = "linux")]
            {
                let last = d.file_name().unwrap().to_string_lossy().to_lowercase();
                assert_eq!(last, "instscreen", "{name}: {}", d.display());
            }
        }
    }
}
