//! Modem tests against the channel simulator.
//!
//! Run with `cargo test --release` (they also pass in debug, just slower).
use sonic::chime::{frame_duration_ms, modulate_i16, Modulator, Receiver};
use sonic::RxPhase;
use sonic::sim::*;

fn rand_payload(rng: &mut SimRng, len: usize) -> Vec<u8> {
    let mut p = vec![0u8; len];
    rng.bytes(&mut p);
    p
}

#[test]
fn clean_loopback_every_length() {
    let mut rng = SimRng::new(1);
    for len in 1..=127usize {
        let payload = rand_payload(&mut rng, len);
        let mut pcm = vec![0i16; 2000 + rng.below(3000)];
        pcm.extend(modulate_i16(&payload, 16_000).unwrap());
        pcm.extend(std::iter::repeat_n(0, 1600));
        let mut rx = Receiver::new();
        let frames = feed(&mut rx, &pcm, &mut rng);
        assert_eq!(frames.len(), 1, "len {len}");
        assert_eq!(frames[0].as_bytes(), &payload[..], "len {len}");
        let info = rx.last_frame_info().unwrap();
        assert_eq!((info.corrected, info.erased, info.combined), (0, 0, false), "len {len}");
        assert!(info.clock_ppm.abs() < 300, "len {len}: {} ppm", info.clock_ppm);
        let st = rx.status();
        // (data that happens to resemble the melody may cost a refinement, nothing more)
        assert!(st.detections <= 2, "len {len}: {st:?}");
        assert_eq!((st.syncs, st.frames_ok, st.frames_failed), (1, 1, 0), "len {len}");
    }
}

#[test]
fn pathological_payloads() {
    // constant and periodic data must not confuse sync or timing recovery
    let mut rng = SimRng::new(2);
    for payload in [vec![0u8; 56], vec![0xff; 105], vec![0x55; 72], (0..88).map(|i| (i % 2) as u8).collect::<Vec<u8>>()] {
        let mut pcm = vec![0i16; 4000];
        pcm.extend(modulate_i16(&payload, 16_000).unwrap());
        pcm.extend(std::iter::repeat_n(0, 1600));
        let mut rx = Receiver::new();
        let frames = feed(&mut rx, &pcm, &mut rng);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].as_bytes(), &payload[..]);
        assert_eq!(rx.status().detections, 1);
    }
}

#[test]
fn rejects_bad_arguments() {
    assert!(Modulator::new(&[], 16_000).is_err());
    assert!(Modulator::new(&[0; 128], 16_000).is_err());
    assert!(Modulator::new(&[0; 10], 4_000).is_err());
    assert!(Modulator::new(&[0; 127], 48_000).is_ok());
}

#[test]
fn waveform_properties() {
    for rate in [16_000u32, 44_100, 48_000] {
        let m = Modulator::new(&[0x42; 56], rate).unwrap();
        let n = m.total_samples();
        let ms = n as u64 * 1000 / rate as u64;
        assert!((ms as i64 - frame_duration_ms(56) as i64).abs() <= 1);
        let x: Vec<f32> = m.collect();
        assert_eq!(x.len(), n);
        let peak = x.iter().fold(0.0f32, |a, v| a.max(v.abs()));
        assert!(peak <= 0.9001 && peak > 0.6, "peak {peak}");
        // starts and ends in silence (no clicks)
        assert!(x[0].abs() < 1e-3 && x[n - 1].abs() < 1e-6);
        // no DC
        let mean: f32 = x.iter().sum::<f32>() / n as f32;
        assert!(mean.abs() < 1e-3, "mean {mean}");
    }
    // the durations promised in the design document
    assert!(frame_duration_ms(56) <= 10_200, "12-char password: {} ms", frame_duration_ms(56));
    assert!(frame_duration_ms(105) <= 18_000, "64-char password: {} ms", frame_duration_ms(105));
}

#[test]
fn streaming_is_chunk_size_independent() {
    let mut rng = SimRng::new(3);
    let payload = rand_payload(&mut rng, 72);
    let ch = typical_room();
    let tx: Vec<f32> = Modulator::new(&payload, ch.tx_rate).unwrap().collect();
    let pcm = ch.apply(&tx, &mut rng);
    let mut results = Vec::new();
    for chunk in [1usize, 7, 160, 512, 4096, pcm.len()] {
        let mut rx = Receiver::new();
        let mut got = None;
        let mut at = 0;
        for (i, c) in pcm.chunks(chunk).enumerate() {
            if let Some(f) = rx.push(c) {
                got = Some(f);
                at = i * chunk;
            }
        }
        let f = got.expect("frame decoded");
        assert_eq!(f.as_bytes(), &payload[..]);
        results.push((at / 4096, rx.last_frame_info().unwrap().corrected));
    }
    // identical decisions regardless of how the audio was sliced
    assert!(results.windows(2).all(|w| w[0].1 == w[1].1), "{results:?}");
}

#[test]
fn status_reports_progress() {
    let mut rng = SimRng::new(4);
    let payload = rand_payload(&mut rng, 56);
    let mut pcm = vec![0i16; 8000];
    pcm.extend(modulate_i16(&payload, 16_000).unwrap());
    pcm.extend(std::iter::repeat_n(0, 4000));
    let mut rx = Receiver::new();
    rx.set_allowed_lengths(&[56, 72, 88, 105]);
    let mut seen = Vec::new();
    let mut last_progress = 0.0;
    let mut done = false;
    for c in pcm.chunks(160) {
        let got = rx.push(c).is_some();
        let st = rx.status();
        if seen.last() != Some(&st.phase) {
            seen.push(st.phase);
        }
        if st.phase == RxPhase::Receiving {
            assert!(st.progress >= last_progress && st.progress <= 1.0);
            last_progress = st.progress;
            assert!(st.quality > 90 && st.snr_db > 20.0, "{st:?}");
            assert!(st.level_dbfs > -20.0 && st.level_dbfs < 0.0, "{st:?}");
        }
        done |= got;
    }
    assert!(done);
    assert!(last_progress > 0.95);
    assert_eq!(seen, [RxPhase::Searching, RxPhase::Header, RxPhase::Receiving, RxPhase::Searching]);
    let st = rx.status();
    assert!(st.level_dbfs < -40.0 && !st.clipping, "{st:?}");
    assert_eq!(st.quality, 100);
}

#[test]
fn clipping_flag_and_reset() {
    let mut rx = Receiver::new();
    rx.push(&[32767i16; 2000]);
    assert!(rx.status().clipping);
    rx.reset();
    assert!(!rx.status().clipping);
    assert_eq!(rx.samples_seen(), 0);
}

#[test]
fn length_filter_rejects_other_lengths() {
    let mut rng = SimRng::new(5);
    let payload = rand_payload(&mut rng, 40);
    let mut pcm = vec![0i16; 4000];
    pcm.extend(modulate_i16(&payload, 16_000).unwrap());
    pcm.extend(std::iter::repeat_n(0, 1600));
    let mut rx = Receiver::new();
    rx.set_allowed_lengths(&[56, 72, 88, 105]);
    assert!(feed(&mut rx, &pcm, &mut rng).is_empty());
    assert_eq!(rx.status().frames_ok, 0);
    rx.set_allowed_lengths(&[]);
    assert_eq!(feed(&mut rx, &pcm, &mut rng).len(), 1);
}

#[test]
fn back_to_back_and_interrupted_frames() {
    let mut rng = SimRng::new(6);
    let a = rand_payload(&mut rng, 56);
    let b = rand_payload(&mut rng, 105);
    let wa = modulate_i16(&a, 16_000).unwrap();
    let wb = modulate_i16(&b, 16_000).unwrap();
    // 1. two frames directly after each other
    let mut pcm = vec![0i16; 3000];
    pcm.extend(&wa);
    pcm.extend(&wb);
    pcm.extend(std::iter::repeat_n(0, 1600));
    let mut rx = Receiver::new();
    let frames = feed(&mut rx, &pcm, &mut rng);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].as_bytes(), &a[..]);
    assert_eq!(frames[1].as_bytes(), &b[..]);
    // 2. playback aborted after 2 s, restarted immediately: the receiver
    //    must drop the stale frame and lock onto the new preamble
    let mut pcm = vec![0i16; 3000];
    pcm.extend(&wb[..32_000]);
    pcm.extend(&wb);
    pcm.extend(std::iter::repeat_n(0, 1600));
    let mut rx = Receiver::new();
    let frames = feed(&mut rx, &pcm, &mut rng);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].as_bytes(), &b[..]);
    let st = rx.status();
    assert_eq!((st.syncs, st.frames_ok, st.frames_failed), (2, 1, 1));
}

#[test]
fn replay_is_combined_with_failed_attempt() {
    // A channel where a single attempt often fails; replaying the same frame
    // must recover almost always thanks to attempt combining.
    let ch = Channel {
        reverb: Some(Reverb { rt60: 0.6, drr_db: -3.0, early: true }),
        noise: Some((NoiseKind::Pink, 3.0)),
        clock_ppm: 5000.0,
        level_dbfs: 6.0,
        ..typical_room()
    };
    let trials = 40;
    let (mut first, mut second, mut combined) = (0, 0, 0);
    let results: Vec<(bool, bool, bool)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..trials)
            .map(|t| {
                let ch = ch.clone();
                s.spawn(move || {
                    let mut rng = SimRng::new(9000 + t as u64);
                    let payload = rand_payload(&mut rng, 56);
                    let tx: Vec<f32> = Modulator::new(&payload, ch.tx_rate).unwrap().collect();
                    let mut rx = Receiver::new();
                    let f1 = feed(&mut rx, &ch.apply(&tx, &mut rng), &mut rng);
                    if f1.iter().any(|f| f.as_bytes() == &payload[..]) {
                        return (true, false, false);
                    }
                    let f2 = feed(&mut rx, &ch.apply(&tx, &mut rng), &mut rng);
                    let ok = f2.iter().any(|f| f.as_bytes() == &payload[..]);
                    (false, ok, ok && rx.last_frame_info().unwrap().combined)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (a, b, c) in results {
        first += a as usize;
        second += b as usize;
        combined += c as usize;
    }
    println!("first attempt {first}/{trials}, after replay {}/{trials} ({combined} by combining)", first + second);
    assert!(first < trials, "channel too easy for this test");
    assert!(first + second >= trials - 1);
    assert!(combined >= 1);
}

#[test]
fn no_false_frames_on_noise() {
    let fs = 16_000.0;
    let kinds = [NoiseKind::White, NoiseKind::Pink, NoiseKind::Speech, NoiseKind::Babble, NoiseKind::Music];
    std::thread::scope(|s| {
        for (i, kind) in kinds.into_iter().enumerate() {
            s.spawn(move || {
                let mut rng = SimRng::new(100 + i as u64);
                let x = make_noise(&mut rng, kind, 180 * 16_000, fs);
                let pcm: Vec<i16> = x.iter().map(|v| (v * 3000.0).clamp(-32768.0, 32767.0) as i16).collect();
                let mut rx = Receiver::new();
                let frames = feed(&mut rx, &pcm, &mut rng);
                let st = rx.status();
                assert!(frames.is_empty(), "{kind:?}: frame from noise");
                assert!(st.syncs <= 1, "{kind:?}: {} false syncs in 3 minutes", st.syncs);
                assert!(st.detections <= 5, "{kind:?}: {} false detections in 3 minutes", st.detections);
            });
        }
    });
}

/// The robustness matrix: every scenario of `sonic::sim::scenarios()` must
/// reach its required success rate, and no scenario may ever deliver a wrong
/// frame. `SONIC_TRIALS` overrides the number of transmissions per scenario.
#[test]
fn robustness_matrix() {
    let trials: usize = std::env::var("SONIC_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(24);
    let list = scenarios();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new(vec![(0usize, 0usize); list.len()]);
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4) {
            s.spawn(|| loop {
                let job = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (si, t) = (job / trials, job % trials);
                if si >= list.len() {
                    break;
                }
                let sc = &list[si];
                let mut rng = SimRng::new((si as u64 + 1) * 1_000_003 + t as u64);
                let r = run_trial(&sc.channel, sc.len, &mut rng);
                let mut res = results.lock().unwrap();
                res[si].0 += r.ok as usize;
                res[si].1 += r.wrong as usize;
            });
        }
    });
    let res = results.into_inner().unwrap();
    let mut failures = Vec::new();
    for (sc, (ok, wrong)) in list.iter().zip(res) {
        let pct = 100.0 * ok as f32 / trials as f32;
        println!("{:>3}/{trials} (need {:>3} %)  {}", ok, sc.min_ok, sc.name);
        if wrong > 0 {
            failures.push(format!("{}: {wrong} WRONG frames delivered", sc.name));
        }
        if pct + 1e-3 < sc.min_ok as f32 {
            failures.push(format!("{}: {ok}/{trials} = {pct:.0} % < {} %", sc.name, sc.min_ok));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

fn mix(dst: &mut Vec<i16>, src: &[i16], at: usize, gain: f32) {
    if dst.len() < at + src.len() {
        dst.resize(at + src.len(), 0);
    }
    for (d, s) in dst[at..].iter_mut().zip(src) {
        *d = (*d as f32 + gain * *s as f32).clamp(-32768.0, 32767.0) as i16;
    }
}

#[test]
fn spurious_preamble_does_not_kill_a_frame() {
    use sonic::chime::{LEAD_LEN, PREAMBLE_SYMS, SYM_LEN};
    let mut rng = SimRng::new(21);
    let a = rand_payload(&mut rng, 105);
    let other = rand_payload(&mut rng, 56);
    let wa = modulate_i16(&a, 16_000).unwrap();
    let wo = modulate_i16(&other, 16_000).unwrap();
    // only the preamble of another transmission, dropped into the middle of frame A
    let bare_preamble = &wo[LEAD_LEN..LEAD_LEN + PREAMBLE_SYMS * SYM_LEN];
    let mut pcm = vec![0i16; 4000];
    mix(&mut pcm, &wa, 4000, 0.3);
    mix(&mut pcm, bare_preamble, 4000 + 48_000 + 333, 0.3);
    pcm.extend(std::iter::repeat_n(0, 3000));
    let mut rx = Receiver::new();
    let frames = feed(&mut rx, &pcm, &mut rng);
    let st = rx.status();
    assert_eq!(frames.len(), 1, "{st:?}");
    assert_eq!(frames[0].as_bytes(), &a[..]);
    assert_eq!(st.detections, 2, "the injected preamble should be noticed: {st:?}");
    assert_eq!((st.syncs, st.frames_ok, st.frames_failed), (1, 1, 0), "{st:?}");
}

#[test]
fn louder_new_frame_takes_over() {
    let mut rng = SimRng::new(22);
    let a = rand_payload(&mut rng, 105);
    let b = rand_payload(&mut rng, 56);
    let wa = modulate_i16(&a, 16_000).unwrap();
    let wb = modulate_i16(&b, 16_000).unwrap();
    // B starts 3 s into A and is 14 dB louder (e.g. a second phone right at the microphone)
    let mut pcm = vec![0i16; 4000];
    mix(&mut pcm, &wa, 4000, 0.1);
    mix(&mut pcm, &wb, 4000 + 48_000 + 77, 0.5);
    pcm.extend(std::iter::repeat_n(0, 3000));
    let mut rx = Receiver::new();
    let frames = feed(&mut rx, &pcm, &mut rng);
    let st = rx.status();
    assert_eq!(frames.len(), 1, "{st:?}");
    assert_eq!(frames[0].as_bytes(), &b[..]);
    assert_eq!((st.syncs, st.frames_ok, st.frames_failed), (2, 1, 1), "{st:?}");
}
