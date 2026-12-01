//! Host agent: the pairing/control HTTP endpoint. Only devices signed in to the owner's account may pair,
//! trigger host actions, or change keyboard/screen. Behind the network helper it listens on loopback only and
//! learns the caller's login from the helper's headers, trusted only with the per-run secret.
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;

/// The caller's Tailscale login, by its IP. None = unknown peer.
pub trait Whois: Send + Sync {
    fn whois(&self, ip: &str) -> Option<String>;
}

/// What the agent does on the host; kept out of here so the validation can be tested alone.
pub trait Hooks: Send + Sync {
    /// `/info` body; its `screens[].id` are the only ids `/screen` accepts.
    fn info(&self) -> Value;
    fn submit(&self, pin: &str, name: &str, client_ip: &str) -> bool;
    fn paired(&self, _name: &str) {}
    fn cancel(&self, client_ip: &str);
    fn action(&self, name: &str) -> bool;
    /// Start this host's own updater (same rules as the app's button); Err says why not now.
    fn update(&self) -> Result<(), String> {
        Err("not supported".into())
    }
    /// True if the server restarted.
    fn keys(&self, client_os: &str) -> bool;
    /// True if the server restarted.
    fn screen(&self, id: &str) -> bool;
    /// What the client wants for the stream it is about to start (privacy options, its own name).
    fn session(&self, _blackout: bool, _lock: bool, _client: &str) {}
    /// What the owner lets AI agents do here: (control = screenshot and input, shell = commands). Off by default.
    fn ai_allowed(&self) -> (bool, bool) {
        (false, false)
    }
    /// `op` is one of AI_OPS, already allowed.
    fn ai(&self, _op: &str, _body: &Value) -> (u16, Value) {
        err(404, "not found")
    }

    /// Whether the owner switched Agent mode on (Settings, on this computer only). Off by default.
    fn agent_allowed(&self) -> bool {
        false
    }
    /// `/agent/<op>` (start, events, reply, permission, cancel), already owner- and switch-checked. `peer` is the caller's IP.
    fn agent(&self, _op: &str, _body: &Value, _peer: &str) -> (u16, Value) {
        err(404, "not found")
    }

    /// `POST /input` (owner only, not behind the AI switch): validate, apply, reply.
    fn input(&self, _body: &Value) -> (u16, Value) {
        err(404, "not found")
    }

    /// Clipboard and files between the owner's devices: `op` is "clip/get", "clip/set" or "file/put".
    fn share(&self, _op: &str, _body: &Value) -> (u16, Value) {
        err(404, "not found")
    }
}

/// Requests are small, but an `act` batch with typed text can pass 4 KB.
pub const MAX_BODY: usize = 16 << 10;
pub const AGENT_OPS: [&str; 5] = ["start", "events", "reply", "permission", "cancel"];
const SHARE: [&str; 3] = ["clip/get", "clip/set", "file/put"];

/// How much of a request's body is read: file chunks and clipboard text are bigger (still read before the
/// caller is checked, so only on those paths).
pub fn body_cap(path: &str) -> usize {
    if path == "/file/put" || path == "/clip/set" { crate::files::MAX_UPLOAD_BODY } else { MAX_BODY }
}

/// What AI agents may ask of a host (control.rs); the SHELL_OPS also need the "run commands" switch.
pub const AI_OPS: [&str; 10] = ["screenshot", "zoom", "act", "run", "job/start", "job/poll", "ui/tree", "ui/click", "ui/type", "ui/find"];
pub const SHELL_OPS: [&str; 3] = ["run", "job/start", "job/poll"];

pub const ACTIONS: [&str; 11] = ["lock", "signout", "restart", "shutdown", "sleep", "explorer", "taskmgr", "control", "hotcorners-off", "hotcorners-on", "update"];

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if s.get(i + 1..i + 3).is_some_and(|h| u8::from_str_radix(h, 16).is_ok()) => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct Agent {
    pub owner: String,
    pub whois: Arc<dyn Whois>,
    pub hooks: Arc<dyn Hooks>,
    /// Set when the helper fronts us: then only a request carrying this secret has a known caller.
    pub secret: Option<String>,
}

fn err(code: u16, msg: &str) -> (u16, Value) {
    (code, json!({ "error": msg }))
}

impl Agent {
    /// `login`: the caller's tailnet login, None if unknown.
    pub fn handle(&self, method: &str, path: &str, peer: &str, login: Option<&str>, body: &[u8]) -> (u16, Value) {
        if method == "GET" && path == "/info" {
            return (200, self.hooks.info());
        }
        // /agent/events is a long poll; GET carries id and since in the query, POST in the body
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let agent_op = path.strip_prefix("/agent/").filter(|op| AGENT_OPS.contains(op) && (method == "POST" || (method == "GET" && *op == "events")));
        let ai = path.strip_prefix("/ai/").filter(|op| AI_OPS.contains(op));
        let share = path.strip_prefix('/').filter(|op| SHARE.contains(op));
        if (method != "POST" && agent_op.is_none()) || (agent_op.is_none() && query != "") || (ai.is_none() && agent_op.is_none() && share.is_none() && !["/pair", "/cancel", "/action", "/keys", "/screen", "/session", "/input"].contains(&path)) {
            return err(404, "not found");
        }
        if self.owner.is_empty() || !login.is_some_and(|l| l.eq_ignore_ascii_case(&self.owner)) {
            return err(403, "This device is signed in to a different account.");
        }
        if let Some(op) = agent_op {
            if !self.hooks.agent_allowed() {
                return err(403, "Agent mode is off on this computer. Turn it on in Solinear's settings there.");
            }
            let mut b = if body.is_empty() { json!({}) } else { serde_json::from_slice::<Value>(body).unwrap_or(Value::Null) };
            if !b.is_object() || body.len() > MAX_BODY {
                return err(400, "bad json");
            }
            for kv in query.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                b[k] = match k {
                    "since" => v.parse::<u64>().unwrap_or(0).into(),
                    "wait_s" => v.parse::<f64>().unwrap_or(25.0).into(),
                    _ => pct_decode(v).into(),
                };
            }
            return self.hooks.agent(op, &b, peer);
        }
        if path == "/cancel" {
            self.hooks.cancel(peer); // only ever the caller's own pending request
            return (200, json!({"status": true}));
        }
        if body.len() > body_cap(path) {
            return err(413, "too large");
        }
        let Ok(body) = serde_json::from_slice::<Value>(if body.is_empty() { b"{}" } else { body }) else {
            return err(400, "bad json");
        };
        if let Some(op) = share {
            return self.hooks.share(op, &body);
        }
        if let Some(op) = ai {
            let (control, shell) = self.hooks.ai_allowed();
            if !control || (SHELL_OPS.contains(&op) && !shell) {
                let what = if control { "AI agents may not run commands" } else { "AI control is off" };
                return err(403, &format!("{what} on this computer. Turn it on in Solinear's settings there."));
            }
            return self.hooks.ai(op, &body);
        }
        if path == "/input" {
            return self.hooks.input(&body);
        }
        let s = |k: &str| body[k].as_str().unwrap_or("").to_string();
        match path {
            "/action" => {
                let name = s("action");
                if !ACTIONS.contains(&name.as_str()) {
                    return err(400, "unknown action");
                }
                if name == "update" {
                    return match self.hooks.update() {
                        Ok(()) => (200, json!({"status": true})),
                        Err(e) => err(409, &e),
                    };
                }
                (200, json!({"status": self.hooks.action(&name)}))
            }
            "/keys" => {
                let os = s("client_os");
                if !["", "mac", "windows"].contains(&os.as_str()) {
                    return err(400, "unknown os");
                }
                (200, json!({"status": true, "restarted": self.hooks.keys(&os)}))
            }
            "/session" => {
                let flag = |k: &str| body[k].as_bool().unwrap_or(false);
                self.hooks.session(flag("blackout"), flag("lock"), &s("client"));
                (200, json!({"status": true}))
            }
            "/screen" => {
                let id = s("id");
                let known = self.hooks.info()["screens"].as_array()
                    .is_some_and(|a| a.iter().any(|x| x["id"].as_str() == Some(id.as_str())));
                if !known {
                    return err(400, "unknown screen");
                }
                (200, json!({"status": true, "restarted": self.hooks.screen(&id)}))
            }
            _ => {
                let pin = s("pin");
                let name: String = body["name"].as_str().unwrap_or("device").chars().take(64).collect();
                if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) {
                    return err(400, "bad pin");
                }
                let ok = self.hooks.submit(&pin, &name, peer);
                if ok {
                    self.hooks.paired(&name);
                }
                (200, json!({"status": ok}))
            }
        }
    }
}

pub struct Running {
    server: Arc<tiny_http::Server>,
    #[allow(dead_code)] // tests bind port 0 and read the real one back
    pub port: u16,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server.unblock(); // ends the accept loop, which then releases the port
    }
}

/// Bind `addr` ("ip:port"; port 0 picks a free one). Fails if the port is taken, so only one copy ever
/// hosts (Windows doesn't let a second listener share the port).
pub fn serve(addr: &str, agent: Arc<Agent>) -> std::io::Result<Running> {
    let server = Arc::new(tiny_http::Server::http(addr).map_err(std::io::Error::other)?);
    let port = server.server_addr().to_ip().map_or(0, |a| a.port());
    let s = server.clone();
    std::thread::spawn(move || {
        for mut req in s.incoming_requests() {
            let agent = agent.clone();
            std::thread::spawn(move || {
                let mut body = Vec::new();
                let cap = body_cap(req.url()) as u64 + 1;
                let _ = req.as_reader().take(cap).read_to_end(&mut body);
                let peer = req.remote_addr().map(|a| a.ip().to_string()).unwrap_or_default();
                let header = |n: &str| req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(n)).map(|h| h.value.as_str().to_string());
                let login = match &agent.secret {
                    // never trust loopback itself: any local program can connect here
                    Some(s) => (header("X-Solinear-Secret").as_deref() == Some(s.as_str()))
                        .then(|| header("X-Solinear-Login")).flatten().filter(|l| !l.is_empty()),
                    None => agent.whois.whois(&peer),
                };
                let (code, v) = agent.handle(req.method().as_str(), req.url(), &peer, login.as_deref(), &body);
                let h = tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = req.respond(tiny_http::Response::from_string(v.to_string()).with_status_code(code).with_header(h));
            });
        }
    });
    Ok(Running { server, port })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Fake {
        login: Mutex<Option<String>>,
        log: Mutex<Vec<String>>,
        ai: Mutex<(bool, bool)>,
        agent_on: Mutex<bool>,
    }

    impl Whois for Fake {
        fn whois(&self, _ip: &str) -> Option<String> {
            self.login.lock().unwrap().clone()
        }
    }

    impl Hooks for Fake {
        fn info(&self) -> Value {
            json!({"name": "GAMER", "screens": [{"id": r"\\.\DISPLAY1"}, {"id": r"\\.\DISPLAY2"}]})
        }
        fn submit(&self, pin: &str, name: &str, _ip: &str) -> bool {
            self.log.lock().unwrap().push(format!("pin:{pin}:{name}"));
            true
        }
        fn cancel(&self, _ip: &str) {}
        fn action(&self, name: &str) -> bool {
            self.log.lock().unwrap().push(name.into());
            true
        }
        fn update(&self) -> Result<(), String> {
            self.log.lock().unwrap().push("update".into());
            Ok(())
        }
        fn keys(&self, os: &str) -> bool {
            self.log.lock().unwrap().push(format!("keys:{os}"));
            true
        }
        fn screen(&self, id: &str) -> bool {
            self.log.lock().unwrap().push(format!("screen:{id}"));
            true
        }
        fn session(&self, blackout: bool, lock: bool, client: &str) {
            self.log.lock().unwrap().push(format!("session:{blackout}:{lock}:{client}"));
        }
        fn ai_allowed(&self) -> (bool, bool) {
            *self.ai.lock().unwrap()
        }
        fn ai(&self, op: &str, _body: &Value) -> (u16, Value) {
            self.log.lock().unwrap().push(format!("ai:{op}"));
            (200, json!({"ok": true}))
        }
        fn agent_allowed(&self) -> bool {
            *self.agent_on.lock().unwrap()
        }
        fn agent(&self, op: &str, body: &Value, _peer: &str) -> (u16, Value) {
            self.log.lock().unwrap().push(format!("agent:{op}:{}:{}", body["id"].as_str().unwrap_or(""), body["since"]));
            (200, json!([]))
        }
        fn input(&self, body: &Value) -> (u16, Value) {
            self.log.lock().unwrap().push(format!("input:{}", body["events"].as_array().map_or(0, |a| a.len())));
            (200, json!({"ok": true}))
        }
        fn share(&self, op: &str, _body: &Value) -> (u16, Value) {
            self.log.lock().unwrap().push(format!("share:{op}"));
            (200, json!({"ok": true}))
        }
    }

    struct T {
        fake: Arc<Fake>,
        run: Running,
    }

    impl T {
        fn new() -> T {
            let fake = Arc::new(Fake { login: Mutex::new(Some("owner@gmail.com".into())), log: Mutex::new(vec![]), ai: Mutex::new((false, false)), agent_on: Mutex::new(false) });
            let agent = Arc::new(Agent { owner: "owner@gmail.com".into(), whois: fake.clone(), hooks: fake.clone(), secret: None });
            T { fake, run: serve("127.0.0.1:0", agent).unwrap() }
        }

        fn post(&self, path: &str, body: Value) -> (u16, Value) {
            let a: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let mut r = a.post(format!("http://127.0.0.1:{}{path}", self.run.port)).send_json(body).unwrap();
            (r.status().as_u16(), r.body_mut().read_json().unwrap())
        }

        fn get(&self, path: &str) -> (u16, Value) {
            let a: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let mut r = a.get(format!("http://127.0.0.1:{}{path}", self.run.port)).call().unwrap();
            (r.status().as_u16(), r.body_mut().read_json().unwrap())
        }

        fn who(&self, login: Option<&str>) {
            *self.fake.login.lock().unwrap() = login.map(Into::into);
        }

        fn log(&self) -> Vec<String> {
            self.fake.log.lock().unwrap().clone()
        }
    }

    #[test]
    fn ai_control_only_when_the_owner_turned_it_on() {
        let t = T::new();
        assert_eq!(t.post("/ai/screenshot", json!({})).0, 403); // off by default
        *t.fake.ai.lock().unwrap() = (true, false);
        assert_eq!(t.post("/ai/screenshot", json!({})).0, 200);
        assert_eq!(t.post("/ai/act", json!({"actions": []})).0, 200);
        assert_eq!(t.post("/ai/run", json!({"command": "x"})).0, 403); // commands are a separate switch
        assert_eq!(t.post("/ai/job/start", json!({"command": "x"})).0, 403);
        assert_eq!(t.post("/ai/ui/tree", json!({})).0, 200);
        *t.fake.ai.lock().unwrap() = (true, true);
        assert_eq!(t.post("/ai/run", json!({"command": "x"})).0, 200);
        for op in ["zoom", "ui/click", "ui/type", "ui/find"] {
            assert_eq!(t.post(&format!("/ai/{op}"), json!({})).0, 200);
        }
        assert_eq!(t.post("/ai/job/start", json!({"command": "x"})).0, 200);
        assert_eq!(t.post("/ai/job/poll", json!({"id": "x"})).0, 200);
        assert_eq!(t.post("/ai/format", json!({})).0, 404);
        t.who(Some("someone@else.com"));
        assert_eq!(t.post("/ai/run", json!({"command": "x"})).0, 403); // never another account
        t.who(None);
        assert_eq!(t.post("/ai/screenshot", json!({})).0, 403);
        assert_eq!(t.log(), ["ai:screenshot", "ai:act", "ai:ui/tree", "ai:run", "ai:zoom", "ai:ui/click", "ai:ui/type", "ai:ui/find", "ai:job/start", "ai:job/poll"]);
        let big = "x".repeat(MAX_BODY + 10);
        t.who(Some("owner@gmail.com"));
        assert_eq!(t.post("/ai/act", json!({"actions": [{"kind": "type", "text": big}]})).0, 413);
    }

    #[test]
    fn agent_mode_owner_only_and_off_by_default() {
        let t = T::new();
        for op in AGENT_OPS {
            assert_eq!(t.post(&format!("/agent/{op}"), json!({"id": "a"})).0, 403, "{op}: switch off"); // off by default
        }
        assert_eq!(t.get("/agent/events?id=a&since=2").0, 403);
        *t.fake.agent_on.lock().unwrap() = true;
        assert_eq!(t.post("/agent/start", json!({"agent": "claude", "prompt": "x"})).0, 200);
        assert_eq!(t.get("/agent/events?id=ab%20c&since=7&wait_s=1").0, 200); // the long poll is a GET with a query
        assert_eq!(t.get("/agent/start").0, 404); // only events may be a GET
        assert_eq!(t.get("/info?x=1").0, 404);
        assert_eq!(t.post("/agent/format", json!({})).0, 404);
        t.who(Some("stranger@gmail.com"));
        assert_eq!(t.post("/agent/start", json!({"agent": "claude", "prompt": "x"})).0, 403); // never another account
        assert_eq!(t.get("/agent/events?id=a").0, 403);
        t.who(None);
        assert_eq!(t.post("/agent/cancel", json!({"id": "a"})).0, 403);
        assert_eq!(t.log(), ["agent:start::null", "agent:events:ab c:7"]);
    }

    #[test]
    fn pct_decoding() {
        assert_eq!(pct_decode("a%20b+c%E4%BD%A0%zz%"), "a b c你%zz%");
    }

    #[test]
    fn input_owner_only_and_not_behind_the_ai_switch() {
        let t = T::new();
        assert_eq!(t.post("/input", json!({"events": [{}, {}]})).0, 200); // ai switch is off
        t.who(Some("stranger@gmail.com"));
        assert_eq!(t.post("/input", json!({"events": []})).0, 403);
        assert_eq!(t.log(), ["input:2"]);
    }

    #[test]
    fn clipboard_and_files_only_for_the_owner() {
        let t = T::new();
        assert_eq!(t.post("/clip/get", json!({})).0, 200);
        let chunk = "x".repeat(MAX_BODY * 4); // bigger than other requests may be
        assert_eq!(t.post("/file/put", json!({"data": chunk})).0, 200);
        assert_eq!(t.post("/clip/set", json!({"text": "x".repeat(crate::files::MAX_UPLOAD_BODY)})).0, 413);
        t.who(Some("stranger@gmail.com"));
        assert_eq!(t.post("/file/put", json!({})).0, 403);
        assert_eq!(t.post("/clip/get", json!({})).0, 403);
        assert_eq!(t.log(), ["share:clip/get", "share:file/put"]);
    }

    #[test]
    fn second_agent_on_same_port_refused() {
        let t = T::new();
        let fake = t.fake.clone();
        let agent = Arc::new(Agent { owner: "o".into(), whois: fake.clone(), hooks: fake, secret: None });
        assert!(serve(&format!("127.0.0.1:{}", t.run.port), agent).is_err());
    }

    #[test]
    fn info() {
        let t = T::new();
        let mut r = ureq::get(format!("http://127.0.0.1:{}/info", t.run.port)).call().unwrap();
        assert_eq!(r.body_mut().read_json::<Value>().unwrap()["name"], "GAMER");
    }

    #[test]
    fn owner_can_pair() {
        let t = T::new();
        assert_eq!(t.post("/pair", json!({"pin": "0420", "name": "laptop"})), (200, json!({"status": true})));
        assert_eq!(t.log(), ["pin:0420:laptop"]);
    }

    #[test]
    fn other_account_and_unknown_peer_refused() {
        let t = T::new();
        for who in [Some("stranger@gmail.com"), None] {
            t.who(who);
            assert_eq!(t.post("/pair", json!({"pin": "0420"})).0, 403);
            assert_eq!(t.post("/cancel", json!({})).0, 403);
        }
        assert!(t.log().is_empty());
    }

    #[test]
    fn cancel_for_owner() {
        assert_eq!(T::new().post("/cancel", json!({})), (200, json!({"status": true})));
    }

    #[test]
    fn action_owner_only_and_known_names_only() {
        let t = T::new();
        assert_eq!(t.post("/action", json!({"action": "lock"})), (200, json!({"status": true})));
        assert_eq!(t.post("/action", json!({"action": "format c:"})).0, 400);
        assert_eq!(t.post("/action", json!({"action": "update"})), (200, json!({"status": true})));
        t.who(Some("stranger@gmail.com"));
        assert_eq!(t.post("/action", json!({"action": "shutdown"})).0, 403);
        assert_eq!(t.log(), ["lock", "update"]);
    }

    #[test]
    fn keys_owner_only_and_known_os_only() {
        let t = T::new();
        assert_eq!(t.post("/keys", json!({"client_os": "mac"})), (200, json!({"status": true, "restarted": true})));
        assert_eq!(t.post("/keys", json!({"client_os": "linux; rm -rf"})).0, 400);
        t.who(Some("stranger@gmail.com"));
        assert_eq!(t.post("/keys", json!({"client_os": "windows"})).0, 403);
        assert_eq!(t.log(), ["keys:mac"]);
    }

    #[test]
    fn screen_owner_only_and_known_ids_only() {
        let t = T::new();
        assert_eq!(t.post("/screen", json!({"id": r"\\.\DISPLAY2"})), (200, json!({"status": true, "restarted": true})));
        assert_eq!(t.post("/screen", json!({"id": r"\\.\DISPLAY9"})).0, 400);
        assert_eq!(t.post("/screen", json!({})).0, 400);
        t.who(Some("stranger@gmail.com"));
        assert_eq!(t.post("/screen", json!({"id": r"\\.\DISPLAY1"})).0, 403);
        assert_eq!(t.log(), [r"screen:\\.\DISPLAY2"]);
    }

    #[test]
    fn session_owner_only_and_flags_default_off() {
        let t = T::new();
        assert_eq!(t.post("/session", json!({"blackout": true, "client": "Pixel 8"})), (200, json!({"status": true})));
        assert_eq!(t.post("/session", json!({"blackout": "yes"})).0, 200); // not a bool: off
        t.who(Some("stranger@gmail.com"));
        assert_eq!(t.post("/session", json!({"blackout": true})).0, 403);
        assert_eq!(t.post("/action", json!({"action": "sleep"})).0, 403);
        assert_eq!(t.log(), ["session:true:false:Pixel 8", "session:false:false:"]);
    }

    #[test]
    fn bad_pin_rejected() {
        let t = T::new();
        for pin in ["12", "abcd", "12345", ""] {
            assert_eq!(t.post("/pair", json!({"pin": pin})).0, 400);
        }
        assert!(t.log().is_empty());
    }

    #[test]
    fn unknown_path_404() {
        assert_eq!(T::new().post("/nope", json!({})).0, 404);
    }

    #[test]
    fn behind_helper_only_the_secret_makes_a_caller_known() {
        let fake = Arc::new(Fake { login: Mutex::new(Some("owner@gmail.com".into())), log: Mutex::new(vec![]), ai: Mutex::new((false, false)), agent_on: Mutex::new(false) });
        let agent = Arc::new(Agent { owner: "owner@gmail.com".into(), whois: fake.clone(), hooks: fake.clone(), secret: Some("s3cret".into()) });
        let run = serve("127.0.0.1:0", agent).unwrap();
        let post = |hs: &[(&str, &str)]| {
            let a: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let mut r = a.post(format!("http://127.0.0.1:{}/action", run.port));
            for (k, v) in hs {
                r = r.header(*k, *v);
            }
            r.send_json(json!({"action": "lock"})).unwrap().status().as_u16()
        };
        // whois would say "owner", but loopback is never trusted on its own
        assert_eq!(post(&[]), 403);
        assert_eq!(post(&[("X-Solinear-Login", "owner@gmail.com")]), 403);
        assert_eq!(post(&[("X-Solinear-Login", "owner@gmail.com"), ("X-Solinear-Secret", "wrong")]), 403);
        assert_eq!(post(&[("X-Solinear-Login", "other@gmail.com"), ("X-Solinear-Secret", "s3cret")]), 403);
        assert_eq!(post(&[("X-Solinear-Login", ""), ("X-Solinear-Secret", "s3cret")]), 403);
        assert_eq!(post(&[("X-Solinear-Login", "Owner@Gmail.com"), ("X-Solinear-Secret", "s3cret")]), 200);
        assert_eq!(fake.log.lock().unwrap().clone(), vec!["lock".to_string()]);
    }
}
