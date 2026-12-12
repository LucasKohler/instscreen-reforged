//! Hardware H.264 via Media Foundation (NVENC/AMF/QuickSync behind one API), fed D3D11 NV12
//! textures directly (regra 2 do PRD). Runs its own thread; frames are dropped, never queued (N10).

pub(crate) use crate::media::encoder::*;

use anyhow::{Context, Result, anyhow, bail};
use std::collections::VecDeque;
use std::sync::atomic::{
    AtomicBool, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release,
};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::audio::ComGuard;
use crate::gpu::SendCom;
use crate::media::h264::{
    classify_sps_profile, is_constrained_high_4_2, parse_sps_profile, profile_level_id,
};

/// RAII wrapper for `MFStartup`/`MFShutdown`.
pub(crate) struct MfGuard;
impl MfGuard {
    pub(crate) fn init() -> windows::core::Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)? };
        Ok(Self)
    }
}
impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

#[derive(Default)]
struct Pending {
    bitrate: Option<u32>,
    keyframe: bool,
}

enum EncMsg {
    Frame(Arc<SendCom<ID3D11Texture2D>>, i64),
    Event(u32),
    EventErr(windows::core::Error),
    Stop,
}

pub struct Encoder {
    tx: Option<Sender<EncMsg>>,
    queued: Arc<AtomicUsize>,
    pending: Arc<Mutex<Pending>>,
    has_pending: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub name: String,
    pub dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl Encoder {
    pub fn start(
        device: &ID3D11Device,
        cfg: EncoderConfig,
        mut on_output: impl FnMut(EncodedFrame) + Send + 'static,
    ) -> Result<Self> {
        let (tx, rx) = channel::<EncMsg>();
        let queued = Arc::new(AtomicUsize::new(0));
        let pending = Arc::new(Mutex::new(Pending::default()));
        let has_pending = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let device = SendCom(device.clone());
        let (ready_tx, ready_rx) = sync_channel::<Result<String>>(1);
        let (p2, hp2, stop2, q2, ev_tx) = (
            pending.clone(),
            has_pending.clone(),
            stop.clone(),
            queued.clone(),
            tx.clone(),
        );
        let thread = std::thread::Builder::new()
            .name("instscreen-encoder".into())
            .spawn(move || {
                let device = device;
                crate::prio::below_normal("Capture");
                let _com = ComGuard::init();
                let _mf = match MfGuard::init() {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.into()));
                        return;
                    }
                };
                let mft = match Mft::new(&device.0, cfg) {
                    Ok(m) => {
                        let _ = ready_tx.send(Ok(m.name.clone()));
                        m
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // Dedicated blocking event pump: wakes the encoder immediately via GetEvent(0)
                // instead of 1 ms (really 15.6 ms on Windows) polling sleeps.
                let ev_gen = SendCom(mft.events.clone());
                let ev_stop = stop2.clone();
                let _pump = std::thread::Builder::new()
                    .name("instscreen-mf-ev".into())
                    .spawn(move || {
                        crate::prio::below_normal("Capture");
                        let _com = ComGuard::init();
                        let ev_gen = ev_gen;
                        loop {
                            match unsafe {
                                ev_gen.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                            } {
                                Ok(ev) => match unsafe { ev.GetType() } {
                                    Ok(ty) => {
                                        if ev_tx.send(EncMsg::Event(ty)).is_err() {
                                            break;
                                        }
                                        if ty == METransformDrainComplete.0 as u32 {
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        if !ev_stop.load(Relaxed) {
                                            let _ = ev_tx.send(EncMsg::EventErr(e));
                                        }
                                        break;
                                    }
                                },
                                Err(e) => {
                                    if !ev_stop.load(Relaxed) {
                                        let _ = ev_tx.send(EncMsg::EventErr(e));
                                    }
                                    break;
                                }
                            }
                        }
                    });
                if let Err(e) = mft.run(cfg, rx, &q2, p2, &hp2, &stop2, &mut on_output) {
                    eprintln!("[encoder] parou: {e:#}");
                }
                // `mft` drops BEFORE `_mf` (IMFTransform::Shutdown unblocks any pending GetEvent(0)).
                drop(mft);
            })?;
        let name = ready_rx
            .recv()
            .map_err(|_| anyhow!("encoder thread died"))??;
        Ok(Self {
            tx: Some(tx),
            queued,
            pending,
            has_pending,
            stop,
            thread: Some(thread),
            name,
            dropped: Default::default(),
        })
    }

    /// Non-blocking: at most 2 frames ever wait for the encoder (PRD: "fila de 1 a 2").
    pub(crate) fn push(&self, tex: Arc<SendCom<ID3D11Texture2D>>, capture_time: i64) {
        if let Some(tx) = &self.tx {
            if self.queued.load(Relaxed) >= 2 {
                self.dropped.fetch_add(1, Relaxed);
                return;
            }
            self.queued.fetch_add(1, Relaxed);
            if tx.send(EncMsg::Frame(tex, capture_time)).is_err() {
                self.queued.fetch_sub(1, Relaxed);
            }
        }
    }

    pub fn set_bitrate(&self, bps: u32) {
        self.pending.lock().unwrap().bitrate = Some(bps);
        self.has_pending.store(true, Release);
    }

    pub fn force_keyframe(&self) {
        self.pending.lock().unwrap().keyframe = true;
        self.has_pending.store(true, Release);
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(EncMsg::Stop);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Mft {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    _manager: IMFDXGIDeviceManager,
    name: String,
    in_id: u32,
    out_id: u32,
}

fn var_u32(v: u32) -> VARIANT {
    use windows::Win32::System::Variant::*;
    let mut var = VARIANT::default();
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = v;
    }
    var
}

pub(crate) fn var_bool(v: bool) -> VARIANT {
    use windows::Win32::System::Variant::*;
    let mut var = VARIANT::default();
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = windows::Win32::Foundation::VARIANT_BOOL(if v { -1 } else { 0 });
    }
    var
}

pub(crate) fn set_codec(codec: &ICodecAPI, key: &GUID, v: VARIANT) {
    unsafe {
        let _ = codec.SetValue(key, &v);
    }
}

/// Preference between `MF_MT_MPEG2_PROFILE` values an MFT advertises.
/// `eAVEncH264VProfile_UCConstrainedHigh` (257) is the Constrained High
/// the spec asks for (its SPS should carry the `0x0c` constraint bits,
/// `640c2a`); plain `eAVEncH264VProfile_High` (100) is the fallback every
/// HW encoder accepts but emits `64002a`. Anything else ranks last.
fn mf_h264_profile_rank(profile: u32) -> u8 {
    if profile == eAVEncH264VProfile_UCConstrainedHigh.0 as u32 {
        2
    } else if profile == eAVEncH264VProfile_High.0 as u32 {
        1
    } else {
        0
    }
}

/// Output-type attempts for encoder init, best first, as
/// `(MF_MT_MPEG2_PROFILE, MF_MT_MPEG2_LEVEL)` pairs (`42` only when the mode
/// fits level 4.2). Constrained High (257) at 42 is always tried first
/// with a real `SetOutputType`, regardless of enumeration (diagnostic
/// only: the R2 bench enumerated `[77]` yet accepted 257) and of
/// CodecAPI (never consulted for the profile). Each attempt's HRESULT
/// is logged in `init_one`; plain High is the honest fallback.
fn mf_profile_attempts(level_4_2: bool) -> Vec<(u32, Option<u32>)> {
    let uc = eAVEncH264VProfile_UCConstrainedHigh.0 as u32;
    let high = eAVEncH264VProfile_High.0 as u32;
    let level = level_4_2.then_some(42);
    let mut attempts = vec![(uc, level)];
    if level.is_some() {
        attempts.push((uc, None));
    }
    attempts.push((high, level));
    if level.is_some() {
        attempts.push((high, None));
    }
    attempts
}

/// `0x%08x` rendering of a `windows::core::Error` HRESULT, for the
/// per-attempt bench log (the raw code, not just the message text).
fn mf_hresult(e: &windows::core::Error) -> String {
    format!("0x{:08x}", e.code().0 as u32)
}

/// Non-zero `MF_MT_MPEG2_PROFILE` values among the MFT's enumerated H.264
/// output types. Best effort and diagnostic only: logged next to every
/// attempt so the bench can show 257 was tried despite the enumeration,
/// but never used to gate `mf_profile_attempts` (R2). Zero entries are
/// partial/generic types that say nothing about supported profiles.
unsafe fn mf_enumerated_h264_profiles(mft: &IMFTransform, out_id: u32) -> Vec<u32> {
    let mut profiles = Vec::new();
    unsafe {
        for i in 0..32u32 {
            let Ok(t) = mft.GetOutputAvailableType(out_id, i) else {
                break;
            };
            if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_H264) {
                continue;
            }
            let profile = t.GetUINT32(&MF_MT_MPEG2_PROFILE).unwrap_or(0);
            if profile != 0 {
                profiles.push(profile);
            }
        }
    }
    profiles
}

/// `(index, MF_MT_MPEG2_PROFILE)` for every enumerated H.264 output type,
/// including profile 0 (partial/generic types, ranked last). Unlike
/// `mf_enumerated_h264_profiles` (diagnostic only), the index is kept so
/// the stream-change renegotiation can fetch the MFT-provided type
/// object back for its enumerated fallback candidates. Best effort.
unsafe fn mf_enumerated_h264_types(mft: &IMFTransform, out_id: u32) -> Vec<(u32, u32)> {
    let mut types = Vec::new();
    unsafe {
        for i in 0..32u32 {
            let Ok(t) = mft.GetOutputAvailableType(out_id, i) else {
                break;
            };
            if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_H264) {
                continue;
            }
            types.push((i, t.GetUINT32(&MF_MT_MPEG2_PROFILE).unwrap_or(0)));
        }
    }
    types
}

/// Fully built H.264 output type for one profile attempt: every attribute
/// `init_one` sets on its output type (major/subtype, avg bitrate, frame
/// size/rate, interlace, matrix, range, profile, optional level), so a
/// renegotiation attempt asks the MFT for exactly the complete type shape
/// the SDK contract expects and init already proved acceptable.
fn mf_full_h264_output_type(
    cfg: &EncoderConfig,
    profile: u32,
    level: Option<u32>,
) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let fps = cfg.fps.max(1);
        let frame_size = ((cfg.width as u64) << 32) | cfg.height as u64;
        let frame_rate = ((fps as u64) << 32) | 1;
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        t.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
        if let Some(level) = level {
            t.SetUINT32(&MF_MT_MPEG2_LEVEL, level)?;
        }
        Ok(t)
    }
}

/// One candidate for renegotiating the output type after
/// `MF_E_TRANSFORM_STREAM_CHANGE`: a fully constructed type (the same
/// attribute set `init_one` builds) or an MFT-enumerated type object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MfRenegCandidate {
    Full { profile: u32, level: Option<u32> },
    Enumerated { index: u32, profile: u32 },
}

/// Candidate order for stream-change renegotiation, best first (pure
/// ordering, unit-tested without a driver): the full attempts in the
/// same defensive order as init (`mf_profile_attempts`: Constrained
/// High 257/42 first when the mode fits level 4.2, then 257 without an
/// explicit level, plain High...) come first, and only then the
/// MFT-enumerated types, best profile rank first (ties by enumeration
/// index). A partial enumeration that lists only Main (77), as on the
/// RTX bench, therefore never pre-empts a full 257 attempt: Main is a
/// last resort, tried only after every full attempt was refused, so a
/// downgrade is a logged decision and never the silent pick of the
/// first/best enumerated type. This ordering is a simulation of the
/// attempt sequence; whether a real driver accepts a candidate is
/// proven only by the logged `SetOutputType` HRESULT in
/// `renegotiate_output` and the SPS bytes of the first AU afterwards.
fn mf_stream_change_candidates(
    level_4_2: bool,
    enumerated: &[(u32, u32)],
) -> Vec<MfRenegCandidate> {
    let mut enumerated = enumerated.to_vec();
    enumerated.sort_by(|&(i1, p1), &(i2, p2)| {
        mf_h264_profile_rank(p2)
            .cmp(&mf_h264_profile_rank(p1))
            .then_with(|| i1.cmp(&i2))
    });
    let mut candidates: Vec<MfRenegCandidate> = mf_profile_attempts(level_4_2)
        .into_iter()
        .map(|(profile, level)| MfRenegCandidate::Full { profile, level })
        .collect();
    candidates.extend(
        enumerated
            .into_iter()
            .map(|(index, profile)| MfRenegCandidate::Enumerated { index, profile }),
    );
    candidates
}

/// Tries `candidates` in order through `try_one`, returning the 0-based
/// index of the first accepted candidate, or the last error on
/// exhaustion (`None` only for an empty candidate list). The
/// orchestration itself is pure and fakeable in tests; with a real MFT
/// `try_one` is one `SetOutputType` attempt and its error is the
/// HRESULT of that attempt, so exhaustion surfaces the final refusal
/// instead of being silently dropped.
fn mf_first_accepted<E>(
    candidates: &[MfRenegCandidate],
    mut try_one: impl FnMut(&MfRenegCandidate) -> Result<(), E>,
) -> Result<usize, Option<E>> {
    let mut last_err = None;
    for (idx, candidate) in candidates.iter().enumerate() {
        match try_one(candidate) {
            Ok(()) => return Ok(idx),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err)
}

impl Mft {
    fn new(device: &ID3D11Device, cfg: EncoderConfig) -> Result<Self> {
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let output = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut acts,
                &mut count,
            )?;
            if count == 0 || acts.is_null() {
                // shortcut: no software fallback yet (N4 says it must be explicit + warned).
                bail!("nenhum encoder H.264 de hardware encontrado nesta GPU");
            }
            let list = std::slice::from_raw_parts_mut(acts, count as usize);
            let candidates: Vec<IMFActivate> = list.iter_mut().filter_map(|a| a.take()).collect();
            CoTaskMemFree(Some(acts as _));

            // Dual-GPU laptops expose one HW MFT per adapter: try each until one accepts our D3D11 device.
            let mut last_err = anyhow!("nenhum encoder H.264 de hardware aceitou a GPU");
            for act in candidates {
                match Self::init_one(&act, device, cfg) {
                    Ok(m) => return Ok(m),
                    Err(e) => last_err = e,
                }
            }
            Err(last_err)
        }
    }

    unsafe fn init_one(
        act: &IMFActivate,
        device: &ID3D11Device,
        cfg: EncoderConfig,
    ) -> Result<Self> {
        unsafe {
            let mut name = String::from("encoder de hardware");
            let mut pw = windows::core::PWSTR::null();
            let mut len = 0;
            if act
                .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut len)
                .is_ok()
            {
                name = pw.to_string().unwrap_or(name);
                CoTaskMemFree(Some(pw.0 as _));
            }

            let mft: IMFTransform = act.ActivateObject()?;
            // Ensure async MFT worker threads are shut down cleanly if setup fails halfway.
            struct ShutdownOnErr(Option<IMFTransform>);
            impl Drop for ShutdownOnErr {
                fn drop(&mut self) {
                    if let Some(m) = self.0.take() {
                        unsafe {
                            if let Ok(s) = m.cast::<IMFShutdown>() {
                                let _ = s.Shutdown();
                            }
                        }
                    }
                }
            }
            let mut guard = ShutdownOnErr(Some(mft));
            let mft = guard.0.as_ref().unwrap();

            let attrs = mft.GetAttributes()?;
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            let events: IMFMediaEventGenerator = mft.cast().context("encoder não é assíncrono")?;

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("encoder recusou o device D3D11")?;

            let (mut in_id, mut out_id) = (0u32, 0u32);
            if mft
                .GetStreamIDs(
                    std::slice::from_mut(&mut in_id),
                    std::slice::from_mut(&mut out_id),
                )
                .is_err()
            {
                in_id = 0;
                out_id = 0;
            }

            let fps = cfg.fps.max(1);
            let codec: Option<ICodecAPI> = mft.cast().ok();
            if let Some(c) = &codec {
                set_codec(c, &CODECAPI_AVLowLatencyMode, var_bool(true));
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonRateControlMode,
                    var_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                set_codec(c, &CODECAPI_AVEncCommonMeanBitRate, var_u32(cfg.bitrate));
                // VBV of 2 frames, in bytes (this codec API's BufferSize unit), so
                // burst size stays predictable and WebRTC pacing does not bloat.
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonMaxBitRate,
                    var_u32(cfg.bitrate.saturating_mul(5) / 4),
                );
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonBufferSize,
                    var_u32(vbv_buffer_bytes(cfg.bitrate, fps)),
                );
                // No periodic GOP from the driver (effectively never): the IdrGate
                // in `run` owns on-demand keyframes plus the ~10 s safety IDR.
                set_codec(
                    c,
                    &CODECAPI_AVEncMPVGOPSize,
                    var_u32(fps.saturating_mul(3600)),
                );
                set_codec(c, &CODECAPI_AVEncMPVDefaultBPictureCount, var_u32(0u32));
                set_codec(
                    c,
                    &CODECAPI_AVEncCommonQualityVsSpeed,
                    var_u32(
                        std::env::var("INSTSCREEN_QVS")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(50),
                    ),
                );
            }

            let frame_size = ((cfg.width as u64) << 32) | cfg.height as u64;
            let frame_rate = ((fps as u64) << 32) | 1;

            // Try UCConstrainedHigh (257) at level 42 first (CABAC, no
            // B-frames via DefaultBPictureCount=0 above; MF levels are
            // level_idc*10, modes above 4.2 leave the level to the
            // driver). Every attempt is a real `SetOutputType` logged
            // with its HRESULT; acceptance alone does not prove the SPS
            // (see the first-AU classification in `run`). No SPS
            // rewriting: a refused 257 falls back to plain High as-is.
            let enumerated = mf_enumerated_h264_profiles(mft, out_id);
            let attempts = mf_profile_attempts(level_4_2_fits(cfg.width, cfg.height, fps));
            let total = attempts.len();
            let mut accepted: Option<(u32, Option<u32>)> = None;
            let mut last_err: Option<windows::core::Error> = None;
            for (idx, &(profile, level)) in attempts.iter().enumerate() {
                // Fresh complete type per attempt, built by the same
                // constructor the stream-change renegotiation reuses.
                let out_t = match mf_full_h264_output_type(&cfg, profile, level) {
                    Ok(t) => t,
                    Err(e) => {
                        eprintln!(
                            "[encoder] {name}: perfil MF tentativa {}/{} profile={profile} level={level:?} enumerados={enumerated:?} construcao=ERR HRESULT={} ({e})",
                            idx + 1,
                            total,
                            mf_hresult(&e)
                        );
                        last_err = Some(e);
                        continue;
                    }
                };
                match mft.SetOutputType(out_id, &out_t, 0) {
                    Ok(()) => {
                        eprintln!(
                            "[encoder] {name}: perfil MF tentativa {}/{} profile={profile} level={level:?} enumerados={enumerated:?} SetOutputType=OK HRESULT=0x00000000",
                            idx + 1,
                            total
                        );
                        accepted = Some((profile, level));
                        break;
                    }
                    Err(e) => {
                        eprintln!(
                            "[encoder] {name}: perfil MF tentativa {}/{} profile={profile} level={level:?} enumerados={enumerated:?} SetOutputType=ERR HRESULT={} ({e})",
                            idx + 1,
                            total,
                            mf_hresult(&e)
                        );
                        last_err = Some(e);
                    }
                }
            }
            let (accepted_profile, accepted_level) = accepted.ok_or_else(|| {
                last_err.map_or_else(
                    || anyhow!("SetOutputType H.264 recusado por todos os perfis"),
                    |e| anyhow!(e).context("SetOutputType H.264"),
                )
            })?;
            eprintln!(
                "[encoder] {name}: perfil MF aceito profile={accepted_profile} level={accepted_level:?} enumerados={enumerated:?} (SPS real no primeiro AU)"
            );

            let in_t = MFCreateMediaType()?;
            in_t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_t.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            in_t.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
            in_t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            in_t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            mft.SetInputType(in_id, &in_t, 0)
                .context("SetInputType NV12")?;

            mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                mft: guard.0.take().unwrap(),
                events,
                codec,
                _manager: manager,
                name,
                in_id,
                out_id,
            })
        }
    }

    fn sequence_header(&self) -> Option<Vec<u8>> {
        unsafe {
            let t = self.mft.GetOutputCurrentType(self.out_id).ok()?;
            let size = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
            if size == 0 {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None)
                .ok()?;
            Some(buf)
        }
    }

    /// Renegotiates the output type after `MF_E_TRANSFORM_STREAM_CHANGE`,
    /// mirroring the defensive profile order of `init_one` and reusing
    /// its complete-type constructor (`mf_full_h264_output_type`): fully
    /// built types first (257/42 when level 4.2 fits, then 257, then
    /// plain High; see `mf_stream_change_candidates`), each a real
    /// `SetOutputType` logged with its HRESULT, and only after all of
    /// those were refused the MFT-enumerated types (best rank first). An
    /// enumeration listing only Main (77) thus cannot silently downgrade
    /// the stream: Main is attempted last, after logged 257/100 refusals.
    /// Exhaustion is an explicit error, not a silent stall: when no
    /// candidate is accepted this returns `Err` carrying the last
    /// attempt's HRESULT (every attempt already logged), and the caller
    /// propagates it with `?` so the encoder stops loudly instead of
    /// waiting for a HaveOutput the MFT may never send while it still
    /// awaits an output type.
    fn renegotiate_output(&self, cfg: &EncoderConfig) -> Result<()> {
        let enumerated = unsafe { mf_enumerated_h264_types(&self.mft, self.out_id) };
        let fps = cfg.fps.max(1);
        let candidates =
            mf_stream_change_candidates(level_4_2_fits(cfg.width, cfg.height, fps), &enumerated);
        let total = candidates.len();
        let mut attempt_no = 0usize;
        let accepted = mf_first_accepted(&candidates, |candidate| -> windows::core::Result<()> {
            attempt_no += 1;
            let attempt = || -> windows::core::Result<()> {
                unsafe {
                    match *candidate {
                        MfRenegCandidate::Full { profile, level } => {
                            let t = mf_full_h264_output_type(cfg, profile, level)?;
                            self.mft.SetOutputType(self.out_id, &t, 0)
                        }
                        MfRenegCandidate::Enumerated { index, .. } => {
                            let t = self.mft.GetOutputAvailableType(self.out_id, index)?;
                            self.mft.SetOutputType(self.out_id, &t, 0)
                        }
                    }
                }
            };
            let result = attempt();
            match &result {
                Ok(()) => {
                    eprintln!(
                        "[encoder] renegociacao MF aceita tentativa {attempt_no}/{total} candidato={candidate:?} enumerados={enumerated:?} SetOutputType=OK HRESULT=0x00000000"
                    );
                }
                Err(e) => {
                    eprintln!(
                        "[encoder] renegociacao MF tentativa {attempt_no}/{total} candidato={candidate:?} enumerados={enumerated:?} SetOutputType=ERR HRESULT={} ({e})",
                        mf_hresult(e)
                    );
                }
            }
            result
        });
        match accepted {
            Ok(_) => Ok(()),
            Err(last_err) => {
                eprintln!(
                    "[encoder] renegociacao MF falhou: nenhum candidato aceito enumerados={enumerated:?}"
                );
                Err(last_err.map_or_else(
                    || anyhow!("renegociacao MF sem candidatos de saida"),
                    |e| anyhow!(e).context("renegociacao MF: nenhum SetOutputType aceito"),
                ))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        mut cfg: EncoderConfig,
        rx: Receiver<EncMsg>,
        queued: &AtomicUsize,
        pending: Arc<Mutex<Pending>>,
        has_pending: &AtomicBool,
        stop: &AtomicBool,
        on_output: &mut dyn FnMut(EncodedFrame),
    ) -> Result<()> {
        let duration = 10_000_000 / cfg.fps.max(1) as i64;
        // Keeps the NV12 ring Arc alive until the encoder returns the matching output sample.
        let mut in_flight: VecDeque<(i64, Instant, Arc<SendCom<ID3D11Texture2D>>)> =
            Default::default();
        let mut ready_frames: VecDeque<(Arc<SendCom<ID3D11Texture2D>>, i64)> = Default::default();
        let mut draining = false;
        let mut drain_deadline: Option<Instant> = None;
        let mut submitted_any = false;
        let mut seq_header: Option<Vec<u8>> = None;
        let mut sps_logged = false;
        let mut need = 0u32;
        // One gate per encoder/layer: every force_keyframe caller (all viewers'
        // PLI/FIR, the local preview) coalesces here; safety comes from the
        // gate too, and its clock restarts only on emitted IDRs (below).
        let mut idr = IdrGate::new();
        let idr_t0 = Instant::now();

        let start_drain = |draining: &mut bool, deadline: &mut Option<Instant>| {
            if !*draining {
                *draining = true;
                *deadline = Some(Instant::now() + Duration::from_secs(1));
                unsafe {
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                }
            }
        };

        let feed_ready =
            |cfg: &mut EncoderConfig,
             need: &mut u32,
             ready_frames: &mut VecDeque<(Arc<SendCom<ID3D11Texture2D>>, i64)>,
             in_flight: &mut VecDeque<(i64, Instant, Arc<SendCom<ID3D11Texture2D>>)>,
             submitted_any: &mut bool,
             idr: &mut IdrGate,
             idr_t0: Instant|
             -> Result<()> {
                while *need > 0
                    && let Some((tex, ts)) = ready_frames.pop_front()
                {
                    *need -= 1;
                    if has_pending.swap(false, Acquire) {
                        let p = std::mem::take(&mut *pending.lock().unwrap());
                        if p.keyframe {
                            idr.request();
                        }
                        if let Some(c) = &self.codec
                            && let Some(b) = p.bitrate
                        {
                            cfg.bitrate = b;
                            set_codec(c, &CODECAPI_AVEncCommonMeanBitRate, var_u32(b));
                            set_codec(
                                c,
                                &CODECAPI_AVEncCommonMaxBitRate,
                                var_u32(b.saturating_mul(5) / 4),
                            );
                            set_codec(
                                c,
                                &CODECAPI_AVEncCommonBufferSize,
                                var_u32(vbv_buffer_bytes(b, cfg.fps.max(1))),
                            );
                        }
                    }
                    // Gate check per fed frame: pending requests coalesced above
                    // and the ~10 s safety force both land only here, at most
                    // one approved IDR per second since the last emission.
                    if idr.poll(idr_t0.elapsed().as_millis() as u64)
                        && let Some(c) = &self.codec
                    {
                        set_codec(c, &CODECAPI_AVEncVideoForceKeyFrame, var_u32(1u32));
                    }
                    unsafe {
                        let buf =
                            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &tex.0, 0, false)?;
                        let sample = MFCreateSample()?;
                        sample.AddBuffer(&buf)?;
                        sample.SetSampleTime(ts)?;
                        sample.SetSampleDuration(duration)?;
                        self.mft.ProcessInput(self.in_id, &sample, 0)?;
                    }
                    *submitted_any = true;
                    in_flight.push_back((ts, Instant::now(), tex));
                    if in_flight.len() > 16 {
                        in_flight.pop_front();
                    }
                }
                Ok(())
            };

        loop {
            if stop.load(Relaxed) && !draining {
                if !submitted_any {
                    return Ok(()); // never submitted a frame: some HW MFTs never emit DrainComplete
                }
                start_drain(&mut draining, &mut drain_deadline);
            }
            if drain_deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(());
            }

            if !draining {
                feed_ready(
                    &mut cfg,
                    &mut need,
                    &mut ready_frames,
                    &mut in_flight,
                    &mut submitted_any,
                    &mut idr,
                    idr_t0,
                )?;
            }

            let wait = match drain_deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => Duration::from_millis(50),
            };
            let msg = match rx.recv_timeout(wait) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };

            match msg {
                EncMsg::Stop => {
                    if !submitted_any {
                        return Ok(());
                    }
                    start_drain(&mut draining, &mut drain_deadline);
                }
                EncMsg::Frame(tex, ts) => {
                    queued.fetch_sub(1, Relaxed);
                    if !draining {
                        if ready_frames.len() >= 2 {
                            ready_frames.pop_front();
                        }
                        ready_frames.push_back((tex, ts));
                    }
                }
                EncMsg::EventErr(e) => return Err(e.into()),
                EncMsg::Event(ty) => match ty {
                    t if t == METransformNeedInput.0 as u32 => {
                        if !draining {
                            need += 1;
                        }
                    }
                    t if t == METransformHaveOutput.0 as u32 => {
                        let mut out = [MFT_OUTPUT_DATA_BUFFER {
                            dwStreamID: self.out_id,
                            ..Default::default()
                        }];
                        let mut status = 0u32;
                        let r = unsafe { self.mft.ProcessOutput(0, &mut out, &mut status) };
                        let [o] = out;
                        drop(std::mem::ManuallyDrop::into_inner(o.pEvents));
                        let sample = std::mem::ManuallyDrop::into_inner(o.pSample);
                        if let Err(e) = r {
                            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                                // Encoder renegotiated; drop cached SPS/PPS and
                                // renegotiate in init's defensive order (full
                                // 257/42 first, enumerated types only after
                                // logged refusals -- never a silent downgrade
                                // to the first enumerated type, which on this
                                // RTX lists only Main). If no candidate is
                                // accepted, `renegotiate_output` returns Err
                                // (every attempt logged) and we propagate it:
                                // explicit failure instead of stalling on a
                                // HaveOutput that may never come while the
                                // MFT still awaits an output type.
                                seq_header = None;
                                sps_logged = false;
                                self.renegotiate_output(&cfg)?;
                                continue;
                            }
                            return Err(e.into());
                        }
                        let Some(sample) = sample else { continue };
                        let (data, ts, key) = unsafe {
                            let buf = sample.ConvertToContiguousBuffer()?;
                            let mut ptr = std::ptr::null_mut();
                            let mut len = 0u32;
                            buf.Lock(&mut ptr, None, Some(&mut len))?;
                            let slice = if !ptr.is_null() && len > 0 {
                                std::slice::from_raw_parts(ptr, len as usize)
                            } else {
                                &[]
                            };
                            let ts = sample.GetSampleTime().unwrap_or(0);
                            let key =
                                sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1;
                            let data: Arc<[u8]> = if key && !slice.is_empty() && !has_sps(slice) {
                                if seq_header.is_none() {
                                    seq_header = self.sequence_header();
                                }
                                if let Some(h) = &seq_header {
                                    let mut v = Vec::with_capacity(h.len() + slice.len());
                                    v.extend_from_slice(h);
                                    v.extend_from_slice(slice);
                                    Arc::from(v)
                                } else {
                                    Arc::from(slice)
                                }
                            } else {
                                Arc::from(slice)
                            };
                            buf.Unlock()?;
                            (data, ts, key)
                        };
                        // First SPS-bearing AU: classify the bytes the
                        // driver actually emitted, not the profile that
                        // was requested above (accepting UCConstrainedHigh
                        // does not prove the SPS carries the 0x0c bits, and
                        // a 257 refusal + High fallback must stay visible
                        // as plain High `64002a`).
                        if !sps_logged && let Some((p, c, l)) = parse_sps_profile(&data) {
                            sps_logged = true;
                            eprintln!(
                                "[encoder] primeiro AU: SPS {:06x} perfil {p} (constraints {c:#04x}, nível {l}) — {}{}",
                                profile_level_id(p, c, l),
                                classify_sps_profile(p, c).label(),
                                if is_constrained_high_4_2(p, c, l) {
                                    " — Constrained High 4.2 (spec)"
                                } else {
                                    ""
                                }
                            );
                        }
                        let encode_ms = in_flight
                            .iter()
                            .position(|(t, _, _)| *t == ts)
                            .map(|i| {
                                let (_, start, _) = in_flight.remove(i).unwrap();
                                for _ in 0..i {
                                    in_flight.pop_front();
                                }
                                start.elapsed().as_secs_f32() * 1000.0
                            })
                            .unwrap_or(0.0);
                        if !data.is_empty() {
                            // The gate clock restarts here, at emission -- and
                            // only on a real IDR slice, not MF's generic
                            // CleanPoint flag. An IDR the driver emits on its
                            // own (bitrate change, scene change) also lands
                            // here, so the 1 s window is measured from it.
                            idr.note_emitted(idr_t0.elapsed().as_millis() as u64, has_idr(&data));
                            on_output(EncodedFrame {
                                data,
                                capture_time: ts,
                                keyframe: key,
                                encode_ms,
                            });
                        }
                    }
                    t if t == METransformDrainComplete.0 as u32 => return Ok(()),
                    _ => {}
                },
            }
        }
    }
}

impl Drop for Mft {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UC: u32 = eAVEncH264VProfile_UCConstrainedHigh.0 as u32;
    const HIGH: u32 = eAVEncH264VProfile_High.0 as u32;

    #[test]
    fn mf_profile_rank_prefers_constrained_high_over_plain_high() {
        assert_eq!(UC, 257);
        assert_eq!(HIGH, 100);
        assert!(mf_h264_profile_rank(UC) > mf_h264_profile_rank(HIGH));
        assert!(mf_h264_profile_rank(HIGH) > mf_h264_profile_rank(66));
        assert_eq!(mf_h264_profile_rank(0), 0);
    }

    /// R2 regression (R1 bench, RTX 4070 Ti): enumeration returned only
    /// `[77]`, R1 skipped 257 entirely, yet the also-unlisted 100 was
    /// accepted. The attempt list therefore takes no enumeration input:
    /// 257/42 is always first and `init_one` proves it with a real
    /// `SetOutputType` (logging each attempt's HRESULT), falling back to
    /// plain High only after a logged refusal.
    #[test]
    fn mf_attempts_always_try_257_level_42_first() {
        assert_eq!(
            mf_profile_attempts(true),
            vec![(UC, Some(42)), (UC, None), (HIGH, Some(42)), (HIGH, None)]
        );
        assert_eq!(mf_profile_attempts(true)[0], (257, Some(42)));
        // Above 4.2 the driver picks the level: no explicit level anywhere,
        // but 257 is still tried before plain High.
        assert_eq!(mf_profile_attempts(false), vec![(UC, None), (HIGH, None)]);
    }

    /// Stream-change renegotiation with a *simulated* partial enumeration
    /// (fake data, no driver): the RTX bench enumerated only Main (77)
    /// yet accepted 257 at init. The candidate list must still try the
    /// full Constrained High 257/42 type first and treat the enumerated
    /// Main as a last resort -- picking the best/first enumerated type
    /// (the old renegotiation branch) silently downgraded to Main. This
    /// proves the attempt *order* and the 257/42 preservation only;
    /// acceptance by a real driver is proven solely by the logged
    /// `SetOutputType` HRESULT in `renegotiate_output` and by the SPS
    /// of the first AU emitted afterwards, never by this test.
    #[test]
    fn mf_stream_change_partial_enumeration_keeps_constrained_high_first() {
        let full = |profile, level| MfRenegCandidate::Full { profile, level };
        let enumerated = |index, profile| MfRenegCandidate::Enumerated { index, profile };
        assert_eq!(UC, 257);
        assert_eq!(
            mf_stream_change_candidates(true, &[(0, 77)]),
            vec![
                full(UC, Some(42)),
                full(UC, None),
                full(HIGH, Some(42)),
                full(HIGH, None),
                enumerated(0, 77),
            ]
        );
    }

    #[test]
    fn mf_stream_change_enumerated_fallback_ranks_by_profile_then_index() {
        let candidates =
            mf_stream_change_candidates(false, &[(5, HIGH), (2, 77), (9, UC), (1, 66), (3, HIGH)]);
        // Above 4.2 the full attempts carry no explicit level, but 257 is
        // still first, before any enumerated fallback.
        assert!(matches!(
            candidates[0],
            MfRenegCandidate::Full {
                profile: UC,
                level: None
            }
        ));
        let enumerated: Vec<(u32, u32)> = candidates
            .iter()
            .filter_map(|c| match c {
                MfRenegCandidate::Enumerated { index, profile } => Some((*index, *profile)),
                MfRenegCandidate::Full { .. } => None,
            })
            .collect();
        assert_eq!(
            enumerated,
            vec![(9, UC), (3, HIGH), (5, HIGH), (1, 66), (2, 77)]
        );
    }

    #[test]
    fn mf_stream_change_without_enumeration_tries_only_full_types() {
        let full = |profile, level| MfRenegCandidate::Full { profile, level };
        assert_eq!(
            mf_stream_change_candidates(true, &[]),
            vec![
                full(UC, Some(42)),
                full(UC, None),
                full(HIGH, Some(42)),
                full(HIGH, None)
            ]
        );
        assert_eq!(
            mf_stream_change_candidates(false, &[]),
            vec![full(UC, None), full(HIGH, None)]
        );
    }

    /// Exhaustion/acceptance of the renegotiation *orchestration* (no
    /// driver): `mf_first_accepted` must try every candidate in
    /// `mf_stream_change_candidates` order, surface the last error when
    /// all are refused (which `renegotiate_output` turns into its
    /// explicit `Err` -- never a silently ignored `false`), and accept
    /// the enumerated Main only after every full attempt was refused.
    /// A fake closure proves this sequencing only; real acceptance is
    /// still the logged `SetOutputType` HRESULT against the actual MFT.
    #[test]
    fn mf_stream_change_exhaustion_returns_last_error_after_trying_all() {
        let candidates = mf_stream_change_candidates(true, &[(0, 77)]);
        let mut tried: Vec<MfRenegCandidate> = Vec::new();
        let result = mf_first_accepted(&candidates, |c| {
            tried.push(*c);
            Err::<(), u32>(0x8000_4001)
        });
        assert_eq!(result, Err(Some(0x8000_4001)));
        assert_eq!(tried, candidates);
    }

    #[test]
    fn mf_stream_change_fake_accepts_enumerated_main_only_last() {
        let candidates = mf_stream_change_candidates(true, &[(0, 77)]);
        let mut tried: Vec<MfRenegCandidate> = Vec::new();
        let result = mf_first_accepted(&candidates, |c| {
            tried.push(*c);
            match *c {
                MfRenegCandidate::Enumerated { profile: 77, .. } => Ok(()),
                _ => Err::<(), u32>(1),
            }
        });
        assert_eq!(result, Ok(candidates.len() - 1));
        assert_eq!(tried, candidates);
    }
}
