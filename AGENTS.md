# tapify

One Rust driver for Android, iOS, the web and desktop apps (macOS, Windows), replacing Appium and Playwright.

- **Everything in this repository is in English**: README and other docs, code comments, commit messages, PR text. Do not commit code, names or measurements that identify a private product or codebase.

- Pick a target with `--serial` (Android), `--web` (Chrome over CDP) or `--udid` (iOS simulator, or a paired real device reached over its CoreDevice tunnel; device builds need `TAPIFY_TEAM`) or `--desktop` (macOS and Windows apps). Ops share one JSON shape across targets.
- The Android agent is Rust too; its boot dex is written by `dexgen` at build time, not compiled from Java.
- The iOS agent is `ios/TapifyAgent` (one Objective-C XCUITest, hand-written minimal Xcode project); the CLI builds it into `target/ios` (simulator) or `target/ios-device` (signed, device) with `xcodebuild` when it is stale.
- `--desktop` must never move the user's pointer, send input to whatever is in front, or raise a window. On macOS, setting `AXMain` and un-minimizing raise; `cli/src/desktop/mac.rs` says what works instead. Check with minimized and covered windows, and with several windows of one app driven at once. The one exception is `tapify serve` with `"screen": true` (`cli/src/serve/screen.rs`), where a person sits at the PC from afar.
- `js/` is the TypeScript test API over `stdio`. Every function must behave the same on every target; `js/web.test.ts` runs it against Chrome, `js/desktop.test.ts` against the form in `fixtures/desktop`.
- Changes must keep `bench` at 2x or better on the scenario total: `tapify --serial <id> bench` against Appium, `tapify --udid <simulator> bench` against Appium XCUITest, `tapify --udid <device> bench --wda <dir>` against WebDriverAgent directly (Appium cannot see Wi-Fi devices), `tapify --web bench --playwright <dir>` against Playwright, `tapify --desktop --app <form> --agent-desktop <binary> bench` against agent-desktop (see README.md). Report session-start numbers honestly even when they are not 2x.
- **Speed comes from tapify itself.** Never put code into the app under test (no injected or linked library), and never change a setting of the phone to go faster (animation scales, Reduce Motion, accessibility switches). A test has to see the app and the phone its users have. Measure with the phone's settings as they are.
- Always pass `--serial`: the wrong phone may be plugged in.
- Build: `cargo xtask agent` (needs NDK) then `cargo build --release -p tapify`. Test: `cargo test`.
- The version stays `1.0.0`. To release, push `main`, then move the tag: `git tag -f v1.0.0 && git push -f origin v1.0.0`. GitHub Actions builds the Linux and Windows files; the macOS files are built on our own Mac, never on GitHub, and that step replaces the files of the release. Tell builds apart by `SHA256SUMS`, not by the version.
