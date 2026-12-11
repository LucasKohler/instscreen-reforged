//! "Configurações" top-level tab: name, playback device, stream defaults, and
//! shortcuts & network.

use eframe::egui::{self, Margin, RichText, Stroke};
use std::time::Instant;

use super::theme::*;
use super::widgets::*;
use super::{App, SettingsTab};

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
                    (SettingsTab::Profile, "\u{E77B}", "Seu nome"),
                    (SettingsTab::Audio, "\u{E767}", "Áudio"),
                    (SettingsTab::Stream, I_BROADCAST, "Transmissão"),
                    (SettingsTab::ShortcutsNet, "\u{E774}", "Atalhos e rede"),
                ];
                for (sub, glyph, label) in items {
                    if channel_row(ui, self.settings_tab == sub, glyph, label).clicked() {
                        self.open_settings(sub);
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
        ui.label(dt("Seu nome", 22.0));
        ui.label(muted(
            "Aparece para quem transmite quando você assiste a uma tela.",
            13.0,
        ));
        ui.separator();

        ui.label(sb("Nome", 13.0));
        let name_r = ui.add(
            egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                .hint_text("Amigo")
                .char_limit(24)
                .desired_width(340.0),
        );
        if name_r.lost_focus() {
            self.cfg.viewer_name = self
                .cfg
                .viewer_name
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(24)
                .collect();
            self.cfg.save();
        }
    }

    fn settings_audio(&mut self, ui: &mut egui::Ui) {
        if self.devices.is_none() {
            self.refresh_audio_devices();
        }
        ui.horizontal(|ui| {
            ui.label(dt("Áudio", 22.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost(ui, "\u{E72C}  Atualizar dispositivos", 30.0).clicked() {
                    self.refresh_audio_devices();
                }
            });
        });
        ui.label(muted(
            "O som das transmissões que você assiste sai por este dispositivo.",
            13.0,
        ));
        ui.separator();

        self.device_picker(ui);
    }

    pub(super) fn device_picker(&mut self, ui: &mut egui::Ui) {
        let Some(outs) = self.devices.clone() else {
            return;
        };
        let name = outs
            .iter()
            .find(|(i, _)| i == &self.cfg.out_device)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| "Padrão do sistema".into());
        let mut changed = false;
        ui.label(sb("Saída (áudio das transmissões)", 12.5));
        let tip = name.clone();
        egui::ComboBox::from_id_salt("out-dev")
            .width(ui.available_width().min(480.0))
            .truncate()
            .selected_text(name)
            .show_ui(ui, |ui| {
                changed |= ui
                    .selectable_value(&mut self.cfg.out_device, String::new(), "Padrão do sistema")
                    .changed();
                for (i, n) in &outs {
                    changed |= ui
                        .selectable_value(&mut self.cfg.out_device, i.clone(), n)
                        .changed();
                }
            })
            .response
            .on_hover_text(tip);
        if changed {
            crate::audio::set_devices(&self.cfg.out_device);
            self.cfg.save();
        }
    }

    fn settings_stream(&mut self, ui: &mut egui::Ui) {
        ui.label(dt("Transmissão", 22.0));
        ui.label(muted(
            "Padrões usados ao iniciar uma transmissão pela aba Transmitir ou por atalho.",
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
        ui.label(sb("Captura", 14.0));
        self.capture_options(ui);
    }

    /// Linux: Hyprland bind lines for the `instscreen ctl` subcommands, with a copy button.
    #[cfg(target_os = "linux")]
    fn hyprland_binds(&mut self, ui: &mut egui::Ui) {
        const LUA_BINDS: &str = "o.bind(\"CTRL + SHIFT + L\", \"instScreen: transmissão\", \"instscreen ctl toggle-live\")\n\
o.bind(\"CTRL + SHIFT + G\", \"instScreen: jogo em foco\", \"instscreen ctl game-share\")";
        const CONF_BINDS: &str = "bind = CTRL SHIFT, L, exec, instscreen ctl toggle-live\n\
bind = CTRL SHIFT, G, exec, instscreen ctl game-share";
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
                "Via portal: bind = CTRL SHIFT, L, global, instscreen:toggle-live (ids: toggle-live, game-share).",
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
