//! Test signals and what the comparisons of sound need (shared by the chat and the wake tests).

use audiokit::filter::DcBlocker;
use audiokit::resample::Resampler;

/// Speech-like test signal: a pulse train through three formant resonators with a syllable
/// envelope. Deterministic. (The signal `crates/convo`'s own tests use.)
pub fn speech_like(rate: u32, ms: u32, seed: u64) -> Vec<i16> {
    let n = (rate as u64 * ms as u64 / 1000) as usize;
    let mut rng = seed | 1;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut out = Vec::with_capacity(n);
    let formants = [(700.0f64, 80.0f64), (1220.0, 90.0), (2600.0, 120.0)];
    let mut state = [[0.0f64; 2]; 3];
    let mut phase = 0.0f64;
    let dt = 1.0 / rate as f64;
    for i in 0..n {
        let t = i as f64 * dt;
        let pitch = 120.0 + 25.0 * (t * 2.1).sin() + 10.0 * (t * 5.3).sin();
        phase += pitch * dt;
        let mut excitation = 0.0;
        if phase >= 1.0 {
            phase -= 1.0;
            excitation = 1.0;
        }
        excitation += ((next() >> 40) as f64 / (1u64 << 24) as f64 - 0.5) * 0.02;
        let envelope = (0.55 + 0.45 * (t * 4.0 * std::f64::consts::TAU).sin()).max(0.0);
        let mut sample = 0.0;
        for (k, (freq, bw)) in formants.iter().enumerate() {
            let r = (-std::f64::consts::PI * bw * dt).exp();
            let c = 2.0 * r * (std::f64::consts::TAU * freq * dt).cos();
            let y = excitation + c * state[k][0] - r * r * state[k][1];
            state[k][1] = state[k][0];
            state[k][0] = y;
            sample += y / (k + 1) as f64;
        }
        out.push((sample * envelope * 5000.0).clamp(-30000.0, 30000.0) as i16);
    }
    let fade = (rate / 100) as usize;
    for i in 0..fade.min(n / 2) {
        let g = i as f64 / fade as f64;
        out[i] = (out[i] as f64 * g) as i16;
        out[n - 1 - i] = (out[n - 1 - i] as f64 * g) as i16;
    }
    out
}

/// A clip for the microphone: silence, then speech.
pub fn utterance(rate: u32, lead_ms: u32, speech_ms: u32, seed: u64) -> Vec<i16> {
    let mut clip = vec![0i16; (rate * lead_ms / 1000) as usize];
    clip.extend(speech_like(rate, speech_ms, seed));
    clip
}

pub fn bytes_to_samples(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

pub fn resample(samples: &[i16], from: u32, to: u32) -> Vec<i16> {
    if from == to {
        return samples.to_vec();
    }
    let mut rs = Resampler::new(from, to).expect("ratio");
    let mut out = vec![0i16; rs.max_output(samples.len()) + 64];
    let n = rs.process(samples, &mut out).1;
    out.truncate(n);
    out
}

/// Normalised cross-correlation of `a` with `b` at the best lag within `max_lag` samples
/// (`a[i]` against `b[i + lag]`).
pub fn correlation(a: &[i16], b: &[i16], max_lag: usize) -> (f64, isize) {
    let mut best = (f64::MIN, 0isize);
    for lag in -(max_lag as isize)..=(max_lag as isize) {
        let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
        for (i, &x) in a.iter().enumerate() {
            let j = i as isize + lag;
            if j < 0 || j as usize >= b.len() {
                continue;
            }
            let (x, y) = (x as f64, b[j as usize] as f64);
            ab += x * y;
            aa += x * x;
            bb += y * y;
        }
        let c = if aa > 0.0 && bb > 0.0 {
            ab / (aa.sqrt() * bb.sqrt())
        } else {
            0.0
        };
        if c > best.0 {
            best = (c, lag);
        }
    }
    best
}

/// How well `clip` is found in `heard` near sample `at` (give or take `slack` samples).
pub fn found_near(clip: &[i16], heard: &[i16], at: usize, slack: usize) -> f64 {
    let from = at.saturating_sub(slack).min(heard.len());
    let to = (at + clip.len() + slack).min(heard.len());
    correlation(clip, &heard[from..to], 2 * slack).0
}

/// What the recogniser must have been sent for what the microphone delivered: the samples
/// through the front end's high-pass, sample for sample.
pub fn high_passed(heard: &[i16]) -> Vec<i16> {
    let mut out = heard.to_vec();
    DcBlocker::new(16_000, 80).process(&mut out);
    out
}

/// What the microphone delivered when `clip` was in the air and then nothing (the mock's
/// noise is off): the clip, then silence.
pub fn clip_then_silence(clip: &[i16], samples: usize) -> Vec<i16> {
    let mut heard = clip.to_vec();
    heard.resize(samples.max(clip.len()), 0);
    heard.truncate(samples);
    heard
}
