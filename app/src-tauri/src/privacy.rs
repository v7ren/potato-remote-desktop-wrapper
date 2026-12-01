//! Blackout: while someone streams this computer, its real screens show black but the stream still carries the
//! real desktop. One borderless, click-through, always-on-top black window per monitor, excluded from screen
//! capture (Tauri `content_protected`: Windows `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`, Mac
//! `sharingType = none`). Not covered: the secure desktop (UAC, Ctrl+Alt+Del) and the lock screen.
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

const LABEL: &str = "blackout";

/// Cover every monitor (or, `on` false, remove the covers).
pub fn blackout(h: &AppHandle, on: bool) {
    for (label, w) in h.webview_windows() {
        if label.starts_with(LABEL) {
            let _ = w.destroy();
        }
    }
    if !on {
        return;
    }
    for (i, m) in h.available_monitors().unwrap_or_default().iter().enumerate() {
        let built = WebviewWindowBuilder::new(h, format!("{LABEL}{i}"), WebviewUrl::App("blackout.html".into()))
            .title("").decorations(false).shadow(false).always_on_top(true).skip_taskbar(true).resizable(false)
            .focusable(false).focused(false).content_protected(true).visible_on_all_workspaces(true)
            .background_color(tauri::window::Color(0, 0, 0, 255)).build();
        let Ok(w) = built else { continue };
        let _ = w.set_position(PhysicalPosition::new(m.position().x, m.position().y));
        let _ = w.set_size(PhysicalSize::new(m.size().width, m.size().height));
        let _ = w.set_ignore_cursor_events(true);
        #[cfg(windows)]
        win_style(&w);
        #[cfg(target_os = "macos")]
        mac_cover(&w);
    }
}

/// Click-through, tool window (not in Alt+Tab), never activated, drawn fully opaque.
#[cfg(windows)]
fn win_style(w: &tauri::WebviewWindow) {
    use windows::Win32::Foundation::{COLORREF, HWND};
    use windows::Win32::UI::WindowsAndMessaging::*;
    let Ok(h) = w.hwnd() else { return };
    let h = HWND(h.0);
    unsafe {
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32
            | (WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0;
        SetWindowLongPtrW(h, GWL_EXSTYLE, ex as isize);
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), 255, LWA_ALPHA);
    }
}

/// Above the menu bar, on every Space.
#[cfg(target_os = "macos")]
fn mac_cover(win: &tauri::WebviewWindow) {
    use std::ffi::{c_char, c_void};
    #[link(name = "objc")]
    extern "C" {
        fn objc_msgSend();
        fn sel_registerName(name: *const c_char) -> *mut c_void;
    }
    let Ok(w) = win.ns_window() else { return };
    unsafe {
        let set_int: extern "C" fn(*mut c_void, *mut c_void, isize) = std::mem::transmute(objc_msgSend as *const ());
        set_int(w, sel_registerName(c"setLevel:".as_ptr()), 1000); // NSScreenSaverWindowLevel
        set_int(w, sel_registerName(c"setCollectionBehavior:".as_ptr()), 1 | 1 << 4 | 1 << 8);
    }
}
