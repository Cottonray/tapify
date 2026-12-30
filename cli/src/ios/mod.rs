//! iOS: an XCUITest runner (`ios/TapifyAgent`) that serves the same JSON-per-line protocol
//! as the Android agent, started with `xcodebuild test-without-building`.
//!
//! A simulator shares the Mac's loopback, so the CLI dials 127.0.0.1. A real device is
//! dialled at its CoreDevice tunnel address — the IPv6 link Xcode keeps to a paired phone,
//! over USB or Wi-Fi alike — so no port forward is needed. A device build is signed with
//! the team in `TAPIFY_TEAM`; Xcode fetches the profile itself.

pub mod bench;
mod helper;
pub mod own_number;
pub mod permission;
#[cfg(target_os = "macos")]
pub mod status_bar;

use crate::device::Agent;
use anyhow::{anyhow, bail, Context, Result};
use std::cell::OnceCell;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub struct Ios {
    pub udid: String,
    port: u16,
    device: bool,
    addr: OnceCell<SocketAddr>,
}

impl Ios {
    pub fn new(udid: String) -> Result<Self> {
        let list = Command::new("xcrun").args(["simctl", "list", "devices", "-j"]).output().context("running simctl")?;
        let list: serde_json::Value = serde_json::from_slice(&list.stdout)?;
        let state = list["devices"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .flat_map(|v| v.as_array().into_iter().flatten())
            .find(|d| d["udid"] == udid.as_str())
            .map(|d| d["state"].as_str().unwrap_or("").to_string());
        let device = match state.as_deref() {
            Some("Booted") => false,
            Some(other) => bail!("simulator {udid} is {other} — boot it first (xcrun simctl boot {udid})"),
            None => {
                let d = devicectl_json(&["list", "devices"])?;
                let found = d["result"]["devices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|d| d["hardwareProperties"]["udid"] == udid.as_str() && d["hardwareProperties"]["reality"] == "physical");
                match found {
                    None => bail!("{udid} is neither a simulator nor a device this Mac knows (xcrun devicectl list devices)"),
                    Some(d) if d["connectionProperties"]["pairingState"] != "paired" => {
                        bail!("{udid} is not paired with this Mac — connect it once by USB and trust it")
                    }
                    Some(_) => true,
                }
            }
        };
        // One port per simulator, so two simulators can each have an agent.
        let hash = udid.bytes().fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619));
        Ok(Self { udid, port: 21000 + (hash % 4000) as u16, device, addr: OnceCell::new() })
    }

    /// The device's tunnel address, for other servers on it (the bench's WebDriverAgent).
    pub fn tunnel_host(&self) -> Result<String> {
        Ok(self.addr()?.ip().to_string())
    }

    pub fn is_device(&self) -> bool {
        self.device
    }

    /// Where the agent listens, from the Mac's side. For a device this asks CoreDevice for
    /// the tunnel address, which also brings the tunnel up; it changes per connection, so
    /// it is looked up once per command rather than stored.
    fn addr(&self) -> Result<SocketAddr> {
        if let Some(a) = self.addr.get() {
            return Ok(*a);
        }
        let ip: IpAddr = if self.device {
            let d = devicectl_json(&["device", "info", "details", "--device", &self.udid])?;
            let ip = d["result"]["connectionProperties"]["tunnelIPAddress"]
                .as_str()
                .ok_or_else(|| anyhow!("no tunnel to {} — is it unlocked and on USB or the same Wi-Fi?", self.udid))?;
            ip.parse().with_context(|| format!("tunnel address {ip}"))?
        } else {
            [127, 0, 0, 1].into()
        };
        Ok(*self.addr.get_or_init(|| SocketAddr::new(ip, self.port)))
    }

    /// The release folder or this checkout: the Xcode project is in `ios`, builds go to `target`.
    fn dir() -> PathBuf {
        if let Some(d) = crate::release_dir().filter(|d| d.join("ios").is_dir()) {
            return d;
        }
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    /// Build the runner unless the build is newer than its sources. Returns the .xctestrun.
    pub fn build(&self) -> Result<PathBuf> {
        let root = Self::dir();
        let derived = root.join(if self.device { "target/ios-device" } else { "target/ios" });
        let products = derived.join("Build/Products");
        let source = root.join("ios/TapifyAgent/Agent.m");
        let project = root.join("ios/TapifyAgent.xcodeproj/project.pbxproj");
        let newest_source = [&source, &project].iter().filter_map(|p| p.metadata().ok()?.modified().ok()).max();
        if let Some(run) = xctestrun(&products) {
            let built = run.metadata()?.modified()?;
            if newest_source.is_some_and(|s| s <= built) {
                return Ok(run);
            }
            std::fs::remove_file(&run)?;
        }
        let mut cmd = Command::new("xcodebuild");
        cmd.args(["build-for-testing", "-quiet", "-project"])
            .arg(root.join("ios/TapifyAgent.xcodeproj"))
            .args(["-scheme", "TapifyAgent", "-derivedDataPath"])
            .arg(&derived);
        if self.device {
            let team = std::env::var("TAPIFY_TEAM").map_err(|_| {
                anyhow!("a device build needs a signing team: set TAPIFY_TEAM to your Apple team ID (the OU of your Apple Development certificate)")
            })?;
            cmd.args(["-destination", "generic/platform=iOS", "-allowProvisioningUpdates"])
                .arg(format!("DEVELOPMENT_TEAM={team}"))
                .args(["CODE_SIGN_IDENTITY=Apple Development", "CODE_SIGN_STYLE=Automatic"]);
        } else {
            cmd.args(["-destination", "generic/platform=iOS Simulator"]);
        }
        let out = cmd.output().context("running xcodebuild")?;
        if !out.status.success() {
            bail!("building the iOS agent failed:\n{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }
        xctestrun(&products).ok_or_else(|| anyhow!("xcodebuild made no .xctestrun in {}", products.display()))
    }

    /// Answer what this side does by itself; `None` when it is for the agent.
    pub fn host(&self, req: &serde_json::Value) -> Option<Result<serde_json::Value>> {
        match req["op"].as_str() {
            Some("permission") if self.device => Some(Err(anyhow!(
                "a real iPhone takes permissions from its user alone: when the app asks, press the button with alert"
            ))),
            Some("permission") => Some(permission::set(&self.udid, req)),
            Some("apps") if !self.device => Some(permission::apps(&self.udid)),
            Some("sim") if self.device => Some(Err(anyhow!("a real iPhone's number is its owner's: it is not changed"))),
            Some("sim") if ["carrier", "operator", "country"].iter().any(|k| !req[k].is_null()) => {
                Some(Err(anyhow!("an iPhone app gets no carrier since iOS 16.4, so there is nothing to change: give number alone")))
            }
            Some("sim") => Some(own_number::perform(&self.udid, req)),
            _ => None,
        }
    }

    /// Answer one request, here or in the agent.
    pub fn handle(&self, agent: &mut Agent, req: &serde_json::Value) -> Result<serde_json::Value> {
        self.host(req).unwrap_or_else(|| agent.call(req))
    }

    fn connect(&self) -> Option<Agent> {
        let mut a = Agent::connect_to(self.addr().ok()?).ok()?;
        a.call(&serde_json::json!({"op": "ping"})).ok()?;
        Some(a)
    }

    /// Start the agent in the background unless one already answers. Returns a connection.
    pub fn start(&self) -> Result<Agent> {
        if let Some(a) = self.connect() {
            return Ok(a);
        }
        let run = self.build()?;
        let log = Self::dir().join(format!("target/{}.log", self.udid));
        let mut cmd = Command::new("xcodebuild");
        cmd.arg("test-without-building")
            .arg("-xctestrun")
            .arg(&run)
            .args(["-destination", &format!("id={}", self.udid)])
            .env("TEST_RUNNER_TAPIFY_PORT", self.port.to_string())
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&log)?)
            .stderr(std::fs::OpenOptions::new().append(true).open(&log)?);
        // Its own process group, so it outlives this command (like `start` on Android).
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().context("running xcodebuild")?;
        let until = Instant::now() + Duration::from_secs(180);
        let mut told = false;
        loop {
            if let Some(a) = self.connect() {
                return Ok(a);
            }
            if self.device && !told && std::fs::read_to_string(&log).is_ok_and(|l| l.contains("is locked")) {
                eprintln!("waiting for {} to be unlocked", self.udid);
                told = true;
            }
            if let Ok(Some(status)) = child.try_wait() {
                let tail = std::fs::read_to_string(&log).unwrap_or_default();
                let tail: Vec<_> = tail.lines().rev().take(30).collect();
                bail!("xcodebuild exited ({status}) before the agent came up:\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n"));
            }
            if Instant::now() > until {
                child.kill().ok();
                bail!("the agent did not come up in 180 s; see {}", log.display());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Ask the agent to finish its test and wait until the port is closed, so the
    /// simulator's UI-testing slot is free for whoever comes next.
    pub fn stop(&self) -> Result<()> {
        let addr = self.addr()?;
        if let Ok(mut a) = Agent::connect_to(addr) {
            let _ = a.call(&serde_json::json!({"op": "quit"}));
        }
        let until = Instant::now() + Duration::from_secs(10);
        while Agent::connect_to(addr).is_ok() {
            if Instant::now() > until {
                bail!("the agent on port {} did not quit", self.port);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // xcodebuild needs a moment after the test ends to release the runner.
        let until = Instant::now() + Duration::from_secs(20);
        while self.runner_alive() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        // If xcodebuild was killed rather than finishing, the runner may still be up on a phone.
        self.terminate_on_device("TapifyAgent-Runner")?;
        Ok(())
    }

    fn runner_alive(&self) -> bool {
        Command::new("pgrep")
            .args(["-f", &format!("test-without-building.*id={}", self.udid)])
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// On a device, end processes whose executable path contains `name`. Killing xcodebuild
    /// on the Mac does not end the test runner on a phone: it stays up (and iOS keeps showing
    /// "Automation Running") until it is terminated here.
    pub fn terminate_on_device(&self, name: &str) -> Result<()> {
        if !self.device {
            return Ok(());
        }
        let d = devicectl_json(&["device", "info", "processes", "--device", &self.udid])?;
        let pids: Vec<String> = d["result"]["runningProcesses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["executable"].as_str().is_some_and(|e| e.contains(name)))
            .filter_map(|p| p["processIdentifier"].as_u64().map(|n| n.to_string()))
            .collect();
        for pid in pids {
            devicectl_json(&["device", "process", "terminate", "--device", &self.udid, "--pid", &pid]).ok();
        }
        Ok(())
    }

    /// Start `bundle` fresh: killed if running, then launched.
    pub fn relaunch(&self, bundle: &str) -> Result<()> {
        if self.device {
            devicectl_json(&["device", "process", "launch", "--terminate-existing", "--device", &self.udid, bundle])?;
        } else {
            self.simctl(&["terminate", &self.udid, bundle]).ok();
            self.simctl(&["launch", &self.udid, bundle])?;
        }
        Ok(())
    }

    pub fn simctl(&self, args: &[&str]) -> Result<String> {
        let out = Command::new("xcrun").arg("simctl").args(args).output().context("running simctl")?;
        if !out.status.success() {
            bail!("simctl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

fn xctestrun(products: &Path) -> Option<PathBuf> {
    std::fs::read_dir(products)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|x| x == "xctestrun"))
}

/// Run `xcrun devicectl <args>` and return its JSON output.
pub fn devicectl_json(args: &[&str]) -> Result<serde_json::Value> {
    static CALLS: AtomicU32 = AtomicU32::new(0); // `serve` calls this from several threads
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let file = std::env::temp_dir().join(format!("tapify-devicectl-{}-{call}.json", std::process::id()));
    let out = Command::new("xcrun")
        .arg("devicectl")
        .args(args)
        .args(["--quiet", "--json-output"])
        .arg(&file)
        .output()
        .context("running devicectl")?;
    let json = std::fs::read(&file);
    std::fs::remove_file(&file).ok();
    if !out.status.success() {
        bail!("devicectl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(serde_json::from_slice(&json?)?)
}
