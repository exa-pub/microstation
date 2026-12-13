//! The modem through a model of the Waveshare ESP32-S3-ePaper-1.54's capture chain: a phone
//! at 48 kHz, its loudspeaker, a room, the codec's ADC at 24 kHz (clipping at full scale), the
//! board's 24 -> 16 kHz decimator (`audiokit::resample`, as in
//! `firmware/src/board/epaper_1in54_v2/audio.rs`), and the samples the board can lose when
//! the core that drains its DMA ring is held up.
//!
//! Run with `cargo test --release --features sim --test waveshare_chain`.
use audiokit::resample::Resampler;
use sonic::chime::{Modulator, Receiver};
use sonic::sim::*;

const FS: u32 = 24_000;

struct Chain {
    /// Peak of the sound at the ADC relative to full scale, dB (above 0: clipped).
    level_db: f32,
    /// Samples (16 kHz) the board loses: at this fraction of the frame, this many ms.
    loss: Option<(f32, f32)>,
    /// The same span zeroed instead of lost (the time base kept).
    zeroed: Option<(f32, f32)>,
}

/// What the receiver gets from the board for `tx` (the phone's 48 kHz waveform).
fn capture(c: &Chain, tx: &[f32], rng: &mut SimRng) -> Vec<i16> {
    let fs = FS as f32;
    // the phone: a little saturation, its clock 300 ppm off, its loudspeaker
    let mut x: Vec<f32> = tx.iter().map(|v| (v * 1.0).tanh() / 1f32.tanh()).collect();
    x = resample(&x, FS as f64 / 48_000.0 / (1.0 + 300e-6));
    speaker_filter(&mut x, fs as f64);
    // a room at a short distance
    let h = reverb_ir(rng, fs, Reverb { rt60: 0.3, drr_db: 8.0, early: true });
    x.extend(std::iter::repeat_n(0.0, (0.15 * fs) as usize));
    x = convolve(&x, &h);
    let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs())).max(1e-9);
    let p_sig: f32 = x.iter().map(|v| (v / peak) * (v / peak)).sum::<f32>() / x.len() as f32;
    let lead = (rng.range(0.3, 0.8) * fs) as usize;
    let n_sig = x.len();
    let mut y = vec![0.0f32; lead + n_sig + (0.4 * fs) as usize];
    for (o, v) in y[lead..].iter_mut().zip(&x) {
        *o = v / peak;
    }
    // the room's noise 30 dB under the signal
    let noise = make_noise(rng, NoiseKind::Pink, y.len(), fs);
    let g = (p_sig / 1000.0).sqrt();
    for (v, n) in y.iter_mut().zip(noise) {
        *v += g * n;
    }
    // the ADC: gain, clipping, 16 bits
    let g = 10f32.powf(c.level_db / 20.0);
    let adc: Vec<i16> = y
        .iter()
        .map(|v| (v * g * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
        .collect();
    // the board's decimator
    let mut dec = Resampler::new(FS, 16_000).unwrap();
    let mut out = vec![0i16; adc.len() * 2 / 3 + 8];
    let (mut at, mut n) = (0, 0);
    while at < adc.len() {
        let (c, p) = dec.process(&adc[at..(at + 256).min(adc.len())], &mut out[n..]);
        at += c;
        n += p;
        if c == 0 && p == 0 {
            break;
        }
    }
    out.truncate(n);
    // what a held-up core does to it
    let lead16 = lead * 2 / 3;
    let sig16 = n_sig * 2 / 3;
    if let Some((frac, ms)) = c.loss {
        let at = lead16 + (frac * sig16 as f32) as usize;
        let len = (ms * 16.0) as usize;
        out.drain(at..(at + len).min(out.len()));
    }
    if let Some((frac, ms)) = c.zeroed {
        let at = lead16 + (frac * sig16 as f32) as usize;
        let len = (ms * 16.0) as usize;
        let end = (at + len).min(out.len());
        out[at..end].fill(0);
    }
    out
}

/// Successes of `trials` transmissions of a 56-byte frame (a password of up to 15 bytes).
fn rate(c: &Chain, trials: usize, seed: u64) -> usize {
    (0..trials)
        .filter(|&t| {
            let mut rng = SimRng::new(seed * 7919 + t as u64);
            let mut payload = vec![0u8; 56];
            rng.bytes(&mut payload);
            let tx: Vec<f32> = Modulator::new(&payload, 48_000).unwrap().collect();
            let pcm = capture(c, &tx, &mut rng);
            let mut rx = Receiver::new();
            feed(&mut rx, &pcm, &mut rng).iter().any(|f| f.as_bytes() == &payload[..])
        })
        .count()
}

const CLEAN: Chain = Chain { level_db: -12.0, loss: None, zeroed: None };

#[test]
fn decimated_chain_decodes_from_quiet_to_clipped() {
    // from a phone across the room to one at full volume against the microphone: the
    // decimator's passband (7 kHz) holds the modem's band; clipping at the ADC costs little
    for level_db in [-60.0, -40.0, -12.0, 0.0, 6.0, 12.0] {
        let c = Chain { level_db, ..CLEAN };
        assert_eq!(rate(&c, 8, 1), 8, "{level_db} dB");
    }
}

#[test]
fn lost_samples_break_the_frame_where_zeros_do_not() {
    // 150 ms the board's microphone queue could not hold, in the middle of the frame: the
    // symbols after it are out of step and the frame fails; the same span as silence costs
    // three symbols, which the code corrects
    let lost = Chain { loss: Some((0.5, 150.0)), ..CLEAN };
    assert_eq!(rate(&lost, 6, 2), 0);
    let zeroed = Chain { zeroed: Some((0.5, 150.0)), ..CLEAN };
    assert_eq!(rate(&zeroed, 6, 2), 6);
}
