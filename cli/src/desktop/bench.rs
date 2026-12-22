//! `tapify --desktop bench`: the same steps in the same app through agent-desktop and through
//! tapify. agent-desktop runs as its MCP server, which stays up between calls as `stdio` does,
//! and gets one snapshot to act on, as its guide says. Neither side touches the pointer.
//! Choosing from a pop-up list is left out: without `--headed` agent-desktop refuses it.
//!
//! Two lanes. `bare` times the steps alone. `observed` also reads the whole window after every
//! step, which is what an AI-driven runner pays.

use super::Desktop;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Lines, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

struct Theirs {
    child: Child,
    to: ChildStdin,
    from: Lines<BufReader<ChildStdout>>,
    id: u64,
}

impl Theirs {
    fn start(bin: &Path) -> Result<Theirs> {
        let mut child = Command::new(bin).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().context("starting agent-desktop")?;
        let to = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let from = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?).lines();
        let mut t = Theirs { child, to, from, id: 0 };
        t.rpc("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "tapify-bench", "version": "1" } }))?;
        writeln!(t.to, "{}", json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))?;
        Ok(t)
    }

    fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        writeln!(self.to, "{}", json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params }))?;
        let line = self.from.next().ok_or_else(|| anyhow!("agent-desktop stopped"))??;
        Ok(serde_json::from_str::<Value>(&line)?["result"].take())
    }

    fn tool(&mut self, name: &str, args: Value) -> Result<Value> {
        let r = self.rpc("tools/call", json!({ "name": format!("desktop_{name}"), "arguments": args }))?;
        let said = r["content"][0]["text"].as_str().unwrap_or_default();
        let v: Value = serde_json::from_str(said).unwrap_or(Value::Null);
        if v["ok"] != true {
            bail!("agent-desktop {name} {args}: {said}");
        }
        Ok(v)
    }

    /// Its `wait` takes seconds, so it gets what is quicker: snapshots until the text is there.
    fn see(&mut self, text: &Value) -> Result<Value> {
        let until = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let v = self.tool("snapshot", json!({ "app": "Tapify Form" }))?;
            if holds(&v["data"]["tree"], text) {
                return Ok(v);
            }
            if Instant::now() > until {
                bail!("agent-desktop does not see {text}");
            }
        }
    }
}

fn holds(tree: &Value, text: &Value) -> bool {
    tree["name"] == *text || tree["value"] == *text || tree["children"].as_array().is_some_and(|c| c.iter().any(|c| holds(c, text)))
}

impl Drop for Theirs {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The ref of the element with this identifier or name.
fn find(tree: &Value, want: &str) -> Option<String> {
    let named = tree["native_id"]["value"] == want || tree["name"] == want || tree["value"] == want;
    if let Some(r) = tree["ref_id"].as_str().filter(|_| named) {
        return Some(r.to_string());
    }
    tree["children"].as_array()?.iter().find_map(|c| find(c, want))
}

struct Step {
    name: &'static str,
    ours: Value,
    /// Tool (`see` is ours), element, and what else it takes.
    theirs: (&'static str, &'static str, Value),
}

fn steps(round: usize) -> Vec<Step> {
    // What a step sets differs from the time before, so that finding it means it was set now.
    let name = format!("Jane {round}");
    let said = format!("Sent {name} to Alpha{}", if round.is_multiple_of(2) { " agreed" } else { "" });
    let (row, chose) = [("Row 2", "Chose 2"), ("Row 5", "Chose 5")][round % 2];
    vec![
        Step { name: "look at the window", ours: json!({ "op": "dump" }), theirs: ("snapshot", "", json!({ "app": "Tapify Form" })) },
        Step { name: "fill a field", ours: json!({ "op": "fill", "id": "name", "value": name }), theirs: ("set_value", "name", json!({ "value": name })) },
        Step { name: "press a checkbox", ours: json!({ "op": "tapOn", "text": "Agree" }), theirs: ("click", "agree", json!({})) },
        Step { name: "choose a row", ours: json!({ "op": "tapOn", "text": row }), theirs: ("click", row, json!({})) },
        Step { name: "check the choice", ours: json!({ "op": "assert", "text": chose }), theirs: ("see", "", json!({ "text": chose })) },
        Step { name: "press Send", ours: json!({ "op": "tapOn", "text": "Send" }), theirs: ("click", "send", json!({})) },
        Step { name: "wait for the answer (200 ms in the app)", ours: json!({ "op": "assert", "text": said }), theirs: ("see", "", json!({ "text": said })) },
    ]
}

/// `app` is the form that fixtures/desktop builds.
pub fn run(agent_desktop: &Path, app: &str, rounds: usize) -> Result<()> {
    let mut ours = Desktop::new(None)?;
    ours.call(&json!({ "op": "launch", "app": app }))?;
    let mut theirs = Theirs::start(agent_desktop)?;
    let names: Vec<_> = steps(0).iter().map(|s| s.name).collect();
    // [theirs, ours, theirs observed, ours observed][step][round]
    let mut times = vec![vec![Vec::new(); names.len()]; 4];
    // The first round of each side warms up and is not counted.
    for round in 0..=rounds {
        for observed in [0, 2] {
            let mut tree = Value::Null;
            for (i, s) in steps(round * 4 + observed).iter().enumerate() {
                let (tool, element, mut args) = s.theirs.clone();
                if !element.is_empty() {
                    args["ref_id"] = json!(find(&tree, element).ok_or_else(|| anyhow!("agent-desktop does not list {element}"))?);
                }
                let t = Instant::now();
                let answer = if tool == "see" { theirs.see(&args["text"])? } else { theirs.tool(tool, args)? };
                if observed > 0 && i > 0 {
                    theirs.tool("snapshot", json!({ "app": "Tapify Form" }))?;
                }
                if round > 0 {
                    times[observed][i].push(ms(t));
                }
                if i == 0 {
                    tree = answer["data"]["tree"].clone();
                }
            }
            for (i, s) in steps(round * 4 + observed + 1).iter().enumerate() {
                let t = Instant::now();
                ours.call(&s.ours).with_context(|| format!("tapify: {}", s.name))?;
                if observed > 0 && i > 0 {
                    ours.call(&json!({ "op": "dump" }))?;
                }
                if round > 0 {
                    times[observed + 1][i].push(ms(t));
                }
            }
        }
    }
    ours.call(&json!({ "op": "terminate" }))?;

    println!("{rounds} rounds · median ms\n");
    println!("| step | agent-desktop | tapify | × | agent-desktop + observe | tapify + observe | × |");
    println!("|---|---:|---:|---:|---:|---:|---:|");
    let row = |name: &str, v: [f64; 4]| {
        println!("| {name} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} |", v[0], v[1], v[0] / v[1], v[2], v[3], v[2] / v[3]);
    };
    let mut sums = [0.0; 4];
    for (i, name) in names.iter().enumerate() {
        let v = [0, 1, 2, 3].map(|lane| median(&mut times[lane][i]));
        for lane in 0..4 {
            sums[lane] += v[lane];
        }
        row(name, v);
    }
    row("**total**", sums);
    Ok(())
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}
