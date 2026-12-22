//! "Assistir" tab: link entry form, full-bleed player, and simultaneous multi-screen grid.
//! Grid shows every watched screen at once; Focus is one large screen plus a strip of the rest.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Rect, RichText, Sense, Stroke, Vec2, pos2,
    vec2,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::theme::*;
use super::widgets::*;
use super::{App, Intencao, Stream};
use crate::conexao::{Diagnostic, State as ConnectionState};
use crate::stats::ModoLeveStep;
use crate::viewer::{
    ConnectionProgress, ConnectionStatus, Link, OriginTarget, Phase, TrackKind, Watch,
};

/// Canonical `instscreen://sala/<room>#t=<token>` form of a pasted
/// Internet link (the link discovered-origin watches reconnect
/// through); `None` for LAN links and unparseable input.
fn canonical_room_link(link: &str) -> Option<String> {
    match crate::viewer::parse_link(link) {
        Ok(Link::Internet { room, token }) => Some(format!("instscreen://sala/{room}#t={token}")),
        _ => None,
    }
}

/// Overlay/chrome idle timeout on the watching screen (2.3): after 3 s without
/// pointer/keyboard activity the chip and transport controls disappear.
const OVERLAY_IDLE: Duration = Duration::from_secs(3);
#[allow(dead_code)]
const SQ_DRAWER_MIN_W: f32 = 320.0;
#[allow(dead_code)]
const SQ_DRAWER_MAX_W: f32 = 400.0;
#[allow(dead_code)]
const SQ_DRAWER_MARGIN: f32 = 12.0;
#[allow(dead_code)]
const SQ_DRAWER_PAD_X: f32 = 16.0;
#[allow(dead_code)]
const SQ_STREAMER_PAD_X: f32 = 10.0;
#[allow(dead_code)]
const SQ_MUTE_W: f32 = 24.0;
#[allow(dead_code)]
const SQ_ROW_GAP: f32 = 8.0;

fn overlay_visible(elapsed: Duration) -> bool {
    elapsed < OVERLAY_IDLE
}

fn canonical_room_id(link: &str) -> String {
    match crate::viewer::parse_link(link) {
        Ok(Link::Internet { room, .. }) => room,
        Ok(Link::Lan { .. }) => "LAN".to_string(),
        Err(_) => "—".to_string(),
    }
}

fn format_last_live(now: u64, last: Option<u64>) -> String {
    let Some(last) = last else {
        return "—".to_string();
    };
    let age = now.saturating_sub(last);
    if age < 60 {
        "AGORA".to_string()
    } else if age < 3600 {
        format!("HÁ {} MIN", age / 60)
    } else if age < 86_400 {
        format!("HÁ {} H", age / 3600)
    } else {
        format!("HÁ {} DIAS", age / 86_400)
    }
}

fn waiting_status_line(now: u64, last: Option<u64>) -> String {
    format!(
        "VERIFICANDO SALA · ÚLTIMA VEZ AO VIVO: {}",
        format_last_live(now, last)
    )
}

/// Start instant of the most recent proven Live episode in the room. Online
/// presence is discovery only and never proves that anyone was transmitting.
fn last_live_from_origins(origins: &[crate::relay::DiscoveredOrigin], now: u64) -> Option<u64> {
    origins
        .iter()
        .filter(|o| o.live && o.expires_at >= now)
        .filter_map(|o| o.expires_at.checked_sub(crate::relay::PRESENCE_TTL_SECS))
        .max()
}

/// Checklist step state derived from real connection events only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepState {
    Waiting,
    Active,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConnectChecklist {
    percent: u8,
    signaling: StepState,
    secure: StepState,
    video: StepState,
}

fn connection_checklist(progress: ConnectionProgress) -> ConnectChecklist {
    if progress.first_frame {
        ConnectChecklist {
            percent: 100,
            signaling: StepState::Done,
            secure: StepState::Done,
            video: StepState::Done,
        }
    } else if progress.dtls {
        ConnectChecklist {
            percent: 70,
            signaling: StepState::Done,
            secure: StepState::Done,
            video: StepState::Active,
        }
    } else if progress.signaling {
        ConnectChecklist {
            percent: 35,
            signaling: StepState::Done,
            secure: StepState::Active,
            video: StepState::Waiting,
        }
    } else {
        ConnectChecklist {
            percent: 0,
            signaling: StepState::Active,
            secure: StepState::Waiting,
            video: StepState::Waiting,
        }
    }
}

/// A transient loss keeps the last decoded picture on screen under the
/// RECONECTANDO overlay instead of dropping back to a black connecting page.
fn keeps_last_frame(phase: &Phase, frame_w: u32) -> bool {
    matches!(phase, Phase::Connecting(_)) && frame_w > 0
}

fn error_code_text(status: &ConnectionStatus) -> Option<String> {
    let diag = status.diagnostic.as_ref()?;
    let attempts = if diag.attempt == 1 {
        "1 TENTATIVA".to_string()
    } else {
        format!("{} TENTATIVAS", diag.attempt)
    };
    Some(format!("CÓDIGO: {} · {}", diag.code.as_str(), attempts))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchFailureKind {
    Ice,
    SdpRejected,
    SignalTimeout,
    Signaling,
    EntryRefused,
    TransmissionEnded,
}

#[derive(Clone, Copy, Debug)]
struct WatchFailureCopy {
    protocol: &'static str,
    summary: &'static str,
    guidance: [&'static str; 3],
}

fn watch_failure_kind(status: &ConnectionStatus, title: &str, text: &str) -> WatchFailureKind {
    let signal_code = crate::viewer::signal_failure_code_for_text(text);
    if signal_code == Some(crate::viewer::SDP_REJECTED_CODE) {
        return WatchFailureKind::SdpRejected;
    }
    if signal_code == Some(crate::viewer::SIGNAL_TIMEOUT_CODE) {
        return WatchFailureKind::SignalTimeout;
    }
    if title == "A transmissão terminou" || title == "Conexão encerrada" {
        return WatchFailureKind::TransmissionEnded;
    }
    if title == "Não deu para entrar" {
        return WatchFailureKind::EntryRefused;
    }
    if title == "Não foi possível falar com quem transmite"
        || text.contains("serviço de sinalização")
    {
        return WatchFailureKind::Signaling;
    }
    if status.diagnostic.is_some()
        || title == "Não foi possível conectar"
        || text.contains("IPv6")
        || text.contains("CGNAT")
    {
        return WatchFailureKind::Ice;
    }
    WatchFailureKind::Signaling
}

fn watch_failure_copy(kind: WatchFailureKind) -> WatchFailureCopy {
    match kind {
        WatchFailureKind::Ice => WatchFailureCopy {
            protocol: "WebRTC P2P (ICE)",
            summary: "A rede de vocês dois não deixou a conexão direta passar. Na maioria das vezes, uma nova tentativa resolve.",
            guidance: [
                "Desative VPN e firewall que bloqueiem UDP.",
                "Peça para quem transmite tentar outra rede (4G/5G ou outro Wi-Fi).",
                "Tente de novo: a conexão é direta entre os dois PCs.",
            ],
        },
        WatchFailureKind::SdpRejected => WatchFailureCopy {
            protocol: "Sinalização P2P",
            summary: "A oferta de conexão foi recusada na sinalização, normalmente porque o convite ou a versão do Instscreen está desatualizada.",
            guidance: [
                "Peça um convite novo para quem transmite.",
                "Confirme se os dois lados estão na mesma versão do Instscreen.",
                "Tente de novo depois de atualizar o aplicativo.",
            ],
        },
        WatchFailureKind::SignalTimeout => WatchFailureCopy {
            protocol: "Sinalização P2P",
            summary: "Quem transmite não respondeu à oferta de conexão dentro do tempo limite. O Instscreen pode estar fechado ou o convite pode estar desatualizado.",
            guidance: [
                "Confirme se quem transmite ainda está com o Instscreen aberto.",
                "Peça para quem transmite verificar a conexão e tentar novamente.",
                "Se o link for antigo, peça um convite novo.",
            ],
        },
        WatchFailureKind::Signaling => WatchFailureCopy {
            protocol: "Sinalização P2P",
            summary: "A sala não conseguiu trocar as informações de conexão pelo serviço de sinalização. A transmissão pode ter parado ou o link pode estar desatualizado.",
            guidance: [
                "Confirme se quem transmite ainda está com o Instscreen aberto.",
                "Verifique a conexão com a internet e tente novamente.",
                "Peça um convite novo se o link estiver desatualizado.",
            ],
        },
        WatchFailureKind::EntryRefused => WatchFailureCopy {
            protocol: "Sinalização P2P",
            summary: "A entrada na sala não foi concluída antes de iniciar a conexão direta. Confira o convite ou peça um novo para quem transmite.",
            guidance: [
                "Confira se o link ou convite está completo e ainda é válido.",
                "Peça um convite novo para quem transmite.",
                "Se a sala estiver cheia, aguarde uma vaga e tente de novo.",
            ],
        },
        WatchFailureKind::TransmissionEnded => WatchFailureCopy {
            protocol: "P2P",
            summary: "A transmissão terminou. Quem transmite pode ter parado, removido você da sala, ou a conexão pode ter caído.",
            guidance: [
                "Peça para quem transmite abrir a transmissão novamente.",
                "Confirme se você ainda faz parte da sala e tente de novo.",
                "Se o link for antigo, peça um convite novo.",
            ],
        },
    }
}

fn failure_can_retry(status: &ConnectionStatus) -> bool {
    matches!(status.state, ConnectionState::Retrying(_))
}

const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
const WATCH_HEADER_H: f32 = 52.0;

fn watch_backdrop(ui: &egui::Ui, area: Rect, pool_color: Color32, pool_center: Vec2) {
    let p = ui.painter();
    p.rect_filled(area, 0.0, bg());
    paint_tactical_grid(p, area);
    paint_ambient_pool(p, area, pool_center, pool_color, 1.0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchHeaderState {
    Waiting,
    Connecting,
    Error,
}

fn watch_header_status_text(state: WatchHeaderState) -> &'static str {
    match state {
        WatchHeaderState::Waiting => "AGUARDANDO",
        WatchHeaderState::Connecting => "CONECTANDO",
        WatchHeaderState::Error => "✕ SEM CONEXÃO",
    }
}

fn watch_header(ui: &egui::Ui, area: Rect, room: &str, state: WatchHeaderState) -> Rect {
    let p = ui.painter();
    let rect = Rect::from_min_max(area.min, pos2(area.right(), area.top() + WATCH_HEADER_H));
    p.rect_filled(
        rect,
        0.0,
        Color32::from_rgba_unmultiplied(0x0A, 0x0A, 0x10, 217),
    );
    p.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(0x2A, 0x2A, 0x3D, 178)),
    );

    let bar = Rect::from_min_size(
        pos2(rect.left() + 24.0, rect.center().y - 11.0),
        vec2(4.0, 22.0),
    );
    p.rect_filled(bar, 1.0, accent());
    let mut x = bar.right() + 10.0;
    let brand = p.layout_no_wrap("INSTSCREEN".into(), FontId::new(20.0, display()), tx());
    let brand_w = brand.size().x;
    let brand_h = brand.size().y;
    p.galley(pos2(x, rect.center().y - brand_h * 0.5), brand, tx());
    x += brand_w + 16.0;

    let room_label = p.layout_no_wrap("SALA:".into(), FontId::new(11.0, mono()), mut_());
    let room_value = p.layout_no_wrap(room.to_string(), FontId::new(11.0, mono()), tx());
    let room_label_w = room_label.size().x;
    let room_label_h = room_label.size().y;
    let room_value_w = room_value.size().x;
    let room_value_h = room_value.size().y;
    let room_gap = 6.0;
    let room_rect = Rect::from_min_size(
        pos2(x, rect.center().y - 14.0),
        vec2(room_label_w + room_gap + room_value_w + 24.0, 28.0),
    );
    chamfer_panel(
        p,
        room_rect,
        CHAMFER_SM,
        surface_2(),
        Stroke::new(BORDER_WIDTH, line()),
        false,
        None,
    );
    p.galley(
        pos2(
            room_rect.left() + 12.0,
            room_rect.center().y - room_label_h * 0.5,
        ),
        room_label,
        mut_(),
    );
    p.galley(
        pos2(
            room_rect.left() + 12.0 + room_label_w + room_gap,
            room_rect.center().y - room_value_h * 0.5,
        ),
        room_value,
        tx(),
    );

    let status_text = watch_header_status_text(state);
    let status_color = match state {
        WatchHeaderState::Error => ink(),
        WatchHeaderState::Waiting | WatchHeaderState::Connecting => info(),
    };
    let status_galley = p.layout_no_wrap(
        status_text.to_string(),
        FontId::new(11.5, mono()),
        status_color,
    );
    let has_dot = state != WatchHeaderState::Error;
    let padding_x = 12.0;
    let dot_w = if has_dot { 10.0 } else { 0.0 };
    let dot_gap = if has_dot { 6.0 } else { 0.0 };
    let status_w = padding_x * 2.0 + dot_w + dot_gap + status_galley.size().x;
    let status_rect = Rect::from_min_size(
        pos2(rect.right() - 24.0 - status_w, rect.center().y - 14.0),
        vec2(status_w, 28.0),
    );
    let (status_fill, status_stroke) = match state {
        WatchHeaderState::Error => (magenta(), Stroke::NONE),
        WatchHeaderState::Waiting | WatchHeaderState::Connecting => (
            Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, 26),
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, 140)),
        ),
    };
    chamfer_panel(
        p,
        status_rect,
        CHAMFER_SM,
        status_fill,
        status_stroke,
        false,
        None,
    );
    if has_dot {
        let t = ui.input(|i| i.time) as f32;
        let pulse = 0.5 + 0.5 * (t * 2.6).sin();
        let alpha = (110.0 + 135.0 * pulse) as u8;
        let dot_c = pos2(status_rect.left() + padding_x + 5.0, status_rect.center().y);
        let dot_color = Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, alpha);
        match state {
            WatchHeaderState::Waiting => {
                p.circle_stroke(dot_c, 4.0, Stroke::new(1.4, dot_color));
                p.circle_filled(dot_c, 1.6, info());
            }
            WatchHeaderState::Connecting => {
                p.circle_filled(dot_c, 2.4 + 0.9 * pulse, dot_color);
            }
            WatchHeaderState::Error => {}
        }
        ui.ctx().request_repaint_after(Duration::from_millis(80));
    }
    p.galley(
        pos2(
            status_rect.left() + padding_x + dot_w + dot_gap,
            status_rect.center().y - status_galley.size().y * 0.5,
        ),
        status_galley,
        status_color,
    );
    rect
}

fn hud_pill(
    ui: &mut egui::Ui,
    text: &str,
    text_color: Color32,
    fill: Color32,
    border: Color32,
) -> egui::Response {
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::new(11.0, mono()), text_color);
    let gw = g.size().x;
    let gh = g.size().y;
    let (rect, resp) = ui.allocate_exact_size(vec2(gw + 28.0, 26.0), Sense::hover());
    chamfer_panel(
        ui.painter(),
        rect,
        CHAMFER_SM,
        fill,
        Stroke::new(BORDER_WIDTH, border),
        false,
        None,
    );
    ui.painter().galley(
        pos2(rect.center().x - gw * 0.5, rect.center().y - gh * 0.5),
        g,
        text_color,
    );
    let info = text.to_string();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, info.clone()));
    resp
}

fn live_badge(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let rendered = text.to_uppercase();
    let g = ui
        .painter()
        .layout_no_wrap(rendered.clone(), FontId::new(12.0, mono()), ink());
    let gw = g.size().x;
    let gh = g.size().y;
    let (rect, resp) = ui.allocate_exact_size(vec2(gw + 30.0, 28.0), Sense::hover());
    chamfer_panel(
        ui.painter(),
        rect,
        CHAMFER_SM,
        accent(),
        Stroke::new(BORDER_WIDTH, accent()),
        false,
        None,
    );
    ui.painter().galley(
        pos2(rect.center().x - gw * 0.5, rect.center().y - gh * 0.5),
        g,
        ink(),
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, rendered.clone()));
    resp
}

fn hud_card<R>(
    ui: &mut egui::Ui,
    fill: Color32,
    stroke: Stroke,
    cut: f32,
    margin: Margin,
    bracket_color: Color32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let resp = ChamferFrame::new(fill)
        .stroke(stroke)
        .cut(cut)
        .margin(margin)
        .show(ui, add);
    let rect = resp.response.rect;
    paint_hud_brackets(ui.painter(), rect, 15.0, 1.5, bracket_color);
    paint_card_specular(ui.painter(), rect);
    resp
}

fn info_outline_button(ui: &mut egui::Ui, text: &str, h: f32) -> egui::Response {
    let enabled = ui.is_enabled();
    let rendered = text.to_uppercase();
    let job = egui::text::LayoutJob::simple_singleline(rendered, FontId::new(13.0, mono()), info());
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let response = ui.add(
        egui::Button::new(job)
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, h)),
    );
    let hovered = enabled && response.hovered();
    let active = enabled && response.is_pointer_button_down_on();
    let focused = enabled && response.has_focus();
    let rect = response.rect;
    let cut = (rect.height() * 0.28).clamp(6.0, CHAMFER_MD);
    let fill = if !enabled {
        surface_2().gamma_multiply(0.6)
    } else if active {
        Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, 54)
    } else if hovered {
        Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, 32)
    } else {
        surface_2()
    };
    let stroke = if !enabled {
        Stroke::new(BORDER_WIDTH, border())
    } else if focused || hovered || active {
        Stroke::new(BORDER_WIDTH, info())
    } else {
        Stroke::new(
            BORDER_WIDTH,
            Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, 150),
        )
    };
    let mut shapes = vec![
        egui::Shape::convex_polygon(chamfer_polygon(rect, cut), fill, Stroke::NONE),
        egui::Shape::convex_polygon(
            chamfer_polygon(
                rect.shrink(stroke.width * 0.5),
                (cut - stroke.width * 0.5).max(0.0),
            ),
            Color32::TRANSPARENT,
            stroke,
        ),
    ];
    if focused {
        shapes.push(egui::Shape::convex_polygon(
            chamfer_polygon(rect.expand(2.0), cut + 1.0),
            Color32::TRANSPARENT,
            Stroke::new(1.5, info()),
        ));
    }
    ui.painter().set(bg_idx, egui::Shape::Vec(shapes));
    let accessible = text.to_string();
    response.widget_info(move || {
        egui::WidgetInfo::labeled(egui::Role::Button, enabled, accessible.clone())
    });
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn stepper_job(
    marker: &str,
    label: &str,
    marker_color: Color32,
    label_color: Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        &format!("{marker}\n"),
        0.0,
        egui::TextFormat {
            font_id: FontId::new(14.0, mono()),
            color: marker_color,
            valign: egui::Align::Center,
            ..Default::default()
        },
    );
    job.append(
        label,
        0.0,
        egui::TextFormat {
            font_id: FontId::new(10.5, mono()),
            color: label_color,
            valign: egui::Align::Center,
            ..Default::default()
        },
    );
    job
}

fn p2p_stepper(ui: &mut egui::Ui, checklist: ConnectChecklist) {
    let t = ui.input(|i| i.time) as f32;
    let pulse = 0.5 + 0.5 * (t * 2.4).sin();
    let active_color =
        Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, (150.0 + 105.0 * pulse) as u8);
    let rows = [
        ("SALA ENCONTRADA", checklist.signaling),
        ("CONEXÃO SEGURA", checklist.secure),
        ("RECEBENDO VÍDEO", checklist.video),
    ];
    let (rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width().max(180.0), 58.0), Sense::hover());
    let col_w = rect.width() / 3.0;
    for (idx, (label, state)) in rows.into_iter().enumerate() {
        let (marker, marker_color, label_color) = match state {
            StepState::Done => ("✓", accent(), accent()),
            StepState::Active => ("▸", active_color, active_color),
            StepState::Waiting => ("·", dim(), muted_fg()),
        };
        let galley = ui
            .painter()
            .layout_job(stepper_job(marker, label, marker_color, label_color));
        let cx = rect.left() + col_w * (idx as f32 + 0.5);
        let pos = pos2(
            cx - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(pos, galley, label_color);
    }
    for idx in 1..3 {
        let x = rect.left() + col_w * idx as f32;
        ui.painter().vline(
            x,
            (rect.top() + 4.0)..=(rect.bottom() - 4.0),
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(0x2A, 0x2A, 0x3D, 160)),
        );
    }
    ui.ctx().request_repaint_after(Duration::from_millis(80));
}

/// Glassmorphic HUD pill with a single text galley and optional status dot.
fn glass_pill(
    ui: &mut egui::Ui,
    text: &str,
    text_color: Color32,
    dot: Option<Color32>,
    border: Color32,
) -> egui::Response {
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::new(11.0, mono()), text_color);
    let dot_w = if dot.is_some() { 10.0 } else { 0.0 };
    let (rect, resp) =
        ui.allocate_exact_size(vec2(g.size().x + 24.0 + dot_w, 26.0), Sense::hover());
    chamfer_panel(
        ui.painter(),
        rect,
        CHAMFER_SM,
        glass_hud_fill(),
        Stroke::new(BORDER_WIDTH, border),
        true,
        None,
    );
    let mut x = rect.left() + 12.0;
    if let Some(color) = dot {
        ui.painter()
            .circle_filled(pos2(x + 2.5, rect.center().y), 3.0, color);
        x += dot_w;
    }
    ui.painter()
        .galley(pos2(x, rect.center().y - g.size().y * 0.5), g, text_color);
    let info = text.to_string();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, info.clone()));
    resp
}

fn paint_edge_vignette(painter: &egui::Painter, rect: Rect) {
    let p = painter.with_clip_rect(rect);
    for (inset, alpha) in [(24.0, 26u8), (48.0, 14), (72.0, 7)] {
        let color = Color32::from_black_alpha(alpha);
        p.rect_filled(
            Rect::from_min_max(rect.min, pos2(rect.left() + inset, rect.bottom())),
            0.0,
            color,
        );
        p.rect_filled(
            Rect::from_min_max(pos2(rect.right() - inset, rect.top()), rect.max),
            0.0,
            color,
        );
        p.rect_filled(
            Rect::from_min_max(rect.min, pos2(rect.right(), rect.top() + inset * 0.6)),
            0.0,
            color,
        );
        p.rect_filled(
            Rect::from_min_max(pos2(rect.left(), rect.bottom() - inset * 0.6), rect.max),
            0.0,
            color,
        );
    }
}

const PLAYER_HEADER_H: f32 = 44.0;

fn track_dock_control(
    response: egui::Response,
    ids: &mut Vec<egui::Id>,
    focused: &mut Option<egui::Id>,
) -> egui::Response {
    ids.push(response.id);
    if response.has_focus() {
        *focused = Some(response.id);
    }
    response
}

/// Compact shared header for multiple transmissions (Telas 10/11).
fn watch_player_header(ui: &mut egui::Ui, area: Rect) -> bool {
    let rect = Rect::from_min_size(area.min, vec2(area.width(), PLAYER_HEADER_H));
    let p = ui.painter();
    p.rect_filled(rect, 0.0, glass_hud_fill());
    p.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, line()),
    );
    let bar = Rect::from_min_size(
        pos2(rect.left() + 16.0, rect.center().y - 10.0),
        vec2(4.0, 20.0),
    );
    p.rect_filled(bar, 1.0, accent());
    let brand = p.layout_no_wrap("INSTSCREEN".into(), FontId::new(18.0, display()), tx());
    let bx = bar.right() + 10.0;
    p.galley(
        pos2(bx, rect.center().y - brand.size().y * 0.5),
        brand,
        tx(),
    );
    let room = p.layout_no_wrap(
        "SALA: VÁRIAS TRANSMISSÕES".into(),
        FontId::new(11.0, mono()),
        tx(),
    );
    let room_rect = Rect::from_min_size(
        pos2(bx + 152.0, rect.center().y - 13.0),
        room.size() + vec2(24.0, 10.0),
    );
    chamfer_panel(
        p,
        room_rect,
        CHAMFER_SM,
        surface_2(),
        Stroke::new(BORDER_WIDTH, line()),
        false,
        None,
    );
    p.galley(
        pos2(
            room_rect.left() + 12.0,
            room_rect.center().y - room.size().y * 0.5,
        ),
        room,
        tx(),
    );
    let right = Rect::from_min_max(
        pos2(rect.right() - 380.0, rect.top() + 6.0),
        pos2(rect.right() - 16.0, rect.bottom() - 6.0),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(right)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 8.0;
    let mut clicked = false;
    if ghost(&mut child, "\u{E713}  CONFIGURAÇÕES", 28.0)
        .on_hover_text("Configurações")
        .clicked()
    {
        clicked = true;
    }
    live_pill(&mut child, "ONLINE");
    clicked
}

fn draw_radar(ui: &egui::Ui, rect: Rect) {
    let p = ui.painter();
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.5;
    let outer_r = r * 0.92;
    let faint = Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, 90);
    let mid = Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, 130);
    let dashes = 36usize;
    let step = std::f32::consts::TAU / dashes as f32;
    let dash = step * 0.55;
    for i in 0..dashes {
        let a0 = i as f32 * step;
        let a1 = a0 + dash;
        p.line_segment(
            [
                pos2(c.x + outer_r * a0.cos(), c.y + outer_r * a0.sin()),
                pos2(c.x + outer_r * a1.cos(), c.y + outer_r * a1.sin()),
            ],
            Stroke::new(1.25, faint),
        );
    }
    p.circle_stroke(c, outer_r * 0.62, Stroke::new(1.0, mid));
    for (dx, dy) in [(0.0, -1.0), (1.0, 0.0), (0.0, 1.0), (-1.0, 0.0)] {
        let dir = vec2(dx, dy);
        p.line_segment(
            [c + dir * (outer_r * 0.86), c + dir * (outer_r * 1.10)],
            Stroke::new(1.5, info()),
        );
    }
    let t = ui.input(|i| i.time) as f32;
    let pulse = 0.5 + 0.5 * (t * 2.2).sin();
    let glow_alpha = (30.0 + 45.0 * pulse) as u8;
    let center = Rect::from_center_size(c, vec2(18.0, 18.0));
    p.add(egui::Shape::convex_polygon(
        chamfer_polygon(center.expand(4.0 + 2.0 * pulse), CHAMFER_SM),
        Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, glow_alpha),
        Stroke::NONE,
    ));
    chamfer_panel(
        p,
        center,
        CHAMFER_SM,
        info(),
        Stroke::new(1.0, info()),
        false,
        None,
    );
    ui.ctx().request_repaint_after(Duration::from_millis(80));
}

/// UI copy for a connecting cell that either has a pending retry or is
/// already running the next attempt while preserving the failed diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectingNotice {
    pub(crate) full_summary: String,
    pub(crate) compact_summary: String,
    pub(crate) reason: Option<String>,
    pub(crate) can_retry: bool,
    pub(crate) active_attempt: Option<u64>,
}

/// Derives the visible notice from ONE connection snapshot. A manual retry is
/// offered only while `Retrying` is pending; during `Trying` the failed
/// attempt/diagnostic remain visible and the active attempt is announced
/// without repeating the button.
pub(crate) fn connecting_notice(status: &ConnectionStatus) -> Option<ConnectingNotice> {
    let diag: &Diagnostic = status.diagnostic.as_ref()?;
    match &status.state {
        ConnectionState::Retrying(retry) => Some(ConnectingNotice {
            full_summary: format!(
                "{} · tentativa {} · {}s",
                diag.code.as_str(),
                diag.attempt,
                retry.delay.as_secs()
            ),
            compact_summary: format!(
                "{} · t{} · {}s",
                diag.code.as_str(),
                diag.attempt,
                retry.delay.as_secs()
            ),
            reason: Some(diag.reason.to_string()),
            can_retry: true,
            active_attempt: None,
        }),
        ConnectionState::Trying { attempt } => Some(ConnectingNotice {
            full_summary: format!(
                "{} · tentativa {} falhou · tentativa {} em andamento",
                diag.code.as_str(),
                diag.attempt,
                attempt
            ),
            compact_summary: format!(
                "{} · t{} falhou · t{} ativa",
                diag.code.as_str(),
                diag.attempt,
                attempt
            ),
            reason: Some(diag.reason.to_string()),
            can_retry: false,
            active_attempt: Some(*attempt),
        }),
        _ => None,
    }
}

/// Accessible hover/assistive text for the compact notice: keeps the full
/// reason available even when the cell only has room for the short line.
pub(crate) fn connecting_tooltip(notice: &ConnectingNotice) -> String {
    let mut text = notice.full_summary.clone();
    if let Some(attempt) = notice.active_attempt {
        text.push_str(&format!("\nTentativa {attempt} em andamento"));
    }
    if let Some(reason) = &notice.reason {
        text.push('\n');
        text.push_str(reason);
    }
    text
}

pub(crate) fn retry_action_label(compact: bool) -> &'static str {
    if compact {
        "\u{E72C}  Tentar"
    } else {
        "\u{E72C}  Tentar de novo"
    }
}

/// Accessible name of the manual retry action: the compact visual label may
/// shorten to "Tentar", but assistive tech always gets the full meaning.
pub(crate) fn retry_action_accessible_label() -> &'static str {
    "Tentar de novo"
}

const RETRY_TOOLTIP: &str = "Tentar de novo agora";
const COMPACT_CELL_PAD: f32 = 4.0;
const COMPACT_GAP: f32 = 1.5;
const COMPACT_SPINNER: f32 = 12.0;
const COMPACT_MSG_H: f32 = 16.0;
const COMPACT_SUMMARY_H: f32 = 14.0;
const COMPACT_RETRY_H: f32 = 36.0;

/// Exact geometry of the compact connecting overlay inside a narrow strip tile
/// or the automatic PiP inset. Keeping the retry button in its own bottom slot
/// (and reserving the text lines above it) guarantees that the 92 px strip
/// band and the 90 px PiP inset never clip or cover the clickable retry hitbox.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CompactConnectingLayout {
    inner: Rect,
    spinner: Rect,
    message: Rect,
    summary: Option<Rect>,
    retry: Option<Rect>,
}

fn compact_connecting_layout(
    cell: Rect,
    has_notice: bool,
    can_retry: bool,
) -> CompactConnectingLayout {
    let inner = cell.shrink(COMPACT_CELL_PAD);
    let retry = (has_notice && can_retry).then(|| {
        let width = (inner.width() - 8.0)
            .clamp(24.0, 120.0)
            .min(inner.width().max(24.0));
        let height = COMPACT_RETRY_H.min(inner.height().max(0.0));
        Rect::from_min_size(
            pos2(inner.center().x - width * 0.5, inner.bottom() - height),
            vec2(width, height),
        )
    });
    let content_bottom = retry.map_or(inner.bottom(), |r| r.top() - COMPACT_GAP);
    let mut content_h = COMPACT_SPINNER + COMPACT_GAP + COMPACT_MSG_H;
    if has_notice {
        content_h += COMPACT_GAP + COMPACT_SUMMARY_H;
    }
    let available = (content_bottom - inner.top()).max(0.0);
    let top = inner.top() + ((available - content_h) * 0.5).max(0.0);
    let spinner = Rect::from_min_size(
        pos2(inner.center().x - COMPACT_SPINNER * 0.5, top),
        vec2(COMPACT_SPINNER, COMPACT_SPINNER),
    );
    let message = Rect::from_min_size(
        pos2(inner.left(), spinner.bottom() + COMPACT_GAP),
        vec2(inner.width(), COMPACT_MSG_H),
    );
    let summary = has_notice.then(|| {
        Rect::from_min_size(
            pos2(inner.left(), message.bottom() + COMPACT_GAP),
            vec2(inner.width(), COMPACT_SUMMARY_H),
        )
    });
    CompactConnectingLayout {
        inner,
        spinner,
        message,
        summary,
        retry,
    }
}

/// Compact manual retry: reuses the standard ghost button constrained to the
/// reserved bottom slot, so the egui hitbox and focus/accessibility metadata
/// stay identical to the wide overlay instead of a hand-painted imitation.
fn compact_retry_button(ui: &mut egui::Ui, rect: Rect) -> egui::Response {
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down_justified(egui::Align::Center)),
        |ui| {
            let retry = ghost(ui, retry_action_label(true), COMPACT_RETRY_H)
                .on_hover_text(RETRY_TOOLTIP)
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            retry.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, true, retry_action_accessible_label())
            });
            retry
        },
    )
    .inner
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum WatchLayout {
    /// Responsive grid showing every watched screen simultaneously (no switching needed).
    Grid,
    /// One focused screen large + scrollable strip of the remaining screens.
    Focus,
}

#[derive(Clone, Copy)]
struct GridPlan {
    cols: usize,
    rows: usize,
    cell_w: f32,
    cell_h: f32,
    scrollable: bool,
}

/// Computes an optimal responsive grid for `n` 16:9 streams inside `(avail_w, avail_h)`.
/// Maximizes rendered video area; prefers side-by-side for 2 streams on wide viewports,
/// and switches to a vertical scrollable grid if cells would shrink below readable size.
fn compute_grid(n: usize, avail_w: f32, avail_h: f32, gap: f32) -> GridPlan {
    let avail_w = avail_w.max(1.0);
    let avail_h = avail_h.max(1.0);
    if n <= 1 {
        return GridPlan {
            cols: 1,
            rows: 1,
            cell_w: avail_w,
            cell_h: avail_h,
            scrollable: false,
        };
    }
    const AR: f32 = 16.0 / 9.0;
    const MIN_W: f32 = 220.0;
    const MIN_H: f32 = 135.0;

    let mut best_cols = 1usize;
    let mut best_score = -1.0f32;
    let mut best_cw = avail_w;
    let mut best_ch = avail_h;

    for cols in 1..=n {
        let rows = n.div_ceil(cols);
        let cw = (avail_w - gap * (cols.saturating_sub(1)) as f32) / cols as f32;
        let ch = (avail_h - gap * (rows.saturating_sub(1)) as f32) / rows as f32;
        if cw <= 1.0 || ch <= 1.0 {
            continue;
        }
        let vw = cw.min(ch * AR);
        let vh = vw / AR;
        let mut score = vw * vh;
        // On widescreen viewports, 2 screens side-by-side feels much more natural than stacked.
        if n == 2 && cols == 2 && avail_w / avail_h >= 1.45 {
            score *= 1.18;
        }
        if score > best_score {
            best_score = score;
            best_cols = cols;
            best_cw = cw;
            best_ch = ch;
        }
    }

    let best_rows = n.div_ceil(best_cols);
    let is_pip_tiny = avail_w < 560.0 && avail_h < 340.0 && n <= 4;
    if !is_pip_tiny && (best_cw < MIN_W || best_ch < MIN_H) {
        let cols = (((avail_w + gap) / (MIN_W + gap)).floor() as usize).clamp(1, n);
        let rows = n.div_ceil(cols);
        let cw = ((avail_w - gap * (cols.saturating_sub(1)) as f32) / cols as f32).max(120.0);
        let ch = (cw / AR).clamp(MIN_H, 320.0);
        return GridPlan {
            cols,
            rows,
            cell_w: cw,
            cell_h: ch,
            scrollable: true,
        };
    }

    GridPlan {
        cols: best_cols,
        rows: best_rows,
        cell_w: best_cw.max(1.0),
        cell_h: best_ch.max(1.0),
        scrollable: false,
    }
}

/// Computes the cell rect for item `idx` out of `n` in `plan`, centering any partial last row.
fn grid_cell_rect(area: Rect, plan: GridPlan, n: usize, idx: usize, gap: f32) -> Rect {
    let row = idx / plan.cols;
    let col = idx % plan.cols;
    let row_items = if row + 1 == plan.rows {
        let rem = n % plan.cols;
        if rem == 0 { plan.cols } else { rem }
    } else {
        plan.cols
    };
    let row_w = row_items as f32 * plan.cell_w + (row_items.saturating_sub(1)) as f32 * gap;
    let total_h = plan.rows as f32 * plan.cell_h + (plan.rows.saturating_sub(1)) as f32 * gap;
    let x0 = area.left() + ((area.width() - row_w) * 0.5).max(0.0);
    let y0 = if plan.scrollable {
        area.top()
    } else {
        area.top() + ((area.height() - total_h) * 0.5).max(0.0)
    };
    let x = x0 + col as f32 * (plan.cell_w + gap);
    let y = y0 + row as f32 * (plan.cell_h + gap);
    Rect::from_min_size(pos2(x, y), vec2(plan.cell_w, plan.cell_h))
}

fn fmt_latency(v: Option<Duration>) -> String {
    v.map_or_else(|| "—".into(), |d| format!("{} ms", d.as_millis()))
}

/// One sender layer ask produced by [`sender_focus_plan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SenderFocusAsk {
    /// Emphasize this origin/track pair: high for the track (which
    /// also starts its click-to-high measurement) and low for the
    /// origin's other track, under one fresh generation.
    Focus(usize, TrackKind),
    /// Lower this one track of an out-of-focus origin (or the
    /// focused origin's non-emphasized track).
    Low(usize, TrackKind),
}

/// The sender asks that leave exactly one origin/track pair —
/// (`focus`, `focus_kind`) — at high and every other track at low,
/// given each origin's currently desired layers
/// (`desired[origin]` = [screen, webcam]). Deduped against that
/// snapshot: a track already desired low asks nothing, so a sync
/// after a focus switch only lowers the previously focused pair,
/// and a newly discovered origin (desired unknown on both tracks)
/// receives low on both — its webcam therefore stays at the low
/// 360p30 layer instead of the sender's default high — while the
/// still-focused pair asks nothing at all.
fn sender_focus_plan(
    focus: usize,
    focus_kind: TrackKind,
    desired: &[[Option<crate::media::encoder::Layer>; 2]],
) -> Vec<SenderFocusAsk> {
    use crate::media::encoder::Layer;
    let mut asks = Vec::new();
    let Some(focus_desired) = desired.get(focus) else {
        return asks;
    };
    let focus_idx = match focus_kind {
        TrackKind::Screen => 0,
        TrackKind::Webcam => 1,
    };
    if focus_desired[focus_idx] != Some(Layer::High) {
        asks.push(SenderFocusAsk::Focus(focus, focus_kind));
    }
    for (origin, layers) in desired.iter().enumerate() {
        for (track_idx, kind) in [TrackKind::Screen, TrackKind::Webcam].iter().enumerate() {
            if origin == focus && *kind == focus_kind {
                continue;
            }
            if layers[track_idx] != Some(Layer::Low) {
                asks.push(SenderFocusAsk::Low(origin, *kind));
            }
        }
    }
    asks
}

/// How a sync declares the visual focus to the shared decode
/// budget. A plan carrying a new `Focus` ask declares it ONLY
/// through `Watch::focus_track` (`ViaFocusTrack`): that single
/// Watch operation swaps the budget key under the budget lock in
/// the same critical section that unpauses the track and begins
/// the click measurement/sender ask, so no plan computed in the
/// window before the ask can apply to the new choice. A deduped
/// plan (the focused pair is already the desired high — including
/// while a budget restriction holds its effective layer low)
/// declares the key alone (`KeyOnly`): publishing the key never
/// enters a click, clears a restriction, or re-promotes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BudgetFocusPublish {
    ViaFocusTrack,
    KeyOnly,
}

fn budget_focus_publish(asks: &[SenderFocusAsk]) -> BudgetFocusPublish {
    if asks
        .iter()
        .any(|ask| matches!(ask, SenderFocusAsk::Focus(_, _)))
    {
        BudgetFocusPublish::ViaFocusTrack
    } else {
        BudgetFocusPublish::KeyOnly
    }
}

/// Split of the cells in Focus layout: the main cell, the optional
/// automatic PiP inset, and the strip cells (main and PiP excluded,
/// input order preserved).
#[derive(Clone, Debug, PartialEq, Eq)]
struct FocusLayoutPlan {
    main: (usize, TrackKind),
    pip: Option<(usize, TrackKind)>,
    strip: Vec<(usize, TrackKind)>,
}

/// Plans Focus layout over `cells`: main is the focused origin's
/// emphasized cell (falling back to its screen cell, then its first
/// cell, then the first cell overall — the historic pick). When
/// the main cell is that origin's webcam and the same origin also
/// has a screen cell, the screen becomes the automatic PiP inset
/// over the webcam (spec: "Ampliar webcam"), whatever other
/// origins are open; a webcam-only origin gets no PiP. The PiP
/// cell leaves the strip (it is shown once, as the inset).
fn focus_layout_plan(
    cells: &[(usize, TrackKind)],
    focus: usize,
    focus_kind: TrackKind,
) -> Option<FocusLayoutPlan> {
    let main = if cells.contains(&(focus, focus_kind)) {
        (focus, focus_kind)
    } else if cells.contains(&(focus, TrackKind::Screen)) {
        (focus, TrackKind::Screen)
    } else {
        cells
            .iter()
            .find(|&&(i, _)| i == focus)
            .copied()
            .or_else(|| cells.first().copied())?
    };
    let pip = (main.1 == TrackKind::Webcam && cells.contains(&(main.0, TrackKind::Screen)))
        .then_some((main.0, TrackKind::Screen));
    let strip = cells
        .iter()
        .copied()
        .filter(|&cell| cell != main && Some(cell) != pip)
        .collect();
    Some(FocusLayoutPlan { main, pip, strip })
}

const DOCK_BOTTOM_MARGIN: f32 = 16.0;
const DOCK_CONTENT_GAP: f32 = 8.0;

/// Width of the floating bottom dock for `count` transmitters.
fn dock_width(full: Rect, count: usize) -> f32 {
    if count >= 2 {
        (full.width() - 40.0).clamp(460.0, 1200.0)
    } else {
        (full.width() - 40.0).clamp(340.0, 1200.0)
    }
}

/// Effective height of the bottom dock: compact two-row layout on
/// narrower docks, single-line layout on wide ones.
fn dock_height(full: Rect, count: usize) -> f32 {
    if dock_width(full, count) < 1180.0 {
        100.0
    } else {
        58.0
    }
}

/// Bottom offset for overlays (PiP, return button) that keeps them
/// above the dock and its bottom margin on every window width.
fn dock_bottom_offset(full: Rect, count: usize) -> f32 {
    dock_height(full, count) + DOCK_BOTTOM_MARGIN + DOCK_CONTENT_GAP
}

/// Rect of the automatic PiP inset over `main` (bottom-right,
/// clear of the transport/dock area), shared by the single-origin and
/// multi-origin focus layouts.
fn pip_rect_over(main: Rect, bottom_offset: f32) -> Rect {
    let pip_w = (main.width() * 0.24).clamp(160.0, 320.0);
    let pip_h = pip_w * 9.0 / 16.0;
    Rect::from_min_size(
        pos2(
            main.right() - pip_w - 12.0,
            main.bottom() - pip_h - bottom_offset,
        ),
        vec2(pip_w, pip_h),
    )
}

/// PiP + "VOLTAR PARA A TELA" button rects for an enlarged webcam
/// (2.5): the PiP sits directly above the return button so both stay
/// clear of the transport/dock area.
fn focus_pip_return_rects(main: Rect, bottom_offset: f32) -> (Rect, Rect) {
    let pip_w = (main.width() * 0.22).clamp(180.0, 288.0);
    let pip_h = pip_w * 9.0 / 16.0;
    let right = main.right() - 12.0;
    let bottom = main.bottom() - bottom_offset;
    let btn_h = 36.0;
    let btn_w = pip_w.max(200.0);
    let btn = Rect::from_min_size(pos2(right - btn_w, bottom - btn_h), vec2(btn_w, btn_h));
    let pip = Rect::from_min_size(
        pos2(right - pip_w, btn.top() - 8.0 - pip_h),
        vec2(pip_w, pip_h),
    );
    (pip, btn)
}

fn quality_res_label(st: &crate::viewer::WatchStats) -> String {
    if st.w == 0 || st.h == 0 {
        "—".to_string()
    } else {
        format!("{}P{:.0}", st.h, st.fps.max(0.0))
    }
}

fn effective_layer_label(layer: Option<crate::media::encoder::Layer>) -> &'static str {
    use crate::media::encoder::Layer;
    match layer {
        Some(Layer::High) => "CAMADA ALTA",
        Some(Layer::Low) => "CAMADA BAIXA",
        None => "CAMADA —",
    }
}

fn format_kbps(kbps: u32) -> String {
    if kbps == 0 {
        "—".to_string()
    } else {
        format!("{:.1} Mbps", kbps as f32 / 1000.0)
    }
}

fn paint_focus_hint(ui: &egui::Ui, main: Rect) {
    ui.painter().text(
        pos2(main.left() + 16.0, main.bottom() - 74.0),
        Align2::LEFT_BOTTOM,
        "CLIQUE NUMA MINIATURA PARA TROCAR O FOCO",
        FontId::new(10.5, mono()),
        mut_(),
    );
}

/// True only when the focused track is the screen and the decoded AU was
/// actually delivered/proven in the low layer (height <= 360 and cadence
/// <= 30 fps). Resolution/FPS alone cannot prove the switch: an overloaded
/// PC can decode a 360p high layer at 27 fps. Prior high-layer stats cannot
/// confirm 3.2: while the low keyframe has not arrived the stats still
/// describe the old layer.
fn focused_screen_reduction_confirmed(
    kind: TrackKind,
    st: &crate::viewer::WatchStats,
    delivered_layer: Option<crate::media::encoder::Layer>,
) -> bool {
    use crate::media::encoder::Layer;
    kind == TrackKind::Screen
        && delivered_layer == Some(Layer::Low)
        && st.w > 0
        && st.h > 0
        && st.h <= 360
        && st.fps > 0.0
        && st.fps <= 30.0
}

/// 3.2 Modo Leve toast (Tela 08): shown only on the last budget rung, when the
/// focused screen itself is confirmed decoded at the reduced layer. The
/// action lifts the automatic restriction immediately and suspends it until
/// the user leaves the watch screen; OK only dismisses the toast.
fn modo_leve_card(ui: &mut egui::Ui, full: Rect, actions: &mut Vec<StreamAction>) -> bool {
    let card_w = (full.width() - 32.0).clamp(280.0, 360.0);
    let card_h = 150.0;
    let card = Rect::from_min_size(
        pos2(
            full.right() - card_w - 20.0,
            (full.bottom() - 84.0 - card_h).max(full.top() + 12.0),
        ),
        vec2(card_w, card_h),
    );
    let mut dismissed = false;
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(card)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            let _ = hud_card(
                ui,
                glass_hud_fill(),
                Stroke::new(1.0, info().gamma_multiply(0.55)),
                CHAMFER_MD,
                Margin::symmetric(14, 10),
                info(),
                |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.label(rich("MODO LEVE ATIVADO", 12.0, info()));
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Seu PC estava sofrendo, então caímos para 360p30 para não travar.",
                            )
                            .size(12.5)
                            .color(tx()),
                        )
                        .wrap(),
                    );
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if chamfer_button(
                            ui,
                            "VOLTAR PARA 1080P60",
                            ChamferButtonTone::Primary,
                            30.0,
                        )
                        .clicked()
                        {
                            actions.push(StreamAction::ManualOverride1080);
                        }
                        if ghost(ui, "OK", 30.0).clicked() {
                            dismissed = true;
                        }
                    });
                },
            );
        },
    );
    dismissed
}

fn focus_return_button(
    ui: &mut egui::Ui,
    rect: Rect,
    actions: &mut Vec<StreamAction>,
    origin: usize,
) {
    let clicked = ui
        .scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Center)),
            |ui| {
                ui.add_space(1.0);
                chamfer_button(ui, "VOLTAR PARA A TELA", ChamferButtonTone::Primary, 34.0).clicked()
            },
        )
        .inner;
    if clicked {
        actions.push(StreamAction::FocusTrack(origin, TrackKind::Screen));
    }
}

/// Whether entering webcam-only focus (`cur_pair` just became
/// the focused pair, `prev_pair` was focused before it) mutes the
/// other origins by default: exactly the entry edge — re-clicking
/// the already-focused webcam (e.g. after the user manually
/// re-enabled an origin) never re-mutes. Pairs are identified by
/// the origin's budget key, not its grid index: closing an origin
/// before the focused one remaps indices while the focused pair
/// stays the same entry, and closing the focused origin hands
/// its index to a different origin — index identity would miss
/// both edges, key identity names both correctly.
fn webcam_only_mutes_others(
    prev_pair: Option<&(String, TrackKind)>,
    cur_pair: &(String, TrackKind),
    screen_absent: bool,
) -> bool {
    cur_pair.1 == TrackKind::Webcam && screen_absent && prev_pair != Some(cur_pair)
}

/// Webcam strip presentation on 2.3, derived from real reception state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WebcamStripPlan {
    /// No webcam track in this reception.
    None,
    /// Screen + webcam: webcam thumbnail inset over the main screen.
    Inset,
    /// Webcam-only: webcam fills the player, with CAM chrome.
    Fullscreen,
}

fn webcam_strip_plan(screen_absent: bool, webcam_present: bool) -> WebcamStripPlan {
    if !webcam_present {
        WebcamStripPlan::None
    } else if screen_absent {
        WebcamStripPlan::Fullscreen
    } else {
        WebcamStripPlan::Inset
    }
}

/// Extra CAM chrome is part of the overlay and follows its 3 s idle rule.
fn webcam_strip_chrome_visible(show_ui: bool, hovered: bool) -> bool {
    show_ui || hovered
}

/// Compact CAM tag for a webcam strip thumbnail.
fn strip_cam_tag(ui: &mut egui::Ui, rect: Rect) {
    let ink = Color32::from_rgb(0x0A, 0x0A, 0x10);
    let g = ui
        .painter()
        .layout_no_wrap("CAM".into(), FontId::new(9.5, mono()), ink);
    let tag = Rect::from_min_size(rect.min + vec2(6.0, 6.0), g.size() + vec2(10.0, 4.0));
    ui.painter().rect_filled(tag, 3, info());
    ui.painter().galley(tag.min + vec2(5.0, 2.0), g, ink);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellMode {
    Single,
    Grid,
    FocusMain,
    Strip,
    Pip,
}

/// Interaction id of one cell (R1): the origin's link PLUS the
/// track kind and mode — two cells of the same origin in the same
/// mode (screen + webcam side by side in the grid, or main + PiP
/// in Focus) must never share a hover/click/context-menu state.
fn cell_interaction_id(
    link: &str,
    index: usize,
    kind: TrackKind,
    mode: CellMode,
) -> (&'static str, &str, usize, &'static str, u8) {
    ("stream-cell", link, index, kind.key(), mode as u8)
}

/// Effective-focus correction for a confirmed webcam-only origin
/// (R1): when the initial/inherited emphasis is the screen but
/// negotiation has CONFIRMED there is none (`screen_absent` is set
/// only by the labelled-answer check or the connected-3 s fallback
/// in the viewer — never by a track that merely has not produced a
/// frame yet while negotiation is still in flight) and a webcam
/// exists, the emphasized track becomes the webcam. Returns the
/// corrected kind when a correction is due.
fn webcam_only_focus_correction(
    focus_kind: TrackKind,
    screen_absent_confirmed: bool,
    webcam_present: bool,
) -> Option<TrackKind> {
    (focus_kind == TrackKind::Screen && screen_absent_confirmed && webcam_present)
        .then_some(TrackKind::Webcam)
}

enum StreamAction {
    /// Emphasize one track (screen/webcam) of origin `i`: asks the
    /// sender for that track's high layer (the other drops to low).
    FocusTrack(usize, TrackKind),
    /// Enter/leave Focus layout emphasizing THIS cell's track
    /// (R1): the kind is fixed before any sender sync, so the
    /// layout swap never asks high for an intermediate track.
    ToggleFocusLayout(usize, TrackKind),
    SetGrid,
    ToggleMute(usize),
    SetVolume(usize, f32),
    Solo(usize),
    UnmuteAll,
    Reconnect(usize),
    ManualRetry(usize),
    ManualOverride1080,
    Close(usize),
}

impl App {
    fn effective_stream_vol(&self, volume: f32, muted: bool) -> f32 {
        if muted {
            0.0
        } else {
            (volume * self.cfg.stream_volume).clamp(0.0, 1.0)
        }
    }

    /// Transmitters currently occupying the room: local sessions plus
    /// live discovered origins plus open watches. Used only to gate the
    /// "TRANSMITIR TAMBÉM" entry against the same 4-slot room limit that
    /// the transmission admission enforces.
    fn room_transmitter_count(&self) -> usize {
        let now = crate::platform::clock::now_secs();
        let discovered = self
            .discovery
            .as_ref()
            .map(|d| d.registry.lock().unwrap().live_origins(now).len())
            .unwrap_or(0);
        let watched = self
            .watches
            .iter()
            .filter(|s| !matches!(s.watch.phase(), Phase::Ended { .. }))
            .count();
        self.sessions.len().max(discovered).max(watched)
    }

    /// 2.6 "SOM E QUALIDADE" floating HUD panel: per-origin volume/mute
    /// controls (feeding the same StreamAction gains as the mix) and the
    /// real quality data read from each track's WatchStats / effective
    /// layer / focus tracker.
    fn sound_quality_panel(
        &self,
        ui: &mut egui::Ui,
        full: Rect,
        actions: &mut Vec<StreamAction>,
        close: &mut bool,
    ) {
        let w = (full.width() * 0.34).clamp(SQ_DRAWER_MIN_W, SQ_DRAWER_MAX_W);
        let rect = Rect::from_min_size(
            pos2(
                full.right() - w - SQ_DRAWER_MARGIN,
                full.top() + SQ_DRAWER_MARGIN,
            ),
            vec2(w, (full.height() - SQ_DRAWER_MARGIN * 2.0).max(240.0)),
        );
        let count = self.watches.len();
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                let _ = hud_card(
                    ui,
                    glass_drawer_fill(),
                    Stroke::new(1.0, line()),
                    CHAMFER_MD,
                    Margin::symmetric(SQ_DRAWER_PAD_X as i8, 10),
                    info(),
                    |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.horizontal(|ui| {
                            ui.label(dt("SOM E QUALIDADE", 18.0).color(tx()));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(rich("×", 18.0, mut_()))
                                                .frame(false)
                                                .min_size(vec2(28.0, 28.0)),
                                        )
                                        .on_hover_text("Fechar painel")
                                        .clicked()
                                    {
                                        *close = true;
                                    }
                                },
                            );
                        });
                        ui.separator();
                        ui.label(
                            muted(format!("VOLUME POR STREAMER · {count} CANAIS"), 11.0)
                                .color(info()),
                        );
                        for (i, s) in self.watches.iter().enumerate() {
                            let is_focus = i == self.focus;
                            let _ = ChamferFrame::new(s2())
                                .stroke(Stroke::new(
                                    1.0,
                                    if is_focus {
                                        acc().gamma_multiply(0.65)
                                    } else {
                                        line()
                                    },
                                ))
                                .cut(CHAMFER_SM)
                                .margin(Margin::symmetric(SQ_STREAMER_PAD_X as i8, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 5.0;
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            dt(self.stream_label(&s.link, i).to_uppercase(), 13.0)
                                                .color(if s.muted { mut_() } else { tx() }),
                                        );
                                        if is_focus {
                                            ui.label(
                                                muted(
                                                    if s.muted {
                                                        "EM FOCO · MUDO"
                                                    } else {
                                                        "EM FOCO · TOCANDO"
                                                    },
                                                    9.5,
                                                )
                                                .color(if s.muted { mut_() } else { acc() }),
                                            );
                                        } else if s.muted {
                                            ui.label(muted("MUDO", 9.5));
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let text = if s.muted {
                                                    "0% · MUDO".to_string()
                                                } else {
                                                    format!("{:.0}%", s.volume * 100.0)
                                                };
                                                ui.label(muted(text, 11.0).color(if s.muted {
                                                    mut_()
                                                } else if is_focus {
                                                    acc()
                                                } else {
                                                    tx()
                                                }));
                                            },
                                        );
                                    });
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = SQ_ROW_GAP;
                                        let glyph = if s.muted { "\u{E74F}" } else { "\u{E767}" };
                                        if ui
                                            .add(
                                                egui::Button::new(icon(
                                                    glyph,
                                                    15.0,
                                                    if s.muted { live_tx() } else { mut_() },
                                                ))
                                                .frame(false)
                                                .min_size(vec2(SQ_MUTE_W, 24.0)),
                                            )
                                            .on_hover_text(if s.muted {
                                                "Ativar som"
                                            } else {
                                                "Mutar"
                                            })
                                            .clicked()
                                        {
                                            actions.push(StreamAction::ToggleMute(i));
                                        }
                                        let slider_w = ui.available_width();
                                        let slider_resp = ui
                                            .allocate_ui_with_layout(
                                                vec2(slider_w, 28.0),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    let mut v = if s.muted {
                                                        0.0
                                                    } else {
                                                        s.volume * 100.0
                                                    };
                                                    let resp = neon_slider(
                                                        ui,
                                                        &mut v,
                                                        0.0..=100.0,
                                                        if is_focus { acc() } else { info() },
                                                        true,
                                                    );
                                                    if resp.changed() {
                                                        actions.push(StreamAction::SetVolume(
                                                            i,
                                                            v / 100.0,
                                                        ));
                                                    }
                                                    resp
                                                },
                                            )
                                            .inner;
                                        let _ = slider_resp.on_hover_text(format!(
                                            "Volume de {}",
                                            self.stream_label(&s.link, i)
                                        ));
                                    });
                                });
                        }

                        ui.separator();
                        ui.label(muted("QUALIDADE ADAPTATIVA", 11.0));
                        let focus_i = self.focus.min(count.saturating_sub(1));
                        let focus_watch = self.watches.get(focus_i);
                        let focus_kind = focus_watch
                            .map(|s| s.focus_kind)
                            .unwrap_or(TrackKind::Screen);
                        let focus_st = focus_watch
                            .map(|s| s.watch.track(focus_kind).stats.lock().unwrap().clone())
                            .unwrap_or_default();
                        let agg = focus_watch
                            .map(|s| s.watch.stats.lock().unwrap().clone())
                            .unwrap_or_default();
                        let focus_quality = format!(
                            "{} · {}",
                            quality_res_label(&focus_st),
                            effective_layer_label(
                                focus_watch.and_then(|s| s.watch.effective_layer(focus_kind))
                            )
                        );
                        let miniatura_label = self
                            .watches
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| *i != focus_i)
                            .find_map(|(_, s)| {
                                let st = s
                                    .watch
                                    .track(TrackKind::Screen)
                                    .stats
                                    .lock()
                                    .unwrap()
                                    .clone();
                                (st.w > 0).then(|| {
                                    format!(
                                        "{} · {}",
                                        quality_res_label(&st),
                                        effective_layer_label(
                                            s.watch.effective_layer(TrackKind::Screen)
                                        )
                                    )
                                })
                            })
                            .unwrap_or_else(|| "—".to_string());
                        let webcam_label = self
                            .watches
                            .iter()
                            .find_map(|s| {
                                if !s.watch.track_present(TrackKind::Webcam) {
                                    return None;
                                }
                                let st = s
                                    .watch
                                    .track(TrackKind::Webcam)
                                    .stats
                                    .lock()
                                    .unwrap()
                                    .clone();
                                (st.w > 0).then(|| {
                                    format!(
                                        "{} · {}",
                                        quality_res_label(&st),
                                        effective_layer_label(
                                            s.watch.effective_layer(TrackKind::Webcam)
                                        )
                                    )
                                })
                            })
                            .unwrap_or_else(|| "—".to_string());
                        let rtt = agg
                            .rtt_ms
                            .map(|r| format!("{r} ms"))
                            .unwrap_or_else(|| "— ms".to_string());
                        let bitrate = format_kbps(focus_st.kbps);
                        let decoder_status = if focus_st.decoder_backend.is_empty() {
                            "DECODIFICAÇÃO · —".to_string()
                        } else if focus_st.decoder_accelerated {
                            "DECODIFICAÇÃO NA GPU · OK".to_string()
                        } else {
                            format!(
                                "DECODIFICAÇÃO EM CPU · {}",
                                focus_st.decoder_backend.to_uppercase()
                            )
                        };
                        let decoder_color = if focus_st.decoder_backend.is_empty() {
                            mut_()
                        } else if focus_st.decoder_accelerated {
                            ok()
                        } else {
                            warn()
                        };
                        egui::Frame::new()
                            .fill(s2())
                            .stroke(Stroke::new(1.0, line()))
                            .corner_radius(4)
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 3.0;
                                let row =
                                    |ui: &mut egui::Ui,
                                     label: &str,
                                     value: &str,
                                     color: Color32| {
                                        ui.horizontal(|ui| {
                                            ui.label(muted(label, 10.0));
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.label(dt(value, 11.0).color(color));
                                                },
                                            );
                                        });
                                    };
                                row(ui, "TELA EM FOCO", &focus_quality, tx());
                                row(ui, "MINIATURAS", &miniatura_label, mut_());
                                row(ui, "WEBCAMS", &webcam_label, mut_());
                                row(ui, "BITRATE", &bitrate, mut_());
                                row(ui, "LATÊNCIA", &rtt, mut_());
                                ui.label(dt(&decoder_status, 11.0).color(decoder_color));
                                let step = self.decode_budget.modo_leve_step();
                                let budget_label = if step != ModoLeveStep::Normal {
                                    match step {
                                        ModoLeveStep::Thumbnails360
                                            if miniatura_label == "—"
                                                || miniatura_label.is_empty() =>
                                        {
                                            "miniaturas em qualidade reduzida".to_uppercase()
                                        }
                                        ModoLeveStep::Thumbnails360 => {
                                            format!("miniaturas em {miniatura_label}")
                                                .to_uppercase()
                                        }
                                        other => other.label().to_uppercase(),
                                    }
                                } else {
                                    agg.decode_budget_level.to_uppercase()
                                };
                                if !budget_label.is_empty() {
                                    row(ui, "ORÇAMENTO", &budget_label, warn());
                                }
                            });
                        let step = self.decode_budget.modo_leve_step();
                        if matches!(
                            step,
                            ModoLeveStep::Thumbnails360
                                | ModoLeveStep::ThumbnailsWebcamsPaused
                        ) {
                            let _ = hud_card(
                                ui,
                                Color32::from_rgba_unmultiplied(0x0E, 0x0E, 0x14, 235),
                                Stroke::new(1.0, info()),
                                CHAMFER_SM,
                                Margin::symmetric(10, 8),
                                info(),
                                |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    let mut notice = egui::text::LayoutJob::default();
                                    notice.append(
                                        "PC NO LIMITE",
                                        0.0,
                                        egui::text::TextFormat {
                                            font_id: FontId::new(10.5, mono()),
                                            color: warn(),
                                            ..Default::default()
                                        },
                                    );
                                    notice.append(
                                        " — MINIATURAS EM QUALIDADE MENOR PARA MANTER O FOCO EM 1080P60",
                                        0.0,
                                        egui::text::TextFormat {
                                            font_id: FontId::new(11.0, semibold()),
                                            color: tx(),
                                            ..Default::default()
                                        },
                                    );
                                    ui.add(egui::Label::new(notice).wrap());
                                    let detail = match step {
                                        ModoLeveStep::Thumbnails360
                                            if miniatura_label == "—"
                                                || miniatura_label.is_empty() =>
                                        {
                                            "MINIATURAS DE TELA EM QUALIDADE REDUZIDA".to_string()
                                        }
                                        ModoLeveStep::Thumbnails360 => {
                                            format!("MINIATURAS DE TELA EM {miniatura_label}")
                                        }
                                        _ => "WEBCAMS DAS MINIATURAS PAUSADAS".to_string(),
                                    };
                                    ui.label(muted(detail.as_str(), 10.0).color(info()));
                                },
                            );
                        }
                    },
                );
            },
        );
    }

    fn persist_config(&self) {
        #[cfg(not(test))]
        self.cfg.save();
    }

    pub(super) fn sync_watch_volumes(&self) {
        let master = self.cfg.stream_volume.clamp(0.0, 1.0);
        for s in &self.watches {
            let v = if s.muted {
                0.0
            } else {
                (s.volume * master).clamp(0.0, 1.0)
            };
            s.watch.set_volume(v);
        }
    }

    pub(super) fn open_add_watch(&mut self) {
        if self
            .watches
            .iter()
            .any(|s| s.link == self.watch_link.trim())
        {
            self.watch_link.clear();
        }
        self.add_error = None;
        self.adding = true;
        self.adding_focus = true;
    }

    fn viewer_display_name(&self) -> String {
        match self.cfg.viewer_name.trim() {
            "" => "Amigo".to_string(),
            n => n.to_string(),
        }
    }

    /// Visible name of who transmits: own share label when watching ourselves,
    /// otherwise the generic owner label (presence carries no display name).
    fn owner_display(&self, link: &str) -> String {
        self.stream_name(link)
            .map(|n| n.to_uppercase())
            .unwrap_or_else(|| "QUEM TRANSMITE".to_string())
    }

    /// Opens a link delivered by OS activation or local IPC in the existing
    /// Watch flow. Keeps the configured viewer name flow: with a name it starts
    /// watching right away, without one it prefills the link field and waits.
    /// An invalid link only reports an error and leaves the current room,
    /// watches and prefilled link untouched.
    pub(super) fn open_activation_link(&mut self, ctx: &egui::Context, raw: &str) -> bool {
        let link = match crate::platform::activation_link(raw) {
            Ok(link) => link,
            Err(e) => {
                self.error = Some(e);
                self.set_window_visible(ctx, true);
                return false;
            }
        };
        self.nav = Intencao::Assistir;
        let has_name = !self.cfg.viewer_name.trim().is_empty();
        if !has_name && !self.watches.is_empty() {
            // Reuse the existing "Mais uma tela" flow when a watch is
            // already open. Open the dialog before prefilling: it clears
            // a field matching an open watch to avoid duplicates, and
            // that must not erase the invite that just arrived.
            self.open_add_watch();
        }
        self.watch_link = link;
        if has_name {
            self.start_watch(ctx);
        }
        self.set_window_visible(ctx, true);
        true
    }

    pub(super) fn start_watch(&mut self, ctx: &egui::Context) -> bool {
        self.decode_budget.enable_modo_leve_ladder();
        let link = self.watch_link.trim().to_string();
        let room_link = canonical_room_link(&link);
        let existing = self.watches.iter().position(|s| {
            s.link == link
                || (s.room_link == link && s.target.as_ref().is_some_and(|t| t.owner))
                || (room_link.is_some()
                    && Some(&s.room_link) == room_link.as_ref()
                    && s.target.is_none())
        });
        if let Some(i) = existing {
            if matches!(self.watches[i].watch.phase(), Phase::Ended { .. }) {
                self.reconnect_stream(ctx, i);
            } else {
                self.set_focus(i);
            }
            self.adding = false;
            self.add_error = None;
            self.error = None;
            return true;
        }
        // Internet invite: 2.1 opens directly and waits for the live presence
        // event. No signaling attempt starts while the room is offline;
        // `watch_aguardando` runs discovery and `sync_discovered` opens the
        // watch (2.2) once an origin announces Live. LAN has no presence and
        // still connects directly.
        if let Some(room_link) = room_link {
            self.reset_reception_for_new_room(ctx, &room_link);
            self.ensure_discovery(Some(room_link));
            self.adding = false;
            self.add_error = None;
            self.error = None;
            return true;
        }
        let name = self.viewer_display_name();
        self.persist_config();
        let before = self.watches.len();
        let c = ctx.clone();
        let initial_vol = self.effective_stream_vol(1.0, false);
        match Watch::start_with_budget(
            &link,
            &name,
            self.cfg.brokers.clone(),
            initial_vol,
            Arc::new(move || c.request_repaint()),
            None,
            self.decode_budget.clone(),
        ) {
            Ok(watch) => {
                let views = self.spare_views.pop().unwrap_or_default();
                for view in &views {
                    view.clear();
                }
                self.watches.push(Stream {
                    room_link: room_link.clone().unwrap_or_else(|| link.clone()),
                    link,
                    target: None,
                    watch,
                    views,
                    volume: 1.0,
                    muted: false,
                    focus_kind: TrackKind::Screen,
                    prev_kind: TrackKind::Screen,
                });
                self.adopt_default_watch_layout(before);
                self.ensure_discovery(room_link);
                self.set_focus(self.watches.len() - 1);
                self.adding = false;
                self.add_error = None;
                self.error = None;
                true
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if self.adding {
                    self.add_error = Some(msg);
                } else {
                    self.error = Some(msg);
                }
                false
            }
        }
    }

    /// Drops the previous room's reception when a new Internet invite names a
    /// different room: old watches close and their retained Live presence can
    /// never be offered for the new invite.
    fn reset_reception_for_new_room(&mut self, ctx: &egui::Context, link: &str) {
        let stale_watch = self.watches.iter().any(|s| {
            s.room_link != link && canonical_room_link(&s.room_link).as_deref() != Some(link)
        });
        let stale_discovery = self
            .discovery_link
            .as_deref()
            .is_some_and(|old| old != link);
        if stale_watch || stale_discovery {
            self.stop_all_watches(ctx);
        }
    }

    /// Makes sure room presence discovery (2.2) is running for the Internet
    /// link's room: live origins found there open as watches by
    /// `sync_discovered`. A different invite replaces the discovery instead of
    /// being ignored; a LAN link has no room to discover.
    fn ensure_discovery(&mut self, room_link: Option<String>) {
        let Some(link) = room_link else { return };
        if self.discovery.is_some() && self.discovery_link.as_deref() == Some(link.as_str()) {
            return;
        }
        let Some(crate::viewer::Link::Internet { token, .. }) =
            crate::viewer::parse_link(&link).ok()
        else {
            return;
        };
        if let Some(disc) = self.discovery.take() {
            disc.stop();
        }
        self.discovery_link = None;
        self.discovery = Some(crate::relay::OriginDiscovery::start(
            &self.cfg.brokers,
            &token,
        ));
        self.discovery_link = Some(link);
    }

    /// Multi-origin rooms open in the 9+3 Focus layout (focused stage,
    /// right rail and webcam PiP) as soon as a second origin enters.
    fn adopt_default_watch_layout(&mut self, previous_count: usize) {
        if previous_count < 2 && self.watches.len() >= 2 {
            self.watch_layout = WatchLayout::Focus;
        }
    }

    /// Opens one watch per newly-live discovered origin (2.2),
    /// grouped by transmitter: the owner once (even across epochs)
    /// and each joiner identity once, deduplicated across brokers
    /// by the registry. Discovered origins start muted (their Opus
    /// is manually enableable per screen; the manually opened
    /// owner watch keeps the default audible focus). Presence
    /// grants no media: each watch is a direct offer the origin
    /// may still refuse.
    fn sync_discovered(&mut self, ctx: &egui::Context) {
        self.decode_budget.enable_modo_leve_ladder();
        let Some(disc) = &self.discovery else { return };
        ctx.request_repaint_after(Duration::from_secs(2));
        let now = crate::platform::clock::now_secs();
        let live = disc.registry.lock().unwrap().live_origins(now);
        let Some(room_link) = self.discovery_link.clone() else {
            return;
        };
        let before = self.watches.len();
        let mut added_at: Vec<usize> = Vec::new();
        for origin in live {
            let already = self.watches.iter().any(|s| {
                match s.watch.target() {
                    Some(t) => {
                        t.owner == origin.owner && (t.owner || t.identity == origin.identity)
                    }
                    // A manually pasted owner link already watches the owner.
                    None => origin.owner,
                }
            });
            if already {
                continue;
            }
            let target = OriginTarget {
                identity: origin.identity.clone(),
                owner: origin.owner,
            };
            let muted = !self.watches.is_empty();
            let effective = self.effective_stream_vol(1.0, muted);
            let name = self.viewer_display_name();
            let c = ctx.clone();
            match Watch::start_with_budget(
                &room_link,
                &name,
                self.cfg.brokers.clone(),
                effective,
                Arc::new(move || c.request_repaint()),
                Some(target.clone()),
                self.decode_budget.clone(),
            ) {
                Ok(watch) => {
                    let views = self.spare_views.pop().unwrap_or_default();
                    for view in &views {
                        view.clear();
                    }
                    self.watches.push(Stream {
                        link: origin.key.clone(),
                        room_link: room_link.clone(),
                        target: Some(target),
                        watch,
                        views,
                        volume: 1.0,
                        muted,
                        focus_kind: TrackKind::Screen,
                        prev_kind: TrackKind::Screen,
                    });
                    added_at.push(self.watches.len() - 1);
                }
                Err(e) => self.error = Some(format!("{e:#}")),
            }
        }
        self.adopt_default_watch_layout(before);
        for idx in added_at {
            if idx == self.focus {
                self.sync_sender_focus();
            } else if let Some(s) = self.watches.get(idx) {
                // A fresh origin has no desired layers yet: entering
                // low on both tracks (stored pre-session and
                // re-offered on sink registration) keeps a discovered
                // webcam at the low 360p30 layer instead of the
                // sender's default high, without touching the
                // focused pair's current asks.
                s.watch.set_low_layer(TrackKind::Screen);
                s.watch.set_low_layer(TrackKind::Webcam);
            }
        }
    }

    /// Reconnects stream `i` in place, keeping its grid position and per-stream audio settings.
    fn reconnect_stream(&mut self, ctx: &egui::Context, i: usize) {
        self.decode_budget.enable_modo_leve_ladder();
        let Some((link, target, vol, muted)) = self
            .watches
            .get(i)
            .map(|s| (s.room_link.clone(), s.target.clone(), s.volume, s.muted))
        else {
            return;
        };
        let name = self.viewer_display_name();
        let c = ctx.clone();
        let effective = self.effective_stream_vol(vol, muted);
        match Watch::start_with_budget(
            &link,
            &name,
            self.cfg.brokers.clone(),
            effective,
            Arc::new(move || c.request_repaint()),
            target,
            self.decode_budget.clone(),
        ) {
            Ok(watch) => {
                if let Some(s) = self.watches.get_mut(i) {
                    // Replacing the watch drops the old one (its
                    // decode-budget accounts leave with it, R1);
                    // both track views drop their last frames.
                    s.watch = watch;
                    for view in &s.views {
                        view.clear();
                    }
                }
                self.error = None;
                // The fresh watch has no desired layers: re-enter
                // its asks — high stored when it is the focused
                // origin, low on both tracks otherwise (without
                // disturbing the focused pair's current asks).
                if i == self.focus {
                    self.sync_sender_focus();
                } else if let Some(s) = self.watches.get(i) {
                    s.watch.set_low_layer(TrackKind::Screen);
                    s.watch.set_low_layer(TrackKind::Webcam);
                }
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    /// Marks stream `i` as the focused stream without muting the other open screens.
    pub(super) fn set_focus(&mut self, i: usize) {
        // Capture the really-focused pair BEFORE the index moves:
        // the sync below can then only mute on a genuine entry
        // edge (including into an origin whose webcam-only
        // correction already landed while it was unfocused),
        // never on a redundant re-focus of the same pair.
        let prev_pair = self.focused_pair();
        self.set_focus_from(i, prev_pair);
    }

    /// `set_focus` with the focused pair captured before the move
    /// (by `close_stream`, where removal remaps indices before
    /// the focus index is rewritten).
    fn set_focus_from(&mut self, i: usize, prev_pair: Option<(String, TrackKind)>) {
        self.focus = i.min(self.watches.len().saturating_sub(1));
        self.sync_sender_focus();
        self.mute_others_on_webcam_only_entry(prev_pair);
    }

    /// Asks the focused origin's emphasized track for its high layer
    /// (2.2) when it is not already the desired one — explicit viewer
    /// intent on the sender, so no promotion proof is needed. The
    /// low layer keeps showing until the first high frame decodes.
    /// Every other track of every origin is asked for low (per
    /// track), deduplicated against its desired layer, so exactly
    /// the current origin/track pair is high: the previously
    /// focused origin drops from high instead of staying there.
    /// True when any origin's confirmed webcam-only state still
    /// awaits its effective-focus correction (R1): the async
    /// negotiation confirmation landed on the viewer thread while
    /// the UI still emphasizes the absent screen.
    fn webcam_only_correction_pending(&self) -> bool {
        self.watches.iter().any(|s| {
            webcam_only_focus_correction(
                s.focus_kind,
                s.watch.screen_absent(),
                s.watch.track_present(TrackKind::Webcam),
            )
            .is_some()
        })
    }

    /// Applies pending webcam-only corrections and re-syncs the
    /// sender asks (R1): called from the render loops so a
    /// confirmation arriving mid-session (single-origin player or
    /// one origin among many) asks high for the webcam on the next
    /// frame, with no PiP (there is no screen cell) and the
    /// entry-edge mute of the other origins.
    fn reconcile_webcam_only_focus(&mut self) {
        if self.webcam_only_correction_pending() {
            self.sync_sender_focus();
        }
    }

    fn sync_sender_focus(&mut self) {
        let Some(_) = self.watches.get(self.focus) else {
            return;
        };
        self.decode_budget.enable_modo_leve_ladder();
        // R1: correct an emphasized-but-absent screen to the webcam
        // BEFORE planning the asks, on every sync path (initial
        // focus, inherited emphasis on reconnect, focus moving by
        // close). Only a confirmed absence corrects — negotiation
        // still in flight (`screen_absent == false`) keeps the
        // screen emphasis untouched. When the correction lands on
        // the focused origin, this sync is the entry edge: the
        // other origins start muted (manually re-enableable).
        // Identity (budget key + kind) of the pair focused at
        // sync entry, before any correction below: the entry-edge
        // comparison for the mute, stable across a close-remap.
        let prev_pair = self.focused_pair();
        let mut corrected_focused = false;
        for (i, s) in self.watches.iter_mut().enumerate() {
            if let Some(kind) = webcam_only_focus_correction(
                s.focus_kind,
                s.watch.screen_absent(),
                s.watch.track_present(TrackKind::Webcam),
            ) {
                s.prev_kind = s.focus_kind;
                s.focus_kind = kind;
                if i == self.focus {
                    corrected_focused = true;
                }
            }
        }
        let focus_kind = self.watches[self.focus].focus_kind;
        // Plan FIRST, publish second: on the new-ask path the
        // budget key is never pre-published before `focus_track`
        // — that Watch operation swaps the key under the budget
        // lock together with the unpause and the click
        // measurement/sender ask, so no plan computed in the
        // window before the ask can apply to the new choice. The
        // deduped path declares the key alone (see
        // `budget_focus_publish`): it is explicit and independent
        // of the sender layers (its reduction lowers only the
        // effective layer, never this selection or the
        // preference), and it touches neither the restriction
        // nor the measurement — no click is invented.
        let desired: Vec<[Option<crate::media::encoder::Layer>; 2]> = self
            .watches
            .iter()
            .map(|s| {
                [
                    s.watch.desired_layer(TrackKind::Screen),
                    s.watch.desired_layer(TrackKind::Webcam),
                ]
            })
            .collect();
        let asks = sender_focus_plan(self.focus, focus_kind, &desired);
        if budget_focus_publish(&asks) == BudgetFocusPublish::KeyOnly {
            self.decode_budget.set_focus_key(Some(
                self.watches[self.focus].watch.budget_track_key(focus_kind),
            ));
        }
        for ask in asks {
            match ask {
                SenderFocusAsk::Focus(i, kind) => {
                    self.watches[i].watch.focus_track(kind);
                }
                SenderFocusAsk::Low(i, kind) => {
                    self.watches[i].watch.set_low_layer(kind);
                }
            }
        }
        if corrected_focused {
            self.mute_others_on_webcam_only_entry(prev_pair);
        }
    }

    /// The currently focused origin/track pair, if any, by
    /// identity: the origin's budget track key for its emphasized
    /// kind (unique per watch) plus that kind. Stable while grid
    /// indices remap around a close; a different origin taking
    /// the same index carries a different key.
    fn focused_pair(&self) -> Option<(String, TrackKind)> {
        self.watches
            .get(self.focus)
            .map(|s| (s.watch.budget_track_key(s.focus_kind), s.focus_kind))
    }

    /// Mutes the other origins on entry into a webcam-only focus
    /// (its origin has no screen track — no automatic PiP there):
    /// they start muted, each manually re-enableable from its cell.
    /// Edge-triggered on the focused pair, so a manual re-enable
    /// is never overridden by a later render or re-click.
    fn mute_others_on_webcam_only_entry(&mut self, prev_pair: Option<(String, TrackKind)>) {
        let Some(cur_pair) = self.focused_pair() else {
            return;
        };
        let Some(focused) = self.watches.get(self.focus) else {
            return;
        };
        if !webcam_only_mutes_others(prev_pair.as_ref(), &cur_pair, focused.watch.screen_absent()) {
            return;
        }
        for (j, o) in self.watches.iter_mut().enumerate() {
            if j != self.focus {
                o.muted = true;
            }
        }
        self.sync_watch_volumes();
    }

    fn solo_stream(&mut self, i: usize) {
        for (j, s) in self.watches.iter_mut().enumerate() {
            s.muted = j != i;
        }
        self.sync_watch_volumes();
    }

    fn unmute_all_streams(&mut self) {
        for s in &mut self.watches {
            s.muted = false;
        }
        self.sync_watch_volumes();
    }

    pub(super) fn focused(&self) -> Option<&Stream> {
        self.watches.get(self.focus)
    }

    pub(super) fn close_stream(&mut self, ctx: &egui::Context, i: usize) {
        if i >= self.watches.len() {
            return;
        }
        // The pair focused BEFORE removal, by identity: closing
        // the focused origin hands focus to its successor (a real
        // entry edge, even when the successor was already
        // webcam-corrected and lands on the same index), while
        // closing any other origin remaps indices but keeps the
        // same focused pair (no edge, manual unmute preserved).
        let prev_pair = self.focused_pair();
        let s = self.watches.remove(i);
        for view in &s.views {
            view.clear();
        }
        self.spare_views.push(s.views);
        let f = if self.focus > i {
            self.focus - 1
        } else {
            self.focus
        };
        self.set_focus_from(f, prev_pair);
        if self.watches.len() <= 1 {
            self.watch_layout = WatchLayout::Grid;
        }
        if self.watches.is_empty() {
            self.adding = false;
            self.add_error = None;
            self.decode_budget.clear_manual_override();
            if self.fullscreen {
                self.fullscreen = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            if self.pip {
                self.set_pip(ctx, false);
            }
        }
    }

    /// Leaves the focused stream; the next one takes its place.
    pub(super) fn stop_watch(&mut self, ctx: &egui::Context) {
        if self.focus < self.watches.len() {
            self.close_stream(ctx, self.focus);
        }
    }

    /// Leaves the reception entirely (SAIR/CANCELAR): closes every watch,
    /// stops room discovery, clears the prefilled link and returns home.
    pub(super) fn leave_watching(&mut self, ctx: &egui::Context) {
        self.stop_all_watches(ctx);
        self.watch_link.clear();
        self.watch_link.shrink_to_fit();
        self.nav = Intencao::Inicio;
    }

    /// Leaves EVERY watched stream (used when hiding to tray, quitting, or "Parar todas").
    pub(super) fn stop_all_watches(&mut self, ctx: &egui::Context) {
        self.decode_budget.clear_manual_override();
        if let Some(disc) = self.discovery.take() {
            disc.stop();
        }
        self.discovery_link = None;
        while !self.watches.is_empty() {
            let s = self.watches.remove(0);
            for view in &s.views {
                view.clear();
            }
            self.spare_views.push(s.views);
        }
        self.focus = 0;
        self.watch_layout = WatchLayout::Grid;
        self.adding = false;
        self.add_error = None;
        if self.fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if self.pip {
            self.set_pip(ctx, false);
        }
    }

    /// Label for a stream that is one of our own shares, if it is.
    pub(super) fn stream_name(&self, link: &str) -> Option<String> {
        // A discovered owner watch keys on the grouped owner slot.
        if link == crate::relay::OWNER_ORIGIN_KEY && !self.sessions.is_empty() {
            return Some("Sua tela 1".to_string());
        }
        for (k, s) in self.sessions.iter().enumerate() {
            if s.internet_link.as_deref() == Some(link) || s.lan_links.iter().any(|l| l == link) {
                return Some(format!("Sua tela {}", k + 1));
            }
        }
        None
    }

    /// Always-available display label for watched stream `idx`.
    pub(super) fn stream_label(&self, link: &str, idx: usize) -> String {
        self.stream_name(link)
            .unwrap_or_else(|| format!("Tela {}", idx + 1))
    }

    /// 2.1 AGUARDANDO: direct invite opened while nobody is live. Presence
    /// discovery runs here; a live event opens the watch and moves to 2.2.
    pub(super) fn watch_aguardando(&mut self, ui: &mut egui::Ui) {
        let Some(link) = canonical_room_link(&self.watch_link).or_else(|| {
            self.focused()
                .and_then(|s| canonical_room_link(&s.room_link))
        }) else {
            // No Internet invite yet: keep the link entry form fallback.
            self.watch_page(ui);
            return;
        };
        self.reset_reception_for_new_room(ui.ctx(), &link);
        self.ensure_discovery(Some(link.clone()));
        let before = self.watches.len();
        self.sync_discovered(ui.ctx());
        self.reconcile_webcam_only_focus();
        if self.watches.len() > before {
            // Presence just opened the first watch: render its 2.2 state now.
            self.watch_conectando(ui);
            return;
        }
        let room = canonical_room_id(&link);
        let now = crate::platform::clock::now_secs();
        let last = self.discovery.as_ref().and_then(|disc| {
            let origins = disc.registry.lock().unwrap().origins(now);
            last_live_from_origins(&origins, now)
        });
        let owner = self.owner_display(&link);
        let mut leave = false;
        let area = ui.available_rect_before_wrap();
        watch_backdrop(ui, area, info(), vec2(0.5, 0.42));
        let header = watch_header(ui, area, &room, WatchHeaderState::Waiting);
        let footer_rect = Rect::from_min_max(
            pos2(area.left() + 24.0, area.bottom() - 46.0),
            pos2(area.right() - 24.0, area.bottom() - 10.0),
        );
        let body = Rect::from_min_max(
            pos2(area.left() + 24.0, header.bottom() + 8.0),
            pos2(area.right() - 24.0, footer_rect.top() - 6.0),
        );
        let col_w = (body.width() - 32.0).clamp(280.0, 620.0);
        let col_rect = Rect::from_min_size(
            pos2(body.center().x - col_w * 0.5, body.top()),
            vec2(col_w, body.height().max(120.0)),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(col_rect)
                .layout(egui::Layout::top_down(egui::Align::Center)),
            |ui| {
                let top_pad = ((body.height() - 370.0) * 0.42).clamp(8.0, 96.0);
                ui.add_space(top_pad);
                let radar_side = (body.height() * 0.26).clamp(108.0, 148.0);
                let (radar_rect, _) =
                    ui.allocate_exact_size(vec2(radar_side, radar_side), Sense::hover());
                draw_radar(ui, radar_rect);
                ui.add_space(16.0);
                let title_size = if col_w < 480.0 { 26.0 } else { 34.0 };
                ui.add(
                    egui::Label::new(
                        dt(format!("{owner} AINDA NÃO ESTÁ AO VIVO"), title_size).color(tx()),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(muted(
                        "Pode deixar aberto — você entra sozinho quando começar.",
                        15.0,
                    ))
                    .wrap(),
                );
                ui.add_space(18.0);
                let card = hud_card(
                    ui,
                    surface(),
                    Stroke::new(BORDER_WIDTH, line()),
                    CHAMFER_LG,
                    Margin::symmetric(22, 16),
                    info(),
                    |ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.spacing_mut().item_spacing.y = 8.0;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let (dot_rect, _) =
                                    ui.allocate_exact_size(vec2(10.0, 18.0), Sense::hover());
                                let t = ui.input(|i| i.time) as f32;
                                let pulse = 0.5 + 0.5 * (t * 2.6).sin();
                                let alpha = (90.0 + 150.0 * pulse) as u8;
                                ui.painter().circle_filled(
                                    dot_rect.center(),
                                    2.8 + pulse,
                                    Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, alpha),
                                );
                                ui.label(rich("VERIFICANDO SALA AUTOMATICAMENTE", 12.0, tx()));
                            });
                            ui.add(
                                egui::Label::new(rich(
                                    &format!(
                                        "ÚLTIMA VEZ AO VIVO: {} · P2P DIRETO",
                                        format_last_live(now, last)
                                    ),
                                    11.5,
                                    mut_(),
                                ))
                                .wrap(),
                            );
                        });
                    },
                );
                let _ = card.response.on_hover_text(waiting_status_line(now, last));
                ui.ctx().request_repaint_after(Duration::from_millis(80));
            },
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(footer_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.label(rich(&format!("STANDBY P2P · {APP_VERSION}"), 11.0, dim()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ghost(ui, "SAIR", 30.0).clicked() {
                        leave = true;
                    }
                });
            },
        );
        if leave {
            self.leave_watching(ui.ctx());
        }
    }

    /// 2.2 CONECTANDO: real progress from signaling, ICE/DTLS and first frame.
    pub(super) fn watch_conectando(&mut self, ui: &mut egui::Ui) {
        self.sync_discovered(ui.ctx());
        self.reconcile_webcam_only_focus();
        if self.watches.len() >= 2 {
            self.player(ui);
            return;
        }
        let Some(s) = self.focused() else {
            self.watch_page(ui);
            return;
        };
        let phase = s.watch.phase();
        if matches!(phase, Phase::Live) {
            self.player(ui);
            return;
        }
        if matches!(phase, Phase::Ended { .. }) {
            self.watch_erro(ui);
            return;
        }
        let progress = s.watch.connection_progress();
        let status = s.watch.connection_status();
        let notice = connecting_notice(&status);
        let room = canonical_room_id(&s.room_link);
        let owner = self.owner_display(&s.room_link);
        let checklist = connection_checklist(progress);
        let percent = checklist.percent;
        let mut cancel = false;
        let mut retry = false;
        let area = ui.available_rect_before_wrap();
        watch_backdrop(ui, area, info(), vec2(0.5, 0.42));
        let header = watch_header(ui, area, &room, WatchHeaderState::Connecting);
        let footer_rect = Rect::from_min_max(
            pos2(area.left() + 24.0, area.bottom() - 78.0),
            pos2(area.right() - 24.0, area.bottom() - 8.0),
        );
        let body = Rect::from_min_max(
            pos2(area.left() + 24.0, header.bottom() + 8.0),
            pos2(area.right() - 24.0, footer_rect.top() - 6.0),
        );
        let col_w = (body.width() - 32.0).clamp(280.0, 640.0);
        let col_rect = Rect::from_min_size(
            pos2(body.center().x - col_w * 0.5, body.top()),
            vec2(col_w, body.height().max(200.0)),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(col_rect)
                .layout(egui::Layout::top_down(egui::Align::Center)),
            |ui| {
                let top_pad = ((body.height() - 400.0) * 0.34).clamp(8.0, 64.0);
                ui.add_space(top_pad);
                let _ = live_badge(ui, &format!("{owner} ESTÁ AO VIVO"));
                ui.add_space(10.0);
                let title_size = if col_w < 480.0 { 28.0 } else { 36.0 };
                ui.add(egui::Label::new(dt("ENTRANDO NA SALA", title_size).color(tx())).wrap());
                ui.add_space(16.0);
                let card = hud_card(
                    ui,
                    surface(),
                    Stroke::new(BORDER_WIDTH, line()),
                    CHAMFER_LG,
                    Margin::symmetric(24, 20),
                    info(),
                    |ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.spacing_mut().item_spacing.y = 10.0;
                            ui.horizontal(|ui| {
                                ui.label(rich("SINCRONIZANDO STREAM", 12.0, mut_()));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(rich(&format!("{percent}%"), 13.0, info()));
                                    },
                                );
                            });
                            chamfer_progress_bar(ui, percent as f32 / 100.0, info(), 14.0);
                            ui.add_space(2.0);
                            p2p_stepper(ui, checklist);
                        });
                    },
                );
                let _ = card.response;
                if let Some(notice) = &notice {
                    ui.add_space(10.0);
                    let _ = ChamferFrame::new(surface_2())
                        .stroke(Stroke::new(1.0, warn()))
                        .cut(CHAMFER_SM)
                        .margin(Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.label(rich(&notice.full_summary, 12.0, warn()));
                            if let Some(reason) = &notice.reason {
                                ui.add(egui::Label::new(muted(reason, 12.0)).wrap());
                            }
                            if notice.can_retry {
                                let resp = ghost(ui, retry_action_label(false), 32.0)
                                    .on_hover_text(RETRY_TOOLTIP);
                                if resp.clicked() {
                                    retry = true;
                                }
                            }
                        });
                }
            },
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(footer_rect)
                .layout(egui::Layout::top_down(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let _ = hud_pill(
                    ui,
                    &format!("{I_LOCK}  P2P DIRETO · CRIPTOGRAFADO (DTLS-SRTP)"),
                    mut_(),
                    Color32::from_rgba_unmultiplied(0x12, 0x12, 0x1E, 200),
                    line(),
                );
                if ghost(ui, "CANCELAR", 30.0).clicked() {
                    cancel = true;
                }
            },
        );
        if cancel {
            self.leave_watching(ui.ctx());
        } else if retry {
            if let Some(s) = self.focused() {
                s.watch.retry_now();
            }
            ui.ctx().request_repaint();
        }
    }

    /// 3.1 ERRO DE CONEXÃO: real diagnostic code, reason and manual retry.
    pub(super) fn watch_erro(&mut self, ui: &mut egui::Ui) {
        self.sync_discovered(ui.ctx());
        self.reconcile_webcam_only_focus();
        let Some(s) = self.focused() else {
            self.watch_page(ui);
            return;
        };
        let phase = s.watch.phase();
        let status = s.watch.connection_status();
        let notice = connecting_notice(&status);
        let room = canonical_room_id(&s.room_link);
        let (title, text) = match &phase {
            Phase::Ended { title, text } => (title.clone(), text.clone()),
            _ => ("Conexão encerrada".to_string(), String::new()),
        };
        let failure_kind = watch_failure_kind(&status, &title, &text);
        let failure_copy = watch_failure_copy(failure_kind);
        let signal_code = crate::viewer::signal_failure_code_for_text(&text);
        let code_line = if failure_kind == WatchFailureKind::Ice {
            error_code_text(&status)
                .or_else(|| signal_code.map(|code| format!("CÓDIGO: {code}")))
                .unwrap_or_else(|| "CÓDIGO: FALHA DE CONEXÃO".to_string())
        } else {
            signal_code
                .map(|code| format!("CÓDIGO: {code}"))
                .unwrap_or_else(|| "CÓDIGO: FALHA DE CONEXÃO".to_string())
        };
        let reason = if failure_kind == WatchFailureKind::Ice {
            notice
                .as_ref()
                .and_then(|n| n.reason.clone())
                .filter(|r| !r.is_empty())
                .or_else(|| (!text.is_empty()).then(|| text.clone()))
                .unwrap_or_else(|| "Tempo esgotado na conexão direta".to_string())
        } else if !text.is_empty() {
            text.clone()
        } else {
            "Falha antes de iniciar a conexão direta".to_string()
        };
        let mut retry = false;
        let mut leave = false;
        let area = ui.available_rect_before_wrap();
        watch_backdrop(ui, area, magenta(), vec2(0.5, 0.40));
        let header = watch_header(ui, area, &room, WatchHeaderState::Error);
        let footer_rect = Rect::from_min_max(
            pos2(area.left() + 24.0, area.bottom() - 44.0),
            pos2(area.right() - 24.0, area.bottom() - 8.0),
        );
        let body = Rect::from_min_max(
            pos2(area.left() + 24.0, header.bottom() + 8.0),
            pos2(area.right() - 24.0, footer_rect.top() - 6.0),
        );
        let col_w = (body.width() - 32.0).clamp(300.0, 620.0);
        let col_rect = Rect::from_min_size(
            pos2(body.center().x - col_w * 0.5, body.top()),
            vec2(col_w, body.height().max(220.0)),
        );
        let help_id = egui::Id::unique(("watch-erro-como-resolver", room.as_str()));
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(col_rect)
                .layout(egui::Layout::top_down(egui::Align::Center)),
            |ui| {
                let top_pad = ((body.height() - 470.0) * 0.32).clamp(4.0, 48.0);
                ui.add_space(top_pad);
                let card = hud_card(
                    ui,
                    surface(),
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(0xFF, 0x2E, 0x88, 153)),
                    CHAMFER_LG,
                    Margin::symmetric(24, 20),
                    magenta(),
                    |ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.y = 8.0;
                            let (icon_frame, _) =
                                ui.allocate_exact_size(vec2(60.0, 60.0), Sense::hover());
                            chamfer_panel(
                                ui.painter(),
                                icon_frame,
                                CHAMFER_MD,
                                Color32::from_rgba_unmultiplied(0xFF, 0x2E, 0x88, 36),
                                Stroke::new(
                                    1.0,
                                    Color32::from_rgba_unmultiplied(0xFF, 0x2E, 0x88, 185),
                                ),
                                false,
                                None,
                            );
                            ui.painter().text(
                                icon_frame.center(),
                                Align2::CENTER_CENTER,
                                gl("\u{E71B}").into_owned(),
                                FontId::new(28.0, icons()),
                                magenta(),
                            );
                            let slash = icon_frame.shrink(16.0);
                            ui.painter().line_segment(
                                [
                                    pos2(slash.left(), slash.bottom()),
                                    pos2(slash.right(), slash.top()),
                                ],
                                Stroke::new(2.0, magenta()),
                            );
                            let title_size = if col_w < 480.0 { 24.0 } else { 30.0 };
                            ui.add(
                                egui::Label::new(
                                    dt("NÃO DEU PARA CONECTAR", title_size).color(tx()),
                                )
                                .wrap(),
                            );
                            if !title.is_empty()
                                && title != "Não deu para conectar"
                                && title != "Conexão encerrada"
                            {
                                ui.add(egui::Label::new(sb(&title, 13.5).color(tx())).wrap());
                            }
                            ui.add(egui::Label::new(muted(failure_copy.summary, 13.5)).wrap());
                            ui.add_space(2.0);
                            let _ = ChamferFrame::new(bg())
                                .stroke(Stroke::new(BORDER_WIDTH, line()))
                                .cut(CHAMFER_SM)
                                .margin(Margin::symmetric(16, 12))
                                .show(ui, |ui| {
                                    ui.with_layout(
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.y = 8.0;
                                            ui.label(rich(&code_line, 11.0, magenta()));
                                            let col_gap = 12.0;
                                            let avail = ui.available_width().max(180.0);
                                            let usable = (avail - col_gap * 2.0).max(140.0);
                                            let widths =
                                                [usable * 0.27, usable * 0.45, usable * 0.28];
                                            let columns = [
                                                (
                                                    "PROTOCOLO",
                                                    failure_copy.protocol.to_string(),
                                                    tx(),
                                                ),
                                                ("FALHA", reason.clone(), magenta_tx()),
                                                ("SALA", room.clone(), info()),
                                            ];
                                            let mut col_rects = Vec::new();
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = col_gap;
                                                for ((label, value, color), width) in
                                                    columns.into_iter().zip(widths)
                                                {
                                                    let col = ui
                                                        .allocate_ui_with_layout(
                                                            vec2(width, 84.0),
                                                            egui::Layout::top_down(
                                                                egui::Align::Min,
                                                            ),
                                                            |ui| {
                                                                ui.spacing_mut().item_spacing.y =
                                                                    4.0;
                                                                ui.label(
                                                                    RichText::new(label)
                                                                        .font(FontId::new(
                                                                            10.0,
                                                                            mono(),
                                                                        ))
                                                                        .color(mut_()),
                                                                );
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(value)
                                                                            .size(11.5)
                                                                            .family(
                                                                                super::theme::body(
                                                                                ),
                                                                            )
                                                                            .color(color),
                                                                    )
                                                                    .wrap(),
                                                                );
                                                            },
                                                        )
                                                        .response
                                                        .rect;
                                                    col_rects.push(col);
                                                }
                                            });
                                            for pair in col_rects.windows(2) {
                                                let x = (pair[0].right() + pair[1].left()) * 0.5;
                                                ui.painter().vline(
                                                    x,
                                                    pair[0].top()..=pair[0].bottom(),
                                                    Stroke::new(
                                                        1.0,
                                                        Color32::from_rgba_unmultiplied(
                                                            0x2A, 0x2A, 0x3D, 160,
                                                        ),
                                                    ),
                                                );
                                            }
                                        },
                                    );
                                });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 12.0;
                                let slot_primary = 214.0;
                                let slot_info = 188.0;
                                let total = slot_primary + 12.0 + slot_info;
                                ui.add_space(((ui.available_width() - total) * 0.5).max(0.0));
                                let primary_rect = ui
                                    .allocate_ui_with_layout(
                                        vec2(slot_primary, 44.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            let resp = primary(ui, retry_action_label(false))
                                                .on_hover_text(RETRY_TOOLTIP);
                                            resp.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::Role::Button,
                                                    true,
                                                    retry_action_accessible_label(),
                                                )
                                            });
                                            if resp.clicked() {
                                                retry = true;
                                            }
                                        },
                                    )
                                    .response
                                    .rect;
                                let _ = primary_rect;
                                let _ = ui.allocate_ui_with_layout(
                                    vec2(slot_info, 44.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        if info_outline_button(ui, "COMO RESOLVER", 44.0).clicked()
                                        {
                                            let now_open = ui.ctx().data(|d| {
                                                d.get_temp::<bool>(help_id).unwrap_or(false)
                                            });
                                            ui.ctx()
                                                .data_mut(|d| d.insert_temp(help_id, !now_open));
                                        }
                                    },
                                );
                            });
                            let help_open = ui
                                .ctx()
                                .data(|d| d.get_temp::<bool>(help_id).unwrap_or(false));
                            if help_open {
                                let _ = ChamferFrame::new(surface_2())
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(0x22, 0xE1, 0xFF, 110),
                                    ))
                                    .cut(CHAMFER_SM)
                                    .margin(Margin::symmetric(14, 10))
                                    .show(ui, |ui| {
                                        ui.with_layout(
                                            egui::Layout::top_down(egui::Align::Min),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.y = 4.0;
                                                ui.label(rich("COMO RESOLVER", 10.5, info()));
                                                for line in failure_copy.guidance {
                                                    ui.add(
                                                        egui::Label::new(muted(line, 12.0)).wrap(),
                                                    );
                                                }
                                            },
                                        );
                                    });
                            }
                        });
                    },
                );
                let _ = card.response;
            },
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(footer_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.label(rich("DIAGNÓSTICO P2P · SEM SERVIDOR", 10.5, dim()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    if ghost(ui, "SAIR", 30.0).clicked() {
                        leave = true;
                    }
                    ui.label(rich(APP_VERSION, 10.5, dim()));
                });
            },
        );
        if retry {
            // The click can race an automatic attempt that just started
            // (connection already Trying while the phase snapshot was still
            // Ended). Re-read the current state before deciding: an active
            // attempt must never be replaced by a fresh reconnect.
            let current = self
                .focused()
                .map(|s| (s.watch.phase(), s.watch.connection_status()));
            if let Some((phase, status)) = current {
                if !matches!(phase, Phase::Ended { .. }) {
                    ui.ctx().request_repaint();
                } else if failure_can_retry(&status) {
                    if let Some(s) = self.focused() {
                        s.watch.retry_now();
                    }
                    ui.ctx().request_repaint();
                } else if matches!(status.state, ConnectionState::Trying { .. }) {
                    ui.ctx().request_repaint();
                } else {
                    self.reconnect_stream(ui.ctx(), self.focus);
                }
            }
        } else if leave {
            self.leave_watching(ui.ctx());
        }
    }

    pub(super) fn watch_assistindo(&mut self, ui: &mut egui::Ui) {
        self.player(ui);
    }

    pub(super) fn watch_page(&mut self, ui: &mut egui::Ui) {
        self.sync_discovered(ui.ctx());
        self.reconcile_webcam_only_focus();
        if self.watches.len() >= 2 {
            return; // multi-screen player takes the whole area (see ui())
        }
        let phase = self.focused().map(|s| s.watch.phase());
        if let Some(Phase::Live) = phase {
            return; // the player takes the whole area (see ui())
        }
        // One state capture supplies both the diagnostic and the retry delay,
        // so a deadline transition cannot pair values from two different reads.
        let connection = self.focused().map(|s| s.watch.connection_status());
        let connecting_notice = connection.as_ref().and_then(connecting_notice);
        // An empty "monitor" in the middle; the form (or the spinner) sits inside it.
        let area = ui.available_rect_before_wrap().shrink(24.0);
        let w = area.width().min(820.0);
        let h = (w * 9.0 / 16.0).min(area.height() - 56.0).max(320.0);
        let top = area.top() + ((area.height() - 56.0 - h) / 2.0).max(0.0);
        let mon = Rect::from_min_size(pos2(area.center().x - w / 2.0, top), vec2(w, h));
        screen(ui, mon, Stroke::new(1.0, line()));
        // Waiting/reconnecting after a drop: keep the last picture under the
        // spinner + Cancelar overlay instead of going black.
        if matches!(phase, Some(Phase::Connecting(_)))
            && let Some(s) = self.focused()
        {
            let st = s.watch.stats.lock().unwrap().clone();
            if st.w > 0 {
                let inner = mon.shrink(1.0);
                s.view_for(s.focus_kind).paint(
                    ui,
                    crate::video::fit(inner, st.w, st.h),
                    s.watch.track(s.focus_kind).frame.clone(),
                );
                ui.painter()
                    .rect_filled(inner, 6, Color32::from_black_alpha(110));
            }
        }
        let form_w = (w - 64.0).min(560.0);
        let connecting = matches!(phase, Some(Phase::Connecting(_)));
        let est = if connecting { 170.0 } else { 250.0 };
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
                        ui.add(egui::Spinner::new().size(34.0).color(acc()));
                        ui.add_space(6.0);
                        ui.label(dt(msg, 19.0));
                        if let Some(notice) = &connecting_notice {
                            ui.label(muted(&notice.full_summary, 12.5));
                            if let Some(reason) = &notice.reason {
                                ui.label(muted(reason, 12.5));
                            }
                            ui.add_space(4.0);
                            if notice.can_retry {
                                let retry = ghost(ui, retry_action_label(false), 32.0)
                                    .on_hover_text(RETRY_TOOLTIP);
                                retry.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::Role::Button,
                                        true,
                                        retry_action_accessible_label(),
                                    )
                                });
                                if retry.clicked()
                                    && let Some(s) = self.focused()
                                {
                                    s.watch.retry_now();
                                    ui.ctx().request_repaint();
                                }
                            }
                            ui.add_space(4.0);
                        }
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
                        .fill(live_bg())
                        .stroke(Stroke::new(1.0, live_line()))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(sb(title, 14.0).color(live_tx()));
                            ui.label(RichText::new(text).size(13.0).color(tx()));
                        });
                    ui.add_space(4.0);
                }
                ui.label(dt("Cole o link do seu amigo", 26.0));
                ui.add_space(-6.0);
                ui.label(muted("Cole o convite de quem está transmitindo.", 14.0));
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
                            .hint_text("instscreen://sala/…#t=…")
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
                    ui.label(muted("aparece para quem transmite", 12.5).color(dim()));
                });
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
                        (
                            "\u{E80A}",
                            "Várias telas juntas",
                            "grade lado a lado na mesma aba",
                        ),
                        (I_FULL, "Tela cheia", "F11 ou duplo clique"),
                    ],
                );
            },
        );
    }

    fn player_dock_extra_controls(
        &mut self,
        ui: &mut egui::Ui,
        dock_ids: &mut Vec<egui::Id>,
        dock_focused: &mut Option<egui::Id>,
    ) {
        let add = track_dock_control(ghost(ui, "MAIS UMA TELA", 30.0), dock_ids, dock_focused)
            .on_hover_text("Abrir outra tela para assistir");
        if add.clicked() {
            self.open_add_watch();
        }
        let mini = track_dock_control(ghost(ui, "MINI JANELA", 30.0), dock_ids, dock_focused)
            .on_hover_text("Alternar mini janela (PiP)");
        if mini.clicked() {
            let turn_on = !self.pip;
            self.set_pip(ui.ctx(), turn_on);
        }
        let stats = track_dock_control(ghost(ui, "ESTATÍSTICAS", 30.0), dock_ids, dock_focused)
            .on_hover_text("Mostrar ou ocultar estatísticas");
        if stats.clicked() {
            self.show_stats = !self.show_stats;
        }
    }

    /// Full-bleed video (single screen) or simultaneous multi-screen view (Grid / Focus),
    /// with per-screen audio/close controls and an auto-hiding transport bar.
    pub(super) fn player(&mut self, ui: &mut egui::Ui) {
        self.sync_discovered(ui.ctx());
        // R1: a negotiation confirmation that landed since the last
        // frame (webcam-only origin, initial or inherited screen
        // emphasis) corrects the effective focus before any cell
        // is laid out — in single-origin and multi-origin views.
        self.reconcile_webcam_only_focus();
        let count = self.watches.len();
        #[allow(deprecated)]
        let modo_leve_dismissed_id = egui::Id::new("watch-modo-leve-dismissed");
        if count == 0 {
            ui.ctx()
                .data_mut(|d| d.insert_temp(modo_leve_dismissed_id, false));
            return;
        }
        // Room cells (2.2): one screen cell per origin — hidden once
        // the origin demonstrably has no screen track — plus a
        // webcam cell for every origin actually producing one. A
        // legacy/screen-only origin contributes just its screen.
        let cells: Vec<(usize, TrackKind)> = if self.watches.len() == 1 {
            let s = &self.watches[0];
            match webcam_strip_plan(
                s.watch.screen_absent(),
                s.watch.track_present(TrackKind::Webcam),
            ) {
                WebcamStripPlan::Inset => vec![(0, TrackKind::Screen), (0, TrackKind::Webcam)],
                WebcamStripPlan::Fullscreen => vec![(0, TrackKind::Webcam)],
                WebcamStripPlan::None => {
                    if s.watch.screen_absent() {
                        vec![(0, s.focus_kind)]
                    } else {
                        vec![(0, TrackKind::Screen)]
                    }
                }
            }
        } else {
            self.watches
                .iter()
                .enumerate()
                .flat_map(|(i, s)| {
                    let mut v = Vec::new();
                    if !s.watch.screen_absent() {
                        v.push((i, TrackKind::Screen));
                    }
                    if s.watch.track_present(TrackKind::Webcam) {
                        v.push((i, TrackKind::Webcam));
                    }
                    if v.is_empty() {
                        v.push((i, s.focus_kind));
                    }
                    v
                })
                .collect()
        };
        let cell_count = cells.len();
        if self.focus >= count {
            self.focus = count - 1;
        }
        let full = ui.max_rect();
        let dock_clearance = dock_bottom_offset(full, count);
        let multi = count >= 2;
        let content_rect = if multi {
            paint_tactical_grid(ui.painter(), full);
            Rect::from_min_max(pos2(full.left(), full.top() + PLAYER_HEADER_H), full.max)
        } else {
            full
        };
        if multi && watch_player_header(ui, full) {
            self.open_settings(self.settings_tab);
        }
        let room_full = self.room_transmitter_count() >= crate::relay::MAX_TRANSMITTER_SLOTS;
        #[allow(deprecated)]
        let panel_id = egui::Id::new("watch-sound-quality-panel");
        let mut sound_quality_open = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(panel_id).unwrap_or(false));
        let mut transmit_also = false;

        let (moved, keyboard_activity, f11, esc) = ui.input(|i| {
            (
                i.pointer.delta() != Vec2::ZERO
                    || i.pointer.any_pressed()
                    || i.smooth_scroll_delta != Vec2::ZERO,
                i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::Key { pressed: true, .. })),
                i.key_pressed(egui::Key::F11),
                i.key_pressed(egui::Key::Escape),
            )
        });
        #[allow(deprecated)]
        let dock_ids_id = egui::Id::new("watch-dock-control-ids");
        #[allow(deprecated)]
        let dock_focus_id = egui::Id::new("watch-dock-focused");
        let focused_dock_now = ui.ctx().memory(|m| m.focused()).filter(|id| {
            ui.ctx().data(|d| {
                d.get_temp::<Vec<egui::Id>>(dock_ids_id)
                    .is_some_and(|ids| ids.contains(id))
            })
        });
        let prev_dock_focus = ui.ctx().data(|d| {
            d.get_temp::<Option<egui::Id>>(dock_focus_id)
                .unwrap_or(None)
        });
        if focused_dock_now != prev_dock_focus {
            ui.ctx()
                .data_mut(|d| d.insert_temp(dock_focus_id, focused_dock_now));
        }
        let dock_focus_entered = focused_dock_now.is_some() && focused_dock_now != prev_dock_focus;
        if moved || keyboard_activity || dock_focus_entered || self.adding {
            self.last_move = Instant::now();
        }
        let idle = self.last_move.elapsed();
        let show_ui = overlay_visible(idle) || self.adding;
        if show_ui {
            let remaining = OVERLAY_IDLE.saturating_sub(idle) + Duration::from_millis(60);
            ui.ctx()
                .request_repaint_after(remaining.max(Duration::from_millis(16)));
        }
        if !show_ui && self.fullscreen && !self.adding {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }

        let mut actions: Vec<StreamAction> = Vec::new();
        let mut dbl_fs = false;

        if self.watches.len() == 1 && cell_count >= 2 {
            // One origin sending screen + webcam: the emphasized
            // track fills the player and the other sits in a PiP
            // inset (webcam over its own screen). Clicking the PiP
            // swaps the emphasis — the previous focus is remembered
            // and one click on the emphasized webcam returns to it.
            let main_kind = if cells
                .iter()
                .any(|&(i, k)| i == 0 && k == self.watches[0].focus_kind)
            {
                self.watches[0].focus_kind
            } else {
                cells[0].1
            };
            let pip_kind = cells
                .iter()
                .find(|&&(i, k)| i == 0 && k != main_kind)
                .map(|&(_, k)| k)
                .unwrap_or(main_kind);
            let webcam_enlarged = main_kind == TrackKind::Webcam;
            self.stream_cell(
                ui,
                0,
                main_kind,
                full,
                show_ui,
                if webcam_enlarged {
                    CellMode::FocusMain
                } else {
                    CellMode::Single
                },
                &mut actions,
                &mut dbl_fs,
            );
            let (pip_rect, return_rect) = if webcam_enlarged {
                let (p, r) = focus_pip_return_rects(full, dock_clearance);
                (p, Some(r))
            } else {
                (pip_rect_over(full, dock_clearance), None)
            };
            self.stream_cell(
                ui,
                0,
                pip_kind,
                pip_rect,
                show_ui,
                CellMode::Pip,
                &mut actions,
                &mut dbl_fs,
            );
            if let Some(r) = return_rect {
                focus_return_button(ui, r, &mut actions, 0);
            }
        } else if cell_count == 1 {
            let (i, kind) = cells[0];
            self.stream_cell(
                ui,
                i,
                kind,
                full,
                show_ui,
                CellMode::Single,
                &mut actions,
                &mut dbl_fs,
            );
        } else if self.watch_layout == WatchLayout::Grid {
            let cells = &cells;
            const PAD: f32 = 8.0;
            const GAP: f32 = 8.0;
            let grid_area = content_rect.shrink(PAD);
            let plan = compute_grid(cell_count, grid_area.width(), grid_area.height(), GAP);
            if plan.scrollable {
                ui.scope_builder(egui::UiBuilder::new().max_rect(grid_area), |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("watch-grid-scroll")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            let inner_w = ui.available_width().max(120.0);
                            let inner_plan =
                                compute_grid(cell_count, inner_w, grid_area.height(), GAP);
                            let total_h = inner_plan.rows as f32 * inner_plan.cell_h
                                + (inner_plan.rows.saturating_sub(1)) as f32 * GAP
                                + 64.0;
                            let (content, _) =
                                ui.allocate_exact_size(vec2(inner_w, total_h), Sense::hover());
                            for (idx, &(i, kind)) in cells.iter().enumerate() {
                                let cell =
                                    grid_cell_rect(content, inner_plan, cell_count, idx, GAP);
                                if cell.bottom() < ui.clip_rect().top()
                                    || cell.top() > ui.clip_rect().bottom()
                                {
                                    continue;
                                }
                                self.stream_cell(
                                    ui,
                                    i,
                                    kind,
                                    cell,
                                    show_ui,
                                    CellMode::Grid,
                                    &mut actions,
                                    &mut dbl_fs,
                                );
                            }
                        });
                });
            } else {
                for (idx, &(i, kind)) in cells.iter().enumerate() {
                    let cell = grid_cell_rect(grid_area, plan, cell_count, idx, GAP);
                    self.stream_cell(
                        ui,
                        i,
                        kind,
                        cell,
                        show_ui,
                        CellMode::Grid,
                        &mut actions,
                        &mut dbl_fs,
                    );
                }
            }
        } else {
            // Focus mode: main is the focused origin's emphasized
            // cell; the strip holds every other cell (other origins
            // and this origin's non-emphasized track) — except that
            // an enlarged webcam puts its own origin's screen in
            // the automatic PiP inset instead of the strip.
            let layout = focus_layout_plan(&cells, self.focus, self.watches[self.focus].focus_kind)
                .unwrap_or(FocusLayoutPlan {
                    main: (self.focus, self.watches[self.focus].focus_kind),
                    pip: None,
                    strip: Vec::new(),
                });
            let main_cell = layout.main;
            let webcam_main = main_cell.1 == TrackKind::Webcam;
            let screen_pip = if webcam_main {
                None
            } else {
                layout
                    .strip
                    .iter()
                    .copied()
                    .find(|&(si, sk)| si == main_cell.0 && sk == TrackKind::Webcam)
            };
            if full.width() >= 760.0 {
                let strip_w = (full.width() * 0.22).clamp(184.0, 248.0);
                let main_rect = Rect::from_min_max(
                    content_rect.min,
                    pos2(full.right() - strip_w - 1.0, full.bottom()),
                );
                let strip_rect =
                    Rect::from_min_max(pos2(full.right() - strip_w, content_rect.top()), full.max);
                self.stream_cell(
                    ui,
                    main_cell.0,
                    main_cell.1,
                    main_rect,
                    show_ui,
                    CellMode::FocusMain,
                    &mut actions,
                    &mut dbl_fs,
                );
                if let Some((pi, pk)) = layout.pip {
                    if webcam_main {
                        let (pip_rect, ret_rect) =
                            focus_pip_return_rects(main_rect, dock_clearance);
                        self.stream_cell(
                            ui,
                            pi,
                            pk,
                            pip_rect,
                            show_ui,
                            CellMode::Pip,
                            &mut actions,
                            &mut dbl_fs,
                        );
                        focus_return_button(ui, ret_rect, &mut actions, pi);
                    } else {
                        self.stream_cell(
                            ui,
                            pi,
                            pk,
                            pip_rect_over(main_rect, dock_clearance),
                            show_ui,
                            CellMode::Pip,
                            &mut actions,
                            &mut dbl_fs,
                        );
                    }
                }
                if let Some((pi, pk)) = screen_pip {
                    self.stream_cell(
                        ui,
                        pi,
                        pk,
                        pip_rect_over(main_rect, dock_clearance),
                        show_ui,
                        CellMode::Pip,
                        &mut actions,
                        &mut dbl_fs,
                    );
                }
                if show_ui && count >= 2 {
                    paint_focus_hint(ui, main_rect);
                }
                ui.painter().rect_filled(strip_rect, 0, bg());
                ui.painter().vline(
                    strip_rect.left() - 0.5,
                    strip_rect.y_range(),
                    Stroke::new(1.0, line()),
                );
                let inner = strip_rect.shrink2(vec2(8.0, 8.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("watch-strip-v")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 8.0;
                            let tw = ui.available_width().max(120.0);
                            let screen_cells: Vec<_> = layout
                                .strip
                                .iter()
                                .copied()
                                .filter(|&cell| Some(cell) != screen_pip)
                                .filter(|(_, k)| *k == TrackKind::Screen)
                                .collect();
                            let webcam_cells: Vec<_> = layout
                                .strip
                                .iter()
                                .copied()
                                .filter(|&cell| Some(cell) != screen_pip)
                                .filter(|(_, k)| *k == TrackKind::Webcam)
                                .collect();
                            if webcam_main {
                                ui.label(muted(format!("TRANSMISSÕES · {count} ATIVAS"), 10.0));
                            } else {
                                ui.label(muted(
                                    format!("OUTRAS TELAS ({})", screen_cells.len()),
                                    10.0,
                                ));
                            }
                            let th = (tw * 9.0 / 16.0).max(76.0);
                            for &(i, kind) in &screen_cells {
                                let (tile_rect, _) =
                                    ui.allocate_exact_size(vec2(tw, th), Sense::hover());
                                self.stream_cell(
                                    ui,
                                    i,
                                    kind,
                                    tile_rect,
                                    show_ui,
                                    CellMode::Strip,
                                    &mut actions,
                                    &mut dbl_fs,
                                );
                            }
                            if !webcam_cells.is_empty() {
                                ui.add_space(2.0);
                                ui.label(muted("WEBCAMS · 360P30", 10.0).color(info()));
                                let gap = 6.0;
                                let w2 = ((tw - gap) * 0.5).max(64.0);
                                let h2 = (w2 * 0.75).max(48.0);
                                for chunk in webcam_cells.chunks(2) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = gap;
                                        for &(i, kind) in chunk {
                                            let (tile_rect, _) = ui
                                                .allocate_exact_size(vec2(w2, h2), Sense::hover());
                                            self.stream_cell(
                                                ui,
                                                i,
                                                kind,
                                                tile_rect,
                                                show_ui,
                                                CellMode::Strip,
                                                &mut actions,
                                                &mut dbl_fs,
                                            );
                                        }
                                    });
                                }
                            }
                            ui.add_space(60.0);
                        });
                });
            } else {
                let strip_h = 104.0;
                let strip_rect = Rect::from_min_max(
                    content_rect.min,
                    pos2(full.right(), content_rect.top() + strip_h),
                );
                let main_rect =
                    Rect::from_min_max(pos2(full.left(), strip_rect.bottom() + 1.0), full.max);
                ui.painter().rect_filled(strip_rect, 0, bg());
                ui.painter().hline(
                    strip_rect.x_range(),
                    strip_rect.bottom() + 0.5,
                    Stroke::new(1.0, line()),
                );
                let inner = strip_rect.shrink2(vec2(8.0, 6.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("watch-strip-h")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let th = inner.height().max(64.0);
                                let tw = (th * 16.0 / 9.0).clamp(116.0, 180.0);
                                for &(i, kind) in &layout.strip {
                                    if Some((i, kind)) == screen_pip {
                                        continue;
                                    }
                                    let (tile_rect, _) =
                                        ui.allocate_exact_size(vec2(tw, th), Sense::hover());
                                    self.stream_cell(
                                        ui,
                                        i,
                                        kind,
                                        tile_rect,
                                        show_ui,
                                        CellMode::Strip,
                                        &mut actions,
                                        &mut dbl_fs,
                                    );
                                }
                            });
                        });
                });
                self.stream_cell(
                    ui,
                    main_cell.0,
                    main_cell.1,
                    main_rect,
                    show_ui,
                    CellMode::FocusMain,
                    &mut actions,
                    &mut dbl_fs,
                );
                if let Some((pi, pk)) = layout.pip {
                    if webcam_main {
                        let (pip_rect, ret_rect) =
                            focus_pip_return_rects(main_rect, dock_clearance);
                        self.stream_cell(
                            ui,
                            pi,
                            pk,
                            pip_rect,
                            show_ui,
                            CellMode::Pip,
                            &mut actions,
                            &mut dbl_fs,
                        );
                        focus_return_button(ui, ret_rect, &mut actions, pi);
                    } else {
                        self.stream_cell(
                            ui,
                            pi,
                            pk,
                            pip_rect_over(main_rect, dock_clearance),
                            show_ui,
                            CellMode::Pip,
                            &mut actions,
                            &mut dbl_fs,
                        );
                    }
                }
                if let Some((pi, pk)) = screen_pip {
                    self.stream_cell(
                        ui,
                        pi,
                        pk,
                        pip_rect_over(main_rect, dock_clearance),
                        show_ui,
                        CellMode::Pip,
                        &mut actions,
                        &mut dbl_fs,
                    );
                }
                if show_ui && count >= 2 {
                    paint_focus_hint(ui, main_rect);
                }
            }
        }

        // Bottom: floating glass dock.
        let mut leave_all = false;
        let mut leave_one = false;
        let mut dock_ids: Vec<egui::Id> = Vec::new();
        let mut dock_focused: Option<egui::Id> = None;
        if show_ui {
            let dock_w = dock_width(full, count);
            let compact = dock_w < 1180.0;
            let dock_h = dock_height(full, count);
            let dock_rect = Rect::from_min_size(
                pos2(
                    full.center().x - dock_w * 0.5,
                    full.bottom() - dock_h - DOCK_BOTTOM_MARGIN,
                ),
                vec2(dock_w, dock_h),
            );
            chamfer_panel(
                ui.painter(),
                dock_rect,
                CHAMFER_MD,
                glass_hud_fill(),
                Stroke::new(1.0, line()),
                true,
                Some(PanelBrackets {
                    arm_len: 12.0,
                    thickness: 1.5,
                    color: info(),
                }),
            );
            let dock_inner = dock_rect.shrink2(vec2(14.0, 10.0));
            let focus_idx = self.focus.min(count.saturating_sub(1));
            let focus_webcam =
                count >= 2 && self.watches[focus_idx].focus_kind == TrackKind::Webcam;
            let focus_muted = self.watches[focus_idx].muted;
            let focus_volume = self.watches[focus_idx].volume;
            let focus_label = self
                .stream_label(&self.watches[focus_idx].link, focus_idx)
                .to_uppercase();
            let focus_pct =
                (self.effective_stream_vol(focus_volume, focus_muted) * 100.0).round() as u32;
            let all_muted = self.cfg.stream_volume == 0.0 || self.watches.iter().all(|s| s.muted);
            let slider_w = if compact {
                120.0
            } else if count == 1 {
                160.0
            } else {
                150.0
            };
            let mut render_dock = |b: &mut egui::Ui, transport: bool| {
                if !transport {
                    let fs_text = if self.fullscreen {
                        "\u{E73F}  SAIR DA TELA CHEIA"
                    } else {
                        "\u{E740}  TELA CHEIA"
                    };
                    if track_dock_control(ghost(b, fs_text, 34.0), &mut dock_ids, &mut dock_focused)
                        .on_hover_text("Tela cheia (F11)")
                        .clicked()
                    {
                        if self.pip {
                            self.set_pip(b.ctx(), false);
                        }
                        self.fullscreen = !self.fullscreen;
                        b.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                    }
                    let sair_hint = if count == 1 {
                        "Parar de assistir"
                    } else {
                        "Parar de assistir todas as telas"
                    };
                    if track_dock_control(danger(b, "SAIR", 34.0), &mut dock_ids, &mut dock_focused)
                        .on_hover_text(sair_hint)
                        .clicked()
                    {
                        if count == 1 {
                            leave_one = true;
                        } else {
                            leave_all = true;
                        }
                    }
                    self.player_dock_extra_controls(b, &mut dock_ids, &mut dock_focused);
                    if count == 1 {
                        b.label(muted("some em 3 s", 10.0));
                    }
                    return;
                }
                if count == 1 {
                    let glyph = if all_muted { "\u{E74F}" } else { "\u{E767}" };
                    let glyph_color = if all_muted { live_tx() } else { tx() };
                    let mute_resp = track_dock_control(
                        b.add(
                            egui::Button::new(icon(glyph, 16.0, glyph_color))
                                .frame(false)
                                .min_size(vec2(24.0, 28.0)),
                        )
                        .on_hover_text(if all_muted {
                            "Ativar som"
                        } else {
                            "Mutar"
                        }),
                        &mut dock_ids,
                        &mut dock_focused,
                    );
                    if mute_resp.clicked() {
                        if all_muted {
                            if self.cfg.stream_volume == 0.0 {
                                self.cfg.stream_volume = 0.8;
                                self.persist_config();
                            }
                            self.unmute_all_streams();
                        } else {
                            for s in &mut self.watches {
                                s.muted = true;
                            }
                            self.sync_watch_volumes();
                        }
                    }
                    let mut vol = self.cfg.stream_volume * 100.0;
                    let slider_resp = track_dock_control(
                        b.allocate_ui_with_layout(
                            vec2(slider_w, 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| neon_slider(ui, &mut vol, 0.0..=100.0, acc(), true),
                        )
                        .inner,
                        &mut dock_ids,
                        &mut dock_focused,
                    );
                    if slider_resp.changed() {
                        self.cfg.stream_volume = vol / 100.0;
                        self.sync_watch_volumes();
                    }
                    if slider_resp.drag_stopped() {
                        self.persist_config();
                    }
                    let _ = slider_resp.on_hover_text("Volume da transmissão");
                    b.label(muted(format!("{focus_pct}%"), 11.0).color(acc()));
                    if track_dock_control(
                        ghost(b, "SOM E QUALIDADE", 34.0),
                        &mut dock_ids,
                        &mut dock_focused,
                    )
                    .on_hover_text("Abrir som e qualidade")
                    .clicked()
                    {
                        sound_quality_open = !sound_quality_open;
                    }
                } else if focus_webcam {
                    b.label(
                        muted(format!("ÁUDIO · {focus_label} · {focus_pct}%"), 11.5).color(tx()),
                    );
                    if track_dock_control(
                        ghost(b, "SOM & QUALIDADE", 34.0),
                        &mut dock_ids,
                        &mut dock_focused,
                    )
                    .on_hover_text("Abrir som e qualidade")
                    .clicked()
                    {
                        sound_quality_open = !sound_quality_open;
                    }
                    let tip = if room_full {
                        "Sala cheia: 4 pessoas já estão transmitindo"
                    } else {
                        "Abrir a escolha de tela para transmitir também"
                    };
                    let btn = track_dock_control(
                        b.add_enabled_ui(!room_full, |ui| ghost(ui, "TRANSMITIR TAMBÉM", 34.0))
                            .inner,
                        &mut dock_ids,
                        &mut dock_focused,
                    )
                    .on_hover_text(tip);
                    if btn.clicked() && !room_full {
                        transmit_also = true;
                    }
                    if room_full {
                        b.label(muted("SALA CHEIA", 10.0).color(warn()));
                    }
                } else {
                    let mut vol = self.cfg.stream_volume * 100.0;
                    let slider_resp = track_dock_control(
                        b.allocate_ui_with_layout(
                            vec2(slider_w, 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| neon_slider(ui, &mut vol, 0.0..=100.0, acc(), true),
                        )
                        .inner,
                        &mut dock_ids,
                        &mut dock_focused,
                    );
                    if slider_resp.changed() {
                        self.cfg.stream_volume = vol / 100.0;
                        self.sync_watch_volumes();
                    }
                    if slider_resp.drag_stopped() {
                        self.persist_config();
                    }
                    let _ = slider_resp.on_hover_text("Volume geral das telas");
                    b.label(muted(format!("{focus_pct}%"), 11.0).color(acc()));
                    if track_dock_control(
                        ghost(b, "SOM & QUALIDADE", 34.0),
                        &mut dock_ids,
                        &mut dock_focused,
                    )
                    .on_hover_text("Abrir som e qualidade")
                    .clicked()
                    {
                        sound_quality_open = !sound_quality_open;
                    }
                    let tip = if room_full {
                        "Sala cheia: 4 pessoas já estão transmitindo"
                    } else {
                        "Abrir a escolha de tela para transmitir também"
                    };
                    let btn = track_dock_control(
                        b.add_enabled_ui(!room_full, |ui| ghost(ui, "TRANSMITIR TAMBÉM", 34.0))
                            .inner,
                        &mut dock_ids,
                        &mut dock_focused,
                    )
                    .on_hover_text(tip);
                    if btn.clicked() && !room_full {
                        transmit_also = true;
                    }
                    if room_full {
                        b.label(muted("SALA CHEIA", 10.0).color(warn()));
                    }
                }
            };
            if compact {
                let row_h = 34.0;
                let row_gap = 8.0;
                let transport_rect =
                    Rect::from_min_size(dock_inner.min, vec2(dock_inner.width(), row_h));
                let actions_rect = Rect::from_min_size(
                    pos2(dock_inner.left(), dock_inner.top() + row_h + row_gap),
                    vec2(dock_inner.width(), row_h),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(transport_rect), |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("watch-dock-transport-row")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            ui.horizontal(|b| {
                                b.spacing_mut().item_spacing.x = 6.0;
                                render_dock(b, true);
                            });
                        });
                });
                ui.scope_builder(egui::UiBuilder::new().max_rect(actions_rect), |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("watch-dock-actions-row")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            ui.horizontal(|b| {
                                b.spacing_mut().item_spacing.x = 6.0;
                                render_dock(b, false);
                            });
                        });
                });
            } else {
                let mut b = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(dock_inner)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                b.spacing_mut().item_spacing.x = 8.0;
                render_dock(&mut b, true);
                render_dock(&mut b, false);
            }
        }

        if show_ui {
            ui.ctx().data_mut(|d| {
                d.insert_temp(dock_ids_id, dock_ids);
                d.insert_temp(dock_focus_id, dock_focused);
            });
        }
        if sound_quality_open {
            let mut close = false;
            self.sound_quality_panel(ui, full, &mut actions, &mut close);
            if close {
                sound_quality_open = false;
            }
        }
        let confirmed_screen_reduction = self.focused().is_some_and(|s| {
            let kind = s.focus_kind;
            let st = s.watch.track(kind).stats.lock().unwrap().clone();
            let delivered_layer = s.watch.delivered_layer(kind);
            focused_screen_reduction_confirmed(kind, &st, delivered_layer)
        });
        let modo_leve_step = self.decode_budget.modo_leve_step();
        if modo_leve_step == ModoLeveStep::Normal {
            ui.ctx()
                .data_mut(|d| d.insert_temp(modo_leve_dismissed_id, false));
        }
        let modo_leve_dismissed = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(modo_leve_dismissed_id).unwrap_or(false));
        if modo_leve_step == ModoLeveStep::FocusReduced
            && !self.decode_budget.manual_override_active()
            && !modo_leve_dismissed
            && confirmed_screen_reduction
            && modo_leve_card(ui, full, &mut actions)
        {
            ui.ctx()
                .data_mut(|d| d.insert_temp(modo_leve_dismissed_id, true));
        }
        ui.ctx()
            .data_mut(|d| d.insert_temp(panel_id, sound_quality_open));

        self.apply_stream_actions(ui.ctx(), actions);
        if transmit_also {
            self.escolher();
        }

        if esc && self.adding {
            self.adding = false;
            self.add_error = None;
        } else if dbl_fs || f11 || (esc && self.fullscreen) {
            if self.pip {
                self.set_pip(ui.ctx(), false);
            }
            self.fullscreen = if esc { false } else { !self.fullscreen };
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }
        if leave_all {
            self.persist_config();
            self.leave_watching(ui.ctx());
        } else if leave_one {
            self.persist_config();
            if count == 1 {
                self.leave_watching(ui.ctx());
            } else {
                self.stop_watch(ui.ctx());
            }
        }
    }

    fn apply_stream_actions(&mut self, ctx: &egui::Context, actions: Vec<StreamAction>) {
        // Apply close/reconnect at most once per frame to keep indices valid.
        let mut close_idx: Option<usize> = None;
        let mut reconnect_idx: Option<usize> = None;
        for a in actions {
            match a {
                StreamAction::FocusTrack(i, kind) => {
                    let prev_pair = self.focused_pair();
                    let Some(s) = self.watches.get_mut(i) else {
                        continue;
                    };
                    if s.focus_kind != kind {
                        s.prev_kind = s.focus_kind;
                        s.focus_kind = kind;
                    }
                    self.focus = i;
                    // Update-then-sync: the sync asks high only for
                    // the clicked track (starting that track's
                    // measurement) — never for the intermediate track
                    // it replaces, which the same sync drops to low.
                    self.sync_sender_focus();
                    // An isolated webcam has no Opus of its own: on
                    // entry into its focus the other origins' audio
                    // starts muted (each can be re-enabled manually).
                    self.mute_others_on_webcam_only_entry(prev_pair);
                }
                StreamAction::ToggleFocusLayout(i, kind) => {
                    // R1: the clicked CELL's track is emphasized
                    // before the single sender sync — never the
                    // origin's previous emphasis (the intermediate
                    // ask the old origin-only action sent). A webcam
                    // cell therefore asks high for the webcam at
                    // once: with its own screen it lands in Focus
                    // as main + automatic PiP; isolated, it fills
                    // Focus alone (no PiP) and mutes the others on
                    // entry.
                    let prev_pair = self.focused_pair();
                    let Some(s) = self.watches.get_mut(i) else {
                        continue;
                    };
                    if s.focus_kind != kind {
                        s.prev_kind = s.focus_kind;
                        s.focus_kind = kind;
                    }
                    self.focus = i;
                    self.watch_layout = if self.watch_layout == WatchLayout::Grid {
                        WatchLayout::Focus
                    } else {
                        WatchLayout::Grid
                    };
                    self.sync_sender_focus();
                    self.mute_others_on_webcam_only_entry(prev_pair);
                }
                StreamAction::SetGrid => self.watch_layout = WatchLayout::Grid,
                StreamAction::ToggleMute(i) => {
                    if let Some(s) = self.watches.get_mut(i) {
                        s.muted = !s.muted;
                    }
                    self.sync_watch_volumes();
                }
                StreamAction::SetVolume(i, v) => {
                    if let Some(s) = self.watches.get_mut(i) {
                        s.volume = v.clamp(0.0, 1.0);
                        if s.volume > 0.0 && s.muted {
                            s.muted = false;
                        }
                    }
                    self.sync_watch_volumes();
                }
                StreamAction::Solo(i) => self.solo_stream(i),
                StreamAction::UnmuteAll => self.unmute_all_streams(),
                StreamAction::ManualOverride1080 => {
                    self.decode_budget.engage_manual_override();
                    if let Some(s) = self.watches.get(self.focus) {
                        s.watch.focus_track(s.focus_kind);
                    }
                }
                StreamAction::Reconnect(i) => reconnect_idx = Some(i),
                StreamAction::ManualRetry(i) => {
                    if let Some(s) = self.watches.get(i) {
                        s.watch.retry_now();
                    }
                    ctx.request_repaint();
                }
                StreamAction::Close(i) => close_idx = Some(i),
            }
        }
        if let Some(i) = close_idx {
            self.close_stream(ctx, i);
        } else if let Some(i) = reconnect_idx {
            self.reconnect_stream(ctx, i);
        }
    }

    /// Renders one cell (an origin's screen or webcam track) inside
    /// `rect` (used by Single, Grid, FocusMain, and Strip).
    #[allow(clippy::too_many_arguments)]
    fn stream_cell(
        &self,
        ui: &mut egui::Ui,
        i: usize,
        kind: TrackKind,
        rect: Rect,
        show_ui: bool,
        mode: CellMode,
        actions: &mut Vec<StreamAction>,
        dbl_fs: &mut bool,
    ) {
        let Some(s) = self.watches.get(i) else {
            return;
        };
        let count = self.watches.len();
        let phase = s.watch.phase();
        // Diagnostic and retry delay come from the same state capture.
        let connection = s.watch.connection_status();
        let connecting_notice = connecting_notice(&connection);
        // Per-track stats, with the aggregate route/latency/budget
        // fields the watch mirrors onto its aggregate snapshot.
        let agg = s.watch.stats.lock().unwrap().clone();
        let mut st = s.watch.track(kind).stats.lock().unwrap().clone();
        st.route = agg.route.clone();
        st.rtt_ms = agg.rtt_ms;
        st.entry_latency = agg.entry_latency;
        st.resume_latency = agg.resume_latency;
        st.decode_budget_level = agg.decode_budget_level.clone();
        st.decode_total_ms_per_sec = agg.decode_total_ms_per_sec;
        let track_paused = s.watch.track(kind).paused();
        let (focus_immediate, focus_limited) = s.watch.focus_latencies(kind);
        let focus_wait_label = match s.watch.focus_pending_wait(kind) {
            Some(Some(crate::stats::FocusWait::Immediate)) => "imediato",
            Some(Some(crate::stats::FocusWait::Limited)) => "limitador",
            Some(None) => "a confirmar",
            None => "—",
        };
        let label = self.stream_label(&s.link, i);
        let label = if kind == TrackKind::Webcam {
            format!("{label} · webcam")
        } else {
            label
        };
        let is_muted = s.muted;
        let vol = s.volume;
        // R1: paint through THIS track's own view (independent GL
        // textures/state per origin/track pair).
        let view = s.view_for(kind).clone();
        let frame_slot = s.watch.track(kind).frame.clone();
        let any_muted = self.watches.iter().any(|w| w.muted);

        let framed = matches!(mode, CellMode::Grid | CellMode::Strip | CellMode::Pip);
        let rounding = if framed { 6 } else { 0 };
        ui.painter().rect_filled(
            rect,
            rounding,
            if framed { screen_bg() } else { Color32::BLACK },
        );

        // Base click/double-click & context menu sensor FIRST so overlay controls on top take priority.
        let resp = ui.interact(
            rect,
            ui.scope_id()
                .with(cell_interaction_id(&s.link, i, kind, mode)),
            Sense::click(),
        );
        let hovered = ui.rect_contains_pointer(rect);

        if phase == Phase::Live || keeps_last_frame(&phase, st.w) {
            let inner = if framed { rect.shrink(1.0) } else { rect };
            view.paint(ui, crate::video::fit(inner, st.w, st.h), frame_slot);
            if phase != Phase::Live {
                ui.painter()
                    .rect_filled(inner, rounding, Color32::from_black_alpha(90));
            }
        }

        // State overlays (connecting, ended, waiting for first frame, GL error).
        match &phase {
            Phase::Connecting(msg) => {
                let compact =
                    matches!(mode, CellMode::Strip | CellMode::Pip) || rect.height() < 160.0;
                if keeps_last_frame(&phase, st.w)
                    && !compact
                    && rect.width() >= 420.0
                    && rect.height() >= 240.0
                {
                    // Transient loss after a delivered frame: keep the last
                    // picture visible and float the reconnect state beside it.
                    let has_retry = connecting_notice.as_ref().is_some_and(|n| n.can_retry);
                    let card_w = 300.0f32.min(rect.width() - 32.0);
                    let card_h = if has_retry { 214.0 } else { 166.0 };
                    let card = Rect::from_min_size(
                        pos2(
                            rect.left() + 24.0,
                            (rect.bottom() - card_h - 84.0).max(rect.top() + 24.0),
                        ),
                        vec2(card_w, card_h),
                    );
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(card)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                        |ui| {
                            let _ = hud_card(
                                ui,
                                glass_hud_fill(),
                                Stroke::new(1.0, info().gamma_multiply(0.7)),
                                CHAMFER_MD,
                                Margin::symmetric(16, 14),
                                info(),
                                |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    ui.label(dt("ESTADO: RECONECTANDO", 15.0).color(info()));
                                    ui.label(muted("tentando de novo sozinho", 11.0));
                                    ui.add(
                                        egui::Label::new(RichText::new(msg).size(12.5).color(tx()))
                                            .wrap(),
                                    );
                                    if let Some(notice) = &connecting_notice {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&notice.full_summary)
                                                    .size(11.0)
                                                    .color(mut_()),
                                            )
                                            .wrap(),
                                        );
                                        if notice.can_retry {
                                            let retry = ghost(ui, retry_action_label(false), 32.0)
                                                .on_hover_text(RETRY_TOOLTIP);
                                            retry.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::Role::Button,
                                                    true,
                                                    retry_action_accessible_label(),
                                                )
                                            });
                                            if retry.clicked() {
                                                actions.push(StreamAction::ManualRetry(i));
                                            }
                                        }
                                    }
                                },
                            );
                        },
                    );
                } else if compact {
                    let has_notice = connecting_notice.is_some();
                    let can_retry = connecting_notice.as_ref().is_some_and(|n| n.can_retry);
                    let layout = compact_connecting_layout(rect, has_notice, can_retry);
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                        ui.put(
                            layout.spinner,
                            egui::Spinner::new().size(COMPACT_SPINNER).color(acc()),
                        );
                        ui.put(
                            layout.message,
                            egui::Label::new(RichText::new(msg).size(11.5).color(tx())).truncate(),
                        );
                        if let Some(notice) = &connecting_notice {
                            let tooltip = connecting_tooltip(notice);
                            let summary_rect =
                                layout.summary.expect("summary rect in compact layout");
                            let summary = ui
                                .put(
                                    summary_rect,
                                    egui::Label::new(
                                        RichText::new(&notice.compact_summary)
                                            .size(10.5)
                                            .color(tx()),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(tooltip.clone());
                            summary.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Label, true, tooltip.clone())
                            });
                            if let Some(retry_rect) = layout.retry
                                && compact_retry_button(ui, retry_rect).clicked()
                            {
                                actions.push(StreamAction::ManualRetry(i));
                            }
                        }
                    });
                } else {
                    let inner = rect.shrink(18.0);
                    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                        ui.vertical_centered(|ui| {
                            let pad = ((inner.height() - 80.0) * 0.5).max(4.0);
                            ui.add_space(pad);
                            ui.add(egui::Spinner::new().size(28.0).color(acc()));
                            ui.add_space(4.0);
                            ui.add(
                                egui::Label::new(RichText::new(msg).size(13.5).color(tx()))
                                    .truncate(),
                            );
                            if let Some(notice) = &connecting_notice {
                                ui.add_space(2.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&notice.full_summary).size(11.5).color(tx()),
                                    )
                                    .truncate(),
                                );
                                if let Some(reason) = &notice.reason {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(reason).size(11.0).color(mut_()),
                                        )
                                        .wrap(),
                                    );
                                }
                                if notice.can_retry {
                                    let retry = ghost(ui, retry_action_label(false), 28.0)
                                        .on_hover_text(RETRY_TOOLTIP);
                                    retry.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::Role::Button,
                                            true,
                                            retry_action_accessible_label(),
                                        )
                                    });
                                    if retry.clicked() {
                                        actions.push(StreamAction::ManualRetry(i));
                                    }
                                }
                            }
                            ui.add_space(8.0);
                            if ghost(ui, "Cancelar", 30.0).clicked() {
                                actions.push(StreamAction::Close(i));
                            }
                        });
                    });
                }
            }
            Phase::Ended { title, text } => {
                let compact =
                    matches!(mode, CellMode::Strip | CellMode::Pip) || rect.height() < 165.0;
                let inner = rect.shrink(if compact { 8.0 } else { 18.0 });
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                    ui.vertical_centered(|ui| {
                        let est = if compact { 54.0 } else { 116.0 };
                        ui.add_space(((inner.height() - est) * 0.5).max(4.0));
                        ui.add(
                            egui::Label::new(
                                sb(title, if compact { 12.0 } else { 14.5 }).color(live_tx()),
                            )
                            .truncate(),
                        );
                        if !compact && rect.width() >= 240.0 {
                            ui.add_space(2.0);
                            ui.add(
                                egui::Label::new(RichText::new(text).size(12.0).color(mut_()))
                                    .wrap(),
                            );
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let bw = if compact { 116.0 } else { 210.0 };
                            ui.add_space(((ui.available_width() - bw) * 0.5).max(0.0));
                            if ghost(
                                ui,
                                if compact {
                                    "\u{E72C}"
                                } else {
                                    "\u{E72C}  Tentar de novo"
                                },
                                28.0,
                            )
                            .on_hover_text("Reconectar a esta tela")
                            .clicked()
                            {
                                actions.push(StreamAction::Reconnect(i));
                            }
                            if danger(ui, if compact { "\u{E711}" } else { "Fechar" }, 28.0)
                                .on_hover_text("Fechar esta tela")
                                .clicked()
                            {
                                actions.push(StreamAction::Close(i));
                            }
                        });
                    });
                });
            }
            Phase::Live => {
                if let Some(e) = view.error() {
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        e,
                        FontId::proportional(13.5),
                        warn(),
                    );
                } else if st.w == 0 {
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        "Esperando o primeiro quadro…",
                        FontId::proportional(if matches!(mode, CellMode::Strip | CellMode::Pip) {
                            11.5
                        } else {
                            14.0
                        }),
                        mut_(),
                    );
                }
            }
        }

        // Per-mode chrome overlays.
        match mode {
            CellMode::Single | CellMode::FocusMain => {
                paint_edge_vignette(ui.painter(), rect);
                if mode == CellMode::FocusMain {
                    let bracket_color = if kind == TrackKind::Webcam {
                        info()
                    } else {
                        acc()
                    };
                    paint_hud_brackets(ui.painter(), rect.shrink(2.0), 22.0, 2.0, bracket_color);
                }
                let mut top = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect.shrink(14.0))
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                let live_or_recovered = phase == Phase::Live || keeps_last_frame(&phase, st.w);
                if live_or_recovered || show_ui || self.show_stats || is_muted {
                    let owner = self.owner_display(&s.link);
                    let base_label = self.stream_label(&s.link, i);
                    top.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if live_or_recovered {
                            match (mode, kind) {
                                (CellMode::Single, _) => {
                                    let _ = glass_pill(
                                        ui,
                                        &format!("AO VIVO · {owner}"),
                                        tx(),
                                        Some(live()),
                                        live_line(),
                                    );
                                }
                                (CellMode::FocusMain, TrackKind::Webcam) => {
                                    let _ = glass_pill(
                                        ui,
                                        &format!("CAM · {}", base_label.to_uppercase()),
                                        tx(),
                                        Some(info()),
                                        info().gamma_multiply(0.6),
                                    );
                                }
                                (CellMode::FocusMain, TrackKind::Screen) => {
                                    let _ = glass_pill(
                                        ui,
                                        &format!("AO VIVO · {}", base_label.to_uppercase()),
                                        tx(),
                                        Some(live()),
                                        live_line(),
                                    );
                                }
                                _ => {}
                            }
                        }
                        if is_muted {
                            let _ = glass_pill(ui, "MUDO", live_tx(), Some(live()), live_line());
                        }
                        if live_or_recovered {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if kind == TrackKind::Webcam && mode == CellMode::FocusMain {
                                        let layer =
                                            effective_layer_label(s.watch.effective_layer(kind));
                                        let _ = glass_pill(
                                            ui,
                                            &format!("{} · {layer}", quality_res_label(&st)),
                                            tx(),
                                            None,
                                            line(),
                                        );
                                    } else {
                                        let rtt = st
                                            .rtt_ms
                                            .map(|r| format!("{r} ms"))
                                            .unwrap_or_else(|| "— ms".to_string());
                                        let level =
                                            signal_level(phase == Phase::Live, st.rtt_ms, None);
                                        let _ = signal_bars(ui, level);
                                        let _ = glass_pill(
                                            ui,
                                            &format!("{} · {rtt}", quality_res_label(&st)),
                                            tx(),
                                            None,
                                            line(),
                                        );
                                    }
                                },
                            );
                        }
                    });
                }
                if mode == CellMode::FocusMain
                    && kind == TrackKind::Webcam
                    && s.watch.focus_pending_wait(kind).is_some()
                {
                    let g = ui.painter().layout_no_wrap(
                        "TROCANDO QUALIDADE…".to_string(),
                        FontId::new(11.0, mono()),
                        info(),
                    );
                    let pill_rect = Rect::from_center_size(
                        pos2(rect.center().x, rect.top() + 32.0),
                        g.size() + vec2(38.0, 14.0),
                    );
                    chamfer_panel(
                        ui.painter(),
                        pill_rect,
                        CHAMFER_SM,
                        glass_hud_fill(),
                        Stroke::new(1.0, info()),
                        true,
                        None,
                    );
                    ui.painter().circle_filled(
                        pos2(pill_rect.left() + 12.0, pill_rect.center().y),
                        2.5,
                        info(),
                    );
                    ui.painter().galley(
                        pos2(
                            pill_rect.left() + 20.0,
                            pill_rect.center().y - g.size().y * 0.5,
                        ),
                        g,
                        info(),
                    );
                }
                if self.show_stats && phase == Phase::Live {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(0x14, 0x16, 0x19, 225))
                        .stroke(Stroke::new(1.0, line()))
                        .corner_radius(6)
                        .inner_margin(10)
                        .show(&mut top, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{}×{} · {:.0} fps\n{:.1} Mbps · H.264\nrtt {} · travadas {}\nprimeira imagem {} · retomada {}\nfoco {} · decodificação {}\nimediato {} · limitador {}",
                                    st.w,
                                    st.h,
                                    st.fps,
                                    st.kbps as f32 / 1000.0,
                                    st.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("?".into()),
                                    st.freezes,
                                    fmt_latency(st.entry_latency),
                                    fmt_latency(st.resume_latency),
                                    focus_wait_label,
                                    if st.decode_budget_level.is_empty() {
                                        "normal".to_string()
                                    } else {
                                        st.decode_budget_level.clone()
                                    },
                                    fmt_latency(focus_immediate),
                                    fmt_latency(focus_limited)
                                ))
                                .monospace()
                                .size(12.0),
                            );
                        });
                }
            }
            CellMode::Grid => {
                // Top overlay bar inside each grid cell (never collides with the global bottom bar).
                let show_header = hovered || show_ui || is_muted || phase != Phase::Live;
                if show_header {
                    let head_rect = Rect::from_min_size(
                        rect.min + vec2(8.0, 8.0),
                        vec2((rect.width() - 16.0).max(40.0), 28.0),
                    );
                    let mut h = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(head_rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    h.spacing_mut().item_spacing.x = 6.0;
                    // Left pill: status dot + stream name (+ muted glyph when muted).
                    let controls_reserve = if hovered {
                        if rect.width() >= 330.0 { 164.0 } else { 96.0 }
                    } else {
                        0.0
                    };
                    let pill_max_w = (head_rect.width() - controls_reserve - 6.0).max(60.0);
                    let dot_col = match phase {
                        Phase::Live => live(),
                        Phase::Connecting(_) => warn(),
                        Phase::Ended { .. } => dim(),
                    };
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(14, 16, 18, 205))
                        .stroke(Stroke::new(1.0, line()))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(&mut h, |ui| {
                            ui.set_max_width(pill_max_w);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let (dr, _) =
                                    ui.allocate_exact_size(vec2(7.0, 7.0), Sense::hover());
                                ui.painter().circle_filled(dr.center(), 3.5, dot_col);
                                ui.add(
                                    egui::Label::new(sb(&label, 12.0).color(tx()))
                                        .truncate()
                                        .selectable(false),
                                );
                                if is_muted {
                                    ui.label(icon("\u{E74F}", 11.5, live_tx()));
                                } else if (vol - 1.0).abs() > 0.02 {
                                    ui.label(muted(
                                        format!("{}%", (vol * 100.0).round() as u32),
                                        10.5,
                                    ));
                                }
                            });
                        });
                    // Right hover controls: per-stream volume slider + mute + focus + close.
                    if hovered {
                        h.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let cell_btn = |ui: &mut egui::Ui,
                                            glyph: &str,
                                            fill: Color32,
                                            fg: Color32,
                                            tip: &str| {
                                ui.add(
                                    egui::Button::new(icon(glyph, 12.5, fg))
                                        .fill(fill)
                                        .stroke(Stroke::new(1.0, line()))
                                        .min_size(vec2(26.0, 26.0))
                                        .corner_radius(4),
                                )
                                .on_hover_text(tip)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                            };
                            let dark_btn = Color32::from_rgba_unmultiplied(20, 22, 25, 220);
                            if cell_btn(ui, "\u{E711}", live_bg(), live_tx(), "Fechar esta tela")
                                .clicked()
                            {
                                actions.push(StreamAction::Close(i));
                            }
                            if cell_btn(
                                ui,
                                "\u{E740}",
                                dark_btn,
                                tx(),
                                "Focar esta tela (ou dois cliques)",
                            )
                            .clicked()
                            {
                                actions.push(StreamAction::ToggleFocusLayout(i, kind));
                            }
                            if cell_btn(
                                ui,
                                if is_muted { "\u{E74F}" } else { "\u{E767}" },
                                if is_muted { live_bg() } else { dark_btn },
                                if is_muted { live_tx() } else { tx() },
                                if is_muted {
                                    "Ativar som desta tela"
                                } else {
                                    "Mutar esta tela"
                                },
                            )
                            .clicked()
                            {
                                actions.push(StreamAction::ToggleMute(i));
                            }
                            if rect.width() >= 330.0 {
                                egui::Frame::new()
                                    .fill(dark_btn)
                                    .stroke(Stroke::new(1.0, line()))
                                    .corner_radius(4)
                                    .inner_margin(Margin::symmetric(6, 3))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().slider_width = 58.0;
                                        ui.spacing_mut().interact_size.y = 16.0;
                                        let mut v = if is_muted { 0.0 } else { vol * 100.0 };
                                        if ui
                                            .add(
                                                egui::Slider::new(&mut v, 0.0..=100.0)
                                                    .show_value(false),
                                            )
                                            .on_hover_text("Volume desta tela")
                                            .changed()
                                        {
                                            actions.push(StreamAction::SetVolume(i, v / 100.0));
                                        }
                                    });
                            }
                        });
                    }
                }
                if self.show_stats && phase == Phase::Live {
                    let stats_rect = Rect::from_min_size(
                        rect.min + vec2(8.0, 40.0),
                        vec2((rect.width() - 16.0).max(40.0), 42.0),
                    );
                    let mut st_ui = ui.new_child(egui::UiBuilder::new().max_rect(stats_rect));
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(0x14, 0x16, 0x19, 215))
                        .stroke(Stroke::new(1.0, line()))
                        .corner_radius(4)
                        .inner_margin(Margin::symmetric(7, 4))
                        .show(&mut st_ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{}×{} · {:.0} fps · {:.1} Mbps · rtt {} · 1ª imagem {} · retomada {} · foco {}",
                                    st.w,
                                    st.h,
                                    st.fps,
                                    st.kbps as f32 / 1000.0,
                                    st.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("?".into()),
                                    fmt_latency(st.entry_latency),
                                    fmt_latency(st.resume_latency),
                                    focus_wait_label
                                ))
                                .monospace()
                                .size(11.0)
                                .color(tx()),
                            );
                        });
                }
            }
            CellMode::Strip => {
                // Compact name bar at bottom + hover mute/close buttons at top-right.
                if kind == TrackKind::Screen && count >= 2 {
                    let btn_rect = Rect::from_min_size(rect.min + vec2(6.0, 6.0), vec2(64.0, 22.0));
                    let clicked = ui
                        .scope_builder(
                            egui::UiBuilder::new()
                                .max_rect(btn_rect)
                                .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                ghost(ui, "FOCAR", 22.0).clicked()
                            },
                        )
                        .inner;
                    if clicked {
                        actions.push(StreamAction::FocusTrack(i, kind));
                    }
                }
                if kind == TrackKind::Webcam && webcam_strip_chrome_visible(show_ui, hovered) {
                    strip_cam_tag(ui, rect);
                }
                let bar = Rect::from_min_max(pos2(rect.left(), rect.bottom() - 22.0), rect.max);
                ui.painter().rect_filled(
                    bar,
                    CornerRadius {
                        nw: 0,
                        ne: 0,
                        sw: 6,
                        se: 6,
                    },
                    Color32::from_rgba_unmultiplied(8, 10, 12, 185),
                );
                let text = match &phase {
                    Phase::Live => {
                        if is_muted {
                            format!("{label} · mudo")
                        } else {
                            label.clone()
                        }
                    }
                    Phase::Ended { .. } => format!("{label} · encerrada"),
                    Phase::Connecting(_) => format!("{label} · conectando…"),
                };
                let text = if track_paused && phase == Phase::Live {
                    format!("{text} · pausada")
                } else {
                    text
                };
                let qual_galley = (kind == TrackKind::Screen && st.w > 0).then(|| {
                    ui.painter().layout_no_wrap(
                        quality_res_label(&st),
                        FontId::new(10.0, mono()),
                        info(),
                    )
                });
                let qual_w = qual_galley
                    .as_ref()
                    .map(|g| g.size().x + 8.0)
                    .unwrap_or(0.0);
                let mut job = egui::text::LayoutJob::simple_singleline(
                    text,
                    FontId::proportional(11.5),
                    if is_muted { mut_() } else { tx() },
                );
                job.wrap = egui::text::TextWrapping::truncate_at_width(
                    (bar.width() - 14.0 - qual_w).max(20.0),
                );
                let g = ui.painter().layout_job(job);
                ui.painter().galley(
                    pos2(bar.left() + 7.0, bar.center().y - g.size().y * 0.5),
                    g,
                    tx(),
                );
                if let Some(gq) = qual_galley {
                    ui.painter().galley(
                        pos2(
                            bar.right() - gq.size().x - 6.0,
                            bar.center().y - gq.size().y * 0.5,
                        ),
                        gq,
                        info(),
                    );
                }
                if hovered || is_muted {
                    let top_r = Rect::from_min_size(
                        pos2(rect.right() - 56.0, rect.top() + 4.0),
                        vec2(52.0, 22.0),
                    );
                    let mut tr = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(top_r)
                            .layout(egui::Layout::right_to_left(egui::Align::Center)),
                    );
                    tr.spacing_mut().item_spacing.x = 4.0;
                    if hovered
                        && tr
                            .add(
                                egui::Button::new(icon("\u{E711}", 10.0, live_tx()))
                                    .fill(Color32::from_rgba_unmultiplied(14, 16, 18, 210))
                                    .min_size(vec2(22.0, 22.0))
                                    .corner_radius(4),
                            )
                            .on_hover_text("Fechar esta tela")
                            .clicked()
                    {
                        actions.push(StreamAction::Close(i));
                    }
                    if tr
                        .add(
                            egui::Button::new(icon(
                                if is_muted { "\u{E74F}" } else { "\u{E767}" },
                                10.0,
                                if is_muted { live_tx() } else { tx() },
                            ))
                            .fill(Color32::from_rgba_unmultiplied(14, 16, 18, 210))
                            .min_size(vec2(22.0, 22.0))
                            .corner_radius(4),
                        )
                        .on_hover_text(if is_muted { "Ativar som" } else { "Mutar" })
                        .clicked()
                    {
                        actions.push(StreamAction::ToggleMute(i));
                    }
                }
            }
            CellMode::Pip => {
                let base = self.stream_label(&s.link, i).to_uppercase();
                let tag = if kind == TrackKind::Webcam {
                    format!("CAM · {base}")
                } else {
                    format!("TELA · {base}")
                };
                let g = ui
                    .painter()
                    .layout_no_wrap(tag, FontId::new(10.0, mono()), tx());
                let tag_rect =
                    Rect::from_min_size(rect.min + vec2(8.0, 8.0), g.size() + vec2(12.0, 6.0));
                let border = if kind == TrackKind::Webcam {
                    info().gamma_multiply(0.7)
                } else {
                    line()
                };
                chamfer_panel(
                    ui.painter(),
                    tag_rect,
                    CHAMFER_SM,
                    glass_hud_fill(),
                    Stroke::new(1.0, border),
                    false,
                    None,
                );
                ui.painter().galley(tag_rect.min + vec2(6.0, 3.0), g, tx());
            }
        }

        // Crisp chamfered cell border painted on top.
        if framed {
            let stroke = if hovered {
                Stroke::new(1.5, acc())
            } else if mode == CellMode::Pip {
                Stroke::new(
                    1.5,
                    if kind == TrackKind::Webcam {
                        info()
                    } else {
                        acc()
                    },
                )
            } else if kind == TrackKind::Webcam {
                Stroke::new(1.0, info().gamma_multiply(0.8))
            } else if mode == CellMode::Grid && i == self.focus && show_ui {
                Stroke::new(1.0, acc().gamma_multiply(0.55))
            } else {
                Stroke::new(1.0, line())
            };
            chamfer_panel(
                ui.painter(),
                rect,
                CHAMFER_SM,
                Color32::TRANSPARENT,
                stroke,
                false,
                None,
            );
        }

        // Context menu on every screen cell.
        resp.context_menu(|ui| {
            ui.set_min_width(210.0);
            ui.label(sb(&label, 13.5));
            ui.separator();
            if count >= 2 {
                match mode {
                    CellMode::Grid => {
                        if ui
                            .button(gl("\u{E740}  Focar esta tela").into_owned())
                            .clicked()
                        {
                            actions.push(StreamAction::FocusTrack(i, kind));
                            actions.push(StreamAction::ToggleFocusLayout(i, kind));
                            ui.close();
                        }
                    }
                    CellMode::FocusMain => {
                        if ui
                            .button(gl("\u{E80A}  Voltar para grade").into_owned())
                            .clicked()
                        {
                            actions.push(StreamAction::SetGrid);
                            ui.close();
                        }
                    }
                    CellMode::Strip => {
                        if ui
                            .button(gl("\u{E740}  Focar esta tela").into_owned())
                            .clicked()
                        {
                            actions.push(StreamAction::FocusTrack(i, kind));
                            ui.close();
                        }
                        if ui
                            .button(gl("\u{E80A}  Voltar para grade").into_owned())
                            .clicked()
                        {
                            actions.push(StreamAction::SetGrid);
                            ui.close();
                        }
                    }
                    CellMode::Single | CellMode::Pip => {}
                }
            }
            // Track emphasis within this origin (2.2): the webcam
            // over its own screen returns to the screen in one click;
            // a screen cell can hand the high layer to its webcam.
            if kind == TrackKind::Webcam
                && !s.watch.screen_absent()
                && ui.button("Voltar para a tela").clicked()
            {
                actions.push(StreamAction::FocusTrack(i, TrackKind::Screen));
                ui.close();
            }
            if kind == TrackKind::Screen
                && s.watch.track_present(TrackKind::Webcam)
                && ui.button("Destacar a webcam").clicked()
            {
                actions.push(StreamAction::FocusTrack(i, TrackKind::Webcam));
                if mode == CellMode::Grid {
                    // Enlarging the webcam from the grid enters
                    // Focus layout, where its own screen lands in
                    // the automatic PiP inset.
                    actions.push(StreamAction::ToggleFocusLayout(i, TrackKind::Webcam));
                }
                ui.close();
            }
            if ui
                .button(if is_muted {
                    "\u{E767}  Ativar som desta tela"
                } else {
                    "\u{E74F}  Mutar esta tela"
                })
                .clicked()
            {
                actions.push(StreamAction::ToggleMute(i));
                ui.close();
            }
            ui.horizontal(|ui| {
                ui.label(muted("Volume", 12.0));
                let mut v = if is_muted { 0.0 } else { vol * 100.0 };
                ui.spacing_mut().slider_width = 110.0;
                if ui
                    .add(egui::Slider::new(&mut v, 0.0..=100.0).show_value(false))
                    .changed()
                {
                    actions.push(StreamAction::SetVolume(i, v / 100.0));
                }
                ui.label(muted(format!("{}%", v.round() as u32), 11.5));
            });
            if count >= 2 {
                if ui
                    .button(gl("\u{E767}  Ouvir só esta tela").into_owned())
                    .clicked()
                {
                    actions.push(StreamAction::Solo(i));
                    ui.close();
                }
                if any_muted && ui.button("Ativar som de todas").clicked() {
                    actions.push(StreamAction::UnmuteAll);
                    ui.close();
                }
            }
            ui.separator();
            if matches!(phase, Phase::Ended { .. })
                && ui
                    .button(gl("\u{E72C}  Tentar de novo").into_owned())
                    .clicked()
            {
                actions.push(StreamAction::Reconnect(i));
                ui.close();
            }
            if ui
                .button(rich("\u{E711}  Fechar esta tela", 13.0, live_tx()))
                .clicked()
            {
                actions.push(StreamAction::Close(i));
                ui.close();
            }
        });

        // Click / double-click actions on the video surface.
        match mode {
            CellMode::Single | CellMode::FocusMain => {
                if resp.double_clicked() {
                    *dbl_fs = true;
                } else if resp.clicked() && kind == TrackKind::Webcam && !s.watch.screen_absent() {
                    // Emphasized webcam: one click returns to the
                    // screen focus (the remembered previous focus,
                    // never the webcam itself).
                    let back = match s.prev_kind {
                        TrackKind::Webcam => TrackKind::Screen,
                        prev => prev,
                    };
                    actions.push(StreamAction::FocusTrack(i, back));
                }
            }
            CellMode::Grid => {
                if resp.double_clicked() {
                    actions.push(StreamAction::FocusTrack(i, kind));
                    actions.push(StreamAction::ToggleFocusLayout(i, kind));
                } else if resp.clicked() {
                    actions.push(StreamAction::FocusTrack(i, kind));
                    if kind == TrackKind::Webcam && !s.watch.screen_absent() {
                        // Ampliar webcam: entering Focus layout shows
                        // it large with its own screen in automatic
                        // PiP (a webcam-only origin stays in the grid
                        // and mutes the others on entry instead).
                        actions.push(StreamAction::ToggleFocusLayout(i, kind));
                    }
                }
            }
            CellMode::Strip | CellMode::Pip => {
                if resp.clicked() {
                    actions.push(StreamAction::FocusTrack(i, kind));
                }
            }
        }
    }

    /// Floating modal to add another screen by link without hiding the screens already playing.
    pub(super) fn add_watch_window(&mut self, ctx: &egui::Context) {
        if !self.adding || self.watches.is_empty() {
            return;
        }
        let mut open = true;
        let mut close_clicked = false;
        let mut submit_link = false;

        dialog(ctx, "Adicionar tela", &mut open, 500.0).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            ui.label(muted(
                "Cole o link de outra transmissão para assistir junto na mesma aba.",
                13.0,
            ));
            if let Some(err) = &self.add_error {
                egui::Frame::new()
                    .fill(Color32::from_rgb(0x2E, 0x26, 0x18))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x52, 0x26)))
                    .corner_radius(4)
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(RichText::new(err).size(12.5).color(warn())).wrap(),
                        );
                    });
            }
            let ready = !self.watch_link.trim().is_empty();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.watch_link)
                        .hint_text("instscreen://sala/…#t=…")
                        .font(egui::TextStyle::Monospace)
                        .desired_width((ui.available_width() - 126.0).max(140.0))
                        .margin(vec2(10.0, 10.0)),
                );
                if std::mem::take(&mut self.adding_focus) {
                    r.request_focus();
                }
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let go = ui
                    .add_enabled_ui(ready, |ui| {
                        ui.add(
                            egui::Button::new(rich("\u{E768}  Assistir", 13.5, ink()))
                                .fill(acc())
                                .stroke(Stroke::NONE)
                                .min_size(vec2(114.0, 38.0))
                                .corner_radius(4),
                        )
                    })
                    .inner
                    .clicked();
                if ready && (go || enter) {
                    submit_link = true;
                }
            });
            ui.add_space(4.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost(ui, "Fechar", 32.0).clicked() {
                    close_clicked = true;
                }
            });
        });

        if !open || close_clicked {
            self.adding = false;
            self.add_error = None;
        }
        if submit_link {
            self.start_watch(ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{App, Intencao, Stream, Tela};
    use super::{
        BudgetFocusPublish, CellMode, OVERLAY_IDLE, SenderFocusAsk, StepState, StreamAction,
        WebcamStripPlan, budget_focus_publish, cell_interaction_id, compact_connecting_layout,
        compact_retry_button, compute_grid, connecting_notice, connecting_tooltip,
        connection_checklist, error_code_text, failure_can_retry, focus_layout_plan,
        format_last_live, grid_cell_rect, keeps_last_frame, overlay_visible,
        retry_action_accessible_label, retry_action_label, sender_focus_plan, waiting_status_line,
        webcam_only_focus_correction, webcam_only_mutes_others, webcam_strip_chrome_visible,
        webcam_strip_plan,
    };
    use crate::conexao::{
        Diagnostic, FailureKind, IceCode, ScheduledRetry, State as ConnectionState,
    };
    use crate::media::encoder::Layer;
    use crate::video::VideoView;
    use crate::viewer::{ConnectionProgress, ConnectionStatus, Phase, TrackKind, Watch};
    use eframe::egui::{Rect, Vec2, pos2, vec2};
    use std::time::{Duration, Instant};

    fn diagnostic_1_4(attempt: u64) -> Diagnostic {
        Diagnostic {
            kind: FailureKind::Initial,
            code: IceCode::Timeout,
            reason: "Nenhum dos dois lados tem IPv6; NAT restritivo ou firewall bloqueou a conexão direta (CGNAT).",
            attempt,
        }
    }

    #[test]
    fn compact_and_full_notices_expose_diagnostic_and_single_retry_action() {
        let diag = diagnostic_1_4(1);
        let retrying = ConnectionStatus {
            state: ConnectionState::Retrying(ScheduledRetry {
                diagnostic: diag.clone(),
                delay: Duration::from_secs(2),
                next_at: Instant::now() + Duration::from_secs(2),
            }),
            diagnostic: Some(diag.clone()),
        };
        let notice = connecting_notice(&retrying).expect("retrying notice");
        assert!(notice.can_retry);
        assert_eq!(notice.active_attempt, None);
        assert!(notice.full_summary.contains("ICE-TIMEOUT"));
        assert!(notice.full_summary.contains("tentativa 1"));
        assert!(notice.full_summary.contains("2s"));
        assert!(notice.compact_summary.contains("ICE-TIMEOUT"));
        assert!(notice.compact_summary.contains("t1"));
        assert!(notice.compact_summary.contains("2s"));
        let tooltip = connecting_tooltip(&notice);
        assert!(tooltip.contains("ICE-TIMEOUT"));
        assert!(tooltip.contains(diag.reason));
        let compact_label = retry_action_label(true);
        assert!(
            compact_label.contains("Tentar"),
            "compact action is labelled"
        );
        assert_ne!(compact_label.trim(), "\u{E72C}");
        assert!(retry_action_label(false).contains("Tentar de novo"));

        // New attempt in progress: failed diagnostic/attempt stay visible,
        // the active attempt is announced, and the retry button disappears.
        let trying = ConnectionStatus {
            state: ConnectionState::Trying { attempt: 2 },
            diagnostic: Some(diag.clone()),
        };
        let notice = connecting_notice(&trying).expect("trying notice");
        assert!(!notice.can_retry);
        assert_eq!(notice.active_attempt, Some(2));
        assert!(notice.full_summary.contains("ICE-TIMEOUT"));
        assert!(notice.full_summary.contains("tentativa 1 falhou"));
        assert!(notice.full_summary.contains("tentativa 2 em andamento"));
        assert!(notice.compact_summary.contains("ICE-TIMEOUT"));
        assert!(notice.compact_summary.contains("t1 falhou"));
        assert!(notice.compact_summary.contains("t2 ativa"));
        assert_eq!(notice.reason.as_deref(), Some(diag.reason));
        let tooltip = connecting_tooltip(&notice);
        assert!(tooltip.contains(diag.reason));
        assert!(tooltip.contains("Tentativa 2 em andamento"));

        // First frame / absence / pre-SDP clear the diagnostic: no notice and
        // no retry action.
        let cleared = ConnectionStatus {
            state: ConnectionState::Trying { attempt: 2 },
            diagnostic: None,
        };
        assert_eq!(connecting_notice(&cleared), None);
        let absent = ConnectionStatus {
            state: ConnectionState::NoTransmitter,
            diagnostic: None,
        };
        assert_eq!(connecting_notice(&absent), None);
    }

    #[test]
    fn retry_button_geometry_fits_92px_strip_and_90px_pip() {
        // Horizontal strip tiles are 92 px tall inside the 104 px band
        // (strip_rect.shrink2(vec2(8, 6))) and the automatic PiP's minimum
        // 160 px width gives 90 px height (160 * 9 / 16). The retry hitbox
        // must stay fully inside the cell and clear of every text line.
        for (w, h) in [
            (116.0, 92.0),
            (180.0, 92.0),
            (160.0, 90.0),
            (320.0, 90.0),
            (90.0, 90.0),
        ] {
            let cell = Rect::from_min_size(pos2(12.0, 20.0), vec2(w, h));
            let layout = compact_connecting_layout(cell, true, true);
            let retry = layout.retry.expect("retry slot when can_retry");
            let summary = layout.summary.expect("summary slot with notice");
            assert!(
                cell.contains_rect(retry),
                "retry {retry:?} must fit inside cell {cell:?} ({w}x{h})"
            );
            assert!(layout.inner.contains_rect(retry));
            assert!(retry.height() >= 24.0, "clickable height at {w}x{h}");
            assert!(retry.width() >= 72.0, "clickable width at {w}x{h}");
            assert!(
                cell.contains_rect(layout.spinner)
                    && cell.contains_rect(layout.message)
                    && cell.contains_rect(summary),
                "all compact lines stay inside {w}x{h}"
            );
            assert!(!retry.intersects(summary));
            assert!(!retry.intersects(layout.message));
            assert!(!summary.intersects(layout.message));
            assert!(!summary.intersects(layout.spinner));
            assert!(!layout.message.intersects(layout.spinner));
            // Bottom-anchored button touches only the reserved slot at the
            // bottom; the text stack stays above it without overlap.
            assert!(retry.top() >= summary.bottom());
            assert!(cell.bottom() - retry.bottom() >= 4.0);
        }
        // Wide mode keeps the complete visible label and compact keeps a
        // meaningful accessible name even when its visual label is shortened.
        assert_eq!(retry_action_label(false), "\u{E72C}  Tentar de novo");
        assert!(retry_action_label(true).contains("Tentar"));
        assert_eq!(retry_action_accessible_label(), "Tentar de novo");
        assert!(retry_action_accessible_label().contains("Tentar de novo"));
    }

    #[test]
    fn compact_ghost_retry_fits_reserved_slot() {
        let ctx = eframe::egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        for (w, h) in [(116.0, 92.0), (180.0, 92.0), (160.0, 90.0), (320.0, 90.0)] {
            let cell = Rect::from_min_size(pos2(12.0, 20.0), vec2(w, h));
            let layout = compact_connecting_layout(cell, true, true);
            let slot = layout.retry.expect("retry slot");
            let mut actual = None;
            let input = eframe::egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(640.0, 480.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ctx| {
                eframe::egui::CentralPanel::default().show(ctx, |ui| {
                    actual = Some(compact_retry_button(ui, slot).rect);
                });
            });
            output.textures_delta.clear();
            let actual = actual.expect("compact retry rendered");
            assert!(
                cell.contains_rect(actual)
                    && layout.inner.contains_rect(actual)
                    && slot.contains_rect(actual),
                "ghost button {actual:?} must fit inside {cell:?} ({w}x{h})"
            );
            assert!(
                (actual.width() - slot.width()).abs() <= 1.0,
                "ghost button {actual:?} must span the reserved slot width {slot:?} ({w}x{h})"
            );
            assert!(actual.height() >= 24.0, "clickable height at {w}x{h}");
            assert!(actual.width() >= 72.0, "clickable width at {w}x{h}");
        }
    }

    #[test]
    fn multi_screen_grid_layout() {
        // Single screen fills the whole viewport.
        let p1 = compute_grid(1, 1280.0, 720.0, 8.0);
        assert_eq!((p1.cols, p1.rows, p1.scrollable), (1, 1, false));

        // 2 screens on widescreen: side-by-side (2x1).
        let p2_wide = compute_grid(2, 1280.0, 620.0, 8.0);
        assert_eq!(
            (p2_wide.cols, p2_wide.rows, p2_wide.scrollable),
            (2, 1, false)
        );

        // 2 screens on a narrow area: stacked (1x2) to maximize video area.
        let p2_narrow = compute_grid(2, 560.0, 520.0, 8.0);
        assert_eq!(
            (p2_narrow.cols, p2_narrow.rows, p2_narrow.scrollable),
            (1, 2, false)
        );

        // 3 screens: 2x2 grid with the 3rd cell centered horizontally on the second row.
        let area = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 620.0));
        let p3 = compute_grid(3, area.width(), area.height(), 8.0);
        assert_eq!((p3.cols, p3.rows, p3.scrollable), (2, 2, false));
        let r0 = grid_cell_rect(area, p3, 3, 0, 8.0);
        let r1 = grid_cell_rect(area, p3, 3, 1, 8.0);
        let r2 = grid_cell_rect(area, p3, 3, 2, 8.0);
        assert!(!r0.intersects(r1));
        assert!(!r0.intersects(r2));
        assert!(!r1.intersects(r2));
        assert!((r2.center().x - area.center().x).abs() < 0.5);

        // 4 screens: 2x2, 6 screens: 3x2, 9 screens: 3x3.
        let p4 = compute_grid(4, 1280.0, 620.0, 8.0);
        assert_eq!((p4.cols, p4.rows, p4.scrollable), (2, 2, false));
        let p6 = compute_grid(6, 1280.0, 620.0, 8.0);
        assert_eq!((p6.cols, p6.rows, p6.scrollable), (3, 2, false));
        let p9 = compute_grid(9, 1280.0, 620.0, 8.0);
        assert_eq!((p9.cols, p9.rows, p9.scrollable), (3, 3, false));

        // Many screens (25): falls back to scrollable grid with readable cells and zero overlap.
        let p25 = compute_grid(25, 1280.0, 620.0, 8.0);
        assert!(p25.scrollable);
        assert!(p25.cell_w >= 220.0 && p25.cell_h >= 135.0);
        let c0 = grid_cell_rect(area, p25, 25, 0, 8.0);
        let c1 = grid_cell_rect(area, p25, 25, 1, 8.0);
        let c_next_row = grid_cell_rect(area, p25, 25, p25.cols, 8.0);
        assert!(!c0.intersects(c1));
        assert!(!c0.intersects(c_next_row));

        // Tiny PiP window with 2-4 screens stays non-scrollable.
        let pip2 = compute_grid(2, 520.0, 300.0, 8.0);
        assert!(!pip2.scrollable);
    }

    fn track_idx(kind: TrackKind) -> usize {
        match kind {
            TrackKind::Screen => 0,
            TrackKind::Webcam => 1,
        }
    }

    /// Applies a plan to the desired snapshot exactly like the sync
    /// executes it (`Focus` sets the pair high/low, `Low` sets low).
    fn apply_asks(desired: &mut [[Option<Layer>; 2]], asks: &[SenderFocusAsk]) {
        for ask in asks {
            match *ask {
                SenderFocusAsk::Focus(i, kind) => {
                    desired[i][track_idx(kind)] = Some(Layer::High);
                    desired[i][track_idx(kind.other())] = Some(Layer::Low);
                }
                SenderFocusAsk::Low(i, kind) => {
                    desired[i][track_idx(kind)] = Some(Layer::Low);
                }
            }
        }
    }

    fn high_pairs(desired: &[[Option<Layer>; 2]]) -> Vec<(usize, TrackKind)> {
        desired
            .iter()
            .enumerate()
            .flat_map(|(i, layers)| {
                [TrackKind::Screen, TrackKind::Webcam]
                    .into_iter()
                    .filter(move |k| layers[track_idx(*k)] == Some(Layer::High))
                    .map(move |k| (i, k))
            })
            .collect()
    }

    #[test]
    fn sender_focus_plan_moves_high_between_two_origins() {
        // Duas origens (tela+webcam) sem camada desejada: alta só no
        // par focado, baixa por faixa nas demais.
        let mut desired = vec![[None, None], [None, None]];
        let asks = sender_focus_plan(0, TrackKind::Screen, &desired);
        assert_eq!(
            asks,
            [
                SenderFocusAsk::Focus(0, TrackKind::Screen),
                SenderFocusAsk::Low(0, TrackKind::Webcam),
                SenderFocusAsk::Low(1, TrackKind::Screen),
                SenderFocusAsk::Low(1, TrackKind::Webcam),
            ]
        );
        apply_asks(&mut desired, &asks);
        assert_eq!(high_pairs(&desired), [(0, TrackKind::Screen)]);
        // Sync repetido é deduplicado: nenhum pedido novo.
        assert!(sender_focus_plan(0, TrackKind::Screen, &desired).is_empty());
        // Troca para a webcam da outra origem: alta só lá, e a tela
        // da origem anterior (que estava alta) volta para a baixa —
        // a webcam dela já está baixa e não é pedida de novo.
        let asks = sender_focus_plan(1, TrackKind::Webcam, &desired);
        assert_eq!(
            asks,
            [
                SenderFocusAsk::Focus(1, TrackKind::Webcam),
                SenderFocusAsk::Low(0, TrackKind::Screen),
            ]
        );
        apply_asks(&mut desired, &asks);
        assert_eq!(high_pairs(&desired), [(1, TrackKind::Webcam)]);
        assert!(sender_focus_plan(1, TrackKind::Webcam, &desired).is_empty());
    }

    #[test]
    fn sender_focus_plan_lowers_newly_discovered_origin() {
        // Origem recém-descoberta entra sem desejo algum: o plano a
        // põe em baixa nas duas faixas (webcam não ampliada em
        // 360p30) sem tocar no par já focado.
        let mut desired = vec![[Some(Layer::High), Some(Layer::Low)]];
        assert!(sender_focus_plan(0, TrackKind::Screen, &desired).is_empty());
        desired.push([None, None]);
        assert_eq!(
            sender_focus_plan(0, TrackKind::Screen, &desired),
            [
                SenderFocusAsk::Low(1, TrackKind::Screen),
                SenderFocusAsk::Low(1, TrackKind::Webcam),
            ]
        );
    }

    #[test]
    fn focus_layout_plan_pips_same_origin_screen_with_three_origins() {
        use TrackKind::{Screen, Webcam};
        let cells = vec![
            (0, Screen),
            (0, Webcam),
            (1, Screen),
            (1, Webcam),
            (2, Screen),
        ];
        // Webcam ampliada da origem 1: tela da mesma origem vira PiP
        // automático, fora da faixa, mesmo com outras origens abertas.
        let plan = focus_layout_plan(&cells, 1, Webcam).expect("plano");
        assert_eq!(plan.main, (1, Webcam));
        assert_eq!(plan.pip, Some((1, Screen)));
        assert_eq!(plan.strip, [(0, Screen), (0, Webcam), (2, Screen)]);
        // Tela focada: sem PiP, e a webcam da origem fica na faixa.
        let plan = focus_layout_plan(&cells, 0, Screen).expect("plano");
        assert_eq!(plan.main, (0, Screen));
        assert_eq!(plan.pip, None);
        assert!(plan.strip.contains(&(0, Webcam)));
    }

    #[test]
    fn focus_layout_plan_no_pip_without_screen() {
        use TrackKind::{Screen, Webcam};
        // Origem 1 só tem webcam: nenhum PiP automático.
        let cells = vec![(0, Screen), (1, Webcam), (2, Screen)];
        let plan = focus_layout_plan(&cells, 1, Webcam).expect("plano");
        assert_eq!(plan.main, (1, Webcam));
        assert_eq!(plan.pip, None);
        assert_eq!(plan.strip, [(0, Screen), (2, Screen)]);
        // Fallback: faixa enfatizada ausente (ex.: foco de tela
        // obsoleto numa origem só-webcam) cai para a célula dela.
        let plan = focus_layout_plan(&cells, 1, Screen).expect("plano");
        assert_eq!(plan.main, (1, Webcam));
        assert_eq!(plan.pip, None);
    }

    #[test]
    fn webcam_only_mute_is_entry_edge_only() {
        use TrackKind::{Screen, Webcam};
        let a_screen = ("w0:tela".to_string(), Screen);
        let a_webcam = ("w0:webcam".to_string(), Webcam);
        let b_screen = ("w1:tela".to_string(), Screen);
        let b_webcam = ("w1:webcam".to_string(), Webcam);
        // Entrada no foco de webcam sem tela: silencia as outras.
        assert!(webcam_only_mutes_others(None, &b_webcam, true));
        assert!(webcam_only_mutes_others(Some(&a_screen), &b_webcam, true));
        // Re-clique no par já focado (após reativação manual): não
        // silencia de novo.
        assert!(!webcam_only_mutes_others(Some(&b_webcam), &b_webcam, true));
        // Com tela da mesma origem há PiP, não mute; e tela focada
        // nunca dispara a regra.
        assert!(!webcam_only_mutes_others(None, &b_webcam, false));
        assert!(!webcam_only_mutes_others(None, &b_screen, true));
        // Mesmo índice, outra origem (fechar a origem focada
        // entrega o lugar à sucessora já corrigida para webcam):
        // a chave muda, a aresta é real e dispara.
        assert!(webcam_only_mutes_others(Some(&a_webcam), &b_webcam, true));
        // Mesma origem remapeada por um fechamento anterior a ela:
        // índice muda, chave não — sem aresta, mute manual vale.
        assert!(!webcam_only_mutes_others(Some(&b_webcam), &b_webcam, true));
    }

    // ---- R1: IDs de célula por faixa, correção webcam-only e
    // Focar da grade usando a faixa da célula ----

    #[test]
    fn event_sync_does_not_promote_budget_reduced_focus() {
        use TrackKind::{Screen, Webcam};
        // Snapshot de preferências com o foco reduzido pelo
        // orçamento: a preferência visual da tela focada segue
        // High (a restrição vive no SharedFocus do viewer), então
        // um sync por evento (descoberta/reconexão) não emite
        // Focus para ela — só baixa a origem recém-chegada.
        let mut desired = vec![[Some(Layer::High), Some(Layer::Low)], [None, None]];
        let asks = sender_focus_plan(0, Screen, &desired);
        assert!(!asks.contains(&SenderFocusAsk::Focus(0, Screen)));
        assert_eq!(
            asks,
            vec![
                SenderFocusAsk::Low(1, Screen),
                SenderFocusAsk::Low(1, Webcam)
            ]
        );
        apply_asks(&mut desired, &asks);
        assert_eq!(high_pairs(&desired), [(0, Screen)]);
    }

    #[test]
    fn budget_focus_declares_via_focus_track_only_on_new_ask() {
        use TrackKind::{Screen, Webcam};
        // Mudança para a origem B: o plano carrega um pedido novo
        // de foco — a chave do budget só pode sair dentro da
        // operação única do Watch (troca + despausa + pedido),
        // nunca pré-publicada antes dele, para nenhum plano
        // pré-clique se aplicar à nova escolha.
        let mut desired = vec![
            [Some(Layer::High), Some(Layer::Low)],
            [Some(Layer::Low), Some(Layer::Low)],
        ];
        let asks = sender_focus_plan(1, Screen, &desired);
        assert_eq!(
            budget_focus_publish(&asks),
            BudgetFocusPublish::ViaFocusTrack
        );
        apply_asks(&mut desired, &asks);
        assert_eq!(high_pairs(&desired), [(1, Screen)]);
        // Sync deduplicado (par já é o desejado alto): nenhum
        // pedido novo — a chave sai sozinha, sem clique inventado
        // nem restrição desfeita.
        let asks = sender_focus_plan(1, Screen, &desired);
        assert!(asks.is_empty());
        assert_eq!(budget_focus_publish(&asks), BudgetFocusPublish::KeyOnly);
        // Preferência alta sob restrição do budget (reduzido): o
        // plano não emite Focus para ela, só baixas para a origem
        // recém-descoberta — ramo KeyOnly, restrição intacta.
        let mut desired = vec![[Some(Layer::High), Some(Layer::Low)], [None, None]];
        let asks = sender_focus_plan(0, Screen, &desired);
        assert_eq!(budget_focus_publish(&asks), BudgetFocusPublish::KeyOnly);
        apply_asks(&mut desired, &asks);
        assert_eq!(high_pairs(&desired), [(0, Screen)]);
        // Troca de faixa na mesma origem também é pedido novo.
        desired = vec![[Some(Layer::High), Some(Layer::Low)]];
        let asks = sender_focus_plan(0, Webcam, &desired);
        assert_eq!(
            budget_focus_publish(&asks),
            BudgetFocusPublish::ViaFocusTrack
        );
    }

    #[test]
    fn cell_ids_include_track_for_same_origin_same_mode() {
        use TrackKind::{Screen, Webcam};
        // Duas células da MESMA origem no MESMO modo (tela + webcam
        // lado a lado no Grid): clique/context menu nunca dividem
        // estado.
        let screen = cell_interaction_id("link-a", 0, Screen, CellMode::Grid);
        let webcam = cell_interaction_id("link-a", 0, Webcam, CellMode::Grid);
        assert_ne!(screen, webcam);
        assert_eq!(
            screen,
            cell_interaction_id("link-a", 0, Screen, CellMode::Grid),
            "mesma célula, mesmo id (estável entre frames)"
        );
        assert_ne!(
            screen,
            cell_interaction_id("link-b", 1, Screen, CellMode::Grid)
        );
        assert_ne!(
            webcam,
            cell_interaction_id("link-a", 0, Webcam, CellMode::Strip),
            "modo também separa (PiP strip vs main)"
        );
    }

    #[test]
    fn webcam_only_correction_requires_confirmed_absence_and_webcam() {
        use TrackKind::{Screen, Webcam};
        // Screen inicial/herdada, ausência CONFIRMADA na negociação
        // e webcam presente: corrige para a webcam.
        assert_eq!(
            webcam_only_focus_correction(Screen, true, true),
            Some(Webcam)
        );
        // Negociação em andamento NÃO é ausência confirmada: a
        // tela ainda pode aparecer, ênfase intacta.
        assert_eq!(webcam_only_focus_correction(Screen, false, true), None);
        // Sem webcam não há o que corrigir; já focada, idempotente.
        assert_eq!(webcam_only_focus_correction(Screen, true, false), None);
        assert_eq!(webcam_only_focus_correction(Webcam, true, true), None);
        // A correção pede alta só para a webcam: nenhum pedido de
        // alta para a tela ausente escapa do plano.
        let mut desired = vec![[Some(Layer::High), Some(Layer::Low)]];
        let asks = sender_focus_plan(0, Webcam, &desired);
        assert!(!asks.contains(&SenderFocusAsk::Focus(0, Screen)));
        apply_asks(&mut desired, &asks);
        assert_eq!(high_pairs(&desired), [(0, Webcam)]);
    }

    #[test]
    fn grid_focus_action_uses_cell_track_without_intermediate_ask() {
        use TrackKind::{Screen, Webcam};
        // Webcam COM tela própria (origem 0, ênfase herdada na tela):
        // o Focar da célula de webcam pede alta só para a webcam; o
        // layout de Foco a mostra grande com a tela dela em PiP.
        let mut desired = vec![
            [Some(Layer::High), Some(Layer::Low)],
            [Some(Layer::Low), Some(Layer::Low)],
        ];
        let asks = sender_focus_plan(0, Webcam, &desired);
        assert!(asks.contains(&SenderFocusAsk::Focus(0, Webcam)));
        assert!(
            !asks.contains(&SenderFocusAsk::Focus(0, Screen)),
            "sem alta intermediária para a faixa anterior"
        );
        apply_asks(&mut desired, &asks);
        assert_eq!(high_pairs(&desired), [(0, Webcam)]);
        let cells = vec![(0, Screen), (0, Webcam), (1, Screen)];
        let plan = focus_layout_plan(&cells, 0, Webcam).expect("plano");
        assert_eq!(plan.main, (0, Webcam));
        assert_eq!(plan.pip, Some((0, Screen)));
        // Webcam isolada SEM tela (origem 1): alta só para ela, main
        // sem PiP — e a entrada de foco nela é a aresta de mute dos
        // outros (reativação manual continua possível: re-clique no
        // par já focado não silencia de novo, teste acima).
        let mut desired = vec![
            [Some(Layer::High), Some(Layer::Low)],
            [Some(Layer::Low), Some(Layer::Low)],
        ];
        let asks = sender_focus_plan(1, Webcam, &desired);
        assert!(asks.contains(&SenderFocusAsk::Focus(1, Webcam)));
        assert!(!asks.contains(&SenderFocusAsk::Focus(1, Screen)));
        apply_asks(&mut desired, &asks);
        assert_eq!(high_pairs(&desired), [(1, Webcam)]);
        let cells = vec![(0, Screen), (1, Webcam)];
        let plan = focus_layout_plan(&cells, 1, Webcam).expect("plano");
        assert_eq!(plan.main, (1, Webcam));
        assert_eq!(plan.pip, None, "webcam isolada: nenhum PiP");
        let origin0_screen = ("w0:tela".to_string(), Screen);
        let origin1_webcam = ("w1:webcam".to_string(), Webcam);
        assert!(webcam_only_mutes_others(
            Some(&origin0_screen),
            &origin1_webcam,
            true
        ));
        assert!(!webcam_only_mutes_others(
            Some(&origin1_webcam),
            &origin1_webcam,
            true
        ));
    }

    #[test]
    fn overlay_disappears_after_three_seconds_without_input() {
        assert_eq!(OVERLAY_IDLE, Duration::from_secs(3));
        assert!(overlay_visible(Duration::ZERO));
        assert!(overlay_visible(Duration::from_millis(2999)));
        assert!(!overlay_visible(Duration::from_millis(3000)));
        assert!(!overlay_visible(Duration::from_secs(10)));
    }

    #[test]
    fn webcam_strip_plan_shows_webcam_for_screen_with_webcam_and_webcam_only() {
        assert_eq!(webcam_strip_plan(false, false), WebcamStripPlan::None);
        assert_eq!(webcam_strip_plan(true, false), WebcamStripPlan::None);
        assert_eq!(
            webcam_strip_plan(false, true),
            WebcamStripPlan::Inset,
            "screen + webcam shows the webcam thumbnail over the screen"
        );
        assert_eq!(
            webcam_strip_plan(true, true),
            WebcamStripPlan::Fullscreen,
            "webcam-only shows the webcam track as the full player"
        );
    }

    #[test]
    fn webcam_strip_chrome_respects_three_second_overlay_idle() {
        let shown = overlay_visible(Duration::from_millis(2999));
        let hidden = overlay_visible(Duration::from_secs(3));
        assert!(webcam_strip_chrome_visible(shown, false));
        assert!(
            !webcam_strip_chrome_visible(hidden, false),
            "CAM chrome must hide with the 3 s overlay"
        );
        assert!(webcam_strip_chrome_visible(hidden, true));
        assert!(!webcam_strip_chrome_visible(false, false));
    }

    #[test]
    fn connection_checklist_uses_real_signaling_dtls_and_frame_stages() {
        let initial = connection_checklist(ConnectionProgress::default());
        assert_eq!(
            (
                initial.percent,
                initial.signaling,
                initial.secure,
                initial.video
            ),
            (0, StepState::Active, StepState::Waiting, StepState::Waiting)
        );

        let signaling = connection_checklist(ConnectionProgress {
            signaling: true,
            dtls: false,
            first_frame: false,
        });
        assert_eq!(
            (
                signaling.percent,
                signaling.signaling,
                signaling.secure,
                signaling.video
            ),
            (35, StepState::Done, StepState::Active, StepState::Waiting)
        );

        let secure = connection_checklist(ConnectionProgress {
            signaling: true,
            dtls: true,
            first_frame: false,
        });
        assert_eq!(
            (
                secure.percent,
                secure.signaling,
                secure.secure,
                secure.video
            ),
            (70, StepState::Done, StepState::Done, StepState::Active)
        );

        let frame = connection_checklist(ConnectionProgress {
            signaling: true,
            dtls: true,
            first_frame: true,
        });
        assert_eq!(
            (frame.percent, frame.signaling, frame.secure, frame.video),
            (100, StepState::Done, StepState::Done, StepState::Done)
        );
    }

    #[test]
    fn transient_loss_keeps_last_frame_under_reconnecting_overlay() {
        let connecting = crate::viewer::Phase::Connecting("Reconectando…".into());
        assert!(keeps_last_frame(&connecting, 1280));
        assert!(!keeps_last_frame(&connecting, 0));
        assert!(!keeps_last_frame(&crate::viewer::Phase::Live, 1280));
        assert!(!keeps_last_frame(
            &crate::viewer::Phase::Ended {
                title: "Falhou".into(),
                text: String::new(),
            },
            1280
        ));
    }

    #[test]
    fn initial_failure_shows_diagnostic_code_and_retry_action() {
        let diag = diagnostic_1_4(2);
        let retrying = ConnectionStatus {
            state: ConnectionState::Retrying(ScheduledRetry {
                diagnostic: diag.clone(),
                delay: Duration::from_secs(4),
                next_at: Instant::now() + Duration::from_secs(4),
            }),
            diagnostic: Some(diag.clone()),
        };
        assert_eq!(
            error_code_text(&retrying).as_deref(),
            Some("CÓDIGO: ICE-TIMEOUT · 2 TENTATIVAS")
        );
        assert!(failure_can_retry(&retrying));
        let notice = connecting_notice(&retrying).expect("retry notice");
        assert!(notice.can_retry);

        let trying = ConnectionStatus {
            state: ConnectionState::Trying { attempt: 3 },
            diagnostic: Some(diag),
        };
        assert_eq!(
            error_code_text(&trying).as_deref(),
            Some("CÓDIGO: ICE-TIMEOUT · 2 TENTATIVAS")
        );
        assert!(!failure_can_retry(&trying));
        assert_eq!(connecting_notice(&trying).map(|n| n.can_retry), Some(false));

        let clean = ConnectionStatus {
            state: ConnectionState::Established,
            diagnostic: None,
        };
        assert_eq!(error_code_text(&clean), None);
        assert_eq!(
            error_code_text(&ConnectionStatus {
                state: ConnectionState::NoTransmitter,
                diagnostic: None,
            }),
            None
        );
    }

    #[test]
    fn aguardando_v2_shows_tactical_staging_chrome_and_leaves() {
        use crate::relay::simulated_broker::SimulatedBroker;
        let broker = SimulatedBroker::start();
        let mut app = App::test_fixture();
        app.cfg.brokers = vec![broker.url()];
        app.nav = Intencao::Assistir;
        let link = "instscreen://sala/sala-aguardando#t=TokenAguardando123";
        app.watch_link = link.to_string();
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| app.watch_aguardando(ui));
        let joined = rendered_texts(&out).join("\n");
        for needle in [
            "INSTSCREEN",
            "SALA:",
            "sala-aguardando",
            "AGUARDANDO",
            "QUEM TRANSMITE AINDA NÃO ESTÁ AO VIVO",
            "Pode deixar aberto",
            "VERIFICANDO SALA AUTOMATICAMENTE",
            "ÚLTIMA VEZ AO VIVO: — · P2P DIRETO",
            concat!("STANDBY P2P · v", env!("CARGO_PKG_VERSION")),
            "SAIR",
        ] {
            assert!(joined.contains(needle), "faltou {needle:?} em:\n{joined}");
        }

        click_text(&ctx, |ui| app.watch_aguardando(ui), "SAIR");
        assert_eq!(app.nav, Intencao::Inicio);
        assert!(app.watch_link.is_empty());
    }

    #[test]
    fn conectando_v2_stepper_follows_real_connection_events() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let link = "instscreen://sala/sala-conectando#t=TokenConectando123";
        let stream = inert_stream(&mut app, link, Phase::Connecting("Preparando…".into()));
        app.watches.push(stream);
        app.focus = 0;
        let ctx = fresh_ctx();
        let render = |app: &mut App, ctx: &eframe::egui::Context| {
            let out = run_ui(ctx, vec![], |ui| app.watch_conectando(ui));
            rendered_texts(&out).join("\n")
        };

        let joined = render(&mut app, &ctx);
        for needle in [
            "INSTSCREEN",
            "SALA:",
            "sala-conectando",
            "CONECTANDO",
            "QUEM TRANSMITE ESTÁ AO VIVO",
            "ENTRANDO NA SALA",
            "SINCRONIZANDO STREAM",
            "0%",
            "SALA ENCONTRADA",
            "CONEXÃO SEGURA",
            "RECEBENDO VÍDEO",
            "P2P DIRETO · CRIPTOGRAFADO (DTLS-SRTP)",
            "CANCELAR",
        ] {
            assert!(joined.contains(needle), "faltou {needle:?} em:\n{joined}");
        }
        assert!(
            joined.contains("▸\nSALA ENCONTRADA"),
            "primeiro passo ativo: {joined}"
        );
        assert!(
            joined.contains("·\nCONEXÃO SEGURA") && joined.contains("·\nRECEBENDO VÍDEO"),
            "passos seguintes pendentes: {joined}"
        );

        app.watches[0].watch.test_set_progress(true, false, false);
        let joined = render(&mut app, &ctx);
        assert!(joined.contains("35%"), "sinalização 35%: {joined}");
        assert!(
            joined.contains("✓\nSALA ENCONTRADA")
                && joined.contains("▸\nCONEXÃO SEGURA")
                && joined.contains("·\nRECEBENDO VÍDEO"),
            "sinalização concluída avança o stepper: {joined}"
        );

        app.watches[0].watch.test_set_progress(true, true, false);
        let joined = render(&mut app, &ctx);
        assert!(joined.contains("70%"), "DTLS 70%: {joined}");
        assert!(
            joined.contains("✓\nSALA ENCONTRADA")
                && joined.contains("✓\nCONEXÃO SEGURA")
                && joined.contains("▸\nRECEBENDO VÍDEO"),
            "DTLS concluído ativa o recebimento: {joined}"
        );

        app.watches[0].watch.test_set_progress(true, true, true);
        let joined = render(&mut app, &ctx);
        assert!(joined.contains("100%"), "primeiro quadro 100%: {joined}");
        assert!(
            joined.contains("✓\nSALA ENCONTRADA")
                && joined.contains("✓\nCONEXÃO SEGURA")
                && joined.contains("✓\nRECEBENDO VÍDEO"),
            "primeiro quadro conclui o stepper: {joined}"
        );

        click_text(&ctx, |ui| app.watch_conectando(ui), "CANCELAR");
        assert!(app.watches.is_empty());
        assert_eq!(app.nav, Intencao::Inicio);
    }

    #[test]
    fn erro_v2_footer_sair_abandons_room_and_stops_discovery() {
        use crate::relay::simulated_broker::SimulatedBroker;
        let broker = SimulatedBroker::start();
        let mut app = App::test_fixture();
        app.cfg.brokers = vec![broker.url()];
        app.nav = Intencao::Assistir;
        let link = "instscreen://sala/sala-erro-sair#t=TokenErroSair123";
        let stream = inert_stream(
            &mut app,
            link,
            Phase::Ended {
                title: "Não deu para conectar".into(),
                text: "Nenhum dos dois lados tem IPv6; NAT restritivo ou firewall bloqueou a conexão direta (CGNAT).".into(),
            },
        );
        stream.watch.test_initial_ice_failure();
        app.watches.push(stream);
        app.focus = 0;
        app.watch_link = link.to_string();
        assert!(!app.watch_link.is_empty());
        app.ensure_discovery(Some(link.to_string()));
        assert!(app.discovery.is_some());
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(
            joined.contains("SAIR"),
            "Tela 07 oferece SAIR no rodapé: {joined}"
        );

        click_text(&ctx, |ui| app.watch_erro(ui), "SAIR");
        assert!(app.watches.is_empty(), "SAIR encerra a recepção");
        assert!(app.discovery.is_none(), "SAIR encerra a descoberta");
        assert!(app.watch_link.is_empty(), "SAIR limpa o link");
        assert_eq!(app.nav, Intencao::Inicio);
        assert_eq!(app.tela(), Tela::Inicio);
    }

    #[test]
    fn erro_v2_pre_sdp_failure_uses_signaling_copy_not_ice_network_blame() {
        let render = |title: &str, text: &str, before_sdp: bool| {
            let mut app = App::test_fixture();
            app.cfg.brokers.clear();
            app.nav = Intencao::Assistir;
            let stream = inert_stream(
                &mut app,
                "instscreen://sala/sala-pre-sdp#t=TokenPreSdp123",
                Phase::Ended {
                    title: title.into(),
                    text: text.into(),
                },
            );
            if before_sdp {
                stream.watch.test_before_sdp();
            }
            app.watches.push(stream);
            app.focus = 0;
            let ctx = fresh_ctx();
            let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
            (app, ctx, rendered_texts(&out).join("\n"))
        };

        let rejected_text = format!(
            "{} (SDP: oferta inválida)",
            crate::viewer::SDP_REJECTED_DESCRIPTION
        );
        let (mut app, ctx, rejected) = render(
            "Não foi possível falar com quem transmite",
            &rejected_text,
            true,
        );
        assert!(
            rejected.contains("CÓDIGO: SDP-REJECTED"),
            "código de rejeição SDP preservado: {rejected}"
        );
        assert!(
            rejected.contains("Sinalização P2P"),
            "PROTOCOLO não força ICE em falha pré-SDP: {rejected}"
        );
        assert!(
            rejected.contains("convite ou a versão do Instscreen"),
            "explicação humana coerente com recusa SDP: {rejected}"
        );
        assert!(
            !rejected.contains("Quem transmite recusou"),
            "recusa SDP usa copy neutra, sem culpar só o transmissor: {rejected}"
        );
        for forbidden in [
            "WebRTC P2P (ICE)",
            "A rede de vocês dois não deixou",
            "Desative VPN",
        ] {
            assert!(
                !rejected.contains(forbidden),
                "falha pré-SDP não pode ser atribuída a bloqueio ICE/rede ({forbidden}): {rejected}"
            );
        }
        click_text(&ctx, |ui| app.watch_erro(ui), "Como resolver");
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let opened = rendered_texts(&out).join("\n");
        assert!(opened.contains("Peça um convite novo"), "{opened}");
        assert!(
            !opened.contains("Desative VPN") && !opened.contains("firewall que bloqueiem UDP"),
            "orientações de sinalização não falam em VPN/UDP: {opened}"
        );

        let (mut app, ctx, signaling) = render(
            "Não foi possível falar com quem transmite",
            "O serviço de sinalização não respondeu. A transmissão pode ter parado, ou o link é antigo. (tempo esgotado aguardando SUBACK)",
            true,
        );
        assert!(signaling.contains("Sinalização P2P"), "{signaling}");
        assert!(
            signaling.contains("A sala não conseguiu trocar as informações de conexão"),
            "explicação humana de erro de sinalização: {signaling}"
        );
        assert!(!signaling.contains("WebRTC P2P (ICE)"), "{signaling}");
        assert!(
            !signaling.contains("A rede de vocês dois não deixou"),
            "{signaling}"
        );
        click_text(&ctx, |ui| app.watch_erro(ui), "Como resolver");
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let opened = rendered_texts(&out).join("\n");
        assert!(opened.contains("Peça um convite novo"), "{opened}");
        assert!(!opened.contains("Desative VPN"), "{opened}");

        let (_, _, refused) = render("Não deu para entrar", "A sala está cheia.", false);
        assert!(
            refused.contains("Sinalização P2P"),
            "recusa antes do SDP não usa rótulo ICE: {refused}"
        );
        assert!(
            refused.contains("entrada na sala não foi concluída"),
            "explicação humana de recusa na entrada: {refused}"
        );
        assert!(!refused.contains("WebRTC P2P (ICE)"), "{refused}");
        assert!(
            !refused.contains("A rede de vocês dois não deixou"),
            "{refused}"
        );

        let (_, _, ended) = render(
            "A transmissão terminou",
            "Quem transmite parou, te removeu da sala, ou a conexão caiu.",
            false,
        );
        assert!(
            ended.contains("A transmissão terminou."),
            "fim de transmissão tem explicação própria: {ended}"
        );
        assert!(
            !ended.contains("antes de a conexão ficar pronta"),
            "fim de transmissão não presume que a conexão nunca ficou pronta: {ended}"
        );
        assert!(!ended.contains("WebRTC P2P (ICE)"), "{ended}");
        assert!(ended.contains("PROTOCOLO"), "{ended}");
        assert!(ended.contains("P2P"), "{ended}");
        assert!(
            !ended.contains("A rede de vocês dois não deixou"),
            "{ended}"
        );
    }

    #[test]
    fn erro_v2_shows_ice_diagnostic_columns_and_actions() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let link = "instscreen://sala/sala-erro-v2#t=TokenErroV2123";
        let stream = inert_stream(
            &mut app,
            link,
            Phase::Ended {
                title: "Não deu para conectar".into(),
                text: "Nenhum dos dois lados tem IPv6; NAT restritivo ou firewall bloqueou a conexão direta (CGNAT).".into(),
            },
        );
        stream.watch.test_initial_ice_failure();
        app.watches.push(stream);
        app.focus = 0;
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let joined = rendered_texts(&out).join("\n");
        for needle in [
            "INSTSCREEN",
            "SALA:",
            "sala-erro-v2",
            "SEM CONEXÃO",
            "NÃO DEU PARA CONECTAR",
            "CÓDIGO: ICE-TIMEOUT · 1 TENTATIVA",
            "PROTOCOLO",
            "WebRTC P2P (ICE)",
            "FALHA",
            "Nenhum dos dois lados tem IPv6",
            "SALA",
            "TENTAR DE NOVO",
            "COMO RESOLVER",
            "DIAGNÓSTICO P2P · SEM SERVIDOR",
            super::APP_VERSION,
        ] {
            assert!(joined.contains(needle), "faltou {needle:?} em:\n{joined}");
        }
        let protocolo = find_text_rect(&out, "PROTOCOLO").expect("coluna PROTOCOLO");
        let falha = find_text_rect(&out, "FALHA").expect("coluna FALHA");
        let sala = find_text_rect(&out, "SALA").expect("coluna SALA");
        assert!(
            protocolo.left() < falha.left() && falha.left() < sala.left(),
            "diagnóstico em 3 colunas: {protocolo:?} {falha:?} {sala:?}"
        );
        assert!(
            (protocolo.center().y - falha.center().y).abs() < 4.0
                && (falha.center().y - sala.center().y).abs() < 4.0,
            "cabeçalhos das colunas alinhados: {protocolo:?} {falha:?} {sala:?}"
        );
        assert!(
            !joined.contains("Desative VPN"),
            "orientações começam recolhidas: {joined}"
        );

        click_text(&ctx, |ui| app.watch_erro(ui), "Como resolver");
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let opened = rendered_texts(&out).join("\n");
        assert!(
            opened.contains("Desative VPN"),
            "COMO RESOLVER exibe orientações de resolução: {opened}"
        );

        click_text(&ctx, |ui| app.watch_erro(ui), "Tentar de novo");
        assert_eq!(
            app.watches[0].watch.connection_status().state,
            ConnectionState::Trying { attempt: 2 }
        );
        assert_eq!(app.tela(), Tela::Conectando);
    }

    #[test]
    fn waiting_status_line_reports_last_live_when_known() {
        assert_eq!(format_last_live(1_000, None), "—");
        assert_eq!(format_last_live(1_000, Some(970)), "AGORA");
        assert_eq!(format_last_live(4_000, Some(1_000)), "HÁ 50 MIN");
        assert_eq!(format_last_live(10_000, Some(1_000)), "HÁ 2 H");
        assert_eq!(format_last_live(200_000, Some(1_000)), "HÁ 2 DIAS");
        assert_eq!(
            waiting_status_line(1_000, None),
            "VERIFICANDO SALA · ÚLTIMA VEZ AO VIVO: —"
        );
    }

    fn inert_stream(app: &mut App, link: &str, phase: Phase) -> Stream {
        let watch = Watch::test_watch("w-teste:", app.decode_budget.clone());
        *watch.phase.lock().unwrap() = phase;
        Stream {
            link: link.to_string(),
            room_link: link.to_string(),
            target: None,
            watch,
            views: [VideoView::default(), VideoView::default()],
            volume: 1.0,
            muted: false,
            focus_kind: TrackKind::Screen,
            prev_kind: TrackKind::Screen,
        }
    }

    fn run_ui(
        ctx: &eframe::egui::Context,
        events: Vec<eframe::egui::Event>,
        draw: impl FnMut(&mut eframe::egui::Ui),
    ) -> eframe::egui::FullOutput {
        run_ui_sized(ctx, vec2(1280.0, 720.0), events, draw)
    }

    fn run_ui_sized(
        ctx: &eframe::egui::Context,
        size: Vec2,
        events: Vec<eframe::egui::Event>,
        mut draw: impl FnMut(&mut eframe::egui::Ui),
    ) -> eframe::egui::FullOutput {
        let input = eframe::egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| draw(ui));
        });
        output.textures_delta.clear();
        output
    }

    fn walk_shapes(shape: &eframe::egui::Shape, visit: &mut impl FnMut(&str, Rect)) {
        match shape {
            eframe::egui::Shape::Text(t) => {
                let rect = t.galley.rect.translate(t.pos.to_vec2());
                visit(t.galley.text(), rect);
            }
            eframe::egui::Shape::Vec(v) => {
                for s in v {
                    walk_shapes(s, visit);
                }
            }
            _ => {}
        }
    }

    fn rendered_texts(output: &eframe::egui::FullOutput) -> Vec<String> {
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk_shapes(&clipped.shape, &mut |text, _| texts.push(text.to_string()));
        }
        texts
    }

    fn find_text_rect(output: &eframe::egui::FullOutput, needle: &str) -> Option<Rect> {
        let needle_lower = needle.to_lowercase();
        let mut exact = None;
        let mut partial = None;
        for clipped in &output.shapes {
            walk_shapes(&clipped.shape, &mut |text, rect| {
                let lower = text.to_lowercase();
                if exact.is_none() && lower.trim() == needle_lower {
                    exact = Some(rect);
                } else if partial.is_none() && lower.contains(&needle_lower) {
                    partial = Some(rect);
                }
            });
        }
        exact.or(partial)
    }

    fn find_text_rect_and_clip(
        output: &eframe::egui::FullOutput,
        needle: &str,
    ) -> Option<(Rect, Rect)> {
        let needle_lower = needle.to_lowercase();
        let mut exact = None;
        let mut partial = None;
        for clipped in &output.shapes {
            walk_shapes(&clipped.shape, &mut |text, rect| {
                let lower = text.to_lowercase();
                if exact.is_none() && lower.trim() == needle_lower {
                    exact = Some((rect, clipped.clip_rect));
                } else if partial.is_none() && lower.contains(&needle_lower) {
                    partial = Some((rect, clipped.clip_rect));
                }
            });
        }
        exact.or(partial)
    }

    fn rect_inside(inner: Rect, outer: Rect) -> bool {
        inner.min.x >= outer.min.x - 0.01
            && inner.max.x <= outer.max.x + 0.01
            && inner.min.y >= outer.min.y - 0.01
            && inner.max.y <= outer.max.y + 0.01
    }

    fn click_text(
        ctx: &eframe::egui::Context,
        draw: impl FnMut(&mut eframe::egui::Ui),
        needle: &str,
    ) {
        click_text_sized(ctx, vec2(1280.0, 720.0), draw, needle);
    }

    fn click_text_sized(
        ctx: &eframe::egui::Context,
        size: Vec2,
        mut draw: impl FnMut(&mut eframe::egui::Ui),
        needle: &str,
    ) {
        let out = run_ui_sized(ctx, size, vec![], &mut draw);
        let pos = find_text_rect(&out, needle)
            .unwrap_or_else(|| panic!("texto {needle:?} não renderizou"))
            .center();
        run_ui_sized(
            ctx,
            size,
            vec![
                eframe::egui::Event::PointerMoved(pos),
                eframe::egui::Event::PointerButton {
                    pos,
                    button: eframe::egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
            &mut draw,
        );
        run_ui_sized(
            ctx,
            size,
            vec![eframe::egui::Event::PointerButton {
                pos,
                button: eframe::egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            &mut draw,
        );
    }

    #[test]
    fn second_internet_invite_restarts_discovery_and_reception() {
        use crate::relay::simulated_broker::SimulatedBroker;
        use crate::relay::{
            PRESENCE_TTL_SECS, PresenceKind, PresenceNotice, new_presence_instance,
        };
        const FIRST: &str = "instscreen://sala/sala-segunda-um#t=TokenSegundaUm123";
        const SECOND: &str = "instscreen://sala/sala-segunda-dois#t=TokenSegundaDois123";
        let broker = SimulatedBroker::start();
        let mut app = App::test_fixture();
        app.cfg.brokers = vec![broker.url()];
        app.nav = Intencao::Assistir;
        app.watch_link = FIRST.to_string();
        app.ensure_discovery(Some(FIRST.to_string()));
        let now = crate::platform::clock::now_secs();
        let live_first = PresenceNotice {
            instance: new_presence_instance(),
            connection: 1,
            revision: 1,
            kind: PresenceKind::Live,
            expires_at: now + PRESENCE_TTL_SECS,
        };
        app.discovery
            .as_ref()
            .expect("discovery da primeira sala")
            .registry
            .lock()
            .unwrap()
            .note(true, &live_first, now);
        let first_watch = inert_stream(&mut app, FIRST, Phase::Connecting("Falando…".into()));
        app.watches.push(first_watch);
        app.focus = 0;
        assert_eq!(app.tela(), Tela::Conectando);

        app.watch_link = SECOND.to_string();
        let ctx = eframe::egui::Context::default();
        assert!(app.start_watch(&ctx));
        assert!(app.watches.is_empty(), "recepção da sala anterior fecha");
        assert_eq!(app.discovery_link.as_deref(), Some(SECOND));
        assert!(
            app.discovery
                .as_ref()
                .expect("discovery da segunda sala")
                .registry
                .lock()
                .unwrap()
                .origins(now)
                .is_empty(),
            "presença Live da sala anterior não pode ser reaproveitada"
        );
        assert_eq!(app.tela(), Tela::Aguardando);

        let live_second = PresenceNotice {
            instance: new_presence_instance(),
            connection: 1,
            revision: 1,
            kind: PresenceKind::Live,
            expires_at: now + PRESENCE_TTL_SECS,
        };
        app.discovery
            .as_ref()
            .expect("discovery da segunda sala")
            .registry
            .lock()
            .unwrap()
            .note(true, &live_second, now);
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let _ = run_ui(&ctx, vec![], |ui| app.watch_aguardando(ui));
        assert_eq!(app.watches.len(), 1, "Live da segunda sala abre 2.2");
        assert_eq!(app.watches[0].room_link, SECOND);
        assert_eq!(app.tela(), Tela::Conectando);
    }

    #[test]
    fn online_presence_is_not_last_live_and_live_event_opens_connecting() {
        use crate::relay::simulated_broker::SimulatedBroker;
        use crate::relay::{
            PRESENCE_TTL_SECS, PresenceKind, PresenceNotice, new_presence_instance,
        };
        let broker = SimulatedBroker::start();
        let mut app = App::test_fixture();
        app.cfg.brokers = vec![broker.url()];
        app.nav = Intencao::Assistir;
        let link = "instscreen://sala/sala-online-presenca#t=TokenOnline123";
        app.watch_link = link.to_string();
        app.ensure_discovery(Some(link.to_string()));
        let now = crate::platform::clock::now_secs();
        let instance = new_presence_instance();
        let online = PresenceNotice {
            instance: instance.clone(),
            connection: 1,
            revision: 1,
            kind: PresenceKind::Online,
            expires_at: now + PRESENCE_TTL_SECS,
        };
        app.discovery
            .as_ref()
            .expect("discovery")
            .registry
            .lock()
            .unwrap()
            .note(true, &online, now);
        let ctx = eframe::egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let out = run_ui(&ctx, vec![], |ui| app.watch_aguardando(ui));
        let texts = rendered_texts(&out);
        assert!(
            texts.iter().any(|t| t.contains("ÚLTIMA VEZ AO VIVO: —")),
            "Online não é episódio Live: {texts:?}"
        );
        assert!(app.watches.is_empty(), "Online não abre 2.2");
        assert_eq!(app.tela(), Tela::Aguardando);

        let live = PresenceNotice {
            instance,
            connection: 1,
            revision: 2,
            kind: PresenceKind::Live,
            expires_at: now + PRESENCE_TTL_SECS,
        };
        app.discovery
            .as_ref()
            .expect("discovery")
            .registry
            .lock()
            .unwrap()
            .note(true, &live, now);
        let _ = run_ui(&ctx, vec![], |ui| app.watch_aguardando(ui));
        assert_eq!(app.watches.len(), 1, "transição para Live abre 2.2");
        assert_eq!(app.tela(), Tela::Conectando);
    }

    #[test]
    fn overlay_hides_after_three_seconds_even_with_pointer_stationary_on_bar() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-overlay#t=TokenOverlay123",
            Phase::Live,
        );
        app.watches.push(stream);
        app.focus = 0;
        let ctx = eframe::egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let bar_pos = pos2(640.0, 690.0);
        let out = run_ui(
            &ctx,
            vec![eframe::egui::Event::PointerMoved(bar_pos)],
            |ui| app.watch_assistindo(ui),
        );
        assert!(
            rendered_texts(&out)
                .iter()
                .any(|t| t.to_lowercase().contains("tela cheia")),
            "overlay appears with activity"
        );
        app.last_move = Instant::now() - Duration::from_secs(4);
        let stale = app.last_move;
        // Same pointer position, no delta: stationary over the bar.
        let out = run_ui(
            &ctx,
            vec![eframe::egui::Event::PointerMoved(bar_pos)],
            |ui| app.watch_assistindo(ui),
        );
        let texts = rendered_texts(&out);
        assert!(
            !texts
                .iter()
                .any(|t| t.to_lowercase().contains("tela cheia")),
            "overlay must hide after 3s with pointer stationary over bar: {texts:?}"
        );
        assert_eq!(
            app.last_move, stale,
            "stationary pointer over the bar must not refresh the idle timer"
        );
        let out = run_ui(
            &ctx,
            vec![eframe::egui::Event::PointerMoved(pos2(640.0, 640.0))],
            |ui| app.watch_assistindo(ui),
        );
        assert!(app.last_move > stale);
        assert!(
            rendered_texts(&out)
                .iter()
                .any(|t| t.to_lowercase().contains("tela cheia")),
            "moving the pointer shows the overlay again"
        );
    }

    #[test]
    fn watching_overlay_controls_volume_fullscreen_and_leave_work() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.cfg.stream_volume = 0.8;
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-controles#t=TokenControles123",
            Phase::Live,
        );
        app.watches.push(stream);
        app.focus = 0;
        app.sync_watch_volumes();
        let ctx = eframe::egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        // Linux maps Segoe PUA icons through `gl()`/`icon_glyph()`; click the glyph actually rendered.
        let volume_glyph = crate::app::theme::gl("\u{E767}").into_owned();
        let muted_glyph = crate::app::theme::gl("\u{E74F}").into_owned();
        let vol = |app: &App| {
            f32::from_bits(
                app.watches[0]
                    .watch
                    .volume
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        };
        assert!((vol(&app) - 0.8).abs() < 0.01);

        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            &volume_glyph,
        );
        assert!(app.watches[0].muted, "mute control mutes the stream");
        assert_eq!(vol(&app), 0.0, "muted stream volume reaches the watch");

        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            &muted_glyph,
        );
        assert!(!app.watches[0].muted, "unmute control restores audio");
        assert!((vol(&app) - 0.8).abs() < 0.01);

        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "Tela cheia",
        );
        assert!(app.fullscreen, "fullscreen control toggles fullscreen on");
        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "Sair da tela cheia",
        );
        assert!(!app.fullscreen, "fullscreen control toggles fullscreen off");

        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "Sair",
        );
        assert!(app.watches.is_empty(), "leave control closes the watch");
        assert_eq!(app.nav, Intencao::Inicio);
        assert_eq!(app.tela(), Tela::Inicio);
    }

    #[test]
    fn initial_failure_screen_shows_real_code_and_retry_restarts_clean_attempt() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-erro-retry#t=TokenErro123",
            Phase::Ended {
                title: "Não deu para conectar".into(),
                text: "Nenhum dos dois lados tem IPv6; NAT restritivo ou firewall bloqueou a conexão direta (CGNAT).".into(),
            },
        );
        stream.watch.test_initial_ice_failure();
        app.watches.push(stream);
        app.focus = 0;
        assert_eq!(app.tela(), Tela::Erro);
        let ctx = eframe::egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let rendered = rendered_texts(&out).join("\n");
        assert!(
            rendered.contains("CÓDIGO: ICE-TIMEOUT · 1 TENTATIVA"),
            "3.1 shows the real diagnostic code: {rendered}"
        );
        assert!(
            rendered.to_lowercase().contains("tentar de novo"),
            "3.1 shows the retry action: {rendered}"
        );

        click_text(&ctx, |ui| app.watch_erro(ui), "Tentar de novo");
        assert_eq!(
            app.watches[0].watch.connection_status().state,
            ConnectionState::Trying { attempt: 2 }
        );
        assert!(
            matches!(app.watches[0].watch.phase(), Phase::Connecting(_)),
            "retry leaves the error screen immediately for 2.2"
        );
        assert_eq!(app.tela(), Tela::Conectando);
    }

    #[test]
    fn retry_button_does_not_replace_auto_attempt_already_trying() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-auto-race#t=TokenRace123",
            Phase::Ended {
                title: "Não deu para conectar".into(),
                text: "falha inicial".into(),
            },
        );
        stream.watch.test_initial_ice_failure();
        assert_eq!(
            stream.watch.manual_retry(),
            crate::conexao::RetryAction::Start { attempt: 2 }
        );
        app.watches.push(stream);
        app.focus = 0;
        assert_eq!(
            app.watches[0].watch.connection_status().state,
            ConnectionState::Trying { attempt: 2 }
        );
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let rendered = rendered_texts(&out).join("\n");
        assert!(
            rendered.to_lowercase().contains("tentar de novo"),
            "3.1 still renders the retry action: {rendered}"
        );
        click_text(&ctx, |ui| app.watch_erro(ui), "Tentar de novo");
        let status = app.watches[0].watch.connection_status();
        assert_eq!(
            status.state,
            ConnectionState::Trying { attempt: 2 },
            "the active automatic attempt 2 must not be replaced by reconnect_stream"
        );
        assert!(
            status.diagnostic.is_some(),
            "preserved failed-attempt diagnostic proves the watch was not replaced"
        );
        assert!(
            matches!(app.watches[0].watch.phase(), Phase::Ended { .. }),
            "no fresh watch was spawned while the auto attempt is active"
        );
    }

    #[test]
    fn live_origin_initial_signal_failure_reaches_error_screen_with_retry() {
        use crate::relay::RoomDecision;
        use crate::viewer::{
            AttemptMeta, End, InternetRecovery, InternetRetryState, Link, end_phase,
            recover_internet_attempt_with_decision,
        };
        let mut connection = crate::conexao::Connection::new();
        let mut retry_state = InternetRetryState::default();
        let recovery = recover_internet_attempt_with_decision(
            &mut connection,
            Err((End::Signal("tempo esgotado".into()), false)),
            AttemptMeta::default(),
            Some(RoomDecision::Live),
            &mut retry_state,
            Instant::now(),
        );
        let InternetRecovery::Terminal(end) = recovery else {
            panic!("expected terminal error for live origin pre-SDP failure, got {recovery:?}");
        };
        let phase = end_phase(
            end,
            &Link::Internet {
                room: "sala".into(),
                token: "t".into(),
            },
        );
        assert!(matches!(phase, Phase::Ended { .. }));
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-live-erro#t=TokenLiveErro123",
            phase,
        );
        stream.watch.test_before_sdp();
        app.watches.push(stream);
        app.focus = 0;
        assert_eq!(app.tela(), Tela::Erro);
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let rendered = rendered_texts(&out).join("\n");
        assert!(
            rendered.contains("CÓDIGO:"),
            "3.1 shows the diagnostic code line: {rendered}"
        );
        assert!(
            rendered.to_lowercase().contains("tentar de novo"),
            "3.1 offers TENTAR DE NOVO: {rendered}"
        );
        assert!(
            rendered.contains("Não foi possível falar com quem transmite"),
            "{rendered}"
        );
    }

    #[test]
    fn terminal_failure_without_retry_schedule_still_offers_retry_action() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-terminal#t=TokenTerminal123",
            Phase::Ended {
                title: "Não foi possível falar com quem transmite".into(),
                text: "O serviço de sinalização não respondeu.".into(),
            },
        );
        app.watches.push(stream);
        app.focus = 0;
        let ctx = eframe::egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let rendered = rendered_texts(&out).join("\n");
        assert!(
            rendered.to_lowercase().contains("tentar de novo"),
            "3.1 must always offer TENTAR DE NOVO, even for terminal failures: {rendered}"
        );
    }

    #[test]
    fn presence_live_event_moves_waiting_screen_to_connecting() {
        use crate::relay::PresenceKind;
        use crate::relay::simulated_broker::SimulatedBroker;

        let broker = SimulatedBroker::start();
        let mut app = App::test_fixture();
        app.cfg.brokers = vec![broker.url()];
        app.nav = Intencao::Assistir;
        let link = "instscreen://sala/sala-presenca#t=TokenPresenca123456";
        app.watch_link = link.to_string();
        assert_eq!(app.tela(), Tela::Aguardando);
        app.ensure_discovery(Some(link.to_string()));
        let now = crate::platform::clock::now_secs();
        let notice = crate::relay::PresenceNotice {
            instance: crate::relay::new_presence_instance(),
            connection: 1,
            revision: 1,
            kind: PresenceKind::Live,
            expires_at: now + crate::relay::PRESENCE_TTL_SECS,
        };
        app.discovery
            .as_ref()
            .expect("discovery")
            .registry
            .lock()
            .unwrap()
            .note(true, &notice, now);

        let ctx = eframe::egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        let input = eframe::egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| {
                app.watch_aguardando(ui);
            });
        });
        output.textures_delta.clear();

        assert_eq!(app.watches.len(), 1, "live presence opens the watch");
        assert_eq!(app.tela(), Tela::Conectando);
        assert!(matches!(
            app.focused().expect("watch").watch.phase(),
            crate::viewer::Phase::Connecting(_)
        ));
    }

    fn seed_stats(
        watch: &Watch,
        kind: TrackKind,
        w: u32,
        h: u32,
        fps: f32,
        kbps: u32,
        rtt: Option<u32>,
    ) {
        let st = crate::viewer::WatchStats {
            w,
            h,
            fps,
            kbps,
            rtt_ms: rtt,
            ..Default::default()
        };
        *watch.track(kind).stats.lock().unwrap() = st.clone();
        if kind == TrackKind::Screen {
            *watch.stats.lock().unwrap() = st;
        }
    }

    fn fresh_ctx() -> eframe::egui::Context {
        let ctx = eframe::egui::Context::default();
        crate::app::theme::fonts(&ctx);
        crate::app::theme::style(&ctx);
        ctx
    }

    fn live_room(app: &mut App, n: usize, webcam: bool) {
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let before = app.watches.len();
        for i in 0..n {
            let s = inert_stream(
                app,
                &format!("instscreen://sala/sala-multi-{i}#t=Token{i}"),
                Phase::Live,
            );
            if webcam {
                s.watch.test_set_track_present(TrackKind::Webcam, true);
                seed_stats(&s.watch, TrackKind::Webcam, 640, 360, 30.0, 900, Some(30));
            }
            app.watches.push(s);
        }
        app.adopt_default_watch_layout(before);
        app.focus = 0;
        app.sync_sender_focus();
    }

    #[test]
    fn focus_layout_shows_thumbnails_webcams_pip_hint_and_real_quality() {
        let mut app = App::test_fixture();
        live_room(&mut app, 4, true);
        for (i, s) in app.watches.iter().enumerate() {
            let (w, h, fps, kbps, rtt) = if i == 0 {
                (1920, 1080, 60.0, 5000, Some(42))
            } else {
                (1280, 720, 30.0, 3000, Some(38))
            };
            seed_stats(&s.watch, TrackKind::Screen, w, h, fps, kbps, rtt);
        }
        app.watch_layout = super::WatchLayout::Focus;
        app.sync_sender_focus();
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        });
        let texts = rendered_texts(&out);
        let joined = texts.join("\n");
        assert!(
            texts.iter().any(|t| t == "FOCAR"),
            "FOCAR em cada miniatura: {texts:?}"
        );
        assert!(joined.contains("WEBCAMS"), "{joined}");
        assert!(
            joined.contains("CLIQUE NUMA MINIATURA PARA TROCAR O FOCO"),
            "{joined}"
        );
        assert!(joined.contains("TRANSMITIR TAMBÉM"), "{joined}");
        assert!(joined.contains("1080P60"), "{joined}");
        assert!(joined.contains("42 ms"), "{joined}");
        assert!(
            joined.contains("720P30"),
            "miniatura com qualidade real: {joined}"
        );
        assert!(
            joined.contains("360P30"),
            "webcams com qualidade real: {joined}"
        );

        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "FOCAR",
        );
        assert_eq!(app.focus, 1);
        assert_eq!(app.watch_layout, super::WatchLayout::Focus);
        assert_eq!(
            app.watches[1].watch.desired_layer(TrackKind::Screen),
            Some(Layer::High)
        );
        assert_eq!(
            app.watches[0].watch.desired_layer(TrackKind::Screen),
            Some(Layer::Low)
        );
    }

    #[test]
    fn transmit_also_opens_picker_while_there_is_room_and_blocks_at_four() {
        let mut app = App::test_fixture();
        live_room(&mut app, 3, false);
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        });
        assert!(
            rendered_texts(&out)
                .iter()
                .any(|t| t.contains("TRANSMITIR TAMBÉM"))
        );
        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "TRANSMITIR TAMBÉM",
        );
        assert_eq!(app.nav, Intencao::Escolher);
        assert_eq!(app.tela(), Tela::Escolher);

        app.nav = Intencao::Assistir;
        let fourth = inert_stream(
            &mut app,
            "instscreen://sala/sala-multi-3#t=Token3",
            Phase::Live,
        );
        app.watches.push(fourth);
        app.focus = 0;
        app.sync_sender_focus();
        let out = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        });
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("SALA CHEIA"), "{joined}");
        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "TRANSMITIR TAMBÉM",
        );
        assert_eq!(app.nav, Intencao::Assistir);
        assert_eq!(app.tela(), Tela::Assistindo);
        assert_eq!(app.watches.len(), 4);
    }

    #[test]
    fn focus_switch_between_three_origins_measures_under_one_second() {
        let mut app = App::test_fixture();
        live_room(&mut app, 3, false);
        app.watch_layout = super::WatchLayout::Focus;
        app.sync_sender_focus();
        let ctx = fresh_ctx();
        let started = Instant::now();
        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "FOCAR",
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "troca de estado do foco em <1 s: {:?}",
            started.elapsed()
        );
        assert_eq!(app.focus, 1);
        assert_eq!(
            app.watches[1].watch.desired_layer(TrackKind::Screen),
            Some(Layer::High)
        );
        assert_eq!(
            app.watches[1].watch.desired_layer(TrackKind::Webcam),
            Some(Layer::Low)
        );
        assert_eq!(
            app.watches[0].watch.desired_layer(TrackKind::Screen),
            Some(Layer::Low)
        );
        assert_eq!(
            app.watches[2].watch.desired_layer(TrackKind::Screen),
            Some(Layer::Low)
        );
        app.watches[1].watch.test_complete_pending_focus_switch(
            TrackKind::Screen,
            crate::stats::FocusWait::Immediate,
        );
        let (immediate, limited) = app.watches[1].watch.focus_latencies(TrackKind::Screen);
        let measured = immediate.expect("medido");
        assert!(measured < Duration::from_secs(1), "meta <1 s: {measured:?}");
        assert!(
            measured <= started.elapsed(),
            "a latência medida precisa caber no tempo real desde o clique, sem valor injetado"
        );
        assert_eq!(limited, None);
        assert_eq!(
            app.watches[1].watch.focus_pending_wait(TrackKind::Screen),
            None,
            "a medição pendente foi concluída pelo contrato real do tracker"
        );
    }

    #[test]
    fn enlarged_webcam_keeps_screen_pip_and_returns_preserving_focus() {
        let mut app = App::test_fixture();
        live_room(&mut app, 2, true);
        for s in &app.watches {
            seed_stats(
                &s.watch,
                TrackKind::Screen,
                1920,
                1080,
                60.0,
                5000,
                Some(42),
            );
            seed_stats(
                &s.watch,
                TrackKind::Webcam,
                1920,
                1080,
                30.0,
                2500,
                Some(40),
            );
        }
        app.watch_layout = super::WatchLayout::Grid;
        app.sync_sender_focus();
        let ctx = fresh_ctx();
        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "Tela 1 · webcam",
        );
        assert_eq!(app.focus, 0);
        assert_eq!(app.watches[0].focus_kind, TrackKind::Webcam);
        assert_eq!(app.watch_layout, super::WatchLayout::Focus);
        let out = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        });
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("CAM · TELA 1"), "{joined}");
        assert!(joined.contains("TROCANDO QUALIDADE…"), "{joined}");
        assert!(joined.contains("1080P30 · CAMADA ALTA"), "{joined}");
        assert!(joined.contains("TELA · TELA 1"), "PiP da tela: {joined}");
        assert!(joined.contains("VOLTAR PARA A TELA"), "{joined}");
        assert!(joined.contains("TRANSMISSÕES · 2 ATIVAS"), "{joined}");
        assert!(joined.contains("WEBCAMS · 360P30"), "{joined}");
        assert!(joined.contains("ÁUDIO · TELA 1 · 100%"), "{joined}");
        assert!(joined.contains("TELA CHEIA"), "{joined}");
        assert!(joined.contains("SAIR"), "{joined}");

        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "VOLTAR PARA A TELA",
        );
        assert_eq!(app.focus, 0);
        assert_eq!(app.watches[0].focus_kind, TrackKind::Screen);
        assert_eq!(app.watch_layout, super::WatchLayout::Focus);
        assert_eq!(
            app.watches[0].watch.desired_layer(TrackKind::Screen),
            Some(Layer::High)
        );
        assert_eq!(
            app.watches[0].watch.desired_layer(TrackKind::Webcam),
            Some(Layer::Low)
        );
        let out = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        });
        assert!(
            !rendered_texts(&out)
                .iter()
                .any(|t| t.contains("VOLTAR PARA A TELA")),
            "botão de retorno some ao voltar para a tela"
        );
    }

    #[test]
    fn sound_quality_panel_shows_real_quality_and_per_origin_volume() {
        let mut app = App::test_fixture();
        live_room(&mut app, 3, true);
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            1920,
            1080,
            60.0,
            5000,
            Some(42),
        );
        seed_stats(
            &app.watches[1].watch,
            TrackKind::Screen,
            1280,
            720,
            30.0,
            3000,
            Some(35),
        );
        seed_stats(
            &app.watches[2].watch,
            TrackKind::Screen,
            1280,
            720,
            30.0,
            3000,
            Some(38),
        );
        app.watch_layout = super::WatchLayout::Focus;
        app.watches[1].volume = 0.6;
        app.watches[2].muted = true;
        app.cfg.stream_volume = 1.0;
        app.sync_watch_volumes();
        app.sync_sender_focus();
        app.watches[0]
            .watch
            .test_prove_layer(TrackKind::Screen, Layer::High);
        let ctx = fresh_ctx();
        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "SOM",
        );
        let out = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        });
        let joined = rendered_texts(&out).join("\n");
        for needle in [
            "SOM E QUALIDADE",
            "VOLUME POR STREAMER",
            "3 CANAIS",
            "TELA 1",
            "EM FOCO · TOCANDO",
            "100%",
            "60%",
            "0% · MUDO",
            "QUALIDADE",
            "TELA EM FOCO",
            "1080P60 · CAMADA ALTA",
            "MINIATURAS",
            "720P30",
            "WEBCAMS",
            "360P30",
            "5.0 Mbps",
            "42 ms",
            "DECODIFICAÇÃO",
        ] {
            assert!(joined.contains(needle), "faltou {needle:?} em:\n{joined}");
        }

        // Valores mudam com os dados reais (nada chumbado).
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            1920,
            1080,
            50.0,
            1500,
            Some(77),
        );
        app.watches[0]
            .watch
            .test_prove_layer(TrackKind::Screen, Layer::Low);
        let out = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        });
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("1080P50 · CAMADA BAIXA"), "{joined}");
        assert!(joined.contains("1.5 Mbps"), "{joined}");
        assert!(joined.contains("77 ms"), "{joined}");
        assert!(!joined.contains("CAMADA ALTA"), "{joined}");

        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "×",
        );
        let out = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        });
        assert!(
            !rendered_texts(&out)
                .iter()
                .any(|t| t.contains("VOLUME POR STREAMER")),
            "painel fecha no ×"
        );
    }

    #[test]
    fn per_origin_volume_and_mute_reach_each_watch_playback_gain() {
        let mut app = App::test_fixture();
        live_room(&mut app, 3, false);
        app.cfg.stream_volume = 1.0;
        app.sync_watch_volumes();
        let ctx = fresh_ctx();
        let gain = |app: &App, i: usize| {
            f32::from_bits(
                app.watches[i]
                    .watch
                    .volume
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        };
        app.apply_stream_actions(
            &ctx,
            vec![
                StreamAction::SetVolume(1, 0.6),
                StreamAction::SetVolume(2, 0.35),
                StreamAction::ToggleMute(2),
            ],
        );
        assert!((gain(&app, 0) - 1.0).abs() < 1e-6);
        assert!((gain(&app, 1) - 0.6).abs() < 1e-6);
        assert_eq!(gain(&app, 2), 0.0);
        assert!(app.watches[2].muted);

        app.cfg.stream_volume = 0.5;
        app.sync_watch_volumes();
        assert!((gain(&app, 0) - 0.5).abs() < 1e-6);
        assert!((gain(&app, 1) - 0.3).abs() < 1e-6);
        assert_eq!(gain(&app, 2), 0.0);

        app.apply_stream_actions(&ctx, vec![StreamAction::SetVolume(2, 0.4)]);
        assert!(!app.watches[2].muted);
        assert!((gain(&app, 2) - 0.2).abs() < 1e-6);
        assert!((gain(&app, 0) - 0.5).abs() < 1e-6);
        assert!((gain(&app, 1) - 0.3).abs() < 1e-6);
    }

    fn hot_room_costs(owner: &str) -> Vec<crate::stats::TrackCost> {
        vec![
            crate::stats::TrackCost {
                key: format!("{owner}tela"),
                is_focus: false,
                decode_ms: 240.0 / 60.0,
                fps: 60.0,
                proven: None,
            },
            crate::stats::TrackCost {
                key: format!("{owner}webcam"),
                is_focus: false,
                decode_ms: 360.0 / 60.0,
                fps: 60.0,
                proven: None,
            },
        ]
    }

    #[test]
    fn modo_leve_notice_in_26_first_steps_and_32_card_only_last() {
        use crate::stats::ModoLeveStep;
        let mut app = App::test_fixture();
        live_room(&mut app, 2, true);
        // Miniatura real já na camada baixa 360p30 para o aviso ser fiel.
        seed_stats(
            &app.watches[1].watch,
            TrackKind::Screen,
            640,
            360,
            30.0,
            1200,
            Some(35),
        );
        let budget = app.decode_budget.clone();
        budget.enable_modo_leve_ladder();
        let session = budget.begin_owner_session("w-teste:");
        budget.set_focus_key(Some("w-teste:tela".to_string()));
        let ctx = fresh_ctx();
        let costs = hot_room_costs("w-teste:");
        let render = |app: &mut App, ctx: &eframe::egui::Context| {
            let out = run_ui(ctx, vec![], |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            });
            rendered_texts(&out).join("\n")
        };

        let first = budget.publish_at("w-teste:", session, costs.clone(), Instant::now());
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        assert_eq!(first.level, crate::stats::DecodeLevel::ThumbnailsPaused);
        click_text(
            &ctx,
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
            "SOM",
        );
        let joined = render(&mut app, &ctx);
        assert!(
            joined.contains(
                "PC NO LIMITE — MINIATURAS EM QUALIDADE MENOR PARA MANTER O FOCO EM 1080P60"
            ),
            "{joined}"
        );
        assert!(joined.contains("MINIATURAS DE TELA EM 360P30"), "{joined}");
        assert!(!joined.contains("MODO LEVE ATIVADO"), "{joined}");
        assert!(
            !joined.to_uppercase().contains("VOLTAR PARA 1080P60"),
            "{joined}"
        );

        let second = budget.publish_at("w-teste:", session, costs.clone(), Instant::now());
        assert_eq!(
            budget.modo_leve_step(),
            ModoLeveStep::ThumbnailsWebcamsPaused
        );
        assert_eq!(second.paused_keys, vec!["w-teste:webcam"]);
        let joined = render(&mut app, &ctx);
        assert!(joined.contains("PC NO LIMITE"), "{joined}");
        assert!(
            joined.contains("WEBCAMS DAS MINIATURAS PAUSADAS"),
            "{joined}"
        );
        assert!(!joined.contains("MODO LEVE ATIVADO"), "{joined}");
        assert!(
            !joined.to_uppercase().contains("VOLTAR PARA 1080P60"),
            "{joined}"
        );

        let last = budget.publish_at("w-teste:", session, costs, Instant::now());
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::FocusReduced);
        assert!(last.reduce_focus);
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            640,
            360,
            30.0,
            2500,
            Some(42),
        );
        app.watches[0]
            .watch
            .test_prove_layer(TrackKind::Screen, crate::media::encoder::Layer::Low);
        let joined = render(&mut app, &ctx);
        assert!(joined.contains("MODO LEVE ATIVADO"), "{joined}");
        assert!(
            joined.contains("Seu PC estava sofrendo, então caímos para 360p30 para não travar."),
            "{joined}"
        );
        assert!(!joined.contains("720p30"), "{joined}");
        assert!(
            joined.to_uppercase().contains("VOLTAR PARA 1080P60"),
            "{joined}"
        );
        assert!(
            !joined.contains("PC NO LIMITE"),
            "3.2 substitui o aviso da 2.6: {joined}"
        );
    }

    #[test]
    fn modo_leve_card_requires_focused_screen_confirmed_reduction() {
        use crate::stats::ModoLeveStep;
        let mut app = App::test_fixture();
        live_room(&mut app, 2, true);
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            1920,
            1080,
            60.0,
            5000,
            Some(42),
        );
        let budget = app.decode_budget.clone();
        budget.enable_modo_leve_ladder();
        let session = budget.begin_owner_session("w-teste:");
        budget.set_focus_key(Some("w-teste:tela".to_string()));
        let costs = hot_room_costs("w-teste:");
        for _ in 0..3 {
            budget.publish_at("w-teste:", session, costs.clone(), Instant::now());
        }
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::FocusReduced);
        let ctx = fresh_ctx();
        let render = |app: &mut App, ctx: &eframe::egui::Context| {
            let out = run_ui(ctx, vec![], |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            });
            rendered_texts(&out).join("\n")
        };

        let joined = render(&mut app, &ctx);
        assert!(
            !joined.contains("MODO LEVE ATIVADO"),
            "focus still decoding 1080p60 while awaiting the low keyframe: {joined}"
        );
        assert!(!joined.contains("caímos para 360p30"), "{joined}");

        app.watches[0].focus_kind = TrackKind::Webcam;
        let joined = render(&mut app, &ctx);
        assert!(
            !joined.contains("MODO LEVE ATIVADO"),
            "webcam focus has a 360p30 low layer, not the screen card: {joined}"
        );
        assert!(
            !joined.contains("360p30") && !joined.contains("720p30"),
            "must never announce a reduced screen card for a webcam: {joined}"
        );

        app.watches[0].focus_kind = TrackKind::Screen;
        app.watches[0]
            .watch
            .test_prove_layer(TrackKind::Screen, crate::media::encoder::Layer::Low);
        // 720p30 ainda não é a baixa 360p30 final: não pode confirmar 3.2.
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            1280,
            720,
            30.0,
            2500,
            Some(42),
        );
        let joined = render(&mut app, &ctx);
        assert!(
            !joined.contains("MODO LEVE ATIVADO"),
            "720p30 não confirma a camada baixa 360p30 do último degrau: {joined}"
        );
        // 360p60 tampouco: a baixa real entrega 30 fps.
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            640,
            360,
            60.0,
            2500,
            Some(42),
        );
        let joined = render(&mut app, &ctx);
        assert!(
            !joined.contains("MODO LEVE ATIVADO"),
            "360p60 não é a cadência da camada baixa 360p30: {joined}"
        );
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            640,
            360,
            30.0,
            2500,
            Some(42),
        );
        let joined = render(&mut app, &ctx);
        assert!(
            joined.contains("MODO LEVE ATIVADO"),
            "focused screen confirmed real 360p30 low layer frames: {joined}"
        );
        assert!(joined.contains("caímos para 360p30"), "{joined}");
        assert!(!joined.contains("720p30"), "{joined}");
    }

    #[test]
    fn modo_leve_voltar_1080p60_suspends_until_leaving_watch() {
        use crate::stats::{DecodeLevel, ModoLeveStep};
        let mut app = App::test_fixture();
        live_room(&mut app, 2, true);
        let budget = app.decode_budget.clone();
        budget.enable_modo_leve_ladder();
        let session = budget.begin_owner_session("w-teste:");
        budget.set_focus_key(Some("w-teste:tela".to_string()));
        let ctx = fresh_ctx();
        let costs = hot_room_costs("w-teste:");
        for _ in 0..3 {
            budget.publish_at("w-teste:", session, costs.clone(), Instant::now());
        }
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::FocusReduced);
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            640,
            360,
            30.0,
            2500,
            Some(42),
        );
        app.watches[0]
            .watch
            .test_prove_layer(TrackKind::Screen, crate::media::encoder::Layer::Low);
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };
        click_text(&ctx, |ui| draw(&mut app, ui), "VOLTAR PARA 1080p60");
        assert!(budget.manual_override_active());
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Normal);

        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(!joined.contains("MODO LEVE ATIVADO"), "{joined}");
        assert!(
            !joined.to_uppercase().contains("VOLTAR PARA 1080P60"),
            "{joined}"
        );

        // Enquanto assiste, o automático fica suspenso mesmo sob sobrecarga.
        for _ in 0..3 {
            let plan = budget.publish_at("w-teste:", session, costs.clone(), Instant::now());
            assert_eq!(plan.level, DecodeLevel::Normal);
            assert!(plan.paused_keys.is_empty());
            assert!(!plan.reduce_focus);
        }
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Normal);

        // Sair da tela de assistir encerra o override e a próxima sessão degrada.
        app.leave_watching(&ctx);
        assert!(app.watches.is_empty());
        assert!(!budget.manual_override_active());
        let next = budget.begin_owner_session("w-nova:");
        budget.set_focus_key(Some("w-nova:tela".to_string()));
        let fresh = budget.publish_at(
            "w-nova:",
            next,
            vec![crate::stats::TrackCost {
                key: "w-nova:tela".to_string(),
                is_focus: false,
                decode_ms: 600.0 / 60.0,
                fps: 60.0,
                proven: None,
            }],
            Instant::now(),
        );
        assert_eq!(fresh.level, DecodeLevel::ThumbnailsPaused);
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
    }

    #[test]
    fn software_720p30_thumbnail_does_not_announce_360p30_under_modo_leve() {
        use crate::stats::ModoLeveStep;
        let mut app = App::test_fixture();
        live_room(&mut app, 2, true);
        let budget = app.decode_budget.clone();
        budget.enable_modo_leve_ladder();
        let session = budget.begin_owner_session("w-teste:");
        budget.set_focus_key(Some("w-teste:tela".into()));
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            1920,
            1080,
            60.0,
            5000,
            Some(42),
        );
        // Remetente sem GPU: a única camada baixa fica no teto 720p30.
        seed_stats(
            &app.watches[1].watch,
            TrackKind::Screen,
            1280,
            720,
            30.0,
            2500,
            Some(35),
        );
        let costs = hot_room_costs("w-teste:");
        budget.publish_at("w-teste:", session, costs, Instant::now());
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        let ctx = fresh_ctx();
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };
        click_text(&ctx, |ui| draw(&mut app, ui), "SOM");
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("PC NO LIMITE"), "{joined}");
        assert!(
            !joined.contains("MINIATURAS DE TELA EM 360P30")
                && !joined.contains("MINIATURAS EM 360P30"),
            "miniatura 720p30 real não pode anunciar 360p30: {joined}"
        );
        assert!(
            joined.contains("MINIATURAS DE TELA EM 720P30"),
            "o aviso reflete a resolução real entregue: {joined}"
        );
        seed_stats(
            &app.watches[1].watch,
            TrackKind::Screen,
            640,
            360,
            30.0,
            1200,
            Some(35),
        );
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(
            joined.contains("MINIATURAS DE TELA EM 360P30"),
            "com miniatura real 360p30 o aviso anuncia 360p30: {joined}"
        );
    }

    #[test]
    fn initial_failure_with_live_shows_distinct_signal_codes_on_31() {
        use crate::relay::RoomDecision;
        use crate::viewer::{
            AttemptMeta, End, InternetRecovery, InternetRetryState, Link, end_phase,
            recover_internet_attempt_with_decision,
        };
        let render = |detail: &str| {
            let mut connection = crate::conexao::Connection::new();
            let mut retry_state = InternetRetryState::default();
            let recovery = recover_internet_attempt_with_decision(
                &mut connection,
                Err((End::Signal(detail.into()), false)),
                AttemptMeta::default(),
                Some(RoomDecision::Live),
                &mut retry_state,
                Instant::now(),
            );
            let InternetRecovery::Terminal(end) = recovery else {
                panic!("expected terminal error for live origin, got {recovery:?}");
            };
            let phase = end_phase(
                end,
                &Link::Internet {
                    room: "sala".into(),
                    token: "t".into(),
                },
            );
            let mut app = App::test_fixture();
            app.cfg.brokers.clear();
            app.nav = Intencao::Assistir;
            let stream = inert_stream(
                &mut app,
                "instscreen://sala/sala-cause#t=TokenCause123",
                phase,
            );
            stream.watch.test_before_sdp();
            app.watches.push(stream);
            app.focus = 0;
            assert_eq!(app.tela(), Tela::Erro);
            let ctx = fresh_ctx();
            let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
            rendered_texts(&out).join("\n")
        };
        let timeout = render("sem resposta do host");
        let rejected = render("SDP: oferta inválida");
        assert!(
            timeout.contains("CÓDIGO: SIGNAL-TIMEOUT"),
            "host timeout tem código próprio: {timeout}"
        );
        assert!(
            timeout.to_lowercase().contains("tempo limite"),
            "host timeout explica a causa: {timeout}"
        );
        assert!(
            rejected.contains("CÓDIGO: SDP-REJECTED"),
            "rejeição SDP tem código próprio: {rejected}"
        );
        assert!(
            rejected.to_lowercase().contains("sdp"),
            "rejeição SDP explica a causa: {rejected}"
        );
        assert_ne!(timeout, rejected, "3.1 não pode achatar as duas causas");
    }

    #[test]
    fn modo_leve_card_32_uses_delivered_low_layer_not_stats_heuristic() {
        use crate::media::encoder::Layer;
        use crate::stats::ModoLeveStep;
        let mut app = App::test_fixture();
        live_room(&mut app, 2, true);
        let budget = app.decode_budget.clone();
        budget.enable_modo_leve_ladder();
        let session = budget.begin_owner_session("w-teste:");
        budget.set_focus_key(Some("w-teste:tela".to_string()));
        let costs = hot_room_costs("w-teste:");
        for _ in 0..3 {
            budget.publish_at("w-teste:", session, costs.clone(), Instant::now());
        }
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::FocusReduced);
        // Fonte de 360p que ainda está decodificando a camada alta a 27 fps
        // num PC sobrecarregado: só a estatística não prova a camada baixa.
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            640,
            360,
            27.0,
            2500,
            Some(42),
        );
        app.watches[0]
            .watch
            .test_prove_layer(TrackKind::Screen, Layer::High);
        let ctx = fresh_ctx();
        let render = |app: &mut App, ctx: &eframe::egui::Context| {
            let out = run_ui(ctx, vec![], |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            });
            rendered_texts(&out).join("\n")
        };
        let high = render(&mut app, &ctx);
        assert!(
            !high.contains("MODO LEVE ATIVADO"),
            "camada alta entregue não pode confirmar a troca para 360p30: {high}"
        );
        app.watches[0]
            .watch
            .test_prove_layer(TrackKind::Screen, Layer::Low);
        let low = render(&mut app, &ctx);
        assert!(
            low.contains("MODO LEVE ATIVADO"),
            "camada baixa realmente entregue confirma o card 3.2: {low}"
        );
        assert!(low.contains("caímos para 360p30"), "{low}");
    }

    #[test]
    fn live_discovered_secondary_timeout_reaches_31_with_signal_timeout_code() {
        use crate::relay::RoomDecision;
        use crate::viewer::{
            AttemptMeta, End, InternetRecovery, InternetRetryState, Link, OriginTarget, end_phase,
            presence_decision_for_attempt, recover_internet_attempt_with_decision,
        };
        let target = Some(OriginTarget {
            identity: "tx-secundario".into(),
            owner: false,
        });
        let res: Result<(), (End, bool)> =
            Err((End::SignalTimeout("sem resposta do host".into()), false));
        // Joiner direto não assina presença do dono: o gate fica no estado
        // bruto Waiting, sem evidência própria; a tentativa publicou a oferta.
        let decision =
            presence_decision_for_attempt(&target, &res, Some(RoomDecision::Waiting), false);
        assert_eq!(
            decision,
            Some(RoomDecision::Attempt),
            "timeout tipado de transmissor secundário ao vivo não pode voltar ao loop pré-SDP"
        );
        let mut connection = crate::conexao::Connection::new();
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt_with_decision(
            &mut connection,
            res,
            AttemptMeta::default(),
            decision,
            &mut state,
            Instant::now(),
        );
        let InternetRecovery::Terminal(end) = recovery else {
            panic!("expected terminal 3.1 error, got {recovery:?}");
        };
        assert!(matches!(end, End::SignalTimeout(_)), "{end:?}");
        let phase = end_phase(
            end,
            &Link::Internet {
                room: "sala".into(),
                token: "t".into(),
            },
        );
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-secundario#t=TokenSecundario123",
            phase,
        );
        stream.watch.test_before_sdp();
        app.watches.push(stream);
        app.focus = 0;
        assert_eq!(app.tela(), Tela::Erro);
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let rendered = rendered_texts(&out).join("\n");
        assert!(
            rendered.contains("CÓDIGO: SIGNAL-TIMEOUT"),
            "3.1 preserves the typed transmitter timeout: {rendered}"
        );
        assert!(
            rendered.to_lowercase().contains("tempo limite"),
            "3.1 explains the transmitter response timeout: {rendered}"
        );
    }

    #[test]
    fn broker_suback_timeout_is_not_reported_as_transmitter_signal_timeout() {
        use crate::relay::RoomDecision;
        use crate::viewer::{
            AttemptMeta, End, InternetRecovery, InternetRetryState, Link, end_phase,
            recover_internet_attempt_with_decision,
        };
        let mut connection = crate::conexao::Connection::new();
        let mut state = InternetRetryState::default();
        let recovery = recover_internet_attempt_with_decision(
            &mut connection,
            Err((
                End::Signal("tempo esgotado aguardando SUBACK".into()),
                false,
            )),
            AttemptMeta::default(),
            Some(RoomDecision::Attempt),
            &mut state,
            Instant::now(),
        );
        let InternetRecovery::Terminal(end) = recovery else {
            panic!("expected terminal 3.1 error, got {recovery:?}");
        };
        let phase = end_phase(
            end,
            &Link::Internet {
                room: "sala".into(),
                token: "t".into(),
            },
        );
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-broker#t=TokenBroker123",
            phase,
        );
        stream.watch.test_before_sdp();
        app.watches.push(stream);
        app.focus = 0;
        assert_eq!(app.tela(), Tela::Erro);
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| app.watch_erro(ui));
        let rendered = rendered_texts(&out).join("\n");
        assert!(
            !rendered.contains("SIGNAL-TIMEOUT"),
            "broker SUBACK timeout must not blame the transmitter: {rendered}"
        );
        assert!(
            rendered.contains("serviço de sinalização"),
            "3.1 explains that the signaling service did not respond: {rendered}"
        );
        assert!(
            rendered.contains("SUBACK"),
            "the real broker timeout detail is preserved: {rendered}"
        );
        assert!(
            rendered.to_lowercase().contains("tentar de novo"),
            "3.1 still offers manual retry: {rendered}"
        );
    }

    fn text_rects(output: &eframe::egui::FullOutput, needle: &str) -> Vec<Rect> {
        let needle_lower = needle.to_lowercase();
        let mut exact = Vec::new();
        let mut partial = Vec::new();
        for clipped in &output.shapes {
            walk_shapes(&clipped.shape, &mut |text, rect| {
                let lower = text.to_lowercase();
                if lower.trim() == needle_lower {
                    exact.push(rect);
                } else if lower.contains(&needle_lower) {
                    partial.push(rect);
                }
            });
        }
        if exact.is_empty() { partial } else { exact }
    }

    fn click_pos(
        ctx: &eframe::egui::Context,
        draw: impl FnMut(&mut eframe::egui::Ui),
        pos: eframe::egui::Pos2,
    ) {
        click_pos_sized(ctx, vec2(1280.0, 720.0), draw, pos);
    }

    fn click_pos_sized(
        ctx: &eframe::egui::Context,
        size: Vec2,
        mut draw: impl FnMut(&mut eframe::egui::Ui),
        pos: eframe::egui::Pos2,
    ) {
        run_ui_sized(
            ctx,
            size,
            vec![
                eframe::egui::Event::PointerMoved(pos),
                eframe::egui::Event::PointerButton {
                    pos,
                    button: eframe::egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
            &mut draw,
        );
        run_ui_sized(
            ctx,
            size,
            vec![eframe::egui::Event::PointerButton {
                pos,
                button: eframe::egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            &mut draw,
        );
    }

    #[test]
    fn tela09_single_live_glass_pills_reconnect_card_and_auto_hiding_dock() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.cfg.stream_volume = 0.8;
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-tela09#t=TokenTela09",
            Phase::Live,
        );
        seed_stats(
            &stream.watch,
            TrackKind::Screen,
            1920,
            1080,
            60.0,
            5000,
            Some(42),
        );
        app.watches.push(stream);
        app.focus = 0;
        app.sync_watch_volumes();
        let ctx = fresh_ctx();
        let out = run_ui(
            &ctx,
            vec![eframe::egui::Event::PointerMoved(pos2(640.0, 690.0))],
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
        );
        let joined = rendered_texts(&out).join("\n");
        for needle in [
            "AO VIVO ·",
            "1080P60 · 42 ms",
            "SOM E QUALIDADE",
            "TELA CHEIA",
            "SAIR",
            "some em 3 s",
            "80%",
        ] {
            assert!(
                joined.contains(needle),
                "faltou {needle:?} na Tela 09:\n{joined}"
            );
        }

        // Recuperação transitória preservando o último quadro: card discreto.
        *app.watches[0].watch.phase.lock().unwrap() = Phase::Connecting("Reconectando…".into());
        let out = run_ui(
            &ctx,
            vec![eframe::egui::Event::PointerMoved(pos2(640.0, 680.0))],
            |ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            },
        );
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("ESTADO: RECONECTANDO"), "{joined}");
        assert!(joined.contains("tentando de novo sozinho"), "{joined}");

        // Volta ao vivo e testa auto-hide em 3 s e reaparecimento imediato.
        *app.watches[0].watch.phase.lock().unwrap() = Phase::Live;
        app.last_move = Instant::now() - Duration::from_secs(4);
        let out = run_ui(&ctx, vec![], |ui| {
            app.watch_assistindo(ui);
        });
        let hidden = rendered_texts(&out).join("\n");
        assert!(
            !hidden.contains("SOM E QUALIDADE"),
            "dock oculto após 3 s: {hidden}"
        );
        assert!(
            !hidden.contains("some em 3 s"),
            "indicador some junto: {hidden}"
        );

        let out = run_ui(
            &ctx,
            vec![eframe::egui::Event::PointerMoved(pos2(640.0, 640.0))],
            |ui| {
                app.watch_assistindo(ui);
            },
        );
        let shown = rendered_texts(&out).join("\n");
        assert!(
            shown.contains("SOM E QUALIDADE"),
            "interação reexibe o dock: {shown}"
        );
        assert!(shown.contains("some em 3 s"), "{shown}");
    }

    #[test]
    fn tela08_modo_leve_toast_bottom_right_dismisses_with_ok_and_override_holds() {
        use crate::stats::ModoLeveStep;
        let setup = || {
            let mut app = App::test_fixture();
            live_room(&mut app, 2, true);
            let budget = app.decode_budget.clone();
            budget.enable_modo_leve_ladder();
            let session = budget.begin_owner_session("w-teste:");
            budget.set_focus_key(Some("w-teste:tela".to_string()));
            let costs = hot_room_costs("w-teste:");
            for _ in 0..3 {
                budget.publish_at("w-teste:", session, costs.clone(), Instant::now());
            }
            assert_eq!(budget.modo_leve_step(), ModoLeveStep::FocusReduced);
            seed_stats(
                &app.watches[0].watch,
                TrackKind::Screen,
                640,
                360,
                30.0,
                2500,
                Some(42),
            );
            app.watches[0]
                .watch
                .test_prove_layer(TrackKind::Screen, Layer::Low);
            (app, budget)
        };
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };

        let (mut app, budget) = setup();
        let ctx = fresh_ctx();
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("MODO LEVE ATIVADO"), "{joined}");
        assert!(joined.contains("Seu PC estava sofrendo"), "{joined}");
        assert!(joined.contains("360p30"), "{joined}");
        assert!(joined.contains("VOLTAR PARA 1080P60"), "{joined}");
        assert!(joined.contains("OK"), "{joined}");
        assert!(
            joined.contains("SOM & QUALIDADE"),
            "o vídeo/dock seguem ativos: {joined}"
        );
        let toast = find_text_rect(&out, "MODO LEVE ATIVADO").expect("toast");
        assert!(
            toast.center().x > 640.0,
            "toast no canto direito: {toast:?}"
        );
        assert!(
            toast.center().y > 360.0,
            "toast no canto inferior: {toast:?}"
        );
        assert!(
            toast.width() < 640.0,
            "toast discreto não cobre o vídeo: {toast:?}"
        );

        click_text(&ctx, |ui| draw(&mut app, ui), "OK");
        assert!(
            !budget.manual_override_active(),
            "OK apenas dispensa o toast"
        );
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::FocusReduced);
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        assert!(
            !rendered_texts(&out)
                .iter()
                .any(|t| t.contains("MODO LEVE ATIVADO")),
            "OK dispensa o toast sem bloquear o vídeo"
        );

        let (mut app, budget) = setup();
        let ctx = fresh_ctx();
        click_text(&ctx, |ui| draw(&mut app, ui), "VOLTAR PARA 1080P60");
        assert!(
            budget.manual_override_active(),
            "VOLTAR fixa a preferência 1080p60"
        );
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        assert!(
            !rendered_texts(&out)
                .iter()
                .any(|t| t.contains("MODO LEVE ATIVADO")),
            "preferência fixa suspende o toast até sair da sala"
        );
    }

    #[test]
    fn tela10_focus_layout_has_header_rail_webcam_pip_and_unified_dock() {
        let mut app = App::test_fixture();
        live_room(&mut app, 3, true);
        assert_eq!(
            app.watch_layout,
            super::WatchLayout::Focus,
            "sala com várias origens abre no 9+3 por padrão, sem forçar o layout"
        );
        for (i, s) in app.watches.iter().enumerate() {
            let (w, h, fps, kbps, rtt) = if i == 0 {
                (1920, 1080, 60.0, 5000, Some(42))
            } else {
                (1280, 720, 30.0, 3000, Some(38))
            };
            seed_stats(&s.watch, TrackKind::Screen, w, h, fps, kbps, rtt);
        }
        app.sync_sender_focus();
        let ctx = fresh_ctx();
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        for needle in [
            "INSTSCREEN",
            "SALA: VÁRIAS TRANSMISSÕES",
            "ONLINE",
            "CONFIGURAÇÕES",
            "OUTRAS TELAS (2)",
            "FOCAR",
            "WEBCAMS · 360P30",
            "CLIQUE NUMA MINIATURA PARA TROCAR O FOCO",
            "AO VIVO · TELA 1",
            "1080P60 · 42 ms",
            "CAM · TELA 1",
            "SOM & QUALIDADE",
            "TRANSMITIR TAMBÉM",
            "TELA CHEIA",
            "SAIR",
            "MAIS UMA TELA",
            "MINI JANELA",
            "ESTATÍSTICAS",
        ] {
            assert!(
                joined.contains(needle),
                "faltou {needle:?} na Tela 10:\n{joined}"
            );
        }

        click_text(&ctx, |ui| draw(&mut app, ui), "FOCAR");
        assert_eq!(app.focus, 1, "clicar na miniatura troca o foco");
        assert_eq!(app.watch_layout, super::WatchLayout::Focus);
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("AO VIVO · TELA 2"), "{joined}");
        assert!(
            joined.contains("CAM · TELA 2"),
            "PiP da webcam do foco: {joined}"
        );
        click_text(&ctx, |ui| draw(&mut app, ui), "CAM · TELA 2");
        assert_eq!(app.watches[1].focus_kind, TrackKind::Webcam);
        assert_eq!(app.watch_layout, super::WatchLayout::Focus);
    }

    #[test]
    fn tela12_drawer_volume_quality_decoder_and_pressure_banner() {
        let mut app = App::test_fixture();
        live_room(&mut app, 3, true);
        seed_stats(
            &app.watches[0].watch,
            TrackKind::Screen,
            1920,
            1080,
            60.0,
            5000,
            Some(42),
        );
        seed_stats(
            &app.watches[1].watch,
            TrackKind::Screen,
            1280,
            720,
            30.0,
            3000,
            Some(35),
        );
        seed_stats(
            &app.watches[2].watch,
            TrackKind::Screen,
            1280,
            720,
            30.0,
            3000,
            Some(38),
        );
        {
            let mut st = app.watches[0]
                .watch
                .track(TrackKind::Screen)
                .stats
                .lock()
                .unwrap();
            st.decoder_backend = "VAAPI".into();
            st.decoder_accelerated = true;
        }
        assert_eq!(app.watch_layout, super::WatchLayout::Focus);
        app.watches[1].volume = 0.6;
        app.watches[2].muted = true;
        app.cfg.stream_volume = 1.0;
        app.sync_watch_volumes();
        app.sync_sender_focus();
        app.watches[0]
            .watch
            .test_prove_layer(TrackKind::Screen, Layer::High);
        let ctx = fresh_ctx();
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };
        click_text(&ctx, |ui| draw(&mut app, ui), "SOM & QUALIDADE");
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        for needle in [
            "SOM E QUALIDADE",
            "VOLUME POR STREAMER · 3 CANAIS",
            "EM FOCO · TOCANDO",
            "TELA 1",
            "100%",
            "60%",
            "0% · MUDO",
            "QUALIDADE ADAPTATIVA",
            "TELA EM FOCO",
            "1080P60 · CAMADA ALTA",
            "MINIATURAS",
            "720P30",
            "WEBCAMS",
            "360P30",
            "DECODIFICAÇÃO NA GPU · OK",
        ] {
            assert!(
                joined.contains(needle),
                "faltou {needle:?} na Tela 12:\n{joined}"
            );
        }
        assert!(
            !joined.contains("PC NO LIMITE"),
            "sem pressão não mostra aviso: {joined}"
        );
        let title = find_text_rect(&out, "SOM E QUALIDADE").expect("título do drawer");
        assert!(title.left() > 640.0, "drawer lateral direito: {title:?}");

        // Toggle de mudo independente por streamer (2º canal).
        let volume_glyph = crate::app::theme::gl("\u{E767}").into_owned();
        let muted_glyph = crate::app::theme::gl("\u{E74F}").into_owned();
        let gain = |app: &App, i: usize| {
            f32::from_bits(
                app.watches[i]
                    .watch
                    .volume
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        };
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let vol_rects: Vec<_> = text_rects(&out, &volume_glyph)
            .into_iter()
            .filter(|r| r.left() > 860.0 && r.left() < 1020.0)
            .collect();
        assert!(vol_rects.len() >= 2, "glyphs de volume no drawer");
        click_pos(&ctx, |ui| draw(&mut app, ui), vol_rects[1].center());
        assert!(app.watches[1].muted, "mudo do canal 2 é independente");
        assert_eq!(gain(&app, 1), 0.0);
        assert!(!app.watches[0].muted && app.watches[2].muted);
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let muted_rects: Vec<_> = text_rects(&out, &muted_glyph)
            .into_iter()
            .filter(|r| r.left() > 860.0 && r.left() < 1020.0)
            .collect();
        assert!(muted_rects.len() >= 2, "glyphs de mudo no drawer");
        click_pos(&ctx, |ui| draw(&mut app, ui), muted_rects[0].center());
        assert!(!app.watches[1].muted, "desmutar restaura só o canal 2");
        assert!((app.watches[1].volume - 0.6).abs() < 1e-6);
        assert!((gain(&app, 1) - 0.6).abs() < 1e-6);
        assert!(app.watches[2].muted);

        // Slider neon individual do canal 1 em ~30% sem tocar no canal 2.
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let glyph_rect = text_rects(&out, &volume_glyph)
            .into_iter()
            .find(|r| r.left() > 860.0 && r.left() < 1020.0)
            .expect("glyph do canal 1 no drawer");
        let full_w: f32 = 1280.0;
        let drawer_w = (full_w * 0.34).clamp(super::SQ_DRAWER_MIN_W, super::SQ_DRAWER_MAX_W);
        let drawer_left = full_w - drawer_w - super::SQ_DRAWER_MARGIN;
        let card_left = drawer_left + super::SQ_DRAWER_PAD_X + super::SQ_STREAMER_PAD_X;
        let card_right =
            full_w - super::SQ_DRAWER_MARGIN - super::SQ_DRAWER_PAD_X - super::SQ_STREAMER_PAD_X;
        let slider_left = card_left + super::SQ_MUTE_W + super::SQ_ROW_GAP;
        let track_left = slider_left + 8.0;
        let track_right = card_right - 8.0;
        let target_x = track_left + 0.3 * (track_right - track_left);
        click_pos(
            &ctx,
            |ui| draw(&mut app, ui),
            pos2(target_x, glyph_rect.center().y),
        );
        assert!(
            (app.watches[0].volume - 0.3).abs() < 0.06,
            "slider do canal 1 em ~30%: {}",
            app.watches[0].volume
        );
        assert!(
            (app.watches[1].volume - 0.6).abs() < 1e-6,
            "canal 2 intacto"
        );
        assert!(app.watches[2].muted, "canal 3 continua mudo");

        // Estado real de decodificação em CPU.
        {
            let mut st = app.watches[0]
                .watch
                .track(TrackKind::Screen)
                .stats
                .lock()
                .unwrap();
            st.decoder_backend = "SOFTWARE".into();
            st.decoder_accelerated = false;
        }
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(
            joined.contains("DECODIFICAÇÃO EM CPU · SOFTWARE"),
            "{joined}"
        );

        // Sob pressão: banner chanfrado no drawer.
        use crate::stats::ModoLeveStep;
        let budget = app.decode_budget.clone();
        budget.enable_modo_leve_ladder();
        let session = budget.begin_owner_session("w-teste:");
        budget.set_focus_key(Some("w-teste:tela".to_string()));
        let costs = hot_room_costs("w-teste:");
        budget.publish_at("w-teste:", session, costs, Instant::now());
        assert_eq!(budget.modo_leve_step(), ModoLeveStep::Thumbnails360);
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(
            joined.contains(
                "PC NO LIMITE — MINIATURAS EM QUALIDADE MENOR PARA MANTER O FOCO EM 1080P60"
            ),
            "{joined}"
        );
    }

    #[test]
    fn player_dock_keeps_more_screen_mini_window_and_stats_controls() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-dock-acoes#t=TokenDockAcoes123",
            Phase::Live,
        );
        seed_stats(
            &stream.watch,
            TrackKind::Screen,
            1920,
            1080,
            60.0,
            5000,
            Some(42),
        );
        app.watches.push(stream);
        app.focus = 0;
        app.sync_watch_volumes();
        let ctx = fresh_ctx();
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        for needle in [
            "MAIS UMA TELA",
            "MINI JANELA",
            "ESTATÍSTICAS",
            "SOM E QUALIDADE",
            "TELA CHEIA",
            "SAIR",
        ] {
            assert!(joined.contains(needle), "faltou {needle:?}:\n{joined}");
        }

        click_text(&ctx, |ui| draw(&mut app, ui), "MINI JANELA");
        assert!(app.pip, "MINI JANELA liga o PiP");
        click_text(&ctx, |ui| draw(&mut app, ui), "MINI JANELA");
        assert!(!app.pip, "MINI JANELA desliga o PiP");

        click_text(&ctx, |ui| draw(&mut app, ui), "ESTATÍSTICAS");
        assert!(app.show_stats, "ESTATÍSTICAS liga o painel de métricas");
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(
            joined.contains("1920×1080"),
            "estatísticas visíveis:\n{joined}"
        );

        click_text(&ctx, |ui| draw(&mut app, ui), "MAIS UMA TELA");
        assert!(app.adding, "MAIS UMA TELA abre o diálogo de adicionar");
        assert!(app.adding_focus);
    }

    #[test]
    fn dock_controls_stay_visible_and_clickable_at_min_width() {
        let size = vec2(780.0, 560.0);
        let window = Rect::from_min_size(pos2(0.0, 0.0), size);
        for count in [1usize, 2] {
            let mut app = App::test_fixture();
            live_room(&mut app, count, false);
            let ctx = fresh_ctx();
            let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
                app.last_move = Instant::now();
                app.watch_assistindo(ui);
            };
            let out = run_ui_sized(&ctx, size, vec![], |ui| draw(&mut app, ui));
            let som = if count == 1 {
                "SOM E QUALIDADE"
            } else {
                "SOM & QUALIDADE"
            };
            let mut controls = vec![
                "MAIS UMA TELA",
                "MINI JANELA",
                "ESTATÍSTICAS",
                "TELA CHEIA",
                "SAIR",
                som,
            ];
            if count >= 2 {
                controls.push("TRANSMITIR TAMBÉM");
            }
            if count == 1 {
                controls.push("some em 3 s");
            }
            for needle in controls {
                let (rect, clip) = find_text_rect_and_clip(&out, needle).unwrap_or_else(|| {
                    panic!("controle {needle:?} ausente com {count} transmissor(es)")
                });
                assert!(
                    rect_inside(rect, window),
                    "controle {needle:?} fora da janela de 780 px com {count} transmissor(es): {rect:?}"
                );
                assert!(
                    rect_inside(rect, clip),
                    "controle {needle:?} cortado pelo clip_rect com {count} transmissor(es): {rect:?} fora de {clip:?}"
                );
                assert!(
                    rect_inside(clip, window),
                    "clip_rect do controle {needle:?} fora da janela de 780 px: {clip:?}"
                );
            }

            let pct = find_text_rect(&out, "%").expect("percentual do volume no dock");
            click_pos_sized(
                &ctx,
                size,
                |ui| draw(&mut app, ui),
                pos2(pct.left() - 66.0, pct.center().y),
            );
            assert!(
                app.cfg.stream_volume < 0.9,
                "slider do dock clicável em 780 px (count={count}): {}",
                app.cfg.stream_volume
            );

            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "MINI JANELA");
            assert!(app.pip, "MINI JANELA liga o PiP (count={count})");
            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "MINI JANELA");
            assert!(!app.pip, "MINI JANELA desliga o PiP (count={count})");

            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "ESTATÍSTICAS");
            assert!(app.show_stats, "ESTATÍSTICAS liga o painel (count={count})");
            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "ESTATÍSTICAS");
            assert!(
                !app.show_stats,
                "ESTATÍSTICAS desliga o painel (count={count})"
            );

            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "MAIS UMA TELA");
            assert!(app.adding, "MAIS UMA TELA abre o diálogo (count={count})");
            app.adding = false;
            app.adding_focus = false;

            if count >= 2 {
                click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "TRANSMITIR TAMBÉM");
                assert_eq!(
                    app.nav,
                    Intencao::Escolher,
                    "TRANSMITIR TAMBÉM abre a escolha (count={count})"
                );
                app.nav = Intencao::Assistir;
            }

            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "TELA CHEIA");
            assert!(
                app.fullscreen,
                "TELA CHEIA entra em tela cheia (count={count})"
            );
            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "TELA CHEIA");
            assert!(
                !app.fullscreen,
                "TELA CHEIA sai da tela cheia (count={count})"
            );

            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), som);
            let out = run_ui_sized(&ctx, size, vec![], |ui| draw(&mut app, ui));
            let joined = rendered_texts(&out).join("\n");
            assert!(
                joined.contains("VOLUME POR STREAMER"),
                "{som} abre o drawer (count={count}): {joined}"
            );
            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), som);
            let out = run_ui_sized(&ctx, size, vec![], |ui| draw(&mut app, ui));
            let joined = rendered_texts(&out).join("\n");
            assert!(
                !joined.contains("VOLUME POR STREAMER"),
                "{som} fecha o drawer (count={count}): {joined}"
            );

            click_text_sized(&ctx, size, |ui| draw(&mut app, ui), "SAIR");
            assert!(
                app.watches.is_empty(),
                "SAIR encerra a sessão (count={count})"
            );
            assert_eq!(app.nav, Intencao::Inicio, "SAIR volta ao início");
        }
    }

    #[test]
    fn webcam_pip_and_return_button_clear_compact_dock_at_min_width() {
        let size = vec2(780.0, 560.0);
        let window = Rect::from_min_size(pos2(0.0, 0.0), size);
        let dock_rect = Rect::from_min_size(
            pos2((size.x - 740.0) * 0.5, size.y - 100.0 - 16.0),
            vec2(740.0, 100.0),
        );

        let mut app = App::test_fixture();
        live_room(&mut app, 1, true);
        let ctx = fresh_ctx();
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };
        let out = run_ui_sized(&ctx, size, vec![], |ui| draw(&mut app, ui));
        let dock_offset = super::dock_bottom_offset(window, 1);
        let pip = super::pip_rect_over(window, dock_offset);
        assert!(
            !pip.intersects(dock_rect),
            "PiP da webcam colide com o dock compacto em 780 px: pip={pip:?}, dock={dock_rect:?}"
        );
        let (tag_rect, clip) =
            find_text_rect_and_clip(&out, "CAM · TELA 1").expect("rótulo do PiP da webcam");
        assert!(
            rect_inside(tag_rect, clip) && rect_inside(tag_rect, window),
            "rótulo do PiP cortado: {tag_rect:?} clip={clip:?}"
        );
        assert!(
            !tag_rect.intersects(dock_rect),
            "rótulo do PiP da webcam sob o dock: {tag_rect:?} dock={dock_rect:?}"
        );

        app.watches[0].focus_kind = TrackKind::Webcam;
        app.watches[0].prev_kind = TrackKind::Screen;
        let out = run_ui_sized(&ctx, size, vec![], |ui| draw(&mut app, ui));
        let (return_pip, return_btn) = super::focus_pip_return_rects(window, dock_offset);
        assert!(
            !return_pip.intersects(dock_rect),
            "PiP da tela colide com o dock compacto: pip={return_pip:?}, dock={dock_rect:?}"
        );
        assert!(
            !return_btn.intersects(dock_rect),
            "botão VOLTAR PARA A TELA colide com o dock compacto: btn={return_btn:?}, dock={dock_rect:?}"
        );
        let (btn_rect, clip) =
            find_text_rect_and_clip(&out, "VOLTAR PARA A TELA").expect("botão VOLTAR PARA A TELA");
        assert!(
            rect_inside(btn_rect, clip) && rect_inside(btn_rect, window),
            "botão VOLTAR PARA A TELA cortado: {btn_rect:?} clip={clip:?}"
        );
        assert!(
            !btn_rect.intersects(dock_rect),
            "botão VOLTAR PARA A TELA sob o dock compacto: {btn_rect:?} dock={dock_rect:?}"
        );
    }

    #[test]
    fn second_origin_live_in_room_opens_focus_layout_without_manual_switch() {
        use crate::relay::simulated_broker::SimulatedBroker;
        use crate::relay::{
            PRESENCE_TTL_SECS, PresenceKind, PresenceNotice, new_presence_instance,
        };
        const LINK: &str = "instscreen://sala/sala-foco-padrao#t=TokenFocoPadrao123";
        let broker = SimulatedBroker::start();
        let mut app = App::test_fixture();
        app.cfg.brokers = vec![broker.url()];
        app.nav = Intencao::Assistir;
        app.watch_link = LINK.to_string();
        app.ensure_discovery(Some(LINK.to_string()));
        let now = crate::platform::clock::now_secs();
        let owner = PresenceNotice {
            instance: new_presence_instance(),
            connection: 1,
            revision: 1,
            kind: PresenceKind::Live,
            expires_at: now + PRESENCE_TTL_SECS,
        };
        app.discovery
            .as_ref()
            .expect("discovery")
            .registry
            .lock()
            .unwrap()
            .note(true, &owner, now);
        let ctx = fresh_ctx();
        let _ = run_ui(&ctx, vec![], |ui| app.watch_aguardando(ui));
        assert_eq!(app.watches.len(), 1);
        assert_eq!(app.watch_layout, super::WatchLayout::Grid);

        let joiner = PresenceNotice {
            instance: new_presence_instance(),
            connection: 1,
            revision: 1,
            kind: PresenceKind::Live,
            expires_at: now + PRESENCE_TTL_SECS,
        };
        app.discovery
            .as_ref()
            .expect("discovery")
            .registry
            .lock()
            .unwrap()
            .note(false, &joiner, now);
        let out = run_ui(&ctx, vec![], |ui| app.watch_conectando(ui));
        assert_eq!(app.watches.len(), 2, "segunda origem Live abre o 2º watch");
        assert_eq!(
            app.watch_layout,
            super::WatchLayout::Focus,
            "2ª origem na sala abre em 9+3 por padrão"
        );
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("SALA: VÁRIAS TRANSMISSÕES"), "{joined}");
        assert!(joined.contains("OUTRAS TELAS (1)"), "{joined}");
        assert!(
            joined.contains("CLIQUE NUMA MINIATURA PARA TROCAR O FOCO"),
            "{joined}"
        );
    }

    #[test]
    fn enlarged_webcam_dock_keeps_sound_quality_and_transmit_also() {
        let mut app = App::test_fixture();
        live_room(&mut app, 2, true);
        for s in &app.watches {
            seed_stats(
                &s.watch,
                TrackKind::Screen,
                1920,
                1080,
                60.0,
                5000,
                Some(42),
            );
            seed_stats(
                &s.watch,
                TrackKind::Webcam,
                1920,
                1080,
                30.0,
                2500,
                Some(40),
            );
        }
        app.focus = 0;
        app.watches[0].focus_kind = TrackKind::Webcam;
        app.watches[0].prev_kind = TrackKind::Screen;
        app.sync_sender_focus();
        assert_eq!(app.watch_layout, super::WatchLayout::Focus);
        let ctx = fresh_ctx();
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(joined.contains("ÁUDIO · TELA 1 · 100%"), "{joined}");
        for needle in [
            "SOM & QUALIDADE",
            "TRANSMITIR TAMBÉM",
            "TELA CHEIA",
            "SAIR",
            "MAIS UMA TELA",
            "MINI JANELA",
            "ESTATÍSTICAS",
        ] {
            assert!(
                joined.contains(needle),
                "dock da webcam ampliada perdeu {needle:?}:\n{joined}"
            );
        }

        click_text(&ctx, |ui| draw(&mut app, ui), "TRANSMITIR TAMBÉM");
        assert_eq!(app.nav, Intencao::Escolher);
        app.nav = Intencao::Assistir;
        click_text(&ctx, |ui| draw(&mut app, ui), "SOM & QUALIDADE");
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        let joined = rendered_texts(&out).join("\n");
        assert!(
            joined.contains("VOLUME POR STREAMER"),
            "drawer abre com webcam ampliada:\n{joined}"
        );
    }

    #[test]
    fn keyboard_activity_and_dock_focus_rearm_overlay_auto_hide() {
        let mut app = App::test_fixture();
        app.cfg.brokers.clear();
        app.nav = Intencao::Assistir;
        let stream = inert_stream(
            &mut app,
            "instscreen://sala/sala-teclado#t=TokenTeclado123",
            Phase::Live,
        );
        app.watches.push(stream);
        app.focus = 0;
        app.sync_watch_volumes();
        let ctx = fresh_ctx();
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.watch_assistindo(ui);
        };
        let _ = run_ui(&ctx, vec![], |ui| {
            app.last_move = Instant::now();
            draw(&mut app, ui);
        });
        #[allow(deprecated)]
        let dock_ids_id = eframe::egui::Id::new("watch-dock-control-ids");
        let dock_ids = ctx
            .data(|d| d.get_temp::<Vec<eframe::egui::Id>>(dock_ids_id))
            .expect("ids dos controles do dock");
        assert!(dock_ids.len() >= 2);

        // Foco de teclado em um controle do dock rearma mesmo sem evento novo.
        app.last_move = Instant::now() - Duration::from_secs(4);
        let stale_focus = app.last_move;
        ctx.memory_mut(|m| m.request_focus(dock_ids[1]));
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        assert!(
            app.last_move > stale_focus,
            "foco de teclado no dock rearma o auto-hide"
        );
        assert!(
            rendered_texts(&out)
                .iter()
                .any(|t| t.to_lowercase().contains("tela cheia")),
            "dock visível com foco de teclado"
        );

        // Tab rearma o temporizador e reexibe o dock.
        app.last_move = Instant::now() - Duration::from_secs(4);
        let stale_tab = app.last_move;
        let out = run_ui(
            &ctx,
            vec![eframe::egui::Event::Key {
                key: eframe::egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: eframe::egui::Modifiers::NONE,
            }],
            |ui| draw(&mut app, ui),
        );
        assert!(app.last_move > stale_tab, "Tab rearma o auto-hide");
        assert!(
            rendered_texts(&out)
                .iter()
                .any(|t| t.to_lowercase().contains("tela cheia")),
            "dock reaparece com Tab"
        );

        // Setas também contam como atividade de teclado.
        app.last_move = Instant::now() - Duration::from_secs(4);
        let stale_arrow = app.last_move;
        let out = run_ui(
            &ctx,
            vec![eframe::egui::Event::Key {
                key: eframe::egui::Key::ArrowRight,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: eframe::egui::Modifiers::NONE,
            }],
            |ui| draw(&mut app, ui),
        );
        assert!(app.last_move > stale_arrow, "seta rearma o auto-hide");
        assert!(
            rendered_texts(&out)
                .iter()
                .any(|t| t.to_lowercase().contains("tela cheia")),
            "dock reaparece com seta"
        );
    }

    #[test]
    fn player_header_settings_click_opens_config_without_ending_session() {
        let mut app = App::test_fixture();
        live_room(&mut app, 2, true);
        let ctx = fresh_ctx();
        let draw = |app: &mut App, ui: &mut eframe::egui::Ui| {
            app.last_move = Instant::now();
            app.watch_assistindo(ui);
        };
        click_text(&ctx, |ui| draw(&mut app, ui), "CONFIGURAÇÕES");
        assert_eq!(app.nav, Intencao::Config);
        assert_eq!(app.tela(), Tela::Config);
        assert_eq!(
            app.watches.len(),
            2,
            "abrir Configurações não encerra a sala"
        );
        app.voltar();
        assert_eq!(app.nav, Intencao::Assistir);
        assert_eq!(app.watches.len(), 2);
        let out = run_ui(&ctx, vec![], |ui| draw(&mut app, ui));
        assert!(
            rendered_texts(&out)
                .iter()
                .any(|t| t.contains("SALA: VÁRIAS TRANSMISSÕES")),
            "voltar de Configurações retoma o player da sala"
        );
    }
}
