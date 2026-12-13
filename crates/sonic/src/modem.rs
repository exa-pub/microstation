//! The two acoustic modems and what they share.
//!
//! * [`crate::chime`], the default: a pentatonic chime, two notes of twelve at a time (0.5–2.4
//!   kHz), Reed-Solomon over GF(64); 10.2 s for a 56-byte frame. Pleasant to hear.
//! * [`crate::classic`], the fallback: 64 tones at 1.5–5.4 kHz, four at a time, Reed-Solomon
//!   over GF(256); 5.9 s for 56 bytes. Harsh, but more robust at a distance, in reverberant
//!   rooms and against speech or music. Firmware before the chime speaks only this one.
//!
//! The page plays one of them ([`Modulator`]); the station listens for both at once
//! ([`Receiver`]: the same samples go to both receivers, whichever decodes first wins). The
//! link the station's QR code opens says which modems the station understands
//! ([`crate::url::Invite::modems`]).

use alloc::boxed::Box;

use crate::{chime, classic, Frame};

pub use crate::MAX_FRAME as MAX_PAYLOAD;

/// Sample rate the receivers expect (both modems).
pub const SAMPLE_RATE: u32 = 16_000;

/// One of the two physical layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modem {
    /// The pentatonic chime ([`crate::chime`]): the default.
    Chime,
    /// The classic multi-tone modem ([`crate::classic`]): the fallback, and the only one of
    /// firmware before the chime.
    Classic,
}

impl Modem {
    /// On-air duration in milliseconds of a frame carrying `len` bytes.
    pub fn frame_duration_ms(self, len: usize) -> u32 {
        match self {
            Modem::Chime => chime::frame_duration_ms(len),
            Modem::Classic => classic::frame_duration_ms(len),
        }
    }

    /// The modulator of `payload` at `sample_rate`.
    pub fn modulator(self, payload: &[u8], sample_rate: u32) -> Result<Modulator, ModemError> {
        Ok(match self {
            Modem::Chime => Modulator::Chime(chime::Modulator::new(payload, sample_rate)?),
            Modem::Classic => Modulator::Classic(classic::Modulator::new(payload, sample_rate)?),
        })
    }

    /// A complete frame as 16-bit PCM at `sample_rate`.
    pub fn modulate_i16(self, payload: &[u8], sample_rate: u32) -> Result<alloc::vec::Vec<i16>, ModemError> {
        match self {
            Modem::Chime => chime::modulate_i16(payload, sample_rate),
            Modem::Classic => classic::modulate_i16(payload, sample_rate),
        }
    }
}

/// Modem-level errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModemError {
    /// Payload is empty or longer than [`MAX_PAYLOAD`].
    BadLength,
    /// Unsupported sample rate (must be 8000‥192000 Hz).
    BadSampleRate,
}

impl core::fmt::Display for ModemError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::BadLength => "bad payload length",
            Self::BadSampleRate => "unsupported sample rate",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ModemError {}

/// What a receiver is currently doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RxPhase {
    /// Listening for a preamble.
    Searching,
    /// Preamble found, receiving the header.
    Header,
    /// Receiving data symbols.
    Receiving,
}

/// Snapshot for a UI meter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RxStatus {
    /// Current phase.
    pub phase: RxPhase,
    /// Progress of the frame being received, 0.0 ‥ 1.0 (0 while searching).
    pub progress: f32,
    /// Input level (RMS over the last 30–40 ms) in dB relative to full scale.
    pub level_dbfs: f32,
    /// The input hit full scale during the last half second.
    pub clipping: bool,
    /// Tone-to-noise ratio of the frame in progress (or the last one), dB.
    pub snr_db: f32,
    /// Signal quality 0 ‥ 100 derived from symbol decision confidence
    /// (frame in progress or the last one).
    pub quality: u8,
    /// Number of coarse preamble detections (before verification).
    pub detections: u32,
    /// Number of preambles accepted so far.
    pub syncs: u32,
    /// Number of frames decoded successfully.
    pub frames_ok: u32,
    /// Number of frames that started but could not be decoded.
    pub frames_failed: u32,
}

/// Diagnostics of the last successfully decoded frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameInfo {
    /// The modem the frame came in.
    pub modem: Modem,
    /// Payload length in bytes.
    pub len: u8,
    /// Symbols corrected by the Reed-Solomon decoder.
    pub corrected: u8,
    /// Symbols that were erased before decoding (0 = plain decode).
    pub erased: u8,
    /// True if the frame was recovered by combining it with an earlier failed attempt.
    pub combined: bool,
    /// Mean tone-to-noise ratio, dB.
    pub snr_db: f32,
    /// Estimated sample-clock offset of the transmitter relative to the receiver, ppm.
    pub clock_ppm: i32,
}

/// Streaming modulator of either modem: `f32` samples in `[-0.9, 0.9]` at the requested rate.
// (1.1 KB against 0.7: one lives while a sound is made, a box would only add an allocation)
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum Modulator {
    /// The chime's.
    Chime(chime::Modulator),
    /// The classic modem's.
    Classic(classic::Modulator),
}

impl Modulator {
    /// The default modem's (the chime's) modulator of `payload` (1‥127 bytes).
    pub fn new(payload: &[u8], sample_rate: u32) -> Result<Self, ModemError> {
        Modem::Chime.modulator(payload, sample_rate)
    }

    /// Total number of samples the modulator will produce.
    pub fn total_samples(&self) -> usize {
        match self {
            Modulator::Chime(m) => m.total_samples(),
            Modulator::Classic(m) => m.total_samples(),
        }
    }
}

impl Iterator for Modulator {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        match self {
            Modulator::Chime(m) => m.next(),
            Modulator::Classic(m) => m.next(),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Modulator::Chime(m) => m.size_hint(),
            Modulator::Classic(m) => m.size_hint(),
        }
    }
}

/// Both receivers on the same samples: whichever decodes a frame first delivers it.
///
/// Both receivers live in boxes of their own (their buffers are on the heap anyway): the struct
/// that the owning task keeps (in a future, in internal RAM) is small, and so are the copies made
/// while it is built and moved, on a small task stack. All working memory (~62 KB) is allocated
/// in [`Receiver::new`]; [`Receiver::push`] does not allocate.
pub struct Receiver {
    chime: Box<chime::Receiver>,
    classic: Box<classic::Receiver>,
    /// The receiver whose frame is in progress or came last (the meter's SNR and quality).
    last: Modem,
    /// The modem of the last frame delivered.
    last_ok: Option<Modem>,
    /// A frame decoded in the same chunk as another one: delivered by the next `push`.
    pending: Option<(Frame, Modem)>,
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}

impl Receiver {
    /// Create both receivers (allocates their buffers).
    pub fn new() -> Self {
        // (each built in a frame of its own, popped before the next: their inline parts, 1.4 and
        // 1.7 KB, are on the stack only one at a time)
        #[inline(never)]
        fn chime_rx() -> Box<chime::Receiver> {
            Box::new(chime::Receiver::new())
        }
        #[inline(never)]
        fn classic_rx() -> Box<classic::Receiver> {
            Box::new(classic::Receiver::new())
        }
        Self {
            chime: chime_rx(),
            classic: classic_rx(),
            last: Modem::Chime,
            last_ok: None,
            pending: None,
        }
    }

    /// Restrict the payload lengths both receivers accept (see
    /// [`chime::Receiver::set_allowed_lengths`]).
    pub fn set_allowed_lengths(&mut self, lens: &[u8]) {
        self.chime.set_allowed_lengths(lens);
        self.classic.set_allowed_lengths(lens);
    }

    /// Forget everything (buffered audio, partial frames, counters).
    pub fn reset(&mut self) {
        self.chime.reset();
        self.classic.reset();
        self.last = Modem::Chime;
        self.last_ok = None;
        self.pending = None;
    }

    /// Feed 16 kHz mono PCM (any chunk size) to both receivers. Returns a frame when one has
    /// been decoded (by either) inside this chunk.
    pub fn push(&mut self, pcm: &[i16]) -> Option<Frame> {
        let a = self.chime.push(pcm).map(|f| (f, Modem::Chime));
        let b = self.classic.push(pcm).map(|f| (f, Modem::Classic));
        if self.chime.locked() {
            self.last = Modem::Chime;
        } else if self.classic.locked() {
            self.last = Modem::Classic;
        }
        let mut out = self.pending.take();
        for got in [a, b].into_iter().flatten() {
            if out.is_none() {
                out = Some(got);
            } else {
                self.pending = Some(got);
            }
        }
        let (frame, modem) = out?;
        self.last = modem;
        self.last_ok = Some(modem);
        Some(frame)
    }

    /// Meter values for the UI: the phase, progress, SNR and quality of whichever receiver has
    /// locked on (the one further on if both have), the counters of both together.
    pub fn status(&self) -> RxStatus {
        let (c, k) = (self.chime.status(), self.classic.status());
        let ahead = |s: &RxStatus| (s.phase, (s.progress * 1e4) as u32);
        let pick = match ahead(&k).cmp(&ahead(&c)) {
            core::cmp::Ordering::Greater => k,
            core::cmp::Ordering::Equal if self.last == Modem::Classic => k,
            _ => c,
        };
        RxStatus {
            level_dbfs: c.level_dbfs,
            clipping: c.clipping || k.clipping,
            detections: c.detections + k.detections,
            syncs: c.syncs + k.syncs,
            frames_ok: c.frames_ok + k.frames_ok,
            frames_failed: c.frames_failed + k.frames_failed,
            ..pick
        }
    }

    /// Diagnostics of the last frame delivered (its [`FrameInfo::modem`] says which).
    pub fn last_frame_info(&self) -> Option<FrameInfo> {
        match self.last_ok? {
            Modem::Chime => self.chime.last_frame_info(),
            Modem::Classic => self.classic.last_frame_info(),
        }
    }

    /// The chime's receiver (diagnostics).
    pub fn chime(&self) -> &chime::Receiver {
        &self.chime
    }

    /// The classic receiver (diagnostics).
    pub fn classic(&self) -> &classic::Receiver {
        &self.classic
    }

    /// Total number of samples consumed so far.
    pub fn samples_seen(&self) -> u64 {
        self.chime.samples_seen()
    }
}
