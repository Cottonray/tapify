//! The iPhones this Mac lends, for app installs only. Any connection will do, a cable or the same Wi-Fi.

use super::link::{Event, Link};
use super::{answer, install};
use crate::ios::devicectl_json;
use serde_json::{json, Value};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const LOOK_EVERY: Duration = Duration::from_secs(10); // devicectl takes about a second

struct Phone {
    serial: String,
    udid: String,
    model: String,
    ready: bool,
}

#[derive(Clone)]
pub struct Phones(Arc<Mutex<Vec<Phone>>>);

impl Phones {
    pub fn new(udids: &[String]) -> Self {
        let phone = |udid: &String| Phone { serial: format!("iphone:{udid}"), udid: udid.clone(), model: "iPhone".into(), ready: false };
        let phones = Self(Arc::new(Mutex::new(udids.iter().map(phone).collect())));
        if !udids.is_empty() {
            phones.look();
            let all = phones.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(LOOK_EVERY);
                all.look();
            });
        }
        phones
    }

    pub fn describe(&self) -> Vec<Value> {
        self.0.lock().unwrap().iter().map(|p| json!({"serial": p.serial, "platform": "ios", "model": p.model, "ready": p.ready})).collect()
    }

    fn look(&self) {
        let list = devicectl_json(&["list", "devices"]).inspect_err(|e| eprintln!("{e:#}")).unwrap_or_default();
        for phone in self.0.lock().unwrap().iter_mut() {
            let seen = find(&list, &phone.udid);
            phone.ready = seen.is_some_and(reachable);
            if let Some(model) = seen.and_then(|d| d["hardwareProperties"]["marketingName"].as_str()) {
                phone.model = model.into();
            }
        }
    }

    /// What to do with what the master says. Each phone installs one app at a time.
    pub fn hear(&self, link: Arc<OnceLock<Arc<Link>>>) -> impl FnMut(&Event) + Send + use<> {
        let queues: Vec<(String, Sender<(String, Value)>)> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|phone| {
                let (jobs, todo) = channel::<(String, Value)>();
                let (udid, link) = (phone.udid.clone(), link.clone());
                std::thread::spawn(move || {
                    let mut installer = install::Installer::phone();
                    for (id, body) in todo {
                        let result = installer.perform(&udid, &body);
                        if let Some(link) = link.get() {
                            answer(link, &id, result);
                        }
                    }
                });
                (phone.serial.clone(), jobs)
            })
            .collect();
        move |event| {
            let Event::Message(m) = event else { return };
            let (Some(id), Some((route, query))) = (m["id"].as_str(), m["path"].as_str().and_then(|p| p.split_once('?'))) else { return };
            let serial = query.split('&').find_map(|p| p.strip_prefix("serial=")).unwrap_or_default().replace("%3A", ":");
            if let Some((_, jobs)) = queues.iter().find(|(s, _)| *s == serial && route == "/app-install") {
                jobs.send((id.into(), m["body"].clone())).ok();
            }
        }
    }
}

fn find<'a>(list: &'a Value, udid: &str) -> Option<&'a Value> {
    let mut all = list["result"]["devices"].as_array().into_iter().flatten();
    all.find(|d| d["hardwareProperties"]["udid"] == udid && d["hardwareProperties"]["reality"] == "physical")
}

/// The tunnel of an idle phone is "disconnected" and comes up when needed; that of one out of reach is "unavailable".
fn reachable(device: &Value) -> bool {
    let c = &device["connectionProperties"];
    c["pairingState"] == "paired" && c["tunnelState"].as_str().is_some_and(|s| s != "unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_paired_phone_in_reach_is_ready() {
        let phone = |reality: &str, pairing: &str, tunnel: &str| {
            json!({"result": {"devices": [{"hardwareProperties": {"udid": "A", "reality": reality},
                "connectionProperties": {"pairingState": pairing, "tunnelState": tunnel}}]}})
        };
        let ready = |list: &Value| find(list, "A").is_some_and(reachable);
        assert!(ready(&phone("physical", "paired", "disconnected")));
        assert!(ready(&phone("physical", "paired", "connected")));
        assert!(!ready(&phone("physical", "paired", "unavailable")));
        assert!(!ready(&phone("physical", "unpaired", "disconnected")));
        assert!(!ready(&phone("simulated", "paired", "connected")));
        assert!(!ready(&Value::Null));
    }
}
