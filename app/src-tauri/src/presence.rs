//! Host side of a stream: when one starts and ends, who it is, the "connected" popup and tray state, the
//! privacy options of the session, and the heartbeat to a Solinear Waker (waker/README.md).
//!
//! The signal is the streaming server's own log: Apollo and Sunshine both write "CLIENT CONNECTED" and
//! "CLIENT DISCONNECTED" for each stream's control channel (stream.cpp). Prep-command hooks were not used:
//! their undo only runs when the app is terminated (not when the client just closes the stream), and
//! Sunshine passes no client name. Every stream here is the owner's (the helper drops other accounts), so the
//! login is the owner's; the device name comes from the client's `POST /session {client}`.
use crate::commands::{App, WAKER};
use crate::net::Net;
use crate::store::MAC;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// A stream that dropped and came back within this is the same stream (the server restarts for a screen switch).
const GRACE: Duration = Duration::from_secs(10);
/// A client's `/session` request counts for the stream that starts within this.
const REQUEST_TTL: Duration = Duration::from_secs(300);
const HEARTBEAT: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq)]
pub enum Edge {
    Start,
    End,
    None,
}

/// "CLIENT CONNECTED" / "CLIENT DISCONNECTED" lines in a piece of the server's log.
pub fn scan(text: &str) -> (u32, u32) {
    (text.matches("CLIENT CONNECTED").count() as u32, text.matches("CLIENT DISCONNECTED").count() as u32)
}

/// Turns the log's connect/disconnect counts into one start and one end per stream.
#[derive(Default)]
pub struct Tracker {
    active: u32,
    live: bool,
    idle_since: Option<Instant>,
}

impl Tracker {
    /// `reset`: the log started over (the server restarted), so earlier connections are gone.
    pub fn feed(&mut self, connected: u32, disconnected: u32, reset: bool, now: Instant) -> Edge {
        if reset {
            self.active = 0;
        }
        self.active = (self.active + connected).saturating_sub(disconnected);
        if self.active > 0 {
            self.idle_since = None;
            return if std::mem::replace(&mut self.live, true) { Edge::None } else { Edge::Start };
        }
        if self.live && now.duration_since(*self.idle_since.get_or_insert(now)) >= GRACE {
            self.live = false;
            self.idle_since = None;
            return Edge::End;
        }
        Edge::None
    }
}

/// New text appended to a file since the last look; starts at the current end.
pub struct Tail {
    path: PathBuf,
    pos: u64,
}

impl Tail {
    pub fn new(path: PathBuf) -> Tail {
        let pos = std::fs::metadata(&path).map_or(0, |m| m.len());
        Tail { path, pos }
    }

    /// (new text, the file started over)
    pub fn poll(&mut self) -> (String, bool) {
        let Ok(len) = std::fs::metadata(&self.path).map(|m| m.len()) else { return (String::new(), false) };
        let reset = len < self.pos;
        if reset {
            self.pos = 0;
        }
        if len == self.pos {
            return (String::new(), reset);
        }
        let mut buf = Vec::new();
        let read = std::fs::File::open(&self.path).and_then(|mut f| {
            f.seek(SeekFrom::Start(self.pos))?;
            f.take(len - self.pos).read_to_end(&mut buf)
        });
        if read.is_ok() {
            self.pos = len;
        }
        (String::from_utf8_lossy(&buf).into_owned(), reset)
    }
}

/// What the client asked for with `POST /session` just before streaming.
struct Request {
    blackout: bool,
    lock: bool,
    client: String,
    /// the guest's login when a guest asked
    guest: Option<String>,
    at: Instant,
}

#[derive(Default)]
struct State {
    request: Option<Request>,
    /// the device streaming now; None = nobody
    client: Option<String>,
    /// its guest login, if a guest is streaming
    guest: Option<String>,
    /// lock the PC when this stream ends
    lock: bool,
}

#[derive(Default)]
pub struct Presence {
    state: Mutex<State>,
    /// bumped each time hosting starts, so an older watcher thread ends
    generation: AtomicU64,
}

/// Host setting OR the client's request.
pub fn effective(host: bool, requested: bool) -> bool {
    host || requested
}

fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect::<String>().trim().to_string()
}

/// "<device> (<login>) is now streaming this PC"
pub fn connect_text(client: &str, login: &str, mac: bool) -> String {
    format!("{client} ({login}) is now streaming this {}", if mac { "Mac" } else { "PC" })
}

/// The Waker's `here` line: `here <lan-ip> <host-name> [<streaming client name>]`.
pub fn here_msg(lan_ip: &str, host: &str, client: Option<&str>) -> String {
    let host = clean(host, 63).split_whitespace().collect::<Vec<_>>().join("-");
    let mut m = format!("here {lan_ip} {host}");
    if let Some(c) = client.map(|c| clean(c, 48)).filter(|c| !c.is_empty()) {
        m = format!("{m} {c}");
    }
    m
}

/// The Waker's `bye` line for a host action; None for actions that leave the PC running.
pub fn bye_msg(action: &str) -> Option<&'static str> {
    match action {
        "sleep" => Some("bye sleep"),
        "shutdown" | "restart" => Some("bye off"),
        _ => None,
    }
}

/// The address of the interface that has the default route (connecting a UDP socket sends nothing).
pub fn lan_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("1.1.1.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip.to_string()),
        _ => None,
    }
}

fn wakers(net: &dyn Net) -> Vec<String> {
    net.peers().unwrap_or_default().into_iter().filter(|p| p.online && p.name.starts_with(WAKER)).map(|p| p.ip).collect()
}

impl Presence {
    /// The client's wishes for the stream about to start (agent `/session`).
    pub fn request(&self, blackout: bool, lock: bool, client: &str) {
        self.state.lock().unwrap().request = Some(Request { blackout, lock, client: clean(client, 48), guest: None, at: Instant::now() });
    }

    /// A guest's request for the stream about to start: never any privacy picks of their own.
    pub fn request_guest(&self, client: &str, login: &str) {
        self.state.lock().unwrap().request = Some(Request { blackout: false, lock: false, client: clean(client, 48), guest: Some(login.into()), at: Instant::now() });
    }

    /// (login, device) of the guest streaming now.
    pub fn guest(&self) -> Option<(String, String)> {
        let s = self.state.lock().unwrap();
        Some((s.guest.clone()?, s.client.clone().unwrap_or_default()))
    }

    pub fn streaming(&self) -> Option<String> {
        self.state.lock().unwrap().client.clone()
    }
}

/// A system notification, unless the owner turned the popups off (Settings).
pub fn popup(app: &App, body: &str) {
    if !app.cfg_bool("notify_connect", true) {
        return;
    }
    if let Some(h) = app.handle.get() {
        use tauri_plugin_notification::NotificationExt;
        let _ = h.notification().builder().title("Solinear").body(body).show();
    }
}

fn set_tray(app: &App, client: Option<&str>) {
    if let Some(t) = app.handle.get().and_then(|h| h.tray_by_id("solinear")) {
        let tip = client.map_or("Solinear".to_string(), |c| format!("Solinear: {c} is streaming this {}", if MAC { "Mac" } else { "PC" }));
        let _ = t.set_tooltip(Some(tip));
    }
}

/// One `here` to every online waker, off the caller's thread (a relayed path to a microcontroller is slow).
pub fn beat(app: &App, host: String) {
    let (net, client) = (app.net_ref(), app.presence.streaming());
    std::thread::spawn(move || {
        let Some(ip) = lan_ip() else { return };
        let msg = here_msg(&ip, &host, client.as_deref());
        for w in wakers(&*net) {
            let _ = net.udp(&w, 9, &msg);
        }
    });
}

/// Before a sleep, shutdown or restart: tell the wakers, waiting at most a few seconds for them.
pub fn bye(app: &App, action: &str) {
    let Some(msg) = bye_msg(action) else { return };
    let net = app.net_ref();
    let (tx, rx) = mpsc::channel();
    let ips = wakers(&*net);
    for ip in &ips {
        let (net, ip, tx) = (net.clone(), ip.clone(), tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(net.udp(&ip, 9, msg));
        });
    }
    let end = Instant::now() + Duration::from_secs(4);
    for _ in &ips {
        if rx.recv_timeout(end.saturating_duration_since(Instant::now())).is_err() {
            break;
        }
    }
}

fn started(app: &App, login: &str, host: &str) {
    let (client, guest, black) = {
        let mut s = app.presence.state.lock().unwrap();
        let r = s.request.take().filter(|r| r.at.elapsed() < REQUEST_TTL);
        let client = r.as_ref().map(|r| r.client.clone()).filter(|c| !c.is_empty()).unwrap_or_else(|| "A device".into());
        s.client = Some(client.clone());
        s.guest = r.as_ref().and_then(|r| r.guest.clone());
        let guest = s.guest.clone();
        s.lock = effective(app.cfg_bool("privacy_lock", false), r.as_ref().is_some_and(|r| r.lock));
        (client, guest, effective(app.cfg_bool("privacy_blackout", false), r.is_some_and(|r| r.blackout)))
    };
    let text = connect_text(&client, &guest.as_ref().map_or(login.to_string(), |g| format!("guest {g}")), MAC);
    popup(app, &text);
    app.toast(&text);
    if let Some(g) = &guest {
        app.emit("guest-stream", serde_json::json!({"login": g, "client": client})); // the End button
    }
    set_tray(app, Some(&client));
    if black {
        if let Some(h) = app.handle.get() {
            crate::privacy::blackout(h, true);
        }
    }
    beat(app, host.to_string());
}

fn ended(app: &App, host: &str, lock: bool) {
    if let Some(h) = app.handle.get() {
        crate::privacy::blackout(h, false);
    }
    app.guest_stream_ended(); // guests ask again next time
    set_tray(app, None);
    if lock {
        crate::apollo::run_action("lock");
    }
    beat(app, host.to_string());
}

/// Watch the server's log for streams, and send the heartbeat, until hosting stops.
pub fn watch(app: &Arc<App>, login: String, host: String) {
    let me = app.presence.generation.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        let mut tail = Tail::new(crate::apollo::home().join("apollo.log"));
        let mut tracker = Tracker::default();
        let mut next_beat = Instant::now();
        let current = |app: &App| app.presence.generation.load(Ordering::SeqCst) == me && app.is_host();
        while current(&app) {
            let (text, reset) = tail.poll();
            let (c, d) = scan(&text);
            match tracker.feed(c, d, reset, Instant::now()) {
                Edge::Start => started(&app, &login, &host),
                Edge::End => {
                    let lock = {
                        let mut s = app.presence.state.lock().unwrap();
                        s.client = None;
                        s.guest = None;
                        std::mem::take(&mut s.lock)
                    };
                    ended(&app, &host, lock);
                }
                Edge::None => {}
            }
            app.guests_tick(); // expired guests go
            if Instant::now() >= next_beat {
                next_beat = Instant::now() + HEARTBEAT;
                beat(&app, host.clone());
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        if app.presence.generation.load(Ordering::SeqCst) == me && app.presence.streaming().is_some() {
            {
                let mut s = app.presence.state.lock().unwrap();
                s.client = None;
                s.guest = None;
            }
            ended(&app, &host, false); // hosting turned off mid-stream: the black screens must not stay
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_log_lines() {
        let log = "[info] CLIENT CONNECTED\n[info] x\n[info] CLIENT DISCONNECTED\n[info] CLIENT CONNECTED\n";
        assert_eq!(scan(log), (2, 1));
        assert_eq!(scan(""), (0, 0));
    }

    #[test]
    fn one_start_one_end_after_the_grace() {
        let (mut t, t0) = (Tracker::default(), Instant::now());
        assert_eq!(t.feed(0, 0, false, t0), Edge::None);
        assert_eq!(t.feed(1, 0, false, t0), Edge::Start);
        assert_eq!(t.feed(1, 0, false, t0), Edge::None); // a second client: still the same stream
        assert_eq!(t.feed(0, 1, false, t0), Edge::None);
        assert_eq!(t.feed(0, 1, false, t0), Edge::None); // none left, but not yet for long
        assert_eq!(t.feed(0, 0, false, t0 + GRACE), Edge::End);
        assert_eq!(t.feed(0, 0, false, t0 + GRACE * 2), Edge::None);
    }

    #[test]
    fn a_quick_reconnect_is_the_same_stream() {
        let (mut t, t0) = (Tracker::default(), Instant::now());
        t.feed(1, 0, false, t0);
        assert_eq!(t.feed(0, 1, false, t0 + Duration::from_secs(1)), Edge::None);
        assert_eq!(t.feed(1, 0, false, t0 + Duration::from_secs(5)), Edge::None);
        assert_eq!(t.feed(0, 0, false, t0 + Duration::from_secs(20)), Edge::None);
        // the server restarted (log started over) without logging the disconnect
        assert_eq!(t.feed(0, 0, true, t0 + Duration::from_secs(21)), Edge::None);
        assert_eq!(t.feed(0, 0, false, t0 + Duration::from_secs(40)), Edge::End);
    }

    #[test]
    fn tail_reads_only_new_text_and_notices_a_restart() {
        let p = std::env::temp_dir().join(format!("solinear-tail-{}", uuid::Uuid::new_v4()));
        std::fs::write(&p, "CLIENT CONNECTED\n").unwrap();
        let mut t = Tail::new(p.clone()); // old history is not news
        assert_eq!(t.poll(), (String::new(), false));
        std::fs::write(&p, "CLIENT CONNECTED\nCLIENT DISCONNECTED\n").unwrap();
        assert_eq!(scan(&t.poll().0), (0, 1));
        std::fs::write(&p, "new\n").unwrap();
        assert_eq!(t.poll(), ("new\n".to_string(), true));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn privacy_is_host_setting_or_client_request() {
        assert!(!effective(false, false));
        assert!(effective(true, false));
        assert!(effective(false, true));
        assert!(effective(true, true));
    }

    #[test]
    fn messages() {
        assert_eq!(connect_text("Pixel 8", "me@x.com", false), "Pixel 8 (me@x.com) is now streaming this PC");
        assert_eq!(connect_text("Pixel 8", "me@x.com", true), "Pixel 8 (me@x.com) is now streaming this Mac");
        assert_eq!(here_msg("192.168.1.5", "ren-pc", None), "here 192.168.1.5 ren-pc");
        assert_eq!(here_msg("192.168.1.5", "ren pc", Some("Pixel 8\n")), "here 192.168.1.5 ren-pc Pixel 8");
        assert_eq!(here_msg("192.168.1.5", "ren-pc", Some("  ")), "here 192.168.1.5 ren-pc");
        assert_eq!(bye_msg("sleep"), Some("bye sleep"));
        assert_eq!(bye_msg("restart"), Some("bye off"));
        assert_eq!(bye_msg("shutdown"), Some("bye off"));
        assert_eq!(bye_msg("lock"), None);
    }
}
