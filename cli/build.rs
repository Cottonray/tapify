//! Writes the boot dex into OUT_DIR; `main.rs` embeds it. No Java tools involved.
fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("boot.dex");
    std::fs::write(out, dexgen::boot_dex()).unwrap();
    println!("cargo::rerun-if-changed=../dexgen/src");
}
