//! Audio: WASAPI loopback (whole system, system minus one app, or one app only) -> Opus -> hub (D2).
//! "Sistema sem o Discord" avoids sending your own Discord voice chat back to your friends.

pub(crate) use crate::media::audio::*;

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, implement};

use crate::rtc::Hub;

/// RAII wrapper for a Win32 event HANDLE: never leaked on early error and never closed while
/// an async COM callback still holds an `Arc<Event>`.
pub(crate) struct Event(pub(crate) HANDLE);
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// RAII COM initializer for worker threads.
pub(crate) struct ComGuard(bool);
impl ComGuard {
    pub(crate) fn init() -> Self {
        let ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        Self(ok)
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

const FRAME: usize = 960; // 20 ms
const FRAME_MS: Duration = Duration::from_millis(20);
const SESSION_TTL_MS: u64 = 1500;
const SESSION_REFRESH_MS: u64 = 400;

/// IAudioMeterInformation is not enabled by the windows crate features this repo pulls; the same
/// COM interface is declared here by IID with just the method we need (vtable slot after IUnknown).
#[windows::core::interface("C02216F6-8C67-4B5B-9D00-D008E73E0064")]
unsafe trait IAudioMeterInformation: windows::core::IUnknown {
    unsafe fn get_peak_value(&self, pfpeak: *mut f32) -> windows::core::Result<()>;
}

// Pure planning helpers (tests below).
#[derive(Debug, PartialEq, Eq)]
enum ModePlan {
    Off,
    ExcludeTree(u32),
    IncludeTrees(Vec<u32>),
    DynamicExclude {
        names: Vec<String>,
        extra_roots: Vec<u32>,
    },
}

fn plan_mode(mode: &AudioMode, own_pid: u32) -> ModePlan {
    match mode {
        AudioMode::Off => ModePlan::Off,
        AudioMode::System => ModePlan::ExcludeTree(own_pid),
        AudioMode::ExcludeApps(names) if names.is_empty() => ModePlan::ExcludeTree(own_pid),
        AudioMode::ExcludeApps(names) => ModePlan::DynamicExclude {
            names: names.clone(),
            extra_roots: vec![],
        },
        AudioMode::SystemExcept { pid, .. } if *pid == own_pid => ModePlan::ExcludeTree(own_pid),
        AudioMode::SystemExcept { pid, .. } => ModePlan::DynamicExclude {
            names: vec![],
            extra_roots: vec![*pid],
        },
        AudioMode::App { pid, .. } => ModePlan::IncludeTrees(vec![*pid]),
        AudioMode::Apps(apps) => ModePlan::IncludeTrees(apps.iter().map(|(pid, _)| *pid).collect()),
    }
}

/// Processes reachable from `root` by recorded parent-pid links (including adopted fake children:
/// Windows' process loopback walks this same recorded tree).
fn raw_subtree(ps: &[(u32, u32, String)], root: u32) -> HashSet<u32> {
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        if !seen.insert(p) {
            continue;
        }
        for (c, parent, _) in ps {
            if *parent == p && *c != p && !seen.contains(c) {
                stack.push(*c);
            }
        }
    }
    seen
}

/// `root` and its real descendants, ignoring children born before their recorded parent.
fn real_subtree<F: Fn(u32) -> Option<u64>>(
    ps: &[(u32, u32, String)],
    birth: &F,
    root: u32,
) -> HashSet<u32> {
    let mut seen = HashSet::from([root]);
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        let parent_born = birth(p);
        for (c, _, _) in ps.iter().filter(|(c, parent, _)| *parent == p && *c != p) {
            let adopted = matches!((parent_born, birth(*c)), (Some(pb), Some(cb)) if cb < pb);
            if !adopted && seen.insert(*c) {
                stack.push(*c);
            }
        }
    }
    seen
}

fn raw_depth(ps: &[(u32, u32, String)], pid: u32) -> usize {
    let mut depth = 0;
    let mut cur = pid;
    let mut seen = HashSet::from([pid]);
    while let Some((_, parent, _)) = ps.iter().find(|(p, _, _)| *p == cur) {
        if *parent == cur || *parent == 0 || !seen.insert(*parent) {
            break;
        }
        if !ps.iter().any(|(p, _, _)| p == parent) {
            break;
        }
        depth += 1;
        cur = *parent;
    }
    depth
}

/// Active session trees allowed in the multi-exclude mode, as INCLUDE target pids.
/// Own pid/tree and excluded app trees (including an excluded adopted process in a target's
/// recorded tree) are never captured; nested allowed sessions fold into their top allowed root.
fn plan_include_targets<F: Fn(u32) -> Option<u64>>(
    ps: &[(u32, u32, String)],
    birth: &F,
    own_pid: u32,
    excluded_names: &[String],
    extra_excluded_roots: &[u32],
    session_pids: &[u32],
) -> Vec<u32> {
    let mut allowed = resolve_included_pids(ps, birth, own_pid, true, excluded_names, session_pids);
    if !extra_excluded_roots.is_empty() {
        let mut excluded = HashSet::new();
        for &root in extra_excluded_roots {
            excluded.extend(real_subtree(ps, birth, root));
        }
        allowed.retain(|pid| !excluded.contains(pid));
    }
    let mut safe: Vec<u32> = allowed
        .into_iter()
        .filter(|&pid| {
            let raw = raw_subtree(ps, pid);
            !raw.iter().any(|&p| {
                p == own_pid
                    || extra_excluded_roots.contains(&p)
                    || ps.iter().any(|(q, _, name)| {
                        *q == p && excluded_names.iter().any(|n| exe_matches(name, n))
                    })
            })
        })
        .collect();
    safe.sort_by_key(|&pid| (raw_depth(ps, pid), pid));
    safe.dedup();
    let mut chosen: Vec<u32> = Vec::new();
    for pid in safe {
        if chosen.iter().any(|&c| raw_subtree(ps, c).contains(&pid)) {
            continue;
        }
        let raw = raw_subtree(ps, pid);
        chosen.retain(|c| !raw.contains(c));
        chosen.push(pid);
    }
    chosen.sort_unstable();
    chosen
}

/// Requested include-app pids minus our own pid/tree and any ancestor whose recorded tree would
/// drag our own process in. Duplicates are dropped.
fn app_pids_excluding_own<F: Fn(u32) -> Option<u64>>(
    ps: &[(u32, u32, String)],
    birth: &F,
    own_pid: u32,
    requested: &[u32],
) -> Vec<u32> {
    let own_tree = real_subtree(ps, birth, own_pid);
    let mut seen = HashSet::new();
    requested
        .iter()
        .copied()
        .filter(|&pid| {
            if !seen.insert(pid) {
                return false;
            }
            if pid == own_pid || own_tree.contains(&pid) {
                return false;
            }
            !raw_subtree(ps, pid).contains(&own_pid)
        })
        .collect()
}

fn update_tracked_targets(
    tracked: &mut BTreeMap<u32, u64>,
    observed: &[u32],
    alive: &HashSet<u32>,
    now_ms: u64,
    ttl_ms: u64,
) -> Vec<u32> {
    for &pid in observed {
        tracked.insert(pid, now_ms);
    }
    let mut removed = Vec::new();
    tracked.retain(|pid, last_seen| {
        let keep = alive.contains(pid) && now_ms.saturating_sub(*last_seen) <= ttl_ms;
        if !keep {
            removed.push(*pid);
        }
        keep
    });
    removed.sort_unstable();
    removed
}

fn reconcile_clients(open: &[u32], desired: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let mut to_open: Vec<u32> = desired
        .iter()
        .copied()
        .filter(|pid| !open.contains(pid))
        .collect();
    let mut to_close: Vec<u32> = open
        .iter()
        .copied()
        .filter(|pid| !desired.contains(pid))
        .collect();
    to_open.sort_unstable();
    to_close.sort_unstable();
    (to_open, to_close)
}

fn is_legacy_loopback_error(code: i32) -> bool {
    matches!(
        code as u32,
        0x80004001 // E_NOTIMPL
            | 0x80004002 // E_NOINTERFACE
            | 0x80040154 // REGDB_E_CLASSNOTREG
            | 0x80040111 // CLASS_E_CLASSNOTAVAILABLE
            | 0x80070001 // ERROR_INVALID_FUNCTION
            | 0x80070032 // ERROR_NOT_SUPPORTED
            | 0x80070078 // ERROR_CALL_NOT_IMPLEMENTED
            | 0x8007007F // ERROR_PROC_NOT_FOUND
            | 0x80070490 // ERROR_NOT_FOUND
    )
}

fn aggregate_audio_sessions(samples: &[(String, f32)]) -> Vec<(String, f32)> {
    let mut by_exe: BTreeMap<String, (String, f32)> = BTreeMap::new();
    for (name, peak) in samples {
        let key = normalize_exe_name(name);
        if key.is_empty() {
            continue;
        }
        let peak = if peak.is_finite() { peak.max(0.0) } else { 0.0 };
        by_exe
            .entry(key)
            .and_modify(|(_, p)| {
                if peak > *p {
                    *p = peak;
                }
            })
            .or_insert_with(|| (name.clone(), peak));
    }
    by_exe.into_values().collect()
}

pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    mode_tx: Sender<ModeRequest>,
    legacy: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct ModeRequest {
    mode: AudioMode,
    reply: SyncSender<Result<()>>,
}

fn validate_mode(mode: &AudioMode) -> Result<()> {
    if matches!(mode, AudioMode::Apps(apps) if apps.is_empty()) {
        bail!("nenhum app selecionado para o áudio");
    }
    Ok(())
}

impl AudioCapture {
    pub fn start(mode: AudioMode, hub: Arc<Hub>) -> Result<Option<Self>> {
        if mode == AudioMode::Off {
            return Ok(None);
        }
        validate_mode(&mode)?;
        let stop = Arc::new(AtomicBool::new(false));
        let legacy = Arc::new(AtomicBool::new(false));
        let (mode_tx, mode_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        let s2 = stop.clone();
        let legacy2 = legacy.clone();
        let thread = std::thread::Builder::new()
            .name("instscreen-audio".into())
            .spawn(move || {
                audio_thread(mode, mode_rx, hub, s2, legacy2, ready_tx);
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("thread de áudio morreu"))??;
        Ok(Some(Self {
            stop,
            mode_tx,
            legacy,
            thread: Some(thread),
        }))
    }

    #[allow(dead_code)]
    pub fn reconfigure(&self, mode: AudioMode) -> Result<()> {
        validate_mode(&mode)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.mode_tx
            .send(ModeRequest {
                mode,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("thread de áudio encerrada"))?;
        reply_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| anyhow!("thread de áudio não respondeu"))?
    }

    #[allow(dead_code)]
    pub fn is_legacy_fallback(&self) -> bool {
        self.legacy.load(Relaxed)
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Debug)]
struct LegacyLoopback(i32);

impl std::fmt::Display for LegacyLoopback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "loopback por processo não suportado neste Windows (HRESULT 0x{:08X})",
            self.0 as u32
        )
    }
}

impl std::error::Error for LegacyLoopback {}

fn legacy_error(code: i32) -> anyhow::Error {
    anyhow::Error::new(LegacyLoopback(code))
}

fn is_legacy_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<LegacyLoopback>().is_some()
}

fn is_device_invalidated(err: &anyhow::Error) -> bool {
    err.downcast_ref::<windows::core::Error>()
        .is_some_and(|we| we.code() == AUDCLNT_E_DEVICE_INVALIDATED)
}

struct Client {
    audio: IAudioClient,
    capture: IAudioCaptureClient,
    event: Event,
}

impl Client {
    fn start(audio: IAudioClient, event: Event) -> Result<Self> {
        let capture: IAudioCaptureClient = unsafe { audio.GetService()? };
        unsafe { audio.Start()? };
        Ok(Self {
            audio,
            capture,
            event,
        })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio.Stop();
        }
    }
}

enum CaptureState {
    Off,
    Legacy,
    Static {
        clients: Vec<Client>,
        queues: Vec<Vec<f32>>,
    },
    Dynamic(DynamicCapture),
}

struct DynamicCapture {
    manager: IAudioSessionManager2,
    notification: IAudioSessionNotification,
    notify_event: Arc<Event>,
    excluded_names: Vec<String>,
    extra_excluded_roots: Vec<u32>,
    tracked: BTreeMap<u32, u64>,
    clients: Vec<(u32, Client)>,
    queues: Vec<Vec<f32>>,
    last_refresh_ms: u64,
}

impl Drop for DynamicCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .manager
                .UnregisterSessionNotification(&self.notification);
        }
    }
}

impl DynamicCapture {
    fn new(excluded_names: Vec<String>, extra_excluded_roots: Vec<u32>) -> Result<Self> {
        let manager = session_manager()?;
        let notify_event = Arc::new(Event(unsafe { CreateEventW(None, false, false, None)? }));
        let notification: IAudioSessionNotification =
            SessionNotification(notify_event.clone()).into();
        unsafe {
            manager.RegisterSessionNotification(&notification)?;
        }
        let mut dynamic = Self {
            manager,
            notification,
            notify_event,
            excluded_names,
            extra_excluded_roots,
            tracked: BTreeMap::new(),
            clients: Vec::new(),
            queues: Vec::new(),
            last_refresh_ms: 0,
        };
        dynamic.refresh(0)?;
        Ok(dynamic)
    }

    fn refresh(&mut self, now_ms: u64) -> Result<()> {
        self.last_refresh_ms = now_ms;
        let ps = processes();
        let alive: HashSet<u32> = ps.iter().map(|(pid, _, _)| *pid).collect();
        let mut observed: Vec<u32> = enumerate_active_sessions(&self.manager)?
            .into_iter()
            .map(|(pid, _)| pid)
            .collect();
        observed.sort_unstable();
        observed.dedup();
        let cache = std::cell::RefCell::new(HashMap::new());
        let birth_cached = |pid| *cache.borrow_mut().entry(pid).or_insert_with(|| birth(pid));
        let desired = plan_include_targets(
            &ps,
            &birth_cached,
            std::process::id(),
            &self.excluded_names,
            &self.extra_excluded_roots,
            &observed,
        );
        let _ = update_tracked_targets(&mut self.tracked, &desired, &alive, now_ms, SESSION_TTL_MS);
        let desired_now: Vec<u32> = self.tracked.keys().copied().collect();
        let open: Vec<u32> = self.clients.iter().map(|(pid, _)| *pid).collect();
        let (to_open, to_close) = reconcile_clients(&open, &desired_now);
        if !to_close.is_empty() {
            let close: HashSet<u32> = to_close.into_iter().collect();
            let old_clients = std::mem::take(&mut self.clients);
            let old_queues = std::mem::take(&mut self.queues);
            for ((pid, client), queue) in old_clients.into_iter().zip(old_queues) {
                if !close.contains(&pid) {
                    self.clients.push((pid, client));
                    self.queues.push(queue);
                }
            }
        }
        for pid in to_open {
            match open_tree_client(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE) {
                Ok((audio, event)) => match Client::start(audio, event) {
                    Ok(client) => {
                        self.clients.push((pid, client));
                        self.queues.push(Vec::new());
                    }
                    Err(e) if is_legacy_error(&e) => return Err(e),
                    Err(e) if is_device_invalidated(&e) => return Err(e),
                    Err(e) => {
                        eprintln!("[audio] sessão {pid} não capturada: {e:#}");
                        self.tracked.remove(&pid);
                    }
                },
                Err(e) if is_legacy_error(&e) => return Err(e),
                Err(e) if is_device_invalidated(&e) => return Err(e),
                Err(e) => {
                    eprintln!("[audio] sessão {pid} não capturada: {e:#}");
                    self.tracked.remove(&pid);
                }
            }
        }
        Ok(())
    }
}

struct AudioEngine {
    hub: Arc<Hub>,
    stop: Arc<AtomicBool>,
    legacy: Arc<AtomicBool>,
    enc: rusty_opus::OpusEncoder,
    rtp: u64,
    frame: Vec<f32>,
    packet: Vec<u8>,
    mode: AudioMode,
    state: CaptureState,
    next_silence: Instant,
    start: Instant,
    cmd_rx: Receiver<ModeRequest>,
}

fn audio_thread(
    initial_mode: AudioMode,
    cmd_rx: Receiver<ModeRequest>,
    hub: Arc<Hub>,
    stop: Arc<AtomicBool>,
    legacy: Arc<AtomicBool>,
    ready_tx: SyncSender<Result<()>>,
) {
    crate::prio::below_normal("Audio");
    let _com = ComGuard::init();
    let mut enc = match rusty_opus::OpusEncoder::new(RATE as i32, 2, rusty_opus::Application::Audio)
    {
        Ok(enc) => enc,
        Err(e) => {
            let _ = ready_tx.send(Err(anyhow!("opus: {e:?}")));
            return;
        }
    };
    enc.bitrate_bps = 128_000;
    let mut engine = AudioEngine {
        hub,
        stop,
        legacy,
        enc,
        rtp: 0,
        frame: vec![0f32; FRAME * 2],
        packet: vec![0u8; 4000],
        mode: AudioMode::Off,
        state: CaptureState::Off,
        next_silence: Instant::now() + FRAME_MS,
        start: Instant::now(),
        cmd_rx,
    };
    match engine.apply_mode(initial_mode) {
        Ok(()) => {
            let _ = ready_tx.send(Ok(()));
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    }
    if let Err(e) = engine.run() {
        eprintln!("[audio] parou: {e:#}");
    }
}

impl AudioEngine {
    fn apply_mode(&mut self, mode: AudioMode) -> Result<()> {
        validate_mode(&mode)?;
        if self.legacy.load(Relaxed) {
            self.mode = mode;
            self.state = CaptureState::Legacy;
            return Ok(());
        }
        match build_state(&mode) {
            Ok(state) => {
                self.state = state;
                self.mode = mode;
                Ok(())
            }
            Err(e) if is_legacy_error(&e) => {
                self.legacy.store(true, Relaxed);
                self.state = CaptureState::Legacy;
                self.mode = mode;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn rebuild_current(&mut self) -> Result<()> {
        let mode = self.mode.clone();
        self.state = CaptureState::Off;
        match build_state(&mode) {
            Ok(state) => {
                self.state = state;
                Ok(())
            }
            Err(e) if is_legacy_error(&e) => {
                self.legacy.store(true, Relaxed);
                self.state = CaptureState::Legacy;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn run(&mut self) -> Result<()> {
        self.next_silence = Instant::now() + FRAME_MS;
        while !self.stop.load(Relaxed) {
            while let Ok(req) = self.cmd_rx.try_recv() {
                let result = self.apply_mode(req.mode);
                let _ = req.reply.send(result);
            }
            if matches!(self.state, CaptureState::Legacy) {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let mut refresh_err = None;
            if let CaptureState::Dynamic(dynamic) = &mut self.state {
                let now_ms = self.start.elapsed().as_millis() as u64;
                let notified =
                    unsafe { WaitForSingleObject(dynamic.notify_event.0, 0) == WAIT_OBJECT_0 };
                if (notified
                    || now_ms.saturating_sub(dynamic.last_refresh_ms) >= SESSION_REFRESH_MS)
                    && let Err(e) = dynamic.refresh(now_ms)
                {
                    refresh_err = Some(e);
                }
            }
            if let Some(e) = refresh_err {
                if is_legacy_error(&e) {
                    self.legacy.store(true, Relaxed);
                    self.state = CaptureState::Legacy;
                    continue;
                }
                if is_device_invalidated(&e) && !self.stop.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                    self.rebuild_current()?;
                    continue;
                }
                return Err(e);
            }
            if let Err(e) = self.wait_and_drain() {
                if is_legacy_error(&e) {
                    self.legacy.store(true, Relaxed);
                    self.state = CaptureState::Legacy;
                    continue;
                }
                if is_device_invalidated(&e) && !self.stop.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                    self.rebuild_current()?;
                    continue;
                }
                return Err(e);
            }
            self.pump()?;
        }
        Ok(())
    }

    fn wait_and_drain(&mut self) -> Result<()> {
        let handles: Vec<HANDLE> = match &self.state {
            CaptureState::Static { clients, .. } => clients.iter().map(|c| c.event.0).collect(),
            CaptureState::Dynamic(dynamic) => dynamic
                .clients
                .iter()
                .map(|(_, client)| client.event.0)
                .collect(),
            _ => Vec::new(),
        };
        unsafe {
            if handles.len() == 1 {
                let _ = WaitForSingleObject(handles[0], 10);
            } else if (2..=64).contains(&handles.len()) {
                let _ = WaitForMultipleObjects(&handles, false, 10);
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        match &mut self.state {
            CaptureState::Static { clients, queues } => {
                for (client, queue) in clients.iter().zip(queues.iter_mut()) {
                    drain_client(client, queue)?;
                }
            }
            CaptureState::Dynamic(dynamic) => {
                for ((_, client), queue) in dynamic.clients.iter().zip(dynamic.queues.iter_mut()) {
                    drain_client(client, queue)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn pump(&mut self) -> Result<()> {
        let has_peers = self.hub.len() > 0;
        let mut empty = Vec::new();
        let AudioEngine {
            hub,
            enc,
            rtp,
            frame,
            packet,
            next_silence,
            state,
            ..
        } = self;
        let queues: &mut [Vec<f32>] = match state {
            CaptureState::Static { queues, .. } => queues,
            CaptureState::Dynamic(dynamic) => &mut dynamic.queues,
            CaptureState::Off => &mut empty,
            CaptureState::Legacy => return Ok(()),
        };
        pump_audio(
            queues,
            enc,
            hub,
            rtp,
            frame,
            packet,
            next_silence,
            has_peers,
        )
    }
}

fn build_state(mode: &AudioMode) -> Result<CaptureState> {
    let own = std::process::id();
    match plan_mode(mode, own) {
        ModePlan::Off => Ok(CaptureState::Off),
        ModePlan::ExcludeTree(pid) => {
            let (audio, event) =
                open_tree_client(pid, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)?;
            let client = Client::start(audio, event)?;
            Ok(CaptureState::Static {
                clients: vec![client],
                queues: vec![Vec::new()],
            })
        }
        ModePlan::IncludeTrees(requested) => {
            let ps = processes();
            let cache = std::cell::RefCell::new(HashMap::new());
            let birth_cached = |pid| *cache.borrow_mut().entry(pid).or_insert_with(|| birth(pid));
            let pids = app_pids_excluding_own(&ps, &birth_cached, own, &requested);
            if pids.is_empty() {
                bail!("nenhum app selecionado para o áudio");
            }
            let mut clients = Vec::new();
            let mut queues = Vec::new();
            for pid in pids {
                let (audio, event) =
                    open_tree_client(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)?;
                clients.push(Client::start(audio, event)?);
                queues.push(Vec::new());
            }
            Ok(CaptureState::Static { clients, queues })
        }
        ModePlan::DynamicExclude { names, extra_roots } => Ok(CaptureState::Dynamic(
            DynamicCapture::new(names, extra_roots)?,
        )),
    }
}

fn drain_client(client: &Client, pcm: &mut Vec<f32>) -> Result<()> {
    unsafe {
        loop {
            let n = client.capture.GetNextPacketSize()?;
            if n == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            client
                .capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let samples = frames as usize * 2;
            if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                pcm.extend(std::iter::repeat_n(0.0, samples));
            } else {
                pcm.extend_from_slice(std::slice::from_raw_parts(data as *const f32, samples));
            }
            client.capture.ReleaseBuffer(frames)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn pump_audio(
    qs: &mut [Vec<f32>],
    enc: &mut rusty_opus::OpusEncoder,
    hub: &Hub,
    rtp: &mut u64,
    frame: &mut [f32],
    packet: &mut [u8],
    next_silence: &mut Instant,
    has_peers: bool,
) -> Result<()> {
    let need = FRAME * 2;
    for pcm in qs.iter_mut() {
        trim_capture_queue(pcm, need);
    }
    // Several apps: keep one extra frame in hand while active, so a slightly late app lands in its frame.
    let cushion = if qs.len() > 1 { need * 2 } else { need };
    let mut emitted = false;
    while qs.iter().map(|q| q.len()).max().unwrap_or(0) >= cushion {
        mix_frame(qs, frame);
        if has_peers {
            let len = enc
                .encode(frame, FRAME, packet)
                .map_err(|e| anyhow!("opus: {e:?}"))?;
            hub.send_audio(&packet[..len], *rtp);
        }
        *rtp += FRAME as u64;
        emitted = true;
    }
    let now = Instant::now();
    if emitted {
        *next_silence = now + FRAME_MS;
    } else if now >= *next_silence {
        // Loopback delivers nothing while nothing plays: keep audio RTP advancing at real-time 20 ms
        // (and drain any partial multi-app cushion without stalling).
        while now >= *next_silence {
            mix_frame(qs, frame);
            if has_peers {
                let len = enc
                    .encode(frame, FRAME, packet)
                    .map_err(|e| anyhow!("opus: {e:?}"))?;
                hub.send_audio(&packet[..len], *rtp);
            }
            *rtp += FRAME as u64;
            *next_silence += FRAME_MS;
            // If we woke up after a long sleep, don't burst more than 3 frames.
            if now.saturating_duration_since(*next_silence) > Duration::from_millis(60) {
                *next_silence = now + FRAME_MS;
                break;
            }
        }
    }
    Ok(())
}

pub(crate) fn wave_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Arc<Event>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _op: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        unsafe { SetEvent(self.0.0) }
    }
}

#[implement(IAudioSessionNotification)]
struct SessionNotification(Arc<Event>);

impl IAudioSessionNotification_Impl for SessionNotification_Impl {
    fn OnSessionCreated(
        &self,
        _new_session: windows_core::Ref<IAudioSessionControl>,
    ) -> windows::core::Result<()> {
        unsafe { SetEvent(self.0.0) }
    }
}

fn session_manager() -> Result<IAudioSessionManager2> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("sem saída de áudio")?;
        let manager: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None)?;
        Ok(manager)
    }
}

fn enumerate_active_sessions(manager: &IAudioSessionManager2) -> Result<Vec<(u32, f32)>> {
    unsafe {
        let list = manager.GetSessionEnumerator()?;
        let count = list.GetCount()?;
        let mut out = Vec::new();
        for i in 0..count {
            let Ok(ctrl) = list.GetSession(i) else {
                continue;
            };
            let Ok(state) = ctrl.GetState() else {
                continue;
            };
            if state != AudioSessionStateActive {
                continue;
            }
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = ctrl2.GetProcessId() else {
                continue;
            };
            if pid == 0 {
                continue;
            }
            let mut peak = 0f32;
            if let Ok(meter) = ctrl.cast::<IAudioMeterInformation>() {
                let _ = meter.get_peak_value(&mut peak);
            }
            out.push((pid, peak));
        }
        Ok(out)
    }
}

/// Apps playing audio on the default render endpoint: (exe name, peak 0..1), aggregated by
/// executable keeping the largest peak.
#[allow(dead_code)]
pub fn active_audio_sessions() -> Vec<(String, f32)> {
    let _com = ComGuard::init();
    let samples = (|| -> Result<Vec<(String, f32)>> {
        let manager = session_manager()?;
        let sessions = enumerate_active_sessions(&manager)?;
        let names: HashMap<u32, String> = processes()
            .into_iter()
            .map(|(pid, _, name)| (pid, name))
            .collect();
        Ok(sessions
            .into_iter()
            .filter_map(|(pid, peak)| names.get(&pid).map(|name| (name.clone(), peak)))
            .collect())
    })()
    .unwrap_or_default();
    aggregate_audio_sessions(&samples)
}

fn open_tree_client(
    target_pid: u32,
    loopback_mode: PROCESS_LOOPBACK_MODE,
) -> Result<(IAudioClient, Event)> {
    unsafe {
        let event = Event(CreateEventW(None, false, false, None)?);
        let fmt = wave_format();
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: target_pid,
                    ProcessLoopbackMode: loopback_mode,
                },
            },
        };
        // ManuallyDrop from the start: `pBlobData` points to `params` on our stack, so
        // `PropVariantClear` must NEVER run on it (even if an early `?` unwinds).
        let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        {
            let inner = &mut *pv.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob.cbSize =
                std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
            inner.Anonymous.blob.pBlobData = &params as *const _ as *mut u8;
        }
        let done = Arc::new(Event(CreateEventW(None, false, false, None)?));
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(done.clone()).into();
        let op = match ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv),
            &handler,
        ) {
            Ok(op) => op,
            Err(err) => {
                let code = err.code().0;
                if is_legacy_loopback_error(code) {
                    return Err(legacy_error(code));
                }
                return Err(err.into());
            }
        };
        let w = WaitForSingleObject(done.0, 5000);
        if w != WAIT_OBJECT_0 {
            bail!("ativação do loopback por processo expirou");
        }
        let mut hr = windows::core::HRESULT(0);
        let mut iface = None;
        if let Err(err) = op.GetActivateResult(&mut hr, &mut iface) {
            let code = err.code().0;
            if is_legacy_loopback_error(code) {
                return Err(legacy_error(code));
            }
            return Err(err.into());
        }
        if let Err(err) = hr.ok() {
            let code = err.code().0;
            if is_legacy_loopback_error(code) {
                return Err(legacy_error(code));
            }
            return Err(anyhow::Error::new(err).context("ativação do loopback por processo falhou"));
        }
        let client: IAudioClient = iface.ok_or_else(|| anyhow!("sem IAudioClient"))?.cast()?;
        // 100 ms buffer: plenty for a 10-20 ms poll, tiny latency cost.
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &fmt, None)
            .context("IAudioClient::Initialize")?;
        client.SetEventHandle(event.0)?;
        Ok((client, event))
    }
}

#[cfg(test)]
fn open_client(mode: &AudioMode) -> Result<(IAudioClient, Event)> {
    let own = std::process::id();
    let (pid, loopback_mode) = match mode {
        AudioMode::System => (own, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE),
        AudioMode::ExcludeApps(names) if names.is_empty() => {
            (own, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)
        }
        AudioMode::ExcludeApps(_) => bail!("ExcludeApps múltiplos usam captura por sessões"),
        AudioMode::SystemExcept { pid, .. } => {
            (*pid, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)
        }
        AudioMode::App { pid, .. } => (*pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE),
        AudioMode::Off | AudioMode::Apps(_) => bail!("modo sem árvore única"),
    };
    open_tree_client(pid, loopback_mode)
}

/// All processes: (pid, parent pid, exe name).
pub fn processes() -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let name = String::from_utf16_lossy(&e.szExeFile)
                    .trim_end_matches('\0')
                    .to_string();
                out.push((e.th32ProcessID, e.th32ParentProcessID, name));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Processes Windows would wrongly count as `pid`'s children. Process loopback picks "the app
/// and its children" by recorded parent pid, even a dead parent's: when the game reuses the pid
/// of, say, explorer's long-gone parent, "só o jogo" captures the whole system. A real child is
/// always born after its parent; one born before is an orphan of the pid's previous owner.
pub fn adopted(pid: u32) -> Vec<String> {
    adopted_in(&processes(), birth, pid)
}

/// Process creation time (FILETIME ticks), if we may ask.
fn birth(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let [mut c, mut e, mut k, mut u] = [FILETIME::default(); 4];
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let _ = CloseHandle(h);
        ok.then_some((c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64)
    }
}

/// Active microphones (`render` false) or outputs (true): (endpoint id, friendly name).
pub fn endpoints(render: bool) -> Vec<(String, String)> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::System::Com::STGM_READ;
    let list = || -> Result<Vec<(String, String)>> {
        let _com = ComGuard::init();
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let flow = if render { eRender } else { eCapture };
            let all = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let mut out = vec![];
            for i in 0..all.GetCount()? {
                let dev = all.Item(i)?;
                let id = dev.GetId()?;
                let id_s = id.to_string()?;
                windows::Win32::System::Com::CoTaskMemFree(Some(id.0 as _));
                let name = dev
                    .OpenPropertyStore(STGM_READ)
                    .and_then(|p| p.GetValue(&PKEY_Device_FriendlyName))
                    .map(|v| v.to_string())
                    .unwrap_or_else(|_| id_s.clone());
                out.push((id_s, name));
            }
            Ok(out)
        }
    };
    list().unwrap_or_default()
}

/// The chosen device if it's still active, else the Windows default for that role.
pub(crate) unsafe fn open_device(
    en: &IMMDeviceEnumerator,
    chosen: &std::sync::Mutex<String>,
    flow: EDataFlow,
    role: ERole,
) -> windows::core::Result<IMMDevice> {
    let id = chosen.lock().unwrap().clone();
    unsafe {
        if !id.is_empty() {
            let w: Vec<u16> = id.encode_utf16().chain([0]).collect();
            if let Ok(d) = en.GetDevice(windows::core::PCWSTR(w.as_ptr()))
                && d.GetState().is_ok_and(|s| s == DEVICE_STATE_ACTIVE)
            {
                return Ok(d);
            }
        }
        en.GetDefaultAudioEndpoint(flow, role)
    }
}

#[cfg(test)]
mod planning_tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};

    fn proc(pid: u32, parent: u32, exe: &str) -> (u32, u32, String) {
        (pid, parent, exe.to_string())
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn plan_mode_maps_modes_and_self_exclusion() {
        let own = 4242;
        assert_eq!(plan_mode(&AudioMode::Off, own), ModePlan::Off);
        assert_eq!(
            plan_mode(&AudioMode::System, own),
            ModePlan::ExcludeTree(own)
        );
        assert_eq!(
            plan_mode(&AudioMode::ExcludeApps(vec![]), own),
            ModePlan::ExcludeTree(own)
        );
        let excluded = names(&["discord", "zoom"]);
        assert_eq!(
            plan_mode(&AudioMode::ExcludeApps(excluded.clone()), own),
            ModePlan::DynamicExclude {
                names: excluded,
                extra_roots: vec![],
            }
        );
        assert_eq!(
            plan_mode(
                &AudioMode::SystemExcept {
                    pid: 99,
                    name: "Discord".into(),
                },
                own,
            ),
            ModePlan::DynamicExclude {
                names: vec![],
                extra_roots: vec![99],
            }
        );
        assert_eq!(
            plan_mode(
                &AudioMode::SystemExcept {
                    pid: own,
                    name: "instscreen".into(),
                },
                own,
            ),
            ModePlan::ExcludeTree(own)
        );
        assert_eq!(
            plan_mode(
                &AudioMode::App {
                    pid: 77,
                    name: "game".into(),
                },
                own,
            ),
            ModePlan::IncludeTrees(vec![77])
        );
        assert_eq!(
            plan_mode(
                &AudioMode::Apps(vec![(77, "game".into()), (78, "music".into())]),
                own,
            ),
            ModePlan::IncludeTrees(vec![77, 78])
        );
    }

    #[test]
    fn multi_exclusion_skips_own_and_excluded_trees_and_merges_descendants() {
        let ps = [
            proc(10, 0, "instscreen.exe"),
            proc(11, 10, "instscreen_helper.exe"),
            proc(20, 0, "game.exe"),
            proc(21, 20, "game_child.exe"),
            proc(30, 0, "Discord.exe"),
            proc(31, 30, "Discord Helper.exe"),
            proc(40, 0, "Zoom.exe"),
        ];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                10 => Some(100),
                11 => Some(200),
                20 => Some(100),
                21 => Some(200),
                30 => Some(100),
                31 => Some(200),
                40 => Some(100),
                _ => None,
            }
        };
        let excluded = names(&["discord", "ZOOM.EXE"]);
        let sessions = [10, 11, 20, 21, 30, 31, 40];
        assert_eq!(
            plan_include_targets(&ps, &birth, 10, &excluded, &[], &sessions),
            vec![20],
            "own tree, Discord tree and Zoom are out; game child folds into game root"
        );
        assert_eq!(
            plan_include_targets(&ps, &birth, 10, &excluded, &[], &[21]),
            vec![21],
            "an allowed child alone is its own target"
        );
    }

    #[test]
    fn adopted_children_are_handled_for_exclusion_and_tree_safety() {
        // 61 is recorded under Discord 60 but was born before it: adopted, not Discord's tree.
        let ps = [proc(60, 0, "Discord.exe"), proc(61, 60, "game.exe")];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                60 => Some(500),
                61 => Some(100),
                _ => None,
            }
        };
        let excluded = names(&["Discord"]);
        assert_eq!(
            plan_include_targets(&ps, &birth, 999, &excluded, &[], &[60, 61]),
            vec![61],
            "adopted game is not part of Discord's excluded tree"
        );

        // 71 is adopted under allowed game 70; including 70 would drag 71 (Discord) in.
        let ps = [proc(70, 0, "game.exe"), proc(71, 70, "Discord.exe")];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                70 => Some(500),
                71 => Some(100),
                _ => None,
            }
        };
        assert!(
            plan_include_targets(&ps, &birth, 999, &excluded, &[], &[70, 71]).is_empty(),
            "a tree whose adopted process matches an excluded app is skipped"
        );

        // Real child Discord 81 must not leak through allowed parent game 80 either.
        let ps = [proc(80, 0, "game.exe"), proc(81, 80, "Discord.exe")];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                80 => Some(100),
                81 => Some(200),
                _ => None,
            }
        };
        assert!(
            plan_include_targets(&ps, &birth, 999, &excluded, &[], &[80, 81]).is_empty(),
            "including a parent that owns an excluded child tree must be refused"
        );
    }

    #[test]
    fn own_ancestor_tree_is_never_included() {
        let ps = [
            proc(1, 0, "explorer.exe"),
            proc(100, 1, "instscreen.exe"),
            proc(2, 0, "Spotify.exe"),
        ];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                1 => Some(100),
                100 => Some(200),
                2 => Some(100),
                _ => None,
            }
        };
        assert_eq!(
            plan_include_targets(&ps, &birth, 100, &[], &[], &[1, 100, 2]),
            vec![2],
            "explorer ancestor of own pid would capture insstscreen; own pid is out"
        );
    }

    #[test]
    fn tracker_adds_new_sessions_and_expires_missing_or_dead() {
        let mut tracked = BTreeMap::new();
        let alive20: HashSet<u32> = [20].into_iter().collect();
        assert_eq!(
            update_tracked_targets(&mut tracked, &[20], &alive20, 0, 1500),
            Vec::<u32>::new()
        );
        assert_eq!(tracked.get(&20), Some(&0));

        let alive_both: HashSet<u32> = [20, 30].into_iter().collect();
        assert!(update_tracked_targets(&mut tracked, &[30], &alive_both, 500, 1500).is_empty());
        assert_eq!(
            tracked.get(&30),
            Some(&500),
            "new session enters right away"
        );
        assert_eq!(
            tracked.get(&20),
            Some(&0),
            "missing session survives until its ttl"
        );

        assert_eq!(
            update_tracked_targets(&mut tracked, &[30], &alive_both, 2001, 1500),
            vec![20],
            "missing session expires after ttl"
        );
        assert!(!tracked.contains_key(&20));
        assert_eq!(tracked.get(&30), Some(&2001));

        assert_eq!(
            update_tracked_targets(&mut tracked, &[], &HashSet::new(), 2100, 1500),
            vec![30],
            "dead process is removed immediately, before ttl"
        );
        assert!(tracked.is_empty());
    }

    #[test]
    fn reconcile_opens_new_sessions_and_closes_expired() {
        assert_eq!(reconcile_clients(&[], &[20]), (vec![20], vec![]));
        assert_eq!(reconcile_clients(&[20], &[20, 30]), (vec![30], vec![]));
        assert_eq!(reconcile_clients(&[20, 30], &[30]), (vec![], vec![20]));
    }

    #[test]
    fn legacy_loopback_error_detection_only_accepts_unsupported_codes() {
        for code in [
            0x80004001u32,
            0x80004002,
            0x80040154,
            0x80040111,
            0x80070001,
            0x80070032,
            0x80070078,
            0x8007007f,
            0x80070490,
        ] {
            assert!(is_legacy_loopback_error(code as i32), "code {code:#x}");
        }
        for code in [0i32, 0x88890004u32 as i32, 0x80070005u32 as i32] {
            assert!(!is_legacy_loopback_error(code), "code {code:#x}");
        }
    }

    #[test]
    fn apps_filter_removes_own_tree_and_own_ancestors_but_keeps_others() {
        let ps = [
            proc(1, 0, "explorer.exe"),
            proc(10, 1, "instscreen.exe"),
            proc(11, 10, "instscreen_helper.exe"),
            proc(20, 1, "game.exe"),
        ];
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                1 => Some(100),
                10 => Some(200),
                11 => Some(300),
                20 => Some(400),
                _ => None,
            }
        };
        assert_eq!(
            app_pids_excluding_own(&ps, &birth, 10, &[10, 11, 1, 20, 20]),
            vec![20],
            "own pid/tree and its ancestor are filtered; duplicates and other apps stay"
        );
    }

    #[test]
    fn empty_apps_mode_is_rejected_but_off_and_other_modes_are_valid() {
        assert!(validate_mode(&AudioMode::Apps(vec![])).is_err());
        assert!(validate_mode(&AudioMode::Off).is_ok());
        assert!(validate_mode(&AudioMode::System).is_ok());
        assert!(validate_mode(&AudioMode::ExcludeApps(vec![])).is_ok());
        assert!(validate_mode(&AudioMode::Apps(vec![(20, "game".into())])).is_ok());
    }

    #[test]
    fn aggregate_audio_sessions_merges_by_executable_with_max_peak() {
        let samples = [
            ("Discord.exe".to_string(), 0.2),
            ("discord".to_string(), 0.6),
            ("Chrome.exe".to_string(), 0.1),
            ("chrome.exe".to_string(), 0.4),
            ("Discord.exe".to_string(), 0.3),
        ];
        let out = aggregate_audio_sessions(&samples);
        assert_eq!(out.len(), 2, "same executable aggregates once: {out:?}");
        assert_eq!(out[0], ("Chrome.exe".to_string(), 0.4));
        assert_eq!(out[1], ("Discord.exe".to_string(), 0.6));
    }
}

#[cfg(test)]
mod active_session_tests {
    #[test]
    fn active_sessions_are_named_and_finite() {
        for (name, peak) in super::active_audio_sessions() {
            assert!(!name.is_empty());
            assert!(peak.is_finite() && peak >= 0.0);
        }
    }
}

#[cfg(test)]
mod device_tests {
    #[test]
    fn endpoints_have_ids_and_names() {
        for render in [false, true] {
            let list = super::endpoints(render);
            assert!(
                list.iter()
                    .all(|(id, name)| !id.is_empty() && !name.is_empty())
            );
        }
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;

    /// Peak sample captured in ~2 s with `mode`.
    fn peak(mode: AudioMode) -> f32 {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let (client, event) = open_client(&mode).unwrap();
            let cap: IAudioCaptureClient = client.GetService().unwrap();
            client.Start().unwrap();
            let t = Instant::now();
            let mut peak = 0f32;
            while t.elapsed() < Duration::from_secs(2) {
                let _ = WaitForSingleObject(event.0, 20);
                while cap.GetNextPacketSize().unwrap() > 0 {
                    let (mut d, mut f, mut fl) = (std::ptr::null_mut(), 0u32, 0u32);
                    cap.GetBuffer(&mut d, &mut f, &mut fl, None, None).unwrap();
                    if fl & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 && !d.is_null() {
                        for s in std::slice::from_raw_parts(d as *const f32, f as usize * 2) {
                            peak = peak.max(s.abs());
                        }
                    }
                    cap.ReleaseBuffer(f).unwrap();
                }
            }
            let _ = client.Stop();
            peak
        }
    }

    fn ps(cmd: &str) -> std::process::Child {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", cmd])
            .spawn()
            .unwrap()
    }

    /// "Só um app" hears that app only, and Windows still counts an orphan as the child of
    /// its dead parent's pid (the reason `adopted` exists).
    #[test]
    #[ignore] // plays sound out loud
    fn app_mode_isolation() {
        let mut player = ps(
            "(New-Object Media.SoundPlayer 'C:/Windows/Media/Alarm01.wav').PlayLooping(); Start-Sleep 12",
        );
        let mut idle = ps("Start-Sleep 12");
        std::thread::sleep(Duration::from_secs(3));
        let other = peak(AudioMode::App {
            pid: idle.id(),
            name: "idle".into(),
        });
        let it = peak(AudioMode::App {
            pid: player.id(),
            name: "ps".into(),
        });
        let _ = (player.kill(), idle.kill());
        let _ = (player.wait(), idle.wait());
        let mut a = ps(
            "Start-Process powershell -WindowStyle Hidden -ArgumentList '-NoProfile','-Command',\"(New-Object Media.SoundPlayer 'C:/Windows/Media/Alarm02.wav').PlayLooping(); Start-Sleep 8\"",
        );
        let dead = a.id();
        let _ = a.wait();
        std::thread::sleep(Duration::from_secs(2));
        let orphan = peak(AudioMode::App {
            pid: dead,
            name: "dead".into(),
        });
        eprintln!("other={other} app={it} orphan-under-dead-pid={orphan}");
        assert!(it > 0.01 && other < 0.001);
        assert!(
            orphan > 0.01,
            "Windows no longer adopts orphans: `adopted` can go"
        );
    }

    #[test]
    fn mixes_apps_into_one_frame() {
        let mut qs = vec![vec![0.25; 6], vec![0.5; 2], vec![]];
        let mut out = vec![9.0; 4];
        mix_frame(&mut qs, &mut out);
        assert_eq!(
            out,
            [0.75, 0.75, 0.25, 0.25],
            "a short or silent app adds what it has"
        );
        assert_eq!(
            (qs[0].len(), qs[1].len()),
            (2, 0),
            "each queue gives one frame at most"
        );
    }

    #[test]
    fn adopted_spots_fake_children_only() {
        let mut child = ps("Start-Sleep 5");
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            adopted(std::process::id()).is_empty(),
            "a real child isn't adopted"
        );
        let _ = child.kill();
        let _ = child.wait();
        // 9 reused the pid of 1's dead parent: 1 and its child 2 are fake, 10 is real.
        let ps = [
            (1, 9, "explorer.exe"),
            (2, 1, "firefox.exe"),
            (10, 9, "launcher.exe"),
        ]
        .map(|(p, pp, n)| (p, pp, n.to_string()));
        let birth = |p| Some([0, 100, 200, 0, 0, 0, 0, 0, 0, 500, 600][p as usize]);
        assert_eq!(adopted_in(&ps, birth, 9), ["explorer.exe"]);
        assert!(adopted_in(&ps, birth, 10).is_empty());
    }
}
