//! Small programs that run inside a simulator, for what `simctl` cannot do.

use anyhow::{anyhow, bail, Context, Result};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::process::Command;

pub struct Helper {
    pub name: &'static str,
    pub source: &'static str,
    /// Its entitlements. They go into a section of the program: in its signature, the Mac itself would refuse to start it.
    pub rights: &'static str,
    pub frameworks: &'static [&'static str],
}

pub fn home() -> Result<PathBuf> {
    std::env::home_dir().ok_or_else(|| anyhow!("no home folder"))
}

/// Runs a command and returns what it printed, or fails with what it complained about.
pub fn run(command: &mut Command, what: &str) -> Result<String> {
    let out = command.output().with_context(|| format!("running {what}"))?;
    if !out.status.success() {
        bail!("{what}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn simctl(args: &[&str]) -> Result<String> {
    run(Command::new("/usr/bin/xcrun").arg("simctl").args(args), &format!("simctl {}", args.join(" ")))
}

impl Helper {
    pub fn run(&self, udid: &str, args: &[&str]) -> Result<String> {
        run(Command::new("/usr/bin/xcrun").args(["simctl", "spawn", udid]).arg(self.program()?).args(args), self.name)
    }

    /// Built once per source, with the Xcode that runs the simulator.
    pub fn program(&self) -> Result<PathBuf> {
        let mut hash = DefaultHasher::new();
        (self.source, self.rights).hash(&mut hash);
        let dir = home()?.join("Library/Caches/tapify");
        let built = dir.join(format!("{}-{:016x}", self.name, hash.finish()));
        if built.is_file() {
            return Ok(built);
        }
        let work = dir.join(format!("build-{}-{}", self.name, std::process::id()));
        std::fs::create_dir_all(&work)?;
        let made = self.build(&work).and_then(|program| Ok(std::fs::rename(program, &built)?));
        std::fs::remove_dir_all(&work).ok();
        made.map(|()| built)
    }

    fn build(&self, dir: &std::path::Path) -> Result<PathBuf> {
        let (source, rights, program) = (dir.join("helper.m"), dir.join("helper.plist"), dir.join("helper"));
        std::fs::write(&source, self.source)?;
        std::fs::write(&rights, self.rights)?;
        let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x86_64" };
        run(
            Command::new("/usr/bin/xcrun")
                .args(["-sdk", "iphonesimulator", "clang", "-target", &format!("{arch}-apple-ios16.0-simulator"), "-fobjc-arc"])
                .args(self.frameworks.iter().flat_map(|f| ["-framework", f]))
                .arg(format!("-Wl,-sectcreate,__TEXT,__entitlements,{}", rights.display()))
                .arg(&source)
                .arg("-o")
                .arg(&program),
            &format!("building {} for the simulator", self.name),
        )?;
        Ok(program)
    }
}
