//! App permissions on a simulator, set before the app asks.
//!
//! `simctl privacy` covers most of them, but not all that apps ask for, and its `all` reports success while
//! changing location alone. So each is set by name; what simctl lacks goes into the same database it writes,
//! and notifications go through a small helper built for the simulator (`notify.m`).

use super::helper::{home, run, simctl, Helper};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::process::Command;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Allow,
    Deny,
    Ask,
}

#[derive(Clone, Copy)]
enum Via {
    /// The service's names in `simctl privacy`.
    Simctl(&'static [&'static str]),
    /// Its name in the simulator's permission database (TCC.db).
    Database(&'static str),
    Notifications,
}

const NAMES: [(&str, Via); 13] = [
    ("camera", Via::Simctl(&["camera"])), // simctl takes it, though its help does not list it
    ("microphone", Via::Simctl(&["microphone"])),
    ("photos", Via::Simctl(&["photos", "photos-add"])),
    ("contacts", Via::Simctl(&["contacts"])),
    ("calendar", Via::Simctl(&["calendar"])),
    ("reminders", Via::Simctl(&["reminders"])),
    ("motion", Via::Simctl(&["motion"])),
    ("media", Via::Simctl(&["media-library"])),
    ("location", Via::Simctl(&["location"])),
    ("location-always", Via::Simctl(&["location-always"])),
    ("speech", Via::Database("kTCCServiceSpeechRecognition")),
    ("tracking", Via::Database("kTCCServiceUserTracking")),
    ("notifications", Via::Notifications),
];

/// `{bundleId, name, state}`: `name` as in `NAMES` or `all`; `state` is `allow`, `deny` or `ask`.
/// Closes the app if it runs, since an app reads some of these only once. Returns the names set.
pub fn set(udid: &str, req: &Value) -> Result<Value> {
    let bundle = req["bundleId"].as_str().ok_or_else(|| anyhow!("permission needs bundleId"))?;
    check_bundle(bundle)?;
    let state = match req["state"].as_str() {
        Some("allow") => State::Allow,
        Some("deny") => State::Deny,
        Some("ask") => State::Ask,
        _ => bail!("permission needs state: allow, deny or ask"),
    };
    let chosen = chosen(req["name"].as_str().unwrap_or_default(), state)?;
    simctl(&["get_app_container", udid, bundle]).map_err(|_| anyhow!("{bundle} is not installed"))?;
    simctl(&["terminate", udid, bundle]).ok(); // it may not be running
    for (name, via) in &chosen {
        match via {
            Via::Simctl(services) => {
                let action = match state {
                    State::Allow => "grant",
                    State::Deny => "revoke",
                    State::Ask => "reset",
                };
                for service in *services {
                    simctl(&["privacy", udid, action, service, bundle])?;
                }
                // iOS 26 reads simctl's row for photos as one from before iOS 14, and asks all the same.
                if *name == "photos" && state == State::Allow {
                    database(udid, &format!("UPDATE access SET auth_version=2 WHERE service='kTCCServicePhotos' AND client='{bundle}'"))?;
                }
            }
            Via::Database(service) => database(
                udid,
                &match state {
                    State::Ask => format!("DELETE FROM access WHERE service='{service}' AND client='{bundle}'"),
                    // 4: set by the system, which is what simctl writes.
                    _ => format!(
                        "INSERT OR REPLACE INTO access (service,client,client_type,auth_value,auth_reason,auth_version,flags) \
                         VALUES ('{service}','{bundle}',0,{},4,1,0)",
                        if state == State::Allow { 2 } else { 0 }
                    ),
                },
            )?,
            Via::Notifications => notifications(udid, bundle, state == State::Allow)?,
        }
    }
    Ok(json!(chosen.iter().map(|(name, _)| name).collect::<Vec<_>>()))
}

/// What a permission can be set for: the apps installed here, and Safari, which asks on behalf of web pages.
pub fn apps(udid: &str) -> Result<Value> {
    // simctl lists them in the old property list format.
    let list = run(
        Command::new("/bin/sh").args(["-c", "xcrun simctl listapps \"$0\" | plutil -convert json -o - -", udid]),
        "simctl listapps",
    )?;
    Ok(listed(&serde_json::from_str(&list)?))
}

fn listed(all: &Value) -> Value {
    let mut apps: Vec<(&str, &str)> = all
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, app)| app["ApplicationType"] == "User" || *id == "com.apple.mobilesafari")
        .map(|(id, app)| {
            let named = ["CFBundleDisplayName", "CFBundleName"].iter().find_map(|k| app[k].as_str().filter(|n| !n.is_empty()));
            (named.unwrap_or(id), id.as_str())
        })
        .collect();
    apps.sort();
    json!(apps.iter().map(|(name, id)| json!({"id": id, "name": name})).collect::<Vec<_>>())
}

fn chosen(name: &str, state: State) -> Result<Vec<(&'static str, Via)>> {
    if name == "all" {
        // iOS keeps one answer for location, so the wider of the two is enough to allow both.
        let skip = |n: &str| (n == "location") == (state == State::Allow) && n.starts_with("location") || n == "notifications" && state == State::Ask;
        return Ok(NAMES.into_iter().filter(|(n, _)| !skip(n)).collect());
    }
    let Some(one) = NAMES.into_iter().find(|(n, _)| *n == name) else {
        let names: Vec<_> = NAMES.iter().map(|(n, _)| *n).collect();
        bail!("no permission {name:?} on iOS: name one of {} or all", names.join(", "));
    };
    if name == "notifications" && state == State::Ask {
        bail!("iOS asks about notifications again only after the app is installed anew");
    }
    Ok(vec![one])
}

/// The id goes into SQL, so nothing but a bundle id may pass.
fn check_bundle(b: &str) -> Result<()> {
    let ok = b.contains('.') && !b.starts_with(['-', '.']) && b.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_');
    if ok { Ok(()) } else { bail!("not a bundle id: {b:?}") }
}

fn database(udid: &str, sql: &str) -> Result<()> {
    let db = home()?.join("Library/Developer/CoreSimulator/Devices").join(udid).join("data/Library/TCC/TCC.db");
    if !db.is_file() {
        bail!("the simulator has no permission database at {}", db.display());
    }
    run(Command::new("/usr/bin/sqlite3").args(["-cmd", ".timeout 3000"]).arg(&db).arg(sql), "sqlite3").map(|_| ())
}

fn notifications(udid: &str, bundle: &str, allow: bool) -> Result<()> {
    const HELPER: Helper =
        Helper { name: "notify", source: include_str!("notify.m"), rights: include_str!("notify.plist"), frameworks: &["Foundation"] };
    HELPER.run(udid, &[bundle, if allow { "2" } else { "1" }]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_ids_only() {
        assert!(check_bundle("com.example.my-app").is_ok());
        for bad in ["", "app", "-a.b", "a.b' OR 1", "a.b;c", "a b.c"] {
            assert!(check_bundle(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn lists_installed_apps_and_safari() {
        let all = json!({
            "com.example.b": {"ApplicationType": "User", "CFBundleDisplayName": "", "CFBundleName": "Bank"},
            "com.example.a": {"ApplicationType": "User"},
            "com.apple.mobilesafari": {"ApplicationType": "System", "CFBundleDisplayName": "Safari"},
            "com.apple.Passbook": {"ApplicationType": "System", "CFBundleDisplayName": "Wallet"},
        });
        assert_eq!(
            listed(&all),
            json!([{"id": "com.example.b", "name": "Bank"}, {"id": "com.apple.mobilesafari", "name": "Safari"}, {"id": "com.example.a", "name": "com.example.a"}])
        );
    }

    #[test]
    fn all_sets_one_location_and_leaves_what_cannot_be_asked_again() {
        let names = |state| chosen("all", state).unwrap().into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert!(names(State::Allow).contains(&"location-always") && !names(State::Allow).contains(&"location"));
        assert!(names(State::Deny).contains(&"location") && !names(State::Deny).contains(&"location-always"));
        assert!(names(State::Deny).contains(&"notifications") && !names(State::Ask).contains(&"notifications"));
        assert!(chosen("notifications", State::Ask).is_err() && chosen("sms", State::Allow).is_err());
    }
}
