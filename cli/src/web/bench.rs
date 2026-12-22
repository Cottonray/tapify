//! `tapify --web bench`: the same scenario through Playwright and through tapify, on the
//! same Chrome binary, the same Playwright launch switches and the same viewport.
//!
//! Two lanes. `bare` times the actions alone. `observed` also reads the page state after
//! every action (URL, title, accessibility outline, up to 80 elements), which is what a
//! recording or AI-driven runner pays per step.
//! Pages come from a small server in this process; each lane starts from the first page,
//! and that reset is not timed. Each browser gets one untimed warm-up pass on both sides.

use super::{Browser, Options};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

const INDEX: &str = include_str!("fixture/index.html");
const ACCOUNTS: &str = include_str!("fixture/accounts.html");
const PLAYWRIGHT_SIDE: &str = include_str!("../../../bench/playwright-web.mjs");

/// The actions, in the shape the Playwright side reads.
fn steps(base: &str) -> Vec<Value> {
    vec![
        json!({ "type": "click", "text": "Accounts" }),
        json!({ "type": "assert", "text": "Transactions" }),
        json!({ "type": "click", "text": "Home" }),
        json!({ "type": "click", "text": "Transfer" }),
        json!({ "type": "assert", "text": "Recipient" }),
        json!({ "type": "fill", "selector": "#to", "value": "Jane Doe" }),
        json!({ "type": "fill", "selector": "#amount", "value": "50000" }),
        json!({ "type": "key", "key": "Enter" }),
        json!({ "type": "assert", "text": "Transfer complete" }),
        json!({ "type": "click", "selector": "#memo" }),
        json!({ "type": "type", "value": "Lunch split" }),
        json!({ "type": "scroll", "direction": "down" }),
        json!({ "type": "goto", "url": format!("{base}/accounts") }),
        json!({ "type": "assert", "text": "Balance" }),
    ]
}

fn label(a: &Value) -> String {
    let what = ["text", "selector", "value", "key", "direction", "url"]
        .iter()
        .find_map(|k| a[k].as_str())
        .unwrap_or_default();
    let what = what.rsplit('/').next().unwrap_or(what);
    format!("{} {}", a["type"].as_str().unwrap_or_default(), what)
}

/// An action as a tapify op.
fn as_op(a: &Value) -> Value {
    let mut op = a.clone();
    let kind = a["type"].as_str().unwrap_or_default();
    op["op"] = json!(if kind == "click" { "tapOn" } else { kind });
    op.as_object_mut().unwrap().remove("type");
    op
}

pub fn run(opts: &Options, rounds: usize, playwright: &Path) -> Result<()> {
    let base = serve()?;
    let steps = steps(&base);
    let chrome = match &opts.chrome {
        Some(p) => p.clone(),
        None => super::find_chrome(false)?,
    };
    let opts = Options { chrome: Some(chrome.clone()), ..opts.clone() };

    // tapify
    let mut ours = Lanes::default();
    let mut version = String::new();
    for _ in 0..rounds {
        let t = Instant::now();
        let mut browser = Browser::launch(&opts)?;
        let mut page = browser.new_page(opts.viewport)?;
        ours.start.push(ms(t));
        // One untimed pass first, as the Playwright side does: the page's JIT starts warm.
        page.call(&json!({ "op": "goto", "url": format!("{base}/") }))?;
        for a in &steps {
            page.call(&as_op(a)).with_context(|| format!("tapify warm-up: {}", label(a)))?;
        }
        for observed in [false, true] {
            page.call(&json!({ "op": "goto", "url": format!("{base}/") }))?;
            let mut times = Vec::new();
            for a in &steps {
                let t = Instant::now();
                page.call(&as_op(a)).with_context(|| format!("tapify: {}", label(a)))?;
                if observed {
                    page.call(&json!({ "op": "observe" }))?;
                }
                times.push(ms(t));
            }
            if observed { ours.observed.push(times) } else { ours.bare.push(times) }
        }
        drop(page);
        // What a session costs once the browser is up: a new context and page —
        // once from cold, once from the spare kept ready between sessions.
        let t = Instant::now();
        let fresh = browser.new_page(opts.viewport)?;
        ours.page_cold.push(ms(t));
        drop(fresh);
        browser.prepare_spare(opts.viewport)?;
        let t = Instant::now();
        let fresh = browser.new_page(opts.viewport)?;
        ours.page.push(ms(t));
        drop(fresh);
        version = browser.version()?;
    }

    // Playwright
    let script = std::env::temp_dir().join(format!("tapify-playwright-{}.mjs", std::process::id()));
    std::fs::write(&script, PLAYWRIGHT_SIDE)?;
    let cfg = json!({ "base": base, "rounds": rounds, "chrome": chrome, "viewport": [opts.viewport.0, opts.viewport.1], "steps": steps });
    let out = Command::new("node")
        .arg(&script)
        .env("TAPIFY_BENCH", cfg.to_string())
        .env("PLAYWRIGHT_DIR", playwright)
        .output()
        .context("run node")?;
    let _ = std::fs::remove_file(&script);
    if !out.status.success() {
        bail!("playwright side failed:\n{}", String::from_utf8_lossy(&out.stderr));
    }
    let pw: Value = serde_json::from_slice(&out.stdout).context("playwright side output")?;
    let pw_version = Command::new("node")
        .args(["-e", "console.log(require(require('path').join(process.argv[1],'node_modules/playwright/package.json')).version)"])
        .arg(playwright)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let theirs = Lanes {
        start: floats(&pw["start"]),
        page: floats(&pw["page"]),
        page_cold: Vec::new(),
        bare: pw["bare"].as_array().into_iter().flatten().map(floats).collect(),
        observed: pw["observed"].as_array().into_iter().flatten().map(floats).collect(),
    };

    println!("{version} · Playwright {pw_version} · {rounds} rounds · viewport {}x{} · median ms\n", opts.viewport.0, opts.viewport.1);
    println!("| step | Playwright | tapify | × | Playwright + observe | tapify + observe | × |");
    println!("|---|---:|---:|---:|---:|---:|---:|");
    let (mut sums, mut rows) = ([0.0f64; 4], Vec::new());
    for (i, a) in steps.iter().enumerate() {
        let v = [
            median(theirs.bare.iter().map(|r| r[i])),
            median(ours.bare.iter().map(|r| r[i])),
            median(theirs.observed.iter().map(|r| r[i])),
            median(ours.observed.iter().map(|r| r[i])),
        ];
        for k in 0..4 {
            sums[k] += v[k];
        }
        rows.push((label(a), v));
    }
    for (l, v) in rows {
        println!("| {l} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} |", v[0], v[1], v[0] / v[1], v[2], v[3], v[2] / v[3]);
    }
    println!(
        "| **scenario total** | **{:.1}** | **{:.1}** | **{:.2}** | **{:.1}** | **{:.1}** | **{:.2}** |",
        sums[0], sums[1], sums[0] / sums[1], sums[2], sums[3], sums[2] / sums[3]
    );
    let (ps, os) = (median(theirs.start.iter().copied()), median(ours.start.iter().copied()));
    println!("| browser start + first page | {ps:.1} | {os:.1} | {:.1} | | | |", ps / os);
    let (pp, op) = (median(theirs.page.iter().copied()), median(ours.page.iter().copied()));
    let oc = median(ours.page_cold.iter().copied());
    let fast = if op < 0.1 { "≫".to_string() } else { format!("{:.0}", pp / op) };
    println!("| new page in a running browser (tapify: spare kept ready) | {pp:.1} | {op:.2} | {fast} | | | |");
    println!("| new page in a running browser (tapify: no spare) | {pp:.1} | {oc:.1} | {:.1} | | | |", pp / oc);
    let totals = |l: &[Vec<f64>]| median(l.iter().map(|r| r.iter().sum::<f64>()));
    println!(
        "\nmedian of round totals — bare: Playwright {:.1} / tapify {:.1} ({:.2}×), with observe: {:.1} / {:.1} ({:.2}×)",
        totals(&theirs.bare), totals(&ours.bare), totals(&theirs.bare) / totals(&ours.bare),
        totals(&theirs.observed), totals(&ours.observed), totals(&theirs.observed) / totals(&ours.observed)
    );
    Ok(())
}

#[derive(Default)]
struct Lanes {
    start: Vec<f64>,
    page: Vec<f64>,
    page_cold: Vec<f64>,
    bare: Vec<Vec<f64>>,
    observed: Vec<Vec<f64>>,
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn floats(v: &Value) -> Vec<f64> {
    v.as_array().into_iter().flatten().filter_map(Value::as_f64).collect()
}

fn median(it: impl Iterator<Item = f64>) -> f64 {
    let mut v: Vec<f64> = it.collect();
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

/// The two fixture pages on 127.0.0.1, one thread per connection.
fn serve() -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", listener.local_addr()?);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = answer(stream);
            });
        }
    });
    Ok(base)
}

fn answer(mut s: TcpStream) -> Result<()> {
    let mut reader = BufReader::new(s.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" {
            break;
        }
    }
    let path = first.split_whitespace().nth(1).unwrap_or("/");
    let (status, body) = match path {
        "/" => ("200 OK", INDEX),
        "/accounts" => ("200 OK", ACCOUNTS),
        _ => ("404 Not Found", ""),
    };
    write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    s.flush()?;
    Ok(())
}
