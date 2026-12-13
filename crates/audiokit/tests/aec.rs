//! Echo canceller on simulated echo paths: far end only, double talk, an echo path that
//! changes, silence, the board's 24 kHz chain, and (when present) the board's recordings.
//!
//! The far end is real speech (`tools/grokctl/assets/question-16k.wav`, looped), the near end
//! another recording (`dictation-16k.wav`) or formant-synthesised speech. The echo path: the
//! speaker (high-pass, soft clipper), a delay, a direct part and an exponentially decaying
//! room tail, then microphone noise.
//!
//! `cargo test --test aec -- --nocapture` prints the figures quoted in the docs.

use audiokit::aec::{Aec, AecConfig, AecStats, BLOCK};
use audiokit::filter::Biquad;
use audiokit::resample::Resampler;
use audiokit::synth::{speech, Rng};
use audiokit::wav::{WavItem, WavReader};

const RATE: usize = 16_000;

static FAR: &[u8] = include_bytes!("../../../tools/grokctl/assets/question-16k.wav");
static NEAR: &[u8] = include_bytes!("../../../tools/grokctl/assets/dictation-16k.wav");

/// Samples of a 16-bit WAV file (first channel if `ch` is 0, else that channel).
fn wav_samples(data: &[u8], ch: usize) -> (u32, usize, Vec<i16>) {
    let mut r = WavReader::new();
    let mut rest = data;
    let mut bytes = Vec::new();
    while !rest.is_empty() && !r.is_done() {
        let (used, item) = r.feed(rest).expect("wav");
        if let WavItem::Data(d) = item {
            bytes.extend_from_slice(d);
        }
        rest = &rest[used..];
    }
    let f = r.format().expect("format");
    assert_eq!(f.bits, 16, "16-bit PCM only");
    let chans = f.channels as usize;
    let s = bytes
        .chunks_exact(2 * chans)
        .map(|c| i16::from_le_bytes([c[2 * ch], c[2 * ch + 1]]))
        .collect();
    (f.sample_rate, chans, s)
}

fn looped(x: &[i16], len: usize) -> Vec<f32> {
    (0..len).map(|i| f32::from(x[i % x.len()])).collect()
}

fn far_speech(secs: f32) -> Vec<f32> {
    let (rate, _, s) = wav_samples(FAR, 0);
    assert_eq!(rate, 16_000);
    looped(&s, (secs * RATE as f32) as usize)
}

/// The near-end recording.
fn near_speech(secs: f32) -> Vec<f32> {
    let (_, _, s) = wav_samples(NEAR, 0);
    looped(&s, (secs * RATE as f32) as usize)
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn db(x: f32) -> f32 {
    10.0 * x.max(1e-12).log10()
}

/// An echo path at `rate`: `delay_ms` (codec filters, flight), a direct part of `direct_ms`
/// (speaker, case; decaying noise), then a room tail decaying by 60 dB in `rt60_ms`, `drr_db`
/// below the direct part, up to `len_ms`. Unit energy.
fn room(
    seed: u32,
    rate: usize,
    delay_ms: f32,
    direct_ms: f32,
    rt60_ms: f32,
    drr_db: f32,
    len_ms: f32,
) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let ms = |t: f32| (t * rate as f32 / 1000.0) as usize;
    let (n, d, direct) = (ms(len_ms), ms(delay_ms), ms(direct_ms).max(4));
    let mut h = vec![0.0f32; n];
    let mut e_direct = 0.0;
    for i in 0..direct {
        let v = rng.gauss() * (-(i as f32) / (direct as f32 / 4.0)).exp();
        h[d + i] = v;
        e_direct += v * v;
    }
    let mut e_tail = 0.0;
    let k = 6.9 / (rt60_ms * rate as f32 / 1000.0);
    for (i, t) in h.iter_mut().enumerate().skip(d + direct) {
        let v = rng.gauss() * (-k * (i - d - direct) as f32).exp();
        *t = v;
        e_tail += v * v;
    }
    let g_tail = (e_direct / e_tail / 10f32.powf(drr_db / 10.0)).sqrt();
    for t in h.iter_mut().skip(d + direct) {
        *t *= g_tail;
    }
    let e: f32 = h.iter().map(|v| v * v).sum();
    h.iter_mut().for_each(|v| *v /= e.sqrt());
    h
}

fn convolve(x: &[f32], h: &[f32]) -> Vec<f32> {
    let last = h.iter().rposition(|v| *v != 0.0).unwrap_or(0) + 1;
    let h = &h[..last];
    (0..x.len())
        .map(|n| {
            let mut s = 0.0f32;
            for (k, hv) in h.iter().enumerate().take(n + 1) {
                s += hv * x[n - k];
            }
            s
        })
        .collect()
}

/// The small speaker: no bass (high-pass at 250 Hz) and a soft clipper (`drive` 0 = linear).
fn speaker(x: &[f32], rate: u32, drive: f32) -> Vec<f32> {
    let mut hp = Biquad::highpass(rate, 250.0, 0.7);
    x.iter()
        .map(|&v| {
            let v = hp.step(v) / 32768.0;
            let v = if drive > 0.0 {
                (drive * v).tanh() / drive
            } else {
                v
            };
            v * 32768.0
        })
        .collect()
}

fn noise(seed: u32, len: usize, level: f32) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    (0..len).map(|_| rng.gauss() * level).collect()
}

/// A scene: the reference (what the speaker was sent), the echo at the microphone, the near
/// end and the noise, all at 16 kHz.
struct Scene {
    reference: Vec<f32>,
    echo: Vec<f32>,
    near: Vec<f32>,
    noise: Vec<f32>,
    /// The microphone, when it is not the sum of the above (the 24 kHz chain).
    mic: Option<Vec<i16>>,
    /// ERLE counts frames where the echo is this far above the noise.
    margin_db: f32,
}

impl Scene {
    /// Far-end speech of `secs` through `paths` (each `(from_sample, impulse response)`),
    /// echo `coupling_db` relative to the reference.
    fn new(secs: f32, paths: &[(usize, Vec<f32>)], coupling_db: f32, drive: f32) -> Self {
        let reference: Vec<f32> = far_speech(secs).iter().map(|v| v * 0.5).collect();
        let n = reference.len();
        let sp = speaker(&reference, RATE as u32, drive);
        let g = 10f32.powf(coupling_db / 20.0);
        let mut echo = vec![0.0; n];
        for (k, (from, h)) in paths.iter().enumerate() {
            let to = paths.get(k + 1).map_or(n, |p| p.0);
            let y = convolve(&sp, h);
            echo[*from..to].copy_from_slice(&y[*from..to]);
        }
        echo.iter_mut().for_each(|v| *v *= g);
        Self {
            reference,
            echo,
            near: vec![0.0; n],
            noise: noise(99, n, 10.0),
            mic: None,
            margin_db: 35.0,
        }
    }

    /// The near end talks over the far end from `t0` for 3.8 s, `near_db` against the echo.
    fn with_near(mut self, t0: f32, near_db: f32) -> Self {
        let near = near_speech(3.8);
        let g = rms(&self.echo) / rms(&near) * 10f32.powf(near_db / 20.0);
        for (i, v) in near.iter().enumerate() {
            self.near[s(t0) + i] = v * g;
        }
        self
    }

    /// The same near end and noise without far end.
    fn near_alone(&self) -> Self {
        let n = self.near.len();
        Self {
            reference: vec![0.0; n],
            echo: vec![0.0; n],
            near: self.near.clone(),
            noise: self.noise.clone(),
            mic: None,
            margin_db: self.margin_db,
        }
    }

    fn mic(&self) -> Vec<i16> {
        if let Some(m) = &self.mic {
            return m.clone();
        }
        (0..self.echo.len())
            .map(|i| {
                (self.echo[i] + self.near[i] + self.noise[i])
                    .round()
                    .clamp(-32768.0, 32767.0) as i16
            })
            .collect()
    }
}

struct Run {
    /// Output, aligned with the input (the suppressor's delay removed).
    out: Vec<f32>,
    /// Stats after every block.
    stats: Vec<AecStats>,
}

fn run_aec(aec: &mut Aec<Vec<f32>>, mic: &[i16], reference: &[i16]) -> Run {
    let delay = aec.delay();
    let mut out = Vec::with_capacity(mic.len());
    let mut stats = Vec::new();
    let mut o = [0i16; BLOCK];
    for (m, r) in mic
        .as_chunks::<BLOCK>()
        .0
        .iter()
        .zip(reference.as_chunks::<BLOCK>().0)
    {
        aec.process(m, r, &mut o);
        out.extend(o.iter().map(|&v| f32::from(v)));
        stats.push(aec.stats());
    }
    let mut out = out.split_off(delay.min(out.len()));
    out.resize(mic.len() / BLOCK * BLOCK, 0.0);
    Run { out, stats }
}

fn new_aec(cfg: AecConfig) -> Aec<Vec<f32>> {
    Aec::new(cfg, vec![0.0; Aec::<Vec<f32>>::storage_len(&cfg)])
}

fn run(cfg: AecConfig, sc: &Scene) -> Run {
    let reference: Vec<i16> = sc.reference.iter().map(|v| v.round() as i16).collect();
    run_aec(&mut new_aec(cfg), &sc.mic(), &reference)
}

/// Echo return loss enhancement over `[a, b)` (samples): echo power at the microphone over
/// output power, counting only 20 ms frames where the echo is within 30 dB of its loudest in
/// the scene and 35 dB above the noise (else the noise would be measured: frames at the end
/// of words, pauses). `None` if there are none.
fn erle_in(sc: &Scene, out: &[f32], a: usize, b: usize) -> Option<f32> {
    let f = 320;
    let peak = sc.echo.chunks(f).map(rms).fold(0.0, f32::max);
    let floor = (peak * 0.03).max(rms(&sc.noise) * 10f32.powf(sc.margin_db / 20.0));
    let (mut pe, mut po) = (0.0, 0.0);
    for i in (a..b.min(out.len())).step_by(f) {
        let j = (i + f).min(b);
        if rms(&sc.echo[i..j]) > floor {
            pe += sc.echo[i..j].iter().map(|v| v * v).sum::<f32>();
            po += out[i..j].iter().map(|v| v * v).sum::<f32>();
        }
    }
    (pe > 0.0).then(|| db(pe / po.max(1.0)))
}

fn erle(sc: &Scene, out: &[f32], a: usize, b: usize) -> f32 {
    erle_in(sc, out, a, b).expect("echo in the interval")
}

/// ERLE in windows of 0.25 s from `from` on: the time (s, from the first echo after `from`)
/// from which every window with echo stays at or above `target`.
fn converged_at(sc: &Scene, out: &[f32], from: usize, to: usize, target: f32) -> Option<f32> {
    let w = RATE / 4;
    let start = from + sc.echo[from..].iter().position(|v| v.abs() > 100.0)?;
    let mut t = None;
    let mut i = start;
    while i + w <= to {
        match erle_in(sc, out, i, i + w) {
            Some(e) if e >= target => {
                t.get_or_insert(i);
            }
            Some(_) => t = None,
            None => {}
        }
        i += w;
    }
    t.map(|s| (s + w - start) as f32 / RATE as f32)
}

/// Level of the near-end speech in the output relative to the input over `[a, b)`: the
/// least-squares gain of `near` in `out`, dB.
fn near_gain(near: &[f32], out: &[f32], a: usize, b: usize) -> f32 {
    let no: f32 = (a..b).map(|i| near[i] * out[i]).sum();
    let nn: f32 = (a..b).map(|i| near[i] * near[i]).sum();
    20.0 * (no / nn).max(1e-6).log10()
}

fn s(t: f32) -> usize {
    (t * RATE as f32) as usize
}

const LINEAR: AecConfig = AecConfig {
    tail_ms: 32,
    suppress: false,
    suppress_db: 40.0,
};

fn default_room() -> Vec<f32> {
    // As measured on the Waveshare board (hw-waveshare bring-up): onset 1.0 ms after the
    // reference, a short path from speaker through the case (here 4 ms), linear; a 21 ms FIR
    // explains 99.9 % of the echo power. Room tail: RT60 400 ms, 30 dB below the direct part.
    room(7, RATE, 1.0, 4.0, 400.0, 30.0, 150.0)
}

/// The device moved on the desk: the same speaker and case, another room tail.
fn moved_room() -> Vec<f32> {
    let mut h = default_room();
    let other = room(22, RATE, 1.0, 4.0, 400.0, 30.0, 150.0);
    let from = RATE * 5 / 1000;
    h[from..].copy_from_slice(&other[from..]);
    h
}

/// Another device altogether: longer delay and case response, a louder room.
fn other_room() -> Vec<f32> {
    room(21, RATE, 1.6, 8.0, 500.0, 15.0, 200.0)
}

#[test]
fn far_end_only_converges_and_cancels() {
    let sc = Scene::new(10.0, &[(0, default_room())], 0.0, 1.5);
    let lin = run(LINEAR, &sc);
    let full = run(AecConfig::default(), &sc);
    let (a, b) = (s(2.0), s(10.0));
    let e_lin = erle(&sc, &lin.out, a, b);
    let e_full = erle(&sc, &full.out, a, b);
    let t_lin = converged_at(&sc, &lin.out, 0, b, 20.0);
    let t_full = converged_at(&sc, &full.out, 0, b, 25.0);
    let st = full.stats.last().unwrap();
    println!(
        "far end only: ERLE linear {e_lin:.1} dB, with suppressor {e_full:.1} dB; 20 dB (linear) after {t_lin:?} s, 25 dB (full) after {t_full:?} s; stats {st:?}"
    );
    assert!(e_lin >= 25.0, "linear ERLE {e_lin:.1} dB");
    assert!(e_full >= 45.0, "ERLE with suppressor {e_full:.1} dB");
    assert!(
        t_lin.is_some_and(|t| t <= 3.0),
        "linear stage at 20 dB after {t_lin:?} s"
    );
    assert!(
        t_full.is_some_and(|t| t <= 1.0),
        "converged after {t_full:?} s"
    );
    assert!(st.adapted && st.resets == 0);
    assert!(st.erle_db > 30.0 && st.leak_db < -20.0, "reported {st:?}");
}

/// Far end throughout, the near end talking over it in `[t0, t0 + 3.8 s)` at `near_db`
/// relative to the echo.
fn double_talk_scene(t0: f32, near_db: f32) -> Scene {
    Scene::new(12.0, &[(0, default_room())], 0.0, 1.5).with_near(t0, near_db)
}

#[test]
fn double_talk_keeps_the_near_end_and_the_filter() {
    for (t0, near_db) in [(4.0, -6.0), (4.0, 0.0), (0.3, -6.0)] {
        let sc = double_talk_scene(t0, near_db);
        let lin = run(LINEAR, &sc);
        let full = run(AecConfig::default(), &sc);
        let (a, b) = (s(t0), s(t0 + 3.8));
        // Near-end level against what the canceller does to the near end alone (its DC notch
        // takes about 1 dB off this recording, below 150 Hz).
        let alone = sc.near_alone();
        let g0_lin = near_gain(&sc.near, &run(LINEAR, &alone).out, a, b);
        let g0_full = near_gain(&sc.near, &run(AecConfig::default(), &alone).out, a, b);
        let g_lin = near_gain(&sc.near, &lin.out, a, b) - g0_lin;
        let g_full = near_gain(&sc.near, &full.out, a, b) - g0_full;
        // Echo left during the double talk: output minus the near end at its measured gain.
        let after = erle(&sc, &full.out, b, s(12.0));
        let after_lin = erle(&sc, &lin.out, b, s(12.0));
        let before = if t0 > 1.0 {
            erle(&sc, &lin.out, s(2.0), a)
        } else {
            0.0
        };
        let leak = full.stats[b / BLOCK].leak_db;
        println!(
            "double talk at {t0} s, near end {near_db} dB against the echo: near end kept at {g_lin:.1} dB (linear) / {g_full:.1} dB (with suppressor); ERLE linear before {before:.1} dB, after {after_lin:.1} dB, with suppressor after {after:.1} dB; leak at the end of it {leak:.1} dB"
        );
        assert!(
            g_lin > -1.0,
            "linear stage takes {g_lin:.1} dB off the near end"
        );
        assert!(
            g_full > -3.0,
            "suppressor takes {g_full:.1} dB off the near end"
        );
        assert!(
            after_lin >= 25.0,
            "filter disturbed by the double talk: ERLE {after_lin:.1} dB"
        );
        assert!(after >= 35.0, "ERLE after double talk {after:.1} dB");
    }
}

#[test]
fn echo_path_change_reconverges() {
    // The device moved on the desk (room tail changes), and an extreme case: another device
    // altogether (delay, case and a room only 15 dB below the direct sound all change at
    // once; most of that room's tail is longer than the filter and left to the suppressor).
    // (name, path after the change, reconverged to 25 dB within, linear ERLE, ERLE at the end)
    for (name, b, t_max, lin_min, end_min) in [
        ("moved", moved_room(), 0.5, 25.0, 45.0),
        ("other device", other_room(), 2.5, 15.0, 30.0),
    ] {
        let sc = Scene::new(12.0, &[(0, default_room()), (s(5.0), b)], 0.0, 1.5);
        let lin = run(LINEAR, &sc);
        let full = run(AecConfig::default(), &sc);
        let before = erle(&sc, &full.out, s(2.0), s(5.0));
        let t_lin = converged_at(&sc, &lin.out, s(5.0), s(12.0), 20.0);
        let t_full = converged_at(&sc, &full.out, s(5.0), s(12.0), 25.0);
        let end_lin = erle(&sc, &lin.out, s(9.0), s(12.0));
        let end = erle(&sc, &full.out, s(9.0), s(12.0));
        let quarters: Vec<String> = (0..6)
            .filter_map(|k| {
                erle_in(
                    &sc,
                    &full.out,
                    s(5.0) + k * RATE / 4,
                    s(5.0) + (k + 1) * RATE / 4,
                )
            })
            .map(|e| format!("{e:.0}"))
            .collect();
        println!(
            "echo path change at 5 s ({name}): ERLE before {before:.1} dB; per 0.25 s after the change [{}] dB; back to 20 dB (linear) after {t_lin:?} s, 25 dB (with suppressor) after {t_full:?} s; ERLE 9-12 s {end_lin:.1} dB linear, {end:.1} dB with suppressor",
            quarters.join(" ")
        );
        assert!(
            t_full.is_some_and(|t| t <= t_max),
            "{name}: reconverged after {t_full:?} s"
        );
        assert!(
            end >= end_min && end_lin >= lin_min,
            "{name}: {end_lin:.1} / {end:.1} dB"
        );
    }
}

#[test]
fn silence_near_end_alone_and_reset() {
    let n = s(4.0);
    let zeros = vec![0i16; n];
    // Nothing at all: nothing out, nothing breaks.
    let mut aec = new_aec(AecConfig::default());
    let r = run_aec(&mut aec, &zeros, &zeros);
    assert!(r.out.iter().all(|&v| v == 0.0));
    assert!(r
        .stats
        .iter()
        .all(|s| s.resets == 0 && s.erle_db.is_finite() && s.leak_db.is_finite()));

    // The speaker plays but nothing reaches the microphone (muted amplifier): the output stays
    // at the noise, the filter stays put.
    let reference: Vec<i16> = far_speech(4.0).iter().map(|v| (v * 0.5) as i16).collect();
    let mic: Vec<i16> = noise(5, n, 10.0).iter().map(|v| *v as i16).collect();
    let r = run_aec(&mut new_aec(AecConfig::default()), &mic, &reference);
    let o = rms(&r.out[s(1.0)..]);
    println!("reference without echo: output {o:.1} rms (microphone noise 10)");
    assert!(o < 12.0 && r.stats.last().unwrap().resets == 0);

    // The near end alone, no reference: passes unchanged but for the DC notch.
    let u = speech(16_000, 5, 14, 3000, 200, 200);
    let near: Vec<f32> = u.samples.iter().take(n).map(|&v| f32::from(v)).collect();
    let mic: Vec<i16> = near.iter().map(|&v| v as i16).collect();
    for cfg in [LINEAR, AecConfig::default()] {
        let r = run_aec(&mut new_aec(cfg), &mic, &zeros[..mic.len()]);
        let g = near_gain(&near, &r.out, 0, r.out.len());
        println!("near end alone (suppressor {}): {g:.2} dB", cfg.suppress);
        assert!(g > -0.5, "near end alone attenuated by {g:.2} dB");
    }

    // Reset after convergence: back to the start, and it converges again.
    let sc = Scene::new(8.0, &[(0, default_room())], 0.0, 1.5);
    let reference: Vec<i16> = sc.reference.iter().map(|v| v.round() as i16).collect();
    let mic = sc.mic();
    let mut aec = new_aec(AecConfig::default());
    let first = run_aec(&mut aec, &mic, &reference);
    assert!(aec.stats().adapted);
    aec.reset();
    assert!(!aec.stats().adapted);
    let again = run_aec(&mut aec, &mic, &reference);
    let (e1, e2) = (
        erle(&sc, &first.out, s(3.0), s(8.0)),
        erle(&sc, &again.out, s(3.0), s(8.0)),
    );
    println!("reset: ERLE 3-8 s {e1:.1} dB before, {e2:.1} dB after the reset");
    assert!((e1 - e2).abs() < 1.0, "a reset canceller is a new one");
}

/// `x` at 16 kHz to 24 kHz or back, through the crate's resamplers.
fn resample(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    let xi: Vec<i16> = x
        .iter()
        .map(|v| v.round().clamp(-32768.0, 32767.0) as i16)
        .collect();
    let mut r = Resampler::new(from, to).unwrap();
    let mut y = vec![0i16; r.max_output(xi.len())];
    let (_, n) = r.process(&xi, &mut y);
    y.truncate(n);
    y.iter().map(|&v| f32::from(v)).collect()
}

/// The board's chain: the codec at 24 kHz, the echo path `h24` (gain `g`; the speaker model
/// with `drive` if given, else none: a measured path has the speaker in it),
/// noise of `noise_rms`; microphone and reference decimated to 16 kHz by the same
/// resampler, the canceller at 16 kHz. Components decimated alike for the measurement.
fn chain_24k(
    secs: f32,
    h24: &[f32],
    g: f32,
    drive: Option<f32>,
    noise_rms: f32,
    near: Option<(f32, f32)>,
) -> Scene {
    let n = s(secs);
    let ref24 = resample(
        &far_speech(secs).iter().map(|v| v * 0.5).collect::<Vec<_>>(),
        16_000,
        24_000,
    );
    let sp = drive.map_or_else(|| ref24.clone(), |d| speaker(&ref24, 24_000, d));
    let echo24: Vec<f32> = convolve(&sp, h24).iter().map(|v| v * g).collect();
    let n24 = echo24.len();
    let mut near24 = vec![0.0; n24];
    if let Some((t0, near_db)) = near {
        let nr = resample(&near_speech(3.8), 16_000, 24_000);
        let gain = rms(&echo24) / rms(&nr) * 10f32.powf(near_db / 20.0);
        for (i, v) in nr.iter().enumerate() {
            near24[(t0 * 24_000.0) as usize + i] = v * gain;
        }
    }
    let noise24 = noise(99, n24, noise_rms);
    let mic24: Vec<f32> = (0..n24)
        .map(|i| echo24[i] + near24[i] + noise24[i])
        .collect();
    let fit = |mut v: Vec<f32>| {
        v.resize(n, 0.0);
        v
    };
    let mic: Vec<i16> = fit(resample(&mic24, 24_000, 16_000))
        .iter()
        .map(|&v| v as i16)
        .collect();
    Scene {
        reference: fit(resample(&ref24, 24_000, 16_000)),
        echo: fit(resample(&echo24, 24_000, 16_000)),
        near: fit(resample(&near24, 24_000, 16_000)),
        noise: fit(resample(&noise24, 24_000, 16_000)),
        mic: Some(mic),
        margin_db: 35.0,
    }
}

#[test]
fn the_boards_chain_at_24_khz() {
    // The codec runs at 24 kHz; microphone and reference are decimated to 16 kHz by the same
    // resampler before the canceller. Is the echo path seen at 16 kHz still one a linear filter
    // can learn?
    let h = room(7, 24_000, 1.0, 4.0, 400.0, 30.0, 150.0);
    let sc = chain_24k(8.0, &h, 1.0, Some(1.5), 10.0, None);
    let n = sc.echo.len();
    let lin = run(LINEAR, &sc);
    let full = run(AecConfig::default(), &sc);
    let (e_lin, e_full) = (
        erle(&sc, &lin.out, s(3.0), n),
        erle(&sc, &full.out, s(3.0), n),
    );
    println!("24 kHz echo path, decimated mic and reference: ERLE linear {e_lin:.1} dB, with suppressor {e_full:.1} dB");
    assert!(e_lin >= 25.0 && e_full >= 40.0);
}

/// The echo paths measured on the Waveshare board (`testdata/epaper-1in54-v2-echo/ir-*.csv`, see its
/// README; any other `testdata/**/ir-*.csv` of the same format is picked up too), at the call
/// volume (DAC -10 dB: the measurement's -20 dB plus 10 dB; the echo follows the volume 1:1).
/// 16 kHz files are used as they are; 24 kHz files through the board's chain (24 kHz codec,
/// both signals decimated). The paths include the speaker, so no speaker model.
///
/// * With little noise (-70 dBFS): ERLE, convergence and double talk, as for the synthetic paths.
/// * With the board's microphone noise (-48.7 dBFS): the bot's speech reaches the microphone
///   only 10 to 20 dB above that noise; the output must not be louder while the bot speaks than
///   in its pauses (the echo left is under the noise).
#[test]
fn measured_echo_paths() {
    const VOLUME_DB: f32 = 10.0;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut files = Vec::new();
    let mut dirs = vec![dir.clone()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                dirs.push(p);
            } else if name.starts_with("ir-") && name.ends_with(".csv") {
                files.push(p);
            }
        }
    }
    files.sort();
    assert!(
        !files.is_empty(),
        "no measured impulse responses in {}",
        dir.display()
    );
    let g = 10f32.powf(VOLUME_DB / 20.0);
    for path in files {
        let (rate, h) = load_ir(&std::fs::read_to_string(&path).unwrap());
        let name = path.strip_prefix(&dir).unwrap().display().to_string();
        let scene = |noise_rms: f32, near: Option<f32>| {
            if rate == 24_000 {
                chain_24k(12.0, &h, g, None, noise_rms, near.map(|d| (6.0, d)))
            } else {
                let mut sc = Scene::new(12.0, &[], 0.0, 0.0);
                sc.echo = convolve(&sc.reference, &h).iter().map(|v| v * g).collect();
                sc.noise = noise(99, sc.echo.len(), noise_rms);
                match near {
                    Some(d) => sc.with_near(6.0, d),
                    None => sc,
                }
            }
        };
        // Little noise: what the canceller does to this echo path.
        let sc = scene(10.0, None);
        let erl = db((rms(&sc.reference) / rms(&sc.echo)).powi(2));
        let lin = run(LINEAR, &sc);
        let full = run(AecConfig::default(), &sc);
        let e_lin = erle(&sc, &lin.out, s(2.0), s(12.0));
        let e_full = erle(&sc, &full.out, s(2.0), s(12.0));
        let t = converged_at(&sc, &full.out, 0, s(12.0), 25.0);
        let sc = scene(10.0, Some(-10.0));
        let full_dt = run(AecConfig::default(), &sc);
        let (a, b) = (s(6.0), s(9.8));
        let kept = near_gain(&sc.near, &full_dt.out, a, b)
            - near_gain(
                &sc.near,
                &run(AecConfig::default(), &sc.near_alone()).out,
                a,
                b,
            );
        let after = erle(&sc, &full_dt.out, b, s(12.0));
        // The board's noise: output while the bot speaks against output in its pauses.
        let sc = scene(120.0, None);
        let out = run(AecConfig::default(), &sc).out;
        let mic: Vec<f32> = sc.mic().iter().map(|&v| f32::from(v)).collect();
        let (mic_ratio, out_ratio) = (speech_over_pauses(&sc, &mic), speech_over_pauses(&sc, &out));
        println!(
            "{name} ({rate} Hz): speech echo {erl:.1} dB below the reference; ERLE linear {e_lin:.1} dB, with suppressor {e_full:.1} dB, 25 dB after {t:?} s; double talk at -10 dB: near end kept at {kept:.1} dB, ERLE after it {after:.1} dB; with the board's noise (-48.7 dBFS) the microphone is {mic_ratio:.1} dB louder while the bot speaks than in its pauses, the output {out_ratio:.1} dB"
        );
        assert!(e_lin >= 25.0 && e_full >= 40.0 && after >= 35.0, "{name}");
        assert!(
            t.is_some_and(|t| t <= 1.0),
            "{name}: converged after {t:?} s"
        );
        assert!(kept > -3.0, "{name}: near end {kept:.1} dB");
        assert!(
            out_ratio < 1.0,
            "{name}: echo above the noise: {out_ratio:.1} dB"
        );
    }
}

/// Output power in the 20 ms frames where the far end speaks (echo 6 dB above the noise) over
/// that in the frames where it does not (echo below the noise), after 2 s, dB.
fn speech_over_pauses(sc: &Scene, out: &[f32]) -> f32 {
    let nr = rms(&sc.noise);
    let (mut sp, mut ns, mut psp, mut pns) = (0usize, 0usize, 0.0, 0.0);
    for i in (s(2.0)..out.len() - 320).step_by(320) {
        let e = rms(&sc.echo[i..i + 320]);
        let p: f32 = out[i..i + 320].iter().map(|v| v * v).sum();
        if e > 2.0 * nr {
            sp += 1;
            psp += p;
        } else if e < 0.3 * nr {
            ns += 1;
            pns += p;
        }
    }
    db((psp / sp.max(1) as f32) / (pns / ns.max(1) as f32))
}

/// An impulse response file: `#` comment lines (one of them `# <rate> Hz, ...`), then one tap
/// per line.
fn load_ir(text: &str) -> (u32, Vec<f32>) {
    let rate = text
        .lines()
        .filter(|l| l.starts_with('#'))
        .find_map(|l| l.split(" Hz").next()?.rsplit(' ').next()?.parse().ok())
        .expect("a `# <rate> Hz` line");
    let h = text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| l.trim().parse().expect("tap"))
        .collect();
    (rate, h)
}
