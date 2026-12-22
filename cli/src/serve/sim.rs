//! A booted simulator and its screen, without idb, Appium or an XCUITest runner.
//!
//! CoreSimulator hands out the framebuffer as an IOSurface. It is private and looked up at run
//! time, so a missing piece is an error on this device, not a tool that will not start.

use super::link::Codec;
use super::video::{Encoder, Sink};
use anyhow::{anyhow, bail, Result};
use block2::{ManualBlockEncoding, RcBlock};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::{msg_send, sel};
use objc2_foundation::{NSArray, NSError, NSSize, NSString, NSUUID};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlerror() -> *const c_char;
}
const RTLD_NOW: c_int = 2;

/// Loads CoreSimulator once and returns the selected Xcode's developer directory.
fn developer_dir() -> Result<&'static str> {
    static DIR: OnceLock<Result<String, String>> = OnceLock::new();
    DIR.get_or_init(|| {
        const PATH: &CStr = c"/Library/Developer/PrivateFrameworks/CoreSimulator.framework/CoreSimulator";
        // SAFETY: a valid C string; the image is never closed.
        if unsafe { dlopen(PATH.as_ptr(), RTLD_NOW) }.is_null() {
            return Err(unsafe { CStr::from_ptr(dlerror()) }.to_string_lossy().into_owned());
        }
        let out = Command::new("xcode-select").arg("-p").output().map_err(|e| format!("xcode-select: {e}"))?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    })
    .as_deref()
    .map_err(|e| anyhow!("{e}"))
}

fn class(name: &CStr) -> Result<&'static AnyClass> {
    AnyClass::get(name).ok_or_else(|| anyhow!("no class {} — this Xcode is not supported", name.to_string_lossy()))
}

/// An Objective-C object used from several threads. CoreSimulator's objects are XPC proxies
/// that do their own locking.
struct Shared(Retained<AnyObject>);
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub struct Simulator {
    pub udid: String,
    device: Shared,
    pub name: String,
    /// In points: what touch coordinates are given in.
    pub points: (f64, f64),
    pixels: NSSize,
}

/// `SimDeviceStateBooted`.
const BOOTED: u64 = 3;

impl Simulator {
    pub fn find(udid: &str) -> Result<Simulator> {
        let dir = developer_dir()?;
        autoreleasepool(|_| unsafe {
            let dir = NSString::from_str(dir);
            let mut err: Option<Retained<NSError>> = None;
            let ctx: Option<Retained<AnyObject>> =
                msg_send![class(c"SimServiceContext")?, sharedServiceContextForDeveloperDir: &*dir, error: &mut err];
            let ctx = ctx.ok_or_else(|| anyhow!("CoreSimulator: {}", why(&err)))?;
            let set: Option<Retained<AnyObject>> = msg_send![&*ctx, defaultDeviceSetWithError: &mut err];
            let set = set.ok_or_else(|| anyhow!("CoreSimulator device set: {}", why(&err)))?;
            let devices: Retained<NSArray<AnyObject>> = msg_send![&*set, devices];
            for d in devices.iter() {
                let id: Retained<NSUUID> = msg_send![&*d, UDID];
                if !id.UUIDString().to_string().eq_ignore_ascii_case(udid) {
                    continue;
                }
                let name: Retained<NSString> = msg_send![&*d, name];
                let kind: Retained<AnyObject> = msg_send![&*d, deviceType];
                let pixels: NSSize = msg_send![&*kind, mainScreenSize];
                let scale: f32 = msg_send![&*kind, mainScreenScale];
                let scale = f64::from(scale).max(1.0);
                return Ok(Simulator {
                    udid: udid.to_string(),
                    name: name.to_string(),
                    points: (pixels.width / scale, pixels.height / scale),
                    pixels,
                    device: Shared(d),
                });
            }
            bail!("no simulator {udid} on this Mac (xcrun simctl list devices)")
        })
    }

    pub(super) fn device(&self) -> &AnyObject {
        &self.device.0
    }

    pub fn booted(&self) -> bool {
        let state: u64 = unsafe { msg_send![&*self.device.0, state] };
        state == BOOTED
    }

    /// The descriptor of the built-in display: the port whose size is the device's screen.
    fn screen(&self) -> Result<Shared> {
        autoreleasepool(|_| unsafe {
            let io: Option<Retained<AnyObject>> = msg_send![&*self.device.0, io];
            let ports: Retained<NSArray<AnyObject>> = msg_send![&*io.ok_or_else(|| anyhow!("the simulator has no IO"))?, ioPorts];
            for port in ports.iter() {
                let descriptor: Option<Retained<AnyObject>> = msg_send![&*port, descriptor];
                let Some(d) = descriptor else { continue };
                if !responds(&d, sel!(framebufferSurface)) || !responds(&d, sel!(displaySize)) {
                    continue;
                }
                let size: NSSize = msg_send![&*d, displaySize];
                if size == self.pixels {
                    return Ok(Shared(d));
                }
            }
            bail!("the simulator shows no screen yet")
        })
    }
}

fn responds(o: &AnyObject, s: Sel) -> bool {
    unsafe { msg_send![o, respondsToSelector: s] }
}

fn why(e: &Option<Retained<NSError>>) -> String {
    e.as_ref().map_or_else(|| "unknown error".into(), |e| e.localizedDescription().to_string())
}

// ── Screen ──

#[derive(Default)]
struct Dirty {
    frame: bool,
    surface: bool,
}

#[derive(Default)]
struct Wanted {
    h264: bool,
    jpeg: bool,
    key: bool,
}

struct ScreenState {
    dirty: Mutex<Dirty>,
    changed: Condvar,
    wanted: Mutex<Wanted>,
    stop: AtomicBool,
}

/// Encodes what the simulator draws, as it draws it. A still screen sends nothing.
pub struct Screen {
    state: Arc<ScreenState>,
    thread: Option<std::thread::JoinHandle<()>>,
}

type Object = *mut AnyObject;
// SAFETY (both): the encodings are what clang emits for these blocks on 64-bit.
struct OneObject;
unsafe impl ManualBlockEncoding for OneObject {
    type Arguments = (Object,);
    type Return = ();
    const ENCODING_CSTR: &'static CStr = c"v16@?0@8";
}
struct TwoObjects;
unsafe impl ManualBlockEncoding for TwoObjects {
    type Arguments = (Object, Object);
    type Return = ();
    const ENCODING_CSTR: &'static CStr = c"v24@?0@8@16";
}

/// 60 frames a second at most.
const FRAME: Duration = Duration::from_micros(16_000);

impl Screen {
    pub fn open(sim: &Simulator, sink: Sink) -> Result<Screen> {
        let descriptor = sim.screen()?;
        let state = Arc::new(ScreenState {
            dirty: Mutex::new(Dirty { frame: true, surface: true }),
            changed: Condvar::new(),
            wanted: Mutex::new(Wanted::default()),
            stop: AtomicBool::new(false),
        });
        let uuid = NSUUID::new();
        // The callbacks cross XPC, which refuses a block that does not carry its signature.
        let mark = |surface: bool| {
            let state = state.clone();
            move || {
                let mut d = state.dirty.lock().unwrap();
                d.frame = true;
                d.surface |= surface;
                state.changed.notify_one();
            }
        };
        let (drawn, swapped) = (mark(false), mark(true));
        let damage = RcBlock::with_encoding::<_, _, _, OneObject>(move |_: Object| drawn());
        let surfaces = RcBlock::with_encoding::<_, _, _, TwoObjects>(move |_: Object, _: Object| swapped());
        // SimScreen's own frame callback stays silent for animations; the damage rectangles do not.
        // SAFETY: SimDisplayRenderable's and SimDisplayIOSurfaceRenderable's signatures; the callee copies the blocks.
        unsafe {
            let _: () = msg_send![&*descriptor.0, registerCallbackWithUUID: &*uuid, damageRectanglesCallback: &*damage];
            let _: () = msg_send![&*descriptor.0, registerCallbackWithUUID: &*uuid, ioSurfacesChangeCallback: &*surfaces];
        }
        let uuid = Shared(uuid.into());
        let (pixels, points) = (sim.pixels, sim.points);
        let shared = state.clone();
        let thread = std::thread::Builder::new().name("screen".into()).spawn(move || {
            let (descriptor, uuid) = { (descriptor, uuid) }; // whole, not field by field: Shared is what is Send
            encode_loop(&descriptor, &shared, pixels, points, sink);
            unsafe {
                let _: () = msg_send![&*descriptor.0, unregisterDamageRectanglesCallbackWithUUID: &*uuid.0];
                let _: () = msg_send![&*descriptor.0, unregisterIOSurfacesChangeCallbackWithUUID: &*uuid.0];
            }
        })?;
        Ok(Screen { state, thread: Some(thread) })
    }

    /// Which codecs somebody is watching. Turning one on starts with a key frame.
    pub fn want(&self, codec: Codec, on: bool) {
        let mut w = self.state.wanted.lock().unwrap();
        let slot = match codec {
            Codec::H264 => &mut w.h264,
            Codec::Jpeg => &mut w.jpeg,
        };
        let started = on && !*slot;
        *slot = on;
        w.key |= started;
        drop(w);
        if started {
            self.poke();
        }
    }

    /// Send a key frame now, even if nothing moves: a viewer joined or frames were lost.
    pub fn key_frame(&self) {
        self.state.wanted.lock().unwrap().key = true;
        self.poke();
    }

    fn poke(&self) {
        self.state.dirty.lock().unwrap().frame = true;
        self.state.changed.notify_one();
    }

    /// False once the encoder gave up; the caller opens a new one.
    pub fn alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
        self.state.changed.notify_one();
        if let Some(t) = self.thread.take() {
            t.join().ok();
        }
    }
}

fn encode_loop(descriptor: &Shared, state: &ScreenState, pixels: NSSize, points: (f64, f64), sink: Sink) {
    let mut surface: Option<Shared> = None;
    let mut h264: Option<Encoder> = None;
    let mut jpeg: Option<Encoder> = None;
    while !state.stop.load(Ordering::Relaxed) {
        let refresh = {
            let d = state.dirty.lock().unwrap();
            // The timeout only notices `stop`; an idle screen is not re-encoded.
            let (mut d, _) = state.changed.wait_timeout_while(d, Duration::from_millis(500), |d| !d.frame).unwrap();
            if !d.frame {
                continue;
            }
            d.frame = false;
            std::mem::take(&mut d.surface)
        };
        let started = Instant::now();
        if refresh || surface.is_none() {
            surface = autoreleasepool(|_| {
                let s: Option<Retained<AnyObject>> = unsafe { msg_send![&*descriptor.0, framebufferSurface] };
                s.map(Shared)
            });
        }
        let Some(surface) = &surface else { continue };
        let (want_h264, want_jpeg, key) = {
            let mut w = state.wanted.lock().unwrap();
            (w.h264, w.jpeg, std::mem::take(&mut w.key))
        };
        for (codec, want, slot) in [(Codec::H264, want_h264, &mut h264), (Codec::Jpeg, want_jpeg, &mut jpeg)] {
            if !want {
                *slot = None;
                continue;
            }
            let result = match slot {
                Some(e) => e.encode(Retained::as_ptr(&surface.0).cast(), key),
                None => Encoder::new(codec, (pixels.width, pixels.height), points, sink.clone()).and_then(|e| {
                    let e = slot.insert(e);
                    e.encode(Retained::as_ptr(&surface.0).cast(), true)
                }),
            };
            if let Err(e) = result {
                eprintln!("screen: {e:#}");
                *slot = None;
                // Try again with a fresh encoder, not in a tight loop.
                std::thread::sleep(Duration::from_millis(200));
                state.wanted.lock().unwrap().key = true;
                state.dirty.lock().unwrap().frame = true;
            }
        }
        std::thread::sleep(FRAME.saturating_sub(started.elapsed()));
    }
}
