//! PipeWire plumbing shared by the Linux audio backends (playback, microphone, screen-share
//! capture, device and app enumeration).
//!
//! # Threads and lifecycle
//! Every PipeWire object (`MainLoopRc`, `ContextRc`, `CoreRc`, streams, proxies) is `!Send`, so
//! each backend owns one dedicated thread created by [`spawn_raw`] / [`spawn_loop`]. The thread
//! builds the main loop, context and core itself, attaches a `pipewire::channel` receiver whose
//! `Quit` command stops the loop, and registers a core `error` listener that also stops the loop
//! when the connection dies (so a daemon crash never leaves a thread hanging). Setup success or
//! failure travels back through a `sync_channel(1)` "ready" signal, so `start()` fails
//! synchronously like the WASAPI twin does; the wait is capped at [`READY_TIMEOUT`]. The body
//! closure keeps all PipeWire objects on its own stack, so they drop in reverse creation order
//! (links, listeners, streams, then core, context and loop) when the loop returns.
//! [`LoopHandle`]'s `Drop` sends `Quit` and joins.
//!
//! # Real-time safety
//! No stream uses `RT_PROCESS`: the `process` callbacks run on our own loop thread (lowered
//! priority via `prio::below_normal`), never on PipeWire's real-time data thread, so a slow
//! callback can at worst cause an xrun for our own stream. Even so, the callbacks follow RT
//! rules: no allocation (scratch buffers and frame pools are sized up front and clamped
//! instead of grown), no blocking (the mixer is taken with `try_lock` and silence is written on
//! contention; frames cross threads with `try_send` and are dropped and counted when full), no
//! I/O or logging.
//!
//! # One-shot queries
//! [`snapshot`] connects, does one registry round trip, collects nodes and ports and quits, with
//! a hard timeout; any failure yields an empty snapshot. It runs on the caller's thread and
//! never touches shared state.

use anyhow::{Result, anyhow, bail};
use pipewire as pw;
use pw::context::ContextRc;
use pw::core::CoreRc;
use pw::link::Link;
use pw::main_loop::MainLoopRc;
use pw::properties::properties;
use pw::registry::{GlobalObject, RegistryRc};
use pw::spa;
use pw::stream::{Stream, StreamFlags, StreamListener, StreamRc};
use pw::types::ObjectType;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS};
use spa::pod::serialize::PodSerializer;
use spa::pod::{Object, Pod, Value};
use spa::utils::Direction;
use spa::utils::dict::DictRef;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{
    AtomicU8, AtomicU32, AtomicU64,
    Ordering::{AcqRel, Acquire, Relaxed},
};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::media::frames::FrameSlicer;
use crate::media::pwmatch::{
    Chan, ClientProps, KnownNode, LinkEnd, NodeProps, Selector, merge_client_props, pair_ports,
    parse_channel, process_tree_pids, reconcile_links,
};

/// How long `start()` waits for the PipeWire thread to connect before giving up.
const READY_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a live selector update waits for the PipeWire loop to apply it.
const SELECTOR_TIMEOUT: Duration = Duration::from_secs(1);
/// Hard cap of a one-shot registry query.
const QUERY_TIMEOUT: Duration = Duration::from_millis(500);
/// Duration of one background peak-measurement window.
const PEAK_WINDOW: Duration = Duration::from_millis(120);
/// Minimum interval between background peak-measurement windows.
const PEAK_REFRESH: Duration = Duration::from_millis(750);
/// Sample rate of every instscreen stream.
pub(crate) const RATE: u32 = 48_000;

pub(crate) fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(pw::init);
}

/// Commands sent to a loop thread from the outside.
pub(crate) enum Cmd {
    Quit,
}

/// Handed to a loop body to signal "setup done" and enter the loop.
pub(crate) struct Runner<'a> {
    mainloop: &'a MainLoopRc,
    ready: SyncSender<Result<()>>,
}

impl Runner<'_> {
    /// Reports successful setup to `start()` and runs the loop until it is told to quit.
    pub(crate) fn run(self) {
        let _ = self.ready.send(Ok(()));
        self.mainloop.run();
    }
}

/// Spawns a thread with its own PipeWire main loop. `body` builds the streams and listeners,
/// then calls `runner.run()`; returning an `Err` before that fails `spawn_raw`. Returns the
/// join handle and the sender of the quit command.
pub(crate) fn spawn_raw<F>(
    name: &str,
    body: F,
) -> Result<(JoinHandle<()>, pw::channel::Sender<Cmd>)>
where
    F: FnOnce(&MainLoopRc, &CoreRc, Runner<'_>) -> Result<()> + Send + 'static,
{
    init();
    let (tx, rx) = pw::channel::channel::<Cmd>();
    let (ready_tx, ready_rx) = sync_channel::<Result<()>>(1);
    let label = name.to_string();
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            crate::prio::below_normal("Audio");
            if let Err(e) = run_thread(rx, ready_tx.clone(), body) {
                // Before `run()` this is the start failure; after it, a late error worth logging.
                let _ = ready_tx.try_send(Err(anyhow!("{e:#}")));
                eprintln!("[{label}] parou: {e:#}");
            }
        })?;
    match ready_rx.recv_timeout(READY_TIMEOUT) {
        Ok(Ok(())) => Ok((thread, tx)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(RecvTimeoutError::Timeout) => {
            // Detach: the thread quits as soon as it gets unstuck.
            let _ = tx.send(Cmd::Quit);
            bail!("o PipeWire não respondeu a tempo")
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = thread.join();
            bail!("thread de áudio morreu")
        }
    }
}

fn run_thread<F>(
    rx: pw::channel::Receiver<Cmd>,
    ready: SyncSender<Result<()>>,
    body: F,
) -> Result<()>
where
    F: FnOnce(&MainLoopRc, &CoreRc, Runner<'_>) -> Result<()>,
{
    let mainloop = MainLoopRc::new(None).map_err(|e| anyhow!("PipeWire: laço principal: {e}"))?;
    let context =
        ContextRc::new(&mainloop, None).map_err(|e| anyhow!("PipeWire: contexto: {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| anyhow!("PipeWire indisponível: {e}"))?;
    let ml = mainloop.clone();
    let _quit = rx.attach(mainloop.loop_(), move |cmd| match cmd {
        Cmd::Quit => ml.quit(),
    });
    let ml = mainloop.clone();
    let _core_err = core
        .add_listener_local()
        .error(move |id, _seq, res, msg| {
            eprintln!("[pw] erro do núcleo (id {id}, {res}): {msg}");
            if id == pw::core::PW_ID_CORE {
                ml.quit();
            }
        })
        .register();
    body(
        &mainloop,
        &core,
        Runner {
            mainloop: &mainloop,
            ready,
        },
    )
}

/// A running loop thread; dropping it quits the loop and joins the thread.
pub(crate) struct LoopHandle {
    tx: pw::channel::Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
}

impl LoopHandle {
    pub(crate) fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for LoopHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// [`spawn_raw`] with the quit/join lifecycle wrapped in a [`LoopHandle`].
pub(crate) fn spawn_loop<F>(name: &str, body: F) -> Result<LoopHandle>
where
    F: FnOnce(&MainLoopRc, &CoreRc, Runner<'_>) -> Result<()> + Send + 'static,
{
    let (thread, tx) = spawn_raw(name, body)?;
    Ok(LoopHandle {
        tx,
        thread: Some(thread),
    })
}

// ---------------------------------------------------------------------------------------------
// Registry: nodes, ports, one-shot snapshot
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub(crate) struct NodeInfo {
    pub id: u32,
    pub serial: Option<u64>,
    pub class: String,
    pub name: String,
    pub description: String,
    pub nick: String,
    pub props: NodeProps,
}

#[derive(Debug, Clone)]
pub(crate) struct PortInfo {
    pub id: u32,
    pub node: u32,
    pub out: bool,
    pub chan: Chan,
    pub monitor: bool,
}

pub(crate) struct ClientInfo {
    pub id: u32,
    pub props: ClientProps,
}

pub(crate) enum Global {
    Node(NodeInfo),
    Port(PortInfo),
    Client(ClientInfo),
}

/// Everything the registry told us in one round trip.
#[derive(Debug, Clone, Default)]
pub(crate) struct Snapshot {
    pub nodes: Vec<NodeInfo>,
    pub ports: Vec<PortInfo>,
}

pub(crate) const CLASS_APP_OUT: &str = "Stream/Output/Audio";

fn get(props: &DictRef, key: &str) -> String {
    props.get(key).unwrap_or_default().to_string()
}

pub(crate) fn parse_global(g: &GlobalObject<&DictRef>) -> Option<Global> {
    let props = g.props?;
    match g.type_ {
        ObjectType::Node => Some(Global::Node(NodeInfo {
            id: g.id,
            serial: props.get("object.serial").and_then(|s| s.parse().ok()),
            class: get(props, "media.class"),
            name: get(props, "node.name"),
            description: get(props, "node.description"),
            nick: get(props, "node.nick"),
            props: NodeProps {
                binary: get(props, "application.process.binary"),
                app_name: get(props, "application.name"),
                portal_app_id: get(props, "pipewire.access.portal.app_id"),
                pid: props
                    .get("application.process.id")
                    .and_then(|s| s.parse().ok()),
                node_name: get(props, "node.name"),
                client_id: props.get("client.id").and_then(|s| s.parse().ok()),
            },
        })),
        ObjectType::Port => Some(Global::Port(PortInfo {
            id: g.id,
            node: props.get("node.id")?.parse().ok()?,
            out: props.get("port.direction") == Some("out"),
            chan: parse_channel(props.get("audio.channel").unwrap_or_default()),
            monitor: props.get("port.monitor") == Some("true"),
        })),
        ObjectType::Client => Some(Global::Client(ClientInfo {
            id: g.id,
            props: ClientProps {
                binary: get(props, "application.process.binary"),
                app_name: get(props, "application.name"),
                portal_app_id: get(props, "pipewire.access.portal.app_id"),
                pid: props
                    .get("application.process.id")
                    .and_then(|s| s.parse().ok()),
            },
        })),
        _ => None,
    }
}

/// Connects, reads the registry once and returns nodes and ports; empty on any failure or after
/// [`QUERY_TIMEOUT`]. Safe to call from the UI thread.
pub(crate) fn snapshot() -> Snapshot {
    run_snapshot().unwrap_or_default()
}

fn run_snapshot() -> Result<Snapshot> {
    init();
    let mainloop = MainLoopRc::new(None).map_err(|e| anyhow!("{e}"))?;
    let context = ContextRc::new(&mainloop, None).map_err(|e| anyhow!("{e}"))?;
    let core = context.connect_rc(None).map_err(|e| anyhow!("{e}"))?;
    let registry = core.get_registry_rc().map_err(|e| anyhow!("{e}"))?;
    let snap: Rc<RefCell<Snapshot>> = Rc::default();
    let clients: Rc<RefCell<HashMap<u32, ClientProps>>> = Rc::default();
    let sink = snap.clone();
    let clients_sink = clients.clone();
    let _reg = registry
        .add_listener_local()
        .global(move |g| match parse_global(g) {
            Some(Global::Node(n)) => sink.borrow_mut().nodes.push(n),
            Some(Global::Port(p)) => sink.borrow_mut().ports.push(p),
            Some(Global::Client(c)) => {
                clients_sink.borrow_mut().insert(c.id, c.props);
            }
            None => {}
        })
        .register();
    let done = Rc::new(Cell::new(false));
    let pending = core.sync(0).map_err(|e| anyhow!("{e}"))?;
    let (ml, d) = (mainloop.clone(), done.clone());
    let ml_err = mainloop.clone();
    let _core_l = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                d.set(true);
                ml.quit();
            }
        })
        .error(move |id, _, _, _| {
            if id == pw::core::PW_ID_CORE {
                ml_err.quit();
            }
        })
        .register();
    let ml_t = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| ml_t.quit());
    let _ = timer.update_timer(Some(QUERY_TIMEOUT), None);
    mainloop.run();
    if !done.get() {
        bail!("PipeWire não respondeu");
    }
    let mut out = snap.borrow().clone();
    let clients = clients.borrow();
    for node in &mut out.nodes {
        let client = node.props.client_id.and_then(|id| clients.get(&id));
        merge_client_props(&mut node.props, client);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Stream helpers
// ---------------------------------------------------------------------------------------------

/// Serialized `EnumFormat` pod: F32LE 48 kHz with the given channel positions.
pub(crate) fn format_pod(positions: &[u32]) -> Result<Vec<u8>> {
    if positions.is_empty() || positions.len() > MAX_CHANNELS {
        bail!("número de canais inválido");
    }
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(positions.len() as u32);
    let mut pos = [0u32; MAX_CHANNELS];
    pos[..positions.len()].copy_from_slice(positions);
    info.set_position(pos);
    let obj = Value::Object(Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    });
    let (cursor, _) = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &obj)
        .map_err(|e| anyhow!("pod de formato: {e:?}"))?;
    Ok(cursor.into_inner())
}

/// Channel positions of an interleaved layout: mono, or front left/right.
pub(crate) fn positions(channels: u32) -> Vec<u32> {
    if channels == 1 {
        vec![spa::sys::SPA_AUDIO_CHANNEL_MONO]
    } else {
        vec![
            spa::sys::SPA_AUDIO_CHANNEL_FL,
            spa::sys::SPA_AUDIO_CHANNEL_FR,
        ]
    }
}

/// Connects `stream` with a fixed F32LE 48 kHz format.
pub(crate) fn connect_stream(
    stream: &Stream,
    direction: Direction,
    flags: StreamFlags,
    channels: u32,
) -> Result<()> {
    let bytes = format_pod(&positions(channels))?;
    let pod = Pod::from_bytes(&bytes).ok_or_else(|| anyhow!("pod de formato inválido"))?;
    stream
        .connect(direction, None, flags, &mut [pod])
        .map_err(|e| anyhow!("conectar o stream: {e}"))
}

/// Decodes little-endian f32 samples in segments of at most `scratch.len()` floats (rounded down
/// to a multiple of `multiple` so a segment never splits a sample frame) and hands each segment
/// to `f`. Allocation-free.
pub(crate) fn for_each_f32(
    bytes: &[u8],
    scratch: &mut [f32],
    multiple: usize,
    mut f: impl FnMut(&[f32]),
) {
    let multiple = multiple.max(1);
    let step = scratch.len() / multiple * multiple;
    if step == 0 {
        return;
    }
    for seg in bytes.chunks(step * 4) {
        let n = seg.len() / 4;
        for (d, s) in scratch[..n].iter_mut().zip(seg.as_chunks::<4>().0) {
            *d = f32::from_le_bytes(*s);
        }
        f(&scratch[..n]);
    }
}

// ---------------------------------------------------------------------------------------------
// Capture tap: capture stream -> exact frames over a bounded, pooled channel
// ---------------------------------------------------------------------------------------------

/// Frames in flight between the PipeWire thread and the consumer (also the pool size).
const POOL: usize = 8;
/// Floats decoded per `process` segment: one 8192-frame stereo quantum.
const SCRATCH: usize = 8192 * 2;

/// What a capture stream records and how it is wired.
pub(crate) struct CaptureSpec {
    /// Base of the unique `node.name`.
    pub node_name: &'static str,
    pub role: &'static str,
    /// Channels of the stream (1 = mono, 2 = stereo FL/FR).
    pub channels: u32,
    /// Sample frames per delivered frame (480 = 10 ms, 960 = 20 ms) and channels delivered.
    pub frame_samples: usize,
    pub out_channels: usize,
    /// `target.object` (a `node.name`); `None` = the default source.
    pub target: Option<String>,
    /// Capture what a sink plays (its monitor) instead of a microphone.
    pub capture_sink: bool,
    /// Link only the streams this selector accepts, by hand, instead of auto-connecting.
    pub link: Option<Selector>,
}

struct CapCtx {
    slicer: FrameSlicer,
    scratch: Vec<f32>,
    in_ch: usize,
    free: Receiver<Vec<f32>>,
    out: SyncSender<Vec<f32>>,
    dropped: Arc<AtomicU64>,
}

const SELECTOR_PENDING: u8 = 0;
const SELECTOR_APPLIED: u8 = 1;
const SELECTOR_CANCELLED: u8 = 2;

struct SelectorMsg {
    selector: Option<Selector>,
    state: Arc<AtomicU8>,
    done: SyncSender<Result<()>>,
}

/// Loop side: claim a pending command before applying it; a command cancelled by the caller
/// after its timeout is ignored.
fn apply_selector_command(
    state: &AtomicU8,
    selector: Option<Selector>,
    apply: impl FnOnce(Option<Selector>) -> Result<()>,
) -> Option<Result<()>> {
    if state
        .compare_exchange(SELECTOR_PENDING, SELECTOR_APPLIED, AcqRel, Acquire)
        .is_err()
    {
        return None;
    }
    Some(apply(selector))
}

/// Caller side: waits for the loop; on timeout attempts to cancel a still-pending command, or
/// waits for the real result if the loop already claimed it.
fn await_selector_result(
    done_rx: &Receiver<Result<()>>,
    state: &AtomicU8,
    timeout: Duration,
) -> Result<()> {
    match done_rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            if state
                .compare_exchange(SELECTOR_PENDING, SELECTOR_CANCELLED, AcqRel, Acquire)
                .is_ok()
            {
                bail!("o PipeWire não respondeu a tempo")
            }
            match done_rx.recv() {
                Ok(result) => result,
                Err(_) => bail!("captura PipeWire encerrada"),
            }
        }
        Err(RecvTimeoutError::Disconnected) => bail!("captura PipeWire encerrada"),
    }
}

/// Thread-safe sender for live selector changes on a capture loop.
#[derive(Clone)]
pub(crate) struct SelectorHandle(Arc<Mutex<pw::channel::Sender<SelectorMsg>>>);

impl SelectorHandle {
    fn new(tx: pw::channel::Sender<SelectorMsg>) -> Self {
        Self(Arc::new(Mutex::new(tx)))
    }

    pub(crate) fn set(&self, selector: Option<Selector>) -> Result<()> {
        let tx = self
            .0
            .lock()
            .map_err(|_| anyhow!("canal do seletor encerrado"))?;
        let (done_tx, done_rx) = sync_channel::<Result<()>>(1);
        let state = Arc::new(AtomicU8::new(SELECTOR_PENDING));
        tx.send(SelectorMsg {
            selector,
            state: state.clone(),
            done: done_tx,
        })
        .map_err(|_| anyhow!("captura PipeWire encerrada"))?;
        await_selector_result(&done_rx, &state, SELECTOR_TIMEOUT)
    }
}

/// Receives exact frames from a capture stream running on its own PipeWire thread.
pub(crate) struct CaptureTap {
    // Field order matters: the loop thread is joined before the channels go away.
    lp: LoopHandle,
    frames: Receiver<Vec<f32>>,
    pool: SyncSender<Vec<f32>>,
    dropped: Arc<AtomicU64>,
    selector: SelectorHandle,
}

impl CaptureTap {
    pub(crate) fn recv_timeout(&self, d: Duration) -> Result<Vec<f32>, RecvTimeoutError> {
        self.frames.recv_timeout(d)
    }

    /// Gives a consumed frame back to the pool (dropped silently if the pool is full).
    pub(crate) fn recycle(&self, frame: Vec<f32>) {
        let _ = self.pool.try_send(frame);
    }

    /// Frames lost because the consumer was too slow.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Relaxed)
    }

    /// Has the PipeWire thread exited (daemon gone)?
    pub(crate) fn is_dead(&self) -> bool {
        self.lp.is_finished()
    }

    pub(crate) fn selector_handle(&self) -> SelectorHandle {
        self.selector.clone()
    }

    /// Replaces the live selector in the PipeWire loop without rebuilding the stream.
    #[allow(dead_code)]
    pub(crate) fn set_selector(&self, selector: Option<Selector>) -> Result<()> {
        self.selector.set(selector)
    }
}

static TAP_SEQ: AtomicU32 = AtomicU32::new(0);

/// Starts the capture thread; fails synchronously when PipeWire is unavailable.
pub(crate) fn start_capture(spec: CaptureSpec) -> Result<CaptureTap> {
    let frame_len = spec.frame_samples * spec.out_channels;
    let (out_tx, out_rx) = sync_channel::<Vec<f32>>(POOL);
    let (pool_tx, pool_rx) = sync_channel::<Vec<f32>>(POOL);
    for _ in 0..POOL {
        pool_tx
            .try_send(Vec::with_capacity(frame_len))
            .map_err(|_| anyhow!("pool de quadros"))?;
    }
    let dropped = Arc::new(AtomicU64::new(0));
    let ctx = CapCtx {
        slicer: FrameSlicer::new(
            spec.channels as usize,
            spec.out_channels,
            spec.frame_samples,
        ),
        scratch: vec![0.0; SCRATCH],
        in_ch: spec.channels as usize,
        free: pool_rx,
        out: out_tx,
        dropped: dropped.clone(),
    };
    let node_name = format!("{}-{}", spec.node_name, TAP_SEQ.fetch_add(1, Relaxed));
    let thread_name = format!("instscreen-pw-{}", spec.node_name);
    let own_pid = std::process::id();
    let procs = crate::audio::processes();
    let own_pids = process_tree_pids(&procs, own_pid);
    let (sel_tx, sel_rx) = pw::channel::channel::<SelectorMsg>();
    let selector = SelectorHandle::new(sel_tx);
    let lp = spawn_loop(&thread_name, move |mainloop, core, runner| {
        let mut props = properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => spec.role,
            *pw::keys::NODE_LATENCY => format!("{}/{RATE}", spec.frame_samples),
            *pw::keys::NODE_NAME => node_name.as_str(),
            *pw::keys::APP_NAME => "instScreen",
        };
        if spec.capture_sink {
            props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
        }
        if let Some(t) = &spec.target {
            props.insert(*pw::keys::TARGET_OBJECT, t.as_str());
        }
        let manual = spec.link.is_some();
        if manual {
            props.insert(*pw::keys::NODE_AUTOCONNECT, "false");
        }
        // Declared in this order so they drop in reverse: links, listener, stream.
        let stream = StreamRc::new(core.clone(), &node_name, props)
            .map_err(|e| anyhow!("criar o stream de captura: {e}"))?;
        let _listener = stream
            .add_local_listener_with_user_data(ctx)
            .param_changed(|_, ctx: &mut CapCtx, id, pod| {
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let mut info = AudioInfoRaw::new();
                if let Some(pod) = pod
                    && info.parse(pod).is_ok()
                {
                    ctx.in_ch = (info.channels() as usize).max(1);
                    ctx.slicer.set_input_channels(ctx.in_ch);
                }
            })
            .process(capture_process)
            .register()
            .map_err(|e| anyhow!("ouvir o stream de captura: {e}"))?;
        let flags = if manual {
            StreamFlags::MAP_BUFFERS
        } else {
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS
        };
        connect_stream(&stream, Direction::Input, flags, spec.channels)?;
        let _links = match spec.link {
            Some(sel) => Some(LinkManager::attach(
                core,
                sel,
                node_name.clone(),
                own_pid,
                own_pids,
                procs,
            )?),
            None => None,
        };
        let state = _links.as_ref().map(LinkManager::handle);
        let _sel_cmd = sel_rx.attach(mainloop.loop_(), move |msg: SelectorMsg| {
            let SelectorMsg {
                selector,
                state: cmd_state,
                done,
            } = msg;
            let Some(outcome) =
                apply_selector_command(&cmd_state, selector, |selector| match &state {
                    Some(state) => {
                        state.borrow_mut().set_selector(selector);
                        Ok(())
                    }
                    None => Err(anyhow!("captura sem gerenciador de seleção")),
                })
            else {
                return;
            };
            let _ = done.send(outcome);
        });
        runner.run();
        Ok(())
    })?;
    Ok(CaptureTap {
        lp,
        frames: out_rx,
        pool: pool_tx,
        dropped,
        selector,
    })
}

/// Runs on the loop thread for every captured buffer: decode, re-slice into frames, hand off.
fn capture_process(stream: &Stream, ctx: &mut CapCtx) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let (off, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
    let Some(bytes) = data.data() else { return };
    let end = off.saturating_add(size).min(bytes.len());
    let bytes = &bytes[off.min(end)..end];
    let CapCtx {
        slicer,
        scratch,
        in_ch,
        free,
        out,
        dropped,
    } = ctx;
    for_each_f32(bytes, scratch, *in_ch, |samples| {
        slicer.push(samples, |frame| match free.try_recv() {
            Ok(mut v) => {
                v.clear();
                v.extend_from_slice(frame); // capacity reserved up front: no allocation
                if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = out.try_send(v)
                {
                    dropped.fetch_add(1, Relaxed);
                }
            }
            Err(_) => {
                dropped.fetch_add(1, Relaxed);
            }
        });
    });
}

// ---------------------------------------------------------------------------------------------
// Link manager: per-app capture by linking matching app streams into our stream
// ---------------------------------------------------------------------------------------------

struct Linker {
    core: CoreRc,
    selector: Option<Selector>,
    own_pid: u32,
    own_pids: HashSet<u32>,
    procs: Vec<(u32, u32, String)>,
    my_name: String,
    my_node: Option<u32>,
    apps: HashMap<u32, NodeProps>,
    clients: HashMap<u32, ClientProps>,
    ports: HashMap<u32, PortInfo>,
    /// (output port, input port) -> (app node, link proxy). Only links WE created.
    links: HashMap<(u32, u32), (u32, Link)>,
    failed: HashSet<(u32, u32)>,
}

impl Linker {
    fn on_global(&mut self, g: Global) {
        match g {
            Global::Node(n) => {
                if n.name == self.my_name {
                    self.my_node = Some(n.id);
                    self.refresh_processes();
                } else if n.class == CLASS_APP_OUT {
                    self.refresh_processes();
                    self.apps.insert(n.id, n.props);
                }
            }
            Global::Port(p) => {
                self.ports.insert(p.id, p);
            }
            Global::Client(c) => {
                self.clients.insert(c.id, c.props);
                if self.apps.values().any(|p| p.client_id == Some(c.id)) {
                    self.refresh_processes();
                }
            }
        }
        self.reconcile();
    }

    fn refresh_processes(&mut self) {
        self.procs = crate::audio::processes();
        self.own_pids = process_tree_pids(&self.procs, self.own_pid);
    }

    fn set_selector(&mut self, selector: Option<Selector>) {
        self.selector = selector;
        self.refresh_processes();
        self.failed.clear();
        self.reconcile();
    }

    fn on_remove(&mut self, id: u32) {
        if self.my_node == Some(id) {
            self.my_node = None;
            self.drop_links(|_, _, _| true);
        } else if self.apps.remove(&id).is_some() {
            self.ports.retain(|_, p| p.node != id);
            self.drop_links(|node, _, _| node == id);
        } else if self.ports.remove(&id).is_some() {
            self.drop_links(|_, o, i| o == id || i == id);
        } else {
            self.clients.remove(&id);
        }
        self.reconcile();
    }

    fn drop_links(&mut self, pred: impl Fn(u32, u32, u32) -> bool) {
        let gone: Vec<(u32, u32)> = self
            .links
            .iter()
            .filter(|((o, i), (node, _))| pred(*node, *o, *i))
            .map(|(k, _)| *k)
            .collect();
        for k in gone {
            if let Some((_, link)) = self.links.remove(&k) {
                // The server may already have removed it with its node: errors are fine.
                let _ = self.core.destroy_object(link);
            }
            self.failed.remove(&k);
        }
    }

    /// Links every matching app stream's output ports into our input ports; never touches links
    /// that other clients made.
    fn reconcile(&mut self) {
        let Some(me) = self.my_node else {
            self.drop_links(|_, _, _| true);
            self.failed.clear();
            return;
        };
        let inputs: Vec<(u32, Chan)> = self
            .ports
            .values()
            .filter(|p| p.node == me && !p.out)
            .map(|p| (p.id, p.chan))
            .collect();
        let nodes: Vec<KnownNode> = self
            .apps
            .iter()
            .map(|(&id, raw)| {
                let mut props = raw.clone();
                let client = props.client_id.and_then(|cid| self.clients.get(&cid));
                merge_client_props(&mut props, client);
                KnownNode {
                    id,
                    props,
                    outputs: self
                        .ports
                        .values()
                        .filter(|p| p.node == id && p.out && !p.monitor)
                        .map(|p| (p.id, p.chan))
                        .collect(),
                }
            })
            .collect();
        let active: Vec<LinkEnd> = self
            .links
            .iter()
            .map(|(&(out_port, in_port), value)| LinkEnd {
                node: value.0,
                out_port,
                in_port,
            })
            .collect();
        let plan = reconcile_links(
            self.selector.as_ref(),
            &self.own_pids,
            &self.procs,
            &nodes,
            &inputs,
            &active,
        );
        for stale in plan.disconnect {
            let key = (stale.out_port, stale.in_port);
            if let Some((_, link)) = self.links.remove(&key) {
                // The server may already have removed it with its node: errors are fine.
                let _ = self.core.destroy_object(link);
            }
            self.failed.remove(&key);
        }
        for want in plan.connect {
            let key = (want.out_port, want.in_port);
            if self.links.contains_key(&key) || self.failed.contains(&key) {
                continue;
            }
            let created = self.core.create_object::<Link>(
                "link-factory",
                &properties! {
                    *pw::keys::LINK_OUTPUT_NODE => want.node.to_string(),
                    *pw::keys::LINK_OUTPUT_PORT => want.out_port.to_string(),
                    *pw::keys::LINK_INPUT_NODE => me.to_string(),
                    *pw::keys::LINK_INPUT_PORT => want.in_port.to_string(),
                    *pw::keys::OBJECT_LINGER => "false",
                },
            );
            match created {
                Ok(link) => {
                    self.links.insert(key, (want.node, link));
                }
                Err(e) => {
                    eprintln!(
                        "[audio] não consegui ligar {} -> {}: {e}",
                        want.out_port, want.in_port
                    );
                    self.failed.insert(key);
                }
            }
        }
        let ports = &self.ports;
        self.failed.retain(|&(out_port, in_port)| {
            ports.contains_key(&out_port) && ports.contains_key(&in_port)
        });
    }
}

/// Keeps the registry listener (and with it the links) alive. Drops listener first, then links.
struct LinkManager {
    _listener: pw::registry::Listener,
    _registry: RegistryRc,
    _state: Rc<RefCell<Linker>>,
}

impl LinkManager {
    fn handle(&self) -> Rc<RefCell<Linker>> {
        self._state.clone()
    }

    fn attach(
        core: &CoreRc,
        selector: Selector,
        my_name: String,
        own_pid: u32,
        own_pids: HashSet<u32>,
        procs: Vec<(u32, u32, String)>,
    ) -> Result<Self> {
        let registry = core
            .get_registry_rc()
            .map_err(|e| anyhow!("registro do PipeWire: {e}"))?;
        let state = Rc::new(RefCell::new(Linker {
            core: core.clone(),
            selector: Some(selector),
            own_pid,
            own_pids,
            procs,
            my_name,
            my_node: None,
            apps: HashMap::new(),
            clients: HashMap::new(),
            ports: HashMap::new(),
            links: HashMap::new(),
            failed: HashSet::new(),
        }));
        let (add, rem) = (state.clone(), state.clone());
        let listener = registry
            .add_listener_local()
            .global(move |g| {
                if let Some(parsed) = parse_global(g) {
                    add.borrow_mut().on_global(parsed);
                }
            })
            .global_remove(move |id| rem.borrow_mut().on_remove(id))
            .register();
        Ok(Self {
            _listener: listener,
            _registry: registry,
            _state: state,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Per-app peak meter: short background sampling windows, manual links, cached readout
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PeakIdentity {
    Serial(u64),
    Props {
        name: String,
        description: String,
        app_name: String,
        binary: String,
        portal_app_id: String,
        pid: Option<u32>,
    },
}

/// Composite cache key: the global node id alone can be reused by a new stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PeakKey {
    id: u32,
    identity: PeakIdentity,
}

fn peak_key(node: &NodeInfo) -> PeakKey {
    let identity = match node.serial {
        Some(serial) => PeakIdentity::Serial(serial),
        None => PeakIdentity::Props {
            name: node.name.clone(),
            description: node.description.clone(),
            app_name: node.props.app_name.clone(),
            binary: node.props.binary.clone(),
            portal_app_id: node.props.portal_app_id.clone(),
            pid: node.props.pid,
        },
    };
    PeakKey {
        id: node.id,
        identity,
    }
}

/// Maps cached peaks to current snapshot node ids only when the composite identity matches.
fn peaks_for_snapshot(peaks: &HashMap<PeakKey, f32>, snap: &Snapshot) -> HashMap<u32, f32> {
    let mut out = HashMap::new();
    for node in snap.nodes.iter().filter(|n| n.class == CLASS_APP_OUT) {
        if let Some(peak) = peaks.get(&peak_key(node)) {
            out.insert(node.id, *peak);
        }
    }
    out
}

struct PeakTarget {
    node: u32,
    key: PeakKey,
    outputs: Vec<(u32, Chan)>,
}

struct PeakEntry {
    target: u32,
    key: PeakKey,
    stream_name: String,
    outputs: Vec<(u32, Chan)>,
    peak: Rc<Cell<f32>>,
    node: Option<u32>,
    inputs: Vec<(u32, Chan)>,
    links: HashMap<(u32, u32), Link>,
    failed: HashSet<(u32, u32)>,
}

struct PeakCtx {
    peak: Rc<Cell<f32>>,
}

fn drop_meter_links(core: &CoreRc, entry: &mut PeakEntry, pred: impl Fn(u32, u32) -> bool) {
    let gone: Vec<(u32, u32)> = entry
        .links
        .keys()
        .copied()
        .filter(|&(out_port, in_port)| pred(out_port, in_port))
        .collect();
    for key in gone {
        if let Some(link) = entry.links.remove(&key) {
            let _ = core.destroy_object(link);
        }
        entry.failed.remove(&key);
    }
}

struct MeterState {
    core: CoreRc,
    entries: Vec<PeakEntry>,
}

impl MeterState {
    fn on_global(&mut self, g: Global) {
        let core = self.core.clone();
        match g {
            Global::Node(n) => {
                if let Some(entry) = self
                    .entries
                    .iter_mut()
                    .find(|entry| entry.stream_name == n.name)
                    && entry.node != Some(n.id)
                {
                    entry.node = Some(n.id);
                    entry.inputs.clear();
                    drop_meter_links(&core, entry, |_, _| true);
                }
            }
            Global::Port(p) => {
                for entry in &mut self.entries {
                    if entry.node == Some(p.node)
                        && !p.out
                        && !entry.inputs.iter().any(|(id, _)| *id == p.id)
                    {
                        entry.inputs.push((p.id, p.chan));
                    }
                }
            }
            Global::Client(_) => {}
        }
        self.reconcile();
    }

    fn on_remove(&mut self, id: u32) {
        let core = self.core.clone();
        for entry in &mut self.entries {
            if entry.node == Some(id) {
                entry.node = None;
                entry.inputs.clear();
                drop_meter_links(&core, entry, |_, _| true);
                continue;
            }
            if entry.target == id {
                entry.outputs.clear();
                drop_meter_links(&core, entry, |_, _| true);
                continue;
            }
            let had_out = entry.outputs.iter().any(|(port, _)| *port == id);
            let had_in = entry.inputs.iter().any(|(port, _)| *port == id);
            if had_out {
                entry.outputs.retain(|(port, _)| *port != id);
            }
            if had_in {
                entry.inputs.retain(|(port, _)| *port != id);
            }
            if had_out || had_in {
                drop_meter_links(&core, entry, |out_port, in_port| {
                    (had_out && out_port == id) || (had_in && in_port == id)
                });
            }
        }
        self.reconcile();
    }

    fn reconcile(&mut self) {
        let core = self.core.clone();
        for entry in &mut self.entries {
            let Some(meter_node) = entry.node else {
                drop_meter_links(&core, entry, |_, _| true);
                entry.failed.clear();
                continue;
            };
            let mut wanted = pair_ports(&entry.outputs, &entry.inputs);
            wanted.sort_unstable();
            wanted.dedup();
            let wanted_set: HashSet<(u32, u32)> = wanted.iter().copied().collect();
            let active: Vec<(u32, u32)> = entry.links.keys().copied().collect();
            for key in active {
                if !wanted_set.contains(&key) {
                    if let Some(link) = entry.links.remove(&key) {
                        let _ = core.destroy_object(link);
                    }
                    entry.failed.remove(&key);
                }
            }
            for key in wanted {
                if entry.links.contains_key(&key) || entry.failed.contains(&key) {
                    continue;
                }
                let (out_port, in_port) = key;
                let created = core.create_object::<Link>(
                    "link-factory",
                    &properties! {
                        *pw::keys::LINK_OUTPUT_NODE => entry.target.to_string(),
                        *pw::keys::LINK_OUTPUT_PORT => out_port.to_string(),
                        *pw::keys::LINK_INPUT_NODE => meter_node.to_string(),
                        *pw::keys::LINK_INPUT_PORT => in_port.to_string(),
                        *pw::keys::OBJECT_LINGER => "false",
                    },
                );
                match created {
                    Ok(link) => {
                        entry.links.insert(key, link);
                    }
                    Err(_) => {
                        entry.failed.insert(key);
                    }
                }
            }
            let stale: Vec<(u32, u32)> = entry
                .failed
                .iter()
                .copied()
                .filter(|&(out_port, in_port)| {
                    !entry.outputs.iter().any(|(port, _)| *port == out_port)
                        || !entry.inputs.iter().any(|(port, _)| *port == in_port)
                })
                .collect();
            for key in stale {
                entry.failed.remove(&key);
            }
        }
    }
}

fn meter_process(stream: &Stream, ctx: &mut PeakCtx) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let (off, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
    let Some(bytes) = data.data() else { return };
    let end = off.saturating_add(size).min(bytes.len());
    let bytes = &bytes[off.min(end)..end];
    let mut peak = ctx.peak.get();
    for chunk in bytes.as_chunks::<4>().0 {
        let sample = f32::from_le_bytes(*chunk);
        if sample.is_finite() {
            let level = sample.abs();
            if level > peak {
                peak = level;
            }
        }
    }
    ctx.peak.set(peak.clamp(0.0, 1.0));
}

static METER_SEQ: AtomicU32 = AtomicU32::new(0);
/// Extra time after the sampling window for the meter loop thread to finish cleanly.
const METER_EXIT_GRACE: Duration = Duration::from_secs(1);

/// Arms the sampling timer; on failure quits the loop immediately and reports the error so the
/// meter thread cannot wait forever for a timer that will never fire.
fn arm_meter_timer<E: std::fmt::Display>(
    window: Duration,
    update: impl FnOnce(Option<Duration>, Option<Duration>) -> std::result::Result<(), E>,
    quit: impl FnOnce(),
) -> Result<()> {
    if let Err(e) = update(Some(window), None) {
        quit();
        return Err(anyhow!("armar o temporizador de medição: {e}"));
    }
    Ok(())
}

/// Waits for the meter loop thread up to `timeout`; past the deadline asks it to quit and
/// detaches instead of blocking the meter forever on a wedged PipeWire loop.
fn wait_for_meter_exit(
    thread: JoinHandle<()>,
    quit: pw::channel::Sender<Cmd>,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if thread.is_finished() {
            let _ = thread.join();
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = quit.send(Cmd::Quit);
            return false;
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(5)),
        );
    }
}

fn sample_peaks_sync(targets: Vec<PeakTarget>, window: Duration) -> HashMap<PeakKey, f32> {
    if targets.is_empty() {
        return HashMap::new();
    }
    let peaks_out: Arc<Mutex<HashMap<PeakKey, f32>>> = Arc::new(Mutex::new(HashMap::new()));
    let result_sink = peaks_out.clone();
    let spawned = spawn_raw("instscreen-meter", move |mainloop, core, runner| {
        let seq = METER_SEQ.fetch_add(1, Relaxed);
        let mut entries = Vec::with_capacity(targets.len());
        let mut specs: Vec<(String, Rc<Cell<f32>>)> = Vec::with_capacity(targets.len());
        for (idx, target) in targets.into_iter().enumerate() {
            let PeakTarget { node, key, outputs } = target;
            let stream_name = format!("instscreen-meter-{seq}-{idx}");
            let peak = Rc::new(Cell::new(0.0f32));
            entries.push(PeakEntry {
                target: node,
                key,
                stream_name: stream_name.clone(),
                outputs,
                peak: peak.clone(),
                node: None,
                inputs: Vec::new(),
                links: HashMap::new(),
                failed: HashSet::new(),
            });
            specs.push((stream_name, peak));
        }
        let state = Rc::new(RefCell::new(MeterState {
            core: core.clone(),
            entries,
        }));
        let registry = core
            .get_registry_rc()
            .map_err(|e| anyhow!("registro do PipeWire: {e}"))?;
        let (add, rem) = (state.clone(), state.clone());
        let _registry_listener = registry
            .add_listener_local()
            .global(move |g| {
                if let Some(parsed) = parse_global(g) {
                    add.borrow_mut().on_global(parsed);
                }
            })
            .global_remove(move |id| rem.borrow_mut().on_remove(id))
            .register();

        let mut streams: Vec<(StreamListener<PeakCtx>, StreamRc)> = Vec::with_capacity(specs.len());
        for (name, peak) in specs {
            let props = properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Music",
                *pw::keys::NODE_NAME => name.as_str(),
                *pw::keys::APP_NAME => "instScreen",
                *pw::keys::NODE_AUTOCONNECT => "false",
            };
            let stream = StreamRc::new(core.clone(), &name, props)
                .map_err(|e| anyhow!("criar o stream de medição: {e}"))?;
            let listener = stream
                .add_local_listener_with_user_data(PeakCtx { peak })
                .process(meter_process)
                .register()
                .map_err(|e| anyhow!("ouvir o stream de medição: {e}"))?;
            connect_stream(&stream, Direction::Input, StreamFlags::MAP_BUFFERS, 2)?;
            streams.push((listener, stream));
        }

        let ml = mainloop.clone();
        let timer = mainloop.loop_().add_timer(move |_| ml.quit());
        let quit_on_fail = mainloop.clone();
        arm_meter_timer(
            window,
            |timeout, interval| {
                timer
                    .update_timer(timeout, interval)
                    .into_result()
                    .map(|_| ())
            },
            || quit_on_fail.quit(),
        )?;

        runner.run();

        if let Ok(mut out) = result_sink.lock() {
            let entries = state.borrow();
            out.clear();
            for entry in &entries.entries {
                out.insert(entry.key.clone(), entry.peak.get().clamp(0.0, 1.0));
            }
        }
        Ok(())
    });
    match spawned {
        Ok((thread, quit)) => {
            if !wait_for_meter_exit(thread, quit, window.saturating_add(METER_EXIT_GRACE)) {
                return HashMap::new();
            }
            peaks_out
                .lock()
                .map(|peaks| peaks.clone())
                .unwrap_or_default()
        }
        Err(_) => HashMap::new(),
    }
}

#[derive(Default)]
struct PeakCache {
    peaks: HashMap<PeakKey, f32>,
    in_flight: bool,
    last_start: Option<Instant>,
}

static PEAK_CACHE: OnceLock<Mutex<PeakCache>> = OnceLock::new();

/// Clears `in_flight` when the background measurement ends, fails, or panics.
struct InFlightGuard<'a> {
    cache: &'a Mutex<PeakCache>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.in_flight = false;
    }
}

/// Runs one sampling window while `in_flight` is set, stores its peaks, and always clears the
/// flag on exit (including failure or panic).
fn measure_and_store<F>(
    cache: &Mutex<PeakCache>,
    targets: Vec<PeakTarget>,
    window: Duration,
    sample: F,
) where
    F: FnOnce(Vec<PeakTarget>, Duration) -> HashMap<PeakKey, f32>,
{
    let _guard = InFlightGuard { cache };
    let peaks = sample(targets, window);
    let mut state = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.peaks = peaks;
}

/// Peaks measured during the last background window, keyed by app node id and stream identity.
/// Never blocks the caller: stale values are returned while at most one short sampling loop is
/// in flight.
pub(crate) fn cached_audio_peaks(snap: &Snapshot) -> HashMap<u32, f32> {
    let mut targets = Vec::new();
    for node in snap.nodes.iter().filter(|n| n.class == CLASS_APP_OUT) {
        let outputs: Vec<(u32, Chan)> = snap
            .ports
            .iter()
            .filter(|p| p.node == node.id && p.out && !p.monitor)
            .map(|p| (p.id, p.chan))
            .collect();
        if !outputs.is_empty() {
            targets.push(PeakTarget {
                node: node.id,
                key: peak_key(node),
                outputs,
            });
        }
    }
    let mutex = PEAK_CACHE.get_or_init(|| Mutex::new(PeakCache::default()));
    let Ok(mut cache) = mutex.lock() else {
        return HashMap::new();
    };
    let out = peaks_for_snapshot(&cache.peaks, snap);
    let now = Instant::now();
    let due = cache
        .last_start
        .is_none_or(|started| now.saturating_duration_since(started) >= PEAK_REFRESH);
    if !cache.in_flight && due && !targets.is_empty() {
        cache.in_flight = true;
        cache.last_start = Some(now);
        drop(cache);
        let spawned = std::thread::Builder::new()
            .name("instscreen-meter".into())
            .spawn(move || {
                measure_and_store(mutex, targets, PEAK_WINDOW, sample_peaks_sync);
            });
        if spawned.is_err() {
            let mut cache = mutex
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.in_flight = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn decodes_in_segments_that_keep_sample_frames_whole() {
        let data: Vec<f32> = (0..10).map(|i| i as f32).collect();
        let mut scratch = [0f32; 5]; // multiple of 2 -> segments of 4
        let mut segs: Vec<Vec<f32>> = Vec::new();
        for_each_f32(&le(&data), &mut scratch, 2, |s| segs.push(s.to_vec()));
        assert_eq!(segs.len(), 3);
        assert!(segs[..2].iter().all(|s| s.len() == 4));
        assert_eq!(segs.concat(), data);
    }

    #[test]
    fn ignores_a_trailing_partial_sample() {
        let mut bytes = le(&[1.0, 2.0]);
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        let mut scratch = [0f32; 8];
        let mut got = Vec::new();
        for_each_f32(&bytes, &mut scratch, 1, |s| got.extend_from_slice(s));
        assert_eq!(got, [1.0, 2.0]);
    }

    #[test]
    fn tiny_scratch_does_not_loop_forever() {
        let mut scratch = [0f32; 1];
        let mut called = false;
        for_each_f32(&le(&[1.0, 2.0]), &mut scratch, 2, |_| called = true);
        assert!(!called);
    }

    #[test]
    fn format_pod_serializes() {
        assert!(Pod::from_bytes(&format_pod(&positions(1)).unwrap()).is_some());
        assert!(Pod::from_bytes(&format_pod(&positions(2)).unwrap()).is_some());
        assert!(format_pod(&[]).is_err());
    }

    #[test]
    fn timed_out_selector_command_is_cancelled_and_ignored_by_loop() {
        let (_done_tx, done_rx) = sync_channel::<Result<()>>(1);
        let state = AtomicU8::new(SELECTOR_PENDING);
        let result = await_selector_result(&done_rx, &state, Duration::from_millis(5));
        assert!(result.is_err(), "caller must see the timeout");
        assert!(
            result.unwrap_err().to_string().contains("não respondeu"),
            "timeout error must explain the PipeWire timeout"
        );
        let applied = AtomicU8::new(0);
        let outcome = apply_selector_command(&state, None, |selector| {
            assert!(selector.is_none());
            applied.store(1, Relaxed);
            Ok(())
        });
        assert!(
            outcome.is_none(),
            "the loop must discard a command cancelled after the timeout"
        );
        assert_eq!(
            applied.load(Relaxed),
            0,
            "the cancelled selector must never be applied"
        );
    }

    #[test]
    fn selector_timeout_returns_real_result_when_loop_already_claimed() {
        let (done_tx, done_rx) = sync_channel::<Result<()>>(1);
        let state = Arc::new(AtomicU8::new(SELECTOR_PENDING));
        let (claimed_tx, claimed_rx) = sync_channel::<()>(1);
        let loop_state = state.clone();
        let loop_thread = std::thread::spawn(move || {
            assert!(
                loop_state
                    .compare_exchange(SELECTOR_PENDING, SELECTOR_APPLIED, AcqRel, Acquire)
                    .is_ok()
            );
            let _ = claimed_tx.send(());
            std::thread::sleep(Duration::from_millis(100));
            let _ = done_tx.send(Ok(()));
        });
        claimed_rx.recv().expect("loop claimed the command");
        let started = Instant::now();
        let result = await_selector_result(&done_rx, &state, Duration::from_millis(10));
        assert!(
            result.is_ok(),
            "caller must receive the real result once the loop claimed the command"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(30),
            "caller must wait for the real result instead of returning a false timeout"
        );
        loop_thread.join().unwrap();
    }

    #[test]
    fn timer_arm_failure_quits_loop_and_clears_in_flight() {
        let cache = Mutex::new(PeakCache {
            in_flight: true,
            ..PeakCache::default()
        });
        let mut quit_called = false;
        measure_and_store(&cache, Vec::new(), PEAK_WINDOW, |_targets, window| {
            let result = arm_meter_timer(
                window,
                |_timeout, _interval| -> std::result::Result<(), &str> { Err("timer não armou") },
                || quit_called = true,
            );
            assert!(result.is_err(), "timer arming failure must be reported");
            HashMap::new()
        });
        assert!(quit_called, "timer arming failure must quit the main loop");
        assert!(
            !cache.lock().unwrap().in_flight,
            "in_flight must be cleared after the failed meter run"
        );
    }

    #[test]
    fn meter_panic_still_clears_in_flight() {
        let cache = Mutex::new(PeakCache {
            in_flight: true,
            ..PeakCache::default()
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            measure_and_store(&cache, Vec::new(), PEAK_WINDOW, |_, _| {
                panic!("falha simulada na medição")
            });
        }));
        assert!(result.is_err(), "simulated panic must unwind");
        assert!(
            !cache.lock().unwrap().in_flight,
            "in_flight must be cleared by the guard even on panic"
        );
    }

    fn app_node(id: u32, serial: Option<u64>, app: &str, name: &str) -> NodeInfo {
        NodeInfo {
            id,
            serial,
            class: CLASS_APP_OUT.into(),
            name: name.into(),
            props: NodeProps {
                app_name: app.into(),
                node_name: name.into(),
                ..NodeProps::default()
            },
            ..NodeInfo::default()
        }
    }

    #[test]
    fn peak_cache_does_not_reuse_peak_for_reused_id_with_new_serial() {
        let old = app_node(42, Some(1), "Firefox", "firefox-stream");
        let peaks = HashMap::from([(peak_key(&old), 0.85)]);
        let old_snap = Snapshot {
            nodes: vec![old],
            ports: Vec::new(),
        };
        assert_eq!(
            peaks_for_snapshot(&peaks, &old_snap).get(&42).copied(),
            Some(0.85)
        );

        let new = app_node(42, Some(2), "Chrome", "chrome-stream");
        let new_snap = Snapshot {
            nodes: vec![new],
            ports: Vec::new(),
        };
        assert_eq!(
            peaks_for_snapshot(&peaks, &new_snap)
                .get(&42)
                .copied()
                .unwrap_or(0.0),
            0.0,
            "the reused id must not inherit the old stream's peak"
        );
    }

    #[test]
    fn peak_cache_falls_back_to_identity_when_serial_is_absent() {
        let old = app_node(7, None, "Spotify", "spotify-stream");
        let peaks = HashMap::from([(peak_key(&old), 0.9)]);
        let old_snap = Snapshot {
            nodes: vec![old],
            ports: Vec::new(),
        };
        assert_eq!(
            peaks_for_snapshot(&peaks, &old_snap).get(&7).copied(),
            Some(0.9)
        );

        let new = app_node(7, None, "Spotify", "other-stream");
        let new_snap = Snapshot {
            nodes: vec![new],
            ports: Vec::new(),
        };
        assert_eq!(
            peaks_for_snapshot(&peaks, &new_snap)
                .get(&7)
                .copied()
                .unwrap_or(0.0),
            0.0,
            "without serial, a different stream identity must not inherit the old peak"
        );
    }

    /// Live smoke (needs a PipeWire daemon): `cargo test pw_smoke -- --ignored --nocapture`.
    /// Plays ~1 s of silence, checks the node appears and disappears.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn pw_smoke_playback_silence() {
        let has = || {
            snapshot()
                .nodes
                .iter()
                .any(|n| n.name == "instscreen-playback")
        };
        assert!(!has());
        let pb = crate::playback::Playback::start(
            Arc::new(AtomicU32::new(1.0f32.to_bits())),
            crate::playback::STREAM,
        )
        .expect("start playback");
        std::thread::sleep(Duration::from_millis(1000));
        assert!(has(), "playback node should be visible");
        drop(pb);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!has(), "playback node should be gone after drop");
    }

    /// Live smoke: a `pw-cat` child plays silence; a per-app capture must link it and receive
    /// frames; afterwards no instscreen node may remain.
    #[test]
    #[ignore = "needs a running PipeWire daemon and pw-cat"]
    fn pw_smoke_app_capture_links() {
        let mut child = std::process::Command::new("timeout")
            .args([
                "3",
                "pw-cat",
                "-p",
                "--rate",
                "48000",
                "--channels",
                "2",
                "--format",
                "f32",
                "--raw",
                "/dev/zero",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn pw-cat");
        std::thread::sleep(Duration::from_millis(500));
        let tap = start_capture(CaptureSpec {
            node_name: "instscreen-smoke",
            role: "Music",
            channels: 2,
            frame_samples: 960,
            out_channels: 2,
            target: None,
            capture_sink: false,
            link: Some(Selector::Include {
                names: vec!["pw-cat".into()],
                pids: vec![],
            }),
        })
        .expect("start capture");
        let mut got = 0;
        let t0 = std::time::Instant::now();
        while got < 5 && t0.elapsed() < Duration::from_secs(2) {
            if let Ok(f) = tap.recv_timeout(Duration::from_millis(100)) {
                assert_eq!(f.len(), 1920);
                got += 1;
                tap.recycle(f);
            }
        }
        let linked = snapshot()
            .nodes
            .iter()
            .any(|n| n.name.starts_with("instscreen-smoke"));
        drop(tap);
        let _ = child.kill();
        let _ = child.wait();
        std::thread::sleep(Duration::from_millis(300));
        assert!(linked);
        assert!(got >= 5, "frames received: {got}");
        assert!(
            !snapshot()
                .nodes
                .iter()
                .any(|n| n.name.starts_with("instscreen-smoke"))
        );
    }
}
