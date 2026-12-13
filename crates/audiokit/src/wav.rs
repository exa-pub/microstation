//! Streaming WAV (RIFF/WAVE) reader and writer for PCM16.
//!
//! The reader is incremental: feed it the file in pieces of any size and it yields the format
//! once and then the sample bytes as slices of the input. It tolerates extra chunks, odd-length
//! chunk padding and the "unknown length" data sizes that streaming writers produce (0 and
//! `0xFFFFFFFF`).

use core::fmt;

/// Size of the canonical header written by [`header`].
pub const HEADER_LEN: usize = 44;

/// Data length to announce when the length is not known up front.
pub const STREAMING: u32 = u32::MAX;

/// The canonical 44-byte header of a PCM16 mono file. `data_bytes` may be [`STREAMING`].
pub fn header(sample_rate: u32, data_bytes: u32) -> [u8; HEADER_LEN] {
    header_with(sample_rate, 1, data_bytes)
}

/// As [`header`], for any channel count.
pub fn header_with(sample_rate: u32, channels: u16, data_bytes: u32) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    let block = channels * 2;
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(
        &if data_bytes == STREAMING {
            STREAMING
        } else {
            data_bytes.saturating_add(36)
        }
        .to_le_bytes(),
    );
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&(sample_rate * u32::from(block)).to_le_bytes());
    h[32..34].copy_from_slice(&block.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

/// Bookkeeping for writing a WAV file whose length is not known at the start: write
/// [`WavWriter::start`], then sample bytes (count them with [`WavWriter::wrote`] or use
/// [`WavWriter::encode`]), and finally overwrite the first 44 bytes with
/// [`WavWriter::finish`] if the medium can seek. Readers accept the unpatched header too.
#[derive(Debug, Clone)]
pub struct WavWriter {
    sample_rate: u32,
    channels: u16,
    data_bytes: u32,
}

impl WavWriter {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels: channels.max(1),
            data_bytes: 0,
        }
    }

    /// The header to write first (announces a streaming length).
    pub fn start(&self) -> [u8; HEADER_LEN] {
        header_with(self.sample_rate, self.channels, STREAMING)
    }

    /// Converts samples to bytes and counts them; returns the bytes written to `out`.
    pub fn encode(&mut self, samples: &[i16], out: &mut [u8]) -> usize {
        let n = crate::pcm::samples_to_le(samples, out);
        self.wrote(n);
        n
    }

    /// Counts sample bytes written by other means.
    pub fn wrote(&mut self, bytes: usize) {
        self.data_bytes = self.data_bytes.saturating_add(bytes as u32);
    }

    pub fn data_bytes(&self) -> u32 {
        self.data_bytes
    }

    /// The final header, with the true lengths.
    pub fn finish(&self) -> [u8; HEADER_LEN] {
        header_with(self.sample_rate, self.channels, self.data_bytes)
    }
}

/// The `fmt ` chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavFormat {
    /// 1 = PCM, 3 = IEEE float, 6 = A-law, 7 = mu-law, 0xFFFE = extensible (then
    /// `format` holds the sub-format code).
    pub format: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
}

impl WavFormat {
    /// PCM, 16 bits: the only encoding the station uses.
    pub fn is_pcm16(&self) -> bool {
        self.format == 1 && self.bits == 16 && self.channels >= 1
    }
}

/// What [`WavReader::feed`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavItem<'a> {
    /// Nothing to report for the bytes consumed. Feed the rest of the input, if any (the
    /// reader stops right before the first sample byte), or more data.
    NeedMore,
    /// The format chunk. Always comes before any data.
    Format(WavFormat),
    /// Sample bytes (a slice of the input). May split a sample: use [`crate::pcm::LeDecoder`].
    Data(&'a [u8]),
    /// The data chunk ended; the rest of the input is not audio and was skipped.
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavError {
    /// Not a RIFF/WAVE file.
    NotWav,
    /// A data chunk before any format chunk, or a format chunk that is too short.
    BadFormat,
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WavError::NotWav => "not a RIFF/WAVE file",
            WavError::BadFormat => "missing or malformed WAV format chunk",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for WavError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Riff,
    ChunkHeader,
    Fmt { len: u32 },
    Skip { left: u32 },
    Data { left: Option<u32> },
    Done,
}

/// Incremental WAV parser. About 60 bytes of state.
#[derive(Debug, Clone)]
pub struct WavReader {
    state: State,
    /// Collects the fixed-size parts (RIFF header, chunk headers, the format chunk).
    buf: [u8; 20],
    fill: u8,
    format: Option<WavFormat>,
}

impl Default for WavReader {
    fn default() -> Self {
        Self::new()
    }
}

impl WavReader {
    pub const fn new() -> Self {
        Self {
            state: State::Riff,
            buf: [0; 20],
            fill: 0,
            format: None,
        }
    }

    /// The format, once seen.
    pub fn format(&self) -> Option<WavFormat> {
        self.format
    }

    /// True while positioned inside the data chunk: the next bytes fed are sample bytes.
    pub fn in_data(&self) -> bool {
        matches!(self.state, State::Data { .. })
    }

    /// True once the data chunk has ended.
    pub fn is_done(&self) -> bool {
        self.state == State::Done
    }

    /// Copies input into `buf` until it holds `want` bytes. Returns the bytes taken and
    /// whether the buffer is complete.
    fn collect(&mut self, input: &[u8], want: usize) -> (usize, bool) {
        let have = self.fill as usize;
        let take = (want - have).min(input.len());
        self.buf[have..have + take].copy_from_slice(&input[..take]);
        self.fill = (have + take) as u8;
        (take, have + take == want)
    }

    /// Parses the next piece of `input`. Returns the bytes consumed and what they were; call
    /// again with the rest. `(0, _)` only for empty input.
    pub fn feed<'a>(&mut self, input: &'a [u8]) -> Result<(usize, WavItem<'a>), WavError> {
        let mut used = 0;
        loop {
            let rest = &input[used..];
            if rest.is_empty() && !matches!(self.state, State::Done) {
                return Ok((used, WavItem::NeedMore));
            }
            match self.state {
                State::Riff => {
                    let (n, full) = self.collect(rest, 12);
                    used += n;
                    // Fail early on anything that does not start like a WAV file.
                    let have = self.fill as usize;
                    if self.buf[..have.min(4)] != b"RIFF"[..have.min(4)]
                        || (have > 8 && self.buf[8..have] != b"WAVE"[..have - 8])
                    {
                        return Err(WavError::NotWav);
                    }
                    if full {
                        self.fill = 0;
                        self.state = State::ChunkHeader;
                    }
                }
                State::ChunkHeader => {
                    let (n, full) = self.collect(rest, 8);
                    used += n;
                    if !full {
                        continue;
                    }
                    self.fill = 0;
                    let id = [self.buf[0], self.buf[1], self.buf[2], self.buf[3]];
                    let len =
                        u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
                    self.state = match &id {
                        b"fmt " => {
                            if len < 16 {
                                return Err(WavError::BadFormat);
                            }
                            State::Fmt { len }
                        }
                        b"data" => {
                            if self.format.is_none() {
                                return Err(WavError::BadFormat);
                            }
                            // Streaming writers announce 0 or 0xFFFFFFFF: take everything.
                            self.state = State::Data {
                                left: if len == 0 || len == STREAMING {
                                    None
                                } else {
                                    Some(len)
                                },
                            };
                            // Stop here so that the caller can see `in_data()` and size the
                            // next piece to its output buffer.
                            return Ok((used, WavItem::NeedMore));
                        }
                        _ => State::Skip {
                            left: len.saturating_add(len & 1),
                        },
                    };
                }
                State::Fmt { len } => {
                    // Bytes 0..16 are the classic header. An extensible header (format 0xFFFE)
                    // continues with 8 bytes and the sub-format GUID, whose first two bytes
                    // (offset 24) are the real format code. `fill` counts the bytes seen.
                    let seen = self.fill as usize;
                    let goal = if seen < 16 { 16 } else { 26 };
                    let take = (goal - seen).min(rest.len());
                    for (k, &byte) in rest[..take].iter().enumerate() {
                        match seen + k {
                            p @ 0..=15 => self.buf[p] = byte,
                            24 => self.buf[16] = byte,
                            25 => self.buf[17] = byte,
                            _ => {}
                        }
                    }
                    used += take;
                    let seen = seen + take;
                    self.fill = seen as u8;
                    let b = &self.buf;
                    let mut fmt = WavFormat {
                        format: u16::from_le_bytes([b[0], b[1]]),
                        channels: u16::from_le_bytes([b[2], b[3]]),
                        sample_rate: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                        bits: u16::from_le_bytes([b[14], b[15]]),
                    };
                    let extensible = fmt.format == 0xFFFE && len >= 26;
                    if (seen == 16 && !extensible) || seen == 26 {
                        if seen == 26 {
                            fmt.format = u16::from_le_bytes([b[16], b[17]]);
                        }
                        self.format = Some(fmt);
                        self.fill = 0;
                        self.state = State::Skip {
                            left: len - seen as u32 + (len & 1),
                        };
                        return Ok((used, WavItem::Format(fmt)));
                    }
                }
                State::Skip { left } => {
                    let n = (left as usize).min(rest.len());
                    used += n;
                    self.state = if n as u32 == left {
                        State::ChunkHeader
                    } else {
                        State::Skip {
                            left: left - n as u32,
                        }
                    };
                }
                State::Data { left: None } => {
                    return Ok((input.len(), WavItem::Data(rest)));
                }
                State::Data { left: Some(left) } => {
                    let n = (left as usize).min(rest.len());
                    self.state = if n as u32 == left {
                        State::Done
                    } else {
                        State::Data {
                            left: Some(left - n as u32),
                        }
                    };
                    return Ok((used + n, WavItem::Data(&rest[..n])));
                }
                State::Done => return Ok((input.len(), WavItem::End)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn read_all(file: &[u8], chunk: usize) -> Result<(Option<WavFormat>, Vec<u8>, bool), WavError> {
        let mut r = WavReader::new();
        let mut data = Vec::new();
        let mut ended = false;
        for piece in file.chunks(chunk.max(1)) {
            let mut piece = piece;
            while !piece.is_empty() {
                let (used, item) = r.feed(piece)?;
                match item {
                    WavItem::Data(d) => {
                        assert!(r.format().is_some(), "format comes first");
                        data.extend_from_slice(d);
                    }
                    WavItem::End => ended = true,
                    WavItem::Format(f) => assert_eq!(Some(f), r.format()),
                    WavItem::NeedMore => {}
                }
                assert!(used > 0);
                piece = &piece[used..];
            }
        }
        Ok((r.format(), data, ended || r.is_done()))
    }

    #[test]
    fn canonical_header_layout() {
        let h = header(16_000, 32_000);
        assert_eq!(&h[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 32_036);
        assert_eq!(&h[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(h[28..32].try_into().unwrap()), 32_000);
        assert_eq!(&h[32..36], &[2, 0, 16, 0]);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 32_000);
        assert_eq!(&header(24_000, STREAMING)[4..8], &[0xFF; 4]);
    }

    #[test]
    fn reads_what_the_writer_wrote_in_any_chunking() {
        let pcm: Vec<u8> = (0..999u32).map(|i| (i * 7) as u8).collect();
        let mut file = header(24_000, pcm.len() as u32).to_vec();
        file.extend_from_slice(&pcm);
        file.extend_from_slice(b"LIST\x04\x00\x00\x00abcd");
        for chunk in [1, 2, 3, 7, 11, 44, 45, 4096] {
            let (fmt, data, ended) = read_all(&file, chunk).unwrap();
            assert_eq!(
                fmt,
                Some(WavFormat {
                    format: 1,
                    channels: 1,
                    sample_rate: 24_000,
                    bits: 16
                })
            );
            assert!(fmt.unwrap().is_pcm16());
            assert_eq!(data, pcm, "chunk {chunk}");
            assert!(ended);
        }
    }

    #[test]
    fn extra_chunks_padding_and_streaming_lengths() {
        let pcm = [1u8, 2, 3, 4, 5, 6];
        // JUNK of odd length (padded) and a LIST chunk before fmt and data; fmt of 18 bytes.
        let mut file = Vec::new();
        file.extend_from_slice(b"RIFF\0\0\0\0WAVE");
        file.extend_from_slice(b"JUNK\x03\x00\x00\x00xyz\x00");
        file.extend_from_slice(b"fmt \x12\x00\x00\x00");
        file.extend_from_slice(&[
            1, 0, 2, 0, 0x44, 0xAC, 0, 0, 0x10, 0xB1, 2, 0, 4, 0, 16, 0, 0, 0,
        ]);
        file.extend_from_slice(b"LIST\x02\x00\x00\x00ab");
        for len in [0u32, STREAMING] {
            let mut f = file.clone();
            f.extend_from_slice(b"data");
            f.extend_from_slice(&len.to_le_bytes());
            f.extend_from_slice(&pcm);
            for chunk in [1, 5, 1000] {
                let (fmt, data, ended) = read_all(&f, chunk).unwrap();
                assert_eq!(
                    fmt,
                    Some(WavFormat {
                        format: 1,
                        channels: 2,
                        sample_rate: 44_100,
                        bits: 16
                    })
                );
                assert_eq!(data, pcm);
                assert!(!ended, "a streaming length never ends by itself");
            }
        }
    }

    #[test]
    fn extensible_format_reports_the_sub_format() {
        let mut file = Vec::new();
        file.extend_from_slice(b"RIFF\0\0\0\0WAVEfmt \x28\x00\x00\x00");
        file.extend_from_slice(&[
            0xFE, 0xFF, 1, 0, 0x80, 0x3E, 0, 0, 0, 0x7D, 0, 0, 2, 0, 16, 0,
        ]);
        file.extend_from_slice(&[22, 0, 16, 0, 4, 0, 0, 0]);
        file.extend_from_slice(&[
            1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71,
        ]);
        file.extend_from_slice(b"data\x02\x00\x00\x00\x09\x08");
        for chunk in [1, 3, 100] {
            let (fmt, data, _) = read_all(&file, chunk).unwrap();
            assert_eq!(
                fmt,
                Some(WavFormat {
                    format: 1,
                    channels: 1,
                    sample_rate: 16_000,
                    bits: 16
                })
            );
            assert_eq!(data, [9, 8]);
        }
    }

    #[test]
    fn rejects_other_files_early() {
        assert_eq!(read_all(b"OggS\0\0\0\0", 2).unwrap_err(), WavError::NotWav);
        assert_eq!(
            read_all(b"RIFFxxxxAVI ", 100).unwrap_err(),
            WavError::NotWav
        );
        assert_eq!(
            read_all(b"RIFFxxxxWAVEdata\x04\0\0\0abcd", 100).unwrap_err(),
            WavError::BadFormat
        );
        assert_eq!(
            read_all(b"RIFFxxxxWAVEfmt \x04\0\0\0abcd", 100).unwrap_err(),
            WavError::BadFormat
        );
        // An ID3 tag or an MP3 frame is not mistaken for a WAV file after the first byte.
        let mut r = WavReader::new();
        assert_eq!(r.feed(&[0xFF]).unwrap_err(), WavError::NotWav);
    }

    #[test]
    fn writer_counts_and_patches() {
        let mut w = WavWriter::new(16_000, 1);
        assert_eq!(&w.start()[40..44], &[0xFF; 4]);
        let mut out = [0u8; 8];
        assert_eq!(w.encode(&[1, -1, 2], &mut out), 6);
        w.wrote(10);
        assert_eq!(w.data_bytes(), 16);
        assert_eq!(w.finish(), header(16_000, 16));
    }
}
