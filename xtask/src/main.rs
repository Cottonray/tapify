//! `cargo xtask agent [arm64|x86_64 ...]` — build the on-device agent.
//!
//! Finds the NDK (ANDROID_NDK_HOME, else the newest under $ANDROID_HOME/ndk or the default
//! SDK place) and points cargo at its clang for linking. Default: both ABIs.

use std::path::PathBuf;
use std::process::{exit, Command};

const API: u32 = 24; // Android 7.0, the oldest the agent targets

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("agent") {
        eprintln!("usage: cargo xtask agent [arm64] [x86_64]");
        exit(2);
    }
    let mut abis: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    if abis.is_empty() {
        abis = vec!["arm64", "x86_64"];
    }
    let bin = ndk().join("toolchains/llvm/prebuilt").join(host_tag()).join("bin");
    for abi in abis {
        let triple = match abi {
            "arm64" => "aarch64-linux-android",
            "x86_64" => "x86_64-linux-android",
            other => {
                eprintln!("unknown ABI {other} (arm64, x86_64)");
                exit(2);
            }
        };
        let linker = bin.join(format!("{triple}{API}-clang"));
        let env_key = format!("CARGO_TARGET_{}_LINKER", triple.to_uppercase().replace('-', "_"));
        let ok = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(["build", "--release", "-p", "tapify-agent", "--target", triple])
            .env(env_key, &linker)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("build for {triple} failed (rustup target add {triple}?)");
            exit(1);
        }
    }
}

fn ndk() -> PathBuf {
    if let Some(p) = std::env::var_os("ANDROID_NDK_HOME") {
        return p.into();
    }
    let sdk = std::env::var_os("ANDROID_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Android/sdk")))
        .unwrap_or_default();
    let mut versions: Vec<PathBuf> = std::fs::read_dir(sdk.join("ndk"))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    versions.sort();
    versions.pop().unwrap_or_else(|| {
        eprintln!("no NDK: set ANDROID_NDK_HOME or install one under $ANDROID_HOME/ndk");
        exit(1)
    })
}

fn host_tag() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin-x86_64", // the NDK ships one universal macOS toolchain
        "windows" => "windows-x86_64",
        _ => "linux-x86_64",
    }
}
