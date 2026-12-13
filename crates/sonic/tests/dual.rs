//! Both modems into the station's receiver (both receivers on the same samples), and the
//! classic modem's waveform against the firmware before the chime.
use sonic::modem::{Modem, Receiver};
use sonic::sim::*;
use sonic::{crypto, url, DeviceSession, RxPhase, DEFAULT_BASE_URL};

const MODEMS: [Modem; 2] = [Modem::Chime, Modem::Classic];

fn rand_payload(rng: &mut SimRng, len: usize) -> Vec<u8> {
    let mut p = vec![0u8; len];
    rng.bytes(&mut p);
    p
}

fn fnv(x: &[i16]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in x {
        for b in v.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

#[test]
fn classic_sound_is_the_old_firmwares() {
    // A link of the firmware before the chime (no version) and what the page then plays: the
    // frame and the waveform at three rates must be bit-identical to those of commit d82e211,
    // the classic modem's last (hashes computed there).
    let old = "https://wifi.microstation.ai/#E75P6uryBMf9M1j8nAByGIHRdCeBKCJ-xnTzf3_pe20HomeNet";
    let invite = url::parse(old).unwrap();
    assert_eq!(invite.modems(), [Modem::Classic]);
    let frame = sonic::encode_for_url(old, b"password123", [9; 32]).unwrap();
    assert_eq!(frame.len(), 56);
    assert_eq!(frame[..8], [0x57, 0xdb, 0x4b, 0x35, 0x9f, 0x23, 0xae, 0x5e]);
    for (rate, n, hash) in [
        (16_000, 93_760, 0x32e5_6b2f_c4a5_9a0a_u64),
        (44_100, 258_426, 0xdf80_9d43_7b0f_1d0e),
        (48_000, 281_280, 0x45ca_b55f_93fa_7472),
    ] {
        let pcm = Modem::Classic.modulate_i16(&frame, rate).unwrap();
        assert_eq!((pcm.len(), fnv(&pcm)), (n, hash), "{rate} Hz");
    }
    let p: Vec<u8> = (0..105u32).map(|i| (i * 37 + 11) as u8).collect();
    let pcm = Modem::Classic.modulate_i16(&p, 48_000).unwrap();
    assert_eq!((pcm.len(), fnv(&pcm)), (492_960, 0x93de_46ed_e8a0_c278));
    // (the station of this crate: both, the chime first)
    let new = DeviceSession::from_secret_bytes([7; 32], b"HomeNet").unwrap().url(DEFAULT_BASE_URL);
    assert_eq!(new, old.replace("/#", "/?v=2#"));
    assert_eq!(url::parse(&new).unwrap().modems(), [Modem::Chime, Modem::Classic]);
}

#[test]
fn both_modems_through_the_dual_receiver() {
    let mut rng = SimRng::new(21);
    for modem in MODEMS {
        for len in [1usize, 2, 17, 56, 72, 88, 105, 127] {
            let payload = rand_payload(&mut rng, len);
            let mut pcm = vec![0i16; 2000 + rng.below(3000)];
            pcm.extend(modem.modulate_i16(&payload, 16_000).unwrap());
            pcm.extend(std::iter::repeat_n(0, 1600));
            let mut rx = Receiver::new();
            let frames = feed(&mut rx, &pcm, &mut rng);
            assert_eq!(frames.len(), 1, "{modem:?} len {len}");
            assert_eq!(frames[0].as_bytes(), &payload[..], "{modem:?} len {len}");
            let info = rx.last_frame_info().unwrap();
            assert_eq!((info.modem, info.corrected, info.combined), (modem, 0, false), "{modem:?} len {len}");
            let st = rx.status();
            assert_eq!((st.frames_ok, st.frames_failed), (1, 0), "{modem:?} len {len}: {st:?}");
        }
    }
}

#[test]
fn frames_of_each_type_back_to_back() {
    let mut rng = SimRng::new(22);
    for (first, second) in [(Modem::Chime, Modem::Classic), (Modem::Classic, Modem::Chime)] {
        for gap in [0usize, 4000] {
            let (a, b) = (rand_payload(&mut rng, 56), rand_payload(&mut rng, 72));
            let mut pcm = vec![0i16; 3000];
            pcm.extend(first.modulate_i16(&a, 16_000).unwrap());
            pcm.extend(std::iter::repeat_n(0, gap));
            pcm.extend(second.modulate_i16(&b, 16_000).unwrap());
            pcm.extend(std::iter::repeat_n(0, 1600));
            let mut rx = Receiver::new();
            let mut got = Vec::new();
            for c in pcm.chunks(160 + rng.below(400)) {
                if let Some(f) = rx.push(c) {
                    got.push((f.as_bytes().to_vec(), rx.last_frame_info().unwrap().modem));
                }
            }
            assert_eq!(got, [(a.clone(), first), (b.clone(), second)], "{first:?} then {second:?}, gap {gap}");
        }
    }
    // the same, in one chunk: the second frame comes with the next push
    let (a, b) = (rand_payload(&mut rng, 56), rand_payload(&mut rng, 56));
    let mut pcm = Modem::Chime.modulate_i16(&a, 16_000).unwrap();
    pcm.extend(Modem::Classic.modulate_i16(&b, 16_000).unwrap());
    let mut rx = Receiver::new();
    assert_eq!(rx.push(&pcm).as_deref(), Some(&a[..]));
    assert_eq!(rx.push(&[]).as_deref(), Some(&b[..]));
    assert_eq!(rx.push(&[0; 160]), None);
}

#[test]
fn status_shows_the_receiver_that_locked_on() {
    let mut rng = SimRng::new(23);
    for modem in MODEMS {
        let payload = rand_payload(&mut rng, 56);
        let mut pcm = vec![0i16; 8000];
        pcm.extend(modem.modulate_i16(&payload, 16_000).unwrap());
        pcm.extend(std::iter::repeat_n(0, 4000));
        let mut rx = Receiver::new();
        rx.set_allowed_lengths(&crypto::FRAME_LENS);
        let (mut last, mut steps, mut done) = (0.0f32, 0, false);
        let mut phases = Vec::new();
        for c in pcm.chunks(160) {
            done |= rx.push(c).is_some();
            let st = rx.status();
            if phases.last() != Some(&st.phase) {
                phases.push(st.phase);
            }
            if st.phase == RxPhase::Receiving {
                assert!(st.progress >= last, "{modem:?}: progress went back from {last} to {}", st.progress);
                steps += (st.progress > last) as usize;
                last = st.progress;
            }
        }
        assert!(done, "{modem:?}");
        assert_eq!(phases, [RxPhase::Searching, RxPhase::Header, RxPhase::Receiving, RxPhase::Searching], "{modem:?}");
        // the progress of the frame in the air, symbol by symbol (56 bytes: 150 or 112 symbols)
        assert!(steps > 100 && last > 0.95, "{modem:?}: {steps} steps up to {last}");
        let st = rx.status();
        assert_eq!((st.syncs, st.frames_ok), (1, 1), "{modem:?}: {st:?}");
        assert!(st.quality > 80 && st.snr_db > 20.0, "{modem:?}: the decoded frame's quality: {st:?}");
    }
}

#[test]
fn password_by_either_sound_in_a_room() {
    let mut rng = SimRng::new(24);
    for (i, modem) in MODEMS.into_iter().enumerate() {
        let mut device = DeviceSession::from_secret_bytes([0x30 + i as u8; 32], b"Home Net").unwrap();
        let url = device.url(DEFAULT_BASE_URL);
        let mut eph = [0u8; 32];
        rng.bytes(&mut eph);
        let frame = sonic::encode_for_url(&url, b"correct horse", eph).unwrap();
        let ch = typical_room();
        let tx: Vec<f32> = modem.modulator(&frame, ch.tx_rate).unwrap().collect();
        let pcm = ch.apply(&tx, &mut rng);
        let mut got = None;
        for c in pcm.chunks(256) {
            got = got.or(device.push(c));
        }
        assert_eq!(got.expect("received").as_bytes(), b"correct horse", "{modem:?}");
        assert_eq!(device.receiver().last_frame_info().unwrap().modem, modem);
        assert_eq!(device.auth_failures(), 0);
    }
}

#[test]
fn no_false_frames_on_noise_from_either_receiver() {
    let fs = 16_000.0;
    let kinds = [NoiseKind::White, NoiseKind::Pink, NoiseKind::Speech, NoiseKind::Babble, NoiseKind::Music];
    std::thread::scope(|s| {
        for (i, kind) in kinds.into_iter().enumerate() {
            s.spawn(move || {
                let mut rng = SimRng::new(200 + i as u64);
                let x = make_noise(&mut rng, kind, 120 * 16_000, fs);
                let pcm: Vec<i16> = x.iter().map(|v| (v * 3000.0).clamp(-32768.0, 32767.0) as i16).collect();
                let mut rx = Receiver::new();
                rx.set_allowed_lengths(&crypto::FRAME_LENS);
                let frames = feed(&mut rx, &pcm, &mut rng);
                let st = rx.status();
                assert!(frames.is_empty(), "{kind:?}: frame from noise");
                assert!(st.syncs <= 2, "{kind:?}: {} false syncs in 2 minutes", st.syncs);
            });
        }
    });
}
