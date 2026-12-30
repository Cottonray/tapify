//! `tapify serve`: lends this machine to a server. A Mac can lend simulators, a Mac or a Windows
//! PC can lend desktop apps, those its owner names and no others. A Windows PC can also lend its screen.
//!
//! The machine dials out; it opens no port. See `link` for how the connection survives trouble.

mod android;
#[cfg(target_os = "macos")]
mod emulator;
mod direct;
#[cfg(target_os = "macos")]
mod hid;
#[cfg(target_os = "macos")]
mod install;
mod link;
mod net;
mod pc;
#[cfg(target_os = "macos")]
mod phones;
#[cfg(windows)]
mod screen;
#[cfg(target_os = "macos")]
mod sim;
#[cfg(target_os = "macos")]
mod sims;
#[cfg(target_os = "macos")]
mod video;

use anyhow::{anyhow, bail, Context, Result};
use link::{Event, Link};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

fn answer(link: &Link, id: &str, result: Result<Value>) {
    link.send(&match result {
        Ok(value) => json!({"id": id, "ok": value}),
        Err(e) => {
            eprintln!("{e:#}");
            json!({"id": id, "error": format!("{e:#}")})
        }
    });
}

struct Config {
    id: String,
    token: String,
    master: String,
    #[cfg(target_os = "macos")]
    udids: Vec<String>,
    #[cfg(target_os = "macos")]
    phones: Vec<String>,
    desktop: Option<Value>,
    #[cfg(target_os = "macos")]
    inspector: Vec<String>,
    android: Option<Value>,
    way: direct::Way,
}

fn config(path: Option<PathBuf>) -> Result<Config> {
    let home = std::env::home_dir().ok_or_else(|| anyhow!("no home folder"))?;
    let path = path.unwrap_or_else(|| home.join(".config/aiqa/agent.json"));
    let read = |p: &PathBuf| std::fs::read_to_string(p).with_context(|| p.display().to_string());
    // Windows editors like to put a byte order mark in front.
    let c: Value = serde_json::from_str(read(&path)?.trim_start_matches('\u{feff}')).with_context(|| path.display().to_string())?;
    let text = |key: &str| c[key].as_str().map(String::from).ok_or_else(|| anyhow!("{}: \"{key}\" is missing", path.display()));
    let strings = |key: &str| -> Vec<String> { c[key].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect() };
    let mut udids = strings("devices");
    udids.extend(c["device"].as_str().map(String::from));
    let phones = strings("phones");
    let desktop = c.get("desktop").cloned();
    if udids.is_empty() && phones.is_empty() && desktop.is_none() && c.get("android").is_none() {
        bail!("{}: name simulators in \"devices\" (xcrun simctl list devices), iPhones in \"phones\" (xcrun devicectl list devices) or apps in \"desktop\"", path.display());
    }
    if !(udids.is_empty() && phones.is_empty()) && !cfg!(target_os = "macos") {
        bail!("{}: only a Mac has simulators and iPhones to lend", path.display());
    }
    Ok(Config {
        id: text("id")?,
        token: read(&PathBuf::from(text("tokenFile")?))?.trim_start_matches('\u{feff}').trim().to_string(),
        master: text("master")?,
        #[cfg(target_os = "macos")]
        udids,
        #[cfg(target_os = "macos")]
        phones,
        desktop,
        #[cfg(target_os = "macos")]
        inspector: strings("inspector"),
        android: c.get("android").cloned(),
        way: direct::Way::new(&c)?,
    })
}

pub fn run(path: Option<PathBuf>) -> Result<()> {
    let config = config(path)?;
    let (pc, work) = config.desktop.as_ref().map(|d| pc::Pc::new(&config.id, d, config.way.clone())).transpose()?.unzip();
    let slot = Arc::new(OnceLock::new());
    let androids = config.android.as_ref().map(|a| android::Phones::new(a, config.way.clone())).transpose()?.map(Arc::new);
    #[cfg(target_os = "macos")]
    let (sims, mut hear, start) = sims::lend(&config, slot.clone());
    #[cfg(target_os = "macos")]
    let phones = phones::Phones::new(&config.phones);
    #[cfg(target_os = "macos")]
    let (iphones, mut ring) = (phones.clone(), phones.hear(slot.clone()));
    let (lent, near) = (pc.clone(), androids.clone());
    let inventory = move || {
        #[cfg(target_os = "macos")]
        let sims = sims.iter().map(sims::Device::describe).chain(iphones.describe());
        #[cfg(windows)]
        let sims = std::iter::empty();
        Value::Array(sims.chain(lent.iter().map(|p| p.describe())).chain(near.iter().flat_map(|a| a.describe())).collect())
    };
    let (mine, own) = (pc.clone(), slot.clone());
    let handler = move |event: Event| {
        if let Some(pc) = &mine {
            pc.hear(&event, own.get());
        }
        if let Some(a) = &androids {
            a.hear(&event, &own);
        }
        #[cfg(target_os = "macos")]
        {
            hear(&event);
            ring(&event);
        }
    };
    let link = Link::new(config.id, config.token, &config.master, inventory(), Box::new(handler))?;
    slot.set(link.clone()).ok();
    if let Some(pc) = &pc {
        println!("lending {} to {}", pc.lent(), config.master);
    }
    #[cfg(target_os = "macos")]
    if !config.udids.is_empty() {
        println!("lending {} simulator(s) to {}", config.udids.len(), config.master);
    }
    #[cfg(target_os = "macos")]
    if !config.phones.is_empty() {
        println!("lending {} iPhone(s) for app installs to {}", config.phones.len(), config.master);
    }
    let l = link.clone();
    let changed = Box::new(move || l.devices(inventory()));
    #[cfg(windows)]
    if let Some(pc) = &pc {
        pc.start_screen(&link);
    }
    #[cfg(target_os = "macos")]
    start(link.clone(), changed);
    #[cfg(windows)]
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        changed();
    });
    let (Some(pc), Some(work)) = (pc, work) else { return link.run() };
    let l = link.clone();
    let end = std::thread::spawn(move || {
        let end = l.run();
        pc.stop();
        end
    });
    work.run(&link);
    end.join().unwrap()
}
