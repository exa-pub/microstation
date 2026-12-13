//! A streaming PNG decoder: fed with the file in pieces of any size, it hands out the picture
//! row by row and never holds more than two scan lines and the inflate window.
//!
//! Supported: every colour type (grey, RGB, palette, each with or without alpha) at every
//! legal bit depth, `tRNS` for palettes, all five filters. Not supported: interlaced files
//! (Adam7) — they are reported as such, and the bot keeps its generated character.
//! Checksums (chunk CRCs, Adler-32) are not verified: the bytes come over TLS, and a damaged
//! picture is at worst an odd-looking avatar.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use miniz_oxide::inflate::core::inflate_flags::{
    TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_IGNORE_ADLER32, TINFL_FLAG_PARSE_ZLIB_HEADER,
};
use miniz_oxide::inflate::core::{decompress, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;

use super::{ImageError, RowSink};

pub(crate) const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const WINDOW: usize = 32_768;

#[derive(Clone, Copy)]
struct Header {
    width: u32,
    height: u32,
    depth: u8,
    color: u8,
}

impl Header {
    fn channels(&self) -> usize {
        match self.color {
            0 | 3 => 1,
            4 => 2,
            2 => 3,
            _ => 4,
        }
    }

    /// Bytes per complete pixel, at least one (the distance the filters look back).
    fn bpp(&self) -> usize {
        (self.channels() * self.depth as usize).div_ceil(8).max(1)
    }

    fn row_bytes(&self) -> usize {
        (self.width as usize * self.channels() * self.depth as usize).div_ceil(8)
    }
}

enum Stage {
    Signature,
    /// Reading the 8 bytes of a chunk header.
    ChunkHead,
    /// Inside a chunk: `left` bytes of data, then 4 bytes of CRC.
    Chunk {
        kind: [u8; 4],
        left: u32,
    },
    Crc {
        left: u8,
    },
    Done,
}

/// The decoder. About 43 kB of heap while a picture is being read (inflate state and window)
/// plus two scan lines.
pub struct PngDecoder {
    stage: Stage,
    small: [u8; 13],
    small_len: usize,
    max_dim: u32,
    matte: [u8; 3],
    header: Option<Header>,
    palette: Vec<u8>,
    trns: Vec<u8>,
    inflater: Box<DecompressorOxide>,
    window: Vec<u8>,
    window_pos: usize,
    inflate_done: bool,
    /// The scan line being filled (filter byte first) and the one before it.
    line: Vec<u8>,
    prev: Vec<u8>,
    line_len: usize,
    rgb: Vec<u8>,
    y: u32,
}

impl PngDecoder {
    /// `max_dim`: largest width or height accepted. `matte`: what shows through transparent
    /// pixels.
    pub fn new(max_dim: u32, matte: [u8; 3]) -> Self {
        Self {
            stage: Stage::Signature,
            small: [0; 13],
            small_len: 0,
            max_dim,
            matte,
            header: None,
            palette: Vec::new(),
            trns: Vec::new(),
            inflater: Box::default(),
            window: Vec::new(),
            window_pos: 0,
            inflate_done: false,
            line: Vec::new(),
            prev: Vec::new(),
            line_len: 0,
            rgb: Vec::new(),
            y: 0,
        }
    }

    /// Every row was handed out.
    pub fn is_complete(&self) -> bool {
        self.header.is_some_and(|h| self.y >= h.height)
    }

    /// Feeds the next piece of the file. Rows that become complete go to `sink`.
    pub fn feed(&mut self, mut data: &[u8], sink: &mut impl RowSink) -> Result<(), ImageError> {
        while !data.is_empty() {
            match self.stage {
                Stage::Signature => {
                    if self.collect(&mut data, 8) {
                        if self.small[..8] != SIGNATURE {
                            return Err(ImageError::Format);
                        }
                        self.small_len = 0;
                        self.stage = Stage::ChunkHead;
                    }
                }
                Stage::ChunkHead => {
                    if self.collect(&mut data, 8) {
                        let s = &self.small;
                        let left = u32::from_be_bytes([s[0], s[1], s[2], s[3]]);
                        let kind = [s[4], s[5], s[6], s[7]];
                        self.small_len = 0;
                        if left > 0x7fff_ffff {
                            return Err(ImageError::Corrupt);
                        }
                        if self.header.is_none() && &kind != b"IHDR" {
                            return Err(ImageError::Corrupt);
                        }
                        self.stage = Stage::Chunk { kind, left };
                        if left == 0 {
                            self.chunk_end(kind)?;
                        }
                    }
                }
                Stage::Chunk { kind, left } => {
                    let take = data.len().min(left as usize);
                    let (piece, rest) = data.split_at(take);
                    data = rest;
                    let left = left - take as u32;
                    self.chunk_data(kind, piece, left == 0, sink)?;
                    self.stage = Stage::Chunk { kind, left };
                    if left == 0 {
                        self.chunk_end(kind)?;
                    }
                }
                Stage::Crc { left } => {
                    let take = data.len().min(left as usize);
                    data = &data[take..];
                    let left = left - take as u8;
                    self.stage = if left == 0 {
                        Stage::ChunkHead
                    } else {
                        Stage::Crc { left }
                    };
                }
                Stage::Done => break,
            }
        }
        Ok(())
    }

    /// Gathers `want` bytes in the small buffer; `true` when they are all there.
    fn collect(&mut self, data: &mut &[u8], want: usize) -> bool {
        let take = (want - self.small_len).min(data.len());
        self.small[self.small_len..self.small_len + take].copy_from_slice(&data[..take]);
        self.small_len += take;
        *data = &data[take..];
        self.small_len == want
    }

    fn chunk_end(&mut self, kind: [u8; 4]) -> Result<(), ImageError> {
        if &kind == b"IEND" {
            self.stage = Stage::Done;
            return if self.is_complete() {
                Ok(())
            } else {
                Err(ImageError::Corrupt)
            };
        }
        self.small_len = 0;
        self.stage = Stage::Crc { left: 4 };
        Ok(())
    }

    fn chunk_data(
        &mut self,
        kind: [u8; 4],
        piece: &[u8],
        last: bool,
        sink: &mut impl RowSink,
    ) -> Result<(), ImageError> {
        match &kind {
            b"IHDR" => {
                let mut piece = piece;
                if self.collect(&mut piece, 13) {
                    self.read_header(sink)?;
                } else if last {
                    return Err(ImageError::Corrupt);
                }
            }
            b"PLTE" => {
                if self.palette.len() + piece.len() > 768 {
                    return Err(ImageError::Corrupt);
                }
                self.palette.extend_from_slice(piece);
            }
            b"tRNS" => {
                // Only palette transparency is used; a colour key is ignored.
                if self.header.is_some_and(|h| h.color == 3) && self.trns.len() + piece.len() <= 256
                {
                    self.trns.extend_from_slice(piece);
                }
            }
            b"IDAT" => self.inflate(piece, sink)?,
            _ => {}
        }
        Ok(())
    }

    fn read_header(&mut self, sink: &mut impl RowSink) -> Result<(), ImageError> {
        let s = &self.small;
        let header = Header {
            width: u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
            height: u32::from_be_bytes([s[4], s[5], s[6], s[7]]),
            depth: s[8],
            color: s[9],
        };
        let (compression, filter, interlace) = (s[10], s[11], s[12]);
        self.small_len = 0;
        let depth_ok = match header.color {
            0 => matches!(header.depth, 1 | 2 | 4 | 8 | 16),
            3 => matches!(header.depth, 1 | 2 | 4 | 8),
            2 | 4 | 6 => matches!(header.depth, 8 | 16),
            _ => false,
        };
        if !depth_ok || compression != 0 || filter != 0 || interlace > 1 {
            return Err(ImageError::Corrupt);
        }
        if header.width == 0 || header.height == 0 {
            return Err(ImageError::Corrupt);
        }
        if header.width > self.max_dim || header.height > self.max_dim {
            return Err(ImageError::TooLarge);
        }
        if interlace != 0 {
            return Err(ImageError::Unsupported);
        }
        if !sink.size(header.width, header.height) {
            return Err(ImageError::TooLarge);
        }
        let row = header.row_bytes() + 1;
        self.line = vec![0; row];
        self.prev = vec![0; row];
        self.rgb = vec![0; header.width as usize * 3];
        self.window = vec![0; WINDOW];
        self.header = Some(header);
        Ok(())
    }

    fn inflate(&mut self, mut input: &[u8], sink: &mut impl RowSink) -> Result<(), ImageError> {
        if self.header.is_none() {
            return Err(ImageError::Corrupt);
        }
        let flags =
            TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_HAS_MORE_INPUT | TINFL_FLAG_IGNORE_ADLER32;
        while !self.inflate_done {
            let (status, used, written) = decompress(
                &mut self.inflater,
                input,
                &mut self.window,
                self.window_pos,
                flags,
            );
            input = &input[used..];
            let from = self.window_pos;
            self.window_pos = (self.window_pos + written) & (WINDOW - 1);
            // The window is only read here, while the scan lines are written: split borrows.
            let window = core::mem::take(&mut self.window);
            let fed = self.pixels(&window[from..from + written], sink);
            self.window = window;
            fed?;
            match status {
                TINFLStatus::Done => self.inflate_done = true,
                TINFLStatus::HasMoreOutput => {}
                TINFLStatus::NeedsMoreInput => break,
                _ => return Err(ImageError::Corrupt),
            }
            if input.is_empty() && written == 0 && used == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Takes inflated bytes: fills scan lines, unfilters and converts each complete one.
    fn pixels(&mut self, mut data: &[u8], sink: &mut impl RowSink) -> Result<(), ImageError> {
        let Some(header) = self.header else {
            return Err(ImageError::Corrupt);
        };
        while !data.is_empty() {
            if self.y >= header.height {
                // Bytes after the last row: ignored.
                return Ok(());
            }
            let take = (self.line.len() - self.line_len).min(data.len());
            self.line[self.line_len..self.line_len + take].copy_from_slice(&data[..take]);
            self.line_len += take;
            data = &data[take..];
            if self.line_len < self.line.len() {
                break;
            }
            self.unfilter(header.bpp())?;
            self.convert(&header);
            sink.row(self.y, &self.rgb);
            self.y += 1;
            self.line_len = 0;
            core::mem::swap(&mut self.line, &mut self.prev);
        }
        Ok(())
    }

    fn unfilter(&mut self, bpp: usize) -> Result<(), ImageError> {
        let (filter, line) = self.line.split_first_mut().ok_or(ImageError::Corrupt)?;
        let prev = &self.prev[1..];
        match *filter {
            0 => {}
            1 => {
                for i in bpp..line.len() {
                    line[i] = line[i].wrapping_add(line[i - bpp]);
                }
            }
            2 => {
                for (x, up) in line.iter_mut().zip(prev) {
                    *x = x.wrapping_add(*up);
                }
            }
            3 => {
                for i in 0..line.len() {
                    let left = if i >= bpp { line[i - bpp] } else { 0 };
                    line[i] =
                        line[i].wrapping_add(((u16::from(left) + u16::from(prev[i])) / 2) as u8);
                }
            }
            4 => {
                for i in 0..line.len() {
                    let a = if i >= bpp {
                        i16::from(line[i - bpp])
                    } else {
                        0
                    };
                    let b = i16::from(prev[i]);
                    let c = if i >= bpp {
                        i16::from(prev[i - bpp])
                    } else {
                        0
                    };
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    let predictor = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    line[i] = line[i].wrapping_add(predictor as u8);
                }
            }
            _ => return Err(ImageError::Corrupt),
        }
        Ok(())
    }

    /// The unfiltered scan line as RGB, transparency blended over the matte.
    fn convert(&mut self, header: &Header) {
        let line = &self.line[1..];
        let matte = self.matte;
        let blend = |c: u8, m: u8, a: u8| -> u8 {
            ((u32::from(c) * u32::from(a) + u32::from(m) * u32::from(255 - a) + 127) / 255) as u8
        };
        let wide = usize::from(header.depth == 16);
        // Sample `n` of a pixel made of whole bytes (the high byte of 16-bit samples).
        let step = 1 + wide;
        for (x, out) in self.rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            match header.color {
                0 | 3 => {
                    let value = if header.depth >= 8 {
                        line[x * step]
                    } else {
                        let depth = header.depth as usize;
                        let bit = x * depth;
                        let shift = 8 - depth - (bit & 7);
                        (line[bit >> 3] >> shift) & ((1u8 << depth) - 1)
                    };
                    if header.color == 3 {
                        let at = usize::from(value) * 3;
                        let rgb = self.palette.get(at..at + 3).unwrap_or(&[0, 0, 0]);
                        let alpha = self.trns.get(usize::from(value)).copied().unwrap_or(255);
                        for c in 0..3 {
                            out[c] = blend(rgb[c], matte[c], alpha);
                        }
                    } else {
                        // Grey: scale to eight bits.
                        let grey = match header.depth {
                            1 => value * 255,
                            2 => value * 85,
                            4 => value * 17,
                            _ => value,
                        };
                        out.fill(grey);
                    }
                }
                4 => {
                    let (grey, alpha) = (line[x * 2 * step], line[x * 2 * step + step]);
                    for c in 0..3 {
                        out[c] = blend(grey, matte[c], alpha);
                    }
                }
                2 => {
                    for c in 0..3 {
                        out[c] = line[(x * 3 + c) * step];
                    }
                }
                _ => {
                    let alpha = line[(x * 4 + 3) * step];
                    for c in 0..3 {
                        out[c] = blend(line[(x * 4 + c) * step], matte[c], alpha);
                    }
                }
            }
        }
    }
}
