//! Desktop UI (egui) + tray icon + global hotkeys.
//!
//! Four top-level tabs in the top bar: "Transmitir" (ready / live), "Assistir" (native viewer),
//! "Servidor" (text, voice, social, stage), and "Configurações" (profile, audio/voice, stream,
//! shortcuts & network). Closing the window hides it to the tray (D10, D11).

pub(crate) mod chat;
mod companion;
#[cfg(target_os = "linux")]
mod linux_ipc;
mod modals;
#[cfg(target_os = "linux")]
mod omarchy;
mod server;
mod settings;
mod share;
mod social;
mod theme;
mod watch;
pub(crate) mod widgets;

use crate::sounds::Sound;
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
use crate::community::Community;
use crate::config::{AppConfig, AudioChoice, SourceChoice};
use crate::gpu::Gpu;
use crate::pipeline::Preset;
use crate::relay::RelayConfig;
use crate::session::{Session, SessionConfig};
use crate::video::VideoView;
use crate::viewer::{Phase, Watch};
use crate::voice::{self, Voice};
use crate::voice_host::VoiceHost;

pub use theme::window_icon;
use theme::*;
use watch::WatchLayout;
use widgets::*;

pub const TITLE: &str = "instScreen";

enum Cmd {
    Toggle,
    SmartShare,
    ToggleMute,
    ToggleDeaf,
    SaveReplay,
    Show,
    Quit,
    /// `instscreen ctl watch <link>` / a second launch with a link (Linux single instance).
    #[cfg(target_os = "linux")]
    Watch(String),
    Companion(crate::companion::Request),
}

/// Why a file is being picked; decides the dialog title and who consumes the answer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PickPurpose {
    ChatAttach,
    Avatar,
}

impl PickPurpose {
    #[cfg(target_os = "linux")]
    fn title(self) -> &'static str {
        match self {
            Self::ChatAttach => "Enviar arquivo (até 25 MB)",
            Self::Avatar => "Escolher foto de perfil",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Share,
    Watch,
    Voice,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingsTab {
    Profile,
    Audio,
    Stream,
    ShortcutsNet,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ServerSettingsTab {
    General,
    Channels,
    Moderation,
    Discord,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ServerSideTab {
    Channels,
    Social,
}

/// One sample per second of the live share, for the sparklines.
#[derive(Clone, Copy, Default)]
pub(super) struct Sample {
    pub sent_mbps: f32,
    pub fps: f32,
    pub p99: f32,
    pub target_mbps: f32,
}

pub(super) type DeviceLists = (Vec<(String, String)>, Vec<(String, String)>);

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
    #[cfg(target_os = "linux")]
    omarchy: omarchy::Follower,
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
    /// Finished portal file pick waiting for its consumer (Linux).
    #[cfg(target_os = "linux")]
    picked_file: Option<(PickPurpose, Option<std::path::PathBuf>)>,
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
    /// Per-hotkey registration status: [L (live), G (game), M (mute), D (deafen), R (replay)].
    pub(super) hotkey_status: [bool; 5],
    quitting: bool,
    pub(super) measuring: Option<Receiver<Result<f32, String>>>,
    pub(super) copied: Option<(String, Instant)>,
    hidden: bool,
    /// Hidden in the tray and not streaming: a helper thread hands our RAM back to Windows (M5.4).
    idle_hidden: Arc<std::sync::atomic::AtomicBool>,
    pub(super) tab: Tab,
    pub(super) settings_tab: SettingsTab,
    pub(super) server_settings_tab: ServerSettingsTab,
    pub(super) server_side_tab: ServerSideTab,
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
    /// Modal dialog over the live player/stage to add another screen by link.
    pub(super) adding: bool,
    pub(super) adding_focus: bool,
    pub(super) add_error: Option<String>,
    pub(super) watch_link: String,
    pub(super) fullscreen: bool,
    pub(super) pip: bool,
    pub(super) show_stats: bool,
    pub(super) last_move: Instant,
    /// Background Instant Replay save notification.
    replay_msg: Arc<Mutex<Option<String>>>,
    // voice rooms
    pub(super) voice: Option<Voice>,
    voice_host: Option<VoiceHost>,
    /// The server we host (None when we only joined one).
    pub(super) community: Option<Arc<Mutex<Community>>>,
    pub(super) server_code: String,
    pub(super) sel_ch: u32,
    /// Chat message heights by seq (DMs: top bit set): (width, height, line rev), to skip laying out off-screen messages.
    pub(super) chat_heights: std::collections::HashMap<u64, (f32, f32, u64)>,
    /// This frame's attachment transfers (pictures, avatars).
    pub(super) tr: std::collections::HashMap<String, crate::files::Progress>,
    /// The message whose reaction picker is open, and the one whose delete waits for a 2nd click.
    pub(super) react_pick: Option<u64>,
    pub(super) confirm_del: Option<u64>,
    /// The edit box takes the keyboard once, when editing starts.
    pub(super) edit_focus: bool,
    /// Per-channel / per-DM unsent drafts (keyed by `"ch:<id>"` or `"dm:<uid>"`).
    pub(super) drafts: std::collections::HashMap<String, String>,
    /// Unread message counts per text channel and per DM peer.
    pub(super) unread_ch: std::collections::HashMap<u32, usize>,
    pub(super) unread_dm: std::collections::HashMap<String, usize>,
    pub(super) show_settings: bool,
    pub(super) edit_name: String,
    pub(super) new_channel: String,
    pub(super) new_channel_voice: bool,
    pub(super) confirm_delete: Option<u32>,
    pub(super) dc_token: String,
    pub(super) dc_guild: String,
    pub(super) import_rx: Option<Receiver<Result<String, String>>>,
    pub(super) import_status: Arc<Mutex<String>>,
    sound_watch: crate::sounds::Watcher,
    /// On-screen notifications (text, when shown), newest last.
    pub(super) toasts: Vec<(String, Instant)>,
    /// Deafened: the room is silent for us and our mic is off.
    pub(super) deaf: bool,
    muted_before_deaf: bool,
    /// "Transmitir na chamada" picker open.
    pub(super) go_live: bool,
    /// Microphones and outputs, refreshed when entering Audio settings.
    pub(super) devices: Option<DeviceLists>,
    /// Image attachment previews, by file id.
    pub(super) thumb_tex: std::collections::HashMap<String, egui::TextureHandle>,
    /// The chat video playing (file id, player once downloaded, its latest picture).
    pub(super) playing: Option<(
        String,
        Option<crate::clip::Clip>,
        Option<egui::TextureHandle>,
    )>,
    /// Chat video volume (0..1), kept from one clip to the next.
    pub(super) video_volume: f32,
    /// A friend's screen shown in the middle of the server (instead of the chat).
    pub(super) stage: bool,
    /// The stage shows our own share `i` (its preview) instead of a friend's screen.
    pub(super) stage_mine: Option<usize>,
    /// The person whose DMs are open in the middle (None: a text channel), or the friends page.
    pub(super) dm: Option<String>,
    pub(super) friends: bool,
    pub(super) friends_tab: usize,
    pub(super) friend_code: String,
    /// A message being edited: (seq, is a DM, text).
    pub(super) editing: Option<(u64, bool, String)>,
    /// Someone's profile card dialog.
    pub(super) card: Option<String>,
    /// Editable drafts for Network settings in the Configurações tab.
    pub(super) net_brokers_draft: String,
    pub(super) net_stun_draft: String,
    pub(super) net_dirty: bool,
    /// A newer release found at startup (button in the top bar), and the install in progress.
    update: Arc<Mutex<Option<crate::update::Release>>>,
    updating: Option<Receiver<Result<(), String>>>,
    update_err: Option<String>,
    /// Tracks chat Ctrl+V / Shift+Insert paste events across frames.
    pub(super) paste: PasteTracker,
    /// Local loopback bridge (`127.0.0.1:17879`) for browser pages to use the native GPU encoder.
    _companion: Option<crate::companion::CompanionServer>,
    /// Pending browser pairing consent dialog: (origin, reply channel).
    pub(super) companion_pair:
        Option<(String, std::sync::mpsc::SyncSender<Result<String, String>>)>,
}

/// Tracks Ctrl+V / Shift+Insert paste state across frames so we catch both `Event::PasteImage`
/// (emitted by `egui-winit` on key-down) and `CF_HDROP` / fallback clipboard formats (where
/// `egui-winit` swallows key-down without emitting any paste event and only key-up arrives).
#[derive(Default)]
pub(crate) struct PasteTracker {
    pub v_down: bool,
    pub ins_down: bool,
    pub cmd_handled_at: Option<Instant>,
    pub last_img_at: Option<Instant>,
    pub ctrl_at: Option<Instant>,
    pub shift_at: Option<Instant>,
}

impl PasteTracker {
    /// Processes one frame of egui input events and returns `(pasted_images, should_fallback_paste)`.
    pub(crate) fn process_events(
        &mut self,
        now: Instant,
        modifiers: egui::Modifiers,
        events: &[egui::Event],
    ) -> (Vec<Arc<egui::ColorImage>>, bool) {
        let mut pasted_images = Vec::new();
        let mut fallback_paste = false;
        if modifiers.command {
            self.ctrl_at = Some(now);
        }
        if modifiers.shift {
            self.shift_at = Some(now);
        }
        for ev in events {
            match ev {
                egui::Event::PasteImage(img) => {
                    if self.last_img_at.is_none_or(|t| {
                        now.saturating_duration_since(t) >= Duration::from_millis(350)
                    }) {
                        pasted_images.push(img.clone());
                        self.last_img_at = Some(now);
                    }
                    self.cmd_handled_at = Some(now);
                }
                egui::Event::Paste(_) => {
                    self.cmd_handled_at = Some(now);
                }
                egui::Event::WindowFocused(false) => {
                    self.v_down = false;
                    self.ins_down = false;
                    self.last_img_at = None;
                }
                _ => {}
            }
        }
        for ev in events {
            if let egui::Event::Key {
                key,
                pressed,
                modifiers,
                ..
            } = ev
            {
                match key {
                    egui::Key::V => {
                        if *pressed {
                            self.v_down = true;
                            if modifiers.command {
                                fallback_paste = true;
                                self.cmd_handled_at = Some(now);
                            }
                        } else {
                            self.last_img_at = None;
                            let was_normal = std::mem::take(&mut self.v_down);
                            let was_handled = self.cmd_handled_at.take().is_some_and(|t| {
                                now.saturating_duration_since(t) < Duration::from_millis(1500)
                            });
                            let recent_ctrl = modifiers.command
                                || self.ctrl_at.is_some_and(|t| {
                                    now.saturating_duration_since(t) < Duration::from_millis(600)
                                });
                            if !was_normal && !was_handled && recent_ctrl {
                                fallback_paste = true;
                            }
                        }
                    }
                    egui::Key::Insert => {
                        if *pressed {
                            self.ins_down = true;
                            if modifiers.shift {
                                fallback_paste = true;
                                self.cmd_handled_at = Some(now);
                            }
                        } else {
                            self.last_img_at = None;
                            let was_normal = std::mem::take(&mut self.ins_down);
                            let was_handled = self.cmd_handled_at.take().is_some_and(|t| {
                                now.saturating_duration_since(t) < Duration::from_millis(1500)
                            });
                            let recent_shift = modifiers.shift
                                || self.shift_at.is_some_and(|t| {
                                    now.saturating_duration_since(t) < Duration::from_millis(600)
                                });
                            if !was_normal && !was_handled && recent_shift {
                                fallback_paste = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        (pasted_images, fallback_paste)
    }
}

/// Pure mute toggle transition: unmuting while deafened automatically undeafens.
pub(crate) fn mute_toggle_step(muted: bool, deaf: bool) -> (bool, bool) {
    let next_muted = !muted;
    let next_deaf = if !next_muted && deaf { false } else { deaf };
    (next_muted, next_deaf)
}

/// Pure deafen toggle transition: deafening saves prior `muted` and forces mute; undeafening restores it.
pub(crate) fn deaf_toggle_step(
    muted: bool,
    deaf: bool,
    muted_before_deaf: bool,
) -> (bool, bool, bool) {
    let next_deaf = !deaf;
    if next_deaf {
        (true, true, muted)
    } else {
        (muted_before_deaf, false, muted_before_deaf)
    }
}

/// Pure index/selection update when stopping share `i` out of `len` shares.
/// Returns `Some((new_cur, new_stage_mine, clear_hist))` when `i < len`, or `None` if OOB.
pub(crate) fn stop_share_transition(
    len: usize,
    cur: usize,
    stage_mine: Option<usize>,
    i: usize,
) -> Option<(usize, Option<usize>, bool)> {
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
    let next_stage_mine = match stage_mine {
        Some(m) if m == i => None,
        Some(m) if m > i => Some(m - 1),
        other => other,
    };
    Some((next_cur, next_stage_mine, clear_hist))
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

pub(crate) fn is_server_link(url: &str) -> bool {
    url.to_ascii_lowercase().contains("servidor.html#")
}

impl App {
    pub fn new(cc: &eframe::CreationContext, watch_link: Option<String>) -> Self {
        fonts(&cc.egui_ctx);
        #[cfg(target_os = "linux")]
        let omarchy = {
            let mut f = omarchy::Follower::new();
            f.preload(AppConfig::load().follow_omarchy_theme);
            f
        };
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

        // Global hotkeys (D10 + Squad Room voice + Smart Game Share + Instant Replay).
        // Windows only for now: `global-hotkey` is X11-only on Linux (Wave 1: GlobalShortcuts portal).
        let (t4, c4) = (tx.clone(), ctx.clone());
        #[cfg(windows)]
        let (manager, hotkey_status) = {
            let (t3, c3) = (tx, ctx);
            let hk_live = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
            let hk_game = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyG);
            let hk_mute = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyM);
            let hk_deaf = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyD);
            let hk_clip = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyR);
            let manager = GlobalHotKeyManager::new().ok();
            let hotkey_status = manager
                .as_ref()
                .map(|m| {
                    [
                        m.register(hk_live).is_ok(),
                        m.register(hk_game).is_ok(),
                        m.register(hk_mute).is_ok(),
                        m.register(hk_deaf).is_ok(),
                        m.register(hk_clip).is_ok(),
                    ]
                })
                .unwrap_or([false; 5]);
            let ids_hk = (
                hk_live.id(),
                hk_game.id(),
                hk_mute.id(),
                hk_deaf.id(),
                hk_clip.id(),
            );
            GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                if e.state != HotKeyState::Pressed {
                    return;
                }
                let cmd = if e.id == ids_hk.0 {
                    Cmd::Toggle
                } else if e.id == ids_hk.1 {
                    Cmd::SmartShare
                } else if e.id == ids_hk.2 {
                    Cmd::ToggleMute
                } else if e.id == ids_hk.3 {
                    Cmd::ToggleDeaf
                } else if e.id == ids_hk.4 {
                    Cmd::SaveReplay
                } else {
                    return;
                };
                let _ = t3.send(cmd);
                c3.request_repaint();
            }));
            (manager, hotkey_status)
        };
        #[cfg(not(windows))]
        let hotkey_status = [false; 5];
        let hotkey_ok = hotkey_status[0];

        let is_server_link = watch_link.as_deref().is_some_and(is_server_link);
        let mut cfg = AppConfig::load();
        if is_server_link && let Some(l) = &watch_link {
            cfg.voice_code = l.clone();
        }
        let net_brokers_draft = cfg.brokers.join("\n");
        let net_stun_draft = cfg.stun_servers.join("\n");
        let companion = crate::companion::CompanionServer::start(&cfg.viewer_url, move |req| {
            let _ = t4.send(Cmd::Companion(req));
            c4.request_repaint();
        })
        .map_err(|e| eprintln!("[companion] {e:#}"))
        .ok();
        let mut app = Self {
            #[cfg(target_os = "linux")]
            omarchy,
            #[cfg(target_os = "linux")]
            linux: None,
            #[cfg(target_os = "linux")]
            pending_share: None,
            #[cfg(target_os = "linux")]
            repaint_ctx: cc.egui_ctx.clone(),
            #[cfg(target_os = "linux")]
            picked_file: None,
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
            tab: if is_server_link {
                Tab::Voice
            } else if watch_link.is_some() {
                Tab::Watch
            } else {
                Tab::Share
            },
            settings_tab: SettingsTab::Profile,
            server_settings_tab: ServerSettingsTab::General,
            server_side_tab: ServerSideTab::Channels,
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
            watch_link: if is_server_link {
                String::new()
            } else {
                watch_link.clone().unwrap_or_default()
            },
            fullscreen: false,
            pip: false,
            show_stats: false,
            last_move: Instant::now(),
            replay_msg: Arc::default(),
            voice: None,
            voice_host: None,
            community: None,
            server_code: String::new(),
            sel_ch: 1,
            chat_heights: Default::default(),
            tr: Default::default(),
            react_pick: None,
            confirm_del: None,
            edit_focus: false,
            drafts: Default::default(),
            unread_ch: Default::default(),
            unread_dm: Default::default(),
            show_settings: false,
            edit_name: String::new(),
            new_channel: String::new(),
            new_channel_voice: false,
            confirm_delete: None,
            dc_token: String::new(),
            dc_guild: String::new(),
            import_rx: None,
            import_status: Arc::default(),
            sound_watch: Default::default(),
            toasts: vec![],
            deaf: false,
            muted_before_deaf: false,
            go_live: false,
            devices: None,
            thumb_tex: Default::default(),
            playing: None,
            video_volume: 1.0,
            stage: false,
            stage_mine: None,
            dm: None,
            friends: false,
            friends_tab: 0,
            friend_code: String::new(),
            editing: None,
            card: None,
            net_brokers_draft,
            net_stun_draft,
            net_dirty: false,
            update: Arc::default(),
            updating: None,
            update_err: None,
            paste: PasteTracker::default(),
            _companion: companion,
            companion_pair: None,
        };
        crate::audio::set_devices(&app.cfg.mic_device, &app.cfg.out_device);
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
        if std::env::var_os("INSTSCREEN_AUTOSERVER").is_some() {
            app.host_voice(&cc.egui_ctx);
            app.tab = Tab::Voice;
            match std::env::var("INSTSCREEN_AUTOSERVER").as_deref() {
                Ok("settings") => app.show_settings = true,
                Ok("profile") => app.open_settings(SettingsTab::Profile),
                Ok("friends") => {
                    app.server_side_tab = ServerSideTab::Social;
                    app.friends = true;
                }
                Ok("golive") => app.go_live = true,
                Ok("share") => app.tab = Tab::Share,
                Ok("chat") => {
                    if let Some(v) = &app.voice {
                        v.post(&voice::Dest::Ch(1), "Olá! Mensagem de teste.");
                        v.post(
                            &voice::Dest::Ch(1),
                            "Uma segunda, com link: https://example.com",
                        );
                    }
                }
                _ => {}
            }
        }
        if let Some(link) = watch_link
            && !app.cfg.viewer_name.trim().is_empty()
        {
            if is_server_link {
                app.join_voice(&cc.egui_ctx, &link, None);
            } else {
                app.start_watch(&cc.egui_ctx);
            }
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
        self.devices = Some((
            crate::audio::endpoints(false),
            crate::audio::endpoints(true),
        ));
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
        // Sharing from a voice call: exclude our own app so friends don't hear echo.
        let audio = match audio {
            AudioMode::System | AudioMode::SystemExcept { .. } if self.voice.is_some() => {
                AudioMode::SystemExcept {
                    pid: std::process::id(),
                    name: "instScreen".into(),
                }
            }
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
            replay_secs: self.cfg.replay_secs,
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

    /// Saves the last N seconds of the active stream to an `.mp4` file (zero extra encode cost).
    pub(super) fn save_replay(&mut self, ctx: &egui::Context) {
        let Some(rb) = self.sessions.get(self.cur).and_then(|s| s.replay.clone()) else {
            self.toasts.push((
                "Ative o Replay (30s ou 60s) em Captura e Replay para salvar clipes.".into(),
                Instant::now(),
            ));
            return;
        };
        let slot = self.replay_msg.clone();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("instscreen-replay-save".into())
            .spawn(move || {
                let path = crate::replay::clip_output_path();
                let msg = match rb.save_mp4(&path) {
                    Ok((p, secs)) => format!(
                        "Clipe de {:.0}s salvo em {}",
                        secs,
                        p.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| p.display().to_string())
                    ),
                    Err(e) => format!("Não deu para salvar o clipe: {e}"),
                };
                *slot.lock().unwrap() = Some(msg);
                ctx.request_repaint();
            })
            .ok();
    }

    pub(super) fn toggle_mute(&mut self) {
        let Some(v) = &self.voice else { return };
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let mic_off = v.muted.load(relaxed);
        let was_deaf = self.deaf;
        let (next_muted, next_deaf) = mute_toggle_step(mic_off, was_deaf);
        v.muted.store(next_muted, relaxed);
        self.deaf = next_deaf;
        if was_deaf && !next_deaf {
            v.set_volume(self.cfg.volume);
        }
        self.sound(if mic_off { Sound::Unmute } else { Sound::Mute });
    }

    pub(super) fn toggle_deaf(&mut self) {
        let Some(v) = &self.voice else { return };
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let mic_off = v.muted.load(relaxed);
        let was_deaf = self.deaf;
        let (next_muted, next_deaf, next_saved) =
            deaf_toggle_step(mic_off, was_deaf, self.muted_before_deaf);
        self.deaf = next_deaf;
        self.muted_before_deaf = next_saved;
        v.set_volume(if next_deaf { 0.0 } else { self.cfg.volume });
        v.muted.store(next_muted, relaxed);
        self.sound(if was_deaf {
            Sound::Undeafen
        } else {
            Sound::Deafen
        });
    }

    pub(super) fn bookmark_server(&mut self, name: &str, code: &str) {
        let code = code.trim();
        let name = name.trim();
        if code.is_empty() || name.is_empty() {
            return;
        }
        if let Some(entry) = self.cfg.saved_servers.iter_mut().find(|(_, c)| c == code) {
            if entry.0 != name {
                entry.0 = name.to_string();
                self.cfg.save();
            }
            return;
        }
        self.cfg
            .saved_servers
            .insert(0, (name.to_string(), code.to_string()));
        self.cfg.saved_servers.truncate(16);
        self.cfg.save();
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
        let Some((next, next_stage_mine, clear_hist)) =
            stop_share_transition(self.sessions.len(), self.cur, self.stage_mine, i)
        else {
            return;
        };
        let stopped_staged = self.stage_mine == Some(i);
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
        self.stage_mine = next_stage_mine;
        if stopped_staged {
            self.stage = !self.watches.is_empty();
        }
    }

    pub(super) fn stop_all(&mut self) {
        self.sessions.clear();
        self.session_sources.clear();
        self.cur = 0;
        self.hist.clear();
        self.self_view.clear();
        self.stage_mine = None;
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
            self.playing = None;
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

    pub(super) fn voice_name(&self) -> String {
        match self.cfg.viewer_name.trim() {
            "" => "Amigo".to_string(),
            n => n.to_string(),
        }
    }

    pub(super) fn host_voice(&mut self, ctx: &egui::Context) {
        self.leave_voice();
        let com = Arc::new(Mutex::new(Community::load()));
        com.lock().unwrap().owner = crate::community::uid(&self.cfg.auth);
        self.edit_name = com.lock().unwrap().name.clone();
        match VoiceHost::start_with_url(
            crate::voice_host::DEFAULT_PORT,
            self.cfg.brokers.clone(),
            self.cfg.viewer_url.clone(),
            com.clone(),
        ) {
            Ok(h) => {
                let (code, local) = (h.code(), h.local_addr());
                self.voice_host = Some(h);
                self.community = Some(com);
                self.join_voice(ctx, &code, Some(local));
            }
            Err(e) => self.error = Some(format!("Não deu para abrir o servidor: {e:#}")),
        }
    }

    /// Rotates the hosted server's invite token, invalidating old invite links immediately.
    pub(super) fn rotate_server_invite(&mut self, ctx: &egui::Context) {
        let Some(com) = self.community.clone() else {
            return;
        };
        com.lock().unwrap().rotate_token();
        self.voice = None;
        self.voice_host = None;
        self.chat_heights.clear();
        self.thumb_tex.clear();
        self.playing = None;
        self.sound_watch = Default::default();
        match VoiceHost::start_with_url(
            crate::voice_host::DEFAULT_PORT,
            self.cfg.brokers.clone(),
            self.cfg.viewer_url.clone(),
            com.clone(),
        ) {
            Ok(h) => {
                let (code, local) = (h.code(), h.local_addr());
                self.voice_host = Some(h);
                self.community = Some(com);
                self.join_voice(ctx, &code, Some(local));
                self.toasts.push((
                    "Novo convite gerado (o anterior foi invalidado).".into(),
                    Instant::now(),
                ));
            }
            Err(e) => self.error = Some(format!("Não deu para reabrir o servidor: {e:#}")),
        }
    }

    pub(super) fn join_voice(
        &mut self,
        ctx: &egui::Context,
        code: &str,
        local: Option<std::net::SocketAddr>,
    ) {
        self.cfg.save();
        let c = ctx.clone();
        match Voice::join(
            code,
            &self.voice_name(),
            &self.cfg.auth,
            self.cfg.brokers.clone(),
            local,
            voice::Mic::Device,
            self.cfg.volume,
            Arc::new(move || c.request_repaint()),
            None,
        ) {
            Ok(v) => {
                v.set_profile(voice::Profile {
                    name: self.voice_name(),
                    bio: self.cfg.bio.clone(),
                    av: None,
                    st: self.cfg.status.clone(),
                });
                if std::path::Path::new(&self.cfg.avatar).is_file() {
                    v.set_avatar(self.cfg.avatar.clone().into());
                }
                v.set_audio_processing(
                    self.cfg.vad_threshold,
                    self.cfg.ptt_mode,
                    self.cfg.ptt_vk,
                    self.cfg.mic_gain,
                );
                self.voice = Some(v);
                self.server_code = code.to_string();
                self.error = None;
            }
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                self.voice_host = None;
                self.community = None;
            }
        }
    }

    pub(super) fn leave_voice(&mut self) {
        self.voice = None;
        self.chat_heights.clear();
        self.thumb_tex.clear();
        self.playing = None;
        self.unread_ch.clear();
        self.unread_dm.clear();
        self.drafts.clear();
        self.voice_host = None;
        self.community = None;
        self.show_settings = false;
        self.sound_watch = Default::default();
        self.deaf = false;
        self.muted_before_deaf = false;
        self.stage = false;
        self.stage_mine = None;
        self.dm = None;
        self.friends = false;
        self.editing = None;
        self.card = None;
    }

    pub(super) fn sound(&self, s: crate::sounds::Sound) {
        if self.cfg.sounds {
            crate::sounds::play(s);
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
                    self.leave_voice();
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
        let mut tip =
            "Baixa do GitHub, confere a integridade e reabre o app. A transmissão e o servidor fecham."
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
            let unread_any = !self.unread_ch.is_empty() || !self.unread_dm.is_empty();
            let srv_dot = if unread_any && self.tab != Tab::Voice {
                Some(acc())
            } else {
                self.voice.is_some().then_some(ok())
            };
            if tab(ui, self.tab == Tab::Voice, "Servidor", srv_dot).clicked() {
                self.tab = Tab::Voice;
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
            Cmd::ToggleMute => self.toggle_mute(),
            Cmd::ToggleDeaf => self.toggle_deaf(),
            Cmd::SaveReplay => self.save_replay(ctx),
            Cmd::Show => self.set_window_visible(ctx, true),
            Cmd::Quit => {
                self.quitting = true;
                if let Some((_, tx)) = self.companion_pair.take() {
                    let _ = tx.send(Err("O app foi fechado.".into()));
                }
                self.stop_all();
                self.watches.clear();
                self.leave_voice();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            #[cfg(target_os = "linux")]
            Cmd::Watch(link) => self.open_link_from_ctl(ctx, link),
            Cmd::Companion(req) => self.handle_companion(ctx, req),
        }
    }

    /// File picker without freezing the UI: Windows opens its modal dialog right away, Linux asks
    /// the portal thread and returns the answer on a later frame. Call every frame; `trigger` is
    /// true on the frame the user asked for a file.
    pub(super) fn pick_file_nb(
        &mut self,
        purpose: PickPurpose,
        trigger: bool,
    ) -> Option<std::path::PathBuf> {
        #[cfg(windows)]
        {
            let _ = purpose;
            trigger.then(pick_file).flatten()
        }
        #[cfg(target_os = "linux")]
        {
            if trigger {
                self.request_pick(purpose);
            }
            match self.picked_file.take() {
                Some((p, path)) if p == purpose => path,
                other => {
                    self.picked_file = other;
                    None
                }
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(target_os = "linux")]
        self.omarchy.sync(ctx, self.cfg.follow_omarchy_theme);
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.handle_cmd(ctx, cmd);
        }
        #[cfg(target_os = "linux")]
        self.poll_linux(ctx);
        if let Some(msg) = self.replay_msg.lock().unwrap().take() {
            self.toasts.push((msg, Instant::now()));
        }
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
        if self.tab != Tab::Share && self.stage_mine.is_none() {
            for s in &self.sessions {
                if s.preview_on() {
                    s.set_preview(false);
                }
            }
        }
        if self.tab != Tab::Voice && self.playing.is_some() {
            self.playing = None;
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
        if let Some(v) = &self.voice {
            let st = v.state();
            if let voice::Phase::Ended(e) = st.phase {
                self.error = Some(e);
                self.leave_voice();
            } else {
                let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
                let dnd = self.cfg.status == "dnd";
                for e in self.sound_watch.events(&st) {
                    let here = match &e.dm {
                        Some(u) => self.dm.as_ref() == Some(u),
                        None => self.dm.is_none() && e.ch == Some(self.sel_ch),
                    };
                    let reading =
                        focused && self.tab == Tab::Voice && here && !self.friends && !self.stage;
                    if !reading {
                        if let Some(u) = &e.dm {
                            *self.unread_dm.entry(u.clone()).or_insert(0) += 1;
                        } else if let Some(ch) = e.ch {
                            *self.unread_ch.entry(ch).or_insert(0) += 1;
                        }
                    }
                    if dnd {
                        continue;
                    }
                    self.sound(e.sound);
                    if !reading {
                        self.toasts.push((e.text, Instant::now()));
                    }
                    if !focused {
                        ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                            egui::UserAttentionType::Informational,
                        ));
                    }
                }
                if focused && self.tab == Tab::Voice && !self.friends && !self.stage {
                    if let Some(u) = &self.dm {
                        self.unread_dm.remove(u);
                    } else {
                        self.unread_ch.remove(&self.sel_ch);
                    }
                }
                for why in v.take_refused() {
                    self.toasts.push((why, Instant::now()));
                }
                if self.sessions.is_empty() {
                    v.set_stream(Vec::new());
                } else {
                    v.set_stream(
                        self.sessions
                            .iter()
                            .filter_map(|s| {
                                let n = s.hub.connected_count() as u32;
                                Some((s.internet_link.clone()?, n))
                            })
                            .collect(),
                    );
                }
                v.set_previews(self.cfg.link_previews);
                // Per-person volume; muted for us or blocked: silent (zero-alloc when unchanged).
                v.sync_gains(&self.cfg.gains, &self.cfg.muted_for_me, &st.rel.bl);
                // Only poll for speaking-ring decay or call timer when the window is visible.
                if !self.hidden {
                    let anyone_speaking = st.me_speaking || st.members.iter().any(|m| m.speaking());
                    if anyone_speaking {
                        ctx.request_repaint_after(Duration::from_millis(120));
                    } else if st.voice_since.is_some() {
                        ctx.request_repaint_after(Duration::from_secs(1));
                    }
                }
            }
        }
        if let Some(rx) = &self.import_rx
            && let Ok(r) = rx.try_recv()
        {
            *self.import_status.lock().unwrap() = match r {
                Ok(s) => s,
                Err(e) => format!("Não deu para importar: {e}"),
            };
            self.import_rx = None;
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
        let in_player = (self.tab == Tab::Watch && (self.watches.len() >= 2 || any_live))
            || (self.tab == Tab::Voice && self.stage && self.fullscreen && any_live);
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
                    Tab::Voice => self.voice_page(ui),
                    Tab::Settings => self.settings_page(ui),
                }
            });
        self.add_watch_window(ui.ctx());
        self.companion_pair_dialog(ui.ctx());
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
    use super::widgets::{redact, signal_level, split_links};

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
    fn links_in_messages() {
        assert_eq!(split_links("oi"), vec![(false, "oi")]);
        assert_eq!(
            split_links("olha https://a.com/x?y=1, legal"),
            vec![
                (false, "olha "),
                (true, "https://a.com/x?y=1"),
                (false, ", legal")
            ]
        );
        assert_eq!(
            split_links("(http://b.io)"),
            vec![(false, "("), (true, "http://b.io"), (false, ")")]
        );
        assert_eq!(
            split_links("https:// nada"),
            vec![(false, "https://"), (false, " nada")]
        );
        assert_eq!(
            split_links("file:///C:/x ms-settings:privacy"),
            vec![(false, "file:///C:/x ms-settings:privacy")]
        );
        assert_eq!(
            split_links("a\nhttps://c.d"),
            vec![(false, "a\n"), (true, "https://c.d")]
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
