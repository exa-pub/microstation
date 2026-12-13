//! Fuel slicing must not change what an app computes: the same app run with very different
//! slice sizes burns the same fuel, makes the same host calls and draws the same picture.
#![allow(clippy::field_reassign_with_default)]

mod common;

use apprt::testhost::TestHost;
use apprt::{ExitReason, Limits};

fn run(
    wasm: &[u8],
    slice: u64,
    frames: u64,
    prepare: impl Fn(&mut TestHost),
) -> (u64, u64, u64, u64) {
    let mut limits = Limits::default();
    limits.slice_fuel = slice;
    limits.burst_fuel = 0; // forced rests advance the virtual clock at slice boundaries
    let mut host = TestHost::new();
    prepare(&mut host);
    let mut app = common::load_with(wasm, limits);
    assert_eq!(host.run_frames(&mut app, frames), ExitReason::Killed);
    let s = app.stats();
    (host.fb.hash(), s.fuel, s.host_calls, s.slices)
}

#[test]
fn slicing_is_deterministic() {
    for (name, frames) in [
        ("plasma.rs", 4),
        ("clock.rs", 3),
        ("stars.c", 20),
        ("paint.rs", 30),
    ] {
        let Some(wasm) = common::example(name) else {
            continue;
        };
        let prepare = |h: &mut TestHost| h.drag(100, (20, 60), (200, 200), 8);
        let reference = run(&wasm, 20_000, frames, prepare);
        let mut slice_counts = vec![reference.3];
        for slice in [1, 97, 1_000, 5_003, 1_000_000] {
            let r = run(&wasm, slice, frames, prepare);
            assert_eq!(
                (r.0, r.1, r.2),
                (reference.0, reference.1, reference.2),
                "{name} slice {slice}"
            );
            slice_counts.push(r.3);
        }
        // The slice size really was different.
        assert!(
            slice_counts[1] > slice_counts[0],
            "{name}: {slice_counts:?}"
        );
        // Same run twice: identical in every respect.
        assert_eq!(run(&wasm, 20_000, frames, prepare), reference);
    }
}

#[test]
fn a_slice_never_exceeds_its_budget_by_much() {
    // With N-fuel slices, total fuel / slices stays near N for a CPU-bound app.
    let wasm = common::example("plasma.rs").unwrap();
    let (_, fuel, _, slices) = run(&wasm, 2_000, 3, |_| {});
    let per_slice = fuel / slices.max(1);
    assert!(
        (1_500..=2_600).contains(&per_slice),
        "{per_slice} fuel per slice"
    );
}
