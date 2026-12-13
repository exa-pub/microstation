//! Shared test support: building guests through the build server, snapshot comparison and a
//! tiny wasm module writer for hand-made (and hostile) modules.
#![allow(dead_code)]

use apprt::testhost::{Framebuffer, TestHost};
use apprt::{App, ExitReason, Limits, LoadOptions};
use std::path::{Path, PathBuf};

pub mod wasmgen;

pub fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

/// Builds `sdk/examples/<name>`; `None` if it is a C example and there is no clang.
pub fn example(name: &str) -> Option<Vec<u8>> {
    buildsrv::testutil::example(name)
}

/// Builds `tests/guests/<name>`.
pub fn guest(name: &str) -> Vec<u8> {
    buildsrv::testutil::build_file(&tests_dir().join("guests").join(name))
}

pub fn load(wasm: &[u8]) -> App<'static> {
    load_with(wasm, Limits::default())
}

pub fn load_with(wasm: &[u8], limits: Limits) -> App<'static> {
    App::load(
        wasm,
        LoadOptions {
            limits,
            ..LoadOptions::default()
        },
    )
    .unwrap_or_else(|e| panic!("load failed: {e}"))
}

/// Loads and runs a guest to its end on a fresh Core2-like host.
pub fn run(wasm: &[u8]) -> (ExitReason, TestHost, apprt::AppStats) {
    let mut host = TestHost::new();
    let mut app = load(wasm);
    let reason = host.run(&mut app);
    let stats = app.stats();
    (reason, host, stats)
}

/// Compares the framebuffer with `tests/snapshots/<name>.png`.
/// `UPDATE_SNAPSHOTS=1` writes the file instead.
pub fn assert_snapshot(name: &str, fb: &Framebuffer) {
    fb.assert_snapshot(&tests_dir().join("snapshots").join(format!("{name}.png")));
}
