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
    pub http_port: u16,
    /// Native viewer: name shown to the host, and playback volume (0..1).
    pub viewer_name: String,
    pub volume: f32,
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
            http_port: 8787,
            viewer_name: String::new(),
            volume: 1.0,
            voice_code: String::new(),
            auth: crate::session::random_id(32),
            sounds: true,
            mic_device: String::new(),
            out_device: String::new(),
            link_previews: true,
            custom_kbps: 0,
            private_stream: false,
            bio: String::new(),
            avatar: String::new(),
            status: "on".into(),
            gains: Default::default(),
            muted_for_me: vec![],
            dm_requests: false,
            dm_ok: vec![],
        }
    }
}

fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("instScreen").join("config.json"))
}

impl AppConfig {
    pub fn load() -> Self {
        let Some(p) = path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&p).ok().map(|s| Self::parse(&s)) {
            Some(Some(c)) => c,
            Some(None) => {
                // Unreadable: keep it aside. The next save would otherwise replace it and its
                // `auth` (this person's identity on servers) with a fresh one.
                let aside =
                    p.with_extension(format!("ilegivel-{}.json", crate::community::now_secs()));
                let _ = std::fs::rename(&p, aside);
                Self::default()
            }
            None => Self::default(),
        }
    }

    /// Settings from JSON (a UTF-8 BOM, as old Notepad writes, is fine), values kept in range.
    fn parse(s: &str) -> Option<Self> {
        let mut c: AppConfig = serde_json::from_str(s.trim_start_matches('\u{feff}')).ok()?;
        c.preset = c.preset.min(crate::pipeline::Preset::ALL.len() - 1);
        c.max_viewers = c.max_viewers.clamp(1, 10);
        c.volume = c.volume.clamp(0.0, 1.0);
        c.custom_kbps = c.custom_kbps.min(50_000);
        c.gains.values_mut().for_each(|g| *g = g.clamp(0.0, 2.0));
        if let AudioChoice::App(a) = &c.audio {
            c.audio = AudioChoice::Apps(vec![a.clone()]);
        }
        Some(c)
    }

    pub fn save(&self) {
        if let Some(p) = path() {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            // Write-then-rename so a crash mid-write never leaves a truncated config.
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap_or_default()).is_ok()
            {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    }
}
