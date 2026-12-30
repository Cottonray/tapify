//! The desktop apps this machine lends. Only what its owner listed can be started, under the
//! names given there, and only what this agent started can be read, operated or quit. A Windows PC
//! can lend its whole screen as well, when its owner says so (`screen`).

use super::link::{Event, Link};
use super::answer;
use super::direct::Way;
#[cfg(windows)]
use super::screen::{Inputs, Screen};
use crate::desktop::{permissions, Desktop};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::Mutex;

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
    #[cfg(windows)]
    screen: Option<(Arc<Screen>, Mutex<Option<Inputs>>)>,
}

impl Pc {
    pub fn new(id: &str, config: &Value, way: Way) -> Result<(Arc<Pc>, Work)> {
        let apps = config["apps"].as_object().cloned().unwrap_or_default();
        let screen = config["screen"] == true;
        if screen && !cfg!(windows) {
            bail!("\"screen\": only a Windows PC can lend its screen");
        }
        if apps.is_empty() && !screen || apps.values().any(|a| !a.is_string()) {
            bail!("\"desktop\" needs \"apps\": {{\"name to show\": \"path, bundle id or program name\"}}, or \"screen\": true on Windows");
        }
        #[cfg(not(windows))]
        let _ = way; // only a screen is watched
        let (jobs, queue) = channel();
        let name = config["name"].as_str().unwrap_or(id).to_string();
        let pc = Arc::new(Pc {
            serial: format!("desktop:{id}"),
            name,
            apps,
            jobs,
            #[cfg(windows)]
            screen: screen.then(|| {
                let (screen, inputs) = Screen::new(way);
                (screen, Mutex::new(Some(inputs)))
            }),
        });
        Ok((pc.clone(), Work { pc, queue }))
    }

    pub fn apps(&self) -> String {
        self.apps.keys().cloned().collect::<Vec<_>>().join(", ")
    }

    /// Everything that is lent, for the owner to read.
    pub fn lent(&self) -> String {
        #[cfg(windows)]
        if self.screen.is_some() {
            return ["the whole screen", &self.apps()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ");
        }
        self.apps()
    }

    /// The PC is the only device a Windows agent has, so it is number 0.
    #[cfg(windows)]
    pub fn start_screen(&self, link: &Arc<Link>) {
        if let Some((screen, inputs)) = &self.screen {
            if let Some(inputs) = inputs.lock().unwrap().take() {
                screen.start(inputs, link, 0);
            }
        }
    }

    pub fn describe(&self) -> Value {
        let p = permissions();
        let ready = p["accessibility"] == true && p["screenRecording"] == true || p["desktop"] == true;
        #[allow(unused_mut)]
        let mut about = json!({"serial": self.serial, "platform": "desktop", "os": std::env::consts::OS, "model": self.name, "ready": ready,
               "apps": self.apps.keys().collect::<Vec<_>>()});
        // Missing when it is not lent, false while nobody could see it.
        #[cfg(windows)]
        if self.screen.is_some() {
            about["screen"] = json!(super::screen::visible());
        }
        about
    }

    #[cfg_attr(not(windows), allow(unused_variables))]
    pub fn hear(&self, event: &Event, link: Option<&Arc<Link>>) {
        #[cfg(windows)]
        if let Some((screen, _)) = &self.screen {
            match event {
                Event::Reset => screen.reset(),
                Event::KeyFrame => screen.key_frame(),
                Event::Message(m) if m["watch"]["serial"] == *self.serial => screen.watch(m["watch"]["h264"] == true, m["watch"]["jpeg"] == true),
                Event::Message(m) if m["key"] == *self.serial => screen.key_frame(),
                Event::Message(m) => {
                    let path = m["path"].as_str().unwrap_or_default().replace("%3A", ":");
                    match (m["id"].as_str(), path.strip_suffix(&format!("?serial={}", self.serial))) {
                        (Some(id), Some("/prepare")) => screen.ask(id, Value::Null),
                        (Some(id), Some("/action")) => screen.ask(id, m["body"].clone()),
                        (Some(id), Some("/direct" | "/direct-close")) => {
                            if let Some(link) = link {
                                screen.connect(link, id, &m["body"]);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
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
        let pc = Pc::new("a", &json!({"apps": {"Form": "/x/Form.app"}}), Way::default()).unwrap().0;
        assert_eq!(pc.allowed(json!({"op": "launch", "app": "Form", "args": ["-e"]})).unwrap(), json!({"op": "launch", "app": "/x/Form.app"}));
        assert_eq!(pc.allowed(json!({"op": "terminate", "app": "Mail", "force": true})).unwrap(), json!({"op": "terminate", "force": true}));
        assert!(pc.allowed(json!({"op": "launch", "app": "/x/Form.app"})).is_err());
        assert!(pc.allowed(json!({"op": "launch", "bundleId": "Form"})).is_err());
        for op in ["attach", "apps", "activate", "window"] {
            assert!(pc.allowed(json!({"op": op, "app": "Form"})).is_err());
        }
        assert!(Pc::new("a", &json!({"apps": {}}), Way::default()).is_err());
        assert_eq!(Pc::new("a", &json!({"screen": true}), Way::default()).is_ok(), cfg!(windows));
    }
}
