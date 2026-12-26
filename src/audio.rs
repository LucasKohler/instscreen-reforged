//! Audio: WASAPI loopback (whole system, system minus one app, or one app only) -> Opus -> hub (D2).
//! "Sistema sem o Discord" avoids sending your own Discord voice chat back to your friends.

pub(crate) use crate::media::audio::*;

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{
    AtomicBool, AtomicU8,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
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

use crate::audio_subtract::{Stream, Subtractor};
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
const SESSION_REFRESH_MS: u32 = 400;
/// A capture takes this long to deliver: until then the open calls could not be taken out.
const CAPTURE_WARMUP: Duration = Duration::from_millis(150);
const RECONNECT_MIN_MS: u64 = 250;
const RECONNECT_MAX_MS: u64 = 1000;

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

/// `root` and its real descendants, ignoring children born before their recorded parent and
/// the branches whose executable `cut` rejects.
fn real_subtree<F: Fn(u32) -> Option<u64>>(
    ps: &[(u32, u32, String)],
    birth: &F,
    root: u32,
    cut: fn(&str) -> bool,
) -> HashSet<u32> {
    let mut seen = HashSet::from([root]);
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        let parent_born = birth(p);
        for (c, _, exe) in ps.iter().filter(|(c, parent, _)| *parent == p && *c != p) {
            let adopted = matches!((parent_born, birth(*c)), (Some(pb), Some(cb)) if cb < pb);
            if !adopted && !cut(exe) && seen.insert(*c) {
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

fn process_snapshot_usable(ps: &[(u32, u32, String)], own_pid: u32) -> bool {
    !ps.is_empty() && ps.iter().any(|(pid, _, _)| *pid == own_pid)
}

fn excluded_tree_pids<F: Fn(u32) -> Option<u64>>(
    ps: &[(u32, u32, String)],
    birth: &F,
    own_pid: u32,
    excluded_names: &[String],
    extra_excluded_roots: &[u32],
) -> HashSet<u32> {
    let mut out = real_subtree(ps, birth, own_pid, |_| false);
    for &root in extra_excluded_roots {
        out.extend(real_subtree(ps, birth, root, is_launcher));
    }
    for (pid, _, name) in ps {
        if excluded_names.iter().any(|n| exe_matches(name, n)) {
            out.extend(real_subtree(ps, birth, *pid, is_launcher));
        }
    }
    out
}

/// Session trees to subtract in the multi-exclude mode, as INCLUDE target pids: the sessions of
/// the excluded apps, never our own (it is not in the PC audio to begin with). A tree that would
/// take a kept app or our own process along is skipped, and nested sessions fold into their top
/// one so nothing is subtracted twice.
fn plan_subtract_targets<F: Fn(u32) -> Option<u64>>(
    ps: &[(u32, u32, String)],
    birth: &F,
    own_pid: u32,
    excluded_names: &[String],
    extra_excluded_roots: &[u32],
    session_pids: &[u32],
) -> Vec<u32> {
    if !process_snapshot_usable(ps, own_pid) {
        return Vec::new();
    }
    let own_tree = real_subtree(ps, birth, own_pid, |_| false);
    let excluded = excluded_tree_pids(ps, birth, own_pid, excluded_names, extra_excluded_roots);
    let mut kept = resolve_included_pids(ps, birth, own_pid, true, excluded_names, session_pids);
    kept.retain(|pid| !excluded.contains(pid));
    let mut targets: Vec<u32> = session_pids
        .iter()
        .copied()
        .filter(|pid| excluded.contains(pid) && !own_tree.contains(pid))
        .filter(|&pid| {
            let raw = raw_subtree(ps, pid);
            !raw.contains(&own_pid) && !kept.iter().any(|k| raw.contains(k))
        })
        .collect();
    targets.sort_by_key(|&pid| (raw_depth(ps, pid), pid));
    let mut chosen: Vec<u32> = Vec::new();
    for pid in targets {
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
    if !process_snapshot_usable(ps, own_pid) {
        return Vec::new();
    }
    let own_tree = real_subtree(ps, birth, own_pid, |_| false);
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

fn enqueue_pending_pid(pending: &Mutex<Vec<u32>>, pid: u32) {
    if pid == 0 {
        return;
    }
    let mut queue = pending.lock().unwrap_or_else(|e| e.into_inner());
    queue.push(pid);
}

fn take_pending_pids(pending: &Mutex<Vec<u32>>) -> Vec<u32> {
    let mut queue = pending.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *queue)
}

fn merge_observed_pids(mut enumerated: Vec<u32>, pending: Vec<u32>) -> Vec<u32> {
    enumerated.extend(pending.into_iter().filter(|&pid| pid != 0));
    enumerated.sort_unstable();
    enumerated.dedup();
    enumerated
}

fn endpoint_set_changed(current_ids: &[String], active_ids: &[String]) -> bool {
    let mut current: Vec<&str> = current_ids.iter().map(String::as_str).collect();
    let mut active: Vec<&str> = active_ids.iter().map(String::as_str).collect();
    current.sort_unstable();
    current.dedup();
    active.sort_unstable();
    active.dedup();
    current != active
}

fn frames_for_elapsed(elapsed: Duration) -> u64 {
    (elapsed.as_millis() / FRAME_MS.as_millis()) as u64
}

/// Advance the RTP clock by whole 20 ms frames missed while the audio thread was blocked, skipping
/// only intervals not already covered by `pending_frames` queued for emission, and move the anchor
/// to the latest due frame. Queued frames advance RTP when the pump emits them, so they are never
/// counted twice.
fn align_rtp_clock_with_pending(
    rtp: &mut u64,
    anchor: &mut Instant,
    now: Instant,
    pending_frames: u64,
) -> u64 {
    let frames = frames_for_elapsed(now.saturating_duration_since(*anchor));
    if frames == 0 {
        return 0;
    }
    let silent_frames = frames.saturating_sub(pending_frames);
    *rtp = rtp.saturating_add(silent_frames.saturating_mul(FRAME as u64));
    let advance = FRAME_MS.saturating_mul(frames.min(u32::MAX as u64) as u32);
    *anchor = anchor.checked_add(advance).unwrap_or(now);
    frames
}

#[cfg(test)]
fn align_rtp_clock(rtp: &mut u64, anchor: &mut Instant, now: Instant) -> u64 {
    align_rtp_clock_with_pending(rtp, anchor, now, 0)
}

fn queued_pcm_frames(queues: &[Vec<f32>]) -> u64 {
    let need = FRAME * 2;
    queues
        .iter()
        .map(|q| q.len().div_ceil(need) as u64)
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
fn align_rtp_clock_for_queues(
    rtp: &mut u64,
    anchor: &mut Instant,
    now: Instant,
    queues: &[Vec<f32>],
) -> u64 {
    align_rtp_clock_with_pending(rtp, anchor, now, queued_pcm_frames(queues))
}

fn next_reconnect_backoff_ms(current_ms: u64) -> u64 {
    current_ms
        .saturating_mul(2)
        .clamp(RECONNECT_MIN_MS, RECONNECT_MAX_MS)
}

struct ReconnectState {
    next_attempt: Instant,
    backoff_ms: u64,
}

impl ReconnectState {
    fn new(now: Instant) -> Self {
        Self {
            next_attempt: now + Duration::from_millis(RECONNECT_MIN_MS),
            backoff_ms: RECONNECT_MIN_MS,
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        now >= self.next_attempt
    }

    fn on_failure(&mut self, now: Instant) {
        self.backoff_ms = next_reconnect_backoff_ms(self.backoff_ms);
        self.next_attempt = now + Duration::from_millis(self.backoff_ms);
    }
}

#[cfg(test)]
fn cancelled_request(cancelled: Option<&AtomicBool>) -> bool {
    cancelled.is_some_and(|c| c.load(Acquire))
}

#[cfg(test)]
fn commit_mode_pair(
    state: &mut CaptureState,
    mode: &mut AudioMode,
    new_state: CaptureState,
    new_mode: AudioMode,
    cancelled: Option<&AtomicBool>,
) -> bool {
    if cancelled_request(cancelled) {
        return false;
    }
    let previous_state = std::mem::replace(state, new_state);
    let previous_mode = std::mem::replace(mode, new_mode);
    if cancelled_request(cancelled) {
        *state = previous_state;
        *mode = previous_mode;
        return false;
    }
    drop(previous_state);
    true
}

const REQUEST_PENDING: u8 = 0;
const REQUEST_COMMITTED: u8 = 1;
const REQUEST_CANCELLED: u8 = 2;
const SNAPSHOT_RETRY_LIMIT: usize = 3;

struct ReconfigureGate(AtomicU8);

impl ReconfigureGate {
    fn new() -> Self {
        Self(AtomicU8::new(REQUEST_PENDING))
    }

    fn try_commit(&self) -> bool {
        self.0
            .compare_exchange(REQUEST_PENDING, REQUEST_COMMITTED, AcqRel, Acquire)
            .is_ok()
    }

    fn try_cancel(&self) -> bool {
        self.0
            .compare_exchange(REQUEST_PENDING, REQUEST_CANCELLED, AcqRel, Acquire)
            .is_ok()
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Acquire) == REQUEST_CANCELLED
    }
}

fn await_reconfigure_reply(
    reply_rx: &Receiver<Result<()>>,
    gate: &ReconfigureGate,
    timeout: Duration,
) -> Result<()> {
    match reply_rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if gate.try_cancel() {
                Err(anyhow!("thread de áudio não respondeu"))
            } else {
                match reply_rx.recv() {
                    Ok(result) => result,
                    Err(_) => Err(anyhow!("thread de áudio encerrada")),
                }
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = gate.try_cancel();
            Err(anyhow!("thread de áudio encerrada"))
        }
    }
}

fn reply_then_drop<T>(reply: SyncSender<Result<()>>, result: Result<()>, retired: Option<T>) {
    let _ = reply.try_send(result);
    drop(retired);
}

struct CommitOutcome {
    committed: bool,
    retired: Option<CaptureState>,
}

fn commit_capture_state(
    state: &mut CaptureState,
    mode: &mut AudioMode,
    new_state: CaptureState,
    new_mode: AudioMode,
    gate: Option<&ReconfigureGate>,
) -> CommitOutcome {
    if gate.is_some_and(|gate| !gate.try_commit()) {
        return CommitOutcome {
            committed: false,
            retired: Some(new_state),
        };
    }
    let previous_state = std::mem::replace(state, new_state);
    *mode = new_mode;
    CommitOutcome {
        committed: true,
        retired: Some(previous_state),
    }
}

fn snapshot_misses_notified_pid(ps: &[(u32, u32, String)], pending: &[u32]) -> bool {
    pending
        .iter()
        .any(|&pid| pid != 0 && !ps.iter().any(|(candidate, _, _)| *candidate == pid))
}

fn process_snapshot_for_refresh<F: FnMut() -> Vec<(u32, u32, String)>>(
    mut snapshot: F,
    pending: &[u32],
    endpoints_synced: bool,
) -> Vec<(u32, u32, String)> {
    let mut ps = snapshot();
    if endpoints_synced || snapshot_misses_notified_pid(&ps, pending) {
        let mut retries = 0;
        loop {
            ps = snapshot();
            retries += 1;
            if !snapshot_misses_notified_pid(&ps, pending) || retries >= SNAPSHOT_RETRY_LIMIT {
                break;
            }
        }
    }
    ps
}

fn open_held_session_pids<S>(
    held: &mut Vec<S>,
    alive: &HashSet<u32>,
    pid_of: impl Fn(&S) -> u32,
    state_of: impl Fn(&S) -> Option<AudioSessionState>,
) -> Vec<u32> {
    let mut open = Vec::new();
    held.retain(|session| {
        let pid = pid_of(session);
        if !alive.contains(&pid) {
            return false;
        }
        let keep = state_of(session).is_some_and(|state| state != AudioSessionStateExpired);
        if keep {
            open.push(pid);
        }
        keep
    });
    open.sort_unstable();
    open.dedup();
    open
}

fn take_open_held_session_pids(
    held: &Arc<Mutex<Vec<HeldSession>>>,
    alive: &HashSet<u32>,
) -> Vec<u32> {
    let mut sessions = held.lock().unwrap_or_else(|e| e.into_inner());
    open_held_session_pids(
        &mut sessions,
        alive,
        |session| session.pid,
        |session| unsafe { session.control.GetState().ok() },
    )
}

fn merge_session_observations(
    enumerated: Vec<u32>,
    pending: Vec<u32>,
    held_open: Vec<u32>,
) -> Vec<u32> {
    let mut observed = merge_observed_pids(enumerated, pending);
    observed.extend(held_open);
    observed.sort_unstable();
    observed.dedup();
    observed
}

struct EndpointEnumeration {
    observed: Vec<u32>,
    failed: Vec<usize>,
    fatal: Option<anyhow::Error>,
}

fn enumerate_endpoint_sessions<T, F>(
    endpoints: &[(String, T)],
    mut enumerate: F,
) -> EndpointEnumeration
where
    F: FnMut(&T) -> Result<Vec<u32>>,
{
    let mut observed = Vec::new();
    let mut failed = Vec::new();
    let mut fatal = None;
    let mut healthy = 0usize;
    for (idx, (id, endpoint)) in endpoints.iter().enumerate() {
        match enumerate(endpoint) {
            Ok(pids) => {
                healthy += 1;
                observed.extend(pids);
            }
            Err(err) => {
                let is_fatal = is_device_invalidated(&err) || is_legacy_error(&err);
                eprintln!("[audio] falha ao enumerar sessões da saída {id}: {err:#}");
                failed.push(idx);
                if is_fatal && fatal.is_none() {
                    fatal = Some(err);
                }
            }
        }
    }
    let fatal = if healthy == 0 { fatal } else { None };
    EndpointEnumeration {
        observed,
        failed,
        fatal,
    }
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

fn active_audio_sessions_from<T, F>(
    endpoints: &[(String, T)],
    names: &HashMap<u32, String>,
    mut enumerate_sessions: F,
) -> Vec<(String, f32)>
where
    F: FnMut(&T) -> Result<Vec<(u32, f32)>>,
{
    let mut samples = Vec::new();
    for (id, endpoint) in endpoints {
        match enumerate_sessions(endpoint) {
            Ok(sessions) => {
                for (pid, peak) in sessions {
                    if let Some(name) = names.get(&pid) {
                        samples.push((name.clone(), peak));
                    }
                }
            }
            Err(err) => {
                eprintln!("[audio] falha ao enumerar sessões da saída {id}: {err:#}");
            }
        }
    }
    aggregate_audio_sessions(&samples)
}

fn endpoints_with_default<T, E, D>(
    enumerate_all: E,
    default_endpoint: D,
) -> Result<Vec<(String, T)>>
where
    E: FnOnce() -> Result<Vec<(String, T)>>,
    D: FnOnce() -> Result<T>,
{
    match enumerate_all() {
        Ok(endpoints) if !endpoints.is_empty() => Ok(endpoints),
        _ => Ok(vec![("default".to_string(), default_endpoint()?)]),
    }
}

pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    meter: Arc<SoundMeter>,
    mode_tx: Sender<ModeRequest>,
    legacy: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct ModeRequest {
    mode: AudioMode,
    reply: SyncSender<Result<()>>,
    gate: Arc<ReconfigureGate>,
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
        let meter = Arc::new(SoundMeter::new());
        let meter2 = meter.clone();
        let thread = std::thread::Builder::new()
            .name("instscreen-audio".into())
            .spawn(move || {
                audio_thread(mode, mode_rx, hub, s2, legacy2, meter2, ready_tx);
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow!("thread de áudio morreu"))??;
        Ok(Some(Self {
            stop,
            meter,
            mode_tx,
            legacy,
            thread: Some(thread),
        }))
    }

    #[allow(dead_code)]
    pub fn reconfigure(&self, mode: AudioMode) -> Result<()> {
        validate_mode(&mode)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let gate = Arc::new(ReconfigureGate::new());
        self.mode_tx
            .send(ModeRequest {
                mode,
                reply: reply_tx,
                gate: gate.clone(),
            })
            .map_err(|_| anyhow!("thread de áudio encerrada"))?;
        self.meter.reset();
        await_reconfigure_reply(&reply_rx, &gate, Duration::from_secs(10))
    }

    #[allow(dead_code)]
    pub fn is_legacy_fallback(&self) -> bool {
        self.legacy.load(Relaxed)
    }

    /// Time since this capture last sent something audible.
    pub fn silent_for(&self) -> Duration {
        self.meter.silent_for()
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

// Like the session controls below: WASAPI clients are free-threaded and both threads run in MTA.
unsafe impl Send for Client {}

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

struct HeldSession {
    pid: u32,
    control: IAudioSessionControl,
}

// WASAPI session controls are free-threaded MTA objects; the callback that stores the control
// and the audio worker that queries GetState both run in MTA, serialized by the shared mutex.
unsafe impl Send for HeldSession {}

/// The whole PC minus the excluded apps (see `audio_subtract`).
struct DynamicCapture {
    pc: Client,
    apps: Vec<(u32, Client)>,
    mix: Subtractor,
    queue: Vec<f32>,
    changes: Receiver<AppChange>,
    stop: Arc<AtomicBool>,
    wake: Arc<Event>,
    ready_at: Instant,
}

enum AppChange {
    Opened(u32, Client),
    Closed(u32),
}

impl Drop for DynamicCapture {
    fn drop(&mut self) {
        // Not joined: the watcher may be waiting for Windows to open a capture.
        self.stop.store(true, Release);
        unsafe {
            let _ = SetEvent(self.wake.0);
        }
    }
}

impl DynamicCapture {
    fn new(excluded_names: Vec<String>, extra_excluded_roots: Vec<u32>) -> Result<Self> {
        Self::new_with_startup(
            excluded_names,
            extra_excluded_roots,
            open_pc_client,
            active_render_managers,
        )
    }

    fn new_with_startup<P, M>(
        excluded_names: Vec<String>,
        extra_excluded_roots: Vec<u32>,
        open_pc: P,
        load_managers: M,
    ) -> Result<Self>
    where
        P: FnOnce() -> Result<Client>,
        M: FnOnce() -> Result<Vec<(String, IAudioSessionManager2)>>,
    {
        let pc = open_pc()?;
        let managers = load_managers()?;
        if managers.is_empty() {
            bail!("sem saída de áudio");
        }
        let wake = Arc::new(Event(unsafe { CreateEventW(None, false, false, None)? }));
        let mut watcher =
            AppWatcher::new(managers, wake.clone(), excluded_names, extra_excluded_roots)?;
        let (tx, changes) = mpsc::channel();
        // The calls already open are out from the first frame.
        for change in watcher.refresh()? {
            let _ = tx.send(change);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::Builder::new()
            .name("audio-apps".into())
            .spawn(move || watcher.run(tx, stopped))?;
        Ok(Self {
            pc,
            apps: Vec::new(),
            mix: Subtractor::default(),
            queue: Vec::new(),
            changes,
            stop,
            wake,
            ready_at: Instant::now() + CAPTURE_WARMUP,
        })
    }

    fn drain(&mut self) -> Result<()> {
        while let Ok(change) = self.changes.try_recv() {
            match change {
                AppChange::Opened(pid, client) => {
                    self.apps.push((pid, client));
                    self.mix.add(pid);
                }
                AppChange::Closed(pid) => {
                    self.apps.retain(|(p, _)| *p != pid);
                    self.mix.remove(pid);
                }
            }
        }
        drain_stream(&self.pc, &mut self.mix.pc)?;
        for ((_, client), (_, app)) in self.apps.iter().zip(&mut self.mix.excluded) {
            drain_stream(client, &mut app.stream)?;
        }
        self.mix.pump(&mut self.queue);
        if Instant::now() < self.ready_at {
            self.queue.clear();
        }
        Ok(())
    }
}

/// Follows the excluded apps' audio sessions and opens their captures. It has its own thread
/// because listing processes and opening a capture can take longer than the capture buffer holds.
struct AppWatcher {
    managers: Vec<(String, IAudioSessionManager2)>,
    notification: IAudioSessionNotification,
    wake: Arc<Event>,
    pending_pids: Arc<Mutex<Vec<u32>>>,
    held_sessions: Arc<Mutex<Vec<HeldSession>>>,
    excluded_names: Vec<String>,
    extra_excluded_roots: Vec<u32>,
    open: Vec<u32>,
    /// Pids whose capture failed to open: retried, but reported once.
    failed: HashSet<u32>,
}

// WASAPI session managers are free-threaded; both threads that touch them run in MTA.
unsafe impl Send for AppWatcher {}

impl Drop for AppWatcher {
    fn drop(&mut self) {
        for (_, manager) in &self.managers {
            unsafe {
                let _ = manager.UnregisterSessionNotification(&self.notification);
            }
        }
        self.held_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl AppWatcher {
    fn new(
        managers: Vec<(String, IAudioSessionManager2)>,
        wake: Arc<Event>,
        excluded_names: Vec<String>,
        extra_excluded_roots: Vec<u32>,
    ) -> Result<Self> {
        let pending_pids = Arc::new(Mutex::new(Vec::new()));
        let held_sessions = Arc::new(Mutex::new(Vec::new()));
        let notification: IAudioSessionNotification = SessionNotification {
            event: wake.clone(),
            pending_pids: pending_pids.clone(),
            held_sessions: held_sessions.clone(),
        }
        .into();
        register_session_notifications(&managers, &notification)?;
        Ok(Self {
            managers,
            notification,
            wake,
            pending_pids,
            held_sessions,
            excluded_names,
            extra_excluded_roots,
            open: Vec::new(),
            failed: HashSet::new(),
        })
    }

    fn run(mut self, changes: Sender<AppChange>, stop: Arc<AtomicBool>) {
        crate::prio::below_normal("Audio");
        let _com = ComGuard::init();
        'watch: loop {
            unsafe {
                let _ = WaitForSingleObject(self.wake.0, SESSION_REFRESH_MS);
            }
            if stop.load(Acquire) {
                break;
            }
            // A failure only delays noticing new calls: the PC audio does not depend on it.
            match self.refresh() {
                Ok(list) => {
                    for change in list {
                        if changes.send(change).is_err() {
                            break 'watch;
                        }
                    }
                }
                Err(e) => eprintln!("[audio] lista de apps pendente: {e:#}"),
            }
        }
        drop(self); // before `_com`
    }

    fn sync_managers(&mut self) -> Result<bool> {
        let wanted = active_render_managers()?;
        let current_ids: Vec<String> = self.managers.iter().map(|(id, _)| id.clone()).collect();
        let wanted_ids: Vec<String> = wanted.iter().map(|(id, _)| id.clone()).collect();
        if !endpoint_set_changed(&current_ids, &wanted_ids) {
            return Ok(false);
        }
        let existing: HashMap<String, IAudioSessionManager2> = self
            .managers
            .iter()
            .map(|(id, manager)| (id.clone(), manager.clone()))
            .collect();
        let mut next = Vec::with_capacity(wanted.len());
        let mut newly_registered: Vec<IAudioSessionManager2> = Vec::new();
        for (id, wanted_manager) in wanted {
            if let Some(current) = existing.get(&id) {
                next.push((id, current.clone()));
                continue;
            }
            if let Err(err) =
                unsafe { wanted_manager.RegisterSessionNotification(&self.notification) }
            {
                for manager in &newly_registered {
                    unsafe {
                        let _ = manager.UnregisterSessionNotification(&self.notification);
                    }
                }
                return Err(err.into());
            }
            newly_registered.push(wanted_manager.clone());
            next.push((id, wanted_manager));
        }
        let retained: HashSet<&str> = next.iter().map(|(id, _)| id.as_str()).collect();
        for (id, manager) in &self.managers {
            if !retained.contains(id.as_str()) {
                unsafe {
                    let _ = manager.UnregisterSessionNotification(&self.notification);
                }
            }
        }
        self.managers = next;
        Ok(true)
    }

    fn refresh(&mut self) -> Result<Vec<AppChange>> {
        let endpoints_synced = self.sync_managers()?;
        let pending = take_pending_pids(&self.pending_pids);
        let ps = process_snapshot_for_refresh(processes, &pending, endpoints_synced);
        let own = std::process::id();
        if !process_snapshot_usable(&ps, own) {
            return Ok(Vec::new());
        }
        let alive: HashSet<u32> = ps.iter().map(|(pid, _, _)| *pid).collect();
        let cache = std::cell::RefCell::new(HashMap::new());
        let birth_cached = |pid| *cache.borrow_mut().entry(pid).or_insert_with(|| birth(pid));
        let EndpointEnumeration {
            observed: enumerated,
            failed,
            fatal,
        } = enumerate_endpoint_sessions(&self.managers, |manager| {
            // Paused ones too, so a call is already being subtracted when it starts to talk.
            Ok(
                enumerate_sessions(manager, |state| state != AudioSessionStateExpired)?
                    .into_iter()
                    .map(|(pid, _)| pid)
                    .collect(),
            )
        });
        if !failed.is_empty() {
            let failed: HashSet<usize> = failed.into_iter().collect();
            let old = std::mem::take(&mut self.managers);
            for (idx, (id, manager)) in old.into_iter().enumerate() {
                if failed.contains(&idx) {
                    unsafe {
                        let _ = manager.UnregisterSessionNotification(&self.notification);
                    }
                    eprintln!("[audio] saída {id} descartada para re-sincronizar no próximo ciclo");
                } else {
                    self.managers.push((id, manager));
                }
            }
        }
        if let Some(err) = fatal {
            return Err(err);
        }
        let held_open = take_open_held_session_pids(&self.held_sessions, &alive);
        let observed = merge_session_observations(enumerated, pending, held_open);
        let desired = plan_subtract_targets(
            &ps,
            &birth_cached,
            own,
            &self.excluded_names,
            &self.extra_excluded_roots,
            &observed,
        );
        let (to_open, to_close) = reconcile_clients(&self.open, &desired);
        self.failed.retain(|pid| desired.contains(pid));
        self.open.retain(|pid| !to_close.contains(pid));
        let mut changes: Vec<AppChange> = to_close.into_iter().map(AppChange::Closed).collect();
        for pid in to_open {
            let opened = open_tree_client(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)
                .and_then(|(audio, event)| Client::start(audio, event));
            match opened {
                Ok(client) => {
                    self.failed.remove(&pid);
                    self.open.push(pid);
                    changes.push(AppChange::Opened(pid, client));
                }
                Err(e) => {
                    if self.failed.insert(pid) {
                        eprintln!("[audio] app excluído {pid} não pôde ser retirado: {e:#}");
                    }
                }
            }
        }
        Ok(changes)
    }
}

struct AudioEngine {
    hub: Arc<Hub>,
    stop: Arc<AtomicBool>,
    legacy: Arc<AtomicBool>,
    meter: Arc<SoundMeter>,
    enc: rusty_opus::OpusEncoder,
    rtp: u64,
    frame: Vec<f32>,
    packet: Vec<u8>,
    mode: AudioMode,
    state: CaptureState,
    rtp_anchor: Instant,
    reconnect: Option<ReconnectState>,
    cmd_rx: Receiver<ModeRequest>,
}

fn audio_thread(
    initial_mode: AudioMode,
    cmd_rx: Receiver<ModeRequest>,
    hub: Arc<Hub>,
    stop: Arc<AtomicBool>,
    legacy: Arc<AtomicBool>,
    meter: Arc<SoundMeter>,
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
        meter,
        enc,
        rtp: 0,
        frame: vec![0f32; FRAME * 2],
        packet: vec![0u8; 4000],
        mode: AudioMode::Off,
        state: CaptureState::Off,
        rtp_anchor: Instant::now() + FRAME_MS,
        reconnect: None,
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
        let (result, retired) = self.apply_mode_gated(mode, None);
        drop(retired);
        result
    }

    fn apply_mode_gated(
        &mut self,
        mode: AudioMode,
        gate: Option<&ReconfigureGate>,
    ) -> (Result<()>, Option<CaptureState>) {
        if let Err(e) = validate_mode(&mode) {
            if gate.is_some_and(|gate| !gate.try_commit()) {
                return (Err(anyhow!("reconfiguração cancelada")), None);
            }
            return (Err(e), None);
        }
        if gate.is_some_and(ReconfigureGate::is_cancelled) {
            return (Err(anyhow!("reconfiguração cancelada")), None);
        }
        if self.legacy.load(Relaxed) {
            let outcome = commit_capture_state(
                &mut self.state,
                &mut self.mode,
                CaptureState::Legacy,
                mode,
                gate,
            );
            if outcome.committed {
                return (Ok(()), outcome.retired);
            }
            return (Err(anyhow!("reconfiguração cancelada")), outcome.retired);
        }
        match build_state(&mode) {
            Ok(state) => {
                let outcome =
                    commit_capture_state(&mut self.state, &mut self.mode, state, mode, gate);
                if outcome.committed {
                    (Ok(()), outcome.retired)
                } else {
                    (Err(anyhow!("reconfiguração cancelada")), outcome.retired)
                }
            }
            Err(e) if is_legacy_error(&e) => {
                let outcome = commit_capture_state(
                    &mut self.state,
                    &mut self.mode,
                    CaptureState::Legacy,
                    mode,
                    gate,
                );
                if outcome.committed {
                    self.legacy.store(true, Release);
                    (Ok(()), outcome.retired)
                } else {
                    (Err(anyhow!("reconfiguração cancelada")), outcome.retired)
                }
            }
            Err(e) => {
                if gate.is_some_and(|gate| !gate.try_commit()) {
                    return (Err(anyhow!("reconfiguração cancelada")), None);
                }
                (Err(e), None)
            }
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
                self.legacy.store(true, Release);
                self.state = CaptureState::Legacy;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn enter_reconnect(&mut self) {
        self.state = CaptureState::Off;
        self.reconnect = Some(ReconnectState::new(Instant::now()));
    }

    fn sync_rtp_clock(&mut self, now: Instant) -> u64 {
        let pending = match &self.state {
            CaptureState::Static { queues, .. } => queued_pcm_frames(queues),
            CaptureState::Dynamic(dynamic) => {
                queued_pcm_frames(std::slice::from_ref(&dynamic.queue))
            }
            _ => 0,
        };
        align_rtp_clock_with_pending(&mut self.rtp, &mut self.rtp_anchor, now, pending)
    }

    fn run(&mut self) -> Result<()> {
        self.rtp_anchor = Instant::now() + FRAME_MS;
        while !self.stop.load(Relaxed) {
            while let Ok(req) = self.cmd_rx.try_recv() {
                let ModeRequest { mode, reply, gate } = req;
                let (result, retired) = self.apply_mode_gated(mode, Some(&gate));
                if result.is_ok() {
                    self.reconnect = None;
                }
                self.sync_rtp_clock(Instant::now());
                reply_then_drop(reply, result, retired);
            }
            if matches!(self.state, CaptureState::Legacy) {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }

            let now = Instant::now();
            let reconnect_due = self.reconnect.as_ref().is_some_and(|r| r.is_due(now));
            if reconnect_due {
                let result = self.rebuild_current();
                self.sync_rtp_clock(Instant::now());
                match result {
                    Ok(()) => {
                        self.reconnect = None;
                    }
                    Err(e) if is_legacy_error(&e) => {
                        self.legacy.store(true, Release);
                        self.state = CaptureState::Legacy;
                        self.reconnect = None;
                    }
                    Err(e) => {
                        eprintln!("[audio] reconexão pendente: {e:#}");
                        let now = Instant::now();
                        if let Some(reconnect) = self.reconnect.as_mut() {
                            reconnect.on_failure(now);
                        }
                    }
                }
                if matches!(self.state, CaptureState::Legacy) {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            }

            if let Err(e) = self.wait_and_drain() {
                if is_legacy_error(&e) {
                    self.legacy.store(true, Release);
                    self.state = CaptureState::Legacy;
                    continue;
                }
                // Any other failure too: giving up here would mute the rest of the stream.
                eprintln!("[audio] captura interrompida, reconectando: {e:#}");
                self.enter_reconnect();
                self.sync_rtp_clock(Instant::now());
                continue;
            }
            self.pump()?;
        }
        Ok(())
    }

    fn wait_and_drain(&mut self) -> Result<()> {
        let handles: Vec<HANDLE> = match &self.state {
            CaptureState::Static { clients, .. } => clients.iter().map(|c| c.event.0).collect(),
            // The excluded apps' packets are only needed along with the PC's.
            CaptureState::Dynamic(dynamic) => vec![dynamic.pc.event.0],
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
            CaptureState::Dynamic(dynamic) => dynamic.drain()?,
            _ => {}
        }
        Ok(())
    }

    fn pump(&mut self) -> Result<()> {
        self.sync_rtp_clock(Instant::now());
        let has_peers = self.hub.len() > 0;
        let mut empty = Vec::new();
        let AudioEngine {
            hub,
            enc,
            rtp,
            frame,
            packet,
            rtp_anchor,
            state,
            meter,
            ..
        } = self;
        let queues: &mut [Vec<f32>] = match state {
            CaptureState::Static { queues, .. } => queues,
            CaptureState::Dynamic(dynamic) => std::slice::from_mut(&mut dynamic.queue),
            CaptureState::Off => &mut empty,
            CaptureState::Legacy => return Ok(()),
        };
        pump_audio(queues, enc, hub, rtp, frame, packet, rtp_anchor, has_peers)?;
        // The last mixed frame: sampled every pump, silence included.
        meter.note(frame);
        Ok(())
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
    each_packet(client, |_, frames, samples| match samples {
        Some(samples) => pcm.extend_from_slice(samples),
        None => pcm.extend(std::iter::repeat_n(0.0, frames * 2)),
    })
}

fn drain_stream(client: &Client, stream: &mut Stream) -> Result<()> {
    each_packet(client, |time, frames, samples| {
        stream.push(time, frames, samples)
    })
}

/// Hands every waiting packet over as (timestamp, frames, samples or silence).
fn each_packet(client: &Client, mut take: impl FnMut(u64, usize, Option<&[f32]>)) -> Result<()> {
    unsafe {
        loop {
            let n = client.capture.GetNextPacketSize()?;
            if n == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut time = 0u64;
            client
                .capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut time))?;
            let samples = frames as usize * 2;
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
            take(
                time,
                frames as usize,
                (!silent).then(|| std::slice::from_raw_parts(data as *const f32, samples)),
            );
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
    rtp_anchor: &mut Instant,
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
        *rtp_anchor = now + FRAME_MS;
    } else if now >= *rtp_anchor {
        // Loopback delivers nothing while nothing plays: keep audio RTP advancing at real-time 20 ms
        // (and drain any partial multi-app cushion without stalling).
        while now >= *rtp_anchor {
            mix_frame(qs, frame);
            if has_peers {
                let len = enc
                    .encode(frame, FRAME, packet)
                    .map_err(|e| anyhow!("opus: {e:?}"))?;
                hub.send_audio(&packet[..len], *rtp);
            }
            *rtp += FRAME as u64;
            *rtp_anchor += FRAME_MS;
            // If we woke up after a long sleep, don't burst more than 3 frames.
            if now.saturating_duration_since(*rtp_anchor) > Duration::from_millis(60) {
                *rtp_anchor = now + FRAME_MS;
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
struct SessionNotification {
    event: Arc<Event>,
    pending_pids: Arc<Mutex<Vec<u32>>>,
    held_sessions: Arc<Mutex<Vec<HeldSession>>>,
}

impl IAudioSessionNotification_Impl for SessionNotification_Impl {
    fn OnSessionCreated(
        &self,
        new_session: windows_core::Ref<IAudioSessionControl>,
    ) -> windows::core::Result<()> {
        let pid = unsafe {
            new_session
                .as_ref()
                .and_then(|ctrl| ctrl.cast::<IAudioSessionControl2>().ok())
                .and_then(|ctrl| ctrl.GetProcessId().ok())
        };
        if let Some(pid) = pid
            && pid != 0
        {
            enqueue_pending_pid(&self.pending_pids, pid);
            if let Some(control) = new_session.as_ref() {
                self.held_sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(HeldSession {
                        pid,
                        control: control.clone(),
                    });
            }
        }
        unsafe { SetEvent(self.event.0) }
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

fn active_render_managers() -> Result<Vec<(String, IAudioSessionManager2)>> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let all = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let count = all.GetCount()?;
        let mut out = Vec::new();
        for i in 0..count {
            let Ok(dev) = all.Item(i) else {
                continue;
            };
            let Ok(id) = dev.GetId() else {
                continue;
            };
            let id_s = match id.to_string() {
                Ok(id_s) => id_s,
                Err(_) => {
                    windows::Win32::System::Com::CoTaskMemFree(Some(id.0 as _));
                    continue;
                }
            };
            windows::Win32::System::Com::CoTaskMemFree(Some(id.0 as _));
            let manager: IAudioSessionManager2 = match dev.Activate(CLSCTX_ALL, None) {
                Ok(manager) => manager,
                Err(_) => continue,
            };
            out.push((id_s, manager));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
}

fn register_session_notifications(
    managers: &[(String, IAudioSessionManager2)],
    notification: &IAudioSessionNotification,
) -> Result<()> {
    for (registered, (_, manager)) in managers.iter().enumerate() {
        if let Err(err) = unsafe { manager.RegisterSessionNotification(notification) } {
            for (_, old) in &managers[..registered] {
                unsafe {
                    let _ = old.UnregisterSessionNotification(notification);
                }
            }
            return Err(err.into());
        }
    }
    Ok(())
}

fn enumerate_active_sessions(manager: &IAudioSessionManager2) -> Result<Vec<(u32, f32)>> {
    enumerate_sessions(manager, |state| state == AudioSessionStateActive)
}

/// Sessions whose state `keep` accepts, as (pid, peak).
fn enumerate_sessions(
    manager: &IAudioSessionManager2,
    keep: fn(AudioSessionState) -> bool,
) -> Result<Vec<(u32, f32)>> {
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
            if !keep(state) {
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

/// Apps playing audio on active render endpoints: (exe name, peak 0..1), aggregated by
/// executable keeping the largest peak.
#[allow(dead_code)]
pub fn active_audio_sessions() -> Vec<(String, f32)> {
    let _com = ComGuard::init();
    (|| -> Result<Vec<(String, f32)>> {
        let endpoints = endpoints_with_default(active_render_managers, session_manager)?;
        let names: HashMap<u32, String> = processes()
            .into_iter()
            .map(|(pid, _, name)| (pid, name))
            .collect();
        Ok(active_audio_sessions_from(
            &endpoints,
            &names,
            enumerate_active_sessions,
        ))
    })()
    .unwrap_or_default()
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

/// Everything the PC plays, except our own process tree.
fn open_pc_client() -> Result<Client> {
    let (audio, event) = open_tree_client(
        std::process::id(),
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    )?;
    Client::start(audio, event)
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
    fn only_excluded_sessions_are_subtracted_and_nested_ones_once() {
        let ps = [
            proc(10, 0, "instscreen.exe"),
            proc(11, 10, "instscreen_helper.exe"),
            proc(20, 0, "game.exe"),
            proc(21, 20, "game_child.exe"),
            proc(30, 0, "Discord.exe"),
            proc(31, 30, "Discord Helper.exe"),
            proc(40, 0, "Zoom.exe"),
        ];
        let birth = |pid: u32| Some(u64::from(pid));
        let excluded = names(&["discord", "ZOOM.EXE"]);
        let plan =
            |sessions: &[u32]| plan_subtract_targets(&ps, &birth, 10, &excluded, &[], sessions);
        assert_eq!(
            plan(&[10, 11, 20, 21, 30, 31, 40]),
            vec![30, 40],
            "o jogo e a árvore própria ficam; o filho do Discord já vai com ele"
        );
        assert_eq!(plan(&[31]), vec![31], "um filho sozinho é o próprio alvo");
        assert!(plan(&[10, 11, 20, 21]).is_empty());
        assert_eq!(
            plan_subtract_targets(&ps, &birth, 10, &[], &[30], &[20, 30, 40]),
            vec![30],
            "a raiz excluída por pid segue a mesma regra"
        );
    }

    #[test]
    fn game_opened_through_discord_and_steam_is_never_subtracted() {
        let ps = [
            proc(1, 0, "instscreen.exe"),
            proc(20, 0, "Discord.exe"),
            proc(21, 20, "Discord Helper.exe"),
            proc(30, 20, "steam.exe"),
            proc(40, 30, "MonsterHunterWilds.exe"),
        ];
        let birth = |pid: u32| Some(u64::from(pid));
        let excluded = default_call_apps();
        assert_eq!(
            plan_subtract_targets(&ps, &birth, 1, &excluded, &[], &[21, 40]),
            vec![21]
        );
        assert!(
            plan_subtract_targets(&ps, &birth, 1, &excluded, &[], &[20, 40]).is_empty(),
            "a captura do 20 levaria o jogo junto"
        );
        assert_eq!(
            plan_subtract_targets(&ps, &birth, 1, &names(&["steam"]), &[], &[40]),
            vec![40],
            "excluir a Steam continua excluindo os jogos dela"
        );
    }

    #[test]
    fn adopted_children_and_our_own_process_are_not_subtracted() {
        let excluded = names(&["Discord"]);
        // 61 is recorded under Discord 60 but was born before it: adopted, not Discord's.
        let ps = [
            proc(999, 0, "instscreen.exe"),
            proc(60, 0, "Discord.exe"),
            proc(61, 60, "game.exe"),
        ];
        let birth = |pid: u32| {
            Some(
                [(999, 50), (60, 500), (61, 100)]
                    .iter()
                    .find(|p| p.0 == pid)?
                    .1,
            )
        };
        assert!(
            plan_subtract_targets(&ps, &birth, 999, &excluded, &[], &[60, 61]).is_empty(),
            "o Windows levaria o jogo adotado junto com o Discord"
        );
        assert_eq!(
            plan_subtract_targets(&ps, &birth, 999, &excluded, &[], &[60]),
            vec![60]
        );
        // An invite link clicked in Discord opens us under it.
        let ps = [
            proc(60, 0, "Discord.exe"),
            proc(62, 60, "Discord.exe"),
            proc(999, 60, "instscreen.exe"),
        ];
        let birth = |pid: u32| Some(u64::from(pid));
        assert_eq!(
            plan_subtract_targets(&ps, &birth, 999, &excluded, &[], &[60, 62, 999]),
            vec![62]
        );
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

    #[test]
    fn planning_fails_closed_when_process_snapshot_lacks_own_pid() {
        let birth = |_pid: u32| Some(1);
        let empty: Vec<(u32, u32, String)> = Vec::new();
        let partial = [proc(20, 0, "game.exe")];
        assert!(!process_snapshot_usable(&empty, 10));
        assert!(!process_snapshot_usable(&partial, 10));
        assert!(app_pids_excluding_own(&empty, &birth, 10, &[20]).is_empty());
        assert!(app_pids_excluding_own(&partial, &birth, 10, &[20]).is_empty());
        assert!(
            plan_subtract_targets(&partial, &birth, 10, &names(&["game"]), &[], &[20]).is_empty()
        );

        let ok = [proc(10, 0, "instscreen.exe"), proc(20, 0, "game.exe")];
        assert!(process_snapshot_usable(&ok, 10));
        assert_eq!(app_pids_excluding_own(&ok, &birth, 10, &[20]), vec![20]);
        assert_eq!(
            plan_subtract_targets(&ok, &birth, 10, &names(&["game"]), &[], &[20]),
            vec![20]
        );
    }

    #[test]
    fn callback_pending_pids_are_queued_and_merged_into_refresh_observation() {
        let pending = Mutex::new(Vec::new());
        enqueue_pending_pid(&pending, 0);
        enqueue_pending_pid(&pending, 77);
        enqueue_pending_pid(&pending, 42);
        enqueue_pending_pid(&pending, 42);
        let queued = take_pending_pids(&pending);
        assert_eq!(queued, vec![77, 42, 42]);
        assert!(take_pending_pids(&pending).is_empty());

        let observed = merge_observed_pids(vec![20, 42], queued);
        assert_eq!(observed, vec![20, 42, 77]);
    }

    #[test]
    fn endpoint_set_change_requests_manager_reload() {
        let current = names(&["endpoint-a", "endpoint-b"]);
        assert!(!endpoint_set_changed(
            &current,
            &names(&["endpoint-b", "endpoint-a"])
        ));
        assert!(!endpoint_set_changed(
            &names(&["a", "a", "b"]),
            &names(&["b", "a"])
        ));
        assert!(endpoint_set_changed(
            &current,
            &names(&["endpoint-a", "endpoint-c"])
        ));
        assert!(endpoint_set_changed(&current, &names(&["endpoint-a"])));
        assert!(endpoint_set_changed(
            &current,
            &names(&["endpoint-a", "endpoint-b", "endpoint-c"])
        ));
    }

    #[test]
    fn rtp_anchor_skips_elapsed_20ms_frames_without_burst() {
        assert_eq!(frames_for_elapsed(Duration::from_millis(19)), 0);
        assert_eq!(frames_for_elapsed(Duration::from_millis(20)), 1);
        assert_eq!(frames_for_elapsed(Duration::from_millis(1050)), 52);

        let base = Instant::now();
        let mut rtp = 10 * FRAME as u64;
        let mut anchor = base + FRAME_MS;
        let now = base + Duration::from_millis(1020);
        let frames = align_rtp_clock(&mut rtp, &mut anchor, now);
        assert_eq!(frames, 50);
        assert_eq!(rtp, 60 * FRAME as u64);
        assert_eq!(anchor, now);
        assert!(
            now.saturating_duration_since(anchor) < FRAME_MS,
            "after catch-up at most one 20 ms frame is due, so no packet burst"
        );
        assert_eq!(align_rtp_clock(&mut rtp, &mut anchor, now), 0);

        let next = base + Duration::from_millis(1040);
        assert_eq!(align_rtp_clock(&mut rtp, &mut anchor, next), 1);
        assert_eq!(rtp, 61 * FRAME as u64);
    }

    #[test]
    fn cancelled_reconfigure_is_ignored_before_and_during_apply() {
        let never = AtomicBool::new(false);
        let already_cancelled = AtomicBool::new(true);
        assert!(cancelled_request(Some(&already_cancelled)));
        assert!(!cancelled_request(Some(&never)));
        assert!(!cancelled_request(None));

        let mut state = CaptureState::Off;
        let mut mode = AudioMode::System;
        assert!(!commit_mode_pair(
            &mut state,
            &mut mode,
            CaptureState::Legacy,
            AudioMode::Off,
            Some(&already_cancelled),
        ));
        assert!(matches!(state, CaptureState::Off));
        assert_eq!(mode, AudioMode::System);

        never.store(true, Release);
        assert!(!commit_mode_pair(
            &mut state,
            &mut mode,
            CaptureState::Legacy,
            AudioMode::Off,
            Some(&never),
        ));
        assert!(matches!(state, CaptureState::Off));
        assert_eq!(mode, AudioMode::System);

        let accepted = AtomicBool::new(false);
        assert!(commit_mode_pair(
            &mut state,
            &mut mode,
            CaptureState::Legacy,
            AudioMode::Off,
            Some(&accepted),
        ));
        assert!(matches!(state, CaptureState::Legacy));
        assert_eq!(mode, AudioMode::Off);
    }

    #[test]
    fn reconnect_backoff_is_bounded_and_retries_after_failures() {
        assert_eq!(next_reconnect_backoff_ms(RECONNECT_MIN_MS), 500);
        assert_eq!(next_reconnect_backoff_ms(500), RECONNECT_MAX_MS);
        assert_eq!(
            next_reconnect_backoff_ms(RECONNECT_MAX_MS),
            RECONNECT_MAX_MS
        );

        let base = Instant::now();
        let mut reconnecting = ReconnectState::new(base);
        assert!(!reconnecting.is_due(base + Duration::from_millis(249)));
        assert!(reconnecting.is_due(base + Duration::from_millis(250)));
        reconnecting.on_failure(base + Duration::from_millis(250));
        assert!(!reconnecting.is_due(base + Duration::from_millis(749)));
        assert!(reconnecting.is_due(base + Duration::from_millis(750)));
        reconnecting.on_failure(base + Duration::from_millis(750));
        assert!(!reconnecting.is_due(base + Duration::from_millis(1749)));
        assert!(reconnecting.is_due(base + Duration::from_millis(1750)));
        reconnecting.on_failure(base + Duration::from_millis(1750));
        assert!(!reconnecting.is_due(base + Duration::from_millis(2749)));
        assert!(reconnecting.is_due(base + Duration::from_millis(2750)));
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

#[cfg(test)]
mod lote1_regression_tests {
    use super::*;

    fn proc(pid: u32, parent: u32, exe: &str) -> (u32, u32, String) {
        (pid, parent, exe.to_string())
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    struct SlowDrop {
        started: Sender<()>,
        release: Receiver<()>,
    }

    impl Drop for SlowDrop {
        fn drop(&mut self) {
            let _ = self.started.send(());
            let _ = self.release.recv_timeout(Duration::from_millis(300));
        }
    }

    #[test]
    fn reconfigure_cancelled_before_commit_does_not_apply_filter_or_legacy() {
        let gate = ReconfigureGate::new();
        assert!(gate.try_cancel());
        let mut state = CaptureState::Off;
        let mut mode = AudioMode::System;
        let result = commit_capture_state(
            &mut state,
            &mut mode,
            CaptureState::Legacy,
            AudioMode::Off,
            Some(&gate),
        );
        assert!(
            !result.committed,
            "worker must be rejected after caller cancelled"
        );
        assert!(
            matches!(state, CaptureState::Off),
            "new filter or legacy fallback must not be applied"
        );
        assert_eq!(mode, AudioMode::System);
        assert!(
            !gate.try_commit(),
            "worker cannot commit once caller cancelled"
        );

        let accepted = ReconfigureGate::new();
        let previous = commit_capture_state(
            &mut state,
            &mut mode,
            CaptureState::Legacy,
            AudioMode::Off,
            Some(&accepted),
        );
        assert!(previous.committed, "pending request commits");
        assert!(matches!(previous.retired, Some(CaptureState::Off)));
        assert!(matches!(state, CaptureState::Legacy));
        assert_eq!(mode, AudioMode::Off);
    }

    #[test]
    fn reconfigure_timeout_after_commit_waits_for_real_result() {
        let gate = Arc::new(ReconfigureGate::new());
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<()>>(1);
        let (committed_tx, committed_rx) = mpsc::channel();
        let worker_gate = gate.clone();
        let worker = std::thread::spawn(move || {
            assert!(worker_gate.try_commit());
            committed_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(120));
            reply_tx.send(Ok(())).unwrap();
        });
        committed_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let result = await_reconfigure_reply(&reply_rx, &gate, Duration::from_millis(20));
        assert!(
            result.is_ok(),
            "committed request must return its real result instead of timeout: {result:?}"
        );
        worker.join().unwrap();
    }

    #[test]
    fn reconfigure_reply_arrives_before_slow_previous_state_drop() {
        let gate = Arc::new(ReconfigureGate::new());
        assert!(gate.try_commit());
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<()>>(1);
        let (drop_started_tx, drop_started_rx) = mpsc::channel();
        let (drop_release_tx, drop_release_rx) = mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            reply_then_drop(
                reply_tx,
                Ok(()),
                Some(SlowDrop {
                    started: drop_started_tx,
                    release: drop_release_rx,
                }),
            );
        });
        drop_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("slow previous state drop should start");
        let started = Instant::now();
        let result = await_reconfigure_reply(&reply_rx, &gate, Duration::from_millis(50));
        let elapsed = started.elapsed();
        assert!(
            result.is_ok(),
            "worker already committed; caller must receive confirmation, not timeout: {result:?}"
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "reply must not wait for slow previous-state drop: {elapsed:?}"
        );
        let _ = drop_release_tx.send(());
        worker.join().unwrap();
    }

    #[test]
    fn refresh_snapshot_retakes_when_notified_child_missing_from_first_snapshot() {
        let stale = vec![proc(10, 0, "instscreen.exe"), proc(20, 0, "game.exe")];
        let fresh = vec![
            proc(10, 0, "instscreen.exe"),
            proc(20, 0, "game.exe"),
            proc(30, 20, "Discord.exe"),
        ];
        let mut calls = 0usize;
        let pending = vec![30u32];
        let ps = process_snapshot_for_refresh(
            || {
                calls += 1;
                if calls == 1 {
                    stale.clone()
                } else {
                    fresh.clone()
                }
            },
            &pending,
            false,
        );
        assert!(
            calls >= 2,
            "missing notified pid must force a fresh process snapshot"
        );
        assert_eq!(ps, fresh);
        let birth = |pid: u32| -> Option<u64> {
            match pid {
                10 => Some(50),
                20 => Some(100),
                30 => Some(200),
                _ => None,
            }
        };
        let observed = merge_observed_pids(vec![20], pending);
        assert_eq!(
            plan_subtract_targets(&ps, &birth, 10, &names(&["Discord"]), &[], &observed),
            vec![30],
            "a newly notified Discord child must be subtracted, not its parent game"
        );
    }

    #[test]
    fn refresh_snapshot_retakes_after_endpoint_resync() {
        let mut calls = 0usize;
        let ps = process_snapshot_for_refresh(
            || {
                calls += 1;
                vec![proc(10 + calls as u32, 0, "instscreen.exe")]
            },
            &[],
            true,
        );
        assert!(calls >= 2, "endpoint resync must retake the snapshot");
        assert_eq!(ps[0].0, 12);
    }

    #[test]
    fn notified_session_stays_observed_while_open_even_if_the_enumerator_omits_it() {
        let alive: HashSet<u32> = [10, 20].into_iter().collect();
        let mut held = vec![(20, AudioSessionStateActive), (77, AudioSessionStateActive)];
        for state in [AudioSessionStateActive, AudioSessionStateInactive] {
            held[0].1 = state;
            let open = open_held_session_pids(&mut held, &alive, |s| s.0, |s| Some(s.1));
            assert_eq!(
                merge_session_observations(Vec::new(), Vec::new(), open),
                vec![20],
                "a paused call keeps being subtracted; a dead process does not"
            );
        }
        held[0].1 = AudioSessionStateExpired;
        assert!(open_held_session_pids(&mut held, &alive, |s| s.0, |s| Some(s.1)).is_empty());
        assert!(held.is_empty(), "an expired session is let go");
    }

    #[test]
    fn secondary_endpoint_enumeration_error_is_isolated_and_keeps_healthy_sessions() {
        let endpoints = vec![("primary".to_string(), 1u8), ("usb".to_string(), 2u8)];
        let result = enumerate_endpoint_sessions(&endpoints, |id| match *id {
            1 => Ok(vec![20]),
            _ => Err(windows::core::HRESULT(0x80004005u32 as i32)
                .ok()
                .unwrap_err()
                .into()),
        });
        assert_eq!(result.observed, vec![20]);
        assert_eq!(result.failed, vec![1]);
        assert!(
            result.fatal.is_none(),
            "secondary generic failure must not abort healthy endpoint capture"
        );

        let all_failed = enumerate_endpoint_sessions(&endpoints, |_| {
            Err(AUDCLNT_E_DEVICE_INVALIDATED.ok().unwrap_err().into())
        });
        assert!(all_failed.observed.is_empty());
        assert_eq!(all_failed.failed, vec![0, 1]);
        assert!(
            all_failed.fatal.is_some(),
            "no healthy output plus device invalidation stays fatal"
        );
    }
}

#[cfg(test)]
mod lote2_regression_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn pump_with_queued_pcm_after_pause_does_not_double_advance_rtp() {
        let need = FRAME * 2;
        let base = Instant::now();
        let mut rtp = 0u64;
        let mut anchor = base + FRAME_MS;
        let now = anchor + Duration::from_millis(100);
        let mut queues = vec![vec![0.25f32; need * 5]];
        align_rtp_clock_for_queues(&mut rtp, &mut anchor, now, &queues);
        assert_eq!(
            rtp, 0,
            "five queued frames cover the 100 ms pause; no silent interval may be skipped"
        );

        let hub = Hub::new(6000, 0, 0, Arc::new(|| {}));
        let mut enc =
            rusty_opus::OpusEncoder::new(RATE as i32, 2, rusty_opus::Application::Audio).unwrap();
        let mut frame = vec![0f32; need];
        let mut packet = vec![0u8; 4000];
        pump_audio(
            &mut queues,
            &mut enc,
            &hub,
            &mut rtp,
            &mut frame,
            &mut packet,
            &mut anchor,
            false,
        )
        .unwrap();
        assert_eq!(
            rtp,
            5 * FRAME as u64,
            "five queued frames must advance RTP exactly once each"
        );
        assert!(queues[0].is_empty());
    }

    #[test]
    fn active_audio_sessions_aggregates_all_outputs_isolating_failed_secondary() {
        let endpoints = vec![
            ("primary".to_string(), 1u8),
            ("broken".to_string(), 2u8),
            ("headset".to_string(), 3u8),
        ];
        let names: HashMap<u32, String> = [
            (10, "Game.exe".to_string()),
            (20, "Music.exe".to_string()),
            (30, "VOICE.exe".to_string()),
        ]
        .into_iter()
        .collect();
        let out = active_audio_sessions_from(&endpoints, &names, |id| match *id {
            1 => Ok(vec![(10, 0.2), (20, 0.5)]),
            2 => Err(anyhow!("secondary output enumeration failed")),
            3 => Ok(vec![(10, 0.8), (20, 0.4), (30, 0.7)]),
            _ => unreachable!(),
        });
        assert_eq!(
            out,
            vec![
                ("Game.exe".to_string(), 0.8),
                ("Music.exe".to_string(), 0.5),
                ("VOICE.exe".to_string(), 0.7),
            ],
            "all healthy outputs contribute, same app keeps max peak, failed output is skipped"
        );
    }

    #[test]
    fn active_session_endpoints_fall_back_to_default_output_when_collection_fails() {
        let failed = endpoints_with_default::<u8, _, _>(
            || Err(anyhow!("collection enumeration failed")),
            || Ok(7),
        )
        .unwrap();
        assert_eq!(failed, vec![("default".to_string(), 7)]);

        let empty = endpoints_with_default::<u8, _, _>(|| Ok(Vec::new()), || Ok(8)).unwrap();
        assert_eq!(empty, vec![("default".to_string(), 8)]);

        let healthy = endpoints_with_default::<u8, _, _>(
            || Ok(vec![("primary".to_string(), 1)]),
            || panic!("must not use default when active outputs were enumerated"),
        )
        .unwrap();
        assert_eq!(healthy, vec![("primary".to_string(), 1)]);
    }

    #[test]
    fn dynamic_startup_propagates_legacy_probe_failure_with_empty_sessions() {
        let code = 0x80004001u32 as i32;
        let result = DynamicCapture::new_with_startup(
            Vec::new(),
            Vec::new(),
            || Err(legacy_error(code)),
            || panic!("endpoint enumeration must not run after a failed legacy probe"),
        );
        let err = result
            .err()
            .expect("legacy Windows must fail dynamic startup when sessions are empty");
        assert!(
            is_legacy_error(&err),
            "dynamic startup must propagate the legacy loopback error: {err:#}"
        );
    }
}
