//! The classic acoustic modem: the fallback sound, and the only one of firmware before the chime.
//!
//! # Signal
//!
//! * 64 tones on a 62.5 Hz grid, 1500 … 5437.5 Hz (`f_k = (24 + k) · 62.5 Hz`),
//!   split into four 1 kHz bands of 16 tones.
//! * A data symbol lasts [`SYM_LEN`] samples at 16 kHz (45 ms) and consists
//!   of four simultaneous tones, one per band. Each band carries 2 bits
//!   (4-FSK), so one symbol is one byte.
//! * The 16 tones of a band form four interleaved *tone sets* of 4 tones
//!   (250 Hz apart). Consecutive symbols cycle through the sets, so a tone
//!   frequency can only be reused after four symbols (180 ms): the
//!   reverberation tail of a symbol has decayed by the time it could be
//!   confused with a later one.
//! * The value → tone mapping is rotated by a fixed pseudo-random sequence
//!   (scrambler) so that repeated bytes do not repeat tones.
//!
//! # Frame
//!
//! ```text
//! lead-in  | preamble   | header     | data
//! 200 ms   | 8 symbols  | 4 symbols  | n = len + parity symbols
//! 1 kHz    | fixed      | len, coded | Reed-Solomon codeword over GF(256)
//! ```
//!
//! * preamble: 8 fixed two-tone symbols; the lower and the upper half of the
//!   band each walk through 8 tones spaced 250 Hz apart in Costas order
//!   (sharp time/frequency correlation).
//! * header: the payload length (one byte = two GF(16) symbols) encoded with
//!   an `[8, 2, 7]` Reed-Solomon code over GF(16) → 8 nibbles → 4 symbols,
//!   decoded by exhaustive soft-decision search.
//! * data: `payload ‖ parity`, `parity = max(len, 16)` bytes (rate 1/2),
//!   decoded with errors-and-erasures RS; the least reliable symbols are
//!   erased in successive attempts.

mod rx;
mod tx;

pub use rx::Receiver;
pub use tx::{modulate_f32, modulate_i16, Modulator};

pub use crate::modem::{ModemError, MAX_PAYLOAD, SAMPLE_RATE};

/// Symbol length in receiver samples (45 ms).
pub const SYM_LEN: usize = 720;
/// Number of tones.
pub const N_TONES: usize = 64;
/// Tone grid divisor: tone spacing is `SAMPLE_RATE / TONE_DIV` = 62.5 Hz.
pub const TONE_DIV: u32 = 256;
/// Grid index of tone 0 (`24 · 62.5 Hz = 1500 Hz`).
pub const TONE_FIRST: u32 = 24;
/// Number of preamble symbols.
pub const PREAMBLE_SYMS: usize = 8;
/// Number of header symbols.
pub const HEADER_SYMS: usize = 4;
/// Minimum number of Reed-Solomon parity bytes.
pub const MIN_PARITY: usize = 16;
/// Lead-in (amplifier wake-up tone) length in receiver samples (200 ms).
pub const LEAD_LEN: usize = 3200;
/// Trailing silence in receiver samples (80 ms).
pub const TAIL_LEN: usize = 1280;

pub(crate) const MAX_CODEWORD: usize = 2 * MAX_PAYLOAD;
pub(crate) const MAX_SYMS: usize = PREAMBLE_SYMS + HEADER_SYMS + MAX_CODEWORD;


/// Frequency of tone `k` in Hz.
pub fn tone_hz(k: usize) -> f32 {
    (TONE_FIRST as usize + k) as f32 * (SAMPLE_RATE as f32 / TONE_DIV as f32)
}

/// Number of parity bytes for a payload of `len` bytes.
pub fn parity_len(len: usize) -> usize {
    if len < MIN_PARITY {
        MIN_PARITY
    } else {
        len
    }
}

/// Number of symbols (preamble + header + data) of a frame carrying `len` bytes.
pub fn frame_symbols(len: usize) -> usize {
    PREAMBLE_SYMS + HEADER_SYMS + len + parity_len(len)
}

/// On-air duration in milliseconds of a frame carrying `len` bytes
/// (including lead-in and trailing silence).
pub fn frame_duration_ms(len: usize) -> u32 {
    let samples = LEAD_LEN + frame_symbols(len) * SYM_LEN + TAIL_LEN;
    (samples as u64 * 1000 / SAMPLE_RATE as u64) as u32
}

/// Preamble tone slots (multiplied by 4 → tone index inside the band), two
/// different order-8 Costas permutations.
const PREAMBLE_A: [u8; PREAMBLE_SYMS] = [0, 4, 6, 3, 1, 7, 2, 5];
const PREAMBLE_B: [u8; PREAMBLE_SYMS] = [5, 2, 7, 1, 3, 6, 4, 0];

/// Preamble slot indices (0‥7) of symbol `i` in the low and the high band.
pub(crate) fn preamble_slots(i: usize) -> (usize, usize) {
    (PREAMBLE_A[i] as usize, PREAMBLE_B[i] as usize)
}

/// Tone indices of the two tones of preamble symbol `i`.
pub(crate) fn preamble_tones(i: usize) -> (usize, usize) {
    (4 * PREAMBLE_A[i] as usize, 32 + 4 * PREAMBLE_B[i] as usize)
}

/// Tone index of preamble slot `s` (0‥15: 8 low-band then 8 high-band slots).
pub(crate) fn preamble_slot_tone(s: usize) -> usize {
    4 * s
}

/// Number of bands (simultaneous tones of a data symbol).
pub const BANDS: usize = 4;
/// Number of interleaved tone sets per band.
pub const SETS: usize = 4;
/// Marker for an unused tone slot of a symbol.
pub(crate) const NO_TONE: u8 = 0xff;

/// Scrambler byte for symbol `n` (counted from the first header symbol).
pub(crate) fn scramble(n: usize) -> u8 {
    let mut x = (n as u32).wrapping_mul(0x9E37_79B1) ^ 0x5bd1_e995;
    x ^= x >> 15;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    (x >> 8) as u8
}

/// Tone set (0‥3) used by symbol `n` (counted from the first header symbol).
/// The preamble uses set-0 tones, so the header starts with set 1.
#[inline]
pub(crate) fn tone_set(n: usize) -> usize {
    (n + 1) & (SETS - 1)
}

/// Tone index for 2-bit value `v` (after scrambling) in `band` for tone set `set`.
#[inline]
pub(crate) fn band_tone(band: usize, v: usize, set: usize) -> usize {
    band * 16 + v * SETS + set
}

/// Tone indices for byte `byte` sent as symbol `n` (counted from the first
/// header symbol). Band 0 carries the two most significant bits.
pub(crate) fn symbol_tones(n: usize, byte: u8) -> [u8; BANDS] {
    let s = scramble(n);
    let set = tone_set(n);
    let mut out = [0u8; BANDS];
    for (band, o) in out.iter_mut().enumerate() {
        let shift = 6 - 2 * band;
        let v = ((byte >> shift).wrapping_add(s >> shift) & 3) as usize;
        *o = band_tone(band, v, set) as u8;
    }
    out
}

fn gf16_mul(a: u8, b: u8) -> u8 {
    let mut r = 0u8;
    let mut a = a;
    let mut b = b;
    while b != 0 {
        if b & 1 != 0 {
            r ^= a;
        }
        a <<= 1;
        if a & 0x10 != 0 {
            a ^= 0x13;
        }
        b >>= 1;
    }
    r & 15
}

/// The header codeword for payload length `len`: 8 nibbles of an `[8,2,7]`
/// Reed-Solomon code over GF(16) (evaluations of `hi + lo·x` at 8 points).
pub(crate) fn header_nibbles(len: u8) -> [u8; 2 * HEADER_SYMS] {
    const POINTS: [u8; 8] = [1, 2, 4, 8, 3, 6, 12, 11];
    let (hi, lo) = (len >> 4, len & 15);
    let mut c = [0u8; 2 * HEADER_SYMS];
    for (j, v) in c.iter_mut().enumerate() {
        *v = hi ^ gf16_mul(lo, POINTS[j]);
    }
    c
}

/// Build the tone-pair sequence of a complete frame. Returns the symbol count.
pub(crate) fn build_symbols(payload: &[u8], out: &mut [[u8; BANDS]; MAX_SYMS]) -> Result<usize, ModemError> {
    let len = payload.len();
    if len == 0 || len > MAX_PAYLOAD {
        return Err(ModemError::BadLength);
    }
    let mut n = 0;
    for i in 0..PREAMBLE_SYMS {
        let (a, b) = preamble_tones(i);
        out[n] = [a as u8, b as u8, NO_TONE, NO_TONE];
        n += 1;
    }
    let hdr = header_nibbles(len as u8);
    for i in 0..HEADER_SYMS {
        out[n] = symbol_tones(i, hdr[2 * i] << 4 | hdr[2 * i + 1]);
        n += 1;
    }
    let p = parity_len(len);
    let mut parity = [0u8; MAX_PAYLOAD];
    crate::rs::encode::<crate::rs::Gf256>(payload, &mut parity[..p]);
    for (i, &byte) in payload.iter().chain(parity[..p].iter()).enumerate() {
        out[n] = symbol_tones(HEADER_SYMS + i, byte);
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn preamble_is_costas() {
        for p in [PREAMBLE_A, PREAMBLE_B] {
            let mut sorted = p;
            sorted.sort_unstable();
            assert_eq!(sorted, [0, 1, 2, 3, 4, 5, 6, 7]);
            for d in 1..8 {
                let mut seen = std::vec::Vec::new();
                for i in 0..8 - d {
                    let v = p[i + d] as i32 - p[i] as i32;
                    assert!(!seen.contains(&v), "repeated difference vector");
                    seen.push(v);
                }
            }
        }
    }

    #[test]
    fn header_code_has_distance_7() {
        for a in 0..=255u8 {
            for b in (a as u16 + 1)..=255 {
                let (ca, cb) = (header_nibbles(a), header_nibbles(b as u8));
                let same = ca.iter().zip(cb.iter()).filter(|(x, y)| x == y).count();
                assert!(same <= 1, "{a} vs {b}: {same} equal nibbles");
            }
        }
    }

    #[test]
    fn tone_reuse_distance_is_four_symbols() {
        for n in 0..300 {
            for byte in [0u8, 0x5a, 0xff, 0x1b] {
                let t = symbol_tones(n, byte);
                for (band, &tone) in t.iter().enumerate() {
                    assert_eq!(tone as usize / 16, band);
                    assert_eq!(tone as usize % SETS, tone_set(n));
                }
            }
            assert_ne!(tone_set(n), tone_set(n + 1));
            assert_ne!(tone_set(n), tone_set(n + 2));
            assert_ne!(tone_set(n), tone_set(n + 3));
        }
        // preamble tones are set-0 tones; the header must start on another set
        // and return to set 0 only three symbols after the preamble
        assert_eq!(preamble_tones(7).0 % SETS, 0);
        assert_eq!(preamble_tones(7).1 % SETS, 0);
        assert_eq!(tone_set(0), 1);
        assert_eq!(tone_set(3), 0);
    }

    #[test]
    fn symbol_mapping_is_a_bijection() {
        for n in [0usize, 1, 2, 3, 77] {
            let mut seen = std::collections::HashSet::new();
            for byte in 0..=255u8 {
                assert!(seen.insert(symbol_tones(n, byte)));
            }
        }
    }

    #[test]
    fn scrambler_is_reasonably_uniform() {
        let mut hist = [0u32; 4];
        for n in 0..1000 {
            for shift in [0, 2, 4, 6] {
                hist[(scramble(n) >> shift & 3) as usize] += 1;
            }
        }
        assert!(hist.iter().all(|&h| h > 900 && h < 1100), "{hist:?}");
    }

    #[test]
    fn durations() {
        assert_eq!(tone_hz(0), 1500.0);
        assert_eq!(tone_hz(63), 5437.5);
        assert_eq!(frame_symbols(56), 124);
        // 12-character password
        assert!(frame_duration_ms(56) < 6300, "{}", frame_duration_ms(56));
        // 63/64-character password
        assert!(frame_duration_ms(105) < 11000, "{}", frame_duration_ms(105));
    }
}
