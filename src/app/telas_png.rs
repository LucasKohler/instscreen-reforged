//! Renders the real app screens to PNG, off-screen, to compare with the Stitch reference:
//! `cargo test telas_png -- --ignored` writes `target/telas/NN.png` (1440x1024, the Stitch size;
//! `TELAS_TAMANHO=1040x720` for another one). Video callbacks become a synthetic gradient.

use eframe::egui::{self, Color32, Rect, TextureId, epaint, pos2, vec2};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::watch::tests::{fresh_ctx, hot_room_costs, inert_stream, live_room, seed_stats};
use super::{App, Intencao, RoomIntent, Sample};
use crate::capture::Source;
use crate::config::{AppConfig, AudioChoice, SourceChoice};
use crate::media::encoder::Layer;
use crate::rtc::PeerInfo;
use crate::viewer::{Phase, TrackKind};

struct Imagem {
    w: usize,
    h: usize,
    px: Vec<[f32; 4]>,
}

/// Software rasterizer for the egui meshes: premultiplied blending in gamma space, like egui_glow.
struct Tela {
    img: Imagem,
    texturas: HashMap<TextureId, Imagem>,
}

impl Tela {
    fn new(w: usize, h: usize) -> Self {
        let img = Imagem {
            w,
            h,
            px: vec![[0.0, 0.0, 0.0, 1.0]; w * h],
        };
        Self {
            img,
            texturas: HashMap::new(),
        }
    }

    fn atualizar_texturas(&mut self, delta: &epaint::textures::TexturesDelta) {
        for (id, d) in delta
            .set
            .iter()
            .flat_map(|(id, ds)| ds.iter().map(move |d| (id, d)))
        {
            let epaint::ImageData::Color(src) = &d.image;
            let [w, h] = src.size;
            let px = src
                .pixels
                .iter()
                .map(|c| c.to_array().map(|v| f32::from(v) / 255.0));
            match d.pos {
                None => {
                    let px = px.collect();
                    self.texturas.insert(*id, Imagem { w, h, px });
                }
                Some([x0, y0]) => {
                    let alvo = self.texturas.get_mut(id).expect("textura parcial sem base");
                    for (i, p) in px.enumerate() {
                        alvo.px[(y0 + i / w) * alvo.w + x0 + i % w] = p;
                    }
                }
            }
        }
    }

    /// Horizontal bands in parallel: a debug build takes seconds per screen otherwise.
    fn pintar(&mut self, prims: &[egui::ClippedPrimitive]) {
        let faixas = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
        let (w, h) = (self.img.w, self.img.h.div_ceil(faixas));
        let texturas = &self.texturas;
        std::thread::scope(|s| {
            for (i, px) in self.img.px.chunks_mut(w * h).enumerate() {
                s.spawn(move || pintar_faixa(&mut Faixa { w, y0: i * h, px }, texturas, prims));
            }
        });
    }

    fn salvar(&self, nome: &str) {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/telas");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{nome}.png")), png(&self.img)).unwrap();
    }
}

struct Faixa<'a> {
    w: usize,
    y0: usize,
    px: &'a mut [[f32; 4]],
}

fn pintar_faixa(
    img: &mut Faixa,
    texturas: &HashMap<TextureId, Imagem>,
    prims: &[egui::ClippedPrimitive],
) {
    for p in prims {
        match &p.primitive {
            epaint::Primitive::Mesh(mesh) => {
                let Some(tex) = texturas.get(&mesh.texture_id) else {
                    continue;
                };
                for t in mesh.indices.as_chunks::<3>().0 {
                    let v = t.map(|i| mesh.vertices[i as usize]);
                    triangulo(img, tex, &v, p.clip_rect);
                }
            }
            epaint::Primitive::Callback(cb) => {
                video_sintetico(img, cb.rect.intersect(p.clip_rect), cb.rect);
            }
        }
    }
}

fn limites(r: Rect, img: &Faixa) -> (usize, usize, usize, usize) {
    let (topo, base) = (img.y0 as f32, (img.y0 + img.px.len() / img.w) as f32);
    let x = |v: f32| v.round().clamp(0.0, img.w as f32) as usize;
    let y = |v: f32| v.round().clamp(topo, base) as usize;
    (x(r.left()), y(r.top()), x(r.right()), y(r.bottom()))
}

fn amostra(tex: &Imagem, u: f32, v: f32) -> [f32; 4] {
    let x = (u * tex.w as f32 - 0.5).clamp(0.0, (tex.w - 1) as f32);
    let y = (v * tex.h as f32 - 0.5).clamp(0.0, (tex.h - 1) as f32);
    let (x0, y0) = (x as usize, y as usize);
    let (x1, y1) = ((x0 + 1).min(tex.w - 1), (y0 + 1).min(tex.h - 1));
    let (fx, fy) = (x.fract(), y.fract());
    let at = |x: usize, y: usize| tex.px[y * tex.w + x];
    std::array::from_fn(|c| {
        let topo = at(x0, y0)[c] * (1.0 - fx) + at(x1, y0)[c] * fx;
        let base = at(x0, y1)[c] * (1.0 - fx) + at(x1, y1)[c] * fx;
        topo * (1.0 - fy) + base * fy
    })
}

fn triangulo(img: &mut Faixa, tex: &Imagem, v: &[epaint::Vertex; 3], clip: Rect) {
    let [a, b, c] = v.map(|v| v.pos);
    let lado = |p: egui::Pos2, q: egui::Pos2, r: egui::Pos2| {
        (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x)
    };
    let area = lado(a, b, c);
    if area == 0.0 || !area.is_finite() {
        return;
    }
    let (x0, y0, x1, y1) = limites(
        clip.intersect(Rect::from_points(&[a, b, c]).expand(1.0)),
        img,
    );
    // Shared edges belong to one triangle only (top-left rule), so seams are not drawn twice.
    let dono = |p: egui::Pos2, q: egui::Pos2| {
        let d = (q - p) * area.signum();
        d.y < 0.0 || (d.y == 0.0 && d.x > 0.0)
    };
    let donos = [dono(b, c), dono(c, a), dono(a, b)];
    let cores = v.map(|v| v.color.to_array().map(|x| f32::from(x) / 255.0));
    for y in y0..y1 {
        for x in x0..x1 {
            let p = pos2(x as f32 + 0.5, y as f32 + 0.5);
            let w = [
                lado(b, c, p) / area,
                lado(c, a, p) / area,
                lado(a, b, p) / area,
            ];
            if w.iter()
                .zip(donos)
                .any(|(w, d)| *w < 0.0 || (*w == 0.0 && !d))
            {
                continue;
            }
            let u = w[0] * v[0].uv.x + w[1] * v[1].uv.x + w[2] * v[2].uv.x;
            let t = w[0] * v[0].uv.y + w[1] * v[1].uv.y + w[2] * v[2].uv.y;
            let texel = amostra(tex, u, t);
            let src: [f32; 4] = std::array::from_fn(|k| {
                texel[k] * (w[0] * cores[0][k] + w[1] * cores[1][k] + w[2] * cores[2][k])
            });
            let dst = &mut img.px[(y - img.y0) * img.w + x];
            for k in 0..4 {
                dst[k] = src[k] + dst[k] * (1.0 - src[3]);
            }
        }
    }
}

fn video_sintetico(img: &mut Faixa, visivel: Rect, total: Rect) {
    let (x0, y0, x1, y1) = limites(visivel, img);
    for y in y0..y1 {
        for x in x0..x1 {
            let p = (pos2(x as f32, y as f32) - total.min) / total.size();
            let cor = cor_sintetica(p.x, p.y);
            img.px[(y - img.y0) * img.w + x] = cor.to_array().map(|v| f32::from(v) / 255.0);
        }
    }
}

fn cor_sintetica(x: f32, y: f32) -> Color32 {
    let luz = (1.0 - vec2(x - 0.5, y - 0.45).length() * 1.4).max(0.0);
    let c = |base: f32, ganho: f32| (base + ganho * luz) as u8;
    Color32::from_rgb(c(18.0, 60.0), c(16.0, 40.0), c(34.0, 90.0))
}

/// PNG with stored (uncompressed) deflate blocks: no image dependency only for this.
fn png(img: &Imagem) -> Vec<u8> {
    fn bloco(out: &mut Vec<u8>, tipo: &[u8; 4], dados: &[u8]) {
        let mut corpo = tipo.to_vec();
        corpo.extend(dados);
        let mut crc = !0u32;
        for b in &corpo {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
        }
        out.extend((dados.len() as u32).to_be_bytes());
        out.extend(corpo);
        out.extend((!crc).to_be_bytes());
    }
    let mut cru = Vec::with_capacity((img.w * 3 + 1) * img.h);
    for linha in img.px.chunks_exact(img.w) {
        cru.push(0);
        for p in linha {
            cru.extend(
                p[..3]
                    .iter()
                    .map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8),
            );
        }
    }
    let (mut a, mut b) = (1u32, 0u32);
    for v in &cru {
        a = (a + u32::from(*v)) % 65521;
        b = (b + a) % 65521;
    }
    let mut z = vec![0x78, 0x01];
    let partes = cru.chunks(65535);
    let ultima = partes.len() - 1;
    for (i, parte) in partes.enumerate() {
        z.push(u8::from(i == ultima));
        z.extend((parte.len() as u16).to_le_bytes());
        z.extend((!(parte.len() as u16)).to_le_bytes());
        z.extend(parte);
    }
    z.extend(((b << 16) | a).to_be_bytes());
    let mut ihdr = Vec::new();
    ihdr.extend((img.w as u32).to_be_bytes());
    ihdr.extend((img.h as u32).to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    bloco(&mut out, b"IHDR", &ihdr);
    bloco(&mut out, b"IDAT", &z);
    bloco(&mut out, b"IEND", &[]);
    out
}

fn tamanho() -> (usize, usize) {
    std::env::var("TELAS_TAMANHO")
        .ok()
        .and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((1440, 1024))
}

/// Draws whole app frames (several, so layout and fades settle) and saves the last one.
fn capturar(ctx: &egui::Context, app: &mut App, nome: &str) {
    let (w, h) = tamanho();
    let mut tela = Tela::new(w, h);
    for i in 0..8 {
        app.last_move = Instant::now();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                vec2(w as f32, h as f32),
            )),
            time: Some(1.0 + f64::from(i) * 0.25),
            focused: true,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| app.frame_ui(ui));
        tela.atualizar_texturas(&out.textures_delta);
        out.textures_delta.clear();
        if i == 7 {
            tela.pintar(&ctx.tessellate(out.shapes, 1.0));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    tela.salvar(nome);
}

fn textura(ctx: &egui::Context, nome: &str) -> egui::TextureHandle {
    let (w, h) = (360, 202);
    let px = (0..w * h)
        .map(|i| cor_sintetica((i % w) as f32 / w as f32, (i / w) as f32 / h as f32))
        .collect();
    ctx.load_texture(
        nome,
        egui::ColorImage::new([w, h], px),
        egui::TextureOptions::LINEAR,
    )
}

/// Room as the reference shows it: fixed invite, two monitors, a webcam and a name. The config
/// goes to a temporary file, never to the user's profile.
fn app_base(ctx: &egui::Context) -> App {
    let mut app = App::test_fixture();
    app.test_config_path =
        Some(std::env::temp_dir().join(format!("instscreen-telas-{}.json", std::process::id())));
    app.cfg = AppConfig {
        brokers: vec![],
        http_port: 0,
        viewer_name: "Lucas".into(),
        room: Some(crate::session::Room::generate()),
        audio: AudioChoice::Auto,
        source: SourceChoice::Monitor(0),
        ..Default::default()
    };
    app.hotkey_ok = true;
    app.monitors = [(0, 2560, 1440), (1, 1920, 1080)]
        .map(|(index, w, h)| Source::Monitor {
            index,
            name: format!("Monitor {}", index + 1),
            w,
            h,
        })
        .into();
    app.thumbs = vec![Some(textura(ctx, "mon0")), Some(textura(ctx, "mon1"))];
    app.webcams = vec![Source::Webcam {
        name: "Logitech C920".into(),
        link: "test://webcam-ok".into(),
    }];
    app
}

fn assistir(app: &mut App, fase: Phase) {
    app.nav = Intencao::Assistir;
    let s = inert_stream(app, "instscreen://sala/arena-xk9f2#t=K7tQ2mZ8vR4n", fase);
    seed_stats(
        &s.watch,
        TrackKind::Screen,
        1920,
        1080,
        60.0,
        5000,
        Some(42),
    );
    app.watches.push(s);
    app.focus = 0;
}

fn sala(app: &mut App, n: usize) {
    live_room(app, n, true);
    for (i, s) in app.watches.iter().enumerate() {
        let (w, h, fps) = if i == 0 {
            (1920, 1080, 60.0)
        } else {
            (1280, 720, 30.0)
        };
        seed_stats(&s.watch, TrackKind::Screen, w, h, fps, 4200, Some(35));
        s.watch.test_prove_layer(
            TrackKind::Screen,
            if i == 0 { Layer::High } else { Layer::Low },
        );
    }
}

#[test]
#[ignore = "gera target/telas/*.png para comparar com o Stitch"]
fn telas_png_transmitir() {
    let ctx = fresh_ctx();
    let mut app = app_base(&ctx);
    let broker = crate::relay::simulated_broker::SimulatedBroker::start();
    let path =
        std::env::temp_dir().join(format!("instscreen-telas-dono-{}.json", std::process::id()));
    app.owner = crate::app::OwnerPresence::enter(
        &mut app.cfg,
        &path,
        crate::relay::RelayConfig {
            brokers: vec![broker.url()],
        },
        false,
    )
    .unwrap();
    let prazo = Instant::now() + std::time::Duration::from_secs(5);
    while !app
        .owner
        .as_ref()
        .and_then(|o| o.relay_connected())
        .is_some_and(|c| c.lock().unwrap().iter().all(|ok| *ok))
        && Instant::now() < prazo
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    capturar(&ctx, &mut app, "01");
    drop(app);
    let _ = std::fs::remove_file(&path);

    let ctx = fresh_ctx();
    let mut app = app_base(&ctx);
    app.cfg.webcam = Some("Logitech C920".into());
    app.escolher();
    capturar(&ctx, &mut app, "02");
}

#[test]
#[ignore = "gera target/telas/*.png para comparar com o Stitch"]
fn telas_png_ao_vivo() {
    let ctx = fresh_ctx();
    let mut app = app_base(&ctx);
    let broker = crate::relay::simulated_broker::SimulatedBroker::start();
    app.cfg.brokers = vec![broker.url()];
    // The picture never reaches the PNG: the preview is a video callback, drawn as a gradient.
    #[cfg(target_os = "linux")]
    let fonte = crate::capture::test_source::source(320, 180);
    #[cfg(windows)]
    let fonte = crate::capture::monitors().remove(0);
    app.start_source_now_with_audio(Some(fonte), None, RoomIntent::Resolve, None);
    assert_eq!(app.sessions.len(), 1, "sessão ao vivo: {:?}", app.error);
    app.sessions[0].set_webcam_source(Some(app.webcams[0].clone()));
    app.sessions[0].hub.set_sender_tracks(true, true);
    let rgba: Vec<u8> = (0..320 * 180)
        .flat_map(|i| cor_sintetica((i % 320) as f32 / 320.0, (i / 320) as f32 / 180.0).to_array())
        .collect();
    *app.sessions[0].webcam_preview().lock().unwrap() =
        crate::webcam::PreviewFrame::new(320, 180, rgba, 1);
    {
        let mut last = app.sessions[0].last.lock().unwrap();
        last.fps_encoded = 60.0;
        last.kbps = 8200.0;
        last.encode_p99 = 120.0;
        last.target_kbps = 9000;
    }
    // Same data as `docs/telas/1.3_transmitindo_ao_vivo`: 00:42:17, private room, three viewers.
    if let Some(inicio) = Instant::now().checked_sub(Duration::from_secs(42 * 60 + 17)) {
        app.sessions[0].started = inicio;
    }
    app.sessions[0].set_preview(true);
    let hub = app.sessions[0].hub.clone();
    hub.private
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let _espectadores = [
        (1, "Rafa", 18, "alta"),
        (2, "Bia", 32, "alta"),
        (3, "Duda", 95, "baixa"),
    ]
    .map(|(id, nome, rtt, camada)| {
        hub.test_add_viewer(PeerInfo {
            id,
            name: nome.into(),
            connected: true,
            route: "IPv4 direto".into(),
            rtt_ms: Some(rtt),
            bwe_kbps: Some(50_000),
            layer: Some(camada.into()),
            loss_pct: Some(0.0),
            sent_kbps: 2_733,
            last_rx: Some(Instant::now()),
            ..Default::default()
        })
    });
    app.hist = (0..30u8)
        .map(|i| {
            let t = f32::from(i) / 29.0;
            let fase = t * std::f32::consts::TAU * 1.15 - 0.9;
            let onda = fase.sin();
            Sample {
                sent_mbps: 8.15 + 0.28 * onda,
                fps: 59.4 + 0.7 * onda,
                p99: 120.0 + 3.0 * (fase + 0.5).sin(),
                target_mbps: 9.0,
            }
        })
        .collect();
    capturar(&ctx, &mut app, "03");
}

#[test]
#[ignore = "gera target/telas/*.png para comparar com o Stitch"]
fn telas_png_config() {
    let ctx = fresh_ctx();
    let mut app = app_base(&ctx);
    app.nav = Intencao::Config;
    capturar(&ctx, &mut app, "04");
}

#[test]
#[ignore = "gera target/telas/*.png para comparar com o Stitch"]
fn telas_png_conexao() {
    for nome in ["05", "06", "07"] {
        let ctx = fresh_ctx();
        let mut app = app_base(&ctx);
        assistir(&mut app, Phase::Connecting(String::new()));
        let watch = &app.watches[0].watch;
        match nome {
            "05" => watch.test_no_transmitter(),
            "06" => watch.test_set_progress(true, true, false),
            _ => {
                watch.test_initial_ice_failure();
                *watch.phase.lock().unwrap() = Phase::Ended {
                    title: "Não deu para conectar".into(),
                    text: String::new(),
                };
            }
        }
        capturar(&ctx, &mut app, nome);
    }
}

#[test]
#[ignore = "gera target/telas/*.png para comparar com o Stitch"]
fn telas_png_assistindo() {
    let ctx = fresh_ctx();
    let mut app = app_base(&ctx);
    assistir(&mut app, Phase::Live);
    app.watches[0].watch.test_set_progress(true, true, true);
    *app.watches[0].watch.phase.lock().unwrap() = Phase::Connecting("Reconectando…".into());
    capturar(&ctx, &mut app, "09");
}

#[test]
#[ignore = "gera target/telas/*.png para comparar com o Stitch"]
fn telas_png_sala() {
    for nome in ["08", "10", "11", "12"] {
        let ctx = fresh_ctx();
        let mut app = app_base(&ctx);
        sala(&mut app, if nome == "08" { 1 } else { 3 });
        match nome {
            "08" => {
                let w = &app.watches[0].watch;
                w.test_set_track_present(TrackKind::Webcam, false);
                w.test_prove_layer(TrackKind::Screen, Layer::Low);
                seed_stats(w, TrackKind::Screen, 640, 360, 30.0, 900, Some(98));
                let budget = app.decode_budget.clone();
                budget.enable_modo_leve_ladder();
                let dono = budget.begin_owner_session("w-teste:");
                budget.set_focus_key(Some("w-teste:tela".to_string()));
                for _ in 0..3 {
                    budget.publish_at("w-teste:", dono, hot_room_costs("w-teste:"), Instant::now());
                }
            }
            "11" => app.watches[0].focus_kind = TrackKind::Webcam,
            "12" => {
                app.cfg.stream_volume = 1.0;
                app.watches[0].volume = 0.85;
                app.watches[1].volume = 0.6;
                app.watches[2].muted = true;
                let budget = app.decode_budget.clone();
                budget.enable_modo_leve_ladder();
                let dono = budget.begin_owner_session("w-teste:");
                budget.set_focus_key(Some("w-teste:tela".to_string()));
                budget.publish_at("w-teste:", dono, hot_room_costs("w-teste:"), Instant::now());
                ctx.data_mut(|d| {
                    d.insert_temp(egui::Id::unique("watch-sound-quality-panel"), true)
                });
            }
            _ => {}
        }
        capturar(&ctx, &mut app, nome);
    }
}
