//! The on-device half of the Rust driver.
//!
//! `app_process` starts the boot dex (see the `dexgen` crate), which `System.load`s this
//! library and calls [`Java_tapify_Boot_run`]. From there on everything is Rust: the agent
//! connects UiAutomation once and serves requests on an abstract Unix socket that the host
//! reaches with `adb forward`.

mod cover;
mod jni;
mod server;
mod ui;

use jni_sys::{jclass, jobjectArray, JNIEnv};

/// `static native void run(String[] args)` on `tapify.Boot`.
/// `args[0]` is this library's path (the boot class loads it), `args[1]` the socket name.
#[unsafe(no_mangle)]
pub extern "system" fn Java_tapify_Boot_run(raw: *mut JNIEnv, _cls: jclass, args: jobjectArray) {
    // SAFETY: the runtime passes the env of the calling thread.
    let env = unsafe { jni::Env::from_raw(raw) };
    let socket = (|| env.string(env.array_get(args, 1).ok()?).ok()?)()
        .unwrap_or_else(|| server::DEFAULT_SOCKET.to_string());
    if env.array_len(args) < 2 {
        eprintln!("tapify-agent: no socket name given, using {socket}");
    }
    if let Err(e) = server::serve(env, &socket) {
        eprintln!("tapify-agent: {e}");
        std::process::exit(1);
    }
}
