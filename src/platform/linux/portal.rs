//! XDG desktop portal worker: GlobalShortcuts and FileChooser on one `instscreen-portal` thread.
//!
//! The thread runs a plain `async_io::block_on` (no tokio). The App talks to it through channels:
//! requests go in over an `async_channel`, events and file-chooser answers come back over std
//! channels, each followed by a repaint callback. Nothing here blocks the UI thread.

use ashpd::desktop::file_chooser::SelectedFiles;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_lite::StreamExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, channel};

/// Shortcut ids; they double as `instscreen ctl` command names (except `ptt`).
const SHORTCUTS: [(&str, &str, Option<&str>); 6] = [
    (
        "toggle-live",
        "Iniciar ou parar transmissão",
        Some("CTRL+SHIFT+L"),
    ),
    (
        "game-share",
        "Compartilhar o jogo em foco",
        Some("CTRL+SHIFT+G"),
    ),
    (
        "replay",
        "Salvar Instant Replay em MP4",
        Some("CTRL+SHIFT+R"),
    ),
    (
        "toggle-mute",
        "Mutar ou ligar o microfone",
        Some("CTRL+SHIFT+M"),
    ),
    (
        "toggle-deafen",
        "Ensurdecer ou ouvir novamente",
        Some("CTRL+SHIFT+D"),
    ),
    ("ptt", "Apertar para falar", None),
];

#[derive(Debug)]
pub enum PortalEvent {
    ShortcutActivated(String),
    /// `(id, trigger description)` of every shortcut the compositor accepted.
    ShortcutsBound(Vec<(String, String)>),
    ShortcutsUnavailable(String),
}

enum Request {
    PickFile {
        title: String,
        reply: Sender<Option<PathBuf>>,
    },
}

pub struct Portal {
    requests: async_channel::Sender<Request>,
}

impl Portal {
    /// Spawns the worker. `repaint` is called after every event / answer.
    pub fn start(
        events: Sender<PortalEvent>,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Portal {
        let (requests, rx) = async_channel::unbounded::<Request>();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(repaint);
        let spawned = std::thread::Builder::new()
            .name("instscreen-portal".into())
            .spawn(move || {
                async_io::block_on(futures_lite::future::zip(
                    shortcuts_task(events, repaint.clone()),
                    request_loop(rx, repaint),
                ));
            });
        if let Err(e) = spawned {
            eprintln!("[portal] não deu para criar a thread: {e}");
        }
        Portal { requests }
    }

    /// Opens the portal file chooser; the receiver yields once with the chosen path (or `None`).
    pub fn pick_file(&self, title: &str) -> Receiver<Option<PathBuf>> {
        let (reply, rx) = channel();
        let sent = self.requests.try_send(Request::PickFile {
            title: title.to_string(),
            reply: reply.clone(),
        });
        if sent.is_err() {
            let _ = reply.send(None);
        }
        rx
    }
}

async fn request_loop(rx: async_channel::Receiver<Request>, repaint: Arc<dyn Fn() + Send + Sync>) {
    while let Ok(req) = rx.recv().await {
        match req {
            Request::PickFile { title, reply } => {
                let path = pick_file(&title).await;
                let _ = reply.send(path);
                repaint();
            }
        }
    }
}

async fn pick_file(title: &str) -> Option<PathBuf> {
    let req = SelectedFiles::open_file()
        .title(title)
        .modal(true)
        .multiple(false)
        .send()
        .await
        .map_err(|e| eprintln!("[portal] FileChooser: {e}"))
        .ok()?;
    let files = req.response().ok()?;
    files
        .uris()
        .first()
        .and_then(|u| super::fileuri::file_uri_to_path(u.as_str()))
}

enum Edge {
    Down(String),
    Up(String),
}

async fn shortcuts_task(events: Sender<PortalEvent>, repaint: Arc<dyn Fn() + Send + Sync>) {
    let send = |ev: PortalEvent| {
        let _ = events.send(ev);
        repaint();
    };
    if let Err(reason) = shortcuts_session(&send).await {
        send(PortalEvent::ShortcutsUnavailable(reason));
    }
}

async fn shortcuts_session(send: &dyn Fn(PortalEvent)) -> Result<(), String> {
    let err = |what: &str, e: ashpd::Error| format!("{what}: {e}");
    let proxy = GlobalShortcuts::new()
        .await
        .map_err(|e| err("portal GlobalShortcuts indisponível", e))?;
    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|e| err("create_session", e))?;
    let activated = proxy
        .receive_activated()
        .await
        .map_err(|e| err("receive_activated", e))?
        .map(|a| Edge::Down(a.shortcut_id().to_string()));
    let deactivated = proxy
        .receive_deactivated()
        .await
        .map_err(|e| err("receive_deactivated", e))?
        .map(|d| Edge::Up(d.shortcut_id().to_string()));
    let shortcuts: Vec<NewShortcut> = SHORTCUTS
        .iter()
        .map(|(id, desc, trigger)| NewShortcut::new(*id, *desc).preferred_trigger(*trigger))
        .collect();
    let bound = proxy
        .bind_shortcuts(&session, &shortcuts, None, Default::default())
        .await
        .map_err(|e| err("bind_shortcuts", e))?
        .response()
        .map_err(|e| err("bind_shortcuts", e))?;
    send(PortalEvent::ShortcutsBound(
        bound
            .shortcuts()
            .iter()
            .map(|s| (s.id().to_string(), s.trigger_description().to_string()))
            .collect(),
    ));
    let mut stream = Box::pin(futures_lite::stream::or(activated, deactivated));
    while let Some(edge) = stream.next().await {
        match edge {
            Edge::Down(id) if id == "ptt" => crate::voice::PTT_HELD.store(true, Ordering::Relaxed),
            Edge::Up(id) if id == "ptt" => crate::voice::PTT_HELD.store(false, Ordering::Relaxed),
            Edge::Down(id) => send(PortalEvent::ShortcutActivated(id)),
            // Only `ptt` cares about releases, and it is handled above.
            Edge::Up(_) => {}
        }
    }
    let _ = session.close().await;
    Err("o portal encerrou a sessão de atalhos".into())
}
