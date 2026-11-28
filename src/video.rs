//! Draws decoded NV12 frames inside egui: two GL textures (Y, UV) + a BT.709 shader.
//! The CPU only copies the planes into textures; color conversion and scaling run on the GPU.

use eframe::egui;
use eframe::egui_glow;
use eframe::glow::{self, HasContext};
use std::sync::{Arc, Mutex};

use crate::decoder::Nv12;

struct Gl {
    prog: glow::Program,
    vao: glow::VertexArray,
    ty: glow::Texture,
    tuv: glow::Texture,
    size: (u32, u32),
    crop: (f32, f32),
    has_frame: bool,
}

/// Lives for the whole app; reused by every watch.
#[derive(Clone, Default)]
pub struct VideoView {
    gl: Arc<Mutex<Option<Result<Gl, String>>>>,
}

/// Largest rect with the video's aspect ratio inside `outer`, centered.
pub fn fit(outer: egui::Rect, w: u32, h: u32) -> egui::Rect {
    if w == 0 || h == 0 {
        return outer;
    }
    let ar = w as f32 / h as f32;
    let size = if outer.width() / outer.height() > ar {
        egui::vec2(outer.height() * ar, outer.height())
    } else {
        egui::vec2(outer.width(), outer.width() / ar)
    };
    egui::Rect::from_center_size(outer.center(), size)
}

impl VideoView {
    /// Paints the newest frame from `slot` (or the previous one) into `rect`.
    pub fn paint(&self, ui: &egui::Ui, rect: egui::Rect, slot: Arc<Mutex<Option<Nv12>>>) {
        let gl = self.gl.clone();
        let cb = egui_glow::CallbackFn::new(move |_info, painter| {
            let ctx = painter.gl();
            let mut g = gl.lock().unwrap();
            let g = g.get_or_insert_with(|| unsafe { Gl::new(ctx) });
            let Ok(g) = g else { return };
            unsafe {
                if let Some(f) = slot.lock().unwrap().take() {
                    g.upload(ctx, &f);
                }
                if g.has_frame {
                    g.draw(ctx);
                }
            }
        });
        ui.painter().add(egui::PaintCallback {
            rect,
            callback: Arc::new(cb),
        });
    }

    pub fn error(&self) -> Option<String> {
        match self.gl.lock().unwrap().as_ref() {
            Some(Err(e)) => Some(e.clone()),
            _ => None,
        }
    }
}

impl Gl {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        let v = egui_glow::ShaderVersion::get(gl);
        if !v.is_new_shader_interface() {
            return Err("OpenGL 3 indisponível nesta placa de vídeo.".into());
        }
        let decl = v.version_declaration();
        let prec = if v.is_embedded() {
            "precision mediump float;\n"
        } else {
            ""
        };
        let vs = format!(
            "{decl}uniform vec2 crop;\nout vec2 uv;\nvoid main() {{\n  vec2 p = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));\n  uv = vec2(p.x, 1.0 - p.y) * crop;\n  gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);\n}}\n"
        );
        // BT.709 limited range (the host encoder signals 709 / 16-235).
        let fs = format!(
            "{decl}{prec}in vec2 uv;\nuniform sampler2D ty;\nuniform sampler2D tuv;\nout vec4 color;\nvoid main() {{\n  float y = (texture(ty, uv).r - 0.0627451) * 1.1643836;\n  vec2 c = (texture(tuv, uv).rg - 0.5) * 1.1383929;\n  vec3 rgb = vec3(y + 1.5748 * c.y, y - 0.1873243 * c.x - 0.4681243 * c.y, y + 1.8556 * c.x);\n  color = vec4(clamp(rgb, 0.0, 1.0), 1.0);\n}}\n"
        );
        unsafe {
            let prog = gl.create_program()?;
            for (ty, src) in [(glow::VERTEX_SHADER, vs), (glow::FRAGMENT_SHADER, fs)] {
                let s = gl.create_shader(ty)?;
                gl.shader_source(s, &src);
                gl.compile_shader(s);
                if !gl.get_shader_compile_status(s) {
                    return Err(format!("shader: {}", gl.get_shader_info_log(s)));
                }
                gl.attach_shader(prog, s);
                gl.delete_shader(s);
            }
            gl.link_program(prog);
            if !gl.get_program_link_status(prog) {
                return Err(format!("shader: {}", gl.get_program_info_log(prog)));
            }
            let tex = || -> Result<glow::Texture, String> {
                let t = gl.create_texture()?;
                gl.bind_texture(glow::TEXTURE_2D, Some(t));
                for (k, v) in [
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                ] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
                }
                Ok(t)
            };
            Ok(Self {
                prog,
                vao: gl.create_vertex_array()?,
                ty: tex()?,
                tuv: tex()?,
                size: (0, 0),
                crop: (1.0, 1.0),
                has_frame: false,
            })
        }
    }

    unsafe fn upload(&mut self, gl: &glow::Context, f: &Nv12) {
        let (s, r) = (f.stride, f.rows);
        let y_len = (s * r) as usize;
        unsafe {
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            let planes = [
                (self.ty, glow::R8, glow::RED, s, r, &f.data[..y_len]),
                (
                    self.tuv,
                    glow::RG8,
                    glow::RG,
                    s / 2,
                    r / 2,
                    &f.data[y_len..],
                ),
            ];
            for (t, ifmt, fmt, w, h, px) in planes {
                gl.bind_texture(glow::TEXTURE_2D, Some(t));
                if self.size == (s, r) {
                    gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        0,
                        0,
                        w as i32,
                        h as i32,
                        fmt,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(px)),
                    );
                } else {
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        ifmt as i32,
                        w as i32,
                        h as i32,
                        0,
                        fmt,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(px)),
                    );
                }
            }
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        }
        self.size = (s, r);
        self.crop = (f.w as f32 / s as f32, f.h as f32 / r as f32);
        self.has_frame = true;
    }

    unsafe fn draw(&self, gl: &glow::Context) {
        unsafe {
            gl.use_program(Some(self.prog));
            gl.uniform_2_f32(
                gl.get_uniform_location(self.prog, "crop").as_ref(),
                self.crop.0,
                self.crop.1,
            );
            gl.uniform_1_i32(gl.get_uniform_location(self.prog, "ty").as_ref(), 0);
            gl.uniform_1_i32(gl.get_uniform_location(self.prog, "tuv").as_ref(), 1);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.ty));
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.tuv));
            gl.bind_vertex_array(Some(self.vao));
            gl.disable(glow::BLEND);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.enable(glow::BLEND);
            gl.bind_vertex_array(None);
            gl.active_texture(glow::TEXTURE0);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fit_letterboxes() {
        let outer = eframe::egui::Rect::from_min_size(
            Default::default(),
            eframe::egui::vec2(1000.0, 1000.0),
        );
        let r = super::fit(outer, 1920, 1080);
        assert_eq!(r.width(), 1000.0);
        assert!((r.height() - 562.5).abs() < 0.01);
        assert_eq!(r.center(), outer.center());
    }
}
