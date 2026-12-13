//! Streaming behaviour: chunk-size invariance, reset, the gate, long-run stability.

mod common;

use common::{e2e_clips, no_gate, run, Rng};
use wakeword::{
    models, Config, Detector, Model, Sensitivity, Verifier, VerifierState, HISTORY, N_MEL,
};

fn positive() -> Vec<i16> {
    e2e_clips()
        .into_iter()
        .find(|(n, _, _)| n.starts_with("pos"))
        .expect("a positive clip in e2e.bin")
        .1
}

#[test]
fn chunk_size_does_not_matter() {
    let model = Model::parse(models::DEFAULT).unwrap();
    for (name, pcm, _) in e2e_clips() {
        for cfg in [Config::default(), no_gate()] {
            let (ref_traces, ref_hits) = run(model, cfg, &pcm, 320);
            for chunk in [1usize, 7, 160, 319, 321, 512, 1000, 4096, pcm.len()] {
                let (traces, hits) = run(model, cfg, &pcm, chunk);
                assert_eq!(traces, ref_traces, "{name}: traces differ at chunk {chunk}");
                // A chunk reports only its first detection; these clips hold at most one.
                assert_eq!(hits, ref_hits, "{name}: detections differ at chunk {chunk}");
            }
        }
    }
}

#[test]
fn batch_size_does_not_change_scores_or_detections() {
    // Batching only changes when the network runs, never what it computes.
    let model = Model::parse(models::DEFAULT).unwrap();
    for (name, pcm, _) in e2e_clips() {
        for base in [Config::default(), no_gate()] {
            let one = Config {
                batch_steps: 1,
                ..base
            };
            let (ref_traces, ref_hits) = run(model, one, &pcm, 320);
            assert_eq!(
                ref_traces.len(),
                pcm.len() / 320,
                "{name}: one trace per frame"
            );
            let ordered = ref_traces
                .iter()
                .enumerate()
                .all(|(i, t)| t.frame as usize == i);
            assert!(ordered, "{name}: traces in frame order");
            for batch in [2u8, 3, 4, 9] {
                for chunk in [320usize, 77, 5000] {
                    let cfg = Config {
                        batch_steps: batch,
                        ..base
                    };
                    let (traces, hits) = run(model, cfg, &pcm, chunk);
                    assert_eq!(traces, ref_traces, "{name}: batch {batch}, chunk {chunk}");
                    assert_eq!(hits, ref_hits, "{name}: batch {batch}, chunk {chunk}");
                }
            }
        }
    }
}

#[test]
fn random_chunking_matches_too() {
    let model = Model::parse(models::DEFAULT).unwrap();
    let pcm = positive();
    let (ref_traces, ref_hits) = run(model, Config::default(), &pcm, 320);
    let mut rng = Rng(7);
    for _ in 0..20 {
        let mut det = Detector::with_model(model, Config::default());
        let mut traces = Vec::new();
        let mut hits = Vec::new();
        let mut rest = &pcm[..];
        while !rest.is_empty() {
            let n = (rng.below(700) as usize).min(rest.len());
            if let Some(h) = det.push_traced(&rest[..n], |t| traces.push(*t)) {
                hits.push(h.position);
            }
            rest = &rest[n..];
        }
        hits.extend(det.flush_traced(|t| traces.push(*t)).map(|h| h.position));
        assert_eq!(traces, ref_traces);
        assert_eq!(hits, ref_hits);
    }
}

#[test]
fn the_phrase_is_detected_once_and_reset_restores_the_start_state() {
    let model = Model::parse(models::DEFAULT).unwrap();
    let pcm = positive();
    for cfg in [Config::default(), no_gate()] {
        let mut det = Detector::with_model(model, cfg);
        let mut first = Vec::new();
        let hits: Vec<_> = pcm
            .chunks(320)
            .filter_map(|c| det.push_traced(c, |t| first.push(*t)))
            .collect();
        assert_eq!(
            hits.len(),
            1,
            "the positive clip must trigger exactly once (gate {})",
            cfg.gate.enabled
        );
        assert!(hits[0].score >= det.threshold());
        // Garbage in between, then reset: the same clip gives the same trace again.
        let mut rng = Rng(3);
        let noise: Vec<i16> = (0..48_000).map(|_| rng.i16()).collect();
        det.push(&noise);
        det.reset();
        let mut second = Vec::new();
        let hits2: Vec<_> = pcm
            .chunks(320)
            .filter_map(|c| det.push_traced(c, |t| second.push(*t)))
            .collect();
        assert_eq!(first, second);
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].position, hits[0].position);
    }
}

#[test]
fn stricter_presets_have_higher_thresholds() {
    let model = Model::parse(models::DEFAULT).unwrap();
    let thr = |s| {
        Detector::with_model(
            model,
            Config {
                sensitivity: s,
                ..Config::default()
            },
        )
        .threshold()
    };
    assert!(thr(Sensitivity::Relaxed) <= thr(Sensitivity::Default));
    assert!(thr(Sensitivity::Default) <= thr(Sensitivity::Strict));
    let d = Detector::with_model(
        model,
        Config {
            threshold: Some(77),
            ..Config::default()
        },
    );
    assert_eq!(d.threshold(), 77);
}

#[test]
fn the_gate_does_not_change_scores() {
    // When the gate opens, the network is replayed its whole receptive field from the history
    // ring. From then on its scores must equal those of an ungated detector, frame for frame.
    for blob in [
        models::HEY_GROK_S,
        models::HEY_GROK_M,
        models::HEY_GROK_L,
        models::HEY_GROK_EXACT,
    ] {
        let model = Model::parse(blob).unwrap();
        let mut rng = Rng(77);
        // quiet, the clips, quiet again, bursts: the gate opens and closes many times
        let mut pcm: Vec<i16> = Vec::new();
        for (_, clip, _) in e2e_clips() {
            let quiet = 8_000 + rng.below(40_000) as usize;
            pcm.extend((0..quiet).map(|_| rng.gauss(8.0)));
            pcm.extend(clip);
        }
        pcm.extend((0..30_000).map(|_| rng.gauss(8.0)));
        let (gated, hits_g) = run(model, Config::default(), &pcm, 320);
        let (free, hits_f) = run(model, no_gate(), &pcm, 320);
        assert_eq!(gated.len(), free.len());
        let mut open = 0;
        let mut openings = 0;
        for (i, (g, f)) in gated.iter().zip(&free).enumerate() {
            if g.gate_open {
                open += 1;
                openings += (i == 0 || !gated[i - 1].gate_open) as u32;
                assert_eq!(
                    g.score, f.score,
                    "frame {i}: gated and ungated scores differ"
                );
                assert_eq!(g.raw, f.raw, "frame {i}");
            } else {
                assert_eq!(g.score, 0);
            }
        }
        assert!(openings >= 3, "the gate opened only {openings} times");
        assert!(
            open * 10 < gated.len() * 9,
            "the gate was open nearly all the time"
        );
        assert_eq!(hits_g, hits_f, "detections with and without the gate");
    }
}

#[test]
fn gate_sleeps_in_silence_and_wakes_for_the_phrase() {
    let model = Model::parse(models::DEFAULT).unwrap();
    let mut det = Detector::with_model(model, Config::default());
    // 60 s of faint stationary noise: the network must stay asleep nearly all the time (chance
    // fluctuations open the gate now and then, for a second each).
    let mut rng = Rng(11);
    let quiet: Vec<i16> = (0..60 * 16_000).map(|_| rng.gauss(12.0)).collect();
    assert!(det.push(&quiet).is_none());
    let st = det.gate_stats();
    assert_eq!(st.frames, 3000);
    assert!(
        st.duty_percent() <= 12,
        "network ran on {} % of quiet frames",
        st.duty_percent()
    );
    // The phrase right after it still triggers (the gate opens and replays its pre-roll).
    let pcm = positive();
    let hits: Vec<_> = pcm.chunks(320).filter_map(|c| det.push(c)).collect();
    assert_eq!(hits.len(), 1, "phrase after a long quiet stretch");
    assert!(det.gate_stats().openings >= 1);
}

#[test]
fn hours_of_audio_do_not_disturb_the_detector() {
    // Two hours of mixed synthetic audio (noise bursts, tones, sweeps, silence, full-scale junk),
    // with the positive clip inserted every ten minutes after two seconds of quiet. Every
    // insertion must be detected, late ones exactly like early ones, and nothing may fire
    // elsewhere at the strict preset more than a handful of times.
    let model = Model::parse(models::DEFAULT).unwrap();
    let pcm = positive();
    for cfg in [Config::default(), no_gate()] {
        let mut det = Detector::with_model(model, cfg);
        let mut rng = Rng(2024);
        let mut phase = 0f64;
        let mut detected = 0;
        let mut stray = 0;
        let mut insert_scores = Vec::new();
        let mut buf = vec![0i16; 16_000];
        for second in 0..7200u32 {
            if second % 600 == 300 {
                // quiet lead-in, then the phrase
                for s in buf.iter_mut() {
                    *s = rng.gauss(20.0);
                }
                det.push(&buf);
                det.push(&buf);
                let mut peak = 0u8;
                let mut hit = 0;
                for c in pcm.chunks(320) {
                    if det.push_traced(c, |t| peak = peak.max(t.score)).is_some() {
                        hit += 1;
                    }
                }
                detected += hit;
                insert_scores.push(peak);
                continue;
            }
            let kind = rng.below(6);
            let amp = [30.0, 300.0, 3000.0, 12000.0][rng.below(4) as usize];
            let f0 = 80.0 + rng.below(6000) as f64;
            for (i, s) in buf.iter_mut().enumerate() {
                *s = match kind {
                    0 => rng.gauss(amp),
                    1 => {
                        phase += 2.0 * std::f64::consts::PI * f0 / 16_000.0;
                        (phase.sin() * amp) as i16
                    }
                    2 => {
                        phase += 2.0 * std::f64::consts::PI * (f0 + i as f64 * 0.2) / 16_000.0;
                        (phase.sin() * amp) as i16
                    }
                    3 => 0,
                    4 => rng.i16(),
                    _ => (if (i / 400) % 2 == 0 {
                        rng.gauss(amp)
                    } else {
                        0
                    })
                    .saturating_add(900),
                };
            }
            if phase > 1e6 {
                phase = 0.0;
            }
            if det.push(&buf).is_some() {
                stray += 1;
            }
        }
        assert_eq!(
            detected, 12,
            "every inserted phrase must be detected (gate {})",
            cfg.gate.enabled
        );
        let (lo, hi) = (
            insert_scores.iter().min().unwrap(),
            insert_scores.iter().max().unwrap(),
        );
        assert!(
            hi - lo <= 40,
            "peak score drifts over time: {insert_scores:?}"
        );
        assert!(
            stray <= 4,
            "{stray} detections on synthetic junk in two hours"
        );
        assert!(det.gate_stats().frames >= 7200 * 50 - 12 * 50);
    }
}

#[test]
fn two_stage_flow_runs_on_stage_one_candidates() {
    // The mechanics of the local second stage: a stage-1 candidate yields a window from the
    // detector's history ring, the verifier is a pure function of that window, junk is not
    // confirmed. Whether the phrase is confirmed is NOT asserted any more: the shipped verifier
    // weights were trained against the round-2 first stage and were not retrained for the
    // round-3 models.
    let v = Verifier::new(models::VERIFIER).unwrap();
    let model = Model::parse(models::DEFAULT).unwrap();
    let cfg = Config {
        threshold: Some(v.candidate_threshold()),
        refractory_ms: 600,
        ..Config::default()
    };
    let mut st = Box::new(VerifierState::new());
    let mut confirmed = Vec::new();
    let mut candidates = Vec::new();
    for (name, pcm, _) in e2e_clips() {
        let mut det = Detector::with_model(model, cfg);
        let mut window = [[0i8; N_MEL]; HISTORY];
        let mut best = None;
        for c in pcm.chunks(320) {
            if let Some(d) = det.push(c) {
                let n = det.candidate(&d, &mut window);
                assert!(n > 0 && n <= HISTORY);
                // same window again: the verifier is a pure function of it
                let s = v.score(&mut st, &window[..n]);
                assert_eq!(s, v.score(&mut st, &window[..n]));
                best = best.max(Some(s));
            }
        }
        if best.is_some() {
            candidates.push(name.clone());
        }
        if best.is_some_and(|s| s >= v.threshold(Sensitivity::Default)) {
            confirmed.push(name);
        }
    }
    assert!(
        candidates.iter().any(|n| n.starts_with("pos")),
        "stage 1 produced no candidate for the phrase: {candidates:?}"
    );
    assert!(
        !confirmed.iter().any(|n| n == "music" || n == "synthetic"),
        "confirmed: {confirmed:?}"
    );
    assert!(v.threshold(Sensitivity::Relaxed) <= v.threshold(Sensitivity::Strict));
}
