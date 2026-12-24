//! Region recording. The capture worker uses monotonic timestamps and never queues stale frames.
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};
use tiny_skia::{FilterQuality, Pixmap, Transform};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::{app, clipboard, dialogs, hud, screen, scroll, util};
use crate::kit::color::{Color, SELECTION_BLUE};
use crate::kit::geom::Rect;
use crate::kit::{export, gif as recording, image::RgbaImage, settings::ImageFormat};
use crate::render::{canvas::Canvas, text::Weight};
use crate::ui::chrome::Theme;

const PANEL: PCWSTR = w!("ShotlateGifPanel");
const RESULT: PCWSTR = w!("ShotlateGifResult");
const RED: Color = Color::rgb(0.88, 0.18, 0.21);

struct Capture {
    hwnd: HWND,
    border: Vec<HWND>,
    start: Instant,
    scale: f32,
    stop: Sender<(Instant, bool)>,
    stopping: bool,
}

struct Movie {
    path: PathBuf,
    duration: Duration,
    copied: bool,
}

impl Drop for Movie {
    fn drop(&mut self) {
        if !self.copied {
            let _ = fs::remove_file(&self.path);
            if let Some(dir) = self.path.parent() {
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

struct Preview {
    hwnd: HWND,
    scale: f32,
    decoder: gif::Decoder<BufReader<File>>,
    pixels: Pixmap,
    movie: Movie,
}

thread_local! {
    static ACTIVE: RefCell<Option<Capture>> = const { RefCell::new(None) };
    static PREVIEWS: RefCell<Vec<Preview>> = const { RefCell::new(Vec::new()) };
}

fn with_preview<R>(hwnd: HWND, f: impl FnOnce(&mut Preview) -> R) -> Option<R> {
    PREVIEWS.with(|v| v.try_borrow_mut().ok()?.iter_mut().find(|p| p.hwnd == hwnd).map(f))
}

pub fn register() {
    for class in [PANEL, RESULT] {
        unsafe {
            RegisterClassExW(&WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(proc),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            });
        }
    }
}

pub fn recording() -> bool {
    ACTIVE.with(|v| v.try_borrow().map_or(true, |v| v.is_some()))
}

pub fn stop() {
    request_stop(false);
}

fn request_stop(cancel: bool) {
    ACTIVE.with(|v| {
        if let Some(c) = v.borrow_mut().as_mut().filter(|c| !c.stopping) {
            c.stopping = true;
            let _ = c.stop.send((Instant::now(), cancel));
        }
    });
}

fn monitor(rect: RECT) -> Option<RECT> {
    screen::monitors()
        .into_iter()
        .map(|m| m.rect)
        .find(|m| rect.left >= m.left && rect.left < m.right && rect.top >= m.top && rect.top < m.bottom)
}

pub fn begin(rect: RECT, scale: f32) {
    if recording() {
        return;
    }
    let Some(m) = monitor(rect) else {
        return hud::show("找不到录制屏幕");
    };
    let (w, h) = ((268.0 * scale) as i32, (46.0 * scale) as i32);
    let x = (rect.right - w).clamp(m.left, (m.right - w).max(m.left));
    let y = if rect.bottom + 10 + h <= m.bottom { rect.bottom + 10 } else { (rect.top - 10 - h).max(m.top) };
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            PANEL,
            w!("Shotlate 录制 GIF"),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            None,
            None,
        )
    }) else {
        return hud::show("无法创建 GIF 录制面板");
    };
    let overlaps = y + h > rect.top && y < rect.bottom;
    let excluded = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok() };
    let border = scroll::create_border(rect, scale, [226, 47, 55, 255]);
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    ACTIVE.with(|v| *v.borrow_mut() = Some(Capture { hwnd, border, start, scale, stop: tx, stopping: false }));
    unsafe {
        if !overlaps || excluded {
            let _ = ShowWindow(hwnd, SW_SHOWNA);
        }
        SetTimer(Some(hwnd), 1, 200, None);
        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
    }
    app::refresh_tray_tip();
    std::thread::spawn(move || {
        let result = util::guarded(move || record(rect, scale, start, rx)).and_then(|r| r);
        util::run_on_ui(move || {
            if let Some(c) = ACTIVE.with(|v| v.borrow_mut().take()) {
                unsafe {
                    let _ = DestroyWindow(c.hwnd);
                    for h in c.border {
                        let _ = DestroyWindow(h);
                    }
                }
            }
            app::refresh_tray_tip();
            match result {
                Ok(Some(movie)) => {
                    if let Err(e) = preview(movie, m, scale) {
                        hud::show(&format!("GIF 预览失败：{e}"));
                    }
                }
                Ok(None) => hud::show("已取消录制"),
                Err(e) => hud::show(&format!("GIF 录制失败：{e}")),
            }
        });
    });
}

fn temporary_file() -> std::io::Result<(Movie, File)> {
    let root = std::env::temp_dir().join("Shotlate GIF");
    fs::create_dir_all(&root)?;
    // Copied files must stay available for paste. Only prune our own stale GIFs.
    for entry in fs::read_dir(&root)?.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("recording-") || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if let Ok(files) = fs::read_dir(entry.path()) {
            for f in files.flatten() {
                if f.path().extension().is_some_and(|e| e == "gif")
                    && f.file_type().is_ok_and(|t| t.is_file())
                    && f.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 86_400)
                {
                    let _ = fs::remove_file(f.path());
                }
            }
            let _ = fs::remove_dir(entry.path());
        }
    }
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let dir = root.join(format!("recording-{}-{stamp}", std::process::id()));
    fs::create_dir(&dir)?;
    let path = dir.join(export::default_file_name(ImageFormat::Png, app::local_time())).with_extension("gif");
    let file = File::create_new(&path)?;
    Ok((Movie { path, duration: Duration::ZERO, copied: false }, file))
}

fn record(rect: RECT, scale: f32, start: Instant, rx: Receiver<(Instant, bool)>) -> Result<Option<Movie>, String> {
    let (mut movie, file) = temporary_file().map_err(|e| e.to_string())?;
    let mut encoder = recording::Encoder::new(BufWriter::new(file));
    let interval = Duration::from_secs_f64(1.0 / recording::FPS as f64);
    let mut next = start;
    let end = loop {
        let now = Instant::now();
        if now.duration_since(start) >= recording::MAX_DURATION {
            break now;
        }
        let Some(pixels) = screen::grab(&rect) else {
            if encoder.frames == 0 {
                return Err("无法读取屏幕画面".into());
            }
            break now;
        };
        let (w, h) = recording::dimensions(pixels.width(), pixels.height(), scale);
        let data = if (w, h) == (pixels.width(), pixels.height()) {
            pixels.take()
        } else {
            let mut fit = Pixmap::new(w, h).ok_or("录制尺寸无效")?;
            let mut c = Canvas::new(fit.as_mut(), Transform::identity());
            c.draw_image(pixels.as_ref(), &Rect::new(0.0, 0.0, w as f32, h as f32), FilterQuality::Bilinear, 1.0);
            fit.take()
        };
        if !encoder.add(RgbaImage { width: w, height: h, data }, now.duration_since(start)).map_err(|e| e.to_string())? {
            break now;
        }
        next += interval;
        if next < Instant::now() {
            next = Instant::now();
        }
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok((_, true)) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            Ok((at, false)) => break at,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    movie.duration = end.duration_since(start).min(recording::MAX_DURATION);
    encoder.finish(movie.duration).map_err(|e| e.to_string())?;
    Ok(Some(movie))
}

fn decoder(path: &Path) -> Result<gif::Decoder<BufReader<File>>, String> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    options.check_frame_consistency(true);
    options.read_info(BufReader::new(File::open(path).map_err(|e| e.to_string())?)).map_err(|e| e.to_string())
}

fn preview(movie: Movie, m: RECT, scale: f32) -> Result<(), String> {
    let decoder = decoder(&movie.path)?;
    let (w, h) = (decoder.width() as u32, decoder.height() as u32);
    let pixels = Pixmap::new(w, h).ok_or("无效尺寸")?;
    let (mw, mh) = ((m.right - m.left) as f32 / scale, (m.bottom - m.top) as f32 / scale);
    let width = (w as f32 + 32.0).max(360.0).min(mw - 48.0);
    let height = (h as f32 + 108.0).max(200.0).min(mh - 80.0);
    let (pw, ph) = ((width * scale) as i32, (height * scale) as i32);
    let size = fs::metadata(&movie.path).map_err(|e| e.to_string())?.len() as f32 / 1024.0;
    let title = util::wide(&format!("GIF · {w} × {h} · {:.1} 秒 · {size:.0} KB", movie.duration.as_secs_f32()));
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            RESULT,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            (m.left + m.right - pw) / 2,
            (m.top + m.bottom - ph) / 2,
            pw,
            ph,
            None,
            None,
            None,
            None,
        )
    }
    .map_err(|e| e.to_string())?;
    util::disable_ime(hwnd);
    PREVIEWS.with(|v| v.borrow_mut().push(Preview { hwnd, scale, decoder, pixels, movie }));
    advance(hwnd);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

fn advance(hwnd: HWND) {
    let delay = with_preview(hwnd, |p| -> Option<u32> {
        let frame = match p.decoder.read_next_frame().ok()? {
            Some(frame) => frame,
            None => {
                p.decoder = decoder(&p.movie.path).ok()?;
                p.decoder.read_next_frame().ok()??
            }
        };
        let stride = p.pixels.width() as usize * 4;
        for (y, row) in frame.buffer.chunks_exact(frame.width as usize * 4).enumerate() {
            let offset = (frame.top as usize + y) * stride + frame.left as usize * 4;
            let dst = p.pixels.data_mut().get_mut(offset..offset + row.len())?;
            for (pixel, color) in dst.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                if color[3] != 0 {
                    pixel.copy_from_slice(color);
                }
            }
        }
        Some((frame.delay as u32 * 10).max(20))
    })
    .flatten();
    unsafe {
        if let Some(ms) = delay {
            SetTimer(Some(hwnd), 1, ms, None);
            let _ = InvalidateRect(Some(hwnd), None, false);
        } else {
            let _ = KillTimer(Some(hwnd), 1);
            hud::show("GIF 无法播放，仍可复制或保存");
        }
    }
}

fn output(hwnd: HWND, save: bool) {
    let Some(path) = with_preview(hwnd, |p| p.movie.path.clone()) else { return };
    if save {
        let dir = app::save_directory();
        let target = export::unique_path(&dir, &path.file_name().unwrap_or_default().to_string_lossy());
        if let Err(e) = fs::create_dir_all(&dir).and_then(|_| fs::copy(&path, &target)) {
            return dialogs::warn(Some(hwnd), "保存失败", &e.to_string());
        }
        hud::show(&format!("已保存到 {}", target.display()));
    } else {
        if !clipboard::set_gif(&path) {
            return hud::show("复制失败，请重试");
        }
        with_preview(hwnd, |p| p.movie.copied = true);
        hud::show("已复制 GIF");
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

fn buttons(w: f32, h: f32, panel: bool) -> [Rect; 2] {
    let width = if panel { 64.0 } else { 84.0 };
    [Rect::new(w - 18.0 - 2.0 * width, h - 38.0, width, 30.0), Rect::new(w - 10.0 - width, h - 38.0, width, 30.0)]
}

fn paint(hwnd: HWND, panel: bool, scale: f32, size: RECT) {
    let mut ps = PAINTSTRUCT::default();
    let dc = unsafe { BeginPaint(hwnd, &mut ps) };
    let theme = Theme { dark: util::is_dark_mode() };
    if let Some(mut pixels) = Pixmap::new(size.right as u32, size.bottom as u32) {
        let (w, h) = (size.right as f32 / scale, size.bottom as f32 / scale);
        let mut c = Canvas::new(pixels.as_mut(), Transform::from_scale(scale, scale));
        c.fill_rect(&Rect::new(0.0, 0.0, w, h), theme.panel());
        let labels = if panel {
            let secs = ACTIVE.with(|v| v.borrow().as_ref().map_or(0, |r| r.start.elapsed().as_secs()));
            c.fill_oval(&Rect::new(14.0, 18.0, 10.0, 10.0), RED);
            c.text_centered(
                &format!("GIF  {}:{:02}", secs / 60, secs % 60),
                &Rect::new(30.0, 0.0, 86.0, h),
                14.0,
                Weight::Bold,
                theme.label(),
            );
            ["取消", "停止"]
        } else {
            with_preview(hwnd, |p| {
                let (pw, ph) = (p.pixels.width() as f32, p.pixels.height() as f32);
                let fit = ((w - 16.0) / pw).min((h - 60.0) / ph).min(1.0);
                let r = Rect::new((w - pw * fit) / 2.0, (h - 46.0 - ph * fit) / 2.0, pw * fit, ph * fit);
                c.draw_image(p.pixels.as_ref(), &r, FilterQuality::Bilinear, 1.0);
            });
            c.text_centered("关闭窗口即放弃", &Rect::new(6.0, h - 38.0, 106.0, 30.0), 12.0, Weight::Regular, theme.secondary());
            ["保存 (S)", "复制 (C)"]
        };
        for (i, r) in buttons(w, h, panel).iter().enumerate() {
            c.fill_rounded(
                r,
                6.0,
                if i == 0 {
                    theme.hover()
                } else if panel {
                    RED
                } else {
                    SELECTION_BLUE
                },
            );
            c.text_centered(labels[i], r, 13.0, Weight::Regular, if i == 0 { theme.label() } else { Color::white(1.0) });
        }
        util::blit(dc, 0, 0, &pixels);
    }
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let capture = ACTIVE.with(|v| v.try_borrow().ok()?.as_ref().filter(|c| c.hwnd == hwnd).map(|c| c.scale));
    let panel = capture.is_some();
    let scale = capture.or_else(|| with_preview(hwnd, |p| p.scale)).unwrap_or(1.0);
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_TIMER => {
            if panel {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else {
                advance(hwnd);
            }
            return LRESULT(0);
        }
        WM_PAINT | WM_LBUTTONUP => {
            let mut size = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut size);
            }
            if msg == WM_PAINT {
                paint(hwnd, panel, scale, size);
            } else {
                let (x, y) = util::lparam_point(lp);
                let pt = crate::kit::geom::Point::new(x as f32 / scale, y as f32 / scale);
                if let Some(i) = buttons(size.right as f32 / scale, size.bottom as f32 / scale, panel).iter().position(|r| r.contains(pt)) {
                    if panel {
                        request_stop(i == 0);
                    } else {
                        output(hwnd, i == 0);
                    }
                }
            }
            return LRESULT(0);
        }
        WM_KEYDOWN if !panel => {
            match wp.0 {
                0x43 | 13 => output(hwnd, false),
                0x53 => output(hwnd, true),
                27 => unsafe {
                    let _ = DestroyWindow(hwnd);
                },
                _ => {}
            }
            return LRESULT(0);
        }
        WM_CLOSE if panel => {
            request_stop(true);
            return LRESULT(0);
        }
        WM_DESTROY => PREVIEWS.with(|v| v.borrow_mut().retain(|p| p.hwnd != hwnd)),
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
