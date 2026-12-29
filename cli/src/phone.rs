//! What a test settles on an Android phone before it starts: an app's permissions and, on an emulator, its SIM.

use crate::device::{check_package, Device, DIR};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// The SIM as it was before this tool changed it, so `stop` can put it back, even after a run that was killed.
const SIM: &str = "/data/local/tmp/tapify/sim";
const CARRIER: [&str; 2] = ["gsm.sim.operator.alpha", "gsm.operator.alpha"];
const OPERATOR: [&str; 2] = ["gsm.sim.operator.numeric", "gsm.operator.numeric"];
const COUNTRY: [&str; 2] = ["gsm.sim.operator.iso-country", "gsm.operator.iso-country"];

/// The permissions behind a name. Android versions differ, so an app has some of them, not all.
fn permissions(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "camera" => &["CAMERA"],
        "microphone" => &["RECORD_AUDIO"],
        "photos" => &["READ_MEDIA_IMAGES", "READ_MEDIA_VIDEO", "READ_MEDIA_VISUAL_USER_SELECTED", "READ_EXTERNAL_STORAGE", "WRITE_EXTERNAL_STORAGE"],
        "media" => &["READ_MEDIA_AUDIO"],
        "contacts" => &["READ_CONTACTS", "WRITE_CONTACTS", "GET_ACCOUNTS"],
        "calendar" => &["READ_CALENDAR", "WRITE_CALENDAR"],
        "location" => &["ACCESS_FINE_LOCATION", "ACCESS_COARSE_LOCATION"],
        "location-always" => &["ACCESS_FINE_LOCATION", "ACCESS_COARSE_LOCATION", "ACCESS_BACKGROUND_LOCATION"],
        "motion" => &["ACTIVITY_RECOGNITION"],
        "bluetooth" => &["BLUETOOTH_CONNECT", "BLUETOOTH_SCAN", "BLUETOOTH_ADVERTISE"],
        "notifications" => &["POST_NOTIFICATIONS"],
        "phone" => &["READ_PHONE_STATE", "READ_PHONE_NUMBERS", "CALL_PHONE", "ANSWER_PHONE_CALLS"],
        "sms" => &["READ_SMS", "RECEIVE_SMS", "SEND_SMS"],
        _ => return None,
    })
}

/// The runtime permissions the app declares, as `dumpsys package` lists them for the first user.
fn declared(dump: &str) -> Vec<&str> {
    let mut lines = dump.lines().skip_while(|l| l.trim() != "runtime permissions:").skip(1);
    std::iter::from_fn(|| lines.next()?.trim().split_once(": granted=").map(|(name, _)| name)).collect()
}

fn text<'a>(req: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match &req[key] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        _ => bail!("sim: {key} is text"),
    }
}

impl Device {
    /// `{package, name, state}`: `name` as in `permissions`, a full Android name, `overlay`, or `all` the app
    /// declares; `state` is `allow`, `deny` or `ask`. Taking a permission away closes the app. Returns what was set.
    pub fn permission(&self, req: &Value) -> Result<Value> {
        let package = req["package"].as_str().ok_or_else(|| anyhow!("permission needs package"))?;
        check_package(package)?;
        let name = req["name"].as_str().unwrap_or_default();
        let state = req["state"].as_str().unwrap_or_default();
        if !matches!(state, "allow" | "deny" | "ask") {
            bail!("permission needs state: allow, deny or ask");
        }
        if name == "overlay" {
            // Drawing over other apps is a switch in Settings, not something an app can ask for.
            let mode = if state == "allow" { "allow" } else { "default" };
            let out = self.adb(&["shell", &format!("appops set {package} SYSTEM_ALERT_WINDOW {mode} 2>&1")])?;
            if !out.is_empty() {
                bail!("{}", out.lines().next().unwrap_or_default());
            }
            return Ok(json!([name]));
        }
        let dump = self.adb(&["shell", &format!("dumpsys package {package}")])?;
        if dump.contains("Unable to find package") {
            bail!("{package} is not installed");
        }
        let declared = declared(&dump);
        let chosen: Vec<&str> = match permissions(name) {
            Some(names) => declared.into_iter().filter(|d| d.strip_prefix("android.permission.").is_some_and(|d| names.contains(&d))).collect(),
            None if name == "all" => declared,
            None if name.contains('.') => declared.into_iter().filter(|d| *d == name).collect(),
            None => bail!("no permission {name:?} on Android: see the README for the names, or give the full one (android.permission.…)"),
        };
        if chosen.is_empty() && name != "all" {
            bail!("{package} does not declare {name}, so there is nothing to {state}");
        }
        let mut script = String::from("set -e\n");
        for p in &chosen {
            check_package(p)?;
            // "user-fixed" is what choosing "Don't allow" for good leaves: the app may ask, and nothing comes up.
            script += &match state {
                "allow" => format!("pm grant {package} {p}\npm clear-permission-flags {package} {p} user-set user-fixed\n"),
                "deny" => format!("pm revoke {package} {p}\npm set-permission-flags {package} {p} user-set user-fixed\n"),
                _ => format!("pm revoke {package} {p}\npm clear-permission-flags {package} {p} user-set user-fixed\n"),
            };
        }
        self.adb(&["shell", &script])?;
        // `pm` ends well even when it did nothing.
        let dump = self.adb(&["shell", &format!("dumpsys package {package}")])?;
        let want = format!("granted={}", state == "allow");
        for p in &chosen {
            if !dump.lines().any(|l| l.trim().strip_prefix(p).is_some_and(|l| l.trim_start_matches(": ").starts_with(&want))) {
                bail!("Android did not {state} {p}");
            }
        }
        Ok(json!(chosen))
    }

    /// Reads an emulator's SIM, after changing what is given: `{number, carrier, operator, country}`.
    pub fn sim(&self, req: &Value) -> Result<Value> {
        if self.adb(&["shell", "getprop ro.boot.qemu"])? != "1" {
            bail!("{} is a real phone: its number and carrier come from the SIM card in it. Use an emulator", self.serial);
        }
        let (number, carrier, operator, country) = (text(req, "number")?, text(req, "carrier")?, text(req, "operator")?, text(req, "country")?);
        let number = number.map(|n| n.chars().filter(|c| !matches!(c, ' ' | '-')).collect::<String>());
        check_sim(number.as_deref(), carrier, operator, country)?;
        let before = self.read_sim()?;
        if number.is_none() && carrier.is_none() && operator.is_none() && country.is_none() {
            return Ok(before);
        }
        self.adb(&["shell", &format!("mkdir -p {DIR}; [ -e {SIM} ] || echo '{before}' > {SIM}")])?;
        self.write_sim(&before, number.as_deref(), carrier, operator, country)
    }

    fn write_sim(&self, now: &Value, number: Option<&str>, carrier: Option<&str>, operator: Option<&str>, country: Option<&str>) -> Result<Value> {
        let mut names = [(CARRIER, carrier), (OPERATOR, operator), (COUNTRY, country)].map(|(props, v)| (props, v.map(String::from)));
        if let Some(number) = number.filter(|n| now["number"] != *n) {
            self.renumber(number)?;
            // The phone service came back with the SIM's own names; what was there and is not being changed returns too.
            for ((_, value), key) in names.iter_mut().zip(["carrier", "operator", "country"]) {
                *value = value.take().or_else(|| now[key].as_str().map(String::from));
            }
        }
        let script: String = names
            .iter()
            .filter_map(|(props, value)| Some((props, value.as_deref()?)))
            .flat_map(|(props, value)| props.map(|p| format!("su 0 setprop {p} '{value}'\n")))
            .collect();
        if !script.is_empty() {
            self.adb(&["shell", &script])?;
        }
        let after = self.read_sim()?;
        for (key, want) in [("number", number), ("carrier", carrier), ("operator", operator), ("country", country)] {
            if want.is_some_and(|w| after[key] != w) {
                bail!("the emulator did not take the {key}: it is {}", after[key]);
            }
        }
        Ok(after)
    }

    /// The modem takes the new number at once, but Android read the SIM long ago: its phone service starts over.
    fn renumber(&self, number: &str) -> Result<()> {
        if !self.serial.starts_with("emulator-") {
            bail!("the number goes in through the emulator's console, which {} has not: run this where it is emulator-<port>", self.serial);
        }
        let said = self.adb(&["emu", "phonenumber", number])?;
        if said.contains("KO") {
            bail!("the emulator refused the number: {said}");
        }
        self.adb(&["shell", "su 0 killall com.android.phone"])?;
        let start = Instant::now();
        let mut seen = None;
        loop {
            // The SIM is gone for a moment, so failing to read it is not news yet.
            if let Some(s) = self.read_sim().ok().filter(|s| s["number"] == number && s["state"] == "LOADED") {
                // The carrier's name follows the SIM, or stays empty. Setting it any sooner would be undone.
                if s["carrier"] != "" || seen.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(3) {
                    return Ok(());
                }
            }
            if start.elapsed() > Duration::from_secs(40) {
                bail!("Android still has the old number after 40 s");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn read_sim(&self) -> Result<Value> {
        let out = self.adb(&["shell", &format!(
            "for p in {} {} {} gsm.sim.state; do getprop $p; done; \
             su 0 content query --uri content://telephony/siminfo --projection number --where 'sim_id>=0' 2>&1",
            CARRIER[0], OPERATOR[0], COUNTRY[0]
        )])?;
        // `adb` trims the output, and the first property may be empty.
        let mut lines: Vec<&str> = out.lines().collect();
        while lines.len() < 5 {
            lines.insert(0, "");
        }
        let row = lines[4..].join(" ");
        if row.contains("su:") || row.contains("not found") || row.contains("Exception") {
            bail!("this emulator image has no root: use one without Google Play");
        }
        // Android puts a + in front of whatever the SIM holds.
        let number = row.split_once("number=").map_or("", |(_, n)| n.trim().trim_start_matches('+'));
        Ok(json!({"number": number, "carrier": lines[0], "operator": lines[1], "country": lines[2], "state": lines[3]}))
    }

    /// Put the SIM back if this tool changed it.
    pub fn restore_sim(&self) -> Result<()> {
        let saved = self.adb(&["shell", &format!("cat {SIM} 2>/dev/null || true")])?;
        if saved.is_empty() {
            return Ok(());
        }
        let was: Value = serde_json::from_str(&saved)?;
        let of = |key: &str| was[key].as_str().filter(|v| !v.is_empty());
        self.write_sim(&self.read_sim()?, of("number"), of("carrier"), of("operator"), of("country"))?;
        self.adb(&["shell", "rm", "-f", SIM]).map(|_| ())
    }
}

/// These go into a shell line on the device.
fn check_sim(number: Option<&str>, carrier: Option<&str>, operator: Option<&str>, country: Option<&str>) -> Result<()> {
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if number.is_some_and(|n| n.len() != 11 || !digits(n)) {
        bail!("the emulator's SIM takes a number of exactly 11 digits, such as 01012345678 or 15551234567");
    }
    if carrier.is_some_and(|c| c.is_empty() || c.len() > 60 || c.chars().any(|c| c.is_control() || matches!(c, '\'' | '\\' | '"' | ','))) {
        bail!("a carrier's name is up to 60 bytes, without quotes or commas");
    }
    if operator.is_some_and(|o| !(5..=6).contains(&o.len()) || !digits(o)) {
        bail!("operator is the network's 5 or 6 digits (country, then network), such as 45005");
    }
    if country.is_some_and(|c| c.len() != 2 || !c.bytes().all(|b| b.is_ascii_lowercase())) {
        bail!("country is two small letters, such as kr");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_permissions_are_the_runtime_ones_of_the_first_user() {
        let dump = "    requested permissions:\n      android.permission.INTERNET\n    User 0: ceDataInode=1\n      runtime permissions:\n        \
                    android.permission.CAMERA: granted=false, flags=[ USER_SET]\n        android.permission.READ_SMS: granted=true\n\n    \
                    User 10:\n      runtime permissions:\n        android.permission.RECORD_AUDIO: granted=true\n";
        assert_eq!(declared(dump), ["android.permission.CAMERA", "android.permission.READ_SMS"]);
        assert!(declared("").is_empty());
    }

    #[test]
    fn a_sim_takes_only_what_the_emulator_keeps() {
        assert!(check_sim(Some("01012345678"), Some("SK Telecom"), Some("45005"), Some("kr")).is_ok());
        assert!(check_sim(None, Some("통신사"), None, None).is_ok());
        for number in ["", "+8210", "821012345678", "0101234567a"] {
            assert!(check_sim(Some(number), None, None, None).is_err(), "{number:?}");
        }
        assert!(check_sim(None, Some("a'; reboot; '"), None, None).is_err());
        assert!(check_sim(None, None, Some("45"), None).is_err() && check_sim(None, None, None, Some("KR")).is_err());
    }
}
