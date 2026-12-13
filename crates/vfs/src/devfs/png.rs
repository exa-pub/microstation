//! A tiny streaming PNG encoder for RGB565 framebuffers.
//!
//! Output: 8-bit RGB, non-interlaced, one zlib stream made of a single
//! fixed-Huffman deflate block, split into IDAT chunks of about
//! [`IDAT_TARGET`] bytes or less. It is a *pull* encoder: [`PngEncoder::read`] fills
//! the caller's buffer and fetches screen rows only as it needs them, so it
//! plugs directly into a file `read` call.
//!
//! Compression: for every row the encoder filters the row with None, Sub
//! and Up and keeps the variant with the fewest bytes that start something
//! new. The filtered bytes are then matched greedily against the previous
//! byte and against the previous [`WINDOW_PIXELS`] pixels of the same row
//! (runs of equal bytes, runs of equal pixels, and the short repeats of
//! text and patterns). With the Up filter, anything that repeats vertically
//! becomes runs of zeros. Flat user-interface screens shrink to 1–2 % of
//! the raw RGB888 size and screens full of text to well under 10 %, while
//! noise ends up about 11 % larger than raw (9-bit literals).
//!
//! RAM: two rows of RGB565 (`4 * width` bytes), one filtered row
//! (`3 * width + 1`) and the chunk buffer ([`IDAT_TARGET`] + 32); about
//! 2.5 KB for a 320 pixel wide screen, in four separate allocations of less
//! than 1 KB each. No tables except a 16-entry CRC table in ROM.

use alloc::vec::Vec;

use crate::{Error, Result};

/// Fill level at which the chunk buffer is closed as one IDAT chunk.
pub const IDAT_TARGET: usize = 256;

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
/// How many pixels the matcher looks back in the current row (besides the
/// previous byte). 32 pixels catch the repeats of text and dither patterns;
/// larger windows gain little and cost time on incompressible rows.
pub const WINDOW_PIXELS: usize = 32;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const ADLER_MOD: u32 = 65521;

const FILTER_NONE: u8 = 0;
const FILTER_SUB: u8 = 1;
const FILTER_UP: u8 = 2;

const CRC_TABLE: [u32; 16] = [
    0x0000_0000,
    0x1DB7_1064,
    0x3B6E_20C8,
    0x26D9_30AC,
    0x76DC_4190,
    0x6B6B_51F4,
    0x4DB2_6158,
    0x5005_713C,
    0xEDB8_8320,
    0xF00F_9344,
    0xD6D6_A3E8,
    0xCB61_B38C,
    0x9B64_C2B0,
    0x86D3_D2D4,
    0xA00A_E278,
    0xBDBD_F21C,
];

/// CRC-32 (IEEE) of `data`, nibble-wise.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= b as u32;
        c = CRC_TABLE[(c & 15) as usize] ^ (c >> 4);
        c = CRC_TABLE[(c & 15) as usize] ^ (c >> 4);
    }
    !c
}

/// Expand an RGB565 pixel to 8-bit `[r, g, b]` (bit replication, so white
/// stays white).
#[inline]
pub fn rgb565_to_888(p: u16) -> [u8; 3] {
    let r = (p >> 11) as u8 & 0x1F;
    let g = (p >> 5) as u8 & 0x3F;
    let b = p as u8 & 0x1F;
    [
        (r << 3) | (r >> 2),
        (g << 2) | (g >> 4),
        (b << 3) | (b >> 2),
    ]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Nothing produced yet.
    Start,
    /// Inside the zlib stream.
    Rows,
    /// Everything has been generated (the tail may still be in `out`).
    Done,
}

/// Streaming PNG encoder. See the module docs.
pub struct PngEncoder {
    width: u16,
    height: u16,
    /// Next row to fetch.
    y: u16,
    cur: Vec<u16>,
    prev: Vec<u16>,
    /// Filter type byte followed by the filtered row.
    line: Vec<u8>,
    /// Next byte of `line` to compress (`line.len()` = fetch a new row).
    line_pos: usize,
    bits: u32,
    nbits: u8,
    adler_a: u32,
    adler_b: u32,
    /// Bytes ready to be handed to the reader.
    out: Vec<u8>,
    out_pos: usize,
    stage: Stage,
    /// Total number of bytes returned by `read`.
    pos: u64,
}

fn alloc_vec<T: Clone>(len: usize, fill: T) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Error::NoSpace)?;
    v.resize(len, fill);
    Ok(v)
}

impl PngEncoder {
    /// An encoder for an image of `width` x `height` pixels. Fails with
    /// `Invalid` for an empty image and `NoSpace` when out of memory.
    pub fn new(width: u16, height: u16) -> Result<PngEncoder> {
        if width == 0 || height == 0 {
            return Err(Error::Invalid);
        }
        let w = width as usize;
        let mut line = alloc_vec(3 * w + 1, 0u8)?;
        line.clear();
        let mut out = alloc_vec(IDAT_TARGET + 32, 0u8)?;
        out.clear();
        Ok(PngEncoder {
            width,
            height,
            y: 0,
            cur: alloc_vec(w, 0u16)?,
            prev: alloc_vec(w, 0u16)?,
            line,
            line_pos: 0,
            bits: 0,
            nbits: 0,
            adler_a: 1,
            adler_b: 0,
            out,
            out_pos: 0,
            stage: Stage::Start,
            pos: 0,
        })
    }

    /// Number of bytes produced so far.
    pub fn position(&self) -> u64 {
        self.pos
    }

    /// True once the whole image has been returned by [`PngEncoder::read`].
    pub fn is_finished(&self) -> bool {
        self.stage == Stage::Done && self.out_pos == self.out.len()
    }

    /// Produce the next bytes of the PNG file; returns 0 at the end.
    /// `row(y, pixels)` must fill `pixels` (one full row) with row `y`; rows
    /// are requested once each, top to bottom.
    pub fn read(&mut self, row: &mut dyn FnMut(u16, &mut [u16]), buf: &mut [u8]) -> usize {
        let mut n = 0;
        while n < buf.len() {
            if self.out_pos == self.out.len() {
                if self.stage == Stage::Done {
                    break;
                }
                self.fill(row);
            }
            let k = (buf.len() - n).min(self.out.len() - self.out_pos);
            buf[n..n + k].copy_from_slice(&self.out[self.out_pos..self.out_pos + k]);
            self.out_pos += k;
            n += k;
        }
        self.pos += n as u64;
        n
    }

    /// Refill `out` with the next piece of the file.
    fn fill(&mut self, row: &mut dyn FnMut(u16, &mut [u16])) {
        self.out.clear();
        self.out_pos = 0;
        if self.stage == Stage::Start {
            self.out.extend_from_slice(&SIGNATURE);
            self.out.extend_from_slice(&[0, 0, 0, 13]);
            self.out.extend_from_slice(b"IHDR");
            self.out
                .extend_from_slice(&(self.width as u32).to_be_bytes());
            self.out
                .extend_from_slice(&(self.height as u32).to_be_bytes());
            // 8 bits per sample, colour type 2 (RGB), deflate, adaptive
            // filtering, no interlace.
            self.out.extend_from_slice(&[8, 2, 0, 0, 0]);
            let crc = crc32(&self.out[12..]);
            self.out.extend_from_slice(&crc.to_be_bytes());
        }
        // Offset of the length field of the IDAT chunk being built.
        let chunk = self.out.len();
        self.out.extend_from_slice(&[0, 0, 0, 0]);
        self.out.extend_from_slice(b"IDAT");
        if self.stage == Stage::Start {
            // The zlib stream starts in the first IDAT chunk.
            // zlib header: deflate, 32 KB window, no dictionary, fastest.
            self.out.extend_from_slice(&[0x78, 0x01]);
            // Deflate block header: final block, fixed Huffman codes.
            self.put_bits(1, 1);
            self.put_bits(1, 2);
            self.stage = Stage::Rows;
        }
        // One step adds at most 3 bytes and the end of the stream at most 6,
        // so with the CRC and IEND the buffer never outgrows its capacity.
        while self.out.len() < IDAT_TARGET {
            if self.line_pos == self.line.len() {
                if self.y == self.height {
                    // End of block, pad to a byte, Adler-32 of the raw data.
                    self.put_symbol(256);
                    if self.nbits > 0 {
                        self.out.push(self.bits as u8);
                        self.bits = 0;
                        self.nbits = 0;
                    }
                    let adler = (self.adler_b << 16) | self.adler_a;
                    self.out.extend_from_slice(&adler.to_be_bytes());
                    self.stage = Stage::Done;
                    break;
                }
                self.load_row(row);
            }
            self.encode_step();
        }
        let len = (self.out.len() - chunk - 8) as u32;
        self.out[chunk..chunk + 4].copy_from_slice(&len.to_be_bytes());
        let crc = crc32(&self.out[chunk + 4..]);
        self.out.extend_from_slice(&crc.to_be_bytes());
        if self.stage == Stage::Done {
            self.out.extend_from_slice(&IEND);
        }
    }

    /// Fetch row `y`, pick its filter and leave the filtered bytes in `line`.
    fn load_row(&mut self, row: &mut dyn FnMut(u16, &mut [u16])) {
        row(self.y, &mut self.cur);
        // Try the candidates and keep the one with the lowest cost estimate
        // (on a tie the first: Up and Sub leave mostly zeros). The first row
        // has nothing above it: Up would be the same as None.
        let candidates: &[u8] = if self.y == 0 {
            &[FILTER_SUB, FILTER_NONE]
        } else {
            &[FILTER_UP, FILTER_SUB, FILTER_NONE]
        };
        let mut best = (u32::MAX, FILTER_NONE);
        let mut current = FILTER_NONE;
        for &filter in candidates {
            current = filter;
            filter_row(&mut self.line, filter, &self.cur, &self.prev);
            let cost = line_cost(&self.line);
            if cost < best.0 {
                best = (cost, filter);
            }
        }
        if current != best.1 {
            filter_row(&mut self.line, best.1, &self.cur, &self.prev);
        }
        self.line_pos = 0;

        for chunk in self.line.chunks(5552) {
            for &b in chunk {
                self.adler_a += b as u32;
                self.adler_b += self.adler_a;
            }
            self.adler_a %= ADLER_MOD;
            self.adler_b %= ADLER_MOD;
        }
        core::mem::swap(&mut self.cur, &mut self.prev);
        self.y += 1;
    }

    /// Emit one literal or one match at `line_pos`.
    fn encode_step(&mut self) {
        let i = self.line_pos;
        let (len, dist) = best_match(&self.line, i);
        if len >= MIN_MATCH {
            self.put_match(len, dist);
            self.line_pos += len;
        } else {
            let b = self.line[i];
            self.put_symbol(b as u16);
            self.line_pos += 1;
        }
    }

    /// Append `n` bits, least significant first.
    fn put_bits(&mut self, value: u32, n: u8) {
        self.bits |= value << self.nbits;
        self.nbits += n;
        while self.nbits >= 8 {
            self.out.push(self.bits as u8);
            self.bits >>= 8;
            self.nbits -= 8;
        }
    }

    /// Append a Huffman code (codes go most significant bit first).
    fn put_code(&mut self, code: u16, len: u8) {
        self.put_bits((code.reverse_bits() >> (16 - len)) as u32, len);
    }

    /// Literal/length symbol with the fixed code of RFC 1951 §3.2.6.
    fn put_symbol(&mut self, sym: u16) {
        match sym {
            0..=143 => self.put_code(0x30 + sym, 8),
            144..=255 => self.put_code(0x190 + (sym - 144), 9),
            256..=279 => self.put_code(sym - 256, 7),
            _ => self.put_code(0xC0 + (sym - 280), 8),
        }
    }

    fn put_match(&mut self, len: usize, dist: usize) {
        if len == MAX_MATCH {
            self.put_symbol(285);
        } else {
            let l = (len - MIN_MATCH) as u32;
            if l < 8 {
                self.put_symbol(257 + l as u16);
            } else {
                // Groups of four codes share a number of extra bits.
                let extra = (31 - l.leading_zeros()) as u8 - 2;
                self.put_symbol(261 + 4 * extra as u16 + ((l >> extra) & 3) as u16);
                self.put_bits(l & ((1 << extra) - 1), extra);
            }
        }
        let (code, extra, value) = distance_code(dist);
        self.put_code(code, 5);
        self.put_bits(value, extra);
    }
}

/// Write the filter type and the filtered bytes of row `cur` into `line`.
fn filter_row(line: &mut Vec<u8>, filter: u8, cur: &[u16], prev: &[u16]) {
    line.clear();
    line.push(filter);
    let mut left = [0u8; 3];
    for (&c, &u) in cur.iter().zip(prev.iter()) {
        let c = rgb565_to_888(c);
        let base = match filter {
            FILTER_SUB => left,
            FILTER_UP => rgb565_to_888(u),
            _ => [0; 3],
        };
        line.extend_from_slice(&[
            c[0].wrapping_sub(base[0]),
            c[1].wrapping_sub(base[1]),
            c[2].wrapping_sub(base[2]),
        ]);
        left = c;
    }
}

/// Longest match for the bytes at `i` among the candidate distances: the
/// previous byte and the previous [`WINDOW_PIXELS`] pixels. Returns
/// (length, distance); a length below [`MIN_MATCH`] means "emit a literal".
fn best_match(line: &[u8], i: usize) -> (usize, usize) {
    let max = (line.len() - i).min(MAX_MATCH);
    let mut best = (0, 0);
    if max < MIN_MATCH {
        return best;
    }
    let mut d = 1;
    while d <= i && d <= 3 * WINDOW_PIXELS {
        if line[i] == line[i - d] {
            let mut l = 1;
            while l < max && line[i + l] == line[i + l - d] {
                l += 1;
            }
            if l > best.0 {
                best = (l, d);
                if l == max {
                    break;
                }
            }
        }
        d = if d == 1 { 3 } else { d + 3 };
    }
    best
}

/// Deflate distance code, number of extra bits and their value.
fn distance_code(dist: usize) -> (u16, u8, u32) {
    let v = dist as u32 - 1;
    if v < 4 {
        return (v as u16, 0, 0);
    }
    let extra = (31 - v.leading_zeros()) as u8 - 1;
    let code = 2 * extra as u16 + 2 + ((v >> extra) & 1) as u16;
    (code, extra, v & ((1 << extra) - 1))
}

/// Cheap estimate of how badly `line` compresses: the number of bytes that
/// repeat neither the previous byte nor the byte of the previous pixel.
fn line_cost(line: &[u8]) -> u32 {
    let mut cost = 0;
    for i in 1..line.len() {
        if line[i] != line[i - 1] && (i < 3 || line[i] != line[i - 3]) {
            cost += 1;
        }
    }
    cost
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_and_colour() {
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(rgb565_to_888(0xFFFF), [255, 255, 255]);
        assert_eq!(rgb565_to_888(0), [0, 0, 0]);
        assert_eq!(rgb565_to_888(0xF800), [255, 0, 0]);
        assert_eq!(rgb565_to_888(0x07E0), [0, 255, 0]);
        assert_eq!(rgb565_to_888(0x001F), [0, 0, 255]);
        assert_eq!(rgb565_to_888(0x8410), [132, 130, 132]);
    }

    #[test]
    fn rejects_empty_images() {
        assert!(PngEncoder::new(0, 10).is_err());
        assert!(PngEncoder::new(10, 0).is_err());
    }

    #[test]
    fn structure_of_a_small_image() {
        let mut enc = PngEncoder::new(3, 2).unwrap();
        let mut rows = 0;
        let mut src = |y: u16, px: &mut [u16]| {
            assert_eq!(y, rows);
            rows += 1;
            px.fill(0xFFFF);
        };
        let mut file = Vec::new();
        let mut buf = [0u8; 7];
        loop {
            let n = enc.read(&mut src, &mut buf);
            if n == 0 {
                break;
            }
            file.extend_from_slice(&buf[..n]);
        }
        assert!(enc.is_finished());
        assert_eq!(enc.position(), file.len() as u64);
        assert_eq!(rows, 2);
        assert_eq!(&file[..8], &SIGNATURE);
        assert_eq!(&file[12..16], b"IHDR");
        assert_eq!(&file[16..24], &[0, 0, 0, 3, 0, 0, 0, 2]);
        assert_eq!(&file[file.len() - 12..], &IEND);
        // Walk the chunks and check every CRC.
        let mut p = 8;
        let mut kinds = Vec::new();
        while p < file.len() {
            let len = u32::from_be_bytes(file[p..p + 4].try_into().unwrap()) as usize;
            let crc = u32::from_be_bytes(file[p + 8 + len..p + 12 + len].try_into().unwrap());
            assert_eq!(crc32(&file[p + 4..p + 8 + len]), crc);
            kinds.push(file[p + 4..p + 8].to_vec());
            p += 12 + len;
        }
        assert_eq!(p, file.len());
        assert_eq!(
            kinds,
            [b"IHDR".to_vec(), b"IDAT".to_vec(), b"IEND".to_vec()]
        );
    }
}
