//! Windows local IPC for warm invite activation.
//!
//! The running GUI owns a duplex named pipe in the local pipe namespace. Its
//! name carries the current session id and a hash of the user's SID, and its
//! DACL grants access only to that user's token SID; remote clients are
//! rejected. Requests and replies are one line each and the invite stays in
//! memory: it is never written to disk or included in error text/logs.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_CONNECTED,
    ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    WIN32_ERROR,
};
use windows::Win32::Security::{
    ACL, ACL_REVISION, AddAccessAllowedAce, GetLengthSid, GetTokenInformation, InitializeAcl,
    InitializeSecurityDescriptor, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcessToken, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};

const MAX_REQUEST: usize = 4096;
const MAX_REPLY: usize = 4096;
const CONNECT_RETRY: Duration = Duration::from_millis(500);
/// Covers the brief transition while the listener replaces a pipe instance.
const ABSENT_GRACE: Duration = Duration::from_millis(100);
/// Maximum wait for the reply after connecting to the running GUI.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum wait for each server-side read or write on a connection.
const SERVER_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Outcome of trying to hand an invite to an already-open GUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forward {
    /// A running GUI accepted the invite.
    Forwarded,
    /// No GUI is listening for this user and session (cold activation).
    NotRunning,
}

/// Deliver a validated invite to the running GUI of the same user and session.
/// Invalid links fail before connecting and never disturb a room in use.
pub fn forward(link: &str) -> Result<Forward, String> {
    let link = crate::platform::activation_link(link)?;
    let identity = current_identity()?;
    forward_to(&identity.pipe_name, &link)
}

/// Visible error for a Windows GUI-subsystem launch without a console. The caller
/// must pass an already sanitized message (never an invite link or token).
pub fn show_error(message: &str) {
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = "instScreen"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both strings are NUL-terminated and live for the call.
    unsafe {
        let _ = MessageBoxW(
            None,
            windows::core::PCWSTR(text.as_ptr()),
            windows::core::PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

fn forward_to(name: &str, link: &str) -> Result<Forward, String> {
    let request = format!("watch {link}\n");
    let path = pipe_path(name);
    let connect_started = Instant::now();
    let mut absent_since: Option<Instant> = None;
    let file = loop {
        match open_client_pipe(&path) {
            Ok(file) => break file,
            Err(e) if is_not_found(&e) => {
                // The server replaces a connected pipe with the next listening
                // instance; grace retries keep that transition from looking
                // like a cold start while still reporting a closed listener.
                let since = *absent_since.get_or_insert_with(Instant::now);
                if since.elapsed() < ABSENT_GRACE {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                return Ok(Forward::NotRunning);
            }
            Err(e) if is_pipe_busy(&e) && connect_started.elapsed() < CONNECT_RETRY => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                return Err(format!(
                    "não foi possível falar com a instância aberta: {e}"
                ));
            }
        }
    };
    let handle = HANDLE(file.as_raw_handle());
    let deadline = Instant::now() + REPLY_TIMEOUT;
    write_all_timed(handle, request.as_bytes(), deadline, None).map_err(|e| {
        format!(
            "não foi possível entregar o convite: {}",
            e.client_message()
        )
    })?;
    let reply = read_line_timed(handle, MAX_REPLY, deadline, None)
        .map_err(|e| format!("a instância aberta não respondeu: {}", e.client_message()))?;
    let reply = reply.trim_end();
    if reply.is_empty() {
        return Err("a instância aberta encerrou a conexão sem resposta".into());
    }
    match reply {
        "ok" => Ok(Forward::Forwarded),
        other => Err(other.strip_prefix("err ").unwrap_or(other).to_string()),
    }
}

fn open_client_pipe(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .open(path)
}

struct OwnedEvent(HANDLE);

// SAFETY: the event is a kernel object; waiting/signaling on its handle is
// thread-safe and ownership is shared through Arc with a unique final drop.
unsafe impl Send for OwnedEvent {}
unsafe impl Sync for OwnedEvent {}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: the event handle is owned exclusively by this guard.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn new_event() -> Result<OwnedEvent, String> {
    // SAFETY: no pointers are passed; a fresh manual-reset event is created.
    unsafe { CreateEventW(None, true, false, None) }
        .map(OwnedEvent)
        .map_err(|e| {
            format!(
                "não foi possível preparar o canal local: {}",
                win32_error(&e)
            )
        })
}

fn win32_code(e: &windows::core::Error) -> u32 {
    (e.code().0 as u32) & 0xFFFF
}

fn win32_error(e: &windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(win32_code(e) as i32)
}

fn cancel_and_wait(handle: HANDLE, ov: &mut OVERLAPPED) {
    // SAFETY: the operation referenced by `ov` is pending on `handle`; the caller
    // keeps the buffer and OVERLAPPED alive until this wait returns.
    unsafe {
        let _ = CancelIoEx(handle, Some(ov as *const OVERLAPPED));
        let mut ignored = 0u32;
        let _ = GetOverlappedResult(handle, ov, &mut ignored, true);
    }
}

fn stop_requested(stop: Option<HANDLE>) -> bool {
    match stop {
        // SAFETY: `handle` is a valid manual-reset event owned by the listener.
        Some(handle) => unsafe { WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 },
        None => false,
    }
}

#[derive(Debug)]
enum ChannelError {
    Timeout,
    Stopped,
    WaitFailed,
    Io(io::Error),
    ClosedByPeer,
    TooLarge,
    InvalidUtf8,
    Setup(String),
}

impl ChannelError {
    fn client_message(self) -> String {
        match self {
            Self::Timeout => "tempo esgotado aguardando a instância aberta".into(),
            Self::Stopped => "a instância aberta encerrou a conexão".into(),
            Self::WaitFailed => "não foi possível aguardar o canal local".into(),
            Self::Io(e) => format!("falha no canal local: {e}"),
            Self::ClosedByPeer => "a instância aberta não aceitou o convite".into(),
            Self::TooLarge => "resposta grande demais".into(),
            Self::InvalidUtf8 => "resposta não é UTF-8".into(),
            Self::Setup(e) => e,
        }
    }

    fn server_message(self) -> String {
        match self {
            Self::Timeout => "tempo esgotado no canal local".into(),
            Self::Stopped => "canal local encerrado".into(),
            Self::WaitFailed => "não foi possível aguardar o canal local".into(),
            Self::Io(e) => format!("falha no canal local: {e}"),
            Self::ClosedByPeer => "o cliente local encerrou a conexão".into(),
            Self::TooLarge => "pedido grande demais".into(),
            Self::InvalidUtf8 => "pedido não é UTF-8".into(),
            Self::Setup(e) => e,
        }
    }
}

enum WaitCompletion {
    Completed,
    TimedOut,
    Stopped,
    Failed,
}

fn finish_overlapped(
    handle: HANDLE,
    ov: &mut OVERLAPPED,
    result: windows::core::Result<()>,
    deadline: Instant,
    stop: Option<HANDLE>,
) -> Result<u32, ChannelError> {
    match result {
        Ok(()) => {
            let mut transferred = 0u32;
            // SAFETY: the operation completed; `ov` is the live OVERLAPPED used.
            unsafe { GetOverlappedResult(handle, ov, &mut transferred, false) }
                .map_err(|e| ChannelError::Io(win32_error(&e)))?;
            Ok(transferred)
        }
        Err(e) if win32_code(&e) == ERROR_IO_PENDING.0 => {
            if stop_requested(stop) {
                cancel_and_wait(handle, ov);
                return Err(ChannelError::Stopped);
            }
            let now = Instant::now();
            if now >= deadline {
                cancel_and_wait(handle, ov);
                return Err(ChannelError::Timeout);
            }
            let wait_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, (u32::MAX - 1) as u128) as u32;
            let completion = match stop {
                Some(stop) => {
                    let handles = [ov.hEvent, stop];
                    // SAFETY: both handles are valid; watch the I/O event and shutdown.
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };
                    if wait == WAIT_OBJECT_0 {
                        WaitCompletion::Completed
                    } else if wait == WAIT_TIMEOUT {
                        WaitCompletion::TimedOut
                    } else if wait.0 == 1 {
                        WaitCompletion::Stopped
                    } else {
                        WaitCompletion::Failed
                    }
                }
                None => {
                    // SAFETY: `ov.hEvent` is the event associated with the pending I/O.
                    let wait = unsafe { WaitForSingleObject(ov.hEvent, wait_ms) };
                    if wait == WAIT_OBJECT_0 {
                        WaitCompletion::Completed
                    } else if wait == WAIT_TIMEOUT {
                        WaitCompletion::TimedOut
                    } else {
                        WaitCompletion::Failed
                    }
                }
            };
            match completion {
                WaitCompletion::Completed => {
                    let mut transferred = 0u32;
                    // SAFETY: the event signaled completion of the operation in `ov`.
                    unsafe { GetOverlappedResult(handle, ov, &mut transferred, false) }
                        .map_err(|e| ChannelError::Io(win32_error(&e)))?;
                    Ok(transferred)
                }
                WaitCompletion::TimedOut => {
                    cancel_and_wait(handle, ov);
                    Err(ChannelError::Timeout)
                }
                WaitCompletion::Stopped => {
                    cancel_and_wait(handle, ov);
                    Err(ChannelError::Stopped)
                }
                WaitCompletion::Failed => {
                    cancel_and_wait(handle, ov);
                    Err(ChannelError::WaitFailed)
                }
            }
        }
        Err(e) => Err(ChannelError::Io(win32_error(&e))),
    }
}

fn write_all_timed(
    handle: HANDLE,
    data: &[u8],
    deadline: Instant,
    stop: Option<HANDLE>,
) -> Result<(), ChannelError> {
    let mut offset = 0usize;
    while offset < data.len() {
        if stop_requested(stop) {
            return Err(ChannelError::Stopped);
        }
        let event = new_event().map_err(ChannelError::Setup)?;
        let mut ov = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        let slice = &data[offset..];
        // SAFETY: `slice` and `ov` stay alive until completion or cancellation.
        let result = unsafe { WriteFile(handle, Some(slice), None, Some(&mut ov)) };
        let n = finish_overlapped(handle, &mut ov, result, deadline, stop)? as usize;
        if n == 0 {
            return Err(ChannelError::ClosedByPeer);
        }
        offset += n.min(slice.len());
    }
    Ok(())
}

fn read_line_timed(
    handle: HANDLE,
    max: usize,
    deadline: Instant,
    stop: Option<HANDLE>,
) -> Result<String, ChannelError> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 256];
    loop {
        if stop_requested(stop) {
            return Err(ChannelError::Stopped);
        }
        let event = new_event().map_err(ChannelError::Setup)?;
        let mut ov = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        // SAFETY: `buffer` and `ov` stay alive until completion or cancellation.
        let result = unsafe { ReadFile(handle, Some(&mut buffer[..]), None, Some(&mut ov)) };
        let n = finish_overlapped(handle, &mut ov, result, deadline, stop)? as usize;
        let n = n.min(buffer.len());
        if n == 0 {
            break;
        }
        for &b in &buffer[..n] {
            if b == b'\n' {
                return String::from_utf8(bytes).map_err(|_| ChannelError::InvalidUtf8);
            }
            bytes.push(b);
            if bytes.len() >= max {
                return Err(ChannelError::TooLarge);
            }
        }
    }
    String::from_utf8(bytes).map_err(|_| ChannelError::InvalidUtf8)
}

fn pipe_path(name: &str) -> String {
    format!(r"\\.\pipe\{name}")
}

fn is_not_found(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || matches!(e.raw_os_error(), Some(2) | Some(3))
}

fn is_pipe_busy(e: &io::Error) -> bool {
    e.raw_os_error() == Some(231)
}

/// The current user's SID bytes and session id define the pipe endpoint; the
/// SID also drives the pipe DACL so another user cannot connect.
struct Identity {
    pipe_name: String,
    sid: UserSid,
}

struct UserSid {
    /// `Vec<u64>` keeps the SID at least pointer/DWORD aligned.
    words: Vec<u64>,
    len: usize,
}

impl UserSid {
    fn as_psid(&self) -> PSID {
        PSID(self.words.as_ptr() as *mut c_void)
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `len` bytes were copied into the live `words` allocation.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr() as *const u8, self.len) }
    }
}

fn current_identity() -> Result<Identity, String> {
    let sid = current_user_sid()?;
    let session = current_session_id()?;
    let hash = fnv1a(sid.bytes());
    Ok(Identity {
        pipe_name: format!("instscreen-watch-{session}-{hash:016x}"),
        sid,
    })
}

fn current_user_sid() -> Result<UserSid, String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(win_err)?;
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            let _ = CloseHandle(token);
            return Err("não foi possível consultar o usuário atual".into());
        }
        let mut words = vec![0u64; (needed as usize).div_ceil(8)];
        let res = GetTokenInformation(
            token,
            TokenUser,
            Some(words.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        );
        let _ = CloseHandle(token);
        res.map_err(win_err)?;
        let info = &*(words.as_ptr() as *const TOKEN_USER);
        let sid = info.User.Sid;
        let len = GetLengthSid(sid) as usize;
        if len == 0 || len > 256 {
            return Err("SID do usuário atual inválido".into());
        }
        let mut sid_words = vec![0u64; len.div_ceil(8)];
        std::ptr::copy_nonoverlapping(sid.0 as *const u8, sid_words.as_mut_ptr() as *mut u8, len);
        Ok(UserSid {
            words: sid_words,
            len,
        })
    }
}

fn current_session_id() -> Result<u32, String> {
    let mut session = 0u32;
    // SAFETY: both pointers are valid for the duration of the call.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.map_err(win_err)?;
    Ok(session)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn win_err(e: windows::core::Error) -> String {
    format!("{e:?}")
}

/// Security descriptor with a DACL that allows only the current user's SID.
struct PipeSecurity {
    /// Kept alive while the descriptor and `sa` point into it.
    _acl: Vec<u64>,
    _sd: Box<SECURITY_DESCRIPTOR>,
    sa: SECURITY_ATTRIBUTES,
}

// SAFETY: the buffers and descriptor are owned by this value and only move
// together with it to the single accept thread, where they are read-only.
unsafe impl Send for PipeSecurity {}

impl PipeSecurity {
    fn for_user(sid: &UserSid) -> Result<Self, String> {
        let acl_bytes = (std::mem::size_of::<ACL>()
            + std::mem::size_of::<windows::Win32::Security::ACCESS_ALLOWED_ACE>()
            + sid.len
            + 8) as u32;
        let mut acl_words = vec![0u64; (acl_bytes as usize).div_ceil(8)];
        let acl = acl_words.as_mut_ptr() as *mut ACL;
        let mut sd = Box::new(SECURITY_DESCRIPTOR::default());
        // SAFETY: all buffers are valid and properly sized/aligned.
        unsafe {
            InitializeAcl(acl, acl_bytes, ACL_REVISION).map_err(win_err)?;
            AddAccessAllowedAce(
                acl,
                ACL_REVISION,
                GENERIC_READ.0 | GENERIC_WRITE.0,
                sid.as_psid(),
            )
            .map_err(win_err)?;
            let sd_ptr = PSECURITY_DESCRIPTOR(&mut *sd as *mut _ as *mut c_void);
            // SECURITY_DESCRIPTOR_REVISION is 1.
            InitializeSecurityDescriptor(sd_ptr, 1).map_err(win_err)?;
            SetSecurityDescriptorDacl(sd_ptr, true, Some(acl), false).map_err(win_err)?;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: &mut *sd as *mut _ as *mut c_void,
            bInheritHandle: false.into(),
        };
        Ok(Self {
            _acl: acl_words,
            _sd: sd,
            sa,
        })
    }
}

/// Running local activation listener; dropping it cancels pending connect and
/// connection I/O, joins every thread, and closes all pipe instances.
pub struct Listener {
    stop: Arc<AtomicBool>,
    shutdown: Arc<OwnedEvent>,
    thread: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Listener {
    pub fn start<F>(on_link: F) -> Result<Self, String>
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        let identity = current_identity()?;
        Self::start_at(identity.pipe_name, &identity.sid, Arc::new(on_link))
    }

    fn start_at(
        name: String,
        sid: &UserSid,
        on_link: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self, String> {
        let security = PipeSecurity::for_user(sid)?;
        let shutdown = Arc::new(new_event()?);
        let first = create_pipe(&name, &security, true)?;
        let first_raw = first.0 as usize;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let shutdown_thread = shutdown.clone();
        let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let workers_thread = workers.clone();
        let thread_name = name.clone();
        let spawned = std::thread::Builder::new()
            .name("instscreen-activation".into())
            .spawn(move || {
                // SAFETY: `first_raw` is the live handle transferred above.
                let first = HANDLE(first_raw as *mut c_void);
                accept_loop(
                    first,
                    thread_name,
                    security,
                    stop_thread,
                    shutdown_thread,
                    on_link,
                    workers_thread,
                );
            });
        match spawned {
            Ok(thread) => Ok(Self {
                stop,
                shutdown,
                thread: Some(thread),
                workers,
            }),
            Err(e) => {
                // SAFETY: the accept thread never took ownership of `first`.
                unsafe {
                    let _ = CloseHandle(first);
                }
                Err(format!("não foi possível iniciar o canal local: {e}"))
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // SAFETY: the event handle stays alive until all threads have joined.
        unsafe {
            let _ = SetEvent(self.shutdown.0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Wait for connection workers, which observe the shutdown event and
        // cancel any pending overlapped operation, so every pipe instance is
        // closed before the listener returns and a restart can bind again.
        let workers = match self.workers.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        };
        for worker in workers {
            let _ = worker.join();
        }
    }
}

fn create_pipe(name: &str, security: &PipeSecurity, first: bool) -> Result<HANDLE, String> {
    let full = pipe_path(name);
    let wide: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    // SAFETY: `wide` is NUL-terminated and `security.sa` stays alive for the call.
    let handle = unsafe {
        CreateNamedPipeW(
            windows::core::PCWSTR(wide.as_ptr()),
            open_mode,
            pipe_mode,
            PIPE_UNLIMITED_INSTANCES,
            MAX_REPLY as u32,
            MAX_REQUEST as u32,
            0,
            Some(&security.sa as *const SECURITY_ATTRIBUTES),
        )
    };
    if handle.is_invalid() {
        return Err(format!(
            "não foi possível abrir o canal local: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(handle)
}

fn close_pipe(handle: HANDLE) {
    // SAFETY: the caller owns `handle` and transfers it here.
    unsafe {
        let _ = CloseHandle(handle);
    }
}

fn accept_loop(
    first: HANDLE,
    name: String,
    security: PipeSecurity,
    stop: Arc<AtomicBool>,
    shutdown: Arc<OwnedEvent>,
    on_link: Arc<dyn Fn(String) + Send + Sync>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
) {
    let mut current = Some(first);
    while !stop.load(Ordering::Relaxed) {
        let Some(handle) = current.take() else {
            break;
        };
        let outcome = wait_connect(handle, Some(shutdown.0));
        if matches!(outcome, ConnectOutcome::Stopped | ConnectOutcome::Failed) {
            close_pipe(handle);
            break;
        }
        if stop.load(Ordering::Relaxed) {
            close_pipe(handle);
            break;
        }
        // Create the replacement listening instance before the current handle
        // is closed or handed to its worker: the pipe name must never vanish
        // between two clients, including after a recoverable disconnect.
        let next = match create_pipe(&name, &security, false) {
            Ok(next) => Some(next),
            Err(e) => {
                eprintln!("[ativação] canal local indisponível: {e}");
                None
            }
        };
        if outcome == ConnectOutcome::Connected {
            // SAFETY: the connected handle is transferred to the worker File.
            let raw = handle.0 as usize;
            let on = on_link.clone();
            let worker_shutdown = shutdown.clone();
            let worker = std::thread::Builder::new()
                .name("instscreen-activation-conn".into())
                .spawn(move || {
                    // SAFETY: `raw` is the live pipe handle transferred above.
                    let file = unsafe { File::from_raw_handle(raw as RawHandle) };
                    handle_connection(file, on, worker_shutdown);
                });
            match worker {
                Ok(worker) => {
                    if let Ok(mut list) = workers.lock() {
                        list.retain(|handle| !handle.is_finished());
                        list.push(worker);
                    }
                }
                Err(_) => {
                    // SAFETY: the worker did not take the handle.
                    close_pipe(handle);
                }
            }
        } else {
            // Recoverable disconnect: no client remains to handle, so close
            // the stale instance without spawning a worker and keep listening
            // on the replacement instance.
            close_pipe(handle);
        }
        if stop.load(Ordering::Relaxed) {
            if let Some(next) = next {
                close_pipe(next);
            }
            break;
        }
        match next {
            Some(next) => current = Some(next),
            None => break,
        }
    }
    if let Some(handle) = current {
        close_pipe(handle);
    }
}

/// Classification of an immediate or overlapped `ConnectNamedPipe` attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectOutcome {
    /// A client is connected and may be handled by a worker.
    Connected,
    /// A client disconnected before completion; listening can be re-armed.
    Disconnected,
    /// Shutdown was requested and cancellation already completed.
    Stopped,
    /// Fatal listener error; the accept loop must stop.
    Failed,
}

/// Classifies a connect result (immediate return or overlapped completion).
/// `None` is success; `Some` is the Win32 error code.
fn classify_connect_code(code: Option<WIN32_ERROR>) -> ConnectOutcome {
    match code {
        None => ConnectOutcome::Connected,
        // Client connected between CreateNamedPipeW and ConnectNamedPipe.
        Some(ERROR_PIPE_CONNECTED) => ConnectOutcome::Connected,
        // Normal disconnection before the connection completed.
        Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED) => {
            ConnectOutcome::Disconnected
        }
        Some(_) => ConnectOutcome::Failed,
    }
}

fn wait_connect(handle: HANDLE, stop: Option<HANDLE>) -> ConnectOutcome {
    let event = match new_event() {
        Ok(event) => event,
        Err(_) => return ConnectOutcome::Failed,
    };
    let mut ov = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    // SAFETY: `handle` is a live named-pipe server handle and `ov` lives for the call.
    match unsafe { ConnectNamedPipe(handle, Some(&mut ov)) } {
        Ok(()) => return classify_connect_code(None),
        Err(e) if win32_code(&e) == ERROR_IO_PENDING.0 => {}
        Err(e) => return classify_connect_code(Some(WIN32_ERROR(win32_code(&e)))),
    }
    let wait_outcome = match stop {
        Some(stop) => {
            let handles = [ov.hEvent, stop];
            // SAFETY: both handles are valid; watch connect and shutdown.
            let wait = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };
            if wait == WAIT_OBJECT_0 {
                None
            } else if wait.0 == 1 {
                Some(ConnectOutcome::Stopped)
            } else {
                Some(ConnectOutcome::Failed)
            }
        }
        None => {
            // SAFETY: `ov.hEvent` is the event for the pending connect.
            let wait = unsafe { WaitForSingleObject(ov.hEvent, u32::MAX) };
            if wait == WAIT_OBJECT_0 {
                None
            } else {
                Some(ConnectOutcome::Failed)
            }
        }
    };
    if let Some(outcome) = wait_outcome {
        cancel_and_wait(handle, &mut ov);
        return outcome;
    }
    let mut ignored = 0u32;
    // SAFETY: the event signaled completion of the connect in `ov`.
    let completion = unsafe { GetOverlappedResult(handle, &ov, &mut ignored, false) };
    let code = completion.err().map(|e| WIN32_ERROR(win32_code(&e)));
    classify_connect_code(code)
}

fn handle_connection(
    file: File,
    on_link: Arc<dyn Fn(String) + Send + Sync>,
    shutdown: Arc<OwnedEvent>,
) {
    let handle = HANDLE(file.as_raw_handle());
    let stop = Some(shutdown.0);
    let reply = match read_line_timed(
        handle,
        MAX_REQUEST,
        Instant::now() + SERVER_IO_TIMEOUT,
        stop,
    ) {
        Ok(line) => match parse_request(&line) {
            Ok(link) => {
                on_link(link);
                "ok".to_string()
            }
            Err(e) => format!("err {e}"),
        },
        Err(ChannelError::Stopped) => return,
        Err(e) => format!("err {}", e.server_message()),
    };
    if stop_requested(stop) {
        return;
    }
    let _ = write_all_timed(
        handle,
        format!("{reply}\n").as_bytes(),
        Instant::now() + SERVER_IO_TIMEOUT,
        stop,
    );
    // `file` closes the connected handle when this worker returns.
}

fn parse_request(line: &str) -> Result<String, String> {
    let line = line.trim();
    let link = line
        .strip_prefix("watch ")
        .ok_or_else(|| "comando desconhecido".to_string())?;
    crate::platform::activation_link(link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::mpsc::channel;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_pipe(tag: &str) -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("instscreen-test-{}-{}-{tag}", std::process::id(), nanos)
    }

    #[test]
    fn connect_outcomes_classify_connection_disconnect_and_failure() {
        assert_eq!(classify_connect_code(None), ConnectOutcome::Connected);
        assert_eq!(
            classify_connect_code(Some(ERROR_PIPE_CONNECTED)),
            ConnectOutcome::Connected
        );
        for code in [ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED] {
            assert_eq!(
                classify_connect_code(Some(code)),
                ConnectOutcome::Disconnected,
                "código {}",
                code.0
            );
        }
        for code in [
            WIN32_ERROR(2),
            WIN32_ERROR(5),
            WIN32_ERROR(6),
            WIN32_ERROR(87),
            WIN32_ERROR(995),
        ] {
            assert_eq!(
                classify_connect_code(Some(code)),
                ConnectOutcome::Failed,
                "código {}",
                code.0
            );
        }
    }

    #[test]
    fn invalid_uri_errors_before_connecting_and_hides_token() {
        let token = "TokenFicticioSecreto789";
        let invalid = format!("instscreen://sala/sala-ficticia#t={token}&t=outro");
        let err = forward(&invalid).expect_err("URI inválida");
        assert!(!err.contains(token), "erro vazou token: {err}");
    }

    #[test]
    fn warm_and_cold_forwarding_keep_the_running_room() {
        let sid = current_user_sid().unwrap();
        let name = test_pipe("warm");
        let (tx, rx) = channel();
        let tx = Arc::new(Mutex::new(tx));
        let tx_worker = tx.clone();
        let listener = Listener::start_at(
            name.clone(),
            &sid,
            Arc::new(move |link| {
                let _ = tx_worker.lock().unwrap().send(link);
            }),
        )
        .unwrap();

        let valid = "instscreen://sala/sala-ficticia#t=TokenFicticio123";
        assert_eq!(forward_to(&name, valid), Ok(Forward::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), valid);

        let invalid = "instscreen://sala/sala-ficticia#t=TokenFicticio123&t=outro";
        let err = forward_to(&name, invalid).unwrap_err();
        assert!(!err.contains("TokenFicticio123"), "{err}");
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());

        drop(listener);
        assert_eq!(forward_to(&name, valid), Ok(Forward::NotRunning));
    }

    #[test]
    fn two_consecutive_activations_reach_the_same_listener() {
        let sid = current_user_sid().unwrap();
        let name = test_pipe("twice");
        let (tx, rx) = channel();
        let tx = Arc::new(Mutex::new(tx));
        let tx_worker = tx.clone();
        let listener = Listener::start_at(
            name.clone(),
            &sid,
            Arc::new(move |link| {
                let _ = tx_worker.lock().unwrap().send(link);
            }),
        )
        .unwrap();
        for i in 0..8 {
            let link = format!("instscreen://sala/sala-ficticia#t=TokenFicticio{i}");
            assert_eq!(
                forward_to(&name, &link),
                Ok(Forward::Forwarded),
                "ativação {i}"
            );
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), link);
        }
        drop(listener);
    }

    #[test]
    fn shutdown_releases_the_pipe_for_a_new_listener() {
        let sid = current_user_sid().unwrap();
        let name = test_pipe("restart");
        let valid = "instscreen://sala/sala-ficticia#t=TokenFicticioRestart";

        let (tx, rx) = channel();
        let tx = Arc::new(Mutex::new(tx));
        let tx_worker = tx.clone();
        let first = Listener::start_at(
            name.clone(),
            &sid,
            Arc::new(move |link| {
                let _ = tx_worker.lock().unwrap().send(link);
            }),
        )
        .unwrap();
        assert_eq!(forward_to(&name, valid), Ok(Forward::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), valid);
        drop(first);
        let stopped = Instant::now();
        assert_eq!(forward_to(&name, valid), Ok(Forward::NotRunning));
        assert!(
            stopped.elapsed() < Duration::from_secs(1),
            "encerramento demorou {:?}",
            stopped.elapsed()
        );

        let (tx2, rx2) = channel();
        let tx2 = Arc::new(Mutex::new(tx2));
        let tx2_worker = tx2.clone();
        let second = Listener::start_at(
            name.clone(),
            &sid,
            Arc::new(move |link| {
                let _ = tx2_worker.lock().unwrap().send(link);
            }),
        )
        .unwrap();
        assert_eq!(forward_to(&name, valid), Ok(Forward::Forwarded));
        assert_eq!(rx2.recv_timeout(Duration::from_secs(2)).unwrap(), valid);
        drop(second);
    }

    #[test]
    fn client_wait_is_bounded_when_the_connected_server_never_replies() {
        let sid = current_user_sid().unwrap();
        let name = test_pipe("silent");
        let security = PipeSecurity::for_user(&sid).unwrap();
        let handle = create_pipe(&name, &security, true).unwrap();
        let raw = handle.0 as usize;
        let (connected_tx, connected_rx) = channel();
        let (close_tx, close_rx) = channel::<()>();
        let server = std::thread::spawn(move || {
            // SAFETY: the handle is transferred exclusively to this thread.
            let handle = HANDLE(raw as *mut c_void);
            let stop = new_event().unwrap();
            if wait_connect(handle, Some(stop.0)) == ConnectOutcome::Connected {
                let _ = connected_tx.send(());
                let _ = close_rx.recv_timeout(Duration::from_secs(5));
            }
            // SAFETY: this thread owns the server handle.
            unsafe {
                let _ = CloseHandle(handle);
            }
        });

        let started = Instant::now();
        let err = forward_to(
            &name,
            "instscreen://sala/sala-ficticia#t=TokenFicticioSilent",
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(connected_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(err.contains("não respondeu"), "{err}");
        assert!(
            elapsed >= Duration::from_secs(1) && elapsed < Duration::from_secs(4),
            "espera fora do limite: {elapsed:?}"
        );
        drop(close_tx);
        server.join().unwrap();
    }

    #[test]
    fn incomplete_client_cannot_block_shutdown() {
        let sid = current_user_sid().unwrap();
        let name = test_pipe("incomplete");
        let (tx, rx) = channel();
        let tx = Arc::new(Mutex::new(tx));
        let tx_worker = tx.clone();
        let listener = Listener::start_at(
            name.clone(),
            &sid,
            Arc::new(move |link| {
                let _ = tx_worker.lock().unwrap().send(link);
            }),
        )
        .unwrap();

        // A local client connects, sends only part of a request, and keeps its
        // handle open; the server worker must not keep the GUI shutdown stuck.
        let mut client = OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe_path(&name))
            .unwrap();
        client
            .write_all(b"watch instscreen://sala/sala-ficticia#t=TokenFicticioParcial")
            .unwrap();
        client.flush().unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(rx.try_recv().is_err());

        let started = Instant::now();
        drop(listener);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "encerramento com conexão incompleta demorou {elapsed:?}"
        );
        assert!(rx.try_recv().is_err());

        // The stale incomplete client must not prevent the listener from
        // rebinding the same pipe name after shutdown.
        let (tx2, rx2) = channel();
        let tx2 = Arc::new(Mutex::new(tx2));
        let tx2_worker = tx2.clone();
        let restarted = Listener::start_at(
            name.clone(),
            &sid,
            Arc::new(move |link| {
                let _ = tx2_worker.lock().unwrap().send(link);
            }),
        )
        .unwrap();
        let valid = "instscreen://sala/sala-ficticia#t=TokenFicticioDepois";
        assert_eq!(forward_to(&name, valid), Ok(Forward::Forwarded));
        assert_eq!(rx2.recv_timeout(Duration::from_secs(2)).unwrap(), valid);
        drop(restarted);
        drop(client);
    }
}
