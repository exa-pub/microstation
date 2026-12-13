//! Garbage in: nothing may panic, overflow (tests run with overflow checks) or misbehave on
//! hostile audio or on corrupt weight containers.

mod common;

use common::Rng;
use wakeword::{models, Config, Detector, Frontend, GateConfig, Model, ModelError, N_MEL};

#[test]
fn extreme_audio_does_not_break_the_front_end() {
    let mut rng = Rng(1);
    let patterns: Vec<Vec<i16>> = vec![
        vec![i16::MAX; 20_000],
        vec![i16::MIN; 20_000],
        (0..20_000)
            .map(|i| if i % 2 == 0 { i16::MAX } else { i16::MIN })
            .collect(),
        (0..20_000)
            .map(|i| {
                if (i / 256) % 2 == 0 {
                    i16::MAX
                } else {
                    i16::MIN
                }
            })
            .collect(),
        (0..20_000)
            .map(|i| {
                if (i / 5000) % 2 == 0 {
                    i16::MIN
                } else {
                    i16::MAX
                }
            })
            .collect(),
        (0..20_000).map(|_| rng.i16()).collect(),
        (0..20_000)
            .map(|i| ((i as f64 * 0.7).sin() * 32767.0) as i16)
            .collect(),
        vec![0; 20_000],
        vec![1; 20_000],
        (0..20_000).map(|i| (i % 3) as i16 - 1).collect(),
    ];
    for (n, p) in patterns.iter().enumerate() {
        let mut fe = Frontend::new();
        let mut feat = [0i8; N_MEL];
        let mut rest = &p[..];
        let mut frames = 0;
        while !rest.is_empty() {
            let (used, info) = fe.push(rest, &mut feat);
            assert!(used > 0);
            rest = &rest[used..];
            if let Some(info) = info {
                frames += 1;
                assert!(feat.iter().all(|&v| v >= -127), "pattern {n}");
                assert!(
                    (0..64 * 256).contains(&info.level_q8),
                    "pattern {n}: level {}",
                    info.level_q8
                );
            }
        }
        assert_eq!(frames, 20_000 / 320);
    }
}

#[test]
fn random_audio_and_random_chunking_never_panic() {
    let mut rng = Rng(99);
    for model in [models::HEY_GROK_S, models::HEY_GROK_M, models::HEY_GROK_L] {
        let model = Model::parse(model).unwrap();
        for round in 0..6 {
            let cfg = Config {
                threshold: Some(1 + rng.below(255) as u8),
                refractory_ms: rng.below(3000) as u16,
                batch_steps: rng.below(6) as u8,
                gate: GateConfig {
                    enabled: round % 2 == 0,
                    open_feat: rng.below(256) as u8 as i8,
                    min_channels: rng.below(40) as u8,
                    hang_frames: rng.below(200) as u16,
                },
                ..Config::default()
            };
            let mut det = Detector::with_model(model, cfg);
            let mut total = 0u64;
            for _ in 0..400 {
                let n = rng.below(3000) as usize;
                let mode = rng.below(5);
                let buf: Vec<i16> = (0..n)
                    .map(|i| match mode {
                        0 => rng.i16(),
                        1 => rng.gauss(50.0),
                        2 => i16::MAX,
                        3 => ((i * 37) % 65_536) as u16 as i16,
                        _ => 0,
                    })
                    .collect();
                if let Some(d) = det.push(&buf) {
                    assert!(d.score >= d.threshold);
                    assert!(d.position <= total + n as u64 && d.position + 20 * 320 > total);
                }
                total += n as u64;
                if rng.below(50) == 0 {
                    det.reset();
                    total = 0;
                }
            }
            det.push(&[]);
        }
    }
}

#[test]
fn corrupt_models_are_rejected_not_executed() {
    let good = models::DEFAULT;
    assert!(Model::parse(good).is_ok());
    assert_eq!(Model::parse(&[]).unwrap_err(), ModelError::BadMagic);
    assert_eq!(
        Model::parse(b"WWM2abcdefghijklmnopqrstuvwxyz0123456789ABCDEF").unwrap_err(),
        ModelError::BadMagic
    );
    // Every truncation fails.
    for cut in [
        0usize,
        3,
        4,
        39,
        40,
        41,
        100,
        good.len() / 2,
        good.len() - 1,
    ] {
        let part: &'static [u8] = Box::leak(good[..cut].to_vec().into_boxed_slice());
        assert!(Model::parse(part).is_err(), "truncated to {cut}");
    }
    // A flipped payload byte is caught by the checksum; flipped header bytes either fail
    // validation or leave a model that still runs within its bounds.
    let mut rng = Rng(5);
    for _ in 0..300 {
        let mut v = good.to_vec();
        let i = rng.below(v.len() as u64) as usize;
        v[i] ^= 1 << rng.below(8);
        let leaked: &'static [u8] = Box::leak(v.into_boxed_slice());
        match Model::parse(leaked) {
            Err(_) => {}
            Ok(m) => {
                assert!(i < 40, "payload corruption at {i} was accepted");
                let mut det = Detector::with_model(m, Config::default());
                let buf: Vec<i16> = (0..8000).map(|_| rng.gauss(2000.0)).collect();
                det.push(&buf);
            }
        }
    }
    // Random bytes with a valid magic.
    for _ in 0..300 {
        let n = 40 + rng.below(4000) as usize;
        let mut v: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        v[..4].copy_from_slice(b"WWM1");
        v[4] = 1;
        let leaked: &'static [u8] = Box::leak(v.into_boxed_slice());
        assert!(Model::parse(leaked).is_err());
    }
}
