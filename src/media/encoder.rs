//! Portable (platform-neutral) encoder types and Annex-B helpers.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// One simulcast-style output layer derived from the same capture. `High`
/// is the primary (preset) stream; `Low` is the capped 720p30-friendly
/// sibling a constrained viewer can switch to (selection lands in 1.2).
/// Every encoder and every [`EncodedFrame`] carries its layer so outputs
/// of the two independent encoders are never interleaved by mistake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Layer {
    High,
    Low,
}

impl Layer {
    /// Stable short name for logs/UI state (`"alta"` / `"baixa"`).
    pub fn name(self) -> &'static str {
        match self {
            Layer::High => "alta",
            Layer::Low => "baixa",
        }
    }
}

/// Explicit role of one independently-negotiated video track in a
/// session (etapa 3, 2.1): the screen share and the webcam are
/// separate tracks under the same identity/slot, never alternatives
/// feeding one sender. Layer selection, keyframe protection and
/// pressure are kept per track (see `rtc::Hub`); the screen track
/// alone carries the PC Opus audio, the webcam track never does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Track {
    Screen,
    Webcam,
}

#[allow(dead_code)] // contract surface for the 2.2 viewer/UI work (labels in logs and negotiation)
impl Track {
    /// Stable short name for logs/UI state and negotiation labels
    /// (`"tela"` / `"webcam"`).
    pub fn name(self) -> &'static str {
        match self {
            Track::Screen => "tela",
            Track::Webcam => "webcam",
        }
    }

    /// The other track role.
    pub fn other(self) -> Track {
        match self {
            Track::Screen => Track::Webcam,
            Track::Webcam => Track::Screen,
        }
    }
}

/// Height ceiling of the software fallback layer (H.264 in software is
/// only offered up to 720p30 when no GPU encoder is available).
pub const SOFTWARE_MAX_HEIGHT: u32 = 720;
/// Frame-rate ceiling of the software fallback layer.
pub const SOFTWARE_MAX_FPS: u32 = 30;
/// Bitrate ceiling of the software fallback layer (the 720p30 preset rate).
pub const SOFTWARE_LOW_BITRATE_BPS: u32 = 2_500_000;

#[cfg_attr(target_os = "linux", allow(dead_code))] // constructed by the Windows backend; Linux backend comes later
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// Output layer this config encodes (stamped on every emitted frame).
    pub layer: Layer,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
            bitrate: SOFTWARE_LOW_BITRATE_BPS,
            layer: Layer::Low,
        }
    }
}

/// One layer to encode: a [`Layer`] tag plus the config that produces it.
/// Construction always rewrites `cfg.layer` to match the tag, so a spec
/// can never describe one layer while encoding another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerSpec {
    pub layer: Layer,
    pub cfg: EncoderConfig,
}

impl LayerSpec {
    pub fn new(layer: Layer, mut cfg: EncoderConfig) -> Self {
        cfg.layer = layer;
        Self { layer, cfg }
    }

    pub fn width(&self) -> u32 {
        self.cfg.width
    }

    pub fn height(&self) -> u32 {
        self.cfg.height
    }

    pub fn fps(&self) -> u32 {
        self.cfg.fps.max(1)
    }
}

/// The software-fallback version of one spec: the same picture capped to
/// at most 720p30 (and the 720p30 preset bitrate), tagged [`Layer::Low`].
/// Dimensions only ever shrink (aspect kept, even-aligned), so a spec
/// already inside the cap keeps its size.
pub fn software_low_config(cfg: EncoderConfig) -> EncoderConfig {
    let (w, h) = if cfg.height > SOFTWARE_MAX_HEIGHT {
        let w =
            (u64::from(cfg.width) * u64::from(SOFTWARE_MAX_HEIGHT) / u64::from(cfg.height)) as u32;
        ((w & !1).max(2), SOFTWARE_MAX_HEIGHT)
    } else {
        (cfg.width, cfg.height)
    };
    EncoderConfig {
        width: w,
        height: h,
        fps: cfg.fps.clamp(1, SOFTWARE_MAX_FPS),
        bitrate: if cfg.bitrate == 0 {
            SOFTWARE_LOW_BITRATE_BPS
        } else {
            cfg.bitrate.min(SOFTWARE_LOW_BITRATE_BPS)
        },
        layer: Layer::Low,
    }
}

/// Config a hardware encoder switches to when it gives up (VA-API init
/// refused, runtime `poll_error`/stall): the software fallback of `cfg`
/// at the *current* rate, still capped at 720p30/2.5 Mbps. A 1080p60
/// config at 9 Mbps therefore becomes a 720p30 `Low` at 2.5 Mbps — never
/// a software 1080p60. A config already inside the cap keeps its size.
#[cfg_attr(not(test), allow(dead_code))] // used by the Linux backend; pinned by tests elsewhere
pub fn software_fallback_config(cfg: EncoderConfig, current_bps: u32) -> EncoderConfig {
    software_low_config(EncoderConfig {
        bitrate: current_bps,
        ..cfg
    })
}

/// Nominal ceiling (bps) a runtime software fallback of `cfg` may
/// later climb back to: the software-low cap of the ORIGINAL config
/// (`min(cfg.bitrate, 2.5 Mbps)`, or 2.5 Mbps for a zero config),
/// computed WITHOUT the current applied rate. It is deliberately
/// independent of [`software_fallback_config`]'s bitrate -- the
/// fallback encoder starts at the real clamped current rate (which
/// may be far below this ceiling when the budget had capped the
/// hardware rate), but future rate requests must still be able to
/// recover up to this ceiling instead of being frozen at the
/// fallback's initial rate forever.
#[cfg_attr(not(test), allow(dead_code))] // used by the Linux backend; pinned by tests elsewhere
pub fn software_fallback_nominal_bps(cfg: EncoderConfig) -> u32 {
    software_fallback_config(cfg, cfg.bitrate).bitrate
}

/// Which engine class is producing the usable stream: a GPU encoder
/// (Media Foundation hardware MFT / VA-API) or a software encoder
/// (Media Foundation sync MFT / OpenH264). Platform backends map their
/// own selections onto this so the session state reads the same on both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderKind {
    Hardware,
    Software,
}

impl EncoderKind {
    pub fn is_software(self) -> bool {
        matches!(self, EncoderKind::Software)
    }

    /// Short label for logs/UI state (`"hardware"` / `"software"`).
    #[cfg_attr(not(test), allow(dead_code))] // used by tests today; 1.2 UI logs will read it
    pub fn name(self) -> &'static str {
        match self {
            EncoderKind::Hardware => "hardware",
            EncoderKind::Software => "software",
        }
    }
}

/// Warning surfaced to the source-selection/share screen (1.2) while the
/// software fallback is in effect: no GPU encoder, so the session is
/// capped at a single 720p30 layer.
#[cfg_attr(not(test), allow(dead_code))] // read by the 1.2 screen via `EncoderState::warning`; pinned by tests today
pub const SOFTWARE_FALLBACK_WARNING: &str =
    "Sem encoder de GPU: codificando em software (até 720p30)";

/// Effective shape of one produced layer (what the session state exposes
/// to the 1.2 screen): its tag plus the output mode its encoder was
/// started with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerInfo {
    pub layer: Layer,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Rate this encoder STARTED at now (bps): the configured rate
    /// for a normally-started encoder, and -- after a runtime
    /// VA-API -> OpenH264 fallback of the titular -- the real rate
    /// the software encoder actually starts at (the hardware rate
    /// at fallback, clamped to the software space). It is the
    /// initial APPLIED rate of a (re)created producer, never a
    /// ceiling: on a healthy encoder it stays the start config
    /// even while the session applies lower/higher requested rates
    /// on top (those live in the session/Hub, not here).
    pub bitrate: u32,
    /// Nominal configured ceiling (bps) future requests to this
    /// encoder may climb to. Equal to `bitrate` for a
    /// normally-started encoder; after the titular's runtime
    /// fallback it stays the software-low nominal of the original
    /// config (see [`software_fallback_nominal_bps`]) while
    /// `bitrate` drops to the real initial fallback rate -- the two
    /// are published together, under one snapshot, so a consumer
    /// can tell the applied start rate from the recovery ceiling
    /// and never has to announce the nominal as applied (nor freeze
    /// recovery at the initial rate). `0` reads as `bitrate` (see
    /// [`LayerInfo::nominal_bps`]).
    pub nominal_bitrate: u32,
}

impl LayerInfo {
    /// Nominal ceiling in bps (`nominal_bitrate`, falling back to
    /// the start `bitrate` when unset/`0`).
    pub(crate) fn nominal_bps(&self) -> u32 {
        if self.nominal_bitrate > 0 {
            self.nominal_bitrate
        } else {
            self.bitrate
        }
    }
}

impl From<LayerSpec> for LayerInfo {
    fn from(spec: LayerSpec) -> Self {
        Self {
            layer: spec.layer,
            width: spec.width(),
            height: spec.height(),
            fps: spec.fps(),
            bitrate: spec.cfg.bitrate,
            nominal_bitrate: spec.cfg.bitrate,
        }
    }
}

/// Snapshot of the encoder actually in effect for a session: the engine
/// class and display name of the usable stream, every layer that was
/// successfully started, and whether the capped software fallback is the
/// reason there is no high layer. Built once by each pipeline twin at
/// start (the Linux twin refreshes name/kind live on a runtime
/// VA-API -> OpenH264 fallback; see `Session::encoder_state`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderState {
    pub kind: EncoderKind,
    pub name: String,
    pub layers: Vec<LayerInfo>,
    pub software_fallback: bool,
}

impl EncoderState {
    // Built by the Windows pipeline at start; the Linux pipeline/
    // session rebuild state from live runtimes instead (`from_runtimes`).
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn new(
        kind: EncoderKind,
        name: String,
        specs: &[LayerSpec],
        software_fallback: bool,
    ) -> Self {
        Self {
            kind,
            name,
            layers: specs.iter().copied().map(LayerInfo::from).collect(),
            software_fallback,
        }
    }

    /// The layer the current RTC sender consumes: `High` when that
    /// encoder exists, otherwise the sole available layer (the software
    /// fallback's `Low`). Frames of any other layer are produced for 1.2
    /// but never interleaved into the current sender.
    pub fn usable_layer(&self) -> Option<Layer> {
        self.usable_info().map(|i| i.layer)
    }

    pub fn usable_info(&self) -> Option<&LayerInfo> {
        self.layers
            .iter()
            .find(|i| i.layer == Layer::High)
            .or_else(|| self.layers.first())
    }

    #[cfg_attr(not(test), allow(dead_code))] // per-layer lookup for 1.2 selection; tests pin it today
    pub fn layer_info(&self, layer: Layer) -> Option<&LayerInfo> {
        self.layers.iter().find(|i| i.layer == layer)
    }

    /// The warning the source-selection screen shows while the software
    /// fallback caps the session at 720p30 (`None` on hardware).
    #[cfg_attr(not(test), allow(dead_code))] // read by the 1.2 screen; pinned by tests today
    pub fn warning(&self) -> Option<&'static str> {
        self.software_fallback.then_some(SOFTWARE_FALLBACK_WARNING)
    }

    /// Effective state rebuilt from the live encoders: one
    /// [`LayerRuntime`] per encoder object, in plan order, each carrying
    /// its *current* output shape (a hardware encoder that fell back to
    /// software reports the capped `Low` config it now encodes at).
    /// The first runtime per layer wins — when the high encoder falls
    /// back it becomes the sole `Low` producer and the pipeline stops
    /// feeding/suppressing the original low sibling, so a duplicate
    /// `Low` runtime here is that suppressed sibling and is dropped.
    /// A software `Low` runtime beside a healthy `High` is a low sibling
    /// that fell alone at runtime: the pipeline retires it (no feeding,
    /// no emission), so it is dropped here too — never announced as an
    /// available layer. The healthy `High` runtime itself is passed
    /// through untouched (same layer/nominal/start-rate/kind/name), so
    /// the session can recognize the titular producer as unchanged and
    /// preserve its applied rate when the sibling's retirement is
    /// published. Usable is `High` when a high runtime exists,
    /// else the first layer; kind/name are the usable runtime's (a
    /// healthy high never reports software just because the low sibling
    /// fell back). `software_fallback` (and its warning) is set exactly
    /// when the usable stream is the capped software `Low`. A runtime
    /// fallback runtime carries its real initial rate in
    /// `LayerInfo::bitrate` and the independent nominal ceiling in
    /// `LayerInfo::nominal_bitrate`, both from the same snapshot.
    pub fn from_runtimes(runtimes: &[LayerRuntime]) -> Self {
        let mut deduped: Vec<&LayerRuntime> = Vec::new();
        for rt in runtimes {
            if deduped.iter().any(|r| r.info.layer == rt.info.layer) {
                continue;
            }
            deduped.push(rt);
        }
        let has_high = deduped.iter().any(|r| r.info.layer == Layer::High);
        let layers: Vec<LayerInfo> = deduped
            .iter()
            .filter(|r| !(has_high && r.info.layer == Layer::Low && r.kind.is_software()))
            .map(|r| r.info)
            .collect();
        let usable = deduped
            .iter()
            .find(|r| r.info.layer == Layer::High)
            .or_else(|| deduped.first())
            .copied();
        match usable {
            Some(u) => Self {
                kind: u.kind,
                name: u.name.clone(),
                software_fallback: u.kind.is_software() && u.info.layer == Layer::Low,
                layers,
            },
            None => Self {
                kind: EncoderKind::Hardware,
                name: String::new(),
                layers,
                software_fallback: false,
            },
        }
    }
}

/// Live snapshot of one encoder object: the shape it is encoding at
/// *now* (post-fallback configs included), its engine class and its
/// live display name. [`EncoderState::from_runtimes`] rebuilds the
/// session state from these so a runtime fallback updates layers,
/// warning and usable selection together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerRuntime {
    pub info: LayerInfo,
    pub kind: EncoderKind,
    pub name: String,
}

/// Shared gate deciding which layer's access units may reach the current
/// (single-stream) RTC sender and preview decoder. [`UsableLayer::new`]
/// starts selected on `High`, the usual primary, for callers that stamp
/// before any frame can flow. The session and the bench dump instead use
/// [`UsableLayer::new_unselected`]: the pipeline starts capture/encoders
/// before it returns the effective usable layer, so a gate holding a
/// guessed layer could discard the first (decodable) AU and then pass
/// reference-less P-frames. Unselected accepts nothing; the caller then
/// [`select_initial`](UsableLayer::select_initial)s the pipeline's layer
/// (and forces a keyframe), and only that layer's first decodable AU
/// (IDR+SPS/PPS) passes. Access units of the other layer keep flowing
/// to the sink for 1.2 but are dropped here, so the two independent
/// bitstreams are never interleaved into one receiver.
///
/// A runtime bitstream switch (the usable hardware encoder fell back to
/// the capped software `Low`) is *armed* with [`UsableLayer::request_switch`]
/// and only completes at the first decodable access unit of the new
/// layer: a keyframe carrying an IDR slice plus SPS/PPS
/// ([`UsableLayer::accept_frame`]). Until that AU every access unit —
/// old-layer tail frames and new-layer non-IDR frames alike — is
/// dropped, so the receiver never sees the two bitstreams interleaved
/// and never decodes a P-frame whose reference chain it never received.
/// Provenance of that completing AU is the pipeline's job, not this
/// gate's: both the substitute producer (the former high encoder
/// object) and the suppressed low sibling emit `Low` after a fallback,
/// so the session arms the switch through the pipeline's serialized
/// boundary (`arm_usable_switch` on the shared delivery lock, only
/// once the fallback flag is raised) — a sibling AU in flight at the
/// fallback can therefore never reach this gate as the switch's first
/// AU, and the first decodable `Low` AU to arrive here is the
/// substitute's.
#[derive(Debug)]
struct GateState {
    current: Layer,
    pending: Option<Layer>,
    selected: bool,
    awaiting_first_decodable: bool,
}

#[derive(Debug)]
pub struct UsableLayer {
    state: std::sync::Mutex<GateState>,
}

impl Default for UsableLayer {
    fn default() -> Self {
        Self {
            state: std::sync::Mutex::new(GateState {
                current: Layer::High,
                pending: None,
                selected: true,
                awaiting_first_decodable: false,
            }),
        }
    }
}

impl UsableLayer {
    #[cfg_attr(not(test), allow(dead_code))] // production gates start unselected; tests pin this default
    pub fn new() -> Self {
        Self::default()
    }

    /// Gate with no layer selected yet: accepts nothing until
    /// [`select_initial`](UsableLayer::select_initial) names the usable
    /// layer. For callers whose pipeline starts producing frames before
    /// it reports that layer (session, bench dump).
    pub fn new_unselected() -> Self {
        Self {
            state: std::sync::Mutex::new(GateState {
                current: Layer::High,
                pending: None,
                selected: false,
                awaiting_first_decodable: false,
            }),
        }
    }

    /// Announce the usable layer once the pipeline is up: from now on
    /// only that layer's first decodable AU passes (everything earlier —
    /// including a first IDR dropped while unselected, and any P-frames
    /// before it — is discarded). The caller forces a keyframe right
    /// after selecting, so that AU arrives promptly.
    pub fn select_initial(&self, layer: Layer) {
        if let Ok(mut s) = self.state.lock() {
            s.current = layer;
            s.pending = None;
            s.selected = true;
            s.awaiting_first_decodable = true;
        }
    }

    /// Stamp the usable layer at pipeline start (no switch pending).
    /// On an unselected gate this behaves like `select_initial` (the
    /// first decodable AU still has to pass); on a selected gate it is
    /// the legacy immediate stamp the tests exercise.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set(&self, layer: Layer) {
        if let Ok(mut s) = self.state.lock() {
            let was_selected = s.selected;
            s.current = layer;
            s.pending = None;
            s.selected = true;
            if !was_selected {
                s.awaiting_first_decodable = true;
            }
        }
    }

    pub fn get(&self) -> Layer {
        self.state.lock().map(|s| s.current).unwrap_or(Layer::High)
    }

    /// Layer a switch is armed towards, if any.
    pub fn pending(&self) -> Option<Layer> {
        self.state.lock().ok().and_then(|s| s.pending)
    }

    /// Arm a runtime switch to `layer`: from now on only the first
    /// decodable AU of that layer passes (see [`UsableLayer::accept_frame`]).
    /// Arming the layer already current is a no-op. Callers on the
    /// sending path arm via the pipeline's serialized boundary (see the
    /// type docs), never directly from a thread racing delivery.
    pub fn request_switch(&self, layer: Layer) {
        if let Ok(mut s) = self.state.lock()
            && s.selected
            && s.current != layer
        {
            s.pending = Some(layer);
        }
    }

    /// Layer-only acceptance (no pending switch and no decodable-start
    /// wait in flight). Frame-aware callers should prefer
    /// [`accept_frame`](UsableLayer::accept_frame).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn accepts(&self, layer: Layer) -> bool {
        self.state
            .lock()
            .map(|s| {
                s.selected
                    && !s.awaiting_first_decodable
                    && s.pending.is_none()
                    && s.current == layer
            })
            .unwrap_or(false)
    }

    /// Frame-aware acceptance for the sending path: completes an armed
    /// switch only at a keyframe AU with IDR + SPS + PPS of the target
    /// layer (that AU passes, everything before it is dropped). While
    /// the initial selection is still awaiting its first decodable AU,
    /// the same rule applies to the selected layer.
    pub fn accept_frame(&self, frame: &EncodedFrame) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return false;
        };
        if !s.selected {
            return false;
        }
        fn decodable(frame: &EncodedFrame) -> bool {
            is_decodable_start(frame.keyframe, &frame.data)
        }
        if let Some(target) = s.pending {
            if frame.layer == target && decodable(frame) {
                s.current = target;
                s.pending = None;
                s.awaiting_first_decodable = false;
                return true;
            }
            return false;
        }
        if s.awaiting_first_decodable {
            if frame.layer == s.current && decodable(frame) {
                s.awaiting_first_decodable = false;
                return true;
            }
            return false;
        }
        frame.layer == s.current
    }
}

/// Minimum spacing between IDR emissions on one layer (all requesters summed).
pub const IDR_MIN_INTERVAL_MS: u64 = 1_000;
/// Safety IDR: force one when the last emitted IDR is about this old.
pub const IDR_SAFETY_INTERVAL_MS: u64 = 10_000;
/// How long an approved force may stay unemitted before it may be approved again.
const IDR_FORCE_TIMEOUT_MS: u64 = 2_000;
/// VBV depth in frames, for every backend (converted into each backend's unit).
#[cfg(any(windows, test))]
pub const VBV_FRAMES: u64 = 2;

/// VBV buffer size for two frames, in bytes (the Media Foundation
/// `AVEncCommonBufferSize` unit). VA-API uses kbit instead (see `media::venc`).
#[cfg(any(windows, test))] // only the Windows backend (and tests) uses bytes.
pub fn vbv_buffer_bytes(bitrate_bps: u32, fps: u32) -> u32 {
    let fps = u64::from(fps.max(1));
    let bytes = u64::from(bitrate_bps) * VBV_FRAMES / (fps * 8);
    bytes.clamp(1, u64::from(u32::MAX)) as u32
}

/// True when the mode fits H.264 level 4.2 limits (8704 macroblocks/frame,
/// 522240 macroblocks/s). Modes above it leave the level to the driver.
pub fn level_4_2_fits(width: u32, height: u32, fps: u32) -> bool {
    let mb_frame = u64::from(width).div_ceil(16) * u64::from(height).div_ceil(16);
    mb_frame <= 8_704 && mb_frame * u64::from(fps.max(1)) <= 522_240
}

/// Global IDR gate for one encoder/layer: sums keyframe requests from every
/// viewer (PLI/FIR), the local preview and the safety timer, and approves at
/// most one forced IDR per [`IDR_MIN_INTERVAL_MS`], restarting its clock only
/// when an IDR is actually emitted ([`IdrGate::note_emitted`]) -- never at
/// request or approval time. Requests inside the window coalesce into one
/// pending force; a safety force is due about [`IDR_SAFETY_INTERVAL_MS`]
/// after the last emission. All times are a caller-supplied monotonic ms
/// clock (synthetic in tests, a thread-local `Instant` epoch in production).
///
/// The owner polls it once per frame being encoded: `true` means "make this
/// frame an IDR". An approval suppresses further approvals until the IDR is
/// emitted or [`IDR_FORCE_TIMEOUT_MS`] passes without one (dropped frame or a
/// driver that ignored the force); in that case the request is still unmet,
/// so the next poll approves a retry instead of forgetting it.
#[derive(Debug, Default)]
pub struct IdrGate {
    last_emitted_ms: Option<u64>,
    pending: bool,
    force_in_flight_since: Option<u64>,
}

impl IdrGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// One viewer/preview asking for a keyframe. Bursts coalesce: this only
    /// marks a pending request, however many times it is called. Callers
    /// must forward EVERY ask here, even inside the 1 s window: this
    /// pending flag is the coalescing point, and an ask forwarded after
    /// the previous IDR was already emitted becomes the guaranteed
    /// future IDR -- dropping it upstream (a hub-side dedupe) would
    /// leave that requester with no IDR coming at all.
    pub fn request(&mut self) {
        self.pending = true;
    }

    /// True when the next encoded frame should be forced to IDR: a pending
    /// request or the safety timer, with the 1 s window open.
    pub fn poll(&mut self, now_ms: u64) -> bool {
        if let Some(since) = self.force_in_flight_since {
            if now_ms.saturating_sub(since) < IDR_FORCE_TIMEOUT_MS {
                return false;
            }
            // Approved but never emitted: the viewer is still waiting for a
            // decodable picture, so keep the request pending and retry below
            // (the 1 s window is still open: `last_emitted_ms` did not move).
            self.force_in_flight_since = None;
            self.pending = true;
        }
        let window_open = self
            .last_emitted_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= IDR_MIN_INTERVAL_MS);
        if !window_open {
            return false;
        }
        if self.pending || self.safety_due(now_ms) {
            self.pending = false;
            self.force_in_flight_since = Some(now_ms);
            true
        } else {
            false
        }
    }

    /// Records the emission of an encoded frame. Only an IDR restarts the
    /// clock, and it also satisfies any pending request (whoever caused it).
    pub fn note_emitted(&mut self, now_ms: u64, keyframe: bool) {
        if keyframe {
            self.last_emitted_ms = Some(now_ms);
            self.pending = false;
            self.force_in_flight_since = None;
        }
    }

    fn safety_due(&self, now_ms: u64) -> bool {
        self.last_emitted_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= IDR_SAFETY_INTERVAL_MS)
    }
}

pub struct EncodedFrame {
    /// Annex-B H.264 access unit (start codes), SPS/PPS included on keyframes.
    /// Shared across WebRTC peers and self-preview with zero extra copies.
    pub data: Arc<[u8]>,
    /// Capture timestamp, 100 ns units (same clock as WGC SystemRelativeTime / QPC).
    /// Both layers are fed from the same capture, so frames derived from
    /// the same source frame carry the identical timestamp.
    pub capture_time: i64,
    pub keyframe: bool,
    /// Time spent inside the encoder for this frame.
    pub encode_ms: f32,
    /// Which layer's encoder produced this access unit. Frames of
    /// different layers form different bitstreams and must never be
    /// interleaved into one receiver.
    pub layer: Layer,
    /// Producer generation for `layer`, stamped by the pipeline's
    /// per-encoder sink wrapper on the shared delivery lock (see
    /// [`ProducerGenerations`]) just before the session sink consumes
    /// the AU. It changes exactly when a different encoder object
    /// starts producing that layer (the runtime-fallback substitute),
    /// so a receiver already decoding the layer under the same tag
    /// can tell a substitute's reference-less P-frames from its own
    /// chain. `0` means unstamped (encoder backends emit that; the
    /// pipeline wrapper overwrites it before delivery).
    pub producer: u64,
}

/// Allocates a process-unique producer id for one encoder object.
/// Ids only need to distinguish encoder objects within one pipeline;
/// a global counter keeps them distinct across sessions too.
pub fn next_producer_id() -> u64 {
    static NEXT_PRODUCER_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_PRODUCER_ID.fetch_add(1, Ordering::Relaxed)
}

/// Monotonic producer generations per layer. Each encoder sink
/// wrapper calls [`stamp`](Self::stamp) with its own producer id
/// under the pipeline's shared delivery lock, so generations are
/// assigned in delivery order: the first AU of a new producer for a
/// layer gets the next generation, and generations only ever move
/// forward (a late AU of the previous producer keeps the older,
/// smaller generation and can never move a gate back).
#[derive(Debug, Default)]
pub struct ProducerGenerations {
    next: u64,
    current: [Option<(u64, u64)>; 2],
}

impl ProducerGenerations {
    pub fn new() -> Self {
        Self::default()
    }

    /// Generation identifying the producer of this AU: the current
    /// one for `(layer, producer_id)`, or a fresh (larger) generation
    /// when this producer first produces the layer.
    pub fn stamp(&mut self, producer_id: u64, layer: Layer) -> u64 {
        let slot = match layer {
            Layer::High => &mut self.current[0],
            Layer::Low => &mut self.current[1],
        };
        match slot {
            Some((id, generation)) if *id == producer_id => *generation,
            slot => {
                self.next += 1;
                *slot = Some((producer_id, self.next));
                self.next
            }
        }
    }
}

/// Zero-allocation iterator over NAL units of an Annex-B buffer: yields (nal_type, payload incl. header).
pub fn nals(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    // Fast skip-by-3 Annex-B start code (`00 00 01`) finder: if `slice[i + 2] > 1`,
    // neither `i`, `i + 1`, nor `i + 2` can start a `00 00 01` code (~3x faster on compressed H.264).
    let find_sc = |slice: &[u8], from: usize| -> Option<usize> {
        let len = slice.len();
        let mut i = from;
        while i + 3 <= len {
            let b2 = slice[i + 2];
            if b2 > 1 {
                i += 3;
            } else if b2 == 1 {
                if slice[i] == 0 && slice[i + 1] == 0 {
                    return Some(i);
                }
                i += 3;
            } else {
                // b2 == 0: could be the 1st or 2nd zero of a start code at i+1 or i+2.
                i += 1;
            }
        }
        None
    };
    let mut next_start = find_sc(data, 0).map(|i| i + 3);
    std::iter::from_fn(move || {
        loop {
            let s = next_start?;
            let next_sc = find_sc(data, s);
            next_start = next_sc.map(|i| i + 3);
            let mut e = next_sc.unwrap_or(data.len());
            while e > s && data[e - 1] == 0 {
                e -= 1;
            }
            if s < e {
                return Some((data[s] & 0x1f, &data[s..e]));
            }
        }
    })
}

/// Drops the filler NAL units (type 12) that constant-bitrate encoders append when the picture
/// needs fewer bits than allowed: every viewer would cost upload for bytes that carry nothing.
/// Zero-copy when there is no filler.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn strip_filler(frame: &[u8]) -> Cow<'_, [u8]> {
    if !nals(frame).any(|(t, _)| t == 12) {
        return Cow::Borrowed(frame);
    }
    let mut out = Vec::with_capacity(frame.len());
    for (_, nal) in nals(frame).filter(|(t, _)| *t != 12) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    Cow::Owned(out)
}

/// True when the access unit carries an IDR slice (NAL type 5) -- unlike the
/// generic "keyframe" flags several backends expose (MF CleanPoint, the VA
/// DELTA_UNIT flag), an IDR is the picture a viewer can actually start
/// decoding from, so only it restarts the [`IdrGate`] clock and satisfies a
/// pending request.
pub fn has_idr(data: &[u8]) -> bool {
    nals(data).any(|(t, _)| t == 5)
}

pub(crate) fn has_sps(data: &[u8]) -> bool {
    nals(data).any(|(t, _)| t == 7)
}

/// True when the access unit carries a PPS (NAL type 8). Together with
/// [`has_sps`] and an IDR slice this is the decodable start of a
/// switched bitstream (see [`UsableLayer::accept_frame`]).
pub(crate) fn has_pps(data: &[u8]) -> bool {
    nals(data).any(|(t, _)| t == 8)
}

/// True when this AU can start decoding a bitstream from scratch:
/// flagged keyframe AND carrying an IDR slice plus SPS and PPS.
/// A high-layer P-frame without this start is NOT a decodable
/// initial picture for a receiver switching from the low layer
/// (its reference chain is missing), so it must never count as
/// "high already available" -- the hub's focus classification and
/// routing share this one definition.
pub(crate) fn is_decodable_start(keyframe: bool, data: &[u8]) -> bool {
    keyframe && has_idr(data) && has_sps(data) && has_pps(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filler_is_dropped_and_pictures_are_kept() {
        let pic = [0, 0, 0, 1, 0x65, 9, 0xff, 0x80];
        assert!(matches!(strip_filler(&pic), Cow::Borrowed(p) if p == pic));
        for start in [&[0, 0, 1][..], &[0, 0, 0, 1]] {
            for n in [0, 1, 500] {
                let mut f = [&pic[..], start, &[0x0c], &vec![0xff; n], &[0x80]].concat();
                assert_eq!(&*strip_filler(&f), &pic);
                f.extend_from_slice(&[0, 0]);
                assert_eq!(&*strip_filler(&f), &pic);
            }
        }
        // A filler between two slices goes away and both slices stay.
        let s2 = [0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x01];
        let multi = [&pic[..], &[0, 0, 1, 0x0c, 0xff, 0x80], &s2[..]].concat();
        assert_eq!(&*strip_filler(&multi), &[&pic[..], &s2[..]].concat()[..]);
        assert_eq!(&*strip_filler(&[]), &[] as &[u8]);
    }

    #[test]
    fn nal_split() {
        let d = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9,
        ];
        let v: Vec<_> = nals(&d).collect();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], (7, &[0x67, 1, 2][..]));
        assert_eq!(v[1], (8, &[0x68, 3][..]));
        assert_eq!(v[2], (5, &[0x65, 9, 9][..]));
        assert!(has_sps(&d));
    }
    #[test]
    fn nal_split_edge_cases() {
        // Empty, no start codes, 0x01 inside payload, 0x00 0x01 non-start-code, trailing zeros
        assert_eq!(nals(&[]).count(), 0);
        assert_eq!(nals(&[1, 2, 3, 4, 0, 1, 0, 0]).count(), 0);
        let d = [
            0, 0, 1, 0x67, 0x01, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x01, 0x65, 0xff, 0x00, 0x00,
        ];
        let v: Vec<_> = nals(&d).collect();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], (7, &[0x67, 0x01, 0x00, 0x01, 0x02][..]));
        assert_eq!(v[1], (5, &[0x65, 0xff][..]));
    }

    // ---- 2.1: teto global de 1 IDR/s por camada + segurança ~10 s ----
    // Relógio sintético em ms dirigido pelos testes; `request` soma PLI/FIR
    // de todos os espectadores (e o pedido de preview/segurança passa pelo
    // mesmo portão no encoder), `note_emitted` é chamado na emissão real.

    #[test]
    fn idr_burst_from_many_viewers_coalesces_to_one_per_second() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true); // IDR inicial da sessão
        for t in (100..1_000).step_by(100) {
            g.request();
            assert!(!g.poll(t), "rajada em {t} ms não pode furar o teto");
        }
        g.request();
        assert!(g.poll(1_000), "a rajada coalescida sai 1 s após a emissão");
        g.request();
        assert!(!g.poll(1_100), "com a força já aprovada/em voo, nada novo");
        g.note_emitted(1_100, true);
        g.request();
        assert!(!g.poll(2_099));
        assert!(g.poll(2_100));
    }

    #[test]
    fn idr_second_request_after_emission_coalesces_into_pending_force() {
        // Peer A pede em t=0 e o IDR sai em t=40 ms; peer B pede em
        // t=200 ms (janela ainda fechada). O segundo pedido é anotado
        // aqui e sai exatamente 1 s após a EMISSÃO -- não 1 s após o
        // pedido, nem perdido para um dedupe a montante.
        let mut g = IdrGate::new();
        g.request();
        assert!(g.poll(0), "primeira força aprovada");
        g.note_emitted(40, true);
        g.request();
        assert!(!g.poll(200), "segundo pedido fica pendente na janela");
        assert!(!g.poll(1_039));
        assert!(g.poll(1_040), "1 s após a emissão em t=40");
    }

    #[test]
    fn idr_clock_restarts_at_emission_not_at_request() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        g.request();
        assert!(!g.poll(900));
        assert!(g.poll(1_000), "aprovado 1 s após a emissão anterior");
        // O IDR só sai 900 ms depois (latência do encoder): o relógio é da emissão.
        g.note_emitted(1_900, true);
        g.request();
        assert!(!g.poll(2_500), "1,5 s do pedido, mas só 600 ms da emissão");
        assert!(!g.poll(2_899));
        assert!(g.poll(2_900));
    }

    #[test]
    fn idr_safety_fires_about_10s_after_last_emission() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        assert!(!g.poll(9_999), "sem pedido e sem segurança vencida");
        assert!(g.poll(10_000));
        g.note_emitted(10_400, true); // emissão atrasada empurra a próxima
        assert!(!g.poll(20_399));
        assert!(g.poll(20_400));
    }

    #[test]
    fn spontaneous_idr_satisfies_pending_request() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        g.request();
        assert!(!g.poll(500));
        g.note_emitted(600, true); // troca de cena / recriação do encoder
        assert!(!g.poll(1_600), "pedido já atendido por este IDR");
        g.request();
        assert!(g.poll(1_600), "pedido novo, janela aberta");
    }

    #[test]
    fn idr_force_timeout_allows_retry_when_encoder_ignores_force() {
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        g.request();
        assert!(g.poll(1_000));
        assert!(!g.poll(2_999), "força de 1 s atrás ainda pode estar em voo");
        // Sem emissão e sem pedido novo: o pedido original continua não
        // atendido, então o timeout aprova a nova tentativa.
        assert!(g.poll(3_000), "2 s sem emissão: tenta de novo");
        assert!(!g.poll(3_100), "nova tentativa em voo");
        g.note_emitted(3_200, true);
        g.request();
        assert!(!g.poll(4_199));
        assert!(
            g.poll(4_200),
            "relógio reiniciou na emissão da nova tentativa"
        );
    }

    #[test]
    fn non_idr_keyframe_does_not_restart_clock_or_satisfy_request() {
        // Um quadro-chave genérico (sem slice IDR) não serve para decodificar
        // do zero: quem chamou `note_emitted` deve passar `has_idr(au)`.
        let mut g = IdrGate::new();
        g.note_emitted(0, true);
        g.request();
        assert!(!g.poll(500));
        g.note_emitted(600, false); // keyframe genérico, não-IDR
        assert!(!g.poll(999), "o relógio continua o do IDR de t=0");
        assert!(g.poll(1_000), "pedido segue pendente e sai na janela");
    }

    #[test]
    fn is_decodable_start_requires_idr_sps_and_pps_together() {
        // IDR + SPS + PPS + flag de chave: início decodificável real.
        let full: &[u8] = &[
            0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1, 0, 0, 0, 1, 0x65, 9,
        ];
        assert!(is_decodable_start(true, full));
        // Sem a flag, o mesmo AU não é um início forçado aceito.
        assert!(!is_decodable_start(false, full));
        // IDR sem SPS/PPS, SPS/PPS sem IDR e P-frame comum: nenhum
        // deles abre decodificação do zero para quem troca de camada.
        assert!(!is_decodable_start(true, &[0, 0, 0, 1, 0x65, 9]));
        assert!(!is_decodable_start(
            true,
            &[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1]
        ));
        assert!(!is_decodable_start(true, &[0, 0, 0, 1, 0x41, 9]));
        assert!(!is_decodable_start(true, &[]));
    }

    #[test]
    fn has_idr_detects_nal_type_5_only() {
        assert!(has_idr(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 9]));
        assert!(!has_idr(&[0, 0, 0, 1, 0x41, 9, 9])); // slice não-IDR
        assert!(!has_idr(&[]));
    }

    #[test]
    fn vbv_buffer_is_two_frames_in_bytes() {
        assert_eq!(vbv_buffer_bytes(9_000_000, 60), 37_500);
        assert_eq!(vbv_buffer_bytes(2_500_000, 30), 20_833);
        assert_eq!(vbv_buffer_bytes(9_000_000, 0), 9_000_000 * 2 / 8);
    }

    #[test]
    fn level_4_2_fits_only_modes_within_its_limits() {
        assert!(level_4_2_fits(1920, 1080, 60));
        assert!(level_4_2_fits(1280, 720, 60));
        assert!(level_4_2_fits(1920, 1080, 30));
        assert!(!level_4_2_fits(2560, 1440, 60), "1440p60 exige nível maior");
        assert!(
            !level_4_2_fits(1920, 1080, 120),
            "1080p120 passa do teto de MB/s"
        );
    }

    #[test]
    fn layer_spec_stamps_its_tag_on_the_config() {
        let cfg = EncoderConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 9_000_000,
            layer: Layer::High,
        };
        let spec = LayerSpec::new(Layer::Low, cfg);
        assert_eq!(spec.layer, Layer::Low);
        assert_eq!(spec.cfg.layer, Layer::Low, "config e tag nunca divergem");
        assert_eq!((spec.width(), spec.height(), spec.fps()), (1920, 1080, 60));
    }

    #[test]
    fn software_low_config_caps_1080p60_to_720p30() {
        let hi = EncoderConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 9_000_000,
            layer: Layer::High,
        };
        let low = software_low_config(hi);
        assert_eq!((low.width, low.height, low.fps), (1280, 720, 30));
        assert_eq!(low.bitrate, SOFTWARE_LOW_BITRATE_BPS);
        assert_eq!(low.layer, Layer::Low);
        // Ultrawide keeps its aspect, only ever shrinking.
        let wide = software_low_config(EncoderConfig {
            width: 3440,
            height: 1440,
            ..hi
        });
        assert_eq!((wide.width, wide.height), (1720, 720));
        // Already small: size/bitrate preserved (fps still capped at 30).
        let small = software_low_config(EncoderConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate: 800_000,
            layer: Layer::High,
        });
        assert_eq!(
            (small.width, small.height, small.fps, small.bitrate),
            (640, 360, 30, 800_000)
        );
    }

    // ---- 1.1: estado efetivo do encoder (backend + camadas) para a tela 1.2 ----

    #[test]
    fn encoder_state_usable_layer_prefers_high_and_reports_layers() {
        let hi = LayerSpec::new(
            Layer::High,
            EncoderConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate: 9_000_000,
                layer: Layer::High,
            },
        );
        let lo = LayerSpec::new(Layer::Low, software_low_config(hi.cfg));
        let st = EncoderState::new(EncoderKind::Hardware, "gpu".into(), &[hi, lo], false);
        assert_eq!(st.usable_layer(), Some(Layer::High));
        let usable = st.usable_info().expect("usable");
        assert_eq!((usable.width, usable.height, usable.fps), (1920, 1080, 60));
        let low = st.layer_info(Layer::Low).expect("low");
        assert_eq!((low.width, low.height, low.fps), (1280, 720, 30));
        assert!(st.warning().is_none());
        assert!(!st.kind.is_software());
    }

    #[test]
    fn encoder_state_software_fallback_is_single_low_with_warning() {
        let lo = LayerSpec::new(
            Layer::Low,
            EncoderConfig {
                width: 1280,
                height: 720,
                fps: 30,
                bitrate: 2_500_000,
                layer: Layer::Low,
            },
        );
        let st = EncoderState::new(EncoderKind::Software, "sw".into(), &[lo], true);
        assert_eq!(st.usable_layer(), Some(Layer::Low));
        assert_eq!(st.warning(), Some(SOFTWARE_FALLBACK_WARNING));
        assert!(st.kind.is_software());
        assert_eq!(EncoderKind::Software.name(), "software");
        assert_eq!(EncoderKind::Hardware.name(), "hardware");
        // Sem camada nenhuma não há stream utilizável (nunca adivinhar uma).
        let empty = EncoderState::new(EncoderKind::Hardware, String::new(), &[], false);
        assert_eq!(empty.usable_layer(), None);
    }

    // ---- 1.1 (gate): fallback de hardware nunca produz alta em software ----

    fn rt(layer: Layer, kind: EncoderKind, w: u32, h: u32, fps: u32, name: &str) -> LayerRuntime {
        rt_rates(layer, kind, w, h, fps, 1_000_000, 1_000_000, name)
    }

    #[allow(clippy::too_many_arguments)] // test fixture: every runtime field is a scenario knob
    fn rt_rates(
        layer: Layer,
        kind: EncoderKind,
        w: u32,
        h: u32,
        fps: u32,
        bitrate: u32,
        nominal_bitrate: u32,
        name: &str,
    ) -> LayerRuntime {
        LayerRuntime {
            info: LayerInfo {
                layer,
                width: w,
                height: h,
                fps,
                bitrate,
                nominal_bitrate,
            },
            kind,
            name: name.into(),
        }
    }

    #[test]
    fn software_fallback_config_caps_high_and_keeps_current_rate() {
        let hi = EncoderConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 9_000_000,
            layer: Layer::High,
        };
        // Taxa atual alta (9 Mbps do preset): teto de software 720p30/2.5 Mbps.
        let fb = software_fallback_config(hi, 9_000_000);
        assert_eq!((fb.width, fb.height, fb.fps), (1280, 720, 30));
        assert_eq!(fb.bitrate, SOFTWARE_LOW_BITRATE_BPS);
        assert_eq!(fb.layer, Layer::Low);
        // Taxa já reduzida pela sessão: preservada, nunca ampliada.
        assert_eq!(software_fallback_config(hi, 1_000_000).bitrate, 1_000_000);
        // Baixa já dentro do teto: só a tag/teto se aplicam, tamanho fica.
        let lo = EncoderConfig {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate: 4_000_000,
            layer: Layer::Low,
        };
        let fb = software_fallback_config(lo, 4_000_000);
        assert_eq!((fb.width, fb.height, fb.fps), (1280, 720, 30));
        assert_eq!(fb.bitrate, SOFTWARE_LOW_BITRATE_BPS);
    }

    #[test]
    fn software_fallback_nominal_is_independent_of_clamped_initial_rate() {
        let hi = EncoderConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 9_000_000,
            layer: Layer::High,
        };
        // Teto nominal: o cap de software da config ORIGINAL, sem a
        // taxa atual -- 2,5 Mbps mesmo com a taxa aplicada em 1 Mbps.
        assert_eq!(software_fallback_nominal_bps(hi), SOFTWARE_LOW_BITRATE_BPS);
        assert_eq!(
            software_fallback_config(hi, 1_000_000).bitrate,
            1_000_000,
            "a taxa inicial real continua clampada à atual"
        );
        // Config já dentro do cap: o teto é a própria config, nunca 2,5M.
        let small = EncoderConfig {
            width: 640,
            height: 360,
            fps: 30,
            bitrate: 800_000,
            layer: Layer::Low,
        };
        assert_eq!(software_fallback_nominal_bps(small), 800_000);
        // LayerInfo de spec normal: inicial == nominal (sem fallback).
        let info = LayerInfo::from(LayerSpec::new(Layer::High, hi));
        assert_eq!((info.bitrate, info.nominal_bps()), (9_000_000, 9_000_000));
    }

    #[test]
    fn from_runtimes_startup_va_failure_is_single_software_low_with_warning() {
        // Recusa real de VA no startup (depois do probe): o pipeline descarta
        // o plano alto e sobe só a baixa de software.
        let st = EncoderState::from_runtimes(&[rt(
            Layer::Low,
            EncoderKind::Software,
            1280,
            720,
            30,
            "OpenH264 (software)",
        )]);
        assert_eq!(st.usable_layer(), Some(Layer::Low));
        assert!(st.software_fallback);
        assert_eq!(st.warning(), Some(SOFTWARE_FALLBACK_WARNING));
        assert_eq!(st.layers.len(), 1);
        assert!(st.layers[0].height <= 720 && st.layers[0].fps <= 30);
        assert_eq!(st.name, "OpenH264 (software)");
    }

    #[test]
    fn from_runtimes_only_low_failed_keeps_healthy_high_hw() {
        // Só a baixa de hardware falhou (startup ou runtime): alta saudável
        // fica utilizável, sem anunciar software, camadas = só a alta.
        let st = EncoderState::from_runtimes(&[rt(
            Layer::High,
            EncoderKind::Hardware,
            1920,
            1080,
            60,
            "VA-API H.264 (vah264enc)",
        )]);
        assert_eq!(st.usable_layer(), Some(Layer::High));
        assert!(!st.software_fallback);
        assert!(st.warning().is_none());
        assert_eq!(st.kind, EncoderKind::Hardware);
        assert_eq!(st.layers.len(), 1);
        // Baixa que caiu sozinha para software com alta saudável: a
        // camada é retirada de verdade (o pipeline para de alimentá-la
        // e de emitir seus AUs) e some do estado — nunca anunciada como
        // camada disponível. Alta segue nome/kind, sem aviso.
        let st = EncoderState::from_runtimes(&[
            rt(
                Layer::High,
                EncoderKind::Hardware,
                1920,
                1080,
                60,
                "VA-API H.264 (vah264enc)",
            ),
            rt(
                Layer::Low,
                EncoderKind::Software,
                1280,
                720,
                30,
                "OpenH264 (software)",
            ),
        ]);
        assert_eq!(st.usable_layer(), Some(Layer::High));
        assert_eq!(st.kind, EncoderKind::Hardware);
        assert_eq!(st.name, "VA-API H.264 (vah264enc)");
        assert!(!st.software_fallback && st.warning().is_none());
        assert_eq!(st.layers.len(), 1, "baixa caída sozinha é retirada: {st:?}");
        assert_eq!(st.layers[0].layer, Layer::High);
        assert!(st.layer_info(Layer::Low).is_none(), "{st:?}");
    }

    #[test]
    fn from_runtimes_high_runtime_fallback_becomes_sole_software_low() {
        // Transição em runtime: o encoder da alta vira a baixa de software
        // (primeira runtime Low); a baixa irmã suprimida pelo pipeline é
        // duplicada e descartada — nunca duas bitstreams Low intercaladas.
        let st = EncoderState::from_runtimes(&[
            rt(
                Layer::Low,
                EncoderKind::Software,
                1280,
                720,
                30,
                "OpenH264 (software)",
            ),
            rt(
                Layer::Low,
                EncoderKind::Hardware,
                1280,
                720,
                30,
                "VA-API H.264 (vah264enc)",
            ),
        ]);
        assert_eq!(st.layers.len(), 1, "{st:?}");
        assert_eq!(st.usable_layer(), Some(Layer::Low));
        assert_eq!(st.kind, EncoderKind::Software);
        assert!(st.software_fallback);
        assert_eq!(st.warning(), Some(SOFTWARE_FALLBACK_WARNING));
        let usable = st.usable_info().expect("usable");
        assert!(usable.height <= 720 && usable.fps <= 30, "{usable:?}");
    }

    /// Fallback do PRÓPRIO titular: a runtime da substituta carrega
    /// inicial real (1M) e teto nominal independente (2,5M) na MESMA
    /// camada utilizável -- a baixa fica única, e o nominal nunca é
    /// a taxa inicial aplicada.
    #[test]
    fn from_runtimes_titular_fallback_keeps_initial_and_nominal_separate() {
        let st = EncoderState::from_runtimes(&[rt_rates(
            Layer::Low,
            EncoderKind::Software,
            1280,
            720,
            30,
            1_000_000,
            2_500_000,
            "OpenH264 (software)",
        )]);
        assert_eq!(st.layers.len(), 1, "baixa fica única: {st:?}");
        assert_eq!(st.usable_layer(), Some(Layer::Low));
        assert!(st.software_fallback);
        let usable = st.usable_info().expect("usable");
        assert_eq!(usable.bitrate, 1_000_000, "inicial real clampada");
        assert_eq!(usable.nominal_bps(), 2_500_000, "teto nominal independente");
        // Irmã Low de software aposentada com a titular High intacta:
        // a runtime da alta atravessa sem tocar layer/nominal/inicial/
        // kind/name -- é o que permite ao loop preservar a aplicada.
        let hi = rt_rates(
            Layer::High,
            EncoderKind::Hardware,
            1920,
            1080,
            60,
            9_000_000,
            9_000_000,
            "VA-API H.264 (vah264enc)",
        );
        let st = EncoderState::from_runtimes(&[
            hi.clone(),
            rt_rates(
                Layer::Low,
                EncoderKind::Software,
                1280,
                720,
                30,
                1_000_000,
                2_500_000,
                "OpenH264 (software)",
            ),
        ]);
        assert_eq!(st.layers, vec![hi.info], "só a titular, intacta: {st:?}");
        assert_eq!(st.usable_layer(), Some(Layer::High));
        assert_eq!(st.kind, EncoderKind::Hardware);
        assert!(!st.software_fallback);
    }

    fn au(layer: Layer, keyframe: bool, nals: &[u8]) -> EncodedFrame {
        EncodedFrame {
            data: Arc::from(nals),
            capture_time: 7_777,
            keyframe,
            encode_ms: 0.0,
            layer,
            producer: 0,
        }
    }

    #[test]
    fn producer_generations_change_only_with_the_producer_object() {
        let mut g = ProducerGenerations::new();
        // Each encoder object keeps one generation per layer it produces.
        assert_eq!(g.stamp(10, Layer::High), 1);
        assert_eq!(g.stamp(10, Layer::High), 1);
        assert_eq!(g.stamp(20, Layer::Low), 2);
        assert_eq!(g.stamp(20, Layer::Low), 2);
        // The runtime-fallback substitute: the former high object (10)
        // starts producing Low. The Low generation moves forward to a
        // value neither producer of Low has used before.
        assert_eq!(g.stamp(10, Layer::Low), 3);
        assert_eq!(g.stamp(10, Layer::Low), 3);
        // Generations never move backwards for a layer, so a straggler
        // AU of the suppressed sibling is recognizably older than the
        // substitute's generation instead of flipping the gate back.
        assert!(g.stamp(20, Layer::Low) > 2);
    }

    const IDR_SPS_PPS: &[u8] = &[
        0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9,
    ];
    const IDR_ONLY: &[u8] = &[0, 0, 0, 1, 0x65, 9];
    const P_SPS_PPS: &[u8] = &[
        0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x41, 9,
    ];

    #[test]
    fn usable_gate_switch_starts_at_first_decodable_low_idr_without_interleave() {
        let gate = UsableLayer::new(); // default High
        assert!(gate.accept_frame(&au(Layer::High, false, P_SPS_PPS)));
        // Irmã baixa em hardware emitindo o IDR dela NÃO troca sozinha.
        assert!(!gate.accept_frame(&au(Layer::Low, true, IDR_SPS_PPS)));
        assert_eq!(gate.get(), Layer::High);
        // Fallback em runtime detectado: arma a troca.
        gate.request_switch(Layer::Low);
        assert_eq!(gate.pending(), Some(Layer::Low));
        // Cauda da alta e P-frames da baixa antes do IDR: descartados.
        assert!(!gate.accept_frame(&au(Layer::High, false, P_SPS_PPS)));
        assert!(!gate.accept_frame(&au(Layer::Low, false, P_SPS_PPS)));
        // IDR sem SPS/PPS não é começo decodificável.
        assert!(!gate.accept_frame(&au(Layer::Low, true, IDR_ONLY)));
        assert_eq!(gate.get(), Layer::High);
        // Primeiro quadro-chave decodificável da baixa substituta
        // (a irmã suprimida nunca chega aqui — ver pipeline Linux): passa e troca.
        assert!(gate.accept_frame(&au(Layer::Low, true, IDR_SPS_PPS)));
        assert_eq!(gate.get(), Layer::Low);
        assert_eq!(gate.pending(), None);
        // Daí em diante: só baixa, alta nunca mais intercala.
        assert!(gate.accept_frame(&au(Layer::Low, false, P_SPS_PPS)));
        assert!(!gate.accept_frame(&au(Layer::High, true, IDR_SPS_PPS)));
    }

    /// Corrida de inicialização (R1): a captura emite o primeiro AU
    /// antes de `VideoPipeline::start` retornar e a sessão anunciar a
    /// camada utilizável. Com o gate não selecionado nada passa (nem o
    /// IDR+SPS/PPS inicial); após `select_initial(Low)` só o primeiro
    /// AU decodificável da baixa passa — P-frames sem referência nunca
    /// chegam ao destinatário, e o início é sempre decodificável.
    #[test]
    fn usable_gate_unselected_then_selection_starts_at_first_decodable_au() {
        let gate = UsableLayer::new_unselected();
        // Antes da seleção: nem IDR+SPS+PPS de camada alguma passa.
        assert!(!gate.accept_frame(&au(Layer::Low, true, IDR_SPS_PPS)));
        assert!(!gate.accept_frame(&au(Layer::High, true, IDR_SPS_PPS)));
        assert!(!gate.accepts(Layer::Low));
        assert!(!gate.accepts(Layer::High));
        // Sessão só-software: pipeline sobe e anuncia Low.
        gate.select_initial(Layer::Low);
        assert_eq!(gate.get(), Layer::Low);
        // Cauda/P-frames da baixa antes do próximo IDR decodificável: fora.
        assert!(!gate.accept_frame(&au(Layer::Low, false, P_SPS_PPS)));
        assert!(!gate.accept_frame(&au(Layer::Low, true, IDR_ONLY)));
        // IDR da alta não completa o início da baixa.
        assert!(!gate.accept_frame(&au(Layer::High, true, IDR_SPS_PPS)));
        assert!(!gate.accepts(Layer::Low));
        // Primeiro IDR+SPS+PPS da baixa passa e libera o fluxo.
        assert!(gate.accept_frame(&au(Layer::Low, true, IDR_SPS_PPS)));
        assert!(gate.accepts(Layer::Low));
        assert!(gate.accept_frame(&au(Layer::Low, false, P_SPS_PPS)));
        assert!(!gate.accept_frame(&au(Layer::High, true, IDR_SPS_PPS)));
    }

    #[test]
    fn usable_layer_gate_defaults_to_high_until_stamped() {
        let gate = UsableLayer::new();
        assert!(gate.accepts(Layer::High));
        assert!(!gate.accepts(Layer::Low));
        // Sessão só-software: o pipeline carimba Low e só AUs da baixa passam.
        gate.set(Layer::Low);
        assert_eq!(gate.get(), Layer::Low);
        assert!(gate.accepts(Layer::Low));
        assert!(!gate.accepts(Layer::High));
        gate.set(Layer::High);
        assert!(gate.accepts(Layer::High));
        assert!(!gate.accepts(Layer::Low));
    }
}
