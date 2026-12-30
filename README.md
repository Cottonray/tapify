# tapify — one Rust test driver for Android, iOS, the web and desktop apps

A general-purpose driver that takes the place of both Appium and Playwright. Pick a target (`--serial` · `--web` ·
`--udid` · `--desktop`) and send the same JSON ops (`tapOn` · `find` · `setText` · `dump` …). It is all Rust.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/benchmark-dark.svg">
    <img src="assets/benchmark-light.svg" alt="Bar chart: the same scenario takes tapify 3.1 s against 9.0 s with Appium on Android, 97 ms against 263 ms with Playwright on the web, 4.8 s against 11.0 s with Appium on an iOS simulator, and 6.8 s against 17.1 s with WebDriverAgent on an iPhone" width="860">
  </picture>
</p>

| Target | How to pick it | Replaces | Status |
|---|---|---|---|
| Android | `--serial <adb serial>` | Appium + UiAutomator2 | works — scenario **2.9x**, session start **9x** |
| Web (Chrome) | `--web` | Playwright | works — scenario **2.7x**, **3.9x** when observing after every action |
| iOS | `--udid <simulator or device>` | Appium + XCUITest | works — simulator scenario **2.3x** (session start 1.6x) · real device over Wi-Fi scenario **2.5x** (session start 0.6x) |
| macOS and Windows apps | `--desktop --app <name>` | agent-desktop | works — scenario **4.2x**, **5.2x** when observing after every action on macOS; not compared on Windows |

**The goal is to be at least 2x faster than Appium and Playwright.** `bench`, which runs the same scenario both ways,
is the yardstick, and changes that drop below 2x do not go in. Android: [Measurements](#measurements), web:
[Web measurements](#web-measurements), iOS: [iOS measurements](#ios-measurements),
desktop: [Desktop measurements](#desktop-measurements).

# Install

```sh
curl -fsSL https://raw.githubusercontent.com/Cottonray/tapify/main/install.sh | sh
```

On Windows, unpack `tapify-x86_64-pc-windows-msvc.zip` from the [releases](https://github.com/Cottonray/tapify/releases).

Prebuilt for macOS and Linux (x86_64 and arm64), with the Android agent and the iOS runner included. The command goes to
`~/.local/bin`; set `TAPIFY_INSTALL_DIR` to change that. No Rust is needed. What each target needs:

| Target | Needs | First command |
|---|---|---|
| Web | Chrome | `echo '[{"op":"goto","url":"https://example.com"},{"op":"observe"}]' \| tapify --web run -` |
| Android | `adb` | `tapify --serial emulator-5554 start` |
| iOS | a Mac with Xcode | `tapify --udid <udid> start` |
| Desktop apps | macOS: the Accessibility permission. Windows: a logged-on session | `tapify --desktop apps` |

To build from source instead:

```sh
rustup target add aarch64-linux-android x86_64-linux-android
cargo xtask agent      # the Android agent, both ABIs; NDK from ANDROID_NDK_HOME or $ANDROID_HOME/ndk
cargo build --release -p tapify      # target/release/tapify
```

# One test API for every target

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/architecture-dark.svg">
    <img src="assets/architecture-light.svg" alt="One test script drives Android, Chrome and iOS through the tapify binary" width="860">
  </picture>
</p>

`js/index.ts` is a small TypeScript client on top of `stdio`. The same functions work on Android, iOS, the web, desktop
apps and plain HTTP APIs, so a test does not change with the target. It has no dependencies and runs on Node 22.18+.

```ts
import { test } from "tapify";

test("transfer", async (app) => {
  await app.open("https://bank.test/transfer"); // a package name on Android, a bundle id on iOS
  await app.fill("#amount", "1000");
  await app.tap("Transfer");
  await app.expectVisible("Transfer complete");
});
```

```bash
TAPIFY_TARGET=web node --test transfer.test.ts   # or android:<serial>, ios:<udid>, desktop
```

| Function | What it does |
|---|---|
| `open(address)` | starts an app, or opens a URL |
| `tap(target)` · `tap(x, y)` | waits for the target, then taps it |
| `fill(target, value)` · `type(value)` | replaces a field's value · types into the focused field |
| `select(target, option)` | picks from a `<select>` on the web, a pop-up list or combo box on the desktop |
| `press(key)` | `"Enter"` or `"Back"`; on the web and the desktop any key name, such as `"Mod+S"` (Cmd on macOS, Ctrl on Windows) |
| `isVisible(target, seconds)` · `hasValue(target, op, value, seconds)` | answers true or false for an `if`, after giving the screen that long (default 3) |
| `wait(seconds)` | lets time pass |
| `alert(button, saying)` | phones only: presses a button of the native alert or permission dialog in front, optionally only when it says that |
| `permission(app, name, "allow" \| "deny" \| "ask")` | phones only: settles a permission before the app asks (see [Android](#usage) and [iOS](#permissions)); call it before `open` |
| `sim({ number, carrier, operator, country })` | emulators and simulators only: the phone number and, on Android, the carrier. Comes back by itself on Android when the test ends |
| `inWindow(title)` · `menu("File > Save")` | desktop only: keeps to one window · picks from the menu bar |
| `scrollDown(amount?)` · `scrollUp(amount?)` | scrolls one page (80% of the screen), or by `amount` |
| `tapTwice(target)` | taps twice faster than the app can react, to check that a button counts once; web and Android |
| `network(on)` | cuts the network (`false`) or puts it back: the page's on the web, the whole phone's on Android; comes back by itself when the test ends |
| `scrollUntilVisible(target, "down" \| "up")` | scrolls page by page until the target is on screen (down unless told); fails when the content ends first |
| `expectVisible(target)` · `expectHidden(…)` | the text or element must be on screen, or gone; waits for it |
| `expectValue(target, op, value)` | what the element holds must compare true: `=` `!=` `>` `>=` `<` `<=` `contains`. Amounts compare as numbers, so `$1,000` = `1000` |
| `request(method, url, options)` | calls an API; checks `status` and `contains` |

A target is the text on screen, or a selector when it looks like one: `#id`, `.class`, `[attr]` or `css=…`. Prefix
`text=` to look for text that looks like a selector. Taps match the whole text; `see` matches part of it, ignoring case.
`TAPIFY_BIN` names the binary and `TAPIFY_TIMEOUT` the wait in ms (default 6000).

# Android

## How it works

```
host: tapify ──adb forward──▶ device: @tapify-agent (abstract unix socket)
                                            │
            app_process -cp boot.dex tapify.Boot  libtapify_agent.so
                                            │  System.load → Java_tapify_Boot_run
                                            ▼
                                  Rust agent (jni-sys) ── UiAutomation
```

- **`dexgen`**: writes one 576-byte dex directly from Rust: a single class `tapify.Boot` with `main(String[])`, which
  `System.load`s the agent `.so` and calls the native `run`. `cli/build.rs` generates it at build time and embeds it
  in the binary, so no Java tooling is needed. If `dexdump` is available, a test (`dexdump_accepts_it`) runs the same
  structural checks the runtime does.
- **`agent`**: an Android `cdylib`. `app_process` sets up the whole runtime (the same path as `uiautomator` and
  scrcpy), so the agent only prepares the main Looper, attaches to `UiAutomation` **once** and serves requests,
  one JSON line each way.
- **`cli`** (`tapify`): pushes and starts the agent (`start`), sends requests (`call`), compares with Appium (`bench`).
- **`xtask`**: finds the NDK and builds the agent.

## Why it is fast

| | Appium (UiAutomator2) | Rust agent |
|---|---|---|
| Request path | client → Appium (Node) HTTP → adb forward → UiAutomator2 server on the device, HTTP | host → adb forward → one JSON line on a device socket |
| Before a find | `waitForIdle` every time (until the screen is quiet for 500ms) | no wait; reads the cached tree directly (0.5ms) |
| Tap + find | find and click are two HTTP calls, and up to four UiSelectors for the same text | one `tapOn` |
| Session | check and start the server apk | start `app_process` |

Reading fast is paid for with a correctness check. Right before an action (tap, key, swipe, input) the agent takes a
**screen fingerprint** (a hash of the visible nodes' text, ids, positions and checked/selected/focused state, and
whether the keyboard is up). After
the action it polls every 10ms until the fingerprint changes (up to 1.5s), then waits for 30ms of quiet. A tap that
opens a screen keeps the old screen up while the new one is slow to appear; without this the next find could match the
same text on the screen that is leaving. A tap that changes nothing pays that 1.5s once.

**Window animations are waited for only before a touch.** `UiAutomation.injectInputEvent(event, sync)` holds on until every
window animation is over, also after the finger is up, so on a phone with its default settings a back press alone took
0.6 to 1.0s. The agent uses the variant that does not (Android 11 and later); the next find reads the new screen while it
is still moving. A touch does need the screen at rest: while a window slides in, Android reports all its nodes off by one
fixed amount (80px of 1080, for 0.4s), and the old order, find first and then wait inside the tap, pressed beside small
buttons. So `tapOn` waits for the animations first, then asks the app itself where the node is, not the cache, and looks
again if a view around it that is as wide as the screen does not start at its edge. A `tap` or `swipe` by coordinates waits for the
animations too.

Text matching follows Maestro's rules: text or content description equal, or a regex that
matches **the whole** string. Input goes in with `ACTION_SET_TEXT`, so any language goes in as is.

## Usage

```bash
# One op per line in, one reply per line out (for a long-running runner). Starts the agent, and
# stops it when input ends, so the device's UiAutomation slot is free again.
tapify --serial emulator-5560 stdio

# Always name the device, so nothing lands on a phone that happens to be plugged in
tapify --serial emulator-5560 start
tapify --serial emulator-5560 call '{"op":"tapOn","text":"Network & internet"}'
tapify --serial emulator-5560 stop
```

| op | arguments | reply |
|---|---|---|
| `ping` | | agent version |
| `dump` | | `UiNode[]`, text, ids, bounds and state of every visible node; an input also gives its `hint`, what it shows while it is empty, and a picture or icon gives `image` |
| `find` | `text` or `id`, `timeout` (ms, default 0) | first match, one in the open before a covered one, or `null` |
| `tapOn` | `text` or `id`, `timeout` (default 5000); `times` (default 1) to tap again before the app can react | the node tapped; error if none, or if it is still covered |
| `tap` | `x`, `y` | |
| `swipe` | `from:[x,y]`, `to:[x,y]`, `ms` | |
| `longPress` | `text` or `id`, or `x` and `y`; `ms` (default 600) | |
| `alert` | `button` (its name, or its position from 0), `timeout` (default 5000) | the dialog in front: `title` · `texts` · `buttons` · `package`, or `null` once the time runs out. With `button`, presses it and waits for the dialog to leave (`pressed`); error if there is no dialog or no such button |
| `permission` | `bundleId`, `name`, `state` (`allow` · `deny` · `ask`) | simulators only: settles a permission before the app asks, and closes the app. See below |
| `apps` | – | simulators only: the installed apps and Safari, as `[{id, name}]` |
| `sim` | `number` | simulators only: the number on the owner's contact card, which iOS suggests in phone number fields; without `number`, only reads it. It stays. An app cannot read the number itself, nor, since iOS 16.4, the carrier |
| `scroll` | `direction` (`down` · `up`), `amount` (px, default 80% of the screen) | |
| `scrollTo` | `text` or `id`, `direction` (`down` · `up`), `max` pages (default 20) | the node, or `null` once the content stops moving |
| `focused` | | the node with input focus, or `null` |
| `app` | | package in front |
| `launch` | `package`, `clear` (wipe its data first) | starts it fresh; returns when it is in front |
| `terminate` | `package` | |
| `setText` | `text`, `append` (default false), `timeout` | replaces the focused field, or adds to it; waits for a field to appear |
| `key` | `code` (Android keycode, 4 = back) | |
| `network` | `on` (`false` · `true`) | cuts the device off every network (airplane mode, Android 11 or later), or puts it back; returns once it is so. Undone by `stop`, at the end of `stdio`, and by the next `stop` or `stdio` if this one was killed. Refused for a device adb reaches over the network |
| `permission` | `package`, `name`, `state` (`allow` · `deny` · `ask`) | settles a permission before the app asks. `name`: `camera` · `microphone` · `photos` · `media` · `contacts` · `calendar` · `location` · `location-always` · `motion` · `bluetooth` · `notifications` · `phone` · `sms` · `overlay` (drawing over other apps) · `all` the app declares, or a full name such as `android.permission.BODY_SENSORS`. `deny` is "don't ask again": the app may ask, and nothing comes up. Taking one away closes the app. Returns what was set; error if the app does not declare it |
| `sim` | any of `number` (11 digits), `carrier`, `operator` (`45005`), `country` (`kr`) | emulators only: changes the SIM apps see and returns it with its `state`; with nothing given, only reads it. Undone like `network`. A new number takes 5 to 20 s, since Android's phone service has to read the SIM again |
| `settle` | `quiet`, `max` | |
| `quit` | | the agent releases UiAutomation and exits |

Replies on the device socket carry `us` (microseconds spent inside the agent). `stdio` answers
`{"ok":true,"value":…}` or `{"ok":false,"error":…}`.

`text` also matches as a regex. **Checks should pass `"exact":true`**: as a regex `1.000` matches `1,000` too.

A permission request ignores touches for a moment after it shows up (4 of 10 presses were lost). `tapOn` and `alert`
press its buttons until it leaves (105 of 105); nothing else is ever pressed twice unasked. A straight apostrophe matches the
curly one in "Don’t allow".

`launch`, `terminate`, `network`, `permission` and `sim` run through adb on the host, so they work in `call` and `stdio`, not on the device socket.

`sim` needs an emulator image without Google Play, which has the root it uses; the number also needs the emulator's console,
so the serial must be `emulator-<port>`. Apps get the number with a `+` in front (`+01012345678`): that is how Android reads
this SIM. `SubscriptionInfo` keeps the carrier the emulator was built with, while `TelephonyManager` gives the new one, and
airplane mode (`network`) brings the old network name back. A real phone's number is in its SIM card and is not touched.

To ship the binary without this checkout, put the agents next to it as `agent/<abi>/libtapify_agent.so`
(`arm64-v8a`, `x86_64`). A static Linux build needs no container:
`CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --release -p tapify --target x86_64-unknown-linux-musl`.

**Covered nodes.** Android calls a node visible even when a popup hides all of it, so `dump` and `find` mark such
nodes `"covered": true` and `tapOn` does not touch them: the tap would land on the popup. A node counts as covered when
something drawn later, that takes touches, lies over all of it. Inside a web page and in Compose the drawing order is not
reported, so nothing there is marked as covered by its own page.

**Web pages inside an app.** Nodes a WebView draws carry `"web": true`, the WebView itself included, so a test can tell a
native screen from a web page shown in the app.

**Only one UiAutomation can attach per device.** While the agent runs, Appium, Maestro and `uiautomator dump` cannot
attach, and the other way round. `stop` before using another tool. `bench` keeps this order itself.

## Measurements

`tapify --serial <id> --rounds N bench` runs the same scenario (Settings: enter and leave two screens, read the screen
tree, type into the search field, back twice) on the same device through Appium and through Rust. The Appium
side sends the calls a plain Appium runner sends for each step, with default settings
(Appium 2.19.0 + UiAutomator2 4.2.3, same capabilities). Each round relaunches Settings; that reset is not timed.
Animations are off.

Re-measured 2026-12-16 (Apple M3 Pro, same emulator, 5 rounds): scenario total Appium
9,006ms · tapify 3,141ms · **2.9x**; session start 2,901ms · 321ms · **9.0x**. The first measurement, 2026-12-15:

2026-12-15, Mac (Apple Silicon) emulator, Android 16 (API 36) arm64, per-step medians:

| Run | Appium | Rust | Ratio |
|---|---|---|---|
| 1st — 5 rounds, 80ms quiet | 8,882ms | 3,157ms | **2.8x** |
| 2nd — 10 rounds, 30ms quiet | 12,368ms | 3,074ms | **4.0x** |
| Session start (1st / 2nd) | 1,773 / 1,700ms | 358 / 198ms | **5.0x / 8.6x** |
| Reading the screen tree (2nd) | 784ms | 4.9ms | 160x |

Appium's numbers swung a lot between the two runs; Rust's barely moved. A single back press is slower in Rust
(≈300ms vs 130–300ms) because Rust waits until the screen has actually changed, while Appium pays that wait as 500ms
on the next find. That is why the comparison is on the scenario total, not on single steps.

2026-12-21, Linux x86_64 emulator, Android 14 (API 34), Appium in the same container, 3 rounds: scenario total Appium
9,199ms · tapify 3,187ms · **2.9x**; session start 3,622ms · 220ms · **16.5x**. That screen is 720x1600 at density 320,
where Settings opens with "Display" below the fold and the bench stops with `tapOn Display: not found`. It ran at
`wm density 240`, for both sides.

2026-12-30, 0.6.16 against 0.6.17 without Appium, same Mac (M3 Ultra) and emulator (Android 14, arm64), the steps of `bench`,
two alternating runs of 5 rounds each, sums of the step medians:

| | 0.6.16 | 0.6.17 |
|---|---|---|
| Animations on (the default), up to the search field | 2,777 / 3,648ms | 1,666 / 1,879ms |
| Animations on, whole scenario | fails: the search field refuses the text | 3,338 / 3,588ms |
| Animations off, whole scenario | 2,074 / 1,967ms | 1,618 / 1,659ms |
| Animations on, a small button tapped while its screen slides in | 25 of 28 | 40 of 40 |

The check before a tap is not free: on a screen already at rest a `tapOn` takes about 30ms longer than before (64 → 98ms on
a web page).

## Not there yet

- Speaking the adb protocol directly instead of calling the `adb` binary.

# Web

## How it works

```
tapify ──WebSocket(CDP)──▶ Chrome (headless) ── one browser context per page
                              └ window.__tapify (find · wait · observe inside the page)
```

- Talks Chrome DevTools Protocol directly, without Playwright. The one dependency is `tungstenite` (synchronous
  WebSocket).
- Chrome starts with **exactly the switches Playwright 1.63 uses**. By default it uses the
  `chromium_headless_shell` Playwright downloaded, else an installed Chrome (override with `--chrome` ·
  `TAPIFY_CHROME`).
- A session is one browser context (Playwright's `newContext` + `newPage`). New pages attach themselves and stay paused
  until set up (`setAutoAttach` + `waitForDebuggerOnStart`). Closing the page closes its context.

## Why it is fast

| | Playwright | tapify |
|---|---|---|
| Waiting | the client round-trips per check (visible · stable · not covered · enabled) | the same checks run **inside the page** every 10ms; one round trip |
| Click | mouse move, down and up, each awaited | all three **sent at once**, replies collected together |
| After a click | waits for a navigation it started to commit before the next action | does not wait; the next find waits until it finds its target on the new page, with the same result |
| Observe (`url`, title, outline, elements) | four calls: `url` · `title` · `ariaSnapshot` · `evaluateAll` | one evaluate |
| New session | waits for a renderer to start (about 30ms) | keeps a **spare page** ready while idle (`prepare_spare`) |

Matching follows Playwright's `getByText`: the whitespace-collapsed text is equal (`exact`, the default) or contains the
text ignoring case (the text of `assert`); of the matches, the first visible innermost element wins. A click goes only
to an element that is visible, enabled, on screen (scrolled to the middle otherwise) and on top at that point.

## Usage

```bash
# A list of ops in order; stops at the first failure
echo '[{"op":"goto","url":"https://example.com"},{"op":"assert","text":"documentation examples"},
      {"op":"tapOn","text":"Learn more"},{"op":"assert","text":"Example Domains"}]' \
  | tapify --web run -

# One op per line in, one reply per line out (for a long-running runner)
tapify --web --viewport 1100x720 stdio
```

| op | arguments | reply |
|---|---|---|
| `goto` | `url`, `timeout` (default 30000) | waits for DOMContentLoaded |
| `find` | `text` (+`exact`) · `id` · `selector`, `timeout` (default 0) | first match, or `null` |
| `tapOn` (`click`) | as above, `timeout` (default 5000); `times` (default 1) to click again before the page can react | the element clicked; error if none |
| `tap` | `x`, `y` | |
| `fill` | as above + `value` | clears the field and puts the value in |
| `setText` | `text` | replaces the focused field's content (same meaning as on Android) |
| `type` | `value` | types into whatever has focus |
| `network` | `on` (`false` · `true`) | cuts the page off the network, or puts it back; other pages keep theirs |
| `key` | `key` (`Enter` · `Tab` · `Escape` · arrows · a single character …; `Back` goes back in history) | |
| `select` | target as `tapOn`, `value` (option value or label) | picks an option of a `<select>` |
| `scroll` | `direction` (`down` · `up`), `amount` (px, default 80% of the viewport height) | turns the wheel at the middle of the screen |
| `scrollTo` | target as `find`, `direction`, `max` pages (default 20) | the element, or `null` once the content stops moving |
| `assert` | `text` (contains) · `selector`, `present` (default true), `timeout` (default 6000) | |
| `observe` (`dump`) | | the state of the page (`url` · `title` · `tree` · `elements`) |
| `screenshot` | | `png` (base64) |

Replies carry `us` (microseconds spent).

**What "visible" means** (2026-12-17). `assert` · `find` look at the screen **as it is now**, as on Android and iOS:
the box has to overlap the viewport and every clipping ancestor (`overflow` hidden · clip · auto · scroll). Playwright
only asks for a box, so a closed drawer pushed off screen (`fixed` + `transform`), a carousel slide parked beside an
`overflow:hidden` track, or a menu item scrolled 840px up counted as visible and an `assert` passed on something no one
could see. `tapOn` · `fill` still accept anything the user could scroll to, scroll it
in, then act. To check text further down, `scroll` first (or `tapOn` it).

## Web measurements

`tapify --web bench --playwright <folder that has node_modules/playwright>` runs the same scenario (follow a link ·
check · come back · open a hidden form · fill two fields · submit with Enter · check the result · type into a memo
field · scroll · go to a URL · check) through Playwright and through tapify, with the same Chrome binary, the same
switches and the same viewport. The Playwright side makes the usual locator calls for each
action ([bench/playwright-web.mjs](bench/playwright-web.mjs)). Pages come
from a small server the bench starts (two pages of 150 and 300 transaction rows). Each browser first does one untimed
warm-up lap. "+ observe" means observing after every action, as a recording or AI-driven runner does.

2026-12-16, Apple M3 Pro, HeadlessChrome 160.0.8195.19, Playwright 1.63.0, 10 rounds, 1100×720, per-step medians (ms):

| Step | Playwright | tapify | Ratio | Playwright + observe | tapify + observe | Ratio |
|---|---:|---:|---:|---:|---:|---:|
| click link (accounts) | 45.6 | 3.8 | 11.8 | 82.6 | 9.0 | 9.2 |
| check (transactions) | 12.9 | 15.6 | 0.8 | 16.0 | 14.0 | 1.1 |
| click link (home) | 37.6 | 2.4 | 16.0 | 62.0 | 8.8 | 7.1 |
| click button (transfer) | 29.8 | 14.6 | 2.0 | 28.3 | 2.7 | 10.4 |
| check (recipient) | 1.5 | 0.8 | 1.9 | 14.1 | 1.2 | 11.6 |
| fill #to | 2.0 | 0.6 | 3.3 | 14.0 | 1.6 | 8.7 |
| fill #amount | 1.5 | 0.5 | 2.9 | 13.7 | 1.4 | 9.6 |
| Enter | 0.4 | 0.2 | 1.9 | 12.7 | 1.1 | 11.4 |
| check (transfer done; the page shows it 30ms later) | 76.3 | 32.8 | 2.3 | 36.1 | 33.9 | 1.1 |
| click #memo | 18.6 | 0.9 | 21.4 | 23.4 | 1.7 | 13.8 |
| type text | 0.6 | 0.3 | 2.1 | 11.7 | 1.3 | 9.4 |
| scroll | 17.1 | 9.3 | 1.8 | 20.3 | 5.0 | 4.1 |
| go to URL | 6.2 | 4.2 | 1.5 | 39.8 | 16.3 | 2.4 |
| check (balance) | 12.5 | 10.9 | 1.2 | 15.8 | 3.1 | 5.1 |
| **scenario total** | **262.6** | **96.9** | **2.71** | **390.7** | **101.1** | **3.86** |
| browser start + first page | 98.8 | 107.5 | 0.9 | | | |
| new session on a running browser (spare page ready) | 28.2 | 0.00 | ≫ | | | |
| new session on a running browser (no spare page) | 28.2 | 37.2 | 0.8 | | | |

- Clicks that navigate differ most, because Playwright waits for the navigation to commit; in tapify that wait moves
  to the next check (why "check (transactions)" is 0.8x). Hence **compare totals**, not single steps.
- **Browser start is a tie.** Most of it is the ~80ms it takes the Chrome process to come up, which no driver can
  shave. A runner starts the browser once and opens a page per session, so the wait it really sees is the "new session"
  row.
- **A new session without a spare page is still 0.8x.** That is renderer start-up, which the spare page hides. Calling
  `prepare_spare` between sessions is up to the caller.

# iOS

## How it works

`ios/TapifyAgent` is one XCUITest that never finishes (one Objective-C file plus a hand-written minimal Xcode
project). Started with `xcodebuild test-without-building`, it listens on a port and speaks **the same protocol** as
the Android agent (one JSON request per line, one reply per line). The port is derived from the UDID, so several
simulators or devices can each have their own agent.

**Simulator**: it shares the Mac's loopback, so the CLI dials `127.0.0.1` directly; no port forward needed.

**Real device**: the CLI connects over the CoreDevice tunnel Xcode keeps to a paired phone (one IPv6 address, over USB
or Wi-Fi alike). It asks `devicectl` for the tunnel address and dials the same port there, so neither a usbmux port
forward nor a cable is needed (measured round trip: 15ms over Wi-Fi). On a device the agent listens on every
interface but **only accepts peers on loopback or a ULA address (`fd00::/8`, which is what tunnel addresses are)** and
hangs up on anyone else (the phone's Wi-Fi LAN). Device builds are signed with `TAPIFY_TEAM` (your Apple team ID — the
OU of your Apple Development certificate); Xcode fetches the provisioning profile itself (`-allowProvisioningUpdates`,
with the account signed in to Xcode). The phone must be unlocked; if it is locked, `start` prints
"waiting for … to be unlocked" and waits. The "Automation Running" banner shown during a test is drawn by iOS (the
same happens with WebDriverAgent).

`start` runs `xcodebuild build-for-testing` first when the build is older than the sources (output in `target/ios`
for simulators, `target/ios-device` for devices). **There is one XCTest UI session per simulator or device.** While the
agent runs, WebDriverAgent (Appium) cannot attach, and the other way round. `stop` before using another tool; `bench`
keeps this order itself.

## Why it is fast

- **One hop.** tapify → agent. Appium crosses HTTP twice: client → Appium (node) → WebDriverAgent.
- **Waiting happens inside the agent.** A find walks one snapshot of the app in memory and, if nothing matches, pauses
  50ms and takes another. Appium's client re-sends the find every 250ms. (Snapshotting back to back keeps the app's
  main thread busy answering and makes the awaited screen appear later — the Accessibility screen went from 1.6s to
  1.0s with the pause.)
- **A tap does not wait for the app to go idle.** Touches go straight to XCTest's event synthesizer (the same private
  classes WebDriverAgent uses). The default tap in XCTest and WebDriverAgent waits until every animation in the app has
  stopped; tapify returns once the 10ms touch is out and leaves waiting for the new screen to the next find. Each event
  waits for the previous one to complete, so events never overlap.
- **The tree is asked for directly.** `-snapshotWithError:` spends 18ms around a request that takes 33 (167 elements), so
  the agent makes the same request to XCTest's accessibility client itself, and falls back to the public call when an
  Xcode names it differently.
- **In exchange, `tapOn` checks the target is still.** It asks for the frame of that one element (0.4ms) until it has
  stayed within 4pt, so a screen still sliding in is not tapped at a stale spot (we hit this: right after launch
  Settings inserts a row and the list drops 87pt). It does not wait for the sub-point tail of a spring animation. 50ms
  of rest is enough on a screen nobody has touched for a second; after an input, or when the element had to be waited
  for, it takes 120ms, because an app drops touches for a moment after a transition (Settings' search bar never took a
  tap after 50ms).
- **Typing also goes through the synthesizer,** at 60 characters per second (WebDriverAgent's default). XCTest's
  `typeText:` was several times slower.
- **It steps around floating bars.** iOS 26 Settings has a search bar floating at the bottom of the screen, and it
  takes touches about 30pt beyond its drawn outline. Tapping the middle of a row half under it (General, on the phone)
  does nothing — XCTest's hit test (`hitPoint:`) still says "hittable", and both XCTest's own coordinate tap and
  WebDriverAgent's click miss the same way (measured). So `tapOn` finds search fields, tab bars and toolbars in the
  snapshot (skipping screen-sized toolbar containers), and when the target is within 32pt above or below one, it taps
  the part of the target clear of it; if less than 8pt is clear, it drags the list so the target is near the middle
  and looks again.

## Usage

```bash
# Needs Xcode. Boot simulators first (xcrun simctl boot <udid>).
# For a device, use its UDID from `xcrun devicectl list devices` and give a signing team: export TAPIFY_TEAM=<team ID>
tapify --udid <udid> start --app com.apple.Preferences   # builds the first time: tens of seconds
tapify --udid <udid> call '{"op":"tapOn","text":"General"}'
tapify --udid <udid> stop
```

| op | arguments | reply |
|---|---|---|
| `ping` | | `pong` |
| `app` · `activate` · `launch` | `bundleId` | sets the app to drive. `activate` brings it to the front (launching it if needed); `launch` starts it fresh |
| `find` | `text`, `exact` (default true), `type` (e.g. `SearchField`), `timeout` (ms, default 10000) | first visible match, or `null` |
| `tapOn` | as `find` | the element tapped; error if none |
| `tap` | `x`, `y` (points) | |
| `longPress` | as `tapOn`, or `x` and `y`; `ms` (default 600) | the element pressed |
| `alert` | `button` (its name, or its position from 0), `timeout` | the alert showing: `title` · `texts` · `buttons` · `system`, or `null` once the time runs out. With `button`, presses it and waits for the alert to leave (`pressed`); error if there is no alert or no such button |
| `swipe` | `x1`, `y1`, `x2`, `y2`, `duration` (ms, default 300) | drags, holds 0.15s, then lifts (so the list does not fling on) |
| `scroll` | `direction` (`down` · `up`), `amount` (points, default 80% of the screen) | |
| `scrollTo` | target as `find`, `direction` (`down` · `up`), `max` pages (default 20) | the element, or `null` once the content stops moving |
| `type` · `setText` | `text`, `timeout` | waits for the keyboard, then types into the focused field (any language works) |
| `key` | `name`: `back` (the navigation bar's back button) · `home` · `enter` | |
| `dump` · `source` | | element tree (`type` · `label` · `identifier` · `value` · `frame` · `children`) |
| `screenshot` | | PNG base64 |
| `quit` | | ends the test and releases the XCTest session |

A find matches elements whose label, identifier, value, placeholder or title equals `text` (or, with `exact:false`,
contains it ignoring case), and takes the **innermost** one whose centre is on screen. To drive an app another app
launched, send `app` first — searching while holding a stale process after the app was relaunched from outside makes
the first snapshot take seconds.

`alert` sees both the app's own alerts and the system's (permission requests), which belong to another process, so `find`
and `dump` do not show them. `tapOn` that finds nothing names a system alert standing in front. There is no "accept":
the last button of a location request is the one that refuses, so say which button you mean.

```sh
tapify --udid <udid> call '{"op":"alert"}'                      # what is it asking?
tapify --udid <udid> call '{"op":"alert","button":"Allow Once"}'
```

### Permissions

```sh
tapify --udid <udid> call '{"op":"permission","bundleId":"com.example.app","name":"camera","state":"allow"}'
```

`name` is one of `camera` · `microphone` · `photos` · `contacts` · `calendar` · `reminders` · `motion` · `media` · `location` ·
`location-always` · `speech` · `tracking` · `notifications`, or `all`. Checked in an app on iOS 26.2 and 27.3: each reads as
allowed, denied or not asked, and no dialog comes up for one that is settled.

`simctl privacy` alone does not get there. Its `grant all` succeeds and changes location only, it has no notifications,
tracking or speech, and on iOS 26 an app is still asked about photos it was granted. So each is set by name, what simctl
lacks goes into the simulator's permission database, and notifications through a small helper that is built with your Xcode
on first use. `ask` cannot bring the question about notifications back; only installing the app anew does.

A real iPhone lets nobody but its user decide: press the button with `alert`.

## Lending simulators and apps to a server — `tapify serve`

A Mac can lend its simulators, a Mac or a Windows PC some of its apps, and a Windows PC its whole screen, to a server that
people use from a browser. The
server is not part of this repository. The computer dials out, so it opens no port.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/serve-dark.svg">
    <img src="assets/serve-light.svg" alt="A Mac keeps two WebSockets to the server; video and touch go straight to the browser when a direct path exists" width="860">
  </picture>
</p>

```sh
tapify serve --config agent.json   # default: ~/.config/aiqa/agent.json
```

```json
{"id": "mac-01", "tokenFile": "/path/to/token", "master": "https://server", "devices": ["<udid>"], "phones": ["<iPhone udid>"]}
```

`devices` are simulators. `desktop` lends apps, and only the ones listed: the name people see, and the path, bundle id
or program name behind it.

```json
{"id": "pc-01", "tokenFile": "C:/tapify/token", "master": "https://server",
 "desktop": {"name": "Test PC", "apps": {"Teller": "C:/Program Files/Teller/teller.exe"}}}
```

The server sends the ops of [Desktop apps](#desktop-apps), without those that look at other apps or move windows and focus.
What it started is closed, unsaved work included, when the server starts over. On Windows, run it in the
logged-on session.

`"screen": true` in `desktop` lends the whole screen of a Windows PC as well, with or without `apps`. **Whoever the server
lets in can then do everything the logged-on user can**, so lend a PC that is there to be tested on.

* The main display is sent as H.264, up to 30 times a second and only when it changed, and at once after a key or a click, or as JPEG for browsers without a
  video decoder. A screen above 1920 x 1200 is shrunk. Encoder and input are the ones Windows brings; nothing is installed.
* Unlike the ops above this moves the real pointer and types into the window in front. Actions are `touch` (`down` ·
  `move` · `up` · `cancel`, with `button`: `left` · `right` · `middle`; a `move` with nothing held only moves the pointer), `tap`,
  `wheel` (`dx`, `dy` in pixels), `press` (`"Control+Shift+S"`) and `text`, in any language.
* A button that is held when the link goes away is let go after a second.
* A locked screen, a UAC prompt on the secure desktop, or a session whose Remote Desktop was closed cannot be seen or
  operated. The device then says `"screen": false` and goes on when the desktop is back.
* Windows that run as administrator take input only when `tapify` does too.

`phones` names real iPhones paired with this Mac (`xcrun devicectl list devices`), on a cable or the same Wi-Fi. The server can
install an `.ipa` on them and nothing else: no screen, no touch. The `.ipa` must be signed for the phone (Ad Hoc or
Enterprise).

`android` names Android phones and emulators that the server itself drives over adb, but whose screen this Mac should send
to the viewer without the detour. It needs the server file of [scrcpy](https://github.com/Genymobile/scrcpy):

```json
"android": {"devices": {"<name on the server>": "emulator-5554"}, "scrcpy": "/path/to/scrcpy-server", "version": "4.1"}
```

`"keyboard": "<abstract socket>"` is optional: where an input method that is already on the device takes text that keys
cannot type. An emulator started with `-grpc <port> -grpc-use-token` hands its frames to this Mac, whose video hardware encodes them; anything
else is encoded on the device by scrcpy. A higher refresh rate (`-vsync-rate 240`, and `peak_refresh_rate` and
`min_refresh_rate` in the system settings) shortens the wait for the next frame. `tapify` changes none of this itself.

### Directly to the viewer

A viewer can connect to the computer that has the device. The server passes the browser's WebRTC offer down the existing
link, the computer answers, and frames and input then travel over a data channel without going through the server. No
TCP port is opened. If no direct path exists, the viewer keeps using the server link.

* The public address is found with STUN; set `"stun": "host:port"` to use your own.
* A virtual machine behind its host can say where it is reached: `"door": {"address": "192.168.0.10", "ports": "41000-41003"}`,
  UDP ports the host forwards to the same numbers. One port serves one viewer.

From a touch in Chrome to the changed picture on its canvas, dragging a list in the Settings of an Android 720 x 1600
emulator (2026-12-31, viewer on Wi-Fi in the same network as the Mac Studio, 16 drags): median 52 ms, 42 ms at best. Three
of them took 106 to 137 ms, about as often as a ping on that Wi-Fi did.

* **A simulator can be given a phone number.** It has no SIM, so the number goes on the owner's contact card. iOS then
  suggests it in fields that ask for a phone number (`textContentType = .telephoneNumber`, `autocomplete="tel"`). No
  app can read it without being told; that is so on a real iPhone too.
* **Its status bar can name a carrier.** `/status-bar` takes `carrier` and `service` (`home` · `searching` ·
  `unregistered`). Only the picture changes, not the connection, and a restart of the simulator clears it.
* **The link does not lose or repeat input.** Two WebSockets carry one session. Commands and
  answers are numbered, sent on both, and kept until acknowledged; a number seen before is ignored.
  When both sockets are gone the session waits and goes on from the same place.
* **Video leaves a bad socket.** H.264 goes to one healthy socket. What does not fit is dropped and
  replaced by a key frame, so the picture is never old.
* **Touch and screen need no helper.** Frames come from the simulator's own frame buffer and touch
  goes to its HID service, both inside this process. Needs Xcode 27 or later, which ignores the
  older Indigo messages.
* **Text arrives in the language it was typed in**, whatever keyboard the simulator has selected: English and Korean are
  typed with the keyboard of that language, and the simulator composes Hangul by itself. `{"type":"compose","text":"하"}`
  shows a syllable that is not finished yet. Other text is pasted, and iOS may ask to allow that.
* A hardware keyboard is plugged in while somebody types, so the keyboard on the screen hides; a touch 10 s after the last
  key brings it back. The first letter after a touch can take up to a second, because the simulator needs that long to
  select a keyboard.
* **Editing keys work as on a hardware keyboard**: arrows, Tab, Escape, Page Up/Down, both deletes, and Shift to select.
  `ctrl` becomes what iOS uses instead: Command for select all, copy, cut and undo, Option for moving and deleting by
  word. iOS text fields ignore Home and End, so the start and end of a line are sent as Command and an arrow.

Measured on one Mac with a proxy that breaks sockets, while swiping (2026-12-21). "Longest gap" is
the longest time without a new frame; no command failed in any row.

| | Longest gap |
| --- | --- |
| Nothing broken | 126 ms |
| One socket cut | 71 ms |
| One socket frozen, not closed | 1.7 s |
| Both cut | 234 ms |
| No network for 3 s | 4.8 s |

36 characters typed while a random socket was cut every 350 ms arrived once each, in order.

## iOS measurements

### Simulator

`tapify --udid <simulator> --rounds N bench` runs the same scenario (Settings: enter and leave General and
Accessibility, read the tree, type into search and close it) on the same simulator through Appium and through tapify.
The Appium side makes the plain WebDriver calls a runner would make — `-ios predicate string`
(`label|name|value == …` + `visible == 1`) re-sent every 250ms, then click, `/back`, `/source`, `element/active` +
`value` — with the driver's default settings. Each round relaunches Settings and lets it settle for 4s, then both sides look at the first screen once before
the clock starts; that reset is not timed. Session start is measured cold on both sides (agent / WebDriverAgent not
running, already built). The simulator and the phone below were set to
Korean; the step names are translated here (see `TAPIFY_BENCH_LABELS` in `cli/src/ios/bench.rs`).

2026-12-17, Apple M3 Pro, Xcode 27.2, iPhone 17 Pro simulator iOS 26.2, Appium 3.9.1 + XCUITest 12.22.8 (Appium 4
would not start on this Mac's Node 22.21), 10-round per-step medians (ms):

| Step | Appium | tapify | Ratio |
|---|---:|---:|---:|
| tapOn General | 1,550.1 | 224.5 | 6.9x |
| assert About | 239.2 | 438.1 | 0.5x |
| back | 1,515.5 | 168.3 | 9.0x |
| tapOn Accessibility | 1,050.9 | 375.4 | 2.8x |
| assert Display & Text Size | 260.3 | 916.0 | 0.3x |
| back | 1,514.0 | 172.6 | 8.8x |
| source | 667.2 | 174.5 | 3.8x |
| tapOn Search (SearchField) | 1,825.2 | 508.9 | 3.6x |
| type wifi | 589.8 | 816.0 | 0.7x |
| tapOn Close | 1,648.7 | 845.1 | 2.0x |
| assert General | 150.0 | 169.3 | 0.9x |
| **scenario total** | **11,011.1** | **4,808.7** | **2.3x** |
| cold session start + app | 8,833.3 | 5,682.4 | 1.6x |

Two 5-round runs the same day gave 2.2x and 1.9x (the second before `tapOn`'s position check was relaxed to 4pt).

**Re-checked after the real-device change** (floating-bar avoidance, `swipe`, the device listener) on a busy Mac,
alternating the previous and the new agent, 3 rounds each, so both saw the same load:

| Pass (load average) | previous agent | new agent |
|---|---:|---:|
| 1 (20–32) | 1.8x | — failed: "assert About: not visible" |
| 2 (6–8) | 2.1x | 2.1x |

At the lower load the two are equal (5,077 vs 5,210ms against Appium's ~10.6s), so the change costs nothing on the
simulator; 2.1x rather than 2.3x is the busier machine. The failure in pass 1 is the tap on General not opening the
screen under heavy load — most likely the late row insertion described above landing after the position check; it is
not specific to the new code (the old agent hit it in its first runs too), but the position check does not fully
cover a very slow simulator.

- Appium's tap holds on until the screen transition ends, so in tapify that time moves into the next check (why
  checks read 0.3–0.9x). Hence **compare totals.** As tap + check pairs, only the Accessibility screen is a little
  over 1.1x; that screen fills in its content almost a second late, which the app decides.
- **Session start is not 2x.** Most of it is `xcodebuild test-without-building` launching the test runner (4–6s), and
  Appium launches WebDriverAgent the same way. Cutting it means opening a session with testmanagerd without xcodebuild
  (idb's approach), not done yet. With the agent left running, the next session is one connect.

### Real device

**Appium cannot be used on the device.** Appium (XCUITest driver 12) finds devices through usbmuxd, and an iOS 17+
phone paired over Wi-Fi is not there ("Unknown device"); making it visible takes Appium's tunnel script, which runs as
root. So the comparison on a device is against **WebDriverAgent itself** — the server Appium drives, built from the
Appium install's own copy, signed with the same team, and called directly over the same tunnel as the agent
(`--wda <appium-webdriveragent folder>`). Dropping Appium's hop makes the other side faster: **the comparison favours
the competitor.** The calls are the ones Appium sends to WebDriverAgent (`predicate string` find, click, `/source`,
`element/active` + `value`; `back` does what Appium's nativeBack does: the navigation bar's "Back" button, else its
first button).

On the phone, General sits at the bottom, under the floating search bar's reach, and **WebDriverAgent's click misses
it** (a 1-round run stopped at "assert About"). tapify steps around it on its own, but both sides have to finish the
same steps for the times to compare, so the device scenario alone opens with one shared swipe (250pt up).

2026-12-17, iPhone 15 Pro (iOS 27, Wi-Fi CoreDevice tunnel), Apple M3 Pro, Xcode 27.2, WebDriverAgent 16.17.7 (the
copy bundled with appium-xcuitest-driver 12.22.8), 10-round per-step medians (ms):

| Step | WebDriverAgent | tapify | Ratio |
|---|---:|---:|---:|
| swipe up | 2,990.2 | 681.9 | 4.4x |
| tapOn General | 1,458.4 | 1,809.3 | 0.8x |
| assert About | 273.8 | 316.8 | 0.9x |
| back | 1,619.8 | 291.0 | 5.6x |
| tapOn Accessibility | 1,399.2 | 572.0 | 2.4x |
| assert Display & Text Size | 583.3 | 510.4 | 1.1x |
| back | 2,201.0 | 370.7 | 5.9x |
| source | 2,490.7 | 372.4 | 6.7x |
| tapOn Search (SearchField) | 1,417.6 | 560.4 | 2.5x |
| type wifi | 948.5 | 511.7 | 1.9x |
| tapOn Close | 1,344.6 | 531.5 | 2.5x |
| assert General | 345.5 | 253.1 | 1.4x |
| **scenario total** | **17,072.7** | **6,781.3** | **2.5x** |
| cold session start + app | 4,543.1 | 7,080.4 | **0.6x** |

A 1-round run the same day also gave 2.5x.

- **Only "tapOn General" is slower in tapify** (0.8x). Right after the swipe the list is still decelerating, so it waits
  until two snapshots in a row agree, and if the list stopped with General still near the search bar it drags once
  more. WebDriverAgent taps the spot even while it moves.
- **Session start is slower (0.6x), but that run was not a fair comparison.** The WebDriverAgent lane had an
  untimed first launch (which installs the runner on the phone) and started its clock with Settings already in front;
  the tapify lane's timed start included installing the freshly built agent over Wi-Fi and `activate` launching
  Settings (XCTest's `activate` also waits for the app to go idle). The bench now gives both lanes the same untimed
  first launch and relaunches Settings before each timed start, and the agent skips `activate` when the app is already
  in front. Not re-measured on the device yet. (The first suspect, connect attempts across the tunnel hanging, is ruled
  out: a closed port across the tunnel is refused in 0.01s.)

## Not there yet on iOS

- **Device session start** needs re-measuring under the fair conditions above. The simulator's session-start row was
  also measured before that change.
- Launching the runner without `xcodebuild` (the way to cut session start).

# Desktop apps

macOS and Windows. The idea of driving apps through accessibility with the user undisturbed, and the comparison below,
come from Vercel's [agent-desktop](https://github.com/vercel-labs/agent-desktop); the code is tapify's own.

## How it works

- **The user keeps the mouse, the keyboard and the app in front.** No op moves the pointer, types into whatever has
  focus or activates the app, except `activate` and `window` with `focus`, which exist for that.
- **Reading**: macOS asks for all attributes of an element in one accessibility call. Windows fetches a whole window's
  UI Automation tree in one cached request.
- **Acting**: through accessibility where the control offers it (press, set a value, choose, scroll). Otherwise with events
  sent to that window alone: `CGEventPostToPid` on macOS, `PostMessage` on Windows. Replies say which, in `via`.
- **Windows can be covered or minimized.** On Windows a minimized window is laid out off screen for the length of an op.
- **Several at once.** Run one `tapify --desktop` per app, or one per window of the same app with `window`. Keys, menus
  and clicks use state an app has only once, so processes that drive the same app take turns at those.

## Usage

```bash
tapify --desktop permissions                 # may it read and drive other apps?
tapify --desktop apps
tapify --desktop --app TextEdit call '{"op":"dump"}'
tapify --desktop --app TextEdit stdio        # one op per line in, one reply per line out
```

| op | arguments | reply |
|---|---|---|
| `launch` | `app` (name, path, bundle id; on Windows also `package!app`), `args`, `force` | starts it fresh, behind what is in front. `force` discards unsaved work |
| `attach` · `terminate` | `app` · `force` | |
| `apps` · `windows` | | name, id, pid · id, title, bounds, `minimized` |
| `dump` (`observe`) | `all` (also what is out of sight) | elements, each with a `ref` that holds until the next dump |
| `find` · `assert` · `tapOn` · `fill` | `text` (+`exact`) · `id` · `role` · `ref`, `timeout`; `present` · `button`, `count` · `value` | as on the web; `find` adds `window`, the bounds of the window it is in, and with `field: true` finds what `fill` would write to |
| `tap` · `drag` | `x`, `y`, `button`, `count` · `x`, `y`, `toX`, `toY` | screen points |
| `type` · `setText` · `key` | `text` · `text` · `key`, such as `Mod+S` | the field written to last, or the one with focus |
| `select` · `menu` | target + `value` · `path`, such as `File > Save` | |
| `scroll` · `scrollTo` | as on the web | |
| `window` | `action`: `move` · `resize` · `minimize` · `restore` · `close` · `focus` | |
| `screenshot` | `width` (at most), target as `find` | `png` (base64) of the window alone, also when covered, and its `bounds`. With a target, the window that has it |

Every op takes `window`, a title or an id, to keep to one window; given to `launch` or `attach` it holds for the ops after.

## Limits

- **Minimized windows on macOS**: macOS passes no clicks to them, and gives shortcuts and menus to another window when
  the app has one. Bringing the window up would put it in front of the user, so those ops fail and say why. Everything
  that goes through accessibility works. Merely covered windows have no such limits.
- **Pop-up lists on macOS** raise their window for about a tenth of a second. The order of the windows is put back after.
- An app may come forward by itself when it starts. The one that was in front is put back.
- Windows: `아니요(N)`, a button or field with its key behind a Korean, Japanese or Chinese name, is also found as `아니요`.
- Windows: native date and time pickers read and take `2027-01-04` or `09:30:00`, whatever they show, and an empty value
  clears an optional one. Their app hears of a new date only from the keyboard, so it sees one a step away just before.
- Controls that draw themselves and tell accessibility nothing, such as many grid components, can be clicked by point,
  but what they show can only be seen in a `screenshot`.
- Windows: the program must run in the logged-on session, so not straight from SSH or a service. Apps that run as
  administrator can be driven only by a tapify that does too.
- Apps that draw everything themselves, such as games, have no elements: use `tap` and `screenshot`.
- macOS needs Screen Recording for `screenshot`.

## Desktop measurements

`tapify --desktop --app "<Tapify Form.app>" --agent-desktop <binary> bench` runs the same steps in the form that
[fixtures/desktop](fixtures/desktop) builds. agent-desktop runs as its MCP server and acts on refs from one snapshot. It
declines pop-up lists without `--headed`, so that step is not in the scenario. "+ observe" reads the whole window after
every step.

2026-12-22, Apple M3 Pro, agent-desktop 1.4.1, 9 rounds, per-step medians (ms):

| Step | agent-desktop | tapify | Ratio | agent-desktop + observe | tapify + observe | Ratio |
|---|---:|---:|---:|---:|---:|---:|
| look at the window | 156.2 | 27.3 | 5.7 | 168.8 | 23.0 | 7.3 |
| fill a field | 46.2 | 22.6 | 2.0 | 218.3 | 48.6 | 4.5 |
| press a checkbox | 508.7 | 124.3 | 4.1 | 730.3 | 159.1 | 4.6 |
| choose a row | 437.2 | 38.2 | 11.4 | 634.5 | 48.6 | 13.0 |
| check the choice | 212.5 | 24.4 | 8.7 | 386.8 | 45.6 | 8.5 |
| press Send | 525.7 | 127.2 | 4.1 | 729.4 | 154.9 | 4.7 |
| wait for the answer (the app takes 200 ms) | 218.0 | 135.6 | 1.6 | 367.0 | 141.8 | 2.6 |
| **scenario total** | **2104.5** | **499.7** | **4.2** | **3235.2** | **621.6** | **5.2** |

- agent-desktop's own `wait` took 1.5 to 5.6 s here, so its checks use repeated snapshots instead, which are quicker.
- On Windows only tapify was run. Reading a WinForms window with a 200-row list takes it about 220 ms, nearly all of it
  spent by the form answering.

# License

[MIT](LICENSE)
