//! Portable audio types, mixing helpers and process-tree logic.

use std::sync::atomic::Ordering::Relaxed;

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

pub(crate) const RATE: u32 = 48_000;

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
    let is = |pid: u32| {
        ps.iter()
            .any(|(p, _, n)| *p == pid && n.eq_ignore_ascii_case(exe))
    };
    ps.iter()
        .find(|(_, parent, n)| n.eq_ignore_ascii_case(exe) && !is(*parent))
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

/// Chosen voice devices (endpoint ids; empty = Windows default). Read each time a device opens.
pub static MIC_DEVICE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub static OUT_DEVICE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Bumped when the output device changes: open players move to it.
pub static OUT_GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Applies the person's device choice (empty = Windows default).
pub fn set_devices(mic: &str, out: &str) {
    *MIC_DEVICE.lock().unwrap() = mic.to_string();
    let mut o = OUT_DEVICE.lock().unwrap();
    if *o != out {
        *o = out.to_string();
        OUT_GEN.fetch_add(1, Relaxed);
    }
}
