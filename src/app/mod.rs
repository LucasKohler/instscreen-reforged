//! Desktop UI (egui) + tray icon + global hotkeys.
//!
//! Three top-level tabs in the top bar: "Transmitir" (ready / live), "Assistir" (native viewer),
//! and "Configurações" (name, audio output, stream, shortcuts & network). Closing the window
//! hides it to the tray (D10, D11).

#[cfg(target_os = "linux")]
mod linux_ipc;
mod settings;
mod share;
mod theme;
mod watch;
pub(crate) mod widgets;

use anyhow::Result;
use eframe::egui::{self, Color32, Margin, RichText, Sense, Stroke, vec2};
#[cfg(windows)]
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
#[cfg(windows)]
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::audio::{self, AudioMode};
use crate::capture::{self, Source};
use crate::config::{AppConfig, AudioChoice, SourceChoice};
use crate::gpu::Gpu;
use crate::pipeline::Preset;
use crate::relay::RelayConfig;
use crate::session::{Session, SessionConfig};
use crate::video::VideoView;
use crate::viewer::{Phase, Watch};

pub use theme::window_icon;
use theme::*;
use watch::WatchLayout;
use widgets::*;

pub const TITLE: &str = "instScreen";

enum Cmd {
    Toggle,
    SmartShare,
    Show,
    Quit,
    /// `instscreen ctl watch <link>` / a second launch with a link (Linux single instance).
    #[cfg(target_os = "linux")]
    Watch(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Share,
    Watch,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsTab {
    Profile,
    Audio,
    Stream,
    ShortcutsNet,
}

/// One sample per second of the live share, for the sparklines.
#[derive(Clone, Copy, Default)]
pub(super) struct Sample {
    pub sent_mbps: f32,
    pub fps: f32,
    pub p99: f32,
    pub target_mbps: f32,
}

/// Playback (render) endpoints: `(id, name)`.
pub(super) type DeviceLists = Vec<(String, String)>;

pub(super) struct Stream {
    pub link: String,
    pub watch: Watch,
    pub view: VideoView,
    /// Individual stream volume (0.0..=1.0), multiplied by `cfg.stream_volume`.
    pub volume: f32,
    /// Individual stream mute toggle.
    pub muted: bool,
}

pub struct App {
    /// Control socket + portal worker; attached right after construction.
    #[cfg(target_os = "linux")]
    linux: Option<linux_ipc::LinuxIpc>,
    /// A share waiting for the portal screen picker (Linux).
    #[cfg(target_os = "linux")]
    pending_share: Option<linux_ipc::PendingShare>,
    /// Always available (unlike `linux`, attached after `new` returns): wakes the UI when the
    /// portal screen picker answers.
    #[cfg(target_os = "linux")]
    repaint_ctx: egui::Context,
    pub(super) gpu: Option<Arc<Gpu>>,
    pub(super) cfg: AppConfig,
    /// Our live shares (several screens at once); `cur` is the one the Transmitir tab shows.
    pub(super) sessions: Vec<Session>,
    /// Exact capture source of each live session (parallel to `sessions`, for "Novo link").
    pub(super) session_sources: Vec<Source>,
    pub(super) cur: usize,
    /// Transmitir tab: the source picker over a live share, to add one more screen.
    pub(super) adding_share: bool,
    pub(super) error: Option<String>,
    pub(super) monitors: Vec<Source>,
    pub(super) thumbs: Vec<Option<egui::TextureHandle>>,
    pub(super) windows: Vec<Source>,
    pub(super) webcams: Vec<Source>,
    pub(super) apps: Vec<String>,
    pub(super) discord: bool,
    cmd_rx: Receiver<Cmd>,
    tray: Option<TrayIcon>,
    tray_live: bool,
    toggle_item: MenuItem,
    #[cfg(windows)]
    _hotkeys: Option<GlobalHotKeyManager>,
    pub(super) hotkey_ok: bool,
    /// Per-hotkey registration status: [L (live), G (game)].
    pub(super) hotkey_status: [bool; 2],
    quitting: bool,
    pub(super) measuring: Option<Receiver<Result<f32, String>>>,
    pub(super) copied: Option<(String, Instant)>,
    hidden: bool,
    /// Hidden in the tray and not streaming: a helper thread hands our RAM back to Windows (M5.4).
    idle_hidden: Arc<std::sync::atomic::AtomicBool>,
    pub(super) tab: Tab,
    pub(super) settings_tab: SettingsTab,
    pub(super) hist: VecDeque<Sample>,
    hist_at: Instant,
    // native viewer
    /// Every screen being watched; shown simultaneously in Grid mode, or `focus` big in Focus mode.
    pub(super) watches: Vec<Stream>,
    pub(super) focus: usize,
    pub(super) watch_layout: WatchLayout,
    /// GL textures of closed streams, reused by the next one (they can't be freed off the GL thread).
    pub(super) spare_views: Vec<VideoView>,
    /// Our own stream, on the live page.
    pub(super) self_view: VideoView,
    /// Modal dialog over the live player to add another screen by link.
    pub(super) adding: bool,
    pub(super) adding_focus: bool,
    pub(super) add_error: Option<String>,
    pub(super) watch_link: String,
    pub(super) fullscreen: bool,
    pub(super) pip: bool,
    pub(super) show_stats: bool,
    pub(super) last_move: Instant,
    /// On-screen notifications (text, when shown), newest last.
    pub(super) toasts: Vec<(String, Instant)>,
    /// Playback outputs, refreshed when entering Audio settings.
    pub(super) devices: Option<DeviceLists>,
    /// Editable drafts for Network settings in the Configurações tab.
    pub(super) net_brokers_draft: String,
    pub(super) net_stun_draft: String,
    pub(super) net_dirty: bool,
    /// A newer release found at startup (button in the top bar), and the install in progress.
    update: Arc<Mutex<Option<crate::update::Release>>>,
    updating: Option<Receiver<Result<(), String>>>,
    update_err: Option<String>,
}

/// Pure index/selection update when stopping share `i` out of `len` shares.
/// Returns `Some((new_cur, clear_hist))` when `i < len`, or `None` if OOB.
pub(crate) fn stop_share_transition(len: usize, cur: usize, i: usize) -> Option<(usize, bool)> {
    if i >= len {
        return None;
    }
    let new_len = len - 1;
    let clear_hist = i == cur || new_len == 0;
    let next_cur = if i < cur {
        cur.saturating_sub(1)
    } else {
        cur.min(new_len.saturating_sub(1))
    };
    Some((next_cur, clear_hist))
}

/// Weighted upload allocation across active shares (proportional to connected viewers).
pub(crate) fn split_upload_shares(total: u32, counts: &[u32]) -> Vec<u32> {
    let n = counts.len().max(1) as u32;
    if total == 0 || counts.len() <= 1 {
        return vec![total; counts.len()];
    }
    let active_total: u64 = counts.iter().map(|&c| c as u64).sum();
    counts
        .iter()
        .map(|&cnt| {
            if active_total == 0 || cnt == 0 {
                total / n
            } else {
                ((total as u64 * cnt as u64) / active_total) as u32
            }
        })
        .collect()
}

impl App {
    pub fn new(cc: &eframe::CreationContext, watch_link: Option<String>) -> Self {
        fonts(&cc.egui_ctx);
        style(&cc.egui_ctx);
        let (tx, cmd_rx) = channel::<Cmd>();
        let ctx = cc.egui_ctx.clone();

        // Tray + menu (D10).
        let toggle_item = MenuItem::new("Iniciar transmissão", true, None);
        let open_item = MenuItem::new("Abrir instScreen", true, None);
        let quit_item = MenuItem::new("Sair", true, None);
        let menu = Menu::new();
        let _ = menu.append_items(&[
            &open_item,
            &toggle_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ]);
        let tray = TrayIconBuilder::new()
            .with_tooltip("instScreen — parado")
            .with_icon(tray_icon(false))
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .ok();
        let ids = (
            open_item.id().clone(),
            toggle_item.id().clone(),
            quit_item.id().clone(),
        );
        let (t1, c1) = (tx.clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let cmd = if e.id == ids.0 {
                Cmd::Show
            } else if e.id == ids.1 {
                Cmd::Toggle
            } else if e.id == ids.2 {
                Cmd::Quit
            } else {
                return;
            };
            let _ = t1.send(cmd);
            c1.request_repaint();
        })));
        let (t2, c2) = (tx.clone(), ctx.clone());
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
            | TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            } = e
            {
                let _ = t2.send(Cmd::Show);
                c2.request_repaint();
            }
        }));

        // Global hotkeys (D10 + Smart Game Share).
        // Windows only for now: `global-hotkey` is X11-only on Linux (Wave 1: GlobalShortcuts portal).
        #[cfg(windows)]
        let (manager, hotkey_status) = {
            let (t3, c3) = (tx, ctx);
            let hk_live = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
            let hk_game = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyG);
            let manager = GlobalHotKeyManager::new().ok();
            let hotkey_status = manager
                .as_ref()
                .map(|m| [m.register(hk_live).is_ok(), m.register(hk_game).is_ok()])
                .unwrap_or([false; 2]);
            let ids_hk = (hk_live.id(), hk_game.id());
            GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                if e.state != HotKeyState::Pressed {
                    return;
                }
                let cmd = if e.id == ids_hk.0 {
                    Cmd::Toggle
                } else if e.id == ids_hk.1 {
                    Cmd::SmartShare
                } else {
                    return;
                };
                let _ = t3.send(cmd);
                c3.request_repaint();
            }));
            (manager, hotkey_status)
        };
        #[cfg(not(windows))]
        let hotkey_status = [false; 2];
        let hotkey_ok = hotkey_status[0];

        let cfg = AppConfig::load();
        let net_brokers_draft = cfg.brokers.join("\n");
        let net_stun_draft = cfg.stun_servers.join("\n");
        let mut app = Self {
            #[cfg(target_os = "linux")]
            linux: None,
            #[cfg(target_os = "linux")]
            pending_share: None,
            #[cfg(target_os = "linux")]
            repaint_ctx: cc.egui_ctx.clone(),
            gpu: None,
            cfg,
            sessions: vec![],
            session_sources: vec![],
            cur: 0,
            adding_share: false,
            error: None,
            monitors: vec![],
            thumbs: vec![],
            windows: vec![],
            webcams: vec![],
            apps: vec![],
            discord: false,
            cmd_rx,
            tray,
            tray_live: false,
            toggle_item,
            #[cfg(windows)]
            _hotkeys: manager,
            hotkey_ok,
            hotkey_status,
            quitting: false,
            measuring: None,
            copied: None,
            hidden: false,
            idle_hidden: Arc::default(),
            tab: if watch_link.is_some() {
                Tab::Watch
            } else {
                Tab::Share
            },
            settings_tab: SettingsTab::Profile,
            hist: VecDeque::with_capacity(60),
            hist_at: Instant::now(),
            watches: vec![],
            focus: 0,
            watch_layout: WatchLayout::Grid,
            spare_views: vec![],
            self_view: VideoView::default(),
            adding: false,
            adding_focus: false,
            add_error: None,
            watch_link: watch_link.clone().unwrap_or_default(),
            fullscreen: false,
            pip: false,
            show_stats: false,
            last_move: Instant::now(),
            toasts: vec![],
            devices: None,
            net_brokers_draft,
            net_stun_draft,
            net_dirty: false,
            update: Arc::default(),
            updating: None,
            update_err: None,
        };
        crate::audio::set_devices(&app.cfg.out_device);
        crate::stun::set_servers(app.cfg.stun_servers.clone());
        crate::update::cleanup();
        {
            let (slot, ctx) = (app.update.clone(), cc.egui_ctx.clone());
            std::thread::spawn(move || {
                loop {
                    if let Some(r) = crate::update::check() {
                        *slot.lock().unwrap() = Some(r);
                        ctx.request_repaint();
                    }
                    std::thread::sleep(Duration::from_secs(30 * 60));
                }
            });
        }
        let idle = app.idle_hidden.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if idle.load(std::sync::atomic::Ordering::Relaxed) {
                    trim_working_set();
                    std::thread::sleep(Duration::from_secs(28));
                }
            }
        });
        app.refresh_sources(&cc.egui_ctx);
        if std::env::var_os("INSTSCREEN_AUTOSTART").is_some() {
            app.start();
        }
        if watch_link.is_some() && !app.cfg.viewer_name.trim().is_empty() {
            app.start_watch(&cc.egui_ctx);
        }
        app
    }

    pub(super) fn open_settings(&mut self, sub: SettingsTab) {
        self.tab = Tab::Settings;
        self.settings_tab = sub;
        if sub == SettingsTab::Audio && self.devices.is_none() {
            self.refresh_audio_devices();
        }
        if sub == SettingsTab::ShortcutsNet && !self.net_dirty {
            self.net_brokers_draft = self.cfg.brokers.join("\n");
            self.net_stun_draft = self.cfg.stun_servers.join("\n");
        }
    }

    pub(super) fn refresh_audio_devices(&mut self) {
        self.devices = Some(crate::audio::endpoints(true));
    }

    pub(super) fn refresh_sources(&mut self, ctx: &egui::Context) {
        self.monitors = capture::monitors();
        self.thumbs = self
            .monitors
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let Source::Monitor { name, w, h, .. } = m else {
                    return None;
                };
                let (px, tw, th) = capture::monitor_thumbnail(name, *w, *h, 360)?;
                Some(ctx.load_texture(
                    format!("mon{i}"),
                    egui::ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], &px),
                    egui::TextureOptions::LINEAR,
                ))
            })
            .collect();
        self.windows = capture::windows_list()
            .into_iter()
            .filter(|w| w.label() != TITLE)
            .collect();
        self.webcams = crate::webcam::list();
        #[cfg(windows)]
        {
            let mut apps: Vec<String> = audio::processes()
                .into_iter()
                .map(|(_, _, n)| n)
                .filter(|n| is_app_process(n))
                .collect();
            apps.sort_by_key(|a| a.to_lowercase());
            apps.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            self.apps = apps;
        }
        // Linux: apps that currently play audio (PipeWire streams), already sorted and distinct.
        #[cfg(target_os = "linux")]
        {
            self.apps = audio::audio_apps();
        }
        self.discord = audio::discord_pid().is_some();
    }

    pub(super) fn resolve_source(&self) -> Result<Source, String> {
        match &self.cfg.source {
            SourceChoice::Monitor(i) => self
                .monitors
                .get(*i)
                .or(self.monitors.first())
                .cloned()
                .ok_or("Nenhum monitor encontrado.".into()),
            #[cfg(target_os = "linux")]
            SourceChoice::Window(_) => Ok(capture::portal_window_source()),
            #[cfg(windows)]
            SourceChoice::Window(title) => capture::windows_list()
                .into_iter()
                .find(|w| matches!(w, Source::Window { title: t, .. } if t == title))
                .ok_or(format!("A janela \"{title}\" não está aberta.")),
            SourceChoice::Webcam(name) => self
                .webcams
                .iter()
                .find(|c| c.label() == *name)
                .or(self.webcams.first())
                .cloned()
                .ok_or("Nenhuma webcam encontrada.".into()),
        }
    }

    pub(super) fn resolve_audio(&self) -> Result<AudioMode, String> {
        Ok(match &self.cfg.audio {
            AudioChoice::Auto => AudioMode::default_auto(),
            AudioChoice::System => AudioMode::System,
            AudioChoice::Off => AudioMode::Off,
            AudioChoice::App(exe) => AudioMode::Apps(vec![app_audio(exe)?]),
            AudioChoice::Apps(exes) if exes.is_empty() => {
                return Err("Escolha pelo menos um app para o áudio.".into());
            }
            AudioChoice::Apps(exes) => AudioMode::Apps(
                exes.iter()
                    .map(|e| app_audio(e))
                    .collect::<Result<_, _>>()?,
            ),
        })
    }

    /// The quality to stream at: a preset, or its resolution with our own bitrate.
    pub(super) fn preset(&self) -> Preset {
        let p = Preset::ALL[self.cfg.preset].1;
        match self.cfg.custom_kbps {
            0 => p,
            k => Preset {
                kbps: k.clamp(500, 50_000),
                ..p
            },
        }
    }

    /// Starts one more share (the others keep going).
    pub(super) fn start(&mut self) {
        let source = match self.resolve_source() {
            Ok(s) => s,
            Err(e) => return self.error = Some(e),
        };
        self.start_with_source(source);
    }

    /// Windows: starts right away. Linux: asks the portal first (without blocking the UI) and
    /// finishes in `poll_pending_share` once the user picked a screen.
    pub(super) fn start_with_source(&mut self, source: Source) {
        #[cfg(target_os = "linux")]
        if self.begin_portal_share(&source) {
            return;
        }
        self.start_source_now(source);
    }

    pub(super) fn start_source_now(&mut self, source: Source) {
        self.error = None;
        if self.gpu.is_none() {
            match Gpu::new() {
                Ok(g) => self.gpu = Some(Arc::new(g)),
                Err(e) => {
                    return self.error = Some(format!("Sem GPU compatível com D3D11: {e:#}"));
                }
            }
        }
        let gpu = self.gpu.clone().unwrap();
        let audio = match self.resolve_audio() {
            Ok(a) => a,
            Err(e) => return self.error = Some(e),
        };
        // Always exclude our own app: viewers must not hear our own playback echoed back.
        let audio = match audio {
            AudioMode::System | AudioMode::SystemExcept { .. } => AudioMode::SystemExcept {
                pid: std::process::id(),
                name: "instScreen".into(),
            },
            a => a,
        };
        let cfg = SessionConfig {
            source: source.clone(),
            preset: self.preset(),
            audio,
            upload_kbps: (self.cfg.upload_mbps * 1000.0) as u32 / (self.sessions.len() as u32 + 1),
            max_peers: self.cfg.max_viewers,
            http_port: self.cfg.http_port,
            relay: Some(RelayConfig {
                brokers: self.cfg.brokers.clone(),
                viewer_url: self.cfg.viewer_url.clone(),
            }),
            stats_csv: std::env::var("INSTSCREEN_STATS_CSV").ok(),
            cursor: self.cfg.cursor,
        };
        self.cfg.save();
        match Session::start(gpu, cfg) {
            Ok(s) => {
                eprintln!(
                    "[live] internet: {:?} lan: {:?}",
                    s.internet_link.as_deref().map(redact),
                    s.lan_links.iter().map(|l| redact(l)).collect::<Vec<_>>()
                );
                s.hub.set_private(self.cfg.private_stream);
                self.hist.clear();
                self.sessions.push(s);
                self.session_sources.push(source);
                self.show_share(self.sessions.len() - 1);
                self.split_upload();
                self.adding_share = false;
                self.tab = Tab::Share;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    /// Restarts the currently focused share with a fresh room token using its original capture source.
    pub(super) fn restart_current(&mut self) {
        if let Some(src) = self.session_sources.get(self.cur).cloned()
            && self.cur < self.sessions.len()
        {
            self.stop_share(self.cur);
            self.start_with_source(src);
        }
    }

    /// 1-click Smart Game Share: grabs the active foreground window (+ process audio) and copies link.
    pub(super) fn start_smart_game(&mut self, ctx: &egui::Context) {
        let Some((src, exe)) = capture::foreground_window() else {
            self.start();
            #[cfg(target_os = "linux")]
            if self
                .defer_post(linux_ipc::PostStart::CopyLink {
                    toast: Some("Transmissão iniciada e link copiado!".into()),
                })
                .is_none()
            {
                return;
            }
            if let Some(link) = self
                .sessions
                .get(self.cur)
                .and_then(|s| s.internet_link.clone())
            {
                ctx.copy_text(link.clone());
                self.copied = Some((link, Instant::now()));
                self.toasts.push((
                    "Transmissão iniciada e link copiado!".into(),
                    Instant::now(),
                ));
            }
            return;
        };
        let label = src.label();
        let prev_audio = self.cfg.audio.clone();
        if let Some(exe_name) = exe {
            self.cfg.audio = AudioChoice::Apps(vec![exe_name]);
        }
        self.start_with_source(src);
        self.cfg.audio = prev_audio;
        #[cfg(target_os = "linux")]
        if self
            .defer_post(linux_ipc::PostStart::CopyLink {
                toast: Some(format!("Transmitindo \"{label}\" · link copiado!")),
            })
            .is_none()
        {
            return;
        }
        if let Some(link) = self
            .sessions
            .get(self.cur)
            .and_then(|s| s.internet_link.clone())
        {
            ctx.copy_text(link.clone());
            self.copied = Some((link, Instant::now()));
            self.toasts.push((
                format!("Transmitindo \"{label}\" · link copiado!"),
                Instant::now(),
            ));
        }
    }

    pub(super) fn set_pip(&mut self, ctx: &egui::Context, on: bool) {
        if self.pip == on {
            return;
        }
        self.pip = on;
        if on {
            if self.fullscreen {
                self.fullscreen = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::AlwaysOnTop,
            ));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(540.0, 320.0)));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::Normal,
            ));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(1040.0, 680.0)));
        }
    }

    /// The shown share stops; the others keep going.
    pub(super) fn stop(&mut self) {
        if self.cur < self.sessions.len() {
            self.stop_share(self.cur);
        }
    }

    pub(super) fn stop_share(&mut self, i: usize) {
        let Some((next, clear_hist)) = stop_share_transition(self.sessions.len(), self.cur, i)
        else {
            return;
        };
        self.sessions.remove(i);
        if i < self.session_sources.len() {
            self.session_sources.remove(i);
        }
        self.self_view.clear();
        // Keep the current share's sparkline unless we stopped it (or nothing is left).
        if clear_hist {
            self.hist.clear();
        }
        self.show_share(next);
        self.split_upload();
    }

    pub(super) fn stop_all(&mut self) {
        self.sessions.clear();
        self.session_sources.clear();
        self.cur = 0;
        self.hist.clear();
        self.self_view.clear();
        self.adding_share = false;
    }

    /// Shows share `i` on the Transmitir tab (only that one decodes a preview).
    pub(super) fn show_share(&mut self, i: usize) {
        if i != self.cur {
            self.hist.clear();
            self.self_view.clear();
            for s in &self.sessions {
                s.set_preview(false);
            }
        }
        self.cur = i;
    }

    /// Several shares split the measured upload weighted by active connected viewers.
    pub(super) fn split_upload(&self) {
        let total = (self.cfg.upload_mbps * 1000.0) as u32;
        let counts: Vec<u32> = self
            .sessions
            .iter()
            .map(|s| s.hub.peers().iter().filter(|p| p.connected).count() as u32)
            .collect();
        for (s, share) in self
            .sessions
            .iter()
            .zip(split_upload_shares(total, &counts))
        {
            *s.hub.upload_kbps.lock().unwrap() = share;
        }
    }

    pub(super) fn set_window_visible(&mut self, ctx: &egui::Context, v: bool) {
        self.hidden = !v;
        if !v {
            self.stop_all_watches(ctx);
            for s in &self.sessions {
                s.set_preview(false);
            }
            self.self_view.clear();
        }
        self.idle_hidden.store(
            !v && self.sessions.is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(v));
        if v {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn sync_tray(&mut self) {
        let live = !self.sessions.is_empty();
        if live != self.tray_live {
            self.tray_live = live;
            if let Some(t) = &self.tray {
                let _ = t.set_icon(Some(tray_icon(live)));
                let _ = t.set_tooltip(Some(if live {
                    "instScreen — AO VIVO"
                } else {
                    "instScreen — parado"
                }));
            }
            self.toggle_item.set_text(if live {
                "Parar transmissão"
            } else {
                "Iniciar transmissão"
            });
        }
    }

    pub(super) fn copy(&mut self, ui: &egui::Ui, text: &str) {
        ui.ctx().copy_text(text.to_string());
        self.copied = Some((text.to_string(), Instant::now()));
    }

    pub(super) fn was_copied(&self, text: &str) -> bool {
        self.copied
            .as_ref()
            .is_some_and(|(t, at)| t == text && at.elapsed() < Duration::from_secs(2))
    }

    /// Notification banners stacked at the top right, each for a few seconds.
    fn toasts(&mut self, ctx: &egui::Context) {
        const SHOW: Duration = Duration::from_secs(4);
        self.toasts.retain(|t| t.1.elapsed() < SHOW);
        let skip = self.toasts.len().saturating_sub(4);
        self.toasts.drain(..skip);
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_TOP, [-16.0, 66.0])
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                for (text, _) in &self.toasts {
                    let r = egui::Frame::new()
                        .fill(s2())
                        .stroke(Stroke::new(1.0, line()))
                        .corner_radius(4)
                        .inner_margin(Margin {
                            left: 15,
                            right: 12,
                            top: 9,
                            bottom: 9,
                        })
                        .shadow(egui::Shadow {
                            offset: [0, 10],
                            blur: 30,
                            spread: 0,
                            color: Color32::from_black_alpha(120),
                        })
                        .show(ui, |ui| {
                            ui.set_max_width(300.0);
                            ui.label(RichText::new(text).color(tx()));
                        })
                        .response
                        .rect;
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(r.min, vec2(3.0, r.height())),
                        egui::CornerRadius {
                            nw: 4,
                            sw: 4,
                            ne: 0,
                            se: 0,
                        },
                        acc(),
                    );
                    ui.add_space(6.0);
                }
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    /// "Atualizar para vX": one click downloads, checks and restarts on the new version.
    fn update_button(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.updating {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    self.stop_all();
                    self.stop_all_watches(ui.ctx());
                    std::process::exit(0);
                }
                Ok(Err(e)) => {
                    self.update_err = Some(e);
                    self.updating = None;
                }
                Err(_) => {
                    ui.label(muted("Baixando a nova versão…", 12.5));
                    ui.spinner();
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                    return;
                }
            }
        }
        let Some(r) = self.update.lock().unwrap().clone() else {
            return;
        };
        let mut tip = "Baixa do GitHub, confere a integridade e reabre o app. A transmissão fecha."
            .to_string();
        if let Some(e) = &self.update_err {
            tip = format!("A última tentativa falhou: {e}\n\n{tip}");
        }
        let (text, c) = if self.update_err.is_some() {
            (format!("{I_WARN}  Tentar atualizar de novo"), warn())
        } else {
            (format!("\u{E896}  Atualizar para v{}", r.version), acc())
        };
        if ui
            .add(egui::Button::new(rich(&text, 13.0, c)).frame(false))
            .on_hover_text(tip)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            let (tx, rx) = channel();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::update::install(&r).map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
            });
            self.update_err = None;
            self.updating = Some(rx);
        }
    }

    /// Logo, the four tabs, and on the right the update button and the tally light.
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            logo(ui);
            ui.add_space(12.0);
            ui.spacing_mut().item_spacing.x = 0.0;
            let live = (!self.sessions.is_empty()).then_some(live());
            if tab(ui, self.tab == Tab::Share, "Transmitir", live).clicked() {
                self.tab = Tab::Share;
            }
            let watching = (!self.watches.is_empty()).then_some(ok());
            if tab(ui, self.tab == Tab::Watch, "Assistir", watching).clicked() {
                self.tab = Tab::Watch;
            }
            if tab(ui, self.tab == Tab::Settings, "Configurações", None).clicked() {
                let cur = self.settings_tab;
                self.open_settings(cur);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                let roomy = ui.available_width() > 480.0;
                self.tally(ui, roomy);
                if roomy {
                    ui.label(
                        RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .size(11.5)
                            .color(dim()),
                    );
                }
                self.update_button(ui);
            });
        });
    }

    /// The status light: PRONTO, ASSISTINDO, or red AO VIVO with the time and the audience.
    fn tally(&self, ui: &mut egui::Ui, roomy: bool) {
        let first = self.sessions.iter().min_by_key(|s| s.started);
        let (fill, line, dot, head, tail) = match first {
            Some(s) => {
                let n: usize = self
                    .sessions
                    .iter()
                    .map(|s| s.hub.peers().iter().filter(|p| p.connected).count())
                    .sum();
                let screens = match self.sessions.len() {
                    1 => String::new(),
                    k => format!("{k} telas · "),
                };
                (
                    live(),
                    live(),
                    Color32::WHITE,
                    format!("AO VIVO  {}", hms(s.started.elapsed())),
                    match n {
                        0 => format!("{screens}ninguém assistindo ainda"),
                        1 => format!("{screens}1 assistindo"),
                        n => format!("{screens}{n} assistindo"),
                    },
                )
            }
            None if !self.watches.is_empty() => (
                input(),
                line(),
                ok(),
                "ASSISTINDO".to_string(),
                self.focused()
                    .and_then(|s| self.stream_name(&s.link))
                    .unwrap_or_default(),
            ),
            None => (
                input(),
                line(),
                dim(),
                "PRONTO".to_string(),
                if self.hotkey_ok {
                    "Ctrl + Shift + L inicia e para".to_string()
                } else if cfg!(target_os = "linux") {
                    "Atalhos: veja Configurações".to_string()
                } else {
                    "Atalho em uso por outro app".to_string()
                },
            ),
        };
        let live = !self.sessions.is_empty();
        egui::Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, line))
            .corner_radius(4)
            .inner_margin(Margin::symmetric(12, 7))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 9.0;
                    if roomy && !tail.is_empty() {
                        ui.label(RichText::new(tail).size(12.5).color(if live {
                            Color32::from_rgb(0xFF, 0xE1, 0xDE)
                        } else {
                            mut_()
                        }));
                    }
                    ui.label(dt(head, 12.5).color(if live { Color32::WHITE } else { tx() }));
                    let (r, _) = ui.allocate_exact_size(vec2(9.0, 9.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4.5, dot);
                });
            });
    }
}

impl App {
    fn handle_cmd(&mut self, ctx: &egui::Context, cmd: Cmd) {
        match cmd {
            Cmd::Toggle => {
                if !self.sessions.is_empty() {
                    self.stop_all();
                } else {
                    self.start();
                    #[cfg(target_os = "linux")]
                    if self
                        .defer_post(linux_ipc::PostStart::CopyLink { toast: None })
                        .is_none()
                    {
                        return;
                    }
                    if let Some(link) = self
                        .sessions
                        .get(self.cur)
                        .and_then(|s| s.internet_link.clone())
                    {
                        ctx.copy_text(link.clone());
                        self.copied = Some((link, Instant::now()));
                    }
                    if self.error.is_some() {
                        self.set_window_visible(ctx, true);
                    }
                }
            }
            Cmd::SmartShare => {
                self.start_smart_game(ctx);
                if self.error.is_some() {
                    self.set_window_visible(ctx, true);
                }
            }
            Cmd::Show => self.set_window_visible(ctx, true),
            Cmd::Quit => {
                self.quitting = true;
                self.stop_all();
                self.watches.clear();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            #[cfg(target_os = "linux")]
            Cmd::Watch(link) => self.open_link_from_ctl(ctx, link),
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.handle_cmd(ctx, cmd);
        }
        #[cfg(target_os = "linux")]
        self.poll_linux(ctx);
        if let Some(i) = self.sessions.iter().position(|s| s.is_stopped()) {
            self.error = self.sessions[i]
                .end_reason
                .lock()
                .unwrap()
                .clone()
                .or(Some("A transmissão parou.".into()));
            self.stop_share(i);
        }
        if let Some(s) = self.sessions.get(self.cur)
            && self.hist_at.elapsed() >= Duration::from_secs(1)
        {
            self.hist_at = Instant::now();
            let snap = s.last.lock().unwrap().clone();
            let sent: u32 = s.hub.peers().iter().map(|p| p.sent_kbps).sum();
            self.hist.push_back(Sample {
                sent_mbps: sent as f32 / 1000.0,
                fps: snap.fps_encoded as f32,
                p99: snap.encode_p99,
                target_mbps: snap.target_kbps as f32 / 1000.0,
            });
            if self.hist.len() > 60 {
                self.hist.pop_front();
            }
            if self.sessions.len() > 1 {
                self.split_upload();
            }
        }
        if self.tab != Tab::Share {
            for s in &self.sessions {
                if s.preview_on() {
                    s.set_preview(false);
                }
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_window_visible(ctx, false);
        }
        if let Some(rx) = &self.measuring
            && let Ok(r) = rx.try_recv()
        {
            match r {
                Ok(mbps) => {
                    self.cfg.upload_mbps = (mbps * 10.0).round() / 10.0;
                    self.cfg.save();
                }
                Err(e) => self.error = Some(format!("Não deu para medir o upload: {e}")),
            }
            self.measuring = None;
        }
        let any_live_watch = self.watches.iter().any(|s| s.watch.phase() == Phase::Live);
        if self.fullscreen && !any_live_watch {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.sync_tray();
        self.idle_hidden.store(
            self.hidden && self.sessions.is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
        if !self.sessions.is_empty() || self.measuring.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let any_live = self.watches.iter().any(|s| s.watch.phase() == Phase::Live);
        if !(any_live && self.fullscreen) {
            egui::Panel::top("top")
                .resizable(false)
                .exact_size(54.0)
                .frame(
                    egui::Frame::new()
                        .fill(s1())
                        .inner_margin(Margin {
                            left: 18,
                            right: 14,
                            top: 0,
                            bottom: 0,
                        })
                        .stroke(Stroke::new(1.0, line())),
                )
                .show(ui, |ui| self.top_bar(ui));
        }
        // In Assistir: keep the player open whenever 2+ screens are open (even if one is
        // connecting/ended) or 1 screen is live. In Servidor: full screen shows only the player.
        let in_player = self.tab == Tab::Watch && (self.watches.len() >= 2 || any_live);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(if in_player { Color32::BLACK } else { bg() })
                    .inner_margin(Margin::ZERO),
            )
            .show(ui, |ui| {
                if in_player {
                    return self.player(ui);
                }
                if let Some(e) = self.error.clone() {
                    egui::Panel::top("error")
                        .resizable(false)
                        .frame(egui::Frame::new().inner_margin(Margin {
                            left: 16,
                            right: 16,
                            top: 12,
                            bottom: 4,
                        }))
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .fill(Color32::from_rgb(0x2E, 0x26, 0x18))
                                .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x52, 0x26)))
                                .corner_radius(4)
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(icon(I_WARN, 15.0, warn()));
                                        let room = (ui.available_width() - 80.0).max(40.0);
                                        ui.allocate_ui(vec2(room, 20.0), |ui| {
                                            ui.add(
                                                egui::Label::new(RichText::new(e).color(warn()))
                                                    .wrap(),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ghost(ui, "Fechar", 28.0).clicked() {
                                                    self.error = None;
                                                }
                                            },
                                        );
                                    });
                                });
                        });
                }
                match self.tab {
                    Tab::Share if !self.sessions.is_empty() && !self.adding_share => self.live(ui),
                    Tab::Share => self.ready(ui),
                    Tab::Watch => self.watch_page(ui),
                    Tab::Settings => self.settings_page(ui),
                }
            });
        self.add_watch_window(ui.ctx());
        self.toasts(ui.ctx());
    }
}

pub fn run(watch_link: Option<String>) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_app_id("instscreen")
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([780.0, 560.0])
            .with_icon(window_icon())
            .with_active(
                std::env::var_os("INSTSCREEN_AUTOSTART").is_none()
                    && std::env::var_os("INSTSCREEN_NOFOCUS").is_none(),
            ),
        ..Default::default()
    };
    // Bind the control socket before the window exists so a second launch finds this instance.
    #[cfg(target_os = "linux")]
    let early_ctl = linux_ipc::EarlyCtl::bind();
    eframe::run_native(
        TITLE,
        options,
        Box::new(move |cc| {
            #[allow(unused_mut)]
            let mut app = App::new(cc, watch_link);
            #[cfg(target_os = "linux")]
            app.attach_linux(&cc.egui_ctx, early_ctl);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[allow(dead_code)]
fn _assert_send(_: Sender<Cmd>) {}

#[cfg(test)]
mod tests {
    use super::widgets::{redact, signal_level};

    #[test]
    fn logs_never_carry_the_token() {
        let l = redact("https://x.github.io/instscreen/#s=abc&t=SEGREDO123&n=2");
        assert_eq!(l, "https://x.github.io/instscreen/#s=abc&t=…");
        assert_eq!(
            redact("http://192.168.0.2:8787/"),
            "http://192.168.0.2:8787/"
        );
    }

    #[test]
    fn signal_levels() {
        assert_eq!(signal_level(false, Some(10), None), 0);
        assert_eq!(signal_level(true, Some(300), None), 1);
        assert_eq!(signal_level(true, Some(10), Some(8.0)), 1);
        assert_eq!(signal_level(true, Some(150), Some(0.0)), 2);
        assert_eq!(signal_level(true, Some(20), Some(0.2)), 3);
    }
}
