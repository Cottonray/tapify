//! Touch, buttons and keys for a booted simulator.
//!
//! From Xcode 27 the guest drops the "Indigo" messages Simulator.app used to send. Input goes to
//! `dtuhidd` inside the simulator instead: XPC dictionaries to its digitizer service. The message
//! layout is the one idb (MIT, facebook/idb) documents.

use super::sim::Simulator;
use anyhow::{anyhow, bail, Context, Result};
use block2::{Block, RcBlock};
use objc2::msg_send;
use objc2_foundation::{NSError, NSString};
use serde_json::Value;
use std::ffi::{c_char, c_void, CStr};
use std::process::Command;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

type Xpc = *mut c_void;
type Handler = Block<dyn Fn(Xpc)>;

unsafe extern "C" {
    fn xpc_dictionary_create(keys: *const *const c_char, values: *const Xpc, count: usize) -> Xpc;
    fn xpc_dictionary_set_bool(d: Xpc, key: *const c_char, v: bool);
    fn xpc_dictionary_set_uint64(d: Xpc, key: *const c_char, v: u64);
    fn xpc_dictionary_set_int64(d: Xpc, key: *const c_char, v: i64);
    fn xpc_dictionary_set_data(d: Xpc, key: *const c_char, bytes: *const c_void, length: usize);
    fn xpc_dictionary_set_double(d: Xpc, key: *const c_char, v: f64);
    fn xpc_dictionary_set_string(d: Xpc, key: *const c_char, v: *const c_char);
    fn xpc_dictionary_set_value(d: Xpc, key: *const c_char, v: Xpc);
    fn xpc_array_create(objects: *const Xpc, count: usize) -> Xpc;
    fn xpc_release(o: Xpc);
    fn xpc_get_type(o: Xpc) -> *const c_void;
    static _xpc_type_dictionary: c_void;
    fn xpc_connection_set_event_handler(c: Xpc, handler: &Handler);
    fn xpc_connection_resume(c: Xpc);
    fn xpc_connection_cancel(c: Xpc);
    fn xpc_connection_send_message(c: Xpc, message: Xpc);
    fn xpc_connection_send_message_with_reply(c: Xpc, message: Xpc, queue: *mut c_void, reply: &Handler);
    fn xpc_connection_send_barrier(c: Xpc, done: &Block<dyn Fn()>);
    // The three the simulator tools use to reach a service of the guest.
    fn xpc_endpoint_create_mach_port_4sim(port: u32, a: u64, b: u64) -> Xpc;
    fn xpc_connection_create_from_endpoint(endpoint: Xpc) -> Xpc;
    fn xpc_connection_enable_sim2host_4sim(c: Xpc);
}

const SERVICE: &CStr = c"com.apple.coredevice.feature.remote.hid.digitizer";
const TIMEOUT: Duration = Duration::from_secs(4);

/// An XPC dictionary, released when dropped.
struct Dict(Xpc);

impl Dict {
    fn new() -> Dict {
        // SAFETY: an empty dictionary takes no arrays.
        Dict(unsafe { xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0) })
    }
    // SAFETY (all): valid C strings; `set_value` retains what it is given.
    fn uint(self, key: &CStr, v: u64) -> Dict {
        unsafe { xpc_dictionary_set_uint64(self.0, key.as_ptr(), v) };
        self
    }
    fn bool(self, key: &CStr, v: bool) -> Dict {
        unsafe { xpc_dictionary_set_bool(self.0, key.as_ptr(), v) };
        self
    }
    fn double(self, key: &CStr, v: f64) -> Dict {
        unsafe { xpc_dictionary_set_double(self.0, key.as_ptr(), v) };
        self
    }
    fn string(self, key: &CStr, v: &CStr) -> Dict {
        unsafe { xpc_dictionary_set_string(self.0, key.as_ptr(), v.as_ptr()) };
        self
    }
    fn int(self, key: &CStr, v: i64) -> Dict {
        unsafe { xpc_dictionary_set_int64(self.0, key.as_ptr(), v) };
        self
    }
    fn data(self, key: &CStr, v: &[u8]) -> Dict {
        unsafe { xpc_dictionary_set_data(self.0, key.as_ptr(), v.as_ptr().cast(), v.len()) };
        self
    }
    /// An array of one.
    fn array(self, key: &CStr, v: Dict) -> Dict {
        unsafe {
            let array = xpc_array_create(&v.0, 1);
            xpc_dictionary_set_value(self.0, key.as_ptr(), array);
            xpc_release(array);
        }
        self
    }
    fn dict(self, key: &CStr, v: Dict) -> Dict {
        unsafe { xpc_dictionary_set_value(self.0, key.as_ptr(), v.0) };
        self
    }
}

impl Drop for Dict {
    fn drop(&mut self) {
        unsafe { xpc_release(self.0) };
    }
}

fn message(kind: &CStr, barrier: bool, payload: Dict) -> Dict {
    Dict::new().string(c"messageType", kind).bool(c"isBarrier", barrier).string(c"featureIdentifier", SERVICE).dict(c"payload", payload)
}

fn key_event(usage: u64, down: bool) -> Dict {
    Dict::new().uint(c"usageCode", usage).uint(c"state", if down { 1 } else { 2 })
}

struct Connection {
    raw: Xpc,
    /// The daemon went away. What it held, such as a finger on the glass, went with it.
    broken: Arc<AtomicBool>,
}

// SAFETY: XPC connections are thread-safe.
unsafe impl Send for Connection {}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe {
            xpc_connection_cancel(self.raw);
            xpc_release(self.raw);
        }
    }
}

impl Connection {
    fn open(sim: &Simulator) -> Result<Connection> {
        let connection = Connection::to(sim, SERVICE)?;
        // Usage 0 presses nothing.
        connection.ask(&message(c"IndigoKeyboardButtonEvent", true, key_event(0, false)))?;
        std::thread::sleep(Duration::from_millis(200)); // the guest is still opening the device
        Ok(connection)
    }

    fn to(sim: &Simulator, service: &CStr) -> Result<Connection> {
        let service = NSString::from_str(service.to_str()?);
        let mut err: *mut NSError = null_mut();
        // SAFETY: -[SimDevice lookup:error:] returns a send right; the XPC calls own what they return.
        let raw = unsafe {
            let port: u32 = msg_send![sim.device(), lookup: &*service, error: &mut err];
            if port == 0 {
                let why = err.as_ref().map_or_else(|| "no such service".into(), |e| e.localizedDescription().to_string());
                bail!("touch input needs Xcode 27 or later: {why}");
            }
            let endpoint = xpc_endpoint_create_mach_port_4sim(port, 0, 0);
            if endpoint.is_null() {
                bail!("touch input: no endpoint");
            }
            let c = xpc_connection_create_from_endpoint(endpoint);
            xpc_release(endpoint);
            if c.is_null() {
                bail!("touch input: no connection");
            }
            xpc_connection_enable_sim2host_4sim(c);
            c
        };
        let broken = Arc::new(AtomicBool::new(false));
        let gone = broken.clone();
        // Only errors arrive here: the service never sends on its own.
        let handler = RcBlock::new(move |_: Xpc| gone.store(true, Ordering::Relaxed));
        unsafe {
            xpc_connection_set_event_handler(raw, &handler);
            xpc_connection_resume(raw);
        }
        Ok(Connection { raw, broken })
    }

    /// Send and wait for the answer. launchd vends the port even when the daemon cannot run, and
    /// sends to it vanish, so only a reply proves somebody reads.
    fn ask(&self, m: &Dict) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let reply = RcBlock::new(move |r: Xpc| {
            tx.send(unsafe { std::ptr::eq(xpc_get_type(r), &raw const _xpc_type_dictionary) }).ok();
        });
        unsafe { xpc_connection_send_message_with_reply(self.raw, m.0, null_mut(), &reply) };
        match rx.recv_timeout(TIMEOUT) {
            Ok(true) => Ok(()),
            _ => bail!("touch input: the simulator does not answer (still booting?)"),
        }
    }

    /// Send and wait until it left, so the order is kept.
    fn send(&self, m: &Dict) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move || {
            tx.send(()).ok();
        });
        unsafe {
            xpc_connection_send_message(self.raw, m.0);
            xpc_connection_send_barrier(self.raw, &done);
        }
        rx.recv_timeout(TIMEOUT).map_err(|_| anyhow!("touch input: the simulator did not take the event"))
    }
}

/// A hardware keyboard plugged into the simulator for as long as this lives.
struct Keyboard(Connection);

impl Keyboard {
    /// The first ID after the keyboard `dtuhidd` has of its own.
    const ID: u64 = 0x201;

    fn plug(sim: &Simulator) -> Result<Keyboard> {
        let connection = Connection::to(sim, c"com.apple.coredevice.feature.remote.universalhidservice")?;
        let value = |kind: &CStr, v: i64| Dict::new().int(kind, v);
        let text = |v: &CStr| Dict::new().string(c"string", v);
        let usage = Dict::new().dict(c"DeviceUsagePage", value(c"int", 1)).dict(c"DeviceUsage", value(c"int", 6));
        let properties = Dict::new()
            .dict(c"_ServiceID", Dict::new().uint(c"uint", Self::ID))
            .dict(c"Product", text(c"tapify keyboard"))
            .dict(c"Transport", text(c"CoreDevice"))
            .dict(c"DeviceTypeHint", text(c"Keyboard"))
            .dict(c"PrimaryUsagePage", value(c"int", 1))
            .dict(c"PrimaryUsage", value(c"int", 6))
            .dict(c"DeviceUsagePairs", Dict::new().array(c"array", Dict::new().dict(c"dictionary", usage)));
        let service = Dict::new().dict(c"_CoreDevice_codablePropertyStorage", properties);
        connection.ask(&request(c"createService", Dict::new().dict(c"_0", service)))?;
        Ok(Keyboard(connection))
    }

    /// Hold exactly these keys: a report is the state of the whole keyboard, one bit for each usage.
    fn hold(&self, keys: &[u64]) -> Result<()> {
        let mut report = [0u8; 31];
        report[0] = 1; // the report ID
        for &key in keys {
            report[1 + key as usize / 8] |= 1 << (key % 8);
        }
        self.0.send(&request(c"send", Dict::new().data(c"_0", &report).uint(c"_1", Self::ID)))
    }
}

fn request(name: &CStr, arguments: Dict) -> Dict {
    Dict::new().bool(c"isBarrier", false).dict(c"payload", Dict::new().dict(name, arguments))
}

type Point = (f64, f64);

#[derive(Clone, Copy)]
enum Phase {
    Start,
    Move,
    End,
}

/// An edge swipe is a system gesture only when the touch says where it came from.
fn edge(p: Point) -> u64 {
    match p {
        (_, y) if y <= 0.005 => 1,
        (x, _) if x <= 0.01 => 2,
        (_, y) if y >= 0.99 => 3,
        (x, _) if x >= 0.99 => 4,
        _ => 0,
    }
}

/// The USB HID usage of a character on a US keyboard, and whether it needs Shift.
fn us_key(c: char) -> Option<(u64, bool)> {
    const PLAIN: &str = "\n\0\0\t -=[]\\\0;'`,./";
    const SHIFTED: &str = "\0\0\0\0\0_+{}|\0:\"~<>?";
    let find = |row: &str| row.chars().position(|k| k == c && c != '\0').map(|i| 40 + i as u64);
    Some(match c {
        'a'..='z' => (4 + c as u64 - 'a' as u64, false),
        'A'..='Z' => (4 + c as u64 - 'A' as u64, true),
        '1'..='9' => (30 + c as u64 - '1' as u64, false),
        '0' => (39, false),
        _ => match "!@#$%^&*()".chars().position(|k| k == c) {
            Some(i) => (30 + i as u64, true),
            None => find(PLAIN).map(|u| (u, false)).or_else(|| find(SHIFTED).map(|u| (u, true)))?,
        },
    })
}

/// Whether a US and a Korean keyboard type the same with this key.
fn neutral(c: char) -> bool {
    c.is_ascii() && !c.is_ascii_alphabetic() && !"`~\\|".contains(c)
}

/// The keys of the two-set Korean keyboard that type this, or nothing when a character is not Hangul.
fn hangul_keys(text: &str) -> Option<Vec<(u64, bool)>> {
    const FIRST: [&str; 19] = ["r", "R", "s", "e", "E", "f", "a", "q", "Q", "t", "T", "d", "w", "W", "c", "z", "x", "v", "g"];
    const VOWEL: [&str; 21] =
        ["k", "o", "i", "O", "j", "p", "u", "P", "h", "hk", "ho", "hl", "y", "n", "nj", "np", "nl", "b", "m", "ml", "l"];
    const LAST: [&str; 28] = [
        "", "r", "R", "rt", "s", "sw", "sg", "e", "f", "fr", "fa", "fq", "ft", "fx", "fv", "fg", "a", "q", "qt", "t", "T", "d", "w", "c",
        "z", "x", "v", "g",
    ];
    // The letters on their own, from U+3131: consonants, then the vowels in the order above.
    const CONSONANT: [&str; 30] = [
        "r", "R", "rt", "s", "sw", "sg", "e", "E", "f", "fr", "fa", "fq", "ft", "fx", "fv", "fg", "a", "q", "Q", "qt", "t", "T", "d", "w",
        "W", "c", "z", "x", "v", "g",
    ];
    let mut keys = Vec::new();
    for c in text.chars() {
        let typed = match c as usize {
            n @ 0xac00..=0xd7a3 => {
                let n = n - 0xac00;
                [FIRST[n / 588], VOWEL[n % 588 / 28], LAST[n % 28]].concat()
            }
            n @ 0x3131..=0x314e => CONSONANT[n - 0x3131].into(),
            n @ 0x314f..=0x3163 => VOWEL[n - 0x314f].into(),
            _ => return None,
        };
        keys.extend(typed.chars().filter_map(us_key));
    }
    Some(keys)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Language {
    English,
    Korean,
}

/// The keyboards the simulator has, as `defaults read -g` prints them.
fn keyboards(defaults: &str) -> [Option<String>; 2] {
    let find = |language: &str| {
        let name = |line: &str| line.trim().trim_end_matches(',').trim_matches('"').to_string();
        defaults.lines().map(name).find(|k| k.starts_with(language) && k.contains("@sw="))
    };
    let found = [find("en"), find("ko")];
    if found.iter().any(Option::is_some) {
        return found;
    }
    // Nobody changed the list yet: English, and the languages of the device.
    let korean = defaults.lines().any(|l| l.trim().trim_matches('"').starts_with("ko-"));
    [Some("en_US@sw=QWERTY;hw=Automatic".into()), korean.then(|| "ko_KR@sw=Korean;hw=Automatic".into())]
}

const SHIFT: u64 = 0xe1;
const OPTION: u64 = 0xe2;
const COMMAND: u64 = 0xe3;
const BACKSPACE: u64 = 0x2a;
const CAPS_LOCK: u64 = 0x39;
const RIGHT: u64 = 0x4f;
const LEFT: u64 = 0x50;

/// A key the server names, as iOS takes it: its HID usage, and what is held with it.
///
/// `ctrl` is the Ctrl of Android and Windows. iOS uses Command for shortcuts and Option for moving
/// and deleting by word. Text fields ignore Home and End, so those are Command and an arrow. There is
/// no back key; Escape is what a keyboard has in its place.
fn ios_key(name: &str, shift: bool, ctrl: bool) -> Option<(u64, Vec<u64>)> {
    let word = ctrl.then_some(OPTION);
    let (usage, with) = match name {
        "del" => (BACKSPACE, word),
        "forward_del" => (0x4c, word),
        "right" => (0x4f, word),
        "left" => (0x50, word),
        "down" => (0x51, word),
        "up" => (0x52, word),
        // With Ctrl, the start and end of the whole text.
        "line_start" => (if ctrl { 0x52 } else { 0x50 }, Some(COMMAND)),
        "line_end" => (if ctrl { 0x51 } else { 0x4f }, Some(COMMAND)),
        "a" | "c" | "x" | "z" => (us_key(name.chars().next()?)?.0, ctrl.then_some(COMMAND)),
        _ if ctrl => return None, // Command would make some of the rest shortcuts of the system
        "enter" => (0x28, None),
        "back" => (0x29, None),
        "tab" => (0x2b, None),
        "page_up" => (0x4b, None),
        "page_down" => (0x4e, None),
        _ => return None,
    };
    Some((usage, with.into_iter().chain(shift.then_some(SHIFT)).collect()))
}

pub struct Hid {
    sim: Arc<Simulator>,
    connection: Connection,
    /// Where the finger is, and the edge it came from.
    held: Option<(Point, u64)>,
    /// There while somebody types, and when a key was last pressed. The keyboard on the screen hides meanwhile.
    keyboard: Option<(Keyboard, Instant)>,
    /// The names of the English and the Korean keyboard of the simulator.
    keyboards: [Option<String>; 2],
    /// The keyboard selected, until a touch may have changed it.
    language: Option<Language>,
    /// The keyboard last typed with.
    last: Option<Language>,
    /// When the guest was told to select it.
    selecting: Option<Instant>,
    /// Keys of a syllable the viewer is still composing, which are typed already.
    composed: Vec<(u64, bool)>,
    /// How many keys of the last syllable the guest still holds. It may go on with it when more is typed.
    open: usize,
}

/// How many keys of its last syllable a guest holds after this text.
fn unfinished(text: &str) -> usize {
    text.chars().next_back().and_then(|c| hangul_keys(c.encode_utf8(&mut [0; 4]))).map_or(0, |keys| keys.len())
}

/// A touch this long after the last key brings the keyboard on the screen back.
const TYPING: Duration = Duration::from_secs(10);
/// How long the guest takes to select the keyboard it is told to: 0.55 s, measured.
const SELECTING: Duration = Duration::from_millis(750);
/// Between a key and Caps Lock. Closer together, some were lost; at this distance none of 50 was.
const PAUSE: Duration = Duration::from_millis(300);
/// How long a web page takes to handle a key. Of two arrows sent at once the second was lost; 30 ms apart, it was not.
const HANDLING: Duration = Duration::from_millis(60);

impl Hid {
    pub fn open(sim: Arc<Simulator>) -> Result<Hid> {
        let connection = Connection::open(&sim)?;
        Ok(Hid {
            sim,
            connection,
            held: None,
            keyboard: None,
            keyboards: [None, None],
            language: None,
            last: None,
            selecting: None,
            composed: Vec::new(),
            open: 0,
        })
    }

    fn send(&mut self, kind: &CStr, payload: Dict) -> Result<()> {
        if self.connection.broken.load(Ordering::Relaxed) {
            self.held = None;
            self.connection = Connection::open(&self.sim)?;
        }
        self.connection.send(&message(kind, false, payload))
    }

    fn contact(&mut self, p: Point, phase: Phase, edge: u64) -> Result<()> {
        let point = Dict::new().double(c"x", p.0).double(c"y", p.1);
        let payload = Dict::new().dict(c"pointOne", point).uint(c"eventType", phase as u64).uint(c"edge", edge).uint(c"target", 0);
        self.send(c"IndigoDigitizerEvent", payload)
    }

    fn down(&mut self, p: Point) -> Result<()> {
        self.release()?;
        self.touched()?;
        let edge = edge(p);
        self.contact(p, Phase::Start, edge)?;
        self.held = Some((p, edge));
        Ok(())
    }

    fn drag(&mut self, p: Point) -> Result<()> {
        let Some((_, edge)) = self.held else {
            return Ok(()); // already lifted, because the connection was lost
        };
        self.contact(p, Phase::Move, edge)?;
        self.held = self.held.map(|_| (p, edge));
        Ok(())
    }

    fn up(&mut self, p: Point) -> Result<()> {
        let Some((_, edge)) = self.held.take() else {
            return Ok(());
        };
        self.contact(p, Phase::End, edge)?;
        self.keyboard.take_if(|(_, used)| used.elapsed() > TYPING);
        if let (Some(_), Some(language)) = (&self.keyboard, self.last) {
            // Before the next key, so nobody waits for it. No key on the screen asks for another: it is hidden.
            self.tell(language)?;
        }
        Ok(())
    }

    /// Another field, app or key on the screen may select another keyboard.
    fn touched(&mut self) -> Result<()> {
        self.composed.clear();
        self.language = None;
        self.settle()?;
        self.handled();
        Ok(())
    }

    /// Wait until what was typed last has reached the field, so that what comes next does not overtake it.
    fn handled(&self) {
        if let Some((_, used)) = &self.keyboard {
            std::thread::sleep(HANDLING.saturating_sub(used.elapsed()));
        }
    }

    /// End the syllable the guest holds. On a web page it would open the next field too: `회` typed in
    /// one and `광` in another gave `회광`. Left and right leave the cursor where it was, since a
    /// letter was just typed before it.
    fn settle(&mut self) -> Result<()> {
        if std::mem::take(&mut self.open) > 0 && self.keyboard.is_some() {
            for arrow in [LEFT, RIGHT] {
                self.handled();
                self.chord(&[], arrow)?;
            }
            self.handled();
        }
        Ok(())
    }

    /// Lift a finger nobody will lift any more.
    pub fn release(&mut self) -> Result<()> {
        match self.held {
            Some((p, _)) => self.up(p),
            None => Ok(()),
        }
    }

    pub fn holding(&self) -> bool {
        self.held.is_some()
    }

    /// A button of the HID consumer page.
    fn button(&mut self, usage: u64) -> Result<()> {
        self.touched()?;
        for state in [1, 2] {
            let payload = Dict::new().uint(c"usagePage", 0x0c).uint(c"usageCode", usage).uint(c"state", state);
            self.send(c"IndigoButtonEvent", payload)?;
            std::thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    }

    /// The keyboard of ours, plugged in when it is not.
    ///
    /// `dtuhidd` has one already, but the guest knows nothing about it: an app keeps the layout it
    /// started with for that one, so `a` types `ㅁ` long after English was selected.
    fn keyboard(&mut self) -> Result<&Keyboard> {
        if self.keyboard.as_ref().is_some_and(|(k, _)| k.0.broken.load(Ordering::Relaxed)) {
            self.keyboard = None;
        }
        if let Some(told) = self.selecting.take() {
            std::thread::sleep(SELECTING.saturating_sub(told.elapsed()));
        }
        let (keyboard, used) = match self.keyboard.take() {
            Some(plugged) => self.keyboard.insert(plugged),
            None => self.keyboard.insert((Keyboard::plug(&self.sim)?, Instant::now())),
        };
        *used = Instant::now();
        Ok(keyboard)
    }

    /// Press a key while others are held. What went down comes up again, even when the press failed.
    fn chord(&mut self, held: &[u64], usage: u64) -> Result<()> {
        let keyboard = self.keyboard()?;
        let pressed = if held.is_empty() { Ok(()) } else { keyboard.hold(held) };
        let pressed = pressed.and_then(|()| keyboard.hold(&[held, &[usage]].concat()));
        pressed.and(keyboard.hold(held)).and(if held.is_empty() { Ok(()) } else { keyboard.hold(&[]) })
    }

    fn type_keys(&mut self, keys: &[(u64, bool)]) -> Result<()> {
        keys.iter().try_for_each(|&(usage, shifted)| self.chord(if shifted { &[SHIFT] } else { &[] }, usage))
    }

    /// Select the keyboard of a language. False when the simulator has none.
    fn select(&mut self, language: Language) -> Result<bool> {
        if self.keyboards[language as usize].is_none() {
            let read = Command::new("xcrun").args(["simctl", "spawn", &self.sim.udid, "defaults", "read", "-g"]).output();
            self.keyboards = keyboards(&String::from_utf8_lossy(&read.context("reading the keyboards of the simulator")?.stdout));
        }
        match self.language {
            Some(selected) if selected == language => {}
            Some(_) if self.selecting.is_none() && self.keyboards[language as usize].is_some() => {
                // Caps Lock goes back and forth between the two at once, but not right after another
                // key or while the guest is still selecting one.
                let typed = self.keyboard.as_ref().map_or(PAUSE, |(_, used)| used.elapsed());
                std::thread::sleep(PAUSE.saturating_sub(typed));
                self.chord(&[], CAPS_LOCK)?;
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                self.keyboard()?; // before the switch: only a keyboard the guest knows follows it
                if !self.tell(language)? {
                    return Ok(false);
                }
            }
        }
        (self.language, self.last) = (Some(language), Some(language));
        Ok(true)
    }

    /// Tell the guest which keyboard to select. It takes a while, and typing before it is done cancels
    /// it, so the next key waits.
    fn tell(&mut self, language: Language) -> Result<bool> {
        let Some(name) = self.keyboards[language as usize].as_deref().map(NSString::from_str) else {
            return Ok(false);
        };
        let mut err: *mut NSError = null_mut();
        // SAFETY: -[SimDevice setKeyboardLanguage:error:] takes a string and fills in the error.
        let done: bool = unsafe { msg_send![self.sim.device(), setKeyboardLanguage: &*name, error: &mut err] };
        if done {
            self.language = Some(language);
            self.selecting = Some(Instant::now());
        }
        Ok(done)
    }

    /// Type with the keyboard of the language the text is in, whatever was selected. The simulator
    /// composes Hangul by itself. What neither keyboard has goes through the pasteboard.
    fn text(&mut self, text: &str) -> Result<()> {
        let composed = std::mem::take(&mut self.composed);
        if let Some(keys) = hangul_keys(text) {
            if self.select(Language::Korean)? {
                self.open = unfinished(text);
                return match composed.strip_prefix(keys.as_slice()) {
                    // The last consonant moved on to the next syllable, which is composed now.
                    Some(rest) => {
                        self.composed = rest.to_vec();
                        Ok(())
                    }
                    None => self.retype(&composed, &keys),
                };
            }
        }
        self.retype(&composed, &[])?;
        self.open = self.open.saturating_sub(composed.len());
        let hangul = |c: char| hangul_keys(c.encode_utf8(&mut [0; 4])).is_some();
        if !text.chars().all(|c| us_key(c).is_some() || hangul(c)) {
            return self.paste(text);
        }
        let mut rest = text;
        while let Some(c) = rest.chars().find(|&c| !neutral(c)).or(rest.chars().next()) {
            let korean = hangul(c);
            let end = rest.find(|c| !neutral(c) && hangul(c) != korean).unwrap_or(rest.len());
            let run;
            (run, rest) = rest.split_at(end);
            let language = if korean { Language::Korean } else { Language::English };
            // Digits and the like need no switch once a keyboard is known to be selected.
            if (self.language.is_none() || !run.chars().all(neutral)) && !self.select(language)? && korean {
                self.paste(run)?;
                continue;
            }
            for c in run.chars() {
                let keys = us_key(c).map(|k| vec![k]).or_else(|| hangul_keys(c.encode_utf8(&mut [0; 4])));
                self.type_keys(&keys.unwrap_or_default())?;
            }
            self.open = unfinished(run);
        }
        Ok(())
    }

    /// Show the syllable the viewer is composing, before it is finished.
    fn compose(&mut self, text: &str) -> Result<()> {
        let Some(keys) = hangul_keys(text) else {
            return Ok(()); // another language: it comes whole when it is finished
        };
        if keys.is_empty() && self.composed.is_empty() || !self.select(Language::Korean)? {
            return Ok(());
        }
        let composed = std::mem::take(&mut self.composed);
        self.retype(&composed, &keys)?;
        self.open = unfinished(text);
        self.composed = keys;
        Ok(())
    }

    /// Turn the keys typed into others. Backspace takes back one key of a syllable being composed.
    fn retype(&mut self, typed: &[(u64, bool)], keys: &[(u64, bool)]) -> Result<()> {
        let same = typed.iter().zip(keys).take_while(|(a, b)| a == b).count();
        (same..typed.len()).try_for_each(|_| self.chord(&[], BACKSPACE))?;
        self.type_keys(&keys[same..])
    }

    /// Through the pasteboard and Cmd-V; iOS may ask to allow it.
    fn paste(&mut self, text: &str) -> Result<()> {
        use std::io::Write;
        self.settle()?;
        let mut child = Command::new("xcrun")
            .args(["simctl", "pbcopy", &self.sim.udid])
            .env("LC_ALL", "en_US.UTF-8")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .context("running simctl pbcopy")?;
        child.stdin.take().unwrap().write_all(text.as_bytes())?;
        if !child.wait()?.success() {
            bail!("simctl pbcopy failed");
        }
        const V: u64 = 0x19;
        self.chord(&[COMMAND], V)
    }

    pub fn perform(&mut self, action: &Value) -> Result<()> {
        let n = |k: &str| action[k].as_f64().ok_or_else(|| anyhow!("{k} is missing"));
        let (w, h) = self.sim.points;
        let at = |x: &str, y: &str| -> Result<Point> { Ok(((n(x)? / w).clamp(0.0, 1.0), (n(y)? / h).clamp(0.0, 1.0))) };
        match action["type"].as_str().unwrap_or_default() {
            "touch" => {
                let p = at("x", "y")?;
                match action["phase"].as_str().unwrap_or_default() {
                    "down" => self.down(p),
                    "move" => self.drag(p),
                    "up" | "cancel" => self.up(p),
                    other => bail!("unknown touch phase {other}"),
                }
            }
            "tap" => {
                let p = at("x", "y")?;
                self.down(p)?;
                std::thread::sleep(Duration::from_millis(40));
                self.up(p)
            }
            "swipe" => {
                let (a, b) = (at("x1", "y1")?, at("x2", "y2")?);
                let total = Duration::from_millis(action["ms"].as_u64().unwrap_or(350).clamp(80, 2000));
                self.down(a)?;
                let start = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_millis(12));
                    let t = (start.elapsed().as_secs_f64() / total.as_secs_f64()).min(1.0);
                    self.drag((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t))?;
                    if t >= 1.0 {
                        break;
                    }
                }
                self.up(b)
            }
            "text" => self.text(action["text"].as_str().unwrap_or_default()),
            "compose" => self.compose(action["text"].as_str().unwrap_or_default()),
            "key" => match action["key"].as_str().unwrap_or_default() {
                "home" => self.button(0x40),
                "power" => self.button(0x30),
                "volume_up" => self.button(0xe9),
                "volume_down" => self.button(0xea),
                name => {
                    let ctrl = action["ctrl"] == true;
                    let (usage, held) = ios_key(name, action["shift"] == true, ctrl)
                        .ok_or_else(|| anyhow!("no {}{name} key on iOS", if ctrl { "ctrl+" } else { "" }))?;
                    self.composed.clear();
                    match (name, held.is_empty()) {
                        ("del", true) => self.open = self.open.saturating_sub(1), // takes back one key of it
                        ("enter", _) => self.open = 0,                            // ends it by itself
                        _ => self.settle()?,
                    }
                    self.chord(&held, usage)
                }
            },
            other => bail!("unknown action {other}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{hangul_keys, ios_key, keyboards, neutral, unfinished, us_key, COMMAND, OPTION, SHIFT};

    #[test]
    fn us_keyboard() {
        for (c, usage, shift) in [
            ('a', 4, false), ('Z', 29, true), ('0', 39, false), (')', 39, true), ('\n', 40, false), (' ', 44, false),
            ('-', 45, false), ('\\', 49, false), (';', 51, false), ('/', 56, false), ('_', 45, true), ('"', 52, true), ('?', 56, true),
        ] {
            assert_eq!(us_key(c), Some((usage, shift)), "{c}");
        }
        assert_eq!(us_key('\u{e9}'), None);
    }

    #[test]
    fn keys_of_the_server() {
        for (name, shift, ctrl, usage, held) in [
            ("enter", false, false, 0x28, &[][..]),
            ("back", false, false, 0x29, &[]),
            ("tab", true, false, 0x2b, &[SHIFT]),
            ("left", false, false, 0x50, &[]),
            ("right", true, false, 0x4f, &[SHIFT]),
            ("up", true, true, 0x52, &[OPTION, SHIFT]),
            ("del", false, true, 0x2a, &[OPTION]),
            ("forward_del", false, false, 0x4c, &[]),
            ("line_start", false, false, 0x50, &[COMMAND]),
            ("line_end", true, false, 0x4f, &[COMMAND, SHIFT]),
            ("line_start", false, true, 0x52, &[COMMAND]),
            ("line_end", false, true, 0x51, &[COMMAND]),
            ("page_down", false, false, 0x4e, &[]),
            ("a", false, true, 4, &[COMMAND]),
            ("z", true, true, 29, &[COMMAND, SHIFT]),
        ] {
            assert_eq!(ios_key(name, shift, ctrl), Some((usage, held.to_vec())), "{name}");
        }
        // Command+Tab and the like belong to the system.
        assert_eq!(ios_key("tab", false, true), None);
        assert_eq!(ios_key("volume_up", false, false), None);
    }

    #[test]
    fn hangul_on_a_two_set_keyboard() {
        let typed = |text: &str| {
            let letter = |&(usage, shift): &(u64, bool)| {
                let c = (b'a' + (usage - 4) as u8) as char;
                if shift { c.to_ascii_uppercase() } else { c }
            };
            hangul_keys(text).map(|keys| keys.iter().map(letter).collect::<String>())
        };
        for (text, keys) in [
            ("한글", "gksrmf"), ("값", "rkqt"), ("뷁", "qnpfr"), ("꿻", "Rnpfq"), ("쌓", "Tkg"), ("의", "dml"), ("힣", "glg"),
            ("ㅎ", "g"), ("ㅏ", "k"), ("ㅢ", "ml"), ("ㅣ", "l"), ("ㄳ", "rt"), ("", ""),
        ] {
            assert_eq!(typed(text).as_deref(), Some(keys), "{text}");
        }
        assert_eq!(typed("한 글"), None);
        assert_eq!(typed("漢"), None);
        assert_eq!(["조회", "값", "한 ", "한1", "한a", ""].map(unfinished), [3, 4, 0, 0, 0, 0]);
        assert!(neutral('1') && neutral(' ') && neutral('?'));
        assert!(!neutral('a') && !neutral('\\') && !neutral('한'));
    }

    #[test]
    fn keyboards_of_the_simulator() {
        let listed = "AppleKeyboards =     (\n        \"ko_KR@sw=Korean10Key;hw=Automatic\",\n        \"en_GB@sw=QWERTY;hw=Automatic\",\n        \"emoji@sw=Emoji\"\n    );";
        assert_eq!(keyboards(listed), [Some("en_GB@sw=QWERTY;hw=Automatic".into()), Some("ko_KR@sw=Korean10Key;hw=Automatic".into())]);
        let fresh = |language: &str| keyboards(&format!("AppleLanguages =     (\n        \"{language}\"\n    );"));
        assert!(fresh("ko-KR").iter().all(Option::is_some));
        assert_eq!(fresh("en-US"), [Some("en_US@sw=QWERTY;hw=Automatic".into()), None]);
    }
}
