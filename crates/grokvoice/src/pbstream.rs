//! A streaming walker over the top-level fields of a protobuf message, for responses that are
//! too large to hold (`TextToSpeechResponse.audio` is a whole audio clip). Length-delimited
//! fields are handed out in pieces as they arrive; nothing is buffered.

use core::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PbError {
    /// A varint longer than ten bytes, field number 0, or a group.
    Malformed,
    /// The message ended inside a field.
    Truncated,
}

impl fmt::Display for PbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PbError::Malformed => "protobuf: malformed message",
            PbError::Truncated => "protobuf: truncated message",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PbItem<'a> {
    /// All input consumed.
    NeedMore,
    /// A varint field (also `bool`, enums, `int64`).
    Varint {
        field: u32,
        value: u64,
    },
    Fixed32 {
        field: u32,
        value: u32,
    },
    Fixed64 {
        field: u32,
        value: u64,
    },
    /// A length-delimited field begins; `len` bytes follow as `Bytes` items.
    Start {
        field: u32,
        len: u64,
    },
    /// A piece of the current length-delimited field.
    Bytes {
        field: u32,
        data: &'a [u8],
    },
    /// The current length-delimited field is complete.
    End {
        field: u32,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    Tag,
    Varint,
    Len,
    Fixed(u8),
    Data(u64),
}

pub struct PbWalker {
    st: St,
    field: u32,
    acc: u64,
    shift: u8,
    fixed_left: u8,
    in_varint: bool,
}

impl Default for PbWalker {
    fn default() -> Self {
        Self::new()
    }
}

impl PbWalker {
    pub const fn new() -> Self {
        Self {
            st: St::Tag,
            field: 0,
            acc: 0,
            shift: 0,
            fixed_left: 0,
            in_varint: false,
        }
    }

    /// End of the message: an error if it stops inside a field.
    pub fn finish(&self) -> Result<(), PbError> {
        if self.st == St::Tag && !self.in_varint {
            Ok(())
        } else {
            Err(PbError::Truncated)
        }
    }

    /// One varint byte; `Some(value)` when complete.
    fn varint(&mut self, b: u8) -> Result<Option<u64>, PbError> {
        if self.shift >= 64 {
            return Err(PbError::Malformed);
        }
        self.acc |= u64::from(b & 0x7F) << self.shift;
        self.shift += 7;
        self.in_varint = true;
        if b & 0x80 != 0 {
            return Ok(None);
        }
        let value = self.acc;
        self.acc = 0;
        self.shift = 0;
        self.in_varint = false;
        Ok(Some(value))
    }

    /// Consumes input up to the next item.
    pub fn feed<'a>(&mut self, input: &'a [u8]) -> Result<(usize, PbItem<'a>), PbError> {
        let mut pos = 0;
        loop {
            if let St::Data(left) = self.st {
                if left == 0 {
                    self.st = St::Tag;
                    return Ok((pos, PbItem::End { field: self.field }));
                }
                if pos == input.len() {
                    return Ok((pos, PbItem::NeedMore));
                }
                let take = (input.len() - pos).min(usize::try_from(left).unwrap_or(usize::MAX));
                self.st = St::Data(left - take as u64);
                return Ok((
                    pos + take,
                    PbItem::Bytes {
                        field: self.field,
                        data: &input[pos..pos + take],
                    },
                ));
            }
            if pos == input.len() {
                return Ok((pos, PbItem::NeedMore));
            }
            let b = input[pos];
            pos += 1;
            match self.st {
                St::Tag => {
                    if let Some(tag) = self.varint(b)? {
                        let field = tag >> 3;
                        if field == 0 || field > u64::from(u32::MAX >> 3) {
                            return Err(PbError::Malformed);
                        }
                        self.field = field as u32;
                        self.st = match tag & 7 {
                            0 => St::Varint,
                            1 => St::Fixed(8),
                            2 => St::Len,
                            5 => St::Fixed(4),
                            _ => return Err(PbError::Malformed),
                        };
                        if let St::Fixed(n) = self.st {
                            self.fixed_left = n;
                        }
                    }
                }
                St::Varint => {
                    if let Some(value) = self.varint(b)? {
                        self.st = St::Tag;
                        return Ok((
                            pos,
                            PbItem::Varint {
                                field: self.field,
                                value,
                            },
                        ));
                    }
                }
                St::Len => {
                    if let Some(len) = self.varint(b)? {
                        self.st = St::Data(len);
                        return Ok((
                            pos,
                            PbItem::Start {
                                field: self.field,
                                len,
                            },
                        ));
                    }
                }
                St::Fixed(n) => {
                    self.acc |= u64::from(b) << (8 * (n - self.fixed_left));
                    self.fixed_left -= 1;
                    if self.fixed_left == 0 {
                        let value = core::mem::take(&mut self.acc);
                        self.st = St::Tag;
                        return Ok((
                            pos,
                            if n == 4 {
                                PbItem::Fixed32 {
                                    field: self.field,
                                    value: value as u32,
                                }
                            } else {
                                PbItem::Fixed64 {
                                    field: self.field,
                                    value,
                                }
                            },
                        ));
                    }
                }
                St::Data(_) => unreachable!("handled above"),
            }
        }
    }
}

/// Length of `value` as a varint.
pub(crate) const fn varint_len(mut value: u64) -> usize {
    let mut n = 1;
    while value >= 0x80 {
        value >>= 7;
        n += 1;
    }
    n
}

/// Writes a varint; returns its length.
pub(crate) fn put_varint(out: &mut [u8], mut value: u64) -> usize {
    let mut n = 0;
    while value >= 0x80 {
        out[n] = value as u8 | 0x80;
        value >>= 7;
        n += 1;
    }
    out[n] = value as u8;
    n + 1
}

/// Encoded size of a length-delimited field with `len` payload bytes (field numbers 1..=15).
pub(crate) const fn len_field_size(len: usize) -> usize {
    1 + varint_len(len as u64) + len
}

#[cfg(test)]
mod tests {
    use super::*;
    use grokpb::aiserver::v1 as pb;
    use grokpb::Message;
    use std::vec::Vec;

    #[test]
    fn walks_a_tts_response_at_any_chunking() {
        let msg = pb::TextToSpeechResponse {
            audio: (0..70_000u32).map(|i| (i * 13) as u8).collect(),
            mime_type: "audio/mpeg".into(),
            synthesis_time_ms: 1234,
            char_start_ms: std::vec![0, 300, 70_000],
            char_end_ms: std::vec![],
        };
        let wire = msg.encode_to_vec();
        for chunk in [1, 2, 7, 1000, wire.len()] {
            let mut w = PbWalker::new();
            let mut audio = Vec::new();
            let mut mime = Vec::new();
            let mut time = 0;
            let mut starts = Vec::new();
            let mut ends = 0;
            for piece in wire.chunks(chunk) {
                let mut rest = piece;
                loop {
                    let (n, item) = w.feed(rest).unwrap();
                    rest = &rest[n..];
                    match item {
                        PbItem::NeedMore => break,
                        PbItem::Start { field, len } => starts.push((field, len)),
                        PbItem::Bytes { field: 1, data } => audio.extend_from_slice(data),
                        PbItem::Bytes { field: 2, data } => mime.extend_from_slice(data),
                        PbItem::Bytes { .. } => {}
                        PbItem::End { .. } => ends += 1,
                        PbItem::Varint { field: 3, value } => time = value,
                        other => panic!("{other:?}"),
                    }
                }
            }
            w.finish().unwrap();
            assert_eq!(audio, msg.audio, "chunk {chunk}");
            assert_eq!(mime, b"audio/mpeg");
            assert_eq!(time, 1234);
            assert_eq!(starts, [(1, 70_000), (2, 10), (4, 6)]);
            assert_eq!(ends, 3);
        }
    }

    #[test]
    fn fixed_fields_and_errors() {
        let mut w = PbWalker::new();
        // field 4 fixed32 = 1.5f32, field 9 fixed64 = 7
        let mut wire = std::vec![0x25];
        wire.extend_from_slice(&1.5f32.to_le_bytes());
        wire.push(0x49);
        wire.extend_from_slice(&7u64.to_le_bytes());
        let (n, item) = w.feed(&wire).unwrap();
        assert_eq!(
            item,
            PbItem::Fixed32 {
                field: 4,
                value: 1.5f32.to_bits()
            }
        );
        let (m, item) = w.feed(&wire[n..]).unwrap();
        assert_eq!(item, PbItem::Fixed64 { field: 9, value: 7 });
        assert_eq!(n + m, wire.len());
        w.finish().unwrap();
        assert_eq!(
            PbWalker::new().feed(&[0x0B]),
            Err(PbError::Malformed),
            "group"
        );
        assert_eq!(
            PbWalker::new().feed(&[0x00]),
            Err(PbError::Malformed),
            "field 0"
        );
        assert_eq!(
            PbWalker::new().feed(&[0xFF; 11]),
            Err(PbError::Malformed),
            "endless varint"
        );
        let mut w = PbWalker::new();
        w.feed(&[0x0A, 0x05, 1, 2]).unwrap();
        w.feed(&[1, 2]).unwrap();
        assert_eq!(w.finish(), Err(PbError::Truncated));
        let mut w = PbWalker::new();
        w.feed(&[0x08, 0x80]).unwrap();
        assert_eq!(w.finish(), Err(PbError::Truncated));
        // An empty length-delimited field.
        let mut w = PbWalker::new();
        let (n, a) = w.feed(&[0x12, 0x00]).unwrap();
        let (_, b) = w.feed(&[0x12, 0x00][n..]).unwrap();
        assert_eq!(
            (a, b),
            (PbItem::Start { field: 2, len: 0 }, PbItem::End { field: 2 })
        );
    }

    #[test]
    fn varints() {
        let mut buf = [0u8; 10];
        for v in [
            0u64,
            1,
            127,
            128,
            300,
            16_383,
            16_384,
            u32::MAX as u64,
            u64::MAX,
        ] {
            let n = put_varint(&mut buf, v);
            assert_eq!(n, varint_len(v));
            let mut w = PbWalker::new();
            let mut wire = std::vec![0x08];
            wire.extend_from_slice(&buf[..n]);
            assert_eq!(
                w.feed(&wire).unwrap().1,
                PbItem::Varint { field: 1, value: v }
            );
        }
        assert_eq!(len_field_size(300), 1 + 2 + 300);
    }
}
