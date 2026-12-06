//! "Servidor" tab: lobby, channel/social sidebar, call bar, live stage, and member list.

use eframe::egui::{self, Color32, Margin, Rect, RichText, Sense, Stroke, pos2, vec2};

use super::theme::*;
use super::widgets::*;
use super::{App, ServerSideTab, SettingsTab, Tab};
use crate::viewer::Phase;
use crate::voice;

impl App {
    pub(super) fn voice_page(&mut self, ui: &mut egui::Ui) {
        let Some(st) = self.voice.as_ref().map(|v| v.state()) else {
            return self.voice_lobby(ui);
        };
        let Some(info) = st
            .server
            .clone()
            .filter(|_| st.phase == voice::Phase::Live || st.ping_ms.is_some())
        else {
            let msg = match &st.phase {
                voice::Phase::Connecting(m) => m.clone(),
                _ => "Carregando o servidor…".into(),
            };
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.3);
                ui.add(egui::Spinner::new().size(34.0).color(acc()));
                ui.add_space(8.0);
                ui.label(dt(msg, 19.0));
                ui.label(muted(
                    "A conexão vai direto para o PC de quem hospeda, criptografada.",
                    13.0,
                ));
                ui.add_space(10.0);
                if ghost(ui, "Cancelar", 36.0).clicked() {
                    self.leave_voice();
                }
            });
            return;
        };
        if !self.server_code.is_empty() {
            let code = self.server_code.clone();
            self.bookmark_server(&info.name, &code);
        }
        if !info
            .channels
            .iter()
            .any(|c| c.id == self.sel_ch && !c.voice)
        {
            self.sel_ch = info
                .channels
                .iter()
                .find(|c| !c.voice)
                .map(|c| c.id)
                .unwrap_or(0);
        }
        if self.dm.as_ref().is_some_and(|u| st.rel.bl.contains(u)) {
            self.dm = None;
        }
        self.tr = self
            .voice
            .as_ref()
            .map(|v| v.transfers())
            .unwrap_or_default();

        egui::Panel::bottom("call-bar")
            .resizable(false)
            .exact_size(64.0)
            .frame(
                egui::Frame::new()
                    .fill(s1())
                    .stroke(Stroke::new(1.0, line()))
                    .inner_margin(Margin::symmetric(16, 0)),
            )
            .show(ui, |ui| self.call_bar(ui, &st, &info));
        if self.voice.is_none() {
            return;
        }
        egui::Panel::left("channels")
            .resizable(false)
            .exact_size(244.0)
            .frame(
                egui::Frame::new()
                    .fill(s1())
                    .inner_margin(Margin::symmetric(12, 14))
                    .stroke(Stroke::new(1.0, line())),
            )
            .show(ui, |ui| self.channel_list(ui, &st, &info));
        if ui.available_width() > 560.0 {
            egui::Panel::right("members")
                .resizable(false)
                .exact_size(212.0)
                .frame(
                    egui::Frame::new()
                        .fill(s1())
                        .inner_margin(Margin::symmetric(12, 14))
                        .stroke(Stroke::new(1.0, line())),
                )
                .show(ui, |ui| self.member_list(ui, &st));
        }
        if self.stage && (!self.watches.is_empty() || self.stage_mine.is_some()) {
            self.stage_view(ui, &st);
        } else {
            egui::Frame::new()
                .inner_margin(Margin::symmetric(20, 12))
                .show(ui, |ui| self.chat(ui, &st, &info));
        }
        self.server_settings(ui.ctx(), &st);
        self.go_live_window(ui.ctx());
        self.card_window(ui.ctx(), &st);
    }

    fn channel_list(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let name = ui
                .add(
                    egui::Button::new(rich(&format!("{}  \u{E70D}", info.name), 15.5, tx()))
                        .frame(false),
                )
                .on_hover_text("Opções do servidor")
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            egui::Popup::menu(&name).show(|ui| self.server_menu(ui));
            name.context_menu(|ui| self.server_menu(ui));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.community.is_some()
                    && ui
                        .add(egui::Button::new(icon("\u{E713}", 15.0, mut_())).frame(false))
                        .on_hover_text("Configurações do servidor")
                        .clicked()
                {
                    self.show_settings = !self.show_settings;
                }
            });
        });
        let code = self.server_code.clone();
        let label = if self.was_copied(&code) {
            "\u{E73E}  Código copiado"
        } else {
            "\u{E71B}  Convidar amigos"
        };
        if ui
            .add_sized(vec2(ui.available_width(), 32.0), |ui: &mut egui::Ui| {
                ghost(ui, label, 32.0)
            })
            .on_hover_text("Copia o código do servidor. O amigo cola em Servidor → Entrar.")
            .clicked()
        {
            self.copy(ui, &code);
        }
        ui.add_space(6.0);

        // Separate Server Channels from Social (Friends & DMs) so voice channels stay visible.
        let ch_unread: usize = self.unread_ch.values().sum();
        let (threads, requests) = self.dm_threads(st);
        let social_badge: usize =
            self.unread_dm.values().sum::<usize>() + st.rel.inc.len() + requests.len();
        let ch_lbl = if ch_unread > 0 {
            format!("Canais ({ch_unread})")
        } else {
            "Canais".to_string()
        };
        let soc_lbl = if social_badge > 0 {
            format!("Social ({social_badge})")
        } else {
            "Social".to_string()
        };
        let mut side_idx = match self.server_side_tab {
            ServerSideTab::Channels => 0,
            ServerSideTab::Social => 1,
        };
        let prev_side = side_idx;
        segmented(ui, &[ch_lbl.as_str(), soc_lbl.as_str()], &mut side_idx);
        if side_idx != prev_side {
            self.server_side_tab = if side_idx == 0 {
                ServerSideTab::Channels
            } else {
                ServerSideTab::Social
            };
            if self.server_side_tab == ServerSideTab::Social && self.dm.is_none() {
                self.friends = true;
                self.stage = false;
            } else if self.server_side_tab == ServerSideTab::Channels
                && (self.friends || self.dm.is_some())
            {
                self.friends = false;
                self.dm = None;
            }
        }
        ui.add_space(6.0);

        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                match self.server_side_tab {
                    ServerSideTab::Channels => {
                        ui.label(muted("Canais de texto", 12.0).color(dim()));
                        for c in info.channels.iter().filter(|c| !c.voice) {
                            let here = self.sel_ch == c.id && self.dm.is_none() && !self.friends;
                            let u_cnt = self.unread_ch.get(&c.id).copied().unwrap_or(0);
                            let r = channel_row_badge(ui, here, "#", &c.name, u_cnt);
                            if r.clicked() {
                                if self.sel_ch != c.id
                                    || self.dm.is_some()
                                    || self.friends
                                    || self.stage
                                {
                                    self.playing = None;
                                }
                                self.sel_ch = c.id;
                                self.unread_ch.remove(&c.id);
                                (self.dm, self.friends, self.stage) = (None, false, false);
                            }
                            r.context_menu(|ui| self.channel_menu(ui, c, false));
                        }
                        ui.add_space(12.0);
                        ui.label(muted("Canais de voz", 12.0).color(dim()));
                        for c in info.channels.iter().filter(|c| c.voice) {
                            let here = st.voice_ch == Some(c.id);
                            let r =
                                channel_row(ui, here, "\u{E767}", &c.name).on_hover_text(if here {
                                    "Você está aqui"
                                } else {
                                    "Entrar na voz"
                                });
                            if r.clicked()
                                && !here
                                && let Some(v) = &self.voice
                            {
                                v.set_voice(Some(c.id));
                            }
                            r.context_menu(|ui| self.channel_menu(ui, c, here));
                            if here {
                                let muted_me = self.voice.as_ref().is_some_and(|v| {
                                    v.muted.load(std::sync::atomic::Ordering::Relaxed)
                                }) || st.smute.contains(&st.uid);
                                let watching: Option<u32> =
                                    (!self.sessions.is_empty()).then(|| {
                                        self.sessions
                                            .iter()
                                            .map(|s| {
                                                s.hub.peers().iter().filter(|p| p.connected).count()
                                                    as u32
                                            })
                                            .sum()
                                    });
                                let r = voice_member(
                                    ui,
                                    &format!("{} (você)", self.voice_name()),
                                    st.me_speaking,
                                    muted_me,
                                    watching,
                                    false,
                                );
                                if r.clicked() && watching.is_some() {
                                    self.show_mine(0);
                                }
                                r.context_menu(|ui| {
                                    for i in 0..self.sessions.len() {
                                        if ui.button(format!("Ver minha tela {}", i + 1)).clicked()
                                        {
                                            self.show_mine(i);
                                            ui.close();
                                        }
                                    }
                                    if ui.button("Editar perfil").clicked() {
                                        self.open_settings(SettingsTab::Profile);
                                        ui.close();
                                    }
                                });
                            }
                            for m in st.members.iter().filter(|m| m.vc == Some(c.id)) {
                                let silenced = self.cfg.muted_for_me.contains(&m.uid)
                                    || st.rel.bl.contains(&m.uid)
                                    || self.cfg.gains.get(&m.uid) == Some(&0.0);
                                let live = m.stream().map(|_| m.streams.iter().map(|s| s.1).sum());
                                let r = voice_member(
                                    ui,
                                    &m.name,
                                    m.speaking() && !silenced,
                                    m.muted || st.smute.contains(&m.uid),
                                    live,
                                    silenced,
                                );
                                if r.clicked()
                                    && let Some(link) = m.stream()
                                {
                                    self.watch_stream(ui.ctx(), link.to_string());
                                }
                                let m = m.clone();
                                r.context_menu(|ui| {
                                    self.person_menu(ui, st, &m.uid.clone(), Some(&m), false)
                                });
                            }
                        }
                    }
                    ServerSideTab::Social => {
                        let pending = st.rel.inc.len();
                        let label = match pending {
                            0 => "Amigos".to_string(),
                            n => format!("Amigos · {n} pedido{}", if n > 1 { "s" } else { "" }),
                        };
                        if channel_row(
                            ui,
                            self.friends && self.friends_tab != 4,
                            "\u{E716}",
                            &label,
                        )
                        .clicked()
                        {
                            self.friends = true;
                            if self.friends_tab == 4 {
                                self.friends_tab = 0;
                            }
                            self.dm = None;
                            self.stage = false;
                        }
                        if !requests.is_empty() {
                            let sel = self.friends && self.friends_tab == 4;
                            let label = format!("Pedidos de mensagem · {}", requests.len());
                            if channel_row(ui, sel, "\u{E8BD}", &label).clicked() {
                                (self.friends, self.friends_tab, self.dm, self.stage) =
                                    (true, 4, None, false);
                            }
                        }
                        ui.add_space(10.0);
                        ui.label(muted("Mensagens diretas", 12.0).color(dim()));
                        if threads.is_empty() {
                            ui.add_space(4.0);
                            ui.label(
                                muted("Clique em alguém na lista para iniciar uma DM.", 12.0)
                                    .color(dim()),
                            );
                        }
                        for u in threads {
                            let name = st.name_of(&u);
                            let u_cnt = self.unread_dm.get(&u).copied().unwrap_or(0);
                            let r = channel_row_badge(
                                ui,
                                self.dm.as_ref() == Some(&u) && !self.friends,
                                "@",
                                &name,
                                u_cnt,
                            );
                            if r.clicked() {
                                self.open_dm(&u);
                            }
                            let m = st.members.iter().find(|m| m.uid == u).cloned();
                            r.context_menu(|ui| self.person_menu(ui, st, &u, m.as_ref(), false));
                        }
                    }
                }
            });
    }

    /// Our own share `i` in the middle of the server (its preview), without leaving the server.
    pub(super) fn show_mine(&mut self, i: usize) {
        if i < self.sessions.len() {
            self.playing = None;
            self.show_share(i);
            self.stage_mine = Some(i);
            self.stage = true;
            self.friends = false;
        }
    }

    /// Friends' screens (one or many simultaneously in Grid/Focus, or one of ours) in the middle
    /// of the server: a slim bar on top with a "+ Telas" picker, and the player below.
    fn stage_view(&mut self, ui: &mut egui::Ui, st: &voice::State) {
        if let Some(i) = self.stage_mine {
            return self.my_stage(ui, i);
        }
        let server_streams = self.server_live_streams(st);
        let unwatched_count = server_streams
            .iter()
            .filter(|(_, link, _)| !self.watches.iter().any(|w| w.link == *link))
            .count();
        let mut add_links: Vec<String> = Vec::new();
        let mut close_idx: Option<usize> = None;
        let mut open_link_modal = false;

        egui::Panel::top("stage-bar")
            .resizable(false)
            .exact_size(52.0)
            .frame(
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(16, 0))
                    .stroke(Stroke::new(1.0, line())),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    let count = self.watches.len();
                    let any_live = self.watches.iter().any(|s| s.watch.phase() == Phase::Live);
                    let any_conn = self
                        .watches
                        .iter()
                        .any(|s| matches!(s.watch.phase(), Phase::Connecting(_)));
                    let txt = if count <= 1 {
                        let phase = self.focused().map(|s| s.watch.phase());
                        let who = self.focused().and_then(|s| self.stream_name(&s.link));
                        match &phase {
                            Some(Phase::Live) => {
                                live_pill(ui, "AO VIVO");
                                match who {
                                    Some(n) => format!("Tela de {n}"),
                                    None => "Assistindo a tela".to_string(),
                                }
                            }
                            Some(Phase::Ended { title, .. }) => title.clone(),
                            Some(Phase::Connecting(m)) => {
                                ui.spinner();
                                m.clone()
                            }
                            _ => {
                                ui.spinner();
                                "Conectando à tela…".to_string()
                            }
                        }
                    } else {
                        if any_live {
                            live_pill(ui, "AO VIVO");
                        } else if any_conn {
                            ui.spinner();
                        }
                        let names: Vec<String> = self
                            .watches
                            .iter()
                            .enumerate()
                            .map(|(i, s)| self.stream_label(&s.link, i))
                            .collect();
                        format!("{count} telas · {}", names.join(", "))
                    };
                    // Room for the right-side action buttons; the title truncates cleanly if needed.
                    let room = (ui.available_width() - 310.0).max(40.0);
                    ui.allocate_ui(vec2(room, 30.0), |ui| {
                        ui.add(egui::Label::new(dt(txt, 15.0)).truncate());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if count <= 1 {
                            if ghost(ui, "\u{E711}  Parar", 30.0)
                                .on_hover_text("Parar de assistir")
                                .clicked()
                            {
                                self.stop_watch(ui.ctx());
                                self.stage = !self.watches.is_empty();
                            }
                        } else if danger(ui, "\u{E711}  Parar todas", 30.0)
                            .on_hover_text("Parar de assistir todas as telas")
                            .clicked()
                        {
                            self.stop_all_watches(ui.ctx());
                        }
                        if ghost(ui, "\u{E8BD}  Chat", 30.0)
                            .on_hover_text(
                                "Voltar ao chat. As telas continuam abertas: volte pelo banner no topo do chat",
                            )
                            .clicked()
                        {
                            self.stage = false;
                        }
                        let add_lbl = if unwatched_count > 0 {
                            format!("\u{E710}  Telas (+{unwatched_count})")
                        } else {
                            "\u{E710}  Telas".to_string()
                        };
                        let add_btn = ghost(ui, &add_lbl, 30.0)
                            .on_hover_text("Adicionar ou remover telas nesta aba");
                        egui::Popup::menu(&add_btn).show(|ui| {
                            ui.set_min_width(230.0);
                            if !server_streams.is_empty() {
                                ui.label(sb("TELAS NO SERVIDOR", 11.0).color(mut_()));
                                for (label, link, viewers) in &server_streams {
                                    if let Some(idx) =
                                        self.watches.iter().position(|w| w.link == *link)
                                    {
                                        if ui
                                            .button(rich(
                                                &format!("\u{E73E}  {label} (fechar)"),
                                                13.0,
                                                ok(),
                                            ))
                                            .clicked()
                                        {
                                            close_idx = Some(idx);
                                            ui.close();
                                        }
                                    } else if ui
                                        .button(rich(
                                            &format!("\u{E710}  {label} · {viewers} assistindo"),
                                            13.0,
                                            tx(),
                                        ))
                                        .clicked()
                                    {
                                        add_links.push(link.clone());
                                        ui.close();
                                    }
                                }
                                if unwatched_count >= 2 {
                                    ui.separator();
                                    if ui
                                        .button(rich(
                                            &format!(
                                                "\u{E80A}  Assistir todas ao vivo (+{unwatched_count})"
                                            ),
                                            13.0,
                                            acc_hi(),
                                        ))
                                        .clicked()
                                    {
                                        for (_, link, _) in &server_streams {
                                            if !self.watches.iter().any(|w| w.link == *link) {
                                                add_links.push(link.clone());
                                            }
                                        }
                                        ui.close();
                                    }
                                }
                                ui.separator();
                            }
                            if ui
                                .button(rich("\u{E71B}  Adicionar por link…", 13.0, tx()))
                                .clicked()
                            {
                                open_link_modal = true;
                                ui.close();
                            }
                        });
                    });
                });
            });

        if let Some(i) = close_idx {
            self.close_stream(ui.ctx(), i);
        }
        for link in add_links {
            self.watch_stream(ui.ctx(), link);
        }
        if open_link_modal {
            self.open_add_watch();
        }
        if self.watches.is_empty() {
            return;
        }
        egui::Frame::new().fill(Color32::BLACK).show(ui, |ui| {
            let rect = ui.available_rect_before_wrap();
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| self.player(ui));
            ui.allocate_rect(rect, Sense::hover());
        });
    }

    /// Our own share in the middle of the server: what friends see, plus who watches.
    fn my_stage(&mut self, ui: &mut egui::Ui, i: usize) {
        let Some(s) = self.sessions.get(i) else {
            self.stage_mine = None;
            return;
        };
        if !s.preview_on() {
            let c = ui.ctx().clone();
            s.set_preview_repaint(true, std::sync::Arc::new(move || c.request_repaint()));
        }
        let watching = s.hub.connected_count();
        let (size, started, preview) = (s.out_size, s.started, s.preview.clone());
        let mut close = false;
        let mut stop_this = false;
        egui::Panel::top("my-stage-bar")
            .resizable(false)
            .exact_size(52.0)
            .frame(
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(16, 0))
                    .stroke(Stroke::new(1.0, line())),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    live_pill(ui, &format!("AO VIVO  {}", hms(started.elapsed())));
                    let txt = format!("Sua tela {} · {watching} assistindo", i + 1);
                    let room = (ui.available_width() - 330.0).max(40.0);
                    ui.allocate_ui(vec2(room, 30.0), |ui| {
                        ui.add(egui::Label::new(dt(txt, 15.0)).truncate());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if ghost(ui, "\u{E71A}  Parar", 30.0)
                            .on_hover_text("Parar esta transmissão")
                            .clicked()
                        {
                            stop_this = true;
                        }
                        if ghost(ui, "\u{E713}  Gerenciar", 30.0)
                            .on_hover_text("Link, quem pode entrar e quem assiste (aba Transmitir)")
                            .clicked()
                        {
                            self.show_share(i);
                            self.tab = Tab::Share;
                        }
                        if ghost(ui, "\u{E8BD}  Chat", 30.0).clicked() {
                            close = true;
                        }
                    });
                });
            });
        if stop_this {
            self.stop_share(i);
            return;
        }
        if close {
            self.stage_mine = None;
            if let Some(s) = self.sessions.get(i) {
                s.set_preview(false);
            }
            self.stage = false;
            return;
        }
        egui::Frame::new().fill(Color32::BLACK).show(ui, |ui| {
            let rect = ui.available_rect_before_wrap();
            self.self_view
                .paint(ui, crate::video::fit(rect, size.0, size.1), preview);
            ui.allocate_rect(rect, Sense::hover());
        });
    }

    /// The call bar under the server: profile chip, voice status, call buttons, minimized-stream
    /// return pill, volume, quick jump to Audio settings, and leaving the server.
    fn call_bar(&mut self, ui: &mut egui::Ui, st: &voice::State, info: &voice::ServerInfo) {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let Some(v) = self.voice.as_ref() else { return };
        let (mic_off, echo) = (v.muted.load(relaxed), v.echo.load(relaxed));
        let vc_name = st
            .voice_ch
            .and_then(|id| info.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.clone());
        let wide = ui.available_width() > 1120.0;
        let me = v.profile();
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let chip = ui
                .scope(|ui| {
                    ui.set_width(if wide { 160.0 } else { 46.0 });
                    ui.horizontal(|ui| {
                        let f = self.face(ui, &me.name, me.av.as_ref(), 34.0);
                        status_dot(ui, f, &me.st);
                        if wide {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                ui.add(egui::Label::new(sb(&me.name, 13.0)).truncate());
                                ui.label(muted(status_label(&me.st), 11.5));
                            });
                        }
                    });
                })
                .response
                .interact(Sense::click())
                .on_hover_text("Seu perfil em Configurações: nome, foto, bio e status")
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if chip.clicked() {
                self.open_settings(SettingsTab::Profile);
            }
            ui.add_space(6.0);
            ui.allocate_ui(vec2(if wide { 215.0 } else { 150.0 }, 44.0), |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    match &vc_name {
                        Some(name) => {
                            let time = st
                                .voice_since
                                .map(|t| format!(" · {}", hms(t.elapsed())))
                                .unwrap_or_default();
                            ui.add(
                                egui::Label::new(sb(format!("● {name}{time}"), 13.5).color(ok()))
                                    .truncate(),
                            )
                            .on_hover_text("Na voz · tempo nesta chamada");
                            if st.smute.contains(&st.uid) {
                                ui.label(
                                    RichText::new("Mutado no servidor por quem hospeda")
                                        .size(11.5)
                                        .color(warn()),
                                );
                            } else if let Some(e) = &st.mic_error {
                                ui.add(
                                    egui::Label::new(RichText::new(e).size(11.5).color(warn()))
                                        .truncate(),
                                )
                                .on_hover_text(e);
                            } else if echo {
                                ui.label(
                                    RichText::new("Teste: você está se ouvindo")
                                        .size(11.5)
                                        .color(warn()),
                                );
                            } else if let Some(p) = st.ping_ms {
                                ui.add(
                                    egui::Label::new(muted(
                                        format!(
                                            "ping {p} ms · ~{} ms boca-ouvido",
                                            p + voice::PIPELINE_MS
                                        ),
                                        11.5,
                                    ))
                                    .truncate(),
                                )
                                .on_hover_text(
                                    "Estimativa: ping até quem hospeda + captura, frame de 10 ms, \
                                     buffer de 20 ms e saída de áudio.",
                                );
                            }
                        }
                        None => {
                            ui.label(sb("Fora da voz", 13.5).color(mut_()));
                            ui.add(
                                egui::Label::new(muted(
                                    "Clique num canal de voz para entrar",
                                    11.5,
                                ))
                                .truncate(),
                            );
                        }
                    }
                });
            });
            let label = |l: &'static str| wide.then_some(l);
            if call_button(
                ui,
                if mic_off { I_MUTED } else { I_MIC },
                label(if mic_off { "Ligar mic" } else { "Mutar" }),
                mic_off,
            )
            .on_hover_text(if mic_off {
                "Ligar microfone (Ctrl+Shift+M)"
            } else {
                "Mutar microfone (Ctrl+Shift+M)"
            })
            .clicked()
            {
                self.toggle_mute();
            }
            let deaf = self.deaf;
            if call_button(
                ui,
                if deaf { "\u{E74F}" } else { "\u{E7F6}" },
                label(if deaf { "Voltar a ouvir" } else { "Ensurdecer" }),
                deaf,
            )
            .on_hover_text(if deaf {
                "Voltar a ouvir (Ctrl+Shift+D)"
            } else {
                "Ensurdecer: não ouvir ninguém e mutar (Ctrl+Shift+D)"
            })
            .clicked()
            {
                self.toggle_deaf();
            }
            let v = self.voice.as_ref().unwrap();
            if vc_name.is_some() {
                if call_button(ui, "\u{E8D6}", label("Testar voz"), echo)
                    .on_hover_text(
                        "Testar minha voz: você se ouve pelo PC de quem hospeda, com o atraso real",
                    )
                    .clicked()
                {
                    v.echo.store(!echo, relaxed);
                }
                let live = !self.sessions.is_empty();
                if call_button(
                    ui,
                    I_BROADCAST,
                    label(if live {
                        "Minhas telas"
                    } else {
                        "Transmitir tela"
                    }),
                    live,
                )
                .on_hover_text(if live {
                    "Suas telas no ar: ver, parar ou adicionar mais uma"
                } else {
                    "Transmitir a tela para a chamada"
                })
                .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.refresh_sources(&ctx);
                    self.go_live = true;
                }
                let v = self.voice.as_ref().unwrap();
                if call_button(ui, "\u{E778}", label("Sair da voz"), true)
                    .on_hover_text("Sair da voz")
                    .clicked()
                {
                    v.set_voice(None);
                }
            }
            // Persistent minimized-stream return pill when a watch is active while viewing chat/DMs/Friends.
            if !self.stage && !self.watches.is_empty() {
                let txt = if self.watches.len() == 1 {
                    let who = self
                        .focused()
                        .and_then(|s| self.stream_name(&s.link))
                        .unwrap_or_else(|| "tela".into());
                    format!("\u{E768}  Voltar: {who}")
                } else {
                    format!("\u{E768}  Voltar: {} telas", self.watches.len())
                };
                if ui
                    .add(
                        egui::Button::new(rich(&txt, 12.5, ink()))
                            .fill(acc())
                            .min_size(vec2(0.0, 32.0))
                            .corner_radius(4),
                    )
                    .on_hover_text("Voltar para a tela que você está assistindo")
                    .clicked()
                {
                    self.stage = true;
                    self.stage_mine = None;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let leave = if self.community.is_some() {
                    "Fechar meu servidor"
                } else {
                    "Sair do servidor"
                };
                if ui
                    .add(
                        egui::Button::new(icon("\u{E7E8}", 15.0, live_tx()))
                            .frame(false)
                            .min_size(vec2(30.0, 30.0)),
                    )
                    .on_hover_text(leave)
                    .clicked()
                {
                    self.leave_voice();
                    return;
                }
                if ghost(ui, "\u{E713}  Áudio", 32.0)
                    .on_hover_text("Abrir Áudio e voz em Configurações")
                    .clicked()
                {
                    self.open_settings(SettingsTab::Audio);
                }
                ui.spacing_mut().slider_width = if wide { 100.0 } else { 64.0 };
                let r = ui
                    .add(egui::Slider::new(&mut self.cfg.volume, 0.0..=1.0).show_value(false))
                    .on_hover_text("Volume da chamada");
                if r.changed()
                    && !self.deaf
                    && let Some(v) = &self.voice
                {
                    v.set_volume(self.cfg.volume);
                }
                if r.drag_stopped() {
                    self.cfg.save();
                }
                ui.label(icon("\u{E767}", 15.0, mut_()));
            });
        });
    }

    /// A picture (profile photo) when we have it, else the colored initial.
    pub(super) fn face(
        &mut self,
        ui: &mut egui::Ui,
        name: &str,
        av: Option<&crate::files::FileRef>,
        size: f32,
    ) -> Rect {
        let tr = std::mem::take(&mut self.tr);
        // Avatars are small (<= 2 MB) profile pictures; decoded in isolated child process.
        let tex = av.and_then(|f| self.picture(&ui.ctx().clone(), f, &tr, true));
        self.tr = tr;
        let Some(t) = tex else {
            return avatar(ui, name, size);
        };
        let (r, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
        let s = t.size_vec2();
        let (du, dv) = if s.x > s.y {
            ((1.0 - s.y / s.x) / 2.0, 0.0)
        } else {
            (0.0, (1.0 - s.x / s.y) / 2.0)
        };
        egui::Image::new(&t)
            .uv(Rect::from_min_max(pos2(du, dv), pos2(1.0 - du, 1.0 - dv)))
            .corner_radius((size / 2.0) as u8)
            .paint_at(ui, r);
        r
    }

    /// One person in the people list: picture with status light, name, a second line.
    fn person_row(
        &mut self,
        ui: &mut egui::Ui,
        name: &str,
        av: Option<&crate::files::FileRef>,
        st: &str,
        sub: &str,
        stream: Option<&str>,
    ) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
        if resp.hovered() {
            ui.painter().rect_filled(rect.expand(2.0), 4, s2());
        }
        let mut watch = None;
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 9.0;
                let f = self.face(ui, name, av, 32.0);
                status_dot(ui, f, st);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.set_max_width(
                        ui.available_width() - if stream.is_some() { 70.0 } else { 0.0 },
                    );
                    ui.add(
                        egui::Label::new(sb(name, 13.0))
                            .truncate()
                            .selectable(false),
                    );
                    ui.add(
                        egui::Label::new(muted(sub, 11.5))
                            .truncate()
                            .selectable(false),
                    );
                });
                if let Some(link) = stream {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ghost(ui, "Assistir", 28.0).clicked() {
                            watch = Some(link.to_string());
                        }
                    });
                }
            },
        );
        if let Some(link) = watch {
            self.watch_stream(ui.ctx(), link);
        }
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn member_list(&mut self, ui: &mut egui::Ui, st: &voice::State) {
        let blocked = |u: &str| st.rel.bl.iter().any(|b| b == u);
        let online: Vec<&voice::Member> = st
            .members
            .iter()
            .filter(|m| (m.st != "inv" || m.vc.is_some()) && !blocked(&m.uid))
            .collect();
        ui.label(muted(format!("Online · {}", online.len() + 1), 12.0).color(dim()));
        ui.add_space(2.0);
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let me = self.voice.as_ref().map(|v| v.profile()).unwrap_or_default();
                let sub = match (&me.bio, st.voice_ch) {
                    (b, _) if !b.is_empty() => b.clone(),
                    (_, Some(_)) => "na voz".into(),
                    _ => status_label(&me.st).into(),
                };
                let r = self.person_row(
                    ui,
                    &format!("{} (você)", me.name),
                    me.av.as_ref(),
                    &me.st,
                    &sub,
                    None,
                );
                if r.on_hover_text("Editar seu perfil em Configurações")
                    .clicked()
                {
                    self.open_settings(SettingsTab::Profile);
                }
                for m in online {
                    let sub = match (m.stream(), m.vc, m.bio.is_empty()) {
                        (Some(_), _, _) => "transmitindo".to_string(),
                        (None, Some(_), _) => "na voz".to_string(),
                        (_, _, false) => m.bio.clone(),
                        _ => status_label(&m.st).to_string(),
                    };
                    let r = self.person_row(ui, &m.name, m.av.as_ref(), &m.st, &sub, m.stream());
                    if r.clicked() && !m.uid.is_empty() {
                        self.card = Some(m.uid.clone());
                    }
                    r.context_menu(|ui| self.person_menu(ui, st, &m.uid, Some(m), false));
                }
                let away: Vec<&String> = st
                    .rel
                    .fr
                    .iter()
                    .filter(|u| {
                        !st.members
                            .iter()
                            .any(|m| m.uid == **u && (m.st != "inv" || m.vc.is_some()))
                    })
                    .collect();
                if !away.is_empty() {
                    ui.add_space(6.0);
                    ui.label(muted(format!("Amigos offline · {}", away.len()), 12.0).color(dim()));
                }
                for u in away {
                    let name = st.name_of(u);
                    let r = self.person_row(ui, &name, None, "off", "offline", None);
                    if r.clicked() {
                        self.open_dm(u);
                    }
                    r.context_menu(|ui| self.person_menu(ui, st, u, None, false));
                }
            });
    }

    fn voice_lobby(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("page-lobby")
            .auto_shrink(false)
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(36, 30))
                    .show(ui, |ui| {
                        let w = ui.available_width().min(980.0);
                        ui.set_max_width(w);
                        ui.spacing_mut().item_spacing.y = 8.0;
                        ui.label(dt("Servidor", 28.0));
                        ui.add_space(-6.0);
                        ui.label(muted(
                            "Canais de texto e de voz com os amigos. Um de vocês hospeda o servidor no próprio PC.",
                            14.0,
                        ));
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label(muted("Você aparece como", 13.5));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                                    .hint_text("Amigo")
                                    .char_limit(24)
                                    .desired_width(200.0),
                            );
                            if ui
                                .link(RichText::new("Editar perfil e áudio…").size(12.5))
                                .clicked()
                            {
                                self.open_settings(SettingsTab::Profile);
                            }
                        });
                        ui.add_space(10.0);
                        let half = (w / 2.0).floor();
                        let r = egui::Frame::new()
                            .fill(s1())
                            .stroke(Stroke::new(1.0, line()))
                            .corner_radius(6)
                            .show(ui, |ui| {
                                ui.set_width(w);
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    let col = |ui: &mut egui::Ui,
                                               add: &mut dyn FnMut(&mut egui::Ui)| {
                                        ui.allocate_ui_with_layout(
                                            vec2(half, 0.0),
                                            egui::Layout::top_down(egui::Align::Min),
                                            |ui| {
                                                egui::Frame::new()
                                                    .inner_margin(Margin::symmetric(28, 26))
                                                    .show(ui, |ui| {
                                                        ui.set_width(half - 56.0);
                                                        ui.spacing_mut().item_spacing.y = 10.0;
                                                        add(ui)
                                                    });
                                            },
                                        );
                                    };
                                    col(ui, &mut |ui| {
                                        lobby_icon(ui, "\u{E774}");
                                        ui.label(dt("Hospedar meu servidor", 19.0));
                                        ui.add(
                                            egui::Label::new(muted(
                                                "Seu PC guarda os canais e as mensagens. O código de convite não muda de um dia para o outro.",
                                                13.5,
                                            ))
                                            .wrap(),
                                        );
                                        ui.add_space(4.0);
                                        if primary(ui, "\u{E774}  Abrir meu servidor").clicked() {
                                            self.host_voice(ui.ctx());
                                        }
                                    });
                                    col(ui, &mut |ui| {
                                        lobby_icon(ui, "\u{E71B}");
                                        ui.label(dt("Entrar num servidor", 19.0));
                                        ui.label(muted(
                                            "Cole o convite que quem hospeda mandou.",
                                            13.5,
                                        ));
                                        let r = ui.add(
                                            egui::TextEdit::singleline(&mut self.cfg.voice_code)
                                                .hint_text("https://…/servidor.html#s=…&t=…")
                                                .font(egui::TextStyle::Monospace)
                                                .desired_width(f32::INFINITY)
                                                .margin(vec2(12.0, 12.0)),
                                        );
                                        let code = self.cfg.voice_code.trim().to_string();
                                        let enter = r.lost_focus()
                                            && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        let go = ui
                                            .add_enabled_ui(!code.is_empty(), |ui| {
                                                ghost(ui, "\u{E768}  Entrar", 44.0)
                                            })
                                            .inner
                                            .clicked();
                                        if !code.is_empty() && (go || enter) {
                                            self.join_voice(ui.ctx(), &code, None);
                                        }
                                    });
                                });
                            })
                            .response
                            .rect;
                        ui.painter().vline(
                            r.left() + half,
                            r.y_range().shrink(1.0),
                            Stroke::new(1.0, line()),
                        );
                        if !self.cfg.saved_servers.is_empty() {
                            ui.add_space(12.0);
                            ui.label(sb("SALAS SALVAS", 11.5).color(mut_()));
                            let mut join_code: Option<String> = None;
                            let mut remove_idx: Option<usize> = None;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                                for (idx, (name, code)) in
                                    self.cfg.saved_servers.iter().enumerate()
                                {
                                    egui::Frame::new()
                                        .fill(s1())
                                        .stroke(Stroke::new(1.0, line()))
                                        .corner_radius(6)
                                        .inner_margin(Margin::symmetric(12, 8))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 8.0;
                                                ui.label(sb(name, 13.5));
                                                if ghost(ui, "Entrar", 28.0).clicked() {
                                                    join_code = Some(code.clone());
                                                }
                                                if ui
                                                    .add(
                                                        egui::Button::new(muted("×", 14.0))
                                                            .frame(false)
                                                            .min_size(vec2(22.0, 24.0)),
                                                    )
                                                    .on_hover_text("Remover dos salvos")
                                                    .clicked()
                                                {
                                                    remove_idx = Some(idx);
                                                }
                                            });
                                        });
                                }
                            });
                            if let Some(i) = remove_idx {
                                self.cfg.saved_servers.remove(i);
                                self.cfg.save();
                            }
                            if let Some(code) = join_code {
                                self.cfg.voice_code = code.clone();
                                self.join_voice(ui.ctx(), &code, None);
                            }
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            facts_row(
                                ui,
                                &[
                                    (I_LOCK, "Criptografado", "sem empresa no meio"),
                                    (I_BOLT, "Atraso mínimo", "voz em pacotes de 10 ms"),
                                    (I_MIC, "Voz em alta", "Opus 64 kbps"),
                                ],
                            );
                        });
                    });
            });
    }
}
