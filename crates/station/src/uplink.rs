//! The level of what the conversations get from the microphone (dictation, calls, the speech
//! behind the wake phrase that a call takes over).
//!
//! The microphone path has no gain of its own, and its level falls with the distance: on the
//! Core2 speech is around -26 dBFS close to the microphone, -45 to -50 dBFS at 30 cm and
//! -55 to -60 dBFS at a metre (a quiet room's noise: below -70). The realtime service's voice
//! detection opened for speech at -25 dBFS and not at -35 dBFS (measured in calls,
//! 2026-12-09): a caller who leans back is no longer heard — the level meter moves, no
//! transcript comes, the dialogue stops.
//!
//! So what is sent is brought to a normal level: `audiokit`'s AGC towards -21 dBFS, with two
//! limits taken from the room's noise floor — the quietest 20 ms of the last one and a half
//! seconds (speech has such moments between its words, a fan does not; a room that gets
//! louder is noticed within that time, one that gets quieter at once):
//!
//! * the gain is raised only by blocks that stand 6 dB above the noise (speech, not the room);
//! * it never exceeds what keeps the noise floor at [`NOISE_CEILING_RMS`] (-45 dBFS): next to
//!   a fan the gain stays small, and the noise is not turned into something a voice detector
//!   takes for speech; in a quiet room it reaches [`MAX_GAIN_DB`].
//!
//! Peaks are soft-limited by the AGC. The wake-word detector does not see any of this: it
//! reads the microphone itself.

use audiokit::dynamics::{Agc, AgcConfig};

/// Largest gain: speech from a metre or two (-56 dBFS) reaches -26 dBFS.
pub const MAX_GAIN_DB: f32 = 30.0;
/// What a stream starts with, before anything is known about the speaker.
pub const START_GAIN_DB: f32 = 18.0;
/// The noise floor is never raised above this RMS (-45 dBFS).
pub const NOISE_CEILING_RMS: f32 = 184.0;

/// Hardware bring-up: leave the samples as they are (the firmware's console `uplink off`), to
/// measure what the level control is worth.
#[cfg(feature = "bringup")]
pub static BYPASS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The level control of one microphone stream after the other (the noise estimate and the
/// gain carry over from one turn of a call to the next).
pub struct Uplink {
    rate: u32,
    agc: Agc,
    /// Sum of squares and count of the 20 ms frame being collected.
    frame: (u64, u32),
    /// The quietest frame (RMS) of each of the last [`WINDOWS`] windows of [`WINDOW_FRAMES`]
    /// frames; the last one is the window being collected.
    quietest: [u16; WINDOWS],
    frames: u32,
}

/// A 20 ms frame quieter than this (−84 dBFS) is silence, not the room (no microphone's room
/// is that quiet; the Core2's quietest is about −76 dBFS).
const SILENT_RMS: u16 = 2;
/// The noise floor is the quietest 20 ms frame of the last 8 x 200 ms.
const WINDOWS: usize = 8;
const WINDOW_FRAMES: u32 = 10;

impl Uplink {
    pub fn new(rate: u32) -> Self {
        let mut agc = Agc::new(
            rate,
            AgcConfig {
                max_gain_db: MAX_GAIN_DB,
                min_gain_db: 0.0,
                // (up: fast enough that a sentence is not over before it is loud; only blocks
                // above the gate count, so pauses do not pump the room up)
                release_db_per_s: 15.0,
                ..AgcConfig::default()
            },
        );
        agc.set_gain_db(START_GAIN_DB);
        Self {
            rate,
            agc,
            frame: (0, 0),
            quietest: [u16::MAX; WINDOWS],
            frames: 0,
        }
    }

    /// The sample rate this was made for.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The gain in dB right now (for the log).
    pub fn gain_db(&self) -> f32 {
        self.agc.gain_db()
    }

    /// The noise floor as an RMS amplitude, as estimated right now (0: nothing heard yet).
    pub fn noise_floor(&self) -> u16 {
        match self.quietest.iter().copied().min() {
            Some(u16::MAX) | None => 0,
            Some(floor) => floor,
        }
    }

    /// Follow the room: the quietest 20 ms frame of the last 1.6 s.
    fn listen(&mut self, pcm: &[i16]) {
        let frame_len = (self.rate / 50).max(1);
        for &s in pcm {
            self.frame.0 += (i64::from(s) * i64::from(s)) as u64;
            self.frame.1 += 1;
            if self.frame.1 < frame_len {
                continue;
            }
            let rms = libm::sqrtf((self.frame.0 / u64::from(frame_len)) as f32) as u16;
            let silent = rms < SILENT_RMS;
            self.frame = (0, 0);
            let last = WINDOWS - 1;
            // (digital silence is not the room: a microphone muted while it starts, or the
            // echo control of a full-duplex board shutting out the bot's echo; taken for the
            // noise floor, it would let the gain rise to its maximum and lift the room's
            // noise, and what is left of the echo, to the level of speech. Nor is what an echo
            // canceller makes of it, a few LSBs: measured on the Waveshare board, a frame of
            // RMS 0.2 after the muted start raised the gain to 30 dB and the room to −25 dBFS)
            if !silent {
                self.quietest[last] = self.quietest[last].min(rms);
            }
            self.frames += 1;
            if self.frames.is_multiple_of(WINDOW_FRAMES) {
                self.quietest.copy_within(1.., 0);
                self.quietest[last] = u16::MAX;
            }
        }
    }

    /// Bring a block of microphone samples (any length up to 30 ms) to the level that is sent.
    pub fn process(&mut self, pcm: &mut [i16]) {
        #[cfg(feature = "bringup")]
        if BYPASS.load(core::sync::atomic::Ordering::Relaxed) {
            return;
        }
        self.listen(pcm);
        let floor = f32::from(self.noise_floor().max(1));
        let cap_db = (20.0 * libm::log10f(NOISE_CEILING_RMS / floor)).clamp(0.0, MAX_GAIN_DB);
        self.agc
            .set_limits(cap_db, (floor * 2.0).min(30_000.0) as u16);
        self.agc.process(pcm);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiokit::level::db_to_ratio;

    const RATE: u32 = 16_000;

    /// Deterministic noise of the given RMS.
    fn noise(n: usize, rms: f32, seed: u32) -> Vec<i16> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                // uniform in -1..1 has an RMS of 0.577
                ((x as f32 / u32::MAX as f32 * 2.0 - 1.0) * rms / 0.577) as i16
            })
            .collect()
    }

    /// Syllables: 150 ms of a 300 Hz tone with harmonics, 100 ms of nothing, at the given RMS
    /// while it sounds.
    fn syllables(n: usize, rms: f32) -> Vec<i16> {
        (0..n)
            .map(|i| {
                if i % 4000 >= 2400 {
                    return 0;
                }
                let t = i as f32 / RATE as f32;
                let s = libm::sinf(core::f32::consts::TAU * 300.0 * t)
                    + 0.5 * libm::sinf(core::f32::consts::TAU * 900.0 * t)
                    + 0.3 * libm::sinf(core::f32::consts::TAU * 2100.0 * t);
                // (the sum's RMS is 0.82)
                (s * rms / 0.82) as i16
            })
            .collect()
    }

    fn rms(x: &[i16]) -> f32 {
        libm::sqrtf(x.iter().map(|&s| (s as f32) * (s as f32)).sum::<f32>() / x.len().max(1) as f32)
    }

    /// Run `pcm` through in 20 ms blocks; returns the output.
    fn run(up: &mut Uplink, pcm: &[i16]) -> Vec<i16> {
        let mut out = pcm.to_vec();
        for block in out.chunks_mut(320) {
            up.process(block);
        }
        out
    }

    fn mix(a: &[i16], b: &[i16]) -> Vec<i16> {
        a.iter().zip(b).map(|(x, y)| x.saturating_add(*y)).collect()
    }

    #[test]
    fn speech_from_across_a_quiet_room_reaches_a_level_a_voice_detector_hears() {
        // the room at -76 dBFS, a second of it, then speech at -56 dBFS for four seconds
        let n = 5 * RATE as usize;
        let room = noise(n, 5.0, 1);
        let mut speech = vec![0i16; RATE as usize];
        speech.extend(syllables(n - RATE as usize, 52.0));
        let mut up = Uplink::new(RATE);
        let out = run(&mut up, &mix(&room, &speech));
        // the sounding part of the last second's syllables
        let voiced: Vec<i16> = (4 * RATE as usize..n)
            .filter(|i| (i - RATE as usize) % 4000 < 2400)
            .map(|i| out[i])
            .collect();
        let level = rms(&voiced);
        // (-31 dBFS or more: 25 dB up)
        assert!(
            level > 900.0,
            "speech at {level} RMS after four seconds (gain {} dB)",
            up.gain_db()
        );
        // and it was loud enough early: within the first second of speech -32 dBFS
        let early: Vec<i16> = (RATE as usize + 8000..2 * RATE as usize)
            .filter(|i| (i - RATE as usize) % 4000 < 2400)
            .map(|i| out[i])
            .collect();
        assert!(
            rms(&early) > 600.0,
            "{} RMS in the first second",
            rms(&early)
        );
        assert!(up.gain_db() > 24.0, "gain {} dB", up.gain_db());
    }

    #[test]
    fn a_fan_next_to_the_microphone_is_not_turned_into_speech() {
        // -50 dBFS of noise and nobody speaking, for ten seconds
        let room = noise(10 * RATE as usize, 100.0, 7);
        let mut up = Uplink::new(RATE);
        let out = run(&mut up, &room);
        let late = rms(&out[5 * RATE as usize..]);
        assert!(
            late < NOISE_CEILING_RMS * 1.25,
            "the noise is at {late} RMS (gain {} dB)",
            up.gain_db()
        );
        // speech 14 dB above that fan still gains what the ceiling allows
        let n = 4 * RATE as usize;
        let out = run(&mut up, &mix(&noise(n, 100.0, 9), &syllables(n, 500.0)));
        let voiced: Vec<i16> = (2 * RATE as usize..n)
            .filter(|i| i % 4000 < 2400)
            .map(|i| out[i])
            .collect();
        assert!(rms(&voiced) > 700.0, "{}", rms(&voiced));
    }

    /// A full-duplex board's start (measured on the Waveshare board): the microphone muted
    /// while it settles, which the echo canceller turns into a few LSBs, not exact zeros; then
    /// the room (−55 dBFS). The near-silence is not the room: the gain stays where the room
    /// remains below the ceiling, and nothing reaches the level of speech.
    #[test]
    fn a_few_lsbs_after_a_muted_start_are_not_the_room() {
        let mut start = vec![0i16; 2 * 320];
        start.extend((0..320).map(|i| [0, 1, 0, -1][i % 4]));
        start.extend(noise(3 * RATE as usize, 58.0, 11));
        let mut up = Uplink::new(RATE);
        let out = run(&mut up, &start);
        // (the room may start at the starting gain; it must not be raised above it, and it
        // ends at the ceiling)
        let start_level = 58.0 * db_to_ratio(START_GAIN_DB);
        let worst = out[960..].chunks(320).map(rms).fold(0.0, f32::max);
        let late = rms(&out[2 * RATE as usize..]);
        assert!(
            worst < start_level * 1.3 && late < NOISE_CEILING_RMS * 1.4,
            "the room was lifted to {worst} RMS, {late} at the end (gain {} dB)",
            up.gain_db()
        );
    }

    #[test]
    fn a_room_that_gets_loud_is_not_pumped_up() {
        // a quiet room and a quiet speaker: the gain is at its limit ...
        let n = 3 * RATE as usize;
        let mut up = Uplink::new(RATE);
        run(&mut up, &mix(&noise(n, 5.0, 1), &syllables(n, 52.0)));
        assert!(up.gain_db() > 24.0, "gain {} dB", up.gain_db());
        // ... then a fan is switched on (-50 dBFS): within two seconds it is at the ceiling
        let out = run(&mut up, &noise(4 * RATE as usize, 100.0, 5));
        let late = rms(&out[2 * RATE as usize..]);
        assert!(
            late < NOISE_CEILING_RMS * 1.4,
            "the fan is at {late} RMS two seconds on (gain {} dB)",
            up.gain_db()
        );
    }

    #[test]
    fn a_speaker_close_to_the_microphone_is_turned_down_and_does_not_clip() {
        let n = 3 * RATE as usize;
        let mut up = Uplink::new(RATE);
        let out = run(&mut up, &mix(&noise(n, 5.0, 3), &syllables(n, 6000.0)));
        let peak = out.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak <= 29_500, "peak {peak}");
        let voiced: Vec<i16> = (RATE as usize..n)
            .filter(|i| i % 4000 < 2400)
            .map(|i| out[i])
            .collect();
        let level = rms(&voiced);
        assert!(
            (2000.0..8000.0).contains(&level),
            "{level} RMS (gain {} dB)",
            up.gain_db()
        );
    }
}
