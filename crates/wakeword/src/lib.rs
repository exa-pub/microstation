//! On-device wake-word detector for **"Hey, Grok"**.
//!
//! 16 kHz mono PCM in, at most one [`Detection`] out per utterance of the phrase. No heap, no
//! dependencies, no floating point; the weights are `static` data (flash on the ESP32). See the
//! crate README for the model, the measured accuracy and the integration contract.
//!
//! ```
//! use wakeword::{Config, Detector};
//!
//! let mut det = Detector::new(Config::default());
//! let chunk = [0i16; 512]; // from the microphone, any chunk size
//! if let Some(hit) = det.push(&chunk) {
//!     // start the call; `hit.score` is 0..=255
//!     let _ = hit;
//! }
//! ```
#![cfg_attr(not(any(test, feature = "std")), no_std)]
// No unsafe code. The one exception is the `link_section` attribute that the `ram-hot` and
// `ram-tables` features put on the hot loops and the tables (the compiler counts a section
// override as unsafe).
#![cfg_attr(
    not(any(feature = "ram-hot", feature = "ram-tables")),
    forbid(unsafe_code)
)]
#![cfg_attr(any(feature = "ram-hot", feature = "ram-tables"), deny(unsafe_code))]
#![warn(missing_docs)]

mod frontend;
mod net;
mod tables;

pub mod models;

pub use frontend::{FrameInfo, Frontend, FRAME, HOP, N_MEL, SAMPLE_RATE};
pub use net::VERIFIER_STATE;
pub use net::{
    Model, ModelError, NetState, OperatingPoints, MAX_BATCH, MAX_BLOCKS, MAX_CHANNELS, MAX_STATE,
};

use tables::SIGMOID;

/// Named operating points. The thresholds behind them are stored with the model by the trainer
/// (see the evaluation report for the false-accept and false-reject rates of each).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Sensitivity {
    /// Lowest threshold: fewest misses, most false accepts (with the built-in models about one
    /// per hour of speech in the room). Meant for use with a second check of every trigger,
    /// e.g. cloud speech-to-text on the last two seconds.
    Relaxed,
    /// The trainer's recommended point when a detection acts directly (about one false accept
    /// per five to ten hours of speech).
    #[default]
    Default,
    /// Highest threshold: for rooms with a TV or radio playing.
    Strict,
}

/// The gate that keeps the network asleep while nothing stands out from the background.
///
/// It looks at the feature vector the front-end produces anyway: each feature is the level of a
/// mel channel above its own running mean, so "something is happening" means that a few channels
/// are well above their recent average. Stationary noise of any level keeps the gate closed;
/// speech, music and sound events open it. When it opens, the network restarts from its zero
/// state and is first replayed the last 1.9 s of features (a few steps per frame until it has
/// caught up). That covers the network's whole receptive field, so from the moment the gate opens
/// the scores are the same as without a gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateConfig {
    /// `false`: the network runs on every frame.
    pub enabled: bool,
    /// A channel counts as active when its feature is at least this (units of 0.376 dB above the
    /// channel's running mean; 16 = 6 dB).
    pub open_feat: i8,
    /// Number of active channels (of 32) that opens the gate.
    pub min_channels: u8,
    /// Frames (20 ms each) the gate stays open after the last active frame.
    pub hang_frames: u16,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            open_feat: 16,
            min_channels: 3,
            hang_frames: 50,
        }
    }
}

/// Detector configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Which of the model's thresholds to use.
    pub sensitivity: Sensitivity,
    /// Overrides the preset threshold (score 1..=255) when set, e.g. from a calibration run.
    pub threshold: Option<u8>,
    /// Minimum time between two detections, in milliseconds.
    pub refractory_ms: u16,
    /// Network steps (40 ms each) collected before the network runs, 1..=4. A batch reads each
    /// layer's weights from flash once instead of once per step, which is most of the cost when
    /// the flash cache is contended; it delays a detection by up to `(batch_steps - 1) * 40` ms
    /// and makes the work arrive in bursts. Scores do not depend on it.
    pub batch_steps: u8,
    /// The energy gate.
    pub gate: GateConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sensitivity: Sensitivity::Default,
            threshold: None,
            refractory_ms: 1500,
            batch_steps: 2,
            gate: GateConfig::default(),
        }
    }
}

/// A detected wake phrase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detection {
    /// Smoothed score that crossed the threshold, 0..=255 (255 = certain).
    pub score: u8,
    /// The threshold in force.
    pub threshold: u8,
    /// Position in the stream, in samples since construction or the last reset, of the end of
    /// the feature frame on which the score crossed the threshold. The phrase ended roughly
    /// 50..250 ms before this point. (The detection itself is reported up to
    /// `(batch_steps - 1) * 40` ms of audio later.)
    pub position: u64,
}

/// How often the network had to run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GateStats {
    /// Feature frames since construction or [`Detector::clear_stats`].
    pub frames: u32,
    /// Of those, frames on which the gate was open (frames fed to the network, not counting
    /// the pre-roll replayed when the gate opens).
    pub open_frames: u32,
    /// Times the gate went from closed to open.
    pub openings: u32,
}

impl GateStats {
    /// Fraction of time the network ran, in percent.
    pub fn duty_percent(&self) -> u32 {
        if self.frames == 0 {
            0
        } else {
            (self.open_frames as u64 * 100 / self.frames as u64) as u32
        }
    }
}

/// One point of the score trace. Exactly one is produced per feature frame (20 ms), in frame
/// order; with batching they arrive in bursts, a little after the audio they describe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trace {
    /// Frame number since construction or reset.
    pub frame: u32,
    /// Input level, Q8 log2 units (see [`FrameInfo::level_q8`]).
    pub level_q8: i32,
    /// Number of mel channels that are active by the gate's criterion on this frame.
    pub active_channels: u8,
    /// Whether the gate was open on this frame.
    pub gate_open: bool,
    /// Raw network output for this frame as a probability 0..=255, if a network step ended here.
    pub raw: Option<u8>,
    /// Smoothed score after this frame: what is compared against the threshold.
    pub score: u8,
}

/// Feature frames remembered for replay when the gate opens: 1.9 s, which covers the receptive
/// field of the shipped models (1.8 s). A gated detector therefore produces the same scores as
/// an ungated one for every frame on which the gate is open.
pub const HISTORY: usize = 96;

/// The streaming detector. About 11.5 kB, all inline (place it in a `static` or a `Box`; it does
/// not allocate). Feed it every microphone sample while listening; call [`Detector::reset`]
/// after any gap in the audio.
#[derive(Clone)]
pub struct Detector {
    cfg: Config,
    model: Model,
    fe: Frontend,
    net: NetState,
    threshold: u8,
    smooth: u8,
    batch_frames: u8,
    replay_frames: u8,
    /// Last raw probabilities, newest at index 0.
    recent: [u8; 4],
    score: u8,
    armed: bool,
    /// Frames since the last detection (saturating).
    since_fire: u32,
    /// Frames produced by the front-end since reset.
    frame: u64,
    // gate
    hang: u16,
    open: bool,
    /// Ring of the last `HISTORY` frames (features, level, active channels); `h_next` is where
    /// the next frame goes, `h_len` how many are valid.
    h_feat: [[i8; N_MEL]; HISTORY],
    h_level: [i16; HISTORY],
    h_active: [u8; HISTORY],
    h_next: u8,
    h_len: u8,
    /// The newest `pending` frames of the ring have not been through the network yet.
    pending: u8,
    /// Of the pending frames, the oldest `replay` are history replayed after the gate opened
    /// (already traced, and never a reason to fire).
    replay: u8,
    stats: GateStats,
}

/// Frames after the firing frame that a verifier window may include (as available).
const LOOKAHEAD: u64 = 4;

/// State for one run of a [`Verifier`]: 16 kB, needed only while it runs (it may live in PSRAM
/// or be shared with other scratch memory).
pub type VerifierState = NetState<VERIFIER_STATE>;

/// The second stage: a larger network that looks once at the last 1.9 s of features when the
/// always-on detector reports a candidate, and gives its own score.
///
/// ```ignore
/// let verifier = Verifier::new(models::VERIFIER)?;
/// let mut det = Detector::new(Config { threshold: Some(verifier.candidate_threshold()), ..Config::default() });
/// if let Some(candidate) = det.push(chunk) {
///     let mut window = [[0i8; N_MEL]; HISTORY];
///     let n = det.candidate(&candidate, &mut window);        // cheap: copy 3 kB right away
///     // ... possibly on another task:
///     let score = verifier.score(&mut state, &window[..n]);  // tens to hundreds of ms
///     if score >= verifier.threshold(Sensitivity::Default) { /* start the call */ }
/// }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Verifier {
    model: Model,
}

impl Verifier {
    /// Parses a verifier container (e.g. [`models::VERIFIER`]).
    pub fn new(blob: &'static [u8]) -> Result<Self, ModelError> {
        Model::parse_verifier(blob).map(|model| Self { model })
    }

    /// The network.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// The stage-1 threshold this verifier was trained and calibrated behind: use it as
    /// `Config::threshold` of the [`Detector`].
    pub fn candidate_threshold(&self) -> u8 {
        self.model.candidate_threshold().max(1)
    }

    /// The verifier's own score threshold for a preset.
    pub fn threshold(&self, sensitivity: Sensitivity) -> u8 {
        let t = self.model.operating_points().thresholds;
        match sensitivity {
            Sensitivity::Relaxed => t[0],
            Sensitivity::Default => t[1],
            Sensitivity::Strict => t[2],
        }
    }

    /// Runs the verifier over a candidate window (from [`Detector::candidate`], oldest frame
    /// first, at most [`HISTORY`] frames) and returns its score, 0..=255. Blocking; the state
    /// is overwritten.
    pub fn score(&self, st: &mut VerifierState, frames: &[[i8; N_MEL]]) -> u8 {
        st.reset();
        let frames = &frames[frames.len().saturating_sub(HISTORY)..];
        let chunk = MAX_BATCH * self.model.stride();
        let mut logits = [0i8; MAX_BATCH];
        let mut last = -128i8;
        // A short history is padded with frames "at the mean" in front, as in training.
        let zeros = [[0i8; N_MEL]; MAX_BATCH * 4];
        let mut pad = HISTORY - frames.len();
        while pad > 0 {
            let n = pad.min(chunk);
            let k = self.model.feed(st, &zeros[..n], &mut logits);
            if k > 0 {
                last = logits[k - 1];
            }
            pad -= n;
        }
        for part in frames.chunks(chunk) {
            let k = self.model.feed(st, part, &mut logits);
            if k > 0 {
                last = logits[k - 1];
            }
        }
        SIGMOID[(last as i32 + 128) as usize]
    }
}

impl Detector {
    /// A detector with the built-in model ([`models::DEFAULT`]).
    pub fn new(cfg: Config) -> Self {
        match Model::parse(models::DEFAULT) {
            Ok(m) => Self::with_model(m, cfg),
            // The built-in blob is checked by the crate's tests; this cannot happen.
            Err(_) => panic!("built-in wake-word model is invalid"),
        }
    }

    /// A detector with another model, e.g. one of the other sizes in [`models`].
    pub fn with_model(model: Model, cfg: Config) -> Self {
        let mut d = Self {
            cfg,
            model,
            fe: Frontend::new(),
            net: NetState::new(),
            threshold: 255,
            smooth: model.operating_points().smooth.clamp(1, 4),
            batch_frames: 2,
            // The receptive field of the oldest step that enters the smoothed score, plus the
            // frames the stride alignment may drop: then the first score after an opening equals
            // the ungated one exactly (with the round-3 output scale the background score is no
            // longer a flat zero, which is what used to hide a shortfall of one step here).
            replay_frames: (model.receptive_frames()
                + model.stride() * model.operating_points().smooth.clamp(1, 4) as usize
                - 1)
            .min(HISTORY - 1) as u8,
            recent: [0; 4],
            score: 0,
            armed: true,
            since_fire: u32::MAX,
            frame: 0,
            hang: 0,
            open: false,
            h_feat: [[0; N_MEL]; HISTORY],
            h_level: [0; HISTORY],
            h_active: [0; HISTORY],
            h_next: 0,
            h_len: 0,
            pending: 0,
            replay: 0,
            stats: GateStats::default(),
        };
        d.set_config(cfg);
        d
    }

    /// Changes sensitivity, threshold override, refractory time, batching or gate settings on
    /// the fly.
    pub fn set_config(&mut self, cfg: Config) {
        self.cfg = cfg;
        let ops = self.model.operating_points();
        let preset = match cfg.sensitivity {
            Sensitivity::Relaxed => ops.thresholds[0],
            Sensitivity::Default => ops.thresholds[1],
            Sensitivity::Strict => ops.thresholds[2],
        };
        self.threshold = cfg.threshold.unwrap_or(preset).max(1);
        self.batch_frames =
            (cfg.batch_steps.clamp(1, MAX_BATCH as u8) as usize * self.model.stride()) as u8;
    }

    /// The configuration in force.
    pub fn config(&self) -> Config {
        self.cfg
    }

    /// The model in use.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// The score threshold in force (1..=255).
    pub fn threshold(&self) -> u8 {
        self.threshold
    }

    /// Forgets all audio history: call it when listening resumes after a pause (speaker
    /// playback on half-duplex boards, a call, dictation). The detector needs about 0.5 s of
    /// audio before it can fire again; statistics are kept.
    pub fn reset(&mut self) {
        self.fe.reset();
        self.net.reset();
        self.recent = [0; 4];
        self.score = 0;
        self.armed = true;
        self.since_fire = u32::MAX;
        self.frame = 0;
        self.hang = 0;
        self.open = false;
        self.h_next = 0;
        self.h_len = 0;
        self.pending = 0;
        self.replay = 0;
    }

    /// Copies the feature window of a candidate for a [`Verifier`]: the frames up to shortly
    /// after the one on which `detection` fired, oldest first. Call it right after the `push`
    /// that returned the detection (the ring keeps only the last 1.9 s). Returns the number of
    /// frames written.
    pub fn candidate(&self, detection: &Detection, out: &mut [[i8; N_MEL]; HISTORY]) -> usize {
        let fired = (detection.position / HOP as u64).wrapping_sub(1);
        let newest = self.frame.wrapping_sub(1);
        let end = newest.min(fired + LOOKAHEAD);
        let skip = newest.wrapping_sub(end) as usize;
        let have = self.h_len as usize;
        if self.frame == 0 || skip >= have {
            return 0;
        }
        let n = have - skip;
        for (i, o) in out[..n].iter_mut().enumerate() {
            // out[i] is the frame (n - 1 - i) + skip steps back from the newest
            let back = n - 1 - i + skip;
            *o = self.h_feat[(self.h_next as usize + 2 * HISTORY - 1 - back) % HISTORY];
        }
        n
    }

    /// The smoothed score after the most recent network step (0..=255).
    pub fn last_score(&self) -> u8 {
        self.score
    }

    /// Gate statistics.
    pub fn gate_stats(&self) -> GateStats {
        self.stats
    }

    /// Zeroes the gate statistics.
    pub fn clear_stats(&mut self) {
        self.stats = GateStats::default();
    }

    /// Feeds microphone samples (16 kHz mono, any chunk length). Returns the first detection
    /// that fired inside this chunk, if any.
    pub fn push(&mut self, samples: &[i16]) -> Option<Detection> {
        self.push_traced(samples, |_| {})
    }

    /// Like [`Detector::push`], and calls `trace` once per feature frame with the level, gate
    /// state and scores: the debug hook for score plots and calibration.
    pub fn push_traced(
        &mut self,
        mut samples: &[i16],
        mut trace: impl FnMut(&Trace),
    ) -> Option<Detection> {
        let mut hit = None;
        let mut feat = [0i8; N_MEL];
        while !samples.is_empty() {
            let (used, info) = self.fe.push(samples, &mut feat);
            samples = &samples[used..];
            if let Some(info) = info {
                self.on_frame(&feat, info, &mut trace, &mut hit);
                self.frame += 1;
            }
        }
        hit
    }

    /// Runs the network on whatever frames are still waiting for a full batch (end of a
    /// recording). Not needed in continuous operation.
    pub fn flush_traced(&mut self, mut trace: impl FnMut(&Trace)) -> Option<Detection> {
        let mut hit = None;
        self.finish_pending(self.frame.wrapping_sub(1), &mut trace, &mut hit);
        hit
    }

    fn on_frame(
        &mut self,
        feat: &[i8; N_MEL],
        info: FrameInfo,
        trace: &mut impl FnMut(&Trace),
        hit: &mut Option<Detection>,
    ) {
        self.stats.frames = self.stats.frames.wrapping_add(1);
        let gate = self.cfg.gate;
        let active = feat.iter().filter(|&&f| f >= gate.open_feat).count() as u8;
        let open = if gate.enabled {
            if active >= gate.min_channels {
                self.hang = gate.hang_frames;
            } else if self.hang > 0 {
                self.hang -= 1;
            }
            active >= gate.min_channels || self.hang > 0
        } else {
            true
        };
        if !open && self.open {
            // Closing: finish the steps that are complete, so that the scores do not depend on
            // the batch size.
            self.finish_pending(self.frame.wrapping_sub(1), trace, hit);
            self.recent = [0; 4];
            self.score = 0;
            self.open = false;
        }
        if open && !self.open {
            // Opening: restart the network and replay the history, so that it is in the state
            // it would have without a gate.
            self.stats.openings = self.stats.openings.wrapping_add(1);
            self.net.reset();
            self.recent = [0; 4];
            let mut replay = self.h_len.min(self.replay_frames) as u64;
            // Start on a frame number that is a multiple of the stride, as the ungated network
            // does: then the two produce identical scores, not just equivalent ones.
            let off = (self.frame - replay) % self.model.stride() as u64;
            if off != 0 {
                replay = replay.saturating_sub(self.model.stride() as u64 - off);
            }
            self.replay = replay as u8;
            self.pending = self.replay;
            self.open = true;
        }
        // Remember the frame.
        let at = self.h_next as usize;
        self.h_feat[at] = *feat;
        self.h_level[at] = info.level_q8.clamp(0, i16::MAX as i32) as i16;
        self.h_active[at] = active;
        self.h_next = ((at + 1) % HISTORY) as u8;
        self.h_len = (self.h_len + 1).min(HISTORY as u8);
        if open {
            self.stats.open_frames = self.stats.open_frames.wrapping_add(1);
            self.pending += 1;
            if self.pending >= self.batch_frames {
                self.run_batch(self.frame, trace, hit);
            }
        } else {
            self.since_fire = self.since_fire.saturating_add(1);
            trace(&Trace {
                frame: self.frame as u32,
                level_q8: info.level_q8,
                active_channels: active,
                gate_open: false,
                raw: None,
                score: 0,
            });
        }
    }

    /// Runs up to `MAX_BATCH` network steps on the oldest pending frames; `last` is the frame
    /// number of the newest frame in the ring.
    fn run_batch(
        &mut self,
        last: u64,
        trace: &mut impl FnMut(&Trace),
        hit: &mut Option<Detection>,
    ) {
        let stride = self.model.stride();
        let pending = self.pending as usize;
        let steps = (pending / stride).min(MAX_BATCH);
        let n = steps * stride;
        let start = (self.h_next as usize + HISTORY - pending) % HISTORY;
        let first = n.min(HISTORY - start);
        let mut logits = [0i8; MAX_BATCH];
        let mut got = self.model.feed(
            &mut self.net,
            &self.h_feat[start..start + first],
            &mut logits,
        );
        if first < n {
            // the pending frames wrap around the end of the ring
            let mut more = [0i8; MAX_BATCH];
            let k = self
                .model
                .feed(&mut self.net, &self.h_feat[..n - first], &mut more);
            logits[got..got + k].copy_from_slice(&more[..k]);
            got += k;
        }
        debug_assert_eq!(got, steps);
        let first_frame = last.wrapping_add(1).wrapping_sub(pending as u64);
        for i in 0..n {
            let frame = first_frame.wrapping_add(i as u64);
            let replay = i < self.replay as usize;
            if !replay {
                self.since_fire = self.since_fire.saturating_add(1);
            }
            let mut raw = None;
            if (i + 1) % stride == 0 {
                let fired = self.on_logit(logits[i / stride], !replay);
                raw = Some(self.recent[0]);
                if fired && hit.is_none() {
                    *hit = Some(Detection {
                        score: self.score,
                        threshold: self.threshold,
                        position: (frame + 1) * HOP as u64,
                    });
                }
            }
            if !replay {
                let at = (start + i) % HISTORY;
                trace(&Trace {
                    frame: frame as u32,
                    level_q8: self.h_level[at] as i32,
                    active_channels: self.h_active[at],
                    gate_open: true,
                    raw,
                    score: self.score,
                });
            }
        }
        self.replay = self.replay.saturating_sub(n as u8);
        self.pending -= n as u8;
    }

    /// Runs every complete step that is pending and traces the frames left over (less than one
    /// step); `last` is the frame number of the newest frame in the ring.
    fn finish_pending(
        &mut self,
        last: u64,
        trace: &mut impl FnMut(&Trace),
        hit: &mut Option<Detection>,
    ) {
        if !self.open {
            return;
        }
        while self.pending as usize >= self.model.stride() {
            self.run_batch(last, trace, hit);
        }
        let pending = self.pending as usize;
        let start = (self.h_next as usize + HISTORY - pending) % HISTORY;
        let first_frame = last.wrapping_add(1).wrapping_sub(pending as u64);
        for i in self.replay as usize..pending {
            let at = (start + i) % HISTORY;
            self.since_fire = self.since_fire.saturating_add(1);
            trace(&Trace {
                frame: first_frame.wrapping_add(i as u64) as u32,
                level_q8: self.h_level[at] as i32,
                active_channels: self.h_active[at],
                gate_open: true,
                raw: None,
                score: self.score,
            });
        }
        self.pending = 0;
        self.replay = 0;
    }

    /// Smoothing, threshold, refractory logic for one network output; true if a detection fires.
    /// Replayed history (`live == false`) updates the state but never fires.
    fn on_logit(&mut self, q: i8, live: bool) -> bool {
        let p = SIGMOID[(q as i32 + 128) as usize];
        self.recent.copy_within(0..3, 1);
        self.recent[0] = p;
        let n = self.smooth as usize;
        let sum: u32 = self.recent[..n].iter().map(|&v| v as u32).sum();
        self.score = ((sum + n as u32 / 2) / n as u32) as u8;
        if self.score >= self.threshold {
            if live && self.armed && self.since_fire >= self.cfg.refractory_ms as u32 / 20 {
                self.armed = false;
                self.since_fire = 0;
                return true;
            }
        } else if self.score < self.threshold / 2 {
            self.armed = true;
        }
        false
    }
}
