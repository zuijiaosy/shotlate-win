use super::{clipboard, dialogs, hud, screen, util};
use crate::kit::codes;
use std::cell::Cell;
use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
use windows::core::{PCWSTR, w};

thread_local! {
    static SCANNING: Cell<bool> = const { Cell::new(false) };
}

pub fn start() {
    if SCANNING.with(|v| v.replace(true)) {
        return;
    }
    let images: Vec<_> = screen::monitors().iter().filter_map(|m| screen::grab(&m.rect)).collect();
    std::thread::spawn(move || {
        let result = util::guarded(move || {
            if images.is_empty() {
                return Err("没有取得屏幕画面".into());
            }
            codes::scan(images)
        })
        .and_then(|r| r);
        util::run_on_ui(move || {
            SCANNING.with(|v| v.set(false));
            match result {
                Err(e) => hud::show(&format!("扫码失败：{e}")),
                Ok(texts) if texts.is_empty() => hud::show("屏幕上没有找到二维码或条形码"),
                Ok(texts) => present(&texts),
            }
        });
    });
}

fn present(texts: &[String]) {
    let ok = clipboard::set_text(util::app_window(), &texts.join("\n"));
    let status = if ok { format!("已复制 {} 个码的内容", texts.len()) } else { "剪贴板被占用，复制失败".into() };
    let Some(url) = texts.iter().find(|s| codes::web_link(s)) else { return hud::show(&status) };
    if dialogs::ask(None, "扫描二维码", &format!("{status}。要在浏览器中打开这个网址吗？\n\n{url}")) {
        let url = util::wide(url);
        let result = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(url.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
        if result.0 as isize <= 32 {
            hud::show("无法打开网址，请检查默认浏览器");
        }
    }
}
