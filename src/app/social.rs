//! Social features inside "Servidor": Friends page, DM thread sorting, person menu, and profile card.

use eframe::egui::{self, RichText};
use std::time::Instant;

use super::theme::*;
use super::widgets::*;
use super::{App, ServerSideTab, Tab};
use crate::voice;

impl App {
    /// DM threads (other person's id), most recent first, and the requests among them.
    pub(super) fn dm_threads(&self, st: &voice::State) -> (Vec<String>, Vec<String>) {
        let mut seen: Vec<String> = vec![];
        for l in st.dms.iter().rev() {
            let u = l.peer(&st.uid).to_string();
            if !seen.contains(&u) && !st.rel.bl.contains(&u) {
                seen.push(u);
            }
        }
        if let Some(u) = self.dm.as_ref().filter(|u| !seen.contains(u)) {
            seen.insert(0, u.clone());
        }
        let request = |u: &String| {
            self.cfg.dm_requests
                && !st.rel.fr.contains(u)
                && !self.cfg.dm_ok.contains(u)
                && !st.dms.iter().any(|l| l.uid == st.uid && l.to == *u)
                && self.dm.as_ref() != Some(u)
        };
        let (requests, threads) = seen.into_iter().partition(request);
        (threads, requests)
    }

    pub(super) fn open_dm(&mut self, uid: &str) {
        if self.dm.as_deref() != Some(uid) {
            self.playing = None;
        }
        self.unread_dm.remove(uid);
        self.card = None;
        self.dm = Some(uid.to_string());
        self.server_side_tab = ServerSideTab::Social;
        (self.friends, self.stage, self.editing) = (false, false, None);
        self.tab = Tab::Voice;
    }

    /// Someone's menu (right click on them anywhere, or inside `card_window` when `in_card`).
    pub(super) fn person_menu(
        &mut self,
        ui: &mut egui::Ui,
        st: &voice::State,
        uid: &str,
        m: Option<&voice::Member>,
        in_card: bool,
    ) {
        ui.set_min_width(220.0);
        let name = m.map(|m| m.name.clone()).unwrap_or_else(|| st.name_of(uid));
        if !in_card {
            ui.label(sb(&name, 14.0));
        }
        if let Some(m) = m {
            if !in_card {
                ui.label(muted(status_label(&m.st), 11.5).color(status_color(&m.st)));
            }
            if !m.bio.is_empty() {
                ui.add(egui::Label::new(muted(&m.bio, 12.0)).wrap());
            }
            for (k, (link, n)) in m.streams.iter().enumerate() {
                let t = format!("{I_BROADCAST}  Assistir a tela {} · {n} assistindo", k + 1);
                if ui.add(egui::Button::new(rich(&t, 13.0, tx()))).clicked() {
                    self.watch_stream(ui.ctx(), link.clone());
                    if in_card {
                        self.card = None;
                    } else {
                        ui.close();
                    }
                }
            }
        }
        if !crate::community::is_uid(uid) || uid == st.uid {
            if m.is_some() {
                ui.label(muted(
                    "App antigo: atualize para ter perfil e mensagens diretas.",
                    11.5,
                ));
            }
            return;
        }
        ui.separator();
        if !in_card && ui.button(gl("\u{E8BD}  Ver perfil").into_owned()).clicked() {
            self.card = Some(uid.to_string());
            ui.close();
        }
        let blocked = st.rel.bl.iter().any(|b| b == uid);
        if !blocked && ui.button("Mensagem direta").clicked() {
            self.open_dm(uid);
            if !in_card {
                ui.close();
            }
        }
        let (fr, inc, out) = (
            st.rel.fr.iter().any(|x| x == uid),
            st.rel.inc.iter().any(|x| x == uid),
            st.rel.out.iter().any(|x| x == uid),
        );
        if !blocked {
            let (label, a) = match (fr, inc, out) {
                (true, _, _) => ("Desfazer amizade", "remove"),
                (_, true, _) => ("Aceitar pedido de amizade", "accept"),
                (_, _, true) => ("Cancelar pedido de amizade", "remove"),
                _ => ("Adicionar amigo", "add"),
            };
            if ui.button(label).clicked() {
                self.voice.as_ref().unwrap().friend(a, uid);
                if in_card {
                    self.card = None;
                } else {
                    ui.close();
                }
            }
        }
        if m.is_some_and(|m| m.vc.is_some()) || self.cfg.gains.contains_key(uid) {
            ui.separator();
            ui.label(muted("Volume na chamada (só para você)", 11.5));
            let mut g = self.cfg.gains.get(uid).copied().unwrap_or(1.0);
            let r = ui.add(
                egui::Slider::new(&mut g, 0.0..=2.0)
                    .custom_formatter(|x, _| format!("{:.0}%", x * 100.0)),
            );
            if r.changed() {
                if (g - 1.0).abs() < 0.02 {
                    self.cfg.gains.remove(uid);
                } else {
                    self.cfg.gains.insert(uid.to_string(), g);
                }
            }
            if r.drag_stopped() {
                self.cfg.save();
            }
        }
        let mut mine = self.cfg.muted_for_me.iter().any(|x| x == uid);
        if ui.checkbox(&mut mine, "Mutar para mim").changed() {
            self.cfg.muted_for_me.retain(|x| x != uid);
            if mine {
                self.cfg.muted_for_me.push(uid.to_string());
            }
            self.cfg.save();
        }
        if st.owner == st.uid && !st.owner.is_empty() {
            let mut on = st.smute.iter().any(|x| x == uid);
            if ui
                .checkbox(&mut on, "Mutar no servidor")
                .on_hover_text("Ninguém ouve essa pessoa até você desmutar")
                .changed()
            {
                self.voice.as_ref().unwrap().server_mute(uid, on);
            }
            if ui
                .button(RichText::new("Expulsar do servidor").color(warn()))
                .on_hover_text(
                    "Desconecta essa pessoa agora (ela pode entrar de novo com o convite)",
                )
                .clicked()
            {
                self.voice.as_ref().unwrap().kick(uid);
                if in_card {
                    self.card = None;
                } else {
                    ui.close();
                }
            }
            let is_banned = st.banned.iter().any(|x| x == uid);
            if ui
                .button(
                    RichText::new(if is_banned {
                        "Desbanir do servidor"
                    } else {
                        "Banir do servidor"
                    })
                    .color(live()),
                )
                .on_hover_text("Expulsa e impede de entrar novamente até você desbanir")
                .clicked()
            {
                self.voice.as_ref().unwrap().ban(uid, !is_banned);
                if in_card {
                    self.card = None;
                } else {
                    ui.close();
                }
            }
        }
        ui.separator();
        let label = if blocked { "Desbloquear" } else { "Bloquear" };
        if ui
            .button(RichText::new(label).color(if blocked { tx() } else { live() }))
            .on_hover_text(
                "Bloqueado: some do chat, não te manda mensagens nem pedidos, e você não ouve a voz",
            )
            .clicked()
        {
            self.voice
                .as_ref()
                .unwrap()
                .friend(if blocked { "unblock" } else { "block" }, uid);
            if !blocked && self.dm.as_deref() == Some(uid) {
                self.dm = None;
            }
            if in_card {
                self.card = None;
            } else {
                ui.close();
            }
        }
        if ui.button("Copiar ID").clicked() {
            ui.ctx().copy_text(uid.to_string());
            if !in_card {
                ui.close();
            }
        }
    }

    /// Friends: online, all, pending requests, blocked, DM requests; add someone by id.
    pub(super) fn friends_page(&mut self, ui: &mut egui::Ui, st: &voice::State) {
        let Some(v) = self.voice.as_ref() else { return };
        ui.horizontal(|ui| {
            ui.label(icon("\u{E716}", 18.0, dim()));
            ui.label(dt("Amigos", 16.5));
        });
        ui.separator();
        let (_, requests) = self.dm_threads(st);
        let labels = [
            "Online".to_string(),
            "Todos".to_string(),
            format!("Pendentes ({})", st.rel.inc.len() + st.rel.out.len()),
            format!("Bloqueados ({})", st.rel.bl.len()),
            format!("Pedidos de mensagem ({})", requests.len()),
        ];
        let labels: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
        segmented(ui, &labels, &mut self.friends_tab);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(muted("Adicionar pelo ID", 13.0));
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.friend_code)
                    .hint_text("ex.: 3fa9c01b77d2")
                    .char_limit(12)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(150.0),
            );
            let code = self.friend_code.trim().to_lowercase();
            let ok = crate::community::is_uid(&code) && code != st.uid;
            let go = ui
                .add_enabled_ui(ok, |ui| ghost(ui, "Enviar pedido", 30.0))
                .inner
                .clicked()
                || (ok && r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if go {
                v.friend("add", &code);
                self.friend_code.clear();
                self.toasts
                    .push(("Pedido de amizade enviado".into(), Instant::now()));
            }
            ui.label(muted(format!("Seu ID: {}", st.uid), 12.0));
            if ui.small_button("Copiar").clicked() {
                ui.ctx().copy_text(st.uid.clone());
            }
        });
        ui.add_space(6.0);
        let online = |u: &str| {
            st.members
                .iter()
                .find(|m| m.uid == u && m.st != "inv")
                .cloned()
        };
        type FriendRow<'a> = (String, String, Vec<(&'a str, &'a str)>);
        let rows: Vec<FriendRow<'_>> = match self.friends_tab {
            0 | 1 => st
                .rel
                .fr
                .iter()
                .filter(|u| self.friends_tab == 1 || online(u).is_some())
                .map(|u| {
                    let sub = online(u)
                        .map(|m| status_label(&m.st).to_string())
                        .unwrap_or("offline".into());
                    (
                        u.clone(),
                        sub,
                        vec![("Mensagem", "dm"), ("Desfazer amizade", "remove")],
                    )
                })
                .collect(),
            2 => st
                .rel
                .inc
                .iter()
                .map(|u| {
                    (
                        u.clone(),
                        "quer ser seu amigo".to_string(),
                        vec![("Aceitar", "accept"), ("Recusar", "decline")],
                    )
                })
                .chain(st.rel.out.iter().map(|u| {
                    (
                        u.clone(),
                        "pedido enviado".to_string(),
                        vec![("Cancelar", "remove")],
                    )
                }))
                .collect(),
            3 => st
                .rel
                .bl
                .iter()
                .map(|u| {
                    (
                        u.clone(),
                        "bloqueado".to_string(),
                        vec![("Desbloquear", "unblock")],
                    )
                })
                .collect(),
            _ => requests
                .iter()
                .map(|u| {
                    (
                        u.clone(),
                        "quer conversar".to_string(),
                        vec![
                            ("Ver mensagem", "dm"),
                            ("Aceitar", "ok"),
                            ("Bloquear", "block"),
                        ],
                    )
                })
                .collect(),
        };
        if rows.is_empty() {
            ui.add_space(20.0);
            ui.label(muted(
                match self.friends_tab {
                    0 => "Nenhum amigo online agora.",
                    1 => "Nenhum amigo ainda. Clique com o botão direito em alguém e escolha \"Adicionar amigo\", ou use o ID.",
                    2 => "Nenhum pedido pendente.",
                    3 => "Ninguém bloqueado.",
                    _ => "Nenhum pedido de mensagem.",
                },
                13.5,
            ));
        }
        let mut act: Option<(String, &str)> = None;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                for (u, sub, buttons) in &rows {
                    let m = online(u);
                    let name = st.name_of(u);
                    ui.horizontal(|ui| {
                        let f = self.face(ui, &name, m.as_ref().and_then(|m| m.av.as_ref()), 34.0);
                        status_dot(ui, f, m.as_ref().map(|m| m.st.as_str()).unwrap_or("off"));
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.label(sb(&name, 13.5));
                            ui.label(muted(sub, 11.5));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            for (label, a) in buttons.iter().rev() {
                                if ghost(ui, label, 28.0).clicked() {
                                    act = Some((u.clone(), a));
                                }
                            }
                        });
                    });
                    ui.separator();
                }
            });
        match act {
            Some((u, "dm")) => self.open_dm(&u),
            Some((u, "ok")) => {
                self.cfg.dm_ok.push(u.clone());
                self.cfg.save();
                self.open_dm(&u);
            }
            Some((u, a)) => {
                if let Some(v) = &self.voice {
                    v.friend(a, &u);
                }
            }
            None => {}
        }
    }

    /// Someone's profile card dialog.
    pub(super) fn card_window(&mut self, ctx: &egui::Context, st: &voice::State) {
        let Some(uid) = self.card.clone() else { return };
        let m = st.members.iter().find(|m| m.uid == uid).cloned();
        let name = m
            .as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| st.name_of(&uid));
        let mut open = true;
        dialog(ctx, &name, &mut open, 380.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let f = self.face(ui, &name, m.as_ref().and_then(|m| m.av.as_ref()), 64.0);
                let s = m
                    .as_ref()
                    .map(|m| m.st.as_str())
                    .filter(|s| *s != "inv")
                    .unwrap_or("off");
                status_dot(ui, f, s);
                ui.vertical(|ui| {
                    ui.label(sb(&name, 16.0));
                    ui.label(muted(status_label(s), 12.0).color(status_color(s)));
                    ui.label(muted(format!("ID {uid}"), 11.0).color(dim()));
                });
            });
            ui.separator();
            self.person_menu(ui, st, &uid, m.as_ref(), true);
        });
        if !open {
            self.card = None;
        }
    }
}
