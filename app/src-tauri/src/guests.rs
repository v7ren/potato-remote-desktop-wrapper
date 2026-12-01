//! Guests: people on another Tailscale account the owner shared this PC with (Tailscale's device sharing). Tailscale
//! only makes the machine visible; what a guest may do is decided here, on the host. A guest may pair, start and
//! stop a stream, and use the clipboard and files if the owner allowed it. Never AI, commands, input from the phone
//! controller, host actions, key remaps, screens or privacy (`allowed`, and agent.rs).
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// A paired streaming-server client named `guest:<login> / <device>` belongs to that guest.
const PREFIX: &str = "guest:";
/// How long the owner has to answer "<login> wants to stream this PC"; no answer is no.
pub const ASK_WAIT: Duration = Duration::from_secs(60);
/// An allowed guest may reach the streaming ports this long (then they ask again). It also ends with the stream.
pub const ADMIT_SECS: u64 = 3600;

#[derive(Clone, Debug, PartialEq)]
pub struct Perms {
    pub input: bool,
    pub clipboard: bool,
    pub files: bool,
}

impl Perms {
    pub const FULL: Perms = Perms { input: true, clipboard: true, files: true };
}

#[derive(Clone, Debug, PartialEq)]
pub struct Guest {
    /// lower case
    pub login: String,
    pub name: String,
    pub perms: Perms,
    /// unix seconds; None = no limit
    pub expires: Option<u64>,
    pub ask: bool,
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Guest {
    pub fn from_json(v: &Value) -> Option<Guest> {
        let login = v["login"].as_str()?.trim().to_lowercase();
        if login.is_empty() {
            return None;
        }
        let b = |k: &str| v["perms"][k].as_bool().unwrap_or(false);
        Some(Guest {
            name: v["name"].as_str().map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&login).chars().take(64).collect(),
            login,
            perms: Perms { input: b("input"), clipboard: b("clipboard"), files: b("files") },
            expires: v["expires"].as_u64(),
            ask: v["ask"].as_bool().unwrap_or(true),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({"login": self.login, "name": self.name, "ask": self.ask, "expires": self.expires,
               "perms": {"view": true, "input": self.perms.input, "clipboard": self.perms.clipboard, "files": self.perms.files}})
    }

    pub fn expired(&self, now: u64) -> bool {
        self.expires.is_some_and(|e| e <= now)
    }
}

pub fn list(cfg: &crate::store::Cfg) -> Vec<Guest> {
    cfg.get("guests").and_then(Value::as_array).into_iter().flatten().filter_map(Guest::from_json).collect()
}

/// The listed, unexpired guest with this login (case-insensitive).
pub fn live(guests: &[Guest], login: &str, now: u64) -> Option<Guest> {
    guests.iter().find(|g| g.login.eq_ignore_ascii_case(login) && !g.expired(now)).cloned()
}

/// What the agent does for a guest, by path (`/clip/get`, `/pair`, ...). Everything not here is refused.
pub fn allowed(path: &str, g: &Guest) -> bool {
    match path {
        "/pair" | "/cancel" | "/session" => true,
        "/clip/get" | "/clip/set" => g.perms.clipboard,
        "/file/put" => g.perms.files,
        _ => false,
    }
}

/// The streaming server's name for a guest's paired device.
pub fn client_name(login: &str, device: &str) -> String {
    let device: String = device.chars().filter(|c| !c.is_control()).take(40).collect();
    format!("{PREFIX}{} / {}", login.to_lowercase(), if device.trim().is_empty() { "device" } else { device.trim() })
}

/// The guest login a paired device name belongs to, None for the owner's own devices.
pub fn client_login(name: &str) -> Option<String> {
    let rest = name.trim().strip_prefix(PREFIX)?;
    Some(rest.split(" / ").next().unwrap_or(rest).trim().to_lowercase())
}

/// Apollo's permission bits (apollo-src crypto.h PERM): list, view and launch always; the rest as allowed.
/// Never `server_cmd` (0x100000).
pub fn perm_bits(p: &Perms) -> u64 {
    const LIST_VIEW_LAUNCH: u64 = 0x0700_0000;
    const INPUT: u64 = 0x1F00; // controller, touch, pen, mouse, keyboard
    const CLIPBOARD: u64 = 0x3_0000;
    const FILES: u64 = 0xC_0000;
    LIST_VIEW_LAUNCH | if p.input { INPUT } else { 0 } | if p.clipboard { CLIPBOARD } else { 0 } | if p.files { FILES } else { 0 }
}

struct Req {
    id: u64,
    login: String,
    device: String,
}

#[derive(Default)]
struct GateState {
    next: u64,
    pending: Vec<Req>,
    /// lower-case login -> unix seconds the guest may stream until
    admitted: HashMap<String, u64>,
}

/// Ask on connect: pending requests the owner answers, and who is admitted now.
#[derive(Default)]
pub struct Gate {
    s: Mutex<GateState>,
    cv: Condvar,
}

impl Gate {
    pub fn admit_until(&self, login: &str, now: u64) -> u64 {
        self.s.lock().unwrap().admitted.get(&login.to_lowercase()).copied().filter(|t| *t > now).unwrap_or(0)
    }

    pub fn admit(&self, login: &str, until: u64) {
        self.s.lock().unwrap().admitted.insert(login.to_lowercase(), until);
        self.cv.notify_all();
    }

    pub fn revoke_all(&self) {
        self.s.lock().unwrap().admitted.clear();
    }

    /// login -> admitted until, for those still admitted.
    pub fn admissions(&self, now: u64) -> HashMap<String, u64> {
        self.s.lock().unwrap().admitted.iter().filter(|(_, t)| **t > now).map(|(l, t)| (l.clone(), *t)).collect()
    }

    /// (id, login, device) of the requests waiting for the owner.
    pub fn pending(&self) -> Vec<(u64, String, String)> {
        self.s.lock().unwrap().pending.iter().map(|r| (r.id, r.login.clone(), r.device.clone())).collect()
    }

    /// Wait for the owner's answer (up to `wait`); `on_new(id)` runs once if this call made a new request
    /// (the dialog and notification). Allowed = the login was admitted until `until` or later meanwhile.
    pub fn ask(&self, login: &str, device: &str, wait: Duration, until: u64, on_new: impl FnOnce(u64)) -> bool {
        let login = login.to_lowercase();
        let end = Instant::now() + wait;
        let mut s = self.s.lock().unwrap();
        let (id, mine) = match s.pending.iter().find(|r| r.login == login) {
            Some(r) => (r.id, false), // a retry while the first request is still on the owner's screen
            None => {
                s.next += 1;
                let id = s.next;
                s.pending.push(Req { id, login: login.clone(), device: device.chars().take(40).collect() });
                on_new(id);
                (id, true)
            }
        };
        loop {
            if s.admitted.get(&login).is_some_and(|t| *t >= until) {
                return true;
            }
            if !s.pending.iter().any(|r| r.id == id) {
                return false; // answered no, or the guest was removed
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if mine {
                    s.pending.retain(|r| r.id != id);
                }
                return false;
            }
            s = self.cv.wait_timeout(s, left).unwrap().0;
        }
    }

    /// The owner's answer. Returns the guest's login if the request was still open.
    pub fn answer(&self, id: u64, allow: bool, until: u64) -> Option<String> {
        let mut s = self.s.lock().unwrap();
        let i = s.pending.iter().position(|r| r.id == id)?;
        let r = s.pending.remove(i);
        if allow {
            s.admitted.insert(r.login.clone(), until);
        }
        self.cv.notify_all();
        Some(r.login)
    }

    /// Drop everything for a removed guest (open requests too).
    pub fn forget(&self, login: &str) {
        let login = login.to_lowercase();
        let mut s = self.s.lock().unwrap();
        s.pending.retain(|r| r.login != login);
        s.admitted.remove(&login);
        self.cv.notify_all();
    }
}

/// The helper's `POST /guests` list: every live guest, with how long it may reach the streaming ports.
pub fn helper_list(guests: &[Guest], gate: &Gate, now: u64) -> Value {
    let adm = gate.admissions(now);
    Value::Array(guests.iter().filter(|g| !g.expired(now)).map(|g| json!({
        "login": g.login, "expires": g.expires.unwrap_or(0), "admit": adm.get(&g.login).copied().unwrap_or(0),
    })).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn guest(login: &str) -> Guest {
        Guest::from_json(&json!({"login": login, "perms": {"input": true}, "expires": 100})).unwrap()
    }

    #[test]
    fn json_round_trip_and_defaults() {
        let g = Guest::from_json(&json!({"login": " Friend@Y.com "})).unwrap();
        assert_eq!((g.login.as_str(), g.name.as_str(), g.ask, g.expires), ("friend@y.com", "friend@y.com", true, None));
        assert_eq!(g.perms, Perms { input: false, clipboard: false, files: false });
        assert_eq!(Guest::from_json(&g.to_json()), Some(g));
        assert!(Guest::from_json(&json!({"login": "  "})).is_none());
    }

    #[test]
    fn expiry() {
        let gs = vec![guest("a@y.com")];
        assert!(live(&gs, "A@Y.com", 99).is_some());
        assert!(live(&gs, "a@y.com", 100).is_none());
        assert!(live(&gs, "b@y.com", 0).is_none());
        let mut forever = guest("a@y.com");
        forever.expires = None;
        assert!(!forever.expired(u64::MAX));
    }

    #[test]
    fn client_names_round_trip() {
        let n = client_name("Friend@Y.com", "Pixel 8\n");
        assert_eq!(n, "guest:friend@y.com / Pixel 8");
        assert_eq!(client_login(&n).as_deref(), Some("friend@y.com"));
        assert_eq!(client_login("Ren's phone"), None);
        assert_eq!(client_login("guest:a@b.c").as_deref(), Some("a@b.c"));
    }

    #[test]
    fn permission_bits() {
        let view = perm_bits(&Perms { input: false, clipboard: false, files: false });
        assert_eq!(view, 0x0700_0000); // list + view + launch, no input, no commands
        assert_eq!(perm_bits(&Perms::FULL), 0x0700_0000 | 0x1F00 | 0x3_0000 | 0xC_0000);
        assert_eq!(perm_bits(&Perms::FULL) & 0x10_0000, 0); // server_cmd is never granted
    }

    #[test]
    fn allowlist_for_a_guest() {
        let mut g = guest("a@y.com");
        for p in ["/pair", "/cancel", "/session"] {
            assert!(allowed(p, &g), "{p}");
        }
        assert!(!allowed("/clip/get", &g) && !allowed("/file/put", &g));
        g.perms = Perms::FULL;
        assert!(allowed("/clip/get", &g) && allowed("/clip/set", &g) && allowed("/file/put", &g));
        for p in ["/action", "/keys", "/screen", "/input", "/ai/screenshot", "/ai/run", "/ai/job/start", "/ai/ui/click", "/nope", ""] {
            assert!(!allowed(p, &g), "{p}");
        }
    }

    #[test]
    fn no_answer_in_time_is_no() {
        let gate = Gate::default();
        let t = Instant::now();
        assert!(!gate.ask("a@y.com", "Pixel", Duration::from_millis(60), 10, |_| {}));
        assert!(t.elapsed() >= Duration::from_millis(60));
        assert!(gate.pending().is_empty());
        assert_eq!(gate.admit_until("a@y.com", 0), 0);
    }

    #[test]
    fn allow_and_deny_wake_the_waiting_guest() {
        let gate = Arc::new(Gate::default());
        for allow in [true, false] {
            let (g2, seen) = (gate.clone(), Arc::new(Mutex::new(0u64)));
            let s2 = seen.clone();
            let h = std::thread::spawn(move || g2.ask("a@y.com", "Pixel", Duration::from_secs(10), 50, |id| *s2.lock().unwrap() = id));
            let id = loop {
                if let Some((id, login, device)) = gate.pending().first().cloned() {
                    assert_eq!((login.as_str(), device.as_str()), ("a@y.com", "Pixel"));
                    break id;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(*seen.lock().unwrap(), id);
            assert_eq!(gate.answer(id, allow, 50).as_deref(), Some("a@y.com"));
            assert_eq!(h.join().unwrap(), allow);
            assert_eq!(gate.admit_until("A@y.com", 10), if allow { 50 } else { 0 });
            assert_eq!(gate.answer(id, true, 50), None); // answered once
            gate.revoke_all();
        }
    }

    #[test]
    fn a_retry_shares_the_open_request_and_remove_clears_it() {
        let gate = Arc::new(Gate::default());
        let g2 = gate.clone();
        let h = std::thread::spawn(move || g2.ask("a@y.com", "Pixel", Duration::from_secs(10), 50, |_| {}));
        while gate.pending().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut again = 0;
        assert!(!gate.ask("A@y.com", "Pixel", Duration::from_millis(30), 50, |_| again += 1)); // no second dialog
        assert_eq!(again, 0);
        assert_eq!(gate.pending().len(), 1);
        gate.forget("a@y.com");
        assert!(!h.join().unwrap());
    }

    #[test]
    fn helper_list_has_admission_and_drops_expired() {
        let gate = Gate::default();
        gate.admit("a@y.com", 500);
        let (a, mut b) = (guest("a@y.com"), guest("b@y.com"));
        b.expires = Some(10);
        assert_eq!(helper_list(&[a, b], &gate, 20), json!([{"login": "a@y.com", "expires": 100, "admit": 500}]));
        let mut forever = guest("a@y.com");
        forever.expires = None;
        assert_eq!(helper_list(&[forever], &gate, 600), json!([{"login": "a@y.com", "expires": 0, "admit": 0}])); // admission over
    }
}
