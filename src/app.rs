//! Desktop UI (egui) + tray icon + global hotkey. Screens follow the instScreen UI canvas:
//! "Pronto para transmitir" and "Ao vivo". Closing the window hides it to the tray (D10, D11).

use anyhow::Result;
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::audio::{self, AudioMode};
use crate::capture::{self, Source};
use crate::config::{AppConfig, AudioChoice, SourceChoice};
use crate::gpu::Gpu;
use crate::pipeline::Preset;
use crate::relay::RelayConfig;
use crate::session::{Session, SessionConfig};

const BG: Color32 = Color32::from_rgb(0x0E, 0x10, 0x14);
const S1: Color32 = Color32::from_rgb(0x12, 0x14, 0x1A);
const S2: Color32 = Color32::from_rgb(0x16, 0x19, 0x20);
const SEL: Color32 = Color32::from_rgb(0x1B, 0x21, 0x33);
const LINE: Color32 = Color32::from_rgb(0x2A, 0x2F, 0x3A);
const TX: Color32 = Color32::from_rgb(0xEC, 0xEE, 0xF2);
const MUT: Color32 = Color32::from_rgb(0xA0, 0xA8, 0xB8);
const ACC: Color32 = Color32::from_rgb(0x7C, 0x9C, 0xFF);
const LIVE: Color32 = Color32::from_rgb(0xFF, 0x8A, 0x7E);
const WARN: Color32 = Color32::from_rgb(0xFF, 0xB8, 0x6B);

pub const TITLE: &str = "instScreen";

enum Cmd {
    Toggle,
    Show,
    Quit,
}

pub struct App {
    gpu: Option<Arc<Gpu>>,
    cfg: AppConfig,
    session: Option<Session>,
    error: Option<String>,
    monitors: Vec<Source>,
    windows: Vec<Source>,
    apps: Vec<String>,
    discord: bool,
    cmd_rx: Receiver<Cmd>,
    tray: Option<TrayIcon>,
    tray_live: bool,
    toggle_item: MenuItem,
    _hotkeys: Option<GlobalHotKeyManager>,
    hotkey_ok: bool,
    quitting: bool,
    measuring: Option<Receiver<Result<f32, String>>>,
    copied: Option<(String, std::time::Instant)>,
    hidden: bool,
    /// Hidden in the tray and not streaming: a helper thread hands our RAM back to Windows (M5.4).
    idle_hidden: Arc<std::sync::atomic::AtomicBool>,
}

/// Empties the working set (pages go to the standby list; nothing is lost). M5.4.
fn trim_working_set() {
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(
            windows::Win32::System::Threading::GetCurrentProcess(),
        );
    }
}

fn icon_rgba(color: [u8; 3], dot: bool) -> Vec<u8> {
    // 32x32 monitor glyph; optional "live" dot. Drawn in code: no image assets to ship.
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
                    put(x, y, [0xFF, 0x6B, 0x5E]);
                }
            }
        }
    }
    px
}

fn tray_icon(live: bool) -> tray_icon::Icon {
    let c = if live {
        [0xFF, 0x6B, 0x5E]
    } else {
        [0xA0, 0xA8, 0xB8]
    };
    tray_icon::Icon::from_rgba(icon_rgba(c, live), 32, 32).expect("icon")
}

pub fn window_icon() -> egui::IconData {
    egui::IconData {
        rgba: icon_rgba([0x7C, 0x9C, 0xFF], false),
        width: 32,
        height: 32,
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext) -> Self {
        style(&cc.egui_ctx);
        let (tx, cmd_rx) = channel::<Cmd>();
        let ctx = cc.egui_ctx.clone();

        // Tray + menu (D10). Handlers run on this (UI) thread's message pump; they only enqueue
        // a command and wake `logic`, which also runs while the window is hidden.
        let toggle_item = MenuItem::new("Iniciar transmissão", true, None);
        let open_item = MenuItem::new("Abrir instScreen", true, None);
        let quit_item = MenuItem::new("Sair", true, None);
        let menu = Menu::new();
        let _ = menu.append_items(&[
            &open_item,
            &toggle_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ]);
        let tray = TrayIconBuilder::new()
            .with_tooltip("instScreen — parado")
            .with_icon(tray_icon(false))
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .ok();
        let ids = (
            open_item.id().clone(),
            toggle_item.id().clone(),
            quit_item.id().clone(),
        );
        let (t1, c1) = (tx.clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let cmd = if e.id == ids.0 {
                Cmd::Show
            } else if e.id == ids.1 {
                Cmd::Toggle
            } else if e.id == ids.2 {
                Cmd::Quit
            } else {
                return;
            };
            let _ = t1.send(cmd);
            c1.request_repaint();
        })));
        let (t2, c2) = (tx.clone(), ctx.clone());
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
            | TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            } = e
            {
                let _ = t2.send(Cmd::Show);
                c2.request_repaint();
            }
        }));

        // Global hotkey Ctrl+Shift+L (D10).
        let hk = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
        let manager = GlobalHotKeyManager::new().ok();
        let hotkey_ok = manager
            .as_ref()
            .map(|m| m.register(hk).is_ok())
            .unwrap_or(false);
        let hk_id = hk.id();
        let (t3, c3) = (tx, ctx);
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            if e.id == hk_id && e.state == HotKeyState::Pressed {
                let _ = t3.send(Cmd::Toggle);
                c3.request_repaint();
            }
        }));

        let mut app = Self {
            gpu: None, // created on first start: keeps the idle tray app light (M5.4)
            cfg: AppConfig::load(),
            session: None,
            error: None,
            monitors: vec![],
            windows: vec![],
            apps: vec![],
            discord: false,
            cmd_rx,
            tray,
            tray_live: false,
            toggle_item,
            _hotkeys: manager,
            hotkey_ok,
            quitting: false,
            measuring: None,
            copied: None,
            hidden: false,
            idle_hidden: Arc::default(),
        };
        let idle = app.idle_hidden.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if idle.load(std::sync::atomic::Ordering::Relaxed) {
                    trim_working_set();
                    std::thread::sleep(Duration::from_secs(28));
                }
            }
        });
        app.refresh_sources();
        // Test hook: start live immediately (used for screenshots/soak tests without clicking).
        if std::env::var_os("INSTSCREEN_AUTOSTART").is_some() {
            app.start();
        }
        app
    }

    fn refresh_sources(&mut self) {
        self.monitors = capture::monitors().into_iter().map(|(_, s)| s).collect();
        self.windows = capture::windows_list()
            .into_iter()
            .filter(|w| w.label() != TITLE)
            .collect();
        let mut apps: Vec<String> = audio::processes()
            .into_iter()
            .map(|(_, _, n)| n)
            .filter(|n| n.to_lowercase().ends_with(".exe") && !is_system_process(n))
            .collect();
        apps.sort_by_key(|a| a.to_lowercase());
        apps.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        self.apps = apps;
        self.discord = audio::discord_pid().is_some();
    }

    fn resolve_source(&self) -> Result<Source, String> {
        match &self.cfg.source {
            SourceChoice::Monitor(i) => self
                .monitors
                .get(*i)
                .or(self.monitors.first())
                .cloned()
                .ok_or("Nenhum monitor encontrado.".into()),
            SourceChoice::Window(title) => capture::windows_list()
                .into_iter()
                .find(|w| matches!(w, Source::Window { title: t, .. } if t == title))
                .ok_or(format!("A janela \"{title}\" não está aberta.")),
        }
    }

    fn resolve_audio(&self) -> Result<AudioMode, String> {
        Ok(match &self.cfg.audio {
            AudioChoice::Auto => AudioMode::default_auto(),
            AudioChoice::System => AudioMode::System,
            AudioChoice::Off => AudioMode::Off,
            AudioChoice::App(exe) => {
                let pid = audio::root_pid(exe).ok_or(format!("{exe} não está aberto."))?;
                AudioMode::App {
                    pid,
                    name: exe.trim_end_matches(".exe").to_string(),
                }
            }
        })
    }

    fn start(&mut self) {
        self.error = None;
        if self.gpu.is_none() {
            match Gpu::new() {
                Ok(g) => self.gpu = Some(Arc::new(g)),
                Err(e) => return self.error = Some(format!("Sem GPU compatível com D3D11: {e:#}")),
            }
        }
        let gpu = self.gpu.clone().unwrap();
        let source = match self.resolve_source() {
            Ok(s) => s,
            Err(e) => return self.error = Some(e),
        };
        let audio = match self.resolve_audio() {
            Ok(a) => a,
            Err(e) => return self.error = Some(e),
        };
        let cfg = SessionConfig {
            source,
            preset: Preset::ALL[self.cfg.preset].1,
            audio,
            upload_kbps: (self.cfg.upload_mbps * 1000.0) as u32,
            max_peers: self.cfg.max_viewers,
            http_port: self.cfg.http_port,
            relay: Some(RelayConfig {
                brokers: self.cfg.brokers.clone(),
                viewer_url: self.cfg.viewer_url.clone(),
            }),
            stats_csv: std::env::var("INSTSCREEN_STATS_CSV").ok(),
        };
        self.cfg.save();
        match Session::start(gpu, cfg) {
            Ok(s) => {
                eprintln!(
                    "[live] internet: {:?} lan: {:?}",
                    s.internet_link, s.lan_links
                );
                self.session = Some(s)
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn stop(&mut self) {
        self.session = None;
    }

    fn set_window_visible(&mut self, ctx: &egui::Context, v: bool) {
        self.hidden = !v;
        self.idle_hidden.store(
            !v && self.session.is_none(),
            std::sync::atomic::Ordering::Relaxed,
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(v));
        if v {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn sync_tray(&mut self) {
        let live = self.session.is_some();
        if live != self.tray_live {
            self.tray_live = live;
            if let Some(t) = &self.tray {
                let _ = t.set_icon(Some(tray_icon(live)));
                let _ = t.set_tooltip(Some(if live {
                    "instScreen — AO VIVO"
                } else {
                    "instScreen — parado"
                }));
            }
            self.toggle_item.set_text(if live {
                "Parar transmissão"
            } else {
                "Iniciar transmissão"
            });
        }
    }

    fn copy(&mut self, ui: &egui::Ui, text: &str) {
        ui.ctx().copy_text(text.to_string());
        self.copied = Some((text.to_string(), std::time::Instant::now()));
    }

    fn was_copied(&self, text: &str) -> bool {
        self.copied
            .as_ref()
            .is_some_and(|(t, at)| t == text && at.elapsed() < Duration::from_secs(2))
    }
}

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

fn style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = S1;
    v.extreme_bg_color = S2;
    v.faint_bg_color = S2;
    v.override_text_color = Some(TX);
    v.selection.bg_fill = Color32::from_rgb(0x24, 0x30, 0x4F);
    v.selection.stroke = Stroke::new(1.0, Color32::from_rgb(0xC9, 0xD5, 0xFF));
    v.widgets.inactive.bg_fill = S2;
    v.widgets.inactive.weak_bg_fill = S2;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
    v.widgets.hovered.weak_bg_fill = SEL;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACC);
    v.widgets.active.weak_bg_fill = SEL;
    v.hyperlink_color = Color32::from_rgb(0xA9, 0xBC, 0xFF);
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
        &mut v.widgets.noninteractive,
    ] {
        w.corner_radius = CornerRadius::same(10);
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        s.spacing.item_spacing = Vec2::new(10.0, 10.0);
        s.spacing.button_padding = Vec2::new(14.0, 8.0);
        s.spacing.interact_size.y = 36.0;
        for (_, f) in s.text_styles.iter_mut() {
            f.size *= 1.08;
        }
    });
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(4.0);
    ui.label(
        RichText::new(title.to_uppercase())
            .size(12.0)
            .strong()
            .color(MUT),
    );
}

/// A radio "card": big target (≥44 px), selected state = accent border.
fn card(ui: &mut egui::Ui, selected: bool, title: &str, sub: &str, width: f32) -> egui::Response {
    let fill = if selected { SEL } else { S2 };
    let stroke = Stroke::new(
        if selected { 1.5 } else { 1.0 },
        if selected { ACC } else { LINE },
    );
    let r = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(width - 26.0);
            ui.set_min_height(40.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.label(RichText::new(title).strong().color(if selected {
                    Color32::from_rgb(0xC9, 0xD5, 0xFF)
                } else {
                    TX
                }));
                ui.label(RichText::new(sub).size(12.5).color(MUT));
            });
        })
        .response;
    let r = r
        .interact(egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, title));
    r
}

fn primary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).strong().size(15.5).color(BG))
            .fill(ACC)
            .min_size(Vec2::new(0.0, 46.0))
            .corner_radius(12),
    )
}

fn hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                Cmd::Toggle => {
                    if self.session.is_some() {
                        self.stop();
                    } else {
                        self.start();
                        if self.error.is_some() {
                            self.set_window_visible(ctx, true); // show what went wrong
                        }
                    }
                }
                Cmd::Show => self.set_window_visible(ctx, true),
                Cmd::Quit => {
                    self.quitting = true;
                    self.stop();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if let Some(s) = &self.session {
            if s.is_stopped() {
                self.error = s
                    .end_reason
                    .lock()
                    .unwrap()
                    .clone()
                    .or(Some("A transmissão parou.".into()));
                self.session = None;
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            // Close button = hide to tray; "Sair" in the tray menu really quits.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_window_visible(ctx, false);
        }
        if let Some(rx) = &self.measuring {
            if let Ok(r) = rx.try_recv() {
                match r {
                    Ok(mbps) => {
                        self.cfg.upload_mbps = (mbps * 10.0).round() / 10.0;
                        self.cfg.save();
                    }
                    Err(e) => self.error = Some(format!("Não deu para medir o upload: {e}")),
                }
                self.measuring = None;
            }
        }
        self.sync_tray();
        self.idle_hidden.store(
            self.hidden && self.session.is_none(),
            std::sync::atomic::Ordering::Relaxed,
        );
        // Keep `logic` ticking while live (also when hidden) to watch the session.
        if self.session.is_some() || self.measuring.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Frame::new().fill(BG).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            self.header(ui);
            ui.add(egui::Separator::default().spacing(0.0));
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(24, 16))
                .show(ui, |ui| {
                    if let Some(e) = self.error.clone() {
                        egui::Frame::new()
                            .fill(Color32::from_rgb(0x3A, 0x2A, 0x18))
                            .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x4A, 0x23)))
                            .corner_radius(10)
                            .inner_margin(12)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(e).color(WARN));
                                    if ui.small_button("Fechar").clicked() {
                                        self.error = None;
                                    }
                                });
                            });
                    }
                    if self.session.is_some() {
                        self.live(ui)
                    } else {
                        self.ready(ui)
                    }
                });
        });
    }
}

impl App {
    fn header(&mut self, ui: &mut egui::Ui) {
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(24, 14))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("instScreen").size(20.0).strong());
                    match &self.session {
                        Some(s) => {
                            ui.label(
                                RichText::new(format!("AO VIVO · {}", hms(s.started.elapsed())))
                                    .strong()
                                    .color(LIVE),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "{}×{} · {}",
                                            s.out_size.0, s.out_size.1, s.encoder_name
                                        ))
                                        .size(12.5)
                                        .color(MUT),
                                    );
                                },
                            );
                        }
                        None => {
                            ui.label(RichText::new("Pronto").color(MUT));
                        }
                    }
                });
            });
    }

    fn ready(&mut self, ui: &mut egui::Ui) {
        let w = ui.available_width();
        let col = (w - 20.0) / 3.0;

        ui.horizontal(|ui| {
            section(ui, "O que transmitir");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Atualizar lista").clicked() {
                    self.refresh_sources();
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            for (i, m) in self.monitors.clone().iter().enumerate().take(2) {
                let Source::Monitor { w: mw, h: mh, .. } = m else {
                    continue;
                };
                let sel = self.cfg.source == SourceChoice::Monitor(i);
                let sub = format!("{mw}×{mh}{}", if i == 0 { " · principal" } else { "" });
                if card(ui, sel, &format!("Monitor {}", i + 1), &sub, col).clicked() {
                    self.cfg.source = SourceChoice::Monitor(i);
                }
            }
            let is_win = matches!(self.cfg.source, SourceChoice::Window(_));
            if card(ui, is_win, "Uma janela", "Escolher na lista…", col).clicked() && !is_win {
                self.cfg.source = SourceChoice::Window(
                    self.windows.first().map(|w| w.label()).unwrap_or_default(),
                );
            }
        });
        if let SourceChoice::Window(title) = &mut self.cfg.source {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Janela").color(MUT));
                egui::ComboBox::from_id_salt("win")
                    .width(ui.available_width())
                    .selected_text(title.as_str())
                    .show_ui(ui, |ui| {
                        for wnd in &self.windows {
                            ui.selectable_value(title, wnd.label(), wnd.label());
                        }
                    });
            });
        }

        section(ui, "Áudio");
        ui.horizontal_wrapped(|ui| {
            let auto_title = if self.discord {
                "Sistema sem o Discord"
            } else {
                "Todo o sistema"
            };
            let auto_sub = if self.discord {
                "Sua voz do Discord não vaza"
            } else {
                "Tudo que você ouve"
            };
            let opts: [(AudioChoice, &str, &str); 3] = [
                (AudioChoice::Auto, auto_title, auto_sub),
                (
                    AudioChoice::App(self.apps.first().cloned().unwrap_or_default()),
                    "Só um app",
                    "Ex.: só o jogo",
                ),
                (AudioChoice::Off, "Sem áudio", "Só vídeo"),
            ];
            for (choice, t, s) in opts {
                let sel = std::mem::discriminant(&self.cfg.audio)
                    == std::mem::discriminant(&choice)
                    || (matches!(choice, AudioChoice::Auto)
                        && self.cfg.audio == AudioChoice::System);
                if card(ui, sel, t, s, col).clicked() && !sel {
                    self.cfg.audio = choice;
                }
            }
        });
        if let AudioChoice::App(exe) = &mut self.cfg.audio {
            ui.horizontal(|ui| {
                ui.label(RichText::new("App").color(MUT));
                egui::ComboBox::from_id_salt("app")
                    .width(ui.available_width())
                    .selected_text(exe.as_str())
                    .show_ui(ui, |ui| {
                        for a in &self.apps {
                            ui.selectable_value(exe, a.clone(), a.as_str());
                        }
                    });
            });
        }

        section(ui, "Qualidade");
        ui.horizontal(|ui| {
            for (i, (name, _)) in Preset::ALL.iter().enumerate() {
                if ui
                    .add(
                        egui::Button::selectable(self.cfg.preset == i, *name)
                            .min_size(Vec2::new(0.0, 40.0)),
                    )
                    .clicked()
                {
                    self.cfg.preset = i;
                }
            }
        });
        egui::Frame::new()
            .fill(S2)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(12)
            .inner_margin(12)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label("Seu upload:");
                    ui.add(
                        egui::DragValue::new(&mut self.cfg.upload_mbps)
                            .range(0.0..=2000.0)
                            .speed(1.0)
                            .suffix(" Mbps"),
                    );
                    let per = Preset::ALL[self.cfg.preset].1.kbps as f32 / 1000.0;
                    if self.cfg.upload_mbps > 0.0 {
                        let fits = ((self.cfg.upload_mbps * 0.7) / per).floor() as usize;
                        ui.label(
                            RichText::new(format!(
                                "· cabe até {} amigo(s) a {per:.1} Mbps",
                                fits.min(self.cfg.max_viewers)
                            ))
                            .color(MUT),
                        );
                    } else {
                        ui.label(
                            RichText::new("· desconhecido (ajuste automático pela rede)")
                                .color(MUT),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.measuring.is_some() {
                            ui.spinner();
                            ui.label(RichText::new("medindo…").color(MUT));
                        } else if ui.link("medir").clicked() {
                            let (tx, rx) = channel();
                            self.measuring = Some(rx);
                            let ctx = ui.ctx().clone();
                            std::thread::spawn(move || {
                                let _ = tx.send(
                                    crate::netcheck::measure_upload_mbps()
                                        .map_err(|e| e.to_string()),
                                );
                                ctx.request_repaint();
                            });
                        }
                    });
                });
            });

        ui.add_space(8.0);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if self.hotkey_ok {
                    "Atalho Ctrl + Shift + L"
                } else {
                    "Atalho indisponível (em uso por outro app)"
                })
                .size(12.5)
                .color(MUT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if primary(ui, "Iniciar transmissão").clicked() {
                    self.start();
                }
            });
        });
    }

    fn live(&mut self, ui: &mut egui::Ui) {
        let (link, lan, peers, snap, relay, upload_kbps, max) = {
            let s = self.session.as_ref().unwrap();
            (
                s.internet_link.clone(),
                s.lan_links.first().cloned(),
                s.hub.peers(),
                s.last.lock().unwrap().clone(),
                s.relay_status(),
                *s.hub.upload_kbps.lock().unwrap(),
                *s.hub.max_peers.lock().unwrap(),
            )
        };
        section(ui, "Link para os amigos");
        if let Some(link) = &link {
            ui.horizontal(|ui| {
                let mut shown = link.clone();
                ui.add(
                    egui::TextEdit::singleline(&mut shown)
                        .desired_width(ui.available_width() - 210.0)
                        .font(egui::TextStyle::Monospace),
                );
                let label = if self.was_copied(link) {
                    "Copiado!"
                } else {
                    "Copiar"
                };
                if primary(ui, label).clicked() {
                    self.copy(ui, link);
                }
                if ui
                    .add(egui::Button::new("Novo link").min_size(Vec2::new(0.0, 46.0)))
                    .on_hover_text("Gera um link novo e derruba quem está com o antigo")
                    .clicked()
                {
                    self.stop();
                    self.start();
                    return;
                }
            });
        }
        ui.horizontal(|ui| {
            match relay {
                Some((c, n)) if c > 0 => ui.label(
                    RichText::new(format!(
                        "Sinalização pela internet: ok ({c}/{n} servidores)"
                    ))
                    .size(12.5)
                    .color(MUT),
                ),
                Some((_, n)) => ui.label(
                    RichText::new(format!("Sinalização pela internet: conectando… (0/{n})"))
                        .size(12.5)
                        .color(WARN),
                ),
                None => ui.label(
                    RichText::new("Sinalização pela internet desativada")
                        .size(12.5)
                        .color(WARN),
                ),
            };
            if let Some(lan) = &lan {
                ui.label(RichText::new("· Mesma rede:").size(12.5).color(MUT));
                if ui
                    .link(
                        RichText::new(if self.was_copied(lan) {
                            "copiado!"
                        } else {
                            "copiar link local"
                        })
                        .size(12.5),
                    )
                    .clicked()
                {
                    self.copy(ui, lan);
                }
            }
        });

        section(ui, &format!("Assistindo · {} de {}", peers.len(), max));
        egui::Frame::new()
            .fill(S2)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(12)
            .inner_margin(8)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if peers.is_empty() {
                    ui.label(
                        RichText::new("Ninguém ainda. Mande o link para os amigos.").color(MUT),
                    );
                }
                let mut kick = None;
                for p in &peers {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&p.name).strong());
                        let bad = p.loss_pct.unwrap_or(0.0) > 5.0 || p.rtt_ms.unwrap_or(0) > 250;
                        let route = if !p.connected {
                            "conectando…".to_string()
                        } else if bad {
                            "rede instável".into()
                        } else {
                            p.route.clone()
                        };
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(egui::Button::new("Expulsar").min_size(Vec2::new(0.0, 36.0)))
                                .on_hover_text(format!("Expulsar {}", p.name))
                                .clicked()
                            {
                                kick = Some(p.id);
                            }
                            ui.label(
                                RichText::new(format!("{:.1} Mbps", p.sent_kbps as f32 / 1000.0))
                                    .color(MUT),
                            );
                            ui.label(
                                RichText::new(
                                    p.rtt_ms.map(|r| format!("{r} ms")).unwrap_or("–".into()),
                                )
                                .color(MUT),
                            );
                            ui.label(RichText::new(route).color(if bad { WARN } else { MUT }));
                        });
                    });
                }
                if let Some(id) = kick {
                    self.session.as_ref().unwrap().hub.kick(id);
                }
            });

        ui.horizontal(|ui| {
            let sent: u32 = peers.iter().map(|p| p.sent_kbps).sum();
            let stat = |ui: &mut egui::Ui, k: &str, v: String| {
                egui::Frame::new()
                    .fill(S2)
                    .stroke(Stroke::new(1.0, LINE))
                    .corner_radius(12)
                    .inner_margin(12)
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(k).size(12.0).color(MUT));
                            ui.label(RichText::new(v).size(19.0).strong());
                        });
                    });
            };
            if upload_kbps > 0 {
                stat(
                    ui,
                    "Upload usado",
                    format!(
                        "{:.1} / {:.0} Mbps",
                        sent as f32 / 1000.0,
                        upload_kbps as f32 / 1000.0
                    ),
                );
            } else {
                stat(
                    ui,
                    "Upload usado",
                    format!("{:.1} Mbps", sent as f32 / 1000.0),
                );
            }
            stat(ui, "Encode p99", format!("{:.1} ms", snap.encode_p99));
            stat(ui, "Stream", format!("{:.0} fps", snap.fps_encoded));
            stat(
                ui,
                "Bitrate",
                format!("{:.1} Mbps", snap.target_kbps as f32 / 1000.0),
            );
        });

        ui.add_space(6.0);
        ui.separator();
        ui.horizontal(|ui| {
            let limited = peers.iter().any(|p| {
                p.bwe_kbps
                    .is_some_and(|b| b < snap.target_kbps.max(1) + 200)
            });
            ui.label(
                RichText::new(if limited {
                    "Bitrate ajustado para a pior rede · 1 encode para todos"
                } else {
                    "1 encode para todos os amigos"
                })
                .size(12.5)
                .color(MUT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let b = egui::Button::new(
                    RichText::new("Parar transmissão")
                        .strong()
                        .size(15.5)
                        .color(LIVE),
                )
                .fill(BG)
                .stroke(Stroke::new(1.0, Color32::from_rgb(0x6B, 0x2A, 0x23)))
                .min_size(Vec2::new(0.0, 46.0))
                .corner_radius(12);
                if ui.add(b).clicked() {
                    self.stop();
                }
            });
        });
    }
}

pub fn run() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_inner_size([760.0, 640.0])
            .with_min_inner_size([620.0, 520.0])
            .with_icon(window_icon())
            .with_active(
                std::env::var_os("INSTSCREEN_AUTOSTART").is_none()
                    && std::env::var_os("INSTSCREEN_NOFOCUS").is_none(),
            ),
        ..Default::default()
    };
    eframe::run_native(TITLE, options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[allow(dead_code)]
fn _assert_send(_: Sender<Cmd>) {}
