//! Containment: whatever a guest does, the host stays in control. Runaway loops, memory bombs,
//! recursion, wild pointers, hostile arguments to every host call, kills at any point, and
//! cleanup of everything the app held.
#![allow(clippy::field_reassign_with_default)]

mod common;

use apprt::api::{Ret, Ty, IMPORTS};
use apprt::testhost::{AudioEvent, TestHost};
use apprt::{App, Control, ExitReason, FaultKind, Limits, LoadOptions, Trap};
use common::wasmgen::{Code, Mem, Module, T};
use embassy_futures::join::join;
use embassy_futures::yield_now;

fn misc(arg: &str) -> (ExitReason, TestHost, apprt::AppStats) {
    let wasm = common::guest("misc.rs");
    let mut host = TestHost::new();
    host.route("https://example.test/data", 200, b"{}");
    let mut app = common::load(&wasm);
    app.set_arg(arg);
    let reason = host.run_frames(&mut app, 3);
    let stats = app.stats();
    (reason, host, stats)
}

fn spin_module() -> Vec<u8> {
    Module::with_main(Code::new().forever(|c| c).end()).encode()
}

/// Runs `app` while a second task kills it after `yields` executor turns.
fn run_and_kill_after(app: &mut App<'_>, host: &mut TestHost, yields: u32) -> ExitReason {
    let control = Control::new();
    let killer = async {
        for _ in 0..yields {
            yield_now().await;
        }
        control.kill();
    };
    embassy_futures::block_on(join(app.run(host, &control), killer)).0
}

#[test]
fn infinite_loop_is_killed_by_the_watchdog() {
    let mut limits = Limits::default();
    limits.watchdog_fuel = 2_000_000;
    let mut app = common::load_with(&spin_module(), limits);
    let mut host = TestHost::new();
    assert_eq!(host.run(&mut app), ExitReason::Watchdog);
    let s = app.stats();
    assert!((2_000_000..2_100_000).contains(&s.fuel), "{s:?}");
    assert!((100..=102).contains(&s.slices), "{s:?}");
    // It was throttled on the way: 400k fuel bursts, 10 ms rests.
    assert!((4..=5).contains(&s.throttles), "{s:?}");
    assert_eq!(host.now_ms, s.throttles * 10);
    // Running again reports the same end.
    assert_eq!(host.run(&mut app), ExitReason::Watchdog);
}

#[test]
fn infinite_loop_can_be_killed_from_another_task() {
    let mut app = common::load(&spin_module());
    let mut host = TestHost::new();
    let reason = run_and_kill_after(&mut app, &mut host, 7);
    assert_eq!(reason, ExitReason::Killed);
    // The kill took effect at the next slice boundary.
    let s = app.stats();
    assert!(s.slices <= 8 && s.fuel <= 8 * 20_100, "{s:?}");
}

#[test]
fn watchdog_can_be_disabled_and_throttling_bounds_cpu_share() {
    let mut limits = Limits::default();
    limits.watchdog_fuel = 0;
    limits.burst_fuel = 100_000;
    limits.rest_ms = 20;
    let mut app = common::load_with(&spin_module(), limits);
    let mut host = TestHost::new();
    let reason = run_and_kill_after(&mut app, &mut host, 2000);
    assert_eq!(reason, ExitReason::Killed);
    let s = app.stats();
    assert!(s.fuel > 20_000_000, "{s:?}");
    // One 20 ms rest per 100k fuel (rests happen at slice ends, so slightly fewer).
    let expected = s.fuel / 100_000;
    assert!(
        s.throttles <= expected && s.throttles >= expected * 98 / 100,
        "{s:?}"
    );
    // (The kill may have cut the last rest short.)
    assert!(
        s.throttles * 20 - host.now_ms <= 20,
        "{} {s:?}",
        host.now_ms
    );
}

#[test]
fn memory_bomb_ends_in_a_clean_abort() {
    let (reason, _, stats) = misc("membomb");
    match reason {
        ExitReason::Panic(msg) => assert!(msg.contains("memory allocation"), "{msg}"),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(stats.memory_bytes, 32 * 1024);
}

#[test]
fn memory_cannot_grow_past_its_fixed_size() {
    let (reason, host, stats) = misc("grow");
    assert_eq!(reason, ExitReason::Exited(0), "{}", host.log_text());
    assert_eq!(stats.memory_bytes, 32 * 1024);
    assert_eq!(stats.memory_max_bytes, 32 * 1024);
}

#[test]
fn growing_a_defined_memory_stops_at_the_limit() {
    // (memory 1 16) with 64 KiB pages; limit 3 pages. memory.grow(1) in a loop until it fails,
    // then exit(pages).
    let mut m = Module::with_main(Vec::new());
    let exit = m.import("exit", &[T::I32], None);
    m.mem = Mem::Defined {
        min: 1,
        max: Some(16),
        page: 65536,
    };
    m.funcs[0] = Code::new()
        // loop: if memory.grow(1) != -1 continue
        .raw(&[
            0x03, 0x40, 0x41, 0x01, 0x40, 0x00, 0x41, 0x7f, 0x47, 0x0d, 0x00, 0x0b,
        ])
        .raw(&[0x3f, 0x00]) // memory.size
        .call(exit)
        .end();
    let mut limits = Limits::default();
    limits.max_memory_bytes = 3 * 65536;
    let mut app = common::load_with(&m.encode(), limits);
    let mut host = TestHost::new();
    assert_eq!(host.run(&mut app), ExitReason::Exited(3));
    assert_eq!(app.stats().memory_bytes, 3 * 65536);
}

#[test]
fn deep_recursion_traps() {
    // Recursion with stack buffers runs off the guest's own stack (placed first in memory).
    let (reason, _, _) = misc("recurse");
    assert_eq!(reason, ExitReason::Trap(Trap::MemoryOutOfBounds));
    // Recursion without memory use hits the call depth limit of the engine.
    let mut m = Module::with_main(Code::new().call(0).end());
    m.mem = Mem::None;
    let mut app = common::load(&m.encode());
    let mut host = TestHost::new();
    assert_eq!(host.run(&mut app), ExitReason::Trap(Trap::StackOverflow));
    assert!(app.stats().fuel < 10_000);
}

#[test]
fn panics_and_wild_pointers_are_reported() {
    let (reason, _, _) = misc("panic");
    match reason {
        ExitReason::Panic(msg) => {
            assert!(msg.starts_with("panic at app.rs:"), "{msg}");
            assert!(
                msg.contains("index out of bounds: the len is 0 but the index is 3"),
                "{msg}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(misc("wild").0, ExitReason::Trap(Trap::MemoryOutOfBounds));
    match misc("badptr").0 {
        ExitReason::Fault(f) => {
            assert_eq!(f.func, "log");
            assert_eq!(
                f.kind,
                FaultKind::OutOfBounds {
                    ptr: 0x00ff_0000,
                    len: 16,
                    memory: 32768
                }
            );
            assert!(f.to_string().contains("bad buffer passed to `log`"));
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(misc("exit7").0, ExitReason::Exited(7));
    assert_eq!(
        misc("launch").0,
        ExitReason::Launch {
            app: "clock".into(),
            arg: "tz=3".into()
        }
    );
    let (reason, host, _) = misc("heap");
    assert_eq!(reason, ExitReason::Exited(0), "{}", host.log_text());
    assert!(
        host.log_text().starts_with("heap ok 12-"),
        "{}",
        host.log_text()
    );
}

#[test]
fn handles_and_audio_are_cleaned_up_on_kill_and_on_exit() {
    for arg in ["leak", "leak-exit"] {
        let (reason, host, stats) = misc(arg);
        let want = if arg == "leak" {
            ExitReason::Killed
        } else {
            ExitReason::Exited(0)
        };
        assert_eq!(reason, want);
        assert_eq!(stats.open_handles, 0, "{arg}");
        assert_eq!(host.open_file_count(), 0, "{arg}");
        assert_eq!(host.open_response_count(), 0, "{arg}");
        assert_eq!(host.closes, if arg == "leak" { 4 } else { 2 });
        assert_eq!(host.audio.last(), Some(&AudioEvent::Stop), "{arg}");
    }
}

#[test]
fn kill_while_parked_in_any_blocking_call() {
    let wasm = common::guest("blockers.rs");
    let methods = [
        "sleep_ms",
        "present",
        "wait_event",
        "play_pcm",
        "play_file",
        "audio_wait",
        "record",
        "record_file",
        "fs_open",
        "fs_read",
        "fs_write",
        "fs_seek",
        "fs_close",
        "fs_remove",
        "fs_mkdir",
        "fs_rename",
        "fs_stat",
        "fs_list",
        "kv_get",
        "kv_set",
        "kv_remove",
        "http_request",
        "http_read",
        "http_close",
    ];
    for method in methods {
        let mut host = TestHost::new();
        host.kill_when_idle = false;
        host.hang_on = Some(method.to_string());
        host.route("https://example.test/data", 200, b"{}");
        let mut app = common::load(&wasm);
        app.set_arg(method);
        let reason = run_and_kill_after(&mut app, &mut host, 200);
        assert_eq!(reason, ExitReason::Killed, "{method}: {}", host.log_text());
        assert!(host.hang_on.is_none(), "{method} was never reached");
        assert!(!host.log_text().contains("returned"), "{method}");
        assert_eq!(app.stats().open_handles, 0, "{method}");
        assert_eq!(
            host.open_file_count() + host.open_response_count(),
            0,
            "{method}"
        );
    }
    // Sanity: without the hang the same guest returns from the call.
    let mut host = TestHost::new();
    host.route("https://example.test/data", 200, b"{}");
    let mut app = common::load(&wasm);
    app.set_arg("fs_read");
    assert_eq!(host.run(&mut app), ExitReason::Exited(1));
    assert!(host.log_text().contains("returned from fs_read"));
}

#[test]
fn pause_stops_execution_and_resume_continues() {
    let wasm = common::guest("blocking.rs");
    // Paused from the start and then killed: not a single instruction ran.
    let mut app = common::load(&wasm);
    let mut host = TestHost::new();
    let control = Control::new();
    control.pause();
    let supervisor = async {
        for _ in 0..50 {
            yield_now().await;
        }
        assert!(control.is_paused());
        control.kill();
    };
    let reason = embassy_futures::block_on(join(app.run(&mut host, &control), supervisor)).0;
    assert_eq!(reason, ExitReason::Killed);
    assert_eq!(app.stats().fuel, 0);

    // Paused and resumed several times mid-run: the app still completes correctly.
    let mut app = common::load(&wasm);
    let mut host = TestHost::new();
    host.tap(1000, 10, 20);
    host.files.insert("beep.wav".into(), b"RIFF".to_vec());
    host.route(
        "https://example.test/data",
        200,
        br#"{"a":{"b":[1,2,"x"],"t":-3.5,"ok":true}}"#,
    );
    host.route("http://example.test/post", 201, b"created");
    host.route("https://example.test/missing", 404, b"");
    let control = Control::new();
    let supervisor = async {
        for round in 0..6 {
            for _ in 0..(3 + round * 7) {
                yield_now().await;
            }
            control.pause();
            for _ in 0..20 {
                yield_now().await;
            }
            control.resume();
        }
    };
    let reason = embassy_futures::block_on(join(app.run(&mut host, &control), supervisor)).0;
    assert_eq!(reason, ExitReason::Exited(0), "{}", host.log_text());
}

#[test]
fn run_is_cancel_safe_at_slice_boundaries() {
    // Drive `run` a few polls at a time, dropping the future in between: the app must behave
    // exactly as in one uninterrupted run.
    let wasm = common::example("plasma.rs").unwrap();
    let mut limits = Limits::default();
    limits.burst_fuel = 0;
    let reference = {
        let mut host = TestHost::new();
        let mut app = common::load_with(&wasm, limits.clone());
        host.run_frames(&mut app, 3);
        (host.fb.hash(), app.stats().fuel)
    };
    let mut host = TestHost::new();
    host.stop_after_frames = Some(3);
    let mut app = common::load_with(&wasm, limits);
    let control = host.control.clone();
    let mut restarts = 0;
    let reason = loop {
        let outcome = {
            let run = app.run(&mut host, &control);
            let limit = async {
                for _ in 0..5 {
                    yield_now().await;
                }
            };
            embassy_futures::block_on(embassy_futures::select::select(run, limit))
        };
        match outcome {
            embassy_futures::select::Either::First(reason) => break reason,
            embassy_futures::select::Either::Second(()) => restarts += 1,
        }
    };
    assert_eq!(reason, ExitReason::Killed);
    assert!(restarts > 3, "{restarts}");
    assert_eq!((host.fb.hash(), app.stats().fuel), reference);
}

// ------------------------------------------------------------------------------------------
// the ABI boundary

fn params(desc: &apprt::api::ImportDesc) -> Vec<T> {
    desc.params
        .iter()
        .map(|p| if p.ty.is_i64() { T::I64 } else { T::I32 })
        .collect()
}

fn result(desc: &apprt::api::ImportDesc) -> Option<T> {
    match desc.ret {
        Ret::I32 => Some(T::I32),
        Ret::I64 => Some(T::I64),
        Ret::Unit | Ret::Never => None,
    }
}

/// A module that calls one import once with the given arguments and returns.
fn call_once(desc: &apprt::api::ImportDesc, args: &[i64]) -> Vec<u8> {
    let mut m = Module::with_main(Vec::new());
    let f = m.import(desc.name, &params(desc), result(desc));
    let mut code = Code::new();
    for (p, &v) in desc.params.iter().zip(args) {
        code = if p.ty.is_i64() {
            code.i64(v)
        } else {
            code.i32(v as i32)
        };
    }
    code = code.call(f);
    if result(desc).is_some() {
        code = code.drop_();
    }
    m.funcs[0] = code.end();
    m.encode()
}

fn fresh_host() -> TestHost {
    let mut host = TestHost::new();
    host.route("http", 200, b"{}");
    host.files.insert("f".into(), vec![1, 2, 3]);
    host
}

const MEM: i64 = 65536;

#[test]
fn out_of_bounds_buffers_fault_in_every_host_call() {
    let mut checked = 0;
    for desc in IMPORTS {
        for (i, p) in desc.params.iter().enumerate() {
            if !matches!(p.ty, Ty::Str | Ty::Ptr | Ty::Out) {
                continue;
            }
            let has_len = desc.params.get(i + 1).map(|n| n.ty) == Some(Ty::Len);
            // Benign values everywhere: valid pointers, 16-byte lengths, scalar 1.
            let benign: Vec<i64> = desc
                .params
                .iter()
                .map(|p| match p.ty {
                    Ty::Str | Ty::Ptr | Ty::Out => 1024,
                    Ty::Len => 16,
                    Ty::I32 | Ty::I64 => 1,
                })
                .collect();
            let bad_pointers: &[i64] = if has_len {
                &[MEM - 8, MEM, MEM + 4096, 0x7fff_fff0, -16, -1]
            } else {
                // Pointer to a fixed-size struct of at least 4 bytes.
                &[MEM - 2, MEM, 0x7fff_fff0, -1]
            };
            for &bad in bad_pointers {
                let mut args = benign.clone();
                args[i] = bad;
                let mut app = common::load(&call_once(desc, &args));
                let mut host = fresh_host();
                match host.run(&mut app) {
                    ExitReason::Fault(f) => {
                        assert_eq!(f.func, desc.name);
                        let FaultKind::OutOfBounds { ptr, memory, .. } = f.kind;
                        assert_eq!((ptr, memory), (bad as u32, MEM as u32));
                    }
                    other => panic!("{}({args:?}): expected a fault, got {other:?}", desc.name),
                }
                checked += 1;
            }
            // A huge length on a valid pointer faults as well.
            if has_len {
                for bad_len in [MEM - 1024 + 1, 0x7fff_ffff, -1] {
                    let mut args = benign.clone();
                    args[i + 1] = bad_len;
                    let mut app = common::load(&call_once(desc, &args));
                    let reason = fresh_host().run(&mut app);
                    assert!(
                        matches!(reason, ExitReason::Fault(f) if f.func == desc.name),
                        "{}({args:?}): {reason:?}",
                        desc.name
                    );
                    checked += 1;
                }
                // Zero length: no memory is touched, any pointer value is acceptable.
                let mut args = benign.clone();
                args[i] = -1;
                args[i + 1] = 0;
                let mut app = common::load(&call_once(desc, &args));
                let reason = fresh_host().run(&mut app);
                assert!(
                    !matches!(reason, ExitReason::Fault(_) | ExitReason::Trap(_)),
                    "{}: {reason:?}",
                    desc.name
                );
            }
        }
    }
    assert!(checked > 250, "{checked}");
}

#[test]
fn buffers_at_the_very_end_of_memory_are_accepted() {
    for desc in IMPORTS {
        let mut args: Vec<i64> = Vec::new();
        for (i, p) in desc.params.iter().enumerate() {
            let has_len = desc.params.get(i + 1).map(|n| n.ty) == Some(Ty::Len);
            args.push(match p.ty {
                Ty::Str | Ty::Ptr | Ty::Out if has_len => MEM - 16,
                Ty::Str | Ty::Ptr | Ty::Out => MEM - 12,
                Ty::Len => 16,
                Ty::I32 | Ty::I64 => 1,
            });
        }
        let mut app = common::load(&call_once(desc, &args));
        let reason = fresh_host().run(&mut app);
        assert!(
            !matches!(reason, ExitReason::Fault(_) | ExitReason::Trap(_)),
            "{}: {reason:?}",
            desc.name
        );
    }
}

#[test]
fn host_calls_without_a_memory_fault_instead_of_crashing() {
    for desc in IMPORTS {
        let args: Vec<i64> = desc.params.iter().map(|_| 8).collect();
        let mut m = Module::with_main(Vec::new());
        m.mem = Mem::None;
        let f = m.import(desc.name, &params(desc), result(desc));
        let mut code = Code::new();
        for (p, &v) in desc.params.iter().zip(&args) {
            code = if p.ty.is_i64() {
                code.i64(v)
            } else {
                code.i32(v as i32)
            };
        }
        code = code.call(f);
        if result(desc).is_some() {
            code = code.drop_();
        }
        m.funcs[0] = code.end();
        let mut app = common::load(&m.encode());
        let reason = fresh_host().run(&mut app);
        let has_pointer = desc
            .params
            .iter()
            .any(|p| matches!(p.ty, Ty::Str | Ty::Ptr | Ty::Out));
        if has_pointer {
            assert!(
                matches!(reason, ExitReason::Fault(_)),
                "{}: {reason:?}",
                desc.name
            );
        } else {
            assert!(
                !matches!(reason, ExitReason::Trap(_)),
                "{}: {reason:?}",
                desc.name
            );
        }
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn interesting(&mut self) -> i64 {
        const EDGES: [i64; 16] = [
            0,
            1,
            -1,
            2,
            7,
            16,
            255,
            256,
            4096,
            65535,
            65536,
            65537,
            0x7fff_ffff,
            -0x8000_0000,
            0x1_0000_0000,
            i64::MIN,
        ];
        match self.next() % 4 {
            0 => EDGES[(self.next() % 16) as usize],
            1 => (self.next() % 70_000) as i64,
            2 => (self.next() % 300) as i64,
            _ => self.next() as i64,
        }
    }
}

/// Random arguments to every host call, several calls per module, with random bytes in memory.
/// Nothing may panic or hang, and whatever happens the host ends with nothing left open.
#[test]
fn fuzz_the_abi_boundary_with_random_arguments() {
    let mut rng = Rng(0x5eed_1234_abcd_ef01);
    let mut outcomes = std::collections::BTreeMap::<String, u32>::new();
    for round in 0..1500 {
        let mut m = Module::with_main(Vec::new());
        let junk: Vec<u8> = (0..2048).map(|_| rng.next() as u8).collect();
        m.data.push((512, junk));
        m.data
            .push((4096, b"f\0https://x/\0{\"a\":[1,2]}\0a[1]\0key".to_vec()));
        let mut code = Code::new();
        for _ in 0..1 + rng.next() % 6 {
            let desc = &IMPORTS[(rng.next() % IMPORTS.len() as u64) as usize];
            let f = match m.imports.iter().position(|i| i.name == desc.name) {
                Some(i) => i as u32,
                None => m.import(desc.name, &params(desc), result(desc)),
            };
            for p in desc.params {
                let v = match (p.ty, rng.next() % 3) {
                    // Often point at the prepared strings so that calls get past validation.
                    (Ty::Str | Ty::Ptr | Ty::Out, 0) => 4096 + (rng.next() % 32) as i64,
                    (Ty::Len, 0) => (rng.next() % 12) as i64,
                    _ => rng.interesting(),
                };
                code = if p.ty.is_i64() {
                    code.i64(v)
                } else {
                    code.i32(v as i32)
                };
            }
            code = code.call(f);
            if result(desc).is_some() {
                code = code.drop_();
            }
        }
        m.funcs[0] = code.end();
        let wasm = m.encode();
        let mut app = App::load(&wasm, LoadOptions::default())
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        let mut host = fresh_host();
        host.tap(5, 1, 1);
        host.stop_after_frames = Some(50);
        let reason = host.run(&mut app);
        assert_eq!(app.stats().open_handles, 0, "round {round}");
        assert_eq!(
            host.open_file_count() + host.open_response_count(),
            0,
            "round {round}"
        );
        let kind = format!("{reason:?}");
        let kind = kind.split(['(', ' ', '{']).next().unwrap().to_string();
        assert!(
            kind != "Trap" && kind != "Watchdog",
            "round {round}: {reason:?}"
        );
        *outcomes.entry(kind).or_default() += 1;
    }
    // The fuzzer reached all the interesting ends.
    for kind in ["Exited", "Fault", "Panic", "Launch"] {
        assert!(outcomes.get(kind).copied().unwrap_or(0) > 5, "{outcomes:?}");
    }
}
