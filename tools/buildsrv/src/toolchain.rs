//! Compiler invocation: detection, sandboxed execution with limits, diagnostics parsing.

use crate::{BuildError, Config, Diagnostic, Opt, MAX_ERRORS, MAX_RENDERED, MAX_WARNINGS};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Most bytes kept from each of a compiler's output streams.
const MAX_OUTPUT: usize = 1 << 20;

/// The compilers found on this machine.
pub struct Toolchain {
    pub rustc: PathBuf,
    pub rustc_version: String,
    sysroot: PathBuf,
    pub clang: Option<PathBuf>,
    pub clang_version: Option<String>,
    pub wasm_opt: Option<PathBuf>,
    /// `unshare -r -n` works here.
    pub unshare: bool,
    /// Changes whenever a compiler changes (part of the cache key).
    pub fingerprint: String,
}

pub struct Compiled {
    pub ok: bool,
    pub errors: Vec<Diagnostic>,
    pub warnings: Vec<Diagnostic>,
}

struct Output {
    status: Option<i32>,
    stderr: Vec<u8>,
    timed_out: bool,
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn version_line(program: &Path) -> Option<String> {
    let out = Command::new(program).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()?
            .trim()
            .to_string(),
    )
}

fn read_capped(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            let room = MAX_OUTPUT.saturating_sub(kept.len());
            kept.extend_from_slice(&buf[..n.min(room)]);
        }
        kept
    })
}

impl Toolchain {
    pub fn detect(cfg: &Config) -> Result<Toolchain, String> {
        let rustc = which("rustc").ok_or("rustc not found on PATH")?;
        let rustc_version = version_line(&rustc).ok_or("rustc --version failed")?;
        let sysroot = Command::new(&rustc)
            .args(["--print", "sysroot"])
            .output()
            .map_err(|e| e.to_string())?;
        let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot.stdout).trim());
        if !sysroot.join("lib/rustlib/wasm32-unknown-unknown").is_dir() {
            return Err(
                "the Rust target wasm32-unknown-unknown is not installed (rustup target add wasm32-unknown-unknown)"
                    .into(),
            );
        }
        // Call the real compiler, not the rustup proxy: the proxy needs HOME, which compilers
        // do not get here.
        let real = sysroot.join("bin/rustc");
        let rustc = if real.is_file() { real } else { rustc };
        let unshare = cfg.use_unshare
            && which("unshare").is_some_and(|u| {
                Command::new(u)
                    .args(["-r", "-n", "true"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            });
        let mut tc = Toolchain {
            rustc,
            rustc_version,
            sysroot,
            clang: None,
            clang_version: None,
            wasm_opt: which("wasm-opt"),
            unshare,
            fingerprint: String::new(),
        };
        let candidates = [
            cfg.clang.clone(),
            std::env::var_os("M5_CLANG").map(PathBuf::from),
            which("clang"),
        ];
        for clang in candidates.into_iter().flatten() {
            if tc.clang_works(cfg, &clang) {
                tc.clang_version = version_line(&clang);
                tc.clang = Some(clang);
                break;
            }
        }
        tc.fingerprint = crate::sha256_hex(&[
            tc.rustc_version.as_bytes(),
            tc.clang_version.clone().unwrap_or_default().as_bytes(),
            tc.wasm_opt
                .as_deref()
                .and_then(version_line)
                .unwrap_or_default()
                .as_bytes(),
        ]);
        Ok(tc)
    }

    /// A clang is usable if it can link a trivial freestanding wasm32 module with 1-byte pages.
    fn clang_works(&self, cfg: &Config, clang: &Path) -> bool {
        let dir = cfg
            .cache_dir
            .join("tmp")
            .join(format!("probe-{}", crate::unique()));
        if std::fs::create_dir_all(&dir).is_err() {
            return false;
        }
        let ok = std::fs::write(dir.join("app.c"), "void app_main(void) {}\n").is_ok()
            && self
                .run(
                    cfg,
                    self.c_command(clang, &dir, &dir, Opt::Size, 4096, 1024),
                    &dir,
                )
                .is_ok_and(|o| o.status == Some(0))
            && dir.join("app.wasm").is_file();
        let _ = std::fs::remove_dir_all(&dir);
        ok
    }

    /// Runs a compiler with a cleared environment, resource limits, its own process group, a
    /// wall-clock timeout and capped output. `cwd` is the only directory it is meant to touch.
    fn run(&self, cfg: &Config, mut cmd: Command, cwd: &Path) -> Result<Output, BuildError> {
        let program = cmd.get_program().to_owned();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_owned()).collect();
        if self.unshare {
            cmd = Command::new("unshare");
            cmd.args(["-r", "-n", "--"]).arg(&program).args(&args);
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        cmd.current_dir(cwd)
            .env_clear()
            .env("PATH", path)
            .env("HOME", cwd)
            .env("TMPDIR", cwd)
            .env("LANG", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0);
        let cpu_secs = cfg.compile_timeout.as_secs().max(1) + 5;
        // SAFETY: only async-signal-safe libc calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let set = |res, soft: u64| {
                    let lim = libc::rlimit {
                        rlim_cur: soft as libc::rlim_t,
                        rlim_max: soft as libc::rlim_t,
                    };
                    libc::setrlimit(res, &lim);
                };
                set(libc::RLIMIT_CPU, cpu_secs);
                set(libc::RLIMIT_FSIZE, 64 << 20);
                set(libc::RLIMIT_AS, 4 << 30);
                set(libc::RLIMIT_CORE, 0);
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| BuildError::Internal(format!("cannot start {program:?}: {e}")))?;
        let err = read_capped(child.stderr.take().expect("piped"));
        let deadline = Instant::now() + cfg.compile_timeout;
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s.code(),
                Ok(None) => {}
                Err(e) => return Err(BuildError::Internal(e.to_string())),
            }
            if Instant::now() >= deadline {
                timed_out = true;
                // Kill the whole process group (compiler plus linker).
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        Ok(Output {
            status,
            stderr: err.join().unwrap_or_default(),
            timed_out,
        })
    }

    /// Compiler output with the server's own paths replaced, so that messages are stable and do
    /// not describe the build machine.
    fn sanitize(&self, cfg: &Config, stderr: &[u8]) -> String {
        let mut text = String::from_utf8_lossy(stderr).into_owned();
        let mut replace = |path: &Path, with: &str| {
            let p = path.to_string_lossy();
            if p.len() > 1 {
                text = text.replace(p.as_ref(), with);
            }
        };
        replace(&cfg.cache_dir.join("tmp"), "<build>");
        replace(&cfg.cache_dir, "<sdk>");
        replace(&self.sysroot, "<rust>");
        if let Some(clang) = self
            .clang
            .as_deref()
            .and_then(|c| c.parent())
            .and_then(|b| b.parent())
        {
            replace(clang, "<clang>");
        }
        if let Some(home) = std::env::var_os("HOME") {
            replace(Path::new(&home), "~");
        }
        text
    }

    fn rust_base(&self, opt: Opt) -> Command {
        let mut c = Command::new(&self.rustc);
        c.args(["--edition", "2021", "--target", "wasm32-unknown-unknown"])
            .args([
                "-C",
                "panic=abort",
                "-C",
                "codegen-units=1",
                "-C",
                "debuginfo=0",
            ])
            .args([
                "-C",
                match opt {
                    Opt::Size => "opt-level=z",
                    Opt::Speed => "opt-level=3",
                },
            ])
            .args(["--error-format", "json"]);
        c
    }

    pub fn compile_sdk(
        &self,
        cfg: &Config,
        src: &Path,
        out_dir: &Path,
        opt: Opt,
    ) -> Result<(), String> {
        let mut c = self.rust_base(opt);
        // Diagnostics that point into the SDK then say `m5app/gfx.rs`, not a server path.
        c.args(["--crate-type", "rlib", "--crate-name", "m5app"])
            .arg(format!("--remap-path-prefix={}=m5app", src.display()))
            .args(["--cfg", "feature=\"alloc\""])
            .arg("-o")
            .arg(out_dir.join("libm5app.rlib"))
            .arg(src.join("lib.rs"));
        let out = self.run(cfg, c, out_dir).map_err(|e| e.to_text())?;
        if out.timed_out {
            return Err(format!("timed out after {:?}", cfg.compile_timeout));
        }
        if out.status != Some(0) {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        Ok(())
    }

    pub fn compile_rust(
        &self,
        cfg: &Config,
        dir: &Path,
        rlib: &Path,
        opt: Opt,
        mem: u32,
        stack: u32,
    ) -> Result<Compiled, BuildError> {
        let mut c = self.rust_base(opt);
        c.args(["--crate-type", "cdylib", "--crate-name", "app"])
            .args(["-C", "lto=fat", "-C", "strip=symbols"])
            .arg("--extern")
            .arg(format!("m5app={}", rlib.display()));
        for arg in [
            "--import-memory".to_string(),
            "--page-size=1".to_string(),
            format!("--initial-memory={mem}"),
            format!("--max-memory={mem}"),
            format!("-zstack-size={stack}"),
            "--stack-first".to_string(),
        ] {
            c.arg("-C").arg(format!("link-arg={arg}"));
        }
        c.args(["-o", "app.wasm", "app.rs"]);
        let out = self.run(cfg, c, dir)?;
        if out.timed_out {
            return Err(BuildError::Timeout);
        }
        let (errors, warnings) = parse_rustc(&self.sanitize(cfg, &out.stderr));
        let ok = out.status == Some(0);
        if !ok && errors.is_empty() {
            return Err(BuildError::Internal(format!(
                "rustc failed without diagnostics (status {:?}): {}",
                out.status,
                tail(&out.stderr)
            )));
        }
        Ok(Compiled {
            ok,
            errors,
            warnings,
        })
    }

    fn c_command(
        &self,
        clang: &Path,
        dir: &Path,
        sdk_dir: &Path,
        opt: Opt,
        mem: u32,
        stack: u32,
    ) -> Command {
        let _ = dir;
        let mut c = Command::new(clang);
        c.args([
            "--target=wasm32",
            "-std=gnu17",
            "-nostdlib",
            "-ffreestanding",
            "-nostdlibinc",
        ])
        .arg(match opt {
            Opt::Size => "-Oz",
            Opt::Speed => "-O2",
        })
        .args([
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-Wno-unused-function",
        ])
        .args([
            "-fno-color-diagnostics",
            "-ferror-limit=20",
            "-fvisibility=hidden",
        ])
        .arg("-I")
        .arg(sdk_dir)
        .args([
            "-Wl,--no-entry",
            "-Wl,--strip-all",
            "-Wl,--import-memory",
            "-Wl,--page-size=1",
        ])
        .arg(format!("-Wl,--initial-memory={mem}"))
        .arg(format!("-Wl,--max-memory={mem}"))
        .arg(format!("-Wl,-z,stack-size={stack}"))
        .args(["-Wl,--stack-first", "-o", "app.wasm", "app.c"]);
        c
    }

    pub fn compile_c(
        &self,
        cfg: &Config,
        dir: &Path,
        sdk_dir: &Path,
        opt: Opt,
        mem: u32,
        stack: u32,
    ) -> Result<Compiled, BuildError> {
        let clang = self.clang.as_ref().expect("checked by the caller");
        let out = self.run(
            cfg,
            self.c_command(clang, dir, sdk_dir, opt, mem, stack),
            dir,
        )?;
        if out.timed_out {
            return Err(BuildError::Timeout);
        }
        let (errors, warnings) = parse_clang(&self.sanitize(cfg, &out.stderr));
        let ok = out.status == Some(0);
        if !ok && errors.is_empty() {
            return Err(BuildError::Internal(format!(
                "clang failed without diagnostics (status {:?}): {}",
                out.status,
                tail(&out.stderr)
            )));
        }
        Ok(Compiled {
            ok,
            errors,
            warnings,
        })
    }

    /// Runs `wasm-opt` if present. Returns the optimised module, or `None` if the tool is
    /// missing, fails, or does not make the module smaller.
    pub fn wasm_opt(&self, cfg: &Config, dir: &Path, wasm: &[u8], opt: Opt) -> Option<Vec<u8>> {
        let tool = self.wasm_opt.as_ref()?;
        std::fs::write(dir.join("in.wasm"), wasm).ok()?;
        let mut c = Command::new(tool);
        c.arg(match opt {
            Opt::Size => "-Oz",
            Opt::Speed => "-O3",
        })
        .args([
            "--enable-bulk-memory",
            "--enable-sign-ext",
            "--enable-mutable-globals",
            "--enable-nontrapping-float-to-int",
            "--enable-multivalue",
            "--enable-reference-types",
            "--enable-custom-page-sizes",
            "in.wasm",
            "-o",
            "opt.wasm",
        ]);
        let out = self.run(cfg, c, dir).ok()?;
        if out.status != Some(0) {
            return None;
        }
        let optimised = std::fs::read(dir.join("opt.wasm")).ok()?;
        let optimised =
            apprt::wasm::strip_custom_sections(&optimised, &[apprt::abi::MANIFEST_SECTION]).ok()?;
        (optimised.len() < wasm.len()).then_some(optimised)
    }
}

fn tail(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let start = s.len().saturating_sub(600);
    s[s.char_indices()
        .map(|(i, _)| i)
        .find(|&i| i >= start)
        .unwrap_or(0)..]
        .to_string()
}

fn clip(text: &str) -> String {
    let mut s = text.trim_end().to_string();
    if s.len() > MAX_RENDERED {
        let mut end = MAX_RENDERED;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("\n[...]");
    }
    s
}

/// Advice for errors that are typical for this environment rather than ordinary typos.
fn hint_for(message: &str, rendered: &str) -> Option<String> {
    let m = message;
    let has = |needles: &[&str]| {
        needles
            .iter()
            .any(|n| m.contains(n) || rendered.contains(n))
    };
    if has(&[
        "can't find crate for `std`",
        "use of unresolved module or unlinked crate `std`",
        "use of undeclared crate or module `std`",
        "could not find `std`",
    ]) {
        return Some("apps are `#![no_std]`: there is no `std`. Use `core::..`, `alloc::..` (Vec, String, format! come with `use m5app::prelude::*;`) and the m5app modules (time, fs, http, ...).".into());
    }
    if has(&[
        "cannot find macro `println`",
        "cannot find macro `print`",
        "cannot find macro `eprintln`",
        "cannot find macro `dbg`",
    ]) {
        return Some("there is no console: use `log!(\"x = {}\", x);` (m5app) to write to the app log, or draw text with `gfx::text`.".into());
    }
    if has(&["duplicate lang item"]) && has(&["panic_impl"]) {
        return Some("the file must start with `#![no_std]` and `#![no_main]` (there is no `std`), and must not define its own panic handler: m5app provides it.".into());
    }
    if has(&["`#[panic_handler]` function required"]) {
        return Some(
            "m5app provides the panic handler: keep `use m5app::prelude::*;` in the file.".into(),
        );
    }
    if has(&[
        "requires `start` lang_item",
        "`main` function not found",
        "consider adding a `main` function",
    ]) {
        return Some("an app starts with `#![no_std]` and `#![no_main]` and ends with `m5app::app!(main, name = \"...\");`.".into());
    }
    if has(&[
        "no method named `sin`",
        "no method named `cos`",
        "no method named `sqrt`",
        "no method named `powf`",
        "no method named `floor`",
        "no method named `abs` found for type `f32`",
        "no method named `round`",
    ]) {
        return Some("float math methods need `std`. Use `math::sin`, `math::cos`, `math::sqrt`, `math::abs` (radians) or the integer `math::isin(deg)`/`math::icos(deg)` (result * 1024) from m5app.".into());
    }
    if has(&[
        "undefined symbol: malloc",
        "undefined symbol: free",
        "undefined symbol: printf",
        "undefined symbol: sprintf",
        "undefined symbol: puts",
        "undefined symbol: sin",
        "undefined symbol: cos",
        "undefined symbol: sqrt",
        "undefined symbol: rand",
        "undefined symbol: strcpy",
        "undefined symbol: strcmp",
    ]) {
        return Some("there is no libc. Use what m5app.h provides: m5_snprintf/m5_logf/m5_printf, memcpy/memset/strlen, m5_isin/m5_icos, m5_random; use static arrays instead of malloc.".into());
    }
    if has(&["undefined symbol: app_main"]) || (has(&["undefined symbol"]) && has(&["m5_"])) {
        return Some("check the name against the function list in API.md; C apps need `M5_APP(\"name\");` followed by `void app_main(void) { ... }`.".into());
    }
    if has(&["file not found"]) && has(&["#include"]) {
        return Some("only \"m5app.h\" and the freestanding headers (<stdint.h>, <stddef.h>, <stdbool.h>, <stdarg.h>) exist.".into());
    }
    None
}

/// Parses `rustc --error-format=json` output into errors and warnings.
pub fn parse_rustc(stderr: &str) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
    let (mut errors, mut warnings) = (Vec::new(), Vec::new());
    let mut plain = String::new();
    for line in stderr.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            if !line.trim().is_empty() {
                plain.push_str(line);
                plain.push('\n');
            }
            continue;
        };
        let level = v["level"].as_str().unwrap_or("");
        let message = v["message"].as_str().unwrap_or("").to_string();
        if message.starts_with("aborting due to")
            || message.contains("warning emitted")
            || message.contains("warnings emitted")
            || message.starts_with("For more information about")
        {
            continue;
        }
        let span = v["spans"]
            .as_array()
            .and_then(|s| s.iter().find(|s| s["is_primary"] == true).or(s.first()));
        let rendered = clip(v["rendered"].as_str().unwrap_or(""));
        let d = Diagnostic {
            level: if level.starts_with("error") {
                "error"
            } else {
                "warning"
            }
            .to_string(),
            hint: hint_for(&message, &rendered),
            message,
            code: v["code"]["code"].as_str().map(str::to_string),
            line: span
                .and_then(|s| s["line_start"].as_u64())
                .map(|n| n as u32),
            col: span
                .and_then(|s| s["column_start"].as_u64())
                .map(|n| n as u32),
            rendered,
        };
        match level {
            "error" | "error: internal compiler error" if errors.len() < MAX_ERRORS => {
                errors.push(d);
            }
            "warning" if warnings.len() < MAX_WARNINGS => warnings.push(d),
            _ => {}
        }
    }
    if errors.is_empty() && plain.contains("error") {
        // Linker errors and the like arrive as plain text.
        let rendered = clip(&plain);
        errors.push(Diagnostic {
            level: "error".into(),
            message: plain
                .lines()
                .find(|l| l.contains("error"))
                .unwrap_or("build failed")
                .to_string(),
            code: None,
            line: None,
            col: None,
            hint: hint_for(&plain, ""),
            rendered,
        });
    }
    (errors, warnings)
}

/// Parses clang's text diagnostics (`app.c:3:5: error: message` followed by context lines).
pub fn parse_clang(stderr: &str) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
    let (mut errors, mut warnings): (Vec<Diagnostic>, Vec<Diagnostic>) = (Vec::new(), Vec::new());
    // (is_error, diagnostic); notes and code frames are appended to the latest entry.
    let mut all: Vec<(bool, Diagnostic)> = Vec::new();
    for line in stderr.lines() {
        if line.contains(" generated.") || line.starts_with("clang: error: linker command failed") {
            continue;
        }
        let head = parse_clang_head(line);
        match head {
            Some((line_no, col, level, message)) if level != "note" => {
                all.push((
                    level != "warning",
                    Diagnostic {
                        level: if level == "warning" {
                            "warning"
                        } else {
                            "error"
                        }
                        .into(),
                        message: message.to_string(),
                        code: None,
                        line: line_no,
                        col,
                        rendered: line.to_string(),
                        hint: None,
                    },
                ));
            }
            _ => {
                if let Some((_, d)) = all.last_mut() {
                    d.rendered.push('\n');
                    d.rendered.push_str(line);
                }
            }
        }
    }
    for (is_error, mut d) in all {
        d.rendered = clip(&d.rendered);
        d.hint = hint_for(&d.message, &d.rendered);
        if is_error {
            if errors.len() < MAX_ERRORS {
                errors.push(d);
            }
        } else if warnings.len() < MAX_WARNINGS {
            warnings.push(d);
        }
    }
    (errors, warnings)
}

/// Recognises `file:line:col: level: message`, `wasm-ld: error: message` and
/// `clang: error: message`. Returns `(line, col, level, message)`.
fn parse_clang_head(line: &str) -> Option<(Option<u32>, Option<u32>, &str, &str)> {
    for level in ["fatal error", "error", "warning", "note"] {
        let marker = format!(": {level}: ");
        let Some(pos) = line.find(&marker) else {
            continue;
        };
        let (loc, message) = (&line[..pos], &line[pos + marker.len()..]);
        let level = if level == "fatal error" {
            "error"
        } else {
            level
        };
        let mut parts = loc.rsplitn(3, ':');
        let col = parts.next().and_then(|c| c.parse().ok());
        let line_no = parts.next().and_then(|l| l.parse().ok());
        return match (line_no, col) {
            (Some(l), Some(c)) => Some((Some(l), Some(c), level, message)),
            _ if loc.ends_with("ld") || loc.ends_with("clang") || loc.contains("wasm-ld") => {
                Some((None, None, level, message))
            }
            _ => None,
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_clang_output() {
        let text = "app.c:4:5: error: call to undeclared function 'foo'; ISO C99 and later do not support implicit function declarations [-Wimplicit-function-declaration]\n    4 |     foo();\n      |     ^\napp.c:2:9: warning: unused variable 'x' [-Wunused-variable]\n    2 |     int x;\n      |         ^\n1 warning and 1 error generated.\n";
        let (e, w) = parse_clang(text);
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].line, e[0].col), (Some(4), Some(5)));
        assert!(e[0].rendered.contains("foo();"));
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].line, Some(2));
        let (e, _) = parse_clang("wasm-ld: error: /tmp/x.o: undefined symbol: malloc\nclang: error: linker command failed with exit code 1 (use -v to see invocation)\n");
        assert_eq!(e.len(), 1);
        assert!(e[0].hint.as_deref().unwrap().contains("no libc"));
    }

    #[test]
    fn parses_rustc_json() {
        let text = r#"{"$message_type":"diagnostic","message":"cannot find value `x` in this scope","code":{"code":"E0425","explanation":null},"level":"error","spans":[{"file_name":"app.rs","byte_start":1,"byte_end":2,"line_start":7,"line_end":7,"column_start":13,"column_end":14,"is_primary":true,"text":[],"label":"not found","suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[],"rendered":"error[E0425]: cannot find value `x` in this scope\n --> app.rs:7:13\n"}
{"$message_type":"diagnostic","message":"aborting due to 1 previous error","code":null,"level":"error","spans":[],"children":[],"rendered":"error: aborting due to 1 previous error\n\n"}"#;
        let (e, w) = parse_rustc(text);
        assert_eq!(e.len(), 1);
        assert!(w.is_empty());
        assert_eq!(e[0].code.as_deref(), Some("E0425"));
        assert_eq!((e[0].line, e[0].col), (Some(7), Some(13)));
    }
}
