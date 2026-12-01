//! One agent process and JSON-RPC over its stdio: our requests with their waiting callers, the agent's requests and
//! notifications handed to a Handler on the reader thread.
// Parts of this file are adapted from Potato Workspace (Potato-dev-inc), MIT licensed:
//   packages/app/src-tauri/crates/pm-core/src/acp (wire.rs, conn.rs, handshake.rs, config.rs, tui/*/acp.toml).
// MIT License. Copyright (c) Potato-dev-inc. Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to
// the following conditions: The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND.
use super::wire::{self, Inbound};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// What to start: a program, its arguments and extra environment.
#[derive(Clone, Debug)]
pub struct Spawn {
    pub program: std::path::PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Called on the reader thread: never block in it (park a request and answer later with `Conn::respond`).
pub trait Handler: Send + Sync + 'static {
    fn notification(&self, method: &str, params: Value);
    fn request(&self, conn: &Conn, id: Value, method: &str, params: Value);
    /// The agent's output ended (it exited or was killed).
    fn closed(&self);
}

pub struct Conn {
    stdin: Mutex<Option<std::process::ChildStdin>>,
    child: Mutex<Child>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>,
    dead: AtomicBool,
    stderr: Arc<Mutex<String>>,
}

impl Conn {
    pub fn spawn(spec: &Spawn, h: Arc<dyn Handler>) -> Result<Arc<Conn>, String> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args).envs(spec.env.iter().cloned()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            cmd.current_dir(home); // the agent works from the user's home folder
        }
        crate::store::quiet(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("couldn't start {}: {e}", spec.program.display()))?;
        let (stdin, stdout, mut stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let conn = Arc::new(Conn {
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            next: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
            stderr: Arc::default(),
        });
        let tail = conn.stderr.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while let Some(n) = stderr.as_mut().and_then(|s| s.read(&mut buf).ok()).filter(|n| *n > 0) {
                let mut t = tail.lock().unwrap();
                t.push_str(&String::from_utf8_lossy(&buf[..n]));
                let cut = t.len().saturating_sub(2000);
                if cut > 0 {
                    let at = (cut..t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(t.len());
                    t.drain(..at);
                }
            }
        });
        let c = Arc::downgrade(&conn);
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout.expect("piped"));
            while let Ok(Some(line)) = wire::read_line(&mut r, wire::MAX_LINE) {
                let Some(c) = c.upgrade() else { return };
                match wire::parse_line(&line) {
                    Some(Inbound::Response { id, outcome }) => {
                        if let Some(tx) = id.as_u64().and_then(|n| c.pending.lock().unwrap().remove(&n)) {
                            let _ = tx.send(outcome);
                        }
                    }
                    Some(Inbound::Request { id, method, params }) => h.request(&c, id, &method, params),
                    Some(Inbound::Notification { method, params }) => h.notification(&method, params),
                    None => {}
                }
            }
            if let Some(c) = c.upgrade() {
                c.dead.store(true, Ordering::SeqCst);
                for (_, tx) in c.pending.lock().unwrap().drain() {
                    let _ = tx.send(Err(c.exit_text()));
                }
            }
            h.closed();
        });
        Ok(conn)
    }

    /// Why the agent ended, with the end of its error output (it usually says what to sign in to or install).
    pub fn exit_text(&self) -> String {
        let e = self.stderr.lock().unwrap().trim().to_string();
        let last = e.lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" ");
        if last.is_empty() { "The agent stopped.".into() } else { format!("The agent stopped: {last}") }
    }

    fn write(&self, line: String) -> Result<(), String> {
        let mut g = self.stdin.lock().unwrap();
        let w = g.as_mut().ok_or("The agent stopped.")?;
        writeln!(w, "{line}").and_then(|_| w.flush()).map_err(|_| self.exit_text())
    }

    /// Sends a request and waits for its answer; None = no limit (a prompt runs until it ends or is cancelled).
    pub fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        if self.dead.load(Ordering::SeqCst) {
            self.pending.lock().unwrap().remove(&id);
            return Err(self.exit_text());
        }
        if let Err(e) = self.write(wire::request_line(id, method, params)) {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        let got = match timeout {
            Some(t) => rx.recv_timeout(t).map_err(|_| format!("The agent didn't answer {method}.")),
            None => rx.recv().map_err(|_| self.exit_text()),
        };
        if got.is_err() {
            self.pending.lock().unwrap().remove(&id);
        }
        got?
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.write(wire::notification_line(method, params));
    }

    pub fn respond(&self, id: &Value, result: Value) {
        let _ = self.write(wire::result_line(id, result));
    }

    pub fn respond_error(&self, id: &Value, code: i64, msg: &str) {
        let _ = self.write(wire::error_line(id, code, msg));
    }

    pub fn kill(&self) {
        *self.stdin.lock().unwrap() = None;
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `initialize`: protocol v1, no file or terminal capability (the agent does its own work).
pub fn initialize_params() -> Value {
    serde_json::json!({"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                       "clientInfo": {"name": "solinear", "version": env!("CARGO_PKG_VERSION")}})
}

/// `{"outcome":{"outcome":"selected","optionId":..}}` or cancelled.
pub fn permission_outcome(option: Option<&str>) -> Value {
    match option {
        Some(o) => serde_json::json!({"outcome": {"outcome": "selected", "optionId": o}}),
        None => serde_json::json!({"outcome": {"outcome": "cancelled"}}),
    }
}

impl Conn {
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }
}
