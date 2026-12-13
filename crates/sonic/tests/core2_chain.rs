//! The modem through a model of the M5Stack Core2's capture chain: a phone at 48 kHz (its
//! saturation, a 300 ppm clock offset, its loudspeaker with a 500 Hz low cut), a room at a
//! short distance, and the board's PDM microphone at its native 16 kHz: the microphone's own
//! noise, its DC offset (about −2000), clipping, and the board's integer DC blocker
//! (`firmware/src/board/core2_v13/audio.rs`, `MicCapture::read`).
//!
//! Run with `cargo test --release --features sim --test core2_chain`.
use sonic::chime::{Modulator, Receiver};
use sonic::sim::*;

const FS: f32 = 16_000.0;

/// What the receiver gets from the Core2 for `tx` (the phone's 48 kHz waveform) whose peak
/// reaches `level_db` re full scale at the microphone.
fn capture(level_db: f32, tx: &[f32], rng: &mut SimRng) -> Vec<i16> {
    let mut x: Vec<f32> = tx.iter().map(|v| v.tanh() / 1f32.tanh()).collect();
    x = resample(&x, FS as f64 / 48_000.0 / (1.0 + 300e-6));
    speaker_filter_cut(&mut x, FS as f64, 500.0);
    let h = reverb_ir(rng, FS, Reverb { rt60: 0.3, drr_db: 8.0, early: true });
    x.extend(std::iter::repeat_n(0.0, (0.15 * FS) as usize));
    x = convolve(&x, &h);
    let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs())).max(1e-9);
    let lead = (rng.range(0.3, 0.8) * FS) as usize;
    let mut y = vec![0.0f32; lead + x.len() + (0.4 * FS) as usize];
    let g = 10f32.powf(level_db / 20.0) / peak;
    for (o, v) in y[lead..].iter_mut().zip(&x) {
        *o = v * g;
    }
    // the room's noise 30 dB under the signal, the microphone's own noise at -75 dBFS
    let p_sig: f32 = y.iter().map(|v| v * v).sum::<f32>() / x.len() as f32;
    let room = make_noise(rng, NoiseKind::Pink, y.len(), FS);
    let mic = make_noise(rng, NoiseKind::White, y.len(), FS);
    let (gr, gm) = ((p_sig / 1000.0).sqrt(), 10f32.powf(-75.0 / 20.0));
    // the PDM converter: DC offset, clipping, 16 bits; then the board's DC blocker
    let (mut x1, mut y1) = (0i32, 0i32);
    y.iter()
        .zip(room.iter().zip(&mic))
        .map(|(v, (r, m))| {
            let s = ((v + gr * r + gm * m) * 32767.0 - 2000.0).round().clamp(-32768.0, 32767.0) as i32;
            let o = y1 - (y1 >> 8) + ((s - x1) << 8);
            x1 = s;
            y1 = o;
            (o >> 8).clamp(i16::MIN as i32, i16::MAX as i32) as i16
        })
        .collect()
}

/// Successes of `trials` transmissions of a 56-byte frame (a password of up to 15 bytes).
fn rate(level_db: f32, trials: usize, seed: u64) -> usize {
    (0..trials)
        .filter(|&t| {
            let mut rng = SimRng::new(seed * 7919 + t as u64);
            let mut payload = vec![0u8; 56];
            rng.bytes(&mut payload);
            let tx: Vec<f32> = Modulator::new(&payload, 48_000).unwrap().collect();
            let pcm = capture(level_db, &tx, &mut rng);
            let mut rx = Receiver::new();
            feed(&mut rx, &pcm, &mut rng).iter().any(|f| f.as_bytes() == &payload[..])
        })
        .count()
}

#[test]
fn core2_chain_decodes_from_quiet_to_clipped() {
    // from a phone across the room (the microphone's noise 15 dB under the sound's peak) to
    // one held against the microphone (clipped by 6 dB)
    for level_db in [-60.0, -40.0, -12.0, 0.0, 6.0] {
        assert_eq!(rate(level_db, 8, 1), 8, "{level_db} dB");
    }
}
