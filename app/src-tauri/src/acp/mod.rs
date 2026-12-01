//! Agent mode: run an AI agent the user already has (Claude Code, Codex, Gemini CLI) over ACP (Agent Client Protocol,
//! JSON-RPC over stdio) from a task sent by the owner's phone. Zero servers of ours: the agent is the user's own CLI and
//! subscription; Solinear only hands it its own MCP server for this computer and relays the progress.
// Parts of this file are adapted from Potato Workspace (Potato-dev-inc), MIT licensed:
//   packages/app/src-tauri/crates/pm-core/src/acp (wire.rs, conn.rs, handshake.rs, config.rs, tui/*/acp.toml).
// MIT License. Copyright (c) Potato-dev-inc. Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to
// the following conditions: The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND.
pub mod conn;
pub mod task;
pub mod wire;
#[cfg(test)]
mod fake_agent;

use conn::Spawn;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// An agent this computer can run over ACP.
#[derive(Clone, Debug)]
pub struct AgentDef {
    pub id: &'static str,
    pub label: &'static str,
    pub spawn: Spawn,
    /// `_meta` for session/new (Claude: only the tool servers we send, not the user's whole list).
    pub meta: Option<Value>,
}

// The ACP adapters Potato Workspace pins (tui/claude/acp.toml, tui/codex/acp.toml). npx fetches exactly that version.
const CLAUDE_ADAPTER: &str = "@agentclientprotocol/claude-agent-acp@0.74.0";
const CODEX_ADAPTER: &str = "@agentclientprotocol/codex-acp@1.1.4";

/// Which agents can start, given a way to find programs. Claude and Codex need their ACP adapter: on PATH
/// (`claude-agent-acp`, `codex-acp`), or fetched by npx when the CLI itself and npx are there. Gemini CLI speaks ACP itself.
pub fn detect_with(which: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<AgentDef> {
    let via_npx = |cli: &str, adapter: &str, pkg: &str| -> Option<Spawn> {
        if let Some(p) = which(adapter) {
            return Some(Spawn { program: p, args: vec![], env: vec![] });
        }
        which(cli)?;
        Some(Spawn { program: which("npx")?, args: vec!["-y".into(), pkg.into()], env: vec![] })
    };
    let with_cli = |mut s: Spawn, var: &str, cli: &str| {
        if let Some(p) = which(cli) {
            s.env.push((var.into(), p.to_string_lossy().into_owned()));
        }
        s
    };
    let mut out = vec![];
    if let Some(s) = via_npx("claude", "claude-agent-acp", CLAUDE_ADAPTER) {
        out.push(AgentDef { id: "claude", label: "Claude", spawn: with_cli(s, "CLAUDE_CODE_EXECUTABLE", "claude"),
                            meta: Some(json!({"claudeCode": {"options": {"strictMcpConfig": true}}})) });
    }
    if let Some(s) = via_npx("codex", "codex-acp", CODEX_ADAPTER) {
        let mut s = with_cli(s, "CODEX_PATH", "codex");
        s.env.push(("INITIAL_AGENT_MODE".into(), "read-only".into())); // a write asks; the phone answers
        out.push(AgentDef { id: "codex", label: "Codex", spawn: s, meta: None });
    }
    if let Some(p) = which("gemini") {
        out.push(AgentDef { id: "gemini", label: "Gemini CLI", spawn: Spawn { program: p, args: vec!["--acp".into()], env: vec![] }, meta: None });
    }
    out
}

/// A program on PATH (and where CLIs usually land when the app wasn't started from a shell).
pub fn which(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from);
    if let Some(h) = &home {
        dirs.extend([h.join(".local/bin"), h.join(".npm-global/bin"), h.join(".claude/local"), h.join(".bun/bin")]);
    }
    if let Some(a) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(a).join("npm"));
    }
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    dirs.iter().flat_map(|d| exts.iter().map(move |e| d.join(format!("{name}{e}")))).find(|p| p.is_file())
}

static CACHE: Mutex<Option<(Instant, Vec<AgentDef>)>> = Mutex::new(None);

/// Detected agents, looked up at most once a minute (`/info` is polled).
pub fn detect() -> Vec<AgentDef> {
    let mut c = CACHE.lock().unwrap();
    match &*c {
        Some((t, v)) if t.elapsed() < Duration::from_secs(60) => v.clone(),
        _ => {
            let v = detect_with(&which);
            *c = Some((Instant::now(), v.clone()));
            v
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(have: &'static [&'static str]) -> impl Fn(&str) -> Option<PathBuf> {
        move |n| have.contains(&n).then(|| PathBuf::from(format!("/bin/{n}")))
    }

    fn ids(v: &[AgentDef]) -> Vec<&str> {
        v.iter().map(|a| a.id).collect()
    }

    #[test]
    fn detection_follows_what_is_installed() {
        assert!(detect_with(&found(&[])).is_empty());
        assert_eq!(ids(&detect_with(&found(&["claude", "codex", "gemini"]))), ["gemini"]); // CLIs without npx or adapter: only gemini
        let all = detect_with(&found(&["claude", "npx", "codex-acp", "gemini"]));
        assert_eq!(ids(&all), ["claude", "codex", "gemini"]);
        assert_eq!(all[0].spawn.args, ["-y", CLAUDE_ADAPTER]);
        assert!(all[0].spawn.env.iter().any(|(k, _)| k == "CLAUDE_CODE_EXECUTABLE"));
        assert!(all[1].spawn.args.is_empty()); // the adapter on PATH runs as is
        assert_eq!(all[2].spawn.args, ["--acp"]);
        assert_eq!(ids(&detect_with(&found(&["claude-agent-acp"]))), ["claude"]);
    }
}
