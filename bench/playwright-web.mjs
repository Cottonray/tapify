// The Playwright side of `tapify --web bench`. Each step makes the usual
// locator calls, and the "observed" lane also reads the page state after every action.
//
// Input comes from the TAPIFY_BENCH environment variable as JSON; the answer is one JSON
// object on stdout. Playwright is loaded from PLAYWRIGHT_DIR (a folder with node_modules).
import { createRequire } from "node:module";
import path from "node:path";

const cfg = JSON.parse(process.env.TAPIFY_BENCH);
const require = createRequire(path.join(process.env.PLAYWRIGHT_DIR, "package.json"));
const { chromium } = require("playwright");

const locator = (p, a) =>
  a.selector ? p.locator(String(a.selector)).first() : p.getByText(String(a.text), { exact: true }).first();

async function operate(p, a) {
  switch (a.type) {
    case "goto": await p.goto(a.url, { waitUntil: "domcontentloaded" }); break;
    case "click": await locator(p, a).click(); break;
    case "fill": await locator(p, a).fill(String(a.value ?? "")); break;
    case "type": await p.keyboard.insertText(String(a.value ?? "")); break;
    case "key": await p.keyboard.press(String(a.key)); break;
    case "scroll": await p.mouse.wheel(0, a.direction === "up" ? -550 : 550); break;
    case "assert":
      await (a.text ? p.getByText(String(a.text), { exact: false }).first() : locator(p, a))
        .waitFor({ state: a.present === false ? "hidden" : "visible", timeout: 6000 });
      break;
    default: throw new Error("unknown action " + a.type);
  }
}

async function observe(page) {
  return {
    url: page.url(),
    title: await page.title(),
    tree: (await page.locator("body").ariaSnapshot()).slice(0, 18000),
    elements: await page.locator("input,textarea,button,a,select,[role],[data-testid]").evaluateAll((nodes) =>
      nodes.slice(0, 80).map((el) => ({
        text: el.textContent?.trim().slice(0, 100),
        selector: el.id ? "#" + CSS.escape(el.id) : undefined,
        placeholder: el.getAttribute("placeholder"),
        label: el.getAttribute("aria-label"),
      }))),
  };
}

const ms = (t) => Number(process.hrtime.bigint() - t) / 1e6;
const out = { start: [], page: [], bare: [], observed: [] };
for (let round = 0; round < cfg.rounds; round++) {
  let t = process.hrtime.bigint();
  const browser = await chromium.launch({ headless: true, executablePath: cfg.chrome });
  const context = await browser.newContext({ viewport: { width: cfg.viewport[0], height: cfg.viewport[1] } });
  const page = await context.newPage();
  page.setDefaultTimeout(7000);
  out.start.push(ms(t));
  // One untimed pass first, as the tapify side does.
  await page.goto(cfg.base + "/", { waitUntil: "domcontentloaded" });
  for (const a of cfg.steps) await operate(page, a);
  for (const lane of ["bare", "observed"]) {
    await page.goto(cfg.base + "/", { waitUntil: "domcontentloaded" });
    const times = [];
    for (const a of cfg.steps) {
      t = process.hrtime.bigint();
      await operate(page, a);
      if (lane === "observed") await observe(page);
      times.push(ms(t));
    }
    out[lane].push(times);
  }
  // What a session costs once the browser is up: a new context and page.
  t = process.hrtime.bigint();
  const fresh = await browser.newContext({ viewport: { width: cfg.viewport[0], height: cfg.viewport[1] } });
  await fresh.newPage();
  out.page.push(ms(t));
  await fresh.close();
  await browser.close();
}
console.log(JSON.stringify(out));
