//! Clipboard: images as CF_DIB (what WeChat, QQ and Office read) plus "PNG" (what browsers and editors prefer),
//! and plain text.

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};
use windows::core::w;

use crate::kit::image::RgbaImage;

/// Opens the clipboard, retrying briefly: another app may hold it for a moment.
pub fn open(owner: Option<HWND>) -> bool {
    for _ in 0..10 {
        if unsafe { OpenClipboard(owner) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

fn global(bytes: &[u8]) -> Option<HGLOBAL> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Some(h)
    }
}

pub(super) fn put(format: u32, bytes: &[u8]) -> bool {
    let Some(h) = global(bytes) else { return false };
    // On success the clipboard owns the memory; otherwise free it.
    if unsafe { SetClipboardData(format, Some(HANDLE(h.0))) }.is_err() {
        unsafe {
            let _ = GlobalFree(Some(h));
        }
        return false;
    }
    true
}

/// A packed DIB: BITMAPINFOHEADER + 32-bit BGRA rows, bottom-up.
fn dib(img: &RgbaImage) -> Vec<u8> {
    let header = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: img.width as i32,
        biHeight: img.height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: img.width * img.height * 4,
        ..Default::default()
    };
    let mut out = Vec::with_capacity(std::mem::size_of::<BITMAPINFOHEADER>() + img.data.len());
    out.extend_from_slice(unsafe { std::slice::from_raw_parts(&header as *const _ as *const u8, std::mem::size_of::<BITMAPINFOHEADER>()) });
    let stride = img.width as usize * 4;
    for row in (0..img.height as usize).rev() {
        for p in img.data[row * stride..(row + 1) * stride].chunks_exact(4) {
            out.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
    }
    out
}

pub fn set_image(owner: HWND, img: &RgbaImage) -> bool {
    let png = img.encode_png().ok();
    let dib = dib(img);
    if !open(Some(owner)) {
        return false;
    }
    let ok = unsafe {
        let _ = EmptyClipboard();
        let mut ok = put(CF_DIB.0 as u32, &dib);
        if let Some(png) = png {
            let format = RegisterClipboardFormatW(w!("PNG"));
            if format != 0 {
                ok |= put(format, &png);
            }
        }
        ok
    };
    unsafe {
        let _ = CloseClipboard();
    }
    ok
}

pub fn set_text(owner: HWND, text: &str) -> bool {
    let mut units: Vec<u16> = text.replace("\r\n", "\n").replace('\n', "\r\n").encode_utf16().collect();
    units.push(0);
    let bytes = unsafe { std::slice::from_raw_parts(units.as_ptr() as *const u8, units.len() * 2) };
    if !open(Some(owner)) {
        return false;
    }
    let ok = unsafe {
        let _ = EmptyClipboard();
        put(CF_UNICODETEXT.0 as u32, bytes)
    };
    unsafe {
        let _ = CloseClipboard();
    }
    ok
}

const MAX_IMAGE_BYTES: usize = 256 << 20;

fn read_bytes(format: u32) -> Option<Vec<u8>> {
    use windows::Win32::System::{DataExchange::GetClipboardData, Memory::GlobalSize};
    unsafe {
        let h = HGLOBAL(GetClipboardData(format).ok()?.0);
        let len = GlobalSize(h);
        if len == 0 || len > MAX_IMAGE_BYTES { return None; }
        let p = GlobalLock(h) as *const u8;
        if p.is_null() { return None; }
        let bytes = std::slice::from_raw_parts(p, len).to_vec();
        let _ = GlobalUnlock(h);
        Some(bytes)
    }
}

/// WIC expects a BMP file header before the packed DIB.
fn bitmap_file(dib: Vec<u8>) -> Option<Vec<u8>> {
    if dib.len() < 40 { return None; }
    let word = |i: usize| u32::from_le_bytes([dib[i], dib[i + 1], dib[i + 2], dib[i + 3]]);
    let header = word(0);
    let depth = u16::from_le_bytes([dib[14], dib[15]]);
    let palette = match word(32) {
        0 if depth <= 8 => 1 << depth,
        n => n,
    };
    let masks = if header == 40 && word(16) == 3 { 12 } else { 0 };
    let offset = header.checked_add(masks)?.checked_add(palette.checked_mul(4)?)?;
    if header < 40 || offset as usize >= dib.len() { return None; }
    let mut file = Vec::with_capacity(14 + dib.len());
    file.extend_from_slice(b"BM");
    file.extend_from_slice(&(14 + dib.len() as u32).to_le_bytes());
    file.extend_from_slice(&[0; 4]);
    file.extend_from_slice(&(offset + 14).to_le_bytes());
    file.extend(dib);
    Some(file)
}

fn decode(bytes: &[u8], budget: usize) -> Option<RgbaImage> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::SHCreateMemStream;
    unsafe {
        let stream = SHCreateMemStream(Some(bytes))?;
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height).ok()?;
        let len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if len == 0 || len > budget || width > 65535 || height > 65535 { return None; }
        let source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppRGBA, &frame).ok()?;
        let mut data = vec![0; len];
        source.CopyPixels(std::ptr::null(), width * 4, &mut data).ok()?;
        Some(RgbaImage { width, height, data })
    }
}

fn files() -> Vec<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::{DataExchange::GetClipboardData, Ole::CF_HDROP};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    unsafe {
        let Ok(handle) = GetClipboardData(CF_HDROP.0 as u32) else { return vec![] };
        let drop = HDROP(handle.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        (0..count.min(128)).filter_map(|i| {
            let len = DragQueryFileW(drop, i, None);
            if len == 0 || len > 32767 { return None; }
            let mut path = vec![0; len as usize + 1];
            if DragQueryFileW(drop, i, Some(&mut path)) != len { return None; }
            Some(std::ffi::OsString::from_wide(&path[..len as usize]).into())
        }).collect()
    }
}

pub fn pin_images() {
    use super::{hud, pin, screen, util};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::System::Ole::CF_DIBV5;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    if super::overlay::is_active() { return; }
    if !open(Some(util::app_window())) { return hud::show("剪贴板被占用，请重试"); }
    let paths = files();
    let png = read_bytes(unsafe { RegisterClipboardFormatW(w!("PNG")) });
    let bitmap = read_bytes(CF_DIB.0 as u32).or_else(|| read_bytes(CF_DIBV5.0 as u32));
    unsafe { let _ = CloseClipboard(); }
    let mut cursor = POINT::default();
    unsafe { let _ = GetCursorPos(&mut cursor); }
    let monitors = screen::monitors();
    let Some(m) = monitors.iter().find(|m| {
        cursor.x >= m.rect.left && cursor.x < m.rect.right && cursor.y >= m.rect.top && cursor.y < m.rect.bottom
    }).or(monitors.first()) else { return };
    let rect = m.rect;
    std::thread::spawn(move || {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
            return util::run_on_ui(|| hud::show("无法初始化图片解码器"));
        }
        let mut images = Vec::new();
        let mut budget = MAX_IMAGE_BYTES;
        for path in paths {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp" | "tif" | "tiff" | "heic" | "ico" | "avif") { continue; }
            // A clipboard file reference must not trigger an unsolicited network share connection.
            if !matches!(path.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_))) { continue; }
            if !path.is_absolute() || !path.metadata().is_ok_and(|m| m.is_file() && m.len() <= MAX_IMAGE_BYTES as u64) { continue; }
            if let Some(img) = std::fs::read(path).ok().and_then(|bytes| decode(&bytes, budget)) {
                budget -= img.data.len();
                images.push(img);
            }
        }
        if images.is_empty() {
            images.extend(png.as_deref().and_then(|b| decode(b, budget))
                .or_else(|| bitmap.and_then(bitmap_file).and_then(|b| decode(&b, budget))));
        }
        unsafe { CoUninitialize(); }
        util::run_on_ui(move || {
            if images.is_empty() { return hud::show("剪贴板里没有可用的图片"); }
            let (w, h) = ((rect.right - rect.left) as f32, (rect.bottom - rect.top) as f32);
            for (i, img) in images.into_iter().enumerate() {
                let zoom = (w * 0.8 / img.width as f32).min(h * 0.8 / img.height as f32).min(1.0);
                let offset = (i % 8) as i32 * 18;
                let x = rect.left + ((w - img.width as f32 * zoom) / 2.0) as i32 + offset;
                let y = rect.top + ((h - img.height as f32 * zoom) / 2.0) as i32 + offset;
                pin::create_fitted(img, POINT { x, y }, w * 0.8, h * 0.8);
            }
        });
    });
}

pub(super) fn file_drop(paths: &[&std::path::Path]) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let mut drop = vec![0u8; 20]; // DROPFILES followed by a double-NUL-terminated list of UTF-16 paths.
    drop[0] = 20;
    drop[16] = 1;
    for path in paths {
        for unit in path.as_os_str().encode_wide().chain([0]) { drop.extend(unit.to_le_bytes()); }
    }
    drop.extend([0, 0]);
    drop
}

/// File-drop clients need the temporary file to outlive the result window.
pub fn set_gif(path: &std::path::Path) -> bool {
    use windows::Win32::System::Ole::CF_HDROP;
    let Ok(data) = std::fs::read(path) else { return false };
    let drop = file_drop(&[path]);
    if !open(Some(super::util::app_window())) { return false; }
    unsafe {
        let _ = EmptyClipboard();
        let mut ok = put(CF_HDROP.0 as u32, &drop);
        for format in [w!("GIF"), w!("image/gif")] {
            let id = RegisterClipboardFormatW(format);
            if id != 0 { ok |= put(id, &data); }
        }
        let _ = CloseClipboard();
        ok
    }
}

/// Exercise the same WIC path used for clipboard bitmaps and Explorer file drops.
pub fn check_decoding() -> bool {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() { return false; }
    let mut image = RgbaImage::filled(9, 7, [20, 80, 175, 255]);
    image.data[0..4].copy_from_slice(&[230, 85, 60, 255]);
    let bmp = bitmap_file(dib(&image)).and_then(|b| decode(&b, MAX_IMAGE_BYTES));
    let png = image.encode_png().ok().and_then(|b| decode(&b, MAX_IMAGE_BYTES));
    let jpg = image.encode_jpeg(90).ok().and_then(|b| decode(&b, MAX_IMAGE_BYTES));
    unsafe { CoUninitialize(); }
    png.as_ref() == Some(&image) && bmp.as_ref() == Some(&image) && jpg.is_some_and(|i| (i.width, i.height) == (9, 7))
}
