//! One decoder for speech clips (`TextToSpeech` answers, played files): WAV, and MP3 with the
//! `mp3` feature.
//!
//! The format is sniffed from the first bytes (`RIFF` = WAV, anything else is searched for MPEG
//! audio frames after skipping an ID3v2 tag), so the caller can stream the clip straight out of
//! a protobuf field without knowing its MIME type first. Input comes in pieces of any size;
//! output is mono `i16` at the clip's own sample rate (stereo is mixed down), at most one MP3
//! frame (1152 samples) per call, ready for a [`crate::resample::Resampler`] and a
//! [`crate::playout::Playout`].
//!
//! Memory: a WAV clip needs about 100 bytes. An MP3 clip allocates one box of about 31 kB
//! when the first bytes arrive (nanomp3-core decoder state 22.6 kB, 4 kB of input buffering
//! because a frame is only accepted once the header of the next one has been seen, 4.6 kB for
//! one decoded stereo frame). With the allocator routing of the firmware that box lands in
//! PSRAM. The decoder itself uses little stack; see the README for figures.

use core::fmt;

#[cfg(feature = "mp3")]
use alloc::boxed::Box;

use crate::pcm::LeDecoder;
use crate::wav::{WavError, WavItem, WavReader};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipKind {
    Wav,
    Mp3,
}

/// What is known about a clip once its header (WAV) or first frame (MP3) was decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipInfo {
    pub kind: ClipKind,
    pub sample_rate: u32,
    /// Channels in the file. The output is always mono.
    pub channels: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipError {
    /// Neither WAV nor MPEG audio (no frame found in the first 64 kB).
    UnknownFormat,
    /// A format this build cannot play: MP3 without the `mp3` feature, a WAV that is not
    /// PCM16 mono/stereo, MPEG Layer I/II.
    Unsupported,
    /// Malformed WAV header.
    Corrupt,
    /// `out` is shorter than [`ClipDecoder::MIN_OUT`].
    OutputTooSmall,
}

impl fmt::Display for ClipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ClipError::UnknownFormat => "audio clip is neither WAV nor MP3",
            ClipError::Unsupported => "unsupported audio clip format",
            ClipError::Corrupt => "malformed audio clip",
            ClipError::OutputTooSmall => "output buffer too small for one audio frame",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ClipError {}

impl From<WavError> for ClipError {
    fn from(e: WavError) -> Self {
        match e {
            WavError::NotWav => ClipError::UnknownFormat,
            WavError::BadFormat => ClipError::Corrupt,
        }
    }
}

struct WavClip {
    reader: WavReader,
    le: LeDecoder,
    channels: u8,
    /// Left sample of a stereo frame whose right sample has not arrived.
    left: Option<i16>,
}

enum Inner {
    Sniff {
        head: [u8; 4],
        fill: u8,
    },
    Wav(WavClip),
    #[cfg(feature = "mp3")]
    Mp3(Box<mp3::Mp3Clip>),
    Failed(ClipError),
}

/// Streaming clip decoder.
pub struct ClipDecoder {
    inner: Inner,
    info: Option<ClipInfo>,
}

impl Default for ClipDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipDecoder {
    /// Smallest output buffer `decode` and `finish` accept: one MPEG frame of mono samples.
    pub const MIN_OUT: usize = 1152;

    /// Allocates nothing until the format is known.
    pub const fn new() -> Self {
        Self {
            inner: Inner::Sniff {
                head: [0; 4],
                fill: 0,
            },
            info: None,
        }
    }

    /// Format, sample rate and channel count; `None` until the header or first frame is in.
    pub fn info(&self) -> Option<ClipInfo> {
        self.info
    }

    fn fail(&mut self, e: ClipError) -> ClipError {
        self.inner = Inner::Failed(e);
        e
    }

    /// Feeds encoded bytes and collects samples. Returns (bytes consumed, samples written to
    /// `out`). Call again while input remains; `(n, 0)` means the bytes were taken and more
    /// are needed. After an error every call returns the same error.
    pub fn decode(&mut self, input: &[u8], out: &mut [i16]) -> Result<(usize, usize), ClipError> {
        if out.len() < Self::MIN_OUT {
            return Err(ClipError::OutputTooSmall);
        }
        let mut consumed = 0;
        if let Inner::Sniff { head, fill } = &mut self.inner {
            let take = (4 - *fill as usize).min(input.len());
            head[*fill as usize..*fill as usize + take].copy_from_slice(&input[..take]);
            *fill += take as u8;
            consumed = take;
            if *fill < 4 {
                return Ok((consumed, 0));
            }
            let head = *head;
            self.start(&head)?;
        }
        let rest = &input[consumed..];
        let (used, made) = match &mut self.inner {
            Inner::Wav(w) => match wav_decode(w, &mut self.info, rest, out) {
                Ok(v) => v,
                Err(e) => return Err(self.fail(e)),
            },
            #[cfg(feature = "mp3")]
            Inner::Mp3(m) => match m.decode(&mut self.info, rest, out, false) {
                Ok(v) => v,
                Err(e) => return Err(self.fail(e)),
            },
            Inner::Failed(e) => return Err(*e),
            Inner::Sniff { .. } => unreachable!("format was chosen above"),
        };
        Ok((consumed + used, made))
    }

    /// End of the data: decodes what is still buffered, one frame per call. Returns the
    /// samples written; call until it returns 0.
    pub fn finish(&mut self, out: &mut [i16]) -> Result<usize, ClipError> {
        if out.len() < Self::MIN_OUT {
            return Err(ClipError::OutputTooSmall);
        }
        match &mut self.inner {
            Inner::Sniff { fill: 0, .. } | Inner::Wav(_) => Ok(0),
            // Fewer than four bytes in total: not a clip.
            Inner::Sniff { .. } => Err(self.fail(ClipError::UnknownFormat)),
            #[cfg(feature = "mp3")]
            Inner::Mp3(m) => match m.decode(&mut self.info, &[], out, true) {
                Ok((_, made)) => Ok(made),
                Err(e) => Err(self.fail(e)),
            },
            Inner::Failed(e) => Err(*e),
        }
    }

    /// Chooses the format from the first four bytes and replays them into the decoder.
    fn start(&mut self, head: &[u8; 4]) -> Result<(), ClipError> {
        if head == b"RIFF" {
            let mut w = WavClip {
                reader: WavReader::new(),
                le: LeDecoder::new(),
                channels: 1,
                left: None,
            };
            // Cannot fail and yields nothing: these are the first bytes of the RIFF header.
            let _ = w.reader.feed(head);
            self.inner = Inner::Wav(w);
            return Ok(());
        }
        #[cfg(feature = "mp3")]
        {
            let mut m = mp3::Mp3Clip::boxed();
            m.push_head(head);
            self.inner = Inner::Mp3(m);
            Ok(())
        }
        #[cfg(not(feature = "mp3"))]
        {
            // An MPEG frame sync or an ID3 tag: recognised but not playable in this build.
            let mpeg = (head[0] == 0xFF && head[1] & 0xE0 == 0xE0) || &head[..3] == b"ID3";
            Err(self.fail(if mpeg {
                ClipError::Unsupported
            } else {
                ClipError::UnknownFormat
            }))
        }
    }
}

fn wav_decode(
    w: &mut WavClip,
    info: &mut Option<ClipInfo>,
    input: &[u8],
    out: &mut [i16],
) -> Result<(usize, usize), ClipError> {
    let mut used = 0;
    let mut made = 0;
    while used < input.len() {
        // In the data chunk, hand the reader only as many bytes as `out` can take.
        let mut piece = &input[used..];
        if w.reader.in_data() {
            let room = (out.len() - made) * 2 * usize::from(w.channels);
            if room == 0 {
                break;
            }
            piece = &piece[..piece.len().min(room)];
        }
        let (n, item) = w.reader.feed(piece)?;
        used += n;
        match item {
            WavItem::NeedMore | WavItem::End => {}
            WavItem::Format(f) => {
                if !f.is_pcm16() || f.channels > 2 {
                    return Err(ClipError::Unsupported);
                }
                w.channels = f.channels as u8;
                *info = Some(ClipInfo {
                    kind: ClipKind::Wav,
                    sample_rate: f.sample_rate,
                    channels: w.channels,
                });
            }
            WavItem::Data(mut bytes) => {
                if w.channels == 1 {
                    let (_, n) = w.le.decode(bytes, &mut out[made..]);
                    made += n;
                } else {
                    let mut tmp = [0i16; 64];
                    while !bytes.is_empty() {
                        let (b, n) = w.le.decode(bytes, &mut tmp);
                        bytes = &bytes[b..];
                        for &s in &tmp[..n] {
                            match w.left.take() {
                                None => w.left = Some(s),
                                Some(l) => {
                                    out[made] = ((i32::from(l) + i32::from(s)) >> 1) as i16;
                                    made += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok((used, made))
}

#[cfg(feature = "mp3")]
mod mp3 {
    use alloc::boxed::Box;

    use nanomp3_core::{Channels, DecodeError, Decoder, MAX_SAMPLES_PER_FRAME};

    use super::{ClipError, ClipInfo, ClipKind};

    /// Input buffer. A frame is decoded only when at least `MIN_FILL` bytes are buffered (or
    /// the data has ended), so that the decoder always sees the header of the following frame:
    /// it does not accept a frame without that.
    const BUF: usize = 4096;
    /// Two frames of the largest size (MPEG-1 Layer III, 320 kbit/s at 32 kHz: 1441 bytes)
    /// plus a header.
    const MIN_FILL: usize = 2 * 1441 + 4;
    /// Bytes kept when the decoder finds no frame: a frame may start in them.
    const KEEP: usize = 1441 + 4;
    /// Give up when this much data held no frame at all.
    const MAX_JUNK: u32 = 64 * 1024;

    pub(super) struct Mp3Clip {
        dec: Decoder,
        buf: [u8; BUF],
        start: usize,
        end: usize,
        /// ID3v2 tag: header bytes collected, bytes of the body still to skip.
        id3_checked: bool,
        id3_head: [u8; 10],
        id3_fill: u8,
        skip: u32,
        junk: u32,
        tail_checked: bool,
        pcm: [i16; MAX_SAMPLES_PER_FRAME],
    }

    impl Mp3Clip {
        /// The initial state as a constant: `Box::new(INIT)` copies it from read-only memory
        /// straight into the allocation. (Building the value in place would put all of it on
        /// the stack first; the tests decode on a small stack to keep it that way.)
        const INIT: Self = Self {
            dec: Decoder::new(),
            buf: [0; BUF],
            start: 0,
            end: 0,
            id3_checked: false,
            id3_head: [0; 10],
            id3_fill: 0,
            skip: 0,
            junk: 0,
            tail_checked: false,
            pcm: [0; MAX_SAMPLES_PER_FRAME],
        };

        #[inline(never)]
        pub(super) fn boxed() -> Box<Self> {
            Box::new(Self::INIT)
        }

        pub(super) fn push_head(&mut self, head: &[u8; 4]) {
            let n = self.fill(head);
            debug_assert_eq!(n, 4);
        }

        fn avail(&self) -> usize {
            self.end - self.start
        }

        /// Moves input into the buffer, skipping an ID3v2 tag at the very start. Returns the
        /// bytes taken.
        fn fill(&mut self, input: &[u8]) -> usize {
            let mut used = 0;
            if !self.id3_checked {
                // "ID3", version (2), flags (1), size (4 bytes of 7 bits).
                while (self.id3_fill as usize) < 10 && used < input.len() {
                    self.id3_head[self.id3_fill as usize] = input[used];
                    self.id3_fill += 1;
                    used += 1;
                    let n = self.id3_fill as usize;
                    if n <= 3 && self.id3_head[..n] != b"ID3"[..n] {
                        // Not a tag: these bytes are audio data.
                        self.id3_checked = true;
                        self.buf[..n].copy_from_slice(&self.id3_head[..n]);
                        self.end = n;
                        break;
                    }
                }
                if !self.id3_checked {
                    if (self.id3_fill as usize) < 10 {
                        return used;
                    }
                    let h = &self.id3_head;
                    let size = (u32::from(h[6] & 0x7F) << 21)
                        | (u32::from(h[7] & 0x7F) << 14)
                        | (u32::from(h[8] & 0x7F) << 7)
                        | u32::from(h[9] & 0x7F);
                    // A footer repeats the header.
                    self.skip = size + if h[5] & 0x10 != 0 { 10 } else { 0 };
                    self.id3_checked = true;
                }
            }
            if self.skip > 0 {
                let n = (self.skip as usize).min(input.len() - used);
                self.skip -= n as u32;
                used += n;
                if self.skip > 0 {
                    return used;
                }
            }
            if self.start > 0 && BUF - self.end < input.len() - used {
                self.buf.copy_within(self.start..self.end, 0);
                self.end -= self.start;
                self.start = 0;
            }
            let n = (BUF - self.end).min(input.len() - used);
            self.buf[self.end..self.end + n].copy_from_slice(&input[used..used + n]);
            self.end += n;
            used + n
        }

        /// Returns (input consumed, mono samples written). `last`: no more input will come.
        pub(super) fn decode(
            &mut self,
            info: &mut Option<ClipInfo>,
            input: &[u8],
            out: &mut [i16],
            last: bool,
        ) -> Result<(usize, usize), ClipError> {
            let mut used = 0;
            if last && !self.tail_checked {
                self.tail_checked = true;
                // An ID3v1 tag after the last frame would make the decoder reject that frame.
                if self.avail() >= 128 && &self.buf[self.end - 128..self.end - 125] == b"TAG" {
                    self.end -= 128;
                }
            }
            loop {
                used += self.fill(&input[used..]);
                let avail = self.avail();
                if avail == 0 || (!last && avail < MIN_FILL) {
                    // Everything offered fits in the buffer when it is below MIN_FILL.
                    return Ok((used, 0));
                }
                let (n, result) = self
                    .dec
                    .decode(&self.buf[self.start..self.end], &mut self.pcm);
                match result {
                    Ok(frame) => {
                        self.start += n;
                        self.junk = 0;
                        let channels = frame.channels.num();
                        *info = Some(ClipInfo {
                            kind: ClipKind::Mp3,
                            sample_rate: frame.sample_rate,
                            channels,
                        });
                        let count = frame.samples_produced.min(out.len());
                        if frame.channels == Channels::Mono {
                            out[..count].copy_from_slice(&self.pcm[..count]);
                        } else {
                            for (dst, pair) in
                                out[..count].iter_mut().zip(self.pcm.as_chunks::<2>().0)
                            {
                                *dst = ((i32::from(pair[0]) + i32::from(pair[1])) >> 1) as i16;
                            }
                        }
                        if count > 0 {
                            return Ok((used, count));
                        }
                    }
                    Err(DecodeError::NoFrame) => {
                        // Nothing decodable in the buffer. The decoder says "all consumed", but
                        // a frame may begin in the last bytes: keep them unless this is the end.
                        let drop = if last {
                            avail
                        } else {
                            avail.saturating_sub(KEEP)
                        };
                        self.start += drop;
                        self.junk = self.junk.saturating_add(drop as u32);
                        if self.junk > MAX_JUNK {
                            return Err(ClipError::UnknownFormat);
                        }
                        if last {
                            return Ok((used, 0));
                        }
                        if drop == 0 && used == input.len() {
                            return Ok((used, 0));
                        }
                    }
                    Err(DecodeError::UnsupportedLayer(_)) => return Err(ClipError::Unsupported),
                    // A frame that cannot be decoded (it needs bits of frames that were not
                    // seen, or is damaged): skip it.
                    Err(_) => self.start += n.max(1).min(avail),
                }
            }
        }
    }
}
