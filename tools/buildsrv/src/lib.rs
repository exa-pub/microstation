//! Build server for MicroStation apps.
//!
//! Turns one source file (Rust or C) into a validated `.wasm` for the `m5_v1` runtime:
//! policy check -> `rustc`/`clang` in a scratch directory -> strip / optimise -> validation
//! against the device limits by loading the result with the very runtime the device uses.
//! See the README for the HTTP API and the trust model.

pub mod policy;
pub mod server;
#[doc(hidden)]
pub mod testutil;
mod toolchain;

use apprt::{App, Limits, LoadOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub use toolchain::Toolchain;

/// The SDK shipped inside this binary. The build server is self-contained: it writes these
/// files to its cache directory and compiles apps against them.
pub mod sdk {
    /// `(file name, contents)` of the Rust crate `m5app`.
    pub const RUST: &[(&str, &str)] = &[
        ("lib.rs", include_str!("../../../sdk/rust/m5app/src/lib.rs")),
        ("raw.rs", include_str!("../../../sdk/rust/m5app/src/raw.rs")),
        (
            "audio.rs",
            include_str!("../../../sdk/rust/m5app/src/audio.rs"),
        ),
        (
            "fmtbuf.rs",
            include_str!("../../../sdk/rust/m5app/src/fmtbuf.rs"),
        ),
        ("fs.rs", include_str!("../../../sdk/rust/m5app/src/fs.rs")),
        ("gfx.rs", include_str!("../../../sdk/rust/m5app/src/gfx.rs")),
        (
            "heap.rs",
            include_str!("../../../sdk/rust/m5app/src/heap.rs"),
        ),
        (
            "http.rs",
            include_str!("../../../sdk/rust/m5app/src/http.rs"),
        ),
        (
            "input.rs",
            include_str!("../../../sdk/rust/m5app/src/input.rs"),
        ),
        (
            "json.rs",
            include_str!("../../../sdk/rust/m5app/src/json.rs"),
        ),
        ("kv.rs", include_str!("../../../sdk/rust/m5app/src/kv.rs")),
        (
            "math.rs",
            include_str!("../../../sdk/rust/m5app/src/math.rs"),
        ),
        ("sys.rs", include_str!("../../../sdk/rust/m5app/src/sys.rs")),
        (
            "time.rs",
            include_str!("../../../sdk/rust/m5app/src/time.rs"),
        ),
    ];
    /// The C header.
    pub const C_HEADER: &str = include_str!("../../../sdk/c/m5app.h");
    /// The API reference for app authors.
    pub const API_MD: &str = include_str!("../../../sdk/API.md");
}

/// Source language.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Rust,
    C,
}

impl Lang {
    pub fn from_name(s: &str) -> Option<Lang> {
        match s.to_ascii_lowercase().as_str() {
            "rust" | "rs" => Some(Lang::Rust),
            "c" => Some(Lang::C),
            _ => None,
        }
    }

    /// Guesses the language from a file name or, failing that, from the text.
    pub fn guess(name: Option<&str>, source: &str) -> Lang {
        match name.and_then(|n| n.rsplit_once('.')).map(|(_, e)| e) {
            Some("c") | Some("h") => return Lang::C,
            Some("rs") => return Lang::Rust,
            _ => {}
        }
        if source.contains("#include") {
            Lang::C
        } else {
            Lang::Rust
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            Lang::Rust => "app.rs",
            Lang::C => "app.c",
        }
    }
}

/// Optimisation goal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Opt {
    /// Smallest code (`-C opt-level=z` / `-Oz`). The default: translated code lives in RAM.
    #[default]
    Size,
    /// Fastest code (`-C opt-level=3` / `-O2`).
    Speed,
}

/// One build job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildRequest {
    pub lang: Lang,
    pub source: String,
    pub opt: Opt,
    /// Linear memory of the app in bytes; `None`: the source's `//@ mem=` directive or the
    /// default ([`DEFAULT_MEMORY`]).
    pub memory: Option<u32>,
    /// Stack size in bytes; `None`: `//@ stack=` or [`DEFAULT_STACK`].
    pub stack: Option<u32>,
}

/// Default linear memory of an app: 32 KiB (stack + statics + heap).
pub const DEFAULT_MEMORY: u32 = 32 * 1024;
/// Default stack: 8 KiB.
pub const DEFAULT_STACK: u32 = 8 * 1024;
/// Smallest accepted memory and stack.
pub const MIN_MEMORY: u32 = 4 * 1024;
pub const MIN_STACK: u32 = 1024;

/// A compiler or validator message, shaped for an LLM to act on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// `error` or `warning`.
    pub level: String,
    /// One-line message.
    pub message: String,
    /// Compiler error code such as `E0425`, if any.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub code: Option<String>,
    /// 1-based position in the submitted source, if known.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub col: Option<u32>,
    /// The compiler's own rendering (code frame, notes, suggestions), trimmed.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub rendered: String,
    /// Extra advice from the build server for mistakes typical of this environment.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub hint: Option<String>,
}

impl Diagnostic {
    fn error(message: impl Into<String>) -> Self {
        Diagnostic {
            level: "error".into(),
            message: message.into(),
            code: None,
            line: None,
            col: None,
            rendered: String::new(),
            hint: None,
        }
    }
}

/// Memory layout of a built app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryLayout {
    /// Linear memory in bytes (fixed: initial = maximum).
    pub bytes: u32,
    /// Stack size in bytes (part of the memory).
    pub stack: u32,
    /// The memory is imported as `env.memory`, so the device decides where it lives.
    pub imported: bool,
}

/// A successful build.
#[derive(Clone, Debug)]
pub struct BuildOutput {
    pub wasm: Vec<u8>,
    pub sha256: String,
    /// `m5_v1` functions the app imports.
    pub imports: Vec<String>,
    pub memory: MemoryLayout,
    /// Raw manifest text (`key=value` lines).
    pub manifest: String,
    /// Estimated device heap needed to load the app, linear memory excluded.
    pub heap_estimate: usize,
    pub warnings: Vec<Diagnostic>,
    pub cached: bool,
    pub build_ms: u64,
}

/// Why a build produced no app.
#[derive(Clone, Debug)]
pub enum BuildError {
    /// The request itself is unusable (unknown option, source too large, C without clang, ...).
    BadRequest(String),
    /// The source was rejected or did not compile, or the result failed validation. `stage` is
    /// `policy`, `compile` or `validate`.
    Failed {
        stage: &'static str,
        diagnostics: Vec<Diagnostic>,
    },
    /// Too many builds in progress.
    Busy,
    /// The compiler exceeded the time limit.
    Timeout,
    /// The build server itself failed (toolchain missing or broken, I/O error).
    Internal(String),
}

impl BuildError {
    /// Compact plain-text form (what the device shell prints for the bot).
    pub fn to_text(&self) -> String {
        match self {
            BuildError::BadRequest(m) => format!("bad request: {m}\n"),
            BuildError::Busy => "build server busy, try again\n".into(),
            BuildError::Timeout => "build timed out\n".into(),
            BuildError::Internal(m) => format!("build server error: {m}\n"),
            BuildError::Failed { stage, diagnostics } => {
                let mut s = format!("build failed ({stage}):\n");
                s.push_str(&render_diagnostics(diagnostics));
                s
            }
        }
    }
}

/// Renders diagnostics as plain text, at most [`MAX_DIAG_TEXT`] bytes.
pub fn render_diagnostics(diags: &[Diagnostic]) -> String {
    let mut s = String::new();
    for d in diags {
        if !d.rendered.is_empty() {
            s.push_str(d.rendered.trim_end());
            s.push('\n');
        } else {
            match (d.line, d.col) {
                (Some(l), Some(c)) => {
                    let _ = writeln!(s, "{}: {} (line {l}, column {c})", d.level, d.message);
                }
                (Some(l), None) => {
                    let _ = writeln!(s, "{}: {} (line {l})", d.level, d.message);
                }
                _ => {
                    let _ = writeln!(s, "{}: {}", d.level, d.message);
                }
            }
        }
        if let Some(h) = &d.hint {
            let _ = writeln!(s, "hint: {h}");
        }
    }
    truncate(&mut s, MAX_DIAG_TEXT);
    s
}

/// Limits on what is reported back: an LLM needs the first few errors, not hundreds of lines.
pub const MAX_ERRORS: usize = 8;
pub const MAX_WARNINGS: usize = 5;
pub const MAX_RENDERED: usize = 1200;
pub const MAX_DIAG_TEXT: usize = 6000;

fn truncate(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("\n[...]\n");
    }
}

/// Build server settings.
#[derive(Clone, Debug)]
pub struct Config {
    /// Directory for the compiled SDK, the build cache and scratch directories.
    pub cache_dir: PathBuf,
    /// Path of a clang that can target wasm32 (e.g. from wasi-sdk). `None`: look at the
    /// `M5_CLANG` environment variable, then `clang` on the PATH. C support is optional.
    pub clang: Option<PathBuf>,
    /// Builds running at once; further requests wait up to `queue_wait`, then get `Busy`.
    pub max_concurrent: usize,
    pub queue_wait: Duration,
    /// Wall-clock limit of one compiler run.
    pub compile_timeout: Duration,
    /// Largest accepted source in bytes.
    pub max_source_bytes: usize,
    /// Device limits the result is validated against.
    pub limits: Limits,
    /// Run compilers through `unshare -r -n` (no network, unprivileged user namespace) when the
    /// machine supports it.
    pub use_unshare: bool,
    /// Keep at most this many cached builds (oldest are deleted).
    pub max_cache_entries: usize,
}

impl Config {
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Config {
            cache_dir: cache_dir.into(),
            clang: None,
            max_concurrent: 2,
            queue_wait: Duration::from_secs(20),
            compile_timeout: Duration::from_secs(30),
            max_source_bytes: 256 * 1024,
            limits: Limits::default(),
            use_unshare: true,
            max_cache_entries: 500,
        }
    }
}

/// The build service: owns the toolchain, the prepared SDK and the cache.
pub struct Builder {
    cfg: Config,
    tc: Toolchain,
    sdk_dir: PathBuf,
    sdk_hash: String,
    slots: Mutex<usize>,
    slot_free: Condvar,
}

/// Facts reported by `GET /health`.
#[derive(Clone, Debug, Serialize)]
pub struct Health {
    pub ok: bool,
    pub api: &'static str,
    pub api_version: i32,
    pub rustc: String,
    /// Version line of the C compiler, if C builds are available.
    pub clang: Option<String>,
    pub wasm_opt: bool,
    /// `unshare` if compilers run without network in a user namespace, else `none`.
    pub sandbox: &'static str,
    pub sdk: String,
}

/// Options read from `//@ key=value ...` lines at the top of a source file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Directives {
    pub memory: Option<u32>,
    pub stack: Option<u32>,
}

/// Parses a size such as `32k`, `1m`, `4096`.
pub fn parse_size(s: &str) -> Option<u32> {
    let s = s.trim().to_ascii_lowercase();
    let (num, mul) = if let Some(n) = s.strip_suffix("kb").or_else(|| s.strip_suffix('k')) {
        (n, 1024)
    } else if let Some(n) = s.strip_suffix("mb").or_else(|| s.strip_suffix('m')) {
        (n, 1024 * 1024)
    } else {
        (s.as_str(), 1)
    };
    num.trim().parse::<u32>().ok()?.checked_mul(mul)
}

/// Reads `//@ mem=64k stack=8k` directives from the first 30 lines of a source.
pub fn parse_directives(source: &str) -> Result<Directives, String> {
    let mut d = Directives::default();
    for line in source.lines().take(30) {
        let Some(rest) = line.trim().strip_prefix("//@") else {
            continue;
        };
        for item in rest.split([' ', ',']).filter(|s| !s.is_empty()) {
            let (key, value) = item
                .split_once('=')
                .ok_or_else(|| format!("bad build directive `{item}` (expected key=value)"))?;
            let size = parse_size(value)
                .ok_or_else(|| format!("bad size `{value}` in build directive `{item}`"))?;
            match key {
                "mem" | "memory" => d.memory = Some(size),
                "stack" => d.stack = Some(size),
                _ => {
                    return Err(format!(
                        "unknown build directive `{key}` (known: mem, stack)"
                    ))
                }
            }
        }
    }
    Ok(d)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p);
    }
    hex(&h.finalize())
}

struct SlotGuard<'a>(&'a Builder);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        *self.0.slots.lock().unwrap() += 1;
        self.0.slot_free.notify_one();
    }
}

struct ScratchDir(PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Builder {
    /// Detects the toolchain and unpacks the SDK into the cache directory.
    pub fn new(cfg: Config) -> Result<Builder, String> {
        std::fs::create_dir_all(&cfg.cache_dir)
            .map_err(|e| format!("cannot create {}: {e}", cfg.cache_dir.display()))?;
        let cache_dir = std::fs::canonicalize(&cfg.cache_dir).map_err(|e| e.to_string())?;
        let cfg = Config { cache_dir, ..cfg };
        let tc = Toolchain::detect(&cfg)?;
        let mut parts: Vec<&[u8]> = vec![sdk::C_HEADER.as_bytes()];
        for (name, text) in sdk::RUST {
            parts.push(name.as_bytes());
            parts.push(text.as_bytes());
        }
        let sdk_hash = sha256_hex(&parts)[..16].to_string();
        let sdk_dir = cfg.cache_dir.join(format!("sdk-{sdk_hash}"));
        let src = sdk_dir.join("m5app");
        std::fs::create_dir_all(&src).map_err(|e| e.to_string())?;
        for (name, text) in sdk::RUST {
            write_if_changed(&src.join(name), text.as_bytes())?;
        }
        write_if_changed(&sdk_dir.join("m5app.h"), sdk::C_HEADER.as_bytes())?;
        for dir in ["builds", "tmp"] {
            std::fs::create_dir_all(cfg.cache_dir.join(dir)).map_err(|e| e.to_string())?;
        }
        Ok(Builder {
            slots: Mutex::new(cfg.max_concurrent.max(1)),
            slot_free: Condvar::new(),
            cfg,
            tc,
            sdk_dir,
            sdk_hash,
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn has_c(&self) -> bool {
        self.tc.clang.is_some()
    }

    pub fn health(&self) -> Health {
        Health {
            ok: true,
            api: apprt::abi::MODULE,
            api_version: apprt::API_VERSION,
            rustc: self.tc.rustc_version.clone(),
            clang: self.tc.clang_version.clone(),
            wasm_opt: self.tc.wasm_opt.is_some(),
            sandbox: if self.tc.unshare { "unshare" } else { "none" },
            sdk: self.sdk_hash.clone(),
        }
    }

    /// Resolves memory and stack size from request, directives and defaults.
    fn layout(&self, req: &BuildRequest) -> Result<(u32, u32), BuildError> {
        let d = parse_directives(&req.source).map_err(BuildError::BadRequest)?;
        let mem = req.memory.or(d.memory).unwrap_or(DEFAULT_MEMORY);
        let stack = req.stack.or(d.stack).unwrap_or(DEFAULT_STACK.min(mem / 2));
        let max = self.cfg.limits.max_memory_bytes as u32;
        if !(MIN_MEMORY..=max).contains(&mem) {
            return Err(BuildError::BadRequest(format!(
                "mem={mem} is out of range ({MIN_MEMORY}..={max} bytes)"
            )));
        }
        if stack < MIN_STACK || stack > mem - mem / 4 {
            return Err(BuildError::BadRequest(format!(
                "stack={stack} is out of range ({MIN_STACK}..={} bytes for mem={mem})",
                mem - mem / 4
            )));
        }
        // Keep the data that follows the stack aligned.
        Ok(((mem + 15) & !15, (stack + 15) & !15))
    }

    fn acquire(&self) -> Result<SlotGuard<'_>, BuildError> {
        let deadline = Instant::now() + self.cfg.queue_wait;
        let mut free = self.slots.lock().unwrap();
        while *free == 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(BuildError::Busy);
            }
            free = self.slot_free.wait_timeout(free, left).unwrap().0;
        }
        *free -= 1;
        Ok(SlotGuard(self))
    }

    /// Builds one app. Thread-safe; blocks while compiling.
    pub fn build(&self, req: &BuildRequest) -> Result<BuildOutput, BuildError> {
        let started = Instant::now();
        if req.source.len() > self.cfg.max_source_bytes {
            return Err(BuildError::BadRequest(format!(
                "source is {} bytes, limit {}",
                req.source.len(),
                self.cfg.max_source_bytes
            )));
        }
        if req.source.trim().is_empty() {
            return Err(BuildError::BadRequest("empty source".into()));
        }
        if req.lang == Lang::C && self.tc.clang.is_none() {
            return Err(BuildError::BadRequest(
                "C is not available on this build server (no clang with wasm32 support); use Rust"
                    .into(),
            ));
        }
        let (mem, stack) = self.layout(req)?;

        let violations = policy::check(&req.source, req.lang);
        if !violations.is_empty() {
            let diagnostics = violations
                .into_iter()
                .take(MAX_ERRORS)
                .map(|v| Diagnostic {
                    line: Some(v.line as u32),
                    ..Diagnostic::error(v.message)
                })
                .collect();
            return Err(BuildError::Failed {
                stage: "policy",
                diagnostics,
            });
        }

        let key = sha256_hex(&[
            b"m5-build-v1",
            format!("{:?}/{:?}/{mem}/{stack}", req.lang, req.opt).as_bytes(),
            self.sdk_hash.as_bytes(),
            self.tc.fingerprint.as_bytes(),
            req.source.as_bytes(),
        ]);
        let cache_file = self
            .cfg
            .cache_dir
            .join("builds")
            .join(format!("{key}.wasm"));
        let warn_file = cache_file.with_extension("warnings.json");
        if let Ok(wasm) = std::fs::read(&cache_file) {
            let warnings = std::fs::read(&warn_file)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            if let Ok(mut out) = self.describe(wasm, mem, stack, warnings) {
                out.cached = true;
                out.build_ms = started.elapsed().as_millis() as u64;
                return Ok(out);
            }
        }

        let _slot = self.acquire()?;
        let scratch = ScratchDir(
            self.cfg
                .cache_dir
                .join("tmp")
                .join(format!("b-{}", unique())),
        );
        std::fs::create_dir_all(&scratch.0).map_err(|e| BuildError::Internal(e.to_string()))?;
        let src_path = scratch.0.join(req.lang.file_name());
        std::fs::write(&src_path, &req.source).map_err(|e| BuildError::Internal(e.to_string()))?;
        let out_path = scratch.0.join("app.wasm");

        let compiled = match req.lang {
            Lang::Rust => {
                let rlib = self.rust_sdk(req.opt)?;
                self.tc
                    .compile_rust(&self.cfg, &scratch.0, &rlib, req.opt, mem, stack)?
            }
            Lang::C => {
                self.tc
                    .compile_c(&self.cfg, &scratch.0, &self.sdk_dir, req.opt, mem, stack)?
            }
        };
        let mut warnings = compiled.warnings;
        if !compiled.ok {
            return Err(BuildError::Failed {
                stage: "compile",
                diagnostics: compiled.errors,
            });
        }
        let raw = std::fs::read(&out_path)
            .map_err(|e| BuildError::Internal(format!("compiler produced no output: {e}")))?;
        let mut wasm = apprt::wasm::strip_custom_sections(&raw, &[apprt::abi::MANIFEST_SECTION])
            .map_err(|e| BuildError::Internal(format!("compiler output unreadable: {e:?}")))?;
        if let Some(smaller) = self.tc.wasm_opt(&self.cfg, &scratch.0, &wasm, req.opt) {
            // Keep the optimised module only if the device runtime still accepts it.
            if self
                .describe(smaller.clone(), mem, stack, Vec::new())
                .is_ok()
            {
                wasm = smaller;
            }
        }
        warnings.truncate(MAX_WARNINGS);
        let mut out = self.describe(wasm, mem, stack, warnings)?;
        self.store(&cache_file, &warn_file, &out);
        out.build_ms = started.elapsed().as_millis() as u64;
        Ok(out)
    }

    /// Validates a module exactly as the device would and collects its description.
    pub fn check_wasm(&self, wasm: &[u8]) -> Result<apprt::AppStats, BuildError> {
        validate(wasm, &self.cfg.limits)
    }

    fn describe(
        &self,
        wasm: Vec<u8>,
        mem: u32,
        stack: u32,
        warnings: Vec<Diagnostic>,
    ) -> Result<BuildOutput, BuildError> {
        validate(&wasm, &self.cfg.limits)?;
        let info = apprt::inspect(&wasm)
            .map_err(|e| BuildError::Internal(format!("output unreadable: {e:?}")))?;
        let imports = info
            .imports
            .iter()
            .filter(|i| i.module == apprt::abi::MODULE)
            .map(|i| i.name.to_string())
            .collect();
        let memory = MemoryLayout {
            bytes: info.memory.map_or(mem, |m| m.initial_bytes as u32),
            stack,
            imported: info.memory.is_some_and(|m| m.imported),
        };
        Ok(BuildOutput {
            sha256: sha256_hex(&[&wasm]),
            imports,
            memory,
            manifest: info.manifest.raw().to_string(),
            heap_estimate: apprt::estimate_heap_bytes(&info),
            wasm,
            warnings,
            cached: false,
            build_ms: 0,
        })
    }

    fn store(&self, cache_file: &Path, warn_file: &Path, out: &BuildOutput) {
        let tmp = cache_file.with_extension(format!("tmp{}", unique()));
        if std::fs::write(&tmp, &out.wasm).is_ok() && std::fs::rename(&tmp, cache_file).is_ok() {
            if !out.warnings.is_empty() {
                if let Ok(json) = serde_json::to_vec(&out.warnings) {
                    let _ = std::fs::write(warn_file, json);
                }
            }
            self.prune_cache();
        }
    }

    fn prune_cache(&self) {
        let dir = self.cfg.cache_dir.join("builds");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "wasm"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        if files.len() <= self.cfg.max_cache_entries {
            return;
        }
        files.sort();
        let excess = files.len() - self.cfg.max_cache_entries;
        for (_, path) in files.into_iter().take(excess) {
            let _ = std::fs::remove_file(path.with_extension("warnings.json"));
            let _ = std::fs::remove_file(path);
        }
    }

    /// Compiles the SDK crate for the given optimisation level now, not at the first build of
    /// a Rust app (which then takes that much longer).
    pub fn prepare(&self, opt: Opt) -> Result<(), BuildError> {
        self.rust_sdk(opt).map(|_| ())
    }

    /// Compiles the SDK crate for the given optimisation level once and returns the rlib path.
    fn rust_sdk(&self, opt: Opt) -> Result<PathBuf, BuildError> {
        let tag = match opt {
            Opt::Size => "z",
            Opt::Speed => "3",
        };
        // Keyed by the Rust compiler alone: builders that differ in C support share the rlib.
        let rustc = sha256_hex(&[self.tc.rustc_version.as_bytes()]);
        let dir = self.sdk_dir.join(format!("rlib2-{tag}-{}", &rustc[..12]));
        let rlib = dir.join("libm5app.rlib");
        if rlib.exists() {
            return Ok(rlib);
        }
        // One compiler run for all builders and processes that share the cache: an rlib, once
        // in place, is never replaced. Two compilations of the SDK are different crates to
        // rustc (the output records the working directory), and an app compiler that reads the
        // path twice across a replacement fails with "found crates (`m5app` and `m5app`) with
        // colliding StableCrateId values".
        let internal = |e: std::io::Error| BuildError::Internal(e.to_string());
        let lock = std::fs::File::create(self.sdk_dir.join(format!("rlib2-{tag}.lock")))
            .map_err(internal)?;
        lock.lock().map_err(internal)?;
        if rlib.exists() {
            return Ok(rlib);
        }
        // Compile into a private directory and move the result into place, so that a reader
        // never sees a half-written rlib.
        let tmp = self.sdk_dir.join(format!("rlib2-{tag}.tmp{}", unique()));
        std::fs::create_dir_all(&tmp).map_err(|e| BuildError::Internal(e.to_string()))?;
        let compiled = self
            .tc
            .compile_sdk(&self.cfg, &self.sdk_dir.join("m5app"), &tmp, opt)
            .map_err(|e| BuildError::Internal(format!("cannot compile the SDK: {e}")));
        let moved = compiled.and_then(|()| {
            std::fs::create_dir_all(&dir)
                .and_then(|()| std::fs::rename(tmp.join("libm5app.rlib"), &rlib))
                .map_err(|e| BuildError::Internal(e.to_string()))
        });
        let _ = std::fs::remove_dir_all(&tmp);
        moved?;
        Ok(rlib)
    }
}

/// Replaces the file atomically if its content differs: another process that shares the cache
/// may be compiling it.
fn write_if_changed(path: &Path, data: &[u8]) -> Result<(), String> {
    if std::fs::read(path).is_ok_and(|old| old == data) {
        return Ok(());
    }
    let tmp = path.with_extension(format!("tmp{}", unique()));
    std::fs::write(&tmp, data)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("cannot write {}: {e}", path.display())
        })
}

/// A name part no other builder uses at the same time, in this process or in another one
/// that shares the cache directory.
pub(crate) fn unique() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{n}", std::process::id())
}

/// Edit distance, for "did you mean" suggestions on unknown imports.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut prev = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let cur = row[j];
            row[j] = (prev + (a[i - 1] != b[j - 1]) as usize)
                .min(row[j] + 1)
                .min(row[j - 1] + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// Loads the module with the device runtime under the device limits.
fn validate(wasm: &[u8], limits: &Limits) -> Result<apprt::AppStats, BuildError> {
    let options = LoadOptions {
        limits: limits.clone(),
        ..LoadOptions::default()
    };
    match App::load(wasm, options) {
        Ok(app) => Ok(app.stats()),
        Err(e) => {
            let mut d = Diagnostic::error(e.to_string());
            if let apprt::LoadError::UnknownImport { module, name } = &e {
                if module == apprt::abi::MODULE {
                    let best = apprt::api::IMPORTS
                        .iter()
                        .min_by_key(|i| distance(i.name, name))
                        .map(|i| i.name);
                    d.hint = best.map(|b| {
                        format!("`m5_v1` has no function `{name}`; the closest is `{b}`. Use the SDK wrappers instead of declaring imports yourself.")
                    });
                } else {
                    d.hint = Some(format!(
                        "the program references `{module}.{name}`, which does not exist on the device: there is no libc/std; only the m5app SDK is available"
                    ));
                }
            }
            if let apprt::LoadError::Limit { what, .. } = &e {
                d.hint = Some(format!(
                    "the app exceeds the device limit for {what}; make it smaller (fewer dependencies on formatting/float code, smaller static data) or lower `//@ mem=`"
                ));
            }
            Err(BuildError::Failed {
                stage: "validate",
                diagnostics: vec![d],
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_directives() {
        assert_eq!(parse_size("32k"), Some(32768));
        assert_eq!(parse_size("1M"), Some(1 << 20));
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("x"), None);
        let d = parse_directives("// hi\n//@ mem=64k stack=4k\nfn main(){}").unwrap();
        assert_eq!(
            d,
            Directives {
                memory: Some(65536),
                stack: Some(4096)
            }
        );
        assert_eq!(
            parse_directives("//@ mem=64k, stack=2048").unwrap().stack,
            Some(2048)
        );
        assert!(parse_directives("//@ speed=11").is_err());
        assert!(parse_directives("//@ mem").is_err());
        assert_eq!(
            parse_directives("fn main(){}").unwrap(),
            Directives::default()
        );
    }

    #[test]
    fn language_guess() {
        assert_eq!(Lang::guess(Some("a.c"), ""), Lang::C);
        assert_eq!(Lang::guess(Some("a.rs"), "#include"), Lang::Rust);
        assert_eq!(Lang::guess(None, "#include \"m5app.h\""), Lang::C);
        assert_eq!(Lang::guess(None, "fn main() {}"), Lang::Rust);
    }

    #[test]
    fn edit_distance() {
        assert_eq!(distance("fill_rect", "fill_rect"), 0);
        assert_eq!(distance("fil_rect", "fill_rect"), 1);
        assert_eq!(distance("", "abc"), 3);
    }
}
