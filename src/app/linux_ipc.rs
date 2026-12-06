//! Linux integration glue: control socket (`instscreen ctl`), XDG portal shortcuts and the
//! non-blocking portal file chooser. Everything arrives on channels polled once per frame; the
//! worker threads call `request_repaint` so a hidden/idle window still wakes up.

use super::{App, Cmd, PickPurpose};
use crate::ctl::{self, CtlCommand, SharedStatus, StatusSnapshot};
use crate::portal::{Portal, PortalEvent};
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Control server bound before the window exists, so a second launch finds it immediately.
pub(super) struct EarlyCtl {
    rx: Receiver<CtlCommand>,
    server: Option<ctl::Server>,
    status: SharedStatus,
    ctx_slot: Arc<Mutex<Option<egui::Context>>>,
}

impl EarlyCtl {
    pub(super) fn bind() -> Self {
        let (tx, rx) = channel();
        let status = SharedStatus::default();
        let ctx_slot: Arc<Mutex<Option<egui::Context>>> = Arc::default();
        let slot = ctx_slot.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(c) = slot.lock().ok().and_then(|g| g.clone()) {
                c.request_repaint();
            }
        });
        let server = match ctl::Server::start(ctl::default_socket_path(), tx, wake, status.clone())
        {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("[ctl] socket de controle indisponível: {e}");
                None
            }
        };
        Self {
            rx,
            server,
            status,
            ctx_slot,
        }
    }
}

pub(super) struct LinuxIpc {
    ctl_rx: Receiver<CtlCommand>,
    _ctl: Option<ctl::Server>,
    status: SharedStatus,
    status_at: Instant,
    portal: Portal,
    portal_rx: Receiver<PortalEvent>,
    pick: Option<(PickPurpose, Receiver<Option<PathBuf>>)>,
    /// Triggers the compositor assigned to our portal shortcuts, `(id, description)`.
    pub(super) triggers: Vec<(String, String)>,
    /// Why the portal shortcuts are unavailable, when they are.
    pub(super) unavailable: Option<String>,
}

impl LinuxIpc {
    pub(super) fn new(ctx: &egui::Context, early: EarlyCtl) -> Self {
        if let Ok(mut g) = early.ctx_slot.lock() {
            *g = Some(ctx.clone());
        }
        let (tx, portal_rx) = channel();
        let c = ctx.clone();
        let portal = Portal::start(tx, move || c.request_repaint());
        Self {
            ctl_rx: early.rx,
            _ctl: early.server,
            status: early.status,
            status_at: Instant::now() - Duration::from_secs(1),
            portal,
            portal_rx,
            pick: None,
            triggers: vec![],
            unavailable: None,
        }
    }
}

fn cmd_for(c: CtlCommand) -> Option<Cmd> {
    Some(match c {
        CtlCommand::ToggleLive => Cmd::Toggle,
        CtlCommand::GameShare => Cmd::SmartShare,
        CtlCommand::Replay => Cmd::SaveReplay,
        CtlCommand::ToggleMute => Cmd::ToggleMute,
        CtlCommand::ToggleDeafen => Cmd::ToggleDeaf,
        CtlCommand::Show => Cmd::Show,
        CtlCommand::Quit => Cmd::Quit,
        CtlCommand::Watch(link) => Cmd::Watch(link),
        // PTT is applied by the sender thread; status is answered from the snapshot.
        CtlCommand::PttDown | CtlCommand::PttUp | CtlCommand::Status => return None,
    })
}

/// Index into `App::hotkey_status` for a portal shortcut id: [live, game, mute, deafen, replay].
fn hotkey_slot(id: &str) -> Option<usize> {
    Some(match id {
        "toggle-live" => 0,
        "game-share" => 1,
        "toggle-mute" => 2,
        "toggle-deafen" => 3,
        "replay" => 4,
        _ => return None,
    })
}

impl App {
    pub(super) fn attach_linux(&mut self, ctx: &egui::Context, early: EarlyCtl) {
        self.linux = Some(LinuxIpc::new(ctx, early));
    }

    /// Drains ctl/portal channels, finishes file picks and refreshes the `status` snapshot.
    pub(super) fn poll_linux(&mut self, ctx: &egui::Context) {
        let mut cmds: Vec<Cmd> = vec![];
        let mut picked: Option<(PickPurpose, Option<PathBuf>)> = None;
        if let Some(l) = &mut self.linux {
            while let Ok(c) = l.ctl_rx.try_recv() {
                cmds.extend(cmd_for(c));
            }
            while let Ok(ev) = l.portal_rx.try_recv() {
                match ev {
                    PortalEvent::ShortcutActivated(id) => {
                        if let Ok(c) = ctl::parse_command(&id) {
                            cmds.extend(cmd_for(c));
                        }
                    }
                    PortalEvent::ShortcutsBound(list) => {
                        let mut st = [false; 5];
                        for (id, _) in &list {
                            if let Some(i) = hotkey_slot(id) {
                                st[i] = true;
                            }
                        }
                        self.hotkey_status = st;
                        self.hotkey_ok = st[0];
                        l.unavailable = None;
                        l.triggers = list;
                    }
                    PortalEvent::ShortcutsUnavailable(why) => {
                        self.hotkey_status = [false; 5];
                        self.hotkey_ok = false;
                        l.unavailable = Some(why);
                    }
                }
            }
            if let Some((purpose, rx)) = &l.pick {
                match rx.try_recv() {
                    Ok(p) => picked = Some((*purpose, p)),
                    Err(TryRecvError::Disconnected) => picked = Some((*purpose, None)),
                    Err(TryRecvError::Empty) => {}
                }
            }
            if picked.is_some() {
                l.pick = None;
            }
            if l.status_at.elapsed() >= Duration::from_millis(500) {
                l.status_at = Instant::now();
                let snap = StatusSnapshot {
                    live: !self.sessions.is_empty(),
                    viewers: self.sessions.iter().map(|s| s.hub.peers().len()).sum(),
                    muted: self
                        .voice
                        .as_ref()
                        .is_some_and(|v| v.muted.load(std::sync::atomic::Ordering::Relaxed)),
                    deafened: self.deaf,
                };
                if let Ok(mut g) = l.status.lock() {
                    *g = snap;
                }
            }
        }
        if let Some(p) = picked {
            self.picked_file = Some(p);
        }
        for c in cmds {
            self.handle_cmd(ctx, c);
        }
    }

    /// Opens the portal file chooser (one at a time); the answer lands in `picked_file`.
    pub(super) fn request_pick(&mut self, purpose: PickPurpose) {
        let title = purpose.title();
        if let Some(l) = &mut self.linux
            && l.pick.is_none()
        {
            l.pick = Some((purpose, l.portal.pick_file(title)));
        }
    }

    /// Opens `link` from `instscreen ctl watch <link>` (or a second launch with a link).
    pub(super) fn open_link_from_ctl(&mut self, ctx: &egui::Context, link: String) {
        if super::is_server_link(&link) {
            self.tab = super::Tab::Voice;
            self.cfg.voice_code = link.clone();
            if !self.cfg.viewer_name.trim().is_empty() {
                self.join_voice(ctx, &link, None);
            }
        } else {
            self.tab = super::Tab::Watch;
            self.watch_link = link;
            if !self.cfg.viewer_name.trim().is_empty() {
                self.start_watch(ctx);
            }
        }
        self.set_window_visible(ctx, true);
    }
}
