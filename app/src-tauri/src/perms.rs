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
