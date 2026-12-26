#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod conexao;
mod config;
mod loadgen;
mod media;
mod netcheck;
mod platform;
mod relay;
mod rtc;
mod session;
mod signal;
mod stats;
mod stun;
mod update;
mod video;
mod viewer;

// Platform-selected modules: the Windows implementation lives in `src/<name>.rs`, its Linux twin
// in `src/platform/linux/<name>.rs`. Both re-export the portable parts from `src/media/`, so
// every `crate::<name>::...` path resolves identically on both targets.
#[cfg(windows)]
mod audio;
#[cfg(target_os = "linux")]
#[path = "platform/linux/audio.rs"]
mod audio;
#[cfg(windows)]
mod audio_subtract;
#[cfg(windows)]
mod capture;
#[cfg(target_os = "linux")]
#[path = "platform/linux/capture.rs"]
mod capture;
#[cfg(target_os = "linux")]
#[path = "platform/linux/ctl.rs"]
mod ctl;
#[cfg(windows)]
mod decoder;
#[cfg(target_os = "linux")]
#[path = "platform/linux/decoder.rs"]
mod decoder;
#[cfg(windows)]
mod encoder;
#[cfg(target_os = "linux")]
#[path = "platform/linux/encoder.rs"]
mod encoder;
#[cfg(windows)]
mod gpu;
#[cfg(target_os = "linux")]
#[path = "platform/linux/gpu.rs"]
mod gpu;
#[cfg(target_os = "linux")]
#[path = "platform/linux/gst.rs"]
mod gst;
#[cfg(windows)]
mod pipeline;
#[cfg(target_os = "linux")]
#[path = "platform/linux/pipeline.rs"]
mod pipeline;
#[cfg(windows)]
mod playback;
#[cfg(target_os = "linux")]
#[path = "platform/linux/playback.rs"]
mod playback;
#[cfg(target_os = "linux")]
#[path = "platform/linux/portal.rs"]
mod portal;
#[cfg(windows)]
mod prio;
#[cfg(target_os = "linux")]
#[path = "platform/linux/prio.rs"]
mod prio;
#[cfg(target_os = "linux")]
#[path = "platform/linux/pw.rs"]
mod pw;
#[cfg(windows)]
mod webcam;
#[cfg(target_os = "linux")]
#[path = "platform/linux/webcam.rs"]
mod webcam;

#[cfg(test)]
mod prop_tests;

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use capture::Source;
use pipeline::{Preset, VideoPipeline};

struct Args(Vec<String>);

impl Args {
    fn flag(&self, name: &str) -> bool {
        self.0.iter().any(|a| a == name)
    }
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .position(|a| a == name)
            .and_then(|i| self.0.get(i + 1))
            .map(|s| s.as_str())
    }
    fn num(&self, name: &str, default: u32) -> Result<u32> {
        self.get(name)
            .map(|v| v.parse().with_context(|| format!("{name} inválido")))
            .unwrap_or(Ok(default))
    }
}

fn init_com() {
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(
            windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
        );
    }
}

fn pick_source(a: &Args) -> Result<Source> {
    // Linux: windows are chosen in the portal picker, not by title.
    #[cfg(target_os = "linux")]
    if a.get("--window").is_some() {
        return Ok(capture::portal_window_source());
    }
    if let Some(title) = a.get("--window") {
        return capture::windows_list()
            .into_iter()
            .find(|s| matches!(s, Source::Window { title: t, .. } if t.to_lowercase().contains(&title.to_lowercase())))
            .with_context(|| format!("nenhuma janela contém \"{title}\""));
    }
    let idx = a.num("--monitor", 0)? as usize;
    capture::monitors()
        .into_iter()
        .nth(idx)
        .with_context(|| format!("monitor {idx} não existe"))
}

/// First connected webcam when `--webcam`/`--webcam-only` is given
/// (etapa 3, 2.1): accompaniment beside the screen, or the share's
/// only track. `None` without either flag.
fn pick_webcam(a: &Args) -> Result<Option<Source>> {
    if !a.flag("--webcam") && !a.flag("--webcam-only") {
        return Ok(None);
    }
    webcam::list()
        .into_iter()
        .next()
        .with_context(|| "nenhuma webcam encontrada")
        .map(Some)
}

pub(crate) fn validate_preset(height: u32, fps: u32, kbps: u32) -> Result<Preset> {
    if !(144..=4320).contains(&height) {
        bail!("--height deve estar entre 144 e 4320");
    }
    if !(1..=240).contains(&fps) {
        bail!("--fps deve estar entre 1 e 240");
    }
    if !(200..=50_000).contains(&kbps) {
        bail!("--kbps deve estar entre 200 e 50000");
    }
    Ok(Preset { height, fps, kbps })
}

fn preset(a: &Args) -> Result<Preset> {
    let height = a.num("--height", 1080)?;
    let fps = a.num("--fps", 60)?;
    // Sem `--kbps`, o modo 1080p60 usa o alvo do preset (12 Mbps); os demais
    // modos mantêm o padrão histórico de 6 Mbps. Override explícito sempre vale.
    let kbps = if a.get("--kbps").is_some() {
        a.num("--kbps", 6000)?
    } else if height == 1080 && fps == 60 {
        12_000
    } else {
        6000
    };
    validate_preset(height, fps, kbps)
}

#[cfg(target_os = "linux")]
fn wait_for_pid(pid: u32) {
    // Same budget as the Windows `WaitForSingleObject(h, 5_000)`: poll until the process is gone.
    let deadline = Instant::now() + Duration::from_secs(5);
    // SAFETY: signal 0 only checks that the pid exists; nothing is delivered.
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn wait_for_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(h, 5_000);
            let _ = CloseHandle(h);
        }
    }
}

/// CP0: capture + encode to an .h264 file, with per-second stats.
fn bench(a: &Args) -> Result<()> {
    let src = pick_source(a)?;
    let p = preset(a)?;
    let secs = a.num("--seconds", 30)?;
    let out = a.get("--out").unwrap_or("teste.h264").to_string();
    let gpu = Arc::new(gpu::Gpu::new()?);
    let mut file = std::io::BufWriter::new(std::fs::File::create(&out)?);
    let (tx, rx) = std::sync::mpsc::channel::<Arc<[u8]>>();
    // Um arquivo .h264 só pode levar UM bitstream: grava apenas a camada
    // utilizável (a outra é produzida para a 1.2, nunca intercalada aqui).
    // Unselected until the pipeline reports its usable layer: the first
    // AU can arrive before `start` returns, and the dump must begin at a
    // decodable AU (IDR+SPS/PPS), never with reference-less P-frames.
    let usable = std::sync::Arc::new(crate::media::encoder::UsableLayer::new_unselected());
    let usable2 = usable.clone();
    let pipe = VideoPipeline::start(gpu, &src, p, true, move |f| {
        if usable2.accept_frame(f) {
            let _ = tx.send(f.data.clone());
        }
    })?;
    usable.select_initial(
        pipe.encoder_state
            .usable_layer()
            .unwrap_or(crate::media::encoder::Layer::High),
    );
    pipe.force_keyframe();
    println!(
        "bench: {} -> {}x{}@{} {} kbps, encoder: {}, {}s -> {out}",
        src.label(),
        pipe.out_w,
        pipe.out_h,
        p.fps,
        p.kbps,
        pipe.encoder.name,
        secs
    );
    let mut sampler = stats::Sampler::new(a.get("--stats-csv"))?;
    let end = Instant::now() + Duration::from_secs(secs as u64);
    let mut next = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end {
        while let Ok(d) = rx.try_recv() {
            file.write_all(&d)?;
        }
        if Instant::now() >= next {
            next += Duration::from_secs(1);
            // Titular caiu em runtime (Linux: VA-API -> software baixa):
            // encerrar o dump explicitamente em vez de seguir gravando.
            // O arquivo fica com um único bitstream coerente (o da camada
            // selecionada até aqui; o gate do sink já descarta os AUs da
            // substituta/irmã) — nunca dois bitstreams intercalados nem
            // uma troca de SPS no meio do arquivo.
            let live = crate::media::encoder::EncoderState::from_runtimes(
                &pipe
                    .encoders
                    .iter()
                    .map(|e| crate::media::encoder::LayerRuntime {
                        info: e.effective_info(),
                        kind: e.kind(),
                        name: e.display_name(),
                    })
                    .collect::<Vec<_>>(),
            );
            if live
                .usable_layer()
                .is_some_and(|layer| layer != usable.get())
            {
                println!(
                    "titular caiu em runtime (camada utilizável mudou); encerrando o dump para manter um único bitstream"
                );
                break;
            }
            let s = sampler.sample(&pipe.stats, pipe.dropped(), 0, p.kbps);
            println!(
                "{:5.0}s cap {:5.1} enc {:5.1} fps | encode p50 {:.2} p99 {:.2} ms | {:6.0} kbps | cpu {:.2}% | ram {:.0} MB | drop {}",
                s.t,
                s.fps_captured,
                s.fps_encoded,
                s.encode_p50,
                s.encode_p99,
                s.kbps,
                s.cpu_pct,
                s.ram_mb,
                s.dropped
            );
        }
        if pipe.source_closed() {
            println!("fonte fechada");
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(pipe);
    while let Ok(d) = rx.try_recv() {
        file.write_all(&d)?;
    }
    file.flush()?;
    Ok(())
}

/// Headless share: prints the links and runs until Ctrl+C / the source closes.
fn serve(a: &Args) -> Result<()> {
    let mut app_cfg = config::AppConfig::load();
    stun::set_servers(app_cfg.stun_servers.clone());
    // Track combination (etapa 3, 2.1): screen (default) plus the
    // first webcam with `--webcam`, or webcam alone with
    // `--webcam-only` (which never starts audio — the session
    // forces it off itself).
    let (screen, webcam) = if a.flag("--webcam-only") {
        (None, pick_webcam(a)?)
    } else {
        (Some(pick_source(a)?), pick_webcam(a)?)
    };
    let p = preset(a)?;
    let http_port = a.num("--port", app_cfg.http_port as u32)?;
    if !(1024..=65520).contains(&http_port) {
        bail!("--port deve estar entre 1024 e 65520");
    }
    // Same acquisition as the GUI: fixed room under its local lease when
    // free, ephemeral pair while another instance holds it. The handle moves
    // into the session config below, so the lease survives until the session
    // stops (or fails to start) and is released with it. With `--join LINK`
    // the session instead takes a seat in the linked room: it holds no
    // lease and sends nothing until that room's owner signs a grant.
    let joining = a.get("--join").map(|s| s.to_string());
    let acquisition = match &joining {
        Some(link) => {
            if a.flag("--no-internet") {
                bail!("--join precisa da sinalização pela internet");
            }
            let (room, anchor) = relay::parse_join_link(link)?;
            let Some(p) = config::path() else {
                bail!("caminho da configuração indisponível");
            };
            let identity_key_hex = app_cfg.ensure_transmitter_signing_key_at(&p)?;
            config::RoomAcquisition::joining(room, anchor, identity_key_hex, link.clone())
        }
        None => {
            let mut acquisition = app_cfg.acquire_room_for_share()?;
            if acquisition.is_fixed() {
                let Some(p) = config::path() else {
                    bail!("caminho da configuração indisponível");
                };
                app_cfg.ensure_owner_signing_key_at(&p)?;
                if let Some(hex) = app_cfg.owner_signing_key.clone() {
                    acquisition.set_admission_signer_hex(hex);
                }
            }
            acquisition
        }
    };
    let room = acquisition.room.clone();
    let gpu = Arc::new(gpu::Gpu::new()?);
    let cfg = session::SessionConfig {
        screen,
        webcam,
        preset: p,
        audio: if a.flag("--no-audio") {
            audio::AudioMode::Off
        } else if let Some(exe) = a.get("--audio-app") {
            let pid =
                audio::root_pid(exe).with_context(|| format!("processo {exe} não encontrado"))?;
            let fake = audio::adopted(pid);
            if !fake.is_empty() {
                anyhow::bail!(
                    "{exe} reaproveitou o pid do pai de {fake:?}: o áudio deles vazaria; reabra o {exe}"
                );
            }
            audio::AudioMode::App {
                pid,
                name: exe.to_string(),
            }
        } else if a.flag("--audio-system") {
            audio::AudioMode::System
        } else {
            audio::AudioMode::default_auto()
        },
        upload_kbps: a.num("--upload-kbps", (app_cfg.upload_mbps * 1000.0) as u32)?,
        max_peers: a
            .num("--max-viewers", app_cfg.max_viewers as u32)?
            .clamp(1, 10) as usize,
        http_port: http_port as u16,
        relay: if a.flag("--no-internet") {
            None
        } else {
            Some(relay::RelayConfig {
                brokers: app_cfg.brokers,
            })
        },
        stats_csv: a.get("--stats-csv").map(String::from),
        cursor: app_cfg.cursor,
        room,
        room_acquisition: Some(acquisition),
    };
    let tracks_label = match (&cfg.screen, &cfg.webcam) {
        (Some(s), Some(w)) => format!("{} + {}", s.label(), w.label()),
        (Some(s), None) => s.label(),
        (None, Some(w)) => w.label(),
        (None, None) => "sem fonte".into(),
    };
    println!("áudio: {}", cfg.audio.label());
    let s = session::Session::start(gpu, cfg)?;
    if a.flag("--private") || app_cfg.private_stream {
        s.hub.set_private(true);
        println!("modo privado ativo (use 'accept NOME' ou 'refuse NOME')");
    }
    let (width, height) = s.out_size();
    println!(
        "AO VIVO: {} -> {width}x{height} via {}",
        tracks_label, s.encoder_name
    );
    for l in &s.lan_links {
        println!("  rede local: {l}");
    }
    if let Some(l) = &s.internet_link {
        println!("  internet:   {l}");
    }
    // stdin commands for headless use: "kick NAME", "accept NAME", "refuse NAME", "stop".
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let _ = cmd_tx.send(line.trim_start_matches('\u{feff}').to_string()); // .NET pipes start with a BOM
        }
    });
    let secs = a.num("--seconds", 0)?;
    let mut prev_admission: Option<relay::TransmitterState> = None;
    while !s.is_stopped() && (secs == 0 || s.started.elapsed().as_secs() < secs as u64) {
        std::thread::sleep(Duration::from_secs(1));
        while let Ok(cmd) = cmd_rx.try_recv() {
            let cmd = cmd.trim();
            if cmd == "stop" {
                return Ok(());
            }
            if cmd == "retry" && s.admission_retry() {
                println!("nova tentativa de admissão");
            }
            if let Some(name) = cmd.strip_prefix("kick ").map(str::trim) {
                for p in s
                    .hub
                    .peers()
                    .iter()
                    .filter(|p| p.name.eq_ignore_ascii_case(name))
                {
                    s.hub.kick(p.id);
                    println!("expulso: {}", p.name);
                }
            } else if let Some(name) = cmd.strip_prefix("accept ").map(str::trim) {
                s.hub.answer(name, true);
                println!("aceito: {name}");
            } else if let Some(name) = cmd.strip_prefix("refuse ").map(str::trim) {
                s.hub.answer(name, false);
                println!("recusado: {name}");
            }
        }
        let admission = s.admission_state();
        if admission != prev_admission {
            match &admission {
                Some(relay::TransmitterState::Waiting) => {
                    println!("admissão: aguardando o dono conceder (nada enviado)")
                }
                Some(relay::TransmitterState::Granted(_)) => {
                    println!("admissão: concedida pelo dono")
                }
                Some(relay::TransmitterState::RoomFull) => {
                    println!("admissão: sala cheia (4 transmissores); 'retry' tenta de novo")
                }
                None => {}
            }
            prev_admission = admission;
        }
        let st = s.last.lock().unwrap().clone();
        let peers = s.hub.peers();
        println!(
            "{:5.0}s enc {:4.1} fps {:5.0} kbps (alvo {}) p99 {:.1} ms cpu {:.1}% | {}",
            st.t,
            st.fps_encoded,
            st.kbps,
            st.target_kbps,
            st.encode_p99,
            st.cpu_pct,
            peers
                .iter()
                .map(|p| format!(
                    "{}[{}{} rtt {:?} bwe {:?}]",
                    p.name,
                    if p.connected { "" } else { "conectando " },
                    p.route,
                    p.rtt_ms,
                    p.bwe_kbps
                ))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    if let Some(r) = s.end_reason.lock().unwrap().as_ref() {
        println!("{r}");
    }
    Ok(())
}

/// Headless native viewer: connects with a share link and prints what arrives each second.
fn watch_test(a: &Args) -> Result<()> {
    let link =
        a.0.get(1)
            .context("uso: watch-test <link> [--name NOME] [--seconds N]")?;
    let cfg = config::AppConfig::load();
    let w = viewer::Watch::start(
        link,
        a.get("--name").unwrap_or("watch-cli"),
        cfg.brokers,
        1.0,
        Arc::new(|| {}),
    )?;
    let secs = a.num("--seconds", 0)?;
    let t0 = Instant::now();
    while secs == 0 || t0.elapsed().as_secs() < secs as u64 {
        std::thread::sleep(Duration::from_secs(1));
        let st = w.stats.lock().unwrap().clone();
        match w.phase() {
            viewer::Phase::Ended { title, text } => bail!("{title}: {text}"),
            p => println!(
                "{:4.0}s {:?} | {}x{} {:4.1} fps {:5} kbps rtt {:?} {} freezes {}",
                t0.elapsed().as_secs_f32(),
                p,
                st.w,
                st.h,
                st.fps,
                st.kbps,
                st.rtt_ms,
                st.route,
                st.freezes
            ),
        }
    }
    viewer::leave_before_exit(std::iter::once(&w));
    Ok(())
}

fn list() {
    println!("Monitores:");
    for (i, s) in capture::monitors().iter().enumerate() {
        println!("  --monitor {i}   {}", s.label());
    }
    println!("Janelas:");
    for s in capture::windows_list() {
        println!("  --window \"{}\"", s.label());
    }
    #[cfg(target_os = "linux")]
    {
        println!("Webcams:");
        for s in webcam::list() {
            if let capture::Source::Webcam { name, link } = &s {
                println!("  {link}   {name}");
            }
        }
        println!("Microfones:");
        for (id, name) in audio::endpoints(false) {
            println!("  {id}   {name}");
        }
        println!("Saídas de áudio:");
        for (id, name) in audio::endpoints(true) {
            println!("  {id}   {name}");
        }
        println!("Apps com áudio:");
        for app in audio::audio_apps() {
            println!("  {app}");
        }
    }
}

/// `instscreen ctl <cmd...>`: talks to the running instance through its control socket.
#[cfg(target_os = "linux")]
fn ctl_main(args: &[String]) -> Result<()> {
    std::process::exit(ctl::run_cli(args));
}

#[cfg(not(target_os = "linux"))]
fn ctl_main(_args: &[String]) -> Result<()> {
    eprintln!("instscreen ctl só está disponível no Linux");
    std::process::exit(1);
}

/// Link invocation forms accepted by the CLI and OS activation: `instscreen watch
/// <link>` or a bare invite (`instscreen://…`, legacy `https://…`, LAN `http://…` or
/// `#s=…&t=…`). `Ok(None)` means the arguments are another command. Invalid links are
/// rejected here, before touching a running instance or opening a window, so the
/// current room stays intact and the error never echoes the token.
fn watch_argument(args: &[String]) -> Result<Option<String>, String> {
    let Some(first) = args.first().map(String::as_str) else {
        return Ok(None);
    };
    if first == "watch" {
        let link = args
            .get(1)
            .ok_or_else(|| "uso: instscreen watch <link>".to_string())?;
        return platform::activation_link(link).map(Some);
    }
    let lower = first.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("instscreen:")
        || first.starts_with('#')
    {
        return platform::activation_link(first).map(Some);
    }
    Ok(None)
}

/// GUI-subsystem exe: reattach to the terminal for CLI output, unless stdout is already
/// redirected (pipes/files) — attaching would hide them. Returns whether CLI output is
/// available (redirected or attached to a parent console).
fn attach_terminal() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Console::*;
        let redirected = GetStdHandle(STD_OUTPUT_HANDLE)
            .map(|h| !h.is_invalid() && !h.0.is_null())
            .unwrap_or(false);
        if redirected {
            true
        } else {
            AttachConsole(ATTACH_PARENT_PROCESS).is_ok()
        }
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Invalid or undeliverable invite: with a terminal/redirected output keep the normal CLI
/// error; on a Windows GUI-subsystem launch without a console show a visible native error
/// instead of exiting silently, without opening or changing any room.
fn report_activation_error(message: String) -> Result<()> {
    let cli = attach_terminal();
    #[cfg(windows)]
    if !cli {
        platform::windows_activation::show_error(&message);
        std::process::exit(1);
    }
    #[cfg(not(windows))]
    let _ = cli;
    bail!("{message}")
}

fn main() -> Result<()> {
    let mut raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = raw_args.iter().position(|a| a == "--wait-pid") {
        if let Some(pid) = raw_args.get(i + 1).and_then(|s| s.parse::<u32>().ok()) {
            wait_for_pid(pid);
            raw_args.drain(i..=(i + 1).min(raw_args.len() - 1));
        } else {
            raw_args.remove(i);
        }
    }
    let args = Args(raw_args);
    // `--license` prints the bundled MIT text (carried in the single-file exe) and exits,
    // before any app initialization.
    if args.flag("--license") {
        attach_terminal();
        print!("{}", include_str!("../LICENSE"));
        return Ok(());
    }
    if args.0.first().map(|s| s.as_str()) == Some("loadgen") {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::System::Console::*;
            if GetStdHandle(STD_OUTPUT_HANDLE)
                .map(|h| h.is_invalid() || h.0.is_null())
                .unwrap_or(true)
            {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
        return loadgen::run(args.num("--seconds", 30)? as u64);
    }
    if args.0.first().map(|s| s.as_str()) == Some("ctl") {
        return ctl_main(&args.0[1..]);
    }
    if args.0.is_empty() || args.flag("--gui") {
        #[cfg(target_os = "linux")]
        if ctl::forward_to_running(None) {
            return Ok(());
        }
        // winit initializes OLE (STA) on this thread itself; capture/encoder threads init their own COM.
        return app::run(None);
    }
    // `instscreen watch <link>` (or just a link): warm activation forwards it to the
    // running GUI; cold activation opens the app directly on the Watch flow.
    match watch_argument(&args.0) {
        Err(e) => return report_activation_error(e),
        Ok(Some(link)) => {
            #[cfg(target_os = "linux")]
            match ctl::forward_link_to_running(&link) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => return report_activation_error(e),
            }
            #[cfg(windows)]
            match platform::windows_activation::forward(&link) {
                Ok(platform::windows_activation::Forward::Forwarded) => return Ok(()),
                Ok(platform::windows_activation::Forward::NotRunning) => {}
                Err(e) => return report_activation_error(e),
            }
            return app::run(Some(link));
        }
        Ok(None) => {}
    }
    init_com();
    attach_terminal();
    match args.0.first().map(|s| s.as_str()) {
        Some("bench") => bench(&args),
        Some("serve") => serve(&args),
        Some("upload-test") => {
            println!("upload: {:.1} Mbps", netcheck::measure_upload_mbps()?);
            Ok(())
        }
        Some("relay-test") => {
            // relay-test <internet link>: acts as a viewer through each broker, prints the host reply.
            let cfg = config::AppConfig::load();
            let link = args.0.get(1).context("uso: relay-test <link>")?;
            let frag = link.split('#').nth(1).context("link sem #")?;
            let kv = |k: &str| {
                frag.split('&')
                    .find_map(|p| p.strip_prefix(&format!("{k}=")))
                    .map(String::from)
            };
            let (room, token) = (kv("s").context("sem s=")?, kv("t").context("sem t=")?);
            for b in &cfg.brokers {
                let t = Instant::now();
                let body = serde_json::json!({"sdp": {"type": "offer", "sdp": "v=0"}, "name": "relay-test", "t": token});
                match relay::viewer_request(b, &room, &token, body, Duration::from_secs(8)) {
                    Ok(v) => println!("{b}: resposta em {:?}: status {}", t.elapsed(), v["status"]),
                    Err(e) => println!("{b}: FALHOU {e:#}"),
                }
            }
            Ok(())
        }
        Some("watch-test") => watch_test(&args),
        Some("list") => {
            list();
            Ok(())
        }
        Some("help") | Some("--help") | Some("-h") => {
            println!(
                "instscreen [--gui] [<link>]\n\
                 instscreen serve [--monitor N | --window TITULO] [--webcam | --webcam-only] [--height 1080] [--fps 60] [--kbps 12000 em 1080p60] [--port 8787] [--private] [--no-audio | --audio-system | --audio-app EXE] [--no-internet] [--join LINK] [--seconds N]  (--webcam: primeira webcam junto da tela; --webcam-only: só webcam, sem áudio)\n\
                 instscreen watch <link> | watch-test <link> [--name NOME] [--seconds N]\n\
                 instscreen bench [--seconds 30] [--out f.h264] [--stats-csv f.csv] | loadgen [--seconds 30]\n\
                 instscreen list | upload-test | relay-test <link> | --license"
            );
            Ok(())
        }
        Some(other) => bail!("comando desconhecido: {other}"),
        None => Ok(()),
    }
}

#[cfg(test)]
mod launch_tests {
    use super::watch_argument;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn activation_link_forms_dispatch_to_watch() {
        let token = "TokenFicticio123";
        for link in [
            format!("instscreen://sala/sala-ficticia#t={token}"),
            format!("instscreen://#s=sala-ficticia&t={token}"),
            format!("https://instscreen.example/#s=sala-ficticia&t={token}"),
            format!("http://192.168.0.2:8787/#t={token}"),
            format!("#s=sala-ficticia&t={token}"),
        ] {
            assert_eq!(watch_argument(&args(&[&link])), Ok(Some(link.clone())));
            assert_eq!(
                watch_argument(&args(&["watch", &link])),
                Ok(Some(link.clone()))
            );
        }
        assert_eq!(watch_argument(&args(&["serve"])), Ok(None));
    }

    #[test]
    fn invalid_uri_is_an_error_without_echoing_the_token() {
        let token = "TokenFicticioSecreto456";
        for list in [
            vec![format!("instscreen://sala/#t={token}")],
            vec![format!("instscreen://sala/sala-ficticia#t={token}&t=outro")],
            vec![format!("instscreen:/sala/sala-ficticia#t={token}")],
            vec!["watch".to_string(), format!("instscreen://sala/#t={token}")],
        ] {
            let err = watch_argument(&list).expect_err("URI inválida");
            assert!(!err.contains(token), "erro vazou token: {err}");
        }
        let err = watch_argument(&args(&["watch"])).expect_err("watch sem link");
        assert!(err.contains("uso:"), "{err}");
    }
}
