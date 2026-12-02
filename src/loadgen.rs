//! Synthetic "game" for the A/B protocol (METRICS §1): renders uncapped (no vsync) and records its
//! own frame times. It's a proxy, not a replacement for PresentMon in a real game.

use eframe::egui::{self, Color32, Pos2, Stroke};
use std::time::{Duration, Instant};

struct LoadGen {
    times: Vec<f32>,
    last: Instant,
    start: Instant,
    secs: u64,
    out: String,
}

impl eframe::App for LoadGen {
    fn ui(&mut self, ui: &mut egui::Ui, _f: &mut eframe::Frame) {
        let now = Instant::now();
        // Skip the first second (window creation, shader warm-up).
        if now.duration_since(self.start) > Duration::from_secs(1) {
            self.times
                .push(now.duration_since(self.last).as_secs_f32() * 1000.0);
        }
        self.last = now;
        let t = now.duration_since(self.start).as_secs_f32();
        let rect = ui.max_rect();
        let p = ui.painter();
        p.rect_filled(rect, 0.0, Color32::from_rgb(10, 12, 18));
        if rect.width() > 1.0 && rect.height() > 1.0 {
            // ~6k moving primitives: steady CPU tessellation + GPU fill load, full-screen motion.
            for i in 0..1500 {
                let f = i as f32;
                let x =
                    rect.left() + (f * 37.0 + t * 240.0 * (1.0 + (f * 0.01).sin())) % rect.width();
                let y = rect.top() + (f * 91.0 + t * 130.0) % rect.height();
                let c = Color32::from_rgb(
                    (f * 3.0) as u8,
                    (f * 7.0 + t * 90.0) as u8,
                    (255.0 - f) as u8,
                );
                p.circle(Pos2::new(x, y), 6.0 + (f % 9.0), c, Stroke::NONE);
            }
        }
        if self.out.is_empty() && now.duration_since(self.start) >= Duration::from_secs(self.secs) {
            let mut v = self.times.clone();
            v.sort_by(f32::total_cmp);
            self.out = if v.is_empty() {
                "loadgen: frames 0 (use --seconds >= 2)".into()
            } else {
                let n = v.len();
                let avg = (v.iter().sum::<f32>() / n as f32).max(1e-6);
                let p99 = v[((n - 1) as f32 * 0.99) as usize];
                let tail = &v[(n - 1).saturating_sub(n / 100)..];
                let low1 = (tail.iter().sum::<f32>() / tail.len() as f32).max(1e-6);
                format!(
                    "loadgen: frames {} avg_fps {:.1} frametime_avg {:.3} ms p99 {:.3} ms 1%low_fps {:.1}",
                    n,
                    1000.0 / avg,
                    avg,
                    p99,
                    1000.0 / low1
                )
            };
            println!("{}", self.out);
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ui.ctx().request_repaint();
    }
}

pub fn run(secs: u64) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("instScreen loadgen")
            .with_inner_size([1600.0, 900.0])
            .with_position([40.0, 40.0]),
        glow_options: eframe::egui_glow::GlowConfiguration {
            vsync: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let now = Instant::now();
    eframe::run_native(
        "instScreen loadgen",
        options,
        Box::new(move |_| {
            Ok(Box::new(LoadGen {
                times: Vec::with_capacity(100_000),
                last: now,
                start: now,
                secs,
                out: String::new(),
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}
