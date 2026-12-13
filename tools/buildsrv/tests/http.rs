//! End-to-end: every example goes through the HTTP API and the result runs in the device
//! runtime; error paths return diagnostics an LLM can act on.

use apprt::testhost::TestHost;
use apprt::{App, ExitReason, LoadOptions};
use base64::Engine as _;
use buildsrv::testutil;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};

fn server() -> SocketAddr {
    static ADDR: OnceLock<SocketAddr> = OnceLock::new();
    *ADDR.get_or_init(|| {
        let cfg = testutil::config(testutil::builder().config().cache_dir.clone());
        let builder = Arc::new(buildsrv::Builder::new(cfg).expect("builder"));
        buildsrv::server::spawn(builder, "127.0.0.1:0").expect("listen")
    })
}

struct Reply {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {}", String::from_utf8_lossy(&self.body)))
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .lines()
            .filter_map(|l| l.split_once(": "))
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    }
}

fn request(method: &str, path: &str, content_type: &str, body: &[u8]) -> Reply {
    let mut s = TcpStream::connect(server()).expect("connect");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header end");
    let headers = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    Reply {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn post_json(v: Value) -> Reply {
    request(
        "POST",
        "/build",
        "application/json",
        v.to_string().as_bytes(),
    )
}

fn have_c() -> bool {
    testutil::builder().has_c()
}

/// Runs a built app for a few frames on a test host with canned HTTP data.
fn smoke_run(wasm: &[u8], host: &mut TestHost) -> ExitReason {
    host.route("https://", 200, br#"{"current":{"temperature_2m":1.5,"wind_speed_10m":3,"weather_code":0},"full_name":"a/b","stargazers_count":7}"#);
    host.tap(40, 30, 100);
    host.key(400, apprt::Key::A);
    let mut app = App::load(wasm, LoadOptions::default()).expect("device load");
    host.run_frames(&mut app, 8)
}

#[test]
fn every_example_builds_over_http_and_runs() {
    for name in testutil::example_names() {
        if name.ends_with(".c") && !have_c() {
            eprintln!("skipping {name}: no clang");
            continue;
        }
        let source = std::fs::read_to_string(testutil::examples_dir().join(&name)).unwrap();
        let lang = if name.ends_with(".c") { "c" } else { "rust" };

        // JSON in, JSON out.
        let r = post_json(json!({ "lang": lang, "source": source }));
        assert_eq!(r.status, 200, "{name}: {}", r.text());
        let v = r.json();
        assert_eq!(v["ok"], true);
        let wasm = base64::engine::general_purpose::STANDARD
            .decode(v["wasm"].as_str().unwrap())
            .unwrap();
        assert_eq!(v["size"].as_u64().unwrap() as usize, wasm.len());
        assert!(wasm.len() < 20_000, "{name} is {} bytes", wasm.len());
        assert!(v["imports"].as_array().unwrap().len() >= 4);
        assert_eq!(v["memory"]["imported"], true);
        assert!(v["manifest"].as_str().unwrap().starts_with("name="));
        assert!(
            v["warnings"].as_array().unwrap().is_empty(),
            "{name}: {}",
            v["warnings"]
        );

        // Raw source in, wasm out: identical bytes, served from the cache.
        let r2 = request(
            "POST",
            &format!("/build?name={name}"),
            "text/plain",
            source.as_bytes(),
        );
        assert_eq!(r2.status, 200, "{name}: {}", r2.text());
        assert_eq!(r2.header("content-type"), Some("application/wasm"));
        assert_eq!(r2.header("x-m5-cached"), Some("1"));
        assert_eq!(r2.header("x-m5-sha256"), v["sha256"].as_str());
        assert_eq!(r2.body, wasm);

        // The result runs on both boards.
        for mut host in [TestHost::new(), TestHost::epaper()] {
            let reason = smoke_run(&wasm, &mut host);
            assert!(
                matches!(reason, ExitReason::Killed | ExitReason::Exited(0)),
                "{name}: {reason} / {}",
                host.log_text()
            );
            assert!(host.frames > 0, "{name} never presented a frame");
        }
    }
}

#[test]
fn info_endpoints() {
    let r = request("GET", "/health", "", b"");
    assert_eq!(r.status, 200);
    let v = r.json();
    assert_eq!(v["ok"], true);
    assert_eq!(v["api"], "m5_v1");
    assert!(v["rustc"].as_str().unwrap().starts_with("rustc "));
    assert_eq!(v["clang"].is_string(), have_c());

    let r = request("GET", "/api.md", "", b"");
    assert_eq!(r.status, 200);
    assert!(r.text().contains("m5_fill_rect("));
    assert_eq!(r.text(), buildsrv::sdk::API_MD);
    assert!(request("GET", "/m5app.h", "", b"")
        .text()
        .contains("M5_APP"));

    assert_eq!(request("GET", "/nope", "", b"").status, 404);
    assert_eq!(request("GET", "/build", "", b"").status, 405);
}

#[test]
fn rust_errors_come_back_as_structured_diagnostics() {
    let source = "#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nfn main() {\n    let x: i32 = \"hello\";\n    gfx::clear(BLAK);\n}\nm5app::app!(main, name = \"bad\");\n";
    let r = post_json(json!({ "lang": "rust", "source": source }));
    assert_eq!(r.status, 422);
    let v = r.json();
    assert_eq!(v["ok"], false);
    assert_eq!(v["stage"], "compile");
    let diags = v["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 2, "{v}");
    let mismatch = diags.iter().find(|d| d["code"] == "E0308").expect("E0308");
    assert_eq!(mismatch["line"], 5);
    assert_eq!(mismatch["level"], "error");
    assert!(mismatch["rendered"].as_str().unwrap().contains("app.rs:5"));
    let unknown = diags.iter().find(|d| d["code"] == "E0425").expect("E0425");
    assert_eq!(unknown["line"], 6);
    // rustc's own suggestion survives the trimming.
    assert!(
        unknown["rendered"].as_str().unwrap().contains("BLACK"),
        "{unknown}"
    );
    // The text form is what the device shell prints.
    let text = v["text"].as_str().unwrap();
    assert!(text.starts_with("build failed (compile):\n"));
    assert!(text.contains("E0308") && text.len() < 6200);
    // Nothing about the server's file system leaks into the messages.
    assert!(
        !text.contains("/home/") && !text.contains("test-cache"),
        "{text}"
    );

    // The raw endpoint answers with that text.
    let r = request("POST", "/build?lang=rust", "text/plain", source.as_bytes());
    assert_eq!(r.status, 422);
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(r.text(), text);
}

#[test]
fn typical_mistakes_get_hints() {
    let cases: [(&str, &str); 4] = [
        ("#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nuse std::collections::HashMap;\nfn main() {}\nm5app::app!(main);\n", "no `std`"),
        ("#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nfn main() { println!(\"hi\"); }\nm5app::app!(main);\n", "log!"),
        ("#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nfn main() { let a = 1.0f32; let _ = a.sin(); }\nm5app::app!(main);\n", "math::sin"),
        ("use m5app::prelude::*;\nfn main() { gfx::clear(BLACK); }\nm5app::app!(main);\n", "#![no_main]"),
    ];
    for (source, expected) in cases {
        let r = post_json(json!({ "lang": "rust", "source": source }));
        assert_eq!(r.status, 422, "{source}");
        let text = r.json()["text"].as_str().unwrap().to_string();
        assert!(
            text.contains("hint:") && text.contains(expected),
            "expected `{expected}` in:\n{text}"
        );
    }
}

#[test]
fn many_errors_are_trimmed() {
    let mut source = String::from("#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nfn main() {\n");
    for i in 0..60 {
        source.push_str(&format!("    let v{i}: u8 = undefined_{i};\n"));
    }
    source.push_str("}\nm5app::app!(main);\n");
    let v = post_json(json!({ "source": source })).json();
    assert_eq!(
        v["diagnostics"].as_array().unwrap().len(),
        buildsrv::MAX_ERRORS
    );
    assert!(v["text"].as_str().unwrap().len() <= buildsrv::MAX_DIAG_TEXT + 40);
}

#[test]
fn warnings_are_reported_with_a_successful_build() {
    let source = "#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nfn main() { let unused = 3; gfx::frame(); }\nm5app::app!(main, name = \"warn\");\n";
    let v = post_json(json!({ "source": source })).json();
    assert_eq!(v["ok"], true, "{v}");
    let w = v["warnings"].as_array().unwrap();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["level"], "warning");
    assert_eq!(w[0]["line"], 4);
    // Cached builds still carry their warnings.
    let again = post_json(json!({ "source": source })).json();
    assert_eq!(again["cached"], true);
    assert_eq!(again["warnings"], v["warnings"]);
}

#[test]
fn policy_violations_are_refused_before_compiling() {
    let r = post_json(
        json!({ "source": "#![no_std]\n#![no_main]\nstatic S: &str = include_str!(\"/etc/passwd\");\nfn main() {}\nm5app::app!(main);\n" }),
    );
    assert_eq!(r.status, 422);
    let v = r.json();
    assert_eq!(v["stage"], "policy");
    assert_eq!(v["diagnostics"][0]["line"], 3);
    assert!(v["text"].as_str().unwrap().contains("single file"));
    if have_c() {
        let v = post_json(json!({ "lang": "c", "source": "#include \"m5app.h\"\n#include <stdio.h>\nM5_APP(\"x\");\nvoid app_main(void) {}\n" })).json();
        assert_eq!(v["stage"], "policy");
        assert!(v["text"].as_str().unwrap().contains("no libc"), "{v}");
    }
}

#[test]
fn c_errors_and_unknown_imports() {
    if !have_c() {
        return;
    }
    // Compile error with position.
    let v = post_json(json!({ "lang": "c", "source": "#include \"m5app.h\"\nM5_APP(\"x\");\nvoid app_main(void) {\n    int y = undefined_thing;\n    m5_clear(y)\n}\n" })).json();
    assert_eq!(v["stage"], "compile");
    let d = &v["diagnostics"][0];
    assert_eq!(
        (d["line"].as_u64(), d["level"].as_str()),
        (Some(4), Some("error"))
    );
    assert!(d["rendered"].as_str().unwrap().contains("undefined_thing"));

    // Calling something that does not exist: a link error with a hint.
    let v = post_json(json!({ "lang": "c", "source": "#include \"m5app.h\"\nvoid *malloc(unsigned long);\nM5_APP(\"x\");\nvoid app_main(void) { char *p = malloc(10); p[0] = 1; }\n" })).json();
    assert_eq!(v["stage"], "compile", "{v}");
    assert!(v["text"].as_str().unwrap().contains("no libc"), "{v}");

    // A hand-declared import that the device does not have is caught by validation.
    let source = "#include \"m5app.h\"\n__attribute__((import_module(\"m5_v1\"), import_name(\"fill_rekt\"))) void fill_rekt(int);\nM5_APP(\"x\");\nvoid app_main(void) { fill_rekt(1); }\n";
    let r = post_json(json!({ "lang": "c", "source": source }));
    assert_eq!(r.status, 422);
    let v = r.json();
    assert_eq!(v["stage"], "validate");
    let text = v["text"].as_str().unwrap();
    assert!(text.contains("unknown import `m5_v1.fill_rekt`"), "{text}");
    assert!(text.contains("closest is `fill_rect`"), "{text}");
}

#[test]
fn memory_options_and_limits() {
    let source = "#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nstatic mut BIG: [u8; 40000] = [1; 40000];\nfn main() { let b = unsafe { &mut *core::ptr::addr_of_mut!(BIG) }; let i = sys::random_below(40000) as usize; b[i] = b[i].wrapping_add(1); sys::exit(b[(i + 7) % 40000] as i32); }\nm5app::app!(main, name = \"big\");\n";
    // 40 KB of data does not fit the default 32 KiB.
    let v = post_json(json!({ "source": source })).json();
    assert_eq!(v["ok"], false);
    assert!(
        v["text"]
            .as_str()
            .unwrap()
            .contains("initial memory too small"),
        "{v}"
    );
    // With more memory (request option, or a directive in the source) it builds.
    let v = post_json(json!({ "source": source, "mem": "96k", "stack": 4096 })).json();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(
        v["memory"],
        json!({ "bytes": 98304, "stack": 4096, "imported": true })
    );
    let v = post_json(json!({ "source": format!("//@ mem=128k\n{source}") })).json();
    assert_eq!(v["memory"]["bytes"], 131072);
    // Beyond the device limit, or nonsense, is a bad request.
    for bad in [
        json!({ "source": source, "mem": "2m" }),
        json!({ "source": source, "stack": "64k" }),
        json!({ "source": source, "opt": "tiny" }),
        json!({ "source": source, "lang": "zig" }),
        json!({ "source": "//@ turbo=1\n" }),
    ] {
        let r = post_json(bad.clone());
        assert_eq!(r.status, 400, "{bad}: {}", r.text());
        assert_eq!(r.json()["stage"], "request");
    }
    assert_eq!(
        request("POST", "/build", "application/json", b"{not json").status,
        400
    );
    assert_eq!(request("POST", "/build", "text/plain", b"   ").status, 400);
    let huge = vec![b'/'; 600 * 1024];
    assert_eq!(request("POST", "/build", "text/plain", &huge).status, 413);
}

#[test]
fn speed_and_size_builds_differ_and_both_run() {
    let source = std::fs::read_to_string(testutil::examples_dir().join("plasma.rs")).unwrap();
    let size = post_json(json!({ "source": source, "opt": "size" })).json();
    let speed = post_json(json!({ "source": source, "opt": "speed" })).json();
    assert_eq!(speed["ok"], true, "{speed}");
    assert_ne!(size["sha256"], speed["sha256"]);
    assert!(size["size"].as_u64() <= speed["size"].as_u64());
    let wasm = base64::engine::general_purpose::STANDARD
        .decode(speed["wasm"].as_str().unwrap())
        .unwrap();
    assert_eq!(smoke_run(&wasm, &mut TestHost::new()), ExitReason::Killed);
}

#[test]
fn concurrent_builds() {
    let handles: Vec<_> = (0..8)
        .map(|i| {
            std::thread::spawn(move || {
                let source = format!("#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nfn main() {{ sys::exit({i}); }}\nm5app::app!(main, name = \"t{i}\");\n");
                let v = post_json(json!({ "source": source })).json();
                assert_eq!(v["ok"], true, "{v}");
                let wasm = base64::engine::general_purpose::STANDARD.decode(v["wasm"].as_str().unwrap()).unwrap();
                let mut app = App::load(&wasm, LoadOptions::default()).unwrap();
                assert_eq!(TestHost::new().run(&mut app), ExitReason::Exited(i));
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn compile_timeout_is_enforced() {
    // The SDK is compiled with the ordinary limits first: the limit is meant for the app.
    testutil::builder().prepare(buildsrv::Opt::Size).unwrap();
    let mut cfg = buildsrv::Config::new(testutil::builder().config().cache_dir.clone());
    cfg.compile_timeout = std::time::Duration::from_millis(1);
    let b = buildsrv::Builder::new(cfg).unwrap();
    // Unique source so that the cache cannot answer.
    let source = format!("#![no_std]\n#![no_main]\nuse m5app::prelude::*;\nfn main() {{ sys::exit({}); }}\nm5app::app!(main);\n", std::process::id());
    let r = b.build(&buildsrv::BuildRequest {
        lang: buildsrv::Lang::Rust,
        source,
        opt: buildsrv::Opt::Size,
        memory: None,
        stack: None,
    });
    assert!(
        matches!(r, Err(buildsrv::BuildError::Timeout)),
        "{:?}",
        r.map(|o| o.wasm.len())
    );
}
