//! Server modals & context menus:
//! - Tabbed "Configurações do servidor" modal (Geral | Canais | Moderação | Importar do Discord)
//! - "Transmitir na chamada" dialog with inline quality preset selector
//! - Server & channel context menus (cleaned of duplicate global toggles)

use eframe::egui::{self, FontFamily, RichText};
use std::sync::mpsc::channel;

use super::theme::*;
use super::widgets::*;
use super::{App, ServerSettingsTab, SettingsTab, Tab};
use crate::pipeline::Preset;
use crate::sounds::Sound;
use crate::voice;

impl App {
    /// "Transmitir na chamada": pick source, audio, AND quality preset right here, then go live.
    pub(super) fn go_live_window(&mut self, ctx: &egui::Context) {
        if !self.go_live {
            return;
        }
        let mut open = true;
        let mut start = false;
        let (mut view, mut stop) = (None, None);
        dialog(ctx, "Transmitir na chamada", &mut open, 520.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(muted(
                "Quem está na voz vê \"AO VIVO\" no seu nome e assiste com um clique. Dá para ter várias telas no ar.",
                13.0,
            ));
            if !self.sessions.is_empty() {
                ui.label(dt("No ar agora", 13.0).color(mut_()));
                for (i, s) in self.sessions.iter().enumerate() {
                    let n = s.hub.peers().iter().filter(|p| p.connected).count();
                    ui.horizontal(|ui| {
                        live_pill(ui, &hms(s.started.elapsed()));
                        ui.label(sb(
                            format!(
                                "Tela {} · {}×{} · {n} assistindo",
                                i + 1,
                                s.out_size.0,
                                s.out_size.1
                            ),
                            13.0,
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ghost(ui, "Parar", 28.0).clicked() {
                                stop = Some(i);
                            }
                            if ghost(ui, "Ver", 28.0)
                                .on_hover_text("Ver aqui no servidor")
                                .clicked()
                            {
                                view = Some(i);
                            }
                        });
                    });
                }
                ui.separator();
                ui.label(dt("Mais uma tela", 13.0).color(mut_()));
            } else {
                ui.label(dt("O que mostrar", 13.0).color(mut_()));
            }
            self.source_list(ui, "go-live");
            ui.add_space(4.0);
            ui.label(dt("Áudio", 13.0).color(mut_()));
            self.audio_picker(ui);
            ui.label(muted(
                "O áudio vai sem a própria chamada: ninguém ouve a própria voz de volta.",
                12.5,
            ));
            ui.add_space(4.0);
            ui.label(dt("Qualidade", 13.0).color(mut_()));
            let labels: Vec<&str> = Preset::ALL.iter().map(|(n, _)| *n).collect();
            let prev_preset = self.cfg.preset;
            segmented(ui, &labels, &mut self.cfg.preset);
            if self.cfg.preset != prev_preset {
                self.cfg.save();
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let p = self.preset();
                ui.label(muted(
                    format!(
                        "{}p{} · {:.1} Mbps",
                        p.height,
                        p.fps,
                        p.kbps as f32 / 1000.0
                    ),
                    12.5,
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    start = primary(ui, "\u{E93E}  Transmitir").clicked();
                });
            });
        });
        if let Some(i) = stop {
            self.stop_share(i);
        }
        if let Some(i) = view {
            self.show_mine(i);
            open = false;
        }
        if start {
            self.cfg.save();
            self.start();
            self.tab = Tab::Voice;
            open = false;
        }
        self.go_live = open;
    }

    /// Click or right click on the server name.
    pub(super) fn server_menu(&mut self, ui: &mut egui::Ui) {
        if ui
            .add(egui::Button::new(rich(
                "\u{E8C8}  Convidar amigos (copiar código)",
                13.0,
                tx(),
            )))
            .clicked()
        {
            let code = self.server_code.clone();
            self.copy(ui, &code);
            ui.close();
        }
        if self.community.is_some()
            && ui
                .add(egui::Button::new(rich(
                    "\u{E713}  Configurações do servidor",
                    13.0,
                    tx(),
                )))
                .clicked()
        {
            self.show_settings = true;
            ui.close();
        }
        if ui
            .add(egui::Button::new(rich(
                "\u{E713}  Configurações do app (perfil, áudio, privacidade)",
                13.0,
                tx(),
            )))
            .clicked()
        {
            self.open_settings(SettingsTab::Profile);
            ui.close();
        }
        let v = self.voice.as_ref();
        let muted_now = v.is_some_and(|v| v.muted.load(std::sync::atomic::Ordering::Relaxed));
        if ui
            .button(if muted_now {
                "Ligar microfone"
            } else {
                "Mutar microfone"
            })
            .clicked()
        {
            if let Some(v) = v {
                v.muted
                    .store(!muted_now, std::sync::atomic::Ordering::Relaxed);
            }
            self.sound(if muted_now {
                Sound::Unmute
            } else {
                Sound::Mute
            });
            ui.close();
        }
        ui.separator();
        let leave = if self.community.is_some() {
            "Fechar meu servidor"
        } else {
            "Sair do servidor"
        };
        if ui.button(RichText::new(leave).color(live())).clicked() {
            self.leave_voice();
            ui.close();
        }
    }

    /// Right click on a channel: join/leave voice; the host can also delete it.
    pub(super) fn channel_menu(
        &mut self,
        ui: &mut egui::Ui,
        c: &crate::community::Channel,
        here: bool,
    ) {
        if c.voice {
            let (label, to) = if here {
                ("Sair da voz", None)
            } else {
                ("Entrar na voz", Some(c.id))
            };
            if ui.button(label).clicked() {
                if let Some(v) = &self.voice {
                    v.set_voice(to);
                }
                ui.close();
            }
        } else if ui.button("Abrir canal").clicked() {
            self.sel_ch = c.id;
            ui.close();
        }
        let Some(com) = self.community.clone() else {
            return;
        };
        ui.separator();
        let confirm = self.confirm_delete == Some(c.id);
        let label = if confirm {
            "Confirmar: apagar canal e mensagens"
        } else {
            "Excluir canal"
        };
        if ui.button(RichText::new(label).color(live())).clicked() {
            if confirm {
                let mut cm = com.lock().unwrap();
                cm.remove_channel(c.id);
                cm.save();
                self.confirm_delete = None;
                ui.close();
            } else {
                self.confirm_delete = Some(c.id);
            }
        }
    }

    /// Host only: tabbed modal separating Geral, Canais, Moderação, and Importar do Discord.
    pub(super) fn server_settings(&mut self, ctx: &egui::Context, st: &voice::State) {
        let Some(com) = self.community.clone() else {
            return;
        };
        let mut open = self.show_settings;
        let mut rotate = false;
        let mut unban: Option<String> = None;
        let mut unmute: Option<String> = None;
        dialog(ctx, "Configurações do servidor", &mut open, 520.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            let mut tab_idx = match self.server_settings_tab {
                ServerSettingsTab::General => 0,
                ServerSettingsTab::Channels => 1,
                ServerSettingsTab::Moderation => 2,
                ServerSettingsTab::Discord => 3,
            };
            segmented(
                ui,
                &["Geral", "Canais", "Moderação", "Discord"],
                &mut tab_idx,
            );
            self.server_settings_tab = match tab_idx {
                0 => ServerSettingsTab::General,
                1 => ServerSettingsTab::Channels,
                2 => ServerSettingsTab::Moderation,
                _ => ServerSettingsTab::Discord,
            };
            ui.separator();

            match self.server_settings_tab {
                ServerSettingsTab::General => {
                    ui.label(sb("Nome do servidor", 13.5));
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.edit_name)
                                .char_limit(24)
                                .desired_width(280.0),
                        );
                        if ghost(ui, "Salvar", 30.0).clicked() {
                            let n = crate::community::clean(&self.edit_name, 24);
                            if !n.is_empty() {
                                let mut c = com.lock().unwrap();
                                c.name = n;
                                c.save();
                            }
                        }
                    });
                    ui.separator();
                    ui.label(sb("Convite do servidor", 13.5));
                    ui.label(muted(
                        "Convite vazou ou quer revogar o acesso de alguém expulso? Gere um novo convite (invalida o anterior e troca a chave E2E).",
                        12.5,
                    ));
                    ui.horizontal(|ui| {
                        let code = self.server_code.clone();
                        let lbl = if self.was_copied(&code) {
                            "\u{E73E}  Copiado"
                        } else {
                            "\u{E8C8}  Copiar convite atual"
                        };
                        if ghost(ui, lbl, 32.0).clicked() {
                            self.copy(ui, &code);
                        }
                        if danger(ui, "Gerar novo convite", 32.0).clicked() {
                            rotate = true;
                        }
                    });
                }
                ServerSettingsTab::Channels => {
                    ui.label(sb("Canais existentes", 13.5));
                    let channels = com.lock().unwrap().channels.clone();
                    for c in &channels {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(if c.voice { gl("\u{E767}") } else { "#".into() })
                                    .family(if c.voice {
                                        icons()
                                    } else {
                                        FontFamily::Proportional
                                    })
                                    .color(dim()),
                            );
                            ui.label(&c.name);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let confirm = self.confirm_delete == Some(c.id);
                                    let label = if confirm {
                                        "Apagar canal e mensagens?"
                                    } else {
                                        "Excluir"
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(label).size(12.0).color(live()),
                                            )
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        if confirm {
                                            let mut cm = com.lock().unwrap();
                                            cm.remove_channel(c.id);
                                            cm.save();
                                            self.confirm_delete = None;
                                        } else {
                                            self.confirm_delete = Some(c.id);
                                        }
                                    }
                                },
                            );
                        });
                    }
                    ui.separator();
                    ui.label(sb("Novo canal", 13.5));
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_channel)
                                .hint_text("novo-canal")
                                .char_limit(24)
                                .desired_width(200.0),
                        );
                        ui.checkbox(&mut self.new_channel_voice, "de voz");
                        if ghost(ui, "Criar", 30.0).clicked() {
                            let mut c = com.lock().unwrap();
                            if c.add_channel(&self.new_channel, self.new_channel_voice)
                                .is_some()
                            {
                                c.save();
                                self.new_channel.clear();
                            }
                        }
                    });
                }
                ServerSettingsTab::Moderation => {
                    let (banned, names) = {
                        let c = com.lock().unwrap();
                        (c.banned.clone(), c.names.clone())
                    };
                    ui.label(sb(format!("Banidos ({})", banned.len()), 13.5));
                    if banned.is_empty() {
                        ui.label(muted("Ninguém banido neste servidor.", 12.5));
                    } else {
                        for u in banned {
                            ui.horizontal(|ui| {
                                let n = names.get(&u).cloned().unwrap_or_else(|| format!("#{u}"));
                                ui.label(format!("{n} ({u})"));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ghost(ui, "Desbanir", 26.0).clicked() {
                                            unban = Some(u.clone());
                                        }
                                    },
                                );
                            });
                        }
                    }
                    ui.separator();
                    ui.label(sb(format!("Mutados no servidor ({})", st.smute.len()), 13.5));
                    if st.smute.is_empty() {
                        ui.label(muted("Ninguém mutado no servidor.", 12.5));
                    } else {
                        for u in &st.smute {
                            ui.horizontal(|ui| {
                                let n = st.name_of(u);
                                ui.label(format!("{n} ({u})"));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ghost(ui, "Desmutar", 26.0).clicked() {
                                            unmute = Some(u.clone());
                                        }
                                    },
                                );
                            });
                        }
                    }
                }
                ServerSettingsTab::Discord => {
                    ui.label(sb("Trazer canais, mensagens e anexos do Discord", 13.5));
                    ui.label(muted(
                        "Copia os canais, as últimas 1000 mensagens de cada canal de texto e baixa os anexos (até 25 MB cada) criptografados para o seu PC, já que os links do Discord expiram.",
                        12.5,
                    ));
                    ui.label(muted(
                        "1. Em discord.com/developers/applications crie um app → Bot → Reset Token e copie.\n\
                         2. Ainda em Bot, ligue \"Message Content Intent\".\n\
                         3. Em OAuth2 → URL Generator marque bot + View Channels + Read Message History, abra o link e adicione ao seu servidor.\n\
                         4. No Discord: botão direito no servidor → Copiar ID (ative o Modo Desenvolvedor).",
                        12.0,
                    ));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.dc_token)
                            .password(true)
                            .hint_text("Token do bot (não fica salvo)")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.dc_guild)
                            .hint_text("ID do servidor do Discord")
                            .desired_width(f32::INFINITY),
                    );
                    let busy = self.import_rx.is_some();
                    if ui
                        .add_enabled_ui(!busy, |ui| primary(ui, "Importar do Discord"))
                        .inner
                        .clicked()
                    {
                        let (tx, rx) = channel();
                        let (token, guild, com, status, c) = (
                            std::mem::take(&mut self.dc_token),
                            self.dc_guild.clone(),
                            com.clone(),
                            self.import_status.clone(),
                            ui.ctx().clone(),
                        );
                        std::thread::spawn(move || {
                            let set = |s: String| {
                                *status.lock().unwrap() = s;
                                c.request_repaint();
                            };
                            let key = crate::voice_host::room_key(&com.lock().unwrap().token);
                            let r = crate::discord::import(&token, &guild, &com, &key, &set)
                                .inspect(|_| com.lock().unwrap().save())
                                .map(|d| {
                                    let mut s = format!(
                                        "Pronto: {} canais, {} mensagens e {} anexos importados.",
                                        d.channels, d.msgs, d.files
                                    );
                                    if !d.skipped.is_empty() {
                                        s += &format!(
                                            " Ficaram de fora: {}.",
                                            d.skipped.join(", ")
                                        );
                                    }
                                    s
                                })
                                .map_err(|e| format!("{e:#}"));
                            let _ = tx.send(r);
                            c.request_repaint();
                        });
                        self.import_rx = Some(rx);
                    }
                    let status = self.import_status.lock().unwrap().clone();
                    if !status.is_empty() {
                        ui.label(
                            RichText::new(status)
                                .size(12.5)
                                .color(if busy { mut_() } else { acc_hi() }),
                        );
                    }
                }
            }
        });
        self.show_settings = open;
        if let Some(u) = unban {
            if let Some(v) = &self.voice {
                v.ban(&u, false);
            } else {
                let mut c = com.lock().unwrap();
                c.banned.retain(|x| x != &u);
                c.save();
            }
        }
        if let Some(u) = unmute
            && let Some(v) = &self.voice
        {
            v.server_mute(&u, false);
        }
        if rotate {
            self.rotate_server_invite(ctx);
        }
    }
}
