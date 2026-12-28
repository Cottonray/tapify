//! The web side: Chrome driven straight over the DevTools Protocol, no Playwright.
//!
//! Ops take and give the same JSON as the Android agent where they mean the same thing
//! (`find`, `tapOn`, `tap`, `setText`, `dump`), plus what a browser needs (`goto`, `fill`,
//! `type`, `key`, `scroll`, `assert`, `observe`, `screenshot`). Waiting happens inside the
//! page in one evaluate, and input events that belong together go out pipelined.

pub mod bench;
mod cdp;

use anyhow::{anyhow, bail, Context, Result};
use cdp::Conn;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HELPERS: &str = include_str!("helpers.js");

/// The switches Playwright 1.63 starts Chromium with, so both run the same browser setup.
const SWITCHES: &[&str] = &[
    "--disable-field-trial-config",
    "--disable-background-networking",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-back-forward-cache",
    "--disable-breakpad",
    "--disable-client-side-phishing-detection",
    "--disable-component-extensions-with-background-pages",
    "--disable-component-update",
    "--no-default-browser-check",
    "--disable-default-apps",
    "--disable-dev-shm-usage",
    "--disable-extensions",
    "--disable-features=AvoidUnnecessaryBeforeUnloadCheckSync,DestroyProfileOnBrowserClose,DialMediaRouteProvider,GlobalMediaControls,HttpsUpgrades,LensOverlay,MediaRouter,PaintHolding,ThirdPartyStoragePartitioning,BlockOriginHeaderModificationOnRedirect,Translate,AutoDeElevate,OptimizationHints",
    "--enable-features=CDPScreenshotNewSurface",
    "--allow-pre-commit-input",
    "--disable-hang-monitor",
    "--disable-ipc-flooding-protection",
    "--disable-popup-blocking",
    "--disable-prompt-on-repost",
    "--disable-renderer-backgrounding",
    "--force-color-profile=srgb",
    "--metrics-recording-only",
    "--no-first-run",
    "--password-store=basic",
    "--use-mock-keychain",
    "--no-service-autorun",
    "--export-tagged-pdf",
    "--disable-search-engine-choice-screen",
    "--unsafely-disable-devtools-self-xss-warnings",
    "--disable-infobars",
    "--disable-sync",
    "--enable-unsafe-swiftshader",
];
const HEADLESS: &[&str] = &[
    "--headless",
    "--hide-scrollbars",
    "--mute-audio",
    "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
];

#[derive(Clone)]
pub struct Options {
    pub chrome: Option<PathBuf>,
    pub headed: bool,
    pub viewport: (u32, u32),
}

pub struct Browser {
    child: Child,
    profile: PathBuf,
    conn: Conn,
    spare: Option<Fresh>,
}

/// A page's own context, its session and main frame.
struct Fresh {
    context: String,
    session: String,
    frame: String,
    viewport: (u32, u32),
}

fn metrics(viewport: (u32, u32)) -> Value {
    json!({ "width": viewport.0, "height": viewport.1, "deviceScaleFactor": 1, "mobile": false })
}

impl Browser {
    pub fn launch(opts: &Options) -> Result<Browser> {
        let exe = match &opts.chrome {
            Some(p) => p.clone(),
            None => find_chrome(opts.headed)?,
        };
        let profile = std::env::temp_dir().join(format!("tapify-chrome-{}-{}", std::process::id(), stamp()));
        let mut cmd = Command::new(&exe);
        cmd.args(SWITCHES);
        if !opts.headed {
            cmd.args(HEADLESS);
        }
        cmd.arg(format!("--user-data-dir={}", profile.display()))
            .arg("--remote-debugging-port=0")
            .arg("--no-startup-window")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().with_context(|| format!("start {}", exe.display()))?;
        // Chrome prints its endpoint on stderr; keep draining it afterwards so it never blocks.
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let url = loop {
            let line = lines.next().ok_or_else(|| anyhow!("{} exited before opening DevTools", exe.display()))??;
            if let Some(u) = line.strip_prefix("DevTools listening on ") {
                break u.trim().to_string();
            }
        };
        std::thread::spawn(move || lines.for_each(drop));
        let mut conn = Conn::connect(&url)?;
        // As Playwright does: every new page attaches by itself and holds still until it is
        // set up, so nothing runs before the helpers are in, and attaching costs no round trip.
        conn.call(None, "Target.setAutoAttach", json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true }))?;
        Ok(Browser { child, profile, conn, spare: None })
    }

    /// A fresh page in its own browser context, like Playwright's `newContext` + `newPage`.
    /// A spare made by [`Browser::prepare_spare`] is handed out at once.
    pub fn new_page(&mut self, viewport: (u32, u32)) -> Result<Page<'_>> {
        let fresh = match self.spare.take() {
            Some(mut f) => {
                if f.viewport != viewport {
                    self.conn.call(Some(&f.session), "Emulation.setDeviceMetricsOverride", metrics(viewport))?;
                    f.viewport = viewport;
                }
                f
            }
            None => self.open(viewport)?,
        };
        Ok(Page { conn: &mut self.conn, fresh })
    }

    /// Opens the next page ahead of time, while nobody is waiting: most of a new page's cost
    /// is its renderer process starting (30–60 ms), and this takes it off the next session.
    pub fn prepare_spare(&mut self, viewport: (u32, u32)) -> Result<()> {
        if self.spare.is_none() {
            self.spare = Some(self.open(viewport)?);
        }
        Ok(())
    }

    fn open(&mut self, viewport: (u32, u32)) -> Result<Fresh> {
        let c = &mut self.conn;
        let ctx = c.call(None, "Target.createBrowserContext", json!({ "disposeOnDetach": true }))?;
        let context = ctx["browserContextId"].as_str().unwrap_or_default().to_string();
        let target = c.call(None, "Target.createTarget", json!({ "url": "about:blank", "browserContextId": context }))?;
        let target_id = target["targetId"].as_str().unwrap_or_default().to_string();
        let att = c.event(Duration::from_secs(10), |e| {
            e["method"] == "Target.attachedToTarget" && e["params"]["targetInfo"]["targetId"] == target_id.as_str()
        })?;
        let session = att["params"]["sessionId"].as_str().ok_or_else(|| anyhow!("no session"))?.to_string();
        let s = Some(session.as_str());
        let ids = [
            c.send(s, "Page.enable", json!({}))?,
            c.send(s, "Page.setLifecycleEventsEnabled", json!({ "enabled": true }))?,
            c.send(s, "Page.addScriptToEvaluateOnNewDocument", json!({ "source": HELPERS, "runImmediately": true }))?,
            c.send(s, "Emulation.setDeviceMetricsOverride", metrics(viewport))?,
            c.send(s, "Page.getFrameTree", json!({}))?,
            c.send(s, "Runtime.runIfWaitingForDebugger", json!({}))?,
        ];
        let mut frame = String::new();
        for id in ids {
            let r = c.wait(id)?;
            if let Some(f) = r.pointer("/frameTree/frame/id").and_then(Value::as_str) {
                frame = f.to_string();
            }
        }
        Ok(Fresh { context, session, frame, viewport })
    }

    pub fn version(&mut self) -> Result<String> {
        let v = self.conn.call(None, "Browser.getVersion", json!({}))?;
        Ok(v["product"].as_str().unwrap_or_default().to_string())
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.conn.send(None, "Browser.close", json!({}));
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

fn stamp() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// `TAPIFY_CHROME`, then the headless shell Playwright installed, then an installed Chrome.
fn find_chrome(headed: bool) -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("TAPIFY_CHROME") {
        return Ok(PathBuf::from(p));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let caches = [home.join("Library/Caches/ms-playwright"), home.join(".cache/ms-playwright")];
    let (prefix, inner): (&str, &[&str]) = if headed {
        ("chromium-", &[
            "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
            "chrome-linux64/chrome",
            "chrome-linux/chrome",
        ])
    } else {
        ("chromium_headless_shell-", &[
            "chrome-headless-shell-mac-arm64/chrome-headless-shell",
            "chrome-headless-shell-mac-x64/chrome-headless-shell",
            "chrome-headless-shell-linux64/chrome-headless-shell",
            "chrome-linux/headless_shell",
        ])
    };
    for dir in caches.iter().filter(|d| d.is_dir()) {
        let mut builds: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix)))
            .collect();
        builds.sort();
        for b in builds.iter().rev() {
            if let Some(p) = inner.iter().map(|i| b.join(i)).find(|p| p.exists()) {
                return Ok(p);
            }
        }
    }
    for p in [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ] {
        if Path::new(p).exists() {
            return Ok(p.into());
        }
    }
    bail!("no Chrome found — pass --chrome <path> or set TAPIFY_CHROME")
}

pub struct Page<'b> {
    conn: &'b mut Conn,
    fresh: Fresh,
}

/// Closing a page closes its context, so a long-running browser does not collect them.
impl Drop for Page<'_> {
    fn drop(&mut self) {
        let _ = self.conn.call(None, "Target.disposeBrowserContext", json!({ "browserContextId": self.fresh.context }));
    }
}

impl Page<'_> {
    /// One op, answered with `us` (microseconds spent) added, like the Android agent.
    pub fn call(&mut self, req: &Value) -> Result<Value> {
        let t = Instant::now();
        let mut out = self.op(req)?;
        let us = t.elapsed().as_micros() as u64;
        match &mut out {
            Value::Object(m) => {
                m.insert("us".into(), json!(us));
            }
            other => *other = json!({ "value": other.take(), "us": us }),
        }
        Ok(out)
    }

    fn op(&mut self, r: &Value) -> Result<Value> {
        let op = r["op"].as_str().ok_or_else(|| anyhow!("missing op"))?;
        let ms = |default: u64| r["timeout"].as_u64().unwrap_or(default);
        match op {
            "ping" => Ok(json!({ "agent": concat!("tapify-web ", env!("CARGO_PKG_VERSION")) })),
            "goto" => self.goto(r["url"].as_str().ok_or_else(|| anyhow!("goto needs url"))?, ms(30_000)),
            "find" => self.helper("find", &query(r)?, ms(0)),
            "tapOn" | "click" => {
                let q = query(r)?;
                let hit = self.helper("clickable", &q, ms(5000))?;
                if hit.is_null() {
                    bail!("no clickable element for {q}");
                }
                for _ in 0..r["times"].as_u64().unwrap_or(1).clamp(1, 10) {
                    self.click(hit["x"].as_f64().unwrap_or(0.0), hit["y"].as_f64().unwrap_or(0.0))?;
                }
                Ok(hit["node"].clone())
            }
            "tap" => {
                self.click(r["x"].as_f64().unwrap_or(0.0), r["y"].as_f64().unwrap_or(0.0))?;
                Ok(json!({}))
            }
            "fill" => {
                let mut q = query(r)?;
                let value = r["value"].as_str().unwrap_or_default();
                q["value"] = json!(value);
                let node = self.helper("focusForFill", &q, ms(5000))?;
                if node.is_null() {
                    bail!("no fillable element for {q}");
                }
                if !value.is_empty() {
                    self.insert_text(value)?;
                }
                Ok(node)
            }
            "select" => {
                let mut q = query(r)?;
                q["value"] = json!(r["value"].as_str().unwrap_or_default());
                let node = self.helper("choose", &q, ms(5000))?;
                if node.is_null() {
                    bail!("no such option for {q}");
                }
                Ok(node)
            }
            // Android's setText: replace whatever the focused field holds.
            "setText" => {
                self.eval("document.activeElement?.select?.()", Duration::from_secs(2))?;
                self.insert_text(r["text"].as_str().unwrap_or_default())?;
                Ok(json!({}))
            }
            "type" => {
                self.insert_text(r["value"].as_str().or(r["text"].as_str()).unwrap_or_default())?;
                Ok(json!({}))
            }
            // The browser's back button; there is no key for it.
            "key" if r["key"] == "Back" => {
                self.eval("history.back()", Duration::from_secs(2))?;
                Ok(json!({}))
            }
            "key" => {
                self.key(r["key"].as_str().ok_or_else(|| anyhow!("key needs key"))?)?;
                Ok(json!({}))
            }
            "network" => {
                let on = r["on"].as_bool().ok_or_else(|| anyhow!("network needs on: true or false"))?;
                self.cdp("Network.enable", json!({}))?;
                self.cdp("Network.emulateNetworkConditions", json!({ "offline": !on, "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1 }))?;
                Ok(json!({}))
            }
            "scroll" => {
                self.scroll(r["direction"] == "up", r["amount"].as_f64())?;
                Ok(json!({}))
            }
            "scrollTo" => {
                let q = query(r)?;
                for _ in 0..r["max"].as_u64().unwrap_or(20) {
                    let hit = self.helper("find", &q, 0)?;
                    if !hit.is_null() {
                        return Ok(hit);
                    }
                    let before = self.scrolled()?;
                    self.scroll(r["direction"] == "up", None)?;
                    // A list that loads more as it nears the end moves the end; give it a moment.
                    let until = Instant::now() + Duration::from_millis(500);
                    while self.scrolled()? == before && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let mut at = self.scrolled()?;
                    if at == before {
                        break;
                    }
                    loop {
                        std::thread::sleep(Duration::from_millis(50));
                        let now = self.scrolled()?;
                        if now == at {
                            break;
                        }
                        at = now;
                    }
                }
                self.helper("find", &q, 0)
            }
            "assert" => {
                let mut q = query(r)?;
                if r.get("text").is_some() && r.get("exact").is_none() {
                    q["exact"] = json!(false); // assert looks for a substring
                }
                let present = r["present"].as_bool() != Some(false);
                let v = self.helper(if present { "find" } else { "gone" }, &q, ms(6000))?;
                if v.is_null() {
                    bail!("assert failed: {q} {}", if present { "not visible" } else { "still visible" });
                }
                Ok(if present { v } else { json!({}) })
            }
            "observe" | "dump" => self.eval("window.__tapify.observe()", Duration::from_secs(5)),
            "screenshot" => {
                let v = self.cdp("Page.captureScreenshot", json!({ "format": "png" }))?;
                Ok(json!({ "png": v["data"] }))
            }
            other => bail!("unknown op {other}"),
        }
    }

    /// Turn the wheel at the middle of the screen. One page is 80% of its height.
    fn scroll(&mut self, up: bool, amount: Option<f64>) -> Result<Value> {
        let (width, height) = (self.fresh.viewport.0 as f64, self.fresh.viewport.1 as f64);
        let dy = amount.unwrap_or(height * 0.8) * if up { -1.0 } else { 1.0 };
        self.cdp("Input.dispatchMouseEvent", json!({
            "type": "mouseWheel", "x": width / 2.0, "y": height / 2.0, "deltaX": 0, "deltaY": dy }))
    }

    /// How far the page and the boxes under the middle of the screen are scrolled.
    fn scrolled(&mut self) -> Result<Value> {
        self.eval(
            "(() => { let y = scrollY; for (let e = document.elementFromPoint(innerWidth / 2, innerHeight / 2); e; e = e.parentElement) y += e.scrollTop; return y; })()",
            Duration::from_secs(5),
        )
    }

    fn cdp(&mut self, method: &str, params: Value) -> Result<Value> {
        self.conn.call(Some(&self.fresh.session), method, params)
    }

    fn goto(&mut self, url: &str, timeout: u64) -> Result<Value> {
        self.conn.drop_events();
        let nav = self.cdp("Page.navigate", json!({ "url": url }))?;
        if let Some(e) = nav["errorText"].as_str() {
            bail!("goto {url}: {e}");
        }
        if let Some(loader) = nav["loaderId"].as_str() {
            let (session, frame) = (self.fresh.session.clone(), self.fresh.frame.clone());
            self.conn
                .event(Duration::from_millis(timeout), |e| {
                    e["method"] == "Page.lifecycleEvent"
                        && e["sessionId"] == session.as_str()
                        && e["params"]["frameId"] == frame.as_str()
                        && e["params"]["loaderId"] == loader
                        && e["params"]["name"] == "DOMContentLoaded"
                })
                .with_context(|| format!("goto {url}: DOMContentLoaded"))?;
        }
        Ok(json!({ "url": url }))
    }

    fn click(&mut self, x: f64, y: f64) -> Result<()> {
        let s = Some(self.fresh.session.as_str());
        let ids = [
            self.conn.send(s, "Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y }))?,
            self.conn.send(s, "Input.dispatchMouseEvent", json!({
                "type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }))?,
            self.conn.send(s, "Input.dispatchMouseEvent", json!({
                "type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1 }))?,
        ];
        for id in ids {
            self.conn.wait(id)?;
        }
        Ok(())
    }

    fn insert_text(&mut self, text: &str) -> Result<()> {
        self.cdp("Input.insertText", json!({ "text": text }))?;
        Ok(())
    }

    fn key(&mut self, key: &str) -> Result<()> {
        let (code, vk, text) = key_def(key)?;
        let s = Some(self.fresh.session.as_str());
        let mut down = json!({ "type": if text.is_empty() { "rawKeyDown" } else { "keyDown" },
            "key": key, "code": code, "windowsVirtualKeyCode": vk });
        if !text.is_empty() {
            down["text"] = json!(text);
            down["unmodifiedText"] = json!(text);
        }
        let ids = [
            self.conn.send(s, "Input.dispatchKeyEvent", down)?,
            self.conn.send(s, "Input.dispatchKeyEvent", json!({
                "type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk }))?,
        ];
        for id in ids {
            self.conn.wait(id)?;
        }
        Ok(())
    }

    /// `window.__tapify.<name>(q, timeout)`, waiting in the page. A navigation that lands in
    /// the middle throws the page's promise away; then it tries again with the time left.
    fn helper(&mut self, name: &str, q: &Value, timeout: u64) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_millis(timeout);
        loop {
            let left = deadline.saturating_duration_since(Instant::now()).as_millis();
            let expr = format!("window.__tapify.{name}({q}, {left})");
            match self.eval(&expr, Duration::from_millis(timeout + 2000)) {
                Ok(v) => return Ok(v),
                Err(e) if is_navigation_error(&e) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn eval(&mut self, expr: &str, budget: Duration) -> Result<Value> {
        let deadline = Instant::now() + budget;
        loop {
            let r = self.cdp("Runtime.evaluate", json!({
                "expression": format!("window.__tapify ? ({expr}) : '__tapify_missing__'"),
                "awaitPromise": true, "returnByValue": true }));
            match r {
                Ok(v) => {
                    if let Some(ex) = v.get("exceptionDetails") {
                        let msg = ex.pointer("/exception/description").or(ex.get("text")).cloned().unwrap_or_default();
                        bail!("page: {}", msg.as_str().unwrap_or("exception"));
                    }
                    let value = v.pointer("/result/value").cloned().unwrap_or(Value::Null);
                    if value == "__tapify_missing__" {
                        self.cdp("Runtime.evaluate", json!({ "expression": HELPERS }))?;
                        continue;
                    }
                    return Ok(value);
                }
                Err(e) if is_navigation_error(&e) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn is_navigation_error(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}");
    s.contains("context was destroyed") || s.contains("Cannot find default execution context") || s.contains("navigated or closed")
}

fn query(r: &Value) -> Result<Value> {
    if let Some(sel) = r["selector"].as_str() {
        return Ok(json!({ "selector": sel }));
    }
    if let Some(id) = r["id"].as_str() {
        return Ok(json!({ "selector": format!("[id=\"{}\"]", id.replace('"', "\\\"")) }));
    }
    let text = r["text"].as_str().ok_or_else(|| anyhow!("need text, id or selector"))?;
    Ok(json!({ "text": text, "exact": r["exact"].as_bool().unwrap_or(true) }))
}

fn key_def(key: &str) -> Result<(&'static str, u32, String)> {
    Ok(match key {
        "Enter" => ("Enter", 13, "\r".into()),
        "Tab" => ("Tab", 9, String::new()),
        "Escape" => ("Escape", 27, String::new()),
        "Backspace" => ("Backspace", 8, String::new()),
        "Delete" => ("Delete", 46, String::new()),
        "ArrowUp" => ("ArrowUp", 38, String::new()),
        "ArrowDown" => ("ArrowDown", 40, String::new()),
        "ArrowLeft" => ("ArrowLeft", 37, String::new()),
        "ArrowRight" => ("ArrowRight", 39, String::new()),
        "Home" => ("Home", 36, String::new()),
        "End" => ("End", 35, String::new()),
        "PageUp" => ("PageUp", 33, String::new()),
        "PageDown" => ("PageDown", 34, String::new()),
        " " | "Space" => ("Space", 32, " ".into()),
        k if k.chars().count() == 1 => {
            let c = k.chars().next().unwrap();
            ("", c.to_ascii_uppercase() as u32, k.into())
        }
        other => bail!("unknown key {other}"),
    })
}

/// `tapify --web stdio`: one JSON op per line in, one answer per line out, on one page.
pub fn stdio(opts: &Options) -> Result<()> {
    let mut b = Browser::launch(opts)?;
    let mut page = b.new_page(opts.viewport)?;
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let out = match serde_json::from_str::<Value>(&line).map_err(anyhow::Error::from).and_then(|r| {
            if r["op"] == "quit" {
                Ok(Value::Null)
            } else {
                page.call(&r)
            }
        }) {
            Ok(Value::Null) => break,
            Ok(v) => v,
            Err(e) => json!({ "error": format!("{e:#}") }),
        };
        println!("{out}");
    }
    Ok(())
}

/// `tapify --web run <file|->`: a JSON array of ops, stopping at the first failure.
pub fn run(opts: &Options, source: &str) -> Result<()> {
    let text = if source == "-" { std::io::read_to_string(std::io::stdin())? } else { std::fs::read_to_string(source)? };
    let steps: Vec<Value> = serde_json::from_str(&text)?;
    let mut b = Browser::launch(opts)?;
    let mut page = b.new_page(opts.viewport)?;
    for (i, s) in steps.iter().enumerate() {
        let out = page.call(s).with_context(|| format!("step {} {s}", i + 1))?;
        println!("{}", serde_json::to_string(&json!({ "step": i + 1, "op": s["op"], "result": out }))?);
    }
    Ok(())
}
