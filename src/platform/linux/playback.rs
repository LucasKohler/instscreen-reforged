//! Linux audio output through a PipeWire playback stream (stereo f32, 48 kHz). The jitter
//! buffers and mixer are the portable ones in `crate::media::playback`; this file only pulls
//! mixed audio into PipeWire buffers.
//!
//! The stream runs without `RT_PROCESS`: `process` executes on our own `instscreen-playback`
//! loop thread. It takes the mixer with `try_lock` (silence on contention), decodes into a
//! preallocated scratch buffer clamped to its size and never allocates or logs.
//!
//! Device choice: a non-empty `OUT_DEVICE` (a `node.name`) becomes `target.object`; empty means
//! the default sink (the session manager also falls back to it when the named device is gone).
//! A 50 ms loop timer notices `OUT_GEN` changes and recreates the stream with the new target, and
//! also observes the shared `stop` flag, so dropping the `Playback` ends the loop within 50 ms
//! without touching the shared struct.

pub(crate) use crate::media::playback::*;

use anyhow::{Result, anyhow};
use pipewire as pw;
use pw::core::CoreRc;
use pw::properties::{PropertiesBox, properties};
use pw::spa::utils::Direction;
use pw::stream::{Stream, StreamFlags, StreamListener, StreamRc, StreamState};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::Duration;

use super::pw as plumbing;

/// Bytes per interleaved stereo f32 sample frame.
const STRIDE: usize = 8;
/// Largest quantum rendered in one `process` call (frames); longer requests are clamped.
const MAX_FRAMES: usize = 8192;
/// How often the loop checks `stop` and the output generation.
const TICK: Duration = Duration::from_millis(50);

/// `media.role` for the screen-share stream: "Movie" (the only playback role left).
pub(crate) fn role_for(_t: &Tuning) -> &'static str {
    "Movie"
}

/// `node.latency` hint for a device buffer of `device_ms`.
pub(crate) fn latency_hint(device_ms: usize) -> String {
    format!(
        "{}/{}",
        device_ms.max(1) * plumbing::RATE as usize / 1000,
        plumbing::RATE
    )
}

/// Frames to render for a buffer that holds `capacity` frames when the graph asks for
/// `requested` (0 = unknown), never more than `max`.
pub(crate) fn frames_to_render(requested: usize, capacity: usize, max: usize) -> usize {
    let want = if requested == 0 {
        capacity
    } else {
        requested.min(capacity)
    };
    want.min(max)
}

struct PlayCtx {
    srcs: Mix,
    volume: Arc<AtomicU32>,
    target: usize,
    scratch: Vec<f32>,
}

/// One live stream. The listener must drop before the stream.
struct Out {
    _listener: StreamListener<PlayCtx>,
    stream: StreamRc,
}

fn current_target() -> Option<String> {
    crate::audio::OUT_DEVICE
        .lock()
        .ok()
        .map(|d| d.clone())
        .filter(|d| !d.is_empty())
}

fn open_out(core: &CoreRc, srcs: &Mix, volume: &Arc<AtomicU32>, tuning: Tuning) -> Result<Out> {
    let mut props: PropertiesBox = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => role_for(&tuning),
        *pw::keys::NODE_LATENCY => latency_hint(tuning.device_ms),
        *pw::keys::NODE_NAME => "instscreen-playback",
        *pw::keys::APP_NAME => "instScreen",
    };
    if let Some(t) = current_target() {
        props.insert(*pw::keys::TARGET_OBJECT, t);
    }
    let stream = StreamRc::new(core.clone(), "instscreen-playback", props)
        .map_err(|e| anyhow!("criar o stream de saída: {e}"))?;
    let ctx = PlayCtx {
        srcs: srcs.clone(),
        volume: volume.clone(),
        target: tuning.target_ms * PER_MS,
        scratch: vec![0.0; MAX_FRAMES * 2],
    };
    let listener = stream
        .add_local_listener_with_user_data(ctx)
        .state_changed(|_, _, _, new: StreamState| {
            if let StreamState::Error(e) = new {
                eprintln!("[playback] stream com erro: {e}");
            }
        })
        .process(render)
        .register()
        .map_err(|e| anyhow!("ouvir o stream de saída: {e}"))?;
    plumbing::connect_stream(
        &stream,
        Direction::Output,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        2,
    )?;
    Ok(Out {
        _listener: listener,
        stream,
    })
}

/// Fills one PipeWire buffer from the mixer. Loop thread; no allocation, no blocking.
fn render(stream: &Stream, ctx: &mut PlayCtx) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let requested = buffer.requested() as usize;
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let frames = {
        let Some(bytes) = data.data() else { return };
        let frames = frames_to_render(requested, bytes.len() / STRIDE, MAX_FRAMES);
        let out = &mut ctx.scratch[..frames * 2];
        let vol = f32::from_bits(ctx.volume.load(Relaxed));
        let active = match ctx.srcs.try_lock() {
            Ok(mut srcs) => mix_active(&mut srcs, out, ctx.target, vol),
            Err(_) => false,
        };
        let dst = &mut bytes[..frames * STRIDE];
        if active {
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(out.iter()) {
                *d = s.to_le_bytes();
            }
        } else {
            dst.fill(0);
        }
        frames
    };
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = STRIDE as i32;
    *chunk.size_mut() = (frames * STRIDE) as u32;
}

impl Playback {
    /// `volume`: 0..1 as f32 bits, read on every buffer fill.
    pub fn start(volume: Arc<AtomicU32>, tuning: Tuning) -> Result<Self> {
        let srcs: Mix = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (b, s) = (srcs.clone(), stop.clone());
        let (thread, _quit) =
            plumbing::spawn_raw("instscreen-playback", move |mainloop, core, runner| {
                let generation = Rc::new(Cell::new(crate::audio::OUT_GEN.load(Relaxed)));
                let out: Rc<RefCell<Option<Out>>> =
                    Rc::new(RefCell::new(Some(open_out(core, &b, &volume, tuning)?)));
                let (ml, core2, out2) = (mainloop.clone(), core.clone(), out.clone());
                let timer = mainloop.loop_().add_timer(move |_| {
                    if s.load(Relaxed) {
                        ml.quit();
                        return;
                    }
                    let now = crate::audio::OUT_GEN.load(Relaxed);
                    let broken = out2
                        .borrow()
                        .as_ref()
                        .is_none_or(|o| matches!(o.stream.state(), StreamState::Error(_)));
                    if now != generation.get() || broken {
                        generation.set(now);
                        // Drop the old stream first so its node is gone before the new one appears.
                        *out2.borrow_mut() = None;
                        match open_out(&core2, &b, &volume, tuning) {
                            Ok(o) => *out2.borrow_mut() = Some(o),
                            Err(e) => eprintln!("[playback] reabrir falhou: {e:#}"),
                        }
                    }
                });
                timer
                    .update_timer(Some(TICK), Some(TICK))
                    .into_result()
                    .map_err(|e| anyhow!("timer: {e}"))?;
                runner.run();
                drop(out);
                Ok(())
            })?;
        Ok(Self {
            srcs,
            tuning,
            stop,
            thread: Some(thread),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_and_latency() {
        assert_eq!(role_for(&STREAM), "Movie");
        assert_eq!(latency_hint(10), "480/48000");
        assert_eq!(latency_hint(0), "48/48000");
    }

    #[test]
    fn render_size_is_clamped() {
        assert_eq!(frames_to_render(480, 1024, 8192), 480);
        assert_eq!(frames_to_render(0, 1024, 8192), 1024);
        assert_eq!(frames_to_render(5000, 1024, 8192), 1024);
        assert_eq!(frames_to_render(0, 100_000, 8192), 8192);
        assert_eq!(frames_to_render(9000, 100_000, 8192), 8192);
    }

    #[test]
    fn playback_mix_applies_per_origin_gain_and_master_volume() {
        let pb = Playback {
            srcs: Arc::default(),
            tuning: STREAM,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        };
        pb.push_from(0, &[0.5; 16]);
        pb.push_from(1, &[0.5; 16]);
        pb.set_source_gain(0, 0.25);
        pb.set_source_gain(1, 0.0);
        let mut out = [0.0f32; 16];
        let mut srcs = pb.srcs.lock().unwrap();
        assert!(mix_active(&mut srcs, &mut out, 8, 0.8));
        assert!(
            out.iter().all(|&v| (v - 0.1).abs() < 1e-6),
            "per-origin gain times master volume scales the real mix: {out:?}"
        );
    }
}
