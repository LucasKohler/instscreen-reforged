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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AudioAppMode {
    #[default]
    Exclude,
    Include,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub source: SourceChoice,
    /// Accompanying webcam BY NAME (etapa 3, 2.1): when the chosen
    /// source is a screen and this names a connected webcam, the
    /// share sends screen+webcam as two tracks under one identity;
    /// `None` = no accompanying webcam. Absent in older configs
    /// (serde default). Ignored while the source itself is the
    /// webcam (webcam-only share).
    #[serde(default)]
    pub webcam: Option<String>,
    pub audio: AudioChoice,
    /// PC-audio choice saved while `audio` is `Off`, so toggling audio back on
    /// after a restart restores the previous per-app rule instead of Auto.
    #[serde(default)]
    pub audio_before_off: Option<AudioChoice>,
    /// Per-app audio rule: `Exclude` captures everything except
    /// `audio_excluded_apps`; `Include` captures only `AudioChoice::Apps`.
    #[serde(default)]
    pub audio_app_mode: AudioAppMode,
    /// Executable names excluded in `AudioAppMode::Exclude` (case-insensitive).
    pub audio_excluded_apps: Vec<String>,
    pub preset: usize,
    /// Settings 3.3 quality control: true = AUTO (each viewer gets what
    /// their PC/connection can handle, capped at the 1080p60 plan), false =
    /// the explicit `preset` (1080p60 or 720p30). Absent in older configs.
    pub quality_auto: bool,
    /// Windows: launch instScreen at login so the fixed room is online as
    /// soon as the PC boots. The field is kept on Linux (where the control
    /// is hidden) so a shared config stays portable. Absent in older configs.
    pub open_with_windows: bool,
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
    /// created. Absent in configs written before the field existed. A
    /// malformed pair (mistyped, missing a half, or not generator-shaped)
    /// also deserializes as `None`, never as an error, so the readable
    /// preferences around it survive.
    #[serde(default, deserialize_with = "deserialize_persisted_room")]
    pub room: Option<crate::session::Room>,
    /// Owner admission signing key (hex scalar, p256): signs grants and
    /// refusals for the fixed room. Secret like the room token; NEVER
    /// written into an invite (only its public key travels, as `k=`).
    /// Absent in configs written before admission existed; generated and
    /// persisted on first fixed-room ownership.
    #[serde(default)]
    pub owner_signing_key: Option<String>,
    /// This installation's transmitter identity key (hex scalar, p256):
    /// its public key is the stable identity under which this machine
    /// asks other owners for a slot. Secret; never shared.
    #[serde(default)]
    pub transmitter_signing_key: Option<String>,
    /// Local evidence that an admission authority for this profile was
    /// already initialized (an empty snapshot was written before any
    /// publisher of the first epoch could emit). Set together with that
    /// first empty snapshot: a later MISSING snapshot with this flag set
    /// cannot prove the room empty, so the next epoch quarantines for
    /// the maximum grant validity instead of reopening every slot.
    #[serde(default)]
    pub admission_authority_initialized: bool,
}

/// Deserializer for `AppConfig::room` only: capture just this field as a
/// `Value` and keep it only when it is a complete generator-shaped pair.
/// Anything else (null, a string or other wrong type, a missing or
/// mistyped half, a wrong length or alphabet) becomes `None` instead of
/// failing the whole config, so readable preferences survive. Absence is
/// handled by the field's `serde(default)`. A syntax error in the JSON
/// stream itself still propagates as a parse error.
fn deserialize_persisted_room<'de, D>(d: D) -> Result<Option<crate::session::Room>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value::<crate::session::Room>(value)
        .ok()
        .filter(crate::session::Room::has_generated_shape))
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
/// A seat in somebody else's room: the owner public-key anchor from the
/// invite, this installation's transmitter identity key (hex scalar) and
/// the original invite link (the session's internet link).
#[derive(Clone)]
pub(crate) struct JoinSeat {
    pub owner_pubhex: String,
    pub identity_key_hex: String,
    pub link: String,
}

pub struct RoomAcquisition {
    pub room: crate::session::Room,
    lease: Option<FixedRoomLease>,
    /// Owner signing key (hex) when this acquisition owns the room
    /// authority (fixed lease holder with a key ensured); the session's
    /// relay signs with it. `None` falls back to an in-memory key.
    admission_signer_hex: Option<String>,
    /// Set only for a room joined from an invite: the session must win a
    /// signed grant from that room's owner before any media route opens.
    join_seat: Option<JoinSeat>,
}

impl RoomAcquisition {
    /// True while this acquisition holds the fixed room.
    pub fn is_fixed(&self) -> bool {
        self.lease.is_some()
    }

    /// Ephemeral acquisition for an additional share: no lease, never persisted.
    pub(crate) fn ephemeral(room: crate::session::Room) -> Self {
        Self {
            room,
            lease: None,
            admission_signer_hex: None,
            join_seat: None,
        }
    }

    /// Acquisition for transmitting into a room owned by someone else:
    /// no lease (the fixed pair is untouched), admission required.
    pub(crate) fn joining(
        room: crate::session::Room,
        owner_pubhex: String,
        identity_key_hex: String,
        link: String,
    ) -> Self {
        Self {
            room,
            lease: None,
            admission_signer_hex: None,
            join_seat: Some(JoinSeat {
                owner_pubhex,
                identity_key_hex,
                link,
            }),
        }
    }

    pub(crate) fn join_seat(&self) -> Option<&JoinSeat> {
        self.join_seat.as_ref()
    }

    pub(crate) fn admission_signer_hex(&self) -> Option<&str> {
        self.admission_signer_hex.as_deref()
    }

    pub(crate) fn set_admission_signer_hex(&mut self, hex: String) {
        self.admission_signer_hex = Some(hex);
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
            webcam: None,
            audio: AudioChoice::Auto,
            audio_before_off: None,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: crate::media::audio::default_call_apps(),
            preset: 2, // 1080p60
            quality_auto: true,
            open_with_windows: false,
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
            owner_signing_key: None,
            transmitter_signing_key: None,
            admission_authority_initialized: false,
        }
    }
}

pub(crate) fn path() -> Option<PathBuf> {
    Some(crate::platform::paths::config_dir().join("config.json"))
}

/// Side file holding the fixed room's outstanding admission grants. The
/// acting owner rewrites it BEFORE emitting any grant, so a restarted
/// owner can seed (and quarantine) every slot its previous epoch issued.
/// Only the lease holder ever writes it.
pub(crate) fn admission_log_path(config_path: &Path) -> PathBuf {
    config_path.with_extension("admission.json")
}

/// Local evidence that an admission authority was already initialized
/// for this profile: the persisted flag, or any config file that exists
/// but cannot be parsed (a prior profile left it there). A missing
/// config file is the only no-evidence case.
fn admission_authority_initialized_at(config_path: &Path) -> bool {
    match std::fs::read_to_string(config_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
        Ok(text) => serde_json::from_str::<AppConfig>(text.trim_start_matches('\u{feff}'))
            .map(|c| c.admission_authority_initialized)
            .unwrap_or(true),
    }
}

/// Persists the initialized evidence and confirms it durably: true
/// only when the marker is readable back from disk after the write.
/// A best-effort save is not enough — on first initialization the
/// caller has just established an empty snapshot, so opening the
/// authority on an unconfirmed marker would let a later snapshot
/// loss reopen every slot (the profile would still read not
/// initialized). Callers keep the authority closed (maximum block)
/// while this returns false and retry on the next seed, after the
/// write capability is restored.
fn mark_admission_authority_initialized_at(config_path: &Path) -> bool {
    if admission_authority_initialized_at(config_path) {
        return true;
    }
    let mut cfg = AppConfig::load_from(config_path);
    cfg.admission_authority_initialized = true;
    if cfg.save_to_result(config_path).is_err() {
        return false;
    }
    admission_authority_initialized_at(config_path)
}

/// Seeds for a new admission epoch at `config_path` plus an explicit
/// quarantine floor (0 = none beyond what the seeded grants imply).
///
/// A readable snapshot is authoritative: its records seed the slots.
/// Anything else cannot prove the room empty — grants are persisted
/// BEFORE emission, so a torn/corrupt snapshot, a read error, or a
/// snapshot missing AFTER this profile already initialized its
/// authority may hide grants still valid for up to `ttl_secs`, and the
/// next epoch quarantines until `now + ttl_secs + margin_secs`
/// (maximum validity plus clock margin) instead of reopening.
///
/// The one safe exception is first creation: no snapshot AND no local
/// evidence an authority ever initialized. There the empty snapshot
/// and the evidence flag are established BEFORE any publisher starts,
/// so a later absence is always detectable above. If that flag cannot
/// be confirmed durably, the epoch stays closed (`u64::MAX`) instead
/// of opening — see `mark_admission_authority_initialized_at`.
///
/// Production seeding goes through the room-bound
/// `admission_seed_for_room`; this unbound variant remains only for the
/// legacy regression tests that pin the original first-creation rules.
#[allow(dead_code)]
pub(crate) fn admission_seed_at(
    config_path: &Path,
    now: u64,
    ttl_secs: u64,
    margin_secs: u64,
) -> (Vec<crate::relay::AdmissionGrantRecord>, u64) {
    let max_blocked = now.saturating_add(ttl_secs).saturating_add(margin_secs);
    let log = admission_log_path(config_path);
    match std::fs::read_to_string(&log) {
        Ok(text) => match serde_json::from_str::<Vec<crate::relay::AdmissionGrantRecord>>(&text) {
            Ok(records) => {
                if !admission_authority_initialized_at(config_path)
                    && !mark_admission_authority_initialized_at(config_path)
                {
                    // Unconfirmed marker: never authorize this epoch;
                    // the next seed retries the marking.
                    return (records, u64::MAX);
                }
                (records, 0)
            }
            Err(_) => (Vec::new(), max_blocked),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if admission_authority_initialized_at(config_path) {
                (Vec::new(), max_blocked)
            } else {
                match save_admission_snapshot(&log, &[]) {
                    Ok(()) => {
                        if !mark_admission_authority_initialized_at(config_path) {
                            // The empty snapshot exists but the marker
                            // could not be confirmed durably: opening
                            // here would reopen every slot if the
                            // snapshot is later lost. Stay closed for
                            // the whole epoch; a later seed retries.
                            return (Vec::new(), u64::MAX);
                        }
                        (Vec::new(), 0)
                    }
                    Err(_) => (Vec::new(), max_blocked),
                }
            }
        }
        Err(_) => (Vec::new(), max_blocked),
    }
}

/// Outstanding grants from the snapshot at `path`; `None` when no usable
/// snapshot is there (never written, unreadable, corrupt). Both the
/// legacy bare-list format and the room-bound format are readable here;
/// binding-aware seeding uses `load_admission_snapshot_bound` instead.
#[allow(dead_code)]
pub(crate) fn load_admission_snapshot(
    path: &Path,
) -> Option<Vec<crate::relay::AdmissionGrantRecord>> {
    let text = std::fs::read_to_string(path).ok()?;
    if let Ok(records) = serde_json::from_str(&text) {
        return Some(records);
    }
    serde_json::from_str::<BoundAdmissionSnapshot>(&text)
        .ok()
        .map(|bound| bound.records)
}

/// Atomically replaces the snapshot at `path` (PID-scoped temp + rename).
/// Errors carry no snapshot contents: grants name identities of the room.
pub(crate) fn save_admission_snapshot(
    path: &Path,
    records: &[crate::relay::AdmissionGrantRecord],
) -> anyhow::Result<()> {
    let json = serde_json::to_string(records)
        .map_err(|_| anyhow::anyhow!("não foi possível preparar as concessões"))?;
    write_admission_snapshot_json(path, &json)
}

fn write_admission_snapshot_json(path: &Path, json: &str) -> anyhow::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| anyhow::anyhow!("não foi possível salvar as concessões: {e}"))?;
    }
    let tmp = path.with_extension(format!("admission.{}.tmp", std::process::id()));
    std::fs::write(&tmp, json)
        .map_err(|e| anyhow::anyhow!("não foi possível salvar as concessões: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!("não foi possível salvar as concessões: {e}");
    }
    Ok(())
}

/// Room-bound snapshot format: the grants are only ever seeded into the
/// exact room pair + owner anchor they were issued for. A rotated room
/// (new id/token/anchor binding) therefore starts from an empty snapshot
/// by construction — a rotation persisted in the config while the old
/// snapshot clear never ran (crash, failed write, a rotation path that
/// never cleared anything) can no longer lend the previous room's grants
/// to the new room. The binding is a SHA-256 over the room id, room
/// token and anchor public key, so neither secret travels in plain text
/// beyond the snapshot file's own grants.
#[derive(Serialize, Deserialize)]
struct BoundAdmissionSnapshot {
    v: u32,
    room_binding: String,
    anchor: String,
    records: Vec<crate::relay::AdmissionGrantRecord>,
}

/// Stable identity of one room pair under one owner anchor, for binding
/// a grant snapshot to that pair alone.
pub(crate) fn admission_binding(room: &crate::session::Room, anchor_pubhex: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(
        format!(
            "instscreen-admission-v1\u{0}{}\u{0}{}\u{0}{}",
            room.id, room.token, anchor_pubhex
        )
        .as_bytes(),
    );
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Atomically replaces the snapshot at `path` bound to `room`/`anchor`.
/// Errors carry no snapshot contents.
pub(crate) fn save_admission_snapshot_for(
    path: &Path,
    room: &crate::session::Room,
    anchor_pubhex: &str,
    records: &[crate::relay::AdmissionGrantRecord],
) -> anyhow::Result<()> {
    // Âncora ausente/inutilizável ou divergente NESTA sala jamais
    // sobrescreve o snapshot: sem identidade comprovada, persistir
    // apagaria a evidência (ou ligaria o binding a uma chave
    // errada) e reabriria as vagas. O chamador trata o erro como
    // persistência falhada (rollback, nada emitido) até a
    // identidade comprovada voltar; uma sala nova de verdade
    // (Foreign) continua gravável, que é a rotação válida.
    if anchor_pubhex.is_empty()
        || matches!(
            load_admission_snapshot_bound(path, room, anchor_pubhex),
            AdmissionSnapshotLoad::AnchorMismatch(_)
        )
    {
        anyhow::bail!("snapshot de admissão preservado: âncora não comprovada");
    }
    let bound = BoundAdmissionSnapshot {
        v: 1,
        room_binding: admission_binding(room, anchor_pubhex),
        anchor: anchor_pubhex.to_string(),
        records: records.to_vec(),
    };
    let json = serde_json::to_string(&bound)
        .map_err(|_| anyhow::anyhow!("não foi possível preparar as concessões"))?;
    write_admission_snapshot_json(path, &json)
}

/// Classification of the snapshot at `path` against one room/anchor.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AdmissionSnapshotLoad {
    /// Bound to this room/anchor: these records seed this room.
    Matching(Vec<crate::relay::AdmissionGrantRecord>),
    /// Legacy bare-list format (written before binding existed): room
    /// belonging cannot be proven, so seeding adopts them conservatively
    /// (slots stay blocked until their expiry) and migrates the file to
    /// the bound format for the current room.
    Legacy(Vec<crate::relay::AdmissionGrantRecord>),
    /// Bound to a different room/anchor (a rotated-away pair): its
    /// grants belong to that room alone and seed nothing here.
    Foreign,
    /// Bound to THIS room pair under a DIFFERENT owner anchor (key
    /// lost/regenerated, signer unusable at startup): the snapshot
    /// proves this room, but the current identity is unproven —
    /// never rotation evidence. The file is preserved untouched and
    /// the gate stays closed until the proven identity returns.
    AnchorMismatch(Vec<crate::relay::AdmissionGrantRecord>),
    /// No snapshot file there.
    Missing,
    /// Present but unreadable/corrupt/unrecognizable: proves nothing.
    Unusable,
}

pub(crate) fn load_admission_snapshot_bound(
    path: &Path,
    room: &crate::session::Room,
    anchor_pubhex: &str,
) -> AdmissionSnapshotLoad {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return AdmissionSnapshotLoad::Missing;
        }
        Err(_) => return AdmissionSnapshotLoad::Unusable,
    };
    if let Ok(records) = serde_json::from_str::<Vec<crate::relay::AdmissionGrantRecord>>(&text) {
        return AdmissionSnapshotLoad::Legacy(records);
    }
    match serde_json::from_str::<BoundAdmissionSnapshot>(&text) {
        Ok(bound)
            if bound.v == 1
                && bound.room_binding == admission_binding(room, anchor_pubhex)
                && bound.anchor == anchor_pubhex =>
        {
            AdmissionSnapshotLoad::Matching(bound.records)
        }
        Ok(bound)
            if bound.v == 1 && bound.room_binding == admission_binding(room, &bound.anchor) =>
        {
            // O binding casa com ESTA sala sob a âncora gravada no
            // arquivo, mas não com a âncora corrente: mesma sala,
            // identidade do dono não comprovada — não é rotação.
            AdmissionSnapshotLoad::AnchorMismatch(bound.records)
        }
        Ok(bound) if bound.v == 1 => AdmissionSnapshotLoad::Foreign,
        _ => AdmissionSnapshotLoad::Unusable,
    }
}

/// Seeds for a new admission epoch of one specific room/anchor at
/// `config_path`, bound by `load_admission_snapshot_bound` (see
/// `admission_seed_at` for the quarantine rules the variants share):
/// a matching snapshot seeds its records; a legacy bare snapshot is
/// adopted conservatively and rewritten bound to this room; a foreign
/// snapshot (previous room) seeds nothing and is replaced by this
/// room's empty bound snapshot before any publisher starts; a missing
/// snapshot after initialization, or an unusable one, quarantines for
/// the maximum validity; only a first-ever authority (no snapshot, no
/// initialized evidence) establishes the empty snapshot and opens —
/// and only once the initialized marker is confirmed durably. While
/// that confirmation fails the authority stays closed for the whole
/// epoch (`u64::MAX` block): the seeded records still occupy their
/// slots, nothing is authorized or persisted for emission, and the
/// next seed (after writability is restored) retries the marking.
#[allow(dead_code)] // production callers are the app/session authority builders; tests pin every variant
pub(crate) fn admission_seed_for_room(
    config_path: &Path,
    room: &crate::session::Room,
    anchor_pubhex: &str,
    now: u64,
    ttl_secs: u64,
    margin_secs: u64,
) -> (Vec<crate::relay::AdmissionGrantRecord>, u64) {
    let max_blocked = now.saturating_add(ttl_secs).saturating_add(margin_secs);
    let log = admission_log_path(config_path);
    // Âncora ausente/inutilizável na sala fixa nunca é evidência de
    // rotação: nada se lê como Foreign, nada se sobrescreve (nem o
    // marcador se toca) e o gate fica fechado a época inteira até a
    // identidade comprovada voltar a ser derivável do signer.
    if anchor_pubhex.is_empty() {
        return (Vec::new(), u64::MAX);
    }
    match load_admission_snapshot_bound(&log, room, anchor_pubhex) {
        AdmissionSnapshotLoad::AnchorMismatch(records) => {
            // Mesma sala sob outra âncora: as concessões seguem
            // ocupando as vagas e o arquivo fica intocado; a época
            // inteira fechada (`u64::MAX`) até a âncora comprovada
            // voltar — nunca semear vazio como "sala rotacionada".
            (records, u64::MAX)
        }
        AdmissionSnapshotLoad::Matching(records) => {
            if !admission_authority_initialized_at(config_path)
                && !mark_admission_authority_initialized_at(config_path)
            {
                return (records, u64::MAX);
            }
            (records, 0)
        }
        AdmissionSnapshotLoad::Legacy(records) => {
            let confirmed = admission_authority_initialized_at(config_path)
                || mark_admission_authority_initialized_at(config_path);
            // Migrate in place so the next start (or a rotation) reads a
            // bound format; a failed rewrite only re-adopts the same
            // legacy records conservatively next time, never drops them.
            let _ = save_admission_snapshot_for(&log, room, anchor_pubhex, &records);
            if !confirmed {
                return (records, u64::MAX);
            }
            (records, 0)
        }
        AdmissionSnapshotLoad::Foreign => {
            match save_admission_snapshot_for(&log, room, anchor_pubhex, &[]) {
                Ok(()) => {
                    if !admission_authority_initialized_at(config_path)
                        && !mark_admission_authority_initialized_at(config_path)
                    {
                        return (Vec::new(), u64::MAX);
                    }
                    (Vec::new(), 0)
                }
                Err(_) => (Vec::new(), max_blocked),
            }
        }
        AdmissionSnapshotLoad::Missing => {
            if admission_authority_initialized_at(config_path) {
                (Vec::new(), max_blocked)
            } else {
                match save_admission_snapshot_for(&log, room, anchor_pubhex, &[]) {
                    Ok(()) => {
                        if !mark_admission_authority_initialized_at(config_path) {
                            // Empty snapshot established but marker not
                            // durably confirmed: stays closed all epoch
                            // (a later snapshot loss must not reopen).
                            return (Vec::new(), u64::MAX);
                        }
                        (Vec::new(), 0)
                    }
                    Err(_) => (Vec::new(), max_blocked),
                }
            }
        }
        AdmissionSnapshotLoad::Unusable => (Vec::new(), max_blocked),
    }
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
                Some((c, false)) => c,
                Some((c, true)) => {
                    let Ok(_lock) = Self::acquire_write_lock(p) else {
                        return c;
                    };
                    match Self::read_disk_locked(p) {
                        Ok(Some((c, migrated))) => {
                            if migrated {
                                let _ = c.write_atomic_locked(p);
                            }
                            c
                        }
                        Ok(None) | Err(_) => c,
                    }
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

    /// Parses config JSON and applies the audio-app migration.
    #[allow(dead_code)]
    pub fn parse_config_str(raw: &str) -> Result<Self, serde_json::Error> {
        Self::parse_config_result(raw).map(|(c, _)| c)
    }

    /// Restores the default call-app exclusion list.
    #[allow(dead_code)]
    pub fn restore_default_excluded_apps(&mut self) {
        self.audio_app_mode = AudioAppMode::Exclude;
        self.audio_excluded_apps = crate::media::audio::default_call_apps();
    }

    /// Settings from JSON (a UTF-8 BOM, as old Notepad writes, is fine), values kept in range.
    /// Unknown legacy keys (e.g. the removed `viewer_url`) are ignored by serde.
    #[cfg(test)]
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Self::parse_with_migration(s).map(|(c, _)| c)
    }

    pub(crate) fn parse_with_migration(s: &str) -> Option<(Self, bool)> {
        Self::parse_config_result(s).ok()
    }

    fn parse_config_result(s: &str) -> Result<(Self, bool), serde_json::Error> {
        let raw = s.trim_start_matches('\u{feff}');
        let value: serde_json::Value = serde_json::from_str(raw)?;
        // A legacy file is one that has an explicit `audio` choice but none of the new
        // per-app fields; new files always serialize both fields (even when empty).
        let legacy_audio = value.get("audio").is_some()
            && value.get("audio_app_mode").is_none()
            && value.get("audio_excluded_apps").is_none();
        let mut c: AppConfig = serde_json::from_value(value)?;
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
        let mut migrated = false;
        if legacy_audio {
            match c.audio.clone() {
                AudioChoice::Auto => {
                    c.audio_app_mode = AudioAppMode::Exclude;
                    c.audio_excluded_apps = crate::media::audio::default_call_apps();
                }
                AudioChoice::System => {
                    c.audio_app_mode = AudioAppMode::Exclude;
                    c.audio_excluded_apps = Vec::new();
                }
                AudioChoice::App(a) => {
                    c.audio_app_mode = AudioAppMode::Include;
                    c.audio = AudioChoice::Apps(vec![a]);
                }
                AudioChoice::Apps(_) => c.audio_app_mode = AudioAppMode::Include,
                AudioChoice::Off => {}
            }
            migrated = true;
        }
        if let AudioChoice::App(a) = &c.audio {
            c.audio = AudioChoice::Apps(vec![a.clone()]);
        }
        if let Some(previous) = c.audio_before_off.clone() {
            c.audio_before_off = match previous {
                AudioChoice::Off => None,
                AudioChoice::App(a) => Some(AudioChoice::Apps(vec![a])),
                other => Some(other),
            };
        }
        // Admission keys are only ever written by the generators below:
        // anything else (mistyped, malformed, off-curve) is dropped like a
        // malformed room half, keeping the readable preferences around it.
        if c.owner_signing_key
            .as_deref()
            .is_some_and(|k| !crate::relay::valid_signing_key_hex(k))
        {
            c.owner_signing_key = None;
        }
        if c.transmitter_signing_key
            .as_deref()
            .is_some_and(|k| !crate::relay::valid_signing_key_hex(k))
        {
            c.transmitter_signing_key = None;
        }
        Ok((c, migrated))
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        self.save_to(&p);
    }

    pub(crate) fn save_to(&self, p: &std::path::Path) {
        let _ = self.save_to_result(p);
    }

    /// `save_to` with the failure propagated. Errors carry no config contents:
    /// the persisted room candidate is a secret and must never reach logs/errors.
    /// The whole read-modify-write runs under the short write lock, and the
    /// pair currently on disk wins: a plain save applies this instance's
    /// preferences but never resurrects a room pair an older load saw.
    pub(crate) fn save_to_result(&self, p: &std::path::Path) -> anyhow::Result<()> {
        let _lock = Self::acquire_write_lock(p)?;
        self.save_to_result_locked(p)
    }

    /// `save_to_result` for callers already holding the write lock. A valid
    /// file at `p` contributes its room field exactly as saved (even `None`:
    /// a plain save never resurrects a pair over a recorded absence); only a
    /// missing target (exporting to an explicitly empty path) keeps this
    /// instance's room. The admission evidence merges monotonically too:
    /// the initialized marker can only move false -> true (a stale copy
    /// loaded before the first authority seeding must never clear the
    /// evidence another instance persisted, or a later missing snapshot
    /// would reopen every slot), and a signing key this instance never
    /// loaded (`None`) never deletes the key currently persisted — an
    /// explicit `Some` is this instance's chosen value and still wins, so
    /// malformed values keep degrading to absent at parse as before.
    fn save_to_result_locked(&self, p: &std::path::Path) -> anyhow::Result<()> {
        let mut merged = self.clone();
        // Evidence is read before `read_disk_locked` possibly moves an
        // unreadable file aside: after the move the path looks simply
        // missing, but an unreadable existing profile is still evidence.
        if admission_authority_initialized_at(p) {
            merged.admission_authority_initialized = true;
        }
        if let Some((disk, _)) = Self::read_disk_locked(p)? {
            merged.room = disk.room;
            merged.admission_authority_initialized |= disk.admission_authority_initialized;
            if merged.owner_signing_key.is_none() {
                merged.owner_signing_key = disk.owner_signing_key;
            }
            if merged.transmitter_signing_key.is_none() {
                merged.transmitter_signing_key = disk.transmitter_signing_key;
            }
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
                admission_signer_hex: self.owner_signing_key.clone(),
                join_seat: None,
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
        let evidence = admission_authority_initialized_at(path);
        let (mut base, existing) = match Self::read_disk_locked(path)? {
            Some((disk, _)) => {
                let room = disk.room.clone();
                (disk, room)
            }
            None => (self.clone(), None),
        };
        base.admission_authority_initialized |= evidence;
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

    /// Ensures this profile's owner signing key exists (generating and
    /// persisting it under the write lock when absent or invalid) and
    /// returns its public key hex. The disk copy wins: a key another
    /// instance persisted is adopted, never overwritten by a stale load.
    pub(crate) fn ensure_owner_signing_key_at(&mut self, path: &Path) -> anyhow::Result<String> {
        let _lock = Self::acquire_write_lock(path)?;
        let evidence = admission_authority_initialized_at(path);
        let mut base = match Self::read_disk_locked(path)? {
            Some((disk, _)) => disk,
            None => self.clone(),
        };
        base.admission_authority_initialized |= evidence;
        if let Some(existing) = base
            .owner_signing_key
            .clone()
            .filter(|k| crate::relay::valid_signing_key_hex(k))
        {
            let pubhex = crate::relay::pubkey_hex_from_private_hex(&existing)
                .ok_or_else(|| anyhow::anyhow!("chave do dono inválida"))?;
            self.owner_signing_key = Some(existing);
            return Ok(pubhex);
        }
        let key = crate::relay::new_signing_key();
        let hex = crate::relay::signing_key_hex(&key);
        base.owner_signing_key = Some(hex.clone());
        base.write_atomic_locked(path)
            .map_err(|e| anyhow::anyhow!("não foi possível salvar a chave do dono: {e:#}"))?;
        self.owner_signing_key = Some(hex);
        Ok(crate::relay::pubkey_hex(&key))
    }

    /// Ensures this installation's transmitter identity key exists
    /// (generating and persisting it under the write lock when absent or
    /// invalid) and returns its private key hex for the session to sign
    /// admission requests with. Same disk-wins rule as the owner key.
    pub(crate) fn ensure_transmitter_signing_key_at(
        &mut self,
        path: &Path,
    ) -> anyhow::Result<String> {
        let _lock = Self::acquire_write_lock(path)?;
        let evidence = admission_authority_initialized_at(path);
        let mut base = match Self::read_disk_locked(path)? {
            Some((disk, _)) => disk,
            None => self.clone(),
        };
        base.admission_authority_initialized |= evidence;
        if let Some(existing) = base
            .transmitter_signing_key
            .clone()
            .filter(|k| crate::relay::valid_signing_key_hex(k))
        {
            self.transmitter_signing_key = Some(existing.clone());
            return Ok(existing);
        }
        let hex = crate::relay::signing_key_hex(&crate::relay::new_signing_key());
        base.transmitter_signing_key = Some(hex.clone());
        base.write_atomic_locked(path).map_err(|e| {
            anyhow::anyhow!("não foi possível salvar a chave de transmissor: {e:#}")
        })?;
        self.transmitter_signing_key = Some(hex.clone());
        Ok(hex)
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
        let evidence = admission_authority_initialized_at(path);
        let mut base = match Self::read_disk_locked(path)? {
            Some((disk, _)) => disk,
            None => fallback.clone(),
        };
        base.admission_authority_initialized |= evidence;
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
    fn settings_33_quality_and_windows_startup_roundtrip_with_old_defaults() {
        let old = AppConfig::parse(r#"{"preset":1}"#).unwrap();
        assert!(old.quality_auto);
        assert!(!old.open_with_windows);

        let c = AppConfig {
            quality_auto: false,
            preset: 0,
            open_with_windows: true,
            ..Default::default()
        };
        let dir = temp_config_dir("settings-33");
        let p = dir.join("config.json");
        c.save_to(&p);
        let loaded = AppConfig::load_from(&p);
        assert!(!loaded.quality_auto);
        assert_eq!(loaded.preset, 0);
        assert!(loaded.open_with_windows);
        let _ = std::fs::remove_dir_all(&dir);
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
    fn webcam_accompaniment_defaults_absent_and_roundtrips() {
        // Etapa 3, 2.1: configs written before the field existed load
        // without an accompanying webcam; a named one roundtrips.
        let legacy: AppConfig =
            serde_json::from_str("{\"source\":{\"Monitor\":0}}").unwrap_or_default();
        // (parse_with_migration is the real ingestion path; a bare
        // deserialize of partial JSON also fills serde defaults.)
        assert_eq!(legacy.webcam, None);
        let dir = temp_config_dir("webcam-roundtrip");
        let p = dir.join("config.json");
        let c = AppConfig {
            webcam: Some("FaceCam 4K".into()),
            ..Default::default()
        };
        c.save_to(&p);
        let back = AppConfig::load_from(&p);
        assert_eq!(back.webcam.as_deref(), Some("FaceCam 4K"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn room_pair_survives_load_save_cycle_in_temp_file() {
        // The indivisible room pair plus the settings around it must come
        // back together after load -> save -> inspect. The fixture pair is
        // drawn from the real generator: only generator-shaped pairs are
        // legitimate persisted rooms (see the malformed-room regressions
        // below), so a hand-typed short or hyphenated pair must not be used
        // here as if it were valid.
        let dir = temp_config_dir("room-fixture");
        let p = dir.join("config.json");
        let fixture = crate::session::Room::generate();
        std::fs::write(
            &p,
            serde_json::json!({
                "preset": 1,
                "cursor": false,
                "viewer_name": "sala-sintetica",
                "room": {"id": fixture.id.as_str(), "token": fixture.token.as_str()},
            })
            .to_string(),
        )
        .unwrap();

        let loaded = AppConfig::load_from(&p);
        assert_eq!(loaded.preset, 1);
        assert!(!loaded.cursor);
        assert_eq!(loaded.viewer_name, "sala-sintetica");
        let pair = serde_json::json!({"id": fixture.id.as_str(), "token": fixture.token.as_str()});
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

    // --- Persisted-room validation regressions (tests first) ---
    //
    // A persisted room is only ever written by Room::generate (10-char id,
    // 22-char token, generator alphabet). parse_with_migration must drop a
    // malformed pair whole (never one half), keep the readable preferences
    // around it, and leave acquisition to mint a fresh valid pair. Dropping
    // at parse is what stops the malformed pair from becoming an emitted
    // invite (RelayConfig::link) or signaling material (topics, keys, and
    // admission derived from its token) anywhere downstream. This is
    // host-side only: viewer::parse_link accepting legacy external links
    // (short room/token spellings) is an independent contract and must not
    // be tightened along with it.

    fn persisted_room_json(id: &str, token: &str) -> String {
        serde_json::json!({
            "preset": 1,
            "cursor": false,
            "viewer_name": "sala-sintetica",
            "max_viewers": 3,
            "room": {"id": id, "token": token},
        })
        .to_string()
    }

    fn assert_synthetic_prefs(cfg: &AppConfig) {
        assert_eq!(cfg.preset, 1);
        assert!(!cfg.cursor);
        assert_eq!(cfg.viewer_name, "sala-sintetica");
        assert_eq!(cfg.max_viewers, 3);
    }

    fn with_first(s: &str, c: char) -> String {
        // Generated ids/tokens are ASCII, so byte index 1 is a char boundary.
        format!("{c}{}", &s[1..])
    }

    #[test]
    fn malformed_persisted_room_is_dropped_but_readable_preferences_survive() {
        let valid = crate::session::Room::generate();
        assert_generated_room_shape(&valid);
        let cases: Vec<(&str, String, String)> = vec![
            // Empty halves: the pair is indivisible, so either half empty
            // (or both) invalidates the whole room.
            ("empty id", String::new(), valid.token.clone()),
            ("empty token", valid.id.clone(), String::new()),
            ("empty id and token", String::new(), String::new()),
            // Characters that break or ambiguify the canonical invite
            // (`instscreen://sala/<id>#t=<token>`): viewer::parse_link
            // rejects or truncates every one of these spellings.
            (
                "id with slash",
                with_first(&valid.id, '/'),
                valid.token.clone(),
            ),
            (
                "id with question mark",
                with_first(&valid.id, '?'),
                valid.token.clone(),
            ),
            (
                "id with hash",
                with_first(&valid.id, '#'),
                valid.token.clone(),
            ),
            (
                "id with whitespace",
                with_first(&valid.id, ' '),
                valid.token.clone(),
            ),
            (
                "id with control",
                with_first(&valid.id, '\n'),
                valid.token.clone(),
            ),
            (
                "token with hash",
                valid.id.clone(),
                with_first(&valid.token, '#'),
            ),
            (
                "token with ampersand",
                valid.id.clone(),
                with_first(&valid.token, '&'),
            ),
            (
                "token with whitespace",
                valid.id.clone(),
                with_first(&valid.token, ' '),
            ),
            (
                "token with control",
                valid.id.clone(),
                with_first(&valid.token, '\n'),
            ),
            // Outside the generator contract for a persisted format, even
            // when the spelling would still parse as an external link:
            // wrong lengths, and right-length strings using characters the
            // generator alphabet never emits (`0` and `-` here).
            ("short id", "abc".to_string(), valid.token.clone()),
            ("long id", format!("{}a", valid.id), valid.token.clone()),
            (
                "id outside generator alphabet",
                with_first(&valid.id, '0'),
                valid.token.clone(),
            ),
            (
                "id hyphen outside generator alphabet",
                with_first(&valid.id, '-'),
                valid.token.clone(),
            ),
            (
                "short token",
                valid.id.clone(),
                "token-sintetico".to_string(),
            ),
            ("long token", valid.id.clone(), format!("{}a", valid.token)),
            (
                "token char outside generator alphabet",
                valid.id.clone(),
                with_first(&valid.token, '0'),
            ),
            (
                "token hyphen outside generator alphabet",
                valid.id.clone(),
                with_first(&valid.token, '-'),
            ),
        ];
        for (label, id, token) in cases {
            let json = persisted_room_json(&id, &token);
            let (cfg, _migrated) =
                AppConfig::parse_with_migration(&json).expect("readable config must parse");
            assert_synthetic_prefs(&cfg);
            assert!(
                cfg.room.is_none(),
                "{label}: malformed persisted room must be dropped whole"
            );
            assert!(
                serde_json::to_value(&cfg).unwrap()["room"].is_null(),
                "{label}: dropped room must not be re-serialized as a pair"
            );
        }
    }

    #[test]
    fn malformed_persisted_room_never_becomes_invite_or_signaling_material() {
        let valid = crate::session::Room::generate();
        let cases: Vec<(&str, crate::session::Room)> = vec![
            (
                "empty token",
                crate::session::Room {
                    id: valid.id.clone(),
                    token: String::new(),
                },
            ),
            (
                "invite-incompatible id",
                crate::session::Room {
                    id: with_first(&valid.id, '/'),
                    token: valid.token.clone(),
                },
            ),
            (
                "token outside generator contract",
                crate::session::Room {
                    id: valid.id.clone(),
                    token: "token-sintetico".to_string(),
                },
            ),
            (
                "token char outside generator alphabet",
                crate::session::Room {
                    id: valid.id.clone(),
                    token: with_first(&valid.token, '0'),
                },
            ),
        ];
        for (label, malformed) in cases {
            let dir = temp_config_dir("malformed-room-share");
            let p = dir.join("config.json");
            std::fs::write(&p, persisted_room_json(&malformed.id, &malformed.token)).unwrap();

            let mut cfg = AppConfig::load_from(&p);
            assert_synthetic_prefs(&cfg);
            assert!(
                cfg.room.is_none(),
                "{label}: malformed pair must not survive load"
            );

            // Asking to share mints and persists a fresh generator pair
            // instead of reusing, emitting, or signaling with the bad one.
            let acquisition = cfg.acquire_room_for_share_at(&p).unwrap();
            assert!(acquisition.is_fixed(), "{label}: free lease must be taken");
            assert_generated_room_shape(&acquisition.room);
            assert!(
                acquisition.room != malformed,
                "{label}: share must not reuse the malformed pair"
            );
            assert_eq!(cfg.room, Some(acquisition.room.clone()));

            let link = crate::relay::RelayConfig::default().link(&acquisition.room);
            match crate::viewer::parse_link(&link) {
                Ok(crate::viewer::Link::Internet { room, token }) => {
                    assert_eq!(room, acquisition.room.id);
                    assert!(
                        crate::signal::token_eq(&token, &acquisition.room.token),
                        "{label}: emitted invite must carry the generated pair intact"
                    );
                }
                _ => panic!("{label}: emitted invite must parse as a canonical link"),
            }

            // Signaling admission is held by the generated token only: the
            // malformed token is not a credential for the new room.
            {
                let hub = crate::rtc::Hub::new(4000, 0, 5, std::sync::Arc::new(|| {}));
                let ask = |presented: &str| {
                    let body = serde_json::json!({
                        "sdp": "v=0",
                        "name": "Convidado",
                        "t": presented,
                    })
                    .to_string();
                    crate::signal::handle_offer(
                        &hub,
                        &acquisition.room.token,
                        &body,
                        crate::rtc::OfferRoute::Mqtt,
                    )
                };
                let (code, resp) = ask(&malformed.token);
                assert_eq!(code, 403, "{label}: malformed token must be denied: {resp}");
                let (code, resp) = ask(&acquisition.room.token);
                assert_eq!(
                    code, 409,
                    "{label}: generated token must pass admission: {resp}"
                );
            }
            let generated = acquisition.room.clone();
            drop(acquisition);

            assert_eq!(
                AppConfig::load_from(&p).room,
                Some(generated.clone()),
                "{label}: generated pair must be persisted"
            );
            let mut reloaded = AppConfig::load_from(&p);
            let again = reloaded.acquire_room_for_share_at(&p).unwrap();
            assert!(again.is_fixed(), "{label}: released lease must be retaken");
            assert_eq!(again.room, generated);
            drop(again);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn valid_persisted_room_is_preserved_across_loads_and_shares() {
        let valid = crate::session::Room::generate();
        assert_generated_room_shape(&valid);
        let dir = temp_config_dir("valid-room-preserved");
        let p = dir.join("config.json");
        std::fs::write(&p, persisted_room_json(&valid.id, &valid.token)).unwrap();

        let mut cfg = AppConfig::load_from(&p);
        assert_synthetic_prefs(&cfg);
        assert_eq!(cfg.room, Some(valid.clone()));

        let first = cfg.acquire_room_for_share_at(&p).unwrap();
        assert!(first.is_fixed());
        assert_eq!(first.room, valid);
        let first_link = crate::relay::RelayConfig::default().link(&first.room);
        drop(first);

        let mut reloaded = AppConfig::load_from(&p);
        assert_eq!(reloaded.room, Some(valid.clone()));
        let second = reloaded.acquire_room_for_share_at(&p).unwrap();
        assert!(second.is_fixed());
        assert_eq!(second.room, valid);
        assert_eq!(
            crate::relay::RelayConfig::default().link(&second.room),
            first_link,
            "valid persisted room must emit the same invite on every share"
        );
        drop(second);

        // A plain save from a loaded instance keeps the valid pair too.
        let mut saving = AppConfig::load_from(&p);
        saving.viewer_name = "preferencia-sintetica".into();
        saving.save_to(&p);
        let after_save = AppConfig::load_from(&p);
        assert_eq!(after_save.room, Some(valid.clone()));
        assert_eq!(after_save.viewer_name, "preferencia-sintetica");

        // Independent migration contract: tightening what the host persists
        // must not tighten what the viewer accepts from external senders.
        // Legacy spellings with short room/token still parse as Internet.
        for legacy in [
            "instscreen://#s=room1&t=tok",
            "https://instscreen.com.br/#s=room1&t=tok",
        ] {
            match crate::viewer::parse_link(legacy) {
                Ok(crate::viewer::Link::Internet { room, token }) => {
                    assert_eq!(room, "room1");
                    assert_eq!(token, "tok");
                }
                _ => panic!("legacy external viewer link must still parse: {legacy}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persisted_room_absent_or_structurally_malformed_is_none_with_preferences() {
        let valid = crate::session::Room::generate();
        let absent = serde_json::json!({
            "preset": 1,
            "cursor": false,
            "viewer_name": "sala-sintetica",
            "max_viewers": 3,
        });
        let mut null_room = absent.clone();
        null_room["room"] = serde_json::Value::Null;
        let mut string_room = absent.clone();
        string_room["room"] = serde_json::json!("sala-sintetica");
        let mut missing_token = absent.clone();
        missing_token["room"] = serde_json::json!({"id": valid.id.as_str()});
        let mut missing_id = absent.clone();
        missing_id["room"] = serde_json::json!({"token": valid.token.as_str()});
        let mut bad_id = absent.clone();
        bad_id["room"] = serde_json::json!({"id": 123, "token": valid.token.as_str()});
        let mut bad_token = absent.clone();
        bad_token["room"] = serde_json::json!({"id": valid.id.as_str(), "token": 123});
        let cases = [
            ("absent", absent),
            ("null", null_room),
            ("string", string_room),
            ("missing token", missing_token),
            ("missing id", missing_id),
            ("id wrong type", bad_id),
            ("token wrong type", bad_token),
        ];
        for (label, value) in cases {
            let (cfg, _migrated) = AppConfig::parse_with_migration(&value.to_string())
                .expect("readable config must parse");
            assert_synthetic_prefs(&cfg);
            assert!(
                cfg.room.is_none(),
                "{label}: absent or malformed room must be None"
            );
        }
    }

    #[test]
    fn owner_and_transmitter_signing_keys_persist_and_snapshot_roundtrips() {
        // Chaves de assinatura vivem só no config local (nunca no convite) e
        // são estáveis entre cargas; snapshot de concessões é ida-e-volta.
        let dir = temp_config_dir("signing-keys");
        let p = dir.join("config.json");
        let mut cfg = AppConfig::load_from(&p);
        let owner_pub = cfg.ensure_owner_signing_key_at(&p).expect("chave do dono");
        assert_eq!(
            cfg.ensure_owner_signing_key_at(&p).expect("chave estável"),
            owner_pub,
            "segunda garantia não troca a chave persistida"
        );
        let tx_pub = cfg
            .ensure_transmitter_signing_key_at(&p)
            .expect("chave de transmissor");
        assert_ne!(owner_pub, tx_pub);
        let reloaded = AppConfig::load_from(&p);
        assert_eq!(
            reloaded
                .owner_signing_key
                .as_deref()
                .and_then(crate::relay::signing_key_from_hex)
                .map(|k| crate::relay::pubkey_hex(&k)),
            Some(owner_pub.clone())
        );
        // Chave malformada no disco degrada para ausente, nunca para outra.
        let mut broken = AppConfig::load_from(&p);
        broken.owner_signing_key = Some("lixo".into());
        broken.save_to(&p);
        assert_eq!(AppConfig::load_from(&p).owner_signing_key, None);
        // Snapshot das concessões do epoch (persist-before-emit do dono).
        let record = crate::relay::AdmissionGrantRecord {
            grant: crate::relay::AdmissionGrant {
                identity: "identidade-sintetica".into(),
                attempt: "tentativa-sintetica".into(),
                authority: "dono-epoch-sintetico".into(),
                revision: 2,
                expires_at: 4_102_444_800,
            },
            sources: vec![crate::relay::TransmitterSource::Screen],
        };
        let log = crate::config::admission_log_path(&p);
        crate::config::save_admission_snapshot(&log, std::slice::from_ref(&record)).unwrap();
        assert_eq!(
            crate::config::load_admission_snapshot(&log),
            Some(vec![record])
        );
        assert!(
            crate::config::load_admission_snapshot(&dir.join("inexistente.json")).is_none(),
            "snapshot ausente carrega vazio"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn synthetic_grant_record() -> crate::relay::AdmissionGrantRecord {
        crate::relay::AdmissionGrantRecord {
            grant: crate::relay::AdmissionGrant {
                identity: "identidade-sintetica".into(),
                attempt: "tentativa-sintetica".into(),
                authority: "dono-epoch-sintetico".into(),
                revision: 2,
                expires_at: 4_102_444_800,
            },
            sources: vec![crate::relay::TransmitterSource::Screen],
        }
    }

    #[test]
    fn stale_pref_save_preserves_admission_marker_and_signing_keys() {
        // Primeira inicialização: a instância velha carregou chaves
        // `None` e o marcador desligado antes de outra instância
        // garantir as chaves e semear a primeira autoridade. Salvar só
        // preferências a partir dela não pode apagar nem as chaves
        // atuais persistidas nem a evidência de inicialização — sem a
        // evidência, um snapshot perdido reabriria todas as vagas.
        let dir = temp_config_dir("stale-admission-merge");
        let p = dir.join("config.json");
        let mut stale = AppConfig::load_from(&p);
        assert!(stale.owner_signing_key.is_none());
        assert!(stale.transmitter_signing_key.is_none());
        assert!(!stale.admission_authority_initialized);

        let mut fresh = AppConfig::load_from(&p);
        fresh
            .ensure_owner_signing_key_at(&p)
            .expect("chave do dono");
        fresh
            .ensure_transmitter_signing_key_at(&p)
            .expect("chave do transmissor");
        let log = crate::config::admission_log_path(&p);
        let (seeded, blocked) = crate::config::admission_seed_at(&p, 1_000_000, 90, 120);
        assert!(seeded.is_empty() && blocked == 0, "primeira criação abre");
        assert!(AppConfig::load_from(&p).admission_authority_initialized);

        stale.viewer_name = "preferencia-sintetica".into();
        stale.preset = 1;
        stale.save_to(&p);

        let on_disk = AppConfig::load_from(&p);
        assert!(
            on_disk.admission_authority_initialized,
            "marcador monotônico sobrevive ao save velho"
        );
        assert_eq!(
            on_disk.owner_signing_key, fresh.owner_signing_key,
            "chave do dono atual preservada"
        );
        assert_eq!(
            on_disk.transmitter_signing_key, fresh.transmitter_signing_key,
            "chave do transmissor atual preservada"
        );
        assert_eq!(on_disk.viewer_name, "preferencia-sintetica");
        assert_eq!(on_disk.preset, 1);

        // E a evidência preservada é exatamente a que faz a perda do
        // snapshot quarentenar no máximo em vez de reabrir a sala.
        std::fs::remove_file(&log).unwrap();
        let (seeded, blocked) = crate::config::admission_seed_at(&p, 2_000_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(blocked, 2_000_000 + 90 + 120, "perda quarentena no máximo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bound_snapshot_does_not_lend_grants_across_interrupted_rotation() {
        // Rotação fora do OwnerPresence (suporte da sessão) ou
        // interrompida entre persistir a sala nova e limpar o
        // snapshot: a sala nova semeia do snapshot VINCULADO a ela —
        // vazio, sem quarentena herdada — nunca das concessões da
        // sala anterior.
        let dir = temp_config_dir("bound-snapshot-rotation");
        let p = dir.join("config.json");
        let anchor = "ancora-sintetica-do-dono";
        let record = synthetic_grant_record();
        let mut cfg = AppConfig::load_from(&p);
        let mut holder = cfg.acquire_room_for_share_at(&p).unwrap();
        assert!(holder.is_fixed());
        let room_a = holder.room.clone();
        let log = crate::config::admission_log_path(&p);
        crate::config::save_admission_snapshot_for(
            &log,
            &room_a,
            anchor,
            std::slice::from_ref(&record),
        )
        .unwrap();
        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room_a, anchor, 1_000, 90, 120);
        assert_eq!(seeded, vec![record.clone()]);
        assert_eq!(blocked, 0);

        // Rotação confirmada sob a lease persiste a sala nova; o
        // snapshot continua o da sala antiga (limpeza interrompida).
        holder.rotate_at(&mut cfg, &p).unwrap();
        let room_b = holder.room.clone();
        assert_ne!(room_b, room_a);
        drop(holder);

        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room_b, anchor, 2_000, 90, 120);
        assert!(
            seeded.is_empty(),
            "concessões da sala anterior não são emprestadas"
        );
        assert_eq!(blocked, 0, "sala nova não herda quarentena da anterior");
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room_b, anchor),
            crate::config::AdmissionSnapshotLoad::Matching(Vec::new()),
            "snapshot vazio vinculado estabelecido para a sala nova"
        );
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room_a, anchor),
            crate::config::AdmissionSnapshotLoad::Foreign,
        );

        // O persist da sala nova grava no formato vinculado: reler
        // pela sala antiga continua Foreign, pela nova é Matching.
        crate::config::save_admission_snapshot_for(
            &log,
            &room_b,
            anchor,
            std::slice::from_ref(&record),
        )
        .unwrap();
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room_b, anchor),
            crate::config::AdmissionSnapshotLoad::Matching(vec![record])
        );
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room_a, anchor),
            crate::config::AdmissionSnapshotLoad::Foreign,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_snapshot_adopted_conservatively_and_migrated_to_bound_format() {
        // Migração conservadora: snapshot legado (lista nua, sem
        // vínculo) não pode ser provado de outra sala, então suas
        // concessões são adotadas (e o piso de quarentena vem da
        // expiração delas no árbitro) e o arquivo é reescrito no
        // formato vinculado à sala atual. Depois disso, uma rotação
        // não herda nada.
        let dir = temp_config_dir("legacy-snapshot-migration");
        let p = dir.join("config.json");
        let room = crate::session::Room::generate();
        let anchor = "ancora-sintetica-do-dono";
        let record = synthetic_grant_record();
        let log = crate::config::admission_log_path(&p);
        crate::config::save_admission_snapshot(&log, std::slice::from_ref(&record)).unwrap();

        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room, anchor, 1_000, 90, 120);
        assert_eq!(
            seeded,
            vec![record.clone()],
            "legado adotado, nunca descartado"
        );
        assert_eq!(blocked, 0);
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room, anchor),
            crate::config::AdmissionSnapshotLoad::Matching(vec![record.clone()]),
            "arquivo migrado para o formato vinculado"
        );
        assert_eq!(
            crate::config::load_admission_snapshot(&log),
            Some(vec![record]),
            "leitura legada continua enxergando as concessões"
        );

        let rotated = crate::session::Room::generate();
        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &rotated, anchor, 2_000, 90, 120);
        assert!(
            seeded.is_empty() && blocked == 0,
            "rotação não herda o legado"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admission_seed_first_creation_marks_evidence_then_missing_or_corrupt_quarantines_max() {
        // Primeira criação (sem config nem snapshot): abre já, mas deixa
        // o snapshot vazio e a evidência de inicialização no disco. A
        // partir daí snapshot ausente/corrompido não prova sala vazia:
        // quarentena de validade máxima (ttl + margem).
        let dir = temp_config_dir("admission-seed");
        let p = dir.join("config.json");
        let log = crate::config::admission_log_path(&p);
        let (seeded, blocked) = crate::config::admission_seed_at(&p, 1_000_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(blocked, 0, "primeira criação abre sem quarentena");
        assert_eq!(
            crate::config::load_admission_snapshot(&log),
            Some(Vec::new()),
            "snapshot vazio estabelecido antes de qualquer emissão"
        );
        assert!(
            AppConfig::load_from(&p).admission_authority_initialized,
            "evidência local de inicialização persistida"
        );
        // Snapshot some depois da inicialização: quarentena máxima.
        std::fs::remove_file(&log).unwrap();
        let (seeded, blocked) = crate::config::admission_seed_at(&p, 2_000_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(blocked, 2_000_000 + 90 + 120, "ausência pós-reabertura");
        // Snapshot corrompido: a mesma quarentena máxima, nunca sala vazia.
        std::fs::write(&log, "{quebrado").unwrap();
        let (seeded, blocked) = crate::config::admission_seed_at(&p, 3_000_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(
            blocked,
            3_000_000 + 90 + 120,
            "corrupção não prova ausência"
        );
        // Snapshot legível volta a ser a autoridade das vagas semeadas.
        let record = crate::relay::AdmissionGrantRecord {
            grant: crate::relay::AdmissionGrant {
                identity: "identidade-sintetica".into(),
                attempt: "tentativa-sintetica".into(),
                authority: "dono-epoch-sintetico".into(),
                revision: 2,
                expires_at: 4_102_444_800,
            },
            sources: vec![crate::relay::TransmitterSource::Screen],
        };
        crate::config::save_admission_snapshot(&log, std::slice::from_ref(&record)).unwrap();
        let (seeded, blocked) = crate::config::admission_seed_at(&p, 4_000_000, 90, 120);
        assert_eq!(seeded, vec![record]);
        assert_eq!(blocked, 0, "a quarentena vem das concessões semeadas");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admission_marker_write_failure_keeps_authority_closed_until_restored() {
        // Falha controlada do marcador, sem segredos reais: um
        // diretório ocupa o caminho da trava de escrita da config,
        // então todo save da config falha — mas o snapshot (arquivo
        // vizinho) continua gravável. Na primeira inicialização o
        // snapshot vazio é estabelecido e o marcador NÃO pode ser
        // confirmado: a autoridade fica fechada a época inteira
        // (`u64::MAX`), nunca abre com evidência falsa. Se o snapshot
        // se perder nesse estado, continua fechada. Restaurada a
        // escrita, a próxima semeadura repete a marcação, confirma
        // duravelmente e só então abre — e a partir daí a perda do
        // snapshot quarentena no máximo, como manda a 1.1.
        let dir = temp_config_dir("admission-marker-failure");
        let p = dir.join("config.json");
        let room = crate::session::Room::generate();
        let anchor = "ancora-sintetica-do-dono";
        let log = crate::config::admission_log_path(&p);
        let lock_dir = AppConfig::write_lock_path(&p);
        std::fs::create_dir_all(&lock_dir).unwrap();

        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room, anchor, 1_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(
            blocked,
            u64::MAX,
            "marcador não confirmado: autoridade fechada, nunca abre"
        );
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room, anchor),
            crate::config::AdmissionSnapshotLoad::Matching(Vec::new()),
            "snapshot vazio foi estabelecido, mas sem evidência durável"
        );
        assert!(
            !crate::config::admission_authority_initialized_at(&p),
            "perfil continua sem evidência enquanto a escrita falha"
        );

        // O snapshot se perde com a escrita ainda falhando: recria o
        // vazio, tenta de novo e continua fechado — nunca reabre.
        std::fs::remove_file(&log).unwrap();
        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room, anchor, 2_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(blocked, u64::MAX, "perda sob falha continua fechada");
        assert!(!crate::config::admission_authority_initialized_at(&p));

        // Restauração: repetida a marcação, ela confirma durável e a
        // autoridade abre sobre o snapshot vazio já estabelecido.
        std::fs::remove_dir_all(&lock_dir).unwrap();
        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room, anchor, 3_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(blocked, 0, "marcador confirmado: abre uma única vez");
        assert!(
            AppConfig::load_from(&p).admission_authority_initialized,
            "evidência relida do disco após a gravação"
        );

        // E agora a perda do snapshot quarentena no máximo (1.1).
        std::fs::remove_file(&log).unwrap();
        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room, anchor, 4_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(
            blocked,
            4_000 + 90 + 120,
            "perda pós-confirmação quarentena"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_anchor_never_counts_as_rotation_and_preserves_snapshot() {
        // Achado R2 (3): chave do dono ausente/inutilizável deriva
        // âncora vazia na sala fixa. Isso jamais é evidência de
        // rotação: o snapshot vinculado continua intacto no disco
        // (nem Foreign substituído, nem persist com âncora vazia) e
        // o gate fica fechado até a identidade comprovada voltar.
        let dir = temp_config_dir("anchor-missing");
        let p = dir.join("config.json");
        let room = crate::session::Room::generate();
        let anchor = "ancora-sintetica-do-dono";
        let record = synthetic_grant_record();
        let log = crate::config::admission_log_path(&p);
        crate::config::save_admission_snapshot_for(
            &log,
            &room,
            anchor,
            std::slice::from_ref(&record),
        )
        .unwrap();
        let before = std::fs::read(&log).unwrap();

        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room, "", 1_000, 90, 120);
        assert!(seeded.is_empty());
        assert_eq!(blocked, u64::MAX, "sem âncora comprovada o gate não abre");
        assert_eq!(
            std::fs::read(&log).unwrap(),
            before,
            "snapshot preservado byte a byte, nunca substituído como rotação"
        );
        assert!(
            crate::config::save_admission_snapshot_for(&log, &room, "", &[]).is_err(),
            "persist com âncora vazia é recusado (rollback no dono)"
        );
        assert_eq!(std::fs::read(&log).unwrap(), before);
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room, anchor),
            crate::config::AdmissionSnapshotLoad::Matching(vec![record.clone()]),
            "identidade original continua comprovável no snapshot"
        );
        // Restabelecida a âncora, a semeadura volta ao caminho normal.
        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room, anchor, 2_000, 90, 120);
        assert_eq!(seeded, vec![record]);
        assert_eq!(blocked, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_room_different_anchor_is_not_rotation_but_real_room_change_is() {
        // Achado R2 (3), contraste: mesma sala sob OUTRA âncora
        // (chave perdida/regenerada) não é rotação — preserva o
        // snapshot e fecha o gate. Já uma sala nova de verdade sob
        // a MESMA âncora comprovada continua Foreign: a rotação
        // válida estabelece o snapshot vazio da sala nova.
        let dir = temp_config_dir("anchor-mismatch");
        let p = dir.join("config.json");
        let room_a = crate::session::Room::generate();
        let anchor_old = "ancora-sintetica-do-dono";
        let anchor_new = "outra-ancora-sintetica-do-dono";
        let record = synthetic_grant_record();
        let log = crate::config::admission_log_path(&p);
        crate::config::save_admission_snapshot_for(
            &log,
            &room_a,
            anchor_old,
            std::slice::from_ref(&record),
        )
        .unwrap();
        let before = std::fs::read(&log).unwrap();
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room_a, anchor_new),
            crate::config::AdmissionSnapshotLoad::AnchorMismatch(vec![record.clone()]),
            "binding prova ESTA sala sob a âncora antiga"
        );
        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room_a, anchor_new, 1_000, 90, 120);
        assert_eq!(seeded, vec![record.clone()], "vagas seguem ocupadas");
        assert_eq!(blocked, u64::MAX, "gate fechado até a identidade voltar");
        assert_eq!(std::fs::read(&log).unwrap(), before, "snapshot intocado");
        assert!(
            crate::config::save_admission_snapshot_for(&log, &room_a, anchor_new, &[]).is_err(),
            "persist sob âncora divergente na mesma sala é recusado"
        );
        assert_eq!(std::fs::read(&log).unwrap(), before);
        // Diferença real de sala, mesma âncora: rotação válida.
        let room_b = crate::session::Room::generate();
        let (seeded, blocked) =
            crate::config::admission_seed_for_room(&p, &room_b, anchor_old, 2_000, 90, 120);
        assert!(
            seeded.is_empty() && blocked == 0,
            "rotação válida não herda nada"
        );
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &room_b, anchor_old),
            crate::config::AdmissionSnapshotLoad::Matching(Vec::new()),
            "snapshot vazio vinculado estabelecido para a sala nova"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_auto_audio_migrates_to_exclude_with_default_call_apps() {
        let cfg = AppConfig::parse_config_str(r#"{"audio":"Auto"}"#).unwrap();
        let defaults = crate::media::audio::default_call_apps();
        assert!(
            !defaults.is_empty(),
            "a lista padrão de apps de chamada não pode ser vazia"
        );
        assert_eq!(cfg.audio_app_mode, AudioAppMode::Exclude);
        assert_eq!(cfg.audio_excluded_apps, defaults);
        assert_ne!(cfg.audio, AudioChoice::Off, "áudio permanece ativo");
    }

    #[test]
    fn legacy_app_audio_migrates_to_include_with_single_app() {
        let cfg = AppConfig::parse_config_str(r#"{"audio":{"App":"game.exe"}}"#).unwrap();
        assert_eq!(cfg.audio_app_mode, AudioAppMode::Include);
        assert_eq!(cfg.audio, AudioChoice::Apps(vec!["game.exe".to_string()]));
    }

    #[test]
    fn legacy_system_audio_migrates_to_exclude_with_empty_list() {
        let cfg = AppConfig::parse_config_str(r#"{"audio":"System"}"#).unwrap();
        assert_eq!(cfg.audio_app_mode, AudioAppMode::Exclude);
        assert!(cfg.audio_excluded_apps.is_empty());
        assert_eq!(cfg.audio, AudioChoice::System);
        assert_ne!(cfg.audio, AudioChoice::Off, "áudio permanece ativo");
    }

    #[test]
    fn legacy_apps_audio_migrates_to_include_preserving_list() {
        let cfg = AppConfig::parse_config_str(r#"{"audio":{"Apps":["game.exe","spotify.exe"]}}"#)
            .unwrap();
        assert_eq!(cfg.audio_app_mode, AudioAppMode::Include);
        assert_eq!(
            cfg.audio,
            AudioChoice::Apps(vec!["game.exe".to_string(), "spotify.exe".to_string()])
        );
    }

    #[test]
    fn legacy_off_audio_preserves_configured_mode_and_excluded_apps() {
        let cfg = AppConfig::parse_config_str(
            r#"{"audio":"Off","audio_app_mode":"Include","audio_excluded_apps":["custom.exe","other.exe"]}"#,
        )
        .unwrap();
        assert_eq!(cfg.audio, AudioChoice::Off);
        assert_eq!(cfg.audio_app_mode, AudioAppMode::Include);
        assert_eq!(
            cfg.audio_excluded_apps,
            vec!["custom.exe".to_string(), "other.exe".to_string()]
        );
    }

    #[test]
    fn explicit_empty_excluded_list_is_not_refilled_on_reload() {
        let dir = temp_config_dir("audio-apps-idempotent");
        let p = dir.join("config.json");
        let cfg = AppConfig {
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: Vec::new(),
            preset: 1,
            viewer_name: "sala-nova".into(),
            ..Default::default()
        };
        cfg.save_to(&p);
        let raw = std::fs::read_to_string(&p).unwrap();
        let loaded = AppConfig::parse_config_str(&raw).unwrap();
        assert_eq!(loaded.audio_app_mode, AudioAppMode::Exclude);
        assert!(
            loaded.audio_excluded_apps.is_empty(),
            "lista vazia explícita não pode voltar ao padrão"
        );
        assert_eq!(loaded.preset, 1);
        assert_eq!(loaded.viewer_name, "sala-nova");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_default_excluded_apps_restores_call_apps_after_customization_or_clear() {
        let defaults = crate::media::audio::default_call_apps();
        assert!(
            !defaults.is_empty(),
            "a lista padrão de apps de chamada não pode ser vazia"
        );
        let mut cfg = AppConfig {
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["custom.exe".to_string()],
            ..Default::default()
        };
        cfg.restore_default_excluded_apps();
        assert_eq!(cfg.audio_app_mode, AudioAppMode::Exclude);
        assert_eq!(cfg.audio_excluded_apps, defaults);

        cfg.audio_excluded_apps.clear();
        cfg.restore_default_excluded_apps();
        assert_eq!(
            cfg.audio_excluded_apps, defaults,
            "restaurar depois de limpar volta à lista padrão"
        );
    }
}
