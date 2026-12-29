//! A live share: video pipeline + (optional) audio + WebRTC hub + signaling + stats loop.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::Source;
use crate::encoder::{Encoder, EncoderKind, EncoderState, Layer, LayerRuntime, Track, UsableLayer};
use crate::gpu::Gpu;
use crate::media::webcam::{PreviewFrame, WebcamPreviewSlot};
use crate::pipeline::{Preset, VideoPipeline};
use crate::rtc::Hub;
use crate::stats::{Sampler, Snapshot};

// No `Clone`/`Debug`: the config moves the room possession handle, which can
// be neither cloned (a lease is owned, not copied) nor printed.
pub struct SessionConfig {
    /// Screen source (`None` for a webcam-only share, etapa 3, 2.1:
    /// screen and webcam are independent tracks under the same
    /// identity/slot, never alternatives for one sender).
    pub screen: Option<Source>,
    /// Accompanying webcam source (`Some` beside a screen, or alone
    /// for a webcam-only share). `None` = no webcam track.
    pub webcam: Option<Source>,
    pub preset: Preset,
    pub audio: crate::audio::AudioMode,
    pub upload_kbps: u32,
    pub max_peers: usize,
    pub http_port: u16,
    pub relay: Option<crate::signal::RelayConfig>,
    pub stats_csv: Option<String>,
    pub cursor: bool,
    /// Room pair resolved by the caller (persisted fixed room, or an ephemeral
    /// pair for an additional share); HTTP and relay share this same pair.
    pub room: Room,
    /// Possession of that pair, moved in from the caller. `Some` carries the
    /// lease handle for the fixed room (released only when the session is
    /// torn down); `None` is a session started without an acquisition.
    pub room_acquisition: Option<crate::config::RoomAcquisition>,
}

impl SessionConfig {
    pub fn tracks(&self) -> (bool, bool) {
        (self.screen.is_some(), self.webcam.is_some())
    }
}

/// Audio policy per track combination (etapa 3, 2.1): Opus belongs
/// to the SCREEN track's PC audio. A webcam-only share never starts
/// audio capture (the webcam track itself carries no microphone),
/// whatever the caller configured; with a screen present the
/// configured mode applies unchanged.
fn session_audio(has_screen: bool, audio: crate::audio::AudioMode) -> crate::audio::AudioMode {
    if has_screen {
        audio
    } else {
        crate::audio::AudioMode::Off
    }
}

/// `silent_for` is `None` when no capture is open.
fn audio_is_silent(mode: &crate::audio::AudioMode, silent_for: Option<Duration>) -> bool {
    *mode != crate::audio::AudioMode::Off
        && silent_for.is_none_or(|quiet| quiet >= crate::audio::SILENCE_WARNING)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioReconfigAction {
    Drop,
    Reconfigure,
    Start,
    Noop,
}

fn audio_reconfig_action(
    has_screen: bool,
    has_audio: bool,
    mode: &crate::audio::AudioMode,
) -> AudioReconfigAction {
    if !has_screen {
        return AudioReconfigAction::Drop;
    }
    if matches!(mode, crate::audio::AudioMode::Off) {
        return if has_audio {
            AudioReconfigAction::Reconfigure
        } else {
            AudioReconfigAction::Noop
        };
    }
    if has_audio {
        AudioReconfigAction::Reconfigure
    } else {
        AudioReconfigAction::Start
    }
}

/// A fixed room: an indivisible id/token pair. Serialized whole (both fields
/// or, as `Option<Room>`, neither) so a persisted room never keeps one half.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Room {
    pub id: String,
    pub token: String,
}

/// Generator contract for a persisted room: lengths and alphabet shared
/// by `Room::generate` and `random_id`, so validation of a persisted pair
/// reuses exactly what the generator can emit (never a second copy).
pub(crate) const ROOM_ID_LEN: usize = 10;
pub(crate) const ROOM_TOKEN_LEN: usize = 22;
const ROOM_ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";

impl Room {
    /// Fresh pair from the existing generator: 10-char id, 22-char token.
    pub fn generate() -> Self {
        Self {
            id: random_id(ROOM_ID_LEN),
            token: random_id(ROOM_TOKEN_LEN),
        }
    }

    /// True only for a pair `Room::generate` could have emitted: exact id
    /// and token lengths, every char in the generator alphabet. A persisted
    /// room is only ever written by the generator, so anything else is
    /// malformed and must be dropped whole at config ingestion.
    pub(crate) fn has_generated_shape(&self) -> bool {
        self.id.len() == ROOM_ID_LEN
            && self.token.len() == ROOM_TOKEN_LEN
            && self.id.bytes().all(|b| ROOM_ALPHABET.contains(&b))
            && self.token.bytes().all(|b| ROOM_ALPHABET.contains(&b))
    }
}

/// Never print the token: logs and panic messages may carry a `Room`, and
/// the token is the room secret. Serialization still writes it (persistence).
impl std::fmt::Debug for Room {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Room")
            .field("id", &self.id)
            .field("token", &"…")
            .finish()
    }
}

pub fn random_id(n: usize) -> String {
    (0..n)
        .map(|_| ROOM_ALPHABET[rand::random_range(0..ROOM_ALPHABET.len())] as char)
        .collect()
}

type PreviewTx = Arc<Mutex<Option<SyncSender<(Arc<[u8]>, Option<i64>)>>>>;

/// Feeds one usable webcam access unit to the local preview decoder. Never
/// blocks the encoder thread: a full queue asks for a fresh IDR, and a dead
/// receiver releases the sender slot.
fn forward_webcam_preview_frame(
    frame: &crate::encoder::EncodedFrame,
    tx_slot: &PreviewTx,
    kf: &AtomicBool,
) {
    let Ok(mut guard) = tx_slot.lock() else {
        return;
    };
    let Some(tx) = guard.as_ref() else {
        return;
    };
    match tx.try_send((frame.data.clone(), None)) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => kf.store(true, Relaxed),
        Err(TrySendError::Disconnected(_)) => {
            *guard = None;
            kf.store(true, Relaxed);
        }
    }
}

/// Lazy decoder behind the live local webcam preview: consumes the session's
/// own webcam track access units (never opening a second camera capture),
/// converts each decoded NV12 picture to RGBA and publishes it to the shared
/// preview slot until stop is requested.
fn webcam_preview_decode_loop(
    rx: std::sync::mpsc::Receiver<(Arc<[u8]>, Option<i64>)>,
    slot: WebcamPreviewSlot,
    stop: Arc<AtomicBool>,
    kf: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
) {
    #[cfg(windows)]
    let _com = crate::audio::ComGuard::init();
    let mut decoder = match crate::decoder::Decoder::new() {
        Ok(decoder) => decoder,
        Err(e) => {
            if let Ok(mut guard) = error.lock() {
                *guard = Some(format!("Falha ao decodificar a prévia da webcam: {e:#}"));
            }
            return;
        }
    };
    while !stop.load(Relaxed) {
        let au = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok((au, _)) => au,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if stop.load(Relaxed) {
            break;
        }
        let result = decoder.decode(&au, |frame| {
            if let Some(rgba) = crate::media::webcam::nv12_to_rgba(&frame) {
                let (w, h, rgba) = crate::media::webcam::shrink_rgba(frame.w, frame.h, rgba.into());
                slot.publish(w, h, rgba);
            }
        });
        if result.is_err() {
            kf.store(true, Relaxed);
        }
    }
}

/// Builds the hub's keyframe callback over the layer encoders registered
/// once the pipeline is up. The cell holds only `Weak<Encoder>`: this is
/// the back-edge of the ownership graph (hub -> encoders, while each
/// encoder thread's sink closure holds the hub forward), so a strong
/// reference here would close an `Arc` cycle
/// (Hub -> cell -> Encoder -> thread -> sink -> Hub) and leak both
/// encoder threads/MFTs and the hub past `Session::drop`. Weak upgrade
/// per request: a dropped encoder simply answers nothing.
fn encoder_keyframe_callback(cell: Arc<OnceLock<Vec<Weak<Encoder>>>>) -> crate::rtc::KeyframeFn {
    Arc::new(move || {
        if let Some(encoders) = cell.get() {
            for enc in encoders {
                if let Some(enc) = enc.upgrade() {
                    enc.force_keyframe();
                }
            }
        }
    })
}

/// Per-layer version of the hub keyframe callback: force an IDR only on
/// the encoder currently producing `layer` (its effective shape, so a
/// runtime-fallback encoder answers for the layer it now emits). Same
/// weak-cell ownership as `encoder_keyframe_callback` (no Arc cycle).
/// The hub dedupes these asks per layer; each encoder's IdrGate remains
/// the emission authority (at most one IDR per second per layer).
fn encoder_layer_keyframe_callback(
    cell: Arc<OnceLock<Vec<Weak<Encoder>>>>,
) -> crate::rtc::LayerKeyframeFn {
    Arc::new(move |layer: Layer| {
        if let Some(encoders) = cell.get() {
            for enc in encoders {
                if let Some(enc) = enc.upgrade()
                    && enc.effective_info().layer == layer
                {
                    enc.force_keyframe();
                }
            }
        }
    })
}

/// NOMINAL `(layer, kbps)` ceiling pairs reported to the hub from an
/// encoder state: each layer's nominal configured rate (for a
/// runtime-fallback titular, the software nominal ceiling,
/// independent of its clamped initial rate). This is the recovery
/// ceiling list, never the applied rates.
fn nominal_layers(state: &EncoderState) -> Vec<(Layer, u32)> {
    state
        .layers
        .iter()
        .map(|l| (l.layer, (l.nominal_bps() / 1000).max(1)))
        .collect()
}

/// INITIAL `(layer, kbps)` pairs of an encoder state: the real rate
/// each encoder STARTED at now (for a runtime-fallback substitute,
/// its clamped initial rate -- which is what it is actually
/// encoding at until the control loop next requests a change).
fn initial_layers(state: &EncoderState) -> Vec<(Layer, u32)> {
    state
        .layers
        .iter()
        .map(|l| (l.layer, (l.bitrate / 1000).max(1)))
        .collect()
}

/// Effective encoder state rebuilt from the live encoder objects: each
/// encoder reports the shape it encodes at *now*, so a runtime
/// VA-API -> OpenH264 fallback updates layers, warning and usable
/// selection together (never just the label).
fn state_from_encoders(encoders: &[Arc<Encoder>]) -> EncoderState {
    EncoderState::from_runtimes(
        &encoders
            .iter()
            .map(|e| LayerRuntime {
                info: e.effective_info(),
                kind: e.kind(),
                name: e.display_name(),
            })
            .collect::<Vec<_>>(),
    )
}

/// Returns `Some(bps)` when `target` differs from `current` by >10% (avoids unnecessary encoder
/// rate-control resets and `u32` overflow on `target * 1000`).
pub(crate) fn next_encoder_bitrate(current: u32, target: u32) -> Option<u32> {
    if (target as i64 - current as i64).unsigned_abs() * 10 > current as u64 {
        Some(target.saturating_mul(1000))
    } else {
        None
    }
}

/// Titular (usable) layer snapshot from one live encoder state: its
/// layer, its NOMINAL ceiling kbps (what future requests may climb
/// to) and its INITIAL kbps (the real rate its producer started at
/// now). The two differ only for a runtime-fallback titular (real
/// initial below the software nominal ceiling); conflating them
/// either announces the nominal as applied or freezes recovery at
/// the initial rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TitularInfo {
    pub layer: Layer,
    pub nominal_kbps: u32,
    pub initial_kbps: u32,
}

/// `(titular layer, nominal kbps, initial kbps)` from nominal and
/// initial `(layer, kbps)` lists and the usable layer: the entry for
/// `usable` when present, else the first entry. Never the preset,
/// which overstates a sole-Low software session (9_000 claimed for a
/// 2_500 encoder).
fn titular_info_from_layers(
    nominal: &[(Layer, u32)],
    initial: &[(Layer, u32)],
    usable: Option<Layer>,
) -> Option<TitularInfo> {
    let pick = |layers: &[(Layer, u32)]| -> Option<(Layer, u32)> {
        if let Some(layer) = usable
            && let Some((_, kbps)) = layers.iter().find(|(l, _)| *l == layer)
        {
            return Some((layer, (*kbps).max(1)));
        }
        layers.first().map(|(l, kbps)| (*l, (*kbps).max(1)))
    };
    let (layer, nominal_kbps) = pick(nominal)?;
    let initial_kbps = initial
        .iter()
        .find(|(l, _)| *l == layer)
        .map(|(_, kbps)| (*kbps).max(1))
        .unwrap_or(nominal_kbps);
    Some(TitularInfo {
        layer,
        nominal_kbps,
        initial_kbps,
    })
}

fn titular_info(state: &EncoderState) -> Option<TitularInfo> {
    titular_info_from_layers(
        &nominal_layers(state),
        &initial_layers(state),
        state.usable_layer(),
    )
}

/// Identity of the titular PRODUCER in one tick: layer + nominal
/// ceiling + initial rate + engine kind/name of the usable stream.
/// A sister layer appearing/vanishing beside an unchanged titular
/// (e.g. the Low software sibling retired while the healthy VA High
/// stays) leaves this identity untouched; the titular's own runtime
/// fallback changes it (layer and/or kind/name/initial rate) even
/// when the layer tag and nominal ceiling happen to stay the same
/// (sole-Low VA -> OpenH264). The control loop preserves the
/// applied rate exactly across identity-equal ticks and rebases
/// only across identity changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TitularIdentity {
    pub layer: Layer,
    pub nominal_kbps: u32,
    pub initial_kbps: u32,
    pub kind: EncoderKind,
    pub name: String,
}

fn titular_identity(state: &EncoderState, info: &TitularInfo) -> TitularIdentity {
    TitularIdentity {
        layer: info.layer,
        nominal_kbps: info.nominal_kbps,
        initial_kbps: info.initial_kbps,
        kind: state.kind,
        name: state.name.clone(),
    }
}

/// Applied kbps of the titular after a tick's live snapshot, given
/// the identity + applied rate the control loop carried from the
/// previous tick. Same producer identity: preserve the carried
/// applied rate (clamped to the nominal ceiling, which the identity
/// pins unchanged) -- republishing the nominal instead would
/// overwrite Hub/CSV/BWE with a rate never requested from that
/// encoder. Changed identity (a (re)created or runtime-fallback
/// titular): rebase on the NEW producer's real INITIAL rate --
/// never its nominal ceiling, which is only the future-recovery
/// clamp in `titular_applied_kbps`.
pub(crate) fn titular_current_after_change(
    prev_identity: Option<&TitularIdentity>,
    prev_current_kbps: u32,
    live_identity: &TitularIdentity,
    live_info: &TitularInfo,
) -> u32 {
    if prev_identity == Some(live_identity) {
        prev_current_kbps.max(1).min(live_info.nominal_kbps.max(1))
    } else {
        live_info.initial_kbps.max(1)
    }
}

/// Applied kbps to actually REQUEST from the titular encoder this
/// tick: the hub target clamped to the titular layer's nominal
/// ceiling, gated by the existing >10% hysteresis against the last
/// requested (`current`) rate. `Some(kbps)` is the exact rate handed
/// to that encoder (and published to the hub/CSV) -- never a measured
/// wire bitrate. The nominal ceiling is a clamp, not the recovery
/// reference: recovery comes from `target` rising again with the
/// upload (the hub keeps the nominal ceiling for that).
pub(crate) fn titular_applied_kbps(
    current_kbps: u32,
    target_kbps: u32,
    titular_nominal_kbps: u32,
) -> Option<u32> {
    let desired = target_kbps.min(titular_nominal_kbps.max(1));
    next_encoder_bitrate(current_kbps, desired).map(|_| desired)
}

/// Per-track control state (etapa 3, 2.1): the control loop's
/// titular/applied-rate machine, duplicated per pipeline so screen
/// and webcam layer sets, applied rates and FPS adaptation never
/// share state. `gate` is `Some` on the primary pipeline and on the
/// secondary webcam pipeline: it isolates the one usable layer fed to
/// the local preview decoder (the hub still routes all layers).
struct TrackCtl {
    pipeline: Arc<Mutex<Option<VideoPipeline>>>,
    track: Track,
    gate: Option<Arc<UsableLayer>>,
    titular_layer: Layer,
    current: u32,
    identity: Option<TitularIdentity>,
    sent_nominal: Vec<(Layer, u32)>,
    base_fps: u32,
    cur_fps: u32,
    low_bw_streak: u32,
    high_bw_streak: u32,
    adapt_fps: bool,
}

struct TrackTick {
    gone: bool,
    source_closed: bool,
    /// Set with `source_closed` when the source never opened (webcam only).
    open_error: Option<String>,
    snapshot: Option<Snapshot>,
}

/// One 1 s control tick for one track's pipeline: exactly the
/// established primary-track behaviour (runtime-fallback snapshot,
/// applied-rate hysteresis, adaptive FPS, stats sample), published
/// to that track's hub fields and priced from that track's encoder
/// ceiling (`target_kbps` for the screen, the combined-budget
/// `webcam_target_kbps` for the webcam). `sampler` is `Some` only
/// for the primary (the CSV/snapshot stream stays screen-shaped).
fn control_track_tick(
    hub: &Hub,
    ctl: &mut TrackCtl,
    sampler: Option<&mut Sampler>,
    preview_kfs: &[&AtomicBool],
) -> TrackTick {
    let (snapshot, source_closed, open_error) = {
        let guard = ctl.pipeline.lock().unwrap();
        let Some(p) = guard.as_ref() else {
            return TrackTick {
                gone: true,
                source_closed: false,
                open_error: None,
                snapshot: None,
            };
        };
        let need_kf = if ctl.gate.is_some() {
            let mut need = false;
            for flag in preview_kfs {
                need |= flag.swap(false, Relaxed);
            }
            need
        } else {
            false
        };
        if need_kf {
            p.force_keyframe();
        }
        let live = state_from_encoders(&p.encoders);
        let live_nominal_layers = nominal_layers(&live);
        let live_titular = titular_info(&live);
        let live_identity = live_titular.map(|info| titular_identity(&live, &info));
        if live_nominal_layers != ctl.sent_nominal
            || (live_identity.is_some() && live_identity != ctl.identity)
        {
            ctl.sent_nominal = live_nominal_layers.clone();
            if let (Some(info), Some(identity)) = (live_titular, &live_identity) {
                ctl.current = titular_current_after_change(
                    ctl.identity.as_ref(),
                    ctl.current,
                    identity,
                    &info,
                );
                ctl.titular_layer = info.layer;
                ctl.identity = Some(identity.clone());
            }
            match ctl.track {
                Track::Screen => hub.set_available_layers_with_applied(
                    &live_nominal_layers,
                    Some((ctl.titular_layer, ctl.current)),
                ),
                Track::Webcam => hub.set_webcam_available_layers_with_applied(
                    &live_nominal_layers,
                    Some((ctl.titular_layer, ctl.current)),
                ),
            }
        }
        if let Some(gate) = &ctl.gate
            && let Some(target) = live.usable_layer()
            && gate.get() != target
            && gate.pending() != Some(target)
        {
            p.arm_usable_switch(gate, target);
            p.force_keyframe();
        }
        let target = match ctl.track {
            Track::Screen => hub.target_kbps(),
            Track::Webcam => hub.webcam_target_kbps(),
        };
        if let Some(info) = live_titular
            && let Some(applied) = titular_applied_kbps(ctl.current, target, info.nominal_kbps)
        {
            p.set_bitrate(applied.saturating_mul(1000));
            ctl.current = applied;
            hub.set_applied_titular_kbps_track(ctl.track, info.layer, applied);
        }
        if ctl.adapt_fps && ctl.base_fps > 30 {
            if target < 2000 {
                ctl.low_bw_streak += 1;
                ctl.high_bw_streak = 0;
                if ctl.low_bw_streak >= 3 && ctl.cur_fps > 30 {
                    ctl.cur_fps = 30;
                    p.set_fps(30);
                }
            } else if target >= 2800 {
                ctl.high_bw_streak += 1;
                ctl.low_bw_streak = 0;
                if ctl.high_bw_streak >= 4 && ctl.cur_fps != ctl.base_fps {
                    ctl.cur_fps = ctl.base_fps;
                    p.set_fps(ctl.base_fps);
                }
            } else {
                ctl.low_bw_streak = 0;
                ctl.high_bw_streak = 0;
            }
        }
        let snapshot = sampler.map(|s| {
            let viewers = hub.len();
            let (upload_budget_kbps, accounted_kbps) = hub.budget_snapshot();
            s.sample_with_budget(
                &p.stats,
                p.dropped(),
                viewers,
                ctl.current,
                upload_budget_kbps,
                accounted_kbps,
            )
        });
        let source_closed = p.source_closed();
        let open_error = source_closed.then(|| p.open_error()).flatten();
        (snapshot, source_closed, open_error)
    };
    TrackTick {
        gone: false,
        source_closed,
        open_error,
        snapshot,
    }
}

/// Takes the secondary webcam track down and leaves the screen untouched.
fn drop_webcam_track(
    hub: &Hub,
    ctl: &mut Option<TrackCtl>,
    pipeline: &Mutex<Option<VideoPipeline>>,
    enc_state: &Mutex<Option<EncoderState>>,
) {
    let old = pipeline.lock().unwrap().take();
    *ctl = None;
    drop(old);
    *enc_state.lock().unwrap() = None;
    hub.set_webcam_available_layers_with_applied(&[], None);
    hub.set_sender_tracks(hub.sender_tracks().0, false);
}

impl TrackCtl {
    fn new(
        pipeline: Arc<Mutex<Option<VideoPipeline>>>,
        track: Track,
        state: &EncoderState,
        fallback_kbps: u32,
        gate: Option<Arc<UsableLayer>>,
        adapt_fps: bool,
    ) -> Self {
        let initial = titular_info(state).unwrap_or(TitularInfo {
            layer: state.usable_layer().unwrap_or(Layer::High),
            nominal_kbps: fallback_kbps.max(1),
            initial_kbps: fallback_kbps.max(1),
        });
        Self {
            pipeline,
            track,
            gate,
            titular_layer: initial.layer,
            current: initial.initial_kbps,
            identity: Some(titular_identity(state, &initial)),
            sent_nominal: nominal_layers(state),
            base_fps: 0,
            cur_fps: 0,
            low_bw_streak: 0,
            high_bw_streak: 0,
            adapt_fps,
        }
    }
}

pub struct Session {
    /// Room pair this session admitted viewers with (identifies the share in the UI).
    pub room: Room,
    /// Possession handle tied to this transmission until teardown: dropping
    /// the session releases the fixed-room lease (if any). A confirmed
    /// "Novo link" takes it out before stopping the session so possession
    /// transfers to the next session without a gap.
    pub room_acquisition: Option<crate::config::RoomAcquisition>,
    pub hub: Arc<Hub>,
    pub lan_links: Vec<String>,
    pub internet_link: Option<String>,
    pub started: Instant,
    pub encoder_name: String,
    /// Weak handles to the live encoder objects (plan order):
    /// `encoder_state()` upgrades them per call to rebuild the effective
    /// state from their current shapes, so a runtime fallback is
    /// reflected without locking the pipeline. Weak, like the hub
    /// callback's cell: the pipeline owns the encoders, and no strong
    /// back-edge from the session may keep encoder threads alive past
    /// teardown (see `encoder_keyframe_callback`).
    layer_encoders: Vec<Weak<Encoder>>,
    /// Sending gate shared with the pipeline sink closure: stamps the
    /// usable layer at start and arms a switch to the software low
    /// layer when the control loop detects the runtime fallback.
    _usable_gate: Arc<UsableLayer>,
    /// Start-time snapshot, only a fallback if no encoder is registered.
    enc_state: EncoderState,
    out_size: (u32, u32),
    pub last: Arc<Mutex<Snapshot>>,
    pub stopped: Arc<AtomicBool>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    /// Why the session ended by itself (window closed...), if it did.
    pub end_reason: Arc<Mutex<Option<String>>>,
    control: Option<JoinHandle<()>>,
    http: Option<crate::signal::HttpServer>,
    relay: Option<crate::signal::Relay>,
    /// Transmitter admission client when this session joined somebody
    /// else's room: media routes stay closed until its signed grant, and
    /// its callbacks stop the hub the moment the grant is lost.
    admission: Option<Arc<crate::relay::TransmitterClient>>,
    /// Local owner self-lease when there is no relay to arbitrate
    /// (explicit `--no-internet`, or a relay that failed to start):
    /// the same authority/gate rules as the internet path, over the
    /// room's local snapshot when the fixed lease is held.
    local_lease: Option<Arc<crate::relay::CaptureLease>>,
    /// Broker-connection status of the caller-owned relay this session
    /// borrows (`start_via_owner_relay`); `None` when the session owns its
    /// relay above. Keeps `relay_status` truthful for shared publishers.
    relay_connected: Option<Arc<Mutex<Vec<bool>>>>,
    /// Effective audio mode currently held by this session (webcam-only is
    /// always `Off`). Used as the per-session snapshot when a live rule change
    /// has to roll back.
    audio_mode: crate::audio::AudioMode,
    audio: Option<crate::audio::AudioCapture>,
    pipeline: Arc<Mutex<Option<VideoPipeline>>>,
    /// Secondary webcam pipeline (etapa 3, 2.1): `Some` only when a
    /// screen+webcam session actually started the webcam track
    /// (a refused fourth encoder session can still stop it at
    /// start — then this stays `None` and the session runs
    /// screen-only, loudly logged). A webcam-only session's
    /// pipeline is `pipeline` above.
    webcam_pipeline: Arc<Mutex<Option<VideoPipeline>>>,
    /// Snapshot of the secondary webcam pipeline, fallback for
    /// `webcam_encoder_state()` when its encoders are gone (cleared when off).
    webcam_enc_state: Arc<Mutex<Option<EncoderState>>>,
    /// Why the secondary webcam was dropped: the camera never opened.
    webcam_open_error: Arc<Mutex<Option<String>>>,
    /// Shared local RGBA webcam preview buffer for the live toggle UI.
    pub webcam_preview: Arc<Mutex<Option<PreviewFrame>>>,
    webcam_preview_slot: WebcamPreviewSlot,
    /// Lazy decoder fed by this session's own webcam track AUs (never a
    /// second camera capture).
    webcam_preview_tx: PreviewTx,
    webcam_preview_kf: Arc<AtomicBool>,
    webcam_preview_stop: Arc<AtomicBool>,
    webcam_preview_thread: Mutex<Option<JoinHandle<()>>>,
    webcam_preview_error: Arc<Mutex<Option<String>>>,
    /// Camera source chosen for this session, kept for live WEBCAM ON/OFF.
    webcam_source: Option<Source>,
    /// Control-loop state for the secondary webcam track; `None` while off.
    webcam_ctl: Arc<Mutex<Option<TrackCtl>>>,
    webcam_gpu: Arc<Gpu>,
    webcam_preset: Preset,
    webcam_cursor: AtomicBool,
    /// Our own stream decoded back, as friends see it (only while `preview_on`; lazy-started).
    pub preview: Arc<Mutex<Option<crate::decoder::Nv12>>>,
    preview_on: Arc<AtomicBool>,
    /// The preview decoder needs a keyframe (just turned on, or it lost a frame).
    preview_kf: Arc<AtomicBool>,
    preview_tx: PreviewTx,
    _timer: crate::prio::HighResTimer,
}

impl Session {
    pub fn start(gpu: Arc<Gpu>, cfg: SessionConfig) -> Result<Self> {
        Self::start_inner(gpu, cfg, None, None)
    }

    /// Start for a session whose room publisher is owned by the caller (the
    /// GUI owner's fixed-room relay): no relay of its own is started and no
    /// handler installed here — the caller installs its handler on the
    /// owner's relay after this succeeds and removes it when the session
    /// ends. The internet link still comes from `cfg.relay`, and broker
    /// status is read from the owner's shared `relay_connected`. The
    /// owner's media gate handle is wired into this session's hub
    /// before the LAN listener starts, so HTTP obeys the same grant
    /// as the relay route.
    pub(crate) fn start_via_owner_relay(
        gpu: Arc<Gpu>,
        cfg: SessionConfig,
        relay_connected: Arc<Mutex<Vec<bool>>>,
        owner_media_gate: Arc<AtomicBool>,
    ) -> Result<Self> {
        Self::start_inner(gpu, cfg, Some(relay_connected), Some(owner_media_gate))
    }

    fn start_inner(
        gpu: Arc<Gpu>,
        cfg: SessionConfig,
        owner_connected: Option<Arc<Mutex<Vec<bool>>>>,
        owner_media_gate: Option<Arc<AtomicBool>>,
    ) -> Result<Self> {
        let timer = crate::prio::HighResTimer::acquire();
        // Track combination (etapa 3, 2.1): screen and webcam are
        // independent tracks under this one identity/slot. The
        // primary pipeline is the screen when present, else the
        // webcam; a webcam beside a screen starts as a secondary.
        let (has_screen, has_webcam_cfg) = cfg.tracks();
        if !has_screen && !has_webcam_cfg {
            bail!("nenhuma fonte (tela ou webcam) para transmitir");
        }
        let webcam_source = cfg.webcam.clone();
        let webcam_preview_slot = WebcamPreviewSlot::new();
        let webcam_preview = webcam_preview_slot.frame_slot();
        let webcam_preview_tx: PreviewTx = Arc::new(Mutex::new(None));
        let webcam_preview_kf = Arc::new(AtomicBool::new(false));
        let webcam_preview_stop = Arc::new(AtomicBool::new(false));
        let webcam_preview_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let webcam_gpu = gpu.clone();
        let webcam_preset = cfg.preset;
        let webcam_cursor = AtomicBool::new(cfg.cursor);
        let primary_track = if has_screen {
            Track::Screen
        } else {
            Track::Webcam
        };
        let primary_source = cfg.screen.as_ref().or(cfg.webcam.as_ref()).unwrap();
        // Every effective layer's encoder (set once the pipeline is up, as
        // weak handles — see `encoder_keyframe_callback`): a viewer's
        // PLI/FIR forces an IDR on all layers, each coalesced by its own
        // gate (at most one IDR/s per layer).
        let layer_encoders: Arc<OnceLock<Vec<Weak<Encoder>>>> = Arc::new(OnceLock::new());
        let webcam_encoders_cell: Arc<OnceLock<Vec<Weak<Encoder>>>> = Arc::new(OnceLock::new());
        let hub = Hub::new(
            cfg.preset.kbps,
            cfg.upload_kbps,
            cfg.max_peers,
            encoder_keyframe_callback(layer_encoders.clone()),
        );
        let h2 = hub.clone();
        let preview = Arc::new(Mutex::new(None));
        let (preview_on, preview_kf) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let preview_tx: PreviewTx = Arc::new(Mutex::new(None));
        let (on, kf, ptx_slot) = (preview_on.clone(), preview_kf.clone(), preview_tx.clone());
        // Layer gate for the current single-stream sender: only the usable
        // layer's access units reach the hub/preview (the other layer's
        // bitstream is produced and tagged for 1.2, never interleaved).
        // Starts unselected — the pipeline is already feeding encoders
        // before it returns the effective usable layer, so the gate must
        // not guess `High` and discard a first decodable AU (see
        // `select_initial` below).
        let usable_gate = Arc::new(UsableLayer::new_unselected());
        let gate2 = usable_gate.clone();
        let (wptx_primary, wpkf_primary) = (webcam_preview_tx.clone(), webcam_preview_kf.clone());
        let pipeline = VideoPipeline::start_for(
            gpu.clone(),
            primary_source,
            cfg.preset,
            cfg.cursor,
            primary_track,
            false,
            move |f| {
                // Both encoded layers go to the RTC router, which selects
                // per viewer (a peer mid-switch only ever sees its target's
                // decodable AU -- the bitstreams are never interleaved).
                h2.send_video_track(
                    primary_track,
                    f.data.clone(),
                    f.capture_time,
                    f.keyframe,
                    f.layer,
                    f.producer,
                );
                // The local preview keeps decoding the ONE usable layer
                // stream (gate semantics unchanged, incl. runtime fallback).
                if !gate2.accept_frame(f) {
                    return;
                }
                if primary_track == Track::Webcam {
                    forward_webcam_preview_frame(f, &wptx_primary, &wpkf_primary);
                }
                if on.load(Relaxed)
                    && let Ok(mut guard) = ptx_slot.lock()
                    && let Some(ptx) = guard.as_ref()
                {
                    match ptx.try_send((f.data.clone(), None)) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => kf.store(true, Relaxed),
                        Err(TrySendError::Disconnected(_)) => {
                            *guard = None;
                            on.store(false, Relaxed);
                        }
                    }
                }
            },
        )
        .context("falha ao iniciar captura/encoder")?;
        let _ = layer_encoders.set(
            pipeline
                .encoders
                .iter()
                .map(Arc::downgrade)
                .collect::<Vec<_>>(),
        );
        // Tell the router which layers really exist (nominal ceilings)
        // and the titular's real initial rate, atomically, and teach
        // it the per-layer IDR ask; the control loop refreshes this
        // when a runtime encoder fallback changes the set/producer.
        // Published to the PRIMARY track's hub fields (etapa 3, 2.1):
        // a webcam-only session populates the webcam fields and
        // leaves the screen fields at their preset defaults, which
        // admission never prices (no screen MID is assigned).
        match primary_track {
            Track::Screen => hub.set_available_layers_with_applied(
                &nominal_layers(&pipeline.encoder_state),
                titular_info(&pipeline.encoder_state).map(|info| (info.layer, info.initial_kbps)),
            ),
            Track::Webcam => hub.set_webcam_available_layers_with_applied(
                &nominal_layers(&pipeline.encoder_state),
                titular_info(&pipeline.encoder_state).map(|info| (info.layer, info.initial_kbps)),
            ),
        }
        match primary_track {
            Track::Screen => {
                hub.set_on_keyframe_layer(encoder_layer_keyframe_callback(layer_encoders.clone()))
            }
            Track::Webcam => hub.set_on_keyframe_webcam_layer(encoder_layer_keyframe_callback(
                layer_encoders.clone(),
            )),
        }
        usable_gate.select_initial(pipeline.encoder_state.usable_layer().unwrap_or(Layer::High));
        // The first decodable AU may already have been dropped while the
        // gate was unselected: force the next one so the stream starts
        // decodable (IDR+SPS/PPS) instead of with reference-less P-frames.
        pipeline.force_keyframe();
        let enc_state = pipeline.encoder_state.clone();
        let encoder_name = pipeline.encoder.name.clone();
        let session_encoders: Vec<Weak<Encoder>> =
            pipeline.encoders.iter().map(Arc::downgrade).collect();
        let out_size = (pipeline.out_w, pipeline.out_h);

        // Secondary webcam track (etapa 3, 2.1): starts beside the
        // screen under the same identity/slot. Hardware-only by
        // contract (`start_for(secondary = true)`): a refused fourth
        // encoder session keeps only its real 360p30 low layer
        // inside the pipeline; no hardware layer at all fails HERE
        // and the session continues screen-only — loudly, never as a
        // silent software webcam.
        let mut webcam_pipeline_started: Option<VideoPipeline> = None;
        let mut webcam_gate_started: Option<Arc<UsableLayer>> = None;
        if has_screen && has_webcam_cfg {
            let h3 = hub.clone();
            let wgate = Arc::new(UsableLayer::new_unselected());
            let gate3 = wgate.clone();
            let (wptx_secondary, wpkf_secondary) =
                (webcam_preview_tx.clone(), webcam_preview_kf.clone());
            match VideoPipeline::start_for(
                gpu.clone(),
                cfg.webcam.as_ref().unwrap(),
                cfg.preset,
                cfg.cursor,
                Track::Webcam,
                true,
                move |f| {
                    h3.send_video_track(
                        Track::Webcam,
                        f.data.clone(),
                        f.capture_time,
                        f.keyframe,
                        f.layer,
                        f.producer,
                    );
                    if !gate3.accept_frame(f) {
                        return;
                    }
                    forward_webcam_preview_frame(f, &wptx_secondary, &wpkf_secondary);
                },
            ) {
                Ok(wp) => {
                    let _ = webcam_encoders_cell
                        .set(wp.encoders.iter().map(Arc::downgrade).collect::<Vec<_>>());
                    hub.set_webcam_available_layers_with_applied(
                        &nominal_layers(&wp.encoder_state),
                        titular_info(&wp.encoder_state).map(|info| (info.layer, info.initial_kbps)),
                    );
                    hub.set_on_keyframe_webcam_layer(encoder_layer_keyframe_callback(
                        webcam_encoders_cell.clone(),
                    ));
                    wgate.select_initial(wp.encoder_state.usable_layer().unwrap_or(Layer::High));
                    wp.force_keyframe();
                    webcam_gate_started = Some(wgate);
                    webcam_pipeline_started = Some(wp);
                }
                Err(e) => {
                    eprintln!(
                        "[webcam] faixa secundária indisponível, seguindo só com a tela: {e:#}"
                    );
                }
            }
        }
        let has_webcam_effective =
            webcam_pipeline_started.is_some() || primary_track == Track::Webcam;
        hub.set_sender_tracks(has_screen, has_webcam_effective);
        let webcam_enc_state = webcam_pipeline_started
            .as_ref()
            .map(|wp| wp.encoder_state.clone());

        // Opus só com tela (etapa 3, 2.1): webcam isolada não abre
        // captura de áudio alguma, mesmo que a UI tenha pedido.
        let audio_mode = session_audio(has_screen, cfg.audio.clone());
        if !has_screen && !matches!(cfg.audio, crate::audio::AudioMode::Off) {
            eprintln!("[audio] desativado: webcam não envia áudio");
        }
        let audio = match crate::audio::AudioCapture::start(audio_mode.clone(), hub.clone()) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("[audio] desativado: {e:#}");
                None
            }
        };

        let room = cfg.room.clone();
        // A session joining another owner's room starts with every media
        // route closed: no LAN listener, and its relay handler answers
        // nothing until the signed grant flips the hub gate. Capture and
        // the local preview still run; nothing leaves the machine. The
        // gate is wired into the hub BEFORE any listener (relay or
        // HTTP) exists, so every route — LAN included — obeys the same
        // grant for the capture's whole life.
        let join_seat = cfg
            .room_acquisition
            .as_ref()
            .and_then(|a| a.join_seat().cloned());
        let relay_brokers = cfg
            .relay
            .as_ref()
            .map(|r| r.brokers.clone())
            .unwrap_or_default();
        if join_seat.is_some() {
            hub.set_media_gate(Arc::new(AtomicBool::new(false)));
        } else if let Some(gate) = &owner_media_gate {
            hub.set_media_gate(gate.clone());
        }
        let joiner_identity_key = join_seat.as_ref().map(|seat| {
            crate::relay::signing_key_from_hex(&seat.identity_key_hex)
                .unwrap_or_else(crate::relay::new_signing_key)
        });
        let (relay, internet_link, local_lease) = match &cfg.relay {
            Some(rc) if owner_connected.is_some() => (None, Some(rc.link(&room)), None),
            Some(rc) if join_seat.is_some() => {
                let identity = joiner_identity_key
                    .as_ref()
                    .map(crate::relay::pubkey_hex)
                    .unwrap_or_default();
                let (hub2, token) = (hub.clone(), room.token.clone());
                let handler: crate::relay::Handler = Arc::new(move |body: &str| {
                    if hub2.media_open() {
                        crate::signal::handle_offer(
                            &hub2,
                            &token,
                            body,
                            crate::rtc::OfferRoute::Mqtt,
                        )
                    } else {
                        (
                            200,
                            "{\"wait\":\"Aguardando admissão do dono da sala…\"}".into(),
                        )
                    }
                });
                match crate::signal::Relay::start_joiner(rc.clone(), &room, handler, &identity) {
                    Ok(r) => (
                        Some(r),
                        join_seat.as_ref().map(|seat| seat.link.clone()),
                        None,
                    ),
                    Err(e) => {
                        eprintln!("[relay] indisponível: {e:#}");
                        (None, join_seat.as_ref().map(|seat| seat.link.clone()), None)
                    }
                }
            }
            Some(rc) => match crate::signal::Relay::start_with_admission(
                rc.clone(),
                &room,
                {
                    let (hub, token) = (hub.clone(), room.token.clone());
                    Arc::new(move |body: &str| {
                        crate::signal::handle_offer(
                            &hub,
                            &token,
                            body,
                            crate::rtc::OfferRoute::Mqtt,
                        )
                    })
                },
                owner_authority_config(&room, cfg.room_acquisition.as_ref()),
            ) {
                Ok(r) => {
                    // Same gate atomic drives the hub (LAN HTTP and
                    // in-flight insertions) and the relay route; a
                    // lost self grant closes every peer at once.
                    hub.set_media_gate(r.media_gate_handle());
                    let lost_hub = hub.clone();
                    r.set_on_media_lost(Arc::new(move || lost_hub.close_all()));
                    let link = r.invite_link(&room);
                    (Some(r), Some(link), None)
                }
                Err(e) => {
                    eprintln!("[relay] indisponível: {e:#}");
                    (
                        None,
                        None,
                        Some(local_owner_lease(
                            &hub,
                            &room,
                            cfg.room_acquisition.as_ref(),
                        )),
                    )
                }
            },
            None if join_seat.is_some() => (None, None, None),
            None => (
                None,
                None,
                Some(local_owner_lease(
                    &hub,
                    &room,
                    cfg.room_acquisition.as_ref(),
                )),
            ),
        };
        let (http, lan_links) = match &join_seat {
            Some(_) => (None, Vec::new()),
            None => {
                let server = crate::signal::HttpServer::start(
                    cfg.http_port,
                    hub.clone(),
                    room.token.clone(),
                )?;
                let links = server.lan_links(&room.token);
                (Some(server), links)
            }
        };

        // Joiner admission runs beside the session: verified signed grants
        // open the handler gate locally, and any loss (expiry, refused
        // renewal, rotated attempt, every broker gone) closes it and stops
        // every connected peer's media at once. The hub gate IS the
        // client's own gate atomic: it flips at the anchored
        // conservative deadline even while the manager thread is
        // blocked in broker I/O, and the hub's send path plus offer
        // admission both obey it; `on_lost` then closes the peers
        // (dropping media already queued for them).
        let admission = match &join_seat {
            Some(seat) => {
                let identity_key = joiner_identity_key
                    .clone()
                    .unwrap_or_else(crate::relay::new_signing_key);
                let lost_hub = hub.clone();
                let on_lost: crate::relay::AdmissionCallback =
                    Arc::new(move || lost_hub.close_all());
                let client =
                    crate::relay::TransmitterClient::start(crate::relay::TransmitterClientConfig {
                        brokers: relay_brokers.clone(),
                        room: room.clone(),
                        owner_pubhex: seat.owner_pubhex.clone(),
                        identity_key: Arc::new(identity_key),
                        // Both tracks register under this one identity
                        // (etapa 3, 2.1): one slot, two sources.
                        sources: {
                            let mut v = Vec::new();
                            if has_screen {
                                v.push(crate::relay::TransmitterSource::Screen);
                            }
                            if has_webcam_effective {
                                v.push(crate::relay::TransmitterSource::Webcam);
                            }
                            v
                        },
                        on_granted: Arc::new(|| {}),
                        on_lost,
                        request_retry: Duration::from_secs(5),
                    });
                hub.set_media_gate(client.media_gate_handle());
                Some(client)
            }
            None => None,
        };

        let pipeline = Arc::new(Mutex::new(Some(pipeline)));
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let end_reason = Arc::new(Mutex::new(None));
        let last = Arc::new(Mutex::new(Snapshot::default()));
        let closed_msg = if primary_track == Track::Webcam {
            "A câmera foi desconectada."
        } else {
            "A janela transmitida foi fechada."
        };
        let webcam_closed_msg = "A câmera foi desconectada.";
        // Applied-rate state starts at the TITULAR producer's real
        // INITIAL rate (e.g. sole software Low = 2_500), never at the
        // preset and never at a fallback titular's nominal ceiling:
        // claiming either would publish a rate nobody requested and
        // fire a redundant first-tick reset. The nominal ceiling is
        // carried separately (TitularInfo) for future requests to
        // recover up to, and the titular identity lets later ticks
        // tell an unchanged producer (preserve applied) from a
        // fallback substitute (rebase on its initial rate).
        let base_fps = cfg.preset.fps.max(1);
        // Adaptive-FPS base per track: the SCREEN track adapts around
        // the preset rate; a webcam primary instead anchors on its
        // own plan rate (30 fps), so the screen preset chosen can
        // neither drag the webcam capture down nor bounce it back up
        // to the screen rate under congestion/recovery (2.1).
        let primary_base_fps = if primary_track == Track::Webcam {
            enc_state
                .layers
                .iter()
                .map(|l| l.fps)
                .max()
                .unwrap_or(base_fps)
                .max(1)
        } else {
            base_fps
        };
        let webcam_pipeline = Arc::new(Mutex::new(webcam_pipeline_started));
        let mut primary_ctl = TrackCtl::new(
            pipeline.clone(),
            primary_track,
            &enc_state,
            cfg.preset.kbps,
            Some(usable_gate.clone()),
            true,
        );
        primary_ctl.base_fps = primary_base_fps;
        primary_ctl.cur_fps = primary_base_fps;
        let webcam_ctl = Arc::new(Mutex::new(webcam_enc_state.as_ref().map(|ws| {
            let mut ctl = TrackCtl::new(
                webcam_pipeline.clone(),
                Track::Webcam,
                ws,
                cfg.preset.kbps,
                webcam_gate_started.clone(),
                false,
            );
            let webcam_fps = ws
                .layers
                .iter()
                .map(|l| l.fps)
                .max()
                .unwrap_or(base_fps)
                .max(1);
            ctl.base_fps = webcam_fps;
            ctl.cur_fps = webcam_fps;
            ctl
        })));
        let webcam_enc_state = Arc::new(Mutex::new(webcam_enc_state));
        let webcam_open_error = Arc::new(Mutex::new(None));
        let control = {
            let (webcam_pipeline, webcam_enc_state, webcam_open_error) = (
                webcam_pipeline.clone(),
                webcam_enc_state.clone(),
                webcam_open_error.clone(),
            );
            let (
                hub,
                stopped,
                stop_signal,
                end_reason,
                last,
                preview_kf,
                webcam_ctl,
                webcam_preview_kf,
            ) = (
                hub.clone(),
                stopped.clone(),
                stop_signal.clone(),
                end_reason.clone(),
                last.clone(),
                preview_kf.clone(),
                webcam_ctl.clone(),
                webcam_preview_kf.clone(),
            );
            let csv = cfg.stats_csv.clone();
            std::thread::Builder::new()
                .name("instscreen-control".into())
                .spawn(move || {
                    crate::prio::below_normal("Control");
                    let mut sampler = match Sampler::new(csv.as_deref()) {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("[stats] csv: {e}");
                            Sampler::new(None).unwrap()
                        }
                    };
                    let mut primary_ctl = primary_ctl;
                    let screen_kfs = [preview_kf.as_ref()];
                    let webcam_kfs = [webcam_preview_kf.as_ref()];
                    let webcam_primary_kfs = [preview_kf.as_ref(), webcam_preview_kf.as_ref()];
                    while !stopped.load(Relaxed) {
                        let (lock, cv) = &*stop_signal;
                        let g = lock.lock().unwrap();
                        if !*g {
                            let _ = cv.wait_timeout(g, Duration::from_secs(1));
                        }
                        if stopped.load(Relaxed) {
                            break;
                        }
                        // Primary tick (the established behaviour,
                        // see `control_track_tick`): runtime-fallback
                        // snapshot, applied-rate hysteresis, adaptive
                        // FPS and the stats sample, all for the
                        // primary track.
                        let tick = if primary_ctl.track == Track::Webcam {
                            control_track_tick(
                                &hub,
                                &mut primary_ctl,
                                Some(&mut sampler),
                                &webcam_primary_kfs,
                            )
                        } else {
                            control_track_tick(
                                &hub,
                                &mut primary_ctl,
                                Some(&mut sampler),
                                &screen_kfs,
                            )
                        };
                        if tick.gone {
                            break;
                        }
                        if let Some(snap) = tick.snapshot {
                            *last.lock().unwrap() = snap;
                        }
                        if tick.source_closed {
                            *end_reason.lock().unwrap() = Some(match tick.open_error {
                                Some(e) => format!("Não foi possível abrir a webcam: {e}"),
                                None => closed_msg.into(),
                            });
                            stopped.store(true, Relaxed);
                            break;
                        }
                        // Secondary webcam tick (etapa 3, 2.1): same
                        // titular machine against the webcam fields
                        // and its combined-budget ceiling, no sampler.
                        // A closed camera ends the session like a
                        // closed window does (the track cannot be
                        // renegotiated away mid-share).
                        let mut wguard = webcam_ctl.lock().unwrap();
                        if let Some(wctl) = wguard.as_mut() {
                            let wtick = control_track_tick(&hub, wctl, None, &webcam_kfs);
                            if wtick.gone {
                                break;
                            }
                            if let Some(e) = wtick.open_error {
                                // The camera never opened: the share goes on with the screen.
                                eprintln!("[webcam] não abriu, seguindo só com a tela: {e}");
                                drop_webcam_track(
                                    &hub,
                                    &mut wguard,
                                    &webcam_pipeline,
                                    &webcam_enc_state,
                                );
                                *webcam_open_error.lock().unwrap() = Some(e);
                            } else if wtick.source_closed {
                                *end_reason.lock().unwrap() = Some(webcam_closed_msg.into());
                                stopped.store(true, Relaxed);
                                break;
                            }
                        }
                        drop(wguard);
                    }
                })?
        };

        let session = Self {
            room,
            room_acquisition: cfg.room_acquisition,
            hub,
            lan_links,
            internet_link,
            started: Instant::now(),
            encoder_name,
            layer_encoders: session_encoders,
            _usable_gate: usable_gate,
            enc_state,
            out_size,
            last,
            stopped,
            stop_signal,
            end_reason,
            control: Some(control),
            http,
            relay,
            admission,
            local_lease,
            relay_connected: owner_connected,
            audio_mode,
            audio,
            pipeline,
            webcam_pipeline,
            webcam_enc_state,
            webcam_open_error,
            webcam_preview,
            webcam_preview_slot,
            webcam_preview_tx,
            webcam_preview_kf,
            webcam_preview_stop,
            webcam_preview_thread: Mutex::new(None),
            webcam_preview_error,
            webcam_source,
            webcam_ctl,
            webcam_gpu,
            webcam_preset,
            webcam_cursor,
            preview,
            preview_on,
            preview_kf,
            preview_tx,
            _timer: timer,
        };
        if session.webcam_enabled()
            && let Err(e) = session.start_webcam_preview()
        {
            eprintln!("[webcam] prévia local indisponível: {e:#}");
        }
        Ok(session)
    }

    /// True while this session holds the fixed room under its lease (real
    /// possession, not a comparison against a possibly stale persisted pair).
    pub fn is_fixed_room(&self) -> bool {
        self.room_acquisition.as_ref().is_some_and(|a| a.is_fixed())
    }

    /// Effective tracks of this sender (`screen`, `webcam`).
    pub fn tracks(&self) -> (bool, bool) {
        self.hub.sender_tracks()
    }

    /// Effective audio mode this session currently holds.
    pub fn audio_mode(&self) -> &crate::audio::AudioMode {
        &self.audio_mode
    }

    /// Applies a live per-app audio rule without restarting video or signaling.
    /// Webcam-only drops any capture; with a screen, `Off` reconfigures the
    /// existing capture in place (silence, preserving the Opus encoder and RTP
    /// clock) or is a no-op when silent; active modes reconfigure or start.
    /// The stored effective mode changes only after success.
    pub fn reconfigure_audio(&mut self, mode: crate::audio::AudioMode) -> anyhow::Result<()> {
        let action = audio_reconfig_action(self.tracks().0, self.audio.is_some(), &mode);
        match action {
            AudioReconfigAction::Drop => {
                self.audio.take();
            }
            AudioReconfigAction::Reconfigure => self
                .audio
                .as_ref()
                .expect("ação de reconfigurar exige captura ativa")
                .reconfigure(mode.clone())?,
            AudioReconfigAction::Start => {
                self.audio = crate::audio::AudioCapture::start(mode.clone(), self.hub.clone())?;
            }
            AudioReconfigAction::Noop => {}
        }
        self.audio_mode = if matches!(action, AudioReconfigAction::Drop) {
            crate::audio::AudioMode::Off
        } else {
            mode
        };
        Ok(())
    }

    pub fn is_audio_legacy_fallback(&self) -> bool {
        self.audio
            .as_ref()
            .is_some_and(|audio| audio.is_legacy_fallback())
    }

    /// PC audio is on, yet nothing audible has been sent for a while (or the capture never
    /// opened): viewers hear nothing.
    pub fn is_audio_silent(&self) -> bool {
        audio_is_silent(
            &self.audio_mode,
            self.audio.as_ref().map(|audio| audio.silent_for()),
        )
    }

    /// Effective encoder state for the share screen (1.2): backend kind
    /// and display name of the usable stream, every layer actually
    /// encoding *now*, and the software-fallback flag behind the
    /// warning. Rebuilt from the live encoders on every call (never
    /// locks `self.pipeline`): a runtime VA-API -> software-low
    /// fallback updates layers/software_fallback/usable together —
    /// the session then sends only the capped low layer, starting at
    /// its first decodable keyframe (see the control loop's switch).
    /// Effective encoder state of the SECONDARY webcam track
    /// (etapa 3, 2.1), rebuilt live like `encoder_state()`;
    /// `None` when this session has no webcam pipeline (screen-only,
    /// or the secondary failed to start). A webcam-only session's
    /// webcam state is `encoder_state()` (it is the primary).
    #[allow(dead_code)] // read by the 2.2 viewer/UI work; the start-time snapshot fallback lives here
    pub fn webcam_encoder_state(&self) -> Option<EncoderState> {
        let guard = self.webcam_pipeline.lock().unwrap();
        guard
            .as_ref()
            .map(|p| state_from_encoders(&p.encoders))
            .or_else(|| self.webcam_enc_state.lock().unwrap().clone())
    }

    /// Shared local RGBA preview buffer for the live webcam toggle UI.
    #[allow(dead_code)] // read by the UI layer / contract tests
    pub fn webcam_preview(&self) -> Arc<Mutex<Option<PreviewFrame>>> {
        self.webcam_preview.clone()
    }

    /// Latest local preview frame, if any.
    #[allow(dead_code)] // convenience for the UI layer consuming webcam_preview
    pub fn webcam_preview_frame(&self) -> Option<PreviewFrame> {
        self.webcam_preview.lock().unwrap().clone()
    }

    /// Last decoder error from the active local preview, if any.
    #[allow(dead_code)] // read by the UI layer / contract tests
    pub fn webcam_preview_error(&self) -> Option<String> {
        self.webcam_preview_error.lock().unwrap().clone()
    }

    /// Taken once by the UI after the camera failed to open and the share went on without it.
    pub fn take_webcam_open_error(&self) -> Option<String> {
        self.webcam_open_error.lock().unwrap().take()
    }

    /// Starts (`Some(_)`) or stops (`None`) the local RGBA preview. The preview
    /// decodes the session's own webcam track bitstream, never reopening the
    /// camera; stopping joins the decoder and clears the shared frame
    /// deterministically.
    #[allow(dead_code)] // called by the UI layer / contract tests
    pub fn set_webcam_preview(&self, link: Option<&str>) -> Result<()> {
        match link {
            Some(_) => {
                if self.webcam_enabled() {
                    self.start_webcam_preview()?;
                }
                Ok(())
            }
            None => {
                self.stop_webcam_preview();
                Ok(())
            }
        }
    }

    fn start_webcam_preview(&self) -> Result<()> {
        self.webcam_preview_error.lock().unwrap().take();
        let mut sender = self.webcam_preview_tx.lock().unwrap();
        if sender.is_some() {
            return Ok(());
        }
        self.webcam_preview_stop.store(false, Relaxed);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(Arc<[u8]>, Option<i64>)>(2);
        let slot = self.webcam_preview_slot.clone();
        let stop = self.webcam_preview_stop.clone();
        let kf = self.webcam_preview_kf.clone();
        let error = self.webcam_preview_error.clone();
        let thread = std::thread::Builder::new()
            .name("instscreen-webcam-preview".into())
            .spawn(move || webcam_preview_decode_loop(rx, slot, stop, kf, error))?;
        *sender = Some(tx);
        drop(sender);
        *self.webcam_preview_thread.lock().unwrap() = Some(thread);
        self.force_webcam_keyframe();
        Ok(())
    }

    fn force_webcam_keyframe(&self) {
        let (has_screen, has_webcam) = self.hub.sender_tracks();
        if !has_webcam {
            return;
        }
        if !has_screen {
            if let Some(p) = self.pipeline.lock().unwrap().as_ref() {
                p.force_keyframe();
            }
        } else {
            let ctl = self.webcam_ctl.lock().unwrap();
            if let Some(ctl) = ctl.as_ref()
                && let Some(p) = ctl.pipeline.lock().unwrap().as_ref()
            {
                p.force_keyframe();
            }
        }
    }

    fn stop_webcam_preview(&self) {
        self.webcam_preview_stop.store(true, Relaxed);
        let sender = self.webcam_preview_tx.lock().unwrap().take();
        drop(sender);
        if let Some(thread) = self.webcam_preview_thread.lock().unwrap().take() {
            let _ = thread.join();
        }
        self.webcam_preview_slot.clear();
        self.webcam_preview_error.lock().unwrap().take();
    }

    /// Whether the live webcam track is currently on.
    pub fn webcam_enabled(&self) -> bool {
        self.hub.sender_tracks().1
    }

    #[allow(dead_code)] // UI alias
    pub fn webcam_on(&self) -> bool {
        self.webcam_enabled()
    }

    /// Selects/changes the camera source used by live WEBCAM ON/OFF without
    /// touching the fixed room, HTTP server or the screen pipeline.
    #[allow(dead_code)] // used by the UI when picking a camera before toggling on
    pub fn set_webcam_source(&mut self, source: Option<Source>) {
        self.webcam_source = source;
    }

    /// Live WEBCAM ON/OFF: starts/stops only the secondary webcam track in
    /// place, preserving the room, HTTP server and screen session.
    pub fn set_webcam_enabled(&mut self, on: bool) -> Result<()> {
        let (has_screen, has_webcam) = self.hub.sender_tracks();
        if on {
            if has_webcam {
                self.start_webcam_preview()?;
                return Ok(());
            }
            if !has_screen {
                bail!("Não é possível ligar a webcam sem a tela nesta sessão.");
            }
            let source = self
                .webcam_source
                .clone()
                .context("Nenhuma webcam selecionada.")?;
            self.webcam_open_error.lock().unwrap().take();
            let hub = self.hub.clone();
            let wgate = Arc::new(UsableLayer::new_unselected());
            let gate3 = wgate.clone();
            let (wptx, wpkf) = (
                self.webcam_preview_tx.clone(),
                self.webcam_preview_kf.clone(),
            );
            let wp = VideoPipeline::start_for(
                self.webcam_gpu.clone(),
                &source,
                self.webcam_preset,
                self.webcam_cursor.load(Relaxed),
                Track::Webcam,
                true,
                move |f| {
                    hub.send_video_track(
                        Track::Webcam,
                        f.data.clone(),
                        f.capture_time,
                        f.keyframe,
                        f.layer,
                        f.producer,
                    );
                    if !gate3.accept_frame(f) {
                        return;
                    }
                    forward_webcam_preview_frame(f, &wptx, &wpkf);
                },
            )
            .context("falha ao ligar a webcam")?;
            let webcam_encoders_cell: Arc<OnceLock<Vec<Weak<Encoder>>>> = Arc::new(OnceLock::new());
            let _ = webcam_encoders_cell
                .set(wp.encoders.iter().map(Arc::downgrade).collect::<Vec<_>>());
            self.hub.set_webcam_available_layers_with_applied(
                &nominal_layers(&wp.encoder_state),
                titular_info(&wp.encoder_state).map(|info| (info.layer, info.initial_kbps)),
            );
            self.hub
                .set_on_keyframe_webcam_layer(encoder_layer_keyframe_callback(
                    webcam_encoders_cell,
                ));
            wgate.select_initial(wp.encoder_state.usable_layer().unwrap_or(Layer::High));
            wp.force_keyframe();
            let state = wp.encoder_state.clone();
            let webcam_fps = state
                .layers
                .iter()
                .map(|l| l.fps)
                .max()
                .unwrap_or(self.webcam_preset.fps)
                .max(1);
            let mut ctl = TrackCtl::new(
                self.webcam_pipeline.clone(),
                Track::Webcam,
                &state,
                self.webcam_preset.kbps,
                Some(wgate),
                false,
            );
            ctl.base_fps = webcam_fps;
            ctl.cur_fps = webcam_fps;
            {
                let mut ctl_guard = self.webcam_ctl.lock().unwrap();
                *self.webcam_pipeline.lock().unwrap() = Some(wp);
                *ctl_guard = Some(ctl);
            }
            *self.webcam_enc_state.lock().unwrap() = Some(state);
            self.hub.set_sender_tracks(has_screen, true);
            if let Err(e) = self.start_webcam_preview() {
                eprintln!("[webcam] prévia local indisponível: {e:#}");
            }
            Ok(())
        } else {
            if has_webcam && !has_screen {
                bail!("Não é possível desligar a única fonte da sessão.");
            }
            self.stop_webcam_preview();
            if !has_webcam {
                return Ok(());
            }
            drop_webcam_track(
                &self.hub,
                &mut self.webcam_ctl.lock().unwrap(),
                &self.webcam_pipeline,
                &self.webcam_enc_state,
            );
            Ok(())
        }
    }

    #[allow(dead_code)] // UI toggle alias
    pub fn set_webcam(&mut self, on: bool) -> Result<()> {
        self.set_webcam_enabled(on)
    }

    #[allow(dead_code)] // UI toggle convenience
    pub fn toggle_webcam(&mut self) -> Result<bool> {
        let next = !self.webcam_enabled();
        self.set_webcam_enabled(next)?;
        Ok(next)
    }

    pub fn encoder_state(&self) -> EncoderState {
        let alive: Vec<Arc<Encoder>> = self
            .layer_encoders
            .iter()
            .filter_map(|weak| weak.upgrade())
            .collect();
        if alive.is_empty() {
            self.enc_state.clone()
        } else {
            state_from_encoders(&alive)
        }
    }

    /// Warning for the source-selection/share screen while no GPU encoder
    /// is available and the session runs on the capped software layer.
    #[allow(dead_code)] // read by the 1.2 screen; pinned by the Linux session test today
    pub fn encoder_warning(&self) -> Option<&'static str> {
        self.encoder_state().warning()
    }

    pub fn out_size(&self) -> (u32, u32) {
        self.encoder_state()
            .usable_info()
            .map_or(self.out_size, |layer| (layer.width, layer.height))
    }

    /// Label of the encoder in use (the usable stream's live name).
    pub fn encoder_label(&self) -> String {
        self.encoder_state().name
    }

    pub fn set_cursor(&self, on: bool) {
        if let Some(p) = self.pipeline.lock().unwrap().as_ref() {
            p.set_cursor(on);
        }
    }

    pub fn preview_on(&self) -> bool {
        self.preview_on.load(Relaxed)
    }

    /// Watch our own stream (decodes it locally; lazy-started on demand to spare GPU/RAM).
    pub fn set_preview(&self, on: bool) {
        self.set_preview_repaint(on, Arc::new(|| {}));
    }

    pub fn set_preview_repaint(&self, on: bool, repaint: crate::viewer::Repaint) {
        if on {
            let mut slot = self.preview_tx.lock().unwrap();
            if slot.is_none() {
                let (ptx, prx) = std::sync::mpsc::sync_channel::<(Arc<[u8]>, Option<i64>)>(2);
                let (frame, kf) = (self.preview.clone(), self.preview_kf.clone());
                if std::thread::Builder::new()
                    .name("instscreen-preview".into())
                    .spawn(move || {
                        crate::viewer::decode_loop(prx, frame, Default::default(), repaint, kf)
                    })
                    .is_ok()
                {
                    *slot = Some(ptx);
                } else {
                    return;
                }
            }
            if !self.preview_on() {
                self.preview_kf.store(true, Relaxed);
            }
            self.preview_on.store(true, Relaxed);
        } else {
            self.preview_on.store(false, Relaxed);
            self.preview_tx.lock().unwrap().take();
            self.preview.lock().unwrap().take();
        }
    }

    /// (brokers connected, brokers configured) for the internet signaling.
    pub fn relay_status(&self) -> Option<(usize, usize)> {
        if let Some(r) = &self.relay {
            let c = r.connected.lock().unwrap();
            return Some((c.iter().filter(|x| **x).count(), c.len()));
        }
        // Borrowed owner publisher: same status, from its shared vector.
        self.relay_connected.as_ref().map(|connected| {
            let c = connected.lock().unwrap();
            (c.iter().filter(|x| **x).count(), c.len())
        })
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Relaxed)
    }

    /// Admission state of a session that joined somebody else's room
    /// (`None` for owner/ephemeral sessions, which arbitrate locally).
    pub(crate) fn admission_state(&self) -> Option<crate::relay::TransmitterState> {
        self.admission.as_ref().map(|client| client.state())
    }

    /// Starts a fresh admission attempt after a signed room full (or a
    /// lost grant): the previous attempt stops counting immediately.
    pub(crate) fn admission_retry(&self) -> bool {
        match &self.admission {
            Some(client) => {
                client.retry();
                true
            }
            None => false,
        }
    }
}

/// Admission authority for a session-owned relay: the fixed room's
/// persisted owner key and grant snapshot when this session holds the
/// lease, an in-memory authority for ephemeral rooms. The snapshot is
/// re-read here so every start seeds exactly what the previous epoch
/// persisted before emitting.
/// Local owner authority for a session with no relay to arbitrate
/// (explicit `--no-internet` CLI/GUI shares, or a relay that failed
/// to start): an independent epoch over the same local authority
/// rules — the fixed room's signer, seeded snapshot and persist
/// writer when this session holds the lease — self-admitting the
/// capture under the four-slot cap. The hub gate opens only with the
/// self grant, and a lost renewal closes every peer before the slot
/// could be reused.
fn local_owner_lease(
    hub: &Arc<Hub>,
    room: &Room,
    acquisition: Option<&crate::config::RoomAcquisition>,
) -> Arc<crate::relay::CaptureLease> {
    let epoch = crate::relay::new_presence_instance();
    // Snapshot seeding stays on the wall clock (restart semantics);
    // in-life slot decisions run on the monotonic life clock, and
    // the lease below reuses it.
    let mut authority = crate::relay::OwnerAdmission::new(
        &room.id,
        epoch,
        owner_authority_config(room, acquisition),
        crate::platform::clock::now_secs(),
    );
    authority.install_monotonic_life_clock();
    let authority = Arc::new(authority);
    let lease = crate::relay::CaptureLease::start(authority, Arc::new(AtomicBool::new(false)));
    hub.set_media_gate(lease.gate());
    let lost_hub = hub.clone();
    lease.set_on_lost(Arc::new(move || lost_hub.close_all()));
    // The capture is already running: retry through quarantine/full
    // in the background with the gate closed meanwhile.
    lease.admit_self_retry("dono-captura", crate::relay::TransmitterSource::Screen);
    lease
}

fn owner_authority_config(
    room: &Room,
    acquisition: Option<&crate::config::RoomAcquisition>,
) -> crate::relay::OwnerAdmissionConfig {
    let signer = acquisition
        .and_then(|a| a.admission_signer_hex())
        .and_then(crate::relay::signing_key_from_hex);
    // Anchor of this authority: the owner public key behind the signer
    // this session carries (empty only on the in-memory fallback).
    let anchor = acquisition
        .and_then(|a| a.admission_signer_hex())
        .and_then(crate::relay::pubkey_hex_from_private_hex)
        .unwrap_or_default();
    // A snapshot that cannot prove THIS room empty (missing after
    // initialization, corrupt, unreadable) seeds nothing but carries
    // the maximum-validity quarantine floor — never an empty room. A
    // snapshot bound to a previous (rotated-away) room seeds nothing
    // either, but without quarantine: that room's grants are not this
    // room's to lend, and this room starts empty by binding.
    let (seeded, blocked_until, persist) = match acquisition {
        // Sala fixa sem âncora derivável do signer (chave ausente/
        // inutilizável): nunca é evidência de rotação. O snapshot
        // nem é lido como Foreign nem sobrescrito — época inteira
        // fechada e persist que falha (rollback, nada emitido) até
        // a identidade comprovada voltar no próximo epoch.
        Some(a) if a.is_fixed() && anchor.is_empty() => {
            let persist: crate::relay::AdmissionPersist =
                Arc::new(|_| Err(anyhow::anyhow!("âncora do dono não comprovada")));
            (Vec::new(), u64::MAX, Some(persist))
        }
        Some(a) if a.is_fixed() => match crate::config::path() {
            Some(p) => {
                let log = crate::config::admission_log_path(&p);
                let (seeded, blocked_until) = crate::config::admission_seed_for_room(
                    &p,
                    room,
                    &anchor,
                    crate::platform::clock::now_secs(),
                    crate::relay::ADMISSION_TTL_SECS,
                    crate::relay::ADMISSION_CLOCK_MARGIN_SECS,
                );
                let persist_room = room.clone();
                let persist_anchor = anchor.clone();
                let persist: crate::relay::AdmissionPersist =
                    Arc::new(move |records: &[crate::relay::AdmissionGrantRecord]| {
                        crate::config::save_admission_snapshot_for(
                            &log,
                            &persist_room,
                            &persist_anchor,
                            records,
                        )
                    });
                (seeded, blocked_until, Some(persist))
            }
            None => (Vec::new(), 0, None),
        },
        _ => (Vec::new(), 0, None),
    };
    crate::relay::OwnerAdmissionConfig {
        signer,
        seeded,
        blocked_until,
        persist,
        ttl_secs: crate::relay::ADMISSION_TTL_SECS,
        clock_margin_secs: crate::relay::ADMISSION_CLOCK_MARGIN_SECS,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Regression for the Linux UI ABBA deadlock: holding `session.pipeline` (like the control
    /// loop) and reading `encoder_label()` (like `App::live`) must never contend on `pipeline`.
    #[test]
    fn encoder_label_is_lock_free_while_pipeline_is_locked() {
        let gpu = Arc::new(Gpu::new().expect("linux gpu"));
        let cfg = SessionConfig {
            screen: Some(crate::capture::test_source::source(320, 180)),
            webcam: None,
            preset: Preset {
                height: 180,
                fps: 15,
                kbps: 800,
            },
            audio: crate::audio::AudioMode::Off,
            upload_kbps: 5000,
            max_peers: 2,
            http_port: 0,
            relay: None,
            stats_csv: None,
            cursor: false,
            room: Room::generate(),
            room_acquisition: None,
        };
        let session = Session::start(gpu, cfg).expect("test session");
        let _pipeline_guard = session.pipeline.lock().unwrap();
        let _last_guard = session.last.lock().unwrap();
        let _upload_guard = session.hub.upload_kbps.lock().unwrap();
        let label = session.encoder_label();
        assert!(!label.is_empty());
        // Estado efetivo para a tela 1.2: camadas batem com out_size utilizável
        // e o aviso existe exatamente quando o fallback de software está ativo.
        let st = session.encoder_state();
        assert!(!st.layers.is_empty(), "{st:?}");
        assert_eq!(st.name, label);
        let usable = st.usable_info().expect("usable layer");
        assert_eq!((usable.width, usable.height), session.out_size());
        assert_eq!(st.software_fallback, session.encoder_warning().is_some());
        if st.software_fallback {
            assert_eq!(usable.height.min(720), usable.height);
            assert!(usable.fps <= 30, "software só até 720p30: {usable:?}");
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stopped.store(true, Relaxed);
        {
            let (lock, cv) = &*self.stop_signal;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        self.set_preview(false);
        self.stop_webcam_preview();
        // Close locally BEFORE any slot is freed: gate shut (every
        // route refuses new offers at reservation/insertion), peers
        // closed, LAN/relay listeners down — only then do the
        // admission client / leases publish their releases (joiner
        // client over its own broker connections; owner lease inside
        // the relay drop), so media is already stopped when the
        // arbiter may reuse the place.
        self.hub.media_gate_handle().store(false, Relaxed);
        self.hub.close_all();
        self.http.take();
        self.relay.take();
        if let Some(lease) = self.local_lease.take() {
            lease.release();
        }
        self.admission.take();
        self.audio.take();
        if let Some(c) = self.control.take() {
            let _ = c.join();
        }
        self.pipeline.lock().unwrap().take();
        {
            let mut ctl_guard = self.webcam_ctl.lock().unwrap();
            self.webcam_pipeline.lock().unwrap().take();
            *ctl_guard = None;
        }
        self.webcam_enc_state.lock().unwrap().take();
    }
}

#[cfg(test)]
mod room_rotation_tests {
    use super::*;

    #[test]
    fn audio_only_with_screen_webcam_alone_is_silent() {
        // Etapa 3, 2.1: Opus é da tela; webcam isolada nunca abre
        // áudio, mesmo com o chamador pedindo; com tela, intacto.
        use crate::audio::AudioMode;
        assert_eq!(
            session_audio(true, AudioMode::System),
            AudioMode::System,
            "com tela, o modo configurado vale"
        );
        assert_eq!(
            session_audio(false, AudioMode::System),
            AudioMode::Off,
            "webcam sozinha: sem microfone, sem Opus"
        );
        assert_eq!(session_audio(false, AudioMode::Off), AudioMode::Off);
    }

    #[test]
    fn silent_audio_warns_only_when_it_should_be_heard() {
        use super::audio_is_silent;
        use crate::audio::{AudioMode, SILENCE_WARNING};
        let on = AudioMode::ExcludeApps(vec!["discord".into()]);
        assert!(audio_is_silent(&on, Some(SILENCE_WARNING)));
        assert!(audio_is_silent(&on, None), "captura que não abriu");
        assert!(!audio_is_silent(&on, Some(SILENCE_WARNING / 2)));
        assert!(!audio_is_silent(&AudioMode::Off, Some(SILENCE_WARNING)));
        assert!(!audio_is_silent(&AudioMode::Off, None));
    }

    #[test]
    fn audio_reconfiguration_drops_webcam_only_and_applies_live_modes() {
        use super::{AudioReconfigAction, audio_reconfig_action};
        use crate::audio::AudioMode;

        // Webcam-only nunca abre nem mantém captura, mesmo com áudio já existente.
        for mode in [
            AudioMode::System,
            AudioMode::ExcludeApps(vec!["discord".into()]),
            AudioMode::Off,
        ] {
            for has_audio in [false, true] {
                assert_eq!(
                    audio_reconfig_action(false, has_audio, &mode),
                    AudioReconfigAction::Drop,
                    "webcam-only deve descartar o áudio ({mode:?}, has_audio={has_audio})"
                );
            }
        }

        // Com tela: Off reconfigura a captura existente in-place (preserva
        // encoder Opus e relógio RTP) ou é no-op quando não há captura; modo
        // ativo inicia ou reconfigura sem recriar.
        assert_eq!(
            audio_reconfig_action(true, true, &AudioMode::Off),
            AudioReconfigAction::Reconfigure
        );
        assert_eq!(
            audio_reconfig_action(true, false, &AudioMode::Off),
            AudioReconfigAction::Noop
        );
        assert_eq!(
            audio_reconfig_action(true, false, &AudioMode::System),
            AudioReconfigAction::Start
        );
        assert_eq!(
            audio_reconfig_action(true, true, &AudioMode::System),
            AudioReconfigAction::Reconfigure
        );
        assert_eq!(
            audio_reconfig_action(true, true, &AudioMode::ExcludeApps(vec!["zoom".into()])),
            AudioReconfigAction::Reconfigure
        );
        assert_eq!(
            audio_reconfig_action(true, false, &AudioMode::Apps(vec![(7, "game".into())])),
            AudioReconfigAction::Start
        );

        // A API pública do gêmeo Session continua idêntica nos dois SOs.
        let _: fn(&mut Session, AudioMode) -> anyhow::Result<()> = Session::reconfigure_audio;
        let _: fn(&Session) -> &AudioMode = Session::audio_mode;
        let _: fn(&Session) -> bool = Session::is_audio_legacy_fallback;
    }

    // Caminho real de configuração (sem GPU): preset -> Hub (capacidade) ->
    // alvo em kbps -> bps que o loop de controle manda ao encoder. Com
    // capacidade de sobra o 1080p60 fica na faixa de 8-12 Mbps; o teto global
    // é 70% do upload no total (sem divisão por espectador).
    #[test]
    fn capacity_caps_1080p60_target_and_allows_9mbps_with_headroom() {
        let preset = |height: u32, fps: u32| {
            Preset::ALL
                .iter()
                .map(|(_, p)| *p)
                .find(|p| p.height == height && p.fps == fps)
                .expect("preset")
        };
        let p1080 = preset(1080, 60);
        let hub = Hub::new(p1080.kbps, 100_000, 5, Arc::new(|| {}));
        assert_eq!(hub.target_kbps(), p1080.kbps);
        assert_eq!(
            next_encoder_bitrate(6_000, hub.target_kbps()),
            Some(p1080.kbps.saturating_mul(1000))
        );
        assert!((8_000_000..=12_000_000).contains(&(p1080.kbps * 1000)));
        // Sem divisão igualitária: o teto é 70% do upload no total
        // (20 Mbps -> 14 Mbps, acima do preset; 10 Mbps -> 7 Mbps),
        // nunca 70% dividido pelo número de espectadores.
        assert_eq!(crate::rtc::target_kbps(p1080.kbps, 20_000), p1080.kbps);
        assert_eq!(crate::rtc::target_kbps(p1080.kbps, 10_000), 7_000);
        // Modo menor não herda o piso de 8 Mbps do 1080p60.
        let p720 = preset(720, 30);
        assert_eq!(p720.kbps, 2500);
        assert_eq!(
            Hub::new(p720.kbps, 100_000, 5, Arc::new(|| {})).target_kbps(),
            2500
        );
    }

    // Revocation is admission, not parser syntax: once the host holds the new
    // token, an offer carrying the previous token is refused at the door (403),
    // while the current token gets past it to SDP handling (409 on this junk SDP).
    #[test]
    fn previous_room_token_is_denied_at_admission_after_rotation() {
        let hub = crate::rtc::Hub::new(4000, 0, 5, Arc::new(|| {}));
        let ask = |t: &str| {
            let body = serde_json::json!({ "sdp": "v=0", "name": "Convidado", "t": t }).to_string();
            crate::signal::handle_offer(
                &hub,
                "token-novo-sintetico",
                &body,
                crate::rtc::OfferRoute::Mqtt,
            )
        };
        let (code, resp) = ask("token-anterior-sintetico");
        assert_eq!(code, 403, "previous token must be denied: {resp}");
        let resp: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(
            resp["error"].as_str().unwrap().contains("Link inválido"),
            "{resp}"
        );
        let (code, resp) = ask("token-novo-sintetico");
        assert_eq!(code, 409, "current token must pass admission: {resp}");
    }

    // R1-2/R1-6: o estado de taxa aplicada do loop nasce na taxa
    // CONFIGURADA da camada titular -- numa sessão só-baixa de
    // software (preset 1080p60), `current` começa em 2_500, nunca nos
    // 9_000 do preset que ninguém pediu ao encoder.
    #[test]
    fn titular_initial_rate_is_usable_layer_not_preset() {
        // Nominal e inicial iguais nas partidas normais: o titular
        // nasce na taxa CONFIGURADA da camada utilizável (inicial ==
        // teto), nunca no preset que ninguém pediu ao encoder.
        let info = |nominal: &[(Layer, u32)], usable: Option<Layer>| {
            titular_info_from_layers(nominal, nominal, usable)
        };
        let low_only = [(Layer::Low, 2_500)];
        assert_eq!(
            info(&low_only, Some(Layer::Low)),
            Some(TitularInfo {
                layer: Layer::Low,
                nominal_kbps: 2_500,
                initial_kbps: 2_500,
            }),
            "só-baixa arranca na taxa baixa configurada, não no preset"
        );
        let dual = [(Layer::High, 9_000), (Layer::Low, 2_500)];
        assert_eq!(info(&dual, Some(Layer::High)).unwrap().layer, Layer::High);
        assert_eq!(info(&dual, Some(Layer::High)).unwrap().nominal_kbps, 9_000);
        assert_eq!(info(&dual, Some(Layer::Low)).unwrap().layer, Layer::Low);
        assert_eq!(info(&dual, None).unwrap().layer, Layer::High);
        assert_eq!(info(&[], Some(Layer::High)), None);
        // Fallback do titular: inicial real (1_000) separada do teto
        // nominal (2_500) na MESMA seleção de camada.
        let fb_nominal = [(Layer::Low, 2_500)];
        let fb_initial = [(Layer::Low, 1_000)];
        assert_eq!(
            titular_info_from_layers(&fb_nominal, &fb_initial, Some(Layer::Low)),
            Some(TitularInfo {
                layer: Layer::Low,
                nominal_kbps: 2_500,
                initial_kbps: 1_000,
            })
        );
    }

    fn encoder_state_for_test(
        kind: EncoderKind,
        name: &str,
        layers: &[(Layer, u32, u32)], // (layer, initial bps, nominal bps)
        software_fallback: bool,
    ) -> EncoderState {
        EncoderState {
            kind,
            name: name.into(),
            layers: layers
                .iter()
                .map(
                    |&(layer, bitrate, nominal_bitrate)| crate::encoder::LayerInfo {
                        layer,
                        width: 1280,
                        height: 720,
                        fps: 30,
                        bitrate,
                        nominal_bitrate,
                    },
                )
                .collect(),
            software_fallback,
        }
    }

    // Regressão da revisão (1): irmã Low aposentada, titular High o
    // MESMO produtor aplicado abaixo do nominal. A identidade do
    // titular não muda com a saída da irmã, então a aplicada é
    // preservada -- e, com o alvo ainda no orçamento que a capou,
    // nenhum pedido redundante sai para o encoder (a taxa que Hub/
    // CSV/BWE precificam continua a de fato solicitada).
    #[test]
    fn sister_retirement_preserves_titular_applied_without_new_request() {
        let dual = encoder_state_for_test(
            EncoderKind::Hardware,
            "VA-API H.264 (vah264enc)",
            &[
                (Layer::High, 9_000_000, 9_000_000),
                (Layer::Low, 2_500_000, 2_500_000),
            ],
            false,
        );
        let prev_info = titular_info(&dual).expect("titular dual");
        let prev_identity = titular_identity(&dual, &prev_info);
        // Mesmo produtor High, sem a irmã no estado vivo.
        let live = encoder_state_for_test(
            EncoderKind::Hardware,
            "VA-API H.264 (vah264enc)",
            &[(Layer::High, 9_000_000, 9_000_000)],
            false,
        );
        let live_info = titular_info(&live).expect("titular sozinha");
        let live_identity = titular_identity(&live, &live_info);
        assert_eq!(
            live_identity, prev_identity,
            "produtor titular idêntico: a irmã não o toca"
        );
        let current =
            titular_current_after_change(Some(&prev_identity), 7_000, &live_identity, &live_info);
        assert_eq!(current, 7_000, "aplicada preservada, não o nominal 9_000");
        assert_eq!(
            titular_applied_kbps(current, 7_000, live_info.nominal_kbps),
            None,
            "alvo inalterado: nenhum pedido redundante ao encoder"
        );
    }

    // Regressão da revisão (2): fallback VA -> OpenH264 do PRÓPRIO
    // titular com a aplicada do VA em 1_000 (orçamento capando). O
    // substituto arranca na inicial real clampada (1_000) -- nunca
    // no nominal anunciado como aplicado --, a baixa fica única, e
    // a subida até o teto nominal (2_500) continua possível pela
    // regra existente quando o alvo volta a subir.
    #[test]
    fn titular_fallback_rebases_on_initial_and_recovers_to_nominal() {
        let prev = encoder_state_for_test(
            EncoderKind::Hardware,
            "VA-API H.264 (vah264enc)",
            &[
                (Layer::High, 9_000_000, 9_000_000),
                (Layer::Low, 2_500_000, 2_500_000),
            ],
            false,
        );
        let prev_info = titular_info(&prev).expect("titular VA");
        let prev_identity = titular_identity(&prev, &prev_info);
        let live = encoder_state_for_test(
            EncoderKind::Software,
            "OpenH264 (software)",
            &[(Layer::Low, 1_000_000, 2_500_000)],
            true,
        );
        let live_info = titular_info(&live).expect("titular substituta");
        let live_identity = titular_identity(&live, &live_info);
        assert_eq!(live.usable_layer(), Some(Layer::Low));
        assert_eq!(live_info.initial_kbps, 1_000);
        assert_eq!(live_info.nominal_kbps, 2_500);
        assert_ne!(live_identity, prev_identity, "produtor substituto");
        let current =
            titular_current_after_change(Some(&prev_identity), 1_000, &live_identity, &live_info);
        assert_eq!(
            current, 1_000,
            "inicial real, nunca o nominal como aplicado"
        );
        // Orçamento ainda no fallback: nada a pedir (1_000 de fato).
        assert_eq!(
            titular_applied_kbps(current, 1_000, live_info.nominal_kbps),
            None
        );
        // Orçamento volta: a regra existente sobe até o teto nominal.
        assert_eq!(
            titular_applied_kbps(current, 2_500, live_info.nominal_kbps),
            Some(2_500),
            "recuperação até o teto, sem congelar na inicial"
        );
        // Mesmo teto/camada com produtor trocado (Low VA -> OpenH264):
        // identidade muda por kind/nome/inicial, então rebaseia nela.
        let prev_low = encoder_state_for_test(
            EncoderKind::Hardware,
            "VA-API H.264 (vah264lpenc)",
            &[(Layer::Low, 2_500_000, 2_500_000)],
            false,
        );
        let prev_low_info = titular_info(&prev_low).expect("low VA");
        let prev_low_identity = titular_identity(&prev_low, &prev_low_info);
        assert_eq!(
            titular_current_after_change(
                Some(&prev_low_identity),
                2_000,
                &live_identity,
                &live_info,
            ),
            1_000,
            "produtor novo sob a mesma tag/teto: inicial dele, não a aplicada anterior"
        );
    }

    // R2 (1.3): o tick publica a aplicada capada pelo orçamento
    // (dual 2_100 / só-baixa 1_050), mas a admissão continua
    // recusada nos dois modos porque o orçamento de 70% não
    // comporta a baixa nominal de 2_500 -- publicar a aplicada
    // honesta nunca vira admissão pela taxa mergulhada.
    #[test]
    fn tick_published_applied_below_nominal_low_still_refuses_admission() {
        let dual = Hub::new(9_000, 3_000, 5, Arc::new(|| {})); // orçamento 2_100
        dual.set_available_layers_with_applied(
            &[(Layer::High, 9_000), (Layer::Low, 2_500)],
            Some((Layer::High, 9_000)),
        );
        assert_eq!(
            crate::rtc::choose_layer(3_000, 0, dual.layer_rates(), dual.nominal_layer_rates()),
            None,
            "antes do tick: nem a baixa nominal cabe"
        );
        let applied = titular_applied_kbps(9_000, dual.target_kbps(), 9_000);
        assert_eq!(
            applied,
            Some(2_100),
            "tick pede o teto capado pelo orçamento"
        );
        dual.set_applied_titular_kbps(Layer::High, applied.unwrap());
        assert_eq!(
            dual.layer_rates(),
            crate::rtc::LayerRates {
                high_kbps: Some(2_100),
                low_kbps: Some(2_500),
            },
            "aplicada publicada com honestidade, irmã nominal intacta"
        );
        assert_eq!(dual.nominal_layer_rates().high_kbps, Some(9_000));
        assert_eq!(
            crate::rtc::choose_layer(3_000, 0, dual.layer_rates(), dual.nominal_layer_rates()),
            None,
            "depois do tick: piso nominal da baixa barra a admissão nova"
        );
        let low_only = Hub::new(9_000, 1_500, 5, Arc::new(|| {})); // orçamento 1_050
        low_only
            .set_available_layers_with_applied(&[(Layer::Low, 2_500)], Some((Layer::Low, 2_500)));
        assert_eq!(
            crate::rtc::choose_layer(
                1_500,
                0,
                low_only.layer_rates(),
                low_only.nominal_layer_rates()
            ),
            None
        );
        let applied = titular_applied_kbps(2_500, low_only.target_kbps(), 2_500);
        assert_eq!(applied, Some(1_050));
        low_only.set_applied_titular_kbps(Layer::Low, applied.unwrap());
        assert_eq!(low_only.layer_rates().low_kbps, Some(1_050));
        assert_eq!(low_only.nominal_layer_rates().low_kbps, Some(2_500));
        assert_eq!(
            crate::rtc::choose_layer(
                1_500,
                0,
                low_only.layer_rates(),
                low_only.nominal_layer_rates()
            ),
            None,
            "só-baixa: aplicada de 1_050 não admite abaixo do piso nominal"
        );
    }

    // R1-2: só publica a taxa de fato solicitada ao titular -- queda
    // e subida passam pela histerese atual (>10%), o clamp é o teto
    // nominal DA CAMADA TITULAR (a irmã não impõe nada aqui), e a
    // inicialização já no nominal não dispara pedido redundante.
    #[test]
    fn titular_applied_clamps_to_nominal_and_keeps_hysteresis() {
        // Queda de orçamento: 9_000 -> 7_000 pedidos de fato.
        assert_eq!(titular_applied_kbps(9_000, 7_000, 9_000), Some(7_000));
        // Subida/recuperação: volta ao nominal quando o alvo volta.
        assert_eq!(titular_applied_kbps(7_000, 9_000, 9_000), Some(9_000));
        // Inicialização no nominal (só-baixa 2_500): nada a pedir.
        assert_eq!(titular_applied_kbps(2_500, 2_500, 2_500), None);
        // Titular só-baixa: alvo global acima do seu teto é clampado
        // a 2_500 -- nunca publica 9_000 para o encoder de 2_500.
        assert_eq!(titular_applied_kbps(2_500, 9_000, 2_500), None);
        assert_eq!(titular_applied_kbps(1_750, 9_000, 2_500), Some(2_500));
        // Histerese atual preservada: dentro de 10% não toca o encoder.
        assert_eq!(titular_applied_kbps(9_000, 8_400, 9_000), None);
        assert_eq!(titular_applied_kbps(9_000, 8_000, 9_000), Some(8_000));
        // Piso do alvo (hub) respeitado: pedido abaixo do nominal
        // quando o orçamento capa -- sem fingir o nominal.
        assert_eq!(titular_applied_kbps(2_500, 750, 2_500), Some(750));
    }

    // Regressão R1 (ciclo de propriedade): a aresta Hub -> encoders
    // (callback de keyframe) é fraca. Com duas camadas reais de software
    // cujos sinks seguram o hub (a aresta direta Encoder -> thread ->
    // sink -> Hub), largar as referências externas tem de derrubar os
    // dois encoders — com `Arc` na célula, o ciclo Hub<->Encoder
    // reteria threads/MFTs até o fim do processo.
    #[test]
    fn hub_keyframe_callback_weak_cell_does_not_retain_two_encoders() {
        let cell: Arc<OnceLock<Vec<Weak<Encoder>>>> = Arc::new(OnceLock::new());
        let callback = encoder_keyframe_callback(cell.clone());
        let hub = Hub::new(4000, 0, 5, callback.clone());
        let make = |layer: Layer| -> Arc<Encoder> {
            let hub_sink = hub.clone();
            let cfg = crate::encoder::EncoderConfig {
                width: 640,
                height: 360,
                fps: 30,
                bitrate: 1_500_000,
                layer,
            };
            let sink = move |f: crate::encoder::EncodedFrame| {
                hub_sink.send_video_layer(
                    f.data.clone(),
                    f.capture_time,
                    f.keyframe,
                    f.layer,
                    f.producer,
                );
            };
            #[cfg(windows)]
            let enc = Encoder::start_software(cfg, sink).expect("software encoder");
            #[cfg(target_os = "linux")]
            let enc = Encoder::start_with(crate::media::venc::Override::Software, cfg, sink)
                .expect("software encoder");
            Arc::new(enc)
        };
        let encoders = vec![make(Layer::High), make(Layer::Low)];
        let weaks: Vec<Weak<Encoder>> = encoders.iter().map(Arc::downgrade).collect();
        let _ = cell.set(weaks.clone());
        callback();
        assert!(
            weaks.iter().all(|w| w.upgrade().is_some()),
            "encoders vivos com a célula populada"
        );
        drop(encoders);
        drop(hub);
        drop(cell);
        drop(callback);
        assert!(
            weaks.iter().all(|w| w.upgrade().is_none()),
            "ciclo Hub<->encoders reteria os dois encoders"
        );
    }

    // Etapa 3 (1.1), lado da sessão local do transmissor: reiniciar a
    // própria sessão e abrir a segunda fonte sob a mesma identidade não
    // tomam vaga nova — a identidade já admitida reusa a sua vaga mesmo
    // com a sala cheia (o seam de admissão em si está fixado em relay.rs).
    #[test]
    fn restarted_local_session_and_second_source_reuse_the_identity_slot() {
        use crate::relay::{
            AdmissionDecision, AdmissionRequest, TransmitterArbiter, TransmitterSource,
        };
        let mut arbiter = TransmitterArbiter::new("dono-epoch-100");
        let identity = "transmissor-desta-sessao";
        let ask = |arbiter: &mut TransmitterArbiter, attempt: &str, source: TransmitterSource| {
            arbiter.request(
                "broker-sintetico",
                &AdmissionRequest {
                    identity: identity.into(),
                    attempt: attempt.into(),
                    source,
                },
                1_000,
            )
        };
        let first = ask(&mut arbiter, "sessao-1", TransmitterSource::Screen);
        assert!(
            matches!(first, AdmissionDecision::Granted(_)),
            "primeira sessão admitida"
        );
        for other in ["transmissor-b", "transmissor-c", "transmissor-d"] {
            let decision = arbiter.request(
                "broker-sintetico",
                &AdmissionRequest {
                    identity: other.into(),
                    attempt: format!("attempt-{other}"),
                    source: TransmitterSource::Screen,
                },
                1_000,
            );
            assert!(
                matches!(decision, AdmissionDecision::Granted(_)),
                "{other} admitido"
            );
        }
        assert_eq!(arbiter.occupied(1_000), 4);
        // Sessão reiniciada (nova tentativa, mesma identidade): reusa a vaga.
        let restarted = ask(&mut arbiter, "sessao-2", TransmitterSource::Screen);
        assert!(
            matches!(restarted, AdmissionDecision::Granted(_)),
            "sessão reiniciada reusa a vaga"
        );
        // Segunda fonte local sob a mesma identidade: continua uma vaga.
        let webcam = ask(&mut arbiter, "sessao-2-webcam", TransmitterSource::Webcam);
        assert!(
            matches!(webcam, AdmissionDecision::Granted(_)),
            "webcam da mesma identidade admitida"
        );
        assert_eq!(
            arbiter.occupied(1_000),
            4,
            "reinício e segunda fonte não ocupam vaga nova"
        );
        let fifth = arbiter.request(
            "broker-sintetico",
            &AdmissionRequest {
                identity: "transmissor-e".into(),
                attempt: "attempt-e".into(),
                source: TransmitterSource::Screen,
            },
            1_000,
        );
        assert_eq!(fifth, AdmissionDecision::RoomFull);
    }
}

#[cfg(test)]
mod webcam_preview_contract_tests {
    use super::*;
    use crate::media::webcam::WebcamPreviewSlot;
    use std::sync::Arc;

    #[test]
    fn webcam_toggle_keeps_fixed_room_and_screen_intact() {
        let fixed_room = Room::generate();
        let expected_id = fixed_room.id.clone();
        let expected_token = fixed_room.token.clone();
        let screen = Source::Monitor {
            index: 0,
            name: "Tela principal".into(),
            w: 1920,
            h: 1080,
        };
        let camera = Source::Webcam {
            name: "Câmera de teste".into(),
            link: "test://webcam-0".into(),
        };
        let mut cfg = SessionConfig {
            screen: Some(screen.clone()),
            webcam: Some(camera.clone()),
            preset: Preset {
                height: 1080,
                fps: 60,
                kbps: 9_000,
            },
            audio: crate::audio::AudioMode::Off,
            upload_kbps: 20_000,
            max_peers: 2,
            http_port: 0,
            relay: None,
            stats_csv: None,
            cursor: false,
            room: fixed_room.clone(),
            room_acquisition: None,
        };
        assert_eq!(cfg.tracks(), (true, true));
        assert_eq!(cfg.room, fixed_room);
        assert!(cfg.room.has_generated_shape());

        cfg.webcam = None;
        assert_eq!(
            cfg.tracks(),
            (true, false),
            "webcam desligada mantém a tela"
        );
        assert_eq!(cfg.room.id, expected_id, "sala fixa preservada ao desligar");
        assert_eq!(
            cfg.room.token, expected_token,
            "token fixo preservado ao desligar"
        );
        assert_eq!(cfg.screen, Some(screen.clone()));

        cfg.webcam = Some(camera.clone());
        assert_eq!(cfg.tracks(), (true, true), "webcam religada ao vivo");
        assert_eq!(cfg.room.id, expected_id, "sala fixa preservada ao religar");
        assert_eq!(
            cfg.room.token, expected_token,
            "token fixo preservado ao religar"
        );
        assert_eq!(cfg.screen, Some(screen));
        assert_eq!(cfg.webcam, Some(camera));
    }

    #[test]
    fn shared_webcam_preview_buffer_tracks_latest_frame() {
        let slot = WebcamPreviewSlot::new();
        let shared = slot.frame_slot();
        assert!(shared.lock().unwrap().is_none());

        let first: Arc<[u8]> = vec![10; 2 * 4].into();
        let published = slot.publish(2, 1, first.clone()).expect("quadro válido");
        assert_eq!((published.width, published.height), (2, 1));

        let seen = shared
            .lock()
            .unwrap()
            .clone()
            .expect("quadro no buffer compartilhado");
        assert_eq!((seen.width, seen.height, seen.seq), (2, 1, 1));
        assert_eq!(&*seen.rgba, &*first);

        let second: Arc<[u8]> = vec![20; 3 * 4].into();
        let published = slot.publish(1, 3, second.clone()).expect("quadro válido");
        assert_eq!(published.seq, 2);

        let seen = shared.lock().unwrap().clone().expect("quadro mais recente");
        assert_eq!((seen.width, seen.height, seen.seq), (1, 3, 2));
        assert_eq!(&*seen.rgba, &*second);
    }

    #[test]
    fn webcam_preview_clears_deterministically_on_disable_and_exit() {
        let slot = WebcamPreviewSlot::new();
        let shared = slot.frame_slot();
        let rgba: Arc<[u8]> = vec![30; 2 * 2 * 4].into();
        let weak = Arc::downgrade(&rgba);
        slot.publish(2, 2, rgba).expect("quadro válido");
        assert!(shared.lock().unwrap().is_some());

        slot.clear();
        assert!(!slot.is_active(), "webcam desligada sem frame ativo");
        assert!(
            shared.lock().unwrap().is_none(),
            "buffer compartilhado limpo ao desligar"
        );
        assert!(
            weak.upgrade().is_none(),
            "bytes do preview liberados ao desligar"
        );

        let next = slot.publish(1, 1, vec![1, 2, 3, 4]).expect("quadro válido");
        assert!(next.seq > 1, "religar a webcam retoma a sequência");
        let next_weak = Arc::downgrade(&next.rgba);
        drop(next);
        assert!(
            next_weak.upgrade().is_some(),
            "novo quadro ativo após religar"
        );
        drop(shared);
        drop(slot);
        assert!(
            next_weak.upgrade().is_none(),
            "buffer e frame liberados ao sair"
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod live_webcam_session_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(value) = f() {
                return Some(value);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn cfg_with(webcam: Option<Source>) -> SessionConfig {
        SessionConfig {
            screen: Some(crate::capture::test_source::source(320, 180)),
            webcam,
            preset: Preset {
                height: 180,
                fps: 15,
                kbps: 800,
            },
            audio: crate::audio::AudioMode::Off,
            upload_kbps: 5000,
            max_peers: 2,
            http_port: 0,
            relay: None,
            stats_csv: None,
            cursor: false,
            room: Room::generate(),
            room_acquisition: None,
        }
    }

    #[test]
    fn webcam_toggle_preserves_fixed_room_http_and_screen() {
        let broken_cam = Source::Webcam {
            name: "Câmera de teste".into(),
            link: "/dev/instscreen-no-such-video".into(),
        };
        let cfg = cfg_with(Some(broken_cam));
        let expected_room = cfg.room.clone();
        let mut session =
            Session::start(Arc::new(Gpu::new().expect("linux gpu")), cfg).expect("sessão");
        assert_eq!(session.tracks(), (true, false));
        let lan = session.lan_links.clone();
        let out = session.out_size();
        let label = session.encoder_label();

        session
            .set_webcam_enabled(false)
            .expect("desligar webcam já desligada é idempotente");
        assert_eq!(session.tracks(), (true, false));
        assert!(
            session.set_webcam_enabled(true).is_err(),
            "webcam inválida não pode ligar"
        );
        assert_eq!(session.tracks(), (true, false));
        assert_eq!(
            session.room.id, expected_room.id,
            "sala fixa preservada ao alternar WEBCAM ON/OFF"
        );
        assert_eq!(session.room.token, expected_room.token);
        assert_eq!(
            session.lan_links, lan,
            "mesmo servidor HTTP/sala, sem reiniciar"
        );
        assert_eq!(session.out_size(), out, "tela intacta");
        assert_eq!(session.encoder_label(), label, "mesmo encoder da tela");
        assert!(!session.is_stopped());
    }

    #[test]
    fn session_webcam_preview_publishes_and_clears_on_disable_and_exit() {
        let link = "test://webcam-track-preview";
        let before = crate::webcam::test_track_open_count(link);
        let mut cfg = cfg_with(Some(Source::Webcam {
            name: "Câmera de teste".into(),
            link: link.into(),
        }));
        cfg.screen = None;
        let session =
            Session::start(Arc::new(Gpu::new().expect("linux gpu")), cfg).expect("sessão webcam");
        assert_eq!(session.tracks(), (false, true));
        assert!(session.webcam_preview().lock().unwrap().is_none());

        let frame = wait_until(Duration::from_secs(5), || {
            session.webcam_preview().lock().unwrap().clone()
        })
        .expect("quadro na prévia da sessão vindo da faixa webcam");
        assert!(frame.width > 0 && frame.height > 0);
        assert_eq!(
            frame.rgba.len(),
            frame.width as usize * frame.height as usize * 4
        );
        assert_eq!(session.webcam_preview_error(), None);
        let first_seq = frame.seq;
        drop(frame);

        let next = wait_until(Duration::from_secs(2), || {
            session
                .webcam_preview()
                .lock()
                .unwrap()
                .clone()
                .filter(|f| f.seq > first_seq)
        })
        .expect("prévia continua publicando quadros");
        assert!(next.seq > first_seq);
        drop(next);
        assert_eq!(
            crate::webcam::test_track_open_count(link),
            before + 1,
            "a transmissão ao vivo abre a câmera uma única vez"
        );

        session
            .set_webcam_preview(Some(link))
            .expect("prévia já ligada permanece ligada");
        assert_eq!(
            crate::webcam::test_track_open_count(link),
            before + 1,
            "set_webcam_preview não abre uma segunda captura da câmera"
        );

        let frame = wait_until(Duration::from_secs(2), || {
            session.webcam_preview().lock().unwrap().clone()
        })
        .expect("quadro antes de parar");
        let weak = Arc::downgrade(&frame.rgba);
        drop(frame);
        session.set_webcam_preview(None).expect("para prévia");
        assert!(session.webcam_preview().lock().unwrap().is_none());
        assert!(
            weak.upgrade().is_none(),
            "bytes do preview liberados ao desligar a prévia"
        );

        session
            .set_webcam_preview(Some(link))
            .expect("religa prévia");
        let frame = wait_until(Duration::from_secs(5), || {
            session.webcam_preview().lock().unwrap().clone()
        })
        .expect("quadro ao religar");
        assert_eq!(
            crate::webcam::test_track_open_count(link),
            before + 1,
            "religar a prévia não reabre a câmera"
        );
        let live_weak = Arc::downgrade(&frame.rgba);
        drop(frame);
        drop(session);
        assert!(
            live_weak.upgrade().is_none(),
            "bytes do preview liberados ao sair da sessão"
        );
    }

    #[test]
    fn session_preview_does_not_open_second_camera_and_disable_clears() {
        let mut session = Session::start(Arc::new(Gpu::new().expect("linux gpu")), cfg_with(None))
            .expect("sessão");
        session
            .set_webcam_preview(Some("test://webcam-ok"))
            .expect("sem faixa webcam não abre captura");
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            session.webcam_preview_frame().is_none(),
            "sem faixa webcam a prévia não publica nem abre segunda câmera"
        );

        let rgba: Arc<[u8]> = vec![7; 2 * 2 * 4].into();
        let weak = Arc::downgrade(&rgba);
        session
            .webcam_preview_slot
            .publish(2, 2, rgba)
            .expect("quadro manual válido");
        assert!(session.webcam_preview_frame().is_some());
        session
            .set_webcam_enabled(false)
            .expect("desligar webcam já desligada é idempotente");
        assert!(session.webcam_preview().lock().unwrap().is_none());
        assert!(
            weak.upgrade().is_none(),
            "set_webcam_enabled(false) limpa o buffer da prévia"
        );
        assert_eq!(session.webcam_preview_error(), None);
    }
}

/// Need a monitor and a GPU encoder: `cargo test live_webcam -- --ignored --test-threads=1`.
#[cfg(all(test, windows))]
mod live_webcam_tests {
    use super::*;

    fn session(webcam: Option<Source>, screen: bool) -> Session {
        let screen = screen.then(|| crate::capture::monitors().remove(0));
        let cfg = SessionConfig {
            screen,
            webcam,
            preset: Preset {
                height: 1080,
                fps: 60,
                kbps: 8000,
            },
            audio: crate::audio::AudioMode::Off,
            upload_kbps: 20_000,
            max_peers: 2,
            http_port: 0,
            relay: None,
            stats_csv: None,
            cursor: false,
            room: Room::generate(),
            room_acquisition: None,
        };
        Session::start(Arc::new(Gpu::new().unwrap()), cfg).expect("sessão")
    }

    fn wait(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !ready() {
            assert!(Instant::now() < deadline, "tempo esgotado: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn broken_webcam(link: &str) -> Source {
        crate::webcam::set_test_size(link, (1280, 720));
        Source::Webcam {
            name: "Quebrada".into(),
            link: link.into(),
        }
    }

    #[test]
    #[ignore]
    fn live_webcam_that_never_opens_leaves_the_screen_on() {
        let s = session(Some(broken_webcam("quebrada-1")), true);
        assert!(s.webcam_enabled());
        wait("webcam retirada", || !s.webcam_enabled());
        wait("motivo publicado", || s.take_webcam_open_error().is_some());
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!s.is_stopped(), "a tela precisa continuar no ar");
        assert_eq!(s.tracks(), (true, false));
    }

    #[test]
    #[ignore]
    fn live_webcam_alone_that_never_opens_ends_with_the_reason() {
        let s = session(Some(broken_webcam("quebrada-2")), false);
        wait("fim da sessão", || s.is_stopped());
        let reason = s.end_reason.lock().unwrap().clone().unwrap_or_default();
        assert!(reason.contains("abrir a webcam"), "{reason}");
    }

    /// Needs a camera too.
    #[test]
    #[ignore]
    fn live_webcam_toggle_never_blocks_the_ui_thread() {
        let camera = crate::webcam::list().into_iter().next().expect("webcam");
        let Source::Webcam { link, .. } = &camera else {
            unreachable!()
        };
        crate::webcam::size(link).unwrap();
        // Stopping waits for the preview frame being converted: ~15 ms optimized, ~300 ms in debug.
        let limit = Duration::from_millis(if cfg!(debug_assertions) { 600 } else { 100 });
        let t = Instant::now();
        let mut s = session(Some(camera.clone()), true);
        println!("início tela+webcam {:?}", t.elapsed());
        for round in 0..3 {
            wait("prévia da webcam", || s.webcam_preview_frame().is_some());
            let t = Instant::now();
            s.set_webcam_enabled(false).unwrap();
            let off = t.elapsed();
            let t = Instant::now();
            s.set_webcam_enabled(true).unwrap();
            let on = t.elapsed();
            println!("rodada {round}: desligar {off:?}, ligar {on:?}");
            assert!(off < limit && on < limit, "desligar {off:?}, ligar {on:?}");
        }
        wait("prévia da webcam", || s.webcam_preview_frame().is_some());
        let t = Instant::now();
        drop(s);
        println!("encerrar {:?}", t.elapsed());
        let t = Instant::now();
        let s = session(Some(camera), false);
        println!("início só webcam {:?}", t.elapsed());
        wait("prévia da webcam", || s.webcam_preview_frame().is_some());
    }
}
