//! Linux audio: PipeWire capture of the whole system, the system minus one app, or chosen apps,
//! encoded to Opus and sent to the viewers (same output contract as the WASAPI twin), plus device
//! and app enumeration. Portable parts live in `crate::media::audio` / `crate::media::pwmatch`.
//!
//! Architecture: a PipeWire loop thread (`pw::start_capture`) delivers exact 20 ms stereo frames
//! over a bounded pooled channel to the `instscreen-audio` thread, which encodes and sends them.
//! Whole-system capture lets the session manager connect to the default sink's monitor (it
//! follows default-device changes by itself). Per-app and "everything but" capture create their
//! own links from each matching `Stream/Output/Audio` node into our capture stream (see
//! `pw::LinkManager`); links made by other clients are never touched and our own process is never
//! captured.

pub(crate) use crate::media::audio::*;

use super::pw;
use crate::media::pwmatch::{
    DeviceKind, Selector, advance_rtp, app_list, classify_device, device_label, process_tree_pids,
    session_list, sort_devices,
};
pub(crate) use crate::media::pwmatch::{FRAME_MS, keepalive_step};
use crate::rtc::Hub;
use anyhow::{Result, anyhow, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::RecvTimeoutError;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 20 ms at 48 kHz, per channel.
const FRAME: usize = 960;

/// Per-app/system audio capture handle; dropping it stops capture and joins both threads.
pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    selector: pw::SelectorHandle,
    meter: Arc<SoundMeter>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    pub fn start(mode: AudioMode, hub: Arc<Hub>) -> Result<Option<Self>> {
        if mode == AudioMode::Off {
            return Ok(None);
        }
        if matches!(&mode, AudioMode::Apps(a) if a.is_empty()) {
            bail!("nenhum app selecionado para o áudio");
        }
        let link = Selector::from_mode(&mode);
        let tap = pw::start_capture(pw::CaptureSpec {
            node_name: "instscreen-capture",
            role: "Music",
            channels: 2,
            frame_samples: FRAME,
            out_channels: 2,
            target: None,
            capture_sink: link.is_none(),
            link,
        })?;
        let selector = tap.selector_handle();
        let mut enc = rusty_opus::OpusEncoder::new(RATE as i32, 2, rusty_opus::Application::Audio)
            .map_err(|e| anyhow!("opus: {e:?}"))?;
        enc.bitrate_bps = 128_000;
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let meter = Arc::new(SoundMeter::new());
        let m = meter.clone();
        let thread = std::thread::Builder::new()
            .name("instscreen-audio".into())
            .spawn(move || {
                crate::prio::below_normal("Audio");
                if let Err(e) = encode_loop(&tap, enc, &hub, &s, &m) {
                    eprintln!("[audio] parou: {e:#}");
                }
                // `tap` drops here: the PipeWire thread is quit and joined.
            })?;
        Ok(Some(Self {
            stop,
            selector,
            meter,
            thread: Some(thread),
        }))
    }

    /// Changes the filter on the live capture without dropping the PipeWire stream, the Opus
    /// encoder or the RTP timeline. `Off` keeps the track alive as silence.
    #[allow(dead_code)]
    pub fn reconfigure(&self, mode: AudioMode) -> Result<()> {
        if matches!(&mode, AudioMode::Apps(apps) if apps.is_empty()) {
            bail!("nenhum app selecionado para o áudio");
        }
        self.meter.reset();
        self.selector.set(Selector::from_mode(&mode))
    }

    #[allow(dead_code)]
    pub fn is_legacy_fallback(&self) -> bool {
        false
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

/// Encodes 20 ms stereo frames, or silence when nothing is linked, into the Opus/RTP track.
fn encode_loop(
    tap: &pw::CaptureTap,
    mut enc: rusty_opus::OpusEncoder,
    hub: &Hub,
    stop: &AtomicBool,
    meter: &SoundMeter,
) -> Result<()> {
    let mut rtp: u64 = 0;
    let mut packet = vec![0u8; 4000];
    let silence = vec![0f32; FRAME * 2];
    let mut send = |frame: &[f32], rtp: &mut u64| -> Result<()> {
        let timestamp = advance_rtp(rtp, FRAME);
        // Only encode when somebody listens; the RTP clock always advances.
        if hub.len() > 0 {
            let len = enc
                .encode(frame, FRAME, &mut packet)
                .map_err(|e| anyhow!("opus: {e:?}"))?;
            hub.send_audio(&packet[..len], timestamp);
        }
        Ok(())
    };
    let mut next_silence = Instant::now() + FRAME_MS;
    let (mut lost, mut last_log) = (0u64, Instant::now());
    while !stop.load(Relaxed) {
        let now_lost = tap.dropped();
        if now_lost != lost && last_log.elapsed() > Duration::from_secs(5) {
            eprintln!(
                "[audio] {} quadros descartados (codificação lenta)",
                now_lost - lost
            );
            (lost, last_log) = (now_lost, Instant::now());
        }
        match tap.recv_timeout(Duration::from_millis(10)) {
            Ok(frame) => {
                meter.note(&frame);
                send(&frame, &mut rtp)?;
                tap.recycle(frame);
                next_silence = Instant::now() + FRAME_MS;
            }
            Err(RecvTimeoutError::Timeout) => {
                // Nothing playing delivers nothing: keep audio RTP advancing in real time.
                let (due, next) = keepalive_step(Instant::now(), next_silence);
                for _ in 0..due {
                    send(&silence, &mut rtp)?;
                }
                next_silence = next;
                if tap.is_dead() {
                    bail!("o PipeWire encerrou");
                }
            }
            Err(RecvTimeoutError::Disconnected) => bail!("a captura encerrou"),
        }
    }
    Ok(())
}

/// Parses the parent pid out of `/proc/<pid>/stat` (the name field may contain spaces and
/// parentheses, so the fields are counted after the last `)`).
pub(crate) fn parse_stat_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Name of a process: the executable's file name, else the (15-char) `comm`.
fn proc_name(dir: &std::path::Path) -> Option<String> {
    let exe = std::fs::read_link(dir.join("exe")).ok().and_then(|p| {
        let n = p.file_name()?.to_string_lossy().into_owned();
        Some(n.strip_suffix(" (deleted)").unwrap_or(&n).to_string())
    });
    exe.or_else(|| {
        std::fs::read_to_string(dir.join("comm"))
            .ok()
            .map(|c| c.trim().to_string())
    })
    .filter(|n| !n.is_empty())
}

/// This user's processes: (pid, parent pid, exe name), from `/proc`.
pub fn processes() -> Vec<(u32, u32, String)> {
    use std::os::unix::fs::MetadataExt;
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let dir = e.path();
        if std::fs::metadata(&dir).is_ok_and(|m| m.uid() != uid) {
            continue;
        }
        let Some(ppid) = std::fs::read_to_string(dir.join("stat"))
            .ok()
            .and_then(|s| parse_stat_ppid(&s))
        else {
            continue;
        };
        if let Some(name) = proc_name(&dir) {
            out.push((pid, ppid, name));
        }
    }
    out
}

/// Processes wrongly counted as `pid`'s children (a Windows process-loopback quirk): none on Linux.
pub fn adopted(_pid: u32) -> Vec<String> {
    Vec::new()
}

/// Active microphones (`render` false) or outputs (true): (`node.name`, description).
pub fn endpoints(render: bool) -> Vec<(String, String)> {
    let want = if render {
        DeviceKind::Sink
    } else {
        DeviceKind::Source
    };
    sort_devices(
        pw::snapshot()
            .nodes
            .iter()
            .filter(|n| classify_device(&n.class) == Some(want))
            .map(|n| {
                (
                    n.name.clone(),
                    device_label(&n.name, &n.description, &n.nick),
                )
            })
            .collect(),
    )
}

/// Apps that currently play audio, as shown in the "Share audio" picker.
pub fn audio_apps() -> Vec<String> {
    let snap = pw::snapshot();
    let own_pids = process_tree_pids(&processes(), std::process::id());
    app_list(
        snap.nodes
            .iter()
            .filter(|n| n.class == pw::CLASS_APP_OUT)
            .map(|n| &n.props),
        &own_pids,
    )
}

/// Active output app streams with their peak level for the settings list.
#[allow(dead_code)]
pub fn active_audio_sessions() -> Vec<(String, f32)> {
    let snap = pw::snapshot();
    let procs = processes();
    let own_pids = process_tree_pids(&procs, std::process::id());
    let peaks = pw::cached_audio_peaks(&snap);
    session_list(
        snap.nodes
            .iter()
            .filter(|n| n.class == pw::CLASS_APP_OUT)
            .map(|n| (&n.props, peaks.get(&n.id).copied().unwrap_or(0.0))),
        &own_pids,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_ppid_handles_odd_names() {
        assert_eq!(parse_stat_ppid("42 (bash) S 41 42 42 0 -1"), Some(41));
        assert_eq!(parse_stat_ppid("42 (a b) c) R 7 1 1"), Some(7));
        assert_eq!(parse_stat_ppid("garbage"), None);
        assert_eq!(parse_stat_ppid("1 (x)"), None);
    }

    #[test]
    fn keepalive_paces_in_real_time() {
        let t0 = Instant::now();
        assert_eq!(keepalive_step(t0, t0 + FRAME_MS).0, 0);
        let (n, next) = keepalive_step(t0 + FRAME_MS, t0 + FRAME_MS);
        assert_eq!((n, next), (1, t0 + FRAME_MS * 2));
        // a long stall never bursts more than 3 frames and re-anchors the cadence
        let now = t0 + Duration::from_secs(2);
        let (n, next) = keepalive_step(now, t0);
        assert!(n <= 4, "{n}");
        assert_eq!(next, now + FRAME_MS);
    }

    #[test]
    fn own_process_is_listed() {
        let me = std::process::id();
        assert!(processes().iter().any(|(p, _, _)| *p == me));
    }
}
