//! Shared helpers for the test suites of this crate and of `crates/apprt` (which builds its
//! guest programs through the build server). Not part of the supported API.

use crate::{BuildError, BuildOutput, BuildRequest, Builder, Config, Lang, Opt};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// `sdk/examples`.
pub fn examples_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/examples")
}

/// Looks for a clang with wasm32 support: `$M5_CLANG`, `$WASI_SDK_PATH/bin/clang`, common
/// wasi-sdk install locations, and the copy that exists on the development machine.
pub fn find_clang() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("M5_CLANG") {
        candidates.push(p.into());
    }
    if let Some(p) = std::env::var_os("WASI_SDK_PATH") {
        candidates.push(PathBuf::from(p).join("bin/clang"));
    }
    candidates.push("/opt/wasi-sdk/bin/clang".into());
    if let Some(home) = std::env::var_os("HOME") {
        let tools = PathBuf::from(home).join("git/protoc-gen-uni/build/wasm/tools");
        if let Ok(entries) = std::fs::read_dir(tools) {
            let mut found: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("bin/clang"))
                .filter(|p| p.is_file())
                .collect();
            found.sort();
            candidates.extend(found);
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Settings for a builder in a test: the clang of this machine, and time limits that are only
/// hang guards. On a loaded machine (other builds, the other test binaries of `tests/host.py`)
/// a compiler run takes many times as long as alone, and a test that builds every example
/// queues behind the others; the production limits (30 s per run, 20 s in the queue) would
/// then fail a correct build.
pub fn config(cache: PathBuf) -> Config {
    let mut cfg = Config::new(cache);
    cfg.clang = find_clang();
    cfg.max_concurrent = 4;
    cfg.compile_timeout = Duration::from_secs(600);
    cfg.queue_wait = Duration::from_secs(1800);
    cfg
}

/// A process-wide builder with its cache below this crate's `target/` directory (shared with
/// the other test binaries, which may run at the same time).
pub fn builder() -> &'static Builder {
    static BUILDER: OnceLock<Builder> = OnceLock::new();
    BUILDER.get_or_init(|| {
        let cache = std::env::var_os("M5_BUILD_CACHE")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-cache"));
        Builder::new(config(cache)).expect("build server setup")
    })
}

/// Builds a source text with default options.
pub fn build(lang: Lang, source: &str) -> Result<BuildOutput, BuildError> {
    builder().build(&BuildRequest {
        lang,
        source: source.to_string(),
        opt: Opt::Size,
        memory: None,
        stack: None,
    })
}

/// Builds a source file and returns the wasm; panics with the diagnostics on failure.
/// Results are memoised per path for the life of the process.
pub fn build_file(path: &Path) -> Vec<u8> {
    static DONE: OnceLock<Mutex<HashMap<PathBuf, Vec<u8>>>> = OnceLock::new();
    let done = DONE.get_or_init(Default::default);
    if let Some(w) = done.lock().unwrap().get(path) {
        return w.clone();
    }
    let source =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let lang = Lang::guess(path.to_str(), &source);
    let out = build(lang, &source)
        .unwrap_or_else(|e| panic!("building {} failed:\n{}", path.display(), e.to_text()));
    done.lock()
        .unwrap()
        .insert(path.to_path_buf(), out.wasm.clone());
    out.wasm
}

/// Builds `sdk/examples/<name>` (e.g. `clock.rs`). Returns `None` for C examples when no clang
/// is available.
pub fn example(name: &str) -> Option<Vec<u8>> {
    if name.ends_with(".c") && !builder().has_c() {
        eprintln!("skipping {name}: no clang with wasm32 support (set M5_CLANG)");
        return None;
    }
    Some(build_file(&examples_dir().join(name)))
}

/// Names of all example sources.
pub fn example_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(examples_dir())
        .expect("sdk/examples")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".rs") || n.ends_with(".c"))
        .collect();
    names.sort();
    names
}
