//! Client side: find the owner's hosts, pair with them, start the stream. Moonlight's own UI never opens.
//! Two addresses per host: `ip` (tailnet IP, for its agent, reached through `Net`) and `addr` (what Moonlight
//! connects to: the local forwarder from `Net::connect`).
use crate::apollo::BASE_PORT;
use crate::net::Net;
use crate::screens::Screen;
use crate::store::{self, Cfg, MAC};
use crate::quality;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub fn exe() -> PathBuf {
    if MAC {
        bundled_mac().unwrap_or_else(|| PathBuf::from("/Applications/Moonlight.app/Contents/MacOS/Moonlight"))
    } else {
        store::bin().join("moonlight/Moonlight.exe")
    }
}

/// Our patched Moonlight inside Solinear.app (Contents/Resources/Moonlight.app, see the Mac CI build).
fn bundled_mac() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?; // Solinear.app/Contents/MacOS/solinear
    let p = me.parent()?.parent()?.join("Resources/Moonlight.app/Contents/MacOS/Moonlight");
    p.exists().then_some(p)
}

/// Our patched build, with the control channel: always on Windows (bin/moonlight); on the Mac only when
/// bundled (a stock /Applications/Moonlight.app has none, and gets simulated key presses instead).
fn patched() -> bool {
    !MAC || bundled_mac().is_some()
}

/// Portable mode keeps its settings in the cwd: our own folder, so pairings and learned addresses aren't shared
/// with any other Moonlight (including the old Solinear's copy). On the Mac too: a shared Moonlight had learned
/// [::1] as the Mac's own address, so pairing through our forwarder paired the Mac with itself.
fn cwd() -> Option<PathBuf> {
    patched().then(|| store::data_dir().join("moonlight"))
}

/// Moonlight tries every address it knows for a host and streams over whichever answers first, which may skip
/// our forwarder (a LAN or another Tailscale's address). So: no network discovery, and each run starts with only
/// the address we give it. shortcut: it can still learn the host's own LocalIP from serverinfo during a run;
/// such an address only answers when that path works anyway.
pub fn only_given_addresses(ini: &str) -> String {
    let mut out: Vec<String> = vec![];
    let mut mdns = false;
    for line in ini.lines() {
        let key = line.split_once('=').map_or("", |(k, _)| k);
        if key == "mdns" {
            mdns = true;
            out.push("mdns=false".into());
        } else if ["localaddress", "remoteaddress", "ipv6address"].iter().any(|k| key.ends_with(&format!("\\{k}"))) {
            out.push(format!("{key}="));
        } else {
            out.push(line.into());
        }
    }
    if !mdns {
        match out.iter().position(|l| l == "[General]") {
            Some(i) => out.insert(i + 1, "mdns=false".into()),
            None => out.splice(0..0, ["[General]".to_string(), "mdns=false".into()]).for_each(drop),
        }
    }
    out.join("\n") + "\n"
}

fn addr(ip: &str) -> String {
    if ip.contains(':') { format!("[{ip}]:{BASE_PORT}") } else { format!("{ip}:{BASE_PORT}") }
}

pub fn list_args(ip: &str) -> Vec<String> {
    vec!["list".into(), addr(ip)]
}

pub fn pair_args(ip: &str, pin: &str) -> Vec<String> {
    vec!["pair".into(), addr(ip), "--pin".into(), pin.into()]
}

pub fn stream_args(ip: &str, flags: Vec<String>) -> Vec<String> {
    ["stream".to_string(), addr(ip), "Desktop".into()].into_iter().chain(flags).collect()
}

fn command(args: &[String]) -> Command {
    let mut c = Command::new(exe());
    c.args(args);
    if let Some(d) = cwd() {
        let _ = std::fs::write(d.join("portable.dat"), "");
        // Qt names the settings folder after the organization on Windows, its domain on the Mac
        let sub = if MAC { "moonlight-stream.com" } else { "Moonlight Game Streaming Project" };
        let _ = std::fs::create_dir_all(d.join(sub));
        let ini = d.join(sub).join("Moonlight.ini");
        let _ = std::fs::write(&ini, only_given_addresses(&std::fs::read_to_string(&ini).unwrap_or_default()));
        c.current_dir(d);
    }
    c
}

// --- talking to a host's agent ------------------------------------------------------------------------------
/// (status code, body). Err = host unreachable. 30s: /keys and /cancel may restart the host's server.
pub fn agent_post(net: &dyn Net, ip: &str, path: &str, body: Value) -> Result<(u16, Value), String> {
    net.agent("POST", ip, path, Some(body), Duration::from_secs(30))
}

pub fn agent_info(net: &dyn Net, ip: &str) -> Option<Value> {
    match net.agent("GET", ip, "/info", None, Duration::from_secs(3)) {
        Ok((200, v)) if v.is_object() => Some(v),
        _ => None,
    }
}

// --- pairing ------------------------------------------------------------------------------------------------
pub fn is_paired(addr: &str) -> bool {
    // moonlight's pair/stream always exit 0; `list` is the only honest check
    let mut c = command(&list_args(addr));
    let Ok(mut child) = store::quiet(&mut c).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() else { return false };
    let end = Instant::now() + Duration::from_secs(40);
    while Instant::now() < end {
        match child.try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => return false,
        }
    }
    let _ = child.kill();
    false
}

/// The host's streaming server takes a few seconds to (re)start; don't hand Moonlight a closed port.
/// An HTTP answer, not a TCP connect: the local forwarder accepts connections even while the host is down.
pub fn wait_for_server(addr: &str, timeout: Duration) -> bool {
    let a: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(3))).build().into();
    let url = format!("http://{}/serverinfo", self::addr(addr));
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if a.get(&url).call().is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    false
}

/// Ask the host to remap keys for this device's keyboard (Mac Cmd+C -> Ctrl+C on Windows, and back). The host
/// restarts its server when the mapping changes, so wait for it before Moonlight connects.
pub fn match_keys(net: &dyn Net, ip: &str, addr: &str, on: bool, shared: bool) {
    // tell the host who is about to stream (its "now streaming" popup); older hosts answer 404, which is fine
    let _ = agent_post(net, ip, "/session", json!({"client": hostname()}));
    if shared {
        return; // a guest may not change the host's key map (it also gets its permissions applied by the call above)
    }
    let client_os = if !on { "" } else if MAC { "mac" } else { "windows" };
    if let Ok((200, v)) = agent_post(net, ip, "/keys", json!({"client_os": client_os})) {
        if v["restarted"] == true {
            std::thread::sleep(Duration::from_secs(1));
            wait_for_server(addr, Duration::from_secs(20));
        }
    } // older host without /keys: stream without the remap
}

pub fn pair(net: &dyn Net, ip: &str, addr: &str) -> Result<bool, String> {
    let pin = format!("{:04}", rand::random::<u32>() % 10_000);
    // No /cancel up front: on a Windows host it restarts the streaming server (~15 s on every first connect).
    // A stale pairing is cleared after a failed try instead (below), so the next try works.
    let mut c = command(&pair_args(addr, &pin));
    if patched() {
        c.env("SOLINEAR_CONTROL", "1"); // no PIN window: Solinear enters the PIN on the host itself
    }
    if MAC {
        if let Ok(f) = std::fs::File::create(store::data_dir().join("moonlight-pair.log")) {
            c.stderr(f); // the Mac's Moonlight logs only to stderr
        }
    }
    let mut child = c.stdout(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    // the patched Moonlight says why it failed ("error <text>"): keep it for the message
    let said: Arc<Mutex<Option<String>>> = Arc::default();
    if let Some(out) = child.stdout.take() {
        let said = said.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(e) = line.strip_prefix("error ") {
                    *said.lock().unwrap() = Some(e.trim().to_string());
                }
            }
        });
    }
    let end = Instant::now() + Duration::from_secs(30); // room for a first-time macOS "Allow incoming connections?" prompt
    let mut ok = false;
    let mut res = Ok(());
    while Instant::now() < end && matches!(child.try_wait(), Ok(None)) && !ok {
        std::thread::sleep(Duration::from_millis(500)); // the server rejects the PIN until moonlight's request is pending
        match agent_post(net, ip, "/pair", json!({"pin": pin, "name": hostname()})) {
            Ok((200, v)) => ok = v["status"] == true,
            Ok((403, _)) => {
                res = Err("That PC belongs to a different account.".to_string());
                break;
            }
            _ => {}
        }
    }
    if ok {
        let end = Instant::now() + Duration::from_secs(15); // success quits by itself
        while Instant::now() < end && matches!(child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(200));
        }
    } else {
        let _ = agent_post(net, ip, "/cancel", json!({})); // don't leave a request that blocks the next try for 5 min
    }
    let _ = child.kill();
    res?;
    if is_paired(addr) {
        return Ok(true);
    }
    std::thread::sleep(Duration::from_millis(100)); // let the reader catch Moonlight's last line
    let said = said.lock().unwrap().take();
    match said {
        Some(e) => Err(format!("Couldn't pair with that PC: {e}")),
        None if !ok => Err("Couldn't pair: the PC never accepted the PIN. Is Solinear open on it?".into()),
        None => Ok(false),
    }
}

/// This computer's name. Windows has COMPUTERNAME; a Mac app gets no name in its environment, so ask macOS
/// (LocalHostName, e.g. "Rens-MacBook-Pro"), else the `hostname` command.
pub fn hostname() -> String {
    let run = |cmd: &str, args: &[&str]| {
        Command::new(cmd).args(args).output().ok().filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_end_matches(".local").to_string())
            .filter(|s| !s.is_empty())
    };
    std::env::var("COMPUTERNAME").ok()
        .or_else(|| if MAC { run("scutil", &["--get", "LocalHostName"]) } else { None })
        .or_else(|| run("hostname", &[]))
        .unwrap_or_else(|| "device".into())
}

/// The tailnet name this computer gets from its name (Tailscale's DNS label rules), e.g. "Ren-PC" -> "ren-pc".
pub fn tailnet_name(computer: &str) -> String {
    computer.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>().trim_matches('-').into()
}

// --- streaming ----------------------------------------------------------------------------------------------
#[derive(Clone, Debug, PartialEq)]
pub struct Opts {
    pub quality: String,
    pub display_mode: String,
    pub reverse_scroll: bool,
    pub hdr: bool,
    pub size: (u32, u32),
    pub fps: u32,
    /// Alt+Tab is sent as this key + Tab (the host's app switcher), e.g. Cmd+Tab on a Mac host; None: as is
    pub alt_tab_vk: Option<u16>,
}

/// What Alt+Tab should press on the host: on a Mac host from a PC, Cmd. With matched keys the host turns Ctrl into
/// Cmd, so send Ctrl; without, the Win key is the Mac's Cmd.
pub fn alt_tab_vk(host_os: &str, match_keys: bool) -> Option<u16> {
    (host_os == "mac" && !MAC).then_some(if match_keys { 0xA2 } else { 0x5B })
}

/// A Mac gets a normal window: borderless there has no title bar and no Space of its own (it can't be swiped to);
/// the green button or the toolbar's FULL makes a proper fullscreen Space.
pub const DEFAULT_DISPLAY_MODE: &str = if MAC { "windowed" } else { "borderless" };

/// Defaults from saved settings and this screen, streaming the host's `screen` at its own shape (see quality::fit).
pub fn default_opts(cfg: &Cfg, screen: Option<&Screen>) -> Opts {
    let (cw, ch, fps) = quality::screen();
    Opts {
        quality: cfg.get("quality").and_then(Value::as_str).unwrap_or("auto").into(),
        display_mode: cfg.get("display_mode").and_then(Value::as_str).unwrap_or(DEFAULT_DISPLAY_MODE).into(),
        reverse_scroll: cfg.get("reverse_scroll").and_then(Value::as_bool).unwrap_or(false),
        hdr: cfg.get("adv_hdr").and_then(Value::as_bool).unwrap_or(false),
        size: cfg.get("adv_resolution").and_then(Value::as_str).and_then(|r| r.split_once('x'))
            .and_then(|(w, h)| Some((w.parse().ok().filter(|n| *n >= 320)?, h.parse().ok().filter(|n| *n >= 240)?)))
            .unwrap_or_else(|| screen.map_or((cw, ch), |s| quality::fit(s.w, s.h, cw, ch))),
        fps: cfg.get("adv_fps").and_then(Value::as_u64).filter(|f| (10..=240).contains(f)).map_or(fps, |f| f as u32), // host refresh cap still applies (commands.rs play)
        alt_tab_vk: None,
    }
}

/// Our patched Moonlight's control channel (moonlight-patches/): commands on its stdin, status on its stdout.
pub struct Ctl {
    stdin: ChildStdin,
    connected: Arc<(Mutex<bool>, Condvar)>,
}

impl Ctl {
    pub fn send(&mut self, line: &str) -> Result<(), String> {
        writeln!(self.stdin, "{line}").and_then(|_| self.stdin.flush()).map_err(|e| format!("The stream isn't answering: {e}"))
    }

    /// Set once the stream is up (Moonlight's "connected" line).
    pub fn connected(&self) -> Arc<(Mutex<bool>, Condvar)> {
        self.connected.clone()
    }
}

pub fn wait_connected(up: &(Mutex<bool>, Condvar), timeout: Duration) -> bool {
    let g = up.0.lock().unwrap();
    *up.1.wait_timeout_while(g, timeout, |up| !*up).unwrap().0
}

/// The toolbar's key (as for send_combo) as a control-channel command.
pub fn ctl_command(key: &str) -> Option<String> {
    let c = match key {
        "x" => "combo fullscreen",
        "m" => "combo mouse-mode",
        "s" => "combo stats",
        "z" => "combo ungrab",
        "q" => "quit",
        k => return f_index(k).map(|n| format!("screen {}", n + 1)),
    };
    Some(c.into())
}

/// The stream, plus its control channel where Moonlight is our patched build (Windows; the Mac still uses
/// the installed stock Moonlight.app, driven by simulated key presses).
/// Gets each status line of a patched Moonlight's stream (see moonlight-patches/README.md).
pub type OnLine = Arc<dyn Fn(&str) + Send + Sync>;

pub fn stream(addr: &str, o: &Opts, direct: bool, on_line: OnLine) -> std::io::Result<(Child, Option<Ctl>)> {
    let cfg = store::load(); // read per stream, so Advanced changes apply on the next connect or toolbar reconnect
    let kbps = quality::adv_bitrate(&cfg, direct).unwrap_or_else(|| quality::bitrate_kbps(o.size.0, o.size.1, o.fps, direct, &o.quality));
    let mut flags = quality::flags(o.size.0, o.size.1, o.fps, kbps, &o.display_mode, o.reverse_scroll, o.hdr);
    quality::adv_flags(&mut flags, &cfg);
    let mut c = command(&stream_args(addr, flags));
    if let Some(vk) = o.alt_tab_vk {
        c.env("SOLINEAR_ALT_TAB", format!("{vk:#x}")); // patch 0006
    }
    if !patched() {
        return Ok((c.spawn()?, None));
    }
    // Windows: stderr stays as is, so Moonlight keeps writing its own log file. The Mac's Moonlight logs only to
    // stderr: keep the last stream's in Solinear's folder, for when a stream fails.
    if MAC {
        if let Ok(f) = std::fs::File::create(store::data_dir().join("moonlight-stream.log")) {
            c.stderr(f);
        }
    }
    let mut child = c.env("SOLINEAR_CONTROL", "1").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let stdin = child.stdin.take().expect("piped");
    let out = child.stdout.take().expect("piped");
    let connected = Arc::new((Mutex::new(false), Condvar::new()));
    let up = connected.clone();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            if line == "connected" {
                *up.0.lock().unwrap() = true;
                up.1.notify_all();
            }
            on_line(&line);
        }
    });
    Ok((child, Some(Ctl { stdin, connected })))
}

/// True once the stream started by now (`since`) shows video, per Moonlight's log in our folder.
pub fn wait_until_streaming(since: std::time::SystemTime, timeout: Duration) -> bool {
    let Some(dir) = cwd().filter(|_| !MAC) else {
        std::thread::sleep(Duration::from_secs(8)); // shortcut: Mac's Moonlight logs elsewhere; a fixed wait for now
        return true;
    };
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        let logs = std::fs::read_dir(&dir).into_iter().flatten().flatten().filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("Moonlight-") && n.ends_with(".log")
                && e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t >= since)
        });
        for e in logs {
            if std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains("Received first video packet")) {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

/// Automatic retries of a stream that dropped.
pub const RECONNECTS: u32 = 3;

/// Wait before retry number `tries + 1`. Only a stream that printed an `error ...` line (connection lost, a failed
/// stage) is retried: moonlight-qt exits 0 either way, and prints no error line when the user quits (window close,
/// Esc combo, toolbar) or the host ends the session gracefully.
pub fn reconnect_delay(errored: bool, tries: u32) -> Option<Duration> {
    if !errored {
        return None;
    }
    [2, 5, 10].get(tries as usize).map(|s| Duration::from_secs(*s))
}

/// The connection line on a device card: "Direct · 14 ms", "Relayed through Hong Kong · 180 ms".
pub fn path_text(direct: bool, relay_name: Option<&str>, ms: Option<f64>) -> String {
    let mut s = match (direct, relay_name) {
        (true, _) => "Direct".to_string(),
        (false, Some(r)) if !r.is_empty() => format!("Relayed through {r}"),
        _ => "Relayed".to_string(),
    };
    if let Some(m) = ms {
        s += &format!(" · {} ms", m.round());
    }
    s
}

/// What the stream is doing, in words, for a patched Moonlight's "stage <name>" line (moonlight-common-c's names).
pub fn stage_text(stage: &str) -> &'static str {
    match stage {
        "launching" => "Starting the desktop on the PC",
        "RTSP handshake" => "Agreeing on the stream",
        s if s.starts_with("video") => "Starting video",
        s if s.starts_with("audio") => "Starting audio",
        s if s.starts_with("input") => "Setting up keyboard and mouse",
        s if s.starts_with("control") => "Opening the control channel",
        _ => "Connecting",
    }
}

/// "f1".."f12" -> 0..11
fn f_index(key: &str) -> Option<usize> {
    let n: usize = key.strip_prefix('f')?.parse().ok()?;
    (1..=12).contains(&n).then(|| n - 1)
}

/// Moonlight's visible window.
#[cfg(windows)]
fn stream_window(pid: u32) -> Option<windows::Win32::Foundation::HWND> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe extern "system" fn find(h: HWND, data: LPARAM) -> BOOL {
        let d = &mut *(data.0 as *mut (u32, Option<HWND>));
        let mut owner = 0;
        GetWindowThreadProcessId(h, Some(&mut owner));
        if owner == d.0 && IsWindowVisible(h).as_bool() {
            d.1 = Some(h);
            return false.into();
        }
        true.into()
    }
    let mut found = (pid, None);
    unsafe { let _ = EnumWindows(Some(find), LPARAM(&mut found as *mut _ as isize)); }
    found.1
}

/// Where the stream shows: [x, y, w, h] on the desktop, in physical pixels on Windows (the client area), in
/// points on the Mac (the whole window). For the floating toolbar, which stays inside it.
#[cfg(windows)]
pub fn window_rect(pid: u32) -> Option<[f64; 4]> {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let h = stream_window(pid)?;
    let (mut r, mut p) = (RECT::default(), POINT::default());
    unsafe {
        GetClientRect(h, &mut r).ok()?;
        ClientToScreen(h, &mut p).ok().ok()?;
    }
    (r.right > 0 && r.bottom > 0).then(|| [p.x as f64, p.y as f64, r.right as f64, r.bottom as f64])
}

#[cfg(target_os = "macos")]
pub fn window_rect(pid: u32) -> Option<[f64; 4]> {
    use std::ffi::c_void;
    type Ref = *const c_void;
    #[repr(C)]
    struct Rect { x: f64, y: f64, w: f64, h: f64 }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> Ref;
        fn CGRectMakeWithDictionaryRepresentation(dict: Ref, rect: *mut Rect) -> bool;
        static kCGWindowOwnerPID: Ref;
        static kCGWindowLayer: Ref;
        static kCGWindowBounds: Ref;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFArrayGetCount(a: Ref) -> isize;
        fn CFArrayGetValueAtIndex(a: Ref, i: isize) -> Ref;
        fn CFDictionaryGetValue(d: Ref, key: Ref) -> Ref;
        fn CFNumberGetValue(n: Ref, kind: isize, out: *mut c_void) -> bool;
        fn CFRelease(r: Ref);
    }
    unsafe {
        let list = CGWindowListCopyWindowInfo(1 | 16, 0); // on screen only, no desktop elements
        if list.is_null() {
            return None;
        }
        let mut found = None;
        for i in 0..CFArrayGetCount(list) {
            let d = CFArrayGetValueAtIndex(list, i);
            let num = |key: Ref| {
                let v = CFDictionaryGetValue(d, key);
                let mut n: i64 = 0;
                (!v.is_null() && CFNumberGetValue(v, 4 /* SInt64 */, &mut n as *mut i64 as *mut c_void)).then_some(n)
            };
            if num(kCGWindowOwnerPID) != Some(pid as i64) || num(kCGWindowLayer) != Some(0) {
                continue;
            }
            let b = CFDictionaryGetValue(d, kCGWindowBounds);
            let mut r = Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 };
            if !b.is_null() && CGRectMakeWithDictionaryRepresentation(b, &mut r) && r.w > 100.0 {
                found = Some([r.x, r.y, r.w, r.h]);
                break;
            }
        }
        CFRelease(list);
        found
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn window_rect(_pid: u32) -> Option<[f64; 4]> {
    None
}

/// Focus the stream window and press MOD+key, as if typed. Moonlight handles X/M/S/Q itself; the host's server
/// switches the captured screen on F1..F12.
#[cfg(windows)]
pub fn send_combo(pid: u32, key: &str) -> Result<(), String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    let scan = match (key, f_index(key)) {
        ("x", _) => 0x2D, ("m", _) => 0x32, ("s", _) => 0x1F, ("q", _) => 0x10,
        (_, Some(n)) => [0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58][n], // F1..F12
        _ => return Err("unknown key".into()),
    };
    unsafe {
        // no stream window (yet): don't press the combo into whatever app is in front
        let h = stream_window(pid).ok_or("The stream window isn't open.")?;
        // Windows refuses focus changes from background programs; sharing the front window's input queue lets us
        let front = GetForegroundWindow();
        let was_front = front == h;
        let front_thread = GetWindowThreadProcessId(front, None);
        let me = windows::Win32::System::Threading::GetCurrentThreadId();
        let attached = front_thread != me && windows::Win32::System::Threading::AttachThreadInput(me, front_thread, true).as_bool();
        let _ = SetForegroundWindow(h);
        let _ = BringWindowToTop(h);
        if attached {
            let _ = windows::Win32::System::Threading::AttachThreadInput(me, front_thread, false);
        }
        // a stream window that just got focus back re-grabs the keyboard first; keys before that are dropped
        std::thread::sleep(Duration::from_millis(if was_front { 50 } else { 400 }));
        if GetForegroundWindow() != h {
            return Err("Couldn't bring the stream window to the front.".into());
        }
    }
    std::thread::sleep(Duration::from_millis(50));
    let mods = [0x1D, 0x38, 0x2A]; // Ctrl, Alt, Shift scancodes, which SDL/Moonlight read
    let seq: Vec<(u16, bool)> = mods.iter().map(|m| (*m, false)).chain([(scan, false), (scan, true)])
        .chain(mods.iter().rev().map(|m| (*m, true))).collect();
    let inputs: Vec<INPUT> = seq.iter().map(|(sc, up)| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT {
            wScan: *sc, dwFlags: KEYEVENTF_SCANCODE | if *up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
            ..Default::default() } },
    }).collect();
    if unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) } as usize == inputs.len() { Ok(()) } else { Err("input blocked".into()) }
}

#[cfg(not(windows))]
pub fn send_combo(_pid: u32, key: &str) -> Result<(), String> {
    // needs Accessibility permission for the app running Solinear
    let code = match (key, f_index(key)) {
        ("x", _) => 7, ("m", _) => 46, ("s", _) => 1, ("q", _) => 12,
        (_, Some(n)) => [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111][n], // F1..F12
        _ => return Err("unknown key".into()),
    };
    Command::new("osascript").args(["-e", "tell application \"Moonlight\" to activate", "-e",
        &format!("tell application \"System Events\" to key code {code} using {{control down, option down, shift down}}")])
        .output().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f_keys() {
        assert_eq!((f_index("f1"), f_index("f12"), f_index("f13"), f_index("f0"), f_index("x")), (Some(0), Some(11), None, None, None));
    }

    #[test]
    fn moonlight_keeps_only_given_addresses() {
        let ini = "[General]\nmdns=true\nwidth=1920\n[hosts]\n1\\hostname=Ren\n1\\localaddress=100.1.2.3\n1\\remoteaddress=49.2.3.4\n1\\manualaddress=::1\n";
        assert_eq!(only_given_addresses(ini),
                   "[General]\nmdns=false\nwidth=1920\n[hosts]\n1\\hostname=Ren\n1\\localaddress=\n1\\remoteaddress=\n1\\manualaddress=::1\n");
        assert_eq!(only_given_addresses(""), "[General]\nmdns=false\n");
        assert_eq!(only_given_addresses("[General]\nx=1"), "[General]\nmdns=false\nx=1\n");
    }

    #[test]
    fn toolbar_keys_as_control_commands() {
        assert_eq!(ctl_command("x").as_deref(), Some("combo fullscreen"));
        assert_eq!(ctl_command("q").as_deref(), Some("quit"));
        assert_eq!(ctl_command("f2").as_deref(), Some("screen 2"));
        assert_eq!(ctl_command("f13"), None);
        assert_eq!(ctl_command("nope"), None);
    }

    #[test]
    fn alt_tab_becomes_cmd_tab_only_from_a_pc_to_a_mac() {
        if MAC {
            return;
        }
        assert_eq!(alt_tab_vk("mac", true), Some(0xA2)); // Ctrl, which the host turns into Cmd
        assert_eq!(alt_tab_vk("mac", false), Some(0x5B)); // Win = Cmd on a Mac
        assert_eq!(alt_tab_vk("windows", true), None);
    }

    #[test]
    fn only_an_error_line_gets_retried_three_times() {
        assert_eq!(reconnect_delay(false, 0), None); // user quit
        assert_eq!(reconnect_delay(true, 0), Some(Duration::from_secs(2)));
        assert_eq!(reconnect_delay(true, 2), Some(Duration::from_secs(10)));
        assert_eq!(reconnect_delay(true, RECONNECTS), None);
    }

    #[test]
    fn connection_line() {
        assert_eq!(path_text(true, None, Some(14.0)), "Direct · 14 ms");
        assert_eq!(path_text(false, Some("Hong Kong"), Some(180.0)), "Relayed through Hong Kong · 180 ms");
        assert_eq!(path_text(false, None, None), "Relayed");
    }

    #[test]
    fn tailnet_names() {
        assert_eq!(tailnet_name("REN"), "ren");
        assert_eq!(tailnet_name("Ren's PC"), "ren-s-pc");
    }

    #[test]
    fn argv() {
        assert_eq!(list_args("100.1.2.3"), ["list", "100.1.2.3:57989"]);
        assert_eq!(list_args("::1"), ["list", "[::1]:57989"]); // the helper's local forwarder
        assert_eq!(pair_args("100.1.2.3", "0420"), ["pair", "100.1.2.3:57989", "--pin", "0420"]);
        assert_eq!(stage_text("video stream establishment"), "Starting video");
        assert_eq!(stage_text("name resolution"), "Connecting");
        let s = stream_args("100.1.2.3", quality::flags(1920, 1080, 60, 20000, "borderless", false, false));
        assert_eq!(&s[..4], ["stream", "100.1.2.3:57989", "Desktop", "--resolution"]);
        assert!(s.contains(&"--absolute-mouse".to_string()));
    }

    #[test]
    fn opts_follow_host_screen_shape() {
        let host = Screen { id: "x".into(), name: "x".into(), w: 1000, h: 1000, primary: true, x: 0, y: 0, hz: 0 };
        let o = default_opts(&Cfg::new(), Some(&host));
        assert!(o.size.0 == o.size.1 && o.size.0 <= 1000);
        assert_eq!((o.quality.as_str(), o.display_mode.as_str()), ("auto", DEFAULT_DISPLAY_MODE));
        assert_eq!(DEFAULT_DISPLAY_MODE, if MAC { "windowed" } else { "borderless" });
    }
}
