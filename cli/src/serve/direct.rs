//! The short way: a browser and this machine talk to each other over WebRTC, without the master between them.
//!
//! The master stays in charge. It passes on the browser's offer after checking who may use the device,
//! and it closes the connection when that ends. The browser keeps its own connection to the master and
//! falls back to it, so nothing here needs to survive trouble.
//!
//! One ordered data channel. Text is JSON: actions in, replies out. A screen packet is cut into binary
//! messages of `CHUNK` bytes; the first byte of each is 1 when more of the same packet follows.

use super::link::{Link, Packet};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

const CHUNK: usize = 16 * 1024;
/// More than this unsent means the browser cannot keep up; it gets a key frame once it has.
const BACKLOG: usize = 256 * 1024;
/// Writers reset the timers, so the reading thread must not sleep on an old one for long.
const TICK: Duration = Duration::from_millis(20);
const CONNECT: Duration = Duration::from_secs(10);

/// What the browser said.
pub enum Said {
    /// A request to act; the answer goes back with `Peer::reply`.
    Action(String, Value),
    /// Started or stopped watching.
    Watch,
    KeyFrame,
    Gone,
}

type Handler = Box<dyn Fn(&Arc<Peer>, Said) + Send + Sync>;

struct Wire {
    rtc: Rtc,
    channel: Option<ChannelId>,
    watching: bool,
    /// Only a key frame may follow.
    gated: bool,
    /// Frames were left out. A still screen sends no more by itself, so `run` asks once there is room.
    skipped: bool,
    next: Instant,
}

pub struct Peer {
    pub device: usize,
    socket: UdpSocket,
    local: SocketAddr,
    wire: Mutex<Wire>,
    /// Heard while sending, on a thread that may not run the handler.
    aside: Mutex<Vec<Said>>,
    closed: AtomicBool,
}

impl Peer {
    /// Hand over whatever is due. Runs under the lock, on the thread that caused it: nothing waits for another thread.
    fn flush(&self, wire: &mut Wire, said: &mut Vec<Said>) {
        while wire.rtc.is_alive() {
            match wire.rtc.poll_output() {
                Ok(Output::Transmit(t)) => {
                    self.socket.send_to(&t.contents, t.destination).ok(); // lost like any other datagram
                }
                Ok(Output::Timeout(at)) => {
                    wire.next = at;
                    return;
                }
                Ok(Output::Event(Event::ChannelOpen(id, _))) => wire.channel = Some(id),
                Ok(Output::Event(Event::ChannelData(d))) if !d.binary => {
                    let Ok(m) = serde_json::from_slice::<Value>(&d.data) else { continue };
                    match m["type"].as_str().unwrap_or_default() {
                        "action" => said.push(Said::Action(m["requestId"].as_str().unwrap_or_default().into(), m["action"].clone())),
                        "video" => {
                            wire.watching = m["enabled"] == true;
                            wire.gated = true;
                            said.push(Said::Watch);
                        }
                        "keyframe" => said.push(Said::KeyFrame),
                        _ => {}
                    }
                }
                Ok(Output::Event(Event::ChannelClose(_) | Event::IceConnectionStateChange(IceConnectionState::Disconnected))) => {
                    wire.rtc.disconnect();
                }
                Ok(Output::Event(_)) => {}
                Err(e) => {
                    eprintln!("direct: {e}");
                    wire.rtc.disconnect();
                }
            }
        }
    }

    pub fn reply(&self, id: &str, result: &Result<Value>) {
        let error = result.as_ref().err().map(|e| format!("{e:#}"));
        let text = json!({"type": "reply", "requestId": id, "ok": error.is_none(), "error": error}).to_string();
        let mut wire = self.wire.lock().unwrap();
        if let Some(mut c) = wire.channel.and_then(|id| wire.rtc.channel(id)) {
            c.write(false, text.as_bytes()).ok();
        }
        // What the browser said meanwhile is read by `run`, which owns the handler.
        self.transmit(&mut wire);
    }

    fn video(&self, packet: &Packet) {
        let wire = &mut *self.wire.lock().unwrap();
        if !wire.watching || (wire.gated && !packet.key) {
            return;
        }
        let Some(mut channel) = wire.channel.and_then(|id| wire.rtc.channel(id)) else { return };
        if channel.buffered_amount() > BACKLOG {
            (wire.gated, wire.skipped) = (true, true);
            return;
        }
        wire.gated = false;
        let last = packet.data.len().div_ceil(CHUNK) - 1;
        for (i, part) in packet.data.chunks(CHUNK).enumerate() {
            let mut message = Vec::with_capacity(part.len() + 1);
            message.push((i < last) as u8);
            message.extend_from_slice(part);
            if !matches!(channel.write(true, &message), Ok(true)) {
                // Half a packet cannot be taken back.
                wire.rtc.disconnect();
                return;
            }
        }
        self.transmit(wire);
    }

    /// Send what a write produced. Events are rare here; they are put aside for `run`.
    fn transmit(&self, wire: &mut Wire) {
        let mut said = Vec::new();
        self.flush(wire, &mut said);
        self.aside.lock().unwrap().extend(said);
    }

    fn run(self: Arc<Peer>, handler: Arc<Handler>) {
        let started = Instant::now();
        let mut buffer = vec![0; 2048];
        loop {
            let mut said = Vec::new();
            let wait = {
                let wire = &mut *self.wire.lock().unwrap();
                self.flush(wire, &mut said);
                said.append(&mut self.aside.lock().unwrap());
                if wire.skipped && wire.channel.and_then(|id| wire.rtc.channel(id)).is_some_and(|mut c| c.buffered_amount() < BACKLOG / 4) {
                    wire.skipped = false;
                    said.push(Said::KeyFrame);
                }
                let late = wire.channel.is_none() && started.elapsed() > CONNECT;
                if !wire.rtc.is_alive() || late || self.closed.load(Ordering::Relaxed) {
                    break;
                }
                wire.next.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(1), TICK)
            };
            said.into_iter().for_each(|s| handler(&self, s));
            self.socket.set_read_timeout(Some(wait)).ok();
            let got = self.socket.recv_from(&mut buffer);
            let wire = &mut *self.wire.lock().unwrap();
            let now = Instant::now();
            let input = match &got {
                Ok((n, source)) => match buffer[..*n].try_into() {
                    Ok(contents) => Input::Receive(now, Receive { proto: Protocol::Udp, source: *source, destination: self.local, contents }),
                    Err(_) => continue, // not ours
                },
                Err(_) => Input::Timeout(now),
            };
            if let Err(e) = wire.rtc.handle_input(input) {
                eprintln!("direct: {e}");
                break;
            }
        }
        self.wire.lock().unwrap().rtc.disconnect();
        self.closed.store(true, Ordering::Relaxed);
        handler(&self, Said::Gone);
    }

    pub fn watching(&self) -> bool {
        !self.closed.load(Ordering::Relaxed) && self.wire.lock().unwrap().watching
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

/// How browsers can find this machine.
#[derive(Clone, Default)]
pub struct Way {
    /// Tells us our address behind a router. Without it only the same network can connect directly.
    pub stun: Option<String>,
    /// Another address that leads here, and the UDP ports it passes on: for a virtual machine whose
    /// host forwards them. One port serves one browser.
    pub door: Option<(String, RangeInclusive<u16>)>,
}

impl Way {
    pub fn new(config: &Value) -> Result<Way> {
        let door = match &config["door"] {
            Value::Null => None,
            door => {
                let ports = door["ports"].as_str().and_then(|p| p.split_once('-')).and_then(|(a, b)| Some(a.parse().ok()?..=b.parse().ok()?));
                let ports = ports.ok_or_else(|| anyhow!("\"door\" needs \"ports\": \"first-last\""))?;
                Some((door["address"].as_str().ok_or_else(|| anyhow!("\"door\" needs an \"address\""))?.to_string(), ports))
            }
        };
        Ok(Way { stun: config["stun"].as_str().map(String::from), door })
    }
}

struct Ask {
    link: Arc<Link>,
    id: String,
    device: usize,
    body: Value,
}

/// The browsers connected to this machine, by the master's name for the viewer.
pub struct Direct {
    peers: Mutex<HashMap<String, Arc<Peer>>>,
    handler: Arc<Handler>,
    stun: Arc<OnceLock<SocketAddr>>,
    door: Option<(String, RangeInclusive<u16>)>,
    asks: Sender<Ask>,
}

impl Direct {
    pub fn new(way: Way, handler: Handler) -> Arc<Direct> {
        str0m::crypto::from_feature_flags().install_process_default();
        let address = Arc::new(OnceLock::new());
        if let Some(name) = way.stun {
            let slot = address.clone();
            // A closed network may take long to say that the name does not exist.
            std::thread::spawn(move || {
                if let Some(a) = name.to_socket_addrs().ok().and_then(|mut a| a.find(SocketAddr::is_ipv4)) {
                    slot.set(a).ok();
                }
            });
        }
        let (asks, asked) = channel::<Ask>();
        let direct = Arc::new(Direct { peers: Mutex::default(), handler: Arc::new(handler), stun: address, door: way.door, asks });
        let d = direct.clone();
        std::thread::spawn(move || {
            for ask in asked {
                let viewer = ask.body["viewer"].as_str().unwrap_or_default();
                let result = match ask.body["offer"].as_str() {
                    Some(offer) => d.accept(viewer, ask.device, offer),
                    None => {
                        d.close(viewer);
                        Ok(json!({}))
                    }
                };
                super::answer(&ask.link, &ask.id, result);
            }
        });
        direct
    }

    /// The master's `/direct` (`viewer`, `offer`) and `/direct-close` (`viewer`), one after the other.
    pub fn ask(&self, link: &Arc<Link>, id: &str, device: usize, body: &Value) {
        self.asks.send(Ask { link: link.clone(), id: id.into(), device, body: body.clone() }).ok();
    }

    /// Bound to no address: a phone's hotspot gives a Mac one that receives nothing when bound to it.
    fn socket(&self) -> std::io::Result<UdpSocket> {
        let ports = self.door.iter().flat_map(|(_, ports)| ports.clone());
        ports.chain([0]).map(|port| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))).find(Result::is_ok).unwrap_or_else(|| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)))
    }

    /// Answer a browser's offer. A viewer has one connection; a new one replaces it.
    fn accept(&self, viewer: &str, device: usize, offer: &str) -> Result<Value> {
        let offer = SdpOffer::from_sdp_string(offer).map_err(|e| anyhow!("the offer cannot be read: {e}"))?;
        // The address other machines, and browsers on this one, can reach.
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        probe.connect("192.0.2.1:9").map_err(|_| anyhow!("no network"))?;
        let socket = self.socket()?;
        let local = SocketAddr::new(probe.local_addr()?.ip(), socket.local_addr()?.port());
        let mut rtc = Rtc::builder().set_sctp_max_buffered_amount(4 * BACKLOG).build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp")?);
        if let Some(public) = self.stun.get().and_then(|server| outside(&socket, *server)).filter(|a| *a != local) {
            rtc.add_local_candidate(Candidate::server_reflexive(public, local, "udp")?);
        }
        if let Some((name, _)) = self.door.as_ref().filter(|(_, ports)| ports.contains(&local.port())) {
            if let Some(door) = (name.as_str(), local.port()).to_socket_addrs()?.find(SocketAddr::is_ipv4) {
                rtc.add_local_candidate(Candidate::server_reflexive(door, local, "udp")?);
            }
        }
        let answer = rtc.sdp_api().accept_offer(offer)?.to_sdp_string();
        let wire = Wire { rtc, channel: None, watching: false, gated: true, skipped: false, next: Instant::now() };
        let peer = Arc::new(Peer { device, socket, local, wire: Mutex::new(wire), aside: Mutex::default(), closed: AtomicBool::new(false) });
        if let Some(old) = self.peers.lock().unwrap().insert(viewer.into(), peer.clone()) {
            old.close();
        }
        let handler = self.handler.clone();
        std::thread::Builder::new().name("direct".into()).spawn(move || peer.run(handler))?;
        Ok(json!({"answer": answer}))
    }

    fn close(&self, viewer: &str) {
        if let Some(p) = self.peers.lock().unwrap().remove(viewer) {
            p.close();
        }
    }

    pub fn close_all(&self) {
        self.peers.lock().unwrap().drain().for_each(|(_, p)| p.close());
    }

    pub fn watched(&self, device: usize) -> bool {
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|_, p| !p.closed.load(Ordering::Relaxed));
        peers.values().any(|p| p.device == device && p.watching())
    }

    pub fn video(&self, device: usize, packet: &Packet) {
        let peers: Vec<_> = self.peers.lock().unwrap().values().filter(|p| p.device == device).cloned().collect();
        peers.iter().for_each(|p| p.video(packet));
    }
}

/// Ask a STUN server which address `socket` has outside (RFC 8489, a binding request without attributes).
fn outside(socket: &UdpSocket, server: SocketAddr) -> Option<SocketAddr> {
    const COOKIE: u32 = 0x2112_a442;
    let mut request = vec![0, 1, 0, 0];
    request.extend(COOKIE.to_be_bytes());
    let id = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos().to_be_bytes();
    request.extend(&id[4..]);
    socket.set_read_timeout(Some(Duration::from_millis(200))).ok()?;
    for _ in 0..2 {
        socket.send_to(&request, server).ok()?;
        let mut b = [0; 512];
        let Ok((n, from)) = socket.recv_from(&mut b) else { continue };
        if from == server && n >= 20 && b[4..20] == request[4..20] {
            return mapped(&b[20..n]);
        }
    }
    None
}

/// XOR-MAPPED-ADDRESS (IPv4) among a STUN message's attributes.
fn mapped(mut attributes: &[u8]) -> Option<SocketAddr> {
    while attributes.len() >= 4 {
        let kind = u16::from_be_bytes([attributes[0], attributes[1]]);
        let len = u16::from_be_bytes([attributes[2], attributes[3]]) as usize;
        let value = attributes.get(4..4 + len)?;
        if kind == 0x0020 && len == 8 && value[1] == 1 {
            let port = u16::from_be_bytes([value[2] ^ 0x21, value[3] ^ 0x12]);
            return Some((Ipv4Addr::new(value[4] ^ 0x21, value[5] ^ 0x12, value[6] ^ 0xa4, value[7] ^ 0x42), port).into());
        }
        attributes = attributes.get(4 + len.next_multiple_of(4)..)?;
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_the_mapped_address() {
        // SOFTWARE "abc" padded, then RFC 5769's 192.0.2.1:32853.
        let a = [0x80, 0x22, 0, 3, b'a', b'b', b'c', 0, 0, 0x20, 0, 8, 0, 1, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43];
        assert_eq!(super::mapped(&a), Some("192.0.2.1:32853".parse().unwrap()));
        assert_eq!(super::mapped(&a[..14]), None);
    }
}
