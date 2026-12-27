//! Portable audio types, mixing helpers and process-tree logic.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::audio::processes;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AudioMode {
    Off,
    /// Everything you hear.
    System,
    /// Everything except one app's process tree (e.g. Discord voice).
    SystemExcept {
        pid: u32,
        name: String,
    },
    /// Everything except the named apps' process trees (own process always excluded).
    ExcludeApps(Vec<String>),
    /// Only these apps' process trees (e.g. the game and a music player), mixed.
    Apps(Vec<(u32, String)>),
    /// Only one app's process tree (e.g. the game).
    App {
        pid: u32,
        name: String,
    },
}

impl AudioMode {
    /// Default: whole system minus Discord when it's running (no voice echo), else whole system.
    pub fn default_auto() -> Self {
        match discord_pid() {
            Some(pid) => AudioMode::SystemExcept {
                pid,
                name: "Discord".into(),
            },
            None => AudioMode::System,
        }
    }

    pub fn label(&self) -> String {
        match self {
            AudioMode::Off => "Sem áudio".into(),
            AudioMode::System => "Todo o sistema".into(),
            AudioMode::SystemExcept { name, .. } => format!("Sistema sem o {name}"),
            AudioMode::ExcludeApps(names) if names.is_empty() => "Todo o sistema".into(),
            AudioMode::ExcludeApps(names) => format!("Sistema sem {}", names.join(", ")),
            AudioMode::App { name, .. } => format!("Só {name}"),
            AudioMode::Apps(a) => format!(
                "Só {}",
                a.iter()
                    .map(|x| x.1.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// Default list of call apps excluded from broadcast audio (case-insensitive names).
pub fn default_call_apps() -> Vec<String> {
    [
        "discord",
        "discordptb",
        "discordcanary",
        "vesktop",
        "equibop",
        "legcord",
        "teamspeak",
        "mumble",
        "zoom",
        "teams",
        "slack",
        "whatsapp",
        "telegram",
        "skype",
        "guilded",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Normalizes an executable name for case-insensitive comparison: strips any directory and a
/// trailing `.exe`, then lowercases it.
#[allow(dead_code)]
pub fn normalize_exe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let lower = base.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// Whether two executable names refer to the same app (case/path/`.exe` insensitive).
#[allow(dead_code)]
pub fn exe_matches(a: &str, b: &str) -> bool {
    let (a, b) = (normalize_exe_name(a), normalize_exe_name(b));
    !a.is_empty() && a == b
}

/// Game launchers and browsers: what they run is not part of the call app that opened them.
/// `msedgewebview2` stays out on purpose: Teams and WhatsApp play their calls through it.
const LAUNCHERS: &[&str] = &[
    "steam",
    "epicgameslauncher",
    "battle.net",
    "eadesktop",
    "upc",
    "ubisoftconnect",
    "galaxyclient",
    "riotclientservices",
    "xboxpcapp",
    "playnite.desktopapp",
    "playnite.fullscreenapp",
    "heroic",
    "lutris",
    "explorer",
    "chrome",
    "chromium",
    "msedge",
    "firefox",
    "brave",
    "opera",
    "vivaldi",
];

/// Whether an excluded app's tree stops at this child (Discord opens Steam, Steam opens the game).
#[allow(dead_code)]
pub(crate) fn is_launcher(exe: &str) -> bool {
    LAUNCHERS.contains(&normalize_exe_name(exe).as_str())
}

/// PIDs of `root` and its real descendants, skipping children born before their recorded parent
/// (PID reuse adoption, matching `adopted_in`) and the branches whose executable `cut` rejects.
#[allow(dead_code)]
fn tree_pids<F: Fn(u32) -> Option<u64>>(
    ps: &[(u32, u32, String)],
    birth: &F,
    root: u32,
    cut: fn(&str) -> bool,
) -> Vec<u32> {
    let mut visited = std::collections::HashSet::from([root]);
    let mut out = vec![root];
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        let parent_born = birth(p);
        for (c, _, exe) in ps.iter().filter(|(c, parent, _)| *parent == p && *c != p) {
            let adopted = matches!((parent_born, birth(*c)), (Some(pb), Some(cb)) if cb < pb);
            if !adopted && !cut(exe) && visited.insert(*c) {
                out.push(*c);
                stack.push(*c);
            }
        }
    }
    out
}

/// Resolves which active audio-session PIDs the per-app rule includes.
///
/// `exclude_mode == true` (`AudioAppMode::Exclude`) keeps everything except the listed apps'
/// trees, which end at launchers and browsers (`is_launcher`); `false` (`Include`) keeps only
/// the listed apps' trees. Adopted children do not belong to their recorded parent's tree, and
/// `own_pid` plus its real descendants are always removed.
#[allow(dead_code)]
pub fn resolve_included_pids(
    ps: &[(u32, u32, String)],
    birth: impl Fn(u32) -> Option<u64>,
    own_pid: u32,
    exclude_mode: bool,
    app_names: &[String],
    session_pids: &[u32],
) -> Vec<u32> {
    let own_tree: std::collections::HashSet<u32> = tree_pids(ps, &birth, own_pid, |_| false)
        .into_iter()
        .collect();
    let matches_any = |exe: &str| app_names.iter().any(|n| exe_matches(exe, n));
    let mut selected = std::collections::HashSet::new();
    if exclude_mode {
        let mut excluded = own_tree.clone();
        for (pid, _, exe) in ps {
            if matches_any(exe) {
                excluded.extend(tree_pids(ps, &birth, *pid, is_launcher));
            }
        }
        for &pid in session_pids {
            if !excluded.contains(&pid) {
                selected.insert(pid);
            }
        }
    } else {
        let mut included = std::collections::HashSet::new();
        for (pid, _, exe) in ps {
            if matches_any(exe) {
                included.extend(tree_pids(ps, &birth, *pid, |_| false));
            }
        }
        for &pid in session_pids {
            if included.contains(&pid) && !own_tree.contains(&pid) {
                selected.insert(pid);
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    session_pids
        .iter()
        .copied()
        .filter(|pid| selected.contains(pid) && seen.insert(*pid))
        .collect()
}

pub(crate) const RATE: u32 = 48_000;

/// How long a capture stays mute before the sender is warned.
pub(crate) const SILENCE_WARNING: Duration = Duration::from_secs(10);

/// When a capture last sent something audible (-80 dBFS). A capture that finds no app, or whose
/// thread died, still looks healthy from outside: this is what tells them apart.
pub(crate) struct SoundMeter {
    start: Instant,
    heard_ms: AtomicU64,
}

impl SoundMeter {
    pub(crate) fn new() -> Self {
        Self {
            start: Instant::now(),
            heard_ms: AtomicU64::new(0),
        }
    }

    pub(crate) fn note(&self, frame: &[f32]) {
        if frame.iter().any(|s| s.abs() > 1e-4) {
            self.reset();
        }
    }

    /// Restarts the count, e.g. when the capture rule changes.
    pub(crate) fn reset(&self) {
        self.heard_ms
            .store(self.start.elapsed().as_millis() as u64, Relaxed);
    }

    pub(crate) fn silent_for(&self) -> Duration {
        self.start
            .elapsed()
            .saturating_sub(Duration::from_millis(self.heard_ms.load(Relaxed)))
    }
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// One 20 ms stereo frame summed from every app's queue (a queue short of a frame gives what it
/// has: a silent app delivers nothing at all), clamped so loud apps never clip Opus.
pub(crate) fn mix_frame(qs: &mut [Vec<f32>], out: &mut [f32]) {
    out.fill(0.0);
    for q in qs {
        let take = q.len().min(out.len());
        if take > 0 {
            for (o, &s) in out[..take].iter_mut().zip(&q[..take]) {
                *o += s;
            }
            q.drain(..take);
        }
    }
    for o in out.iter_mut() {
        *o = o.clamp(-1.0, 1.0);
    }
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
/// Drift guard: never let more than 5 frames (100 ms) pile up, draining whole frames to preserve L/R alignment.
pub(crate) fn trim_capture_queue(pcm: &mut Vec<f32>, need: usize) {
    if need > 0 && pcm.len() > need * 5 {
        let excess = pcm.len() - need * 2;
        pcm.drain(..excess - excess % need);
    }
}

/// Root process of a multi-process app: the instance of `exe` whose parent isn't also `exe`.
pub fn root_pid(exe: &str) -> Option<u32> {
    let ps = processes();
    let is = |pid: u32| ps.iter().any(|(p, _, n)| *p == pid && exe_matches(n, exe));
    ps.iter()
        .find(|(_, parent, n)| exe_matches(n, exe) && !is(*parent))
        .map(|(p, _, _)| *p)
}

#[cfg(any(windows, test))] // only the Windows backend (and tests) use this on this OS
pub(crate) fn adopted_in(
    ps: &[(u32, u32, String)],
    birth: impl Fn(u32) -> Option<u64>,
    pid: u32,
) -> Vec<String> {
    let mut visited = std::collections::HashSet::from([pid]);
    let mut tree = vec![pid];
    let mut fake = vec![];
    while let Some(p) = tree.pop() {
        let Some(born) = birth(p) else { continue };
        for (c, _, name) in ps.iter().filter(|(c, parent, _)| *parent == p && *c != p) {
            match birth(*c) {
                Some(b) if b < born => fake.push(name.clone()),
                _ if visited.insert(*c) => tree.push(*c),
                _ => {}
            }
        }
    }
    fake.sort();
    fake.dedup();
    fake
}

/// Process names of Discord and its common clients (matched case-insensitively).
#[cfg(windows)]
const DISCORD_PROCESSES: &[&str] = &["Discord.exe", "DiscordPTB.exe", "DiscordCanary.exe"];
#[cfg(target_os = "linux")]
const DISCORD_PROCESSES: &[&str] = &[
    "discord",
    "DiscordPTB",
    "DiscordCanary",
    "vesktop",
    "equibop",
    "legcord",
    "armcord",
    "dorion",
    "webcord",
];

pub fn discord_pid() -> Option<u32> {
    DISCORD_PROCESSES.iter().find_map(|e| root_pid(e))
}

/// Chosen playback device (endpoint id; empty = system default). Read each time a device opens.
pub static OUT_DEVICE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Bumped when the output device changes: open players move to it.
pub static OUT_GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Applies the person's playback device choice (empty = system default).
pub fn set_devices(out: &str) {
    let mut o = OUT_DEVICE.lock().unwrap();
    if *o != out {
        *o = out.to_string();
        OUT_GEN.fetch_add(1, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, parent: u32, exe: &str) -> (u32, u32, String) {
        (pid, parent, exe.to_string())
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn default_call_apps_covers_call_clients_and_variants() {
        let apps = default_call_apps();
        assert!(!apps.is_empty(), "default call app list must not be empty");
        let normalized: Vec<String> = apps
            .iter()
            .map(|n| {
                let base = n.rsplit(['/', '\\']).next().unwrap_or(n).trim();
                let lower = base.to_lowercase();
                lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
            })
            .collect();
        for expected in [
            "discord",
            "discordptb",
            "discordcanary",
            "vesktop",
            "equibop",
            "legcord",
            "teamspeak",
            "mumble",
            "zoom",
            "teams",
            "slack",
            "whatsapp",
            "telegram",
            "skype",
            "guilded",
        ] {
            assert!(
                normalized.iter().any(|n| n == expected),
                "default_call_apps must include {expected}: {apps:?}"
            );
        }
    }

    #[test]
    fn exe_matches_ignores_case_paths_and_exe_suffix() {
        assert!(exe_matches("DISCORD.EXE", "discord"));
        assert!(exe_matches("discord", "DISCORD.EXE"));
        assert!(exe_matches("C:\\Apps\\DiscordPTB.exe", "discordptb"));
        assert!(exe_matches("/usr/bin/Vesktop", "vesktop"));
        assert!(!exe_matches("DiscordPTB", "Discord"));
        assert!(!exe_matches("", "discord"));
        assert!(!exe_matches("discord", ""));
        assert_eq!(normalize_exe_name("C:\\Apps\\DiscordPTB.exe"), "discordptb");
        assert_eq!(normalize_exe_name("/usr/bin/Vesktop"), "vesktop");
        assert_eq!(normalize_exe_name("Teams.EXE"), "teams");
    }

    #[test]
    fn exclude_mode_keeps_game_and_excludes_call_apps_and_children() {
        let ps = vec![
            proc(10, 0, "game.exe"),
            proc(20, 0, "DiscordPTB.exe"),
            proc(21, 20, "Discord Helper.exe"),
            proc(30, 0, "Zoom.exe"),
        ];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                10 => Some(100),
                20 => Some(100),
                21 => Some(200),
                30 => Some(100),
                _ => None,
            }
        };
        let app_names = names(&["discordptb", "Zoom"]);
        let session_pids = [10, 20, 21, 30];
        let included = resolve_included_pids(&ps, birth, 999, true, &app_names, &session_pids);
        assert!(
            included.contains(&10),
            "jogo deve ser incluído: {included:?}"
        );
        for excluded in [20, 21, 30] {
            assert!(
                !included.contains(&excluded),
                "app de chamada/processo filho {excluded} não pode entrar: {included:?}"
            );
        }
    }

    #[test]
    fn sound_meter_counts_only_audible_frames() {
        let meter = SoundMeter::new();
        std::thread::sleep(Duration::from_millis(60));
        // What decoded Opus silence looks like.
        meter.note(&[0.0, 2.0e-34, -2.0e-34]);
        assert!(meter.silent_for() >= Duration::from_millis(60));
        meter.note(&[0.0, -0.01]);
        assert!(meter.silent_for() < Duration::from_millis(60));
    }

    #[test]
    fn excluded_tree_stops_at_launchers_but_keeps_call_helpers() {
        let ps = vec![
            proc(1, 0, "instscreen.exe"),
            proc(2, 1, "chrome.exe"),
            proc(20, 0, "Discord.exe"),
            proc(21, 20, "Discord Helper.exe"),
            proc(22, 20, "msedgewebview2.exe"),
            proc(30, 20, "steam.exe"),
            proc(40, 30, "MonsterHunterWilds.exe"),
            proc(50, 20, "chrome.exe"),
            proc(60, 30, "Zoom.exe"),
            proc(61, 60, "zoom_helper.exe"),
        ];
        let birth = |pid: u32| Some(u64::from(pid));
        let sessions = [2, 20, 21, 22, 30, 40, 50, 60, 61];
        assert_eq!(
            resolve_included_pids(&ps, birth, 1, true, &default_call_apps(), &sessions),
            vec![30, 40, 50],
            "o jogo e o navegador abertos pelo Discord entram; chamadas e a árvore própria não"
        );
        assert_eq!(
            resolve_included_pids(
                &ps,
                birth,
                1,
                true,
                &names(&["discord", "steam"]),
                &[30, 40]
            ),
            Vec::<u32>::new(),
            "lançador excluído de propósito leva os jogos dele"
        );
        assert_eq!(
            resolve_included_pids(&ps, birth, 1, false, &names(&["discord"]), &[40]),
            vec![40],
            "o modo de inclusão continua descendo por lançadores"
        );
    }

    #[test]
    fn adopted_process_is_not_excluded_as_child_of_excluded_app() {
        let ps = vec![proc(40, 0, "DiscordPTB.exe"), proc(41, 40, "game.exe")];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                40 => Some(500),
                41 => Some(100),
                _ => None,
            }
        };
        let app_names = names(&["DiscordPTB"]);
        let session_pids = [40, 41];
        let included = resolve_included_pids(&ps, birth, 999, true, &app_names, &session_pids);
        assert!(
            included.contains(&41),
            "processo adotado (nascido antes do pai registrado) não pode ser excluído: {included:?}"
        );
        assert!(!included.contains(&40), "DiscordPTB excluído: {included:?}");
    }

    #[test]
    fn own_pid_and_direct_children_are_never_included() {
        let ps = vec![
            proc(500, 0, "instscreen.exe"),
            proc(501, 500, "instscreen.exe"),
            proc(600, 0, "game.exe"),
        ];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                500 => Some(100),
                501 => Some(200),
                600 => Some(100),
                _ => None,
            }
        };
        let session_pids = [500, 501, 600];

        let excluded_mode = resolve_included_pids(&ps, birth, 500, true, &[], &session_pids);
        assert!(
            excluded_mode.contains(&600),
            "outro app deve entrar em modo Exclude: {excluded_mode:?}"
        );
        for own in [500, 501] {
            assert!(
                !excluded_mode.contains(&own),
                "próprio app/filho direto nunca entram (Exclude): {excluded_mode:?}"
            );
        }

        let own_names = names(&["instscreen", "game.exe"]);
        let include_mode = resolve_included_pids(&ps, birth, 500, false, &own_names, &session_pids);
        assert!(
            include_mode.contains(&600),
            "app listado deve entrar em modo Include: {include_mode:?}"
        );
        for own in [500, 501] {
            assert!(
                !include_mode.contains(&own),
                "próprio app/filho direto nunca entram mesmo se listados (Include): {include_mode:?}"
            );
        }
    }

    #[test]
    fn include_mode_keeps_listed_apps_and_non_adopted_children_only() {
        let ps = vec![
            proc(500, 0, "instscreen.exe"),
            proc(600, 0, "game.exe"),
            proc(601, 600, "game_helper.exe"),
            proc(602, 600, "old_child.exe"),
            proc(700, 0, "spotify.exe"),
            proc(701, 700, "spotify_helper.exe"),
        ];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                500 => Some(100),
                600 => Some(500),
                601 => Some(700),
                602 => Some(100),
                700 => Some(500),
                701 => Some(700),
                _ => None,
            }
        };
        let app_names = names(&["GAME.EXE"]);
        let session_pids = [500, 600, 601, 602, 700, 701];
        let included = resolve_included_pids(&ps, birth, 500, false, &app_names, &session_pids);
        for expected in [600, 601] {
            assert!(
                included.contains(&expected),
                "app listado e filho não adotado {expected} devem entrar: {included:?}"
            );
        }
        for excluded in [500, 602, 700, 701] {
            assert!(
                !included.contains(&excluded),
                "não listado/adotado/próprio {excluded} não pode entrar: {included:?}"
            );
        }
    }
}
