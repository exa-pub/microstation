//! Streaming base64 (RFC 4648) for audio carried in JSON.
//!
//! The encoder writes the standard alphabet with padding. The decoder accepts the standard and
//! the URL-safe alphabet, with or without padding, and skips ASCII whitespace. Both keep a few
//! bits of state, so input and output can be cut anywhere.

use core::fmt;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

const INVALID: u8 = 0xFF;
const PAD: u8 = 0xFE;
const SKIP: u8 = 0xFD;

const fn build_decode_table() -> [u8; 256] {
    let mut t = [INVALID; 256];
    let mut i = 0;
    while i < 64 {
        t[ALPHABET[i] as usize] = i as u8;
        i += 1;
    }
    t[b'-' as usize] = 62;
    t[b'_' as usize] = 63;
    t[b'=' as usize] = PAD;
    t[b' ' as usize] = SKIP;
    t[b'\t' as usize] = SKIP;
    t[b'\r' as usize] = SKIP;
    t[b'\n' as usize] = SKIP;
    t
}

static DECODE: [u8; 256] = build_decode_table();

/// Why base64 text was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum B64Error {
    /// A byte outside both alphabets.
    InvalidChar,
    /// The text ended after a single character of a group.
    InvalidLength,
    /// Data after `=` padding.
    DataAfterPadding,
}

impl fmt::Display for B64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            B64Error::InvalidChar => "invalid base64 character",
            B64Error::InvalidLength => "truncated base64 text",
            B64Error::DataAfterPadding => "base64 data after padding",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for B64Error {}

/// Padded length of the base64 text for `n` bytes.
pub const fn encoded_len(n: usize) -> usize {
    n.div_ceil(3) * 4
}

/// Upper bound of the bytes decoded from `n` characters.
pub const fn decoded_len(n: usize) -> usize {
    n.div_ceil(4) * 3
}

/// Incremental decoder. 8 bytes of state.
#[derive(Debug, Clone, Default)]
pub struct Decoder {
    acc: u32,
    /// Bits held in `acc` (0, 2, 4 or 6 between calls).
    bits: u8,
    /// Characters of the current group seen so far (0..=3).
    group: u8,
    padded: bool,
}

impl Decoder {
    pub const fn new() -> Self {
        Self {
            acc: 0,
            bits: 0,
            group: 0,
            padded: false,
        }
    }

    /// Decodes until `input` is exhausted or the next output byte would not fit in `out`.
    /// Returns (input bytes consumed, output bytes written). On an error nothing more is
    /// consumed; the bytes written before the bad character are valid and are reported by
    /// neither count (decode in chunks if that matters).
    pub fn decode(&mut self, input: &[u8], out: &mut [u8]) -> Result<(usize, usize), B64Error> {
        let mut i = 0;
        let mut o = 0;
        loop {
            // Whole groups, the common case for audio.
            if self.group == 0 && !self.padded {
                while input.len() - i >= 4 && out.len() - o >= 3 {
                    let a = DECODE[input[i] as usize];
                    let b = DECODE[input[i + 1] as usize];
                    let c = DECODE[input[i + 2] as usize];
                    let d = DECODE[input[i + 3] as usize];
                    if (a | b | c | d) >= 64 {
                        break;
                    }
                    let n = (u32::from(a) << 18)
                        | (u32::from(b) << 12)
                        | (u32::from(c) << 6)
                        | u32::from(d);
                    out[o] = (n >> 16) as u8;
                    out[o + 1] = (n >> 8) as u8;
                    out[o + 2] = n as u8;
                    i += 4;
                    o += 3;
                }
            }
            let Some(&ch) = input.get(i) else { break };
            let v = DECODE[ch as usize];
            match v {
                SKIP => {}
                PAD => self.padded = true,
                INVALID => return Err(B64Error::InvalidChar),
                _ => {
                    if self.padded {
                        return Err(B64Error::DataAfterPadding);
                    }
                    // The 2nd, 3rd and 4th character of a group each complete one byte.
                    if self.group != 0 && o == out.len() {
                        break;
                    }
                    self.acc = (self.acc << 6) | u32::from(v);
                    self.bits += 6;
                    self.group = (self.group + 1) & 3;
                    if self.bits >= 8 {
                        self.bits -= 8;
                        out[o] = (self.acc >> self.bits) as u8;
                        o += 1;
                        self.acc &= (1 << self.bits) - 1;
                    }
                }
            }
            i += 1;
        }
        Ok((i, o))
    }

    /// End of the text: an error if it stopped after the first character of a group. Resets.
    pub fn finish(&mut self) -> Result<(), B64Error> {
        let bad = self.group == 1;
        self.reset();
        if bad {
            Err(B64Error::InvalidLength)
        } else {
            Ok(())
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// Incremental encoder. 3 bytes of state.
#[derive(Debug, Clone, Default)]
pub struct Encoder {
    carry: [u8; 2],
    n: u8,
}

fn put(group: [u8; 3], out: &mut [u8]) {
    let n = (u32::from(group[0]) << 16) | (u32::from(group[1]) << 8) | u32::from(group[2]);
    out[0] = ALPHABET[(n >> 18) as usize & 63];
    out[1] = ALPHABET[(n >> 12) as usize & 63];
    out[2] = ALPHABET[(n >> 6) as usize & 63];
    out[3] = ALPHABET[n as usize & 63];
}

impl Encoder {
    pub const fn new() -> Self {
        Self {
            carry: [0; 2],
            n: 0,
        }
    }

    /// Encodes as much as fits; returns (input consumed, output written). Up to two input
    /// bytes that do not fill a group are kept for the next call (and count as consumed).
    pub fn encode(&mut self, input: &[u8], out: &mut [u8]) -> (usize, usize) {
        let mut i = 0;
        let mut o = 0;
        // Finish the group started by the carried bytes.
        if self.n > 0 {
            let need = 3 - self.n as usize;
            if input.len() < need {
                for &b in input {
                    self.carry[self.n as usize] = b;
                    self.n += 1;
                }
                return (input.len(), 0);
            }
            if out.len() < 4 {
                return (0, 0);
            }
            let mut group = [self.carry[0], self.carry[1], 0];
            group[self.n as usize..].copy_from_slice(&input[..need]);
            put(group, out);
            self.n = 0;
            i = need;
            o = 4;
        }
        while input.len() - i >= 3 && out.len() - o >= 4 {
            put([input[i], input[i + 1], input[i + 2]], &mut out[o..]);
            i += 3;
            o += 4;
        }
        let rest = input.len() - i;
        if rest < 3 {
            self.carry[..rest].copy_from_slice(&input[i..]);
            self.n = rest as u8;
            i = input.len();
        }
        (i, o)
    }

    /// Writes the padded tail (0 or 4 bytes; `out` must have 4 free) and resets.
    pub fn finish(&mut self, out: &mut [u8]) -> usize {
        let n = core::mem::take(&mut self.n) as usize;
        if n == 0 {
            return 0;
        }
        let mut quad = [0u8; 4];
        put(
            [self.carry[0], if n > 1 { self.carry[1] } else { 0 }, 0],
            &mut quad,
        );
        quad[3] = b'=';
        if n == 1 {
            quad[2] = b'=';
        }
        out[..4].copy_from_slice(&quad);
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn encode_all(data: &[u8], in_chunk: usize, out_chunk: usize) -> Vec<u8> {
        let mut enc = Encoder::new();
        let mut text = Vec::new();
        let mut buf = vec![0u8; out_chunk.max(4)];
        for piece in data.chunks(in_chunk.max(1)) {
            let mut piece = piece;
            while !piece.is_empty() {
                let (used, wrote) = enc.encode(piece, &mut buf);
                text.extend_from_slice(&buf[..wrote]);
                piece = &piece[used..];
                assert!(used > 0 || wrote > 0, "no progress");
            }
        }
        let n = enc.finish(&mut buf);
        text.extend_from_slice(&buf[..n]);
        text
    }

    fn decode_all(text: &[u8], in_chunk: usize, out_chunk: usize) -> Result<Vec<u8>, B64Error> {
        let mut dec = Decoder::new();
        let mut data = Vec::new();
        let mut buf = vec![0u8; out_chunk.max(1)];
        for piece in text.chunks(in_chunk.max(1)) {
            let mut piece = piece;
            while !piece.is_empty() {
                let (used, wrote) = dec.decode(piece, &mut buf)?;
                data.extend_from_slice(&buf[..wrote]);
                piece = &piece[used..];
                assert!(used > 0 || wrote > 0, "no progress");
            }
        }
        dec.finish()?;
        Ok(data)
    }

    #[test]
    fn rfc4648_vectors() {
        let cases: [(&str, &str); 7] = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (plain, text) in cases {
            assert_eq!(encode_all(plain.as_bytes(), 100, 100), text.as_bytes());
            assert_eq!(
                decode_all(text.as_bytes(), 100, 100).unwrap(),
                plain.as_bytes()
            );
            assert_eq!(
                decode_all(text.trim_end_matches('=').as_bytes(), 100, 100).unwrap(),
                plain.as_bytes()
            );
            assert_eq!(encoded_len(plain.len()), text.len());
        }
    }

    #[test]
    fn every_chunking_round_trips() {
        let data: Vec<u8> = (0..1000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let reference = encode_all(&data, usize::MAX, 4096);
        assert_eq!(reference.len(), encoded_len(data.len()));
        for in_chunk in [1, 2, 3, 4, 5, 7, 64, 333] {
            for out_chunk in [1, 2, 3, 4, 5, 7, 64, 333] {
                assert_eq!(
                    encode_all(&data, in_chunk, out_chunk),
                    reference,
                    "encode {in_chunk}/{out_chunk}"
                );
                assert_eq!(
                    decode_all(&reference, in_chunk, out_chunk).unwrap(),
                    data,
                    "decode {in_chunk}/{out_chunk}"
                );
            }
        }
        for len in 0..40 {
            let text = encode_all(&data[..len], 5, 9);
            assert_eq!(decode_all(&text, 3, 2).unwrap(), &data[..len]);
        }
    }

    #[test]
    fn url_alphabet_whitespace_and_errors() {
        assert_eq!(
            decode_all(b"-_-_", 4, 4).unwrap(),
            decode_all(b"+/+/", 4, 4).unwrap()
        );
        assert_eq!(decode_all(b"Zm9v\r\nYmFy\n", 3, 3).unwrap(), b"foobar");
        assert_eq!(decode_all(b"Zm9*", 4, 4), Err(B64Error::InvalidChar));
        assert_eq!(decode_all(b"Zm9vY", 4, 4), Err(B64Error::InvalidLength));
        assert_eq!(
            decode_all(b"Zg==Zg==", 4, 4),
            Err(B64Error::DataAfterPadding)
        );
        // The decoder is reusable after an error.
        let mut dec = Decoder::new();
        let mut out = [0u8; 8];
        assert!(dec.decode(b"Z!", &mut out).is_err());
        dec.reset();
        assert_eq!(dec.decode(b"Zm9v", &mut out).unwrap(), (4, 3));
    }

    #[test]
    fn decode_stops_when_output_is_full() {
        let mut dec = Decoder::new();
        let mut out = [0u8; 4];
        let (used, wrote) = dec.decode(b"Zm9vYmFy", &mut out).unwrap();
        assert_eq!((used, wrote), (6, 4));
        assert_eq!(&out, b"foob");
        let (used2, wrote2) = dec.decode(&b"Zm9vYmFy"[used..], &mut out).unwrap();
        assert_eq!((used2, wrote2, &out[..2]), (2, 2, &b"ar"[..]));
    }
}
