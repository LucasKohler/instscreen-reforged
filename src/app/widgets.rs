//! Reusable UI components, formatting utilities, OS file dialogs, and signal/status helpers.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Rect, Sense, Stroke, pos2,
    vec2,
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

/// A rack section: muted title (+ optional note), its content, a hairline under it.
pub(super) fn section<R>(
    ui: &mut egui::Ui,
    title: &str,
    note: &str,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let full = ui.max_rect().x_range();
    let r = egui::Frame::new()
        .inner_margin(Margin::symmetric(18, 16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(dt(title, 13.0).color(mut_()));
                if !note.is_empty() {
                    ui.add(egui::Label::new(muted(note, 12.0).color(dim())).truncate());
                }
            });
            add(ui)
        });
    ui.painter()
        .hline(full, r.response.rect.bottom(), Stroke::new(1.0, line()));
    r.inner
}

/// A dark "monitor" frame: the preview and the watch page live inside one.
pub(super) fn screen(ui: &egui::Ui, r: Rect, border: Stroke) {
    ui.painter().rect_filled(r, 6, screen_bg());
    ui.painter()
        .rect_stroke(r, 6, border, egui::StrokeKind::Inside);
}

/// A small label in a screen's top-left corner ("PRÉVIA", "AO VIVO").
pub(super) fn screen_tag(ui: &egui::Ui, r: Rect, text: &str, fill: Color32) {
    let g = ui
        .painter()
        .layout_no_wrap(text.into(), FontId::new(11.0, display()), Color32::WHITE);
    let tag = Rect::from_min_size(r.min + vec2(12.0, 12.0), g.size() + vec2(16.0, 8.0));
    ui.painter().rect_filled(tag, 3, fill);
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
    ui.add(
        egui::Button::new(rich(text, 14.5, ink()))
            .fill(acc())
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, 44.0))
            .corner_radius(4),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn ghost(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    ui.add(
        egui::Button::new(rich(text, 13.5, tx()))
            .fill(s2())
            .stroke(Stroke::new(1.0, line()))
            .min_size(vec2(0.0, h))
            .corner_radius(4),
    )
}

/// Red-tinted button: stop, leave. `h` 44 for the main action, smaller in bars.
pub(super) fn danger(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    ui.add(
        egui::Button::new(rich(text, if h >= 44.0 { 14.5 } else { 13.5 }, live_tx()))
            .fill(live_bg())
            .stroke(Stroke::new(1.0, live_line()))
            .min_size(vec2(0.0, h))
            .corner_radius(4),
    )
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
    let t = ui.input(|i| i.time) as f32;
    let a = 0.5 + 0.5 * (t * 2.6).sin();
    egui::Frame::new()
        .fill(live())
        .corner_radius(3)
        .inner_margin(Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 16.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                ui.painter()
                    .circle_filled(r.center(), 2.5 + 1.5 * a, Color32::WHITE);
                ui.label(dt(text, 11.5).color(Color32::WHITE));
            });
        });
    ui.ctx().request_repaint_after(Duration::from_millis(80));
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
                .fill(s1())
                .stroke(Stroke::new(1.0, line()))
                .corner_radius(6)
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

/// A meter in the live transport bar: divider, label over value, sparkline.
pub(super) fn meter(ui: &mut egui::Ui, label: &str, value: String, series: &[f32], color: Color32) {
    let (d, _) = ui.allocate_exact_size(vec2(1.0, 40.0), Sense::hover());
    ui.painter()
        .vline(d.center().x, d.y_range(), Stroke::new(1.0, line()));
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.label(muted(label, 11.5));
        ui.label(dt(value, 15.5));
    });
    let (r, _) = ui.allocate_exact_size(vec2(72.0, 28.0), Sense::hover());
    sparkline(ui, r, series, color);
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
