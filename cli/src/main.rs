//! `tapify` — one driver for Android, iOS, the web and desktop apps, without Appium or Playwright.
//!
//! ```text
//! tapify --serial emulator-5560 start [--agent path/to/libtapify_agent.so]
//! tapify --serial emulator-5560 call '{"op":"tapOn","text":"Network & internet"}'
//! tapify --serial emulator-5560 stdio     # one JSON op per line in, one answer per line out
//! tapify --serial emulator-5560 stop
//! tapify --serial emulator-5560 bench [--appium http://127.0.0.1:4723] [--rounds 5]
//!
//! tapify --udid <simulator or device> start [--app com.apple.Preferences]
//! tapify --udid <simulator> call '{"op":"tapOn","text":"General"}'
//! tapify --udid <simulator> stdio          # one JSON op per line in, one answer per line out
//! tapify --udid <simulator> stop
//! tapify --udid <simulator> bench [--appium http://127.0.0.1:4723] [--rounds 5]
//!
//! tapify serve --config agent.json         # lend simulators and desktop apps to a server
//!
//! tapify --desktop apps | permissions      # macOS and Windows
//! tapify --desktop --app TextEdit call '{"op":"dump"}'
//! tapify --desktop --app TextEdit stdio | run steps.json
//!
//! tapify --web [--chrome <path>] [--headed] [--viewport 1100x720] run steps.json
//! tapify --web stdio                       # one JSON op per line in, one answer per line out
//! tapify --web bench --playwright <dir with node_modules/playwright> [--rounds 5]
//! ```

mod bench;
#[cfg(any(target_os = "macos", windows))]
mod desktop;
mod device;
mod ios;
mod phone;
#[cfg(any(target_os = "macos", windows))]
mod serve;
mod web;

use anyhow::{bail, Result};
use std::path::PathBuf;

const USAGE: &str = "\
tapify --serial <adb serial>   start | stop | call <json> | stdio | bench
tapify --udid <ios device>     start [--app <bundle id>] | stop | call <json> | stdio | bench
tapify --web                   run <file | -> | stdio | bench --playwright <dir>
tapify --desktop               apps | permissions
tapify --desktop --app <name>  run <file | -> | stdio | call <json> | bench --agent-desktop <path>
tapify serve [--config agent.json]   (macOS and Windows)

https://github.com/Cottonray/tapify";

/// The folder a release unpacks to, when this binary came from one: the device agents sit
/// next to it. The command on PATH is a link, so links are followed.
fn release_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.canonicalize().ok()?.parent()?.to_path_buf();
    dir.join("agent").is_dir().then_some(dir)
}

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("tapify {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => {}
    }
    let web = flag(&mut args, "--web");
    let desktop = flag(&mut args, "--desktop");
    let agent_desktop = take(&mut args, "--agent-desktop").map(PathBuf::from);
    let headed = flag(&mut args, "--headed");
    let udid = take(&mut args, "--udid");
    let serial = take(&mut args, "--serial");
    let agent = take(&mut args, "--agent");
    let app = take(&mut args, "--app");
    let chrome = take(&mut args, "--chrome").map(PathBuf::from);
    let viewport = take(&mut args, "--viewport");
    let playwright = take(&mut args, "--playwright");
    let appium = take(&mut args, "--appium").unwrap_or_else(|| "http://127.0.0.1:4723".into());
    let wda = take(&mut args, "--wda").map(PathBuf::from);
    let rounds: usize = take(&mut args, "--rounds").map(|r| r.parse()).transpose()?.unwrap_or(5);

    #[cfg(any(target_os = "macos", windows))]
    if args.first().is_some_and(|a| a == "serve") {
        return serve::run(take(&mut args, "--config").map(PathBuf::from));
    }
    if let Some(udid) = udid {
        let ios = ios::Ios::new(udid)?;
        match args.first().map(String::as_str) {
            Some("start") => {
                let mut a = ios.start()?;
                if let Some(app) = app {
                    a.call(&serde_json::json!({"op": "launch", "bundleId": app}))?;
                }
                println!("agent ready on {}", ios.udid);
            }
            Some("stop") => ios.stop()?,
            Some("call") => {
                let req: serde_json::Value = serde_json::from_str(args.get(1).map(String::as_str).unwrap_or("{}"))?;
                let value = ios.host(&req).unwrap_or_else(|| ios.start()?.call(&req))?;
                println!("{}", serde_json::to_string_pretty(&value)?);
            }
            // The agent stays up afterwards: starting it again takes seconds.
            Some("stdio") => {
                let mut a = ios.start()?;
                device::serve_lines(|req| ios.handle(&mut a, req))?;
            }
            Some("bench") => ios::bench::run(&ios, &appium, wda.as_deref(), rounds)?,
            _ => bail!("usage: tapify --udid <simulator or device> start [--app <bundle id>]|stop|call <json>|stdio|bench"),
        }
        return Ok(());
    }
    if web {
        let viewport = match viewport.as_deref().unwrap_or("1280x720").split_once('x') {
            Some((w, h)) => (w.parse()?, h.parse()?),
            None => bail!("--viewport is WIDTHxHEIGHT"),
        };
        let opts = web::Options { chrome, headed, viewport };
        return match args.first().map(String::as_str) {
            Some("run") => web::run(&opts, args.get(1).map(String::as_str).unwrap_or("-")),
            Some("stdio") => web::stdio(&opts),
            Some("bench") => {
                let Some(dir) = playwright else { bail!("bench needs --playwright <dir that has node_modules/playwright>") };
                web::bench::run(&opts, rounds, std::path::Path::new(&dir))
            }
            _ => bail!("usage: tapify --web run <file|->|stdio|bench"),
        };
    }

    #[cfg(any(target_os = "macos", windows))]
    if desktop {
        return run_desktop(&args, app, agent_desktop, rounds);
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    if desktop {
        let _ = agent_desktop;
        bail!("--desktop works on macOS and Windows");
    }

    let dev = device::Device::new(serial)?;
    match args.first().map(String::as_str) {
        Some("start") => {
            let so = agent.map(PathBuf::from).map_or_else(|| default_agent(&dev.abi()?), Ok)?;
            dev.install(&so)?;
            dev.start()?;
            println!("agent ready on {}", dev.serial);
        }
        Some("stop") => dev.stop()?,
        Some("call") => {
            let req: serde_json::Value = serde_json::from_str(args.get(1).map(String::as_str).unwrap_or("{}"))?;
            let mut a = dev.start()?;
            println!("{}", serde_json::to_string_pretty(&dev.handle(&mut a, &req)?)?);
        }
        Some("stdio") => {
            let so = agent.map(PathBuf::from).map_or_else(|| default_agent(&dev.abi()?), Ok)?;
            // A leftover agent may be an older build; always run the one that matches this binary.
            dev.stop()?;
            dev.install(&so)?;
            dev.stdio(dev.start()?)?;
        }
        Some("bench") => bench::run(&dev, &appium, rounds)?,
        _ => bail!("usage: tapify --serial <id> start|stop|call <json>|stdio|bench, or tapify --web …"),
    }
    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn run_desktop(args: &[String], app: Option<String>, other: Option<PathBuf>, rounds: usize) -> Result<()> {
    let what = args.first().map(String::as_str);
    let arg = args.get(1).map(String::as_str);
    if what == Some("permissions") {
        println!("{}", desktop::permissions());
        return Ok(());
    }
    if what == Some("bench") {
        let (Some(other), Some(app)) = (other, app) else { bail!("bench needs --app <the form fixtures/desktop builds> and --agent-desktop <path of its binary>") };
        return desktop::bench::run(&other, &app, rounds);
    }
    if !matches!(what, Some("apps" | "call" | "run" | "stdio")) {
        bail!("usage: tapify --desktop apps|permissions, or --desktop --app <name> run <file|->|stdio|call <json>|bench");
    }
    let mut d = desktop::Desktop::new(app.as_deref())?;
    match what {
        Some("apps") => {
            for a in d.call(&serde_json::json!({"op": "apps"}))?.as_array().into_iter().flatten() {
                println!("{a}");
            }
        }
        Some("call") => println!("{}", serde_json::to_string_pretty(&d.call(&serde_json::from_str(arg.unwrap_or("{}"))?)?)?),
        Some("run") => {
            let text = match arg {
                None | Some("-") => std::io::read_to_string(std::io::stdin())?,
                Some(file) => std::fs::read_to_string(file)?,
            };
            for op in serde_json::from_str::<Vec<serde_json::Value>>(&text)? {
                println!("{}", d.call(&op)?);
            }
        }
        _ => device::serve_lines(|req| d.call(req))?,
    }
    Ok(())
}

fn flag(args: &mut Vec<String>, name: &str) -> bool {
    let i = args.iter().position(|a| a == name);
    i.map(|i| args.remove(i)).is_some()
}

fn take(args: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = args.iter().position(|a| a == flag)?;
    args.remove(i);
    (i < args.len()).then(|| args.remove(i))
}

/// The agent for the device's ABI: `agent/<abi>/` next to the executable (how it ships),
/// else what `cargo xtask agent` built in this checkout.
fn default_agent(abi: &str) -> Result<PathBuf> {
    let triple = match abi {
        "arm64-v8a" => "aarch64-linux-android",
        "x86_64" => "x86_64-linux-android",
        other => bail!("no agent build for ABI {other}"),
    };
    if let Some(shipped) = release_dir().map(|d| d.join("agent").join(abi).join("libtapify_agent.so")).filter(|p| p.exists()) {
        return Ok(shipped);
    }
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target")
        .join(triple)
        .join("release/libtapify_agent.so");
    if !p.exists() {
        bail!("{} is missing — run `cargo xtask agent` first", p.display());
    }
    Ok(p)
}
