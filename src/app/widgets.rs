//! Reusable UI components, formatting utilities, OS file dialogs, and signal/status helpers.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Pos2, Rect, Response, Sense,
    Shape, Stroke, pos2, vec2,
};
use std::time::Duration;

use super::theme::*;
use crate::audio;

/// One app whose sound goes on the stream (its process tree), checked first.
pub(super) fn app_audio(exe: &str) -> Result<(u32, String), String> {
    #[cfg(windows)]
    let pid = audio::root_pid(exe).ok_or(format!("{exe} não está aberto."))?;
    // Linux: the picker lists PipeWire stream names, which can differ from the /proc process name
    // (flatpak, wrappers), so a missing process is not an error: pid 0 means "match by name".
    #[cfg(target_os = "linux")]
    let pid = audio::root_pid(exe).unwrap_or(0);
    let fake = audio::adopted(pid);
    if !fake.is_empty() {
        return Err(format!(
            "O Windows confundiu o {exe} com o \"pai\" de {} (número de processo \
             reaproveitado): o áudio deles vazaria junto. Feche e abra o {exe} de novo.",
            fake.join(", ")
        ));
    }
    Ok((pid, exe.trim_end_matches(".exe").to_string()))
}

/// Is this process name a candidate for "audio of one app"? User-facing `.exe`s, not
/// shell/service processes. (Linux lists PipeWire app streams instead: `audio::audio_apps`.)
#[cfg(windows)]
pub(super) fn is_app_process(n: &str) -> bool {
    n.to_lowercase().ends_with(".exe") && !is_system_process(n)
}

/// Windows shell/service processes that are never a useful audio source.
#[cfg(windows)]
fn is_system_process(n: &str) -> bool {
    const SKIP: [&str; 14] = [
        "svchost.exe",
        "csrss.exe",
        "conhost.exe",
        "dllhost.exe",
        "runtimebroker.exe",
        "searchhost.exe",
        "sihost.exe",
        "smss.exe",
        "wininit.exe",
        "winlogon.exe",
        "services.exe",
        "lsass.exe",
        "fontdrvhost.exe",
        "instscreen.exe",
    ];
    SKIP.iter().any(|s| s.eq_ignore_ascii_case(n))
}

/// 45° chamfered rectangle: cuts the top-left and bottom-right corners with equal x/y steps.
pub(super) fn chamfer_polygon(rect: Rect, cut: f32) -> Vec<Pos2> {
    let max_cut = (rect.width().min(rect.height()) * 0.5).max(0.0);
    let c = cut.clamp(0.0, max_cut);
    if c <= 0.0 {
        return vec![
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom(),
            rect.left_bottom(),
        ];
    }
    vec![
        pos2(rect.left() + c, rect.top()),
        rect.right_top(),
        pos2(rect.right(), rect.bottom() - c),
        pos2(rect.right() - c, rect.bottom()),
        rect.left_bottom(),
        pos2(rect.left(), rect.top() + c),
    ]
}

fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// Stacked glow layers `(grow, alpha)` outside a primary/live shape: the outer layer alone is
/// ~30% and the inner overlap composites to ~43% (additive ~50%), inside the design band of
/// 30–50%.
const GLOW_LAYERS: [(f32, u8); 3] = [(8.0, 77), (5.0, 25), (2.5, 25)];

/// Stacked glow layers `(grow, radius, alpha)` of a live status badge: the outer layer is ~30%
/// and the inner overlap composites to ~37% (additive ~40%), also inside 30–50%.
const BADGE_GLOW_LAYERS: [(f32, u8, u8); 2] =
    [(5.0, CORNER_RADIUS + 2, 77), (2.5, CORNER_RADIUS + 1, 25)];

fn chamfer_shapes(
    rect: Rect,
    cut: f32,
    fill: Color32,
    stroke: Stroke,
    glow: Option<Color32>,
    focus: bool,
) -> Vec<Shape> {
    let mut out = Vec::new();
    if let Some(g) = glow {
        for (grow, alpha) in GLOW_LAYERS {
            let r = rect.expand(grow);
            out.push(Shape::convex_polygon(
                chamfer_polygon(r, cut + grow * 0.5),
                with_alpha(g, alpha),
                Stroke::NONE,
            ));
        }
    }
    out.push(Shape::convex_polygon(
        chamfer_polygon(rect, cut),
        fill,
        Stroke::NONE,
    ));
    if stroke.width > 0.0 {
        let inset = stroke.width * 0.5;
        let r = rect.shrink(inset);
        out.push(Shape::convex_polygon(
            chamfer_polygon(r, (cut - inset).max(0.0)),
            Color32::TRANSPARENT,
            stroke,
        ));
    }
    if focus {
        let r = rect.expand(2.0);
        out.push(Shape::convex_polygon(
            chamfer_polygon(r, cut + 1.5),
            Color32::TRANSPARENT,
            Stroke::new(2.0, accent()),
        ));
    }
    out
}

/// Visual tone of a [`chamfer_button`]. Glow belongs only to the primary action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChamferButtonTone {
    Primary,
    Secondary,
    Danger,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ButtonPaint {
    fill: Color32,
    stroke: Stroke,
    text: Color32,
    glow: Option<Color32>,
    focus: bool,
}

fn button_paint(
    tone: ChamferButtonTone,
    h: f32,
    enabled: bool,
    hovered: bool,
    active: bool,
    focused: bool,
) -> ButtonPaint {
    let focus = enabled && focused;
    let hot = enabled && (hovered || active);
    match tone {
        ChamferButtonTone::Primary => ButtonPaint {
            fill: if !enabled {
                accent().gamma_multiply(0.35)
            } else if hot {
                accent_hi()
            } else {
                accent()
            },
            stroke: Stroke::new(BORDER_WIDTH, if enabled { accent() } else { border() }),
            text: if enabled { ink() } else { muted_fg() },
            glow: enabled.then_some(accent()),
            focus,
        },
        ChamferButtonTone::Secondary => ButtonPaint {
            fill: if !enabled {
                surface_2().gamma_multiply(0.6)
            } else if hot {
                s3()
            } else {
                surface_2()
            },
            stroke: Stroke::new(BORDER_WIDTH, if focus || hot { accent() } else { border() }),
            text: if enabled { text() } else { muted_fg() },
            glow: None,
            focus,
        },
        ChamferButtonTone::Danger => {
            let solid = h >= 44.0;
            ButtonPaint {
                fill: if !enabled {
                    magenta_bg().gamma_multiply(0.6)
                } else if solid {
                    magenta()
                } else if hot {
                    magenta_bg().gamma_multiply(1.35)
                } else {
                    magenta_bg()
                },
                stroke: Stroke::new(
                    BORDER_WIDTH,
                    if focus || hot {
                        magenta()
                    } else {
                        magenta_line()
                    },
                ),
                text: if !enabled {
                    muted_fg()
                } else if solid {
                    ink()
                } else {
                    magenta_tx()
                },
                glow: None,
                focus,
            }
        }
    }
}

fn accessible_text(text: &str) -> String {
    let plain: String = text.chars().filter(|c| !is_icon_pua(*c)).collect();
    let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.is_empty() {
        text.trim().to_string()
    } else {
        words
    }
}

fn button_layout_job(
    text: &str,
    tone: ChamferButtonTone,
    h: f32,
    color: Color32,
) -> egui::text::LayoutJob {
    let (size, family) = match tone {
        ChamferButtonTone::Primary => (if h >= 44.0 { 16.0 } else { 13.5 }, display()),
        ChamferButtonTone::Secondary => (
            if h >= 44.0 {
                13.0
            } else if h >= 32.0 {
                12.0
            } else {
                11.0
            },
            mono(),
        ),
        ChamferButtonTone::Danger => (if h >= 44.0 { 16.0 } else { 12.0 }, display()),
    };
    let rendered = text.to_uppercase();
    let mut job = egui::text::LayoutJob::default();
    for c in rendered.chars() {
        let family = if is_icon_pua(c) {
            icons()
        } else {
            family.clone()
        };
        job.append(
            &icon_glyph(c).to_string(),
            0.0,
            egui::text::TextFormat {
                font_id: FontId::new(size, family),
                color,
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
    }
    job
}

/// Chamfered 45° action button: native keyboard focus/activation via `egui::Button`, custom
/// Painter shape with 1 px border, accessible label and a lime glow only on the primary action.
pub(super) fn chamfer_button(
    ui: &mut egui::Ui,
    text: &str,
    tone: ChamferButtonTone,
    h: f32,
) -> Response {
    let enabled = ui.is_enabled();
    let initial = button_paint(tone, h, enabled, false, false, false);
    let job = button_layout_job(text, tone, h, initial.text);
    let accessible = accessible_text(text);
    let bg_idx = ui.painter().add(Shape::Noop);
    let response = ui.add(
        egui::Button::new(job)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, h)),
    );
    let hovered = enabled && response.hovered();
    let active = enabled && response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let paint = button_paint(tone, h, enabled, hovered, active, focused);
    let rect = response.rect;
    let cut = (rect.height() * 0.28).clamp(6.0, 14.0);
    ui.painter().set(
        bg_idx,
        Shape::Vec(chamfer_shapes(
            rect,
            cut,
            paint.fill,
            paint.stroke,
            paint.glow,
            paint.focus,
        )),
    );
    let info = accessible.clone();
    response
        .widget_info(move || egui::WidgetInfo::labeled(egui::Role::Button, enabled, info.clone()));
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// A chamfered HUD card; place it around grouped content with a 1 px token border.
#[derive(Clone, Copy, Debug)]
pub(super) struct ChamferFrame {
    fill: Color32,
    stroke: Stroke,
    cut: f32,
    margin: Margin,
    glow: Option<Color32>,
}

impl ChamferFrame {
    pub(super) fn new(fill: Color32) -> Self {
        Self {
            fill,
            stroke: Stroke::new(BORDER_WIDTH, border()),
            cut: CHAMFER_CUT,
            margin: Margin::same(0),
            glow: None,
        }
    }

    pub(super) fn stroke(mut self, stroke: Stroke) -> Self {
        self.stroke = stroke;
        self
    }

    pub(super) fn cut(mut self, cut: f32) -> Self {
        self.cut = cut;
        self
    }

    pub(super) fn margin(mut self, margin: Margin) -> Self {
        self.margin = margin;
        self
    }

    pub(super) fn glow(mut self, color: Color32) -> Self {
        self.glow = Some(color);
        self
    }

    fn shapes(&self, rect: Rect) -> Vec<Shape> {
        chamfer_shapes(rect, self.cut, self.fill, self.stroke, self.glow, false)
    }

    pub(super) fn paint(&self, ui: &egui::Ui, rect: Rect) {
        ui.painter().add(Shape::Vec(self.shapes(rect)));
    }

    pub(super) fn show<R>(
        &self,
        ui: &mut egui::Ui,
        add: impl FnOnce(&mut egui::Ui) -> R,
    ) -> egui::InnerResponse<R> {
        let idx = ui.painter().add(Shape::Noop);
        let resp = egui::Frame::new().inner_margin(self.margin).show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
        let rect = resp.response.rect;
        ui.painter().set(idx, Shape::Vec(self.shapes(rect)));
        resp
    }
}

/// Textual status states used across the Neon Arena screens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BadgeState {
    Online,
    Live,
    Waiting,
    Connecting,
    Reconnecting,
    Offline,
    Error,
}

impl BadgeState {
    pub(super) fn from_label(text: &str) -> Self {
        match text.trim().to_uppercase().as_str() {
            "ONLINE" => Self::Online,
            "AO VIVO" => Self::Live,
            "AGUARDANDO" => Self::Waiting,
            "CONECTANDO" => Self::Connecting,
            "RECONECTANDO" => Self::Reconnecting,
            "SEM CONEXÃO" => Self::Offline,
            "ERRO" => Self::Error,
            _ => Self::Live,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Online => "ONLINE",
            Self::Live => "AO VIVO",
            Self::Waiting => "AGUARDANDO",
            Self::Connecting => "CONECTANDO",
            Self::Reconnecting => "RECONECTANDO",
            Self::Offline => "SEM CONEXÃO",
            Self::Error => "ERRO",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Self::Online => accent(),
            Self::Live | Self::Error => magenta(),
            Self::Waiting => muted_fg(),
            Self::Connecting => info(),
            Self::Reconnecting => warn(),
            Self::Offline => dim(),
        }
    }

    fn glows(self) -> bool {
        self == Self::Live
    }
}

/// Rounded 4 px status badge with 1 px border; only ONLINE and AO VIVO glow.
pub(super) fn status_badge(ui: &mut egui::Ui, state: BadgeState) -> Response {
    status_badge_with_text(ui, state, state.label())
}

pub(super) fn status_badge_with_text(ui: &mut egui::Ui, state: BadgeState, text: &str) -> Response {
    let color = state.color();
    let rendered = text.to_uppercase();
    let g = ui
        .painter()
        .layout_no_wrap(rendered, FontId::new(11.0, mono()), color);
    let dot = 7.0;
    let pad_x = 10.0;
    let size = vec2(
        g.size().x + pad_x * 2.0 + dot + 6.0,
        (g.size().y + 8.0).max(24.0),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    if state.glows() {
        for (grow, radius, alpha) in BADGE_GLOW_LAYERS {
            p.rect_filled(rect.expand(grow), radius, with_alpha(color, alpha));
        }
    }
    p.rect_filled(rect, CORNER_RADIUS, with_alpha(color, 28));
    p.rect_stroke(
        rect,
        CORNER_RADIUS,
        Stroke::new(BORDER_WIDTH, with_alpha(color, 170)),
        egui::StrokeKind::Inside,
    );
    let t = ui.input(|i| i.time) as f32;
    let dot_r = if state == BadgeState::Live {
        let pulse = 0.5 + 0.5 * (t * 2.6).sin();
        2.4 + 0.9 * pulse
    } else {
        3.0
    };
    let dot_c = pos2(rect.left() + pad_x + dot * 0.5 - 1.0, rect.center().y);
    p.circle_filled(dot_c, dot_r, color);
    let text_pos = pos2(
        dot_c.x + dot * 0.5 + 6.0,
        rect.center().y - g.size().y * 0.5,
    );
    p.galley(text_pos, g, color);
    if state == BadgeState::Live {
        ui.ctx().request_repaint_after(Duration::from_millis(80));
    }
    let info = if text.is_empty() {
        state.label().to_string()
    } else {
        text.to_string()
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, info.clone()));
    resp
}

/// HUD stat block: mono uppercase label over a mono value, radius 4 and 1 px border.
pub(super) const HUD_STAT_HEIGHT: f32 = 56.0;

pub(super) fn hud_stat(ui: &mut egui::Ui, label: &str, value: &str, accent: Color32) -> Response {
    let w = ui.available_width().clamp(88.0, 240.0);
    let (rect, response) = ui.allocate_exact_size(vec2(w, HUD_STAT_HEIGHT), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CORNER_RADIUS, surface());
    p.rect_stroke(
        rect,
        CORNER_RADIUS,
        Stroke::new(BORDER_WIDTH, border()),
        egui::StrokeKind::Inside,
    );
    let max_w = (rect.width() - 24.0).max(24.0);
    let mut label_job = egui::text::LayoutJob::simple_singleline(
        label.to_uppercase(),
        FontId::new(10.5, mono()),
        muted_fg(),
    );
    label_job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
    let label_galley = p.layout_job(label_job);
    let mut value_job = egui::text::LayoutJob::simple_singleline(
        value.to_uppercase(),
        FontId::new(18.0, mono()),
        accent,
    );
    value_job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
    let value_galley = p.layout_job(value_job);
    p.galley(
        pos2(rect.left() + 12.0, rect.top() + 9.0),
        label_galley,
        muted_fg(),
    );
    let y = rect.bottom() - 10.0 - value_galley.size().y;
    p.galley(pos2(rect.left() + 12.0, y), value_galley, accent);
    let info = format!("{label}: {value}");
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, info.clone()));
    response
}

/// A rack section: muted title (+ optional note), its content, inside a chamfered card.
pub(super) fn section<R>(
    ui: &mut egui::Ui,
    title: &str,
    note: &str,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let r = ChamferFrame::new(surface())
        .margin(Margin::symmetric(18, 16))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(dt(title, 13.0).color(muted_fg()));
                if !note.is_empty() {
                    ui.add(egui::Label::new(muted(note, 12.0).color(dim())).truncate());
                }
            });
            add(ui)
        });
    r.inner
}

/// A dark "monitor" frame: the preview and the watch page live inside one.
pub(super) fn screen(ui: &egui::Ui, r: Rect, border: Stroke) {
    let live_edge = border.color == live() || border.color == magenta();
    let mut frame = ChamferFrame::new(screen_bg()).stroke(border).cut(14.0);
    if live_edge {
        frame = frame.glow(border.color);
    }
    frame.paint(ui, r);
}

/// A small label in a screen's top-left corner ("PRÉVIA", "AO VIVO").
pub(super) fn screen_tag(ui: &egui::Ui, r: Rect, text: &str, fill: Color32) {
    let g = ui
        .painter()
        .layout_no_wrap(text.into(), FontId::new(11.0, display()), Color32::WHITE);
    let tag = Rect::from_min_size(r.min + vec2(12.0, 12.0), g.size() + vec2(16.0, 8.0));
    ui.painter().rect_filled(tag, CORNER_RADIUS, fill);
    ui.painter()
        .galley(tag.min + vec2(8.0, 4.0), g, Color32::WHITE);
}

pub(super) enum Thumb<'a> {
    Tex(&'a egui::TextureHandle),
    Placeholder(&'a str),
}

/// A source in the rack: thumbnail, name, detail, radio. Selected = raised + amber bar.
pub(super) fn source_row(
    ui: &mut egui::Ui,
    selected: bool,
    title: &str,
    sub: &str,
    thumb: Thumb,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::click());
    let p = ui.painter();
    if selected || resp.hovered() {
        p.rect_filled(r, 4, s2());
    }
    if selected {
        p.rect_stroke(r, 4, Stroke::new(1.0, line()), egui::StrokeKind::Inside);
        p.rect_filled(
            Rect::from_min_size(r.left_top() + vec2(0.0, 9.0), vec2(3.0, r.height() - 18.0)),
            2,
            acc(),
        );
    }
    let th = Rect::from_min_size(r.left_top() + vec2(8.0, 7.0), vec2(74.0, 42.0));
    match thumb {
        Thumb::Tex(t) => egui::Image::new(t).corner_radius(3).paint_at(ui, th),
        Thumb::Placeholder(glyph) => {
            p.rect_filled(th, 3, s3());
            p.text(
                th.center(),
                Align2::CENTER_CENTER,
                gl(glyph),
                FontId::new(18.0, icons()),
                dim(),
            );
        }
    }
    let x = th.right() + 12.0;
    let room = r.right() - 34.0 - x;
    let line = |text: &str, font: FontId, color: Color32| {
        let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(20.0));
        ui.painter().layout_job(job)
    };
    let t = line(title, FontId::new(13.5, semibold()), tx());
    let s = line(sub, FontId::proportional(12.0), mut_());
    let y = r.center().y - (t.size().y + s.size().y) / 2.0;
    ui.painter().galley(pos2(x, y), t.clone(), tx());
    ui.painter().galley(pos2(x, y + t.size().y), s, mut_());
    let dot = pos2(r.right() - 18.0, r.center().y);
    if selected {
        ui.painter().circle_filled(dot, 8.0, acc());
        ui.painter().circle_filled(dot, 4.5, s2());
        ui.painter().circle_filled(dot, 3.0, acc());
    } else {
        ui.painter()
            .circle_stroke(dot, 7.5, Stroke::new(1.5, dim()));
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, title));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// How many friends fit: one slot per viewer allowed, amber when the upload covers it.
pub(super) fn slots(ui: &mut egui::Ui, fit: usize, total: usize) {
    let (r, _) = ui.allocate_exact_size(vec2(total as f32 * 26.0 - 4.0, 8.0), Sense::hover());
    for i in 0..total {
        let s = Rect::from_min_size(r.min + vec2(i as f32 * 26.0, 0.0), vec2(22.0, 8.0));
        ui.painter()
            .rect_filled(s, 2, if i < fit { acc() } else { s3() });
    }
}

pub(super) fn primary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    chamfer_button(ui, text, ChamferButtonTone::Primary, 44.0)
}

pub(super) fn ghost(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    chamfer_button(ui, text, ChamferButtonTone::Secondary, h)
}

/// Hot-magenta destructive action: stop, leave. `h` 44 for the main action, smaller in bars.
pub(super) fn danger(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    chamfer_button(ui, text, ChamferButtonTone::Danger, h)
}

/// A toggle that reads as pressed when on (light fill).
pub(super) fn toggle(ui: &mut egui::Ui, on: bool, text: &str, h: f32) -> egui::Response {
    let r = ui.add(
        egui::Button::new(rich(text, 13.5, if on { bg() } else { tx() }))
            .fill(if on { tx() } else { s2() })
            .stroke(Stroke::new(1.0, if on { tx() } else { line() }))
            .min_size(vec2(h, h))
            .corner_radius(4),
    );
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, text));
    r
}

/// Segmented control: one bordered strip, equal segments, the selected one amber.
pub(super) fn segmented(ui: &mut egui::Ui, labels: &[&str], sel: &mut usize) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
    let n = labels.len();
    let w = rect.width() / n as f32;
    for (i, l) in labels.iter().enumerate() {
        let r = Rect::from_min_size(rect.min + vec2(i as f32 * w, 0.0), vec2(w, rect.height()));
        let resp = ui
            .interact(r, ui.scope_id().with(("seg", labels[0], i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let on = *sel == i;
        let (l4, r4) = (if i == 0 { 4 } else { 0 }, if i + 1 == n { 4 } else { 0 });
        let cr = CornerRadius {
            nw: l4,
            sw: l4,
            ne: r4,
            se: r4,
        };
        let fill = if on {
            acc()
        } else if resp.hovered() {
            s2()
        } else {
            input()
        };
        let p = ui.painter();
        p.rect_filled(r, cr, fill);
        if i > 0 {
            p.vline(r.left(), r.y_range(), Stroke::new(1.0, line()));
        }
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            *l,
            FontId::new(12.5, semibold()),
            if on {
                ink()
            } else if resp.hovered() {
                tx()
            } else {
                mut_()
            },
        );
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, *l));
        if resp.clicked() {
            *sel = i;
        }
    }
    ui.painter()
        .rect_stroke(rect, 4, Stroke::new(1.0, line()), egui::StrokeKind::Inside);
}

/// "AO VIVO" tag with a breathing dot (only shown over video, which repaints anyway).
pub(super) fn live_pill(ui: &mut egui::Ui, text: &str) {
    let state = BadgeState::from_label(text);
    if text.trim().eq_ignore_ascii_case(state.label()) {
        let _ = status_badge(ui, state);
    } else {
        let _ = status_badge_with_text(ui, state, text);
    }
}

pub(super) fn avatar_color(name: &str) -> Color32 {
    let h = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    avatars()[h as usize % avatars().len()]
}

pub(super) fn avatar(ui: &mut egui::Ui, name: &str, size: f32) -> Rect {
    let (r, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let c = avatar_color(name);
    ui.painter()
        .circle_filled(r.center(), size / 2.0, c.gamma_multiply(0.2));
    let initial: String = name.chars().next().unwrap_or('?').to_uppercase().collect();
    ui.painter().text(
        r.center(),
        Align2::CENTER_CENTER,
        initial,
        FontId::new(size * 0.44, display()),
        c,
    );
    r
}

/// A channel in the channel list. Selected = raised + amber bar on the left, optional unread badge.
pub(super) fn channel_row_badge(
    ui: &mut egui::Ui,
    selected: bool,
    glyph: &str,
    name: &str,
    unread: usize,
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    let p = ui.painter();
    if selected || resp.hovered() {
        p.rect_filled(r, 4, s2());
    }
    if selected {
        p.rect_filled(
            Rect::from_min_size(r.left_top(), vec2(3.0, r.height())),
            CornerRadius {
                nw: 4,
                sw: 4,
                ne: 0,
                se: 0,
            },
            acc(),
        );
    }
    let family = if glyph == "#" || glyph == "@" {
        FontFamily::Proportional
    } else {
        icons()
    };
    p.text(
        r.left_center() + vec2(12.0, 0.0),
        Align2::LEFT_CENTER,
        gl(glyph),
        FontId::new(15.0, family),
        dim(),
    );
    p.text(
        r.left_center() + vec2(32.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        FontId::new(14.0, semibold()),
        if selected || unread > 0 { tx() } else { mut_() },
    );
    if unread > 0 && !selected {
        let txt = if unread > 99 {
            "99+".into()
        } else {
            unread.to_string()
        };
        let g = p.layout_no_wrap(txt, FontId::new(11.0, display()), ink());
        let w = (g.size().x + 10.0).max(18.0);
        let pill =
            Rect::from_center_size(pos2(r.right() - w / 2.0 - 6.0, r.center().y), vec2(w, 16.0));
        p.rect_filled(pill, 8, acc());
        p.galley(pill.center() - g.size() / 2.0, g, ink());
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, name));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn channel_row(
    ui: &mut egui::Ui,
    selected: bool,
    glyph: &str,
    name: &str,
) -> egui::Response {
    channel_row_badge(ui, selected, glyph, name, 0)
}

/// Clamps a modal dialog's width and max height so it never overflows the app window (`f54ed3c`).
pub(crate) fn dialog_bounds(width: f32, screen_w: f32, screen_h: f32) -> (f32, f32) {
    let w = width.min((screen_w - 80.0).max(160.0));
    let h = (screen_h - 140.0).max(160.0);
    (w, h)
}

/// A centered dialog: normal-size title, padding inside.
pub(super) fn dialog<'a>(
    ctx: &egui::Context,
    title: &str,
    open: &'a mut bool,
    width: f32,
) -> egui::Window<'a> {
    let screen = ctx.content_rect();
    let (w, h) = dialog_bounds(width, screen.width(), screen.height());
    egui::Window::new(dt(title, 17.0))
        .min_width(w)
        .max_width(w)
        .max_height(h)
        .vscroll(true)
        .open(open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .frame(
            egui::Frame::new()
                .fill(surface())
                .stroke(Stroke::new(BORDER_WIDTH, border()))
                .corner_radius(CORNER_RADIUS)
                .inner_margin(18)
                .shadow(egui::Shadow {
                    offset: [0, 16],
                    blur: 40,
                    spread: 0,
                    color: Color32::from_black_alpha(140),
                }),
        )
}

/// A room link without its secret (`t=` and everything after it).
pub(crate) fn redact(link: &str) -> String {
    match link.find("t=") {
        Some(i) => format!("{}t=…", &link[..i]),
        None => link.to_string(),
    }
}

/// 0 = connecting, 1 = bad, 2 = ok, 3 = great.
pub(super) fn signal_level(connected: bool, rtt: Option<u32>, loss: Option<f32>) -> u8 {
    let (rtt, loss) = (rtt.unwrap_or(0), loss.unwrap_or(0.0));
    if !connected {
        0
    } else if loss > 5.0 || rtt > 250 {
        1
    } else if loss > 1.0 || rtt > 120 {
        2
    } else {
        3
    }
}

pub(super) fn signal_bars(ui: &mut egui::Ui, level: u8) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(18.0, 16.0), Sense::hover());
    let c = match level {
        0 => dim(),
        1 => warn(),
        _ => ok(),
    };
    for i in 0..3u8 {
        let h = 6.0 + i as f32 * 4.0;
        let x = r.left() + i as f32 * 6.0;
        let bar = Rect::from_min_max(pos2(x, r.bottom() - h), pos2(x + 4.0, r.bottom()));
        ui.painter()
            .rect_filled(bar, 1.5, if i < level { c } else { s3() });
    }
    resp
}

/// 60 s sparkline in `r`, scaled to its own peak.
pub(super) fn sparkline(ui: &egui::Ui, r: Rect, series: &[f32], color: Color32) {
    if series.len() < 2 {
        ui.painter()
            .hline(r.x_range(), r.bottom() - 1.0, Stroke::new(1.0, line()));
        return;
    }
    let max = series.iter().cloned().fold(0.0f32, f32::max).max(1e-3) * 1.15;
    let step = r.width() / 59.0;
    let n = series.len();
    let pts: Vec<_> = series
        .iter()
        .enumerate()
        .map(|(i, v)| {
            pos2(
                r.right() - (n - 1 - i) as f32 * step,
                r.bottom() - (v / max).clamp(0.0, 1.0) * r.height(),
            )
        })
        .collect();
    ui.painter().line(pts, Stroke::new(1.6, color));
}

/// A meter in the live transport bar: divider, HUD stat, sparkline.
pub(super) fn meter(ui: &mut egui::Ui, label: &str, value: String, series: &[f32], color: Color32) {
    let (d, _) = ui.allocate_exact_size(vec2(1.0, 40.0), Sense::hover());
    ui.painter().vline(
        d.center().x,
        d.y_range(),
        Stroke::new(BORDER_WIDTH, border()),
    );
    let (cell, _) = ui.allocate_exact_size(vec2(146.0, HUD_STAT_HEIGHT), Sense::hover());
    let stat_rect = Rect::from_min_size(cell.min, vec2(92.0, HUD_STAT_HEIGHT));
    let _ = ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(stat_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            hud_stat(ui, label, &value, color);
        },
    );
    let spark = Rect::from_min_size(
        pos2(cell.right() - 48.0, cell.center().y - 13.0),
        vec2(46.0, 26.0),
    );
    sparkline(ui, spark, series, color);
}

/// Brand mark: amber tile with a monitor glyph, drawn in code like the tray icon.
pub(super) fn logo(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 5, acc());
    let screen = Rect::from_center_size(r.center() - vec2(0.0, 2.0), vec2(14.0, 10.0));
    p.rect_stroke(screen, 2, Stroke::new(2.0, ink()), egui::StrokeKind::Middle);
    p.line_segment(
        [
            pos2(r.center().x - 3.5, r.bottom() - 6.0),
            pos2(r.center().x + 3.5, r.bottom() - 6.0),
        ],
        Stroke::new(2.0, ink()),
    );
    ui.add_space(-2.0);
    ui.label(dt("instScreen", 16.0));
}

pub(super) fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// A tab in the top bar: full bar height, amber underline when selected, status dot.
pub(super) fn tab(
    ui: &mut egui::Ui,
    selected: bool,
    label: &str,
    dot: Option<Color32>,
) -> egui::Response {
    let g = ui
        .painter()
        .layout_no_wrap(label.into(), FontId::new(14.0, semibold()), tx());
    let w = g.size().x + 32.0 + if dot.is_some() { 14.0 } else { 0.0 };
    let (r, resp) = ui.allocate_exact_size(vec2(w, ui.available_height()), Sense::click());
    let p = ui.painter();
    let c = if selected || resp.hovered() {
        tx()
    } else {
        mut_()
    };
    p.galley(pos2(r.left() + 16.0, r.center().y - g.size().y / 2.0), g, c);
    if let Some(d) = dot {
        p.circle_filled(pos2(r.right() - 20.0, r.center().y), 3.0, d);
    }
    if selected {
        p.rect_filled(
            Rect::from_min_max(pos2(r.left(), r.bottom() - 2.0), r.right_bottom()),
            0,
            acc(),
        );
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, selected, label));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Icon + bold + muted facts in one row; only the bold part when narrow.
pub(super) fn facts_row(ui: &mut egui::Ui, items: &[(&str, &str, &str)]) {
    let full = ui.available_width() > 720.0;
    ui.spacing_mut().item_spacing.x = 6.0;
    for (k, (g, b, s)) in items.iter().enumerate() {
        if k > 0 {
            ui.add_space(18.0);
        }
        ui.label(icon(g, 14.0, acc()));
        ui.label(sb(*b, 13.0));
        if full {
            ui.label(muted(*s, 13.0));
        }
    }
}

/// Debug/test-only component sample: exercises the Neon Arena tokens, embedded faces, chamfer
/// geometry, focus ring, status badges and HUD stats without touching the app's routing.
#[cfg(any(test, debug_assertions))]
pub(super) struct ComponentSample {
    pub(super) frame: Rect,
    pub(super) primary: Response,
    pub(super) ghost: Response,
    pub(super) danger: Response,
    pub(super) online: Response,
    pub(super) live: Response,
    pub(super) waiting: Response,
    pub(super) stat: Response,
}

#[cfg(any(test, debug_assertions))]
pub(super) fn component_sample(ui: &mut egui::Ui) -> ComponentSample {
    let mut primary = None;
    let mut ghost = None;
    let mut danger = None;
    let mut online = None;
    let mut live = None;
    let mut waiting = None;
    let mut stat = None;
    let frame = ChamferFrame::new(surface())
        .margin(Margin::symmetric(18, 16))
        .show(ui, |ui| {
            ui.set_width(520.0);
            ui.label(dt("SUA SALA ESTÁ PRONTA", 26.0).color(text()));
            ui.label(
                egui::RichText::new("Mande o link no grupo. Quem clicar entra direto.")
                    .size(13.5)
                    .family(body())
                    .color(muted_fg()),
            );
            ui.horizontal(|ui| {
                primary = Some(chamfer_button(
                    ui,
                    "Transmitir",
                    ChamferButtonTone::Primary,
                    44.0,
                ));
                ghost = Some(chamfer_button(
                    ui,
                    "Copiar link",
                    ChamferButtonTone::Secondary,
                    36.0,
                ));
                danger = Some(chamfer_button(ui, "Parar", ChamferButtonTone::Danger, 44.0));
            });
            ui.horizontal(|ui| {
                online = Some(status_badge(ui, BadgeState::Online));
                live = Some(status_badge(ui, BadgeState::Live));
                waiting = Some(status_badge(ui, BadgeState::Waiting));
                let _ = status_badge(ui, BadgeState::Connecting);
            });
            stat = Some(hud_stat(ui, "Taxa", "60 FPS", accent()));
        })
        .response
        .rect;
    ComponentSample {
        frame,
        primary: primary.unwrap(),
        ghost: ghost.unwrap(),
        danger: danger.unwrap(),
        online: online.unwrap(),
        live: live.unwrap(),
        waiting: waiting.unwrap(),
        stat: stat.unwrap(),
    }
}

/// Debug-only native sample window: `INSTSCREEN_DEBUG_NEON_SAMPLE=1` opens it before the normal
/// app initializes any profile, broker, media, tray or user data. Excluded from release builds.
#[cfg(debug_assertions)]
#[derive(Default)]
struct NeonSampleApp {
    focus_requested: bool,
}

#[cfg(debug_assertions)]
impl eframe::App for NeonSampleApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {}

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(bg()).inner_margin(Margin::same(24)))
            .show(ui, |ui| {
                let sample = component_sample(ui);
                debug_assert!(sample.frame.contains_rect(sample.primary.rect));
                debug_assert!(sample.frame.contains_rect(sample.ghost.rect));
                debug_assert!(sample.frame.contains_rect(sample.danger.rect));
                debug_assert!(sample.frame.contains_rect(sample.stat.rect));
                debug_assert!(sample.online.rect.width() > 20.0);
                debug_assert!(sample.live.rect.width() > 20.0);
                debug_assert!(sample.waiting.rect.width() > 20.0);
                if !self.focus_requested {
                    ui.ctx().memory_mut(|m| m.request_focus(sample.primary.id));
                    self.focus_requested = true;
                    ui.ctx().request_repaint();
                }
            });
    }
}

/// Starts the debug-only component sample window, independent of the app's normal startup.
#[cfg(debug_assertions)]
pub(super) fn run_debug_neon_sample() -> anyhow::Result<()> {
    let title = "instScreen — amostra Neon Arena (debug)";
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_app_id("instscreen-neon-sample")
            .with_inner_size([640.0, 560.0])
            .with_min_inner_size([560.0, 480.0])
            .with_icon(window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        title,
        options,
        Box::new(|cc| {
            fonts(&cc.egui_ctx);
            style(&cc.egui_ctx);
            Ok(Box::new(NeonSampleApp::default()))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 700.0))),
            ..Default::default()
        }
    }

    #[test]
    fn neon_arena_tokens_geometry_and_text_states() {
        assert_eq!(bg(), Color32::from_rgb(0x0A, 0x0A, 0x10));
        assert_eq!(surface(), Color32::from_rgb(0x12, 0x12, 0x1C));
        assert_eq!(surface_2(), Color32::from_rgb(0x1A, 0x1A, 0x28));
        assert_eq!(border(), Color32::from_rgb(0x2A, 0x2A, 0x3D));
        assert_eq!(accent(), Color32::from_rgb(0xC6, 0xFF, 0x1A));
        assert_eq!(magenta(), Color32::from_rgb(0xFF, 0x2E, 0x88));
        assert_eq!(info(), Color32::from_rgb(0x22, 0xE1, 0xFF));
        assert_eq!(text(), Color32::from_rgb(0xF2, 0xF2, 0xF7));
        assert_eq!(muted_fg(), Color32::from_rgb(0x8A, 0x8A, 0xA3));
        assert_eq!(CORNER_RADIUS, 4);
        assert_eq!(BORDER_WIDTH, 1.0);

        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(120.0, 40.0));
        let pts = chamfer_polygon(rect, CHAMFER_CUT);
        assert_eq!(pts.len(), 6);
        assert_eq!(pts[0], pos2(22.0, 20.0));
        assert_eq!(pts[5], pos2(10.0, 32.0));
        assert_eq!(pts[0].x - pts[5].x, 12.0);
        assert_eq!((pts[0].x - pts[5].x).abs(), (pts[0].y - pts[5].y).abs());
        assert_eq!(pts[1], rect.right_top());
        assert_eq!(pts[3], pos2(rect.right() - 12.0, rect.bottom()));

        assert_eq!(BadgeState::Online.label(), "ONLINE");
        assert_eq!(BadgeState::Live.label(), "AO VIVO");
        assert_eq!(BadgeState::Waiting.label(), "AGUARDANDO");
        assert_eq!(BadgeState::Connecting.label(), "CONECTANDO");
        assert_eq!(BadgeState::Reconnecting.label(), "RECONECTANDO");
        assert_eq!(BadgeState::Offline.label(), "SEM CONEXÃO");
        assert_eq!(BadgeState::Error.label(), "ERRO");
        assert!(!BadgeState::Online.glows());
        assert!(BadgeState::Live.glows());
        assert!(!BadgeState::Waiting.glows());
        assert!(!BadgeState::Connecting.glows());

        let primary_paint =
            button_paint(ChamferButtonTone::Primary, 44.0, true, false, false, false);
        assert_eq!(primary_paint.fill, accent());
        assert_eq!(primary_paint.stroke.width, BORDER_WIDTH);
        assert_eq!(primary_paint.glow, Some(accent()));
        let ghost_paint =
            button_paint(ChamferButtonTone::Secondary, 36.0, true, true, false, false);
        assert_eq!(ghost_paint.glow, None);
        assert_eq!(ghost_paint.stroke.color, accent());
        let danger_paint = button_paint(ChamferButtonTone::Danger, 44.0, true, false, false, false);
        assert_eq!(danger_paint.fill, magenta());
        assert_eq!(danger_paint.glow, None);
        let focused = button_paint(ChamferButtonTone::Secondary, 36.0, true, false, false, true);
        assert!(focused.focus);

        let accessible = accessible_text("\u{E8C8}  Copiar link");
        assert_eq!(accessible, "Copiar link");
    }

    fn glow_opacity(alphas: impl IntoIterator<Item = u8>) -> (f32, f32) {
        let mut keep = 1.0_f32;
        let mut sum = 0.0_f32;
        for alpha in alphas {
            let a = f32::from(alpha) / 255.0;
            sum += a;
            keep *= 1.0 - a;
        }
        ((1.0 - keep) * 100.0, sum * 100.0)
    }

    #[test]
    fn glow_stays_in_design_band_and_only_primary_or_live_glows() {
        for (name, outer, (peak, sum)) in [
            (
                "primary",
                GLOW_LAYERS[0].1,
                glow_opacity(GLOW_LAYERS.map(|(_, alpha)| alpha)),
            ),
            (
                "live badge",
                BADGE_GLOW_LAYERS[0].2,
                glow_opacity(BADGE_GLOW_LAYERS.map(|(_, _, alpha)| alpha)),
            ),
        ] {
            let outer = f32::from(outer) / 255.0 * 100.0;
            assert!(
                (30.0..=50.0).contains(&outer),
                "{name} outer glow {outer:.1}% outside 30–50%"
            );
            assert!(
                (30.0..=50.0).contains(&peak),
                "{name} glow peak {peak:.1}% outside 30–50%"
            );
            assert!(
                (30.0..=50.0).contains(&sum),
                "{name} glow sum {sum:.1}% outside 30–50%"
            );
        }

        assert_eq!(
            button_paint(ChamferButtonTone::Primary, 44.0, true, false, false, false).glow,
            Some(accent())
        );
        for tone in [ChamferButtonTone::Secondary, ChamferButtonTone::Danger] {
            assert_eq!(
                button_paint(tone, 44.0, true, false, false, false).glow,
                None,
                "{tone:?} must not glow"
            );
        }
        for state in [
            BadgeState::Waiting,
            BadgeState::Connecting,
            BadgeState::Reconnecting,
            BadgeState::Offline,
            BadgeState::Error,
        ] {
            assert!(!state.glows(), "{state:?} must not glow");
        }
        assert!(!BadgeState::Online.glows());
        assert!(BadgeState::Live.glows());
    }

    #[test]
    fn component_sample_renders_fonts_geometry_focus_and_text() {
        let ctx = egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);

        let mut first = None;
        let mut output = ctx.run_ui(sample_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                first = Some(component_sample(ui));
            });
        });
        output.textures_delta.clear();
        let first = first.unwrap();

        // The three embedded OFL families and the legacy aliases all shape glyphs.
        for family in [display(), body(), mono(), semibold(), icons()] {
            let width = ctx.fonts_mut(|f| {
                f.layout_no_wrap(
                    "SUA SALA 0123".into(),
                    FontId::new(18.0, family.clone()),
                    Color32::WHITE,
                )
                .size()
                .x
            });
            assert!(width > 0.0, "family {family:?} produced no glyphs");
        }
        assert!(first.frame.contains_rect(first.primary.rect));
        assert!(first.frame.contains_rect(first.ghost.rect));
        assert!(first.frame.contains_rect(first.stat.rect));
        assert!(first.primary.rect.height() >= 43.5);
        assert_eq!(first.primary.rect.height(), first.danger.rect.height());
        assert!(first.online.rect.width() > 20.0);
        assert!(first.waiting.rect.width() > first.online.rect.width());
        assert_eq!(first.stat.rect.height(), HUD_STAT_HEIGHT);
        assert_eq!(first.live.rect.height(), 24.0);
        assert!(!first.primary.has_focus());
        let focus_id = first.primary.id;

        ctx.memory_mut(|m| m.request_focus(focus_id));
        let mut focused = None;
        let mut output = ctx.run_ui(sample_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let s = component_sample(ui);
                focused = Some(s.primary.has_focus());
            });
        });
        output.textures_delta.clear();
        assert_eq!(focused, Some(true));

        let mut activated = None;
        let mut raw = sample_input();
        raw.events.push(egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut output = ctx.run_ui(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let s = component_sample(ui);
                activated = Some(s.primary.clicked());
            });
        });
        output.textures_delta.clear();
        assert_eq!(activated, Some(true));
    }
}
