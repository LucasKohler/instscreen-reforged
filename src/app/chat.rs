//! Chat pane inside "Servidor": channel/DM headers, virtualized messages, composer,
//! attachments (respecting `auto_load_images`), link embeds, and inline chat video player.

use eframe::egui::{self, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Stroke, pos2, vec2};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::App;
use super::theme::*;
use super::widgets::*;
use crate::voice;

impl App {
    pub(super) fn chat(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        if self.friends {
            return self.friends_page(ui, st);
        }
        let (dest, hint, dm) = match self.dm.clone() {
            Some(u) => {
                let name = st.name_of(&u);
                self.dm_header(ui, st, &u, &name);
                (voice::Dest::Dm(u), format!("Mensagem para @{name}"), true)
            }
            None => {
                let Some(ch) = info.channels.iter().find(|c| c.id == self.sel_ch).cloned() else {
                    ui.label(muted("Este servidor não tem canais de texto.", 14.0));
                    return;
                };
                self.channel_header(ui, st, &ch.name);
                (
                    voice::Dest::Ch(ch.id),
                    format!("Conversar em #{}", ch.name),
                    false,
                )
            }
        };
        let peer = match &dest {
            voice::Dest::Dm(u) => Some(u.clone()),
            voice::Dest::Ch(_) => None,
        };
        let blocked = |u: &str| st.rel.bl.iter().any(|b| b == u);
        if let Some(u) = peer.as_ref().filter(|u| blocked(u)) {
            ui.add_space(12.0);
            ui.label(muted(
                "Você bloqueou essa pessoa. Desbloqueie para conversar.",
                13.5,
            ));
            if ghost(ui, "Desbloquear", 32.0).clicked()
                && let Some(v) = &self.voice
            {
                v.friend("unblock", u);
            }
            return;
        }
        egui::Panel::bottom("composer")
            .resizable(false)
            .frame(egui::Frame::new().inner_margin(Margin {
                top: 10,
                ..Default::default()
            }))
            .show(ui, |ui| self.composer(ui, &dest, &hint));
        let lines: Vec<&voice::Line> = match &dest {
            voice::Dest::Dm(u) => st.dms.iter().filter(|l| l.peer(&st.uid) == u).collect(),
            voice::Dest::Ch(c) => st
                .msgs
                .iter()
                .filter(|l| l.ch == *c && !blocked(&l.uid))
                .collect(),
        };
        let can_delete_any = !dm && !st.owner.is_empty() && st.owner == st.uid;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show_viewport(ui, |ui, view| {
                ui.set_width(ui.available_width());
                let (width, origin) = (ui.available_width(), ui.min_rect().top());
                let transfers = self
                    .voice
                    .as_ref()
                    .map(|v| v.transfers())
                    .unwrap_or_default();
                if lines.is_empty() {
                    ui.add_space(12.0);
                    match &peer {
                        Some(u) => {
                            ui.label(sb(st.name_of(u), 20.0));
                            ui.label(muted(
                                "Este é o começo da conversa de vocês dois. Só vocês veem estas mensagens.",
                                13.0,
                            ));
                        }
                        None => {
                            ui.label(sb(hint.replace("Conversar em ", "Bem-vindo a "), 20.0));
                            ui.label(muted("Este é o começo do canal.", 13.0));
                        }
                    }
                }
                let mut prev: Option<&voice::Line> = None;
                for m in lines {
                    let grouped =
                        prev.is_some_and(|p| p.uid == m.uid && m.ts.saturating_sub(p.ts) < 300);
                    prev = Some(m);
                    let key = m.seq | if dm { 1 << 63 } else { 0 };
                    let busy = self
                        .editing
                        .as_ref()
                        .is_some_and(|e| e.0 == m.seq && e.1 == dm)
                        || self.react_pick == Some(key);
                    let top = ui.cursor().top() - origin;
                    if let Some(&(w, h, rev)) = self.chat_heights.get(&key) {
                        let off = top + h < view.top() - 400.0 || top > view.bottom() + 400.0;
                        if w == width && rev == m.rev && off && !busy {
                            ui.allocate_space(vec2(width, h));
                            continue;
                        }
                    }
                    let y0 = ui.cursor().top();
                    self.message(ui, st, m, grouped, dm, &transfers);
                    let rect = Rect::from_min_max(
                        pos2(ui.min_rect().left(), y0),
                        pos2(ui.min_rect().left() + width, ui.cursor().top()),
                    );
                    let mine = m.uid == st.uid;
                    self.message_tools(ui, rect, m, dm, mine, mine || can_delete_any);
                    self.chat_heights.insert(
                        key,
                        (
                            width,
                            ui.cursor().top() - y0 - ui.spacing().item_spacing.y,
                            m.rev,
                        ),
                    );
                }
                ui.add_space(6.0);
            });
    }

    fn channel_header(&mut self, ui: &mut egui::Ui, st: &voice::State, name: &str) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("#").size(20.0).color(DIM));
            ui.label(dt(name, 16.5));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (txt, c) = match &st.phase {
                    voice::Phase::Live => (format!("Conectado · {}", st.route), OK),
                    voice::Phase::Connecting(m) | voice::Phase::Ended(m) => (m.clone(), WARN),
                };
                ui.label(muted(txt, 12.0));
                let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, c);
            });
        });
        ui.separator();
        if !self.sessions.is_empty() {
            let n = self.sessions.len();
            let text = format!(
                "Você está transmitindo {n} tela{}",
                if n > 1 { "s" } else { "" }
            );
            if self.live_banner(ui, &text, "\u{E890}  Ver") {
                self.show_mine(0);
            }
        }
        for m in st
            .members
            .iter()
            .filter(|m| m.stream().is_some() && !st.rel.bl.contains(&m.uid))
        {
            let watching: u32 = m.streams.iter().map(|s| s.1).sum();
            let text = format!(
                "{} está transmitindo a tela · {watching} assistindo",
                m.name
            );
            if self.live_banner(ui, &text, "\u{E768}  Assistir")
                && let Some(link) = m.stream()
            {
                self.watch_stream(ui.ctx(), link.to_string());
            }
        }
    }

    /// A red "is live" strip with one button; true when the button was clicked.
    fn live_banner(&mut self, ui: &mut egui::Ui, text: &str, button: &str) -> bool {
        let mut clicked = false;
        egui::Frame::new()
            .fill(LIVE_BG)
            .stroke(Stroke::new(1.0, LIVE_LINE))
            .corner_radius(4)
            .inner_margin(Margin {
                left: 12,
                right: 6,
                top: 6,
                bottom: 6,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(icon(I_BROADCAST, 15.0, LIVE));
                    let room = (ui.available_width() - 100.0).max(30.0);
                    ui.allocate_ui(vec2(room, 30.0), |ui| {
                        ui.add(egui::Label::new(sb(text, 13.5)).truncate());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        clicked = ui
                            .add(
                                egui::Button::new(rich(button, 13.0, INK))
                                    .fill(ACC)
                                    .min_size(vec2(0.0, 30.0))
                                    .corner_radius(4),
                            )
                            .clicked();
                    });
                });
            });
        clicked
    }

    /// The top of a DM: who, their status, friendship and the person menu; a request banner.
    fn dm_header(&mut self, ui: &mut egui::Ui, st: &voice::State, uid: &str, name: &str) {
        let m = st.members.iter().find(|m| m.uid == uid).cloned();
        ui.horizontal(|ui| {
            let f = self.face(ui, name, m.as_ref().and_then(|m| m.av.as_ref()), 30.0);
            let s = m
                .as_ref()
                .map(|m| m.st.as_str())
                .filter(|s| *s != "inv")
                .unwrap_or("off");
            status_dot(ui, f, s);
            ui.label(dt(name, 16.5));
            ui.label(muted(status_label(s), 12.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let more = ui
                    .add(egui::Button::new(icon("\u{E712}", 15.0, MUT)).frame(false))
                    .on_hover_text("Mais");
                egui::Popup::menu(&more)
                    .show(|ui| self.person_menu(ui, st, uid, m.as_ref(), false));
            });
        });
        ui.separator();
        let stranger =
            !st.rel.fr.iter().any(|x| x == uid) && !self.cfg.dm_ok.iter().any(|x| x == uid);
        let they_wrote = st.dms.iter().any(|l| l.uid == uid);
        let we_wrote = st.dms.iter().any(|l| l.uid == st.uid && l.to == uid);
        if self.cfg.dm_requests && stranger && they_wrote && !we_wrote {
            egui::Frame::new()
                .fill(S2)
                .corner_radius(4)
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(sb(
                            format!("{name} não é seu amigo e quer conversar."),
                            13.5,
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ghost(ui, "Bloquear", 28.0).clicked() {
                                if let Some(v) = &self.voice {
                                    v.friend("block", uid);
                                }
                                self.dm = None;
                            }
                            if ghost(ui, "Aceitar", 28.0).clicked() {
                                self.cfg.dm_ok.push(uid.to_string());
                                self.cfg.save();
                            }
                        });
                    });
                });
        }
    }

    /// Uploads in progress (or failed) above the composer.
    fn upload_status(&mut self, ui: &mut egui::Ui) {
        let Some(v) = &self.voice else { return };
        let mut ups: Vec<(String, crate::files::Progress)> = v
            .transfers()
            .into_iter()
            .filter(|(_, p)| p.upload && (p.done < 1.0 || p.error.is_some()))
            .collect();
        ups.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        let mut dismiss = None;
        for (id, p) in &ups {
            ui.horizontal(|ui| {
                ui.label(RichText::new("\u{E898}").family(icons()).color(MUT));
                match &p.error {
                    Some(e) => {
                        ui.label(
                            RichText::new(format!("{}: {e}", p.name))
                                .size(12.5)
                                .color(WARN),
                        );
                        if ui.small_button("Fechar").clicked() {
                            dismiss = Some(id.clone());
                        }
                    }
                    None => {
                        ui.label(muted(format!("Enviando {}…", p.name), 12.5));
                        ui.add(
                            egui::ProgressBar::new(p.done)
                                .desired_width(160.0)
                                .show_percentage(),
                        );
                    }
                }
            });
        }
        if let Some(id) = dismiss {
            v.forget(&id);
        }
    }

    /// Attach button, text field, uploads; Enter sends. Drafts are kept per channel / DM.
    fn composer(&mut self, ui: &mut egui::Ui, dest: &voice::Dest, hint: &str) {
        self.upload_status(ui);
        let dkey = match dest {
            voice::Dest::Ch(id) => format!("ch:{id}"),
            voice::Dest::Dm(u) => format!("dm:{u}"),
        };
        let mut draft = self.drafts.remove(&dkey).unwrap_or_default();
        let (pick, r) = ui
            .horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let pick = ghost(ui, "\u{E723}", 40.0)
                    .on_hover_text("Enviar foto, GIF, vídeo ou documento (até 25 MB). Também dá para arrastar ou colar com Ctrl+V.")
                    .clicked();
                let r = ui.add(
                    egui::TextEdit::singleline(&mut draft)
                        .hint_text(hint)
                        .char_limit(crate::community::MAX_TEXT)
                        .desired_width(f32::INFINITY)
                        .margin(vec2(12.0, 11.0)),
                );
                (pick, r)
            })
            .inner;
        let mut paste_menu = false;
        r.context_menu(|ui| {
            if ui
                .add_enabled(
                    crate::clipboard_img::has_clipboard_media(),
                    egui::Button::new("Colar imagem / arquivo"),
                )
                .clicked()
            {
                paste_menu = true;
                ui.close();
            }
        });
        let mut files: Vec<std::path::PathBuf> = ui.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if pick {
            files.extend(pick_file());
        }
        // Ctrl+V / Shift+Insert with an image or copied file in the Windows clipboard:
        // egui-winit intercepts Ctrl+V on key-down and emits Event::PasteImage (for PNG/DIBV5)
        // instead of Event::Key::V, or emits nothing on key-down for CF_HDROP (Explorer files)
        // while still emitting Key::V released=false on key-up.
        let modal_open = self.show_settings
            || self.go_live
            || self.devices.is_some()
            || self.card.is_some();
        let can_paste = r.has_focus()
            || (!modal_open && self.editing.is_none() && !ui.ctx().egui_wants_keyboard_input());
        let mut pasted_images: Vec<Arc<egui::ColorImage>> = Vec::new();
        let mut pasted_pngs: Vec<Vec<u8>> = Vec::new();
        let mut fallback_paste = paste_menu;
        if can_paste {
            let now = Instant::now();
            ui.ctx().input(|i| {
                if i.modifiers.command {
                    self.paste.ctrl_at = Some(now);
                }
                if i.modifiers.shift {
                    self.paste.shift_at = Some(now);
                }
                for ev in &i.events {
                    match ev {
                        egui::Event::PasteImage(img) => {
                            if self
                                .paste
                                .last_img_at
                                .is_none_or(|t| t.elapsed() >= Duration::from_millis(350))
                            {
                                pasted_images.push(img.clone());
                                self.paste.last_img_at = Some(now);
                            }
                            self.paste.cmd_handled_at = Some(now);
                        }
                        egui::Event::Paste(_) => {
                            self.paste.cmd_handled_at = Some(now);
                        }
                        egui::Event::WindowFocused(false) => {
                            self.paste.v_down = false;
                            self.paste.ins_down = false;
                            self.paste.last_img_at = None;
                        }
                        _ => {}
                    }
                }
                for ev in &i.events {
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
                                    self.paste.v_down = true;
                                    if modifiers.command {
                                        fallback_paste = true;
                                        self.paste.cmd_handled_at = Some(now);
                                    }
                                } else {
                                    self.paste.last_img_at = None;
                                    let was_normal = std::mem::take(&mut self.paste.v_down);
                                    let was_handled = self
                                        .paste
                                        .cmd_handled_at
                                        .take()
                                        .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
                                    let recent_ctrl = modifiers.command
                                        || self
                                            .paste
                                            .ctrl_at
                                            .is_some_and(|t| t.elapsed() < Duration::from_millis(600));
                                    if !was_normal && !was_handled && recent_ctrl {
                                        fallback_paste = true;
                                    }
                                }
                            }
                            egui::Key::Insert => {
                                if *pressed {
                                    self.paste.ins_down = true;
                                    if modifiers.shift {
                                        fallback_paste = true;
                                        self.paste.cmd_handled_at = Some(now);
                                    }
                                } else {
                                    self.paste.last_img_at = None;
                                    let was_normal = std::mem::take(&mut self.paste.ins_down);
                                    let was_handled = self
                                        .paste
                                        .cmd_handled_at
                                        .take()
                                        .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
                                    let recent_shift = modifiers.shift
                                        || self
                                            .paste
                                            .shift_at
                                            .is_some_and(|t| t.elapsed() < Duration::from_millis(600));
                                    if !was_normal && !was_handled && recent_shift {
                                        fallback_paste = true;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            });
        }
        if fallback_paste
            && let Some(payload) = crate::clipboard_img::read_clipboard_media()
        {
            match payload {
                crate::clipboard_img::ClipboardPayload::Files(paths) => files.extend(paths),
                crate::clipboard_img::ClipboardPayload::ImagePng(png) => pasted_pngs.push(png),
            }
        }
        if let Some(v) = &self.voice {
            let mut sent_caption = false;
            for path in files {
                let text = if !sent_caption {
                    sent_caption = true;
                    std::mem::take(&mut draft)
                } else {
                    String::new()
                };
                v.send_file(dest.clone(), path, text);
            }
            for png in pasted_pngs {
                let text = if !sent_caption {
                    sent_caption = true;
                    std::mem::take(&mut draft)
                } else {
                    String::new()
                };
                v.send_bytes(
                    dest.clone(),
                    crate::clipboard_img::paste_image_name(),
                    move || Ok(png),
                    text,
                );
            }
            for img in pasted_images {
                let text = if !sent_caption {
                    sent_caption = true;
                    std::mem::take(&mut draft)
                } else {
                    String::new()
                };
                v.send_bytes(
                    dest.clone(),
                    crate::clipboard_img::paste_image_name(),
                    move || {
                        crate::clipboard_img::encode_color_image_png(&img).ok_or_else(|| {
                            "Não deu para converter a imagem da área de transferência.".into()
                        })
                    },
                    text,
                );
            }
        }
        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            if let Some(v) = &self.voice {
                v.post(dest, &draft);
            }
            draft.clear();
            r.request_focus();
        }
        if !draft.is_empty() {
            self.drafts.insert(dkey, draft);
        }
    }

    /// One message: who and when (unless grouped), text (or edit box), attachment, embed, reactions.
    fn message(
        &mut self,
        ui: &mut egui::Ui,
        st: &voice::State,
        m: &voice::Line,
        grouped: bool,
        dm: bool,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) {
        if !grouped {
            ui.add_space(8.0);
        }
        ui.horizontal_top(|ui| {
            if grouped {
                ui.add_space(46.0);
            } else {
                let av = if m.uid == st.uid {
                    self.voice.as_ref().and_then(|v| v.profile().av)
                } else {
                    st.members
                        .iter()
                        .find(|x| x.uid == m.uid)
                        .and_then(|x| x.av.clone())
                };
                self.face(ui, &m.name, av.as_ref(), 36.0);
                ui.add_space(4.0);
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                if !grouped {
                    ui.horizontal(|ui| {
                        ui.label(sb(&m.name, 14.0));
                        if m.uid.starts_with("discord:") {
                            ui.label(RichText::new("Discord").size(10.5).color(ACC_HI))
                                .on_hover_text("Mensagem importada do Discord");
                        }
                        ui.label(muted(local_time(m.ts), 11.5));
                    });
                }
                let editing = self
                    .editing
                    .as_ref()
                    .is_some_and(|e| e.0 == m.seq && e.1 == dm);
                if editing {
                    let (mut save, mut cancel) = (false, false);
                    if let Some((_, _, text)) = &mut self.editing {
                        let r = ui.add(
                            egui::TextEdit::singleline(text)
                                .char_limit(crate::community::MAX_TEXT)
                                .desired_width(f32::INFINITY)
                                .margin(vec2(10.0, 8.0)),
                        );
                        if std::mem::take(&mut self.edit_focus) {
                            r.request_focus();
                        }
                        save = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
                        ui.label(muted("Enter salva · Esc cancela", 11.0));
                    }
                    if save {
                        if let (Some((seq, dm, text)), Some(v)) =
                            (self.editing.take(), &self.voice)
                            && text.trim() != m.text
                        {
                            v.edit(seq, dm, &text);
                        }
                    } else if cancel {
                        self.editing = None;
                    }
                } else if !m.text.is_empty() {
                    msg_text(ui, &m.text);
                }
                if m.edited && !editing {
                    ui.label(muted("(editado)", 10.5).color(DIM));
                }
                if let Some(f) = &m.file {
                    self.attachment(ui, f, transfers);
                }
                if let Some(e) = &m.embed {
                    self.embed_card(ui, e, transfers);
                }
                if !m.reacts.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for (e, who) in &m.reacts {
                            let mine = who.contains(&st.uid);
                            let names: Vec<String> = who.iter().map(|u| st.name_of(u)).collect();
                            let r = ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!("{e} {}", who.len())).size(13.0),
                                    )
                                    .fill(if mine {
                                        ACC.gamma_multiply(0.25)
                                    } else {
                                        S2
                                    })
                                    .stroke(Stroke::new(1.0, if mine { ACC } else { LINE }))
                                    .corner_radius(10),
                                )
                                .on_hover_text(names.join(", "));
                            if r.clicked()
                                && let Some(v) = &self.voice
                            {
                                v.react(m.seq, dm, e);
                            }
                        }
                    });
                }
            });
        });
    }

    /// While the pointer is over a message: react, edit (ours), delete (ours, or any as host).
    fn message_tools(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        m: &voice::Line,
        dm: bool,
        mine: bool,
        can_delete: bool,
    ) {
        let key = m.seq | if dm { 1 << 63 } else { 0 };
        let picking = self.react_pick == Some(key);
        if !picking && !ui.rect_contains_pointer(rect.expand2(vec2(0.0, 6.0))) {
            if self.confirm_del == Some(key) {
                self.confirm_del = None;
            }
            return;
        }
        ui.painter()
            .rect_filled(rect.expand2(vec2(4.0, 1.0)), 4, Color32::from_white_alpha(4));
        let button = |ui: &mut egui::Ui,
                      b: Rect,
                      k: usize,
                      text: &str,
                      font: FontId,
                      color: Color32| {
            let r = ui.interact(b, ui.make_persistent_id(("msg-tool", key, k)), Sense::click());
            if r.hovered() {
                ui.painter().rect_filled(b.shrink(2.0), 4, S3);
            }
            ui.painter()
                .text(b.center(), Align2::CENTER_CENTER, text, font, color);
            r.on_hover_cursor(egui::CursorIcon::PointingHand)
        };
        if picking {
            let w = 34.0 * crate::community::REACTIONS.len() as f32;
            let bar =
                Rect::from_min_size(pos2(rect.right() - w - 6.0, rect.top() - 4.0), vec2(w, 32.0));
            ui.painter().rect_filled(bar, 6, S2);
            ui.painter()
                .rect_stroke(bar, 6, Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
            for (i, e) in crate::community::REACTIONS.iter().enumerate() {
                let b = Rect::from_min_size(bar.min + vec2(i as f32 * 34.0, 0.0), vec2(34.0, 32.0));
                if button(ui, b, i, e, FontId::proportional(17.0), TX).clicked() {
                    if let Some(v) = &self.voice {
                        v.react(m.seq, dm, e);
                    }
                    self.react_pick = None;
                }
            }
            let away =
                !ui.rect_contains_pointer(bar.union(rect)) && ui.input(|i| i.pointer.any_click());
            if away || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.react_pick = None;
            }
            return;
        }
        let tools: Vec<(&str, &str)> = [
            Some(("\u{E76E}", "Reagir")),
            (mine && !m.uid.starts_with("discord:")).then_some(("\u{E70F}", "Editar")),
            can_delete.then_some(("\u{E74D}", "Apagar")),
        ]
        .into_iter()
        .flatten()
        .collect();
        let w = 32.0 * tools.len() as f32;
        let bar =
            Rect::from_min_size(pos2(rect.right() - w - 6.0, rect.top() - 4.0), vec2(w, 28.0));
        ui.painter().rect_filled(bar, 6, S2);
        ui.painter()
            .rect_stroke(bar, 6, Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
        for (i, (glyph, tip)) in tools.into_iter().enumerate() {
            let b = Rect::from_min_size(bar.min + vec2(i as f32 * 32.0, 0.0), vec2(32.0, 28.0));
            let armed = tip == "Apagar" && self.confirm_del == Some(key);
            let color = if armed { LIVE } else { MUT };
            let tip = if armed {
                "Clique de novo para apagar"
            } else {
                tip
            };
            let r = button(ui, b, 100 + i, glyph, FontId::new(14.0, icons()), color)
                .on_hover_text(tip);
            if !r.clicked() {
                continue;
            }
            match glyph {
                "\u{E76E}" => self.react_pick = Some(key),
                "\u{E70F}" => {
                    self.editing = Some((m.seq, dm, m.text.clone()));
                    self.edit_focus = true;
                }
                _ if armed => {
                    if let Some(v) = &self.voice {
                        v.delete(m.seq, dm);
                    }
                    self.confirm_del = None;
                }
                _ => self.confirm_del = Some(key),
            }
        }
    }

    /// A link preview (fetched by the sender's app): site, linked title, description, picture.
    fn embed_card(
        &mut self,
        ui: &mut egui::Ui,
        e: &crate::preview::Embed,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) {
        egui::Frame::new()
            .fill(S1)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(6)
            .inner_margin(Margin {
                left: 14,
                right: 12,
                top: 10,
                bottom: 10,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width().min(400.0));
                let bar = ui.max_rect();
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        bar.left_top() - vec2(10.0, 4.0),
                        pos2(bar.left() - 7.0, bar.bottom() + 4.0),
                    ),
                    2,
                    ACC,
                );
                ui.spacing_mut().item_spacing.y = 4.0;
                if !e.s.is_empty() {
                    ui.label(muted(&e.s, 11.5));
                }
                let title = if e.ti.is_empty() {
                    e.u.as_str()
                } else {
                    e.ti.as_str()
                };
                ui.hyperlink_to(RichText::new(title).size(14.0).strong(), &e.u)
                    .on_hover_text(format!("Abrir no navegador: {}", e.u));
                if !e.d.is_empty() {
                    ui.add(egui::Label::new(RichText::new(&e.d).size(12.5).color(MUT)).wrap());
                }
                if let Some(vid) = &e.vid {
                    ui.add_space(4.0);
                    self.embed_video(ui, e.img.as_ref(), vid, transfers);
                } else if let Some(img) = &e.img {
                    ui.add_space(4.0);
                    self.attachment(ui, img, transfers);
                }
            });
    }

    /// A video (a preview's or an attachment): poster with play button and full inline controls.
    fn embed_video(
        &mut self,
        ui: &mut egui::Ui,
        poster: Option<&crate::files::FileRef>,
        vid: &crate::files::FileRef,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) {
        let ctx = ui.ctx().clone();
        let auto = self.cfg.auto_load_images;
        let poster = poster.and_then(|f| self.picture(&ctx, f, transfers, auto));
        let p = transfers.get(&vid.id);
        let mut ended = false;
        if let Some((id, clip, tex)) = &mut self.playing
            && *id == vid.id
        {
            if clip.is_none()
                && let Some(path) = p.and_then(|p| p.path.clone())
            {
                *clip = Some(crate::clip::Clip::play(
                    path,
                    ctx.clone(),
                    self.video_volume,
                ));
            }
            if let Some((w, h, px)) = clip.as_ref().and_then(|c| c.take()) {
                let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &px);
                match tex {
                    Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                    None => {
                        *tex = Some(ctx.load_texture(
                            "video-chat",
                            img,
                            egui::TextureOptions::LINEAR,
                        ))
                    }
                }
            }
            ended = clip.as_ref().is_some_and(|c| c.finished());
        }
        let mine = self.playing.as_ref().filter(|c| c.0 == vid.id);
        let frame = mine.and_then(|c| c.2.clone());
        let started = mine.is_some();
        let paused = mine.and_then(|c| c.1.as_ref()).is_some_and(|c| c.paused());
        let shown = frame.clone().or(poster);
        let size = shown
            .as_ref()
            .map(|t| t.size_vec2())
            .unwrap_or(vec2(320.0, 180.0));
        let k = (ui.available_width().min(360.0) / size.x).min(320.0 / size.y);
        let (rect, r) = ui.allocate_exact_size(size * k, Sense::click());
        match &shown {
            Some(t) => egui::Image::new(t).corner_radius(8).paint_at(ui, rect),
            None => {
                ui.painter().rect_filled(rect, 8, Color32::BLACK);
            }
        }
        if frame.is_none() || paused || ended {
            let c = rect.center();
            ui.painter()
                .circle_filled(c, 26.0, Color32::from_black_alpha(170));
            match p.filter(|p| started && p.path.is_none() && p.error.is_none()) {
                Some(p) => ui.painter().text(
                    c,
                    egui::Align2::CENTER_CENTER,
                    format!("{:.0}%", p.done * 100.0),
                    egui::FontId::proportional(13.0),
                    TX,
                ),
                None => ui.painter().text(
                    c + vec2(if ended { 0.0 } else { 2.0 }, 0.0),
                    egui::Align2::CENTER_CENTER,
                    if ended { "\u{E72C}" } else { "\u{E768}" },
                    egui::FontId::new(22.0, icons()),
                    TX,
                ),
            };
        }
        if let Some(err) = p
            .and_then(|p| p.error.clone())
            .or_else(|| mine.and_then(|c| c.1.as_ref()).and_then(|c| c.error()))
        {
            ui.label(RichText::new(err).size(12.0).color(WARN));
        }
        let r = r
            .on_hover_text(match (started, ended, paused) {
                (false, ..) => "Assistir aqui",
                (_, true, _) => "Ver de novo",
                (_, _, true) => "Continuar",
                _ => "Pausar",
            })
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let path = p.and_then(|p| p.path.clone());
        let toggle = started && self.video_controls(ui, rect.width(), ended, path.as_deref());
        if r.clicked() || toggle {
            if let Some((_, clip, _)) = self.playing.as_mut().filter(|_| started) {
                match clip {
                    Some(_) if ended => *clip = None,
                    Some(c) => c.set_paused(!c.paused()),
                    None => self.playing = None,
                }
            } else if let Some(v) = &self.voice {
                if p.is_some_and(|p| p.error.is_some()) {
                    v.forget(&vid.id);
                }
                if p.is_none_or(|p| p.error.is_some() || (p.upload && p.path.is_none())) {
                    v.fetch(vid);
                }
                self.playing = Some((vid.id.clone(), None, None));
            }
        }
        if let Some(path) = path {
            r.context_menu(|ui| {
                if ui.button("Abrir no player").clicked() {
                    open_path(&path, false);
                    ui.close();
                }
            });
        }
    }

    /// The bar under the playing chat video: play/pause, seek, time, volume, open outside.
    fn video_controls(
        &mut self,
        ui: &mut egui::Ui,
        w: f32,
        ended: bool,
        path: Option<&std::path::Path>,
    ) -> bool {
        let vol = &mut self.video_volume;
        let Some(c) = self.playing.as_ref().and_then(|p| p.1.as_ref()) else {
            return false;
        };
        let (pos, dur) = c.times();
        let mut toggle = false;
        ui.horizontal(|ui| {
            ui.set_width(w);
            ui.spacing_mut().item_spacing.x = 4.0;
            let btn = |ui: &mut egui::Ui, g: &str, tip: &str| {
                ui.add(
                    egui::Button::new(icon(g, 14.0, TX))
                        .frame(false)
                        .min_size(vec2(26.0, 26.0)),
                )
                .on_hover_text(tip)
            };
            let on = !c.paused() && !ended;
            toggle = btn(
                ui,
                if on { "\u{E769}" } else { "\u{E768}" },
                if on { "Pausar" } else { "Reproduzir" },
            )
            .clicked();
            let clock = |s: f32| format!("{}:{:02}", s as u32 / 60, s as u32 % 60);
            let fixed =
                26.0 * 2.0 + 70.0 + 60.0 + if path.is_some() { 30.0 } else { 0.0 } + 4.0 * 6.0;
            ui.spacing_mut().slider_width = (ui.available_width() - fixed).max(40.0);
            let mut at = pos.min(dur);
            let seek = ui.add_enabled(
                dur > 0.0 && !ended,
                egui::Slider::new(&mut at, 0.0..=dur.max(0.1)).show_value(false),
            );
            if seek.changed() {
                c.seek(at);
            }
            ui.label(muted(format!("{} / {}", clock(pos), clock(dur)), 11.5));
            let silent = *vol == 0.0;
            if btn(
                ui,
                if silent { "\u{E74F}" } else { "\u{E767}" },
                if silent { "Ativar som" } else { "Sem som" },
            )
            .clicked()
            {
                *vol = if silent { 1.0 } else { 0.0 };
            }
            ui.spacing_mut().slider_width = 60.0;
            ui.add(egui::Slider::new(vol, 0.0..=1.0).show_value(false))
                .on_hover_text("Volume");
            c.volume
                .store(vol.to_bits(), std::sync::atomic::Ordering::Relaxed);
            if let Some(path) = path
                && btn(ui, "\u{E8A7}", "Abrir no player do Windows").clicked()
            {
                open_path(path, false);
            }
        });
        toggle
    }

    /// Returns a decoded picture texture; only auto-fetches when `auto_fetch` is true.
    pub(super) fn picture(
        &mut self,
        ctx: &egui::Context,
        f: &crate::files::FileRef,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
        auto_fetch: bool,
    ) -> Option<egui::TextureHandle> {
        let v = self.voice.as_ref()?;
        let p = transfers.get(&f.id);
        let fetchable = p.is_none_or(|p| p.upload && p.done >= 1.0 && p.error.is_none());
        if auto_fetch && fetchable && f.is_image() && f.size <= 10 * 1024 * 1024 {
            v.fetch(f);
        }
        let thumb = p?.thumb.clone()?;
        Some(
            self.thumb_tex
                .entry(f.id.clone())
                .or_insert_with(|| {
                    ctx.load_texture(
                        format!("anexo-{}", f.id),
                        egui::ColorImage::from_rgba_unmultiplied([thumb.0, thumb.1], &thumb.2),
                        egui::TextureOptions::LINEAR,
                    )
                })
                .clone(),
        )
    }

    /// An attachment under a message: image preview, or a file card with download/open.
    fn attachment(
        &mut self,
        ui: &mut egui::Ui,
        f: &crate::files::FileRef,
        transfers: &std::collections::HashMap<String, crate::files::Progress>,
    ) {
        if f.is_video() {
            return self.embed_video(ui, None, f, transfers);
        }
        let auto = self.cfg.auto_load_images;
        let pic = self.picture(&ui.ctx().clone(), f, transfers, auto);
        let Some(v) = &self.voice else { return };
        let p = transfers.get(&f.id);
        if let Some(tex) = pic {
            let size = tex.size_vec2();
            let k = (ui.available_width().min(360.0) / size.x)
                .min(280.0 / size.y)
                .min(1.0);
            let r = ui
                .add(
                    egui::Image::new(&tex)
                        .fit_to_exact_size(size * k)
                        .corner_radius(8)
                        .sense(Sense::click()),
                )
                .on_hover_text(format!(
                    "{} · {} · clique para abrir",
                    f.name,
                    fmt_size(f.size)
                ))
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if r.clicked()
                && let Some(path) = p.and_then(|p| p.path.as_ref())
            {
                open_path(path, false);
            }
            if let Some(path) = p.and_then(|p| p.path.clone()) {
                let mut copied_img = false;
                r.context_menu(|ui| {
                    if ui.button("Copiar imagem").clicked() {
                        if let Some(img) = crate::clipboard_img::decode_file_to_color_image(&path) {
                            ui.ctx().copy_image(img);
                            copied_img = true;
                        }
                        ui.close();
                    }
                    if ui.button("Abrir").clicked() {
                        open_path(&path, false);
                        ui.close();
                    }
                    if ui.button("Mostrar na pasta").clicked() {
                        open_path(&path, true);
                        ui.close();
                    }
                });
                if copied_img {
                    self.toasts.push(("Imagem copiada!".into(), Instant::now()));
                }
            }
            return;
        }
        egui::Frame::new()
            .fill(S1)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(10)
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_max_width(380.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if f.is_image() { "\u{EB9F}" } else { "\u{E8A5}" })
                            .family(icons())
                            .size(22.0)
                            .color(ACC_HI),
                    );
                    ui.vertical(|ui| {
                        ui.label(sb(&f.name, 13.5));
                        ui.label(muted(fmt_size(f.size), 11.5));
                    });
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| match p {
                            None => {
                                let lbl = if f.is_image() {
                                    "Carregar foto"
                                } else {
                                    "Baixar"
                                };
                                if ghost(ui, lbl, 30.0).clicked() {
                                    v.fetch(f);
                                }
                            }
                            Some(p) if p.error.is_some() => {
                                ui.label(
                                    RichText::new(p.error.clone().unwrap_or_default())
                                        .size(12.0)
                                        .color(WARN),
                                );
                                if ui.small_button("Tentar de novo").clicked() {
                                    v.forget(&f.id);
                                }
                            }
                            Some(p) => match &p.path {
                                Some(path) => {
                                    if ghost(ui, "Mostrar na pasta", 30.0).clicked() {
                                        open_path(path, true);
                                    }
                                    if f.openable() && ghost(ui, "Abrir", 30.0).clicked() {
                                        open_path(path, false);
                                    }
                                }
                                None if p.upload && p.done >= 1.0 => {
                                    let lbl = if f.is_image() {
                                        "Carregar foto"
                                    } else {
                                        "Baixar"
                                    };
                                    if ghost(ui, lbl, 30.0).clicked() {
                                        v.fetch(f);
                                    }
                                }
                                None => {
                                    ui.add(
                                        egui::ProgressBar::new(p.done)
                                            .desired_width(90.0)
                                            .show_percentage(),
                                    );
                                }
                            },
                        },
                    );
                });
            });
    }
}
