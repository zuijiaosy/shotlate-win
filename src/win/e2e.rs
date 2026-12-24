//! `--e2e <out-dir>`: an end-to-end run against the real app in the interactive session, driven with SendInput
//! like a person would: hotkey, drag, keys, Chinese input, copy, save, OCR, pin, settings. Every step is logged
//! as PASS / FAIL / INFO and screenshotted into `out-dir`, so a run inside a VM can be reviewed from the host.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, IsClipboardFormatAvailable};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock, GlobalSize};
use windows::Win32::System::Ole::CF_DIB;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MAPVK_VK_TO_VSC, MapVirtualKeyW,
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RETURN, VK_SHIFT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::{screen, util};

struct Run {
    out: PathBuf,
    /// Recorded demo frames and how long each stays on screen (seconds).
    frames: Vec<(String, f32)>,
    log: std::fs::File,
    failed: usize,
    width: i32,
    height: i32,
}

impl Run {
    fn line(&mut self, s: &str) {
        println!("{s}");
        let _ = writeln!(self.log, "{s}");
    }
    fn check(&mut self, ok: bool, what: &str) {
        if ok {
            self.line(&format!("PASS {what}"));
        } else {
            self.failed += 1;
            self.line(&format!("FAIL {what}"));
        }
    }
    fn info(&mut self, s: &str) {
        self.line(&format!("INFO {s}"));
    }
    /// One frame of the recorded demo, pointer included.
    fn frame(&mut self, hold: f32) {
        let name = format!("f{:03}.png", self.frames.len());
        if let Some(pix) = screen::monitors().first().and_then(|m| screen::grab_with_cursor(&m.rect)) {
            let _ = pix.save_png(self.out.join(&name));
            self.frames.push((name, hold));
        }
    }
    fn shot(&mut self, name: &str) {
        let monitors = screen::monitors();
        if let Some(pix) = monitors.first().and_then(|m| screen::grab(&m.rect)) {
            let _ = pix.save_png(self.out.join(format!("{name}.png")));
        }
    }
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn find(class: PCWSTR, title: PCWSTR) -> Option<HWND> {
    unsafe { FindWindowW(class, title).ok() }.filter(|h| !h.0.is_null())
}

fn wait_for(timeout_ms: u64, mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(timeout_ms) {
        if f() {
            return true;
        }
        sleep(100);
    }
    f()
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn send(inputs: &[INPUT]) {
    unsafe {
        SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn key_input(vk: u16, up: bool) -> INPUT {
    // With the scan code too, like a real keyboard: IMEs look at it.
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, time: 0, dwExtraInfo: 0 } },
    }
}

/// Text of a window in another process (GetWindowText can't read other processes' controls).
fn window_text(h: HWND) -> String {
    let mut buf = vec![0u16; 8192];
    let n = unsafe { SendMessageW(h, WM_GETTEXT, Some(WPARAM(buf.len())), Some(LPARAM(buf.as_mut_ptr() as isize))) }.0 as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// Presses `vk` with `modifiers` held.
fn chord(modifiers: &[u16], vk: u16) {
    let mut v: Vec<INPUT> = modifiers.iter().map(|m| key_input(*m, false)).collect();
    v.push(key_input(vk, false));
    v.push(key_input(vk, true));
    v.extend(modifiers.iter().rev().map(|m| key_input(*m, true)));
    send(&v);
    sleep(150);
}

fn key(vk: u16) {
    chord(&[], vk);
}

/// Types lowercase ASCII letters and digits as key presses (so an IME sees them).
fn type_keys(s: &str) {
    for c in s.chars() {
        let vk = c.to_ascii_uppercase() as u16;
        send(&[key_input(vk, false), key_input(vk, true)]);
        sleep(60);
    }
}

fn mouse(run: &Run, x: i32, y: i32, flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) -> INPUT {
    // Absolute coordinates are 0–65535 across the primary monitor.
    // Pixel p maps to the centre of its normalized cell, so it rounds back to exactly p.
    let nx = ((x * 2 + 1) * 65536 / (run.width.max(1) * 2)).min(65535);
    let ny = ((y * 2 + 1) * 65536 / (run.height.max(1) * 2)).min(65535);
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: nx, dy: ny, mouseData: 0, dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE, time: 0, dwExtraInfo: 0 } } }
}

fn move_to(run: &Run, x: i32, y: i32) {
    send(&[mouse(run, x, y, Default::default())]);
    sleep(40);
}

fn click(run: &Run, x: i32, y: i32) {
    move_to(run, x, y);
    send(&[mouse(run, x, y, MOUSEEVENTF_LEFTDOWN)]);
    sleep(60);
    send(&[mouse(run, x, y, MOUSEEVENTF_LEFTUP)]);
    sleep(150);
}

fn drag(run: &Run, from: (i32, i32), to: (i32, i32)) {
    move_to(run, from.0, from.1);
    send(&[mouse(run, from.0, from.1, MOUSEEVENTF_LEFTDOWN)]);
    sleep(60);
    for i in 1..=12 {
        let x = from.0 + (to.0 - from.0) * i / 12;
        let y = from.1 + (to.1 - from.1) * i / 12;
        move_to(run, x, y);
    }
    send(&[mouse(run, to.0, to.1, MOUSEEVENTF_LEFTUP)]);
    sleep(200);
}

/// The text on the clipboard, if any.
fn clipboard_text() -> Option<String> {
    unsafe {
        if !crate::win::clipboard::open(None) {
            return None;
        }
        let result = GetClipboardData(windows::Win32::System::Ole::CF_UNICODETEXT.0 as u32).ok().and_then(|h| {
            let hg = windows::Win32::Foundation::HGLOBAL(h.0);
            let p = GlobalLock(hg) as *const u16;
            if p.is_null() {
                return None;
            }
            let mut n = 0;
            while *p.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            let _ = GlobalUnlock(hg);
            Some(s)
        });
        let _ = CloseClipboard();
        result
    }
}

/// Width and height of the image on the clipboard, if any.
fn clipboard_image_size() -> Option<(i32, i32)> {
    unsafe {
        if IsClipboardFormatAvailable(CF_DIB.0 as u32).is_err() {
            return None;
        }
        if !crate::win::clipboard::open(None) {
            return None;
        }
        let result = GetClipboardData(CF_DIB.0 as u32).ok().and_then(|h| {
            let hg = windows::Win32::Foundation::HGLOBAL(h.0);
            let p = GlobalLock(hg) as *const windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
            if p.is_null() {
                return None;
            }
            let size = ((*p).biWidth, (*p).biHeight.abs());
            let _ = GlobalUnlock(hg);
            Some(size)
        });
        let _ = CloseClipboard();
        result
    }
}

fn clipboard_image() -> Option<crate::kit::image::RgbaImage> {
    use crate::kit::image::RgbaImage;
    unsafe {
        if !super::clipboard::open(None) { return None; }
        let image = GetClipboardData(CF_DIB.0 as u32).ok().and_then(|h| {
            let hg = windows::Win32::Foundation::HGLOBAL(h.0);
            let p = GlobalLock(hg) as *const u8;
            if p.is_null() { return None; }
            let result = (|| {
                let size = GlobalSize(hg);
                let header = &*(p as *const windows::Win32::Graphics::Gdi::BITMAPINFOHEADER);
                if header.biBitCount != 32 || header.biWidth <= 0 || header.biHeight == 0 { return None; }
                let (w, h) = (header.biWidth as u32, header.biHeight.unsigned_abs());
                let bytes = w as usize * h as usize * 4;
                if size < header.biSize as usize + bytes { return None; }
                let data = std::slice::from_raw_parts(p.add(header.biSize as usize), bytes);
                let mut image = RgbaImage::filled(w, h, [255; 4]);
                for y in 0..h { for x in 0..w {
                    let source_y = if header.biHeight > 0 { h - y - 1 } else { y };
                    let i = (source_y as usize * w as usize + x as usize) * 4;
                    let j = (y as usize * w as usize + x as usize) * 4;
                    image.data[j..j+4].copy_from_slice(&[data[i+2], data[i+1], data[i], 255]);
                } }
                Some(image)
            })();
            let _ = GlobalUnlock(hg); result
        });
        let _ = CloseClipboard(); image
    }
}

fn overlay() -> Option<HWND> {
    find(w!("ShotlateOverlay"), PCWSTR::null())
}

/// Presses the capture shortcut the user configured (it may not be the default).
fn start_capture() {
    use crate::kit::settings::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
    if std::env::args().nth(3).as_deref() != Some("demo") {
        chord(&[VK_MENU.0, VK_SHIFT.0], 0x41);
        return;
    }
    let path = crate::app_paths::settings_file();
    let sc = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<crate::kit::settings::Settings>(&b).ok())
        .map(|s| s.capture_shortcut)
        .unwrap_or(crate::kit::settings::Shortcut::CAPTURE);
    let mut mods = Vec::new();
    for (bit, vk) in [(MOD_CONTROL, VK_CONTROL.0), (MOD_ALT, VK_MENU.0), (MOD_SHIFT, VK_SHIFT.0), (MOD_WIN, 0x5B)] {
        if sc.modifiers & bit != 0 {
            mods.push(vk);
        }
    }
    chord(&mods, sc.vk as u16);
}

/// Closes a message box of the app titled `title` with `button` (IDYES / IDNO / IDOK).
fn answer_dialog(title: &str, button: MESSAGEBOX_RESULT) -> bool {
    let t = util::wide(title);
    match find(w!("#32770"), PCWSTR(t.as_ptr())) {
        Some(dlg) => unsafe {
            let _ = PostMessageW(Some(dlg), WM_COMMAND, WPARAM(button.0 as usize), LPARAM(0));
            true
        },
        None => false,
    }
}

// A window showing the OCR test image at a known place, for OCR and pin tests.
static IMAGE: &[u8] = include_bytes!("../../tests/data/mixed.png");

unsafe extern "system" fn image_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_APP + 75 {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, wp.0 as isize);
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false);
        }
        return LRESULT(0);
    }
    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
        let mode = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
        let bytes: &[u8] = match mode {
            1 => include_bytes!("../../tests/data/qr.png"),
            2 => include_bytes!("../../tests/data/barcode.png"),
            _ => IMAGE,
        };
        if mode != 0 {
            let mut white = tiny_skia::Pixmap::new(1400, 560).unwrap();
            white.fill(tiny_skia::Color::WHITE);
            util::blit(hdc, 0, 0, &white);
        }
        if let Ok(pix) = tiny_skia::Pixmap::decode_png(bytes) {
            util::blit(hdc, 0, 0, &pix);
        }
        unsafe {
            let _ = EndPaint(hwnd, &ps);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn show_image_window(x: i32, y: i32) {
    std::thread::spawn(move || unsafe {
        let class = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(image_proc), lpszClassName: w!("ShotlateE2EImage"), ..Default::default() };
        RegisterClassExW(&class);
        let Ok(hwnd) = CreateWindowExW(WS_EX_TOPMOST, w!("ShotlateE2EImage"), w!("OCR test image"), WS_POPUP | WS_VISIBLE, x, y, 1400, 560, None, None, None, None) else { return };
        let _ = SetForegroundWindow(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

pub fn run(out: &Path) -> i32 {
    // `--e2e <out> <section>` runs only that section (capture, save, ocr, pin, settings, translate).
    let only = std::env::args().nth(3);
    // `demo` (the README recording) only runs when asked for by name.
    let want = |name: &str| only.as_deref().is_none_or(|o| o == name);
    let _ = std::fs::create_dir_all(out);
    let Ok(log) = std::fs::File::create(out.join("e2e.log")) else { return 2 };
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let mut run = Run { out: out.to_path_buf(), frames: Vec::new(), log, failed: 0, width, height };
    run.info(&format!("screen {width}x{height}, dpi {}", unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() }));

    // Exercise the shipped executable with an isolated roaming profile. Never replace a user's API key.
    let demo_mode = only.as_deref() == Some("demo");
    if !demo_mode && find(w!("ShotlateApp"), PCWSTR::null()).is_some() {
        run.check(false, "quit the running Shotlate before starting an isolated test");
        return 1;
    }
    let profile = out.canonicalize().unwrap_or_else(|_| out.to_owned()).join(format!("profile-{}", std::process::id()));
    let mut child = None;
    // 1. The app: start it if it isn't running, and answer the first-launch question (download the models).
    if find(w!("ShotlateApp"), PCWSTR::null()).is_none() {
        let exe = std::env::current_exe().unwrap_or_default();
        // No inherited output handles: the scheduled task running this would otherwise stay "running" while the app lives.
        let null = std::process::Stdio::null;
        let mut cmd = std::process::Command::new(exe);
        if !demo_mode {
            if std::fs::create_dir(&profile).is_err() {
                run.check(false, "create isolated profile");
                return 1;
            }
            if only.as_deref() == Some("pin-local") {
                if let Err(e) = local_translation(&profile) {
                    run.check(false, &format!("prepare local translation service: {e}"));
                    return 1;
                }
                cmd.env("DEEPSEEK_API_KEY", "local-self-check");
            }
            if only.as_deref() == Some("pin-live") {
                if let Some(name) = std::env::args().nth(4) {
                    let engine = match name.as_str() {
                        "bilibili" | "free" | "google" | "bing" => name,
                        _ => { run.check(false, "unknown live translation engine"); return 1; }
                    };
                    let dir = profile.join("Shotlate");
                    let config = serde_json::json!({ "translationEngine": engine });
                    if std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join("settings.json"), config.to_string())).is_err() {
                        run.check(false, "save live translation test settings");
                        return 1;
                    }
                }
            }
            cmd.env("APPDATA", &profile);
        }
        child = cmd.env("SHOTLATE_TRACE", "1").stdin(null()).stdout(null()).stderr(null()).spawn().ok();
    }
    let launched = wait_for(15_000, || find(w!("ShotlateApp"), PCWSTR::null()).is_some_and(|h| {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)); }
        demo_mode || child.as_ref().is_some_and(|c| c.id() == pid)
    }));
    run.check(launched, "app starts and creates its window");
    if !launched { return 1; }
    sleep(1500);
    run.shot("00-started");
    if wait_for(5_000, || answer_dialog("欢迎使用 Shotlate", IDYES)) {
        run.info("first-launch dialog answered: download the models");
    }
    let models = crate::app_paths::models_dir();
    let downloaded = wait_for(240_000, || crate::ocr::models::is_ready(&models));
    run.check(downloaded, "recognition models download on first launch");
    sleep(1500);
    run.shot("01-after-download");

    // Shared by the sections: the selection used in capture / save, and the test image used by ocr / pin / translate.
    let (x0, y0, x1, y1) = (width / 8, height / 8, width * 5 / 8, height * 5 / 8);
    let (ix, iy) = (width / 10, height / 10);
    if only.as_deref() == Some("demo") {
        demo(&mut run);
        run.line(&format!("DONE {} failed", run.failed));
        return if run.failed > 0 { 1 } else { 0 };
    }
    if want("esc") {
    // 1b. Esc right after the shortcut, before the mouse has moved, cancels the capture. Another app
    // (Notepad, clicked into) holds the foreground first, as in real use.
    let _ = std::process::Command::new("notepad.exe").spawn();
    wait_for(10_000, || find(w!("Notepad"), PCWSTR::null()).is_some());
    sleep(1500);
    let notepad = find(w!("Notepad"), PCWSTR::null());
    for attempt in 1..=3 {
        if let Some(np) = notepad {
            let mut r = windows::Win32::Foundation::RECT::default();
            unsafe {
                let _ = GetWindowRect(np, &mut r);
            }
            click(&run, (r.left + r.right) / 2, (r.top + r.bottom) / 2);
            sleep(300);
            run.info(&format!("before the shortcut the foreground is {}", class_of(unsafe { GetForegroundWindow() })));
        }
        start_capture();
        let open = wait_for(5_000, || overlay().is_some());
        sleep(300);
        let fg = unsafe { GetForegroundWindow() };
        run.info(&format!("attempt {attempt}: overlay open {open}, foreground {}", class_of(fg)));
        // Attempt 2: Esc pressed before letting go of Alt (Alt+Esc is a system shortcut).
        if attempt == 2 {
            chord(&[VK_MENU.0], VK_ESCAPE.0);
            sleep(300);
            run.info(&format!("after Alt+Esc the foreground is {}", class_of(unsafe { GetForegroundWindow() })));
        }
        key(VK_ESCAPE.0);
        let closed = wait_for(2_000, || overlay().is_none());
        run.check(closed, &format!("Esc right after the shortcut cancels the capture (attempt {attempt})"));
        if !closed {
            run.shot(&format!("esc-failed-{attempt}"));
            key(VK_ESCAPE.0);
            key(VK_ESCAPE.0);
            wait_for(2_000, || overlay().is_none());
        }
        sleep(500);
    }
    if let Some(np) = notepad {
        unsafe {
            let _ = PostMessageW(Some(np), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        sleep(800);
    }
    }
    if want("capture") {
    // 2. Capture: hotkey, focus, drag, annotate, Chinese text, copy.
    start_capture();
    let open = wait_for(5_000, || overlay().is_some());
    run.check(open, "the capture shortcut opens the overlay");
    sleep(500);
    let fg = unsafe { GetForegroundWindow() };
    run.check(class_of(fg) == "ShotlateOverlay", &format!("overlay has keyboard focus (foreground is {})", class_of(fg)));
    move_to(&run, width / 3, height / 3);
    sleep(300);
    run.shot("02-overlay");
    drag(&run, (x0, y0), (x1, y1));
    run.shot("03-selected");
    key(0x31);
    drag(&run, (x0 + 40, y0 + 40), (x0 + 200, y0 + 140));
    key(0x32);
    drag(&run, (x1 - 60, y1 - 60), (x0 + 220, y0 + 150));
    run.shot("04-annotated");
    key(0x36);
    click(&run, x0 + 60, y1 - 80);
    type_keys("nihao");
    sleep(600);
    run.shot("05-ime-composing");
    key(VK_SPACE.0);
    sleep(600);
    let typed = overlay().and_then(|o| unsafe { FindWindowExW(Some(o), None, w!("EDIT"), PCWSTR::null()) }.ok()).map(window_text).unwrap_or_default();
    run.check(typed.contains('你'), &format!("Pinyin + Space commits Chinese into the text annotation ({typed:?})"));
    run.shot("05b-ime-committed");
    type_keys("shotlate");
    key(VK_RETURN.0);
    sleep(300);
    run.shot("06-text-typed");
    key(VK_ESCAPE.0);
    sleep(200);
    run.shot("07-text-committed");
    chord(&[VK_CONTROL.0], 0x43);
    let closed = wait_for(3_000, || overlay().is_none());
    run.check(closed, "Ctrl+C closes the overlay");
    sleep(200);
    run.shot("08-hud-copied");
    let size = clipboard_image_size();
    run.check(size == Some((x1 - x0, y1 - y0)), &format!("clipboard has the selection's image ({size:?}, expected {:?})", (x1 - x0, y1 - y0)));

    }
    if want("save") {
    // 3. Save with Ctrl+S.
    let downloads = super::app::downloads_dir();
    let before = std::fs::read_dir(&downloads).map(|d| d.count()).unwrap_or(0);
    start_capture();
    wait_for(5_000, || overlay().is_some());
    sleep(400);
    drag(&run, (x0, y0), (x0 + 300, y0 + 200));
    chord(&[VK_CONTROL.0], 0x53);
    let saved = wait_for(4_000, || std::fs::read_dir(&downloads).map(|d| d.count()).unwrap_or(0) > before);
    run.check(saved, &format!("Ctrl+S saves into {}", downloads.display()));
    sleep(300);
    run.shot("09-saved");

    }
    if want("ocr") || want("pin") || want("translate") || want("parity") || want("pin-live") || want("pin-local") || want("gif") {
        show_image_window(ix, iy);
        sleep(1500);
    }
    if want("ocr") {
    // 4. OCR on a window showing the test image.
    start_capture();
    wait_for(5_000, || overlay().is_some());
    sleep(400);
    drag(&run, (ix + 5, iy + 5), ((ix + 1100).min(width - 60), (iy + 360).min(height - 120)));
    key(0x58);
    let ocr_text = {
        let mut text = String::new();
        wait_for(30_000, || {
            let Some(o) = overlay() else { return false };
            let Ok(edit) = (unsafe { FindWindowExW(Some(o), None, w!("EDIT"), PCWSTR::null()) }) else { return false };
            text = window_text(edit);
            text.len() > 10
        });
        text
    };
    sleep(300);
    run.shot("10-ocr");
    run.check(ocr_text.contains("quick brown fox") && ocr_text.contains("截图"), "X recognizes the text into the OCR panel");
    key(0x43);
    run.check(wait_for(2000, || clipboard_text().is_some_and(|s| s.contains("quick brown fox"))) &&
        overlay().is_some() && overlay_edit_texts().is_empty(), "C copies the OCR panel, closes it and keeps the selection");
    key(VK_ESCAPE.0);
    wait_for(2_000, || overlay().is_none());

    }
    if want("pin") {
    // 5. Pin with T, then close it with Esc.
    start_capture();
    wait_for(5_000, || overlay().is_some());
    sleep(400);
    drag(&run, (ix + 10, iy + 10), (ix + 500, iy + 200));
    key(0x54);
    let pinned = wait_for(3_000, || find(w!("ShotlatePin"), PCWSTR::null()).is_some());
    run.check(pinned, "T pins the selection");
    sleep(400);
    run.shot("11-pin");
    if let Some(pin) = find(w!("ShotlatePin"), PCWSTR::null()) {
        unsafe {
            let _ = SetForegroundWindow(pin);
        }
        // The pin recognizes its text in the background; then a double-click on "quick" selects the word.
        // Recognition is shared with the earlier sections and may still be busy, so retry for a while.
        let (qx, qy) = (ix + 105, iy + 161);
        let mut word = String::new();
        for _ in 0..6 {
            sleep(2_000);
            move_to(&run, qx, qy);
            for _ in 0..2 {
                send(&[mouse(&run, qx, qy, MOUSEEVENTF_LEFTDOWN)]);
                send(&[mouse(&run, qx, qy, MOUSEEVENTF_LEFTUP)]);
                sleep(60);
            }
            sleep(300);
            chord(&[VK_CONTROL.0], 0x43);
            sleep(300);
            word = clipboard_text().unwrap_or_default();
            if word == "quick" {
                break;
            }
        }
        run.shot("11b-pin-word-selected");
        run.check(word == "quick", &format!("double-click selects a word on a pin, Ctrl+C copies it ({word:?})"));
        chord(&[VK_CONTROL.0], 0x41);
        chord(&[VK_CONTROL.0], 0x43);
        sleep(300);
        let all = clipboard_text().unwrap_or_default();
        run.check(all.contains("quick brown fox") && all.contains('\n'), &format!("Ctrl+A then Ctrl+C copies all of the pin's text ({} chars)", all.chars().count()));
        run.shot("11c-pin-all-selected");
        key(VK_ESCAPE.0);
        run.check(find(w!("ShotlatePin"), PCWSTR::null()).is_some(), "first Esc only clears the text selection");
        key(VK_ESCAPE.0);
        run.check(wait_for(2_000, || find(w!("ShotlatePin"), PCWSTR::null()).is_none()), "Esc closes the pin");
    }

    }
    if want("parity") { parity_test(&mut run, ix, iy); }
    if only.as_deref() == Some("gif") { gif_test(&mut run, ix, iy); }
    if matches!(only.as_deref(), Some("pin-live" | "pin-local")) { pin_live(&mut run, ix, iy); }
    if want("settings") {
    // 6. Settings: every pane, clicked in the menu; then 测试连接 with a wrong key (kept for step 7).
    // The topmost test image would cover the settings; hide it until step 7.
    let image = find(w!("ShotlateE2EImage"), PCWSTR::null());
    if let Some(img) = image {
        unsafe {
            let _ = ShowWindow(img, SW_HIDE);
        }
    }
    if let Some(app) = find(w!("ShotlateApp"), PCWSTR::null()) {
        unsafe {
            let _ = PostMessageW(Some(app), WM_APP + 3, WPARAM(0), LPARAM(0));
        }
    }
    let settings = wait_for(3_000, || find(w!("ShotlateSettings"), PCWSTR::null()).is_some());
    run.check(settings, "settings window opens");
    if let Some(s) = find(w!("ShotlateSettings"), PCWSTR::null()) {
        sleep(500);
        let scale = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(s) }.max(96) as f32 / 96.0;
        let at = |p: crate::kit::geom::Point| {
            let mut pt = windows::Win32::Foundation::POINT { x: (p.x * scale) as i32, y: (p.y * scale) as i32 };
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::ClientToScreen(s, &mut pt);
            }
            (pt.x, pt.y)
        };
        use crate::ui::settings_view::{api_key_center, sidebar_center, test_button_center, engine_center};
        for pane in 0..4 {
            let (x, y) = at(sidebar_center(pane));
            click(&run, x, y);
            sleep(400);
            run.shot(&format!("13-settings-{pane}"));
        }
        let (x, y) = at(sidebar_center(2));
        click(&run, x, y);
        let (x, y) = at(engine_center(crate::kit::translator::TranslationEngine::Llm));
        click(&run, x, y);
        let (x, y) = at(api_key_center());
        click(&run, x, y);
        chord(&[VK_CONTROL.0], 0x41);
        type_keys("sk0000test");
        let (x, y) = at(test_button_center());
        click(&run, x, y);
        sleep(8_000);
        run.shot("14-settings-test-connection");
        run.check(find(w!("ShotlateApp"), PCWSTR::null()).is_some(), "测试连接 with a wrong key reports it instead of crashing");
        unsafe {
            let _ = PostMessageW(Some(s), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    if let Some(img) = image {
        unsafe {
            let _ = ShowWindow(img, SW_SHOWNA);
        }
        sleep(500);
    }

    }
    if want("translate") {
    // 7. Translation with a wrong key goes to the network and must come back as a message, never a crash.
    start_capture();
    wait_for(5_000, || overlay().is_some());
    sleep(400);
    drag(&run, (ix + 5, iy + 5), ((ix + 1100).min(width - 60), (iy + 360).min(height - 120)));
    key(0x59);
    sleep(8_000);
    run.shot("15-translate-wrong-key");
    run.check(find(w!("ShotlateApp"), PCWSTR::null()).is_some() && overlay().is_some(), "Y with a wrong key shows the error instead of crashing");
    key(VK_ESCAPE.0);
    key(VK_ESCAPE.0);
    wait_for(2_000, || overlay().is_none());

    }
    if let Some(img) = find(w!("ShotlateE2EImage"), PCWSTR::null()) {
        unsafe { let _ = ShowWindow(img, SW_HIDE); }
    }
    if want("scroll") { scroll_test(&mut run); }
    if let Some(app) = find(w!("ShotlateApp"), PCWSTR::null()) {
        unsafe { let _ = PostMessageW(Some(app), WM_CLOSE, WPARAM(0), LPARAM(0)); }
    }
    run.check(wait_for(5000, || child.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_some())), "isolated app exits cleanly");
    let _ = std::fs::remove_file(profile.join("Shotlate").join("api-key"));
    run.line(&format!("DONE {} failed", run.failed));
    if run.failed > 0 { 1 } else { 0 }
}

/// Moves the pointer from `from` to `to` in `steps`, recording a frame at each step.
fn glide(run: &mut Run, from: (i32, i32), to: (i32, i32), steps: i32, down: bool) {
    move_to(run, from.0, from.1);
    if down {
        send(&[mouse(run, from.0, from.1, MOUSEEVENTF_LEFTDOWN)]);
        sleep(60);
    }
    for i in 1..=steps {
        let (x, y) = (from.0 + (to.0 - from.0) * i / steps, from.1 + (to.1 - from.1) * i / steps);
        move_to(run, x, y);
        sleep(30);
        run.frame(0.05);
    }
    if down {
        send(&[mouse(run, to.0, to.1, MOUSEEVENTF_LEFTUP)]);
        sleep(200);
    }
}

/// Types pinyin, one frame per key, then commits the first candidate.
fn type_pinyin(run: &mut Run, s: &str) {
    for c in s.chars() {
        type_keys(&c.to_string());
        sleep(80);
        run.frame(0.12);
    }
    key(VK_SPACE.0);
    sleep(400);
    run.frame(0.5);
}

// Shown in Notepad as the thing being captured.
const DEMO_TEXT: &str = "Shotlate for Windows\r\n\r\n按 Alt+Shift+A 开始截图，拖出选区后标注。\r\n按 X 识别文字，按 Y 翻译，按 T 贴到屏幕上。\r\nEnter 复制，Ctrl+S 保存到“下载”文件夹。\r\n\r\nScreenshots stay on your computer.\r\nOnly the recognized text is sent for translation.\r\n";

thread_local! { static SCROLL_Y: std::cell::Cell<i32> = const { std::cell::Cell::new(0) }; }
unsafe extern "system" fn scroll_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEWHEEL {
        let delta = ((wp.0 >> 16) as u16 as i16) as i32;
        SCROLL_Y.with(|s| s.set((s.get() - delta / 120 * 60).clamp(0, 1800)));
        unsafe { let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false); }
        return LRESULT(0);
    }
    if msg == WM_PAINT {
        use crate::kit::{color::Color, geom::{Point, Rect}};
        use crate::render::{canvas::Canvas, text::Weight};
        let mut ps = PAINTSTRUCT::default(); let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
        // Paint the whole test region, including the strip behind the overlapping controller.
        if let Some(mut pix) = tiny_skia::Pixmap::new(920, 500) {
            pix.fill(tiny_skia::Color::from_rgba8(217, 230, 245, 255));
            let offset = SCROLL_Y.with(|s| s.get());
            let mut c = Canvas::new(pix.as_mut(), tiny_skia::Transform::identity());
            c.fill_rect(&Rect::new(0.0, 0.0, 560.0, 500.0), Color::white(1.0));
            c.save(); c.clip_rect(&Rect::new(0.0, 24.0, 560.0, 446.0));
            for n in 0..80 {
                let y = 24.0 + n as f32 * 32.0 - offset as f32;
                if y < -32.0 || y > 470.0 { continue; }
                c.fill_rect(&Rect::new(0.0, y, 560.0, 32.0), if n % 2 == 0 { Color::rgb(0.94, 0.97, 0.98) } else { Color::white(1.0) });
                c.text(&format!("{:02}  Shotlate · 滚动截图 · capture and translate", n + 1), Point::new(18.0, y + 6.0), 15.0, Weight::Regular, Color::rgb(0.12, 0.16, 0.2));
                c.fill_rect(&Rect::new(490.0, y + 8.0, (n * 17 % 45 + 5) as f32, 10.0), Color::rgb(0.18, 0.6, 0.38));
            }
            c.restore();
            c.fill_rect(&Rect::new(0.0, 0.0, 560.0, 24.0), Color::rgb(0.1, 0.38, 0.55));
            c.text("Shotlate 长截图演示", Point::new(16.0, 3.0), 14.0, Weight::Bold, Color::white(1.0));
            c.fill_rect(&Rect::new(0.0, 470.0, 560.0, 30.0), Color::rgb(0.2, 0.24, 0.27));
            c.text("固定底栏只保留一次", Point::new(16.0, 477.0), 13.0, Weight::Regular, Color::white(1.0));
            util::blit(hdc, 0, 0, &pix);
        }
        unsafe { let _ = EndPaint(hwnd, &ps); } return LRESULT(0);
    }
    if msg == WM_APP + 72 { SCROLL_Y.with(|s| s.set(0)); unsafe { let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false); } return LRESULT(0); }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
fn scroll_test(run: &mut Run) {
    // Keep controls above the taskbar and notification flyouts on the 1024 × 768 VM.
    const TOP: i32 = 18;
    std::thread::spawn(move || unsafe {
        let class = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(scroll_proc), lpszClassName: w!("ShotlateScrollDemo"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassExW(&class);
        let Ok(hwnd) = CreateWindowExW(WS_EX_TOPMOST, w!("ShotlateScrollDemo"), w!("长截图演示"), WS_POPUP | WS_VISIBLE, 30, TOP, 560, 500, None, None, None, None) else { return };
        let _ = SetForegroundWindow(hwnd);
        let mut msg = MSG::default(); while GetMessageW(&mut msg, None, 0, 0).as_bool() { let _ = TranslateMessage(&msg); DispatchMessageW(&msg); }
    });
    run.check(wait_for(5000, || find(w!("ShotlateScrollDemo"), PCWSTR::null()).is_some()), "scroll demo opens");
    let capture = |run: &Run| {
        start_capture(); wait_for(5000, || overlay().is_some()); sleep(300);
        drag(run, (30, TOP), (590, TOP + 500)); key(0x53);
        wait_for(5000, || find(w!("ShotlateScroll"), w!("Shotlate 长截图")).is_some()); sleep(400);
    };
    let state = || find(w!("ShotlateScroll"), w!("Shotlate 长截图")).map(|h| unsafe { SendMessageW(h, crate::win::scroll::TEST_STATE, Some(WPARAM(0)), Some(LPARAM(0))).0 }).unwrap_or(0);
    let button = |run: &Run, index: usize, finished: bool| {
        if let Some(hwnd) = find(w!("ShotlateScroll"), w!("Shotlate 长截图")) {
            let mut r = windows::Win32::Foundation::RECT::default(); unsafe { let _ = GetClientRect(hwnd, &mut r); }
            let scale = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
            let center = crate::ui::scroll_view::buttons(r.right as f32 / scale, r.bottom as f32 / scale, finished)[index].0.center();
            let mut p = windows::Win32::Foundation::POINT { x: (center.x * scale) as i32, y: (center.y * scale) as i32 };
            unsafe { let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut p); }
            let on_panel = || unsafe { WindowFromPoint(p) == hwnd };
            if wait_for(1500, on_panel) {
                click(run, p.x, p.y);
            } else if finished && index == 3 {
                // A notification may cover only the bottom-right close button.
                unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
            }
        }
    };
    let result_ready = || {
        let Some(hwnd) = find(w!("ShotlateScroll"), PCWSTR::null()) else { return false };
        unsafe { GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0 && GetForegroundWindow() == hwnd }
    };
    capture(run); move_to(run, 250, 300);
    for _ in 0..6 {
        let mut input = mouse(run, 250, 300, windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_WHEEL);
        input.Anonymous.mi.mouseData = (-120i32) as u32; send(&[input]); sleep(450);
    }
    run.check(state() / 2 > 700, "manual scrolling appends real desktop frames");
    run.shot("16-scroll-manual"); button(run, 1, false);
    run.check(wait_for(4000, result_ready), "manual result window accepts keyboard commands");
    run.info(&format!("scroll result foreground: {}", class_of(unsafe { GetForegroundWindow() })));
    run.shot("17-scroll-result"); if result_ready() { key(0x43); sleep(300); }
    run.check(clipboard_image_size().is_some_and(|(w, h)| w == 560 && h > 700), "finished long screenshot copies at full resolution");
    if let Some((w, h)) = clipboard_image_size() { run.info(&format!("long clipboard {w}x{h}")); }
    let count = || std::fs::read_dir(super::app::downloads_dir()).map(|d| d.count()).unwrap_or(0);
    let before = count();
    if result_ready() { key(0x53); }
    run.check(wait_for(3000, || count() > before), "S saves the long screenshot");
    if result_ready() { key(0x54); sleep(300); }
    run.check(find(w!("ShotlatePin"), PCWSTR::null()).is_some(), "long screenshot can be pinned");
    if let Some(p) = find(w!("ShotlatePin"), PCWSTR::null()) { unsafe { let _ = PostMessageW(Some(p), WM_CLOSE, WPARAM(0), LPARAM(0)); } }
    button(run, 3, true); sleep(300);
    capture(run); key(VK_ESCAPE.0); sleep(300);
    run.check(find(w!("ShotlateScroll"), PCWSTR::null()).is_none(), "Esc cancels long capture while another app has focus");
    if let Some(target) = find(w!("ShotlateScrollDemo"), PCWSTR::null()) { unsafe { SendMessageW(target, WM_APP + 72, Some(WPARAM(0)), Some(LPARAM(0))); } }
    capture(run); button(run, 0, false); sleep(350); move_to(run, 950, 700); sleep(350);
    run.check(state() > 0 && state() % 2 == 0, "moving outside the region pauses automatic scrolling");
    button(run, 0, false);
    for _ in 0..65 { sleep(250); run.frame(0.25); if state() / 2 > 2100 && state() % 2 == 0 { break; } }
    run.shot("18-scroll-auto");
    run.check(state() / 2 > 2100 && state() % 2 == 0, "automatic scrolling reaches the bottom and finishes");
    if wait_for(3000, result_ready) { key(VK_RETURN.0); sleep(300); }
    run.check(clipboard_image_size().is_some_and(|(_, h)| h >= 2200), "automatic result has the full page");
    if let Some(image) = clipboard_image() {
        if let Ok(bytes) = image.encode_png() { let _ = std::fs::write(run.out.join("scroll-long.png"), bytes); }
    }
    button(run, 3, true);
    let wide_rect = windows::Win32::Foundation::RECT { left: 30, top: TOP, right: 950, bottom: TOP + 500 };
    if let Some(target) = find(w!("ShotlateScrollDemo"), PCWSTR::null()) {
        unsafe {
            let _ = SetWindowPos(target, Some(HWND_TOPMOST), 30, TOP, 920, 500, SWP_SHOWWINDOW);
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(target), None, false);
            let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        }
    }
    wait_for(2500, || find(w!("ShotlateHud"), PCWSTR::null()).is_none());
    sleep(350);
    let baseline = screen::grab(&wide_rect).map(|p| crate::kit::image::RgbaImage { width: p.width(), height: p.height(), data: p.take() });
    start_capture(); wait_for(5000, || overlay().is_some()); sleep(300);
    drag(run, (30, TOP), (950, TOP + 500)); key(0x53);
    run.check(wait_for(5000, || state() / 2 == 500), "wide region starts with the panel inside the region");
    run.shot("19-scroll-wide"); button(run, 1, false);
    run.check(wait_for(4000, result_ready), "wide result opens");
    button(run, 0, true); sleep(300);
    let actual = clipboard_image();
    if actual != baseline {
        for (name, image) in [("wide-expected.png", &baseline), ("wide-actual.png", &actual)] {
            if let Some(bytes) = image.as_ref().and_then(|i| i.encode_png().ok()) {
                let _ = std::fs::write(run.out.join(name), bytes);
            }
        }
        run.info(&format!("wide region image size: {:?}", clipboard_image_size()));
    }
    run.check(actual.is_some() && actual == baseline, "overlapping control panel is excluded from captured pixels");
    button(run, 3, true);
    if let Some(target) = find(w!("ShotlateScrollDemo"), PCWSTR::null()) { unsafe { let _ = PostMessageW(Some(target), WM_CLOSE, WPARAM(0), LPARAM(0)); } }
}

/// `--e2e <out> demo`: records the README's capture flow on the real desktop, frame by frame, with an
/// ffconcat list (`frames.ffconcat`) for ffmpeg. Geometry below assumes the VM's 1024×768 screen.
fn demo(run: &mut Run) {
    let file = std::env::temp_dir().join("Shotlate 使用说明.txt");
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(DEMO_TEXT.as_bytes());
    let _ = std::fs::write(&file, bytes);
    chord(&[VK_LWIN.0], 0x44);
    sleep(800);
    let _ = std::process::Command::new("notepad.exe").arg(&file).spawn();
    let found = wait_for(10_000, || find(w!("Notepad"), PCWSTR::null()).is_some());
    run.check(found, "Notepad opens the demo text");
    sleep(1500);
    let (nx, ny, nw, nh) = (150, 90, 720, 470);
    if let Some(np) = find(w!("Notepad"), PCWSTR::null()) {
        unsafe {
            let _ = SetWindowPos(np, None, nx, ny, nw, nh, SWP_NOZORDER | SWP_SHOWWINDOW);
            let _ = SetForegroundWindow(np);
        }
    }
    sleep(500);
    for _ in 0..3 {
        chord(&[VK_CONTROL.0], 0xBB);
    }
    sleep(800);
    move_to(run, 940, 680);
    sleep(300);
    run.frame(1.0);

    // Capture: the pointer glides onto Notepad, which gets highlighted.
    start_capture();
    run.check(wait_for(5_000, || overlay().is_some()), "the capture shortcut opens the overlay");
    sleep(600);
    run.frame(0.4);
    glide(run, (940, 680), (nx + 420, ny + 300), 10, false);
    run.frame(1.2);

    // Drag a selection around the text.
    let (sx0, sy0, sx1, sy1) = (nx + 10, ny + 86, nx + nw - 30, ny + 306);
    glide(run, (sx0, sy0), (sx1, sy1), 14, true);
    run.frame(1.0);

    // Rectangle, arrow, then two numbers with captions.
    key(0x31);
    run.frame(0.3);
    glide(run, (nx + 42, ny + 140), (nx + 162, ny + 168), 8, true);
    run.frame(0.5);
    key(0x32);
    glide(run, (nx + 470, ny + 100), (nx + 172, ny + 150), 8, true);
    run.frame(0.5);
    key(0x37);
    click(run, nx + 436, ny + 179);
    run.frame(0.3);
    type_pinyin(run, "shibie");
    click(run, nx + 426, ny + 204);
    run.frame(0.3);
    type_pinyin(run, "baocun");
    key(VK_ESCAPE.0);
    sleep(300);
    run.frame(1.0);

    // X: recognized text in the editable panel.
    key(0x58);
    let recognized = wait_for(30_000, || overlay_edit_texts().iter().any(|t| t.contains("Windows")));
    run.check(recognized, "X shows the recognized text");
    sleep(300);
    run.frame(2.5);
    run.shot("demo-ocr");
    key(VK_ESCAPE.0);
    sleep(300);

    // T: pin it, then select text on the pin like in a text field.
    key(0x54);
    let pinned = wait_for(3_000, || find(w!("ShotlatePin"), PCWSTR::null()).is_some());
    run.check(pinned, "T pins the selection");
    sleep(500);
    run.frame(1.0);
    sleep(3_000);
    let (wx, wy) = (nx + 300, ny + 254);
    glide(run, (sx1 - 40, sy1 - 20), (wx, wy), 8, false);
    for _ in 0..2 {
        send(&[mouse(run, wx, wy, MOUSEEVENTF_LEFTDOWN)]);
        send(&[mouse(run, wx, wy, MOUSEEVENTF_LEFTUP)]);
        sleep(60);
    }
    sleep(300);
    run.frame(1.2);
    run.shot("demo-pin-word");
    glide(run, (nx + 22, ny + 145), (nx + 350, ny + 254), 10, true);
    run.frame(0.6);
    chord(&[VK_CONTROL.0], 0x43);
    sleep(200);
    run.frame(1.6);
    run.shot("demo-pin-copied");
    key(VK_ESCAPE.0);
    key(VK_ESCAPE.0);
    sleep(400);
    run.frame(1.0);

    // The settings window's panes, each cropped to the window (README's settings.gif).
    if let Some(app) = find(w!("ShotlateApp"), PCWSTR::null()) {
        unsafe {
            let _ = PostMessageW(Some(app), WM_APP + 3, WPARAM(0), LPARAM(0));
        }
    }
    run.check(wait_for(3_000, || find(w!("ShotlateSettings"), PCWSTR::null()).is_some()), "settings window opens");
    if let Some(s) = find(w!("ShotlateSettings"), PCWSTR::null()) {
        sleep(600);
        let scale = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(s) }.max(96) as f32 / 96.0;
        let mut frame = windows::Win32::Foundation::RECT::default();
        unsafe {
            let _ = windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                s,
                windows::Win32::Graphics::Dwm::DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut frame as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<windows::Win32::Foundation::RECT>() as u32,
            );
        }
        for pane in 0..4 {
            let p = crate::ui::settings_view::sidebar_center(pane);
            let mut pt = windows::Win32::Foundation::POINT { x: (p.x * scale) as i32, y: (p.y * scale) as i32 };
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::ClientToScreen(s, &mut pt);
            }
            click(run, pt.x, pt.y);
            // Park the pointer outside the window so no hover state shows.
            move_to(run, frame.right + 40, frame.bottom + 20);
            sleep(500);
            if let Some(pix) = screen::grab(&frame) {
                let _ = pix.save_png(run.out.join(format!("settings-{pane}.png")));
            }
        }
        unsafe {
            let _ = PostMessageW(Some(s), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    let mut list = String::from("ffconcat version 1.0\n");
    for (name, hold) in &run.frames {
        list.push_str(&format!("file {name}\nduration {hold}\n"));
    }
    if let Some((last, _)) = run.frames.last() {
        list.push_str(&format!("file {last}\n"));
    }
    let _ = std::fs::write(run.out.join("frames.ffconcat"), list);
    if let Some(np) = find(w!("Notepad"), PCWSTR::null()) {
        unsafe {
            let _ = PostMessageW(Some(np), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Texts of the overlay's EDIT children (the hidden text input and the OCR panel).
fn overlay_edit_texts() -> Vec<String> {
    let Some(o) = overlay() else { return Vec::new() };
    let mut texts = Vec::new();
    let mut after: Option<HWND> = None;
    while let Ok(h) = unsafe { FindWindowExW(Some(o), after, w!("EDIT"), PCWSTR::null()) } {
        if h.0.is_null() {
            break;
        }
        texts.push(window_text(h));
        after = Some(h);
    }
    texts
}

fn fixture(mode: usize) {
    if let Some(img) = find(w!("ShotlateE2EImage"), PCWSTR::null()) {
        unsafe { let _ = PostMessageW(Some(img), WM_APP + 75, WPARAM(mode), LPARAM(0)); }
        sleep(380);
    }
}

fn tray(run: &Run, row: usize, submenu: bool) {
    let Some(app) = find(w!("ShotlateApp"), PCWSTR::null()) else { return };
    move_to(run, 70, 70);
    unsafe { let _ = PostMessageW(Some(app), WM_APP + 2, WPARAM(0), LPARAM(WM_CONTEXTMENU as isize)); }
    let popup = || find(w!("#32768"), PCWSTR::null());
    if !wait_for(2500, || popup().is_some()) { return; }
    let center = |menu: HWND, index: usize| -> Option<(i32, i32)> {
        let mut rect = windows::Win32::Foundation::RECT::default();
        unsafe {
            let hmenu = HMENU(SendMessageW(menu, MN_GETHMENU, None, None).0 as *mut _);
            GetMenuItemRect(None, hmenu, index as u32, &mut rect).ok()?;
        }
        Some(((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2))
    };
    let Some(parent) = popup() else { return };
    let Some((x,y)) = center(parent, row) else { key(VK_ESCAPE.0); return };
    if submenu {
        move_to(run, x, y);
        if !wait_for(2500, || popup().is_some_and(|h| h != parent)) { key(VK_ESCAPE.0); return; }
        if let Some((x,y)) = popup().and_then(|h| center(h, 0)) { click(run, x, y); }
    } else {
        click(run, x, y);
    }
    wait_for(1500, || popup().is_none());
}

fn select_region(run: &Run, a: (i32, i32), b: (i32, i32)) -> bool {
    start_capture();
    if !wait_for(5000, || overlay().is_some()) { return false; }
    sleep(350);
    drag(run, a, b);
    true
}

fn pin_live(run: &mut Run, x: i32, y: i32) {
    if !select_region(run, (x + 12, y + 132), (x + 640, y + 192)) {
        run.check(false, "open capture to translate the fixture");
        return;
    }
    key(0x54);
    let pin = || find(w!("ShotlatePin"), PCWSTR::null());
    run.check(wait_for(3000, || pin().is_some()), "pin the English fixture");
    chord(&[VK_CONTROL.0], 0x43);
    let original = clipboard_image();
    key(0x59);
    let translated = wait_for(65000, || {
        sleep(900);
        chord(&[VK_CONTROL.0], 0x43);
        clipboard_image().is_some_and(|i| Some(i) != original)
    });
    run.check(original.is_some() && translated, "Y translates the pin via the configured service");
    run.shot("pin-translated");
    if translated {
        key(0x59);
        chord(&[VK_CONTROL.0], 0x43);
        run.check(clipboard_image() == original, "Y restores the original pin pixels");
    }
    key(VK_ESCAPE.0);
}

fn parity_test(run: &mut Run, x: i32, y: i32) {
    if !select_region(run, (x + 5, y + 5), (x + 705, y + 345)) {
        run.check(false, "open capture for redaction");
        return;
    }
    key(0x34);
    drag(run, (x + 16, y + 132), (x + 690, y + 185));
    key(0x58);
    let ocr = wait_for(30000, || overlay_edit_texts().iter().any(|t| t.contains("截图")));
    run.shot("20-redacted-ocr");
    key(0x43);
    run.check(ocr && clipboard_text().is_some_and(|s| s.contains("截图") && !s.contains("quick")), "redacted text is absent from the copied OCR result");
    chord(&[VK_CONTROL.0], 0x43);
    wait_for(3000, || overlay().is_none());
    let original = clipboard_image();
    run.check(original.as_ref().is_some_and(|i| i.width == 700 && i.height == 340 &&
        (20..670).all(|x| i.pixel(x, 150) == i.pixel(20, 150)) && i.pixel(20, 150)[0] > i.pixel(20, 150)[1]),
        "the exported mask is a solid opaque rectangle");
    chord(&[VK_MENU.0, VK_SHIFT.0], 0x56);
    let pin = || find(w!("ShotlatePin"), PCWSTR::null());
    run.check(wait_for(5000, || pin().is_some()), "Alt+Shift+V creates a clipboard pin");
    if let Some(hwnd) = pin() {
        let mut r = windows::Win32::Foundation::RECT::default();
        unsafe { let _ = SetForegroundWindow(hwnd); let _ = GetWindowRect(hwnd, &mut r); }
        key(VK_SPACE.0);
        run.check(wait_for(4000, || overlay().is_some()), "Space opens the pin editor");
        sleep(450);
        key(0x34);
        drag(run, (r.left + 16, r.top + 10), (r.left + 260, r.top + 56));
        run.shot("21-pin-editor");
        key(VK_RETURN.0);
        run.check(wait_for(4000, || overlay().is_none() && unsafe { IsWindowVisible(hwnd).as_bool() }), "Enter restores the existing pin");
        chord(&[VK_CONTROL.0], 0x43);
        let edited = clipboard_image();
        run.check(edited != original && edited.as_ref().is_some_and(|i| i.width == 700 && i.height == 340 &&
            i.pixel(50, 30) == i.pixel(50, 150)), "pin edit applies at original resolution");
        key(VK_SPACE.0);
        if wait_for(3500, || overlay().is_some()) {
            sleep(350);
            key(0x31);
            drag(run, (r.left + 110, r.top + 120), (r.left + 260, r.top + 230));
            for _ in 0..4 { if overlay().is_some() { key(VK_ESCAPE.0); } }
            chord(&[VK_CONTROL.0], 0x43);
            run.check(edited == clipboard_image(), "Esc discards pin edits");
        } else { run.check(false, "reopen pin editor"); }
        unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
        wait_for(3000, || pin().is_none());
    }
    file_pins(run);
    for (mode, expected) in [(1, "Shotlate screen scan"), (2, "SHOTLATE123")] {
        fixture(mode);
        tray(run, 2, false);
        let copied = wait_for(10000, || clipboard_text().is_some_and(|text| text.contains(expected)));
        run.check(copied, if mode == 1 { "tray scanner copies the QR payload" } else { "tray scanner copies Code 128" });
        run.shot(&format!("22-scan-{mode}"));
    }
    fixture(0);
    tray(run, 1, true);
    sleep(600);
    run.shot("23-countdown");
    tray(run, 1, false);
    sleep(3100);
    run.check(overlay().is_none() && find(w!("ShotlateHud"), PCWSTR::null()).is_none(), "cancel a delayed capture");
    if overlay().is_some() { key(VK_ESCAPE.0); }
    tray(run, 1, true);
    let started = Instant::now();
    let open = wait_for(6500, || overlay().is_some());
    run.check(open && started.elapsed() >= Duration::from_millis(2400), "3-second delayed capture opens after the countdown");
    if open { key(VK_ESCAPE.0); }
    gif_test(run, x, y);
}

fn file_pins(run: &mut Run) {
    use super::clipboard;
    use windows::Win32::System::Ole::CF_HDROP;
    let Ok(dir) = std::path::absolute(&run.out) else { run.check(false, "file pin folder"); return };
    let paths = [dir.join("qr.png"), dir.join("barcode.png")];
    let data = clipboard::file_drop(&[&paths[0], &paths[1]]);
    let app = find(w!("ShotlateE2EImage"), PCWSTR::null());
    if std::fs::write(&paths[0], include_bytes!("../../tests/data/qr.png")).is_err() ||
        std::fs::write(&paths[1], include_bytes!("../../tests/data/barcode.png")).is_err() || !clipboard::open(app) {
        run.check(false, "prepare Explorer file drop");
        return;
    }
    let ok = unsafe {
        let _ = windows::Win32::System::DataExchange::EmptyClipboard();
        let ok = clipboard::put(CF_HDROP.0 as u32, &data);
        let _ = CloseClipboard();
        ok
    };
    chord(&[VK_MENU.0, VK_SHIFT.0], 0x56);
    let two = wait_for(5000, || {
        let Some(first) = find(w!("ShotlatePin"), PCWSTR::null()) else { return false };
        unsafe { FindWindowExW(None, Some(first), w!("ShotlatePin"), PCWSTR::null()).is_ok() }
    });
    run.check(ok && two, "Alt+Shift+V pins both Explorer image files");
    run.shot("21b-file-pins");
    for _ in 0..2 {
        if let Some(p) = find(w!("ShotlatePin"), PCWSTR::null()) {
            unsafe { let _ = PostMessageW(Some(p), WM_CLOSE, WPARAM(0), LPARAM(0)); }
            wait_for(1500, || find(w!("ShotlatePin"), PCWSTR::null()) != Some(p));
        }
    }
}

fn gif_test(run: &mut Run, x: i32, y: i32) {
    let panel = || find(w!("ShotlateGifPanel"), PCWSTR::null());
    let result = || find(w!("ShotlateGifResult"), PCWSTR::null());
    for attempt in 0..4 {
        if !select_region(run, (x + 5, y + 5), (x + 405, y + 245)) {
            run.check(false, "open GIF selection");
            return;
        }
        key(0x47);
        if !wait_for(4000, || panel().is_some()) {
            run.check(false, "G opens the GIF recorder");
            return;
        }
        sleep(450);
        fixture(1);
        run.shot(&format!("24-record-{attempt}"));
        fixture(0);
        if attempt == 0 { start_capture(); }
        else if attempt == 1 {
            if let Some(app) = find(w!("ShotlateApp"), PCWSTR::null()) {
                unsafe { let _ = PostMessageW(Some(app), WM_APP + 2, WPARAM(0), LPARAM(WM_LBUTTONUP as isize)); }
            }
        } else if let Some(h) = panel() {
            let mut r = windows::Win32::Foundation::RECT::default();
            unsafe { let _ = GetWindowRect(h, &mut r); }
            click(run, r.right - if attempt == 2 { 42 } else { 108 }, (r.top + r.bottom) / 2);
        }
        if attempt == 3 {
            run.check(wait_for(4000, || panel().is_none()) && result().is_none(), "cancel recording without a result");
            break;
        }
        let ok = wait_for(6000, || panel().is_none() && result().is_some());
        run.check(ok, ["capture hotkey stops GIF", "tray icon stops GIF", "panel stops GIF"][attempt]);
        if !ok { return; }
        sleep(400);
        let foreground = unsafe { GetForegroundWindow() };
        run.info(&format!("GIF result foreground: {}", class_of(foreground)));
        run.shot(&format!("25-gif-result-{attempt}"));
        if attempt == 0 {
            key(0x43);
            let format = unsafe { windows::Win32::System::DataExchange::RegisterClipboardFormatW(w!("GIF")) };
            let copied = wait_for(4000, || result().is_none() && unsafe { IsClipboardFormatAvailable(format).is_ok() });
            run.check(copied && unsafe { IsClipboardFormatAvailable(windows::Win32::System::Ole::CF_HDROP.0 as u32).is_ok() }, "C copies GIF data and a file reference");
        } else if attempt == 1 {
            let files = || std::fs::read_dir(super::app::downloads_dir()).into_iter().flatten().flatten()
                .map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "gif")).collect::<Vec<_>>();
            let before = files();
            key(0x53);
            let closed = wait_for(5000, || result().is_none());
            let path = files().into_iter().find(|p| !before.contains(p));
            let valid = path.and_then(|path| {
                let bytes = std::fs::read(path).ok()?;
                let mut decoder = gif::DecodeOptions::new().read_info(&bytes[..]).ok()?;
                let mut frames = 0;
                let mut total = 0;
                while let Some(frame) = decoder.read_next_frame().ok()? { frames += 1; total += frame.delay as u32; }
                let _ = std::fs::write(run.out.join("recording.gif"), &bytes);
                Some(frames >= 3 && total >= 75 && decoder.width() == 400 && decoder.height() == 240)
            });
            run.check(closed && valid == Some(true), "S saves a decodable animated GIF with multiple timed frames");
        } else {
            key(VK_ESCAPE.0);
            run.check(wait_for(3000, || result().is_none()), "Esc dismisses the GIF preview");
        }
        sleep(450);
    }
}

/// A loopback OpenAI-compatible endpoint makes the desktop OCR → translation → pin path reproducible.
fn local_translation(profile: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use crate::kit::{settings::Settings, translator::TranslationEngine};
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let settings = Settings {
        translation_engine: Some(TranslationEngine::Llm),
        base_url: format!("http://{}", listener.local_addr()?),
        ..Settings::default()
    };
    let dir = profile.join("Shotlate");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("settings.json"), serde_json::to_vec(&settings)?)?;
    let fixture = super::secret::protect(b"local-self-check").ok_or_else(|| std::io::Error::other("DPAPI unavailable"))?;
    std::fs::write(dir.join("api-key"), fixture)?;
    std::thread::spawn(move || -> std::io::Result<()> {
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut reader = BufReader::new(&socket);
        let mut len = 0;
        for line in reader.by_ref().take(16384).lines() {
            let line = line?;
            if line.is_empty() { break; }
            if let Some(size) = line.to_lowercase().strip_prefix("content-length:") {
                len = size.trim().parse::<usize>().unwrap_or(0).min(64 * 1024);
            }
        }
        let mut bytes = vec![0; len];
        reader.read_exact(&mut bytes)?;
        let request: serde_json::Value = serde_json::from_slice(&bytes)?;
        let text = request["messages"][1]["content"].as_str().unwrap_or("");
        if !text.contains("quick brown fox") { return Err(std::io::Error::other("fixture missing from request")); }
        let items: serde_json::Value = serde_json::from_str(text)?;
        let replies = items["items"].as_array().into_iter().flatten().map(|i| {
            serde_json::json!({"id":i["id"], "t":"敏捷的棕色狐狸跳过了懒狗。"})
        }).collect::<Vec<_>>();
        let content = serde_json::json!({"items":replies}).to_string();
        let body = serde_json::json!({"choices":[{"message":{"content":content}}]}).to_string();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    });
    Ok(())
}
