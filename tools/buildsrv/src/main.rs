//! `buildsrv`: build server and command-line builder for MicroStation apps.

use buildsrv::{BuildError, BuildRequest, Builder, Config, Lang, Opt};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "\
buildsrv - build MicroStation apps (single Rust or C file -> wasm)

usage:
  buildsrv serve [--listen ADDR] [common options]     HTTP server (default 127.0.0.1:8377)
  buildsrv build FILE [-o OUT.wasm] [--lang rust|c] [--opt size|speed] [--mem SIZE] [--stack SIZE]
  buildsrv check FILE.wasm                            validate a module against the device limits
  buildsrv api                                        print the API reference (API.md)

common options:
  --cache DIR     cache and scratch directory (default: $M5_BUILD_CACHE or the system temp dir)
  --clang PATH    clang with wasm32 support for C apps (default: $M5_CLANG, then `clang`)
  --jobs N        concurrent builds (default 2)
  --timeout SECS  compiler time limit (default 30)
  --no-unshare    do not wrap compilers in `unshare -r -n`
";

fn fail(msg: impl AsRef<str>) -> ExitCode {
    eprintln!("buildsrv: {}", msg.as_ref());
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(command) = args.next() else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };
    let cache = std::env::var_os("M5_BUILD_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("m5-buildsrv"));
    let mut cfg = Config::new(cache);
    let mut listen = "127.0.0.1:8377".to_string();
    let mut file = None;
    let mut out = None;
    let mut lang = None;
    let mut opt = Opt::Size;
    let (mut mem, mut stack) = (None, None);
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        let r: Result<(), String> = (|| {
            match a.as_str() {
                "--cache" => cfg.cache_dir = value("--cache")?.into(),
                "--clang" => cfg.clang = Some(value("--clang")?.into()),
                "--jobs" => {
                    cfg.max_concurrent = value("--jobs")?.parse().map_err(|_| "bad --jobs")?
                }
                "--timeout" => {
                    let secs: u64 = value("--timeout")?.parse().map_err(|_| "bad --timeout")?;
                    cfg.compile_timeout = std::time::Duration::from_secs(secs);
                }
                "--no-unshare" => cfg.use_unshare = false,
                "--listen" => listen = value("--listen")?,
                "-o" | "--output" => out = Some(PathBuf::from(value("-o")?)),
                "--lang" => {
                    let v = value("--lang")?;
                    lang = Some(Lang::from_name(&v).ok_or(format!("unknown language `{v}`"))?);
                }
                "--opt" => {
                    opt = match value("--opt")?.as_str() {
                        "size" => Opt::Size,
                        "speed" => Opt::Speed,
                        o => return Err(format!("unknown --opt `{o}`")),
                    }
                }
                "--mem" => {
                    let v = value("--mem")?;
                    mem = Some(buildsrv::parse_size(&v).ok_or(format!("bad size `{v}`"))?);
                }
                "--stack" => {
                    let v = value("--stack")?;
                    stack = Some(buildsrv::parse_size(&v).ok_or(format!("bad size `{v}`"))?);
                }
                "-h" | "--help" => return Err(String::new()),
                _ if a.starts_with('-') => return Err(format!("unknown option `{a}`")),
                _ => file = Some(PathBuf::from(&a)),
            }
            Ok(())
        })();
        if let Err(e) = r {
            if e.is_empty() {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            return fail(e);
        }
    }
    if command == "api" {
        print!("{}", buildsrv::sdk::API_MD);
        return ExitCode::SUCCESS;
    }
    if matches!(command.as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let builder = match Builder::new(cfg) {
        Ok(b) => b,
        Err(e) => return fail(e),
    };
    match command.as_str() {
        "serve" => {
            let h = builder.health();
            let listener = match std::net::TcpListener::bind(&listen) {
                Ok(l) => l,
                Err(e) => return fail(format!("cannot listen on {listen}: {e}")),
            };
            eprintln!(
                "buildsrv listening on http://{} (rust: {}; c: {}; wasm-opt: {}; sandbox: {})",
                listener.local_addr().map_or(listen, |a| a.to_string()),
                h.rustc,
                h.clang.as_deref().unwrap_or("not available"),
                if h.wasm_opt { "yes" } else { "no" },
                h.sandbox
            );
            buildsrv::server::serve(Arc::new(builder), listener);
            ExitCode::SUCCESS
        }
        "build" => {
            let Some(file) = file else {
                return fail("build: no source file given");
            };
            let source = match std::fs::read_to_string(&file) {
                Ok(s) => s,
                Err(e) => return fail(format!("{}: {e}", file.display())),
            };
            let lang = lang.unwrap_or_else(|| Lang::guess(file.to_str(), &source));
            let req = BuildRequest {
                lang,
                source,
                opt,
                memory: mem,
                stack,
            };
            match builder.build(&req) {
                Ok(built) => {
                    let out = out.unwrap_or_else(|| file.with_extension("wasm"));
                    if let Err(e) = std::fs::write(&out, &built.wasm) {
                        return fail(format!("{}: {e}", out.display()));
                    }
                    eprint!("{}", buildsrv::render_diagnostics(&built.warnings));
                    eprintln!(
                        "{}: {} bytes, memory {} (stack {}), {} imports, ~{} KiB heap on device, {} ms{}",
                        out.display(),
                        built.wasm.len(),
                        built.memory.bytes,
                        built.memory.stack,
                        built.imports.len(),
                        built.heap_estimate.div_ceil(1024),
                        built.build_ms,
                        if built.cached { " (cached)" } else { "" }
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprint!("{}", e.to_text());
                    ExitCode::from(if matches!(e, BuildError::Failed { .. }) {
                        1
                    } else {
                        2
                    })
                }
            }
        }
        "check" => {
            let Some(file) = file else {
                return fail("check: no file given");
            };
            let wasm = match std::fs::read(&file) {
                Ok(w) => w,
                Err(e) => return fail(format!("{}: {e}", file.display())),
            };
            match builder.check_wasm(&wasm) {
                Ok(stats) => {
                    println!(
                        "{}: ok, {} bytes, memory {} bytes, {} imports, {} functions, ~{} KiB heap",
                        file.display(),
                        stats.wasm_bytes,
                        stats.memory_bytes,
                        stats.imports,
                        stats.functions,
                        stats.heap_estimate_bytes.div_ceil(1024)
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprint!("{}", e.to_text());
                    ExitCode::from(1)
                }
            }
        }
        other => fail(format!("unknown command `{other}`\n{USAGE}")),
    }
}
