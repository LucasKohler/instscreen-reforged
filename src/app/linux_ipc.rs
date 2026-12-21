//! Linux integration glue: control socket (`instscreen ctl`) and XDG portal shortcuts.
//! Everything arrives on channels polled once per frame; the worker threads call
//! `request_repaint` so a hidden/idle window still wakes up.

use super::{App, Cmd, RoomIntent};
use crate::capture::{self, Source};
use crate::config::AudioChoice;
use crate::ctl::{self, CtlCommand, SharedStatus, StatusSnapshot};
use crate::portal::{Portal, PortalEvent, PortalStream, ScreencastError};
use eframe::egui;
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
    _portal: Portal,
    portal_rx: Receiver<PortalEvent>,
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
            _portal: portal,
            portal_rx,
            triggers: vec![],
            unavailable: None,
        }
    }
}

fn cmd_for(c: CtlCommand) -> Option<Cmd> {
    Some(match c {
        CtlCommand::ToggleLive => Cmd::Toggle,
        CtlCommand::GameShare => Cmd::SmartShare,
        CtlCommand::Show => Cmd::Show,
        CtlCommand::Quit => Cmd::Quit,
        CtlCommand::Watch(link) => Cmd::Watch(link),
        // Status is answered from the snapshot by the ctl thread itself.
        CtlCommand::Status => return None,
    })
}

/// Index into `App::hotkey_status` for a portal shortcut id: [live, game].
fn hotkey_slot(id: &str) -> Option<usize> {
    Some(match id {
        "toggle-live" => 0,
        "game-share" => 1,
        _ => return None,
    })
}

impl App {
    pub(super) fn attach_linux(&mut self, ctx: &egui::Context, early: EarlyCtl) {
        self.linux = Some(LinuxIpc::new(ctx, early));
    }

    /// Drains ctl/portal channels and refreshes the `status` snapshot.
    pub(super) fn poll_linux(&mut self, ctx: &egui::Context) {
        let mut cmds: Vec<Cmd> = vec![];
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
                        let mut st = [false; 2];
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
                        self.hotkey_status.fill(false);
                        self.hotkey_ok = false;
                        l.unavailable = Some(why);
                    }
                }
            }
            if l.status_at.elapsed() >= Duration::from_millis(500) {
                l.status_at = Instant::now();
                let snap = StatusSnapshot {
                    live: !self.sessions.is_empty(),
                    viewers: self.sessions.iter().map(|s| s.hub.peers().len()).sum(),
                };
                if let Ok(mut g) = l.status.lock() {
                    *g = snap;
                }
            }
        }
        for c in cmds {
            self.handle_cmd(ctx, c);
        }
        self.poll_pending_share(ctx);
    }

    /// Opens `link` from `instscreen ctl watch <link>` (or a second launch with a link).
    /// Validation lives in the shared activation path so an invalid link keeps
    /// the room in use intact and only reports an error.
    pub(super) fn open_link_from_ctl(&mut self, ctx: &egui::Context, link: String) {
        let _ = self.open_activation_link(ctx, &link);
    }
}

/// What to do once a deferred share has actually started (or failed).
pub(super) enum PostStart {
    /// Copy the new share's link, with an optional toast.
    CopyLink { toast: Option<String> },
}

/// A share waiting for the portal picker. The UI never blocks on it: `poll_pending_share` checks
/// the receiver once per frame.
pub(super) struct PendingShare {
    rx: Receiver<Result<PortalStream, ScreencastError>>,
    source: Source,
    /// Accompanying webcam resolved at start time (etapa 3, 2.1):
    /// waits across the portal picker like the room intent, then
    /// starts beside the picked screen.
    webcam: Option<Source>,
    /// Room intent carried across the portal wait. `Exact` (a confirmed
    /// rotation) is used as-is; `Resolve` decides the fixed room's occupation
    /// only in `start_source_now`, when the portal has answered and the share
    /// really starts.
    room_intent: RoomIntent,
    /// True until the call that created it registered its post-start action.
    fresh: bool,
    /// Audio override only for this pending share (Smart Game Share captures
    /// the game's app audio without replacing the user's saved preference).
    /// Normal starts leave it `None` and read the current preferences when the
    /// portal answers, never an old request snapshot.
    audio_override: Option<AudioChoice>,
    posts: Vec<PostStart>,
}

#[cfg(test)]
impl PendingShare {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn for_test(
        rx: Receiver<Result<PortalStream, ScreencastError>>,
        source: Source,
        webcam: Option<Source>,
        room_intent: RoomIntent,
        _preset: usize,
        _audio: AudioChoice,
        _cursor: bool,
    ) -> Self {
        Self {
            rx,
            source,
            webcam,
            room_intent,
            fresh: false,
            audio_override: None,
            posts: vec![],
        }
    }
}

impl App {
    /// Linux half of `start_with_source`: asks the portal for the screen / window.
    /// `None`: the start was taken over (request issued with the intent stored
    /// in the pending share — a transferred fixed-room possession thus waits
    /// across the picker with its lease held — or one is already pending and
    /// this call is ignored, dropping a `Resolve` intent that owns nothing).
    /// `Some(intent)`: nothing to ask the portal for, start synchronously with
    /// the intent handed straight back.
    pub(super) fn begin_portal_share(
        &mut self,
        source: &Source,
        intent: RoomIntent,
        webcam: Option<Source>,
        audio_override: Option<AudioChoice>,
    ) -> Option<RoomIntent> {
        if self.pending_share.is_some() {
            return None;
        }
        let Some(req) = capture::screencast_request(&self.cfg, source, self.cfg.cursor) else {
            return Some(intent);
        };
        capture::clear_portal_stream();
        let ctx = self.repaint_ctx.clone();
        let rx = crate::portal::start_screencast(req, move || ctx.request_repaint());
        self.error = None;
        self.pending_share = Some(PendingShare {
            rx,
            source: source.clone(),
            webcam,
            room_intent: intent,
            fresh: true,
            audio_override,
            posts: vec![],
        });
        None
    }

    /// Registers what to do when the pending share finishes. `None`: consumed (the caller must
    /// not act now). `Some(post)`: nothing is pending, the start was synchronous, act now. A
    /// duplicate request (button mashing) is dropped.
    pub(super) fn defer_post(&mut self, post: PostStart) -> Option<PostStart> {
        let Some(p) = &mut self.pending_share else {
            return Some(post);
        };
        if p.fresh {
            p.fresh = false;
            p.posts.push(post);
        }
        None
    }

    /// Per frame: completes the pending share when the portal answered.
    pub(super) fn poll_pending_share(&mut self, ctx: &egui::Context) {
        let answer = match &self.pending_share {
            None => return,
            Some(p) => match p.rx.try_recv() {
                Ok(a) => a,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(ScreencastError::Failed(
                    "o portal de captura não respondeu".into(),
                )),
            },
        };
        let Some(p) = self.pending_share.take() else {
            return;
        };
        let stream = match answer {
            Ok(s) => s,
            Err(e) => {
                match e {
                    // The user dismissed the picker: back to idle, nothing to report.
                    ScreencastError::Cancelled => {}
                    other => {
                        self.error = Some(other.to_string());
                        self.set_window_visible(ctx, true);
                    }
                }
                // Returning drops `p`, including a transferred fixed-room
                // possession in `room_intent`: a cancelled/failed picker
                // releases the lease instead of leaking it.
                return;
            }
        };
        capture::absorb_stream(&mut self.cfg, &p.source, &stream);
        capture::stash_portal_stream(stream);
        let before = self.sessions.len();
        // Current app preferences stay in effect (only an explicit Smart Game
        // audio override travels with the pending request), so completing the
        // picker never overwrites Config changes made while it was open.
        // Moves the intent (and any transferred possession) into the start:
        // on success it lives in the new session, on failure it drops there.
        self.start_source_now_with_audio(Some(p.source), p.webcam, p.room_intent, p.audio_override);
        // A start that failed before reaching the pipeline must not leave a stale stream behind.
        capture::clear_portal_stream();
        let started = self.sessions.len() > before;
        for post in p.posts {
            match post {
                PostStart::CopyLink { toast } if started => {
                    if let Some(link) = self
                        .sessions
                        .get(self.cur)
                        .and_then(|s| s.internet_link.clone())
                    {
                        ctx.copy_text(link.clone());
                        self.copied = Some((link, Instant::now()));
                        if let Some(t) = toast {
                            self.toasts.push((t, Instant::now()));
                        }
                    }
                }
                PostStart::CopyLink { .. } => {}
            }
        }
        if self.error.is_some() {
            self.set_window_visible(ctx, true);
        }
    }
}
