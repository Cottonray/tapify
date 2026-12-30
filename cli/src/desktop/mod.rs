//! Desktop apps on macOS and Windows, through the accessibility tree the system keeps for
//! screen readers: AX on macOS, UI Automation on Windows.
//!
//! Ops take and give the same JSON as the other targets. Nothing here moves the pointer or
//! brings a window to the front, so a test runs behind the user's own work, also in a
//! minimized window. Controls are operated through accessibility. What accessibility cannot
//! do is sent as events to the app itself instead of to the screen, and the answer says so
//! (`"via":"events"`). Working headless first, refs that refuse to act on a changed screen
//! and clicks addressed to a window are ideas from vercel-labs/agent-desktop.

pub mod bench;
pub mod keys;
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;

use anyhow::{anyhow, bail, Result};
use os::{El, Os};
use serde_json::{json, Value};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Hash)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Rect {
    const ALL: Rect = Rect { left: -100_000, top: -100_000, right: 100_000, bottom: 100_000 };

    fn cut(self, o: Rect) -> Rect {
        Rect { left: self.left.max(o.left), top: self.top.max(o.top), right: self.right.min(o.right), bottom: self.bottom.min(o.bottom) }
    }
    fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }
    fn has(self, x: i32, y: i32) -> bool {
        self.left <= x && x < self.right && self.top <= y && y < self.bottom
    }
    fn center(self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }
    fn json(self) -> Value {
        json!({ "left": self.left, "top": self.top, "right": self.right, "bottom": self.bottom })
    }
    fn area(self) -> i64 {
        if self.is_empty() { 0 } else { (self.right - self.left) as i64 * (self.bottom - self.top) as i64 }
    }
}

/// One element, read in one go. Roles have the same names on both systems (`Button`,
/// `TextField`, `StaticText` …), the ones XCUITest uses on iOS.
#[derive(Clone, Debug, Default)]
struct Node<E> {
    el: E,
    role: String,
    /// Its own title, or the label that stands for it.
    text: String,
    desc: String,
    value: String,
    id: String,
    bounds: Rect,
    /// The part of `bounds` its window and scroll areas leave visible.
    shown: Rect,
    depth: usize,
    parent: Option<usize>,
    enabled: bool,
    focused: bool,
    selected: bool,
    /// A control: something a tap does something to.
    clickable: bool,
    editable: bool,
    scrolls: bool,
}

impl<E> Node<E> {
    fn json(&self) -> Value {
        let mut v = json!({
            "role": self.role, "text": self.text, "id": self.id, "desc": self.desc, "value": self.value,
            "clickable": self.clickable, "enabled": self.enabled,
            "bounds": self.bounds.json(),
        });
        for (key, on) in [("focused", self.focused), ("selected", self.selected)] {
            if on {
                v[key] = json!(true);
            }
        }
        v
    }
}

/// What to look for: `text` (whole, or a part with `exact: false`), `id`, `role`, or a `ref`.
#[derive(Clone, Debug, Default)]
struct Query {
    text: Option<String>,
    id: Option<String>,
    role: Option<String>,
    exact: bool,
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Query {
    fn new(r: &Value) -> Result<Query> {
        let s = |k: &str| r[k].as_str().map(str::to_string);
        let exact = r["exact"].as_bool().unwrap_or(true);
        let text = s("text").map(|t| if exact { norm(&t) } else { norm(&t).to_lowercase() });
        let q = Query { text, id: s("id"), role: s("role").or_else(|| s("type")), exact };
        if q.text.is_none() && q.id.is_none() && q.role.is_none() {
            bail!("give text, id or role");
        }
        Ok(q)
    }

    /// How well a node fits: lower is better. A control beats the plain text that names it,
    /// and a name beats what a field happens to hold.
    fn rank<E>(&self, n: &Node<E>) -> Option<u8> {
        if self.id.as_ref().is_some_and(|id| *id != n.id) || self.role.as_ref().is_some_and(|r| !r.eq_ignore_ascii_case(&n.role)) {
            return None;
        }
        let Some(want) = &self.text else { return Some(0) };
        let fits = |have: &str| {
            let have = norm(have);
            if self.exact { have == *want } else { have.to_lowercase().contains(want) }
        };
        let control = n.clickable || n.editable;
        if fits(&n.text) || fits(&n.desc) {
            Some(if control { 0 } else { 2 })
        } else if (n.editable || matches!(n.role.as_str(), "Button" | "CheckBox" | "RadioButton" | "MenuItem" | "Tab")) && without_key(&n.text).is_some_and(fits) {
            Some(1)
        } else if fits(&n.value) {
            Some(if control { 3 } else { 2 })
        } else {
            None
        }
    }

    /// The best visible match; the first in reading order among equals.
    fn pick<E>(&self, nodes: &[Node<E>]) -> Option<usize> {
        nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| !n.shown.is_empty())
            .filter_map(|(i, n)| self.rank(n).map(|r| (r, i)))
            .min()
            .map(|(_, i)| i)
    }

    /// The field a query means: the field itself, or the one right after the text that labels it.
    fn field<E>(&self, nodes: &[Node<E>]) -> Option<usize> {
        let i = self.pick(nodes)?;
        if nodes[i].editable {
            return Some(i);
        }
        let own = |n: &Node<E>| !n.shown.is_empty() && n.editable && self.rank(n).is_some();
        nodes.iter().position(own).or_else(|| {
            let label = &nodes[i];
            let next = nodes.iter().skip(i + 1).position(|n| !n.shown.is_empty() && n.editable)? + i + 1;
            // The label may belong to a control that takes no text, and the next field is another's.
            if nodes[i + 1..next].iter().any(|n| n.role != "StaticText" && self.rank(n).is_some()) {
                return None;
            }
            let near = nodes[next].bounds.top - label.bounds.bottom < 40 && nodes[next].bounds.bottom > label.bounds.top;
            (!label.clickable && near).then_some(next)
        })
    }
}

/// `No(N)` without its `(N)`: where Latin letters are not part of the language, Windows writes
/// the key that presses a button or leads to a field behind its name.
fn without_key(name: &str) -> Option<&str> {
    let name = name.trim_end().trim_end_matches(['.', '…']);
    let (rest, key) = name.strip_suffix(')')?.rsplit_once('(')?;
    let one = matches!(key.as_bytes(), [k] if k.is_ascii_uppercase());
    // A name in Latin letters has its key within, so there the brackets mean something else.
    (one && rest.chars().any(|c| c.is_alphabetic() && !c.is_ascii())).then(|| rest.trim_end())
}

impl std::fmt::Display for Query {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let parts = [("text", &self.text), ("id", &self.id), ("role", &self.role)];
        let parts: Vec<_> = parts.iter().filter_map(|(k, v)| v.as_ref().map(|v| format!("{k} {v:?}"))).collect();
        f.write_str(&parts.join(", "))
    }
}

pub struct Desktop {
    os: Os,
    pid: Option<u32>,
    /// The last dump, so that its refs can be acted on.
    seen: Vec<Node<El>>,
    dumps: usize,
    /// The field written to last. A window that is minimized reports no focus.
    field: Option<Node<El>>,
    /// What the user had in front at the last op, and when that was.
    user: Option<(os::Front, Instant)>,
    /// The window every op is about, by title or id, until another is named.
    window: Option<Value>,
}

/// Keys, menus and clicks go through state an app has only once, such as which of its windows
/// is the main one. Several tapify processes can drive one app, so they take turns at that.
struct Turn {
    _lock: std::fs::File,
    settle: bool,
}

impl Drop for Turn {
    fn drop(&mut self) {
        if self.settle {
            std::thread::sleep(Duration::from_millis(30)); // the app takes in what was sent
        }
    }
}

const POLL: Duration = Duration::from_millis(20);

impl Desktop {
    /// `app` is attached to when it runs and started when it does not.
    pub fn new(app: Option<&str>) -> Result<Desktop> {
        let mut d = Desktop { os: Os::new()?, pid: None, seen: Vec::new(), dumps: 0, field: None, user: None, window: None };
        if let Some(app) = app {
            d.pid = Some(match d.os.running(app)? {
                Some(pid) => pid,
                None => d.os.launch(app, &[])?,
            });
        }
        Ok(d)
    }

    /// One op, answered with `us` (microseconds spent) when the answer is an object.
    pub fn call(&mut self, r: &Value) -> Result<Value> {
        let t = Instant::now();
        let op = r["op"].as_str().unwrap_or_default();
        let asked = op == "activate" || r["action"] == "focus";
        self.settle_front();
        let front = self.os.front();
        self.os.only = None;
        let named = [&r["window"], if op == "window" { &r["title"] } else { &Value::Null }].into_iter().find(|v| !v.is_null()).cloned();
        if matches!(op, "launch" | "attach") {
            self.window = named;
        } else if !matches!(op, "ping" | "apps" | "windows" | "terminate" | "activate")
            && let Some(w) = named.or(self.window.clone())
        {
            match self.find_window(&w, Duration::from_millis(r["timeout"].as_u64().unwrap_or(5000)), r["present"] == false)? {
                None => return Ok(json!({})), // gone, and what was in it too
                id => self.os.only = id,
            }
        }
        let order = self.os.order();
        let done = {
            let own = matches!(op, "apps" | "launch" | "attach" | "terminate" | "window" | "windows" | "activate");
            let _lift = self.pid.filter(|_| !own).map(|p| self.os.lift(p));
            self.op(r)
        };
        if let Some(pid) = self.pid.filter(|_| !asked) {
            self.os.put_back(&order, pid);
        }
        let mut out = done?;
        self.user = (!asked && !self.pid.is_some_and(|p| self.os.was(front, p))).then_some((front, Instant::now()));
        let until = Instant::now() + Duration::from_millis(if op == "launch" { 300 } else { 0 });
        while !self.settle_front() && Instant::now() < until {
            std::thread::sleep(POLL);
        }
        if let Value::Object(m) = &mut out {
            m.insert("us".into(), json!(t.elapsed().as_micros() as u64));
        }
        Ok(out)
    }

    /// Some apps come forward by themselves, when they start or show an alert. Within a second
    /// of an op that is the op's doing, and the user gets back what they had in front. Later
    /// it is the user's own choice.
    fn settle_front(&mut self) -> bool {
        let came = self.pid.is_some_and(|p| self.os.is_front(p));
        let back = self.user.filter(|(_, at)| came && at.elapsed() < Duration::from_secs(1));
        if let Some((front, _)) = back {
            self.os.give_back(front);
        }
        back.is_some()
    }

    fn pid(&self) -> Result<u32> {
        self.pid.ok_or_else(|| anyhow!("no app yet: pass --app <name>, or send launch or attach first"))
    }

    /// A whole title wins over a part of one. `None` when it may be missing and is.
    fn find_window(&self, name: &Value, timeout: Duration, may_be_gone: bool) -> Result<Option<u32>> {
        let until = Instant::now() + timeout;
        loop {
            let all = self.os.windows(self.pid()?)?;
            let title = |w: &Value| w["title"].as_str().unwrap_or_default().to_string();
            let hits: Vec<&Value> = match name.as_str() {
                None => all.iter().filter(|w| w["id"] == *name).collect(),
                Some(t) => {
                    let whole: Vec<_> = all.iter().filter(|w| title(w) == t).collect();
                    if whole.is_empty() { all.iter().filter(|w| title(w).contains(t)).collect() } else { whole }
                }
            };
            match hits[..] {
                [w] => return Ok(w["id"].as_u64().map(|id| id as u32)),
                [] if may_be_gone => return Ok(None),
                [] if Instant::now() < until => std::thread::sleep(POLL),
                [] => bail!("no window {name}; there are {}", json!(all.iter().map(title).collect::<Vec<_>>())),
                _ => bail!("{} windows are called {name}; use an id from windows", hits.len()),
            }
        }
    }

    fn turn(&self) -> Result<Turn> {
        let turn = self.lock()?;
        if turn.settle {
            self.os.aim(self.pid()?)?;
        }
        Ok(turn)
    }

    fn lock(&self) -> Result<Turn> {
        let pid = self.pid()?;
        let lock = std::fs::File::create(std::env::temp_dir().join(format!("tapify-{pid}.lock")))?;
        lock.lock()?;
        Ok(Turn { _lock: lock, settle: self.os.only.is_some() })
    }

    fn tree(&self) -> Result<Vec<Node<El>>> {
        self.os.tree(self.pid()?)
    }

    fn op(&mut self, r: &Value) -> Result<Value> {
        let op = r["op"].as_str().ok_or_else(|| anyhow!("missing op"))?;
        let timeout = |default: u64| Duration::from_millis(r["timeout"].as_u64().unwrap_or(default));
        let app = || ["app", "bundleId", "package"].iter().find_map(|k| r[*k].as_str()).ok_or_else(|| anyhow!("give app"));
        match op {
            "ping" => Ok(json!({ "agent": concat!("tapify-desktop ", env!("CARGO_PKG_VERSION")) })),
            "apps" => Ok(json!(self.os.apps()?)),
            "windows" => Ok(json!(self.os.windows(self.pid()?)?)),
            // Starts it fresh, as on a phone. An app that asks about unsaved work is left alone.
            "launch" => {
                let app = app()?;
                let args: Vec<String> = r["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect();
                while let Some(pid) = self.os.running(app)? {
                    self.quit(pid, r["force"] == true)?;
                }
                self.pid = Some(self.os.launch(app, &args)?);
                Ok(json!({ "pid": self.pid }))
            }
            "attach" => {
                let app = app()?;
                self.pid = Some(self.os.running(app)?.ok_or_else(|| anyhow!("{app} is not running"))?);
                Ok(json!({ "pid": self.pid }))
            }
            "terminate" => {
                let pid = match app() {
                    Ok(app) => self.os.running(app)?,
                    Err(_) => self.pid,
                };
                if let Some(pid) = pid {
                    self.quit(pid, r["force"] == true)?;
                }
                if pid == self.pid {
                    self.pid = None;
                }
                Ok(Value::Null)
            }
            // The one op that takes the user's screen, and only because it is asked to.
            "activate" => {
                self.os.activate(self.pid()?)?;
                Ok(json!({}))
            }
            "dump" | "observe" => {
                let all = r["all"] == true;
                self.seen = self.tree()?;
                self.dumps += 1;
                let n = self.dumps;
                Ok(self
                    .seen
                    .iter()
                    .enumerate()
                    .filter(|(_, x)| all || !x.shown.is_empty())
                    .filter(|(_, x)| x.clickable || x.editable || x.scrolls || !(x.text.is_empty() && x.desc.is_empty() && x.value.is_empty()))
                    .map(|(i, x)| {
                        let mut v = x.json();
                        v["ref"] = json!(format!("s{n}e{i}"));
                        v["depth"] = json!(x.depth);
                        v
                    })
                    .collect())
            }
            "find" => {
                let q = Query::new(r)?;
                // With `field`, the one `fill` would write to.
                let pick = |t: &[Node<El>]| if r["field"] == true { q.field(t) } else { q.pick(t) };
                Ok(self.wait(timeout(0), pick)?.map_or(Value::Null, |(t, i)| {
                    let mut v = t[i].json();
                    v["window"] = root(&t, i).bounds.json();
                    v
                }))
            }
            "assert" => {
                let mut q = Query::new(r)?;
                if r.get("exact").is_none() {
                    q.exact = false; // assert looks for a substring
                    q.text = q.text.map(|t| t.to_lowercase());
                }
                if r["present"] == false {
                    let gone = self.wait(timeout(6000), |t| q.pick(t).is_none().then_some(0))?;
                    return if gone.is_some() { Ok(json!({})) } else { Err(anyhow!("assert failed: {q} still visible")) };
                }
                let (t, i) = self.wait(timeout(6000), |t| q.pick(t))?.ok_or_else(|| anyhow!("assert failed: {q} not visible"))?;
                Ok(t[i].json())
            }
            "tapOn" | "click" => {
                let (t, i) = self.target(r, timeout(5000), |q, t| q.pick(t).filter(|i| t[*i].enabled))?;
                let mut out = t[i].json();
                out["via"] = json!(self.tap_node(&t, i, r["button"] == "right", r["count"].as_u64().unwrap_or(1) as u32)?);
                self.field = t[i].editable.then(|| t[i].clone());
                Ok(out)
            }
            "tap" => {
                let (x, y) = point(r, "x", "y")?;
                let t = self.tree()?;
                let _turn = self.turn()?;
                self.os.click(window_at(&t, x, y)?, x, y, r["button"] == "right", r["count"].as_u64().unwrap_or(1) as u32)?;
                // What is typed next is for what was clicked, not for the field written to before.
                self.field = t.iter().filter(|n| n.editable && n.shown.has(x, y)).min_by_key(|n| n.shown.area()).cloned();
                Ok(json!({}))
            }
            "drag" => {
                let (from, to) = (point(r, "x", "y")?, point(r, "toX", "toY")?);
                let t = self.tree()?;
                let _turn = self.turn()?;
                self.os.drag(window_at(&t, from.0, from.1)?, from, to)?;
                Ok(json!({}))
            }
            "fill" => {
                let text = r["value"].as_str().or(r["with"].as_str()).unwrap_or_default();
                let (t, i) = self.target(r, timeout(5000), |q, t| q.field(t).filter(|i| t[*i].enabled))?;
                let mut out = t[i].json();
                out["via"] = json!(self.write(&t[i], text)?);
                self.field = Some(t[i].clone());
                Ok(out)
            }
            // Android's setText: replace what the focused field holds, or add to it.
            "setText" if r["append"] != true => {
                let text = r["text"].as_str().unwrap_or_default();
                let (t, i) = self.wait(timeout(2000), |t| self.focused(t))?.ok_or_else(|| anyhow!("no text field has focus"))?;
                Ok(json!({ "via": self.write(&t[i], text)? }))
            }
            "type" | "setText" => {
                let text = r["text"].as_str().or(r["value"].as_str()).unwrap_or_default();
                if let Some((t, i)) = self.wait(Duration::ZERO, |t| self.focused(t))? {
                    if self.os.insert(&t[i], text)? {
                        return Ok(json!({ "via": "accessibility" }));
                    }
                    self.field = Some(t[i].clone());
                }
                let _turn = self.turn()?;
                self.os.type_text(self.pid()?, text, self.field.as_ref())?;
                Ok(json!({ "via": "events" }))
            }
            "key" => {
                let keys = keys::parse(r["key"].as_str().ok_or_else(|| anyhow!("key needs key"))?)?;
                let _turn = self.turn()?;
                self.os.key(self.pid()?, &keys, self.field.as_ref())?;
                Ok(json!({}))
            }
            "menu" => {
                let path: Vec<String> = match &r["path"] {
                    Value::String(s) => s.split('>').map(norm).collect(),
                    Value::Array(a) => a.iter().filter_map(|s| s.as_str().map(norm)).collect(),
                    _ => bail!("menu needs path, such as \"File > Save\""),
                };
                self.menu(&path, timeout(5000))?;
                Ok(json!({}))
            }
            "select" => {
                let value = r["value"].as_str().ok_or_else(|| anyhow!("select needs value"))?;
                self.select(r, value, timeout(5000))
            }
            "scroll" => {
                self.scroll(r["direction"] == "up", r["amount"].as_f64())?;
                Ok(json!({}))
            }
            "scrollTo" => {
                let q = Query::new(r)?;
                let mut t = self.tree()?;
                for _ in 0..r["max"].as_u64().unwrap_or(20) {
                    if let Some(i) = q.pick(&t) {
                        return Ok(t[i].json());
                    }
                    let before = print(&t);
                    self.scroll(r["direction"] == "up", None)?;
                    // The list draws a moment after it moves; no change by then is the end.
                    let until = Instant::now() + Duration::from_millis(400);
                    loop {
                        t = self.tree()?;
                        if print(&t) != before || Instant::now() > until {
                            break;
                        }
                        std::thread::sleep(POLL);
                    }
                    if print(&t) == before {
                        break;
                    }
                }
                Ok(q.pick(&t).map_or(Value::Null, |i| t[i].json()))
            }
            "window" => self.os.window(self.pid()?, r),
            "screenshot" => {
                // Naming an element shows the window it is in; the front one when it is gone.
                if let Ok(q) = Query::new(r)
                    && let Some((t, i)) = self.wait(timeout(0), |t| q.pick(t))?
                {
                    self.os.only = self.os.window_id(root(&t, i)).or(self.os.only);
                }
                let (png, b) = self.os.screenshot(self.pid()?, r["width"].as_u64().map(|w| w as u32))?;
                Ok(json!({ "png": png, "bounds": b.json() }))
            }
            other => bail!("unknown op {other}"),
        }
    }

    fn focused(&self, t: &[Node<El>]) -> Option<usize> {
        let last = || self.field.as_ref().and_then(|f| t.iter().position(|n| n.el == f.el));
        // An app that is not in front may report no focus at all. One field leaves no doubt.
        let only = || {
            let mut fields = t.iter().enumerate().filter(|(_, n)| n.editable && !n.shown.is_empty()).map(|(i, _)| i);
            fields.next().filter(|_| fields.next().is_none())
        };
        t.iter().position(|n| n.focused && n.editable).or_else(last).or_else(only)
    }

    fn quit(&self, pid: u32, force: bool) -> Result<()> {
        self.os.terminate(pid, force)?;
        let until = Instant::now() + Duration::from_secs(5);
        while !self.os.gone(pid) {
            if Instant::now() > until {
                bail!("the app did not quit; it may be asking about unsaved work. \"force\": true discards that");
            }
            std::thread::sleep(POLL);
        }
        Ok(())
    }

    /// Reads the tree until `pick` finds something in it. `None` when the time is up.
    fn wait(&self, timeout: Duration, pick: impl Fn(&[Node<El>]) -> Option<usize>) -> Result<Option<(Vec<Node<El>>, usize)>> {
        let until = Instant::now() + timeout;
        loop {
            let t = self.tree()?;
            if let Some(i) = pick(&t) {
                return Ok(Some((t, i)));
            }
            if Instant::now() >= until {
                return Ok(None);
            }
            std::thread::sleep(POLL);
        }
    }

    /// The node an op names, by query or by a ref from the last dump.
    fn target(&self, r: &Value, timeout: Duration, pick: impl Fn(&Query, &[Node<El>]) -> Option<usize>) -> Result<(Vec<Node<El>>, usize)> {
        let Some(name) = r["ref"].as_str() else {
            let q = Query::new(r)?;
            return self.wait(timeout, |t| pick(&q, t))?.ok_or_else(|| anyhow!("no enabled element for {q}"));
        };
        let old = name
            .strip_prefix(&format!("s{}e", self.dumps))
            .and_then(|i| self.seen.get(i.parse::<usize>().ok()?))
            .ok_or_else(|| anyhow!("{name} is not from the last dump; dump again"))?;
        // The same element must still be there and still say the same: rows get reused.
        let t = self.tree()?;
        let i = t.iter().position(|n| n.el == old.el && n.role == old.role && n.text == old.text && n.id == old.id);
        let i = i.filter(|i| !t[*i].shown.is_empty()).ok_or_else(|| anyhow!("{name} has changed or is gone; dump again"))?;
        if !t[i].enabled {
            bail!("{name} is disabled");
        }
        Ok((t, i))
    }

    fn tap_node(&self, t: &[Node<El>], i: usize, right: bool, count: u32) -> Result<&'static str> {
        if count == 1 {
            // Text inside a row or a button stands for it; four levels is as deep as those nest.
            let mut at = Some(i);
            for _ in 0..5 {
                let Some(n) = at.map(|a| &t[a]) else { break };
                if n.enabled && if right { self.os.show_menu(n)? } else { self.os.press(n)? } {
                    return Ok("accessibility");
                }
                at = n.parent;
            }
        }
        let (x, y) = t[i].shown.center();
        let _turn = self.turn()?;
        self.os.click(root(t, i), x, y, right, count)?;
        Ok("events")
    }

    /// Replaces what a field holds, and checks that it now holds it.
    fn write(&self, n: &Node<El>, text: &str) -> Result<&'static str> {
        if self.os.set_value(n, text)? {
            return Ok("accessibility");
        }
        let _turn = self.turn()?;
        self.os.focus(n)?;
        let pid = self.pid()?;
        self.os.key(pid, &keys::parse("Mod+A")?, Some(n))?;
        if text.is_empty() {
            self.os.key(pid, &keys::parse("Backspace")?, Some(n))?;
        } else {
            self.os.type_text(pid, text, Some(n))?;
        }
        Ok("events")
    }

    fn select(&self, r: &Value, value: &str, timeout: Duration) -> Result<Value> {
        let is_choice = |n: &Node<El>| matches!(n.role.as_str(), "PopUpButton" | "ComboBox" | "MenuButton");
        let (t, i) = self.target(r, timeout, |q, t| {
            q.pick(t).filter(|i| is_choice(&t[*i])).or_else(|| t.iter().position(|n| !n.shown.is_empty() && is_choice(n) && q.rank(n).is_some())).filter(|i| t[*i].enabled)
        })?;
        let want = norm(value);
        let _turn = self.lock()?; // an app shows one open list at a time
        if self.os.choose(&t[i], &want)? {
            return Ok(t[i].json());
        }
        self.os.open_choices(&t[i])?;
        let is_option = |n: &Node<El>| matches!(n.role.as_str(), "MenuItem" | "Cell" | "Row" | "StaticText") && (norm(&n.text) == want || norm(&n.value) == want);
        let found = self.wait(Duration::from_secs(2), |now| {
            // Only what the open list added counts, not text elsewhere that reads the same.
            now.iter().position(|n| is_option(n) && n.enabled && !t.iter().any(|old| old.el == n.el && !old.shown.is_empty()))
        })?;
        let Some((now, o)) = found else {
            self.os.close_choices(&t[i])?;
            bail!("no option {value:?}");
        };
        let mut at = Some(o);
        while let Some(n) = at.map(|a| &now[a]).filter(|n| n.role != "Menu" && n.role != "List") {
            if self.os.press(n)? {
                self.os.close_choices(&t[i])?;
                return Ok(t[i].json());
            }
            at = n.parent;
        }
        self.os.close_choices(&t[i])?;
        bail!("option {value:?} cannot be chosen")
    }

    fn menu(&self, path: &[String], timeout: Duration) -> Result<()> {
        let until = Instant::now() + timeout;
        loop {
            let turn = self.turn()?;
            let done = self.os.menu(self.pid()?, path);
            drop(turn);
            match done {
                Err(_) if Instant::now() < until => std::thread::sleep(POLL),
                done => return done,
            }
        }
    }

    /// Moves the largest scrolling area on screen. One page is 80% of its height.
    fn scroll(&self, up: bool, amount: Option<f64>) -> Result<()> {
        let largest = |t: &[Node<El>]| (0..t.len()).filter(|i| t[*i].scrolls && !t[*i].shown.is_empty()).max_by_key(|i| t[*i].shown.area());
        // An app that has just started may still be drawing.
        let (t, i) = self.wait(Duration::from_secs(2), largest)?.ok_or_else(|| anyhow!("nothing on screen scrolls"))?;
        let (area, window) = (&t[i], root(&t, i));
        let height = (area.shown.bottom - area.shown.top) as f64;
        let dy = amount.unwrap_or(height * 0.8) * if up { -1.0 } else { 1.0 };
        if !self.os.scroll(area, dy)? {
            let (x, y) = area.shown.center();
            let _turn = self.turn()?;
            self.os.wheel(window, x, y, dy)?;
        }
        Ok(())
    }
}

/// The window a node is in.
fn root<E>(t: &[Node<E>], mut i: usize) -> &Node<E> {
    while let Some(p) = t[i].parent {
        i = p;
    }
    &t[i]
}

fn window_at<E>(t: &[Node<E>], x: i32, y: i32) -> Result<&Node<E>> {
    t.iter().find(|n| n.parent.is_none() && n.bounds.has(x, y)).ok_or_else(|| anyhow!("({x}, {y}) is in none of the app's windows"))
}

fn point(r: &Value, x: &str, y: &str) -> Result<(i32, i32)> {
    match (r[x].as_f64(), r[y].as_f64()) {
        (Some(x), Some(y)) => Ok((x.round() as i32, y.round() as i32)),
        _ => bail!("give {x} and {y}"),
    }
}

/// What the screen shows, as one number.
fn print<E>(t: &[Node<E>]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    // Scroll bars fade and move by themselves.
    for n in t.iter().filter(|n| !n.shown.is_empty() && n.role != "ScrollBar" && n.role != "ValueIndicator") {
        (&n.role, &n.text, &n.value, n.shown).hash(&mut h);
    }
    h.finish()
}

/// Whether this process may read and drive other apps.
pub fn permissions() -> Value {
    os::permissions()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, text: &str, top: i32) -> Node<()> {
        let bounds = Rect { left: 0, top, right: 100, bottom: top + 20 };
        let clickable = role == "Button";
        Node { role: role.into(), text: text.into(), bounds, shown: bounds, enabled: true, clickable, editable: role == "TextField", ..Default::default() }
    }

    fn q(v: Value) -> Query {
        Query::new(&v).unwrap()
    }

    #[test]
    fn a_button_is_found_without_the_key_behind_its_name() {
        let no = |t: &str| [node("StaticText", "아니요", 0), node("Button", t, 30)];
        for name in ["아니요(N)", "아니요 (N)", "아니요(N)...", "아니요"] {
            assert_eq!(q(json!({"text": "아니요"})).pick(&no(name)), Some(1), "{name}");
        }
        for name in ["아니요(2)", "아니요(NO)", "아니요(n)"] {
            assert_eq!(q(json!({"text": "아니요"})).pick(&no(name)), Some(0), "{name}");
        }
        assert_eq!(q(json!({"text": "Grade"})).pick(&[node("Button", "Grade(A)", 0)]), None);
        assert_eq!(q(json!({"text": "등급"})).pick(&[node("Row", "등급(A)", 0)]), None);
        assert_eq!(q(json!({"text": "저장"})).pick(&[node("Button", "저장(S)", 0), node("Button", "저장", 30)]), Some(1));
    }

    #[test]
    fn a_field_is_found_without_the_key_behind_its_label() {
        let t = [node("StaticText", "계좌(A)", 0), node("TextField", "계좌(A)", 0)];
        assert_eq!(q(json!({"text": "계좌"})).field(&t), Some(1));
    }

    #[test]
    fn a_label_of_something_else_does_not_stand_for_the_next_field() {
        let t = [node("StaticText", "Color", 0), node("Group", "Color", 0), node("TextField", "Count", 25)];
        assert_eq!(q(json!({"text": "Color"})).field(&t), None);
    }

    #[test]
    fn a_control_beats_the_text_that_names_it() {
        let t = [node("StaticText", "Save", 0), node("Button", "Save", 30), node("Button", "Save as", 60)];
        assert_eq!(q(json!({"text": "Save"})).pick(&t), Some(1));
        assert_eq!(q(json!({"text": "save"})).pick(&t), None);
        assert_eq!(q(json!({"text": "SAVE  AS", "exact": false})).pick(&t), Some(2));
        assert_eq!(q(json!({"text": "Save", "role": "statictext"})).pick(&t), Some(0));
    }

    #[test]
    fn what_is_scrolled_away_is_not_found() {
        let mut t = [node("Button", "Save", 0)];
        t[0].shown = Rect::default();
        assert_eq!(q(json!({"text": "Save"})).pick(&t), None);
    }

    #[test]
    fn a_label_stands_for_the_field_beside_or_below_it() {
        let t = [node("StaticText", "Name", 0), node("TextField", "", 25), node("StaticText", "Far", 60), node("TextField", "", 400)];
        assert_eq!(q(json!({"text": "Name"})).field(&t), Some(1));
        assert_eq!(q(json!({"text": "Far"})).field(&t), None);
    }

    #[test]
    fn a_query_names_something() {
        assert!(Query::new(&json!({"op": "find"})).is_err());
    }
}
