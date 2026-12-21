//! Linux webcam capture: V4L2 devices (`v4l2src`) and PipeWire camera nodes (`pipewiresrc`),
//! delivering the same NV12 frames as the screen capture. Enumeration uses `gst::DeviceMonitor`
//! (the V4L2 and PipeWire providers both report cameras, deduplicated by canonical device link);
//! the mode picker is the shared `crate::media::webcam::pick_best_mode`.
//!
//! There is deliberately no `/sys/class/video4linux` fallback: its `index == 0` nodes include
//! hardware codec (M2M) devices that are not cameras, which would show up as phantom webcams.

pub(crate) use crate::media::webcam::*;

use crate::capture::{CaptureTarget, OnFrame, Source, limiter_accept};
use crate::gpu::Gpu;
use crate::gst::{Frame, gst_init};
use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BUSY_MSG: &str = "A webcam está em uso por outro aplicativo.";
/// How long enumeration may take: the PipeWire device provider can be slow to answer.
const LIST_TIMEOUT: Duration = Duration::from_secs(3);
/// A VA error this early means the VA path does not work for this camera: retry in system memory.
const VA_GRACE: Duration = Duration::from_secs(5);
const START_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(4);

// ---------------------------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------------------------

/// One device as reported by the monitor, before filtering.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Candidate {
    pub name: String,
    pub path: Option<String>,
    /// Caps include raw video or `image/jpeg`.
    pub usable: bool,
}

/// A canonical link is safe to put in a launch string: absolute under `/dev`, plain characters.
/// PipeWire nodes use the reserved `/dev/pipewire/<object.serial>` pseudo-link: `pipewiresrc`
/// interprets a numeric `target-object` as the node's `object.serial`, never its registry id.
pub(crate) fn valid_path(path: &str) -> bool {
    path.len() > 5
        && path.len() <= 64
        && path.starts_with("/dev/")
        && !path.contains("..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
}

/// Parses the canonical PipeWire pseudo-link `/dev/pipewire/<object.serial>`.
fn pipewire_serial(path: &str) -> Option<u64> {
    let rest = path.strip_prefix("/dev/pipewire/")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok().filter(|serial| *serial > 0)
}

fn normalize_pipewire_serial(serial: u64) -> Option<String> {
    if serial == 0 {
        return None;
    }
    let path = format!("/dev/pipewire/{serial}");
    valid_path(&path).then_some(path)
}

/// Normalizes a DeviceMonitor path/property into the canonical link: existing `/dev/...` paths
/// stay as-is; PipeWire provider paths (`pipewire://107`, `pipewire:107`, `pipewire-107`, or a
/// raw object-serial string) become `/dev/pipewire/107`.
fn normalize_device_path(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if valid_path(raw) {
        if raw.starts_with("/dev/pipewire/") && pipewire_serial(raw).is_none() {
            return None;
        }
        return Some(raw.to_string());
    }
    let serial = raw
        .strip_prefix("pipewire://")
        .or_else(|| raw.strip_prefix("pipewire:"))
        .or_else(|| raw.strip_prefix("pipewire-"))
        .unwrap_or(raw);
    if serial.is_empty() || !serial.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    normalize_pipewire_serial(serial.parse::<u64>().ok()?)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DeviceSource {
    V4l2(String),
    PipeWire(u64),
}

fn parse_device(path: &str) -> Result<DeviceSource> {
    if path.starts_with("/dev/pipewire/") {
        let serial = pipewire_serial(path).ok_or_else(|| anyhow!("caminho de webcam inválido"))?;
        return Ok(DeviceSource::PipeWire(serial));
    }
    if !valid_path(path) {
        bail!("caminho de webcam inválido");
    }
    Ok(DeviceSource::V4l2(path.to_string()))
}

/// The source element shared by normal capture, probing and local preview.
fn source_element(path: &str) -> Result<String> {
    match parse_device(path)? {
        DeviceSource::V4l2(path) => Ok(format!("v4l2src device={path}")),
        DeviceSource::PipeWire(serial) => Ok(format!(
            "pipewiresrc target-object={serial} do-timestamp=true keepalive-time=500"
        )),
    }
}

/// "Elgato Facecam (V4L2)" -> "Elgato Facecam".
pub(crate) fn clean_name(name: &str) -> String {
    let n = name.trim();
    n.strip_suffix("(V4L2)").unwrap_or(n).trim().to_string()
}

/// Keeps usable devices with a valid canonical link, one per link (first wins), as `(name, path)`.
pub(crate) fn pick_devices(cands: &[Candidate]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for c in cands {
        let Some(path) = c.path.as_deref().and_then(normalize_device_path) else {
            continue;
        };
        if !c.usable || out.iter().any(|(_, p)| p == &path) {
            continue;
        }
        let name = clean_name(&c.name);
        out.push((if name.is_empty() { path.clone() } else { name }, path));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Codec {
    Raw,
    Jpeg,
}

/// One capture mode a camera offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mode {
    pub codec: Codec,
    /// GStreamer raw format name (`UYVY`...); empty for JPEG.
    pub format: String,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
}

#[cfg(test)]
static TEST_TRACK_OPENS: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[cfg(test)]
fn is_test_track(path: &str) -> bool {
    path.starts_with("test://webcam-track")
}

#[cfg(test)]
fn test_track_mode() -> Mode {
    Mode {
        codec: Codec::Raw,
        format: "NV12".into(),
        w: 320,
        h: 180,
        fps: 30,
    }
}

/// Synthetic preview link whose probe succeeds but whose pipeline fails when going to Playing.
#[cfg(test)]
const TEST_PREVIEW_PLAYING_FAIL: &str = "/dev/instscreen-preview-playing-fail";

/// Number of real capture starts for a synthetic track link (tests assert the
/// live preview never opens a second camera).
#[cfg(test)]
pub(crate) fn test_track_open_count(link: &str) -> usize {
    match TEST_TRACK_OPENS.lock() {
        Ok(opens) => opens.iter().filter(|l| l.as_str() == link).count(),
        Err(_) => 0,
    }
}

/// Lower is better. `None`: not a raw format we convert.
fn raw_rank(format: &str) -> Option<u8> {
    const ORDER: [&str; 11] = [
        "NV12", "YUY2", "UYVY", "I420", "YV12", "NV21", "YVYU", "BGRx", "BGR", "RGB", "RGBx",
    ];
    ORDER.iter().position(|f| *f == format).map(|i| i as u8)
}

/// Best picture size: the shared (area, fps) picker over all modes.
pub(crate) fn best_size(modes: &[Mode]) -> Option<(u32, u32)> {
    let keys: Vec<(u64, u32)> = modes
        .iter()
        .map(|m| (u64::from(m.w) * u64::from(m.h), m.fps))
        .collect();
    pick_best_mode(&keys).map(|i| (modes[i].w, modes[i].h))
}

/// The mode to capture with: best size, then a frame rate that reaches `target_fps` (the lowest
/// such rate, else the highest available), preferring raw over JPEG and cheaper raw formats.
pub(crate) fn choose_mode(modes: &[Mode], target_fps: u32) -> Option<Mode> {
    let (w, h) = best_size(modes)?;
    modes
        .iter()
        .filter(|m| m.w == w && m.h == h)
        .max_by_key(|m| {
            (
                m.fps >= target_fps,
                m.codec == Codec::Raw,
                std::cmp::Reverse(raw_rank(&m.format).unwrap_or(u8::MAX)),
                // Reaching the target: closest rate wins; otherwise: fastest wins.
                if m.fps >= target_fps {
                    std::cmp::Reverse(m.fps)
                } else {
                    std::cmp::Reverse(u32::MAX - m.fps)
                },
            )
        })
        .cloned()
}

/// Launch string for one mode. Pure so it is testable; `va` ends in `memory:VAMemory`.
pub(crate) fn cam_launch(
    path: &str,
    mode: &Mode,
    target: &CaptureTarget,
    va: bool,
) -> Result<String> {
    #[cfg(test)]
    if is_test_track(path) {
        let (w, h) = (target.out_w, target.out_h);
        if mode.w == 0 || mode.h == 0 || w < 2 || h < 2 {
            bail!("modo de webcam inválido");
        }
        let upload = if va {
            format!(" ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={w},height={h}")
        } else {
            String::new()
        };
        return Ok(format!(
            "videotestsrc is-live=true pattern=ball ! \
             video/x-raw,format=NV12,width={},height={},framerate={}/1 ! \
             videoconvertscale add-borders=true ! \
             video/x-raw,format=NV12,width={w},height={h}{upload} ! \
             appsink name=sink sync=false max-buffers=2 drop=true",
            mode.w, mode.h, mode.fps
        ));
    }
    let src = source_element(path)?;
    let (w, h) = (target.out_w, target.out_h);
    let input = match mode.codec {
        Codec::Raw => {
            if raw_rank(&mode.format).is_none() {
                bail!("formato de webcam não suportado ({})", mode.format);
            }
            format!(
                "video/x-raw,format={},width={},height={},framerate={}/1",
                mode.format, mode.w, mode.h, mode.fps
            )
        }
        Codec::Jpeg => format!(
            "image/jpeg,width={},height={},framerate={}/1 ! jpegdec",
            mode.w, mode.h, mode.fps
        ),
    };
    let upload = if va {
        format!(" ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={w},height={h}")
    } else {
        String::new()
    };
    Ok(format!(
        "{src} ! {input} ! videoconvertscale add-borders=true ! \
         video/x-raw,format=NV12,width={w},height={h}{upload} ! \
         appsink name=sink sync=false max-buffers=2 drop=true"
    ))
}

/// User-facing message for an open/stream failure reported by `v4l2src`.
pub(crate) fn open_error(detail: &str) -> String {
    let d = detail.to_ascii_lowercase();
    if d.contains("busy") {
        BUSY_MSG.into()
    } else if d.contains("permission denied") {
        "Sem permissão para acessar a webcam.".into()
    } else if d.contains("no such file") || d.contains("no such device") {
        "A webcam foi desconectada.".into()
    } else {
        format!("Falha ao abrir a webcam: {detail}")
    }
}

// ---------------------------------------------------------------------------------------------
// Caps -> modes
// ---------------------------------------------------------------------------------------------

/// Largest sizes we consider when a driver reports stepwise ranges.
const RANGE_CAP: (i32, i32) = (1920, 1080);

fn ints(v: &gst::glib::SendValue, cap: i32) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(i) = v.get::<i32>() {
        out.push(i);
    } else if let Ok(r) = v.get::<gst::IntRange<i32>>() {
        out.push(r.max().min(cap));
    } else if let Ok(l) = v.get::<gst::List>() {
        for item in l.iter() {
            if let Ok(i) = item.get::<i32>() {
                out.push(i);
            }
        }
    }
    out.into_iter()
        .filter_map(|i| u32::try_from(i).ok())
        .filter(|i| *i > 0)
        .collect()
}

fn fraction_fps(f: gst::Fraction) -> Option<u32> {
    let (n, d) = (i64::from(f.numer()), i64::from(f.denom()));
    (n > 0 && d > 0).then(|| ((n + d / 2) / d).clamp(1, 240) as u32)
}

fn rates(v: &gst::glib::SendValue) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(f) = v.get::<gst::Fraction>() {
        out.extend(fraction_fps(f));
    } else if let Ok(r) = v.get::<gst::FractionRange>() {
        out.extend(fraction_fps(r.max()));
    } else if let Ok(l) = v.get::<gst::List>() {
        for item in l.iter() {
            if let Ok(f) = item.get::<gst::Fraction>() {
                out.extend(fraction_fps(f));
            }
        }
    }
    out
}

fn formats(s: &gst::StructureRef) -> Vec<String> {
    let Ok(v) = s.value("format") else {
        return Vec::new();
    };
    if let Ok(f) = v.get::<&str>() {
        return vec![f.to_string()];
    }
    v.get::<gst::List>()
        .map(|l| {
            l.iter()
                .filter_map(|i| i.get::<&str>().ok().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Every system-memory raw / JPEG mode in `caps`.
pub(crate) fn modes_from_caps(caps: &gst::CapsRef) -> Vec<Mode> {
    let mut out = Vec::new();
    for (s, features) in caps.iter_with_features() {
        // DMA-BUF / GL variants are the same pictures; we want the CPU-mappable ones.
        if features.contains("memory:DMABuf") || features.contains("memory:GLMemory") {
            continue;
        }
        let codec = match s.name().as_str() {
            "video/x-raw" => Codec::Raw,
            "image/jpeg" => Codec::Jpeg,
            _ => continue,
        };
        let fmts = if codec == Codec::Raw {
            formats(s)
                .into_iter()
                .filter(|f| raw_rank(f).is_some())
                .collect()
        } else {
            vec![String::new()]
        };
        let (Ok(w), Ok(h), Ok(fr)) = (s.value("width"), s.value("height"), s.value("framerate"))
        else {
            continue;
        };
        for w in ints(w, RANGE_CAP.0) {
            for h in ints(h, RANGE_CAP.1) {
                for fps in rates(fr) {
                    for format in &fmts {
                        let m = Mode {
                            codec,
                            format: format.clone(),
                            w,
                            h,
                            fps,
                        };
                        if !out.contains(&m) && out.len() < 512 {
                            out.push(m);
                        }
                    }
                }
            }
        }
    }
    out
}

/// Opens the device to READY and reads the modes it offers. Never leaves it open.
pub(crate) fn probe_modes(path: &str) -> Result<Vec<Mode>> {
    #[cfg(test)]
    if is_test_track(path) || path == TEST_PREVIEW_PLAYING_FAIL {
        return Ok(vec![test_track_mode()]);
    }
    let spec = source_element(path)?;
    gst_init()?;
    let src = gst::parse::launch(&spec)
        .map_err(|_| anyhow!("GStreamer sem a fonte de webcam necessária (v4l2src/pipewiresrc)"))?;
    let result = (|| {
        src.set_state(gst::State::Ready)
            .map_err(|_| anyhow!("A webcam não pôde ser aberta (ocupada ou desconectada)."))?;
        let pad = src
            .static_pad("src")
            .ok_or_else(|| anyhow!("webcam sem saída de vídeo"))?;
        let caps = pad.query_caps(None);
        Ok(modes_from_caps(&caps))
    })();
    let _ = src.set_state(gst::State::Null);
    result
}

// ---------------------------------------------------------------------------------------------
// Enumeration
// ---------------------------------------------------------------------------------------------

/// Reads an integer property exposed either as an integer type or as decimal text.
fn value_u64(v: &gst::glib::SendValue) -> Option<u64> {
    if let Ok(u) = v.get::<u64>() {
        return Some(u);
    }
    if let Ok(i) = v.get::<i64>() {
        return u64::try_from(i).ok();
    }
    if let Ok(u) = v.get::<u32>() {
        return Some(u64::from(u));
    }
    if let Ok(i) = v.get::<i32>() {
        return u64::try_from(i).ok();
    }
    if let Ok(s) = v.get::<&str>() {
        return s.trim().parse::<u64>().ok();
    }
    None
}

fn property_u64(props: &gst::StructureRef, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|&k| props.value(k).ok().and_then(value_u64))
}

/// Canonical device link from GStreamer device properties. The PipeWire provider exposes
/// `object.serial` / `serial` (often as text); `pipewiresrc` must be targeted by the node's
/// `object.serial`, never by registry/node ids (which can collide with another camera's serial).
fn device_link(props: &gst::StructureRef) -> Option<String> {
    const SERIAL_KEYS: [&str; 2] = ["object.serial", "serial"];
    let declared = ["api.v4l2.path", "device.path"]
        .iter()
        .find_map(|&k| props.get::<&str>(k).ok().and_then(normalize_device_path));
    declared.or_else(|| property_u64(props, &SERIAL_KEYS).and_then(normalize_pipewire_serial))
}

fn candidates() -> Vec<Candidate> {
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Video/Source"), None);
    if monitor.start().is_err() {
        return Vec::new();
    }
    let out = monitor
        .devices()
        .iter()
        .map(|d| {
            let props = d.properties();
            let path = props.as_deref().and_then(device_link);
            let usable = d.caps().is_some_and(|c| {
                c.iter()
                    .any(|s| matches!(s.name().as_str(), "video/x-raw" | "image/jpeg"))
            });
            Candidate {
                name: d.display_name().to_string(),
                path,
                usable,
            }
        })
        .collect();
    monitor.stop();
    out
}

/// Cameras currently plugged in. Never errors: no GStreamer / no camera / slow provider = empty.
pub fn list() -> Vec<Source> {
    if gst_init().is_err() {
        return Vec::new();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("instscreen-webcam-list".into())
        .spawn(move || {
            let _ = tx.send(candidates());
        });
    if spawned.is_err() {
        return Vec::new();
    }
    // A provider that never answers is abandoned (its thread ends when the monitor does).
    let cands = rx.recv_timeout(LIST_TIMEOUT).unwrap_or_default();
    pick_devices(&cands)
        .into_iter()
        .map(|(name, link)| Source::Webcam { name, link })
        .collect()
}

/// Native size of the best mode (largest up to 1080p, then highest fps), as on Windows.
pub fn size(link: &str) -> Result<(u32, u32)> {
    let modes = probe_modes(link)?;
    best_size(&modes).ok_or_else(|| anyhow!("Não foi possível ler os modos da webcam."))
}

// ---------------------------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------------------------

struct Live {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    va: bool,
}

impl Live {
    /// Stops the pipeline with a bounded wait (a wedged driver must not hang the caller).
    fn shutdown(self) {
        self.sink
            .set_callbacks(gst_app::AppSinkCallbacks::builder().build());
        let _ = self.pipeline.set_state(gst::State::Null);
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
    }
}

struct Shared {
    path: String,
    mode: Mode,
    target: CaptureTarget,
    on_frame: Arc<Mutex<OnFrame>>,
    due: Arc<AtomicI64>,
    interval: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
    live: Mutex<Option<Live>>,
}

impl Shared {
    fn build(&self, va: bool) -> Result<Live> {
        let desc = cam_launch(&self.path, &self.mode, &self.target, va)?;
        let pipeline = gst::parse::launch(&desc)
            .map_err(|e| anyhow!("pipeline da webcam: {e}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("descrição não é um pipeline"))?;
        let sink = pipeline
            .by_name("sink")
            .ok_or_else(|| anyhow!("sink ausente"))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("sink não é AppSink"))?;
        let (on_frame, due, interval, stop) = (
            self.on_frame.clone(),
            self.due.clone(),
            self.interval.clone(),
            self.stop.clone(),
        );
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if stop.load(Relaxed) {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    // Arrival time on our own clock; the GStreamer PTS is ignored on purpose.
                    let t = crate::platform::clock::now_100ns();
                    if !limiter_accept(&due, t, interval.load(Relaxed)) {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    if let Ok(frame) = Frame::from_sample(&sample)
                        && let Ok(mut cb) = on_frame.lock()
                    {
                        (*cb)(&frame, t);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        Ok(Live { pipeline, sink, va })
    }

    /// Builds and starts a pipeline, waiting (bounded) for the device to open; on failure it is
    /// shut down again and the error carries a user-facing message.
    fn bring_up(&self, va: bool) -> Result<Live> {
        let live = self.build(va)?;
        let started = live.pipeline.set_state(gst::State::Playing).map(|_| ());
        let settled = match started {
            Ok(()) => live.pipeline.state(START_TIMEOUT).0.map(|_| ()),
            Err(e) => Err(e),
        };
        if settled.is_err() {
            let detail = live
                .pipeline
                .bus()
                .and_then(|b| b.pop_filtered(&[gst::MessageType::Error]))
                .map(|m| match m.view() {
                    gst::MessageView::Error(e) => {
                        format!("{} {}", e.error(), e.debug().unwrap_or_default())
                    }
                    _ => String::new(),
                })
                .unwrap_or_default();
            live.shutdown();
            bail!("{}", open_error(&detail));
        }
        Ok(live)
    }

    fn swap_to_system(&self) -> Result<()> {
        let fresh = self.bring_up(false)?;
        let old = self.live.lock().ok().and_then(|mut l| l.replace(fresh));
        if let Some(old) = old {
            old.shutdown();
        }
        Ok(())
    }

    fn bus(&self) -> Option<gst::Bus> {
        self.live
            .lock()
            .ok()
            .and_then(|l| l.as_ref().and_then(|x| x.pipeline.bus()))
    }

    fn is_va(&self) -> bool {
        self.live
            .lock()
            .ok()
            .and_then(|l| l.as_ref().map(|x| x.va))
            .unwrap_or(false)
    }
}

/// Watches the bus: VA -> system downgrade, and `closed` on EOS / fatal errors (unplug).
fn bus_loop(shared: &Shared, closed: &AtomicBool, soft: &AtomicBool) {
    let started = Instant::now();
    while !shared.stop.load(Relaxed) {
        let Some(bus) = shared.bus() else { break };
        let msg = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        );
        if shared.stop.load(Relaxed) {
            break;
        }
        let va = shared.is_va();
        let mut downgrade = va && soft.load(Relaxed);
        let mut fatal = false;
        if let Some(m) = msg {
            match m.view() {
                gst::MessageView::Error(e) => {
                    eprintln!("[webcam] erro no pipeline: {} ({:?})", e.error(), e.debug());
                    if va && started.elapsed() < VA_GRACE {
                        downgrade = true;
                    } else {
                        fatal = true;
                    }
                }
                gst::MessageView::Eos(_) => fatal = true,
                _ => {}
            }
        }
        if downgrade && va {
            eprintln!("[webcam] caminho VA indisponível; usando memória de sistema");
            match shared.swap_to_system() {
                Ok(()) => continue,
                Err(e) => {
                    eprintln!("[webcam] {e:#}");
                    fatal = true;
                }
            }
        }
        if fatal {
            closed.store(true, Relaxed);
            break;
        }
    }
}

/// A running camera. Dropping it stops the stream and joins its thread.
pub struct Cam {
    shared: Arc<Shared>,
    bus: Option<std::thread::JoinHandle<()>>,
}

impl Cam {
    /// Streams `link` (a `/dev/videoN` path) as NV12 frames of `target` size. `closed` is raised
    /// on EOS / unrecoverable errors (camera unplugged). `soft`: the encoder fell back to
    /// OpenH264, so VA frames are useless.
    pub fn start(
        _gpu: &Gpu,
        link: &str,
        fps: u32,
        target: CaptureTarget,
        soft: Arc<AtomicBool>,
        on_frame: OnFrame,
        closed: Arc<AtomicBool>,
    ) -> Result<Self> {
        gst_init()?;
        #[cfg(test)]
        if is_test_track(link)
            && let Ok(mut opens) = TEST_TRACK_OPENS.lock()
        {
            opens.push(link.to_string());
        }
        let modes = probe_modes(link)?;
        let mode = choose_mode(&modes, fps)
            .ok_or_else(|| anyhow!("Não foi possível ler os modos da webcam."))?;
        eprintln!(
            "[webcam] {link}: {:?} {} {}x{}@{}",
            mode.codec, mode.format, mode.w, mode.h, mode.fps
        );
        let shared = Arc::new(Shared {
            path: link.to_string(),
            mode,
            target,
            on_frame: Arc::new(Mutex::new(on_frame)),
            due: Arc::new(AtomicI64::new(0)),
            interval: Arc::new(AtomicI64::new(crate::capture::interval_100ns(fps))),
            stop: Arc::new(AtomicBool::new(false)),
            live: Mutex::new(None),
        });
        let first = if target.va_memory {
            match shared.bring_up(true) {
                Ok(l) => l,
                Err(e) if e.to_string() == BUSY_MSG => return Err(e),
                Err(e) => {
                    eprintln!("[webcam] caminho VA falhou ({e:#}); usando memória de sistema");
                    shared.bring_up(false)?
                }
            }
        } else {
            shared.bring_up(false)?
        };
        if let Ok(mut l) = shared.live.lock() {
            *l = Some(first);
        }
        let (sh, cl) = (shared.clone(), closed);
        let bus = std::thread::Builder::new()
            .name("instscreen-webcam-bus".into())
            .spawn(move || bus_loop(&sh, &cl, &soft));
        match bus {
            Ok(b) => Ok(Self {
                shared,
                bus: Some(b),
            }),
            Err(e) => {
                shared.stop.store(true, Relaxed);
                if let Some(l) = shared.live.lock().ok().and_then(|mut l| l.take()) {
                    l.shutdown();
                }
                bail!("falha ao iniciar a thread da webcam: {e}");
            }
        }
    }

    pub fn set_fps(&self, fps: u32) {
        self.shared
            .interval
            .store(crate::capture::interval_100ns(fps), Relaxed);
    }
}

impl Drop for Cam {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        if let Some(b) = self.bus.take() {
            let _ = b.join();
        }
        let live = self.shared.live.lock().ok().and_then(|mut l| l.take());
        if let Some(live) = live {
            live.shutdown();
        }
    }
}

/// Launch string for the local RGBA preview: same PipeWire/V4L2 source selection as streaming,
/// converted to tightly packed RGBA frames for the preview slot.
#[allow(dead_code)] // used by WebcamPreview::start_with_slot and Linux builds
pub(crate) fn preview_launch(path: &str, mode: &Mode) -> Result<String> {
    #[cfg(test)]
    if path == TEST_PREVIEW_PLAYING_FAIL {
        return Ok("filesrc location=/dev/instscreen-no-such-preview-file ! \
                   appsink name=sink sync=false max-buffers=2 drop=true"
            .to_string());
    }
    let src = source_element(path)?;
    if mode.w == 0 || mode.h == 0 {
        bail!("modo de webcam inválido");
    }
    let input = match mode.codec {
        Codec::Raw => {
            if raw_rank(&mode.format).is_none() {
                bail!("formato de webcam não suportado ({})", mode.format);
            }
            format!(
                "video/x-raw,format={},width={},height={},framerate={}/1",
                mode.format, mode.w, mode.h, mode.fps
            )
        }
        Codec::Jpeg => format!(
            "image/jpeg,width={},height={},framerate={}/1 ! jpegdec",
            mode.w, mode.h, mode.fps
        ),
    };
    Ok(format!(
        "{src} ! {input} ! videoconvertscale add-borders=true ! \
         video/x-raw,format=RGBA,width={},height={} ! \
         appsink name=sink sync=false max-buffers=2 drop=true",
        mode.w, mode.h
    ))
}

#[allow(dead_code)] // used by WebcamPreview::start_with_slot
fn sample_to_rgba(sample: &gst::Sample) -> Result<(u32, u32, Vec<u8>)> {
    let buffer = sample
        .buffer()
        .ok_or_else(|| anyhow!("quadro sem buffer"))?;
    let caps = sample.caps().ok_or_else(|| anyhow!("quadro sem caps"))?;
    let info = gst_video::VideoInfo::from_caps(caps)
        .map_err(|e| anyhow!("caps inválidas na prévia: {e}"))?;
    if info.format() != gst_video::VideoFormat::Rgba {
        bail!("formato da prévia não é RGBA");
    }
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|e| anyhow!("quadro de prévia ilegível: {e}"))?;
    let (w, h) = (info.width() as usize, info.height() as usize);
    let stride = usize::try_from(frame.plane_stride()[0])
        .map_err(|_| anyhow!("stride inválido na prévia"))?;
    let row = w
        .checked_mul(4)
        .ok_or_else(|| anyhow!("largura inválida na prévia"))?;
    if w == 0 || h == 0 || stride < row {
        bail!("quadro de prévia inválido");
    }
    let need = (h - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(row))
        .ok_or_else(|| anyhow!("tamanho inválido na prévia"))?;
    let data = frame
        .plane_data(0)
        .map_err(|e| anyhow!("plano da prévia ilegível: {e}"))?;
    if data.len() < need {
        bail!("quadro de prévia curto");
    }
    let mut rgba = vec![0u8; row * h];
    for y in 0..h {
        let src = &data[y * stride..y * stride + row];
        rgba[y * row..(y + 1) * row].copy_from_slice(src);
    }
    Ok((w as u32, h as u32, rgba))
}

#[allow(dead_code)] // public pre-live preview API for Tela 02 and contract tests
impl WebcamPreview {
    /// Starts a local RGBA preview for `link` (a `/dev/videoN` path). Returns immediately;
    /// probe, open and Playing failures are published asynchronously through [`Self::error`].
    pub fn start(link: &str) -> Result<Self> {
        Self::start_with_slot(link, WebcamPreviewSlot::new())
    }

    fn start_with_slot(link: &str, slot: WebcamPreviewSlot) -> Result<Self> {
        #[cfg(test)]
        if let Some(result) = test_preview(link, slot.clone()) {
            return result;
        }
        if !valid_path(link)
            || (link.starts_with("/dev/pipewire/") && pipewire_serial(link).is_none())
        {
            bail!("caminho de webcam inválido");
        }
        let link = link.to_string();
        let preview = WebcamPreview::spawn(slot, "instscreen-webcam-preview", move |ctx| {
            crate::prio::below_normal("Capture");
            if ctx.stop_requested() {
                return;
            }
            if let Err(e) = gst_init() {
                ctx.fail(format!("{e:#}"));
                return;
            }
            let modes = match probe_modes(&link) {
                Ok(modes) => modes,
                Err(e) => {
                    if !ctx.stop_requested() {
                        ctx.fail(format!("{e:#}"));
                    }
                    return;
                }
            };
            if ctx.stop_requested() {
                return;
            }
            let mode = match choose_mode(&modes, 30) {
                Some(mode) => mode,
                None => {
                    if !ctx.stop_requested() {
                        ctx.fail("Não foi possível ler os modos da webcam.");
                    }
                    return;
                }
            };
            let desc = match preview_launch(&link, &mode) {
                Ok(desc) => desc,
                Err(e) => {
                    if !ctx.stop_requested() {
                        ctx.fail(format!("{e:#}"));
                    }
                    return;
                }
            };
            let pipeline = match gst::parse::launch(&desc) {
                Ok(element) => match element.downcast::<gst::Pipeline>() {
                    Ok(pipeline) => pipeline,
                    Err(_) => {
                        if !ctx.stop_requested() {
                            ctx.fail("descrição da prévia não é um pipeline");
                        }
                        return;
                    }
                },
                Err(e) => {
                    if !ctx.stop_requested() {
                        ctx.fail(format!("pipeline da prévia: {e}"));
                    }
                    return;
                }
            };
            let Some(sink) = pipeline
                .by_name("sink")
                .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            else {
                if !ctx.stop_requested() {
                    ctx.fail("sink da prévia ausente");
                }
                return;
            };
            let cancel_pipeline = pipeline.clone();
            ctx.set_cancel(move || {
                let _ = cancel_pipeline.set_state(gst::State::Null);
            });
            let callback_ctx = ctx.clone();
            sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        if callback_ctx.stop_requested() {
                            return Ok(gst::FlowSuccess::Ok);
                        }
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if callback_ctx.stop_requested() {
                            return Ok(gst::FlowSuccess::Ok);
                        }
                        match sample_to_rgba(&sample) {
                            Ok((w, h, rgba)) => {
                                callback_ctx.publish(w, h, rgba);
                                Ok(gst::FlowSuccess::Ok)
                            }
                            Err(e) => {
                                callback_ctx.fail(format!("Falha na prévia da webcam: {e}"));
                                Err(gst::FlowError::Error)
                            }
                        }
                    })
                    .build(),
            );
            let started = pipeline.set_state(gst::State::Playing).map(|_| ());
            let settled = match started {
                Ok(()) => pipeline.state(START_TIMEOUT).0.map(|_| ()),
                Err(e) => Err(e),
            };
            if settled.is_err() {
                let detail = pipeline
                    .bus()
                    .and_then(|b| b.pop_filtered(&[gst::MessageType::Error]))
                    .map(|m| match m.view() {
                        gst::MessageView::Error(e) => {
                            format!("{} {}", e.error(), e.debug().unwrap_or_default())
                        }
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                sink.set_callbacks(gst_app::AppSinkCallbacks::builder().build());
                let _ = pipeline.set_state(gst::State::Null);
                let _ = pipeline.state(gst::ClockTime::from_seconds(2));
                ctx.clear_cancel();
                if !ctx.stop_requested() {
                    ctx.fail(open_error(&detail));
                }
                return;
            }
            let bus = pipeline.bus();
            while !ctx.stop_requested() {
                let msg = bus.as_ref().and_then(|b| {
                    b.timed_pop_filtered(
                        gst::ClockTime::from_mseconds(50),
                        &[gst::MessageType::Error, gst::MessageType::Eos],
                    )
                });
                if ctx.stop_requested() {
                    break;
                }
                if let Some(m) = msg {
                    match m.view() {
                        gst::MessageView::Error(e) => {
                            let detail = format!("{} {}", e.error(), e.debug().unwrap_or_default());
                            ctx.fail(open_error(&detail));
                            break;
                        }
                        gst::MessageView::Eos(_) => {
                            ctx.fail("A webcam foi desconectada.");
                            break;
                        }
                        _ => {}
                    }
                }
            }
            sink.set_callbacks(gst_app::AppSinkCallbacks::builder().build());
            let _ = pipeline.set_state(gst::State::Null);
            let _ = pipeline.state(gst::ClockTime::from_seconds(2));
            ctx.clear_cancel();
        })?;
        Ok(preview)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn cand(name: &str, path: Option<&str>, usable: bool) -> Candidate {
        Candidate {
            name: name.into(),
            path: path.map(Into::into),
            usable,
        }
    }

    fn mode(codec: Codec, format: &str, w: u32, h: u32, fps: u32) -> Mode {
        Mode {
            codec,
            format: format.into(),
            w,
            h,
            fps,
        }
    }

    fn target() -> CaptureTarget {
        CaptureTarget {
            out_w: 1280,
            out_h: 720,
            va_memory: false,
        }
    }

    #[test]
    fn dedups_by_path_and_cleans_names() {
        let c = [
            cand("Elgato Facecam (V4L2)", Some("/dev/video0"), true),
            cand("Elgato Facecam", Some("/dev/video0"), true),
            cand("Mic only", None, true),
            cand("Metadata (V4L2)", Some("/dev/video1"), false),
            cand("Evil", Some("/dev/video2 ! fakesink"), true),
            cand(" (V4L2)", Some("/dev/video3"), true),
        ];
        assert_eq!(
            pick_devices(&c),
            vec![
                ("Elgato Facecam".to_string(), "/dev/video0".to_string()),
                ("/dev/video3".to_string(), "/dev/video3".to_string()),
            ]
        );
        assert!(pick_devices(&[]).is_empty());
    }

    #[test]
    fn path_validation() {
        assert!(valid_path("/dev/video0"));
        assert!(valid_path("/dev/v4l/by-id/usb-Elgato_Facecam-video-index0"));
        for bad in [
            "",
            "video0",
            "/dev/",
            "/dev/video0 ! x",
            "/dev/../etc/passwd",
            "/tmp/x",
            "/dev/a\"b",
            "/dev/a;b",
        ] {
            assert!(!valid_path(bad), "{bad}");
        }
    }

    #[test]
    fn mode_choice_prefers_raw_and_target_fps() {
        let facecam = [
            mode(Codec::Raw, "UYVY", 1920, 1080, 60),
            mode(Codec::Raw, "UYVY", 1920, 1080, 30),
            mode(Codec::Raw, "UYVY", 1280, 720, 60),
            mode(Codec::Jpeg, "", 1920, 1080, 60),
            mode(Codec::Jpeg, "", 1920, 1080, 30),
        ];
        assert_eq!(best_size(&facecam), Some((1920, 1080)));
        assert_eq!(choose_mode(&facecam, 30), Some(facecam[1].clone()));
        assert_eq!(choose_mode(&facecam, 60), Some(facecam[0].clone()));
        assert_eq!(choose_mode(&facecam, 144), Some(facecam[0].clone()));
        // Raw only reaches 5 fps at full size: JPEG that reaches the target wins.
        let slow = [
            mode(Codec::Raw, "YUY2", 1920, 1080, 5),
            mode(Codec::Jpeg, "", 1920, 1080, 30),
        ];
        assert_eq!(choose_mode(&slow, 30), Some(slow[1].clone()));
        // 4K only: the smallest mode over 1080p (shared picker rule).
        let uhd = [
            mode(Codec::Raw, "NV12", 3840, 2160, 30),
            mode(Codec::Raw, "NV12", 7680, 4320, 30),
        ];
        assert_eq!(best_size(&uhd), Some((3840, 2160)));
        assert_eq!(choose_mode(&[], 30), None);
    }

    #[test]
    fn launch_strings_parse() {
        gst_init().expect("gst");
        let raw = mode(Codec::Raw, "UYVY", 1920, 1080, 60);
        let jpeg = mode(Codec::Jpeg, "", 1280, 720, 30);
        for (m, va) in [(&raw, false), (&jpeg, false), (&raw, true), (&jpeg, true)] {
            let d = cam_launch("/dev/video0", m, &target(), va).unwrap();
            assert!(d.starts_with("v4l2src device=/dev/video0 ! "), "{d}");
            assert_eq!(d.contains("vapostproc"), va, "{d}");
            assert_eq!(d.contains("jpegdec"), m.codec == Codec::Jpeg, "{d}");
            // Building (not running) needs only the plugins; v4l2src opens the device lazily.
            if gst::ElementFactory::find("v4l2src").is_some()
                && (!va || gst::ElementFactory::find("vapostproc").is_some())
            {
                gst::parse::launch(&d).unwrap_or_else(|e| panic!("{d}: {e}"));
            }
        }
        assert!(cam_launch("/dev/video0 ! fakesink", &raw, &target(), false).is_err());
        let weird = mode(Codec::Raw, "GRAY8 ! x", 1, 1, 1);
        assert!(cam_launch("/dev/video0", &weird, &target(), false).is_err());
    }

    #[test]
    fn pipewire_launch_uses_pipewiresrc_with_same_mode_selection() {
        let m = mode(Codec::Raw, "NV12", 320, 180, 30);
        let preview = preview_launch("/dev/pipewire/42", &m).unwrap();
        assert!(
            preview.starts_with("pipewiresrc target-object=42 "),
            "prévia PipeWire precisa usar pipewiresrc: {preview}"
        );
        assert!(
            preview.contains("video/x-raw,format=NV12,width=320,height=180,framerate=30/1"),
            "mesma seleção de modo/caps da captura normal: {preview}"
        );
        assert!(
            preview.contains("video/x-raw,format=RGBA,width=320,height=180"),
            "saída RGBA da prévia: {preview}"
        );
        let cam = cam_launch("/dev/pipewire/42", &m, &target(), false).unwrap();
        assert!(
            cam.starts_with("pipewiresrc target-object=42 "),
            "captura normal e prévia compartilham a seleção PipeWire: {cam}"
        );
        assert!(
            preview_launch("/dev/pipewire/nao-e-node", &m).is_err(),
            "pseudo-link PipeWire inválido"
        );
        assert_eq!(
            normalize_device_path("pipewire://57"),
            Some("/dev/pipewire/57".to_string())
        );
        assert_eq!(
            normalize_device_path("58"),
            Some("/dev/pipewire/58".to_string())
        );
        assert_eq!(normalize_device_path("pipewire://0"), None);
        assert_eq!(
            pick_devices(&[
                cand("Cam V4L2", Some("/dev/video0"), true),
                cand("Cam PipeWire", Some("pipewire://42"), true),
                cand("Cam PipeWire dup", Some("/dev/pipewire/42"), true),
            ]),
            vec![
                ("Cam V4L2".to_string(), "/dev/video0".to_string()),
                ("Cam PipeWire".to_string(), "/dev/pipewire/42".to_string()),
            ]
        );
    }

    #[test]
    fn caps_to_modes() {
        gst_init().expect("gst");
        let caps = test_caps();
        let modes = modes_from_caps(&caps);
        assert!(modes.contains(&mode(Codec::Raw, "UYVY", 1920, 1080, 60)));
        assert!(modes.contains(&mode(Codec::Raw, "UYVY", 1920, 1080, 30)));
        assert!(modes.contains(&mode(Codec::Jpeg, "", 1280, 720, 30)));
        // DMA-BUF twins and unknown formats are skipped.
        assert!(modes.iter().all(|m| m.format != "GRAY8"));
        assert_eq!(modes.iter().filter(|m| m.w == 640).count(), 1);
    }

    #[test]
    fn error_messages() {
        assert_eq!(open_error("Device or resource busy"), BUSY_MSG);
        assert!(open_error("Permission denied").contains("permissão"));
        assert!(open_error("No such device").contains("desconectada"));
        assert!(open_error("boom").contains("boom"));
    }

    #[test]
    fn missing_device_errors_cleanly() {
        assert!(probe_modes("/dev/instscreen-no-such-video").is_err());
        assert!(size("not a path").is_err());
    }

    #[test]
    fn pipewire_selection_targets_object_serial_not_node_id() {
        // Câmera escolhida: node.id 42, object.serial 107. Outra câmera tem serial 42.
        let chosen = gst::Structure::builder("props")
            .field("object.id", 42i32)
            .field("object.serial", 107i32)
            .build();
        let other = gst::Structure::builder("props")
            .field("object.serial", 42i32)
            .build();
        let list = pick_devices(&[
            Candidate {
                name: "Escolhida".into(),
                path: device_link(&chosen),
                usable: true,
            },
            Candidate {
                name: "Outra".into(),
                path: device_link(&other),
                usable: true,
            },
        ]);
        assert_eq!(
            list,
            vec![
                ("Escolhida".to_string(), "/dev/pipewire/107".to_string()),
                ("Outra".to_string(), "/dev/pipewire/42".to_string()),
            ],
            "o link PipeWire precisa vir do object.serial, não do node.id"
        );
        let m = mode(Codec::Raw, "NV12", 320, 180, 30);
        let chosen_launch = preview_launch(&list[0].1, &m).unwrap();
        assert!(
            chosen_launch.starts_with("pipewiresrc target-object=107 "),
            "a câmera escolhida (serial 107) deve ser aberta pelo serial: {chosen_launch}"
        );
        assert!(
            !chosen_launch.contains("target-object=42"),
            "node.id 42 não pode confundir com o serial da outra câmera: {chosen_launch}"
        );
        let other_launch = preview_launch(&list[1].1, &m).unwrap();
        assert!(other_launch.starts_with("pipewiresrc target-object=42 "));
    }

    #[test]
    fn pipewire_enumeration_reads_serial_and_textual_properties() {
        let textual_serial = gst::Structure::builder("props")
            .field("object.serial", "108")
            .build();
        assert_eq!(
            device_link(&textual_serial).as_deref(),
            Some("/dev/pipewire/108")
        );

        let bare_serial = gst::Structure::builder("props")
            .field("serial", "109")
            .build();
        assert_eq!(
            device_link(&bare_serial).as_deref(),
            Some("/dev/pipewire/109")
        );

        let textual_node = gst::Structure::builder("props")
            .field("object.id", "43")
            .build();
        assert_eq!(
            device_link(&textual_node),
            None,
            "object.id textual não pode virar target-object"
        );

        let integer_node = gst::Structure::builder("props")
            .field("node.id", 44i32)
            .build();
        assert_eq!(
            device_link(&integer_node),
            None,
            "node.id não pode virar target-object"
        );

        let invalid = gst::Structure::builder("props")
            .field("object.id", 42i32)
            .field("object.serial", "não-é-número")
            .build();
        assert_eq!(
            device_link(&invalid),
            None,
            "serial presente e inválido não pode cair no node.id 42"
        );

        let available = Candidate {
            name: "Cam PipeWire".into(),
            path: device_link(&textual_serial),
            usable: true,
        };
        assert_eq!(
            pick_devices(&[available]),
            vec![("Cam PipeWire".to_string(), "/dev/pipewire/108".to_string())],
            "câmera só via PipeWire, com serial textual e sem /dev, fica na lista"
        );
    }

    #[test]
    fn pipewire_node_ids_do_not_become_targets_and_u64_serial_is_preserved() {
        let object_id = gst::Structure::builder("props")
            .field("object.id", 42i32)
            .build();
        assert_eq!(
            device_link(&object_id),
            None,
            "object.id sozinho não é object.serial e não pode virar target-object"
        );
        let node_id = gst::Structure::builder("props")
            .field("node.id", 43i32)
            .build();
        assert_eq!(
            device_link(&node_id),
            None,
            "node.id sozinho não pode virar target-object"
        );
        let pipewire_node = gst::Structure::builder("props")
            .field("pipewire.node", 44i32)
            .build();
        assert_eq!(
            device_link(&pipewire_node),
            None,
            "pipewire.node sozinho não pode virar target-object"
        );
        let device_id = gst::Structure::builder("props")
            .field("device.id", 45i32)
            .build();
        assert_eq!(
            device_link(&device_id),
            None,
            "device.id sozinho não pode virar target-object"
        );
        let textual_node = gst::Structure::builder("props")
            .field("object.id", "46")
            .build();
        assert_eq!(
            device_link(&textual_node),
            None,
            "object.id textual também não pode virar target-object"
        );

        let numeric = gst::Structure::builder("props")
            .field("object.serial", 4_294_967_296u64)
            .build();
        assert_eq!(
            device_link(&numeric).as_deref(),
            Some("/dev/pipewire/4294967296"),
            "serial 64 bits não pode ser truncado para u32"
        );
        let textual = gst::Structure::builder("props")
            .field("serial", "4294967296")
            .build();
        assert_eq!(
            device_link(&textual).as_deref(),
            Some("/dev/pipewire/4294967296"),
            "serial 64 bits textual precisa ser preservado"
        );
        let m = mode(Codec::Raw, "NV12", 320, 180, 30);
        let launch = preview_launch("/dev/pipewire/4294967296", &m).unwrap();
        assert!(
            launch.starts_with("pipewiresrc target-object=4294967296 "),
            "launch precisa preservar o serial 64 bits: {launch}"
        );
    }

    fn wait_preview_error(preview: &WebcamPreview, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(error) = preview.error() {
                return error;
            }
            assert!(
                Instant::now() < deadline,
                "falha da prévia não foi publicada em error()"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn preview_start_is_non_blocking_and_publishes_probe_failure_async() {
        let started = Instant::now();
        let preview = WebcamPreview::start("/dev/instscreen-no-such-camera")
            .expect("start retorna sem esperar a sondagem/abertura");
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "start bloqueou a UI por {:?}",
            started.elapsed()
        );
        let error = wait_preview_error(&preview, Duration::from_secs(7));
        let lower = error.to_ascii_lowercase();
        assert!(
            lower.contains("webcam") || lower.contains("desconectada"),
            "erro de sondagem inesperado: {error}"
        );
        let dropped = Instant::now();
        drop(preview);
        assert!(
            dropped.elapsed() < Duration::from_secs(2),
            "Drop da prévia bloqueou por {:?}",
            dropped.elapsed()
        );
    }

    #[test]
    fn preview_start_publishes_playing_failure_async() {
        let started = Instant::now();
        let preview = WebcamPreview::start(TEST_PREVIEW_PLAYING_FAIL)
            .expect("start retorna sem esperar a webcam chegar a Playing");
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "start bloqueou a UI por {:?}",
            started.elapsed()
        );
        let error = wait_preview_error(&preview, Duration::from_secs(8));
        let lower = error.to_ascii_lowercase();
        assert!(
            lower.contains("webcam") || lower.contains("desconectada"),
            "erro ao passar a Playing inesperado: {error}"
        );
        assert!(
            preview.latest().is_none(),
            "sem quadros após falha de abertura"
        );
        let dropped = Instant::now();
        drop(preview);
        assert!(
            dropped.elapsed() < Duration::from_secs(2),
            "Drop da prévia bloqueou por {:?}",
            dropped.elapsed()
        );
    }

    fn test_caps() -> gst::Caps {
        std::str::FromStr::from_str(
            "video/x-raw, format=(string)UYVY, width=(int)1920, height=(int)1080, \
             framerate=(fraction){ 60/1, 30/1 }; \
             video/x-raw(memory:DMABuf), format=(string)DMA_DRM, width=(int)1920, \
             height=(int)1080, framerate=(fraction)60/1; \
             video/x-raw, format=(string)GRAY8, width=(int)320, height=(int)240, \
             framerate=(fraction)30/1; \
             video/x-raw, format=(string)YUY2, width=(int)640, height=(int)[ 16, 4096 ], \
             framerate=(fraction)[ 1/1, 30/1 ]; \
             image/jpeg, width=(int)1280, height=(int)720, framerate=(fraction){ 30/1 }",
        )
        .expect("caps")
    }

    /// Live test: needs a real camera (`/dev/video*`) and runs outside the sandbox.
    #[test]
    #[ignore = "needs a webcam"]
    fn webcam_live_smoke() {
        use crate::media::venc::Override;
        use crate::pipeline::{Preset, VideoPipeline};
        let cams = list();
        eprintln!("webcams: {cams:?}");
        let Some(src) = cams.into_iter().next() else {
            eprintln!("no webcam found; nothing to test");
            return;
        };
        let Source::Webcam { link, .. } = &src else {
            panic!("not a webcam source");
        };
        let modes = probe_modes(link).expect("modes");
        eprintln!(
            "device {link}; {} modes; chosen {:?}",
            modes.len(),
            choose_mode(&modes, 30)
        );
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let preset = Preset {
            // Small output: the debug-build software encoder must keep up with 30 fps.
            height: 360,
            fps: 30,
            kbps: 1000,
        };
        let pipe = VideoPipeline::start_inner(
            Arc::new(Gpu::new().expect("gpu")),
            &src,
            preset,
            false,
            Some(Override::Software),
            move |f| {
                let _ = tx.send(f.keyframe);
            },
        )
        .expect("pipeline");
        eprintln!("output {}x{}", pipe.out_w, pipe.out_h);
        // Camera start-up takes a moment: count from the first encoded frame.
        let first_key = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("first frame");
        std::thread::sleep(Duration::from_secs(2));
        assert!(!pipe.source_closed());
        let captured = pipe
            .stats
            .captured
            .load(std::sync::atomic::Ordering::Relaxed);
        drop(pipe);
        let frames: Vec<bool> = rx.try_iter().collect();
        eprintln!(
            "captured {captured}, {} encoded frames after the first",
            frames.len()
        );
        assert!(frames.len() >= 30, "only {} frames", frames.len());
        assert!(captured >= 30, "captured only {captured}");
        assert!(first_key, "first frame must be a keyframe");
    }

    proptest! {
        #[test]
        fn pick_devices_never_panics_and_dedups(
            raw in proptest::collection::vec(("[ -~]{0,20}", proptest::option::of("[ -~]{0,30}"), any::<bool>()), 0..12)
        ) {
            let cands: Vec<Candidate> = raw.into_iter().map(|(name, path, usable)| Candidate { name, path, usable }).collect();
            let out = pick_devices(&cands);
            let mut paths: Vec<_> = out.iter().map(|(_, p)| p.clone()).collect();
            prop_assert!(paths.iter().all(|p| valid_path(p)));
            paths.sort();
            paths.dedup();
            prop_assert_eq!(paths.len(), out.len());
        }

        #[test]
        fn choose_mode_returns_best_size(
            raw in proptest::collection::vec((any::<bool>(), 1u32..8000, 1u32..5000, 1u32..240), 0..10),
            fps in 1u32..240,
        ) {
            let modes: Vec<Mode> = raw.into_iter().map(|(j, w, h, f)| mode(if j { Codec::Jpeg } else { Codec::Raw }, if j { "" } else { "NV12" }, w, h, f)).collect();
            match choose_mode(&modes, fps) {
                None => prop_assert!(modes.is_empty()),
                Some(m) => {
                    prop_assert!(modes.contains(&m));
                    prop_assert_eq!(Some((m.w, m.h)), best_size(&modes));
                }
            }
        }

        #[test]
        fn launch_never_panics(path in "[ -~]{0,40}", fmt in "[ -~]{0,10}") {
            let m = mode(Codec::Raw, &fmt, 640, 480, 30);
            let r = cam_launch(&path, &m, &target(), false);
            if r.is_ok() {
                prop_assert!(valid_path(&path));
            }
        }
    }
}
