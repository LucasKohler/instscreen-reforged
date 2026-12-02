//! A live share: video pipeline + (optional) audio + WebRTC hub + signaling + stats loop.

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::Source;
use crate::encoder::Encoder;
use crate::gpu::Gpu;
use crate::pipeline::{Preset, VideoPipeline};
use crate::rtc::Hub;
use crate::stats::{Sampler, Snapshot};

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub source: Source,
    pub preset: Preset,
    pub audio: crate::audio::AudioMode,
    pub upload_kbps: u32,
    pub max_peers: usize,
    pub http_port: u16,
    pub relay: Option<crate::signal::RelayConfig>,
    pub stats_csv: Option<String>,
}

pub struct Room {
    pub id: String,
    pub token: String,
}

pub fn random_id(n: usize) -> String {
    const A: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    (0..n)
        .map(|_| A[rand::random_range(0..A.len())] as char)
        .collect()
}

type PreviewTx = Arc<Mutex<Option<SyncSender<Arc<[u8]>>>>>;

pub struct Session {
    pub hub: Arc<Hub>,
    pub lan_links: Vec<String>,
    pub internet_link: Option<String>,
    pub started: Instant,
    pub encoder_name: String,
    pub out_size: (u32, u32),
    pub last: Arc<Mutex<Snapshot>>,
    pub stopped: Arc<AtomicBool>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    /// Why the session ended by itself (window closed...), if it did.
    pub end_reason: Arc<Mutex<Option<String>>>,
    control: Option<JoinHandle<()>>,
    http: Option<crate::signal::HttpServer>,
    relay: Option<crate::signal::Relay>,
    audio: Option<crate::audio::AudioCapture>,
    pipeline: Arc<Mutex<Option<VideoPipeline>>>,
    /// Our own stream decoded back, as friends see it (only while `preview_on`; lazy-started).
    pub preview: Arc<Mutex<Option<crate::decoder::Nv12>>>,
    preview_on: Arc<AtomicBool>,
    /// The preview decoder needs a keyframe (just turned on, or it lost a frame).
    preview_kf: Arc<AtomicBool>,
    preview_tx: PreviewTx,
}

impl Session {
    pub fn start(gpu: Arc<Gpu>, cfg: SessionConfig) -> Result<Self> {
        let encoder: Arc<OnceLock<Arc<Encoder>>> = Arc::new(OnceLock::new());
        let e2 = encoder.clone();
        let hub = Hub::new(
            cfg.preset.kbps,
            cfg.upload_kbps,
            cfg.max_peers,
            Arc::new(move || {
                if let Some(e) = e2.get() {
                    e.force_keyframe();
                }
            }),
        );
        let h2 = hub.clone();
        let preview = Arc::new(Mutex::new(None));
        let (preview_on, preview_kf) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let preview_tx: PreviewTx = Arc::new(Mutex::new(None));
        let (on, kf, ptx_slot) = (preview_on.clone(), preview_kf.clone(), preview_tx.clone());
        let pipeline = VideoPipeline::start(gpu, &cfg.source, cfg.preset, move |f| {
            h2.send_video(&f.data, f.capture_time);
            if on.load(Relaxed)
                && let Ok(mut guard) = ptx_slot.lock()
                && let Some(ptx) = guard.as_ref()
            {
                match ptx.try_send(f.data.as_slice().into()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => kf.store(true, Relaxed),
                    Err(TrySendError::Disconnected(_)) => {
                        *guard = None;
                        on.store(false, Relaxed);
                    }
                }
            }
        })
        .context("falha ao iniciar captura/encoder")?;
        let _ = encoder.set(pipeline.encoder.clone());
        let encoder_name = pipeline.encoder.name.clone();
        let out_size = (pipeline.out_w, pipeline.out_h);

        let audio = match crate::audio::AudioCapture::start(cfg.audio.clone(), hub.clone()) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("[audio] desativado: {e:#}");
                None
            }
        };

        let room = Room {
            id: random_id(10),
            token: random_id(22),
        };
        let http =
            crate::signal::HttpServer::start(cfg.http_port, hub.clone(), room.token.clone())?;
        let lan_links = http.lan_links(&room.token);
        let (relay, internet_link) = match &cfg.relay {
            Some(rc) => match crate::signal::Relay::start(rc.clone(), &room, {
                let (hub, token) = (hub.clone(), room.token.clone());
                Arc::new(move |body: &str| crate::signal::handle_offer(&hub, &token, body))
            }) {
                Ok(r) => (Some(r), Some(rc.link(&room))),
                Err(e) => {
                    eprintln!("[relay] indisponível: {e:#}");
                    (None, None)
                }
            },
            None => (None, None),
        };

        let pipeline = Arc::new(Mutex::new(Some(pipeline)));
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let end_reason = Arc::new(Mutex::new(None));
        let last = Arc::new(Mutex::new(Snapshot::default()));
        let closed_msg = if matches!(cfg.source, Source::Webcam { .. }) {
            "A câmera foi desconectada."
        } else {
            "A janela transmitida foi fechada."
        };
        let initial_kbps = cfg.preset.kbps;
        let control = {
            let (hub, pipeline, stopped, stop_signal, end_reason, last, preview_kf) = (
                hub.clone(),
                pipeline.clone(),
                stopped.clone(),
                stop_signal.clone(),
                end_reason.clone(),
                last.clone(),
                preview_kf.clone(),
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
                    let mut current = initial_kbps;
                    while !stopped.load(Relaxed) {
                        let (lock, cv) = &*stop_signal;
                        let g = lock.lock().unwrap();
                        if !*g {
                            let _ = cv.wait_timeout(g, Duration::from_secs(1));
                        }
                        if stopped.load(Relaxed) {
                            break;
                        }
                        let guard = pipeline.lock().unwrap();
                        let Some(p) = guard.as_ref() else { break };
                        if preview_kf.swap(false, Relaxed) {
                            p.encoder.force_keyframe();
                        }
                        let target = hub.target_kbps();
                        // Only touch the encoder on >10% changes: rate-control resets cost quality.
                        if (target as i64 - current as i64).unsigned_abs() * 10 > current as u64 {
                            p.encoder.set_bitrate(target.saturating_mul(1000));
                            current = target;
                        }
                        let snap = sampler.sample(&p.stats, p.dropped(), hub.len(), current);
                        *last.lock().unwrap() = snap;
                        if p.source_closed() {
                            *end_reason.lock().unwrap() = Some(closed_msg.into());
                            stopped.store(true, Relaxed);
                        }
                    }
                })?
        };

        Ok(Self {
            hub,
            lan_links,
            internet_link,
            started: Instant::now(),
            encoder_name,
            out_size,
            last,
            stopped,
            stop_signal,
            end_reason,
            control: Some(control),
            http: Some(http),
            relay,
            audio,
            pipeline,
            preview,
            preview_on,
            preview_kf,
            preview_tx,
        })
    }

    pub fn preview_on(&self) -> bool {
        self.preview_on.load(Relaxed)
    }

    /// Watch our own stream (decodes it locally; lazy-started on demand to spare GPU/RAM).
    pub fn set_preview(&self, on: bool) {
        if on {
            let mut slot = self.preview_tx.lock().unwrap();
            if slot.is_none() {
                let (ptx, prx) = std::sync::mpsc::sync_channel::<Arc<[u8]>>(4);
                let (frame, kf) = (self.preview.clone(), self.preview_kf.clone());
                if std::thread::Builder::new()
                    .name("instscreen-preview".into())
                    .spawn(move || {
                        crate::viewer::decode_loop(
                            prx,
                            frame,
                            Default::default(),
                            Arc::new(|| {}),
                            kf,
                        )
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
        self.relay.as_ref().map(|r| {
            let c = r.connected.lock().unwrap();
            (c.iter().filter(|x| **x).count(), c.len())
        })
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Relaxed)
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
        self.relay.take();
        self.http.take();
        self.hub.close_all();
        self.audio.take();
        if let Some(c) = self.control.take() {
            let _ = c.join();
        }
        self.pipeline.lock().unwrap().take();
    }
}
