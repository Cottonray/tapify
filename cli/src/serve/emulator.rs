//! The screen of an Android emulator, read by the Mac it runs on instead of being encoded inside it.
//!
//! An emulator has no video hardware: scrcpy there compresses in software, which costs a frame or
//! two. The emulator can instead write each new frame into a file this process maps (its gRPC call
//! `streamScreenshot`), and the Mac's encoder does the rest. The emulator has to be started with
//! `-grpc <port> -grpc-use-token`; it then listens on this machine only.

use super::link::Codec;
use super::video::{Encoder, Sink};
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// After the last change the picture is sent again a few times: the encoder spends the spare bits on sharpness.
const SETTLE: (usize, Duration) = (4, Duration::from_millis(50));
const BIT_RATE: i32 = 6_000_000;
/// The emulator may draw more often than anybody can see. The first change goes out at once.
const PACE: Duration = Duration::from_millis(8);

/// Where the emulator answers: its gRPC port and token, from the file it leaves for tools like this.
pub fn door(serial: &str) -> Option<(u16, String)> {
    let port = serial.strip_prefix("emulator-")?;
    let running = std::path::Path::new(&std::env::var_os("HOME")?).join("Library/Caches/TemporaryItems/avd/running");
    std::fs::read_dir(running).ok()?.flatten().find_map(|f| {
        let text = std::fs::read_to_string(f.path()).ok()?;
        let value = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(str::trim);
        (value("port.serial")? == port).then_some((value("grpc.port")?.parse().ok()?, value("grpc.token")?.to_string()))
    })
}

/// What the picture has to become: the size the device counts touches in, and how far its content
/// is turned (0..=3, as Android's `Surface.ROTATION_*`). The emulator always gives the panel itself.
pub type Pose = Arc<dyn Fn() -> ((u32, u32), u8) + Send + Sync>;

enum News {
    Frame(u32, u32),
    /// A viewer needs a whole picture.
    Key,
}

pub struct Eye {
    stream: TcpStream,
    news: Sender<News>,
}

impl Eye {
    /// `over` is called when the emulator stops sending, with whether it ever sent.
    pub fn open(door: (u16, String), size: (u32, u32), pose: Pose, sink: Sink, over: impl FnOnce(bool) + Send + 'static) -> Result<Eye> {
        let path = std::env::temp_dir().join(format!("tapify-screen-{}-{}", std::process::id(), door.0));
        std::fs::remove_file(&path).ok();
        // The screen may show anything: nobody else gets to read it.
        let file = File::options().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
        file.set_len(size.0 as u64 * size.1 as u64 * 4)?;
        let mut stream = TcpStream::connect(("127.0.0.1", door.0)).context("the emulator's gRPC port")?;
        stream.set_nodelay(true)?;
        call(&mut stream, "/android.emulation.control.EmulatorController/streamScreenshot", &door.1, &format(&format!("file://{}", path.display())))?;
        let (news, heard) = channel();
        let (mut reader, frames) = (stream.try_clone()?, news.clone());
        std::thread::spawn(move || {
            let mut gone = Some(path);
            let e = replies(&mut reader, |m| {
                if let Some(path) = gone.take() {
                    std::fs::remove_file(path).ok(); // both sides have it open
                }
                let (w, h) = dimensions(m).unwrap_or(size);
                frames.send(News::Frame(w, h)).is_ok()
            });
            let shown = gone.is_none();
            if let Some(path) = gone {
                std::fs::remove_file(path).ok();
            }
            if let Err(e) = e {
                eprintln!("the emulator's screen: {e:#}");
            }
            over(shown);
        });
        std::thread::Builder::new().name("emulator".into()).spawn(move || paint(&file, &heard, &pose, &sink))?;
        Ok(Eye { stream, news })
    }

    pub fn key_frame(&self) {
        self.news.send(News::Key).ok();
    }
}

impl Drop for Eye {
    fn drop(&mut self) {
        self.stream.shutdown(Shutdown::Both).ok(); // the reader ends, and with it the painter
    }
}

fn paint(file: &File, news: &Receiver<News>, pose: &Pose, sink: &Sink) {
    let (mut panel, mut encoder, mut again, mut raw) = ((0, 0), None::<(((u32, u32), u8), Encoder)>, 0, Vec::new());
    let mut sent = Instant::now();
    loop {
        let first = if again > 0 {
            match news.recv_timeout(SETTLE.1) {
                Ok(n) => Some(n),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match news.recv() {
                Ok(n) => Some(n),
                Err(_) => return,
            }
        };
        std::thread::sleep(PACE.saturating_sub(sent.elapsed()));
        sent = Instant::now();
        let (mut key, mut fresh) = (false, false);
        for n in first.into_iter().chain(news.try_iter()) {
            match n {
                News::Frame(w, h) => (panel, fresh) = ((w, h), true),
                News::Key => key = true,
            }
        }
        again = if fresh || key { SETTLE.0 } else { again - 1 };
        if panel.0 == 0 {
            continue;
        }
        let now = pose();
        let mut draw = || -> Result<()> {
            if encoder.as_ref().is_none_or(|(p, _)| *p != now) {
                let ((w, h), _) = now;
                encoder = Some((now, Encoder::sized(Codec::H264, (w as i32 & !1, h as i32 & !1), BIT_RATE, (w as f64, h as f64), sink.clone())?));
                key = true;
            }
            raw.resize((panel.0 * panel.1) as usize, 0u32);
            // SAFETY: any bytes are valid u32s.
            file.read_exact_at(unsafe { std::slice::from_raw_parts_mut(raw.as_mut_ptr().cast(), raw.len() * 4) }, 0)?;
            let ((w, h), turned) = now;
            let (raw, panel) = (&raw, (panel.0 as usize, panel.1 as usize));
            // One that is on its side already needs no turning.
            let turned = if (panel.0 > panel.1) == (w > h) { turned & 2 } else { turned };
            encoder.as_mut().expect("made above").1.draw((w as usize & !1, h as usize & !1), key, |y, row| line(raw, panel, turned, y, row))
        };
        if let Err(e) = draw() {
            eprintln!("the emulator's screen: {e:#}");
            encoder = None;
        }
    }
}

/// Row `y` of the picture as BGRA, out of the panel's RGBA.
fn line(raw: &[u32], (w, h): (usize, usize), turned: u8, y: usize, row: &mut [u32]) {
    let swap = |v: u32| v & 0xff00_ff00 | v >> 16 & 0xff | (v & 0xff) << 16;
    let at = |x: usize, y: usize| if x < w && y < h { swap(raw[y * w + x]) } else { 0xff00_0000 };
    match turned {
        0 if y < h && row.len() <= w => row.iter_mut().zip(&raw[y * w..]).for_each(|(o, v)| *o = swap(*v)),
        0 => row.iter_mut().enumerate().for_each(|(x, o)| *o = at(x, y)),
        1 => row.iter_mut().enumerate().for_each(|(x, o)| *o = at((w - 1).wrapping_sub(y), x)),
        2 => row.iter_mut().enumerate().for_each(|(x, o)| *o = at((w - 1).wrapping_sub(x), (h - 1).wrapping_sub(y))),
        _ => row.iter_mut().enumerate().for_each(|(x, o)| *o = at(y, (h - 1).wrapping_sub(x))),
    }
}

// ── gRPC: one call, over plain HTTP/2 (RFC 9113) ─────────────────────────────

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RESET: u8 = 3;
const SETTINGS: u8 = 4;
const PING: u8 = 6;
const GO_AWAY: u8 = 7;
const WINDOW: u8 = 8;
const END_STREAM: u8 = 1;
const END_HEADERS: u8 = 4;
const ACK: u8 = 1;

fn frame(kind: u8, flags: u8, stream: u32, body: &[u8]) -> Vec<u8> {
    let mut f = (body.len() as u32).to_be_bytes()[1..].to_vec();
    f.extend([kind, flags]);
    f.extend(stream.to_be_bytes());
    f.extend(body);
    f
}

fn call(to: &mut impl Write, path: &str, token: &str, message: &[u8]) -> Result<()> {
    let bearer = format!("Bearer {token}");
    let mut headers = Vec::new();
    for (name, value) in [
        (":method", "POST"), (":scheme", "http"), (":path", path), (":authority", "localhost"),
        ("content-type", "application/grpc"), ("te", "trailers"), ("authorization", &bearer),
    ] {
        headers.push(0); // written out, not to be remembered (RFC 7541)
        for text in [name, value] {
            if text.len() < 127 {
                headers.push(text.len() as u8);
            } else {
                headers.push(127);
                varint(&mut headers, text.len() as u64 - 127);
            }
            headers.extend(text.as_bytes());
        }
    }
    let mut body = vec![0]; // not compressed
    body.extend((message.len() as u32).to_be_bytes());
    body.extend(message);
    to.write_all(&[
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec(),
        frame(SETTINGS, 0, 0, &[]),
        frame(HEADERS, END_HEADERS, 1, &headers),
        frame(DATA, END_STREAM, 1, &body),
    ].concat())?;
    Ok(())
}

/// Hands on each message until the call ends or `to` has enough.
fn replies(stream: &mut (impl Read + Write), mut to: impl FnMut(&[u8]) -> bool) -> Result<()> {
    let mut waiting = Vec::new();
    loop {
        let mut head = [0; 9];
        if stream.read_exact(&mut head).is_err() {
            return Ok(()); // hung up, by us as a rule
        }
        let mut body = vec![0; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
        stream.read_exact(&mut body)?;
        match (head[3], head[4]) {
            (DATA, flags) => {
                if !body.is_empty() {
                    let room = (body.len() as u32).to_be_bytes();
                    stream.write_all(&[frame(WINDOW, 0, 0, &room), frame(WINDOW, 0, 1, &room)].concat())?;
                }
                waiting.extend(body);
                while waiting.len() >= 5 {
                    let end = 5 + u32::from_be_bytes(waiting[1..5].try_into()?) as usize;
                    if waiting.len() < end {
                        break;
                    }
                    if !to(&waiting[5..end]) {
                        return Ok(());
                    }
                    waiting.drain(..end);
                }
                if flags & END_STREAM != 0 {
                    return Ok(());
                }
            }
            (HEADERS, flags) if flags & END_STREAM != 0 => bail!("the emulator refused the call"),
            (RESET | GO_AWAY, _) => bail!("the emulator ended the call"),
            (SETTINGS, flags) if flags & ACK == 0 => stream.write_all(&frame(SETTINGS, ACK, 0, &[]))?,
            (PING, flags) if flags & ACK == 0 => stream.write_all(&frame(PING, ACK, 0, &body))?,
            _ => {}
        }
    }
}

fn varint(to: &mut Vec<u8>, mut n: u64) {
    while n > 127 {
        to.push(n as u8 | 128);
        n >>= 7;
    }
    to.push(n as u8);
}

/// ImageFormat: RGBA in the panel's own size, written to `handle`.
fn format(handle: &str) -> Vec<u8> {
    let mut transport = vec![1 << 3, 1, 2 << 3 | 2]; // channel = MMAP, handle
    varint(&mut transport, handle.len() as u64);
    transport.extend(handle.as_bytes());
    let mut f = vec![1 << 3, 1, 6 << 3 | 2]; // format = RGBA8888, transport
    varint(&mut f, transport.len() as u64);
    f.extend(transport);
    f
}

/// Width and height of an Image: `format` is its field 1, and they are 3 and 4 in there.
fn dimensions(image: &[u8]) -> Option<(u32, u32)> {
    let format = fields(image).find_map(|(n, _, body)| (n == 1).then_some(body))?;
    let number = |want| fields(format).find_map(|(n, v, _)| (n == want).then_some(v as u32)).filter(|v| (1..=8192).contains(v));
    Some((number(3)?, number(4)?))
}

/// The fields of a protobuf message: number, value, bytes. Ends at what it does not understand.
fn fields(mut m: &[u8]) -> impl Iterator<Item = (u64, u64, &[u8])> {
    fn varint(m: &mut &[u8]) -> Option<u64> {
        let mut n = 0;
        for shift in (0..64).step_by(7) {
            let b = *m.split_off_first()?;
            n |= u64::from(b & 127) << shift;
            if b < 128 {
                return Some(n);
            }
        }
        None
    }
    std::iter::from_fn(move || {
        let tag = varint(&mut m)?;
        Some(match tag & 7 {
            0 => (tag >> 3, varint(&mut m)?, &[][..]),
            2 => {
                let len = varint(&mut m)? as usize;
                (tag >> 3, 0, m.split_off(..len)?)
            }
            1 => (tag >> 3, 0, m.split_off(..8)?),
            5 => (tag >> 3, 0, m.split_off(..4)?),
            _ => return None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Wire(std::io::Cursor<Vec<u8>>, Vec<u8>);
    impl Read for Wire {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(b)
        }
    }
    impl Write for Wire {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.1.extend(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_reply_may_arrive_in_pieces() {
        let image = [10, 6, 24, 0xd0, 5, 32, 0xc0, 12, 40, 7]; // format { width 720, height 1600 }, seq 7
        let mut body = vec![0, 0, 0, 0, image.len() as u8];
        body.extend(image);
        let sent = [frame(SETTINGS, 0, 0, &[]), frame(DATA, 0, 1, &body[..8]), frame(PING, 0, 0, &[1; 8]), frame(DATA, 0, 1, &body[8..])].concat();
        let (mut wire, mut got) = (Wire(std::io::Cursor::new(sent), Vec::new()), Vec::new());
        replies(&mut wire, |m| {
            got.push(dimensions(m));
            true
        }).unwrap();
        assert_eq!(got, [Some((720, 1600))]);
        assert!(wire.1.starts_with(&frame(SETTINGS, ACK, 0, &[])));
        assert!(wire.1.windows(17).any(|w| w == frame(PING, ACK, 0, &[1; 8])));
        let refused = frame(HEADERS, END_HEADERS | END_STREAM, 1, &[]);
        assert!(replies(&mut Wire(std::io::Cursor::new(refused), Vec::new()), |_| true).is_err());
    }

    #[test]
    fn a_turned_panel_becomes_upright() {
        let panel = [1, 2, 3, 4, 5, 6]; // 2 wide, 3 high
        let turn = |turned, w: usize, h| -> Vec<u32> {
            (0..h).flat_map(|y| {
                let mut row = vec![0; w];
                line(&panel, (2, 3), turned, y, &mut row);
                row.into_iter().map(|v| v >> 16)
            }).collect()
        };
        assert_eq!(turn(0, 2, 3), [1, 2, 3, 4, 5, 6]);
        assert_eq!(turn(1, 3, 2), [2, 4, 6, 1, 3, 5]);
        assert_eq!(turn(2, 2, 3), [6, 5, 4, 3, 2, 1]);
        assert_eq!(turn(3, 3, 2), [5, 3, 1, 6, 4, 2]);
    }
}
