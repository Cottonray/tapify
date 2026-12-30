//! Android devices whose screen a browser can get straight from this machine. The master reaches
//! them over adb by itself; what it lends from here is the short way, without the master between
//! the browser and the device (see `direct`).
//!
//! The picture comes from scrcpy's server (Apache-2.0), which the owner names: one H.264 encoder
//! on the device, and touches and keys back over its control socket. An emulator on this Mac gives
//! its picture faster (see `emulator`); scrcpy then only takes the input and tells the size. Text goes to a keyboard app
//! that listens on a local socket, when the owner names one, because key events cannot carry
//! Hangul or a syllable that is not finished.

use super::direct::{Direct, Peer, Said};
use super::link::{Codec, Event, Link, Packet};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const JAR: &str = "/data/local/tmp/tapify-scrcpy.jar";
/// A viewer who reloads the page finds the encoder still running.
const LINGER: Duration = Duration::from_secs(5);
/// After a touch the keyboard may still be moving to the field under it.
const FOCUS: Duration = Duration::from_millis(400);
/// Instead of an action: lift the finger, if any.
const RELEASE: &str = "release";

/// One request to the adb server on this machine, which answers OKAY or says what is wrong.
fn request(adb: &mut TcpStream, what: &str) -> Result<()> {
    write!(adb, "{:04x}{what}", what.len())?;
    let mut status = [0; 4];
    adb.read_exact(&mut status)?;
    if &status == b"OKAY" {
        return Ok(());
    }
    let mut why = String::new();
    adb.take(300).read_to_string(&mut why).ok();
    bail!("adb: {what}: {}", why.get(4..).unwrap_or(&why))
}

fn adb() -> Result<TcpStream> {
    let s = TcpStream::connect("127.0.0.1:5037").context("the adb server is not running (adb start-server)")?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    Ok(s)
}

/// A stream to a service on the device, such as `shell:…` or `localabstract:…`.
fn open(serial: &str, service: &str) -> Result<TcpStream> {
    let mut s = adb()?;
    request(&mut s, &format!("host:transport:{serial}"))?;
    request(&mut s, service)?;
    Ok(s)
}

fn ready(serial: &str) -> bool {
    let state = || -> Result<String> {
        let mut s = adb()?;
        request(&mut s, &format!("host-serial:{serial}:get-state"))?;
        let mut state = String::new();
        s.read_to_string(&mut state)?;
        Ok(state)
    };
    state().is_ok_and(|s| s.ends_with("device"))
}

/// Puts a file on the device (adb's sync protocol).
fn push(serial: &str, from: &Path, to: &str) -> Result<()> {
    let data = std::fs::read(from).with_context(|| from.display().to_string())?;
    let mut s = open(serial, "sync:")?;
    let mut part = |id: &[u8; 4], n: usize, body: &[u8]| -> Result<()> {
        s.write_all(id)?;
        s.write_all(&(n as u32).to_le_bytes())?;
        Ok(s.write_all(body)?)
    };
    let name = format!("{to},33188"); // a file, rw-r--r--
    part(b"SEND", name.len(), name.as_bytes())?;
    for chunk in data.chunks(64 * 1024) {
        part(b"DATA", chunk.len(), chunk)?;
    }
    part(b"DONE", 0, &[])?; // the number is the time it was changed
    let mut status = [0; 4];
    s.read_exact(&mut status)?;
    if &status != b"OKAY" {
        bail!("adb could not write {to}");
    }
    Ok(())
}

struct Job {
    id: String,
    body: Value,
    from: Arc<Peer>,
}

/// scrcpy running on a device for whoever watches.
struct Session {
    video: TcpStream,
    control: TcpStream,
    /// The shell it runs in; it ends with this.
    _server: TcpStream,
    /// What positions are counted in.
    size: Arc<(AtomicU32, AtomicU32)>,
    over: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    eye: Option<super::emulator::Eye>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.video.shutdown(Shutdown::Both).ok();
        self.control.shutdown(Shutdown::Both).ok();
    }
}

struct Phone {
    index: usize,
    /// The name the master has for it, and the one adb has here.
    serial: String,
    local: String,
    ready: AtomicBool,
    session: Mutex<Option<Session>>,
    input: Sender<Job>,
    wake: Sender<()>,
}

impl Phone {
    /// Ask the encoder to start over: the size, the setup and a whole picture come first again.
    fn key_frame(&self) {
        #[cfg(target_os = "macos")]
        if let Some(eye) = self.session.lock().unwrap().as_ref().and_then(|s| s.eye.as_ref()) {
            return eye.key_frame();
        }
        self.control(&[17]).ok();
    }

    fn control(&self, message: &[u8]) -> Result<()> {
        let mut session = self.session.lock().unwrap();
        let s = session.as_mut().ok_or_else(|| anyhow!("the screen is not connected yet"))?;
        Ok(s.control.write_all(message)?)
    }

    /// Runs the encoder while somebody watches, and starts it again when it ends by itself.
    fn tend(&self, scrcpy: &Scrcpy, direct: &Arc<Direct>, wake: &Receiver<()>) {
        let (mut left, mut failed) = (Instant::now(), None::<Instant>);
        loop {
            if let Err(RecvTimeoutError::Disconnected) = wake.recv_timeout(Duration::from_secs(1)) {
                return;
            }
            self.ready.store(ready(&self.local), Ordering::Relaxed);
            let watched = direct.watched(self.index);
            if watched {
                left = Instant::now();
            }
            let running = self.session.lock().unwrap().as_ref().is_some_and(|s| !s.over.load(Ordering::Relaxed));
            if running && left.elapsed() > LINGER || !running && !watched {
                *self.session.lock().unwrap() = None;
            } else if !running && failed.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                match scrcpy.start(&self.local, self.index, direct) {
                    Ok(s) => *self.session.lock().unwrap() = Some(s),
                    Err(e) => {
                        eprintln!("{}: {e:#}", self.serial);
                        failed = Some(Instant::now());
                    }
                }
            }
        }
    }
}

struct Scrcpy {
    jar: PathBuf,
    version: String,
    /// Emulators that did not show their screen when asked. They are encoded like phones.
    #[cfg(target_os = "macos")]
    refused: Arc<Mutex<Vec<String>>>,
}

impl Scrcpy {
    fn start(&self, serial: &str, index: usize, direct: &Arc<Direct>) -> Result<Session> {
        push(serial, &self.jar, JAR)?;
        #[cfg(target_os = "macos")]
        let door = super::emulator::door(serial).filter(|_| !self.refused.lock().unwrap().iter().any(|r| r == serial));
        #[cfg(not(target_os = "macos"))]
        let door = None::<()>;
        // Its picture is not used when there is another; it still tells when the screen turns.
        let quality = if door.is_some() { "max_fps=1 video_bit_rate=100000" } else { "max_size=1440 max_fps=60 video_bit_rate=4000000" };
        // Its own socket name, so that it does not meet one that somebody else started.
        let id = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.subsec_nanos() & 0x7fff_ffff;
        let server = open(
            serial,
            &format!(
                "shell:CLASSPATH={JAR} app_process / com.genymobile.scrcpy.Server {} scid={id:08x} tunnel_forward=true video=true audio=false \
                 control=true cleanup=false clipboard_autosync=false send_device_meta=false send_frame_meta=true send_dummy_byte=true send_stream_meta=true log_level=warn \
                 video_codec=h264 {quality} video_codec_options=latency:int=0,priority:int=0,i-frame-interval:int=10",
                self.version
            ),
        )?;
        let mut said = server.try_clone()?;
        said.set_read_timeout(None)?;
        let name = serial.to_string();
        std::thread::spawn(move || {
            for line in BufReader::new(&mut said).lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()) {
                eprintln!("{name}: scrcpy: {line}");
            }
        });
        let socket = format!("localabstract:scrcpy_{id:08x}");
        let begun = Instant::now();
        let mut video = loop {
            // The one byte comes once it listens; until then adb refuses, or connects and hangs up.
            if let Ok(mut s) = open(serial, &socket) {
                if s.read_exact(&mut [0]).is_ok() {
                    break s;
                }
            }
            if begun.elapsed() > Duration::from_secs(8) {
                bail!("scrcpy did not answer");
            }
            std::thread::sleep(Duration::from_millis(30));
        };
        let control = open(serial, &socket)?;
        control.set_write_timeout(Some(Duration::from_secs(2)))?;
        video.set_read_timeout(None)?;
        let mut answers = control.try_clone()?;
        answers.set_read_timeout(None)?;
        std::thread::spawn(move || std::io::copy(&mut answers, &mut std::io::sink())); // nothing we use
        #[allow(unused_mut)]
        let mut session = Session {
            video: video.try_clone()?,
            control,
            _server: server,
            size: Arc::default(),
            over: Arc::default(),
            #[cfg(target_os = "macos")]
            eye: None,
        };
        let (size, over, direct) = (session.size.clone(), session.over.clone(), direct.clone());
        let elsewhere = door.is_some();
        #[cfg(target_os = "macos")]
        let watching = direct.clone();
        std::thread::Builder::new().name("android".into()).spawn(move || {
            relay(&mut video, &size, |p| if !elsewhere { direct.video(index, &p) }).ok();
            over.store(true, Ordering::Relaxed);
        })?;
        #[cfg(target_os = "macos")]
        if let Some(door) = door {
            session.eye = Some(self.look(serial, index, door, &session, &watching)?);
        }
        Ok(session)
    }
}

#[cfg(target_os = "macos")]
impl Scrcpy {
    fn look(&self, serial: &str, index: usize, door: (u16, String), session: &Session, direct: &Arc<Direct>) -> Result<super::emulator::Eye> {
        let begun = Instant::now();
        let size = session.size.clone();
        let read = move || (size.0.load(Ordering::Relaxed), size.1.load(Ordering::Relaxed));
        while read().1 == 0 {
            if begun.elapsed() > Duration::from_secs(5) {
                bail!("scrcpy does not say how large the screen is");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let (first, serial) = (read(), serial.to_string());
        let (refused, name) = (self.refused.clone(), serial.clone());
        // Which way it is turned is asked when the size changes, and now and then while it lies on its
        // side: turning it over does not change the size.
        let known = Mutex::new((first, turned(&serial), Instant::now()));
        let pose = Arc::new(move || {
            let (mut k, now) = (known.lock().unwrap(), read());
            if k.0 != now || now.0 > now.1 && k.2.elapsed() > Duration::from_secs(2) {
                *k = (now, turned(&serial), Instant::now());
            }
            (k.0, k.1)
        });
        let (direct, over) = (direct.clone(), session.over.clone());
        super::emulator::Eye::open(door, first, pose, Arc::new(move |p| direct.video(index, &p)), move |shown| {
            if !shown {
                refused.lock().unwrap().push(name);
            }
            over.store(true, Ordering::Relaxed);
        })
    }
}

/// `Surface.ROTATION_*` of the main display.
#[cfg(target_os = "macos")]
fn turned(serial: &str) -> u8 {
    let ask = || -> Result<String> {
        let mut said = String::new();
        open(serial, "shell:dumpsys window displays | grep -m1 -o 'mCurrentRotation=[A-Z_0-9]*'")?.read_to_string(&mut said)?;
        Ok(said)
    };
    let said = ask().unwrap_or_default();
    ["_90", "_180", "_270"].iter().position(|r| said.trim().ends_with(r)).map_or(0, |i| i as u8 + 1)
}

/// Turns scrcpy's stream into the packets the browser player takes: `'H'`, flags (1 setup, 2 key
/// frame, 4 size), data. Returns when the stream ends.
fn relay(from: &mut impl Read, size: &(AtomicU32, AtomicU32), mut to: impl FnMut(Packet)) -> Result<()> {
    from.read_exact(&mut [0; 4])?; // which codec
    loop {
        let mut head = [0; 12];
        from.read_exact(&mut head)?;
        let number = |at: usize| u32::from_be_bytes(head[at..at + 4].try_into().unwrap());
        let (flags, body) = if head[0] & 0x80 != 0 {
            size.0.store(number(4), Ordering::Relaxed);
            size.1.store(number(8), Ordering::Relaxed);
            (4, head[4..].to_vec())
        } else {
            let length = number(8) as usize;
            if length > 16 << 20 {
                bail!("a frame of {length} bytes");
            }
            let mut body = vec![0; length];
            from.read_exact(&mut body)?;
            (if head[0] & 0x40 != 0 { 1 } else if head[0] & 0x20 != 0 { 2 } else { 0 }, body)
        };
        // A viewer who waits can start at a size, which the setup and a key frame follow, and go on at a key frame.
        to(Packet { codec: Codec::H264, key: flags & 6 != 0, data: [&[b'H', flags][..], &body].concat() });
    }
}

/// What is typed, through the keyboard app: one line there, `1` (done) or `0` (no field) back.
struct Keyboard {
    serial: String,
    socket: Option<String>,
    line: Option<BufReader<TcpStream>>,
    failed: Option<Instant>,
}

impl Keyboard {
    /// None when there is no keyboard to ask.
    fn ask(&mut self, command: &str) -> Result<Option<bool>> {
        // One that is left from before the device or the keyboard restarted is dead: once more with a new one.
        for old in [self.line.is_some(), false] {
            if !self.connect() {
                return Ok(None);
            }
            match self.say(command) {
                Ok(done) => return Ok(Some(done)),
                Err(e) => {
                    self.line = None;
                    // It may have arrived all the same. Another way would type it twice.
                    if e.downcast_ref::<std::io::Error>().is_some_and(|e| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)) {
                        bail!("the keyboard does not answer");
                    }
                    if !old {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(None)
    }

    fn say(&mut self, command: &str) -> Result<bool> {
        let line = self.line.as_mut().ok_or_else(|| anyhow!("not connected"))?;
        line.get_mut().write_all(format!("{command}\n").as_bytes())?;
        let mut reply = String::new();
        line.read_line(&mut reply)?;
        match reply.trim() {
            "1" => Ok(true),
            "0" => Ok(false),
            _ => bail!("the keyboard hung up"),
        }
    }

    fn connect(&mut self) -> bool {
        let Some(socket) = &self.socket else { return false };
        if self.line.is_some() {
            return true;
        }
        if self.failed.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return false;
        }
        self.line = open(&self.serial, &format!("localabstract:{socket}")).ok().map(BufReader::new);
        if !self.say("hello").unwrap_or(false) {
            self.line = None;
            self.failed = Some(Instant::now());
        }
        self.line.is_some()
    }
}

struct Hands {
    keyboard: Keyboard,
    held: Option<(f64, f64)>,
    tapped: Option<Instant>,
}

impl Hands {
    fn perform(&mut self, phone: &Phone, action: &Value) -> Result<()> {
        let at = |k: &str| action[k].as_f64().ok_or_else(|| anyhow!("{k} is missing"));
        match action["type"].as_str().unwrap_or_default() {
            "touch" => {
                let to = (at("x")?, at("y")?);
                match action["phase"].as_str().unwrap_or_default() {
                    "down" => {
                        self.release(phone)?;
                        self.tapped = Some(Instant::now());
                        touch(phone, 0, to)?;
                        self.held = Some(to);
                    }
                    "move" if self.held.is_some() => {
                        touch(phone, 2, to)?;
                        self.held = Some(to);
                    }
                    "up" if self.held.is_some() => {
                        self.tapped = Some(Instant::now());
                        touch(phone, 1, to)?;
                        self.held = None;
                    }
                    "cancel" => self.release(phone)?,
                    "move" | "up" => {} // let go of in the meantime
                    other => bail!("unknown phase {other}"),
                }
            }
            "tap" => {
                self.release(phone)?;
                let to = (at("x")?, at("y")?);
                touch(phone, 0, to)?;
                std::thread::sleep(Duration::from_millis(40));
                touch(phone, 1, to)?;
                self.tapped = Some(Instant::now());
            }
            "key" => {
                self.release(phone)?;
                let name = action["key"].as_str().unwrap_or_default();
                let (code, editing) = key(name).ok_or_else(|| anyhow!("no key {name}"))?;
                let (shift, ctrl) = (action["shift"] == true, action["ctrl"] == true);
                if editing && self.typed(&format!("key {code} {} {}", shift as u8, ctrl as u8))? == Some(true) {
                    return Ok(());
                }
                let meta = if shift { 0x41 } else { 0 } | if ctrl { 0x3000 } else { 0 };
                phone.control(&[press(0, code, meta), press(1, code, meta)].concat())?;
            }
            kind @ ("text" | "compose") => {
                self.release(phone)?;
                let text = action["text"].as_str().unwrap_or_default();
                let packed = base64::engine::general_purpose::STANDARD.encode(text);
                match self.typed(&format!("{kind} {packed}"))? {
                    Some(true) => {}
                    None if kind == "compose" => {} // the finished text comes as well
                    // As if a hardware keyboard had typed it.
                    _ if kind == "text" && text.bytes().all(|b| (0x20..0x7f).contains(&b)) => {
                        phone.control(&[&[1][..], &(text.len() as u32).to_be_bytes(), text.as_bytes()].concat())?;
                    }
                    _ => bail!("touch a text field first"),
                }
            }
            other => bail!("unknown action {other}"),
        }
        Ok(())
    }

    /// Asks again for a moment when a field was just touched.
    fn typed(&mut self, line: &str) -> Result<Option<bool>> {
        loop {
            let done = self.keyboard.ask(line)?;
            if done != Some(false) || self.tapped.is_none_or(|t| t.elapsed() > FOCUS) {
                return Ok(done);
            }
            std::thread::sleep(FOCUS / 8);
        }
    }

    fn release(&mut self, phone: &Phone) -> Result<()> {
        self.held.take().map_or(Ok(()), |at| touch(phone, 3, at))
    }
}

/// A finger at a point of the video. The device ignores positions counted in another size.
fn touch(phone: &Phone, action: u8, (x, y): (f64, f64)) -> Result<()> {
    let (w, h) = {
        let session = phone.session.lock().unwrap();
        let size = &session.as_ref().ok_or_else(|| anyhow!("the screen is not connected yet"))?.size;
        (size.0.load(Ordering::Relaxed), size.1.load(Ordering::Relaxed))
    };
    phone.control(&touch_message(action, (x, y), (w, h)))
}

fn touch_message(action: u8, (x, y): (f64, f64), (w, h): (u32, u32)) -> Vec<u8> {
    let within = |v: f64, limit: u32| v.round().clamp(0.0, limit.saturating_sub(1) as f64) as u32;
    let mut m = vec![2, action];
    m.extend((-2i64).to_be_bytes()); // one finger
    m.extend(within(x, w).to_be_bytes());
    m.extend(within(y, h).to_be_bytes());
    m.extend((w as u16).to_be_bytes());
    m.extend((h as u16).to_be_bytes());
    m.extend(if action == 0 || action == 2 { [0xff; 2] } else { [0; 2] }); // how hard
    m.extend([0; 8]); // no mouse buttons
    m
}

fn press(action: u8, code: u32, meta: u32) -> Vec<u8> {
    [&[0, action][..], &code.to_be_bytes(), &0u32.to_be_bytes(), &meta.to_be_bytes()].concat()
}

/// Android's number for a key, and whether it edits text.
fn key(name: &str) -> Option<(u32, bool)> {
    Some(match name {
        "home" => (3, false),
        "back" => (4, false),
        "recent" => (187, false),
        "volume_up" => (24, false),
        "volume_down" => (25, false),
        "power" => (26, false),
        "enter" => (66, true),
        "del" => (67, true),
        "forward_del" => (112, true),
        "tab" => (61, true),
        "left" => (21, true),
        "right" => (22, true),
        "up" => (19, true),
        "down" => (20, true),
        "line_start" => (122, true),
        "line_end" => (123, true),
        "page_up" => (92, true),
        "page_down" => (93, true),
        "a" => (29, true),
        "c" => (31, true),
        "x" => (52, true),
        "z" => (54, true),
        _ => return None,
    })
}

pub struct Phones {
    phones: Arc<Vec<Phone>>,
    direct: Arc<Direct>,
}

impl Phones {
    /// `{"devices": {"<the master's name>": "<adb serial>"}, "scrcpy": "<path of its server>", "version": "4.1", "keyboard": "<socket>"}`
    pub fn new(config: &Value, short: super::direct::Way) -> Result<Phones> {
        let path = config["scrcpy"].as_str().ok_or_else(|| anyhow!("\"android\" needs \"scrcpy\": the path of scrcpy's server file"))?;
        let version = config["version"].as_str().ok_or_else(|| anyhow!("\"android\" needs \"version\": that of the scrcpy server"))?;
        let scrcpy = Arc::new(Scrcpy { jar: path.into(), version: version.into(), #[cfg(target_os = "macos")] refused: Arc::default() });
        let keyboard = config["keyboard"].as_str().map(String::from);
        let mut queues = Vec::new();
        let devices = config["devices"].as_object().filter(|d| !d.is_empty()).ok_or_else(|| anyhow!("\"android\" needs \"devices\""))?;
        let phones: Vec<Phone> = devices
            .iter()
            .enumerate()
            .map(|(index, (serial, local))| {
                let local = local.as_str().ok_or_else(|| anyhow!("{serial}: name its adb serial"))?.to_string();
                let ((input, inputs), (wake, woken)) = (channel(), channel());
                queues.push((inputs, woken));
                Ok(Phone { index, serial: serial.clone(), ready: ready(&local).into(), local, session: Mutex::default(), input, wake })
            })
            .collect::<Result<_>>()?;
        let phones = Arc::new(phones);
        let all = phones.clone();
        let heard = move |peer: &Arc<Peer>, said: Said| {
            let phone = &all[peer.device];
            match said {
                Said::Action(id, body) => drop(phone.input.send(Job { id, body, from: peer.clone() })),
                Said::KeyFrame => phone.key_frame(),
                Said::Watch => {
                    phone.key_frame();
                    phone.wake.send(()).ok();
                }
                Said::Gone => {
                    // It may have left with a finger on the glass.
                    phone.input.send(Job { id: String::new(), body: json!(RELEASE), from: peer.clone() }).ok();
                    phone.wake.send(()).ok();
                }
            }
        };
        let direct = Direct::new(short, Box::new(heard));
        for (index, (inputs, woken)) in queues.into_iter().enumerate() {
            let (all, scrcpy, d) = (phones.clone(), scrcpy.clone(), direct.clone());
            std::thread::spawn(move || all[index].tend(&scrcpy, &d, &woken));
            let (all, keyboard) = (phones.clone(), keyboard.clone());
            std::thread::spawn(move || {
                let phone = &all[index];
                let keyboard = Keyboard { serial: phone.local.clone(), socket: keyboard, line: None, failed: None };
                let mut hands = Hands { keyboard, held: None, tapped: None };
                for job in inputs {
                    if job.body == RELEASE {
                        hands.release(phone).ok();
                        continue;
                    }
                    let result = hands.perform(phone, &job.body).map(|()| json!({}));
                    job.from.reply(&job.id, &result);
                }
            });
        }
        Ok(Phones { phones, direct })
    }

    /// Without a model: the master knows these devices already.
    pub fn describe(&self) -> Vec<Value> {
        self.phones.iter().map(|p| json!({"serial": p.serial, "platform": "android", "ready": p.ready.load(Ordering::Relaxed)})).collect()
    }

    pub fn hear(&self, event: &Event, link: &Arc<OnceLock<Arc<Link>>>) {
        match event {
            Event::Reset => self.direct.close_all(), // the new master does not know them
            Event::Message(m) => {
                let path = m["path"].as_str().unwrap_or_default().replace("%3A", ":");
                let Some(("/direct" | "/direct-close", serial)) = path.split_once("?serial=") else { return };
                if let (Some(p), Some(id), Some(link)) = (self.phones.iter().find(|p| p.serial == serial), m["id"].as_str(), link.get()) {
                    self.direct.ask(link, id, p.index, &m["body"]);
                }
            }
            Event::KeyFrame => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_becomes_packets() {
        let mut stream = b"h264".to_vec();
        stream.extend([0x80, 0, 0, 0, 0, 0, 2, 0x88, 0, 0, 5, 0xa0]); // 648 x 1440
        for (flag, body) in [(0x40, &[1, 2][..]), (0x20, &[3]), (0, &[4, 5])] {
            stream.extend([flag, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, body.len() as u8]);
            stream.extend(body);
        }
        let (size, mut got) = (Default::default(), Vec::new());
        assert!(relay(&mut stream.as_slice(), &size, |p| got.push((p.key, p.data))).is_err()); // it ended
        assert_eq!((size.0.into_inner(), size.1.into_inner()), (648, 1440));
        let expected: [(bool, &[u8]); 4] = [(true, &[b'H', 4, 0, 0, 2, 0x88, 0, 0, 5, 0xa0]), (false, &[b'H', 1, 1, 2]), (true, &[b'H', 2, 3]), (false, &[b'H', 0, 4, 5])];
        assert_eq!(got, expected.map(|(k, d)| (k, d.to_vec())));
    }

    #[test]
    fn a_touch_stays_on_the_screen() {
        let m = touch_message(0, (9999.0, -3.0), (648, 1440));
        assert_eq!(m.len(), 32);
        assert_eq!(m[10..18], [0, 0, 2, 0x87, 0, 0, 0, 0]);
        assert_eq!(m[22..24], [0xff, 0xff]);
        assert_eq!(touch_message(1, (1.0, 1.0), (648, 1440))[22..24], [0, 0]);
    }
}
