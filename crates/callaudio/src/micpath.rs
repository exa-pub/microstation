//! A call's microphone path from the samples to the characters that are sent.
//!
//! * [`MicFront`]: what a call does with every frame before the session, wherever it runs:
//!   the high-pass and the call's own speech detector.
//! * [`MicPath`]: that and the encoder (resampling to the wire rate and base64,
//!   `grokvoice::call::MicEncoder`), as one piece that needs nothing of the call: for a
//!   platform that runs it away from the network (the Core2: on the core of its audio task)
//!   and hands the call ready frames (`convo`'s `MicStream::wire`).

use audiokit::filter::DcBlocker;
use audiokit::level::{peak, rms};
use audiokit::vad::{Vad, VadConfig};
use grokvoice::call::MicEncoder;

/// One frame of a call's uplink, ready for the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WireFrame {
    /// Characters put into the buffer.
    pub chars: u16,
    /// Samples at the wire rate they stand for.
    pub wire_samples: u16,
    /// Samples at the microphone's rate they were made of.
    pub samples: u16,
    /// Peak and RMS of the frame behind the high-pass (the level meter's input).
    pub peak: u16,
    pub rms: u16,
    /// The speech detector's verdict after this frame.
    pub speech: bool,
    /// Its decision for this frame alone (no onset delay, no hangover).
    pub active: bool,
}

/// The high-pass and the call's speech detector, frame by frame.
pub struct MicFront {
    hpf: DcBlocker,
    heard: Vad,
}

impl MicFront {
    pub fn new(rate: u32) -> Self {
        Self {
            hpf: DcBlocker::new(rate, 80),
            heard: Vad::new(rate, VadConfig::barge_in()),
        }
    }

    /// The microphone was taken anew: the high-pass starts over.
    pub fn reopened(&mut self) {
        self.hpf.reset();
    }

    /// One frame: filtered in place, then heard.
    pub fn process(&mut self, frame: &mut [i16]) {
        self.filter(frame);
        self.hear(frame);
    }

    /// The high-pass alone, in place.
    pub fn filter(&mut self, frame: &mut [i16]) {
        self.hpf.process(frame);
    }

    /// The detector alone, on a filtered frame.
    pub fn hear(&mut self, frame: &[i16]) {
        self.heard.process(frame);
    }

    /// The detector's verdict after the last frame.
    pub fn speech(&self) -> bool {
        self.heard.is_speech()
    }

    /// Its decision for the last frame alone (no onset delay, no hangover).
    pub fn active(&self) -> bool {
        self.heard.frame_active()
    }
}

pub struct MicPath {
    rate: u32,
    front: MicFront,
    enc: MicEncoder,
}

impl MicPath {
    /// For one call, at the microphone's rate. `None`: a rate the call cannot use.
    pub fn new(rate: u32) -> Option<Self> {
        Some(Self {
            rate,
            front: MicFront::new(rate),
            enc: MicEncoder::new(rate)?,
        })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The microphone was taken anew (after the bot's turn on a half-duplex board).
    pub fn reopened(&mut self) {
        self.front.reopened();
    }

    /// One frame of 20 ms (the samples behind the platform's level control): filters it in
    /// place and writes its characters to `out`. `None`: the frame cannot be sent as it is
    /// (not a multiple of 10 ms, or `out` too small); it is lost.
    pub fn process(&mut self, frame: &mut [i16], out: &mut [u8]) -> Option<WireFrame> {
        self.front.filter(frame);
        let (peak, rms) = (peak(frame), rms(frame));
        let (chars, wire_samples) = self.enc.encode(frame, out)?;
        self.front.hear(frame);
        Some(WireFrame {
            chars: chars as u16,
            wire_samples: wire_samples as u16,
            samples: frame.len() as u16,
            peak,
            rms,
            speech: self.front.speech(),
            active: self.front.active(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{string::String, vec, vec::Vec};

    /// Frames made here, one behind the other, are the base64 of the same samples filtered
    /// in one go: what a session makes of them when it gets the samples. A 16 kHz microphone
    /// goes to the wire as it is; a 20 ms frame (320 samples) is not a whole number of base64
    /// groups, so up to two samples wait for the next frame.
    #[test]
    fn frames_one_behind_the_other_are_the_stream() {
        let pcm: Vec<i16> = (0..3200)
            .map(|i: i32| ((i * 37) % 2001 - 1000) as i16 * 9)
            .collect();
        let mut path = MicPath::new(16_000).unwrap();
        let (mut text, mut wire_samples) = (Vec::new(), 0usize);
        for frame in pcm.chunks(320) {
            let mut frame = frame.to_vec();
            let mut out = [0u8; 1408];
            let made = path.process(&mut frame, &mut out).unwrap();
            assert_eq!(made.samples, 320);
            assert!((318..=321).contains(&made.wire_samples), "{made:?}");
            assert_eq!(made.chars as usize, made.wire_samples as usize / 3 * 4 * 2);
            text.extend_from_slice(&out[..made.chars as usize]);
            wire_samples += made.wire_samples as usize;
        }
        // 3200 samples: 3198 sent, 2 kept for the next frame
        assert_eq!(wire_samples, 3198);
        let mut whole = pcm.clone();
        DcBlocker::new(16_000, 80).process(&mut whole);
        let bytes: Vec<u8> = whole[..3198].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(
            String::from_utf8(text).unwrap(),
            grokpb::b64::encode(&bytes)
        );
    }

    /// A 24 kHz microphone (another board) is not resampled either.
    #[test]
    fn a_24k_microphone_is_sent_as_it_is() {
        let mut path = MicPath::new(24_000).unwrap();
        let mut frame = vec![100i16; 480];
        let mut out = [0u8; 1408];
        let made = path.process(&mut frame, &mut out).unwrap();
        assert_eq!(
            (made.samples, made.wire_samples, made.chars),
            (480, 480, 1280)
        );
    }
}
