//! Voice activity detection for end-of-utterance (dictation) and barge-in decisions.
//!
//! Every 20 ms the detector looks at two things:
//!
//! * **Level against an adaptive noise floor.** The floor follows the quietest recent level
//!   quickly downwards and slowly upwards, so stationary noise (fan, hum, hiss) of any level
//!   becomes the reference and only what rises above it counts.
//! * **Spectral flatness**, measured as the gain of a 4th-order linear predictor (computed
//!   from five autocorrelation lags, no FFT). Noise the detector has got used to has a known
//!   prediction gain; a frame that is clearly more predictable than that (voiced speech) is
//!   accepted at a lower level. Flat, short bursts (clicks, knocks) are not helped by it and
//!   are rejected by the minimum speech duration.
//!
//! A level that stays steady for `stationary_ms` is adopted as the new noise floor even if it
//! had been classed as speech (a fan switching on); real speech never holds its level that
//! long.
//!
//! The work per sample is one high-pass step and five 64-bit multiply-adds; state is about
//! 130 bytes, nothing is buffered.
//!
//! Known limits: other people talking and music are speech to this detector; a noise that
//! starts suddenly is reported as speech until the stationarity rule catches it; the start of
//! an utterance is reported `min_speech_ms` late and weak fricatives at word edges can be
//! missed (keep a pre-roll, and let the hangover cover the end).

const FRAME_MS: u32 = 20;
const LAGS: usize = 5;
/// Frames less than this above the noise floor are taken for noise and update the estimate.
const NEAR_FLOOR_DB: f32 = 3.0;
/// Sound below this RMS (-52 dBFS) does not keep a running utterance going by its level alone
/// (it still counts when it is well above the noise, or speech-like).
const HOLD_MIN_LEVEL: u16 = 80;

/// Settings of a [`Vad`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VadConfig {
    /// Active frames needed before speech is reported.
    pub min_speech_ms: u16,
    /// Silence that ends an utterance ("hangover").
    pub hangover_ms: u16,
    /// A frame this far above the noise floor is active whatever its spectrum.
    pub snr_db: u8,
    /// A frame this far above the noise floor is active if it is also speech-like.
    pub snr_low_db: u8,
    /// "Speech-like": prediction gain this much above that of the background noise.
    pub tonal_margin_db: u8,
    /// Frames with an RMS below this are never active (absolute floor, 0..32768).
    pub min_level: u16,
    /// A level steady for this long becomes the noise floor. 0 disables the rule.
    pub stationary_ms: u16,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            min_speech_ms: 100,
            hangover_ms: 500,
            snr_db: 9,
            snr_low_db: 4,
            tonal_margin_db: 4,
            min_level: 80,
            stationary_ms: 2000,
        }
    }
}

impl VadConfig {
    /// `min_level` for a speaker who may be across the room: -64 dBFS, which only excludes
    /// digital silence. Speech is then whatever rises above the measured noise. With the
    /// default (80 = -52 dBFS) a quiet room's speech from more than half a metre is "not
    /// speech" however clearly it stands out: on the Core2's microphone, speech at -56 dBFS,
    /// 20 dB above the room's noise, was never found.
    pub const FAR_MIN_LEVEL: u16 = 20;

    /// End-of-utterance detection for dictation: a pause of 0.8 s ends the recording. (The
    /// user waits this long after every dictation before anything is sent; 0.5 to 0.8 s is
    /// what voice assistants use. A longer pause in mid-sentence ends the recording there:
    /// the text is shown before it is sent, and "Redo" starts over.)
    pub fn dictation() -> Self {
        Self {
            min_speech_ms: 120,
            hangover_ms: 800,
            min_level: Self::FAR_MIN_LEVEL,
            ..Self::default()
        }
    }

    /// Barge-in: quick to start and to stop, and less willing to accept weak sounds.
    pub fn barge_in() -> Self {
        Self {
            min_speech_ms: 80,
            hangover_ms: 240,
            snr_db: 12,
            snr_low_db: 7,
            min_level: 200,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadEvent {
    /// Speech began (about `min_speech_ms` ago).
    SpeechStart,
    /// Speech ended (`hangover_ms` ago).
    SpeechEnd,
}

/// The detector. Works at any sample rate from 8 to 48 kHz.
#[derive(Debug, Clone)]
pub struct Vad {
    cfg: VadConfig,
    frame_len: u32,
    hp_a_q15: i32,
    // Per-sample state.
    x1: i32,
    y1: i32,
    hist: [i32; LAGS - 1],
    acc: [i64; LAGS],
    count: u32,
    // Per-frame state.
    frames: u32,
    floor_db: f32,
    noise_pg_db: f32,
    /// Mean absolute deviation of the noise level around the floor, dB.
    dev_db: f32,
    level_db: f32,
    pg_db: f32,
    ref_db: f32,
    steady_ms: u32,
    active_ms: u32,
    silence_ms: u32,
    speech: bool,
    frame_active: bool,
    frame_speech_like: bool,
}

/// dB (re one LSB RMS) of an RMS amplitude.
fn amp_to_db(amp: f32) -> f32 {
    20.0 * libm::log10f(amp.max(0.03))
}

impl Vad {
    pub fn new(sample_rate: u32, cfg: VadConfig) -> Self {
        let rate = sample_rate.clamp(4000, 96_000);
        // One-pole high-pass at about 100 Hz: no DC, less rumble.
        let a = 1.0 - core::f32::consts::TAU * 100.0 / rate as f32;
        Self {
            cfg,
            frame_len: rate * FRAME_MS / 1000,
            hp_a_q15: (a * 32768.0) as i32,
            x1: 0,
            y1: 0,
            hist: [0; LAGS - 1],
            acc: [0; LAGS],
            count: 0,
            frames: 0,
            floor_db: 0.0,
            noise_pg_db: 3.0,
            dev_db: 0.5,
            level_db: 0.0,
            pg_db: 0.0,
            ref_db: 0.0,
            steady_ms: 0,
            active_ms: 0,
            silence_ms: 0,
            speech: false,
            frame_active: false,
            frame_speech_like: false,
        }
    }

    pub fn config(&self) -> &VadConfig {
        &self.cfg
    }

    /// Changes the timing and thresholds without losing the noise estimate.
    pub fn set_config(&mut self, cfg: VadConfig) {
        self.cfg = cfg;
    }

    /// True between `SpeechStart` and `SpeechEnd`.
    pub fn is_speech(&self) -> bool {
        self.speech
    }

    /// True if the most recent 20 ms frame was active (no smoothing).
    pub fn frame_active(&self) -> bool {
        self.frame_active
    }

    /// True if the most recent 20 ms frame was more predictable than the background noise by
    /// `tonal_margin_db` (voiced speech; not hiss, clicks or a burst of broadband noise).
    pub fn speech_like(&self) -> bool {
        self.frame_speech_like
    }

    /// 20 ms frames decided so far (to tell whether a `process` call completed one).
    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// The noise floor as an RMS amplitude.
    pub fn noise_floor(&self) -> u16 {
        libm::powf(10.0, self.floor_db / 20.0).min(32_768.0) as u16
    }

    /// Level of the most recent frame above the noise floor, in dB.
    pub fn snr_db(&self) -> f32 {
        self.level_db - self.floor_db
    }

    /// Prediction gain of the most recent frame in dB: about 0 for hiss, 10 and more for voiced
    /// speech and for hum (the spectral-flatness cue the decision uses).
    pub fn prediction_gain_db(&self) -> f32 {
        self.pg_db
    }

    /// Forgets everything, including the noise estimate.
    pub fn reset(&mut self) {
        *self = Self {
            cfg: self.cfg,
            frame_len: self.frame_len,
            hp_a_q15: self.hp_a_q15,
            ..Self::new(16_000, self.cfg)
        };
    }

    /// Feeds samples (any number). Returns the last transition that happened in them; pass
    /// blocks shorter than `min_speech_ms` and `hangover_ms` to see every one.
    pub fn process(&mut self, frame: &[i16]) -> Option<VadEvent> {
        let mut event = None;
        for &s in frame {
            let x = i32::from(s);
            // The high-pass keeps eight fraction bits of its state. In whole samples the
            // decay `(y * a) >> 15` leaves every y from -25 to -1 where it is: after a loud
            // sound the output sat on up to 25 LSB of DC for good, which a frame's level then
            // showed as sound at -62 dBFS (hidden while nothing below -52 dBFS counted).
            let y8 = ((x - self.x1) << 8)
                + ((i64::from(self.y1) * i64::from(self.hp_a_q15)) >> 15) as i32;
            self.x1 = x;
            self.y1 = y8;
            let y = y8 >> 8;
            let yl = i64::from(y);
            self.acc[0] += yl * yl;
            for k in 0..LAGS - 1 {
                self.acc[k + 1] += yl * i64::from(self.hist[k]);
            }
            self.hist.copy_within(0..LAGS - 2, 1);
            self.hist[0] = y;
            self.count += 1;
            if self.count == self.frame_len {
                if let Some(e) = self.end_frame() {
                    event = Some(e);
                }
            }
        }
        event
    }

    fn end_frame(&mut self) -> Option<VadEvent> {
        let n = self.count as f32;
        let mut r = [0f32; LAGS];
        for (dst, acc) in r.iter_mut().zip(&self.acc) {
            *dst = *acc as f32 / n;
        }
        self.acc = [0; LAGS];
        self.count = 0;

        let level_db = 10.0 * libm::log10f(r[0].max(1e-3));
        let pg_db = prediction_gain_db(&r);
        let min_db = amp_to_db(f32::from(self.cfg.min_level));
        // The floor is never taken to be below a few LSB, or silence would make any sound loud.
        let floor_min = min_db - 20.0;

        if self.frames == 0 {
            // Take the first frame for background noise (the floor falls within a few frames if
            // it was not), unless it is far too loud for that.
            self.floor_db = level_db.clamp(floor_min, min_db + 30.0);
            self.ref_db = level_db;
        }
        self.frames = self.frames.saturating_add(1);

        let snr = level_db - self.floor_db;
        // Noise whose level wanders (few degrees of freedom: rumble, fans) needs more margin.
        let spread = 2.0 * (self.dev_db - 0.6).clamp(0.0, 2.0);
        let speech_like = pg_db >= self.noise_pg_db + f32::from(self.cfg.tonal_margin_db);
        let loud_enough = level_db >= min_db;
        // To start: well above the floor, or moderately above it and speech-like. Once speech
        // (or a candidate onset) is running, moderately above the floor is enough (hysteresis)
        // — for sound of at least `HOLD_MIN_LEVEL`: with a `min_level` below that (a speaker
        // across the room) a room that is a few dB louder after the speech than before it
        // would otherwise keep the utterance "running" until the stationarity rule gives up.
        let running = (self.speech || self.active_ms > 0)
            && level_db >= amp_to_db(f32::from(self.cfg.min_level.max(HOLD_MIN_LEVEL)));
        let mut active = loud_enough
            && (snr >= f32::from(self.cfg.snr_db) + spread
                || (snr >= f32::from(self.cfg.snr_low_db) + spread && (speech_like || running)));

        // Stationarity: a level that does not move is noise, whatever it looked like.
        if libm::fabsf(level_db - self.ref_db) < 3.0 {
            self.steady_ms += FRAME_MS;
        } else {
            self.steady_ms = 0;
        }
        self.ref_db += (level_db - self.ref_db) * 0.12;
        let near = NEAR_FLOOR_DB + self.dev_db;
        if self.cfg.stationary_ms > 0
            && self.steady_ms >= u32::from(self.cfg.stationary_ms)
            && snr >= near
        {
            self.floor_db = self.ref_db.max(floor_min);
            self.noise_pg_db = pg_db;
            active = false;
        }

        // Noise floor = mean level of the frames near it: quickly down when the level drops
        // below that band; frames above the band may be quiet speech and only make it creep.
        if snr < -near {
            self.floor_db += snr * 0.5;
        } else if snr < near {
            self.floor_db += snr * if snr < 0.0 { 0.1 } else { 0.03 };
            self.dev_db += (libm::fabsf(snr) - self.dev_db) * 0.05;
            self.noise_pg_db += (pg_db - self.noise_pg_db) * 0.05;
        } else {
            self.floor_db += 0.01;
        }
        self.floor_db = self.floor_db.max(floor_min);
        self.level_db = level_db;
        self.pg_db = pg_db;
        self.frame_active = active;
        self.frame_speech_like = speech_like;

        if active {
            self.active_ms += FRAME_MS;
            self.silence_ms = 0;
        } else {
            self.active_ms = self.active_ms.saturating_sub(FRAME_MS);
            self.silence_ms = self.silence_ms.saturating_add(FRAME_MS);
        }
        if !self.speech {
            if self.active_ms >= u32::from(self.cfg.min_speech_ms) {
                self.speech = true;
                return Some(VadEvent::SpeechStart);
            }
        } else if self.silence_ms >= u32::from(self.cfg.hangover_ms) {
            self.speech = false;
            self.active_ms = 0;
            return Some(VadEvent::SpeechEnd);
        }
        None
    }
}

/// Gain of a 4th-order linear predictor in dB: 0 for white noise, large for tonal or strongly
/// coloured signals. It is the inverse of the spectral flatness as far as four poles can see.
fn prediction_gain_db(r: &[f32; LAGS]) -> f32 {
    // A noise floor of -40 dB keeps the recursion stable and bounds the result.
    let r0 = r[0] * 1.0001 + 1e-3;
    let mut e = r0;
    let mut a = [0f32; LAGS];
    for i in 1..LAGS {
        let mut acc = r[i];
        for j in 1..i {
            acc -= a[j] * r[i - j];
        }
        let k = acc / e;
        let mut next = a;
        next[i] = k;
        for j in 1..i {
            next[j] = a[j] - k * a[i - j];
        }
        a = next;
        e *= 1.0 - k * k;
        if e <= r0 * 1e-4 {
            e = r0 * 1e-4;
            break;
        }
    }
    10.0 * libm::log10f(r0 / e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn events(vad: &mut Vad, x: &[i16], block: usize) -> Vec<(usize, VadEvent)> {
        let mut out = Vec::new();
        for (i, b) in x.chunks(block).enumerate() {
            if let Some(e) = vad.process(b) {
                out.push((i * block, e));
            }
        }
        out
    }

    #[test]
    fn prediction_gain_tells_noise_from_tone() {
        let mut x: u32 = 1;
        let white: Vec<f32> = (0..4000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 8) as f32 / 8_388_608.0 - 1.0
            })
            .collect();
        let tone: Vec<f32> = (0..4000).map(|i| (i as f32 * 0.3).sin()).collect();
        let lags = |s: &[f32]| {
            let mut r = [0f32; LAGS];
            for (k, slot) in r.iter_mut().enumerate() {
                *slot = (k..s.len()).map(|i| s[i] * s[i - k]).sum::<f32>() / s.len() as f32;
            }
            r
        };
        assert!(prediction_gain_db(&lags(&white)) < 0.5);
        let g = prediction_gain_db(&lags(&tone));
        assert!(g > 20.0, "{g}");
        assert_eq!(prediction_gain_db(&[0.0; LAGS]), 0.0);
    }

    #[test]
    fn digital_silence_and_dc_are_not_speech() {
        let mut vad = Vad::new(16_000, VadConfig::default());
        assert!(events(&mut vad, &vec![0i16; 32_000], 320).is_empty());
        assert!(
            events(&mut vad, &vec![12_000i16; 32_000], 320)
                .iter()
                .all(|(_, e)| *e == VadEvent::SpeechEnd),
            "a DC step is at most a click"
        );
        assert!(!vad.is_speech());
        assert!(vad.noise_floor() < 80);
    }

    #[test]
    fn a_tone_burst_is_detected_with_the_configured_timing() {
        let cfg = VadConfig {
            min_speech_ms: 100,
            hangover_ms: 300,
            ..VadConfig::default()
        };
        for rate in [8000u32, 16_000, 24_000, 48_000] {
            let mut vad = Vad::new(rate, cfg);
            let r = rate as usize;
            let mut x = vec![0i16; r];
            x.extend((0..r).map(|i| {
                (6000.0
                    * (i as f64 * 300.0 * std::f64::consts::TAU / rate as f64).sin()
                    * (1.0 + 0.5 * (i as f64 * 8.0 / rate as f64).sin())) as i16
            }));
            x.extend(vec![0i16; r]);
            let ev = events(&mut vad, &x, r / 100);
            assert_eq!(ev.len(), 2, "{rate}: {ev:?}");
            let (start, end) = (ev[0].0 * 1000 / r, ev[1].0 * 1000 / r);
            assert_eq!(
                (ev[0].1, ev[1].1),
                (VadEvent::SpeechStart, VadEvent::SpeechEnd)
            );
            assert!(
                (1080..=1140).contains(&start),
                "{rate}: start at {start} ms"
            );
            assert!((2280..=2340).contains(&end), "{rate}: end at {end} ms");
        }
    }

    #[test]
    fn block_size_does_not_change_the_decisions() {
        let u = crate::synth::speech(16_000, 5, 4, 2500, 400, 800);
        let mut reference = None;
        for block in [1usize, 160, 320, 333] {
            let mut vad = Vad::new(16_000, VadConfig::default());
            let mut speech_samples = 0usize;
            for b in u.samples.chunks(block) {
                vad.process(b);
                if vad.is_speech() {
                    speech_samples += b.len();
                }
            }
            let ms = speech_samples / 16;
            let r = *reference.get_or_insert(ms);
            assert!(ms.abs_diff(r) <= 25, "block {block}: {ms} ms vs {r} ms");
            assert!(ms > 300);
        }
    }

    #[test]
    fn reset_and_presets() {
        let mut vad = Vad::new(24_000, VadConfig::barge_in());
        vad.process(&[3000i16; 100]);
        vad.reset();
        assert_eq!(vad.frame_len, 480);
        assert_eq!(vad.count, 0);
        assert!(VadConfig::dictation().hangover_ms > VadConfig::default().hangover_ms);
        vad.set_config(VadConfig::dictation());
        assert_eq!(vad.config().hangover_ms, 800);
        assert!(!vad.frame_active());
        let _ = vad.snr_db();
    }
}
