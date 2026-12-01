//! `POST /input`: the phone as a trackpad / keyboard / pad for the owner's host, with no stream running.
//! Events are applied in order; whatever is still held when requests stop (2 s) is released, so a dropped
//! connection never leaves Shift or a mouse button stuck. One state for the host: the owner is one person.
use crate::control::{self, Ev};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock, Mutex};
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
struct Held {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    last: Option<Instant>,
}

pub struct Input {
    inj: Box<dyn Injector>,
    held: Mutex<Held>,
}

impl Input {
    pub fn new(inj: Box<dyn Injector>) -> Input {
        Input { inj, held: Mutex::default() }
    }

    pub fn apply(&self, evs: &[In], now: Instant) -> Result<(), String> {
        let mut h = self.held.lock().unwrap();
        h.last = Some(now);
        for e in evs {
            self.inj.inject(e)?;
            match *e {
                In::Key(k, true) => { h.keys.insert(k); }
                In::Key(k, false) => { h.keys.remove(&k); }
                In::Button(b, true) => { h.buttons.insert(b); }
                In::Button(b, false) => { h.buttons.remove(&b); }
                _ => {}
            }
        }
        Ok(())
    }

    /// Releases everything still held once requests have stopped for HOLD_TIMEOUT.
    pub fn sweep(&self, now: Instant) {
        let mut h = self.held.lock().unwrap();
        if h.last.is_some_and(|t| now.duration_since(t) >= HOLD_TIMEOUT) {
            for k in std::mem::take(&mut h.keys) { let _ = self.inj.inject(&In::Key(k, false)); }
            for b in std::mem::take(&mut h.buttons) { let _ = self.inj.inject(&In::Button(b, false)); }
        }
    }
}

/// The host's own injector, with its watchdog thread (started on first use).
pub fn global() -> &'static Input {
    static G: LazyLock<Arc<Input>> = LazyLock::new(|| {
        let g = Arc::new(Input::new(Box::new(Native)));
        let w = g.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            w.sweep(Instant::now());
        });
        g
    });
    &G
}

pub fn handle(input: &Input, body: &Value) -> (u16, Value) {
    match parse(body) {
        Err(e) => (400, json!({ "error": e })),
        Ok(evs) => match input.apply(&evs, Instant::now()) {
            Ok(()) => (200, json!({ "ok": true })),
            Err(e) => (500, json!({ "error": e })),
        },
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
    fn handle_replies_200_or_400_and_applies_in_order() {
        let log = Arc::new(Mutex::new(vec![]));
        let i = Input::new(Box::new(Fake(log.clone())));
        assert_eq!(handle(&i, &json!({"events": [{"t": "move", "dx": 1, "dy": 2}, {"t": "scroll", "dy": 1}]})), (200, json!({"ok": true})));
        assert_eq!(handle(&i, &json!({"events": [{"t": "nope"}]})).0, 400);
        assert_eq!(*log.lock().unwrap(), [In::Move(1, 2), In::Scroll(1)]);
    }

    #[test]
    fn watchdog_releases_what_is_still_held() {
        let log = Arc::new(Mutex::new(vec![]));
        let i = Input::new(Box::new(Fake(log.clone())));
        let t0 = Instant::now();
        i.apply(&[In::Key(0x10, true), In::Key(0x41, true), In::Key(0x41, false), In::Button(0, true)], t0).unwrap();
        i.sweep(t0 + Duration::from_millis(1900));
        assert_eq!(log.lock().unwrap().len(), 4); // not yet
        i.apply(&[], t0 + Duration::from_millis(1900)).unwrap(); // any request keeps it alive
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
