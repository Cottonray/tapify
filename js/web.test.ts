import assert from "node:assert/strict";
import { createServer } from "node:http";
import { after } from "node:test";
import { App, test, compare } from "./index.ts";

const page = `<!doctype html><meta charset=utf-8><title>t</title>
<button aria-label="menu" onclick="out.textContent='menu open'"><svg width=20 height=20></svg></button>
<label for=amt>Amount</label><input id=amt value=7 maxlength=8>
<select id=bank><option value=a>Alpha</option><option value=b>Beta</option></select>
<button onclick="setTimeout(()=>out.textContent='Sent  '+amt.value+' to '+bank.value,200)">Send</button>
<a href="/two">Next</a><p id=out></p>`;
const long = `<!doctype html><p>First line</p><output id=y style="position:fixed;top:0">0</output><p style="margin-top:9000px">Last line</p>
<script>onscroll=()=>y.textContent=Math.round(scrollY)</script>`;
const count = `<!doctype html><button onclick="this.disabled=true;once.textContent=+once.textContent+1">Once</button><output id=once>0</output>
<button onclick="every.textContent=+every.textContent+1">Every time</button><output id=every>0</output>`;
const server = createServer((req, res) => {
  if (req.url === "/api") return void res.writeHead(201).end('{"id":1}');
  res.setHeader("content-type", "text/html");
  if (req.url === "/count") return void res.end(count);
  if (req.url === "/long") return void res.end(long);
  res.end(req.url === "/two" ? "<p>Second page</p>" : page);
});
await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
after(() => void server.close());
const address = server.address();
const url = `http://127.0.0.1:${typeof address === "object" && address?.port}`;

test("web", async (app) => {
  await app.open(url);
  await app.tap("menu");
  await app.expectVisible("menu open");
  await app.expectValue("#amt", "=", "7");
  await app.fill("Amount", "10000000");
  await app.expectValue("#amt", "=", "10000000");
  await app.expectValue("#amt", "!=", "7");
  await app.expectValue("#amt", ">=", "10,000,000");
  await app.select("#bank", "Beta");
  await app.expectValue("#bank", "=", "Beta");
  await app.tap("Send");
  await app.expectVisible("sent 10000000 to b");
  await app.expectHidden("menu open");
  await app.tap("Next");
  await app.expectVisible("Second page");
  await app.press("Back");
  await app.expectVisible("Amount");
});

test("branches and waits", async (app) => {
  await app.open(url);
  assert.equal(await app.isVisible("Sent 7 to a", 0), false);
  await app.tap("Send"); // answers after 200 ms
  assert.equal(await app.isVisible("Sent 7 to a"), true);
  assert.equal(await app.hasValue("#amt", ">=", "7", 0), true);
  assert.equal(await app.hasValue("#amt", ">", "7", 0), false);
  assert.equal(await app.hasValue("#nothing", "=", "7", 0), false);
  const started = Date.now();
  await app.wait(0.3);
  assert.ok(Date.now() - started >= 295);
  await assert.rejects(app.wait(0), /positive time/);
  await assert.rejects(app.alert("OK"), /for phones/);
});

test("a button pressed twice", async (app) => {
  await app.open(`${url}/count`);
  await app.tapTwice("Once");
  await app.expectValue("#once", "=", "1");
  await app.tapTwice("Every time");
  await app.expectValue("#every", "=", "2");
});

test("network", async (app) => {
  await app.open(url);
  await app.network(false);
  await assert.rejects(app.open(`${url}/long`), /ERR_INTERNET_DISCONNECTED/);
  await app.network(true);
  await app.open(`${url}/long`);
  await app.expectVisible("First line");
});

test("scrolling", async (app) => {
  await app.open(`${url}/long`);
  await app.scrollDown(300);
  await app.expectValue("#y", "=", "300");
  await app.scrollUp(100);
  await app.expectValue("#y", "=", "200");
  await app.scrollDown();
  await app.expectValue("#y", ">", "500");
  await app.scrollUntilVisible("Last line");
  await app.scrollUntilVisible("First line", "up");
  await assert.rejects(app.scrollUntilVisible("Nowhere"), /never saw: Nowhere/);
  await assert.rejects(app.scrollDown(-1), /positive amount/);
});

test("api needs no device", async (app) => {
  await app.request("POST", `${url}/api`, { body: { a: 1 }, status: 201, contains: '"id":1' });
  await assert.rejects(app.request("GET", `${url}/api`), /answered 201, not 200/);
});

test("failures say what is wrong", async (app) => {
  await app.open(url);
  await assert.rejects(app.select("#bank", "Gamma"), /no such option/);
  await assert.rejects(app.expectVisible("Nowhere"), /Expected on screen, but missing: Nowhere/);
  assert.throws(() => new App("android"), /Name the device/);
});

test("values compare as amounts or as text", () => {
  for (const [actual, op, value, want] of [
    ["10,000,000", "=", "10000000", true], ["$1,000", "=", "1000", true], ["1000.50", "=", "1000.5", true],
    ["999", "<", "1,000", true], ["1000", "<", "1000", false], ["1000", "<=", "1000", true], ["-5", "<", "0", true],
    ["0012", "=", "12", false], ["110-234-567", "=", "110-234-567", true], ["Total 1,000", ">", "999", true],
    ["1 of 3", ">", "0", false], ["Sent it", "contains", "sent", false], ["Sent it", "!contains", "sent", true], ["Sent it", "!contains", "Sent", false], [" ", "!contains", "Sent", false], ["Sent  it", "=", "Sent it", true], ["5", "!=", "5", false],
  ] as const) assert.equal(compare(actual, op, value), want, `${actual} ${op} ${value}`);
});
