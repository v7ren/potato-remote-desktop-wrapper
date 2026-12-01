//! A small fake ACP agent for tests: the test program starts itself again as the agent (the idea of Potato Workspace's
//! fake_agent.rs, MIT). Prompts containing "ask" raise a permission question, "slow" wait for a cancel.
use super::conn::Spawn;
use super::AgentDef;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

pub const ENV: &str = "SOLINEAR_FAKE_ACP";

pub fn def() -> AgentDef {
    AgentDef {
        id: "fake",
        label: "Fake",
        spawn: Spawn {
            program: std::env::current_exe().unwrap(),
            args: ["--exact", "acp::fake_agent::tests::child_entry", "--nocapture", "--test-threads=1"].map(String::from).to_vec(),
            env: vec![(ENV.into(), "1".into())],
        },
        meta: None,
    }
}

fn send(v: Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

fn chunk(t: &str) {
    send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}}}}));
}

fn next(lines: &mut impl Iterator<Item = String>) -> Option<Value> {
    lines.find_map(|l| serde_json::from_str::<Value>(&l).ok())
}

pub fn child_main() {
    println!(); // the test harness has just printed "test ... " without a newline: don't glue our first message to it
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines().map_while(Result::ok);
    while let Some(m) = next(&mut lines) {
        let id = m["id"].clone();
        match m["method"].as_str() {
            Some("initialize") => send(json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1, "agentCapabilities": {}}})),
            Some("session/new") => send(json!({"jsonrpc": "2.0", "id": id, "result": {"sessionId": "s1"}})),
            Some("session/prompt") => {
                let text = m["params"]["prompt"][0]["text"].as_str().unwrap_or("").to_string();
                chunk("Hello ");
                chunk("world");
                send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Taking a screenshot", "status": "in_progress"}}}));
                send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"}}}));
                let mut stop = "end_turn";
                if text.contains("ask") {
                    send(json!({"jsonrpc": "2.0", "id": 1, "method": "session/request_permission", "params": {"sessionId": "s1",
                        "toolCall": {"toolCallId": "t2", "title": "Run: del x"},
                        "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"}, {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}}));
                    while let Some(r) = next(&mut lines) {
                        if r["method"].is_null() && r["id"] == json!(1) {
                            chunk(&format!("answer:{}", r["result"]["outcome"]["optionId"].as_str().unwrap_or("cancelled")));
                            break;
                        }
                    }
                }
                if text.contains("slow") {
                    while let Some(r) = next(&mut lines) {
                        if r["method"] == "session/cancel" {
                            stop = "cancelled";
                            break;
                        }
                    }
                }
                send(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": stop}}));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    /// Not a test when run normally; as a child of another test (the env set) it is the agent.
    #[test]
    fn child_entry() {
        if std::env::var(super::ENV).is_ok() {
            super::child_main();
            std::process::exit(0);
        }
    }
}
