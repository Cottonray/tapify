//! The phone number of a simulator. It has no SIM; what iOS offers in a phone number field is the number on
//! the owner's contact card, so that is the one to read and change.

use super::install::output;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

const SOURCE: &str = include_str!("own_number.m");
/// Goes into a section of the program. In its signature, the Mac itself would refuse to start it.
const RIGHTS: &str = include_str!("own_number.plist");

/// Only a program inside the simulator can reach its contacts. Built once, with the Xcode that runs the simulator.
fn helper() -> Result<PathBuf> {
    static BUILT: Mutex<Option<PathBuf>> = Mutex::new(None);
    let mut built = BUILT.lock().unwrap();
    if let Some(program) = built.as_ref().filter(|p| p.exists()) {
        return Ok(program.clone());
    }
    let dir = std::env::temp_dir().join(format!("tapify-own-number-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let (source, rights, program) = (dir.join("own_number.m"), dir.join("own_number.plist"), dir.join("own_number"));
    std::fs::write(&source, SOURCE)?;
    std::fs::write(&rights, RIGHTS)?;
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x86_64" };
    output(
        Command::new("/usr/bin/xcrun")
            .args(["-sdk", "iphonesimulator", "clang", "-target", &format!("{arch}-apple-ios16.0-simulator"), "-fobjc-arc"])
            .args(["-framework", "Foundation", "-framework", "Contacts"])
            .arg(format!("-Wl,-sectcreate,__TEXT,__entitlements,{}", rights.display()))
            .arg(&source)
            .arg("-o")
            .arg(&program),
    )
    .context("building the contacts helper")?;
    Ok(built.insert(program).clone())
}

/// `{"number": "010-1234-5678"}` changes it; without one it is only read.
pub fn perform(udid: &str, body: &Value) -> Result<Value> {
    let number = body["number"].as_str();
    if let Some(n) = number {
        check(n)?;
    }
    let now = output(Command::new("/usr/bin/xcrun").args(["simctl", "spawn", udid]).arg(helper()?).args(number))?;
    let now = now.trim();
    if number.is_some_and(|n| n != now) {
        bail!("the number did not change");
    }
    Ok(json!({"number": now}))
}

fn check(number: &str) -> Result<()> {
    let digits = number.bytes().filter(u8::is_ascii_digit).count();
    if !(3..=15).contains(&digits) || !number.bytes().all(|b| b.is_ascii_digit() || b"+- ()".contains(&b)) || number.trim() != number {
        bail!("not a phone number: {number:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_phone_numbers_are_accepted() {
        for good in ["010-1234-5678", "+82 10-1234-5678", "(415) 555-3695", "112"] {
            assert!(check(good).is_ok(), "{good}");
        }
        for bad in ["", "12", "010-1234-5678 ", "--help", "01012345678x", "1234567890123456"] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_helper_builds() {
        let program = helper().unwrap();
        assert!(program.exists());
        std::fs::remove_dir_all(program.parent().unwrap()).unwrap();
    }
}
