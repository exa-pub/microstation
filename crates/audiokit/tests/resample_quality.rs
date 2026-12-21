//! Resampler quality figures: SNR (SINAD) and THD on sine waves, passband gain, alias / image
//! rejection, and a round trip on synthetic speech.
//!
//! `cargo test --test resample_quality -- --nocapture` prints the table quoted in the README.

use std::f64::consts::TAU;

use audiokit::resample::Resampler;
use audiokit::synth::speech;

const PAIRS: [(u32, u32); 8] = [
    (16_000, 24_000),
    (24_000, 16_000),
    (48_000, 16_000),
    (48_000, 24_000),
    (16_000, 48_000),
    (24_000, 48_000),
    (44_100, 16_000),
    (44_100, 24_000),
];

fn sine(rate: u32, hz: f64, amp: f64, n: usize) -> Vec<i16> {
    (0..n)
        .map(|i| (amp * (i as f64 * hz * TAU / f64::from(rate)).sin()).round() as i16)
        .collect()
}

fn resample(from: u32, to: u32, x: &[i16]) -> Vec<i16> {
    let mut r = Resampler::new(from, to).unwrap();
    let mut out = vec![0i16; r.max_output(x.len())];
    // Odd block sizes, as a driver would deliver them.
    let mut made = 0;
    for block in x.chunks(441) {
        let (used, n) = r.process(block, &mut out[made..]);
        assert_eq!(used, block.len());
        made += n;
    }
    out.truncate(made);
    out
}

/// Least-squares amplitude of a sinusoid of frequency `hz` in `y`.
fn tone_amplitude(y: &[f64], rate: u32, hz: f64) -> (f64, f64) {
    let w = hz * TAU / f64::from(rate);
    let (mut ss, mut cc, mut sc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, v) in y.iter().enumerate() {
        let (s, c) = (i as f64 * w).sin_cos();
        ss += s * s;
        cc += c * c;
        sc += s * c;
        ys += v * s;
        yc += v * c;
    }
    let det = ss * cc - sc * sc;
    ((ys * cc - yc * sc) / det, (yc * ss - ys * sc) / det)
}

/// Removes the sinusoid of frequency `hz` from `y`; returns its amplitude.
fn remove_tone(y: &mut [f64], rate: u32, hz: f64) -> f64 {
    let (a, b) = tone_amplitude(y, rate, hz);
    let w = hz * TAU / f64::from(rate);
    for (i, v) in y.iter_mut().enumerate() {
        let (s, c) = (i as f64 * w).sin_cos();
        *v -= a * s + b * c;
    }
    a.hypot(b)
}

fn power(y: &[f64]) -> f64 {
    y.iter().map(|v| v * v).sum::<f64>() / y.len() as f64
}

fn db(ratio: f64) -> f64 {
    10.0 * ratio.max(1e-30).log10()
}

struct Figures {
    gain_db: f64,
    sinad_db: f64,
    thd_db: f64,
}

/// A tone of `hz` at -6 dBFS through the resampler.
fn tone_figures(from: u32, to: u32, hz: f64) -> Figures {
    let amp = 16_384.0;
    let out = resample(from, to, &sine(from, hz, amp, from as usize));
    let mut y: Vec<f64> = out[400..].iter().map(|v| f64::from(*v)).collect();
    let a1 = remove_tone(&mut y, to, hz);
    let sinad_db = db((a1 * a1 / 2.0) / power(&y));
    // Harmonics that fall inside the output band.
    let mut harm = 0.0;
    for k in 2..=5 {
        let f = hz * f64::from(k);
        if f < f64::from(to) * 0.48 {
            let (a, b) = tone_amplitude(&y, to, f);
            harm += a * a + b * b;
        }
    }
    Figures {
        gain_db: db(a1 * a1 / (amp * amp)),
        sinad_db,
        thd_db: db(harm / (a1 * a1)),
    }
}

/// Output power, relative to the input tone, of a tone that must not get through: above the
/// output Nyquist frequency for a decimator (it would alias), or the image of a passband tone
/// for an interpolator.
fn rejection_db(from: u32, to: u32) -> (f64, f64) {
    let amp = 16_384.0;
    let mut worst = f64::NEG_INFINITY;
    let mut worst_hz = 0.0;
    if to < from {
        // Tones from the stopband edge of the design up to the input Nyquist frequency.
        let edge = match (from, to) {
            (24_000, 16_000) => 9000.0,
            (48_000, 16_000) => 9400.0,
            (48_000, 24_000) => 14_000.0,
            (44_100, 16_000) => 10_000.0,
            _ => 14_500.0,
        };
        let mut hz = edge;
        while hz < f64::from(from) * 0.499 {
            let out = resample(from, to, &sine(from, hz, amp, from as usize / 2));
            let y: Vec<f64> = out[400..].iter().map(|v| f64::from(*v)).collect();
            let d = db(power(&y) / (amp * amp / 2.0));
            if d > worst {
                worst = d;
                worst_hz = hz;
            }
            hz += 137.0;
        }
    } else {
        // Images of passband tones: a tone at f appears at from - f, from + f, ...
        for hz in [1000.0, 3000.0, 5000.0, 6500.0, 7000.0] {
            let out = resample(from, to, &sine(from, hz, amp, from as usize / 2));
            let mut y: Vec<f64> = out[400..].iter().map(|v| f64::from(*v)).collect();
            let a1 = remove_tone(&mut y, to, hz);
            let d = db(power(&y) / (a1 * a1 / 2.0));
            if d > worst {
                worst = d;
                worst_hz = hz;
            }
        }
    }
    (worst, worst_hz)
}

#[test]
fn sine_figures() {
    println!(
        "{:<14} {:>9} {:>10} {:>9} {:>12} {:>11} {:>22}",
        "ratio", "SNR 1k", "SNR 3k", "THD 1k", "gain @edge", "worst gain", "alias/image rejection"
    );
    for (from, to) in PAIRS {
        let edge = match (from, to) {
            (16_000, 24_000) | (24_000, 16_000) | (16_000, 48_000) => 7000.0,
            (48_000, 16_000) => 6600.0,
            (48_000, 24_000) | (24_000, 48_000) => 10_000.0,
            (44_100, 16_000) => 6000.0,
            _ => 9500.0,
        };
        let f1 = tone_figures(from, to, 1000.0);
        let f3 = tone_figures(from, to, 3000.0);
        let fe = tone_figures(from, to, edge);
        let mut worst_gain = 0.0f64;
        let mut hz = 50.0;
        while hz <= edge {
            let g = tone_figures(from, to, hz).gain_db;
            if g.abs() > worst_gain.abs() {
                worst_gain = g;
            }
            hz += 487.0;
        }
        let (rej, rej_hz) = rejection_db(from, to);
        println!(
            "{:<14} {:>6.1} dB {:>7.1} dB {:>6.1} dB {:>9.2} dB {:>8.2} dB {:>10.1} dB @ {:>5.0} Hz",
            format!("{from} -> {to}"),
            f1.sinad_db,
            f3.sinad_db,
            f1.thd_db,
            fe.gain_db,
            worst_gain,
            rej,
            rej_hz
        );
        assert!(
            f1.sinad_db > 70.0,
            "{from}->{to}: SNR at 1 kHz {:.1}",
            f1.sinad_db
        );
        assert!(
            f3.sinad_db > 64.0,
            "{from}->{to}: SNR at 3 kHz {:.1}",
            f3.sinad_db
        );
        assert!(f1.thd_db < -80.0, "{from}->{to}: THD {:.1}", f1.thd_db);
        assert!(
            worst_gain.abs() < 0.15 && fe.gain_db.abs() < 0.15,
            "{from}->{to}: passband gain {worst_gain:.2} / {:.2}",
            fe.gain_db
        );
        assert!(
            rej < -55.0,
            "{from}->{to}: rejection {rej:.1} dB at {rej_hz} Hz"
        );
    }
}

/// Ideal band-limited value of `x` at fractional position `t` (windowed sinc, +-64 samples).
fn sinc_at(x: &[i16], t: f64) -> f64 {
    let centre = t.floor() as i64;
    let mut acc = 0.0;
    for n in centre - 64..=centre + 64 {
        if n < 0 || n as usize >= x.len() {
            continue;
        }
        let d = t - n as f64;
        let s = if d.abs() < 1e-12 {
            1.0
        } else {
            (std::f64::consts::PI * d).sin() / (std::f64::consts::PI * d)
        };
        let w = 0.5 + 0.5 * (std::f64::consts::PI * d / 65.0).cos();
        acc += f64::from(x[n as usize]) * s * w;
    }
    acc
}

#[test]
fn speech_round_trip_16k_24k_16k() {
    // What a 16 kHz microphone signal goes through on its way to a 24 kHz call and what the
    // reply goes through on a 16 kHz speaker, back to back.
    let u = speech(16_000, 21, 8, 4000, 200, 200);
    let up = resample(16_000, 24_000, &u.samples);
    let back = resample(24_000, 16_000, &up);
    assert!(back.len().abs_diff(u.samples.len()) <= 1);
    // Both filters are linear phase: 47.5 samples at 48 kHz each = 95 / 3 samples at 16 kHz.
    let delay = 95.0 / 3.0;
    let (mut sig, mut err) = (0.0, 0.0);
    for (i, got) in back.iter().enumerate().skip(200).take(back.len() - 400) {
        let want = sinc_at(&u.samples, i as f64 - delay);
        sig += want * want;
        err += (f64::from(*got) - want).powi(2);
    }
    let snr = db(sig / err);
    println!("speech 16k -> 24k -> 16k round trip against an ideal delay: SNR {snr:.1} dB");
    assert!(snr > 40.0, "{snr:.1}");
    // Level is preserved.
    let ratio = f64::from(audiokit::level::rms(&back[1000..]))
        / f64::from(audiokit::level::rms(&u.samples[1000..]));
    assert!((ratio - 1.0).abs() < 0.01, "{ratio}");
}

#[test]
fn long_run_has_no_drift() {
    // 60 s of 44.1 kHz: the output length is exact and the phase of a tone does not slip.
    let n = 44_100 * 60;
    let x = sine(44_100, 440.0, 10_000.0, n);
    let y = resample(44_100, 24_000, &x);
    assert_eq!(y.len(), 24_000 * 60);
    let tail: Vec<f64> = y[y.len() - 24_000..]
        .iter()
        .map(|v| f64::from(*v))
        .collect();
    let head: Vec<f64> = y[24_000..48_000].iter().map(|v| f64::from(*v)).collect();
    let (a0, b0) = tone_amplitude(&head, 24_000, 440.0);
    let (a1, b1) = tone_amplitude(&tail, 24_000, 440.0);
    // 440 Hz has a whole number of periods per second: same phase in both windows.
    assert!(
        (a0 - a1).abs() < 5.0 && (b0 - b1).abs() < 5.0,
        "{a0} {b0} vs {a1} {b1}"
    );
}
