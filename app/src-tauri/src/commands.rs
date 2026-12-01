//! The Tauri commands (see CONTRACT.md) and the app state they share. Everything network-dependent goes
//! through `net::Net`.
use crate::admin;
use crate::approve::{Approvals, Approver};
use crate::autostart;
use crate::clipboard;
use crate::files;
use crate::control;
use crate::agent::{self, Agent, Hooks};
use crate::apollo;
use crate::guests::{self, Guest, Perms};
use crate::moonlight::{self, Opts};
use crate::net::{Net, Status};
use crate::screens::{self, Screen};
use crate::store::{self, Cfg, MAC};
use crate::quality;
use serde_json::{json, Value};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::Emitter;

struct Session {
    id: u64,
    ip: String,
    /// Where Moonlight connects (the helper's local forwarder to `ip`).
    addr: String,
    name: String,
    os: String,
    screens: Vec<Screen>,
    current_screen: String,
    opts: Opts,
    child: Child,
    /// Patched Moonlight's control channel; None for the Mac's stock Moonlight.app.
    ctl: Option<moonlight::Ctl>,
    /// what a starting stream is doing (patched Moonlight's stage lines); None once video flows
    stage: Option<String>,
    /// gaming mode (captured mouse), as the patched Moonlight reports it
    gaming: bool,
    /// moonlight printed an `error` line: the stream is retried when it ends (moonlight::reconnect_delay)
    errored: bool,
    tries: u32,
    /// a PC shared into this account by someone else: no power actions, no screen switching
    shared: bool,
}

pub struct App {
    cfg: Mutex<Cfg>,
    net: Arc<dyn Net>,
    server: Arc<apollo::Server>,
    agent: Mutex<Option<agent::Running>>,
    session: Mutex<Option<Session>>,
    /// The toolbar process, and the loopback endpoint (port, token) it talks to.
    overlay: Mutex<Option<Child>>,
    ctl: OnceLock<(u16, String)>,
    next_id: AtomicU64,
    pub handle: OnceLock<tauri::AppHandle>,
    /// The tray menu's switches (tray.rs), kept in step with the window.
    pub tray: OnceLock<crate::tray::Switches>,
    /// files other devices are sending here (files.rs)
    receiver: files::Receiver,
    /// who is streaming this host, and what its client asked for (presence.rs)
    pub presence: crate::presence::Presence,
    /// "Ask my phone first" (approve.rs); changed only by the commands below
    approvals: Arc<Approvals>,
    /// guests waiting to be let in, and who is admitted (guests.rs)
    gate: guests::Gate,
}

/// Tailnet name prefix of a Solinear Waker (waker/), the ESP32 that sends Wake-on-LAN at home.
pub const WAKER: &str = "solinear-waker";

type R = Result<Value, String>;

fn err(e: impl ToString) -> String {
    e.to_string()
}

fn open_url(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    let _ = if MAC {
        Command::new("open").arg(url).spawn()
    } else {
        store::quiet(Command::new("rundll32").args(["url.dll,FileProtocolHandler", url])).spawn()
    };
}

fn size_text((w, h): (u32, u32)) -> String {
    format!("{w}x{h}")
}

fn parse_size(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// What the host agent does on this PC, on the owner's request.
struct HostHooks {
    app: Arc<App>,
    name: String,
    /// when the "an AI agent is using this computer" notice last showed
    ai_noticed: Mutex<Option<std::time::Instant>>,
}

impl HostHooks {
    /// Run a config change on a copy so the server restart doesn't happen under the config lock.
    fn reconfigure(&self, f: impl FnOnce(&mut Cfg) -> std::io::Result<bool>) -> bool {
        let mut cfg = self.app.cfg.lock().unwrap().clone();
        let Ok(changed) = f(&mut cfg) else { return false };
        if changed {
            let _ = store::save(&cfg);
            *self.app.cfg.lock().unwrap() = cfg;
            let _ = self.app.server.restart();
        }
        changed
    }
}

impl Hooks for HostHooks {
    fn info(&self) -> Value {
        let mut v = json!({"name": self.name, "solinear": 1, "os": if MAC { "mac" } else { "windows" }, "screens": screens::list(),
               "ai_control": self.ai_allowed().0, "share": 1, "input": 1, "macs": apollo::macs(), "sleep": 1, "session": 1,
               "build": crate::updater::current(), "update": 1, "approve": self.app.approvals.ask() as u8});
        if self.agent_allowed() {
            v["agents"] = crate::acp::detect().iter().map(|a| json!({"id": a.id, "label": a.label})).collect();
        }
        v
    }
    fn agent_allowed(&self) -> bool {
        self.app.cfg_bool("agent_mode", false)
    }
    fn agent(&self, op: &str, body: &Value, peer: &str) -> (u16, Value) {
        let exe = std::env::current_exe().unwrap_or_default();
        let mcp = crate::acp::conn::Spawn { program: exe, args: vec!["mcp".into(), "--self".into()], env: vec![] };
        let (code, v) = crate::acp::task::global().call(op, body, &crate::acp::detect(), mcp, peer);
        if op == "start" && code == 200 {
            let who = body["device"].as_str().filter(|d| !d.is_empty()).unwrap_or(peer);
            self.app.toast(&format!("Now running a task for {who} (Settings → Agent mode)."));
            crate::presence::popup(&self.app, &format!("Now running a task for {who}"));
        }
        (code, v)
    }
    fn submit(&self, pin: &str, name: &str, ip: &str) -> bool {
        apollo::submit_pin(&self.app.cfg.lock().unwrap().clone(), pin, name, ip)
    }
    fn paired(&self, name: &str) {
        self.app.emit("toast", format!("New device paired: {name}"));
    }
    fn guest(&self, login: &str) -> Option<Guest> {
        guests::live(&guests::list(&self.app.cfg.lock().unwrap()), login, guests::now())
    }
    fn guest_admitted(&self, g: &Guest) -> bool {
        self.app.gate.admit_until(&g.login, guests::now()) > 0
    }
    fn guest_ask(&self, g: &Guest, device: &str) -> bool {
        let now = guests::now();
        let until = (now + guests::ADMIT_SECS).min(g.expires.unwrap_or(u64::MAX));
        if !g.ask {
            self.app.gate.admit(&g.login, until);
        } else {
            let app = self.app.clone();
            let (login, dev) = (g.login.clone(), device.to_string());
            let ok = self.app.gate.ask(&g.login, device, guests::ASK_WAIT, now, move |id| app.guest_request(id, &login, &dev));
            self.app.emit("guests-changed", ());
            if !ok {
                return false;
            }
        }
        self.app.push_guests(); // the helper opens the streaming ports for them before they get the answer
        true
    }
    fn guest_session(&self, g: &Guest, client: &str) {
        apollo::grant_all_perms(&self.app.cfg.lock().unwrap().clone()); // their picks, on a certificate that was just paired
        self.app.presence.request_guest(client, &g.login);
    }
    fn guest_cancel(&self) {
        if !MAC && self.app.presence.streaming().is_none() && self.app.server.restart().is_ok() {
            moonlight::wait_for_server("127.0.0.1", Duration::from_secs(20));
        }
    }
    fn cancel(&self, ip: &str) {
        if MAC {
            apollo::cancel_pending(&self.app.cfg.lock().unwrap().clone(), ip);
        } else if self.app.server.restart().is_ok() {
            // Apollo keys pairing sessions by uniqueid, which every Moonlight shares: a half-done one fails all later tries
            moonlight::wait_for_server("127.0.0.1", Duration::from_secs(20));
        }
    }
    fn action(&self, name: &str) -> bool {
        crate::presence::bye(&self.app, name); // the waker learns "asleep" / "off" before the PC goes quiet
        apollo::run_action(name)
    }
    fn update(&self) -> Result<(), String> {
        self.app.update_guard()?;
        if crate::updater::check()["available"].is_null() {
            return Err("Already up to date.".into());
        }
        let app = self.app.clone();
        std::thread::spawn(move || {
            if let Err(e) = app.update_install() {
                app.emit("toast", format!("Update failed: {e}"));
            }
        });
        Ok(())
    }
    fn session(&self, blackout: bool, lock: bool, client: &str) {
        self.app.presence.request(blackout, lock, client);
    }
    // shortcut: a restart drops any other stream running on this host at that moment (rare for one owner)
    fn keys(&self, client_os: &str) -> bool {
        // called before every stream, so a device paired since the last one gets full permissions before it launches
        apollo::wake_display();
        apollo::grant_all_perms(&self.app.cfg.lock().unwrap().clone());
        let mut cfg = self.app.cfg.lock().unwrap().clone();
        let Ok(true) = apollo::set_keys(&apollo::home(), &mut cfg, client_os, MAC) else { return false };
        let _ = store::save(&cfg);
        *self.app.cfg.lock().unwrap() = cfg.clone();
        if apollo::apply_keys_live(&cfg) {
            return false; // patched Apollo took it live: a stream already running keeps going
        }
        let _ = self.app.server.restart(); // older Apollo reads the key map only at startup
        true
    }
    fn screen(&self, id: &str) -> bool {
        self.reconfigure(|c| apollo::set_screen(&apollo::home(), c, id, MAC))
    }
    fn share(&self, op: &str, body: &Value) -> (u16, Value) {
        match op {
            "clip/get" => {
                let text = clipboard::get().filter(|t| t.len() <= clipboard::MAX).unwrap_or_default();
                (200, json!({"text": text}))
            }
            "clip/set" => match body["text"].as_str() {
                Some(t) if t.len() <= clipboard::MAX => (200, json!({"ok": clipboard::set(t)})),
                _ => (400, json!({"error": "bad text"})),
            },
            _ => {
                let inbox = files::inbox(&self.app.cfg.lock().unwrap());
                match self.app.receiver.put(&inbox, body) {
                    Ok(v) => {
                        if let Some(n) = body["batch_done"].as_u64() {
                            let from = body["from"].as_str().unwrap_or("another device");
                            let what = if n == 1 { "a file".to_string() } else { format!("{n} files") };
                            self.app.toast(&format!("Received {what} from {from} → {}", inbox.display()));
                            crate::presence::popup(&self.app, &format!("Received {what} from {from}"));
                        }
                        (200, v)
                    }
                    Err(e) => (400, json!({"error": e})),
                }
            }
        }
    }
    fn ai_allowed(&self) -> (bool, bool) {
        let c = self.app.cfg.lock().unwrap();
        let b = |k| c.get(k).and_then(Value::as_bool).unwrap_or(false);
        (b("ai_control"), b("ai_control") && b("ai_shell"))
    }
    fn input(&self, body: &Value) -> (u16, Value) {
        crate::input::handle(crate::input::global(), body)
    }
    fn asked(&self, summary: &str) {
        self.app.toast(&format!("An AI agent asks to: {summary}. Allow or deny it on your phone or in Solinear's settings."));
    }
    fn ai(&self, op: &str, body: &Value) -> (u16, Value) {
        {
            let mut seen = self.ai_noticed.lock().unwrap();
            if seen.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                *seen = Some(std::time::Instant::now());
                self.app.toast("An AI agent on your other device is using this computer (Settings → AI control).");
            }
        }
        self.app.ai_local(op, body)
    }
}

impl App {
    pub fn new(net: Arc<dyn Net>) -> Arc<App> {
        let cfg = store::load();
        let approver = cfg.get("approver").and_then(|a| Some(Approver { pubkey: a["pubkey"].as_str()?.into(), device: a["device"].as_str()?.into() }));
        let approvals = Arc::new(Approvals::new(cfg.get("approve_ask").and_then(Value::as_bool).unwrap_or(false), approver));
        Arc::new(App {
            cfg: Mutex::new(cfg),
            net,
            server: Arc::default(),
            agent: Mutex::new(None),
            session: Mutex::new(None),
            overlay: Mutex::new(None),
            ctl: OnceLock::new(),
            next_id: AtomicU64::new(1),
            handle: OnceLock::new(),
            tray: OnceLock::new(),
            receiver: files::Receiver::default(),
            presence: Default::default(),
            approvals,
            gate: Default::default(),
        })
    }

    // --- guests (guests.rs) ---
    /// Tell the helper who from other accounts may reach this host now.
    pub fn push_guests(&self) {
        let list = guests::helper_list(&guests::list(&self.cfg.lock().unwrap()), &self.gate, guests::now());
        let _ = self.net.guests(&list);
    }

    /// A guest wants to stream: the dialog on the host, the window up front, a system notification.
    fn guest_request(&self, id: u64, login: &str, device: &str) {
        self.emit("guest-request", json!({"id": id, "login": login, "device": device}));
        let text = format!("{login} wants to stream this {}", if MAC { "Mac" } else { "PC" });
        if let Some(h) = self.handle.get() {
            use tauri_plugin_notification::NotificationExt;
            let _ = h.notification().builder().title("Solinear").body(&text).show(); // not switchable: it needs an answer
            crate::tray::show_window(h);
        }
        self.toast(&text);
    }

    /// The pending requests, the guests and who streams now (for the host page).
    pub fn guests(self: &Arc<Self>) -> R {
        let (list, now) = (guests::list(&self.cfg.lock().unwrap()), guests::now());
        let streaming = self.presence.guest();
        Ok(json!({
            "mac": MAC, // Sunshine has no per-device limits: a Mac guest always has full control
            "guests": list.iter().map(|g| {
                let mut v = g.to_json();
                v["admitted"] = (self.gate.admit_until(&g.login, now) > 0).into();
                v["streaming"] = streaming.as_ref().is_some_and(|(l, _)| *l == g.login).into();
                v
            }).collect::<Vec<_>>(),
            "pending": self.gate.pending().into_iter().map(|(id, login, device)| json!({"id": id, "login": login, "device": device})).collect::<Vec<_>>(),
            "streaming": streaming.map(|(login, client)| json!({"login": login, "client": client})),
        }))
    }

    fn save_guests(&self, list: &[Guest]) {
        self.save_cfg(|c| {
            c.insert("guests".into(), Value::Array(list.iter().map(Guest::to_json).collect()));
        });
        self.push_guests();
        self.emit("guests-changed", ());
    }

    /// Add (or change) a guest. `expires_in`: seconds from now, None = no limit.
    pub fn guest_add(self: &Arc<Self>, login: String, name: String, input: bool, clipboard: bool, files: bool,
                     expires_in: Option<u64>, ask: bool) -> R {
        let login = login.trim().to_lowercase();
        if login.len() < 3 || login.len() > 120 || login.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("Type the guest's Tailscale login (usually their email address).".into());
        }
        if self.net.status().ok().and_then(|s| s.login).is_some_and(|me| me.eq_ignore_ascii_case(&login)) {
            return Err("That is your own account: your devices need no guest access.".into());
        }
        let perms = if MAC { Perms::FULL } else { Perms { input, clipboard, files } };
        let name = name.trim().chars().take(64).collect::<String>();
        let g = Guest { name: if name.is_empty() { login.clone() } else { name }, login: login.clone(), perms,
                        expires: expires_in.filter(|s| *s > 0).map(|s| guests::now() + s), ask };
        let mut list = guests::list(&self.cfg.lock().unwrap());
        list.retain(|x| x.login != login);
        list.push(g);
        self.save_guests(&list);
        self.guests()
    }

    /// Remove a guest: out of the helper's list, their stream ended, their certificate forgotten.
    pub fn guest_remove(self: &Arc<Self>, login: String) -> R {
        let login = login.to_lowercase();
        let mut list = guests::list(&self.cfg.lock().unwrap());
        list.retain(|x| x.login != login);
        self.gate.forget(&login);
        self.save_guests(&list);
        self.end_guests(Some(login), true);
        self.guests()
    }

    /// The host's answer to a pending "wants to stream this PC".
    pub fn guest_answer(self: &Arc<Self>, id: u64, allow: bool) -> R {
        let now = guests::now();
        let list = guests::list(&self.cfg.lock().unwrap());
        let until = |login: &str| (now + guests::ADMIT_SECS).min(guests::live(&list, login, now).and_then(|g| g.expires).unwrap_or(u64::MAX));
        let login = self.gate.pending().into_iter().find(|p| p.0 == id).map(|p| p.1);
        self.gate.answer(id, allow, login.as_deref().map_or(now, until));
        self.emit("guests-changed", ());
        self.guests()
    }

    /// End the guest stream that is running now (they ask again to come back).
    pub fn guest_end(self: &Arc<Self>) -> R {
        if let Some((login, _)) = self.presence.guest() {
            self.gate.forget(&login);
            self.push_guests();
            self.end_guests(Some(login), false);
        }
        self.guests()
    }

    fn end_guests(&self, only: Option<String>, unpair: bool) {
        if !self.is_host() {
            return;
        }
        let cfg = self.cfg.lock().unwrap().clone();
        std::thread::spawn(move || apollo::end_guests(&cfg, only.as_deref(), unpair));
    }

    /// A stream ended: guests must ask again, and the host page drops its End button.
    pub fn guest_stream_ended(&self) {
        self.gate.revoke_all();
        self.push_guests();
        self.emit("guest-stream", Value::Null);
    }

    /// Every couple of seconds while hosting: guests whose time is up are removed and disconnected.
    pub fn guests_tick(&self) {
        let now = guests::now();
        let list = guests::list(&self.cfg.lock().unwrap());
        let (gone, keep): (Vec<Guest>, Vec<Guest>) = list.into_iter().partition(|g| g.expired(now));
        if gone.is_empty() {
            return;
        }
        for g in &gone {
            self.gate.forget(&g.login);
            self.end_guests(Some(g.login.clone()), true);
        }
        self.save_guests(&keep);
    }

    pub fn cfg_bool(&self, key: &str, default: bool) -> bool {
        self.cfg.lock().unwrap().get(key).and_then(Value::as_bool).unwrap_or(default)
    }

    pub fn net_ref(&self) -> Arc<dyn Net> {
        self.net.clone()
    }

    pub fn toast(&self, msg: &str) {
        self.emit("toast", msg.to_string());
    }

    pub fn is_host(&self) -> bool {
        self.cfg.lock().unwrap().get("host").and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn emit(&self, event: &str, payload: impl serde::Serialize + Clone) {
        if let Some(h) = self.handle.get() {
            let _ = h.emit(event, payload);
        }
    }

    pub fn shutdown(&self) {
        if let Some(mut s) = self.session.lock().unwrap().take() {
            let _ = s.child.kill();
        }
        if let Some(mut o) = self.overlay.lock().unwrap().take() {
            let _ = o.kill();
        }
        self.server.stop();
        self.net.stop();
    }

    /// Loopback endpoint the toolbar process forwards its commands to (see overlay.rs). Started on first use.
    fn ctl_start(self: &Arc<Self>) -> (u16, String) {
        self.ctl.get_or_init(|| {
            // not in the streaming server's port range (a free port there would be taken from it)
            let server = (0..20).find_map(|_| tiny_http::Server::http("127.0.0.1:0").ok()
                .filter(|s| !(apollo::AGENT_PORT..=58010).contains(&s.server_addr().to_ip().map_or(0, |a| a.port())))).expect("no free port");
            let port = server.server_addr().to_ip().map_or(0, |a| a.port());
            let token = uuid::Uuid::new_v4().simple().to_string();
            let (app, tok) = (self.clone(), token.clone());
            std::thread::spawn(move || {
                for mut req in server.incoming_requests() {
                    let (app, tok) = (app.clone(), tok.clone());
                    std::thread::spawn(move || {
                        let mut body = String::new();
                        let _ = std::io::Read::read_to_string(&mut std::io::Read::take(req.as_reader(), agent::MAX_BODY as u64), &mut body);
                        let authed = req.headers().iter().any(|h| h.field.equiv("X-Token") && h.value.as_str() == tok);
                        let (code, v) = if !authed {
                            (403, json!({"error": "bad token"}))
                        } else {
                            let args = serde_json::from_str(&body).unwrap_or(Value::Null);
                            match app.toolbar_call(req.url().trim_start_matches('/'), &args) {
                                Ok(v) => (200, v),
                                Err(e) => (400, json!({"error": e})),
                            }
                        };
                        let h = tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
                        let _ = req.respond(tiny_http::Response::from_string(v.to_string()).with_status_code(code).with_header(h));
                    });
                }
            });
            (port, token)
        }).clone()
    }

    /// What a patched Moonlight reports about stream `id` (moonlight-patches/README.md).
    fn line_handler(self: &Arc<Self>, id: u64) -> moonlight::OnLine {
        let app = self.clone();
        Arc::new(move |line: &str| app.on_stream_line(id, line))
    }

    fn on_stream_line(self: &Arc<Self>, id: u64, line: &str) {
        if let Some(e) = line.strip_prefix("error ") {
            if let Some(s) = self.session.lock().unwrap().as_mut().filter(|s| s.id == id) {
                s.errored = true;
            }
            return self.toast(&format!("Stream error: {e}")); // Moonlight's own message, otherwise never seen
        }
        if line == "toolbar more" {
            return self.spawn_overlay(true); // the full menu (quality, resolution, host actions)
        }
        let mut g = self.session.lock().unwrap();
        let Some(s) = g.as_mut().filter(|s| s.id == id) else { return };
        if let Some(stage) = line.strip_prefix("stage ") {
            let text = moonlight::stage_text(stage);
            s.stage = Some(if s.tries > 0 { format!("Reconnecting ({}/{}) · {text}", s.tries, moonlight::RECONNECTS) } else { text.into() });
            drop(g);
            return self.emit("session-changed", ());
        }
        if line == "streaming" {
            s.stage = None;
            s.tries = 0;
            drop(g);
            return self.emit("session-changed", ());
        }
        if let Some(on) = line.strip_prefix("game ").or_else(|| line.strip_prefix("toolbar game ")) {
            let was = std::mem::replace(&mut s.gaming, on == "on"); // the floating toolbar picks it up from toolbar_info
            if s.os == "mac" && was != s.gaming {
                // a captured pointer in a corner fires the Mac's hot corners: off for gaming mode only
                let (app, ip, act) = (self.clone(), s.ip.clone(), if s.gaming { "hotcorners-off" } else { "hotcorners-on" });
                std::thread::spawn(move || { let _ = moonlight::agent_post(&*app.net, &ip, "/action", json!({"action": act})); });
            }
            return;
        }
        // Windows: the floating toolbar window (draggable, see-through). Mac: Moonlight's in-stream one, as nothing
        // else can draw over a full-screen or maximized Moonlight there.
        if line == "connected" && MAC {
            let cur = s.screens.iter().position(|x| x.id == s.current_screen).map_or(1, |n| n + 1);
            let cmd = format!("toolbar {} {cur}", s.screens.len().min(12));
            let _ = s.ctl.as_mut().map(|c| c.send(&cmd));
        } else if let Some(n) = line.strip_prefix("toolbar screen ").and_then(|n| n.parse::<usize>().ok()) {
            if let Some(x) = n.checked_sub(1).and_then(|i| s.screens.get(i)) {
                s.current_screen = x.id.clone(); // switched from the in-stream toolbar
            }
        }
    }

    fn spawn_overlay(self: &Arc<Self>, menu_only: bool) {
        let (port, token) = self.ctl_start();
        let Ok(exe) = std::env::current_exe() else { return };
        let mut slot = self.overlay.lock().unwrap();
        if let Some(mut old) = slot.take() {
            let _ = old.kill(); // a new stream: the toolbar must show the new session
        }
        let mut c = Command::new(exe);
        c.arg("--overlay").env(crate::overlay::ENV, format!("{port}:{token}"));
        if menu_only {
            c.env(crate::overlay::MENU_ENV, "1");
        }
        *slot = c.spawn().ok();
    }

    /// One AI op on this computer (control.rs), for the agent endpoint (other devices) and Agent mode's own MCP.
    pub fn ai_local(&self, op: &str, body: &Value) -> (u16, Value) {
        let out = self.cfg.lock().unwrap().get("output_name").and_then(Value::as_str).map(String::from);
        let screen = control::target(out.as_deref());
        let res = match op {
            "screenshot" => control::screenshot(&screen).inspect(|_| {
                // Agent mode: a small copy of what the agent sees goes to the phone's chat
                if crate::acp::task::global().running() {
                    if let Some((data, w, h)) = control::thumb(&screen) {
                        crate::acp::task::global().screenshot("image/png", &data, w, h);
                    }
                }
            }),
            "zoom" => control::zoom(&screen, body),
            "ui/tree" => control::ui_tree(body, &screen),
            "ui/find" => control::ui_find(body, &screen),
            "ui/click" => control::ui_click(body, &screen, None),
            "ui/type" => body["text"].as_str().ok_or("text missing".to_string()).and_then(|t| control::ui_click(body, &screen, Some(t))),
            "job/start" => control::job_start(body["command"].as_str().unwrap_or(""), body["timeout_s"].as_u64().unwrap_or(600)),
            "job/poll" => Ok(control::job_poll(body["id"].as_str().unwrap_or(""))),
            "act" => control::compile(body["actions"].as_array().map_or(&[][..], |v| v), &screen)
                .and_then(|ev| control::act(&ev)).map(|_| json!({"ok": true})),
            _ => {
                let secs = body["timeout_sec"].as_u64().unwrap_or(20).clamp(1, 25); // under the helper's 30 s
                match body["command"].as_str() {
                    Some(cmd) if !cmd.trim().is_empty() => Ok(control::run(cmd, Duration::from_secs(secs))),
                    _ => Err("command missing".into()),
                }
            }
        };
        match res {
            Ok(v) => (200, v),
            Err(e) => (400, json!({"error": e})),
        }
    }

    /// The toolbar's commands (CONTRACT.md), by name, as forwarded from the toolbar process.
    pub fn toolbar_call(self: &Arc<Self>, name: &str, a: &Value) -> R {
        let s = |k: &str| a[k].as_str().map(String::from).ok_or(format!("missing {k}"));
        match name {
            "toolbar_info" => self.toolbar_info(),
            "toolbar_combo" => self.toolbar_combo(s("key")?),
            "toolbar_switch_screen" => self.toolbar_switch_screen(s("id")?),
            "toolbar_reconnect" => self.toolbar_reconnect(s("quality").ok(), s("size").ok(), a["fps"].as_u64().map(|n| n as u32),
                                                          a["hdr"].as_bool(), s("display_mode").ok(), a["reverse_scroll"].as_bool()),
            "toolbar_action" => self.toolbar_action(s("name")?),
            "toolbar_end" => self.toolbar_end(),
            "toolbar_drag_end" => self.toolbar_drag_end(a["x"].as_f64().ok_or("missing x")?, a["y"].as_f64().ok_or("missing y")?),
            "toolbar_pos" => Ok(self.cfg.lock().unwrap().get("toolbar_pos").cloned().unwrap_or(Value::Null)),
            "toolbar_send" => {
                let (ip, name) = self.session.lock().unwrap().as_ref().map(|s| (s.ip.clone(), s.name.clone())).ok_or("No stream.")?;
                let (app, folder) = (self.clone(), a["folder"] == true);
                std::thread::spawn(move || app.pick_and_send(ip, name, folder)); // the menu closes; the picker stays
                Ok(json!({"ok": true}))
            }
            "ai_hosts" => self.ai_hosts(),
            "ai_call" => self.ai_call(&s("ip")?, &s("op")?, &a["body"]),
            "approve_status" => self.approve_status(&s("ip")?, &s("id")?),
            _ => Err("unknown command".into()),
        }
    }

    /// Tell local helpers (`solinear mcp`, run by an AI agent here) where the control endpoint is. The file sits in
    /// this user's own app-data folder; the endpoint is loopback only and needs the token in it.
    pub fn publish_control(self: &Arc<Self>) {
        let (port, token) = self.ctl_start();
        let _ = std::fs::create_dir_all(store::data_dir());
        let _ = std::fs::write(store::data_dir().join("control.json"), json!({"port": port, "token": token}).to_string());
    }

    /// Hosts an AI agent here knows of (mcp.rs), whether each is online and allows it; the AI lists the rest as skipped.
    fn ai_hosts(self: &Arc<Self>) -> R {
        let all = self.hosts()?;
        Ok(Value::Array(all.as_array().into_iter().flatten().map(|h| json!({
            "name": h["name"], "ip": h["ip"], "os": h["os"], "online": h["online"] == true, "ai_control": h["ai_control"].as_bool().unwrap_or(false),
        })).collect()))
    }

    /// One AI request to a host's agent (control.rs there).
    fn ai_call(self: &Arc<Self>, ip: &str, op: &str, body: &Value) -> R {
        if !agent::AI_OPS.contains(&op) {
            return Err("unknown op".into());
        }
        let mut body = if body.is_object() { body.clone() } else { json!({}) };
        body["from"] = self.net.status().ok().and_then(|m| m.name).unwrap_or_default().into(); // shown on the phone
        if ip == "self" {
            // Agent mode's own MCP (`mcp --self`): this computer, no network. Needs Agent mode; commands also need AI control + commands.
            let (control, shell) = (self.cfg_bool("ai_control", false), self.cfg_bool("ai_control", false) && self.cfg_bool("ai_shell", false));
            if !self.cfg_bool("agent_mode", false) {
                return Err("Agent mode is off on this computer.".into());
            }
            if agent::SHELL_OPS.contains(&op) && !shell {
                return Err(if control { "Commands are off on this computer (Settings → AI control)." } else { "Commands are off on this computer (Settings → AI control → run commands)." }.into());
            }
            // same phone-approval gate as the agent endpoint: 202-style {pending} that mcp.rs polls (approve_status "self")
            return match self.approvals.gate(op, &body, Instant::now()) {
                Ok(None) => match self.ai_local(op, &body) {
                    (200, v) => Ok(v),
                    (_, v) => Err(v["error"].as_str().unwrap_or("failed").to_string()),
                },
                Ok(Some((id, summary))) => {
                    self.toast(&format!("An AI agent asks to: {summary}. Allow or deny it on your phone or in Solinear's settings."));
                    Ok(json!({"pending": id}))
                }
                Err(()) => Err("Waiting for approval: no clicks or typing until it is answered (or too many requests are waiting).".into()),
            };
        }
        match self.net.agent("POST", ip, &format!("/ai/{op}"), Some(body), Duration::from_secs(40))? {
            (200 | 202, v) => Ok(v), // 202 {pending}: waiting for the owner's phone (mcp.rs polls approve_status)
            (404, _) => Err("That device's Solinear is too old for AI control: update it.".into()),
            (code, v) => Err(v["error"].as_str().map_or(format!("error {code}"), String::from)),
        }
    }

    /// Where a request waiting for approval stands, asked by the AI that made it (mcp.rs).
    fn approve_status(self: &Arc<Self>, ip: &str, id: &str) -> R {
        if ip == "self" {
            return Ok(self.approvals.status(id, Instant::now()).1);
        }
        match self.net.agent("POST", ip, "/approve/status", Some(json!({"id": id})), Duration::from_secs(10))? {
            (200, v) => Ok(v),
            (_, v) => Err(v["error"].as_str().unwrap_or("failed").to_string()),
        }
    }

    fn save_cfg(&self, f: impl FnOnce(&mut Cfg)) {
        let mut c = self.cfg.lock().unwrap();
        f(&mut c);
        let _ = store::save(&c);
    }

    // --- hosting ---
    fn start_hosting(self: &Arc<Self>, me: &Status) -> Result<(), String> {
        let mut slot = self.agent.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }
        let (Some(login), Some(ip)) = (me.login.clone(), me.ip.clone()) else { return Err("Not signed in.".into()) };
        let hooks = HostHooks { app: self.clone(), name: me.name.clone().unwrap_or_default(), ai_noticed: Mutex::new(None) };
        let secret = uuid::Uuid::new_v4().simple().to_string();
        let bind = self.net.agent_bind(&ip);
        let agent = Arc::new(Agent { owner: login.clone(), whois: self.net.clone(), hooks: Arc::new(hooks), secret: Some(secret.clone()), approvals: self.approvals.clone() });
        // raises if the port is taken (another copy is hosting); the server isn't started then
        *slot = Some(agent::serve(&bind, agent).map_err(err)?);
        let mut cfg = self.cfg.lock().unwrap().clone(); // self-heal: rewrite config and login before each start
        let up = apollo::setup(&mut cfg).and_then(|_| self.server.start()).map_err(err)
            .and_then(|_| self.net.host(true, &login, &bind, &secret));
        match up {
            Ok(()) => {
                let c = cfg.clone();
                std::thread::spawn(move || {
                    // tidy pairings left from before (duplicates of re-paired devices) once the server is up
                    moonlight::wait_for_server("127.0.0.1", Duration::from_secs(30));
                    apollo::grant_all_perms(&c);
                });
                *self.cfg.lock().unwrap() = cfg;
                self.push_guests();
                let host = me.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(moonlight::hostname);
                crate::presence::watch(self, login, host);
            }
            Err(e) => {
                *slot = None;
                self.server.stop();
                return Err(format!("Couldn't start hosting: {e}"));
            }
        }
        Ok(())
    }

    pub fn state(self: &Arc<Self>) -> R {
        let st = self.net.status();
        let is_host = self.cfg.lock().unwrap().get("host").and_then(Value::as_bool).unwrap_or(false);
        let can_host = apollo::server_exe().is_some_and(|p| p.exists());
        let mut error = st.as_ref().err().cloned();
        if let Ok(me) = &st {
            if me.signed_in && is_host && can_host {
                error = self.start_hosting(me).err(); // host mode waits until we're signed in
            }
        }
        let me = st.ok();
        let missing: Vec<&str> = if moonlight::exe().exists() { vec![] } else { vec!["Moonlight"] };
        let (screen_ok, input_ok) = crate::perms::status();
        Ok(json!({
            "signed_in": me.as_ref().is_some_and(|m| m.signed_in),
            "account": me.as_ref().and_then(|m| m.login.clone()),
            "device_name": me.as_ref().and_then(|m| m.name.clone()),
            "is_host": is_host, "can_host": can_host, "mac": MAC, "missing": missing, "error": error,
            "start_at_login": self.sync_tray(is_host),
            "perms": {"screen": screen_ok, "input": input_ok},
        }))
    }

    /// Keep the tray's switches showing what's true; returns whether Solinear starts at login.
    fn sync_tray(&self, is_host: bool) -> bool {
        let login = autostart::enabled();
        if let Some(t) = self.tray.get() {
            let _ = t.host.set_checked(is_host);
            let _ = t.login.set_checked(login);
        }
        login
    }

    /// A Mac permission ("screen" or "input"): macOS's prompt and its settings page.
    pub fn allow(self: &Arc<Self>, kind: String) -> R {
        crate::perms::request(&kind);
        Ok(json!({"ok": true}))
    }

    pub fn set_autostart(self: &Arc<Self>, enabled: bool) -> R {
        autostart::set(enabled)?;
        self.state()
    }

    pub fn sign_in(self: &Arc<Self>) -> R {
        let url = self.net.login_url()?;
        open_url(&url);
        Ok(json!({"url": url}))
    }

    pub fn switch_account(self: &Arc<Self>) -> R {
        self.net.logout()?;
        *self.agent.lock().unwrap() = None; // the old account's devices must not keep pairing
        self.sign_in()
    }

    pub fn set_hosting(self: &Arc<Self>, enabled: bool) -> R {
        if enabled {
            // a Mac host without both would stream a black screen or ignore clicks and keys
            if cfg!(target_os = "macos") && crate::perms::status() != (true, true) {
                return Err("Allow Screen Recording and Accessibility for Solinear first.".into());
            }
            if !admin::is_admin() {
                self.save_cfg(|c| {
                    c.insert("host".into(), true.into()); // the elevated copy starts hosting by itself
                });
                if admin::relaunch_elevated() {
                    self.shutdown(); // our server must go before the elevated copy starts its own
                    std::process::exit(0);
                } // UAC declined: host without admin
            }
            let me = self.net.status()?;
            let mut cfg = self.cfg.lock().unwrap().clone();
            apollo::setup(&mut cfg).map_err(err)?;
            *self.cfg.lock().unwrap() = cfg;
            self.start_hosting(&me)?;
        } else {
            let _ = self.net.host(false, "", "", "");
            *self.agent.lock().unwrap() = None;
            self.server.remove();
            self.save_cfg(|c| {
                c.insert("host".into(), false.into());
            });
        }
        self.emit("state-changed", ());
        self.state()
    }

    // --- playing ---
    pub fn hosts(self: &Arc<Self>) -> R {
        let all = self.net.peers()?;
        // a host seen before is asked even while Tailscale still calls it offline: after a wake Tailscale can take a
        // minute or more to notice, but the host answers within seconds
        let known = self.cfg.lock().unwrap().get("wake").cloned().unwrap_or_default();
        let peers: Vec<_> = all.iter().filter(|p| !p.name.starts_with(WAKER) && (p.online || known.get(&p.ip).is_some())).collect();
        // shortcut: matched by computer name, so another PC with the same name would be marked too; rare for one owner
        let me = moonlight::tailnet_name(&moonlight::hostname());
        let me = me.as_str(); // &str: copied into each thread below
        let found: Vec<Value> = std::thread::scope(|s| {
            let jobs: Vec<_> = peers.iter().map(|p| s.spawn(move || {
                let mut info = moonlight::agent_info(&*self.net, &p.ip)?;
                info["screens"] = json!(screens::from_info(&info)); // every screen gets an id the UI can pick
                let (direct, ms) = self.net.ping(&p.ip).unwrap_or((false, None));
                let direct = p.direct.unwrap_or(direct); // /status knows the path; ping is for the ms
                info["ip"] = p.ip.clone().into();
                info["online"] = true.into();
                info["direct"] = direct.into();
                info["path"] = moonlight::path_text(direct, p.relay_name.as_deref(), ms.map(|m| m.round())).into();
                info["ms"] = ms.map(|m| m.round()).into();
                if info["name"].is_null() {
                    info["name"] = p.name.clone().into();
                }
                // this PC's own installed Tailscale (our helper is a separate node, e.g. "ren-1")
                info["this_device"] = (p.name == me).into();
                if p.shared {
                    // someone else's PC shared with this account: AI agents and the controller never use it
                    info["shared"] = true.into();
                    info["owner"] = p.owner.clone().into();
                    info["ai_control"] = false.into();
                }
                Some(info)
            })).collect();
            jobs.into_iter().filter_map(|j| j.join().ok().flatten()).collect()
        });
        let mut found = found;
        // remember each host's network cards, so it can be woken once it sleeps (wake below)
        let saved = {
            let mut c = self.cfg.lock().unwrap();
            let mut w = c.get("wake").cloned().unwrap_or(json!({}));
            let before = w.clone();
            for h in found.iter().filter(|h| h["macs"].as_array().is_some_and(|m| !m.is_empty())) {
                w[h["ip"].as_str().unwrap_or_default()] = json!({"name": h["name"], "os": h["os"], "macs": h["macs"]});
            }
            if w != before {
                c.insert("wake".into(), w.clone());
                let _ = store::save(&c);
            }
            w
        };
        let waker = all.iter().any(|p| p.online && p.name.starts_with(WAKER));
        let asleep: Vec<Value> = all.iter().filter(|p| !p.shared && !found.iter().any(|h| h["ip"] == p.ip.as_str()))
            .filter_map(|p| saved.get(&p.ip).map(|s| json!({"name": s["name"], "os": s["os"], "ip": p.ip, "online": false, "wakeable": waker})))
            .collect();
        found.extend(asleep);
        Ok(Value::Array(found))
    }

    /// Open the one page the guest how-to links to (never any other address).
    pub fn open_link(self: &Arc<Self>, url: String) -> R {
        if url != "https://login.tailscale.com/admin/machines" {
            return Err("Not allowed.".into());
        }
        open_url(&url);
        Ok(json!({"ok": true}))
    }

    /// Wake a sleeping host: every waker on the tailnet broadcasts its Wake-on-LAN packet (waker/), then wait
    /// (up to 2 min) for the host to come back online.
    pub fn wake(self: &Arc<Self>, ip: String) -> R {
        let saved = self.cfg.lock().unwrap().get("wake").map(|w| w[&ip].clone()).unwrap_or_default();
        let macs: Vec<String> = saved["macs"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(String::from)).collect();
        let name = saved["name"].as_str().unwrap_or_default().to_string(); // shown on the waker's screen
        if macs.is_empty() {
            return Err("Solinear doesn't know this PC's network card yet: connect to it once while it's on.".into());
        }
        let wakers: Vec<_> = self.net.peers()?.into_iter().filter(|p| p.online && p.name.starts_with(WAKER)).collect();
        if wakers.is_empty() {
            return Err("No Solinear Waker is online.".into());
        }
        let sent = wakers.iter().flat_map(|w| macs.iter().map(move |m| (w, m)))
            .filter(|(w, m)| matches!(self.net.udp(&w.ip, 9, format!("wake {m} {name}").trim_end()).as_deref(), Ok("ok" | "busy")))
            .count();
        if sent == 0 {
            return Err("The waker didn't answer.".into());
        }
        let end = Instant::now() + Duration::from_secs(120);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_secs(3));
            if moonlight::agent_info(&*self.net, &ip).is_some() {
                return Ok(json!({"ok": true}));
            }
        }
        Err("Sent the wake signal, but the PC didn't come online. Is Wake-on-LAN on, and the PC on a network cable?".into())
    }

    pub fn settings(self: &Arc<Self>) -> R {
        let c = self.cfg.lock().unwrap();
        let s = |k, d: &str| c.get(k).and_then(Value::as_str).unwrap_or(d).to_string();
        let b = |k, d| c.get(k).and_then(Value::as_bool).unwrap_or(d);
        Ok(json!({"quality": s("quality", "auto"), "display_mode": s("display_mode", moonlight::DEFAULT_DISPLAY_MODE),
                  "reverse_scroll": b("reverse_scroll", false), "match_keys": b("match_keys", true),
                  "ai_control": b("ai_control", false), "ai_shell": b("ai_shell", false), "agent_mode": b("agent_mode", false),
                  "agents": crate::acp::detect().iter().map(|a| a.label).collect::<Vec<_>>(),
                  "privacy_blackout": b("privacy_blackout", false), "privacy_lock": b("privacy_lock", false),
                  "notify_connect": b("notify_connect", true),
                  "inbox": files::inbox(&c).to_string_lossy()}))
    }

    /// Pick the folder files from other devices are saved to.
    pub fn choose_inbox(self: &Arc<Self>) -> R {
        if let Some(dir) = files::pick(true).into_iter().next() {
            self.save_cfg(|c| {
                c.insert("inbox".into(), dir.into());
            });
        }
        self.settings()
    }

    /// Send files/folders to the device at `ip` (in the background; toasts say how it went).
    pub fn send_files(self: &Arc<Self>, ip: String, name: String, paths: Vec<String>) -> R {
        let list = files::walk(&paths);
        if list.is_empty() {
            return Err("Nothing to send there.".into());
        }
        let (app, count) = (self.clone(), list.len());
        std::thread::spawn(move || {
            let n = list.len();
            let what = if n == 1 { list[0].1.clone() } else { format!("{n} files") };
            app.toast(&format!("Sending {what} to {name}…"));
            let post = |b: Value| match app.net.agent("POST", &ip, "/file/put", Some(b), Duration::from_secs(60))? {
                (200, v) => Ok(v),
                (404, _) => Err(format!("{name}'s Solinear is too old to receive files: update it.")),
                (_, v) => Err(v["error"].as_str().unwrap_or("refused").to_string()),
            };
            let last = Mutex::new(std::time::Instant::now());
            let progress = |done: u64, total: u64| {
                let mut t = last.lock().unwrap();
                if t.elapsed() > Duration::from_millis(300) || done == total {
                    *t = std::time::Instant::now();
                    app.emit("transfer", json!({"ip": ip, "done": done, "total": total}));
                }
            };
            match files::send(&list, &moonlight::hostname(), &post, &progress) {
                Ok(_) => app.toast(&format!("Sent {what} to {name}")),
                Err(e) => app.toast(&format!("Couldn't send to {name}: {e}")),
            }
            app.emit("transfer", json!({"ip": ip, "done": 0, "total": 0}));
        });
        Ok(json!({"ok": true, "files": count}))
    }

    /// The picker, then send_files. `folder`: pick one folder instead of files.
    pub fn pick_and_send(self: &Arc<Self>, ip: String, name: String, folder: bool) -> R {
        let paths = files::pick(folder);
        if paths.is_empty() {
            return Ok(json!({"ok": false})); // cancelled
        }
        self.send_files(ip, name, paths)
    }

    /// While streaming: keep this device's clipboard text and the host's the same, both ways. Stops with the
    /// stream, or at once if the host's Solinear can't (an older version).
    fn clip_loop(self: &Arc<Self>, id: u64, ip: String) {
        let app = self.clone();
        std::thread::spawn(move || {
            let remote = |app: &Arc<App>| match app.net.agent("POST", &ip, "/clip/get", Some(json!({})), Duration::from_secs(5)) {
                Ok((200, v)) => Ok(v["text"].as_str().map(clipboard::norm)),
                Ok((404 | 403, _)) => Err(()), // an older host, or a guest who may not use its clipboard
                _ => Ok(None),           // a hiccup: try again next round
            };
            let mut last_local = clipboard::get().map(|t| clipboard::norm(&t));
            let Ok(mut last_remote) = remote(&app) else { return };
            loop {
                std::thread::sleep(Duration::from_millis(700));
                if !app.session.lock().unwrap().as_ref().is_some_and(|s| s.id == id) {
                    return;
                }
                let local = clipboard::get().map(|t| clipboard::norm(&t));
                if local.is_some() && local != last_local {
                    last_local = local.clone();
                    let text = local.unwrap_or_default();
                    if Some(&text) != last_remote.as_ref() && text.len() <= clipboard::MAX {
                        let _ = app.net.agent("POST", &ip, "/clip/set", Some(json!({"text": text})), Duration::from_secs(5));
                        last_remote = Some(text);
                    }
                }
                let Ok(r) = remote(&app) else { return };
                if r.is_some() && r != last_remote {
                    last_remote = r.clone();
                    let text = r.unwrap_or_default();
                    if Some(&text) != last_local.as_ref() && clipboard::set(&text) {
                        last_local = Some(text);
                    }
                }
            }
        });
    }

    /// Whether AI agents on the owner's other devices may use this computer (control.rs); commands need both.
    pub fn set_ai(self: &Arc<Self>, control: bool, shell: bool) -> R {
        self.save_cfg(|c| {
            c.insert("ai_control".into(), control.into());
            c.insert("ai_shell".into(), (control && shell).into());
        });
        self.settings()
    }

    // --- "Ask my phone first" (item 20): the host's own UI only ---
    fn save_approvals(&self) {
        let (ask, ap) = (self.approvals.ask(), self.approvals.approver());
        self.save_cfg(|c| {
            c.insert("approve_ask".into(), ask.into());
            match ap {
                Some(a) => c.insert("approver".into(), json!({"pubkey": a.pubkey, "device": a.device})),
                None => c.remove("approver"),
            };
        });
    }

    pub fn approve_state(self: &Arc<Self>) -> R {
        Ok(self.approvals.view(Instant::now()))
    }

    pub fn approve_set(self: &Arc<Self>, ask: bool) -> R {
        self.approvals.set_ask(ask);
        self.save_approvals();
        self.approve_state()
    }

    /// The person at this PC accepts or refuses the phone that asked to become the approver.
    pub fn approve_enrol(self: &Arc<Self>, accept: bool) -> R {
        self.approvals.confirm_enrol(accept, Instant::now());
        self.save_approvals();
        self.approve_state()
    }

    pub fn approve_remove(self: &Arc<Self>) -> R {
        self.approvals.remove_approver();
        self.save_approvals();
        self.approve_state()
    }

    /// Allow or deny a waiting request from this PC (no signature: the person is here).
    pub fn approve_decide(self: &Arc<Self>, id: String, allow: bool) -> R {
        let hooks = HostHooks { app: self.clone(), name: String::new(), ai_noticed: Mutex::new(Some(Instant::now())) };
        self.approvals.answer(&id, allow, None, Instant::now(), Arc::new(hooks)).map_err(|(_, e)| e.to_string())?;
        self.approve_state()
    }

    /// Agent mode (acp/): the owner's phone may hand this computer a task for an AI agent already installed here.
    /// Only this window can change it (not `save_settings`, not the agent endpoint). Switching off stops a running task.
    pub fn set_agent_mode(self: &Arc<Self>, enabled: bool) -> R {
        self.save_cfg(|c| {
            c.insert("agent_mode".into(), enabled.into());
        });
        if !enabled {
            crate::acp::task::global().stop();
        }
        self.settings()
    }

    /// The Advanced page's picks: only the keys the user set (see quality::ADV_KEYS).
    pub fn advanced(self: &Arc<Self>) -> R {
        let c = self.cfg.lock().unwrap();
        Ok(Value::Object(quality::ADV_KEYS.iter().filter_map(|k| Some((k.to_string(), c.get(*k)?.clone()))).collect()))
    }

    /// Replace the picks with `adv` (unknown keys and nulls dropped); `{}` is "Reset to defaults".
    pub fn save_advanced(self: &Arc<Self>, adv: Value) -> R {
        self.save_cfg(|c| {
            for k in quality::ADV_KEYS {
                match adv.get(k).filter(|v| !v.is_null()) {
                    Some(v) => c.insert(k.into(), v.clone()),
                    None => c.remove(k),
                };
            }
        });
        self.advanced()
    }

    pub fn save_settings(self: &Arc<Self>, quality: String, display_mode: String, reverse_scroll: bool, match_keys: bool,
                         privacy_blackout: bool, privacy_lock: bool, notify_connect: bool) -> R {
        self.save_cfg(|c| {
            c.insert("privacy_blackout".into(), privacy_blackout.into());
            c.insert("privacy_lock".into(), privacy_lock.into());
            c.insert("notify_connect".into(), notify_connect.into());
            c.insert("quality".into(), quality.into());
            c.insert("display_mode".into(), display_mode.into());
            c.insert("reverse_scroll".into(), reverse_scroll.into());
            c.insert("match_keys".into(), match_keys.into());
        });
        self.settings()
    }

    fn fail(msg: &str) -> R {
        Ok(json!({"ok": false, "error": msg}))
    }

    /// What a starting stream is doing, for the card that started it ("play-stage": {ip, text}).
    fn stage(&self, ip: &str, text: &str) {
        self.emit("play-stage", json!({"ip": ip, "text": text}));
    }

    pub fn play(self: &Arc<Self>, ip: String, name: String, screen: Option<String>) -> R {
        let net = &*self.net;
        let shared = net.peers().ok().and_then(|ps| ps.into_iter().find(|p| p.ip == ip)).is_some_and(|p| p.shared);
        let screen = screen.filter(|_| !shared); // a guest can't make the host switch screens
        if shared {
            // before anything reaches the host's streaming server: its owner is asked, up to a minute
            self.stage(&ip, "Waiting for the owner to let you in");
            match net.agent("POST", &ip, "/session", Some(json!({"client": moonlight::hostname()})), Duration::from_secs(75)) {
                Ok((200, _)) => {}
                Ok((404, _)) => return Self::fail("That PC's Solinear is too old for guests."),
                Ok((_, v)) => return Self::fail(v["error"].as_str().unwrap_or("The owner didn't let you in.")),
                Err(e) => return Self::fail(&format!("Couldn't reach that PC: {e}")),
            }
        }
        self.stage(&ip, "Reaching the PC");
        let addr = match net.connect(&ip) {
            Ok(a) => a,
            Err(e) => return Self::fail(&format!("Couldn't reach that PC: {e}")),
        };
        self.stage(&ip, "Waiting for the PC's streaming server");
        if !moonlight::wait_for_server(&addr, Duration::from_secs(20)) {
            return Self::fail("That PC's streaming server isn't answering. Is Solinear open on it?");
        }
        self.stage(&ip, "Checking this device is paired");
        if !moonlight::is_paired(&addr) {
            self.stage(&ip, "Pairing with the PC");
            match moonlight::pair(net, &ip, &addr) {
                Ok(true) => {}
                Ok(false) => return Self::fail("Couldn't pair with that PC. Is Solinear open on it?"),
                Err(e) => return Self::fail(&e),
            }
        }
        let cfg = self.cfg.lock().unwrap().clone();
        self.stage(&ip, "Setting up the keyboard");
        moonlight::match_keys(net, &ip, &addr, cfg.get("match_keys").and_then(Value::as_bool).unwrap_or(true), shared);
        let info = moonlight::agent_info(net, &ip).unwrap_or(Value::Null);
        let screens = screens::from_info(&info);
        let chosen = screen.as_ref().and_then(|id| screens.iter().find(|s| &s.id == id))
            .or_else(|| screens.iter().find(|s| s.primary)).or(screens.first()).cloned();
        // an older host can only switch live, once the stream is up (see below)
        let live = chosen.as_ref().filter(|c| screen.is_some() && screens::live_only(&c.id) && !c.primary)
            .and_then(|c| screens.iter().position(|s| s.id == c.id)).filter(|n| *n < 12);
        if let (Some(_), Some(c)) = (&screen, chosen.as_ref().filter(|c| !screens::live_only(&c.id))) {
            self.stage(&ip, "Switching screens");
            if let Ok((200, v)) = moonlight::agent_post(net, &ip, "/screen", json!({"id": c.id})) {
                if v["restarted"] == true {
                    std::thread::sleep(Duration::from_secs(1));
                    moonlight::wait_for_server(&addr, Duration::from_secs(20));
                }
            }
        }
        let mut opts = moonlight::default_opts(&cfg, chosen.as_ref());
        opts.alt_tab_vk = moonlight::alt_tab_vk(info["os"].as_str().unwrap_or("windows"),
                                                cfg.get("match_keys").and_then(Value::as_bool).unwrap_or(true));
        // never more frames than the host's screen makes: past that a Mac's encoder falls behind and ignores
        // keyframe requests ("Encoder did not produce IDR frame"), so the picture flashes. The toolbar's fps overrides.
        match chosen.as_ref().map_or(0, |c| c.hz) {
            0 if info["os"] == "mac" => opts.fps = opts.fps.min(120), // an older Mac host that doesn't say
            0 => {}
            hz => opts.fps = opts.fps.min(hz),
        }
        let direct = self.net.ping(&ip).map(|p| p.0).unwrap_or(false);
        let mut slot = self.session.lock().unwrap();
        if let Some(mut old) = slot.take() {
            let _ = old.child.kill();
        }
        self.stage(&ip, "Opening the stream");
        let started = std::time::SystemTime::now();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (child, ctl) = moonlight::stream(&addr, &opts, direct, self.line_handler(id)).map_err(err)?;
        let in_stream_toolbar = ctl.is_some();
        *slot = Some(Session {
            id, ip, addr, name, os: info["os"].as_str().unwrap_or("windows").into(), screens,
            current_screen: chosen.map(|c| c.id).unwrap_or_default(), opts, child, ctl,
            stage: in_stream_toolbar.then(|| "Opening the stream".to_string()),
            gaming: false, errored: false, tries: 0, shared,
        });
        drop(slot);
        if let Some(n) = live {
            // shortcut: position n in the host's list is assumed to be its server's F<n+1> display (true for
            // Windows' usual monitor order); upgrade the host to the new app for exact ids
            let app = self.clone();
            std::thread::spawn(move || {
                let up = match app.session.lock().unwrap().as_ref() {
                    Some(s) if s.id == id => s.ctl.as_ref().map(|c| c.connected()),
                    _ => return,
                };
                if let Some(up) = up {
                    // straight into the stream once it's up: no key presses, no window focus
                    if moonlight::wait_connected(&up, Duration::from_secs(60)) {
                        if let Some(s) = app.session.lock().unwrap().as_mut().filter(|s| s.id == id) {
                            let _ = s.ctl.as_mut().map(|c| c.send(&format!("screen {}", n + 1)));
                        }
                    }
                    return;
                }
                // keys pressed before the video arrives are lost: wait for it (about 5s, longer while pairing)
                if !moonlight::wait_until_streaming(started, Duration::from_secs(60)) {
                    return;
                }
                for _ in 0..5 {
                    std::thread::sleep(Duration::from_secs(1));
                    let pid = match app.session.lock().unwrap().as_ref() {
                        Some(s) if s.id == id => s.child.id(),
                        _ => return,
                    };
                    if moonlight::send_combo(pid, &format!("f{}", n + 1)).is_ok() {
                        return;
                    }
                }
            });
        }
        let in_stream = MAC && self.session.lock().unwrap().as_ref().is_some_and(|s| s.id == id && s.ctl.is_some());
        if !in_stream {
            self.spawn_overlay(false); // the floating toolbar window (and a stock Moonlight's only one)
        }
        let ip_now = self.session.lock().unwrap().as_ref().filter(|s| s.id == id).map(|s| s.ip.clone());
        if let Some(ip) = ip_now {
            self.clip_loop(id, ip);
        }
        let app = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let mut g = app.session.lock().unwrap();
            let Some(s) = g.as_mut().filter(|s| s.id == id) else { break };
            if s.child.try_wait().ok().flatten().is_none() {
                continue;
            }
            if let Some(wait) = moonlight::reconnect_delay(s.errored, s.tries) {
                s.tries += 1;
                s.errored = false;
                s.stage = Some(format!("Reconnecting ({}/{})", s.tries, moonlight::RECONNECTS));
                drop(g);
                app.emit("session-changed", ());
                std::thread::sleep(wait);
                g = app.session.lock().unwrap();
                let Some(s) = g.as_mut().filter(|s| s.id == id) else { break }; // the user ended it meanwhile
                if app.respawn(s).is_ok() {
                    continue;
                }
            }
            *g = None;
            drop(g);
            app.net.disconnect();
            app.emit("stream-ended", ()); // the toolbar window closes itself on this
            app.emit("session-changed", ());
            app.sync_tray_session();
            break;
        });
        self.emit("session-changed", ());
        self.sync_tray_session();
        Ok(json!({"ok": true, "error": null}))
    }

    // --- toolbar ---
    fn with_session<T>(&self, f: impl FnOnce(&mut Session) -> Result<T, String>) -> Result<T, String> {
        f(self.session.lock().unwrap().as_mut().ok_or("No stream is running.")?)
    }

    fn info_of(s: &Session) -> Value {
        json!({"name": s.name, "ip": s.ip, "os": s.os, "shared": s.shared, "screens": s.screens, "current_screen": s.current_screen, "gaming": s.gaming,
               "rect": moonlight::window_rect(s.child.id()),
               "opts": {"quality": s.opts.quality, "size": size_text(s.opts.size), "fps": s.opts.fps,
                        "hdr": s.opts.hdr, "display_mode": s.opts.display_mode, "reverse_scroll": s.opts.reverse_scroll}})
    }

    pub fn toolbar_info(self: &Arc<Self>) -> R {
        self.with_session(|s| Ok(Self::info_of(s)))
    }

    pub fn toolbar_combo(self: &Arc<Self>, key: String) -> R {
        self.with_session(|s| match s.ctl.as_mut() {
            Some(c) => c.send(&moonlight::ctl_command(&key).ok_or("unknown key")?),
            None => moonlight::send_combo(s.child.id(), &key),
        })?;
        Ok(json!({"ok": true}))
    }

    /// Restart the stream with the session's (already updated) options.
    fn respawn(self: &Arc<Self>, s: &mut Session) -> Result<(), String> {
        let _ = s.child.kill();
        let _ = s.child.wait();
        let direct = self.net.ping(&s.ip).map(|p| p.0).unwrap_or(false);
        (s.child, s.ctl) = moonlight::stream(&s.addr, &s.opts, direct, self.line_handler(s.id)).map_err(err)?;
        Ok(())
    }

    pub fn toolbar_reconnect(self: &Arc<Self>, quality: Option<String>, size: Option<String>, fps: Option<u32>,
                             hdr: Option<bool>, display_mode: Option<String>, reverse_scroll: Option<bool>) -> R {
        if let Some(r) = reverse_scroll {
            self.save_cfg(|c| {
                c.insert("reverse_scroll".into(), r.into()); // also the default for later streams from here
            });
        }
        let mut g = self.session.lock().unwrap();
        let s = g.as_mut().ok_or("No stream is running.")?;
        let o = &mut s.opts;
        o.quality = quality.unwrap_or(o.quality.clone());
        o.size = size.as_deref().and_then(parse_size).unwrap_or(o.size);
        o.fps = fps.unwrap_or(o.fps);
        o.hdr = hdr.unwrap_or(o.hdr);
        o.display_mode = display_mode.unwrap_or(o.display_mode.clone());
        o.reverse_scroll = reverse_scroll.unwrap_or(o.reverse_scroll);
        self.respawn(s)?;
        Ok(Self::info_of(s))
    }

    pub fn toolbar_switch_screen(self: &Arc<Self>, id: String) -> R {
        // held throughout, so the session watcher doesn't see the old stream die and end the session
        let mut g = self.session.lock().unwrap();
        let s = g.as_mut().ok_or("No stream is running.")?;
        if s.shared {
            return Err("Guests can't switch screens.".into());
        }
        let screen = s.screens.iter().find(|x| x.id == id).ok_or("Unknown screen.")?.clone();
        if s.current_screen == id {
            return Ok(Self::info_of(s)); // already showing: never restart the stream for nothing
        }
        // Same size as the screen being streamed: the host's server switches live on Ctrl+Alt+Shift+F<n>, no restart.
        // shortcut: n = position in the host's list, assumed to match its DXGI order (see screens::list)
        let cur = s.screens.iter().find(|x| x.id == s.current_screen);
        let slot = s.screens.iter().position(|x| x.id == id).filter(|n| *n < 12);
        if let (Some(cur), Some(n)) = (cur, slot) {
            // older hosts (no /screen) can only switch live, whatever the size
            if cur.id != id && ((cur.w, cur.h) == (screen.w, screen.h) || screens::live_only(&id)) {
                match s.ctl.as_mut() {
                    Some(c) => c.send(&format!("screen {}", n + 1))?,
                    None => moonlight::send_combo(s.child.id(), &format!("f{}", n + 1))?,
                }
                s.current_screen = id;
                return Ok(Self::info_of(s));
            }
        }
        if screens::live_only(&id) {
            return Err("That PC can switch only its first 12 screens.".into()); // older host: no /screen to fall back to
        }
        let _ = s.child.kill(); // the host's server restarts on a screen change and would drop it anyway
        let (code, v) = moonlight::agent_post(&*self.net, &s.ip, "/screen", json!({"id": id}))?;
        if code != 200 {
            return Err(v["error"].as_str().unwrap_or("The host refused.").into());
        }
        if v["restarted"] == true {
            std::thread::sleep(Duration::from_secs(1));
            moonlight::wait_for_server(&s.addr, Duration::from_secs(20));
        }
        let (cw, ch, _) = quality::screen();
        s.opts.size = quality::fit(screen.w, screen.h, cw, ch);
        s.current_screen = id;
        self.respawn(s)?;
        Ok(Self::info_of(s))
    }

    pub fn toolbar_action(self: &Arc<Self>, name: String) -> R {
        let ip = self.with_session(|s| if s.shared { Err("Not available on a PC shared with you.".to_string()) } else { Ok(s.ip.clone()) })?;
        let (code, v) = moonlight::agent_post(&*self.net, &ip, "/action", json!({"action": name}))?;
        if code != 200 {
            return Err(v["error"].as_str().unwrap_or("The host refused.").into());
        }
        Ok(v)
    }

    /// A device card's menu: restart, shut down or sleep a host, no stream needed.
    pub fn host_action(self: &Arc<Self>, ip: String, name: String) -> R {
        if self.net.peers().ok().and_then(|ps| ps.into_iter().find(|p| p.ip == ip)).is_some_and(|p| p.shared) {
            return Err("Not available on a PC shared with you.".into());
        }
        let (code, v) = moonlight::agent_post(&*self.net, &ip, "/action", json!({"action": name}))?;
        if code != 200 {
            return Err(v["error"].as_str().unwrap_or("The host refused.").into());
        }
        Ok(v)
    }

    pub fn toolbar_end(self: &Arc<Self>) -> R {
        if let Some(mut s) = self.session.lock().unwrap().take() {
            let _ = s.child.kill();
            self.net.disconnect();
        }
        self.emit("session-changed", ());
        self.sync_tray_session();
        Ok(json!({"ok": true}))
    }

    /// The stream this device is playing right now, if any: {ip, name, screen (1-based)}.
    pub fn session(self: &Arc<Self>) -> R {
        Ok(match self.session.lock().unwrap().as_ref() {
            Some(s) => {
                let screen = s.screens.iter().position(|x| x.id == s.current_screen).map(|n| n + 1);
                json!({"ip": s.ip, "name": s.name, "screen": screen, "screens": s.screens.len(), "stage": s.stage})
            }
            None => Value::Null,
        })
    }

    pub fn update_check(self: &Arc<Self>) -> R {
        Ok(crate::updater::check())
    }

    pub fn update_progress(self: &Arc<Self>) -> R {
        Ok(crate::updater::progress())
    }

    /// An update never lands mid-stream: not while this device plays one, nor while someone streams this host.
    fn update_guard(&self) -> Result<(), String> {
        if self.session.lock().unwrap().is_some() {
            return Err("You're streaming right now. Update after you disconnect.".into());
        }
        if self.presence.streaming().is_some() {
            return Err(format!("Someone is streaming this {}. Update after they disconnect.", if MAC { "Mac" } else { "PC" }));
        }
        Ok(())
    }

    /// Download and verify the newer build, then quit: an installer script takes over and reopens Solinear.
    /// The streaming server stops first (on Windows that includes the SolinearStream service); the new app starts it.
    pub fn update_install(self: &Arc<Self>) -> R {
        crate::updater::install(|| {
            self.update_guard()?; // again: a stream may have started during the download
            self.server.stop();
            Ok(())
        })?;
        if let Some(h) = self.handle.get() {
            h.exit(0);
        }
        Ok(json!({"ok": true}))
    }

    pub fn disconnect(self: &Arc<Self>) -> R {
        self.toolbar_end()
    }

    /// The tray's "Disconnect from …" item follows the stream.
    pub fn sync_tray_session(&self) {
        let name = self.session.lock().unwrap().as_ref().map(|s| s.name.clone());
        if let Some(t) = self.tray.get() {
            let _ = t.disconnect.set_text(match &name {
                Some(n) => format!("Disconnect from {n}"),
                None => "Not streaming".into(),
            });
            let _ = t.disconnect.set_enabled(name.is_some());
        }
    }

    pub fn toolbar_drag_end(self: &Arc<Self>, x: f64, y: f64) -> R {
        self.save_cfg(|c| {
            c.insert("toolbar_pos".into(), json!({"x": x, "y": y}));
        });
        Ok(json!({"ok": true}))
    }
}

/// `#[tauri::command]` wrappers: each runs the App method on a blocking thread (they wait on processes and HTTP).
macro_rules! commands {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {$(
        #[tauri::command(rename_all = "snake_case")]
        pub async fn $name(app: tauri::State<'_, Arc<App>>, $($arg: $ty),*) -> R {
            let app = app.inner().clone();
            tauri::async_runtime::spawn_blocking(move || app.$name($($arg),*)).await.map_err(err)?
        }
    )*};
}

commands! {
    state();
    sign_in();
    switch_account();
    set_hosting(enabled: bool);
    hosts();
    wake(ip: String);
    host_action(ip: String, name: String);
    settings();
    save_settings(quality: String, display_mode: String, reverse_scroll: bool, match_keys: bool,
                  privacy_blackout: bool, privacy_lock: bool, notify_connect: bool);
    advanced();
    save_advanced(adv: Value);
    play(ip: String, name: String, screen: Option<String>);
    set_autostart(enabled: bool);
    session();
    disconnect();
    update_check();
    update_install();
    update_progress();
    set_ai(control: bool, shell: bool);
    approve_state();
    approve_set(ask: bool);
    approve_enrol(accept: bool);
    approve_remove();
    approve_decide(id: String, allow: bool);
    set_agent_mode(enabled: bool);
    choose_inbox();
    allow(kind: String);
    open_link(url: String);
    guests();
    guest_add(login: String, name: String, input: bool, clipboard: bool, files: bool, expires_in: Option<u64>, ask: bool);
    guest_remove(login: String);
    guest_answer(id: u64, allow: bool);
    guest_end();
    send_files(ip: String, name: String, paths: Vec<String>);
    pick_and_send(ip: String, name: String, folder: bool);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_mode_self_calls_go_through_phone_approvals() {
        let app = App::new(Arc::new(crate::net::Stub("no helper".into())));
        {
            let mut c = app.cfg.lock().unwrap(); // in memory only, never saved
            for k in ["agent_mode", "ai_control", "ai_shell"] {
                c.insert(k.into(), true.into());
            }
        }
        app.approvals.set_ask(true);
        let pending = app.ai_call("self", "run", &json!({"command": "echo hi"})).unwrap();
        let id = pending["pending"].as_str().expect("a command must wait for the phone").to_string();
        assert_eq!(app.approve_status("self", &id).unwrap()["state"], "pending");
        // while it waits, the agent may not click or type (it could press Allow on this PC)
        assert!(app.ai_call("self", "act", &json!({"actions": []})).unwrap_err().contains("Waiting for approval"));
        assert!(app.ai_call("self", "ui/click", &json!({})).is_err());
        // a denied request never runs
        app.approve_decide(id.clone(), false).unwrap();
        assert_eq!(app.approve_status("self", &id).unwrap()["state"], "denied");
        // with the switch off the same call is not held back
        app.approvals.set_ask(false);
        assert_eq!(app.ai_call("self", "run", &json!({"command": ""})).unwrap_err(), "command missing");
    }

    #[test]
    fn toolbar_endpoint_needs_its_token_and_reports_no_stream() {
        let app = App::new(Arc::new(crate::net::Stub("no helper".into())));
        let (port, token) = app.ctl_start();
        let post = |tok: &str, path: &str| {
            let a: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let mut r = a.post(format!("http://127.0.0.1:{port}/{path}")).header("X-Token", tok).send_json(json!({})).unwrap();
            (r.status().as_u16(), r.body_mut().read_json::<Value>().unwrap())
        };
        assert_eq!(post("wrong", "toolbar_info").0, 403);
        assert_eq!(post(&token, "toolbar_info"), (400, json!({"error": "No stream is running."})));
        assert_eq!(post(&token, "nope").0, 400);
        assert!(!(57980..=58010).contains(&port));
    }
}
