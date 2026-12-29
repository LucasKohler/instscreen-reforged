//! Reusable UI components, formatting utilities, OS file dialogs, and signal/status helpers.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Pos2, Rect, Response, Sense,
    Shape, Stroke, Vec2, pos2, vec2,
};
use std::ops::RangeInclusive;
use std::sync::Arc;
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

/// Soft light around a shape, like the design's `drop-shadow(0 0 24px …)`: one blurred
/// rectangle instead of stacked solid outlines, which showed hard edges.
fn glow_shape(rect: Rect, color: Color32, blur: u8, alpha: u8) -> Shape {
    egui::Shadow {
        offset: [0, 0],
        blur,
        spread: 0,
        color: with_alpha(color, alpha),
    }
    .as_shape(rect, CORNER_RADIUS)
    .into()
}

/// Glow of the primary action and of live frames: 36% at the edge.
const GLOW_BLUR: u8 = 34;
const GLOW_ALPHA: u8 = 92;
/// Smaller glow of the status badges.
const BADGE_GLOW_BLUR: u8 = 16;
const BADGE_GLOW_ALPHA: u8 = 64;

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
        out.push(glow_shape(rect, g, GLOW_BLUR, GLOW_ALPHA));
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

// ---------- Neon Arena v2 tactical overlays, chamfer panels and controls ----------

fn tactical_grid_color() -> Color32 {
    Color32::from_rgba_unmultiplied(42, 42, 61, 61)
}

fn specular_color() -> Color32 {
    Color32::from_rgba_unmultiplied(255, 255, 255, 15)
}

fn tactical_grid_segments(rect: Rect) -> Vec<[Pos2; 2]> {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return Vec::new();
    }
    let mut segments = Vec::new();
    let mut x = rect.left();
    while x <= rect.right() + 0.01 {
        segments.push([pos2(x, rect.top()), pos2(x, rect.bottom())]);
        x += GRID_STEP;
    }
    let mut y = rect.top();
    while y <= rect.bottom() + 0.01 {
        segments.push([pos2(rect.left(), y), pos2(rect.right(), y)]);
        y += GRID_STEP;
    }
    segments
}

/// Tactical grid: 1 px lines every 32 px in rgba(42, 42, 61, 0.24), batched into one shape.
pub(super) fn paint_tactical_grid(painter: &egui::Painter, rect: Rect) {
    let stroke = Stroke::new(1.0, tactical_grid_color());
    let shapes: Vec<Shape> = tactical_grid_segments(rect)
        .into_iter()
        .map(|points| Shape::line_segment(points, stroke))
        .collect();
    if !shapes.is_empty() {
        painter.add(Shape::Vec(shapes));
    }
}

/// Gradient stops `(radius fraction, alpha)` of the ambient light, from the design's CSS.
const AMBIENT_STOPS: [(f32, f32); 3] = [(0.0, 0.10), (0.34, 0.03), (0.66, 0.0)];
/// Tela 03's approved light: 11% at the center, 3% at 36%, gone at 68%.
pub(super) const AMBIENT_STOPS_VIVO: [(f32, f32); 3] = [(0.0, 0.11), (0.36, 0.03), (0.68, 0.0)];

/// Radial gradient as one small mesh (the GPU interpolates between the stops): no visible rings
/// and each pixel is painted once, unlike stacked translucent circles.
fn ambient_pool_mesh_stops(
    center: Pos2,
    extent: f32,
    color: Color32,
    intensity: f32,
    stops: &[(f32, f32)],
) -> egui::Mesh {
    const SEGMENTS: u32 = 64;
    let mut mesh = egui::Mesh::default();
    let tint = |alpha: f32| {
        with_alpha(
            color,
            ((alpha * intensity).clamp(0.0, 1.0) * 255.0).round() as u8,
        )
    };
    mesh.colored_vertex(center, tint(stops[0].1));
    for (frac, alpha) in &stops[1..] {
        for i in 0..SEGMENTS {
            let a = i as f32 / SEGMENTS as f32 * std::f32::consts::TAU;
            mesh.colored_vertex(center + Vec2::angled(a) * extent * *frac, tint(*alpha));
        }
    }
    for i in 0..SEGMENTS {
        let next = (i + 1) % SEGMENTS;
        let (a, b) = (1 + i, 1 + next);
        let (c, d) = (a + SEGMENTS, b + SEGMENTS);
        mesh.add_triangle(0, a, b);
        mesh.add_triangle(a, c, b);
        mesh.add_triangle(b, c, d);
    }
    mesh
}

fn ambient_pool_mesh(center: Pos2, extent: f32, color: Color32, intensity: f32) -> egui::Mesh {
    ambient_pool_mesh_stops(center, extent, color, intensity, &AMBIENT_STOPS)
}

/// Ambient light pool: 10% at the center, 3% at 34% of the longest side, gone at 66%.
pub(super) fn paint_ambient_pool(
    painter: &egui::Painter,
    rect: Rect,
    center_norm: Vec2,
    color: Color32,
    intensity: f32,
) {
    let extent = rect.width().max(rect.height());
    if extent <= 0.0 || intensity <= 0.0 {
        return;
    }
    let center = rect.min + vec2(rect.width() * center_norm.x, rect.height() * center_norm.y);
    painter
        .with_clip_rect(rect)
        .add(ambient_pool_mesh(center, extent, color, intensity));
}

/// Tela 03 background light: 11% at 36%/42%, 3% at 36% of the extent, gone at 68%.
pub(super) fn paint_ambient_pool_vivo(
    painter: &egui::Painter,
    rect: Rect,
    center_norm: Vec2,
    color: Color32,
    intensity: f32,
) {
    let extent = rect.width().max(rect.height());
    if extent <= 0.0 || intensity <= 0.0 {
        return;
    }
    let center = rect.min + vec2(rect.width() * center_norm.x, rect.height() * center_norm.y);
    painter.with_clip_rect(rect).add(ambient_pool_mesh_stops(
        center,
        extent,
        color,
        intensity,
        &AMBIENT_STOPS_VIVO,
    ));
}

fn hud_bracket_segments(rect: Rect, arm_len: f32) -> Vec<[Pos2; 2]> {
    let arm = arm_len
        .max(0.0)
        .min(rect.width() * 0.5)
        .min(rect.height() * 0.5);
    if arm <= 0.0 {
        return Vec::new();
    }
    let (l, t, r, b) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    vec![
        [pos2(r, t), pos2(r - arm, t)],
        [pos2(r, t), pos2(r, t + arm)],
        [pos2(l, b), pos2(l + arm, b)],
        [pos2(l, b), pos2(l, b - arm)],
    ]
}

/// L-shaped HUD brackets on the top-right and bottom-left corners: the other two are chamfered.
pub(super) fn paint_hud_brackets(
    painter: &egui::Painter,
    rect: Rect,
    arm_len: f32,
    thickness: f32,
    color: Color32,
) {
    if thickness <= 0.0 {
        return;
    }
    let stroke = Stroke::new(thickness, color);
    let shapes: Vec<Shape> = hud_bracket_segments(rect, arm_len)
        .into_iter()
        .map(|points| Shape::line_segment(points, stroke))
        .collect();
    if !shapes.is_empty() {
        painter.add(Shape::Vec(shapes));
    }
}

fn card_specular_shape(rect: Rect, cut: f32) -> Option<Shape> {
    let start = rect.left() + cut.max(0.0);
    if rect.width() <= 0.0 || start >= rect.right() {
        return None;
    }
    Some(Shape::line_segment(
        [
            pos2(start, rect.top() + 0.5),
            pos2(rect.right(), rect.top() + 0.5),
        ],
        Stroke::new(1.0, specular_color()),
    ))
}

fn paint_card_specular_with_cut(painter: &egui::Painter, rect: Rect, cut: f32) {
    if let Some(shape) = card_specular_shape(rect, cut) {
        painter.add(shape);
    }
}

/// Top 1 px specular highlight in rgba(255, 255, 255, 0.06).
pub(super) fn paint_card_specular(painter: &egui::Painter, rect: Rect) {
    paint_card_specular_with_cut(painter, rect, 0.0);
}

/// Optional HUD corner brackets drawn by [`chamfer_panel`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PanelBrackets {
    pub(super) arm_len: f32,
    pub(super) thickness: f32,
    pub(super) color: Color32,
}

/// Chamfered panel/card with optional top specular line and HUD brackets.
pub(super) fn chamfer_panel(
    painter: &egui::Painter,
    rect: Rect,
    cut: f32,
    fill: Color32,
    stroke: Stroke,
    specular: bool,
    brackets: Option<PanelBrackets>,
) {
    let shapes = chamfer_shapes(rect, cut, fill, stroke, None, false);
    if !shapes.is_empty() {
        painter.add(Shape::Vec(shapes));
    }
    if specular {
        if cut > 0.0 {
            paint_card_specular_with_cut(painter, rect, cut);
        } else {
            paint_card_specular(painter, rect);
        }
    }
    if let Some(b) = brackets {
        paint_hud_brackets(painter, rect, b.arm_len, b.thickness, b.color);
    }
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
        let (size, family) = if is_icon_pua(c) {
            (size + 4.0, icons())
        } else {
            (size, family.clone())
        };
        job.append(
            &c.to_string(),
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
    let padding = ui.spacing().button_padding;
    ui.spacing_mut().button_padding.x = match tone {
        ChamferButtonTone::Secondary => 14.0,
        _ if h >= 44.0 => 26.0,
        _ => 16.0,
    };
    let response = ui.add(
        egui::Button::new(job)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, h)),
    );
    ui.spacing_mut().button_padding = padding;
    let hovered = enabled && response.hovered();
    let active = enabled && response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let paint = button_paint(tone, h, enabled, hovered, active, focused);
    let rect = response.rect;
    let cut = match tone {
        ChamferButtonTone::Secondary => CHAMFER_SM,
        _ => (rect.height() * 0.28).clamp(6.0, 14.0),
    };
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

#[derive(Clone, Copy, Debug, PartialEq)]
struct SwitchPaint {
    track_fill: Color32,
    track_stroke: Stroke,
    knob_rect: Rect,
    knob_fill: Color32,
    knob_stroke: Stroke,
    focus: bool,
    glow: Option<Color32>,
}

fn switch_paint(
    rect: Rect,
    on: bool,
    accent: Color32,
    enabled: bool,
    hovered: bool,
    active: bool,
    focused: bool,
) -> SwitchPaint {
    let hovered = enabled && hovered;
    let active = enabled && active;
    let focus = enabled && focused;
    let pad = if active { 5.0 } else { 4.0 };
    let knob_side = (rect.height() - pad * 2.0).clamp(8.0, 24.0);
    let travel = (rect.width() - pad * 2.0 - knob_side).max(0.0);
    let knob_x = if on {
        rect.left() + pad + knob_side * 0.5 + travel
    } else {
        rect.left() + pad + knob_side * 0.5
    };
    let knob_rect =
        Rect::from_center_size(pos2(knob_x, rect.center().y), vec2(knob_side, knob_side));
    if !enabled {
        return SwitchPaint {
            track_fill: surface_2().gamma_multiply(0.55),
            track_stroke: Stroke::new(BORDER_WIDTH, border().gamma_multiply(0.6)),
            knob_rect,
            knob_fill: subtle().gamma_multiply(0.55),
            knob_stroke: Stroke::new(BORDER_WIDTH, border().gamma_multiply(0.5)),
            focus: false,
            glow: None,
        };
    }
    let track_fill = if on {
        with_alpha(
            accent,
            if active {
                84
            } else if hovered {
                60
            } else {
                44
            },
        )
    } else if active {
        surface_2().gamma_multiply(1.15)
    } else if hovered {
        surface_hover()
    } else {
        surface_2()
    };
    let track_stroke = if on || hovered || active || focus {
        Stroke::new(BORDER_WIDTH, accent_hi())
    } else {
        Stroke::new(BORDER_WIDTH, border())
    };
    let (knob_fill, knob_stroke) = if on {
        (
            if active {
                accent.gamma_multiply(0.85)
            } else if hovered {
                accent_hi()
            } else {
                accent
            },
            Stroke::new(BORDER_WIDTH, if active { accent } else { accent_hi() }),
        )
    } else {
        (
            if hovered { text() } else { muted_fg() },
            Stroke::new(BORDER_WIDTH, if hovered { accent_hi() } else { border() }),
        )
    };
    SwitchPaint {
        track_fill,
        track_stroke,
        knob_rect,
        knob_fill,
        knob_stroke,
        focus,
        glow: on.then_some(accent),
    }
}

/// Neon Arena tactile switch with hover, focus, pressed and disabled states.
pub(super) fn tactile_switch(
    ui: &mut egui::Ui,
    on: &mut bool,
    accent: Color32,
    enabled: bool,
) -> Response {
    let interactive = enabled && ui.is_enabled();
    let bg_idx = ui.painter().add(Shape::Noop);
    let mut response = ui.add_enabled(
        interactive,
        egui::Button::new("")
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(48.0, 28.0)),
    );
    if interactive && response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let hovered = interactive && response.hovered();
    let active = interactive && response.is_pointer_button_down_on();
    let focused = interactive && response.has_focus();
    let rect = response.rect;
    let paint = switch_paint(rect, *on, accent, interactive, hovered, active, focused);
    let round = CornerRadius::same((rect.height() * 0.5) as u8);
    let mut shapes = Vec::new();
    if let Some(glow) = paint.glow {
        let halo = egui::Shadow {
            offset: [0, 0],
            blur: 12,
            spread: 0,
            color: with_alpha(glow, 60),
        };
        shapes.push(halo.as_shape(rect, round).into());
    }
    shapes.push(
        egui::epaint::RectShape::new(
            rect,
            round,
            paint.track_fill,
            paint.track_stroke,
            egui::StrokeKind::Inside,
        )
        .into(),
    );
    shapes.push(Shape::circle_filled(
        paint.knob_rect.center(),
        paint.knob_rect.width() * 0.5,
        paint.knob_fill,
    ));
    if paint.focus {
        shapes.push(Shape::rect_stroke(
            rect.expand(3.0),
            CornerRadius::same((rect.height() * 0.5) as u8 + 3),
            Stroke::new(1.5, accent_hi()),
            egui::StrokeKind::Inside,
        ));
    }
    ui.painter().set(bg_idx, Shape::Vec(shapes));
    let state = *on;
    let label = if state { "ligado" } else { "desligado" };
    response.widget_info(move || {
        egui::WidgetInfo::selected(egui::Role::CheckBox, interactive, state, label)
    });
    if interactive {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn ordered_range(range: &RangeInclusive<f32>) -> (f32, f32) {
    let a = *range.start();
    let b = *range.end();
    if a <= b { (a, b) } else { (b, a) }
}

fn slider_track_rect(rect: Rect) -> Rect {
    let inset = 8.0_f32.min(rect.width() * 0.25);
    let h = 6.0_f32.min(rect.height().max(2.0));
    Rect::from_min_max(
        pos2(rect.left() + inset, rect.center().y - h * 0.5),
        pos2(rect.right() - inset, rect.center().y + h * 0.5),
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SliderPaint {
    track_rect: Rect,
    fill_rect: Option<Rect>,
    fill_frac: f32,
    thumb_rect: Rect,
    track_fill: Color32,
    track_stroke: Stroke,
    fill: Color32,
    thumb_fill: Color32,
    thumb_stroke: Stroke,
    focus: bool,
    glow: Option<Color32>,
}

#[allow(clippy::too_many_arguments)]
fn slider_paint(
    rect: Rect,
    value: f32,
    range: RangeInclusive<f32>,
    accent: Color32,
    enabled: bool,
    hovered: bool,
    active: bool,
    focused: bool,
) -> SliderPaint {
    let (lo, hi) = ordered_range(&range);
    let span = hi - lo;
    let fill_frac = if span > 0.0 && value.is_finite() {
        ((value - lo) / span).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let hovered = enabled && hovered;
    let active = enabled && active;
    let focus = enabled && focused;
    let track_rect = slider_track_rect(rect);
    let fill_rect = if fill_frac > 0.0 {
        Some(Rect::from_min_max(
            track_rect.left_top(),
            pos2(
                track_rect.left() + track_rect.width() * fill_frac,
                track_rect.bottom(),
            ),
        ))
    } else {
        None
    };
    let thumb_size = if active {
        vec2(12.0, 18.0)
    } else {
        vec2(14.0, 22.0)
    };
    let thumb_center = pos2(
        track_rect.left() + track_rect.width() * fill_frac,
        rect.center().y,
    );
    let thumb_rect = Rect::from_center_size(thumb_center, thumb_size);
    let track_fill = if !enabled {
        input().gamma_multiply(0.55)
    } else if active {
        surface_hover().gamma_multiply(0.85)
    } else if hovered {
        surface_hover()
    } else {
        input()
    };
    let track_stroke = if !enabled {
        Stroke::new(BORDER_WIDTH, border().gamma_multiply(0.5))
    } else if focus || active {
        Stroke::new(BORDER_WIDTH, accent_hi())
    } else if hovered {
        Stroke::new(BORDER_WIDTH, accent)
    } else {
        Stroke::new(BORDER_WIDTH, border())
    };
    let fill = if enabled {
        if active { accent_hi() } else { accent }
    } else {
        accent.gamma_multiply(0.35)
    };
    let thumb_fill = if !enabled {
        subtle().gamma_multiply(0.6)
    } else if active {
        accent.gamma_multiply(0.85)
    } else if hovered || focus {
        accent_hi()
    } else {
        accent
    };
    let thumb_stroke = if !enabled {
        Stroke::new(BORDER_WIDTH, border().gamma_multiply(0.5))
    } else if active {
        Stroke::new(BORDER_WIDTH, accent_hi())
    } else if hovered || focus {
        Stroke::new(BORDER_WIDTH, text())
    } else {
        Stroke::new(BORDER_WIDTH, ink())
    };
    SliderPaint {
        track_rect,
        fill_rect,
        fill_frac,
        thumb_rect,
        track_fill,
        track_stroke,
        fill,
        thumb_fill,
        thumb_stroke,
        focus,
        glow: (enabled && (focus || hovered || active)).then_some(accent),
    }
}

/// Neon slider with chamfered track, accent fill and highlighted chamfered thumb.
pub(super) fn neon_slider(
    ui: &mut egui::Ui,
    value: &mut f32,
    range: RangeInclusive<f32>,
    accent: Color32,
    enabled: bool,
) -> Response {
    let interactive = enabled && ui.is_enabled();
    let width = ui.available_width().clamp(120.0, 420.0);
    let (rect, mut response) = ui.allocate_exact_size(
        vec2(width, 28.0),
        if interactive {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        },
    );
    let (lo, hi) = ordered_range(&range);
    let span = hi - lo;
    let original = *value;
    let mut display_value = if original.is_finite() {
        original.clamp(lo, hi)
    } else {
        lo
    };
    let mut changed = interactive && (!original.is_finite() || display_value != original);
    let track = slider_track_rect(rect);
    if interactive {
        if (response.dragged() || response.clicked())
            && let Some(ptr) = response.interact_pointer_pos()
        {
            let t = ((ptr.x - track.left()) / track.width().max(1e-3)).clamp(0.0, 1.0);
            let next = lo + t * span;
            if next != display_value {
                display_value = next;
                changed = true;
            }
        }
        if response.has_focus() {
            let (left, right) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowDown),
                    i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowUp),
                )
            });
            let step = if span > 0.0 { span / 100.0 } else { 0.0 };
            if left {
                let next = (display_value - step).clamp(lo, hi);
                if next != display_value {
                    display_value = next;
                    changed = true;
                }
            }
            if right {
                let next = (display_value + step).clamp(lo, hi);
                if next != display_value {
                    display_value = next;
                    changed = true;
                }
            }
        }
    }
    if changed {
        *value = display_value;
        response.mark_changed();
    }
    let hovered = interactive && response.hovered();
    let active = interactive && (response.is_pointer_button_down_on() || response.dragged());
    let focused = interactive && response.has_focus();
    let paint = slider_paint(
        rect,
        display_value,
        range,
        accent,
        interactive,
        hovered,
        active,
        focused,
    );
    let mut shapes = Vec::new();
    let track_cut = (paint.track_rect.height() * 0.45).clamp(1.5, 3.0);
    shapes.push(Shape::convex_polygon(
        chamfer_polygon(paint.track_rect, track_cut),
        paint.track_fill,
        Stroke::NONE,
    ));
    let inset = paint.track_stroke.width * 0.5;
    shapes.push(Shape::convex_polygon(
        chamfer_polygon(paint.track_rect.shrink(inset), (track_cut - inset).max(0.0)),
        Color32::TRANSPARENT,
        paint.track_stroke,
    ));
    if let Some(fill_rect) = paint.fill_rect {
        let fill_cut = (fill_rect.height() * 0.45).clamp(1.0, track_cut);
        shapes.push(Shape::convex_polygon(
            chamfer_polygon(fill_rect, fill_cut),
            paint.fill,
            Stroke::NONE,
        ));
    }
    if let Some(glow) = paint.glow {
        shapes.push(Shape::convex_polygon(
            chamfer_polygon(paint.thumb_rect.expand(3.0), 5.5),
            with_alpha(glow, 30),
            Stroke::NONE,
        ));
    }
    let thumb_cut =
        (paint.thumb_rect.width().min(paint.thumb_rect.height()) * 0.28).clamp(3.0, CHAMFER_SM);
    shapes.push(Shape::convex_polygon(
        chamfer_polygon(paint.thumb_rect, thumb_cut),
        paint.thumb_fill,
        paint.thumb_stroke,
    ));
    if paint.focus {
        shapes.push(Shape::convex_polygon(
            chamfer_polygon(paint.thumb_rect.expand(2.0), thumb_cut + 1.0),
            Color32::TRANSPARENT,
            Stroke::new(1.5, accent_hi()),
        ));
    }
    ui.painter().add(Shape::Vec(shapes));
    let accessible = format!("{:.2}", display_value);
    response.widget_info(move || {
        egui::WidgetInfo::labeled(egui::Role::Slider, interactive, accessible.clone())
    });
    if interactive {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn progress_fill_rect(rect: Rect, progress: f32) -> Option<Rect> {
    if !progress.is_finite() || progress <= 0.0 {
        return None;
    }
    let inner = rect.shrink(1.0);
    if inner.width() <= 0.0 || inner.height() <= 0.0 {
        return None;
    }
    let width = inner.width() * progress.clamp(0.0, 1.0);
    if width <= 0.0 {
        return None;
    }
    Some(Rect::from_min_max(
        inner.left_top(),
        pos2(inner.left() + width, inner.bottom()),
    ))
}

/// Chamfered progress bar (used by the CONECTANDO state).
pub(super) fn chamfer_progress_bar(ui: &mut egui::Ui, progress: f32, accent: Color32, height: f32) {
    let h = height.max(4.0);
    let w = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let cut = (h * 0.45).clamp(2.0, CHAMFER_SM);
    let mut shapes = chamfer_shapes(
        rect,
        cut,
        input(),
        Stroke::new(BORDER_WIDTH, border()),
        None,
        false,
    );
    if let Some(fill_rect) = progress_fill_rect(rect, progress) {
        let fill_cut = (cut - 1.0).max(0.0);
        shapes.push(Shape::convex_polygon(
            chamfer_polygon(fill_rect, fill_cut),
            accent,
            Stroke::NONE,
        ));
    }
    ui.painter().add(Shape::Vec(shapes));
}

pub(super) const HUD_TELEMETRY_HEIGHT: f32 = 90.0;
pub(super) const LIVE_TELEMETRY_GAP: f32 = 16.0;
pub(super) const LIVE_VIEWER_ROW_HEIGHT: f32 = 70.0;
pub(super) const LIVE_SIGNAL_BAR_HEIGHTS: [f32; 4] = [6.0, 8.0, 12.0, 14.0];

/// Integrated telemetry graph: sparkline, histogram bars or connection signal bars.
#[derive(Clone, Copy, Debug)]
pub(super) enum TelemetryGraph<'a> {
    Sparkline(&'a [f32]),
    Bars(&'a [f32]),
    Signal(u8),
}

fn paint_telemetry_bars(painter: &egui::Painter, rect: Rect, series: &[f32], color: Color32) {
    let painter = painter.with_clip_rect(rect);
    if series.is_empty() {
        painter.hline(
            rect.x_range(),
            rect.bottom() - 1.0,
            Stroke::new(1.0, border()),
        );
        return;
    }
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let gap = 2.0_f32;
    let max_bars = (((rect.width() + gap) / (1.0 + gap)).floor() as usize).max(1);
    let visible = series.len().min(max_bars);
    let recent = &series[series.len() - visible..];
    let max = recent.iter().cloned().fold(0.0_f32, f32::max).max(1e-3);
    let stride = (rect.width() + gap) / visible as f32;
    let bar_w = (stride - gap).clamp(0.0, rect.width());
    for (i, v) in recent.iter().enumerate() {
        let t = if v.is_finite() {
            (v / max).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let h = (rect.height() * t).max(1.0).min(rect.height());
        let x = rect.left() + i as f32 * stride;
        let bar_left = x.min(rect.right());
        let bar_right = (x + bar_w).min(rect.right()).max(bar_left);
        let bar = Rect::from_min_max(
            pos2(bar_left, rect.bottom() - h),
            pos2(bar_right, rect.bottom()),
        );
        painter.rect_filled(bar, 1.0, color);
    }
}

pub(super) fn paint_signal_bars(painter: &egui::Painter, rect: Rect, level: u8) {
    let color = match level {
        0 => dim(),
        1 => warn(),
        _ => ok(),
    };
    let gap = 3.0_f32;
    let bar_w = ((rect.width() - gap * 2.0) / 3.0).max(1.0);
    for i in 0..3u8 {
        let h = rect.height() * ((i + 1) as f32 / 3.0);
        let x = rect.left() + i as f32 * (bar_w + gap);
        let bar = Rect::from_min_max(pos2(x, rect.bottom() - h), pos2(x + bar_w, rect.bottom()));
        let fill = if i < level { color } else { s3() };
        painter.rect_filled(bar, 1.0, fill);
    }
}

/// Live TAXA/LATÊNCIA sparkline points, scaled by the series' own min and max so any
/// variation is visible instead of flattening against a zero baseline.
pub(super) fn live_sparkline_points(rect: Rect, series: &[f32]) -> Vec<Pos2> {
    let vals: Vec<f32> = series.iter().copied().filter(|v| v.is_finite()).collect();
    if vals.is_empty() {
        return Vec::new();
    }
    let min = vals.iter().copied().fold(f32::INFINITY, f32::min);
    let max = vals.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let span = max - min;
    let inset = 0.9;
    let usable_h = (rect.height() - inset * 2.0).max(0.0);
    let n = vals.len();
    vals.iter()
        .enumerate()
        .map(|(i, v)| {
            let x = if n == 1 {
                rect.center().x
            } else {
                rect.left() + rect.width() * i as f32 / (n - 1) as f32
            };
            let t = if span.abs() < 1e-6 {
                0.5
            } else {
                ((v - min) / span).clamp(0.0, 1.0)
            };
            pos2(x, rect.bottom() - inset - t * usable_h)
        })
        .collect()
}

pub(super) fn paint_live_sparkline(
    painter: &egui::Painter,
    rect: Rect,
    series: &[f32],
    color: Color32,
) {
    let pts = live_sparkline_points(rect, series);
    if pts.len() < 2 {
        painter.hline(
            rect.x_range(),
            rect.center().y,
            Stroke::new(1.0, with_alpha(color, 110)),
        );
        return;
    }
    painter.line(pts, Stroke::new(1.75, color));
}

/// Geometry + alpha of the four live BITRATE bars: 4 px wide, 2 px apart, 60%..100%.
pub(super) fn live_bitrate_bars_geometry(rect: Rect, series: &[f32]) -> Vec<(Rect, f32)> {
    let vals: Vec<f32> = series.iter().copied().filter(|v| v.is_finite()).collect();
    if vals.is_empty() {
        return Vec::new();
    }
    let recent = &vals[vals.len().saturating_sub(4)..];
    let min = recent.iter().copied().fold(f32::INFINITY, f32::min);
    let max = recent.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let span = max - min;
    let bar_w = 4.0_f32.min(rect.width() / 4.0);
    let slot = if rect.width() >= 22.0 {
        6.0
    } else {
        (rect.width() / 4.0).max(1.0)
    };
    let mut out = Vec::new();
    for (i, v) in recent.iter().enumerate() {
        let t = if span.abs() < 1e-6 {
            0.5
        } else {
            ((v - min) / span).clamp(0.0, 1.0)
        };
        let frac = 0.6 + 0.4 * t;
        let h = (rect.height() * frac).clamp(1.0, rect.height());
        let x = rect.left() + i as f32 * slot;
        let bar = Rect::from_min_size(pos2(x, rect.bottom() - h), vec2(bar_w, h));
        out.push((bar, frac));
    }
    out
}

pub(super) fn paint_live_bitrate_bars(
    painter: &egui::Painter,
    rect: Rect,
    series: &[f32],
    color: Color32,
) {
    for (bar, alpha) in live_bitrate_bars_geometry(rect, series) {
        let fill = with_alpha(color, (alpha.clamp(0.0, 1.0) * 255.0).round() as u8);
        painter.rect_filled(bar, 1.5, fill);
    }
}

pub(super) fn paint_live_signal_icon(
    painter: &egui::Painter,
    rect: Rect,
    level: u8,
    color: Color32,
) {
    let gap = 1.0_f32;
    let bar_w = ((rect.width() - gap * 3.0) / 4.0).max(1.0);
    let heights = [4.0, 7.0, 10.0, rect.height()];
    for (i, h) in heights.into_iter().enumerate() {
        let h = h.min(rect.height());
        let x = rect.left() + i as f32 * (bar_w + gap);
        let bar = Rect::from_min_max(pos2(x, rect.bottom() - h), pos2(x + bar_w, rect.bottom()));
        let fill = if i < level as usize { color } else { border() };
        painter.rect_filled(bar, 0.5, fill);
    }
}

/// Live telemetry card (Tela 03): 16 px padding, 48x16 min/max sparkline, 22x14 four-bar
/// bitrate graph and the 15 px REDE signal icon.
pub(super) fn hud_telemetry_card_vivo(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    accent: Color32,
    graph: TelemetryGraph<'_>,
) -> Response {
    let w = ui.available_width().max(120.0);
    let (rect, response) = ui.allocate_exact_size(vec2(w, HUD_TELEMETRY_HEIGHT), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        CORNER_RADIUS,
        surface(),
        Stroke::new(BORDER_WIDTH, border()),
        egui::StrokeKind::Inside,
    );
    let pad = 16.0;
    let label_g = p.layout_no_wrap(label.to_uppercase(), FontId::new(11.0, mono()), muted_fg());
    p.galley(
        pos2(rect.left() + pad, rect.top() + pad),
        label_g,
        muted_fg(),
    );
    let room = (rect.width() - pad * 2.0).max(20.0);
    let base_size = if label.eq_ignore_ascii_case("REDE") {
        18.0
    } else {
        24.0
    };
    let mut value_g = p.layout_no_wrap(value.to_string(), FontId::new(base_size, mono()), accent);
    if value_g.size().x > room {
        let shrunk = (base_size * (room / value_g.size().x)).floor().max(10.0);
        value_g = p.layout_no_wrap(value.to_string(), FontId::new(shrunk, mono()), accent);
    }
    let value_y = rect.bottom() - pad - value_g.size().y;
    p.galley(pos2(rect.left() + pad, value_y), value_g, accent);
    match graph {
        TelemetryGraph::Sparkline(series) => {
            let r = Rect::from_min_size(
                pos2(rect.right() - pad - 48.0, rect.top() + pad),
                vec2(48.0, 16.0),
            );
            paint_live_sparkline(p, r, series, accent);
        }
        TelemetryGraph::Bars(series) => {
            let r = Rect::from_min_size(
                pos2(rect.right() - pad - 22.0, rect.top() + pad + 1.0),
                vec2(22.0, 14.0),
            );
            paint_live_bitrate_bars(p, r, series, info());
        }
        TelemetryGraph::Signal(level) => {
            let r = Rect::from_min_size(
                pos2(rect.right() - pad - 15.0, rect.top() + pad),
                vec2(15.0, 15.0),
            );
            paint_live_signal_icon(p, r, level, info());
        }
    }
    let info = format!("{label}: {value}");
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, info.clone()));
    response
}

/// Glassmorphic HUD telemetry card: mono label, tabular value and integrated graph.
pub(super) fn hud_telemetry_card(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    accent: Color32,
    graph: TelemetryGraph<'_>,
) -> Response {
    let w = ui.available_width().max(120.0);
    let (rect, response) = ui.allocate_exact_size(vec2(w, HUD_TELEMETRY_HEIGHT), Sense::hover());
    ui.painter().rect(
        rect,
        CORNER_RADIUS,
        surface(),
        Stroke::new(BORDER_WIDTH, border()),
        egui::StrokeKind::Inside,
    );
    let pad = 14.0;
    let graph_w = 46.0_f32.min(rect.width() * 0.32);
    let line = |text: &str, size: f32, color: Color32, width: f32| {
        let mut job = egui::text::LayoutJob::simple_singleline(
            text.to_string(),
            FontId::new(size, mono()),
            color,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        ui.painter().layout_job(job)
    };
    let room = rect.width() - pad * 2.0;
    let label_galley = line(
        &label.to_uppercase(),
        11.0,
        muted_fg(),
        room - graph_w - 6.0,
    );
    // The value shrinks before it is cut: "P2P DIRETO" must fit the narrow card.
    let chars = value.chars().count().max(1) as f32;
    let value_size = (room / (chars * 0.69)).clamp(12.0, 22.0).floor();
    let value_galley = line(value, value_size, accent, room);
    ui.painter().galley(
        pos2(rect.left() + pad, rect.top() + 14.0),
        label_galley,
        muted_fg(),
    );
    let value_y = rect.bottom() - 13.0 - value_galley.size().y;
    ui.painter()
        .galley(pos2(rect.left() + pad, value_y), value_galley, accent);
    let graph_rect = Rect::from_min_size(
        pos2(rect.right() - pad - graph_w, rect.top() + 12.0),
        vec2(graph_w, 16.0),
    );
    match graph {
        TelemetryGraph::Sparkline(series) => sparkline(ui, graph_rect, series, accent),
        TelemetryGraph::Bars(series) => {
            paint_telemetry_bars(ui.painter(), graph_rect, series, accent)
        }
        TelemetryGraph::Signal(level) => paint_signal_bars(
            ui.painter(),
            Rect::from_min_max(
                pos2(graph_rect.right() - 16.0, graph_rect.top()),
                graph_rect.max,
            ),
            level,
        ),
    }
    let info = format!("{label}: {value}");
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, info.clone()));
    response
}

/// Textual status states used across the Neon Arena screens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BadgeState {
    Online,
    Live,
    Waiting,
    Connecting,
    Offline,
    Error,
}

impl BadgeState {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Online => "ONLINE",
            Self::Live => "AO VIVO",
            Self::Waiting => "AGUARDANDO",
            Self::Connecting => "CONECTANDO",
            Self::Offline => "SEM CONEXÃO",
            Self::Error => "ERRO",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Self::Online => accent(),
            Self::Live | Self::Error => magenta(),
            Self::Waiting => info(),
            Self::Connecting => info(),
            Self::Offline => dim(),
        }
    }

    fn glows(self) -> bool {
        matches!(self, Self::Online | Self::Connecting)
    }

    /// Filled tag (dark text) instead of an outlined one.
    fn solid(self) -> bool {
        matches!(self, Self::Live | Self::Error)
    }
}

/// Status badge: outlined, or a filled chamfered tag for AO VIVO and errors.
pub(super) fn status_badge(ui: &mut egui::Ui, state: BadgeState) -> Response {
    status_badge_with_text(ui, state, state.label())
}

pub(super) fn status_badge_with_text(ui: &mut egui::Ui, state: BadgeState, text: &str) -> Response {
    let solid = state.solid();
    let color = state.color();
    let ink_or_color = if solid { ink() } else { color };
    let g =
        ui.painter()
            .layout_no_wrap(text.to_uppercase(), FontId::new(12.0, mono()), ink_or_color);
    let pad_x = 14.0;
    let size = vec2(g.size().x + pad_x * 2.0 + 16.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    if solid {
        p.add(Shape::Vec(chamfer_shapes(
            rect,
            CHAMFER_SM,
            color,
            Stroke::NONE,
            None,
            false,
        )));
    } else {
        if state.glows() {
            p.add(glow_shape(rect, color, BADGE_GLOW_BLUR, BADGE_GLOW_ALPHA));
        }
        p.rect_filled(rect, CORNER_RADIUS, surface_2());
        p.rect_stroke(
            rect,
            CORNER_RADIUS,
            Stroke::new(BORDER_WIDTH, with_alpha(color, 150)),
            egui::StrokeKind::Inside,
        );
    }
    let dot_c = pos2(rect.left() + pad_x + 4.0, rect.center().y);
    let dot_r = if state == BadgeState::Live {
        let t = ui.input(|i| i.time) as f32;
        ui.ctx().request_repaint_after(Duration::from_millis(80));
        3.2 + 0.8 * (t * 2.6).sin()
    } else {
        4.0
    };
    if state == BadgeState::Error {
        p.text(
            dot_c,
            Align2::CENTER_CENTER,
            "\u{E711}",
            FontId::new(14.0, icons()),
            ink_or_color,
        );
    } else {
        p.circle_filled(dot_c, dot_r, ink_or_color);
    }
    let text_pos = pos2(dot_c.x + 12.0, rect.center().y - g.size().y * 0.5);
    p.galley(text_pos, g, ink_or_color);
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
                glyph,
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
    chamfer_button(ui, text, ChamferButtonTone::Primary, 48.0)
}

pub(super) fn ghost(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    chamfer_button(ui, text, ChamferButtonTone::Secondary, h)
}

/// Hot-magenta destructive action: stop, leave. `h` 44 for the main action, smaller in bars.
pub(super) fn danger(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    chamfer_button(ui, text, ChamferButtonTone::Danger, h)
}

/// A toggle that reads as pressed when on (lime outline and text).
pub(super) fn toggle(ui: &mut egui::Ui, on: bool, text: &str, h: f32) -> egui::Response {
    let r = hud_button(ui, "", text, h, h, HudTone::switch(on));
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, text));
    r
}

/// Segmented control: one bordered strip, equal segments, the selected one a lime chamfer.
pub(super) fn segmented(ui: &mut egui::Ui, labels: &[&str], sel: &mut usize) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        CORNER_RADIUS,
        bg(),
        Stroke::new(BORDER_WIDTH, border()),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink(3.0);
    let w = inner.width() / labels.len() as f32;
    // One size for all labels: the longest must fit its segment.
    let longest = labels.iter().map(|l| l.chars().count()).max().unwrap_or(1) as f32;
    let size = ((w - 10.0) / (longest * 0.69)).clamp(8.5, 12.0);
    for (i, l) in labels.iter().enumerate() {
        let r = Rect::from_min_size(inner.min + vec2(i as f32 * w, 0.0), vec2(w, inner.height()));
        let resp = ui
            .interact(r, ui.scope_id().with(("seg", labels[0], i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let on = *sel == i;
        let p = ui.painter();
        if on || resp.hovered() || resp.has_focus() {
            p.add(Shape::convex_polygon(
                chamfer_polygon(r, CHAMFER_SM),
                if on { accent() } else { surface_2() },
                if resp.has_focus() {
                    Stroke::new(1.5, accent_hi())
                } else {
                    Stroke::NONE
                },
            ));
        }
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            *l,
            FontId::new(size, mono()),
            if on {
                ink()
            } else if resp.hovered() {
                text()
            } else {
                muted_fg()
            },
        );
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, *l));
        if resp.clicked() {
            *sel = i;
        }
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
        glyph,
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

/// Tela 03 signal rule: 4 bars up to 60 ms, 3 up to 120 ms, 2 up to 250 ms, 1 above;
/// loss > 1% caps at two bars and loss > 5% caps at one. 0 = disconnected.
pub(super) fn signal_level_vivo(connected: bool, rtt: Option<u32>, loss: Option<f32>) -> u8 {
    if !connected {
        return 0;
    }
    let rtt = rtt.unwrap_or(0);
    let loss = loss.unwrap_or(0.0);
    let mut level = if rtt <= 60 {
        4
    } else if rtt <= 120 {
        3
    } else if rtt <= 250 {
        2
    } else {
        1
    };
    if loss > 5.0 {
        level = level.min(1);
    } else if loss > 1.0 {
        level = level.min(2);
    }
    level
}

/// Active bar color of the live viewer signal: quality color, or amber for 1–2 bars.
pub(super) fn signal_color_vivo(level: u8, quality: Color32) -> Color32 {
    if level == 0 {
        border()
    } else if level <= 2 {
        warn()
    } else {
        quality
    }
}

/// 22x14 live viewer signal: four 4 px bars (heights 6, 8, 12, 14) 2 px apart.
pub(super) fn paint_signal_bars_vivo(
    painter: &egui::Painter,
    rect: Rect,
    level: u8,
    quality: Color32,
) {
    let active = signal_color_vivo(level, quality);
    for (i, h) in LIVE_SIGNAL_BAR_HEIGHTS.into_iter().enumerate() {
        let h = h * (rect.height() / 14.0);
        let x = rect.left() + i as f32 * 6.0;
        let bar = Rect::from_min_max(pos2(x, rect.bottom() - h), pos2(x + 4.0, rect.bottom()));
        let fill = if i < level as usize { active } else { border() };
        painter.rect_filled(bar, 1.5, fill);
    }
}

#[allow(dead_code)]
pub(super) fn signal_bars_vivo(ui: &mut egui::Ui, level: u8, quality: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(22.0, 14.0), Sense::hover());
    paint_signal_bars_vivo(ui.painter(), rect, level, quality);
    let info = format!("Sinal: {level} de 4 barras");
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, info.clone()));
    resp
}

/// 40x40 chamfered avatar in the viewer's quality color (15% fill, 40% border).
pub(super) fn paint_live_avatar(painter: &egui::Painter, rect: Rect, name: &str, color: Color32) {
    let fill = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 38);
    let line = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 102);
    chamfer_panel(
        painter,
        rect,
        7.0,
        fill,
        Stroke::new(1.0, line),
        false,
        None,
    );
    let initials: String = name
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        initials,
        FontId::new(14.0, display()),
        color,
    );
}

/// Exact live header controls: AO VIVO 107x26 with 7 px chamfer, clock 106x38 and gear 40x40.
pub(super) fn live_ao_vivo_badge(ui: &mut egui::Ui) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(107.0, 26.0), Sense::hover());
    let p = ui.painter();
    p.add(Shape::Vec(chamfer_shapes(
        rect,
        7.0,
        live(),
        Stroke::NONE,
        Some(live()),
        false,
    )));
    let g = p.layout_no_wrap("AO VIVO".into(), FontId::new(12.0, mono()), ink());
    let dot = 8.0;
    let gap = 8.0;
    let content = dot + gap + g.size().x;
    let x = rect.center().x - content * 0.5;
    p.circle_filled(pos2(x + dot * 0.5, rect.center().y), dot * 0.5, ink());
    p.galley(
        pos2(x + dot + gap, rect.center().y - g.size().y * 0.5),
        g,
        ink(),
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, "AO VIVO"));
    resp
}

pub(super) fn live_clock(ui: &mut egui::Ui, label: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(106.0, 38.0), Sense::hover());
    ui.painter().rect(
        rect,
        CORNER_RADIUS,
        surface_2(),
        Stroke::new(BORDER_WIDTH, border()),
        egui::StrokeKind::Inside,
    );
    let g = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::new(14.0, mono()), text());
    ui.painter()
        .galley(rect.center() - g.size() * 0.5, g, text());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, label));
    resp
}

pub(super) fn live_gear_button(ui: &mut egui::Ui, label: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
    let hot = resp.hovered() || resp.has_focus();
    let p = ui.painter();
    p.rect(
        rect,
        CORNER_RADIUS,
        if hot { surface_hover() } else { surface_2() },
        Stroke::new(BORDER_WIDTH, if hot { accent() } else { border() }),
        egui::StrokeKind::Inside,
    );
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        I_SETTINGS,
        FontId::new(18.0, icons()),
        if hot { text() } else { muted_fg() },
    );
    if resp.has_focus() {
        p.rect_stroke(
            rect.expand(2.0),
            6.0,
            Stroke::new(2.0, accent_hi()),
            egui::StrokeKind::Inside,
        );
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    resp.on_hover_text(label)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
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

/// Size between `lo` (780x560, the minimum window) and `hi` (the 1440x1024 design canvas).
pub(super) fn fluid(ctx: &egui::Context, lo: f32, hi: f32) -> f32 {
    let s = ctx.content_rect().size();
    let t = ((s.x - 780.0) / (1200.0 - 780.0)).min((s.y - 600.0) / (920.0 - 600.0));
    (lo + (hi - lo) * t.clamp(0.0, 1.0)).round()
}

/// Horizontal margin of headers, footers and full-width content.
pub(super) fn page_margin(ctx: &egui::Context) -> f32 {
    fluid(ctx, 20.0, 40.0)
}

pub(super) fn header_height(ctx: &egui::Context) -> f32 {
    fluid(ctx, 56.0, 80.0)
}

pub(super) fn footer_height(ctx: &egui::Context) -> f32 {
    fluid(ctx, 40.0, 48.0)
}

/// Footer that holds a button (SAIR, CANCELAR).
pub(super) fn action_footer_height(ctx: &egui::Context) -> f32 {
    fluid(ctx, 48.0, 66.0)
}

/// Small bordered chip with mono text ("PASSO 2/2", the live timer).
#[allow(dead_code)]
pub(super) fn mono_chip(ui: &mut egui::Ui, text: &str, size: f32, height: f32, color: Color32) {
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::new(size, mono()), color);
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 22.0, height), Sense::hover());
    ui.painter().rect(
        rect,
        CORNER_RADIUS,
        surface_2(),
        Stroke::new(BORDER_WIDTH, border()),
        egui::StrokeKind::Inside,
    );
    ui.painter()
        .galley(rect.center() - g.size() * 0.5, g, color);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
}

/// Header shared by every screen: accent bar + INSTSCREEN (click = home), optional room chip and
/// the controls `right` adds from the right edge. Returns the brand's response.
pub(super) fn page_header(
    ui: &mut egui::Ui,
    rect: Rect,
    room: Option<&str>,
    right: impl FnOnce(&mut egui::Ui),
) -> Response {
    let margin = page_margin(ui.ctx());
    page_header_at(ui, rect, margin, room, right)
}

/// VOLTAR button at the left edge of a header.
pub(super) fn back_button(ui: &mut egui::Ui, header: Rect) -> Response {
    let left = header.left() + page_margin(ui.ctx());
    let slot = Rect::from_min_max(pos2(left, header.top()), header.max);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(slot)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let tone = HudTone {
        text: muted_fg(),
        ..HudTone::neutral(muted_fg())
    };
    hud_button(&mut child, "\u{E72B}", "VOLTAR", 30.0, 0.0, tone)
}

/// [`page_header`] with the brand `margin` px from the left edge.
pub(super) fn page_header_at(
    ui: &mut egui::Ui,
    rect: Rect,
    margin: f32,
    room: Option<&str>,
    right: impl FnOnce(&mut egui::Ui),
) -> Response {
    let p = ui.painter();
    p.rect_filled(rect, 0.0, with_alpha(bg(), 217));
    p.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, border()),
    );
    let cy = rect.center().y;
    let bar = Rect::from_center_size(pos2(rect.left() + margin + 3.0, cy), vec2(6.0, 24.0));
    p.rect_filled(bar, 0.0, accent());
    let brand = title_galley(p, "INSTSCREEN", 18.0, 0.04, text());
    let brand_rect = Rect::from_min_size(
        pos2(bar.right() + 12.0, cy - brand.size().y * 0.5),
        brand.size(),
    );
    p.galley(brand_rect.min, brand, text());
    let mut left_end = brand_rect.right();
    if let Some(room) = room {
        let mut job = egui::text::LayoutJob::default();
        let format = |color| egui::TextFormat::simple(FontId::new(12.0, mono()), color);
        job.append("SALA: ", 0.0, format(muted_fg()));
        job.append(room, 0.0, format(muted_fg()));
        job.wrap = egui::text::TextWrapping::truncate_at_width((rect.width() * 0.3).max(90.0));
        let g = p.layout_job(job);
        let chip = Rect::from_min_size(
            pos2(left_end + 16.0, cy - 18.0),
            vec2(g.size().x + 28.0, 36.0),
        );
        p.rect(
            chip,
            CORNER_RADIUS,
            surface_2(),
            Stroke::new(BORDER_WIDTH, border()),
            egui::StrokeKind::Inside,
        );
        p.galley(pos2(chip.left() + 14.0, cy - g.size().y * 0.5), g, text());
        left_end = chip.right();
    }
    let slot = Rect::from_min_max(
        pos2(left_end + 12.0, rect.top()),
        pos2(rect.right() - page_margin(ui.ctx()), rect.bottom()),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(slot)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 16.0;
    right(&mut child);
    let resp = ui
        .interact(
            bar.union(brand_rect).expand(6.0),
            ui.scope_id().with("marca"),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Ir para o início");
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "INSTSCREEN"));
    resp
}

/// Footer strip shared by the screens: optional status dot, a label and right-side controls.
pub(super) fn page_footer(
    ui: &mut egui::Ui,
    rect: Rect,
    dot: Option<Color32>,
    label: &str,
    right: impl FnOnce(&mut egui::Ui),
) {
    let margin = page_margin(ui.ctx());
    ui.painter()
        .rect_filled(rect, 0.0, with_alpha(surface(), 230));
    ui.painter()
        .hline(rect.x_range(), rect.top() + 0.5, Stroke::new(1.0, border()));
    let inner = Rect::from_min_max(
        pos2(rect.left() + margin, rect.top()),
        pos2(rect.right() - margin, rect.bottom()),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 12.0;
    right(&mut child);
    child.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        if let Some(color) = dot {
            let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 4.0, color);
        }
        ui.add(egui::Label::new(hud_label(label, 12.0, muted_fg())).truncate());
    });
}

/// Version label of the footers.
pub(super) fn version_label(ui: &mut egui::Ui) {
    ui.label(hud_label(
        concat!("V", env!("CARGO_PKG_VERSION")),
        12.0,
        muted_fg(),
    ));
}

/// HUD label text (JetBrains Mono SemiBold).
pub(super) fn hud_label(text: impl Into<String>, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text.into())
        .font(FontId::new(size, mono()))
        .color(color)
}

/// Display-face line with explicit tracking (in em), for painted titles.
pub(super) fn title_galley(
    p: &egui::Painter,
    text: &str,
    size: f32,
    tracking: f32,
    color: Color32,
) -> std::sync::Arc<egui::Galley> {
    let mut format = egui::TextFormat::simple(FontId::new(size, display()), color);
    format.extra_letter_spacing = tracking * size;
    let mut job = egui::text::LayoutJob::default();
    job.append(text, 0.0, format);
    job.wrap.max_width = f32::INFINITY;
    p.layout_job(job)
}

/// Square 40x40 icon button (gear, close): `label` is its accessible name and tooltip.
pub(super) fn icon_button(ui: &mut egui::Ui, glyph: &str, label: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
    let hot = resp.hovered() || resp.has_focus();
    ui.painter().rect(
        rect,
        CORNER_RADIUS,
        if hot { surface_hover() } else { surface_2() },
        Stroke::new(BORDER_WIDTH, if hot { accent() } else { border() }),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::new(20.0, icons()),
        if hot { text() } else { muted_fg() },
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    resp.on_hover_text(label)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Colors of a [`hud_button`].
#[derive(Clone, Copy)]
pub(super) struct HudTone {
    pub(super) fill: Color32,
    pub(super) line: Color32,
    pub(super) text: Color32,
    pub(super) icon: Color32,
}

impl HudTone {
    pub(super) fn neutral(icon: Color32) -> Self {
        Self {
            fill: surface_2(),
            line: border(),
            text: text(),
            icon,
        }
    }

    /// Toggle: lime outline when on, muted when off.
    pub(super) fn switch(on: bool) -> Self {
        let c = if on { accent() } else { muted_fg() };
        Self {
            fill: surface_2(),
            line: if on {
                with_alpha(accent(), 170)
            } else {
                border()
            },
            text: c,
            icon: c,
        }
    }

    /// Main action.
    pub(super) fn lime() -> Self {
        Self {
            fill: accent(),
            line: accent(),
            text: ink(),
            icon: ink(),
        }
    }

    pub(super) fn magenta_outline() -> Self {
        Self {
            fill: surface_2(),
            line: with_alpha(magenta(), 170),
            text: magenta(),
            icon: magenta(),
        }
    }

    pub(super) fn cyan() -> Self {
        Self {
            fill: info(),
            line: info(),
            text: ink(),
            icon: ink(),
        }
    }

    #[allow(dead_code)]
    pub(super) fn cyan_outline() -> Self {
        Self {
            fill: bg(),
            line: info(),
            text: info(),
            icon: info(),
        }
    }
}

/// Icon and label of a [`hud_button`] laid out, with the width they take between the paddings.
fn hud_button_galleys(
    ui: &egui::Ui,
    glyph: &str,
    label: &str,
    height: f32,
    tone: HudTone,
) -> (Option<Arc<egui::Galley>>, Arc<egui::Galley>, f32) {
    let p = ui.painter();
    let size = if height >= 48.0 { 14.0 } else { 12.0 };
    let label_g = p.layout_no_wrap(label.to_string(), FontId::new(size, mono()), tone.text);
    let icon_g = (!glyph.is_empty()).then(|| {
        p.layout_no_wrap(
            glyph.to_string(),
            FontId::new(size + 5.0, icons()),
            tone.icon,
        )
    });
    let gap = if label.is_empty() { 0.0 } else { 8.0 };
    let icon_w = icon_g.as_ref().map_or(0.0, |g| g.size().x + gap);
    let content = icon_w + label_g.size().x;
    (icon_g, label_g, content)
}

/// Total width of a [`hud_button`] that fits its content (square when it is only an icon).
pub(super) fn hud_button_width(ui: &egui::Ui, glyph: &str, label: &str, height: f32) -> f32 {
    if label.is_empty() {
        return height;
    }
    let tone = HudTone::neutral(text());
    let pad = match height {
        h if h >= 48.0 => 24.0,
        h if h >= 30.0 => 16.0,
        _ => 10.0,
    };
    hud_button_galleys(ui, glyph, label, height, tone).2 + pad * 2.0
}

/// Icon + mono label button; `width` 0 fits the content.
pub(super) fn hud_button(
    ui: &mut egui::Ui,
    glyph: &str,
    label: &str,
    height: f32,
    width: f32,
    tone: HudTone,
) -> Response {
    let enabled = ui.is_enabled();
    let (icon_g, label_g, content) = hud_button_galleys(ui, glyph, label, height, tone);
    let icon_w = content - label_g.size().x;
    let fit = hud_button_width(ui, glyph, label, height);
    let (rect, resp) = ui.allocate_exact_size(
        vec2(width.max(fit), height),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let hot = enabled && (resp.hovered() || resp.has_focus());
    let fill = if hot {
        tone.fill.lerp_to_gamma(Color32::WHITE, 0.12)
    } else {
        tone.fill
    };
    ui.painter().add(Shape::Vec(chamfer_shapes(
        rect,
        CHAMFER_SM,
        fill,
        Stroke::new(BORDER_WIDTH, if hot { tone.icon } else { tone.line }),
        None,
        resp.has_focus(),
    )));
    let mut x = rect.center().x - content * 0.5;
    let cy = rect.center().y;
    if let Some(g) = icon_g {
        ui.painter()
            .galley(pos2(x, cy - g.size().y * 0.5), g, tone.icon);
        x += icon_w;
    }
    ui.painter()
        .galley(pos2(x, cy - label_g.size().y * 0.5), label_g, tone.text);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Lays `add` out as one row centered in the available width (width taken from the last frame).
pub(super) fn centered_row<R>(
    ui: &mut egui::Ui,
    id: &str,
    height: f32,
    gap: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let id = ui.make_persistent_id(("centered-row", id));
    let known: Option<f32> = ui.data(|d| d.get_temp(id));
    let avail = ui.available_width();
    let (slot, _) = ui.allocate_exact_size(vec2(avail, height), Sense::hover());
    let side = ((avail - known.unwrap_or(avail)) * 0.5).max(0.0).floor();
    let area = Rect::from_min_max(pos2(slot.left() + side, slot.top()), slot.max);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(area)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = gap;
    let out = add(&mut child);
    let used = child.min_rect().width();
    if known.is_none_or(|k| (k - used).abs() > 0.5) {
        ui.data_mut(|d| d.insert_temp(id, used));
        ui.ctx().request_repaint();
    }
    out
}

/// Header, body and footer rectangles of a full-screen page.
pub(super) fn page_rects(ui: &egui::Ui, footer: f32) -> (Rect, Rect, Rect) {
    let area = ui.available_rect_before_wrap();
    let top = area.top() + header_height(ui.ctx());
    let bottom = area.bottom() - footer;
    (
        Rect::from_min_max(area.min, pos2(area.right(), top)),
        Rect::from_min_max(pos2(area.left(), top), pos2(area.right(), bottom)),
        Rect::from_min_max(pos2(area.left(), bottom), area.max),
    )
}

/// Adds `content` vertically centered in the free height (from the top when it does not fit),
/// inside a scroll area. The height comes from the previous frame, so nothing is laid out twice.
pub(super) fn centered_page(
    ui: &mut egui::Ui,
    body: Rect,
    id: &str,
    width: f32,
    content: impl FnOnce(&mut egui::Ui),
) {
    let id = ui.make_persistent_id(id);
    let ui = &mut ui.new_child(
        egui::UiBuilder::new()
            .max_rect(body)
            .layout(egui::Layout::top_down(egui::Align::Center)),
    );
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink(false)
        .show(ui, |ui| {
            let free = ui.available_size();
            let known: Option<f32> = ui.data(|d| d.get_temp(id));
            ui.add_space(((free.y - known.unwrap_or(free.y)) * 0.5).max(16.0).floor());
            let w = width.min(free.x - 32.0).max(120.0);
            let area = Rect::from_min_size(
                pos2(ui.max_rect().center().x - w * 0.5, ui.cursor().top()),
                vec2(w, ui.available_height()),
            );
            let used = ui
                .scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(area)
                        .layout(egui::Layout::top_down(egui::Align::Center)),
                    |ui| {
                        ui.set_width(w);
                        content(ui);
                    },
                )
                .response
                .rect
                .height();
            ui.add_space(16.0);
            if known.is_none_or(|k| (k - used).abs() > 0.5) {
                ui.data_mut(|d| d.insert_temp(id, used));
                ui.ctx().request_repaint();
            }
        });
}

pub(super) fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Debug/test-only component sample: exercises the Neon Arena tokens, embedded faces, chamfer
/// geometry, focus ring, status badges, HUD stats and the v2 controls/surfaces without touching
/// the app's routing.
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
    pub(super) switch: Response,
    pub(super) switch_disabled: Response,
    pub(super) slider: Response,
    pub(super) telemetry: Response,
    pub(super) signal_telemetry: Response,
    pub(super) bars_telemetry: Response,
    pub(super) panel: Rect,
}

#[cfg(any(test, debug_assertions))]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn component_sample(ui: &mut egui::Ui) -> ComponentSample {
    let mut switch_on = true;
    let mut slider_value = 0.65;
    component_sample_state(ui, &mut switch_on, &mut slider_value)
}

#[cfg(any(test, debug_assertions))]
fn component_sample_state(
    ui: &mut egui::Ui,
    switch_on: &mut bool,
    slider_value: &mut f32,
) -> ComponentSample {
    let mut primary = None;
    let mut ghost = None;
    let mut danger = None;
    let mut online = None;
    let mut live = None;
    let mut waiting = None;
    let mut stat = None;
    let mut switch = None;
    let mut switch_disabled = None;
    let mut slider = None;
    let mut telemetry = None;
    let mut signal_telemetry = None;
    let mut bars_telemetry = None;
    let mut panel = None;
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
            ui.horizontal(|ui| {
                switch = Some(tactile_switch(ui, switch_on, accent(), true));
                let mut locked = true;
                switch_disabled = Some(tactile_switch(ui, &mut locked, accent(), false));
                slider = Some(neon_slider(ui, slider_value, 0.0..=1.0, accent(), true));
            });
            chamfer_progress_bar(ui, 0.62, accent(), 8.0);
            let spark = [0.18_f32, 0.42, 0.35, 0.6, 0.72, 0.58, 0.84, 0.76];
            ui.horizontal(|ui| {
                telemetry = Some(hud_telemetry_card(
                    ui,
                    "Bitrate",
                    "2.4 MBPS",
                    accent(),
                    TelemetryGraph::Sparkline(&spark),
                ));
                signal_telemetry = Some(hud_telemetry_card(
                    ui,
                    "Sinal",
                    "ESTÁVEL",
                    info(),
                    TelemetryGraph::Signal(3),
                ));
            });
            let bars = [0.35_f32, 0.6, 0.45, 0.8, 0.7];
            bars_telemetry = Some(hud_telemetry_card(
                ui,
                "Rede",
                "42 MS",
                info(),
                TelemetryGraph::Bars(&bars),
            ));
            let (prect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 92.0), Sense::hover());
            paint_tactical_grid(ui.painter(), prect);
            paint_ambient_pool(ui.painter(), prect, vec2(0.15, 0.0), accent(), 1.0);
            paint_ambient_pool(ui.painter(), prect, vec2(0.85, 1.0), magenta(), 0.9);
            chamfer_panel(
                ui.painter(),
                prect,
                CHAMFER_LG,
                glass_drawer_fill(),
                Stroke::new(BORDER_WIDTH, border()),
                true,
                Some(PanelBrackets {
                    arm_len: 14.0,
                    thickness: 1.5,
                    color: info(),
                }),
            );
            ui.painter().text(
                prect.left_top() + vec2(18.0, 16.0),
                Align2::LEFT_TOP,
                "HUD · TELEMETRIA",
                FontId::new(11.0, display()),
                info(),
            );
            panel = Some(prect);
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
        switch: switch.unwrap(),
        switch_disabled: switch_disabled.unwrap(),
        slider: slider.unwrap(),
        telemetry: telemetry.unwrap(),
        signal_telemetry: signal_telemetry.unwrap(),
        bars_telemetry: bars_telemetry.unwrap(),
        panel: panel.unwrap(),
    }
}

/// Debug-only native sample window: `INSTSCREEN_DEBUG_NEON_SAMPLE=1` opens it before the normal
/// app initializes any profile, broker, media, tray or user data. Excluded from release builds.
#[cfg(debug_assertions)]
struct NeonSampleApp {
    focus_requested: bool,
    switch_on: bool,
    slider_value: f32,
}

#[cfg(debug_assertions)]
impl Default for NeonSampleApp {
    fn default() -> Self {
        Self {
            focus_requested: false,
            switch_on: true,
            slider_value: 0.65,
        }
    }
}

#[cfg(debug_assertions)]
impl eframe::App for NeonSampleApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {}

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(bg()).inner_margin(Margin::same(24)))
            .show(ui, |ui| {
                let sample =
                    component_sample_state(ui, &mut self.switch_on, &mut self.slider_value);
                debug_assert!(sample.frame.contains_rect(sample.primary.rect));
                debug_assert!(sample.frame.contains_rect(sample.ghost.rect));
                debug_assert!(sample.frame.contains_rect(sample.danger.rect));
                debug_assert!(sample.frame.contains_rect(sample.stat.rect));
                debug_assert!(sample.frame.contains_rect(sample.switch.rect));
                debug_assert!(sample.frame.contains_rect(sample.switch_disabled.rect));
                debug_assert!(sample.frame.contains_rect(sample.slider.rect));
                debug_assert!(sample.frame.contains_rect(sample.telemetry.rect));
                debug_assert!(sample.frame.contains_rect(sample.signal_telemetry.rect));
                debug_assert!(sample.frame.contains_rect(sample.bars_telemetry.rect));
                debug_assert!(sample.frame.contains_rect(sample.panel));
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
        assert_eq!(BadgeState::Offline.label(), "SEM CONEXÃO");
        assert_eq!(BadgeState::Error.label(), "ERRO");
        assert!(BadgeState::Online.glows());
        assert!(!BadgeState::Live.glows());
        assert!(!BadgeState::Waiting.glows());
        assert!(BadgeState::Connecting.glows());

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

    #[test]
    fn glow_is_one_blurred_shape_and_only_primary_online_and_connecting_glow() {
        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(120.0, 40.0));
        for (name, blur, alpha) in [
            ("primary", GLOW_BLUR, GLOW_ALPHA),
            ("badge", BADGE_GLOW_BLUR, BADGE_GLOW_ALPHA),
        ] {
            let opacity = f32::from(alpha) / 255.0;
            assert!(
                (0.20..=0.50).contains(&opacity),
                "{name} glow {opacity:.2} outside the design band"
            );
            let Shape::Rect(glow) = glow_shape(rect, accent(), blur, alpha) else {
                panic!("{name} glow must be a blurred rectangle");
            };
            assert!(glow.blur_width > 0.0, "{name} glow has a soft edge");
            assert_eq!(glow.fill.a(), alpha);
        }
        let shapes = chamfer_shapes(
            rect,
            CHAMFER_MD,
            accent(),
            Stroke::NONE,
            Some(accent()),
            false,
        );
        let blurred = shapes
            .iter()
            .filter(|s| matches!(s, Shape::Rect(r) if r.blur_width > 0.0))
            .count();
        assert_eq!(blurred, 1, "one soft shape instead of stacked outlines");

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
            BadgeState::Live,
            BadgeState::Waiting,
            BadgeState::Offline,
            BadgeState::Error,
        ] {
            assert!(!state.glows(), "{state:?} must not glow");
        }
        assert!(BadgeState::Online.glows());
        assert!(BadgeState::Connecting.glows());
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
        assert_eq!(first.live.rect.height(), 28.0);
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

    fn leaf_shapes<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::Shape>) {
        match shape {
            egui::Shape::Vec(v) => {
                for s in v {
                    leaf_shapes(s, out);
                }
            }
            other => out.push(other),
        }
    }

    fn rendered_shapes(output: &egui::FullOutput) -> Vec<&egui::Shape> {
        let mut out = Vec::new();
        for clipped in &output.shapes {
            leaf_shapes(&clipped.shape, &mut out);
        }
        out
    }

    fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
            egui::Shape::Vec(v) => {
                for s in v {
                    collect_texts(s, out);
                }
            }
            _ => {}
        }
    }

    fn rendered_texts(output: &egui::FullOutput) -> Vec<String> {
        let mut out = Vec::new();
        for shape in rendered_shapes(output) {
            collect_texts(shape, &mut out);
        }
        out
    }

    fn run_ui_with(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        mut draw: impl FnMut(&mut egui::Ui),
    ) -> egui::FullOutput {
        let mut input = sample_input();
        input.events = events;
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| draw(ui));
        });
        output.textures_delta.clear();
        output
    }

    fn pointer_button(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    #[test]
    fn tokens_v2_and_chamfer_scale_match_stitch() {
        assert_eq!(CHAMFER_SM, 8.0);
        assert_eq!(CHAMFER_MD, 12.0);
        assert_eq!(CHAMFER_LG, 16.0);
        assert_eq!(CHAMFER_CUT, CHAMFER_MD);
        assert_eq!(GRID_STEP, 32.0);

        assert_eq!(bg(), Color32::from_rgb(0x0A, 0x0A, 0x10));
        assert_eq!(surface(), Color32::from_rgb(0x12, 0x12, 0x1C));
        assert_eq!(surface_2(), Color32::from_rgb(0x1A, 0x1A, 0x28));
        assert_eq!(surface_hover(), Color32::from_rgb(0x22, 0x22, 0x34));
        assert_eq!(surface_hover(), s3());
        assert_eq!(border(), Color32::from_rgb(0x2A, 0x2A, 0x3D));
        assert_eq!(accent(), Color32::from_rgb(0xC6, 0xFF, 0x1A));
        assert_eq!(magenta(), Color32::from_rgb(0xFF, 0x2E, 0x88));
        assert_eq!(info(), Color32::from_rgb(0x22, 0xE1, 0xFF));
        assert_eq!(text(), Color32::from_rgb(0xF2, 0xF2, 0xF7));
        assert_eq!(muted_fg(), Color32::from_rgb(0x8A, 0x8A, 0xA3));
        assert_eq!(dim(), Color32::from_rgb(0x5E, 0x5E, 0x74));
        assert_eq!(subtle(), Color32::from_rgb(0x5E, 0x5E, 0x74));

        let glass_hud = glass_hud_fill();
        let hud_alpha = f32::from(glass_hud.a()) / 255.0;
        assert!(
            (0.80..=0.82).contains(&hud_alpha),
            "glass HUD alpha {hud_alpha:.3} outside 0.80..=0.82"
        );
        assert_eq!(
            glass_hud,
            Color32::from_rgba_unmultiplied(0x0A, 0x0A, 0x10, glass_hud.a())
        );
        let glass_drawer = glass_drawer_fill();
        assert_eq!(
            glass_drawer,
            Color32::from_rgba_unmultiplied(0x0E, 0x0E, 0x16, glass_drawer.a())
        );
        assert!((f32::from(glass_drawer.a()) / 255.0 - 0.92).abs() < 0.01);
        assert!(glass_drawer.a() > glass_hud.a());

        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(160.0, 80.0));
        for cut in [CHAMFER_SM, CHAMFER_MD, CHAMFER_LG] {
            let pts = chamfer_polygon(rect, cut);
            assert_eq!(pts.len(), 6);
            assert_eq!(pts[0], pos2(rect.left() + cut, rect.top()));
            assert_eq!(pts[5], pos2(rect.left(), rect.top() + cut));
            assert_eq!(pts[2], pos2(rect.right(), rect.bottom() - cut));
            assert_eq!(pts[3], pos2(rect.right() - cut, rect.bottom()));
            let dx = pts[0].x - pts[5].x;
            let dy = pts[5].y - pts[0].y;
            assert_eq!(dx, cut);
            assert_eq!(dy, cut);
            assert_eq!(dx.abs(), dy.abs());
        }
    }

    #[test]
    fn tactical_grid_draws_32px_lines_in_one_batch() {
        let ctx = egui::Context::default();
        style(&ctx);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(96.0, 64.0));
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            paint_tactical_grid(ui.painter(), rect);
        });
        let mut lines = Vec::new();
        for shape in rendered_shapes(&output) {
            if let egui::Shape::LineSegment { points, stroke } = shape {
                lines.push((*points, *stroke));
            }
        }
        assert_eq!(lines.len(), 7, "4 vertical + 3 horizontal grid lines");
        let expected = Color32::from_rgba_unmultiplied(42, 42, 61, 61);
        let mut vertical = Vec::new();
        let mut horizontal = Vec::new();
        for (points, stroke) in lines {
            assert_eq!(stroke.width, 1.0);
            assert_eq!(stroke.color, expected);
            assert!((f32::from(stroke.color.a()) / 255.0 - 0.24).abs() < 0.01);
            if (points[0].x - points[1].x).abs() < 0.01 {
                vertical.push(points[0].x);
                assert_eq!(points[0].y, rect.top());
                assert_eq!(points[1].y, rect.bottom());
            } else {
                horizontal.push(points[0].y);
                assert_eq!(points[0].x, rect.left());
                assert_eq!(points[1].x, rect.right());
            }
        }
        vertical.sort_by(f32::total_cmp);
        horizontal.sort_by(f32::total_cmp);
        assert_eq!(vertical, vec![0.0, 32.0, 64.0, 96.0]);
        assert_eq!(horizontal, vec![0.0, 32.0, 64.0]);
    }

    #[test]
    fn ambient_pool_is_one_mesh_that_hits_stitch_gradient_stops() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(200.0, 100.0));
        let ctx = egui::Context::default();
        style(&ctx);
        let draw = |intensity: f32| {
            let output = run_ui_with(&ctx, Vec::new(), |ui| {
                paint_ambient_pool(ui.painter(), rect, vec2(0.5, 0.5), accent(), intensity);
            });
            let mut meshes = Vec::new();
            for clipped in &output.shapes {
                let mut leaves = Vec::new();
                leaf_shapes(&clipped.shape, &mut leaves);
                for leaf in leaves {
                    if let egui::Shape::Mesh(mesh) = leaf {
                        assert!(
                            rect.expand(0.01).contains_rect(clipped.clip_rect),
                            "pool clip {:?} must stay inside {rect:?}",
                            clipped.clip_rect
                        );
                        meshes.push(mesh.clone());
                    }
                }
            }
            meshes
        };
        let meshes = draw(1.0);
        assert_eq!(meshes.len(), 1, "a single mesh: no stacked overdraw");
        let mesh = &meshes[0];
        assert!(mesh.is_valid());
        let center = pos2(100.0, 50.0);
        let extent = 200.0_f32;
        for v in &mesh.vertices {
            let frac = v.pos.distance(center) / extent;
            let alpha = f32::from(v.color.a()) / 255.0;
            let expected = if frac < 0.01 {
                0.10
            } else if frac < 0.5 {
                0.03
            } else {
                0.0
            };
            assert!(
                (alpha - expected).abs() < 0.006,
                "alpha {alpha:.3} at {frac:.2}, expected {expected}"
            );
            assert!(frac <= 0.661);
        }
        assert!(draw(0.0).is_empty(), "zero intensity draws nothing");
    }

    #[test]
    fn hud_brackets_and_card_specular_draw_exact_geometry() {
        let ctx = egui::Context::default();
        style(&ctx);
        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(100.0, 60.0));
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            paint_hud_brackets(ui.painter(), rect, 12.0, 2.0, info());
        });
        let mut lines = Vec::new();
        for shape in rendered_shapes(&output) {
            if let egui::Shape::LineSegment { points, stroke } = shape {
                lines.push((*points, *stroke));
            }
        }
        assert_eq!(lines.len(), 4, "two L brackets = four arms");
        // The other two corners are chamfered.
        let corners = [rect.right_top(), rect.left_bottom()];
        for (points, stroke) in lines {
            assert_eq!(stroke.width, 2.0);
            assert_eq!(stroke.color, info());
            let len = points[0].distance(points[1]);
            assert!((len - 12.0).abs() < 0.01, "bracket arm length {len}");
            assert!(
                corners.iter().any(|c| *c == points[0] || *c == points[1]),
                "every bracket arm starts at a rect corner"
            );
        }

        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            paint_card_specular(ui.painter(), rect);
        });
        let mut specular = Vec::new();
        for shape in rendered_shapes(&output) {
            if let egui::Shape::LineSegment { points, stroke } = shape {
                specular.push((*points, *stroke));
            }
        }
        assert_eq!(specular.len(), 1);
        let (points, stroke) = specular[0];
        assert_eq!(stroke.width, 1.0);
        assert_eq!(
            stroke.color,
            Color32::from_rgba_unmultiplied(255, 255, 255, 15)
        );
        assert!((f32::from(stroke.color.a()) / 255.0 - 0.06).abs() < 0.005);
        assert_eq!(points[0].x, rect.left());
        assert_eq!(points[1].x, rect.right());
        assert!((points[0].y - rect.top()).abs() <= 1.0);
        assert!((points[1].y - rect.top()).abs() <= 1.0);
    }

    #[test]
    fn chamfer_panel_applies_cut_specular_and_optional_brackets() {
        let ctx = egui::Context::default();
        style(&ctx);
        let rect = Rect::from_min_size(pos2(20.0, 30.0), vec2(180.0, 90.0));
        let brackets = PanelBrackets {
            arm_len: 10.0,
            thickness: 1.5,
            color: info(),
        };
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            chamfer_panel(
                ui.painter(),
                rect,
                CHAMFER_LG,
                glass_drawer_fill(),
                Stroke::new(BORDER_WIDTH, border()),
                true,
                Some(brackets),
            );
        });
        let mut fill_points = None;
        let mut lines = Vec::new();
        for shape in rendered_shapes(&output) {
            match shape {
                egui::Shape::Path(path) if path.fill == glass_drawer_fill() => {
                    fill_points = Some(path.points.clone());
                }
                egui::Shape::LineSegment { points, stroke } => {
                    lines.push((*points, *stroke));
                }
                _ => {}
            }
        }
        let pts = fill_points.expect("glass chamfer polygon painted");
        assert_eq!(pts.len(), 6);
        assert_eq!(pts[0], pos2(rect.left() + CHAMFER_LG, rect.top()));
        assert_eq!(pts[5], pos2(rect.left(), rect.top() + CHAMFER_LG));
        assert_eq!(pts[3], pos2(rect.right() - CHAMFER_LG, rect.bottom()));
        assert_eq!(lines.len(), 5, "1 specular + 4 bracket arms");
        let bracket_lines = lines
            .iter()
            .filter(|(_, stroke)| stroke.width == 1.5 && stroke.color == info())
            .count();
        assert_eq!(bracket_lines, 4);
        let specular: Vec<_> = lines
            .iter()
            .filter(|(_, stroke)| {
                stroke.width == 1.0
                    && stroke.color == Color32::from_rgba_unmultiplied(255, 255, 255, 15)
            })
            .collect();
        assert_eq!(specular.len(), 1);
        let (specular_points, _) = specular[0];
        assert_eq!(
            specular_points[0].x,
            rect.left() + CHAMFER_LG,
            "specular starts after the top-left chamfer cut"
        );
        assert_eq!(specular_points[1].x, rect.right());
        assert!((specular_points[0].y - rect.top()).abs() <= 1.0);

        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            chamfer_panel(
                ui.painter(),
                rect,
                CHAMFER_SM,
                surface(),
                Stroke::NONE,
                false,
                None,
            );
        });
        let mut plain_lines = 0;
        for shape in rendered_shapes(&output) {
            if matches!(shape, egui::Shape::LineSegment { .. }) {
                plain_lines += 1;
            }
        }
        assert_eq!(plain_lines, 0);
    }

    fn render_switch(
        ctx: &egui::Context,
        on: &mut bool,
        enabled: bool,
        events: Vec<egui::Event>,
    ) -> Response {
        let mut response = None;
        let mut input = sample_input();
        input.events = events;
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                response = Some(tactile_switch(ui, on, accent(), enabled));
            });
        });
        output.textures_delta.clear();
        response.unwrap()
    }

    #[test]
    fn tactile_switch_toggles_and_covers_hover_focus_active_disabled() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(52.0, 28.0));
        let off = switch_paint(rect, false, accent(), true, false, false, false);
        let on = switch_paint(rect, true, accent(), true, false, false, false);
        assert!(off.knob_rect.center().x < rect.center().x);
        assert!(on.knob_rect.center().x > rect.center().x);
        assert_ne!(on.track_fill, off.track_fill);
        assert_ne!(on.knob_fill, off.knob_fill);

        let hovered = switch_paint(rect, false, accent(), true, true, false, false);
        assert_ne!(hovered.track_fill, off.track_fill);
        assert_ne!(hovered.knob_fill, off.knob_fill);
        let active = switch_paint(rect, true, accent(), true, false, true, false);
        assert_ne!(active.knob_rect, on.knob_rect);
        assert_ne!(active.track_fill, on.track_fill);
        let focused = switch_paint(rect, true, accent(), true, false, false, true);
        assert!(focused.focus);
        assert_eq!(focused.track_stroke.color, accent_hi());
        let disabled = switch_paint(rect, true, accent(), false, true, true, true);
        assert!(!disabled.focus);
        assert_eq!(disabled.glow, None);
        assert_eq!(
            disabled,
            switch_paint(rect, true, accent(), false, false, false, false)
        );
        assert_ne!(disabled.track_fill, on.track_fill);

        let ctx = egui::Context::default();
        style(&ctx);
        let mut on_toggle = true;
        let first = render_switch(&ctx, &mut on_toggle, true, Vec::new());
        assert!(!first.changed(), "idle switch reports no change");
        let center = first.rect.center();
        let press = render_switch(
            &ctx,
            &mut on_toggle,
            true,
            vec![
                egui::Event::PointerMoved(center),
                pointer_button(center, true),
            ],
        );
        let release = render_switch(
            &ctx,
            &mut on_toggle,
            true,
            vec![pointer_button(center, false)],
        );
        assert!(
            press.changed() || release.changed(),
            "clicking a switch calls response.mark_changed()"
        );
        assert!(!on_toggle, "clicking an on switch turns it off");

        let mut keyed = false;
        let first = render_switch(&ctx, &mut keyed, true, Vec::new());
        ctx.memory_mut(|m| m.request_focus(first.id));
        let key_response = render_switch(
            &ctx,
            &mut keyed,
            true,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(keyed, "Enter on a focused switch toggles it");
        assert!(
            key_response.changed(),
            "keyboard toggle calls response.mark_changed()"
        );

        let mut locked = true;
        let first = render_switch(&ctx, &mut locked, false, Vec::new());
        assert!(!first.changed());
        let center = first.rect.center();
        let press = render_switch(
            &ctx,
            &mut locked,
            false,
            vec![
                egui::Event::PointerMoved(center),
                pointer_button(center, true),
            ],
        );
        let release = render_switch(
            &ctx,
            &mut locked,
            false,
            vec![pointer_button(center, false)],
        );
        assert!(locked, "disabled switch ignores clicks");
        assert!(!press.changed() && !release.changed());
    }

    fn render_slider(
        ctx: &egui::Context,
        value: &mut f32,
        range: RangeInclusive<f32>,
        enabled: bool,
        events: Vec<egui::Event>,
    ) -> Response {
        let mut response = None;
        let mut input = sample_input();
        input.events = events;
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(240.0);
                response = Some(neon_slider(ui, value, range.clone(), accent(), enabled));
            });
        });
        output.textures_delta.clear();
        response.unwrap()
    }

    #[test]
    fn neon_slider_interaction_and_visual_states() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(240.0, 28.0));
        let range = 0.0..=100.0;
        let idle = slider_paint(
            rect,
            25.0,
            range.clone(),
            accent(),
            true,
            false,
            false,
            false,
        );
        assert!((idle.fill_frac - 0.25).abs() < 1e-4);
        let fill = idle.fill_rect.expect("quarter fill rect");
        assert!((fill.width() - idle.track_rect.width() * 0.25).abs() < 0.1);
        assert!(fill.left() >= idle.track_rect.left() - 0.01);
        let min = slider_paint(
            rect,
            0.0,
            range.clone(),
            accent(),
            true,
            false,
            false,
            false,
        );
        assert_eq!(min.fill_rect, None);
        let max = slider_paint(
            rect,
            150.0,
            range.clone(),
            accent(),
            true,
            false,
            false,
            false,
        );
        assert_eq!(max.fill_frac, 1.0);
        assert!(max.thumb_rect.center().x > idle.thumb_rect.center().x);

        let hovered = slider_paint(
            rect,
            25.0,
            range.clone(),
            accent(),
            true,
            true,
            false,
            false,
        );
        assert_ne!(hovered.thumb_fill, idle.thumb_fill);
        let active = slider_paint(
            rect,
            25.0,
            range.clone(),
            accent(),
            true,
            false,
            true,
            false,
        );
        assert_ne!(active.thumb_rect, idle.thumb_rect);
        assert_ne!(active.track_fill, idle.track_fill);
        let focused = slider_paint(
            rect,
            25.0,
            range.clone(),
            accent(),
            true,
            false,
            false,
            true,
        );
        assert!(focused.focus);
        assert!(focused.glow.is_some());
        let disabled = slider_paint(rect, 25.0, range.clone(), accent(), false, true, true, true);
        assert!(!disabled.focus);
        assert_eq!(disabled.glow, None);
        assert_eq!(
            disabled,
            slider_paint(
                rect,
                25.0,
                range.clone(),
                accent(),
                false,
                false,
                false,
                false,
            )
        );
        assert_ne!(disabled.fill, idle.fill);

        let ctx = egui::Context::default();
        style(&ctx);
        let mut value = 50.0_f32;
        let first = render_slider(&ctx, &mut value, range.clone(), true, Vec::new());
        assert!(!first.changed(), "idle slider reports no change");
        let track = slider_track_rect(first.rect);
        let target = pos2(track.left() + track.width() * 0.75, track.center().y);
        let press = render_slider(
            &ctx,
            &mut value,
            range.clone(),
            true,
            vec![
                egui::Event::PointerMoved(target),
                pointer_button(target, true),
            ],
        );
        let release = render_slider(
            &ctx,
            &mut value,
            range.clone(),
            true,
            vec![pointer_button(target, false)],
        );
        assert!(
            press.changed() || release.changed(),
            "pointer drag/click on slider calls response.mark_changed()"
        );
        assert!(
            (value - 75.0).abs() < 2.0,
            "clicking at 75% of the track sets ~75, got {value}"
        );

        let mut locked = 50.0_f32;
        let first = render_slider(&ctx, &mut locked, range.clone(), false, Vec::new());
        assert!(!first.changed());
        let track = slider_track_rect(first.rect);
        let target = pos2(track.left() + track.width() * 0.75, track.center().y);
        let press = render_slider(
            &ctx,
            &mut locked,
            range.clone(),
            false,
            vec![
                egui::Event::PointerMoved(target),
                pointer_button(target, true),
            ],
        );
        let release = render_slider(
            &ctx,
            &mut locked,
            range.clone(),
            false,
            vec![pointer_button(target, false)],
        );
        assert_eq!(locked, 50.0, "disabled slider ignores pointer");
        assert!(!press.changed() && !release.changed());

        let mut locked_out_of_range = 150.0_f32;
        let response = render_slider(
            &ctx,
            &mut locked_out_of_range,
            range.clone(),
            false,
            Vec::new(),
        );
        assert_eq!(
            locked_out_of_range, 150.0,
            "disabled slider must not clamp the stored value"
        );
        assert!(
            !response.changed(),
            "disabled out-of-range slider reports no change"
        );

        let ctx = egui::Context::default();
        style(&ctx);
        let mut keyed = 50.0_f32;
        let first = render_slider(&ctx, &mut keyed, range.clone(), true, Vec::new());
        ctx.memory_mut(|m| m.request_focus(first.id));
        let mut raw = sample_input();
        raw.events.push(egui::Event::Key {
            key: egui::Key::ArrowRight,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut key_response = None;
        let mut output = ctx.run_ui(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_width(240.0);
                key_response = Some(neon_slider(ui, &mut keyed, range.clone(), accent(), true));
            });
        });
        output.textures_delta.clear();
        assert!(
            keyed > 50.0,
            "ArrowRight on a focused slider must increase value, got {keyed}"
        );
        assert!(
            key_response.unwrap().changed(),
            "keyboard slider change calls response.mark_changed()"
        );
    }

    #[test]
    fn chamfer_progress_bar_clamps_and_paints_chamfered_fill() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(200.0, 10.0));
        assert_eq!(progress_fill_rect(rect, -0.5), None);
        assert_eq!(progress_fill_rect(rect, 0.0), None);
        let inner = rect.shrink(1.0);
        let half = progress_fill_rect(rect, 0.5).expect("half fill");
        assert!((half.width() / inner.width() - 0.5).abs() < 1e-4);
        assert_eq!(half.left(), inner.left());
        assert_eq!(half.height(), inner.height());
        let full = progress_fill_rect(rect, 1.8).expect("clamped full fill");
        assert_eq!(full, inner);

        let ctx = egui::Context::default();
        style(&ctx);
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            ui.set_width(200.0);
            chamfer_progress_bar(ui, 0.5, accent(), 10.0);
        });
        let mut accent_fill = None;
        let mut track_fill = None;
        for shape in rendered_shapes(&output) {
            if let egui::Shape::Path(path) = shape {
                if path.fill == accent() {
                    accent_fill = Some(path.points.clone());
                } else if path.fill == input() {
                    track_fill = Some(path.points.clone());
                }
            }
        }
        let pts = accent_fill.expect("progress fill painted in accent");
        let track_pts = track_fill.expect("progress track painted");
        assert_eq!(pts.len(), 6);
        let min_x = pts.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let max_x = pts.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        let track_min = track_pts.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let track_max = track_pts
            .iter()
            .map(|p| p.x)
            .fold(f32::NEG_INFINITY, f32::max);
        let expected = (track_max - track_min - 2.0) * 0.5;
        assert!((max_x - min_x - expected).abs() < 1.0);
    }

    #[test]
    fn hud_telemetry_card_renders_label_value_and_graphs() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let series = [0.2_f32, 0.8, 0.5, 0.65];
        let mut response = None;
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            ui.set_width(240.0);
            response = Some(hud_telemetry_card(
                ui,
                "Bitrate",
                "2.4 MBPS",
                accent(),
                TelemetryGraph::Sparkline(&series),
            ));
        });
        let resp = response.unwrap();
        assert_eq!(resp.rect.height(), HUD_TELEMETRY_HEIGHT);
        let texts = rendered_texts(&output);
        assert!(texts.iter().any(|t| t.eq_ignore_ascii_case("BITRATE")));
        assert!(texts.iter().any(|t| t == "2.4 MBPS"));
        let mut card = false;
        let mut spark = false;
        for shape in rendered_shapes(&output) {
            match shape {
                egui::Shape::Rect(r) if r.rect == resp.rect => card = r.fill == surface(),
                egui::Shape::Path(path)
                    if path.stroke.width == 1.6 && path.points.len() == series.len() =>
                {
                    spark = true;
                }
                _ => {}
            }
        }
        assert!(card, "telemetry card is a flat surface card");
        assert!(spark, "sparkline painted inside telemetry card");

        let bars = [0.2_f32, 0.8, 0.5];
        let mut response = None;
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            ui.set_width(240.0);
            response = Some(hud_telemetry_card(
                ui,
                "Sinal",
                "82%",
                accent(),
                TelemetryGraph::Bars(&bars),
            ));
        });
        let resp = response.unwrap();
        let mut bar_rects = Vec::new();
        for shape in rendered_shapes(&output) {
            if let egui::Shape::Rect(r) = shape
                && resp.rect.shrink(1.0).contains_rect(r.rect)
            {
                bar_rects.push(r.rect);
            }
        }
        bar_rects.sort_by(|a, b| a.left().total_cmp(&b.left()));
        assert_eq!(bar_rects.len(), 3, "one bar per data point");
        assert!(bar_rects[1].height() > bar_rects[0].height());

        let mut response = None;
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            ui.set_width(240.0);
            response = Some(hud_telemetry_card(
                ui,
                "Link",
                "OK",
                accent(),
                TelemetryGraph::Signal(0),
            ));
        });
        let resp = response.unwrap();
        let mut fills = Vec::new();
        for shape in rendered_shapes(&output) {
            if let egui::Shape::Rect(r) = shape
                && resp.rect.shrink(1.0).contains_rect(r.rect)
            {
                fills.push(r.fill);
            }
        }
        assert_eq!(fills.len(), 3, "signal graph draws three bars");
        assert!(fills.iter().all(|c| *c == s3()));

        let mut response = None;
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            ui.set_width(240.0);
            response = Some(hud_telemetry_card(
                ui,
                "Link",
                "ÓTIMO",
                accent(),
                TelemetryGraph::Signal(3),
            ));
        });
        let resp = response.unwrap();
        let mut fills = Vec::new();
        for shape in rendered_shapes(&output) {
            if let egui::Shape::Rect(r) = shape
                && resp.rect.shrink(1.0).contains_rect(r.rect)
            {
                fills.push(r.fill);
            }
        }
        assert_eq!(fills.len(), 3);
        assert!(fills.iter().all(|c| *c == ok()));
    }

    #[test]
    fn hud_telemetry_card_vivo_signal_only_lights_active_bars() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        for level in 0..=4u8 {
            let mut response = None;
            let output = run_ui_with(&ctx, Vec::new(), |ui| {
                ui.set_width(186.0);
                response = Some(hud_telemetry_card_vivo(
                    ui,
                    "REDE",
                    "P2P DIRETO",
                    info(),
                    TelemetryGraph::Signal(level),
                ));
            });
            let resp = response.unwrap();
            let mut bars = Vec::new();
            for shape in rendered_shapes(&output) {
                if let egui::Shape::Rect(r) = shape
                    && r.rect.width() <= 4.0
                    && r.rect.height() <= 15.1
                    && r.rect.right() <= resp.rect.right() - 15.0
                    && r.rect.top() >= resp.rect.top() + 15.0
                {
                    bars.push((r.rect, r.fill));
                }
            }
            bars.sort_by(|a, b| a.0.left().total_cmp(&b.0.left()));
            assert_eq!(bars.len(), 4, "quatro barras no nível {level}: {bars:?}");
            for (i, (_, fill)) in bars.iter().enumerate() {
                let expected = if i < level as usize { info() } else { border() };
                assert_eq!(
                    *fill,
                    expected,
                    "nível {level}: barra {i} deveria estar {}",
                    if i < level as usize {
                        "ativa em ciano"
                    } else {
                        "apagada em border"
                    }
                );
            }
        }
    }

    #[test]
    fn telemetry_bars_stay_within_plot_rect_for_many_samples() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let series: Vec<f32> = (0..30).map(|i| 0.2 + (i % 7) as f32 * 0.1).collect();
        let mut response = None;
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            ui.set_width(120.0);
            response = Some(hud_telemetry_card(
                ui,
                "Amostras",
                "30",
                accent(),
                TelemetryGraph::Bars(&series),
            ));
        });
        let resp = response.unwrap();
        let graph_w = 46.0_f32.min(resp.rect.width() * 0.32);
        let inside = resp.rect.shrink(1.0);
        let plot_rect = Rect::from_min_max(
            pos2(resp.rect.right() - 14.0 - graph_w, resp.rect.top() + 12.0),
            pos2(resp.rect.right() - 14.0, resp.rect.top() + 28.0),
        );
        let mut bars = Vec::new();
        for shape in rendered_shapes(&output) {
            if let egui::Shape::Rect(rect_shape) = shape
                && inside.contains_rect(rect_shape.rect)
            {
                bars.push(rect_shape.rect);
            }
        }
        assert!(!bars.is_empty(), "narrow card still paints recent bars");
        assert!(
            bars.len() < series.len(),
            "narrow card drops oldest bars instead of overflowing"
        );
        for bar in &bars {
            assert!(
                bar.left() >= plot_rect.left() - 0.01,
                "bar left {} before plot left {}",
                bar.left(),
                plot_rect.left()
            );
            assert!(
                bar.right() <= plot_rect.right() + 0.001,
                "bar right {} past plot right {}",
                bar.right(),
                plot_rect.right()
            );
            assert!(bar.top() >= plot_rect.top() - 0.01);
            assert!(bar.bottom() <= plot_rect.bottom() + 0.01);
        }
        let mut clipped_to_plot = false;
        for clipped in &output.shapes {
            let mut leaves = Vec::new();
            leaf_shapes(&clipped.shape, &mut leaves);
            if leaves
                .iter()
                .any(|shape| matches!(shape, egui::Shape::Rect(r) if inside.contains_rect(r.rect)))
            {
                assert!(
                    plot_rect.expand(0.01).contains_rect(clipped.clip_rect),
                    "histogram clip {:?} must stay inside plot rect {:?}",
                    clipped.clip_rect,
                    plot_rect
                );
                clipped_to_plot = true;
            }
        }
        assert!(clipped_to_plot, "histogram bars are clipped to plot rect");
    }

    #[test]
    fn debug_sample_covers_v2_controls_and_surfaces() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let mut sample = None;
        let output = run_ui_with(&ctx, Vec::new(), |ui| {
            sample = Some(component_sample(ui));
        });
        let s = sample.unwrap();
        assert!(s.frame.contains_rect(s.switch.rect));
        assert!(s.frame.contains_rect(s.switch_disabled.rect));
        assert!(s.frame.contains_rect(s.slider.rect));
        assert!(s.frame.contains_rect(s.telemetry.rect));
        assert!(s.frame.contains_rect(s.signal_telemetry.rect));
        assert!(s.frame.contains_rect(s.bars_telemetry.rect));
        assert_eq!(s.telemetry.rect.height(), HUD_TELEMETRY_HEIGHT);
        assert!(s.panel.width() > 100.0 && s.panel.height() > 40.0);
        let mut lines = 0;
        let mut glass_drawer = false;
        for shape in rendered_shapes(&output) {
            match shape {
                egui::Shape::LineSegment { .. } => lines += 1,
                egui::Shape::Path(path) if path.fill == glass_drawer_fill() => {
                    glass_drawer = true;
                }
                _ => {}
            }
        }
        assert!(lines > 8, "sample paints tactical grid and/or brackets");
        assert!(glass_drawer, "sample paints glass drawer panel");
    }
}
