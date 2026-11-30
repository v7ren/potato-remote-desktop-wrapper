//! The Mac permissions hosting needs, checked from the app itself (the streaming server runs under it, so it
//! shares Solinear's): Screen Recording to send the screen, Accessibility for the remote mouse clicks and keys.
//! Without Accessibility the pointer still moves but nothing clicks or types. Windows needs neither.

#[cfg(target_os = "macos")]
mod mac {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub fn AXIsProcessTrusted() -> bool;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> bool;
        pub fn CGRequestScreenCaptureAccess() -> bool;
    }
}

/// (screen recording, accessibility): true where allowed (always on Windows).
pub fn status() -> (bool, bool) {
    #[cfg(target_os = "macos")]
    unsafe {
        return (mac::CGPreflightScreenCaptureAccess(), mac::AXIsProcessTrusted());
    }
    #[allow(unreachable_code)]
    (true, true)
}

/// Ask for `kind` ("screen" or "input"): macOS's own prompt where it has one, and its settings page.
pub fn request(kind: &str) {
    #[cfg(target_os = "macos")]
    {
        let pane = if kind == "screen" {
            unsafe { mac::CGRequestScreenCaptureAccess() };
            "Privacy_ScreenCapture"
        } else {
            "Privacy_Accessibility"
        };
        let _ = std::process::Command::new("open")
            .arg(format!("x-apple.systempreferences:com.apple.preference.security?{pane}")).spawn();
    }
    let _ = kind;
}

/// A new build installed by hand (from the .dmg, not by our updater) is signed afresh, so macOS keeps the old build's
/// Screen Recording and Accessibility entries: they show as on but don't apply, and macOS won't ask again. On the
/// first run of each build, clear the ones that aren't working (what the updater does after an update) so it asks.
pub fn heal_after_update() {
    #[cfg(target_os = "macos")]
    {
        let Some(stamp) = std::env::current_exe().and_then(std::fs::metadata).ok()
            .and_then(|m| Some(format!("{}-{:?}", m.len(), m.modified().ok()?))) else { return };
        let dir = crate::store::data_dir();
        let file = dir.join("perms-build");
        if std::fs::read_to_string(&file).is_ok_and(|s| s == stamp) {
            return;
        }
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&file, &stamp);
        let (screen, input) = status();
        for (ok, service) in [(screen, "ScreenCapture"), (input, "Accessibility")] {
            if !ok {
                let _ = std::process::Command::new("tccutil").args(["reset", service, "app.solinear"]).output();
            }
        }
    }
}
