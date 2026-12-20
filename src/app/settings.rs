//! "Configurações" (3.3): preferências com autosave, áudio do PC, abertura com
//! o Windows e o convite fixo da sala com confirmação antes de rotacionar.

use eframe::egui::{self, Align, Color32, FontId, Layout, Margin, RichText, Stroke, vec2};
use std::time::{Duration, Instant};

use super::App;
use super::SettingsTab;
use super::theme::*;
use super::widgets::*;
use crate::config::AudioChoice;

const SAVE_FEEDBACK_MS: u64 = 1_500;
const SAVE_AT_KEY: &str = "instscreen-settings-saved-at";
const PENDING_LINK_KEY: &str = "instscreen-settings-pending-new-link";
#[cfg(test)]
const TEST_SAVE_PATH_KEY: &str = "instscreen-settings-test-save-path";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QualityChoice {
    Auto,
    P1080_60,
    P720_30,
}

const QUALITY_OPTIONS: [(&str, QualityChoice); 3] = [
    ("AUTO", QualityChoice::Auto),
    ("1080p60", QualityChoice::P1080_60),
    ("720p30", QualityChoice::P720_30),
];

fn quality_choice(cfg: &crate::config::AppConfig) -> QualityChoice {
    if cfg.quality_auto && cfg.preset >= 2 {
        QualityChoice::Auto
    } else if cfg.preset == 0 {
        QualityChoice::P720_30
    } else {
        QualityChoice::P1080_60
    }
}

fn quality_hint(choice: QualityChoice) -> &'static str {
    match choice {
        QualityChoice::Auto => "No AUTO, cada amigo recebe o que o PC e a internet dele aguentam.",
        QualityChoice::P1080_60 => "1080p a 60 fps; a taxa se adapta à internet de cada amigo.",
        QualityChoice::P720_30 => "720p a 30 fps; mais leve para internet lenta ou PC modesto.",
    }
}

fn pc_audio_enabled(cfg: &crate::config::AppConfig) -> bool {
    !matches!(cfg.audio, AudioChoice::Off)
}

fn sanitize_viewer_name_live(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(24).collect()
}

fn sanitize_viewer_name(name: &str) -> String {
    sanitize_viewer_name_live(name.trim())
}

/// Pure visibility policy: the "Abrir com o Windows" card exists only on
/// Windows; on Linux the field is completely hidden.
fn open_with_windows_visible(windows: bool) -> bool {
    windows
}

fn open_with_windows_supported() -> bool {
    open_with_windows_visible(cfg!(windows))
}

/// Login item for `Abrir com o Windows`: a per-user Run entry under HKCU.
#[cfg(windows)]
fn sync_open_with_windows(enabled: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE: &str = "instScreen";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if enabled {
        let exe = std::env::current_exe()
            .map_err(|e| format!("não foi possível localizar o executável ({e})"))?;
        let value = format!("\"{}\"", exe.to_string_lossy());
        let status = Command::new("reg.exe")
            .args([
                "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &value, "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("não foi possível chamar o reg.exe ({e})"))?;
        if !status.success() {
            return Err("o Windows recusou o registro de inicialização".into());
        }
        return Ok(());
    }

    let query = Command::new("reg.exe")
        .args(["query", RUN_KEY, "/v", RUN_VALUE])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("não foi possível chamar o reg.exe ({e})"))?;
    if !query.success() {
        return Ok(());
    }
    let status = Command::new("reg.exe")
        .args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("não foi possível chamar o reg.exe ({e})"))?;
    if !status.success() {
        return Err("o Windows recusou remover a inicialização automática".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn sync_open_with_windows(_enabled: bool) -> Result<(), String> {
    Err("Disponível apenas no Windows.".into())
}

fn save_feedback_visible(elapsed: Duration) -> bool {
    elapsed < Duration::from_millis(SAVE_FEEDBACK_MS)
}

fn mark_saved(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique(SAVE_AT_KEY), Instant::now()));
    ctx.request_repaint_after(Duration::from_millis(SAVE_FEEDBACK_MS));
}

fn pending_link_id() -> egui::Id {
    egui::Id::unique(PENDING_LINK_KEY)
}

fn set_pending_link(ctx: &egui::Context, pending: bool) {
    ctx.data_mut(|d| d.insert_temp(pending_link_id(), pending));
    ctx.request_repaint();
}

#[cfg(test)]
fn remember_test_save_path(ctx: &egui::Context, path: &std::path::Path) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique(TEST_SAVE_PATH_KEY), path.to_path_buf()));
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(FontId::new(11.5, mono()))
            .color(muted_fg()),
    );
}

fn settings_card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ChamferFrame::new(surface())
        .stroke(Stroke::new(1.0, border()))
        .cut(14.0)
        .margin(Margin::symmetric(22, 20))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            add(ui)
        })
        .inner
}

fn saved_badge(ui: &mut egui::Ui, active: bool) {
    let fill = if active {
        Color32::from_rgba_unmultiplied(accent().r(), accent().g(), accent().b(), 30)
    } else {
        Color32::TRANSPARENT
    };
    let stroke = if active {
        Stroke::new(1.0, accent())
    } else {
        Stroke::new(1.0, border())
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(4)
        .inner_margin(Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.label(
                RichText::new("✓ SALVO")
                    .font(FontId::new(11.5, mono()))
                    .color(if active { accent() } else { dim() }),
            );
        });
}

fn quality_option(ui: &mut egui::Ui, label: &str, selected: bool, width: f32) -> egui::Response {
    let enabled = ui.is_enabled();
    let job = rich(label, 13.0, if selected { ink() } else { tx() });
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(
        egui::Button::new(job)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(width, 46.0)),
    );
    let hovered = enabled && response.hovered();
    let rect = response.rect;
    let mut shapes = Vec::new();
    if selected {
        let glow = rect.expand(4.0);
        shapes.push(egui::Shape::convex_polygon(
            chamfer_polygon(glow, 13.0),
            Color32::from_rgba_unmultiplied(accent().r(), accent().g(), accent().b(), 30),
            Stroke::NONE,
        ));
    }
    let fill = if selected {
        accent()
    } else if hovered {
        s3()
    } else {
        input()
    };
    let stroke = if selected {
        Stroke::new(1.0, accent_hi())
    } else if hovered {
        Stroke::new(1.0, accent())
    } else {
        Stroke::new(1.0, border())
    };
    shapes.push(egui::Shape::convex_polygon(
        chamfer_polygon(rect, 10.0),
        fill,
        stroke,
    ));
    if response.has_focus() {
        shapes.push(egui::Shape::convex_polygon(
            chamfer_polygon(rect.expand(2.0), 11.0),
            Color32::TRANSPARENT,
            Stroke::new(1.5, accent_hi()),
        ));
    }
    ui.painter().set(bg_idx, egui::Shape::Vec(shapes));
    let accessible = label.to_string();
    response.widget_info(move || {
        egui::WidgetInfo::selected(
            egui::Role::RadioButton,
            enabled,
            selected,
            accessible.clone(),
        )
    });
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn settings_switch(ui: &mut egui::Ui, on: bool, label: &str) -> egui::Response {
    let enabled = ui.is_enabled();
    let response = ui.add(
        egui::Button::new("")
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(64.0, 36.0)),
    );
    let rect = response.rect;
    let p = ui.painter();
    p.rect_filled(rect, 4, input());
    if on {
        p.rect_filled(
            rect,
            4,
            Color32::from_rgba_unmultiplied(accent().r(), accent().g(), accent().b(), 40),
        );
    }
    let border = if on {
        accent()
    } else if response.hovered() {
        accent_hi()
    } else {
        border()
    };
    p.rect_stroke(rect, 4, Stroke::new(1.0, border), egui::StrokeKind::Inside);
    let knob_x = if on {
        rect.right() - 18.0
    } else {
        rect.left() + 18.0
    };
    let knob = egui::Rect::from_center_size(egui::pos2(knob_x, rect.center().y), vec2(24.0, 24.0));
    p.rect_filled(knob, 2, if on { accent() } else { dim() });
    if response.has_focus() {
        p.rect_stroke(
            rect.expand(2.0),
            5,
            Stroke::new(1.5, accent_hi()),
            egui::StrokeKind::Inside,
        );
    }
    let accessible = label.to_string();
    response.widget_info(move || {
        egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, on, accessible.clone())
    });
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn link_action_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let enabled = ui.is_enabled();
    let job = rich(label, 12.5, bg());
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(
        egui::Button::new(job)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(112.0, 44.0)),
    );
    let hovered = enabled && response.hovered();
    let rect = response.rect;
    let mut shapes = vec![egui::Shape::convex_polygon(
        chamfer_polygon(rect.expand(4.0), 13.0),
        Color32::from_rgba_unmultiplied(info().r(), info().g(), info().b(), 34),
        Stroke::NONE,
    )];
    let fill = if hovered {
        Color32::from_rgb(
            info().r().saturating_add(18),
            info().g().saturating_add(10),
            info().b(),
        )
    } else {
        info()
    };
    shapes.push(egui::Shape::convex_polygon(
        chamfer_polygon(rect, 10.0),
        fill,
        Stroke::new(1.0, if hovered { tx() } else { info() }),
    ));
    if response.has_focus() {
        shapes.push(egui::Shape::convex_polygon(
            chamfer_polygon(rect.expand(2.0), 11.0),
            Color32::TRANSPARENT,
            Stroke::new(1.5, tx()),
        ));
    }
    ui.painter().set(bg_idx, egui::Shape::Vec(shapes));
    let accessible = label.to_string();
    response.widget_info(move || {
        egui::WidgetInfo::labeled(egui::Role::Button, enabled, accessible.clone())
    });
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

impl App {
    fn save_settings(&mut self, ctx: &egui::Context) {
        #[cfg(test)]
        {
            if let Some(path) =
                ctx.data(|d| d.get_temp::<std::path::PathBuf>(egui::Id::unique(TEST_SAVE_PATH_KEY)))
            {
                self.cfg.save_to(&path);
                mark_saved(ctx);
                return;
            }
        }
        self.cfg.save();
        mark_saved(ctx);
    }

    fn saved_recently(&self, ctx: &egui::Context) -> bool {
        ctx.data(|d| d.get_temp::<Instant>(egui::Id::unique(SAVE_AT_KEY)))
            .is_some_and(|at| save_feedback_visible(at.elapsed()))
    }

    fn apply_name_edit(&mut self, ctx: &egui::Context, finished: bool) -> bool {
        let cleaned = if finished {
            sanitize_viewer_name(&self.cfg.viewer_name)
        } else {
            sanitize_viewer_name_live(&self.cfg.viewer_name)
        };
        let changed = cleaned != self.cfg.viewer_name;
        self.cfg.viewer_name = cleaned;
        if changed || finished {
            self.save_settings(ctx);
            true
        } else {
            false
        }
    }

    fn apply_quality(&mut self, choice: QualityChoice, ctx: &egui::Context) -> bool {
        let (quality_auto, preset) = match choice {
            QualityChoice::Auto => (true, 2),
            QualityChoice::P1080_60 => (false, 2),
            QualityChoice::P720_30 => (false, 0),
        };
        let changed = self.cfg.quality_auto != quality_auto || self.cfg.preset != preset;
        if changed {
            self.cfg.quality_auto = quality_auto;
            self.cfg.preset = preset;
            self.save_settings(ctx);
        }
        changed
    }

    fn set_pc_audio_capture(&mut self, enabled: bool, ctx: &egui::Context) -> bool {
        if pc_audio_enabled(&self.cfg) == enabled {
            return false;
        }
        self.cfg.audio = if enabled {
            AudioChoice::Auto
        } else {
            AudioChoice::Off
        };
        self.save_settings(ctx);
        true
    }

    fn toggle_open_with_windows(&mut self, ctx: &egui::Context) -> bool {
        if !open_with_windows_supported() {
            return false;
        }
        let next = !self.cfg.open_with_windows;
        match sync_open_with_windows(next) {
            Ok(()) => {
                self.cfg.open_with_windows = next;
                self.error = None;
                self.save_settings(ctx);
                true
            }
            Err(e) => {
                self.error = Some(format!(
                    "Não foi possível alterar a abertura com o Windows: {e}."
                ));
                ctx.request_repaint();
                false
            }
        }
    }

    fn copy_settings_link(&mut self, ctx: &egui::Context) -> Option<String> {
        let link = self.fixed_invite()?;
        ctx.copy_text(link.clone());
        self.copied = Some((link.clone(), Instant::now()));
        ctx.request_repaint_after(Duration::from_secs(2));
        Some(link)
    }

    fn request_link_change(&self, ctx: &egui::Context) {
        set_pending_link(ctx, true);
    }

    fn pending_link_change(&self, ctx: &egui::Context) -> bool {
        ctx.data(|d| d.get_temp::<bool>(pending_link_id()))
            .unwrap_or(false)
    }

    fn resolve_link_change(&mut self, ctx: &egui::Context, confirmed: bool) {
        set_pending_link(ctx, false);
        if confirmed {
            self.confirm_link_rotation(ctx);
        }
    }

    fn confirm_link_rotation(&mut self, ctx: &egui::Context) {
        let Some(target) = self.owner.as_ref().map(|owner| owner.room().clone()) else {
            self.error = Some("O link fixo não está disponível para troca nesta janela.".into());
            ctx.request_repaint();
            return;
        };
        if self.sessions.iter().any(|session| session.room == target) {
            self.rotate_link_for(&target);
            if self
                .owner
                .as_ref()
                .is_some_and(|owner| owner.room() != &target)
            {
                mark_saved(ctx);
            }
            ctx.request_repaint();
            return;
        }
        let result = {
            let Some(owner) = self.owner.as_mut() else {
                return;
            };
            owner.prefer_brokers(self.cfg.brokers.clone());
            owner.rotate(&mut self.cfg)
        };
        match result {
            Ok(()) => {
                self.error = None;
                mark_saved(ctx);
            }
            Err(e) => {
                self.error = Some(format!(
                    "Não foi possível salvar o novo link. O convite atual continua valendo. ({e:#})"
                ));
            }
        }
        ctx.request_repaint();
    }

    pub(super) fn settings_page(&mut self, ui: &mut egui::Ui) {
        // The shared widgets/theme modules still expose legacy hooks used by
        // other tabs; keep them referenced while 3.3 uses the reference layout.
        let _ = (
            channel_row,
            SettingsTab::Stream,
            I_BROADCAST,
            acc_hi(),
            &self.hotkey_status,
        );

        let ctx = ui.ctx().clone();
        let saved_active = self.saved_recently(&ctx);
        let mut copy_clicked = false;
        let mut regen_clicked = false;

        egui::ScrollArea::vertical()
            .id_salt("settings-body")
            .auto_shrink(false)
            .show(ui, |ui| {
                let avail = ui.available_width();
                let col = avail.min(672.0);
                let side = ((avail - col) * 0.5).max(0.0);
                ui.horizontal_top(|ui| {
                    ui.add_space(side);
                    ui.vertical(|ui| {
                        ui.set_width(col);
                        ui.spacing_mut().item_spacing.y = 20.0;

                        ui.horizontal(|ui| {
                            ui.label(dt("CONFIGURAÇÕES", 20.0));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                saved_badge(ui, saved_active);
                            });
                        });
                        self.name_card(ui);
                        self.quality_card(ui);
                        self.audio_card(ui);
                        if open_with_windows_supported() {
                            self.windows_card(ui);
                        }
                        self.link_card(ui, &mut copy_clicked, &mut regen_clicked);
                        ui.add_space(2.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "v{} · P2P · SEM SERVIDOR",
                                    env!("CARGO_PKG_VERSION")
                                ))
                                .font(FontId::new(11.0, mono()))
                                .color(dim()),
                            );
                        });
                        ui.add_space(6.0);
                    });
                });
            });

        if copy_clicked {
            self.copy_settings_link(&ctx);
        }
        if regen_clicked {
            self.request_link_change(&ctx);
        }
        if self.pending_link_change(&ctx) {
            self.settings_new_link_dialog(&ctx);
        }
    }

    fn name_card(&mut self, ui: &mut egui::Ui) {
        let mut edited = false;
        let mut finished = false;
        settings_card(ui, |ui| {
            field_label(ui, "SEU NOME");
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.cfg.viewer_name)
                    .hint_text("Amigo")
                    .char_limit(24)
                    .desired_width(f32::INFINITY)
                    .font(FontId::new(17.0, body()))
                    .margin(vec2(14.0, 12.0)),
            );
            ui.label(muted("Aparece para quem assiste", 13.0));
            edited = response.changed();
            finished = response.lost_focus();
        });
        if edited || finished {
            let ctx = ui.ctx().clone();
            self.apply_name_edit(&ctx, finished);
        }
    }

    fn quality_card(&mut self, ui: &mut egui::Ui) {
        let current = quality_choice(&self.cfg);
        let mut picked = None;
        settings_card(ui, |ui| {
            field_label(ui, "QUALIDADE");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let gap = 20.0;
                let width = ((ui.available_width() - gap) / 3.0).max(84.0);
                for (label, choice) in QUALITY_OPTIONS {
                    if quality_option(ui, label, current == choice, width).clicked() {
                        picked = Some(choice);
                    }
                }
            });
            ui.label(muted(quality_hint(current), 13.0));
        });
        if let Some(choice) = picked {
            let ctx = ui.ctx().clone();
            self.apply_quality(choice, &ctx);
        }
    }

    fn audio_card(&mut self, ui: &mut egui::Ui) {
        let on = pc_audio_enabled(&self.cfg);
        let mut clicked = false;
        settings_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    field_label(ui, "ÁUDIO DO PC");
                    ui.label(sb("Capturar som do sistema", 15.5).color(tx()));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if settings_switch(ui, on, "Áudio do PC").clicked() {
                        clicked = true;
                    }
                });
            });
        });
        if clicked {
            let ctx = ui.ctx().clone();
            self.set_pc_audio_capture(!on, &ctx);
        }
    }

    fn windows_card(&mut self, ui: &mut egui::Ui) {
        let on = self.cfg.open_with_windows;
        let mut clicked = false;
        settings_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    field_label(ui, "ABRIR COM O WINDOWS");
                    ui.label(muted("Sua sala fica online assim que o PC liga", 13.0));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if settings_switch(ui, on, "Abrir com o Windows").clicked() {
                        clicked = true;
                    }
                });
            });
        });
        if clicked {
            let ctx = ui.ctx().clone();
            self.toggle_open_with_windows(&ctx);
        }
    }

    fn link_card(&self, ui: &mut egui::Ui, copy_clicked: &mut bool, regen_clicked: &mut bool) {
        let link = self.fixed_invite();
        let copied = link.as_ref().is_some_and(|value| self.was_copied(value));
        settings_card(ui, |ui| {
            field_label(ui, "LINK DA SALA");
            if let Some(link) = link.as_deref() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let copy_w = 112.0;
                    let field_w = (ui.available_width() - copy_w - 8.0).max(120.0);
                    egui::Frame::new()
                        .fill(input())
                        .stroke(Stroke::new(1.0, border()))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(12, 12))
                        .show(ui, |ui| {
                            ui.set_width((field_w - 24.0).max(40.0));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(link)
                                        .font(FontId::new(12.5, mono()))
                                        .color(info()),
                                )
                                .truncate()
                                .selectable(true),
                            );
                        });
                    if link_action_button(ui, if copied { "COPIADO!" } else { "COPIAR" }).clicked()
                    {
                        *copy_clicked = true;
                    }
                });
                ui.add_space(2.0);
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("GERAR NOVO LINK")
                                .font(FontId::new(11.5, mono()))
                                .color(magenta_tx()),
                        )
                        .frame(false),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    *regen_clicked = true;
                }
            } else {
                ui.label(muted(
                    "Disponível quando este app é o dono da sala fixa.",
                    13.0,
                ));
            }
        });
    }

    fn settings_new_link_dialog(&mut self, ctx: &egui::Context) {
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
                    "Esta é a sala fixa salva: o novo par será salvo antes de encerrar o acesso anterior.",
                    13.0,
                ))
                .wrap(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if danger(ui, "Gerar novo link", 36.0).clicked() {
                    confirm = true;
                }
                if ghost(ui, "Cancelar", 36.0).clicked() {
                    cancel = true;
                }
            });
        });
        if cancel || !open {
            self.resolve_link_change(ctx, false);
            return;
        }
        if confirm {
            self.resolve_link_change(ctx, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AudioChoice};
    use crate::relay::RelayConfig;
    use crate::relay::simulated_broker::SimulatedBroker;

    fn disk(path: &std::path::Path) -> AppConfig {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn temp_profile(
        tag: &str,
        ctx: &egui::Context,
    ) -> (App, std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-settings-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        remember_test_save_path(ctx, &path);
        let mut app = App::test_fixture();
        app.cfg.viewer_name = "Amigo".into();
        app.cfg.save_to(&path);
        (app, dir, path)
    }

    fn with_owner(app: &mut App, path: &std::path::Path) -> SimulatedBroker {
        let broker = SimulatedBroker::start();
        let owner = super::super::OwnerPresence::enter(
            &mut app.cfg,
            path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .expect("dono da sala fixa")
        .expect("lease da sala fixa");
        app.owner = Some(owner);
        broker
    }

    #[test]
    fn name_edit_sanitizes_persists_and_shows_saved_feedback() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("name", &ctx);
        assert_eq!(sanitize_viewer_name("  Lu\u{7}cas\t "), "Lucas");
        assert_eq!(sanitize_viewer_name_live(" A\u{1}B\n "), " AB ");

        app.cfg.viewer_name = "  Lu\u{7}cas\t ".into();
        assert!(app.apply_name_edit(&ctx, true));
        assert_eq!(app.cfg.viewer_name, "Lucas");
        assert_eq!(disk(&path).viewer_name, "Lucas");
        assert!(app.saved_recently(&ctx));

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_change_persists_and_resets_saved_feedback() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("quality", &ctx);
        assert_eq!(quality_choice(&app.cfg), QualityChoice::Auto);
        let legacy = crate::config::AppConfig::parse(r#"{"preset":0}"#).unwrap();
        assert_eq!(quality_choice(&legacy), QualityChoice::P720_30);

        assert!(app.apply_quality(QualityChoice::P720_30, &ctx));
        assert!(!app.cfg.quality_auto);
        assert_eq!(app.cfg.preset, 0);
        let saved = disk(&path);
        assert!(!saved.quality_auto);
        assert_eq!(saved.preset, 0);
        assert_eq!(quality_choice(&saved), QualityChoice::P720_30);
        assert!(app.saved_recently(&ctx));

        assert!(app.apply_quality(QualityChoice::Auto, &ctx));
        assert!(app.cfg.quality_auto);
        assert_eq!(app.cfg.preset, 2);
        assert!(disk(&path).quality_auto);
        assert_eq!(quality_choice(&app.cfg), QualityChoice::Auto);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pc_audio_toggle_persists_and_resets_saved_feedback() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("audio", &ctx);

        assert!(app.set_pc_audio_capture(false, &ctx));
        assert!(matches!(app.cfg.audio, AudioChoice::Off));
        assert!(matches!(disk(&path).audio, AudioChoice::Off));
        assert!(app.saved_recently(&ctx));

        assert!(app.set_pc_audio_capture(true, &ctx));
        assert!(matches!(app.cfg.audio, AudioChoice::Auto));
        assert!(matches!(disk(&path).audio, AudioChoice::Auto));

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_feedback_is_bright_then_expires() {
        let ctx = egui::Context::default();
        let (mut app, dir, _path) = temp_profile("feedback", &ctx);
        assert!(!app.saved_recently(&ctx));
        assert!(save_feedback_visible(std::time::Duration::ZERO));
        assert!(!save_feedback_visible(std::time::Duration::from_millis(
            SAVE_FEEDBACK_MS + 1
        )));
        assert!(save_feedback_visible(std::time::Duration::from_millis(
            SAVE_FEEDBACK_MS - 1
        )));

        app.cfg.viewer_name = "Ana".into();
        assert!(app.apply_name_edit(&ctx, true));
        assert!(app.saved_recently(&ctx));

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_with_windows_is_visible_only_on_windows() {
        assert!(open_with_windows_visible(true));
        assert!(!open_with_windows_visible(false));
        assert_eq!(open_with_windows_supported(), cfg!(windows));
    }

    #[test]
    fn copy_fixed_link_emits_clipboard_command_and_feedback() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("copy", &ctx);
        let _broker = with_owner(&mut app, &path);
        let expected = app.fixed_invite().expect("convite fixo");
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(640.0, 480.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            assert_eq!(
                app.copy_settings_link(ctx).as_deref(),
                Some(expected.as_str())
            );
        });
        output.textures_delta.clear();
        let copied: Vec<&str> = output
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(copied, vec![expected.as_str()]);
        assert!(app.was_copied(&expected));

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_new_link_keeps_room_token_and_disk_untouched() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("cancel-link", &ctx);
        let _broker = with_owner(&mut app, &path);
        let old_link = app.fixed_invite().expect("convite antigo");
        let old_room = app.cfg.room.clone().expect("sala persistida");
        let old_disk = std::fs::read_to_string(&path).unwrap();

        app.request_link_change(&ctx);
        assert!(app.pending_link_change(&ctx));
        app.resolve_link_change(&ctx, false);
        assert!(!app.pending_link_change(&ctx));
        assert_eq!(app.fixed_invite().as_deref(), Some(old_link.as_str()));
        assert_eq!(app.cfg.room.as_ref(), Some(&old_room));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old_disk);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_page_renders_reference_sections_without_panicking() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("render", &ctx);
        let _broker = with_owner(&mut app, &path);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(900.0, 720.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.settings_page(ui));
        });
        output.textures_delta.clear();

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirmed_new_link_rotates_room_and_invalidates_old_token() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("confirm-link", &ctx);
        let _broker = with_owner(&mut app, &path);
        let old_link = app.fixed_invite().expect("convite antigo");
        let old_room = app.cfg.room.clone().expect("sala persistida");
        let old_token = old_room.token.clone();

        app.request_link_change(&ctx);
        assert!(app.pending_link_change(&ctx));
        app.resolve_link_change(&ctx, true);
        assert!(!app.pending_link_change(&ctx));

        let new_link = app.fixed_invite().expect("convite novo");
        assert_ne!(new_link, old_link);
        let (new_room, _) = crate::relay::parse_join_link(&new_link).unwrap();
        assert_ne!(new_room, old_room);
        assert_ne!(new_room.token, old_token);
        assert_eq!(app.cfg.room.as_ref(), Some(&new_room));
        let persisted = disk(&path);
        assert_eq!(persisted.room.as_ref(), Some(&new_room));
        assert_ne!(persisted.room.as_ref().unwrap().token, old_token);
        assert!(app.saved_recently(&ctx));

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
