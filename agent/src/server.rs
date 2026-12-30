//! One JSON object per line in, one per line out, over an abstract Unix socket.
//!
//! Requests are handled one at a time on the JNI thread: the device has one screen, and
//! serializing the actions is what a test wants anyway.

use crate::jni::Env;
use crate::ui::{Alert, Ui, UiNode};
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::android::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::time::{Duration, Instant};

pub const DEFAULT_SOCKET: &str = "tapify-agent";

/// After an action of ours, the screen counts as settled once no accessibility event has
/// come for this long. Appium (UiAutomator) uses 500 ms before every lookup; 80 ms after an
/// action is enough for a transition to start reporting, and lookups retry on their own.
const QUIET_MS: i64 = 30;
const SETTLE_MAX_MS: i64 = 3_000;
/// How often a lookup retries while it waits for its node.
const POLL: Duration = Duration::from_millis(20);
/// After an action, how long to wait for the screen to differ from what it was before.
/// A tap that starts an activity leaves the old screen up, silent, for a while; without
/// this the next lookup could match something on the screen we are leaving. A tap that
/// changes nothing at all pays this once.
const TIMES_MAX: u32 = 10;
const REACT_MAX: Duration = Duration::from_millis(1_500);
/// How long to wait for a node to come to rest before it is touched. One that never does (a
/// ticker) is touched where it is.
const REST_MAX: Duration = Duration::from_millis(3_000);
/// Asking to wait for animations takes about a frame when there are none.
const NO_ANIMATION: Duration = Duration::from_millis(40);
/// A window that still sticks out of the screen after this long is meant to.
const ARRIVE_MAX: Duration = Duration::from_millis(1_500);
const REACT_POLL: Duration = Duration::from_millis(10);
/// A permission request still there this long after a press did not take it.
const PRESS_AGAIN: Duration = Duration::from_millis(500);
/// How long a pressed alert may take to leave.
const LEAVE_MAX: Duration = Duration::from_millis(3_000);

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum Request {
    Ping,
    Dump,
    Find { #[serde(flatten)] by: Selector, #[serde(default)] timeout: u64 },
    TapOn { #[serde(flatten)] by: Selector, #[serde(default = "default_timeout")] timeout: u64, #[serde(default = "default_times")] times: u32 },
    Alert { button: Option<Button>, #[serde(default = "default_timeout")] timeout: u64 },
    Tap { x: f32, y: f32 },
    Swipe { from: (f32, f32), to: (f32, f32), #[serde(default = "default_swipe_ms")] ms: i64 },
    LongPress { #[serde(flatten)] by: Selector, x: Option<f32>, y: Option<f32>, #[serde(default = "default_press_ms")] ms: u64, #[serde(default = "default_timeout")] timeout: u64 },
    Scroll { #[serde(default)] direction: Direction, amount: Option<f32> },
    ScrollTo { #[serde(flatten)] by: Selector, #[serde(default)] direction: Direction, #[serde(default = "default_max_swipes")] max: u32 },
    Focused,
    App,
    SetText { text: String, #[serde(default)] append: bool, #[serde(default = "default_timeout")] timeout: u64 },
    Key { code: i32 },
    Settle { #[serde(default = "default_quiet")] quiet: i64, #[serde(default = "default_settle_max")] max: i64 },
    Quit,
}

/// A button of an alert, by its name or its position from 0.
#[derive(Deserialize)]
#[serde(untagged)]
enum Button {
    At(usize),
    Named(String),
}

/// Android writes "Don’t allow" with a curly apostrophe; a straight one means the same.
fn plain(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains('’') { s.replace('’', "'").into() } else { s.into() }
}

fn default_timeout() -> u64 { 5_000 }
fn default_swipe_ms() -> i64 { 250 }
fn default_press_ms() -> u64 { 600 }
fn default_times() -> u32 { 1 }
fn default_max_swipes() -> u32 { 20 }

/// Which way to look for more content: `down` reveals what is further down the page.
#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "camelCase")]
enum Direction {
    #[default]
    Down,
    Up,
}
fn default_quiet() -> i64 { QUIET_MS }
fn default_settle_max() -> i64 { SETTLE_MAX_MS }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Selector {
    text: Option<String>,
    id: Option<String>,
    /// Only the very same text, no regex. For checks: as a regex `1.000` also matches `1,000`.
    #[serde(default)]
    exact: bool,
}

impl Selector {
    /// Maestro's rule: the text (or content description)
    /// is exactly the needle, or the needle as a regex matches the whole of it.
    fn matcher(&self) -> Result<Box<dyn Fn(&UiNode) -> bool>, String> {
        if let Some(id) = &self.id {
            let id = id.clone();
            return Ok(Box::new(move |n| n.id == id));
        }
        let needle = plain(self.text.as_deref().ok_or("give text or id")?).into_owned();
        let re = if self.exact { None } else { Regex::new(&format!("^(?s:{needle})$")).ok() };
        Ok(Box::new(move |n| {
            let (text, desc) = (plain(&n.text), plain(&n.desc));
            text == needle || desc == needle || re.as_ref().is_some_and(|re| re.is_match(&text) || re.is_match(&desc))
        }))
    }
}

pub fn serve(env: Env, name: &str) -> Result<(), String> {
    let ui = Ui::connect(env).map_err(|e| format!("UiAutomation: {e}"))?;
    let addr = SocketAddr::from_abstract_name(name).map_err(|e| e.to_string())?;
    let listener = UnixListener::bind_addr(&addr).map_err(|e| format!("bind @{name}: {e}"))?;
    eprintln!("tapify-agent: ready on @{name}");
    // Release the slot and leave: the looper thread is not a daemon, so returning to Java
    // would keep the process (and the registration) alive.
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if session(&ui, stream) {
            break;
        }
    }
    ui.disconnect();
    std::process::exit(0);
}

/// Serve one client until it hangs up. Returns `true` when asked to quit.
fn session(ui: &Ui, stream: UnixStream) -> bool {
    let mut out = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return false,
    };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return false };
        if line.trim().is_empty() {
            continue;
        }
        let started = Instant::now();
        let (reply, quit) = match serde_json::from_str::<Request>(&line) {
            Ok(Request::Quit) => (Ok(Value::Null), true),
            Ok(req) => (handle(ui, req), false),
            Err(e) => (Err(format!("bad request: {e}")), false),
        };
        let us = started.elapsed().as_micros() as u64;
        let msg = match reply {
            Ok(value) => json!({ "ok": true, "value": value, "us": us }),
            Err(error) => json!({ "ok": false, "error": error, "us": us }),
        };
        if writeln!(out, "{msg}").is_err() {
            return false;
        }
        if quit {
            return true;
        }
    }
    false
}

fn to_json(v: impl serde::Serialize) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

fn handle(ui: &Ui, req: Request) -> Result<Value, String> {
    match req {
        Request::Ping => Ok(json!({ "agent": env!("CARGO_PKG_VERSION") })),
        Request::Dump => to_json(ui.dump()?),
        Request::Find { by, timeout } => to_json(wait_for(ui, &by, timeout)?),
        Request::TapOn { by, timeout, times } => {
            let node = reach(ui, &by, timeout)?;
            if times > 1 {
                // On purpose faster than the app can react: this is how a button is pressed twice.
                let (x, y) = node.bounds.center();
                act(ui, || (0..times.min(TIMES_MAX)).try_for_each(|_| ui.tap(x, y, false)))?;
            } else {
                press(ui, &node)?;
            }
            to_json(node)
        }
        Request::Alert { button, timeout } => alert(ui, button, Duration::from_millis(timeout)),
        Request::Tap { x, y } => act(ui, || ui.tap(x, y, true)).map(|_| Value::Null),
        Request::Swipe { from, to, ms } => act(ui, || ui.swipe(from, to, ms, 0)).map(|_| Value::Null),
        Request::LongPress { by, x, y, ms, timeout } => {
            let (x, y) = match (x, y) {
                (Some(x), Some(y)) => (x, y),
                _ => reach(ui, &by, timeout)?.bounds.center(),
            };
            act(ui, || ui.long_press(x, y, ms)).map(|_| Value::Null)
        }
        Request::Scroll { direction, amount } => {
            act(ui, || ui.scroll(matches!(direction, Direction::Down), amount)).map(|_| Value::Null)
        }
        Request::ScrollTo { by, direction, max } => to_json(scroll_to(ui, &by, direction, max)?),
        Request::Focused => to_json(ui.focused()?),
        Request::App => to_json(ui.package()?),
        Request::SetText { text, append, timeout } => {
            act(ui, || ui.set_text(&text, append, Duration::from_millis(timeout))).map(|_| Value::Null)
        }
        Request::Key { code } => act(ui, || ui.key(code)).map(|_| Value::Null),
        Request::Settle { quiet, max } => {
            ui.settle(quiet, max);
            Ok(Value::Null)
        }
        Request::Quit => unreachable!(),
    }
}

/// Tap a node. A permission request ignores touches for a moment after it shows up (4 of 10
/// presses were lost, none of an app's own dialog), so its buttons are pressed until it leaves.
/// Nothing else is ever pressed twice unasked: the first press may have done something.
fn press(ui: &Ui, node: &UiNode) -> Result<(), String> {
    let tap = |n: &UiNode, wait| {
        let (x, y) = n.bounds.center();
        ui.tap(x, y, wait)
    };
    let request = if node.package.ends_with(".permissioncontroller") { ui.alert()? } else { None };
    let Some(request) = request.filter(|a| a.places.iter().any(|n| n.id == node.id)) else {
        return act(ui, || tap(node, false));
    };
    let until = Instant::now() + LEAVE_MAX;
    let mut pressed: Option<Instant> = None;
    // The next request has the same buttons under another question. A change of place is no
    // answer: the request may still have been sliding in, so the button is looked up each time.
    while let Some(now) = ui.alert()?.filter(|a| a.texts == request.texts) {
        if Instant::now() >= until {
            break;
        }
        if pressed.is_none_or(|t| t.elapsed() >= PRESS_AGAIN) {
            tap(now.places.iter().find(|n| n.id == node.id).unwrap_or(node), true)?;
            pressed = Some(Instant::now());
        }
        std::thread::sleep(REACT_POLL);
    }
    ui.settle(QUIET_MS, SETTLE_MAX_MS);
    Ok(())
}

/// Wait for an alert and say what it is: `null` when none comes. With `button`, press that one
/// and wait for the alert to leave.
fn alert(ui: &Ui, button: Option<Button>, timeout: Duration) -> Result<Value, String> {
    let until = Instant::now() + timeout;
    let mut last: Option<Alert> = None;
    let found = loop {
        let now = ui.alert()?;
        // Its parts may still be coming in: take it once two looks agree. One that keeps
        // changing, a countdown say, is taken as it is when the time is up.
        if now == last && now.is_some() || Instant::now() >= until && (now.is_none() || last.is_some()) {
            break now;
        }
        last = now;
        std::thread::sleep(POLL);
    };
    let (alert, button) = match (found, button) {
        (Some(a), Some(b)) => (a, b),
        (None, Some(_)) => return Err("no alert is showing".into()),
        (found, None) => return to_json(found),
    };
    let (at, asked) = match button {
        Button::At(i) => (Some(i).filter(|&i| i < alert.buttons.len()), i.to_string()),
        Button::Named(name) => (alert.buttons.iter().position(|b| plain(b) == plain(&name)), name),
    };
    let at = at.ok_or_else(|| format!("the alert \"{}\" has no button {asked}; it has: {}", alert.title, alert.buttons.join(", ")))?;
    press(ui, &alert.places[at])?;
    let until = Instant::now() + LEAVE_MAX;
    while ui.alert()?.is_some_and(|a| a.texts == alert.texts && a.package == alert.package) {
        if Instant::now() >= until {
            return Err(format!("pressed \"{}\", but the alert \"{}\" is still there", alert.buttons[at], alert.title));
        }
        std::thread::sleep(POLL);
    }
    let mut reply = to_json(&alert)?;
    reply["pressed"] = json!(alert.buttons[at]);
    Ok(reply)
}

/// Do an action, then return once the screen has reacted to it and gone quiet.
/// The answer says how long the reaction took (`null`: nothing changed within REACT_MAX).
fn act(ui: &Ui, action: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    let before = ui.signature()?;
    let started = Instant::now();
    action()?;
    while ui.signature()? == before && started.elapsed() < REACT_MAX {
        std::thread::sleep(REACT_POLL);
    }
    ui.settle(QUIET_MS, SETTLE_MAX_MS);
    Ok(())
}

/// Scroll until the node shows up. `None` once the content stops moving or after `max` pages.
fn scroll_to(ui: &Ui, by: &Selector, direction: Direction, max: u32) -> Result<Option<UiNode>, String> {
    let pred = by.matcher()?;
    for _ in 0..max {
        if let Some(n) = ui.find(&*pred)? {
            return Ok(Some(n));
        }
        let before = ui.signature()?;
        ui.scroll(matches!(direction, Direction::Down), None)?;
        ui.settle(QUIET_MS * 3, SETTLE_MAX_MS);
        if ui.signature()? == before {
            break;
        }
    }
    ui.find(&*pred)
}

/// The node to touch, once it has come to rest. A covered one would pass the touch on to whatever is in front of it.
fn reach(ui: &Ui, by: &Selector, timeout_ms: u64) -> Result<UiNode, String> {
    let mut node = wait_for(ui, by, timeout_ms)?.ok_or("not found")?;
    let pred = by.matcher()?;
    let started = Instant::now();
    let until = started + REST_MAX;
    let mut last = None;
    while Instant::now() < until {
        let Some(target) = ui.find_at(&*pred)? else {
            std::thread::sleep(POLL);
            continue;
        };
        node = target.node;
        let asked = Instant::now();
        ui.finish_animations()?;
        // A node that cannot be asked for alone is at rest when two fresh reads agree.
        let still = asked.elapsed() < NO_ANIMATION && (ui.place(target.at, &node)? == Some(node.bounds) || last == Some(node.bounds));
        if still && (target.arrived || started.elapsed() > ARRIVE_MAX) {
            break;
        }
        last = Some(node.bounds);
        ui.forget()?;
    }
    if node.covered { Err("covered by something in front of it".into()) } else { Ok(node) }
}

/// Look for the node until it shows up in the open or `timeout_ms` passes; one still covered by
/// then comes back marked `covered`. The first look is immediate.
fn wait_for(ui: &Ui, by: &Selector, timeout_ms: u64) -> Result<Option<UiNode>, String> {
    let pred = by.matcher()?;
    let until = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let found = ui.find(&*pred)?;
        if found.as_ref().is_some_and(|n| !n.covered) || Instant::now() >= until {
            return Ok(found);
        }
        std::thread::sleep(POLL);
    }
}
