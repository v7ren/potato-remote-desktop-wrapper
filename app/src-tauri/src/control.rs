//! "AI control" of a host: a screenshot, mouse/keyboard input and (separately allowed) shell commands, for an AI
//! agent on the owner's other device (mcp.rs there). Off unless the owner turns it on in this host's settings;
//! the agent checks that and the caller's account before anything here runs.
//!
//! Coordinates: a screenshot is the screen scaled to at most MAX_W wide; actions use that screenshot's pixels
//! and are mapped back onto the screen here, so the caller never needs to know the screen's real size.
use crate::screens::Screen;
use serde_json::{json, Value};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_W: u32 = 1366;
pub const MAX_ACTIONS: usize = 24;

/// Screenshot size for a screen of w x h.
pub fn fit(w: u32, h: u32) -> (u32, u32) {
    if w <= MAX_W { (w.max(1), h.max(1)) } else { (MAX_W, ((h as u64 * MAX_W as u64) / w as u64).max(1) as u32) }
}

/// A screenshot pixel -> a point on the desktop.
pub fn to_screen(x: f64, y: f64, s: &Screen) -> (i32, i32) {
    let (sw, sh) = fit(s.w, s.h);
    let cx = x.clamp(0.0, sw as f64 - 1.0) * s.w as f64 / sw as f64;
    let cy = y.clamp(0.0, sh as f64 - 1.0) * s.h as f64 / sh as f64;
    (s.x + cx.round() as i32, s.y + cy.round() as i32)
}

#[derive(Debug, PartialEq)]
pub enum Ev {
    Move(i32, i32),
    /// button 0 left, 1 right, 2 middle; clicks: 1, or 2 for the second press of a double click (Mac needs it)
    Button(u8, bool, u8),
    /// wheel notches, + = up / right
    Scroll(i32, i32),
    Text(String),
    /// modifiers ("ctrl", "alt", "shift", "super"), then the key name, lowercased
    Key(Vec<String>, String),
    Wait(u64),
}

const MODS: [&str; 4] = ["ctrl", "alt", "shift", "super"];

/// "ctrl+shift+t" plus any listed modifiers -> (modifiers, key). Err for an unknown modifier or key.
pub fn parse_key(spec: &str, extra: &[Value]) -> Result<(Vec<String>, String), String> {
    let mut parts: Vec<String> = spec.split('+').map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()).collect();
    let key = parts.pop().ok_or("empty key")?;
    let alias = |m: &str| match m { "control" => "ctrl", "cmd" | "command" | "win" | "meta" => "super", "option" => "alt", o => o }.to_string();
    let mut mods: Vec<String> = parts.iter().map(|m| alias(m)).collect();
    mods.extend(extra.iter().filter_map(Value::as_str).map(|m| alias(&m.to_lowercase())));
    if let Some(bad) = mods.iter().find(|m| !MODS.contains(&m.as_str())) {
        return Err(format!("unknown modifier {bad}"));
    }
    mods.dedup();
    let key = match key.as_str() { "enter" => "return".into(), "esc" => "escape".into(), "del" => "delete".into(), "space" | " " => "space".into(), _ => key };
    if code(&key, false).is_none() {
        return Err(format!("unknown key {key}"));
    }
    Ok((mods, key))
}

/// The key's code: Windows virtual-key (win) or Mac virtual keycode.
fn code(key: &str, mac: bool) -> Option<u16> {
    const NAMED: [(&str, u16, u16); 23] = [
        ("return", 0x0D, 36), ("tab", 0x09, 48), ("escape", 0x1B, 53), ("backspace", 0x08, 51), ("delete", 0x2E, 117),
        ("space", 0x20, 49), ("home", 0x24, 115), ("end", 0x23, 119), ("pageup", 0x21, 116), ("pagedown", 0x22, 121),
        ("left", 0x25, 123), ("up", 0x26, 126), ("right", 0x27, 124), ("down", 0x28, 125), ("insert", 0x2D, 114),
        ("-", 0xBD, 27), ("=", 0xBB, 24), (",", 0xBC, 43), (".", 0xBE, 47), ("/", 0xBF, 44), (";", 0xBA, 41), ("[", 0xDB, 33), ("]", 0xDD, 30),
    ];
    const MAC_LETTERS: [u16; 26] = [0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7, 16, 6];
    const MAC_DIGITS: [u16; 10] = [29, 18, 19, 20, 21, 23, 22, 26, 28, 25];
    const MAC_F: [u16; 12] = [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111];
    if let Some(&(_, w, m)) = NAMED.iter().find(|(n, _, _)| *n == key) {
        return Some(if mac { m } else { w });
    }
    let b = key.as_bytes();
    if b.len() == 1 && b[0].is_ascii_lowercase() {
        return Some(if mac { MAC_LETTERS[(b[0] - b'a') as usize] } else { (b[0] - b'a' + 0x41) as u16 });
    }
    if b.len() == 1 && b[0].is_ascii_digit() {
        return Some(if mac { MAC_DIGITS[(b[0] - b'0') as usize] } else { (b[0] - b'0' + 0x30) as u16 });
    }
    let n: usize = key.strip_prefix('f')?.parse().ok().filter(|n| (1..=12).contains(n))?;
    Some(if mac { MAC_F[n - 1] } else { 0x70 + n as u16 - 1 })
}

/// The caller's actions (the MCP `act` tool's) -> input events on `screen`.
pub fn compile(actions: &[Value], screen: &Screen) -> Result<Vec<Ev>, String> {
    if actions.is_empty() || actions.len() > MAX_ACTIONS {
        return Err(format!("send 1 to {MAX_ACTIONS} actions"));
    }
    let mut out = vec![];
    for (i, a) in actions.iter().enumerate() {
        let num = |k: &str| a[k].as_f64().ok_or(format!("action {i}: {k} must be a number"));
        let at = |kx: &str, ky: &str| -> Result<(i32, i32), String> { Ok(to_screen(num(kx)?, num(ky)?, screen)) };
        let button = || match a["button"].as_str().unwrap_or("left") { "left" => Ok(0), "right" => Ok(1), "middle" => Ok(2), b => Err(format!("action {i}: unknown button {b}")) };
        match a["kind"].as_str().unwrap_or("") {
            "move" => out.push(Ev::Move(at("x", "y")?.0, at("x", "y")?.1)),
            "click" => {
                let (x, y) = at("x", "y")?;
                let b = button()?;
                out.push(Ev::Move(x, y));
                let n = if a["double"] == true { 2 } else { 1 };
                for c in 1..=n {
                    out.push(Ev::Button(b, true, c));
                    out.push(Ev::Button(b, false, c));
                }
            }
            "drag" => {
                let (x, y) = at("x", "y")?;
                let (tx, ty) = at("to_x", "to_y")?;
                out.push(Ev::Move(x, y));
                out.push(Ev::Button(0, true, 1));
                for s in 1..=10 {
                    out.push(Ev::Wait(15));
                    out.push(Ev::Move(x + (tx - x) * s / 10, y + (ty - y) * s / 10));
                }
                out.push(Ev::Button(0, false, 1));
            }
            "scroll" => {
                let (x, y) = at("x", "y")?;
                let n = a["amount"].as_i64().unwrap_or(3).clamp(1, 20) as i32;
                out.push(Ev::Move(x, y));
                out.push(match a["direction"].as_str().unwrap_or("down") {
                    "up" => Ev::Scroll(n, 0),
                    "down" => Ev::Scroll(-n, 0),
                    "left" => Ev::Scroll(0, -n),
                    "right" => Ev::Scroll(0, n),
                    d => return Err(format!("action {i}: unknown direction {d}")),
                });
            }
            "type" => {
                let t = a["text"].as_str().ok_or(format!("action {i}: text missing"))?;
                out.push(Ev::Text(t.to_string()));
            }
            "key" => {
                let k = a["key"].as_str().ok_or(format!("action {i}: key missing"))?;
                let empty = vec![];
                let (mods, key) = parse_key(k, a["modifiers"].as_array().unwrap_or(&empty)).map_err(|e| format!("action {i}: {e}"))?;
                out.push(Ev::Key(mods, key));
            }
            "wait" => out.push(Ev::Wait(a["ms"].as_u64().unwrap_or(500).min(5000))),
            k => return Err(format!("action {i}: unknown kind {k:?}")),
        }
    }
    Ok(out)
}

/// The screen AI control works on: the one being streamed (`output_name`), else the main one.
pub fn target(output_name: Option<&str>) -> Screen {
    let list = screen_list();
    list.iter().find(|s| Some(s.id.as_str()) == output_name).or_else(|| list.iter().find(|s| s.primary)).or(list.first())
        .cloned().unwrap_or(Screen { id: String::new(), name: String::new(), w: 1920, h: 1080, primary: true, x: 0, y: 0, hz: 0 })
}

pub fn screenshot(screen: &Screen) -> Result<Value, String> {
    use base64::Engine;
    let (w, h) = fit(screen.w, screen.h);
    let png = capture_png(screen, w, h)?;
    Ok(json!({"image": base64::engine::general_purpose::STANDARD.encode(png), "mime": "image/png", "width": w, "height": h, "screen": screen.name}))
}

pub fn act(events: &[Ev]) -> Result<(), String> {
    for e in events {
        match e {
            Ev::Wait(ms) => std::thread::sleep(Duration::from_millis(*ms)),
            e => {
                post(e)?;
                std::thread::sleep(Duration::from_millis(8)); // apps drop events that arrive all at once
            }
        }
    }
    Ok(())
}

const OUT_CAP: usize = 32 << 10;

/// A shell command on this host (cmd on Windows, which runs as admin here; sh on a Mac).
pub fn run(cmd: &str, timeout: Duration) -> Value {
    let mut c = if cfg!(windows) { let mut c = Command::new("cmd"); c.args(["/C", cmd]); c } else { let mut c = Command::new("/bin/sh"); c.args(["-c", cmd]); c };
    let child = crate::store::quiet(&mut c).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return json!({"error": e.to_string()}),
    };
    let drain = |r: Option<Box<dyn Read + Send>>| std::thread::spawn(move || {
        let mut v = vec![];
        if let Some(mut r) = r {
            let _ = r.read_to_end(&mut v);
        }
        let s = String::from_utf8_lossy(&v).into_owned();
        if s.len() <= OUT_CAP {
            return s;
        }
        let cut = (0..=OUT_CAP).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0);
        format!("{}\n[... {} more bytes]", &s[..cut], s.len() - cut)
    });
    let out = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let end = Instant::now() + timeout;
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code(),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok().and_then(|s| s.code());
            }
        }
    };
    json!({"exit_code": code, "stdout": out.join().unwrap_or_default(), "stderr": err.join().unwrap_or_default(), "timed_out": timed_out})
}

/// Average blocks of a 32-bit BGRA image (top row first) down to w x h RGB.
#[cfg_attr(not(windows), allow(dead_code))]
fn shrink_bgra(src: &[u8], sw: u32, sh: u32, w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        let (y0, y1) = (y * sh / h, ((y + 1) * sh / h).max(y * sh / h + 1));
        for x in 0..w {
            let (x0, x1) = (x * sw / w, ((x + 1) * sw / w).max(x * sw / w + 1));
            let mut acc = [0u32; 3];
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let p = ((yy * sw + xx) * 4) as usize;
                    acc[0] += src[p + 2] as u32;
                    acc[1] += src[p + 1] as u32;
                    acc[2] += src[p] as u32;
                }
            }
            let n = (y1 - y0) * (x1 - x0);
            out.extend(acc.iter().map(|c| (c / n) as u8));
        }
    }
    out
}

#[cfg_attr(not(windows), allow(dead_code))]
fn encode_png(rgb: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    let mut e = png::Encoder::new(&mut out, w, h);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Fast);
    let mut wr = e.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(rgb).map_err(|e| e.to_string())?;
    wr.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

// --- Windows -------------------------------------------------------------------------------------------------
#[cfg(windows)]
fn screen_list() -> Vec<Screen> {
    crate::screens::list() // physical pixels, desktop positions
}

#[cfg(windows)]
fn capture_png(s: &Screen, w: u32, h: u32) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Gdi::*;
    let (sw, sh) = (s.w as i32, s.h as i32);
    let mut px = vec![0u8; (s.w * s.h * 4) as usize];
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, sw, sh);
        let old = SelectObject(mem, bmp.into());
        let copied = BitBlt(mem, 0, 0, sw, sh, Some(screen), s.x, s.y, SRCCOPY | CAPTUREBLT);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: sw, biHeight: -sh, // negative: top row first
            biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default()
        };
        let rows = GetDIBits(mem, bmp, 0, s.h, Some(px.as_mut_ptr().cast()), &mut bi, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        copied.map_err(|e| format!("couldn't capture the screen: {e}"))?;
        if rows == 0 {
            return Err("couldn't read the screen".into());
        }
    }
    encode_png(&shrink_bgra(&px, s.w, s.h, w, h), w, h)
}

#[cfg(windows)]
fn post(e: &Ev) -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;
    let mouse = |flags: MOUSE_EVENT_FLAGS, data: i32| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, mouseData: data as u32, ..Default::default() } },
    };
    let key = |vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, ..Default::default() } },
    };
    let ext = |vk: u16| if [0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2D, 0x2E, 0x5B].contains(&vk) { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
    let inputs: Vec<INPUT> = match e {
        Ev::Move(x, y) => {
            return unsafe { SetCursorPos(*x, *y) }.map_err(|e| e.to_string());
        }
        Ev::Button(b, down, _) => {
            let f = match (b, down) {
                (0, true) => MOUSEEVENTF_LEFTDOWN, (0, false) => MOUSEEVENTF_LEFTUP,
                (1, true) => MOUSEEVENTF_RIGHTDOWN, (1, false) => MOUSEEVENTF_RIGHTUP,
                (_, true) => MOUSEEVENTF_MIDDLEDOWN, (_, false) => MOUSEEVENTF_MIDDLEUP,
            };
            vec![mouse(f, 0)]
        }
        Ev::Scroll(v, hz) => {
            let mut i = vec![];
            if *v != 0 { i.push(mouse(MOUSEEVENTF_WHEEL, v * 120)); }
            if *hz != 0 { i.push(mouse(MOUSEEVENTF_HWHEEL, hz * 120)); }
            i
        }
        Ev::Text(t) => t.encode_utf16().flat_map(|u| [key(0, u, KEYEVENTF_UNICODE), key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)]).collect(),
        Ev::Key(mods, k) => {
            let vk = code(k, false).ok_or("unknown key")?;
            let mvk: Vec<u16> = mods.iter().map(|m| match m.as_str() { "ctrl" => 0x11, "alt" => 0x12, "shift" => 0x10, _ => 0x5B }).collect();
            let mut i: Vec<INPUT> = mvk.iter().map(|&m| key(m, 0, ext(m))).collect();
            i.push(key(vk, 0, ext(vk)));
            i.push(key(vk, 0, ext(vk) | KEYEVENTF_KEYUP));
            i.extend(mvk.iter().rev().map(|&m| key(m, 0, ext(m) | KEYEVENTF_KEYUP)));
            i
        }
        Ev::Wait(_) => vec![],
    };
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err("input was blocked (a password prompt or the lock screen is in front?)".into());
    }
    Ok(())
}

// --- Mac -----------------------------------------------------------------------------------------------------
// shortcut: done with macOS's own tools (screencapture, sips, osascript's JavaScript bridge to CoreGraphics), each
// call a short-lived process; untested on a Mac until one is connected. Needs Screen Recording and Accessibility
// (as hosting does), and typing asks once to control System Events.
#[cfg(not(windows))]
fn osa(js: &str) -> Result<String, String> {
    let o = Command::new("osascript").args(["-l", "JavaScript", "-e", js]).output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The main display in points (what mouse events use).
#[cfg(not(windows))]
fn screen_list() -> Vec<Screen> {
    let size = osa("ObjC.import('CoreGraphics'); var b = $.CGDisplayBounds($.CGMainDisplayID()); b.size.width + ' ' + b.size.height");
    let (w, h) = size.ok().and_then(|s| {
        let mut it = s.split_whitespace().map(|v| v.parse::<f64>().ok());
        Some((it.next()??, it.next()??))
    }).unwrap_or((1440.0, 900.0));
    vec![Screen { id: "0".into(), name: "Display 1".into(), w: w as u32, h: h as u32, primary: true, x: 0, y: 0, hz: 0 }]
}

#[cfg(not(windows))]
fn capture_png(_s: &Screen, w: u32, _h: u32) -> Result<Vec<u8>, String> {
    let f = std::env::temp_dir().join(format!("solinear-shot-{}.png", uuid::Uuid::new_v4().simple()));
    let shot = Command::new("screencapture").args(["-x", "-m", "-t", "png"]).arg(&f).status().map_err(|e| e.to_string())?;
    let _ = Command::new("sips").args(["--resampleWidth", &w.to_string()]).arg(&f).output();
    let png = std::fs::read(&f);
    let _ = std::fs::remove_file(&f);
    match png {
        Ok(p) if shot.success() && !p.is_empty() => Ok(p),
        _ => Err("couldn't capture the screen (allow Screen Recording for Solinear on this Mac)".into()),
    }
}

#[cfg(not(windows))]
fn post(e: &Ev) -> Result<(), String> {
    const CG: &str = "ObjC.import('CoreGraphics'); function post(e) { $.CGEventPost(0, e); } \
        function at() { return $.CGEventGetLocation($.CGEventCreate(null)); }";
    let js = match e {
        Ev::Move(x, y) => format!("{CG} post($.CGEventCreateMouseEvent(null, 5, {{x: {x}, y: {y}}}, 0));"),
        Ev::Button(b, down, clicks) => {
            let t = match (b, down) { (0, true) => 1, (0, false) => 2, (1, true) => 3, (1, false) => 4, (_, true) => 25, (_, false) => 26 };
            format!("{CG} var e = $.CGEventCreateMouseEvent(null, {t}, at(), {b}); $.CGEventSetIntegerValueField(e, 1, {clicks}); post(e);")
        }
        Ev::Scroll(v, hz) => format!("{CG} post($.CGEventCreateScrollWheelEvent2(null, 1, 2, {v}, {hz}, 0));"),
        Ev::Text(t) => format!("Application('System Events').keystroke({});", serde_json::to_string(t).unwrap_or_default()),
        Ev::Key(mods, k) => {
            let kc = code(k, true).ok_or("unknown key")?;
            let flags: u64 = mods.iter().map(|m| match m.as_str() { "shift" => 0x20000, "ctrl" => 0x40000, "alt" => 0x80000, _ => 0x100000 }).sum();
            format!("{CG} [true, false].forEach(function (d) {{ var e = $.CGEventCreateKeyboardEvent(null, {kc}, d); \
                $.CGEventSetFlags(e, {flags}); post(e); }});")
        }
        Ev::Wait(_) => return Ok(()),
    };
    osa(&js).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scr(w: u32, h: u32, x: i32, y: i32) -> Screen {
        Screen { id: "s".into(), name: "s".into(), w, h, primary: true, x, y, hz: 0 }
    }

    #[test]
    fn screenshot_pixels_map_back_onto_the_screen() {
        assert_eq!(fit(1920, 1080), (1366, 768));
        assert_eq!(fit(1280, 720), (1280, 720));
        let s = scr(1920, 1080, 1920, 459); // this PC's second screen, offset on the desktop
        assert_eq!(to_screen(0.0, 0.0, &s), (1920, 459));
        assert_eq!(to_screen(683.0, 384.0, &s), (1920 + 960, 459 + 540));
        assert_eq!(to_screen(99999.0, -5.0, &s), (1920 + 1919, 459)); // clamped onto the screen
    }

    #[test]
    fn keys_parse_like_the_tool_says() {
        assert_eq!(parse_key("ctrl+c", &[]).unwrap(), (vec!["ctrl".to_string()], "c".to_string()));
        assert_eq!(parse_key("Return", &[json!("cmd")]).unwrap(), (vec!["super".to_string()], "return".to_string()));
        assert_eq!(parse_key("Enter", &[]).unwrap().1, "return");
        assert!(parse_key("hyper+x", &[]).is_err());
        assert!(parse_key("printscreen", &[]).is_err());
        assert_eq!(code("a", false), Some(0x41));
        assert_eq!(code("a", true), Some(0));
        assert_eq!(code("f12", false), Some(0x7B));
        assert_eq!(code("9", true), Some(25));
    }

    #[test]
    fn actions_compile_to_events() {
        let s = scr(1366, 768, 0, 0);
        let ev = compile(&[json!({"kind": "click", "x": 10, "y": 20, "double": true}), json!({"kind": "type", "text": "hi"}),
                           json!({"kind": "key", "key": "ctrl+s"}), json!({"kind": "wait", "ms": 99999})], &s).unwrap();
        assert_eq!(ev[0], Ev::Move(10, 20));
        assert_eq!(ev[1..5], [Ev::Button(0, true, 1), Ev::Button(0, false, 1), Ev::Button(0, true, 2), Ev::Button(0, false, 2)]);
        assert_eq!(ev[5], Ev::Text("hi".into()));
        assert_eq!(ev[6], Ev::Key(vec!["ctrl".into()], "s".into()));
        assert_eq!(ev[7], Ev::Wait(5000));
        let drag = compile(&[json!({"kind": "drag", "x": 0, "y": 0, "to_x": 100, "to_y": 50})], &s).unwrap();
        assert_eq!(drag.last(), Some(&Ev::Button(0, false, 1)));
        assert!(drag.contains(&Ev::Move(100, 50)));
        assert!(compile(&[json!({"kind": "click", "x": "a", "y": 1})], &s).is_err());
        assert!(compile(&[json!({"kind": "explode"})], &s).is_err());
        assert!(compile(&[], &s).is_err());
        assert!(compile(&vec![json!({"kind": "wait"}); MAX_ACTIONS + 1], &s).is_err());
    }

    #[test]
    fn shrink_averages_blocks() {
        // 2x1 BGRA (blue, red) -> 1x1 RGB purple
        assert_eq!(shrink_bgra(&[255, 0, 0, 0, 0, 0, 255, 0], 2, 1, 1, 1), vec![127, 0, 127]);
        let png = encode_png(&[1, 2, 3], 1, 1).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }

    /// On a real desktop: `SOLINEAR_SHOT=out.png cargo test real_screen -- --ignored`. Moves the mouse and puts it back.
    #[test]
    #[ignore]
    fn real_screen() {
        let s = target(None);
        let v = screenshot(&s).unwrap();
        use base64::Engine;
        let png = base64::engine::general_purpose::STANDARD.decode(v["image"].as_str().unwrap()).unwrap();
        if let Ok(p) = std::env::var("SOLINEAR_SHOT") {
            std::fs::write(p, &png).unwrap();
        }
        println!("{} {}x{} from {s:?}, {} KB", v["screen"], v["width"], v["height"], png.len() / 1024);
        act(&compile(&[json!({"kind": "move", "x": 5, "y": 5})], &s).unwrap()).unwrap();
        act(&[Ev::Move(s.x + s.w as i32 / 2, s.y + s.h as i32 / 2)]).unwrap();
    }

    #[test]
    fn run_captures_output_and_times_out() {
        let r = run("echo hello", Duration::from_secs(10));
        assert_eq!(r["exit_code"], 0);
        assert!(r["stdout"].as_str().unwrap().contains("hello"));
        let slow = if cfg!(windows) { "ping -n 6 127.0.0.1" } else { "sleep 5" };
        let r = run(slow, Duration::from_millis(300));
        assert_eq!(r["timed_out"], true);
    }
}
