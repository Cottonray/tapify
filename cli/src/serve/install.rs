//! Installs an app the master sends in pieces: a zip holding one `.app` for a simulator, an `.ipa` for an iPhone.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_ZIP: u64 = 600 << 20;
const MAX_APP: u64 = 2 << 30;

struct Upload {
    id: String,
    dir: PathBuf,
    file: File,
    size: u64,
    offset: u64,
}

impl Drop for Upload {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).ok();
    }
}

/// Takes the folder with the finished `app.zip` in it.
type Put = fn(udid: &str, dir: &Path) -> Result<()>;

pub struct Installer {
    upload: Option<Upload>,
    put: Put,
}

fn output(command: &mut Command) -> Result<String> {
    let out = command.output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl Installer {
    pub fn simulator() -> Self {
        Self { upload: None, put: on_simulator }
    }

    pub fn phone() -> Self {
        Self { upload: None, put: on_phone }
    }

    pub fn perform(&mut self, udid: &str, body: &Value) -> Result<Value> {
        let id = body["id"].as_str().filter(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));
        let id = id.ok_or_else(|| anyhow!("bad upload id"))?;
        if body["phase"] == "begin" {
            let size = body["size"].as_u64().filter(|s| (4..=MAX_ZIP).contains(s)).ok_or_else(|| anyhow!("bad app size"))?;
            self.upload = None;
            let dir = std::env::temp_dir().join(format!("tapify-app-{id}"));
            fs::create_dir(&dir)?;
            let file = File::create_new(dir.join("app.zip"))?;
            self.upload = Some(Upload { id: id.into(), dir, file, size, offset: 0 });
            return Ok(json!({"ok": true}));
        }
        let upload = self.upload.as_mut().filter(|u| u.id == id).ok_or_else(|| anyhow!("no such upload; start again"))?;
        match body["phase"].as_str() {
            Some("chunk") => {
                let data = base64::engine::general_purpose::STANDARD.decode(body["data"].as_str().unwrap_or_default())?;
                if body["offset"].as_u64() != Some(upload.offset) || data.is_empty() || upload.offset + data.len() as u64 > upload.size {
                    bail!("a piece of the app is out of place");
                }
                upload.file.write_all(&data)?;
                upload.offset += data.len() as u64;
            }
            Some("finish") => {
                let upload = self.upload.take().unwrap(); // removed from disk however this ends
                if upload.offset != upload.size {
                    bail!("the app did not arrive completely");
                }
                (self.put)(udid, &upload.dir)?;
            }
            _ => bail!("unknown phase"),
        }
        Ok(json!({"ok": true}))
    }
}

fn on_phone(udid: &str, dir: &Path) -> Result<()> {
    let ipa = dir.join("app.ipa"); // devicectl goes by the extension
    fs::rename(dir.join("app.zip"), &ipa)?;
    output(Command::new("/usr/bin/xcrun").args(["devicectl", "device", "install", "app", "--device", udid, "--timeout", "170"]).arg(&ipa))
        .context("devicectl install")?;
    Ok(())
}

fn on_simulator(udid: &str, dir: &Path) -> Result<()> {
    let zip = dir.join("app.zip");
    let names = output(Command::new("/usr/bin/unzip").arg("-Z1").arg(&zip))?;
    if names.lines().any(|n| n.starts_with('/') || n.contains('\\') || n.split('/').any(|p| p == "..")) {
        bail!("the zip has a path that leaves its folder");
    }
    let listing = output(Command::new("/usr/bin/unzip").args(["-Z", "-l"]).arg(&zip))?;
    check_listing(&listing)?;
    let expanded = dir.join("expanded");
    output(Command::new("/usr/bin/unzip").arg("-q").arg(&zip).arg("-d").arg(&expanded))?;
    let apps: Vec<PathBuf> =
        fs::read_dir(&expanded)?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "app")).collect();
    let [app] = apps.as_slice() else { bail!("zip exactly one simulator .app") };
    output(Command::new("/usr/bin/xcrun").args(["simctl", "install", udid]).arg(app)).context("simctl install")?;
    Ok(())
}

/// `unzip -Z -l`: permissions, version, system, size, …
fn check_listing(listing: &str) -> Result<()> {
    let mut total = 0u64;
    for line in listing.lines() {
        match line.as_bytes().first() {
            Some(b'l') => bail!("a zip with symbolic links is not supported"),
            Some(b'-' | b'd') => total = total.saturating_add(line.split_whitespace().nth(3).and_then(|s| s.parse().ok()).unwrap_or(0)),
            _ => {}
        }
    }
    if total > MAX_APP {
        bail!("the app is too big unpacked");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_and_zip_bombs_are_refused() {
        let line = |kind: char, size: u64| format!("{kind}rwxr-xr-x  2.1 unx {size:>8} bx     9 defN 26-Dec-21 10:00 A.app/A\n");
        assert!(check_listing(&line('-', 100)).is_ok());
        assert!(check_listing(&line('l', 5)).is_err());
        assert!(check_listing(&line('-', MAX_APP).repeat(2)).is_err());
    }

    #[test]
    fn pieces_must_arrive_in_order() {
        let mut i = Installer::simulator();
        let id = format!("00000000-0000-4000-8000-{:012x}", std::process::id());
        i.perform("x", &json!({"id": id, "phase": "begin", "size": 8})).unwrap();
        i.perform("x", &json!({"id": id, "phase": "chunk", "offset": 0, "data": "AAAAAA=="})).unwrap();
        assert!(i.perform("x", &json!({"id": id, "phase": "chunk", "offset": 0, "data": "AAAAAA=="})).is_err());
        assert!(i.perform("x", &json!({"id": id, "phase": "finish"})).is_err());
        assert!(i.upload.is_none());
    }
}
