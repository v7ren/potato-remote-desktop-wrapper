//! `POST /input`: the phone as a trackpad / keyboard / pad for the owner's host, with no stream running.
//! Events are applied in order; whatever is still held when requests stop (2 s) is released, so a dropped
//! connection never leaves Shift or a mouse button stuck. One state for the host: the owner is one person.
//!
//! The phone keeps up to 3 requests in flight, so batches carry `sid` (random per pad session) and `seq`
//! (1, 2, 3...). A session's batches are applied in seq order: a batch that arrives early waits up to
//! GAP_WAIT for the missing one, then goes anyway; a batch older than the last applied one is dropped.
//! Requests without `seq` (older phones) are applied in arrival order. A worker thread does the applying,
//! so a bigger move is spread over a few ms (smooth pointer) and a click never overtakes the move before it.
use crate::control::{self, Ev};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum In {
    /// relative pixels
    Move(i32, i32),
    /// 0 left, 1 right, 2 middle
    Button(u8, bool),
    /// wheel notches, + = up
    Scroll(i32),
    /// Windows virtual-key code
    Key(u16, bool),
}

pub const MAX_EVENTS: usize = 256;
const MAX_MOVE: i64 = 5000;
const MAX_SCROLL: i64 = 100;
const HOLD_TIMEOUT: Duration = Duration::from_secs(2);
const GAP_WAIT: Duration = Duration::from_millis(50);
const STEP_GAP: Duration = Duration::from_millis(3);
const SMOOTH_ABOVE: i32 = 3; // a move bigger than this many px is split
const SMOOTH_STEPS: i32 = 4; // 4 sub-moves, 3 ms apart: ~12 ms

pub fn parse(body: &Value) -> Result<Vec<In>, String> {
    let evs = body["events"].as_array().ok_or("events missing")?;
    if evs.len() > MAX_EVENTS {
        return Err(format!("at most {MAX_EVENTS} events per request"));
    }
    evs.iter().map(|e| -> Result<In, String> {
        let int = |k: &str, lim: i64| e[k].as_i64().filter(|v| v.abs() <= lim).map(|v| v as i32).ok_or(format!("bad {k}"));
        let down = e["down"].as_bool().ok_or("down missing");
        Ok(match e["t"].as_str().unwrap_or("") {
            "move" => In::Move(int("dx", MAX_MOVE)?, int("dy", MAX_MOVE)?),
            "button" => In::Button(match e["b"].as_str() { Some("left") => 0, Some("right") => 1, Some("middle") => 2, _ => return Err("bad b".into()) }, down?),
            "scroll" => In::Scroll(int("dy", MAX_SCROLL)?),
            "key" => In::Key(e["vk"].as_u64().filter(|v| (8..=254).contains(v)).ok_or("bad vk")? as u16, down?),
            _ => return Err("unknown event".into()),
        })
    }).collect()
}

/// `(sid, seq)` when the request is numbered (no `seq` = an older phone, applied in arrival order).
pub fn parse_seq(body: &Value) -> Result<Option<(String, u64)>, String> {
    if body["seq"].is_null() {
        return Ok(None);
    }
    let seq = body["seq"].as_u64().ok_or("bad seq")?;
    let sid = match &body["sid"] { Value::Null => "", Value::String(s) if s.len() <= 64 => s.as_str(), _ => return Err("bad sid".into()) };
    Ok(Some((sid.to_string(), seq)))
}

/// A move split into sub-moves whose sums are exactly (dx, dy).
pub fn split_move(dx: i32, dy: i32) -> Vec<(i32, i32)> {
    let n = if dx.abs().max(dy.abs()) > SMOOTH_ABOVE { SMOOTH_STEPS } else { 1 };
    (0..n).map(|i| (dx * (i + 1) / n - dx * i / n, dy * (i + 1) / n - dy * i / n)).collect()
}

pub trait Injector: Send + Sync {
    fn inject(&self, e: &In) -> Result<(), String>;
}

struct Native;
impl Injector for Native {
    fn inject(&self, e: &In) -> Result<(), String> {
        control::post(&match *e {
            In::Move(x, y) => Ev::MoveRel(x, y),
            In::Button(b, d) => Ev::Button(b, d, 1),
            In::Scroll(n) => Ev::Scroll(n, 0),
            In::Key(k, d) => Ev::Vk(k, d),
        })
    }
}

#[derive(Default)]
struct Sess {
    last: u64, // last seq applied (seq starts at 1)
    pending: BTreeMap<u64, (Vec<In>, Instant)>,
    seen: Option<Instant>,
}

#[derive(Default)]
struct State {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    last: Option<Instant>,
    sessions: HashMap<String, Sess>,
    ready: VecDeque<In>,         // in order, not yet injected
    steps: VecDeque<(i32, i32)>, // the move being spread out
    next: Option<Instant>,       // earliest time for the next sub-move
}

impl State {
    /// Moves every batch that is next in line (or has waited out a gap) from `pending` to `ready`.
    fn release(&mut self, now: Instant) {
        for s in self.sessions.values_mut() {
            while let Some((&seq, _)) = s.pending.first_key_value() {
                let oldest = s.pending.values().map(|p| p.1).min().unwrap_or(now);
                if seq != s.last + 1 && now.duration_since(oldest) < GAP_WAIT {
                    break;
                }
                s.last = seq;
                self.ready.extend(s.pending.remove(&seq).unwrap().0);
            }
        }
    }
    fn busy(&self) -> bool {
        !self.ready.is_empty() || !self.steps.is_empty() || self.sessions.values().any(|s| !s.pending.is_empty())
    }
}

pub struct Input {
    inj: Box<dyn Injector>,
    st: Mutex<State>,
    wake: Condvar,
}

impl Input {
    pub fn new(inj: Box<dyn Injector>) -> Input {
        Input { inj, st: Mutex::default(), wake: Condvar::new() }
    }

    /// Queues one request's events (see the module doc); `pump` does the injecting.
    pub fn apply(&self, key: Option<(String, u64)>, evs: Vec<In>, now: Instant) {
        let mut s = self.st.lock().unwrap();
        s.last = Some(now);
        match key {
            None => s.ready.extend(evs),
            Some((sid, seq)) => {
                let ss = s.sessions.entry(sid).or_default();
                ss.seen = Some(now);
                if seq <= ss.last {
                    return; // stale: a later batch was already applied
                }
                ss.pending.entry(seq).or_insert((evs, now));
                s.release(now);
            }
        }
        drop(s);
        self.wake.notify_one();
    }

    /// Injects what is due; true while more is waiting (call again in a few ms).
    pub fn pump(&self, now: Instant) -> bool {
        let mut s = self.st.lock().unwrap();
        s.release(now);
        loop {
            if let Some(&(x, y)) = s.steps.front() {
                if s.next.is_some_and(|t| now < t) {
                    break;
                }
                s.steps.pop_front();
                let _ = self.inj.inject(&In::Move(x, y));
                s.next = Some(now + STEP_GAP);
                continue;
            }
            match s.ready.pop_front() {
                None => break,
                Some(In::Move(x, y)) => s.steps.extend(split_move(x, y)),
                Some(e) => {
                    let _ = self.inj.inject(&e);
                    match e {
                        In::Key(k, true) => { s.keys.insert(k); }
                        In::Key(k, false) => { s.keys.remove(&k); }
                        In::Button(b, true) => { s.buttons.insert(b); }
                        In::Button(b, false) => { s.buttons.remove(&b); }
                        _ => {}
                    }
                }
            }
        }
        s.busy()
    }

    /// Releases everything still held once requests have stopped for HOLD_TIMEOUT.
    pub fn sweep(&self, now: Instant) {
        let mut s = self.st.lock().unwrap();
        s.sessions.retain(|_, x| !x.pending.is_empty() || x.seen.is_some_and(|t| now.duration_since(t) < Duration::from_secs(30)));
        if s.last.is_some_and(|t| now.duration_since(t) >= HOLD_TIMEOUT) {
            for k in std::mem::take(&mut s.keys) { let _ = self.inj.inject(&In::Key(k, false)); }
            for b in std::mem::take(&mut s.buttons) { let _ = self.inj.inject(&In::Button(b, false)); }
        }
    }

    /// Sleeps until `apply` brings work (at most `d`).
    fn idle(&self, d: Duration) {
        let s = self.st.lock().unwrap();
        if !s.busy() {
            let _ = self.wake.wait_timeout(s, d);
        }
    }
}

/// The host's own injector, with its worker thread (started on first use).
pub fn global() -> &'static Input {
    static G: LazyLock<Arc<Input>> = LazyLock::new(|| {
        let g = Arc::new(Input::new(Box::new(Native)));
        let w = g.clone();
        std::thread::spawn(move || loop {
            let busy = w.pump(Instant::now());
            w.sweep(Instant::now());
            if busy { std::thread::sleep(Duration::from_millis(1)) } else { w.idle(Duration::from_millis(250)) }
        });
        g
    });
    &G
}

pub fn handle(input: &Input, body: &Value) -> (u16, Value) {
    match (parse(body), parse_seq(body)) {
        (Err(e), _) | (_, Err(e)) => (400, json!({ "error": e })),
        (Ok(evs), Ok(key)) => {
            input.apply(key, evs, Instant::now());
            (200, json!({ "ok": true }))
        }
    }
}

/// Windows virtual-key -> Mac virtual keycode (Win key = Command). None = no Mac equivalent.
pub fn vk_to_mac(vk: u16) -> Option<u16> {
    let c = |s: &str| control::code(s, true);
    Some(match vk {
        0x41..=0x5A => return c(&char::from(vk as u8 + 32).to_string()),
        0x30..=0x39 => return c(&char::from(vk as u8).to_string()),
        0x70..=0x7B => return c(&format!("f{}", vk - 0x6F)),
        0x60..=0x69 => [82, 83, 84, 85, 86, 87, 88, 89, 91, 92][(vk - 0x60) as usize],
        0x6A => 67, 0x6B => 69, 0x6D => 78, 0x6E => 65, 0x6F => 75, 0x90 => 71,
        0x08 => 51, 0x09 => 48, 0x0D => 36, 0x14 => 57, 0x1B => 53, 0x20 => 49,
        0x21 => 116, 0x22 => 121, 0x23 => 119, 0x24 => 115, 0x25 => 123, 0x26 => 126, 0x27 => 124, 0x28 => 125,
        0x2D => 114, 0x2E => 117,
        0x10 | 0xA0 => 56, 0xA1 => 60, 0x11 | 0xA2 => 59, 0xA3 => 62, 0x12 | 0xA4 => 58, 0xA5 => 61, 0x5B => 55, 0x5C => 54,
        0xBA => 41, 0xBB => 24, 0xBC => 43, 0xBD => 27, 0xBE => 47, 0xBF => 44, 0xC0 => 50, 0xDB => 33, 0xDC => 42, 0xDD => 30, 0xDE => 39,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake(Arc<Mutex<Vec<In>>>);
    impl Injector for Fake {
        fn inject(&self, e: &In) -> Result<(), String> {
            self.0.lock().unwrap().push(*e);
            Ok(())
        }
    }

    fn fake() -> (Input, Arc<Mutex<Vec<In>>>) {
        let log = Arc::new(Mutex::new(vec![]));
        (Input::new(Box::new(Fake(log.clone()))), log)
    }
    fn ms(t: Instant, n: u64) -> Instant { t + Duration::from_millis(n) }
    fn k(seq: u64) -> Option<(String, u64)> { Some(("s".into(), seq)) }
    fn scroll(n: i32) -> Vec<In> { vec![In::Scroll(n)] }

    #[test]
    fn events_parse_and_bad_ones_are_refused() {
        let ok = parse(&json!({"events": [
            {"t": "move", "dx": -5, "dy": 7}, {"t": "button", "b": "right", "down": true},
            {"t": "scroll", "dy": -2}, {"t": "key", "vk": 65, "down": false}]})).unwrap();
        assert_eq!(ok, [In::Move(-5, 7), In::Button(1, true), In::Scroll(-2), In::Key(65, false)]);
        for bad in [
            json!({}), json!({"events": [{"t": "zap"}]}), json!({"events": [{"t": "move", "dx": 1}]}),
            json!({"events": [{"t": "move", "dx": 99999, "dy": 0}]}), json!({"events": [{"t": "move", "dx": 1.5, "dy": 0}]}),
            json!({"events": [{"t": "button", "b": "x", "down": true}]}), json!({"events": [{"t": "button", "b": "left"}]}),
            json!({"events": [{"t": "key", "vk": 0, "down": true}]}), json!({"events": [{"t": "key", "vk": 255, "down": true}]}),
            json!({"events": [{"t": "scroll", "dy": 1000}]}),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
        assert_eq!(parse(&json!({"events": []})).unwrap(), []);
        let many = |n: usize| json!({"events": vec![json!({"t": "scroll", "dy": 1}); n]});
        assert_eq!(parse(&many(MAX_EVENTS)).unwrap().len(), MAX_EVENTS);
        assert!(parse(&many(MAX_EVENTS + 1)).is_err());
    }

    #[test]
    fn seq_and_sid_parse() {
        assert_eq!(parse_seq(&json!({"events": []})).unwrap(), None);
        assert_eq!(parse_seq(&json!({"sid": "a", "seq": 3})).unwrap(), Some(("a".into(), 3)));
        assert_eq!(parse_seq(&json!({"seq": 1})).unwrap(), Some((String::new(), 1)));
        assert!(parse_seq(&json!({"sid": "a", "seq": -1})).is_err());
        assert!(parse_seq(&json!({"sid": 5, "seq": 1})).is_err());
        assert!(parse_seq(&json!({"sid": "x".repeat(65), "seq": 1})).is_err());
        assert_eq!(handle(&fake().0, &json!({"events": [], "seq": "x"})).0, 400);
    }

    #[test]
    fn handle_replies_200_or_400_and_applies_in_order() {
        let (i, log) = fake();
        assert_eq!(handle(&i, &json!({"events": [{"t": "move", "dx": 1, "dy": 2}, {"t": "scroll", "dy": 1}]})), (200, json!({"ok": true})));
        assert_eq!(handle(&i, &json!({"events": [{"t": "nope"}]})).0, 400);
        i.pump(Instant::now() + Duration::from_secs(1));
        assert_eq!(*log.lock().unwrap(), [In::Move(1, 2), In::Scroll(1)]);
    }

    #[test]
    fn old_clients_without_seq_apply_in_arrival_order() {
        let (i, log) = fake();
        let t = Instant::now();
        i.apply(None, scroll(1), t);
        i.apply(k(1), scroll(2), t);
        i.apply(None, scroll(3), t);
        assert!(!i.pump(t));
        assert_eq!(*log.lock().unwrap(), [In::Scroll(1), In::Scroll(2), In::Scroll(3)]);
    }

    #[test]
    fn out_of_order_seq_is_applied_in_order() {
        let (i, log) = fake();
        let t = Instant::now();
        i.apply(k(2), scroll(2), t);
        i.apply(k(3), scroll(3), ms(t, 5));
        i.pump(ms(t, 10));
        assert!(log.lock().unwrap().is_empty()); // waiting for 1
        i.apply(k(1), scroll(1), ms(t, 12));
        i.pump(ms(t, 12));
        assert_eq!(*log.lock().unwrap(), [In::Scroll(1), In::Scroll(2), In::Scroll(3)]);
    }

    #[test]
    fn a_gap_is_waited_out_then_late_batch_is_dropped() {
        let (i, log) = fake();
        let t = Instant::now();
        i.apply(k(2), scroll(2), t);
        i.pump(ms(t, 49));
        assert!(log.lock().unwrap().is_empty());
        i.pump(ms(t, 50));
        assert_eq!(*log.lock().unwrap(), [In::Scroll(2)]);
        i.apply(k(1), scroll(1), ms(t, 60)); // too late
        i.apply(k(2), scroll(9), ms(t, 60)); // replay
        i.apply(k(3), scroll(3), ms(t, 61));
        i.pump(ms(t, 61));
        assert_eq!(*log.lock().unwrap(), [In::Scroll(2), In::Scroll(3)]);
    }

    #[test]
    fn sessions_are_numbered_separately() {
        let (i, log) = fake();
        let t = Instant::now();
        i.apply(Some(("a".into(), 1)), scroll(1), t);
        i.apply(Some(("b".into(), 1)), scroll(2), t);
        i.pump(t);
        assert_eq!(*log.lock().unwrap(), [In::Scroll(1), In::Scroll(2)]);
    }

    #[test]
    fn split_moves_sum_exactly() {
        for (dx, dy) in [(0, 0), (1, -3), (3, 3), (4, 0), (-4, 1), (7, -9), (-5000, 5000), (13, 2), (-1, -1000)] {
            let s = split_move(dx, dy);
            assert_eq!(s.iter().map(|p| p.0).sum::<i32>(), dx);
            assert_eq!(s.iter().map(|p| p.1).sum::<i32>(), dy);
            assert_eq!(s.len(), if dx.abs().max(dy.abs()) > SMOOTH_ABOVE { 4 } else { 1 });
        }
    }

    #[test]
    fn a_click_waits_for_the_move_before_it() {
        let (i, log) = fake();
        let t = Instant::now();
        i.apply(None, vec![In::Move(20, -8), In::Button(0, true), In::Button(0, false)], t);
        assert!(i.pump(t));
        assert_eq!(*log.lock().unwrap(), [In::Move(5, -2)]);
        assert!(i.pump(ms(t, 2))); // too soon for the next sub-move
        assert_eq!(log.lock().unwrap().len(), 1);
        i.pump(ms(t, 3));
        i.pump(ms(t, 6));
        assert_eq!(log.lock().unwrap().len(), 3);
        assert!(!i.pump(ms(t, 9)));
        let l = log.lock().unwrap();
        assert_eq!(l[4..], [In::Button(0, true), In::Button(0, false)]);
        let sum = l[..4].iter().fold((0, 0), |a, e| match e { In::Move(x, y) => (a.0 + x, a.1 + y), _ => (99, 99) });
        assert_eq!(sum, (20, -8));
    }

    #[test]
    fn watchdog_releases_what_is_still_held() {
        let (i, log) = fake();
        let t0 = Instant::now();
        i.apply(None, vec![In::Key(0x10, true), In::Key(0x41, true), In::Key(0x41, false), In::Button(0, true)], t0);
        i.pump(t0);
        i.sweep(t0 + Duration::from_millis(1900));
        assert_eq!(log.lock().unwrap().len(), 4); // not yet
        i.apply(None, vec![], t0 + Duration::from_millis(1900)); // any request keeps it alive
        i.sweep(t0 + Duration::from_millis(3000));
        assert_eq!(log.lock().unwrap().len(), 4);
        i.sweep(t0 + Duration::from_millis(3950));
        assert_eq!(log.lock().unwrap()[4..], [In::Key(0x10, false), In::Button(0, false)]);
        i.sweep(t0 + Duration::from_secs(60));
        assert_eq!(log.lock().unwrap().len(), 6); // released once
    }

    #[test]
    fn mac_keycodes() {
        assert_eq!(vk_to_mac(0x41), Some(0)); // A
        assert_eq!(vk_to_mac(0x53), Some(1)); // S
        assert_eq!(vk_to_mac(0x31), Some(18)); // 1
        assert_eq!(vk_to_mac(0x61), Some(83)); // numpad 1
        assert_eq!(vk_to_mac(0x25), Some(123)); // left
        assert_eq!(vk_to_mac(0x74), Some(96)); // F5
        assert_eq!(vk_to_mac(0x5B), Some(55)); // Win -> Command
        assert_eq!(vk_to_mac(0x10), Some(56)); // Shift
        assert_eq!(vk_to_mac(0x0D), Some(36)); // Enter
        assert_eq!(vk_to_mac(0xFE), None);
    }
}
