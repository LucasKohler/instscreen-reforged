//! "Configurações" top-level tab: centralizes global user preferences in four clear sub-tabs:
//! 1. Perfil & Privacidade
//! 2. Áudio & Voz
//! 3. Transmissão & Replay
//! 4. Atalhos & Rede

use eframe::egui::{self, Margin, Rect, RichText, Sense, Stroke, vec2};
use std::time::{Duration, Instant};

use super::theme::*;
use super::widgets::*;
use super::{App, PickPurpose, SettingsTab, Tab};
use crate::voice;

impl App {
    pub(super) fn settings_page(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("settings-nav")
            .resizable(false)
            .exact_size(236.0)
            .frame(
                egui::Frame::new()
                    .fill(s1())
                    .inner_margin(Margin::symmetric(12, 16))
                    .stroke(Stroke::new(1.0, line())),
            )
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.label(dt("Configurações", 16.5));
                ui.label(muted("Preferências globais do app", 12.0));
                ui.add_space(10.0);

                let items = [
                    (SettingsTab::Profile, "\u{E77B}", "Perfil e privacidade"),
                    (SettingsTab::Audio, "\u{E767}", "Áudio e voz"),
                    (SettingsTab::Stream, I_BROADCAST, "Transmissão e replay"),
                    (SettingsTab::ShortcutsNet, "\u{E774}", "Atalhos e rede"),
                ];
                for (sub, glyph, label) in items {
                    if channel_row(ui, self.settings_tab == sub, glyph, label).clicked() {
                        self.open_settings(sub);
                    }
                }

                if self.voice.is_some() {
                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(6.0);
                    if ui
                        .add_sized(vec2(ui.available_width(), 34.0), |ui: &mut egui::Ui| {
                            ghost(ui, "\u{E72B}  Voltar ao Servidor", 34.0)
                        })
                        .clicked()
                    {
                        self.tab = Tab::Voice;
                    }
                }
            });

        egui::ScrollArea::vertical()
            .id_salt("settings-body")
            .auto_shrink(false)
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(32, 24))
                    .show(ui, |ui| {
                        let w = ui.available_width().min(680.0);
                        ui.set_max_width(w);
                        ui.spacing_mut().item_spacing.y = 14.0;
                        match self.settings_tab {
                            SettingsTab::Profile => self.settings_profile(ui),
                            SettingsTab::Audio => self.settings_audio(ui),
                            SettingsTab::Stream => self.settings_stream(ui),
                            SettingsTab::ShortcutsNet => self.settings_shortcuts_net(ui),
                        }
                    });
            });
    }

    fn settings_profile(&mut self, ui: &mut egui::Ui) {
        ui.label(dt("Perfil e privacidade", 22.0));
        ui.label(muted(
            "Como você aparece nos servidores e transmissões, e o que o app carrega sozinho.",
            13.0,
        ));
        ui.separator();

        let uid = crate::community::uid(&self.cfg.auth);
        let current_av = self.voice.as_ref().and_then(|v| v.profile().av);
        let display_name = self.voice_name();
        let st_code = self.cfg.status.clone();

        ui.horizontal(|ui| {
            let f = self.face(ui, &display_name, current_av.as_ref(), 68.0);
            status_dot(ui, f, &st_code);
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    let pick_clicked = ghost(ui, "\u{EB9F}  Trocar foto", 32.0)
                        .on_hover_text("PNG, JPG, GIF ou WebP de até 2 MB")
                        .clicked();
                    if let Some(path) = self.pick_file_nb(PickPurpose::Avatar, pick_clicked) {
                        let ok = ["png", "jpg", "jpeg", "gif", "bmp", "webp"]
                            .iter()
                            .any(|e| path.extension().is_some_and(|x| x.eq_ignore_ascii_case(e)));
                        if ok {
                            self.cfg.avatar = path.display().to_string();
                            self.cfg.save();
                            if let Some(v) = &self.voice {
                                v.set_avatar(path);
                            }
                            self.toasts
                                .push(("Foto de perfil atualizada.".into(), Instant::now()));
                        } else {
                            self.toasts.push((
                                "Escolha uma imagem (PNG, JPG, GIF ou WebP).".into(),
                                Instant::now(),
                            ));
                        }
                    }
                    if (!self.cfg.avatar.is_empty() || current_av.is_some())
                        && ghost(ui, "Remover foto", 32.0).clicked()
                    {
                        self.cfg.avatar.clear();
                        self.cfg.save();
                        if let Some(v) = &self.voice {
                            let cur = v.profile();
                            v.set_profile(voice::Profile { av: None, ..cur });
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(muted(format!("Seu ID: {uid}"), 12.0));
                    let lbl = if self.was_copied(&uid) {
                        "Copiado"
                    } else {
                        "Copiar ID"
                    };
                    if ui.small_button(lbl).clicked() {
                        self.copy(ui, &uid);
                    }
                });
            });
        });

        let mut profile_dirty = false;
        ui.label(sb("Nome", 13.0));
        let name_r = ui.add(
            egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                .hint_text("Amigo")
                .char_limit(24)
                .desired_width(340.0),
        );
        if name_r.lost_focus() {
            profile_dirty = true;
        }

        ui.label(sb("Bio", 13.0));
        let bio_r = ui.add(
            egui::TextEdit::multiline(&mut self.cfg.bio)
                .char_limit(voice::MAX_BIO)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text("Algo sobre você"),
        );
        if bio_r.lost_focus() {
            profile_dirty = true;
        }

        ui.label(sb("Status", 13.0));
        let codes = ["on", "idle", "dnd", "inv"];
        let mut sel = codes
            .iter()
            .position(|c| *c == self.cfg.status)
            .unwrap_or(0);
        let prev_sel = sel;
        segmented(
            ui,
            &["Online", "Ausente", "Não perturbe", "Invisível"],
            &mut sel,
        );
        if sel != prev_sel {
            self.cfg.status = codes[sel].to_string();
            profile_dirty = true;
        }
        ui.label(muted(
            match sel {
                2 => "Sem sons nem avisos de mensagens.",
                3 => "Você aparece offline na lista (na voz, quem está no canal ainda te vê).",
                _ => "Todos veem você na lista de quem está online.",
            },
            12.0,
        ));

        if ui
            .horizontal(|ui| primary(ui, "Salvar perfil").clicked())
            .inner
            || profile_dirty
        {
            self.cfg.viewer_name = crate::community::clean(&self.cfg.viewer_name, 24);
            self.cfg.bio =
                crate::community::clean(&self.cfg.bio.replace('\n', " "), voice::MAX_BIO);
            self.cfg.save();
            if let Some(v) = &self.voice {
                let av = v.profile().av;
                v.set_profile(voice::Profile {
                    name: self.voice_name(),
                    bio: self.cfg.bio.clone(),
                    av,
                    st: self.cfg.status.clone(),
                });
            }
        }

        ui.separator();
        ui.label(dt("Privacidade e segurança", 16.0));

        ui.label(sb("Mensagens diretas", 13.0));
        let mut dm = self.cfg.dm_requests as usize;
        segmented(ui, &["Qualquer pessoa", "Só com pedido"], &mut dm);
        if (dm == 1) != self.cfg.dm_requests {
            self.cfg.dm_requests = dm == 1;
            self.cfg.save();
        }
        ui.label(muted(
            if dm == 1 {
                "Mensagens de quem não é seu amigo ficam em \"Pedidos de mensagem\" até você aceitar."
            } else {
                "Qualquer pessoa do servidor pode te mandar mensagem."
            },
            12.0,
        ));

        if ui
            .checkbox(&mut self.cfg.link_previews, "Prévia dos meus links")
            .on_hover_text(
                "Seu app busca título e imagem dos links que você manda. O site vê o seu IP; os amigos nunca acessam o site.",
            )
            .changed()
        {
            self.cfg.save();
        }
        if ui
            .checkbox(
                &mut self.cfg.auto_load_images,
                "Carregar imagens automaticamente no chat",
            )
            .on_hover_text(
                "Quando desativado, fotos recebidas só são baixadas e decodificadas após o seu clique. A decodificação sempre roda em processo isolado.",
            )
            .changed()
        {
            self.cfg.save();
        }
    }

    fn settings_audio(&mut self, ui: &mut egui::Ui) {
        if self.devices.is_none() {
            self.refresh_audio_devices();
        }
        ui.horizontal(|ui| {
            ui.label(dt("Áudio e voz", 22.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost(ui, "\u{E72C}  Atualizar dispositivos", 30.0).clicked() {
                    self.refresh_audio_devices();
                }
            });
        });
        ui.label(muted(
            "Vale para chamadas no Servidor e para o som das transmissões em Assistir.",
            13.0,
        ));
        ui.separator();

        self.device_picker(ui);
        ui.separator();

        let mut proc_changed = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Ganho do microfone").size(13.5));
            let mut pct = self.cfg.mic_gain * 100.0;
            let r = ui.add(egui::Slider::new(&mut pct, 0.0..=250.0).suffix("%"));
            if r.changed() {
                self.cfg.mic_gain = pct / 100.0;
                proc_changed = true;
            }
            if r.drag_stopped() {
                self.cfg.save();
            }
        });

        if ui
            .checkbox(&mut self.cfg.ptt_mode, "Apertar para falar (Push-to-Talk)")
            .on_hover_text("Funciona mesmo dentro de jogos em tela cheia")
            .changed()
        {
            proc_changed = true;
            self.cfg.save();
        }
        if self.cfg.ptt_mode {
            #[cfg(target_os = "linux")]
            ui.label(muted(
                "Sem captura de tecla no Wayland: use o atalho ptt (portal) ou bind/bindr com instscreen ctl ptt-down/ptt-up (veja Atalhos e rede).",
                12.5,
            ));
            #[cfg(windows)]
            {
                const PTT_KEYS: [(u32, &str); 6] = [
                    (0x56, "V"),
                    (0xA4, "Alt Esquerdo"),
                    (0x14, "Caps Lock"),
                    (0x05, "Mouse 4 (lateral)"),
                    (0x06, "Mouse 5 (lateral)"),
                    (0xC0, "' / ~"),
                ];
                let cur_lbl = PTT_KEYS
                    .iter()
                    .find(|(vk, _)| *vk == self.cfg.ptt_vk)
                    .map(|(_, l)| *l)
                    .unwrap_or("V");
                ui.horizontal(|ui| {
                    ui.label(muted("Tecla PTT", 13.0));
                    egui::ComboBox::from_id_salt("settings-ptt-key")
                        .selected_text(cur_lbl)
                        .show_ui(ui, |ui| {
                            for (vk, lbl) in PTT_KEYS {
                                if ui.selectable_value(&mut self.cfg.ptt_vk, vk, lbl).changed() {
                                    proc_changed = true;
                                    self.cfg.save();
                                }
                            }
                        });
                });
            }
        } else {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Corte de ruído (gate)").size(13.5));
                let mut gate = self.cfg.vad_threshold * 1000.0;
                let r = ui
                    .add(egui::Slider::new(&mut gate, 0.0..=60.0).fixed_decimals(0))
                    .on_hover_text(
                        "0 = microfone sempre aberto. Valores entre 6 e 18 cortam ruído de fundo e economizam banda.",
                    );
                if r.changed() {
                    self.cfg.vad_threshold = gate / 1000.0;
                    proc_changed = true;
                }
                if r.drag_stopped() {
                    self.cfg.save();
                }
            });
            if let Some(v) = &self.voice {
                let level = (v.mic_level() * 1000.0 / 60.0).clamp(0.0, 1.0);
                let thr = (self.cfg.vad_threshold * 1000.0 / 60.0).clamp(0.0, 1.0);
                let (bar, _) = ui.allocate_exact_size(
                    vec2(ui.available_width().min(480.0), 12.0),
                    Sense::hover(),
                );
                ui.painter().rect_filled(bar, 3, input());
                let fill_col = if level >= thr { ok() } else { dim() };
                ui.painter().rect_filled(
                    Rect::from_min_size(bar.min, vec2(bar.width() * level, bar.height())),
                    3,
                    fill_col,
                );
                if thr > 0.0 {
                    let x = bar.left() + bar.width() * thr;
                    ui.painter()
                        .vline(x, bar.y_range(), Stroke::new(2.0, acc()));
                }
                ui.ctx().request_repaint_after(Duration::from_millis(40));
            } else {
                ui.label(muted(
                    "Entre num canal de voz para ver o medidor do microfone ao vivo.",
                    12.0,
                ));
            }
        }
        if proc_changed && let Some(v) = &self.voice {
            v.set_audio_processing(
                self.cfg.vad_threshold,
                self.cfg.ptt_mode,
                self.cfg.ptt_vk,
                self.cfg.mic_gain,
            );
        }

        ui.separator();
        if ui
            .checkbox(
                &mut self.cfg.sounds,
                "Sons de notificação (mensagens, entradas e saídas)",
            )
            .changed()
        {
            self.cfg.save();
        }
        #[cfg(target_os = "linux")]
        {
            if ui
                .checkbox(&mut self.cfg.follow_omarchy_theme, "Seguir tema do Omarchy")
                .changed()
            {
                self.cfg.save();
            }
            ui.label(muted(
                "Tema ao vivo de ~/.local/state/omarchy/current/theme. Desligado: paleta \"Sala de Controle\".",
                12.5,
            ));
        }
    }

    pub(super) fn device_picker(&mut self, ui: &mut egui::Ui) {
        let Some((mics, outs)) = self.devices.clone() else {
            return;
        };
        let pick = |ui: &mut egui::Ui,
                    id: &str,
                    label: &str,
                    list: &[(String, String)],
                    cur: &mut String| {
            let name = list
                .iter()
                .find(|(i, _)| i == cur)
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| "Padrão do Windows".into());
            let mut changed = false;
            ui.label(sb(label, 12.5));
            let tip = name.clone();
            egui::ComboBox::from_id_salt(id)
                .width(ui.available_width().min(480.0))
                .truncate()
                .selected_text(name)
                .show_ui(ui, |ui| {
                    changed |= ui
                        .selectable_value(cur, String::new(), "Padrão do Windows")
                        .changed();
                    for (i, n) in list {
                        changed |= ui.selectable_value(cur, i.clone(), n).changed();
                    }
                })
                .response
                .on_hover_text(tip);
            changed
        };
        let mic = pick(ui, "mic-dev", "Microfone", &mics, &mut self.cfg.mic_device);
        let out = pick(
            ui,
            "out-dev",
            "Saída (voz e streams)",
            &outs,
            &mut self.cfg.out_device,
        );
        if mic || out {
            crate::audio::set_devices(&self.cfg.mic_device, &self.cfg.out_device);
            self.cfg.save();
            if out {
                crate::sounds::reset_output();
            }
            if let (true, Some(v)) = (mic, &self.voice) {
                v.reopen_mic();
            }
        }
    }

    fn settings_stream(&mut self, ui: &mut egui::Ui) {
        ui.label(dt("Transmissão e replay", 22.0));
        ui.label(muted(
            "Padrões usados ao iniciar uma transmissão pela aba Transmitir, na chamada ou por atalho.",
            13.0,
        ));
        ui.separator();

        ui.label(sb("Qualidade e upload", 14.0));
        self.quality(ui);

        ui.separator();
        ui.label(sb("Limites e acesso padrão", 14.0));
        ui.horizontal(|ui| {
            ui.label(RichText::new("Máximo de amigos por transmissão").size(13.0));
            let r = ui.add(egui::DragValue::new(&mut self.cfg.max_viewers).range(1..=10));
            if r.changed() {
                self.cfg.save();
            }
        });
        ui.label(muted(
            "O mesmo encode vai para todos; o limite evita saturar seu upload.",
            12.0,
        ));
        let mut priv_sel = self.cfg.private_stream as usize;
        segmented(
            ui,
            &["Qualquer um com o link", "Só quem eu aceitar"],
            &mut priv_sel,
        );
        if (priv_sel == 1) != self.cfg.private_stream {
            self.cfg.private_stream = priv_sel == 1;
            self.cfg.save();
        }

        ui.separator();
        ui.label(sb("Captura e Replay (MP4)", 14.0));
        self.capture_and_replay(ui);
    }

    /// Linux: Hyprland bind lines for the `instscreen ctl` subcommands, with a copy button.
    #[cfg(target_os = "linux")]
    fn hyprland_binds(&mut self, ui: &mut egui::Ui) {
        const LUA_BINDS: &str = "o.bind(\"CTRL + SHIFT + L\", \"instScreen: transmissão\", \"instscreen ctl toggle-live\")\n\
o.bind(\"CTRL + SHIFT + G\", \"instScreen: jogo em foco\", \"instscreen ctl game-share\")\n\
o.bind(\"CTRL + SHIFT + R\", \"instScreen: Instant Replay\", \"instscreen ctl replay\")\n\
o.bind(\"CTRL + SHIFT + M\", \"instScreen: mutar\", \"instscreen ctl toggle-mute\")\n\
o.bind(\"CTRL + SHIFT + D\", \"instScreen: ensurdecer\", \"instscreen ctl toggle-deafen\")\n\
o.bind_hold(\"F13\", \"instScreen: falar\", \"instscreen ctl ptt-down\",\n\
            \"instScreen: parar de falar\", \"instscreen ctl ptt-up\")";
        const CONF_BINDS: &str = "bind = CTRL SHIFT, L, exec, instscreen ctl toggle-live\n\
bind = CTRL SHIFT, G, exec, instscreen ctl game-share\n\
bind = CTRL SHIFT, R, exec, instscreen ctl replay\n\
bind = CTRL SHIFT, M, exec, instscreen ctl toggle-mute\n\
bind = CTRL SHIFT, D, exec, instscreen ctl toggle-deafen\n\
bind  = , F13, exec, instscreen ctl ptt-down\n\
bindr = , F13, exec, instscreen ctl ptt-up";
        static IS_LUA_HYPR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let is_lua = *IS_LUA_HYPR.get_or_init(|| {
            dirs::config_dir().is_some_and(|c| {
                c.join("hypr/bindings.lua").exists() || c.join("hypr/hyprland.lua").exists()
            })
        });
        let (binds, target_hint, portal_hint) = if is_lua {
            (
                LUA_BINDS,
                "Cole em ~/.config/hypr/bindings.lua (Omarchy). Alternativa: portal GlobalShortcuts.",
                "Via portal (abra pelo launcher ou uwsm app -- instscreen): o.bind(\"CTRL + SHIFT + L\", \"instScreen\", hl.dsp.global(\"instscreen:toggle-live\")).",
            )
        } else {
            (
                CONF_BINDS,
                "Cole em ~/.config/hypr/bindings.conf. Alternativa: o portal GlobalShortcuts do desktop.",
                "Via portal: bind = CTRL SHIFT, L, global, instscreen:toggle-live (ids: toggle-live, game-share, replay, toggle-mute, toggle-deafen, ptt).",
            )
        };
        ui.separator();
        ui.label(sb("Atalhos no Hyprland", 14.0));
        ui.label(muted(target_hint, 12.5));
        egui::Frame::new()
            .fill(input())
            .stroke(Stroke::new(1.0, line()))
            .corner_radius(6)
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(binds).monospace().size(12.5).color(tx()));
            });
        ui.label(muted(portal_hint, 12.5));
        match self.linux.as_ref() {
            Some(l) if !l.triggers.is_empty() => {
                let list = l
                    .triggers
                    .iter()
                    .map(|(id, t)| format!("{id} = {t}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                ui.label(muted(format!("Portal ativo: {list}"), 12.5));
            }
            Some(l) if l.unavailable.is_some() => {
                ui.label(muted(
                    "Portal de atalhos indisponível: use os binds com instscreen ctl acima.",
                    12.5,
                ));
            }
            _ => {}
        }
        if ui.button("Copiar").clicked() {
            ui.ctx().copy_text(binds.to_string());
        }
    }

    fn settings_shortcuts_net(&mut self, ui: &mut egui::Ui) {
        ui.label(dt("Atalhos e rede", 22.0));
        #[cfg(windows)]
        let subtitle = "Atalhos globais registrados no Windows e opções avançadas de sinalização.";
        #[cfg(target_os = "linux")]
        let subtitle = "Atalhos globais no Wayland/Hyprland e opções avançadas de sinalização.";
        ui.label(muted(subtitle, 13.0));
        ui.separator();

        ui.label(sb("Atalhos globais", 14.0));
        let shortcuts = [
            (
                "Ctrl + Shift + L",
                "Iniciar ou parar transmissão",
                self.hotkey_status[0],
            ),
            (
                "Ctrl + Shift + G",
                "Jogo em foco (captura janela ativa + áudio e copia o link)",
                self.hotkey_status[1],
            ),
            (
                "Ctrl + Shift + M",
                "Mutar ou ligar microfone no Servidor",
                self.hotkey_status[2],
            ),
            (
                "Ctrl + Shift + D",
                "Ensurdecer no Servidor",
                self.hotkey_status[3],
            ),
            (
                "Ctrl + Shift + R",
                "Salvar Instant Replay em MP4",
                self.hotkey_status[4],
            ),
        ];
        egui::Frame::new()
            .fill(s1())
            .stroke(Stroke::new(1.0, line()))
            .corner_radius(6)
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;
                for (k, (combo, desc, active)) in shortcuts.iter().enumerate() {
                    if k > 0 {
                        ui.separator();
                    }
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(*combo).monospace().strong().color(acc_hi()));
                        ui.label(muted(*desc, 13.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(if *active { "Ativo" } else { "Em uso" })
                                    .size(11.5)
                                    .color(if *active { ok() } else { warn() }),
                            );
                        });
                    });
                }
            });

        #[cfg(target_os = "linux")]
        self.hyprland_binds(ui);

        ui.separator();
        ui.label(sb("Rede e sinalização", 14.0));
        ui.horizontal(|ui| {
            ui.label(RichText::new("Porta HTTP local (LAN)").size(13.0));
            let r = ui.add(egui::DragValue::new(&mut self.cfg.http_port).range(1024..=65520));
            if r.drag_stopped() || r.lost_focus() {
                self.cfg.save();
            }
        });

        ui.label(muted("URL pública da página do viewer", 12.5));
        let url_r = ui.add(
            egui::TextEdit::singleline(&mut self.cfg.viewer_url)
                .font(egui::TextStyle::Monospace)
                .desired_width(f32::INFINITY),
        );
        if url_r.changed() {
            self.net_dirty = true;
        }

        ui.label(muted(
            "Brokers MQTT de sinalização (um por linha, wss://…)",
            12.5,
        ));
        if ui
            .add(
                egui::TextEdit::multiline(&mut self.net_brokers_draft)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            self.net_dirty = true;
        }

        ui.label(muted(
            "Servidores STUN personalizados (opcional, host:porta, um por linha)",
            12.5,
        ));
        if ui
            .add(
                egui::TextEdit::multiline(&mut self.net_stun_draft)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            self.net_dirty = true;
        }

        ui.horizontal(|ui| {
            if primary(ui, "Salvar rede").clicked() {
                let brokers: Vec<String> = self
                    .net_brokers_draft
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                self.cfg.brokers = if brokers.is_empty() {
                    crate::relay::DEFAULT_BROKERS
                        .iter()
                        .map(|s| s.to_string())
                        .collect()
                } else {
                    brokers
                };
                self.cfg.stun_servers = self
                    .net_stun_draft
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                self.cfg.viewer_url = self.cfg.viewer_url.trim().to_string();
                if self.cfg.viewer_url.is_empty() {
                    self.cfg.viewer_url = crate::relay::DEFAULT_VIEWER_URL.into();
                }
                self.net_brokers_draft = self.cfg.brokers.join("\n");
                self.net_stun_draft = self.cfg.stun_servers.join("\n");
                self.net_dirty = false;
                crate::stun::set_servers(self.cfg.stun_servers.clone());
                self.cfg.save();
                self.toasts
                    .push(("Configurações de rede salvas.".into(), Instant::now()));
            }
            if ghost(ui, "Restaurar padrões", 44.0).clicked() {
                self.cfg.http_port = 8787;
                self.cfg.viewer_url = crate::relay::DEFAULT_VIEWER_URL.into();
                self.cfg.brokers = crate::relay::DEFAULT_BROKERS
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                self.cfg.stun_servers.clear();
                self.net_brokers_draft = self.cfg.brokers.join("\n");
                self.net_stun_draft.clear();
                self.net_dirty = false;
                crate::stun::set_servers(vec![]);
                self.cfg.save();
                self.toasts
                    .push(("Rede restaurada para os padrões.".into(), Instant::now()));
            }
        });
    }
}
