//! Getting the agent onto a device and a connection to it.
//!
//! The device is always named explicitly. A phone left plugged into the machine must never
//! receive what was meant for an emulator.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const BOOT_DEX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/boot.dex"));
const BOOT_CLASS: &str = "tapify.Boot";
/// For `pgrep -f`: the brackets keep it from matching the shell that carries this very pattern.
const BOOT_PATTERN: &str = "[t]apify.Boot";
pub const DIR: &str = "/data/local/tmp/tapify";
/// There while this tool has the device offline, so a run that was killed can be undone by the next.
const OFFLINE: &str = "/data/local/tmp/tapify/offline";
pub const SOCKET: &str = "tapify-agent";

pub struct Device {
    pub serial: String,
}

impl Device {
    pub fn new(serial: Option<String>) -> Result<Self> {
        let serial = serial
            .or_else(|| std::env::var("ANDROID_SERIAL").ok())
            .ok_or_else(|| anyhow!("name the device: --serial <id> or ANDROID_SERIAL (see `adb devices`)"))?;
        Ok(Self { serial })
    }

    pub fn adb(&self, args: &[&str]) -> Result<String> {
        let out = Command::new("adb")
            .arg("-s")
            .arg(&self.serial)
            .args(args)
            .output()
            .context("running adb")?;
        if !out.status.success() {
            bail!("adb {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn abi(&self) -> Result<String> {
        self.adb(&["shell", "getprop", "ro.product.cpu.abi"])
    }

    /// Push the boot dex and the agent library for this device's ABI.
    pub fn install(&self, agent_so: &std::path::Path) -> Result<()> {
        let dex = std::env::temp_dir().join(format!("tapify-boot-{}.dex", std::process::id()));
        std::fs::write(&dex, BOOT_DEX)?;
        self.adb(&["shell", "mkdir", "-p", DIR])?;
        self.adb(&["push", dex.to_str().unwrap(), &format!("{DIR}/boot.dex")])?;
        self.adb(&["push", agent_so.to_str().unwrap(), &format!("{DIR}/libtapify_agent.so")])?;
        std::fs::remove_file(dex).ok();
        Ok(())
    }

    /// Take the device off every network, or put it back. Returns once Android has no default
    /// network left, or has one again.
    pub fn network(&self, on: bool) -> Result<()> {
        if !on && over_network(&self.serial) {
            bail!("{} is reached over the network, so going offline would cut it off: use a cable or an emulator", self.serial);
        }
        if !on {
            if self.offline()? {
                return Ok(()); // already so, perhaps by the user: not ours to undo
            }
            self.adb(&["shell", &format!("mkdir -p {DIR} && touch {OFFLINE}")])?;
        }
        let out = self.adb(&["shell", &format!("cmd connectivity airplane-mode {} 2>&1", if on { "disable" } else { "enable" })])?;
        if !out.is_empty() {
            self.adb(&["shell", "rm", "-f", OFFLINE]).ok();
            bail!("airplane mode needs Android 11 or later: {}", out.lines().next().unwrap_or_default());
        }
        let until = Instant::now() + Duration::from_secs(20);
        while self.offline()? == on {
            if Instant::now() > until {
                bail!("the device is still {} after 20 s", if on { "offline" } else { "online" });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if on {
            self.adb(&["shell", "rm", "-f", OFFLINE])?;
        }
        Ok(())
    }

    /// Put the network back if this tool took it away.
    fn restore_network(&self) -> Result<()> {
        if self.adb(&["shell", &format!("[ -e {OFFLINE} ] && echo yes || true")])? == "yes" {
            self.network(true)?;
        }
        Ok(())
    }

    fn offline(&self) -> Result<bool> {
        let state = self.adb(&["shell", "dumpsys connectivity | grep -m1 'Active default network'"])?;
        Ok(state.ends_with("none"))
    }

    /// Start the agent in the background unless one already answers. Returns a connection.
    pub fn start(&self) -> Result<Agent> {
        let port = self.forward()?;
        if let Ok(mut a) = Agent::connect(port) {
            if a.call(&serde_json::json!({"op": "ping"})).is_ok() {
                return Ok(a);
            }
        }
        let cmd = format!(
            "CLASSPATH={DIR}/boot.dex nohup app_process / {BOOT_CLASS} {DIR}/libtapify_agent.so {SOCKET} \
             > {DIR}/agent.log 2>&1 &"
        );
        Command::new("adb")
            .args(["-s", &self.serial, "shell", &cmd])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(mut a) = Agent::connect(port) {
                if a.call(&serde_json::json!({"op": "ping"})).is_ok() {
                    return Ok(a);
                }
            }
            if Instant::now() > until {
                let log = self.adb(&["shell", "cat", &format!("{DIR}/agent.log")]).unwrap_or_default();
                bail!("the agent did not come up. agent.log:\n{log}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `adb forward tcp:0 localabstract:<socket>`, reusing an existing forward.
    fn forward(&self) -> Result<u16> {
        let list = self.adb(&["forward", "--list"])?;
        let want = format!("localabstract:{SOCKET}");
        for line in list.lines() {
            let parts: Vec<_> = line.split_whitespace().collect();
            if parts.len() == 3 && parts[0] == self.serial && parts[2] == want {
                if let Some(p) = parts[1].strip_prefix("tcp:") {
                    return Ok(p.parse()?);
                }
            }
        }
        Ok(self.adb(&["forward", "tcp:0", &want])?.parse()?)
    }

    /// Ask the agent to quit and wait until its process is gone, so the device's single
    /// UiAutomation slot is free for whoever comes next.
    pub fn stop(&self) -> Result<()> {
        self.restore_network()?;
        self.restore_sim()?;
        let port = self.forward()?;
        if let Ok(mut a) = Agent::connect(port) {
            let _ = a.call(&serde_json::json!({"op": "quit"}));
        }
        let until = Instant::now() + Duration::from_secs(5);
        while self.running()? {
            if Instant::now() > until {
                self.adb(&["shell", "pkill", "-f", BOOT_PATTERN]).ok();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Start an app fresh from its launcher activity; `clear` also wipes its data first.
    pub fn launch(&self, package: &str, clear: bool) -> Result<()> {
        check_package(package)?;
        let found = self.adb(&["shell", &format!(
            "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER {package}"
        )])?;
        let activity = found.lines().last().unwrap_or("").trim().to_string();
        if !activity.starts_with(&format!("{package}/")) {
            bail!("{package} is not installed or has no launcher activity");
        }
        self.terminate(package)?;
        if clear {
            let out = self.adb(&["shell", &format!("pm clear {package}")])?;
            if !out.contains("Success") {
                bail!("pm clear {package}: {out}");
            }
        }
        // `$` is common in activity names, so the component goes in single quotes.
        let out = self.adb(&["shell", &format!("am start -W -n '{activity}'")])?;
        if out.contains("Error") {
            bail!("am start {activity}: {out}");
        }
        Ok(())
    }

    pub fn terminate(&self, package: &str) -> Result<()> {
        check_package(package)?;
        self.adb(&["shell", &format!("am force-stop {package}")]).map(|_| ())
    }

    /// Answer one request: app control here through adb, everything else in the agent.
    pub fn handle(&self, agent: &mut Agent, req: &Value) -> Result<Value> {
        let package = || req["package"].as_str().ok_or_else(|| anyhow!("give package"));
        match req["op"].as_str() {
            Some("launch") => {
                self.launch(package()?, req["clear"] == true)?;
                let until = Instant::now() + Duration::from_secs(10);
                while agent.call(&serde_json::json!({"op": "app"}))? != req["package"] {
                    if Instant::now() > until {
                        bail!("{} did not come to the front", package()?);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(Value::Null)
            }
            Some("terminate") => self.terminate(package()?).map(|_| Value::Null),
            Some("network") => self.network(req["on"].as_bool().ok_or_else(|| anyhow!("network needs on: true or false"))?).map(|_| Value::Null),
            Some("permission") => self.permission(req),
            Some("sim") => self.sim(req),
            _ => agent.call(req),
        }
    }

    /// One JSON op per line in, `{"ok":true,"value":…}` or `{"ok":false,"error":…}` per line out.
    /// Ends on `quit` or end of input, and gives the device's UiAutomation slot back either way.
    pub fn stdio(&self, mut agent: Agent) -> Result<()> {
        let served = serve_lines(|req| self.handle(&mut agent, req));
        drop(agent);
        self.stop()?;
        served
    }

    fn running(&self) -> Result<bool> {
        Ok(!self.adb(&["shell", &format!("pgrep -f {BOOT_PATTERN} || true")])?.is_empty())
    }
}

/// One JSON op per line in, `{"ok":true,"value":…}` or `{"ok":false,"error":…}` per line out,
/// until `quit` or the end of input.
pub fn serve_lines(mut handle: impl FnMut(&Value) -> Result<Value>) -> Result<()> {
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(req) if req["op"] == "quit" => break,
            Ok(req) => handle(&req),
            Err(e) => Err(e.into()),
        };
        let reply = match answer {
            Ok(value) => serde_json::json!({"ok": true, "value": value}),
            Err(e) => serde_json::json!({"ok": false, "error": format!("{e:#}")}),
        };
        let mut out = std::io::stdout().lock();
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    Ok(())
}

/// adb itself comes in over the network: `192.168.0.5:5555`, or a paired device found by mDNS.
fn over_network(serial: &str) -> bool {
    serial.contains(':') || serial.ends_with("._tcp")
}

/// Package names go into a device shell line, so nothing but a package name may pass.
pub fn check_package(p: &str) -> Result<()> {
    let ok = p.contains('.') && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    if ok { Ok(()) } else { bail!("not a package name: {p:?}") }
}

#[cfg(test)]
mod tests {
    use super::{check_package, over_network};

    #[test]
    fn a_device_reached_over_the_network_is_told_apart() {
        for wireless in ["192.168.0.5:5555", "adb-R3C-x._adb-tls-connect._tcp"] {
            assert!(over_network(wireless), "{wireless}");
        }
        for wired in ["emulator-5554", "R3CX70PT6VJ"] {
            assert!(!over_network(wired), "{wired}");
        }
    }

    #[test]
    fn package_names_only() {
        assert!(check_package("com.android.settings").is_ok());
        for bad in ["", "settings", "a.b; reboot", "a.b'", "a.b$(id)", "a.b\nid"] {
            assert!(check_package(bad).is_err(), "{bad:?}");
        }
    }
}

/// A connection to a running agent.
pub struct Agent {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Agent {
    pub fn connect(port: u16) -> Result<Self> {
        Self::connect_to(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
    }

    pub fn connect_to(addr: std::net::SocketAddr) -> Result<Self> {
        let s = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        s.set_nodelay(true)?;
        Ok(Self { reader: BufReader::new(s.try_clone()?), writer: s })
    }

    /// Send one request; `Err` when the agent reports a failure.
    pub fn call(&mut self, req: &Value) -> Result<Value> {
        // Scrolling to something can walk a hundred pages; everything else answers within the minute.
        let wait = if req["op"] == "scrollTo" { 300 } else { 60 };
        self.writer.set_read_timeout(Some(Duration::from_secs(wait)))?;
        writeln!(self.writer, "{req}")?;
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            bail!("the agent closed the connection");
        }
        let reply: Value = serde_json::from_str(&line)?;
        if reply["ok"] == true {
            Ok(reply["value"].clone())
        } else {
            bail!("{}", reply["error"].as_str().unwrap_or("agent error"))
        }
    }
}
