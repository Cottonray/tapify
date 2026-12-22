# tapify

One Rust driver for Android, iOS and the web, replacing Appium and Playwright.

- **Everything in this repository is in English**: README and other docs, code comments, commit messages, PR text. Do not commit code, names or measurements that identify a private product or codebase.

- Pick a target with `--serial` (Android), `--web` (Chrome over CDP) or `--udid` (iOS simulator, or a paired real device reached over its CoreDevice tunnel; device builds need `TAPIFY_TEAM`). Ops share one JSON shape across targets.
- The Android agent is Rust too; its boot dex is written by `dexgen` at build time, not compiled from Java.
- The iOS agent is `ios/TapifyAgent` (one Objective-C XCUITest, hand-written minimal Xcode project); the CLI builds it into `target/ios` (simulator) or `target/ios-device` (signed, device) with `xcodebuild` when it is stale.
- `js/` is the TypeScript test API over `stdio`. Every function must behave the same on Android, iOS and the web; `js/web.test.ts` runs it against Chrome.
- Changes must keep `bench` at 2x or better on the scenario total: `tapify --serial <id> bench` against Appium, `tapify --udid <simulator> bench` against Appium XCUITest, `tapify --udid <device> bench --wda <dir>` against WebDriverAgent directly (Appium cannot see Wi-Fi devices), `tapify --web bench --playwright <dir>` against Playwright (see README.md). Report session-start numbers honestly even when they are not 2x.
- Always pass `--serial`: the wrong phone may be plugged in.
- Build: `cargo xtask agent` (needs NDK) then `cargo build --release -p tapify`. Test: `cargo test`.
- To release, raise `version` in `cli/Cargo.toml`, commit, and push a matching tag (`v0.1.0`). GitHub Actions builds the binaries `install.sh` downloads.
