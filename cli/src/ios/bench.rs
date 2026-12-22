//! The same Settings scenario through Appium (XCUITest driver → WebDriverAgent) and through
//! the tapify agent, on the same simulator, step by step.
//!
//! The Appium side uses the plain WebDriver calls a runner would make: find by
//! `-ios predicate string` retried every 250 ms then click, `/back`, `/source`,
//! `element/active` + `value`, with the driver's default settings. Each round starts from a
//! freshly launched Settings app; that reset is not timed.
//!
//! On a real device Appium cannot be used over Wi-Fi without its root tunnel script, so the
//! other lane there is WebDriverAgent itself — the server Appium drives, built from the
//! Appium install's own copy — reached over the same CoreDevice tunnel as the agent. That
//! drops Appium's hop, so it is the stricter comparison. Its `back` does what Appium's
//! does: the navigation bar's "Back" button, else its first button.
//!
//! The labels are those of the English Settings app. For another device language, map them:
//! `TAPIFY_BENCH_LABELS='{"General":"Allgemein","About":"Info", …}'`.

use super::Ios;
use crate::bench::{element_id, median, WebDriver};
use crate::device::Agent;
use anyhow::{anyhow, bail, Result};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const APP: &str = "com.apple.Preferences";

#[derive(Clone, Copy)]
enum Step {
    TapOn(&'static str, Option<&'static str>),
    Assert(&'static str),
    Back,
    Source,
    Type(&'static str),
    /// Drag the list up by 250 pt (device only, see `scenario`).
    Swipe,
}

const SCENARIO_STEPS: &[Step] = &[
    Step::TapOn("General", None),
    Step::Assert("About"),
    Step::Back,
    Step::TapOn("Accessibility", None),
    Step::Assert("Display & Text Size"),
    Step::Back,
    Step::Source,
    Step::TapOn("Search", Some("SearchField")),
    Step::Type("wifi"),
    Step::TapOn("Close", None),
    Step::Assert("General"),
];

/// On the phone, General sits at the bottom, under the reach of the floating search bar:
/// WebDriverAgent's click lands there and is ignored (measured — the run stops at
/// "assert About"), while the agent scrolls it clear by itself. So that both lanes can run
/// the same steps, the device scenario opens with one swipe that brings General up.
fn scenario(device: bool) -> Vec<Step> {
    let mut steps = Vec::new();
    if device {
        steps.push(Step::Swipe);
    }
    steps.extend_from_slice(SCENARIO_STEPS);
    steps
}

impl Step {
    fn label(&self) -> String {
        match self {
            Step::TapOn(t, Some(ty)) => format!("tapOn {t} ({ty})"),
            Step::TapOn(t, None) => format!("tapOn {t}"),
            Step::Assert(t) => format!("assert {t}"),
            Step::Back => "back".into(),
            Step::Source => "source".into(),
            Step::Type(t) => format!("type {t}"),
            Step::Swipe => "swipe up".into(),
        }
    }
}

/// The label as this device's language shows it.
fn shown(label: &'static str) -> &'static str {
    static LABELS: LazyLock<HashMap<String, String>> =
        LazyLock::new(|| std::env::var("TAPIFY_BENCH_LABELS").ok().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default());
    LABELS.get(label).map_or(label, String::as_str)
}

const FIND_TIMEOUT: Duration = Duration::from_secs(10);

pub fn run(ios: &Ios, appium_url: &str, wda: Option<&Path>, rounds: usize) -> Result<()> {
    let steps = scenario(ios.is_device());
    // Relaunch and let the app settle: Settings inserts rows a moment after it appears,
    // which moves the list. Each lane then sees the first screen once before the clock
    // starts (its first look at a new process is slow on both sides).
    let relaunch = || -> Result<()> {
        ios.relaunch(APP)?;
        std::thread::sleep(Duration::from_millis(4000));
        Ok(())
    };

    // ── tapify ──
    ios.stop()?;
    ios.build()?; // not timed: Appium's WebDriverAgent is prebuilt too
    // An untimed first launch installs the runner, as the other lane's first session does.
    ios.start()?;
    ios.stop()?;
    // Both lanes start their clock with the app already in front.
    relaunch()?;
    let t = Instant::now();
    let mut agent = ios.start()?;
    agent.call(&json!({"op": "activate", "bundleId": APP}))?;
    let tapify_start = t.elapsed();
    let tapify = {
        let agent = std::cell::RefCell::new(&mut agent);
        let reset = || -> Result<()> {
            relaunch()?;
            let mut a = agent.borrow_mut();
            a.call(&json!({"op": "app", "bundleId": APP}))?;
            a.call(&json!({"op": "find", "text": shown("General"), "timeout": 10000}))?;
            Ok(())
        };
        rounds_of(&steps, rounds, &reset, |step| tapify_step(&mut agent.borrow_mut(), step))?
    };
    drop(agent);
    ios.stop()?; // one UI-testing session per simulator; WebDriverAgent needs it next

    // ── Appium (simulator) or WebDriverAgent directly (device) ──
    let mut runner: Option<Child> = None;
    let (mut wd, other_start, direct) = if ios.is_device() {
        let wda = wda.ok_or_else(|| anyhow!("a device bench needs --wda <the Appium install's appium-webdriveragent folder>"))?;
        let run = build_wda(wda)?; // not timed, like the agent's build
        // An untimed first launch installs it, as Appium's first session does.
        let (child, _) = launch_wda(ios, &run)?;
        stop_wda(ios, child)?;
        relaunch()?;
        let t = Instant::now();
        let (child, mut wd) = launch_wda(ios, &run)?;
        runner = Some(child);
        wd.open_with(json!({
            "bundleId": APP,
            "arguments": [],
            "environment": {},
            "shouldWaitForQuiescence": true,
            "shouldUseTestManagerForVisibilityDetection": false,
            "maxTypingFrequency": 60,
            "shouldUseSingletonTestManager": true,
            "forceAppLaunch": false,
        }))?;
        (wd, t.elapsed(), true)
    } else {
        let caps = json!({
            "platformName": "iOS",
            "appium:automationName": "XCUITest",
            "appium:udid": ios.udid,
            "appium:bundleId": APP,
            "appium:noReset": true,
            "appium:newCommandTimeout": 300,
        });
        // An untimed first session builds and installs WebDriverAgent.
        let mut wd = WebDriver::new(appium_url)?;
        wd.open_with(caps.clone())?;
        wd.close();
        // Then shut WebDriverAgent down, so its session start is as cold as the agent's was.
        Command::new("pkill").args(["-f", &format!("xcodebuild.*WebDriverAgent.*id={}", ios.udid)]).status()?;
        ios.simctl(&["terminate", &ios.udid, "com.facebook.WebDriverAgentRunner.xctrunner"]).ok();
        std::thread::sleep(Duration::from_secs(2));
        relaunch()?;
        let mut wd = WebDriver::new(appium_url)?;
        let t = Instant::now();
        wd.open_with(caps)?;
        (wd, t.elapsed(), false)
    };
    let other = {
        let wd = std::cell::RefCell::new(&mut wd);
        let reset = || -> Result<()> {
            relaunch()?;
            wait_text(&mut wd.borrow_mut(), direct, shown("General"), None)?;
            Ok(())
        };
        rounds_of(&steps, rounds, &reset, |step| webdriver_step(&mut wd.borrow_mut(), direct, step))
    };
    wd.close();
    if let Some(child) = runner {
        stop_wda(ios, child)?;
    }
    let other = other?;
    let other_name = if direct { "wda" } else { "appium" };

    let kind = if ios.is_device() { "device" } else { "simulator" };
    println!("{kind} {} · {} rounds · median per step (ms)\n", ios.udid, rounds);
    println!("{:<30} {:>9} {:>9} {:>7}", "step", other_name, "tapify", "ratio");
    let (mut ta, mut tr) = (0.0, 0.0);
    for (i, step) in steps.iter().enumerate() {
        let a = median(other.iter().map(|r| r[i]).collect());
        let r = median(tapify.iter().map(|r| r[i]).collect());
        ta += a;
        tr += r;
        println!("{:<30} {:>9.1} {:>9.1} {:>6.1}x", step.label(), a, r, a / r);
    }
    println!("{:<30} {:>9.1} {:>9.1} {:>6.1}x", "scenario total", ta, tr, ta / tr);
    let (sa, sr) = (other_start.as_secs_f64() * 1e3, tapify_start.as_secs_f64() * 1e3);
    println!("{:<30} {:>9.1} {:>9.1} {:>6.1}x", "cold session start + app", sa, sr, sa / sr);
    Ok(())
}

fn rounds_of(
    steps: &[Step],
    rounds: usize,
    reset: &dyn Fn() -> Result<()>,
    mut step: impl FnMut(Step) -> Result<()>,
) -> Result<Vec<Vec<f64>>> {
    let mut all = Vec::new();
    for _ in 0..rounds {
        reset()?;
        let mut times = Vec::new();
        for s in steps {
            let t = Instant::now();
            step(*s).map_err(|e| anyhow!("{}: {e}", s.label()))?;
            times.push(t.elapsed().as_secs_f64() * 1e3);
        }
        all.push(times);
    }
    Ok(all)
}

fn tapify_step(a: &mut Agent, step: Step) -> Result<()> {
    let ms = FIND_TIMEOUT.as_millis() as u64;
    match step {
        Step::TapOn(t, ty) => a.call(&json!({"op": "tapOn", "text": shown(t), "type": ty, "timeout": ms}))?,
        Step::Assert(t) => {
            if a.call(&json!({"op": "find", "text": shown(t), "timeout": ms}))?.is_null() {
                bail!("not visible");
            }
            serde_json::Value::Null
        }
        Step::Back => a.call(&json!({"op": "key", "name": "back"}))?,
        Step::Source => a.call(&json!({"op": "dump"}))?,
        Step::Type(t) => a.call(&json!({"op": "type", "text": t}))?,
        Step::Swipe => a.call(&json!({"op": "swipe", "x1": 196, "y1": 550, "x2": 196, "y2": 300, "duration": 300}))?,
    };
    Ok(())
}

fn webdriver_step(wd: &mut WebDriver, direct: bool, step: Step) -> Result<()> {
    match step {
        Step::TapOn(t, ty) => {
            let el = wait_text(wd, direct, shown(t), ty)?;
            wd.post(&format!("/element/{el}/click"), json!({}))?;
        }
        Step::Assert(t) => {
            wait_text(wd, direct, shown(t), None)?;
        }
        Step::Back if direct => {
            // Appium's nativeBack, in WebDriverAgent calls.
            let bar = wd.post("/element", json!({"using": "class name", "value": "XCUIElementTypeNavigationBar"}))?;
            let bar = element_id(&bar).ok_or_else(|| anyhow!("no navigation bar"))?;
            let find = |wd: &mut WebDriver, pred: &str| -> Result<Option<String>> {
                let v = wd.post(&format!("/element/{bar}/elements"), json!({"using": "predicate string", "value": pred}))?;
                Ok(v.as_array().and_then(|a| a.first()).and_then(element_id))
            };
            let button = match find(wd, "type == 'XCUIElementTypeButton' AND label == 'Back'")? {
                Some(b) => b,
                None => find(wd, "type == 'XCUIElementTypeButton'")?.ok_or_else(|| anyhow!("no button in the navigation bar"))?,
            };
            wd.post(&format!("/element/{button}/click"), json!({}))?;
        }
        Step::Back => {
            wd.post("/back", json!({}))?;
        }
        Step::Source => {
            wd.get("/source")?;
        }
        Step::Swipe => {
            // WebDriverAgent's drag: `duration` is the press before moving, kept short.
            wd.post("/wda/dragfromtoforduration", json!({"fromX": 196, "fromY": 550, "toX": 196, "toY": 300, "duration": 0.1}))?;
        }
        Step::Type(t) => {
            // The field takes focus a moment after the tap; wait for it every 250 ms.
            let until = Instant::now() + FIND_TIMEOUT;
            let el = loop {
                if let Some(el) = wd.get("/element/active").ok().as_ref().and_then(element_id) {
                    break el;
                }
                if Instant::now() > until {
                    bail!("no active element");
                }
                std::thread::sleep(Duration::from_millis(250));
            };
            wd.post(&format!("/element/{el}/value"), json!({"text": t, "value": t.chars().map(String::from).collect::<Vec<_>>()}))?;
        }
    }
    Ok(())
}

/// Find by label, name or value (optionally of one type), retried every 250 ms.
fn wait_text(wd: &mut WebDriver, direct: bool, text: &str, ty: Option<&str>) -> Result<String> {
    // Appium's "-ios predicate string" is WebDriverAgent's "predicate string".
    let using = if direct { "predicate string" } else { "-ios predicate string" };
    let lit = text.replace('\\', "\\\\").replace('\'', "\\'");
    let mut pred = format!("(label == '{lit}' OR name == '{lit}' OR value == '{lit}') AND visible == 1");
    if let Some(ty) = ty {
        pred = format!("type == 'XCUIElementType{ty}' AND {pred}");
    }
    let until = Instant::now() + FIND_TIMEOUT;
    loop {
        if let Ok(v) = wd.post("/element", json!({"using": using, "value": pred})) {
            if let Some(id) = element_id(&v) {
                return Ok(id);
            }
        }
        if Instant::now() > until {
            bail!("not found");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Build WebDriverAgent for devices, signed with the agent's team under our bundle id.
fn build_wda(dir: &Path) -> Result<std::path::PathBuf> {
    let team = std::env::var("TAPIFY_TEAM")?;
    let derived = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/wda-device");
    let out = Command::new("xcodebuild")
        .args(["build-for-testing", "-quiet", "-project"])
        .arg(dir.join("WebDriverAgent.xcodeproj"))
        .args(["-scheme", "WebDriverAgentRunner", "-destination", "generic/platform=iOS", "-allowProvisioningUpdates", "-derivedDataPath"])
        .arg(&derived)
        .arg(format!("DEVELOPMENT_TEAM={team}"))
        .args(["CODE_SIGN_IDENTITY=Apple Development", "CODE_SIGN_STYLE=Automatic", "PRODUCT_BUNDLE_IDENTIFIER=com.cottonray.tapify.wda"])
        .output()?;
    if !out.status.success() {
        bail!("building WebDriverAgent failed:\n{}", String::from_utf8_lossy(&out.stderr));
    }
    std::fs::read_dir(derived.join("Build/Products"))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|x| x == "xctestrun"))
        .ok_or_else(|| anyhow!("no WebDriverAgent .xctestrun"))
}

/// Start WebDriverAgent on the device and wait until /status answers over the tunnel.
fn launch_wda(ios: &Ios, run: &Path) -> Result<(Child, WebDriver)> {
    let mut child = Command::new("xcodebuild")
        .arg("test-without-building")
        .arg("-xctestrun")
        .arg(run)
        .args(["-destination", &format!("id={}", ios.udid)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let host = ios.tunnel_host()?;
    let until = Instant::now() + Duration::from_secs(180);
    loop {
        let mut wd = WebDriver::at(&host, 8100);
        if wd.status().is_ok() {
            return Ok((child, wd));
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!("WebDriverAgent's xcodebuild exited ({status})");
        }
        if Instant::now() > until {
            child.kill().ok();
            bail!("WebDriverAgent did not come up in 180 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Kill its xcodebuild, then the runner on the phone, which killing xcodebuild leaves up.
fn stop_wda(ios: &Ios, mut child: Child) -> Result<()> {
    child.kill().ok();
    child.wait().ok();
    ios.terminate_on_device("WebDriverAgentRunner-Runner")?;
    let host = ios.tunnel_host()?;
    let until = Instant::now() + Duration::from_secs(20);
    while WebDriver::at(&host, 8100).status().is_ok() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}
