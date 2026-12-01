//! JSON-RPC 2.0 framing for ACP over stdio: one JSON object per line. A message with a `method` is never a
//! response, whatever its id (agent requests and our requests have separate id spaces).
// Parts of this file are adapted from Potato Workspace (Potato-dev-inc), MIT licensed:
//   packages/app/src-tauri/crates/pm-core/src/acp (wire.rs, conn.rs, handshake.rs, config.rs, tui/*/acp.toml).
// MIT License. Copyright (c) Potato-dev-inc. Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to
// the following conditions: The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND.
use serde_json::{json, Value};
use std::io::{self, BufRead};

/// The longest line read; a longer one is skipped to its end so one huge frame cannot grow memory.
pub const MAX_LINE: usize = 8 << 20;

#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    Request { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
    Response { id: Value, outcome: Result<Value, String> },
}

/// One line (no newline). None for anything that is not a JSON-RPC object (an agent's stray log line).
pub fn parse_line(line: &[u8]) -> Option<Inbound> {
    let v: Value = serde_json::from_slice(line).ok()?;
    let o = v.as_object()?;
    let params = o.get("params").cloned().unwrap_or(Value::Null);
    match (o.get("method").and_then(Value::as_str), o.get("id")) {
        (Some(m), Some(id)) if !id.is_null() => Some(Inbound::Request { id: id.clone(), method: m.into(), params }),
        (Some(m), _) => Some(Inbound::Notification { method: m.into(), params }),
        (None, Some(id)) => {
            let outcome = match o.get("error") {
                Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("agent error").to_string()),
                None => Ok(o.get("result").cloned().unwrap_or(Value::Null)),
            };
            Some(Inbound::Response { id: id.clone(), outcome })
        }
        _ => None,
    }
}

/// Next line without its newline; None at end of input. Over-long lines come back empty (and are skipped by parse_line).
pub fn read_line<R: BufRead>(r: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut over = false;
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Ok(if line.is_empty() && !over { None } else { Some(if over { vec![] } else { line }) });
        }
        let (take, done) = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => (i, true),
            None => (buf.len(), false),
        };
        if !over {
            if line.len() + take > max {
                over = true;
                line = vec![];
            } else {
                line.extend_from_slice(&buf[..take]);
            }
        }
        r.consume(take + done as usize);
        if done {
            return Ok(Some(if over { vec![] } else { line }));
        }
    }
}

pub fn request_line(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

pub fn notification_line(method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string()
}

/// The answer to a request the agent sent; `id` is echoed exactly as received.
pub fn result_line(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

pub fn error_line(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_shapes_and_stray_lines() {
        assert!(matches!(parse_line(br#"{"jsonrpc":"2.0","id":3,"result":{"a":1}}"#), Some(Inbound::Response { outcome: Ok(_), .. })));
        assert!(matches!(parse_line(br#"{"id":3,"error":{"code":-1,"message":"no"}}"#), Some(Inbound::Response { outcome: Err(m), .. }) if m == "no"));
        // an agent request whose id equals one of ours is still a request
        assert!(matches!(parse_line(br#"{"id":1,"method":"session/request_permission","params":{}}"#), Some(Inbound::Request { .. })));
        assert!(matches!(parse_line(br#"{"method":"session/update","params":{}}"#), Some(Inbound::Notification { .. })));
        assert_eq!(parse_line(b"running 1 test"), None);
        assert_eq!(parse_line(b"[1]"), None);
    }

    #[test]
    fn framing_round_trip_and_cap() {
        let l = request_line(7, "session/new", json!({"cwd": "/"}));
        assert!(!l.contains('\n'));
        assert!(matches!(parse_line(l.as_bytes()), Some(Inbound::Request { id, .. }) if id == json!(7)));
        let mut r = io::Cursor::new(b"ab\n0123456789\nlast".to_vec());
        assert_eq!(read_line(&mut r, 4).unwrap(), Some(b"ab".to_vec()));
        assert_eq!(read_line(&mut r, 4).unwrap(), Some(vec![])); // too long: skipped, stream stays in sync
        assert_eq!(read_line(&mut r, 8).unwrap(), Some(b"last".to_vec()));
        assert_eq!(read_line(&mut r, 8).unwrap(), None);
    }
}
