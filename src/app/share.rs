//! "Transmitir" tab: ready view (source, audio, quality, capture) and live control room.

use eframe::egui::{self, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Stroke, vec2};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;

use super::theme::*;
use super::widgets::*;
use super::{App, Sample};
use crate::capture::Source;
use crate::config::{AudioAppMode, AudioChoice, SourceChoice};
use crate::pipeline::Preset;

impl App {
    /// True while the portal screen picker is open for a share (Linux only).
    pub(super) fn share_pending(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.pending_share.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// What the selected source is called, for the preview caption.
    pub(super) fn source_caption(&self) -> (String, String) {
        let (title, sub) = match &self.cfg.source {
            #[cfg(target_os = "linux")]
            SourceChoice::Monitor(i) => match self.monitors.get(*i) {
                Some(m @ Source::Monitor { w, h, .. }) if *w > 0 => (
                    m.label().split(" · ").next().unwrap_or_default().into(),
                    format!("{w}×{h}"),
                ),
                _ => (
                    "Monitor".into(),
                    "O seletor do sistema pergunta qual tela".into(),
                ),
            },
            #[cfg(target_os = "linux")]
            SourceChoice::Window(_) => (
                "Uma janela".into(),
                "Escolha no seletor do sistema ao iniciar".into(),
            ),
            #[cfg(windows)]
            SourceChoice::Monitor(i) => {
                let sub = match self.monitors.get(*i) {
                    Some(Source::Monitor { w, h, .. }) => {
                        format!("{w}×{h}{}", if *i == 0 { " · principal" } else { "" })
                    }
                    _ => "Não encontrado: escolha outro".into(),
                };
                (format!("Monitor {}", i + 1), sub)
            }
            #[cfg(windows)]
            SourceChoice::Window(t) if t.is_empty() => {
                ("Uma janela".into(), "Escolha a janela na lista".into())
            }
            #[cfg(windows)]
            SourceChoice::Window(t) => ("Uma janela".into(), t.clone()),
            SourceChoice::Webcam(n) if n.is_empty() => {
                ("Webcam".into(), "Nenhuma encontrada".into())
            }
            SourceChoice::Webcam(n) => ("Webcam".into(), n.clone()),
        };
        // Etapa 3, 2.1: a screen with the accompanying webcam says so.
        if self.cfg.webcam.is_some() && !matches!(self.cfg.source, SourceChoice::Webcam(_)) {
            (title, format!("{sub} · +webcam"))
        } else {
            (title, sub)
        }
    }

    /// "Webcam junto da tela" (etapa 3, 2.1): shown only when a
    /// screen (not the webcam itself) is the selected source and a
    /// camera exists. Persists the camera by name; the share then
    /// sends screen+webcam as two tracks under one identity.
    pub(super) fn webcam_together(&mut self, ui: &mut egui::Ui, id: &str) {
        if matches!(self.cfg.source, SourceChoice::Webcam(_)) || self.webcams.is_empty() {
            return;
        }
        let mut on = self.cfg.webcam.is_some();
        if ui
            .checkbox(&mut on, "Webcam junto da tela")
            .on_hover_text(
                "Envia sua câmera como uma segunda faixa (sem áudio) junto da tela, na mesma transmissão. Quem assiste escolhe o foco.",
            )
            .changed()
        {
            self.cfg.webcam = if on {
                Some(self.webcams.first().map(|c| c.label()).unwrap_or_default())
            } else {
                None
            };
            self.cfg.save();
        }
        if on && self.webcams.len() >= 2 {
            let mut name = self.cfg.webcam.clone().unwrap_or_default();
            let before = name.clone();
            ui.horizontal(|ui| {
                ui.label(muted("Webcam", 13.0));
                egui::ComboBox::from_id_salt((id, "together"))
                    .width(ui.available_width())
                    .selected_text(name.as_str())
                    .show_ui(ui, |ui| {
                        for c in &self.webcams {
                            ui.selectable_value(&mut name, c.label(), c.label());
                        }
                    });
            });
            if name != before {
                self.cfg.webcam = Some(name);
                self.cfg.save();
            }
        }
    }

    pub(super) fn webcam_choice(&mut self, ui: &mut egui::Ui) {
        let sel = matches!(self.cfg.source, SourceChoice::Webcam(_));
        let sub = if self.webcams.is_empty() {
            "Nenhuma encontrada"
        } else {
            "Sua câmera"
        };
        if source_row(ui, sel, "Webcam", sub, Thumb::Placeholder(I_WEBCAM)).clicked() && !sel {
            self.cfg.source =
                SourceChoice::Webcam(self.webcams.first().map(|c| c.label()).unwrap_or_default());
        }
    }

    /// Only shown with more than one camera to pick from.
    pub(super) fn webcam_combo(&mut self, ui: &mut egui::Ui, id: &str) {
        let SourceChoice::Webcam(name) = &mut self.cfg.source else {
            return;
        };
        if self.webcams.len() < 2 {
            return;
        }
        ui.horizontal(|ui| {
            ui.label(muted("Webcam", 13.0));
            egui::ComboBox::from_id_salt(id)
                .width(ui.available_width())
                .selected_text(name.as_str())
                .show_ui(ui, |ui| {
                    for c in &self.webcams {
                        ui.selectable_value(name, c.label(), c.label());
                    }
                });
        });
    }

    /// Monitors, a window, the webcam: one row each, plus the window/camera lists.
    #[cfg(windows)]
    pub(super) fn source_list(&mut self, ui: &mut egui::Ui, id: &str) {
        ui.spacing_mut().item_spacing.y = 2.0;
        for (i, m) in self.monitors.clone().iter().enumerate() {
            let Source::Monitor { w: mw, h: mh, .. } = m else {
                continue;
            };
            let sel = self.cfg.source == SourceChoice::Monitor(i);
            let sub = format!("{mw}×{mh}{}", if i == 0 { " · principal" } else { "" });
            let thumb = match self.thumbs.get(i).and_then(|t| t.as_ref()) {
                Some(t) => Thumb::Tex(t),
                None => Thumb::Placeholder(I_MONITOR),
            };
            if source_row(ui, sel, &format!("Monitor {}", i + 1), &sub, thumb).clicked() {
                self.cfg.source = SourceChoice::Monitor(i);
            }
        }
        let is_win = matches!(self.cfg.source, SourceChoice::Window(_));
        if source_row(
            ui,
            is_win,
            "Uma janela",
            "Só o jogo ou um app",
            Thumb::Placeholder(I_WINDOW),
        )
        .clicked()
            && !is_win
        {
            self.cfg.source =
                SourceChoice::Window(self.windows.first().map(|w| w.label()).unwrap_or_default());
        }
        if let SourceChoice::Window(title) = &mut self.cfg.source {
            ui.add_space(4.0);
            egui::ComboBox::from_id_salt((id, "win"))
                .width(ui.available_width())
                .truncate()
                .selected_text(title.as_str())
                .show_ui(ui, |ui| {
                    for wnd in &self.windows {
                        ui.selectable_value(title, wnd.label(), wnd.label());
                    }
                });
            ui.add_space(4.0);
        }
        self.webcam_choice(ui);
        self.webcam_combo(ui, id);
        self.webcam_together(ui, id);
    }

    /// Linux: monitors (Hyprland connectors), "one window" (system picker) and the webcam.
    #[cfg(target_os = "linux")]
    pub(super) fn source_list(&mut self, ui: &mut egui::Ui, id: &str) {
        ui.spacing_mut().item_spacing.y = 2.0;
        for (i, m) in self.monitors.clone().iter().enumerate() {
            let Source::Monitor { name, w, h, .. } = m else {
                continue;
            };
            let sel = self.cfg.source == SourceChoice::Monitor(i);
            let (title, mut sub) = if *w == 0 {
                (
                    "Monitor (escolher no portal)".to_string(),
                    "O seletor do sistema pergunta qual tela".to_string(),
                )
            } else {
                (name.clone(), format!("{w}×{h}"))
            };
            if crate::capture::has_saved_selection(&self.cfg, m) {
                sub.push_str(" · seleção salva");
            }
            let thumb = match self.thumbs.get(i).and_then(|t| t.as_ref()) {
                Some(t) => Thumb::Tex(t),
                None => Thumb::Placeholder(I_MONITOR),
            };
            if source_row(ui, sel, &title, &sub, thumb).clicked() {
                self.cfg.source = SourceChoice::Monitor(i);
            }
        }
        let is_win = matches!(self.cfg.source, SourceChoice::Window(_));
        let win = crate::capture::portal_window_source();
        let sub = if crate::capture::has_saved_selection(&self.cfg, &win) {
            "Só o jogo ou um app · seleção salva"
        } else {
            "Só o jogo ou um app · escolha no seletor"
        };
        if source_row(
            ui,
            is_win,
            "Uma janela (escolher no seletor)",
            sub,
            Thumb::Placeholder(I_WINDOW),
        )
        .clicked()
        {
            self.cfg.source = SourceChoice::Window("portal".into());
        }
        self.webcam_choice(ui);
        self.webcam_combo(ui, id);
        self.webcam_together(ui, id);
        let saved =
            !self.cfg.screencast_tokens.is_empty() || self.cfg.screencast_window_token.is_some();
        if saved {
            ui.add_space(6.0);
            if ghost(ui, "Esquecer seleções salvas", 28.0)
                .on_hover_text("O seletor do sistema volta a perguntar a tela na próxima vez")
                .clicked()
            {
                crate::capture::forget_selections(&mut self.cfg);
                self.cfg.save();
            }
        }
    }

    /// Audio on/off, fixed mono summary, active call-app warning, and "Ver apps".
    pub(super) fn audio_picker(&mut self, ui: &mut egui::Ui) {
        // Etapa 3, 2.1: a webcam-only share carries no audio at all
        // (Opus belongs to the screen track) — say so instead of
        // silently ignoring the pick below.
        if matches!(self.cfg.source, SourceChoice::Webcam(_)) {
            ui.label(muted("Webcam não envia áudio.", 12.5));
            ui.add_space(4.0);
            return;
        }
        self.refresh_active_audio_if_due(ui.ctx());
        if let AudioChoice::App(a) = &self.cfg.audio {
            let a = a.clone();
            self.cfg.audio = AudioChoice::Apps(vec![a.clone()]);
            if self.cfg.audio_app_mode == AudioAppMode::Include
                && self.audio_included_apps.is_empty()
            {
                self.audio_included_apps = vec![a];
            }
        }
        let pc_on = !matches!(self.cfg.audio, AudioChoice::Off);
        let mut toggle_clicked = false;
        ui.horizontal(|ui| {
            ui.label(sb("Áudio do PC", 13.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let state = if pc_on { "Ligado" } else { "Desligado" };
                if toggle(ui, pc_on, state, 28.0).clicked() {
                    toggle_clicked = true;
                }
            });
        });
        if toggle_clicked {
            self.set_audio_pc_enabled(!pc_on);
        }
        if matches!(self.cfg.audio, AudioChoice::Off) {
            ui.label(muted("Só vídeo, sem som.", 12.5));
            return;
        }

        let summary = super::audio_summary(
            self.cfg.audio_app_mode,
            &self.cfg.audio_excluded_apps,
            &self.audio_included_apps,
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new(summary)
                    .size(11.5)
                    .color(mut_())
                    .font(FontId::monospace(11.5)),
            );
            if ui
                .link(RichText::new("Escolher apps").size(11.5).color(acc()))
                .clicked()
            {
                self.open_audio_settings();
            }
        });
        let hint = match self.cfg.audio_app_mode {
            AudioAppMode::Exclude => "Tudo o que você ouve no PC, menos os apps excluídos.",
            AudioAppMode::Include => "Só o som dos apps marcados, ex.: o jogo e a música.",
        };
        ui.label(muted(hint, 12.5));

        let warnings = super::audio_calls_to_warn(
            self.cfg.audio_app_mode,
            &self.cfg.audio_excluded_apps,
            &self.audio_included_apps,
            &self.active_audio_sessions,
        );
        let warning_labels: Vec<String> = warnings
            .iter()
            .map(|(exe, label)| {
                let shared_group = warnings.iter().filter(|(_, other)| other == label).count() > 1;
                audio_warning_display_label(label, exe, shared_group)
            })
            .collect();
        for ((exe, _), label) in warnings.into_iter().zip(warning_labels) {
            ui.add_space(4.0);
            let mut exclude = false;
            egui::Frame::new()
                .fill(s2())
                .stroke(Stroke::new(1.0, warn()))
                .corner_radius(4)
                .inner_margin(Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new(format!("O {label} vai aparecer na transmissão"))
                                .size(12.5)
                                .color(warn()),
                        );
                        if ghost(ui, "Excluir", 26.0).clicked() {
                            exclude = true;
                        }
                    });
                });
            if exclude {
                self.exclude_warned_audio_app(&exe);
            }
        }

        if self.any_session_legacy_audio_fallback() {
            ui.add_space(4.0);
            audio_legacy_warning(ui);
        }

        ui.add_space(4.0);
        let show_label = if self.show_active_apps {
            "Ocultar apps"
        } else {
            "Ver apps"
        };
        if ghost(ui, show_label, 28.0).clicked() {
            self.show_active_apps = !self.show_active_apps;
        }
        if self.show_active_apps {
            ui.add_space(4.0);
            ui.label(sb("Tocando agora", 12.5));
            let active = super::audio_active_sessions_filtered(&self.active_audio_sessions);
            if active.is_empty() {
                ui.label(muted("Nenhum app tocando som agora.", 12.0));
            }
            for (name, peak) in active {
                let captured = super::audio_app_is_captured(
                    self.cfg.audio_app_mode,
                    &self.cfg.audio_excluded_apps,
                    &self.audio_included_apps,
                    &name,
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        RichText::new(super::audio_display_name(&name))
                            .size(12.5)
                            .color(tx()),
                    );
                    super::audio_level_bar(ui, peak);
                    ui.label(muted(if captured { "incluído" } else { "excluído" }, 11.5));
                });
            }
        }
    }

    /// Preset (resolution + bitrate) or custom bitrate, upload speed + Medir, and friend capacity.
    pub(super) fn quality(&mut self, ui: &mut egui::Ui) {
        let labels: Vec<&str> = Preset::ALL.iter().map(|(n, _)| *n).collect();
        let prev_preset = self.cfg.preset;
        segmented(ui, &labels, &mut self.cfg.preset);
        if self.cfg.preset != prev_preset {
            self.cfg.save();
        }
        let preset_kbps = Preset::ALL[self.cfg.preset].1.kbps;
        ui.horizontal(|ui| {
            let mut custom = self.cfg.custom_kbps > 0;
            if ui
                .checkbox(&mut custom, "Bitrate próprio")
                .on_hover_text(
                    "Mantém a resolução e os fps do preset e usa o bitrate que você escolher.",
                )
                .changed()
            {
                self.cfg.custom_kbps = if custom { preset_kbps } else { 0 };
                self.cfg.save();
            }
            if custom {
                let r = ui.add(
                    egui::DragValue::new(&mut self.cfg.custom_kbps)
                        .range(500..=50_000)
                        .speed(50.0)
                        .suffix(" kbps"),
                );
                if r.drag_stopped() || r.lost_focus() {
                    self.cfg.save();
                }
            } else {
                ui.label(muted(
                    format!("{:.1} Mbps do preset", preset_kbps as f32 / 1000.0),
                    12.5,
                ));
            }
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("Seu upload").size(13.0));
            let r = ui.add(
                egui::DragValue::new(&mut self.cfg.upload_mbps)
                    .range(0.0..=2000.0)
                    .speed(1.0)
                    .suffix(" Mbps"),
            );
            if r.drag_stopped() || r.lost_focus() {
                self.cfg.save();
            }
            if self.measuring.is_some() {
                ui.spinner();
                ui.label(muted("medindo…", 13.0));
            } else if ghost(ui, "Medir", 30.0)
                .on_hover_text(
                    "Mede o upload agora. O app usa para dividir a banda entre os amigos.",
                )
                .clicked()
            {
                let (tx, rx) = channel();
                self.measuring = Some(rx);
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let _ =
                        tx.send(crate::netcheck::measure_upload_mbps().map_err(|e| e.to_string()));
                    ctx.request_repaint();
                });
            }
        });
        // Per-viewer cost (etapa 3, 2.1): with the webcam track the
        // summed screen+webcam spend is what the budget must hold.
        let webcam_kbps = crate::media::pipeline::WEBCAM_HIGH_KBPS as f32 / 1000.0;
        let per = match &self.cfg.source {
            SourceChoice::Webcam(_) => webcam_kbps,
            _ => {
                self.preset().kbps as f32 / 1000.0
                    + if self.cfg.webcam.is_some() {
                        webcam_kbps
                    } else {
                        0.0
                    }
            }
        };
        if self.cfg.upload_mbps > 0.0 {
            let max = self.cfg.max_viewers;
            let fits = (((self.cfg.upload_mbps * 0.7) / per).floor() as usize).min(max);
            ui.horizontal(|ui| {
                slots(ui, fits, max);
                ui.label(muted(
                    format!("Cabe {fits} de {max} amigos a {per:.1} Mbps"),
                    12.5,
                ));
            });
        } else {
            ui.label(muted(
                "Upload desconhecido: o app ajusta pela rede. Clique em Medir.",
                12.5,
            ));
        }
    }

    /// Capture options (separated from video bitrate/quality).
    pub(super) fn capture_options(&mut self, ui: &mut egui::Ui) {
        if ui
            .checkbox(&mut self.cfg.cursor, "Mostrar cursor do mouse")
            .on_hover_text("Desative se quiser ocultar a seta do mouse ao transmitir")
            .changed()
        {
            self.cfg.save();
        }
    }

    /// Public (anyone with the link) or private (we accept each one), and who is knocking.
    fn access(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.sessions.get(self.cur) else {
            return;
        };
        let private = s.hub.private.load(std::sync::atomic::Ordering::Relaxed);
        let mut sel = private as usize;
        segmented(
            ui,
            &["Qualquer um com o link", "Só quem eu aceitar"],
            &mut sel,
        );
        if (sel == 1) != private {
            s.hub.set_private(sel == 1);
            self.cfg.private_stream = sel == 1;
            self.cfg.save();
        }
        let waiting = s.hub.pending();
        if sel == 0 {
            ui.label(muted("Quem tiver o link entra direto.", 12.5));
            return;
        }
        if waiting.is_empty() {
            ui.label(muted(
                "Quem abrir o link aparece aqui para você aceitar ou recusar.",
                12.5,
            ));
        }
        for name in waiting {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                avatar(ui, &name, 26.0);
                ui.add(egui::Label::new(sb(&name, 13.0)).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ghost(ui, "Recusar", 28.0).clicked() {
                        s.hub.answer(&name, false);
                    }
                    if ui
                        .add(
                            egui::Button::new(rich("Aceitar", 13.0, ink()))
                                .fill(acc())
                                .min_size(vec2(0.0, 28.0))
                                .corner_radius(4),
                        )
                        .clicked()
                    {
                        s.hub.answer(&name, true);
                    }
                });
            });
        }
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }

    /// Ready-screen fixed-room invite (etapa 5, 1.3; tela 1.1 as functional
    /// reference): shows the persisted room invite before any share starts
    /// and copies it with the existing ~2 s feedback. There is no rotate
    /// action here: the pair only changes through the confirmed "Novo link"
    /// flow, so reopening or starting a share keeps the same invite.
    fn fixed_invite_card(&mut self, ui: &mut egui::Ui, link: &str) {
        egui::Frame::new()
            .fill(s1())
            .stroke(Stroke::new(1.0, line()))
            .corner_radius(4)
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.label(dt("Link fixo da sala", 13.5));
                let mut shown = link;
                ui.add(
                    egui::TextEdit::singleline(&mut shown)
                        .desired_width(f32::INFINITY)
                        .font(egui::TextStyle::Monospace)
                        .margin(vec2(10.0, 9.0)),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let label = if self.was_copied(link) {
                        "\u{E73E}  Copiado"
                    } else {
                        "\u{E8C8}  Copiar link"
                    };
                    if ghost(ui, label, 36.0).clicked() {
                        self.copy(ui, link);
                    }
                    ui.add(
                        egui::Label::new(muted("Mande o link para quem vai assistir.", 12.5))
                            .wrap(),
                    );
                });
            });
    }

    pub(super) fn ready(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("share-actions")
            .resizable(false)
            .exact_size(76.0)
            .frame(
                egui::Frame::new()
                    .fill(s1())
                    .stroke(Stroke::new(1.0, line()))
                    .inner_margin(Margin::symmetric(20, 0)),
            )
            .show(ui, |ui| {
                let more = !self.sessions.is_empty();
                let pending = self.share_pending();
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 18.0;
                    ui.label(dt("00:00:00", 26.0).color(dim()));
                    let room = (ui.available_width() - if more { 390.0 } else { 250.0 }).max(0.0);
                    ui.allocate_ui(vec2(room, 40.0), |ui| {
                        ui.add(
                            egui::Label::new(muted(
                                if pending {
                                    "Escolha a tela no seletor do sistema…"
                                } else if more {
                                    "Mais uma tela, com o próprio link: as outras continuam no ar."
                                } else {
                                    "O vídeo vai direto do seu PC para cada amigo, criptografado."
                                },
                                13.0,
                            ))
                            .wrap(),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if pending {
                            "\u{E93E}  Aguardando o seletor…"
                        } else if more {
                            "\u{E93E}  Transmitir esta também"
                        } else {
                            "\u{E93E}  Iniciar transmissão"
                        };
                        if primary(ui, label)
                            .on_hover_text("Ctrl + Shift + L também inicia, copia o link e para")
                            .clicked()
                        {
                            self.start();
                        }
                        if !more
                            && ghost(ui, "\u{E7FC}  Jogo em foco", 44.0)
                                .on_hover_text(
                                    "Ctrl + Shift + G: detecta a janela/jogo em foco + áudio do processo e copia o link na hora",
                                )
                                .clicked()
                        {
                            let ctx = ui.ctx().clone();
                            self.start_smart_game(&ctx);
                        }
                        if more && ghost(ui, "Voltar", 44.0).clicked() {
                            self.adding_share = false;
                        }
                    });
                });
            });
        egui::Panel::right("share-rack")
            .resizable(false)
            .exact_size(if ui.available_width() > 900.0 {
                380.0
            } else {
                330.0
            })
            .frame(
                egui::Frame::new()
                    .fill(s1())
                    .stroke(Stroke::new(1.0, line())),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("rack")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        section(ui, "Fonte", "", |ui| self.source_list(ui, "rack"));
                        section(ui, "Áudio", "", |ui| self.audio_picker(ui));
                        section(
                            ui,
                            "Qualidade",
                            "cai sozinha se a rede de alguém não aguentar",
                            |ui| self.quality(ui),
                        );
                        section(ui, "Captura", "", |ui| self.capture_options(ui));
                        section(
                            ui,
                            "Transmitir para outra sala",
                            "com o link do dono",
                            |ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.join_link_draft)
                                        .hint_text("instscreen://sala/…#t=…&k=…")
                                        .desired_width(f32::INFINITY)
                                        .font(egui::TextStyle::Monospace)
                                        .margin(vec2(12.0, 11.0)),
                                );
                                ui.add_space(6.0);
                                if ghost(ui, "Entrar como transmissor", 36.0).clicked()
                                    && !self.join_link_draft.trim().is_empty()
                                {
                                    self.start();
                                }
                                ui.label(muted(
                                    "Você pede uma vaga ao dono da sala; nada é enviado enquanto ela não for concedida.",
                                    12.5,
                                ));
                            },
                        );
                    });
            });
        egui::Frame::new()
            .inner_margin(Margin::symmetric(24, 22))
            .show(ui, |ui| {
                if self.sessions.is_empty()
                    && let Some(link) = self.fixed_invite()
                {
                    self.fixed_invite_card(ui, &link);
                    ui.add_space(14.0);
                }
                let (title, sub) = self.source_caption();
                let r = self.monitor_rect(ui);
                screen(ui, r, Stroke::new(1.0, line()));
                let tex = match self.cfg.source {
                    SourceChoice::Monitor(i) => self.thumbs.get(i).and_then(|t| t.clone()),
                    _ => None,
                };
                match tex {
                    Some(t) => {
                        let s = t.size_vec2();
                        let fit = crate::video::fit(r.shrink(1.0), s.x as u32, s.y as u32);
                        egui::Image::new(&t).corner_radius(5).paint_at(ui, fit);
                    }
                    None => {
                        let glyph = match self.cfg.source {
                            SourceChoice::Window(_) => I_WINDOW,
                            SourceChoice::Webcam(_) => I_WEBCAM,
                            _ => I_MONITOR,
                        };
                        ui.painter().text(
                            r.center() - vec2(0.0, 12.0),
                            Align2::CENTER_CENTER,
                            gl(glyph),
                            FontId::new(34.0, icons()),
                            dim(),
                        );
                        ui.painter().text(
                            r.center() + vec2(0.0, 22.0),
                            Align2::CENTER_CENTER,
                            "A imagem aparece quando a transmissão começar",
                            FontId::proportional(13.0),
                            dim(),
                        );
                    }
                }
                screen_tag(
                    ui,
                    r,
                    "PRÉVIA",
                    Color32::from_rgba_unmultiplied(10, 10, 12, 210),
                );
                ui.add_space(14.0);
                self.caption(ui, &title, &sub, |app, ui| {
                    if ghost(ui, "\u{E72C}  Atualizar fontes", 30.0)
                        .on_hover_text("Procura de novo monitores, janelas e câmeras")
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        app.refresh_sources(&ctx);
                    }
                });
            });
    }

    /// The biggest 16:9 rect that fits the area, leaving room for the caption under it.
    fn monitor_rect(&self, ui: &mut egui::Ui) -> Rect {
        let w = ui.available_width();
        let h = (w * 9.0 / 16.0)
            .min(ui.available_height() - 64.0)
            .max(120.0);
        let (r, _) = ui.allocate_exact_size(vec2(h * 16.0 / 9.0, h), Sense::hover());
        r
    }

    /// Title + detail under the monitor, an action on the right.
    fn caption(
        &mut self,
        ui: &mut egui::Ui,
        title: &str,
        sub: &str,
        action: impl FnOnce(&mut Self, &mut egui::Ui),
    ) {
        ui.horizontal(|ui| {
            let room = (ui.available_width() - 190.0).max(60.0);
            ui.allocate_ui(vec2(room, 44.0), |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.add(egui::Label::new(dt(title, 20.0)).truncate());
                    ui.add(egui::Label::new(muted(sub, 13.0)).truncate());
                });
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                action(self, ui)
            });
        });
    }

    /// Confirmation before "Novo link" revokes the current invite: cancel,
    /// close (X) or Esc keep the session and its room pair untouched. The
    /// target is the pair captured when the dialog opened, so confirming
    /// never acts on a tab switched to in the meantime. Session mutations are
    /// deferred to after the dialog closes, like `add_watch_window`.
    pub(super) fn new_link_dialog(&mut self, ctx: &egui::Context) {
        let Some(target) = self.pending_new_link.clone() else {
            return;
        };
        if !self.sessions.iter().any(|s| s.room == target) {
            self.pending_new_link = None;
            return;
        }
        let fixed = self.cfg.room.as_ref() == Some(&target);
        let mut open = true;
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut confirm = false;
        dialog(ctx, "Gerar novo link?", &mut open, 430.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.add(
                egui::Label::new(muted(
                    "O convite atual perderá o acesso e os espectadores serão desconectados.",
                    13.5,
                ))
                .wrap(),
            );
            ui.add(
                egui::Label::new(muted(
                    if fixed {
                        "Esta é a sala fixa salva: o novo par será salvo antes de encerrar o acesso anterior."
                    } else {
                        "Um novo link será gerado para esta tela; a sala fixa salva não muda."
                    },
                    13.0,
                ))
                .wrap(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if danger(ui, "Gerar novo link", 36.0).clicked() {
                    confirm = true;
                }
                if ghost(ui, "Cancelar", 36.0).clicked() {
                    cancel = true;
                }
            });
        });
        if cancel || !open {
            self.pending_new_link = None;
            return;
        }
        if confirm {
            self.pending_new_link = None;
            self.rotate_link_for(&target);
        }
    }

    pub(super) fn live(&mut self, ui: &mut egui::Ui) {
        // Defer session mutations (stop / restart) to the end of the frame so we never
        // index an emptied `self.sessions` mid-frame.
        if self.sessions.is_empty() {
            return;
        }
        if self.cur >= self.sessions.len() {
            self.cur = self.sessions.len() - 1;
        }
        let legacy_audio = self.note_session_legacy_audio_fallback(self.cur);
        let mut do_stop = false;
        let mut do_new_link = false;
        let mut do_retry = false;

        egui::Panel::top("live-screens")
            .resizable(false)
            .exact_size(44.0)
            .frame(
                egui::Frame::new()
                    .fill(s1())
                    .stroke(Stroke::new(1.0, line()))
                    .inner_margin(Margin::symmetric(16, 0)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let mut pick = None;
                    for (i, s) in self.sessions.iter().enumerate() {
                        let n = s.hub.peers().iter().filter(|p| p.connected).count();
                        let (width, height) = s.out_size();
                        let label = format!("Tela {} · {width}×{height} · {n} assistindo", i + 1);
                        if toggle(ui, i == self.cur, &label, 30.0).clicked() {
                            pick = Some(i);
                        }
                    }
                    if let Some(i) = pick {
                        self.show_share(i);
                    }
                    if ghost(ui, "\u{E710}  Adicionar tela", 30.0)
                        .on_hover_text(
                            "Transmitir mais um monitor, janela ou câmera ao mesmo tempo",
                        )
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        self.refresh_sources(&ctx);
                        self.adding_share = true;
                    }
                });
            });
        let Some(s) = self.sessions.get(self.cur) else {
            return;
        };
        // Keep each MutexGuard scoped to its own statement (never inside a tuple expression,
        // where temporary guards stay alive until the semicolon and risk ABBA deadlocks).
        let link = s.internet_link.clone();
        let target_room = s.room.clone();
        let lan = s.lan_links.first().cloned();
        let peers = s.hub.peers();
        let snap = s.last.lock().unwrap().clone();
        let relay = s.relay_status();
        let admission = s.admission_state();
        let upload_kbps = *s.hub.upload_kbps.lock().unwrap();
        let max = *s.hub.max_peers.lock().unwrap();
        let started = s.started;
        let size = s.out_size();
        let enc = s.encoder_label();
        egui::Panel::bottom("live-actions")
            .resizable(false)
            .exact_size(76.0)
            .frame(
                egui::Frame::new()
                    .fill(s1())
                    .stroke(Stroke::new(1.0, line()))
                    .inner_margin(Margin::symmetric(20, 0)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    ui.label(dt(hms(started.elapsed()), 26.0).color(live()));
                    ui.add_space(4.0);
                    let series =
                        |f: fn(&Sample) -> f32| self.hist.iter().map(f).collect::<Vec<f32>>();
                    let sent: u32 = peers.iter().map(|p| p.sent_kbps).sum();
                    let up = if upload_kbps > 0 {
                        format!(
                            "{:.1} / {:.0} Mbps",
                            sent as f32 / 1000.0,
                            upload_kbps as f32 / 1000.0
                        )
                    } else {
                        format!("{:.1} Mbps", sent as f32 / 1000.0)
                    };
                    let meters = [
                        ("Upload usado", up, series(|s| s.sent_mbps), acc()),
                        (
                            "Stream",
                            format!("{:.0} fps", snap.fps_encoded),
                            series(|s| s.fps),
                            ok(),
                        ),
                        (
                            "Encode p99",
                            format!("{:.1} ms", snap.encode_p99),
                            series(|s| s.p99),
                            Color32::from_rgb(0x7F, 0xB4, 0xFF),
                        ),
                        (
                            "Bitrate",
                            format!("{:.1} Mbps", snap.target_kbps as f32 / 1000.0),
                            series(|s| s.target_mbps),
                            Color32::from_rgb(0xC9, 0xA3, 0xFF),
                        ),
                    ];
                    let n = ((ui.available_width() - 230.0) / 190.0).clamp(0.0, 4.0) as usize;
                    for (label, value, s, c) in meters.into_iter().take(n) {
                        meter(ui, label, value, &s, c);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = match self.sessions.len() {
                            1 => "\u{E71A}  Parar transmissão",
                            _ => "\u{E71A}  Parar esta tela",
                        };
                        if danger(ui, label, 44.0).clicked() {
                            do_stop = true;
                        }
                    });
                });
            });
        egui::Panel::right("live-rack")
            .resizable(false)
            .exact_size(if ui.available_width() > 900.0 {
                380.0
            } else {
                330.0
            })
            .frame(egui::Frame::new().fill(s1()).stroke(Stroke::new(1.0, line())))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("live-rack")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        section(ui, "Link para os amigos", "", |ui| {
                            if let Some(link) = &link {
                                let mut shown = link.as_str();
                                ui.add(
                                    egui::TextEdit::singleline(&mut shown)
                                        .desired_width(f32::INFINITY)
                                        .font(egui::TextStyle::Monospace)
                                        .margin(vec2(12.0, 11.0)),
                                );
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let label = if self.was_copied(link) {
                                        "\u{E73E}  Copiado"
                                    } else {
                                        "\u{E8C8}  Copiar link"
                                    };
                                    let w = ui.available_width() - 110.0;
                                    if ui
                                        .add_sized(vec2(w, 40.0), |ui: &mut egui::Ui| {
                                            primary(ui, label)
                                        })
                                        .clicked()
                                    {
                                        self.copy(ui, link);
                                    }
                                    if ghost(ui, "Novo link", 40.0)
                                        .on_hover_text(
                                            "Gera um link novo e desconecta quem está com o antigo",
                                        )
                                        .clicked()
                                    {
                                        do_new_link = true;
                                    }
                                });
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let (txt, c) = match relay {
                                    Some((c, n)) if c > 0 => {
                                        (format!("Sinalização pela internet: ok ({c}/{n})"), ok())
                                    }
                                    Some((_, n)) => {
                                        (format!("Sinalização: conectando (0/{n})"), warn())
                                    }
                                    None => {
                                        ("Sinalização pela internet desativada".to_string(), warn())
                                    }
                                };
                                let (r, _) =
                                    ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
                                ui.painter().circle_filled(r.center(), 3.5, c);
                                ui.label(muted(txt, 12.5));
                                if let Some(lan) = &lan {
                                    let t = if self.was_copied(lan) {
                                        "copiado!"
                                    } else {
                                        "copiar link da rede local"
                                    };
                                    if ui.link(RichText::new(t).size(12.5)).clicked() {
                                        self.copy(ui, lan);
                                    }
                                }
                            });
                            ui.label(muted("Cole no app, aba Assistir.", 12.5));
                            if let Some(state) = &admission {
                                ui.add_space(4.0);
                                match state {
                                    crate::relay::TransmitterState::Waiting => {
                                        ui.label(muted(
                                            "Aguardando o dono admitir esta tela — nada está sendo enviado.",
                                            12.5,
                                        ));
                                    }
                                    crate::relay::TransmitterState::RoomFull => {
                                        ui.label(
                                            RichText::new(
                                                "A sala está cheia (4 transmissores). Esta tela não está sendo enviada.",
                                            )
                                            .size(12.5)
                                            .color(warn()),
                                        );
                                        if ghost(ui, "Tentar de novo", 32.0).clicked() {
                                            do_retry = true;
                                        }
                                    }
                                    crate::relay::TransmitterState::Granted(_) => {
                                        ui.label(muted(
                                            "Admitido como transmissor desta sala.",
                                            12.5,
                                        ));
                                    }
                                }
                            }
                        });
                        if legacy_audio {
                            audio_legacy_warning(ui);
                            ui.add_space(10.0);
                        }
                        section(ui, "Quem pode entrar", "", |ui| self.access(ui));
                        section(
                            ui,
                            "Assistindo",
                            &format!("{} de {}", peers.len(), max),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                if peers.is_empty() {
                                    ui.label(muted(
                                        "Ninguém ainda. Mande o link para os amigos.",
                                        13.0,
                                    ));
                                }
                                let limited = peers.iter().any(|p| {
                                    p.bwe_kbps
                                        .is_some_and(|b| b < snap.target_kbps.max(1) + 200)
                                });
                                let mut kick = None;
                                for (k, p) in peers.iter().enumerate() {
                                    if k > 0 {
                                        let x = ui.max_rect().x_range();
                                        let y = ui.cursor().top();
                                        ui.painter().hline(x, y, Stroke::new(1.0, line()));
                                    }
                                    ui.add_space(8.0);
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        avatar(ui, &p.name, 30.0);
                                        let lvl = signal_level(p.connected, p.rtt_ms, p.loss_pct);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 0.0;
                                            ui.add(egui::Label::new(sb(&p.name, 13.5)).truncate());
                                            if lvl == 1 {
                                                ui.label(
                                                    RichText::new("rede instável")
                                                        .size(12.0)
                                                        .color(warn()),
                                                );
                                            } else {
                                                ui.label(muted(
                                                    if p.connected {
                                                        p.route.clone()
                                                    } else {
                                                        "conectando…".into()
                                                    },
                                                    12.0,
                                                ));
                                            }
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 8.0;
                                                if ui
                                                    .add(
                                                        egui::Button::new(icon(
                                                            "\u{E711}", 12.0, mut_(),
                                                        ))
                                                        .frame(false)
                                                        .min_size(vec2(28.0, 28.0)),
                                                    )
                                                    .on_hover_text(format!("Expulsar {}", p.name))
                                                    .clicked()
                                                {
                                                    kick = Some(p.id);
                                                }
                                                ui.label(muted(
                                                    format!("{:.1} Mbps", p.sent_kbps as f32 / 1000.0),
                                                    12.5,
                                                ));
                                                signal_bars(ui, lvl).on_hover_text(format!(
                                                    "RTT {} · perda {}",
                                                    p.rtt_ms
                                                        .map(|r| format!("{r} ms"))
                                                        .unwrap_or("–".into()),
                                                    p.loss_pct
                                                        .map(|l| format!("{l:.1}%"))
                                                        .unwrap_or("–".into())
                                                ));
                                            },
                                        );
                                    });
                                    ui.add_space(8.0);
                                }
                                if limited {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new(
                                            "Bitrate ajustado para a pior rede. Continua 1 encode para todos.",
                                        )
                                        .size(12.0)
                                        .color(warn()),
                                    );
                                }
                                if let Some(id) = kick
                                    && let Some(cur) = self.sessions.get(self.cur)
                                {
                                    cur.hub.kick(id);
                                }
                            },
                        );
                    });
            });
        egui::Frame::new()
            .inner_margin(Margin::symmetric(24, 22))
            .show(ui, |ui| {
                let Some(s) = self.sessions.get(self.cur) else {
                    return;
                };
                let on = s.preview_on();
                let preview = s.preview.clone();
                let r = self.monitor_rect(ui);
                screen(ui, r, Stroke::new(3.0, live()));
                if on {
                    self.self_view.paint(
                        ui,
                        crate::video::fit(r.shrink(3.0), size.0, size.1),
                        preview,
                    );
                } else {
                    ui.painter().text(
                        r.center() - vec2(0.0, 12.0),
                        Align2::CENTER_CENTER,
                        gl("\u{E890}"),
                        FontId::new(30.0, icons()),
                        dim(),
                    );
                    ui.painter().text(
                        r.center() + vec2(0.0, 22.0),
                        Align2::CENTER_CENTER,
                        "Prévia desligada: \"Mostrar prévia\" exibe o que os amigos veem",
                        FontId::proportional(13.0),
                        dim(),
                    );
                }
                screen_tag(ui, r, "AO VIVO", live());
                ui.add_space(14.0);
                self.caption(
                    ui,
                    "Sua transmissão",
                    &format!("{}×{} · {}", size.0, size.1, enc),
                    |app, ui| {
                        let cur_on = app.cfg.cursor;
                        if toggle(ui, cur_on, "Cursor", 30.0)
                            .on_hover_text("Mostrar ou ocultar o cursor do mouse ao vivo")
                            .clicked()
                        {
                            app.cfg.cursor = !cur_on;
                            app.cfg.save();
                            if let Some(s) = app.sessions.get(app.cur) {
                                s.set_cursor(app.cfg.cursor);
                            }
                        }
                        let t = if on {
                            "\u{ED1A}  Ocultar prévia"
                        } else {
                            "\u{E890}  Mostrar prévia"
                        };
                        if ghost(ui, t, 30.0).clicked()
                            && let Some(s) = app.sessions.get(app.cur)
                        {
                            let c = ui.ctx().clone();
                            s.set_preview_repaint(!on, Arc::new(move || c.request_repaint()));
                        }
                    },
                );
            });

        if do_retry && let Some(s) = self.sessions.get(self.cur) {
            s.admission_retry();
        }
        if do_stop {
            self.stop();
            ui.ctx().request_repaint();
        } else if do_new_link {
            self.pending_new_link = Some(target_room);
            ui.ctx().request_repaint();
        }
    }
}

/// Warning label for one active call app. When several executables of the
/// same group are warned at once (e.g. Discord and DiscordPTB), include the
/// executable basename so each "Excluir" button identifies its exact target.
fn audio_warning_display_label(label: &str, exe: &str, shared_group: bool) -> String {
    if !shared_group {
        return label.to_string();
    }
    let exe = exe.trim();
    let base = exe.rsplit(['/', '\\']).next().unwrap_or(exe).trim();
    if base.is_empty() {
        label.to_string()
    } else {
        format!("{label} ({base})")
    }
}

fn audio_legacy_warning(ui: &mut egui::Ui) {
    egui::Frame::new()
        .fill(s2())
        .stroke(Stroke::new(1.0, warn()))
        .corner_radius(4)
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.label(
                RichText::new("Seu Windows não separa o som por app")
                    .size(12.5)
                    .color(warn()),
            );
        });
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

    fn render_audio_picker(app: &mut App) -> Vec<String> {
        app.active_audio_at = Some(std::time::Instant::now());
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(420.0, 1400.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| app.audio_picker(ui));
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
    fn audio_picker_summary_is_fixed_mono_and_pc_toggle_preserves_rule() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["discord.exe".into(), "ZOOM".into()];

        let texts = render_audio_picker(&mut app);
        assert!(
            texts.iter().any(|t| t == "SEM: DISCORD, ZOOM"),
            "resumo Exclude em mono: {texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("Escolher apps")));

        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.cfg.audio = AudioChoice::Apps(vec!["game.exe".into(), "Spotify.exe".into()]);
        app.audio_included_apps = vec!["game.exe".into(), "Spotify.exe".into()];
        let texts = render_audio_picker(&mut app);
        assert!(
            texts.iter().any(|t| t == "SÓ: GAME, SPOTIFY"),
            "resumo Include em mono: {texts:?}"
        );

        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_excluded_apps.clear();
        let texts = render_audio_picker(&mut app);
        assert!(
            texts.iter().any(|t| t == "SEM: APENAS INSTSCREEN"),
            "resumo Exclude vazio: {texts:?}"
        );

        app.cfg.audio_excluded_apps = vec!["discord".into(), "zoom".into()];
        app.set_audio_pc_enabled(false);
        assert_eq!(app.cfg.audio, AudioChoice::Off);
        assert_eq!(app.cfg.audio_app_mode, AudioAppMode::Exclude);
        assert_eq!(app.cfg.audio_excluded_apps, vec!["discord", "zoom"]);
        let texts = render_audio_picker(&mut app);
        assert!(!texts.iter().any(|t| t.starts_with("SEM:")));

        app.set_audio_pc_enabled(true);
        assert_eq!(app.cfg.audio, AudioChoice::Auto);
        let texts = render_audio_picker(&mut app);
        assert!(texts.iter().any(|t| t == "SEM: DISCORD, ZOOM"));

        app.audio_included_apps.clear();
        app.set_audio_app_mode(AudioAppMode::Include);
        app.set_audio_app_listed("game.exe", true);
        app.set_audio_pc_enabled(false);
        assert_eq!(app.cfg.audio, AudioChoice::Off);
        assert_eq!(app.audio_included_apps, vec!["game.exe".to_string()]);
        app.set_audio_pc_enabled(true);
        assert_eq!(app.cfg.audio, AudioChoice::Apps(vec!["game.exe".into()]));
    }

    #[test]
    fn active_call_app_warning_and_excluir_work_in_both_modes() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.active_audio_sessions = vec![("Teams.exe".into(), 0.8), ("Zoom.exe".into(), 0.4)];

        let warnings = crate::app::audio_calls_to_warn(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert_eq!(
            warnings.len(),
            1,
            "só o app fora da exclusão avisa: {warnings:?}"
        );
        assert!(exe_matches(&warnings[0].0, "Teams.exe"));
        let texts = render_audio_picker(&mut app);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Teams") && t.contains("vai aparecer na transmissão")),
            "aviso âmbar do Teams: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Excluir"));

        app.exclude_warned_audio_app("TEAMS.EXE");
        assert!(app.audio_app_is_listed("Teams.exe"));
        assert_eq!(app.cfg.audio, AudioChoice::Auto);
        let warnings = crate::app::audio_calls_to_warn(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert!(warnings.is_empty());
        let texts = render_audio_picker(&mut app);
        assert!(
            !texts
                .iter()
                .any(|t| t.contains("vai aparecer na transmissão"))
        );

        // Include: app de chamada marcado para incluir é detectado e "Excluir" o tira.
        app.set_audio_app_mode(AudioAppMode::Include);
        app.set_audio_app_listed("Teams.exe", true);
        app.set_audio_app_listed("Game.exe", true);
        let warnings = crate::app::audio_calls_to_warn(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert_eq!(
            warnings.len(),
            1,
            "Include avisa só app incluído: {warnings:?}"
        );
        assert!(exe_matches(&warnings[0].0, "Teams.exe"));
        let texts = render_audio_picker(&mut app);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Teams") && t.contains("vai aparecer na transmissão")),
            "aviso no modo Include: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Excluir"));

        app.exclude_warned_audio_app("teams");
        assert!(!app.audio_app_is_listed("Teams.exe"));
        assert!(app.audio_app_is_listed("Game.exe"));
        assert!(
            matches!(&app.cfg.audio, AudioChoice::Apps(l) if l.iter().any(|e| exe_matches(e, "game")) && !l.iter().any(|e| exe_matches(e, "teams")))
        );
        let warnings = crate::app::audio_calls_to_warn(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn ver_apps_shows_active_meter_and_included_or_excluded_state_without_instscreen() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.active_audio_sessions = vec![
            ("Discord.exe".into(), 0.6),
            ("Zoom.exe".into(), 0.4),
            ("instscreen.exe".into(), 0.9),
        ];

        let texts = render_audio_picker(&mut app);
        assert!(texts.iter().any(|t| t.contains("Ver apps")));
        assert!(!texts.iter().any(|t| t == "Tocando agora"));

        app.show_active_apps = true;
        let texts = render_audio_picker(&mut app);
        assert!(texts.iter().any(|t| t == "Tocando agora"), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("Discord")));
        assert!(texts.iter().any(|t| t.contains("Zoom")));
        assert!(
            texts.iter().any(|t| t.to_lowercase().contains("incluído")),
            "indicação de incluído: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.to_lowercase().contains("excluído")),
            "indicação de excluído: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t.eq_ignore_ascii_case("instscreen.exe")
                    || t.eq_ignore_ascii_case("instscreen")),
            "instscreen não aparece na lista de ativos: {texts:?}"
        );
    }

    #[test]
    fn lone_discord_exclusion_warns_and_excludes_discordptb_literally() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["discord".into()];
        app.active_audio_sessions = vec![("DiscordPTB.exe".into(), 0.7)];

        // Captura usa a lista literal: DiscordPTB não está excluído por causa de "discord".
        assert!(crate::app::audio_app_is_captured(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "DiscordPTB.exe"
        ));
        let warnings = crate::app::audio_calls_to_warn(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert_eq!(warnings.len(), 1, "DiscordPTB precisa avisar: {warnings:?}");
        assert!(exe_matches(&warnings[0].0, "DiscordPTB.exe"));

        app.show_active_apps = true;
        let texts = render_audio_picker(&mut app);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Discord") && t.contains("vai aparecer na transmissão")),
            "aviso âmbar do DiscordPTB: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Excluir"));
        assert!(texts.iter().any(|t| t.eq_ignore_ascii_case("incluído")));
        assert!(
            !texts.iter().any(|t| t.eq_ignore_ascii_case("excluído")),
            "DiscordPTB ainda não está excluído de fato: {texts:?}"
        );

        app.exclude_warned_audio_app("DiscordPTB.exe");
        assert!(
            app.cfg
                .audio_excluded_apps
                .iter()
                .any(|e| exe_matches(e, "discordptb")),
            "Excluir adiciona o executável ativo literal: {:?}",
            app.cfg.audio_excluded_apps
        );
        assert!(!crate::app::audio_app_is_captured(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "DiscordPTB.exe"
        ));
        assert!(!crate::app::audio_app_is_captured(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "Discord.exe"
        ));
        let warnings = crate::app::audio_calls_to_warn(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert!(
            warnings.is_empty(),
            "aviso some após excluir literal: {warnings:?}"
        );

        // Include também é literal: incluir "discord" não inclui DiscordPTB.
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.audio_included_apps = vec!["discord".into()];
        app.cfg.audio = AudioChoice::Apps(app.audio_included_apps.clone());
        assert!(!crate::app::audio_app_is_captured(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "DiscordPTB.exe"
        ));
        assert!(crate::app::audio_app_is_captured(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "Discord.exe"
        ));
        app.add_custom_audio_app("DiscordPTB.exe");
        assert!(
            app.audio_included_apps
                .iter()
                .any(|e| exe_matches(e, "discordptb"))
        );
        assert!(crate::app::audio_app_is_captured(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "DiscordPTB.exe"
        ));
        let warnings = crate::app::audio_calls_to_warn(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert_eq!(warnings.len(), 1, "aviso em Include: {warnings:?}");
        app.exclude_warned_audio_app("DiscordPTB.exe");
        assert!(!crate::app::audio_app_is_captured(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "DiscordPTB.exe"
        ));
        assert!(crate::app::audio_app_is_captured(
            AudioAppMode::Include,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            "Discord.exe"
        ));
        assert!(app.audio_app_is_listed("Discord.exe"));
        assert!(!app.audio_app_is_listed("DiscordPTB.exe"));
    }

    #[test]
    fn simultaneous_same_group_warnings_show_distinct_executables() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.active_audio_sessions =
            vec![("Discord.exe".into(), 0.9), ("DiscordPTB.exe".into(), 0.7)];

        let warnings = crate::app::audio_calls_to_warn(
            AudioAppMode::Exclude,
            &app.cfg.audio_excluded_apps,
            &app.audio_included_apps,
            &app.active_audio_sessions,
        );
        assert_eq!(
            warnings.len(),
            2,
            "dois avisos do grupo Discord: {warnings:?}"
        );
        let texts = render_audio_picker(&mut app);
        assert!(
            texts
                .iter()
                .any(|t| { t == "O Discord (Discord.exe) vai aparecer na transmissão" }),
            "rótulo com Discord.exe: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| { t == "O Discord (DiscordPTB.exe) vai aparecer na transmissão" }),
            "rótulo com DiscordPTB.exe: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t == "O Discord vai aparecer na transmissão"),
            "sem rótulo ambíguo: {texts:?}"
        );
        assert_eq!(
            texts.iter().filter(|t| *t == "Excluir").count(),
            2,
            "um botão Excluir por executável: {texts:?}"
        );
        assert_eq!(
            super::audio_warning_display_label("Discord", r"C:\Apps\Discord.exe", true),
            "Discord (Discord.exe)"
        );
        assert_eq!(
            super::audio_warning_display_label("Discord", "Discord.exe", false),
            "Discord"
        );
    }

    #[test]
    fn legacy_windows_audio_warning_text_is_available() {
        let mut app = App::test_fixture();
        assert!(!app.any_session_legacy_audio_fallback());
        assert!(!crate::app::legacy_audio_warning_state(&mut false, false));
        let mut seen = false;
        assert!(crate::app::legacy_audio_warning_state(&mut seen, true));
        assert!(crate::app::legacy_audio_warning_state(&mut seen, false));
        app.audio_legacy_fallback_seen = true;
        assert!(
            app.any_session_legacy_audio_fallback(),
            "aviso permanece mesmo sem sessões ativas depois de visto"
        );
        let texts = render_audio_picker(&mut app);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Seu Windows não separa o som por app")),
            "aviso legado na 1.2 após latch: {texts:?}"
        );

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(420.0, 200.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                super::audio_legacy_warning(ui);
            });
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for c in &output.shapes {
            collect_texts(&c.shape, &mut texts);
        }
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Seu Windows não separa o som por app")),
            "aviso legado do Windows: {texts:?}"
        );
    }

    #[test]
    fn summary_formatting_handles_case_and_empty_lists() {
        let defaults = default_call_apps();
        assert_eq!(
            crate::app::audio_summary(AudioAppMode::Exclude, &defaults, &[]),
            "SEM: DISCORD, TEAMSPEAK, MUMBLE, ZOOM, MICROSOFT TEAMS, SLACK, WHATSAPP, TELEGRAM, SKYPE, GUILDED"
        );
        assert_eq!(
            crate::app::audio_summary(AudioAppMode::Exclude, &["InstScreen.exe".into()], &[]),
            "SEM: APENAS INSTSCREEN"
        );
        assert_eq!(
            crate::app::audio_summary(AudioAppMode::Exclude, &[], &[]),
            "SEM: APENAS INSTSCREEN"
        );
        assert_eq!(
            crate::app::audio_summary(AudioAppMode::Include, &[], &[]),
            "SÓ: NENHUM APP"
        );
        assert_eq!(
            crate::app::audio_summary(
                AudioAppMode::Include,
                &[],
                &["game.exe".into(), "Spotify".into()]
            ),
            "SÓ: GAME, SPOTIFY"
        );
    }
}
