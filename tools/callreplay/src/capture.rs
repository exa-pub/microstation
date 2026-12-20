//! The capture file: what a board's bench build records during a call (`callcap`, written by
//! `firmware/src/probe/callcap.rs`, which describes the layout), read and written here.
//!
//! A header of 32 bytes, then records of 20 bytes in the order they happened; a record of
//! [`kind::AUDIO`] is followed by its frames of i16 samples. The header's byte 19 says how a
//! frame is laid out ([`Header::echo_ref`]): 0 a microphone and a reference sample per frame
//! (`codec-internal`, and every capture with the pair already split off, half duplex too), 1
//! `board-loopback` with the frame's slots, the microphone's and the reference's slot in bytes
//! 22, 23 and 24 (the frame as the board's ADC sends it).

use callaudio::echoref::{EchoRef, Slots};

/// Record kinds: the trace points' (`tracehook::kind`) and the capture's own.
pub mod kind {
    /// A server event as the session took it: a its kind (`grokvoice::realtime::EventKind`
    /// number), b audio samples, c `audio_start_ms` / `audio_end_ms` + 1 (0: none).
    pub const EVENT: u8 = 11;
    /// The playout toward the speaker: x level, a samples, b queued after, c real samples
    /// among them | underruns << 16.
    pub const PLAY_POP: u8 = 17;
    /// An entry of the device's turn record: x what, a, b.
    pub const TURN: u8 = 25;
    /// Mute: a 1 on, 0 off.
    pub const MUTE: u8 = 26;
    /// Microphone samples with the reference at the same moments: x frames follow.
    pub const AUDIO: u8 = 0xA0;
    /// The microphone stream was opened: a its rate.
    pub const MIC_OPEN: u8 = 0xA1;
    /// The caller's speech starts with the next audio record (a known talk onset).
    pub const ONSET: u8 = 0xA2;
}

pub const MAGIC: &[u8; 8] = b"MSCALL01";
const HEADER: usize = 32;
const REC: usize = 20;

/// The call's duplex class, as `audiokit::turn::Duplex` (0 half, 1 full without echo
/// control, 2 full).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub mic_rate: u32,
    pub speaker_rate: u32,
    pub duplex: u8,
    pub coupling_db: Option<i8>,
    pub uplink_level: bool,
    pub frame_ms: u16,
    /// Where the microphone and the reference are in an audio record's frames.
    pub echo_ref: EchoRef,
}

impl Header {
    /// The Waveshare board's calls: full duplex with the echo control.
    pub const FULL: Header = Header {
        mic_rate: 16_000,
        speaker_rate: 24_000,
        duplex: 2,
        coupling_db: None,
        uplink_level: true,
        frame_ms: 40,
        echo_ref: EchoRef::CodecInternal,
    };
    /// The Core2's calls: in turns.
    pub const HALF: Header = Header {
        duplex: 0,
        ..Header::FULL
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rec {
    /// Frames as [`Header::echo_ref`] lays them out, interleaved.
    Audio { t_us: u32, frames: Vec<i16> },
    Ev {
        t_us: u32,
        kind: u8,
        x: u16,
        a: u32,
        b: u32,
        c: u32,
    },
}

impl Rec {
    pub fn t_us(&self) -> u32 {
        match self {
            Rec::Audio { t_us, .. } | Rec::Ev { t_us, .. } => *t_us,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    pub header: Header,
    pub recs: Vec<Rec>,
}

impl Capture {
    pub fn parse(data: &[u8]) -> Result<Self, String> {
        if data.len() < HEADER || &data[..8] != MAGIC {
            return Err("not a call capture (no MSCALL01 header)".into());
        }
        let u32_at = |d: &[u8], i: usize| u32::from_le_bytes(d[i..i + 4].try_into().unwrap());
        let echo_ref = match data[19] {
            0 => EchoRef::CodecInternal,
            1 => EchoRef::BoardLoopback(
                Slots::new(data[22], data[23], data[24]).ok_or("a bad loopback frame layout")?,
            ),
            k => return Err(format!("unknown frame layout {k}")),
        };
        let header = Header {
            mic_rate: u32_at(data, 8),
            speaker_rate: u32_at(data, 12),
            duplex: data[16],
            coupling_db: Some(data[17] as i8).filter(|&c| c != i8::MIN),
            uplink_level: data[18] & 1 != 0,
            frame_ms: u16::from_le_bytes([data[20], data[21]]),
            echo_ref,
        };
        let slots = usize::from(echo_ref.slots().slots());
        let mut recs = Vec::new();
        let mut at = HEADER;
        // (a capture cut off inside its last record ends before it)
        while at + REC <= data.len() {
            let r = &data[at..at + REC];
            let (t_us, kind) = (u32_at(r, 0), r[4]);
            let x = u16::from_le_bytes([r[6], r[7]]);
            at += REC;
            if kind == kind::AUDIO {
                let len = usize::from(x) * slots * 2;
                if at + len > data.len() {
                    break;
                }
                let frames = data[at..at + len]
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]))
                    .collect();
                at += len;
                recs.push(Rec::Audio { t_us, frames });
            } else {
                recs.push(Rec::Ev {
                    t_us,
                    kind,
                    x,
                    a: u32_at(r, 8),
                    b: u32_at(r, 12),
                    c: u32_at(r, 16),
                });
            }
        }
        Ok(Self { header, recs })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let h = &self.header;
        let mut out = vec![0u8; HEADER];
        out[..8].copy_from_slice(MAGIC);
        out[8..12].copy_from_slice(&h.mic_rate.to_le_bytes());
        out[12..16].copy_from_slice(&h.speaker_rate.to_le_bytes());
        out[16] = h.duplex;
        out[17] = h.coupling_db.unwrap_or(i8::MIN) as u8;
        out[18] = u8::from(h.uplink_level);
        out[20..22].copy_from_slice(&h.frame_ms.to_le_bytes());
        if let EchoRef::BoardLoopback(s) = h.echo_ref {
            out[19] = 1;
            out[22..25].copy_from_slice(&[s.slots(), s.mic(), s.reference()]);
        }
        let slots = usize::from(h.echo_ref.slots().slots());
        for rec in &self.recs {
            let mut r = [0u8; REC];
            match rec {
                Rec::Audio { t_us, frames } => {
                    r[0..4].copy_from_slice(&t_us.to_le_bytes());
                    r[4] = kind::AUDIO;
                    r[6..8].copy_from_slice(&((frames.len() / slots) as u16).to_le_bytes());
                    out.extend_from_slice(&r);
                    for s in &frames[..frames.len() / slots * slots] {
                        out.extend_from_slice(&s.to_le_bytes());
                    }
                }
                Rec::Ev {
                    t_us,
                    kind,
                    x,
                    a,
                    b,
                    c,
                } => {
                    r[0..4].copy_from_slice(&t_us.to_le_bytes());
                    r[4] = *kind;
                    r[6..8].copy_from_slice(&x.to_le_bytes());
                    r[8..12].copy_from_slice(&a.to_le_bytes());
                    r[12..16].copy_from_slice(&b.to_le_bytes());
                    r[16..20].copy_from_slice(&c.to_le_bytes());
                    out.extend_from_slice(&r);
                }
            }
        }
        out
    }

    /// Microphone samples (frames) in all.
    pub fn mic_samples(&self) -> usize {
        let slots = usize::from(self.header.echo_ref.slots().slots());
        self.recs
            .iter()
            .map(|r| match r {
                Rec::Audio { frames, .. } => frames.len() / slots,
                Rec::Ev { .. } => 0,
            })
            .sum()
    }
}
