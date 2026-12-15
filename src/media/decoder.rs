//! Portable decoded-picture types and backend reporting shared by every decoder backend.
//!
//! The per-OS twins (`src/decoder.rs`, `src/platform/linux/decoder.rs`) both re-export this
//! module, so `crate::decoder::DecBackend` etc. resolve identically on Windows and Linux.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
/// - [`DecodeCostOrigin::MftProcessOutput`]: the Windows MF **software**
///   engine. The elapsed synchronous `ProcessOutput` call that produced
///   the picture, plus the immediately preceding `ProcessInput` queueing
///   when that same call released the picture (an input segment whose
///   drain released nothing is dropped, never charged to a later picture,
///   and pictures released by a not-accepting drain belong to the previous
///   AU, so they get no `ProcessInput` extra). Software decode runs on the
///   CPU inside `ProcessOutput`, so completion is measured directly; input
///   filling, the plane copy and delivery/render stay outside.
/// - [`DecodeCostOrigin::DxvaGpuCompletion`]: the Windows **DXVA** engine.
///   From the start of the `ProcessOutput` call until a per-frame D3D11
///   event query — inserted in the GPU command stream right after
///   `ProcessOutput` returns the surface, ahead of any staging readback —
///   signals that the submitted decode work completed (see
///   [`gpu_completion_decode_sample`]). `ProcessOutput` alone only proves
///   submission (under GPU load it returns in ~0.5–2 ms while completion
///   lands at 18–22 ms, surfacing at the staging `Map`), so it is never
///   reported as a decode sample on this backend: a picture whose
///   completion was not observed (no query, timeout, API error) gets no
///   sample at all. The staging copy/`Map` and plane copy (transfer,
///   timed apart) and delivery/render stay outside; with completion
///   already observed, the download leg measures only copy+map.
///   Certification note: this assumes the command-stream ordering above
///   (event behind the MFT's submitted decode work on the same device);
///   verify on real DXVA hardware (see the Windows decoder smoke test)
///   that `decode_p95` rises under GPU load while submission stays fast.
/// - [`DecodeCostOrigin::VaPushToOutput`]: VA-API (`vah264dec`). From
///   `push_buffer` of the access unit the delivered picture **originated
///   from** — matched by the exact synthetic PTS stamped on that push (see
///   [`VaInFlight`]) — until the output buffer **reached the appsink**:
///   a pad probe on the appsink sink pad stamps the arrival instant as the
///   buffer passes that pad, before the appsink retains it in its queue,
///   and the pull that later delivers the picture only hands the stamped
///   observation to the tracker. It includes the in-pipeline hardware
///   decode, the pipeline's internal download to system RAM (the current
///   caps keep NV12 in system memory, so `vah264dec` already downloaded
///   the VA surface inside the pipeline before the appsink pad — that
///   GPU->RAM leg is inside this span, not isolated by it) and waiting
///   for output (including pictures that emerge several pushes later or
///   out of order); it excludes the time the finished sample then sat in
///   the appsink queue while the pull thread was busy (copying the
///   previous frame, running `on_frame`), the appsink map and plane copy
///   (transfer, timed apart) and delivery/render. Stamping at pull time
///   instead would charge that queue wait to decode and could activate
///   sustained pressure from a ready output (ready at 3 ms, pulled at
///   19 ms reads as 19 ms) — the arrival stamp keeps it at 3 ms. Every
///   delivered picture with an exactly matched, unambiguous PTS **and an
///   observed arrival** gets its own sample; a picture whose PTS is
///   missing, unknown, duplicated or older than the in-flight bound, or
///   whose arrival was never observed, gets none — it is never charged
///   to a neighbouring push, and the pull instant is never substituted
///   for the missing arrival. Not pure hardware time. Certification
///   note: association relies on `vah264dec` preserving the input PTS on
///   its output buffers and on the sink-pad probe firing before appsink
///   retention; verify on real VA-API hardware (see the Linux VA smoke
///   tests) that `decode_samples` tracks frames and that delayed pulls
///   carry their originating push's arrival latency, not the pull time.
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
    /// without a valid decode segment, right after a fallback, or — on
    /// DXVA — after the retained window was invalidated because the
    /// completion evidence became unavailable; see
    /// [`DecMetricsTracker::invalidate_decode_window`]).
    #[default]
    Unavailable,
    /// MF software `ProcessOutput` (+ same-call `ProcessInput`) segment.
    MftProcessOutput,
    /// DXVA `ProcessOutput`-start to GPU-completion event (see type docs).
    DxvaGpuCompletion,
    /// VA-API per-picture PTS-associated push-to-appsink-arrival path.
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
    pub fn note_decode_sample(&mut self, cost: Duration) -> u64 {
        self.decode_seq = self.decode_seq.saturating_add(1);
        if self.decode_samples.len() >= MAX_TRANSFER_SAMPLES {
            self.decode_samples.pop_front();
        }
        self.decode_samples.push_back(cost);
        self.decode_seq
    }

    /// The most recent valid decode sample as `(seq, cost)`, where `seq`
    /// is the lifetime count from [`DecMetricsSnapshot::decode_seq`]: a
    /// poller that already fed `seq` knows the retained latest is the one
    /// it saw (or that the window was cleared by a fallback), and only a
    /// changed `seq` is a new sample to feed onward.
    #[cfg_attr(not(test), allow(dead_code))] // production feeds per-output costs directly (R5)
    pub(crate) fn latest_decode_sample(&self) -> Option<(u64, Duration)> {
        self.decode_samples.back().map(|c| (self.decode_seq, *c))
    }

    /// Invalidates the retained decode-cost window only: the DXVA
    /// completion evidence became unavailable (a bounded wait timed out
    /// into cooldown, or a hard error killed it), so the last valid series
    /// must stop being published as current. Drops retained samples —
    /// snapshot goes to `DecodeCostOrigin::Unavailable` with zero p95 and
    /// no latest, and `latest_decode_sample` returns `None` — without
    /// fabricating a replacement sample. The lifetime `decode_seq` is
    /// deliberately NOT reset (same rule as `note_fallback`), so a poller
    /// neither re-feeds the pre-invalidation sample nor misses the next
    /// valid one, which arrives with an incremented seq into a fresh
    /// window. Transfer samples, backend/attempted, accelerated proof
    /// and lifetime frame/fallback counters are all untouched: this is
    /// evidence invalidation within the same backend, not a fallback.
    /// Only the DXVA engine calls this (on the other platforms/backends
    /// it is dead code outside tests, hence the allowance below).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn invalidate_decode_window(&mut self) {
        self.decode_samples.clear();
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
/// describe the current backend. An empty window reports `Unavailable`
/// (including a DXVA window invalidated while its evidence is
/// unavailable; see [`DecMetricsTracker::invalidate_decode_window`]).
fn retained_decode_origin(backend: DecBackend, samples: &VecDeque<Duration>) -> DecodeCostOrigin {
    if samples.is_empty() {
        return DecodeCostOrigin::Unavailable;
    }
    match backend {
        DecBackend::Dxva => DecodeCostOrigin::DxvaGpuCompletion,
        DecBackend::MfSoftware => DecodeCostOrigin::MftProcessOutput,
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

/// Combines the two DXVA segments of one delivered picture into its decode
/// sample (see [`DecodeCostOrigin::DxvaGpuCompletion`]): `submission` is the
/// elapsed `ProcessOutput` call that handed the surface back (mere GPU
/// submission — under load it returns in ~0.5–2 ms while the GPU keeps
/// decoding), and `completion` is the elapsed span from that same call's
/// start until the per-frame D3D11 event query signalled GPU completion,
/// observed before any staging readback. Only a real completion observation
/// at or after submission counts; `None` (no query, timeout, API error) or a
/// skewed completion earlier than submission yields no sample at all, so a
/// fast submission can never masquerade as a fast decode.
#[cfg_attr(not(windows), allow(dead_code))] // DXVA lives on Windows; tests use it everywhere
pub(crate) fn gpu_completion_decode_sample(
    submission: Duration,
    completion: Option<Duration>,
) -> Option<Duration> {
    completion.filter(|c| *c >= submission)
}

/// Provenance of one picture AT THE DECODER OUTPUT (R5): the
/// submitter's AU token when the engine could carry it through
/// its pipeline and hand it back on THIS output (the synthetic
/// PTS on VA-API, the sample time on the Windows MFT), and the
/// decode-cost sample measured for THIS output with its
/// lifetime sequence. Both come from the effective output:
/// a picture that emerges several submits later, or out of
/// order, carries its ORIGINATING submit's token and its own
/// measured segment -- never the releasing call's AU, and never
/// a neighbouring submit's cost. `token: None` (no transport
/// channel, an unrecorded/duplicate/expired token, or a missing
/// output timestamp) means the originating AU is honestly
/// unknown: callers must not invent an identity (no FIFO
/// guess) and must not let the picture credit anything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodedOutput {
    /// Submitter token resolved at this output, if any.
    pub token: Option<u64>,
    /// `(lifetime seq, cost)` of the decode sample noted for
    /// this picture, if the engine isolated one.
    pub cost: Option<(u64, Duration)>,
}

impl DecodedOutput {
    pub(crate) fn new(token: Option<u64>, cost: Option<(u64, Duration)>) -> Self {
        Self { token, cost }
    }
}

/// Outstanding submits awaiting their picture, keyed by the
/// submitter token stamped through the engine (see
/// [`DecodedOutput`]). This is the Windows MFT twin's pending
/// tracking (the Linux VA twin's is [`VaInFlight`], keyed by
/// its synthetic PTS with the token as payload): a submit is
/// recorded with its instant before `ProcessInput`, and an
/// output resolves ONLY by exact token match -- delayed output
/// (zero emitted by the submitting call, the picture emerging
/// calls later) and reordered output keep their own identity;
/// multiple outputs per call each consume their own entry. A
/// missing token never falls back to FIFO order, an unknown or
/// evicted token resolves nothing, a duplicated token is
/// ambiguous and consumes every duplicate resolving nothing,
/// and an entry older than `max_age` resolves nothing (the
/// wait was idle, not decode). The set is hard-bounded
/// (`max_in_flight`, oldest evicted) and lives inside one
/// engine object: a fallback replaces the engine wholesale,
/// so every outstanding submit is forgotten with it (the
/// caller then restarts from a fresh keyframe under a fresh
/// engine, exactly like the VA twin's pipeline rebuild).
#[cfg_attr(not(windows), allow(dead_code))] // MFT pending lives on Windows; tests use it everywhere
#[derive(Clone, Copy)]
struct AuPendingEntry {
    token: u64,
    submitted_at: Instant,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct AuPendingTracker {
    entries: VecDeque<AuPendingEntry>,
    max_in_flight: usize,
    max_age: Duration,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl AuPendingTracker {
    pub(crate) fn new(max_in_flight: usize, max_age: Duration) -> Self {
        Self {
            entries: VecDeque::new(),
            max_in_flight: max_in_flight.max(1),
            max_age,
        }
    }

    /// Records one submit: its token and instant, just before the
    /// AU is handed to the engine. A token recorded twice is kept
    /// twice so `resolve` can refuse the ambiguous identity.
    pub(crate) fn record_submit(&mut self, token: u64, at: Instant) {
        self.entries.push_back(AuPendingEntry {
            token,
            submitted_at: at,
        });
        while self.entries.len() > self.max_in_flight {
            self.entries.pop_front();
        }
    }

    /// Consumes the submit an output carrying `token` originated
    /// from and returns that token when resolved. `None` token,
    /// no exact match, a duplicated token (all duplicates are
    /// consumed) or an entry older than `max_age` resolve
    /// nothing -- never a FIFO guess at the oldest entry.
    pub(crate) fn resolve(&mut self, token: Option<u64>, at: Instant) -> Option<u64> {
        let token = token?;
        let mut matches = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.token == token)
            .map(|(i, _)| i);
        let first = matches.next()?;
        if matches.next().is_some() {
            let mut i = self.entries.len();
            while i > 0 {
                i -= 1;
                if self.entries[i].token == token {
                    self.entries.remove(i);
                }
            }
            return None;
        }
        let entry = self.entries.remove(first)?;
        (at.saturating_duration_since(entry.submitted_at) <= self.max_age).then_some(token)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// One outstanding VA-API push: the synthetic PTS stamped on its buffer,
/// the instant just before `push_buffer`, and — once the finished buffer
/// passes the appsink sink pad — the arrival instant stamped there (see
/// [`VaInFlight::record_arrival`]). `None` arrival means no unequivocal
/// arrival observation exists for this push yet (or at all). `token` is
/// the submitter's AU token (see [`DecodedOutput`]) carried as this
/// entry's payload: the PTS remains the pipeline transport key.
#[derive(Clone, Copy)]
struct VaPushEntry {
    pts_ns: u64,
    pushed_at: Instant,
    arrived_at: Option<Instant>,
    token: Option<u64>,
}

/// Outstanding VA-API pushes awaiting their picture, keyed by the synthetic
/// PTS stamped on each pushed buffer (see [`DecodeCostOrigin::VaPushToOutput`]).
///
/// The Linux VA decoder stamps every pushed access unit with a synthetic PTS
/// one frame-step apart and records the push instant here; a pad probe on
/// the appsink sink pad stamps the arrival instant when the finished buffer
/// reaches the appsink (before the appsink queues it); when a picture is
/// finally pulled, its buffer PTS identifies the originating push and the
/// sample is the **arrival** age — even when the picture emerges several
/// pushes later (in-flight output past the pull window), out of order
/// (reordering), or sat ready in the appsink queue while the pull thread
/// was busy copying the previous frame or running the frame callback.
/// Matching is by **exact** PTS only, and only when that PTS is unambiguous
/// and its arrival was actually observed: a missing PTS, a PTS that was
/// never pushed (or already consumed/evicted), a duplicated PTS, or a
/// match with no arrival stamp yields `None` and the caller notes no
/// sample, never a guess — and in particular the pull instant is never
/// substituted for an unobserved arrival. The set is bounded
/// (`max_in_flight`, oldest evicted; `max_age` on the arrival age on top):
/// an evicted or expired push simply never produces a sample. Generations
/// keep pipeline restarts apart: PTS values restart at zero on a rebuilt
/// pipeline, so `restart` clears the set and bumps the generation, and an
/// arrival stamped by a callback belonging to an older generation (the old
/// pipeline's probe firing late, during/after teardown) is refused instead
/// of crossing into the new generation's entries.
#[cfg_attr(windows, allow(dead_code))] // VA-API lives on Linux; tests use it everywhere
pub(crate) struct VaInFlight {
    entries: VecDeque<VaPushEntry>,
    max_in_flight: usize,
    max_age: Duration,
    generation: u64,
}

#[cfg_attr(windows, allow(dead_code))]
impl VaInFlight {
    pub(crate) fn new(max_in_flight: usize, max_age: Duration) -> Self {
        Self {
            entries: VecDeque::new(),
            max_in_flight: max_in_flight.max(1),
            max_age,
            generation: 0,
        }
    }

    /// Generation whose pushes/arrivals this set currently accepts.
    /// Test-only inspection: production learns the generation from
    /// `restart`'s return value (a normal Linux build would otherwise
    /// carry this getter as dead code and clippy fails).
    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Pipeline-restart boundary: forgets every outstanding push (and its
    /// arrival stamp) and moves to the next generation, returning it. The
    /// caller hands the new generation to the rebuilt pipeline's arrival
    /// probe; arrivals stamped for any older generation are refused from
    /// now on, so a late callback from the torn-down pipeline cannot stamp
    /// (or resurrect) an entry in this one.
    pub(crate) fn restart(&mut self) -> u64 {
        self.entries.clear();
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Records one push: its synthetic PTS and the instant just before
    /// `push_buffer`. Oldest entries beyond the bound are evicted (their
    /// pictures, if they ever emerge, will match nothing and sample none).
    /// A PTS recorded twice is kept twice so `take_output` can refuse the
    /// ambiguous identity instead of picking a winner.
    #[cfg_attr(not(test), allow(dead_code))] // production pushes tagged (R5)
    pub(crate) fn record_push(&mut self, pts_ns: u64, at: Instant) {
        self.record_push_tagged(pts_ns, at, None);
    }

    /// [`record_push`](Self::record_push) carrying the
    /// submitter's AU token (see [`DecodedOutput`]): the token
    /// rides this entry and is handed back by
    /// [`take_output_tagged`](Self::take_output_tagged) when a
    /// picture emerges with this entry's PTS.
    pub(crate) fn record_push_tagged(&mut self, pts_ns: u64, at: Instant, token: Option<u64>) {
        self.entries.push_back(VaPushEntry {
            pts_ns,
            pushed_at: at,
            arrived_at: None,
            token,
        });
        while self.entries.len() > self.max_in_flight {
            self.entries.pop_front();
        }
    }

    /// Stamps the arrival of the finished buffer for one push: called by the
    /// appsink sink-pad probe (streaming thread) as the buffer passes the
    /// pad, before the appsink retains it — **not** by the pull that later
    /// delivers the picture. Stamps the first matching entry that has no
    /// arrival yet and returns whether a stamp was recorded; an unknown
    /// PTS (never pushed, already consumed, or evicted by the bound)
    /// stamps nothing and returns `false`, leaving neighbours untouched.
    pub(crate) fn record_arrival(&mut self, pts_ns: u64, at: Instant) -> bool {
        match self
            .entries
            .iter_mut()
            .find(|e| e.pts_ns == pts_ns && e.arrived_at.is_none())
        {
            Some(entry) => {
                entry.arrived_at = Some(at);
                true
            }
            None => false,
        }
    }

    /// [`VaInFlight::record_arrival`] for a specific pipeline generation:
    /// a probe installed on a since-replaced pipeline carries the old
    /// generation, and its late stamp is refused (`false`) so generations
    /// never cross. The current generation stamps exactly like
    /// `record_arrival`.
    pub(crate) fn record_arrival_in_generation(
        &mut self,
        generation: u64,
        pts_ns: u64,
        at: Instant,
    ) -> bool {
        generation == self.generation && self.record_arrival(pts_ns, at)
    }

    /// Consumes the push a delivered (pulled) picture originated from and
    /// returns its decode sample: the age of the push **at the stamped
    /// arrival**, never at `_pulled_at`. The pull instant travels with the
    /// call only to make the delayed-pull regression expressible (and for
    /// future diagnostics); it must not enter the cost — a picture ready
    /// at 3 ms but pulled at 19 ms because the loop was copying the
    /// previous frame is a 3 ms decode, and charging 19 ms can activate
    /// sustained pressure from an output that was ready all along. `None`
    /// PTS, no exact match, no observed arrival, or an ambiguous
    /// (duplicated) PTS returns `None`; an arrival age past `max_age` (a
    /// long-paused stream: the wait was idle, not decode) also returns
    /// `None`. A matched entry is consumed either way, and an ambiguous
    /// PTS consumes every duplicate so no later picture can claim it
    /// either. An unknown PTS consumes nothing: neighbouring pushes keep
    /// their own identities.
    #[cfg_attr(not(test), allow(dead_code))] // production uses take_output_tagged (R5)
    pub(crate) fn take_output(
        &mut self,
        pts_ns: Option<u64>,
        pulled_at: Instant,
    ) -> Option<Duration> {
        self.take_output_tagged(pts_ns, pulled_at).1
    }

    /// [`take_output`](Self::take_output) handing back BOTH halves
    /// of the effective output: the originating push's submitter
    /// token and its decode cost. The token resolves whenever
    /// the PTS match is exact and unambiguous -- the picture
    /// demonstrably originated from that push even when its
    /// arrival was never stamped or its arrival age exceeds
    /// `max_age` (then the cost alone is `None`). A missing,
    /// unknown or duplicated PTS resolves neither half, and an
    /// unknown PTS consumes nothing.
    pub(crate) fn take_output_tagged(
        &mut self,
        pts_ns: Option<u64>,
        _pulled_at: Instant,
    ) -> (Option<u64>, Option<Duration>) {
        let Some(pts) = pts_ns else {
            return (None, None);
        };
        let mut matches = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.pts_ns == pts)
            .map(|(i, _)| i);
        let Some(first) = matches.next() else {
            return (None, None);
        };
        if matches.next().is_some() {
            // Duplicated PTS: identity is ambiguous, so no sample — and the
            // duplicates are consumed so neither can be claimed later.
            let mut i = self.entries.len();
            while i > 0 {
                i -= 1;
                if self.entries[i].pts_ns == pts {
                    self.entries.remove(i);
                }
            }
            return (None, None);
        }
        let Some(entry) = self.entries.remove(first) else {
            return (None, None);
        };
        let token = entry.token;
        // No arrival observed -> no unequivocal observation -> no sample.
        // The pull instant is deliberately NOT substituted here.
        let Some(arrived_at) = entry.arrived_at else {
            return (token, None);
        };
        let cost = arrived_at.saturating_duration_since(entry.pushed_at);
        (token, (cost <= self.max_age).then_some(cost))
    }

    /// Test-only inspection: production code never needs the count (a normal
    /// Linux build would otherwise carry it as dead code and clippy fails).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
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
            (DecBackend::Dxva, DecodeCostOrigin::DxvaGpuCompletion),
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

    #[test]
    fn dxva_decode_window_invalidation_drops_evidence_but_keeps_seq_and_transfer() {
        // Serie valida de DXVA publicada como atual, depois a evidencia
        // fica indisponivel (timeout/cooldown ou erro duro no motor): a
        // janela de decode invalida some do snapshot (origem Unavailable,
        // sem latest/p95 herdados), o seq de vida NAO reseta (o viewer
        // nao realimenta a amostra pre-invalicacao nem perde a proxima),
        // e a primeira observacao valida recomeca uma janela nova so com
        // amostras dela. Transferencia e contadores-nao-decode intactos:
        // invalidar evidencia nao e fallback nem fabrica amostra.
        let mut t = DecMetricsTracker::new(DecBackend::Dxva, Some(DecBackend::Dxva));
        for _ in 0..20 {
            t.note_frame(
                true,
                TransferTimings {
                    download: us(900),
                    plane_copy: us(100),
                },
            );
            t.note_decode_sample(ms(20));
        }
        let s = t.snapshot();
        assert_eq!(s.decode_origin, DecodeCostOrigin::DxvaGpuCompletion);
        assert_eq!(s.decode_p95, ms(20));
        assert_eq!(s.decode_latest, Some(ms(20)));
        assert_eq!(s.decode_seq, 20);
        assert_eq!(t.latest_decode_sample(), Some((20, ms(20))));
        let mut seen_seq = 20u64; // o que o viewer ja viu/realimentou

        t.invalidate_decode_window();
        let s = t.snapshot();
        assert_eq!(s.decode_origin, DecodeCostOrigin::Unavailable);
        assert_eq!(s.decode_samples, 0);
        assert_eq!(s.decode_latest, None);
        assert_eq!(s.decode_p95, Duration::ZERO);
        assert_eq!(t.latest_decode_sample(), None);
        assert_eq!(s.decode_seq, 20, "seq de vida nao reseta na invalidacao");
        assert_eq!(seen_seq, 20);
        // So a janela de decode caiu: transferencia, backend e prova
        // acelerada seguem publicados como estavam.
        assert_eq!(s.backend, DecBackend::Dxva);
        assert_eq!(s.attempted, Some(DecBackend::Dxva));
        assert!(s.accelerated_proven && s.is_accelerated());
        assert_eq!(s.fallbacks, 0, "invalidacao nao e fallback");
        assert_eq!(s.frames, 20);
        assert_eq!(s.samples, 20);
        assert_eq!(s.download_origin, DownloadOrigin::GpuToRam);
        assert_eq!(s.download_p95, us(900));
        assert_eq!(s.copy_p95, us(100));
        assert_eq!(s.transfer_p95, us(1000));
        // Idempotente enquanto durar a indisponibilidade (quadros de
        // cooldown repetem a invalidacao sobre janela ja vazia).
        t.invalidate_decode_window();
        assert_eq!(t.snapshot().decode_origin, DecodeCostOrigin::Unavailable);
        assert_eq!(t.snapshot().decode_seq, 20);
        assert_eq!(t.latest_decode_sample(), None);

        // Retomada: a primeira amostra valida pos-invalicacao e
        // reconhecida como nova pelo seq incrementado e e a unica da
        // janela reiniciada (p95 de 4 ms, sem os 20 ms da serie antiga).
        t.note_decode_sample(ms(4));
        let s = t.snapshot();
        assert_eq!(s.decode_origin, DecodeCostOrigin::DxvaGpuCompletion);
        assert_eq!(s.decode_samples, 1);
        assert_eq!(s.decode_p95, ms(4));
        assert_eq!(s.decode_latest, Some(ms(4)));
        assert_eq!(s.decode_seq, 21);
        let (seq, cost) = t.latest_decode_sample().expect("amostra retomada");
        assert_eq!((seq, cost), (21, ms(4)));
        assert_ne!(seq, seen_seq, "viewer reconhece a amostra como nova");
        seen_seq = seq;
        assert_eq!(seen_seq, 21);
    }

    #[test]
    fn dxva_completion_sample_requires_completion_evidence() {
        // The DXVA failure mode: ProcessOutput submits in ~1 ms (fast) while
        // GPU completion lands at 20 ms. The sample must be the completion
        // evidence (20 ms — perceivable as >14 ms pressure), never the
        // submission time.
        let submission = ms(1);
        assert_eq!(
            gpu_completion_decode_sample(submission, Some(ms(20))),
            Some(ms(20))
        );
        // Synchronous completion (signalled when ProcessOutput returns) is
        // valid evidence at equality.
        assert_eq!(
            gpu_completion_decode_sample(submission, Some(ms(1))),
            Some(ms(1))
        );
        // No completion observed (no event query, timeout, API error): no
        // sample at all — reporting the 1 ms submission would fabricate a
        // fast decode the GPU never confirmed.
        assert_eq!(gpu_completion_decode_sample(submission, None), None);
        // Completion skewed before submission is not evidence either.
        assert_eq!(gpu_completion_decode_sample(ms(5), Some(ms(1))), None);
    }

    #[test]
    fn va_in_flight_associates_output_with_originating_push() {
        // Deterministic stand-in for the Linux pipeline timing: five pushes
        // at frame cadence, no picture inside the first pulls' 20 ms window
        // (GPU busy), then pictures emerge during later pushes. Arrivals are
        // stamped at the appsink pad (record_arrival); pulls happen later.
        let step = 16_666_667u64;
        let base = Instant::now();
        let at = |n: u64| base + Duration::from_millis(n);
        let mut t = VaInFlight::new(512, Duration::from_secs(10));
        for i in 0..5u64 {
            t.record_push(i * step, at(16 * i));
        }
        // Picture #2 surfaces during push #4's call, 25 ms after ITS push.
        // The old releasing-push timing would have charged ~0 ms (immediate
        // pull); association charges #2's own 25 ms at its stamped arrival.
        assert!(t.record_arrival(2 * step, at(57)));
        assert_eq!(t.take_output(Some(2 * step), at(57)), Some(ms(25)));
        // Reordering: #1 emerges after #2 and #0 last (display order may
        // permute delivery); PTS identity, not arrival order, associates.
        assert!(t.record_arrival(step, at(60)));
        assert!(t.record_arrival(0, at(61)));
        assert_eq!(t.take_output(Some(step), at(66)), Some(ms(44)));
        assert_eq!(t.take_output(Some(0), at(66)), Some(ms(61)));
        // #3 and #4 are still in flight with their own instants intact; a
        // genuinely fast own-push decode (2 ms) is valid evidence too.
        assert_eq!(t.len(), 2);
        assert!(t.record_arrival(4 * step, at(66)));
        assert!(t.record_arrival(3 * step, at(70)));
        assert_eq!(t.take_output(Some(4 * step), at(80)), Some(ms(2)));
        assert_eq!(t.take_output(Some(3 * step), at(80)), Some(ms(22)));
        assert_eq!(t.len(), 0);
    }

    #[test]
    fn va_arrival_stamp_survives_a_delayed_pull() {
        // THE VA boundary regression (1.4): the output buffer is ready at
        // the appsink 3 ms after its push, but the decode loop is busy
        // copying the previous frame / running on_frame, so the pull that
        // finally delivers it happens at 19 ms (next frame: ready at
        // +3 ms, pulled at +36 ms). Stamping Instant::now() at pull time
        // (attempt T2) published 19 ms — sustained, that activates decode
        // pressure although the output was ready at 3 ms. The sample must
        // stay the arrival age (3 ms), never the pull age.
        let step = 16_666_667u64;
        let base = Instant::now();
        let at = |n: u64| base + Duration::from_millis(n);
        let mut t = VaInFlight::new(512, Duration::from_secs(10));
        t.record_push(0, at(0));
        t.record_push(step, at(16));
        // Sink-pad probe stamps each buffer as it reaches the appsink...
        assert!(t.record_arrival(0, at(3)), "output ready 3 ms after push");
        assert!(
            t.record_arrival(step, at(19)),
            "next output ready 3 ms after its push"
        );
        // ...while the pull thread only gets to them at 19 ms and 52 ms.
        assert_eq!(
            t.take_output(Some(0), at(19)),
            Some(ms(3)),
            "delayed pull must not inflate the sample to the pull age (19 ms)"
        );
        assert_eq!(
            t.take_output(Some(step), at(52)),
            Some(ms(3)),
            "arrival age (19-16), not the 36 ms pull age"
        );
        // No arrival observed (probe never fired / not installed): the pull
        // instant must NOT be substituted — no sample at all, and the
        // matched entry is still consumed so it cannot be claimed later.
        t.record_push(2 * step, at(64));
        assert_eq!(t.take_output(Some(2 * step), at(67)), None);
        assert_eq!(t.len(), 0, "unstamped match consumed, nothing fabricated");
    }

    #[test]
    fn va_in_flight_rejects_unmatched_missing_stale_and_overflow() {
        let step = 16_666_667u64;
        let base = Instant::now();
        let at = |n: u64| base + Duration::from_millis(n);
        let mut t = VaInFlight::new(512, Duration::from_secs(10));
        t.record_push(0, at(0));
        t.record_push(step, at(16));
        t.record_push(2 * step, at(32));
        // Missing PTS (pipeline dropped it): associated with nothing, and
        // the queue is untouched — no releasing-push guess.
        assert_eq!(t.take_output(None, at(40)), None);
        assert_eq!(t.len(), 3);
        // A segment never pushed (far beyond the recorded PTS range) and a
        // nudged PTS are UNKNOWN identities: neither an arrival stamp nor a
        // take may consume or claim a neighbour. Nearest-within-half-step
        // association (attempt 1) charged the nudged PTS to push #2 and
        // stole that push's sample; exact-only matching leaves every entry
        // intact, and push #2's own picture still associates.
        assert!(!t.record_arrival(9 * step, at(40)));
        assert_eq!(t.take_output(Some(9 * step), at(40)), None);
        assert_eq!(t.len(), 3);
        assert!(!t.record_arrival(2 * step + step / 4, at(57)));
        assert_eq!(t.take_output(Some(2 * step + step / 4), at(57)), None);
        assert_eq!(t.len(), 3, "unknown PTS must not consume a neighbour");
        assert!(t.record_arrival(2 * step, at(57)));
        assert_eq!(t.take_output(Some(2 * step), at(70)), Some(ms(25)));
        // Already consumed: the same segment cannot sample twice.
        assert_eq!(t.take_output(Some(2 * step), at(58)), None);
        assert!(t.record_arrival(step, at(58)));
        assert_eq!(t.take_output(Some(step), at(58)), Some(ms(42)));
        // Expired: a picture arriving past max_age after its push was idle
        // waiting (paused stream), not decode work — consumed, no sample.
        t.record_push(3 * step, at(64));
        assert!(t.record_arrival(3 * step, at(64 + 11_000)));
        assert_eq!(t.take_output(Some(3 * step), at(64 + 11_000)), None);
        assert_eq!(t.len(), 1, "expired entry consumed, pts 0 remains");
        // Pipeline restart: restart() drops the old generation and PTS 0
        // associates with the NEW push instant only.
        let new_gen = t.restart();
        assert_eq!(t.len(), 0);
        t.record_push(0, at(12_000));
        assert!(t.record_arrival_in_generation(new_gen, 0, at(12_005)));
        assert_eq!(t.take_output(Some(0), at(12_005)), Some(ms(5)));
        // Overflow: beyond the bound the oldest pushes are evicted; their
        // arrivals stamp nothing and their pictures match nothing instead
        // of misassociating to a newer push. Storage stays bounded.
        let mut small = VaInFlight::new(2, Duration::from_secs(10));
        small.record_push(0, at(0));
        small.record_push(step, at(16));
        small.record_push(2 * step, at(32));
        assert_eq!(small.len(), 2);
        assert!(
            !small.record_arrival(0, at(33)),
            "evicted push stamps nothing"
        );
        assert_eq!(small.take_output(Some(0), at(33)), None);
        assert!(small.record_arrival(2 * step, at(40)));
        assert_eq!(small.take_output(Some(2 * step), at(40)), Some(ms(8)));
    }

    #[test]
    fn va_stale_generation_callback_cannot_cross_into_new_generation() {
        // Restart with a late callback from the torn-down pipeline: the old
        // probe carries the old generation, and its stamp must be refused
        // even though the new generation reuses PTS 0 — otherwise the new
        // generation's first picture would sample against a foreign arrival
        // (or the old pipeline's leftover stamps).
        let step = 16_666_667u64;
        let base = Instant::now();
        let at = |n: u64| base + Duration::from_millis(n);
        let mut t = VaInFlight::new(512, Duration::from_secs(10));
        let old_gen = t.generation();
        t.record_push(0, at(0));
        assert!(t.record_arrival_in_generation(old_gen, 0, at(3)));
        // Rebuild: generation bumps, old pushes/stamps are gone.
        let new_gen = t.restart();
        assert_ne!(new_gen, old_gen);
        assert_eq!(t.len(), 0);
        assert_eq!(
            t.take_output(Some(0), at(4)),
            None,
            "pre-restart push must not be claimable in the new generation"
        );
        // New generation reuses PTS 0; the OLD probe firing late (during or
        // after teardown of the replaced pipeline) is refused...
        t.record_push(0, at(16));
        assert!(
            !t.record_arrival_in_generation(old_gen, 0, at(19)),
            "stale-generation callback must not stamp the new generation"
        );
        // ...and the new pipeline's own probe stamps normally: pulled far
        // later (52 ms), the sample is still its 3 ms arrival age.
        assert!(t.record_arrival_in_generation(new_gen, 0, at(19)));
        assert_eq!(t.take_output(Some(0), at(52)), Some(ms(3)));
        // A second restart likewise invalidates the just-ended generation.
        let third_gen = t.restart();
        assert_ne!(third_gen, new_gen);
        t.record_push(step, at(64));
        assert!(!t.record_arrival_in_generation(new_gen, step, at(67)));
        assert!(t.record_arrival_in_generation(third_gen, step, at(67)));
        assert_eq!(t.take_output(Some(step), at(67)), Some(ms(3)));
    }

    #[test]
    fn va_in_flight_duplicate_pts_is_ambiguous_and_never_sampled() {
        // A duplicated PTS (e.g. a generation whose restart was missed)
        // names two pushes: identity is unknown, so neither output gets a
        // sample and neither duplicate can be claimed later. The
        // unambiguous neighbour between them keeps its own identity.
        let step = 16_666_667u64;
        let base = Instant::now();
        let at = |n: u64| base + Duration::from_millis(n);
        let mut t = VaInFlight::new(512, Duration::from_secs(10));
        t.record_push(0, at(0));
        t.record_push(step, at(16));
        t.record_push(0, at(32));
        assert!(t.record_arrival(0, at(10)));
        assert!(t.record_arrival(0, at(40)));
        assert_eq!(t.take_output(Some(0), at(40)), None);
        assert_eq!(t.len(), 1, "both duplicates consumed, neighbour intact");
        assert_eq!(t.take_output(Some(0), at(41)), None, "no resurrected claim");
        assert!(t.record_arrival(step, at(48)));
        assert_eq!(t.take_output(Some(step), at(48)), Some(ms(32)));
        assert_eq!(t.len(), 0);
    }

    #[test]
    fn associated_va_samples_activate_pressure_without_false_recovery() {
        // End-to-end on synthetic instants: pushes every 50 ms, each
        // picture pulled 2 pushes after its own (100 ms after its push).
        // PTS association feeds the pressure tracker the originating
        // push's 100 ms arrival age — sustained >14 ms must activate (2 s),
        // and the bunched late pulls must never read as <11 ms recovery
        // (10 s): that false recovery is exactly what releasing-push
        // timing caused.
        use crate::stats::DecodePressureTracker;
        let step = 16_666_667u64;
        let base = Instant::now();
        let mut va = VaInFlight::new(512, Duration::from_secs(10));
        let mut tracker = DecodePressureTracker::new();
        let mut activated_at = None;
        for k in 0..340u64 {
            let push_at = base + Duration::from_millis(50 * k);
            va.record_push(k * step, push_at);
            if k >= 2 {
                // The picture reached the appsink 100 ms after its own push
                // (stamped by the probe), and is pulled right now.
                assert!(va.record_arrival((k - 2) * step, push_at));
                let cost = va
                    .take_output(Some((k - 2) * step), push_at)
                    .expect("picture #k-2 is associated with its own push");
                assert_eq!(cost, ms(100), "originating push age, not ~0 ms");
                if tracker.on_sample(Some(cost), push_at).is_some() {
                    activated_at.get_or_insert(k);
                }
            }
            if k == 99 {
                assert!(tracker.active(), "sustained 100 ms samples activate");
            }
        }
        assert_eq!(activated_at, Some(42), "2 s sustain from the first sample");
        assert!(
            tracker.active(),
            "no false recovery from bunched late pulls"
        );
        // Genuine recovery: pictures now emerge 5 ms after their OWN push
        // for a full 10 s of samples.
        let start = base + Duration::from_millis(50 * 340);
        for j in 0..210u64 {
            let push_at = start + Duration::from_millis(50 * j);
            va.record_push((1000 + j) * step, push_at);
            assert!(va.record_arrival((1000 + j) * step, push_at + ms(5)));
            let cost = va
                .take_output(Some((1000 + j) * step), push_at + ms(5))
                .expect("associated");
            assert_eq!(cost, ms(5));
            tracker.on_sample(Some(cost), push_at + ms(5));
        }
        assert!(!tracker.active(), "10 s of genuinely fast samples recovers");
    }

    #[test]
    fn dxva_completion_samples_activate_and_timeouts_never_recover() {
        // Synthetic DXVA timeline through the real pressure tracker:
        // 1 ms submissions completing at 20 ms, every 50 ms. Completion
        // evidence activates pressure; a stretch with NO observed
        // completion feeds nothing new (the viewer only forwards changed
        // sequences) and tick alone retains pressure — no false recovery.
        use crate::stats::DecodePressureTracker;
        let base = Instant::now();
        let mut tracker = DecodePressureTracker::new();
        for k in 0..60u64 {
            let at = base + Duration::from_millis(50 * k);
            let cost = gpu_completion_decode_sample(ms(1), Some(ms(20)))
                .expect("slow completion is the sample");
            tracker.on_sample(Some(cost), at);
        }
        assert!(tracker.active(), "sustained 20 ms completions activate");
        for k in 60..360u64 {
            let at = base + Duration::from_millis(50 * k);
            let cost = gpu_completion_decode_sample(ms(1), None);
            assert_eq!(cost, None, "timeout fabricates no sample");
            tracker.tick(at);
            assert!(tracker.active(), "evidence gap retains pressure");
        }
        // Genuine recovery: completions observed at 4 ms for 10 s.
        for k in 360..580u64 {
            let at = base + Duration::from_millis(50 * k);
            let cost = gpu_completion_decode_sample(ms(1), Some(ms(4)))
                .expect("fast completion is the sample");
            tracker.on_sample(Some(cost), at);
        }
        assert!(!tracker.active(), "10 s of fast completions recovers");
    }

    // ---- R5 (2): saída efetiva carrega token/custo da ORIGEM ----

    #[test]
    fn r5_pending_tracker_resolves_delayed_and_reordered_outputs() {
        // Submit A depois B; nada sai na chamada de B; as saídas
        // emergem em ordem invertida, várias por chamada: cada uma
        // resolve o SEU token, nunca o do submit corrente.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut p = AuPendingTracker::new(512, Duration::from_secs(10));
        p.record_submit(11, at(0)); // A
        p.record_submit(12, at(1)); // B (zero saídas nesta chamada)
        p.record_submit(13, at(2)); // C
        assert_eq!(
            p.resolve(Some(12), at(3)),
            Some(12),
            "B atrasado sai primeiro"
        );
        assert_eq!(p.resolve(Some(13), at(3)), Some(13));
        assert_eq!(
            p.resolve(Some(11), at(4)),
            Some(11),
            "A sai por último, ainda A"
        );
        assert_eq!(
            p.resolve(Some(11), at(4)),
            None,
            "consumido não resolve de novo"
        );
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn r5_pending_tracker_never_guesses_without_exact_token() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut p = AuPendingTracker::new(512, Duration::from_secs(10));
        p.record_submit(21, at(0));
        p.record_submit(22, at(1));
        // Sem timestamp na saída: NADA resolve (nunca FIFO no mais
        // antigo) e os pendentes ficam intactos para suas saídas.
        assert_eq!(p.resolve(None, at(2)), None);
        assert_eq!(p.len(), 2, "saída sem token não consome ninguém");
        // Token desconhecido (nunca submetido / já evictado): nada.
        assert_eq!(p.resolve(Some(99), at(2)), None);
        assert_eq!(p.len(), 2);
        assert_eq!(p.resolve(Some(21), at(3)), Some(21));
        assert_eq!(p.resolve(Some(22), at(3)), Some(22));
    }

    #[test]
    fn r5_pending_tracker_duplicate_bound_expiry_and_replacement() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Token duplicado: ambíguo consome os dois e não resolve.
        let mut p = AuPendingTracker::new(512, Duration::from_secs(10));
        p.record_submit(31, at(0));
        p.record_submit(31, at(1));
        p.record_submit(32, at(1));
        assert_eq!(p.resolve(Some(31), at(2)), None, "duplicado nunca resolve");
        assert_eq!(p.resolve(Some(32), at(2)), Some(32));
        // Bound: o mais antigo é evictado e nunca resolve.
        let mut small = AuPendingTracker::new(2, Duration::from_secs(10));
        small.record_submit(41, at(0));
        small.record_submit(42, at(1));
        small.record_submit(43, at(2));
        assert_eq!(small.resolve(Some(41), at(3)), None, "evictado não resolve");
        assert_eq!(small.resolve(Some(43), at(3)), Some(43));
        // Expiração por idade: saída tarde demais não resolve.
        let mut old = AuPendingTracker::new(512, Duration::from_secs(10));
        old.record_submit(51, at(0));
        assert_eq!(
            old.resolve(Some(51), at(11)),
            None,
            "velho demais não resolve"
        );
        assert_eq!(old.len(), 0, "consumido mesmo expirado");
        // Fallback: o motor é substituído inteiro -- um tracker
        // novo (motor novo) não conhece submits do anterior.
        let mut replaced = AuPendingTracker::new(512, Duration::from_secs(10));
        assert_eq!(
            replaced.resolve(Some(61), at(1)),
            None,
            "motor substituído não vaza submits"
        );
        replaced.record_submit(62, at(1));
        assert_eq!(replaced.resolve(Some(62), at(2)), Some(62));
    }

    #[test]
    fn r5_va_tagged_output_keeps_token_and_cost_from_origin() {
        // A submetido, depois B; B sai (com chegada observada)
        // antes de A; A sai sem chegada observada: o token é o da
        // ORIGEM em cada um, e o custo só existe com chegada.
        let step = 16_666_667u64;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut va = VaInFlight::new(512, Duration::from_secs(10));
        va.record_push_tagged(0, at(0), Some(71));
        va.record_push_tagged(step, at(16), Some(72));
        assert!(va.record_arrival(step, at(24)));
        assert_eq!(
            va.take_output_tagged(Some(step), at(30)),
            (Some(72), Some(Duration::from_millis(8))),
            "B: token e custo de B, idade de chegada"
        );
        assert_eq!(
            va.take_output_tagged(Some(0), at(40)),
            (Some(71), None),
            "A sem chegada observada: identidade sim, custo não"
        );
        assert_eq!(va.take_output_tagged(None, at(40)), (None, None));
        assert_eq!(va.take_output_tagged(Some(9 * step), at(40)), (None, None));
        // Duplicado: nenhum dos dois resolve.
        va.record_push_tagged(5 * step, at(50), Some(81));
        va.record_push_tagged(5 * step, at(50), Some(82));
        assert!(va.record_arrival(5 * step, at(55)));
        assert_eq!(va.take_output_tagged(Some(5 * step), at(56)), (None, None));
    }
}
