//! "Ask my phone first" (item 20). With the switch on, the host agent does not run an AI command (`run`, job start)
//! or open an AI session (first AI op after 10 idle minutes) at once: it stores the request and waits for an
//! answer, from the enrolled phone (an ECDSA P-256 signature over `id|nonce|allow`, by a key only that phone holds)
//! or from the person at this PC. It then runs exactly the stored op and body. No answer in 60 s = denied.
//! The switch and the approver change only through App methods (Tauri commands), never through the agent.
use crate::agent::Hooks;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use p256::ecdsa::{signature::Verifier, Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const TTL: Duration = Duration::from_secs(60);
const SESSION_IDLE: Duration = Duration::from_secs(600);
const ENROL_TTL: Duration = Duration::from_secs(120);
const KEEP: Duration = Duration::from_secs(300); // how long a finished request can still be asked about
const MAX_PENDING: usize = 16;

#[derive(Clone, PartialEq, Debug)]
pub struct Approver {
    /// base64 of the X.509 SubjectPublicKeyInfo DER, as Android's Keystore gives it
    pub pubkey: String,
    pub device: String,
}

impl Approver {
    /// Short form of the key, shown at the PC and on the phone so the person can see they are the same key.
    pub fn fingerprint(&self) -> String {
        let h = Sha256::digest(self.pubkey.as_bytes());
        format!("{:02X}{:02X}-{:02X}{:02X}", h[0], h[1], h[2], h[3])
    }
}

enum State {
    Waiting,
    Running,
    Done(u16, Value),
    Denied,
    Expired,
}

struct Req {
    id: String,
    nonce: String,
    kind: &'static str,
    op: String,
    body: Value,
    summary: String,
    from: String,
    expires: Instant,
    state: State,
}

#[derive(Default)]
struct Inner {
    ask: bool,
    approver: Option<Approver>,
    enrol: Option<(Approver, Instant)>,
    reqs: Vec<Req>,
    last_ai: Option<Instant>,
}

impl Inner {
    fn sweep(&mut self, now: Instant) {
        for r in &mut self.reqs {
            if matches!(r.state, State::Waiting) && now >= r.expires {
                r.state = State::Expired;
            }
        }
        self.reqs.retain(|r| now < r.expires + KEEP);
        if self.enrol.as_ref().is_some_and(|(_, t)| now >= *t) {
            self.enrol = None;
        }
    }
}

#[derive(Default)]
pub struct Approvals(Mutex<Inner>);

fn cap(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

impl Approvals {
    pub fn new(ask: bool, approver: Option<Approver>) -> Approvals {
        Approvals(Mutex::new(Inner { ask, approver, ..Default::default() }))
    }

    pub fn ask(&self) -> bool {
        self.0.lock().unwrap().ask
    }

    pub fn set_ask(&self, on: bool) {
        self.0.lock().unwrap().ask = on;
    }

    pub fn approver(&self) -> Option<Approver> {
        self.0.lock().unwrap().approver.clone()
    }

    pub fn remove_approver(&self) {
        self.0.lock().unwrap().approver = None;
    }

    /// An AI op that arrived while the switch is on. `Ok(None)`: run it now. `Ok(Some((id, summary)))`: stored,
    /// answer 202. `Err`: too many waiting.
    pub fn gate(&self, op: &str, body: &Value, now: Instant) -> Result<Option<(String, String)>, ()> {
        let mut s = self.0.lock().unwrap();
        s.sweep(now);
        // while a request or an enrol waits, the AI may not click or type: it could press Allow (or confirm an enrol) in this PC's own dialog, even with the switch off
        if matches!(op, "act" | "ui/click" | "ui/type") && (s.enrol.is_some() || s.reqs.iter().any(|r| matches!(r.state, State::Waiting))) {
            return Err(());
        }
        if !s.ask || op == "job/poll" {
            return Ok(None); // a job's id exists only because its start was approved
        }
        s.sweep(now);
        let command = matches!(op, "run" | "job/start");
        if !command && s.last_ai.is_some_and(|t| now < t + SESSION_IDLE) {
            s.last_ai = Some(now);
            return Ok(None);
        }
        if s.reqs.iter().filter(|r| matches!(r.state, State::Waiting)).count() >= MAX_PENDING {
            return Err(());
        }
        let summary = if command { cap(body["command"].as_str().unwrap_or(""), 600) } else { format!("Use this computer ({op})") };
        let r = Req {
            id: uuid::Uuid::new_v4().simple().to_string(),
            nonce: format!("{:032x}", rand::random::<u128>()),
            kind: if command { "command" } else { "session" },
            op: op.into(),
            body: body.clone(),
            summary: summary.clone(),
            from: cap(body["from"].as_str().unwrap_or("another device"), 40),
            expires: now + TTL,
            state: State::Waiting,
        };
        let id = r.id.clone();
        s.reqs.push(r);
        Ok(Some((id, summary)))
    }

    /// A phone asks to become the approver. It is only stored after the person at this PC confirms (`confirm_enrol`).
    pub fn enrol(&self, pubkey: &str, device: &str, now: Instant) -> Result<Value, &'static str> {
        let der = B64.decode(pubkey).map_err(|_| "bad key")?;
        VerifyingKey::from_public_key_der(&der).map_err(|_| "bad key")?;
        let mut s = self.0.lock().unwrap();
        s.sweep(now);
        if s.approver.as_ref().is_some_and(|a| a.pubkey == pubkey) {
            return Ok(json!({"enrolled": true}));
        }
        if !s.enrol.as_ref().is_some_and(|(a, _)| a.pubkey == pubkey) {
            let a = Approver { pubkey: pubkey.into(), device: cap(device, 40) };
            s.enrol = Some((a, now + ENROL_TTL));
        }
        Ok(json!({"waiting": true}))
    }

    /// The person at this PC accepted or refused the phone that asked to enrol. True if a new approver is stored.
    pub fn confirm_enrol(&self, accept: bool, now: Instant) -> bool {
        let mut s = self.0.lock().unwrap();
        s.sweep(now);
        match s.enrol.take() {
            Some((a, _)) if accept => {
                s.approver = Some(a);
                true
            }
            _ => false,
        }
    }

    /// What the Solinear window shows: the switch, the approver, a phone waiting to enrol, requests waiting.
    pub fn view(&self, now: Instant) -> Value {
        let mut s = self.0.lock().unwrap();
        s.sweep(now);
        let who = |a: &Approver| json!({"device": a.device, "fingerprint": a.fingerprint()});
        json!({"ask": s.ask, "approver": s.approver.as_ref().map(who), "enrol": s.enrol.as_ref().map(|(a, _)| who(a)),
               "pending": s.reqs.iter().filter(|r| matches!(r.state, State::Waiting)).map(|r| json!({
                   "id": r.id, "kind": r.kind, "summary": r.summary, "from": r.from, "expires_in": r.expires.saturating_duration_since(now).as_secs()})).collect::<Vec<_>>()})
    }

    /// Requests the phone has not seen yet, with the nonce it must sign; waits up to `max` for one.
    pub fn wait(&self, seen: &[&str], max: Duration) -> Value {
        let end = Instant::now() + max;
        loop {
            let now = Instant::now();
            let mut s = self.0.lock().unwrap();
            s.sweep(now);
            let fresh: Vec<Value> = s.reqs.iter().filter(|r| matches!(r.state, State::Waiting) && !seen.contains(&r.id.as_str())).map(|r| json!({
                "id": r.id, "nonce": r.nonce, "kind": r.kind, "summary": r.summary, "from": r.from, "expires_in": r.expires.saturating_duration_since(now).as_secs()})).collect();
            drop(s);
            if !fresh.is_empty() || now >= end {
                return json!({"pending": fresh});
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// An answer. `sig` = base64 DER ECDSA-SHA256 over `id|nonce|allow` by the approver's key (None: the person
    /// at this PC clicked, the agent path always passes Some). Allow starts the stored op on `hooks`.
    pub fn answer(self: &Arc<Self>, id: &str, allow: bool, sig: Option<&str>, now: Instant, hooks: Arc<dyn Hooks>) -> Result<(), (u16, &'static str)> {
        let mut s = self.0.lock().unwrap();
        s.sweep(now);
        let approver = s.approver.clone();
        let r = s.reqs.iter_mut().find(|r| r.id == id).ok_or((404, "unknown request"))?;
        match r.state {
            State::Waiting => {}
            State::Expired => return Err((410, "expired")),
            _ => return Err((409, "already answered")),
        }
        if let Some(sig) = sig {
            let msg = format!("{}|{}|{allow}", r.id, r.nonce);
            let ok = approver.ok_or((403, "no approver"))
                .and_then(|a| verify(&a.pubkey, &msg, sig).then_some(()).ok_or((403, "bad signature")));
            ok?;
        }
        if !allow {
            r.state = State::Denied;
            return Ok(());
        }
        r.state = State::Running;
        let (op, body, id) = (r.op.clone(), r.body.clone(), r.id.clone());
        s.last_ai = Some(now);
        drop(s);
        let me = self.clone();
        std::thread::spawn(move || {
            let (code, v) = hooks.ai(&op, &body);
            if let Some(r) = me.0.lock().unwrap().reqs.iter_mut().find(|r| r.id == id) {
                r.state = State::Done(code, v);
            }
        });
        Ok(())
    }

    /// For whoever asked (the AI): where its request stands. A finished result is handed over once.
    pub fn status(&self, id: &str, now: Instant) -> (u16, Value) {
        let mut s = self.0.lock().unwrap();
        s.sweep(now);
        let Some(i) = s.reqs.iter().position(|r| r.id == id) else { return (404, json!({"error": "unknown request"})) };
        let state = match &s.reqs[i].state {
            State::Waiting => "pending",
            State::Running => "running",
            State::Denied => "denied",
            State::Expired => "expired",
            State::Done(..) => "done",
        };
        let mut out = json!({"state": state});
        if let State::Done(code, v) = &s.reqs[i].state {
            out["status"] = (*code).into();
            out["result"] = v.clone();
            s.reqs.remove(i);
        }
        (200, out)
    }
}

/// The signature check: `pubkey` and `sig` are base64 (SPKI DER key, DER signature).
pub fn verify(pubkey: &str, msg: &str, sig: &str) -> bool {
    let (Ok(k), Ok(sg)) = (B64.decode(pubkey), B64.decode(sig)) else { return false };
    let (Ok(k), Ok(sg)) = (VerifyingKey::from_public_key_der(&k), Signature::from_der(&sg)) else { return false };
    k.verify(msg.as_bytes(), &sg).is_ok()
}

#[cfg(test)]
mod click_block {
    use super::*;
    #[test]
    fn no_ai_clicks_while_a_request_waits() {
        let a = Approvals::default();
        a.set_ask(true);
        let now = Instant::now();
        assert!(matches!(a.gate("run", &json!({"command": "dir"}), now), Ok(Some(_))));
        assert!(a.gate("act", &json!({}), now).is_err());
        assert!(a.gate("ui/click", &json!({}), now).is_err());
    }
}
