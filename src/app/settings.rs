//! "Configurações" (3.3): preferências com autosave, áudio do PC, abertura com
//! o Windows e o convite fixo da sala com confirmação antes de rotacionar.

use eframe::egui::{self, Align, Color32, FontId, Layout, Margin, RichText, Stroke, vec2};
use std::time::{Duration, Instant};

use super::App;
use super::SettingsTab;
use super::theme::*;
use super::widgets::*;
use crate::config::{AudioAppMode, AudioChoice};

const SAVE_FEEDBACK_MS: u64 = 1_500;
const SAVE_AT_KEY: &str = "instscreen-settings-saved-at";
const SAVE_FAILED_KEY: &str = "instscreen-settings-save-failed";
pub(super) const SAVE_ERROR_PREFIX: &str = "Não foi possível salvar as configurações:";
const PENDING_LINK_KEY: &str = "instscreen-settings-pending-new-link";
const CARD_CHAMFER: f32 = 10.0;
const CARD_WIDTH: f32 = 768.0;
const HEADER_HEIGHT: f32 = 60.0;
const FOOTER_HEIGHT: f32 = 40.0;
#[cfg(test)]
const TEST_SAVE_PATH_KEY: &str = "instscreen-settings-test-save-path";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QualityChoice {
    Auto,
    P1440_60,
    P1080_60,
    P720_60,
    P720_30,
}

const QUALITY_OPTIONS: [(&str, QualityChoice); 5] = [
    ("AUTO", QualityChoice::Auto),
    ("1080p60", QualityChoice::P1080_60),
    ("720p30", QualityChoice::P720_30),
    ("720p60", QualityChoice::P720_60),
    ("1440p60", QualityChoice::P1440_60),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveBadgeState {
    Idle,
    Saved,
    Failed,
}

fn quality_choice(cfg: &crate::config::AppConfig) -> QualityChoice {
    if cfg.quality_auto && cfg.preset == 2 {
        QualityChoice::Auto
    } else {
        match cfg.preset {
            0 => QualityChoice::P720_30,
            1 => QualityChoice::P720_60,
            2 => QualityChoice::P1080_60,
            3 => QualityChoice::P1440_60,
            _ => QualityChoice::P1080_60,
        }
    }
}

fn quality_hint(choice: QualityChoice) -> &'static str {
    match choice {
        QualityChoice::Auto => "No AUTO, cada amigo recebe o que o PC e a internet dele aguentam.",
        QualityChoice::P1440_60 => "1440p a 60 fps; exige mais do PC e da internet.",
        QualityChoice::P1080_60 => "1080p a 60 fps; a taxa se adapta à internet de cada amigo.",
        QualityChoice::P720_60 => "720p a 60 fps; mais leve que 1080p60 e mais fluido que 720p30.",
        QualityChoice::P720_30 => "720p a 30 fps; mais leve para internet lenta ou PC modesto.",
    }
}

fn sanitize_viewer_name_live(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(24).collect()
}

fn sanitize_viewer_name(name: &str) -> String {
    sanitize_viewer_name_live(name.trim())
}

/// Pure visibility policy: the "Abrir com o Windows" card exists only on
/// Windows; on Linux the field is completely hidden.
#[cfg(any(windows, test))]
fn open_with_windows_visible(windows: bool) -> bool {
    windows
}

#[cfg(any(windows, test))]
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

fn save_feedback_visible(elapsed: Duration) -> bool {
    elapsed < Duration::from_millis(SAVE_FEEDBACK_MS)
}

pub(super) fn mark_saved(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.insert_temp(egui::Id::unique(SAVE_AT_KEY), Instant::now());
        d.insert_temp(egui::Id::unique(SAVE_FAILED_KEY), false);
    });
    ctx.request_repaint_after(Duration::from_millis(SAVE_FEEDBACK_MS));
}

pub(super) fn clear_saved_feedback(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique(SAVE_FAILED_KEY), true));
    ctx.request_repaint();
}

#[cfg(test)]
pub(super) fn test_save_path(ctx: &egui::Context) -> Option<std::path::PathBuf> {
    ctx.data(|d| d.get_temp::<std::path::PathBuf>(egui::Id::unique(TEST_SAVE_PATH_KEY)))
}

pub(super) fn settings_save_path(_ctx: &egui::Context) -> Option<std::path::PathBuf> {
    #[cfg(test)]
    {
        if let Some(path) = test_save_path(_ctx) {
            return Some(path);
        }
    }
    crate::config::path()
}

fn audio_matches_saved(expected: &AudioChoice, saved: &AudioChoice) -> bool {
    expected == saved
        || matches!(
            (expected, saved),
            (AudioChoice::App(app), AudioChoice::Apps(list))
                if list.len() == 1 && list[0] == *app
        )
}

/// Verifies the settings just written actually reached the disk. `save_to`
/// swallows the I/O error, so the read-back is the only way to know whether
/// the UI may show SALVO.
fn settings_persisted(cfg: &crate::config::AppConfig, path: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Some((saved, _)) = crate::config::AppConfig::parse_with_migration(&text) else {
        return false;
    };
    cfg.viewer_name == saved.viewer_name
        && audio_matches_saved(&cfg.audio, &saved.audio)
        && match (&cfg.audio_before_off, &saved.audio_before_off) {
            (None, None) => true,
            (Some(a), Some(b)) => audio_matches_saved(a, b),
            _ => false,
        }
        && cfg.preset == saved.preset
        && cfg.quality_auto == saved.quality_auto
        && cfg.open_with_windows == saved.open_with_windows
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

fn tint(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

fn save_failed(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(egui::Id::unique(SAVE_FAILED_KEY)))
        .unwrap_or(false)
}

fn switch_accessible_label(base: &str, on: bool) -> String {
    format!("{base}: {}", if on { "ligado" } else { "desligado" })
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    field_label_colored(ui, text, muted_fg());
}

fn field_label_colored(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.label(
        RichText::new(text)
            .font(FontId::new(11.5, mono()))
            .color(color),
    );
}

fn settings_card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let response = ChamferFrame::new(surface())
        .stroke(Stroke::new(1.0, border()))
        .cut(CARD_CHAMFER)
        .margin(Margin::symmetric(24, 20))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            add(ui)
        });
    paint_card_specular(ui.painter(), response.response.rect);
    response.inner
}

fn settings_text_input(ui: &mut egui::Ui, value: &mut String) -> egui::Response {
    let id = ui.make_persistent_id("settings-viewer-name");
    let focused = ui.memory(|m| m.has_focus(id));
    let response = ChamferFrame::new(bg())
        .stroke(Stroke::new(1.0, if focused { accent() } else { border() }))
        .cut(CHAMFER_SM)
        .margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::singleline(value)
                    .id(id)
                    .frame(egui::Frame::NONE)
                    .hint_text("Amigo")
                    .char_limit(24)
                    .desired_width(f32::INFINITY)
                    .font(FontId::new(17.0, body())),
            )
        })
        .inner;
    if response.has_focus() != focused {
        ui.ctx().request_repaint();
    }
    response
}

fn settings_header(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    badge: SaveBadgeState,
    back_clicked: &mut bool,
) {
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        0.0,
        Color32::from_rgba_unmultiplied(0x0A, 0x0A, 0x10, 217),
    );
    painter.hline(
        rect.x_range(),
        rect.bottom(),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(0x2A, 0x2A, 0x3D, 179)),
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "CONFIGURAÇÕES",
        FontId::new(20.0, display()),
        tx(),
    );
    let inner = rect.shrink2(vec2(24.0, 0.0));
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            if header_back_button(ui).clicked() {
                *back_clicked = true;
            }
        },
    );
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::right_to_left(Align::Center)),
        |ui| {
            saved_badge(ui, badge);
        },
    );
}

fn settings_footer(ui: &egui::Ui, rect: egui::Rect) {
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, tint(surface(), 230));
    painter.hline(
        rect.x_range(),
        rect.top(),
        Stroke::new(1.0, tint(border(), 204)),
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        format!("v{} · P2P DIRETO · SEM SERVIDOR", env!("CARGO_PKG_VERSION")),
        FontId::new(11.0, mono()),
        dim(),
    );
}

fn header_back_button(ui: &mut egui::Ui) -> egui::Response {
    let enabled = ui.is_enabled();
    let job = rich("VOLTAR", 11.5, tx());
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(
        egui::Button::new(job)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(92.0, 34.0)),
    );
    let hovered = enabled && response.hovered();
    let rect = response.rect;
    let fill = if hovered { s3() } else { surface_2() };
    let stroke = if hovered || response.has_focus() {
        Stroke::new(1.0, tint(accent(), 128))
    } else {
        Stroke::new(1.0, border())
    };
    let mut shapes = vec![egui::Shape::convex_polygon(
        chamfer_polygon(rect, CHAMFER_SM),
        fill,
        stroke,
    )];
    if response.has_focus() {
        shapes.push(egui::Shape::convex_polygon(
            chamfer_polygon(rect.expand(2.0), CHAMFER_SM + 1.0),
            Color32::TRANSPARENT,
            Stroke::new(1.5, accent_hi()),
        ));
    }
    ui.painter().set(bg_idx, egui::Shape::Vec(shapes));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, "VOLTAR"));
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn saved_badge(ui: &mut egui::Ui, state: SaveBadgeState) -> egui::Response {
    let failed = state == SaveBadgeState::Failed;
    let color = if failed { warn() } else { accent() };
    let text = if failed {
        "! ERRO AO SALVAR"
    } else {
        "✓ SALVO"
    };
    let accessible = if failed { "ERRO AO SALVAR" } else { "SALVO" };
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(
        egui::Button::new(rich(text, 11.0, color))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, 30.0)),
    );
    let rect = response.rect;
    let mut shapes = Vec::new();
    if state == SaveBadgeState::Saved {
        shapes.push(egui::Shape::convex_polygon(
            chamfer_polygon(rect.expand(3.0), 9.0),
            tint(accent(), 30),
            Stroke::NONE,
        ));
    }
    shapes.push(egui::Shape::convex_polygon(
        chamfer_polygon(rect, 6.0),
        surface_2(),
        Stroke::new(1.0, tint(color, 102)),
    ));
    ui.painter().set(bg_idx, egui::Shape::Vec(shapes));
    response.widget_info(move || egui::WidgetInfo::labeled(egui::Role::Label, true, accessible));
    response
}

fn quality_option(ui: &mut egui::Ui, label: &str, selected: bool, width: f32) -> egui::Response {
    let enabled = ui.is_enabled();
    let shown = label.to_uppercase();
    let color = if selected {
        ink()
    } else if enabled {
        tx()
    } else {
        mut_()
    };
    let job = rich(&shown, 13.0, color);
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(
        egui::Button::new(job)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(width, 42.0)),
    );
    let hovered = enabled && response.hovered();
    let rect = response.rect;
    let fill = if selected {
        accent()
    } else if hovered {
        surface_2()
    } else {
        Color32::TRANSPARENT
    };
    let stroke = if selected {
        Stroke::new(1.0, accent_hi())
    } else if hovered {
        Stroke::new(1.0, border())
    } else {
        Stroke::NONE
    };
    let mut shapes = vec![egui::Shape::convex_polygon(
        chamfer_polygon(rect, CHAMFER_SM),
        fill,
        stroke,
    )];
    if response.has_focus() {
        shapes.push(egui::Shape::convex_polygon(
            chamfer_polygon(rect.expand(2.0), CHAMFER_SM + 1.0),
            Color32::TRANSPARENT,
            Stroke::new(1.5, accent_hi()),
        ));
    }
    ui.painter().set(bg_idx, egui::Shape::Vec(shapes));
    let accessible = shown;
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

fn link_regen_button(ui: &mut egui::Ui) -> egui::Response {
    let enabled = ui.is_enabled();
    let response = ui.add(
        egui::Button::new(rich("GERAR NOVO LINK", 11.5, magenta()))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE),
    );
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, "GERAR NOVO LINK"));
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn link_action_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let enabled = ui.is_enabled();
    let shown = label.to_uppercase();
    let job = rich(&shown, 12.5, bg());
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(
        egui::Button::new(job)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(112.0, 42.0)),
    );
    let hovered = enabled && response.hovered();
    let rect = response.rect;
    let fill = if !enabled {
        info().gamma_multiply(0.4)
    } else if hovered {
        Color32::from_rgb(info().r().saturating_add(20), info().g(), info().b())
    } else {
        info()
    };
    let stroke = if response.has_focus() {
        Stroke::new(1.5, tx())
    } else {
        Stroke::new(1.0, info())
    };
    ui.painter().set(
        bg_idx,
        egui::Shape::convex_polygon(chamfer_polygon(rect, CHAMFER_SM), fill, stroke),
    );
    let accessible = shown;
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
    fn save_settings(&mut self, ctx: &egui::Context) -> bool {
        let result = match settings_save_path(ctx) {
            Some(path) => {
                self.cfg.save_to(&path);
                if settings_persisted(&self.cfg, &path) {
                    Ok(())
                } else {
                    Err("não foi possível gravar a configuração em disco".to_string())
                }
            }
            None => Err("caminho da configuração indisponível".to_string()),
        };
        match result {
            Ok(()) => {
                if self
                    .error
                    .as_deref()
                    .is_some_and(|e| e.starts_with(SAVE_ERROR_PREFIX))
                {
                    self.error = None;
                }
                mark_saved(ctx);
                ctx.request_repaint();
                true
            }
            Err(e) => {
                self.error = Some(format!("{SAVE_ERROR_PREFIX} {e}."));
                clear_saved_feedback(ctx);
                false
            }
        }
    }

    fn saved_recently(&self, ctx: &egui::Context) -> bool {
        if save_failed(ctx) {
            return false;
        }
        ctx.data(|d| d.get_temp::<Instant>(egui::Id::unique(SAVE_AT_KEY)))
            .is_some_and(|at| save_feedback_visible(at.elapsed()))
    }

    fn saved_viewer_name(&self, ctx: &egui::Context) -> String {
        settings_save_path(ctx)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| crate::config::AppConfig::parse_with_migration(&text))
            .map(|(cfg, _)| cfg.viewer_name)
            .unwrap_or_default()
    }

    fn apply_name_edit(&mut self, ctx: &egui::Context, finished: bool) -> bool {
        let raw = self.cfg.viewer_name.clone();
        let cleaned = if finished {
            sanitize_viewer_name(&raw)
        } else {
            sanitize_viewer_name_live(&raw)
        };
        let changed = cleaned != raw;
        self.cfg.viewer_name = cleaned.clone();
        let valid = !cleaned.is_empty() && sanitize_viewer_name(&cleaned) == cleaned;
        let dirty_valid = valid && cleaned != self.saved_viewer_name(ctx);
        if changed || finished || dirty_valid {
            self.save_settings(ctx);
            true
        } else {
            false
        }
    }

    fn apply_quality(&mut self, choice: QualityChoice, ctx: &egui::Context) -> bool {
        let (quality_auto, preset) = match choice {
            QualityChoice::Auto => (true, 2),
            QualityChoice::P1440_60 => (false, 3),
            QualityChoice::P1080_60 => (false, 2),
            QualityChoice::P720_60 => (false, 1),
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
        self.set_audio_pc_enabled_with(enabled, Some(ctx))
    }

    #[cfg(any(windows, test))]
    fn toggle_open_with_windows_with(
        &mut self,
        ctx: &egui::Context,
        mut sync: impl FnMut(bool) -> Result<(), String>,
    ) -> bool {
        let previous = self.cfg.open_with_windows;
        let next = !previous;
        self.cfg.open_with_windows = next;
        if !self.save_settings(ctx) {
            self.cfg.open_with_windows = previous;
            ctx.request_repaint();
            return false;
        }
        match sync(next) {
            Ok(()) => {
                self.error = None;
                mark_saved(ctx);
                true
            }
            Err(e) => {
                let _ = sync(previous);
                self.cfg.open_with_windows = previous;
                let _ = self.save_settings(ctx);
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
                let saved_new_room = self
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner.room() != &target);
                if saved_new_room {
                    mark_saved(ctx);
                    self.error = Some(format!(
                        "O novo link foi salvo em disco, mas o publicador falhou ao reiniciar. O link anterior foi revogado; tente novamente. ({e:#})"
                    ));
                } else {
                    self.error = Some(format!(
                        "Não foi possível salvar o novo link. O convite atual continua valendo. ({e:#})"
                    ));
                }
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
        let badge = if save_failed(&ctx) {
            SaveBadgeState::Failed
        } else if self.saved_recently(&ctx) {
            SaveBadgeState::Saved
        } else {
            SaveBadgeState::Idle
        };
        let full = ui.available_rect_before_wrap();
        ui.painter().rect_filled(full, 0.0, bg());
        paint_tactical_grid(ui.painter(), full);
        paint_ambient_pool(ui.painter(), full, vec2(0.15, 0.08), info(), 1.0);
        paint_ambient_pool(ui.painter(), full, vec2(0.85, 0.92), accent(), 1.0);

        let header_rect = egui::Rect::from_min_size(full.min, vec2(full.width(), HEADER_HEIGHT));
        let footer_rect = egui::Rect::from_min_size(
            egui::pos2(full.left(), full.bottom() - FOOTER_HEIGHT),
            vec2(full.width(), FOOTER_HEIGHT),
        );
        let content_rect = egui::Rect::from_min_max(
            egui::pos2(full.left(), header_rect.bottom()),
            egui::pos2(full.right(), footer_rect.top()),
        );

        let mut back_clicked = false;
        settings_header(ui, header_rect, badge, &mut back_clicked);
        if back_clicked {
            self.voltar();
        }
        settings_footer(ui, footer_rect);

        let mut copy_clicked = false;
        let mut regen_clicked = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(content_rect), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("settings-body")
                .auto_shrink(false)
                .show(ui, |ui| {
                    let avail = ui.available_width();
                    let col = avail.min(CARD_WIDTH);
                    let side = ((avail - col) * 0.5).max(0.0);
                    ui.horizontal_top(|ui| {
                        ui.add_space(side);
                        ui.vertical(|ui| {
                            ui.set_width(col);
                            ui.spacing_mut().item_spacing.y = 18.0;
                            ui.add_space(26.0);
                            self.name_card(ui);
                            self.quality_card(ui);
                            self.audio_card(ui);
                            self.audio_apps_card(ui);
                            #[cfg(target_os = "windows")]
                            self.windows_card(ui);
                            self.link_card(ui, &mut copy_clicked, &mut regen_clicked);
                            ui.add_space(14.0);
                        });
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
            ui.horizontal(|ui| {
                field_label_colored(ui, "SEU NOME", accent());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(muted("Aparece para quem assiste", 13.0));
                });
            });
            let response = settings_text_input(ui, &mut self.cfg.viewer_name);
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
            field_label_colored(ui, "QUALIDADE", info());
            ChamferFrame::new(bg())
                .stroke(Stroke::new(1.0, border()))
                .cut(CHAMFER_SM)
                .margin(Margin::same(4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let count = QUALITY_OPTIONS.len() as f32;
                        let width =
                            ((ui.available_width() - 4.0 * (count - 1.0)) / count).max(84.0);
                        for (label, choice) in QUALITY_OPTIONS {
                            if quality_option(ui, label, current == choice, width).clicked() {
                                picked = Some(choice);
                            }
                        }
                    });
                });
            ui.label(muted(quality_hint(current), 13.0));
        });
        if let Some(choice) = picked {
            let ctx = ui.ctx().clone();
            self.apply_quality(choice, &ctx);
        }
    }

    fn audio_card(&mut self, ui: &mut egui::Ui) {
        let on = self.audio_app_controls_enabled();
        let mut next = on;
        settings_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    field_label_colored(ui, "ÁUDIO DO PC", accent());
                    ui.label(sb("Capturar som do sistema", 15.5).color(tx()));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let response = tactile_switch(ui, &mut next, accent(), true);
                    let accessible = switch_accessible_label("Áudio do PC", next);
                    response.widget_info(move || {
                        egui::WidgetInfo::selected(
                            egui::Role::CheckBox,
                            true,
                            next,
                            accessible.clone(),
                        )
                    });
                });
            });
            ui.add_space(2.0);
            ui.separator();
            ui.add_space(2.0);
            self.device_picker(ui);
        });
        if next != on {
            let ctx = ui.ctx().clone();
            self.set_pc_audio_capture(next, &ctx);
        }
    }

    #[cfg(test)]
    fn settings_audio(&mut self, ui: &mut egui::Ui) {
        if self.devices.is_none() {
            self.refresh_audio_devices();
        }
        settings_card(ui, |ui| self.device_picker(ui));
        ui.add_space(20.0);
        self.audio_apps_card(ui);
    }

    fn audio_apps_card(&mut self, ui: &mut egui::Ui) {
        self.refresh_active_audio_if_due(ui.ctx());
        settings_card(ui, |ui| self.audio_apps_section(ui));
    }

    fn audio_apps_section(&mut self, ui: &mut egui::Ui) {
        let enabled = self.audio_app_controls_enabled();
        field_label(ui, "ÁUDIO DE APLICATIVOS");
        ui.label(muted("Quem assiste não ouve a sua call", 13.0));
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let restore = ui
                    .add_enabled_ui(enabled, |ui| ghost(ui, "Restaurar padrão", 28.0))
                    .inner
                    .clicked();
                if restore {
                    self.restore_default_audio_apps_with(Some(ui.ctx()));
                }
            });
        });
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
            self.set_audio_app_mode_with(new_mode, Some(ui.ctx()));
        }

        ui.add_space(10.0);
        field_label(ui, "TOCANDO AGORA");
        let active = super::audio_active_sessions_filtered(&self.active_audio_sessions);
        if active.is_empty() {
            ui.label(muted("Nenhum app tocando som agora.", 12.0));
        }
        for (name, peak) in active {
            let listed = self.audio_app_is_listed(&name);
            let mut flip = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(sb(super::audio_display_name(&name), 13.0).color(tx()));
                super::audio_level_bar(ui, peak);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if toggle(ui, listed, if listed { "Sim" } else { "Não" }, 26.0)
                        .on_hover_text("Incluir ou tirar este app da regra")
                        .clicked()
                    {
                        flip = true;
                    }
                });
            });
            if flip {
                self.set_audio_app_listed_with(&name, !listed, Some(ui.ctx()));
            }
        }

        ui.add_space(10.0);
        field_label(ui, "APPS DE CHAMADA");
        for &(label, exes) in super::audio_call_app_groups() {
            let listed = self.audio_group_is_listed(exes);
            let tip = format!("Executáveis: {}", exes.join(", "));
            if audio_list_row(ui, label, &tip, listed) {
                self.set_audio_app_group_listed_with(exes, !listed, Some(ui.ctx()));
            }
        }

        let custom = super::audio_custom_rule_apps(
            self.cfg.audio_app_mode,
            &self.cfg.audio_excluded_apps,
            &self.audio_included_apps,
            &self.active_audio_sessions,
        );
        if !custom.is_empty() {
            ui.add_space(8.0);
            field_label(ui, "OUTROS APPS");
            for name in custom {
                let listed = self.audio_app_is_listed(&name);
                if audio_list_row(
                    ui,
                    &super::audio_display_name(&name),
                    "App adicionado manualmente",
                    listed,
                ) {
                    self.set_audio_app_listed_with(&name, !listed, Some(ui.ctx()));
                }
            }
        }

        ui.add_space(10.0);
        egui::Frame::new()
            .fill(input())
            .stroke(Stroke::new(1.0, border()))
            .corner_radius(4)
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(muted(
                    "instscreen (sempre fora: é o som dos outros transmissores)",
                    12.0,
                ));
            });

        ui.add_space(10.0);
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
        ui.add_space(6.0);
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
                self.add_custom_audio_app_with(&name, Some(ui.ctx()));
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
                self.add_custom_audio_app_with(&name, Some(ui.ctx()));
                self.adding_audio_app = false;
            }
        }
    }

    pub(super) fn device_picker(&mut self, ui: &mut egui::Ui) {
        if self.devices.is_none() {
            self.refresh_audio_devices();
        }
        let Some(outs) = self.devices.clone() else {
            return;
        };
        let name = outs
            .iter()
            .find(|(i, _)| i == &self.cfg.out_device)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| "Padrão do sistema".into());
        let mut changed = false;
        field_label(ui, "SAÍDA (ÁUDIO DAS TRANSMISSÕES)");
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
        ui.add_space(4.0);
        if ghost(ui, "Atualizar dispositivos", 28.0).clicked() {
            self.refresh_audio_devices();
        }
    }

    #[cfg(target_os = "windows")]
    fn windows_card(&mut self, ui: &mut egui::Ui) {
        debug_assert!(open_with_windows_supported());
        let on = self.cfg.open_with_windows;
        let mut next = on;
        settings_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    field_label_colored(ui, "ABRIR COM O WINDOWS", accent());
                    ui.label(muted("Sua sala fica online assim que o PC liga", 13.0));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let response = tactile_switch(ui, &mut next, accent(), true);
                    let accessible = switch_accessible_label("Abrir com o Windows", next);
                    response.widget_info(move || {
                        egui::WidgetInfo::selected(
                            egui::Role::CheckBox,
                            true,
                            next,
                            accessible.clone(),
                        )
                    });
                });
            });
        });
        if next != on {
            let ctx = ui.ctx().clone();
            self.toggle_open_with_windows_with(&ctx, sync_open_with_windows);
        }
    }

    fn link_card(&self, ui: &mut egui::Ui, copy_clicked: &mut bool, regen_clicked: &mut bool) {
        let link = self.fixed_invite();
        let copied = link.as_ref().is_some_and(|value| self.was_copied(value));
        settings_card(ui, |ui| {
            ui.horizontal(|ui| {
                field_label_colored(ui, "LINK DA SALA", info());
                if link.is_some() {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if link_regen_button(ui).clicked() {
                            *regen_clicked = true;
                        }
                    });
                }
            });
            if let Some(link) = link.as_deref() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let copy_w = 112.0;
                    let field_w = (ui.available_width() - copy_w - 10.0).max(120.0);
                    egui::Frame::new()
                        .fill(bg())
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
    use crate::app::theme::{fonts, style};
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
    fn valid_name_edit_saves_immediately_without_blur() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("name-live", &ctx);

        app.cfg.viewer_name = "Beatriz".into();
        assert!(app.apply_name_edit(&ctx, false));
        assert_eq!(disk(&path).viewer_name, "Beatriz");
        assert!(app.saved_recently(&ctx));

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_save_reports_error_and_does_not_show_saved_feedback() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("save-fail", &ctx);

        app.cfg.viewer_name = "Ana".into();
        assert!(app.apply_name_edit(&ctx, true));
        assert_eq!(disk(&path).viewer_name, "Ana");
        assert!(app.saved_recently(&ctx));

        let blocker = dir.join("sem-escrita");
        std::fs::create_dir_all(&blocker).unwrap();
        remember_test_save_path(&ctx, &blocker);
        app.cfg.viewer_name = "Bia".into();
        app.apply_name_edit(&ctx, true);

        assert_eq!(disk(&path).viewer_name, "Ana");
        assert!(!app.saved_recently(&ctx), "falha não pode exibir SALVO");
        let error = app.error.as_deref().expect("erro de salvamento visível");
        assert!(error.to_lowercase().contains("salvar"), "erro: {error}");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pc_audio_toggle_restores_previous_app_selection() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("audio-apps", &ctx);
        let apps = vec!["Spotify".to_string(), "Discord".to_string()];
        app.cfg.audio = AudioChoice::Apps(apps.clone());
        app.cfg.save_to(&path);

        assert!(app.set_pc_audio_capture(false, &ctx));
        assert_eq!(app.cfg.audio, AudioChoice::Off);
        assert_eq!(disk(&path).audio, AudioChoice::Off);

        assert!(app.set_pc_audio_capture(true, &ctx));
        assert_eq!(app.cfg.audio, AudioChoice::Apps(apps.clone()));
        assert_eq!(disk(&path).audio, AudioChoice::Apps(apps));

        app.cfg.audio = AudioChoice::System;
        app.cfg.save_to(&path);
        assert!(app.set_pc_audio_capture(false, &ctx));
        assert!(app.set_pc_audio_capture(true, &ctx));
        assert_eq!(app.cfg.audio, AudioChoice::System);
        assert_eq!(disk(&path).audio, AudioChoice::System);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r2_area1_name_dirty_compares_real_config_not_stale_cache() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("name-stale-cache", &ctx);

        app.cfg.viewer_name = "Ana".into();
        assert!(app.apply_name_edit(&ctx, true));
        assert_eq!(disk(&path).viewer_name, "Ana");

        // Another flow (LAN reception) updates the real persisted config.
        app.cfg.viewer_name = "Bia".into();
        app.cfg.save_to(&path);

        // User returns to Config, types Ana and leaves without blurring.
        app.cfg.viewer_name = "Ana".into();
        assert!(
            app.apply_name_edit(&ctx, false),
            "salvar quando o nome sanitizado difere da configuração real"
        );
        assert_eq!(disk(&path).viewer_name, "Ana");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r2_area1_pc_audio_rule_survives_restart_while_off() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("audio-restart", &ctx);
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.cfg.audio = AudioChoice::Apps(vec!["game.exe".into()]);
        app.audio_included_apps = vec!["game.exe".into()];
        app.cfg.save_to(&path);

        assert!(app.set_pc_audio_capture(false, &ctx));
        assert_eq!(disk(&path).audio, AudioChoice::Off);

        // Restart: fresh app and fresh egui temp memory, loading the disk config.
        let ctx2 = egui::Context::default();
        remember_test_save_path(&ctx2, &path);
        let mut restarted = App::test_fixture();
        restarted.cfg =
            AppConfig::parse(&std::fs::read_to_string(&path).unwrap()).expect("config válido");
        restarted.audio_included_apps.clear();
        assert_eq!(restarted.cfg.audio, AudioChoice::Off);

        assert!(restarted.set_pc_audio_capture(true, &ctx2));
        assert_eq!(
            restarted.cfg.audio,
            AudioChoice::Apps(vec!["game.exe".into()]),
            "o reinício deve preservar a regra Include, não voltar para Auto"
        );
        assert_eq!(restarted.cfg.audio_app_mode, AudioAppMode::Include);
        assert_eq!(restarted.audio_included_apps, vec!["game.exe".to_string()]);
        let saved = disk(&path);
        assert_eq!(saved.audio, AudioChoice::Apps(vec!["game.exe".into()]));
        assert_eq!(saved.audio_app_mode, AudioAppMode::Include);

        drop(restarted);
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn settings_pc_audio_toggle_hot_reconfigures_live_session_with_rollback() {
        use crate::audio::AudioMode;
        use crate::capture::Source;
        use crate::config::SourceChoice;

        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("audio-live", &ctx);
        app.test_config_path = Some(path.clone());
        app.cfg.http_port = 0;
        let broker = with_owner(&mut app, &path);
        app.monitors = vec![Source::Monitor {
            index: 0,
            name: "M0".into(),
            w: 1920,
            h: 1080,
        }];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.start_source_now(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::super::RoomIntent::Resolve,
        );
        assert_eq!(app.sessions.len(), 1, "transmissão local: {:?}", app.error);
        assert_eq!(
            app.sessions[0].audio_mode(),
            &AudioMode::ExcludeApps(vec!["zoom".into()])
        );

        assert!(app.set_pc_audio_capture(false, &ctx));
        assert_eq!(app.cfg.audio, AudioChoice::Off);
        assert_eq!(
            app.sessions[0].audio_mode(),
            &AudioMode::Off,
            "desligar na 3.3 deve reconfigurar a sessão ao vivo"
        );
        assert_eq!(disk(&path).audio, AudioChoice::Off);
        assert!(app.saved_recently(&ctx));

        // Religar com uma regra que não resolve (Include vazio) deve falhar
        // com rollback, sem gravar e sem mostrar SALVO.
        app.cfg.audio_before_off = Some(AudioChoice::Apps(Vec::new()));
        assert!(!app.set_pc_audio_capture(true, &ctx));
        assert_eq!(app.cfg.audio, AudioChoice::Off, "rollback de cfg.audio");
        assert_eq!(
            app.sessions[0].audio_mode(),
            &AudioMode::Off,
            "sessão permanece no modo anterior após rollback"
        );
        assert_eq!(disk(&path).audio, AudioChoice::Off);
        assert!(!app.saved_recently(&ctx));
        let error = app.error.as_deref().expect("erro visível");
        assert!(error.contains("Escolha pelo menos um app"), "erro: {error}");

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r2_area1_open_with_windows_save_failure_leaves_registry_untouched() {
        let ctx = egui::Context::default();
        let (mut app, dir, _path) = temp_profile("windows-startup-fail", &ctx);
        let blocker = dir.join("sem-escrita");
        std::fs::create_dir_all(&blocker).unwrap();
        remember_test_save_path(&ctx, &blocker);

        let registry_changed = std::cell::Cell::new(false);
        let calls = std::cell::Cell::new(0);
        let changed = app.toggle_open_with_windows_with(&ctx, |enabled| {
            calls.set(calls.get() + 1);
            registry_changed.set(enabled);
            Ok(())
        });

        assert!(!changed, "falha ao salvar não pode confirmar a alteração");
        assert_eq!(
            calls.get(),
            0,
            "registro do Windows não pode ser alterado antes de salvar a config"
        );
        assert!(
            !registry_changed.get(),
            "entrada de inicialização não pode ficar alterada se a config não salvou"
        );
        assert!(!app.cfg.open_with_windows);
        let error = app.error.as_deref().expect("erro visível");
        assert!(error.to_lowercase().contains("salvar"), "erro: {error}");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_preset_one_displays_capture_preset_720p60() {
        let legacy = AppConfig::parse(r#"{"preset":1}"#).unwrap();
        let mut app = App::test_fixture();
        app.cfg = legacy;
        let capture = app.preset();
        assert_eq!((capture.height, capture.fps), (720, 60));

        let choice = quality_choice(&app.cfg);
        let label = QUALITY_OPTIONS
            .iter()
            .find(|(_, option)| *option == choice)
            .map(|(label, _)| *label);
        assert_eq!(label, Some("720p60"));
    }

    #[test]
    fn link_rotation_pre_save_failure_keeps_old_link_and_says_so() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("rotate-pre-fail", &ctx);
        let _broker = with_owner(&mut app, &path);
        let old_room = app.owner.as_ref().unwrap().room().clone();
        let old_link = app.fixed_invite().expect("convite antigo");

        let write_lock = path.with_extension("write.lock");
        let _ = std::fs::remove_file(&write_lock);
        std::fs::create_dir_all(&write_lock).unwrap();

        app.confirm_link_rotation(&ctx);

        assert_eq!(app.owner.as_ref().unwrap().room(), &old_room);
        assert_eq!(app.cfg.room.as_ref(), Some(&old_room));
        assert_eq!(disk(&path).room.as_ref(), Some(&old_room));
        assert_eq!(app.fixed_invite().as_deref(), Some(old_link.as_str()));
        let error = app.error.as_deref().expect("mensagem de falha");
        assert!(
            error.contains("Não foi possível salvar o novo link"),
            "erro: {error}"
        );
        assert!(error.contains("continua valendo"), "erro: {error}");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_rotation_post_save_publisher_failure_reports_saved_new_link() {
        let ctx = egui::Context::default();
        let (mut app, dir, path) = temp_profile("rotate-post-fail", &ctx);
        let _broker = with_owner(&mut app, &path);
        let old_room = app.owner.as_ref().unwrap().room().clone();

        app.cfg.brokers.clear();
        app.confirm_link_rotation(&ctx);

        let new_room = app.owner.as_ref().unwrap().room().clone();
        assert_ne!(new_room, old_room);
        assert_eq!(app.cfg.room.as_ref(), Some(&new_room));
        assert_eq!(disk(&path).room.as_ref(), Some(&new_room));
        let error = app.error.as_deref().expect("mensagem de falha");
        assert!(
            error.contains("novo link") && error.contains("salvo"),
            "erro: {error}"
        );
        assert!(error.contains("publicador"), "erro: {error}");
        assert!(
            error.contains("reiniciar") || error.contains("iniciar"),
            "erro: {error}"
        );
        assert!(!error.contains("continua valendo"), "erro: {error}");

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

    fn collect_rendered_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_string()),
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    collect_rendered_texts(s, out);
                }
            }
            _ => {}
        }
    }

    fn collect_rendered_text_colors(shape: &egui::epaint::Shape, out: &mut Vec<(String, Color32)>) {
        match shape {
            egui::epaint::Shape::Text(t) => {
                let color = t
                    .galley
                    .job
                    .sections
                    .first()
                    .map(|section| section.format.color)
                    .unwrap_or(t.fallback_color);
                out.push((t.galley.text().to_string(), color));
            }
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    collect_rendered_text_colors(s, out);
                }
            }
            _ => {}
        }
    }

    fn find_rendered_text_center(shape: &egui::epaint::Shape, target: &str) -> Option<egui::Pos2> {
        let wanted = target.to_lowercase();
        match shape {
            egui::epaint::Shape::Text(t) => {
                if t.galley.text().to_lowercase() == wanted {
                    let size = t.galley.size();
                    Some(egui::pos2(t.pos.x + size.x / 2.0, t.pos.y + size.y / 2.0))
                } else {
                    None
                }
            }
            egui::epaint::Shape::Vec(v) => {
                v.iter().find_map(|s| find_rendered_text_center(s, &wanted))
            }
            _ => None,
        }
    }

    fn find_rendered_path_center(
        shape: &egui::epaint::Shape,
        width: f32,
        height: f32,
    ) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Path(path) if path.closed && !path.points.is_empty() => {
                let min_x = path
                    .points
                    .iter()
                    .map(|p| p.x)
                    .fold(f32::INFINITY, f32::min);
                let max_x = path
                    .points
                    .iter()
                    .map(|p| p.x)
                    .fold(f32::NEG_INFINITY, f32::max);
                let min_y = path
                    .points
                    .iter()
                    .map(|p| p.y)
                    .fold(f32::INFINITY, f32::min);
                let max_y = path
                    .points
                    .iter()
                    .map(|p| p.y)
                    .fold(f32::NEG_INFINITY, f32::max);
                let w = max_x - min_x;
                let h = max_y - min_y;
                if (w - width).abs() <= 0.75 && (h - height).abs() <= 0.75 {
                    Some(egui::pos2((min_x + max_x) * 0.5, (min_y + max_y) * 0.5))
                } else {
                    None
                }
            }
            egui::epaint::Shape::Vec(v) => v
                .iter()
                .find_map(|s| find_rendered_path_center(s, width, height)),
            _ => None,
        }
    }

    fn render_settings_page(
        ctx: &egui::Context,
        app: &mut App,
        events: Vec<egui::Event>,
        size: egui::Vec2,
    ) -> egui::FullOutput {
        app.devices = Some(Vec::new());
        app.active_audio_at = Some(Instant::now());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), size)),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.settings_page(ui));
        });
        output.textures_delta.clear();
        output
    }

    fn rendered_settings_texts(output: &egui::FullOutput) -> Vec<String> {
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_rendered_texts(&clipped.shape, &mut texts);
        }
        texts
    }

    fn rendered_settings_text_colors(output: &egui::FullOutput) -> Vec<(String, Color32)> {
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_rendered_text_colors(&clipped.shape, &mut texts);
        }
        texts
    }

    fn rendered_text_center(output: &egui::FullOutput, target: &str) -> Option<egui::Pos2> {
        output
            .shapes
            .iter()
            .find_map(|clipped| find_rendered_text_center(&clipped.shape, target))
    }

    fn rendered_path_center(
        output: &egui::FullOutput,
        width: f32,
        height: f32,
    ) -> Option<egui::Pos2> {
        output
            .shapes
            .iter()
            .find_map(|clipped| find_rendered_path_center(&clipped.shape, width, height))
    }

    fn click_settings_position(
        ctx: &egui::Context,
        app: &mut App,
        pos: egui::Pos2,
        size: egui::Vec2,
    ) -> egui::FullOutput {
        render_settings_page(
            ctx,
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            size,
        );
        render_settings_page(
            ctx,
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            size,
        )
    }

    fn has_rendered_color(output: &egui::FullOutput, color: Color32) -> bool {
        fn scan(shape: &egui::epaint::Shape, color: Color32) -> bool {
            match shape {
                egui::epaint::Shape::Rect(r) => r.fill == color || r.stroke.color == color,
                egui::epaint::Shape::Path(p) => p.fill == color,
                egui::epaint::Shape::LineSegment { stroke, .. } => stroke.color == color,
                egui::epaint::Shape::Circle(c) => c.fill == color || c.stroke.color == color,
                egui::epaint::Shape::Vec(v) => v.iter().any(|s| scan(s, color)),
                _ => false,
            }
        }
        output
            .shapes
            .iter()
            .any(|clipped| scan(&clipped.shape, color))
    }

    fn has_rendered_circle_rgb(output: &egui::FullOutput, color: Color32) -> bool {
        fn scan(shape: &egui::epaint::Shape, color: Color32) -> bool {
            match shape {
                egui::epaint::Shape::Circle(circle) => {
                    let alpha = circle.fill.a();
                    alpha > 0
                        && circle.fill
                            == Color32::from_rgba_unmultiplied(
                                color.r(),
                                color.g(),
                                color.b(),
                                alpha,
                            )
                }
                egui::epaint::Shape::Vec(v) => v.iter().any(|s| scan(s, color)),
                _ => false,
            }
        }
        output
            .shapes
            .iter()
            .any(|clipped| scan(&clipped.shape, color))
    }

    #[test]
    fn tela04_chrome_renders_grid_ambient_header_and_footer() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (mut app, dir, _path) = temp_profile("tela04-chrome", &ctx);
        let output = render_settings_page(&ctx, &mut app, Vec::new(), egui::vec2(1100.0, 2600.0));
        let texts = rendered_settings_texts(&output);
        for expected in [
            "VOLTAR",
            "CONFIGURAÇÕES",
            "SEU NOME",
            "QUALIDADE",
            "ÁUDIO DO PC",
            "LINK DA SALA",
        ] {
            assert!(
                texts.iter().any(|t| t.contains(expected)),
                "faltou {expected:?}: {texts:?}"
            );
        }
        assert!(
            texts.iter().any(|t| t.contains("SALVO")),
            "badge SALVO: {texts:?}"
        );
        let footer = format!("v{} · P2P DIRETO · SEM SERVIDOR", env!("CARGO_PKG_VERSION"));
        assert!(
            texts.iter().any(|t| t == &footer),
            "rodapé ausente: {texts:?}"
        );
        assert!(
            has_rendered_color(&output, Color32::from_rgba_unmultiplied(42, 42, 61, 61)),
            "grade tática 32px ausente"
        );
        assert!(
            has_rendered_circle_rgb(&output, info()),
            "pool ambiente ciano ausente"
        );
        assert!(
            has_rendered_circle_rgb(&output, accent()),
            "pool ambiente lima ausente"
        );
        assert!(
            has_rendered_color(&output, Color32::from_rgba_unmultiplied(255, 255, 255, 15)),
            "specular dos cards ausente"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela04_autosave_updates_salvo_indicator() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (mut app, dir, path) = temp_profile("tela04-autosave", &ctx);
        let first = render_settings_page(&ctx, &mut app, Vec::new(), egui::vec2(1100.0, 2600.0));
        assert!(
            rendered_settings_texts(&first)
                .iter()
                .any(|t| t.contains("SALVO"))
        );
        assert!(
            !has_rendered_color(&first, tint(accent(), 30)),
            "badge SALVO não deve acender sem autosave recente"
        );
        assert!(!app.saved_recently(&ctx));

        app.cfg.viewer_name = "Lucas".into();
        assert!(app.apply_name_edit(&ctx, false));
        assert_eq!(disk(&path).viewer_name, "Lucas");
        assert!(app.saved_recently(&ctx));
        let second = render_settings_page(&ctx, &mut app, Vec::new(), egui::vec2(1100.0, 2600.0));
        assert!(
            rendered_settings_texts(&second)
                .iter()
                .any(|t| t.contains("SALVO")),
            "indicador deve continuar visível após autosave"
        );
        assert!(
            has_rendered_color(&second, tint(accent(), 30)),
            "autosave deve acender o glow do badge SALVO"
        );

        let blocker = dir.join("sem-escrita");
        std::fs::create_dir_all(&blocker).unwrap();
        remember_test_save_path(&ctx, &blocker);
        app.cfg.viewer_name = "Bia".into();
        app.apply_name_edit(&ctx, true);
        assert_eq!(disk(&path).viewer_name, "Lucas");
        assert!(!app.saved_recently(&ctx));
        let failed = render_settings_page(&ctx, &mut app, Vec::new(), egui::vec2(1100.0, 2600.0));
        let failed_colors = rendered_settings_text_colors(&failed);
        assert!(
            !failed_colors
                .iter()
                .any(|(t, _)| t.to_uppercase().contains("SALVO")),
            "falha após autosave não pode manter o badge SALVO: {failed_colors:?}"
        );
        assert!(
            failed_colors
                .iter()
                .any(|(t, c)| t.contains("ERRO AO SALVAR") && *c == warn()),
            "falha deve mostrar badge de erro coerente: {failed_colors:?}"
        );
        assert!(
            !has_rendered_color(&failed, tint(accent(), 30)),
            "falha não pode manter o glow lima do badge SALVO"
        );

        remember_test_save_path(&ctx, &path);
        app.cfg.viewer_name = "Ana".into();
        app.apply_name_edit(&ctx, true);
        let recovered =
            render_settings_page(&ctx, &mut app, Vec::new(), egui::vec2(1100.0, 2600.0));
        let recovered_colors = rendered_settings_text_colors(&recovered);
        assert!(
            recovered_colors
                .iter()
                .any(|(t, c)| t.contains("SALVO") && *c == accent()),
            "autosave seguinte deve restaurar o badge SALVO: {recovered_colors:?}"
        );
        assert!(
            has_rendered_color(&recovered, tint(accent(), 30)),
            "autosave seguinte deve reacender o glow do badge"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela04_quality_segmented_has_all_options_and_persists_each_preset() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (mut app, dir, path) = temp_profile("tela04-quality", &ctx);
        let size = egui::vec2(1100.0, 2600.0);
        let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
        let texts = rendered_settings_texts(&output);
        for expected in ["AUTO", "1080P60", "720P30", "720P60", "1440P60"] {
            assert!(
                texts.iter().any(|t| t == expected),
                "opção {expected:?} ausente: {texts:?}"
            );
        }
        let colors = rendered_settings_text_colors(&output);
        assert!(
            colors.iter().any(|(t, c)| t == "AUTO" && *c == ink()),
            "AUTO deve iniciar marcado: {colors:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t
                    .contains("No AUTO, cada amigo recebe o que o PC e a internet dele aguentam.")),
            "texto de ajuda do AUTO ausente: {texts:?}"
        );

        let steps = [
            ("1080P60", false, 2),
            ("720P30", false, 0),
            ("720P60", false, 1),
            ("1440P60", false, 3),
            ("AUTO", true, 2),
        ];
        for (label, quality_auto, preset) in steps {
            let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
            let center = rendered_text_center(&output, label).expect("opção de qualidade");
            click_settings_position(&ctx, &mut app, center, size);
            assert_eq!(app.cfg.quality_auto, quality_auto, "opção {label}");
            assert_eq!(app.cfg.preset, preset, "opção {label}");
            let saved = disk(&path);
            assert_eq!(saved.quality_auto, quality_auto, "disco: {label}");
            assert_eq!(saved.preset, preset, "disco: {label}");
            assert!(app.saved_recently(&ctx), "autosave: {label}");
            let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
            let colors = rendered_settings_text_colors(&output);
            assert!(
                colors.iter().any(|(t, c)| t == label && *c == ink()),
                "{label} deve ficar marcado após o clique: {colors:?}"
            );
        }

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela04_quality_legacy_720p60_and_1440p60_profiles_are_marked() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (mut app, dir, path) = temp_profile("tela04-quality-legacy", &ctx);
        let size = egui::vec2(1100.0, 2600.0);
        for (preset, label, expected) in [
            (1, "720P60", QualityChoice::P720_60),
            (3, "1440P60", QualityChoice::P1440_60),
        ] {
            app.cfg.quality_auto = false;
            app.cfg.preset = preset;
            app.cfg.save_to(&path);
            assert_eq!(quality_choice(&app.cfg), expected);
            assert_eq!(quality_choice(&disk(&path)), expected);

            let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
            let colors = rendered_settings_text_colors(&output);
            assert!(
                colors.iter().any(|(t, c)| t == label && *c == ink()),
                "perfil legado {label} deve renderizar marcado: {colors:?}"
            );
            let center = rendered_text_center(&output, "AUTO").expect("opção AUTO");
            click_settings_position(&ctx, &mut app, center, size);
            assert!(
                app.cfg.quality_auto,
                "recuperar perfil legado {label} via AUTO"
            );
            assert!(disk(&path).quality_auto);
        }

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela04_switches_expose_descriptive_accessible_names() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        ctx.enable_accesskit();
        let (mut app, dir, _path) = temp_profile("tela04-a11y-switches", &ctx);
        let output = render_settings_page(&ctx, &mut app, Vec::new(), egui::vec2(1100.0, 2600.0));
        let tree = format!("{:?}", output.platform_output.accesskit_update);
        assert!(
            tree.contains("Áudio do PC: ligado"),
            "switch de áudio precisa de nome acessível descritivo: {tree}"
        );
        if cfg!(target_os = "windows") {
            assert!(
                tree.contains("Abrir com o Windows: desligado"),
                "switch de abertura com o Windows precisa de nome acessível descritivo: {tree}"
            );
        }

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela04_pc_audio_switch_is_tactile_and_preserves_app_selection() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (mut app, dir, path) = temp_profile("tela04-audio-switch", &ctx);
        let apps = vec!["Spotify".to_string(), "Discord".to_string()];
        app.cfg.audio = AudioChoice::Apps(apps.clone());
        app.cfg.save_to(&path);
        let size = egui::vec2(1100.0, 2600.0);
        let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
        let texts = rendered_settings_texts(&output);
        assert!(
            texts.iter().any(|t| t.contains("ÁUDIO DE APLICATIVOS")),
            "seção de áudio por aplicativo preservada: {texts:?}"
        );
        let switch =
            rendered_path_center(&output, 52.0, 34.0).expect("switch táctil v2 do áudio do PC");
        click_settings_position(&ctx, &mut app, switch, size);
        assert!(matches!(app.cfg.audio, AudioChoice::Off));
        assert!(matches!(disk(&path).audio, AudioChoice::Off));
        assert!(app.saved_recently(&ctx));

        let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
        let texts = rendered_settings_texts(&output);
        assert!(texts.iter().any(|t| t.contains("ÁUDIO DE APLICATIVOS")));
        assert!(
            texts
                .iter()
                .any(|t| t.to_lowercase().contains("áudio do pc está desligado")),
            "aviso de áudio desligado: {texts:?}"
        );
        let switch = rendered_path_center(&output, 52.0, 34.0).expect("switch para religar");
        click_settings_position(&ctx, &mut app, switch, size);
        assert_eq!(app.cfg.audio, AudioChoice::Apps(apps.clone()));
        assert_eq!(disk(&path).audio, AudioChoice::Apps(apps));

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela04_open_with_windows_card_is_hidden_outside_windows() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (mut app, dir, _path) = temp_profile("tela04-windows-card", &ctx);
        let output = render_settings_page(&ctx, &mut app, Vec::new(), egui::vec2(1100.0, 2600.0));
        let texts = rendered_settings_texts(&output);
        let shown = texts
            .iter()
            .any(|t| t.to_uppercase().contains("ABRIR COM O WINDOWS"));
        if cfg!(target_os = "windows") {
            assert!(shown, "card deve aparecer no Windows: {texts:?}");
        } else {
            assert!(!shown, "card deve ficar oculto fora do Windows: {texts:?}");
        }

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela04_link_action_requires_confirmation_and_copy_feedback() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (mut app, dir, path) = temp_profile("tela04-link", &ctx);
        let _broker = with_owner(&mut app, &path);
        let old_link = app.fixed_invite().expect("convite fixo");
        let old_room = app.cfg.room.clone().expect("sala persistida");
        let size = egui::vec2(1100.0, 2600.0);
        let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
        let colors = rendered_settings_text_colors(&output);
        assert!(
            colors
                .iter()
                .any(|(t, c)| t == "GERAR NOVO LINK" && *c == magenta()),
            "ação GERAR NOVO LINK deve ser magenta #FF2E88: {colors:?}"
        );
        let regen = rendered_text_center(&output, "GERAR NOVO LINK").expect("ação de novo link");
        click_settings_position(&ctx, &mut app, regen, size);
        assert!(
            app.pending_link_change(&ctx),
            "pedir novo link exige confirmação"
        );
        assert_eq!(app.fixed_invite().as_deref(), Some(old_link.as_str()));
        assert_eq!(app.cfg.room.as_ref(), Some(&old_room));
        assert_eq!(disk(&path).room.as_ref(), Some(&old_room));

        let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
        let texts = rendered_settings_texts(&output);
        assert!(
            texts.iter().any(|t| t.contains("Gerar novo link?")),
            "diálogo de confirmação ausente: {texts:?}"
        );
        render_settings_page(
            &ctx,
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            size,
        );
        assert!(!app.pending_link_change(&ctx));
        assert_eq!(app.fixed_invite().as_deref(), Some(old_link.as_str()));
        assert_eq!(app.cfg.room.as_ref(), Some(&old_room));

        let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
        let copy = rendered_text_center(&output, "COPIAR").expect("botão COPIAR");
        let clicked = click_settings_position(&ctx, &mut app, copy, size);
        let copied: Vec<&str> = clicked
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(copied, vec![old_link.as_str()]);
        assert!(app.was_copied(&old_link));
        let output = render_settings_page(&ctx, &mut app, Vec::new(), size);
        assert!(
            rendered_settings_texts(&output)
                .iter()
                .any(|t| t == "COPIADO!"),
            "feedback temporário do botão copiar"
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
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
mod audio_tests {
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
        let target = target.to_lowercase();
        match shape {
            egui::epaint::Shape::Text(t) => {
                if t.galley.text().to_lowercase() == target {
                    let size = t.galley.size();
                    Some(egui::pos2(t.pos.x + size.x / 2.0, t.pos.y + size.y / 2.0))
                } else {
                    None
                }
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_text_center(s, &target)),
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

    fn run_audio_card_frame(
        ctx: &egui::Context,
        app: &mut App,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        app.devices = Some(Vec::new());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(900.0, 500.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| app.audio_card(ui));
            });
        });
        output.textures_delta.clear();
        output
    }

    fn find_rendered_paths_of_size(
        shape: &egui::epaint::Shape,
        width: f32,
        height: f32,
        out: &mut Vec<egui::Rect>,
    ) {
        match shape {
            egui::epaint::Shape::Path(path) if path.closed && !path.points.is_empty() => {
                let min_x = path
                    .points
                    .iter()
                    .map(|p| p.x)
                    .fold(f32::INFINITY, f32::min);
                let max_x = path
                    .points
                    .iter()
                    .map(|p| p.x)
                    .fold(f32::NEG_INFINITY, f32::max);
                let min_y = path
                    .points
                    .iter()
                    .map(|p| p.y)
                    .fold(f32::INFINITY, f32::min);
                let max_y = path
                    .points
                    .iter()
                    .map(|p| p.y)
                    .fold(f32::NEG_INFINITY, f32::max);
                let w = max_x - min_x;
                let h = max_y - min_y;
                if (w - width).abs() <= 0.75 && (h - height).abs() <= 0.75 {
                    out.push(egui::Rect::from_min_max(
                        egui::pos2(min_x, min_y),
                        egui::pos2(max_x, max_y),
                    ));
                }
            }
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    find_rendered_paths_of_size(s, width, height, out);
                }
            }
            _ => {}
        }
    }

    fn find_rendered_paths(out: &egui::FullOutput, width: f32, height: f32) -> Vec<egui::Rect> {
        let mut rects = Vec::new();
        for clipped in &out.shapes {
            find_rendered_paths_of_size(&clipped.shape, width, height, &mut rects);
        }
        rects
    }

    #[test]
    fn audio_card_pending_include_shows_toggle_on_and_click_turns_off() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Off;
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.audio_included_apps.clear();
        app.audio_include_pending_selection = true;

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let out = run_audio_card_frame(&ctx, &mut app, Vec::new());
        let switch = find_rendered_paths(&out, 52.0, 34.0)
            .into_iter()
            .next()
            .expect("switch do Áudio do PC renderizado");
        let knob = find_rendered_paths(&out, 24.0, 24.0)
            .into_iter()
            .find(|r| {
                r.center().x >= switch.left()
                    && r.center().x <= switch.right()
                    && r.center().y >= switch.top()
                    && r.center().y <= switch.bottom()
            })
            .expect("knob do switch renderizado");
        assert!(
            knob.center().x > switch.center().x,
            "pendência Include deve mostrar o switch ligado (knob à direita)"
        );

        let pos = switch.center();
        run_audio_card_frame(
            &ctx,
            &mut app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run_audio_card_frame(
            &ctx,
            &mut app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        );

        assert!(
            !app.audio_include_pending_selection,
            "clicar no switch ligado desliga o áudio e limpa a pendência"
        );
        assert_eq!(app.cfg.audio, AudioChoice::Off);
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
    fn app_rule_save_failure_rolls_back_and_reports_in_3_3() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let dir = std::env::temp_dir().join(format!(
            "instscreen-settings-rule-save-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        remember_test_save_path(&ctx, &path);
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["custom.exe".into()];
        app.cfg.save_to(&path);

        let blocker = dir.join("sem-escrita");
        std::fs::create_dir_all(&blocker).unwrap();
        remember_test_save_path(&ctx, &blocker);
        let (_, center) =
            run_settings_audio_frame(&ctx, &mut app, Vec::new(), Some("Restaurar padrão"));
        let center = center.expect("botão Restaurar padrão visível");
        run_settings_audio_frame(
            &ctx,
            &mut app,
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
            &mut app,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            None,
        );

        assert_eq!(
            app.cfg.audio_excluded_apps,
            vec!["custom.exe".to_string()],
            "falha ao gravar a regra pela 3.3 deve fazer rollback"
        );
        let saved =
            crate::config::AppConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved.audio_excluded_apps,
            vec!["custom.exe".to_string()],
            "arquivo em disco permanece com a regra anterior"
        );
        assert!(!app.saved_recently(&ctx), "falha não pode exibir SALVO");
        let error = app.error.as_deref().expect("erro visível");
        assert!(error.to_lowercase().contains("salvar"), "erro: {error}");

        // Caminho gravável: a mesma alteração na 3.3 salva e acende o SALVO.
        remember_test_save_path(&ctx, &path);
        let (_, center) =
            run_settings_audio_frame(&ctx, &mut app, Vec::new(), Some("Restaurar padrão"));
        let center = center.expect("botão Restaurar padrão visível");
        run_settings_audio_frame(
            &ctx,
            &mut app,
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
            &mut app,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            None,
        );
        let defaults = default_call_apps();
        assert_eq!(app.cfg.audio_excluded_apps, defaults);
        let saved =
            crate::config::AppConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.audio_excluded_apps, defaults);
        assert!(app.saved_recently(&ctx), "sucesso na 3.3 alimenta SALVO");
        assert!(
            app.error.is_none(),
            "erro limpo após salvar: {:?}",
            app.error
        );

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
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
        assert_eq!(app.cfg.audio, AudioChoice::Off);
        assert!(app.audio_app_controls_enabled());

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
    fn disabled_per_app_controls_ignore_clicks_while_pc_audio_is_off() {
        let mut app = App::test_fixture();
        app.cfg.audio = AudioChoice::Off;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = default_call_apps();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let (_, center) =
            run_settings_audio_frame(&ctx, &mut app, Vec::new(), Some("Só estes apps"));
        let center = center.expect("segmento Só estes apps visível");
        run_settings_audio_frame(
            &ctx,
            &mut app,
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
            &mut app,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            None,
        );
        assert_eq!(
            app.cfg.audio_app_mode,
            AudioAppMode::Exclude,
            "controles por app ignoram clique com áudio do PC desligado"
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
