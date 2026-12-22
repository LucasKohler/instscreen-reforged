//! Desktop UI (egui) + tray icon + global hotkeys.
//!
//! Three top-level tabs in the top bar: "Transmitir" (ready / live), "Assistir" (native viewer),
//! and "Configurações" (name, audio output, stream, shortcuts & network). Closing the window
//! hides it to the tray (D10, D11).

#[cfg(target_os = "linux")]
mod linux_ipc;
mod settings;
mod share;
mod theme;
mod watch;
pub(crate) mod widgets;

use anyhow::Result;
use eframe::egui::{self, Color32, Margin, RichText, Sense, Stroke, vec2};
#[cfg(windows)]
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
#[cfg(windows)]
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::audio::{self, AudioMode};
use crate::capture::{self, Source};
use crate::config::{AppConfig, AudioAppMode, AudioChoice, RoomAcquisition, SourceChoice};
use crate::gpu::Gpu;
use crate::pipeline::Preset;
use crate::relay::{
    AdmissionDecision, AdmissionGrantRecord, Handler, OwnerAdmissionConfig, PresenceKind, Relay,
    RelayConfig,
};
use crate::session::{Room, Session, SessionConfig};
use crate::video::VideoView;
use crate::viewer::{Phase, Watch};

pub use theme::window_icon;
use theme::*;
use watch::WatchLayout;
use widgets::*;

pub const TITLE: &str = "instScreen";

enum Cmd {
    Toggle,
    SmartShare,
    Show,
    Quit,
    /// Link delivered by local activation: Linux `ctl watch` or Windows named-pipe IPC.
    Watch(String),
}

/// Concrete screen selected by the router. Derived from the navigation
/// intent plus the live session, selection, presence and watch state; it is
/// never a second copy of media state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tela {
    Inicio,
    Escolher,
    Transmitindo,
    Aguardando,
    Conectando,
    Assistindo,
    Erro,
    Config,
}

/// Top-level navigation intent. The share/watch sub-screens are derived from
/// this intent and the state already owned by sessions, selection, presence
/// and `Watch` (Phase + delivered frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Intencao {
    Inicio,
    Escolher,
    Assistir,
    Config,
}

/// Assistir data needed by the router, captured from the existing watch
/// state so no media state is duplicated here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct EstadoAssistir {
    pub origens: usize,
    pub ao_vivo: bool,
    pub encerrado: bool,
    pub quadro_entregue: bool,
    pub espera_dono: bool,
}

/// Pure route derivation, shared by the real dispatch and the router tests.
pub(super) fn derivar_tela(
    intencao: Intencao,
    tem_sessao: bool,
    escolhendo: bool,
    assistir: EstadoAssistir,
) -> Tela {
    match intencao {
        Intencao::Config => Tela::Config,
        Intencao::Escolher => Tela::Escolher,
        Intencao::Inicio => {
            if escolhendo {
                Tela::Escolher
            } else if tem_sessao {
                Tela::Transmitindo
            } else {
                Tela::Inicio
            }
        }
        Intencao::Assistir => {
            // The multi-origin player owns the whole area once 2+ origins
            // are open, even if the focused one is still connecting/ended.
            if assistir.origens >= 2 {
                return Tela::Assistindo;
            }
            if assistir.origens == 0 {
                return Tela::Aguardando;
            }
            if assistir.ao_vivo {
                Tela::Assistindo
            } else if assistir.encerrado {
                Tela::Erro
            } else if assistir.quadro_entregue {
                // Reconnecting over the last delivered picture keeps the
                // player up instead of going back to connecting/waiting.
                Tela::Assistindo
            } else if assistir.espera_dono {
                Tela::Aguardando
            } else {
                Tela::Conectando
            }
        }
    }
}

/// How a new session gets its room. `Resolve` carries no snapshot: possession
/// of the fixed room is acquired in `start_source_now`, when the share really
/// starts, so a Linux portal answer that arrives after the live sessions
/// changed still reuses the fixed pair when it is free. `Exact` carries the
/// acquisition chosen up front by a confirmed rotation — possession itself,
/// moved (never cloned) so it survives teardown and the portal wait until
/// the next session starts — to be used as-is after the portal too.
pub(super) enum RoomIntent {
    Resolve,
    /// Confirmed "Novo link" of the GUI owner: restart on the owner's freshly
    /// rotated fixed pair. Never consumes a join invite draft or a link
    /// captured at click time.
    Rotate,
    Exact(RoomAcquisition),
}

impl RoomIntent {
    /// Whether this start may turn the draft/captured join invite into a
    /// joiner acquisition. Only a normal `Resolve` start does; TROCAR TELA is
    /// handled separately by the caller and rotations/exact acquisitions never
    /// consume invites.
    fn consome_convite(&self) -> bool {
        matches!(self, RoomIntent::Resolve)
    }

    /// Whether the start resolves into this GUI owner's fixed pair.
    fn decide_sala_fixa(&self) -> bool {
        matches!(self, RoomIntent::Resolve | RoomIntent::Rotate)
    }
}

/// True while a live share holds the persisted fixed pair. A live share on an
/// ephemeral pair does not occupy the fixed room: the next `Resolve` start
/// may reuse it (or first-persist it). Production possession is the lease in
/// each session's acquisition; this snapshot comparison remains only as the
/// seam the tests pin down.
#[cfg(test)]
fn fixed_room_in_use<'a>(fixed: Option<&Room>, mut rooms: impl Iterator<Item = &'a Room>) -> bool {
    fixed.is_some_and(|fixed| rooms.any(|room| room == fixed))
}

/// Resolves the configured audio choice into the capture mode. `Off` always wins; `Auto` and
/// `System` mean the exclusion rule (so the current UI's "Sistema" choice never captures an
/// unsupported mode), while an explicit app list is `Include` and fails when empty. Our own PID
/// is always filtered out of `Include`.
fn resolve_audio_from(cfg: &AppConfig) -> Result<AudioMode, String> {
    resolve_audio_with(cfg, app_audio)
}

fn resolve_audio_with(
    cfg: &AppConfig,
    resolve_app: impl FnMut(&str) -> Result<(u32, String), String>,
) -> Result<AudioMode, String> {
    resolve_audio_choice(&cfg.audio, &cfg.audio_excluded_apps, resolve_app)
}

fn resolve_audio_override(choice: &AudioChoice, excluded: &[String]) -> Result<AudioMode, String> {
    resolve_audio_choice(choice, excluded, app_audio)
}

fn resolve_audio_choice(
    audio: &AudioChoice,
    excluded: &[String],
    mut resolve_app: impl FnMut(&str) -> Result<(u32, String), String>,
) -> Result<AudioMode, String> {
    let exes: Vec<&str> = match audio {
        AudioChoice::Off => return Ok(AudioMode::Off),
        AudioChoice::Auto | AudioChoice::System => {
            return Ok(AudioMode::ExcludeApps(excluded.to_vec()));
        }
        AudioChoice::App(exe) => vec![exe.as_str()],
        AudioChoice::Apps(exes) if exes.is_empty() => {
            return Err("Escolha pelo menos um app para o áudio.".into());
        }
        AudioChoice::Apps(exes) => exes.iter().map(String::as_str).collect(),
    };
    let own = std::process::id();
    let mut apps = Vec::new();
    let mut first_err = None;
    for exe in exes {
        match resolve_app(exe) {
            Ok((pid, name)) => {
                if pid != own {
                    apps.push((pid, name));
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if apps.is_empty() {
        return Err(first_err.unwrap_or_else(|| "Escolha pelo menos um app para o áudio.".into()));
    }
    Ok(AudioMode::Apps(apps))
}

struct StartAudioPlan {
    mode: AudioMode,
    session_override: Option<AudioChoice>,
}

fn audio_choice_is_silent(choice: &AudioChoice) -> bool {
    matches!(choice, AudioChoice::Off)
        || matches!(choice, AudioChoice::Apps(list) if list.is_empty())
}

fn plan_start_audio(
    cfg: &AppConfig,
    has_screen: bool,
    audio_override: Option<&AudioChoice>,
    resolve_app: impl FnMut(&str) -> Result<(u32, String), String>,
) -> Result<StartAudioPlan, String> {
    if !has_screen {
        return Ok(StartAudioPlan {
            mode: AudioMode::Off,
            session_override: None,
        });
    }
    let legacy_silent = audio_choice_is_silent(&cfg.audio);
    if let Some(choice) = audio_override {
        let smart = resolve_audio_choice(choice, &cfg.audio_excluded_apps, resolve_app)?;
        let mode = if legacy_silent {
            AudioMode::Off
        } else {
            smart.clone()
        };
        return Ok(StartAudioPlan {
            mode,
            session_override: Some(choice.clone()),
        });
    }
    if legacy_silent {
        return Ok(StartAudioPlan {
            mode: AudioMode::Off,
            session_override: None,
        });
    }
    resolve_audio_choice(&cfg.audio, &cfg.audio_excluded_apps, resolve_app).map(|mode| {
        StartAudioPlan {
            mode,
            session_override: None,
        }
    })
}

struct AudioRuleSnapshot {
    audio: AudioChoice,
    audio_before_off: Option<AudioChoice>,
    audio_app_mode: AudioAppMode,
    audio_excluded_apps: Vec<String>,
    audio_included_apps: Vec<String>,
}

impl AudioRuleSnapshot {
    fn capture(cfg: &AppConfig, included: &[String]) -> Self {
        Self {
            audio: cfg.audio.clone(),
            audio_before_off: cfg.audio_before_off.clone(),
            audio_app_mode: cfg.audio_app_mode,
            audio_excluded_apps: cfg.audio_excluded_apps.clone(),
            audio_included_apps: included.to_vec(),
        }
    }

    fn restore(self, cfg: &mut AppConfig, included: &mut Vec<String>) {
        cfg.audio = self.audio;
        cfg.audio_before_off = self.audio_before_off;
        cfg.audio_app_mode = self.audio_app_mode;
        cfg.audio_excluded_apps = self.audio_excluded_apps;
        *included = self.audio_included_apps;
    }
}

fn legacy_audio_warning_state(seen: &mut bool, active_legacy: bool) -> bool {
    *seen |= active_legacy;
    *seen
}

/// Maps a session's effective capture mode back to the HUD audio choice, so
/// hot reconfigurations are reflected without restarting the session.
pub(super) fn audio_choice_from_mode(mode: &AudioMode) -> AudioChoice {
    match mode {
        AudioMode::Off => AudioChoice::Off,
        AudioMode::System | AudioMode::SystemExcept { .. } | AudioMode::ExcludeApps(_) => {
            AudioChoice::Auto
        }
        AudioMode::App { name, .. } => AudioChoice::App(name.clone()),
        AudioMode::Apps(apps) => {
            AudioChoice::Apps(apps.iter().map(|(_, name)| name.clone()).collect())
        }
    }
}

fn audio_session_target(
    override_choice: Option<&AudioChoice>,
    desired: &AudioMode,
    master_off: bool,
    restoring_from_off: bool,
    excluded: &[String],
    resolve_override: &mut impl FnMut(&AudioChoice, &[String]) -> Result<AudioMode, String>,
) -> Result<Option<AudioMode>, String> {
    if master_off {
        return Ok(Some(AudioMode::Off));
    }
    if restoring_from_off && let Some(smart) = override_choice {
        return resolve_override(smart, excluded).map(Some);
    }
    Ok(override_choice.is_none().then(|| desired.clone()))
}

fn persist_audio_rule(cfg: &AppConfig, path: &std::path::Path) -> Result<(), String> {
    cfg.save_to_result(path).map_err(|e| {
        format!(
            "{} não foi possível gravar a regra de áudio em disco ({e:#}).",
            settings::SAVE_ERROR_PREFIX
        )
    })
}

const AUDIO_APPLY_ERROR_PREFIX: &str = "Não foi possível aplicar a regra de áudio.";

struct AudioRuleApply {
    session_modes: Vec<AudioMode>,
    session_override_modes: Vec<Option<AudioChoice>>,
    restoring_from_off: bool,
    sync_audio: bool,
    empty_include_falls_back_off: bool,
}

fn finish_audio_rollback(
    cfg: &mut AppConfig,
    included: &mut Vec<String>,
    snapshot: AudioRuleSnapshot,
    session_modes: &[AudioMode],
    touched: &[usize],
    reconfigure: &mut impl FnMut(usize, &AudioMode) -> Result<(), String>,
    original: String,
) -> String {
    snapshot.restore(cfg, included);
    let mut rollback_errors = Vec::new();
    for &j in touched {
        let Some(previous) = session_modes.get(j) else {
            continue;
        };
        if let Err(restore_err) = reconfigure(j, previous) {
            eprintln!(
                "[audio] restauração da sessão {j} para {} falhou: {restore_err}",
                previous.label()
            );
            match reconfigure(j, &AudioMode::Off) {
                Ok(()) => {
                    eprintln!("[audio] fallback fail-closed AudioMode::Off aplicado na sessão {j}");
                    rollback_errors.push(format!(
                        "restauração da sessão {j} para {} falhou ({restore_err}); fallback AudioMode::Off aplicado",
                        previous.label()
                    ));
                }
                Err(off_err) => {
                    eprintln!(
                        "[audio] fallback fail-closed AudioMode::Off na sessão {j} falhou: {off_err}"
                    );
                    rollback_errors.push(format!(
                        "restauração da sessão {j} para {} falhou ({restore_err}); fallback AudioMode::Off falhou ({off_err})",
                        previous.label()
                    ));
                }
            }
        }
    }
    if rollback_errors.is_empty() {
        original
    } else {
        format!(
            "{original}; rollback incompleto: {}",
            rollback_errors.join("; ")
        )
    }
}

/// Applies the already-mutated audio rule to eligible live sessions first,
/// then persists the configuration. On any failure the pre-mutation snapshot
/// is restored and every attempted session is asked back to its OWN previous
/// mode. Non-Off rules skip Smart Game Share sessions forward and rollback
/// alike; turning PC audio Off silences every live session (Smart Game Share
/// included), and rollback still restores each touched session's own mode.
/// If restoring a session fails, force `AudioMode::Off` on it as fail-closed
/// and include that failure in the error shown to the user.
fn apply_audio_rule_apply(
    cfg: &mut AppConfig,
    included: &mut Vec<String>,
    snapshot: AudioRuleSnapshot,
    apply: AudioRuleApply,
    persist: impl FnOnce(&AppConfig) -> Result<(), String>,
    reconfigure: impl FnMut(usize, &AudioMode) -> Result<(), String>,
) -> Result<(), String> {
    apply_audio_rule_apply_with(
        cfg,
        included,
        snapshot,
        apply,
        resolve_audio_from,
        persist,
        reconfigure,
    )
}

fn apply_audio_rule_apply_with(
    cfg: &mut AppConfig,
    included: &mut Vec<String>,
    snapshot: AudioRuleSnapshot,
    apply: AudioRuleApply,
    resolve: impl FnOnce(&AppConfig) -> Result<AudioMode, String>,
    persist: impl FnOnce(&AppConfig) -> Result<(), String>,
    reconfigure: impl FnMut(usize, &AudioMode) -> Result<(), String>,
) -> Result<(), String> {
    apply_audio_rule_apply_with_resolvers(
        cfg,
        included,
        snapshot,
        apply,
        resolve,
        resolve_audio_override,
        persist,
        reconfigure,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_audio_rule_apply_with_resolvers(
    cfg: &mut AppConfig,
    included: &mut Vec<String>,
    snapshot: AudioRuleSnapshot,
    apply: AudioRuleApply,
    resolve: impl FnOnce(&AppConfig) -> Result<AudioMode, String>,
    mut resolve_override: impl FnMut(&AudioChoice, &[String]) -> Result<AudioMode, String>,
    persist: impl FnOnce(&AppConfig) -> Result<(), String>,
    mut reconfigure: impl FnMut(usize, &AudioMode) -> Result<(), String>,
) -> Result<(), String> {
    let AudioRuleApply {
        session_modes,
        session_override_modes,
        restoring_from_off,
        sync_audio,
        empty_include_falls_back_off,
    } = apply;
    if sync_audio && !matches!(cfg.audio, AudioChoice::Off) {
        cfg.audio = match cfg.audio_app_mode {
            AudioAppMode::Exclude => AudioChoice::Auto,
            AudioAppMode::Include => AudioChoice::Apps(included.clone()),
        };
    }
    if (sync_audio || empty_include_falls_back_off)
        && cfg.audio_app_mode == AudioAppMode::Include
        && matches!(&cfg.audio, AudioChoice::Apps(list) if list.is_empty())
    {
        eprintln!("[audio] regra Include vazia vira Off após excluir o último app");
        cfg.audio = AudioChoice::Off;
    }
    // Any live session means the global rule must still resolve, even if all
    // of them are Smart Game Share sessions that opt out of following it:
    // saving an unresolvable rule would block the next share from starting.
    let has_live_sessions = !session_modes.is_empty();
    let desired = if has_live_sessions {
        match resolve(cfg) {
            Ok(mode) => Some(mode),
            Err(e) => {
                snapshot.restore(cfg, included);
                return Err(e);
            }
        }
    } else {
        None
    };
    let master_off = matches!(cfg.audio, AudioChoice::Off);
    let restoring_from_off = restoring_from_off
        || (audio_choice_is_silent(&snapshot.audio) && !audio_choice_is_silent(&cfg.audio));
    let mut targets: Vec<(usize, AudioMode)> = Vec::new();
    if let Some(desired) = desired.as_ref() {
        for i in 0..session_modes.len() {
            let override_choice = session_override_modes.get(i).and_then(|mode| mode.as_ref());
            let target = match audio_session_target(
                override_choice,
                desired,
                master_off,
                restoring_from_off,
                &cfg.audio_excluded_apps,
                &mut resolve_override,
            ) {
                Ok(Some(target)) => target,
                Ok(None) => continue,
                Err(e) => {
                    snapshot.restore(cfg, included);
                    return Err(e);
                }
            };
            targets.push((i, target));
        }
    }
    let mut touched: Vec<usize> = Vec::new();
    for (i, target) in targets {
        touched.push(i);
        if let Err(e) = reconfigure(i, &target) {
            let error = finish_audio_rollback(
                cfg,
                included,
                snapshot,
                &session_modes,
                &touched,
                &mut reconfigure,
                e,
            );
            return Err(error);
        }
    }
    if let Err(e) = persist(cfg) {
        let error = finish_audio_rollback(
            cfg,
            included,
            snapshot,
            &session_modes,
            &touched,
            &mut reconfigure,
            e,
        );
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
fn apply_audio_rule_transaction(
    cfg: &mut AppConfig,
    included: &mut Vec<String>,
    snapshot: AudioRuleSnapshot,
    session_modes: Vec<AudioMode>,
    reconfigure: impl FnMut(usize, &AudioMode) -> Result<(), String>,
) -> Result<(), String> {
    let session_override_modes = vec![None; session_modes.len()];
    apply_audio_rule_apply(
        cfg,
        included,
        snapshot,
        AudioRuleApply {
            session_modes,
            session_override_modes,
            restoring_from_off: false,
            sync_audio: false,
            empty_include_falls_back_off: false,
        },
        |_| Ok(()),
        reconfigure,
    )
}

/// Call-app groups shown even when closed. Toggling any executable of a group
/// updates the same unified per-app state in both lists.
const AUDIO_CALL_APP_GROUPS: &[(&str, &[&str])] = &[
    (
        "Discord",
        &[
            "discord",
            "discordptb",
            "discordcanary",
            "vesktop",
            "equibop",
            "legcord",
        ],
    ),
    ("TeamSpeak", &["teamspeak"]),
    ("Mumble", &["mumble"]),
    ("Zoom", &["zoom"]),
    ("Microsoft Teams", &["teams"]),
    ("Slack", &["slack"]),
    ("WhatsApp", &["whatsapp"]),
    ("Telegram", &["telegram"]),
    ("Skype", &["skype"]),
    ("Guilded", &["guilded"]),
];

fn audio_call_app_groups() -> &'static [(&'static str, &'static [&'static str])] {
    AUDIO_CALL_APP_GROUPS
}

fn is_instscreen(name: &str) -> bool {
    crate::media::audio::exe_matches(name, "instscreen")
}

fn audio_call_app_group_for(name: &str) -> Option<(&'static str, &'static [&'static str])> {
    AUDIO_CALL_APP_GROUPS.iter().copied().find(|(_, exes)| {
        exes.iter()
            .any(|e| crate::media::audio::exe_matches(name, e))
    })
}

fn audio_display_name(name: &str) -> String {
    if let Some((label, _)) = audio_call_app_group_for(name) {
        return label.to_string();
    }
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let base = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    if base.is_empty() {
        name.trim().to_string()
    } else {
        base.to_string()
    }
}

fn audio_rule_contains(list: &[String], name: &str) -> bool {
    list.iter()
        .any(|entry| crate::media::audio::exe_matches(entry, name))
}

fn audio_rule_add_literal(list: &mut Vec<String>, name: &str) {
    if name.trim().is_empty() || is_instscreen(name) {
        return;
    }
    if !audio_rule_contains(list, name) {
        list.push(name.trim().to_string());
    }
}

fn audio_rule_remove_literal(list: &mut Vec<String>, name: &str) {
    list.retain(|entry| !crate::media::audio::exe_matches(entry, name));
}

fn audio_rule_all_contain(list: &[String], exes: &[&str]) -> bool {
    !exes.is_empty()
        && exes
            .iter()
            .all(|exe| !is_instscreen(exe) && audio_rule_contains(list, exe))
}

fn audio_rule_add_group(list: &mut Vec<String>, exes: &[&str]) {
    for exe in exes {
        audio_rule_add_literal(list, exe);
    }
}

fn audio_rule_remove_group(list: &mut Vec<String>, exes: &[&str]) {
    list.retain(|entry| {
        !exes
            .iter()
            .any(|exe| crate::media::audio::exe_matches(entry, exe))
    });
}

fn audio_active_sessions_filtered(sessions: &[(String, f32)]) -> Vec<(String, f32)> {
    sessions
        .iter()
        .filter(|(name, _)| !name.trim().is_empty() && !is_instscreen(name))
        .cloned()
        .collect()
}

fn audio_summary(mode: AudioAppMode, excluded: &[String], included: &[String]) -> String {
    let (prefix, list, empty) = match mode {
        AudioAppMode::Exclude => ("SEM", excluded, "APENAS INSTSCREEN"),
        AudioAppMode::Include => ("SÓ", included, "NENHUM APP"),
    };
    let mut labels: Vec<String> = Vec::new();
    for name in list {
        if is_instscreen(name) {
            continue;
        }
        let label = audio_display_name(name).to_uppercase();
        if !label.is_empty() && !labels.iter().any(|l| l.eq_ignore_ascii_case(&label)) {
            labels.push(label);
        }
    }
    if labels.is_empty() {
        format!("{prefix}: {empty}")
    } else {
        format!("{prefix}: {}", labels.join(", "))
    }
}

fn audio_app_is_captured(
    mode: AudioAppMode,
    excluded: &[String],
    included: &[String],
    exe: &str,
) -> bool {
    if is_instscreen(exe) {
        return false;
    }
    match mode {
        AudioAppMode::Exclude => !audio_rule_contains(excluded, exe),
        AudioAppMode::Include => audio_rule_contains(included, exe),
    }
}

fn audio_calls_to_warn(
    mode: AudioAppMode,
    excluded: &[String],
    included: &[String],
    sessions: &[(String, f32)],
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (name, _) in audio_active_sessions_filtered(sessions) {
        let Some((label, _)) = audio_call_app_group_for(&name) else {
            continue;
        };
        if !audio_app_is_captured(mode, excluded, included, &name) {
            continue;
        }
        if out
            .iter()
            .any(|(seen, _)| crate::media::audio::exe_matches(seen, &name))
        {
            continue;
        }
        out.push((name, label.to_string()));
    }
    out
}

fn audio_custom_rule_apps(
    mode: AudioAppMode,
    excluded: &[String],
    included: &[String],
    sessions: &[(String, f32)],
) -> Vec<String> {
    let list = match mode {
        AudioAppMode::Exclude => excluded,
        AudioAppMode::Include => included,
    };
    let mut out: Vec<String> = Vec::new();
    for name in list {
        if is_instscreen(name) || audio_call_app_group_for(name).is_some() {
            continue;
        }
        if sessions
            .iter()
            .any(|(active, _)| crate::media::audio::exe_matches(active, name))
        {
            continue;
        }
        if out
            .iter()
            .any(|seen| crate::media::audio::exe_matches(seen, name))
        {
            continue;
        }
        out.push(name.clone());
    }
    out
}

fn is_audio_app_process(n: &str) -> bool {
    let basic_ok = !is_instscreen(n) && !n.trim().is_empty() && !n.starts_with('[');
    #[cfg(windows)]
    {
        basic_ok && is_app_process(n)
    }
    #[cfg(not(windows))]
    {
        basic_ok
    }
}

fn audio_add_candidates(procs: &[(u32, u32, String)], playing: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, _, name) in procs {
        if !is_audio_app_process(name) {
            continue;
        }
        if !out
            .iter()
            .any(|seen| crate::media::audio::exe_matches(seen, name))
        {
            out.push(name.clone());
        }
    }
    for name in playing {
        if name.trim().is_empty() || is_instscreen(name) {
            continue;
        }
        if !out
            .iter()
            .any(|seen| crate::media::audio::exe_matches(seen, name))
        {
            out.push(name.clone());
        }
    }
    out.sort_by_key(|name| name.to_lowercase());
    out
}

fn audio_level_bar(ui: &mut egui::Ui, peak: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(56.0, 6.0), Sense::hover());
    ui.painter().rect_filled(rect, 3, s3());
    let width = rect.width() * peak.clamp(0.0, 1.0);
    if width > 0.5 {
        let fill = egui::Rect::from_min_size(rect.min, vec2(width, rect.height()));
        ui.painter().rect_filled(fill, 3, ok());
    }
}

/// Invite presented on the ready screen before any share starts: the
/// persisted fixed room owned by this GUI with its publisher's signed
/// owner anchor. `None` when this GUI is not the fixed-room publisher
/// (spectator launch, lease held elsewhere, or publisher unavailable), so
/// the ready screen never presents an invite that is not ready.
fn fixed_invite_link(owner: Option<&OwnerPresence>) -> Option<String> {
    owner.and_then(OwnerPresence::ready_invite)
}

/// Clipboard write plus the ~2 s "Copiado" feedback shared by copy actions.
fn copy_text_with_feedback(
    copied: &mut Option<(String, Instant)>,
    ctx: &egui::Context,
    text: &str,
) {
    ctx.copy_text(text.to_string());
    *copied = Some((text.to_string(), Instant::now()));
}

/// True while `text` is the most recent copy within the ~2 s feedback window.
fn text_was_copied(copied: &Option<(String, Instant)>, text: &str) -> bool {
    copied
        .as_ref()
        .is_some_and(|(t, at)| t == text && at.elapsed() < Duration::from_secs(2))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsTab {
    Profile,
    Audio,
    Stream,
    ShortcutsNet,
}

/// One sample per second of the live share, for the sparklines.
#[derive(Clone, Copy, Default)]
pub(super) struct Sample {
    pub sent_mbps: f32,
    pub fps: f32,
    pub p99: f32,
    pub target_mbps: f32,
}

/// Playback (render) endpoints: `(id, name)`.
pub(super) type DeviceLists = Vec<(String, String)>;

pub(super) struct Stream {
    /// Display/dedup key: the pasted link for a manual watch, the
    /// discovered origin key (`owner` or a joiner identity) for one
    /// opened by room discovery (etapa 3, 2.2).
    pub link: String,
    /// Link actually used to (re)connect: the pasted link, or the
    /// canonical room link for a discovered origin.
    pub room_link: String,
    /// Discovered origin this watch is addressed to (`None` = the
    /// historic owner route of a manually pasted link).
    pub target: Option<crate::viewer::OriginTarget>,
    pub watch: Watch,
    /// One render view per track (`[screen, webcam]`, R1): each
    /// origin/track pair owns independent GL textures and frame
    /// state, so a screen upload (or a paused/empty tick) on one
    /// track can never paint over the other track's picture.
    pub views: [VideoView; 2],
    /// Individual stream volume (0.0..=1.0), multiplied by `cfg.stream_volume`.
    pub volume: f32,
    /// Individual stream mute toggle.
    pub muted: bool,
    /// Track currently emphasized for this origin (high layer asked):
    /// its screen, or its webcam when the webcam is in focus/PiP-swapped.
    pub focus_kind: crate::viewer::TrackKind,
    /// Emphasis before the last swap, so the webcam-over-screen PiP can
    /// return to the previous focus with one click.
    pub prev_kind: crate::viewer::TrackKind,
}

impl Stream {
    /// The independent render view of one track (R1).
    pub(super) fn view_for(&self, kind: crate::viewer::TrackKind) -> &VideoView {
        &self.views[kind.idx()]
    }
}

/// Keeps the player (and fullscreen) up: while Live, and also while a watch
/// that already delivered a frame sits in Connecting over its last picture
/// waiting/reconnecting.
fn watch_in_player(watch: &Watch) -> bool {
    match watch.phase() {
        Phase::Live => true,
        Phase::Connecting(_) => watch.has_delivered_frame(),
        Phase::Ended { .. } => false,
    }
}

/// Fixed-room owner presence of this GUI: it holds the room lease and the
/// single publisher for the persisted pair, announcing `Online` while the
/// app is open without a capture and `Live` only while a capture handler is
/// installed. A session on the fixed pair borrows this publisher (handler
/// installed after its start, removed when it ends) instead of starting a
/// relay of its own; the lease spans the app's life, so the announcement
/// survives individual shares. Dropping it retires the announcement with a
/// sealed offline before the lease is released.
pub(super) struct OwnerPresence {
    acquisition: RoomAcquisition,
    relay: Option<Relay>,
    relay_cfg: RelayConfig,
    config_path: std::path::PathBuf,
    /// Owner signing key (hex) ensured at entry; every publisher rebuild
    /// (rotation, broker change) arbitrates and signs with the same key.
    signer_hex: String,
}

/// Owner public-key anchor behind a persisted signer hex (empty only
/// when no usable signer exists): the stable half of the snapshot
/// binding next to the room pair.
fn anchor_pubhex(signer_hex: &str) -> String {
    crate::relay::pubkey_hex_from_private_hex(signer_hex).unwrap_or_default()
}

/// Admission authority config for an owner publisher of this profile:
/// the persisted owner key and the grant snapshot the previous epoch
/// wrote before emitting, bound to this exact room pair + anchor (a
/// snapshot of a rotated-away room seeds nothing here).
fn owner_authority_config(
    config_path: &std::path::Path,
    signer_hex: &str,
    room: &Room,
) -> OwnerAdmissionConfig {
    let log = crate::config::admission_log_path(config_path);
    let anchor = anchor_pubhex(signer_hex);
    // Missing/unusable owner anchor on the fixed room is never
    // rotation evidence: do not seed from (or overwrite) the
    // snapshot at all — the epoch stays closed (`u64::MAX`) and
    // persistence fails (rollback, nothing emitted) until a proven
    // identity is derivable again. The config layer enforces the
    // same guard for a same-room/different-anchor snapshot.
    if anchor.is_empty() {
        return OwnerAdmissionConfig {
            signer: crate::relay::signing_key_from_hex(signer_hex),
            seeded: Vec::new(),
            blocked_until: u64::MAX,
            persist: Some(Arc::new(|_| {
                Err(anyhow::anyhow!("âncora do dono não comprovada"))
            })),
            ttl_secs: crate::relay::ADMISSION_TTL_SECS,
            clock_margin_secs: crate::relay::ADMISSION_CLOCK_MARGIN_SECS,
        };
    }
    // A snapshot that cannot prove THIS room empty (missing after
    // initialization, corrupt, unreadable) seeds nothing but carries
    // the maximum-validity quarantine floor — never an empty room.
    // First creation (no local evidence yet) establishes the empty
    // bound snapshot and the initialized flag before the publisher
    // starts; a foreign (previous-room) snapshot is replaced by this
    // room's empty bound snapshot, again before anything is emitted.
    let (seeded, blocked_until) = crate::config::admission_seed_for_room(
        config_path,
        room,
        &anchor,
        crate::platform::clock::now_secs(),
        crate::relay::ADMISSION_TTL_SECS,
        crate::relay::ADMISSION_CLOCK_MARGIN_SECS,
    );
    let persist_room = room.clone();
    let persist_anchor = anchor.clone();
    let persist: crate::relay::AdmissionPersist =
        Arc::new(move |records: &[AdmissionGrantRecord]| {
            crate::config::save_admission_snapshot_for(
                &log,
                &persist_room,
                &persist_anchor,
                records,
            )
        });
    OwnerAdmissionConfig {
        signer: crate::relay::signing_key_from_hex(signer_hex),
        seeded,
        blocked_until,
        persist: Some(persist),
        ttl_secs: crate::relay::ADMISSION_TTL_SECS,
        clock_margin_secs: crate::relay::ADMISSION_CLOCK_MARGIN_SECS,
    }
}

impl OwnerPresence {
    /// Takes the fixed-room lease when free and brings the publisher up in
    /// `Online`. A spectator launch (opened from a watch link) is passive:
    /// no lease, no file, no broker. When another instance holds the lease,
    /// also `None` — the caller then shares ephemerally, as before.
    pub(super) fn enter(
        cfg: &mut AppConfig,
        config_path: &std::path::Path,
        relay_cfg: RelayConfig,
        spectator_launch: bool,
    ) -> anyhow::Result<Option<Self>> {
        if spectator_launch {
            return Ok(None);
        }
        let acquisition = cfg.acquire_room_for_share_at(config_path)?;
        if !acquisition.is_fixed() {
            return Ok(None);
        }
        // Only the lease holder ensures (or adopts from disk) the owner
        // signing key: a rival or ephemeral instance never touches it.
        cfg.ensure_owner_signing_key_at(config_path)?;
        let signer_hex = cfg.owner_signing_key.clone().unwrap_or_default();
        let room = acquisition.room.clone();
        let authority = owner_authority_config(config_path, &signer_hex, &room);
        let relay = Relay::start_with_presence_admission(
            relay_cfg.clone(),
            &room,
            PresenceKind::Online,
            authority,
        )?;
        Ok(Some(Self {
            acquisition,
            relay: Some(relay),
            relay_cfg,
            config_path: config_path.to_path_buf(),
            signer_hex,
        }))
    }

    pub(super) fn room(&self) -> &Room {
        &self.acquisition.room
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn occupied_slots(&self) -> Option<usize> {
        let now = crate::platform::clock::now_secs();
        self.relay
            .as_ref()
            .and_then(|relay| relay.admission())
            .map(|admission| admission.occupied(now))
    }

    #[allow(dead_code)]
    pub(super) fn is_fixed(&self) -> bool {
        self.acquisition.is_fixed()
    }

    /// Preflight for a fixed-pair capture: takes (or re-checks) the
    /// owner's own slot under the authority this publisher already runs.
    /// A full room or a restart quarantine refuses BEFORE any session or
    /// media starts, so the UI can say so and offer a fresh try.
    pub(super) fn capture_preflight(&self) -> Result<(), String> {
        let Some(relay) = &self.relay else {
            return Err(
                "A sala fixa está indisponível no momento. A transmissão não começou.".to_string(),
            );
        };
        match relay.admit_capture() {
            AdmissionDecision::Granted(_) => Ok(()),
            AdmissionDecision::RoomFull => Err(
                "A sala está cheia (4 transmissores). A transmissão não começou; tente de novo quando alguém sair."
                    .to_string(),
            ),
            AdmissionDecision::Waiting => Err(
                "A sala ainda está voltando de um reinício; tente de novo em instantes."
                    .to_string(),
            ),
        }
    }

    /// A capture session started successfully on the fixed pair: take the
    /// owner's slot first (the publisher's media gate), install its
    /// handler, and only then announce `Live` (same instance/connection).
    /// Without a grant nothing is installed and the publisher stays
    /// `Online` without answering media.
    pub(super) fn capture_started(&self, handler: Handler) {
        if let Some(relay) = &self.relay
            && matches!(relay.admit_capture(), AdmissionDecision::Granted(_))
        {
            relay.set_handler(Some(handler));
            relay.presence().set_kind(PresenceKind::Live);
        }
    }

    /// `capture_started` wired to the session hub: a lost owner grant
    /// (renewal refused / persistence failing) closes every peer of
    /// the borrowed session through the lease callback, before the
    /// arbiter may reuse the slot.
    pub(super) fn capture_started_with_hub(&self, handler: Handler, hub: Arc<crate::rtc::Hub>) {
        if let Some(relay) = &self.relay {
            relay.set_on_media_lost(Arc::new(move || hub.close_all()));
        }
        self.capture_started(handler);
    }

    /// The publisher's media gate handle, wired into the fixed-pair
    /// session's hub so its LAN HTTP route honors the same grant.
    pub(super) fn media_gate(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        self.relay.as_ref().map(|relay| relay.media_gate_handle())
    }

    /// Signed invite of the current publisher (owner public key anchor).
    pub(super) fn invite_link(&self, room: &Room) -> Option<String> {
        self.relay.as_ref().map(|relay| relay.invite_link(room))
    }

    /// Invite presented on the ready screen before a share starts: the
    /// persisted fixed pair with the publisher's signed owner anchor.
    /// `None` while the publisher is down so the UI never presents a ready
    /// invite without a publisher behind it.
    pub(super) fn ready_invite(&self) -> Option<String> {
        self.invite_link(self.room())
    }

    /// The capture stopped, failed or aborted: remove its handler and fall
    /// back to `Online` on the same instance/connection/lease. Without a
    /// capture this is a no-op (already `Online`, no revision advance).
    pub(super) fn capture_stopped(&self) {
        if let Some(relay) = &self.relay {
            // Routes first (handler out, then the lease closes the
            // session hub's peers), slot last: `release_capture`
            // frees the owner's place only after local media stopped.
            // The publisher keeps arbitrating `Online` afterwards.
            relay.set_handler(None);
            relay.release_capture();
            relay.presence().set_kind(PresenceKind::Online);
        }
    }

    /// Confirmed rotation under the held lease: persist the new pair first
    /// (a failure leaves publisher and announcement untouched), retire the
    /// old publisher (sealed offline on the old pair's topic), then announce
    /// the new pair `Online` on its distinct topic. The caller restarts the
    /// session afterwards, which installs its handler on the new publisher.
    pub(super) fn rotate(&mut self, cfg: &mut AppConfig) -> anyhow::Result<()> {
        self.acquisition.rotate_at(cfg, &self.config_path)?;
        let room = self.acquisition.room.clone();
        // Retire the old publisher (its lease release writes the old
        // room's final bound snapshot), then establish the new room's
        // empty bound snapshot: grants belonged to the revoked pair,
        // so the new room starts empty (no quarantine). A crash or a
        // failed clear here is harmless either way — the next seed for
        // the new room reads the old room's binding as foreign and
        // establishes the same empty bound snapshot before emitting.
        drop(self.relay.take());
        let _ = crate::config::save_admission_snapshot_for(
            &crate::config::admission_log_path(&self.config_path),
            &room,
            &anchor_pubhex(&self.signer_hex),
            &[],
        );
        self.relay = Some(Relay::start_with_presence_admission(
            self.relay_cfg.clone(),
            &room,
            PresenceKind::Online,
            owner_authority_config(&self.config_path, &self.signer_hex, &room),
        )?);
        Ok(())
    }

    /// Broker-connection status vector of the current publisher, shared with
    /// the fixed-pair session so the GUI keeps reporting it truthfully.
    pub(super) fn relay_connected(&self) -> Option<Arc<Mutex<Vec<bool>>>> {
        self.relay.as_ref().map(|relay| relay.connected.clone())
    }

    /// Records the broker preference to apply at the next publisher rebuild
    /// (a confirmed rotation, or the next fixed capture start) without
    /// disturbing a publisher a live capture is using right now.
    pub(super) fn prefer_brokers(&mut self, brokers: Vec<String>) {
        self.relay_cfg = RelayConfig { brokers };
    }

    /// Publisher for the next fixed capture start: applies the saved broker
    /// preference, rebuilding the publisher when it changed or when a failed
    /// post-rotation startup left none, and returns its broker status. The
    /// lease and pair always stay; on failure the relay stays empty for the
    /// next start to retry, and the caller must not present the invite as
    /// ready. Callers use this only when no fixed session is running.
    pub(super) fn ensure_publisher(
        &mut self,
        brokers: Vec<String>,
    ) -> anyhow::Result<Arc<Mutex<Vec<bool>>>> {
        if self.relay.is_none() || self.relay_cfg.brokers != brokers {
            drop(self.relay.take());
            let room = self.room().clone();
            self.relay_cfg = RelayConfig { brokers };
            let authority = owner_authority_config(&self.config_path, &self.signer_hex, &room);
            self.relay = Some(Relay::start_with_presence_admission(
                self.relay_cfg.clone(),
                &room,
                PresenceKind::Online,
                authority,
            )?);
        }
        self.relay_connected()
            .ok_or_else(|| anyhow::anyhow!("publicador da sala fixa indisponível"))
    }
}

impl Drop for OwnerPresence {
    fn drop(&mut self) {
        // Retire the publisher (sealed offline, then DISCONNECT) before the
        // lease below is released: fields drop after this body, so the
        // acquisition still holds the lease while the relay goes down.
        drop(self.relay.take());
    }
}

pub struct App {
    /// Control socket + portal worker; attached right after construction.
    #[cfg(target_os = "linux")]
    linux: Option<linux_ipc::LinuxIpc>,
    /// A share waiting for the portal screen picker (Linux).
    #[cfg(target_os = "linux")]
    pending_share: Option<linux_ipc::PendingShare>,
    /// Windows local IPC listener for warm invite activation; kept alive by the app.
    #[cfg(windows)]
    _activation: Option<crate::platform::windows_activation::Listener>,
    /// Always available (unlike `linux`, attached after `new` returns): wakes the UI when the
    /// portal screen picker answers.
    #[cfg(target_os = "linux")]
    repaint_ctx: egui::Context,
    pub(super) gpu: Option<Arc<Gpu>>,
    pub(super) cfg: AppConfig,
    /// Fixed-room owner presence (lease + publisher) when this GUI took the
    /// persisted pair at startup; `None` for a spectator launch or when
    /// another instance holds the lease. Fixed-pair sessions borrow this
    /// publisher instead of starting their own.
    pub(super) owner: Option<OwnerPresence>,
    /// Our live shares (several screens at once); `cur` is the one the Transmitir tab shows.
    pub(super) sessions: Vec<Session>,
    /// Exact capture source of each live session (parallel to `sessions`, for "Novo link").
    /// `(screen, webcam)` per live session (etapa 3, 2.1), parallel
    /// to `sessions`: what a rotation restart must reproduce.
    pub(super) session_sources: Vec<(Option<Source>, Option<Source>)>,
    /// Audio choice each live session was actually started with (parallel to
    /// `sessions`), so the HUD of tab i reflects that session's audio rather
    /// than the current global draft.
    pub(super) session_audios: Vec<AudioChoice>,
    /// Smart Game Share filter spec of each live session that has one
    /// (parallel to `sessions`), so global edits can skip it while Audio do PC
    /// Off/On re-resolves it to the current PID instead of freezing the
    /// session silent or reusing a stale PID.
    pub(super) session_audio_overrides: Vec<Option<AudioChoice>>,
    /// Test-only profile path so start flows never touch the real config.
    #[cfg(test)]
    pub(super) test_config_path: Option<std::path::PathBuf>,
    /// Test-only marker for audio-rule flows that need an active share
    /// without provisioning a real capture pipeline (GPU/PipeWire).
    #[cfg(test)]
    pub(super) test_live_sessions: bool,
    /// Test-only marker that simulates an open portal screen picker on every
    /// platform (the real portal exists only on Linux).
    #[cfg(test)]
    pub(super) test_portal_pending: bool,
    /// Origem do pedido pendente do portal Linux: `true` quando pedido dentro
    /// do seletor de fontes, `false` quando veio de fora (ex.: "Novo link").
    /// Só um portal aberto no seletor é descartado ao sair dele.
    pub(super) portal_do_seletor: bool,
    pub(super) cur: usize,
    /// Transmitir tab: the source picker over a live share, to add one more screen.
    pub(super) adding_share: bool,
    /// Unique monotonic id handed to the next started session.
    pub(super) next_session_id: u64,
    /// Unique session id per live share, parallel to `sessions` (push/insert/remove).
    pub(super) session_ids: Vec<u64>,
    /// TROCAR TELA: picker replacing this live share in place, preserving its
    /// room, identified unambiguously by its unique session id.
    pub(super) replacing_share: Option<u64>,
    /// Sala/convite preservado quando a troca direta já encerrou a sessão
    /// antiga e `Session::start` falhou: o retry no mesmo seletor volta para
    /// essa sala em vez de abrir uma sala própria.
    pub(super) troca_retry_pendente: Option<RetryTrocaPropria>,
    /// Share (by its room pair) whose "Novo link" confirmation dialog is open.
    /// Keyed by the session that opened it, never by the currently shown tab.
    pub(super) pending_new_link: Option<Room>,
    pub(super) error: Option<String>,
    pub(super) monitors: Vec<Source>,
    pub(super) thumbs: Vec<Option<egui::TextureHandle>>,
    pub(super) windows: Vec<Source>,
    pub(super) webcams: Vec<Source>,
    pub(super) apps: Vec<String>,
    pub(super) discord: bool,
    /// Sessões de áudio ativas (~2 s) para as telas 1.2 e 3.3.
    pub(super) active_audio_sessions: Vec<(String, f32)>,
    pub(super) active_audio_at: Option<Instant>,
    pub(super) show_active_apps: bool,
    pub(super) adding_audio_app: bool,
    pub(super) custom_audio_app_draft: String,
    /// Lista Include fica em sincronia com `AudioChoice::Apps`.
    pub(super) audio_included_apps: Vec<String>,
    /// Include vazio aguardando o primeiro app: `cfg.audio` fica `Off` (sem
    /// captura), mas os controles por app continuam destravados para a escolha.
    pub(super) audio_include_pending_selection: bool,
    /// Aviso de Windows legado já visto nesta execução: permanece na 1.2
    /// mesmo depois de a sessão que o reportou ser encerrada.
    pub(super) audio_legacy_fallback_seen: bool,
    cmd_rx: Receiver<Cmd>,
    tray: Option<TrayIcon>,
    tray_live: bool,
    toggle_item: MenuItem,
    #[cfg(windows)]
    _hotkeys: Option<GlobalHotKeyManager>,
    pub(super) hotkey_ok: bool,
    /// Per-hotkey registration status: [L (live), G (game)].
    pub(super) hotkey_status: [bool; 2],
    quitting: bool,
    pub(super) measuring: Option<Receiver<Result<f32, String>>>,
    pub(super) copied: Option<(String, Instant)>,
    hidden: bool,
    /// Hidden in the tray and not streaming: a helper thread hands our RAM back to Windows (M5.4).
    idle_hidden: Arc<std::sync::atomic::AtomicBool>,
    /// Navigation intent (top-level area / source selection), from which
    /// [`App::tela`] derives the concrete [`Tela`].
    pub(super) nav: Intencao,
    /// Contextual return destination for Config (the last non-Config
    /// intent), so closing Config returns to the screen it was opened from.
    retorno_config: Intencao,
    pub(super) settings_tab: SettingsTab,
    pub(super) hist: VecDeque<Sample>,
    hist_at: Instant,
    // native viewer
    /// Every screen being watched; shown simultaneously in Grid mode, or `focus` big in Focus mode.
    pub(super) watches: Vec<Stream>,
    /// Room presence discovery (2.2): live transmitter origins of the
    /// room named by the last pasted link, opened automatically as
    /// watches. Presence is discovery only — media still requires
    /// each origin to admit the direct offer.
    pub(super) discovery: Option<crate::relay::OriginDiscovery>,
    /// Canonical room link the running discovery (and its watches)
    /// belong to; `None` when no discovery is running.
    pub(super) discovery_link: Option<String>,
    pub(super) focus: usize,
    pub(super) watch_layout: WatchLayout,
    /// GL textures of closed streams, reused by the next one (they can't be freed off the GL thread).
    /// One `[screen, webcam]` pair per closed stream (R1).
    pub(super) spare_views: Vec<[VideoView; 2]>,
    /// Room-wide decode budget (R1): every watch opened in this
    /// viewing shares it, so the 500 ms/s budget sums all origins'
    /// tracks instead of applying per origin.
    pub(super) decode_budget: std::sync::Arc<crate::stats::SharedDecodeBudget>,
    /// Our own stream, on the live page.
    pub(super) self_view: VideoView,
    /// Local camera preview on Tela 02; dropped deterministically when the
    /// webcam is toggled off, the device changes, the picker closes or a
    /// transmission starts.
    pub(super) webcam_preview: Option<crate::webcam::WebcamPreview>,
    /// Camera link the current picker preview was started for.
    pub(super) webcam_preview_link: Option<String>,
    /// Error from the picker preview worker (or an invalid camera path).
    pub(super) webcam_preview_error: Option<String>,
    /// Error from the last live WEBCAM ON tap.
    pub(super) live_webcam_error: Option<String>,
    /// Preview textures for the picker preview and the live PiP.
    pub(super) webcam_picker_tex: Option<(u64, egui::TextureHandle)>,
    pub(super) webcam_live_tex: Option<(u64, egui::TextureHandle)>,
    /// Modal dialog over the live player to add another screen by link.
    pub(super) adding: bool,
    pub(super) adding_focus: bool,
    pub(super) add_error: Option<String>,
    pub(super) watch_link: String,
    /// Draft invite in the share screen's "transmitir para outra sala"
    /// field: consumed by the next share start as a joiner seat.
    pub(super) join_link_draft: String,
    /// Invite captured at click time for the current start (outer `Some` =
    /// snapshot taken, inner `Some` = invite present then). Keeps a Linux
    /// portal wait from reading edits made to `join_link_draft` meanwhile.
    captured_join_link: Option<Option<String>>,
    pub(super) fullscreen: bool,
    pub(super) pip: bool,
    pub(super) show_stats: bool,
    pub(super) last_move: Instant,
    /// On-screen notifications (text, when shown), newest last.
    pub(super) toasts: Vec<(String, Instant)>,
    /// Playback outputs, refreshed when entering Audio settings.
    pub(super) devices: Option<DeviceLists>,
    /// Editable drafts for Network settings in the Configurações tab.
    pub(super) net_brokers_draft: String,
    pub(super) net_stun_draft: String,
    pub(super) net_dirty: bool,
    /// A newer release found at startup (button in the top bar), and the install in progress.
    update: Arc<Mutex<Option<crate::update::Release>>>,
    updating: Option<Receiver<Result<(), String>>>,
    update_err: Option<String>,
}

/// Pure index/selection update when stopping share `i` out of `len` shares.
/// Returns `Some((new_cur, clear_hist))` when `i < len`, or `None` if OOB.
pub(crate) fn stop_share_transition(len: usize, cur: usize, i: usize) -> Option<(usize, bool)> {
    if i >= len {
        return None;
    }
    let new_len = len - 1;
    let clear_hist = i == cur || new_len == 0;
    let next_cur = if i < cur {
        cur.saturating_sub(1)
    } else {
        cur.min(new_len.saturating_sub(1))
    };
    Some((next_cur, clear_hist))
}

/// O que um retry de TROCAR TELA direto precisa para não abrir uma sala
/// própria depois de a sessão antiga já ter sido encerrada: a sala (e o
/// convite/vaga original quando era um convite) identificada pelo id da
/// sessão substituída, mais o índice onde ela vivia.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RetryTrocaPropria {
    alvo_id: u64,
    indice: usize,
    room: Room,
    join_link: Option<String>,
    sala_fixa: bool,
}

#[derive(Debug, PartialEq)]
enum PlanoTroca {
    Viva { indice: usize },
    Retry(RetryTrocaPropria),
    Nenhuma,
}

fn retry_da_troca_propria(
    alvo_id: u64,
    indice: usize,
    room: &Room,
    acquisition: Option<&RoomAcquisition>,
) -> RetryTrocaPropria {
    RetryTrocaPropria {
        alvo_id,
        indice,
        room: room.clone(),
        join_link: acquisition
            .and_then(RoomAcquisition::join_seat)
            .map(|seat| seat.link.clone()),
        sala_fixa: acquisition.is_some_and(RoomAcquisition::is_fixed),
    }
}

fn planejar_troca(
    replacing_share: &mut Option<u64>,
    session_ids: &[u64],
    pendente: &mut Option<RetryTrocaPropria>,
) -> PlanoTroca {
    let Some(id) = *replacing_share else {
        *pendente = None;
        return PlanoTroca::Nenhuma;
    };
    if let Some(p) = pendente.as_mut().filter(|p| p.alvo_id == id)
        && localizar_sessao_alvo(session_ids, id).is_none()
    {
        p.indice = p.indice.min(session_ids.len());
        return PlanoTroca::Retry(p.clone());
    }
    pendente.take();
    match resolver_alvo_troca(replacing_share, session_ids) {
        Some(indice) => PlanoTroca::Viva { indice },
        None => PlanoTroca::Nenhuma,
    }
}

fn finalizar_inicio_troca_propria<S, E>(
    resultado: Result<S, E>,
    pendente: &mut Option<RetryTrocaPropria>,
    retry_info: Option<RetryTrocaPropria>,
) -> Result<S, E> {
    match resultado {
        Ok(sessao) => {
            *pendente = None;
            Ok(sessao)
        }
        Err(erro) => {
            if let Some(info) = retry_info {
                *pendente = Some(info);
            }
            Err(erro)
        }
    }
}

#[cfg(test)]
fn localizar_sala_alvo<'a>(
    salas: impl IntoIterator<Item = &'a Room>,
    alvo: &Room,
) -> Option<usize> {
    salas.into_iter().position(|sala| sala == alvo)
}

fn proximo_id_sessao(proximo: &mut u64) -> u64 {
    let id = *proximo;
    *proximo = proximo.saturating_add(1);
    id
}

fn localizar_sessao_alvo(session_ids: &[u64], alvo: u64) -> Option<usize> {
    session_ids.iter().position(|&id| id == alvo)
}

/// Resolves the TROCAR TELA target by its unique session id without consuming
/// the pending replacement. A vanished target clears the pending swap; a
/// validation/start failure later must keep it for a retry in the same picker.
fn resolver_alvo_troca(replacing_share: &mut Option<u64>, session_ids: &[u64]) -> Option<usize> {
    let id = (*replacing_share)?;
    match localizar_sessao_alvo(session_ids, id) {
        Some(indice) => Some(indice),
        None => {
            *replacing_share = None;
            None
        }
    }
}

fn link_convite_para_inicio(
    substituindo: bool,
    captured_join_link: &mut Option<Option<String>>,
    join_link_draft: &str,
) -> Option<String> {
    if substituindo {
        return None;
    }
    match captured_join_link.take() {
        Some(captured) => captured,
        None => {
            let draft = join_link_draft.trim();
            (!draft.is_empty()).then(|| draft.to_string())
        }
    }
}

fn convite_para_inicio(
    intent: &RoomIntent,
    substituindo: bool,
    captured_join_link: &mut Option<Option<String>>,
    join_link_draft: &str,
) -> Option<String> {
    if !intent.consome_convite() {
        return None;
    }
    link_convite_para_inicio(substituindo, captured_join_link, join_link_draft)
}

fn sala_da_troca(sala_alvo: &Room, sala_dono: Option<&Room>) -> (Room, bool) {
    let via_dono = sala_dono.is_some_and(|dono| dono == sala_alvo);
    (sala_alvo.clone(), via_dono)
}

/// Takes the replaced session's own possession for a direct (`!via_owner`)
/// replacement, after every validation has passed. The move is never cloned:
/// the handle travels straight into the new session, so a fixed lease never
/// lapses or degrades to an ephemeral pair.
fn retirar_aquisicao_da_troca_propria<S>(
    sessao: Option<&mut S>,
    sala: &Room,
    retirar: impl FnOnce(&mut S) -> Option<RoomAcquisition>,
) -> RoomAcquisition {
    sessao
        .and_then(retirar)
        .unwrap_or_else(|| RoomAcquisition::ephemeral(sala.clone()))
}

/// Drops the replaced session before the new capture becomes the owner's
/// live handler: `Session::drop` closes its hub gate (the same shared
/// `media_gate`), so installing the capture first would leave the room
/// refusing new LAN/MQTT connections until renewal.
fn finalizar_captura_estagiada<S>(anterior: Option<S>, instalar: impl FnOnce()) {
    drop(anterior);
    instalar();
}

fn remover_sessao_em<S>(sessoes: &mut Vec<S>, ids: &mut Vec<u64>, i: usize) -> Option<S> {
    if i >= sessoes.len() {
        return None;
    }
    let removida = sessoes.remove(i);
    if i < ids.len() {
        ids.remove(i);
    }
    Some(removida)
}

fn mesma_webcam_da_troca(nova: Option<&Source>, ativa_antiga: Option<&Source>) -> bool {
    matches!((nova, ativa_antiga), (Some(nova), Some(antiga)) if nova == antiga)
}

fn validar_fontes_da_troca_com(
    screen: Option<&Source>,
    webcam: Option<&Source>,
    webcam_ja_aberta: Option<&Source>,
    mut tamanho_fonte: impl FnMut(&Source) -> Result<(u32, u32), String>,
) -> Result<(), String> {
    let webcam = if mesma_webcam_da_troca(webcam, webcam_ja_aberta) {
        None
    } else {
        webcam
    };
    for fonte in screen.into_iter().chain(webcam) {
        #[cfg(target_os = "linux")]
        if matches!(
            fonte,
            Source::Window { .. } | Source::Monitor { w: 0, .. } | Source::Monitor { h: 0, .. }
        ) {
            continue;
        }
        tamanho_fonte(fonte)?;
    }
    Ok(())
}

fn validar_fontes_da_troca(
    screen: Option<&Source>,
    webcam: Option<&Source>,
    webcam_ja_aberta: Option<&Source>,
) -> Result<(), String> {
    validar_fontes_da_troca_com(screen, webcam, webcam_ja_aberta, |fonte| {
        crate::capture::source_size(fonte).map_err(|e| format!("{e:#}"))
    })
}

fn iniciar_sessao_em<S, E>(
    sessoes: &mut Vec<S>,
    ids: &mut Vec<u64>,
    proximo_id: &mut u64,
    substituir_em: Option<usize>,
    inserir_em: Option<usize>,
    iniciar: impl FnOnce() -> Result<S, E>,
) -> Result<Option<S>, E> {
    let nova = iniciar()?;
    let id = proximo_id_sessao(proximo_id);
    if let Some(indice) = substituir_em.filter(|&i| i < sessoes.len()) {
        if indice < ids.len() {
            ids[indice] = id;
        } else {
            ids.resize(sessoes.len(), 0);
            ids[indice] = id;
        }
        return Ok(Some(std::mem::replace(&mut sessoes[indice], nova)));
    }
    if let Some(indice) = inserir_em.filter(|&i| i <= sessoes.len()) {
        let id_pos = indice.min(ids.len());
        ids.insert(id_pos, id);
        sessoes.insert(indice, nova);
    } else {
        ids.push(id);
        sessoes.push(nova);
    }
    Ok(None)
}

fn iniciar_sessao_em_troca<S, E>(
    sessoes: &mut Vec<S>,
    ids: &mut Vec<u64>,
    proximo_id: &mut u64,
    substituir_em: Option<usize>,
    pausar_webcam: bool,
    iniciar: impl FnOnce() -> Result<S, E>,
) -> Result<Option<S>, String>
where
    S: share::AlvoToggleWebcam,
    E: std::fmt::Display,
{
    let indice_antigo = substituir_em.filter(|&indice| indice < sessoes.len());
    let mut pausou_webcam = false;
    if pausar_webcam && let Some(indice) = indice_antigo {
        let sessao = &mut sessoes[indice];
        if sessao.webcam_ligada() {
            if let Err(e) = sessao.definir_webcam_ligada(false) {
                return Err(format!(
                    "Não foi possível pausar a webcam da sessão atual para a troca: {e:#}"
                ));
            }
            pausou_webcam = true;
        }
    }
    let resultado = iniciar_sessao_em(sessoes, ids, proximo_id, substituir_em, None, iniciar)
        .map_err(|e| format!("{e:#}"));
    match resultado {
        Ok(antiga) => Ok(antiga),
        Err(err_inicio) => {
            if pausou_webcam
                && let Some(indice) = indice_antigo
                && let Err(err_restore) = sessoes[indice].definir_webcam_ligada(true)
            {
                return Err(format!(
                    "{err_inicio}; falha ao restaurar a webcam da sessão anterior: {err_restore:#}"
                ));
            }
            Err(err_inicio)
        }
    }
}

/// Weighted upload allocation across active shares (proportional to connected viewers).
pub(crate) fn split_upload_shares(total: u32, counts: &[u32]) -> Vec<u32> {
    let n = counts.len().max(1) as u32;
    if total == 0 || counts.len() <= 1 {
        return vec![total; counts.len()];
    }
    let active_total: u64 = counts.iter().map(|&c| c as u64).sum();
    counts
        .iter()
        .map(|&cnt| {
            if active_total == 0 || cnt == 0 {
                total / n
            } else {
                ((total as u64 * cnt as u64) / active_total) as u32
            }
        })
        .collect()
}

impl App {
    pub fn new(cc: &eframe::CreationContext, watch_link: Option<String>) -> Self {
        fonts(&cc.egui_ctx);
        style(&cc.egui_ctx);
        let (tx, cmd_rx) = channel::<Cmd>();
        let ctx = cc.egui_ctx.clone();
        #[cfg(windows)]
        let activation = {
            let tx = tx.clone();
            let ctx = ctx.clone();
            match crate::platform::windows_activation::Listener::start(move |link| {
                let _ = tx.send(Cmd::Watch(link));
                ctx.request_repaint();
            }) {
                Ok(listener) => Some(listener),
                Err(e) => {
                    eprintln!("[ativação] canal local indisponível: {e}");
                    None
                }
            }
        };

        // Tray + menu (D10).
        let toggle_item = MenuItem::new("Iniciar transmissão", true, None);
        let open_item = MenuItem::new("Abrir instScreen", true, None);
        let quit_item = MenuItem::new("Sair", true, None);
        let menu = Menu::new();
        let _ = menu.append_items(&[
            &open_item,
            &toggle_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ]);
        let tray = TrayIconBuilder::new()
            .with_tooltip("instScreen — parado")
            .with_icon(tray_icon(false))
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .ok();
        let ids = (
            open_item.id().clone(),
            toggle_item.id().clone(),
            quit_item.id().clone(),
        );
        let (t1, c1) = (tx.clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let cmd = if e.id == ids.0 {
                Cmd::Show
            } else if e.id == ids.1 {
                Cmd::Toggle
            } else if e.id == ids.2 {
                Cmd::Quit
            } else {
                return;
            };
            let _ = t1.send(cmd);
            c1.request_repaint();
        })));
        let (t2, c2) = (tx.clone(), ctx.clone());
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
            | TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            } = e
            {
                let _ = t2.send(Cmd::Show);
                c2.request_repaint();
            }
        }));

        // Global hotkeys (D10 + Smart Game Share).
        // Windows only for now: `global-hotkey` is X11-only on Linux (Wave 1: GlobalShortcuts portal).
        #[cfg(windows)]
        let (manager, hotkey_status) = {
            let (t3, c3) = (tx, ctx);
            let hk_live = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
            let hk_game = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyG);
            let manager = GlobalHotKeyManager::new().ok();
            let hotkey_status = manager
                .as_ref()
                .map(|m| [m.register(hk_live).is_ok(), m.register(hk_game).is_ok()])
                .unwrap_or([false; 2]);
            let ids_hk = (hk_live.id(), hk_game.id());
            GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                if e.state != HotKeyState::Pressed {
                    return;
                }
                let cmd = if e.id == ids_hk.0 {
                    Cmd::Toggle
                } else if e.id == ids_hk.1 {
                    Cmd::SmartShare
                } else {
                    return;
                };
                let _ = t3.send(cmd);
                c3.request_repaint();
            }));
            (manager, hotkey_status)
        };
        #[cfg(not(windows))]
        let hotkey_status = [false; 2];
        let hotkey_ok = hotkey_status[0];

        let mut cfg = AppConfig::load();
        // Owner presence first (before any autostart/watch): an eligible GUI
        // holds the fixed-room lease and announces `Online` from here on; a
        // spectator launch or a busy lease makes this `None` and the app
        // behaves exactly as before. A failure here must not block startup —
        // shares then acquire their room at start time, as they always did.
        let owner = match crate::config::path() {
            Some(config_path) => {
                let brokers = cfg.brokers.clone();
                match OwnerPresence::enter(
                    &mut cfg,
                    &config_path,
                    RelayConfig { brokers },
                    watch_link.is_some(),
                ) {
                    Ok(owner) => owner,
                    Err(e) => {
                        eprintln!("[presença] sala fixa não anunciada: {e:#}");
                        None
                    }
                }
            }
            None => None,
        };
        let net_brokers_draft = cfg.brokers.join("\n");
        let net_stun_draft = cfg.stun_servers.join("\n");
        let nav = if watch_link.is_some() {
            Intencao::Assistir
        } else {
            Intencao::Inicio
        };
        let audio_included_apps = match &cfg.audio {
            AudioChoice::Apps(list) => list.clone(),
            AudioChoice::App(exe) => vec![exe.clone()],
            _ => match &cfg.audio_before_off {
                Some(AudioChoice::Apps(list)) => list.clone(),
                Some(AudioChoice::App(exe)) => vec![exe.clone()],
                _ => Vec::new(),
            },
        };
        let mut app = Self {
            #[cfg(target_os = "linux")]
            linux: None,
            #[cfg(target_os = "linux")]
            pending_share: None,
            #[cfg(windows)]
            _activation: activation,
            #[cfg(target_os = "linux")]
            repaint_ctx: cc.egui_ctx.clone(),
            gpu: None,
            cfg,
            owner,
            portal_do_seletor: false,
            sessions: vec![],
            session_sources: vec![],
            session_audios: vec![],
            session_audio_overrides: vec![],
            #[cfg(test)]
            test_config_path: None,
            #[cfg(test)]
            test_live_sessions: false,
            #[cfg(test)]
            test_portal_pending: false,
            cur: 0,
            adding_share: false,
            next_session_id: 1,
            session_ids: vec![],
            replacing_share: None,
            troca_retry_pendente: None,
            pending_new_link: None,
            error: None,
            monitors: vec![],
            thumbs: vec![],
            windows: vec![],
            webcams: vec![],
            apps: vec![],
            discord: false,
            active_audio_sessions: Vec::new(),
            active_audio_at: None,
            show_active_apps: false,
            adding_audio_app: false,
            custom_audio_app_draft: String::new(),
            audio_included_apps,
            audio_include_pending_selection: false,
            audio_legacy_fallback_seen: false,
            cmd_rx,
            tray,
            tray_live: false,
            toggle_item,
            #[cfg(windows)]
            _hotkeys: manager,
            hotkey_ok,
            hotkey_status,
            quitting: false,
            measuring: None,
            copied: None,
            hidden: false,
            idle_hidden: Arc::default(),
            nav,
            retorno_config: nav,
            settings_tab: SettingsTab::Profile,
            hist: VecDeque::with_capacity(60),
            hist_at: Instant::now(),
            watches: vec![],
            discovery: None,
            discovery_link: None,
            focus: 0,
            watch_layout: WatchLayout::Grid,
            spare_views: vec![],
            decode_budget: std::sync::Arc::new(crate::stats::SharedDecodeBudget::default()),
            self_view: VideoView::default(),
            webcam_preview: None,
            webcam_preview_link: None,
            webcam_preview_error: None,
            live_webcam_error: None,
            webcam_picker_tex: None,
            webcam_live_tex: None,
            adding: false,
            adding_focus: false,
            add_error: None,
            watch_link: watch_link.clone().unwrap_or_default(),
            join_link_draft: String::new(),
            captured_join_link: None,
            fullscreen: false,
            pip: false,
            show_stats: false,
            last_move: Instant::now(),
            toasts: vec![],
            devices: None,
            net_brokers_draft,
            net_stun_draft,
            net_dirty: false,
            update: Arc::default(),
            updating: None,
            update_err: None,
        };
        crate::audio::set_devices(&app.cfg.out_device);
        crate::stun::set_servers(app.cfg.stun_servers.clone());
        crate::update::cleanup();
        {
            let (slot, ctx) = (app.update.clone(), cc.egui_ctx.clone());
            std::thread::spawn(move || {
                loop {
                    if let Some(r) = crate::update::check() {
                        *slot.lock().unwrap() = Some(r);
                        ctx.request_repaint();
                    }
                    std::thread::sleep(Duration::from_secs(30 * 60));
                }
            });
        }
        let idle = app.idle_hidden.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if idle.load(std::sync::atomic::Ordering::Relaxed) {
                    trim_working_set();
                    std::thread::sleep(Duration::from_secs(28));
                }
            }
        });
        app.refresh_sources(&cc.egui_ctx);
        if std::env::var_os("INSTSCREEN_AUTOSTART").is_some() {
            app.start();
        }
        if watch_link.is_some() && !app.cfg.viewer_name.trim().is_empty() {
            app.start_watch(&cc.egui_ctx);
        }
        app
    }

    /// Minimal in-memory App for UI-flow tests: no tray, no broker and no
    /// background worker besides the channels the real constructor owns.
    /// Needed because `App::new` always starts tray/update threads and
    /// profile side effects; there is no inert production constructor.
    #[cfg(test)]
    pub(super) fn test_fixture() -> Self {
        let (_tx, cmd_rx) = channel::<Cmd>();
        Self {
            #[cfg(target_os = "linux")]
            linux: None,
            #[cfg(target_os = "linux")]
            pending_share: None,
            #[cfg(windows)]
            _activation: None,
            #[cfg(target_os = "linux")]
            repaint_ctx: egui::Context::default(),
            gpu: None,
            cfg: AppConfig::default(),
            owner: None,
            portal_do_seletor: false,
            sessions: vec![],
            session_sources: vec![],
            session_audios: vec![],
            session_audio_overrides: vec![],
            #[cfg(test)]
            test_config_path: None,
            #[cfg(test)]
            test_live_sessions: false,
            #[cfg(test)]
            test_portal_pending: false,
            cur: 0,
            adding_share: false,
            next_session_id: 1,
            session_ids: vec![],
            replacing_share: None,
            troca_retry_pendente: None,
            pending_new_link: None,
            error: None,
            monitors: vec![],
            thumbs: vec![],
            windows: vec![],
            webcams: vec![],
            apps: vec![],
            discord: false,
            active_audio_sessions: Vec::new(),
            active_audio_at: None,
            show_active_apps: false,
            adding_audio_app: false,
            custom_audio_app_draft: String::new(),
            audio_included_apps: Vec::new(),
            audio_include_pending_selection: false,
            audio_legacy_fallback_seen: false,
            cmd_rx,
            tray: None,
            tray_live: false,
            toggle_item: MenuItem::new("Iniciar transmissão", true, None),
            #[cfg(windows)]
            _hotkeys: None,
            hotkey_ok: false,
            hotkey_status: [false; 2],
            quitting: false,
            measuring: None,
            copied: None,
            hidden: false,
            idle_hidden: Arc::default(),
            nav: Intencao::Inicio,
            retorno_config: Intencao::Inicio,
            settings_tab: SettingsTab::Profile,
            hist: VecDeque::with_capacity(60),
            hist_at: Instant::now(),
            watches: vec![],
            discovery: None,
            discovery_link: None,
            focus: 0,
            watch_layout: WatchLayout::Grid,
            spare_views: vec![],
            decode_budget: Arc::new(crate::stats::SharedDecodeBudget::default()),
            self_view: VideoView::default(),
            webcam_preview: None,
            webcam_preview_link: None,
            webcam_preview_error: None,
            live_webcam_error: None,
            webcam_picker_tex: None,
            webcam_live_tex: None,
            adding: false,
            adding_focus: false,
            add_error: None,
            watch_link: String::new(),
            join_link_draft: String::new(),
            captured_join_link: None,
            fullscreen: false,
            pip: false,
            show_stats: false,
            last_move: Instant::now(),
            toasts: vec![],
            devices: None,
            net_brokers_draft: String::new(),
            net_stun_draft: String::new(),
            net_dirty: false,
            update: Arc::default(),
            updating: None,
            update_err: None,
        }
    }

    /// Derives the active [`Tela`] from the navigation intent and the
    /// existing session/selection/presence/Phase/frame data. Reception state
    /// (and its locks) is consulted only when the intent is Assistir.
    pub(super) fn tela(&self) -> Tela {
        let tem_sessao = !self.sessions.is_empty();
        let escolhendo = self.adding_share || self.replacing_share.is_some();
        let estado = match self.nav {
            Intencao::Assistir => self.estado_assistir(),
            _ => EstadoAssistir::default(),
        };
        derivar_tela(self.nav, tem_sessao, escolhendo, estado)
    }

    /// Snapshot of the focused watch used by the router (no media state is
    /// copied or cached: Phase and delivered frame are read from `Watch`).
    fn estado_assistir(&self) -> EstadoAssistir {
        let origens = self.watches.len();
        let Some(s) = self.focused() else {
            return EstadoAssistir {
                origens,
                ..Default::default()
            };
        };
        // Phase only distinguishes Live / Ended / reconnecting-with-frame;
        // the displayed message text never drives the route.
        let (ao_vivo, encerrado) = match s.watch.phase() {
            Phase::Live => (true, false),
            Phase::Connecting(_) => (false, false),
            Phase::Ended { .. } => (false, true),
        };
        let quadro_entregue = s.watch.has_delivered_frame();
        let espera_dono = !ao_vivo && !encerrado && !quadro_entregue && self.espera_dono(s);
        EstadoAssistir {
            origens,
            ao_vivo,
            encerrado,
            quadro_entregue,
            espera_dono,
        }
    }

    /// True while this watch is waiting for the room owner to go live: the
    /// typed connection state says no transmitter, the presence decision says
    /// waiting, or the room discovery only has non-Live presence for the
    /// expected owner when no decision is available yet.
    fn espera_dono(&self, s: &Stream) -> bool {
        use crate::conexao::State as ConnectionState;
        use crate::relay::RoomDecision;
        // An attempt already in progress is fresher than a stale waiting
        // decision from the previous wait: Trying/Retrying (and Established)
        // take precedence over RoomDecision and discovery presence.
        match s.watch.connection_status().state {
            ConnectionState::Trying { .. }
            | ConnectionState::Retrying(_)
            | ConnectionState::Established => return false,
            ConnectionState::NoTransmitter => return true,
            ConnectionState::BeforeSdp => {}
        }
        match s.watch.presence_decision() {
            Some(RoomDecision::Waiting) => return true,
            Some(RoomDecision::Attempt | RoomDecision::Live) => return false,
            None => {}
        }
        if let (Some(disc), Some(link)) = (&self.discovery, &self.discovery_link)
            && s.watch.is_internet()
            && s.room_link == *link
        {
            let now = crate::platform::clock::now_secs();
            let mut reg = disc.registry.lock().unwrap();
            let origins = reg.origins(now);
            let live = match s.watch.target() {
                Some(t) if !t.owner => origins
                    .iter()
                    .any(|o| !o.owner && o.identity == t.identity && o.live),
                _ => origins.iter().any(|o| o.owner && o.live),
            };
            return !live;
        }
        false
    }

    /// True while the player owns the whole window (multi-origin priority or
    /// the live / last-frame reconnecting watch).
    #[cfg(test)]
    fn em_player(&self) -> bool {
        self.tela() == Tela::Assistindo
    }

    /// Hook for the share-flow task (3.1): explicit navigation to the source
    /// picker without adding any media/selection state here.
    #[allow(dead_code)]
    pub(super) fn escolher(&mut self) {
        self.nav = Intencao::Escolher;
    }

    /// Clears a pending TROCAR TELA context so a common start/leave never
    /// reuses the replaced share's room or preserved retry.
    fn limpar_contexto_troca(&mut self) {
        self.replacing_share = None;
        self.troca_retry_pendente = None;
    }

    /// True while the source picker (or an active add/swap selection) owns
    /// the navigation.
    fn no_seletor(&self) -> bool {
        self.nav == Intencao::Escolher || self.adding_share || self.replacing_share.is_some()
    }

    /// Leaves the source picker and drops every selection context, including
    /// an in-flight portal screen request.
    fn sair_do_seletor(&mut self) {
        self.adding_share = false;
        self.replacing_share = None;
        self.troca_retry_pendente = None;
        self.descartar_selecao_portal_pendente();
    }

    fn ir_para_aba(&mut self, destino: Intencao) {
        if self.no_seletor() {
            self.sair_do_seletor();
        } else {
            // Outside the selector a portal request may belong to a restart
            // ("Novo link") and must survive navigation.
            self.limpar_contexto_troca();
        }
        self.nav = destino;
    }

    /// Discards an in-flight portal screen selection when the selector is
    /// cancelled: only a request created by the selector is dropped, so a
    /// portal started outside it (e.g. "Novo link") survives entering and
    /// leaving the selector; a late portal answer must not open a new share
    /// afterwards only for the cancelled selection.
    fn descartar_selecao_portal_pendente(&mut self) {
        if !self.portal_do_seletor {
            return;
        }
        self.portal_do_seletor = false;
        #[cfg(target_os = "linux")]
        {
            self.pending_share = None;
            crate::capture::clear_portal_stream();
        }
        #[cfg(test)]
        {
            self.test_portal_pending = false;
        }
        self.captured_join_link = None;
    }

    /// Contextual back: closes Config to the destination it was opened from
    /// (or steps the source picker back to Inicio).
    pub(super) fn voltar(&mut self) {
        if self.replacing_share.is_none() {
            self.troca_retry_pendente = None;
        }
        match self.nav {
            Intencao::Config => self.nav = self.retorno_config,
            Intencao::Escolher | Intencao::Inicio | Intencao::Assistir => {
                if self.nav == Intencao::Escolher
                    || self.adding_share
                    || self.replacing_share.is_some()
                {
                    self.sair_do_seletor();
                    self.nav = Intencao::Inicio;
                }
            }
        }
    }

    pub(super) fn open_settings(&mut self, sub: SettingsTab) {
        if self.nav != Intencao::Config {
            let seletor_ativo = self.nav == Intencao::Escolher
                && (self.adding_share
                    || self.replacing_share.is_some()
                    || self.troca_retry_pendente.is_some()
                    || self.share_pending());
            self.retorno_config = if seletor_ativo {
                Intencao::Inicio
            } else {
                self.nav
            };
        }
        if self.no_seletor() {
            self.sair_do_seletor();
        } else {
            // Outside the selector a portal request may belong to a restart
            // ("Novo link") and must survive opening Config again.
            self.limpar_contexto_troca();
        }
        self.nav = Intencao::Config;
        self.settings_tab = sub;
        if sub == SettingsTab::Audio && self.devices.is_none() {
            self.refresh_audio_devices();
        }
        if sub == SettingsTab::ShortcutsNet && !self.net_dirty {
            self.net_brokers_draft = self.cfg.brokers.join("\n");
            self.net_stun_draft = self.cfg.stun_servers.join("\n");
        }
    }

    pub(super) fn refresh_audio_devices(&mut self) {
        self.devices = Some(crate::audio::endpoints(true));
    }

    pub(super) fn audio_app_controls_enabled(&self) -> bool {
        !matches!(self.cfg.audio, AudioChoice::Off) || self.audio_include_pending_selection
    }

    pub(super) fn refresh_active_audio_if_due(&mut self, ctx: &egui::Context) {
        let due = self
            .active_audio_at
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(2));
        if due {
            self.active_audio_at = Some(Instant::now());
            self.active_audio_sessions = crate::audio::active_audio_sessions();
        }
        ctx.request_repaint_after(Duration::from_secs(2));
    }

    pub(super) fn open_audio_settings(&mut self) {
        self.open_settings(SettingsTab::Audio);
        self.active_audio_at = None;
    }

    fn audio_rule_list(&self) -> &[String] {
        match self.cfg.audio_app_mode {
            AudioAppMode::Exclude => &self.cfg.audio_excluded_apps,
            AudioAppMode::Include => &self.audio_included_apps,
        }
    }

    fn audio_rule_list_mut(&mut self) -> &mut Vec<String> {
        match self.cfg.audio_app_mode {
            AudioAppMode::Exclude => &mut self.cfg.audio_excluded_apps,
            AudioAppMode::Include => &mut self.audio_included_apps,
        }
    }

    fn audio_rule_snapshot(&self) -> AudioRuleSnapshot {
        AudioRuleSnapshot::capture(&self.cfg, &self.audio_included_apps)
    }

    fn apply_audio_rule_list_change_with(
        &mut self,
        snapshot: AudioRuleSnapshot,
        ctx: Option<&egui::Context>,
    ) -> bool {
        let include_mode = self.cfg.audio_app_mode == AudioAppMode::Include;
        if include_mode
            && self.audio_include_pending_selection
            && matches!(self.cfg.audio, AudioChoice::Off)
            && !self.audio_included_apps.is_empty()
        {
            self.cfg.audio = AudioChoice::Apps(self.audio_included_apps.clone());
        }
        let ok = self.apply_audio_change_with(snapshot, ctx, true, true);
        if ok && include_mode {
            self.audio_include_pending_selection = self.audio_included_apps.is_empty();
        }
        ok
    }

    /// Literal membership of one executable in the active rule list: this is
    /// what capture actually filters, so active rows and warnings use it.
    pub(super) fn audio_app_is_listed(&self, exe: &str) -> bool {
        !is_instscreen(exe) && audio_rule_contains(self.audio_rule_list(), exe)
    }

    /// A call-app group key is on only when every canonical executable of the
    /// group is present literally in the active rule list.
    pub(super) fn audio_group_is_listed(&self, exes: &[&str]) -> bool {
        audio_rule_all_contain(self.audio_rule_list(), exes)
    }

    #[cfg(test)]
    pub(super) fn set_audio_app_listed(&mut self, exe: &str, listed: bool) {
        let _ = self.set_audio_app_listed_with(exe, listed, None);
    }

    pub(super) fn set_audio_app_listed_with(
        &mut self,
        exe: &str,
        listed: bool,
        ctx: Option<&egui::Context>,
    ) -> bool {
        if is_instscreen(exe) {
            return false;
        }
        let snapshot = self.audio_rule_snapshot();
        {
            let list = self.audio_rule_list_mut();
            if listed {
                audio_rule_add_literal(list, exe);
            } else {
                audio_rule_remove_literal(list, exe);
            }
        }
        self.apply_audio_rule_list_change_with(snapshot, ctx)
    }

    #[cfg(test)]
    pub(super) fn set_audio_app_group_listed(&mut self, exes: &[&str], listed: bool) {
        let _ = self.set_audio_app_group_listed_with(exes, listed, None);
    }

    pub(super) fn set_audio_app_group_listed_with(
        &mut self,
        exes: &[&str],
        listed: bool,
        ctx: Option<&egui::Context>,
    ) -> bool {
        if exes.is_empty() {
            return false;
        }
        let snapshot = self.audio_rule_snapshot();
        {
            let list = self.audio_rule_list_mut();
            if listed {
                audio_rule_add_group(list, exes);
            } else {
                audio_rule_remove_group(list, exes);
            }
        }
        self.apply_audio_rule_list_change_with(snapshot, ctx)
    }

    #[cfg(test)]
    pub(super) fn set_audio_app_mode(&mut self, mode: AudioAppMode) {
        let _ = self.set_audio_app_mode_with(mode, None);
    }

    pub(super) fn set_audio_app_mode_with(
        &mut self,
        mode: AudioAppMode,
        ctx: Option<&egui::Context>,
    ) -> bool {
        if self.cfg.audio_app_mode == mode {
            return false;
        }
        let snapshot = self.audio_rule_snapshot();
        if mode == AudioAppMode::Exclude {
            if self.audio_include_pending_selection {
                self.cfg.audio = AudioChoice::Auto;
                self.cfg.audio_before_off = None;
            } else if let AudioChoice::Apps(list) = &self.cfg.audio {
                self.audio_included_apps = list.clone();
            }
        }
        self.cfg.audio_app_mode = mode;
        let ok = self.apply_audio_change_with(snapshot, ctx, true, true);
        if ok {
            self.audio_include_pending_selection =
                mode == AudioAppMode::Include && self.audio_included_apps.is_empty();
        }
        ok
    }

    #[cfg(test)]
    pub(super) fn restore_default_audio_apps(&mut self) {
        let _ = self.restore_default_audio_apps_with(None);
    }

    pub(super) fn restore_default_audio_apps_with(&mut self, ctx: Option<&egui::Context>) -> bool {
        let snapshot = self.audio_rule_snapshot();
        self.cfg.restore_default_excluded_apps();
        self.audio_included_apps.clear();
        if self.audio_include_pending_selection {
            self.cfg.audio = AudioChoice::Auto;
            self.cfg.audio_before_off = None;
        }
        let ok = self.apply_audio_change_with(snapshot, ctx, true, true);
        if ok {
            self.audio_include_pending_selection = false;
        }
        ok
    }

    #[cfg(test)]
    pub(super) fn add_custom_audio_app(&mut self, name: &str) {
        let _ = self.add_custom_audio_app_with(name, None);
    }

    pub(super) fn add_custom_audio_app_with(
        &mut self,
        name: &str,
        ctx: Option<&egui::Context>,
    ) -> bool {
        let name = name.trim();
        if name.is_empty() || is_instscreen(name) {
            return false;
        }
        let snapshot = self.audio_rule_snapshot();
        audio_rule_add_literal(self.audio_rule_list_mut(), name);
        self.custom_audio_app_draft.clear();
        self.apply_audio_rule_list_change_with(snapshot, ctx)
    }

    pub(super) fn exclude_warned_audio_app(&mut self, exe: &str) {
        let _ = self.exclude_warned_audio_app_with(exe, None);
    }

    pub(super) fn exclude_warned_audio_app_with(
        &mut self,
        exe: &str,
        ctx: Option<&egui::Context>,
    ) -> bool {
        if is_instscreen(exe) {
            return false;
        }
        let snapshot = self.audio_rule_snapshot();
        let mode = self.cfg.audio_app_mode;
        {
            let list = self.audio_rule_list_mut();
            match mode {
                AudioAppMode::Exclude => audio_rule_add_literal(list, exe),
                AudioAppMode::Include => audio_rule_remove_literal(list, exe),
            }
        }
        self.apply_audio_rule_list_change_with(snapshot, ctx)
    }

    pub(super) fn set_audio_pc_enabled(&mut self, on: bool) {
        let _ = self.set_audio_pc_enabled_with(on, None);
    }

    pub(super) fn set_audio_pc_enabled_with(
        &mut self,
        on: bool,
        ctx: Option<&egui::Context>,
    ) -> bool {
        if on {
            if matches!(self.cfg.audio, AudioChoice::Off) {
                let snapshot = self.audio_rule_snapshot();
                let restored = self
                    .cfg
                    .audio_before_off
                    .clone()
                    .filter(|choice| !matches!(choice, AudioChoice::Off))
                    .unwrap_or_else(|| match self.cfg.audio_app_mode {
                        AudioAppMode::Exclude => AudioChoice::Auto,
                        AudioAppMode::Include => {
                            AudioChoice::Apps(self.audio_included_apps.clone())
                        }
                    });
                if self.cfg.audio_app_mode == AudioAppMode::Include
                    && matches!(&restored, AudioChoice::Apps(list) if list.is_empty())
                {
                    self.cfg.audio_before_off = None;
                    self.audio_include_pending_selection = true;
                    self.error = None;
                    if let Some(ctx) = ctx {
                        ctx.request_repaint();
                    }
                    return true;
                }
                if let AudioChoice::Apps(list) = &restored {
                    self.audio_included_apps = list.clone();
                }
                self.cfg.audio = restored;
                self.cfg.audio_before_off = None;
                let ok = self.apply_audio_change_with(snapshot, ctx, false, false);
                if ok {
                    self.audio_include_pending_selection = false;
                }
                ok
            } else {
                false
            }
        } else if !matches!(self.cfg.audio, AudioChoice::Off) {
            let snapshot = self.audio_rule_snapshot();
            if let AudioChoice::Apps(list) = &self.cfg.audio {
                self.audio_included_apps = list.clone();
            }
            self.cfg.audio_before_off = Some(self.cfg.audio.clone());
            self.cfg.audio = AudioChoice::Off;
            let ok = self.apply_audio_change_with(snapshot, ctx, false, false);
            if ok {
                self.audio_include_pending_selection = false;
            }
            ok
        } else if self.audio_include_pending_selection {
            self.audio_include_pending_selection = false;
            true
        } else {
            false
        }
    }

    fn audio_save_path(
        &self,
        ctx: Option<&egui::Context>,
    ) -> Result<Option<std::path::PathBuf>, String> {
        #[cfg(test)]
        {
            if let Some(ctx) = ctx
                && let Some(path) = settings::test_save_path(ctx)
            {
                return Ok(Some(path));
            }
            Ok(self.test_config_path.clone())
        }
        #[cfg(not(test))]
        {
            if let Some(ctx) = ctx {
                settings::settings_save_path(ctx)
                    .map(Some)
                    .ok_or_else(|| "caminho da configuração indisponível".to_string())
            } else {
                self.config_path()
                    .map(Some)
                    .ok_or_else(|| "caminho da configuração indisponível".to_string())
            }
        }
    }

    fn apply_audio_change_with(
        &mut self,
        snapshot: AudioRuleSnapshot,
        ctx: Option<&egui::Context>,
        sync_audio: bool,
        empty_include_falls_back_off: bool,
    ) -> bool {
        let save_path = self.audio_save_path(ctx);
        let session_modes: Vec<AudioMode> = self
            .sessions
            .iter()
            .map(|session| session.audio_mode().clone())
            .collect();
        let snapshot_was_silent = audio_choice_is_silent(&snapshot.audio);
        let restoring_from_off = snapshot_was_silent && !audio_choice_is_silent(&self.cfg.audio);
        let session_override_modes: Vec<Option<AudioChoice>> = (0..self.sessions.len())
            .map(|i| self.session_audio_overrides.get(i).cloned().flatten())
            .collect();
        let sessions = &mut self.sessions;
        let result = apply_audio_rule_apply(
            &mut self.cfg,
            &mut self.audio_included_apps,
            snapshot,
            AudioRuleApply {
                session_modes,
                session_override_modes: session_override_modes.clone(),
                restoring_from_off,
                sync_audio,
                empty_include_falls_back_off,
            },
            |cfg| match &save_path {
                Ok(Some(path)) => persist_audio_rule(cfg, path),
                Ok(None) => Ok(()),
                Err(e) => Err(e.clone()),
            },
            |i, mode| {
                sessions[i]
                    .reconfigure_audio(mode.clone())
                    .map_err(|e| format!("{e:#}"))
            },
        );
        match result {
            Ok(()) => {
                let master_off = matches!(self.cfg.audio, AudioChoice::Off);
                let restored_from_silent = restoring_from_off
                    || (snapshot_was_silent && !audio_choice_is_silent(&self.cfg.audio));
                let desired = if self.sessions.is_empty() {
                    None
                } else {
                    resolve_audio_from(&self.cfg).ok()
                };
                let updated: Vec<(usize, AudioChoice)> = self
                    .sessions
                    .iter()
                    .enumerate()
                    .filter_map(|(i, session)| {
                        let _ = desired.as_ref()?;
                        let override_choice =
                            session_override_modes.get(i).and_then(|mode| mode.as_ref());
                        let applies =
                            master_off || restored_from_silent || override_choice.is_none();
                        applies.then(|| (i, audio_choice_from_mode(session.audio_mode())))
                    })
                    .collect();
                for (i, choice) in updated {
                    if let Some(slot) = self.session_audios.get_mut(i) {
                        *slot = choice;
                    }
                }
                if let Some(ctx) = ctx {
                    if self.error.as_deref().is_some_and(|e| {
                        e.starts_with(settings::SAVE_ERROR_PREFIX)
                            || e.starts_with(AUDIO_APPLY_ERROR_PREFIX)
                    }) {
                        self.error = None;
                    }
                    settings::mark_saved(ctx);
                    ctx.request_repaint();
                }
                true
            }
            Err(e) => {
                let msg = if e.starts_with(settings::SAVE_ERROR_PREFIX) {
                    format!("{e} A regra anterior continua valendo.")
                } else {
                    format!("{AUDIO_APPLY_ERROR_PREFIX} A regra anterior continua valendo. ({e})")
                };
                eprintln!("[audio] reconfiguração ao vivo falhou: {msg}");
                self.error = Some(msg.clone());
                self.toasts.push((msg, Instant::now()));
                if let Some(ctx) = ctx {
                    settings::clear_saved_feedback(ctx);
                }
                false
            }
        }
    }

    pub(super) fn note_session_legacy_audio_fallback(&mut self, idx: usize) -> bool {
        let active = self
            .sessions
            .get(idx)
            .is_some_and(Session::is_audio_legacy_fallback);
        legacy_audio_warning_state(&mut self.audio_legacy_fallback_seen, active)
    }

    pub(super) fn any_session_legacy_audio_fallback(&mut self) -> bool {
        let active = self.sessions.iter().any(Session::is_audio_legacy_fallback);
        legacy_audio_warning_state(&mut self.audio_legacy_fallback_seen, active)
    }

    pub(super) fn refresh_sources(&mut self, ctx: &egui::Context) {
        self.monitors = capture::monitors();
        self.thumbs = self
            .monitors
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let Source::Monitor { name, w, h, .. } = m else {
                    return None;
                };
                let (px, tw, th) = capture::monitor_thumbnail(name, *w, *h, 360)?;
                Some(ctx.load_texture(
                    format!("mon{i}"),
                    egui::ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], &px),
                    egui::TextureOptions::LINEAR,
                ))
            })
            .collect();
        self.windows = capture::windows_list()
            .into_iter()
            .filter(|w| w.label() != TITLE)
            .collect();
        self.webcams = crate::webcam::list();
        #[cfg(windows)]
        {
            let mut apps: Vec<String> = audio::processes()
                .into_iter()
                .map(|(_, _, n)| n)
                .filter(|n| is_app_process(n))
                .collect();
            apps.sort_by_key(|a| a.to_lowercase());
            apps.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            self.apps = apps;
        }
        // Linux: apps that currently play audio (PipeWire streams), already sorted and distinct.
        #[cfg(target_os = "linux")]
        {
            self.apps = audio::audio_apps();
        }
        self.discord = audio::discord_pid().is_some();
    }

    pub(super) fn resolve_source(&self) -> Result<Source, String> {
        match &self.cfg.source {
            SourceChoice::Monitor(i) => self
                .monitors
                .get(*i)
                .or(self.monitors.first())
                .cloned()
                .ok_or("Nenhum monitor encontrado.".into()),
            #[cfg(target_os = "linux")]
            SourceChoice::Window(_) => Ok(capture::portal_window_source()),
            #[cfg(windows)]
            SourceChoice::Window(title) => capture::windows_list()
                .into_iter()
                .find(|w| matches!(w, Source::Window { title: t, .. } if t == title))
                .ok_or(format!("A janela \"{title}\" não está aberta.")),
            SourceChoice::Webcam(name) => self
                .webcams
                .iter()
                .find(|c| c.label() == *name)
                .or(self.webcams.first())
                .cloned()
                .ok_or("Nenhuma webcam encontrada.".into()),
        }
    }

    pub(super) fn resolve_audio(&self) -> Result<AudioMode, String> {
        resolve_audio_from(&self.cfg)
    }

    pub(super) fn resolve_start_audio(&self, has_screen: bool) -> Result<AudioMode, String> {
        if !has_screen {
            return Ok(AudioMode::Off);
        }
        if matches!(&self.cfg.audio, AudioChoice::Apps(list) if list.is_empty()) {
            return Ok(AudioMode::Off);
        }
        self.resolve_audio()
    }

    /// The quality to stream at: a preset, or its resolution with our own bitrate.
    pub(super) fn preset(&self) -> Preset {
        let p = Preset::ALL[self.cfg.preset].1;
        match self.cfg.custom_kbps {
            0 => p,
            k => Preset {
                kbps: k.clamp(500, 50_000),
                ..p
            },
        }
    }

    /// The configured accompanying webcam (etapa 3, 2.1), resolved
    /// by the persisted name against the connected cameras (falling
    /// back to the first, like a webcam-only pick). `None` when no
    /// accompaniment is configured or no camera is connected.
    pub(super) fn accompanying_webcam(&self) -> Option<Source> {
        let name = self.cfg.webcam.as_ref()?;
        self.webcams
            .iter()
            .find(|c| c.label() == *name)
            .or(self.webcams.first())
            .cloned()
    }

    /// Resolve the configured source into independent tracks
    /// (etapa 3, 2.1): a webcam pick is webcam-only; a screen pick
    /// gains the configured accompanying webcam, if any.
    pub(super) fn resolve_tracks(&self) -> Result<(Option<Source>, Option<Source>), String> {
        let source = self.resolve_source()?;
        Ok(self.split_tracks(source))
    }

    fn split_tracks(&self, source: Source) -> (Option<Source>, Option<Source>) {
        match source {
            Source::Webcam { .. } => (None, Some(source)),
            screen => (Some(screen), self.accompanying_webcam()),
        }
    }

    /// Starts one more share (the others keep going).
    pub(super) fn start(&mut self) {
        let (screen, webcam) = match self.resolve_tracks() {
            Ok(t) => t,
            Err(e) => return self.error = Some(e),
        };
        self.start_with_room_intent(screen, webcam, RoomIntent::Resolve);
    }

    /// Windows: starts right away. Linux: asks the portal first (without blocking the UI) and
    /// finishes in `poll_pending_share` once the user picked a screen.
    pub(super) fn start_with_source_audio(
        &mut self,
        source: Source,
        audio_override: Option<AudioChoice>,
    ) {
        // No room decision here: `Resolve` decides in `start_source_now`, when
        // the share really starts (on Linux, after the portal answers).
        let (screen, webcam) = self.split_tracks(source);
        self.start_with_room_intent_with_audio(screen, webcam, RoomIntent::Resolve, audio_override);
    }

    pub(super) fn start_with_room_intent(
        &mut self,
        screen: Option<Source>,
        webcam: Option<Source>,
        intent: RoomIntent,
    ) {
        self.start_with_room_intent_with_audio(screen, webcam, intent, None);
    }

    fn start_with_room_intent_with_audio(
        &mut self,
        screen: Option<Source>,
        webcam: Option<Source>,
        intent: RoomIntent,
        audio_override: Option<AudioChoice>,
    ) {
        if self.nav != Intencao::Escolher {
            self.limpar_contexto_troca();
        }
        #[cfg(target_os = "linux")]
        let can_capture_click = self.pending_share.is_none();
        #[cfg(not(target_os = "linux"))]
        let can_capture_click = true;
        if can_capture_click {
            if intent.consome_convite() {
                let link = self.join_link_draft.trim();
                self.captured_join_link = Some((!link.is_empty()).then(|| link.to_string()));
            } else if matches!(intent, RoomIntent::Exact(_)) {
                self.captured_join_link = None;
            }
        }
        // On Linux the portal may take over the start (the intent — including
        // a transferred fixed-room possession — then waits inside the pending
        // share) or hand it straight back for a synchronous start. A
        // webcam-only share has no screen to ask the portal for and
        // starts synchronously; with a screen, the accompanying
        // webcam waits inside the pending share (etapa 3, 2.1).
        #[cfg(target_os = "linux")]
        match &screen {
            Some(source) => {
                let estava_pendente = self.pending_share.is_some();
                let origem_seletor = self.no_seletor();
                if let Some(intent) =
                    self.begin_portal_share(source, intent, webcam.clone(), audio_override.clone())
                {
                    self.start_source_now_with_audio(screen, webcam, intent, audio_override);
                } else if !estava_pendente && self.pending_share.is_some() {
                    self.portal_do_seletor = origem_seletor;
                }
            }
            None => self.start_source_now_with_audio(screen, webcam, intent, audio_override),
        }
        #[cfg(not(target_os = "linux"))]
        self.start_source_now_with_audio(screen, webcam, intent, audio_override);
    }

    fn config_path(&self) -> Option<std::path::PathBuf> {
        #[cfg(test)]
        if let Some(p) = &self.test_config_path {
            return Some(p.clone());
        }
        crate::config::path()
    }

    fn save_config(&self) {
        if let Some(p) = self.config_path() {
            self.cfg.save_to(&p);
        } else {
            self.cfg.save();
        }
    }

    /// Builds the joiner acquisition for the share screen's draft invite:
    /// the linked room, its owner-key anchor and this installation's
    /// transmitter identity key (ensured in the local config).
    fn join_acquisition_for_link(&mut self, link: String) -> Result<RoomAcquisition, String> {
        let (room, anchor) = crate::relay::parse_join_link(&link).map_err(|e| format!("{e:#}"))?;
        let Some(config_path) = self.config_path() else {
            return Err(
                "Não foi possível salvar a identidade deste transmissor. A transmissão não começou."
                    .to_string(),
            );
        };
        let identity_key_hex = self
            .cfg
            .ensure_transmitter_signing_key_at(&config_path)
            .map_err(|e| {
                format!(
                    "Não foi possível salvar a identidade deste transmissor. A transmissão não começou. ({e:#})"
                )
            })?;
        Ok(RoomAcquisition::joining(
            room,
            anchor,
            identity_key_hex,
            link,
        ))
    }

    /// Fixed lease holder without an owner publisher: ensure the persisted
    /// owner key so this session's own relay arbitrates and signs the room.
    fn preparar_aquisicao_fixa_sem_dono(&mut self, acquisition: &mut RoomAcquisition) {
        if acquisition.is_fixed()
            && let Some(p) = self.config_path()
        {
            match self.cfg.ensure_owner_signing_key_at(&p) {
                Ok(_) => {
                    if let Some(hex) = self.cfg.owner_signing_key.clone() {
                        acquisition.set_admission_signer_hex(hex);
                    }
                }
                Err(e) => eprintln!("[admissão] chave do dono indisponível: {e:#}"),
            }
        }
    }

    fn acquisition_de_retry_troca(
        &mut self,
        pendente: &RetryTrocaPropria,
    ) -> Result<RoomAcquisition, String> {
        if let Some(link) = pendente.join_link.clone() {
            return self.join_acquisition_for_link(link);
        }
        if pendente.sala_fixa {
            let adquirida = match self.config_path() {
                Some(path) => self.cfg.acquire_room_for_share_at(&path),
                None => self.cfg.acquire_room_for_share(),
            };
            match adquirida {
                Ok(mut acquisition)
                    if acquisition.is_fixed() && acquisition.room == pendente.room =>
                {
                    if let Some(path) = self.config_path()
                        && let Err(e) = self.cfg.ensure_owner_signing_key_at(&path)
                    {
                        return Err(format!(
                            "Não foi possível garantir a chave do dono da sala fixa. A transmissão não começou. ({e:#})"
                        ));
                    }
                    let Some(hex) = self.cfg.owner_signing_key.clone() else {
                        return Err(
                            "Não foi possível garantir a chave do dono da sala fixa. A transmissão não começou."
                                .to_string(),
                        );
                    };
                    acquisition.set_admission_signer_hex(hex);
                    return Ok(acquisition);
                }
                Ok(_) => {
                    return Err(
                        "A sala fixa não pertence mais a esta instância ou foi rotacionada; a transmissão não começou sem a posse e a assinatura da sala fixa."
                            .to_string(),
                    );
                }
                Err(e) => {
                    return Err(format!(
                        "Não foi possível salvar a sala fixa. A transmissão não começou. ({e:#})"
                    ));
                }
            }
        }
        Ok(RoomAcquisition::ephemeral(pendente.room.clone()))
    }

    #[cfg(target_os = "linux")]
    fn source_returned_by_portal(
        &self,
        requested: &Source,
        stream: &crate::portal::PortalStream,
    ) -> Source {
        self.source_returned_by_portal_with_hypr(
            requested,
            stream,
            &crate::capture::cached_monitors(),
        )
    }

    #[cfg(target_os = "linux")]
    fn source_returned_by_portal_with_hypr(
        &self,
        requested: &Source,
        stream: &crate::portal::PortalStream,
        hypr_monitors: &[crate::capture::HyprMonitor],
    ) -> Source {
        use crate::portal::PortalKind;
        let kind = stream.kind.unwrap_or(match requested {
            Source::Window { .. } => PortalKind::Window,
            _ => PortalKind::Monitor,
        });
        if kind == PortalKind::Window {
            return match requested {
                Source::Window { .. } => requested.clone(),
                _ => crate::capture::portal_window_source(),
            };
        }
        if let Some(token) = stream.restore_token.as_deref().filter(|t| !t.is_empty())
            && let Some(actual_key) = self
                .cfg
                .screencast_tokens
                .iter()
                .find_map(|(key, value)| (value.as_str() == token).then_some(key.as_str()))
            && let Some(source) = self.monitors.iter().find(|source| match source {
                Source::Monitor { name, .. } => crate::capture::monitor_key(name) == actual_key,
                _ => false,
            })
        {
            return source.clone();
        }
        if let Some(monitor) =
            crate::capture::match_monitor(stream.position, stream.size, hypr_monitors)
        {
            let actual_key = crate::capture::monitor_key(&monitor.name);
            if let Some(source) = self.monitors.iter().find(|source| match source {
                Source::Monitor { name, .. } => crate::capture::monitor_key(name) == actual_key,
                _ => false,
            }) {
                return source.clone();
            }
        }
        if let Some((sw, sh)) = stream.size {
            let matches_size = |source: &Source| match source {
                Source::Monitor { w, h, .. } => {
                    let near = |a: u32, b: u32| a.abs_diff(b) <= 1;
                    (near(*w, sw) && near(*h, sh)) || (near(*w, sh) && near(*h, sw))
                }
                _ => false,
            };
            let candidates: Vec<&Source> =
                self.monitors.iter().filter(|s| matches_size(s)).collect();
            if candidates.len() == 1 {
                return candidates[0].clone();
            }
            if matches!(requested, Source::Monitor { .. }) && matches_size(requested) {
                return requested.clone();
            }
            if let Some(first) = candidates.first() {
                return (*first).clone();
            }
        }
        requested.clone()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn start_source_now(
        &mut self,
        screen: Option<Source>,
        webcam: Option<Source>,
        intent: RoomIntent,
    ) {
        self.start_source_now_with_audio(screen, webcam, intent, None);
    }

    pub(super) fn start_source_now_with_audio(
        &mut self,
        screen: Option<Source>,
        webcam: Option<Source>,
        mut intent: RoomIntent,
        audio_override: Option<AudioChoice>,
    ) {
        self.error = None;
        // A swap context belongs only to the TROCAR TELA picker. A common
        // start outside it (tab change, global shortcut, invite activation,
        // or a portal answer after leaving) must not inherit it.
        if self.nav != Intencao::Escolher {
            self.limpar_contexto_troca();
        }
        #[allow(unused_mut)]
        let mut screen = screen;
        #[cfg(target_os = "linux")]
        if let Some(stream) = crate::capture::take_portal_stream() {
            if let Some(requested) = screen.as_ref() {
                let actual = self.source_returned_by_portal(requested, &stream);
                screen = Some(actual);
            }
            crate::capture::stash_portal_stream(stream);
        }
        // TROCAR TELA: the picker opened over an existing share replaces
        // that share in place. The target is stored by its unique session id,
        // so resolve its current position at confirmation (another share may
        // have stopped meanwhile and two shares may share the same room); a
        // vanished target clears the swap without stopping any other share.
        // Validation/start failures keep the pending swap for a retry in the
        // same picker.
        let tentativa_troca = self.replacing_share.is_some();
        let plano_troca = planejar_troca(
            &mut self.replacing_share,
            &self.session_ids,
            &mut self.troca_retry_pendente,
        );
        let retry_troca = match &plano_troca {
            PlanoTroca::Retry(pendente) => Some(pendente.clone()),
            PlanoTroca::Viva { .. } | PlanoTroca::Nenhuma => None,
        };
        let alvo_troca = match &plano_troca {
            PlanoTroca::Viva { indice } => self
                .sessions
                .get(*indice)
                .map(|s| (*indice, s.room.clone())),
            PlanoTroca::Retry(_) | PlanoTroca::Nenhuma => None,
        };
        if tentativa_troca && alvo_troca.is_none() && retry_troca.is_none() {
            self.replacing_share = None;
        }
        let substituindo = alvo_troca.is_some();
        let retomando = retry_troca.is_some();
        // A draft invite in the share screen turns this start into a
        // joiner start: no fixed-room lease is taken and no media flows
        // until the room owner's signed grant arrives. Use the invite
        // captured when start was clicked, not edits made during a portal
        // picker wait; direct callers without a snapshot still read the draft.
        // During TROCAR TELA the replaced session's room always wins, and
        // rotations/exact starts never consume any invite.
        let link = convite_para_inicio(
            &intent,
            tentativa_troca,
            &mut self.captured_join_link,
            &self.join_link_draft,
        );
        if let Some(link) = link {
            match self.join_acquisition_for_link(link.clone()) {
                Ok(acquisition) => {
                    if self.join_link_draft.trim() == link {
                        self.join_link_draft.clear();
                    }
                    intent = RoomIntent::Exact(acquisition);
                }
                Err(e) => return self.error = Some(e),
            }
        }
        if self.gpu.is_none() {
            match Gpu::new() {
                Ok(g) => self.gpu = Some(Arc::new(g)),
                Err(e) => {
                    return self.error = Some(format!("Sem GPU compatível com D3D11: {e:#}"));
                }
            }
        }
        let gpu = self.gpu.clone().unwrap();
        let audio_choice = audio_override
            .clone()
            .unwrap_or_else(|| self.cfg.audio.clone());
        let plan = match audio_override.as_ref() {
            Some(choice) => plan_start_audio(&self.cfg, screen.is_some(), Some(choice), app_audio),
            None => self
                .resolve_start_audio(screen.is_some())
                .map(|mode| StartAudioPlan {
                    mode,
                    session_override: None,
                }),
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(e) => return self.error = Some(e),
        };
        let audio = plan.mode;
        let session_override_mode = plan.session_override;
        let session_audio_choice = if audio_override.is_some() && matches!(audio, AudioMode::Off) {
            AudioChoice::Off
        } else {
            audio_choice.clone()
        };
        let webcam_antiga_ativa = alvo_troca.as_ref().and_then(|(indice, _)| {
            let antiga = self.sessions.get(*indice)?;
            antiga
                .webcam_enabled()
                .then(|| {
                    self.session_sources
                        .get(*indice)
                        .and_then(|(_, webcam)| webcam.clone())
                })
                .flatten()
        });
        let mesma_webcam_antiga =
            mesma_webcam_da_troca(webcam.as_ref(), webcam_antiga_ativa.as_ref());
        // TROCAR TELA validates the new sources before touching the live
        // session (a closed window, disconnected camera or invalid audio must
        // leave the current share, invite and viewers untouched).
        if (substituindo || retomando)
            && let Err(e) = validar_fontes_da_troca(
                screen.as_ref(),
                webcam.as_ref(),
                webcam.as_ref().filter(|_| mesma_webcam_antiga),
            )
        {
            self.error = Some(e);
            return;
        }
        // The acquisition is decided now, at the moment the share really
        // starts (on Linux, after the portal answers): `Resolve` takes the
        // fixed-room lease when free — live ephemeral sessions hold no lease
        // and never block it — or an ephemeral pair when another instance
        // holds the fixed room. `Exact` moves in the acquisition a confirmed
        // rotation already holds (or a fresh ephemeral one). Either way the
        // handle travels into the session and releases the lease only when
        // that session is torn down or this start fails.
        let (acquisition, room, via_owner) = if let Some(pendente) = retry_troca.as_ref() {
            match self.acquisition_de_retry_troca(pendente) {
                Ok(acquisition) => {
                    let room = acquisition.room.clone();
                    (Some(acquisition), room, false)
                }
                Err(e) => return self.error = Some(e),
            }
        } else if let Some((indice, sala)) = alvo_troca.as_ref() {
            let (sala, via_owner) =
                sala_da_troca(sala, self.owner.as_ref().map(OwnerPresence::room));
            if via_owner {
                (None, sala, true)
            } else {
                // Keep the replaced session's room: carry its acquisition
                // (fixed lease, join seat or ephemeral) into the new one. The
                // swap happens only after every validation above passed; the
                // old session is stopped before Session::start below so its
                // LAN listener and any open camera are released first.
                let indice = *indice;
                let acquisition = retirar_aquisicao_da_troca_propria(
                    self.sessions.get_mut(indice),
                    &sala,
                    |sessao| sessao.room_acquisition.take(),
                );
                let room = acquisition.room.clone();
                (Some(acquisition), room, false)
            }
        } else {
            // Promotion: this GUI opened passive (watch link) or without the
            // lease, but the user is now really starting a share — try to become
            // the owner at this effective start (on Linux, after the portal
            // answered, since `Resolve` decides here) when the lease is free.
            // Opening passive alone never retries; a still-busy lease falls
            // through to the ephemeral resolution below, and a promoted owner
            // keeps announcing `Online` after the share stops.
            if intent.consome_convite()
                && self.owner.is_none()
                && let Some(config_path) = self.config_path()
            {
                let brokers = self.cfg.brokers.clone();
                match OwnerPresence::enter(
                    &mut self.cfg,
                    &config_path,
                    RelayConfig { brokers },
                    false,
                ) {
                    Ok(owner) => self.owner = owner,
                    Err(e) => {
                        eprintln!("[presença] promoção da sala fixa indisponível: {e:#}");
                    }
                }
            }
            // Fixed pair of the GUI owner: when this GUI holds the lease and no
            // live session is on the fixed pair yet, the share joins the owner's
            // publisher (lease stays with the owner; the session carries no
            // acquisition) instead of acquiring again — acquiring now would hand
            // out an ephemeral pair because the owner already holds the lease.
            // A second simultaneous share still resolves ephemerally, as before.
            let owner_room = if intent.decide_sala_fixa() {
                self.owner.as_ref().and_then(|owner| {
                    let room = owner.room().clone();
                    (!self.sessions.iter().any(|s| s.room == room)).then_some(room)
                })
            } else {
                None
            };
            match (intent, owner_room) {
                (_, Some(room)) => (None, room, true),
                (RoomIntent::Resolve | RoomIntent::Rotate, None) => {
                    match match self.config_path() {
                        Some(p) => self.cfg.acquire_room_for_share_at(&p),
                        None => self.cfg.acquire_room_for_share(),
                    } {
                        Ok(mut acquisition) => {
                            self.preparar_aquisicao_fixa_sem_dono(&mut acquisition);
                            let room = acquisition.room.clone();
                            (Some(acquisition), room, false)
                        }
                        Err(e) => {
                            return self.error = Some(format!(
                                "Não foi possível salvar a sala fixa. A transmissão não começou. ({e:#})"
                            ));
                        }
                    }
                }
                (RoomIntent::Exact(acquisition), None) => {
                    let room = acquisition.room.clone();
                    (Some(acquisition), room, false)
                }
            }
        };
        let prestaged = substituindo && via_owner;
        // A fixed capture start applies the saved brokers to the owner's
        // publisher (rebuilding it when they changed, or retrying after a
        // failed rotation startup) before anything is presented as ready.
        // During a staged TROCAR TELA the old session still borrows the
        // owner's publisher, so keep it alive and reuse its relay state; the
        // new session only replaces it after a successful start.
        let owner_connected = if via_owner {
            if prestaged {
                match self.owner.as_ref().and_then(OwnerPresence::relay_connected) {
                    Some(connected) => Some(connected),
                    None => {
                        return self.error = Some(
                            "A sala fixa está indisponível no momento. A transmissão não começou."
                                .to_string(),
                        );
                    }
                }
            } else {
                let brokers = self.cfg.brokers.clone();
                match self.owner.as_mut() {
                    Some(owner) => match owner.ensure_publisher(brokers) {
                        Ok(connected) => Some(connected),
                        Err(e) => {
                            return self.error = Some(format!(
                                "A sala fixa foi salva, mas seu publicador não pôde ser iniciado. A transmissão não começou. ({e:#})"
                            ));
                        }
                    },
                    None => {
                        return self.error = Some(
                            "A sala fixa está indisponível no momento. A transmissão não começou."
                                .to_string(),
                        );
                    }
                }
            }
        } else {
            None
        };
        // The owner's own slot is taken before any capture starts: a full
        // room (or restart quarantine) refuses here, with the session
        // never begun and the start action free to try again. A staged
        // replacement keeps the old capture's slot and handler until the new
        // session really starts, so it neither acquires a second lease nor
        // releases the existing one on failure.
        if via_owner && !prestaged {
            let preflight = match &self.owner {
                Some(owner) => owner.capture_preflight(),
                None => Err(
                    "A sala fixa está indisponível no momento. A transmissão não começou."
                        .to_string(),
                ),
            };
            if let Err(msg) = preflight {
                return self.error = Some(msg);
            }
        }
        let retry_info = (substituindo && !via_owner).then(|| {
            let alvo_id = self
                .replacing_share
                .expect("id da sessão substituída na troca direta");
            let indice = alvo_troca
                .as_ref()
                .map(|(indice, _)| *indice)
                .expect("índice da sessão substituída na troca direta");
            retry_da_troca_propria(alvo_id, indice, &room, acquisition.as_ref())
        });
        let cfg = SessionConfig {
            screen: screen.clone(),
            webcam: webcam.clone(),
            preset: self.preset(),
            audio,
            upload_kbps: (self.cfg.upload_mbps * 1000.0) as u32 / (self.sessions.len() as u32 + 1),
            max_peers: self.cfg.max_viewers,
            http_port: self.cfg.http_port,
            relay: Some(RelayConfig {
                brokers: self.cfg.brokers.clone(),
            }),
            stats_csv: std::env::var("INSTSCREEN_STATS_CSV").ok(),
            cursor: self.cfg.cursor,
            room,
            room_acquisition: acquisition,
        };
        self.save_config();
        let indice_troca = alvo_troca
            .as_ref()
            .map(|(indice, _)| *indice)
            .or_else(|| retry_troca.as_ref().map(|pendente| pendente.indice));
        let troca_sem_dono = (substituindo && !via_owner) || retomando;
        // Owner replacements stay staged: the owner holds the lease and the
        // publisher, so the old session stays alive until Session::start
        // succeeds and `finalizar_captura_estagiada` swaps the owner's handler.
        // Without the owner (`!via_owner`) the old session owns its lease and
        // LAN port 8787: validations already passed, so stop it now (freeing
        // the port and camera) and insert the new session in the same slot.
        let substituir_em = if prestaged { indice_troca } else { None };
        let inserir_em = if troca_sem_dono { indice_troca } else { None };
        if substituindo && let Some(indice) = indice_troca.filter(|_| troca_sem_dono) {
            self.stop_share(indice);
        }
        let pausar_webcam = prestaged && mesma_webcam_antiga;
        // A fixed-pair session of the owner starts no relay of its own: only
        // after it comes up do we install its handler on the owner's
        // publisher (which flips the announcement to `Live`). The helper
        // leaves the previous session untouched when starting fails.
        let started: Result<Option<Session>, String> = {
            let gate = self.owner.as_ref().and_then(OwnerPresence::media_gate);
            let iniciar = move || match owner_connected {
                Some(connected) => {
                    let gate =
                        gate.unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
                    Session::start_via_owner_relay(gpu, cfg, connected, gate)
                }
                None => Session::start(gpu, cfg),
            };
            if let Some(indice) = inserir_em {
                iniciar_sessao_em(
                    &mut self.sessions,
                    &mut self.session_ids,
                    &mut self.next_session_id,
                    None,
                    Some(indice),
                    iniciar,
                )
                .map_err(|e| format!("{e:#}"))
            } else {
                iniciar_sessao_em_troca(
                    &mut self.sessions,
                    &mut self.session_ids,
                    &mut self.next_session_id,
                    substituir_em,
                    pausar_webcam,
                    iniciar,
                )
            }
        };
        let started =
            finalizar_inicio_troca_propria(started, &mut self.troca_retry_pendente, retry_info);
        match started {
            Ok(antiga) => {
                let substituiu = substituir_em.is_some() && antiga.is_some();
                let indice = if substituiu {
                    substituir_em.expect("índice da substituição")
                } else if let Some(indice) = inserir_em {
                    indice
                } else {
                    self.sessions.len().saturating_sub(1)
                };
                if via_owner
                    && let Some(owner) = &self.owner
                    && let Some(link) = owner.invite_link(&self.sessions[indice].room)
                {
                    self.sessions[indice].internet_link = Some(link);
                }
                eprintln!(
                    "[live] internet: {:?} lan: {:?}",
                    self.sessions[indice].internet_link.as_deref().map(redact),
                    self.sessions[indice]
                        .lan_links
                        .iter()
                        .map(|l| redact(l))
                        .collect::<Vec<_>>()
                );
                let handler = via_owner.then(|| {
                    let (hub, token) = (
                        self.sessions[indice].hub.clone(),
                        self.sessions[indice].room.token.clone(),
                    );
                    Arc::new(move |body: &str| {
                        crate::signal::handle_offer(
                            &hub,
                            &token,
                            body,
                            crate::rtc::OfferRoute::Mqtt,
                        )
                    })
                });
                self.sessions[indice]
                    .hub
                    .set_private(self.cfg.private_stream);
                if substituiu {
                    if let Some(slot) = self.session_sources.get_mut(indice) {
                        *slot = (screen, webcam);
                    } else {
                        self.session_sources.push((screen, webcam));
                    }
                    if let Some(slot) = self.session_audios.get_mut(indice) {
                        *slot = session_audio_choice;
                    } else {
                        self.session_audios.push(session_audio_choice);
                    }
                    if let Some(slot) = self.session_audio_overrides.get_mut(indice) {
                        *slot = session_override_mode;
                    } else {
                        self.session_audio_overrides.push(session_override_mode);
                    }
                    self.self_view.clear();
                } else if let Some(indice) = inserir_em {
                    let pos = indice.min(self.session_sources.len());
                    self.session_sources.insert(pos, (screen, webcam));
                    let pos = indice.min(self.session_audios.len());
                    self.session_audios.insert(pos, session_audio_choice);
                    let pos = indice.min(self.session_audio_overrides.len());
                    self.session_audio_overrides
                        .insert(pos, session_override_mode);
                    self.self_view.clear();
                } else {
                    self.session_sources.push((screen, webcam));
                    self.session_audios.push(session_audio_choice);
                    self.session_audio_overrides.push(session_override_mode);
                }
                self.hist.clear();
                self.show_share(indice);
                self.split_upload();
                self.adding_share = false;
                self.replacing_share = None;
                if self.nav != Intencao::Assistir {
                    self.nav = Intencao::Inicio;
                }
                let owner = self.owner.as_ref();
                let hub = via_owner.then(|| self.sessions[indice].hub.clone());
                finalizar_captura_estagiada(antiga, || {
                    if let (Some(owner), Some(handler), Some(hub)) = (owner, handler, hub) {
                        owner.capture_started_with_hub(handler, hub);
                    }
                });
            }
            Err(e) => {
                if via_owner
                    && !prestaged
                    && let Some(owner) = &self.owner
                {
                    owner.capture_stopped();
                }
                self.error = Some(e);
            }
        }
    }

    /// True when share `i` holds the fixed room under its lease — real
    /// possession carried by the session acquisition, never a comparison
    /// against the persisted pair snapshot in `cfg` (another instance may
    /// have rotated it since this `AppConfig` was loaded).
    fn session_is_fixed(&self, i: usize) -> bool {
        self.sessions.get(i).is_some_and(|s| s.is_fixed_room())
    }

    /// Confirmed "Novo link" for the share identified by `target` (the room pair
    /// captured when its dialog opened, regardless of the tab now shown).
    /// A fixed share rotates the persisted pair first: if saving fails, the
    /// session and the previous pair stay untouched. Only then is the old
    /// session stopped (revoking the old invite) and restarted with the new
    /// pair; if that restart fails, the new pair remains the fixed one. An
    /// additional share restarts with a fresh ephemeral pair, leaving the
    /// fixed pair (and the old secret) exactly as they were.
    pub(super) fn rotate_link_for(&mut self, target: &Room) {
        self.limpar_contexto_troca();
        // Refuse the confirmed rotation before persisting a new pair or
        // stopping the target session: on Linux a portal request already
        // pending would swallow the restart below (`begin_portal_share`
        // ignores a second start), leaving the new pair saved (fixed share)
        // or the session stopped with no replacement (ephemeral share). The
        // current session, pair and invite stay valid; once the user finishes
        // or cancels that other selection, "Novo link" can be tried again.
        if self.share_pending() {
            self.error = Some(
                "Há outra seleção de tela aberta no seletor do sistema. Conclua ou cancele aquela seleção e tente Novo link de novo; o convite atual continua valendo."
                    .to_string(),
            );
            return;
        }
        let Some(i) = self.sessions.iter().position(|s| &s.room == target) else {
            return;
        };
        let Some((screen, webcam)) = self.session_sources.get(i).cloned() else {
            return;
        };
        let (screen, webcam) = crate::app::share::fontes_para_novo_link(
            screen,
            webcam,
            self.sessions.get(i).is_some_and(Session::webcam_enabled),
        );
        // Fixed share of the GUI owner: rotate under the owner's lease — the
        // new pair is persisted first, the old publisher retired (sealed
        // offline on the old pair's topic) and the new pair announced
        // `Online` on its distinct topic, all before the session stops. The
        // restart below then resolves to the owner's new room and installs
        // its handler there (through the portal wait, including a cancelled
        // picker, the new pair stays `Online` under the owner's lease).
        if self
            .owner
            .as_ref()
            .is_some_and(|owner| owner.room() == target)
        {
            // The publisher this rotation builds uses the saved broker
            // preference; recording it now does not disturb the live one.
            let rotation = if let Some(owner) = self.owner.as_mut() {
                owner.prefer_brokers(self.cfg.brokers.clone());
                owner.rotate(&mut self.cfg)
            } else {
                Ok(())
            };
            if let Err(e) = rotation {
                if self
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner.room() == target)
                {
                    // Persistence failed: old pair, publisher, session and
                    // invite all stay exactly as they were.
                    self.error = Some(format!(
                        "Não foi possível salvar o novo link. O convite atual continua valendo. ({e:#})"
                    ));
                    return;
                }
                // The new pair was persisted but its publisher failed to come
                // up: the old invite is already revoked, so the old session
                // must come down instead of presenting it as still valid.
                // Lease and new pair stay with the owner; the next fixed
                // start retries the publisher before offering the invite.
                self.stop_share(i);
                self.error = Some(format!(
                    "O novo link foi salvo, mas seu publicador falhou ao iniciar. O link anterior foi revogado; tente compartilhar novamente. ({e:#})"
                ));
                return;
            }
            self.stop_share(i);
            self.start_with_room_intent(screen, webcam, RoomIntent::Rotate);
            return;
        }
        // Take the target session's acquisition out first: for the fixed
        // share, rotate under its live lease (persisting the new pair before
        // anything stops) and keep holding the same handle in this local
        // across teardown and the portal wait, so possession transfers to
        // the next session with no gap. A failed rotation puts the handle
        // back and leaves the session and its invite untouched. An
        // additional (ephemeral) share just gets a fresh ephemeral pair.
        let fixed_holder = if self.session_is_fixed(i) {
            self.sessions
                .get_mut(i)
                .and_then(|s| s.room_acquisition.take())
                .filter(|a| a.is_fixed())
        } else {
            None
        };
        let acquisition = match fixed_holder {
            Some(mut holder) => match holder.rotate(&mut self.cfg) {
                Ok(()) => holder,
                Err(e) => {
                    if let Some(s) = self.sessions.get_mut(i) {
                        s.room_acquisition = Some(holder);
                    }
                    self.error = Some(format!(
                        "Não foi possível salvar o novo link. O convite atual continua valendo. ({e:#})"
                    ));
                    return;
                }
            },
            None => {
                // Ephemeral share (or a session started without an
                // acquisition): drop any lease-less handle it carried and
                // restart on a fresh ephemeral pair, leaving the fixed pair
                // — and its secret — exactly as they were.
                if let Some(s) = self.sessions.get_mut(i) {
                    s.room_acquisition = None;
                }
                RoomAcquisition::ephemeral(Room::generate())
            }
        };
        self.stop_share(i);
        self.start_with_room_intent(screen, webcam, RoomIntent::Exact(acquisition));
    }

    /// 1-click Smart Game Share: grabs the active foreground window (+ process audio) and copies link.
    pub(super) fn start_smart_game(&mut self, ctx: &egui::Context) {
        self.start_smart_game_with_foreground(capture::foreground_window(), ctx);
    }

    fn start_smart_game_with_foreground(
        &mut self,
        foreground: Option<(Source, Option<String>)>,
        ctx: &egui::Context,
    ) {
        self.limpar_contexto_troca();
        let Some((src, exe)) = foreground else {
            self.start();
            #[cfg(target_os = "linux")]
            if self
                .defer_post(linux_ipc::PostStart::CopyLink {
                    toast: Some("Transmissão iniciada e link copiado!".into()),
                })
                .is_none()
            {
                return;
            }
            if let Some(link) = self
                .sessions
                .get(self.cur)
                .and_then(|s| s.internet_link.clone())
            {
                ctx.copy_text(link.clone());
                self.copied = Some((link, Instant::now()));
                self.toasts.push((
                    "Transmissão iniciada e link copiado!".into(),
                    Instant::now(),
                ));
            }
            return;
        };
        let label = src.label();
        let audio_override = exe.map(|exe_name| AudioChoice::Apps(vec![exe_name]));
        self.start_with_source_audio(src, audio_override);
        #[cfg(target_os = "linux")]
        if self
            .defer_post(linux_ipc::PostStart::CopyLink {
                toast: Some(format!("Transmitindo \"{label}\" · link copiado!")),
            })
            .is_none()
        {
            return;
        }
        if let Some(link) = self
            .sessions
            .get(self.cur)
            .and_then(|s| s.internet_link.clone())
        {
            ctx.copy_text(link.clone());
            self.copied = Some((link, Instant::now()));
            self.toasts.push((
                format!("Transmitindo \"{label}\" · link copiado!"),
                Instant::now(),
            ));
        }
    }

    pub(super) fn set_pip(&mut self, ctx: &egui::Context, on: bool) {
        if self.pip == on {
            return;
        }
        self.pip = on;
        if on {
            if self.fullscreen {
                self.fullscreen = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::AlwaysOnTop,
            ));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(540.0, 320.0)));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::Normal,
            ));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(1040.0, 680.0)));
        }
    }

    /// The shown share stops; the others keep going.
    pub(super) fn stop(&mut self) {
        if self.cur < self.sessions.len() {
            self.stop_share(self.cur);
        }
    }

    pub(super) fn stop_share(&mut self, i: usize) {
        let Some((next, clear_hist)) = stop_share_transition(self.sessions.len(), self.cur, i)
        else {
            return;
        };
        let Some(stopped) = remover_sessao_em(&mut self.sessions, &mut self.session_ids, i) else {
            return;
        };
        let stopped_room = stopped.room.clone();
        // A fixed-pair session of the owner hands the publisher back first:
        // its handler comes out (announcement back to `Online`) before the
        // session itself is torn down, and never a second publisher.
        if let Some(owner) = &self.owner
            && owner.room() == &stopped_room
        {
            owner.capture_stopped();
        }
        drop(stopped);
        if i < self.session_sources.len() {
            self.session_sources.remove(i);
        }
        if i < self.session_audios.len() {
            self.session_audios.remove(i);
        }
        if i < self.session_audio_overrides.len() {
            self.session_audio_overrides.remove(i);
        }
        self.self_view.clear();
        // Keep the current share's sparkline unless we stopped it (or nothing is left).
        if clear_hist {
            self.hist.clear();
        }
        self.show_share(next);
        self.split_upload();
    }

    pub(super) fn stop_all(&mut self) {
        if let Some(owner) = &self.owner
            && self.sessions.iter().any(|s| &s.room == owner.room())
        {
            owner.capture_stopped();
        }
        self.sessions.clear();
        self.session_ids.clear();
        self.session_sources.clear();
        self.session_audios.clear();
        self.session_audio_overrides.clear();
        self.cur = 0;
        self.hist.clear();
        self.self_view.clear();
        self.adding_share = false;
        self.replacing_share = None;
        self.troca_retry_pendente = None;
    }

    /// Shows share `i` on the Transmitir tab (only that one decodes a preview).
    pub(super) fn show_share(&mut self, i: usize) {
        if i != self.cur {
            self.hist.clear();
            self.self_view.clear();
            for s in &self.sessions {
                s.set_preview(false);
            }
        }
        self.cur = i;
    }

    /// Several shares split the measured upload weighted by active connected viewers.
    pub(super) fn split_upload(&self) {
        let total = (self.cfg.upload_mbps * 1000.0) as u32;
        let counts: Vec<u32> = self
            .sessions
            .iter()
            .map(|s| s.hub.peers().iter().filter(|p| p.connected).count() as u32)
            .collect();
        for (s, share) in self
            .sessions
            .iter()
            .zip(split_upload_shares(total, &counts))
        {
            *s.hub.upload_kbps.lock().unwrap() = share;
        }
    }

    pub(super) fn set_window_visible(&mut self, ctx: &egui::Context, v: bool) {
        self.hidden = !v;
        if !v {
            self.stop_all_watches(ctx);
            for s in &self.sessions {
                s.set_preview(false);
            }
            self.self_view.clear();
        }
        self.idle_hidden.store(
            !v && self.sessions.is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(v));
        if v {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn sync_tray(&mut self) {
        let live = !self.sessions.is_empty();
        if live != self.tray_live {
            self.tray_live = live;
            if let Some(t) = &self.tray {
                let _ = t.set_icon(Some(tray_icon(live)));
                let _ = t.set_tooltip(Some(if live {
                    "instScreen — AO VIVO"
                } else {
                    "instScreen — parado"
                }));
            }
            self.toggle_item.set_text(if live {
                "Parar transmissão"
            } else {
                "Iniciar transmissão"
            });
        }
    }

    /// Fixed-room invite to present on the ready screen before a share
    /// starts; `None` when this GUI does not own/announce the fixed room.
    pub(super) fn fixed_invite(&self) -> Option<String> {
        fixed_invite_link(self.owner.as_ref())
    }

    pub(super) fn copy(&mut self, ui: &egui::Ui, text: &str) {
        copy_text_with_feedback(&mut self.copied, ui.ctx(), text);
    }

    pub(super) fn was_copied(&self, text: &str) -> bool {
        text_was_copied(&self.copied, text)
    }

    /// Notification banners stacked at the top right, each for a few seconds.
    fn toasts(&mut self, ctx: &egui::Context) {
        const SHOW: Duration = Duration::from_secs(4);
        self.toasts.retain(|t| t.1.elapsed() < SHOW);
        let skip = self.toasts.len().saturating_sub(4);
        self.toasts.drain(..skip);
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_TOP, [-16.0, 66.0])
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                for (text, _) in &self.toasts {
                    let r = egui::Frame::new()
                        .fill(s2())
                        .stroke(Stroke::new(1.0, line()))
                        .corner_radius(4)
                        .inner_margin(Margin {
                            left: 15,
                            right: 12,
                            top: 9,
                            bottom: 9,
                        })
                        .shadow(egui::Shadow {
                            offset: [0, 10],
                            blur: 30,
                            spread: 0,
                            color: Color32::from_black_alpha(120),
                        })
                        .show(ui, |ui| {
                            ui.set_max_width(300.0);
                            ui.label(RichText::new(text).color(tx()));
                        })
                        .response
                        .rect;
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(r.min, vec2(3.0, r.height())),
                        egui::CornerRadius {
                            nw: 4,
                            sw: 4,
                            ne: 0,
                            se: 0,
                        },
                        acc(),
                    );
                    ui.add_space(6.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    /// "Atualizar para vX": one click downloads, checks and restarts on the new version.
    fn update_button(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.updating {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    self.stop_all();
                    self.stop_all_watches(ui.ctx());
                    std::process::exit(0);
                }
                Ok(Err(e)) => {
                    self.update_err = Some(e);
                    self.updating = None;
                }
                Err(_) => {
                    ui.label(muted("Baixando a nova versão…", 12.5));
                    ui.spinner();
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                    return;
                }
            }
        }
        let Some(r) = self.update.lock().unwrap().clone() else {
            return;
        };
        let mut tip = "Baixa do GitHub, confere a integridade e reabre o app. A transmissão fecha."
            .to_string();
        if let Some(e) = &self.update_err {
            tip = format!("A última tentativa falhou: {e}\n\n{tip}");
        }
        let (text, c) = if self.update_err.is_some() {
            (format!("{I_WARN}  Tentar atualizar de novo"), warn())
        } else {
            (format!("\u{E896}  Atualizar para v{}", r.version), acc())
        };
        if ui
            .add(egui::Button::new(rich(&text, 13.0, c)).frame(false))
            .on_hover_text(tip)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            let (tx, rx) = channel();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::update::install(&r).map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
            });
            self.update_err = None;
            self.updating = Some(rx);
        }
    }

    /// Logo, the navigation tabs, and on the right the update button and the tally light.
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            logo(ui);
            ui.add_space(12.0);
            ui.spacing_mut().item_spacing.x = 0.0;
            let tela = self.tela();
            let live = (!self.sessions.is_empty()).then_some(live());
            let na_transmissao = matches!(tela, Tela::Inicio | Tela::Escolher | Tela::Transmitindo);
            if tab(ui, na_transmissao, "Transmitir", live).clicked() {
                self.ir_para_aba(Intencao::Inicio);
            }
            let watching = (!self.watches.is_empty()).then_some(ok());
            let na_assistida = matches!(
                tela,
                Tela::Aguardando | Tela::Conectando | Tela::Assistindo | Tela::Erro
            );
            if tab(ui, na_assistida, "Assistir", watching).clicked() {
                self.ir_para_aba(Intencao::Assistir);
            }
            if tab(ui, tela == Tela::Config, "Configurações", None).clicked() {
                let cur = self.settings_tab;
                self.open_settings(cur);
            }
            if tela == Tela::Config && ghost(ui, "Voltar", 28.0).clicked() {
                self.voltar();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                let roomy = ui.available_width() > 480.0;
                self.tally(ui, roomy);
                if roomy {
                    ui.label(
                        RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .size(11.5)
                            .color(dim()),
                    );
                }
                self.update_button(ui);
            });
        });
    }

    /// The status light: PRONTO, ASSISTINDO, or red AO VIVO with the time and the audience.
    fn tally(&self, ui: &mut egui::Ui, roomy: bool) {
        let first = self.sessions.iter().min_by_key(|s| s.started);
        let (fill, line, dot, head, tail) = match first {
            Some(s) => {
                let n: usize = self
                    .sessions
                    .iter()
                    .map(|s| s.hub.peers().iter().filter(|p| p.connected).count())
                    .sum();
                let screens = match self.sessions.len() {
                    1 => String::new(),
                    k => format!("{k} telas · "),
                };
                (
                    live(),
                    live(),
                    Color32::WHITE,
                    format!("AO VIVO  {}", hms(s.started.elapsed())),
                    match n {
                        0 => format!("{screens}ninguém assistindo ainda"),
                        1 => format!("{screens}1 assistindo"),
                        n => format!("{screens}{n} assistindo"),
                    },
                )
            }
            None if !self.watches.is_empty() => (
                input(),
                line(),
                ok(),
                "ASSISTINDO".to_string(),
                self.focused()
                    .and_then(|s| self.stream_name(&s.link))
                    .unwrap_or_default(),
            ),
            None => (
                input(),
                line(),
                dim(),
                "PRONTO".to_string(),
                if self.hotkey_ok {
                    "Ctrl + Shift + L inicia e para".to_string()
                } else if cfg!(target_os = "linux") {
                    "Atalhos: veja Configurações".to_string()
                } else {
                    "Atalho em uso por outro app".to_string()
                },
            ),
        };
        let live = !self.sessions.is_empty();
        egui::Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, line))
            .corner_radius(4)
            .inner_margin(Margin::symmetric(12, 7))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 9.0;
                    if roomy && !tail.is_empty() {
                        ui.label(RichText::new(tail).size(12.5).color(if live {
                            Color32::from_rgb(0xFF, 0xE1, 0xDE)
                        } else {
                            mut_()
                        }));
                    }
                    ui.label(dt(head, 12.5).color(if live { Color32::WHITE } else { tx() }));
                    let (r, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4.5, dot);
                });
            });
    }
}

impl App {
    fn handle_cmd(&mut self, ctx: &egui::Context, cmd: Cmd) {
        match cmd {
            Cmd::Toggle => {
                self.limpar_contexto_troca();
                if !self.sessions.is_empty() {
                    self.stop_all();
                } else {
                    self.start();
                    #[cfg(target_os = "linux")]
                    if self
                        .defer_post(linux_ipc::PostStart::CopyLink { toast: None })
                        .is_none()
                    {
                        return;
                    }
                    if let Some(link) = self
                        .sessions
                        .get(self.cur)
                        .and_then(|s| s.internet_link.clone())
                    {
                        ctx.copy_text(link.clone());
                        self.copied = Some((link, Instant::now()));
                    }
                    if self.error.is_some() {
                        self.set_window_visible(ctx, true);
                    }
                }
            }
            Cmd::SmartShare => {
                self.limpar_contexto_troca();
                self.start_smart_game(ctx);
                if self.error.is_some() {
                    self.set_window_visible(ctx, true);
                }
            }
            Cmd::Show => self.set_window_visible(ctx, true),
            Cmd::Quit => {
                self.quitting = true;
                self.stop_all();
                self.watches.clear();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Cmd::Watch(link) => {
                self.limpar_contexto_troca();
                #[cfg(target_os = "linux")]
                self.open_link_from_ctl(ctx, link);
                #[cfg(windows)]
                {
                    let _ = self.open_activation_link(ctx, &link);
                }
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.handle_cmd(ctx, cmd);
        }
        #[cfg(target_os = "linux")]
        self.poll_linux(ctx);
        if let Some(i) = self.sessions.iter().position(|s| s.is_stopped()) {
            self.error = self.sessions[i]
                .end_reason
                .lock()
                .unwrap()
                .clone()
                .or(Some("A transmissão parou.".into()));
            self.stop_share(i);
        }
        if let Some(s) = self.sessions.get(self.cur)
            && self.hist_at.elapsed() >= Duration::from_secs(1)
        {
            self.hist_at = Instant::now();
            let snap = s.last.lock().unwrap().clone();
            let sent: u32 = s.hub.peers().iter().map(|p| p.sent_kbps).sum();
            self.hist.push_back(Sample {
                sent_mbps: sent as f32 / 1000.0,
                fps: snap.fps_encoded as f32,
                p99: snap.encode_p99,
                target_mbps: snap.target_kbps as f32 / 1000.0,
            });
            if self.hist.len() > 60 {
                self.hist.pop_front();
            }
            if self.sessions.len() > 1 {
                self.split_upload();
            }
        }
        if !matches!(self.nav, Intencao::Inicio | Intencao::Escolher) {
            for s in &self.sessions {
                if s.preview_on() {
                    s.set_preview(false);
                }
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_window_visible(ctx, false);
        }
        if let Some(rx) = &self.measuring
            && let Ok(r) = rx.try_recv()
        {
            match r {
                Ok(mbps) => {
                    self.cfg.upload_mbps = (mbps * 10.0).round() / 10.0;
                    self.cfg.save();
                }
                Err(e) => self.error = Some(format!("Não deu para medir o upload: {e}")),
            }
            self.measuring = None;
        }
        let any_player_watch = self.watches.iter().any(|s| watch_in_player(&s.watch));
        if self.fullscreen && !any_player_watch {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.sync_tray();
        self.idle_hidden.store(
            self.hidden && self.sessions.is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
        if !self.sessions.is_empty() || self.measuring.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame_ui(ui);
    }
}

impl App {
    /// Draws one complete app frame (top bar, routed screen, overlays) without
    /// needing an `eframe::Frame`; production `App::ui` delegates here so UI
    /// routing is exercisable from tests.
    pub(super) fn frame_ui(&mut self, ui: &mut egui::Ui) {
        // Only the previous route decides whether the top bar stays hidden in
        // fullscreen; clicking a tab in top_bar may change navigation.
        let anterior = self.tela();
        if !(anterior == Tela::Assistindo && self.fullscreen) {
            egui::Panel::top("top")
                .resizable(false)
                .exact_size(54.0)
                .frame(
                    egui::Frame::new()
                        .fill(s1())
                        .inner_margin(Margin {
                            left: 18,
                            right: 14,
                            top: 0,
                            bottom: 0,
                        })
                        .stroke(Stroke::new(1.0, line())),
                )
                .show(ui, |ui| self.top_bar(ui));
        }
        // Recompute after top_bar so the same route drives both the panel
        // background/player priority and the single dispatch match below.
        // Player priority: 2+ origins keep the player open (even if one is
        // connecting/ended); 1 origin uses the player while Live or while
        // reconnecting over its last delivered frame.
        let tela = self.tela();
        if tela != Tela::Escolher {
            self.parar_preview_webcam();
        }
        let in_player = tela == Tela::Assistindo;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(if in_player { Color32::BLACK } else { bg() })
                    .inner_margin(Margin::ZERO),
            )
            .show(ui, |ui| {
                if !in_player && let Some(e) = self.error.clone() {
                    egui::Panel::top("error")
                        .resizable(false)
                        .frame(egui::Frame::new().inner_margin(Margin {
                            left: 16,
                            right: 16,
                            top: 12,
                            bottom: 4,
                        }))
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .fill(Color32::from_rgb(0x2E, 0x26, 0x18))
                                .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x52, 0x26)))
                                .corner_radius(4)
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(icon(I_WARN, 15.0, warn()));
                                        let room = (ui.available_width() - 80.0).max(40.0);
                                        ui.allocate_ui(vec2(room, 20.0), |ui| {
                                            ui.add(
                                                egui::Label::new(RichText::new(e).color(warn()))
                                                    .wrap(),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ghost(ui, "Fechar", 28.0).clicked() {
                                                    self.error = None;
                                                }
                                            },
                                        );
                                    });
                                });
                        });
                }
                // Existing renderers are the hooks for 3.1 (share flow) and
                // 4.1 (watch flow). The router only selects the derived Tela.
                match tela {
                    Tela::Inicio | Tela::Escolher => self.ready(ui),
                    Tela::Transmitindo => self.live(ui),
                    Tela::Aguardando => self.watch_aguardando(ui),
                    Tela::Conectando => self.watch_conectando(ui),
                    Tela::Assistindo => self.watch_assistindo(ui),
                    Tela::Erro => self.watch_erro(ui),
                    Tela::Config => self.settings_page(ui),
                }
            });
        self.add_watch_window(ui.ctx());
        self.new_link_dialog(ui.ctx());
        self.toasts(ui.ctx());
    }
}

pub fn run(watch_link: Option<String>) -> Result<()> {
    #[cfg(debug_assertions)]
    if std::env::var("INSTSCREEN_DEBUG_NEON_SAMPLE").as_deref() == Ok("1") {
        return widgets::run_debug_neon_sample();
    }
    let watch_link = watch_link
        .map(|raw| crate::platform::activation_link(&raw).map_err(|e| anyhow::anyhow!(e)))
        .transpose()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_app_id("instscreen")
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([780.0, 560.0])
            .with_icon(window_icon())
            .with_active(
                std::env::var_os("INSTSCREEN_AUTOSTART").is_none()
                    && std::env::var_os("INSTSCREEN_NOFOCUS").is_none(),
            ),
        ..Default::default()
    };
    // Bind the control socket before the window exists so a second launch finds this instance.
    #[cfg(target_os = "linux")]
    let early_ctl = linux_ipc::EarlyCtl::bind();
    eframe::run_native(
        TITLE,
        options,
        Box::new(move |cc| {
            #[allow(unused_mut)]
            let mut app = App::new(cc, watch_link);
            #[cfg(target_os = "linux")]
            app.attach_linux(&cc.egui_ctx, early_ctl);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[allow(dead_code)]
fn _assert_send(_: Sender<Cmd>) {}

#[cfg(test)]
mod tests {
    use super::widgets::{redact, signal_level};

    /// Serializa os testes que ocupam de fato a porta LAN padrão 8787.
    static LAN_8787_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn logs_never_carry_the_token() {
        let l = redact("https://x.github.io/instscreen/#s=abc&t=SEGREDO123&n=2");
        assert_eq!(l, "https://x.github.io/instscreen/#s=abc&t=…");
        assert_eq!(
            redact("http://192.168.0.2:8787/"),
            "http://192.168.0.2:8787/"
        );
        assert_eq!(
            redact("instscreen://sala/abc123XYZ9#t=SEGREDO123"),
            "instscreen://sala/abc123XYZ9#t=…"
        );
    }

    #[test]
    fn ephemeral_share_does_not_occupy_fixed_room() {
        let fixed = crate::session::Room {
            id: "sala-fixa".into(),
            token: "token-fixo".into(),
        };
        let ephemeral = crate::session::Room {
            id: "sala-extra".into(),
            token: "token-extra".into(),
        };
        let only_ephemeral = [&ephemeral];
        let only_fixed = [&fixed];
        let both = [&ephemeral, &fixed];
        // Only an ephemeral share live: the fixed room is free to reuse.
        assert!(!super::fixed_room_in_use(
            Some(&fixed),
            only_ephemeral.into_iter()
        ));
        // A live share holding the fixed pair occupies it, alone or alongside.
        assert!(super::fixed_room_in_use(
            Some(&fixed),
            only_fixed.into_iter()
        ));
        assert!(super::fixed_room_in_use(Some(&fixed), both.into_iter()));
        // No persisted fixed pair, or no live share: nothing occupies it.
        assert!(!super::fixed_room_in_use(None, only_fixed.into_iter()));
        assert!(!super::fixed_room_in_use(Some(&fixed), std::iter::empty()));
    }

    #[test]
    fn troca_de_tela_acompanha_a_sessao_alvo_pela_sala_quando_a_anterior_fecha() {
        use crate::session::Room;
        let a = Room {
            id: "sala-a".into(),
            token: "token-a".into(),
        };
        let b = Room {
            id: "sala-b".into(),
            token: "token-b".into(),
        };
        let c = Room {
            id: "sala-c".into(),
            token: "token-c".into(),
        };
        let mut salas = vec![a, b.clone(), c];
        // TROCAR TELA aberto sobre B guarda a sala de B, não a posição 1.
        let alvo = salas[1].clone();
        // A fecha antes da confirmação: as posições atuais deslocam.
        salas.remove(0);
        let indice =
            super::localizar_sala_alvo(&salas, &alvo).expect("B continua viva depois de A fechar");
        assert_eq!(indice, 0, "o alvo agora é a posição 0, não a antiga 1 (C)");
        let mut sessoes = vec!["A", "B", "C"];
        let mut ids = vec![1u64, 2, 3];
        let mut proximo = 4u64;
        sessoes.remove(0);
        ids.remove(0);
        let antiga = super::iniciar_sessao_em(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            Some(indice),
            None,
            || Ok::<_, &str>("B-nova"),
        )
        .expect("iniciar troca")
        .expect("substitui B");
        assert_eq!(antiga, "B");
        assert_eq!(sessoes, vec!["B-nova", "C"], "C não pode ser encerrada");
        assert_eq!(ids, vec![4, 3], "o id novo acompanha a sessão substituída");
        // Se B também tiver fechado, o alvo some e C nunca é escolhida.
        salas.remove(0);
        assert_eq!(super::localizar_sala_alvo(&salas, &alvo), None);
    }

    #[test]
    fn falha_ao_iniciar_troca_preserva_a_sessao_anterior_na_sala_fixa() {
        let mut sessoes = vec![("A", "sala-a"), ("B-fixa", "sala-fixa"), ("C", "sala-c")];
        let antes = sessoes.clone();
        // Mock de falha de captura/GPU: abrir pipeline real exige GPU e fonte
        // nativa, indisponíveis no CI multiplataforma; o contrato é preservar a
        // sessão anterior quando o início retorna erro.
        let mut ids = vec![10u64, 11, 12];
        let mut proximo = 13u64;
        let resultado: Result<(&str, &str), String> =
            Err("falha ao validar/iniciar captura".to_string());
        let iniciada =
            super::iniciar_sessao_em(&mut sessoes, &mut ids, &mut proximo, Some(1), None, || {
                resultado
            });
        assert!(iniciada.is_err(), "o erro da nova captura sobe para a UI");
        assert_eq!(
            sessoes, antes,
            "a sessão fixa anterior deve continuar viva e os viewers não caem"
        );
        assert_eq!(ids, vec![10, 11, 12]);
        assert_eq!(proximo, 13, "id não é consumido quando o início falha");
    }

    #[test]
    fn troca_tela_fixa_ignora_convite_e_preserva_a_sala() {
        use crate::session::Room;
        let fixed = Room {
            id: "sala-fixa".into(),
            token: "token-fixo".into(),
        };
        let link = "instscreen://sala/outra#t=segredo".to_string();
        let mut captured = Some(Some(link.clone()));
        let draft = link.clone();
        let aplicado = super::link_convite_para_inicio(true, &mut captured, &draft);
        assert_eq!(aplicado, None, "TROCAR TELA não pode consumir o convite");
        assert_eq!(
            captured,
            Some(Some(link.clone())),
            "captured_join_link fica intacto"
        );
        assert_eq!(draft, link, "join_link_draft fica intacto");
        let (sala, via_dono) = super::sala_da_troca(&fixed, Some(&fixed));
        assert_eq!(sala, fixed, "a sala da sessão substituída é preservada");
        assert!(
            via_dono,
            "troca na sala fixa continua no publicador do dono"
        );
    }

    #[test]
    fn troca_tela_na_sala_do_dono_mantem_media_gate_aberto_depois_do_drop_da_anterior() {
        use crate::config::AppConfig;
        use crate::relay::simulated_broker::SimulatedBroker;
        use crate::rtc::Hub;
        use crate::session::Room;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let room = Room::generate();
        let (dir, path) = persisted_profile("staged-swap-media-gate", &room);
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig::default();
        let owner = enter_owner(&mut cfg, &path, &broker).expect("dono da sala fixa");
        let gate = owner.media_gate().expect("media gate do dono");
        let novo_hub = Hub::new(4040, 0, 5, Arc::new(|| {}));
        novo_hub.set_media_gate(gate.clone());

        // A sessão anterior empresta o mesmo media_gate do dono; seu Drop o
        // fecha, como Session::drop faz, sem precisar de GPU/pipeline real.
        struct SessaoAnterior(Arc<AtomicBool>);
        impl Drop for SessaoAnterior {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Relaxed);
            }
        }
        let antiga = Some(SessaoAnterior(novo_hub.media_gate_handle()));
        super::finalizar_captura_estagiada(antiga, || {
            owner.capture_started_with_hub(capture_handler(), novo_hub.clone());
        });
        assert!(
            gate.load(Ordering::Relaxed),
            "media_gate continua aberto depois de descartar a sessão anterior"
        );
        assert!(
            novo_hub.media_open(),
            "a sala fixa aceita novas conexões LAN/MQTT imediatamente após TROCAR TELA"
        );
        drop(owner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn troca_tela_com_duas_sessoes_na_mesma_sala_substitui_apenas_a_segunda() {
        use crate::session::Room;

        let sala = Room {
            id: "sala-repetida".into(),
            token: "token-repetido".into(),
        };
        let mut sessoes = vec![("primeira", sala.clone()), ("segunda", sala.clone())];
        let mut ids = vec![41u64, 42u64];
        let mut proximo = 43u64;
        // TROCAR TELA aberto sobre a segunda sessão (mesma sala/convite).
        let mut replacing = Some(42u64);
        let indice = super::resolver_alvo_troca(&mut replacing, &ids)
            .expect("a segunda sessão é encontrada pelo id único");
        assert_eq!(indice, 1, "não pode casar pela sala e pegar a primeira");
        let antiga = super::iniciar_sessao_em(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            Some(indice),
            None,
            || Ok::<_, &str>(("nova", sala.clone())),
        )
        .expect("iniciar troca")
        .expect("substituiu uma sessão");
        assert_eq!(antiga.0, "segunda", "a sessão substituída é a segunda");
        assert_eq!(sessoes[0].0, "primeira", "a primeira continua intacta");
        assert_eq!(sessoes[1].0, "nova");
        assert_eq!(ids, vec![41, 43]);
        // Alvo sumiu: limpa a troca pendente sem tocar nas demais sessões.
        let mut sumiu = Some(99u64);
        assert_eq!(super::resolver_alvo_troca(&mut sumiu, &ids), None);
        assert_eq!(sumiu, None);
        assert_eq!(ids, vec![41, 43]);
    }

    #[test]
    fn falha_de_validacao_em_troca_propria_preserva_sessao_lease_e_porta_lan() {
        use crate::capture::Source;
        use crate::config::{AppConfig, RoomAcquisition};
        use crate::rtc::Hub;
        use crate::session::Room;
        use crate::signal::HttpServer;

        struct SessaoAntiga {
            room_acquisition: Option<RoomAcquisition>,
            http: HttpServer,
            _webcam_aberta: bool,
        }

        let _lan = LAN_8787_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let room = Room::generate();
        let (dir, path) = persisted_profile("direct-swap-validation", &room);
        let mut cfg = AppConfig {
            http_port: 28787,
            ..Default::default()
        };
        let acquisition = cfg
            .acquire_room_for_share_at(&path)
            .expect("adquirir a sala fixa");
        assert!(
            acquisition.is_fixed(),
            "a sessão segura o lease da sala fixa"
        );
        let http = HttpServer::start(
            cfg.http_port,
            Hub::new(4_000, 0, 5, std::sync::Arc::new(|| {})),
            room.token.clone(),
        )
        .expect("abrir a porta LAN da sessão antiga");
        let porta_antiga = http.port;
        assert_eq!(
            porta_antiga, cfg.http_port,
            "a sessão antiga fica na porta LAN pedida"
        );
        let sessoes = vec![SessaoAntiga {
            room_acquisition: Some(acquisition),
            http,
            _webcam_aberta: true,
        }];
        let tela = Source::Monitor {
            index: 0,
            name: "Tela".into(),
            w: 1920,
            h: 1080,
        };
        // Falha de validação/pré-requisito antes de tocar na sessão antiga.
        let erro = super::validar_fontes_da_troca_com(Some(&tela), None, None, |_| {
            Err("janela fechada".to_string())
        })
        .expect_err("validação deve falhar");
        assert_eq!(erro, "janela fechada");
        assert_eq!(sessoes.len(), 1, "a sessão antiga não foi removida");
        let antiga = &sessoes[0];
        assert!(
            antiga
                .room_acquisition
                .as_ref()
                .is_some_and(|a| a.is_fixed()),
            "a sessão antiga mantém o room_acquisition fixo"
        );
        assert_eq!(
            antiga.room_acquisition.as_ref().map(|a| &a.room),
            Some(&room)
        );
        assert_eq!(antiga.http.port, porta_antiga);
        std::net::TcpStream::connect(("127.0.0.1", porta_antiga))
            .expect("a porta LAN da sessão antiga continua aberta");
        let mut intruso = AppConfig::default();
        let negada = intruso
            .acquire_room_for_share_at(&path)
            .expect("outra tentativa não falha, vira efêmera");
        assert!(
            !negada.is_fixed(),
            "o lease fixo continua intacto com a sessão antiga"
        );
        drop(negada);
        drop(sessoes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn troca_propria_apos_validacao_encerra_antiga_e_transfere_aquisicao_fixa() {
        use crate::capture::Source;
        use crate::config::{AppConfig, RoomAcquisition};
        use crate::session::Room;
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SessaoDireta {
            nome: &'static str,
            room_acquisition: Option<RoomAcquisition>,
            listener: Option<TcpListener>,
            viva: Option<Arc<AtomicBool>>,
        }
        impl Drop for SessaoDireta {
            fn drop(&mut self) {
                if let Some(viva) = &self.viva {
                    viva.store(false, Ordering::Relaxed);
                }
            }
        }

        let _lan = LAN_8787_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let room = Room::generate();
        let (dir, path) = persisted_profile("direct-swap-handoff", &room);
        let mut cfg = AppConfig {
            http_port: 28797,
            ..Default::default()
        };
        let acquisition = cfg
            .acquire_room_for_share_at(&path)
            .expect("adquirir a sala fixa");
        assert!(acquisition.is_fixed());
        let listener = TcpListener::bind(("0.0.0.0", cfg.http_port))
            .expect("abrir a porta LAN simulada da sessão antiga");
        let porta_antiga = listener
            .local_addr()
            .expect("ler a porta LAN da sessão antiga")
            .port();
        assert_eq!(
            porta_antiga, cfg.http_port,
            "a sessão antiga fica na porta LAN pedida"
        );
        let viva_antiga = Arc::new(AtomicBool::new(true));
        let mut sessoes = vec![
            SessaoDireta {
                nome: "antiga",
                room_acquisition: Some(acquisition),
                listener: Some(listener),
                viva: Some(viva_antiga.clone()),
            },
            SessaoDireta {
                nome: "outra",
                room_acquisition: None,
                listener: None,
                viva: None,
            },
        ];
        let mut ids = vec![70u64, 71];
        let mut proximo = 72u64;
        let tela = Source::Monitor {
            index: 0,
            name: "Tela".into(),
            w: 1920,
            h: 1080,
        };
        super::validar_fontes_da_troca_com(Some(&tela), None, None, |_| Ok((1920, 1080)))
            .expect("validação aprovada");
        assert!(
            viva_antiga.load(Ordering::Relaxed),
            "validação aprovada ainda não derruba a sessão antiga"
        );
        assert!(
            sessoes[0]
                .room_acquisition
                .as_ref()
                .is_some_and(|a| a.is_fixed())
        );

        // Depois das validações: retira a posse da antiga e a encerra antes
        // de qualquer Session::start, liberando a porta LAN e a câmera.
        let acquisition =
            super::retirar_aquisicao_da_troca_propria(sessoes.get_mut(0), &room, |sessao| {
                sessao.room_acquisition.take()
            });
        assert!(
            acquisition.is_fixed(),
            "a posse transferida continua sendo o lease fixo, nunca efêmera"
        );
        assert_eq!(acquisition.room, room);
        let mut intruso = AppConfig::default();
        let negada = intruso
            .acquire_room_for_share_at(&path)
            .expect("tentativa concorrente durante a troca");
        assert!(
            !negada.is_fixed(),
            "não há gap de posse antes de encerrar a sessão antiga"
        );
        drop(negada);

        let antiga = super::remover_sessao_em(&mut sessoes, &mut ids, 0)
            .expect("a sessão antiga é removida no mesmo índice");
        assert_eq!(antiga.nome, "antiga");
        assert_eq!(ids, vec![71]);
        drop(antiga);
        assert!(
            !viva_antiga.load(Ordering::Relaxed),
            "a sessão antiga precisa ser encerrada antes de iniciar a nova"
        );
        let negada = intruso
            .acquire_room_for_share_at(&path)
            .expect("tentativa concorrente após encerrar a antiga");
        assert!(
            !negada.is_fixed(),
            "a posse transferida não pode sumir entre encerrar a antiga e iniciar a nova"
        );
        drop(negada);

        let viva_no_inicio = viva_antiga.clone();
        let inserida = super::iniciar_sessao_em(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            None,
            Some(0),
            move || -> Result<SessaoDireta, String> {
                assert!(
                    !viva_no_inicio.load(Ordering::Relaxed),
                    "Session::start precisa acontecer depois de encerrar a antiga"
                );
                let listener = TcpListener::bind(("0.0.0.0", porta_antiga))
                    .map_err(|e| format!("porta LAN ainda ocupada: {e}"))?;
                let porta_nova = listener
                    .local_addr()
                    .map_err(|e| format!("sem endereço local: {e}"))?
                    .port();
                assert_eq!(
                    porta_nova, porta_antiga,
                    "a porta LAN da sessão antiga precisa estar livre para a nova sessão"
                );
                Ok(SessaoDireta {
                    nome: "nova",
                    room_acquisition: Some(acquisition),
                    listener: Some(listener),
                    viva: None,
                })
            },
        )
        .expect("a troca inicia");
        assert!(
            inserida.is_none(),
            "a nova sessão entra no mesmo índice sem substituir outra"
        );
        assert_eq!(sessoes.len(), 2);
        assert_eq!(sessoes[0].nome, "nova");
        assert_eq!(sessoes[1].nome, "outra");
        assert_eq!(
            sessoes[0]
                .listener
                .as_ref()
                .map(|listener| listener.local_addr().expect("porta nova").port()),
            Some(porta_antiga)
        );
        assert!(
            sessoes[0]
                .room_acquisition
                .as_ref()
                .is_some_and(|a| a.is_fixed()),
            "a sessão nova recebe o lease fixo sem rebaixar para efêmera"
        );
        assert_eq!(
            sessoes[0].room_acquisition.as_ref().map(|a| &a.room),
            Some(&room)
        );
        assert_eq!(ids, vec![72, 71]);
        assert_eq!(proximo, 73);
        let negada = intruso
            .acquire_room_for_share_at(&path)
            .expect("tentativa concorrente após a troca");
        assert!(
            !negada.is_fixed(),
            "a posse fixa permanece com a sessão nova"
        );
        drop(negada);
        drop(sessoes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn falha_de_validacao_ou_inicio_em_trocar_tela_mantem_replacing_share_para_retry() {
        let mut sessoes = vec!["A", "B"];
        let mut ids = vec![1u64, 2u64];
        let mut proximo = 3u64;
        let mut replacing = Some(1u64);
        let alvo = super::resolver_alvo_troca(&mut replacing, &ids).expect("sessão alvo");
        assert_eq!(alvo, 0);
        // Falha de validação/início: iniciar_sessao_em não consome nem o
        // alvo nem o replacing_share, então o mesmo picker pode tentar de novo.
        let falhou: Result<Option<&str>, &str> = super::iniciar_sessao_em(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            Some(alvo),
            None,
            || Err("janela fechada"),
        );
        assert!(falhou.is_err());
        assert_eq!(replacing, Some(1), "replacing_share preservado após falha");
        assert_eq!(sessoes, vec!["A", "B"]);
        assert_eq!(ids, vec![1, 2]);
        let alvo_retry =
            super::resolver_alvo_troca(&mut replacing, &ids).expect("retry acha o mesmo alvo");
        assert_eq!(alvo_retry, 0);
        let ok = super::iniciar_sessao_em(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            Some(alvo_retry),
            None,
            || Ok::<_, &str>("A-nova"),
        );
        assert!(ok.is_ok());
        assert_eq!(sessoes, vec!["A-nova", "B"]);
        // Só o sucesso (ou cancelar/sair do picker) limpa a troca pendente.
        replacing = None;
        assert_eq!(replacing, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn falha_no_inicio_apos_troca_propria_de_convite_preserva_sala_no_retry_e_limpa_ao_cancelar() {
        use crate::config::{AppConfig, AudioChoice};
        use crate::session::Room;

        let dir = std::env::temp_dir().join(format!(
            "instscreen-join-swap-retry-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path);
        app.cfg = AppConfig {
            audio: AudioChoice::Off,
            http_port: 0,
            brokers: vec![],
            ..Default::default()
        };
        let tela = crate::capture::test_source::source(320, 180);

        let owner_key = crate::relay::new_signing_key();
        let room = Room::generate();
        let convite = crate::relay::RelayConfig::default()
            .link_with_pubkey(&room, &crate::relay::pubkey_hex(&owner_key));
        app.join_link_draft = convite.clone();
        app.start_source_now(Some(tela.clone()), None, super::RoomIntent::Resolve);
        assert!(
            app.error.is_none(),
            "transmissão por convite inicia: {:?}",
            app.error
        );
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].room, room);
        let id_antigo = app.session_ids[0];
        app.nav = super::Intencao::Escolher;
        app.replacing_share = Some(id_antigo);

        // TROCAR TELA sem fontes: a validação não tem fonte para abrir,
        // stop_share derruba a sessão de convite e Session::start falha.
        app.start_source_now(None, None, super::RoomIntent::Resolve);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|e| e.contains("nenhuma fonte")),
            "Session::start deve falhar depois de encerrar a sessão antiga: {:?}",
            app.error
        );
        assert!(app.sessions.is_empty());
        assert_eq!(
            app.tela(),
            super::Tela::Escolher,
            "seletor continua aberto após a falha"
        );

        // Retry no seletor: precisa voltar à mesma sala do convite, sem abrir
        // sala própria.
        app.start_source_now(Some(tela.clone()), None, super::RoomIntent::Resolve);
        assert!(app.error.is_none(), "retry inicia: {:?}", app.error);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(
            app.sessions[0].room, room,
            "retry precisa preservar a sala do convite, não abrir sala própria"
        );
        assert!(
            !app.sessions[0].is_fixed_room(),
            "retry de convite continua como convidado, sem lease próprio"
        );
        assert_eq!(
            app.sessions[0]
                .room_acquisition
                .as_ref()
                .and_then(|a| a.join_seat())
                .map(|seat| seat.link.as_str()),
            Some(convite.as_str()),
            "retry mantém a vaga do convite original"
        );

        // Nova falha e cancelamento do seletor: o convite pendente não pode
        // vazar para a transmissão seguinte.
        let id_atual = app.session_ids[0];
        app.nav = super::Intencao::Escolher;
        app.replacing_share = Some(id_atual);
        app.start_source_now(None, None, super::RoomIntent::Resolve);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|e| e.contains("nenhuma fonte"))
        );
        assert!(app.sessions.is_empty());
        app.adding_share = false;
        app.replacing_share = None;
        app.voltar();
        assert_eq!(app.tela(), super::Tela::Inicio);

        app.start_source_now(Some(tela), None, super::RoomIntent::Resolve);
        assert!(
            app.error.is_none(),
            "transmissão nova inicia: {:?}",
            app.error
        );
        assert_eq!(app.sessions.len(), 1);
        assert_ne!(
            app.sessions[0].room, room,
            "depois de cancelar, a transmissão nova não pode reaproveitar a sala do convite"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_de_troca_propria_com_convite_preserva_sala_e_limpa_ao_cancelar() {
        use crate::config::{AppConfig, RoomAcquisition};
        use crate::session::Room;

        struct SessaoDireta {
            room: Room,
            room_acquisition: Option<RoomAcquisition>,
        }

        let room = Room::generate();
        let owner_key = crate::relay::new_signing_key();
        let convite = crate::relay::RelayConfig::default()
            .link_with_pubkey(&room, &crate::relay::pubkey_hex(&owner_key));
        let acquisition = RoomAcquisition::joining(
            room.clone(),
            crate::relay::pubkey_hex(&owner_key),
            "identidade-do-transmissor".into(),
            convite.clone(),
        );
        assert!(!acquisition.is_fixed());
        assert_eq!(
            acquisition.join_seat().map(|seat| seat.link.as_str()),
            Some(convite.as_str())
        );
        let mut sessoes = vec![SessaoDireta {
            room: room.clone(),
            room_acquisition: Some(acquisition),
        }];
        let mut ids = vec![7u64];
        let mut replacing = Some(7u64);
        let mut pendente = None;

        // TROCAR TELA aberto sobre a sessão de convite: escolhe o alvo vivo.
        let plano = super::planejar_troca(&mut replacing, &ids, &mut pendente);
        let indice = match plano {
            super::PlanoTroca::Viva { indice } => indice,
            outro => panic!("troca viva esperada, veio {outro:?}"),
        };
        assert_eq!(indice, 0);
        let sala_antiga = sessoes[indice].room.clone();
        let acquisition = super::retirar_aquisicao_da_troca_propria(
            sessoes.get_mut(indice),
            &sala_antiga,
            |sessao| sessao.room_acquisition.take(),
        );
        let retry_info = super::retry_da_troca_propria(7, indice, &sala_antiga, Some(&acquisition));
        let antiga = super::remover_sessao_em(&mut sessoes, &mut ids, indice)
            .expect("sessão antiga removida antes de Session::start");
        drop(antiga);
        assert!(sessoes.is_empty());

        // Mock de Session::start: abrir captura/GPU reais varia por máquina; o
        // contrato é que a falha depois de encerrar a antiga guarde o retry.
        let falhou: Result<&str, &str> = super::finalizar_inicio_troca_propria(
            Err("falha ao capturar nova tela"),
            &mut pendente,
            Some(retry_info),
        );
        assert_eq!(falhou, Err("falha ao capturar nova tela"));
        assert!(
            pendente.is_some(),
            "falha de Session::start depois de stop_share precisa guardar o retry"
        );

        // Retry no seletor: precisa retomar a mesma sala do convite.
        let plano_retry = super::planejar_troca(&mut replacing, &ids, &mut pendente);
        let retry = match plano_retry {
            super::PlanoTroca::Retry(retry) => retry,
            outro => panic!("retry deveria retomar a sala do convite, veio {outro:?}"),
        };
        assert_eq!(retry.room, room);
        assert_eq!(retry.join_link.as_deref(), Some(convite.as_str()));
        assert_eq!(replacing, Some(7), "seletor continua aberto no retry");

        let dir = std::env::temp_dir().join(format!(
            "instscreen-swap-invite-retry-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path);
        app.cfg = AppConfig::default();
        let acquisition_retry = app
            .acquisition_de_retry_troca(&retry)
            .expect("retry reconstrói a vaga do convite");
        assert_eq!(acquisition_retry.room, room);
        assert!(!acquisition_retry.is_fixed(), "retry não vira sala própria");
        assert_eq!(
            acquisition_retry.join_seat().map(|seat| seat.link.as_str()),
            Some(convite.as_str()),
            "retry preserva o convite original"
        );

        // Sucesso limpa o retry pendente.
        let ok: Result<&str, &str> =
            super::finalizar_inicio_troca_propria(Ok("nova"), &mut pendente, None);
        assert_eq!(ok, Ok("nova"));
        assert!(pendente.is_none(), "sucesso limpa o retry pendente");

        // Cancelar o seletor (VOLTAR) limpa o retry pendente e o convite não
        // vaza para a transmissão seguinte.
        app.replacing_share = Some(7);
        app.nav = super::Intencao::Escolher;
        app.troca_retry_pendente = Some(retry);
        app.replacing_share = None;
        app.voltar();
        assert_eq!(app.tela(), super::Tela::Inicio);
        assert!(
            app.troca_retry_pendente.is_none(),
            "cancelar o seletor limpa o retry pendente"
        );
        let plano_cancelado =
            super::planejar_troca(&mut app.replacing_share, &[], &mut app.troca_retry_pendente);
        assert_eq!(plano_cancelado, super::PlanoTroca::Nenhuma);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_de_troca_fixa_reaplica_chave_do_dono_e_recusa_sala_perdida_ou_rotacionada() {
        use crate::config::AppConfig;

        let dir = std::env::temp_dir().join(format!(
            "instscreen-fixed-swap-retry-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = AppConfig {
            audio: crate::config::AudioChoice::Off,
            http_port: 0,
            brokers: vec![],
            ..Default::default()
        };
        let inicial = app
            .cfg
            .acquire_room_for_share_at(&path)
            .expect("sala fixa inicial");
        assert!(inicial.is_fixed());
        let room = inicial.room.clone();
        drop(inicial);

        let pendente = super::RetryTrocaPropria {
            alvo_id: 7,
            indice: 0,
            room: room.clone(),
            join_link: None,
            sala_fixa: true,
        };
        let retry = app
            .acquisition_de_retry_troca(&pendente)
            .expect("retry readquire a mesma sala fixa");
        assert!(
            retry.is_fixed(),
            "retry de sala fixa precisa manter o lease"
        );
        assert_eq!(retry.room, room);
        assert!(
            retry.admission_signer_hex().is_some(),
            "retry fixo precisa aplicar a chave do dono como o caminho normal"
        );
        assert_eq!(
            retry.admission_signer_hex(),
            app.cfg.owner_signing_key.as_deref(),
            "signer do retry é a chave do dono persistida"
        );
        drop(retry);

        // Outra instância tomou o lease entre a falha e o retry.
        let mut outra = AppConfig::default();
        let lease_outra = outra
            .acquire_room_for_share_at(&path)
            .expect("outra instância adquire a sala");
        assert!(lease_outra.is_fixed());
        assert_eq!(lease_outra.room, room);
        let erro = match app.acquisition_de_retry_troca(&pendente) {
            Ok(_) => panic!("sem lease próprio o retry fixo não pode virar efêmero"),
            Err(e) => e,
        };
        assert!(
            erro.contains("sala fixa") && erro.contains("não pertence"),
            "erro deve explicar que a sala fixa saiu desta instância: {erro}"
        );
        drop(lease_outra);

        // A dupla persistida foi rotacionada antes do retry.
        let mut rotacao = AppConfig::default();
        let mut lease_rot = rotacao
            .acquire_room_for_share_at(&path)
            .expect("lease para rotação");
        assert!(lease_rot.is_fixed());
        lease_rot
            .rotate_at(&mut rotacao, &path)
            .expect("rotaciona a sala fixa");
        assert_ne!(lease_rot.room, room);
        drop(lease_rot);
        let erro_rot = match app.acquisition_de_retry_troca(&pendente) {
            Ok(_) => panic!("sala fixa rotacionada não pode ser reutilizada"),
            Err(e) => e,
        };
        assert!(
            erro_rot.contains("sala fixa") && erro_rot.contains("rotacionada"),
            "erro deve explicar que a sala fixa rotacionou: {erro_rot}"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inicio_fora_do_seletor_nao_herda_troca_pendente() {
        use crate::config::{AppConfig, AudioChoice, SourceChoice};
        use crate::relay::RelayConfig;
        use crate::session::Room;

        let dir = std::env::temp_dir().join(format!(
            "instscreen-outside-swap-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("bloqueio");
        std::fs::write(&blocker, "arquivo regular, nao diretorio").unwrap();
        let blocked_path = blocker.join("config.json");
        let room = Room::generate();
        let key = crate::relay::new_signing_key();
        let convite =
            RelayConfig::default().link_with_pubkey(&room, &crate::relay::pubkey_hex(&key));
        let pendente = || super::RetryTrocaPropria {
            alvo_id: 7,
            indice: 0,
            room: room.clone(),
            join_link: Some(convite.clone()),
            sala_fixa: false,
        };

        // Transmissão comum direta fora do seletor (aba Assistir): ignora o
        // retry antigo e lê o convite atual; o link inválido falha antes de
        // GPU/captura, então o teste é determinístico em qualquer plataforma.
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(blocked_path);
        app.cfg = AppConfig {
            audio: AudioChoice::Off,
            http_port: 0,
            brokers: vec![],
            ..Default::default()
        };
        app.nav = super::Intencao::Assistir;
        app.replacing_share = Some(7);
        app.troca_retry_pendente = Some(pendente());
        app.join_link_draft = "não é um link".into();
        app.start_source_now_with_audio(
            None,
            None,
            super::RoomIntent::Resolve,
            Some(AudioChoice::Off),
        );
        assert!(
            app.replacing_share.is_none(),
            "início fora do seletor não pode carregar replacing_share"
        );
        assert!(
            app.troca_retry_pendente.is_none(),
            "início fora do seletor não pode reutilizar o retry/convite antigo"
        );
        assert!(
            app.error
                .as_deref()
                .is_some_and(|e| e.contains("Link inválido")),
            "início comum usa o convite atual, não o convite da troca: {:?}",
            app.error
        );

        // Atalho global iniciar/parar numa aba fora do seletor também descarta
        // o contexto de TROCAR TELA antes de iniciar.
        let mut atalho = super::App::test_fixture();
        atalho.cfg = AppConfig {
            source: SourceChoice::Monitor(0),
            audio: AudioChoice::Off,
            http_port: 0,
            brokers: vec![],
            ..Default::default()
        };
        atalho.monitors.clear();
        atalho.nav = super::Intencao::Escolher;
        atalho.replacing_share = Some(7);
        atalho.troca_retry_pendente = Some(pendente());
        let ctx = eframe::egui::Context::default();
        atalho.handle_cmd(&ctx, super::Cmd::Toggle);
        assert!(
            atalho.replacing_share.is_none(),
            "atalho global não pode carregar replacing_share"
        );
        assert!(
            atalho.troca_retry_pendente.is_none(),
            "atalho global não pode reutilizar o retry/convite antigo"
        );
        assert!(
            atalho
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Nenhum monitor")),
            "o início comum tentou resolver a fonte normalmente: {:?}",
            atalho.error
        );

        // Jogo em foco (atalho global/UI) também inicia uma transmissão comum:
        // descarta o contexto de TROCAR TELA antes de abrir a fonte.
        let mut jogo = super::App::test_fixture();
        jogo.cfg = AppConfig {
            source: SourceChoice::Monitor(0),
            audio: AudioChoice::Off,
            http_port: 0,
            brokers: vec![],
            ..Default::default()
        };
        jogo.monitors.clear();
        jogo.nav = super::Intencao::Assistir;
        jogo.replacing_share = Some(7);
        jogo.troca_retry_pendente = Some(pendente());
        jogo.start_smart_game_with_foreground(None, &ctx);
        assert!(
            jogo.replacing_share.is_none(),
            "Jogo em foco não pode carregar replacing_share"
        );
        assert!(
            jogo.troca_retry_pendente.is_none(),
            "Jogo em foco não pode reutilizar o retry/convite antigo"
        );
        assert!(
            jogo.error
                .as_deref()
                .is_some_and(|e| e.contains("Nenhum monitor")),
            "Jogo em foco tentou iniciar normalmente: {:?}",
            jogo.error
        );

        // Trocar de aba pelo topo (Assistir ou Transmitir) sai do seletor e
        // limpa o contexto de troca antes de qualquer início posterior.
        let mut abas = super::App::test_fixture();
        for destino in [super::Intencao::Assistir, super::Intencao::Inicio] {
            abas.nav = super::Intencao::Escolher;
            abas.replacing_share = Some(7);
            abas.troca_retry_pendente = Some(pendente());
            abas.ir_para_aba(destino);
            assert_eq!(abas.nav, destino);
            assert!(
                abas.replacing_share.is_none(),
                "mudança de aba limpa replacing_share"
            );
            assert!(
                abas.troca_retry_pendente.is_none(),
                "mudança de aba limpa o retry pendente"
            );
        }

        // Sair do seletor para Configurações limpa o contexto de troca.
        let mut config = super::App::test_fixture();
        config.nav = super::Intencao::Escolher;
        config.replacing_share = Some(7);
        config.troca_retry_pendente = Some(pendente());
        config.open_settings(super::SettingsTab::ShortcutsNet);
        assert_eq!(config.nav, super::Intencao::Config);
        assert!(
            config.replacing_share.is_none(),
            "sair do seletor limpa replacing_share"
        );
        assert!(
            config.troca_retry_pendente.is_none(),
            "sair do seletor limpa o retry pendente"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn voltar_do_seletor_descarta_portal_pendente_e_contexto_de_troca() {
        use crate::session::Room;

        let room = Room::generate();
        let retry = super::RetryTrocaPropria {
            alvo_id: 42,
            indice: 0,
            room,
            join_link: None,
            sala_fixa: false,
        };
        let mut app = super::App::test_fixture();
        app.nav = super::Intencao::Escolher;
        app.adding_share = true;
        app.replacing_share = Some(42);
        app.troca_retry_pendente = Some(retry);
        app.portal_do_seletor = true;
        app.test_portal_pending = true;
        assert!(app.share_pending(), "solicitação do portal em andamento");

        app.voltar();

        assert_eq!(app.nav, super::Intencao::Inicio);
        assert_eq!(app.tela(), super::Tela::Inicio);
        assert!(
            !app.adding_share,
            "cancelar o seletor sai do modo de adicionar tela"
        );
        assert!(
            app.replacing_share.is_none(),
            "cancelar o seletor limpa replacing_share"
        );
        assert!(
            app.troca_retry_pendente.is_none(),
            "cancelar o seletor limpa o retry pendente"
        );
        assert!(
            !app.share_pending(),
            "cancelar o seletor descarta a solicitação pendente do portal"
        );
    }

    #[test]
    fn voltar_com_adding_share_e_nav_inicio_limpa_seletor_e_descarta_portal() {
        let mut app = super::App::test_fixture();
        app.nav = super::Intencao::Inicio;
        app.adding_share = true;
        app.portal_do_seletor = true;
        app.test_portal_pending = true;
        assert!(app.share_pending(), "portal pendente antes de voltar");

        app.voltar();

        assert_eq!(app.nav, super::Intencao::Inicio);
        assert_eq!(app.tela(), super::Tela::Inicio);
        assert!(
            !app.adding_share,
            "voltar com adding_share mesmo em Início sai do modo de adicionar tela"
        );
        assert!(
            !app.share_pending(),
            "voltar com adding_share descarta a solicitação pendente do portal"
        );
    }

    #[test]
    fn ir_para_aba_durante_troca_ou_adicao_descarta_portal_e_limpa_seletor() {
        use crate::session::Room;

        for (adicionando, substituindo) in [(true, None), (false, Some(42u64))] {
            for destino in [super::Intencao::Assistir, super::Intencao::Inicio] {
                let mut app = super::App::test_fixture();
                app.nav = super::Intencao::Escolher;
                app.adding_share = adicionando;
                app.replacing_share = substituindo;
                app.troca_retry_pendente = Some(super::RetryTrocaPropria {
                    alvo_id: substituindo.unwrap_or(42),
                    indice: 0,
                    room: Room::generate(),
                    join_link: None,
                    sala_fixa: false,
                });
                app.portal_do_seletor = true;
                app.test_portal_pending = true;
                assert!(
                    app.share_pending(),
                    "portal pendente antes de trocar de aba"
                );

                app.ir_para_aba(destino);

                assert_eq!(app.nav, destino);
                assert!(!app.adding_share, "mudança de aba limpa adding_share");
                assert!(
                    app.replacing_share.is_none(),
                    "mudança de aba limpa replacing_share"
                );
                assert!(
                    app.troca_retry_pendente.is_none(),
                    "mudança de aba limpa o retry pendente"
                );
                assert!(
                    !app.share_pending(),
                    "mudança de aba durante o seletor descarta o portal pendente"
                );
            }
        }
    }

    #[test]
    fn open_settings_vindo_de_escolher_com_troca_limpa_seletor_e_retorna_inicio() {
        use crate::session::Room;

        let mut app = super::App::test_fixture();
        app.nav = super::Intencao::Escolher;
        app.adding_share = true;
        app.replacing_share = Some(7);
        app.troca_retry_pendente = Some(super::RetryTrocaPropria {
            alvo_id: 7,
            indice: 0,
            room: Room::generate(),
            join_link: None,
            sala_fixa: false,
        });
        app.portal_do_seletor = true;
        app.test_portal_pending = true;
        assert!(app.share_pending(), "portal pendente antes de abrir Config");

        app.open_settings(super::SettingsTab::Profile);

        assert_eq!(app.nav, super::Intencao::Config);
        assert_eq!(app.tela(), super::Tela::Config);
        assert!(!app.adding_share, "abrir Config sai do modo de adicionar");
        assert!(
            app.replacing_share.is_none(),
            "abrir Config a partir de TROCAR TELA limpa o alvo da troca"
        );
        assert!(
            app.troca_retry_pendente.is_none(),
            "abrir Config a partir do seletor limpa o retry pendente"
        );
        assert!(
            !app.share_pending(),
            "abrir Config a partir do seletor descarta o portal pendente"
        );

        app.voltar();

        assert_eq!(app.nav, super::Intencao::Inicio);
        assert_eq!(app.tela(), super::Tela::Inicio);
    }

    #[test]
    fn open_settings_e_ir_para_aba_fora_do_seletor_preservam_portal_pendente() {
        for origem in [super::Intencao::Config, super::Intencao::Inicio] {
            let mut app = super::App::test_fixture();
            app.nav = origem;
            app.adding_share = false;
            app.replacing_share = None;
            app.portal_do_seletor = false;
            app.test_portal_pending = true;
            #[cfg(target_os = "linux")]
            {
                app.pending_share = Some(answered_pending_share(
                    0,
                    crate::config::AudioChoice::Off,
                    false,
                ));
            }
            assert!(
                app.share_pending(),
                "portal pendente antes de open_settings"
            );

            app.open_settings(super::SettingsTab::Profile);

            assert_eq!(app.nav, super::Intencao::Config);
            assert!(
                app.share_pending(),
                "abrir Config fora do seletor preserva o pedido pendente do portal"
            );
            #[cfg(target_os = "linux")]
            assert!(
                app.pending_share.is_some(),
                "open_settings fora do seletor não descarta pending_share do portal"
            );

            for destino in [super::Intencao::Assistir, super::Intencao::Inicio] {
                let mut aba = super::App::test_fixture();
                aba.nav = origem;
                aba.adding_share = false;
                aba.replacing_share = None;
                aba.portal_do_seletor = false;
                aba.test_portal_pending = true;
                #[cfg(target_os = "linux")]
                {
                    aba.pending_share = Some(answered_pending_share(
                        0,
                        crate::config::AudioChoice::Off,
                        false,
                    ));
                }
                assert!(aba.share_pending(), "portal pendente antes de ir_para_aba");

                aba.ir_para_aba(destino);

                assert_eq!(aba.nav, destino);
                assert!(
                    aba.share_pending(),
                    "mudança de aba fora do seletor preserva o pedido pendente do portal"
                );
                #[cfg(target_os = "linux")]
                assert!(
                    aba.pending_share.is_some(),
                    "ir_para_aba fora do seletor não descarta pending_share do portal"
                );
            }
        }
    }

    #[test]
    fn portal_de_fora_do_seletor_sobrevive_entrar_e_sair_do_seletor() {
        use crate::session::Room;

        for saida in ["voltar", "config", "assistir", "inicio"] {
            let mut app = super::App::test_fixture();
            // Pedido do portal iniciado fora do seletor (ex.: "Novo link"):
            // não há contexto de seletor na criação do pedido pendente.
            app.portal_do_seletor = false;
            app.test_portal_pending = true;
            #[cfg(target_os = "linux")]
            {
                app.pending_share = Some(answered_pending_share(
                    0,
                    crate::config::AudioChoice::Off,
                    false,
                ));
            }
            assert!(
                app.share_pending(),
                "portal pendente antes de entrar no seletor ({saida})"
            );

            app.escolher();
            app.adding_share = true;
            app.replacing_share = Some(42);
            app.troca_retry_pendente = Some(super::RetryTrocaPropria {
                alvo_id: 42,
                indice: 0,
                room: Room::generate(),
                join_link: None,
                sala_fixa: false,
            });

            match saida {
                "voltar" => app.voltar(),
                "config" => app.open_settings(super::SettingsTab::Profile),
                "assistir" => app.ir_para_aba(super::Intencao::Assistir),
                _ => app.ir_para_aba(super::Intencao::Inicio),
            }

            assert!(
                !app.adding_share,
                "sair do seletor limpa adding_share ({saida})"
            );
            assert!(
                app.replacing_share.is_none(),
                "sair do seletor limpa replacing_share ({saida})"
            );
            assert!(
                app.troca_retry_pendente.is_none(),
                "sair do seletor limpa troca_retry_pendente ({saida})"
            );
            assert!(
                app.share_pending(),
                "portal pedido fora do seletor sobrevive sair do seletor ({saida})"
            );
            #[cfg(target_os = "linux")]
            assert!(
                app.pending_share.is_some(),
                "pending_share do portal pedido fora do seletor não é descartado ({saida})"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_portal_registra_origem_na_criacao_e_so_descarta_o_do_seletor() {
        // Pedido iniciado dentro do seletor: sair descarta o portal pendente.
        let mut no_seletor = super::App::test_fixture();
        no_seletor.nav = super::Intencao::Escolher;
        no_seletor.adding_share = true;
        no_seletor.start_with_room_intent(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::RoomIntent::Resolve,
        );
        assert!(
            no_seletor.pending_share.is_some(),
            "clique dentro do seletor abre o portal"
        );

        no_seletor.voltar();

        assert!(
            no_seletor.pending_share.is_none(),
            "sair do seletor descarta o portal aberto dentro dele"
        );

        // Pedido iniciado fora do seletor: entrar e sair não descarta.
        let mut fora = super::App::test_fixture();
        fora.nav = super::Intencao::Inicio;
        fora.start_with_room_intent(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::RoomIntent::Resolve,
        );
        assert!(
            fora.pending_share.is_some(),
            "clique fora do seletor abre o portal"
        );

        fora.escolher();
        // Clique duplicado dentro do seletor enquanto o portal de fora segue
        // pendente não pode reclassificar a origem do pedido.
        fora.start_with_room_intent(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::RoomIntent::Resolve,
        );
        fora.voltar();

        assert!(
            fora.pending_share.is_some(),
            "entrar e sair do seletor não descarta o portal aberto fora dele"
        );
    }

    #[test]
    fn retry_de_troca_fixa_falha_fechado_quando_chave_do_dono_nao_pode_ser_gravada() {
        use crate::config::AppConfig;

        let dir = std::env::temp_dir().join(format!(
            "instscreen-fixed-retry-no-key-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        let mut inicial = AppConfig::default();
        let acquisition = inicial
            .acquire_room_for_share_at(&path)
            .expect("sala fixa inicial sem chave do dono");
        assert!(acquisition.is_fixed());
        let room = acquisition.room.clone();
        drop(acquisition);
        // O caminho atômico da chave já é um diretório: a leitura da sala
        // fixa persistida continua funcionando, mas gravar a chave falha.
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path);
        app.cfg = AppConfig {
            audio: crate::config::AudioChoice::Off,
            http_port: 0,
            brokers: vec![],
            ..Default::default()
        };
        let pendente = super::RetryTrocaPropria {
            alvo_id: 7,
            indice: 0,
            room: room.clone(),
            join_link: None,
            sala_fixa: true,
        };

        let erro = match app.acquisition_de_retry_troca(&pendente) {
            Ok(_) => panic!("retry de sala fixa sem chave do dono precisa falhar fechado"),
            Err(e) => e,
        };

        assert!(
            erro.contains("chave do dono") && erro.contains("sala fixa"),
            "erro deve explicar que a chave do dono da sala fixa não foi garantida: {erro}"
        );
        assert!(
            app.cfg.owner_signing_key.is_none(),
            "a chave do dono não foi persistida"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_voltar_do_seletor_ignora_resposta_atrasada_do_portal() {
        use crate::config::{AppConfig, AudioChoice};

        let dir = std::env::temp_dir().join(format!(
            "instscreen-portal-voltar-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path);
        app.cfg = AppConfig {
            audio: AudioChoice::Off,
            http_port: 0,
            brokers: vec![],
            ..Default::default()
        };
        app.nav = super::Intencao::Escolher;
        app.replacing_share = Some(42);
        app.portal_do_seletor = true;
        app.pending_share = Some(answered_pending_share(0, AudioChoice::Off, false));
        assert!(
            app.pending_share.is_some(),
            "portal pendente antes de VOLTAR"
        );

        app.voltar();

        assert!(
            app.pending_share.is_none(),
            "VOLTAR cancela/descarta a solicitação do portal"
        );
        assert!(
            app.replacing_share.is_none(),
            "VOLTAR limpa o contexto de troca"
        );
        let ctx = eframe::egui::Context::default();
        app.poll_pending_share(&ctx);
        assert!(
            app.sessions.is_empty(),
            "resposta atrasada do portal não pode abrir transmissão"
        );
        assert!(
            app.error.is_none(),
            "resposta descartada não pode virar erro: {:?}",
            app.error
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trocar_tela_mantendo_mesma_webcam_nao_sofre_lock_exclusivo_e_restaura_na_falha() {
        use crate::capture::Source;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tela = Source::Monitor {
            index: 0,
            name: "Tela".into(),
            w: 1920,
            h: 1080,
        };
        let cam = Source::Webcam {
            name: "Cam".into(),
            link: "cam-exclusiva".into(),
        };
        let outra = Source::Webcam {
            name: "Outra".into(),
            link: "cam-outra".into(),
        };

        // (a) A fonte repetida é a mesma webcam ativa da sessão substituída.
        assert!(super::mesma_webcam_da_troca(Some(&cam), Some(&cam)));
        assert!(!super::mesma_webcam_da_troca(Some(&cam), Some(&outra)));
        assert!(!super::mesma_webcam_da_troca(Some(&cam), None));
        assert!(!super::mesma_webcam_da_troca(None, Some(&cam)));

        // A validação não reabre a câmera já detida; a tela nova continua validada.
        let tamanho = |fonte: &Source| -> Result<(u32, u32), String> {
            if fonte == &cam {
                Err("câmera em uso exclusivo".into())
            } else {
                Ok((1920, 1080))
            }
        };
        assert_eq!(
            super::validar_fontes_da_troca_com(Some(&tela), Some(&cam), Some(&cam), tamanho),
            Ok(()),
            "validação não pode reabrir a webcam já mantida pela sessão substituída"
        );
        assert_eq!(
            super::validar_fontes_da_troca_com(Some(&tela), Some(&outra), Some(&cam), |_| Ok((
                1280, 720
            ))),
            Ok(())
        );
        assert!(
            super::validar_fontes_da_troca_com(Some(&tela), Some(&cam), None, tamanho).is_err(),
            "sem a sessão antiga detendo a câmera, o lock real ainda aparece"
        );

        // Sessão real exige GPU/pipeline de captura; o fake modela o lock exclusivo da câmera.
        struct SessaoFalsa {
            nome: &'static str,
            webcam_ligada: bool,
            camera_em_uso: Arc<AtomicBool>,
        }
        impl super::share::AlvoToggleWebcam for SessaoFalsa {
            fn webcam_ligada(&self) -> bool {
                self.webcam_ligada
            }
            fn definir_fonte_webcam(&mut self, _fonte: Source) {}
            fn definir_webcam_ligada(&mut self, ligada: bool) -> anyhow::Result<()> {
                if ligada && self.camera_em_uso.swap(true, Ordering::Relaxed) {
                    anyhow::bail!("câmera em uso exclusivo");
                }
                if !ligada {
                    self.camera_em_uso.store(false, Ordering::Relaxed);
                }
                self.webcam_ligada = ligada;
                Ok(())
            }
        }

        // (b) Falha da nova captura restaura a webcam e o lock na sessão antiga.
        let lock = Arc::new(AtomicBool::new(true));
        let mut sessoes = vec![SessaoFalsa {
            nome: "antiga",
            webcam_ligada: true,
            camera_em_uso: lock.clone(),
        }];
        let mut ids = vec![1u64];
        let mut proximo = 2u64;
        let tentativa = super::iniciar_sessao_em_troca(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            Some(0),
            true,
            || -> Result<SessaoFalsa, String> {
                if lock.load(Ordering::Relaxed) {
                    return Err("câmera em uso exclusivo".into());
                }
                Err("falha ao capturar".into())
            },
        );
        assert_eq!(
            tentativa.err().as_deref(),
            Some("falha ao capturar"),
            "a nova sessão precisa encontrar a câmera liberada"
        );
        assert_eq!(sessoes.len(), 1);
        assert_eq!(sessoes[0].nome, "antiga");
        assert!(
            sessoes[0].webcam_ligada,
            "webcam restaurada na sessão antiga"
        );
        assert!(lock.load(Ordering::Relaxed), "lock exclusivo restaurado");

        // Sucesso: a nova sessão abre a câmera depois de a antiga liberar.
        let lock = Arc::new(AtomicBool::new(true));
        let mut sessoes = vec![SessaoFalsa {
            nome: "antiga",
            webcam_ligada: true,
            camera_em_uso: lock.clone(),
        }];
        let mut ids = vec![1u64];
        let mut proximo = 2u64;
        let lock_nova = lock.clone();
        let troca = super::iniciar_sessao_em_troca(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            Some(0),
            true,
            move || -> Result<SessaoFalsa, String> {
                if lock_nova.load(Ordering::Relaxed) {
                    return Err("câmera em uso exclusivo".into());
                }
                lock_nova.store(true, Ordering::Relaxed);
                Ok(SessaoFalsa {
                    nome: "nova",
                    webcam_ligada: true,
                    camera_em_uso: lock_nova.clone(),
                })
            },
        );
        let antiga = troca.expect("troca inicia").expect("substitui a antiga");
        assert_eq!(antiga.nome, "antiga");
        assert!(!antiga.webcam_ligada, "antiga foi pausada antes do início");
        assert_eq!(sessoes.len(), 1);
        assert_eq!(sessoes[0].nome, "nova");
        assert!(sessoes[0].webcam_ligada);
        assert!(lock.load(Ordering::Relaxed), "nova sessão detém a câmera");
    }

    #[test]
    fn troca_com_webcam_unica_recusada_aborta_antes_de_iniciar_e_preserva_antiga() {
        use crate::capture::Source;

        struct SessaoSoWebcam {
            nome: &'static str,
            webcam_ligada: bool,
        }
        impl super::share::AlvoToggleWebcam for SessaoSoWebcam {
            fn webcam_ligada(&self) -> bool {
                self.webcam_ligada
            }
            fn definir_fonte_webcam(&mut self, _fonte: Source) {}
            fn definir_webcam_ligada(&mut self, ligada: bool) -> anyhow::Result<()> {
                if !ligada {
                    anyhow::bail!("Não é possível desligar a única fonte da sessão.");
                }
                self.webcam_ligada = true;
                Ok(())
            }
        }

        let mut sessoes = vec![SessaoSoWebcam {
            nome: "antiga",
            webcam_ligada: true,
        }];
        let mut ids = vec![7u64];
        let mut proximo = 8u64;
        let mut iniciar_chamado = false;
        let resultado = super::iniciar_sessao_em_troca(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            Some(0),
            true,
            || -> Result<SessaoSoWebcam, String> {
                iniciar_chamado = true;
                Ok(SessaoSoWebcam {
                    nome: "nova",
                    webcam_ligada: true,
                })
            },
        );
        let erro = match resultado {
            Err(e) => e,
            Ok(_) => panic!("pausar a webcam deve falhar antes de iniciar a nova sessão"),
        };
        assert!(
            erro.contains("webcam") && erro.contains("única fonte"),
            "erro claro sobre a webcam recusada: {erro}"
        );
        assert!(
            !iniciar_chamado,
            "não pode chamar iniciar com a câmera ainda ocupada"
        );
        assert_eq!(sessoes.len(), 1);
        assert_eq!(sessoes[0].nome, "antiga");
        assert!(
            sessoes[0].webcam_ligada,
            "sessão antiga precisa continuar intacta"
        );
        assert_eq!(ids, vec![7]);
        assert_eq!(proximo, 8, "id não é consumido quando a pausa falha");
    }

    #[test]
    fn troca_sem_restaurar_webcam_reporta_erro_do_inicio_e_da_restauracao() {
        use crate::capture::Source;

        struct SessaoComFalhaDeRestauracao {
            nome: &'static str,
            webcam_ligada: bool,
        }
        impl super::share::AlvoToggleWebcam for SessaoComFalhaDeRestauracao {
            fn webcam_ligada(&self) -> bool {
                self.webcam_ligada
            }
            fn definir_fonte_webcam(&mut self, _fonte: Source) {}
            fn definir_webcam_ligada(&mut self, ligada: bool) -> anyhow::Result<()> {
                if ligada {
                    anyhow::bail!("falha ao religar webcam");
                }
                self.webcam_ligada = false;
                Ok(())
            }
        }

        let mut sessoes = vec![SessaoComFalhaDeRestauracao {
            nome: "antiga",
            webcam_ligada: true,
        }];
        let mut ids = vec![11u64];
        let mut proximo = 12u64;
        let resultado = super::iniciar_sessao_em_troca(
            &mut sessoes,
            &mut ids,
            &mut proximo,
            Some(0),
            true,
            || -> Result<SessaoComFalhaDeRestauracao, String> {
                Err("falha ao capturar nova tela".into())
            },
        );
        let erro = match resultado {
            Err(e) => e,
            Ok(_) => panic!("iniciar deveria falhar"),
        };
        assert!(
            erro.contains("falha ao capturar nova tela"),
            "erro da nova captura precisa aparecer: {erro}"
        );
        assert!(
            erro.contains("falha ao religar webcam"),
            "erro da restauração da webcam precisa aparecer: {erro}"
        );
        assert_eq!(sessoes.len(), 1);
        assert_eq!(sessoes[0].nome, "antiga");
        assert!(
            !sessoes[0].webcam_ligada,
            "a webcam ficou pausada porque a restauração falhou"
        );
        assert_eq!(ids, vec![11]);
        assert_eq!(proximo, 12);
    }

    #[test]
    fn novo_link_na_sala_do_dono_ignora_convite_e_reinicia_na_sala_fixa() {
        use crate::session::Room;

        let fixa = Room {
            id: "sala-fixa".into(),
            token: "token-fixo".into(),
        };
        let externa = Room {
            id: "sala-externa".into(),
            token: "token-externo".into(),
        };
        let convite = "instscreen://sala/externa#t=segredo".to_string();
        // NOVO LINK na sala do dono usa RoomIntent::Rotate e nunca consome o
        // convite colado no picker nem o snapshot capturado no clique.
        let mut captured = Some(Some(convite.clone()));
        let draft = convite.clone();
        assert_eq!(
            super::convite_para_inicio(&super::RoomIntent::Rotate, false, &mut captured, &draft),
            None
        );
        assert_eq!(captured, Some(Some(convite.clone())), "captured intacto");
        assert_eq!(draft, convite, "join_link_draft intacto");
        assert!(super::RoomIntent::Rotate.decide_sala_fixa());
        assert!(!super::RoomIntent::Rotate.consome_convite());
        // A rotação do dono continua na sala fixa nova, ignorando a externa.
        let (sala, via_dono) = super::sala_da_troca(&fixa, Some(&fixa));
        assert_eq!(sala, fixa, "reinicia na sala fixa, não na sala do convite");
        assert_eq!(sala, fixa);
        assert_ne!(sala, externa);
        assert!(via_dono, "rotação do dono usa o publicador do dono");
        // E TROCAR TELA com convite colado também preserva o convite e a sala.
        let mut captured_troca = Some(Some(convite.clone()));
        let draft_troca = convite.clone();
        assert_eq!(
            super::convite_para_inicio(
                &super::RoomIntent::Resolve,
                true,
                &mut captured_troca,
                &draft_troca
            ),
            None
        );
        assert_eq!(captured_troca, Some(Some(convite.clone())));
        assert_eq!(draft_troca, convite);
    }

    #[test]
    fn signal_levels() {
        assert_eq!(signal_level(false, Some(10), None), 0);
        assert_eq!(signal_level(true, Some(300), None), 1);
        assert_eq!(signal_level(true, Some(10), Some(8.0)), 1);
        assert_eq!(signal_level(true, Some(150), Some(0.0)), 2);
        assert_eq!(signal_level(true, Some(20), Some(0.2)), 3);
    }

    #[test]
    fn explicit_audio_choice_overrides_exclude_mode_for_current_ui() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        fn fake_app(exe: &str) -> Result<(u32, String), String> {
            Ok((123, exe.trim_end_matches(".exe").to_string()))
        }

        let mut cfg = AppConfig {
            audio: AudioChoice::Apps(vec!["game.exe".into()]),
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        assert_eq!(
            super::resolve_audio_with(&cfg, fake_app),
            Ok(AudioMode::Apps(vec![(123, "game".into())])),
            "share.rs still writes only cfg.audio, so an explicit list must win over Exclude"
        );

        cfg.audio = AudioChoice::App("game.exe".into());
        assert_eq!(
            super::resolve_audio_with(&cfg, fake_app),
            Ok(AudioMode::Apps(vec![(123, "game".into())]))
        );

        cfg.audio = AudioChoice::Off;
        assert_eq!(
            super::resolve_audio_with(&cfg, fake_app),
            Ok(AudioMode::Off),
            "Off always wins"
        );

        cfg.audio = AudioChoice::Apps(Vec::new());
        assert_eq!(
            super::resolve_audio_with(&cfg, fake_app),
            Err("Escolha pelo menos um app para o áudio.".into()),
            "an empty app list cannot fall back to Exclude capture"
        );

        for mode in [AudioAppMode::Exclude, AudioAppMode::Include] {
            cfg.audio_app_mode = mode;
            for audio in [AudioChoice::Auto, AudioChoice::System] {
                cfg.audio = audio;
                assert_eq!(
                    super::resolve_audio_with(&cfg, fake_app),
                    Ok(AudioMode::ExcludeApps(vec!["discord".into()])),
                    "Auto/System from the current UI always resolve to the exclusion rule"
                );
            }
            cfg.audio = AudioChoice::Apps(Vec::new());
            assert_eq!(
                super::resolve_audio_with(&cfg, fake_app),
                Err("Escolha pelo menos um app para o áudio.".into())
            );
        }
    }

    #[test]
    fn include_mode_never_resolves_own_pid() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let own = std::process::id();
        let resolve = |exe: &str| {
            if exe == "self.exe" {
                Ok((own, "instscreen".to_string()))
            } else {
                Ok((456, exe.trim_end_matches(".exe").to_string()))
            }
        };
        let mut cfg = AppConfig {
            audio: AudioChoice::Apps(vec!["self.exe".into(), "game.exe".into()]),
            audio_app_mode: AudioAppMode::Include,
            ..Default::default()
        };
        assert_eq!(
            super::resolve_audio_with(&cfg, resolve),
            Ok(AudioMode::Apps(vec![(456, "game".into())])),
            "the own PID must be filtered out of Include mode"
        );

        cfg.audio = AudioChoice::Apps(vec!["self.exe".into()]);
        assert_eq!(
            super::resolve_audio_with(&cfg, resolve),
            Err("Escolha pelo menos um app para o áudio.".into()),
            "an Include list containing only our own PID cannot capture anything"
        );
    }

    #[test]
    fn webcam_only_start_skips_audio_resolution() {
        use crate::audio::AudioMode;
        use crate::config::{AudioAppMode, AudioChoice};

        let mut app = super::App::test_fixture();
        app.cfg.audio = AudioChoice::Apps(Vec::new());
        app.cfg.audio_app_mode = AudioAppMode::Include;

        assert_eq!(
            app.resolve_start_audio(false),
            Ok(AudioMode::Off),
            "webcam-only não pode depender de resolve_audio nem bloquear com Include vazio"
        );
        assert_eq!(
            app.resolve_audio(),
            Err("Escolha pelo menos um app para o áudio.".into()),
            "resolve_audio ainda rejeita Include vazio"
        );
        assert_eq!(
            app.resolve_start_audio(true),
            Ok(AudioMode::Off),
            "config legada com Include vazio inicia silenciosa em vez de bloquear"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn smart_share_restore_from_off_re_resolves_current_pid() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let cfg_off = AppConfig {
            audio: AudioChoice::Off,
            audio_app_mode: AudioAppMode::Exclude,
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&cfg_off, &included);
        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            ..Default::default()
        };
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_apply(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![AudioMode::Off],
                session_override_modes: vec![Some(AudioChoice::Apps(vec!["game.exe".into()]))],
                restoring_from_off: true,
                sync_audio: false,
                empty_include_falls_back_off: false,
            },
            |_| Ok(()),
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        let (pid, name) = super::widgets::app_audio("game.exe").expect("resolução atual de game");
        assert_eq!(result, Ok(()));
        assert_ne!(
            calls,
            vec![(0, AudioMode::Apps(vec![(7, "game".into())]))],
            "não pode reaplicar o PID antigo"
        );
        assert_eq!(
            calls,
            vec![(0, AudioMode::Apps(vec![(pid, name)]))],
            "restaurar do Off re-resolve o app para o PID atual"
        );
    }

    #[test]
    fn smart_share_restore_from_off_resolution_failure_rolls_back() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let cfg_off = AppConfig {
            audio: AudioChoice::Off,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&cfg_off, &included);
        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["zoom".into()],
            ..Default::default()
        };
        let unresolved = AudioChoice::Apps(Vec::new());
        let mut calls = Vec::new();
        let mut persisted = false;
        let result = super::apply_audio_rule_apply(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![
                    AudioMode::ExcludeApps(vec!["discord".into()]),
                    AudioMode::Off,
                ],
                session_override_modes: vec![None, Some(unresolved)],
                restoring_from_off: true,
                sync_audio: false,
                empty_include_falls_back_off: false,
            },
            |_| {
                persisted = true;
                Ok(())
            },
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        assert_eq!(
            result,
            Err("Escolha pelo menos um app para o áudio.".into()),
            "falha ao re-resolver o override deve propagar erro"
        );
        assert!(
            !persisted,
            "não pode persistir depois de falhar a resolução"
        );
        assert!(
            calls.is_empty(),
            "nenhuma sessão pode ser reconfigurada quando a pré-resolução falha"
        );
        assert_eq!(cfg.audio, AudioChoice::Off, "rollback de cfg.audio");
        assert_eq!(
            cfg.audio_excluded_apps,
            vec!["discord".to_string()],
            "rollback das exclusões"
        );
    }

    #[test]
    fn smart_share_restore_from_off_app_closed_reports_error_rolls_back_and_never_uses_stale_pid() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let cfg_off = AppConfig {
            audio: AudioChoice::Off,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&cfg_off, &included);
        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["zoom".into()],
            ..Default::default()
        };
        let desired = AudioMode::ExcludeApps(vec!["zoom".into()]);
        let mut calls = Vec::new();
        let mut persisted = false;
        let result = super::apply_audio_rule_apply_with_resolvers(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![
                    AudioMode::ExcludeApps(vec!["discord".into()]),
                    AudioMode::Off,
                ],
                session_override_modes: vec![
                    None,
                    Some(AudioChoice::Apps(vec!["game.exe".into()])),
                ],
                restoring_from_off: true,
                sync_audio: false,
                empty_include_falls_back_off: false,
            },
            |_| Ok(desired.clone()),
            |choice, _| match choice {
                AudioChoice::Apps(apps) if apps.iter().any(|exe| exe == "game.exe") => {
                    Err("game.exe não está aberto.".into())
                }
                _ => Ok(AudioMode::Off),
            },
            |_| {
                persisted = true;
                Ok(())
            },
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        assert_eq!(result, Err("game.exe não está aberto.".into()));
        assert!(!persisted, "falha do app fechado não pode persistir");
        assert!(
            calls.is_empty(),
            "nenhuma sessão reconfigurada na falha de resolução e nunca aplica o PID antigo"
        );
        assert!(!calls.iter().any(|(_, mode)| {
            matches!(mode, AudioMode::Apps(apps) if apps.iter().any(|(pid, _)| *pid == 7))
        }));
        assert_eq!(cfg.audio, AudioChoice::Off);
        assert_eq!(cfg.audio_excluded_apps, vec!["discord".to_string()]);
    }

    #[test]
    fn smart_share_restore_from_off_resolution_failure_skips_all_reconfigure() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let mut cfg = AppConfig {
            audio: AudioChoice::Off,
            audio_app_mode: AudioAppMode::Include,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = vec!["old.exe".to_string()];
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio = AudioChoice::Auto;
        cfg.audio_excluded_apps = vec!["zoom".into()];
        included = vec!["new.exe".to_string()];
        let previous = AudioMode::ExcludeApps(vec!["discord".into()]);
        let desired = AudioMode::ExcludeApps(vec!["zoom".into()]);
        let mut calls = Vec::new();
        let mut persisted = false;
        let result = super::apply_audio_rule_apply_with_resolvers(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![previous, AudioMode::Off],
                session_override_modes: vec![
                    None,
                    Some(AudioChoice::Apps(vec!["closed.exe".into()])),
                ],
                restoring_from_off: true,
                sync_audio: false,
                empty_include_falls_back_off: false,
            },
            |_| Ok(desired.clone()),
            // Mock de resolução: executável fechado é uma falha difícil de provocar aqui.
            |choice, _| match choice {
                AudioChoice::Apps(apps) if apps.iter().any(|exe| exe == "closed.exe") => {
                    Err("closed.exe não está aberto.".into())
                }
                _ => Ok(AudioMode::Off),
            },
            |_| {
                persisted = true;
                Ok(())
            },
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        assert_eq!(result, Err("closed.exe não está aberto.".into()));
        assert!(!persisted, "falha de resolução não pode persistir");
        assert!(
            calls.is_empty(),
            "sessão normal não pode reconfigurar antes de todas resolverem: {calls:?}"
        );
        assert_eq!(cfg.audio, AudioChoice::Off, "snapshot restaura cfg.audio");
        assert_eq!(cfg.audio_app_mode, AudioAppMode::Include);
        assert_eq!(cfg.audio_excluded_apps, vec!["discord".to_string()]);
        assert_eq!(
            included,
            vec!["old.exe".to_string()],
            "snapshot restaura included"
        );
    }

    #[test]
    fn failed_live_audio_reconfigure_rolls_back_each_session_previous_mode() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let mut cfg = AppConfig {
            audio: AudioChoice::System,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = vec!["old.exe".to_string()];
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);

        // Estado já mutado pelo setter antes de apply_audio_change. `audio`
        // Off e modo Include exercitam o rollback sem lookup de processos.
        cfg.audio = AudioChoice::Off;
        cfg.audio_app_mode = AudioAppMode::Include;
        cfg.audio_excluded_apps = vec!["zoom".into()];
        included = vec!["game.exe".into()];

        // Cada sessão tem seu próprio modo efetivo, divergente do modo global
        // resolvido pela config anterior (ExcludeApps(["discord"])).
        let game_only = AudioMode::Apps(vec![(42, "game.exe".into())]);
        let other_mode = AudioMode::ExcludeApps(vec!["zoom".into()]);
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_transaction(
            &mut cfg,
            &mut included,
            snapshot,
            vec![game_only.clone(), other_mode.clone()],
            |i, mode| {
                calls.push((i, mode.clone()));
                if i == 1 && mode == &AudioMode::Off {
                    Err("captura ocupada".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result, Err("captura ocupada".into()));
        assert_eq!(cfg.audio, AudioChoice::System, "rollback de cfg.audio");
        assert_eq!(
            cfg.audio_app_mode,
            AudioAppMode::Exclude,
            "rollback de cfg.audio_app_mode"
        );
        assert_eq!(
            cfg.audio_excluded_apps,
            vec!["discord".to_string()],
            "rollback de audio_excluded_apps"
        );
        assert_eq!(
            included,
            vec!["old.exe".to_string()],
            "rollback do espelho audio_included_apps"
        );
        assert_eq!(
            calls,
            vec![
                (0, AudioMode::Off),
                (1, AudioMode::Off),
                (0, game_only),
                (1, other_mode),
            ],
            "cada sessão volta ao seu próprio modo anterior, não ao global"
        );
    }

    #[test]
    fn live_audio_rule_resolution_failure_reports_error_and_rolls_back() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = vec!["old.exe".to_string()];
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);

        // Regra Include sem nenhum app: a mesma que o início rejeita.
        cfg.audio = AudioChoice::Apps(Vec::new());
        cfg.audio_app_mode = AudioAppMode::Include;
        cfg.audio_before_off = None;
        included.clear();

        let mut calls = Vec::new();
        let result = super::apply_audio_rule_transaction(
            &mut cfg,
            &mut included,
            snapshot,
            vec![AudioMode::ExcludeApps(vec!["zoom".into()])],
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        assert_eq!(
            result,
            Err("Escolha pelo menos um app para o áudio.".into()),
            "falha de resolução deve ser reportada, não virar Off"
        );
        assert!(
            calls.is_empty(),
            "sessão não pode ser reconfigurada para Off quando a regra não resolve: {calls:?}"
        );
        assert_eq!(cfg.audio, AudioChoice::Auto, "rollback de cfg.audio");
        assert_eq!(cfg.audio_app_mode, AudioAppMode::Exclude);
        assert_eq!(cfg.audio_excluded_apps, vec!["discord".to_string()]);
        assert_eq!(included, vec!["old.exe".to_string()]);
    }

    #[test]
    fn failed_rollback_restore_falls_back_to_off_and_reports_error() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let mut cfg = AppConfig {
            audio: AudioChoice::System,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = vec!["old.exe".to_string()];
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio = AudioChoice::Auto;
        cfg.audio_excluded_apps = vec!["zoom".into()];
        let desired = AudioMode::ExcludeApps(vec!["zoom".into()]);
        let game_only = AudioMode::Apps(vec![(7, "game.exe".into())]);
        let other_mode = AudioMode::System;
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_transaction(
            &mut cfg,
            &mut included,
            snapshot,
            vec![game_only.clone(), other_mode.clone()],
            |i, mode| {
                calls.push((i, mode.clone()));
                if i == 1 && mode == &desired {
                    Err("falha desejada".into())
                } else if i == 0 && mode == &game_only {
                    Err("rollback falhou".into())
                } else {
                    Ok(())
                }
            },
        );
        let err = result.expect_err("deve reportar a falha original com o rollback");
        assert!(err.contains("falha desejada"), "erro original: {err}");
        assert!(
            err.contains("sessão 0"),
            "sessão com restauração falha: {err}"
        );
        assert!(
            err.contains("rollback falhou"),
            "detalhe da restauração: {err}"
        );
        assert!(
            err.contains("AudioMode::Off"),
            "fallback fail-closed: {err}"
        );
        assert_eq!(cfg.audio, AudioChoice::System);
        assert_eq!(cfg.audio_excluded_apps, vec!["discord".to_string()]);
        assert_eq!(
            calls,
            vec![
                (0, desired.clone()),
                (1, desired),
                (0, game_only),
                (0, AudioMode::Off),
                (1, other_mode),
            ],
            "falha na restauração força Off fail-closed e ainda restaura as demais"
        );
    }

    fn audio_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-app-audio-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn pc_audio_off_silences_smart_share_sessions_too() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let mut cfg = AppConfig {
            audio: AudioChoice::Off,
            audio_app_mode: AudioAppMode::Include,
            ..Default::default()
        };
        let mut included = vec!["game.exe".to_string()];
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        let normal = AudioMode::ExcludeApps(vec!["discord".into()]);
        let smart = AudioMode::Apps(vec![(0, "game".into())]);
        let mut calls = Vec::new();
        let mut persisted = false;
        let result = super::apply_audio_rule_apply(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![normal, smart.clone()],
                session_override_modes: vec![
                    None,
                    Some(AudioChoice::Apps(vec!["game.exe".into()])),
                ],
                restoring_from_off: false,
                sync_audio: false,
                empty_include_falls_back_off: false,
            },
            |cfg| {
                persisted = true;
                assert_eq!(cfg.audio, AudioChoice::Off);
                Ok(())
            },
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        assert_eq!(result, Ok(()));
        assert!(persisted);
        assert_eq!(
            calls,
            vec![(0, AudioMode::Off), (1, AudioMode::Off)],
            "desligar Áudio do PC silencia também a sessão Smart Share"
        );
    }

    #[test]
    fn pc_audio_off_rollback_restores_smart_share_own_mode() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio_before_off = Some(cfg.audio.clone());
        cfg.audio = AudioChoice::Off;
        let normal = AudioMode::ExcludeApps(vec!["discord".into()]);
        let smart = AudioMode::Apps(vec![(42, "game.exe".into())]);
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_apply(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![normal.clone(), smart.clone()],
                session_override_modes: vec![
                    None,
                    Some(AudioChoice::Apps(vec!["game.exe".into()])),
                ],
                restoring_from_off: false,
                sync_audio: false,
                empty_include_falls_back_off: false,
            },
            |_| Err("disco cheio".into()),
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        assert_eq!(result, Err("disco cheio".into()));
        assert_eq!(
            calls,
            vec![
                (0, AudioMode::Off),
                (1, AudioMode::Off),
                (0, normal),
                (1, smart),
            ],
            "rollback devolve cada sessão tocada, inclusive Smart Share, ao próprio modo"
        );
        assert_eq!(cfg.audio, AudioChoice::Auto, "rollback de cfg.audio");
    }

    #[test]
    fn non_off_rule_change_still_skips_smart_share_session() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio_excluded_apps.push("zoom".into());
        let normal = AudioMode::ExcludeApps(vec!["discord".into(), "zoom".into()]);
        let smart = AudioMode::Apps(vec![(0, "game".into())]);
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_apply(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![normal.clone(), smart.clone()],
                session_override_modes: vec![
                    None,
                    Some(AudioChoice::Apps(vec!["game.exe".into()])),
                ],
                restoring_from_off: false,
                sync_audio: true,
                empty_include_falls_back_off: false,
            },
            |_| Ok(()),
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        assert_eq!(result, Ok(()));
        assert_eq!(
            calls,
            vec![(0, normal)],
            "mudança de lista/modo com áudio ligado continua pulando a sessão Smart Share"
        );
        assert_eq!(cfg.audio, AudioChoice::Auto);
    }

    #[test]
    fn excluding_last_included_app_by_warning_persists_off_and_allows_new_start() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let dir = audio_test_dir("last-include-warning");
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg.audio = AudioChoice::Apps(vec!["Teams.exe".into()]);
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.audio_included_apps = vec!["Teams.exe".into()];
        app.active_audio_sessions = vec![("Teams.exe".into(), 0.8)];

        app.exclude_warned_audio_app("Teams.exe");

        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Off,
            "excluir o último app Include pelo aviso vira Off"
        );
        assert!(app.audio_included_apps.is_empty());
        let disk = AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
            .expect("config válido em disco");
        assert_eq!(
            disk.audio,
            AudioChoice::Off,
            "o disco não pode guardar AudioChoice::Apps([])"
        );
        assert_eq!(
            app.resolve_start_audio(true),
            Ok(AudioMode::Off),
            "um novo compartilhamento resolve sem falhar"
        );
        let mut restarted = super::App::test_fixture();
        restarted.test_config_path = Some(path.clone());
        restarted.cfg = disk;
        assert_eq!(restarted.resolve_start_audio(true), Ok(AudioMode::Off));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn excluding_last_included_app_with_live_session_persists_off() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let mut cfg = AppConfig {
            audio: AudioChoice::Apps(vec!["Teams.exe".into()]),
            audio_app_mode: AudioAppMode::Include,
            ..Default::default()
        };
        let mut included = vec!["Teams.exe".to_string()];
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        included.clear();
        let mut persisted_audio = None;
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_apply(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![AudioMode::ExcludeApps(vec!["zoom".into()])],
                session_override_modes: vec![None],
                restoring_from_off: false,
                sync_audio: true,
                empty_include_falls_back_off: true,
            },
            |cfg| {
                persisted_audio = Some(cfg.audio.clone());
                Ok(())
            },
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );

        assert_eq!(result, Ok(()));
        assert_eq!(
            persisted_audio,
            Some(AudioChoice::Off),
            "persistir deve receber Off, nunca Apps([])"
        );
        assert_eq!(cfg.audio, AudioChoice::Off);
        assert_eq!(calls, vec![(0, AudioMode::Off)]);
    }

    #[test]
    fn include_mode_switch_with_live_share_and_no_included_apps_waits_for_first_app() {
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let dir = audio_test_dir("include-live-switch");
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.audio_included_apps.clear();
        // Capacidade de sessão ao vivo sem pipeline real de captura.
        app.test_live_sessions = true;
        assert!(app.test_live_sessions);

        assert!(app.set_audio_app_mode_with(AudioAppMode::Include, None));
        assert_eq!(
            app.cfg.audio_app_mode,
            AudioAppMode::Include,
            "trocar Exclude -> Include com transmissão ativa fica em Include"
        );
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Off,
            "Include vazio silencia a captura em vez de manter a regra antiga"
        );
        assert!(
            app.audio_app_controls_enabled(),
            "controles precisam continuar abertos para escolher o primeiro app"
        );
        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);

        assert!(app.set_audio_app_listed_with("game.exe", true, None));
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Include);
        assert_eq!(app.cfg.audio, AudioChoice::Apps(vec!["game.exe".into()]));
        assert!(app.error.is_none(), "erro: {:?}", app.error);
        let disk = AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
            .expect("config válido em disco");
        assert_eq!(disk.audio_app_mode, AudioAppMode::Include);
        assert_eq!(disk.audio, AudioChoice::Apps(vec!["game.exe".into()]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_rule_fix_empty_include_switch_persists_off_and_first_app_starts_include() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let dir = audio_test_dir("fix-empty-include-switch");
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.audio_included_apps.clear();
        app.test_live_sessions = true;

        assert!(app.set_audio_app_mode_with(AudioAppMode::Include, None));
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Include);
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Off,
            "Include vazio durante transmissão silencia a captura em vez de manter a regra antiga"
        );
        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        assert!(
            app.audio_app_controls_enabled(),
            "controles precisam continuar abertos para escolher o primeiro app"
        );
        let disk = AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
            .expect("config válido em disco");
        assert_eq!(disk.audio_app_mode, AudioAppMode::Include);
        assert_eq!(
            disk.audio,
            AudioChoice::Off,
            "disco guarda Off, nunca Apps([])"
        );

        assert!(app.set_audio_app_listed_with("game.exe", true, None));
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Include);
        assert_eq!(app.cfg.audio, AudioChoice::Apps(vec!["game.exe".into()]));
        assert!(
            app.error.is_none(),
            "erro ao adicionar app: {:?}",
            app.error
        );
        let disk = AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
            .expect("config válido em disco");
        assert_eq!(disk.audio, AudioChoice::Apps(vec!["game.exe".into()]));

        // Sessão ativa: trocar Exclude -> Include vazio silencia a captura.
        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["zoom".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio_app_mode = AudioAppMode::Include;
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_apply_with(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![AudioMode::ExcludeApps(vec!["zoom".into()])],
                session_override_modes: vec![None],
                restoring_from_off: false,
                sync_audio: true,
                empty_include_falls_back_off: false,
            },
            |_| Ok(AudioMode::Off),
            |cfg| {
                assert_eq!(cfg.audio, AudioChoice::Off);
                Ok(())
            },
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(calls, vec![(0, AudioMode::Off)]);

        // Adicionar o primeiro app liga a captura Include.
        let mut cfg = AppConfig {
            audio: AudioChoice::Apps(vec!["game.exe".into()]),
            audio_app_mode: AudioAppMode::Include,
            ..Default::default()
        };
        let mut included = vec!["game.exe".to_string()];
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        let smart = AudioMode::Apps(vec![(7, "game".into())]);
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_apply_with(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![AudioMode::Off],
                session_override_modes: vec![None],
                restoring_from_off: false,
                sync_audio: true,
                empty_include_falls_back_off: true,
            },
            |cfg| match &cfg.audio {
                AudioChoice::Apps(list) if list.is_empty() => {
                    Err("Escolha pelo menos um app para o áudio.".into())
                }
                _ => Ok(smart.clone()),
            },
            |_| Ok(()),
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(calls, vec![(0, smart)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_include_to_exclude_restores_auto_clears_pending_and_persists() {
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let dir = audio_test_dir("pending-include-to-exclude");
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg.audio = AudioChoice::Off;
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.audio_included_apps.clear();
        app.audio_include_pending_selection = true;
        app.cfg.save_to(&path);

        assert!(
            app.set_audio_app_mode_with(AudioAppMode::Exclude, None),
            "trocar Include pendente -> Exclude deve aplicar"
        );
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Auto,
            "pendência Include -> Exclude religa o áudio do PC em Auto"
        );
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Exclude);
        assert!(!app.audio_include_pending_selection);
        assert_eq!(app.cfg.audio_excluded_apps, vec!["zoom".to_string()]);
        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        let disk = AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
            .expect("config válido em disco");
        assert_eq!(disk.audio, AudioChoice::Auto);
        assert_eq!(disk.audio_app_mode, AudioAppMode::Exclude);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_include_restore_default_restores_auto_clears_pending_and_persists() {
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let dir = audio_test_dir("pending-include-restore-default");
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg.audio = AudioChoice::Off;
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.cfg.audio_excluded_apps = vec!["custom.exe".into()];
        app.audio_included_apps.clear();
        app.audio_include_pending_selection = true;
        app.cfg.save_to(&path);

        assert!(
            app.restore_default_audio_apps_with(None),
            "Restaurar padrão durante Include pendente deve aplicar"
        );
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Auto,
            "Restaurar padrão durante pendência religa o áudio do PC em Auto"
        );
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Exclude);
        assert!(!app.audio_include_pending_selection);
        assert_eq!(
            app.cfg.audio_excluded_apps,
            crate::audio::default_call_apps()
        );
        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        let disk = AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
            .expect("config válido em disco");
        assert_eq!(disk.audio, AudioChoice::Auto);
        assert_eq!(disk.audio_app_mode, AudioAppMode::Exclude);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_pc_audio_off_stays_off_when_switching_to_exclude_or_restoring_defaults() {
        use crate::config::{AudioAppMode, AudioChoice};

        let mut app = super::App::test_fixture();
        app.cfg.audio = AudioChoice::Off;
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.audio_included_apps = vec!["game.exe".into()];
        app.audio_include_pending_selection = false;
        app.cfg.audio_excluded_apps = vec!["custom.exe".into()];

        assert!(app.set_audio_app_mode_with(AudioAppMode::Exclude, None));
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Off,
            "Off explícito não pode ser religado ao trocar para Exclude"
        );
        assert!(!app.audio_include_pending_selection);
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Exclude);

        assert!(app.restore_default_audio_apps_with(None));
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Off,
            "Off explícito não pode ser religado por Restaurar padrão"
        );
        assert!(!app.audio_include_pending_selection);
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Exclude);
    }

    #[test]
    fn include_empty_transitions_exercise_real_reconfigure_callback() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        fn apply_step(
            cfg: &mut AppConfig,
            included: &mut Vec<String>,
            snapshot: super::AudioRuleSnapshot,
            live: &mut AudioMode,
            calls: &mut Vec<AudioMode>,
            restoring_from_off: bool,
        ) -> Result<(), String> {
            super::apply_audio_rule_apply_with(
                cfg,
                included,
                snapshot,
                super::AudioRuleApply {
                    session_modes: vec![live.clone()],
                    session_override_modes: vec![None],
                    restoring_from_off,
                    sync_audio: true,
                    empty_include_falls_back_off: true,
                },
                |cfg| match &cfg.audio {
                    AudioChoice::Off => Ok(AudioMode::Off),
                    AudioChoice::Auto | AudioChoice::System => {
                        Ok(AudioMode::ExcludeApps(cfg.audio_excluded_apps.clone()))
                    }
                    AudioChoice::Apps(list) if list.is_empty() => {
                        Err("Escolha pelo menos um app para o áudio.".into())
                    }
                    AudioChoice::Apps(list) => Ok(AudioMode::Apps(
                        list.iter()
                            .map(|exe| (0, exe.trim_end_matches(".exe").to_string()))
                            .collect(),
                    )),
                    AudioChoice::App(exe) => Ok(AudioMode::Apps(vec![(
                        0,
                        exe.trim_end_matches(".exe").to_string(),
                    )])),
                },
                |_| Ok(()),
                |_i, mode| {
                    calls.push(mode.clone());
                    *live = mode.clone();
                    Ok(())
                },
            )
        }

        // Fluxo 1: Exclude -> Include vazio (Off) -> Include com app.
        let mut calls = Vec::new();
        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["zoom".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let mut live = AudioMode::ExcludeApps(vec!["zoom".into()]);
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio_app_mode = AudioAppMode::Include;
        apply_step(
            &mut cfg,
            &mut included,
            snapshot,
            &mut live,
            &mut calls,
            false,
        )
        .unwrap();
        assert_eq!(cfg.audio, AudioChoice::Off);
        assert_eq!(live, AudioMode::Off, "callback real silencia a sessão");
        assert_eq!(calls, vec![AudioMode::Off]);

        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        included.push("game.exe".into());
        cfg.audio = AudioChoice::Apps(included.clone());
        apply_step(
            &mut cfg,
            &mut included,
            snapshot,
            &mut live,
            &mut calls,
            true,
        )
        .unwrap();
        assert_eq!(cfg.audio, AudioChoice::Apps(vec!["game.exe".into()]));
        assert_eq!(
            live,
            AudioMode::Apps(vec![(0, "game".into())]),
            "callback real liga Include com o app escolhido"
        );
        assert_eq!(
            calls,
            vec![AudioMode::Off, AudioMode::Apps(vec![(0, "game".into())])]
        );

        // Fluxo 2: Exclude -> Include vazio -> Exclude (pendência restaura Auto).
        calls.clear();
        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["discord".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let mut live = AudioMode::ExcludeApps(vec!["discord".into()]);
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio_app_mode = AudioAppMode::Include;
        apply_step(
            &mut cfg,
            &mut included,
            snapshot,
            &mut live,
            &mut calls,
            false,
        )
        .unwrap();
        assert_eq!(live, AudioMode::Off);

        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio = AudioChoice::Auto;
        cfg.audio_app_mode = AudioAppMode::Exclude;
        apply_step(
            &mut cfg,
            &mut included,
            snapshot,
            &mut live,
            &mut calls,
            true,
        )
        .unwrap();
        assert_eq!(cfg.audio, AudioChoice::Auto);
        assert_eq!(
            live,
            AudioMode::ExcludeApps(vec!["discord".into()]),
            "callback real reaplica ExcludeApps ao sair da pendência"
        );
        assert_eq!(
            calls,
            vec![
                AudioMode::Off,
                AudioMode::ExcludeApps(vec!["discord".into()])
            ]
        );
    }

    #[test]
    fn audio_rule_fix_smart_share_with_pc_audio_off_starts_silent() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioChoice};

        let fake = |exe: &str| Ok((123, exe.trim_end_matches(".exe").to_string()));
        let cfg = AppConfig {
            audio: AudioChoice::Off,
            ..Default::default()
        };
        let plan = super::plan_start_audio(
            &cfg,
            true,
            Some(&AudioChoice::Apps(vec!["game.exe".into()])),
            fake,
        )
        .expect("Smart Share resolve mesmo com Áudio do PC Off");
        let smart = AudioMode::Apps(vec![(123, "game".into())]);
        assert_eq!(
            plan.mode,
            AudioMode::Off,
            "Smart Share com Áudio do PC Off não pode abrir captura de áudio"
        );
        assert_eq!(
            plan.session_override,
            Some(AudioChoice::Apps(vec!["game.exe".into()])),
            "o spec do Smart Share precisa ficar guardado para religar depois"
        );

        let cfg_on = AppConfig {
            audio: AudioChoice::Auto,
            ..Default::default()
        };
        let plan_on = super::plan_start_audio(
            &cfg_on,
            true,
            Some(&AudioChoice::Apps(vec!["game.exe".into()])),
            fake,
        )
        .expect("Smart Share resolve com Áudio do PC ligado");
        assert_eq!(plan_on.mode, smart);
        assert_eq!(
            plan_on.session_override,
            Some(AudioChoice::Apps(vec!["game.exe".into()]))
        );

        #[cfg(target_os = "linux")]
        {
            let (mut app, dir, _path, broker) = portal_owner_app("fix-smart-off");
            app.cfg.audio = AudioChoice::Off;
            app.start_source_now_with_audio(
                Some(crate::capture::test_source::source(320, 180)),
                None,
                super::RoomIntent::Resolve,
                Some(AudioChoice::Apps(vec!["game.exe".into()])),
            );
            assert_eq!(
                app.sessions.len(),
                1,
                "transmissão Smart iniciou: {:?}",
                app.error
            );
            assert_eq!(
                app.sessions[0].audio_mode(),
                &AudioMode::Off,
                "Smart Share com Áudio do PC Off não pode abrir captura de áudio"
            );
            assert_eq!(
                app.session_audios,
                vec![AudioChoice::Off],
                "HUD da sessão Smart iniciada em Off reflete o áudio real"
            );
            assert_eq!(
                app.session_audio_overrides,
                vec![Some(AudioChoice::Apps(vec!["game.exe".into()]))],
                "sessão guarda o spec Smart para religar o Áudio do PC depois"
            );
            drop(app);
            drop(broker);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn legacy_empty_apps_profile_starts_smart_share_silent() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let fake = |exe: &str| Ok((123, exe.trim_end_matches(".exe").to_string()));
        let cfg = AppConfig {
            audio: AudioChoice::Apps(Vec::new()),
            ..Default::default()
        };
        let plan = super::plan_start_audio(
            &cfg,
            true,
            Some(&AudioChoice::Apps(vec!["game.exe".into()])),
            fake,
        )
        .expect("Smart Share resolve com perfil legado vazio");
        assert_eq!(
            plan.mode,
            AudioMode::Off,
            "perfil legado Include vazio não pode vazar áudio do jogo"
        );
        assert_eq!(
            plan.session_override,
            Some(AudioChoice::Apps(vec!["game.exe".into()])),
            "o spec do Smart Share precisa ficar guardado para religar depois"
        );

        let plan_none =
            super::plan_start_audio(&cfg, true, None, fake).expect("perfil legado vazio inicia");
        assert_eq!(plan_none.mode, AudioMode::Off);
        assert_eq!(plan_none.session_override, None);

        // Adicionar o 1o app em Include a partir de Apps([]) legado deve reativar a sessão Smart Share.
        let mut live_cfg = AppConfig {
            audio: AudioChoice::Apps(Vec::new()),
            audio_app_mode: AudioAppMode::Include,
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&live_cfg, &included);
        included.push("music.exe".into());
        let mut calls = Vec::new();
        let res = super::apply_audio_rule_apply_with_resolvers(
            &mut live_cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![AudioMode::Off],
                session_override_modes: vec![Some(AudioChoice::Apps(vec!["game.exe".into()]))],
                restoring_from_off: false,
                sync_audio: true,
                empty_include_falls_back_off: true,
            },
            |_| Ok(AudioMode::Apps(vec![(456, "music".into())])),
            |_, _| Ok(AudioMode::Apps(vec![(789, "game".into())])),
            |_| Ok(()),
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );
        assert_eq!(res, Ok(()));
        assert_eq!(
            calls,
            vec![(0, AudioMode::Apps(vec![(789, "game".into())]))]
        );
    }

    #[test]
    fn audio_rule_fix_power_off_and_on_restores_active_smart_share_audio() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let smart = AudioMode::Apps(vec![(7, "game".into())]);
        let normal = AudioMode::ExcludeApps(vec!["zoom".into()]);

        // Desligar Áudio do PC silencia também a sessão Smart Share.
        let mut cfg = AppConfig {
            audio: AudioChoice::Auto,
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["zoom".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio_before_off = Some(cfg.audio.clone());
        cfg.audio = AudioChoice::Off;
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_apply_with(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![normal, smart.clone()],
                session_override_modes: vec![
                    None,
                    Some(AudioChoice::Apps(vec!["game.exe".into()])),
                ],
                restoring_from_off: false,
                sync_audio: false,
                empty_include_falls_back_off: false,
            },
            |cfg| {
                Ok(if matches!(cfg.audio, AudioChoice::Off) {
                    AudioMode::Off
                } else {
                    AudioMode::ExcludeApps(vec!["zoom".into()])
                })
            },
            |_| Ok(()),
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            calls,
            vec![(0, AudioMode::Off), (1, AudioMode::Off)],
            "desligar o Áudio do PC silencia sessão normal e Smart Share"
        );

        // Religar restaura o filtro Smart Share e aplica a regra global na normal.
        let mut cfg = AppConfig {
            audio: AudioChoice::Off,
            audio_before_off: Some(AudioChoice::Auto),
            audio_app_mode: AudioAppMode::Exclude,
            audio_excluded_apps: vec!["zoom".into()],
            ..Default::default()
        };
        let mut included = Vec::new();
        let snapshot = super::AudioRuleSnapshot::capture(&cfg, &included);
        cfg.audio = AudioChoice::Auto;
        cfg.audio_before_off = None;
        let mut calls = Vec::new();
        let result = super::apply_audio_rule_apply_with_resolvers(
            &mut cfg,
            &mut included,
            snapshot,
            super::AudioRuleApply {
                session_modes: vec![AudioMode::Off, AudioMode::Off],
                session_override_modes: vec![
                    None,
                    Some(AudioChoice::Apps(vec!["game.exe".into()])),
                ],
                restoring_from_off: true,
                sync_audio: false,
                empty_include_falls_back_off: false,
            },
            |cfg| {
                Ok(match &cfg.audio {
                    AudioChoice::Off => AudioMode::Off,
                    _ => AudioMode::ExcludeApps(vec!["zoom".into()]),
                })
            },
            |choice, _| match choice {
                AudioChoice::Apps(apps) if apps.iter().any(|exe| exe == "game.exe") => {
                    Ok(AudioMode::Apps(vec![(99, "game".into())]))
                }
                _ => Ok(AudioMode::Off),
            },
            |cfg| {
                assert_eq!(cfg.audio, AudioChoice::Auto);
                Ok(())
            },
            |i, mode| {
                calls.push((i, mode.clone()));
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            calls,
            vec![
                (0, AudioMode::ExcludeApps(vec!["zoom".into()])),
                (1, AudioMode::Apps(vec![(99, "game".into())]))
            ],
            "religar o Áudio do PC re-resolve o Smart Share para o PID atual"
        );
        assert!(!calls.iter().any(|(_, mode)| mode == &smart));
    }

    #[test]
    fn audio_rule_fix_last_include_warning_off_then_power_on_unlocks_controls() {
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let dir = audio_test_dir("fix-warning-power-on");
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg.audio = AudioChoice::Apps(vec!["Teams.exe".into()]);
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.audio_included_apps = vec!["Teams.exe".into()];
        app.active_audio_sessions = vec![("Teams.exe".into(), 0.8)];

        app.exclude_warned_audio_app("Teams.exe");
        assert_eq!(app.cfg.audio, AudioChoice::Off);
        assert!(app.audio_included_apps.is_empty());
        app.error = Some(format!(
            "{} falha anterior",
            super::AUDIO_APPLY_ERROR_PREFIX
        ));

        assert!(
            app.set_audio_pc_enabled_with(true, None),
            "Ligar após Off automático de Include vazio não pode falhar"
        );
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Off,
            "Ligar com Include vazio mantém Off seguro em disco até escolher o app"
        );
        let disk = AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
            .expect("config válido em disco");
        assert_eq!(
            disk.audio,
            AudioChoice::Off,
            "disco não pode guardar Apps([])"
        );
        assert!(app.error.is_none(), "erro anterior limpo: {:?}", app.error);
        assert!(
            app.audio_app_controls_enabled(),
            "controles precisam ficar destravados para escolher o primeiro app"
        );

        assert!(app.set_audio_app_listed_with("game.exe", true, None));
        assert_eq!(app.cfg.audio, AudioChoice::Apps(vec!["game.exe".into()]));
        assert!(
            app.error.is_none(),
            "erro ao adicionar app: {:?}",
            app.error
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_rule_fix_unchecking_last_included_app_persists_off_without_sessions() {
        use crate::audio::AudioMode;
        use crate::config::{AppConfig, AudioAppMode, AudioChoice};

        let dir = audio_test_dir("fix-uncheck-last-include");
        let path = dir.join("config.json");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg.audio = AudioChoice::Apps(vec!["Teams.exe".into()]);
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.audio_included_apps = vec!["Teams.exe".into()];

        assert!(app.set_audio_app_listed_with("Teams.exe", false, None));
        assert!(app.audio_included_apps.is_empty());
        assert_eq!(
            app.cfg.audio,
            AudioChoice::Off,
            "desmarcar o último app Include grava Off, nunca Apps([])"
        );
        let disk = AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
            .expect("config válido em disco");
        assert_eq!(disk.audio, AudioChoice::Off, "disco nunca guarda Apps([])");
        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        assert!(app.audio_app_controls_enabled());
        assert_eq!(
            app.resolve_start_audio(true),
            Ok(AudioMode::Off),
            "novo compartilhamento resolve sem erro"
        );

        assert!(app.set_audio_app_listed_with("obs64.exe", true, None));
        assert_eq!(app.cfg.audio, AudioChoice::Apps(vec!["obs64.exe".into()]));
        assert!(
            app.error.is_none(),
            "erro ao adicionar app: {:?}",
            app.error
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_audio_rule_propagates_save_to_result_error() {
        use crate::config::{AppConfig, AudioChoice};

        let dir = audio_test_dir("persist-error");
        let blocker = dir.join("sem-escrita");
        std::fs::create_dir_all(&blocker).unwrap();
        let cfg = AppConfig {
            audio: AudioChoice::Auto,
            ..Default::default()
        };
        let real = cfg
            .save_to_result(&blocker)
            .expect_err("caminho inválido deve falhar no save_to_result");
        let real_msg = format!("{real:#}");
        let err = super::persist_audio_rule(&cfg, &blocker)
            .expect_err("erro real do save_to_result deve subir");
        assert!(
            err.starts_with(super::settings::SAVE_ERROR_PREFIX),
            "prefixo de erro: {err}"
        );
        assert!(
            err.contains(&real_msg),
            "mensagem real do save_to_result ({real_msg}) deve propagar: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_audio_rule_does_not_fail_when_disk_is_rewritten_concurrently() {
        use crate::config::{AppConfig, AudioChoice};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = audio_test_dir("persist-race");
        let path = dir.join("config.json");
        let lock_path = path.with_extension("write.lock");
        let expected = AppConfig {
            audio: AudioChoice::Auto,
            ..Default::default()
        };
        let competing = AppConfig {
            audio: AudioChoice::Off,
            viewer_name: "x".repeat(16 * 1024),
            ..Default::default()
        };
        let json = serde_json::to_string(&competing).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = stop.clone();
        let writer_path = path.clone();
        let writer_lock = lock_path.clone();
        let writer = std::thread::spawn(move || {
            while !stop_writer.load(Ordering::Relaxed) {
                let lock = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&writer_lock)
                    .unwrap();
                lock.lock().unwrap();
                std::fs::write(&writer_path, &json).unwrap();
            }
        });
        for _ in 0..500 {
            super::persist_audio_rule(&expected, &path)
                .expect("outro escritor não pode invalidar nosso save");
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Publicador proprietário da GUI (objetivo 1.3, testes primeiro) ----
    // Nenhum código de produção neste bloco. A API mínima esperada da
    // implementação, nos pontos de injeção que já existem
    // (`AppConfig::acquire_room_for_share_at(path)` em config.rs, a
    // caminho de virar `pub(crate)`, e `RelayConfig` em relay.rs), é:
    //
    //   // app/mod.rs (a GUI guarda `Option<OwnerPresence>` no App)
    //   pub(super) struct OwnerPresence { /* acquisition, relay, relay_cfg, config_path */ }
    //   impl OwnerPresence {
    //       pub(super) fn enter(
    //           cfg: &mut AppConfig,
    //           config_path: &std::path::Path,
    //           relay_cfg: RelayConfig,
    //           spectator_launch: bool,
    //       ) -> anyhow::Result<Option<Self>>;
    //       pub(super) fn room(&self) -> &Room;
    //       pub(super) fn is_fixed(&self) -> bool;
    //       pub(super) fn capture_started(&self, handler: crate::relay::Handler);
    //       pub(super) fn capture_stopped(&self);
    //       pub(super) fn rotate(&mut self, cfg: &mut AppConfig) -> anyhow::Result<()>;
    //   }
    //   // relay.rs (suporte no fio; `start` delega Live com handler)
    //   impl Relay {
    //       pub(crate) fn start_with_presence(
    //           cfg: RelayConfig, room: &Room, initial: PresenceKind,
    //       ) -> Result<Self>;
    //       pub(crate) fn set_handler(&self, handler: Option<Handler>);
    //   }
    //
    // Semântica fixada: `enter` com `spectator_launch` (app aberto por
    // link de assistir) devolve `None` sem tocar lease, arquivo ou
    // broker; sem a lease livre também `None`. Titular com a lease sobe
    // a Relay em Online (sem handler). `capture_started` instala o
    // handler da captura e só então vira Live; `capture_stopped`
    // (parar a sessão ou falhar/abortar a captura) retira o handler e
    // volta a Online, na mesma instância/conexão/lease. `rotate`
    // confirmado mantém a lease, persiste a nova dupla e troca o
    // anúncio para o tópico dela; o Drop retira com Offline autenticado.
    // Chamadas da GUI: `App::new` -> `enter(..., watch_link.is_some())`;
    // sessão iniciada -> `capture_started(handler do hub)`; `stop_share`
    // ou erro de `Session::start` -> `capture_stopped()`; "Novo link"
    // confirmado -> `rotate()`.
    use crate::relay::simulated_broker::{SimulatedBroker, presence_notice_for};
    use crate::relay::{PresenceKind, RelayConfig};

    fn persisted_profile(
        tag: &str,
        room: &crate::session::Room,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-owner-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let json = serde_json::json!({"room": {"id": room.id, "token": room.token}});
        std::fs::write(&path, json.to_string()).unwrap();
        (dir, path)
    }

    fn empty_profile(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-invite-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        (dir, path)
    }

    fn retained_notice(
        broker: &SimulatedBroker,
        token: &str,
    ) -> (crate::relay::PresenceNotice, bool, bool) {
        let payload = broker
            .retained(&crate::relay::topic_presence(token))
            .unwrap();
        presence_notice_for(token, &payload).unwrap()
    }

    fn wait_kind(broker: &SimulatedBroker, token: &str, kind: PresenceKind) {
        broker.wait_for("presença retida esperada", |b| {
            b.retained(&crate::relay::topic_presence(token))
                .is_some_and(|payload| {
                    presence_notice_for(token, &payload)
                        .is_some_and(|(n, will, offline)| n.kind == kind && !will && !offline)
                })
        });
    }

    fn capture_handler() -> crate::relay::Handler {
        std::sync::Arc::new(|_| (200, "{}".to_string()))
    }

    fn enter_owner(
        cfg: &mut crate::config::AppConfig,
        path: &std::path::Path,
        broker: &SimulatedBroker,
    ) -> Option<super::OwnerPresence> {
        super::OwnerPresence::enter(
            cfg,
            path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
    }

    #[test]
    fn spectator_entry_takes_no_lease_and_owner_entry_publishes_online() {
        // Lançamento espectador: não toma a lease, não escreve o config
        // e não publica nada. Titular logo depois: Online sem captura
        // com a sala persistida; um segundo titular não obtém a lease.
        let room = crate::session::Room::generate();
        let (dir, path) = persisted_profile("spectator", &room);
        let bytes_before = std::fs::read(&path).unwrap();
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig::default();

        let spectator = super::OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            true,
        )
        .unwrap();
        assert!(spectator.is_none(), "espectador é passivo");
        assert_eq!(broker.connect_count(), 0, "espectador não publica");
        assert!(broker.recorded().is_empty());
        assert!(
            !path.with_extension("room.lock").exists(),
            "espectador nem abre a lease"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes_before);
        assert!(
            cfg.room.is_none(),
            "espectador não toca o config em memória"
        );

        let owner = enter_owner(&mut cfg, &path, &broker).expect("titular com a lease");
        assert_eq!(owner.room(), &room);
        assert!(owner.is_fixed());
        assert_eq!(cfg.room, Some(room.clone()));
        wait_kind(&broker, &room.token, PresenceKind::Online);
        let wills = broker.registered_wills();
        assert_eq!(wills.len(), 1);
        assert!(wills[0].2, "Will retido");
        let (will_notice, is_will, _) = presence_notice_for(&room.token, &wills[0].1).unwrap();
        assert!(is_will && will_notice.kind == PresenceKind::Online);

        // Segundo titular com a lease ocupada: nada, e nenhuma conexão nova.
        let rival = enter_owner(&mut crate::config::AppConfig::default(), &path, &broker);
        assert!(rival.is_none(), "a lease continua com o primeiro titular");
        assert_eq!(broker.connect_count(), 1);

        drop(owner);
        broker.wait_for("offline retido ao sair", |b| {
            b.retained(&crate::relay::topic_presence(&room.token))
                .is_some_and(|payload| {
                    presence_notice_for(&room.token, &payload)
                        .is_some_and(|(_, will, offline)| offline && !will)
                })
        });
        let recovered = enter_owner(&mut cfg, &path, &broker).expect("lease liberada");
        assert_eq!(recovered.room(), &room);
        drop(recovered);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_handler_install_is_the_only_way_to_live_and_stop_or_abort_returns_online() {
        // Live só quando o handler de captura é instalado; parar ou
        // abortar/falhar volta a Online na mesma conexão e lease.
        let room = crate::session::Room::generate();
        let (dir, path) = persisted_profile("capture", &room);
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig::default();
        let owner = enter_owner(&mut cfg, &path, &broker).expect("titular com a lease");
        wait_kind(&broker, &room.token, PresenceKind::Online);
        let online = retained_notice(&broker, &room.token).0;

        // Parar sem captura instalada não sai do Online nem revisa.
        owner.capture_stopped();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let topic = crate::relay::topic_presence(&room.token);
        let kinds: Vec<PresenceKind> = broker
            .recorded()
            .into_iter()
            .filter(|r| r.topic == topic)
            .filter_map(|r| presence_notice_for(&room.token, &r.payload))
            .map(|(n, _, _)| n.kind)
            .collect();
        assert!(
            kinds.iter().all(|k| *k == PresenceKind::Online),
            "sem handler de captura, nunca Live: {kinds:?}"
        );

        owner.capture_started(capture_handler());
        wait_kind(&broker, &room.token, PresenceKind::Live);
        let live = retained_notice(&broker, &room.token).0;
        assert_eq!(live.instance, online.instance);
        assert_eq!(live.connection, online.connection);
        assert_eq!(live.revision, online.revision + 1);
        assert!(owner.is_fixed(), "mesma lease durante a captura");
        assert_eq!(broker.connect_count(), 1);

        owner.capture_stopped();
        wait_kind(&broker, &room.token, PresenceKind::Online);
        let back = retained_notice(&broker, &room.token).0;
        assert_eq!(back.instance, online.instance);
        assert_eq!(back.revision, live.revision + 1);

        // Novo ciclo interrompido por falha/abort: Live e volta a Online.
        owner.capture_started(capture_handler());
        wait_kind(&broker, &room.token, PresenceKind::Live);
        let live2 = retained_notice(&broker, &room.token).0;
        assert_eq!(live2.instance, online.instance);
        assert_eq!(live2.revision, back.revision + 1);
        owner.capture_stopped();
        wait_kind(&broker, &room.token, PresenceKind::Online);
        let aborted = retained_notice(&broker, &room.token).0;
        assert_eq!(aborted.instance, online.instance);
        assert_eq!(aborted.connection, online.connection);
        assert_eq!(aborted.revision, live2.revision + 1);
        assert_eq!(broker.connect_count(), 1, "uma conexão em todo o ciclo");
        assert_eq!(broker.disconnect_count(), 0);
        drop(owner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirmed_rotation_and_shutdown_replace_invite_on_a_distinct_topic() {
        // Rotação confirmada sob a mesma lease: convite antigo Offline
        // autenticado no seu tópico, novo anúncio Online no tópico da
        // nova dupla; desligar retira o novo sem ressuscitar o antigo.
        let old_room = crate::session::Room::generate();
        let (dir, path) = persisted_profile("rotation", &old_room);
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig::default();
        let mut owner = enter_owner(&mut cfg, &path, &broker).expect("titular com a lease");
        owner.capture_started(capture_handler());
        wait_kind(&broker, &old_room.token, PresenceKind::Live);
        let old_live = retained_notice(&broker, &old_room.token).0;

        owner.rotate(&mut cfg).unwrap();
        let new_room = owner.room().clone();
        assert_ne!(new_room, old_room);
        assert_ne!(new_room.token, old_room.token);
        assert!(owner.is_fixed(), "rotação não libera a lease");
        assert_eq!(cfg.room, Some(new_room.clone()));
        assert_ne!(
            crate::relay::topic_presence(&old_room.token),
            crate::relay::topic_presence(&new_room.token),
            "tópicos distintos por convite"
        );

        broker.wait_for("offline retido do convite anterior", |b| {
            b.retained(&crate::relay::topic_presence(&old_room.token))
                .is_some_and(|payload| {
                    presence_notice_for(&old_room.token, &payload)
                        .is_some_and(|(_, will, offline)| offline && !will)
                })
        });
        wait_kind(&broker, &new_room.token, PresenceKind::Online);
        let (old_offline, _, old_is_offline) = retained_notice(&broker, &old_room.token);
        assert!(old_is_offline);
        assert_eq!(old_offline.instance, old_live.instance);
        let old_payload = broker
            .retained(&crate::relay::topic_presence(&old_room.token))
            .unwrap();
        assert!(presence_notice_for(&new_room.token, &old_payload).is_none());
        let new_payload = broker
            .retained(&crate::relay::topic_presence(&new_room.token))
            .unwrap();
        assert!(presence_notice_for(&old_room.token, &new_payload).is_none());

        drop(owner);
        broker.wait_for("offline retido do novo convite ao desligar", |b| {
            b.retained(&crate::relay::topic_presence(&new_room.token))
                .is_some_and(|payload| {
                    presence_notice_for(&new_room.token, &payload)
                        .is_some_and(|(_, will, offline)| offline && !will)
                })
        });
        assert!(
            retained_notice(&broker, &old_room.token).2,
            "o antigo continua retirado"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_binds_snapshot_to_new_room_and_admits_capture_immediately() {
        // Rotação do publisher do dono: o snapshot passa a ser o da
        // sala NOVA (vinculado a ela e à âncora do convite), o da
        // sala antiga vira Foreign para ela, e a captura abre sem
        // quarentena herdada das concessões da sala revogada.
        let old_room = crate::session::Room::generate();
        let (dir, path) = persisted_profile("rotation-bound", &old_room);
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig::default();
        let mut owner = enter_owner(&mut cfg, &path, &broker).expect("titular com a lease");
        wait_kind(&broker, &old_room.token, PresenceKind::Online);
        owner.capture_started(capture_handler());
        wait_kind(&broker, &old_room.token, PresenceKind::Live);

        owner.rotate(&mut cfg).unwrap();
        let new_room = owner.room().clone();
        assert_ne!(new_room, old_room);
        let link = owner.invite_link(&new_room).expect("convite da sala nova");
        let (joined, anchor) = crate::relay::parse_join_link(&link).expect("convite assinado");
        assert_eq!(joined, new_room);

        let log = crate::config::admission_log_path(&path);
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &new_room, &anchor),
            crate::config::AdmissionSnapshotLoad::Matching(Vec::new()),
            "snapshot vazio vinculado à sala nova"
        );
        assert_eq!(
            crate::config::load_admission_snapshot_bound(&log, &old_room, &anchor),
            crate::config::AdmissionSnapshotLoad::Foreign,
            "snapshot da sala antiga não vale para a nova"
        );
        owner
            .capture_preflight()
            .expect("sala nova admite a captura sem quarentena herdada");
        owner.capture_stopped();
        drop(owner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_capture_preflight_refuses_full_room_and_recovers_after_exit() {
        // Com quatro transmissores admitidos pelo publisher Online do dono,
        // a captura do dono não abre mídia: o preflight recusa como sala
        // cheia, o publisher segue Online (nunca Live) e, com uma saída,
        // uma nova tentativa concede e só então anuncia Live.
        let room = crate::session::Room::generate();
        let (dir, path) = persisted_profile("owner-room-full", &room);
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig::default();
        let owner = enter_owner(&mut cfg, &path, &broker).expect("titular com a lease");
        wait_kind(&broker, &room.token, PresenceKind::Online);
        let link = owner.invite_link(&room).expect("convite do dono");
        let (joined_room, anchor) =
            crate::relay::parse_join_link(&link).expect("convite assinado do dono");
        assert_eq!(&joined_room, &room);
        let mut clients: Vec<std::sync::Arc<crate::relay::TransmitterClient>> = Vec::new();
        for _ in 0..4 {
            let identity_key = std::sync::Arc::new(crate::relay::new_signing_key());
            let client =
                crate::relay::TransmitterClient::start(crate::relay::TransmitterClientConfig {
                    brokers: vec![broker.url()],
                    room: room.clone(),
                    owner_pubhex: anchor.clone(),
                    identity_key,
                    sources: vec![crate::relay::TransmitterSource::Screen],
                    on_granted: std::sync::Arc::new(|| {}),
                    on_lost: std::sync::Arc::new(|| {}),
                    request_retry: std::time::Duration::from_millis(250),
                });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !matches!(client.state(), crate::relay::TransmitterState::Granted(_)) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "admissão do transmissor"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            clients.push(client);
        }
        let refusal = owner
            .capture_preflight()
            .expect_err("sala cheia recusa a captura do dono");
        assert!(
            refusal.contains("cheia"),
            "recusa nomeia a sala cheia: {refusal}"
        );
        owner.capture_started(capture_handler());
        assert_eq!(
            retained_notice(&broker, &room.token).0.kind,
            PresenceKind::Online,
            "sem concessão a presença segue Online, nunca Live"
        );
        // Uma saída libera a vaga: nova tentativa do dono concede.
        drop(clients.remove(0));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match owner.capture_preflight() {
                Ok(()) => break,
                Err(_) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "nova tentativa aguarda a vaga"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        owner.capture_started(capture_handler());
        wait_kind(&broker, &room.token, PresenceKind::Live);
        owner.capture_stopped();
        wait_kind(&broker, &room.token, PresenceKind::Online);
        drop(owner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_open_presents_and_copies_the_persisted_fixed_invite() {
        // Primeira abertura sem configuração: a sala fixa é gerada e
        // persistida, o publisher sobe Online e o convite assinado já é
        // apresentado antes de qualquer transmissão; copiá-lo emite o
        // CopyText da egui e arma o feedback de 2 s existente.
        let (dir, path) = empty_profile("first-open");
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig::default();
        let owner = enter_owner(&mut cfg, &path, &broker).expect("sala fixa na primeira abertura");
        let link = super::fixed_invite_link(Some(&owner)).expect("convite apresentado");
        assert!(link.starts_with("instscreen://sala/"));
        let (room, anchor) = crate::relay::parse_join_link(&link).expect("convite assinado");
        assert_eq!(&room, owner.room());
        assert_eq!(
            anchor,
            super::anchor_pubhex(cfg.owner_signing_key.as_deref().unwrap_or_default())
        );
        assert_eq!(cfg.room, Some(room.clone()));
        let disk = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value =
            serde_json::from_str(disk.trim_start_matches('\u{feff}')).unwrap();
        assert_eq!(json["room"]["id"].as_str(), Some(room.id.as_str()));
        assert_eq!(json["room"]["token"].as_str(), Some(room.token.as_str()));
        assert!(super::fixed_invite_link(None).is_none());

        let ctx = eframe::egui::Context::default();
        let mut copied = None;
        let input = eframe::egui::RawInput {
            screen_rect: Some(eframe::egui::Rect::from_min_size(
                eframe::egui::pos2(0.0, 0.0),
                eframe::egui::vec2(640.0, 480.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            super::copy_text_with_feedback(&mut copied, ctx, &link);
        });
        output.textures_delta.clear();
        let copied_commands: Vec<&str> = output
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                eframe::egui::OutputCommand::CopyText(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(copied_commands, vec![link.as_str()]);
        assert_eq!(
            copied.as_ref().map(|(t, _)| t.as_str()),
            Some(link.as_str())
        );
        assert!(super::text_was_copied(&copied, &link));
        assert!(!super::text_was_copied(
            &copied,
            "instscreen://sala/outra#t=x"
        ));

        drop(owner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopening_keeps_the_same_fixed_invite_and_only_confirmed_rotation_changes_it() {
        // Reabrir o app (nova instância lendo o mesmo perfil) reutiliza a
        // dupla persistida e a chave do dono: o convite apresentado é
        // idêntico. Só a rotação explicitamente confirmada o substitui.
        let (dir, path) = empty_profile("reopen");
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig::default();
        let first = enter_owner(&mut cfg, &path, &broker).expect("primeira abertura");
        let first_room = first.room().clone();
        let first_link = super::fixed_invite_link(Some(&first)).expect("convite da abertura");
        drop(first);

        let mut cfg2 = crate::config::AppConfig::default();
        let mut second = enter_owner(&mut cfg2, &path, &broker).expect("reabertura");
        let second_link = super::fixed_invite_link(Some(&second)).expect("convite reaberto");
        assert_eq!(second.room(), &first_room);
        assert_eq!(second_link, first_link);
        assert_eq!(cfg2.room, Some(first_room.clone()));

        second.rotate(&mut cfg2).unwrap();
        let rotated_link = super::fixed_invite_link(Some(&second)).expect("convite novo");
        assert_ne!(rotated_link, first_link);
        let (rotated_room, _) =
            crate::relay::parse_join_link(&rotated_link).expect("convite novo assinado");
        assert_eq!(&rotated_room, second.room());
        assert_ne!(rotated_room, first_room);

        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn activate_link(app: &mut super::App, ctx: &eframe::egui::Context, raw: &str) -> bool {
        let input = eframe::egui::RawInput {
            screen_rect: Some(eframe::egui::Rect::from_min_size(
                eframe::egui::pos2(0.0, 0.0),
                eframe::egui::vec2(640.0, 480.0),
            )),
            ..Default::default()
        };
        let mut activated = false;
        let mut output = ctx.run_ui(input, |ctx| {
            activated = app.open_activation_link(ctx, raw);
        });
        output.textures_delta.clear();
        activated
    }

    #[test]
    fn second_activation_without_name_opens_add_watch_with_invite_ready() {
        // Sem nome configurado e com uma sessão já em memória, ativar um
        // convite reusa a janela existente de adicionar transmissão: o novo
        // convite fica preenchido e focado para confirmação, a sessão atual
        // permanece intacta e nenhuma rede é iniciada.
        use super::{App, Stream, Tela};
        use crate::video::VideoView;
        use crate::viewer::{TrackKind, Watch};
        const FIRST: &str = "instscreen://sala/sala-ficticia-um#t=TokenFicticioUm";
        const SECOND: &str = "instscreen://sala/sala-ficticia-dois#t=TokenFicticioDois";
        let ctx = eframe::egui::Context::default();
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.cfg.viewer_name.clear();

        // Primeira abertura sem nome preserva o fluxo da tela Assistir.
        assert!(activate_link(&mut app, &ctx, FIRST));
        assert_eq!(app.tela(), Tela::Aguardando);
        assert_eq!(app.watch_link, FIRST);
        assert!(!app.adding);
        assert!(app.watches.is_empty());

        // Sessão existente em memória, sem thread nem sockets de rede.
        let watch = Watch::test_watch("w-existente:", app.decode_budget.clone());
        let phase = watch.phase.clone();
        app.watches.push(Stream {
            link: FIRST.to_string(),
            room_link: FIRST.to_string(),
            target: None,
            watch,
            views: [VideoView::default(), VideoView::default()],
            volume: 1.0,
            muted: false,
            focus_kind: TrackKind::Screen,
            prev_kind: TrackKind::Screen,
        });
        app.focus = 0;
        app.adding = false;
        app.watch_link.clear();

        // Segunda ativação: abre a janela de adicionar com o novo convite.
        assert!(activate_link(&mut app, &ctx, SECOND));
        assert_eq!(app.tela(), Tela::Conectando);
        assert_eq!(app.watch_link, SECOND);
        assert!(app.adding, "janela de adicionar transmissão visível");
        assert!(app.adding_focus, "campo focado para confirmação");
        assert!(app.add_error.is_none());
        assert_eq!(app.watches.len(), 1, "sessão atual preservada");
        assert_eq!(app.watches[0].link, FIRST);
        assert_eq!(app.watches[0].room_link, FIRST);
        assert!(std::sync::Arc::ptr_eq(&app.watches[0].watch.phase, &phase));
        assert_eq!(app.focus, 0);
        assert!(app.discovery.is_none(), "sem iniciar rede ou descoberta");

        // Reativar o convite da própria sessão não pode ser apagado pelo
        // open_add_watch (que limpa campo duplicado): o campo fica preenchido.
        assert!(activate_link(&mut app, &ctx, FIRST));
        assert_eq!(app.watch_link, FIRST);
        assert!(app.adding);
        assert_eq!(app.watches.len(), 1);
        assert!(std::sync::Arc::ptr_eq(&app.watches[0].watch.phase, &phase));

        // URI inválida só reporta erro e preserva sala, link e campos.
        assert!(!activate_link(
            &mut app,
            &ctx,
            "instscreen://sala/sala-ficticia#t=TokenA&t=TokenB"
        ));
        assert!(app.error.is_some());
        assert_eq!(app.watch_link, FIRST);
        assert!(app.adding);
        assert_eq!(app.watches.len(), 1);
        assert!(std::sync::Arc::ptr_eq(&app.watches[0].watch.phase, &phase));
    }

    #[test]
    fn fixed_invite_opens_watch_flow_for_the_persisted_room() {
        // O mesmo convite copiado na primeira abertura atravessa a ativação
        // da 1.1 e o parse do fluxo Assistir, com a dupla persistida e a
        // presença Online publicada no tópico da sala.
        let (dir, path) = empty_profile("watch");
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig::default();
        let owner = enter_owner(&mut cfg, &path, &broker).expect("dono da sala fixa");
        let link = super::fixed_invite_link(Some(&owner)).expect("convite fixo");
        let activated =
            crate::platform::activation_link(&link).expect("ativação aceita o convite fixo");
        assert_eq!(activated, link);
        match crate::viewer::parse_link(&activated).expect("fluxo Assistir aceita o convite") {
            crate::viewer::Link::Internet { room, token } => {
                assert_eq!(room, owner.room().id);
                assert!(crate::signal::token_eq(&token, &owner.room().token));
            }
            other => panic!("convite fixo deveria abrir Assistir pela internet: {other:?}"),
        }
        wait_kind(&broker, &owner.room().token, PresenceKind::Online);
        let (notice, is_will, offline) = retained_notice(&broker, &owner.room().token);
        assert_eq!(notice.kind, PresenceKind::Online);
        assert!(!is_will && !offline);

        drop(owner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn inert_stream(
        budget: std::sync::Arc<crate::stats::SharedDecodeBudget>,
        link: &str,
        phase: crate::viewer::Phase,
    ) -> super::Stream {
        use crate::video::VideoView;
        use crate::viewer::{TrackKind, Watch};
        let watch = Watch::test_watch("w-router:", budget);
        *watch.phase.lock().unwrap() = phase;
        super::Stream {
            link: link.to_string(),
            room_link: link.to_string(),
            target: None,
            watch,
            views: [VideoView::default(), VideoView::default()],
            volume: 1.0,
            muted: false,
            focus_kind: TrackKind::Screen,
            prev_kind: TrackKind::Screen,
        }
    }

    #[test]
    fn router_derives_share_flow_and_stop() {
        use super::{App, EstadoAssistir, Intencao, Tela, derivar_tela};
        let parado = EstadoAssistir::default();
        let mut app = App::test_fixture();
        assert_eq!(app.tela(), Tela::Inicio);

        // Escolher is an explicit intent (3.1 entry) and back returns Inicio.
        app.escolher();
        assert_eq!(app.tela(), Tela::Escolher);
        app.voltar();
        assert_eq!(app.tela(), Tela::Inicio);

        // Iniciar: existing session count derives Transmitindo.
        assert_eq!(
            derivar_tela(Intencao::Inicio, true, false, parado),
            Tela::Transmitindo
        );
        // Add another while live keeps the source selection up.
        assert_eq!(
            derivar_tela(Intencao::Inicio, true, true, parado),
            Tela::Escolher
        );
        // Stop/exit: last session gone -> Inicio (share flow home).
        assert_eq!(
            derivar_tela(Intencao::Inicio, false, false, parado),
            Tela::Inicio
        );
        assert_eq!(
            derivar_tela(Intencao::Escolher, false, false, parado),
            Tela::Escolher
        );
    }

    #[test]
    fn router_derives_watch_waiting_connecting_assisting_error_and_reconnect() {
        use super::{App, EstadoAssistir, Intencao, Tela, derivar_tela};
        use crate::viewer::Phase;
        let mut app = App::test_fixture();
        app.nav = Intencao::Assistir;

        // Direct link with no watch yet waits for the owner (2.1).
        assert_eq!(app.tela(), Tela::Aguardando);

        let budget = app.decode_budget.clone();
        app.watches.push(inert_stream(
            budget,
            "instscreen://sala/sala-router-um#t=TokenUm",
            Phase::Connecting("Falando com quem transmite…".into()),
        ));
        app.focus = 0;
        // Negotiating without a frame is 2.2 Conectando.
        assert_eq!(app.tela(), Tela::Conectando);

        // Displayed text never drives the route: the fixture's typed
        // connection state is still an attempt in progress, so changing the
        // Phase message (even to the old waiting wording) stays Conectando.
        *app.watches[0].watch.phase.lock().unwrap() =
            Phase::Connecting("Aguardando quem transmite…".into());
        assert_eq!(app.tela(), Tela::Conectando);

        *app.watches[0].watch.phase.lock().unwrap() = Phase::Live;
        assert_eq!(app.tela(), Tela::Assistindo);
        assert!(app.em_player());

        // Fullscreen keeps the player route while live.
        app.fullscreen = true;
        assert_eq!(app.tela(), Tela::Assistindo);
        assert!(app.em_player());

        // Terminal initial failure -> Erro.
        *app.watches[0].watch.phase.lock().unwrap() = Phase::Ended {
            title: "Conexão encerrada".into(),
            text: "falha inicial".into(),
        };
        assert_eq!(app.tela(), Tela::Erro);
        assert!(!app.em_player());
        app.fullscreen = false;

        // Typed router snapshot transitions: waiting for the owner is 2.1,
        // an active attempt without a frame is 2.2, and a delivered frame
        // reconnecting over presence waits keeps the player (2.3).
        let conectando = EstadoAssistir {
            origens: 1,
            ..Default::default()
        };
        assert_eq!(
            derivar_tela(Intencao::Assistir, false, false, conectando),
            Tela::Conectando
        );
        let aguardando = EstadoAssistir {
            origens: 1,
            espera_dono: true,
            ..Default::default()
        };
        assert_eq!(
            derivar_tela(Intencao::Assistir, false, false, aguardando),
            Tela::Aguardando
        );
        let reconectando = EstadoAssistir {
            origens: 1,
            quadro_entregue: true,
            espera_dono: true,
            ..Default::default()
        };
        assert_eq!(
            derivar_tela(Intencao::Assistir, false, false, reconectando),
            Tela::Assistindo
        );

        // Multi-origin priority: 2+ origins keep the player even when the
        // focused one ended/negotiates.
        let budget = app.decode_budget.clone();
        app.watches.push(inert_stream(
            budget,
            "instscreen://sala/sala-router-dois#t=TokenDois",
            Phase::Connecting(String::new()),
        ));
        app.focus = 0;
        assert_eq!(app.tela(), Tela::Assistindo);
        assert!(app.em_player());
        app.focus = 1;
        assert_eq!(app.tela(), Tela::Assistindo);
    }

    #[test]
    fn router_config_back_is_contextual_and_stop_returns_to_waiting() {
        use super::{App, Intencao, SettingsTab, Tela};
        use crate::viewer::Phase;
        let mut app = App::test_fixture();

        // Config opened from Inicio returns to Inicio.
        app.open_settings(SettingsTab::Profile);
        assert_eq!(app.tela(), Tela::Config);
        app.voltar();
        assert_eq!(app.tela(), Tela::Inicio);

        // Config opened from Escolher returns to Escolher.
        app.escolher();
        app.open_settings(SettingsTab::Audio);
        assert_eq!(app.tela(), Tela::Config);
        app.voltar();
        assert_eq!(app.tela(), Tela::Escolher);

        // Config opened while watching returns to the derived Assistir state.
        app.nav = Intencao::Assistir;
        let budget = app.decode_budget.clone();
        let link = "instscreen://sala/sala-router-tres#t=TokenTres";
        app.watches.push(inert_stream(budget, link, Phase::Live));
        app.focus = 0;
        assert_eq!(app.tela(), Tela::Assistindo);
        app.open_settings(SettingsTab::Profile);
        app.voltar();
        assert_eq!(app.tela(), Tela::Assistindo);

        // Exit/stop of the watched session returns to 2.1 waiting.
        let ctx = eframe::egui::Context::default();
        app.stop_watch(&ctx);
        assert!(app.watches.is_empty());
        assert_eq!(app.tela(), Tela::Aguardando);

        // Config still returns to that same contextual destination.
        app.open_settings(SettingsTab::ShortcutsNet);
        assert_eq!(app.tela(), Tela::Config);
        app.voltar();
        assert_eq!(app.tela(), Tela::Aguardando);
    }

    #[cfg(target_os = "linux")]
    fn portal_stream_with(
        position: Option<(i32, i32)>,
        size: Option<(u32, u32)>,
        restore_token: Option<&str>,
    ) -> crate::portal::PortalStream {
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        crate::portal::PortalStream {
            session_id: u64::MAX,
            fd,
            node_id: 0,
            size,
            position,
            kind: Some(crate::portal::PortalKind::Monitor),
            restore_token: restore_token.map(str::to_string),
            closed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[cfg(target_os = "linux")]
    fn hypr_monitor(id: i64, name: &str, x: i32, y: i32) -> crate::capture::HyprMonitor {
        crate::capture::HyprMonitor {
            id,
            name: name.into(),
            description: String::new(),
            width: 1920,
            height: 1080,
            x,
            y,
            scale: 1.0,
            focused: false,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn r2_area1_portal_returned_monitor_disambiguates_identical_monitors_by_position() {
        use super::App;
        use crate::capture::Source;

        let mut app = App::test_fixture();
        let dp1 = Source::Monitor {
            index: 0,
            name: "DP-1".into(),
            w: 1920,
            h: 1080,
        };
        let dp2 = Source::Monitor {
            index: 1,
            name: "DP-2".into(),
            w: 1920,
            h: 1080,
        };
        app.monitors = vec![dp1.clone(), dp2.clone()];
        let hypr = [
            hypr_monitor(0, "DP-1", 0, 0),
            hypr_monitor(1, "DP-2", 1920, 0),
        ];
        let stream = portal_stream_with(Some((1920, 0)), Some((1920, 1080)), None);
        let actual = app.source_returned_by_portal_with_hypr(&dp1, &stream, &hypr);
        assert_eq!(actual, dp2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn r2_area1_portal_returned_monitor_disambiguates_by_position_without_size() {
        use super::App;
        use crate::capture::Source;

        let mut app = App::test_fixture();
        let dp1 = Source::Monitor {
            index: 0,
            name: "DP-1".into(),
            w: 1920,
            h: 1080,
        };
        let dp2 = Source::Monitor {
            index: 1,
            name: "DP-2".into(),
            w: 1920,
            h: 1080,
        };
        app.monitors = vec![dp1.clone(), dp2.clone()];
        let hypr = [
            hypr_monitor(0, "DP-1", 0, 0),
            hypr_monitor(1, "DP-2", 1920, 0),
        ];
        let stream = portal_stream_with(Some((1920, 0)), None, None);
        let actual = app.source_returned_by_portal_with_hypr(&dp1, &stream, &hypr);
        assert_eq!(actual, dp2);
    }

    #[cfg(target_os = "linux")]
    fn answered_portal_stream_sized(
        size: Option<(u32, u32)>,
        kind: Option<crate::portal::PortalKind>,
    ) -> crate::portal::PortalStream {
        let fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        crate::portal::PortalStream {
            session_id: u64::MAX,
            fd,
            node_id: 0,
            size,
            position: None,
            kind,
            restore_token: None,
            closed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[cfg(target_os = "linux")]
    fn answered_portal_stream() -> crate::portal::PortalStream {
        answered_portal_stream_sized(Some((320, 180)), Some(crate::portal::PortalKind::Monitor))
    }

    #[cfg(target_os = "linux")]
    fn answered_pending_share(
        preset: usize,
        audio: crate::config::AudioChoice,
        cursor: bool,
    ) -> super::linux_ipc::PendingShare {
        let (tx, rx) = std::sync::mpsc::channel::<
            Result<crate::portal::PortalStream, crate::portal::ScreencastError>,
        >();
        tx.send(Ok(answered_portal_stream())).unwrap();
        super::linux_ipc::PendingShare::for_test(
            rx,
            crate::capture::test_source::source(320, 180),
            None,
            super::RoomIntent::Resolve,
            preset,
            audio,
            cursor,
        )
    }

    #[cfg(target_os = "linux")]
    fn portal_owner_app(
        tag: &str,
    ) -> (
        super::App,
        std::path::PathBuf,
        std::path::PathBuf,
        SimulatedBroker,
    ) {
        let (dir, path) = empty_profile(tag);
        let broker = SimulatedBroker::start();
        let mut cfg = crate::config::AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = enter_owner(&mut cfg, &path, &broker).expect("dono da sala fixa");
        let mut app = super::App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.owner = Some(owner);
        app.repaint_ctx = eframe::egui::Context::default();
        (app, dir, path, broker)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_portal_completion_preserves_current_preferences_not_old_snapshot() {
        use crate::config::AudioChoice;

        let (mut app, dir, path, broker) = portal_owner_app("portal-prefs");
        let old_audio = AudioChoice::Apps(vec!["Antigo".into()]);
        app.pending_share = Some(answered_pending_share(0, old_audio.clone(), false));
        // User changed preferences while the portal picker was open.
        app.cfg.preset = 1;
        app.cfg.audio = AudioChoice::Off;
        app.cfg.cursor = true;

        let ctx = eframe::egui::Context::default();
        app.poll_pending_share(&ctx);
        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        assert_eq!(
            app.sessions.len(),
            1,
            "a seleção concluída inicia a transmissão"
        );
        assert_eq!(app.cfg.preset, 1);
        assert_eq!(app.cfg.audio, AudioChoice::Off);
        assert!(app.cfg.cursor);

        let disk =
            crate::config::AppConfig::parse(&std::fs::read_to_string(&path).expect("config salvo"))
                .expect("config válido em disco");
        assert_eq!(
            disk.preset, 1,
            "o preset atual deve persistir, não o snapshot antigo"
        );
        assert_eq!(
            disk.audio,
            AudioChoice::Off,
            "o áudio atual deve persistir, não o snapshot antigo"
        );
        assert_ne!(disk.audio, old_audio);
        assert!(disk.cursor, "o cursor atual deve persistir, não o antigo");

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_portal_completion_after_invite_activation_keeps_assistir() {
        use crate::config::AudioChoice;

        let (mut app, dir, _path, broker) = portal_owner_app("portal-assistir");
        app.cfg.audio = AudioChoice::Off;
        let link = super::fixed_invite_link(app.owner.as_ref()).expect("convite do dono");
        app.pending_share = Some(answered_pending_share(0, AudioChoice::Off, false));
        let ctx = eframe::egui::Context::default();
        assert!(activate_link(&mut app, &ctx, &link), "ativação válida");
        assert_eq!(app.nav, super::Intencao::Assistir);

        app.poll_pending_share(&ctx);
        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        assert_eq!(app.sessions.len(), 1, "a seleção pendente ainda inicia");
        assert_eq!(
            app.nav,
            super::Intencao::Assistir,
            "concluir o portal não pode puxar a navegação para Início"
        );
        assert_eq!(
            app.tela(),
            super::Tela::Aguardando,
            "a sala deve continuar em Assistir/Aguardando, não em Transmitindo"
        );

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn r2_area1_linux_portal_start_keeps_invite_captured_at_click() {
        use crate::config::{AudioChoice, SourceChoice};

        let (mut app, dir, _path, broker) = portal_owner_app("portal-join-click");
        app.cfg.audio = AudioChoice::Off;
        app.cfg.source = SourceChoice::Monitor(0);
        app.monitors = vec![crate::capture::test_source::source(320, 180)];

        let key = crate::relay::new_signing_key();
        let room_a = crate::session::Room::generate();
        let room_b = crate::session::Room::generate();
        let link_a =
            RelayConfig::default().link_with_pubkey(&room_a, &crate::relay::pubkey_hex(&key));
        let link_b =
            RelayConfig::default().link_with_pubkey(&room_b, &crate::relay::pubkey_hex(&key));
        app.join_link_draft = link_a;

        app.start_with_room_intent(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::RoomIntent::Resolve,
        );
        assert!(
            app.pending_share.is_some(),
            "clique em iniciar abre o portal"
        );
        // Replace the pending portal answer with an immediately answered one.
        app.pending_share = Some(answered_pending_share(0, AudioChoice::Off, false));

        // User changes the invite draft while the portal picker is open.
        app.join_link_draft = link_b;
        let ctx = eframe::egui::Context::default();
        app.poll_pending_share(&ctx);

        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        assert_eq!(app.sessions.len(), 1, "transmissão de convite inicia");
        assert_eq!(
            app.sessions[0].room, room_a,
            "deve pedir vaga na sala A capturada no clique, não na sala B do rascunho"
        );

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn r2_area1_linux_portal_completion_records_returned_monitor_in_hud() {
        use crate::capture::Source;
        use crate::config::{AudioChoice, SourceChoice};

        let (mut app, dir, _path, broker) = portal_owner_app("portal-actual-monitor");
        app.cfg.audio = AudioChoice::Off;
        app.cfg.source = SourceChoice::Monitor(0);
        let requested = Source::Monitor {
            index: 0,
            name: crate::capture::test_source::TEST_SOURCE_NAME.into(),
            w: 320,
            h: 180,
        };
        let actual = Source::Monitor {
            index: 1,
            name: crate::capture::test_source::TEST_SOURCE_NAME.into(),
            w: 640,
            h: 360,
        };
        app.monitors = vec![requested.clone(), actual.clone()];

        let (tx, rx) = std::sync::mpsc::channel::<
            Result<crate::portal::PortalStream, crate::portal::ScreencastError>,
        >();
        tx.send(Ok(answered_portal_stream_sized(
            Some((640, 360)),
            Some(crate::portal::PortalKind::Monitor),
        )))
        .unwrap();
        app.pending_share = Some(super::linux_ipc::PendingShare::for_test(
            rx,
            requested,
            None,
            super::RoomIntent::Resolve,
            0,
            AudioChoice::Off,
            false,
        ));

        let ctx = eframe::egui::Context::default();
        app.poll_pending_share(&ctx);
        assert!(app.error.is_none(), "erro inesperado: {:?}", app.error);
        assert_eq!(app.sessions.len(), 1, "seleção do portal inicia");
        assert_eq!(
            app.session_sources[0].0,
            Some(actual),
            "o HUD deve registrar o monitor devolvido pelo portal, não o pedido"
        );

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn router_has_only_the_eight_screens_and_no_cut_surfaces() {
        use super::{EstadoAssistir, Intencao, Tela, derivar_tela};
        let todas = [
            Tela::Inicio,
            Tela::Escolher,
            Tela::Transmitindo,
            Tela::Aguardando,
            Tela::Conectando,
            Tela::Assistindo,
            Tela::Erro,
            Tela::Config,
        ];
        assert_eq!(todas.len(), 8);
        for tela in todas {
            // Exhaustive match: the router has no route/variant for cut surfaces.
            match tela {
                Tela::Inicio
                | Tela::Escolher
                | Tela::Transmitindo
                | Tela::Aguardando
                | Tela::Conectando
                | Tela::Assistindo
                | Tela::Erro
                | Tela::Config => {}
            }
            let nome = format!("{tela:?}").to_lowercase();
            for cortada in ["chat", "social", "servidor", "marketplace", "loja"] {
                assert!(!nome.contains(cortada), "rota cortada não deve existir");
            }
        }
        for intencao in [
            Intencao::Inicio,
            Intencao::Escolher,
            Intencao::Assistir,
            Intencao::Config,
        ] {
            let tela = derivar_tela(intencao, false, false, EstadoAssistir::default());
            assert!(todas.contains(&tela));
        }
    }
}
