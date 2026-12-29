//! The phone number of a simulator. It has no SIM; what iOS offers in a phone number field is the number on
//! the owner's contact card, so that is the one to read and change.

use super::helper::Helper;
use anyhow::{bail, Result};
use serde_json::{json, Value};

/// Only a program inside the simulator can reach its contacts.
const HELPER: Helper = Helper {
    name: "own-number",
    source: include_str!("own_number.m"),
    rights: include_str!("own_number.plist"),
    frameworks: &["Foundation", "Contacts"],
};

/// `{"number": "010-1234-5678"}` changes it; without one it is only read.
pub fn perform(udid: &str, body: &Value) -> Result<Value> {
    let number = body["number"].as_str();
    if let Some(n) = number {
        check(n)?;
    }
    let now = HELPER.run(udid, number.as_slice())?;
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
}
