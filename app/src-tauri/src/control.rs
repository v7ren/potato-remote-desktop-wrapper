//! "AI control" of a host: a screenshot, mouse/keyboard input and (separately allowed) shell commands, for an AI
//! agent on the owner's other device (mcp.rs there). Off unless the owner turns it on in this host's settings;
//! the agent checks that and the caller's account before anything here runs.
//!
//! Coordinates: a screenshot is the screen scaled to at most MAX_W wide; actions use that screenshot's pixels
//! and are mapped back onto the screen here, so the caller never needs to know the screen's real size.
use crate::screens::Screen;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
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

/// A desktop point -> the screenshot's pixels (the reverse of to_screen).
pub fn to_shot(x: i32, y: i32, s: &Screen) -> (i32, i32) {
    let (sw, sh) = fit(s.w, s.h);
    (((x - s.x) as i64 * sw as i64 / s.w.max(1) as i64) as i32, ((y - s.y) as i64 * sh as i64 / s.h.max(1) as i64) as i32)
}

/// A box of the screenshot (x, y, w, h in its pixels) -> (x, y, w, h) on the screen itself, clamped onto it.
pub fn crop_region(x: f64, y: f64, w: f64, h: f64, s: &Screen) -> (i32, i32, u32, u32) {
    let (sw, sh) = fit(s.w, s.h);
    let (kx, ky) = (s.w as f64 / sw as f64, s.h as f64 / sh as f64);
    let (x0, y0) = (x.clamp(0.0, sw as f64 - 1.0).round(), y.clamp(0.0, sh as f64 - 1.0).round());
    let (x1, y1) = ((x + w).clamp(x0 + 1.0, sw as f64).round(), (y + h).clamp(y0 + 1.0, sh as f64).round());
    let (rx, ry) = ((x0 * kx).round() as i32, (y0 * ky).round() as i32);
    (rx, ry, (((x1 - x0) * kx).round() as u32).clamp(1, s.w - rx as u32), (((y1 - y0) * ky).round() as u32).clamp(1, s.h - ry as u32))
}

#[derive(Debug, PartialEq)]
pub enum Ev {
    Move(i32, i32),
    /// relative pixels (/input)
    MoveRel(i32, i32),
    /// Windows virtual-key down/up on its own (/input)
    Vk(u16, bool),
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
pub(crate) fn code(key: &str, mac: bool) -> Option<u16> {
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

/// `scale`: screen pixels per screenshot pixel (1 unless the screen is wider than MAX_W), so a caller can tell
/// the real size of what it sees.
pub fn screenshot(screen: &Screen) -> Result<Value, String> {
    let (w, h) = fit(screen.w, screen.h);
    let mut v = shot(screen, (0, 0, screen.w, screen.h), w, h)?;
    v["screen_width"] = screen.w.into();
    v["screen_height"] = screen.h.into();
    Ok(v)
}

fn shot(screen: &Screen, region: (i32, i32, u32, u32), w: u32, h: u32) -> Result<Value, String> {
    use base64::Engine;
    let png = capture_png(screen, region, w, h)?;
    Ok(json!({"image": base64::engine::general_purpose::STANDARD.encode(png), "mime": "image/png", "width": w, "height": h, "screen": screen.name,
              "scale": (region.2 as f64 / w as f64 * 1000.0).round() / 1000.0}))
}

/// A small picture of the screen for the phone's chat (Agent mode), at most 360 px wide: (base64 PNG, w, h).
pub fn thumb(screen: &Screen) -> Option<(String, u32, u32)> {
    use base64::Engine;
    let (w, h) = (360.min(screen.w).max(1), ((screen.h as u64 * 360.min(screen.w) as u64) / screen.w.max(1) as u64).max(1) as u32);
    let png = capture_png(screen, (0, 0, screen.w, screen.h), w, h).ok()?;
    Some((base64::engine::general_purpose::STANDARD.encode(png), w, h))
}

/// A crop of the screenshot at the screen's real resolution (at most MAX_W wide). `x`/`y` say where the crop sits in
/// the screenshot; `scale` is screen pixels per image pixel.
pub fn zoom(screen: &Screen, b: &Value) -> Result<Value, String> {
    let n = |k: &str| b[k].as_f64().ok_or(format!("{k} must be a number"));
    let r = crop_region(n("x")?, n("y")?, n("w")?, n("h")?, screen);
    let (w, h) = fit(r.2, r.3);
    let mut v = shot(screen, r, w, h)?;
    let (x, y) = to_shot(screen.x + r.0, screen.y + r.1, screen);
    v["x"] = x.into();
    v["y"] = y.into();
    Ok(v)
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

// --- Jobs: commands that outlive one request (fleet tasks). Kept in memory: an app restart loses them. -------
struct Job {
    started: Instant,
    res: Option<Value>,
}

static JOBS: LazyLock<Mutex<HashMap<String, Job>>> = LazyLock::new(Mutex::default);
const MAX_JOBS: usize = 64;
pub const MAX_JOB_SECS: u64 = 1800;

/// Starts `cmd` in the background (at most MAX_JOB_SECS) and returns `{id}`.
pub fn job_start(cmd: &str, timeout_s: u64) -> Result<Value, String> {
    if cmd.trim().is_empty() {
        return Err("command missing".into());
    }
    let mut jobs = JOBS.lock().unwrap();
    if jobs.len() >= MAX_JOBS {
        let oldest = jobs.iter().filter(|(_, j)| j.res.is_some()).min_by_key(|(_, j)| j.started).map(|(k, _)| k.clone());
        jobs.remove(&oldest.ok_or("too many commands are running here")?);
    }
    let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    jobs.insert(id.clone(), Job { started: Instant::now(), res: None });
    let (cmd, key) = (cmd.to_string(), id.clone());
    std::thread::spawn(move || {
        let r = run(&cmd, Duration::from_secs(timeout_s.clamp(1, MAX_JOB_SECS)));
        if let Some(j) = JOBS.lock().unwrap().get_mut(&key) {
            j.res = Some(r);
        }
    });
    Ok(json!({"id": id}))
}

/// `{done, exit_code, stdout_tail, stderr_tail, timed_out}`; an id this app doesn't know (it restarted) is `{done, lost}`.
pub fn job_poll(id: &str) -> Value {
    match JOBS.lock().unwrap().get(id) {
        None => json!({"done": true, "lost": true, "error": "This job is gone (Solinear restarted on that computer, or it never started)."}),
        Some(Job { res: None, .. }) => json!({"done": false}),
        Some(Job { res: Some(r), .. }) => json!({"done": true, "exit_code": r["exit_code"], "stdout_tail": r["stdout"], "stderr_tail": r["stderr"],
                                                 "timed_out": r["timed_out"], "error": r["error"]}),
    }
}

// --- The window's accessibility tree: what is on screen by name, so the AI needn't guess pixels ----------------
/// One element, in desktop pixels. Its id is its place in the walk (parents before children).
#[derive(Debug, PartialEq)]
pub struct El {
    pub depth: usize,
    pub role: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

const MAX_DEPTH: usize = 12;
const MAX_EL: usize = if cfg!(windows) { 400 } else { 150 }; // the Mac walk asks one question per property: slow

/// UI Automation's control type id -> a short lowercase role.
#[cfg_attr(not(windows), allow(dead_code))]
fn role_name(control_type: i32) -> String {
    const ROLES: [&str; 41] = ["button", "calendar", "checkbox", "combobox", "edit", "link", "image", "listitem", "list", "menu", "menubar",
        "menuitem", "progressbar", "radiobutton", "scrollbar", "slider", "spinner", "statusbar", "tab", "tabitem", "text", "toolbar",
        "tooltip", "tree", "treeitem", "custom", "group", "thumb", "datagrid", "dataitem", "document", "splitbutton", "window", "pane",
        "header", "headeritem", "table", "titlebar", "separator", "semanticzoom", "appbar"];
    ROLES.get((control_type - 50000) as usize).unwrap_or(&"other").to_string()
}

/// Whether an element is worth listing: sized, and named or something you type into or tick.
fn worth_listing(e: &El) -> bool {
    e.w > 0 && e.h > 0 && (!e.name.trim().is_empty() || ["edit", "checkbox", "combobox", "radiobutton", "slider", "textfield", "textarea"].contains(&e.role.as_str()))
}

/// The Mac walk's JSON rows `[depth, "AXRole", name, x, y, w, h]` -> elements.
#[cfg_attr(windows, allow(dead_code))]
fn mac_rows(json: &str) -> Vec<El> {
    let rows: Vec<Value> = serde_json::from_str(json).unwrap_or_default();
    rows.iter().filter_map(|r| {
        let n = |i: usize| r[i].as_f64().map(|v| v.round() as i32);
        let role = r[1].as_str()?.trim_start_matches("AX").to_lowercase();
        Some(El { depth: r[0].as_u64()? as usize, role, name: r[2].as_str()?.chars().take(100).collect(), x: n(3)?, y: n(4)?, w: n(5)?, h: n(6)? })
    }).filter(worth_listing).collect()
}

/// An element as the caller sees it: the screenshot's pixels.
fn el_json(id: usize, e: &El, s: &Screen) -> Value {
    let ((x, y), (x2, y2)) = (to_shot(e.x, e.y, s), to_shot(e.x + e.w, e.y + e.h, s));
    json!({"id": id, "role": e.role, "name": e.name, "x": x, "y": y, "w": x2 - x, "h": y2 - y})
}

fn walk(b: &Value) -> Result<Vec<El>, String> {
    ui_walk(b["window"].as_str().filter(|w| !w.is_empty()))
}

/// The element a call means: by `id` (from ui_tree), else by `name` (exact beats partial, any case), narrowed by `role`.
fn pick_el<'a>(els: &'a [El], b: &Value) -> Result<(usize, &'a El), String> {
    if let Some(id) = b["id"].as_u64() {
        return els.get(id as usize).map(|e| (id as usize, e)).ok_or("No element has that id: the window changed, ask ui_tree again.".into());
    }
    let name = b["name"].as_str().filter(|n| !n.is_empty()).ok_or("Say which element: id or name.")?.to_lowercase();
    let role = b["role"].as_str().map(str::to_lowercase);
    let by = |exact: bool| els.iter().enumerate().find(|(_, e)| {
        let n = e.name.to_lowercase();
        role.as_ref().is_none_or(|r| e.role == *r) && if exact { n == name } else { n.contains(&name) }
    });
    by(true).or_else(|| by(false)).ok_or(format!("No element named {name:?} in this window. ui_tree shows what's there."))
}

pub fn ui_tree(b: &Value, s: &Screen) -> Result<Value, String> {
    let depth = b["max_depth"].as_u64().unwrap_or(MAX_DEPTH as u64) as usize;
    let list: Vec<Value> = walk(b)?.iter().enumerate().filter(|(_, e)| e.depth < depth).map(|(i, e)| el_json(i, e, s)).collect();
    Ok(json!({"count": list.len(), "elements": list}))
}

pub fn ui_find(b: &Value, s: &Screen) -> Result<Value, String> {
    let t = b["text"].as_str().filter(|t| !t.is_empty()).ok_or("text missing")?.to_lowercase();
    let list: Vec<Value> = walk(b)?.iter().enumerate().filter(|(_, e)| e.name.to_lowercase().contains(&t)).take(30).map(|(i, e)| el_json(i, e, s)).collect();
    Ok(json!({"count": list.len(), "matches": list}))
}

/// Click the middle of the element; with `text`, then type it (after any text already there).
pub fn ui_click(b: &Value, s: &Screen, text: Option<&str>) -> Result<Value, String> {
    let els = walk(b)?;
    let (i, e) = pick_el(&els, b)?;
    let mut ev = vec![Ev::Move(e.x + e.w / 2, e.y + e.h / 2), Ev::Button(0, true, 1), Ev::Button(0, false, 1)];
    if let Some(t) = text {
        ev.extend([Ev::Wait(150), Ev::Text(t.to_string())]);
    }
    act(&ev)?;
    Ok(json!({"ok": true, "element": el_json(i, e, s)}))
}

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
fn capture_png(s: &Screen, region: (i32, i32, u32, u32), w: u32, h: u32) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Gdi::*;
    let (rx, ry, rw, rh) = region; // on the screen; shrunk to w x h
    let (sw, sh) = (rw as i32, rh as i32);
    let mut px = vec![0u8; (rw * rh * 4) as usize];
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, sw, sh);
        let old = SelectObject(mem, bmp.into());
        let copied = BitBlt(mem, 0, 0, sw, sh, Some(screen), s.x + rx, s.y + ry, SRCCOPY | CAPTUREBLT);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: sw, biHeight: -sh, // negative: top row first
            biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default()
        };
        let rows = GetDIBits(mem, bmp, 0, rh, Some(px.as_mut_ptr().cast()), &mut bi, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        copied.map_err(|e| format!("couldn't capture the screen: {e}"))?;
        if rows == 0 {
            return Err("couldn't read the screen".into());
        }
    }
    encode_png(&shrink_bgra(&px, rw, rh, w, h), w, h)
}

#[cfg(windows)]
fn ui_walk(window: Option<&str>) -> Result<Vec<El>, String> {
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Accessibility::*;
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    // pre-order walk of the control view; offscreen elements and what is under them are skipped
    unsafe fn walk(w: &IUIAutomationTreeWalker, e: &IUIAutomationElement, depth: usize, out: &mut Vec<El>) {
        let mut child = w.GetFirstChildElement(e).ok();
        while let Some(c) = child {
            if out.len() >= MAX_EL {
                return;
            }
            if !c.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) {
                let r = c.CurrentBoundingRectangle().unwrap_or_default();
                let el = El {
                    depth, role: role_name(c.CurrentControlType().map(|t| t.0).unwrap_or(0)),
                    name: c.CurrentName().map(|n| n.to_string()).unwrap_or_default().chars().take(100).collect(),
                    x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top,
                };
                if worth_listing(&el) {
                    out.push(el);
                }
                if depth + 1 < MAX_DEPTH {
                    walk(w, &c, depth + 1, out);
                }
            }
            child = w.GetNextSiblingElement(&c).ok();
        }
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED); // fails harmlessly if this thread already did
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        let tree = uia.ControlViewWalker().map_err(|e| e.to_string())?;
        let root = match window {
            Some(want) => {
                let want = want.to_lowercase();
                let desktop = uia.GetRootElement().map_err(|e| e.to_string())?;
                let mut c = tree.GetFirstChildElement(&desktop).ok();
                loop {
                    let Some(w) = c else { return Err(format!("No window with {want:?} in its title.")) };
                    if w.CurrentName().is_ok_and(|n| n.to_string().to_lowercase().contains(&want)) {
                        break w;
                    }
                    c = tree.GetNextSiblingElement(&w).ok();
                }
            }
            None => {
                let fg = GetForegroundWindow();
                if fg.0.is_null() {
                    return Err("No window is in front.".into());
                }
                uia.ElementFromHandle(fg).map_err(|e| e.to_string())?
            }
        };
        let mut out = vec![];
        walk(&tree, &root, 0, &mut out);
        Ok(out)
    }
}

#[cfg(windows)]
pub(crate) fn post(e: &Ev) -> Result<(), String> {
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
    let ext = |vk: u16| if [0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2C, 0x2D, 0x2E, 0x5B, 0x5C, 0x5D, 0x6F, 0x90, 0xA3, 0xA5].contains(&vk) { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
    let inputs: Vec<INPUT> = match e {
        Ev::Move(x, y) => {
            return unsafe { SetCursorPos(*x, *y) }.map_err(|e| e.to_string());
        }
        Ev::MoveRel(dx, dy) => vec![INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: *dx, dy: *dy, dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } },
        }],
        // scan codes, so games (DirectInput / raw input) accept it; arrows and the like also need the extended flag
        Ev::Vk(vk, down) => {
            let scan = unsafe { MapVirtualKeyW(*vk as u32, MAPVK_VK_TO_VSC) } as u16;
            let up = if *down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
            vec![if scan == 0 { key(*vk, 0, ext(*vk) | up) } else { key(0, scan, ext(*vk) | up | KEYEVENTF_SCANCODE) }]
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
fn capture_png(s: &Screen, region: (i32, i32, u32, u32), w: u32, _h: u32) -> Result<Vec<u8>, String> {
    let f = std::env::temp_dir().join(format!("solinear-shot-{}.png", uuid::Uuid::new_v4().simple()));
    let mut cmd = Command::new("screencapture");
    cmd.args(["-x", "-t", "png"]);
    if region == (0, 0, s.w, s.h) { cmd.arg("-m"); } else { cmd.arg(format!("-R{},{},{},{}", region.0, region.1, region.2, region.3)); }
    let shot = cmd.arg(&f).status().map_err(|e| e.to_string())?;
    let _ = Command::new("sips").args(["--resampleWidth", &w.to_string()]).arg(&f).output();
    let png = std::fs::read(&f);
    let _ = std::fs::remove_file(&f);
    match png {
        Ok(p) if shot.success() && !p.is_empty() => Ok(p),
        _ => Err("couldn't capture the screen (allow Screen Recording for Solinear on this Mac)".into()),
    }
}

/// UNCOMPILED on a Mac so far. The front window's elements through System Events (macOS's UI scripting, the same
/// Accessibility API as AXUIElement; needs the Accessibility permission hosting already asks for). Slow on big windows.
#[cfg(not(windows))]
fn ui_walk(window: Option<&str>) -> Result<Vec<El>, String> {
    let want = serde_json::to_string(&window.map(str::to_lowercase)).unwrap_or("null".into());
    let js = format!("var se = Application('System Events'); var p = se.processes.whose({{frontmost: true}})[0]; var want = {want}; \
        var ws = p.windows(); var win = null; \
        for (var i = 0; i < ws.length; i++) {{ if (!want || (ws[i].name() || '').toLowerCase().indexOf(want) >= 0) {{ win = ws[i]; break; }} }} \
        var out = []; \
        function walk(e, d) {{ var k = []; try {{ k = e.uiElements(); }} catch (x) {{}} \
            for (var i = 0; i < k.length && out.length < {MAX_EL}; i++) {{ \
                try {{ var pos = k[i].position(), sz = k[i].size(); var n = k[i].name() || k[i].description() || k[i].title() || ''; \
                    out.push([d, String(k[i].role()), String(n), pos[0], pos[1], sz[0], sz[1]]); }} catch (x) {{}} \
                if (d + 1 < {MAX_DEPTH}) walk(k[i], d + 1); }} }} \
        if (win) walk(win, 0); JSON.stringify(out)");
    let out = osa(&js)?;
    if out == "[]" {
        return Err("No window found (is Accessibility allowed for Solinear?).".into());
    }
    Ok(mac_rows(&out))
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn post(_: &Ev) -> Result<(), String> {
    Err("input is only supported on Windows and Mac".into())
}

#[cfg(target_os = "macos")]
mod cg {
    use std::ffi::c_void;
    pub type Ref = *mut c_void;
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Point {
        pub x: f64,
        pub y: f64,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGEventCreate(source: Ref) -> Ref;
        pub fn CGEventGetLocation(e: Ref) -> Point;
        pub fn CGEventCreateMouseEvent(source: Ref, ty: u32, pos: Point, button: u32) -> Ref;
        pub fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
        pub fn CGEventCreateScrollWheelEvent2(source: Ref, units: u32, count: u32, w1: i32, w2: i32, w3: i32) -> Ref;
        pub fn CGEventKeyboardSetUnicodeString(e: Ref, len: usize, s: *const u16);
        pub fn CGEventSetFlags(e: Ref, flags: u64);
        pub fn CGEventSetIntegerValueField(e: Ref, field: u32, v: i64);
        pub fn CGEventPost(tap: u32, e: Ref);
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CFRelease(p: Ref);
    }
}

/// UNCOMPILED and untested on a Mac: CoreGraphics events posted straight to the HID tap (kCGHIDEventTap = 0), no
/// process per event. Modifier state is kept here (every event carries the held flags) because posting a bare
/// modifier keycode doesn't set them for the apps.
#[cfg(target_os = "macos")]
pub(crate) fn post(e: &Ev) -> Result<(), String> {
    use cg::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed};
    static MODS: AtomicU64 = AtomicU64::new(0); // held modifier flags
    static BTNS: AtomicU8 = AtomicU8::new(0); // held mouse buttons, one bit each (moves then go out as drags)
    static SWALLOW: AtomicBool = AtomicBool::new(false); // the Space-up of a Win+Space turned into Ctrl+Space
    const SHIFT: u64 = 0x20000;
    const CTRL: u64 = 0x40000;
    const ALT: u64 = 0x80000;
    const CMD: u64 = 0x100000;
    unsafe fn send(ev: Ref, flags: u64) {
        if !ev.is_null() {
            CGEventSetFlags(ev, flags);
            CGEventPost(0, ev);
            CFRelease(ev);
        }
    }
    unsafe fn at() -> Point {
        let c = CGEventCreate(std::ptr::null_mut());
        let p = CGEventGetLocation(c);
        CFRelease(c);
        p
    }
    unsafe fn key(kc: u16, down: bool, flags: u64) {
        send(CGEventCreateKeyboardEvent(std::ptr::null_mut(), kc, down), flags);
    }
    let mods = MODS.load(Relaxed);
    unsafe {
        match e {
            Ev::Move(..) | Ev::MoveRel(..) => {
                let p = at();
                let (x, y, dx, dy) = match *e {
                    Ev::Move(x, y) => (x as f64, y as f64, x as f64 - p.x, y as f64 - p.y),
                    Ev::MoveRel(dx, dy) => ((p.x + dx as f64).max(0.0), (p.y + dy as f64).max(0.0), dx as f64, dy as f64),
                    _ => unreachable!(),
                };
                let b = BTNS.load(Relaxed);
                let (ty, btn) = if b & 1 != 0 { (6, 0) } else if b & 2 != 0 { (7, 1) } else if b & 4 != 0 { (27, 2) } else { (5, 0) };
                let ev = CGEventCreateMouseEvent(std::ptr::null_mut(), ty, Point { x, y }, btn);
                if !ev.is_null() {
                    CGEventSetIntegerValueField(ev, 4, dx as i64); // kCGMouseEventDeltaX, for games
                    CGEventSetIntegerValueField(ev, 5, dy as i64);
                }
                send(ev, mods);
            }
            Ev::Button(b, down, clicks) => {
                let ty = match (b, down) { (0, true) => 1, (0, false) => 2, (1, true) => 3, (1, false) => 4, (_, true) => 25, (_, false) => 26 };
                let bit = 1u8 << (*b).min(2);
                if *down { BTNS.fetch_or(bit, Relaxed); } else { BTNS.fetch_and(!bit, Relaxed); }
                let ev = CGEventCreateMouseEvent(std::ptr::null_mut(), ty, at(), (*b).min(2) as u32);
                if !ev.is_null() {
                    CGEventSetIntegerValueField(ev, 1, *clicks as i64); // kCGMouseEventClickState
                }
                send(ev, mods);
            }
            Ev::Scroll(v, hz) => send(CGEventCreateScrollWheelEvent2(std::ptr::null_mut(), 1, 2, *v, *hz, 0), mods),
            Ev::Text(t) => {
                for ch in t.chars() {
                    let mut u = [0u16; 2];
                    let u = ch.encode_utf16(&mut u);
                    for down in [true, false] {
                        let ev = CGEventCreateKeyboardEvent(std::ptr::null_mut(), 0, down);
                        if !ev.is_null() {
                            CGEventKeyboardSetUnicodeString(ev, u.len(), u.as_ptr());
                        }
                        send(ev, 0);
                    }
                }
            }
            Ev::Key(m, k) => {
                let kc = code(k, true).ok_or("unknown key")?;
                let flags = m.iter().map(|m| match m.as_str() { "shift" => SHIFT, "ctrl" => CTRL, "alt" => ALT, _ => CMD }).sum();
                key(kc, true, flags);
                key(kc, false, flags);
            }
            Ev::Vk(vk, down) => {
                let Some(kc) = crate::input::vk_to_mac(*vk) else { return Ok(()) };
                let bit = match kc { 56 | 60 => SHIFT, 59 | 62 => CTRL, 58 | 61 => ALT, 55 | 54 => CMD, _ => 0 };
                let mods = if *down { MODS.fetch_or(bit, Relaxed) | bit } else { MODS.fetch_and(!bit, Relaxed) & !bit };
                if kc == 49 && mods & CMD != 0 && *down {
                    // Win+Space: the Mac input-source switch is Ctrl+Space
                    SWALLOW.store(true, Relaxed);
                    key(59, true, CTRL);
                    key(49, true, CTRL);
                    key(49, false, CTRL);
                    key(59, false, 0);
                } else if kc == 49 && !*down && SWALLOW.swap(false, Relaxed) {
                } else {
                    key(kc, *down, mods);
                }
            }
            Ev::Wait(_) => {}
        }
    }
    Ok(())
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

    #[test]
    fn crops_and_scale_follow_the_screenshot() {
        let s = scr(2732, 1536, 0, 0); // fit() halves it: 1366 x 768
        assert_eq!(to_shot(1366, 768, &s), (683, 384));
        assert_eq!(crop_region(100.0, 50.0, 200.0, 100.0, &s), (200, 100, 400, 200));
        assert_eq!(crop_region(-5.0, 700.0, 99999.0, 99999.0, &s), (0, 1400, 2732, 136)); // clamped onto the screen
        assert_eq!(crop_region(10.0, 10.0, 0.0, 0.0, &s).2, 2); // never empty
    }

    #[test]
    fn elements_are_picked_by_id_or_name() {
        let el = |role: &str, name: &str| El { depth: 0, role: role.into(), name: name.into(), x: 10, y: 20, w: 100, h: 40 };
        let els = [el("button", "Save as"), el("button", "Save"), el("edit", "")];
        assert_eq!(pick_el(&els, &json!({"id": 2})).unwrap().0, 2);
        assert!(pick_el(&els, &json!({"id": 3})).is_err());
        assert_eq!(pick_el(&els, &json!({"name": "save"})).unwrap().0, 1); // exact beats partial
        assert_eq!(pick_el(&els, &json!({"name": "sav", "role": "Button"})).unwrap().0, 0);
        assert!(pick_el(&els, &json!({"name": "save", "role": "edit"})).is_err());
        assert!(pick_el(&els, &json!({})).is_err());
        let s = scr(2732, 1536, 0, 0);
        assert_eq!(el_json(1, &els[0], &s), json!({"id": 1, "role": "button", "name": "Save as", "x": 5, "y": 10, "w": 50, "h": 20}));
    }

    #[test]
    fn tree_rows_become_listed_elements() {
        assert_eq!(role_name(50000), "button");
        assert_eq!(role_name(50004), "edit");
        assert_eq!(role_name(1), "other");
        let rows = r#"[[0,"AXButton","OK",1,2,30,10],[0,"AXGroup","",0,0,500,500],[1,"AXTextField","",5,5,80,20],[1,"AXButton","tiny",0,0,0,0]]"#;
        let els = mac_rows(rows);
        assert_eq!(els.len(), 2); // the unnamed group and the zero-size button are dropped
        assert_eq!((els[0].role.as_str(), els[0].name.as_str(), els[0].w), ("button", "OK", 30));
        assert_eq!(els[1].role, "textfield");
        assert!(mac_rows("nonsense").is_empty());
    }

    #[test]
    fn jobs_finish_and_unknown_ones_are_lost() {
        let id = job_start("echo jobdone", 20).unwrap()["id"].as_str().unwrap().to_string();
        let mut p = job_poll(&id);
        for _ in 0..200 {
            if p["done"] == true { break; }
            std::thread::sleep(Duration::from_millis(50));
            p = job_poll(&id);
        }
        assert_eq!(p["done"], true);
        assert_eq!(p["exit_code"], 0);
        assert!(p["stdout_tail"].as_str().unwrap().contains("jobdone"));
        assert_eq!(job_poll("nope")["lost"], true);
        assert!(job_start("  ", 5).is_err());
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
