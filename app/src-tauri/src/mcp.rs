//! `solinear mcp`: an MCP server (JSON-RPC over stdio) so an AI agent on this computer (e.g. Claude Code) can
//! see and use the owner's other computers that allow it (control.rs on each). It starts no network of its own:
//! it asks the running Solinear, through the loopback endpoint named in control.json (App::publish_control).
//!
//! Add it to Claude Code with: claude mcp add solinear -- "<path to solinear>" mcp
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

const PROTOCOL: &str = "2025-06-18";

/// The running Solinear's control endpoint.
pub trait Ctl: Sync {
    fn call(&self, name: &str, args: Value) -> Result<Value, String>;
}

/// `own`: Agent mode's `mcp --self`: the only computer is this one (ip "self", which the app answers directly).
struct Local {
    own: bool,
}

impl Ctl for Local {
    fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        if self.own && name == "ai_hosts" {
            return Ok(json!([{"name": "this computer", "ip": "self", "os": if cfg!(target_os = "macos") { "mac" } else { "windows" }, "online": true, "ai_control": true}]));
        }
        let not_running = "Solinear isn't running on this computer: open it first.".to_string();
        let f = std::fs::read_to_string(crate::store::data_dir().join("control.json")).map_err(|_| not_running.clone())?;
        let c: Value = serde_json::from_str(&f).map_err(|e| e.to_string())?;
        let a: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(60))).build().into();
        let mut r = a.post(format!("http://127.0.0.1:{}/{name}", c["port"]))
            .header("X-Token", c["token"].as_str().unwrap_or("")).send_json(args).map_err(|_| not_running)?;
        let code = r.status().as_u16();
        let v: Value = r.body_mut().with_config().limit(32 << 20).read_json().map_err(|e| e.to_string())?;
        if code == 200 { Ok(v) } else { Err(v["error"].as_str().unwrap_or("failed").to_string()) }
    }
}

fn tools() -> Value {
    let host = json!({"type": "string", "description": "The computer's name or IP, as list_hosts shows it. May be left out when only one is available."});
    let hosts = json!({"description": "Computers to use: a list of names or IPs, or \"all\". Default all.", "anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]});
    let window = json!({"type": "string", "description": "Part of a window's title, to use that window instead of the front one."});
    json!([
        {"name": "list_hosts", "description": "Lists the owner's other computers that Solinear knows, with whether each is online and allows AI control (Solinear settings on that computer → AI control).",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "screenshot", "description": "Takes a picture of the computer's screen (the one it streams). Coordinates for act are pixels of this picture.",
         "inputSchema": {"type": "object", "properties": {"host": host}}},
        {"name": "act", "description": "Clicks, types and presses keys on the computer. An array of 1 to 24 actions, run in order. Each action has a \"kind\":\n- click: {kind:\"click\", x, y, button?:\"left\"|\"right\"|\"middle\", double?:true}\n- move: {kind:\"move\", x, y}\n- drag: {kind:\"drag\", x, y, to_x, to_y}\n- scroll: {kind:\"scroll\", x, y, direction?:\"up\"|\"down\"|\"left\"|\"right\", amount?:1-20}\n- type: {kind:\"type\", text}\n- key: {kind:\"key\", key:\"Return\" or \"ctrl+c\", modifiers?:[\"ctrl\",\"alt\",\"shift\",\"super\"]} (super = Win key / Cmd)\n- wait: {kind:\"wait\", ms}\nx and y are pixels of the latest screenshot (top-left is 0,0).",
         "inputSchema": {"type": "object", "required": ["actions"], "properties": {"host": host,
            "actions": {"type": "array", "minItems": 1, "maxItems": 24, "items": {"type": "object", "required": ["kind"], "properties": {"kind": {"type": "string"}}}},
            "screenshot": {"type": "boolean", "description": "Also return a fresh screenshot after the actions."}}}},
        {"name": "run", "description": "Runs a shell command on the computer (cmd on Windows, where it runs as administrator; sh on a Mac) and returns exit_code, stdout and stderr. Only if that computer also allows commands. With hosts (a list of names, or \"all\") it runs on each of those in parallel and returns one row per computer: status ok / failed / skipped, exit code, output.",
         "inputSchema": {"type": "object", "required": ["command"], "properties": {"host": host, "hosts": hosts, "command": {"type": "string"},
            "timeout_sec": {"type": "number", "description": "Seconds, at most 25. Default 20."}}}},
        {"name": "run_all", "description": "For commands that take a while (installs, updates): starts the command as a job on many computers at once, waits up to about 50 seconds, and returns one row per computer: finished ones with exit code and output, the rest as running with a job_id for job_status. Offline computers and ones that don't allow AI control are listed as skipped, with the reason.",
         "inputSchema": {"type": "object", "required": ["command"], "properties": {"hosts": hosts, "command": {"type": "string"}, "timeout_s": {"type": "number", "description": "How long the job may run, at most 1800. Default 600."}}}},
        {"name": "job_status", "description": "Checks a job started by run_all or find_file: running, or its exit code and output. A job is lost if Solinear restarted on that computer.",
         "inputSchema": {"type": "object", "required": ["host", "id"], "properties": {"host": host, "id": {"type": "string"}}}},
        {"name": "find_file", "description": "Looks for a file by name on the owner's computers (Windows: their user folder; Mac: Spotlight). Wildcards * are fine. Returns the paths per computer, up to the first 32 KB. Slow searches come back as running with a job_id for job_status.",
         "inputSchema": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}, "hosts": hosts}}},
        {"name": "ui_tree", "description": "Lists the named things on the computer's front window (buttons, fields, menus...) from its accessibility tree: id, role, name and bounds in screenshot pixels. More reliable than guessing pixels from a screenshot; ids are only good until the window changes.",
         "inputSchema": {"type": "object", "properties": {"host": host, "max_depth": {"type": "number", "description": "How deep to list (default all)."}, "window": window}}},
        {"name": "ui_click", "description": "Clicks an element of the front window, by id from ui_tree or by name (any case; exact beats partial), optionally narrowed by role.",
         "inputSchema": {"type": "object", "properties": {"host": host, "id": {"type": "number"}, "name": {"type": "string"}, "role": {"type": "string"}, "window": window}}},
        {"name": "ui_type", "description": "Clicks an element (a text field) by id or name, then types text into it, after what is already there.",
         "inputSchema": {"type": "object", "required": ["text"], "properties": {"host": host, "id": {"type": "number"}, "name": {"type": "string"}, "role": {"type": "string"}, "text": {"type": "string"}, "window": window}}},
        {"name": "ui_find", "description": "Finds elements of the front window whose name contains the text, with their bounds in screenshot pixels.",
         "inputSchema": {"type": "object", "required": ["text"], "properties": {"host": host, "text": {"type": "string"}, "window": window}}},
        {"name": "wait_for", "description": "Waits until an element whose name contains the text shows up in the front window (checked every second), and returns it. Fails after timeout_s.",
         "inputSchema": {"type": "object", "required": ["text"], "properties": {"host": host, "text": {"type": "string"}, "timeout_s": {"type": "number", "description": "At most 50. Default 10."}, "window": window}}},
        {"name": "zoom", "description": "A close-up of part of the screen at its real resolution, for small text. x, y, w, h are pixels of the latest screenshot.",
         "inputSchema": {"type": "object", "required": ["x", "y", "w", "h"], "properties": {"host": host, "x": {"type": "number"}, "y": {"type": "number"}, "w": {"type": "number"}, "h": {"type": "number"}}}},
    ])
}

fn is_host(h: &Value, w: &str) -> bool {
    h["ip"] == w || h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(w))
}

fn all_hosts(ctl: &dyn Ctl) -> Result<Vec<Value>, String> {
    Ok(ctl.call("ai_hosts", json!({}))?.as_array().cloned().unwrap_or_default())
}

/// The host a tool call names: by IP or name (any case); with none named, the only online host allowing AI control.
fn pick(ctl: &dyn Ctl, want: Option<&str>) -> Result<String, String> {
    let hosts = all_hosts(ctl)?;
    let found: Vec<&Value> = match want {
        Some(w) => hosts.iter().filter(|h| h["online"] == true && is_host(h, w)).collect(),
        None => hosts.iter().filter(|h| h["online"] == true && h["ai_control"] == true).collect(),
    };
    match found.as_slice() {
        [h] => Ok(h["ip"].as_str().unwrap_or("").to_string()),
        [] if want.is_some() => Err(format!("No computer called {} is online. list_hosts shows the ones that are.", want.unwrap_or(""))),
        [] => Err("No computer allows AI control. Turn it on in Solinear's settings on that computer.".into()),
        _ => Err("More than one computer is available: say which with host.".into()),
    }
}

fn image(v: &Value) -> Value {
    json!({"type": "image", "data": v["image"], "mimeType": v["mime"].as_str().unwrap_or("image/png")})
}


/// Which computers a fleet call means (`want`: "all", one name, a list of names, or absent = all), as
/// (those to use, rows for those skipped and why). Only online computers that allow AI control are used.
fn split_hosts(hosts: &[Value], want: &Value) -> (Vec<Value>, Vec<Value>) {
    let names: Option<Vec<&str>> = match want {
        Value::Array(a) => Some(a.iter().filter_map(Value::as_str).collect()),
        Value::String(s) if !s.eq_ignore_ascii_case("all") => Some(vec![s]),
        _ => None,
    };
    let (mut chosen_hosts, mut skipped) = (vec![], vec![]);
    let chosen: Vec<&Value> = match &names {
        None => hosts.iter().collect(),
        Some(n) => n.iter().filter_map(|w| {
            let h = hosts.iter().find(|h| is_host(h, w));
            if h.is_none() {
                skipped.push(json!({"host": w, "status": "skipped", "reason": "no computer by that name"}));
            }
            h
        }).collect(),
    };
    for h in chosen {
        let why = if h["online"] != true { Some("offline") } else if h["ai_control"] != true { Some("AI control is off on that computer") } else { None };
        match why {
            Some(r) => skipped.push(json!({"host": h["name"], "ip": h["ip"], "status": "skipped", "reason": r})),
            None => chosen_hosts.push(h.clone()),
        }
    }
    (chosen_hosts, skipped)
}

/// A computer's row of the results table: status ok / failed / running / lost, exit code, output. `no_match_ok`:
/// exit code 1 with no output is a search that found nothing, not a failure.
fn row(h: &Value, res: Result<Value, String>, no_match_ok: bool) -> Value {
    let mut r = json!({"host": h["name"], "ip": h["ip"]});
    match res {
        Err(e) => {
            r["status"] = "failed".into();
            r["error"] = e.into();
        }
        Ok(v) if v["lost"] == true => {
            r["status"] = "lost".into();
            r["error"] = v["error"].clone();
        }
        Ok(v) if v["done"] == false => r["status"] = "running".into(),
        Ok(v) => {
            let out = if v["stdout_tail"].is_null() { &v["stdout"] } else { &v["stdout_tail"] };
            let err = if v["stderr_tail"].is_null() { &v["stderr"] } else { &v["stderr_tail"] };
            let code = v["exit_code"].as_i64();
            let ok = code == Some(0) || (no_match_ok && code == Some(1) && out.as_str().is_none_or(|s| s.trim().is_empty()));
            r["status"] = if ok { "ok" } else { "failed" }.into();
            r["exit_code"] = v["exit_code"].clone();
            r["stdout"] = out.clone();
            r["stderr"] = err.clone();
            if v["timed_out"] == true {
                r["error"] = "timed out".into();
            } else if !v["error"].is_null() {
                r["error"] = v["error"].clone();
            }
        }
    }
    r
}

/// The rows plus a one-line count, e.g. "2 ok, 1 failed, 1 skipped".
fn table(mut rows: Vec<Value>) -> Value {
    rows.sort_by_key(|r| r["host"].as_str().unwrap_or("").to_lowercase());
    let n = |s: &str| rows.iter().filter(|r| r["status"] == s).count();
    let summary: Vec<String> = ["ok", "failed", "running", "lost", "skipped"].iter().filter(|s| n(s) > 0).map(|s| format!("{} {s}", n(s))).collect();
    json!({"summary": if summary.is_empty() { "no computers".to_string() } else { summary.join(", ") }, "results": rows})
}

/// `f` on every item at once.
fn fan<A: Sync, T: Send>(items: &[A], f: impl Fn(&A) -> T + Sync) -> Vec<T> {
    std::thread::scope(|s| {
        let spawned: Vec<_> = items.iter().map(|i| s.spawn(|| f(i))).collect();
        spawned.into_iter().map(|h| h.join().expect("fan-out thread")).collect()
    })
}

/// One AI request to a host. A host asking its owner's phone first answers `{pending: id}`: wait for the answer
/// (the host runs exactly what it stored), at most `APPROVAL_WAIT`.
fn ai_op(ctl: &dyn Ctl, ip: &Value, op: &str, body: Value) -> Result<Value, String> {
    ai_op_wait(ctl, ip, op, body, APPROVAL_WAIT, Duration::from_secs(2))
}
const APPROVAL_WAIT: Duration = Duration::from_secs(150); // 60 s to answer + the command's own 25 s
fn ai_op_wait(ctl: &dyn Ctl, ip: &Value, op: &str, body: Value, budget: Duration, step: Duration) -> Result<Value, String> {
    let v = ctl.call("ai_call", json!({"ip": ip, "op": op, "body": body}))?;
    let Some(id) = v["pending"].as_str() else { return Ok(v) };
    let end = Instant::now() + budget;
    loop {
        std::thread::sleep(step);
        let s = ctl.call("approve_status", json!({"ip": ip, "id": id}))?;
        match s["state"].as_str().unwrap_or("") {
            "done" if s["status"] == 200 => return Ok(s["result"].clone()),
            "done" => return Err(s["result"]["error"].as_str().unwrap_or("failed").to_string()),
            "denied" => return Err("Denied: the owner said no on their phone or PC. Do not retry.".into()),
            "expired" => return Err("Nobody approved it within 60 s, so it was not run.".into()),
            _ if Instant::now() >= end => return Err("Still waiting for the owner's approval; it was not run.".into()),
            _ => {}
        }
    }
}

/// `run` on several computers at once.
fn run_hosts(ctl: &dyn Ctl, a: &Value) -> Result<Value, String> {
    let command = a["command"].as_str().filter(|c| !c.trim().is_empty()).ok_or("command missing")?;
    let (hosts, mut rows) = split_hosts(&all_hosts(ctl)?, &a["hosts"]);
    let secs = a["timeout_sec"].as_f64().map_or(20, |t| t.round() as u64);
    rows.extend(fan(&hosts, |h| row(h, ai_op(ctl, &h["ip"], "run", json!({"command": command, "timeout_sec": secs})), false)));
    Ok(table(rows))
}

/// One computer's job while a fleet call waits on it.
struct Slot {
    host: Value,
    id: Result<String, String>,
    last: Option<Result<Value, String>>,
}

impl Slot {
    fn pending(&self) -> bool {
        self.id.is_ok() && self.last.as_ref().is_none_or(|l| l.as_ref().is_ok_and(|v| v["done"] == false))
    }
}

/// Starts `command(host)` as a job on each computer, waits up to `budget` for them, and returns the table: finished
/// rows with their output, the rest `running` with their job_id.
fn fleet_jobs(ctl: &dyn Ctl, hosts: Vec<Value>, mut rows: Vec<Value>, command: impl Fn(&Value) -> String + Sync, timeout_s: u64,
              no_match_ok: bool, budget: Duration, step: Duration) -> Value {
    let ids = fan(&hosts, |h| ai_op(ctl, &h["ip"], "job/start", json!({"command": command(h), "timeout_s": timeout_s}))
        .map(|v| v["id"].as_str().unwrap_or("").to_string()));
    let mut slots: Vec<Slot> = hosts.into_iter().zip(ids).map(|(host, id)| Slot { host, id, last: None }).collect();
    let end = Instant::now() + budget;
    while slots.iter().any(Slot::pending) {
        let polled = fan(&slots, |s| s.pending().then(|| ai_op(ctl, &s.host["ip"], "job/poll", json!({"id": s.id.clone().unwrap_or_default()}))));
        for (s, p) in slots.iter_mut().zip(polled) {
            s.last = p.or(s.last.take());
        }
        if Instant::now() >= end || !slots.iter().any(Slot::pending) {
            break;
        }
        std::thread::sleep(step);
    }
    rows.extend(slots.into_iter().map(|s| match (&s.id, s.last) {
        (Err(e), _) => row(&s.host, Err(e.clone()), no_match_ok),
        (Ok(id), last) => {
            let mut r = row(&s.host, last.unwrap_or(Ok(json!({"done": false}))), no_match_ok);
            r["job_id"] = id.clone().into();
            r
        }
    }));
    table(rows)
}

const JOB_WAIT: Duration = Duration::from_secs(50);

/// A file name safe to put in a command: letters, digits, space and . _ - * ( ) only.
fn safe_name(n: &str) -> Result<&str, String> {
    let n = n.trim();
    if n.is_empty() || n.chars().count() > 100 || !n.chars().all(|c| c.is_alphanumeric() || " ._-*()".contains(c)) {
        return Err("name: up to 100 letters, digits, spaces and . _ - * ( ) (the * is a wildcard)".into());
    }
    Ok(n)
}

/// The fixed search command for a computer's OS (a safe_name only).
fn find_command(os: &str, name: &str) -> String {
    if os == "mac" {
        format!("mdfind -name \"{name}\" | head -n 50")
    } else {
        let pattern = if name.contains('*') { name.to_string() } else { format!("*{name}*") };
        format!("where /r \"%USERPROFILE%\" \"{pattern}\"")
    }
}

fn call_tool(ctl: &dyn Ctl, name: &str, a: &Value) -> Result<Vec<Value>, String> {
    let text = |v: &Value| json!({"type": "text", "text": v.to_string()});
    match name {
        "list_hosts" => return Ok(vec![text(&json!(all_hosts(ctl)?))]),
        "run" if !a["hosts"].is_null() => return Ok(vec![text(&run_hosts(ctl, a)?)]),
        "run_all" => {
            let command = a["command"].as_str().filter(|c| !c.trim().is_empty()).ok_or("command missing")?;
            let (hosts, skipped) = split_hosts(&all_hosts(ctl)?, &a["hosts"]);
            let secs = a["timeout_s"].as_u64().unwrap_or(600).clamp(1, 1800);
            return Ok(vec![text(&fleet_jobs(ctl, hosts, skipped, |_| command.to_string(), secs, false, JOB_WAIT, Duration::from_secs(1)))]);
        }
        "find_file" => {
            let file = safe_name(a["name"].as_str().unwrap_or(""))?;
            let (hosts, skipped) = split_hosts(&all_hosts(ctl)?, &a["hosts"]);
            let cmd = |h: &Value| find_command(h["os"].as_str().unwrap_or(""), file);
            return Ok(vec![text(&fleet_jobs(ctl, hosts, skipped, cmd, 300, true, JOB_WAIT, Duration::from_secs(1)))]);
        }
        _ => {}
    }
    let ip = pick(ctl, a["host"].as_str())?;
    let ai = |op: &str, body: Value| ai_op(ctl, &json!(ip), op, body);
    match name {
        "screenshot" => {
            let v = ai("screenshot", json!({}))?;
            Ok(vec![image(&v), json!({"type": "text", "text": format!("{}x{} screenshot of {} (the screen is {}x{}: one screenshot pixel is {} screen pixels)",
                v["width"], v["height"], v["screen"], v["screen_width"], v["screen_height"], v["scale"])})])
        }
        "zoom" => {
            let v = ai("zoom", json!({"x": a["x"], "y": a["y"], "w": a["w"], "h": a["h"]}))?;
            Ok(vec![image(&v), json!({"type": "text", "text": format!("{}x{} close-up of the screenshot area at {},{} ({} screen pixels per image pixel)", v["width"], v["height"], v["x"], v["y"], v["scale"])})])
        }
        "job_status" => {
            let h = all_hosts(ctl)?.into_iter().find(|h| h["ip"] == ip.as_str()).unwrap_or_default();
            let mut r = row(&h, ai("job/poll", json!({"id": a["id"]})), false);
            r["job_id"] = a["id"].clone();
            Ok(vec![text(&r)])
        }
        "ui_tree" | "ui_click" | "ui_type" | "ui_find" => {
            let mut body = a.clone();
            if let Some(o) = body.as_object_mut() {
                o.remove("host");
            }
            Ok(vec![text(&ai(&name.replacen('_', "/", 1), body)?)])
        }
        "wait_for" => {
            let secs = a["timeout_s"].as_f64().unwrap_or(10.0).clamp(1.0, 50.0);
            let end = Instant::now() + Duration::from_secs_f64(secs);
            loop {
                let v = ai("ui/find", json!({"text": a["text"], "window": a["window"]}))?;
                if v["count"].as_u64().unwrap_or(0) > 0 {
                    return Ok(vec![text(&v)]);
                }
                if Instant::now() >= end {
                    return Err(format!("{} didn't show up within {secs} s", a["text"]));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        "act" => {
            ai("act", json!({"actions": a["actions"]}))?;
            let mut out = vec![json!({"type": "text", "text": "done"})];
            if a["screenshot"] == true {
                std::thread::sleep(Duration::from_millis(400)); // let the screen catch up
                out.push(image(&ai("screenshot", json!({}))?));
            }
            Ok(out)
        }
        "run" => {
            let mut body = json!({"command": a["command"]});
            if let Some(t) = a["timeout_sec"].as_f64() {
                body["timeout_sec"] = (t.round() as u64).into();
            }
            Ok(vec![text(&ai("run", body)?)])
        }
        _ => Err(format!("unknown tool {name}")),
    }
}

/// One JSON-RPC message -> its reply (None for notifications).
pub fn handle(ctl: &dyn Ctl, msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone(); // no id: a notification
    let p = &msg["params"];
    let result = match msg["method"].as_str().unwrap_or("") {
        "initialize" => json!({
            "protocolVersion": p["protocolVersion"].as_str().unwrap_or(PROTOCOL),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "solinear", "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => match call_tool(ctl, p["name"].as_str().unwrap_or(""), &p["arguments"]) {
            Ok(content) => json!({"content": content}),
            Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
        },
        m => return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("unknown method {m}")}})),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

pub fn run(own: bool) {
    let stdout = std::io::stdout();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&Local { own }, &msg),
            Err(_) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}})),
        };
        if let Some(r) = reply {
            let mut out = stdout.lock();
            let _ = writeln!(out, "{r}");
            let _ = out.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Fake(Mutex<Vec<Value>>);

    impl Ctl for Fake {
        fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            self.0.lock().unwrap().push(json!({"name": name, "args": args}));
            match name {
                "ai_hosts" => Ok(json!([{"name": "REN", "ip": "100.1.1.1", "os": "windows", "online": true, "ai_control": true},
                                        {"name": "Mac", "ip": "100.2.2.2", "os": "mac", "online": true, "ai_control": false}])),
                _ if args["op"] == "screenshot" => Ok(json!({"image": "AAAA", "mime": "image/png", "width": 1366, "height": 768, "screen": "Display 1"})),
                _ => Ok(json!({"ok": true})),
            }
        }
    }

    fn call(f: &dyn Ctl, name: &str, args: Value) -> Value {
        handle(f, &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": args}})).unwrap()["result"].clone()
    }

    #[test]
    fn speaks_mcp() {
        let f = Fake(Mutex::default());
        let init = handle(&f, &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(handle(&f, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        let names: Vec<_> = handle(&f, &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap()["result"]["tools"]
            .as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["list_hosts", "screenshot", "act", "run", "run_all", "job_status", "find_file", "ui_tree", "ui_click", "ui_type", "ui_find", "wait_for", "zoom"]);
        assert_eq!(handle(&f, &json!({"jsonrpc": "2.0", "id": 3, "method": "nope"})).unwrap()["error"]["code"], -32601);
    }

    #[test]
    fn tools_reach_the_right_host() {
        let f = Fake(Mutex::default());
        let shot = call(&f, "screenshot", json!({})); // none named: the only one allowing it
        assert_eq!(shot["content"][0]["type"], "image");
        assert_eq!(f.0.lock().unwrap().last().unwrap()["args"]["ip"], "100.1.1.1");
        call(&f, "act", json!({"host": "mac", "actions": [{"kind": "wait"}]}));
        let last = f.0.lock().unwrap().last().unwrap().clone();
        assert_eq!((last["args"]["ip"].as_str(), last["args"]["op"].as_str()), (Some("100.2.2.2"), Some("act")));
        let err = call(&f, "run", json!({"host": "toaster", "command": "dir"}));
        assert_eq!(err["isError"], true);
        let r = call(&f, "run", json!({"host": "100.1.1.1", "command": "dir", "timeout_sec": 5}));
        assert!(r.get("isError").is_none());
        assert_eq!(f.0.lock().unwrap().last().unwrap()["args"]["body"]["timeout_sec"], 5);
    }

    /// Four computers: A ok, B fails, C's job never finishes, D's AI control is off, E is offline.
    struct Fleet;

    impl Ctl for Fleet {
        fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            let ip = args["ip"].as_str().unwrap_or("");
            match (name, args["op"].as_str().unwrap_or("")) {
                ("ai_hosts", _) => Ok(json!([
                    {"name": "A", "ip": "1", "os": "windows", "online": true, "ai_control": true},
                    {"name": "B", "ip": "2", "os": "mac", "online": true, "ai_control": true},
                    {"name": "C", "ip": "3", "os": "windows", "online": true, "ai_control": true},
                    {"name": "D", "ip": "4", "os": "windows", "online": true, "ai_control": false},
                    {"name": "E", "ip": "5", "os": "windows", "online": false, "ai_control": false}])),
                (_, "run") if ip == "2" => Ok(json!({"exit_code": 3, "stdout": "", "stderr": "nope", "timed_out": false})),
                (_, "run") => Ok(json!({"exit_code": 0, "stdout": "hi", "stderr": "", "timed_out": false})),
                (_, "job/start") if ip == "1" && args["body"]["command"].as_str().is_some_and(|c| c.contains("where")) => Err("too old".into()),
                (_, "job/start") => Ok(json!({"id": format!("job{ip}")})),
                (_, "job/poll") if ip == "3" => Ok(json!({"done": false})),
                (_, "job/poll") if ip == "2" => Ok(json!({"done": true, "lost": true, "error": "gone"})),
                (_, "job/poll") => Ok(json!({"done": true, "exit_code": 0, "stdout_tail": "C:\\x.pdf", "stderr_tail": ""})),
                _ => Err("unexpected".into()),
            }
        }
    }

    fn statuses(t: &Value) -> Vec<(String, String)> {
        t["results"].as_array().unwrap().iter().map(|r| (r["host"].as_str().unwrap().into(), r["status"].as_str().unwrap().into())).collect()
    }

    fn table_of(r: &Value) -> Value {
        serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn run_on_many_gives_one_row_each() {
        let t = table_of(&call(&Fleet, "run", json!({"command": "echo hi", "hosts": "all"})));
        let s = |h: &str, st: &str| (h.to_string(), st.to_string());
        assert_eq!(statuses(&t), [s("A", "ok"), s("B", "failed"), s("C", "ok"), s("D", "skipped"), s("E", "skipped")]);
        assert_eq!(t["summary"], "2 ok, 1 failed, 2 skipped");
        assert_eq!(t["results"][1]["stderr"], "nope");
        assert_eq!(t["results"][3]["reason"], "AI control is off on that computer");
        assert_eq!(t["results"][4]["reason"], "offline");
        let some = table_of(&call(&Fleet, "run", json!({"command": "x", "hosts": ["a", "nobody"]})));
        assert_eq!(statuses(&some), [s("A", "ok"), s("nobody", "skipped")]);
        assert_eq!(call(&Fleet, "run", json!({"hosts": "all"}))["isError"], true); // no command
    }

    #[test]
    fn jobs_report_finished_running_lost_and_failed_starts() {
        let hosts = all_hosts(&Fleet).unwrap();
        let (use_, skipped) = split_hosts(&hosts, &json!("all"));
        assert_eq!((use_.len(), skipped.len()), (3, 2));
        let t = fleet_jobs(&Fleet, use_, skipped, |_| "where x".into(), 60, true, Duration::from_millis(60), Duration::from_millis(10));
        let s = |h: &str, st: &str| (h.to_string(), st.to_string());
        assert_eq!(statuses(&t), [s("A", "failed"), s("B", "lost"), s("C", "running"), s("D", "skipped"), s("E", "skipped")]);
        assert_eq!(t["results"][2]["job_id"], "job3"); // the one still running can be asked about later
        assert_eq!(t["results"][0]["error"], "too old");
        let ok = fleet_jobs(&Fleet, vec![hosts[0].clone()], vec![], |_| "echo".into(), 60, false, Duration::from_millis(60), Duration::from_millis(10));
        assert_eq!((ok["results"][0]["status"].as_str(), ok["results"][0]["stdout"].as_str()), (Some("ok"), Some("C:\\x.pdf")));
        let st = table_of(&call(&Fleet, "job_status", json!({"host": "C", "id": "job3"})));
        assert_eq!((st["status"].as_str(), st["job_id"].as_str()), (Some("running"), Some("job3")));
        assert_eq!(row(&hosts[0], Ok(json!({"done": true, "exit_code": 1, "stdout_tail": ""})), true)["status"], "ok"); // nothing found
        assert_eq!(row(&hosts[0], Ok(json!({"done": true, "exit_code": 1, "stdout_tail": ""})), false)["status"], "failed");
    }

    /// A host that asks its owner's phone first: `pending`, then waiting, then the answer.
    struct Asks(Mutex<u32>, &'static str);
    impl Ctl for Asks {
        fn call(&self, name: &str, _args: Value) -> Result<Value, String> {
            let mut n = self.0.lock().unwrap();
            *n += 1;
            match (name, *n) {
                ("ai_call", _) => Ok(json!({"pending": "r1"})),
                (_, 2) => Ok(json!({"state": "pending"})),
                _ => Ok(match self.1 {
                    "done" => json!({"state": "done", "status": 200, "result": {"exit_code": 0}}),
                    s => json!({"state": s}),
                }),
            }
        }
    }
    #[test]
    fn a_pending_run_waits_for_the_owner() {
        let w = |c: &Asks| ai_op_wait(c, &json!("1"), "run", json!({}), Duration::from_secs(5), Duration::from_millis(1));
        assert_eq!(w(&Asks(Mutex::new(0), "done")).unwrap()["exit_code"], 0);
        assert!(w(&Asks(Mutex::new(0), "denied")).unwrap_err().starts_with("Denied"));
        assert!(w(&Asks(Mutex::new(0), "expired")).unwrap_err().contains("60 s"));
        let slow = Asks(Mutex::new(0), "pending");
        assert!(ai_op_wait(&slow, &json!("1"), "run", json!({}), Duration::ZERO, Duration::from_millis(1)).unwrap_err().contains("waiting"));
    }
    #[test]
    fn file_search_uses_fixed_commands() {
        assert!(safe_name("report 2026.pdf").is_ok() && safe_name("*.pdf").is_ok());
        assert!(safe_name("a\" & del x").is_err() && safe_name("").is_err() && safe_name("a;b").is_err());
        assert_eq!(find_command("windows", "tax.pdf"), "where /r \"%USERPROFILE%\" \"*tax.pdf*\"");
        assert_eq!(find_command("mac", "tax.pdf"), "mdfind -name \"tax.pdf\" | head -n 50");
        assert_eq!(call(&Fleet, "find_file", json!({"name": "x\"y"}))["isError"], true);
    }
}
