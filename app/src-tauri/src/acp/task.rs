//! One agent task: the process, the ACP session, the event log the phone long-polls, parked permission questions.
// Parts of this file are adapted from Potato Workspace (Potato-dev-inc), MIT licensed:
//   packages/app/src-tauri/crates/pm-core/src/acp (wire.rs, conn.rs, handshake.rs, config.rs, tui/*/acp.toml).
// MIT License. Copyright (c) Potato-dev-inc. Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to
// the following conditions: The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND.
use super::conn::{self, Conn, Handler, Spawn};
use super::AgentDef;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

const KEEP: usize = 3000; // events kept per task
const IDLE_TTL: Duration = Duration::from_secs(15 * 60); // an agent left waiting for a follow-up is stopped
const BOOT_TIMEOUT: Duration = Duration::from_secs(120); // npx may have to fetch the adapter once
const MAX_PROMPT: usize = 8000;

#[derive(Clone, Copy, PartialEq, Debug)]
enum St {
    Starting,
    Running,
    Idle,
    Closed,
}

struct Inner {
    st: St,
    events: Vec<Value>,
    next_seq: u64,
    /// request_id -> (the agent's rpc id, [(option id, option kind)])
    perms: HashMap<String, (Value, Vec<(String, String)>)>,
    session: Option<String>,
    cancelled: bool,
    last: Instant,
}

/// Lock order: `conn` is never taken while `inner` is held.
pub struct Task {
    pub id: String,
    pub agent: &'static str,
    pub device: String,
    inner: Mutex<Inner>,
    cv: Condvar,
    conn: Mutex<Option<Arc<Conn>>>,
}

struct H(Weak<Task>);

impl Handler for H {
    fn notification(&self, method: &str, params: Value) {
        if let (Some(t), "session/update") = (self.0.upgrade(), method) {
            for e in map_update(&params["update"]) {
                t.push(e);
            }
        }
    }
    fn request(&self, conn: &Conn, id: Value, method: &str, params: Value) {
        match (self.0.upgrade(), method) {
            (Some(t), "session/request_permission") => t.on_permission(id, &params),
            _ => conn.respond_error(&id, -32601, "not supported"),
        }
    }
    fn closed(&self) {
        if let Some(t) = self.0.upgrade() {
            let was = {
                let mut i = t.inner.lock().unwrap();
                std::mem::replace(&mut i.st, St::Closed)
            };
            if was == St::Idle {
                t.push(json!({"kind": "error", "message": "The agent stopped."}));
            }
            t.cv.notify_all();
        }
    }
}

/// ACP `session/update` -> phone events (without seq). Thoughts, plans and usage are left out; screenshots come from
/// our own MCP (Manager::screenshot), not from the agent's tool output.
pub fn map_update(u: &Value) -> Vec<Value> {
    let short = |s: &str| s.chars().take(120).collect::<String>();
    match u["sessionUpdate"].as_str() {
        Some("agent_message_chunk") if u["content"]["type"] == "text" => {
            let t = u["content"]["text"].as_str().unwrap_or("");
            if t.is_empty() { vec![] } else { vec![json!({"kind": "text", "text": t})] }
        }
        Some(k @ ("tool_call" | "tool_call_update")) => {
            let mut e = json!({"kind": "tool", "id": u["toolCallId"], "status": u["status"].as_str().unwrap_or(if k == "tool_call" { "pending" } else { "" })});
            if let Some(t) = u["title"].as_str() {
                e["title"] = short(t).into();
            }
            vec![e]
        }
        _ => vec![],
    }
}

/// The option to answer a permission question with: allow prefers allow_once, deny prefers reject_once; None = cancel.
pub fn pick_option(options: &[(String, String)], allow: bool) -> Option<String> {
    let want: [&str; 2] = if allow { ["allow_once", "allow_always"] } else { ["reject_once", "reject_always"] };
    want.iter().find_map(|k| options.iter().find(|o| o.1 == *k)).map(|o| o.0.clone())
}

impl Task {
    fn push(&self, mut e: Value) {
        let mut i = self.inner.lock().unwrap();
        i.next_seq += 1;
        e["seq"] = i.next_seq.into();
        i.events.push(e);
        if i.events.len() > KEEP {
            i.events.drain(..KEEP / 6);
        }
        self.cv.notify_all();
    }

    fn set(&self, st: St) {
        let mut i = self.inner.lock().unwrap();
        if i.st != St::Closed {
            i.st = st;
            i.last = Instant::now();
        }
        self.cv.notify_all();
    }

    pub fn is_open(&self) -> bool {
        self.inner.lock().unwrap().st != St::Closed
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.inner.lock().unwrap().st, St::Starting | St::Running)
    }

    /// Events after `since`, waiting up to `wait` for the first one. Empty at the end of a closed task.
    pub fn events(&self, since: u64, wait: Duration) -> Vec<Value> {
        let end = Instant::now() + wait;
        let mut i = self.inner.lock().unwrap();
        loop {
            let out: Vec<Value> = i.events.iter().filter(|e| e["seq"].as_u64().is_some_and(|s| s > since)).cloned().collect();
            let left = end.saturating_duration_since(Instant::now());
            if !out.is_empty() || i.st == St::Closed || left.is_zero() {
                return out;
            }
            i = self.cv.wait_timeout(i, left).unwrap().0;
        }
    }

    fn close(&self) {
        let c = self.conn.lock().unwrap().take();
        self.set(St::Closed);
        if let Some(c) = c {
            c.kill();
        }
    }

    fn fail(&self, msg: String) {
        self.push(json!({"kind": "error", "message": msg}));
        self.close();
    }

    fn boot(self: Arc<Self>, def: AgentDef, mcp: Spawn, prompt: String) {
        let r = (|| -> Result<(), String> {
            let conn = Conn::spawn(&def.spawn, Arc::new(H(Arc::downgrade(&self))))?;
            *self.conn.lock().unwrap() = Some(conn.clone());
            if !self.is_open() {
                return Err("cancelled".into()); // stopped while starting
            }
            conn.request("initialize", conn::initialize_params(), Some(BOOT_TIMEOUT))?;
            let cwd = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
            // Solinear's own MCP for THIS computer (`mcp --self`): screenshot, ui_*, act, run (if the owner allows commands).
            let mut p = json!({"cwd": cwd, "mcpServers": [{"name": "solinear", "command": mcp.program, "args": mcp.args, "env": []}]});
            if let Some(m) = &def.meta {
                p["_meta"] = m.clone();
            }
            let r = conn.request("session/new", p, Some(BOOT_TIMEOUT))?;
            self.inner.lock().unwrap().session = Some(r["sessionId"].as_str().ok_or("The agent gave no session.")?.to_string());
            Ok(())
        })();
        match r {
            Ok(()) => self.turn(prompt),
            Err(e) if e == "cancelled" => {}
            Err(e) => self.fail(e),
        }
        // the reaper: a task left waiting for a follow-up doesn't keep an agent alive forever
        let w = Arc::downgrade(&self);
        drop(self);
        loop {
            std::thread::sleep(Duration::from_secs(10));
            let Some(t) = w.upgrade() else { return };
            let (st, last) = {
                let i = t.inner.lock().unwrap();
                (i.st, i.last)
            };
            if st == St::Closed {
                return;
            }
            if st == St::Idle && last.elapsed() > IDLE_TTL {
                t.close();
                return;
            }
        }
    }

    fn turn(self: &Arc<Self>, text: String) {
        let conn = self.conn.lock().unwrap().clone();
        let sid = {
            let mut i = self.inner.lock().unwrap();
            if i.st == St::Closed {
                return;
            }
            i.st = St::Running;
            i.cancelled = false;
            i.session.clone()
        };
        let Some((conn, sid)) = conn.zip(sid) else { return self.fail("The agent isn't running.".into()) };
        let t = self.clone();
        std::thread::spawn(move || {
            let r = conn.request("session/prompt", json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}), None);
            let cancelled = {
                let mut i = t.inner.lock().unwrap();
                i.perms.clear();
                std::mem::replace(&mut i.cancelled, false)
            };
            match r {
                Ok(v) => t.push(json!({"kind": "done", "stop_reason": if cancelled { "cancelled" } else { v["stopReason"].as_str().unwrap_or("end_turn") }})),
                Err(_) if cancelled => t.push(json!({"kind": "done", "stop_reason": "cancelled"})),
                Err(e) => t.push(json!({"kind": "error", "message": e})),
            }
            if conn.is_dead() { t.close() } else { t.set(St::Idle) }
        });
    }

    /// A follow-up message, once the last turn has ended.
    pub fn reply(self: &Arc<Self>, text: &str) -> Result<(), (u16, String)> {
        if self.inner.lock().unwrap().st != St::Idle {
            return Err((409, "The agent is busy or has ended.".into()));
        }
        self.turn(text.to_string());
        Ok(())
    }

    pub fn cancel(self: &Arc<Self>) {
        let (st, perms, sid) = {
            let mut i = self.inner.lock().unwrap();
            if matches!(i.st, St::Running | St::Starting) {
                i.cancelled = true;
            }
            (i.st, i.perms.drain().collect::<Vec<_>>(), i.session.clone())
        };
        match st {
            St::Starting => {
                self.push(json!({"kind": "done", "stop_reason": "cancelled"}));
                self.close();
            }
            St::Running => {
                let conn = self.conn.lock().unwrap().clone();
                if let (Some(c), Some(s)) = (conn, sid) {
                    for (_, (id, _)) in perms {
                        c.respond(&id, conn::permission_outcome(None));
                    }
                    c.notify("session/cancel", json!({"sessionId": s}));
                }
                let t = self.clone();
                std::thread::spawn(move || {
                    // an agent that ignores the cancel is stopped
                    for _ in 0..50 {
                        std::thread::sleep(Duration::from_millis(100));
                        if !t.is_busy() {
                            return;
                        }
                    }
                    t.close();
                });
            }
            _ => {}
        }
    }

    fn on_permission(&self, rpc_id: Value, p: &Value) {
        // TODO(item 20, lane/approve): when the phone-approval feature exists, gate here on its switch and its
        // fingerprint-once-per-session; until then every question goes to the phone that sent the task, and nothing
        // is ever auto-approved.
        let opts: Vec<(String, String)> = p["options"].as_array().into_iter().flatten()
            .filter_map(|o| Some((o["optionId"].as_str()?.to_string(), o["kind"].as_str().unwrap_or("").to_string()))).collect();
        let request_id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        let title: String = p["toolCall"]["title"].as_str().unwrap_or("The agent asks to continue").chars().take(200).collect();
        let shown: Vec<Value> = p["options"].as_array().into_iter().flatten()
            .map(|o| json!({"id": o["optionId"], "name": o["name"], "kind": o["kind"]})).collect();
        self.inner.lock().unwrap().perms.insert(request_id.clone(), (rpc_id, opts));
        self.push(json!({"kind": "permission", "request_id": request_id, "title": title, "options": shown}));
    }

    pub fn permission(&self, request_id: &str, allow: bool) -> bool {
        let Some((id, opts)) = self.inner.lock().unwrap().perms.remove(request_id) else { return false };
        let conn = self.conn.lock().unwrap().clone();
        if let Some(c) = conn {
            c.respond(&id, conn::permission_outcome(pick_option(&opts, allow).as_deref()));
        }
        true
    }

    /// A small screenshot taken through our MCP, for the phone's chat; older thumbnails lose their picture, not their row.
    fn thumb(&self, mime: &str, data: &str, w: u32, h: u32) {
        {
            let mut i = self.inner.lock().unwrap();
            for e in i.events.iter_mut().rev().filter(|e| e["kind"] == "screenshot").skip(5) {
                e["data"] = "".into();
            }
        }
        self.push(json!({"kind": "screenshot", "mime": mime, "data": data, "w": w, "h": h}));
    }
}

/// The one task slot of this host: a second /agent/start while one runs is refused.
#[derive(Default)]
pub struct Manager {
    cur: Mutex<Option<Arc<Task>>>,
}

pub fn global() -> &'static Manager {
    static M: OnceLock<Manager> = OnceLock::new();
    M.get_or_init(Manager::default)
}

impl Manager {
    pub fn start(&self, def: &AgentDef, mcp: Spawn, prompt: &str, device: &str) -> Result<Arc<Task>, (u16, String)> {
        let mut cur = self.cur.lock().unwrap();
        if cur.as_ref().is_some_and(|t| t.is_busy()) {
            return Err((409, "A task is already running on this computer.".into()));
        }
        if let Some(old) = cur.take() {
            old.close();
        }
        let t = Arc::new(Task {
            id: uuid::Uuid::new_v4().simple().to_string(),
            agent: def.id,
            device: device.into(),
            inner: Mutex::new(Inner { st: St::Starting, events: vec![], next_seq: 0, perms: HashMap::new(), session: None, cancelled: false, last: Instant::now() }),
            cv: Condvar::new(),
            conn: Mutex::new(None),
        });
        *cur = Some(t.clone());
        let (def, prompt, tt) = (def.clone(), prompt.to_string(), t.clone());
        std::thread::spawn(move || tt.boot(def, mcp, prompt));
        Ok(t)
    }

    fn get(&self, id: &str) -> Result<Arc<Task>, (u16, String)> {
        self.cur.lock().unwrap().clone().filter(|t| t.id == id).ok_or((404, "No such task.".into()))
    }

    pub fn running(&self) -> bool {
        self.cur.lock().unwrap().as_ref().is_some_and(|t| t.is_busy())
    }

    /// Stops the current task (Agent mode switched off).
    pub fn stop(&self) {
        if let Some(t) = self.cur.lock().unwrap().take() {
            t.close();
        }
    }

    /// A screenshot our MCP just took for the running agent.
    pub fn screenshot(&self, mime: &str, data: &str, w: u32, h: u32) {
        let t = self.cur.lock().unwrap().clone().filter(|t| t.is_busy());
        if let Some(t) = t {
            t.thumb(mime, data, w, h);
        }
    }

    /// The /agent/<op> endpoints (the caller has been checked: owner, Agent mode on). `agents` are the detected ones;
    /// `peer` names the device when the phone doesn't.
    pub fn call(&self, op: &str, body: &Value, agents: &[AgentDef], mcp: Spawn, peer: &str) -> (u16, Value) {
        let text = |k: &str| body[k].as_str().unwrap_or("").trim().to_string();
        let res: Result<Value, (u16, String)> = (|| match op {
            "start" => {
                let prompt = text("prompt");
                if prompt.is_empty() || prompt.chars().count() > MAX_PROMPT {
                    return Err((400, "Write the task in plain words (not empty, under 8000 characters).".into()));
                }
                let def = agents.iter().find(|a| a.id == text("agent")).ok_or((400, "That agent isn't installed here.".into()))?;
                let device: String = Some(text("device")).filter(|d| !d.is_empty()).unwrap_or_else(|| peer.to_string()).chars().take(64).collect();
                Ok(json!({"id": self.start(def, mcp, &prompt, &device)?.id}))
            }
            "events" => {
                let t = self.get(&text("id"))?;
                let wait = body["wait_s"].as_f64().unwrap_or(25.0).clamp(0.0, 25.0);
                Ok(Value::Array(t.events(body["since"].as_u64().unwrap_or(0), Duration::from_secs_f64(wait))))
            }
            "reply" => {
                let prompt = text("prompt");
                if prompt.is_empty() || prompt.chars().count() > MAX_PROMPT {
                    return Err((400, "Write a message (not empty, under 8000 characters).".into()));
                }
                self.get(&text("id"))?.reply(&prompt).map(|_| json!({"ok": true}))
            }
            "permission" => match self.get(&text("id"))?.permission(&text("request_id"), body["allow"] == true) {
                true => Ok(json!({"ok": true})),
                false => Err((404, "That question was already answered.".into())),
            },
            "cancel" => {
                self.get(&text("id"))?.cancel();
                Ok(json!({"ok": true}))
            }
            _ => Err((404, "not found".into())),
        })();
        match res {
            Ok(v) => (200, v),
            Err((c, m)) => (c, json!({"error": m})),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mcp() -> Spawn {
        Spawn { program: "solinear".into(), args: vec!["mcp".into(), "--self".into()], env: vec![] }
    }

    /// Everything until the turn ends (done or error), through the long-poll, checking the order as it goes.
    fn drain(t: &Task, since: &mut u64) -> Vec<Value> {
        let mut all = vec![];
        for _ in 0..40 {
            for e in t.events(*since, Duration::from_millis(500)) {
                assert_eq!(e["seq"].as_u64().unwrap(), *since + 1, "events come in order without gaps");
                *since += 1;
                let end = matches!(e["kind"].as_str(), Some("done" | "error"));
                all.push(e);
                if end {
                    return all;
                }
            }
        }
        panic!("the turn didn't end: {all:?}");
    }

    fn kinds(v: &[Value]) -> Vec<&str> {
        v.iter().map(|e| e["kind"].as_str().unwrap()).collect()
    }

    #[test]
    fn updates_map_to_phone_events() {
        let text = map_update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}));
        assert_eq!(text, [json!({"kind": "text", "text": "hi"})]);
        let tool = map_update(&json!({"sessionUpdate": "tool_call", "toolCallId": "a", "title": "x".repeat(300), "status": "in_progress", "kind": "execute"}));
        assert_eq!((tool[0]["id"].clone(), tool[0]["title"].as_str().unwrap().len(), tool[0]["status"].clone()), (json!("a"), 120, json!("in_progress")));
        let upd = map_update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "a", "status": "completed"}));
        assert!(upd[0].get("title").is_none() && upd[0]["status"] == "completed");
        for k in ["agent_thought_chunk", "plan", "usage_update", "available_commands_update"] {
            assert!(map_update(&json!({"sessionUpdate": k, "content": {"type": "text", "text": "t"}})).is_empty());
        }
    }

    #[test]
    fn permission_answers_pick_the_matching_option() {
        let o = |a: &str, b: &str| (a.to_string(), b.to_string());
        let opts = [o("always", "allow_always"), o("once", "allow_once"), o("no", "reject_once")];
        assert_eq!(pick_option(&opts, true).as_deref(), Some("once"));
        assert_eq!(pick_option(&opts, false).as_deref(), Some("no"));
        assert_eq!(pick_option(&[o("always", "allow_always")], false), None); // nothing to reject with: cancel
    }

    #[test]
    fn a_task_streams_in_order_and_takes_a_follow_up() {
        let m = Manager::default();
        let agents = [super::super::fake_agent::def()];
        let (c, v) = m.call("start", &json!({"agent": "fake", "prompt": "hi", "device": "Pixel"}), &agents, mcp(), "100.1.1.1");
        assert_eq!(c, 200);
        let t = m.get(v["id"].as_str().unwrap()).unwrap();
        assert_eq!(t.device, "Pixel");
        let mut since = 0;
        let ev = drain(&t, &mut since);
        assert_eq!(kinds(&ev), ["text", "text", "tool", "tool", "done"]);
        assert_eq!((ev[0]["text"].as_str(), ev[4]["stop_reason"].as_str()), (Some("Hello "), Some("end_turn")));
        // nothing new: the long poll waits, then returns an empty list
        assert!(t.events(since, Duration::from_millis(200)).is_empty());
        for _ in 0..50 {
            if !t.is_busy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(m.call("reply", &json!({"id": t.id, "prompt": "again"}), &agents, mcp(), "").0, 200);
        assert_eq!(kinds(&drain(&t, &mut since)), ["text", "text", "tool", "tool", "done"]);
        t.close();
    }

    #[test]
    fn one_task_at_a_time_and_bad_input() {
        let m = Manager::default();
        let agents = [super::super::fake_agent::def()];
        assert_eq!(m.call("start", &json!({"agent": "nope", "prompt": "x"}), &agents, mcp(), "").0, 400);
        assert_eq!(m.call("start", &json!({"agent": "fake", "prompt": "  "}), &agents, mcp(), "").0, 400);
        assert_eq!(m.call("events", &json!({"id": "zz"}), &agents, mcp(), "").0, 404);
        let (_, v) = m.call("start", &json!({"agent": "fake", "prompt": "slow"}), &agents, mcp(), "");
        assert_eq!(m.call("start", &json!({"agent": "fake", "prompt": "second"}), &agents, mcp(), "").0, 409);
        let t = m.get(v["id"].as_str().unwrap()).unwrap();
        // stop: the agent ends its turn as cancelled
        let mut since = 0;
        loop {
            let e = t.events(since, Duration::from_millis(500));
            since += e.len() as u64;
            if e.iter().any(|e| e["kind"] == "tool" && e["status"] == "completed") {
                break;
            }
        }
        assert_eq!(m.call("cancel", &json!({"id": t.id}), &agents, mcp(), "").0, 200);
        let ev = drain(&t, &mut since);
        assert_eq!(ev.last().unwrap()["stop_reason"], "cancelled");
        t.close();
    }

    #[test]
    fn a_permission_question_waits_for_the_phone() {
        let m = Manager::default();
        let agents = [super::super::fake_agent::def()];
        let (_, v) = m.call("start", &json!({"agent": "fake", "prompt": "please ask"}), &agents, mcp(), "");
        let t = m.get(v["id"].as_str().unwrap()).unwrap();
        let mut since = 0;
        let q = loop {
            let e = t.events(since, Duration::from_millis(500));
            since += e.len() as u64;
            if let Some(q) = e.iter().find(|e| e["kind"] == "permission") {
                break q.clone();
            }
        };
        assert_eq!((q["title"].as_str(), q["options"].as_array().unwrap().len()), (Some("Run: del x"), 2));
        // never auto-approved: no `done` while it is parked
        assert!(t.events(since, Duration::from_millis(300)).iter().all(|e| e["kind"] != "done"));
        let rid = q["request_id"].as_str().unwrap();
        assert_eq!(m.call("permission", &json!({"id": t.id, "request_id": rid, "allow": false}), &agents, mcp(), "").0, 200);
        assert_eq!(m.call("permission", &json!({"id": t.id, "request_id": rid, "allow": true}), &agents, mcp(), "").0, 404); // once only
        let ev = drain(&t, &mut since);
        assert!(ev.iter().any(|e| e["text"] == "answer:no"), "{ev:?}");
        t.close();
    }
}
