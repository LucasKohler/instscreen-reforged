//! Persistent settings in %APPDATA%\instScreen\config.json (M5.5).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SourceChoice {
    Monitor(usize),
    Window(String),
    Webcam(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AudioChoice {
    /// System minus Discord when Discord runs, else whole system.
    Auto,
    System,
    App(String),
    /// Only these apps, mixed (older configs hold one `App`).
    Apps(Vec<String>),
    Off,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub source: SourceChoice,
    pub audio: AudioChoice,
    pub preset: usize,
    /// 0 = unknown (BWE only).
    pub upload_mbps: f32,
    pub max_viewers: usize,
    pub viewer_url: String,
    pub brokers: Vec<String>,
    /// Optional custom STUN servers (`host:port`); empty uses `stun::SERVERS`.
    pub stun_servers: Vec<String>,
    pub http_port: u16,
    /// Native viewer: name shown to the host, voice volume (0..1), and stream watch volume (0..1).
    pub viewer_name: String,
    pub volume: f32,
    pub stream_volume: f32,
    /// Last voice room code joined.
    pub voice_code: String,
    /// This person's secret: their public id on servers derives from it. Only the host of a
    /// server receives it (encrypted); everyone else sees the derived id.
    pub auth: String,
    /// Server notification sounds (messages, join/leave, mute).
    pub sounds: bool,
    /// Voice devices (WASAPI endpoint ids); empty = Windows default.
    pub mic_device: String,
    pub out_device: String,
    /// Link previews for our own messages (the site sees our IP, never our friends').
    pub link_previews: bool,
    /// Auto-download and decode image previews in chat (off = click to load).
    pub auto_load_images: bool,
    /// Our own bitrate for the chosen resolution (kbps); 0 = the preset's.
    pub custom_kbps: u32,
    /// Private stream: we accept each viewer (else anyone with the link gets in).
    pub private_stream: bool,
    /// Profile shown on servers; the picture is a local image, sent to each server we join.
    pub bio: String,
    pub avatar: String,
    /// "on" | "idle" | "dnd" | "inv".
    pub status: String,
    /// Call volume per person by id (0..2), and who is muted for us only.
    pub gains: std::collections::HashMap<String, f32>,
    pub muted_for_me: Vec<String>,
    /// DMs from people who aren't friends wait as requests (else they arrive like any DM).
    pub dm_requests: bool,
    /// People whose DM request we accepted.
    pub dm_ok: Vec<String>,
    /// Capture mouse cursor on screen shares.
    pub cursor: bool,
    /// Voice noise gate RMS threshold (0.0 = always open; ~0.008 = clean default).
    pub vad_threshold: f32,
    /// Microphone input gain (0.0..=3.0).
    pub mic_gain: f32,
    /// Bookmarked Squad Rooms: (display name, invite code).
    pub saved_servers: Vec<(String, String)>,
    /// Linux: follow the live Omarchy theme (off = the classic "Sala de Controle" palette).
    /// Kept on Windows too so a config file moves between systems unchanged; unused there.
    pub follow_omarchy_theme: bool,
    /// Linux: portal ScreenCast restore tokens of saved monitor picks, by connector name
    /// ("DP-3"; "portal" when the monitor is unknown). Rotated after every successful start.
    /// Kept on Windows too so a config file moves between systems unchanged; unused there.
    pub screencast_tokens: std::collections::BTreeMap<String, String>,
    /// Linux: restore token of the last "one window" pick. Unused on Windows.
    pub screencast_window_token: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            source: SourceChoice::Monitor(0),
            audio: AudioChoice::Auto,
            preset: 2, // 1080p60
            upload_mbps: 0.0,
            max_viewers: 5,
            viewer_url: crate::relay::DEFAULT_VIEWER_URL.into(),
            brokers: crate::relay::DEFAULT_BROKERS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            stun_servers: vec![],
            http_port: 8787,
            viewer_name: String::new(),
            volume: 1.0,
            stream_volume: 1.0,
            voice_code: String::new(),
            auth: crate::session::random_id(32),
            sounds: true,
            mic_device: String::new(),
            out_device: String::new(),
            link_previews: true,
            auto_load_images: true,
            custom_kbps: 0,
            private_stream: false,
            bio: String::new(),
            avatar: String::new(),
            status: "on".into(),
            gains: Default::default(),
            muted_for_me: vec![],
            dm_requests: false,
            dm_ok: vec![],
            cursor: true,
            vad_threshold: 0.008,
            mic_gain: 1.0,
            saved_servers: vec![],
            follow_omarchy_theme: cfg!(target_os = "linux"),
            screencast_tokens: Default::default(),
            screencast_window_token: None,
        }
    }
}

fn path() -> Option<PathBuf> {
    Some(crate::platform::paths::config_dir().join("config.json"))
}

impl AppConfig {
    pub fn load() -> Self {
        let Some(p) = path() else {
            return Self::default();
        };
        Self::load_from(&p)
    }

    /// `load` from an explicit path (tests use a temporary file, never the real config).
    fn load_from(p: &std::path::Path) -> Self {
        match std::fs::read_to_string(p) {
            Ok(s) => match Self::parse_with_migration(&s) {
                Some((c, migrated)) => {
                    if migrated {
                        c.save_to(p);
                    }
                    c
                }
                None => {
                    // Unreadable JSON: keep it aside so a subsequent save never silently
                    // replaces the user's `auth` (identity on servers) without a backup.
                    let aside = p.with_extension(format!(
                        "ilegivel-{}.json",
                        crate::platform::clock::now_secs()
                    ));
                    let _ = std::fs::rename(p, aside);
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                // Transient I/O lock (e.g. antivirus or parallel instance): never rename/delete.
                eprintln!("[config] erro lendo {}: {e}", p.display());
                Self::default()
            }
        }
    }

    /// Old GitHub Pages address, any trailing slash, case, or surrounding whitespace.
    fn is_legacy_github_pages_viewer_url(url: &str) -> bool {
        let normalized = url.trim().trim_end_matches('/').to_ascii_lowercase();
        normalized
            .strip_prefix("https://")
            .or_else(|| normalized.strip_prefix("http://"))
            .is_some_and(|rest| rest == "eduardotai.github.io/instscreen")
    }

    /// Rewrites a stored GitHub Pages viewer URL to `DEFAULT_VIEWER_URL`. Custom and empty
    /// values stay as they are. Returns whether the field changed (caller should persist).
    fn migrate_legacy_viewer_url(url: &mut String) -> bool {
        if Self::is_legacy_github_pages_viewer_url(url) {
            *url = crate::relay::DEFAULT_VIEWER_URL.to_string();
            true
        } else {
            false
        }
    }

    /// Settings from JSON (a UTF-8 BOM, as old Notepad writes, is fine), values kept in range.
    #[cfg(test)]
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Self::parse_with_migration(s).map(|(c, _)| c)
    }

    pub(crate) fn parse_with_migration(s: &str) -> Option<(Self, bool)> {
        let mut c: AppConfig = serde_json::from_str(s.trim_start_matches('\u{feff}')).ok()?;
        c.preset = c.preset.min(crate::pipeline::Preset::ALL.len() - 1);
        c.max_viewers = c.max_viewers.clamp(1, 10);
        c.volume = if c.volume.is_finite() {
            c.volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        c.stream_volume = if c.stream_volume.is_finite() {
            c.stream_volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        c.upload_mbps = if c.upload_mbps.is_finite() {
            c.upload_mbps.clamp(0.0, 10_000.0)
        } else {
            0.0
        };
        c.http_port = if c.http_port < 1024 {
            8787
        } else {
            c.http_port.min(65520)
        };
        c.custom_kbps = c.custom_kbps.min(50_000);
        c.vad_threshold = if c.vad_threshold.is_finite() {
            c.vad_threshold.clamp(0.0, 0.25)
        } else {
            0.008
        };
        c.mic_gain = if c.mic_gain.is_finite() {
            c.mic_gain.clamp(0.0, 3.0)
        } else {
            1.0
        };
        c.saved_servers.truncate(16);
        c.gains.values_mut().for_each(|g| {
            *g = if g.is_finite() {
                g.clamp(0.0, 2.0)
            } else {
                1.0
            };
        });
        if !matches!(c.status.as_str(), "on" | "idle" | "dnd" | "inv") {
            c.status = "on".into();
        }
        c.brokers.retain(|b| !b.trim().is_empty());
        if c.brokers.is_empty() {
            c.brokers = crate::relay::DEFAULT_BROKERS
                .iter()
                .map(|s| s.to_string())
                .collect();
        }
        if let AudioChoice::App(a) = &c.audio {
            c.audio = AudioChoice::Apps(vec![a.clone()]);
        }
        let migrated = Self::migrate_legacy_viewer_url(&mut c.viewer_url);
        Some((c, migrated))
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        self.save_to(&p);
    }

    fn save_to(&self, p: &std::path::Path) {
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Write-then-rename with PID-scoped temp file so a crash or parallel instance never truncates.
        let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follow_omarchy_theme_roundtrip_and_old_config() {
        let c = AppConfig {
            follow_omarchy_theme: !AppConfig::default().follow_omarchy_theme,
            ..Default::default()
        };
        let back = AppConfig::parse(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.follow_omarchy_theme, c.follow_omarchy_theme);
        // A config written before the field existed gets the platform default.
        let old = AppConfig::parse(r#"{"preset":1}"#).unwrap();
        assert_eq!(old.follow_omarchy_theme, cfg!(target_os = "linux"));
    }

    #[test]
    fn old_replay_and_ptt_keys_are_ignored() {
        // Configs written before the removal still carry these keys; serde ignores the unknown
        // fields, so the valid settings around them must survive untouched.
        let c = AppConfig::parse(
            r#"{"preset":1,"cursor":false,"max_viewers":3,"vad_threshold":0.02,"mic_gain":1.5,"replay_secs":60,"ptt_mode":true,"ptt_vk":86}"#,
        )
        .unwrap();
        assert_eq!(c.preset, 1);
        assert!(!c.cursor);
        assert_eq!(c.max_viewers, 3);
        assert!((c.vad_threshold - 0.02).abs() < f32::EPSILON);
        assert!((c.mic_gain - 1.5).abs() < f32::EPSILON);
        let saved = serde_json::to_value(&c).unwrap();
        assert!(saved.get("replay_secs").is_none());
        assert!(saved.get("ptt_mode").is_none());
        assert!(saved.get("ptt_vk").is_none());
    }

    #[test]
    fn screencast_tokens_roundtrip_and_old_config() {
        let mut c = AppConfig::default();
        c.screencast_tokens.insert("DP-3".into(), "tok-a".into());
        c.screencast_window_token = Some("tok-w".into());
        let back = AppConfig::parse(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(
            back.screencast_tokens.get("DP-3").map(String::as_str),
            Some("tok-a")
        );
        assert_eq!(back.screencast_window_token.as_deref(), Some("tok-w"));
        // A config written before the fields existed loads with them empty.
        let old = AppConfig::parse(r#"{"preset":1,"cursor":false}"#).unwrap();
        assert!(old.screencast_tokens.is_empty());
        assert!(old.screencast_window_token.is_none());
    }

    #[test]
    fn roundtrip_and_defaults() {
        let c = AppConfig {
            source: SourceChoice::Window("Jogo".into()),
            audio: AudioChoice::App("game.exe".into()),
            ..Default::default()
        };
        let s = serde_json::to_string(&c).unwrap();
        let back: AppConfig = serde_json::from_str(&s).unwrap();
        assert_eq!(back.source, c.source);
        assert_eq!(back.audio, c.audio);
        // Old/partial files fill in defaults.
        let partial: AppConfig = serde_json::from_str(r#"{"preset":1}"#).unwrap();
        assert_eq!(partial.preset, 1);
        assert_eq!(partial.max_viewers, 5);
        // Saved by old Notepad (UTF-8 BOM): still read, identity kept.
        let bom = format!("\u{feff}{s}");
        assert_eq!(AppConfig::parse(&bom).unwrap().auth, c.auth);
        assert_eq!(
            AppConfig::parse(r#"{"preset":99,"volume":7}"#)
                .unwrap()
                .preset,
            3
        );
        assert!(
            AppConfig::parse("{quebrado").is_none(),
            "load() moves it aside"
        );
        let clamped = AppConfig::parse(
            r#"{"upload_mbps":999999,"http_port":80,"status":"bogus","brokers":[],"stream_volume":5.0}"#,
        )
        .unwrap();
        assert_eq!(clamped.upload_mbps, 10_000.0);
        assert_eq!(clamped.http_port, 8787);
        assert_eq!(clamped.status, "on");
        assert!(!clamped.brokers.is_empty());
        assert_eq!(clamped.stream_volume, 1.0);
    }

    fn temp_config_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-config-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_from_moves_unreadable_json_aside() {
        let dir = temp_config_dir("ilegivel");
        let p = dir.join("config.json");
        std::fs::write(&p, "{quebrado").unwrap();

        let c = AppConfig::load_from(&p);

        let expected = AppConfig {
            auth: c.auth.clone(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "unreadable JSON falls back to defaults"
        );
        assert!(!p.exists(), "the unreadable file is moved aside");
        let mut aside = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let candidate = entry.unwrap().path();
            let name = candidate.file_name().unwrap().to_string_lossy();
            if name.starts_with("config.ilegivel-") && name.ends_with(".json") {
                aside.push(candidate);
            }
        }
        assert_eq!(aside.len(), 1, "one backup is kept: {aside:?}");
        assert_eq!(std::fs::read_to_string(&aside[0]).unwrap(), "{quebrado");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_saves_migration_to_the_same_path() {
        let dir = temp_config_dir("migracao");
        let p = dir.join("config.json");
        let legacy = r#"{"viewer_url":"https://eduardotai.github.io/instscreen/"}"#;
        std::fs::write(&p, legacy).unwrap();

        let c = AppConfig::load_from(&p);

        assert_eq!(c.viewer_url, crate::relay::DEFAULT_VIEWER_URL);
        let saved = std::fs::read_to_string(&p).unwrap();
        let (again, migrated_again) = AppConfig::parse_with_migration(&saved).unwrap();
        assert!(
            !migrated_again,
            "the migration was persisted to the same file"
        );
        assert_eq!(again.viewer_url, crate::relay::DEFAULT_VIEWER_URL);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_old_github_pages_viewer_url() {
        let cases = [
            "https://eduardotai.github.io/instscreen/",
            "https://eduardotai.github.io/instscreen",
            " HTTPS://EduardoTai.GitHub.io/instScreen/ ",
            "http://eduardotai.github.io/instscreen/",
        ];
        for raw in cases {
            let json = format!(
                r#"{{"viewer_url":{}}}"#,
                serde_json::to_string(raw).unwrap()
            );
            let (c, migrated) = AppConfig::parse_with_migration(&json).unwrap();
            assert!(migrated, "raw={raw:?}");
            assert_eq!(
                c.viewer_url,
                crate::relay::DEFAULT_VIEWER_URL,
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn keeps_custom_viewer_url() {
        let (c, migrated) =
            AppConfig::parse_with_migration(r#"{"viewer_url":"https://cdn.example/viewer/"}"#)
                .unwrap();
        assert!(!migrated);
        assert_eq!(c.viewer_url, "https://cdn.example/viewer/");
    }

    #[test]
    fn empty_viewer_url_stays_empty() {
        let (c, migrated) = AppConfig::parse_with_migration(r#"{"viewer_url":""}"#).unwrap();
        assert!(!migrated);
        assert_eq!(c.viewer_url, "");
        // Missing field still fills today's default (the public viewer).
        let (c, migrated) = AppConfig::parse_with_migration("{}").unwrap();
        assert!(!migrated);
        assert_eq!(c.viewer_url, crate::relay::DEFAULT_VIEWER_URL);
    }
}
