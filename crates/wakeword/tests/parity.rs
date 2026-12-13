//! Parity with the trainer's NumPy reference (`tools/wakeword-train/ref.py`): the vectors in
//! `tests/vectors/` are written by `install.py` from the reference implementation, the
//! assertions here are bit-exact. This is what makes the offline metrics transfer to the device.

mod common;

use common::{e2e_clips, no_gate, run, Rd};
use wakeword::{models, Frontend, Model, NetState, Verifier, VerifierState, HISTORY, N_MEL};

#[test]
fn frontend_matches_reference_bit_for_bit() {
    // frontend.bin holds the expected features and levels of the clips in e2e.bin.
    let mut rd = Rd::open("frontend.bin");
    let clips = e2e_clips();
    assert_eq!(rd.u32(), clips.len());
    assert!(clips.len() >= 4);
    let mut frames_total = 0;
    for (name, pcm, _) in &clips {
        let frames = rd.u32();
        let want = rd.i8s(frames * N_MEL);
        let levels = rd.i32s(frames);
        let mut fe = Frontend::new();
        let mut feat = [0i8; N_MEL];
        let mut rest = &pcm[..];
        let mut t = 0;
        while !rest.is_empty() {
            let (used, info) = fe.push(rest, &mut feat);
            rest = &rest[used..];
            if let Some(info) = info {
                assert_eq!(
                    &feat[..],
                    &want[t * N_MEL..(t + 1) * N_MEL],
                    "{name} frame {t}: features differ"
                );
                assert_eq!(info.level_q8, levels[t], "{name} frame {t}: level differs");
                t += 1;
            }
        }
        assert_eq!(t, frames, "{name}: frame count");
        frames_total += frames;
    }
    assert!(rd.done());
    assert!(frames_total > 300);
}

#[test]
fn networks_match_reference_bit_for_bit() {
    for (name, blob) in [
        ("s", models::HEY_GROK_S),
        ("m", models::HEY_GROK_M),
        ("l", models::HEY_GROK_L),
        ("x", models::HEY_GROK_EXACT),
    ] {
        let model = Model::parse(blob).unwrap_or_else(|e| panic!("model {name}: {e}"));
        let mut rd = Rd::open(&format!("net_{name}.bin"));
        let frames = rd.u32();
        let feats = rd.i8s(frames * N_MEL);
        let steps = rd.u32();
        let want = rd.i8s(steps);
        let mut st: NetState = NetState::new();
        let mut got = Vec::new();
        for f in feats.as_chunks::<N_MEL>().0 {
            if let Some(q) = model.step(&mut st, f) {
                got.push(q);
            }
        }
        assert_eq!(got.len(), steps, "model {name}: step count");
        assert_eq!(got, want, "model {name}: logits differ from the reference");
        // The vector must exercise the output range, or the comparison proves little.
        assert!(
            want.iter().any(|&q| q > 0) && want.iter().any(|&q| q < -64),
            "model {name}: weak vector"
        );
    }
}

#[test]
fn detector_scores_match_reference() {
    // Whole chain, gate off: PCM -> features -> network -> sigmoid table -> smoothing.
    let model = Model::parse(models::DEFAULT).unwrap();
    let clips = e2e_clips();
    assert!(clips.len() >= 3);
    let mut high = 0;
    for (name, pcm, want) in &clips {
        let (traces, _) = run(model, no_gate(), pcm, 320);
        let got: Vec<u8> = traces.iter().map(|t| t.score).collect();
        assert_eq!(&got, want, "{name}: score trace differs from the reference");
        high += want.iter().filter(|&&s| s > 128).count();
    }
    assert!(high > 0, "no clip of the vector reaches a high score");
}

#[test]
fn built_in_models_parse_and_fit() {
    for blob in [
        models::HEY_GROK_S,
        models::HEY_GROK_M,
        models::HEY_GROK_L,
        models::HEY_GROK_EXACT,
        models::DEFAULT,
    ] {
        let m = Model::parse(blob).unwrap();
        assert!(m.size_bytes() <= 64 * 1024);
        assert!(m.state_bytes() <= wakeword::MAX_STATE);
        let ops = m.operating_points();
        assert!(ops.thresholds[0] <= ops.thresholds[1] && ops.thresholds[1] <= ops.thresholds[2]);
        assert!(ops.thresholds[0] >= 16);
    }
}

#[test]
fn verifier_matches_reference_bit_for_bit() {
    // verify.bin: candidate windows (96 frames each) and the scores the NumPy reference gives.
    let v = Verifier::new(models::VERIFIER).expect("verifier model");
    assert!(v.model().state_bytes() <= wakeword::VERIFIER_STATE);
    assert!(v.candidate_threshold() >= 32);
    let mut rd = Rd::open("verify.bin");
    let n = rd.u32();
    let wins = rd.i8s(n * HISTORY * N_MEL);
    let want = rd.bytes(n).to_vec();
    let mut st = Box::new(VerifierState::new());
    let frames = wins.as_chunks::<N_MEL>().0;
    for (i, w) in frames.chunks(HISTORY).enumerate() {
        assert_eq!(v.score(&mut st, w), want[i], "window {i}");
    }
    assert!(
        want.iter().any(|&s| s > 200) && want.iter().any(|&s| s < 50),
        "weak vector"
    );
    // The stage-1 models must not be accepted where a verifier state is too small, and a
    // verifier must be refused (not run out of bounds) by a detector-sized state.
    let mut small: NetState = NetState::new();
    let mut out = [0i8; wakeword::MAX_BATCH];
    assert_eq!(v.model().feed(&mut small, &frames[..2], &mut out), 0);
}
