//! Persistent settings in %APPDATA%\instScreen\config.json (M5.5).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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
    pub brokers: Vec<String>,
    /// Optional custom STUN servers (`host:port`); empty uses `stun::SERVERS`.
    pub stun_servers: Vec<String>,
    pub http_port: u16,
    /// Native viewer: name shown to the host, and stream watch volume (0..1).
    pub viewer_name: String,
    pub stream_volume: f32,
    /// Playback device (endpoint id); empty = system default.
    pub out_device: String,
    /// Our own bitrate for the chosen resolution (kbps); 0 = the preset's.
    pub custom_kbps: u32,
    /// Private stream: we accept each viewer (else anyone with the link gets in).
    pub private_stream: bool,
    /// Capture mouse cursor on screen shares.
    pub cursor: bool,
    /// Linux: portal ScreenCast restore tokens of saved monitor picks, by connector name
    /// ("DP-3"; "portal" when the monitor is unknown). Rotated after every successful start.
    /// Kept on Windows too so a config file moves between systems unchanged; unused there.
    pub screencast_tokens: std::collections::BTreeMap<String, String>,
    /// Linux: restore token of the last "one window" pick. Unused on Windows.
    pub screencast_window_token: Option<String>,
    /// Fixed room (id + token as one indivisible pair); `None` until one is
    /// created. Absent in configs written before the field existed.
    pub room: Option<crate::session::Room>,
}

/// RAII handle owning the local fixed-room lease for one profile.
///
/// The lease is a `std::fs::File` lock (`try_lock`) on a stable side file
/// next to the config, opened without truncating and never removed: dropping
/// the handle unlocks and closes it. Separate opens conflict even inside one
/// process, which is what makes two local instances of the same profile
/// exclude each other from the fixed room.
pub struct FixedRoomLease {
    file: std::fs::File,
}

impl Drop for FixedRoomLease {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Short-lived guard for whole-config read-modify-write cycles. Always taken
/// after the fixed-room lease when both are needed, and never re-entered:
/// code holding it uses the `*_locked` helpers, which do not lock again.
struct ConfigWriteLock {
    file: std::fs::File,
}

impl Drop for ConfigWriteLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// The pair resolved for one share. `lease` is `Some` only for the fixed
/// room's current holder; an ephemeral share carries no lease. Moving the
/// acquisition (never cloning it) transfers possession: rotation extracts
/// it from the old session before teardown and hands it to the next one, so
/// possession never lapses in between.
pub struct RoomAcquisition {
    pub room: crate::session::Room,
    lease: Option<FixedRoomLease>,
}

impl RoomAcquisition {
    /// True while this acquisition holds the fixed room.
    pub fn is_fixed(&self) -> bool {
        self.lease.is_some()
    }

    /// Ephemeral acquisition for an additional share: no lease, never persisted.
    pub(crate) fn ephemeral(room: crate::session::Room) -> Self {
        Self { room, lease: None }
    }

    /// Confirmed rotation at the normal config path, under the held lease.
    pub fn rotate(&mut self, cfg: &mut AppConfig) -> anyhow::Result<()> {
        let Some(p) = path() else {
            anyhow::bail!(
                "não foi possível salvar a nova sala fixa: caminho da configuração indisponível"
            )
        };
        self.rotate_at(cfg, &p)
    }

    /// Confirmed rotation under the live lease: persists the new pair and
    /// updates `cfg.room` and `self.room` without dropping or reacquiring
    /// the lease, so possession never lapses while the next session is
    /// prepared. On a write failure both rooms stay as they were. The pair
    /// currently on disk wins for every other field, so preferences saved
    /// by other instances are preserved.
    pub fn rotate_at(&mut self, cfg: &mut AppConfig, path: &Path) -> anyhow::Result<()> {
        if !self.is_fixed() {
            anyhow::bail!("sem posse da sala fixa: nada para rotacionar");
        }
        let _lock = AppConfig::acquire_write_lock(path)?;
        let candidate = AppConfig::rotate_pair_locked(path, cfg)?;
        cfg.room = Some(candidate.clone());
        self.room = candidate;
        Ok(())
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            source: SourceChoice::Monitor(0),
            audio: AudioChoice::Auto,
            preset: 2, // 1080p60
            upload_mbps: 0.0,
            max_viewers: 5,
            brokers: crate::relay::DEFAULT_BROKERS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            stun_servers: vec![],
            http_port: 8787,
            viewer_name: String::new(),
            stream_volume: 1.0,
            out_device: String::new(),
            custom_kbps: 0,
            private_stream: false,
            cursor: true,
            screencast_tokens: Default::default(),
            screencast_window_token: None,
            room: None,
        }
    }
}

pub(crate) fn path() -> Option<PathBuf> {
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
                    // replaces the user's settings without a backup. The aside move is
                    // serialized with writers and the file is re-read under the write
                    // lock: another instance may have finished a valid save after our
                    // first read, and a valid new file must never be moved aside.
                    let Ok(_lock) = Self::acquire_write_lock(p) else {
                        return Self::default();
                    };
                    match Self::read_disk_locked(p) {
                        Ok(Some((c, migrated))) => {
                            if migrated {
                                let _ = c.write_atomic_locked(p);
                            }
                            c
                        }
                        Ok(None) | Err(_) => Self::default(),
                    }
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

    /// Settings from JSON (a UTF-8 BOM, as old Notepad writes, is fine), values kept in range.
    /// Unknown legacy keys (e.g. the removed `viewer_url`) are ignored by serde.
    #[cfg(test)]
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Self::parse_with_migration(s).map(|(c, _)| c)
    }

    pub(crate) fn parse_with_migration(s: &str) -> Option<(Self, bool)> {
        let mut c: AppConfig = serde_json::from_str(s.trim_start_matches('\u{feff}')).ok()?;
        c.preset = c.preset.min(crate::pipeline::Preset::ALL.len() - 1);
        c.max_viewers = c.max_viewers.clamp(1, 10);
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
        Some((c, false))
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        self.save_to(&p);
    }

    fn save_to(&self, p: &std::path::Path) {
        let _ = self.save_to_result(p);
    }

    /// `save_to` with the failure propagated. Errors carry no config contents:
    /// the persisted room candidate is a secret and must never reach logs/errors.
    /// The whole read-modify-write runs under the short write lock, and the
    /// pair currently on disk wins: a plain save applies this instance's
    /// preferences but never resurrects a room pair an older load saw.
    fn save_to_result(&self, p: &std::path::Path) -> anyhow::Result<()> {
        let _lock = Self::acquire_write_lock(p)?;
        self.save_to_result_locked(p)
    }

    /// `save_to_result` for callers already holding the write lock. A valid
    /// file at `p` contributes its room field exactly as saved (even `None`:
    /// a plain save never resurrects a pair over a recorded absence); only a
    /// missing target (exporting to an explicitly empty path) keeps this
    /// instance's room.
    fn save_to_result_locked(&self, p: &std::path::Path) -> anyhow::Result<()> {
        let mut merged = self.clone();
        if let Some((disk, _)) = Self::read_disk_locked(p)? {
            merged.room = disk.room;
        }
        merged.write_atomic_locked(p)
    }

    /// Atomic write-then-rename. The caller must hold the write lock so the
    /// PID-scoped temp file is never contended inside this process either.
    fn write_atomic_locked(&self, p: &std::path::Path) -> anyhow::Result<()> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|_| anyhow::anyhow!("não foi possível preparar a configuração para salvar"))?;
        if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| {
                anyhow::anyhow!("não foi possível criar a pasta da configuração: {e}")
            })?;
        }
        // Write-then-rename with PID-scoped temp file so a crash or parallel instance never truncates.
        let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, json).map_err(|e| {
            anyhow::anyhow!("não foi possível escrever a configuração temporária: {e}")
        })?;
        if let Err(e) = std::fs::rename(&tmp, p) {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow::anyhow!(
                "não foi possível salvar a configuração: {e}"
            ));
        }
        Ok(())
    }

    /// Acquire the room for a new share at the normal config path: the fixed
    /// room under its local lease when free (first use generates and persists
    /// the pair), else an independent ephemeral pair holding no lease.
    pub fn acquire_room_for_share(&mut self) -> anyhow::Result<RoomAcquisition> {
        let Some(p) = path() else {
            anyhow::bail!(
                "não foi possível salvar a sala fixa: caminho da configuração indisponível"
            )
        };
        self.acquire_room_for_share_at(&p)
    }

    /// Single production acquisition path (GUI and CLI `serve` alike). Lease
    /// first, write lock second: on `WouldBlock` the fixed pair is in use by
    /// another instance, so an ephemeral pair is returned touching neither
    /// the file nor `self.room`. On success the pair is re-read from disk
    /// under the write lock (a stale `AppConfig` picks up rotations made by
    /// others), generating and persisting it only when the disk has none.
    /// Dropping the returned acquisition releases the lease.
    pub(crate) fn acquire_room_for_share_at(
        &mut self,
        path: &std::path::Path,
    ) -> anyhow::Result<RoomAcquisition> {
        let Some(lease) = Self::try_lease(path)? else {
            return Ok(RoomAcquisition::ephemeral(crate::session::Room::generate()));
        };
        match self.fixed_room_under_write_lock(path) {
            Ok(room) => Ok(RoomAcquisition {
                room,
                lease: Some(lease),
            }),
            Err(e) => Err(e),
        }
    }

    /// Under the write lock (taken here, lease already held by the caller):
    /// reuse only a pair actually read from disk; when no valid recorded
    /// pair exists (missing file, invalid JSON just moved aside, or a valid
    /// file with room `None`) generate and persist a fresh pair under the
    /// lock before returning, never a stale in-memory one.
    fn fixed_room_under_write_lock(
        &mut self,
        path: &std::path::Path,
    ) -> anyhow::Result<crate::session::Room> {
        let _lock = Self::acquire_write_lock(path)?;
        let (mut base, existing) = match Self::read_disk_locked(path)? {
            Some((disk, _)) => {
                let room = disk.room.clone();
                (disk, room)
            }
            None => (self.clone(), None),
        };
        if let Some(room) = existing {
            self.room = Some(room.clone());
            return Ok(room);
        }
        let candidate = crate::session::Room::generate();
        base.room = Some(candidate.clone());
        base.write_atomic_locked(path)
            .map_err(|e| anyhow::anyhow!("não foi possível salvar a sala fixa: {e:#}"))?;
        self.room = Some(candidate.clone());
        Ok(candidate)
    }

    /// Pre-lease test seam: `true` hands out an ephemeral pair, `false`
    /// acquires (and immediately releases) the fixed room. Production code
    /// uses `acquire_room_for_share_at` and keeps the acquisition alive.
    #[cfg(test)]
    fn room_for_share_at(
        &mut self,
        path: &std::path::Path,
        fixed_room_in_use: bool,
    ) -> anyhow::Result<crate::session::Room> {
        if fixed_room_in_use {
            return Ok(crate::session::Room::generate());
        }
        let acquisition = self.acquire_room_for_share_at(path)?;
        Ok(acquisition.room)
    }

    /// Pre-lease test seam over the shared rotation routine: cancelling
    /// (`confirmed == false`) touches nothing; confirming persists the new
    /// pair before updating `self.room`. Production rotation goes through
    /// `RoomAcquisition::rotate_at`, which keeps the lease across the swap.
    #[cfg(test)]
    fn rotate_room_at(
        &mut self,
        path: &std::path::Path,
        confirmed: bool,
    ) -> anyhow::Result<Option<crate::session::Room>> {
        if !confirmed {
            return Ok(None);
        }
        let _lock = Self::acquire_write_lock(path)?;
        let candidate = Self::rotate_pair_locked(path, self)?;
        self.room = Some(candidate.clone());
        Ok(Some(candidate))
    }

    /// Stable lease side-file path for a config path (never removed).
    fn lease_path(p: &std::path::Path) -> PathBuf {
        p.with_extension("room.lock")
    }

    /// Stable write-lock side-file path for a config path (never removed).
    fn write_lock_path(p: &std::path::Path) -> PathBuf {
        p.with_extension("write.lock")
    }

    /// Open (creating if needed, never truncating) a lock side file.
    fn open_lock_file(lock_path: &std::path::Path) -> anyhow::Result<std::fs::File> {
        if let Some(dir) = lock_path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| {
                anyhow::anyhow!("não foi possível criar a pasta da configuração: {e}")
            })?;
        }
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|e| anyhow::anyhow!("não foi possível abrir a trava da configuração: {e}"))
    }

    /// Try the fixed-room lease without blocking: `WouldBlock` means another
    /// instance holds it; any other failure is a real error, propagated.
    fn try_lease(p: &std::path::Path) -> anyhow::Result<Option<FixedRoomLease>> {
        let file = Self::open_lock_file(&Self::lease_path(p))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(FixedRoomLease { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(anyhow::anyhow!("não foi possível travar a sala fixa: {e}"))
            }
        }
    }

    /// Take the short write lock (blocking) that serializes every whole-config
    /// read-modify-write, ordinary saves included.
    fn acquire_write_lock(p: &std::path::Path) -> anyhow::Result<ConfigWriteLock> {
        let file = Self::open_lock_file(&Self::write_lock_path(p))?;
        file.lock().map_err(|e| {
            anyhow::anyhow!("não foi possível travar a gravação da configuração: {e}")
        })?;
        Ok(ConfigWriteLock { file })
    }

    /// Read the config on disk for a locked update as `Some((config,
    /// migrated))`, or `None` when no usable file is there (missing, or
    /// invalid JSON just moved aside as backup). A failed backup move and
    /// transient I/O errors are propagated so callers never overwrite a
    /// pair they could not read, nor an unreadable file without its backup.
    /// The caller must hold the write lock.
    fn read_disk_locked(p: &std::path::Path) -> anyhow::Result<Option<(AppConfig, bool)>> {
        match std::fs::read_to_string(p) {
            Ok(s) => match Self::parse_with_migration(&s) {
                Some((c, migrated)) => Ok(Some((c, migrated))),
                None => {
                    Self::move_invalid_aside(p)?;
                    Ok(None)
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::anyhow!(
                "não foi possível ler a configuração atual: {e}"
            )),
        }
    }

    /// Move an unreadable config file aside under a timestamped name so no
    /// later save silently destroys the user's settings without a backup.
    /// A failed move is an error: writing paths must not replace the
    /// unreadable file without its backup.
    fn move_invalid_aside(p: &std::path::Path) -> anyhow::Result<()> {
        let aside = p.with_extension(format!(
            "ilegivel-{}.json",
            crate::platform::clock::now_secs()
        ));
        std::fs::rename(p, aside).map_err(|e| {
            anyhow::anyhow!("não foi possível preservar a configuração ilegível: {e}")
        })?;
        Ok(())
    }

    /// Rotation core shared by `RoomAcquisition::rotate_at` and the test
    /// seam: under the write lock (held by the caller), take the preferences
    /// currently on disk as the base, swap in a fresh pair, and write
    /// atomically. Nothing in memory is updated here, so a failure leaves
    /// every caller's rooms exactly as they were.
    fn rotate_pair_locked(
        path: &std::path::Path,
        fallback: &Self,
    ) -> anyhow::Result<crate::session::Room> {
        let mut base = match Self::read_disk_locked(path)? {
            Some((disk, _)) => disk,
            None => fallback.clone(),
        };
        let candidate = crate::session::Room::generate();
        base.room = Some(candidate.clone());
        base.write_atomic_locked(path)
            .map_err(|e| anyhow::anyhow!("não foi possível salvar a nova sala fixa: {e:#}"))?;
        Ok(candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_replay_ptt_and_voice_keys_are_ignored() {
        // Configs written before the removals still carry these keys; serde ignores the unknown
        // fields, so the valid settings around them must survive untouched.
        let c = AppConfig::parse(
            r#"{"preset":1,"cursor":false,"max_viewers":3,"viewer_name":"Eu","vad_threshold":0.02,"mic_gain":1.5,"volume":0.5,"voice_code":"srv","saved_servers":[],"replay_secs":60,"ptt_mode":true,"ptt_vk":86}"#,
        )
        .unwrap();
        assert_eq!(c.preset, 1);
        assert!(!c.cursor);
        assert_eq!(c.max_viewers, 3);
        assert_eq!(c.viewer_name, "Eu");
        let saved = serde_json::to_value(&c).unwrap();
        for gone in [
            "replay_secs",
            "ptt_mode",
            "ptt_vk",
            "vad_threshold",
            "mic_gain",
            "volume",
            "voice_code",
            "saved_servers",
        ] {
            assert!(saved.get(gone).is_none(), "{gone} deve ser descartado");
        }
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
        // Saved by old Notepad (UTF-8 BOM): still read, settings kept.
        let bom = format!("\u{feff}{s}");
        assert_eq!(AppConfig::parse(&bom).unwrap().source, c.source);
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

        let expected = AppConfig::default();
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
    fn save_to_then_load_from_roundtrips_through_temp_file() {
        // Whole-config file roundtrip on a temp path (never the real config): the
        // substrate a persisted room pair must survive unchanged. The pair fields
        // do not exist yet, so no pair is asserted here.
        let dir = temp_config_dir("roundtrip-file");
        let p = dir.join("config.json");

        // First run, nothing saved yet: defaults, and loading creates nothing.
        let fresh = AppConfig::load_from(&p);
        assert_eq!(
            serde_json::to_value(&fresh).unwrap(),
            serde_json::to_value(AppConfig::default()).unwrap()
        );
        assert!(!p.exists(), "loading a missing file must not create it");

        let c = AppConfig {
            preset: 1,
            max_viewers: 3,
            viewer_name: "sala-sintetica".into(),
            private_stream: true,
            cursor: false,
            ..Default::default()
        };
        c.save_to(&p);
        assert!(p.exists());

        let back = AppConfig::load_from(&p);
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&c).unwrap(),
            "the whole config must survive a save/load cycle through the file"
        );
        assert_eq!(back.preset, 1);
        assert!(!back.cursor);
        assert!(back.private_stream);
        assert_eq!(back.viewer_name, "sala-sintetica");
        assert_eq!(back.max_viewers, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn room_pair_survives_load_save_cycle_in_temp_file() {
        // Synthetic fixture only: the indivisible room pair plus the settings
        // around it must come back together after load -> save -> inspect.
        let dir = temp_config_dir("room-fixture");
        let p = dir.join("config.json");
        std::fs::write(
            &p,
            r#"{"preset":1,"cursor":false,"viewer_name":"sala-sintetica","room":{"id":"sala-sintetica","token":"token-sintetico"}}"#,
        )
        .unwrap();

        let loaded = AppConfig::load_from(&p);
        assert_eq!(loaded.preset, 1);
        assert!(!loaded.cursor);
        assert_eq!(loaded.viewer_name, "sala-sintetica");
        let pair = serde_json::json!({"id": "sala-sintetica", "token": "token-sintetico"});
        let serialized = serde_json::to_value(&loaded).unwrap();
        assert_eq!(serialized["room"], pair, "load must keep the room pair");

        let out = dir.join("saved.json");
        loaded.save_to(&out);
        let reparsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(reparsed["room"], pair, "save must keep the room pair");
        assert_eq!(reparsed["preset"], 1);
        assert_eq!(reparsed["viewer_name"], "sala-sintetica");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_without_room_loads_with_other_settings_preserved() {
        let dir = temp_config_dir("room-absent");
        let p = dir.join("config.json");
        std::fs::write(
            &p,
            r#"{"preset":1,"cursor":false,"viewer_name":"sala-sintetica"}"#,
        )
        .unwrap();

        let loaded = AppConfig::load_from(&p);

        let expected = AppConfig {
            preset: 1,
            viewer_name: "sala-sintetica".into(),
            cursor: false,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_viewer_url_key_is_ignored() {
        // Configs written before the web viewer was removed still carry `viewer_url`;
        // serde ignores the unknown key and the valid settings around it survive.
        let (c, migrated) = AppConfig::parse_with_migration(
            r#"{"preset":1,"viewer_url":"https://instscreen.com.br/"}"#,
        )
        .unwrap();
        assert!(!migrated);
        assert_eq!(c.preset, 1);
        assert!(
            serde_json::to_value(&c)
                .unwrap()
                .get("viewer_url")
                .is_none(),
            "viewer_url is no longer persisted"
        );
        let (c, migrated) = AppConfig::parse_with_migration("{}").unwrap();
        assert!(!migrated);
        assert_eq!(c.preset, 2);
    }

    fn assert_generated_room_shape(room: &crate::session::Room) {
        assert_eq!(room.id.len(), 10, "room id must have 10 chars");
        assert_eq!(room.token.len(), 22, "room token must have 22 chars");
        assert!(
            room.id.bytes().all(|b| b.is_ascii_alphanumeric()),
            "room id must be alphanumeric"
        );
        assert!(
            room.token.bytes().all(|b| b.is_ascii_alphanumeric()),
            "room token must be alphanumeric"
        );
    }

    #[test]
    fn first_fixed_share_generates_and_persists_room_pair() {
        let dir = temp_config_dir("fixed-room-first");
        let p = dir.join("config.json");
        let mut config = AppConfig::load_from(&p);
        assert!(config.room.is_none());

        let room = config.room_for_share_at(&p, false).unwrap();

        assert_generated_room_shape(&room);
        assert_eq!(config.room, Some(room.clone()));
        assert_eq!(
            AppConfig::load_from(&p).room,
            Some(room.clone()),
            "first fixed share must persist the whole pair"
        );
        let relay = crate::relay::RelayConfig::default();
        let first_link = relay.link(&room);

        let mut reloaded = AppConfig::load_from(&p);
        let again = reloaded.room_for_share_at(&p, false).unwrap();
        assert_eq!(again, room);
        assert_eq!(relay.link(&again), first_link);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn occupied_fixed_room_gives_independent_pair_then_is_reused() {
        let dir = temp_config_dir("fixed-room-occupied");
        let p = dir.join("config.json");
        let mut config = AppConfig::load_from(&p);
        let fixed = config.room_for_share_at(&p, false).unwrap();
        let bytes_before = std::fs::read(&p).unwrap();

        let ephemeral = config.room_for_share_at(&p, true).unwrap();

        assert_generated_room_shape(&ephemeral);
        assert_ne!(ephemeral, fixed);
        assert_ne!(ephemeral.id, fixed.id);
        assert_ne!(ephemeral.token, fixed.token);
        assert_eq!(config.room, Some(fixed.clone()));
        assert_eq!(
            std::fs::read(&p).unwrap(),
            bytes_before,
            "sharing while the fixed room is in use must not touch its file"
        );
        assert_eq!(AppConfig::load_from(&p).room, Some(fixed.clone()));

        let reused = config.room_for_share_at(&p, false).unwrap();
        assert_eq!(reused, fixed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_room_cancel_preserves_and_confirm_revokes_previous_token() {
        let dir = temp_config_dir("fixed-room-rotate");
        let p = dir.join("config.json");
        let mut config = AppConfig::load_from(&p);
        let original = config.room_for_share_at(&p, false).unwrap();
        let bytes_before = std::fs::read(&p).unwrap();

        let cancelled = config.rotate_room_at(&p, false).unwrap();
        assert!(cancelled.is_none());
        assert_eq!(config.room, Some(original.clone()));
        assert_eq!(
            std::fs::read(&p).unwrap(),
            bytes_before,
            "cancelling rotation must not touch the file bytes"
        );
        assert_eq!(AppConfig::load_from(&p).room, Some(original.clone()));

        let rotated = config
            .rotate_room_at(&p, true)
            .unwrap()
            .expect("confirming rotation returns the new pair");

        assert_generated_room_shape(&rotated);
        assert_ne!(rotated, original);
        assert_ne!(rotated.id, original.id);
        assert_ne!(rotated.token, original.token);
        assert_eq!(config.room, Some(rotated.clone()));
        assert_eq!(
            AppConfig::load_from(&p).room,
            Some(rotated.clone()),
            "confirmed rotation must persist the whole new pair"
        );
        let relay = crate::relay::RelayConfig::default();
        assert_ne!(relay.link(&rotated), relay.link(&original));

        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        let ask = |presented: &str| {
            let body = serde_json::json!({
                "sdp": "v=0",
                "name": "Convidado",
                "t": presented,
            })
            .to_string();
            crate::signal::handle_offer(&hub, &rotated.token, &body, crate::rtc::OfferRoute::Mqtt)
        };
        let (code, resp) = ask(&original.token);
        assert_eq!(code, 403, "previous token must be denied: {resp}");
        let resp_value: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(
            resp_value["error"]
                .as_str()
                .unwrap()
                .contains("Link inválido"),
            "{resp}"
        );
        let (code, resp) = ask(&rotated.token);
        assert_eq!(code, 409, "new token must pass admission: {resp}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_room_write_failure_preserves_previous_pair_in_memory() {
        let dir = temp_config_dir("fixed-room-rotate-fails");
        let p = dir.join("config.json");
        let mut config = AppConfig::load_from(&p);
        let previous = config.room_for_share_at(&p, false).unwrap();

        let blocker = dir.join("bloqueio");
        std::fs::write(&blocker, "arquivo regular, nao diretorio").unwrap();
        let impossible = blocker.join("config.json");

        let result = config.rotate_room_at(&impossible, true);

        assert!(result.is_err(), "unwritable path must return error");
        assert_eq!(config.room, Some(previous));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regression coverage for exclusive use of the fixed room between two
    // local instances of the same profile: separate `AppConfig` loads of the
    // same file, each acquisition holding its own independent lock handle.
    // Expected seam for the implementation step (no production code here):
    //
    //   pub struct FixedRoomLease { /* owns the lock handle; Drop releases it */ }
    //   pub struct RoomAcquisition {
    //       pub room: Room,
    //       lease: Option<FixedRoomLease>,
    //   }
    //   impl RoomAcquisition {
    //       pub fn is_fixed(&self) -> bool;
    //       pub fn rotate_at(
    //           &mut self,
    //           cfg: &mut AppConfig,
    //           path: &std::path::Path,
    //       ) -> anyhow::Result<()>;
    //   }
    //   impl AppConfig {
    //       fn acquire_room_for_share_at(
    //           &mut self,
    //           path: &std::path::Path,
    //       ) -> anyhow::Result<RoomAcquisition>;
    //   }
    //
    // `acquire_room_for_share_at` tries to take the lease: on success it
    // returns the persisted pair (generating and persisting it on first use)
    // holding the lease; while another instance holds the lease it returns an
    // independent ephemeral pair holding no lease, touching neither the
    // file nor `self.room`. Dropping the acquisition releases the lease, and
    // the lock must conflict across independent handles even within this one
    // test process. `rotate_at` is the confirmed rotation only (cancelling
    // stays with `rotate_room_at`): it persists the new pair and updates
    // `cfg.room` and `self.room` without dropping or reacquiring the lease,
    // so possession never lapses while the next session is prepared; on a
    // write failure both rooms stay as they were. A plain `save_to` from an
    // instance loaded before a rotation must preserve the pair on disk.

    #[test]
    fn second_instance_gets_ephemeral_while_first_holds_fixed_room_then_recovers_it() {
        let dir = temp_config_dir("fixed-room-two-instances");
        let p = dir.join("config.json");
        let mut cfg_a = AppConfig::load_from(&p);
        let first: RoomAcquisition = cfg_a.acquire_room_for_share_at(&p).unwrap();
        assert!(
            first.is_fixed(),
            "first acquisition must hold the fixed room"
        );
        assert_generated_room_shape(&first.room);
        let fixed = first.room.clone();
        assert_eq!(cfg_a.room, Some(fixed.clone()));
        assert_eq!(
            AppConfig::load_from(&p).room,
            Some(fixed.clone()),
            "first acquisition must use and keep the persisted pair"
        );
        let fixed_link = crate::relay::RelayConfig::default().link(&fixed);
        let bytes_fixed = std::fs::read(&p).unwrap();

        // Second instance of the same profile: loaded separately and
        // acquiring through its own independent handle while the first
        // holder (`first`) is still live.
        let mut cfg_b = AppConfig::load_from(&p);
        let second = cfg_b.acquire_room_for_share_at(&p).unwrap();
        assert!(
            !second.is_fixed(),
            "fixed room in use by another instance must not be handed out again"
        );
        assert_generated_room_shape(&second.room);
        assert_ne!(second.room, fixed);
        assert_ne!(second.room.id, fixed.id);
        assert_ne!(second.room.token, fixed.token);
        assert_ne!(
            crate::relay::RelayConfig::default().link(&second.room),
            fixed_link,
            "the ephemeral invite must be independent of the fixed one"
        );
        assert_eq!(
            cfg_b.room,
            Some(fixed.clone()),
            "an ephemeral acquisition must not overwrite the instance room"
        );
        assert_eq!(
            std::fs::read(&p).unwrap(),
            bytes_fixed,
            "an ephemeral acquisition must not touch the persisted pair"
        );
        assert_eq!(AppConfig::load_from(&p).room, Some(fixed.clone()));
        drop(second);

        // Releasing the first holder frees the fixed room: the next
        // acquisition recovers the fixed invite unchanged.
        drop(first);
        let mut cfg_c = AppConfig::load_from(&p);
        let third: RoomAcquisition = cfg_c.acquire_room_for_share_at(&p).unwrap();
        assert!(
            third.is_fixed(),
            "after release the fixed room must be reusable"
        );
        assert_eq!(third.room, fixed);
        assert_eq!(
            crate::relay::RelayConfig::default().link(&third.room),
            fixed_link,
            "the next holder must recover the fixed invite"
        );
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotated_holder_keeps_lease_and_old_token_fails_admission() {
        let dir = temp_config_dir("fixed-room-rotate-lease");
        let p = dir.join("config.json");
        let mut cfg_a = AppConfig::load_from(&p);
        let mut holder: RoomAcquisition = cfg_a.acquire_room_for_share_at(&p).unwrap();
        assert!(holder.is_fixed());
        let old = holder.room.clone();

        // Confirmed rotation under the live lease: possession must not lapse
        // for a moment, so no competitor can slip in while the second
        // session is prepared from the rotated pair.
        holder.rotate_at(&mut cfg_a, &p).unwrap();
        let rotated = holder.room.clone();
        assert!(holder.is_fixed(), "rotation must not release the lease");
        assert_generated_room_shape(&rotated);
        assert_ne!(rotated, old);
        assert_ne!(rotated.id, old.id);
        assert_ne!(rotated.token, old.token);
        assert_eq!(cfg_a.room, Some(rotated.clone()));
        assert_eq!(AppConfig::load_from(&p).room, Some(rotated.clone()));

        let mut cfg_b = AppConfig::load_from(&p);
        let rival = cfg_b.acquire_room_for_share_at(&p).unwrap();
        assert!(
            !rival.is_fixed(),
            "the rotated holder must keep the lease during preparation"
        );
        assert_ne!(rival.room, old, "the old pair must not be handed out again");
        assert_ne!(rival.room, rotated);
        assert_eq!(
            AppConfig::load_from(&p).room,
            Some(rotated.clone()),
            "the old pair must not reappear on disk"
        );
        drop(rival);

        // The existing admission point decides revocation: with the new
        // token held, the old token is refused at the door (403) while the
        // new one passes it (409 on this junk SDP).
        let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
        let ask = |presented: &str| {
            let body = serde_json::json!({
                "sdp": "v=0",
                "name": "Convidado",
                "t": presented,
            })
            .to_string();
            crate::signal::handle_offer(&hub, &rotated.token, &body, crate::rtc::OfferRoute::Mqtt)
        };
        let (code, resp) = ask(&old.token);
        assert_eq!(code, 403, "previous token must be denied: {resp}");
        let resp_value: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(
            resp_value["error"]
                .as_str()
                .unwrap()
                .contains("Link inválido"),
            "{resp}"
        );
        let (code, resp) = ask(&rotated.token);
        assert_eq!(code, 409, "new token must pass admission: {resp}");
        drop(holder);

        // Once the rotated holder releases, the next holder gets the new
        // persisted pair — never the old one.
        let mut cfg_c = AppConfig::load_from(&p);
        let next: RoomAcquisition = cfg_c.acquire_room_for_share_at(&p).unwrap();
        assert!(next.is_fixed());
        assert_eq!(next.room, rotated);
        assert_ne!(next.room, old);
        drop(next);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_pref_save_preserves_rotated_room_pair_on_disk() {
        let dir = temp_config_dir("fixed-room-stale-save");
        let p = dir.join("config.json");
        let mut cfg_a = AppConfig::load_from(&p);
        let original = cfg_a.room_for_share_at(&p, false).unwrap();

        // Instance B was loaded before the rotation, so its in-memory pair
        // is the original one it no longer should write back.
        let mut cfg_b = AppConfig::load_from(&p);
        assert_eq!(cfg_b.room, Some(original.clone()));

        let rotated = cfg_a
            .rotate_room_at(&p, true)
            .unwrap()
            .expect("confirming rotation returns the new pair");
        assert_ne!(rotated, original);
        assert_eq!(AppConfig::load_from(&p).room, Some(rotated.clone()));

        // A plain preferences save from the stale instance must apply its
        // preference without resurrecting the pair it loaded earlier.
        cfg_b.viewer_name = "preferencia-sintetica".into();
        cfg_b.preset = 1;
        cfg_b.save_to(&p);

        let on_disk = AppConfig::load_from(&p);
        assert_eq!(
            on_disk.room,
            Some(rotated.clone()),
            "a stale plain save must preserve the pair currently on disk"
        );
        assert_eq!(on_disk.viewer_name, "preferencia-sintetica");
        assert_eq!(on_disk.preset, 1);
        let bytes = std::fs::read_to_string(&p).unwrap();
        assert!(
            !bytes.contains(&original.token),
            "the previous token must not return to disk"
        );

        // The following holder reloads the pair that is actually on disk.
        let mut cfg_c = AppConfig::load_from(&p);
        let next: RoomAcquisition = cfg_c.acquire_room_for_share_at(&p).unwrap();
        assert!(next.is_fixed());
        assert_eq!(next.room, rotated);
        drop(next);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
