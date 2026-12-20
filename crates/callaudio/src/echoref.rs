//! Where a full-duplex board's echo reference comes from, when it arrives with the microphone
//! in the captured frame, and how the two are taken out of it.
//!
//! A board names its kind (`board.toml`, `[station.audio] echo_ref`) and, for a loopback, the slots:
//! nothing here knows a board or a chip.

/// The echo reference of a board whose ADC hands it over next to the microphone, sample-aligned
/// in the same frame (what [`crate::echo::Echo`] needs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoRef {
    /// `codec-internal`: the codec returns its DAC signal in the second slot of its stereo
    /// frame; the microphone is in the first.
    CodecInternal,
    /// `board-loopback`: the speaker's signal is wired into an ADC input and arrives as one
    /// more slot of the captured frame (TDM).
    BoardLoopback(Slots),
}

/// A captured frame: its slots, and which of them carry the microphone and the reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slots {
    slots: u8,
    mic: u8,
    reference: u8,
}

impl Slots {
    /// `None`: a slot outside the frame, or the microphone and the reference in one slot.
    pub const fn new(slots: u8, mic: u8, reference: u8) -> Option<Self> {
        if mic >= slots || reference >= slots || mic == reference {
            return None;
        }
        Some(Self {
            slots,
            mic,
            reference,
        })
    }

    /// Samples per frame.
    pub const fn slots(&self) -> u8 {
        self.slots
    }

    /// The microphone's slot.
    pub const fn mic(&self) -> u8 {
        self.mic
    }

    /// The reference's slot.
    pub const fn reference(&self) -> u8 {
        self.reference
    }
}

impl EchoRef {
    /// Its frame.
    pub const fn slots(&self) -> Slots {
        match self {
            EchoRef::CodecInternal => Slots {
                slots: 2,
                mic: 0,
                reference: 1,
            },
            EchoRef::BoardLoopback(s) => *s,
        }
    }

    /// The microphone and the reference of the whole frames in `frames` (interleaved samples),
    /// as many as both outputs take; returns how many frames that was. A partial frame at the
    /// end is not taken.
    pub fn split(&self, frames: &[i16], mic: &mut [i16], reference: &mut [i16]) -> usize {
        let s = self.slots();
        let mut n = 0;
        for (f, (m, r)) in frames
            .chunks_exact(usize::from(s.slots))
            .zip(mic.iter_mut().zip(reference.iter_mut()))
        {
            *m = f[usize::from(s.mic)];
            *r = f[usize::from(s.reference)];
            n += 1;
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_internal_is_the_stereo_pair() {
        let (mut m, mut r) = ([0i16; 3], [0i16; 3]);
        let n = EchoRef::CodecInternal.split(&[1, -1, 2, -2, 3, -3, 4], &mut m, &mut r);
        assert_eq!((n, m, r), (3, [1, 2, 3], [-1, -2, -3]));
    }

    #[test]
    fn board_loopback_takes_its_slots() {
        // four TDM slots, the microphone in slot 0 and the reference in slot 1 (an ES7210
        // with the speaker on MIC3)
        let lb = EchoRef::BoardLoopback(Slots::new(4, 0, 1).unwrap());
        let frames: Vec<i16> = (0..12).collect();
        let (mut m, mut r) = ([0i16; 8], [0i16; 8]);
        assert_eq!(lb.split(&frames, &mut m, &mut r), 3);
        assert_eq!((&m[..3], &r[..3]), (&[0, 4, 8][..], &[1, 5, 9][..]));
        // the outputs limit what is taken
        let lb = EchoRef::BoardLoopback(Slots::new(4, 2, 3).unwrap());
        assert_eq!(lb.split(&frames, &mut m[..2], &mut r), 2);
        assert_eq!((&m[..2], &r[..2]), (&[2, 6][..], &[3, 7][..]));
    }

    #[test]
    fn slots_must_be_in_the_frame_and_apart() {
        assert_eq!(Slots::new(4, 0, 4), None);
        assert_eq!(Slots::new(4, 4, 0), None);
        assert_eq!(Slots::new(2, 1, 1), None);
        assert_eq!(Slots::new(0, 0, 0), None);
        assert_eq!(EchoRef::CodecInternal.slots(), Slots::new(2, 0, 1).unwrap());
    }
}
