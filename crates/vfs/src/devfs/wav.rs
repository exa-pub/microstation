//! WAV helpers: the header written by `/dev/mic.wav` and the incremental
//! parser behind `/dev/speaker`.

use crate::{Error, Result};

/// Length of the canonical PCM WAV header.
pub const WAV_HEADER_LEN: usize = 44;

/// Header of a PCM16 mono WAV file with `samples` samples.
pub fn wav_header(rate: u32, samples: u32) -> [u8; WAV_HEADER_LEN] {
    let data = samples.saturating_mul(2);
    let mut h = [0u8; WAV_HEADER_LEN];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&data.saturating_add(36).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&rate.saturating_mul(2).to_le_bytes()); // bytes per second
    h[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

/// `left` value of a data chunk that lasts until the end of the stream.
const UNBOUNDED: u32 = u32::MAX;
const FORMAT_PCM: u16 = 1;
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// Collecting the first four bytes to tell WAV from raw PCM.
    Probe,
    /// Collecting the rest of the 12-byte RIFF header.
    Riff,
    /// Collecting the 8-byte header of the next chunk.
    ChunkHeader,
    /// Collecting the start of the `fmt ` chunk; `rest` bytes follow it.
    Fmt { rest: u32 },
    /// Skipping `left` bytes of a chunk that is not interesting.
    Skip { left: u32 },
    /// Inside sample data. `pad`: a padding byte follows the chunk.
    Data { left: u32, pad: bool },
}

/// What one call of [`WavParser::push`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// Input bytes used up.
    pub consumed: usize,
    /// Samples written to the output block.
    pub samples: usize,
}

/// Incremental parser for a WAV (or raw PCM16LE mono) byte stream that
/// arrives in arbitrary pieces. Produces PCM16 mono samples.
///
/// The state is small and `Copy`, so it can live in a handle table.
#[derive(Clone, Copy)]
pub struct WavParser {
    stage: Stage,
    /// Header bytes being collected.
    buf: [u8; 26],
    have: u8,
    need: u8,
    channels: u8,
    /// Bytes per sample of one channel (1 or 2).
    width: u8,
    rate: u32,
    have_fmt: bool,
    /// True once sample data has started (the rate is final).
    saw_data: bool,
    /// Bytes of an incomplete frame.
    frame: [u8; 4],
    frame_len: u8,
}

impl WavParser {
    /// `raw_rate` is the sample rate assumed for data without a RIFF header.
    pub const fn new(raw_rate: u32) -> WavParser {
        WavParser {
            stage: Stage::Probe,
            buf: [0; 26],
            have: 0,
            need: 4,
            channels: 1,
            width: 2,
            rate: raw_rate,
            have_fmt: false,
            saw_data: false,
            frame: [0; 4],
            frame_len: 0,
        }
    }

    /// The sample rate, known once the sample data has been reached.
    pub fn rate(&self) -> Option<u32> {
        if self.saw_data {
            Some(self.rate)
        } else {
            None
        }
    }

    /// Move input bytes into `buf` until it holds `need` bytes; returns the
    /// number of bytes taken.
    fn collect(&mut self, input: &[u8]) -> usize {
        let k = ((self.need - self.have) as usize).min(input.len());
        self.buf[self.have as usize..self.have as usize + k].copy_from_slice(&input[..k]);
        self.have += k as u8;
        k
    }

    fn expect(&mut self, stage: Stage, need: u8) {
        self.stage = stage;
        self.have = 0;
        self.need = need;
    }

    fn decode(&self) -> i16 {
        let f = &self.frame;
        let s8 = |b: u8| ((b as i16) - 128) << 8;
        match (self.channels, self.width) {
            (1, 2) => i16::from_le_bytes([f[0], f[1]]),
            (2, 2) => {
                let l = i16::from_le_bytes([f[0], f[1]]) as i32;
                let r = i16::from_le_bytes([f[2], f[3]]) as i32;
                ((l + r) >> 1) as i16
            }
            (1, 1) => s8(f[0]),
            _ => ((s8(f[0]) as i32 + s8(f[1]) as i32) >> 1) as i16,
        }
    }

    fn parse_fmt(&mut self) -> Result<()> {
        let b = &self.buf;
        let mut tag = u16::from_le_bytes([b[0], b[1]]);
        let channels = u16::from_le_bytes([b[2], b[3]]);
        let rate = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        let bits = u16::from_le_bytes([b[14], b[15]]);
        if tag == FORMAT_EXTENSIBLE && self.need >= 26 {
            // The real format is the start of the sub-format GUID.
            tag = u16::from_le_bytes([b[24], b[25]]);
        }
        if rate == 0 || channels == 0 {
            return Err(Error::Invalid);
        }
        if tag != FORMAT_PCM || channels > 2 || (bits != 8 && bits != 16) {
            return Err(Error::Unsupported);
        }
        self.channels = channels as u8;
        self.width = (bits / 8) as u8;
        self.rate = rate;
        self.have_fmt = true;
        Ok(())
    }

    /// Feed the next bytes of the stream. Samples are written to `out`
    /// (which must hold at least two); the call returns when the input is
    /// used up or `out` is full, so call it again with the rest of the
    /// input until `consumed` covers everything.
    ///
    /// Errors: `Invalid` for a malformed file, `Unsupported` for a valid
    /// WAV in an encoding other than 8/16-bit PCM with one or two channels.
    pub fn push(&mut self, input: &[u8], out: &mut [i16]) -> Result<Step> {
        debug_assert!(out.len() >= 2);
        let mut i = 0;
        let mut o = 0;
        loop {
            match self.stage {
                Stage::Probe => {
                    i += self.collect(&input[i..]);
                    if self.have < self.need {
                        break;
                    }
                    if &self.buf[..4] == b"RIFF" {
                        // Keep the four bytes, collect the other eight.
                        self.stage = Stage::Riff;
                        self.need = 12;
                    } else {
                        if out.len() - o < 2 {
                            break;
                        }
                        // Raw PCM16LE mono: the probe bytes are two samples.
                        out[o] = i16::from_le_bytes([self.buf[0], self.buf[1]]);
                        out[o + 1] = i16::from_le_bytes([self.buf[2], self.buf[3]]);
                        o += 2;
                        self.saw_data = true;
                        self.frame_len = 0;
                        self.expect(
                            Stage::Data {
                                left: UNBOUNDED,
                                pad: false,
                            },
                            0,
                        );
                    }
                }
                Stage::Riff => {
                    i += self.collect(&input[i..]);
                    if self.have < self.need {
                        break;
                    }
                    if &self.buf[8..12] != b"WAVE" {
                        return Err(Error::Invalid);
                    }
                    self.expect(Stage::ChunkHeader, 8);
                }
                Stage::ChunkHeader => {
                    i += self.collect(&input[i..]);
                    if self.have < self.need {
                        break;
                    }
                    let b = self.buf;
                    let size = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                    let padded = size.saturating_add(size & 1);
                    match &b[..4] {
                        b"fmt " => {
                            if size < 16 {
                                return Err(Error::Invalid);
                            }
                            let need = size.min(26);
                            self.expect(
                                Stage::Fmt {
                                    rest: padded - need,
                                },
                                need as u8,
                            );
                        }
                        b"data" => {
                            if !self.have_fmt {
                                return Err(Error::Invalid);
                            }
                            self.saw_data = true;
                            self.frame_len = 0;
                            // Streaming writers that cannot seek back leave
                            // the length at 0 or at the maximum.
                            let stage = if size == 0 || size == u32::MAX {
                                Stage::Data {
                                    left: UNBOUNDED,
                                    pad: false,
                                }
                            } else {
                                Stage::Data {
                                    left: size,
                                    pad: size & 1 == 1,
                                }
                            };
                            self.expect(stage, 0);
                        }
                        _ => self.expect(Stage::Skip { left: padded }, 0),
                    }
                }
                Stage::Fmt { rest } => {
                    i += self.collect(&input[i..]);
                    if self.have < self.need {
                        break;
                    }
                    self.parse_fmt()?;
                    self.expect(Stage::Skip { left: rest }, 0);
                }
                Stage::Skip { left } => {
                    if left == 0 {
                        self.expect(Stage::ChunkHeader, 8);
                        continue;
                    }
                    let k = (left as usize).min(input.len() - i);
                    if k == 0 {
                        break;
                    }
                    i += k;
                    self.stage = Stage::Skip {
                        left: left - k as u32,
                    };
                }
                Stage::Data { left, pad } => {
                    if left == 0 {
                        // An incomplete last frame is dropped.
                        self.frame_len = 0;
                        self.expect(Stage::Skip { left: pad as u32 }, 0);
                        continue;
                    }
                    if i == input.len() || o == out.len() {
                        break;
                    }
                    let frame_size = self.channels * self.width;
                    let avail = if left == UNBOUNDED {
                        input.len() - i
                    } else {
                        (left as usize).min(input.len() - i)
                    };
                    let mut k = 0;
                    while k < avail && o < out.len() {
                        self.frame[self.frame_len as usize] = input[i + k];
                        self.frame_len += 1;
                        k += 1;
                        if self.frame_len == frame_size {
                            out[o] = self.decode();
                            o += 1;
                            self.frame_len = 0;
                        }
                    }
                    i += k;
                    if left != UNBOUNDED {
                        self.stage = Stage::Data {
                            left: left - k as u32,
                            pad,
                        };
                    }
                }
            }
        }
        Ok(Step {
            consumed: i,
            samples: o,
        })
    }

    /// The stream has ended. Returns the number of samples written to `out`
    /// (0 or 1: a raw stream shorter than the probe), or `Invalid` if a WAV
    /// file ended before its sample data began. A data chunk that is shorter
    /// than announced is fine: everything received has been played.
    pub fn finish(&mut self, out: &mut [i16]) -> Result<usize> {
        match self.stage {
            Stage::Probe => {
                let mut n = 0;
                if self.have >= 2 && !out.is_empty() {
                    out[0] = i16::from_le_bytes([self.buf[0], self.buf[1]]);
                    self.saw_data = true;
                    n = 1;
                }
                self.expect(
                    Stage::Data {
                        left: UNBOUNDED,
                        pad: false,
                    },
                    0,
                );
                Ok(n)
            }
            _ if self.saw_data => Ok(0),
            _ => Err(Error::Invalid),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn run(parser: &mut WavParser, pieces: &[&[u8]]) -> Result<Vec<i16>> {
        let mut all = Vec::new();
        let mut block = [0i16; 5];
        for piece in pieces {
            let mut off = 0;
            while off < piece.len() {
                let step = parser.push(&piece[off..], &mut block)?;
                assert!(step.consumed > 0 || step.samples > 0, "no progress");
                off += step.consumed;
                all.extend_from_slice(&block[..step.samples]);
            }
        }
        let n = parser.finish(&mut block)?;
        all.extend_from_slice(&block[..n]);
        Ok(all)
    }

    fn wav(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut v = b"RIFF\0\0\0\0WAVE".to_vec();
        for (id, body) in chunks {
            v.extend_from_slice(*id);
            v.extend_from_slice(&(body.len() as u32).to_le_bytes());
            v.extend_from_slice(body);
            if body.len() % 2 == 1 {
                v.push(0);
            }
        }
        v
    }

    fn fmt(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * channels as u32 * bits as u32 / 8).to_le_bytes());
        v.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v
    }

    #[test]
    fn header_roundtrips_through_the_parser() {
        let mut file = wav_header(22050, 3).to_vec();
        for s in [1i16, -2, 30000] {
            file.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(&file[4..8], &(36u32 + 6).to_le_bytes());
        let mut p = WavParser::new(16000);
        assert_eq!(p.rate(), None);
        assert_eq!(run(&mut p, &[&file]).unwrap(), [1, -2, 30000]);
        assert_eq!(p.rate(), Some(22050));
    }

    #[test]
    fn every_split_point() {
        let f = fmt(1, 2, 8000, 16);
        let mut data = Vec::new();
        for (l, r) in [
            (100i16, 300i16),
            (-100, -301),
            (32767, 32767),
            (-32768, -32768),
        ] {
            data.extend_from_slice(&l.to_le_bytes());
            data.extend_from_slice(&r.to_le_bytes());
        }
        let file = wav(&[
            (b"LIST", b"odd"),
            (b"fmt ", &f),
            (b"fact", &[0; 4]),
            (b"data", &data),
            (b"LIST", b"trailer!"),
        ]);
        let expect = [200i16, -201, 32767, -32768];
        for a in 0..=file.len() {
            for b in a..=file.len() {
                let mut p = WavParser::new(16000);
                let got = run(&mut p, &[&file[..a], &file[a..b], &file[b..]]).unwrap();
                assert_eq!(got, expect, "split {a}/{b}");
                assert_eq!(p.rate(), Some(8000));
            }
        }
    }

    #[test]
    fn eight_bit_and_extensible() {
        let file = wav(&[
            (b"fmt ", &fmt(1, 1, 11025, 8)),
            (b"data", &[128, 0, 255, 129, 7]),
        ]);
        let mut p = WavParser::new(16000);
        assert_eq!(
            run(&mut p, &[&file]).unwrap(),
            [0, -32768, 32512, 256, -30976]
        );
        assert_eq!(p.rate(), Some(11025));

        let file = wav(&[
            (b"fmt ", &fmt(1, 2, 8000, 8)),
            (b"data", &[128, 130, 0, 255, 9]),
        ]);
        let mut p = WavParser::new(16000);
        assert_eq!(run(&mut p, &[&file]).unwrap(), [256, -128]);

        // WAVE_FORMAT_EXTENSIBLE with the PCM sub-format.
        let mut f = fmt(FORMAT_EXTENSIBLE, 1, 48000, 16);
        f.extend_from_slice(&22u16.to_le_bytes());
        f.extend_from_slice(&[16, 0, 4, 0, 0, 0]);
        f.extend_from_slice(&[
            1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71,
        ]);
        assert_eq!(f.len(), 40);
        let file = wav(&[(b"fmt ", &f), (b"data", &[5, 0, 6, 0])]);
        let mut p = WavParser::new(16000);
        assert_eq!(run(&mut p, &[&file]).unwrap(), [5, 6]);
        assert_eq!(p.rate(), Some(48000));
    }

    #[test]
    fn streaming_lengths_and_truncation() {
        for size in [0u32, u32::MAX] {
            let mut file = wav(&[(b"fmt ", &fmt(1, 1, 16000, 16))]);
            file.extend_from_slice(b"data");
            file.extend_from_slice(&size.to_le_bytes());
            file.extend_from_slice(&[1, 0, 2, 0, 3]);
            let mut p = WavParser::new(8000);
            assert_eq!(run(&mut p, &[&file]).unwrap(), [1, 2]);
        }
        // Shorter than announced: play what is there.
        let mut file = wav(&[(b"fmt ", &fmt(1, 1, 16000, 16))]);
        file.extend_from_slice(b"data");
        file.extend_from_slice(&100u32.to_le_bytes());
        file.extend_from_slice(&[1, 0, 2, 0]);
        let mut p = WavParser::new(8000);
        assert_eq!(run(&mut p, &[&file]).unwrap(), [1, 2]);
    }

    #[test]
    fn raw_pcm() {
        let bytes = [1u8, 0, 2, 0, 3, 0, 0xFF, 0xFF, 9];
        for a in 0..=bytes.len() {
            let mut p = WavParser::new(12345);
            assert_eq!(
                run(&mut p, &[&bytes[..a], &bytes[a..]]).unwrap(),
                [1, 2, 3, -1]
            );
            assert_eq!(p.rate(), Some(12345));
        }
        let mut p = WavParser::new(1);
        assert_eq!(run(&mut p, &[]).unwrap(), []);
        assert_eq!(p.rate(), None);
        let mut p = WavParser::new(1);
        assert_eq!(run(&mut p, &[&[7]]).unwrap(), []);
        assert_eq!(p.rate(), None);
        let mut p = WavParser::new(1);
        assert_eq!(run(&mut p, &[&[7, 1, 9]]).unwrap(), [0x107]);
        assert_eq!(p.rate(), Some(1));
    }

    #[test]
    fn malformed() {
        let bad = |file: &[u8]| run(&mut WavParser::new(16000), &[file]);
        assert_eq!(bad(b"RIFF\0\0\0\0AVI LIST"), Err(Error::Invalid));
        assert_eq!(bad(b"RIFF"), Err(Error::Invalid));
        assert_eq!(bad(b"RIFF\0\0\0\0WAVE"), Err(Error::Invalid));
        assert_eq!(bad(&wav(&[(b"data", &[1, 2])])), Err(Error::Invalid));
        assert_eq!(bad(&wav(&[(b"fmt ", &[1, 0, 1, 0])])), Err(Error::Invalid));
        assert_eq!(
            bad(&wav(&[(b"fmt ", &fmt(1, 1, 8000, 16))])),
            Err(Error::Invalid)
        );
        assert_eq!(
            bad(&wav(&[(b"fmt ", &fmt(1, 1, 8000, 16))])[..30]),
            Err(Error::Invalid)
        );
        assert_eq!(
            bad(&wav(&[(b"fmt ", &fmt(1, 1, 0, 16)), (b"data", &[])])),
            Err(Error::Invalid)
        );
        assert_eq!(
            bad(&wav(&[(b"fmt ", &fmt(1, 0, 8000, 16)), (b"data", &[])])),
            Err(Error::Invalid)
        );
        for f in [
            fmt(3, 1, 8000, 32),
            fmt(1, 1, 8000, 24),
            fmt(1, 6, 8000, 16),
            fmt(7, 1, 8000, 8),
        ] {
            assert_eq!(
                bad(&wav(&[(b"fmt ", &f), (b"data", &[0; 8])])),
                Err(Error::Unsupported)
            );
        }
        // A chunk with an absurd length just swallows the rest.
        let mut file = wav(&[(b"fmt ", &fmt(1, 1, 8000, 16))]);
        file.extend_from_slice(b"junk\xFF\xFF\xFF\xFFabcdef");
        assert_eq!(bad(&file), Err(Error::Invalid));
    }
}
