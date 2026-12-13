//! Load-time limits with printable errors, and run-time resource quotas.
#![allow(clippy::field_reassign_with_default)]

mod common;

use apprt::testhost::TestHost;
use apprt::wasm::ParseError;
use apprt::{App, Errno, ExitReason, Limits, LoadError, LoadOptions};
use common::wasmgen::{Code, Mem, Module, T};

fn load(wasm: &[u8], limits: Limits) -> Result<App<'static>, LoadError> {
    App::load(
        wasm,
        LoadOptions {
            limits,
            ..LoadOptions::default()
        },
    )
}

fn ok_module() -> Module {
    Module::with_main(Code::new().end())
}

fn limit_error(m: &Module, limits: Limits) -> (&'static str, u64, u64) {
    match load(&m.encode(), limits) {
        Err(LoadError::Limit { what, value, max }) => (what, value, max),
        other => panic!("expected a limit error, got {:?}", other.map(|_| "loaded")),
    }
}

#[test]
fn garbage_is_rejected() {
    assert_eq!(
        load(b"", Limits::default()).unwrap_err(),
        LoadError::Parse(ParseError::NotWasm)
    );
    assert_eq!(
        load(b"#!/bin/sh\n", Limits::default())
            .unwrap_err()
            .to_string(),
        "not a wasm binary"
    );
    let good = ok_module().encode();
    // Truncations and bit flips never panic and never load something broken silently.
    for cut in 8..good.len() {
        let _ = load(&good[..cut], Limits::default());
    }
    for i in 8..good.len() {
        for bit in [1u8, 0x80] {
            let mut bad = good.clone();
            bad[i] ^= bit;
            if let Ok(mut app) = load(&bad, Limits::default()) {
                let mut host = TestHost::new();
                host.run_frames(&mut app, 2);
            }
        }
    }
    // A validation error carries the engine's explanation.
    let mut m = ok_module();
    m.funcs[0] = vec![0, 0x1a, 0x0b]; // `drop` on an empty stack
    let e = load(&m.encode(), Limits::default()).unwrap_err();
    assert!(
        matches!(&e, LoadError::Invalid(msg) if msg.contains("type mismatch")),
        "{e}"
    );
}

#[test]
fn module_size_limit() {
    let mut m = ok_module();
    m.customs.push(("pad".into(), vec![0; 5000]));
    let mut limits = Limits::default();
    limits.max_module_bytes = 4096;
    let (what, value, max) = limit_error(&m, limits);
    assert_eq!((what, max), ("module size", 4096));
    assert!(value > 5000);
    assert!(load(&m.encode(), Limits::default()).is_ok());
}

#[test]
fn memory_limits() {
    let mut m = ok_module();
    m.mem = Mem::Defined {
        min: 32,
        max: None,
        page: 65536,
    };
    assert_eq!(
        limit_error(&m, Limits::default()),
        ("memory size", 32 * 65536, 1024 * 1024)
    );
    m.mem = Mem::Imported {
        min: 300_000,
        max: Some(300_000),
        page: 1,
    };
    let mut limits = Limits::default();
    limits.max_memory_bytes = 256 * 1024;
    assert_eq!(
        limit_error(&m, limits),
        ("memory size", 300_000, 256 * 1024)
    );
    // Exactly at the limit is fine, with 1-byte pages and with 64 KiB pages.
    m.mem = Mem::Imported {
        min: 1024 * 1024,
        max: Some(1024 * 1024),
        page: 1,
    };
    assert_eq!(
        load(&m.encode(), Limits::default())
            .unwrap()
            .stats()
            .memory_bytes,
        1 << 20
    );
    m.mem = Mem::Defined {
        min: 16,
        max: Some(16),
        page: 65536,
    };
    assert_eq!(
        load(&m.encode(), Limits::default())
            .unwrap()
            .stats()
            .memory_bytes,
        1 << 20
    );
}

#[test]
fn embedder_supplied_memory() {
    let mut m = Module::with_main(Vec::new());
    let exit = m.import("exit", &[T::I32], None);
    m.mem = Mem::Imported {
        min: 8192,
        max: Some(65536),
        page: 1,
    };
    m.data.push((100, b"hello".to_vec()));
    // memory.grow(4096) then exit(memory.size)
    m.funcs[0] = Code::new()
        .i32(4096)
        .raw(&[0x40, 0x00, 0x1a, 0x3f, 0x00])
        .call(exit)
        .end();
    let wasm = m.encode();

    // The app lives in the buffer we hand in, and can grow within it.
    let mut buffer = vec![0xeeu8; 16384];
    {
        let options = LoadOptions {
            memory: Some(&mut buffer),
            ..LoadOptions::default()
        };
        let mut app = App::load(&wasm, options).unwrap();
        let s = app.stats();
        assert!(s.memory_external);
        assert_eq!((s.memory_bytes, s.memory_max_bytes), (8192, 16384));
        assert_eq!(&app.memory()[100..105], b"hello");
        assert_eq!(app.memory()[0], 0, "memory must start zeroed");
        assert_eq!(TestHost::new().run(&mut app), ExitReason::Exited(12288));
    }
    assert_eq!(&buffer[100..105], b"hello");
    assert_eq!(buffer[16000], 0xee, "untouched beyond the grown size");

    // Too small a buffer is refused.
    let mut small = vec![0u8; 4096];
    let options = LoadOptions {
        memory: Some(&mut small),
        ..LoadOptions::default()
    };
    let e = App::load(&wasm, options).unwrap_err();
    assert!(
        matches!(
            e,
            LoadError::Limit {
                value: 8192,
                max: 4096,
                ..
            }
        ),
        "{e}"
    );

    // Without a buffer the runtime allocates the initial size; growth is then refused.
    let mut app = App::load(&wasm, LoadOptions::default()).unwrap();
    assert!(!app.stats().memory_external);
    assert_eq!(app.stats().memory_max_bytes, 8192);
    assert_eq!(TestHost::new().run(&mut app), ExitReason::Exited(8192));
}

#[test]
fn count_limits() {
    let mut m = ok_module();
    m.funcs = vec![Code::new().end(); 50];
    let mut limits = Limits::default();
    limits.max_functions = 49;
    assert_eq!(limit_error(&m, limits), ("functions", 50, 49));

    let mut m = ok_module();
    m.globals = 300;
    assert_eq!(limit_error(&m, Limits::default()), ("globals", 300, 256));

    let mut m = ok_module();
    m.table = Some((5000, None));
    assert_eq!(
        limit_error(&m, Limits::default()),
        ("table elements", 5000, 4096)
    );
    m.table = Some((4096, Some(4096)));
    assert!(load(&m.encode(), Limits::default()).is_ok());

    let mut m = ok_module();
    m.data = (0..40).map(|i| (i * 4, vec![1, 2, 3, 4])).collect();
    let mut limits = Limits::default();
    limits.max_segments = 39;
    assert_eq!(
        limit_error(&m, limits),
        ("data and element segments", 40, 39)
    );
}

#[test]
fn stack_limits_are_configurable() {
    // f calls itself 100 deep via a counter in a global? Simpler: unbounded recursion and
    // compare how far it gets under two depth limits, measured in fuel.
    let mut m = Module::with_main(Code::new().call(0).end());
    m.mem = Mem::None;
    let depth = |max_call_depth: usize| {
        let mut limits = Limits::default();
        limits.max_call_depth = max_call_depth;
        let mut app = common::load_with(&m.encode(), limits);
        assert_eq!(
            TestHost::new().run(&mut app),
            ExitReason::Trap(apprt::Trap::StackOverflow)
        );
        app.stats().fuel
    };
    let (shallow, deep) = (depth(16), depth(128));
    assert!(deep > shallow * 4, "{shallow} {deep}");

    // The value stack limit bounds deep recursion too, independently of the call depth.
    let mut limits = Limits::default();
    limits.max_call_depth = 100_000;
    limits.value_stack_initial = 256;
    limits.value_stack_max = 4096;
    let mut app = common::load_with(&m.encode(), limits);
    assert_eq!(
        TestHost::new().run(&mut app),
        ExitReason::Trap(apprt::Trap::StackOverflow)
    );
}

#[test]
fn imports_and_entry_are_checked() {
    let mut m = ok_module();
    m.import("fill_rekt", &[T::I32; 5], None);
    let e = load(&m.encode(), Limits::default()).unwrap_err();
    assert_eq!(
        e,
        LoadError::UnknownImport {
            module: "m5_v1".into(),
            name: "fill_rekt".into()
        }
    );
    assert!(e.to_string().contains("unknown import `m5_v1.fill_rekt`"));

    let mut m = ok_module();
    m.import("now_ms", &[], Some(T::I64));
    m.imports[0].module = "env".into();
    let e = load(&m.encode(), Limits::default()).unwrap_err();
    assert!(
        matches!(e, LoadError::UnknownImport { ref module, .. } if module == "env"),
        "{e}"
    );

    let mut m = ok_module();
    m.import("fill_rect", &[T::I32; 4], None);
    let e = load(&m.encode(), Limits::default()).unwrap_err();
    assert_eq!(
        e.to_string(),
        "import `m5_v1.fill_rect` has the wrong signature, expected (i32, i32, i32, i32, i32)"
    );
    let mut m = ok_module();
    m.import("now_ms", &[], Some(T::I32));
    assert!(matches!(
        load(&m.encode(), Limits::default()),
        Err(LoadError::ImportSignature { name: "now_ms", .. })
    ));

    let mut m = ok_module();
    m.exports[0].0 = "main".into();
    let e = load(&m.encode(), Limits::default()).unwrap_err();
    assert_eq!(e, LoadError::NoEntry);
    assert!(e.to_string().contains("app_main"));

    let mut m = ok_module();
    m.customs
        .push(("m5.manifest".into(), b"name=future\napi=99\n".to_vec()));
    let e = load(&m.encode(), Limits::default()).unwrap_err();
    assert_eq!(
        e,
        LoadError::ApiTooNew {
            wanted: 99,
            have: 1
        }
    );
}

#[test]
fn start_function_runs_metered_and_cannot_reach_the_host() {
    // A start function that loops forever only costs the instantiation budget.
    let mut m = ok_module();
    m.funcs.push(Code::new().forever(|c| c).end());
    m.start = Some(1);
    let e = load(&m.encode(), Limits::default()).unwrap_err();
    assert!(matches!(e, LoadError::Instantiate(_)), "{e}");

    // A start function calling the host is refused as well.
    let mut m = ok_module();
    let clear = m.import("clear", &[T::I32], None);
    m.funcs.push(Code::new().i32(0).call(clear).end());
    m.start = Some(1);
    let e = load(&m.encode(), Limits::default()).unwrap_err();
    assert!(matches!(e, LoadError::Instantiate(_)), "{e}");

    // A well-behaved one (what wasm-ld emits to initialise imported memory) is fine.
    let mut m = ok_module();
    m.funcs.push(Code::new().end());
    m.start = Some(1);
    assert!(load(&m.encode(), Limits::default()).is_ok());
}

#[test]
fn manifest_and_inspect() {
    let wasm = common::example("clock.rs").unwrap();
    let info = apprt::inspect(&wasm).unwrap();
    assert_eq!(info.manifest.name(), "clock");
    assert!(info.manifest.fullscreen());
    assert_eq!(info.manifest.api(), 1);
    let mem = info.memory.unwrap();
    assert_eq!(
        (
            mem.initial_bytes,
            mem.max_bytes,
            mem.page_size,
            mem.imported
        ),
        (16384, Some(16384), 1, true)
    );
    assert!(info.has_entry && info.functions > 5);
    let app = common::load(&wasm);
    assert_eq!(app.manifest().name(), "clock");
    let s = app.stats();
    assert_eq!((s.wasm_bytes, s.memory_bytes), (wasm.len(), 16384));
    assert_eq!(s.heap_bytes, None);
    let estimate = apprt::estimate_heap_bytes(&info);
    assert_eq!(s.heap_estimate_bytes, estimate + 16384);
    if let Some(c) = common::example("clock.c") {
        let info = apprt::inspect(&c).unwrap();
        assert_eq!(info.manifest.name(), "clock-c");
        assert!(info.manifest.fullscreen());
    }
}

/// Host-call results as seen by a guest that calls one import and exits with the result.
fn call_and_exit(
    name: &str,
    sig: &[T],
    args: &[i64],
    prepare: impl FnOnce(&mut Module),
    limits: Limits,
) -> ExitReason {
    let mut m = Module::with_main(Vec::new());
    let f = m.import(name, sig, Some(T::I32));
    let exit = m.import("exit", &[T::I32], None);
    prepare(&mut m);
    let mut code = Code::new();
    for (t, &v) in sig.iter().zip(args) {
        code = if *t == T::I64 {
            code.i64(v)
        } else {
            code.i32(v as i32)
        };
    }
    m.funcs[0] = code.call(f).call(exit).end();
    let mut app = common::load_with(&m.encode(), limits);
    let mut host = TestHost::new();
    host.route("http://x/", 200, &[b'z'; 5000]);
    host.run(&mut app)
}

#[test]
fn argument_validation_returns_error_codes() {
    let l = Limits::default;
    let exited = |e: Errno| ExitReason::Exited(e.code());
    let text = |m: &mut Module| {
        m.data
            .push((64, b"key\0../x\0bad\xffutf\0ftp://x/\0http://x/".to_vec()))
    };
    // kv_set with an oversized value / key
    assert_eq!(
        call_and_exit("kv_set", &[T::I32; 4], &[64, 3, 1024, 1025], text, l()),
        exited(Errno::TooBig)
    );
    assert_eq!(
        call_and_exit("kv_set", &[T::I32; 4], &[64, 3, 1024, 1024], text, l()),
        ExitReason::Exited(0)
    );
    assert_eq!(
        call_and_exit("kv_set", &[T::I32; 4], &[1024, 65, 1024, 4], text, l()),
        exited(Errno::TooBig)
    );
    // paths: `..`, malformed UTF-8, too long
    assert_eq!(
        call_and_exit("fs_open", &[T::I32; 3], &[68, 4, 1], text, l()),
        exited(Errno::Inval)
    );
    assert_eq!(
        call_and_exit("fs_open", &[T::I32; 3], &[73, 7, 1], text, l()),
        exited(Errno::Inval)
    );
    assert_eq!(
        call_and_exit("fs_open", &[T::I32; 3], &[2048, 129, 1], text, l()),
        exited(Errno::TooBig)
    );
    assert_eq!(
        call_and_exit("fs_open", &[T::I32; 3], &[64, 3, 0], text, l()),
        exited(Errno::Inval)
    );
    assert_eq!(
        call_and_exit("fs_open", &[T::I32; 3], &[64, 3, 1], text, l()),
        exited(Errno::NotFound)
    );
    // bad handles
    assert_eq!(
        call_and_exit("fs_read", &[T::I32; 3], &[0x101, 1024, 4], text, l()),
        exited(Errno::BadHandle)
    );
    assert_eq!(
        call_and_exit("fs_close", &[T::I32; 1], &[0], text, l()),
        exited(Errno::BadHandle)
    );
    assert_eq!(
        call_and_exit("http_status", &[T::I32; 1], &[-5], text, l()),
        exited(Errno::BadHandle)
    );
    // http: scheme, method, body size
    let http = [T::I32; 8];
    assert_eq!(
        call_and_exit("http_request", &http, &[0, 81, 8, 0, 0, 0, 0, 0], text, l()),
        exited(Errno::Inval)
    );
    assert_eq!(
        call_and_exit("http_request", &http, &[9, 90, 9, 0, 0, 0, 0, 0], text, l()),
        exited(Errno::Inval)
    );
    assert_eq!(
        call_and_exit(
            "http_request",
            &http,
            &[1, 90, 9, 0, 0, 4096, 16385, 0],
            text,
            l()
        ),
        exited(Errno::TooBig)
    );
    assert!(
        matches!(call_and_exit("http_request", &http, &[1, 90, 9, 0, 0, 4096, 16384, 0], text, l()), ExitReason::Exited(h) if h > 0)
    );
    // audio: frequency and rate ranges, blit geometry
    assert_eq!(
        call_and_exit("tone", &[T::I32; 3], &[5, 100, 50], text, l()),
        exited(Errno::Inval)
    );
    assert_eq!(
        call_and_exit("record", &[T::I32; 4], &[1024, 64, 7999, 10], text, l()),
        exited(Errno::Inval)
    );
    let blit = [T::I32; 8];
    assert_eq!(
        call_and_exit("blit", &blit, &[0, 0, 4, 4, 1024, 31, -1, 1], text, l()),
        exited(Errno::Inval)
    );
    assert_eq!(
        call_and_exit("blit", &blit, &[0, 0, 4, 4, 1024, 32, -1, 1], text, l()),
        ExitReason::Exited(0)
    );
    assert_eq!(
        call_and_exit("blit", &blit, &[0, 0, 0, 4, 1024, 32, -1, 1], text, l()),
        exited(Errno::Inval)
    );
    // json
    let json = [T::I32; 6];
    assert_eq!(
        call_and_exit("json_get", &json, &[64, 3, 64, 3, 1024, 8], text, l()),
        exited(Errno::NotFound)
    );
    // info
    assert_eq!(
        call_and_exit("info", &[T::I32; 1], &[4], text, l()),
        ExitReason::Exited(7)
    );
    assert_eq!(
        call_and_exit("info", &[T::I32; 1], &[99], text, l()),
        exited(Errno::Inval)
    );
    assert_eq!(
        call_and_exit("caps", &[], &[], text, l()),
        ExitReason::Exited(0b0011_1111_0111)
    );
}

#[test]
fn resource_quotas() {
    let wasm = common::guest("quota.rs");
    let run = |arg: &str, limits: Limits| {
        let mut host = TestHost::new();
        host.route("https://example.test/big", 200, &vec![b'x'; 100_000]);
        host.route("https://example.test/data", 200, b"{}");
        let mut app = common::load_with(&wasm, limits);
        app.set_arg(arg);
        let reason = host.run(&mut app);
        (reason, host, app.stats())
    };
    let mut limits = Limits::default();
    limits.max_file_write_bytes = 10_000;
    limits.max_http_response_bytes = 30_000;
    limits.max_record_ms = 200;
    limits.max_record_total_ms = 500;
    limits.max_http_requests = 5;
    limits.max_log_lines_per_sec = 10;

    // files: 4 open at most; 10_000 bytes written at most
    let (reason, host, stats) = run("files", limits.clone());
    assert_eq!(reason, ExitReason::Exited(0), "{}", host.log_text());
    assert_eq!(stats.file_bytes_written, 10_000);
    assert_eq!(host.files.get("big").map(Vec::len), Some(10_000));

    // http: 2 responses open at most, 30_000 body bytes per response, 5 requests per run
    let (reason, host, stats) = run("http", limits.clone());
    assert_eq!(reason, ExitReason::Exited(0), "{}", host.log_text());
    assert_eq!(stats.http_bytes_received, 30_000);
    assert_eq!(stats.http_requests, 5);

    // microphone: 200 ms per call, 500 ms in total
    let (reason, host, stats) = run("record", limits.clone());
    assert_eq!(reason, ExitReason::Exited(0), "{}", host.log_text());
    assert_eq!(stats.record_ms, 500);

    // log: 10 lines per (virtual) second, long lines are cut
    let (reason, host, stats) = run("log", limits.clone());
    assert_eq!(reason, ExitReason::Exited(0));
    assert_eq!(host.logs.len(), 10 + 1);
    assert_eq!(stats.log_lines_dropped, 40);
    assert_eq!(
        host.logs[0].1.len(),
        255,
        "cut on a character boundary below 256"
    );
}
