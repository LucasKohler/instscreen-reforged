//! "Transmitir" tab: ready view (source, audio, quality, capture) and live control room.

use eframe::egui::{
    self, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Stroke, pos2, vec2,
};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;

use super::theme::*;
use super::widgets::*;
use super::{App, Sample, Tela};
use crate::capture::Source;
use crate::config::{AudioAppMode, AudioChoice, SourceChoice};
use crate::encoder::{EncoderState, Layer};
use crate::pipeline::Preset;
use crate::rtc::PeerInfo;
use crate::stats::Snapshot;

/// Why "ENTRAR AO VIVO" is unavailable on 1.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BloqueioInicio {
    SemFonte,
    FonteIndisponivel,
    AbaVazia(FonteAba),
    SalaCheia,
}

impl BloqueioInicio {
    fn mensagem(self) -> &'static str {
        match self {
            Self::SemFonte => "Escolha uma tela, janela ou webcam para entrar ao vivo.",
            Self::FonteIndisponivel => "A fonte escolhida não está disponível. Escolha outra.",
            Self::AbaVazia(FonteAba::Janelas) => {
                "A aba JANELAS está vazia. Escolha uma tela na aba TELAS ou abra uma janela."
            }
            Self::AbaVazia(FonteAba::Telas) => {
                "A aba TELAS está vazia. Escolha uma janela na aba JANELAS ou conecte uma tela."
            }
            Self::AbaVazia(FonteAba::Webcam) => {
                "A aba de webcam está vazia. Escolha uma fonte para entrar ao vivo."
            }
            Self::SalaCheia => "Sala cheia: 4 pessoas já estão transmitindo",
        }
    }
}

/// 1.3 CAM indicator: derived from the session's real sender tracks
/// `(screen, webcam)` so screen-only live never claims a camera.
fn indicador_cam_ui(ui: &mut egui::Ui, sender_tracks: (bool, bool)) {
    if !sender_tracks.1 {
        return;
    }
    let resp = egui::Frame::new()
        .fill(live())
        .corner_radius(3)
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.label(rich("CAM ON", 11.5, Color32::WHITE));
        })
        .response;
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, "CAM ON"));
}

/// Empty-screen placeholder: no screen chosen while the webcam is off.
fn sem_tela() -> SourceChoice {
    SourceChoice::Window(String::new())
}

fn espelho_uv() -> Rect {
    Rect::from_min_max(egui::pos2(1.0, 0.0), egui::pos2(0.0, 1.0))
}

fn preview_texture_id(
    ctx: &egui::Context,
    cache: &mut Option<(u64, egui::TextureHandle)>,
    nome: &str,
    frame: &crate::webcam::PreviewFrame,
) -> egui::TextureId {
    if let Some((seq, tex)) = cache.as_ref()
        && *seq == frame.seq
    {
        return tex.id();
    }
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [frame.width as usize, frame.height as usize],
        &frame.rgba,
    );
    // Same texture for every frame: a new one per frame reallocates GPU memory at camera rate.
    if let Some((seq, tex)) = cache.as_mut() {
        tex.set(image, egui::TextureOptions::LINEAR);
        *seq = frame.seq;
        return tex.id();
    }
    let tex = ctx.load_texture(nome, image, egui::TextureOptions::LINEAR);
    let id = tex.id();
    *cache = Some((frame.seq, tex));
    id
}

fn pintar_quadro_espelhado(
    ui: &egui::Ui,
    tex: egui::TextureId,
    rect: Rect,
    frame: &crate::webcam::PreviewFrame,
) {
    let fit = crate::video::fit(rect, frame.width, frame.height);
    ui.painter().image(tex, fit, espelho_uv(), Color32::WHITE);
}

fn pintar_quadro_espelhado_chanfrado(
    painter: &egui::Painter,
    tex: egui::TextureId,
    rect: Rect,
    frame: &crate::webcam::PreviewFrame,
    cut: f32,
) {
    let fit = crate::video::fit(rect, frame.width, frame.height);
    let pts = chamfer_polygon(rect, cut);
    let mut mesh = egui::Mesh::with_texture(tex);
    for p in &pts {
        let u = 1.0 - ((p.x - fit.left()) / fit.width().max(1.0)).clamp(0.0, 1.0);
        let v = ((p.y - fit.top()) / fit.height().max(1.0)).clamp(0.0, 1.0);
        mesh.vertices.push(egui::epaint::Vertex {
            pos: *p,
            uv: pos2(u, v),
            color: Color32::WHITE,
        });
    }
    for i in 1..pts.len() - 1 {
        mesh.add_triangle(0, i as u32, (i + 1) as u32);
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn pintar_corte_chanfrado(painter: &egui::Painter, rect: Rect, cut: f32, color: Color32) {
    let c = cut.min(rect.width() * 0.5).min(rect.height() * 0.5);
    painter.add(egui::Shape::convex_polygon(
        vec![
            rect.left_top(),
            pos2(rect.left() + c, rect.top()),
            pos2(rect.left(), rect.top() + c),
        ],
        color,
        Stroke::NONE,
    ));
    painter.add(egui::Shape::convex_polygon(
        vec![
            rect.right_bottom(),
            pos2(rect.right() - c, rect.bottom()),
            pos2(rect.right(), rect.bottom() - c),
        ],
        color,
        Stroke::NONE,
    ));
}

fn paint_tactical_bg(ui: &egui::Ui, center: egui::Vec2, color: Color32, intensity: f32) {
    let rect = ui.max_rect();
    paint_tactical_grid(ui.painter(), rect);
    paint_ambient_pool(ui.painter(), rect, center, color, intensity);
}

/// Glassmorphic HUD pill with a dot and a single exact text Shape.
fn glass_pill(ui: &egui::Ui, left_top: egui::Pos2, label: &str, dot: Color32) -> Rect {
    let rect = glass_label(ui, left_top, label, 12.0);
    ui.painter()
        .circle_filled(pos2(rect.left() + 14.0, rect.center().y), 3.5, dot);
    rect
}

/// Same pill with an icon instead of the dot.
#[allow(dead_code)]
fn glass_text(
    ui: &egui::Ui,
    left_top: egui::Pos2,
    glyph: &str,
    text: &str,
    color: Color32,
) -> Rect {
    let rect = glass_label(ui, left_top, text, 18.0);
    ui.painter().text(
        pos2(rect.left() + 18.0, rect.center().y),
        Align2::CENTER_CENTER,
        glyph,
        FontId::new(15.0, icons()),
        color,
    );
    rect
}

fn glass_label(ui: &egui::Ui, left_top: egui::Pos2, label: &str, mark: f32) -> Rect {
    let p = ui.painter();
    let galley = p.layout_no_wrap(label.to_string(), FontId::new(11.0, mono()), text());
    let rect = Rect::from_min_size(left_top, vec2(galley.size().x + mark + 24.0, 28.0));
    p.rect(
        rect,
        CORNER_RADIUS,
        glass_hud_fill(),
        Stroke::new(1.0, border()),
        egui::StrokeKind::Inside,
    );
    p.galley(
        pos2(
            rect.left() + mark + 12.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        text(),
    );
    rect
}

#[allow(dead_code)]
fn corner_badge(
    ui: &egui::Ui,
    left_top: egui::Pos2,
    text: &str,
    fill: Color32,
    color: Color32,
) -> Rect {
    let painter = ui.painter();
    let galley = painter.layout_no_wrap(text.to_string(), FontId::new(10.0, display()), color);
    let rect = Rect::from_min_size(left_top, galley.size() + vec2(12.0, 6.0));
    painter.rect_filled(rect, 3.0, fill);
    painter.galley(rect.min + vec2(6.0, 3.0), galley, color);
    rect
}

#[allow(dead_code)]
fn chamfer_avatar(ui: &mut egui::Ui, name: &str, size: f32) -> Rect {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let color = avatar_color(name);
    chamfer_panel(
        ui.painter(),
        rect,
        (size * 0.22).clamp(4.0, CHAMFER_SM),
        color.gamma_multiply(0.18),
        Stroke::new(1.0, color.gamma_multiply(0.65)),
        false,
        None,
    );
    let initials: String = name
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        initials,
        FontId::new(size * 0.34, display()),
        color,
    );
    rect
}

/// Cyan action button with an icon + exact label Shape (Stitch invite/copy).
fn cyan_button(
    ui: &mut egui::Ui,
    glyph: Option<&'static str>,
    label: &str,
    height: f32,
    full_width: bool,
) -> egui::Response {
    let width = if full_width {
        ui.available_width().max(120.0)
    } else {
        132.0
    };
    let tone = HudTone::cyan();
    hud_button(ui, glyph.unwrap_or_default(), label, height, width, tone)
}

/// Read-only box with the room link, cut with "…" when it does not fit.
pub(super) fn link_field(ui: &mut egui::Ui, link: &str, width: f32, height: f32) {
    let (field, resp) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let p = ui.painter();
    p.rect(
        field,
        CORNER_RADIUS,
        bg(),
        Stroke::new(1.0, line()),
        egui::StrokeKind::Inside,
    );
    let mut job = egui::text::LayoutJob::simple_singleline(
        link.to_string(),
        FontId::new(14.0, mono()),
        text(),
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width((width - 60.0).max(40.0));
    let galley = p.layout_job(job);
    p.galley(
        pos2(
            field.left() + 16.0,
            field.center().y - galley.size().y / 2.0,
        ),
        galley,
        text(),
    );
    p.text(
        pos2(field.right() - 24.0, field.center().y),
        Align2::CENTER_CENTER,
        "\u{E71B}",
        FontId::new(16.0, icons()),
        dim(),
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, link));
}

fn transmitir_cta(ui: &mut egui::Ui) -> egui::Response {
    let size = fluid(ui.ctx(), 20.0, 24.0);
    let p = ui.painter();
    let label = title_galley(p, "TRANSMITIR", size, 0.018, ink());
    let hint = p.layout_no_wrap("[ENTER]".into(), FontId::new(11.0, mono()), ink());
    let glyph = p.layout_no_wrap("\u{E93E}".into(), FontId::new(size + 4.0, icons()), ink());
    let gap = 16.0;
    let pill_size = hint.size() + vec2(16.0, 10.0);
    let content_w = glyph.size().x + gap + label.size().x + gap + pill_size.x;
    let pad = fluid(ui.ctx(), 40.0, 56.0);
    let (rect, resp) = ui.allocate_exact_size(
        vec2(content_w + pad * 2.0, fluid(ui.ctx(), 58.0, 68.0)),
        Sense::click(),
    );
    let hot = resp.hovered() || resp.is_pointer_button_down_on();
    ChamferFrame::new(if hot { accent_hi() } else { accent() })
        .stroke(Stroke::NONE)
        .cut(CHAMFER_LG)
        .glow(accent())
        .paint(ui, rect);
    let p = ui.painter();
    let cy = rect.center().y;
    let mut x = rect.left() + pad;
    let glyph_w = glyph.size().x;
    p.galley(pos2(x, cy - glyph.size().y / 2.0), glyph, ink());
    x += glyph_w + gap;
    let label_w = label.size().x;
    p.galley(pos2(x, cy - label.size().y / 2.0), label, ink());
    x += label_w + gap;
    let pill = Rect::from_min_size(pos2(x, cy - pill_size.y / 2.0), pill_size);
    p.rect(
        pill,
        3.0,
        Color32::from_rgba_unmultiplied(10, 10, 16, 38),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(10, 10, 16, 90)),
        egui::StrokeKind::Inside,
    );
    p.galley(pill.min + vec2(8.0, 5.0), hint, ink());
    if resp.has_focus() {
        p.rect_stroke(
            rect.expand(4.0),
            CORNER_RADIUS,
            Stroke::new(1.5, accent_hi()),
            egui::StrokeKind::Inside,
        );
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "TRANSMITIR [ENTER]"));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A column of fixed width at `min`; content wider than it never pushes the next one. Returns
/// the bottom of what was added.
fn coluna(ui: &mut egui::Ui, min: egui::Pos2, w: f32, add: impl FnOnce(&mut egui::Ui)) -> f32 {
    let area = Rect::from_min_size(min, vec2(w, ui.available_height()));
    let mut col = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(area)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    col.set_width(w);
    add(&mut col);
    col.min_rect().bottom()
}

fn grade_fontes(ui: &mut egui::Ui, cards: &[CartaoFonte], max_cols: usize) -> Option<SourceChoice> {
    let gap = 14.0;
    let w = ui.available_width().max(200.0);
    let cols = if max_cols >= 3 && w >= 620.0 {
        3
    } else if w >= 420.0 {
        2.min(max_cols)
    } else {
        1
    };
    let card_w = ((w - gap * (cols - 1) as f32) / cols as f32).max(160.0);
    let mut pick = None;
    for (row_idx, row) in cards.chunks(cols).enumerate() {
        if row_idx > 0 {
            ui.add_space(gap);
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for card in row {
                if cartao_fonte_widget(ui, card, card_w).clicked() {
                    pick = Some(card.choice.clone());
                }
            }
        });
    }
    pick
}

fn simulcast_telemetria(preset: Preset) -> String {
    let alta = format!("{}P{}", preset.height, preset.fps);
    if preset.height > 720 || preset.fps > 30 {
        format!("{alta} · SIMULCAST 720P30")
    } else {
        format!("{alta} · SEM SIMULCAST")
    }
}

fn tela_selecionada(choice: &SourceChoice) -> Option<&SourceChoice> {
    match choice {
        SourceChoice::Window(t) if t.is_empty() => None,
        SourceChoice::Webcam(_) => None,
        other => Some(other),
    }
}

fn fonte_vazia(choice: &SourceChoice) -> bool {
    matches!(choice, SourceChoice::Window(t) if t.is_empty())
        || matches!(choice, SourceChoice::Webcam(n) if n.is_empty())
}

/// Whether the selected source resolves to a real, startable source.
fn fonte_valida(
    choice: &SourceChoice,
    monitors: &[Source],
    windows: &[Source],
    webcams: &[Source],
) -> bool {
    #[cfg(target_os = "linux")]
    let _ = windows;
    match choice {
        SourceChoice::Monitor(i) => monitors.get(*i).is_some(),
        SourceChoice::Window(t) if t.is_empty() => false,
        #[cfg(target_os = "linux")]
        SourceChoice::Window(_) => true,
        #[cfg(windows)]
        SourceChoice::Window(title) => windows
            .iter()
            .any(|w| matches!(w, Source::Window { title: t, .. } if t == title)),
        SourceChoice::Webcam(name) => !name.is_empty() && !webcams.is_empty(),
    }
}

/// Start gating for 1.2: a full room wins over source problems so the
/// message always names the real blocker.
fn bloqueio_inicio(
    choice: &SourceChoice,
    monitors: &[Source],
    windows: &[Source],
    webcams: &[Source],
    transmissores_ativos: usize,
) -> Option<BloqueioInicio> {
    if transmissores_ativos >= crate::relay::MAX_TRANSMITTER_SLOTS {
        return Some(BloqueioInicio::SalaCheia);
    }
    if fonte_valida(choice, monitors, windows, webcams) {
        return None;
    }
    if fonte_vazia(choice) {
        return Some(BloqueioInicio::SemFonte);
    }
    let tem_opcoes = !monitors.is_empty() || !windows.is_empty() || !webcams.is_empty();
    Some(if tem_opcoes {
        BloqueioInicio::FonteIndisponivel
    } else {
        BloqueioInicio::SemFonte
    })
}

/// A visible source grid that is empty must not start a source selected in the
/// hidden tab. Webcam-only picks are independent of the Telas/Janelas grids.
fn bloqueio_aba_vazia(
    choice: &SourceChoice,
    aba_visivel: FonteAba,
    aba_visivel_vazia: bool,
) -> Option<BloqueioInicio> {
    if !aba_visivel_vazia {
        return None;
    }
    let aba_fonte = match (aba_visivel, choice) {
        (FonteAba::Telas | FonteAba::Janelas, SourceChoice::Monitor(_)) => FonteAba::Telas,
        (FonteAba::Telas | FonteAba::Janelas, SourceChoice::Window(_)) => FonteAba::Janelas,
        _ => return None,
    };
    if fonte_vazia(choice) || aba_fonte == aba_visivel {
        return None;
    }
    Some(BloqueioInicio::AbaVazia(aba_visivel))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FonteAba {
    Telas,
    Janelas,
    Webcam,
}

impl FonteAba {
    fn indice(self) -> usize {
        match self {
            Self::Telas => 0,
            Self::Janelas => 1,
            Self::Webcam => 2,
        }
    }

    fn de_indice(i: usize) -> Self {
        match i {
            1 => Self::Janelas,
            2 => Self::Webcam,
            _ => Self::Telas,
        }
    }
}

const FONTE_ABA_ID: &str = "instscreen-share-source-tab";
const CAM_DISPOSITIVO_ID: &str = "instscreen-share-cam-device";

fn cam_dispositivo_salvo(ui: &egui::Ui) -> Option<String> {
    ui.ctx()
        .data_mut(|d| d.get_temp::<String>(egui::Id::unique(CAM_DISPOSITIVO_ID)))
}

fn salvar_cam_dispositivo(ui: &egui::Ui, nome: &str) {
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::unique(CAM_DISPOSITIVO_ID), nome.to_string()));
}

fn aba_salva(ui: &egui::Ui) -> Option<FonteAba> {
    ui.ctx()
        .data_mut(|d| d.get_temp::<FonteAba>(egui::Id::unique(FONTE_ABA_ID)))
}

fn salvar_aba(ui: &egui::Ui, aba: FonteAba) {
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::unique(FONTE_ABA_ID), aba));
}

enum CartaoThumb {
    Tex(egui::TextureHandle),
    Icon(&'static str),
}

struct CartaoFonte {
    choice: SourceChoice,
    titulo: String,
    detalhe: String,
    thumb: CartaoThumb,
    principal: bool,
    selecionado: bool,
}

/// One selectable source card: thumbnail, one caption line and the lime check when selected.
fn cartao_fonte_widget(ui: &mut egui::Ui, card: &CartaoFonte, largura: f32) -> egui::Response {
    let pad = 12.0;
    let thumb_h = ((largura - pad * 2.0) * 9.0 / 16.0).max(84.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(largura, pad + thumb_h + 40.0), Sense::click());
    let hot = resp.hovered() || resp.has_focus();
    ChamferFrame::new(if card.selecionado { s2() } else { surface() })
        .cut(CHAMFER_MD)
        .stroke(match (card.selecionado, hot) {
            (true, _) => Stroke::new(2.0, accent()),
            (false, true) => Stroke::new(1.0, muted_fg()),
            (false, false) => Stroke::new(1.0, border()),
        })
        .paint(ui, rect);
    let th = Rect::from_min_size(
        rect.min + vec2(pad, pad),
        vec2(rect.width() - pad * 2.0, thumb_h),
    );
    let p = ui.painter();
    p.rect_filled(th, 2.0, screen_bg());
    match &card.thumb {
        CartaoThumb::Tex(tex) => {
            let s = tex.size_vec2();
            let fit = crate::video::fit(th, s.x as u32, s.y as u32);
            egui::Image::new(tex).corner_radius(2.0).paint_at(ui, fit);
        }
        CartaoThumb::Icon(glyph) => {
            p.text(
                th.center(),
                Align2::CENTER_CENTER,
                glyph,
                FontId::new(34.0, icons()),
                dim(),
            );
        }
    }
    let p = ui.painter();
    if card.principal {
        let g = p.layout_no_wrap("PRINCIPAL".into(), FontId::new(10.0, mono()), info());
        let size = g.size() + vec2(16.0, 8.0);
        let badge = Rect::from_min_size(
            egui::pos2(th.left() + 10.0, th.bottom() - 10.0 - size.y),
            size,
        );
        p.rect_filled(badge, 2.0, glass_hud_fill());
        p.galley(badge.min + vec2(8.0, 4.0), g, info());
    }
    if card.selecionado {
        let check = Rect::from_min_size(
            egui::pos2(th.right() - 40.0, th.top() + 10.0),
            vec2(30.0, 28.0),
        );
        chamfer_panel(p, check, CHAMFER_SM, accent(), Stroke::NONE, false, None);
        p.text(
            check.center(),
            Align2::CENTER_CENTER,
            "\u{E73E}",
            FontId::new(19.0, icons()),
            ink(),
        );
    }
    let color = if card.selecionado { accent() } else { text() };
    let caption = if card.detalhe.is_empty() {
        card.titulo.to_uppercase()
    } else {
        format!("{} · {}", card.titulo, card.detalhe).to_uppercase()
    };
    let mut job =
        egui::text::LayoutJob::simple_singleline(caption, FontId::new(12.5, mono()), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(th.width());
    let g = p.layout_job(job);
    p.galley(
        egui::pos2(
            th.left() + 2.0,
            (th.bottom() + rect.bottom()) * 0.5 - g.size().y * 0.5,
        ),
        g,
        color,
    );
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::RadioButton,
            true,
            card.selecionado,
            &card.titulo,
        )
    });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Amber warning card (software fallback, full room, invalid source).
fn banner_aviso(ui: &mut egui::Ui, texto: &str) {
    egui::Frame::new()
        .fill(Color32::from_rgb(0x2A, 0x20, 0x0E))
        .stroke(Stroke::new(1.0, warn()))
        .corner_radius(4)
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(icon(I_WARN, 15.0, warn()));
                ui.add(egui::Label::new(RichText::new(texto).size(12.5).color(warn())).wrap());
            });
        });
}

fn preset_camada_label(preset: Preset) -> String {
    let alta = format!("{}P{}", preset.height, preset.fps);
    if preset.height > 720 || preset.fps > 30 {
        format!("{alta} · CAMADA BAIXA 720P30")
    } else {
        alta
    }
}

fn qualidade_do_encoder(state: &EncoderState) -> String {
    state
        .usable_info()
        .map(|l| format!("{}p{}", l.height, l.fps))
        .unwrap_or_else(|| "—".into())
}

fn aviso_software_previsao(warning: Option<&str>) -> Option<String> {
    warning.map(|w| format!("Seu PC vai transmitir em 720p30 · {w}"))
}

fn aviso_software_live(warning: &str, qualidade: &str) -> String {
    format!(
        "Seu PC está transmitindo em {} · {warning}",
        qualidade.to_lowercase()
    )
}

fn audio_caption(audio: &AudioChoice, webcam_only: bool, discord: bool) -> String {
    if webcam_only || matches!(audio, AudioChoice::Off) {
        return "SEM ÁUDIO".into();
    }
    match audio {
        AudioChoice::App(a) => format!("ÁUDIO SÓ DE {}", a.to_uppercase()),
        AudioChoice::Apps(list) if !list.is_empty() => {
            format!("ÁUDIO SÓ DE {}", list.join(", ").to_uppercase())
        }
        AudioChoice::Apps(_) => "SEM ÁUDIO ESCOLHIDO".into(),
        AudioChoice::Auto | AudioChoice::System => {
            if discord {
                "ÁUDIO DO PC LIGADO · SEM DISCORD".into()
            } else {
                "ÁUDIO DO PC LIGADO".into()
            }
        }
        AudioChoice::Off => "SEM ÁUDIO".into(),
    }
}

fn legenda_fonte_audio(
    title: &str,
    audio: &AudioChoice,
    webcam_only: bool,
    discord: bool,
) -> String {
    format!(
        "{} · {}",
        title.to_uppercase(),
        audio_caption(audio, webcam_only, discord)
    )
}

/// Connectivity shown on 1.1: derived from real broker state, never from
/// the fixed invite existing (a ready link does not prove signaling is up).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EstadoRede {
    Ok,
    Conectando,
    SemConexao,
}

impl EstadoRede {
    fn da_sinalizacao(status: Option<(usize, usize)>) -> Self {
        match status {
            Some((conectados, _)) if conectados > 0 => Self::Ok,
            Some((_, total)) if total > 0 => Self::Conectando,
            _ => Self::SemConexao,
        }
    }

    fn rotulo(self) -> &'static str {
        match self {
            Self::Ok => "REDE OK",
            Self::Conectando => "REDE CONECTANDO",
            Self::SemConexao => "SEM CONEXÃO",
        }
    }

    fn badge(self, convite_pronto: bool) -> BadgeState {
        if !convite_pronto {
            BadgeState::Waiting
        } else {
            match self {
                Self::Ok => BadgeState::Online,
                Self::Conectando => BadgeState::Connecting,
                Self::SemConexao => BadgeState::Offline,
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct HudValores {
    taxa: String,
    bitrate: String,
    encode_p99: String,
    rede: String,
}

fn hud_valores(snap: &Snapshot, peers: &[PeerInfo]) -> HudValores {
    let conectados: Vec<&PeerInfo> = peers.iter().filter(|p| p.connected).collect();
    let rede = if conectados.is_empty() {
        "SEM PAR"
    } else if conectados
        .iter()
        .all(|p| p.route.to_lowercase().contains("local"))
    {
        "REDE LOCAL"
    } else if conectados.iter().any(|p| !p.route.trim().is_empty()) {
        "P2P DIRETO"
    } else {
        "INDISPONÍVEL"
    };
    HudValores {
        taxa: format!("{:.0} FPS", snap.fps_encoded),
        bitrate: format!("{:.1} Mbps ↑", snap.kbps / 1000.0),
        encode_p99: format!("~{:.0} ms", snap.encode_p99),
        rede: rede.into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CamadaPeer {
    Alta,
    Baixa,
    Desconhecida,
}

#[derive(Debug, PartialEq, Eq)]
struct PeerLinha {
    nome: String,
    camada: String,
    camada_tipo: Option<CamadaPeer>,
    fraca: bool,
    rtt: String,
    conectado: bool,
}

/// Resolution/fps label from the sender's live encoder metadata for that
/// layer. Without metadata the tag is named as-is; an absent or unknown tag
/// is reported unavailable, never guessed as a resolution.
fn camada_label(layer: Option<&str>, encoder: &EncoderState) -> (String, CamadaPeer) {
    let (nome, tipo, alvo) = match layer {
        Some("alta") => ("ALTA", CamadaPeer::Alta, Layer::High),
        Some("baixa") => ("BAIXA", CamadaPeer::Baixa, Layer::Low),
        _ => return ("INDISPONÍVEL".into(), CamadaPeer::Desconhecida),
    };
    match encoder.layer_info(alvo) {
        Some(info) => (format!("{}P{}", info.height, info.fps), tipo),
        None => (nome.into(), tipo),
    }
}

fn peer_linha(p: &PeerInfo, encoder: &EncoderState, target_kbps: u32) -> PeerLinha {
    let rtt = p
        .rtt_ms
        .map(|r| format!("{r} ms"))
        .unwrap_or_else(|| "–".into());
    if !p.connected {
        return PeerLinha {
            nome: p.name.clone(),
            camada: "CONECTANDO".into(),
            camada_tipo: None,
            fraca: false,
            rtt,
            conectado: false,
        };
    }
    let (camada, camada_tipo) = camada_label(p.layer.as_deref(), encoder);
    let fraca = match camada_tipo {
        CamadaPeer::Baixa => true,
        CamadaPeer::Alta => {
            let teto_kbps = encoder
                .layer_info(Layer::High)
                .map(|i| {
                    let nominal = if i.nominal_bitrate > 0 {
                        i.nominal_bitrate
                    } else {
                        i.bitrate
                    };
                    nominal / 1000
                })
                .unwrap_or(target_kbps.max(1));
            p.bwe_kbps
                .is_some_and(|b| b < teto_kbps.saturating_add(200))
        }
        CamadaPeer::Desconhecida => false,
    };
    PeerLinha {
        nome: p.name.clone(),
        camada,
        camada_tipo: Some(camada_tipo),
        fraca,
        rtt,
        conectado: true,
    }
}

fn assistindo_contagem(peers: &[PeerInfo]) -> usize {
    peers.iter().filter(|p| p.connected).count()
}

fn pendentes_contagem(peers: &[PeerInfo]) -> usize {
    peers.iter().filter(|p| !p.connected).count()
}

/// Unique names waiting for admission: only real hub knocks. Admitted peers
/// still negotiating are shown as CONECTANDO in the viewer list, not here.
fn nomes_pendentes_sala(_peers: &[PeerInfo], hub_pending: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for nome in hub_pending.iter().cloned() {
        if !nome.trim().is_empty() && !out.iter().any(|n| n.eq_ignore_ascii_case(&nome)) {
            out.push(nome);
        }
    }
    out
}

/// Seal label: pending count only for a private room while its window is closed.
fn sala_badge_text(private: bool, pendentes: usize, janela_aberta: bool) -> String {
    let base = sala_tipo_label(private);
    if private && !janela_aberta && pendentes > 0 {
        format!(
            "{base} · {pendentes} PENDENTE{}",
            if pendentes == 1 { "" } else { "S" }
        )
    } else {
        base.into()
    }
}

fn cor_qualidade_peer(tipo: Option<CamadaPeer>) -> Color32 {
    match tipo {
        Some(CamadaPeer::Alta) => accent(),
        Some(CamadaPeer::Baixa) => info(),
        Some(CamadaPeer::Desconhecida) => warn(),
        None => muted_fg(),
    }
}

fn legenda_com_qualidade(base: &str, qual: &str) -> String {
    let q = qual.trim();
    if q.is_empty() || q == "—" || base.to_lowercase().ends_with(&q.to_lowercase()) {
        base.to_string()
    } else {
        format!("{base} · {}", q.to_uppercase())
    }
}

fn legenda_webcam(qual: Option<&str>) -> String {
    match qual.map(str::trim) {
        Some(q) if !q.is_empty() && q != "—" => format!("VOCÊ · CAM · {}", q.to_uppercase()),
        _ => "VOCÊ · CAM".into(),
    }
}

fn qualidade_webcam_sessao(
    s: &crate::session::Session,
    tem_tela: bool,
    qual_sessao: &str,
) -> Option<String> {
    let state = if tem_tela {
        s.webcam_encoder_state()
    } else {
        Some(s.encoder_state())
    };
    state
        .and_then(|st| st.usable_info().map(|l| format!("{}p{}", l.height, l.fps)))
        .or_else(|| (!tem_tela && qual_sessao != "—").then(|| qual_sessao.to_string()))
}

fn com_alfa(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

fn vidro_vivo() -> Color32 {
    com_alfa(bg(), 199)
}

/// Live preview overlays (tag and webcam caption) use body text color; only the dots carry color.
fn cor_texto_vidro_vivo() -> Color32 {
    text()
}

fn sinalizacao_texto(relay: Option<(usize, usize)>) -> Option<String> {
    match relay {
        Some((c, _)) if c > 0 => None,
        Some((_, n)) => Some(format!("Sinalização: conectando (0/{n})")),
        None => Some("Sinalização pela internet desativada".into()),
    }
}

fn assistindo_titulo(peers: &[PeerInfo]) -> String {
    format!("ASSISTINDO ({})", assistindo_contagem(peers))
}

fn assistindo_nota(private: bool, peers: &[PeerInfo]) -> String {
    let pend = pendentes_contagem(peers);
    let sala = sala_tipo_label(private);
    if pend == 0 {
        sala.into()
    } else {
        format!(
            "{sala} · {pend} PENDENTE{}",
            if pend == 1 { "" } else { "S" }
        )
    }
}

fn sala_tipo_label(private: bool) -> &'static str {
    if private {
        "SALA PRIVADA"
    } else {
        "SALA PÚBLICA"
    }
}

fn peer_row(
    ui: &mut egui::Ui,
    p: &PeerInfo,
    encoder: &EncoderState,
    target_kbps: u32,
    kick_id: &mut Option<u64>,
) {
    let linha = peer_linha(p, encoder, target_kbps);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        avatar(ui, &p.name, 32.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.add(egui::Label::new(sb(&linha.nome, 13.5)).truncate());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let cor = match linha.camada_tipo {
                    Some(CamadaPeer::Baixa) => info(),
                    Some(CamadaPeer::Alta) => accent(),
                    Some(CamadaPeer::Desconhecida) => warn(),
                    None => muted_fg(),
                };
                ui.label(
                    RichText::new(&linha.camada)
                        .font(FontId::new(10.5, mono()))
                        .color(cor),
                );
                if linha.fraca {
                    ui.label(RichText::new("PC mais fraco").size(10.5).color(warn()));
                }
            });
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if ui
                .add(
                    egui::Button::new(icon("\u{E711}", 12.0, mut_()))
                        .frame(false)
                        .min_size(vec2(28.0, 28.0)),
                )
                .on_hover_text(format!("Expulsar {}", p.name))
                .clicked()
            {
                *kick_id = Some(p.id);
            }
            signal_bars(ui, signal_level(p.connected, p.rtt_ms, p.loss_pct)).on_hover_text(
                format!(
                    "RTT {} · perda {}",
                    p.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("–".into()),
                    p.loss_pct.map(|l| format!("{l:.1}%")).unwrap_or("–".into())
                ),
            );
            ui.label(
                RichText::new(&linha.rtt)
                    .font(FontId::new(11.5, mono()))
                    .color(muted_fg()),
            );
        });
    });
    ui.add_space(8.0);
}

fn peer_row_refinado(
    ui: &mut egui::Ui,
    p: &PeerInfo,
    encoder: &EncoderState,
    target_kbps: u32,
    kick_id: &mut Option<u64>,
) -> egui::Response {
    let linha = peer_linha(p, encoder, target_kbps);
    let cor = cor_qualidade_peer(linha.camada_tipo);
    let (rect, row_resp) = ui.allocate_exact_size(
        vec2(ui.available_width(), LIVE_VIEWER_ROW_HEIGHT),
        Sense::hover(),
    );
    let pnt = ui.painter();
    pnt.rect(
        rect,
        CORNER_RADIUS,
        s2(),
        Stroke::new(1.0, line()),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink2(vec2(14.0, 14.0));
    let avatar = Rect::from_min_size(
        pos2(inner.left(), inner.center().y - 20.0),
        vec2(40.0, 40.0),
    );
    paint_live_avatar(pnt, avatar, &linha.nome, cor);
    let text_x = avatar.right() + 12.0;
    let selo_texto = linha.camada.to_uppercase();
    let selo_g = pnt.layout_no_wrap(selo_texto, FontId::new(11.0, mono()), cor);
    let selo_w = (selo_g.size().x + 16.0).max(24.0);
    let sinal = Rect::from_min_size(
        pos2(inner.right() - 22.0, inner.center().y - 7.0),
        vec2(22.0, 14.0),
    );
    let selo = Rect::from_min_size(
        pos2(sinal.left() - 10.0 - selo_w, inner.center().y - 9.5),
        vec2(selo_w, 19.0),
    );
    let expulsar = Rect::from_min_size(
        pos2(selo.left() - 6.0 - 20.0, inner.center().y - 10.0),
        vec2(20.0, 20.0),
    );
    let id_base = (p.id, rect.top().round() as i32, rect.left().round() as i32);
    let sinal_resp = ui
        .interact(
            sinal,
            ui.make_persistent_id(("live-sinal", id_base)),
            Sense::hover(),
        )
        .on_hover_text(format!(
            "RTT {} · perda {}",
            linha.rtt,
            p.loss_pct.map(|l| format!("{l:.1}%")).unwrap_or("–".into())
        ));
    let nivel = signal_level_vivo(p.connected, p.rtt_ms, p.loss_pct);
    paint_signal_bars_vivo(pnt, sinal, nivel, cor);
    pnt.rect(
        selo,
        CORNER_RADIUS,
        com_alfa(cor, 38),
        Stroke::new(1.0, com_alfa(cor, 102)),
        egui::StrokeKind::Inside,
    );
    pnt.galley(
        pos2(selo.left() + 8.0, selo.center().y - selo_g.size().y * 0.5),
        selo_g,
        cor,
    );
    let _ = sinal_resp;
    let kick_resp = ui.interact(
        expulsar,
        ui.make_persistent_id(("live-expulsar", id_base)),
        Sense::click(),
    );
    let kick_visivel = row_resp.hovered() || kick_resp.hovered() || kick_resp.has_focus();
    if kick_visivel {
        if kick_resp.hovered() {
            pnt.rect_filled(expulsar, CORNER_RADIUS, surface_hover());
        }
        pnt.text(
            expulsar.center(),
            Align2::CENTER_CENTER,
            "\u{E711}",
            FontId::new(14.0, icons()),
            if kick_resp.hovered() || kick_resp.has_focus() {
                text()
            } else {
                mut_()
            },
        );
        if kick_resp.has_focus() {
            pnt.rect_stroke(
                expulsar.expand(2.0),
                6.0,
                Stroke::new(2.0, accent_hi()),
                egui::StrokeKind::Inside,
            );
        }
    }
    let kick_resp = kick_resp
        .on_hover_text(format!("Expulsar {}", p.name))
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if kick_resp.clicked() {
        *kick_id = Some(p.id);
    }
    kick_resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Expulsar {}", p.name))
    });
    let text_room = (expulsar.left() - 6.0 - text_x).max(40.0);
    let mut name_job = egui::text::LayoutJob::simple_singleline(
        linha.nome.clone(),
        FontId::new(15.0, body()),
        text(),
    );
    name_job.wrap = egui::text::TextWrapping::truncate_at_width(text_room);
    let name_g = pnt.layout_job(name_job);
    let name_h = name_g.size().y;
    let (sub, sub_font) = if !linha.conectado {
        (
            format!("Conectando · {}", linha.rtt),
            FontId::new(11.0, mono()),
        )
    } else if linha.fraca {
        (
            format!("PC mais fraco · {}", linha.rtt),
            FontId::new(13.0, body()),
        )
    } else {
        (linha.rtt.clone(), FontId::new(11.0, mono()))
    };
    let mut sub_job = egui::text::LayoutJob::simple_singleline(sub, sub_font, muted_fg());
    sub_job.wrap = egui::text::TextWrapping::truncate_at_width(text_room);
    let sub_g = pnt.layout_job(sub_job);
    let bloco_h = name_h + 2.0 + sub_g.size().y;
    let top = rect.center().y - bloco_h * 0.5;
    pnt.galley(pos2(text_x, top), name_g, text());
    pnt.galley(pos2(text_x, top + name_h + 2.0), sub_g, muted_fg());
    row_resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Label,
            true,
            format!("{} · {}", linha.nome, linha.camada),
        )
    });
    row_resp
}

fn hud_cards(ui: &mut egui::Ui, hud: &HudValores) {
    let gap = 10.0;
    let cols = if ui.available_width() < 520.0 { 2 } else { 4 };
    let w = ((ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32).max(88.0);
    let cards = [
        ("TAXA", hud.taxa.as_str(), accent()),
        ("BITRATE", hud.bitrate.as_str(), text()),
        ("ENCODE P99", hud.encode_p99.as_str(), info()),
        ("REDE", hud.rede.as_str(), info()),
    ];
    for (row_index, row) in cards.chunks(cols).enumerate() {
        if row_index > 0 {
            ui.add_space(gap);
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (label, value, color) in row {
                ui.allocate_ui_with_layout(
                    vec2(w, HUD_STAT_HEIGHT),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(w);
                        hud_stat(ui, label, value, *color);
                    },
                );
            }
        });
    }
}

fn grade_telemetria(ui: &mut egui::Ui, cards: &[(&str, &str, Color32, TelemetryGraph<'_>)]) {
    let cols = if ui.available_width() < 520.0 { 2 } else { 4 };
    let gap = LIVE_TELEMETRY_GAP;
    let card_w = ((ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32).max(120.0);
    for (row_index, row) in cards.chunks(cols).enumerate() {
        if row_index > 0 {
            ui.add_space(gap);
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (label, value, color, graph) in row {
                ui.allocate_ui_with_layout(
                    vec2(card_w, HUD_TELEMETRY_HEIGHT),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(card_w);
                        hud_telemetry_card_vivo(ui, label, value, *color, *graph);
                    },
                );
            }
        });
    }
}

#[derive(Default)]
struct LiveDockAcoes {
    trocar: bool,
    adicionar: bool,
    audio: bool,
    webcam: bool,
    opcoes: bool,
    parar: bool,
    opcoes_rect: Option<Rect>,
}

fn live_dock_natural_width(ui: &egui::Ui, glyph: &str, label: &str, pad: f32) -> f32 {
    if label.is_empty() {
        return 41.0;
    }
    let p = ui.painter();
    let label_w = p
        .layout_no_wrap(label.to_string(), FontId::new(12.0, mono()), text())
        .size()
        .x;
    let icon_w = if glyph.is_empty() { 0.0 } else { 15.0 + 8.0 };
    icon_w + label_w + pad * 2.0
}

fn live_stop_width(ui: &egui::Ui, pad: f32) -> f32 {
    let g = title_galley(ui.painter(), "PARAR TRANSMISSÃO", 14.0, 0.05, ink());
    g.size().x + 18.0 + 12.0 + pad * 2.0
}

#[allow(clippy::too_many_arguments)]
fn live_dock_button(
    ui: &mut egui::Ui,
    glyph: &str,
    label: &str,
    access_label: &str,
    width: f32,
    height: f32,
    tone: HudTone,
    enabled: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(
        vec2(width, height),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let hot = enabled && (resp.hovered() || resp.has_focus());
    let p = ui.painter();
    let fill = if hot {
        tone.fill.lerp_to_gamma(Color32::WHITE, 0.10)
    } else {
        tone.fill
    };
    p.rect(
        rect,
        CORNER_RADIUS,
        fill,
        Stroke::new(1.0, if hot { tone.icon } else { tone.line }),
        egui::StrokeKind::Inside,
    );
    let icon_c = if enabled { tone.icon } else { dim() };
    let text_c = if enabled { tone.text } else { dim() };
    let icon_g = if glyph.is_empty() {
        None
    } else {
        Some(p.layout_no_wrap(glyph.into(), FontId::new(15.0, icons()), icon_c))
    };
    let label_g = if label.is_empty() {
        None
    } else {
        Some(p.layout_no_wrap(label.into(), FontId::new(12.0, mono()), text_c))
    };
    let gap = if icon_g.is_some() && label_g.is_some() {
        8.0
    } else {
        0.0
    };
    let icon_w = icon_g.as_ref().map_or(0.0, |g| g.size().x);
    let icon_h = icon_g.as_ref().map_or(0.0, |g| g.size().y);
    let label_h = label_g.as_ref().map_or(0.0, |g| g.size().y);
    let content = icon_w + gap + label_g.as_ref().map_or(0.0, |g| g.size().x);
    let mut x = rect.center().x - content * 0.5;
    let cy = rect.center().y;
    if let Some(g) = icon_g {
        p.galley(pos2(x, cy - icon_h * 0.5), g, icon_c);
        x += icon_w + gap;
    }
    if let Some(g) = label_g {
        p.galley(pos2(x, cy - label_h * 0.5), g, text_c);
    }
    if resp.has_focus() {
        p.rect_stroke(
            rect.expand(2.0),
            6.0,
            Stroke::new(2.0, accent_hi()),
            egui::StrokeKind::Inside,
        );
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, access_label));
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn live_stop_button(ui: &mut egui::Ui, width: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 46.0), Sense::click());
    let hot = resp.hovered() || resp.has_focus();
    let fill = if hot {
        live().lerp_to_gamma(Color32::WHITE, 0.12)
    } else {
        live()
    };
    ChamferFrame::new(fill)
        .stroke(Stroke::NONE)
        .cut(10.0)
        .glow(live())
        .paint(ui, rect);
    let p = ui.painter();
    let icon_g = p.layout_no_wrap("\u{E71A}".into(), FontId::new(18.0, icons()), ink());
    let label_g = title_galley(p, "PARAR TRANSMISSÃO", 14.0, 0.05, ink());
    let gap = 12.0;
    let icon_w = icon_g.size().x;
    let icon_h = icon_g.size().y;
    let label_h = label_g.size().y;
    let content = icon_w + gap + label_g.size().x;
    let mut x = rect.center().x - content * 0.5;
    let cy = rect.center().y;
    p.galley(pos2(x, cy - icon_h * 0.5), icon_g, ink());
    x += icon_w + gap;
    p.galley(pos2(x, cy - label_h * 0.5), label_g, ink());
    if resp.has_focus() {
        p.rect_stroke(
            rect.expand(3.0),
            6.0,
            Stroke::new(2.0, accent_hi()),
            egui::StrokeKind::Inside,
        );
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "PARAR TRANSMISSÃO"));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Bottom dock of Tela 03: TROCAR TELA, ADICIONAR TELA, ÁUDIO, WEBCAM, OPÇÕES and PARAR.
fn live_dock(
    ui: &mut egui::Ui,
    audio_on: bool,
    cam_on: bool,
    audio_disponivel: bool,
) -> LiveDockAcoes {
    let mut acoes = LiveDockAcoes::default();
    let avail = ui.available_width();
    let rect_avail = ui.available_rect_before_wrap();
    let add_label = "ADICIONAR TELA";
    let opt_label = "OPÇÕES";
    let add_glyph = "\u{E710}";
    let opt_glyph = I_TUNE;
    let widths_for = |pad: f32, add_lab: bool, opt_lab: bool, wide: bool| -> [f32; 7] {
        let trocar = if wide {
            157.0
        } else {
            live_dock_natural_width(ui, I_SWAP, "TROCAR TELA", pad)
        };
        let add = if !add_lab {
            41.0
        } else {
            live_dock_natural_width(ui, add_glyph, add_label, pad)
        };
        let audio = if wide {
            132.0
        } else {
            live_dock_natural_width(
                ui,
                if audio_on { "\u{E767}" } else { "\u{E74F}" },
                if audio_on { "ÁUDIO ON" } else { "ÁUDIO OFF" },
                pad,
            )
        };
        let webcam = if wide {
            141.0
        } else {
            live_dock_natural_width(
                ui,
                if cam_on { I_WEBCAM } else { I_WEBCAM_OFF },
                if cam_on { "WEBCAM ON" } else { "WEBCAM OFF" },
                pad,
            )
        };
        let opt = if !opt_lab {
            41.0
        } else {
            live_dock_natural_width(ui, opt_glyph, opt_label, pad)
        };
        let parar = if wide {
            267.0
        } else {
            live_stop_width(ui, pad)
        };
        [trocar, add, audio, webcam, opt, 17.0, parar]
    };
    let total = |w: [f32; 7], gap: f32| w.iter().sum::<f32>() + gap * 6.0;
    let wide_w = widths_for(16.0, true, true, true);
    let mut chosen = (wide_w, 16.0_f32, true, true, true);
    if total(wide_w, 16.0) > avail {
        let mut found = None;
        for (pad, gap, add_lab, opt_lab) in [
            (12.0, 10.0, true, true),
            (12.0, 10.0, false, true),
            (12.0, 8.0, false, true),
            (10.0, 8.0, false, true),
            (10.0, 8.0, false, false),
            (10.0, 6.0, false, false),
        ] {
            let w = widths_for(pad, add_lab, opt_lab, false);
            if total(w, gap) <= avail {
                found = Some((w, gap, true, add_lab, opt_lab));
                break;
            }
        }
        chosen = found.unwrap_or_else(|| {
            let w = widths_for(10.0, false, false, false);
            (w, 6.0, true, false, false)
        });
    }
    let (widths, gap, _compact, add_lab, opt_lab) = chosen;
    let used = total(widths, gap);
    let start_x = rect_avail.center().x - used * 0.5;
    let row_h = 46.0;
    let row_rect = Rect::from_min_size(
        pos2(start_x, rect_avail.center().y - row_h * 0.5),
        vec2(used, row_h),
    );
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(row_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    row.spacing_mut().item_spacing.x = gap;
    let trocar = live_dock_button(
        &mut row,
        I_SWAP,
        "TROCAR TELA",
        "TROCAR TELA",
        widths[0],
        41.0,
        HudTone::neutral(info()),
        true,
    );
    acoes.trocar = trocar.clicked();
    let add_r = live_dock_button(
        &mut row,
        add_glyph,
        if add_lab { add_label } else { "" },
        "ADICIONAR TELA",
        widths[1],
        41.0,
        HudTone::neutral(info()),
        true,
    )
    .on_hover_text(if add_lab {
        "Transmitir mais um monitor, janela ou câmera ao mesmo tempo"
    } else {
        "Adicionar tela — transmitir mais um monitor, janela ou câmera ao mesmo tempo"
    });
    acoes.adicionar = add_r.clicked();
    let audio = audio_on && audio_disponivel;
    let (audio_glyph, audio_label) = if audio {
        ("\u{E767}", "ÁUDIO ON")
    } else {
        ("\u{E74F}", "ÁUDIO OFF")
    };
    let audio_tone = HudTone {
        fill: surface_2(),
        line: if audio {
            com_alfa(accent(), 128)
        } else {
            border()
        },
        text: if audio { accent() } else { muted_fg() },
        icon: if audio { accent() } else { muted_fg() },
    };
    let audio_r = row
        .add_enabled_ui(audio_disponivel, |ui| {
            live_dock_button(
                ui,
                audio_glyph,
                audio_label,
                audio_label,
                widths[2],
                41.0,
                audio_tone,
                audio_disponivel,
            )
        })
        .inner
        .on_disabled_hover_text(
            "Transmissão somente de webcam não transmite áudio. Ligue uma tela para usar o áudio.",
        );
    acoes.audio = audio_r.clicked();
    let (cam_glyph, cam_label) = if cam_on {
        (I_WEBCAM, "WEBCAM ON")
    } else {
        (I_WEBCAM_OFF, "WEBCAM OFF")
    };
    let cam_tone = HudTone {
        fill: surface_2(),
        line: if cam_on {
            com_alfa(accent(), 128)
        } else {
            border()
        },
        text: if cam_on { accent() } else { muted_fg() },
        icon: if cam_on { accent() } else { muted_fg() },
    };
    let cam_r = live_dock_button(
        &mut row, cam_glyph, cam_label, cam_label, widths[3], 41.0, cam_tone, true,
    );
    acoes.webcam = cam_r.clicked();
    let opt_r = live_dock_button(
        &mut row,
        opt_glyph,
        if opt_lab { opt_label } else { "" },
        "OPÇÕES",
        widths[4],
        41.0,
        HudTone::neutral(muted_fg()),
        true,
    )
    .on_hover_text("Opções: prévia e cursor");
    acoes.opcoes = opt_r.clicked();
    acoes.opcoes_rect = Some(opt_r.rect);
    let (rule, _) = row.allocate_exact_size(vec2(17.0, 28.0), Sense::hover());
    row.painter()
        .vline(rule.center().x, rule.y_range(), Stroke::new(1.0, border()));
    acoes.parar = live_stop_button(&mut row, widths[6]).clicked();
    acoes
}

#[derive(Default)]
struct SalaPopoverAcoes {
    toggle_private: Option<bool>,
    answer: Option<(String, bool)>,
    new_link: bool,
    copy_lan: bool,
}

fn live_sala_seal_width(ui: &egui::Ui, text: &str) -> f32 {
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::new(11.0, mono()), muted_fg());
    (g.size().x + 20.0).max(112.0)
}

fn live_sala_seal_at(ui: &mut egui::Ui, rect: Rect, label: &str, pendente: bool) -> egui::Response {
    let resp = ui.interact(
        rect,
        ui.make_persistent_id("live-sala-selo"),
        Sense::click(),
    );
    let hot = resp.hovered() || resp.has_focus();
    let p = ui.painter();
    let borda = if pendente {
        com_alfa(accent(), 150)
    } else {
        border()
    };
    p.rect(
        rect,
        CORNER_RADIUS,
        if hot { surface_hover() } else { surface_2() },
        Stroke::new(1.0, if hot { accent() } else { borda }),
        egui::StrokeKind::Inside,
    );
    let cor = if pendente {
        accent()
    } else if hot {
        text()
    } else {
        muted_fg()
    };
    let g = p.layout_no_wrap(label.to_string(), FontId::new(11.0, mono()), cor);
    p.galley(
        pos2(
            rect.center().x - g.size().x * 0.5,
            rect.center().y - g.size().y * 0.5,
        ),
        g,
        cor,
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
    resp.on_hover_text("Quem pode entrar, novo link e link da rede local")
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Vertical room left for the pending-request list inside the room popover at
/// 780x560, keeping the fixed controls and both links inside the window.
fn sala_popover_list_max_height(screen: Rect, y: f32) -> f32 {
    const CHROME_HEIGHT: f32 = 216.0;
    (screen.bottom() - y - 8.0 - CHROME_HEIGHT).clamp(56.0, 420.0)
}

fn sala_popover_ui(
    ui: &mut egui::Ui,
    private: bool,
    waiting: &[String],
    lan: Option<&str>,
    lan_copiado: bool,
    list_max_height: f32,
) -> SalaPopoverAcoes {
    let mut acoes = SalaPopoverAcoes::default();
    ui.set_width(284.0);
    ui.spacing_mut().item_spacing.y = 8.0;
    ui.label(hud_label("QUEM PODE ENTRAR", 11.0, muted_fg()));
    let mut sel = private as usize;
    segmented(
        ui,
        &["Qualquer um com o link", "Só quem eu aceitar"],
        &mut sel,
    );
    if (sel == 1) != private {
        acoes.toggle_private = Some(sel == 1);
    }
    if sel == 0 {
        ui.label(muted("Quem tiver o link entra direto.", 12.5));
    } else if waiting.is_empty() {
        ui.label(muted(
            "Quem abrir o link aparece aqui para você aceitar ou recusar.",
            12.5,
        ));
    } else {
        egui::ScrollArea::vertical()
            .id_salt("live-sala-pending")
            .max_height(list_max_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                for name in waiting {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        avatar(ui, name, 26.0);
                        ui.add(egui::Label::new(sb(name, 13.0)).truncate());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ghost(ui, "Recusar", 28.0).clicked() {
                                acoes.answer = Some((name.clone(), false));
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
                                acoes.answer = Some((name.clone(), true));
                            }
                        });
                    });
                }
            });
    }
    ui.add_space(2.0);
    let (rule, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rule.x_range(), rule.center().y, Stroke::new(1.0, line()));
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        if ui
            .link(RichText::new("Novo link").size(12.0).color(muted_fg()))
            .on_hover_text("Gera um link novo e desconecta quem está com o antigo")
            .clicked()
        {
            acoes.new_link = true;
        }
        if let Some(lan) = lan {
            let t = if lan_copiado {
                "copiado!"
            } else {
                "Copiar link da rede local"
            };
            if ui
                .link(RichText::new(t).size(12.0).color(muted_fg()))
                .on_hover_text(lan)
                .clicked()
            {
                acoes.copy_lan = true;
            }
        }
    });
    acoes
}

fn render_sala_popover(
    ctx: &egui::Context,
    anchor: Rect,
    screen: Rect,
    private: bool,
    waiting: &[String],
    lan: Option<&str>,
    lan_copiado: bool,
) -> SalaPopoverAcoes {
    let width = 316.0;
    let x = (anchor.right() - width).clamp(
        screen.left() + 8.0,
        (screen.right() - width - 8.0).max(screen.left() + 8.0),
    );
    let y = (anchor.bottom() + 8.0).clamp(
        screen.top() + 8.0,
        (screen.bottom() - 300.0).max(screen.top() + 8.0),
    );
    let list_max_height = sala_popover_list_max_height(screen, y);
    let mut acoes = SalaPopoverAcoes::default();
    egui::Area::new(egui::Id::unique("live-sala-popover"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos2(x, y))
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(surface_2())
                .stroke(Stroke::new(1.0, border()))
                .corner_radius(6.0)
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    acoes =
                        sala_popover_ui(ui, private, waiting, lan, lan_copiado, list_max_height);
                });
        });
    acoes
}

fn live_room_copy_button(
    ui: &mut egui::Ui,
    rect: Rect,
    copied: bool,
    link: &str,
) -> egui::Response {
    let resp = ui.interact(
        rect,
        ui.make_persistent_id("live-room-copy"),
        Sense::click(),
    );
    let hot = resp.hovered() || resp.has_focus();
    let fill = if hot { com_alfa(info(), 24) } else { bg() };
    ChamferFrame::new(fill)
        .stroke(Stroke::new(1.0, info()))
        .cut(7.0)
        .paint(ui, rect);
    let p = ui.painter();
    let (glyph, label) = if copied {
        ("\u{E73E}", "LINK COPIADO!")
    } else {
        ("\u{E8C8}", "COPIAR LINK DA SALA")
    };
    let icon_g = p.layout_no_wrap(glyph.into(), FontId::new(15.0, icons()), info());
    let label_g = p.layout_no_wrap(label.into(), FontId::new(14.0, mono()), info());
    let gap = 10.0;
    let icon_w = icon_g.size().x;
    let icon_h = icon_g.size().y;
    let label_h = label_g.size().y;
    let content = icon_w + gap + label_g.size().x;
    let mut x = rect.center().x - content * 0.5;
    let cy = rect.center().y;
    p.galley(pos2(x, cy - icon_h * 0.5), icon_g, info());
    x += icon_w + gap;
    p.galley(pos2(x, cy - label_h * 0.5), label_g, info());
    if resp.has_focus() {
        p.rect_stroke(
            rect.expand(2.0),
            6.0,
            Stroke::new(2.0, accent_hi()),
            egui::StrokeKind::Inside,
        );
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    resp.on_hover_text(link)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) trait AlvoToggleWebcam {
    fn webcam_ligada(&self) -> bool;
    fn definir_fonte_webcam(&mut self, fonte: Source);
    fn definir_webcam_ligada(&mut self, ligada: bool) -> anyhow::Result<()>;
}

impl AlvoToggleWebcam for crate::session::Session {
    fn webcam_ligada(&self) -> bool {
        self.webcam_enabled()
    }

    fn definir_fonte_webcam(&mut self, fonte: Source) {
        self.set_webcam_source(Some(fonte));
    }

    fn definir_webcam_ligada(&mut self, ligada: bool) -> anyhow::Result<()> {
        self.set_webcam_enabled(ligada)
    }
}

/// Applies the live WEBCAM toggle to a session. Only a session without its own
/// camera receives the global picker camera; an existing session camera stays
/// untouched and is re-enabled by the same toggle.
fn alternar_webcam_sessao<A: AlvoToggleWebcam>(
    alvo: &mut A,
    tem_fonte_propria: bool,
    fonte_global: Option<Source>,
) -> anyhow::Result<Option<Source>> {
    let quer_ligar = !alvo.webcam_ligada();
    let mut fonte_aplicada = None;
    if quer_ligar
        && !tem_fonte_propria
        && let Some(fonte) = fonte_global
    {
        alvo.definir_fonte_webcam(fonte.clone());
        fonte_aplicada = Some(fonte);
    }
    alvo.definir_webcam_ligada(quer_ligar)?;
    Ok(fonte_aplicada)
}

pub(super) fn fontes_para_novo_link(
    screen: Option<Source>,
    webcam: Option<Source>,
    webcam_ligada: bool,
) -> (Option<Source>, Option<Source>) {
    (screen, if webcam_ligada { webcam } else { None })
}

trait SessaoComPreviewWebcam {
    fn limpar_preview_webcam(&self);
}

impl SessaoComPreviewWebcam for crate::session::Session {
    fn limpar_preview_webcam(&self) {
        let _ = self.set_webcam_preview(None);
    }
}

/// TROCAR TELA leaves the live share for the picker: clears the shown webcam
/// preview and its cached texture, and records the target session id so the
/// swap replaces that share in place. Generic over the session preview handle
/// so the transition is testable on every platform without a GPU pipeline.
fn aplicar_trocar_tela<S: SessaoComPreviewWebcam>(
    sessao: Option<&S>,
    webcam_live_tex: &mut Option<(u64, egui::TextureHandle)>,
    adding_share: &mut bool,
    replacing_share: &mut Option<u64>,
    session_ids: &[u64],
    cur: usize,
) {
    if let Some(s) = sessao {
        s.limpar_preview_webcam();
    }
    *webcam_live_tex = None;
    *adding_share = false;
    *replacing_share = session_ids.get(cur).copied();
}

impl App {
    /// True while the portal screen picker is open for a share (Linux only).
    pub(super) fn share_pending(&self) -> bool {
        #[cfg(target_os = "linux")]
        let portal_aberto = self.pending_share.is_some();
        #[cfg(not(target_os = "linux"))]
        let portal_aberto = false;
        #[cfg(test)]
        {
            portal_aberto || self.test_portal_pending
        }
        #[cfg(not(test))]
        {
            portal_aberto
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

    fn titulo_fonte_sessao(screen: Option<&Source>, webcam: Option<&Source>) -> String {
        match (screen, webcam) {
            (Some(Source::Monitor { index, name, w, h }), _) => {
                #[cfg(target_os = "linux")]
                {
                    if *w > 0 {
                        Source::Monitor {
                            index: *index,
                            name: name.clone(),
                            w: *w,
                            h: *h,
                        }
                        .label()
                        .split(" · ")
                        .next()
                        .unwrap_or_default()
                        .to_string()
                    } else {
                        "Monitor".into()
                    }
                }
                #[cfg(windows)]
                {
                    let _ = (name, w, h);
                    format!("Monitor {}", index + 1)
                }
            }
            (Some(Source::Window { .. }), _) => "Uma janela".into(),
            (Some(Source::Webcam { .. }), _) | (None, Some(_)) => "Webcam".into(),
            (None, None) => "—".into(),
        }
    }

    /// Source and audio captions of the selected live tab, read from that
    /// session's actual tracks/audio rather than the global picker draft.
    fn legenda_hud_sessao(&self) -> String {
        let Some((screen, webcam)) = self.session_sources.get(self.cur) else {
            let (titulo, _) = self.source_caption();
            return legenda_fonte_audio(
                &titulo,
                &self.cfg.audio,
                matches!(self.cfg.source, SourceChoice::Webcam(_)),
                self.discord,
            );
        };
        let webcam_only = screen.is_none() && webcam.is_some();
        let titulo = Self::titulo_fonte_sessao(screen.as_ref(), webcam.as_ref());
        let audio = self
            .sessions
            .get(self.cur)
            .map(|session| super::audio_choice_from_mode(session.audio_mode()))
            .or_else(|| self.session_audios.get(self.cur).cloned())
            .unwrap_or_else(|| self.cfg.audio.clone());
        legenda_fonte_audio(&titulo, &audio, webcam_only, self.discord)
    }

    fn cam_ativa_nome(&self) -> Option<String> {
        match &self.cfg.source {
            SourceChoice::Webcam(n) if !n.is_empty() => Some(n.clone()),
            _ => self.cfg.webcam.clone().filter(|n| !n.is_empty()),
        }
    }

    fn cam_dispositivo_escolhido(&self, ui: &egui::Ui) -> String {
        self.cam_ativa_nome()
            .or_else(|| cam_dispositivo_salvo(ui))
            .filter(|n| self.webcams.iter().any(|c| c.label() == *n))
            .or_else(|| self.webcams.first().map(|c| c.label()))
            .unwrap_or_default()
    }

    fn cam_link_por_nome(&self, nome: &str) -> Option<String> {
        self.webcams.iter().find_map(|c| match c {
            Source::Webcam { name, link } if name == nome => Some(link.clone()),
            _ => None,
        })
    }

    /// Stops and drops the Tela 02 local preview immediately (toggle off,
    /// device change, leaving the picker, or going live).
    pub(super) fn parar_preview_webcam(&mut self) {
        self.webcam_preview = None;
        self.webcam_preview_link = None;
        self.webcam_preview_error = None;
        self.webcam_picker_tex = None;
    }

    /// Keeps the Tela 02 preview tied to the active camera while on, dropping
    /// the old worker before starting another camera and surfacing failures
    /// without touching the selected screen/window.
    fn sincronizar_preview_webcam(&mut self, device: &str) {
        if self.share_pending() {
            self.parar_preview_webcam();
            return;
        }
        if self.cam_ativa_nome().is_none() {
            if self.webcam_preview.is_some()
                || self.webcam_preview_link.is_some()
                || self.webcam_preview_error.is_some()
                || self.webcam_picker_tex.is_some()
            {
                self.parar_preview_webcam();
            }
            return;
        }
        let Some(link) = self.cam_link_por_nome(device) else {
            if self.webcam_preview.is_some()
                || self.webcam_preview_link.is_some()
                || self.webcam_picker_tex.is_some()
            {
                self.parar_preview_webcam();
            }
            return;
        };
        if self.webcam_preview_link.as_deref() != Some(link.as_str()) {
            self.parar_preview_webcam();
            self.webcam_preview_link = Some(link.clone());
            match crate::webcam::WebcamPreview::start(&link) {
                Ok(preview) => self.webcam_preview = Some(preview),
                Err(e) => {
                    self.webcam_preview_error = Some(format!(
                        "Prévia da webcam indisponível: {e:#}. A transmissão só de tela continua disponível."
                    ));
                }
            }
            return;
        }
        if self.webcam_preview_error.is_some() {
            return;
        }
        if let Some(err) = self.webcam_preview.as_ref().and_then(|p| p.error()) {
            self.webcam_preview = None;
            self.webcam_picker_tex = None;
            self.webcam_preview_error = Some(format!(
                "Prévia da webcam indisponível: {err}. A transmissão só de tela continua disponível."
            ));
        }
    }

    /// 1.2 Webcam panel: tactile switch, mirrored 16:9 local preview with
    /// lime HUD brackets + glass pill, device picker and non-blocking error.
    fn webcam_card(&mut self, ui: &mut egui::Ui, id: &str) {
        let tem_cameras = !self.webcams.is_empty();
        let cam_on = self.cam_ativa_nome().is_some();
        let mut device = self.cam_dispositivo_escolhido(ui);
        self.sincronizar_preview_webcam(&device);
        let enabled = tem_cameras || cam_on;
        let mut toggle_clicked = false;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let (glyph, cor) = if cam_on {
                (I_WEBCAM, accent())
            } else {
                (I_WEBCAM_OFF, mut_())
            };
            ui.label(icon(glyph, 20.0, cor));
            // In a narrow column the state label alone names the card.
            if ui.available_width() > 270.0 {
                ui.label(dt("WEBCAM", 18.0).color(text()));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut st = cam_on;
                if tactile_switch(ui, &mut st, accent(), enabled).changed() && st != cam_on {
                    toggle_clicked = true;
                }
                let rotulo = if !tem_cameras && !cam_on {
                    "SEM WEBCAM"
                } else if cam_on {
                    "WEBCAM LIGADA"
                } else {
                    "LIGAR WEBCAM"
                };
                let botao = egui::Button::new(hud_label(rotulo, 11.0, cor)).frame(false);
                if ui.add_enabled(enabled, botao).clicked() {
                    toggle_clicked = true;
                }
            });
        });
        ui.add_space(4.0);

        if toggle_clicked {
            if cam_on {
                if matches!(self.cfg.source, SourceChoice::Webcam(_)) {
                    self.cfg.source = sem_tela();
                }
                self.cfg.webcam = None;
                self.parar_preview_webcam();
            } else if !device.is_empty() {
                if tela_selecionada(&self.cfg.source).is_some() {
                    self.cfg.webcam = Some(device.clone());
                } else {
                    self.cfg.source = SourceChoice::Webcam(device.clone());
                    self.cfg.webcam = None;
                }
                let d = self.cam_dispositivo_escolhido(ui);
                self.sincronizar_preview_webcam(&d);
            }
        }
        let cam_on_agora = self.cam_ativa_nome().is_some();
        device = self.cam_dispositivo_escolhido(ui);

        let w = ui.available_width().max(120.0);
        let ph = (w * 9.0 / 16.0).max(72.0);
        let (preview_rect, _) = ui.allocate_exact_size(vec2(w, ph), Sense::hover());
        chamfer_panel(
            ui.painter(),
            preview_rect,
            CHAMFER_SM,
            bg(),
            Stroke::new(
                if cam_on_agora { 1.5 } else { 1.0 },
                if cam_on_agora { accent() } else { line() },
            ),
            false,
            None,
        );
        if cam_on_agora {
            if self.webcam_preview.is_some() {
                ui.ctx().request_repaint_after(Duration::from_millis(33));
            }
            let frame = self.webcam_preview.as_ref().and_then(|p| p.latest());
            if let Some(frame) = frame {
                let tex = preview_texture_id(
                    ui.ctx(),
                    &mut self.webcam_picker_tex,
                    "webcam-picker",
                    &frame,
                );
                pintar_quadro_espelhado(ui, tex, preview_rect.shrink(2.0), &frame);
            } else {
                ui.painter().text(
                    preview_rect.center() - vec2(0.0, 8.0),
                    Align2::CENTER_CENTER,
                    I_WEBCAM,
                    FontId::new(28.0, icons()),
                    accent(),
                );
                ui.painter().text(
                    preview_rect.center() + vec2(0.0, 22.0),
                    Align2::CENTER_CENTER,
                    "CÂMERA PRONTA",
                    FontId::new(10.5, mono()),
                    accent(),
                );
            }
            glass_pill(
                ui,
                preview_rect.min + vec2(10.0, 10.0),
                // Leaves room for CAM ON in a narrow column.
                if preview_rect.width() < 270.0 {
                    "ESPELHADO"
                } else {
                    "PREVIEW · ESPELHADO"
                },
                accent(),
            );
            let galley = ui.painter().layout_no_wrap(
                "CAM ON".into(),
                FontId::new(10.0, display()),
                Color32::WHITE,
            );
            let tag = Rect::from_min_size(
                egui::pos2(
                    preview_rect.right() - 10.0 - galley.size().x - 12.0,
                    preview_rect.top() + 10.0,
                ),
                galley.size() + vec2(12.0, 6.0),
            );
            ui.painter().rect_filled(tag, 3.0, live());
            ui.painter()
                .galley(tag.min + vec2(6.0, 3.0), galley, Color32::WHITE);
            if !device.is_empty() {
                ui.painter().text(
                    egui::pos2(preview_rect.left() + 12.0, preview_rect.bottom() - 10.0),
                    Align2::LEFT_BOTTOM,
                    device.to_uppercase(),
                    FontId::new(9.5, mono()),
                    muted_fg(),
                );
            }
        } else {
            ui.painter().text(
                preview_rect.center() - vec2(0.0, 8.0),
                Align2::CENTER_CENTER,
                I_WEBCAM_OFF,
                FontId::new(28.0, icons()),
                dim(),
            );
            ui.painter().text(
                preview_rect.center() + vec2(0.0, 20.0),
                Align2::CENTER_CENTER,
                "CÂMERA DESLIGADA",
                FontId::new(10.5, mono()),
                muted_fg(),
            );
        }
        if let Some(erro) = self.webcam_preview_error.clone() {
            ui.add_space(4.0);
            banner_aviso(ui, &erro);
        }
        ui.label(
            RichText::new("DISPOSITIVO DE VÍDEO")
                .font(FontId::new(10.5, mono()))
                .color(muted_fg()),
        );
        if tem_cameras {
            if self.webcams.len() > 1 {
                let before = device.clone();
                let mut novo = device.clone();
                egui::ComboBox::from_id_salt((id, "cam-device"))
                    .width(ui.available_width())
                    .selected_text(device.clone())
                    .show_ui(ui, |ui| {
                        for c in &self.webcams {
                            let label = c.label();
                            ui.selectable_value(&mut novo, label.clone(), label);
                        }
                    });
                if novo != before {
                    if matches!(self.cfg.source, SourceChoice::Webcam(_)) {
                        self.cfg.source = SourceChoice::Webcam(novo.clone());
                    } else if self.cfg.webcam.is_some() {
                        self.cfg.webcam = Some(novo.clone());
                    } else {
                        salvar_cam_dispositivo(ui, &novo);
                    }
                    self.parar_preview_webcam();
                    if self.cam_ativa_nome().is_some() {
                        self.sincronizar_preview_webcam(&novo);
                    }
                }
            } else {
                ui.add(egui::Label::new(sb(&device, 13.0)).truncate());
            }
        } else {
            ui.label(muted(
                "Nenhuma webcam encontrada. A transmissão só de tela continua disponível.",
                12.5,
            ));
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 3.0, info());
            ui.add(
                egui::Label::new(
                    RichText::new("ATÉ 1080P · CAMADA BAIXA 360P30")
                        .font(FontId::new(10.5, mono()))
                        .color(info()),
                )
                .truncate(),
            );
        });
    }

    /// 1.2 Webcam section legado: on/off selector, device picker and live
    /// preview card. Off leaves screen-only untouched; on adds the
    /// camera track next to the screen or makes it the sole source.
    #[allow(dead_code)]
    fn webcam_card_legacy(&mut self, ui: &mut egui::Ui, id: &str) {
        let tem_cameras = !self.webcams.is_empty();
        let cam_on = self.cam_ativa_nome().is_some();
        let mut device = self.cam_dispositivo_escolhido(ui);
        let mut toggle_clicked = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(icon(I_WEBCAM, 18.0, if cam_on { live() } else { mut_() }));
            let label = if !tem_cameras && !cam_on {
                "SEM WEBCAM"
            } else if cam_on {
                "WEBCAM LIGADA"
            } else {
                "LIGAR WEBCAM"
            };
            let enabled = tem_cameras || cam_on;
            let resp = ui
                .add_enabled_ui(enabled, |ui| toggle(ui, cam_on, label, 30.0))
                .inner;
            if resp.clicked() {
                toggle_clicked = true;
            }
        });
        if toggle_clicked {
            if cam_on {
                if matches!(self.cfg.source, SourceChoice::Webcam(_)) {
                    self.cfg.source = sem_tela();
                }
                self.cfg.webcam = None;
            } else if !device.is_empty() {
                if tela_selecionada(&self.cfg.source).is_some() {
                    self.cfg.webcam = Some(device.clone());
                } else {
                    self.cfg.source = SourceChoice::Webcam(device.clone());
                    self.cfg.webcam = None;
                }
            }
        }
        let w = ui.available_width().max(120.0);
        let ph = (w * 9.0 / 16.0).clamp(90.0, 190.0);
        let (preview_rect, _) = ui.allocate_exact_size(vec2(w, ph), Sense::hover());
        screen(
            ui,
            preview_rect,
            Stroke::new(
                if cam_on { 1.5 } else { 1.0 },
                if cam_on { live() } else { line() },
            ),
        );
        if cam_on {
            ui.painter().text(
                preview_rect.center() - vec2(0.0, 10.0),
                Align2::CENTER_CENTER,
                I_WEBCAM,
                FontId::new(30.0, icons()),
                live(),
            );
            ui.painter().text(
                preview_rect.center() + vec2(0.0, 22.0),
                Align2::CENTER_CENTER,
                "CÂMERA PRONTA",
                FontId::new(10.5, mono()),
                accent(),
            );
            screen_tag(ui, preview_rect, "CAM ON", live());
            if !device.is_empty() {
                ui.painter().text(
                    egui::pos2(preview_rect.left() + 12.0, preview_rect.bottom() - 12.0),
                    Align2::LEFT_BOTTOM,
                    device.to_uppercase(),
                    FontId::new(9.5, mono()),
                    muted_fg(),
                );
            }
        } else {
            ui.painter().text(
                preview_rect.center() - vec2(0.0, 10.0),
                Align2::CENTER_CENTER,
                I_WEBCAM,
                FontId::new(28.0, icons()),
                dim(),
            );
            ui.painter().text(
                preview_rect.center() + vec2(0.0, 20.0),
                Align2::CENTER_CENTER,
                "CÂMERA DESLIGADA",
                FontId::new(10.5, mono()),
                muted_fg(),
            );
        }
        ui.label(
            RichText::new("DISPOSITIVO DE VÍDEO")
                .font(FontId::new(10.5, mono()))
                .color(muted_fg()),
        );
        if tem_cameras {
            if self.webcams.len() > 1 {
                let before = device.clone();
                egui::ComboBox::from_id_salt((id, "cam-device"))
                    .width(ui.available_width())
                    .selected_text(device.clone())
                    .show_ui(ui, |ui| {
                        for c in &self.webcams {
                            let label = c.label();
                            ui.selectable_value(&mut device, label.clone(), label);
                        }
                    });
                if device != before {
                    if matches!(self.cfg.source, SourceChoice::Webcam(_)) {
                        self.cfg.source = SourceChoice::Webcam(device.clone());
                    } else if self.cfg.webcam.is_some() {
                        self.cfg.webcam = Some(device.clone());
                    } else {
                        salvar_cam_dispositivo(ui, &device);
                    }
                }
            } else {
                ui.add(egui::Label::new(sb(&device, 13.0)).truncate());
            }
        } else {
            ui.label(muted("Nenhuma webcam encontrada", 12.5));
        }
        ui.label(muted("ATÉ 1080P · CAMADA BAIXA 360P30", 11.5));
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

    /// The cards shown on 1.2 for one of the source tabs (with thumbnails already cloned).
    fn cartoes_fonte(&self, aba: FonteAba) -> Vec<CartaoFonte> {
        match aba {
            FonteAba::Telas => self
                .monitors
                .iter()
                .enumerate()
                .filter_map(|(i, m)| {
                    let Source::Monitor { name, w, h, .. } = m else {
                        return None;
                    };
                    #[cfg(target_os = "linux")]
                    let (titulo, detalhe) = if *w == 0 {
                        (
                            "Monitor (escolher no portal)".to_string(),
                            "O seletor pergunta qual tela".to_string(),
                        )
                    } else {
                        (name.clone(), format!("{w}×{h}"))
                    };
                    #[cfg(windows)]
                    let (titulo, detalhe) = {
                        let _ = name;
                        (format!("Monitor {}", i + 1), format!("{w}×{h}"))
                    };
                    #[cfg(target_os = "linux")]
                    let detalhe = if crate::capture::has_saved_selection(&self.cfg, m) {
                        format!("{detalhe} · seleção salva")
                    } else {
                        detalhe
                    };
                    let thumb = match self.thumbs.get(i).and_then(|t| t.as_ref()) {
                        Some(t) => CartaoThumb::Tex(t.clone()),
                        None => CartaoThumb::Icon(I_MONITOR),
                    };
                    Some(CartaoFonte {
                        choice: SourceChoice::Monitor(i),
                        titulo,
                        detalhe,
                        thumb,
                        principal: i == 0,
                        selecionado: self.cfg.source == SourceChoice::Monitor(i),
                    })
                })
                .collect(),
            FonteAba::Janelas => {
                #[cfg(windows)]
                {
                    self.windows
                        .iter()
                        .filter_map(|w| {
                            let Source::Window { title, .. } = w else {
                                return None;
                            };
                            Some(CartaoFonte {
                                choice: SourceChoice::Window(title.clone()),
                                titulo: title.clone(),
                                detalhe: String::new(),
                                thumb: CartaoThumb::Icon(I_WINDOW),
                                principal: false,
                                selecionado: self.cfg.source == SourceChoice::Window(title.clone()),
                            })
                        })
                        .collect()
                }
                #[cfg(target_os = "linux")]
                {
                    let win = crate::capture::portal_window_source();
                    let detalhe = if crate::capture::has_saved_selection(&self.cfg, &win) {
                        "Escolha no seletor · seleção salva".into()
                    } else {
                        "Escolha no seletor do sistema".into()
                    };
                    vec![CartaoFonte {
                        choice: SourceChoice::Window("portal".into()),
                        titulo: "Uma janela".into(),
                        detalhe,
                        thumb: CartaoThumb::Icon(I_WINDOW),
                        principal: false,
                        selecionado: matches!(self.cfg.source, SourceChoice::Window(_)),
                    }]
                }
            }
            FonteAba::Webcam => {
                if self.webcams.is_empty() {
                    return Vec::new();
                }
                let atual = match &self.cfg.source {
                    SourceChoice::Webcam(n) if self.webcams.iter().any(|c| c.label() == *n) => {
                        n.clone()
                    }
                    _ => self.webcams.first().map(|c| c.label()).unwrap_or_default(),
                };
                let detalhe = if self.webcams.len() > 1 {
                    format!("{atual} · escolha abaixo")
                } else {
                    atual.clone()
                };
                vec![CartaoFonte {
                    choice: SourceChoice::Webcam(atual),
                    titulo: "Webcam".into(),
                    detalhe,
                    thumb: CartaoThumb::Icon(I_WEBCAM),
                    principal: false,
                    selecionado: matches!(self.cfg.source, SourceChoice::Webcam(_)),
                }]
            }
        }
    }

    fn contagem_aba(&self, aba: FonteAba) -> usize {
        match aba {
            FonteAba::Telas => self.monitors.len(),
            FonteAba::Janelas => {
                #[cfg(windows)]
                {
                    self.windows.len()
                }
                #[cfg(target_os = "linux")]
                {
                    1
                }
            }
            FonteAba::Webcam => self.webcams.len(),
        }
    }

    fn selecionar(&mut self, choice: SourceChoice) {
        self.cfg.source = choice;
    }

    /// Destination room named by the pasted invite, when it is a valid link.
    fn sala_convite_destino(&self) -> Option<crate::session::Room> {
        let link = self.join_link_draft.trim();
        if link.is_empty() {
            return None;
        }
        crate::relay::parse_join_link(link)
            .ok()
            .map(|(room, _)| room)
    }

    /// Real occupied transmitter slots in the chosen destination room: the
    /// owner admission authority (with TTL expiry and exit release),
    /// joined-session room-full state, or local sessions in that room —
    /// whichever is highest, never a guess. Occupancy of other rooms (e.g. a
    /// full fixed room) does not block pasting an invite to a room with slots.
    fn transmissores_ativos_na_sala(&self, destino: Option<&crate::session::Room>) -> usize {
        let now = crate::platform::clock::now_secs();
        let owner_present = self.owner.as_ref();
        let fixed_room = owner_present.map(|o| o.room());
        let Some(alvo) = destino.or(fixed_room) else {
            let join_full = self.sessions.iter().any(|s| {
                matches!(
                    s.admission_state(),
                    Some(crate::relay::TransmitterState::RoomFull)
                )
            });
            return self.sessions.len().max(if join_full {
                crate::relay::MAX_TRANSMITTER_SLOTS
            } else {
                0
            });
        };
        let owner_room = owner_present
            .filter(|o| o.room() == alvo)
            .and_then(|o| o.relay.as_ref())
            .and_then(|r| r.admission())
            .map(|a| a.occupied(now))
            .unwrap_or(0);
        let local = self.sessions.iter().filter(|s| &s.room == alvo).count();
        let join_full = self.sessions.iter().any(|s| {
            &s.room == alvo
                && matches!(
                    s.admission_state(),
                    Some(crate::relay::TransmitterState::RoomFull)
                )
        });
        owner_room.max(local).max(if join_full {
            crate::relay::MAX_TRANSMITTER_SLOTS
        } else {
            0
        })
    }

    /// Without an invite, a start with a live local share already on the fixed
    /// room will open an ephemeral room (the fixed lease/owner is in use). In
    /// that case the fixed room's occupancy must not block the new share.
    fn inicio_sem_convite_abre_sala_efemera(&self) -> bool {
        if self.sala_convite_destino().is_some() {
            return false;
        }
        let fixed = self
            .owner
            .as_ref()
            .map(|owner| owner.room())
            .or(self.cfg.room.as_ref());
        fixed.is_some_and(|fixed| self.sessions.iter().any(|session| &session.room == fixed))
    }

    fn transmissores_ativos(&self) -> usize {
        if self.replacing_share.is_some() {
            return 0;
        }
        let destino = self.sala_convite_destino();
        if destino.is_none() && self.inicio_sem_convite_abre_sala_efemera() {
            return 0;
        }
        self.transmissores_ativos_na_sala(destino.as_ref())
    }

    fn motivo_bloqueio_inicio(&self) -> Option<BloqueioInicio> {
        bloqueio_inicio(
            &self.cfg.source,
            &self.monitors,
            &self.windows,
            &self.webcams,
            self.transmissores_ativos(),
        )
    }

    fn motivo_bloqueio_inicio_na_aba(&self, aba: FonteAba) -> Option<BloqueioInicio> {
        let bloqueio = self.motivo_bloqueio_inicio();
        if bloqueio.is_some() {
            return bloqueio;
        }
        bloqueio_aba_vazia(&self.cfg.source, aba, self.contagem_aba(aba) == 0)
    }

    fn pode_iniciar(&self) -> bool {
        self.motivo_bloqueio_inicio().is_none() && !self.share_pending()
    }

    fn iniciar_transmissao(&mut self) -> bool {
        if !self.pode_iniciar() {
            return false;
        }
        self.parar_preview_webcam();
        self.start();
        true
    }

    fn iniciar_transmissao_na_aba(&mut self, aba: FonteAba) -> bool {
        if self.motivo_bloqueio_inicio_na_aba(aba).is_some() || self.share_pending() {
            return false;
        }
        self.parar_preview_webcam();
        self.start();
        true
    }

    fn sair_escolher(&mut self) {
        self.parar_preview_webcam();
        self.adding_share = false;
        self.replacing_share = None;
        self.voltar();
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
        let pc_on = self.audio_app_controls_enabled();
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
        if !pc_on {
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
                        if audio_action_button(ui, "Excluir", warn()).clicked() {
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
        if audio_action_button(ui, show_label, acc()).clicked() {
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

    /// Primary copy action of 1.1: copies the fixed invite and shows
    /// "COPIADO!" for the existing ~2 s feedback window (with a scheduled
    /// repaint so an idle window still reverts the label).
    fn invite_copy_button(&mut self, ui: &mut egui::Ui, link: &str) -> egui::Response {
        let copied = self.was_copied(link);
        let (glyph, label) = if copied {
            ("\u{E73E}", "COPIADO!")
        } else {
            ("\u{E8C8}", "COPIAR LINK")
        };
        let resp = cyan_button(ui, Some(glyph), label, 50.0, false);
        if resp.clicked() {
            self.copy(ui, link);
            ui.ctx().request_repaint_after(Duration::from_secs(2));
        }
        if copied && let Some((_, at)) = &self.copied {
            let left = Duration::from_secs(2).saturating_sub(at.elapsed());
            if !left.is_zero() {
                ui.ctx().request_repaint_after(left);
            }
        }
        resp
    }

    /// 1.1 invite card: the persisted fixed room invite with cyan HUD brackets,
    /// chamfered link box, cyan COPIAR LINK action and permanent-link note.
    fn fixed_invite_card(&mut self, ui: &mut egui::Ui, link: &str) -> egui::Response {
        let mut button = None;
        let card = ChamferFrame::new(surface())
            .cut(CHAMFER_LG)
            .stroke(Stroke::new(1.0, line()))
            .margin(Margin::same(fluid(ui.ctx(), 18.0, 24.0) as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 14.0;
                ui.horizontal(|ui| {
                    ui.label(hud_label("LINK FIXO DA SALA", 11.0, muted_fg()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        egui::Frame::new()
                            .fill(s2())
                            .stroke(Stroke::new(1.0, line()))
                            .corner_radius(CORNER_RADIUS)
                            .inner_margin(Margin::symmetric(10, 3))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(hud_label(
                                    "O LINK É FIXO — VALE PARA SEMPRE.",
                                    11.0,
                                    muted_fg(),
                                ));
                                ui.label(icon(I_LOCK, 13.0, info()));
                            });
                    });
                });
                let row = vec2(ui.available_width(), 50.0);
                let layout = egui::Layout::right_to_left(egui::Align::Center);
                ui.allocate_ui_with_layout(row, layout, |ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    button = Some(self.invite_copy_button(ui, link));
                    link_field(ui, link, ui.available_width(), 50.0);
                });
            });
        paint_hud_brackets(ui.painter(), card.response.rect, 12.0, 2.0, info());
        button.unwrap_or_else(|| ui.allocate_response(vec2(1.0, 1.0), Sense::hover()))
    }

    /// Real signaling connectivity: live sessions' broker status, else the
    /// fixed-room owner publisher's. Never inferred from the invite existing.
    fn sinalizacao_status(&self) -> Option<(usize, usize)> {
        if let Some(status) = self.sessions.first().and_then(|s| s.relay_status()) {
            return Some(status);
        }
        let connected = self.owner.as_ref()?.relay_connected()?;
        let guard = connected.lock().ok()?;
        Some((guard.iter().filter(|ok| **ok).count(), guard.len()))
    }

    /// 1.1 Início: HUD console with lime tactical grid + ambient pool,
    /// fixed invite with cyan HUD brackets and copy feedback, giant
    /// chamfered TRANSMITIR CTA ([ENTER]) and real telemetry footer.
    fn inicio(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let link = self.fixed_invite();
        let online = link.is_some();
        let rede = EstadoRede::da_sinalizacao(self.sinalizacao_status());
        let mut transmitir = None;
        let (header, body, footer) = page_rects(ui, footer_height(ui.ctx()));
        paint_tactical_bg(ui, vec2(0.5, 0.42), accent(), 1.0);
        page_header(ui, header, None, |ui| {
            self.header_settings(ui);
            status_badge(
                ui,
                if online {
                    BadgeState::Online
                } else {
                    rede.badge(false)
                },
            );
            self.header_assistir(ui);
        });
        let mut rodape = format!(
            "{} ASSISTINDO · {}",
            self.sessions
                .iter()
                .map(|s| s.hub.peers().iter().filter(|p| p.connected).count())
                .sum::<usize>(),
            rede.rotulo()
        );
        let peers: Vec<PeerInfo> = self
            .sessions
            .iter()
            .flat_map(|s| s.hub.peers())
            .filter(|p| p.connected)
            .collect();
        if !peers.is_empty() {
            let extra = if peers
                .iter()
                .all(|p| p.route.to_lowercase().contains("local"))
            {
                "REDE LOCAL"
            } else if peers.iter().any(|p| !p.route.trim().is_empty()) {
                "P2P DIRETO"
            } else {
                "INDISPONÍVEL"
            };
            rodape.push_str(" · ");
            rodape.push_str(extra);
        }
        page_footer(ui, footer, Some(info()), &rodape, version_label);
        centered_page(ui, body, "share-inicio", 672.0, |ui| {
            let ctx = ui.ctx().clone();
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(dt("SUA SALA ESTÁ PRONTA", fluid(&ctx, 36.0, 52.0)).color(text()));
            ui.add_space(8.0);
            ui.label(muted(
                "Mande o link no grupo. Quem clicar entra direto.",
                fluid(&ctx, 15.0, 17.0),
            ));
            ui.add_space(fluid(&ctx, 22.0, 32.0));
            if let Some(link) = &link {
                let _ = self.fixed_invite_card(ui, link);
            } else {
                ChamferFrame::new(surface())
                    .cut(CHAMFER_LG)
                    .stroke(Stroke::new(1.0, line()))
                    .margin(Margin::same(24))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 8.0;
                        ui.label(dt("SALA FIXA INDISPONÍVEL", 16.0).color(muted_fg()));
                        ui.label(muted(
                            "Não foi possível preparar o convite fixo nesta janela. Você ainda pode transmitir por um link novo.",
                            13.0,
                        ));
                    });
            }
            ui.add_space(fluid(&ctx, 26.0, 40.0));
            let atalho = if self.hotkey_ok {
                "Ctrl + Shift + L inicia e para"
            } else if cfg!(target_os = "linux") {
                "Atalhos: veja Configurações"
            } else {
                "Atalho em uso por outro app"
            };
            let cta = transmitir_cta(ui).on_hover_text(atalho);
            if cta.clicked() {
                self.escolher();
            }
            transmitir = Some(cta);
            ui.add_space(12.0);
            ui.label(
                RichText::new("Você escolhe a tela no próximo passo")
                    .size(13.0)
                    .color(text()),
            );
            ui.add_space(14.0);
            if ghost(ui, "\u{E7FC}  Jogo em foco", 30.0)
                .on_hover_text(
                    "Ctrl + Shift + G: detecta a janela/jogo em foco + áudio do processo e copia o link na hora",
                )
                .clicked()
            {
                self.start_smart_game(&ctx);
            }
        });
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            self.escolher();
        }
        transmitir.unwrap_or_else(|| ui.allocate_response(vec2(1.0, 1.0), Sense::hover()))
    }

    /// 1.1 Início legado mantido apenas como referência morta.
    #[allow(dead_code)]
    fn inicio_legacy(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let link = self.fixed_invite();
        let online = link.is_some();
        let rede = EstadoRede::da_sinalizacao(self.sinalizacao_status());
        let mut transmitir = None;
        egui::Frame::new()
            .inner_margin(Margin::symmetric(30, 26))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("share-inicio")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        let avail = ui.available_width();
                        let side = ((avail - 820.0) * 0.5).max(0.0);
                        ui.horizontal_top(|ui| {
                            ui.add_space(side);
                            ui.vertical(|ui| {
                                ui.set_width((avail - side * 2.0).clamp(260.0, 820.0));
                                ui.spacing_mut().item_spacing.y = 8.0;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 10.0;
                                    status_badge(ui, rede.badge(online));
                                    ui.label(muted(
                                        if online {
                                            "SALA FIXA · CONVITE PRONTO"
                                        } else {
                                            "SALA FIXA · SEM CONVITE"
                                        },
                                        11.5,
                                    ));
                                });
                                ui.add_space(10.0);
                                ui.label(dt("SUA SALA ESTÁ PRONTA", 36.0).color(text()));
                                ui.label(muted(
                                    "Mande o link no grupo. Quem clicar entra direto.",
                                    15.0,
                                ));
                                ui.add_space(18.0);
                                if let Some(link) = &link {
                                    let _ = self.fixed_invite_card(ui, link);
                                } else {
                                    ChamferFrame::new(surface())
                                        .margin(Margin::symmetric(22, 20))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.label(
                                                dt("SALA FIXA INDISPONÍVEL", 13.0)
                                                    .color(muted_fg()),
                                            );
                                            ui.label(muted(
                                                "Não foi possível preparar o convite fixo nesta janela. Você ainda pode transmitir por um link novo.",
                                                13.0,
                                            ));
                                        });
                                }
                                ui.add_space(18.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 12.0;
                                    let resp = ui.add_sized(vec2(260.0, 48.0), |ui: &mut egui::Ui| {
                                        ghost(ui, "\u{E93E}  TRANSMITIR", 48.0)
                                    });
                                    if resp.clicked() {
                                        self.escolher();
                                    }
                                    transmitir = Some(resp);
                                    if ghost(ui, "\u{E7FC}  Jogo em foco", 36.0)
                                        .on_hover_text(
                                            "Ctrl + Shift + G: detecta a janela/jogo em foco + áudio do processo e copia o link na hora",
                                        )
                                        .clicked()
                                    {
                                        let ctx = ui.ctx().clone();
                                        self.start_smart_game(&ctx);
                                    }
                                });
                                ui.label(muted("Você escolhe a tela no próximo passo.", 12.5));
                                ui.add_space(20.0);
                                let n: usize = self
                                    .sessions
                                    .iter()
                                    .map(|s| s.hub.peers().iter().filter(|p| p.connected).count())
                                    .sum();
                                ui.label(
                                    RichText::new(format!(
                                        "{n} ASSISTINDO · {}",
                                        rede.rotulo()
                                    ))
                                    .font(FontId::new(11.5, mono()))
                                    .color(muted_fg()),
                                );
                            });
                        });
                    });
            });
        transmitir.unwrap_or_else(|| ui.allocate_response(vec2(1.0, 1.0), Sense::hover()))
    }

    pub(super) fn ready(&mut self, ui: &mut egui::Ui) {
        match self.tela() {
            Tela::Escolher => {
                let _ = self.escolher_tela(ui);
            }
            _ => {
                let _ = self.inicio(ui);
            }
        }
    }

    /// 1.2 Escolher tela + webcam: source cards on the left, transmission
    /// configuration and the guarded ENTRAR AO VIVO on the right.
    /// 2.0 Escolher o que transmitir: Stitch picker with PASSO 2/2,
    /// TELAS/JANELAS segmented grid, WEBCAM panel (mirrored preview,
    /// deterministic cleanup), per-app audio section, bottom dock with
    /// ÁUDIO DO PC toggle, simulcast telemetry and ENTRAR AO VIVO → CTA.
    fn escolher_tela(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let mut start_clicked = false;
        let mut start_resp = None;
        let mut dock_audio_toggle = false;
        let mut pick: Option<SourceChoice> = None;
        let mut refresh_now = false;
        #[allow(unused_mut)]
        let mut forget_saved = false;
        let mut convite_click = false;
        let pc_on = self.audio_app_controls_enabled();
        let preset = self.preset();
        let simulcast = simulcast_telemetria(preset);
        let aviso_soft =
            aviso_software_previsao(self.sessions.iter().find_map(|s| s.encoder_warning()));
        let aba_inicial = match self.cfg.source {
            SourceChoice::Window(_) => FonteAba::Janelas,
            SourceChoice::Webcam(_) => FonteAba::Webcam,
            SourceChoice::Monitor(_) => FonteAba::Telas,
        };
        let aba_ui = aba_salva(ui).unwrap_or(aba_inicial);
        let bloqueio = self.motivo_bloqueio_inicio_na_aba(aba_ui);
        let pending = self.share_pending();
        let pode = bloqueio.is_none() && !pending;
        let ctx_clone = ui.ctx().clone();
        let dock_h = fluid(&ctx_clone, 78.0, 92.0);
        let margem = page_margin(&ctx_clone);
        let (header, body, dock) = page_rects(ui, dock_h);
        paint_tactical_bg(ui, vec2(0.36, 0.38), accent(), 0.8);
        let brand_x = margem + 130.0;
        let brand = page_header_at(ui, header, brand_x, None, |ui| {
            let rede = EstadoRede::da_sinalizacao(self.sinalizacao_status());
            status_badge(ui, rede.badge(pode));
            ui.label(hud_label("PASSO 2/2", 12.0, muted_fg()));
        });
        let do_voltar = back_button(ui, header).clicked();
        ui.painter().rect_filled(dock, 0.0, surface());
        ui.painter()
            .hline(dock.x_range(), dock.top() + 0.5, Stroke::new(1.0, line()));
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(dock.shrink2(vec2(margem, 0.0)))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                let mut st = pc_on;
                if tactile_switch(ui, &mut st, accent(), true).changed() && st != pc_on {
                    dock_audio_toggle = true;
                }
                ui.allocate_ui(vec2(250.0, 44.0), |ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let label = format!("ÁUDIO DO PC · {}", if st { "ON" } else { "OFF" });
                        let cor = if st { accent() } else { muted_fg() };
                        let botao = egui::Button::new(hud_label(label, 12.0, cor)).frame(false);
                        if ui.add(botao).clicked() {
                            dock_audio_toggle = true;
                        }
                        ui.label(muted(
                            if st {
                                "Seus amigos ouvem o som do jogo"
                            } else {
                                "Só vídeo, sem som."
                            },
                            13.0,
                        ));
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let cta = ui
                        .add_enabled_ui(pode, |ui| primary(ui, "ENTRAR AO VIVO →"))
                        .inner;
                    start_clicked = cta.clicked();
                    start_resp = Some(cta);
                    ui.add(egui::Label::new(hud_label(&simulcast, 12.0, info())).truncate())
                        .on_hover_text(
                            "Outras pessoas da sala também podem transmitir ao mesmo tempo.",
                        );
                });
            },
        );

        let conteudo = body.shrink2(vec2(margem, 0.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(conteudo), |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("picker-main")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        ui.add_space(fluid(&ctx_clone, 16.0, 32.0));
                        let mut aba = aba_ui;
                        ui.horizontal(|ui| {
                            ui.label(
                                dt("O QUE VOCÊ VAI MOSTRAR?", fluid(&ctx_clone, 26.0, 36.0))
                                    .color(text()),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let mut idx = usize::from(aba == FonteAba::Janelas);
                                ui.allocate_ui(vec2(228.0, 38.0), |ui| {
                                    segmented(ui, &["TELAS", "JANELAS"], &mut idx);
                                });
                                let nova = if idx == 1 {
                                    FonteAba::Janelas
                                } else {
                                    FonteAba::Telas
                                };
                                if nova != aba {
                                    aba = nova;
                                    salvar_aba(ui, aba);
                                }
                            });
                        });
                        ui.add_space(fluid(&ctx_clone, 14.0, 28.0));
                        if let Some(b) = bloqueio {
                            banner_aviso(ui, b.mensagem());
                            ui.add_space(6.0);
                        }
                        if pending {
                            ui.label(muted(
                                "Escolha a tela no seletor do sistema…",
                                12.5,
                            ));
                            ui.add_space(6.0);
                        }
                        let gap = 18.0;
                        let avail = ui.available_width().max(320.0);
                        let right_w = ((avail - gap) / 3.0).max(250.0);
                        let left_w = avail - gap - right_w;
                        let topo = ui.cursor().min;
                        let fim_esq = coluna(ui, topo, left_w, |ui| {
                                ui.spacing_mut().item_spacing.y = 10.0;
                                if aba == FonteAba::Janelas {
                                    let janelas = self.cartoes_fonte(FonteAba::Janelas);
                                    ui.label(
                                        RichText::new(format!(
                                            "JANELAS ABERTAS · {} DETECTADAS",
                                            janelas.len()
                                        ))
                                        .font(FontId::new(10.5, mono()))
                                        .color(muted_fg()),
                                    );
                                    if janelas.is_empty() {
                                        egui::Frame::new()
                                            .fill(surface())
                                            .stroke(Stroke::new(1.0, border()))
                                            .corner_radius(4.0)
                                            .inner_margin(Margin::symmetric(18, 18))
                                            .show(ui, |ui| {
                                                ui.label(muted(
                                                    "Nenhuma janela aberta. Abra o jogo ou app e toque em Atualizar fontes.",
                                                    13.0,
                                                ));
                                            });
                                    } else if let Some(c) = grade_fontes(ui, &janelas, 3) {
                                        pick = Some(c);
                                    }
                                } else {
                                    let telas = self.cartoes_fonte(FonteAba::Telas);
                                    ui.label(
                                        RichText::new(format!(
                                            "TELAS DETECTADAS · {}",
                                            telas.len()
                                        ))
                                        .font(FontId::new(10.5, mono()))
                                        .color(muted_fg()),
                                    );
                                    if telas.is_empty() {
                                        egui::Frame::new()
                                            .fill(surface())
                                            .stroke(Stroke::new(1.0, border()))
                                            .corner_radius(4.0)
                                            .inner_margin(Margin::symmetric(18, 18))
                                            .show(ui, |ui| {
                                                ui.label(muted(
                                                    "Nenhuma tela encontrada. Abra uma janela ou escolha a aba Janelas.",
                                                    13.0,
                                                ));
                                            });
                                    } else if let Some(c) = grade_fontes(ui, &telas, 2) {
                                        pick = Some(c);
                                    }
                                }
                                ui.add_space(6.0);
                                section(ui, "ÁUDIO DO PC", "o que seus amigos ouvem", |ui| {
                                    self.audio_picker(ui)
                                });
                                section(
                                    ui,
                                    "QUALIDADE",
                                    "cai sozinha se a rede de alguém não aguentar",
                                    |ui| {
                                        self.quality(ui);
                                        self.capture_options(ui);
                                    },
                                );
                                if let Some(aviso) = &aviso_soft {
                                    banner_aviso(ui, aviso);
                                }
                                section(
                                            ui,
                                            "TRANSMITIR PARA OUTRA SALA",
                                            "com o link do dono",
                                            |ui| {
                                                ui.add(
                                                    egui::TextEdit::singleline(
                                                        &mut self.join_link_draft,
                                                    )
                                                    .hint_text(
                                                        "instscreen://sala/…#t=…&k=…",
                                                    )
                                                    .desired_width(f32::INFINITY)
                                                    .font(egui::TextStyle::Monospace)
                                                    .margin(vec2(12.0, 11.0)),
                                                );
                                                ui.add_space(6.0);
                                                let pode_convite = bloqueio.is_none() && !pending;
                                                let convite = ui
                                                    .add_enabled_ui(pode_convite, |ui| {
                                                        ghost(
                                                            ui,
                                                            "Entrar como transmissor",
                                                            36.0,
                                                        )
                                                    })
                                                    .inner;
                                                if convite.clicked()
                                                    && pode_convite
                                                    && !self
                                                        .join_link_draft
                                                        .trim()
                                                        .is_empty()
                                                {
                                                    convite_click = true;
                                                }
                                                ui.label(muted(
                                                    "Você pede uma vaga ao dono da sala; nada é enviado enquanto ela não for concedida.",
                                                    12.5,
                                                ));
                                            },
                                        );
                                #[cfg(target_os = "linux")]
                                {
                                    let saved = !self.cfg.screencast_tokens.is_empty()
                                        || self
                                            .cfg
                                            .screencast_window_token
                                            .is_some();
                                    if saved {
                                        ui.add_space(4.0);
                                        if ghost(
                                            ui,
                                            "Esquecer seleções salvas",
                                            30.0,
                                        )
                                        .on_hover_text(
                                            "O seletor do sistema volta a perguntar a tela na próxima vez",
                                        )
                                        .clicked()
                                        {
                                            forget_saved = true;
                                        }
                                    }
                                }
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    if ghost(
                                        ui,
                                        "\u{E72C}  Atualizar fontes",
                                        30.0,
                                    )
                                    .on_hover_text(
                                        "Procura de novo monitores, janelas e câmeras",
                                    )
                                    .clicked()
                                    {
                                        refresh_now = true;
                                    }
                                    ui.label(muted(
                                        "Outras pessoas da sala também podem transmitir ao mesmo tempo.",
                                        12.5,
                                    ));
                                });
                            });
                        let fim_dir = coluna(ui, topo + vec2(left_w + gap, 0.0), right_w, |ui| {
                                ChamferFrame::new(surface())
                                    .cut(CHAMFER_LG)
                                    .stroke(Stroke::new(1.0, line()))
                                    .margin(Margin::symmetric(16, 16))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        self.webcam_card(ui, "picker");
                                    });
                            });
                        ui.allocate_rect(
                            Rect::from_min_max(topo, pos2(topo.x + avail, fim_esq.max(fim_dir))),
                            Sense::hover(),
                        );
                    });
            });

        if let Some(choice) = pick {
            self.selecionar(choice);
        }
        if dock_audio_toggle {
            self.set_audio_pc_enabled(!pc_on);
        }
        if refresh_now {
            self.refresh_sources(&ctx_clone);
        }
        if forget_saved {
            #[cfg(target_os = "linux")]
            crate::capture::forget_selections(&mut self.cfg);
            self.cfg.save();
        }
        if convite_click {
            self.iniciar_transmissao_na_aba(aba_ui);
        }
        // Last, so the webcam card above cannot reopen the preview in this frame.
        if brand.clicked() {
            self.parar_preview_webcam();
            self.ir_para_aba(super::Intencao::Inicio);
        }
        if do_voltar {
            self.sair_escolher();
        }
        if start_clicked {
            self.iniciar_transmissao_na_aba(aba_ui);
        }
        start_resp.unwrap_or_else(|| ui.allocate_response(vec2(1.0, 1.0), Sense::hover()))
    }

    /// Escolher tela legado mantido apenas como referência morta.
    #[allow(dead_code)]
    fn escolher_tela_legacy(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let mut start_clicked = false;
        let mut start_resp = None;
        let mut do_voltar = false;
        let (sel_title, sel_sub) = self.source_caption();
        let sel_glyph = match self.cfg.source {
            SourceChoice::Window(_) => I_WINDOW,
            SourceChoice::Webcam(_) => I_WEBCAM,
            _ => I_MONITOR,
        };
        let preset_label = preset_camada_label(self.preset());
        let aviso_soft =
            aviso_software_previsao(self.sessions.iter().find_map(|s| s.encoder_warning()));
        let bloqueio = self.motivo_bloqueio_inicio();
        let pending = self.share_pending();
        let pode = bloqueio.is_none() && !pending;

        egui::Panel::right("picker-rack")
            .resizable(false)
            .exact_size(if ui.available_width() > 900.0 {
                380.0
            } else {
                330.0
            })
            .frame(egui::Frame::new().fill(s1()).stroke(Stroke::new(1.0, line())))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("picker-rack")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 10.0;
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            ui.vertical(|ui| {
                                ui.set_width((ui.available_width() - 10.0).max(120.0));
                                if let Some(b) = bloqueio {
                                    banner_aviso(ui, b.mensagem());
                                }
                                section(
                                    ui,
                                    "WEBCAM",
                                    "prévia e faixa de câmera",
                                    |ui| self.webcam_card(ui, "picker"),
                                );
                                section(ui, "TRANSMISSÃO", "passo 2 de 2", |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        ui.label(icon(sel_glyph, 22.0, accent()));
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.add(
                                                egui::Label::new(sb(&sel_title, 15.0)).truncate(),
                                            );
                                            ui.add(
                                                egui::Label::new(muted(&sel_sub, 12.5))
                                                    .truncate(),
                                            );
                                        });
                                    });
                                    ui.label(
                                        RichText::new(&preset_label)
                                            .font(FontId::new(11.5, mono()))
                                            .color(muted_fg()),
                                    );
                                });
                                section(ui, "ÁUDIO DO PC", "", |ui| self.audio_picker(ui));
                                section(
                                    ui,
                                    "QUALIDADE",
                                    "cai sozinha se a rede de alguém não aguentar",
                                    |ui| self.quality(ui),
                                );
                                section(ui, "CAPTURA", "", |ui| self.capture_options(ui));
                                if let Some(aviso) = &aviso_soft {
                                    banner_aviso(ui, aviso);
                                }
                                if pending {
                                    ui.label(muted(
                                        "Escolha a tela no seletor do sistema…",
                                        12.5,
                                    ));
                                }
                                let start = ui.add_enabled_ui(pode, |ui| {
                                    let resp = ui.add_sized(
                                        vec2(ui.available_width(), 44.0),
                                        |ui: &mut egui::Ui| primary(ui, "\u{E93E}  ENTRAR AO VIVO"),
                                    );
                                    if resp.clicked() {
                                        start_clicked = true;
                                    }
                                    resp
                                });
                                start_resp = Some(start.inner);
                                ui.label(muted(
                                    "Você pode parar quando quiser. Outras pessoas da sala também podem transmitir ao mesmo tempo.",
                                    12.0,
                                ));
                                section(
                                    ui,
                                    "TRANSMITIR PARA OUTRA SALA",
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
                                        let pode_convite = self.pode_iniciar();
                                        let convite = ui
                                            .add_enabled_ui(pode_convite, |ui| {
                                                ghost(ui, "Entrar como transmissor", 36.0)
                                            })
                                            .inner;
                                        if convite.clicked()
                                            && pode_convite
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
                                ui.add_space(6.0);
                            });
                        });
                    });
            });

        egui::Frame::new()
            .inner_margin(Margin::symmetric(24, 18))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("picker-left")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(dt("ESCOLHA O QUE TRANSMITIR", 28.0).color(text()));
                                ui.label(muted(
                                    "A seleção vale para esta transmissão. Você entra ao vivo no próximo passo.",
                                    13.0,
                                ));
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ghost(ui, "Voltar", 32.0).clicked() {
                                        do_voltar = true;
                                    }
                                },
                            );
                        });
                        ui.add_space(14.0);
                        let aba_inicial = aba_salva(ui).unwrap_or(match self.cfg.source {
                            SourceChoice::Webcam(_) => FonteAba::Webcam,
                            SourceChoice::Window(_) => FonteAba::Janelas,
                            SourceChoice::Monitor(_) => FonteAba::Telas,
                        });
                        let mut aba = aba_inicial;
                        let labels = [
                            format!("TELAS ({})", self.contagem_aba(FonteAba::Telas)),
                            format!("JANELAS ({})", self.contagem_aba(FonteAba::Janelas)),
                            format!("WEBCAM ({})", self.contagem_aba(FonteAba::Webcam)),
                        ];
                        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                        let mut idx = aba.indice();
                        segmented(ui, &refs, &mut idx);
                        let nova = FonteAba::de_indice(idx);
                        if nova != aba {
                            aba = nova;
                            salvar_aba(ui, aba);
                        }
                        ui.add_space(14.0);
                        let cards = self.cartoes_fonte(aba);
                        let mut pick = None;
                        if cards.is_empty() {
                            egui::Frame::new()
                                .fill(surface())
                                .stroke(Stroke::new(1.0, border()))
                                .corner_radius(4)
                                .inner_margin(Margin::symmetric(18, 18))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    let msg = match aba {
                                        FonteAba::Telas => {
                                            "Nenhuma tela encontrada. Abra uma janela ou escolha a aba Janelas."
                                        }
                                        FonteAba::Janelas => {
                                            "Nenhuma janela aberta. Abra o jogo ou app e toque em Atualizar fontes."
                                        }
                                        FonteAba::Webcam => {
                                            "Nenhuma webcam encontrada. A transmissão só de tela continua disponível nas abas Telas ou Janelas."
                                        }
                                    };
                                    ui.label(muted(msg, 13.0));
                                });
                        } else if ui.available_width() < 360.0 {
                            // Narrow fallback: compact source rows stay usable
                            // when the two-column cards would be cramped.
                            for card in &cards {
                                let thumb = match &card.thumb {
                                    CartaoThumb::Tex(t) => Thumb::Tex(t),
                                    CartaoThumb::Icon(g) => Thumb::Placeholder(g),
                                };
                                let resp = source_row(
                                    ui,
                                    card.selecionado,
                                    &card.titulo,
                                    &card.detalhe,
                                    thumb,
                                );
                                if resp.clicked() {
                                    pick = Some(card.choice.clone());
                                }
                                ui.add_space(6.0);
                            }
                        } else {
                            let cols = if ui.available_width() >= 520.0 { 2 } else { 1 };
                            let gap = 14.0;
                            let card_w = ((ui.available_width()
                                - gap * (cols - 1) as f32)
                                / cols as f32)
                                .max(180.0);
                            for (row_idx, row) in cards.chunks(cols).enumerate() {
                                if row_idx > 0 {
                                    ui.add_space(gap);
                                }
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = gap;
                                    for card in row {
                                        let resp = cartao_fonte_widget(ui, card, card_w);
                                        if resp.clicked() {
                                            pick = Some(card.choice.clone());
                                        }
                                    }
                                });
                            }
                        }
                        if let Some(choice) = pick {
                            self.selecionar(choice);
                        }
                        if aba == FonteAba::Webcam && !self.webcams.is_empty() {
                            ui.add_space(12.0);
                            self.webcam_combo(ui, "picker-cam");
                        }
                        #[cfg(target_os = "linux")]
                        {
                            let saved = !self.cfg.screencast_tokens.is_empty()
                                || self.cfg.screencast_window_token.is_some();
                            if saved {
                                ui.add_space(12.0);
                                if ghost(ui, "Esquecer seleções salvas", 30.0)
                                    .on_hover_text(
                                        "O seletor do sistema volta a perguntar a tela na próxima vez",
                                    )
                                    .clicked()
                                {
                                    #[cfg(target_os = "linux")]
                                    crate::capture::forget_selections(&mut self.cfg);
                                    self.cfg.save();
                                }
                            }
                        }
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if ghost(ui, "\u{E72C}  Atualizar fontes", 30.0)
                                .on_hover_text("Procura de novo monitores, janelas e câmeras")
                                .clicked()
                            {
                                let ctx = ui.ctx().clone();
                                self.refresh_sources(&ctx);
                            }
                            ui.label(muted(
                                "Outras pessoas da sala também podem transmitir ao mesmo tempo.",
                                12.5,
                            ));
                        });
                    });
            });

        if do_voltar {
            self.sair_escolher();
        }
        if start_clicked {
            self.iniciar_transmissao();
        }
        start_resp.unwrap_or_else(|| ui.allocate_response(vec2(1.0, 1.0), Sense::hover()))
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

    fn preview_rect(ui: &mut egui::Ui, reserva: f32) -> Rect {
        let w = ui.available_width();
        let h = (w * 9.0 / 16.0).min((ui.available_height() - reserva).max(120.0));
        let (r, _) = ui.allocate_exact_size(vec2(h * 16.0 / 9.0, h), Sense::hover());
        r
    }

    fn webcam_source_para_sessao(&self) -> Option<Source> {
        let nome = match &self.cfg.source {
            SourceChoice::Webcam(n) if !n.is_empty() => Some(n.as_str()),
            _ => self.cfg.webcam.as_deref().filter(|n| !n.is_empty()),
        };
        if let Some(nome) = nome
            && let Some(src) = self
                .webcams
                .iter()
                .find(|c| matches!(c, Source::Webcam { name, .. } if name == nome))
        {
            return Some(src.clone());
        }
        self.webcams
            .iter()
            .find(|c| matches!(c, Source::Webcam { .. }))
            .cloned()
    }

    /// 3.0 Transmitindo ao vivo: magenta-tinted tactical cockpit with LIVE
    /// badge, timer, 16:9 preview overlays and mirrored chamfered webcam PiP,
    /// 4 real telemetry cards, chamfered viewer list + cyan copy-link, and
    /// functional TROCAR TELA / ÁUDIO / WEBCAM / PARAR TRANSMISSÃO dock.
    pub(super) fn live(&mut self, ui: &mut egui::Ui) {
        if self.sessions.is_empty() {
            return;
        }
        if self.cur >= self.sessions.len() {
            self.cur = self.sessions.len() - 1;
        }
        let sessao_id = self.session_ids.get(self.cur).copied();
        self.live_sala_popover = super::popover_preso_a_sessao(self.live_sala_popover, sessao_id);
        self.live_options_popover =
            super::popover_preso_a_sessao(self.live_options_popover, sessao_id);
        let legacy_audio = self.note_session_legacy_audio_fallback(self.cur);
        let silent_audio = !legacy_audio && self.sessions[self.cur].is_audio_silent();
        let mut do_new_link = false;
        let mut do_retry = false;
        let mut do_pick: Option<usize> = None;
        let mut kick_id: Option<u64> = None;
        let mut do_copy: Option<String> = None;

        let (
            link,
            target_room,
            lan,
            peers,
            snap,
            relay,
            admission,
            private,
            hub_pending,
            started,
            size,
            enc,
            enc_state,
            qual,
            qual_webcam,
            warning,
            preview,
            on,
            audio_on,
            cam_on,
            live_frame,
            preview_err,
            sender_tracks,
        ) = {
            let Some(s) = self.sessions.get(self.cur) else {
                return;
            };
            let enc_state = s.encoder_state();
            let qual = qualidade_do_encoder(&enc_state);
            let qual_webcam = qualidade_webcam_sessao(s, s.tracks().0, &qual);
            let warning = enc_state.warning();
            let cam_on = s.webcam_enabled();
            (
                s.internet_link.clone(),
                s.room.clone(),
                s.lan_links.first().cloned(),
                s.hub.peers(),
                s.last.lock().unwrap().clone(),
                s.relay_status(),
                s.admission_state(),
                s.hub.private.load(std::sync::atomic::Ordering::Relaxed),
                s.hub.pending(),
                s.started,
                s.out_size(),
                s.encoder_label(),
                enc_state,
                qual,
                qual_webcam,
                warning,
                s.preview.clone(),
                s.preview_on(),
                s.audio_mode() != &crate::audio::AudioMode::Off,
                cam_on,
                if cam_on {
                    s.webcam_preview_frame()
                } else {
                    None
                },
                if cam_on {
                    s.webcam_preview_error()
                } else {
                    None
                },
                s.hub.sender_tracks(),
            )
        };
        let preview_result = self.sessions.get(self.cur).and_then(|s| {
            s.set_webcam_preview(if cam_on { Some("live") } else { None })
                .err()
        });
        if let Some(e) = preview_result {
            self.live_webcam_error = Some(format!("Prévia da webcam indisponível: {e:#}"));
        }
        if let Some(e) = self
            .sessions
            .get(self.cur)
            .and_then(|s| s.take_webcam_open_error())
        {
            self.live_webcam_error = Some(format!("Webcam indisponível: {e}"));
        }
        if !cam_on {
            self.webcam_live_tex = None;
        }
        let link_sala = link.clone().or_else(|| lan.clone());
        let hud = hud_valores(&snap, &peers);
        let fps_series: Vec<f32> = self.hist.iter().map(|s| s.fps).collect();
        let sent_series: Vec<f32> = self.hist.iter().map(|s| s.sent_mbps).collect();
        let p99_series: Vec<f32> = self.hist.iter().map(|s| s.p99).collect();
        let conectado_peer = peers.iter().any(|p| p.connected);
        let max_rtt = peers
            .iter()
            .filter(|p| p.connected)
            .filter_map(|p| p.rtt_ms)
            .max();
        let max_loss = peers
            .iter()
            .filter(|p| p.connected)
            .filter_map(|p| p.loss_pct)
            .fold(None, |acc: Option<f32>, v| {
                Some(acc.map_or(v, |a| a.max(v)))
            });
        let rede_nivel = signal_level_vivo(conectado_peer, max_rtt, max_loss);
        let enc_label = enc.clone();
        let (mut header, body, dock) = page_rects(ui, 79.0);
        if header.height() >= 72.0 {
            header = Rect::from_min_max(header.min, pos2(header.right(), header.top() + 81.0));
        }
        paint_tactical_grid(ui.painter(), ui.max_rect());
        paint_ambient_pool_vivo(ui.painter(), ui.max_rect(), vec2(0.36, 0.42), live(), 1.0);
        page_header(ui, header, None, |ui| {
            if live_gear_button(ui, "Configurações").clicked() {
                let tab = self.settings_tab;
                self.open_settings(tab);
            }
            live_clock(ui, &hms(started.elapsed()));
            live_ao_vivo_badge(ui);
            self.header_assistir(ui);
            if self.sessions.len() > 1 {
                for i in (0..self.sessions.len()).rev() {
                    let n = self.sessions[i]
                        .hub
                        .peers()
                        .iter()
                        .filter(|p| p.connected)
                        .count();
                    let label = format!("Tela {} · {n}", i + 1);
                    if toggle(ui, i == self.cur, &label, 28.0).clicked() {
                        do_pick = Some(i);
                    }
                }
            }
        });

        ui.painter().rect_filled(dock, 0.0, surface());
        ui.painter()
            .hline(dock.x_range(), dock.top() + 0.5, Stroke::new(1.0, line()));
        let mut habilidades = LiveDockAcoes::default();
        ui.scope_builder(egui::UiBuilder::new().max_rect(dock), |ui| {
            habilidades = live_dock(ui, audio_on, cam_on, sender_tracks.0);
        });
        let do_trocar = habilidades.trocar;
        let do_add_screen = habilidades.adicionar;
        let do_audio_toggle = habilidades.audio;
        let do_webcam_toggle = habilidades.webcam;
        let do_stop = habilidades.parar;
        if habilidades.opcoes
            && let Some(id) = sessao_id
        {
            self.live_options_popover = if self.live_options_popover == Some(id) {
                None
            } else {
                Some(id)
            };
        }
        let options_rect = habilidades.opcoes_rect;

        let ctx = ui.ctx().clone();
        let pad = fluid(&ctx, 14.0, 24.0);
        let col_gap = fluid(&ctx, 16.0, 24.0);
        let grid_w = (body.width() - pad * 2.0).min(1200.0);
        let grid = Rect::from_min_max(
            pos2(body.center().x - grid_w * 0.5, header.bottom() + pad),
            pos2(
                body.center().x + grid_w * 0.5,
                (dock.top() - pad).max(header.bottom() + pad + 80.0),
            ),
        );
        let rack_w = if grid_w > 900.0 {
            384.0
        } else {
            (grid_w * 0.36).clamp(340.0, 384.0)
        };
        let rack = Rect::from_min_max(pos2(grid.right() - rack_w, grid.top()), grid.max);
        let main = Rect::from_min_max(grid.min, pos2(rack.left() - col_gap, grid.bottom()));
        let gap = fluid(&ctx, 12.0, 20.0);

        ChamferFrame::new(surface())
            .stroke(Stroke::new(1.0, com_alfa(border(), 204)))
            .cut(CHAMFER_MD)
            .paint(ui, rack);
        let pend_sala = if private {
            nomes_pendentes_sala(&peers, &hub_pending)
        } else {
            Vec::new()
        };
        let janela_sala_aberta = sessao_id.is_some() && self.live_sala_popover == sessao_id;
        let mut sala_rect_out: Option<Rect> = None;
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(rack.shrink(fluid(&ctx, 14.0, 20.0))),
            |ui| {
                let inner = ui.max_rect();
                let p = ui.painter();
                let title = assistindo_titulo(&peers);
                let title_g = title_galley(p, &title, 18.0, 0.0, text());
                let badge_text = sala_badge_text(private, pend_sala.len(), janela_sala_aberta);
                let badge_w = live_sala_seal_width(ui, &badge_text);
                let badge_h = 23.0;
                let cabe_numa = title_g.size().x + 12.0 + badge_w <= inner.width();
                let header_h = if cabe_numa {
                    badge_h
                } else {
                    badge_h * 2.0 + 8.0
                };
                let badge_rect = if cabe_numa {
                    Rect::from_min_size(
                        pos2(inner.right() - badge_w, inner.top()),
                        vec2(badge_w, badge_h),
                    )
                } else {
                    Rect::from_min_size(
                        pos2(inner.right() - badge_w, inner.top() + badge_h + 8.0),
                        vec2(badge_w, badge_h),
                    )
                };
                p.galley(
                    pos2(
                        inner.left(),
                        inner.top() + ((badge_h - title_g.size().y).max(0.0) * 0.5),
                    ),
                    title_g,
                    text(),
                );
                let pendente_ativo = !pend_sala.is_empty() && !janela_sala_aberta;
                let selo = live_sala_seal_at(ui, badge_rect, &badge_text, pendente_ativo);
                if selo.clicked()
                    && let Some(id) = sessao_id
                {
                    self.live_sala_popover = if self.live_sala_popover == Some(id) {
                        None
                    } else {
                        Some(id)
                    };
                }
                sala_rect_out = Some(selo.rect);
                let line_y = inner.top() + header_h + 16.0;
                ui.painter()
                    .hline(inner.x_range(), line_y, Stroke::new(1.0, line()));
                let row_top = line_y + 20.0;
                let copy_rect = link_sala.as_ref().map(|_| {
                    Rect::from_min_size(
                        pos2(inner.left(), inner.bottom() - 47.0),
                        vec2(inner.width(), 47.0),
                    )
                });
                let list_bottom = copy_rect.map_or(inner.bottom(), |r| r.top() - 12.0);
                let list_rect = Rect::from_min_max(
                    pos2(inner.left(), row_top),
                    pos2(inner.right(), list_bottom.max(row_top + 40.0)),
                );
                let mut lista = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(list_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                egui::ScrollArea::vertical()
                    .id_salt("live-rack")
                    .auto_shrink(false)
                    .show(&mut lista, |ui| {
                        ui.spacing_mut().item_spacing.y = 12.0;
                        if peers.is_empty() {
                            ui.label(muted(
                                "Ninguém ainda. Mande o link para os amigos.",
                                14.0,
                            ));
                        }
                        for p in peers.iter().filter(|p| p.connected) {
                            peer_row_refinado(
                                ui,
                                p,
                                &enc_state,
                                snap.target_kbps,
                                &mut kick_id,
                            );
                        }
                        let pendentes = pendentes_contagem(&peers);
                        if pendentes > 0 {
                            ui.label(hud_label(
                                format!("CONECTANDO ({pendentes})"),
                                11.0,
                                muted_fg(),
                            ));
                            for p in peers.iter().filter(|p| !p.connected) {
                                peer_row_refinado(
                                    ui,
                                    p,
                                    &enc_state,
                                    snap.target_kbps,
                                    &mut kick_id,
                                );
                            }
                        }
                        if let Some(state) = &admission {
                            match state {
                                crate::relay::TransmitterState::Waiting => {
                                    ui.label(muted(
                                        "Aguardando o dono admitir esta tela — nada está sendo enviado.",
                                        11.5,
                                    ));
                                }
                                crate::relay::TransmitterState::RoomFull => {
                                    ui.label(
                                        RichText::new(
                                            "A sala está cheia (4 transmissores). Esta tela não está sendo enviada.",
                                        )
                                        .size(11.5)
                                        .color(warn()),
                                    );
                                    if ghost(ui, "Tentar de novo", 30.0).clicked() {
                                        do_retry = true;
                                    }
                                }
                                crate::relay::TransmitterState::Granted(_) => {
                                    ui.label(muted(
                                        "Admitido como transmissor desta sala.",
                                        11.5,
                                    ));
                                }
                            }
                        }
                        if legacy_audio {
                            audio_legacy_warning(ui);
                        }
                        if silent_audio {
                            audio_silent_warning(ui);
                        }
                    });
                if let (Some(copy_rect), Some(link)) = (copy_rect, link_sala.as_ref()) {
                    let copied = self.was_copied(link);
                    if live_room_copy_button(ui, copy_rect, copied, link).clicked() {
                        do_copy = Some(link.clone());
                    }
                    if copied && let Some((_, at)) = &self.copied {
                        let left = Duration::from_secs(2).saturating_sub(at.elapsed());
                        if !left.is_zero() {
                            ui.ctx().request_repaint_after(left);
                        }
                    }
                }
            },
        );

        ui.scope_builder(egui::UiBuilder::new().max_rect(main), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("live-main")
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let avail_w = main.width().max(280.0);
                    let cols = if avail_w < 520.0 { 2 } else { 4 };
                    let cards_h = if cols == 2 {
                        HUD_TELEMETRY_HEIGHT * 2.0 + LIVE_TELEMETRY_GAP
                    } else {
                        HUD_TELEMETRY_HEIGHT
                    };
                    let max_outer_h = (main.height() - gap - cards_h).max(120.0);
                    let preview_inner_w = (avail_w - 4.0).max(1.0);
                    let aspect_inner_h = (preview_inner_w * 9.0 / 16.0).round().max(1.0);
                    let aspect_outer_h = aspect_inner_h + 4.0;
                    let outer_h = aspect_outer_h.min(max_outer_h);
                    let outer_w = if outer_h < aspect_outer_h {
                        ((((outer_h - 4.0).max(1.0)) * 16.0 / 9.0).round() + 4.0).min(avail_w)
                    } else {
                        avail_w
                    };
                    let (slot, _) = ui.allocate_exact_size(vec2(avail_w, outer_h), Sense::hover());
                    let r = Rect::from_center_size(slot.center(), vec2(outer_w, outer_h));
                    let inner = r.shrink(2.0);
                    ChamferFrame::new(Color32::from_black_alpha(36))
                        .stroke(Stroke::NONE)
                        .cut(10.0)
                        .paint(ui, r.translate(vec2(0.0, 3.0)));
                    let pip = if cam_on {
                        let pip_w = (inner.width() * 0.40).clamp(120.0, 224.0);
                        let pip_h = (pip_w * 127.0 / 224.0).round().max(68.0);
                        Some(Rect::from_min_size(
                            pos2(inner.right() - 16.0 - pip_w, inner.bottom() - 56.0 - pip_h),
                            vec2(pip_w, pip_h),
                        ))
                    } else {
                        None
                    };
                    if on {
                        self.self_view
                            .paint(ui, crate::video::fit(inner, size.0, size.1), preview);
                    } else {
                        ui.painter()
                            .rect_filled(inner, 0.0, Color32::from_rgb(8, 8, 12));
                        let livre = if let Some(pip) = pip {
                            r.with_max_x(pip.left() - 16.0).with_min_x(inner.left())
                        } else {
                            r
                        };
                        let g = ui.painter().layout(
                            "Prévia desligada: \"Mostrar prévia\" exibe o que os amigos veem"
                                .into(),
                            FontId::proportional(13.0),
                            dim(),
                            (livre.width() - 40.0).max(80.0),
                        );
                        ui.painter().text(
                            livre.center() - vec2(0.0, 14.0),
                            Align2::CENTER_CENTER,
                            "\u{E890}",
                            FontId::new(34.0, icons()),
                            dim(),
                        );
                        ui.painter().galley(
                            livre.center() + vec2(-g.size().x * 0.5, 12.0),
                            g,
                            dim(),
                        );
                    }
                    let p = ui.painter().clone();
                    pintar_corte_chanfrado(&p, r, 10.0, bg());
                    ChamferFrame::new(Color32::TRANSPARENT)
                        .stroke(Stroke::new(2.0, com_alfa(live(), 191)))
                        .cut(10.0)
                        .paint(ui, r);
                    let tag_rect = Rect::from_min_size(
                        pos2(inner.left() + 16.0, inner.top() + 16.0),
                        vec2(160.0, 31.0),
                    );
                    p.rect(
                        tag_rect,
                        CORNER_RADIUS,
                        vidro_vivo(),
                        Stroke::new(1.0, border()),
                        egui::StrokeKind::Inside,
                    );
                    let dot = pos2(tag_rect.left() + 16.0, tag_rect.center().y);
                    p.circle_filled(dot, 4.0, live());
                    let tag_g = p.layout_no_wrap(
                        "PREVIEW AO VIVO".into(),
                        FontId::new(11.0, mono()),
                        cor_texto_vidro_vivo(),
                    );
                    p.galley(
                        pos2(
                            tag_rect.left() + 28.0,
                            tag_rect.center().y - tag_g.size().y * 0.5,
                        ),
                        tag_g,
                        cor_texto_vidro_vivo(),
                    );
                    let legenda = legenda_com_qualidade(&self.legenda_hud_sessao(), &qual);
                    let source_h = 33.0;
                    let max_label_w = (inner.width() - 32.0).max(80.0);
                    let padh = 12.0;
                    let icon_sz = 15.0;
                    let icon_gap = 8.0;
                    let avail_text = (max_label_w - padh * 2.0 - icon_sz - icon_gap).max(36.0);
                    let mut label_size = 11.0;
                    let mut label_g =
                        p.layout_no_wrap(legenda.clone(), FontId::new(label_size, mono()), text());
                    if label_g.size().x > avail_text {
                        let scale = avail_text / label_g.size().x;
                        label_size = (11.0 * scale).clamp(8.0, 11.0);
                        label_g = p.layout_no_wrap(
                            legenda.clone(),
                            FontId::new(label_size, mono()),
                            text(),
                        );
                    }
                    if label_g.size().x > avail_text {
                        let mut job = egui::text::LayoutJob::simple_singleline(
                            legenda.clone(),
                            FontId::new(label_size, mono()),
                            text(),
                        );
                        job.wrap = egui::text::TextWrapping::truncate_at_width(avail_text);
                        label_g = p.layout_job(job);
                    }
                    let label_w =
                        (label_g.size().x + padh * 2.0 + icon_sz + icon_gap).min(max_label_w);
                    let label_rect = Rect::from_min_size(
                        pos2(inner.left() + 16.0, inner.bottom() - 16.0 - source_h),
                        vec2(label_w, source_h),
                    );
                    p.rect(
                        label_rect,
                        CORNER_RADIUS,
                        vidro_vivo(),
                        Stroke::new(1.0, border()),
                        egui::StrokeKind::Inside,
                    );
                    let src_icon_g = p.layout_no_wrap(
                        "\u{E7F4}".into(),
                        FontId::new(icon_sz, icons()),
                        accent(),
                    );
                    p.galley(
                        pos2(
                            label_rect.left() + padh,
                            label_rect.center().y - src_icon_g.size().y * 0.5,
                        ),
                        src_icon_g,
                        accent(),
                    );
                    p.galley(
                        pos2(
                            label_rect.left() + padh + icon_sz + icon_gap,
                            label_rect.center().y - label_g.size().y * 0.5,
                        ),
                        label_g,
                        text(),
                    );
                    if let Some(pip_rect) = pip {
                        ChamferFrame::new(Color32::from_black_alpha(72))
                            .stroke(Stroke::NONE)
                            .cut(7.0)
                            .paint(ui, pip_rect.translate(vec2(0.0, 2.0)));
                        let pip_inner = pip_rect.shrink(1.0);
                        p.add(egui::Shape::convex_polygon(
                            chamfer_polygon(pip_inner, 6.0),
                            Color32::from_rgb(8, 8, 12),
                            Stroke::NONE,
                        ));
                        if let Some(frame) = &live_frame {
                            let ctx_w = ui.ctx().clone();
                            let tex = preview_texture_id(
                                &ctx_w,
                                &mut self.webcam_live_tex,
                                "webcam-live",
                                frame,
                            );
                            pintar_quadro_espelhado_chanfrado(&p, tex, pip_inner, frame, 6.0);
                        } else {
                            p.text(
                                pip_inner.center(),
                                Align2::CENTER_CENTER,
                                I_WEBCAM,
                                FontId::new(24.0, icons()),
                                accent(),
                            );
                        }
                        let strip_h = 22.0;
                        let strip = Rect::from_min_size(
                            pos2(pip_rect.left(), pip_rect.bottom() - strip_h),
                            vec2(pip_rect.width(), strip_h),
                        );
                        let corte = 7.0;
                        let faixa = vec![
                            strip.left_top(),
                            strip.right_top(),
                            pos2(strip.right(), strip.bottom() - corte),
                            pos2(strip.right() - corte, strip.bottom()),
                            strip.left_bottom(),
                        ];
                        p.add(egui::Shape::convex_polygon(
                            faixa,
                            vidro_vivo(),
                            Stroke::NONE,
                        ));
                        p.hline(strip.x_range(), strip.top(), Stroke::new(1.0, border()));
                        ChamferFrame::new(Color32::TRANSPARENT)
                            .stroke(Stroke::new(1.0, com_alfa(accent(), 178)))
                            .cut(7.0)
                            .paint(ui, pip_rect);
                        let cap_txt = legenda_webcam(qual_webcam.as_deref());
                        let avail_cap = (strip.width() - 36.0).max(24.0);
                        let mut cap_size = 11.0;
                        let mut cap_g = p.layout_no_wrap(
                            cap_txt.clone(),
                            FontId::new(cap_size, mono()),
                            cor_texto_vidro_vivo(),
                        );
                        if cap_g.size().x > avail_cap {
                            cap_size = (11.0 * avail_cap / cap_g.size().x).clamp(8.0, 11.0);
                            cap_g = p.layout_no_wrap(
                                cap_txt.clone(),
                                FontId::new(cap_size, mono()),
                                cor_texto_vidro_vivo(),
                            );
                        }
                        if cap_g.size().x > avail_cap {
                            let mut job = egui::text::LayoutJob::simple_singleline(
                                cap_txt.clone(),
                                FontId::new(cap_size, mono()),
                                cor_texto_vidro_vivo(),
                            );
                            job.wrap = egui::text::TextWrapping::truncate_at_width(avail_cap);
                            cap_g = p.layout_job(job);
                        }
                        let clipped = p.with_clip_rect(strip);
                        let cap_dot = pos2(strip.left() + 12.0, strip.center().y);
                        clipped.circle_filled(cap_dot, 3.0, accent());
                        clipped.galley(
                            pos2(
                                cap_dot.x + 4.0 + 6.0,
                                strip.center().y - cap_g.size().y * 0.5,
                            ),
                            cap_g,
                            cor_texto_vidro_vivo(),
                        );
                    }
                    ui.add_space(gap);
                    grade_telemetria(
                        ui,
                        &[
                            (
                                "TAXA",
                                hud.taxa.as_str(),
                                accent(),
                                TelemetryGraph::Sparkline(&fps_series),
                            ),
                            (
                                "BITRATE",
                                hud.bitrate.as_str(),
                                text(),
                                TelemetryGraph::Bars(&sent_series),
                            ),
                            (
                                "LATÊNCIA",
                                hud.encode_p99.as_str(),
                                info(),
                                TelemetryGraph::Sparkline(&p99_series),
                            ),
                            (
                                "REDE",
                                hud.rede.as_str(),
                                info(),
                                TelemetryGraph::Signal(rede_nivel),
                            ),
                        ],
                    );
                    ui.add_space(gap);
                    ui.spacing_mut().item_spacing.y = 10.0;
                    if let Some(w) = warning {
                        banner_aviso(ui, &aviso_software_live(w, &qual));
                    }
                    if let Some(err) = self.live_webcam_error.clone() {
                        banner_aviso(ui, &err);
                    } else if let Some(err) = &preview_err {
                        banner_aviso(ui, err);
                    }
                    if let Some(txt) = sinalizacao_texto(relay) {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let (dot, _) = ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
                            ui.painter().circle_filled(dot.center(), 3.5, warn());
                            ui.add(
                                egui::Label::new(muted(
                                    format!("{txt} · {} · {enc_label}", qual.to_uppercase()),
                                    12.0,
                                ))
                                .truncate(),
                            );
                        });
                    }
                });
        });

        if let Some(anchor) = options_rect
            && let Some(id) = sessao_id
            && self.live_options_popover == Some(id)
        {
            let ctx_pop = ui.ctx().clone();
            let screen = ctx_pop.content_rect();
            let width = 250.0;
            let x = (anchor.right() - width).clamp(
                screen.left() + 8.0,
                (screen.right() - width - 8.0).max(screen.left() + 8.0),
            );
            let y = (anchor.top() - 8.0 - 124.0).max(screen.top() + 8.0);
            let mut toggle_previa = false;
            let mut toggle_cursor = false;
            egui::Area::new(egui::Id::unique("live-options-popover"))
                .order(egui::Order::Foreground)
                .fixed_pos(pos2(x, y))
                .show(&ctx_pop, |ui| {
                    egui::Frame::new()
                        .fill(surface_2())
                        .stroke(Stroke::new(1.0, border()))
                        .corner_radius(6.0)
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(width - 28.0);
                            ui.spacing_mut().item_spacing.y = 8.0;
                            ui.label(hud_label("OPÇÕES", 11.0, muted_fg()));
                            let label = if on {
                                "Ocultar prévia"
                            } else {
                                "Mostrar prévia"
                            };
                            let btn = ui.add_sized(
                                vec2(ui.available_width(), 32.0),
                                egui::Button::new(rich(label, 12.5, text()))
                                    .fill(surface())
                                    .stroke(Stroke::new(1.0, border()))
                                    .corner_radius(CORNER_RADIUS),
                            );
                            toggle_previa = btn.clicked();
                            let cur_on = self.cfg.cursor;
                            toggle_cursor = toggle(ui, cur_on, "CURSOR", 30.0)
                                .on_hover_text("Mostrar ou ocultar o cursor do mouse ao vivo")
                                .clicked();
                        });
                });
            if toggle_previa && let Some(s) = self.sessions.get(self.cur) {
                let c = ctx_pop.clone();
                s.set_preview_repaint(!on, Arc::new(move || c.request_repaint()));
            }
            if toggle_cursor {
                self.cfg.cursor = !self.cfg.cursor;
                self.cfg.save();
                if let Some(s) = self.sessions.get(self.cur) {
                    s.set_cursor(self.cfg.cursor);
                }
            }
        }

        if let Some(anchor) = sala_rect_out
            && let Some(id) = sessao_id
            && self.live_sala_popover == Some(id)
        {
            let lan_copiado = lan.as_ref().is_some_and(|l| self.was_copied(l));
            let screen = ui.ctx().content_rect();
            let acoes = render_sala_popover(
                ui.ctx(),
                anchor,
                screen,
                private,
                &pend_sala,
                lan.as_deref(),
                lan_copiado,
            );
            if let Some(v) = acoes.toggle_private {
                if let Some(s) = self.sessions.get(self.cur) {
                    s.hub.set_private(v);
                }
                self.cfg.private_stream = v;
                self.cfg.save();
            }
            if let Some((name, accept)) = acoes.answer
                && let Some(s) = self.sessions.get(self.cur)
            {
                s.hub.answer(&name, accept);
            }
            if acoes.new_link {
                do_new_link = true;
            }
            if acoes.copy_lan
                && let Some(lan) = &lan
            {
                do_copy = Some(lan.clone());
            }
        }

        if let Some(text) = do_copy {
            self.copy(ui, &text);
            ui.ctx().request_repaint_after(Duration::from_secs(2));
        }
        if let Some(id) = kick_id
            && let Some(cur) = self.sessions.get(self.cur)
        {
            cur.hub.kick(id);
        }
        if do_retry && let Some(s) = self.sessions.get(self.cur) {
            s.admission_retry();
        }
        if let Some(i) = do_pick {
            self.show_share(i);
        }
        if do_trocar {
            let sessao = self.sessions.get(self.cur);
            aplicar_trocar_tela(
                sessao,
                &mut self.webcam_live_tex,
                &mut self.adding_share,
                &mut self.replacing_share,
                &self.session_ids,
                self.cur,
            );
            self.escolher();
            ui.ctx().request_repaint();
        } else if do_add_screen {
            self.replacing_share = None;
            self.adding_share = true;
            self.escolher();
        } else if do_stop {
            self.stop();
            ui.ctx().request_repaint();
        } else {
            if do_webcam_toggle {
                let source = self.webcam_source_para_sessao();
                let tem_fonte_propria = self
                    .session_sources
                    .get(self.cur)
                    .is_some_and(|(_, webcam)| webcam.is_some());
                let res = self
                    .sessions
                    .get_mut(self.cur)
                    .map(|s| alternar_webcam_sessao(s, tem_fonte_propria, source));
                match res {
                    Some(Ok(fonte_aplicada)) => {
                        if let Some(fonte) = fonte_aplicada
                            && let Some((_, webcam)) = self.session_sources.get_mut(self.cur)
                        {
                            *webcam = Some(fonte);
                        }
                        self.live_webcam_error = None;
                        let still_on = self
                            .sessions
                            .get(self.cur)
                            .is_some_and(|s| s.webcam_enabled());
                        if !still_on {
                            self.webcam_live_tex = None;
                            if let Some(s) = self.sessions.get(self.cur) {
                                let _ = s.set_webcam_preview(None);
                            }
                        }
                    }
                    Some(Err(e)) => {
                        self.live_webcam_error = Some(format!("Webcam indisponível: {e:#}"));
                    }
                    None => {}
                }
            }
            if do_audio_toggle && self.sessions.get(self.cur).is_some_and(|s| s.tracks().0) {
                self.set_audio_pc_enabled(!audio_on);
            }
            if do_new_link {
                self.pending_new_link = Some(target_room);
                ui.ctx().request_repaint();
            }
        }
    }

    /// Live legado mantido apenas como referência morta.
    #[allow(dead_code)]
    pub(super) fn live_legacy(&mut self, ui: &mut egui::Ui) {
        // Defer session mutations (stop / restart) to the end of the frame so we never
        // index an emptied `self.sessions` mid-frame.
        if self.sessions.is_empty() {
            return;
        }
        if self.cur >= self.sessions.len() {
            self.cur = self.sessions.len() - 1;
        }
        let legacy_audio = self.note_session_legacy_audio_fallback(self.cur);
        let silent_audio = !legacy_audio && self.sessions[self.cur].is_audio_silent();
        let mut do_stop = false;
        let mut do_new_link = false;
        let mut do_retry = false;
        let mut do_pick: Option<usize> = None;
        let mut do_add_screen = false;
        let mut kick_id: Option<u64> = None;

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
        let private = s.hub.private.load(std::sync::atomic::Ordering::Relaxed);
        let started = s.started;
        let size = s.out_size();
        let enc = s.encoder_label();
        let enc_state = s.encoder_state();
        let qual = qualidade_do_encoder(&enc_state);
        let warning = enc_state.warning();
        let sender_tracks = s.hub.sender_tracks();
        let tem_cam = sender_tracks.1;
        let on = s.preview_on();
        let preview = s.preview.clone();
        let link_sala = link.clone().or_else(|| lan.clone());
        let hud = hud_valores(&snap, &peers);

        egui::Panel::bottom("live-actions")
            .resizable(false)
            .exact_size(78.0)
            .frame(
                egui::Frame::new()
                    .fill(bg())
                    .stroke(Stroke::new(1.0, line()))
                    .inner_margin(Margin::symmetric(20, 0)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    let series =
                        |f: fn(&Sample) -> f32| self.hist.iter().map(f).collect::<Vec<f32>>();
                    let sent: u32 = peers.iter().map(|p| p.sent_kbps).sum();
                    let meters = [
                        (
                            "Upload usado",
                            format!("{:.1} Mbps", sent as f32 / 1000.0),
                            series(|s| s.sent_mbps),
                            acc(),
                        ),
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
                            "Meta de bitrate",
                            format!("{:.1} Mbps", snap.target_kbps as f32 / 1000.0),
                            series(|s| s.target_mbps),
                            Color32::from_rgb(0xC9, 0xA3, 0xFF),
                        ),
                    ];
                    let n = ((ui.available_width() - 230.0) / 160.0).clamp(0.0, 4.0) as usize;
                    for (label, value, data, color) in meters.into_iter().take(n) {
                        meter(ui, label, value, &data, color);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if self.sessions.len() == 1 {
                            "\u{E71A}  PARAR"
                        } else {
                            "\u{E71A}  PARAR ESTA TELA"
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
                        ui.spacing_mut().item_spacing.y = 10.0;
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            ui.vertical(|ui| {
                                ui.set_width((ui.available_width() - 10.0).max(120.0));
                                section(
                                    ui,
                                    &assistindo_titulo(&peers),
                                    &assistindo_nota(private, &peers),
                                    |ui| {
                                        if peers.is_empty() {
                                            ui.label(muted(
                                                "Ninguém ainda. Mande o link para os amigos.",
                                                13.0,
                                            ));
                                        }
                                        let mut primeiro = true;
                                        for p in peers.iter().filter(|p| p.connected) {
                                            if !primeiro {
                                                let x = ui.max_rect().x_range();
                                                let y = ui.cursor().top();
                                                ui.painter()
                                                    .hline(x, y, Stroke::new(1.0, line()));
                                                ui.add_space(8.0);
                                            }
                                            primeiro = false;
                                            peer_row(
                                                ui,
                                                p,
                                                &enc_state,
                                                snap.target_kbps,
                                                &mut kick_id,
                                            );
                                        }
                                        let pendentes = pendentes_contagem(&peers);
                                        if pendentes > 0 {
                                            if !primeiro {
                                                ui.add_space(4.0);
                                            }
                                            ui.label(muted(
                                                format!("CONECTANDO ({pendentes})"),
                                                11.0,
                                            ));
                                            ui.add_space(4.0);
                                            for p in peers.iter().filter(|p| !p.connected) {
                                                peer_row(
                                                    ui,
                                                    p,
                                                    &enc_state,
                                                    snap.target_kbps,
                                                    &mut kick_id,
                                                );
                                            }
                                        }
                                        if let Some(link) = &link_sala {
                                            ui.add_space(2.0);
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 8.0;
                                                let copied = self.was_copied(link);
                                                let label = if copied {
                                                    "\u{E73E}  LINK COPIADO!"
                                                } else {
                                                    "\u{E8C8}  COPIAR LINK DA SALA"
                                                };
                                                if ghost(ui, label, 38.0).clicked() {
                                                    self.copy(ui, link);
                                                    ui.ctx()
                                                        .request_repaint_after(Duration::from_secs(2));
                                                }
                                                if copied
                                                    && let Some((_, at)) = &self.copied
                                                {
                                                    let left = Duration::from_secs(2)
                                                        .saturating_sub(at.elapsed());
                                                    if !left.is_zero() {
                                                        ui.ctx().request_repaint_after(left);
                                                    }
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if ghost(ui, "Novo link", 32.0)
                                                            .on_hover_text(
                                                                "Gera um link novo e desconecta quem está com o antigo",
                                                            )
                                                            .clicked()
                                                        {
                                                            do_new_link = true;
                                                        }
                                                    },
                                                );
                                            });
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(link)
                                                        .font(FontId::new(10.5, mono()))
                                                        .color(dim()),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(link);
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let (txt, c) = match relay {
                                                Some((c, n)) if c > 0 => (
                                                    format!(
                                                        "Sinalização pela internet: ok ({c}/{n})"
                                                    ),
                                                    ok(),
                                                ),
                                                Some((_, n)) => (
                                                    format!(
                                                        "Sinalização: conectando (0/{n})"
                                                    ),
                                                    warn(),
                                                ),
                                                None => (
                                                    "Sinalização pela internet desativada"
                                                        .to_string(),
                                                    warn(),
                                                ),
                                            };
                                            let (r, _) = ui.allocate_exact_size(
                                                vec2(8.0, 16.0),
                                                Sense::hover(),
                                            );
                                            ui.painter().circle_filled(r.center(), 3.5, c);
                                            ui.label(muted(txt, 12.0));
                                            if let Some(lan) = &lan {
                                                let t = if self.was_copied(lan) {
                                                    "copiado!"
                                                } else {
                                                    "copiar link da rede local"
                                                };
                                                if ui
                                                    .link(RichText::new(t).size(12.0))
                                                    .clicked()
                                                {
                                                    self.copy(ui, lan);
                                                    ui.ctx()
                                                        .request_repaint_after(Duration::from_secs(2));
                                                }
                                            }
                                        });
                                        if let Some(state) = &admission {
                                            ui.add_space(2.0);
                                            match state {
                                                crate::relay::TransmitterState::Waiting => {
                                                    ui.label(muted(
                                                        "Aguardando o dono admitir esta tela — nada está sendo enviado.",
                                                        12.0,
                                                    ));
                                                }
                                                crate::relay::TransmitterState::RoomFull => {
                                                    ui.label(
                                                        RichText::new(
                                                            "A sala está cheia (4 transmissores). Esta tela não está sendo enviada.",
                                                        )
                                                        .size(12.0)
                                                        .color(warn()),
                                                    );
                                                    if ghost(ui, "Tentar de novo", 32.0)
                                                        .clicked()
                                                    {
                                                        do_retry = true;
                                                    }
                                                }
                                                crate::relay::TransmitterState::Granted(_) => {
                                                    ui.label(muted(
                                                        "Admitido como transmissor desta sala.",
                                                        12.0,
                                                    ));
                                                }
                                            }
                                        }
                                    },
                                );
                                if legacy_audio {
                                    audio_legacy_warning(ui);
                                    ui.add_space(4.0);
                                }
                                if silent_audio {
                                    audio_silent_warning(ui);
                                    ui.add_space(4.0);
                                }
                                section(ui, "QUEM PODE ENTRAR", "", |ui| self.access(ui));
                                ui.add_space(6.0);
                            });
                        });
                    });
            });

        egui::Frame::new()
            .inner_margin(Margin::symmetric(24, 16))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    status_badge(ui, BadgeState::Live);
                    ui.label(dt(hms(started.elapsed()), 26.0).color(live()));
                    indicador_cam_ui(ui, sender_tracks);
                    if self.sessions.len() > 1 {
                        let tabs: Vec<(usize, String)> = self
                            .sessions
                            .iter()
                            .enumerate()
                            .map(|(i, s)| {
                                let n = s.hub.peers().iter().filter(|p| p.connected).count();
                                (i, format!("Tela {} · {n}", i + 1))
                            })
                            .collect();
                        ui.add_space(4.0);
                        for (i, label) in tabs {
                            if toggle(ui, i == self.cur, &label, 28.0).clicked() {
                                do_pick = Some(i);
                            }
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ghost(ui, "\u{E710}  Adicionar tela", 30.0)
                            .on_hover_text(
                                "Transmitir mais um monitor, janela ou câmera ao mesmo tempo",
                            )
                            .clicked()
                        {
                            do_add_screen = true;
                        }
                    });
                });
                ui.add_space(10.0);
                let reserva = 66.0 + HUD_STAT_HEIGHT + if warning.is_some() { 52.0 } else { 0.0 };
                let r = Self::preview_rect(ui, reserva);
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
                        "\u{E890}",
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
                if tem_cam {
                    let g = ui.painter().layout_no_wrap(
                        "CAM".into(),
                        FontId::new(11.0, display()),
                        Color32::WHITE,
                    );
                    let tag = Rect::from_min_size(
                        egui::pos2(r.right() - g.size().x - 28.0, r.top() + 12.0),
                        g.size() + vec2(16.0, 8.0),
                    );
                    ui.painter().rect_filled(tag, CORNER_RADIUS, live());
                    ui.painter()
                        .galley(tag.min + vec2(8.0, 4.0), g, Color32::WHITE);
                }
                ui.add_space(10.0);
                let mut legenda = self.legenda_hud_sessao();
                if tem_cam {
                    legenda.push_str(" · CAM ON");
                }
                ui.horizontal(|ui| {
                    let room = (ui.available_width() - 260.0).max(100.0);
                    ui.allocate_ui(vec2(room, 46.0), |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&legenda)
                                        .font(FontId::new(12.5, mono()))
                                        .color(muted_fg()),
                                )
                                .truncate(),
                            );
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(
                                    RichText::new(qual.to_uppercase())
                                        .font(FontId::new(12.0, mono()))
                                        .color(info()),
                                );
                                ui.add(
                                    egui::Label::new(muted(format!("· {enc}"), 11.5)).truncate(),
                                );
                            });
                        });
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cur_on = self.cfg.cursor;
                        if toggle(ui, cur_on, "Cursor", 30.0)
                            .on_hover_text("Mostrar ou ocultar o cursor do mouse ao vivo")
                            .clicked()
                        {
                            self.cfg.cursor = !cur_on;
                            self.cfg.save();
                            if let Some(s) = self.sessions.get(self.cur) {
                                s.set_cursor(self.cfg.cursor);
                            }
                        }
                        let t = if on {
                            "\u{ED1A}  Ocultar prévia"
                        } else {
                            "\u{E890}  Mostrar prévia"
                        };
                        if ghost(ui, t, 30.0).clicked()
                            && let Some(s) = self.sessions.get(self.cur)
                        {
                            let c = ui.ctx().clone();
                            s.set_preview_repaint(!on, Arc::new(move || c.request_repaint()));
                        }
                    });
                });
                if let Some(w) = warning {
                    ui.add_space(8.0);
                    banner_aviso(ui, &aviso_software_live(w, &qual));
                }
                ui.add_space(10.0);
                hud_cards(ui, &hud);
            });

        if let Some(id) = kick_id
            && let Some(cur) = self.sessions.get(self.cur)
        {
            cur.hub.kick(id);
        }
        if do_retry && let Some(s) = self.sessions.get(self.cur) {
            s.admission_retry();
        }
        if let Some(i) = do_pick {
            self.show_share(i);
        }
        if do_add_screen {
            let ctx = ui.ctx().clone();
            self.refresh_sources(&ctx);
            self.adding_share = true;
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

fn audio_action_button(ui: &mut egui::Ui, label: &str, color: Color32) -> egui::Response {
    let r = ui.add(
        egui::Button::new(RichText::new(label).size(11.0).family(mono()).color(color))
            .fill(s2())
            .stroke(Stroke::new(1.0, color))
            .corner_radius(3)
            .min_size(vec2(0.0, 24.0)),
    );
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn audio_legacy_warning(ui: &mut egui::Ui) {
    audio_warning(ui, "Seu Windows não separa o som por app");
}

fn audio_silent_warning(ui: &mut egui::Ui) {
    audio_warning(
        ui,
        "Quem assiste não está ouvindo nada. Se o jogo está com som, escolha “Só estes apps” nas configurações de áudio e marque o jogo.",
    );
}

fn audio_warning(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(
            warn().r(),
            warn().g(),
            warn().b(),
            22,
        ))
        .stroke(Stroke::new(1.0, warn()))
        .corner_radius(4)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(12.5).color(warn()));
        });
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::app::theme::{fonts, style};
    use crate::app::{App, Intencao, OwnerPresence, Tela, fixed_invite_link};
    use crate::capture::Source;
    use crate::config::{AppConfig, AudioAppMode, AudioChoice, SourceChoice};
    use crate::encoder::{EncoderKind, EncoderState, Layer, LayerInfo, SOFTWARE_FALLBACK_WARNING};
    use crate::media::audio::{default_call_apps, exe_matches};
    use crate::pipeline::Preset;
    use crate::relay::RelayConfig;
    use crate::relay::simulated_broker::SimulatedBroker;
    use crate::rtc::PeerInfo;
    use crate::stats::Snapshot;

    fn monitor(index: usize) -> Source {
        Source::Monitor {
            index,
            name: format!("M{index}"),
            w: 1920,
            h: 1080,
        }
    }

    fn webcam(name: &str) -> Source {
        Source::Webcam {
            name: name.into(),
            link: "dev".into(),
        }
    }

    fn peer(name: &str, connected: bool) -> PeerInfo {
        PeerInfo {
            id: 1,
            name: name.into(),
            connected,
            route: "rede local".into(),
            rtt_ms: Some(12),
            bwe_kbps: Some(8_000),
            layer: Some("alta".into()),
            ..Default::default()
        }
    }

    fn layer_info(layer: Layer, width: u32, height: u32, fps: u32) -> LayerInfo {
        let bitrate = if layer == Layer::Low {
            2_500_000
        } else {
            6_000_000
        };
        LayerInfo {
            layer,
            width,
            height,
            fps,
            bitrate,
            nominal_bitrate: bitrate,
        }
    }

    fn encoder(high: Option<(u32, u32, u32)>, low: Option<(u32, u32, u32)>) -> EncoderState {
        let mut layers = Vec::new();
        if let Some((w, h, fps)) = high {
            layers.push(layer_info(Layer::High, w, h, fps));
        }
        if let Some((w, h, fps)) = low {
            layers.push(layer_info(Layer::Low, w, h, fps));
        }
        EncoderState {
            kind: EncoderKind::Hardware,
            name: "GPU".into(),
            layers,
            software_fallback: false,
        }
    }

    #[test]
    fn fixed_invite_is_presented_copyable_and_feedback_lasts_two_seconds() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-invite-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig::default();
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let link = fixed_invite_link(Some(&owner)).expect("ready fixed invite");
        let mut app = App::test_fixture();
        app.cfg = cfg;
        app.owner = Some(owner);
        assert_eq!(app.fixed_invite().as_deref(), Some(link.as_str()));

        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(960.0, 640.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.ready(ui);
                app.copy(ui, &link);
            });
        });
        output.textures_delta.clear();
        let copied_commands: Vec<&str> = output
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(copied_commands, vec![link.as_str()]);
        assert!(app.was_copied(&link));
        app.copied = Some((
            link.clone(),
            std::time::Instant::now() - Duration::from_secs(3),
        ));
        assert!(!app.was_copied(&link), "feedback must expire after ~2 s");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_selection_validity_and_start_gating_cover_all_blockers() {
        let monitor = monitor(0);
        let cam = webcam("Cam");
        let monitors = vec![monitor.clone()];
        let webcams = vec![cam];
        // No sources at all -> SemFonte.
        assert_eq!(
            bloqueio_inicio(&SourceChoice::Monitor(0), &[], &[], &[], 0),
            Some(BloqueioInicio::SemFonte)
        );
        // Options exist but the selection does not resolve -> FonteIndisponivel.
        assert_eq!(
            bloqueio_inicio(&SourceChoice::Monitor(3), &monitors, &[], &webcams, 0),
            Some(BloqueioInicio::FonteIndisponivel)
        );
        assert!(!fonte_valida(
            &SourceChoice::Webcam("".into()),
            &monitors,
            &[],
            &webcams
        ));
        assert!(fonte_valida(
            &SourceChoice::Monitor(0),
            &monitors,
            &[],
            &webcams
        ));
        assert!(fonte_valida(
            &SourceChoice::Webcam("Cam".into()),
            &monitors,
            &[],
            &webcams
        ));
        #[cfg(target_os = "linux")]
        assert!(fonte_valida(
            &SourceChoice::Window("portal".into()),
            &monitors,
            &[],
            &webcams
        ));
        #[cfg(windows)]
        assert!(!fonte_valida(
            &SourceChoice::Window("missing".into()),
            &monitors,
            &[],
            &webcams
        ));
        // A full room wins even over an invalid selection, and blocks start.
        assert_eq!(
            bloqueio_inicio(
                &SourceChoice::Monitor(9),
                &monitors,
                &[],
                &webcams,
                crate::relay::MAX_TRANSMITTER_SLOTS
            ),
            Some(BloqueioInicio::SalaCheia)
        );
        assert!(BloqueioInicio::SalaCheia.mensagem().contains("Sala cheia"));

        let mut app = App::test_fixture();
        app.monitors = vec![monitor];
        app.webcams = vec![webcam("Cam")];
        app.cfg.source = SourceChoice::Monitor(4);
        assert!(!app.pode_iniciar());
        assert!(!app.iniciar_transmissao());
        assert!(app.sessions.is_empty());
        app.selecionar(SourceChoice::Webcam("Cam".into()));
        assert_eq!(app.cfg.source, SourceChoice::Webcam("Cam".into()));
        assert!(app.pode_iniciar());
    }

    #[test]
    fn viewers_hud_layers_and_peer_degradation_come_from_real_state() {
        let snap = Snapshot {
            fps_encoded: 60.0,
            kbps: 4_200.0,
            target_kbps: 6_000,
            encode_p99: 12.4,
            ..Default::default()
        };
        let enc = encoder(Some((1920, 1080, 60)), Some((1280, 720, 30)));
        let mut connecting = peer("Ana", false);
        connecting.rtt_ms = None;
        let mut low = peer("Bia", true);
        low.layer = Some("baixa".into());
        let mut weak = peer("Caio", true);
        weak.bwe_kbps = Some(3_000);
        let peers = vec![connecting, low, weak];

        let hud = hud_valores(&snap, &peers);
        assert_eq!(hud.taxa, "60 FPS");
        assert_eq!(hud.bitrate, "4.2 Mbps ↑");
        assert_eq!(hud.encode_p99, "~12 ms");
        assert_eq!(hud.rede, "REDE LOCAL");
        let mut remote = peer("Duda", true);
        remote.route = "IPv6 direto".into();
        assert_eq!(hud_valores(&snap, &[remote]).rede, "P2P DIRETO");
        assert_eq!(
            hud_valores(&snap, &[]).rede,
            "SEM PAR",
            "no connected peer means no P2P claim"
        );

        let a = peer_linha(&peers[0], &enc, snap.target_kbps);
        assert_eq!(a.camada, "CONECTANDO");
        assert!(!a.fraca && !a.conectado);
        assert_eq!(a.rtt, "–");
        let b = peer_linha(&peers[1], &enc, snap.target_kbps);
        assert_eq!(b.camada, "720P30");
        assert_eq!(b.camada_tipo, Some(CamadaPeer::Baixa));
        assert!(b.fraca);
        let c = peer_linha(&peers[2], &enc, snap.target_kbps);
        assert_eq!(c.camada, "1080P60");
        assert_eq!(c.camada_tipo, Some(CamadaPeer::Alta));
        assert!(c.fraca);
        let d = peer_linha(&peer("Eva", true), &enc, snap.target_kbps);
        assert_eq!(d.camada, "1080P60");
        assert!(!d.fraca);
        assert_eq!(
            assistindo_titulo(&peers),
            "ASSISTINDO (2)",
            "pending peers are not counted as watching"
        );
        assert_eq!(pendentes_contagem(&peers), 1);
        assert_eq!(assistindo_nota(false, &peers), "SALA PÚBLICA · 1 PENDENTE");
        assert_eq!(assistindo_titulo(&[peer("Ana", false)]), "ASSISTINDO (0)");
        assert_eq!(sala_tipo_label(true), "SALA PRIVADA");
        assert_eq!(sala_tipo_label(false), "SALA PÚBLICA");
    }

    #[test]
    fn peer_layer_labels_use_encoder_metadata_and_unknown_is_not_guessed() {
        let custom = encoder(Some((2560, 1440, 30)), Some((960, 540, 30)));
        let mut alta = peer("Alta", true);
        alta.layer = Some("alta".into());
        let linha = peer_linha(&alta, &custom, 9_000);
        assert_eq!(linha.camada, "1440P30");
        assert_eq!(linha.camada_tipo, Some(CamadaPeer::Alta));

        let mut baixa = peer("Baixa", true);
        baixa.layer = Some("baixa".into());
        let linha = peer_linha(&baixa, &custom, 9_000);
        assert_eq!(linha.camada, "540P30");
        assert_eq!(linha.camada_tipo, Some(CamadaPeer::Baixa));
        assert!(linha.fraca);

        let mut desconhecida = peer("Desconhecida", true);
        desconhecida.layer = Some("turbo".into());
        let linha = peer_linha(&desconhecida, &custom, 9_000);
        assert_eq!(linha.camada, "INDISPONÍVEL");
        assert_eq!(linha.camada_tipo, Some(CamadaPeer::Desconhecida));
        assert!(!linha.fraca);

        let mut sem_camada = peer("SemCamada", true);
        sem_camada.layer = None;
        let linha = peer_linha(&sem_camada, &custom, 9_000);
        assert_eq!(linha.camada, "INDISPONÍVEL");
        assert_eq!(linha.camada_tipo, Some(CamadaPeer::Desconhecida));

        // Known tag with no encoder metadata names the tag, never a resolution.
        let so_baixa = encoder(None, Some((1280, 720, 30)));
        assert_eq!(peer_linha(&alta, &so_baixa, 6_000).camada, "ALTA");
        let so_alta = encoder(Some((1920, 1080, 60)), None);
        assert_eq!(peer_linha(&baixa, &so_alta, 6_000).camada, "BAIXA");
    }

    #[test]
    fn inicio_network_status_requires_real_signaling() {
        assert_eq!(EstadoRede::da_sinalizacao(None), EstadoRede::SemConexao);
        assert_eq!(
            EstadoRede::da_sinalizacao(Some((0, 3))),
            EstadoRede::Conectando
        );
        assert_eq!(EstadoRede::da_sinalizacao(Some((1, 3))), EstadoRede::Ok);
        assert_ne!(EstadoRede::da_sinalizacao(None).rotulo(), "REDE OK");
        assert_eq!(
            EstadoRede::da_sinalizacao(None).badge(true),
            BadgeState::Offline
        );
        assert_eq!(
            EstadoRede::da_sinalizacao(Some((0, 3))).badge(true),
            BadgeState::Connecting
        );
        assert_eq!(
            EstadoRede::da_sinalizacao(Some((1, 3))).badge(true),
            BadgeState::Online
        );
    }

    #[test]
    fn software_fallback_warning_is_capped_at_720p30_in_preview_and_live() {
        let sw = EncoderState {
            kind: EncoderKind::Software,
            name: "OpenH264".into(),
            layers: vec![LayerInfo {
                layer: Layer::Low,
                width: 1280,
                height: 720,
                fps: 30,
                bitrate: 2_500_000,
                nominal_bitrate: 2_500_000,
            }],
            software_fallback: true,
        };
        assert_eq!(sw.warning(), Some(SOFTWARE_FALLBACK_WARNING));
        let qual = qualidade_do_encoder(&sw);
        assert_eq!(qual, "720p30");
        let preview = aviso_software_previsao(sw.warning()).expect("preview warning");
        assert!(preview.contains("720p30") && preview.contains("software"));
        let live = aviso_software_live(SOFTWARE_FALLBACK_WARNING, &qual);
        assert!(live.contains("transmitindo em 720p30"));
        assert!(live.contains(SOFTWARE_FALLBACK_WARNING));

        let hw = EncoderState {
            kind: EncoderKind::Hardware,
            name: "GPU".into(),
            layers: vec![LayerInfo {
                layer: Layer::High,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate: 6_000_000,
                nominal_bitrate: 6_000_000,
            }],
            software_fallback: false,
        };
        assert_eq!(hw.warning(), None);
        assert_eq!(aviso_software_previsao(hw.warning()), None);
        assert_eq!(qualidade_do_encoder(&hw), "1080p60");
        assert_eq!(
            preset_camada_label(Preset {
                height: 1080,
                fps: 60,
                kbps: 6_000
            }),
            "1080P60 · CAMADA BAIXA 720P30"
        );
        assert_eq!(
            preset_camada_label(Preset {
                height: 720,
                fps: 30,
                kbps: 2_500
            }),
            "720P30"
        );
    }

    #[test]
    fn captions_and_stop_return_to_inicio() {
        assert_eq!(
            audio_caption(&AudioChoice::Auto, false, false),
            "ÁUDIO DO PC LIGADO"
        );
        assert_eq!(
            audio_caption(&AudioChoice::Auto, false, true),
            "ÁUDIO DO PC LIGADO · SEM DISCORD"
        );
        assert_eq!(audio_caption(&AudioChoice::Off, false, false), "SEM ÁUDIO");
        assert_eq!(audio_caption(&AudioChoice::Auto, true, false), "SEM ÁUDIO");
        assert_eq!(
            audio_caption(&AudioChoice::App("Sync".into()), false, false),
            "ÁUDIO SÓ DE SYNC"
        );
        assert_eq!(
            legenda_fonte_audio("Monitor 1", &AudioChoice::Auto, false, false),
            "MONITOR 1 · ÁUDIO DO PC LIGADO"
        );

        let mut app = App::test_fixture();
        assert_eq!(app.tela(), Tela::Inicio);
        app.escolher();
        assert_eq!(app.tela(), Tela::Escolher);
        app.sair_escolher();
        assert_eq!(app.tela(), Tela::Inicio);
        app.nav = Intencao::Inicio;
        app.stop();
        assert_eq!(app.tela(), Tela::Inicio);
        assert_eq!(crate::app::stop_share_transition(1, 0, 0), Some((0, true)));
        assert_eq!(crate::app::stop_share_transition(0, 0, 0), None);
    }

    fn run_picker_ui(
        ctx: &egui::Context,
        app: &mut App,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                // Tall enough for the right rack's final section (other-room invite)
                // to stay inside the scroll viewport and actually paint, including
                // Linux's extra portal window card.
                vec2(1280.0, 2200.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.ready(ui));
        });
        out.textures_delta.clear();
        out
    }

    fn render_picker_ate_erro_webcam(ctx: &egui::Context, app: &mut App) -> egui::FullOutput {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let out = run_picker_ui(ctx, app, vec![]);
            if app.webcam_preview_error.is_some() {
                return out;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "erro assíncrono da prévia da webcam não chegou ao painel"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(target_os = "linux")]
    fn run_live_ui(ctx: &egui::Context, app: &mut App) -> egui::FullOutput {
        run_live_ui_events(ctx, app, Vec::new())
    }

    #[cfg(target_os = "linux")]
    fn run_live_ui_events(
        ctx: &egui::Context,
        app: &mut App,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        run_live_ui_events_at(ctx, app, vec2(1280.0, 900.0), events)
    }

    #[cfg(target_os = "linux")]
    fn run_live_ui_events_at(
        ctx: &egui::Context,
        app: &mut App,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), size)),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.live(ui));
        });
        out.textures_delta.clear();
        out
    }

    fn walk_texts(shape: &egui::Shape, texts: &mut Vec<String>, rects: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Text(t) => {
                let rect = t.galley.rect.translate(t.pos.to_vec2());
                let text = t.galley.text().to_string();
                texts.push(text.clone());
                rects.push((text, rect));
            }
            egui::Shape::Vec(v) => {
                for s in v {
                    walk_texts(s, texts, rects);
                }
            }
            _ => {}
        }
    }

    fn rendered_texts(out: &egui::FullOutput) -> Vec<String> {
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &out.shapes {
            walk_texts(&clipped.shape, &mut texts, &mut rects);
        }
        texts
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

    fn run_audio_picker_ui(
        ctx: &egui::Context,
        app: &mut App,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        app.active_audio_at = Some(std::time::Instant::now());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(420.0, 1400.0),
            )),
            events,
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
        output
    }

    #[derive(Debug)]
    struct TelemetryCardFrame {
        rect: Rect,
        clip_rect: Rect,
        border_rect: Option<Rect>,
    }

    fn walk_chamfer_paths(
        shape: &egui::Shape,
        clip_rect: Rect,
        fills: &mut Vec<(Rect, Rect)>,
        borders: &mut Vec<(Rect, Rect)>,
    ) {
        match shape {
            // Flat card: fill and inner 1 px border in one shape.
            egui::Shape::Rect(r)
                if r.fill == surface() && (r.rect.height() - HUD_TELEMETRY_HEIGHT).abs() < 1.0 =>
            {
                fills.push((r.rect, clip_rect));
                if r.stroke.color == border() {
                    borders.push((r.rect.shrink(0.5), clip_rect));
                }
            }
            egui::Shape::Vec(v) => {
                for s in v {
                    walk_chamfer_paths(s, clip_rect, fills, borders);
                }
            }
            _ => {}
        }
    }

    fn telemetry_card_frames(out: &egui::FullOutput) -> Vec<TelemetryCardFrame> {
        let mut fills = Vec::new();
        let mut borders = Vec::new();
        for clipped in &out.shapes {
            walk_chamfer_paths(&clipped.shape, clipped.clip_rect, &mut fills, &mut borders);
        }
        let mut frames: Vec<TelemetryCardFrame> = fills
            .into_iter()
            .map(|(rect, clip_rect)| {
                let border_rect = borders.iter().find_map(|(border, border_clip)| {
                    let same_frame = (border.min.x - rect.min.x - 0.5).abs() < 0.05
                        && (border.max.x - rect.max.x + 0.5).abs() < 0.05
                        && (border.min.y - rect.min.y - 0.5).abs() < 0.05
                        && (border.max.y - rect.max.y + 0.5).abs() < 0.05;
                    (same_frame && *border_clip == clip_rect).then_some(*border)
                });
                TelemetryCardFrame {
                    rect,
                    clip_rect,
                    border_rect,
                }
            })
            .collect();
        frames.sort_by(|a, b| {
            a.rect
                .top()
                .total_cmp(&b.rect.top())
                .then(a.rect.left().total_cmp(&b.rect.left()))
        });
        frames
    }

    fn assert_telemetria_grade_780(out: &egui::FullOutput) {
        let labels = ["TAXA", "BITRATE", "LATÊNCIA", "REDE"];
        let frames = telemetry_card_frames(out);
        assert_eq!(
            frames.len(),
            labels.len(),
            "quatro cards de telemetria com moldura chanfrada: {frames:?}"
        );
        let column = Rect::from_min_max(pos2(0.0, 0.0), pos2(450.0, 900.0));
        let viewport = Rect::from_min_max(pos2(0.0, 0.0), pos2(780.0, 900.0));
        for (label, frame) in labels.into_iter().zip(&frames) {
            let text_rect = find_text_rect(out, label).unwrap_or_else(|| {
                panic!(
                    "card {label} não renderizou a 780px: {:?}",
                    rendered_texts(out)
                )
            });
            let border = frame
                .border_rect
                .unwrap_or_else(|| panic!("card {label} sem borda chanfrada: {frame:?}"));
            assert!(
                frame.rect.contains_rect(text_rect),
                "texto {label} fora da moldura do card: texto {text_rect:?} moldura {:?}",
                frame.rect
            );
            assert!(
                column.contains_rect(frame.rect),
                "moldura/borda do card {label} transbordou a coluna: {:?} (borda {border:?})",
                frame.rect
            );
            assert!(
                viewport.contains_rect(frame.rect),
                "moldura/borda do card {label} saiu do viewport de 780px: {:?} (borda {border:?})",
                frame.rect
            );
            assert!(
                frame.clip_rect.expand(0.05).contains_rect(frame.rect),
                "card {label} recortado pelo clip {:?}: moldura {:?}",
                frame.clip_rect,
                frame.rect
            );
            assert!(
                frame.rect.contains_rect(border),
                "borda do card {label} fora da moldura: borda {border:?} moldura {:?}",
                frame.rect
            );
            assert!(
                (frame.rect.height() - HUD_TELEMETRY_HEIGHT).abs() < 1.0,
                "altura real do card {label} fora do token: {:?}",
                frame.rect
            );
        }
        let (frame_taxa, frame_bitrate, frame_latencia, frame_rede) =
            (&frames[0], &frames[1], &frames[2], &frames[3]);
        assert!(
            (frame_taxa.rect.top() - frame_bitrate.rect.top()).abs() < 1.0
                && (frame_latencia.rect.top() - frame_rede.rect.top()).abs() < 1.0,
            "molduras em grade 2x2: primeira linha {:?} {:?}, segunda {:?} {:?}",
            frame_taxa.rect,
            frame_bitrate.rect,
            frame_latencia.rect,
            frame_rede.rect
        );
        assert!(
            frame_taxa.rect.right() <= frame_bitrate.rect.left()
                && frame_latencia.rect.right() <= frame_rede.rect.left(),
            "cards da mesma linha não podem se sobrepor horizontalmente: {:?} {:?} / {:?} {:?}",
            frame_taxa.rect,
            frame_bitrate.rect,
            frame_latencia.rect,
            frame_rede.rect
        );
        assert!(
            frame_taxa.rect.bottom() <= frame_latencia.rect.top()
                && frame_bitrate.rect.bottom() <= frame_rede.rect.top(),
            "linhas não podem se sobrepor: {:?} {:?} / {:?} {:?}",
            frame_taxa.rect,
            frame_latencia.rect,
            frame_bitrate.rect,
            frame_rede.rect
        );
    }

    fn find_text_rect(out: &egui::FullOutput, needle: &str) -> Option<Rect> {
        let needle_lower = needle.to_lowercase();
        let mut exact = None;
        let mut partial = None;
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &out.shapes {
            walk_texts(&clipped.shape, &mut texts, &mut rects);
        }
        for (text, rect) in rects {
            let lower = text.to_lowercase();
            if exact.is_none() && lower.trim() == needle_lower {
                exact = Some(rect);
            } else if partial.is_none() && lower.contains(&needle_lower) {
                partial = Some(rect);
            }
        }
        exact.or(partial)
    }

    fn click_audio_picker_text(ctx: &egui::Context, app: &mut App, needle: &str) {
        let out = run_audio_picker_ui(ctx, app, vec![]);
        let pos = find_text_rect(&out, needle)
            .unwrap_or_else(|| {
                panic!(
                    "texto {needle:?} não renderizou: {:?}",
                    rendered_texts(&out)
                )
            })
            .center();
        run_audio_picker_ui(
            ctx,
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        run_audio_picker_ui(
            ctx,
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
    }

    fn click_picker_text(ctx: &egui::Context, app: &mut App, needle: &str) {
        let out = run_picker_ui(ctx, app, vec![]);
        let pos = find_text_rect(&out, needle)
            .unwrap_or_else(|| {
                panic!(
                    "texto {needle:?} não renderizou: {:?}",
                    rendered_texts(&out)
                )
            })
            .center();
        run_picker_ui(
            ctx,
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        run_picker_ui(
            ctx,
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
    }

    fn has_text(out: &egui::FullOutput, needle: &str) -> bool {
        let needle = needle.to_lowercase();
        rendered_texts(out)
            .iter()
            .any(|t| t.to_lowercase().contains(&needle))
    }

    #[test]
    fn source_modes_screen_camera_only_and_both_start_enabled_and_no_source_blocked() {
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        app.webcams = vec![webcam("Cam")];
        app.escolher();
        let ctx = egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);

        // Screen only: webcam off, preview says off, start enabled.
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        assert!(app.pode_iniciar(), "screen-only must start");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(&out, "DISPOSITIVO DE VÍDEO"));
        assert!(has_text(&out, "CÂMERA DESLIGADA"));
        assert!(!has_text(&out, "CAM ON"));

        // Turning the webcam on next to the screen yields screen + camera.
        click_picker_text(&ctx, &mut app, "LIGAR WEBCAM");
        assert_eq!(app.cfg.source, SourceChoice::Monitor(0));
        assert_eq!(app.cfg.webcam.as_deref(), Some("Cam"));
        assert!(app.pode_iniciar(), "screen + camera must start");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(&out, "CAM ON"), "active preview seal");
        assert!(has_text(&out, "CÂMERA PRONTA"));
        assert!(!has_text(&out, "PREVIEW AO VIVO"));
        assert!(has_text(&out, "DISPOSITIVO DE VÍDEO"));

        // Turning it off returns to screen-only.
        click_picker_text(&ctx, &mut app, "WEBCAM LIGADA");
        assert_eq!(app.cfg.source, SourceChoice::Monitor(0));
        assert_eq!(app.cfg.webcam, None);
        assert!(app.pode_iniciar());

        // Camera only: selecting the webcam source starts with no audio.
        app.selecionar(SourceChoice::Webcam("Cam".into()));
        app.cfg.webcam = None;
        assert!(app.pode_iniciar(), "camera-only must start");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(&out, "CAM ON"));
        assert!(has_text(&out, "Webcam não envia áudio."));

        // No source at all (screen deselected and webcam off) blocks start.
        app.selecionar(SourceChoice::Window(String::new()));
        app.cfg.webcam = None;
        assert_eq!(app.motivo_bloqueio_inicio(), Some(BloqueioInicio::SemFonte));
        assert!(!app.pode_iniciar(), "no source must block start");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(
            &out,
            "Escolha uma tela, janela ou webcam para entrar ao vivo."
        ));

        // Toggling the camera on with no screen selected gives camera-only.
        click_picker_text(&ctx, &mut app, "LIGAR WEBCAM");
        assert_eq!(app.cfg.source, SourceChoice::Webcam("Cam".into()));
        assert_eq!(app.cfg.webcam, None);
        assert!(app.pode_iniciar(), "camera-only via toggle must start");
    }

    #[test]
    fn fifth_transmitter_is_blocked_on_1_2_when_four_are_active_with_clear_message() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-full-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig::default();
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let room = owner.room().clone();
        let link = owner.invite_link(&room).expect("owner invite");
        let (_, anchor) = crate::relay::parse_join_link(&link).expect("signed invite");
        let mut clients = Vec::new();
        for _ in 0..4 {
            let client =
                crate::relay::TransmitterClient::start(crate::relay::TransmitterClientConfig {
                    brokers: vec![broker.url()],
                    room: room.clone(),
                    owner_pubhex: anchor.clone(),
                    identity_key: std::sync::Arc::new(crate::relay::new_signing_key()),
                    sources: vec![crate::relay::TransmitterSource::Screen],
                    on_granted: std::sync::Arc::new(|| {}),
                    on_lost: std::sync::Arc::new(|| {}),
                    request_retry: Duration::from_millis(250),
                });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !matches!(client.state(), crate::relay::TransmitterState::Granted(_)) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "admissão do transmissor"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            clients.push(client);
        }

        let mut app = App::test_fixture();
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.webcams = vec![webcam("Cam")];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = Some("Cam".into());
        app.escolher();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.motivo_bloqueio_inicio() != Some(BloqueioInicio::SalaCheia) {
            assert!(
                std::time::Instant::now() < deadline,
                "quatro transmissores ativos ocupam a sala"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!app.pode_iniciar(), "fifth transmitter must be blocked");
        let ctx = egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            has_text(&out, "Sala cheia: 4 pessoas já estão transmitindo"),
            "clear pt-BR full-room message: {:?}",
            rendered_texts(&out)
        );

        // One transmitter leaves: the real occupied count drops and 1.2 recovers.
        drop(clients.remove(0));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.motivo_bloqueio_inicio() == Some(BloqueioInicio::SalaCheia) {
            assert!(std::time::Instant::now() < deadline, "vaga liberada");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(app.pode_iniciar(), "start recovers after one leaves");
        drop(clients);
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_cam_indicator_reflects_real_sender_tracks() {
        let hub = crate::rtc::Hub::new(6_000, 5_000, 4, std::sync::Arc::new(|| {}));
        let ctx = egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let render = |tracks: (bool, bool)| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    vec2(640.0, 120.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        indicador_cam_ui(ui, tracks);
                    });
                });
            });
            out.textures_delta.clear();
            out
        };

        // Screen-only: real hub sender tracks have no webcam, so no CAM indicator.
        assert_eq!(hub.sender_tracks(), (true, false));
        let out = render(hub.sender_tracks());
        assert!(
            !has_text(&out, "CAM ON"),
            "screen-only live must not claim a webcam: {:?}",
            rendered_texts(&out)
        );

        // Screen + webcam: the hub's real sender tracks drive CAM ON.
        hub.set_sender_tracks(true, true);
        assert_eq!(hub.sender_tracks(), (true, true));
        let out = render(hub.sender_tracks());
        assert!(
            has_text(&out, "CAM ON"),
            "screen + webcam live shows CAM ON: {:?}",
            rendered_texts(&out)
        );

        // Camera-only: still CAM ON.
        hub.set_sender_tracks(false, true);
        assert_eq!(hub.sender_tracks(), (false, true));
        let out = render(hub.sender_tracks());
        assert!(
            has_text(&out, "CAM ON"),
            "camera-only live shows CAM ON: {:?}",
            rendered_texts(&out)
        );

        // Back to screen-only: indicator disappears.
        hub.set_sender_tracks(true, false);
        let out = render(hub.sender_tracks());
        assert!(!has_text(&out, "CAM ON"));
    }

    #[test]
    fn secondary_enter_as_transmitter_blocks_invalid_source_like_main_button() {
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        app.webcams = vec![webcam("Cam")];
        app.cfg.source = SourceChoice::Window(String::new());
        app.cfg.webcam = None;
        let room = crate::session::Room::generate();
        let key = crate::relay::new_signing_key();
        app.join_link_draft =
            RelayConfig::default().link_with_pubkey(&room, &crate::relay::pubkey_hex(&key));
        assert_eq!(app.motivo_bloqueio_inicio(), Some(BloqueioInicio::SemFonte));
        app.escolher();

        let ctx = egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        click_picker_text(&ctx, &mut app, "Entrar como transmissor");

        #[cfg(target_os = "linux")]
        assert!(
            app.pending_share.is_none(),
            "fonte inválida não pode abrir o portal"
        );
        assert!(app.sessions.is_empty(), "nenhuma transmissão deve iniciar");
        assert!(
            app.error.is_none(),
            "o bloqueio de fonte deve impedir o início, não virar erro do portal: {:?}",
            app.error
        );
    }

    #[test]
    fn full_fixed_room_does_not_block_invite_to_another_room_with_slots() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-invite-other-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig::default();
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let room = owner.room().clone();
        let owner_link = owner.invite_link(&room).expect("owner invite");
        let (_, anchor) = crate::relay::parse_join_link(&owner_link).expect("signed invite");
        let mut clients = Vec::new();
        for _ in 0..4 {
            let client =
                crate::relay::TransmitterClient::start(crate::relay::TransmitterClientConfig {
                    brokers: vec![broker.url()],
                    room: room.clone(),
                    owner_pubhex: anchor.clone(),
                    identity_key: std::sync::Arc::new(crate::relay::new_signing_key()),
                    sources: vec![crate::relay::TransmitterSource::Screen],
                    on_granted: std::sync::Arc::new(|| {}),
                    on_lost: std::sync::Arc::new(|| {}),
                    request_retry: Duration::from_millis(250),
                });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !matches!(client.state(), crate::relay::TransmitterState::Granted(_)) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "admissão do transmissor"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            clients.push(client);
        }

        let mut app = App::test_fixture();
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.webcams = vec![webcam("Cam")];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = Some("Cam".into());
        app.escolher();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.motivo_bloqueio_inicio() != Some(BloqueioInicio::SalaCheia) {
            assert!(
                std::time::Instant::now() < deadline,
                "quatro transmissores ativos ocupam a sala fixa"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        let other = crate::session::Room::generate();
        let key = crate::relay::new_signing_key();
        app.join_link_draft =
            RelayConfig::default().link_with_pubkey(&other, &crate::relay::pubkey_hex(&key));
        assert_eq!(
            app.motivo_bloqueio_inicio(),
            None,
            "sala fixa cheia não pode bloquear convite para outra sala com vaga"
        );
        assert!(
            app.pode_iniciar(),
            "Entrar ao vivo deve liberar para a sala de destino do convite"
        );

        // O mesmo convite da sala fixa continua sujeito à lotação dela.
        app.join_link_draft = owner_link;
        assert_eq!(
            app.motivo_bloqueio_inicio(),
            Some(BloqueioInicio::SalaCheia),
            "convite da própria sala fixa cheia continua bloqueado"
        );

        drop(clients);
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trocar_tela_nao_bloqueia_por_sala_cheia_do_convite_rascunho() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-trocar-convite-cheio-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig::default();
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let room = owner.room().clone();
        let owner_link = owner.invite_link(&room).expect("owner invite");
        let (_, anchor) = crate::relay::parse_join_link(&owner_link).expect("signed invite");
        let mut clients = Vec::new();
        for _ in 0..4 {
            let client =
                crate::relay::TransmitterClient::start(crate::relay::TransmitterClientConfig {
                    brokers: vec![broker.url()],
                    room: room.clone(),
                    owner_pubhex: anchor.clone(),
                    identity_key: std::sync::Arc::new(crate::relay::new_signing_key()),
                    sources: vec![crate::relay::TransmitterSource::Screen],
                    on_granted: std::sync::Arc::new(|| {}),
                    on_lost: std::sync::Arc::new(|| {}),
                    request_retry: Duration::from_millis(250),
                });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !matches!(client.state(), crate::relay::TransmitterState::Granted(_)) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "admissão do transmissor"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            clients.push(client);
        }

        let mut app = App::test_fixture();
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.webcams = vec![webcam("Cam")];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = Some("Cam".into());
        app.escolher();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.motivo_bloqueio_inicio() != Some(BloqueioInicio::SalaCheia) {
            assert!(
                std::time::Instant::now() < deadline,
                "quatro transmissores ativos ocupam a sala fixa"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // Convite rascunho da sala lotada bloqueia um início normal...
        app.join_link_draft = owner_link;
        assert_eq!(
            app.motivo_bloqueio_inicio(),
            Some(BloqueioInicio::SalaCheia),
            "convite da sala lotada bloqueia fora da troca"
        );

        // ...mas TROCAR TELA reutiliza a vaga da sessão substituída e ignora o rascunho.
        app.session_ids = vec![7];
        app.replacing_share = Some(7);
        assert_eq!(
            app.motivo_bloqueio_inicio(),
            None,
            "TROCAR TELA não pode ser bloqueado pela lotação do convite no rascunho"
        );
        assert!(app.pode_iniciar());
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            !has_text(&out, "Sala cheia: 4 pessoas já estão transmitindo"),
            "picker em TROCAR TELA não mostra bloqueio de sala cheia: {:?}",
            rendered_texts(&out)
        );

        // Cancelar a troca volta a considerar o convite rascunho.
        app.replacing_share = None;
        assert_eq!(
            app.motivo_bloqueio_inicio(),
            Some(BloqueioInicio::SalaCheia)
        );

        drop(clients);
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn r2_area1_adding_share_ignores_full_fixed_room_and_uses_ephemeral() {
        use crate::app::RoomIntent;

        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-add-ephemeral-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let fixed_room = owner.room().clone();
        let owner_link = owner.invite_link(&fixed_room).expect("owner invite");
        let (_, anchor) = crate::relay::parse_join_link(&owner_link).expect("signed invite");

        let mut app = App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.cfg.audio = AudioChoice::Off;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.webcams = vec![webcam("Cam")];
        app.cfg.source = SourceChoice::Monitor(0);
        app.start_source_now(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            RoomIntent::Resolve,
        );
        assert!(
            app.error.is_none(),
            "transmissão local na sala fixa: {:?}",
            app.error
        );
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].room, fixed_room);

        // Three guests join the local owner's capture: four transmitters in
        // the fixed room.
        let mut clients = Vec::new();
        for _ in 0..3 {
            let client =
                crate::relay::TransmitterClient::start(crate::relay::TransmitterClientConfig {
                    brokers: vec![broker.url()],
                    room: fixed_room.clone(),
                    owner_pubhex: anchor.clone(),
                    identity_key: std::sync::Arc::new(crate::relay::new_signing_key()),
                    sources: vec![crate::relay::TransmitterSource::Screen],
                    on_granted: std::sync::Arc::new(|| {}),
                    on_lost: std::sync::Arc::new(|| {}),
                    request_retry: Duration::from_millis(250),
                });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !matches!(client.state(), crate::relay::TransmitterState::Granted(_)) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "admissão do convidado na sala fixa"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            clients.push(client);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.owner.as_ref().and_then(|o| o.occupied_slots()) != Some(4) {
            assert!(
                std::time::Instant::now() < deadline,
                "sala fixa com quatro transmissores"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // "Adicionar tela" sem convite abre uma sala efêmera: a lotação da
        // sala fixa não pode bloquear o quinto transmissor.
        app.adding_share = true;
        assert_eq!(
            app.motivo_bloqueio_inicio(),
            None,
            "início em sala efêmera não consulta a sala fixa cheia"
        );
        assert!(app.pode_iniciar());
        app.start_source_now(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            RoomIntent::Resolve,
        );
        assert!(app.error.is_none(), "segunda transmissão: {:?}", app.error);
        assert_eq!(app.sessions.len(), 2);
        assert_ne!(
            app.sessions[1].room, fixed_room,
            "a tela adicionada inicia em sala efêmera, não na fixa cheia"
        );

        drop(clients);
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_hud_reads_source_and_audio_from_the_displayed_session_not_global_draft() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-hud-tabs-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let mut app = App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.webcams = vec![webcam("Cam")];
        app.cfg.preset = 0;

        // First tab: screen + app audio (Sync).
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.cfg.audio = AudioChoice::Apps(vec!["Sync".into()]);
        app.start_source_now(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::super::RoomIntent::Resolve,
        );
        assert_eq!(
            app.sessions.len(),
            1,
            "primeira transmissão: {:?}",
            app.error
        );

        // Add a second tab: webcam only, with the global draft now webcam/off.
        app.cfg.source = SourceChoice::Webcam("Cam".into());
        app.cfg.webcam = None;
        app.cfg.audio = AudioChoice::Off;
        app.start_source_now(
            None,
            Some(crate::capture::test_source::source(320, 180)),
            super::super::RoomIntent::Resolve,
        );
        assert_eq!(
            app.sessions.len(),
            2,
            "segunda transmissão: {:?}",
            app.error
        );
        assert_eq!(app.cur, 1);

        let ctx = egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let out = run_live_ui(&ctx, &mut app);
        assert!(
            has_text(&out, "WEBCAM · SEM ÁUDIO"),
            "aba atual é a webcam sem áudio: {:?}",
            rendered_texts(&out)
        );

        // Back to tab 1: the HUD must show tab 1's source and audio, not the
        // global draft left by tab 2 (Webcam / Sem áudio).
        app.show_share(0);
        let out = run_live_ui(&ctx, &mut app);
        let texts = rendered_texts(&out);
        assert!(
            has_text(&out, "ÁUDIO SÓ DE SYNC"),
            "HUD da sessão exibida deve mostrar o áudio dela: {texts:?}"
        );
        assert!(
            !has_text(&out, "SEM ÁUDIO"),
            "HUD não pode ler o áudio do rascunho global: {texts:?}"
        );
        assert!(
            has_text(&out, crate::capture::test_source::TEST_SOURCE_NAME),
            "HUD da sessão exibida deve mostrar a fonte dela, não a webcam global: {texts:?}"
        );

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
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
    fn audio_picker_pending_include_shows_on_and_click_turns_off() {
        let mut app = App::test_fixture();
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.audio = AudioChoice::Off;
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.audio_included_apps.clear();
        app.audio_include_pending_selection = true;

        let ctx = egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let out = run_audio_picker_ui(&ctx, &mut app, Vec::new());
        assert!(has_text(&out, "Ligado"), "toggle deve aparecer ligado");
        assert!(!has_text(&out, "Desligado"));
        assert!(
            has_text(&out, "SÓ: NENHUM APP"),
            "resumo Include pendente: {:?}",
            rendered_texts(&out)
        );
        assert!(has_text(&out, "Escolher apps"));

        click_audio_picker_text(&ctx, &mut app, "Ligado");
        assert!(
            !app.audio_include_pending_selection,
            "clicar no toggle ligado desliga o áudio e limpa a pendência"
        );
        assert_eq!(app.cfg.audio, AudioChoice::Off);

        let out = run_audio_picker_ui(&ctx, &mut app, Vec::new());
        assert!(has_text(&out, "Desligado"));
        assert!(has_text(&out, "Só vídeo, sem som."));
        assert!(
            !has_text(&out, "Escolher apps"),
            "desligado não oferece escolher apps: {:?}",
            rendered_texts(&out)
        );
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

    #[cfg(target_os = "linux")]
    #[test]
    fn live_excluir_reconfigures_session_audio_without_restarting_it() {
        use crate::audio::AudioMode;

        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-audio-reconfigure-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let mut app = App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.active_audio_sessions = vec![("Teams.exe".into(), 0.8)];

        app.start_source_now(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::super::RoomIntent::Resolve,
        );
        assert_eq!(
            app.sessions.len(),
            1,
            "transmissão ao vivo: {:?}",
            app.error
        );
        assert_eq!(
            app.sessions[0].audio_mode(),
            &AudioMode::ExcludeApps(vec!["zoom".into()])
        );

        // O CI Linux roda sem daemon PipeWire: subir uma captura ativa falha
        // e o rollback devolveria a regra anterior. Para exercitar o caminho
        // real de reconfiguração ao vivo sem PipeWire, deixamos a regra
        // Include com apenas o app ativo incluído: Excluir tira o último
        // incluído e resolve para Off, modo que a sessão aplica ao vivo sem
        // recriar a captura.
        app.cfg.audio_app_mode = AudioAppMode::Include;
        app.cfg.audio = AudioChoice::Apps(vec!["Teams.exe".into()]);
        app.audio_included_apps = vec!["Teams.exe".into()];

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let out = run_audio_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            has_text(&out, "O Microsoft Teams vai aparecer na transmissão"),
            "aviso âmbar do app de chamada: {:?}",
            rendered_texts(&out)
        );
        assert!(has_text(&out, "Excluir"));
        let pos = find_text_rect(&out, "Excluir")
            .expect("botão Excluir visível")
            .center();
        run_audio_picker_ui(
            &ctx,
            &mut app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        run_audio_picker_ui(
            &ctx,
            &mut app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );

        assert!(
            app.audio_included_apps.is_empty(),
            "Excluir tira o app ativo da regra Include: {:?}",
            app.audio_included_apps
        );
        assert_eq!(app.sessions.len(), 1, "reconfiguração não recria sessão");
        assert_eq!(
            app.sessions[0].audio_mode(),
            &AudioMode::Off,
            "sessão ao vivo recebe o novo modo via reconfigure_audio"
        );
        assert!(
            app.error.is_none(),
            "reconfiguração ao vivo sem erro: {:?}",
            app.error
        );
        let out = run_audio_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            !has_text(&out, "vai aparecer na transmissão"),
            "aviso some depois de excluir: {:?}",
            rendered_texts(&out)
        );

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn global_exclusion_edit_preserves_smart_share_session_filter() {
        use crate::audio::AudioMode;

        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-sgs-global-edit-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let mut app = App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["discord".into()];

        // Smart Game Share: filtro exclusivo do jogo, independente da regra global.
        app.start_source_now_with_audio(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::super::RoomIntent::Resolve,
            Some(AudioChoice::Apps(vec!["game.exe".into()])),
        );
        assert_eq!(
            app.sessions.len(),
            1,
            "transmissão Smart ao vivo: {:?}",
            app.error
        );
        let smart_mode = AudioMode::Apps(vec![(0, "game".into())]);
        assert_eq!(app.sessions[0].audio_mode(), &smart_mode);

        // Editar a exclusão global (3.3/1.2) não pode sobrescrever o filtro Smart.
        app.set_audio_app_listed("zoom.exe", true);
        assert!(
            app.error.is_none(),
            "edição global não deve falhar por causa da sessão Smart: {:?}",
            app.error
        );
        assert!(
            app.cfg
                .audio_excluded_apps
                .iter()
                .any(|e| exe_matches(e, "zoom")),
            "regra global atualizada: {:?}",
            app.cfg.audio_excluded_apps
        );
        assert_eq!(
            app.sessions[0].audio_mode(),
            &smart_mode,
            "sessão Smart preserva o filtro exclusivo do jogo"
        );

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_hud_updates_after_audio_hot_reconfiguration() {
        use crate::audio::AudioMode;

        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-hud-audio-hot-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let mut app = App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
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

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let out = run_live_ui(&ctx, &mut app);
        assert!(
            !has_text(&out, "SEM ÁUDIO"),
            "HUD inicial deveria indicar áudio ligado: {:?}",
            rendered_texts(&out)
        );

        // Desligar o áudio do PC ao vivo (1.2/3.3) deve mudar o HUD da sessão.
        app.set_audio_pc_enabled(false);
        assert_eq!(app.sessions[0].audio_mode(), &AudioMode::Off);
        let out = run_live_ui(&ctx, &mut app);
        assert!(
            has_text(&out, "SEM ÁUDIO"),
            "HUD deve refletir o modo atual da sessão após reconfiguração: {:?}",
            rendered_texts(&out)
        );

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn excluir_call_app_warning_adds_app_to_exclude_rule() {
        let mut app = App::test_fixture();
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["zoom".into()];
        app.active_audio_sessions = vec![("Teams.exe".into(), 0.8)];

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let out = run_audio_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            has_text(&out, "O Microsoft Teams vai aparecer na transmissão"),
            "aviso âmbar do app de chamada: {:?}",
            rendered_texts(&out)
        );
        assert!(has_text(&out, "Excluir"));
        let pos = find_text_rect(&out, "Excluir")
            .expect("botão Excluir visível")
            .center();
        run_audio_picker_ui(
            &ctx,
            &mut app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        run_audio_picker_ui(
            &ctx,
            &mut app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
        assert!(
            app.cfg
                .audio_excluded_apps
                .iter()
                .any(|e| exe_matches(e, "teams")),
            "Excluir adiciona o executável ativo: {:?}",
            app.cfg.audio_excluded_apps
        );
        assert!(
            app.error.is_none(),
            "aplicação da regra sem erro: {:?}",
            app.error
        );
        let out = run_audio_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            !has_text(&out, "vai aparecer na transmissão"),
            "aviso some depois de excluir: {:?}",
            rendered_texts(&out)
        );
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

    #[cfg(target_os = "linux")]
    fn click_live_text(ctx: &egui::Context, app: &mut App, needle: &str) {
        let out = run_live_ui(ctx, app);
        let pos = find_text_rect(&out, needle)
            .unwrap_or_else(|| {
                panic!(
                    "texto {needle:?} não renderizou no ao vivo: {:?}",
                    rendered_texts(&out)
                )
            })
            .center();
        run_live_ui_events(
            ctx,
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        run_live_ui_events(
            ctx,
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
    }

    fn run_full_ui_events(
        ctx: &egui::Context,
        app: &mut App,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(1280.0, 900.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.frame_ui(ui));
        });
        out.textures_delta.clear();
        out
    }

    fn click_full_ui_text(ctx: &egui::Context, app: &mut App, needle: &str) {
        let out = run_full_ui_events(ctx, app, vec![]);
        let pos = find_text_rect(&out, needle)
            .unwrap_or_else(|| {
                panic!(
                    "texto {needle:?} não renderizou no frame completo: {:?}",
                    rendered_texts(&out)
                )
            })
            .center();
        run_full_ui_events(
            ctx,
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        run_full_ui_events(
            ctx,
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
    }

    fn run_webcam_card_ui(
        ctx: &egui::Context,
        app: &mut App,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(420.0, 520.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.webcam_card(ui, "webcam-preview-repaint");
            });
        });
        out.textures_delta.clear();
        out
    }

    fn run_live_dock_ui(
        ctx: &egui::Context,
        audio_on: bool,
        cam_on: bool,
        audio_disponivel: bool,
        events: Vec<egui::Event>,
        time: Option<f64>,
    ) -> (egui::FullOutput, LiveDockAcoes) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(800.0, 140.0),
            )),
            events,
            time,
            ..Default::default()
        };
        let mut acoes = None;
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                acoes = Some(live_dock(ui, audio_on, cam_on, audio_disponivel));
            });
        });
        out.textures_delta.clear();
        (out, acoes.expect("dock renderizado"))
    }

    struct FakeSessaoWebcam {
        ligada: bool,
        fonte: Option<Source>,
    }

    impl AlvoToggleWebcam for FakeSessaoWebcam {
        fn webcam_ligada(&self) -> bool {
            self.ligada
        }

        fn definir_fonte_webcam(&mut self, fonte: Source) {
            self.fonte = Some(fonte);
        }

        fn definir_webcam_ligada(&mut self, ligada: bool) -> anyhow::Result<()> {
            self.ligada = ligada;
            Ok(())
        }
    }

    #[test]
    fn tela02_telas_janelas_troca_grade_e_mostra_estado_vazio() {
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        #[cfg(windows)]
        {
            app.windows = vec![Source::Window {
                id: crate::capture::WindowId(1),
                title: "Janela do jogo".into(),
            }];
        }
        app.webcams = vec![webcam("Cam")];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.escolher();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);

        let out = run_picker_ui(&ctx, &mut app, vec![]);
        let texts = rendered_texts(&out);
        assert!(has_text(&out, "TELAS DETECTADAS · 1"), "{texts:?}");
        assert!(
            has_text(&out, "M0") || has_text(&out, "Monitor 1"),
            "grade de telas na aba TELAS: {texts:?}"
        );
        assert!(
            !has_text(&out, "JANELAS ABERTAS"),
            "aba TELAS não pode mostrar a grade de janelas: {texts:?}"
        );
        #[cfg(windows)]
        {
            assert!(!has_text(&out, "Janela do jogo"), "{texts:?}");
        }
        assert!(
            has_text(&out, "WEBCAM"),
            "painel lateral de webcam permanece: {texts:?}"
        );

        click_picker_text(&ctx, &mut app, "JANELAS");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        let texts = rendered_texts(&out);
        assert!(has_text(&out, "JANELAS ABERTAS"), "{texts:?}");
        assert!(
            has_text(&out, "Uma janela") || has_text(&out, "Janela do jogo"),
            "grade de janelas na aba JANELAS: {texts:?}"
        );
        assert!(
            !has_text(&out, "TELAS DETECTADAS"),
            "aba JANELAS não pode mostrar a grade de telas: {texts:?}"
        );
        assert!(
            !has_text(&out, "M0") && !has_text(&out, "Monitor 1"),
            "card de tela some ao trocar para JANELAS: {texts:?}"
        );
        assert!(
            has_text(&out, "WEBCAM"),
            "painel lateral de webcam permanece: {texts:?}"
        );

        #[cfg(windows)]
        {
            app.windows.clear();
            let out = run_picker_ui(&ctx, &mut app, vec![]);
            assert!(
                has_text(&out, "Nenhuma janela aberta"),
                "estado vazio limpo de JANELAS: {:?}",
                rendered_texts(&out)
            );
        }

        click_picker_text(&ctx, &mut app, "TELAS");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        let texts = rendered_texts(&out);
        assert!(has_text(&out, "TELAS DETECTADAS · 1"), "{texts:?}");
        assert!(
            !has_text(&out, "JANELAS ABERTAS"),
            "voltar para TELAS esconde as janelas: {texts:?}"
        );
    }

    #[test]
    fn tela02_aba_vazia_bloqueia_fonte_oculta_e_nao_inicia_transmissao() {
        let mut app = App::test_fixture();
        app.cfg.webcam = None;
        app.escolher();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);

        assert_eq!(
            bloqueio_aba_vazia(&SourceChoice::Monitor(0), FonteAba::Janelas, true),
            Some(BloqueioInicio::AbaVazia(FonteAba::Janelas)),
            "monitor selecionado com JANELAS vazia fica bloqueado"
        );
        assert_eq!(
            bloqueio_aba_vazia(&SourceChoice::Monitor(0), FonteAba::Janelas, false),
            None,
            "com janelas visíveis o monitor pode iniciar"
        );
        assert_eq!(
            bloqueio_aba_vazia(&SourceChoice::Webcam("Cam".into()), FonteAba::Janelas, true),
            None,
            "webcam-only não depende da grade vazia de Telas/Janelas"
        );
        assert!(
            BloqueioInicio::AbaVazia(FonteAba::Janelas)
                .mensagem()
                .contains("JANELAS")
                && BloqueioInicio::AbaVazia(FonteAba::Janelas)
                    .mensagem()
                    .contains("TELAS")
        );

        #[cfg(windows)]
        {
            app.monitors = vec![monitor(0)];
            app.windows.clear();
            app.cfg.source = SourceChoice::Monitor(0);
            let out = run_picker_ui(&ctx, &mut app, vec![]);
            assert!(has_text(&out, "TELAS DETECTADAS · 1"));
            click_picker_text(&ctx, &mut app, "JANELAS");
            let out = run_picker_ui(&ctx, &mut app, vec![]);
            assert!(has_text(&out, "JANELAS ABERTAS · 0 DETECTADAS"));
            assert!(has_text(&out, "Nenhuma janela aberta"));
            assert!(
                has_text(&out, "A aba JANELAS está vazia"),
                "orientação clara ao bloquear fonte da aba oculta: {:?}",
                rendered_texts(&out)
            );
            app.error = None;
            click_picker_text(&ctx, &mut app, "ENTRAR AO VIVO →");
            assert_eq!(app.tela(), Tela::Escolher, "não pode sair do seletor");
            assert!(app.sessions.is_empty(), "monitor oculto não pode iniciar");
            assert!(
                app.error.is_none(),
                "não deve tentar iniciar a fonte oculta: {:?}",
                app.error
            );
        }
        #[cfg(target_os = "linux")]
        {
            app.monitors.clear();
            app.windows.clear();
            app.cfg.source = SourceChoice::Window("portal".into());
            click_picker_text(&ctx, &mut app, "TELAS");
            let out = run_picker_ui(&ctx, &mut app, vec![]);
            assert!(has_text(&out, "TELAS DETECTADAS · 0"));
            assert!(has_text(&out, "Nenhuma tela encontrada"));
            assert!(
                has_text(&out, "A aba TELAS está vazia"),
                "orientação clara ao bloquear fonte da aba oculta: {:?}",
                rendered_texts(&out)
            );
            app.error = None;
            click_picker_text(&ctx, &mut app, "ENTRAR AO VIVO →");
            assert_eq!(app.tela(), Tela::Escolher, "não pode sair do seletor");
            assert!(app.sessions.is_empty(), "janela oculta não pode iniciar");
            assert!(
                app.pending_share.is_none(),
                "não pode abrir o portal para fonte da aba oculta"
            );
            assert!(
                app.error.is_none(),
                "não deve tentar iniciar a fonte oculta: {:?}",
                app.error
            );
        }
    }

    #[test]
    fn tela02_preview_webcam_nao_abre_com_portal_pendente() {
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        app.webcams = vec![Source::Webcam {
            name: "Cam A".into(),
            link: "test://webcam-ok".into(),
        }];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.escolher();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);

        // Portal pendente: ligar a webcam não inicia a prévia local.
        app.test_portal_pending = true;
        click_picker_text(&ctx, &mut app, "LIGAR WEBCAM");
        assert_eq!(app.cfg.webcam.as_deref(), Some("Cam A"));
        let _ = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            app.webcam_preview.is_none(),
            "prévia da webcam não pode abrir com o portal pendente"
        );
        assert!(app.webcam_preview_link.is_none());

        // Sem portal a prévia abre; se o portal ficar pendente depois, a prévia
        // ativa é parada para liberar a câmera.
        app.test_portal_pending = false;
        let _ = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(app.webcam_preview.is_some());
        app.test_portal_pending = true;
        let _ = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            app.webcam_preview.is_none(),
            "prévia ativa deve parar quando o portal fica pendente"
        );
        assert!(app.webcam_preview_link.is_none());
    }

    #[test]
    fn tela02_preview_webcam_pede_repintura_periodica() {
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        app.webcams = vec![Source::Webcam {
            name: "Cam A".into(),
            link: "test://webcam-ok".into(),
        }];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = Some("Cam A".into());
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let _ = run_webcam_card_ui(&ctx, &mut app, vec![]);
        let mut delays = Vec::new();
        let mut pediu_33ms = false;
        for _ in 0..100 {
            let out = run_webcam_card_ui(&ctx, &mut app, vec![]);
            assert!(app.webcam_preview.is_some());
            let delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(Duration::MAX);
            if delay > Duration::from_millis(20) && delay <= Duration::from_millis(40) {
                pediu_33ms = true;
                break;
            }
            delays.push(delay);
        }
        assert!(
            pediu_33ms,
            "prévia ativa na Tela 02 deve pedir repintura ~33ms; atrasos vistos: {delays:?}"
        );
    }

    #[test]
    fn webcam_desligada_nao_reativa_com_novo_link() {
        let tela = monitor(0);
        let cam = Source::Webcam {
            name: "Cam".into(),
            link: "test://cam-novo-link".into(),
        };
        // Mock de sessão/câmera: abrir a webcam real exige câmera e encoder,
        // indisponíveis no CI multiplataforma; o estado observável é ligada/fonte.
        let mut sessao = FakeSessaoWebcam {
            ligada: false,
            fonte: None,
        };
        let mut fontes = (Some(tela.clone()), None);
        let aplicada = alternar_webcam_sessao(&mut sessao, fontes.1.is_some(), Some(cam.clone()))
            .expect("WEBCAM ON ao vivo");
        if let Some(fonte) = aplicada {
            fontes.1 = Some(fonte);
        }
        assert!(sessao.ligada);
        assert_eq!(fontes.1, Some(cam.clone()));
        let aplicada = alternar_webcam_sessao(&mut sessao, fontes.1.is_some(), Some(cam.clone()))
            .expect("WEBCAM OFF ao vivo");
        assert!(aplicada.is_none());
        assert!(!sessao.ligada);
        let (tela_novo, webcam_novo) =
            fontes_para_novo_link(fontes.0.clone(), fontes.1.clone(), sessao.ligada);
        assert_eq!(tela_novo, Some(tela));
        assert_eq!(
            webcam_novo, None,
            "NOVO LINK não pode religar uma webcam desligada por WEBCAM OFF"
        );
    }

    #[test]
    fn webcam_toggle_preserva_camera_propria_da_sessao() {
        let cam_sessao = Source::Webcam {
            name: "Cam da sessão".into(),
            link: "test://cam-sessao".into(),
        };
        let cam_global = Source::Webcam {
            name: "Cam global".into(),
            link: "test://cam-global".into(),
        };
        // Mock de sessão/câmera: o CI não tem câmera nem encoder para abrir a
        // captura real; o estado observável é a fonte escolhida pela sessão.
        let mut sessao = FakeSessaoWebcam {
            ligada: true,
            fonte: Some(cam_sessao.clone()),
        };
        let aplicada = alternar_webcam_sessao(&mut sessao, true, Some(cam_global.clone()))
            .expect("desligar webcam");
        assert!(aplicada.is_none());
        assert!(!sessao.ligada);
        assert_eq!(sessao.fonte, Some(cam_sessao.clone()));
        let aplicada = alternar_webcam_sessao(&mut sessao, true, Some(cam_global.clone()))
            .expect("religar webcam");
        assert!(aplicada.is_none());
        assert!(sessao.ligada);
        assert_eq!(
            sessao.fonte,
            Some(cam_sessao),
            "WEBCAM OFF -> ON não pode trocar pela câmera global de outra aba"
        );

        // Sem câmera própria, a sessão adota a câmera global ao ligar.
        let mut nova = FakeSessaoWebcam {
            ligada: false,
            fonte: None,
        };
        let aplicada = alternar_webcam_sessao(&mut nova, false, Some(cam_global.clone()))
            .expect("ligar webcam nova");
        assert_eq!(aplicada, Some(cam_global.clone()));
        assert!(nova.ligada);
        assert_eq!(nova.fonte, Some(cam_global));
    }

    #[test]
    fn tela02_preview_webcam_para_ao_sair_pelo_roteador() {
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        app.webcams = vec![Source::Webcam {
            name: "Cam A".into(),
            link: "test://webcam-ok".into(),
        }];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = Some("Cam A".into());
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);

        for aba in ["VOLTAR", "INSTSCREEN"] {
            app.nav = Intencao::Inicio;
            app.adding_share = false;
            app.escolher();
            app.parar_preview_webcam();
            let _ = run_full_ui_events(&ctx, &mut app, vec![]);
            assert!(
                app.webcam_preview.is_some(),
                "prévia ativa antes de clicar em {aba}"
            );
            click_full_ui_text(&ctx, &mut app, aba);
            assert_ne!(app.tela(), Tela::Escolher, "aba {aba} sai da Tela 02");
            assert!(
                app.webcam_preview.is_none(),
                "prévia da Tela 02 deve ser liberada ao sair por {aba}"
            );
            assert!(app.webcam_preview_link.is_none());
        }
    }

    #[test]
    fn live_dock_audio_off_desabilitado_em_sessao_so_webcam() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        ctx.style_mut_of(egui::Theme::Dark, |s| s.interaction.tooltip_delay = 0.0);
        let (out, _) = run_live_dock_ui(&ctx, false, true, false, vec![], Some(0.0));
        assert!(has_text(&out, "ÁUDIO OFF"), "rótulo do botão de áudio");
        let pos = find_text_rect(&out, "ÁUDIO OFF")
            .expect("botão ÁUDIO OFF visível")
            .center();

        // Hover mostra a explicação de que webcam sozinha não envia áudio.
        let (_, _) = run_live_dock_ui(
            &ctx,
            false,
            true,
            false,
            vec![egui::Event::PointerMoved(pos)],
            Some(1.0),
        );
        let (_, _) = run_live_dock_ui(
            &ctx,
            false,
            true,
            false,
            vec![egui::Event::PointerMoved(pos)],
            Some(2.0),
        );
        let (out_hover, _) = run_live_dock_ui(
            &ctx,
            false,
            true,
            false,
            vec![egui::Event::PointerMoved(pos)],
            Some(3.0),
        );
        assert!(
            has_text(&out_hover, "somente de webcam")
                && has_text(&out_hover, "não transmite áudio"),
            "tooltip claro no botão desabilitado: {:?}",
            rendered_texts(&out_hover)
        );

        // Clique não dispara a alternância de áudio em sessão só webcam.
        let mut clicou_audio = false;
        let (_, acoes) = run_live_dock_ui(
            &ctx,
            false,
            true,
            false,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
            Some(4.0),
        );
        clicou_audio |= acoes.audio;
        let (_, acoes) = run_live_dock_ui(
            &ctx,
            false,
            true,
            false,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            Some(4.1),
        );
        clicou_audio |= acoes.audio;
        assert!(
            !clicou_audio,
            "ÁUDIO OFF desabilitado não pode alternar áudio"
        );

        // Com faixa de tela o botão continua clicável.
        let (out_screen, _) = run_live_dock_ui(&ctx, false, false, true, vec![], Some(5.0));
        let pos_screen = find_text_rect(&out_screen, "ÁUDIO OFF")
            .expect("botão ÁUDIO OFF com tela")
            .center();
        let (_, _) = run_live_dock_ui(
            &ctx,
            false,
            false,
            true,
            vec![egui::Event::PointerMoved(pos_screen)],
            Some(5.1),
        );
        let (_, _) = run_live_dock_ui(
            &ctx,
            false,
            false,
            true,
            vec![egui::Event::PointerButton {
                pos: pos_screen,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
            Some(5.2),
        );
        let (_, acoes) = run_live_dock_ui(
            &ctx,
            false,
            false,
            true,
            vec![egui::Event::PointerButton {
                pos: pos_screen,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            Some(5.3),
        );
        assert!(
            acoes.audio,
            "com tela o toggle de áudio continua funcionando"
        );
    }

    fn has_mirrored_texture_uv(out: &egui::FullOutput) -> bool {
        fn walk(shape: &egui::Shape) -> bool {
            match shape {
                egui::Shape::Rect(r) => r.brush.as_ref().is_some_and(|b| b.uv.min.x > b.uv.max.x),
                egui::Shape::Mesh(m) => {
                    let minx = m
                        .vertices
                        .iter()
                        .map(|v| v.pos.x)
                        .fold(f32::INFINITY, f32::min);
                    let maxx = m
                        .vertices
                        .iter()
                        .map(|v| v.pos.x)
                        .fold(f32::NEG_INFINITY, f32::max);
                    m.vertices
                        .iter()
                        .filter(|v| (v.pos.x - minx).abs() < 0.5)
                        .all(|v| v.uv.x > 0.99)
                        && m.vertices
                            .iter()
                            .filter(|v| (v.pos.x - maxx).abs() < 0.5)
                            .all(|v| v.uv.x < 0.01)
                }
                egui::Shape::Vec(v) => v.iter().any(walk),
                _ => false,
            }
        }
        out.shapes.iter().any(|c| walk(&c.shape))
    }

    #[test]
    fn tela01_refinada_copia_com_feedback_e_enter_ou_clique_abre_escolher() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-inicio-refined-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig::default();
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let link = fixed_invite_link(Some(&owner)).expect("fixed invite");
        let mut app = App::test_fixture();
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);

        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(&out, "SUA SALA ESTÁ PRONTA"));
        assert!(has_text(&out, "COPIAR LINK"));
        assert!(has_text(&out, "[ENTER]"));
        assert!(has_text(&out, "TRANSMITIR"));
        assert!(has_text(&out, "ONLINE"));

        click_picker_text(&ctx, &mut app, "COPIAR LINK");
        assert!(app.was_copied(&link), "copiou o link fixo");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            has_text(&out, "COPIADO!"),
            "feedback temporário COPIADO!: {:?}",
            rendered_texts(&out)
        );

        click_picker_text(&ctx, &mut app, "TRANSMITIR");
        assert_eq!(app.tela(), Tela::Escolher, "clique em TRANSMITIR abre 02");

        app.voltar();
        assert_eq!(app.tela(), Tela::Inicio);
        let out = run_picker_ui(
            &ctx,
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(
            has_text(&out, "SUA SALA ESTÁ PRONTA"),
            "primeiro frame ainda desenha o Início"
        );
        assert_eq!(app.tela(), Tela::Escolher, "Enter em Início abre 02");
        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela02_preview_webcam_espelhado_e_limpeza_deterministica() {
        let cam_ok = Source::Webcam {
            name: "Cam A".into(),
            link: "test://webcam-ok".into(),
        };
        let cam_fail = Source::Webcam {
            name: "Cam B".into(),
            link: "test://webcam-fail".into(),
        };
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        app.webcams = vec![cam_ok, cam_fail];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.escolher();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);

        // Ligar: abre WebcamPreview e desenha o pill + preview espelhado.
        click_picker_text(&ctx, &mut app, "LIGAR WEBCAM");
        assert_eq!(app.cfg.webcam.as_deref(), Some("Cam A"));
        std::thread::sleep(Duration::from_millis(120));
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            has_text(&out, "PREVIEW · ESPELHADO"),
            "pill glassmórfico da prévia: {:?}",
            rendered_texts(&out)
        );
        assert!(has_text(&out, "CAM ON"));
        assert!(
            has_mirrored_texture_uv(&out),
            "prévia da webcam precisa usar UV espelhado horizontalmente"
        );
        let preview = app
            .webcam_preview
            .as_ref()
            .expect("WebcamPreview viva na Tela 02");
        let frame = preview.latest().expect("quadro da webcam de teste");
        let weak_off = Arc::downgrade(&frame.rgba);
        drop(frame);

        // Desligar libera imediatamente o preview e os bytes do quadro.
        click_picker_text(&ctx, &mut app, "WEBCAM LIGADA");
        assert_eq!(app.cfg.webcam, None);
        assert!(app.webcam_preview.is_none(), "preview dropado ao desligar");
        assert!(
            weak_off.upgrade().is_none(),
            "bytes do quadro liberados ao desligar a webcam"
        );

        // Religar e trocar de dispositivo: o preview antigo não sobrevive.
        click_picker_text(&ctx, &mut app, "LIGAR WEBCAM");
        std::thread::sleep(Duration::from_millis(120));
        let _ = run_picker_ui(&ctx, &mut app, vec![]);
        let old = app
            .webcam_preview
            .as_ref()
            .expect("preview religado")
            .latest()
            .expect("quadro religado");
        let weak_device = Arc::downgrade(&old.rgba);
        drop(old);
        app.cfg.webcam = Some("Cam B".into());
        let _ = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            weak_device.upgrade().is_none(),
            "trocar de câmera libera o preview anterior"
        );
        let out = render_picker_ate_erro_webcam(&ctx, &mut app);
        let texts = rendered_texts(&out);
        assert!(
            has_text(&out, "Prévia da webcam indisponível")
                && has_text(&out, "A webcam foi desconectada."),
            "falha da câmera aparece em pt-BR no painel: {texts:?}"
        );
        assert!(
            has_text(&out, "só de tela continua disponível"),
            "erro da webcam não bloqueia transmissão só de tela: {texts:?}"
        );
        assert_eq!(app.cfg.source, SourceChoice::Monitor(0));
        assert!(
            app.pode_iniciar(),
            "tela válida continua podendo entrar ao vivo"
        );
        assert!(app.webcam_preview_error.is_some());

        // Voltar da Tela 02 dropa o preview (mesmo ligado).
        app.cfg.webcam = Some("Cam A".into());
        let _ = run_picker_ui(&ctx, &mut app, vec![]);
        std::thread::sleep(Duration::from_millis(120));
        let _ = run_picker_ui(&ctx, &mut app, vec![]);
        let frame = app
            .webcam_preview
            .as_ref()
            .expect("preview ok antes de sair")
            .latest()
            .expect("quadro ok");
        let weak_leave = Arc::downgrade(&frame.rgba);
        drop(frame);
        click_picker_text(&ctx, &mut app, "VOLTAR");
        assert_eq!(app.tela(), Tela::Inicio);
        assert!(
            app.webcam_preview.is_none(),
            "preview dropado ao sair da 02"
        );
        assert!(weak_leave.upgrade().is_none());

        // CTA: o preview é dropado antes de iniciar a transmissão.
        app.escolher();
        app.cfg.webcam = Some("Cam A".into());
        let _ = run_picker_ui(&ctx, &mut app, vec![]);
        std::thread::sleep(Duration::from_millis(120));
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            has_text(&out, "ENTRAR AO VIVO →"),
            "CTA com seta Stitch: {:?}",
            rendered_texts(&out)
        );
        let frame = app
            .webcam_preview
            .as_ref()
            .expect("preview ok antes do CTA")
            .latest()
            .expect("quadro antes do CTA");
        let weak_cta = Arc::downgrade(&frame.rgba);
        drop(frame);
        click_picker_text(&ctx, &mut app, "ENTRAR AO VIVO →");
        assert!(
            app.webcam_preview.is_none(),
            "CTA dropa o preview antes de criar a sessão"
        );
        assert!(weak_cta.upgrade().is_none());
    }

    #[test]
    fn tela02_webcam_ausente_ou_com_falha_nao_bloqueia_tela() {
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        app.webcams = vec![Source::Webcam {
            name: "Cam Falha".into(),
            link: "test://webcam-fail".into(),
        }];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.escolher();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        click_picker_text(&ctx, &mut app, "LIGAR WEBCAM");
        let out = render_picker_ate_erro_webcam(&ctx, &mut app);
        assert!(has_text(&out, "A webcam foi desconectada."));
        assert!(app.pode_iniciar());

        // Sem câmera nenhuma: mensagem clara e tela ainda selecionável.
        app.cfg.webcam = None;
        app.webcams.clear();
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(&out, "Nenhuma webcam encontrada"));
        assert!(has_text(&out, "CÂMERA DESLIGADA"));
        assert_eq!(app.cfg.source, SourceChoice::Monitor(0));
        assert!(app.pode_iniciar());
        assert!(app.webcam_preview.is_none());
    }

    #[test]
    fn tela02_dock_audio_preserva_por_app_e_cta_bloqueia_sem_fonte() {
        let mut app = App::test_fixture();
        app.monitors = vec![monitor(0)];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = None;
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.audio_app_mode = AudioAppMode::Exclude;
        app.cfg.audio_excluded_apps = vec!["discord.exe".into(), "ZOOM".into()];
        app.audio_included_apps = vec!["game.exe".into()];
        app.escolher();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(
            has_text(&out, "ÁUDIO DO PC · ON"),
            "toggle do dock: {:?}",
            rendered_texts(&out)
        );
        assert!(has_text(&out, "SIMULCAST"), "telemetria de simulcast");
        assert!(has_text(&out, "ENTRAR AO VIVO →"));

        click_picker_text(&ctx, &mut app, "ÁUDIO DO PC · ON");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(&out, "ÁUDIO DO PC · OFF"));
        assert_eq!(
            app.cfg.audio_excluded_apps,
            vec!["discord.exe", "ZOOM"],
            "exclusões por app preservadas ao desligar"
        );
        assert_eq!(app.audio_included_apps, vec!["game.exe"]);

        click_picker_text(&ctx, &mut app, "ÁUDIO DO PC · OFF");
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(&out, "ÁUDIO DO PC · ON"));
        assert_eq!(app.cfg.audio_excluded_apps, vec!["discord.exe", "ZOOM"]);
        assert_eq!(app.audio_included_apps, vec!["game.exe"]);

        // Sem fonte válida o CTA não inicia sessão nem portal.
        app.cfg.source = SourceChoice::Window(String::new());
        app.cfg.webcam = None;
        let out = run_picker_ui(&ctx, &mut app, vec![]);
        assert!(has_text(&out, "ENTRAR AO VIVO →"));
        click_picker_text(&ctx, &mut app, "ENTRAR AO VIVO →");
        assert_eq!(app.tela(), Tela::Escolher);
        assert!(app.sessions.is_empty());
        #[cfg(target_os = "linux")]
        assert!(app.pending_share.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tela03_trocar_tela_substitui_fonte_na_mesma_sala_sem_duplicar_sessao() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-trocar-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let mut app = App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.audio = AudioChoice::Off;
        app.cfg.preset = 0;

        let old_source = crate::capture::test_source::source(320, 180);
        app.start_source_now(
            Some(old_source.clone()),
            None,
            super::super::RoomIntent::Resolve,
        );
        assert_eq!(app.sessions.len(), 1, "sessão inicial: {:?}", app.error);
        let room_before = app.sessions[0].room.clone();
        let fixed_room = app.owner.as_ref().unwrap().room().clone();
        assert_eq!(room_before, fixed_room);

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);

        // TROCAR TELA abre o seletor; VOLTAR cancela a troca e preserva a sessão.
        click_live_text(&ctx, &mut app, "TROCAR TELA");
        assert_eq!(app.tela(), Tela::Escolher);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].room, room_before);
        click_picker_text(&ctx, &mut app, "VOLTAR");
        assert_eq!(app.tela(), Tela::Transmitindo);
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].room, room_before);
        assert_eq!(app.session_sources[0].0.as_ref(), Some(&old_source));

        // Confirmar uma nova fonte substitui a transmissão atual na mesma sala.
        click_live_text(&ctx, &mut app, "TROCAR TELA");
        assert_eq!(app.tela(), Tela::Escolher);
        let new_source = crate::capture::test_source::source(640, 360);
        app.start_source_now(
            Some(new_source.clone()),
            None,
            super::super::RoomIntent::Resolve,
        );
        assert!(app.error.is_none(), "nova transmissão: {:?}", app.error);
        assert_eq!(app.tela(), Tela::Transmitindo);
        assert_eq!(app.sessions.len(), 1, "trocar tela não duplica a sessão");
        assert_eq!(app.sessions[0].room, room_before, "mesma sala fixa");
        assert_eq!(
            app.owner.as_ref().unwrap().room(),
            &room_before,
            "posse da sala fixa preservada"
        );
        assert_eq!(app.session_sources.len(), 1);
        assert_eq!(app.session_sources[0].0.as_ref(), Some(&new_source));

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela03_trocar_tela_limpa_previa_ativa_e_textura_sem_gpu() {
        use std::sync::{Arc, Mutex};

        // Sessão real exige pipeline de GPU; o fake publica o mesmo contrato de prévia da Tela 03.
        struct SessaoDaTela03 {
            preview: Arc<Mutex<Option<crate::webcam::PreviewFrame>>>,
        }
        impl SessaoDaTela03 {
            fn webcam_preview_frame(&self) -> Option<crate::webcam::PreviewFrame> {
                self.preview.lock().unwrap().clone()
            }
        }
        impl super::SessaoComPreviewWebcam for SessaoDaTela03 {
            fn limpar_preview_webcam(&self) {
                self.preview.lock().unwrap().take();
            }
        }

        let frame = crate::webcam::PreviewFrame::new(160, 90, vec![0u8; 160 * 90 * 4], 11)
            .expect("quadro RGBA da webcam");
        let session = SessaoDaTela03 {
            preview: Arc::new(Mutex::new(Some(frame))),
        };
        assert!(
            session.webcam_preview_frame().is_some(),
            "prévia ativa precisa estar publicada antes de TROCAR TELA"
        );

        let ctx = egui::Context::default();
        let tex = ctx.load_texture(
            "webcam-live-trocar-tela",
            egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255, 0, 0, 255]),
            egui::TextureOptions::LINEAR,
        );
        let mut app = App::test_fixture();
        app.session_ids = vec![99];
        app.cur = 0;
        app.adding_share = true;
        app.webcam_live_tex = Some((11, tex));
        assert!(app.webcam_live_tex.is_some());

        super::aplicar_trocar_tela(
            Some(&session),
            &mut app.webcam_live_tex,
            &mut app.adding_share,
            &mut app.replacing_share,
            &app.session_ids,
            app.cur,
        );

        assert!(
            session.webcam_preview_frame().is_none(),
            "prévia da webcam limpa ao executar TROCAR TELA"
        );
        assert!(app.webcam_live_tex.is_none(), "textura ao vivo zerada");
        assert_eq!(app.replacing_share, Some(99));
        assert!(!app.adding_share);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tela03_pip_espelhado_telemetria_e_toggles_preservam_sala() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-live-refined-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let mut app = App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.webcams = vec![Source::Webcam {
            name: "Cam".into(),
            link: "test://webcam-track-ui-live".into(),
        }];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.webcam = Some("Cam".into());
        app.cfg.audio = AudioChoice::Auto;
        app.cfg.preset = 0;
        let cam = app.webcams[0].clone();
        // Mock de câmera/encoder de GPU: o container Linux de CI não tem VA-API,
        // então a faixa secundária de webcam não inicia; a sessão de tela roda
        // no OpenH264 software e a Tela 03 recebe o estado ligado e um quadro
        // RGBA sintético para o PiP espelhado e os toggles.
        let publicar_quadro_webcam = |session: &crate::session::Session| {
            let frame = crate::webcam::PreviewFrame::new(320, 180, vec![0u8; 320 * 180 * 4], 1)
                .expect("quadro RGBA sintético da webcam");
            *session.webcam_preview().lock().unwrap() = Some(frame);
        };
        app.start_source_now(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::super::RoomIntent::Resolve,
        );
        assert_eq!(app.sessions.len(), 1, "sessão ao vivo: {:?}", app.error);
        let audio_inicial = app.sessions[0].audio_mode().clone();
        assert_ne!(audio_inicial, crate::audio::AudioMode::Off);
        app.sessions[0].set_webcam_source(Some(cam));
        app.sessions[0].hub.set_sender_tracks(true, true);
        publicar_quadro_webcam(&app.sessions[0]);
        assert!(
            app.sessions[0].webcam_enabled(),
            "webcam de teste liga na sessão"
        );
        let room_before = app.sessions[0].room.clone();
        let lan_before = app.sessions[0].lan_links.clone();
        let hub_before = app.sessions[0].hub.clone();
        let started_before = app.sessions[0].started;
        let assert_same_session = |app: &App, stage: &str| {
            assert_eq!(app.sessions.len(), 1, "{stage}: sessão única");
            let s = &app.sessions[0];
            assert!(
                std::sync::Arc::ptr_eq(&hub_before, &s.hub),
                "{stage}: sessão recriada/substituída"
            );
            assert_eq!(s.started, started_before, "{stage}: sessão recriada");
            assert_eq!(s.room.id, room_before.id, "{stage}: sala id");
            assert_eq!(s.room.token, room_before.token, "{stage}: sala token");
            assert_eq!(s.lan_links, lan_before, "{stage}: links lan");
        };
        let frame = {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(f) = app.sessions[0].webcam_preview_frame() {
                    break f;
                }
                if std::time::Instant::now() >= deadline {
                    panic!("prévia da webcam não publicou quadro na sessão");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        assert!(frame.width > 0 && frame.height > 0);
        {
            let mut last = app.sessions[0].last.lock().unwrap();
            last.fps_encoded = 61.0;
            last.kbps = 8200.0;
            last.encode_p99 = 17.5;
            last.target_kbps = 9000;
        }

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let out = run_live_ui(&ctx, &mut app);
        let texts = rendered_texts(&out);
        for needle in [
            "AO VIVO",
            "TAXA",
            "BITRATE",
            "LATÊNCIA",
            "REDE",
            "ASSISTINDO (0)",
            "COPIAR LINK DA SALA",
            "TROCAR TELA",
            "PARAR TRANSMISSÃO",
            "WEBCAM ON",
            "ÁUDIO ON",
            "VOCÊ · CAM",
            "61 FPS",
            "8.2 Mbps ↑",
            "~18 ms",
        ] {
            assert!(has_text(&out, needle), "faltou {needle:?}: {texts:?}");
        }
        assert!(
            has_mirrored_texture_uv(&out),
            "PiP da webcam no ao vivo precisa ser espelhado horizontalmente"
        );

        // WEBCAM ON -> OFF mantém sala, servidor e tela; some o PiP.
        click_live_text(&ctx, &mut app, "WEBCAM ON");
        assert!(!app.sessions[0].webcam_enabled());
        assert_same_session(&app, "webcam off");
        assert!(app.sessions[0].webcam_preview_frame().is_none());
        let out = run_live_ui(&ctx, &mut app);
        assert!(has_text(&out, "WEBCAM OFF"));
        assert!(
            !has_text(&out, "VOCÊ · CAM"),
            "PiP some quando webcam desliga: {:?}",
            rendered_texts(&out)
        );

        // WEBCAM OFF -> ON: sem VA-API falha com erro explícito, sem simular sucesso.
        app.live_webcam_error = None;
        click_live_text(&ctx, &mut app, "WEBCAM OFF");
        assert_same_session(&app, "webcam on");
        if !app.sessions[0].webcam_enabled() {
            let erro = app
                .live_webcam_error
                .as_deref()
                .unwrap_or_else(|| panic!("webcam não ligou e não reportou erro"));
            let erro_lower = erro.to_lowercase();
            assert!(
                erro_lower.contains("hardware")
                    || erro_lower.contains("va-api")
                    || erro_lower.contains("vaapi"),
                "erro de webcam deve corresponder à ausência de hardware/VA-API: {erro}"
            );
        } else {
            assert!(
                app.live_webcam_error.is_none(),
                "webcam ligou mas deixou erro: {:?}",
                app.live_webcam_error
            );
        }

        // ÁUDIO ON -> OFF -> ON sem recriar a sessão nem mascarar falha de PipeWire.
        assert_ne!(app.sessions[0].audio_mode(), &crate::audio::AudioMode::Off);
        app.error = None;
        click_live_text(&ctx, &mut app, "ÁUDIO ON");
        assert_same_session(&app, "áudio off");
        assert_eq!(app.sessions[0].audio_mode(), &crate::audio::AudioMode::Off);
        assert!(
            app.error.is_none(),
            "desligar áudio não deveria falhar: {:?}",
            app.error
        );
        let out = run_live_ui(&ctx, &mut app);
        assert!(has_text(&out, "ÁUDIO OFF"));
        click_live_text(&ctx, &mut app, "ÁUDIO OFF");
        assert_same_session(&app, "áudio on");
        if app.sessions[0].audio_mode() == &crate::audio::AudioMode::Off {
            let erro = app
                .error
                .as_deref()
                .unwrap_or_else(|| panic!("religar áudio falhou sem erro reportado"));
            assert!(
                erro.to_lowercase().contains("pipewire"),
                "erro de áudio deve corresponder à ausência de PipeWire: {erro}"
            );
        } else {
            assert!(
                app.error.is_none(),
                "áudio religou mas deixou erro: {:?}",
                app.error
            );
        }

        // Garante uma prévia ativa antes de sair pelo TROCAR TELA. A faixa de
        // webcam precisa estar ligada para o frame do ao vivo não limpar a
        // prévia antes do clique; assim a ação apaga um PreviewFrame ativo.
        app.sessions[0].hub.set_sender_tracks(true, true);
        publicar_quadro_webcam(&app.sessions[0]);
        assert!(
            app.sessions[0].webcam_enabled(),
            "webcam ligada para manter a prévia ativa até o clique"
        );
        assert!(
            app.sessions[0].webcam_preview_frame().is_some(),
            "prévia ativa precisa estar publicada antes de TROCAR TELA"
        );
        let out = run_live_ui(&ctx, &mut app);
        assert!(
            has_text(&out, "TROCAR TELA") && app.sessions[0].webcam_preview_frame().is_some(),
            "prévia ativa continua publicada no frame que antecede TROCAR TELA"
        );
        click_live_text(&ctx, &mut app, "TROCAR TELA");
        assert_eq!(app.tela(), Tela::Escolher);
        assert_same_session(&app, "trocar tela abre seletor");
        assert!(
            app.sessions[0].webcam_preview_frame().is_none(),
            "prévia da webcam desligada ao sair da Tela 03"
        );
        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tela03_grade_telemetria_molduras_cabem_no_viewport_780px_sem_gpu() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let series = [0.2_f32, 0.8, 0.5, 0.65];
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(780.0, 900.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.allocate_ui_with_layout(
                        vec2(450.0, 900.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(450.0);
                            egui::Frame::new()
                                .inner_margin(Margin::symmetric(24, 14))
                                .show(ui, |ui| {
                                    ui.set_width(402.0);
                                    egui::ScrollArea::vertical()
                                        .id_salt("telemetria-780-test")
                                        .auto_shrink(false)
                                        .show(ui, |ui| {
                                            ui.set_width(402.0);
                                            grade_telemetria(
                                                ui,
                                                &[
                                                    (
                                                        "TAXA",
                                                        "61 FPS",
                                                        accent(),
                                                        TelemetryGraph::Sparkline(&series),
                                                    ),
                                                    (
                                                        "BITRATE",
                                                        "8.2 Mbps",
                                                        text(),
                                                        TelemetryGraph::Sparkline(&series),
                                                    ),
                                                    (
                                                        "LATÊNCIA",
                                                        "17.5 ms",
                                                        info(),
                                                        TelemetryGraph::Sparkline(&series),
                                                    ),
                                                    (
                                                        "REDE",
                                                        "ÓTIMA",
                                                        info(),
                                                        TelemetryGraph::Bars(&series),
                                                    ),
                                                ],
                                            );
                                        });
                                });
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(330.0, 900.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(330.0);
                        },
                    );
                });
            });
        });
        out.textures_delta.clear();
        assert_telemetria_grade_780(&out);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tela03_telemetria_780px_grade_2x2_sem_overflow() {
        let dir = std::env::temp_dir().join(format!(
            "instscreen-share-live-780-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broker = SimulatedBroker::start();
        let mut cfg = AppConfig {
            brokers: vec![broker.url()],
            http_port: 0,
            ..Default::default()
        };
        let owner = OwnerPresence::enter(
            &mut cfg,
            &path,
            RelayConfig {
                brokers: vec![broker.url()],
            },
            false,
        )
        .unwrap()
        .expect("fixed room owner");
        let mut app = App::test_fixture();
        app.test_config_path = Some(path.clone());
        app.cfg = cfg;
        app.owner = Some(owner);
        app.monitors = vec![monitor(0)];
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.audio = AudioChoice::Off;
        app.cfg.preset = 0;
        app.start_source_now(
            Some(crate::capture::test_source::source(320, 180)),
            None,
            super::super::RoomIntent::Resolve,
        );
        assert_eq!(app.sessions.len(), 1, "sessão ao vivo: {:?}", app.error);
        {
            let mut last = app.sessions[0].last.lock().unwrap();
            last.fps_encoded = 61.0;
            last.kbps = 8200.0;
            last.encode_p99 = 17.5;
            last.target_kbps = 9000;
        }
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);

        let out = run_live_ui_events_at(&ctx, &mut app, vec2(780.0, 900.0), vec![]);
        let texts = rendered_texts(&out);
        let mut rects = Vec::new();
        for label in ["TAXA", "BITRATE", "LATÊNCIA", "REDE"] {
            let rect = find_text_rect(&out, label)
                .unwrap_or_else(|| panic!("card {label} não renderizou a 780px: {texts:?}"));
            assert!(
                rect.left() >= 0.0 && rect.right() <= 450.0,
                "card {label} transbordou o viewport a 780px: {rect:?}"
            );
            assert!(
                rect.top() >= 0.0 && rect.bottom() <= 900.0,
                "card {label} saiu do viewport vertical a 780px: {rect:?}"
            );
            rects.push(rect);
        }
        let (taxa, bitrate, latencia, rede) = (rects[0], rects[1], rects[2], rects[3]);
        assert!(
            (taxa.top() - bitrate.top()).abs() < 1.0,
            "TAXA e BITRATE formam a primeira linha do 2x2: {taxa:?} {bitrate:?}"
        );
        assert!(
            (latencia.top() - rede.top()).abs() < 1.0,
            "LATÊNCIA e REDE formam a segunda linha do 2x2: {latencia:?} {rede:?}"
        );
        assert!(
            latencia.top() > taxa.bottom(),
            "segunda linha fica abaixo da primeira: {taxa:?} {latencia:?}"
        );

        // Geometria real das molduras/bordas chanfradas dos 4 cards no viewport
        // de 780px: cabem na coluna, no viewport, sem recorte nem sobreposição.
        assert_telemetria_grade_780(&out);

        // Com espaço sobrando, a fileira volta a ser 1x4.
        let out = run_live_ui_events_at(&ctx, &mut app, vec2(1280.0, 900.0), vec![]);
        let wide: Vec<_> = ["TAXA", "BITRATE", "LATÊNCIA", "REDE"]
            .into_iter()
            .map(|label| {
                find_text_rect(&out, label)
                    .unwrap_or_else(|| panic!("card {label} não renderizou a 1280px"))
            })
            .collect();
        assert!(
            wide.iter().all(|r| (r.top() - wide[0].top()).abs() < 1.0),
            "a 1280px os quatro cards ficam numa única fileira: {wide:?}"
        );

        drop(app);
        drop(broker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Clone, Copy, Debug)]
    struct RectShapeInfo {
        rect: Rect,
        fill: Color32,
    }

    fn rect_shapes_de(shape: &egui::Shape, out: &mut Vec<RectShapeInfo>) {
        match shape {
            egui::Shape::Rect(r) => out.push(RectShapeInfo {
                rect: r.rect,
                fill: r.fill,
            }),
            egui::Shape::Path(p) => {
                if !p.points.is_empty() {
                    let (mut min_x, mut min_y, mut max_x, mut max_y) = (
                        f32::INFINITY,
                        f32::INFINITY,
                        f32::NEG_INFINITY,
                        f32::NEG_INFINITY,
                    );
                    for pt in &p.points {
                        min_x = min_x.min(pt.x);
                        min_y = min_y.min(pt.y);
                        max_x = max_x.max(pt.x);
                        max_y = max_y.max(pt.y);
                    }
                    out.push(RectShapeInfo {
                        rect: Rect::from_min_max(pos2(min_x, min_y), pos2(max_x, max_y)),
                        fill: p.fill,
                    });
                }
            }
            egui::Shape::Vec(v) => {
                for s in v {
                    rect_shapes_de(s, out);
                }
            }
            _ => {}
        }
    }

    fn rect_shapes(out: &egui::FullOutput) -> Vec<RectShapeInfo> {
        let mut shapes = Vec::new();
        for clipped in &out.shapes {
            rect_shapes_de(&clipped.shape, &mut shapes);
        }
        shapes
    }

    #[cfg(target_os = "linux")]
    fn render_live_at_any(
        ctx: &egui::Context,
        app: &mut App,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), size)),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.live(ui));
        });
        out.textures_delta.clear();
        out
    }

    #[cfg(target_os = "linux")]
    fn click_live_pos(ctx: &egui::Context, app: &mut App, pos: egui::Pos2) -> egui::FullOutput {
        let _ = render_live_at_any(
            ctx,
            app,
            vec2(1440.0, 1024.0),
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        render_live_at_any(
            ctx,
            app,
            vec2(1440.0, 1024.0),
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_dock_at(
        ctx: &egui::Context,
        w: f32,
        h: f32,
        audio_on: bool,
        cam_on: bool,
        audio_disponivel: bool,
        events: Vec<egui::Event>,
        time: Option<f64>,
    ) -> (egui::FullOutput, LiveDockAcoes) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(w, h))),
            events,
            time,
            ..Default::default()
        };
        let mut acoes = None;
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    acoes = Some(live_dock(ui, audio_on, cam_on, audio_disponivel));
                });
        });
        out.textures_delta.clear();
        (out, acoes.expect("dock renderizado"))
    }

    fn click_dock_pos(
        ctx: &egui::Context,
        w: f32,
        h: f32,
        audio_on: bool,
        cam_on: bool,
        audio_disponivel: bool,
        pos: egui::Pos2,
    ) -> (egui::FullOutput, LiveDockAcoes) {
        let _ = render_dock_at(
            ctx,
            w,
            h,
            audio_on,
            cam_on,
            audio_disponivel,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
            None,
        );
        render_dock_at(
            ctx,
            w,
            h,
            audio_on,
            cam_on,
            audio_disponivel,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            None,
        )
    }

    fn render_peer_row_ui(
        ctx: &egui::Context,
        p: &PeerInfo,
        enc: &EncoderState,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Rect, Option<u64>) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(342.0, 100.0),
            )),
            events,
            ..Default::default()
        };
        let mut kick = None;
        let mut row = Rect::NOTHING;
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    row = peer_row_refinado(ui, p, enc, 6000, &mut kick).rect;
                });
        });
        out.textures_delta.clear();
        (out, row, kick)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_sala_popover_ui_at(
        ctx: &egui::Context,
        size: egui::Vec2,
        anchor: Rect,
        private: bool,
        waiting: &[String],
        lan: Option<&str>,
        lan_copiado: bool,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, SalaPopoverAcoes) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), size)),
            events,
            ..Default::default()
        };
        let screen = Rect::from_min_size(egui::pos2(0.0, 0.0), size);
        let mut acoes = None;
        let mut out = ctx.run_ui(input, |ctx| {
            acoes = Some(render_sala_popover(
                ctx,
                anchor,
                screen,
                private,
                waiting,
                lan,
                lan_copiado,
            ));
        });
        out.textures_delta.clear();
        (out, acoes.expect("janela da sala"))
    }

    fn render_sala_popover_ui(
        ctx: &egui::Context,
        anchor: Rect,
        private: bool,
        waiting: &[String],
        lan: Option<&str>,
        lan_copiado: bool,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, SalaPopoverAcoes) {
        render_sala_popover_ui_at(
            ctx,
            vec2(1440.0, 1024.0),
            anchor,
            private,
            waiting,
            lan,
            lan_copiado,
            events,
        )
    }

    fn click_sala_popover_text_at(
        ctx: &egui::Context,
        size: egui::Vec2,
        anchor: Rect,
        private: bool,
        waiting: &[String],
        lan: Option<&str>,
        needle: &str,
    ) -> SalaPopoverAcoes {
        let (out, _) =
            render_sala_popover_ui_at(ctx, size, anchor, private, waiting, lan, false, vec![]);
        let pos = find_text_rect(&out, needle)
            .unwrap_or_else(|| panic!("texto {needle:?} não apareceu na janela da sala"))
            .center();
        let _ = render_sala_popover_ui_at(
            ctx,
            size,
            anchor,
            private,
            waiting,
            lan,
            false,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        let (_, acoes) = render_sala_popover_ui_at(
            ctx,
            size,
            anchor,
            private,
            waiting,
            lan,
            false,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
        acoes
    }

    fn click_sala_popover_text(
        ctx: &egui::Context,
        anchor: Rect,
        private: bool,
        waiting: &[String],
        lan: Option<&str>,
        needle: &str,
    ) -> SalaPopoverAcoes {
        click_sala_popover_text_at(
            ctx,
            vec2(1440.0, 1024.0),
            anchor,
            private,
            waiting,
            lan,
            needle,
        )
    }

    #[cfg(target_os = "linux")]
    fn fonte_teste_live() -> Source {
        crate::capture::test_source::source(320, 180)
    }

    #[cfg(target_os = "linux")]
    fn boot_live_ui_app() -> (App, SimulatedBroker) {
        let broker = SimulatedBroker::start();
        let mut app = App::test_fixture();
        app.cfg.brokers = vec![broker.url()];
        app.cfg.http_port = 0;
        app.cfg.audio = AudioChoice::Off;
        app.cfg.source = SourceChoice::Monitor(0);
        app.cfg.preset = 0;
        app.monitors = vec![monitor(0)];
        let fonte = fonte_teste_live();
        app.start_source_now_with_audio(
            Some(fonte),
            None,
            super::super::RoomIntent::Resolve,
            Some(AudioChoice::Off),
        );
        assert_eq!(app.sessions.len(), 1, "sessão ao vivo: {:?}", app.error);
        app.sessions[0].set_preview(true);
        (app, broker)
    }

    #[test]
    fn tela03_medidas_dos_controles_e_graficos_com_variacao() {
        assert_eq!(HUD_TELEMETRY_HEIGHT, 90.0);
        assert_eq!(cor_texto_vidro_vivo(), Color32::from_rgb(0xF2, 0xF2, 0xF7));
        assert_eq!(cor_texto_vidro_vivo(), text());
        assert_eq!(LIVE_TELEMETRY_GAP, 16.0);
        assert_eq!(LIVE_VIEWER_ROW_HEIGHT, 70.0);
        assert_eq!(LIVE_SIGNAL_BAR_HEIGHTS, [6.0, 8.0, 12.0, 14.0]);

        let r = Rect::from_min_size(pos2(0.0, 0.0), vec2(48.0, 16.0));
        let pts = live_sparkline_points(r, &[58.0, 59.0, 60.0]);
        assert_eq!(pts.len(), 3);
        assert!(pts[1].y < pts[0].y && pts[2].y < pts[1].y);
        assert!(
            (pts[0].y - pts[2].y).abs() > 13.0,
            "sparkline precisa usar todo o min/max: {pts:?}"
        );
        let flat = live_sparkline_points(r, &[60.0, 60.0, 60.0]);
        assert!(flat.iter().all(|p| (p.y - r.center().y).abs() < 0.01));

        let bars_r = Rect::from_min_size(pos2(100.0, 20.0), vec2(22.0, 14.0));
        let bars = live_bitrate_bars_geometry(bars_r, &[0.0, 0.0, 1.0, 2.0, 4.0, 8.0]);
        assert_eq!(bars.len(), 4, "somente as quatro últimas amostras");
        assert!((bars[0].0.width() - 4.0).abs() < 0.01);
        for (i, (bar, frac)) in bars.iter().enumerate() {
            assert!((bar.left() - (bars_r.left() + i as f32 * 6.0)).abs() < 0.01);
            assert!(*frac >= 0.6 - 1e-4 && *frac <= 1.0 + 1e-4);
        }
        assert!((bars[3].0.right() - bars_r.right()).abs() < 0.01);
        assert!((bars[1].0.left() - bars[0].0.right() - 2.0).abs() < 0.01);
        assert!(bars[0].0.height() < bars[3].0.height());

        assert_eq!(signal_level_vivo(false, Some(10), None), 0);
        assert_eq!(signal_level_vivo(true, Some(60), None), 4);
        assert_eq!(signal_level_vivo(true, Some(61), None), 3);
        assert_eq!(signal_level_vivo(true, Some(120), None), 3);
        assert_eq!(signal_level_vivo(true, Some(121), None), 2);
        assert_eq!(signal_level_vivo(true, Some(250), None), 2);
        assert_eq!(signal_level_vivo(true, Some(251), None), 1);
        assert_eq!(signal_level_vivo(true, None, None), 4);
        assert_eq!(signal_level_vivo(true, Some(30), Some(1.0)), 4);
        assert_eq!(signal_level_vivo(true, Some(30), Some(1.1)), 2);
        assert_eq!(signal_level_vivo(true, Some(30), Some(5.0)), 2);
        assert_eq!(signal_level_vivo(true, Some(30), Some(5.1)), 1);
        assert_eq!(signal_color_vivo(0, accent()), border());
        assert_eq!(signal_color_vivo(1, accent()), warn());
        assert_eq!(signal_color_vivo(2, info()), warn());
        assert_eq!(signal_color_vivo(3, info()), info());
        assert_eq!(signal_color_vivo(4, accent()), accent());

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let series = [58.0_f32, 60.0, 59.0, 60.0];
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(900.0, 180.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(Rect::from_min_size(pos2(0.0, 0.0), vec2(792.0, 180.0))),
                        |ui| {
                            grade_telemetria(
                                ui,
                                &[
                                    (
                                        "TAXA",
                                        "60 FPS",
                                        accent(),
                                        TelemetryGraph::Sparkline(&series),
                                    ),
                                    (
                                        "BITRATE",
                                        "8.2 Mbps ↑",
                                        text(),
                                        TelemetryGraph::Bars(&series),
                                    ),
                                    (
                                        "LATÊNCIA",
                                        "~120 ms",
                                        info(),
                                        TelemetryGraph::Sparkline(&series),
                                    ),
                                    ("REDE", "P2P DIRETO", info(), TelemetryGraph::Signal(4)),
                                ],
                            );
                        },
                    );
                });
        });
        out.textures_delta.clear();
        let frames = telemetry_card_frames(&out);
        assert_eq!(frames.len(), 4, "quatro cartões: {frames:?}");
        for pair in frames.windows(2) {
            if (pair[0].rect.top() - pair[1].rect.top()).abs() < 1.0 {
                assert!(
                    (pair[1].rect.left() - pair[0].rect.right() - 16.0).abs() < 0.6,
                    "gap de 16 entre cartões: {:?} {:?}",
                    pair[0].rect,
                    pair[1].rect
                );
            }
        }
        for frame in &frames {
            assert!((frame.rect.width() - 186.0).abs() < 0.6);
            assert!((frame.rect.height() - 90.0).abs() < 0.6);
        }
    }

    #[test]
    fn tela03_linha_70px_selo_19_sinal_e_expulsar_sem_deslocar() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let enc = encoder(Some((1920, 1080, 60)), Some((640, 360, 30)));
        let mut duda = peer("Duda", true);
        duda.id = 3;
        duda.layer = Some("baixa".into());
        duda.rtt_ms = Some(95);
        duda.bwe_kbps = Some(3_000);

        let (out, row, kick) = render_peer_row_ui(&ctx, &duda, &enc, vec![]);
        assert!(kick.is_none());
        assert!((row.height() - 70.0).abs() < 0.1, "linha 70: {row:?}");
        assert!((row.width() - 342.0).abs() < 0.6, "linha 342: {row:?}");
        let texts = rendered_texts(&out);
        assert!(texts.iter().any(|t| t == "Duda"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "360P30"), "{texts:?}");
        assert!(
            texts.iter().any(|t| t == "PC mais fraco · 95 ms"),
            "subtítulo completo sem corte: {texts:?}"
        );
        assert!(texts.iter().all(|t| t.trim() != "\u{E711}"));
        let selo_txt = find_text_rect(&out, "360P30").unwrap();
        let sub = find_text_rect(&out, "PC mais fraco · 95 ms").unwrap();
        assert!(
            sub.right() < selo_txt.left() - 12.0,
            "subtítulo não invade o selo: sub {sub:?} selo {selo_txt:?}"
        );
        let shapes = rect_shapes(&out);
        let selo_rect = shapes
            .iter()
            .find(|s| (s.rect.height() - 19.0).abs() < 0.1 && s.rect.contains(selo_txt.center()))
            .unwrap_or_else(|| panic!("selo de qualidade com 19 px: {shapes:?}"));
        assert!((selo_rect.rect.height() - 19.0).abs() < 0.1);
        let signal_bars: Vec<_> = shapes
            .iter()
            .filter(|s| {
                (s.rect.width() - 4.0).abs() < 0.1
                    && [6.0, 8.0, 12.0, 14.0]
                        .iter()
                        .any(|h| (s.rect.height() - h).abs() < 0.1)
                    && s.rect.right() <= row.right() - 10.0
                    && s.rect.right() >= row.right() - 40.0
            })
            .collect();
        assert_eq!(
            signal_bars.len(),
            4,
            "quatro barras de sinal: {signal_bars:?}"
        );
        let mut bars_sorted = signal_bars.clone();
        bars_sorted.sort_by(|a, b| a.rect.left().total_cmp(&b.rect.left()));
        for pair in bars_sorted.windows(2) {
            assert!((pair[1].rect.left() - pair[0].rect.right() - 2.0).abs() < 0.1);
        }
        assert!(
            bars_sorted[2].fill == info(),
            "3 barras usam a cor da qualidade"
        );
        assert!(bars_sorted[0].fill == info());
        assert!(
            bars_sorted[3].fill == border(),
            "a quarta barra fica apagada com 3 de 4"
        );
        let signal_x: Vec<f32> = bars_sorted.iter().map(|s| s.rect.left()).collect();

        // Hover na linha revela o X sem mover selo, sinal ou textos.
        let hover_pos = pos2(sub.center().x, row.center().y);
        let (out_hover, row_hover, kick_hover) = render_peer_row_ui(
            &ctx,
            &duda,
            &enc,
            vec![egui::Event::PointerMoved(hover_pos)],
        );
        assert!(kick_hover.is_none());
        assert!((row_hover.top() - row.top()).abs() < 0.01);
        let selo_hover = find_text_rect(&out_hover, "360P30").unwrap();
        let sub_hover = find_text_rect(&out_hover, "PC mais fraco · 95 ms").unwrap();
        assert!((selo_hover.left() - selo_txt.left()).abs() < 0.01);
        assert!((sub_hover.left() - sub.left()).abs() < 0.01);
        let bars_hover = rect_shapes(&out_hover);
        let hover_signal_x: Vec<f32> = bars_hover
            .iter()
            .filter(|s| {
                (s.rect.width() - 4.0).abs() < 0.1
                    && [6.0, 8.0, 12.0, 14.0]
                        .iter()
                        .any(|h| (s.rect.height() - h).abs() < 0.1)
                    && s.rect.right() <= row.right() - 10.0
                    && s.rect.right() >= row.right() - 40.0
            })
            .map(|s| s.rect.left())
            .collect();
        assert_eq!(signal_x, hover_signal_x, "sinal não se move no hover");
        let kick_glyph = find_text_rect(&out_hover, "\u{E711}")
            .expect("X de expulsar aparece no hover da linha");
        let _ = render_peer_row_ui(
            &ctx,
            &duda,
            &enc,
            vec![
                egui::Event::PointerMoved(kick_glyph.center()),
                egui::Event::PointerButton {
                    pos: kick_glyph.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        let (_, _, kick_click) = render_peer_row_ui(
            &ctx,
            &duda,
            &enc,
            vec![egui::Event::PointerButton {
                pos: kick_glyph.center(),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
        assert_eq!(kick_click, Some(3), "clique no X expulsa o peer");
    }

    #[test]
    fn tela03_dock_medidas_adicionar_opcoes_colapso_780_e_audio_desabilitado() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        ctx.style_mut_of(egui::Theme::Dark, |s| s.interaction.tooltip_delay = 0.0);

        let (out, _) = render_dock_at(&ctx, 1440.0, 140.0, true, true, true, vec![], None);
        let texts = rendered_texts(&out);
        for needle in [
            "TROCAR TELA",
            "ADICIONAR TELA",
            "ÁUDIO ON",
            "WEBCAM ON",
            "OPÇÕES",
            "PARAR TRANSMISSÃO",
        ] {
            assert!(has_text(&out, needle), "faltou {needle:?}: {texts:?}");
        }
        assert!(
            texts.iter().all(|t| t.trim() != "CAM ON"),
            "CAM ON não pode existir separado de WEBCAM ON: {texts:?}"
        );
        let trocar = find_text_rect(&out, "TROCAR TELA").unwrap();
        let add = find_text_rect(&out, "ADICIONAR TELA").unwrap();
        let audio = find_text_rect(&out, "ÁUDIO ON").unwrap();
        let webcam = find_text_rect(&out, "WEBCAM ON").unwrap();
        let opcoes = find_text_rect(&out, "OPÇÕES").unwrap();
        assert!(add.left() > trocar.right(), "ADICIONAR ao lado de TROCAR");
        assert!(audio.left() > add.right());
        assert!(webcam.left() > audio.right());
        assert!(opcoes.left() > webcam.right());
        let shapes = rect_shapes(&out);
        let button_for = |text: Rect| {
            shapes
                .iter()
                .find(|s| (s.rect.height() - 41.0).abs() < 0.1 && s.rect.contains(text.center()))
                .unwrap_or_else(|| panic!("botão de 41 px para {text:?}"))
        };
        assert!((button_for(trocar).rect.width() - 157.0).abs() < 0.6);
        assert!((button_for(audio).rect.width() - 132.0).abs() < 0.6);
        assert!((button_for(webcam).rect.width() - 141.0).abs() < 0.6);
        let stop = shapes
            .iter()
            .find(|s| s.fill == live() && (s.rect.height() - 46.0).abs() < 0.6)
            .unwrap_or_else(|| panic!("botão PARAR de 46 px: {shapes:?}"));
        assert!((stop.rect.width() - 267.0).abs() < 0.6);
        assert!((stop.rect.height() - 46.0).abs() < 0.6);

        let (_, acoes) = click_dock_pos(&ctx, 1440.0, 140.0, true, true, true, opcoes.center());
        assert!(acoes.opcoes, "clique em OPÇÕES devolve a ação");
        assert!(acoes.opcoes_rect.is_some());
        let (_, acoes) = click_dock_pos(&ctx, 1440.0, 140.0, true, true, true, add.center());
        assert!(acoes.adicionar, "clique em ADICIONAR TELA devolve a ação");

        // 780x560: a barra cabe, ADICIONAR TELA vira só ícone e a dica traz o nome.
        let (out_780, _) = render_dock_at(&ctx, 780.0, 79.0, true, true, true, vec![], None);
        let texts_780 = rendered_texts(&out_780);
        assert!(
            texts_780.iter().all(|t| t.trim() != "ADICIONAR TELA"),
            "rótulo de ADICIONAR TELA colapsa a 780: {texts_780:?}"
        );
        let add_icon =
            find_text_rect(&out_780, "\u{E710}").expect("ícone de ADICIONAR TELA visível a 780");
        assert!(has_text(&out_780, "TROCAR TELA"));
        assert!(has_text(&out_780, "ÁUDIO ON"));
        assert!(has_text(&out_780, "WEBCAM ON"));
        assert!(has_text(&out_780, "OPÇÕES"));
        assert!(has_text(&out_780, "PARAR TRANSMISSÃO"));
        let shapes_780 = rect_shapes(&out_780);
        let mut botoes_780: Vec<Rect> = shapes_780
            .iter()
            .filter(|s| (s.rect.height() - 41.0).abs() < 0.1 && s.rect.width() > 30.0)
            .map(|s| s.rect)
            .collect();
        botoes_780.sort_by(|a, b| a.left().total_cmp(&b.left()));
        assert!(botoes_780.len() >= 5, "botões a 780: {botoes_780:?}");
        for r in &botoes_780 {
            assert!(r.left() >= -0.5 && r.right() <= 780.5, "botão fora: {r:?}");
        }
        for pair in botoes_780.windows(2) {
            assert!(
                pair[1].left() > pair[0].right() + 1.0,
                "botões sobrepostos: {:?} {:?}",
                pair[0],
                pair[1]
            );
        }
        let stop_780 = shapes_780
            .iter()
            .find(|s| s.fill == live() && (s.rect.height() - 46.0).abs() < 0.6)
            .expect("PARAR a 780");
        assert!(
            stop_780.rect.left() >= -0.5 && stop_780.rect.right() <= 780.5,
            "PARAR fora do viewport 780: {:?}",
            stop_780.rect
        );
        let (_, acoes) = click_dock_pos(&ctx, 780.0, 79.0, true, true, true, add_icon.center());
        assert!(acoes.adicionar, "ícone colapsado continua clicável");
        let mut ultimo = out_780;
        for (i, t) in [1.0, 2.0, 3.0].into_iter().enumerate() {
            let (o, _) = render_dock_at(
                &ctx,
                780.0,
                79.0,
                true,
                true,
                true,
                vec![egui::Event::PointerMoved(add_icon.center())],
                Some(10.0 + t + i as f64 * 0.01),
            );
            ultimo = o;
        }
        assert!(
            has_text(&ultimo, "Adicionar tela"),
            "dica do ícone colapsado traz o nome: {:?}",
            rendered_texts(&ultimo)
        );

        // 780 com rótulos mais largos (ÁUDIO OFF/WEBCAM OFF): a barra ainda cabe
        // sem corte/sobreposição; ADICIONAR TELA e OPÇÕES podem ficar só no ícone.
        let (out_780_off, _) = render_dock_at(&ctx, 780.0, 79.0, false, false, true, vec![], None);
        let texts_780_off = rendered_texts(&out_780_off);
        assert!(
            texts_780_off.iter().all(|t| t.trim() != "ADICIONAR TELA"),
            "rótulo de ADICIONAR TELA colapsa a 780: {texts_780_off:?}"
        );
        assert!(has_text(&out_780_off, "\u{E710}"), "ícone de adicionar");
        assert!(
            has_text(&out_780_off, "OPÇÕES") || has_text(&out_780_off, I_TUNE),
            "OPÇÕES visível (rótulo ou ícone compacto): {texts_780_off:?}"
        );
        let opt_pos = find_text_rect(&out_780_off, I_TUNE)
            .or_else(|| find_text_rect(&out_780_off, "OPÇÕES"))
            .expect("controle de OPÇÕES visível a 780 com áudio/webcam off")
            .center();
        let (_, acoes) = click_dock_pos(&ctx, 780.0, 79.0, false, false, true, opt_pos);
        assert!(
            acoes.opcoes,
            "clique em OPÇÕES (ícone ou rótulo) devolve a ação"
        );
        assert!(acoes.opcoes_rect.is_some());
        let shapes_780_off = rect_shapes(&out_780_off);
        let mut botoes_780_off: Vec<Rect> = shapes_780_off
            .iter()
            .filter(|s| (s.rect.height() - 41.0).abs() < 0.1 && s.rect.width() > 30.0)
            .map(|s| s.rect)
            .collect();
        botoes_780_off.sort_by(|a, b| a.left().total_cmp(&b.left()));
        assert!(
            botoes_780_off.len() >= 5,
            "botões a 780 com off: {botoes_780_off:?}"
        );
        for r in &botoes_780_off {
            assert!(
                r.left() >= -0.5 && r.right() <= 780.5,
                "botão fora a 780 com off: {r:?}"
            );
        }
        for pair in botoes_780_off.windows(2) {
            assert!(
                pair[1].left() > pair[0].right() + 1.0,
                "botões sobrepostos a 780 com off: {:?} {:?}",
                pair[0],
                pair[1]
            );
        }
        let stop_780_off = shapes_780_off
            .iter()
            .find(|s| s.fill == live() && (s.rect.height() - 46.0).abs() < 0.6)
            .expect("PARAR a 780 com off");
        assert!(
            stop_780_off.rect.left() >= -0.5 && stop_780_off.rect.right() <= 780.5,
            "PARAR fora do viewport 780 com off: {:?}",
            stop_780_off.rect
        );

        // Webcam sozinha: ÁUDIO OFF desabilitado, com a dica existente.
        let (out_off, _) = render_dock_at(&ctx, 800.0, 140.0, false, true, false, vec![], None);
        assert!(has_text(&out_off, "ÁUDIO OFF"));
        let audio_pos = find_text_rect(&out_off, "ÁUDIO OFF").unwrap().center();
        let mut hover_out = out_off;
        for (i, t) in [1.0, 2.0, 3.0].into_iter().enumerate() {
            let (o, _) = render_dock_at(
                &ctx,
                800.0,
                140.0,
                false,
                true,
                false,
                vec![egui::Event::PointerMoved(audio_pos)],
                Some(20.0 + t + i as f64 * 0.01),
            );
            hover_out = o;
        }
        assert!(
            has_text(&hover_out, "somente de webcam")
                && has_text(&hover_out, "não transmite áudio"),
            "dica de áudio desabilitado: {:?}",
            rendered_texts(&hover_out)
        );
        let (_, acoes) = click_dock_pos(&ctx, 800.0, 140.0, false, true, false, audio_pos);
        assert!(
            !acoes.audio,
            "clique no áudio desabilitado não dispara ação"
        );
    }

    #[test]
    fn tela03_selo_sala_pendente_clique_e_janela_com_acoes() {
        assert_eq!(sala_badge_text(true, 1, false), "SALA PRIVADA · 1 PENDENTE");
        assert_eq!(sala_badge_text(true, 1, true), "SALA PRIVADA");
        assert_eq!(sala_badge_text(false, 2, false), "SALA PÚBLICA");
        assert_eq!(sala_badge_text(true, 0, false), "SALA PRIVADA");
        assert_eq!(sala_badge_text(false, 0, false), "SALA PÚBLICA");

        let desconectado = [peer("Ana", false)];
        assert!(
            nomes_pendentes_sala(&desconectado, &[]).is_empty(),
            "peer admitido ainda negociando não é pedido de admissão"
        );
        let knocks = ["Eva".to_string(), "eva".to_string()];
        assert_eq!(
            nomes_pendentes_sala(&desconectado, &knocks),
            vec!["Eva".to_string()],
            "fila de admissão vem só dos knocks reais do hub"
        );

        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let rect = Rect::from_min_size(pos2(20.0, 20.0), vec2(190.0, 23.0));
        let render_seal = |events: Vec<egui::Event>| -> (egui::FullOutput, bool) {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    vec2(400.0, 100.0),
                )),
                events,
                ..Default::default()
            };
            let mut clicked = false;
            let mut out = ctx.run_ui(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        clicked |= live_sala_seal_at(ui, rect, "SALA PRIVADA · 1 PENDENTE", true)
                            .clicked();
                    });
            });
            out.textures_delta.clear();
            (out, clicked)
        };
        let (out, clicked) = render_seal(vec![]);
        assert!(!clicked);
        assert!(has_text(&out, "SALA PRIVADA · 1 PENDENTE"));
        let _ = render_seal(vec![
            egui::Event::PointerMoved(rect.center()),
            egui::Event::PointerButton {
                pos: rect.center(),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ]);
        let (_, clicked) = render_seal(vec![egui::Event::PointerButton {
            pos: rect.center(),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        }]);
        assert!(clicked, "clique no selo abre a janela da sala");

        let anchor = Rect::from_min_size(pos2(1100.0, 140.0), vec2(120.0, 23.0));
        let waiting = vec!["Eva".to_string()];
        let lan = Some("http://192.168.0.5:8787");
        let _ = render_sala_popover_ui(&ctx, anchor, true, &waiting, lan, false, vec![]);
        let (out, _) = render_sala_popover_ui(&ctx, anchor, true, &waiting, lan, false, vec![]);
        for needle in [
            "QUEM PODE ENTRAR",
            "Qualquer um com o link",
            "Só quem eu aceitar",
            "Eva",
            "Aceitar",
            "Recusar",
            "Novo link",
            "Copiar link da rede local",
        ] {
            assert!(
                has_text(&out, needle),
                "janela da sala sem {needle:?}: {:?}",
                rendered_texts(&out)
            );
        }
        let (out_copiado, _) =
            render_sala_popover_ui(&ctx, anchor, true, &waiting, lan, true, vec![]);
        assert!(has_text(&out_copiado, "copiado!"));
        let aceitar = click_sala_popover_text(&ctx, anchor, true, &waiting, lan, "Aceitar");
        assert_eq!(aceitar.answer, Some(("Eva".into(), true)));
        let recusar = click_sala_popover_text(&ctx, anchor, true, &waiting, lan, "Recusar");
        assert_eq!(recusar.answer, Some(("Eva".into(), false)));
        let novo = click_sala_popover_text(&ctx, anchor, true, &waiting, lan, "Novo link");
        assert!(novo.new_link);
        let copiar = click_sala_popover_text(
            &ctx,
            anchor,
            true,
            &waiting,
            lan,
            "Copiar link da rede local",
        );
        assert!(copiar.copy_lan);
        let publico =
            click_sala_popover_text(&ctx, anchor, true, &waiting, lan, "Qualquer um com o link");
        assert_eq!(publico.toggle_private, Some(false));
        let privado = click_sala_popover_text(
            &ctx,
            anchor,
            false,
            &[] as &[String],
            lan,
            "Só quem eu aceitar",
        );
        assert_eq!(privado.toggle_private, Some(true));

        assert_eq!(sinalizacao_texto(Some((1, 1))), None);
        assert_eq!(
            sinalizacao_texto(Some((0, 2))).as_deref(),
            Some("Sinalização: conectando (0/2)")
        );
        assert_eq!(
            sinalizacao_texto(None).as_deref(),
            Some("Sinalização pela internet desativada")
        );
    }

    #[test]
    fn tela03_popover_sala_com_20_pedidos_cabe_em_780x560_com_links_visiveis() {
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let size = vec2(780.0, 560.0);
        let screen = Rect::from_min_size(pos2(0.0, 0.0), size);
        let anchor = Rect::from_min_size(pos2(610.0, 123.0), vec2(142.0, 23.0));
        let waiting: Vec<String> = (1..=20).map(|i| format!("P{i:02}")).collect();
        let lan = Some("http://192.168.0.5:8787");
        let _ = render_sala_popover_ui_at(&ctx, size, anchor, true, &waiting, lan, false, vec![]);
        let (out, _) =
            render_sala_popover_ui_at(&ctx, size, anchor, true, &waiting, lan, false, vec![]);
        let frame = rect_shapes(&out)
            .into_iter()
            .filter(|s| (300.0..=340.0).contains(&s.rect.width()) && s.rect.height() > 100.0)
            .max_by(|a, b| a.rect.height().total_cmp(&b.rect.height()))
            .unwrap_or_else(|| {
                panic!(
                    "moldura da janela da sala: {:?} textos={:?}",
                    rect_shapes(&out),
                    rendered_texts(&out)
                )
            });
        assert!(
            frame.rect.left() >= screen.left() && frame.rect.right() <= screen.right(),
            "janela fora da largura de 780x560: {:?}",
            frame.rect
        );
        assert!(
            frame.rect.top() >= screen.top() && frame.rect.bottom() <= screen.bottom(),
            "janela estoura a altura de 780x560: {:?}",
            frame.rect
        );
        for needle in ["Novo link", "Copiar link da rede local"] {
            let r = find_text_rect(&out, needle).unwrap_or_else(|| {
                panic!("link {needle:?} não apareceu: {:?}", rendered_texts(&out))
            });
            assert!(
                screen.contains_rect(r) && frame.rect.contains_rect(r),
                "{needle} precisa ficar visível na janela a 780x560: {r:?} frame {:?}",
                frame.rect
            );
        }
        let p01 = find_text_rect(&out, "P01").expect("primeiro pedido renderizado");
        assert!(
            frame.rect.contains_rect(p01),
            "primeiro pedido visível na janela: {p01:?} frame {:?}",
            frame.rect
        );
        let p20_antes = find_text_rect(&out, "P20");
        assert!(
            p20_antes.is_none_or(|r| r.bottom() > frame.rect.bottom()),
            "com 20 pedidos a lista precisa exceder a área visível para rolar: {p20_antes:?} frame {:?}",
            frame.rect
        );

        let list_center = pos2(frame.rect.center().x, p01.center().y + 28.0);
        let (mut out_scroll, _) = render_sala_popover_ui_at(
            &ctx,
            size,
            anchor,
            true,
            &waiting,
            lan,
            false,
            vec![egui::Event::PointerMoved(list_center)],
        );
        let wheel = |dy: f32| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, dy),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
        };
        for _ in 0..12 {
            let (o, _) = render_sala_popover_ui_at(
                &ctx,
                size,
                anchor,
                true,
                &waiting,
                lan,
                false,
                vec![wheel(-400.0)],
            );
            out_scroll = o;
        }
        let p20 = find_text_rect(&out_scroll, "P20")
            .unwrap_or_else(|| panic!("P20 após rolar: {:?}", rendered_texts(&out_scroll)));
        assert!(
            p20.bottom() > frame.rect.top() && p20.top() < frame.rect.bottom(),
            "rolar a lista precisa trazer o último pedido para a janela: {p20:?} frame {:?}",
            frame.rect
        );
        assert!(
            frame.rect.contains_rect(p20),
            "P20 precisa caber inteiro na janela após rolar: {p20:?} frame {:?}",
            frame.rect
        );
        for needle in ["Novo link", "Copiar link da rede local"] {
            let r = find_text_rect(&out_scroll, needle).unwrap();
            assert!(
                screen.contains_rect(r),
                "{needle} continua visível depois de rolar: {r:?}"
            );
        }
        assert!(
            click_sala_popover_text_at(&ctx, size, anchor, true, &waiting, lan, "Novo link")
                .new_link
        );
        assert!(
            click_sala_popover_text_at(
                &ctx,
                size,
                anchor,
                true,
                &waiting,
                lan,
                "Copiar link da rede local",
            )
            .copy_lan
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tela03_app_controles_so_no_app_janelas_e_abas() {
        let (mut app, broker) = boot_live_ui_app();
        let sessao0 = app.session_ids[0];
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        ctx.style_mut_of(egui::Theme::Dark, |s| s.interaction.tooltip_delay = 0.0);

        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let texts = rendered_texts(&out);
        assert!(
            texts.iter().all(|t| t.trim() != "CAM ON"),
            "CAM ON sai da Tela 03: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t.to_lowercase().contains("sinalização")),
            "sinalização ok não aparece: {texts:?}"
        );
        let assistir = find_text_rect(&out, "ASSISTIR").expect("ASSISTIR no topo");
        let ao_vivo = find_text_rect(&out, "AO VIVO").expect("AO VIVO no topo");
        assert!(
            assistir.right() <= ao_vivo.left() + 0.5,
            "ASSISTIR fica à esquerda de AO VIVO: {assistir:?} {ao_vivo:?}"
        );
        assert!((assistir.center().y - ao_vivo.center().y).abs() < 2.0);
        assert!(
            !texts.iter().any(|t| t.to_lowercase().starts_with("tela 1")),
            "com uma transmissão só não há abas: {texts:?}"
        );

        // Opções: janela alterna prévia e cursor.
        let opts = find_text_rect(&out, "OPÇÕES").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, opts);
        assert_eq!(
            app.live_options_popover,
            Some(sessao0),
            "OPÇÕES abre a janela presa à sessão"
        );
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let textos_op = rendered_texts(&out);
        assert!(
            textos_op.iter().any(|t| t.contains("Ocultar prévia")),
            "opção de ocultar prévia: {textos_op:?}"
        );
        assert!(textos_op.iter().any(|t| t.trim() == "CURSOR"));
        let ocultar = find_text_rect(&out, "Ocultar prévia").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, ocultar);
        assert!(!app.sessions[0].preview_on(), "prévia desligada");
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        assert!(has_text(&out, "Mostrar prévia"));
        let cursor_antes = app.cfg.cursor;
        let cursor_pos = find_text_rect(&out, "CURSOR").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, cursor_pos);
        assert_ne!(app.cfg.cursor, cursor_antes, "cursor alterna");
        let mostrar = find_text_rect(&out, "Mostrar prévia").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, mostrar);
        assert!(app.sessions[0].preview_on(), "prévia religada");
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let opts = find_text_rect(&out, "OPÇÕES").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, opts);
        assert!(app.live_options_popover.is_none());

        // Selo com pedido pendente, janela com aceitar, e privacidade alternada.
        {
            let hub = app.sessions[0].hub.clone();
            hub.private
                .store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(hub.knock("Eva").is_some());
        }
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        assert!(
            has_text(&out, "SALA PRIVADA · 1 PENDENTE"),
            "selo fechado mostra o pendente: {:?}",
            rendered_texts(&out)
        );
        let selo = find_text_rect(&out, "SALA PRIVADA · 1 PENDENTE")
            .unwrap()
            .center();
        let _ = click_live_pos(&ctx, &mut app, selo);
        assert_eq!(
            app.live_sala_popover,
            Some(sessao0),
            "clique no selo abre a janela presa à sessão"
        );
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        assert!(has_text(&out, "QUEM PODE ENTRAR"));
        assert!(has_text(&out, "Eva"));
        let aceitar = find_text_rect(&out, "Aceitar").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, aceitar);
        assert!(app.sessions[0].hub.pending().is_empty());
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let textos = rendered_texts(&out);
        assert!(
            !textos.iter().any(|t| t == "Eva" || t == "Recusar"),
            "Eva aceita não pode voltar à fila enquanto negocia: {:?}",
            textos
        );
        let publico = find_text_rect(&out, "Qualquer um com o link")
            .unwrap()
            .center();
        let _ = click_live_pos(&ctx, &mut app, publico);
        assert!(
            !app.sessions[0]
                .hub
                .private
                .load(std::sync::atomic::Ordering::Relaxed),
            "opção pública altera o hub"
        );
        assert!(!app.cfg.private_stream);
        app.live_sala_popover = None;

        {
            let hub = app.sessions[0].hub.clone();
            hub.test_add_viewer(PeerInfo {
                id: 78,
                name: "Nina".into(),
                connected: false,
                ..Default::default()
            });
            let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
            assert!(has_text(&out, "SALA PÚBLICA"));
            assert!(
                !rendered_texts(&out)
                    .iter()
                    .any(|t| t.to_lowercase().contains("pendente")),
                "peer admitido negociando não aparece como pendente no selo público: {:?}",
                rendered_texts(&out)
            );
            assert!(
                has_text(&out, "CONECTANDO (1)"),
                "negociação normal aparece como CONECTANDO: {:?}",
                rendered_texts(&out)
            );
            hub.kick(78);
        }

        // X de expulsar na linha usa o hub de verdade e some ao expulsar.
        let hub = app.sessions[0].hub.clone();
        hub.test_add_viewer(PeerInfo {
            id: 77,
            name: "Rafa".into(),
            connected: true,
            route: "IPv4 direto".into(),
            rtt_ms: Some(18),
            bwe_kbps: Some(50_000),
            layer: Some("alta".into()),
            loss_pct: Some(0.0),
            sent_kbps: 2_733,
            last_rx: Some(std::time::Instant::now()),
            ..Default::default()
        });
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let rafa = find_text_rect(&out, "Rafa").unwrap().center();
        let out_hover = render_live_at_any(
            &ctx,
            &mut app,
            vec2(1440.0, 1024.0),
            vec![egui::Event::PointerMoved(rafa)],
        );
        let x = find_text_rect(&out_hover, "\u{E711}")
            .expect("X aparece no hover da linha")
            .center();
        let _ = click_live_pos(&ctx, &mut app, x);
        assert!(
            hub.peers().iter().all(|p| p.id != 77),
            "expulsar remove o peer: {:?}",
            hub.peers()
        );

        // Segunda transmissão: abas no topo e troca de transmissão.
        app.adding_share = true;
        let fonte2 = fonte_teste_live();
        app.start_source_now_with_audio(
            Some(fonte2),
            None,
            super::super::RoomIntent::Resolve,
            Some(AudioChoice::Off),
        );
        assert_eq!(app.sessions.len(), 2, "segunda sessão: {:?}", app.error);
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        assert!(
            has_text(&out, "Tela 1"),
            "aba Tela 1: {:?}",
            rendered_texts(&out)
        );
        assert!(
            has_text(&out, "Tela 2"),
            "aba Tela 2: {:?}",
            rendered_texts(&out)
        );
        let tela2 = find_text_rect(&out, "Tela 2").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, tela2);
        assert_eq!(app.cur, 1, "clique na aba troca a transmissão ativa");
        drop(app);
        drop(broker);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tela03_app_popovers_fecham_ao_trocar_ou_parar() {
        let (mut app, broker) = boot_live_ui_app();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let id0 = app.session_ids[0];

        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let opts = find_text_rect(&out, "OPÇÕES").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, opts);
        assert_eq!(app.live_options_popover, Some(id0));

        app.adding_share = true;
        app.start_source_now_with_audio(
            Some(fonte_teste_live()),
            None,
            super::super::RoomIntent::Resolve,
            Some(AudioChoice::Off),
        );
        assert_eq!(app.sessions.len(), 2, "segunda sessão: {:?}", app.error);
        let id1 = app.session_ids[1];
        assert_ne!(id0, id1);
        assert_eq!(app.cur, 1);
        assert!(
            app.live_options_popover.is_none(),
            "trocar de sessão fecha a janela de opções"
        );
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let textos = rendered_texts(&out);
        assert!(
            !textos.iter().any(|t| t == "Ocultar prévia"
                || t == "Mostrar prévia"
                || t == "Mostrar cursor"
                || t == "Ocultar cursor"),
            "opções de Tela 1 não seguem para Tela 2: {:?}",
            textos
        );

        app.show_share(0);
        let hub0 = app.sessions[0].hub.clone();
        hub0.private
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(hub0.knock("Eva").is_some());
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let selo = find_text_rect(&out, "SALA PRIVADA · 1 PENDENTE")
            .unwrap()
            .center();
        let _ = click_live_pos(&ctx, &mut app, selo);
        assert_eq!(app.live_sala_popover, Some(id0));

        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let tela2 = find_text_rect(&out, "Tela 2").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, tela2);
        assert_eq!(app.cur, 1);
        assert!(
            app.live_sala_popover.is_none(),
            "trocar de sessão fecha a janela da sala"
        );
        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        assert!(
            !has_text(&out, "QUEM PODE ENTRAR") && !has_text(&out, "Qualquer um com o link"),
            "janela da sala de Tela 1 não fica aberta em Tela 2: {:?}",
            rendered_texts(&out)
        );
        assert!(
            !app.sessions[1]
                .hub
                .private
                .load(std::sync::atomic::Ordering::Relaxed),
            "Tela 2 permanece pública sem clique no selo dela"
        );

        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let selo2 = find_text_rect(&out, "SALA PÚBLICA").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, selo2);
        assert_eq!(app.live_sala_popover, Some(id1));
        app.stop();
        assert_eq!(app.sessions.len(), 1);
        assert!(
            app.live_sala_popover.is_none(),
            "encerrar a sessão fecha a janela da sala"
        );

        let out = render_live_at_any(&ctx, &mut app, vec2(1440.0, 1024.0), vec![]);
        let opts = find_text_rect(&out, "OPÇÕES").unwrap().center();
        let _ = click_live_pos(&ctx, &mut app, opts);
        assert_eq!(app.live_options_popover, Some(id0));
        app.stop_all();
        assert!(app.live_sala_popover.is_none());
        assert!(app.live_options_popover.is_none());
        drop(app);
        drop(broker);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tela03_app_viewport_780x560_sem_cortes_e_dock_colapsado() {
        let (mut app, broker) = boot_live_ui_app();
        let ctx = egui::Context::default();
        fonts(&ctx);
        style(&ctx);
        let out = render_live_at_any(&ctx, &mut app, vec2(780.0, 560.0), vec![]);
        let texts = rendered_texts(&out);
        assert!(has_text(&out, "ASSISTINDO (0)"), "{texts:?}");
        assert!(
            texts.iter().all(|t| t.trim() != "ADICIONAR TELA"),
            "a 780 ADICIONAR TELA vira ícone: {texts:?}"
        );
        assert!(has_text(&out, "\u{E710}"), "ícone de adicionar visível");
        assert!(
            has_text(&out, "OPÇÕES") || has_text(&out, I_TUNE),
            "OPÇÕES visível (rótulo ou ícone compacto) a 780x560: {texts:?}"
        );
        for needle in [
            "TROCAR TELA",
            "ÁUDIO OFF",
            "WEBCAM OFF",
            "PARAR TRANSMISSÃO",
            "COPIAR LINK DA SALA",
            "PREVIEW AO VIVO",
            "TAXA",
            "BITRATE",
            "LATÊNCIA",
            "REDE",
        ] {
            assert!(
                has_text(&out, needle),
                "faltou {needle:?} a 780x560: {texts:?}"
            );
        }
        let mut all_texts = Vec::new();
        let mut all_rects = Vec::new();
        for clipped in &out.shapes {
            walk_texts(&clipped.shape, &mut all_texts, &mut all_rects);
        }
        for (text, rect) in &all_rects {
            assert!(
                rect.left() >= -0.5
                    && rect.right() <= 780.5
                    && rect.top() >= -0.5
                    && rect.bottom() <= 560.5,
                "texto {text:?} cortado/saiu em 780x560: {rect:?}"
            );
        }
        let taxa = find_text_rect(&out, "TAXA").unwrap();
        let bitrate = find_text_rect(&out, "BITRATE").unwrap();
        let latencia = find_text_rect(&out, "LATÊNCIA").unwrap();
        let rede = find_text_rect(&out, "REDE").unwrap();
        assert!((taxa.top() - bitrate.top()).abs() < 1.0);
        assert!((latencia.top() - rede.top()).abs() < 1.0);
        assert!(latencia.top() > taxa.bottom());
        let frames = telemetry_card_frames(&out);
        assert_eq!(frames.len(), 4, "quatro cartões a 780: {frames:?}");
        for pair in frames.windows(2) {
            if (pair[0].rect.top() - pair[1].rect.top()).abs() < 1.0 {
                assert!(pair[1].rect.left() >= pair[0].rect.right());
            }
        }
        for frame in &frames {
            assert!(
                frame.rect.left() >= -0.5
                    && frame.rect.right() <= 780.5
                    && frame.rect.top() >= -0.5
                    && frame.rect.bottom() <= 560.5,
                "cartão fora de 780x560: {:?}",
                frame.rect
            );
        }
        let shapes = rect_shapes(&out);
        let dock_buttons: Vec<Rect> = shapes
            .iter()
            .filter(|s| {
                (s.rect.height() - 41.0).abs() < 0.1
                    && s.rect.width() > 30.0
                    && s.rect.top() > 560.0 - 79.0
            })
            .map(|s| s.rect)
            .collect();
        assert!(dock_buttons.len() >= 5, "dock a 780: {dock_buttons:?}");
        let mut sorted = dock_buttons;
        sorted.sort_by(|a, b| a.left().total_cmp(&b.left()));
        for r in &sorted {
            assert!(r.left() >= -0.5 && r.right() <= 780.5, "dock fora: {r:?}");
        }
        for pair in sorted.windows(2) {
            assert!(
                pair[1].left() > pair[0].right() + 1.0,
                "dock sobreposto: {:?} {:?}",
                pair[0],
                pair[1]
            );
        }
        let stop = shapes
            .iter()
            .find(|s| s.fill == live() && (s.rect.height() - 46.0).abs() < 0.6)
            .expect("PARAR a 780x560");
        assert!(stop.rect.left() >= -0.5 && stop.rect.right() <= 780.5);
        drop(app);
        drop(broker);
    }
}
