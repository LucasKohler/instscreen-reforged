//! Windows.Graphics.Capture: monitor/window capture without hooks or injection (N1).

use anyhow::{Context, Result, anyhow};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;
use windows::core::{IInspectable, Interface};

use crate::gpu::Gpu;

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Monitor {
        index: usize,
        name: String,
        w: u32,
        h: u32,
    },
    Window {
        hwnd: isize,
        title: String,
    },
    /// `link` = Media Foundation symbolic link (stable id of the device).
    Webcam {
        name: String,
        link: String,
    },
}

impl Source {
    pub fn label(&self) -> String {
        match self {
            Source::Monitor { index, w, h, .. } => format!("Monitor {} · {w}×{h}", index + 1),
            Source::Window { title, .. } => title.clone(),
            Source::Webcam { name, .. } => name.clone(),
        }
    }
}

pub fn monitors() -> Vec<(HMONITOR, Source)> {
    unsafe extern "system" fn cb(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let v = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        v.push(m);
        TRUE
    }
    let mut list: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut list as *mut _ as isize));
    }
    let mut out: Vec<(HMONITOR, Source, bool)> = list
        .into_iter()
        .map(|m| {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            unsafe {
                let _ = GetMonitorInfoW(m, &mut info as *mut _ as *mut MONITORINFO);
            }
            let r = info.monitorInfo.rcMonitor;
            let name = String::from_utf16_lossy(&info.szDevice)
                .trim_end_matches('\0')
                .to_string();
            let primary = info.monitorInfo.dwFlags & 1 != 0;
            let src = Source::Monitor {
                index: 0,
                name,
                w: (r.right - r.left) as u32,
                h: (r.bottom - r.top) as u32,
            };
            (m, src, primary)
        })
        .collect();
    out.sort_by_key(|(_, _, primary)| !primary); // primary first = "Monitor 1"
    out.into_iter()
        .enumerate()
        .map(|(i, (m, mut s, _))| {
            if let Source::Monitor { index, .. } = &mut s {
                *index = i;
            }
            (m, s)
        })
        .collect()
}

/// Computes thumbnail height from `(w, h, tw)` using 64-bit arithmetic (never overflows `u32` or divides by 0).
pub(crate) fn thumb_height(w: u32, h: u32, tw: u32) -> Option<u32> {
    if w == 0 || h == 0 || tw == 0 {
        return None;
    }
    Some(((tw as u64 * h as u64) / w as u64).max(1) as u32)
}

/// Small RGBA snapshot of a monitor for the source picker (GDI StretchBlt; UI only, never streamed).
/// May come out black for exclusive-fullscreen games; the card still works without it.
pub fn monitor_thumbnail(device: &str, w: u32, h: u32, tw: u32) -> Option<(Vec<u8>, u32, u32)> {
    use windows::Win32::Graphics::Gdi::*;
    use windows::core::{HSTRING, PCWSTR, w};
    let th = thumb_height(w, h, tw)?;
    unsafe {
        let dev = HSTRING::from(device);
        let src = CreateDCW(w!("DISPLAY"), PCWSTR(dev.as_ptr()), PCWSTR::null(), None);
        if src.is_invalid() {
            return None;
        }
        let dst = CreateCompatibleDC(Some(src));
        if dst.is_invalid() {
            let _ = DeleteDC(src);
            return None;
        }
        let bmp = CreateCompatibleBitmap(src, tw as i32, th as i32);
        if bmp.is_invalid() {
            let _ = DeleteDC(dst);
            let _ = DeleteDC(src);
            return None;
        }
        let old = SelectObject(dst, bmp.into());
        SetStretchBltMode(dst, HALFTONE);
        let _ = SetBrushOrgEx(dst, 0, 0, None);
        let ok = StretchBlt(
            dst,
            0,
            0,
            tw as i32,
            th as i32,
            Some(src),
            0,
            0,
            w as i32,
            h as i32,
            SRCCOPY,
        )
        .as_bool();
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: tw as i32,
                biHeight: -(th as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (tw * th * 4) as usize];
        SelectObject(dst, old);
        let lines = GetDIBits(
            dst,
            bmp,
            0,
            th,
            Some(px.as_mut_ptr() as *mut _),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(dst);
        let _ = DeleteDC(src);
        if !ok || lines == 0 {
            return None;
        }
        for p in px.as_chunks_mut::<4>().0 {
            p.swap(0, 2); // BGRA -> RGBA
            p[3] = 255;
        }
        Some((px, tw, th))
    }
}

pub fn windows_list() -> Vec<Source> {
    unsafe extern "system" fn cb(hwnd: HWND, data: LPARAM) -> BOOL {
        let v = unsafe { &mut *(data.0 as *mut Vec<Source>) };
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || GetWindow(hwnd, GW_OWNER)
                    .map(|h| !h.is_invalid())
                    .unwrap_or(false)
            {
                return TRUE;
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if ex & WS_EX_TOOLWINDOW.0 != 0 {
                return TRUE;
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as _, 4);
            if cloaked != 0 {
                return TRUE;
            }
            let mut buf = [0u16; 256];
            let n = GetWindowTextW(hwnd, &mut buf);
            if n > 0 {
                let title = String::from_utf16_lossy(&buf[..n as usize]);
                if title != "Program Manager" {
                    v.push(Source::Window {
                        hwnd: hwnd.0 as isize,
                        title,
                    });
                }
            }
        }
        TRUE
    }
    let mut v = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

/// Selects a monitor index from a list of device names, matching by non-empty name first
/// (survives display hot-plug reordering) and falling back to `fallback_index`.
pub(crate) fn select_monitor_index(
    names: &[&str],
    wanted_name: &str,
    fallback_index: usize,
) -> Option<usize> {
    if !wanted_name.is_empty()
        && let Some(idx) = names.iter().position(|&n| n == wanted_name)
    {
        return Some(idx);
    }
    (fallback_index < names.len()).then_some(fallback_index)
}

fn item_for(src: &Source) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe {
        match src {
            Source::Monitor { index, name, .. } => {
                let list = monitors();
                let names: Vec<&str> = list
                    .iter()
                    .map(|(_, s)| match s {
                        Source::Monitor { name: n, .. } => n.as_str(),
                        _ => "",
                    })
                    .collect();
                let picked = select_monitor_index(&names, name, *index)
                    .ok_or_else(|| anyhow!("monitor {index} não existe"))?;
                Ok(interop.CreateForMonitor(list[picked].0)?)
            }
            Source::Window { hwnd, .. } => Ok(interop.CreateForWindow(HWND(*hwnd as _))?),
            Source::Webcam { .. } => Err(anyhow!("webcam não usa WGC")),
        }
    }
}

/// Frame limiter with an accumulator: `due` advances by exactly one interval per accepted frame,
/// so jittery sources average the target rate instead of snapping to coarser multiples.
pub(crate) fn limiter_accept(due: &AtomicI64, t: i64, interval: i64) -> bool {
    let tolerance = interval / 8;
    let d = due.load(Ordering::Relaxed);
    if t + tolerance < d {
        return false;
    }
    // Fell far behind (static screen, pause): restart the schedule from now.
    let next = if t - d > interval {
        t + interval
    } else {
        d + interval
    };
    due.store(next, Ordering::Relaxed);
    true
}

pub fn source_size(src: &Source) -> Result<(u32, u32)> {
    if let Source::Webcam { link, .. } = src {
        return crate::webcam::size(link);
    }
    let s = item_for(src)?.Size()?;
    Ok((s.Width as u32, s.Height as u32))
}

/// Called on the WGC thread for each new frame: texture + capture time in 100 ns units (QPC-based).
pub type OnFrame = Box<dyn FnMut(&ID3D11Texture2D, i64) + Send>;

/// Detects the active foreground window (ignoring desktop shell and instScreen itself) plus its
/// executable name, for 1-click Smart Game Share.
pub fn foreground_window() -> Option<(Source, Option<String>)> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return None;
        }
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n <= 0 {
            return None;
        }
        let title = String::from_utf16_lossy(&buf[..n as usize]);
        if title.is_empty() || title == "Program Manager" {
            return None;
        }
        let exe = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .ok()
            .and_then(|h| {
                let mut path = [0u16; 512];
                let mut len = path.len() as u32;
                let ok = QueryFullProcessImageNameW(
                    h,
                    PROCESS_NAME_FORMAT(0),
                    windows::core::PWSTR(path.as_mut_ptr()),
                    &mut len,
                )
                .is_ok();
                let _ = CloseHandle(h);
                if !ok || len == 0 {
                    return None;
                }
                let full = String::from_utf16_lossy(&path[..len as usize]);
                full.rsplit(['\\', '/']).next().map(String::from)
            });
        Some((
            Source::Window {
                hwnd: hwnd.0 as isize,
                title,
            },
            exe,
        ))
    }
}

pub struct Capture {
    // Keep `GraphicsCaptureItem` alive so its `Closed` event handler stays registered.
    wgc: Option<(
        GraphicsCaptureSession,
        Direct3D11CaptureFramePool,
        GraphicsCaptureItem,
    )>,
    _cam: Option<crate::webcam::Cam>,
    interval: Arc<AtomicI64>,
    pub closed: Arc<std::sync::atomic::AtomicBool>,
}

impl Capture {
    pub fn start(
        gpu: &Gpu,
        src: &Source,
        fps: u32,
        cursor: bool,
        on_frame: OnFrame,
    ) -> Result<Self> {
        let fps = fps.max(1);
        let interval = Arc::new(AtomicI64::new(10_000_000 / fps as i64));
        if let Source::Webcam { link, .. } = src {
            let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cam = crate::webcam::Cam::start(gpu, link, fps, on_frame, closed.clone())?;
            return Ok(Self {
                wgc: None,
                _cam: Some(cam),
                interval,
                closed,
            });
        }
        let item = item_for(src).context("não foi possível capturar essa fonte")?;
        let size = item.Size()?;
        if size.Width <= 0 || size.Height <= 0 {
            anyhow::bail!("A janela está minimizada ou sem tamanho válido.");
        }
        let dxgi: IDXGIDevice = gpu.device.cast()?;
        let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
        let d3d: IDirect3DDevice = inspectable.cast()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;

        // Software frame limiter on top of MinUpdateInterval (older Windows ignores it): never
        // capture at 240 Hz to send 60 (PRD §7 "Regras de desempenho").
        let interval_cb = interval.clone();
        let last = Arc::new(AtomicI64::new(0));
        let on_frame = Arc::new(Mutex::new(on_frame));
        let size_cell = Arc::new(Mutex::new(size));
        let d3d_cb = crate::gpu::SendCom(d3d.clone());
        pool.FrameArrived(&TypedEventHandler::new(
            move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
                let d3d_cb = &d3d_cb; // capture the whole SendCom, not its non-Send field (edition 2024)
                let Some(pool) = pool.as_ref() else {
                    return Ok(());
                };
                let frame = pool.TryGetNextFrame()?;
                let t = frame.SystemRelativeTime()?.Duration;
                let cs = frame.ContentSize()?;
                if cs.Width <= 0 || cs.Height <= 0 {
                    // Window minimized: ignore until it has a visible size again.
                    return Ok(());
                }
                {
                    let mut s = size_cell.lock().unwrap();
                    if cs.Width != s.Width || cs.Height != s.Height {
                        // Window resized: recreate buffers; only update `s` if Recreate succeeds.
                        pool.Recreate(
                            &d3d_cb.0,
                            DirectXPixelFormat::B8G8R8A8UIntNormalized,
                            2,
                            cs,
                        )?;
                        *s = cs;
                    }
                }
                if !limiter_accept(&last, t, interval_cb.load(Ordering::Relaxed)) {
                    return Ok(());
                }
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
                (on_frame.lock().unwrap())(&tex, t);
                Ok(())
            },
        ))?;

        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed2 = closed.clone();
        item.Closed(&TypedEventHandler::new(move |_, _| {
            closed2.store(true, Ordering::SeqCst);
            Ok(())
        }))?;

        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsBorderRequired(false);
        // Below the target on purpose: a game presenting on a 5 ms grid with a 16.7 ms minimum
        // would yield frames every 20 ms (50 fps). Our limiter does the exact decimation.
        let _ = session.SetMinUpdateInterval(TimeSpan {
            Duration: interval.load(Ordering::Relaxed) * 3 / 4,
        });
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        session.StartCapture()?;
        Ok(Self {
            wgc: Some((session, pool, item)),
            _cam: None,
            interval,
            closed,
        })
    }

    /// Dynamically updates the capture target FPS (for adaptive congestion downgrade/recovery).
    pub fn set_fps(&self, fps: u32) {
        let iv = 10_000_000 / fps.max(1) as i64;
        self.interval.store(iv, Ordering::Relaxed);
        if let Some((session, _, _)) = &self.wgc {
            let _ = session.SetMinUpdateInterval(TimeSpan {
                Duration: iv * 3 / 4,
            });
        }
    }

    /// Toggles mouse cursor capture live without restarting the stream.
    pub fn set_cursor(&self, on: bool) {
        if let Some((session, _, _)) = &self.wgc {
            let _ = session.SetIsCursorCaptureEnabled(on);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some((session, pool, _item)) = &self.wgc {
            let _ = session.Close();
            let _ = pool.Close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limiter_60_from_200hz() {
        let due = AtomicI64::new(0);
        let interval = 10_000_000 / 60;
        let accepted = (0..2000)
            .filter(|i| limiter_accept(&due, i * 50_000, interval))
            .count(); // 10 s at 200 Hz
        assert!((595..=605).contains(&accepted), "{accepted}");
    }
    #[test]
    fn limiter_passes_60hz() {
        let due = AtomicI64::new(0);
        let interval = 10_000_000 / 60;
        let accepted = (0..600)
            .filter(|i| limiter_accept(&due, i * interval + (i % 3) * 5_000, interval))
            .count();
        assert!(accepted >= 598, "{accepted}");
    }
}
