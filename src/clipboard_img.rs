//! Reads an image from the Windows clipboard (CF_DIB — screenshots, Snipping Tool, browser Copy Image)
//! and encodes it to a compact PNG in memory using Windows Imaging Component (WIC), zero extra crates.

use std::ffi::c_void;
use std::path::PathBuf;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

const CF_DIB: u32 = 8;

#[link(name = "user32")]
unsafe extern "system" {
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn OpenClipboard(hwnd: *mut c_void) -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn CloseClipboard() -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalSize(hmem: *mut c_void) -> usize;
    fn GlobalLock(hmem: *mut c_void) -> *const u8;
    fn GlobalUnlock(hmem: *mut c_void) -> i32;
}

/// Returns a temporary PNG file path if the Windows clipboard currently holds an image.
pub fn grab_clipboard_png() -> Option<PathBuf> {
    let bmp = read_clipboard_bmp()?;
    let png = bmp_to_png(&bmp).unwrap_or(bmp);
    let ext = if png.starts_with(b"\x89PNG") { "png" } else { "bmp" };
    let path = std::env::temp_dir().join(format!(
        "instscreen-paste-{}.{}",
        crate::community::now_secs(),
        ext
    ));
    std::fs::write(&path, png).ok()?;
    Some(path)
}

fn read_clipboard_bmp() -> Option<Vec<u8>> {
    unsafe {
        if IsClipboardFormatAvailable(CF_DIB) == 0 {
            return None;
        }
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let result = (|| -> Option<Vec<u8>> {
            let hmem = GetClipboardData(CF_DIB);
            if hmem.is_null() {
                return None;
            }
            let size = GlobalSize(hmem);
            if !(40..=48 * 1024 * 1024).contains(&size) {
                return None;
            }
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                return None;
            }
            let dib = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(hmem);
            let hdr_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
            if hdr_size < 40 || hdr_size > dib.len() {
                return None;
            }
            let bpp = u16::from_le_bytes(dib[14..16].try_into().ok()?);
            let comp = u32::from_le_bytes(dib[16..20].try_into().ok()?);
            let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;
            let palette = if clr_used > 0 {
                clr_used * 4
            } else if bpp <= 8 {
                (1usize << bpp) * 4
            } else if comp == 3 && hdr_size == 40 {
                12 // BI_BITFIELDS 3 DWORD masks
            } else {
                0
            };
            let off_bits = (14 + hdr_size + palette).min(14 + dib.len()) as u32;
            let file_size = (14 + dib.len()) as u32;
            let mut bmp = Vec::with_capacity(14 + dib.len());
            bmp.extend_from_slice(b"BM");
            bmp.extend_from_slice(&file_size.to_le_bytes());
            bmp.extend_from_slice(&0u32.to_le_bytes());
            bmp.extend_from_slice(&off_bits.to_le_bytes());
            bmp.extend_from_slice(&dib);
            Some(bmp)
        })();
        let _ = CloseClipboard();
        result
    }
}

fn bmp_to_png(bmp: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::System::Com::IStream;
    use windows::Win32::UI::Shell::SHCreateMemStream;
    let _com = crate::audio::ComGuard::init();
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let in_stream: IStream = SHCreateMemStream(Some(bmp))?;
        let dec = factory
            .CreateDecoderFromStream(
                &in_stream,
                std::ptr::null(),
                WICDecodeMetadataCacheOnLoad,
            )
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;

        let out_stream: IStream = SHCreateMemStream(None)?;
        let enc = factory
            .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
            .ok()?;
        enc.Initialize(&out_stream, WICBitmapEncoderNoCache).ok()?;
        let mut enc_frame = None;
        enc.CreateNewFrame(&mut enc_frame, std::ptr::null_mut())
            .ok()?;
        let enc_frame = enc_frame?;
        enc_frame.Initialize(None).ok()?;
        enc_frame.WriteSource(&frame, std::ptr::null()).ok()?;
        enc_frame.Commit().ok()?;
        enc.Commit().ok()?;

        // Read PNG bytes back from memory IStream
        let mut stat = windows::Win32::System::Com::STATSTG::default();
        out_stream
            .Stat(&mut stat, windows::Win32::System::Com::STATFLAG_NONAME)
            .ok()?;
        let len = stat.cbSize as usize;
        if len == 0 || len > crate::files::MAX_FILE as usize {
            return None;
        }
        out_stream
            .Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None)
            .ok()?;
        let mut out = vec![0u8; len];
        let mut read = 0u32;
        out_stream
            .Read(out.as_mut_ptr() as *mut _, len as u32, Some(&mut read))
            .ok()
            .ok()?;
        out.truncate(read as usize);
        Some(out)
    }
}
