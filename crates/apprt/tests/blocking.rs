//! Suspend/resume of every blocking host call: the guest checks the value each call is resumed
//! with, the test checks the host-side effects, and that the list of blocking imports is
//! complete.
#![allow(clippy::field_reassign_with_default)]

mod common;

use apprt::api::IMPORTS;
use apprt::testhost::{AudioEvent, TestHost};
use apprt::ExitReason;

fn prepared_host() -> TestHost {
    let mut host = TestHost::new();
    host.tap(1000, 10, 20);
    host.files.insert("beep.wav".into(), b"RIFF".to_vec());
    host.route(
        "https://example.test/data",
        200,
        br#"{"a":{"b":[1,2,"x"],"t":-3.5,"ok":true}}"#,
    );
    host.route("http://example.test/post", 201, b"created");
    host.route("https://example.test/missing", 404, b"not here");
    host.http_chunk = 5;
    host
}

#[test]
fn every_blocking_call_resumes_with_the_right_value() {
    let wasm = common::guest("blocking.rs");
    for yields in [0, 1, 5] {
        let mut host = prepared_host();
        host.async_yields = yields;
        let mut app = common::load(&wasm);
        let reason = host.run(&mut app);
        assert_eq!(reason, ExitReason::Exited(0), "{}", host.log_text());
        assert!(host.log_text().contains("blocking: all ok"));
        let stats = app.stats();
        assert!(stats.suspends >= 60, "{stats:?}");
        assert_eq!(stats.open_handles, 0);
        assert_eq!(host.open_file_count() + host.open_response_count(), 0);

        // Host-side effects.
        assert_eq!(host.files.get("rec.wav").map(Vec::len), Some(3244));
        assert!(!host.files.contains_key("b.txt"));
        assert_eq!(host.kv.get("n").map(Vec::as_slice), Some(&b"-42"[..]));
        assert!(!host.kv.contains_key("volume"));
        assert_eq!(host.http_log.len(), 4);
        assert_eq!(
            host.http_log[1],
            "POST http://example.test/post headers=13 body=7 timeout=15000"
        );
        assert!(matches!(
            host.audio[0],
            AudioEvent::Pcm {
                samples: 800,
                rate_hz: 16000,
                volume: 70,
                ..
            }
        ));
        assert!(matches!(
            host.audio[1],
            AudioEvent::Pcm {
                samples: 400,
                rate_hz: 8000,
                volume: 40,
                ..
            }
        ));
        assert_eq!(
            host.audio[2],
            AudioEvent::File {
                path: "beep.wav".into(),
                volume: 50
            }
        );
        assert_eq!(
            host.audio[3],
            AudioEvent::Record {
                rate_hz: 16000,
                ms: 50
            }
        );
        assert_eq!(stats.record_ms, 150);
        assert_eq!(stats.file_bytes_written, 11 + 6 + 3244);
        assert_eq!(stats.http_requests, 4);
    }
}

#[test]
fn the_guest_covers_every_blocking_import() {
    let wasm = common::guest("blocking.rs");
    let info = apprt::inspect(&wasm).unwrap();
    let used: Vec<&str> = info.imports.iter().map(|i| i.name).collect();
    for d in IMPORTS.iter().filter(|d| d.blocking) {
        assert!(
            used.contains(&d.name),
            "blocking import `{}` is not exercised",
            d.name
        );
    }
}

#[test]
fn results_do_not_depend_on_slice_size() {
    let wasm = common::guest("blocking.rs");
    for slice in [50, 1_000, 1_000_000] {
        let mut host = prepared_host();
        let mut limits = apprt::Limits::default();
        limits.slice_fuel = slice;
        let mut app = common::load_with(&wasm, limits);
        assert_eq!(
            host.run(&mut app),
            ExitReason::Exited(0),
            "slice {slice}: {}",
            host.log_text()
        );
    }
}
