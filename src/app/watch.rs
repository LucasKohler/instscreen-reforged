//! "Assistir" tab: link entry form, full-bleed player, and multi-screen tile strip.

use eframe::egui::{self, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Stroke, Vec2, pos2, vec2};
use std::time::{Duration, Instant};

use super::theme::*;
use super::widgets::*;
use super::{App, SettingsTab, Tab};
use crate::viewer::Phase;

impl App {
    pub(super) fn watch_page(&mut self, ui: &mut egui::Ui) {
        let phase = self
            .focused()
            .map(|s| s.watch.phase())
            .filter(|_| !self.adding);
        if let Some(Phase::Live) = phase {
            return; // the player takes the whole area (see ui())
        }
        let area = ui.available_rect_before_wrap().shrink(24.0);
        let w = area.width().min(820.0);
        let h = (w * 9.0 / 16.0).min(area.height() - 56.0).max(320.0);
        let top = area.top() + ((area.height() - 56.0 - h) / 2.0).max(0.0);
        let mon = Rect::from_min_size(pos2(area.center().x - w / 2.0, top), vec2(w, h));
        screen(ui, mon, Stroke::new(1.0, LINE));
        let form_w = (w - 64.0).min(560.0);
        let connecting = matches!(phase, Some(Phase::Connecting(_)));
        let est = if connecting { 170.0 } else { 260.0 };
        let inner = Rect::from_min_size(
            pos2(
                mon.center().x - form_w / 2.0,
                mon.top() + ((h - est) / 2.0).max(16.0),
            ),
            vec2(form_w, h - 32.0),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                if let Some(Phase::Connecting(msg)) = &phase {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Spinner::new().size(34.0).color(ACC));
                        ui.add_space(6.0);
                        ui.label(dt(msg, 19.0));
                        ui.label(muted(
                            "A conexão é direta com o PC de quem transmite, criptografada.",
                            13.0,
                        ));
                        ui.add_space(6.0);
                        if ghost(ui, "Cancelar", 36.0).clicked() {
                            self.stop_watch(ui.ctx());
                        }
                    });
                    return;
                }
                if let Some(Phase::Ended { title, text }) = &phase {
                    egui::Frame::new()
                        .fill(LIVE_BG)
                        .stroke(Stroke::new(1.0, LIVE_LINE))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(sb(title, 14.0).color(LIVE_TX));
                            ui.label(RichText::new(text).size(13.0).color(TX));
                        });
                    ui.add_space(4.0);
                }
                ui.label(dt("Cole o link do seu amigo", 26.0));
                ui.add_space(-6.0);
                ui.label(muted("É o mesmo link que abre no navegador.", 14.0));
                ui.add_space(4.0);
                let ready = !self.watch_link.trim().is_empty();
                let label = if matches!(phase, Some(Phase::Ended { .. })) {
                    "\u{E72C}  Tentar de novo"
                } else {
                    "\u{E768}  Assistir"
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.watch_link)
                            .hint_text("https://…/#s=…&t=…")
                            .font(egui::TextStyle::Monospace)
                            .desired_width(ui.available_width() - 160.0)
                            .margin(vec2(12.0, 13.0)),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let go = ui
                        .add_enabled_ui(ready, |ui| primary(ui, label))
                        .inner
                        .clicked();
                    if ready && (go || enter) {
                        self.start_watch(ui.ctx());
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(muted("Seu nome", 13.0));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                            .hint_text("Amigo")
                            .char_limit(24)
                            .desired_width(180.0),
                    );
                    ui.label(muted("aparece para quem transmite", 12.5).color(DIM));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .link(RichText::new("Saída de áudio…").size(12.5))
                            .on_hover_text("Escolher fone ou caixa de som em Configurações")
                            .clicked()
                        {
                            self.open_settings(SettingsTab::Audio);
                        }
                    });
                });
                if self.adding {
                    ui.add_space(4.0);
                    if ghost(ui, "Voltar à tela", 34.0).clicked() {
                        self.adding = false;
                    }
                }
            },
        );
        let facts = Rect::from_min_size(pos2(mon.left(), mon.bottom() + 16.0), vec2(w, 24.0));
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(facts)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                facts_row(
                    ui,
                    &[
                        (I_LOCK, "Direto e criptografado", "nada passa por servidor"),
                        (I_BOLT, "Menos atraso", "buffer mínimo"),
                        (I_FULL, "Tela cheia", "F11 ou duplo clique"),
                    ],
                );
            },
        );
    }

    /// Full-bleed video with auto-hiding controls.
    pub(super) fn player(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.watches.get(self.focus) else {
            return;
        };
        let (w, view) = (&s.watch, s.view.clone());
        let full = ui.max_rect();
        let st = w.stats.lock().unwrap().clone();
        let rect = crate::video::fit(full, st.w, st.h);
        let resp = ui.interact(full, ui.scope_id().with("video"), Sense::click());
        view.paint(ui, rect, w.frame.clone());

        let (moved, f11, esc) = ui.input(|i| {
            (
                i.pointer.delta() != Vec2::ZERO || i.pointer.any_pressed(),
                i.key_pressed(egui::Key::F11),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if moved {
            self.last_move = Instant::now();
        }
        let toggle_fs = resp.double_clicked() || f11 || (esc && self.fullscreen);
        let show_ui = self.last_move.elapsed() < Duration::from_millis(2500);
        if show_ui {
            ui.ctx().request_repaint_after(Duration::from_millis(2600));
        }
        if !show_ui && self.fullscreen {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }
        if let Some(e) = view.error() {
            ui.painter().text(
                full.center(),
                Align2::CENTER_CENTER,
                e,
                FontId::proportional(15.0),
                WARN,
            );
        } else if st.w == 0 {
            ui.painter().text(
                full.center(),
                Align2::CENTER_CENTER,
                "Esperando o primeiro quadro…",
                FontId::proportional(15.0),
                MUT,
            );
        }

        // top: live badge + stats
        let mut top = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(full.shrink(16.0))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        if show_ui || self.show_stats {
            top.horizontal(|ui| {
                live_pill(ui, "AO VIVO");
                if !st.route.is_empty() {
                    egui::Frame::new()
                        .fill(Color32::from_black_alpha(150))
                        .corner_radius(3)
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("Conexão direta · {}", st.route))
                                    .size(12.5)
                                    .color(TX),
                            );
                        });
                }
            });
        }
        if self.show_stats {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(0x14, 0x16, 0x19, 225))
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(6)
                .inner_margin(10)
                .show(&mut top, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{}×{} · {:.0} fps\n{:.1} Mbps · H.264\nrtt {} · travadas {}",
                            st.w,
                            st.h,
                            st.fps,
                            st.kbps as f32 / 1000.0,
                            st.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("?".into()),
                            st.freezes
                        ))
                        .monospace()
                        .size(12.0),
                    );
                });
        }

        // bottom: the transport bar
        let mut leave = false;
        if show_ui {
            let bar = Rect::from_min_max(pos2(full.left(), full.bottom() - 64.0), full.max);
            ui.painter().rect_filled(
                bar,
                0,
                Color32::from_rgba_unmultiplied(0x1B, 0x1E, 0x22, 240),
            );
            ui.painter()
                .hline(bar.x_range(), bar.top(), Stroke::new(1.0, LINE));
            let mut b = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(bar.shrink2(vec2(18.0, 12.0)))
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            b.spacing_mut().item_spacing.x = 10.0;
            b.label(icon(
                if self.cfg.stream_volume == 0.0 {
                    "\u{E74F}"
                } else {
                    "\u{E767}"
                },
                16.0,
                TX,
            ));
            b.spacing_mut().interact_size.y = 18.0;
            let narrow = bar.width() < 760.0;
            b.spacing_mut().slider_width = if narrow { 80.0 } else { 140.0 };
            let mut vol = self.cfg.stream_volume * 100.0;
            let vr = b
                .add(egui::Slider::new(&mut vol, 0.0..=100.0).show_value(false))
                .on_hover_text("Volume da transmissão");
            if vr.changed() {
                self.cfg.stream_volume = vol / 100.0;
                w.set_volume(self.cfg.stream_volume);
            }
            if vr.drag_stopped() {
                self.cfg.save();
            }
            if !narrow && let Some(n) = self.stream_name(&s.link) {
                b.add_space(6.0);
                b.label(dt(format!("Tela de {n}"), 14.5));
            }
            b.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if ghost(ui, if narrow { "\u{E711}" } else { "Sair" }, 38.0)
                    .on_hover_text("Parar de assistir")
                    .clicked()
                {
                    leave = true;
                }
                let (fs_icon, fs_text) = if self.fullscreen {
                    ("\u{E73F}", "\u{E73F}  Sair da tela cheia")
                } else {
                    ("\u{E740}", "\u{E740}  Tela cheia")
                };
                if ghost(ui, if narrow { fs_icon } else { fs_text }, 38.0)
                    .on_hover_text("Tela cheia (F11 ou dois cliques)")
                    .clicked()
                {
                    if self.pip {
                        self.set_pip(ui.ctx(), false);
                    }
                    self.fullscreen = !self.fullscreen;
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                }
                if toggle(
                    ui,
                    self.pip,
                    if narrow {
                        "\u{E8A7}"
                    } else {
                        "\u{E8A7}  Mini janela"
                    },
                    38.0,
                )
                .on_hover_text("Mini player flutuante sempre no topo (PiP)")
                .clicked()
                {
                    let next = !self.pip;
                    self.set_pip(ui.ctx(), next);
                }
                if self.tab == Tab::Watch
                    && ghost(
                        ui,
                        if narrow {
                            "\u{E710}"
                        } else {
                            "\u{E710}  Mais uma tela"
                        },
                        38.0,
                    )
                    .on_hover_text("Assistir mais uma tela")
                    .clicked()
                {
                    self.adding = true;
                }
                if toggle(
                    ui,
                    self.show_stats,
                    if narrow {
                        "\u{E9D9}"
                    } else {
                        "\u{E9D9}  Estatísticas"
                    },
                    38.0,
                )
                .on_hover_text("Estatísticas da conexão")
                .clicked()
                {
                    self.show_stats = !self.show_stats;
                }
            });
        }
        self.tiles(ui, full);
        if toggle_fs {
            self.fullscreen = if esc { false } else { !self.fullscreen };
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }
        if leave {
            self.cfg.save();
            self.stop_watch(ui.ctx());
        }
    }

    /// The other screens being watched, small on the right of the player. Click one to focus; × leaves.
    fn tiles(&mut self, ui: &mut egui::Ui, full: Rect) {
        if self.watches.len() < 2 {
            return;
        }
        let tw = (full.width() * 0.22).clamp(120.0, 240.0);
        let size = vec2(tw, tw * 9.0 / 16.0);
        let mut pos = pos2(full.right() - 12.0 - size.x, full.top() + 12.0);
        let (mut focus, mut close) = (None, None);
        for (i, s) in self.watches.iter().enumerate() {
            if i == self.focus {
                continue;
            }
            if pos.y + size.y > full.bottom() - 80.0 {
                break;
            }
            let r = Rect::from_min_size(pos, size);
            pos.y += size.y + 8.0;
            let p = ui.painter();
            p.rect_filled(r, 8, Color32::BLACK);
            let st = s.watch.stats.lock().unwrap().clone();
            s.view
                .paint(ui, crate::video::fit(r, st.w, st.h), s.watch.frame.clone());
            let resp = ui.interact(r, ui.scope_id().with(("tile", &s.link)), Sense::click());
            let p = ui.painter();
            p.rect_stroke(
                r,
                8,
                Stroke::new(1.0, if resp.hovered() { ACC } else { LINE }),
                egui::StrokeKind::Inside,
            );
            let name = self
                .stream_name(&s.link)
                .unwrap_or_else(|| format!("Tela {}", i + 1));
            let label = match s.watch.phase() {
                Phase::Live if st.w > 0 => name,
                Phase::Ended { title, .. } => format!("{name} · {title}"),
                _ => format!("{name} · conectando…"),
            };
            let bar = Rect::from_min_max(pos2(r.left(), r.bottom() - 22.0), r.max);
            p.rect_filled(bar, 0, Color32::from_rgba_unmultiplied(5, 6, 8, 170));
            p.text(
                pos2(bar.left() + 8.0, bar.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(12.0),
                TX,
            );
            let x = Rect::from_min_size(pos2(r.right() - 26.0, r.top() + 4.0), vec2(22.0, 22.0));
            let xr = ui.interact(x, ui.scope_id().with(("tile-x", &s.link)), Sense::click());
            if resp.hovered() || xr.hovered() {
                ui.painter().circle_filled(
                    x.center(),
                    11.0,
                    Color32::from_rgba_unmultiplied(5, 6, 8, 200),
                );
                ui.painter().text(
                    x.center(),
                    Align2::CENTER_CENTER,
                    "\u{E711}",
                    FontId::new(10.0, icons()),
                    TX,
                );
            }
            if xr.on_hover_text("Parar de assistir esta tela").clicked() {
                close = Some(i);
            } else if resp.on_hover_text("Focar esta tela").clicked() {
                focus = Some(i);
            }
        }
        if let Some(i) = close {
            self.close_stream(i);
        } else if let Some(i) = focus {
            self.set_focus(i);
        }
    }
}
