//! The desktop apps this machine lends. Only what its owner listed can be started, under the
//! names given there, and only what this agent started can be read, operated or quit.

use super::link::{Event, Link};
use super::answer;
use crate::desktop::{permissions, Desktop};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

/// What the master may ask for. `activate`, `apps` and `attach` are not among them: they would
/// take the owner's screen, or reach apps that are not lent.
const OPS: [&str; 19] = [
    "ping", "screenshot", "launch", "terminate", "windows", "dump", "find", "assert", "tapOn", "tap", "drag", "fill", "type", "setText", "key", "select", "menu", "scroll",
    "scrollTo",
];

enum Job {
    Op(String, Value),
    /// The master started over: what it had running is nobody's now.
    Quit,
    /// This agent is done.
    Stop,
}

pub struct Pc {
    serial: String,
    name: String,
    apps: Map<String, Value>,
    jobs: Sender<Job>,
}

impl Pc {
    pub fn new(id: &str, config: &Value) -> Result<(Arc<Pc>, Work)> {
        let apps = config["apps"].as_object().cloned().unwrap_or_default();
        if apps.is_empty() || apps.values().any(|a| !a.is_string()) {
            bail!("\"desktop\" needs \"apps\": {{\"name to show\": \"path, bundle id or program name\"}}");
        }
        let (jobs, queue) = channel();
        let name = config["name"].as_str().unwrap_or(id).to_string();
        let pc = Arc::new(Pc { serial: format!("desktop:{id}"), name, apps, jobs });
        Ok((pc.clone(), Work { pc, queue }))
    }

    pub fn apps(&self) -> String {
        self.apps.keys().cloned().collect::<Vec<_>>().join(", ")
    }

    pub fn describe(&self) -> Value {
        let p = permissions();
        let ready = p["accessibility"] == true && p["screenRecording"] == true || p["desktop"] == true;
        json!({"serial": self.serial, "platform": "desktop", "os": std::env::consts::OS, "model": self.name, "ready": ready,
               "apps": self.apps.keys().collect::<Vec<_>>()})
    }

    pub fn hear(&self, event: &Event) {
        match event {
            Event::Reset => drop(self.jobs.send(Job::Quit)),
            Event::Message(m) => {
                let (Some(id), Some(path)) = (m["id"].as_str(), m["path"].as_str()) else { return };
                if path.replace("%3A", ":") == format!("/desktop?serial={}", self.serial) {
                    self.jobs.send(Job::Op(id.into(), m["body"].clone())).ok();
                }
            }
            Event::KeyFrame => {}
        }
    }

    pub fn stop(&self) {
        self.jobs.send(Job::Stop).ok();
    }

    fn perform(&self, desktop: &mut Option<Desktop>, body: Value) -> Result<Value> {
        let request = self.allowed(body)?;
        let d = match desktop {
            Some(d) => d,
            None => desktop.insert(Desktop::new(None)?),
        };
        d.call(&request)
    }

    fn allowed(&self, mut body: Value) -> Result<Value> {
        let op = body["op"].as_str().unwrap_or_default().to_string();
        if !OPS.contains(&op.as_str()) {
            bail!("{op} is not for lent apps");
        }
        let Some(fields) = body.as_object_mut() else { bail!("not an op") };
        // Other names for an app, and arguments, would get around the list.
        let app = fields.remove("app");
        for key in ["bundleId", "package", "args"] {
            fields.remove(key);
        }
        if op == "launch" {
            let name = app.as_ref().and_then(Value::as_str).unwrap_or_default();
            let what = self.apps.get(name).ok_or_else(|| anyhow!("{name} is not lent; there is {}", self.apps()))?;
            fields.insert("app".into(), what.clone());
        }
        Ok(body)
    }
}

/// The ops waiting for the lent apps.
pub struct Work {
    pc: Arc<Pc>,
    queue: Receiver<Job>,
}

impl Work {
    /// To be called on the main thread: only there does macOS tell a program which apps are running.
    pub fn run(self, link: &Link) {
        let mut desktop = None;
        for job in self.queue {
            let stop = matches!(job, Job::Stop);
            match job {
                // The same reply `stdio` gives, so that the master hears why something failed.
                Job::Op(id, body) => {
                    let reply = match self.pc.perform(&mut desktop, body) {
                        Ok(value) => json!({"ok": true, "value": value}),
                        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
                    };
                    answer(link, &id, Ok(reply));
                }
                Job::Quit | Job::Stop => {
                    if let Some(mut d) = desktop.take() {
                        d.call(&json!({"op": "terminate", "force": true})).ok();
                    }
                }
            }
            if stop {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_apps_and_harmless_ops_get_through() {
        let pc = Pc::new("a", &json!({"apps": {"Form": "/x/Form.app"}})).unwrap().0;
        assert_eq!(pc.allowed(json!({"op": "launch", "app": "Form", "args": ["-e"]})).unwrap(), json!({"op": "launch", "app": "/x/Form.app"}));
        assert_eq!(pc.allowed(json!({"op": "terminate", "app": "Mail", "force": true})).unwrap(), json!({"op": "terminate", "force": true}));
        assert!(pc.allowed(json!({"op": "launch", "app": "/x/Form.app"})).is_err());
        assert!(pc.allowed(json!({"op": "launch", "bundleId": "Form"})).is_err());
        for op in ["attach", "apps", "activate", "window"] {
            assert!(pc.allowed(json!({"op": op, "app": "Form"})).is_err());
        }
        assert!(Pc::new("a", &json!({"apps": {}})).is_err());
    }
}
