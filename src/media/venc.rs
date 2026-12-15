//! Pure pieces of the Linux video encoder: backend selection, the radeonsi bitrate gate, the
//! GStreamer launch string, NV12 -> I420 conversion and the PTS -> capture-time map.

use openh264::formats::YUVSource;
use std::collections::VecDeque;

// ---------------------------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------------------------

/// Which H.264 encoder produces the bitstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// GStreamer `va` plugin element (`vah264lpenc` or `vah264enc`).
    VaApi { element: &'static str },
    /// The bundled Cisco OpenH264 (software).
    OpenH264,
}

impl Backend {
    /// Human-readable name shown in the stats / UI.
    pub fn display_name(&self) -> String {
        match self {
            Backend::VaApi { element } => format!("VA-API H.264 ({element})"),
            Backend::OpenH264 => "OpenH264 (software)".to_string(),
        }
    }
}

/// The engine actually producing frames: a VA-API encoder that gave up at runtime has been
/// replaced by OpenH264 (`fell_back`), so labels must say so.
pub fn effective_backend(started: Backend, fell_back: bool) -> Backend {
    if fell_back {
        Backend::OpenH264
    } else {
        started
    }
}

/// `INSTSCREEN_ENCODER` override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Override {
    Auto,
    Software,
    Vaapi,
}

impl Override {
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("software" | "sw" | "openh264") => Override::Software,
            Some("vaapi" | "va") => Override::Vaapi,
            _ => Override::Auto,
        }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("INSTSCREEN_ENCODER").ok().as_deref())
    }
}

/// Which VA encoder elements exist in the GStreamer registry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Availability {
    pub vah264lpenc: bool,
    pub vah264enc: bool,
}

/// Backends to try, best first. Auto: `vah264lpenc` -> `vah264enc` -> OpenH264. `Vaapi`: VA
/// elements only (OpenH264 only when none exists). `Software`: OpenH264 only.
pub fn backend_chain(ov: Override, av: Availability) -> Vec<Backend> {
    let mut v = Vec::new();
    if ov != Override::Software {
        if av.vah264lpenc {
            v.push(Backend::VaApi {
                element: "vah264lpenc",
            });
        }
        if av.vah264enc {
            v.push(Backend::VaApi {
                element: "vah264enc",
            });
        }
    }
    if ov != Override::Vaapi || v.is_empty() {
        v.push(Backend::OpenH264);
    }
    v
}

/// The preferred backend: first element of [`backend_chain`].
pub fn select_backend(ov: Override, av: Availability) -> Backend {
    backend_chain(ov, av)
        .first()
        .copied()
        .unwrap_or(Backend::OpenH264)
}

// ---------------------------------------------------------------------------------------------
// Bitrate gate
// ---------------------------------------------------------------------------------------------

/// Minimum spacing between bitrate changes on the VA path: on radeonsi every runtime bitrate
/// change makes the encoder emit an extra IDR.
pub const BITRATE_GATE_MS: u64 = 2000;

/// Coalesces bitrate requests: keeps only the latest value and releases it at most once per
/// interval. A pending keyframe lets it through immediately because the change's own IDR is the
/// requested keyframe (one IDR for both).
#[derive(Debug)]
pub struct BitrateGate {
    interval_ms: u64,
    last_apply_ms: Option<u64>,
    pending: Option<u32>,
}

impl BitrateGate {
    pub fn new(interval_ms: u64) -> Self {
        Self {
            interval_ms,
            last_apply_ms: None,
            pending: None,
        }
    }

    pub fn set_interval(&mut self, interval_ms: u64) {
        self.interval_ms = interval_ms;
    }

    /// Records the newest requested bitrate (older pending values are discarded).
    pub fn request(&mut self, bps: u32) {
        self.pending = Some(bps);
    }

    #[cfg(test)]
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns the bitrate to apply now, if any. `now_ms` is any monotonic millisecond clock.
    pub fn poll(&mut self, now_ms: u64, keyframe_pending: bool) -> Option<u32> {
        let bps = self.pending?;
        let due = match self.last_apply_ms {
            None => true,
            Some(t) => now_ms.saturating_sub(t) >= self.interval_ms,
        };
        if due || keyframe_pending {
            self.pending = None;
            self.last_apply_ms = Some(now_ms);
            Some(bps)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GStreamer launch string
// ---------------------------------------------------------------------------------------------

/// Key-frame distance for the VA encoder. `0` means "auto" (a periodic GOP); the property maximum
/// 1024 makes IDRs effectively on-demand only (Windows MF behaves the same), about 17 s at 60 fps.
pub const VA_KEY_INT_MAX: u32 = 1024;

/// VBV (CPB) buffer for `vah264enc`, in kbit (the unit of its `cpb-size`
/// and `bitrate` properties): two frames' worth at the given rate. It is set
/// once in the launch string; runtime bitrate changes do not rewrite it (a
/// property change in PLAYING is not assumed to be accepted -- whether the
/// element would take a new `cpb-size` in PLAYING is unverified without a
/// VA GPU, so the initial sizing simply persists across rate changes).
pub fn va_vbv_buffer_kbit(bitrate_kbps: u32, fps: u32) -> u32 {
    let fps = u64::from(fps.max(1));
    (u64::from(bitrate_kbps) * 2 / fps).min(u64::from(u32::MAX)) as u32
}

/// Encode pipeline description for a VA element. Properties that are not mutable in PLAYING
/// (`b-frames`, `ref-frames`, `cabac`, `key-int-max`, `aud`) are fixed here. The low-power
/// encoder has no B-frames, so `b-frames` is only set for `vah264enc`.
///
/// `scale` is `(input_w, input_h, output_w, output_h, use_vapostproc)` for
/// a layer fed capture-sized frames: caps with the *output* (`cfg`) size
/// constrain what the scaler hands the encoder — the scaled layer must
/// never be encoded at the capture size. On the `vapostproc` path there
/// is deliberately no input capsfilter: the appsrc's dynamic caps (set
/// from the real `Frame` in `VaEngine::push`) negotiate at `vapostproc`,
/// so a capture that degraded to system memory while the VA encoder is
/// still active is not vetoed by a rigid `memory:VAMemory` input filter
/// (`vapostproc` accepts either memory kind). The `videoscale` path
/// keeps its system-memory input caps.
///
/// Profile requested in the caps is High (CABAC on, no B-frames) at
/// explicit level 4.2 when the mode fits it (`level_4_2`); modes above 4.2
/// leave the level to the driver, which picks the level they require.
/// VA-API offers no Constrained High profile to request, so the SPS
/// constraint byte (`0x0c` vs `0x00`) is driver-dependent: it is never
/// rewritten or masked, and the sender picks its PT from the emitted
/// SPS bytes (see `rtc.rs`), not from this request.
/// IDR cadence is not fixed here beyond the maximum `key-int-max`: the
/// encoder-side IDR gate owns on-demand and safety (~10 s) keyframes.
pub fn va_launch_string(
    element: &str,
    kbps: u32,
    fps: u32,
    level_4_2: bool,
    scale: Option<(u32, u32, u32, u32, bool)>,
) -> String {
    let bframes = if element == "vah264enc" {
        " b-frames=0"
    } else {
        ""
    };
    // `cpb-size` (kbit) is the VBV knob of `vah264enc`; the low-power element
    // has no documented equivalent in the launch string, so it is only
    // applied there when the element exposes it (see the VA engine setup).
    let cpb = if element == "vah264enc" {
        format!(" cpb-size={}", va_vbv_buffer_kbit(kbps, fps))
    } else {
        String::new()
    };
    let level = if level_4_2 { "level=(string)4.2," } else { "" };
    // Optional input scale-down (the low layer fed with capture-sized
    // frames): `vapostproc` is the VA scaler and `videoscale` its
    // system-memory twin. On the `vapostproc` path there are no caps
    // before the scaler — the appsrc's dynamic caps negotiate there, so
    // either VA memory or a capture degraded to system memory is
    // accepted, and only the caps after it (NV12 VA memory at the
    // layer's own output size) constrain the segment. On the
    // `videoscale` path the caps before the scaler carry the input size
    // in system memory. Absent when input already matches the encoder
    // size.
    let fps = fps.max(1);
    let scale_seg = match scale {
        Some((_, _, ow, oh, true)) => format!(
            "vapostproc add-borders=true ! video/x-raw(memory:VAMemory),format=NV12,width={ow},height={oh},framerate={fps}/1 ! "
        ),
        Some((iw, ih, ow, oh, false)) => format!(
            "video/x-raw,format=NV12,width={iw},height={ih},framerate={fps}/1 ! videoscale add-borders=true ! video/x-raw,format=NV12,width={ow},height={oh},framerate={fps}/1 ! "
        ),
        None => String::new(),
    };
    format!(
        "appsrc name=src is-live=true format=time block=false ! \
         {scale_seg}{element} name=enc rate-control=cbr bitrate={kbps}{bframes}{cpb} ref-frames=1 cabac=true \
         aud=false key-int-max={VA_KEY_INT_MAX} ! \
         video/x-h264,profile=high,{level}stream-format=byte-stream,alignment=au ! \
         h264parse config-interval=-1 ! \
         appsink name=out sync=false max-buffers=4 drop=false"
    )
}

// ---------------------------------------------------------------------------------------------
// NV12 -> I420
// ---------------------------------------------------------------------------------------------

/// Tightly packed I420 picture (strides = width, width/2, width/2) for OpenH264.
#[derive(Default)]
pub struct I420 {
    w: usize,
    h: usize,
    data: Vec<u8>,
}

impl I420 {
    #[cfg(test)]
    pub fn dims(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    fn y_len(&self) -> usize {
        self.w * self.h
    }
    fn c_len(&self) -> usize {
        (self.w / 2) * (self.h / 2)
    }
}

impl YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.w, self.w / 2, self.w / 2)
    }
    fn y(&self) -> &[u8] {
        &self.data[..self.y_len()]
    }
    fn u(&self) -> &[u8] {
        &self.data[self.y_len()..self.y_len() + self.c_len()]
    }
    fn v(&self) -> &[u8] {
        let s = self.y_len() + self.c_len();
        &self.data[s..s + self.c_len()]
    }
}

/// Converts an NV12 picture with arbitrary row strides into tightly packed I420, reusing `out`.
/// Returns false (leaving `out` empty) for zero/odd dimensions or planes too short for the
/// given strides. Never panics.
pub fn nv12_to_i420(
    w: usize,
    h: usize,
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    out: &mut I420,
) -> bool {
    out.w = 0;
    out.h = 0;
    out.data.clear();
    if w == 0
        || h == 0
        || !w.is_multiple_of(2)
        || !h.is_multiple_of(2)
        || y_stride < w
        || uv_stride < w
    {
        return false;
    }
    let (cw, ch) = (w / 2, h / 2);
    let y_need = (h - 1) * y_stride + w;
    let uv_need = (ch - 1) * uv_stride + w;
    if y.len() < y_need || uv.len() < uv_need {
        return false;
    }
    out.data.reserve(w * h + 2 * cw * ch);
    for row in 0..h {
        out.data
            .extend_from_slice(&y[row * y_stride..row * y_stride + w]);
    }
    for row in 0..ch {
        let line = &uv[row * uv_stride..row * uv_stride + w];
        out.data.extend(line.iter().step_by(2));
    }
    for row in 0..ch {
        let line = &uv[row * uv_stride..row * uv_stride + w];
        out.data.extend(line.iter().skip(1).step_by(2));
    }
    out.w = w;
    out.h = h;
    true
}

/// Bilinear plane scaler with pixel-center mapping (identity when the
/// sizes match). `get(x, y)` reads one source sample; scaled rows are
/// appended to `dst`.
fn scale_plane<F: Fn(usize, usize) -> u8>(
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    get: F,
    dst: &mut Vec<u8>,
) {
    for oy in 0..dh {
        let sy = ((oy as f64 + 0.5) * sh as f64 / dh as f64 - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f64;
        for ox in 0..dw {
            let sx = ((ox as f64 + 0.5) * sw as f64 / dw as f64 - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f64;
            let top = f64::from(get(x0, y0)) * (1.0 - fx) + f64::from(get(x1, y0)) * fx;
            let bot = f64::from(get(x0, y1)) * (1.0 - fx) + f64::from(get(x1, y1)) * fx;
            let v = top * (1.0 - fy) + bot * fy;
            dst.push(v.clamp(0.0, 255.0).round() as u8);
        }
    }
}

/// Like [`nv12_to_i420`] but scaling to `out_w x out_h`: the software
/// encoder of a scaled-down layer is fed capture-sized NV12 frames and
/// converts+scales in one pass (Y and each chroma plane bilinearly).
/// Returns false (leaving `out` empty) for zero/odd dimensions in or out,
/// or planes too short for the given strides. Never panics.
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_i420_scaled(
    w: usize,
    h: usize,
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    out_w: usize,
    out_h: usize,
    out: &mut I420,
) -> bool {
    out.w = 0;
    out.h = 0;
    out.data.clear();
    if w == 0
        || h == 0
        || out_w == 0
        || out_h == 0
        || !w.is_multiple_of(2)
        || !h.is_multiple_of(2)
        || !out_w.is_multiple_of(2)
        || !out_h.is_multiple_of(2)
        || y_stride < w
        || uv_stride < w
    {
        return false;
    }
    let y_need = (h - 1) * y_stride + w;
    let uv_need = (h / 2 - 1) * uv_stride + w;
    if y.len() < y_need || uv.len() < uv_need {
        return false;
    }
    out.data
        .reserve(out_w * out_h + 2 * (out_w / 2) * (out_h / 2));
    scale_plane(
        w,
        h,
        out_w,
        out_h,
        |x, yy| y[yy * y_stride + x],
        &mut out.data,
    );
    for offset in [0usize, 1usize] {
        scale_plane(
            w / 2,
            h / 2,
            out_w / 2,
            out_h / 2,
            |x, yy| uv[yy * uv_stride + 2 * x + offset],
            &mut out.data,
        );
    }
    out.w = out_w;
    out.h = out_h;
    true
}

// ---------------------------------------------------------------------------------------------
// PTS -> capture time map
// ---------------------------------------------------------------------------------------------

/// FIFO of in-flight frames: GStreamer PTS (internal) -> our capture time + submit instant.
#[derive(Debug)]
pub struct PtsMap<T> {
    q: VecDeque<(u64, i64, T)>,
    cap: usize,
}

impl<T> PtsMap<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            q: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    pub fn push(&mut self, pts: u64, capture_time: i64, extra: T) {
        if self.q.len() >= self.cap {
            self.q.pop_front();
        }
        self.q.push_back((pts, capture_time, extra));
    }

    /// Matches an output access unit to its input. An exact PTS match also discards older
    /// entries (frames the encoder dropped); without a PTS (or no match) the oldest entry is used.
    pub fn take(&mut self, pts: Option<u64>) -> Option<(i64, T)> {
        if let Some(p) = pts
            && let Some(i) = self.q.iter().position(|e| e.0 == p)
        {
            self.q.drain(..i);
        }
        self.q.pop_front().map(|(_, t, x)| (t, x))
    }

    pub fn clear(&mut self) {
        self.q.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoder::level_4_2_fits;
    use proptest::prelude::*;

    const BOTH: Availability = Availability {
        vah264lpenc: true,
        vah264enc: true,
    };
    const ONLY_ENC: Availability = Availability {
        vah264lpenc: false,
        vah264enc: true,
    };
    const NONE: Availability = Availability {
        vah264lpenc: false,
        vah264enc: false,
    };

    #[test]
    fn backend_order() {
        assert_eq!(
            select_backend(Override::Auto, BOTH),
            Backend::VaApi {
                element: "vah264lpenc"
            }
        );
        assert_eq!(
            select_backend(Override::Auto, ONLY_ENC),
            Backend::VaApi {
                element: "vah264enc"
            }
        );
        assert_eq!(select_backend(Override::Auto, NONE), Backend::OpenH264);
        assert_eq!(select_backend(Override::Software, BOTH), Backend::OpenH264);
        assert_eq!(
            select_backend(Override::Vaapi, ONLY_ENC),
            Backend::VaApi {
                element: "vah264enc"
            }
        );
        assert_eq!(select_backend(Override::Vaapi, NONE), Backend::OpenH264);
        assert_eq!(
            backend_chain(Override::Auto, BOTH),
            vec![
                Backend::VaApi {
                    element: "vah264lpenc"
                },
                Backend::VaApi {
                    element: "vah264enc"
                },
                Backend::OpenH264
            ]
        );
        assert_eq!(backend_chain(Override::Vaapi, BOTH).len(), 2);
    }

    #[test]
    fn override_parsing() {
        assert_eq!(Override::parse(Some("Software")), Override::Software);
        assert_eq!(Override::parse(Some(" vaapi ")), Override::Vaapi);
        assert_eq!(Override::parse(Some("x")), Override::Auto);
        assert_eq!(Override::parse(None), Override::Auto);
    }

    #[test]
    fn backend_names() {
        assert_eq!(
            Backend::VaApi {
                element: "vah264enc"
            }
            .display_name(),
            "VA-API H.264 (vah264enc)"
        );
        assert_eq!(Backend::OpenH264.display_name(), "OpenH264 (software)");
    }

    #[test]
    fn gate_first_applies_then_coalesces() {
        let mut g = BitrateGate::new(2000);
        g.request(1_000_000);
        assert_eq!(g.poll(10, false), Some(1_000_000));
        g.request(2_000_000);
        g.request(3_000_000);
        assert_eq!(g.poll(500, false), None);
        assert_eq!(g.poll(1_999, false), None);
        assert_eq!(g.poll(2_010, false), Some(3_000_000));
        assert_eq!(g.poll(9_000, false), None);
    }

    #[test]
    fn gate_keyframe_pending_lets_change_through() {
        let mut g = BitrateGate::new(2000);
        g.request(1);
        assert_eq!(g.poll(0, false), Some(1));
        g.request(2);
        assert_eq!(g.poll(100, true), Some(2));
    }

    proptest! {
        #[test]
        fn gate_spacing_last_wins_never_lost(
            steps in proptest::collection::vec((0u64..1500, proptest::option::of(1u32..10_000_000)), 1..200)
        ) {
            let mut g = BitrateGate::new(BITRATE_GATE_MS);
            let mut now = 0u64;
            let mut applies: Vec<(u64, u32)> = Vec::new();
            let mut last_requested = None;
            for (dt, req) in steps {
                now += dt;
                if let Some(b) = req { g.request(b); last_requested = Some(b); }
                if let Some(b) = g.poll(now, false) { applies.push((now, b)); }
            }
            for w in applies.windows(2) {
                prop_assert!(w[1].0 - w[0].0 >= BITRATE_GATE_MS);
            }
            // Time advancing far enough releases whatever is still pending: the last request wins.
            now += BITRATE_GATE_MS;
            if let Some(b) = g.poll(now, false) { applies.push((now, b)); }
            prop_assert!(!g.has_pending());
            if let Some(l) = last_requested {
                prop_assert_eq!(applies.last().map(|a| a.1), Some(l));
            }
        }
    }

    #[test]
    fn launch_string_vah264enc() {
        let s = va_launch_string("vah264enc", 4000, 60, true, None);
        assert!(s.contains("vah264enc name=enc rate-control=cbr bitrate=4000 b-frames=0"));
        // VBV de 2 quadros em kbit fixo na inicialização: 4000*2/60 = 133.
        assert!(s.contains("cpb-size=133"), "{s}");
        assert!(s.contains("cabac=true aud=false key-int-max=1024"));
        assert!(
            s.contains("profile=high,level=(string)4.2,stream-format=byte-stream,alignment=au")
        );
        assert!(s.contains("is-live=true format=time block=false"));
        assert!(s.contains("appsink name=out sync=false max-buffers=4 drop=false"));
    }

    #[test]
    fn launch_string_real_1080p60_config_is_high_4_2_without_b_frames() {
        // Caminho real: EncoderConfig 1920x1080@60 a 9 Mbps (preset 1080p60)
        // -> kbps/fps para a launch string do VA.
        let s = va_launch_string("vah264enc", 9000, 60, level_4_2_fits(1920, 1080, 60), None);
        assert!(s.contains("bitrate=9000 b-frames=0 cpb-size=300"), "{s}");
        assert!(s.contains("profile=high,level=(string)4.2"), "{s}");
        assert!(s.contains("cabac=true"), "{s}");
        // Modo acima do nível 4.2 (1440p60) sai sem o nível explícito:
        // o driver escolhe o nível que a resolução/fps exigem.
        let big = va_launch_string("vah264enc", 10000, 60, level_4_2_fits(2560, 1440, 60), None);
        assert!(
            big.contains("profile=high,stream-format=byte-stream"),
            "{big}"
        );
        assert!(!big.contains("level="), "{big}");
    }

    #[test]
    fn va_vbv_buffer_is_two_frames_in_kbit() {
        // bitrate do elemento VA é em kbit/s; 2 quadros a 60 fps de 9 Mbps = 300 kbit.
        assert_eq!(va_vbv_buffer_kbit(9000, 60), 300);
        assert_eq!(va_vbv_buffer_kbit(2500, 30), 166);
        assert_eq!(va_vbv_buffer_kbit(9000, 0), 18_000);
    }

    #[test]
    fn effective_backend_follows_runtime_fallback() {
        let va = Backend::VaApi {
            element: "vah264enc",
        };
        assert_eq!(effective_backend(va, false), va);
        assert_eq!(effective_backend(va, true), Backend::OpenH264);
        assert_eq!(
            effective_backend(Backend::OpenH264, true),
            Backend::OpenH264
        );
        assert_eq!(
            effective_backend(va, true).display_name(),
            "OpenH264 (software)"
        );
    }

    #[test]
    fn launch_string_lp_has_no_bframes() {
        let s = va_launch_string("vah264lpenc", 1000, 60, true, None);
        assert!(!s.contains("b-frames"));
        assert!(
            !s.contains("cpb-size"),
            "lp não recebe cpb na launch string: {s}"
        );
        assert!(s.contains("vah264lpenc name=enc"));
        assert!(s.contains("profile=high,level=(string)4.2"));
        assert!(s.contains("cabac=true"));
    }

    #[test]
    fn nv12_known_values() {
        // 4x2 picture, y stride 6, uv stride 8 (padding 0xEE).
        let y = [1, 2, 3, 4, 0xEE, 0xEE, 5, 6, 7, 8, 0xEE, 0xEE];
        let uv = [10, 20, 11, 21, 0xEE, 0xEE, 0xEE, 0xEE];
        let mut out = I420::default();
        assert!(nv12_to_i420(4, 2, &y, 6, &uv, 8, &mut out));
        assert_eq!(out.y(), &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(out.u(), &[10, 11]);
        assert_eq!(out.v(), &[20, 21]);
        assert_eq!(out.strides(), (4, 2, 2));
    }

    #[test]
    fn nv12_rejects_bad_input() {
        let mut out = I420::default();
        assert!(!nv12_to_i420(3, 2, &[0; 64], 4, &[0; 64], 4, &mut out));
        assert!(!nv12_to_i420(4, 2, &[0; 3], 4, &[0; 64], 4, &mut out));
        assert!(!nv12_to_i420(4, 2, &[0; 64], 3, &[0; 64], 4, &mut out));
        assert!(!nv12_to_i420(0, 0, &[], 0, &[], 0, &mut out));
        assert_eq!(out.dims(), (0, 0));
    }

    proptest! {
        #[test]
        fn nv12_roundtrip_copies_exactly(
            cw in 1usize..16, ch in 1usize..16, ypad in 0usize..9, uvpad in 0usize..9, seed in any::<u8>()
        ) {
            let (w, h) = (cw * 2, ch * 2);
            let (ys, uvs) = (w + ypad, w + uvpad);
            let y: Vec<u8> = (0..h * ys).map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed)).collect();
            let uv: Vec<u8> = (0..ch * uvs).map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed)).collect();
            let mut out = I420::default();
            prop_assert!(nv12_to_i420(w, h, &y, ys, &uv, uvs, &mut out));
            prop_assert_eq!(out.y().len(), w * h);
            prop_assert_eq!(out.u().len(), cw * ch);
            prop_assert_eq!(out.v().len(), cw * ch);
            prop_assert_eq!(out.strides(), (w, cw, cw));
            for r in 0..h { prop_assert_eq!(&out.y()[r * w..(r + 1) * w], &y[r * ys..r * ys + w]); }
            for r in 0..ch {
                for c in 0..cw {
                    prop_assert_eq!(out.u()[r * cw + c], uv[r * uvs + 2 * c]);
                    prop_assert_eq!(out.v()[r * cw + c], uv[r * uvs + 2 * c + 1]);
                }
            }
        }

        #[test]
        fn nv12_never_panics(w in 0usize..40, h in 0usize..40, ys in 0usize..60, uvs in 0usize..60, yl in 0usize..2000, ul in 0usize..2000) {
            let mut out = I420::default();
            let _ = nv12_to_i420(w, h, &vec![0; yl], ys, &vec![0; ul], uvs, &mut out);
        }
    }

    #[test]
    fn nv12_scaled_identity_matches_unscaled() {
        // 4x2 picture, strides with padding (same fixture as nv12_known_values).
        let y = [1, 2, 3, 4, 0xEE, 0xEE, 5, 6, 7, 8, 0xEE, 0xEE];
        let uv = [10, 20, 11, 21, 0xEE, 0xEE, 0xEE, 0xEE];
        let mut plain = I420::default();
        assert!(nv12_to_i420(4, 2, &y, 6, &uv, 8, &mut plain));
        let mut scaled = I420::default();
        assert!(nv12_to_i420_scaled(4, 2, &y, 6, &uv, 8, 4, 2, &mut scaled));
        assert_eq!(scaled.dims(), (4, 2));
        assert_eq!(scaled.data, plain.data);
    }

    #[test]
    fn nv12_scaled_4x4_to_2x2_averages_blocks() {
        // Pixel-center bilinear at exactly 2x downscale averages each 2x2 block.
        let y: Vec<u8> = (0..16u8).map(|i| i * 10).collect();
        // rows: [0,10,20,30] [40,50,60,70] [80,90,100,110] [120,130,140,150]
        let uv = [10u8, 100, 20, 110, 30, 120, 40, 130]; // (u,v) x4 chroma px
        let mut out = I420::default();
        assert!(nv12_to_i420_scaled(4, 4, &y, 4, &uv, 4, 2, 2, &mut out));
        assert_eq!(out.dims(), (2, 2));
        assert_eq!(out.y(), &[25, 45, 105, 125]);
        assert_eq!(out.u(), &[25]); // (10+20+30+40)/4
        assert_eq!(out.v(), &[115]); // (100+110+120+130)/4
        assert_eq!(out.strides(), (2, 1, 1));
    }

    #[test]
    fn nv12_scaled_rejects_bad_geometry() {
        let mut out = I420::default();
        // Saída ímpar, entrada ímpar, zero e planos curtos: false sem pânico.
        assert!(!nv12_to_i420_scaled(
            4, 4, &[0; 64], 4, &[0; 64], 4, 3, 2, &mut out
        ));
        assert!(!nv12_to_i420_scaled(
            3, 4, &[0; 64], 4, &[0; 64], 4, 2, 2, &mut out
        ));
        assert!(!nv12_to_i420_scaled(
            4, 4, &[0; 64], 4, &[0; 64], 4, 0, 2, &mut out
        ));
        assert!(!nv12_to_i420_scaled(
            4, 4, &[0; 4], 4, &[0; 64], 4, 2, 2, &mut out
        ));
        assert_eq!(out.dims(), (0, 0));
    }

    proptest! {
        #[test]
        fn nv12_scaled_never_panics(
            w in 0usize..40, h in 0usize..40, ow in 0usize..40, oh in 0usize..40,
            ys in 0usize..60, uvs in 0usize..60, yl in 0usize..2000, ul in 0usize..2000
        ) {
            let mut out = I420::default();
            let _ = nv12_to_i420_scaled(w, h, &vec![0; yl], ys, &vec![0; ul], uvs, ow, oh, &mut out);
            if out.dims() != (0, 0) {
                prop_assert_eq!(out.dims(), (ow, oh));
                prop_assert_eq!(out.strides(), (ow, ow/2, ow/2));
            }
        }
    }

    #[test]
    fn launch_string_with_input_scale_down() {
        // Baixa (cfg 1280x720@30) alimentada com quadros da captura 1920x1080:
        // caps de saída 1280x720 entre o escalador e o encoder VA — nunca o
        // tamanho da captura codificado como se fosse a camada. Na via
        // videoscale os caps de entrada fixam 1920x1080 em memória de
        // sistema; na via vapostproc não há capsfilter de entrada (abaixo).
        let sys = va_launch_string(
            "vah264enc",
            2500,
            30,
            true,
            Some((1920, 1080, 1280, 720, false)),
        );
        assert!(
            sys.contains("video/x-raw,format=NV12,width=1920,height=1080,framerate=30/1 ! videoscale add-borders=true ! video/x-raw,format=NV12,width=1280,height=720,framerate=30/1 ! vah264enc"),
            "{sys}"
        );
        let va = va_launch_string(
            "vah264enc",
            2500,
            30,
            true,
            Some((1920, 1080, 1280, 720, true)),
        );
        // Via VA: nenhum capsfilter de entrada — os caps dinâmicos do
        // appsrc (memória do Frame real, VA ou sistema degradado) chegam
        // ao vapostproc sem veto; o único VAMemory é o caps de saída
        // 1280x720@30 da camada baixa.
        assert!(
            va.contains("appsrc name=src is-live=true format=time block=false ! vapostproc add-borders=true ! video/x-raw(memory:VAMemory),format=NV12,width=1280,height=720,framerate=30/1 ! vah264enc"),
            "{va}"
        );
        assert_eq!(va.matches("memory:VAMemory").count(), 1, "{va}");
        assert!(
            !va.contains("memory:VAMemory),format=NV12,width=1920,height=1080"),
            "filtro rígido de entrada vetaria memória de sistema: {va}"
        );
        let none = va_launch_string("vah264enc", 2500, 30, true, None);
        assert!(
            !none.contains("videoscale") && !none.contains("vapostproc"),
            "{none}"
        );
    }

    #[test]
    fn pts_map_matches_and_skips_dropped() {
        let mut m = PtsMap::new(8);
        m.push(0, 100, ());
        m.push(10, 200, ());
        m.push(20, 300, ());
        assert_eq!(m.take(Some(10)).map(|x| x.0), Some(200));
        assert_eq!(m.take(Some(20)).map(|x| x.0), Some(300));
        assert!(m.take(Some(30)).is_none());
        m.push(1, 5, ());
        assert_eq!(m.take(None).map(|x| x.0), Some(5));
    }

    #[test]
    fn pts_map_is_bounded() {
        let mut m = PtsMap::new(2);
        for i in 0..5u64 {
            m.push(i, i as i64, ());
        }
        assert_eq!(m.take(None).map(|x| x.0), Some(3));
    }
}
