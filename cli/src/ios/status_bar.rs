//! What the status bar of a simulator says about the network. It has no SIM, so this is only a picture:
//! the connection stays the Mac's, and no app can read it. It is gone after a restart.

use super::helper::simctl;
use anyhow::{bail, Result};
use serde_json::{json, Value};

/// A name for each state, what `simctl` calls it, and the number it lists it by.
const SERVICES: [(&str, &str, &str); 3] = [("home", "active", "3"), ("searching", "searching", "1"), ("unregistered", "failed", "2")];

/// `{"carrier": "SKT", "service": "home"}` changes what is given; without either it is only read.
pub fn perform(udid: &str, body: &Value) -> Result<Value> {
    let args = arguments(body)?;
    if !args.is_empty() {
        simctl(&[&["status_bar", udid, "override"], args.as_slice()].concat())?;
    }
    let now = read(&simctl(&["status_bar", udid, "list"])?);
    for k in ["carrier", "service"] {
        if !body[k].is_null() && body[k] != now[k] {
            bail!("the {k} did not change");
        }
    }
    Ok(now)
}

fn arguments(body: &Value) -> Result<Vec<&str>> {
    let mut args = vec![];
    if let Some(name) = body["carrier"].as_str() {
        if name.is_empty() || name.trim() != name || name.starts_with('-') || name.chars().count() > 32 || name.chars().any(char::is_control) {
            bail!("not a carrier name: {name:?}");
        }
        args.extend(["--operatorName", name]);
    }
    if let Some(service) = body["service"].as_str() {
        let Some((_, mode, _)) = SERVICES.iter().find(|s| s.0 == service) else {
            bail!("service is home, searching or unregistered, not {service:?}");
        };
        args.extend(["--cellularMode", mode, "--cellularBars", if service == "home" { "4" } else { "0" }]);
    }
    Ok(args)
}

fn read(list: &str) -> Value {
    let after = |name: &str| list.lines().find_map(|l| l.trim().strip_prefix(name)).unwrap_or_default().trim();
    let mode = after("Cell Mode:").split(',').next().unwrap_or_default();
    let service = SERVICES.iter().find(|s| s.2 == mode).map_or("", |s| s.0);
    json!({"carrier": after("Operator Name:"), "service": service})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_of_simctl_is_read() {
        let list = "Current Status Bar Overrides:\n=====\nDataNetworkType: 0\nWiFi Mode: 0, WiFi Bars: 0\nCell Mode: 3, Cell Bars: 4\nOperator Name: LG U+\n";
        assert_eq!(read(list), json!({"carrier": "LG U+", "service": "home"}));
        assert_eq!(read("Current Status Bar Overrides:\n=====\n"), json!({"carrier": "", "service": ""}));
    }

    #[test]
    fn only_what_is_given_changes() {
        assert!(arguments(&Value::Null).unwrap().is_empty());
        assert_eq!(arguments(&json!({"carrier": "KT"})).unwrap(), ["--operatorName", "KT"]);
        assert_eq!(arguments(&json!({"service": "unregistered"})).unwrap(), ["--cellularMode", "failed", "--cellularBars", "0"]);
        for bad in [json!({"carrier": ""}), json!({"carrier": "--clear"}), json!({"carrier": "a\nb"}), json!({"service": "roaming"})] {
            assert!(arguments(&bad).is_err(), "{bad}");
        }
    }
}
