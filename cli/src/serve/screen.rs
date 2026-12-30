//! The whole screen of a Windows PC, for owners who lend that and not only apps: H.264 or JPEG
//! out, mouse and keys in.
//!
//! Unlike `--desktop` this moves the real pointer and types into whatever is in front, because
//! that is what sitting at the PC means. Only the main display is shown.

use super::answer;
use super::direct::{Direct, Peer, Said, Way};
use super::link::{Codec, Link, Packet};
use crate::desktop::keys;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::mem::ManuallyDrop;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, Interface, PWSTR};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream, PROPBAG2};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, STREAM_SEEK_CUR};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::StationsAndDesktops::{CloseDesktop, OpenInputDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SM_SWAPBUTTON};

const FPS: u32 = 30;
/// After an input the answer on the screen is looked for this often, for this long.
const EAGER: (Duration, Duration) = (Duration::from_millis(8), Duration::from_millis(300));
/// Pictures are much bigger than video for the same screen.
const PICTURE: Duration = Duration::from_millis(150);
/// The most that is sent. A larger screen is shrunk, and positions are counted in what was sent.
const MOST: (i32, i32) = (1920, 1200);
/// The first frame after a change is coarse. The same picture again lets the encoder finish it.
const SETTLE: u32 = 8;

/// Nobody can look at a locked screen or at one whose remote session was left, not even its user.
pub fn visible() -> bool {
    // SAFETY: the handle is closed right away.
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0)) {
            Ok(d) => {
                let _ = CloseDesktop(d);
                full_size().0 > 0
            }
            Err(_) => false,
        }
    }
}

fn full_size() -> (i32, i32) {
    // SAFETY: no arguments that could be wrong.
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

/// The size to send: at most `MOST`, in even numbers, which H.264 needs.
fn sent_size((w, h): (i32, i32)) -> (i32, i32) {
    let scale = (MOST.0 as f64 / w as f64).min(MOST.1 as f64 / h as f64).min(1.0);
    let even = |v: i32| ((v as f64 * scale) as i32 & !1).max(2);
    (even(w), even(h))
}

#[derive(Default)]
struct Wanted {
    h264: bool,
    jpeg: bool,
    /// Somebody cannot draw anything until a whole picture comes.
    key: bool,
    /// When something was last pressed or moved.
    touched: Option<Instant>,
}

struct Job {
    id: String,
    /// Null asks for the size.
    body: Value,
    /// The browser that asked, when it did not go through the master.
    from: Option<Arc<Peer>>,
}

/// Instead of an action: let go of the button, if one is held.
const RELEASE: &str = "release";

pub struct Screen {
    wanted: Mutex<Wanted>,
    woken: Condvar,
    input: Sender<Job>,
    direct: OnceLock<Arc<Direct>>,
}

pub struct Inputs(Receiver<Job>);

impl Screen {
    pub fn new(way: Way) -> (Arc<Screen>, Inputs) {
        // SAFETY: fails when it was set before, which is as good.
        let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let (input, inputs) = channel();
        let screen = Arc::new(Screen { wanted: Mutex::default(), woken: Condvar::new(), input, direct: OnceLock::new() });
        let s = screen.clone();
        let heard = move |peer: &Arc<Peer>, said: Said| match said {
            Said::Action(id, body) => drop(s.input.send(Job { id, body, from: Some(peer.clone()) })),
            Said::KeyFrame | Said::Watch => s.key_frame(),
            // It may have left with a button held.
            Said::Gone => drop(s.input.send(Job { id: String::new(), body: json!(RELEASE), from: Some(peer.clone()) })),
        };
        screen.direct.set(Direct::new(way, Box::new(heard))).ok();
        (screen, Inputs(inputs))
    }

    pub fn watch(&self, h264: bool, jpeg: bool) {
        let mut w = self.wanted.lock().unwrap();
        *w = Wanted { h264, jpeg, key: true, touched: w.touched };
        self.woken.notify_all();
    }

    pub fn key_frame(&self) {
        self.wanted.lock().unwrap().key = true;
        self.woken.notify_all();
    }

    fn touched(&self) {
        self.wanted.lock().unwrap().touched = Some(Instant::now());
        self.woken.notify_all();
    }

    fn direct(&self) -> &Arc<Direct> {
        self.direct.get().expect("set in new")
    }

    pub fn connect(&self, link: &Arc<Link>, id: &str, body: &Value) {
        self.direct().ask(link, id, 0, body);
    }

    pub fn ask(&self, id: &str, body: Value) {
        self.input.send(Job { id: id.into(), body, from: None }).ok();
    }

    /// The master started over: nobody is watching or holding anything.
    pub fn reset(&self) {
        self.watch(false, false);
        self.direct().close_all(); // the new master does not know them
        self.ask("", json!(RELEASE));
    }

    pub fn start(self: &Arc<Screen>, inputs: Inputs, link: &Arc<Link>, device: usize) {
        let (screen, l) = (self.clone(), link.clone());
        std::thread::spawn(move || {
            // SAFETY: this thread keeps its apartment until it ends.
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            loop {
                if let Err(e) = screen.show(&l, device) {
                    eprintln!("screen: {e:#}");
                }
                // Locked, left, or changing its size.
                std::thread::sleep(Duration::from_secs(1));
                while !visible() {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
        let (screen, l) = (self.clone(), link.clone());
        std::thread::spawn(move || take(&screen, &l, &inputs.0));
    }

    /// Sends the screen for as long as somebody watches and nothing goes wrong.
    fn show(&self, link: &Link, device: usize) -> Result<()> {
        let mut shown: Option<Shown> = None;
        let mut pictured = Instant::now() - PICTURE;
        loop {
            let begun = Instant::now();
            let (linked, near, jpeg, key) = loop {
                let near = self.direct().watched(0);
                let mut w = self.wanted.lock().unwrap();
                if w.h264 || w.jpeg || near {
                    break (w.h264, near, w.jpeg, std::mem::take(&mut w.key));
                }
                shown = None;
                // A browser that connects by itself is not waited for under this lock.
                drop(self.woken.wait_timeout(w, Duration::from_millis(500)).unwrap());
            };
            let h264 = linked || near;
            let full = full_size();
            let s = match &mut shown {
                Some(s) if s.canvas.full == full => s,
                _ => shown.insert(Shown { canvas: Canvas::new(full)?, encoder: None, left: 0, picture: true }),
            };
            if s.canvas.grab()? {
                (s.left, s.picture) = (SETTLE, true);
            }
            if h264 && (key || s.left > 0 || s.encoder.is_none()) {
                s.left = s.left.saturating_sub(1);
                let fresh = s.encoder.is_none();
                let e = match &mut s.encoder {
                    Some(e) => e,
                    none => none.insert(Encoder::new(s.canvas.size)?),
                };
                for p in e.encode(&s.canvas.last, key || fresh)? {
                    self.direct().video(0, &p);
                    if linked {
                        link.video(device, &p);
                    }
                }
            } else if !h264 {
                s.encoder = None;
            }
            if jpeg && (key || s.picture && pictured.elapsed() >= PICTURE) {
                (s.picture, pictured) = (false, Instant::now());
                link.video(device, &Packet { codec: Codec::Jpeg, key: true, data: jpeg_of(&s.canvas.last, s.canvas.size)? });
            }
            let w = self.wanted.lock().unwrap();
            let eager = |w: &Wanted| w.touched.is_some_and(|t| t.elapsed() < EAGER.1);
            let rest = |every: Duration| every.saturating_sub(begun.elapsed()).max(Duration::from_millis(1));
            if eager(&w) {
                drop(w);
                std::thread::sleep(rest(EAGER.0));
            } else {
                drop(self.woken.wait_timeout_while(w, rest(Duration::from_secs(1) / FPS), |w| !w.key && !eager(w)).unwrap());
            }
        }
    }
}

struct Shown {
    canvas: Canvas,
    encoder: Option<Encoder>,
    /// How often the encoder still gets the same picture.
    left: u32,
    /// A change that was not sent as JPEG yet.
    picture: bool,
}

/// A bitmap the screen is copied to.
struct Canvas {
    full: (i32, i32),
    size: (i32, i32),
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    pixels: *const u32,
    last: Vec<u32>,
}

impl Canvas {
    fn new(full: (i32, i32)) -> Result<Canvas> {
        if full.0 <= 0 || full.1 <= 0 {
            bail!("there is no display");
        }
        let size = sent_size(full);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: size.0, biHeight: -size.1, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        // SAFETY: the section is 32 bits a pixel, `size` pixels, and lives as long as the Canvas.
        unsafe {
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, bitmap.into());
            SetStretchBltMode(dc, HALFTONE);
            Ok(Canvas { full, size, dc, bitmap, old, pixels: pixels.cast(), last: Vec::new() })
        }
    }

    /// Copies the screen. Says whether it is another picture than before.
    fn grab(&mut self) -> Result<bool> {
        // SAFETY: GDI has finished with the bitmap after GdiFlush.
        let now = unsafe {
            let screen = GetDC(None);
            let ((w, h), (fw, fh)) = (self.size, self.full);
            let done = if (w, h) == (fw & !1, fh & !1) {
                BitBlt(self.dc, 0, 0, w, h, Some(screen), 0, 0, SRCCOPY)
            } else {
                StretchBlt(self.dc, 0, 0, w, h, Some(screen), 0, 0, fw, fh, SRCCOPY).ok()
            };
            ReleaseDC(None, screen);
            done?;
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.pixels, (w * h) as usize)
        };
        if self.last == now {
            return Ok(false);
        }
        self.last.clear();
        self.last.extend_from_slice(now);
        Ok(true)
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: made in `new` and used nowhere else.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// The H.264 encoder that comes with Windows.
struct Encoder {
    size: (i32, i32),
    mft: IMFTransform,
    api: ICodecAPI,
    /// What the encoder wants to be given for its output.
    room: u32,
    started: Instant,
}

impl Encoder {
    fn new(size: (i32, i32)) -> Result<Encoder> {
        let pair = |a: u32, b: u32| (a as u64) << 32 | b as u64;
        // SAFETY: plain COM calls on objects made here.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| anyhow!("this Windows has no H.264 encoder ({e})"))?;
            let api: ICodecAPI = mft.cast()?;
            // Every frame comes out at once, and none waits for a later one.
            api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true))?;
            let typed = |format| -> windows::core::Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, format)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, pair(size.0 as u32, size.1 as u32))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pair(FPS, 1))?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                Ok(t)
            };
            let out = typed(&MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, 4_000_000)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            mft.SetOutputType(0, &out, 0)?;
            mft.SetInputType(0, &typed(&MFVideoFormat_NV12)?, 0)?;
            // Key frames come when a viewer needs one; this is only a backstop.
            api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(FPS * 30)).ok();
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let room = mft.GetOutputStreamInfo(0)?.cbSize;
            Ok(Encoder { size, mft, api, room, started: Instant::now() })
        }
    }

    fn encode(&mut self, pixels: &[u32], key: bool) -> Result<Vec<Packet>> {
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        let length = w * h * 3 / 2;
        let mut out = Vec::new();
        // SAFETY: the buffer is locked while it is written and holds `length` bytes.
        unsafe {
            if key {
                self.api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            let buffer = MFCreateMemoryBuffer(length as u32)?;
            let mut at = std::ptr::null_mut();
            buffer.Lock(&mut at, None, None)?;
            nv12(pixels, w, std::slice::from_raw_parts_mut(at, length));
            buffer.Unlock()?;
            buffer.SetCurrentLength(length as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.started.elapsed().as_nanos() as i64 / 100)?;
            sample.SetSampleDuration(10_000_000 / FPS as i64)?;
            self.mft.ProcessInput(0, &sample, 0)?;
            loop {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.room)?)?;
                let mut slot = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(sample.clone())), ..Default::default() }];
                let got = self.mft.ProcessOutput(0, &mut slot, &mut 0);
                ManuallyDrop::drop(&mut slot[0].pSample);
                ManuallyDrop::drop(&mut slot[0].pEvents);
                match got {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(out),
                    other => other?,
                }
                let buffer = sample.ConvertToContiguousBuffer()?;
                let (mut at, mut length) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut at, None, Some(&mut length))?;
                out.extend(packets(std::slice::from_raw_parts(at, length as usize), self.size));
                buffer.Unlock()?;
            }
        }
    }
}

/// Limited-range BT.709, chroma averaged over 2 x 2 pixels. Width and height are even.
fn nv12(pixels: &[u32], w: usize, out: &mut [u8]) {
    let (luma, chroma) = out.split_at_mut(pixels.len());
    let rgb = |p: u32| [(p >> 16 & 255) as i32, (p >> 8 & 255) as i32, (p & 255) as i32];
    for (y, &p) in luma.iter_mut().zip(pixels) {
        let [r, g, b] = rgb(p);
        *y = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)) as u8;
    }
    for (row, two) in chroma.chunks_exact_mut(w).zip(pixels.chunks_exact(w * 2)) {
        let (a, b) = two.split_at(w);
        for ((uv, a), b) in row.chunks_exact_mut(2).zip(a.chunks_exact(2)).zip(b.chunks_exact(2)) {
            let sum = [a[0], a[1], b[0], b[1]].map(rgb).into_iter().fold([0; 3], |s, p| [s[0] + p[0], s[1] + p[1], s[2] + p[2]]);
            let [r, g, b] = sum;
            uv[0] = (128 + ((-26 * r - 86 * g + 112 * b + 512) >> 10)) as u8;
            uv[1] = (128 + ((112 * r - 102 * g - 10 * b + 512) >> 10)) as u8;
        }
    }
}

/// One encoded frame as the packets the browser player takes: `'H'`, flags, Annex-B data. A key
/// frame is preceded by the size of the screen and by what the decoder has to be set up with.
fn packets(data: &[u8], size: (i32, i32)) -> Vec<Packet> {
    let (mut setup, mut frame, mut key) = (vec![b'H', 1], vec![b'H', 0], false);
    for unit in units(data) {
        let to = match unit[0] & 31 {
            7 | 8 => &mut setup,
            9 => continue, // only says that a frame begins
            kind => {
                key |= kind == 5;
                &mut frame
            }
        };
        to.extend([0, 0, 0, 1]);
        to.extend(unit);
    }
    let packet = |key, data| Packet { codec: Codec::H264, key, data };
    let mut out = Vec::new();
    if key {
        frame[1] = 2;
        out.push(packet(true, [&[b'H', 4][..], &size.0.to_be_bytes(), &size.1.to_be_bytes()].concat()));
        out.push(packet(false, setup));
    }
    if frame.len() > 2 {
        out.push(packet(false, frame));
    }
    out
}

/// The NAL units between the start codes, without the zeros around them.
fn units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<usize> = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends = starts.iter().skip(1).map(|s| s - 3).chain([data.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(&from, to)| {
            let unit = &data[from..to];
            &unit[..unit.iter().rposition(|b| *b != 0).map_or(0, |n| n + 1)]
        })
        .filter(|u| !u.is_empty())
        .collect()
}

/// For browsers that cannot decode video.
fn jpeg_of(pixels: &[u32], (w, h): (i32, i32)) -> Result<Vec<u8>> {
    let bgr: Vec<u8> = pixels.iter().flat_map(|p| [*p as u8, (p >> 8) as u8, (p >> 16) as u8]).collect();
    // SAFETY: plain COM calls; the memory behind the stream is read while locked.
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let (mut frame, mut options) = (None, None);
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let (frame, options) = (frame.ok_or_else(|| anyhow!("no JPEG frame"))?, options.ok_or_else(|| anyhow!("no JPEG options"))?);
        let quality = PROPBAG2 { pstrName: PWSTR(w!("ImageQuality").as_ptr().cast_mut()), ..Default::default() };
        options.Write(1, &quality, &VARIANT::from(0.6f32))?;
        frame.Initialize(&options)?;
        frame.SetSize(w as u32, h as u32)?;
        frame.SetPixelFormat(&mut GUID_WICPixelFormat24bppBGR.clone())?;
        frame.WritePixels(h as u32, w as u32 * 3, &bgr)?;
        frame.Commit()?;
        encoder.Commit()?;
        let mut length = 0;
        stream.Seek(0, STREAM_SEEK_CUR, Some(&mut length))?;
        let memory = GetHGlobalFromStream(&stream)?;
        let data = std::slice::from_raw_parts(GlobalLock(memory).cast::<u8>(), length as usize).to_vec();
        let _ = GlobalUnlock(memory);
        Ok(data)
    }
}

/// Does what the master asks, one after the other.
fn take(screen: &Screen, link: &Link, jobs: &Receiver<Job>) {
    let mut hands = Hands::default();
    let mut through_master = true;
    loop {
        match jobs.recv_timeout(Duration::from_millis(250)) {
            Ok(job) => {
                through_master = job.from.is_none();
                let result = if job.body == RELEASE { hands.release() } else { hands.perform(&job.body) };
                screen.touched();
                match &job.from {
                    _ if job.id.is_empty() => {}
                    Some(peer) => peer.reply(&job.id, &result),
                    None => answer(link, &job.id, result),
                }
            }
            // The link is down with a button held. Nobody is holding it any more.
            Err(RecvTimeoutError::Timeout) => {
                if through_master && hands.held.is_some() && link.silence() > Duration::from_secs(1) {
                    hands.release().ok();
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    fn named(v: &Value) -> Result<Button> {
        Ok(match v.as_str().unwrap_or("left") {
            "left" => Button::Left,
            "right" => Button::Right,
            "middle" => Button::Middle,
            other => bail!("no mouse button {other}"),
        })
    }

    fn flags(self, down: bool) -> MOUSE_EVENT_FLAGS {
        // Windows swaps injected buttons too when its user is left-handed.
        let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
        match (self, swapped, down) {
            (Button::Left, false, true) | (Button::Right, true, true) => MOUSEEVENTF_LEFTDOWN,
            (Button::Left, false, false) | (Button::Right, true, false) => MOUSEEVENTF_LEFTUP,
            (Button::Left, true, true) | (Button::Right, false, true) => MOUSEEVENTF_RIGHTDOWN,
            (Button::Left, true, false) | (Button::Right, false, false) => MOUSEEVENTF_RIGHTUP,
            (Button::Middle, _, true) => MOUSEEVENTF_MIDDLEDOWN,
            (Button::Middle, _, false) => MOUSEEVENTF_MIDDLEUP,
        }
    }
}

#[derive(Default)]
struct Hands {
    held: Option<Button>,
}

impl Hands {
    fn perform(&mut self, action: &Value) -> Result<Value> {
        if !visible() {
            bail!("the screen is locked, or its remote session was left");
        }
        if action.is_null() {
            let (w, h) = sent_size(full_size());
            return Ok(json!({"width": w, "height": h}));
        }
        let button = Button::named(&action["button"])?;
        match action["type"].as_str().unwrap_or_default() {
            "touch" => {
                let at = place(action)?;
                match action["phase"].as_str().unwrap_or_default() {
                    "down" => {
                        self.release()?;
                        send(&[at, mouse(button.flags(true), 0)])?;
                        self.held = Some(button);
                    }
                    "move" => send(&[at])?,
                    "up" => {
                        send(&[at])?;
                        self.release()?;
                    }
                    "cancel" => drop(self.release()?),
                    other => bail!("unknown phase {other}"),
                }
            }
            "tap" => {
                self.release()?;
                send(&[place(action)?, mouse(button.flags(true), 0), mouse(button.flags(false), 0)])?;
            }
            "wheel" => {
                let turn = |k: &str| (action[k].as_f64().unwrap_or(0.0) * 1.2).clamp(-2400.0, 2400.0) as i32;
                let mut inputs = vec![place(action)?];
                // One notch is 120 and scrolls about 100 px. Up is positive for Windows.
                inputs.extend(Some(-turn("dy")).filter(|t| *t != 0).map(|t| mouse(MOUSEEVENTF_WHEEL, t)));
                inputs.extend(Some(turn("dx")).filter(|t| *t != 0).map(|t| mouse(MOUSEEVENTF_HWHEEL, t)));
                send(&inputs)?;
            }
            "press" => {
                let k = keys::parse(action["keys"].as_str().unwrap_or_default())?;
                let mods = [(k.control, VK_LCONTROL), (k.shift, VK_LSHIFT), (k.alt, VK_LMENU), (k.meta, VK_LWIN)];
                let mut codes: Vec<u16> = mods.iter().filter(|(on, _)| *on).map(|(_, v)| v.0).collect();
                codes.push(k.code);
                let down = codes.iter().map(|c| key(*c, true));
                send(&down.chain(codes.iter().rev().map(|c| key(*c, false))).collect::<Vec<_>>())?;
            }
            // Characters, not keys: Hangul arrives whatever the input method is set to.
            "text" => {
                let text = action["text"].as_str().unwrap_or_default();
                send(&text.encode_utf16().flat_map(|u| [character(u, true), character(u, false)]).collect::<Vec<_>>())?;
            }
            other => bail!("unknown action {other}"),
        }
        Ok(json!({}))
    }

    fn release(&mut self) -> Result<Value> {
        if let Some(b) = self.held.take() {
            send(&[mouse(b.flags(false), 0)])?;
        }
        Ok(json!({}))
    }
}

/// Moving the pointer to a point of what was sent.
fn place(action: &Value) -> Result<INPUT> {
    let (w, h) = sent_size(full_size());
    let n = |k: &str| action[k].as_f64().ok_or_else(|| anyhow!("{k} is missing"));
    let (x, y) = (share(n("x")?, w), share(n("y")?, h));
    let mi = MOUSEINPUT { dx: x, dy: y, dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, ..Default::default() };
    Ok(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } })
}

/// Windows wants the main display to be 65536 wide. The middle of the pixel survives its rounding.
fn share(at: f64, size: i32) -> i32 {
    ((at + 0.5).clamp(0.0, size as f64) * 65536.0 / size as f64) as i32
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, mouseData: data as u32, ..Default::default() } } }
}

fn key(code: u16, down: bool) -> INPUT {
    let mut flags = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    if matches!(code, 0x21..=0x28 | 0x2d | 0x2e | 0x5b) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let scan = unsafe { MapVirtualKeyW(code as u32, MAPVK_VK_TO_VSC) } as u16;
    keyboard(KEYBDINPUT { wVk: VIRTUAL_KEY(code), wScan: scan, dwFlags: flags, ..Default::default() })
}

fn character(unit: u16, down: bool) -> INPUT {
    let up = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    keyboard(KEYBDINPUT { wScan: unit, dwFlags: KEYEVENTF_UNICODE | up, ..Default::default() })
}

fn keyboard(ki: KEYBDINPUT) -> INPUT {
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }
}

fn send(inputs: &[INPUT]) -> Result<()> {
    // SAFETY: well-formed INPUTs.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        bail!("Windows did not take the input");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_screen_is_shrunk_to_even_numbers() {
        assert_eq!(sent_size((1600, 900)), (1600, 900));
        assert_eq!(sent_size((1367, 767)), (1366, 766));
        assert_eq!(sent_size((3840, 2160)), (1920, 1080));
        assert_eq!(sent_size((1200, 1920)), (750, 1200));
    }

    #[test]
    fn a_position_comes_back_as_the_same_pixel() {
        for size in [1366, 1600, 1920, 3840] {
            for at in [0, 1, size / 3, size - 2, size - 1] {
                assert_eq!(share(at as f64, size) as i64 * size as i64 / 65536, at as i64, "{at} of {size}");
            }
        }
    }

    #[test]
    fn a_key_frame_brings_its_setup() {
        let data = [0, 0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4, 5];
        let p = packets(&data, (1600, 900));
        assert_eq!(p.iter().map(|p| p.key).collect::<Vec<_>>(), [true, false, false]);
        assert_eq!(p[0].data, [b'H', 4, 0, 0, 6, 64, 0, 0, 3, 132]);
        assert_eq!(p[1].data, [b'H', 1, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3]);
        assert_eq!(p[2].data, [b'H', 2, 0, 0, 0, 1, 0x65, 4, 5]);
        let p = packets(&[0, 0, 0, 1, 0x41, 7], (2, 2));
        assert_eq!(p.iter().map(|p| p.data.clone()).collect::<Vec<_>>(), [vec![b'H', 0, 0, 0, 0, 1, 0x41, 7]]);
    }

    #[test]
    fn black_and_white_stay_what_they_are() {
        let mut out = [0; 6];
        nv12(&[0xffffff; 4], 2, &mut out);
        assert_eq!(out, [235, 235, 235, 235, 128, 128]);
        nv12(&[0; 4], 2, &mut out);
        assert_eq!(out, [16, 16, 16, 16, 128, 128]);
        nv12(&[0xff0000; 4], 2, &mut out);
        assert_eq!(out, [63, 63, 63, 63, 102, 240]);
    }

    /// The real encoder: each frame comes out at once, the first as a key frame.
    #[test]
    fn frames_come_out_at_once() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut e = Encoder::new((640, 360)).unwrap();
        let picture = |n: u32| (0..640 * 360).map(|i| (i * n) ^ 0x336699).collect::<Vec<u32>>();
        let kinds = |p: Vec<Packet>| p.iter().map(|p| p.data[1]).collect::<Vec<_>>();
        assert_eq!(kinds(e.encode(&picture(1), true).unwrap()), [4, 1, 2]);
        assert_eq!(kinds(e.encode(&picture(2), false).unwrap()), [0]);
        assert_eq!(kinds(e.encode(&picture(3), true).unwrap()), [4, 1, 2]);
        let j = jpeg_of(&picture(1), (640, 360)).unwrap();
        assert!(j.starts_with(&[0xff, 0xd8]) && j.ends_with(&[0xff, 0xd9]));
    }
}
