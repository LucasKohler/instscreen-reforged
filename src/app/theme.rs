//! Neon Arena design tokens, embedded OFL typography, icons, egui theme and tray/window icons.

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, RichText, Stroke, Vec2};
use std::sync::Arc;

// ---------- design tokens: "Neon Arena" (near-black + acid lime) ----------

/// Shared shape tokens from `docs/plano-implementacao-ui.md` §2.
pub(super) const CORNER_RADIUS: u8 = 4;
pub(super) const BORDER_WIDTH: f32 = 1.0;
pub(super) const CHAMFER_SM: f32 = 8.0;
pub(super) const CHAMFER_MD: f32 = 12.0;
pub(super) const CHAMFER_LG: f32 = 16.0;
pub(super) const CHAMFER_CUT: f32 = CHAMFER_MD;
pub(super) const GRID_STEP: f32 = 32.0;

/// Every color the UI draws with. `CLASSIC` is the "Neon Arena" look.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Palette {
    pub(super) bg: Color32,
    /// Panels: top bar, rack, channel list, transport bars.
    pub(super) surface: Color32,
    pub(super) surface_2: Color32,
    pub(super) surface_3: Color32,
    pub(super) surface_hover: Color32,
    /// Text fields and the unselected segments: a step darker than the panels.
    pub(super) input: Color32,
    /// The empty "monitor" frames (preview, watch).
    pub(super) screen_bg: Color32,
    pub(super) border: Color32,
    pub(super) text: Color32,
    pub(super) muted: Color32,
    pub(super) dim: Color32,
    pub(super) primary: Color32,
    pub(super) primary_hi: Color32,
    /// Text selection background.
    pub(super) selection: Color32,
    /// Text on the accent.
    pub(super) ink: Color32,
    pub(super) danger: Color32,
    pub(super) danger_bg: Color32,
    pub(super) danger_line: Color32,
    pub(super) danger_tx: Color32,
    pub(super) ok: Color32,
    pub(super) warn: Color32,
    pub(super) info: Color32,
    pub(super) avatars: [Color32; 6],
    /// Dark base visuals (`false` = light base, only produced by light Omarchy themes).
    #[cfg(target_os = "linux")]
    pub(super) dark: bool,
}

pub(super) const CLASSIC: Palette = Palette {
    bg: Color32::from_rgb(0x0A, 0x0A, 0x10),
    surface: Color32::from_rgb(0x12, 0x12, 0x1C),
    surface_2: Color32::from_rgb(0x1A, 0x1A, 0x28),
    surface_3: Color32::from_rgb(0x22, 0x22, 0x34),
    surface_hover: Color32::from_rgb(0x22, 0x22, 0x34),
    input: Color32::from_rgb(0x0E, 0x0E, 0x14),
    screen_bg: Color32::from_rgb(0x06, 0x06, 0x0B),
    border: Color32::from_rgb(0x2A, 0x2A, 0x3D),
    text: Color32::from_rgb(0xF2, 0xF2, 0xF7),
    muted: Color32::from_rgb(0x8A, 0x8A, 0xA3),
    dim: Color32::from_rgb(0x5E, 0x5E, 0x74),
    primary: Color32::from_rgb(0xC6, 0xFF, 0x1A),
    primary_hi: Color32::from_rgb(0xD9, 0xFF, 0x5C),
    selection: Color32::from_rgb(0x36, 0x46, 0x0F),
    ink: Color32::from_rgb(0x0A, 0x0A, 0x10),
    danger: Color32::from_rgb(0xFF, 0x2E, 0x88),
    danger_bg: Color32::from_rgb(0x3A, 0x0F, 0x2A),
    danger_line: Color32::from_rgb(0x9A, 0x1F, 0x58),
    danger_tx: Color32::from_rgb(0xFF, 0x6A, 0x9D),
    ok: Color32::from_rgb(0xC6, 0xFF, 0x1A),
    warn: Color32::from_rgb(0xFF, 0xB5, 0x47),
    info: Color32::from_rgb(0x22, 0xE1, 0xFF),
    avatars: [
        Color32::from_rgb(0xC6, 0xFF, 0x1A),
        Color32::from_rgb(0x22, 0xE1, 0xFF),
        Color32::from_rgb(0xFF, 0x6A, 0x9D),
        Color32::from_rgb(0xFF, 0xB5, 0x47),
        Color32::from_rgb(0xC9, 0xA3, 0xFF),
        Color32::from_rgb(0x62, 0xE5, 0xFF),
    ],
    #[cfg(target_os = "linux")]
    dark: true,
};

/// Linux: the live palette, one relaxed atomic word (0xRRGGBB, always opaque) per color,
/// initialized from `CLASSIC` and read lock-free by the UI thread.
#[cfg(target_os = "linux")]
mod live {
    use super::{CLASSIC, Palette};
    use eframe::egui::Color32;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

    const N: usize = 28;

    const fn pack(c: Color32) -> u32 {
        ((c.r() as u32) << 16) | ((c.g() as u32) << 8) | c.b() as u32
    }

    const fn words(p: &Palette) -> [u32; N] {
        [
            pack(p.bg),
            pack(p.surface),
            pack(p.surface_2),
            pack(p.surface_3),
            pack(p.input),
            pack(p.screen_bg),
            pack(p.border),
            pack(p.text),
            pack(p.muted),
            pack(p.dim),
            pack(p.primary),
            pack(p.primary_hi),
            pack(p.selection),
            pack(p.ink),
            pack(p.danger),
            pack(p.danger_bg),
            pack(p.danger_line),
            pack(p.danger_tx),
            pack(p.ok),
            pack(p.warn),
            pack(p.info),
            pack(p.avatars[0]),
            pack(p.avatars[1]),
            pack(p.avatars[2]),
            pack(p.avatars[3]),
            pack(p.avatars[4]),
            pack(p.avatars[5]),
            pack(p.surface_hover),
        ]
    }

    const INIT: [u32; N] = words(&CLASSIC);

    macro_rules! atoms {
        ($($i:literal)*) => { [$(AtomicU32::new(INIT[$i])),*] };
    }

    static WORDS: [AtomicU32; N] =
        atoms!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27);
    static DARK: AtomicBool = AtomicBool::new(true);

    #[inline]
    pub(super) fn get(i: usize) -> Color32 {
        let w = WORDS[i].load(Relaxed);
        Color32::from_rgb((w >> 16) as u8, (w >> 8) as u8, w as u8)
    }

    pub(super) fn is_dark() -> bool {
        DARK.load(Relaxed)
    }
}

/// Palette accessors. Windows: `const fn`s over [`CLASSIC`] (inlined to the same literal
/// colors as the former constants, zero runtime cost). Linux: relaxed atomic loads.
macro_rules! accessors {
    ($($name:ident = $field:ident @ $idx:literal;)*) => {$(
        #[cfg(windows)]
        #[inline(always)]
        pub(super) const fn $name() -> Color32 {
            CLASSIC.$field
        }
        #[cfg(target_os = "linux")]
        #[inline]
        pub(super) fn $name() -> Color32 {
            live::get($idx)
        }
    )*};
}
accessors! {
    // Canonical §2 tokens (names avoid colliding with widget helpers under glob imports).
    bg = bg @ 0;
    surface = surface @ 1;
    surface_2 = surface_2 @ 2;
    surface_hover = surface_hover @ 27;
    border = border @ 6;
    text = text @ 7;
    muted_fg = muted @ 8;
    accent = primary @ 10;
    accent_hi = primary_hi @ 11;
    selection = selection @ 12;
    magenta = danger @ 14;
    magenta_bg = danger_bg @ 15;
    magenta_line = danger_line @ 16;
    magenta_tx = danger_tx @ 17;
    info = info @ 20;
    // Compatibility accessors kept for the existing screens.
    s1 = surface @ 1;
    s2 = surface_2 @ 2;
    s3 = surface_3 @ 3;
    input = input @ 4;
    screen_bg = screen_bg @ 5;
    line = border @ 6;
    line_hi = primary @ 10;
    tx = text @ 7;
    mut_ = muted @ 8;
    dim = dim @ 9;
    subtle = dim @ 9;
    acc = primary @ 10;
    acc_hi = primary_hi @ 11;
    ink = ink @ 13;
    live = danger @ 14;
    live_bg = danger_bg @ 15;
    live_line = danger_line @ 16;
    live_tx = danger_tx @ 17;
    ok = ok @ 18;
    warn = warn @ 19;
}

/// Glassmorphic HUD surface: rgba(10, 10, 16, 0.82).
pub(super) fn glass_hud_fill() -> Color32 {
    Color32::from_rgba_unmultiplied(0x0A, 0x0A, 0x10, 209)
}

/// Glassmorphic drawer surface: rgba(14, 14, 22, 0.92).
pub(super) fn glass_drawer_fill() -> Color32 {
    Color32::from_rgba_unmultiplied(0x0E, 0x0E, 0x16, 235)
}

/// The six avatar fill colors.
#[cfg(windows)]
#[inline(always)]
pub(super) const fn avatars() -> [Color32; 6] {
    CLASSIC.avatars
}

#[cfg(target_os = "linux")]
#[inline]
pub(super) fn avatars() -> [Color32; 6] {
    [
        live::get(21),
        live::get(22),
        live::get(23),
        live::get(24),
        live::get(25),
        live::get(26),
    ]
}

/// Base visuals for the palette: egui's dark set (always, on Windows) or its light set.
#[cfg(windows)]
#[inline(always)]
fn base_visuals() -> egui::Visuals {
    egui::Visuals::dark()
}

#[cfg(target_os = "linux")]
fn base_visuals() -> egui::Visuals {
    if live::is_dark() {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    }
}

// Icon code points: the Segoe ones the UI already used, drawn with the embedded Material Symbols
// subset (`assets/fonts/gerar.py`), the icon set of the Stitch design, on every system.
pub(super) const I_BROADCAST: &str = "\u{E93E}";
pub(super) const I_MONITOR: &str = "\u{E7F4}";
pub(super) const I_WINDOW: &str = "\u{E737}";
pub(super) const I_WEBCAM: &str = "\u{E8B8}";
pub(super) const I_LOCK: &str = "\u{E72E}";
pub(super) const I_FULL: &str = "\u{E740}";
pub(super) const I_WARN: &str = "\u{E7BA}";
pub(super) const I_SETTINGS: &str = "\u{E713}";
pub(super) const I_RADAR: &str = "\u{E001}";
pub(super) const I_LINK_OFF: &str = "\u{E002}";
pub(super) const I_LOGOUT: &str = "\u{E003}";
pub(super) const I_TUNE: &str = "\u{E004}";
pub(super) const I_SPEED: &str = "\u{E005}";
pub(super) const I_HELP: &str = "\u{E006}";
pub(super) const I_SHIELD: &str = "\u{E007}";
pub(super) const I_TERMINAL: &str = "\u{E008}";
pub(super) const I_BADGE: &str = "\u{E00B}";
pub(super) const I_HQ: &str = "\u{E00C}";
pub(super) const I_SWAP: &str = "\u{E00D}";
pub(super) const I_WEBCAM_OFF: &str = "\u{E00E}";

/// Is `c` in the private-use area where the icon code points live?
pub(super) fn is_icon_pua(c: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&c)
}

/// Empties the working set (pages go to the standby list; nothing is lost). M5.4.
#[cfg(windows)]
pub(super) fn trim_working_set() {
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(
            windows::Win32::System::Threading::GetCurrentProcess(),
        );
    }
}

/// Linux has no working-set concept; the kernel reclaims pages on its own.
#[cfg(target_os = "linux")]
pub(super) fn trim_working_set() {}

/// Cores oficiais do ícone Neon Arena (#0A0A10 chanfrado + marca #C6FF1A).
const ICON_DARK: [u8; 3] = [0x0A, 0x0A, 0x10];
const ICON_LIME: [u8; 3] = [0xC6, 0xFF, 0x1A];
const ICON_MAGENTA: [u8; 3] = [0xFF, 0x2E, 0x88];

/// Fundo chanfrado em coordenadas 64x64 (corte 45° no canto superior esquerdo e inferior direito).
fn in_icon_bg(x: f32, y: f32) -> bool {
    (0.0..64.0).contains(&x) && (0.0..64.0).contains(&y) && x + y >= 12.0 && x + y <= 116.0
}

/// Marca "I" angular lime em coordenadas 64x64.
fn in_icon_mark(x: f32, y: f32) -> bool {
    ((17.0..47.0).contains(&x) && ((13.0..22.0).contains(&y) || (43.0..52.0).contains(&y)))
        || ((28.0..36.0).contains(&x) && (22.0..43.0).contains(&y))
}

/// Rasteriza o ícone oficial com supersampling 4x4, aplicando a cor de marca pedida.
fn icon_rgba(size: u32, mark: [u8; 3]) -> Vec<u8> {
    const SS: u32 = 4;
    let mut px = vec![0u8; (size * size * 4) as usize];
    let scale = 64.0 / size as f32;
    for y in 0..size {
        for x in 0..size {
            let mut bg = 0u32;
            let mut mk = 0u32;
            for sy in 0..SS {
                for sx in 0..SS {
                    let fx = (x as f32 + (sx as f32 + 0.5) / SS as f32) * scale;
                    let fy = (y as f32 + (sy as f32 + 0.5) / SS as f32) * scale;
                    if in_icon_mark(fx, fy) {
                        mk += 1;
                    } else if in_icon_bg(fx, fy) {
                        bg += 1;
                    }
                }
            }
            let covered = bg + mk;
            let i = ((y * size + x) * 4) as usize;
            if covered > 0 {
                let inv = 1.0 / covered as f32;
                let mix = |c: usize| -> u8 {
                    ((ICON_DARK[c] as f32 * bg as f32 + mark[c] as f32 * mk as f32) * inv).round()
                        as u8
                };
                px[i] = mix(0);
                px[i + 1] = mix(1);
                px[i + 2] = mix(2);
            }
            px[i + 3] = (covered as f32 * 255.0 / (SS * SS) as f32).round() as u8;
        }
    }
    px
}

fn tray_icon_rgba(live: bool) -> Vec<u8> {
    icon_rgba(32, if live { ICON_MAGENTA } else { ICON_LIME })
}

pub(super) fn tray_icon(live: bool) -> tray_icon::Icon {
    tray_icon::Icon::from_rgba(tray_icon_rgba(live), 32, 32).expect("icon")
}

pub fn window_icon() -> egui::IconData {
    egui::IconData {
        rgba: icon_rgba(64, ICON_LIME),
        width: 64,
        height: 64,
    }
}

/// Loads the OS monospace font into `f` (fallback for glyphs the embedded faces lack).
#[cfg(windows)]
fn system_mono(f: &mut egui::FontDefinitions) -> bool {
    let dir = std::path::PathBuf::from(std::env::var("WINDIR").unwrap_or("C:\\Windows".into()))
        .join("Fonts");
    load_mono(f, dir.join("consola.ttf"))
}

#[cfg(target_os = "linux")]
fn system_mono(f: &mut egui::FontDefinitions) -> bool {
    let from_fc = std::process::Command::new("fc-match")
        .args(["-f", "%{file}", "monospace"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| std::path::PathBuf::from(s.trim()));
    let known = [
        "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/CaskaydiaMonoNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    ]
    .map(std::path::PathBuf::from);
    // egui can only parse .ttf/.otf (not .ttc/.pcf/.woff2): skip whatever else fc-match picked.
    from_fc
        .into_iter()
        .chain(known)
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ttf" | "otf"))
        })
        .any(|p| load_mono(f, p))
}

fn load_mono(f: &mut egui::FontDefinitions, path: std::path::PathBuf) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    f.font_data.insert(
        "sysmono".into(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    true
}

/// Embedded faces of the Stitch design: Anybody ExtraBold (titles), Space Grotesk (body),
/// JetBrains Mono SemiBold with the design's 0.08em tracking (labels/stats; Regular covers the
/// glyphs its subset lacks) and Material Symbols (icons). See `assets/fonts/gerar.py`.
pub(super) fn fonts(ctx: &egui::Context) {
    let mut f = egui::FontDefinitions::default();
    for (key, bytes) in [
        (
            "ui",
            include_bytes!("../../assets/fonts/SpaceGrotesk-Regular.ttf").as_slice(),
        ),
        (
            "disp",
            include_bytes!("../../assets/fonts/Anybody-ExtraBold.ttf"),
        ),
        (
            "monosb",
            include_bytes!("../../assets/fonts/JetBrainsMono-SemiBold.ttf"),
        ),
        (
            "mono",
            include_bytes!("../../assets/fonts/JetBrainsMono-Regular.ttf"),
        ),
        (
            "icons",
            include_bytes!("../../assets/fonts/MaterialSymbols.ttf"),
        ),
    ] {
        f.font_data
            .insert(key.into(), Arc::new(egui::FontData::from_static(bytes)));
    }
    let sys_mono = system_mono(&mut f);
    let base = f.families[&FontFamily::Proportional].clone();
    let family = |first: &[&str], rest: &[String]| -> Vec<String> {
        first
            .iter()
            .map(|s| s.to_string())
            .chain(rest.iter().cloned())
            .collect()
    };
    let mut mono_first = vec!["monosb", "mono", "icons"];
    if sys_mono {
        mono_first.push("sysmono");
    }
    let mono = family(&mono_first, &f.families[&FontFamily::Monospace]);
    f.families.insert(FontFamily::Monospace, mono);
    for (name, first) in [
        (FontFamily::Proportional, ["ui", "icons"].as_slice()),
        (semibold(), &["ui", "icons"]),
        (display(), &["disp", "ui", "icons"]),
        (icons(), &["icons"]),
    ] {
        f.families.insert(name, family(first, &base));
    }
    ctx.set_fonts(f);
}

pub(super) fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

/// Space Grotesk Regular body family (same face as `ui`, exposed for new widgets).
pub(super) fn body() -> FontFamily {
    FontFamily::Proportional
}

/// JetBrains Mono SemiBold for labels, stats, room links and HUD numbers.
pub(super) fn mono() -> FontFamily {
    FontFamily::Monospace
}

pub(super) fn semibold() -> FontFamily {
    FontFamily::Name("sb".into())
}

/// Titles, clocks and display headings: Anybody ExtraBold.
pub(super) fn display() -> FontFamily {
    FontFamily::Name("disp".into())
}

/// Button/label text where Private Use Area chars (icons) use the icon font and the rest uses
/// the HUD label face (JetBrains Mono Regular).
pub(super) fn rich(text: &str, size: f32, color: Color32) -> egui::text::LayoutJob {
    let mut j = egui::text::LayoutJob::default();
    for c in text.chars() {
        let family = if is_icon_pua(c) { icons() } else { mono() };
        j.append(
            &c.to_string(),
            0.0,
            egui::TextFormat {
                font_id: FontId::new(size, family),
                color,
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
    }
    j
}

/// Semibold text.
pub(super) fn sb(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).family(semibold())
}

/// Letter spacing of the display face at `size`: the design tightens headings and opens the
/// small brand/button titles.
pub(super) fn display_tracking(size: f32) -> f32 {
    if size >= 26.0 { -0.028 * size } else { 0.0 }
}

/// Title text (Anybody ExtraBold).
pub(super) fn dt(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into())
        .size(size)
        .family(display())
        .extra_letter_spacing(display_tracking(size))
}

pub(super) fn muted(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text.into()).size(size).color(mut_())
}

pub(super) fn icon(glyph: &str, size: f32, color: Color32) -> RichText {
    RichText::new(glyph).family(icons()).size(size).color(color)
}

pub(super) fn style(ctx: &egui::Context) {
    let mut v = base_visuals();
    v.panel_fill = bg();
    v.window_fill = surface();
    v.window_stroke = Stroke::new(BORDER_WIDTH, border());
    v.extreme_bg_color = input();
    v.faint_bg_color = surface_2();
    v.override_text_color = Some(text());
    v.selection.bg_fill = selection();
    v.selection.stroke = Stroke::new(BORDER_WIDTH, accent());
    v.slider_trailing_fill = true;
    v.widgets.inactive.bg_fill = surface_2();
    v.widgets.inactive.weak_bg_fill = surface_2();
    v.widgets.inactive.bg_stroke = Stroke::new(BORDER_WIDTH, border());
    v.widgets.hovered.bg_fill = s3();
    v.widgets.hovered.weak_bg_fill = s3();
    v.widgets.hovered.bg_stroke = Stroke::new(BORDER_WIDTH, line_hi());
    v.widgets.active.bg_fill = s3();
    v.widgets.active.weak_bg_fill = s3();
    v.widgets.active.bg_stroke = Stroke::new(BORDER_WIDTH, accent());
    v.widgets.open.bg_fill = surface_2();
    v.widgets.open.weak_bg_fill = surface_2();
    v.widgets.noninteractive.bg_stroke = Stroke::new(BORDER_WIDTH, border());
    v.hyperlink_color = info();
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
        &mut v.widgets.noninteractive,
    ] {
        w.corner_radius = CornerRadius::same(CORNER_RADIUS);
    }
    v.menu_corner_radius = CornerRadius::same(CORNER_RADIUS);
    v.window_corner_radius = CornerRadius::same(CORNER_RADIUS);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        use egui::TextStyle::*;
        s.spacing.item_spacing = Vec2::new(10.0, 10.0);
        s.spacing.button_padding = Vec2::new(12.0, 7.0);
        s.spacing.interact_size.y = 34.0;
        s.spacing.slider_width = 140.0;
        s.text_styles = [
            (Small, FontId::new(12.0, body())),
            (Body, FontId::new(14.0, body())),
            (Button, FontId::new(13.0, mono())),
            (Heading, FontId::new(26.0, display())),
            (Monospace, FontId::new(13.0, mono())),
        ]
        .into();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels_contain_opaque(rgba: &[u8], rgb: [u8; 3]) -> bool {
        rgba.as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] == 255 && p[0] == rgb[0] && p[1] == rgb[1] && p[2] == rgb[2])
    }

    #[test]
    fn icon_ico_tem_cabecalho_e_resolucoes_esperadas() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icon.ico");
        let ico = std::fs::read(path).expect("assets/icon.ico deve existir");
        assert!(ico.len() >= 6, "cabeçalho ICONDIR truncado");
        assert_eq!(u16::from_le_bytes([ico[0], ico[1]]), 0);
        assert_eq!(u16::from_le_bytes([ico[2], ico[3]]), 1);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert_eq!(count, 5, "esperadas as 5 resoluções do ícone oficial");
        assert!(ico.len() >= 6 + count * 16, "tabela ICONDIR truncada");

        let mut dims = Vec::new();
        for i in 0..count {
            let base = 6 + i * 16;
            let w = if ico[base] == 0 {
                256
            } else {
                ico[base] as usize
            };
            let h = if ico[base + 1] == 0 {
                256
            } else {
                ico[base + 1] as usize
            };
            assert_eq!(w, h, "entrada {i} não é quadrada");
            assert_eq!(ico[base + 2], 0, "entrada {i} com paleta inesperada");
            assert_eq!(ico[base + 3], 0, "entrada {i} com reservado não zero");
            assert_eq!(
                u16::from_le_bytes([ico[base + 4], ico[base + 5]]),
                1,
                "entrada {i} com planes inválido"
            );
            assert_eq!(
                u16::from_le_bytes([ico[base + 6], ico[base + 7]]),
                32,
                "entrada {i} deve ser RGBA de 32 bits"
            );
            let size = u32::from_le_bytes(ico[base + 8..base + 12].try_into().unwrap()) as usize;
            let offset = u32::from_le_bytes(ico[base + 12..base + 16].try_into().unwrap()) as usize;
            assert!(size > 0, "entrada {i} vazia");
            assert!(offset >= 6 + count * 16, "entrada {i} sobrepõe o cabeçalho");
            assert!(offset + size <= ico.len(), "entrada {i} fora do arquivo");

            let data = &ico[offset..offset + size];
            let is_png = data.starts_with(&[0x89, b'P', b'N', b'G']);
            if !is_png {
                assert!(data.len() >= 40, "DIB da entrada {i} truncado");
                assert_eq!(
                    u32::from_le_bytes(data[0..4].try_into().unwrap()),
                    40,
                    "BITMAPINFOHEADER inválido na entrada {i}"
                );
                assert_eq!(
                    i32::from_le_bytes(data[4..8].try_into().unwrap()) as usize,
                    w,
                    "largura do DIB diverge na entrada {i}"
                );
                assert_eq!(
                    i32::from_le_bytes(data[8..12].try_into().unwrap()) as usize,
                    h * 2,
                    "altura do DIB deve incluir a máscara AND na entrada {i}"
                );
                assert_eq!(
                    u16::from_le_bytes(data[14..16].try_into().unwrap()),
                    32,
                    "bit count do DIB diverge na entrada {i}"
                );
            }
            dims.push(w);
        }
        dims.sort_unstable();
        assert_eq!(dims, vec![16, 32, 48, 64, 256]);
    }

    #[test]
    fn window_icon_tem_64x64_rgba_neon_arena_nao_vazio() {
        let icon = window_icon();
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        assert!(icon.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0));
        assert!(pixels_contain_opaque(&icon.rgba, [0x0A, 0x0A, 0x10]));
        assert!(pixels_contain_opaque(&icon.rgba, [0xC6, 0xFF, 0x1A]));
        assert_eq!(
            icon.rgba[3], 0,
            "canto superior esquerdo deve ser chanfrado"
        );
    }

    #[test]
    fn tray_icon_ao_vivo_usa_variante_magenta() {
        let idle = tray_icon_rgba(false);
        let live = tray_icon_rgba(true);
        assert_eq!(idle.len(), 32 * 32 * 4);
        assert_eq!(live.len(), 32 * 32 * 4);
        assert!(pixels_contain_opaque(&idle, [0x0A, 0x0A, 0x10]));
        assert!(pixels_contain_opaque(&idle, [0xC6, 0xFF, 0x1A]));
        assert!(!pixels_contain_opaque(&idle, [0xFF, 0x2E, 0x88]));
        assert!(pixels_contain_opaque(&live, [0x0A, 0x0A, 0x10]));
        assert!(pixels_contain_opaque(&live, [0xFF, 0x2E, 0x88]));
        assert!(!pixels_contain_opaque(&live, [0xC6, 0xFF, 0x1A]));
        assert_ne!(idle, live);
        assert_eq!(live[3], 0, "canto superior esquerdo deve ser chanfrado");
    }
}
