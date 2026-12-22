//! Chrome DevTools Protocol over one WebSocket, synchronously.
//!
//! One connection to the browser endpoint carries every page through flattened sessions
//! (`sessionId` on each message), the way Playwright does it over its pipe. Requests may be
//! pipelined: [`Conn::send`] returns an id at once and [`Conn::wait`] collects the answer,
//! so a mouse press and release cost one round trip, not two. Events that arrive while we
//! wait are kept until someone asks for them.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tungstenite::{stream::MaybeTlsStream, Message, WebSocket};

pub struct Conn {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    next: u64,
    /// Answers that arrived before their caller asked.
    answers: Vec<(u64, Result<Value, String>)>,
    events: VecDeque<Value>,
}

impl Conn {
    pub fn connect(url: &str) -> Result<Conn> {
        let (ws, _) = tungstenite::connect(url).with_context(|| format!("connect {url}"))?;
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_nodelay(true)?;
        }
        Ok(Conn { ws, next: 0, answers: Vec::new(), events: VecDeque::new() })
    }

    pub fn send(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<u64> {
        self.next += 1;
        let mut msg = json!({ "id": self.next, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.ws.send(Message::text(msg.to_string()))?;
        Ok(self.next)
    }

    pub fn wait(&mut self, id: u64) -> Result<Value> {
        loop {
            if let Some(i) = self.answers.iter().position(|(a, _)| *a == id) {
                return self.answers.swap_remove(i).1.map_err(|e| anyhow!(e));
            }
            self.read_one()?;
        }
    }

    pub fn call(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        let id = self.send(session, method, params)?;
        self.wait(id).with_context(|| method.to_string())
    }

    /// The first buffered or incoming event that `pick` accepts; others stay buffered.
    pub fn event(&mut self, timeout: Duration, mut pick: impl FnMut(&Value) -> bool) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(i) = self.events.iter().position(&mut pick) {
                return Ok(self.events.remove(i).unwrap());
            }
            if Instant::now() >= deadline {
                bail!("no such event within {timeout:?}");
            }
            self.read_one()?;
        }
    }

    pub fn drop_events(&mut self) {
        self.events.clear();
    }

    fn read_one(&mut self) -> Result<()> {
        let msg = match self.ws.read()? {
            Message::Text(t) => t,
            Message::Close(_) => bail!("browser closed the connection"),
            _ => return Ok(()),
        };
        let v: Value = serde_json::from_str(&msg)?;
        if let Some(id) = v.get("id").and_then(Value::as_u64) {
            let r = match v.get("error") {
                Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("CDP error").to_string()),
                None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
            };
            self.answers.push((id, r));
        } else {
            if self.events.len() >= 1000 {
                self.events.pop_front();
            }
            self.events.push_back(v);
        }
        Ok(())
    }
}
