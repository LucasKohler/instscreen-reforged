//! Pure PipeWire node logic (no PipeWire types): device classification, "which app stream is
//! this?" matching for per-app capture, port/channel pairing for links, and app-list helpers.
//! Everything here is hermetic and unit-tested; the PipeWire glue lives in `platform/linux/pw.rs`.

use super::audio::AudioMode;
use std::collections::{BTreeMap, HashSet};
#[cfg(any(target_os = "linux", test))]
use std::time::{Duration, Instant};

/// Whether a PipeWire audio device node is something to play to or something to record from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeviceKind {
    Sink,
    Source,
}

/// Maps a node's `media.class` to a device kind; stream nodes and everything else give `None`.
pub(crate) fn classify_device(media_class: &str) -> Option<DeviceKind> {
    match media_class {
        "Audio/Sink" => Some(DeviceKind::Sink),
        "Audio/Source" | "Audio/Source/Virtual" => Some(DeviceKind::Source),
        _ => None,
    }
}

/// Picks the label shown to the person: description, else nick, else the node name.
pub(crate) fn device_label(name: &str, description: &str, nick: &str) -> String {
    [description, nick, name]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// Sorts `(node.name, label)` pairs by label (case-insensitive), then by name; drops duplicates
/// and entries without a node name (they could not be targeted anyway).
pub(crate) fn sort_devices(mut list: Vec<(String, String)>) -> Vec<(String, String)> {
    list.retain(|(name, _)| !name.is_empty());
    list.sort_by_cached_key(|(name, label)| (label.to_lowercase(), name.clone()));
    list.dedup_by(|a, b| a.0 == b.0);
    list
}

/// The identifying properties of a `Stream/Output/Audio` node (empty string = absent).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NodeProps {
    /// `application.process.binary`
    pub binary: String,
    /// `application.name`
    pub app_name: String,
    /// `pipewire.access.portal.app_id` (Flatpak / portal application id)
    pub portal_app_id: String,
    /// `application.process.id`
    pub pid: Option<u32>,
    /// `node.name`
    pub node_name: String,
    /// `client.id` (links the node to a PipeWire Client global)
    pub client_id: Option<u32>,
}

/// Identity properties carried by a PipeWire `Client` global, used to enrich nodes that omit
/// `application.process.id` or identity fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ClientProps {
    pub binary: String,
    pub app_name: String,
    pub portal_app_id: String,
    pub pid: Option<u32>,
}

/// Fills only missing node identity fields from its PipeWire client.
pub(crate) fn merge_client_props(p: &mut NodeProps, client: Option<&ClientProps>) {
    let Some(c) = client else { return };
    if p.binary.trim().is_empty() {
        p.binary = c.binary.clone();
    }
    if p.app_name.trim().is_empty() {
        p.app_name = c.app_name.clone();
    }
    if p.portal_app_id.trim().is_empty() {
        p.portal_app_id = c.portal_app_id.clone();
    }
    if p.pid.is_none() {
        p.pid = c.pid;
    }
}

/// A PID or a set of PIDs that belong to our own process tree. Kept generic so callers that
/// only know their own PID and callers passing the whole descendant set share one matcher.
pub(crate) trait OwnPids {
    fn contains_pid(&self, pid: u32) -> bool;
}

impl OwnPids for u32 {
    fn contains_pid(&self, pid: u32) -> bool {
        pid != 0 && *self == pid
    }
}

impl OwnPids for HashSet<u32> {
    fn contains_pid(&self, pid: u32) -> bool {
        pid != 0 && self.contains(&pid)
    }
}

impl OwnPids for Vec<u32> {
    fn contains_pid(&self, pid: u32) -> bool {
        pid != 0 && self.contains(&pid)
    }
}

impl OwnPids for [u32] {
    fn contains_pid(&self, pid: u32) -> bool {
        pid != 0 && self.contains(&pid)
    }
}

impl<const N: usize> OwnPids for [u32; N] {
    fn contains_pid(&self, pid: u32) -> bool {
        pid != 0 && self.contains(&pid)
    }
}

impl<T: OwnPids + ?Sized> OwnPids for &T {
    fn contains_pid(&self, pid: u32) -> bool {
        (**self).contains_pid(pid)
    }
}

/// `root` plus every process reachable through recorded parent links.
pub(crate) fn process_tree_pids(ps: &[(u32, u32, String)], root: u32) -> HashSet<u32> {
    let mut out = HashSet::from([root]);
    let mut stack = vec![root];
    while let Some(parent) = stack.pop() {
        for &(pid, ppid, _) in ps {
            if ppid == parent && pid != parent && out.insert(pid) {
                stack.push(pid);
            }
        }
    }
    out
}

/// Substrings that identify Discord and its third-party clients (all lowercase).
const DISCORD_TOKENS: [&str; 7] = [
    "discord", "vesktop", "equibop", "armcord", "legcord", "dorion", "webcord",
];

/// Does this lowercase text name Discord or one of its clients?
fn mentions_discord(lower: &str) -> bool {
    DISCORD_TOKENS.iter().any(|t| lower.contains(t))
}

/// Is this node Discord (or a client such as Vesktop)? Case-insensitive over the binary, the
/// application name and the portal id (`com.discordapp.Discord`, `dev.vencord.Vesktop`). A bare
/// `electron` binary only counts when the application name mentions Discord, which the field
/// check below already guarantees. Chromium's `WEBRTC VoiceEngine` stream is Discord's voice.
pub(crate) fn is_discord(p: &NodeProps) -> bool {
    [&p.binary, &p.app_name, &p.portal_app_id]
        .into_iter()
        .any(|f| mentions_discord(&f.to_lowercase()))
        || is_discord_voice(p)
}

/// Chromium's shared voice stream, used by Discord and its clients for calls.
fn is_discord_voice(p: &NodeProps) -> bool {
    p.app_name.trim().eq_ignore_ascii_case("WEBRTC VoiceEngine")
}

/// Which node streams to capture: only these apps, or everything except these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Selector {
    Include {
        names: Vec<String>,
        pids: Vec<u32>,
    },
    Exclude {
        names: Vec<String>,
        pids: Vec<u32>,
        discord: bool,
    },
}

impl Selector {
    /// The per-stream selector of a capture mode; only `Off` yields `None`.
    pub(crate) fn from_mode(mode: &AudioMode) -> Option<Self> {
        let pids = |v: &[u32]| v.iter().copied().filter(|p| *p != 0).collect::<Vec<_>>();
        match mode {
            AudioMode::Off => None,
            // Always an explicit selector: the empty Exclude still drops our own process tree,
            // so playback from instscreen is never recaptured through the sink monitor.
            AudioMode::System => Some(Self::Exclude {
                names: Vec::new(),
                pids: Vec::new(),
                discord: false,
            }),
            AudioMode::App { pid, name } => Some(Self::Include {
                names: vec![name.clone()],
                pids: pids(&[*pid]),
            }),
            AudioMode::Apps(list) => Some(Self::Include {
                names: list.iter().map(|(_, n)| n.clone()).collect(),
                pids: pids(&list.iter().map(|(p, _)| *p).collect::<Vec<_>>()),
            }),
            AudioMode::SystemExcept { pid, name } => Some(Self::Exclude {
                names: vec![name.clone()],
                pids: pids(&[*pid]),
                discord: name.eq_ignore_ascii_case("discord")
                    || mentions_discord(&name.to_lowercase()),
            }),
            // Always a selector, even with no names: the empty Exclude still excludes our own
            // PID through `node_matches`, instead of falling back to full-sink capture.
            AudioMode::ExcludeApps(names) => Some(Self::Exclude {
                names: names.clone(),
                pids: vec![],
                discord: false,
            }),
        }
    }
}

/// Lowercases a configured app name and strips directories and a trailing `.exe`, so names
/// migrated from a Windows config (`Discord.exe`, `C:\\Games\\Game.exe`) still match.
fn normalize_name(n: &str) -> String {
    let base = n.rsplit(['/', '\\']).next().unwrap_or(n).trim();
    let lower = base.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

fn exe_name_matches(name: &str, wanted: &str) -> bool {
    let w = normalize_name(wanted);
    !w.is_empty() && normalize_name(name) == w
}

fn process_matches_names(name: &str, names: &[String]) -> bool {
    names.iter().any(|wanted| exe_name_matches(name, wanted))
}

fn ancestor_processes(procs: &[(u32, u32, String)], pid: u32) -> Vec<(u32, &str)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = pid;
    while cur != 0 && seen.insert(cur) {
        let Some((p, ppid, name)) = procs.iter().find(|(p, _, _)| *p == cur) else {
            break;
        };
        out.push((*p, name.as_str()));
        cur = *ppid;
    }
    out
}

fn is_own_node(p: &NodeProps, own_pids: &impl OwnPids) -> bool {
    if p.pid.is_some_and(|pid| own_pids.contains_pid(pid)) {
        return true;
    }
    if p.node_name
        .trim()
        .to_ascii_lowercase()
        .starts_with("instscreen-")
    {
        return true;
    }
    normalize_name(&p.app_name) == "instscreen" || normalize_name(&p.binary) == "instscreen"
}

fn name_matches(p: &NodeProps, wanted: &str) -> bool {
    let w = normalize_name(wanted);
    if w.is_empty() {
        return false;
    }
    let exact = |f: &str| !f.is_empty() && normalize_name(f) == w;
    if exact(&p.binary) || exact(&p.app_name) || exact(&p.portal_app_id) {
        return true;
    }
    p.portal_app_id
        .rsplit('.')
        .next()
        .is_some_and(|last| !last.is_empty() && normalize_name(last) == w)
}

const GENERIC_BROWSER_TOKENS: [&str; 8] = [
    "chrome", "chromium", "firefox", "brave", "msedge", "edge", "opera", "vivaldi",
];

/// Browser/Electron binaries can host a web call (`WEBRTC VoiceEngine`) without identifying the
/// call app itself.
fn is_generic_browser_binary(binary: &str) -> bool {
    let b = normalize_name(binary);
    b.is_empty()
        || b == "electron"
        || b.split(['-', '_', '.', ' '])
            .any(|part| GENERIC_BROWSER_TOKENS.contains(&part))
}

fn is_generic_browser_portal(portal: &str) -> bool {
    let lower = portal.trim().to_lowercase();
    lower.is_empty() || GENERIC_BROWSER_TOKENS.iter().any(|t| lower.contains(t))
}

/// Generic browser/Electron identities do not identify a specific client; a real app binary or
/// a non-browser portal application id does.
fn has_explicit_client_identity(p: &NodeProps) -> bool {
    let explicit_binary = !is_generic_browser_binary(&p.binary);
    let explicit_portal = !is_generic_browser_portal(&p.portal_app_id);
    explicit_binary || explicit_portal
}

/// Should this app stream be linked into the capture? Our own process tree never is, in any
/// mode (that would feed our own voice and watch playback back to the viewers), and a node's
/// configured app rule also applies through its process ancestry (e.g. a call-worker child of
/// DiscordPTB).
pub(crate) fn node_matches(
    p: &NodeProps,
    sel: &Selector,
    own_pids: impl OwnPids,
    procs: &[(u32, u32, String)],
) -> bool {
    if is_own_node(p, &own_pids) {
        return false;
    }
    let ancestors: Vec<(u32, &str)> = p
        .pid
        .filter(|_| !procs.is_empty())
        .map(|pid| ancestor_processes(procs, pid))
        .unwrap_or_default();
    let by_pid = |pids: &[u32]| p.pid.is_some_and(|x| x != 0 && pids.contains(&x));
    let ancestor_by_pid = |pids: &[u32]| {
        ancestors
            .iter()
            .any(|(pid, _)| *pid != 0 && pids.contains(pid))
    };
    let ancestor_by_name = |names: &[String]| {
        ancestors
            .iter()
            .any(|(_, exe)| process_matches_names(exe, names))
    };
    match sel {
        Selector::Include { names, pids } => {
            by_pid(pids)
                || names.iter().any(|n| name_matches(p, n))
                || ancestor_by_pid(pids)
                || ancestor_by_name(names)
        }
        Selector::Exclude {
            names,
            pids,
            discord,
        } => {
            // What a launcher or browser runs is not part of the call app that opened it.
            let end = ancestors
                .iter()
                .position(|(_, exe)| crate::media::audio::is_launcher(exe))
                .map_or(ancestors.len(), |i| i + 1);
            let ancestors = &ancestors[..end];
            let listed_discord = names.iter().any(|n| mentions_discord(&normalize_name(n)));
            let generic_voice =
                listed_discord && is_discord_voice(p) && !has_explicit_client_identity(p);
            let direct = by_pid(pids)
                || names.iter().any(|n| name_matches(p, n))
                || (*discord && is_discord(p))
                || generic_voice;
            let ancestor_excluded = ancestors
                .iter()
                .any(|(pid, exe)| pids.contains(pid) || process_matches_names(exe, names))
                || (*discord
                    && ancestors
                        .iter()
                        .any(|(_, exe)| mentions_discord(&normalize_name(exe))));
            !(direct || ancestor_excluded)
        }
    }
}

/// The name shown in the app picker: the binary's file name, else the application name, else the
/// portal application id.
pub(crate) fn display_name(p: &NodeProps) -> Option<String> {
    let bin = p.binary.rsplit(['/', '\\']).next().unwrap_or("").trim();
    [bin, p.app_name.trim(), p.portal_app_id.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

/// Distinct picker names of the given app streams (own process tree excluded), sorted
/// case-insensitively.
pub(crate) fn app_list<'a>(
    nodes: impl IntoIterator<Item = &'a NodeProps>,
    own_pids: impl OwnPids,
) -> Vec<String> {
    let mut names: Vec<String> = nodes
        .into_iter()
        .filter(|p| !is_own_node(p, &own_pids))
        .filter_map(display_name)
        .collect();
    names.sort_by_cached_key(|n| n.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

/// Active app streams for the picker: distinct names with their output peak, aggregated by the
/// highest peak per executable. Peaks are clamped to 0.0..=1.0.
pub(crate) fn session_list<'a>(
    nodes: impl IntoIterator<Item = (&'a NodeProps, f32)>,
    own_pids: impl OwnPids,
) -> Vec<(String, f32)> {
    let mut sessions: BTreeMap<String, (String, f32)> = BTreeMap::new();
    for (p, peak) in nodes {
        if is_own_node(p, &own_pids) {
            continue;
        }
        let Some(name) = display_name(p) else {
            continue;
        };
        let peak = if peak.is_finite() {
            peak.clamp(0.0, 1.0)
        } else {
            0.0
        };
        sessions
            .entry(name.to_lowercase())
            .and_modify(|(_, best)| *best = best.max(peak))
            .or_insert((name, peak));
    }
    sessions.into_values().collect()
}

/// Audio channel of a port (`audio.channel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chan {
    Left,
    Right,
    Mono,
    Other,
}

pub(crate) fn parse_channel(s: &str) -> Chan {
    match s {
        "FL" => Chan::Left,
        "FR" => Chan::Right,
        "MONO" => Chan::Mono,
        _ => Chan::Other,
    }
}

/// Decides which output port feeds which of our two input ports. `outs`/`ins` are
/// `(port id, channel)`. FL goes to FL and FR to FR; a MONO (or lone) output feeds both; extra
/// surround channels are ignored. Our input ports without a channel name are taken as L then R by
/// id. Result: `(out port, in port)` pairs, each pair once.
pub(crate) fn pair_ports(outs: &[(u32, Chan)], ins: &[(u32, Chan)]) -> Vec<(u32, u32)> {
    let mut ins: Vec<(u32, Chan)> = ins.to_vec();
    ins.sort_by_key(|p| p.0);
    if !ins.iter().any(|p| matches!(p.1, Chan::Left | Chan::Right)) {
        for (slot, chan) in ins.iter_mut().zip([Chan::Left, Chan::Right]) {
            slot.1 = chan;
        }
    }
    let mut outs: Vec<(u32, Chan)> = outs.to_vec();
    outs.sort_by_key(|p| p.0);
    if outs.len() == 1 {
        outs[0].1 = Chan::Mono;
    }
    let find = |c: Chan| outs.iter().find(|p| p.1 == c).map(|p| p.0);
    let mut pairs = Vec::new();
    for (in_port, chan) in ins {
        let src = match chan {
            Chan::Left => find(Chan::Left).or(find(Chan::Mono)),
            Chan::Right => find(Chan::Right).or(find(Chan::Mono)),
            _ => None,
        };
        if let Some(o) = src {
            pairs.push((o, in_port));
        }
    }
    pairs
}

/// An app stream as known to the link manager: node id, identity and its output ports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownNode {
    pub id: u32,
    pub props: NodeProps,
    pub outputs: Vec<(u32, Chan)>,
}

/// One link from an app output port into our capture input port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct LinkEnd {
    pub node: u32,
    pub out_port: u32,
    pub in_port: u32,
}

/// Links to create and links to destroy to realize a selector over the current graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LinkPlan {
    pub connect: Vec<LinkEnd>,
    pub disconnect: Vec<LinkEnd>,
}

/// Pure link reconciliation: wants every matching app stream paired to our input ports, keeps
/// already-active wanted links, disconnects stale or no-longer-matching links and returns an
/// empty desired set for `None` (paused/off).
pub(crate) fn reconcile_links<O: OwnPids + ?Sized>(
    selector: Option<&Selector>,
    own_pids: &O,
    procs: &[(u32, u32, String)],
    nodes: &[KnownNode],
    inputs: &[(u32, Chan)],
    active: &[LinkEnd],
) -> LinkPlan {
    let mut wanted = Vec::new();
    if let Some(sel) = selector
        && !inputs.is_empty()
    {
        for node in nodes {
            if !node_matches(&node.props, sel, own_pids, procs) {
                continue;
            }
            for (out_port, in_port) in pair_ports(&node.outputs, inputs) {
                wanted.push(LinkEnd {
                    node: node.id,
                    out_port,
                    in_port,
                });
            }
        }
    }
    wanted.sort();
    wanted.dedup();
    let mut active = active.to_vec();
    active.sort();
    active.dedup();
    let wanted_set: HashSet<LinkEnd> = wanted.iter().copied().collect();
    let active_set: HashSet<LinkEnd> = active.iter().copied().collect();
    LinkPlan {
        connect: wanted
            .into_iter()
            .filter(|link| !active_set.contains(link))
            .collect(),
        disconnect: active
            .into_iter()
            .filter(|link| !wanted_set.contains(link))
            .collect(),
    }
}

/// Real-time 20 ms cadence of the audio RTP clock.
#[cfg(any(target_os = "linux", test))]
pub(crate) const FRAME_MS: Duration = Duration::from_millis(20);

/// How many silent 20 ms frames are due now, and the next deadline (mirrors the Windows
/// keep-alive: real-time cadence, never a burst of more than 4 frames after a long sleep).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn keepalive_step(now: Instant, mut next: Instant) -> (u32, Instant) {
    let mut due = 0;
    while now >= next {
        due += 1;
        next += FRAME_MS;
        if now.saturating_duration_since(next) > Duration::from_millis(60) {
            next = now + FRAME_MS;
            break;
        }
    }
    (due, next)
}

/// Returns the current RTP timestamp and advances the clock by `samples`, keeping audio and
/// silence frames on one monotonic timeline across filter changes.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn advance_rtp(rtp: &mut u64, samples: usize) -> u64 {
    let current = *rtp;
    *rtp = rtp.wrapping_add(samples as u64);
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn node_matches(p: &NodeProps, sel: &Selector, own_pids: impl OwnPids) -> bool {
        super::node_matches(p, sel, own_pids, &[])
    }

    fn reconcile_links<O: OwnPids + ?Sized>(
        selector: Option<&Selector>,
        own_pids: &O,
        nodes: &[KnownNode],
        inputs: &[(u32, Chan)],
        active: &[LinkEnd],
    ) -> LinkPlan {
        super::reconcile_links(selector, own_pids, &[], nodes, inputs, active)
    }

    fn props(binary: &str, app: &str, portal: &str, pid: Option<u32>) -> NodeProps {
        NodeProps {
            binary: binary.into(),
            app_name: app.into(),
            portal_app_id: portal.into(),
            pid,
            node_name: String::new(),
            client_id: None,
        }
    }

    fn include(names: &[&str], pids: &[u32]) -> Selector {
        Selector::Include {
            names: names.iter().map(|s| s.to_string()).collect(),
            pids: pids.to_vec(),
        }
    }

    fn exclude(names: &[&str], pids: &[u32], discord: bool) -> Selector {
        Selector::Exclude {
            names: names.iter().map(|s| s.to_string()).collect(),
            pids: pids.to_vec(),
            discord,
        }
    }

    #[test]
    fn classifies_devices() {
        assert_eq!(classify_device("Audio/Sink"), Some(DeviceKind::Sink));
        assert_eq!(classify_device("Audio/Source"), Some(DeviceKind::Source));
        assert_eq!(
            classify_device("Audio/Source/Virtual"),
            Some(DeviceKind::Source)
        );
        for other in [
            "Stream/Output/Audio",
            "Stream/Input/Audio",
            "Video/Source",
            "Audio/Duplex",
            "",
            "audio/sink",
        ] {
            assert_eq!(classify_device(other), None, "{other}");
        }
    }

    #[test]
    fn device_labels_and_sorting() {
        assert_eq!(device_label("n", "Desc", "Nick"), "Desc");
        assert_eq!(device_label("n", "", "Nick"), "Nick");
        assert_eq!(device_label("n", "", ""), "n");
        let out = sort_devices(vec![
            ("b".into(), "zeta".into()),
            ("a".into(), "Alpha".into()),
            ("a".into(), "Alpha".into()),
            ("".into(), "ghost".into()),
            ("c".into(), "beta".into()),
        ]);
        let names: Vec<&str> = out.iter().map(|d| d.0.as_str()).collect();
        assert_eq!(names, ["a", "c", "b"]);
    }

    #[test]
    fn discord_variants() {
        for p in [
            props("Discord", "Discord", "", Some(1)),
            props("discord", "", "", None),
            props("DiscordPTB", "", "", None),
            props("", "", "com.discordapp.Discord", None),
            props("", "", "dev.vencord.Vesktop", None),
            props("vesktop", "", "", None),
            props("electron", "Discord", "", None),
            props("equibop", "", "", None),
            props("ArmCord", "", "", None),
            props("legcord", "", "", None),
            props("dorion", "", "", None),
            props("webcord", "", "", None),
            props("", "WEBRTC VoiceEngine", "", None),
            props("", "webrtc voiceengine", "", None),
        ] {
            assert!(is_discord(&p), "{p:?}");
        }
        for p in [
            props("firefox", "Firefox", "org.mozilla.firefox", Some(2)),
            props("electron", "Slack", "", None),
            props("", "", "", None),
            props("mpv", "mpv Media Player", "", None),
        ] {
            assert!(!is_discord(&p), "{p:?}");
        }
    }

    #[test]
    fn include_matches_by_pid_or_name() {
        let sel = include(&["Game.exe", "/usr/bin/Spotify"], &[42]);
        assert!(node_matches(&props("x", "y", "", Some(42)), &sel, 7));
        assert!(node_matches(&props("game", "", "", Some(9)), &sel, 7));
        assert!(node_matches(&props("", "SPOTIFY", "", None), &sel, 7));
        assert!(node_matches(&props("", "", "spotify", None), &sel, 7));
        assert!(!node_matches(
            &props("firefox", "Firefox", "", Some(9)),
            &sel,
            7
        ));
        // empty props never match an include; an empty wanted name never matches empty fields
        assert!(!node_matches(&NodeProps::default(), &sel, 7));
        assert!(!node_matches(
            &NodeProps::default(),
            &include(&[""], &[0]),
            7
        ));
    }

    #[test]
    fn windows_style_names_are_normalized() {
        let sel = include(&["C:\\Games\\Cool Game.EXE"], &[]);
        assert!(node_matches(&props("cool game", "", "", None), &sel, 1));
        assert!(node_matches(&props("Cool Game.exe", "", "", None), &sel, 1));
    }

    #[test]
    fn exclude_matches_everything_else() {
        let sel = exclude(&["Discord"], &[100], true);
        assert!(node_matches(&NodeProps::default(), &sel, 7));
        assert!(node_matches(
            &props("firefox", "Firefox", "", Some(3)),
            &sel,
            7
        ));
        assert!(!node_matches(&props("x", "", "", Some(100)), &sel, 7));
        assert!(!node_matches(&props("discord", "", "", Some(5)), &sel, 7));
        assert!(!node_matches(
            &props("", "", "dev.vencord.Vesktop", None),
            &sel,
            7
        ));
        assert!(!node_matches(
            &props("", "WEBRTC VoiceEngine", "", None),
            &sel,
            7
        ));
        // discord flag off: only the listed names/pids are removed
        let plain = exclude(&["Game"], &[], false);
        assert!(node_matches(&props("vesktop", "", "", None), &plain, 7));
        assert!(!node_matches(&props("game", "", "", None), &plain, 7));
    }

    #[test]
    fn own_pid_is_never_matched() {
        let me = props("instscreen", "instScreen", "", Some(7));
        for sel in [
            include(&["instscreen"], &[7]),
            exclude(&[], &[], false),
            exclude(&["nothing"], &[1], true),
        ] {
            assert!(!node_matches(&me, &sel, 7));
        }
    }

    #[test]
    fn multi_app_include_and_exclude() {
        let sel = include(&["a", "b"], &[]);
        assert!(node_matches(&props("a", "", "", None), &sel, 1));
        assert!(node_matches(&props("B", "", "", None), &sel, 1));
        assert!(!node_matches(&props("c", "", "", None), &sel, 1));
        let ex = exclude(&["a", "b"], &[], false);
        assert!(!node_matches(&props("a", "", "", None), &ex, 1));
        assert!(!node_matches(&props("b", "", "", None), &ex, 1));
        assert!(node_matches(&props("c", "", "", None), &ex, 1));
    }

    #[test]
    fn selector_from_modes() {
        assert_eq!(
            Selector::from_mode(&AudioMode::System),
            Some(exclude(&[], &[], false))
        );
        assert_eq!(Selector::from_mode(&AudioMode::Off), None);
        assert_eq!(
            Selector::from_mode(&AudioMode::App {
                pid: 0,
                name: "x".into()
            }),
            Some(include(&["x"], &[]))
        );
        assert_eq!(
            Selector::from_mode(&AudioMode::Apps(vec![(5, "a".into()), (6, "b".into())])),
            Some(include(&["a", "b"], &[5, 6]))
        );
        assert_eq!(
            Selector::from_mode(&AudioMode::ExcludeApps(vec![])),
            Some(exclude(&[], &[], false))
        );
        assert_eq!(
            Selector::from_mode(&AudioMode::SystemExcept {
                pid: 9,
                name: "Discord".into()
            }),
            Some(exclude(&["Discord"], &[9], true))
        );
        assert_eq!(
            Selector::from_mode(&AudioMode::SystemExcept {
                pid: 9,
                name: "instScreen".into()
            }),
            Some(exclude(&["instScreen"], &[9], false))
        );
    }

    #[test]
    fn app_list_is_distinct_sorted_and_skips_us() {
        let nodes = [
            props("/usr/bin/firefox", "Firefox", "", Some(1)),
            props("Firefox", "x", "", Some(2)),
            props("", "mpv", "", Some(3)),
            props("", "", "org.app.Id", Some(4)),
            props("instscreen", "instScreen", "", Some(7)),
            NodeProps::default(),
            props("Zed", "", "", None),
        ];
        assert_eq!(app_list(&nodes, 7), ["firefox", "mpv", "org.app.Id", "Zed"]);
    }

    #[test]
    fn pairs_ports_by_channel() {
        use Chan::*;
        assert_eq!(
            pair_ports(&[(10, Left), (11, Right)], &[(1, Left), (2, Right)]),
            [(10, 1), (11, 2)]
        );
        // swapped order of arrival
        assert_eq!(
            pair_ports(&[(11, Right), (10, Left)], &[(2, Right), (1, Left)]),
            [(10, 1), (11, 2)]
        );
        assert_eq!(
            pair_ports(&[(10, Mono)], &[(1, Left), (2, Right)]),
            [(10, 1), (10, 2)]
        );
        // a lone port of unknown channel is taken as mono
        assert_eq!(
            pair_ports(&[(10, Other)], &[(1, Left), (2, Right)]),
            [(10, 1), (10, 2)]
        );
        // our ports without channel names: L then R by id
        assert_eq!(
            pair_ports(&[(10, Left), (11, Right)], &[(5, Other), (4, Other)]),
            [(10, 4), (11, 5)]
        );
        // surround extras are ignored; missing right leaves it unlinked
        assert_eq!(
            pair_ports(
                &[(10, Left), (12, Other), (13, Other)],
                &[(1, Left), (2, Right)]
            ),
            [(10, 1)]
        );
        assert!(pair_ports(&[], &[(1, Left), (2, Right)]).is_empty());
        assert!(pair_ports(&[(10, Left)], &[]).is_empty());
        assert_eq!(parse_channel("FL"), Left);
        assert_eq!(parse_channel("FR"), Right);
        assert_eq!(parse_channel("MONO"), Mono);
        assert_eq!(parse_channel("FC"), Other);
    }

    proptest! {
        #[test]
        fn own_pid_never_matches_prop(
            bin in "[a-zA-Z.]{0,10}", app in "[a-zA-Z ]{0,10}", pid in 1u32..1000,
            names in proptest::collection::vec("[a-zA-Z.]{0,8}", 0..4),
            pids in proptest::collection::vec(0u32..1000, 0..4), discord: bool, inc: bool,
        ) {
            let p = props(&bin, &app, "", Some(pid));
            let sel = if inc {
                Selector::Include { names, pids }
            } else {
                Selector::Exclude { names, pids, discord }
            };
            prop_assert!(!node_matches(&p, &sel, pid));
        }

        #[test]
        fn include_and_exclude_are_complements(
            bin in "[a-zA-Z.]{0,10}", app in "[a-zA-Z ]{0,10}", pid in proptest::option::of(1u32..1000),
            names in proptest::collection::vec("[a-zA-Z.]{0,8}", 0..4),
            pids in proptest::collection::vec(0u32..1000, 0..4),
        ) {
            let p = props(&bin, &app, "", pid);
            let i = node_matches(&p, &Selector::Include { names: names.clone(), pids: pids.clone() }, 5000);
            let e = node_matches(&p, &Selector::Exclude { names, pids, discord: false }, 5000);
            prop_assert_eq!(i, !e);
        }

        #[test]
        fn discord_detection_ignores_case(s in "[a-zA-Z.]{0,6}", t in 0usize..7) {
            let name = format!("{s}{}", DISCORD_TOKENS[t]);
            prop_assert!(is_discord(&props(&name.to_uppercase(), "", "", None)));
            prop_assert!(is_discord(&props("", &name.to_lowercase(), "", None)));
        }

        #[test]
        fn pairs_are_unique_and_valid(
            outs in proptest::collection::vec((0u32..20, 0usize..4), 0..6),
            ins in proptest::collection::vec((20u32..40, 0usize..4), 0..4),
        ) {
            let ch = |i: usize| [Chan::Left, Chan::Right, Chan::Mono, Chan::Other][i];
            let outs: Vec<_> = outs.into_iter().map(|(p, c)| (p, ch(c))).collect();
            // port ids are unique in a registry
            let ins: Vec<_> = ins
                .into_iter()
                .map(|(p, c)| (p, ch(c)))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .collect();
            let pairs = pair_ports(&outs, &ins);
            prop_assert!(pairs.len() <= ins.len());
            for (o, i) in &pairs {
                prop_assert!(outs.iter().any(|p| p.0 == *o));
                prop_assert!(ins.iter().any(|p| p.0 == *i));
            }
            let mut seen = std::collections::HashSet::new();
            for (_, i) in &pairs {
                prop_assert!(seen.insert(*i), "input port linked twice");
            }
        }

        #[test]
        fn app_list_sorted_and_distinct(
            names in proptest::collection::vec("[a-zA-Z]{1,6}", 0..8),
        ) {
            let nodes: Vec<NodeProps> =
                names.iter().map(|n| props(n, "", "", Some(1))).collect();
            let out = app_list(&nodes, 99);
            let lower: Vec<String> = out.iter().map(|s| s.to_lowercase()).collect();
            let mut sorted = lower.clone();
            sorted.sort();
            sorted.dedup();
            prop_assert_eq!(lower, sorted);
        }
    }

    #[test]
    fn exclude_multiple_call_apps_and_linux_variants() {
        let mut names = crate::media::audio::default_call_apps();
        names.extend(["Zoom.exe".to_string(), "teams".to_string()]);
        let sel = Selector::Exclude {
            names,
            pids: vec![],
            discord: false,
        };
        for blocked in [
            props("DISCORD.EXE", "", "", None),
            props("DiscordPTB", "Discord PTB", "", None),
            props("C:\\Apps\\vesktop.exe", "", "", Some(3)),
            props("Equibop", "", "", None),
            props("legcord.EXE", "", "", None),
            props("zoom", "Zoom", "", None),
            props("TEAMS.EXE", "", "", None),
        ] {
            assert!(!node_matches(&blocked, &sel, 7), "{blocked:?}");
        }
        let game = props("game.exe", "Game", "", Some(99));
        assert!(node_matches(&game, &sel, 7));
    }

    #[test]
    fn exclusion_stops_at_the_launcher_that_discord_opened() {
        let procs: Vec<(u32, u32, String)> = [
            (20, 1, "Discord"),
            (21, 20, "call-worker"),
            (30, 20, "steam"),
            (40, 30, "game"),
        ]
        .map(|(p, pp, n)| (p, pp, n.to_string()))
        .to_vec();
        let captured = |sel: &Selector, bin: &str, pid: u32| {
            super::node_matches(&props(bin, "", "", Some(pid)), sel, 7, &procs)
        };
        let discord = exclude(&["discord"], &[], false);
        assert!(captured(&discord, "game", 40));
        assert!(captured(&discord, "steam", 30));
        assert!(!captured(&discord, "call-worker", 21));
        assert!(captured(&exclude(&[], &[20], true), "game", 40));
        assert!(!captured(&exclude(&["steam"], &[], false), "game", 40));
    }

    #[test]
    fn exclude_vesktop_does_not_block_stable_discord() {
        let vesktop_sel =
            Selector::from_mode(&AudioMode::ExcludeApps(vec!["vesktop".into()])).unwrap();
        assert!(
            matches!(vesktop_sel, Selector::Exclude { discord: false, .. }),
            "ExcludeApps keeps discord false and matches the named client only"
        );
        let vesktop = props("vesktop", "Vesktop", "", Some(3));
        let discord = props("Discord", "Discord", "com.discordapp.Discord", Some(4));
        let voice = props("electron", "WEBRTC VoiceEngine", "", Some(5));
        assert!(!node_matches(&vesktop, &vesktop_sel, 7));
        assert!(
            node_matches(&discord, &vesktop_sel, 7),
            "excluding Vesktop must not block stable Discord"
        );
        assert!(
            !node_matches(&voice, &vesktop_sel, 7),
            "WEBRTC VoiceEngine is blocked when a Discord client is excluded"
        );

        let discord_sel =
            Selector::from_mode(&AudioMode::ExcludeApps(vec!["Discord.exe".into()])).unwrap();
        assert!(!node_matches(&discord, &discord_sel, 7));
        assert!(
            node_matches(&vesktop, &discord_sel, 7),
            "excluding Discord must not block Vesktop's own stream"
        );
        assert!(!node_matches(&voice, &discord_sel, 7));

        let game_sel = Selector::from_mode(&AudioMode::ExcludeApps(vec!["game".into()])).unwrap();
        assert!(
            node_matches(&voice, &game_sel, 7),
            "WEBRTC VoiceEngine passes when no Discord client is listed"
        );
    }

    #[test]
    fn portal_app_id_last_segment_matches_flatpak_clients() {
        let vesktop = Selector::from_mode(&AudioMode::ExcludeApps(vec!["vesktop".into()])).unwrap();
        let flatpak = props("", "", "dev.vencord.Vesktop", Some(8));
        assert!(
            !node_matches(&flatpak, &vesktop, 7),
            "a portal-only Vesktop stream must match vesktop"
        );
        let discord = Selector::from_mode(&AudioMode::ExcludeApps(vec!["discord".into()])).unwrap();
        assert!(!node_matches(
            &props("", "", "com.discordapp.Discord", None),
            &discord,
            7
        ));
        assert!(
            node_matches(&flatpak, &discord, 7),
            "vesktop portal must not match discord"
        );
    }

    #[test]
    fn exclude_vesktop_does_not_block_voice_with_explicit_discord_identity() {
        let sel = Selector::from_mode(&AudioMode::ExcludeApps(vec!["vesktop".into()])).unwrap();
        for stable in [
            props("Discord", "WEBRTC VoiceEngine", "", Some(4)),
            props("", "WEBRTC VoiceEngine", "com.discordapp.Discord", Some(4)),
            props(
                "Discord",
                "WEBRTC VoiceEngine",
                "com.discordapp.Discord",
                Some(4),
            ),
        ] {
            assert!(
                node_matches(&stable, &sel, 7),
                "explicit stable Discord identity must not be blocked by excluding Vesktop: {stable:?}"
            );
        }
        for generic in [
            props("", "WEBRTC VoiceEngine", "", Some(5)),
            props("electron", "WEBRTC VoiceEngine", "", Some(5)),
            props("chromium", "WEBRTC VoiceEngine", "", Some(5)),
        ] {
            assert!(
                !node_matches(&generic, &sel, 7),
                "generic WEBRTC VoiceEngine stream must be blocked: {generic:?}"
            );
        }
    }

    #[test]
    fn exclude_discord_blocks_generic_voice_with_browser_client_binary() {
        let discord_sel =
            Selector::from_mode(&AudioMode::ExcludeApps(vec!["Discord".into()])).unwrap();
        for binary in [
            "chrome",
            "/usr/bin/google-chrome",
            "chromium",
            "firefox",
            "brave-browser",
            "msedge",
        ] {
            let mut voice = props("", "WEBRTC VoiceEngine", "", Some(5));
            let client = ClientProps {
                binary: binary.into(),
                app_name: "Browser".into(),
                portal_app_id: String::new(),
                pid: Some(5),
            };
            merge_client_props(&mut voice, Some(&client));
            assert!(
                !node_matches(&voice, &discord_sel, 7),
                "generic WEBRTC VoiceEngine inheriting {binary} from its Client must stay excluded: {voice:?}"
            );
        }

        let system_except = Selector::from_mode(&AudioMode::SystemExcept {
            pid: 5,
            name: "Discord".into(),
        })
        .unwrap();
        let mut voice = props("", "WEBRTC VoiceEngine", "", Some(5));
        let chrome = ClientProps {
            binary: "chrome".into(),
            app_name: "Chrome".into(),
            portal_app_id: String::new(),
            pid: Some(5),
        };
        merge_client_props(&mut voice, Some(&chrome));
        assert!(!node_matches(&voice, &system_except, 7));

        // Preserve explicit stable Discord identity when only Vesktop is excluded.
        let vesktop_sel =
            Selector::from_mode(&AudioMode::ExcludeApps(vec!["vesktop".into()])).unwrap();
        let mut stable = props("", "WEBRTC VoiceEngine", "", Some(4));
        merge_client_props(
            &mut stable,
            Some(&ClientProps {
                binary: "Discord".into(),
                app_name: "Discord".into(),
                portal_app_id: String::new(),
                pid: Some(4),
            }),
        );
        assert!(
            node_matches(&stable, &vesktop_sel, 7),
            "explicit Discord identity must not be blocked by excluding Vesktop"
        );
    }

    #[test]
    fn own_pid_never_matches_exclude_or_include_selector() {
        let me = props("instscreen.exe", "instScreen", "", Some(4242));
        for sel in [
            Selector::Exclude {
                names: vec![],
                pids: vec![],
                discord: false,
            },
            Selector::Exclude {
                names: vec!["instscreen".to_string()],
                pids: vec![4242],
                discord: true,
            },
            Selector::Include {
                names: vec!["instscreen".to_string()],
                pids: vec![4242],
            },
            Selector::Include {
                names: vec!["INSTSCREEN.EXE".to_string()],
                pids: vec![],
            },
        ] {
            assert!(
                !node_matches(&me, &sel, 4242),
                "own_pid never matches: {sel:?}"
            );
        }
    }

    fn known_node(id: u32, props: NodeProps, outputs: &[(u32, Chan)]) -> KnownNode {
        KnownNode {
            id,
            props,
            outputs: outputs.to_vec(),
        }
    }

    fn link_end(node: u32, out_port: u32, in_port: u32) -> LinkEnd {
        LinkEnd {
            node,
            out_port,
            in_port,
        }
    }

    #[test]
    fn own_pid_and_descendants_never_match_in_exclude_include_or_system() {
        let ps = vec![
            (100, 0, "instscreen".to_string()),
            (101, 100, "helper".to_string()),
            (102, 101, "child".to_string()),
            (200, 0, "game".to_string()),
            (201, 200, "game-helper".to_string()),
        ];
        let own = process_tree_pids(&ps, 100);
        assert_eq!(own, HashSet::from([100, 101, 102]));
        assert!(!own.contains(&200) && !own.contains(&201));

        let system = Selector::from_mode(&AudioMode::System).unwrap();
        let exclude_apps =
            Selector::from_mode(&AudioMode::ExcludeApps(vec!["discord".into()])).unwrap();
        let system_except = Selector::from_mode(&AudioMode::SystemExcept {
            pid: 100,
            name: "instscreen".into(),
        })
        .unwrap();
        let own_include = Selector::from_mode(&AudioMode::App {
            pid: 101,
            name: "helper".into(),
        })
        .unwrap();
        let all_own = include(&["instscreen", "helper", "child"], &[100, 101, 102]);
        let exclude_game = exclude(&["game"], &[200], false);

        for sel in [
            &system,
            &exclude_apps,
            &system_except,
            &own_include,
            &all_own,
            &exclude_game,
        ] {
            for pid in [100, 101, 102] {
                let node = props("instscreen", "instScreen", "", Some(pid));
                assert!(
                    !node_matches(&node, sel, &own),
                    "own tree pid {pid} must never match {sel:?}"
                );
            }
        }
        for pid in [200, 201] {
            let other = props("game", "Game", "", Some(pid));
            assert!(
                node_matches(&other, &system, &own),
                "other app pid {pid} must stay capturable in System"
            );
        }
    }

    #[test]
    fn exclude_apps_empty_and_multiple_variants() {
        let empty = Selector::from_mode(&AudioMode::ExcludeApps(Vec::new())).unwrap();
        assert!(matches!(empty, Selector::Exclude { .. }));
        for p in [
            props("Discord", "Discord", "", Some(1)),
            props("zoom", "Zoom", "", Some(2)),
            props("game", "Game", "", Some(3)),
        ] {
            assert!(node_matches(&p, &empty, 99), "{p:?}");
        }
        assert!(!node_matches(
            &props("instscreen", "instScreen", "", Some(99)),
            &empty,
            99
        ));

        let multi = Selector::from_mode(&AudioMode::ExcludeApps(vec![
            "DISCORD.EXE".into(),
            "DiscordPTB".into(),
            "vesktop".into(),
            "ZooM".into(),
            "TEAMS".into(),
        ]))
        .unwrap();
        for blocked in [
            props("Discord", "Discord", "", Some(10)),
            props("", "", "com.discordapp.Discord", Some(11)),
            props("DiscordPTB", "Discord PTB", "", Some(12)),
            props("", "", "dev.vencord.Vesktop", Some(13)),
            props("vesktop", "Vesktop", "", Some(14)),
            props("", "ZooM", "", Some(15)),
            props("", "", "us.zoom.Zoom", Some(16)),
            props("TEAMS.EXE", "Microsoft Teams", "", Some(17)),
            props("", "", "com.microsoft.Teams", Some(18)),
            props("", "WEBRTC VoiceEngine", "", Some(19)),
        ] {
            assert!(!node_matches(&blocked, &multi, 99), "{blocked:?}");
        }
        for allowed in [
            props("game.exe", "Game", "", Some(20)),
            props("firefox", "Firefox", "org.mozilla.firefox", Some(21)),
            props("spotify", "Spotify", "com.spotify.Client", Some(22)),
        ] {
            assert!(node_matches(&allowed, &multi, 99), "{allowed:?}");
        }
    }

    #[test]
    fn reconcile_switches_from_exclude_to_include() {
        let inputs = [(1, Chan::Left), (2, Chan::Right)];
        let nodes = vec![
            known_node(
                10,
                props("Discord", "Discord", "", Some(10)),
                &[(100, Chan::Left), (101, Chan::Right)],
            ),
            known_node(
                20,
                props("game", "Game", "", Some(20)),
                &[(200, Chan::Left), (201, Chan::Right)],
            ),
            known_node(
                30,
                props("instscreen", "instScreen", "", Some(101)),
                &[(300, Chan::Left), (301, Chan::Right)],
            ),
        ];
        let own = HashSet::from([100, 101]);
        let exclude_sel =
            Selector::from_mode(&AudioMode::ExcludeApps(vec!["discord".into()])).unwrap();
        let first = reconcile_links(Some(&exclude_sel), &own, &nodes, &inputs, &[]);
        let game_links = vec![link_end(20, 200, 1), link_end(20, 201, 2)];
        assert_eq!(first.connect, game_links);
        assert!(first.disconnect.is_empty());

        let include_sel = Selector::from_mode(&AudioMode::Apps(vec![
            (10, "Discord".into()),
            (101, "instscreen".into()),
        ]))
        .unwrap();
        let second = reconcile_links(Some(&include_sel), &own, &nodes, &inputs, &first.connect);
        assert_eq!(second.disconnect, game_links);
        assert_eq!(
            second.connect,
            vec![link_end(10, 100, 1), link_end(10, 101, 2)]
        );
    }

    #[test]
    fn reconcile_adds_and_removes_excluded_app_without_recreating_others() {
        let inputs = [(1, Chan::Left), (2, Chan::Right)];
        let nodes = vec![
            known_node(
                10,
                props("Discord", "Discord", "", Some(10)),
                &[(100, Chan::Left), (101, Chan::Right)],
            ),
            known_node(
                20,
                props("game", "Game", "", Some(20)),
                &[(200, Chan::Left), (201, Chan::Right)],
            ),
            known_node(
                30,
                props("music", "Music", "", Some(30)),
                &[(300, Chan::Left), (301, Chan::Right)],
            ),
        ];
        let own = HashSet::from([100]);
        let sel_discord =
            Selector::from_mode(&AudioMode::ExcludeApps(vec!["discord".into()])).unwrap();
        let sel_discord_game = Selector::from_mode(&AudioMode::ExcludeApps(vec![
            "discord".into(),
            "game".into(),
        ]))
        .unwrap();

        let initial = reconcile_links(Some(&sel_discord), &own, &nodes, &inputs, &[]);
        let game_links = vec![link_end(20, 200, 1), link_end(20, 201, 2)];
        let music_links = vec![link_end(30, 300, 1), link_end(30, 301, 2)];
        assert_eq!(
            initial.connect,
            [game_links.clone(), music_links.clone()].concat()
        );

        let excluding = reconcile_links(
            Some(&sel_discord_game),
            &own,
            &nodes,
            &inputs,
            &initial.connect,
        );
        assert_eq!(excluding.disconnect, game_links);
        assert!(excluding.connect.is_empty(), "music stays linked");

        let reenabled = reconcile_links(Some(&sel_discord), &own, &nodes, &inputs, &music_links);
        assert_eq!(reenabled.connect, game_links);
        assert!(reenabled.disconnect.is_empty(), "music stays linked");
    }

    #[test]
    fn reconcile_new_node_arrives_during_streaming_keeps_active_links() {
        let inputs = [(1, Chan::Left), (2, Chan::Right)];
        let game = known_node(
            20,
            props("game", "Game", "", Some(20)),
            &[(200, Chan::Left), (201, Chan::Right)],
        );
        let music = known_node(
            30,
            props("music", "Music", "", Some(30)),
            &[(300, Chan::Left), (301, Chan::Right)],
        );
        let own_child = known_node(
            40,
            props("instscreen", "instScreen", "", Some(101)),
            &[(400, Chan::Left), (401, Chan::Right)],
        );
        let own = HashSet::from([100, 101]);
        let system = Selector::from_mode(&AudioMode::System).unwrap();
        let game_links = vec![link_end(20, 200, 1), link_end(20, 201, 2)];
        let nodes = vec![game, music, own_child];
        let plan = reconcile_links(Some(&system), &own, &nodes, &inputs, &game_links);
        assert!(plan.disconnect.is_empty());
        assert_eq!(
            plan.connect,
            vec![link_end(30, 300, 1), link_end(30, 301, 2)]
        );
        assert!(
            plan.connect.iter().all(|l| l.node != 40),
            "a new own descendant node must never be linked"
        );
    }

    #[test]
    fn reconcile_remaining_mono_output_pairs_both_inputs_after_port_removed() {
        let inputs = [(1, Chan::Left), (2, Chan::Right)];
        let nodes = vec![known_node(
            20,
            props("game", "Game", "", Some(20)),
            &[(10, Chan::Left)],
        )];
        let own = HashSet::from([100]);
        let system = Selector::from_mode(&AudioMode::System).unwrap();
        let active = [link_end(20, 10, 1), link_end(20, 11, 2)];
        let plan = reconcile_links(Some(&system), &own, &nodes, &inputs, &active);
        assert_eq!(plan.disconnect, vec![link_end(20, 11, 2)]);
        assert_eq!(plan.connect, vec![link_end(20, 10, 2)]);
    }

    #[test]
    fn reconcile_off_disconnects_every_active_link() {
        let inputs = [(1, Chan::Left), (2, Chan::Right)];
        let nodes = vec![known_node(
            20,
            props("game", "Game", "", Some(20)),
            &[(200, Chan::Left), (201, Chan::Right)],
        )];
        let own = HashSet::from([100]);
        let active = vec![link_end(20, 201, 2), link_end(20, 200, 1)];
        let plan = reconcile_links(None, &own, &nodes, &inputs, &active);
        assert!(plan.connect.is_empty());
        assert_eq!(
            plan.disconnect,
            vec![link_end(20, 200, 1), link_end(20, 201, 2)]
        );
    }

    #[test]
    fn active_sessions_have_zero_peak_without_measurement_no_duplicates_and_skip_own_tree() {
        let nodes = [
            props("Firefox", "Firefox", "", Some(1)),
            props("firefox", "Firefox", "", Some(2)),
            props("game", "Game", "", Some(3)),
            props("instscreen", "instScreen", "", Some(101)),
        ];
        let own = HashSet::from([100, 101]);
        let sessions = session_list(nodes.iter().map(|p| (p, 0.0)), &own);
        assert_eq!(
            sessions,
            vec![("Firefox".to_string(), 0.0), ("game".to_string(), 0.0)]
        );
        assert!(sessions.iter().all(|(_, peak)| *peak == 0.0));
    }

    #[test]
    fn active_sessions_aggregate_highest_real_peak_per_app() {
        let nodes = [
            (props("Firefox", "Firefox", "", Some(1)), 0.25),
            (props("firefox", "Firefox", "", Some(2)), 0.8),
            (props("firefox", "Firefox", "", Some(3)), 0.55),
            (props("Spotify", "Spotify", "", Some(4)), 0.42),
            (props("instscreen", "instScreen", "", Some(101)), 0.99),
            (props("game", "Game", "", Some(5)), f32::NAN),
        ];
        let own = HashSet::from([100, 101]);
        let sessions = session_list(nodes.iter().map(|(p, peak)| (p, *peak)), &own);
        assert_eq!(
            sessions,
            vec![
                ("Firefox".to_string(), 0.8),
                ("game".to_string(), 0.0),
                ("Spotify".to_string(), 0.42),
            ]
        );
        assert!(
            session_list([(&props("loud", "Loud", "", Some(6)), 9.5)], &own)[0].1 == 1.0,
            "peaks clamp to the normalized 0..=1 range"
        );
    }

    #[test]
    fn own_instscreen_identity_is_excluded_without_pid() {
        let mut playback = props("", "instScreen", "", None);
        playback.node_name = "instscreen-playback-7".into();
        for p in [
            playback,
            props("instscreen", "", "", None),
            props("/usr/bin/instscreen.exe", "", "", Some(5)),
            props("", "instScreen", "", Some(5)),
        ] {
            for sel in [
                Selector::from_mode(&AudioMode::System).unwrap(),
                include(&["instscreen", "instScreen", "instscreen-playback-7"], &[5]),
                exclude(&[], &[], false),
            ] {
                assert!(
                    !super::node_matches(&p, &sel, 999, &[]),
                    "own node identity must never be captured: {p:?} {sel:?}"
                );
            }
        }
        let other = props("firefox", "Firefox", "", Some(5));
        assert!(super::node_matches(
            &other,
            &exclude(&[], &[], false),
            999,
            &[]
        ));
    }

    #[test]
    fn client_props_fill_missing_node_identity() {
        let mut node = props("", "", "", None);
        node.client_id = Some(42);
        let client = ClientProps {
            binary: "firefox".into(),
            app_name: "Firefox".into(),
            portal_app_id: "org.mozilla.firefox".into(),
            pid: Some(1234),
        };
        merge_client_props(&mut node, Some(&client));
        assert_eq!(node.binary, "firefox");
        assert_eq!(node.app_name, "Firefox");
        assert_eq!(node.portal_app_id, "org.mozilla.firefox");
        assert_eq!(node.pid, Some(1234));
        assert_eq!(node.client_id, Some(42));
        assert!(node_matches(
            &node,
            &Selector::from_mode(&AudioMode::Apps(vec![(1234, "Firefox".into())])).unwrap(),
            999
        ));

        let mut direct = props("custom", "Custom", "", Some(77));
        merge_client_props(&mut direct, Some(&client));
        assert_eq!(direct.binary, "custom");
        assert_eq!(direct.app_name, "Custom");
        assert_eq!(direct.pid, Some(77));
    }

    #[test]
    fn process_tree_matches_child_worker_for_include_and_exclude() {
        let procs = vec![
            (100, 0, "instscreen".to_string()),
            (200, 0, "DiscordPTB".to_string()),
            (201, 200, "call-worker".to_string()),
            (300, 0, "Game".to_string()),
            (301, 300, "GameChild".to_string()),
        ];
        let discord_child = props("", "", "", Some(201));
        let exclude_discord =
            Selector::from_mode(&AudioMode::ExcludeApps(vec!["DiscordPTB".into()])).unwrap();
        assert!(
            !super::node_matches(&discord_child, &exclude_discord, 999, &procs),
            "child of excluded DiscordPTB must be excluded"
        );
        let include_discord =
            Selector::from_mode(&AudioMode::Apps(vec![(200, "DiscordPTB".into())])).unwrap();
        assert!(
            super::node_matches(&discord_child, &include_discord, 999, &procs),
            "child of selected DiscordPTB must be included"
        );
        let include_other =
            Selector::from_mode(&AudioMode::Apps(vec![(300, "Game".into())])).unwrap();
        assert!(!super::node_matches(
            &discord_child,
            &include_other,
            999,
            &procs
        ));
        let game_child = props("", "", "", Some(301));
        assert!(super::node_matches(
            &game_child,
            &include_other,
            999,
            &procs
        ));
        assert!(!super::node_matches(
            &props("DiscordPTB", "DiscordPTB", "", Some(200)),
            &exclude_discord,
            999,
            &procs
        ));
        // Own tree still wins even if explicitly included by ancestor pid/name.
        let mut own_child = props("", "", "", Some(101));
        own_child.pid = Some(101);
        let own = process_tree_pids(&procs, 100);
        assert!(!super::node_matches(
            &own_child,
            &include(&["instscreen"], &[100]),
            &own,
            &procs
        ));
    }

    #[test]
    fn keepalive_and_rtp_stay_continuous_across_selector_changes() {
        let t0 = Instant::now();
        let next = t0 + FRAME_MS;
        let mut rtp = 0u64;
        assert_eq!(advance_rtp(&mut rtp, 960), 0);
        assert_eq!(rtp, 960);

        // Reconfiguring to Off stops captured frames; keepalive still emits silence on time.
        let (due, next2) = keepalive_step(t0 + FRAME_MS, next);
        assert_eq!(due, 1);
        assert_eq!(next2, t0 + 2 * FRAME_MS);
        let mut timestamps = vec![advance_rtp(&mut rtp, 960)];

        // A long stall never bursts more than 4 frames and reanchors the cadence.
        let later = t0 + Duration::from_millis(200);
        let (due, next3) = keepalive_step(later, next2);
        assert!((1..=4).contains(&due), "due={due}");
        for _ in 0..due {
            timestamps.push(advance_rtp(&mut rtp, 960));
        }
        assert_eq!(timestamps.first().copied(), Some(960));
        for pair in timestamps.windows(2) {
            assert_eq!(pair[1] - pair[0], 960, "RTP must not jump or reset");
        }
        assert_eq!(rtp, (2 + due as u64) * 960);

        // Before the next deadline no silence is due and the RTP clock does not move.
        let (before, next4) = keepalive_step(next3 - Duration::from_millis(1), next3);
        assert_eq!(before, 0);
        assert_eq!(next4, next3);
        assert_eq!(rtp, (2 + due as u64) * 960);

        // A new selector's audio frame continues the same timeline (no Opus/RTP reset).
        assert_eq!(advance_rtp(&mut rtp, 960), (2 + due as u64) * 960);
        assert_eq!(rtp, (3 + due as u64) * 960);
    }
}
