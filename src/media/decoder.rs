//! Portable decoded-picture types and backend reporting shared by every decoder backend.
//!
//! The per-OS twins (`src/decoder.rs`, `src/platform/linux/decoder.rs`) both re-export this
//! module, so `crate::decoder::DecBackend` etc. resolve identically on Windows and Linux.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Recycled NV12 byte buffers (avoids ~185 MB/s heap churn at 1080p60).
pub type Nv12Pool = Arc<Mutex<Vec<Vec<u8>>>>;

/// One decoded picture. Y plane = `stride * rows` bytes, then the interleaved UV plane.
/// Dropping returns its backing buffer to `pool` for reuse.
pub struct Nv12 {
    /// Visible size.
    pub w: u32,
    pub h: u32,
    pub stride: u32,
    /// Coded rows of the Y plane (≥ h; 1080p decodes as 1088).
    pub rows: u32,
    pub data: Vec<u8>,
    pub(crate) pool: Option<Nv12Pool>,
}

impl Drop for Nv12 {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let buf = std::mem::take(&mut self.data);
            if buf.capacity() > 0
                && let Ok(mut p) = pool.lock()
                && p.len() < 4
            {
                p.push(buf);
            }
        }
    }
}

/// Which engine turns H.264 access units into pictures. Every variant exists on both
/// platforms (the type is shared); each twin only ever *uses* its own pair — VA-API +
/// OpenH264 on Linux, DXVA + Media Foundation software on Windows. Reporting a software
/// output with an accelerated variant would be a lie, so the software variants are spelled
/// out per platform instead of one generic "software" label.
// Each twin only ever uses its own pair of variants, so the other platform's variants are
// legitimately dead in any given production build (tests exercise the full repertoire).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecBackend {
    /// GStreamer `vah264dec` (VA-API hardware decode, output downloaded to system memory).
    Vaapi,
    /// Media Foundation H.264 decoder driven through a D3D11 device manager (DXVA),
    /// output surfaces copied to system memory through a staging texture.
    Dxva,
    /// The bundled Cisco OpenH264 (software, Linux fallback; the default off Windows).
    #[cfg_attr(not(windows), default)]
    OpenH264,
    /// The Microsoft H.264 decoder MFT without a D3D11 manager (software, Windows fallback;
    /// the default on Windows).
    #[cfg_attr(windows, default)]
    MfSoftware,
}

impl DecBackend {
    pub fn display_name(&self) -> &'static str {
        match self {
            DecBackend::Vaapi => "VA-API H.264 (vah264dec)",
            DecBackend::Dxva => "DXVA/D3D11 H.264 (Media Foundation)",
            DecBackend::OpenH264 => "OpenH264 (software)",
            DecBackend::MfSoftware => "Media Foundation (software)",
        }
    }

    /// True only for hardware engines. A software output is never accelerated, whatever
    /// engine object produced it.
    pub fn is_accelerated(&self) -> bool {
        matches!(self, DecBackend::Vaapi | DecBackend::Dxva)
    }

    /// Test-only classification helper (production reporting goes through `is_accelerated`
    /// plus the snapshot counters).
    #[cfg(test)]
    pub fn is_software(&self) -> bool {
        matches!(self, DecBackend::OpenH264 | DecBackend::MfSoftware)
    }
}

/// `INSTSCREEN_DECODER` override. `Software` is the platform-neutral spelling; the named
/// software variants select the platform's own software engine (see [`select_backend`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecOverride {
    Auto,
    Vaapi,
    Dxva,
    OpenH264,
    MfSoftware,
    Software,
}

impl DecOverride {
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("openh264") => DecOverride::OpenH264,
            Some("mfsoftware" | "mf") => DecOverride::MfSoftware,
            Some("software" | "sw") => DecOverride::Software,
            Some("vaapi" | "va") => DecOverride::Vaapi,
            Some("dxva") => DecOverride::Dxva,
            _ => DecOverride::Auto,
        }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("INSTSCREEN_DECODER").ok().as_deref())
    }
}

/// Picks the backend for one platform: `accel` is the accelerated engine the platform can
/// offer (`Vaapi` on Linux, `Dxva` on Windows) when its probe succeeded, `software` is the
/// platform's software engine (which is also what any forced accelerated engine that does
/// not belong to this platform — or whose probe failed — resolves to).
pub fn select_backend(
    ov: DecOverride,
    accel: Option<DecBackend>,
    software: DecBackend,
) -> DecBackend {
    match ov {
        DecOverride::Auto => accel.unwrap_or(software),
        DecOverride::Software | DecOverride::OpenH264 | DecOverride::MfSoftware => software,
        DecOverride::Vaapi => {
            if accel == Some(DecBackend::Vaapi) {
                DecBackend::Vaapi
            } else {
                software
            }
        }
        DecOverride::Dxva => {
            if accel == Some(DecBackend::Dxva) {
                DecBackend::Dxva
            } else {
                software
            }
        }
    }
}

/// What the `download` component of a transfer sample actually timed. The three
/// production paths measure three different things under the same field name, and
/// the snapshot labels which one the retained window holds (see
/// [`DecMetricsSnapshot::download_origin`]):
///
/// - [`DownloadOrigin::GpuToRam`]: DXVA only. The `CopySubresourceRegion` from the
///   GPU surface into a staging texture plus the synchronizing `Map` — the real
///   GPU->RAM download cost.
/// - [`DownloadOrigin::RamMapAfterInternalDownload`]: VA-API only. The appsink-side
///   map (`VideoFrameRef::from_buffer_ref_readable`) of a sample the GStreamer
///   pipeline already downloaded into system RAM. This does **not** measure the
///   GPU->RAM download, which happened unmeasured inside the pipeline.
/// - [`DownloadOrigin::Unavailable`]: software engines decode straight into system
///   memory, so no separate download exists to time; the same label marks an
///   empty retained window (no samples yet, or right after a fallback cleared
///   them). A zero download p95 under this origin means "nothing timed", never
///   "download proven free".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DownloadOrigin {
    /// GPU surface copied to a staging texture and mapped (DXVA).
    GpuToRam,
    /// Appsink map of a frame already in RAM after the pipeline's internal
    /// download (VA-API); the GPU->RAM leg is not isolated by this timing.
    RamMapAfterInternalDownload,
    /// No separate download timed (software paths, or no retained samples).
    #[default]
    Unavailable,
}

/// What a retained decode-cost sample actually timed. The three engine
/// families cannot isolate the same segment, so the snapshot labels
/// which boundary the retained decode window measured (see
/// [`DecMetricsSnapshot::decode_origin`]):
///
/// - [`DecodeCostOrigin::MftProcessOutput`]: Windows MFT engines. The
///   elapsed time of the synchronous `ProcessOutput` call that produced
///   the picture. It excludes filling the input sample and `ProcessInput`
///   queueing, the staging download and plane copy (transfer, timed
///   apart), and delivery/render. It is the MFT call segment, not a pure
///   hardware decode time: for DXVA any GPU completion that only surfaces
///   at the staging `Map` is counted in the download leg, not here.
/// - [`DecodeCostOrigin::VaPushToOutput`]: VA-API (`vah264dec`). From
///   `push_buffer` of the access unit that released a picture until the
///   appsink pulled that picture. It includes the in-pipeline hardware
///   decode, the pipeline's internal download to system RAM, and waiting
///   for output; it excludes the appsink map and plane copy (transfer)
///   and delivery/render. A push that releases no picture creates no
///   sample, and only the first picture released per push gets one (the
///   rest were already buffered in the pipeline: timing their immediate
///   pull would fabricate near-zero samples). Not pure hardware time.
/// - [`DecodeCostOrigin::SyncDecodeCall`]: OpenH264. The elapsed time of
///   the synchronous `decode` call (plus its `flush_remaining` drain when
///   the call itself returns no picture) that released the picture,
///   charged to the first picture that call released; further pictures
///   drained by the same call get no sample. It excludes the I420->NV12
///   conversion (plane copy) and delivery/render. A delayed picture is
///   charged to the call that released it, not to its originating access
///   unit, so read it as releasing-call cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecodeCostOrigin {
    /// No valid decode sample retained (no picture yet, only pictures
    /// without a valid decode segment, or right after a fallback).
    #[default]
    Unavailable,
    /// Windows MFT `ProcessOutput` segment (DXVA and MF software).
    MftProcessOutput,
    /// VA-API push-to-first-output path (see the type docs).
    VaPushToOutput,
    /// OpenH264 synchronous decode (+flush) releasing call.
    SyncDecodeCall,
}

/// How one delivered picture got into system memory, split so the costs stay separable
/// (2.3 measures them apart; nothing here pre-aggregates them away):
///
/// - `download`: making the decoded surface readable by the CPU — on DXVA the
///   staging `CopySubresourceRegion` plus `Map` (a real GPU->RAM transfer), on
///   VA-API the appsink RAM map of a sample the pipeline already downloaded
///   (not the GPU->RAM leg). [`DecMetricsSnapshot`] labels which of the two the
///   retained window measured via [`DownloadOrigin`]; software feeds a
///   placeholder zero here, which the snapshot labels `Unavailable`.
/// - `plane_copy`: the CPU-side copy/interleave of the visible planes into the pooled
///   NV12 buffer (respecting stride and crop).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferTimings {
    pub download: Duration,
    pub plane_copy: Duration,
}

/// Bound on retained transfer samples: at 60 fps this is a few seconds of history, and the
/// memory cost is fixed regardless of run length or viewer count.
pub const MAX_TRANSFER_SAMPLES: usize = 256;

#[derive(Clone, Copy, Debug)]
struct TransferSample {
    download: Duration,
    plane_copy: Duration,
}

/// Effective-backend and transfer accounting for one `Decoder`. Pure bookkeeping (no I/O):
/// the twins feed it from their production sites, where the download/copy split is known,
/// and the viewer polls [`DecMetricsTracker::snapshot`] to observe the result.
///
/// `backend` is the engine currently in effect; `accelerated_proven` only turns true once
/// that engine has actually delivered an accelerated picture (a DXVA output verified as a
/// D3D11 texture, a VA picture out of `vah264dec`) — initializing an accelerated engine is
/// not proof, and a random-access-unit count never proves anything either.
#[derive(Debug)]
pub struct DecMetricsTracker {
    backend: DecBackend,
    attempted: Option<DecBackend>,
    accelerated_proven: bool,
    frames: u64,
    accelerated_frames: u64,
    software_frames: u64,
    fallbacks: u32,
    samples: VecDeque<TransferSample>,
    /// Valid decode-cost samples (one per picture whose engine produced
    /// an isolatable segment, see [`DecodeCostOrigin`]), kept apart from
    /// the transfer samples above so neither pollutes the other.
    decode_samples: VecDeque<Duration>,
    /// Lifetime count of valid decode samples noted (monotonic across
    /// ring eviction and engine fallback, so a poller can tell a fresh
    /// sample from the previous one).
    decode_seq: u64,
}

impl DecMetricsTracker {
    pub fn new(backend: DecBackend, attempted: Option<DecBackend>) -> Self {
        Self {
            backend,
            attempted,
            accelerated_proven: false,
            frames: 0,
            accelerated_frames: 0,
            software_frames: 0,
            fallbacks: 0,
            samples: VecDeque::with_capacity(MAX_TRANSFER_SAMPLES),
            decode_samples: VecDeque::with_capacity(MAX_TRANSFER_SAMPLES),
            decode_seq: 0,
        }
    }

    /// Records one delivered picture. `accelerated_output` must be true only when the
    /// picture demonstrably came out of the accelerated engine, never because the engine
    /// was initialized or selected.
    pub fn note_frame(&mut self, accelerated_output: bool, timings: TransferTimings) {
        self.frames = self.frames.saturating_add(1);
        if accelerated_output {
            self.accelerated_frames = self.accelerated_frames.saturating_add(1);
            self.accelerated_proven = true;
        } else {
            self.software_frames = self.software_frames.saturating_add(1);
        }
        if self.samples.len() >= MAX_TRANSFER_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(TransferSample {
            download: timings.download,
            plane_copy: timings.plane_copy,
        });
    }

    /// Records one valid decode-cost sample for a delivered picture: the
    /// engine-family segment named by [`DecodeCostOrigin`], measured
    /// before the picture is handed to the caller (so no slot, repaint or
    /// presentation time is inside it). Pictures without an isolatable
    /// segment simply never call this — no sample is fabricated for them
    /// (a push/drain that produced no output, or an already-buffered
    /// extra picture). Bounded exactly like the transfer window.
    pub fn note_decode_sample(&mut self, cost: Duration) {
        self.decode_seq = self.decode_seq.saturating_add(1);
        if self.decode_samples.len() >= MAX_TRANSFER_SAMPLES {
            self.decode_samples.pop_front();
        }
        self.decode_samples.push_back(cost);
    }

    /// The most recent valid decode sample as `(seq, cost)`, where `seq`
    /// is the lifetime count from [`DecMetricsSnapshot::decode_seq`]: a
    /// poller that already fed `seq` knows the retained latest is the one
    /// it saw (or that the window was cleared by a fallback), and only a
    /// changed `seq` is a new sample to feed onward.
    pub(crate) fn latest_decode_sample(&self) -> Option<(u64, Duration)> {
        self.decode_samples.back().map(|c| (self.decode_seq, *c))
    }

    /// The accelerated engine was refused (at init or mid-stream) and the software engine
    /// is in effect from now on. The caller returns an error for the current access unit
    /// so the viewer asks for a fresh IDR on the software path. Retained transfer
    /// samples are cleared: they were measured on the previous engine (e.g. a VA-API
    /// download) and must not leak into the software backend's percentiles. Lifetime
    /// counters (frames per class, fallbacks, attempted) are kept.
    pub fn note_fallback(&mut self, software: DecBackend) {
        self.backend = software;
        self.accelerated_proven = false;
        self.fallbacks = self.fallbacks.saturating_add(1);
        self.samples.clear();
        // Decode segments were measured on the previous engine too: they
        // clear with the transfer window (the lifetime `decode_seq` keeps
        // counting, so pollers never re-feed a pre-fallback sample).
        self.decode_samples.clear();
    }

    pub fn snapshot(&self) -> DecMetricsSnapshot {
        let downloads: Vec<Duration> = self.samples.iter().map(|s| s.download).collect();
        let copies: Vec<Duration> = self.samples.iter().map(|s| s.plane_copy).collect();
        let totals: Vec<Duration> = self
            .samples
            .iter()
            .map(|s| s.download + s.plane_copy)
            .collect();
        let decode: Vec<Duration> = self.decode_samples.iter().copied().collect();
        DecMetricsSnapshot {
            backend: self.backend,
            attempted: self.attempted,
            accelerated_proven: self.accelerated_proven,
            frames: self.frames,
            accelerated_frames: self.accelerated_frames,
            software_frames: self.software_frames,
            fallbacks: self.fallbacks,
            samples: self.samples.len(),
            download_origin: retained_download_origin(self.backend, &self.samples),
            download_p95: crate::stats::percentile_duration(&downloads, 0.95),
            copy_p95: crate::stats::percentile_duration(&copies, 0.95),
            transfer_p95: crate::stats::percentile_duration(&totals, 0.95),
            decode_origin: retained_decode_origin(self.backend, &self.decode_samples),
            decode_p95: crate::stats::percentile_duration(&decode, 0.95),
            decode_samples: self.decode_samples.len(),
            decode_latest: self.decode_samples.back().copied(),
            decode_seq: self.decode_seq,
        }
    }
}

/// Point-in-time view of a [`DecMetricsTracker`]. Durations keep full resolution —
/// a 250 µs copy reports as 250 µs, never rounded down to "0 ms".
#[derive(Clone, Copy, Debug)]
pub struct DecMetricsSnapshot {
    /// Backend in effect (engine label).
    pub backend: DecBackend,
    /// Accelerated backend that was attempted, if any (may differ after a fallback).
    pub attempted: Option<DecBackend>,
    /// The accelerated backend has demonstrably delivered a picture.
    pub accelerated_proven: bool,
    pub frames: u64,
    pub accelerated_frames: u64,
    pub software_frames: u64,
    pub fallbacks: u32,
    /// Transfer samples currently retained (≤ [`MAX_TRANSFER_SAMPLES`]).
    pub samples: usize,
    /// What `download_p95` (and the download leg of `transfer_p95`) actually
    /// timed in the retained window. [`DownloadOrigin::Unavailable`] with a zero
    /// `download_p95` means no download was timed (software path or empty
    /// window) — never a proven-free GPU->RAM transfer.
    pub download_origin: DownloadOrigin,
    pub download_p95: Duration,
    pub copy_p95: Duration,
    pub transfer_p95: Duration,
    /// What the retained decode samples actually timed
    /// ([`DecodeCostOrigin`]); [`DecodeCostOrigin::Unavailable`] means no
    /// valid decode segment was retained, so `decode_p95 == ZERO` there
    /// is absence of measurement, never a proven-free decode.
    pub decode_origin: DecodeCostOrigin,
    /// p95 of the retained valid decode samples at full `Duration`
    /// resolution, separate from the transfer percentiles above.
    pub decode_p95: Duration,
    /// Valid decode samples currently retained (≤ [`MAX_TRANSFER_SAMPLES`]);
    /// may lag `samples` (transfer) when some pictures had no isolatable
    /// decode segment.
    pub decode_samples: usize,
    /// Most recent valid decode sample in the retained window.
    pub decode_latest: Option<Duration>,
    /// Lifetime valid decode samples noted (see
    /// [`DecMetricsTracker::latest_decode_sample`]).
    #[cfg_attr(not(test), allow(dead_code))]
    pub decode_seq: u64,
}

/// Origin of the retained window, derived from the backend in effect: a tracker
/// belongs to one decoder, every `note_frame` site is fed by that decoder's
/// current engine, and `note_fallback` clears the window when the engine
/// changes — so retained samples always describe the current backend. An empty
/// window (no picture yet, or just after a fallback) reports `Unavailable`:
/// nothing was timed, whatever the backend will eventually measure.
fn retained_download_origin(
    backend: DecBackend,
    samples: &VecDeque<TransferSample>,
) -> DownloadOrigin {
    if samples.is_empty() {
        return DownloadOrigin::Unavailable;
    }
    match backend {
        DecBackend::Dxva => DownloadOrigin::GpuToRam,
        DecBackend::Vaapi => DownloadOrigin::RamMapAfterInternalDownload,
        DecBackend::OpenH264 | DecBackend::MfSoftware => DownloadOrigin::Unavailable,
    }
}

/// Origin of the retained decode window, derived from the backend in
/// effect like [`retained_download_origin`]: every `note_decode_sample`
/// site is fed by that decoder's current engine and `note_fallback`
/// clears the window on an engine change, so retained samples always
/// describe the current backend. An empty window reports `Unavailable`.
fn retained_decode_origin(backend: DecBackend, samples: &VecDeque<Duration>) -> DecodeCostOrigin {
    if samples.is_empty() {
        return DecodeCostOrigin::Unavailable;
    }
    match backend {
        DecBackend::Dxva | DecBackend::MfSoftware => DecodeCostOrigin::MftProcessOutput,
        DecBackend::Vaapi => DecodeCostOrigin::VaPushToOutput,
        DecBackend::OpenH264 => DecodeCostOrigin::SyncDecodeCall,
    }
}

impl DecMetricsSnapshot {
    /// True only when an accelerated backend is in effect *and* has proven output.
    pub fn is_accelerated(&self) -> bool {
        self.backend.is_accelerated() && self.accelerated_proven
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }

    #[test]
    fn override_parsing() {
        use DecOverride as O;
        assert_eq!(O::parse(None), O::Auto);
        assert_eq!(O::parse(Some(" OpenH264 ")), O::OpenH264);
        assert_eq!(O::parse(Some("vaapi")), O::Vaapi);
        assert_eq!(O::parse(Some("dxva")), O::Dxva);
        assert_eq!(O::parse(Some("mfsoftware")), O::MfSoftware);
        assert_eq!(O::parse(Some("software")), O::Software);
        assert_eq!(O::parse(Some("sw")), O::Software);
        assert_eq!(O::parse(Some("nonsense")), O::Auto);
    }

    #[test]
    fn backend_selection_per_platform() {
        use DecBackend as B;
        use DecOverride as O;
        // Linux shape: accel = VA-API, software = OpenH264.
        assert_eq!(
            select_backend(O::Auto, Some(B::Vaapi), B::OpenH264),
            B::Vaapi
        );
        assert_eq!(select_backend(O::Auto, None, B::OpenH264), B::OpenH264);
        assert_eq!(
            select_backend(O::Vaapi, Some(B::Vaapi), B::OpenH264),
            B::Vaapi
        );
        assert_eq!(select_backend(O::Vaapi, None, B::OpenH264), B::OpenH264);
        // Windows shape: accel = DXVA, software = MF.
        assert_eq!(
            select_backend(O::Auto, Some(B::Dxva), B::MfSoftware),
            B::Dxva
        );
        assert_eq!(
            select_backend(O::Dxva, Some(B::Dxva), B::MfSoftware),
            B::Dxva
        );
        assert_eq!(select_backend(O::Dxva, None, B::MfSoftware), B::MfSoftware);
        // The other platform's accelerated name never selects this platform's engine.
        assert_eq!(
            select_backend(O::Dxva, Some(B::Vaapi), B::OpenH264),
            B::OpenH264
        );
        assert_eq!(
            select_backend(O::Vaapi, Some(B::Dxva), B::MfSoftware),
            B::MfSoftware
        );
        // Every software spelling resolves to the platform's own software backend.
        for ov in [O::Software, O::OpenH264, O::MfSoftware] {
            assert_eq!(select_backend(ov, Some(B::Vaapi), B::OpenH264), B::OpenH264);
            assert_eq!(
                select_backend(ov, Some(B::Dxva), B::MfSoftware),
                B::MfSoftware
            );
        }
    }

    #[test]
    fn accelerated_proof_requires_an_accelerated_picture() {
        let mut t = DecMetricsTracker::new(DecBackend::Dxva, Some(DecBackend::Dxva));
        let zero = TransferTimings::default();
        // Initializing/selecting DXVA alone proves nothing.
        let s = t.snapshot();
        assert_eq!(s.backend, DecBackend::Dxva);
        assert!(!s.accelerated_proven);
        assert!(!s.is_accelerated());
        // A software-classified picture must not prove acceleration either.
        t.note_frame(false, zero);
        let s = t.snapshot();
        assert_eq!(
            (s.frames, s.software_frames, s.accelerated_frames),
            (1, 1, 0)
        );
        assert!(!s.is_accelerated());
        // A verified accelerated picture proves it.
        t.note_frame(true, zero);
        let s = t.snapshot();
        assert!(s.accelerated_proven && s.is_accelerated());
        assert_eq!(
            (s.frames, s.software_frames, s.accelerated_frames),
            (2, 1, 1)
        );
        // Falling back to software revokes the accelerated claim for the current backend.
        t.note_fallback(DecBackend::MfSoftware);
        let s = t.snapshot();
        assert_eq!(s.backend, DecBackend::MfSoftware);
        assert_eq!(s.attempted, Some(DecBackend::Dxva));
        assert!(!s.is_accelerated());
        assert_eq!(s.fallbacks, 1);
        // Historical accelerated frames stays counted; software keeps counting as software.
        t.note_frame(false, zero);
        let s = t.snapshot();
        assert_eq!((s.accelerated_frames, s.software_frames), (1, 2));
        assert!(!s.is_accelerated());
    }

    #[test]
    fn sub_millisecond_timings_are_not_rounded_to_zero() {
        let mut t = DecMetricsTracker::new(DecBackend::Vaapi, Some(DecBackend::Vaapi));
        for _ in 0..20 {
            t.note_frame(
                true,
                TransferTimings {
                    download: us(250),
                    plane_copy: us(125),
                },
            );
        }
        let s = t.snapshot();
        assert_eq!(s.download_p95, us(250));
        assert_eq!(s.copy_p95, us(125));
        assert_eq!(s.transfer_p95, us(375));
        assert!(s.download_p95 > Duration::ZERO);
        assert_eq!(
            s.download_origin,
            DownloadOrigin::RamMapAfterInternalDownload
        );
    }

    #[test]
    fn transfer_samples_are_bounded_and_percentiles_see_the_tail() {
        let mut t = DecMetricsTracker::new(DecBackend::OpenH264, None);
        // 1000 frames of 100 µs, then one 10 ms copy: the ring keeps only the last
        // MAX_TRANSFER_SAMPLES samples, so the retained window stays bounded no matter
        // how long the decoder runs.
        for _ in 0..1000 {
            t.note_frame(
                false,
                TransferTimings {
                    download: Duration::ZERO,
                    plane_copy: us(100),
                },
            );
        }
        assert_eq!(t.snapshot().samples, MAX_TRANSFER_SAMPLES);
        assert_eq!(t.snapshot().frames, 1000);
        t.note_frame(
            false,
            TransferTimings {
                download: Duration::ZERO,
                plane_copy: Duration::from_millis(10),
            },
        );
        let s = t.snapshot();
        assert_eq!(s.samples, MAX_TRANSFER_SAMPLES);
        assert_eq!(s.copy_p95, us(100));
        assert_eq!(s.download_p95, Duration::ZERO);
    }

    #[test]
    fn fallback_clears_transfer_samples_but_keeps_counters() {
        // Janela de transferencia do backend anterior nao pode vazar para o
        // snapshot do software: amostras limpam, contadores ficam.
        let mut t = DecMetricsTracker::new(DecBackend::Vaapi, Some(DecBackend::Vaapi));
        for _ in 0..20 {
            t.note_frame(
                true,
                TransferTimings {
                    download: us(3500),
                    plane_copy: us(100),
                },
            );
        }
        assert_eq!(t.snapshot().download_p95, us(3500));
        assert_eq!(
            t.snapshot().download_origin,
            DownloadOrigin::RamMapAfterInternalDownload
        );
        t.note_fallback(DecBackend::OpenH264);
        let s = t.snapshot();
        assert_eq!(s.backend, DecBackend::OpenH264);
        assert_eq!(s.samples, 0);
        // Zero com a janela limpa e "nada medido" (origem indisponivel), nao
        // download gratuito herdado do caminho VA-API.
        assert_eq!(s.download_origin, DownloadOrigin::Unavailable);
        assert_eq!(s.download_p95, Duration::ZERO);
        assert_eq!(s.copy_p95, Duration::ZERO);
        assert_eq!(s.transfer_p95, Duration::ZERO);
        assert_eq!(
            (s.frames, s.accelerated_frames, s.software_frames),
            (20, 20, 0)
        );
        assert_eq!(s.fallbacks, 1);
        assert_eq!(s.attempted, Some(DecBackend::Vaapi));
        t.note_frame(false, TransferTimings::default());
        let s = t.snapshot();
        assert_eq!((s.frames, s.software_frames), (21, 1));
        assert_eq!(s.download_p95, Duration::ZERO);
        // A amostra de software nao herda a origem RAM-map do backend anterior.
        assert_eq!(s.download_origin, DownloadOrigin::Unavailable);
        assert_eq!(s.samples, 1);
    }

    #[test]
    fn download_origin_follows_the_effective_backend() {
        // A origem deriva do backend efetivo com amostras retidas: cada
        // note_frame de producao e alimentado pelo motor que o backend nomeia
        // e o fallback limpa a janela, entao o rotulo segue o caminho medido.
        // DXVA: download e a copia staging GPU->RAM + Map.
        let mut dxva = DecMetricsTracker::new(DecBackend::Dxva, Some(DecBackend::Dxva));
        // Sem quadros nao ha medicao retida: zero nao prova download gratuito.
        let s = dxva.snapshot();
        assert_eq!(s.samples, 0);
        assert_eq!(s.download_origin, DownloadOrigin::Unavailable);
        for _ in 0..20 {
            dxva.note_frame(
                true,
                TransferTimings {
                    download: us(900),
                    plane_copy: us(100),
                },
            );
        }
        let s = dxva.snapshot();
        assert_eq!(s.download_origin, DownloadOrigin::GpuToRam);
        assert_eq!(s.download_p95, us(900));
        assert_eq!(s.copy_p95, us(100));
        assert_eq!(s.transfer_p95, us(1000));
        // VA-API: o tempo e o map de RAM do appsink; a perna GPU->RAM nao e
        // isolada, e a origem diz isso em vez de deixar o tempo livre.
        let mut va = DecMetricsTracker::new(DecBackend::Vaapi, Some(DecBackend::Vaapi));
        assert_eq!(va.snapshot().download_origin, DownloadOrigin::Unavailable);
        for _ in 0..20 {
            va.note_frame(
                true,
                TransferTimings {
                    download: us(40),
                    plane_copy: us(200),
                },
            );
        }
        let s = va.snapshot();
        assert_eq!(
            s.download_origin,
            DownloadOrigin::RamMapAfterInternalDownload
        );
        assert_eq!(s.download_p95, us(40));
        assert_eq!(s.transfer_p95, us(240));
        // Software (os dois motores): sem download separado; o zero e
        // placeholder rotulado como indisponivel, e copy/transfer seguem
        // medidos a parte.
        for backend in [DecBackend::OpenH264, DecBackend::MfSoftware] {
            let mut sw = DecMetricsTracker::new(backend, None);
            for _ in 0..20 {
                sw.note_frame(
                    false,
                    TransferTimings {
                        download: Duration::ZERO,
                        plane_copy: us(300),
                    },
                );
            }
            let s = sw.snapshot();
            assert_eq!(s.backend, backend);
            assert_eq!(s.download_origin, DownloadOrigin::Unavailable);
            assert_eq!(s.download_p95, Duration::ZERO);
            assert_eq!(s.copy_p95, us(300));
            assert_eq!(s.transfer_p95, us(300));
        }
    }

    #[test]
    fn empty_snapshot_is_zeroed_and_software_labelled() {
        let t = DecMetricsTracker::new(DecBackend::OpenH264, None);
        let s = t.snapshot();
        assert_eq!(s.frames, 0);
        assert_eq!(s.samples, 0);
        assert_eq!(s.download_origin, DownloadOrigin::Unavailable);
        assert_eq!(s.copy_p95, Duration::ZERO);
        assert!(!s.is_accelerated());
        assert!(s.backend.is_software());
    }

    #[test]
    fn decode_samples_are_separate_from_transfer_samples() {
        // Amostras de decode e de transferência contam em janelas separadas:
        // um quadro só com transferência não cria amostra de decode, e um
        // custo de decode alto não infla o p95 de transferência (nem o
        // contrário). Resolução de Duration: sub-ms não vira zero.
        let mut t = DecMetricsTracker::new(DecBackend::MfSoftware, None);
        for _ in 0..20 {
            t.note_frame(
                false,
                TransferTimings {
                    download: Duration::ZERO,
                    plane_copy: us(300),
                },
            );
        }
        let s = t.snapshot();
        assert_eq!(s.samples, 20);
        assert_eq!(s.decode_samples, 0);
        assert_eq!(s.decode_latest, None);
        assert_eq!(s.decode_p95, Duration::ZERO);
        assert_eq!(s.decode_origin, DecodeCostOrigin::Unavailable);
        assert_eq!(s.decode_seq, 0);
        assert_eq!(t.latest_decode_sample(), None);
        for _ in 0..20 {
            t.note_decode_sample(Duration::from_millis(15));
        }
        let s = t.snapshot();
        assert_eq!(s.decode_samples, 20);
        assert_eq!(s.decode_p95, Duration::from_millis(15));
        assert_eq!(s.decode_latest, Some(Duration::from_millis(15)));
        assert_eq!(s.decode_origin, DecodeCostOrigin::MftProcessOutput);
        assert_eq!(s.decode_seq, 20);
        assert_eq!(
            t.latest_decode_sample(),
            Some((20, Duration::from_millis(15)))
        );
        // Transferência segue só com os seus 300 µs: a amostra de decode
        // de 15 ms não vazou para copy/transfer.
        assert_eq!(s.copy_p95, us(300));
        assert_eq!(s.transfer_p95, us(300));
        assert_eq!(s.samples, 20, "janela de transferência intacta");
    }

    #[test]
    fn decode_origin_follows_the_effective_backend() {
        // A origem deriva do backend efetivo com amostras retidas, como a
        // do download: cada família de motor rotula a fronteira que mediu.
        for (backend, origin) in [
            (DecBackend::Dxva, DecodeCostOrigin::MftProcessOutput),
            (DecBackend::MfSoftware, DecodeCostOrigin::MftProcessOutput),
            (DecBackend::Vaapi, DecodeCostOrigin::VaPushToOutput),
            (DecBackend::OpenH264, DecodeCostOrigin::SyncDecodeCall),
        ] {
            let mut t = DecMetricsTracker::new(backend, None);
            assert_eq!(t.snapshot().decode_origin, DecodeCostOrigin::Unavailable);
            t.note_decode_sample(us(250));
            let s = t.snapshot();
            assert_eq!(s.decode_origin, origin, "{backend:?}");
            assert_eq!(s.decode_p95, us(250), "250 µs não vira 0 ms");
            assert!(s.decode_p95 > Duration::ZERO);
        }
    }

    #[test]
    fn decode_samples_are_bounded_and_fallback_clears_them() {
        let mut t = DecMetricsTracker::new(DecBackend::Vaapi, Some(DecBackend::Vaapi));
        for _ in 0..1000 {
            t.note_decode_sample(us(100));
        }
        let s = t.snapshot();
        assert_eq!(s.decode_samples, MAX_TRANSFER_SAMPLES);
        assert_eq!(s.decode_seq, 1000);
        t.note_decode_sample(Duration::from_millis(20));
        let s = t.snapshot();
        assert_eq!(s.decode_latest, Some(Duration::from_millis(20)));
        assert_eq!(s.decode_seq, 1001);
        // Fallback: a janela do motor anterior limpa (inclusive decode),
        // mas o seq de vida continua monotônico para o polling não
        // re-alimentar a última amostra pré-fallback como se fosse nova.
        t.note_fallback(DecBackend::OpenH264);
        let s = t.snapshot();
        assert_eq!(s.decode_samples, 0);
        assert_eq!(s.decode_latest, None);
        assert_eq!(s.decode_origin, DecodeCostOrigin::Unavailable);
        assert_eq!(s.decode_p95, Duration::ZERO);
        assert_eq!(s.decode_seq, 1001);
        assert_eq!(t.latest_decode_sample(), None);
        t.note_decode_sample(Duration::from_millis(5));
        assert_eq!(
            t.latest_decode_sample(),
            Some((1002, Duration::from_millis(5)))
        );
        assert_eq!(t.snapshot().decode_origin, DecodeCostOrigin::SyncDecodeCall);
    }
}
