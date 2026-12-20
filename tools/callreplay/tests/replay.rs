//! The bench on its synthetic captures (no voice of anybody), and on the recordings of real
//! calls that are kept outside the repository, when they are there.

use callreplay::{bench, synth, Capture};

#[test]
fn a_capture_file_reads_back_as_it_was_written() {
    for name in synth::NAMES {
        let cap = synth::by_name(name).unwrap();
        assert_eq!(Capture::parse(&cap.to_bytes()).unwrap(), cap, "{name}");
    }
}

#[test]
fn every_replay_of_a_capture_gives_the_same_bytes() {
    for name in synth::NAMES {
        let cap = synth::by_name(name).unwrap();
        let (a, ma) = bench(&cap);
        let (b, mb) = bench(&cap);
        assert_eq!(a.wire, b.wire, "{name}: the wire frames");
        assert_eq!(a.decisions, b.decisions, "{name}: the decisions");
        assert_eq!(ma.digest, mb.digest, "{name}");
    }
}

/// The outputs of the synthetic captures as they are now. A change of the uplink chain that
/// is not meant to change what it does (a move, a split) leaves them as they are; one that is
/// meant to, changes them here, and says why in its commit.
#[test]
fn the_chain_does_what_it_did() {
    let want = [
        ("bot_only", 0xad29_367d_0459_c233u64),
        ("barge", 0x5c3c_6411_7474_1b67),
        ("half", 0xc1b9_c3b7_d5df_ea04),
        // (barge's call in a board-loopback frame: the same outputs)
        ("loopback", 0x5c3c_6411_7474_1b67),
    ];
    let got: Vec<(&str, u64)> = want
        .iter()
        .map(|(name, _)| (*name, bench(&synth::by_name(name).unwrap()).1.digest))
        .collect();
    assert_eq!(
        got,
        want,
        "the replay's outputs changed (wire frames or decisions): {}",
        got.iter()
            .map(|(n, d)| format!("{n} {d:#018x}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
}

#[test]
fn the_synthetic_calls_measure_as_expected() {
    // only the bot speaks: the station never takes its echo for the caller
    let (_, m) = bench(&synth::bot_only());
    assert_eq!(
        (m.false_cuts, m.false_suspects, m.false_gate_opens),
        (0, 0, 0),
        "{}",
        m.report()
    );
    let (erle, _, adapted) = m.canceller.unwrap();
    assert!(adapted && erle > 20.0, "{}", m.report());
    assert!(m.suppression_db.unwrap() > 20.0, "{}", m.report());
    // the caller over the bot: the server's cut is played back, the start is measured
    let (_, m) = bench(&synth::barge());
    let (at, clipped, cut) = m.onsets[0];
    assert_eq!(at, 7000);
    assert!(clipped.is_some_and(|ms| ms < 2000), "{}", m.report());
    assert!(cut.is_some_and(|ms| ms <= 400), "{}", m.report());
    // half duplex: the frames of both turns went to the session, no gate
    let (out, m) = bench(&synth::half());
    assert!(m.frames > 200 && m.onsets[0].1.is_none(), "{}", m.report());
    assert!(out
        .wire
        .iter()
        .any(|w| w.contains("input_audio_buffer.append")));
}

/// Recordings of real calls (`tools/hw/ws.py capture`), kept outside the repository: in
/// `$CALLREPLAY_CAPTURES` or `.target/captures` of the repository. Each is replayed and
/// reported; a `NAME.digest` next to `NAME.mscap` (the digest's hex) must match.
#[test]
fn the_recorded_calls_replay() {
    let dir = std::env::var("CALLREPLAY_CAPTURES")
        .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/../../.target/captures").into());
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("no recorded calls in {dir}: skipped");
        return;
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "mscap"))
        .collect();
    paths.sort();
    for path in paths {
        let cap = Capture::parse(&std::fs::read(&path).unwrap()).unwrap();
        let (_, m) = bench(&cap);
        eprintln!("{}:\n{}", path.display(), m.report());
        if let Ok(want) = std::fs::read_to_string(path.with_extension("digest")) {
            assert_eq!(
                format!("{:016x}", m.digest),
                want.trim(),
                "{}: the replay's outputs changed",
                path.display()
            );
        }
    }
}
