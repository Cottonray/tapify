//! `tapify serve`: lends this Mac's simulators to a server.
//!
//! The Mac dials out; it opens no port. See `link` for how the connection survives trouble.

mod direct;
mod hid;
mod install;
mod link;
mod sim;
mod video;

use anyhow::{anyhow, bail, Context, Result};
use direct::{Direct, Peer, Said};
use link::{Event, Link};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use video::Codec;

struct Job {
    id: String,
    body: Value,
    /// The browser that asked, when it did not go through the master.
    from: Option<Arc<Peer>>,
}

/// Instead of an action: lift the finger, if any.
const RELEASE: &str = "release";

struct Device {
    index: usize,
    serial: String,
    udid: String,
    sim: Mutex<Option<Arc<sim::Simulator>>>,
    screen: Mutex<Option<sim::Screen>>,
    watch: Mutex<(bool, bool)>,
    /// Touch waits for nothing else, so it has its own queue.
    input: Sender<Job>,
    install: Sender<Job>,
    link: Arc<OnceLock<Arc<Link>>>,
    direct: Arc<OnceLock<Direct>>,
}

impl Device {
    fn describe(&self) -> Value {
        let sim = self.sim.lock().unwrap();
        json!({"serial": self.serial, "platform": "ios",
               "model": sim.as_ref().map_or("Simulator", |s| s.name.as_str()),
               "ready": sim.as_ref().is_some_and(|s| s.booted())})
    }

    fn simulator(&self) -> Result<Arc<sim::Simulator>> {
        let sim = self.sim.lock().unwrap().clone();
        sim.filter(|s| s.booted()).ok_or_else(|| anyhow!("the simulator is not booted"))
    }

    /// Bring the screen in line with who is watching and whether there is one. Runs every second,
    /// so a simulator that restarts comes back by itself.
    fn tend(&self) {
        let mut sim = self.sim.lock().unwrap();
        if sim.is_none() {
            *sim = sim::Simulator::find(&self.udid).map(Arc::new).inspect_err(|e| eprintln!("{}: {e:#}", self.serial)).ok();
        }
        let booted = sim.clone().filter(|s| s.booted());
        drop(sim);
        let (linked, jpeg) = *self.watch.lock().unwrap();
        let h264 = linked || self.direct.get().is_some_and(|d| d.watched(self.index));
        let mut screen = self.screen.lock().unwrap();
        let Some(sim) = booted.filter(|_| h264 || jpeg) else {
            *screen = None;
            return;
        };
        if screen.as_ref().is_none_or(|s| !s.alive()) {
            let (link, direct, index) = (self.link.clone(), self.direct.clone(), self.index);
            let sink = Arc::new(move |packet: video::Packet| {
                if let Some(direct) = direct.get().filter(|_| packet.codec == Codec::H264) {
                    direct.video(index, &packet);
                }
                if let Some(link) = link.get() {
                    link.video(index, &packet);
                }
            });
            match sim::Screen::open(&sim, sink) {
                Ok(s) => *screen = Some(s),
                Err(e) => return eprintln!("{}: {e:#}", self.serial),
            }
        }
        if let Some(s) = &*screen {
            s.want(Codec::H264, h264);
            s.want(Codec::Jpeg, jpeg);
        }
    }

    fn key_frame(&self) {
        if let Some(s) = &*self.screen.lock().unwrap() {
            s.key_frame();
        }
    }

    fn act(&self, hid: &mut Option<hid::Hid>, body: &Value) -> Result<Value> {
        let sim = self.simulator()?;
        let hid = match hid {
            Some(h) => h,
            None => hid.insert(hid::Hid::open(sim.clone())?),
        };
        if body.is_null() {
            return Ok(json!({"width": sim.points.0.round(), "height": sim.points.1.round()}));
        }
        if body == RELEASE {
            hid.release()?;
        } else {
            hid.perform(body)?;
        }
        Ok(json!({}))
    }

    fn input(&self, link: &Link, jobs: &Receiver<Job>) {
        let mut hid = None;
        let mut through_master = true;
        loop {
            match jobs.recv_timeout(Duration::from_millis(250)) {
                Ok(job) => {
                    through_master = job.from.is_none();
                    let result = self.act(&mut hid, &job.body);
                    if result.is_err() {
                        hid = None; // the simulator may have restarted
                    }
                    match &job.from {
                        Some(peer) => peer.reply(&job.id, &result),
                        None => answer(link, &job.id, result),
                    }
                }
                // The link is down with a finger on the glass. Nobody is holding it any more.
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(h) = hid.as_mut().filter(|h| through_master && h.holding()) {
                        if link.silence() > Duration::from_secs(1) {
                            h.release().ok();
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

fn answer(link: &Link, id: &str, result: Result<Value>) {
    link.send(&match result {
        Ok(value) => json!({"id": id, "ok": value}),
        Err(e) => {
            eprintln!("{e:#}");
            json!({"id": id, "error": format!("{e:#}")})
        }
    });
}

/// Web debugging speaks WebKit's inspector protocol through a helper: one JSON line in, one out.
/// Answers come back as they are ready, not in order; a request that waits for page events holds up nothing else.
struct Inspector {
    command: Vec<String>,
    child: Option<Child>,
    /// Asked and not answered yet. Shared with the thread that reads the current helper.
    waiting: Arc<Mutex<HashSet<String>>>,
}

impl Inspector {
    fn ask(&mut self, link: &Arc<Link>, job: Job) -> Result<()> {
        let [program, args @ ..] = self.command.as_slice() else {
            bail!("web debugging is not set up on this Mac (\"inspector\" in agent.json)");
        };
        if self.child.as_mut().is_none_or(|c| !matches!(c.try_wait(), Ok(None))) {
            let mut c = Command::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().context(program.clone())?;
            let out = BufReader::new(c.stdout.take().unwrap());
            self.child = Some(c);
            self.waiting = Arc::default();
            let (link, waiting) = (link.clone(), self.waiting.clone());
            std::thread::spawn(move || {
                for line in out.lines().map_while(Result::ok) {
                    // The helper's libraries may print to stdout; only replies carry an id.
                    let Ok(reply) = serde_json::from_str::<Value>(&line) else { continue };
                    let Some(id) = reply["id"].as_str().filter(|id| waiting.lock().unwrap().remove(*id)) else { continue };
                    answer(&link, id, match reply["error"].as_str() {
                        Some(e) => Err(anyhow!("{e}")),
                        None => Ok(reply["ok"].clone()),
                    });
                }
                for id in waiting.lock().unwrap().drain() {
                    answer(&link, &id, Err(anyhow!("the web inspector stopped")));
                }
            });
        }
        let mut request = job.body;
        request["id"] = json!(job.id);
        self.waiting.lock().unwrap().insert(job.id.clone());
        let sent = writeln!(self.child.as_mut().unwrap().stdin.as_mut().unwrap(), "{request}");
        // If the reader already failed it, it has its answer.
        if sent.is_err() && self.waiting.lock().unwrap().remove(&job.id) {
            sent?;
        }
        Ok(())
    }
}

struct Config {
    id: String,
    token: String,
    master: String,
    udids: Vec<String>,
    inspector: Vec<String>,
    stun: Option<String>,
}

fn config(path: Option<PathBuf>) -> Result<Config> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?);
    let path = path.unwrap_or_else(|| home.join(".config/aiqa/agent.json"));
    let read = |p: &PathBuf| std::fs::read_to_string(p).with_context(|| p.display().to_string());
    let c: Value = serde_json::from_str(&read(&path)?).with_context(|| path.display().to_string())?;
    let text = |key: &str| c[key].as_str().map(String::from).ok_or_else(|| anyhow!("{}: \"{key}\" is missing", path.display()));
    let strings = |key: &str| -> Vec<String> { c[key].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect() };
    let mut udids = strings("devices");
    udids.extend(c["device"].as_str().map(String::from));
    if udids.is_empty() {
        bail!("{}: name a simulator in \"device\" (xcrun simctl list devices)", path.display());
    }
    Ok(Config {
        id: text("id")?,
        token: read(&PathBuf::from(text("tokenFile")?))?.trim().to_string(),
        master: text("master")?,
        udids,
        inspector: strings("inspector"),
        stun: c["stun"].as_str().map(String::from),
    })
}

pub fn run(path: Option<PathBuf>) -> Result<()> {
    let config = config(path)?;
    let slot = Arc::new(OnceLock::new());
    let direct = Arc::new(OnceLock::new());
    let mut queues = Vec::new();
    let devices: Arc<Vec<Device>> = Arc::new(
        config
            .udids
            .iter()
            .enumerate()
            .map(|(index, udid)| {
                let (input, inputs) = channel();
                let (install, installs) = channel();
                queues.push((inputs, installs));
                Device {
                    index,
                    serial: format!("ios:{udid}"),
                    udid: udid.clone(),
                    sim: Mutex::default(),
                    screen: Mutex::default(),
                    watch: Mutex::default(),
                    input,
                    install,
                    link: slot.clone(),
                    direct: direct.clone(),
                }
            })
            .collect(),
    );
    devices.iter().for_each(Device::tend);
    let inventory = |devices: &[Device]| Value::Array(devices.iter().map(Device::describe).collect());

    let (inspect, inspections) = channel::<Job>();
    let (tend, tending) = channel::<()>();
    let (all, wake) = (devices.clone(), tend.clone());
    let heard = move |peer: &Arc<Peer>, said: Said| {
        let device = &all[peer.device];
        match said {
            Said::Action(id, body) => drop(device.input.send(Job { id, body, from: Some(peer.clone()) })),
            Said::KeyFrame => device.key_frame(),
            Said::Watch => {
                device.key_frame();
                wake.send(()).ok();
            }
            Said::Gone => {
                // It may have left with a finger on the glass.
                device.input.send(Job { id: String::new(), body: json!(RELEASE), from: Some(peer.clone()) }).ok();
                wake.send(()).ok();
            }
        }
    };
    direct.set(Direct::new(config.stun, Box::new(heard))).ok();
    let (all, browsers) = (devices.clone(), direct.clone());
    let (connect, connections) = channel::<(usize, Job)>();
    let handler = move |event: Event| match event {
        Event::KeyFrame => all.iter().for_each(Device::key_frame),
        Event::Reset => {
            all.iter().for_each(|d| *d.watch.lock().unwrap() = (false, false));
            browsers.get().unwrap().close_all(); // the new master does not know them
        }
        Event::Message(m) => {
            let named = |serial: &str| all.iter().find(|d| d.serial == serial);
            if let Some(d) = m["watch"]["serial"].as_str().and_then(named) {
                *d.watch.lock().unwrap() = (m["watch"]["h264"] == true, m["watch"]["jpeg"] == true);
                tend.send(()).ok();
            } else if let Some(d) = m["key"].as_str().and_then(named) {
                d.key_frame();
            } else if let (Some(id), Some(path)) = (m["id"].as_str(), m["path"].as_str()) {
                let (route, query) = path.split_once('?').unwrap_or((path, ""));
                let serial = query.split('&').find_map(|p| p.strip_prefix("serial=")).unwrap_or_default().replace("%3A", ":");
                let job = |body| Job { id: id.into(), body, from: None };
                match (named(&serial), route) {
                    (Some(d), "/prepare") => d.input.send(job(Value::Null)).ok(),
                    (Some(d), "/action") => d.input.send(job(m["body"].clone())).ok(),
                    (Some(d), "/direct" | "/direct-close") => connect.send((d.index, job(m["body"].clone()))).ok(),
                    (Some(d), "/app-install") => d.install.send(job(m["body"].clone())).ok(),
                    (Some(d), "/webviews") => inspect.send(job(json!({"udid": d.udid, "operation": "targets"}))).ok(),
                    (Some(d), r) if r.starts_with("/inspector/") => {
                        inspect.send(job(json!({"udid": d.udid, "operation": &r[11..], "data": m["body"]}))).ok()
                    }
                    // Not for us, or not any more: the master's request times out.
                    _ => None,
                };
            }
        }
    };
    let link = Link::new(config.id, config.token, &config.master, inventory(&devices), Box::new(handler))?;
    slot.set(link.clone()).ok();

    for (index, (inputs, installs)) in queues.into_iter().enumerate() {
        let (d, l) = (devices.clone(), link.clone());
        std::thread::spawn(move || d[index].input(&l, &inputs));
        let (d, l) = (devices.clone(), link.clone());
        std::thread::spawn(move || {
            let mut installer = install::Installer::default();
            for job in installs {
                let result = d[index].simulator().and_then(|_| installer.perform(&d[index].udid, &job.body));
                answer(&l, &job.id, result);
            }
        });
    }
    let l = link.clone();
    std::thread::spawn(move || {
        let direct = direct.get().unwrap();
        for (device, job) in connections {
            let viewer = job.body["viewer"].as_str().unwrap_or_default();
            let result = match job.body["offer"].as_str() {
                Some(offer) => direct.accept(viewer, device, offer),
                None => {
                    direct.close(viewer);
                    Ok(json!({}))
                }
            };
            answer(&l, &job.id, result);
        }
    });
    let l = link.clone();
    std::thread::spawn(move || {
        let mut inspector = Inspector { command: config.inspector, child: None, waiting: Arc::default() };
        for job in inspections {
            let id = job.id.clone();
            if let Err(e) = inspector.ask(&l, job) {
                answer(&l, &id, Err(e));
            }
        }
    });
    let l = link.clone();
    std::thread::spawn(move || loop {
        if let Err(RecvTimeoutError::Disconnected) = tending.recv_timeout(Duration::from_secs(1)) {
            return;
        }
        devices.iter().for_each(Device::tend);
        l.devices(inventory(&devices));
    });
    println!("lending {} simulator(s) to {}", config.udids.len(), config.master);
    link.run()
}
