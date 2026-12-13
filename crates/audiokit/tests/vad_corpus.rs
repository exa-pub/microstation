//! VAD on a synthetic corpus: formant-synthesised utterances in four kinds of stationary noise
//! at several signal-to-noise ratios, plus noise-only and click-only recordings.
//!
//! `cargo test --test vad_corpus -- --nocapture` prints the figures quoted in the README.

use audiokit::synth::{clicks, mix, noise, speech, NoiseKind, Utterance};
use audiokit::vad::{Vad, VadConfig, VadEvent};

const RATE: u32 = 16_000;
const KINDS: [Option<NoiseKind>; 5] = [
    None,
    Some(NoiseKind::White),
    Some(NoiseKind::Pink),
    Some(NoiseKind::Hum),
    Some(NoiseKind::Fan),
];

struct Run {
    /// Per 20 ms frame: raw decision, smoothed decision.
    raw: Vec<bool>,
    events: Vec<(usize, VadEvent)>,
}

fn run(cfg: VadConfig, x: &[i16]) -> Run {
    let mut vad = Vad::new(RATE, cfg);
    let mut r = Run {
        raw: Vec::new(),
        events: Vec::new(),
    };
    for (i, frame) in x.chunks(320).enumerate() {
        if let Some(e) = vad.process(frame) {
            r.events.push((i * 20 + 20, e));
        }
        r.raw.push(vad.frame_active());
    }
    r
}

fn noisy(u: &Utterance, kind: Option<NoiseKind>, snr_db: f64, seed: u32, level: u16) -> Vec<i16> {
    let mut x = u.samples.clone();
    if let Some(kind) = kind {
        let n = noise(
            kind,
            RATE,
            seed,
            x.len(),
            (f64::from(level) / 10f64.powf(snr_db / 20.0)) as u16,
        );
        mix(&mut x, 0, &n);
    }
    x
}

#[derive(Default, Clone, Copy)]
struct Counts {
    tp: u32,
    fp: u32,
    fn_: u32,
}

impl Counts {
    fn precision(&self) -> f64 {
        f64::from(self.tp) / f64::from((self.tp + self.fp).max(1))
    }
    fn recall(&self) -> f64 {
        f64::from(self.tp) / f64::from((self.tp + self.fn_).max(1))
    }
}

/// Frame-level counts of the raw decision against the word positions. Frames within 40 ms of
/// a word edge are not scored (the synthetic words fade in and out).
fn score(u: &Utterance, raw: &[bool], c: &mut Counts) {
    let mask = u.mask();
    for (f, &active) in raw.iter().enumerate() {
        let (a, b) = (f * 320, ((f + 1) * 320).min(mask.len()));
        if a >= b {
            break;
        }
        let truth = mask[a..b].iter().filter(|m| **m).count() * 2 >= b - a;
        let lo = a.saturating_sub(640);
        let hi = (b + 640).min(mask.len());
        let near_edge = mask[lo..hi].iter().any(|m| *m != truth);
        if near_edge {
            continue;
        }
        match (truth, active) {
            (true, true) => c.tp += 1,
            (false, true) => c.fp += 1,
            (true, false) => c.fn_ += 1,
            (false, false) => {}
        }
    }
}

#[test]
fn frame_precision_and_recall() {
    println!("VAD frame decisions (20 ms frames, default config), 12 utterances per cell, speech at -30 and -20 dBFS");
    println!(
        "{:<8} {:>6} {:>10} {:>8}",
        "noise", "SNR", "precision", "recall"
    );
    let mut total = Counts::default();
    for kind in KINDS {
        for snr in [20.0, 10.0, 5.0] {
            if kind.is_none() && snr != 20.0 {
                continue;
            }
            let mut c = Counts::default();
            for seed in 0..12u32 {
                let level = if seed % 2 == 0 { 1000 } else { 3300 };
                let u = speech(RATE, 100 + seed, 6, level, 1000, 1500);
                let x = noisy(&u, kind, snr, seed, level);
                score(&u, &run(VadConfig::default(), &x).raw, &mut c);
            }
            let name = kind.map_or("none".to_owned(), |k| format!("{k:?}").to_lowercase());
            println!(
                "{:<8} {:>4} dB {:>9.1}% {:>7.1}%",
                name,
                if kind.is_none() {
                    "inf".to_owned()
                } else {
                    format!("{snr:.0}")
                },
                100.0 * c.precision(),
                100.0 * c.recall()
            );
            // Per-cell bounds, a little below what is measured.
            let (p_min, r_min) = if snr >= 20.0 {
                (0.99, 0.95)
            } else if snr >= 10.0 {
                (0.99, 0.83)
            } else {
                (0.99, 0.60)
            };
            assert!(
                c.precision() >= p_min,
                "{name} {snr} dB precision {:.3}",
                c.precision()
            );
            assert!(
                c.recall() >= r_min,
                "{name} {snr} dB recall {:.3}",
                c.recall()
            );
            total.tp += c.tp;
            total.fp += c.fp;
            total.fn_ += c.fn_;
        }
    }
    println!(
        "{:<8} {:>6} {:>9.1}% {:>7.1}%",
        "all",
        "",
        100.0 * total.precision(),
        100.0 * total.recall()
    );
    assert!(total.precision() >= 0.995 && total.recall() >= 0.85);
}

#[test]
fn speech_from_across_a_quiet_room_is_an_utterance_too() {
    // -56 dBFS (RMS 52: a metre or two from the Core2's microphone) over a room 20 dB
    // quieter. With an absolute floor of -52 dBFS (`min_level` 80) none of these was found.
    let cfg = VadConfig::dictation();
    for seed in 0..10u32 {
        let u = speech(RATE, 900 + seed, 5, 52, 1200, 2500);
        let x = noisy(&u, Some(NoiseKind::Pink), 20.0, seed, 52);
        let r = run(cfg, &x);
        let (first, last) = u.span();
        let (first_ms, last_ms) = ((first / 16) as i64, (last / 16) as i64);
        let starts: Vec<i64> = r
            .events
            .iter()
            .filter(|e| e.1 == VadEvent::SpeechStart)
            .map(|e| e.0 as i64)
            .collect();
        let ends: Vec<i64> = r
            .events
            .iter()
            .filter(|e| e.1 == VadEvent::SpeechEnd)
            .map(|e| e.0 as i64)
            .collect();
        assert_eq!(
            (starts.len(), ends.len()),
            (1, 1),
            "seed {seed}: {:?}",
            r.events
        );
        assert!(
            (0..=600).contains(&(starts[0] - first_ms)),
            "seed {seed}: start {} ms after the first word",
            starts[0] - first_ms
        );
        let end_late = ends[0] - (last_ms + i64::from(cfg.hangover_ms));
        assert!(
            end_late.abs() <= 300,
            "seed {seed}: end off by {end_late} ms"
        );
    }
}

#[test]
fn silence_after_a_loud_sound_is_silence() {
    // (the detector's high-pass once kept up to 25 LSB of DC after a loud sound: "sound" at
    // -62 dBFS for as long as nothing else came)
    let mut x = speech(RATE, 77, 3, 8000, 500, 0).samples;
    x.extend(std::iter::repeat_n(0i16, 3 * RATE as usize));
    let r = run(VadConfig::dictation(), &x);
    let tail = &r.raw[r.raw.len() - 2 * 50..];
    assert!(tail.iter().all(|a| !a), "active frames in digital silence");
    assert_eq!(r.events.last().map(|e| e.1), Some(VadEvent::SpeechEnd));
}

#[test]
fn utterances_are_found_once_and_end_on_time() {
    // Dictation preset: one start per utterance, the end `hangover_ms` after the last word.
    let cfg = VadConfig::dictation();
    let (mut found, mut total, mut worst_start, mut worst_end) = (0u32, 0u32, 0i64, 0i64);
    let mut start_delays = Vec::new();
    for kind in KINDS {
        for snr in [20.0, 10.0] {
            for seed in 0..10u32 {
                let u = speech(RATE, 500 + seed, 5, 2500, 1200, 2500);
                let x = noisy(&u, kind, snr, seed, 2500);
                let r = run(cfg, &x);
                total += 1;
                let (first, last) = u.span();
                let (first_ms, last_ms) = ((first / 16) as i64, (last / 16) as i64);
                let starts: Vec<i64> = r
                    .events
                    .iter()
                    .filter(|e| e.1 == VadEvent::SpeechStart)
                    .map(|e| e.0 as i64)
                    .collect();
                let ends: Vec<i64> = r
                    .events
                    .iter()
                    .filter(|e| e.1 == VadEvent::SpeechEnd)
                    .map(|e| e.0 as i64)
                    .collect();
                assert_eq!(
                    (starts.len(), ends.len()),
                    (1, 1),
                    "{kind:?} {snr} dB seed {seed}: {:?}",
                    r.events
                );
                let start_late = starts[0] - first_ms;
                let end_late = ends[0] - (last_ms + i64::from(cfg.hangover_ms));
                worst_start = worst_start.max(start_late);
                start_delays.push(start_late);
                worst_end = worst_end.max(end_late.abs());
                assert!(
                    (0..=550).contains(&start_late),
                    "{kind:?} {snr} dB seed {seed}: start {start_late} ms after the first word"
                );
                assert!(
                    (-150..=150).contains(&end_late),
                    "{kind:?} {snr} dB seed {seed}: end off by {end_late} ms"
                );
                found += 1;
            }
        }
    }
    start_delays.sort_unstable();
    let median = start_delays[start_delays.len() / 2];
    let p90 = start_delays[start_delays.len() * 9 / 10];
    println!(
        "end-of-utterance (dictation preset): {found}/{total} utterances found exactly once; start reported {median} ms (median), {p90} ms (90 %), at most {worst_start} ms after the first word began; end within {worst_end} ms of last word + hangover"
    );
}

#[test]
fn stationary_noise_and_clicks_do_not_trigger() {
    let mut false_starts = 0;
    let mut seconds = 0.0;
    for kind in [
        NoiseKind::White,
        NoiseKind::Pink,
        NoiseKind::Hum,
        NoiseKind::Fan,
    ] {
        for level in [60u16, 300, 1500, 6000] {
            let x = noise(kind, RATE, 9, 20 * RATE as usize, level);
            let r = run(VadConfig::default(), &x);
            // A loud noise from the very first sample may be taken for speech until the
            // stationarity rule has seen it; after that nothing may trigger.
            let late: Vec<_> = r.events.iter().filter(|e| e.0 > 3500).collect();
            assert!(late.is_empty(), "{kind:?} at {level}: {:?}", r.events);
            let active_after = r.raw[200..].iter().filter(|a| **a).count();
            assert!(
                active_after <= 2,
                "{kind:?} at {level}: {active_after} active frames after 4 s"
            );
            false_starts += late.len();
            seconds += 16.5;
        }
    }
    // Clicks on top of quiet noise: too short to be speech.
    let mut x = noise(NoiseKind::Pink, RATE, 4, 20 * RATE as usize, 100);
    mix(&mut x, 0, &clicks(RATE, 4, 20 * RATE as usize, 40, 20_000));
    let r = run(VadConfig::default(), &x);
    assert!(r.events.is_empty(), "clicks: {:?}", r.events);
    println!("noise only: {false_starts} false starts in {seconds:.0} s of white/pink/hum/fan noise at -55..-15 dBFS; 40 clicks: 0 false starts");
}

#[test]
fn a_noise_that_switches_on_is_adopted_as_the_floor() {
    // 3 s quiet, then a fan at -26 dBFS for 12 s, then speech in that noise.
    let u = speech(RATE, 77, 5, 6000, 15_000, 2000);
    let mut x = u.samples.clone();
    let quiet = noise(NoiseKind::Pink, RATE, 1, x.len(), 60);
    mix(&mut x, 0, &quiet);
    let fan = noise(NoiseKind::Fan, RATE, 2, x.len() - 3 * RATE as usize, 1600);
    mix(&mut x, 3 * RATE as usize, &fan);
    let r = run(VadConfig::default(), &x);
    println!("noise switching on at 3.0 s: events {:?}", r.events);
    // The onset may be reported as speech, but it must be released within stationary_ms +
    // hangover (+ margin), and the speech at 15 s must then be found.
    let first_word_ms = u.span().0 / 16;
    let before: Vec<_> = r.events.iter().filter(|e| e.0 < first_word_ms).collect();
    assert!(before.len() <= 2, "{before:?}");
    if let Some(end) = before.iter().find(|e| e.1 == VadEvent::SpeechEnd) {
        assert!(end.0 <= 3000 + 2000 + 500 + 400, "released at {} ms", end.0);
    }
    assert!(
        before.len() != 1,
        "a start without an end before the speech: {before:?}"
    );
    let after: Vec<_> = r.events.iter().filter(|e| e.0 >= first_word_ms).collect();
    assert!(
        after
            .first()
            .is_some_and(|e| e.1 == VadEvent::SpeechStart && e.0 <= first_word_ms + 400),
        "{after:?}"
    );
    assert!(after.last().is_some_and(|e| e.1 == VadEvent::SpeechEnd));
}

#[test]
fn barge_in_preset_reacts_quickly() {
    let cfg = VadConfig::barge_in();
    let mut worst = 0usize;
    for seed in 0..10u32 {
        let u = speech(RATE, 900 + seed, 3, 4000, 800, 800);
        let x = noisy(&u, Some(NoiseKind::Pink), 20.0, seed, 4000);
        let r = run(cfg, &x);
        let start = r
            .events
            .iter()
            .find(|e| e.1 == VadEvent::SpeechStart)
            .unwrap_or_else(|| panic!("seed {seed}: no start"))
            .0;
        let late = start.saturating_sub(u.span().0 / 16);
        worst = worst.max(late);
        assert!(late <= 260, "seed {seed}: {late} ms");
    }
    println!("barge-in preset: speech start reported at most {worst} ms after the word began (min_speech_ms = {})", cfg.min_speech_ms);
}
