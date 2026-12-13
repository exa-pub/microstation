//! The acoustic modem: a pentatonic chime.
//!
//! # Signal
//!
//! * 12 notes of the C-major pentatonic scale from C5 to D7 (523 … 2349 Hz, [`NOTE_HZ`]); any
//!   two of them form a consonant interval.
//! * A data symbol lasts [`SYM_LEN`] samples at 16 kHz (60 ms, 16.7 notes a second) and is
//!   two notes struck together, like soft mallets: a 4 ms raised-cosine attack, then an
//!   exponential decay (time constant 70 ms). The ring of a symbol's notes is cut by a 12 ms
//!   fade once the next symbol has been struck.
//! * Two of twelve notes are 66 pairs; 64 of them carry 6 bits. The value is whitened by a
//!   fixed pseudo-random sequence first, so repeated data does not repeat notes.
//! * Notes are quieter towards the top (−2 dB per octave), as a chime's are.
//!
//! # Frame
//!
//! ```text
//! lead-in  | preamble        | header     | data                          | tail
//! 200 ms   | 8 single notes  | 6 symbols  | D data + P parity symbols     | 160 ms
//! C5 tone  | a fixed melody  | len, coded | Reed-Solomon over GF(64)      | ring-out
//! ```
//!
//! * preamble: the melody C5 D6 A6 C6 E5 D7 G5 G6 (eight notes of the scale in the order of a
//!   Costas array: sharp in time and in frequency), one note per symbol, struck twice as hard
//!   as a data note.
//! * header: the payload length (1 … 127) as a `[6, 2, 5]` Reed-Solomon code word over GF(64),
//!   decoded by exhaustive soft-decision search over the allowed lengths.
//! * data: the payload's bits, 6 per symbol (`D = ⌈8·len / 6⌉`), and `P = max(D, 16)` parity
//!   symbols, split into `K` Reed-Solomon code words over GF(64) (at most 62 symbols each)
//!   that are interleaved symbol by symbol: a burst of lost symbols is spread over all of
//!   them. One wrong symbol is one wrong code-word symbol.
//!
//! A 56-byte frame (a password of up to 15 bytes) lasts 10.2 s.

mod rx;
mod tx;

pub use rx::Receiver;
pub use tx::{modulate_f32, modulate_i16, Modulator};

use crate::rs::Gf64;

pub use crate::modem::{ModemError, MAX_PAYLOAD, SAMPLE_RATE};

/// Symbol length in receiver samples (60 ms).
pub const SYM_LEN: usize = 960;
/// Number of notes.
pub const N_NOTES: usize = 12;
/// The notes, Hz: the C-major pentatonic scale from C5 to D7.
pub const NOTE_HZ: [f32; N_NOTES] = [
    523.251, 587.33, 659.255, 783.991, 880.0, 1046.502, 1174.659, 1318.51, 1567.982, 1760.0, 2093.004, 2349.318,
];
/// Relative amplitude of every note (−2 dB per octave above C5).
pub const NOTE_GAIN: [f32; N_NOTES] =
    [1.0, 0.9622, 0.9260, 0.8742, 0.8413, 0.7942, 0.7643, 0.7355, 0.6944, 0.6682, 0.6309, 0.6071];
/// Bits per data symbol.
pub const BITS_PER_SYM: usize = 6;
/// Number of preamble symbols.
pub const PREAMBLE_SYMS: usize = 8;
/// Number of header symbols.
pub const HEADER_SYMS: usize = 6;
/// Minimum number of Reed-Solomon parity symbols.
pub const MIN_PARITY: usize = 16;
/// Longest Reed-Solomon code word the frame uses (GF(64) allows 63).
pub const MAX_CODEWORD_LEN: usize = 62;
/// Lead-in (amplifier wake-up tone) length in receiver samples (200 ms).
pub const LEAD_LEN: usize = 3200;
/// Tail (the last notes ring out) in receiver samples (160 ms).
pub const TAIL_LEN: usize = 2560;

/// Attack of a note, receiver samples (4 ms).
pub(crate) const ATTACK: f32 = 64.0;
/// Decay time constant of a note, receiver samples (70 ms).
pub(crate) const DECAY: f32 = 1120.0;
/// Fade of a note's ring after the next symbol was struck, receiver samples (12 ms).
pub(crate) const RING_CUT: f32 = 192.0;

/// Data symbols (without parity) of a payload of `len` bytes.
pub fn data_symbols(len: usize) -> usize {
    (8 * len).div_ceil(BITS_PER_SYM)
}

/// Parity symbols of a payload of `len` bytes.
pub fn parity_symbols(len: usize) -> usize {
    data_symbols(len).max(MIN_PARITY)
}

/// Number of interleaved Reed-Solomon code words of a payload of `len` bytes.
pub fn codewords(len: usize) -> usize {
    (data_symbols(len) + parity_symbols(len)).div_ceil(MAX_CODEWORD_LEN)
}

/// Symbols after the header (data and parity) of a payload of `len` bytes.
pub fn coded_symbols(len: usize) -> usize {
    data_symbols(len) + parity_symbols(len)
}

pub(crate) const MAX_CODED: usize = 2 * (8 * MAX_PAYLOAD).div_ceil(BITS_PER_SYM);
pub(crate) const MAX_SYMS: usize = PREAMBLE_SYMS + HEADER_SYMS + MAX_CODED;

/// Number of symbols (preamble + header + data) of a frame carrying `len` bytes.
pub fn frame_symbols(len: usize) -> usize {
    PREAMBLE_SYMS + HEADER_SYMS + coded_symbols(len)
}

/// On-air duration in milliseconds of a frame carrying `len` bytes
/// (including lead-in and tail).
pub fn frame_duration_ms(len: usize) -> u32 {
    let samples = LEAD_LEN + frame_symbols(len) * SYM_LEN + TAIL_LEN;
    (samples as u64 * 1000 / SAMPLE_RATE as u64) as u32
}


/// The preamble melody (note indices): C5 D6 A6 C6 E5 D7 G5 G6. Eight notes of the scale
/// `[0, 2, 3, 5, 6, 8, 9, 11]` in the order of the Costas array `[0, 4, 6, 3, 1, 7, 2, 5]`.
pub(crate) const PREAMBLE: [u8; PREAMBLE_SYMS] = [0, 6, 9, 5, 2, 11, 3, 8];

/// Marker for "no second note" (preamble symbols).
pub(crate) const NO_NOTE: u8 = 0xff;

/// The 64 note pairs that carry data: pair `v` is the combination of colex rank `v`
/// (`(a, b)`, `a < b`, rank `b·(b−1)/2 + a`). The pairs (9, 11) and (10, 11) are unused.
pub(crate) const PAIRS: [(u8, u8); 64] = {
    let mut t = [(0u8, 0u8); 64];
    let mut b = 1;
    let mut v = 0;
    while b < N_NOTES {
        let mut a = 0;
        while a < b {
            if v < 64 {
                t[v] = (a as u8, b as u8);
            }
            v += 1;
            a += 1;
        }
        b += 1;
    }
    t
};

/// Data value (0‥63) of the note pair `(a, b)`, `a < b`, or `None` for an unused pair.
#[inline]
pub(crate) fn pair_value(a: usize, b: usize) -> Option<usize> {
    let v = b * (b - 1) / 2 + a;
    (v < 64).then_some(v)
}

/// Whitening value (6 bits) of symbol `n` (counted from the first header symbol).
pub(crate) fn whiten(n: usize) -> u8 {
    let mut x = (n as u32).wrapping_mul(0x9E37_79B1) ^ 0x5bd1_e995;
    x ^= x >> 15;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    (x >> 8) as u8 & 63
}

/// The notes of 6-bit value `v` sent as symbol `n` (counted from the first header symbol).
#[inline]
pub(crate) fn symbol_notes(n: usize, v: u8) -> (u8, u8) {
    PAIRS[((v ^ whiten(n)) & 63) as usize]
}

/// The header code word for payload length `len` (1‥127): six GF(64) symbols
/// `c_j = (len >> 6) + (len & 63)·x_j`, `x = [1, 2, 4, 8, 16, 32]`: a `[6, 2, 5]`
/// Reed-Solomon code word (two lengths agree in at most one symbol).
pub(crate) fn header_symbols(len: u8) -> [u8; HEADER_SYMS] {
    const X: [u8; HEADER_SYMS] = [1, 2, 4, 8, 16, 32];
    let mut c = [0u8; HEADER_SYMS];
    for (j, v) in c.iter_mut().enumerate() {
        *v = (len >> 6) ^ crate::rs::gf_mul::<Gf64>(len & 63, X[j]);
    }
    c
}

/// Where coded symbol `i` (0 = first data symbol, data then parity) lives: `(code word,
/// position in it)`. Data symbol `i` is in code word `i mod K`, parity symbol `j` in
/// `j mod K` after that word's data.
#[inline]
pub(crate) fn coded_position(i: usize, d: usize, k: usize) -> (usize, usize) {
    if i < d {
        (i % k, i / k)
    } else {
        let j = i - d;
        let c = j % k;
        (c, words_data(d, k, c) + j / k)
    }
}

/// Data symbols of code word `c` of `k`, for `d` data symbols in all.
#[inline]
pub(crate) fn words_data(d: usize, k: usize, c: usize) -> usize {
    d / k + (c < d % k) as usize
}

/// 6-bit data symbol `i` of `payload` (bits MSB first, zero padded).
pub(crate) fn data_value(payload: &[u8], i: usize) -> u8 {
    let mut v = 0u8;
    for j in 0..BITS_PER_SYM {
        let bit = i * BITS_PER_SYM + j;
        let x = payload.get(bit / 8).map_or(0, |b| b >> (7 - bit % 8) & 1);
        v = v << 1 | x;
    }
    v
}

/// The coded symbols (data then parity, 6-bit values) of `payload`. Returns their number.
pub(crate) fn encode_payload(payload: &[u8], out: &mut [u8]) -> usize {
    let len = payload.len();
    let (d, p, k) = (data_symbols(len), parity_symbols(len), codewords(len));
    for (i, o) in out[..d].iter_mut().enumerate() {
        *o = data_value(payload, i);
    }
    let mut word = [0u8; MAX_CODEWORD_LEN];
    let mut parity = [0u8; MAX_CODEWORD_LEN];
    for c in 0..k {
        let dc = words_data(d, k, c);
        let pc = words_data(p, k, c);
        for (j, w) in word[..dc].iter_mut().enumerate() {
            *w = out[c + j * k];
        }
        crate::rs::encode::<Gf64>(&word[..dc], &mut parity[..pc]);
        for (j, &v) in parity[..pc].iter().enumerate() {
            out[d + c + j * k] = v;
        }
    }
    d + p
}

/// Build the note sequence of a complete frame. Returns the symbol count.
pub(crate) fn build_symbols(payload: &[u8], out: &mut [(u8, u8); MAX_SYMS]) -> Result<usize, ModemError> {
    let len = payload.len();
    if len == 0 || len > MAX_PAYLOAD {
        return Err(ModemError::BadLength);
    }
    let mut n = 0;
    for &note in &PREAMBLE {
        out[n] = (note, NO_NOTE);
        n += 1;
    }
    for (i, &h) in header_symbols(len as u8).iter().enumerate() {
        out[n] = symbol_notes(i, h);
        n += 1;
    }
    let mut coded = [0u8; MAX_CODED];
    let m = encode_payload(payload, &mut coded);
    for (i, &v) in coded[..m].iter().enumerate() {
        out[n] = symbol_notes(HEADER_SYMS + i, v);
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
        // the melody's ranks within its eight notes form a Costas permutation
        let pool = [0u8, 2, 3, 5, 6, 8, 9, 11];
        let p: std::vec::Vec<i32> = PREAMBLE.iter().map(|n| pool.iter().position(|q| q == n).unwrap() as i32).collect();
        let mut sorted = p.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, [0, 1, 2, 3, 4, 5, 6, 7]);
        for d in 1..8 {
            let mut seen = std::vec::Vec::new();
            for i in 0..8 - d {
                let v = p[i + d] - p[i];
                assert!(!seen.contains(&v), "repeated difference vector");
                seen.push(v);
            }
        }
    }

    #[test]
    fn pairs_are_distinct_and_invertible() {
        let mut seen = std::collections::HashSet::new();
        for (v, &(a, b)) in PAIRS.iter().enumerate() {
            assert!(a < b && (b as usize) < N_NOTES);
            assert!(seen.insert((a, b)));
            assert_eq!(pair_value(a as usize, b as usize), Some(v));
        }
        assert_eq!(pair_value(9, 11), None);
        assert_eq!(pair_value(10, 11), None);
    }

    #[test]
    fn header_code_has_distance_5() {
        for a in 1..=127u8 {
            for b in a + 1..=127 {
                let (ca, cb) = (header_symbols(a), header_symbols(b));
                let same = ca.iter().zip(cb.iter()).filter(|(x, y)| x == y).count();
                assert!(same <= 1, "{a} vs {b}: {same} equal symbols");
            }
        }
    }

    #[test]
    fn code_words_fit_gf64() {
        for len in 1..=MAX_PAYLOAD {
            let (d, p, k) = (data_symbols(len), parity_symbols(len), codewords(len));
            assert!(d + p <= MAX_CODED);
            let mut seen = std::vec![std::vec::Vec::new(); k];
            for i in 0..d + p {
                let (c, j) = coded_position(i, d, k);
                seen[c].push(j);
            }
            for c in 0..k {
                let n = seen[c].len();
                assert!(n <= MAX_CODEWORD_LEN, "len {len}: word {c} has {n}");
                assert_eq!(n, words_data(d, k, c) + words_data(p, k, c));
                assert!(words_data(p, k, c) >= 1);
                let mut s = seen[c].clone();
                s.sort_unstable();
                assert_eq!(s, (0..n).collect::<std::vec::Vec<_>>());
            }
        }
    }

    #[test]
    fn whitening_is_reasonably_uniform() {
        let mut hist = [0u32; 64];
        for n in 0..64_000 {
            hist[whiten(n) as usize] += 1;
        }
        assert!(hist.iter().all(|&h| h > 850 && h < 1150), "{hist:?}");
    }

    #[test]
    fn durations() {
        assert_eq!(data_symbols(56), 75);
        assert_eq!(frame_symbols(56), 164);
        assert_eq!(codewords(56), 3);
        // a password of up to 15 bytes: about ten seconds, as the approved sample
        assert_eq!(frame_duration_ms(56), 10_200);
        // 64-character password
        assert_eq!(frame_symbols(105), 294);
        assert_eq!(frame_duration_ms(105), 18_000);
    }
}
