//! The link to the master: one session carried by several WebSockets ("lanes") at once.
//!
//! Commands and answers are numbered, go out on every lane, and stay queued until the master
//! acknowledged them; whoever receives a number twice ignores it. So a lane that dies costs
//! nothing, and when all of them die the session goes on where it was as soon as one is back.
//! A tap is never lost and never tapped twice. Video is not queued: it takes one healthy lane, and
//! what does not fit is dropped and replaced by a key frame.

use super::video::{Codec, Packet};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const LANES: usize = 2;
const HEARTBEAT: Duration = Duration::from_millis(500);
/// A lane this quiet is dead, whatever TCP thinks.
const DEAD: Duration = Duration::from_secs(3);
/// Video moves to another lane sooner than that.
const STALLED: Duration = Duration::from_millis(1500);
const CONNECT: Duration = Duration::from_secs(5);
/// Unsent video on a lane. More would only be old pictures arriving late.
const VIDEO_BACKLOG: usize = 256 * 1024;

pub enum Event {
    Message(Value),
    /// The master started over and knows nothing: forget what it had asked for.
    Reset,
    /// Frames were lost; a new picture is needed now.
    KeyFrame,
}

#[derive(Default)]
struct Lane {
    queue: VecDeque<(Message, usize)>,
    video: usize,
    heard: Option<Instant>,
    wake: Option<UnixStream>,
}

impl Lane {
    fn push(&mut self, message: Message, video: usize) {
        self.queue.push_back((message, video));
        self.video += video;
        if let Some(w) = &mut self.wake {
            w.write_all(&[1]).ok(); // full means it is awake already
        }
    }
}

struct State {
    epoch: String,
    sent: u64,
    received: u64,
    outbox: VecDeque<(u64, String)>,
    lanes: [Lane; LANES],
    video_lane: usize,
    /// Per device: H.264 is useless until the next key frame.
    gated: Vec<bool>,
    refresh: bool,
    heard: Instant,
    devices: Value,
}

impl State {
    fn queue(&mut self, message: &Value) {
        self.sent += 1;
        let text = json!({"s": self.sent, "m": message}).to_string();
        for lane in self.lanes.iter_mut().filter(|l| l.wake.is_some()) {
            lane.push(Message::text(text.clone()), 0);
        }
        self.outbox.push_back((self.sent, text));
    }

    fn acknowledged(&mut self, up_to: u64) {
        while self.outbox.front().is_some_and(|(seq, _)| *seq <= up_to) {
            self.outbox.pop_front();
        }
    }

    /// Whether message `seq` is new. An error is a hole: the lane has to start over.
    fn accept(&mut self, seq: u64) -> Result<bool> {
        if seq > self.received + 1 {
            bail!("message {} never came", self.received + 1);
        }
        let new = seq == self.received + 1;
        self.received = self.received.max(seq);
        Ok(new)
    }

    /// Adopt the master's session. True when it is not the one we were in.
    fn join(&mut self, epoch: &str, received: u64) -> bool {
        let reset = self.epoch != epoch;
        if reset {
            self.epoch = epoch.to_string();
            (self.sent, self.received) = (0, 0);
            self.outbox.clear();
            let devices = json!({"devices": self.devices});
            self.queue(&devices);
        }
        self.acknowledged(received);
        reset
    }

    fn video(&mut self, device: usize, packet: &Packet) {
        let now = Instant::now();
        let healthy = |l: &Lane| l.wake.is_some() && l.heard.is_some_and(|h| now - h < STALLED);
        if !healthy(&self.lanes[self.video_lane]) {
            if let Some(other) = self.lanes.iter().position(healthy) {
                self.video_lane = other;
                self.gated.fill(true);
                self.refresh = true;
            }
        }
        let h264 = packet.codec == Codec::H264;
        let lane = &mut self.lanes[self.video_lane];
        if !healthy(lane) || lane.video > VIDEO_BACKLOG {
            self.gated[device] |= h264;
            self.refresh = true;
            return;
        }
        if h264 && self.gated[device] && !packet.key {
            return;
        }
        if h264 {
            self.gated[device] = false;
        }
        let mut data = Vec::with_capacity(packet.data.len() + 1);
        data.push(device as u8);
        data.extend_from_slice(&packet.data);
        let size = data.len();
        lane.push(Message::binary(data), size);
    }
}

pub struct Link {
    id: String,
    token: String,
    url: String,
    session: String,
    state: Mutex<State>,
    /// Held while a message is checked and handed over, so two lanes cannot swap the order.
    deliver: Mutex<Box<dyn FnMut(Event) + Send>>,
}

enum End {
    /// Try again, at once if the lane had been working.
    Lost(anyhow::Error),
    Refused(u16),
}

impl<E: Into<anyhow::Error>> From<E> for End {
    fn from(e: E) -> End {
        End::Lost(e.into())
    }
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

impl Link {
    pub fn new(id: String, token: String, master: &str, devices: Value, handler: Box<dyn FnMut(Event) + Send>) -> Result<Arc<Link>> {
        let base = master.trim_end_matches('/');
        let url = match base.split_once("://") {
            Some(("https", rest)) => format!("wss://{rest}"),
            Some(("http", rest)) => format!("ws://{rest}"),
            _ => bail!("master must be an http(s) address, not {master}"),
        };
        Ok(Arc::new(Link {
            id,
            token,
            url: format!("{url}/aiqa/studio/agent"),
            session: objc2_foundation::NSUUID::new().UUIDString().to_string(),
            state: Mutex::new(State {
                epoch: String::new(),
                sent: 0,
                received: 0,
                outbox: VecDeque::new(),
                lanes: Default::default(),
                video_lane: 0,
                gated: vec![true; devices.as_array().map_or(0, Vec::len)],
                refresh: false,
                heard: Instant::now(),
                devices,
            }),
            deliver: Mutex::new(handler),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Send for certain: now, or as soon as there is a lane.
    pub fn send(&self, message: &Value) {
        let mut s = self.state();
        if !s.epoch.is_empty() {
            s.queue(message);
        }
    }

    pub fn devices(&self, devices: Value) {
        let mut s = self.state();
        if s.devices != devices {
            s.devices = devices.clone();
            if !s.epoch.is_empty() {
                s.queue(&json!({"devices": devices}));
            }
        }
    }

    pub fn video(&self, device: usize, packet: &Packet) {
        self.state().video(device, packet);
    }

    /// How long nothing has come from the master.
    pub fn silence(&self) -> Duration {
        self.state().heard.elapsed()
    }

    /// Runs the lanes. Returns when another agent took this one's place.
    pub fn run(self: &Arc<Link>) -> Result<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        for index in 0..LANES {
            let (link, tx) = (self.clone(), tx.clone());
            std::thread::Builder::new().name(format!("lane {index}")).spawn(move || {
                let mut wait = Duration::ZERO;
                loop {
                    std::thread::sleep(wait);
                    let started = Instant::now();
                    let end = link.lane(index);
                    {
                        let mut s = link.state();
                        s.lanes[index] = Lane::default();
                    }
                    if started.elapsed() > Duration::from_secs(5) {
                        wait = Duration::ZERO;
                    }
                    wait = (wait * 2).clamp(Duration::from_millis(200), Duration::from_secs(1));
                    match end {
                        End::Lost(e) => eprintln!("lane {index}: {e:#}"),
                        End::Refused(4409) => {
                            tx.send(()).ok();
                            return;
                        }
                        End::Refused(code) => {
                            eprintln!("lane {index}: the master refused this agent ({code}); check id and token");
                            wait = Duration::from_secs(10);
                        }
                    }
                }
            })?;
        }
        rx.recv()?;
        bail!("another agent with id {} is connected; this one stops", self.id)
    }

    fn lane(&self, index: usize) -> End {
        match self.connect().and_then(|ws| self.carry(index, ws)) {
            Ok(never) => never,
            Err(end) => end,
        }
    }

    fn connect(&self) -> Result<Socket, End> {
        let uri: tungstenite::http::Uri = self.url.parse()?;
        let host = uri.host().unwrap_or_default().trim_matches(['[', ']']);
        let port = uri.port_u16().unwrap_or(if self.url.starts_with("wss") { 443 } else { 80 });
        let mut failed = anyhow!("{host} has no address");
        for address in (host, port).to_socket_addrs().with_context(|| host.to_string())? {
            let tcp = match TcpStream::connect_timeout(&address, CONNECT) {
                Ok(t) => t,
                Err(e) => {
                    failed = anyhow!("{address}: {e}");
                    continue;
                }
            };
            tcp.set_nodelay(true)?;
            tcp.set_read_timeout(Some(CONNECT))?;
            tcp.set_write_timeout(Some(CONNECT))?;
            // Congestion has to show here, where frames can still be dropped, not in the kernel.
            let size: libc::c_int = 128 * 1024;
            // SAFETY: a c_int option on a socket we own.
            unsafe { libc::setsockopt(tcp.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, (&raw const size).cast(), 4) };
            // No write buffer: tungstenite would hold small messages back until a flush.
            let config = WebSocketConfig::default().write_buffer_size(0);
            let (ws, _) = tungstenite::client_tls_with_config(self.url.as_str(), tcp, Some(config), None)
                .map_err(|e| anyhow!("handshake: {e}"))?;
            return Ok(ws);
        }
        Err(End::Lost(failed))
    }

    /// Greet, then pump both ways until the lane fails.
    fn carry(&self, index: usize, mut ws: Socket) -> Result<End, End> {
        let hello = {
            let s = self.state();
            json!({"agentId": self.id, "token": self.token, "session": self.session,
                   "epoch": s.epoch, "received": s.received, "devices": s.devices})
        };
        ws.send(Message::text(hello.to_string()))?;
        let ready: Value = loop {
            match ws.read()? {
                Message::Text(t) => break serde_json::from_str(&t)?,
                Message::Close(frame) => return Ok(End::Refused(frame.map_or(1005, |f| f.code.into()))),
                _ => {}
            }
        };
        let (Some(epoch), Some(received)) = (ready["epoch"].as_str(), ready["received"].as_u64()) else {
            return Err(anyhow!("this master does not speak our protocol").into());
        };
        let tcp = match ws.get_ref() {
            MaybeTlsStream::Plain(s) => s,
            MaybeTlsStream::NativeTls(s) => s.get_ref(),
            _ => return Err(anyhow!("unknown stream").into()),
        };
        tcp.set_nonblocking(true)?;
        let fd = tcp.as_raw_fd();
        let (mut wake, waker) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        waker.set_nonblocking(true)?;
        {
            let mut deliver = self.deliver.lock().unwrap();
            let mut s = self.state();
            let reset = s.join(epoch, received);
            let resend: Vec<String> = s.outbox.iter().map(|(_, t)| t.clone()).collect();
            let lane = &mut s.lanes[index];
            *lane = Lane { wake: Some(waker), heard: Some(Instant::now()), ..Lane::default() };
            for text in resend {
                lane.push(Message::text(text), 0);
            }
            s.heard = Instant::now();
            drop(s);
            if reset {
                deliver(Event::Reset);
            }
        }
        println!("lane {index}: connected");

        let mut blocked = false;
        let mut beat = Instant::now();
        loop {
            // Out: messages in order, for as long as the socket takes them.
            if blocked {
                blocked = !flushed(ws.flush())?;
            }
            if !blocked && beat.elapsed() >= HEARTBEAT {
                beat = Instant::now();
                let ack = json!({"a": self.state().received}).to_string();
                blocked = !flushed(ws.write(Message::text(ack)))?;
            }
            while !blocked {
                let next = {
                    let mut s = self.state();
                    let lane = &mut s.lanes[index];
                    let next = lane.queue.pop_front();
                    lane.video -= next.as_ref().map_or(0, |(_, video)| *video);
                    next
                };
                let Some((message, _)) = next else { break };
                blocked = !flushed(ws.write(message))?;
            }
            if !blocked {
                let refresh = {
                    let mut s = self.state();
                    // Only the lane that carries video may say there is room again.
                    let usable = s.video_lane == index || !s.lanes[s.video_lane].heard.is_some_and(|h| h.elapsed() < STALLED);
                    usable && std::mem::take(&mut s.refresh)
                };
                if refresh {
                    (self.deliver.lock().unwrap())(Event::KeyFrame);
                }
            }

            let mut fds = [
                libc::pollfd { fd, events: libc::POLLIN | if blocked { libc::POLLOUT } else { 0 }, revents: 0 },
                libc::pollfd { fd: wake.as_raw_fd(), events: if blocked { 0 } else { libc::POLLIN }, revents: 0 },
            ];
            let timeout = HEARTBEAT.saturating_sub(beat.elapsed()).as_millis().max(1) as libc::c_int;
            // SAFETY: two valid pollfds.
            unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
            if fds[1].revents != 0 {
                while wake.read(&mut [0; 64]).is_ok_and(|n| n > 0) {}
            }

            // In, until there is nothing left: TLS may hold decrypted data poll knows nothing of.
            loop {
                match ws.read() {
                    Ok(Message::Close(frame)) => {
                        return match frame.map_or(1005, |f| f.code.into()) {
                            code @ (4401 | 4409) => Ok(End::Refused(code)),
                            code => Err(anyhow!("closed by the master ({code})").into()),
                        };
                    }
                    Ok(message) => {
                        let now = Instant::now();
                        {
                            let mut s = self.state();
                            s.lanes[index].heard = Some(now);
                            s.heard = now;
                        }
                        if let Message::Text(text) = message {
                            if let Some(ack) = self.take(&serde_json::from_str(&text)?)? {
                                self.state().lanes[index].push(Message::text(ack), 0);
                            }
                        }
                    }
                    Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e.into()),
                }
            }
            if self.state().lanes[index].heard.is_none_or(|h| h.elapsed() > DEAD) {
                return Err(anyhow!("no word from the master for {} s", DEAD.as_secs()).into());
            }
        }
    }

    /// One text from the master. Returns the acknowledgement to send back.
    fn take(&self, text: &Value) -> Result<Option<String>> {
        if let Some(up_to) = text["a"].as_u64() {
            self.state().acknowledged(up_to);
            return Ok(None);
        }
        let seq = text["s"].as_u64().ok_or_else(|| anyhow!("unexpected message"))?;
        let mut deliver = self.deliver.lock().unwrap();
        let new = self.state().accept(seq)?;
        if new {
            deliver(Event::Message(text["m"].clone()));
        }
        Ok(Some(json!({"a": self.state().received}).to_string()))
    }
}

/// False when the socket is full. tungstenite keeps the message; `flush` carries on.
fn flushed(result: tungstenite::Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            epoch: String::new(),
            sent: 0,
            received: 0,
            outbox: VecDeque::new(),
            lanes: Default::default(),
            video_lane: 0,
            gated: vec![true],
            refresh: false,
            heard: Instant::now(),
            devices: json!([]),
        }
    }

    #[test]
    fn a_message_counts_once_and_a_hole_is_an_error() {
        let mut s = state();
        assert!(s.accept(1).unwrap());
        assert!(!s.accept(1).unwrap());
        assert!(s.accept(3).is_err());
        assert!(s.accept(2).unwrap());
    }

    #[test]
    fn what_the_master_has_not_seen_survives_a_reconnect_but_not_a_new_session() {
        let mut s = state();
        assert!(s.join("a", 0)); // announces the devices as message 1
        s.queue(&json!({"id": "x"}));
        s.queue(&json!({"id": "y"}));
        assert!(!s.join("a", 2));
        assert_eq!(s.outbox.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [3]);
        s.received = 9;
        assert!(s.join("b", 0));
        assert_eq!((s.sent, s.received, s.outbox.len()), (1, 0, 1));
    }

    fn connected() -> (Lane, UnixStream) {
        let (keep, wake) = UnixStream::pair().unwrap();
        (Lane { wake: Some(wake), heard: Some(Instant::now()), ..Lane::default() }, keep)
    }

    #[test]
    fn video_waits_for_a_key_frame_after_a_loss_and_leaves_a_stalled_lane() {
        let mut s = state();
        let (a, _a) = connected();
        let (b, _b) = connected();
        s.lanes = [a, b];
        let packet = |key| Packet { codec: Codec::H264, key, data: vec![0; 200_000] };
        s.video(0, &packet(false));
        assert_eq!(s.lanes[0].queue.len(), 0);
        s.video(0, &packet(true));
        s.video(0, &packet(false));
        assert_eq!(s.lanes[0].queue.len(), 2);
        s.video(0, &packet(false)); // too much waiting already
        assert!(s.gated[0] && s.refresh);
        s.lanes[0].heard = Instant::now().checked_sub(STALLED);
        s.video(0, &packet(true));
        assert_eq!((s.video_lane, s.lanes[1].queue.len()), (1, 1));
    }
}
