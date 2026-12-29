// One set of functions for Android, iOS, the web and desktop apps. TAPIFY_TARGET picks which:
//   web · android:<adb serial> · ios:<udid> · desktop (macOS and Windows; desktop:<app> for one that runs)
import { spawn } from "node:child_process";
import type { ChildProcessWithoutNullStreams } from "node:child_process";
import { existsSync } from "node:fs";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { test as nodeTest } from "node:test";
import { fileURLToPath } from "node:url";

/**
 * Text on screen, or `#id`: a resource id on Android, an identifier on iOS and the desktop, a selector on the web.
 * Write `text=#1` for text that looks like a selector.
 */
export type Target = string;
/** Phones know Back and Enter. The web and the desktop take any key name; on the desktop also `Mod+S`: Cmd on macOS, Ctrl on Windows. */
export type Key = "Back" | "Enter" | (string & {});
export type RequestOptions = {
  headers?: Record<string, string>;
  body?: unknown;
  /** Status the answer must have. Default 200. */
  status?: number;
  /** Text the answer must contain. */
  contains?: string;
};
export type Comparison = "=" | "!=" | ">" | ">=" | "<" | "<=" | "contains" | "!contains";
/** Some exist on one platform only (`sms`, `phone`, `overlay`: Android; `tracking`, `speech`, `reminders`: iOS); see the README. */
export type Permission =
  | "camera" | "microphone" | "photos" | "media" | "contacts" | "calendar" | "location" | "location-always" | "motion" | "notifications" | "all"
  | "bluetooth" | "phone" | "sms" | "overlay" | "reminders" | "speech" | "tracking" | (string & {});
/** An emulator's SIM. `number` has 11 digits, `operator` is the network's 5 or 6 digits (`45005`), `country` two small letters. */
export type Sim = { number?: string; carrier?: string; operator?: string; country?: string };
type Json = Record<string, any>;
type Platform = "web" | "android" | "ios" | "desktop";

/** How long to wait for the screen, in ms. */
const TIMEOUT = Number(process.env.TAPIFY_TIMEOUT) || 6000;
const PHONE_KEYS: Record<string, { code: number; name: string }> = { Back: { code: 4, name: "back" }, Enter: { code: 66, name: "enter" } };
/** `#x`, `.x` and `[x]` are selectors; so is anything written `css=…`. All else is text. */
const isSelector = (t: Target) => /^(#[\w-]|\.[A-Za-z_-]|\[[^\]]+\]|css=)/.test(t);

const NUMBER = "-?(?:\\d{1,3}(?:,\\d{3})+|\\d+)(?:\\.\\d+)?";
const AMOUNT = new RegExp(`^[^\\d\\s.-]{0,3}\\s*(${NUMBER})\\s*[^\\d\\s]{0,3}$`);

/** The one number in the text. `0012` is a code, not a number. */
function numberIn(text: string) {
  const all = text.match(new RegExp(NUMBER, "g")) ?? [];
  const digits = AMOUNT.exec(text.trim())?.[1] ?? (all.length === 1 ? all[0] : undefined);
  return digits === undefined || /^-?0\d/.test(digits) ? undefined : Number(digits.replaceAll(",", ""));
}

/** Amounts compare as numbers (`$1,000` = `1000`), all else as text without spaces. */
export function compare(actual: string, op: Comparison, value: string): boolean {
  const squeeze = (s: string) => s.replace(/\s/g, "");
  if (op === "contains") return squeeze(actual).includes(squeeze(value));
  // An element with no readable text proves nothing.
  if (op === "!contains") return !!squeeze(actual) && !squeeze(actual).includes(squeeze(value));
  const x = numberIn(actual);
  const y = AMOUNT.test(value.trim()) ? numberIn(value) : undefined;
  if (op === "=" || op === "!=") return (x !== undefined && y !== undefined ? x === y : squeeze(actual) === squeeze(value)) === (op === "=");
  if (x === undefined || y === undefined) return false;
  return op === ">" ? x > y : op === ">=" ? x >= y : op === "<" ? x < y : x <= y;
}

/** One match is enough, but `!contains` must be true of every element. */
const holds = (held: string[], op: Comparison, value: string) =>
  op === "!contains" ? held.length > 0 && held.every((actual) => compare(actual, op, value)) : held.some((actual) => compare(actual, op, value));

export class App {
  readonly platform: Platform;
  #device: string;
  #child?: ChildProcessWithoutNullStreams;
  #replies?: AsyncIterator<string>;
  #stderr = "";
  #window?: string;

  constructor(target = process.env.TAPIFY_TARGET || "web") {
    const [platform = "", ...rest] = target.split(":");
    this.#device = rest.join(":");
    if (platform !== "web" && platform !== "android" && platform !== "ios" && platform !== "desktop")
      throw new Error(`TAPIFY_TARGET is web, android:<serial>, ios:<udid> or desktop, not ${JSON.stringify(target)}`);
    if ((platform === "android" || platform === "ios") && !this.#device) throw new Error(`Name the device: TAPIFY_TARGET=${platform}:<device>`);
    this.platform = platform;
  }

  /** A URL on the web, a package or bundle id on a phone, a name or path on the desktop. Starts the app fresh. */
  async open(where: string) {
    this.#window = undefined;
    if (this.platform === "desktop") return void (await this.#send({ op: "launch", app: where }));
    if (this.platform === "web") await this.#send({ op: "goto", url: where });
    else await this.#send({ op: "launch", package: where, bundleId: where });
  }

  /** Desktop: from here on, only the window with this title, or part of it. No title: all of the app's. */
  async inWindow(title?: string) {
    this.#only("desktop", "inWindow");
    this.#window = title;
  }

  /** Desktop: picks from the menu bar, such as `File > Save`. */
  async menu(path: string) {
    this.#only("desktop", "menu");
    await this.#send({ op: "menu", path, timeout: TIMEOUT });
  }

  /** Waits for the target, then taps it. Two numbers tap that point. */
  async tap(target: Target): Promise<void>;
  async tap(x: number, y: number): Promise<void>;
  async tap(target: Target | number, y?: number) {
    if (typeof target === "number") await this.#send({ op: "tap", x: target, y });
    else await this.#send({ op: "tapOn", ...this.#by(target), timeout: TIMEOUT });
  }

  /** Taps twice faster than the app can react, as an impatient user does. For the web and Android. */
  async tapTwice(target: Target) {
    if (this.platform !== "web" && this.platform !== "android") throw new Error("tapTwice is for the web and Android");
    await this.#send({ op: "tapOn", ...this.#by(target), times: 2, timeout: TIMEOUT });
  }

  /** Replaces what the field holds. */
  async fill(target: Target, value: string) {
    if (this.#direct) return void (await this.#send({ op: "fill", ...this.#by(target), value, timeout: TIMEOUT }));
    if (this.platform === "ios") {
      // iOS types where the cursor is, so what is there goes first.
      const field = await this.#field(target);
      if (!field) await this.tap(target);
      else await this.#send({ op: "tap", x: field.frame[0] + field.frame[2] * 0.8, y: field.frame[1] + field.frame[3] / 2 });
      const text = "\b".repeat([...String(field?.value ?? "")].length) + value;
      return void (await this.#send({ op: "type", text, timeout: TIMEOUT }));
    }
    await this.tap(target);
    await this.#send({ op: "setText", text: value, timeout: TIMEOUT });
  }

  /** Picks an option by the label the user sees. */
  async select(target: Target, label: string) {
    if (this.#direct) return void (await this.#send({ op: "select", ...this.#by(target), value: label, timeout: TIMEOUT }));
    await this.tap(target);
    await this.tap(label);
  }

  /** Types into whatever has focus. */
  async type(text: string) {
    if (this.platform === "android") await this.#send({ op: "setText", text, append: true, timeout: TIMEOUT });
    else await this.#send({ op: "type", text, timeout: TIMEOUT });
  }

  async press(key: Key) {
    if (this.#direct) return void (await this.#send({ op: "key", key }));
    const known = PHONE_KEYS[key];
    if (!known) throw new Error(`Phones have no ${key} key: use Back or Enter`);
    await this.#send({ op: "key", key: known.name, code: known.code });
  }

  /** Cuts the network, or puts it back: the page's on the web, the whole phone's on Android. It comes back by itself when the test ends. */
  async network(on: boolean) {
    if (this.platform !== "web" && this.platform !== "android") throw new Error("network is for the web and Android");
    await this.#send({ op: "network", on });
  }

  /**
   * Phones: settles a permission of an installed app before it asks. `allow` and `deny` answer for the user, `ask` makes the app ask again.
   * Call it before `open`: the app may be closed. A real iPhone does not take it; use `alert` there.
   */
  async permission(app: string, name: Permission, state: "allow" | "deny" | "ask" = "allow") {
    if (this.platform !== "android" && this.platform !== "ios") throw new Error("permission is for phones");
    await this.#send({ op: "permission", package: app, bundleId: app, name, state });
  }

  /**
   * Changes the SIM and returns it as it is now. On an Android emulator apps read it, and it comes back by itself when the test ends.
   * On an iOS simulator it takes `number` alone, which iOS then suggests in phone number fields, and which stays.
   */
  async sim(change: Sim = {}): Promise<Sim & { state?: string }> {
    if (this.platform !== "android" && this.platform !== "ios") throw new Error("sim is for phones");
    return this.#send({ op: "sim", ...change });
  }

  /** Shows what is further down: one page (80% of the screen), or `amount` in the units `tap(x, y)` takes. */
  async scrollDown(amount?: number) {
    await this.#scroll("down", amount);
  }

  /** Shows what is further up. */
  async scrollUp(amount?: number) {
    await this.#scroll("up", amount);
  }

  /** Scrolls page by page until the target is on screen. Fails when the content ends first. */
  async scrollUntilVisible(target: Target, direction: "down" | "up" = "down") {
    if (!(await this.#send({ op: "scrollTo", ...this.#by(target, false), direction, max: 100 })))
      throw new Error(`Scrolled ${direction} to the end, but never saw: ${target}`);
  }

  /** The text (or part of it) or the element must be on screen. Waits for it. */
  async expectVisible(target: Target) {
    if (!(await this.#until(async () => !!(await this.#find(target))))) throw new Error(`Expected on screen, but missing: ${target}`);
  }

  /** The target must not be on screen. Waits for it to go. */
  async expectHidden(target: Target) {
    if (this.platform === "android") await this.#send({ op: "settle", quiet: 500, max: 10_000 });
    if (!(await this.#until(async () => !(await this.#find(target))))) throw new Error(`Expected gone, but still on screen: ${target}`);
  }

  /** What the element holds must compare true: `expectValue("#total", ">=", "1,000")`. Waits for it. */
  async expectValue(target: Target, op: Comparison, value: string) {
    let held: string[] = [];
    if (!(await this.#until(async () => holds((held = await this.#held(target)), op, value))))
      throw new Error(held.length ? `Expected ${target} ${op} ${JSON.stringify(value)}, but it holds ${JSON.stringify(held.at(-1))}` : `Expected ${target} ${op} ${JSON.stringify(value)}, but it is missing`);
  }

  /** Whether the target is on screen, for an `if`. Gives it `seconds` to show up. */
  async isVisible(target: Target, seconds = 3) {
    return this.#until(async () => !!(await this.#find(target)), seconds * 1000);
  }

  /** Whether what the element holds compares true, for an `if`. Gives it `seconds` to get there. */
  async hasValue(target: Target, op: Comparison, value: string, seconds = 3) {
    return this.#until(async () => holds(await this.#held(target), op, value), seconds * 1000);
  }

  /** Lets time pass. Everything else waits for the screen by itself. */
  async wait(seconds: number) {
    if (!(seconds > 0)) throw new Error(`Wait for a positive time, not ${seconds}`);
    await sleep(seconds * 1000);
  }

  /** Phones: presses a button of the native alert or permission dialog in front, once it says `saying`, and waits for it to close. */
  async alert(button: string, saying = "") {
    if (this.platform !== "android" && this.platform !== "ios") throw new Error(`alert is for phones, not ${this.platform}`);
    const seen = await this.#send({ op: "alert", timeout: TIMEOUT });
    if (!seen) throw new Error("No alert is showing");
    const squeeze = (s: string) => s.replace(/\s/g, "").replaceAll("’", "'");
    const says = seen.texts.join(" ") || seen.title;
    if (!squeeze(says).includes(squeeze(saying))) throw new Error(`Expected an alert saying ${JSON.stringify(saying)}, but it says ${JSON.stringify(says)}`);
    await this.#send({ op: "alert", button, timeout: 1000 });
  }

  /** Calls an API and checks the answer. Needs no device. */
  async request(method: string, url: string, { headers, body, status = 200, contains }: RequestOptions = {}) {
    const json = body !== undefined && typeof body !== "string";
    const answer = await fetch(url, {
      method,
      headers: { ...(json && { "content-type": "application/json" }), ...headers },
      body: json ? JSON.stringify(body) : (body as string | undefined),
      redirect: "manual",
      signal: AbortSignal.timeout(10_000),
    });
    const text = await answer.text();
    if (answer.status !== status) throw new Error(`${method} ${url} answered ${answer.status}, not ${status}: ${text.slice(0, 600)}`);
    if (contains && !text.includes(contains)) throw new Error(`${method} ${url} has no ${JSON.stringify(contains)}: ${text.slice(0, 600)}`);
    return text;
  }

  /** Lets go of the device. `test` does this for you. */
  async close() {
    const child = this.#child;
    this.#child = undefined;
    if (!child || child.exitCode !== null) return;
    const gone = new Promise((resolve) => child.once("exit", resolve));
    child.stdin.end(); // on Android it now puts the network and the SIM back, which takes seconds
    if (!(await Promise.race([gone.then(() => true), sleep(60_000, false, { ref: false })]))) child.kill();
  }

  /** Phones do these in steps; the others have an op for each. */
  get #direct() {
    return this.platform === "web" || this.platform === "desktop";
  }

  #only(platform: Platform, what: string) {
    if (this.platform !== platform) throw new Error(`${what} is for ${platform} targets, not ${this.platform}`);
  }

  /** `exact` matters only for text: checks take a part of it, taps want all of it. */
  #by(target: Target, exact = true): Json {
    if (isSelector(target)) {
      const id = target.replace(/^css=/, "");
      if (this.platform === "web") return { selector: id };
      const name = id.replace(/^#/, "");
      if (this.platform === "desktop") {
        if (!id.startsWith("#")) throw new Error(`Desktop apps have #id, not ${target}`);
        return { id: name };
      }
      return this.platform === "ios" ? { text: name } : { id: name.slice(name.lastIndexOf("/") + 1) };
    }
    target = target.replace(/^text=/, "");
    if (this.platform === "android" && !exact) {
      // The Android agent has no "contains", but takes a regex for the whole text.
      const part = target.trim().split(/\s+/).map((w) => w.replace(/[\\^$.*+?()[\]{}|]/g, "\\$&")).join("\\s+");
      return { text: `(?i).*${part}.*` };
    }
    return { text: target, exact };
  }

  async #scroll(direction: "down" | "up", amount?: number) {
    if (amount !== undefined && !(amount > 0)) throw new Error(`Scroll by a positive amount, not ${amount}`);
    await this.#send({ op: "scroll", direction, amount });
  }

  #find(target: Target): Promise<Json | null> {
    return this.#send({ op: "find", ...this.#by(target, false), timeout: 0 });
  }

  /** On iOS a field shares its name with its label and icon, so ask for a field by type. */
  async #field(target: Target): Promise<Json | null> {
    for (const type of ["TextField", "SecureTextField", "SearchField", "TextView"]) {
      const node = await this.#send({ op: "find", ...this.#by(target), type, timeout: 0 });
      if (node) return node;
    }
    return null;
  }

  async #held(target: Target): Promise<string[]> {
    const node = this.platform === "ios" ? await this.#field(target) : await this.#find(target);
    if (!node) return [];
    if (this.platform === "android") return [node.text];
    if (this.platform === "ios") return [String(node.value ?? "")];
    if (this.platform === "desktop") return [node.value || node.text];
    return [node.fieldValue, node.fieldLabel].filter((v) => typeof v === "string");
  }

  async #until(probe: () => Promise<boolean>, timeout = TIMEOUT) {
    const end = Date.now() + timeout;
    for (;;) {
      if (await probe()) return true;
      if (Date.now() >= end) return false;
      await sleep(50);
    }
  }

  #start() {
    const built = fileURLToPath(new URL("../target/release/tapify", import.meta.url));
    const bin = process.env.TAPIFY_BIN || (existsSync(built) ? built : "tapify");
    const pick = { web: ["--web"], android: ["--serial", this.#device], ios: ["--udid", this.#device], desktop: ["--desktop", ...(this.#device ? ["--app", this.#device] : [])] }[this.platform];
    const child = spawn(bin, [...pick, "stdio"]);
    this.#child = child;
    child.stderr.on("data", (d) => (this.#stderr = (this.#stderr + d).slice(-2000)));
    child.on("error", (e) => (this.#stderr = `${bin}: ${e.message}`));
    child.stdin.on("error", () => {}); // it quit; the missing reply says so
    this.#replies = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  }

  async #send(op: Json): Promise<any> {
    if (!this.#child) this.#start();
    if (this.#window !== undefined) op = { ...op, window: this.#window };
    this.#child!.stdin.write(JSON.stringify(op) + "\n");
    const { value: line, done } = await this.#replies!.next();
    if (done) throw new Error(`tapify stopped: ${this.#stderr.trim()}`);
    const reply = JSON.parse(line);
    if (reply.error) throw new Error(`${op.op} ${op.text ?? op.selector ?? op.id ?? ""}: ${reply.error}`);
    // Phones and the desktop answer { ok, value }. The web answers the value itself, or { value, us } when it is not an object.
    return this.platform !== "web" || "value" in reply ? reply.value : reply;
  }
}

/** A `node:test` test with an app that is released afterwards, pass or fail. */
export function test(name: string, run: (app: App) => Promise<void>) {
  return nodeTest(name, async () => {
    const app = new App();
    try {
      await run(app);
    } finally {
      await app.close();
    }
  });
}
