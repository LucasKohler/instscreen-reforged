//! "Configurações" top-level tab: name, playback device, stream defaults, and
//! shortcuts & network.

use eframe::egui::{self, Margin, RichText, Stroke};
use std::time::Instant;

use super::theme::*;
use super::widgets::*;
use super::{App, SettingsTab};
use crate::config::AudioAppMode;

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
        ui.add_space(2.0);
        ui.separator();
        self.refresh_active_audio_if_due(ui.ctx());
        self.audio_apps_section(ui);
    }

    fn audio_apps_section(&mut self, ui: &mut egui::Ui) {
        let enabled = self.audio_app_controls_enabled();
        ui.horizontal(|ui| {
            ui.label(dt("Áudio de aplicativos", 16.5));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let restore = ui
                    .add_enabled_ui(enabled, |ui| ghost(ui, "Restaurar padrão", 28.0))
                    .inner
                    .clicked();
                if restore {
                    self.restore_default_audio_apps();
                }
            });
        });
        ui.label(muted("Quem assiste não ouve a sua call.", 12.5));
        if !enabled {
            ui.label(
                RichText::new(
                    "O áudio do PC está desligado. Ligue em Transmitir para usar o áudio por aplicativo.",
                )
                .size(12.0)
                .color(warn()),
            );
        }
        ui.add_enabled_ui(enabled, |ui| self.audio_app_controls(ui));
    }

    fn audio_app_controls(&mut self, ui: &mut egui::Ui) {
        let mut mode_sel = match self.cfg.audio_app_mode {
            AudioAppMode::Exclude => 0,
            AudioAppMode::Include => 1,
        };
        segmented(ui, &["Todo o PC, menos…", "Só estes apps"], &mut mode_sel);
        let new_mode = if mode_sel == 0 {
            AudioAppMode::Exclude
        } else {
            AudioAppMode::Include
        };
        if new_mode != self.cfg.audio_app_mode {
            self.set_audio_app_mode(new_mode);
        }

        ui.add_space(8.0);
        ui.label(sb("Tocando agora", 12.5));
        let active = super::audio_active_sessions_filtered(&self.active_audio_sessions);
        if active.is_empty() {
            ui.label(muted("Nenhum app tocando som agora.", 12.0));
        }
        for (name, peak) in active {
            let listed = self.audio_app_is_listed(&name);
            let mut flip = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(super::audio_display_name(&name))
                        .size(13.0)
                        .color(tx()),
                );
                super::audio_level_bar(ui, peak);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if toggle(ui, listed, if listed { "Sim" } else { "Não" }, 26.0)
                        .on_hover_text("Incluir ou tirar este app da regra")
                        .clicked()
                    {
                        flip = true;
                    }
                });
            });
            if flip {
                self.set_audio_app_listed(&name, !listed);
            }
        }

        ui.add_space(8.0);
        ui.label(sb("Apps de chamada", 12.5));
        for &(label, exes) in super::audio_call_app_groups() {
            let listed = self.audio_group_is_listed(exes);
            let tip = format!("Executáveis: {}", exes.join(", "));
            if audio_list_row(ui, label, &tip, listed) {
                self.set_audio_app_group_listed(exes, !listed);
            }
        }

        let custom = super::audio_custom_rule_apps(
            self.cfg.audio_app_mode,
            &self.cfg.audio_excluded_apps,
            &self.audio_included_apps,
            &self.active_audio_sessions,
        );
        if !custom.is_empty() {
            ui.add_space(6.0);
            ui.label(sb("Outros apps", 12.0));
            for name in custom {
                let listed = self.audio_app_is_listed(&name);
                if audio_list_row(
                    ui,
                    &super::audio_display_name(&name),
                    "App adicionado manualmente",
                    listed,
                ) {
                    self.set_audio_app_listed(&name, !listed);
                }
            }
        }

        ui.add_space(6.0);
        ui.label(muted(
            "instscreen (sempre fora: é o som dos outros transmissores)",
            12.0,
        ));

        ui.add_space(6.0);
        if ghost(ui, "+ Adicionar app", 30.0).clicked() {
            self.adding_audio_app = !self.adding_audio_app;
        }
        if self.adding_audio_app {
            self.audio_add_panel(ui);
        }
    }

    fn audio_add_panel(&mut self, ui: &mut egui::Ui) {
        let procs = crate::audio::processes();
        #[cfg(target_os = "linux")]
        let playing = crate::audio::audio_apps();
        #[cfg(not(target_os = "linux"))]
        let playing: Vec<String> = Vec::new();
        let candidates = super::audio_add_candidates(&procs, &playing);
        ui.add_space(4.0);
        if candidates.is_empty() {
            ui.label(muted("Nenhum app tocando ou aberto encontrado.", 12.0));
        } else {
            let mut pick = None;
            egui::ScrollArea::vertical()
                .id_salt("audio-add-list")
                .max_height(150.0)
                .show(ui, |ui| {
                    for cand in candidates {
                        if ghost(ui, &cand, 26.0).clicked() {
                            pick = Some(cand);
                        }
                    }
                });
            if let Some(name) = pick {
                self.add_custom_audio_app(&name);
                self.adding_audio_app = false;
            }
        }
        let mut submit = false;
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.custom_audio_app_draft)
                    .hint_text("Nome do executável (ex.: obs64.exe)")
                    .desired_width(240.0),
            );
            let can_add = !self.custom_audio_app_draft.trim().is_empty();
            if ui
                .add_enabled(can_add, egui::Button::new("Adicionar"))
                .clicked()
                || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
            {
                submit = true;
            }
        });
        if submit {
            let name = self.custom_audio_app_draft.trim().to_string();
            if !name.is_empty() {
                self.add_custom_audio_app(&name);
                self.adding_audio_app = false;
            }
        }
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

fn audio_list_row(ui: &mut egui::Ui, label: &str, tooltip: &str, listed: bool) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new(label).size(13.0).color(tx()));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if toggle(ui, listed, if listed { "Sim" } else { "Não" }, 26.0)
                .on_hover_text(tooltip)
                .clicked()
            {
                clicked = true;
            }
        });
    });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::theme::{fonts, style};
    use crate::config::{AudioAppMode, AudioChoice};
    use crate::media::audio::{default_call_apps, exe_matches};

    fn collect_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_string()),
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    collect_texts(s, out);
                }
            }
            _ => {}
        }
    }

    fn find_text_center(shape: &egui::epaint::Shape, target: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == target => {
                let size = t.galley.size();
                Some(egui::pos2(t.pos.x + size.x / 2.0, t.pos.y + size.y / 2.0))
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_text_center(s, target)),
            _ => None,
        }
    }

    fn run_settings_audio_frame(
        ctx: &egui::Context,
        app: &mut App,
        events: Vec<egui::Event>,
        target: Option<&str>,
    ) -> (Vec<String>, Option<egui::Pos2>) {
        app.devices = Some(Vec::new());
        app.active_audio_at = Some(Instant::now());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(900.0, 1800.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| app.settings_audio(ui));
            });
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        let mut pos = None;
        for c in &output.shapes {
            collect_texts(&c.shape, &mut texts);
            if pos.is_none()
                && let Some(t) = target
            {
                pos = find_text_center(&c.shape, t);
            }
        }
        (texts, pos)
    }

    fn click_restore_default(app: &mut App) {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (_, center) = run_settings_audio_frame(&ctx, app, Vec::new(), Some("Restaurar padrão"));
        let center = center.expect("botão Restaurar padrão visível");
        run_settings_audio_frame(
            &ctx,
            app,
            vec![
                egui::Event::PointerMoved(center),
                egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            None,
        );
        run_settings_audio_frame(
            &ctx,
            app,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            None,
        );
    }

    fn render_settings_audio(app: &mut App) -> Vec<String> {
        app.devices = Some(Vec::new());
        app.active_audio_at = Some(Instant::now());
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(900.0, 1800.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| app.settings_audio(ui));
            });
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for c in &output.shapes {
            collect_texts(&c.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn audio_app_controls_are_disabled_while_pc_audio_is_off() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Off;
        assert!(!app.audio_app_controls_enabled());
        let texts = render_settings_audio(&mut app);
        assert!(
            texts
                .iter()
                .any(|t| t.to_lowercase().contains("áudio do pc está desligado")),
            "aviso de áudio do PC desligado: {texts:?}"
        );

        app.cfg.audio = AudioChoice::Auto;
        assert!(app.audio_app_controls_enabled());
        let texts = render_settings_audio(&mut app);
        assert!(
            !texts
                .iter()
                .any(|t| t.to_lowercase().contains("áudio do pc está desligado")),
            "controles ativos não mostram aviso de desligado: {texts:?}"
        );
        for expected in [
            "áudio de aplicativos",
            "todo o pc, menos",
            "só estes apps",
            "tocando agora",
            "apps de chamada",
            "adicionar app",
            "restaurar padrão",
            "discord",
            "microsoft teams",
            "zoom",
        ] {
            assert!(
                texts.iter().any(|t| t.to_lowercase().contains(expected)),
                "faltou {expected:?} na 3.3: {texts:?}"
            );
        }
    }

    fn discord_group() -> &'static [&'static str] {
        crate::app::audio_call_app_groups()
            .iter()
            .find(|(label, _)| *label == "Discord")
            .map(|(_, exes)| *exes)
            .expect("grupo Discord")
    }

    #[test]
    fn group_and_literal_toggles_follow_literal_capture_semantics() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = default_call_apps();
        app.active_audio_sessions = vec![("DISCORD.EXE".into(), 0.7), ("Spotify.EXE".into(), 0.3)];
        let group = discord_group();

        // Exclude: grupo inteiro presente deixa a chave ligada; alternar tira todos.
        assert!(app.audio_group_is_listed(group));
        for exe in group {
            assert!(app.audio_app_is_listed(exe), "{exe} começa excluído");
        }
        app.set_audio_app_group_listed(group, false);
        assert!(!app.audio_group_is_listed(group));
        for exe in group {
            assert!(!app.audio_app_is_listed(exe), "{exe} saiu do grupo");
        }
        assert!(
            app.cfg
                .audio_excluded_apps
                .iter()
                .all(|e| !group.iter().any(|d| exe_matches(e, d))),
            "lista excluída não mantém variantes: {:?}",
            app.cfg.audio_excluded_apps
        );

        // Grupo parcial: chave desligada, captura literal só exclui quem está na lista.
        app.set_audio_app_listed("Discord", true);
        assert!(app.audio_app_is_listed("Discord.exe"));
        assert!(
            !app.audio_group_is_listed(group),
            "parcial deixa a chave desligada"
        );
        assert!(!crate::app::audio_app_is_captured(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "Discord.exe",
        ));
        assert!(
            crate::app::audio_app_is_captured(
                AudioAppMode::Exclude,
                &app.cfg.audio_excluded_apps,
                &app.audio_included_apps,
                "DiscordPTB.exe",
            ),
            "só discord na lista não exclui DiscordPTB"
        );
        app.set_audio_app_group_listed(group, true);
        assert!(app.audio_group_is_listed(group), "clicar liga todos");
        for exe in group {
            assert!(app.audio_app_is_listed(exe), "{exe} voltou ao grupo");
        }
        assert!(matches!(app.cfg.audio, AudioChoice::Auto));

        // App comum: comparação literal sem caixa e sem .exe.
        assert!(!app.audio_app_is_listed("spotify.exe"));
        app.set_audio_app_listed("SPOTIFY.EXE", true);
        assert!(app.audio_app_is_listed("Spotify"));
        assert!(
            app.cfg
                .audio_excluded_apps
                .iter()
                .any(|e| exe_matches(e, "spotify"))
        );
        app.set_audio_app_listed("spotify", false);
        assert!(!app.audio_app_is_listed("SPOTIFY.EXE"));

        // Include: grupo liga todos os canônicos; remover um literal deixa parcial.
        app.set_audio_app_mode(AudioAppMode::Include);
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Include);
        app.set_audio_app_group_listed(group, true);
        assert!(app.audio_group_is_listed(group));
        for exe in group {
            assert!(app.audio_app_is_listed(exe), "{exe} incluído pelo grupo");
            assert!(crate::app::audio_app_is_captured(
                AudioAppMode::Include,
                &app.cfg.audio_excluded_apps,
                &app.audio_included_apps,
                exe,
            ));
        }
        let list = match &app.cfg.audio {
            AudioChoice::Apps(list) => list.clone(),
            other => panic!("Include deve sincronizar AudioChoice::Apps, veio {other:?}"),
        };
        for exe in group {
            assert!(
                list.iter().any(|e| exe_matches(e, exe)),
                "lista Include sem {exe}: {list:?}"
            );
        }
        app.set_audio_app_listed("discordptb.exe", false);
        assert!(!app.audio_app_is_listed("discordptb.exe"));
        assert!(app.audio_app_is_listed("discord.exe"));
        assert!(
            !app.audio_group_is_listed(group),
            "remover uma variante desliga a chave"
        );
        assert!(!crate::app::audio_app_is_captured(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "DiscordPTB.exe",
        ));
        assert!(crate::app::audio_app_is_captured(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "Discord.exe",
        ));
        app.set_audio_app_group_listed(group, false);
        assert!(!app.audio_group_is_listed(group));
        for exe in group {
            assert!(!app.audio_app_is_listed(exe), "{exe} saiu do Include");
        }
        assert!(app.audio_included_apps.is_empty());
        assert_eq!(app.cfg.audio, AudioChoice::Apps(Vec::new()));

        app.set_audio_app_listed("GAME.EXE", true);
        assert!(app.audio_app_is_listed("game.exe"));
        assert!(
            matches!(&app.cfg.audio, AudioChoice::Apps(l) if l.iter().any(|e| exe_matches(e, "GAME")))
        );
        app.set_audio_app_listed("Game", false);
        assert!(!app.audio_app_is_listed("GAME.EXE"));
    }

    #[test]
    fn active_row_uses_literal_membership_and_group_key_requires_all_variants() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["discord".into()];
        app.active_audio_sessions = vec![("DiscordPTB.exe".into(), 0.6)];
        let group = discord_group();

        assert!(
            !app.audio_app_is_listed("DiscordPTB.exe"),
            "linha de Tocando agora confere presença literal, não o grupo"
        );
        assert!(app.audio_app_is_listed("Discord.exe"));
        assert!(
            !app.audio_group_is_listed(group),
            "chave do grupo fica desligada quando só parte está presente"
        );

        let texts = render_settings_audio(&mut app);
        assert!(
            texts.iter().any(|t| t.contains("Discord")),
            "app ativo aparece na 3.3: {texts:?}"
        );

        // A linha ativa alterna só aquele executável; o grupo continua parcial.
        app.set_audio_app_listed("DiscordPTB.exe", true);
        assert!(app.audio_app_is_listed("DiscordPTB.exe"));
        assert!(
            app.cfg
                .audio_excluded_apps
                .iter()
                .any(|e| exe_matches(e, "discordptb"))
        );
        assert!(!app.audio_group_is_listed(group), "ainda parcial");

        // Alternar o grupo liga todos os canônicos; alternar de novo tira todos.
        app.set_audio_app_group_listed(group, true);
        assert!(app.audio_group_is_listed(group));
        app.set_audio_app_group_listed(group, false);
        assert!(!app.audio_group_is_listed(group));
        assert!(
            app.cfg
                .audio_excluded_apps
                .iter()
                .all(|e| !group.iter().any(|g| exe_matches(e, g)))
        );
    }

    #[test]
    fn restore_default_button_is_disabled_while_pc_audio_is_off() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Off;
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.cfg.audio_excluded_apps = vec!["custom.exe".into()];
        app.audio_included_apps = vec!["game.exe".into()];

        click_restore_default(&mut app);
        assert_eq!(app.cfg.audio, AudioChoice::Off);
        assert_eq!(
            app.cfg.audio_app_mode,
            AudioAppMode::Include,
            "desligado não pode restaurar padrões"
        );
        assert_eq!(app.cfg.audio_excluded_apps, vec!["custom.exe".to_string()]);
        assert_eq!(app.audio_included_apps, vec!["game.exe".to_string()]);

        app.cfg.audio = AudioChoice::Auto;
        click_restore_default(&mut app);
        assert_eq!(app.cfg.audio, AudioChoice::Auto);
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Exclude);
        assert_eq!(app.cfg.audio_excluded_apps, default_call_apps());
        assert!(app.audio_included_apps.is_empty());
    }

    #[test]
    fn restore_default_brings_back_call_apps_in_exclude_mode() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Apps(vec!["game.exe".into()]);
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.cfg.audio_excluded_apps = vec!["custom.exe".into()];
        app.audio_included_apps = vec!["game.exe".into()];

        app.restore_default_audio_apps();
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Exclude);
        assert_eq!(app.cfg.audio_excluded_apps, default_call_apps());
        assert!(matches!(app.cfg.audio, AudioChoice::Auto));
        assert!(app.audio_included_apps.is_empty());

        // Restaurar com o áudio do PC desligado preserva o desligado.
        app.cfg.audio = AudioChoice::Off;
        app.cfg.audio_excluded_apps.clear();
        app.restore_default_audio_apps();
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Exclude);
        assert_eq!(app.cfg.audio_excluded_apps, default_call_apps());
        assert_eq!(app.cfg.audio, AudioChoice::Off);
    }

    #[test]
    fn instscreen_is_always_out_without_toggle_and_custom_apps_can_be_added() {
        let active = vec![
            ("instscreen.exe".into(), 0.9),
            ("Spotify.exe".into(), 0.2),
            ("InstScreen".into(), 0.1),
        ];
        let shown = crate::app::audio_active_sessions_filtered(&active);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, "Spotify.exe");

        let procs = vec![
            (1, 0, "instscreen.exe".into()),
            (2, 0, "Discord.exe".into()),
            (3, 0, "chrome.exe".into()),
        ];
        let playing = vec!["Firefox.exe".into(), "instscreen.exe".into()];
        let candidates = crate::app::audio_add_candidates(&procs, &playing);
        assert!(!candidates.iter().any(|n| exe_matches(n, "instscreen")));
        assert!(candidates.iter().any(|n| exe_matches(n, "discord")));
        assert!(candidates.iter().any(|n| exe_matches(n, "chrome")));
        assert!(candidates.iter().any(|n| exe_matches(n, "firefox")));

        let mut app = App::test_fixture();
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.active_audio_sessions = active;
        let texts = render_settings_audio(&mut app);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("instscreen (sempre fora: é o som dos outros transmissores)")),
            "linha fixa do instscreen: {texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("Spotify")));
        assert!(
            !texts.iter().any(|t| t.eq_ignore_ascii_case("instscreen")
                || t.eq_ignore_ascii_case("instscreen.exe")),
            "instscreen não aparece como app alternável: {texts:?}"
        );

        app.set_audio_app_listed("instscreen.exe", true);
        assert!(!app.audio_app_is_listed("instscreen.exe"));
        assert!(
            !app.cfg
                .audio_excluded_apps
                .iter()
                .any(|e| exe_matches(e, "instscreen"))
        );

        app.add_custom_audio_app("OBS64.EXE");
        assert!(app.audio_app_is_listed("obs64"));
        let custom = crate::app::audio_custom_rule_apps(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert!(custom.iter().any(|e| exe_matches(e, "obs64")));

        app.add_custom_audio_app("instscreen.exe");
        assert!(!app.audio_app_is_listed("instscreen"));
    }
}
