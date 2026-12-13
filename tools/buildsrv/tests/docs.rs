//! The published API reference must be true: its example programs build and run, every Rust
//! function it names exists in the SDK, and the CLI works on the shipped examples.

use apprt::testhost::TestHost;
use apprt::{App, ExitReason, LoadOptions};
use buildsrv::{testutil, Lang};

const API_MD: &str = buildsrv::sdk::API_MD;

/// Fenced code blocks of the given language.
fn blocks(lang: &str) -> Vec<&'static str> {
    let open = format!("```{lang}\n");
    let mut out = Vec::new();
    let mut rest = API_MD;
    while let Some(start) = rest.find(&open) {
        let body = &rest[start + open.len()..];
        let end = body.find("\n```").expect("unterminated code block");
        out.push(&body[..end + 1]);
        rest = &body[end + 4..];
    }
    out
}

#[test]
fn example_programs_in_api_md_build_and_run() {
    let rust: Vec<_> = blocks("rust")
        .into_iter()
        .filter(|b| b.contains("m5app::app!(main, name"))
        .filter(|b| b.contains("fn main() {\n"))
        .collect();
    assert_eq!(rust.len(), 3, "expected three complete Rust examples");
    let c: Vec<_> = blocks("c")
        .into_iter()
        .filter(|b| b.contains("M5_APP("))
        .collect();
    assert_eq!(c.len(), 1);
    let mut programs: Vec<(Lang, &str)> = rust.into_iter().map(|s| (Lang::Rust, s)).collect();
    if testutil::builder().has_c() {
        programs.extend(c.into_iter().map(|s| (Lang::C, s)));
    }
    for (lang, source) in programs {
        let out = testutil::build(lang, source).unwrap_or_else(|e| {
            panic!("API.md example does not build:\n{}\n{source}", e.to_text())
        });
        assert!(out.warnings.is_empty(), "{:?}\n{source}", out.warnings);
        for mut host in [TestHost::new(), TestHost::epaper()] {
            host.route(
                "https://",
                200,
                br#"{"full_name":"rust-lang/rust","stargazers_count":123456}"#,
            );
            host.tap(100, 50, 50);
            host.key(300, apprt::Key::A);
            let mut app = App::load(&out.wasm, LoadOptions::default()).unwrap();
            let reason = host.run_frames(&mut app, 6);
            assert_eq!(reason, ExitReason::Killed, "{}\n{source}", host.log_text());
            assert!(
                host.fb.count_not(host.fb.pixel(0, 0)) > 50,
                "nothing was drawn\n{source}"
            );
        }
    }
}

#[test]
fn every_rust_function_named_in_api_md_exists() {
    let reference = blocks("rust")
        .into_iter()
        .find(|b| b.starts_with("// gfx:"))
        .expect("the Rust reference block");
    // Collect `module::function(` and `module::Type::function(` paths.
    let modules = [
        "gfx", "input", "time", "audio", "fs", "kv", "http", "json", "sys", "math",
    ];
    let mut paths: Vec<String> = Vec::new();
    for m in modules {
        let needle = format!("{m}::");
        let mut rest = reference;
        while let Some(i) = rest.find(&needle) {
            let boundary = i == 0 || !rest.as_bytes()[i - 1].is_ascii_alphanumeric();
            let tail = &rest[i..];
            let len = tail
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                .unwrap_or(tail.len());
            if boundary && tail[len..].starts_with('(') {
                paths.push(tail[..len].to_string());
            }
            rest = &rest[i + needle.len()..];
        }
    }
    paths.sort();
    paths.dedup();
    assert!(paths.len() > 70, "only {} paths found", paths.len());
    let mut source = String::from("#![no_std]\n#![no_main]\n#![allow(path_statements)]\nuse m5app::prelude::*;\nfn main() {\n");
    for p in &paths {
        source.push_str(&format!("    let _ = {p};\n"));
    }
    // Methods and types the reference mentions without a module path.
    source.push_str(
        "    let _ = (fs::File::read, fs::File::write, fs::File::write_all, fs::File::seek, fs::File::seek_end);\n\
         \x20   let _ = (http::Response::status, http::Response::header, http::Response::read, http::Response::read_all);\n\
         \x20   let _ = (time::DateTime::weekday_name, time::DateTime::month_name);\n\
         \x20   let c = sys::caps();\n\
         \x20   let _ = (c.keys, c.speaker, c.mic, c.full_duplex, c.sd_card, c.battery, c.vibration, c.rtc, c.imu, c.touch, c.mono, c.slow, c.keys_mask, c.frame_ms);\n\
         \x20   let _ = (Font::Small, Font::Medium, Font::Large, Font::Huge, Key::A, Key::B, Key::C);\n\
         \x20   let _ = [BLACK, WHITE, RED, GREEN, BLUE, YELLOW, CYAN, MAGENTA, ORANGE, GRAY, DARK_GRAY, rgb(1, 2, 3)];\n\
         \x20   let _: Option<(Vec<u8>, String, Box<u8>, StrBuf<8>, Error)> = None;\n\
         }\nm5app::app!(main, name = \"surface\");\n",
    );
    if let Err(e) = testutil::build(Lang::Rust, &source) {
        panic!(
            "API.md names something the SDK does not have:\n{}",
            e.to_text()
        );
    }
}

#[test]
fn error_codes_in_api_md_match_the_abi() {
    for (errno, name, _) in apprt::Errno::ALL {
        let entry = format!("{name} {}", errno.code());
        assert!(API_MD.contains(&entry), "API.md lacks `{entry}`");
        assert!(buildsrv::sdk::C_HEADER.contains(&format!("M5_ERR_{name} = {}", errno.code())));
    }
}

#[test]
fn cli_builds_and_checks() {
    let exe = env!("CARGO_BIN_EXE_buildsrv");
    let dir = std::env::temp_dir().join(format!("m5-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("clock.wasm");
    let cache = testutil::builder().config().cache_dir.clone();
    let run = |args: &[&str]| {
        std::process::Command::new(exe)
            .args(args)
            .arg("--cache")
            .arg(&cache)
            .output()
            .expect("run buildsrv")
    };
    let src = testutil::examples_dir().join("clock.rs");
    let o = run(&["build", src.to_str().unwrap(), "-o", out.to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stderr).contains("memory 16384 (stack 4096)"));
    let wasm = std::fs::read(&out).unwrap();
    assert_eq!(apprt::inspect(&wasm).unwrap().manifest.name(), "clock");

    let o = run(&["check", out.to_str().unwrap()]);
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stdout).contains(": ok, "));

    // A broken source: exit code 1 and diagnostics on stderr.
    let bad = dir.join("bad.rs");
    std::fs::write(
        &bad,
        "#![no_std]\n#![no_main]\nfn main() { nope(); }\nm5app::app!(main);\n",
    )
    .unwrap();
    let o = run(&["build", bad.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("cannot find function `nope`"));
    // Not a wasm file.
    let o = run(&["check", bad.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("not a wasm binary"));

    let o = run(&["api"]);
    assert_eq!(String::from_utf8_lossy(&o.stdout), API_MD);
    let _ = std::fs::remove_dir_all(&dir);
}
