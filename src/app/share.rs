//! "Transmitir" tab: ready view (source, audio, quality, capture) and live control room.

use eframe::egui::{self, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Stroke, vec2};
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
    SalaCheia,
}

impl BloqueioInicio {
    fn mensagem(self) -> &'static str {
        match self {
            Self::SemFonte => "Escolha uma tela, janela ou webcam para entrar ao vivo.",
            Self::FonteIndisponivel => "A fonte escolhida não está disponível. Escolha outra.",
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

/// One selectable source card with thumbnail, mono caption and lime check.
fn cartao_fonte_widget(ui: &mut egui::Ui, card: &CartaoFonte, largura: f32) -> egui::Response {
    let thumb_h = ((largura - 20.0) * 9.0 / 16.0).max(84.0);
    let altura = 12.0 + thumb_h + 54.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(largura, altura), Sense::click());
    let frame = ChamferFrame::new(if card.selecionado { s2() } else { surface() })
        .cut(12.0)
        .stroke(Stroke::new(
            if card.selecionado { 2.0 } else { 1.0 },
            if card.selecionado {
                accent()
            } else if resp.hovered() {
                muted_fg()
            } else {
                border()
            },
        ));
    frame.paint(ui, rect);
    let p = ui.painter();
    let inner = rect.shrink(10.0);
    let th = Rect::from_min_size(inner.min, vec2(inner.width(), thumb_h));
    p.rect_filled(th, 4, screen_bg());
    match &card.thumb {
        CartaoThumb::Tex(tex) => {
            let s = tex.size_vec2();
            let fit = crate::video::fit(th, s.x as u32, s.y as u32);
            egui::Image::new(tex).corner_radius(4).paint_at(ui, fit);
        }
        CartaoThumb::Icon(glyph) => {
            ui.painter().text(
                th.center(),
                Align2::CENTER_CENTER,
                gl(glyph),
                FontId::new(28.0, icons()),
                dim(),
            );
        }
    }
    if card.principal {
        let g = p.layout_no_wrap("PRINCIPAL".into(), FontId::new(9.5, mono()), info());
        let badge = Rect::from_min_size(
            egui::pos2(th.left() + 8.0, th.bottom() - 8.0 - g.size().y - 4.0),
            g.size() + vec2(10.0, 4.0),
        );
        p.rect_filled(badge, 3, Color32::from_rgba_unmultiplied(10, 10, 16, 220));
        p.galley(badge.min + vec2(5.0, 2.0), g, info());
    }
    if card.selecionado {
        let check = Rect::from_min_size(
            egui::pos2(th.right() - 30.0, th.top() + 8.0),
            vec2(22.0, 22.0),
        );
        p.rect_filled(check, 4, accent());
        p.text(
            check.center(),
            Align2::CENTER_CENTER,
            "✓",
            FontId::new(14.0, semibold()),
            ink(),
        );
    }
    let text_y = th.bottom() + 10.0;
    let mut title_job = egui::text::LayoutJob::simple_singleline(
        card.titulo.to_uppercase(),
        FontId::new(13.0, semibold()),
        text(),
    );
    title_job.wrap = egui::text::TextWrapping::truncate_at_width(inner.width());
    let title = ui.painter().layout_job(title_job);
    ui.painter()
        .galley(egui::pos2(inner.left(), text_y), title.clone(), text());
    let mut sub_job = egui::text::LayoutJob::simple_singleline(
        card.detalhe.to_uppercase(),
        FontId::new(11.0, mono()),
        muted_fg(),
    );
    sub_job.wrap = egui::text::TextWrapping::truncate_at_width(inner.width());
    let sub = ui.painter().layout_job(sub_job);
    ui.painter().galley(
        egui::pos2(inner.left(), text_y + title.size().y + 4.0),
        sub,
        muted_fg(),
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
        bitrate: format!("{:.1} Mbps", snap.kbps / 1000.0),
        encode_p99: format!("{:.1} ms", snap.encode_p99),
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

fn hud_cards(ui: &mut egui::Ui, hud: &HudValores) {
    let gap = 10.0;
    let w = ((ui.available_width() - gap * 3.0) / 4.0).max(88.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (label, value, color) in [
            ("TAXA", hud.taxa.as_str(), accent()),
            ("BITRATE", hud.bitrate.as_str(), text()),
            ("ENCODE P99", hud.encode_p99.as_str(), info()),
            ("REDE", hud.rede.as_str(), info()),
        ] {
            ui.allocate_ui_with_layout(
                vec2(w, HUD_STAT_HEIGHT),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(w);
                    hud_stat(ui, label, value, color);
                },
            );
        }
    });
}

impl App {
    /// True while the portal screen picker is open for a share (Linux only).
    pub(super) fn share_pending(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.pending_share.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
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

    /// 1.2 Webcam section: on/off selector, device picker and live
    /// preview card. Off leaves screen-only untouched; on adds the
    /// camera track next to the screen or makes it the sole source.
    fn webcam_card(&mut self, ui: &mut egui::Ui, id: &str) {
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
                gl(I_WEBCAM),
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
                gl(I_WEBCAM),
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
                        (
                            format!("Monitor {}", i + 1),
                            format!("{w}×{h}{}", if i == 0 { " · principal" } else { "" }),
                        )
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
                                detalhe: "Janela aberta".into(),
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

    fn pode_iniciar(&self) -> bool {
        self.motivo_bloqueio_inicio().is_none() && !self.share_pending()
    }

    fn iniciar_transmissao(&mut self) -> bool {
        if !self.pode_iniciar() {
            return false;
        }
        self.start();
        true
    }

    fn sair_escolher(&mut self) {
        self.adding_share = false;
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
    /// "COPIADO" for the existing ~2 s feedback window (with a scheduled
    /// repaint so an idle window still reverts the label).
    fn invite_copy_button(&mut self, ui: &mut egui::Ui, link: &str) -> egui::Response {
        let copied = self.was_copied(link);
        let label = if copied {
            "\u{E73E}  COPIADO"
        } else {
            "\u{E8C8}  COPIAR LINK"
        };
        let resp = primary(ui, label);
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

    /// 1.1 invite card: the persisted fixed room invite with the link box,
    /// primary COPIAR LINK action and the permanent-link note.
    fn fixed_invite_card(&mut self, ui: &mut egui::Ui, link: &str) -> egui::Response {
        let mut button = None;
        ChamferFrame::new(surface())
            .margin(Margin::symmetric(22, 20))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 10.0;
                ui.label(dt("LINK DA SALA", 12.5).color(muted_fg()));
                let mut shown = link;
                ui.add(
                    egui::TextEdit::singleline(&mut shown)
                        .desired_width(f32::INFINITY)
                        .font(egui::TextStyle::Monospace)
                        .margin(vec2(12.0, 11.0)),
                );
                button = Some(self.invite_copy_button(ui, link));
                ui.label(muted("O link é fixo — vale para sempre.", 12.5));
            });
        button.expect("invite copy button")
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

    /// 1.1 Início: fixed invite ready before any transmission; COPIAR LINK is
    /// the primary action, TRANSMITIR only advances to the source picker.
    fn inicio(&mut self, ui: &mut egui::Ui) -> egui::Response {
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
    fn escolher_tela(&mut self, ui: &mut egui::Ui) -> egui::Response {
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

    pub(super) fn live(&mut self, ui: &mut egui::Ui) {
        // Defer session mutations (stop / restart) to the end of the frame so we never
        // index an emptied `self.sessions` mid-frame.
        if self.sessions.is_empty() {
            return;
        }
        if self.cur >= self.sessions.len() {
            self.cur = self.sessions.len() - 1;
        }
        let legacy_audio = self.note_session_legacy_audio_fallback(self.cur);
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
                        gl("\u{E890}"),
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
            ui.label(
                RichText::new("Seu Windows não separa o som por app")
                    .size(12.5)
                    .color(warn()),
            );
        });
}

#[cfg(test)]
mod tests {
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
        assert_eq!(
            hud.bitrate, "4.2 Mbps",
            "measured kbps without a fake upload arrow"
        );
        assert_eq!(hud.encode_p99, "12.4 ms");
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
                // to stay inside the scroll viewport and actually paint.
                vec2(1280.0, 1600.0),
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

    #[cfg(target_os = "linux")]
    fn run_live_ui(ctx: &egui::Context, app: &mut App) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(1280.0, 900.0),
            )),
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
        assert!(!has_text(&out, "PRÉVIA AO VIVO"));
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
}
