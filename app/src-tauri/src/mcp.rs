//! `solinear mcp`: an MCP server (JSON-RPC over stdio) so an AI agent on this computer (e.g. Claude Code) can
//! see and use the owner's other computers that allow it (control.rs on each). It starts no network of its own:
//! it asks the running Solinear, through the loopback endpoint named in control.json (App::publish_control).
//!
//! Add it to Claude Code with: claude mcp add solinear -- "<path to solinear>" mcp
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::Duration;

const PROTOCOL: &str = "2025-06-18";

/// The running Solinear's control endpoint.
pub trait Ctl {
    fn call(&self, name: &str, args: Value) -> Result<Value, String>;
}

struct Local;

impl Ctl for Local {
    fn call(&self, name: &str, args: Value) -> Result<Value, String> {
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
    json!([
        {"name": "list_hosts", "description": "Lists the owner's other computers that Solinear can reach, with whether each allows AI control (Solinear settings on that computer → AI control).",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "screenshot", "description": "Takes a picture of the computer's screen (the one it streams). Coordinates for act are pixels of this picture.",
         "inputSchema": {"type": "object", "properties": {"host": host}}},
        {"name": "act", "description": "Clicks, types and presses keys on the computer. An array of 1 to 24 actions, run in order. Each action has a \"kind\":\n- click: {kind:\"click\", x, y, button?:\"left\"|\"right\"|\"middle\", double?:true}\n- move: {kind:\"move\", x, y}\n- drag: {kind:\"drag\", x, y, to_x, to_y}\n- scroll: {kind:\"scroll\", x, y, direction?:\"up\"|\"down\"|\"left\"|\"right\", amount?:1-20}\n- type: {kind:\"type\", text}\n- key: {kind:\"key\", key:\"Return\" or \"ctrl+c\", modifiers?:[\"ctrl\",\"alt\",\"shift\",\"super\"]} (super = Win key / Cmd)\n- wait: {kind:\"wait\", ms}\nx and y are pixels of the latest screenshot (top-left is 0,0).",
         "inputSchema": {"type": "object", "required": ["actions"], "properties": {"host": host,
            "actions": {"type": "array", "minItems": 1, "maxItems": 24, "items": {"type": "object", "required": ["kind"], "properties": {"kind": {"type": "string"}}}},
            "screenshot": {"type": "boolean", "description": "Also return a fresh screenshot after the actions."}}}},
        {"name": "run", "description": "Runs a shell command on the computer (cmd on Windows, where it runs as administrator; sh on a Mac) and returns exit_code, stdout and stderr. Only if that computer also allows commands.",
         "inputSchema": {"type": "object", "required": ["command"], "properties": {"host": host, "command": {"type": "string"},
            "timeout_sec": {"type": "number", "description": "Seconds, at most 25. Default 20."}}}},
    ])
}

/// The host a tool call names: by IP or name (any case); with none named, the only host allowing AI control.
fn pick(ctl: &dyn Ctl, want: Option<&str>) -> Result<String, String> {
    let hosts = ctl.call("ai_hosts", json!({}))?;
    let hosts = hosts.as_array().cloned().unwrap_or_default();
    let found: Vec<&Value> = match want {
        Some(w) => hosts.iter().filter(|h| h["ip"] == w || h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(w))).collect(),
        None => hosts.iter().filter(|h| h["ai_control"] == true).collect(),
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

fn call_tool(ctl: &dyn Ctl, name: &str, a: &Value) -> Result<Vec<Value>, String> {
    let text = |v: &Value| json!({"type": "text", "text": v.to_string()});
    if name == "list_hosts" {
        return Ok(vec![text(&ctl.call("ai_hosts", json!({}))?)]);
    }
    let ip = pick(ctl, a["host"].as_str())?;
    let ai = |op: &str, body: Value| ctl.call("ai_call", json!({"ip": ip, "op": op, "body": body}));
    match name {
        "screenshot" => {
            let v = ai("screenshot", json!({}))?;
            Ok(vec![image(&v), json!({"type": "text", "text": format!("{}x{} screenshot of {}", v["width"], v["height"], v["screen"])})])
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

pub fn run() {
    let stdout = std::io::stdout();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&Local, &msg),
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
                "ai_hosts" => Ok(json!([{"name": "REN", "ip": "100.1.1.1", "os": "windows", "ai_control": true},
                                        {"name": "Mac", "ip": "100.2.2.2", "os": "mac", "ai_control": false}])),
                _ if args["op"] == "screenshot" => Ok(json!({"image": "AAAA", "mime": "image/png", "width": 1366, "height": 768, "screen": "Display 1"})),
                _ => Ok(json!({"ok": true})),
            }
        }
    }

    fn call(f: &Fake, name: &str, args: Value) -> Value {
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
        assert_eq!(names, ["list_hosts", "screenshot", "act", "run"]);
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
}
