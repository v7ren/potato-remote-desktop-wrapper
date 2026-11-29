//! Clipboard text, for syncing it with the device being streamed (commands.rs: clip_loop). Windows through the
//! clipboard API; a Mac through pbcopy/pbpaste.

/// Text as it compares across Windows and Mac: CRLF and LF the same, so a round trip isn't seen as a change.
pub fn norm(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// Clipboard text may be big; past this it isn't synced (the agent's requests stay small).
pub const MAX: usize = 256 << 10;

#[cfg(windows)]
pub fn get() -> Option<String> {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        OpenClipboard(None).ok()?;
        let text = (|| {
            let h: HANDLE = GetClipboardData(CF_UNICODETEXT).ok()?;
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u16;
            if p.is_null() {
                return None;
            }
            let n = (0..).take_while(|&i| *p.add(i) != 0).count();
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            let _ = GlobalUnlock(g);
            Some(s)
        })();
        let _ = CloseClipboard();
        text
    }
}

#[cfg(windows)]
pub fn set(text: &str) -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.replace("\r\n", "\n").replace('\n', "\r\n").encode_utf16().chain([0]).collect();
    unsafe {
        let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) else { return false };
        let p = GlobalLock(g) as *mut u16;
        if p.is_null() {
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        let _ = GlobalUnlock(g);
        if OpenClipboard(None).is_err() {
            return false;
        }
        let ok = EmptyClipboard().is_ok() && SetClipboardData(CF_UNICODETEXT, Some(HANDLE(g.0))).is_ok();
        let _ = CloseClipboard();
        ok // on success the clipboard owns the memory
    }
}

#[cfg(not(windows))]
pub fn get() -> Option<String> {
    let o = std::process::Command::new("pbpaste").env("LANG", "en_US.UTF-8").output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

#[cfg(not(windows))]
pub fn set(text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(mut c) = Command::new("pbcopy").env("LANG", "en_US.UTF-8").stdin(Stdio::piped()).spawn() else { return false };
    let wrote = c.stdin.take().is_some_and(|mut s| s.write_all(text.as_bytes()).is_ok());
    c.wait().is_ok_and(|s| s.success()) && wrote
}

#[cfg(test)]
mod tests {
    /// On a real desktop (`cargo test real_clipboard -- --ignored`): puts the clipboard back afterwards.
    #[test]
    #[ignore]
    fn real_clipboard() {
        let was = super::get();
        assert!(super::set("solinear ✓ line1\nline2"));
        assert_eq!(super::norm(&super::get().unwrap()), "solinear ✓ line1\nline2");
        super::set(&was.unwrap_or_default());
    }

    #[test]
    fn line_endings_compare_equal() {
        assert_eq!(super::norm("a\r\nb\n"), super::norm("a\nb\n"));
    }
}
