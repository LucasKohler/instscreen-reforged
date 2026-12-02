//! Design tokens ("Sala de Controle"), typography, icons, egui theme, and tray/window icons.

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, RichText, Stroke, Vec2};
use std::sync::Arc;

// ---------- design tokens: "Sala de Controle" (graphite + amber tally) ----------
pub(super) const BG: Color32 = Color32::from_rgb(0x14, 0x16, 0x19);
/// Panels: top bar, rack, channel list, transport bars.
pub(super) const S1: Color32 = Color32::from_rgb(0x1B, 0x1E, 0x22);
pub(super) const S2: Color32 = Color32::from_rgb(0x24, 0x28, 0x2E);
pub(super) const S3: Color32 = Color32::from_rgb(0x30, 0x35, 0x3C);
/// Text fields and the unselected segments: a step darker than the panels.
pub(super) const INPUT: Color32 = Color32::from_rgb(0x11, 0x13, 0x16);
/// The empty "monitor" frames (preview, watch).
pub(super) const SCREEN: Color32 = Color32::from_rgb(0x0E, 0x10, 0x12);
pub(super) const LINE: Color32 = Color32::from_rgb(0x2E, 0x32, 0x38);
pub(super) const TX: Color32 = Color32::from_rgb(0xEE, 0xEB, 0xE4);
pub(super) const MUT: Color32 = Color32::from_rgb(0xA3, 0xA0, 0x9A);
pub(super) const DIM: Color32 = Color32::from_rgb(0x6E, 0x6C, 0x68);
pub(super) const ACC: Color32 = Color32::from_rgb(0xF5, 0xB2, 0x3D);
pub(super) const ACC_HI: Color32 = Color32::from_rgb(0xFF, 0xD2, 0x7A);
/// Text on the amber accent.
pub(super) const INK: Color32 = Color32::from_rgb(0x1C, 0x14, 0x06);
pub(super) const LIVE: Color32 = Color32::from_rgb(0xFF, 0x4B, 0x3E);
pub(super) const LIVE_BG: Color32 = Color32::from_rgb(0x3B, 0x24, 0x26);
pub(super) const LIVE_LINE: Color32 = Color32::from_rgb(0x82, 0x32, 0x2F);
pub(super) const LIVE_TX: Color32 = Color32::from_rgb(0xFF, 0x8F, 0x86);
pub(super) const OK: Color32 = Color32::from_rgb(0x4F, 0xD6, 0x9C);
pub(super) const WARN: Color32 = Color32::from_rgb(0xFF, 0xB5, 0x47);
pub(super) const AVATARS: [Color32; 6] = [
    Color32::from_rgb(0xF5, 0xB2, 0x3D),
    Color32::from_rgb(0x4F, 0xD6, 0x9C),
    Color32::from_rgb(0x7F, 0xB4, 0xFF),
    Color32::from_rgb(0xFF, 0x8A, 0x7A),
    Color32::from_rgb(0xC9, 0xA3, 0xFF),
    Color32::from_rgb(0x5F, 0xD3, 0xD9),
];

// Segoe Fluent Icons / MDL2 Assets code points (Windows icon font).
pub(super) const I_BROADCAST: &str = "\u{E93E}";
pub(super) const I_MONITOR: &str = "\u{E7F4}";
pub(super) const I_WINDOW: &str = "\u{E737}";
pub(super) const I_WEBCAM: &str = "\u{E8B8}";
pub(super) const I_LOCK: &str = "\u{E72E}";
pub(super) const I_BOLT: &str = "\u{E945}";
pub(super) const I_FULL: &str = "\u{E740}";
pub(super) const I_WARN: &str = "\u{E7BA}";
pub(super) const I_MIC: &str = "\u{E720}";
pub(super) const I_MUTED: &str = "\u{E74F}";

/// Empties the working set (pages go to the standby list; nothing is lost). M5.4.
pub(super) fn trim_working_set() {
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(
            windows::Win32::System::Threading::GetCurrentProcess(),
        );
    }
}

/// 32x32 monitor glyph, tinted for the tray and window icon.
fn icon_rgba(color: [u8; 3], dot: bool) -> Vec<u8> {
    let mut px = vec![0u8; 32 * 32 * 4];
    let mut put = |x: i32, y: i32, c: [u8; 3]| {
        if (0..32).contains(&x) && (0..32).contains(&y) {
            let i = ((y * 32 + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    };
    for x in 3..29 {
        for t in 0..3 {
            put(x, 5 + t, color);
            put(x, 20 + t, color);
        }
    }
    for y in 5..23 {
        for t in 0..3 {
            put(3 + t, y, color);
            put(26 + t, y, color);
        }
    }
    for y in 23..27 {
        put(15, y, color);
        put(16, y, color);
    }
    for x in 10..22 {
        put(x, 27, color);
        put(x, 28, color);
    }
    if dot {
        for y in 0..32 {
            for x in 0..32 {
                let (dx, dy) = (x - 16, y - 13);
                if dx * dx + dy * dy <= 16 {
                    put(x, y, [0xFF, 0x4B, 0x3E]);
                }
            }
        }
    }
    px
}

pub(super) fn tray_icon(live: bool) -> tray_icon::Icon {
    let c = if live {
        [0xFF, 0x4B, 0x3E]
    } else {
        [0xA3, 0xA0, 0x9A]
    };
    tray_icon::Icon::from_rgba(icon_rgba(c, live), 32, 32).expect("icon")
}

pub fn window_icon() -> egui::IconData {
    egui::IconData {
        rgba: icon_rgba([0xF5, 0xB2, 0x3D], false),
        width: 32,
        height: 32,
    }
}

/// Archivo (bundled, OFL) for text, its SemiExpanded Bold for titles and numbers; Consolas and
/// the Segoe icon font come from the Windows fonts folder. egui's fonts stay as fallbacks.
pub(super) fn fonts(ctx: &egui::Context) {
    let mut f = egui::FontDefinitions::default();
    for (key, bytes) in [
        (
            "ui",
            &include_bytes!("../../assets/fonts/Archivo-Regular.ttf")[..],
        ),
        (
            "sb",
            &include_bytes!("../../assets/fonts/Archivo-SemiBold.ttf")[..],
        ),
        (
            "disp",
            &include_bytes!("../../assets/fonts/ArchivoSemiExpanded-Bold.ttf")[..],
        ),
    ] {
        f.font_data
            .insert(key.into(), Arc::new(egui::FontData::from_static(bytes)));
    }
    let dir = std::path::PathBuf::from(std::env::var("WINDIR").unwrap_or("C:\\Windows".into()))
        .join("Fonts");
    let mut load = |key: &str, file: &str| match std::fs::read(dir.join(file)) {
        Ok(b) => {
            f.font_data
                .insert(key.into(), Arc::new(egui::FontData::from_owned(b)));
            true
        }
        Err(_) => false,
    };
    let mono = load("mono", "consola.ttf");
    let icon = load("icons", "SegoeIcons.ttf") || load("icons", "segmdl2.ttf");
    let base = f.families[&FontFamily::Proportional].clone();
    f.families
        .get_mut(&FontFamily::Proportional)
        .unwrap()
        .insert(0, "ui".into());
    if mono {
        f.families
            .get_mut(&FontFamily::Monospace)
            .unwrap()
            .insert(0, "mono".into());
    }
    for (name, first) in [("sb", "sb"), ("disp", "disp")] {
        let mut fam = base.clone();
        fam.insert(0, first.into());
        f.families.insert(FontFamily::Name(name.into()), fam);
    }
    let mut ic = base.clone();
    if icon {
        ic.insert(0, "icons".into());
    }
    f.families.insert(FontFamily::Name("icons".into()), ic);
    ctx.set_fonts(f);
}

pub(super) fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

pub(super) fn semibold() -> FontFamily {
    FontFamily::Name("sb".into())
}

/// Titles, the clocks and the meter values.
pub(super) fn display() -> FontFamily {
    FontFamily::Name("disp".into())
}

/// Button text where Private Use Area chars (icons) use the icon font and the rest is semibold.
pub(super) fn rich(text: &str, size: f32, color: Color32) -> egui::text::LayoutJob {
    let mut j = egui::text::LayoutJob::default();
    for c in text.chars() {
        let family = if ('\u{E000}'..='\u{F8FF}').contains(&c) {
            icons()
        } else {
            semibold()
        };
        j.append(&c.to_string(), 0.0, egui::TextFormat {
            font_id: FontId::new(size, family),
            color,
            valign: egui::Align::Center,
            ..Default::default()
        });
    }
    j
}

/// Semibold text.
pub(super) fn sb(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).family(semibold())
}

/// Title text (semi-expanded bold).
pub(super) fn dt(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).family(display())
}

pub(super) fn muted(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).color(MUT)
}

pub(super) fn icon(glyph: &str, size: f32, color: Color32) -> RichText {
    RichText::new(glyph).family(icons()).size(size).color(color)
}

pub(super) fn style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = S1;
    v.window_stroke = Stroke::new(1.0, LINE);
    v.extreme_bg_color = INPUT;
    v.faint_bg_color = S2;
    v.override_text_color = Some(TX);
    v.selection.bg_fill = Color32::from_rgb(0x5C, 0x45, 0x1C);
    v.selection.stroke = Stroke::new(1.0, ACC);
    v.slider_trailing_fill = true;
    v.widgets.inactive.bg_fill = S2;
    v.widgets.inactive.weak_bg_fill = S2;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
    v.widgets.hovered.bg_fill = S3;
    v.widgets.hovered.weak_bg_fill = S3;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x46, 0x4C, 0x55));
    v.widgets.active.bg_fill = S3;
    v.widgets.active.weak_bg_fill = S3;
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACC);
    v.widgets.open.bg_fill = S2;
    v.widgets.open.weak_bg_fill = S2;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    v.hyperlink_color = ACC;
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
        &mut v.widgets.noninteractive,
    ] {
        w.corner_radius = CornerRadius::same(4);
    }
    v.menu_corner_radius = CornerRadius::same(6);
    v.window_corner_radius = CornerRadius::same(6);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        use egui::TextStyle::*;
        s.spacing.item_spacing = Vec2::new(10.0, 10.0);
        s.spacing.button_padding = Vec2::new(12.0, 7.0);
        s.spacing.interact_size.y = 34.0;
        s.spacing.slider_width = 140.0;
        s.text_styles = [
            (Small, FontId::proportional(12.0)),
            (Body, FontId::proportional(14.0)),
            (Button, FontId::new(13.5, semibold())),
            (Heading, FontId::new(26.0, display())),
            (Monospace, FontId::monospace(13.0)),
        ]
        .into();
    });
}
