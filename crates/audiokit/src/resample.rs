//! Fixed-ratio polyphase FIR resamplers, `i16` in and out, streaming.
//!
//! Supported: 16 kHz <-> 24 kHz (call audio on a 16 kHz microphone or speaker), 48 kHz -> 16 /
//! 24 kHz (played files), with the `rate-48k-up` feature 16 / 24 kHz -> 48 kHz (a voice DSP's
//! link) and with `rate-44k1` 44.1 kHz -> 16 / 24 kHz. Equal rates pass through.
//!
//! The prototypes are Kaiser-windowed sincs in Q14 (`tools/gen_resample_tables.py`). For a ratio
//! `L/M` each output sample is one dot product of `taps` coefficients, chosen by the output phase,
//! with the newest `taps` input samples. Only half of the phases are stored: the prototype is
//! symmetric, so the other half is the same table read backwards.
//!
//! | Ratio | L/M | Taps | Table | Passband (-0.1 dB) | Stopband | Multiply-adds per second |
//! |---|---|---|---|---|---|---|
//! | 16k -> 24k | 3/2 | 32 | 128 B | 7.0 kHz | 9.0 kHz | 768 k |
//! | 24k -> 16k | 2/3 | 48 | 96 B | 7.0 kHz | 9.0 kHz | 768 k |
//! | 48k -> 16k | 1/3 | 64 | 128 B | 6.6 kHz | 9.4 kHz | 1024 k |
//! | 48k -> 24k | 1/2 | 48 | 96 B | 10.0 kHz | 14.0 kHz | 1152 k |
//! | 16k -> 48k | 3/1 | 32 | 128 B | 7.0 kHz | 9.0 kHz | 1536 k |
//! | 24k -> 48k | 2/1 | 24 | 48 B | 10.0 kHz | 14.0 kHz | 1152 k |
//! | 44.1k -> 16k | 160/441 | 40 | 6.4 kB | 6.0 kHz | 10.0 kHz | 640 k |
//! | 44.1k -> 24k | 80/147 | 32 | 2.6 kB | 9.5 kHz | 14.5 kHz | 768 k |
//!
//! Measured figures (SNR, THD, alias rejection) are in the crate README; `cargo test` checks
//! them. State: about 280 bytes per resampler.

mod tables;

/// Most taps per phase of any table.
pub const MAX_TAPS: usize = 64;

/// One ratio: `to_hz = from_hz * l / m`.
pub(crate) struct Table {
    from_hz: u32,
    to_hz: u32,
    l: u16,
    m: u16,
    taps: u16,
    /// `ceil(l / 2)` phases of `taps` Q14 coefficients, oldest input sample first.
    coefs: &'static [i16],
}

static TABLES: &[&Table] = &[
    &tables::R16_24,
    &tables::R24_16,
    &tables::R48_16,
    &tables::R48_24,
    #[cfg(feature = "rate-48k-up")]
    &tables::R16_48,
    #[cfg(feature = "rate-48k-up")]
    &tables::R24_48,
    #[cfg(feature = "rate-44k1")]
    &tables::R44_16,
    #[cfg(feature = "rate-44k1")]
    &tables::R44_24,
];

/// A streaming resampler for one of the supported ratios.
#[derive(Clone)]
pub struct Resampler {
    from_hz: u32,
    to_hz: u32,
    /// `None`: equal rates, samples are copied.
    table: Option<&'static Table>,
    /// The newest `taps` samples, twice, so that a contiguous window always exists.
    hist: [i16; 2 * MAX_TAPS],
    /// Next write position in the first copy, `0..taps`.
    pos: u16,
    /// Phase of the next output sample, `0..l`.
    phase: u16,
    /// Input samples to shift in before the next output sample.
    need: u16,
}

impl Resampler {
    /// `None` if the pair of rates is not supported.
    pub fn new(from_hz: u32, to_hz: u32) -> Option<Self> {
        let table = if from_hz == to_hz {
            if from_hz == 0 {
                return None;
            }
            None
        } else {
            Some(
                *TABLES
                    .iter()
                    .find(|t| t.from_hz == from_hz && t.to_hz == to_hz)?,
            )
        };
        Some(Self {
            from_hz,
            to_hz,
            table,
            hist: [0; 2 * MAX_TAPS],
            pos: 0,
            phase: 0,
            need: 1,
        })
    }

    /// True if [`Resampler::new`] accepts the pair.
    pub fn supports(from_hz: u32, to_hz: u32) -> bool {
        (from_hz == to_hz && from_hz != 0)
            || TABLES
                .iter()
                .any(|t| t.from_hz == from_hz && t.to_hz == to_hz)
    }

    pub fn from_hz(&self) -> u32 {
        self.from_hz
    }

    pub fn to_hz(&self) -> u32 {
        self.to_hz
    }

    /// Taps per output sample (0 for a pass-through).
    pub fn taps(&self) -> usize {
        self.table.map_or(0, |t| t.taps as usize)
    }

    /// Group delay in input samples (about half the filter length).
    pub fn delay_input_samples(&self) -> usize {
        self.table.map_or(0, |t| t.taps as usize / 2)
    }

    /// Upper bound of the samples produced for `input_len` more input samples.
    pub fn max_output(&self, input_len: usize) -> usize {
        match self.table {
            None => input_len,
            Some(t) => ((input_len as u64 * u64::from(t.l)) / u64::from(t.m)) as usize + 1,
        }
    }

    /// Forgets the signal history.
    pub fn reset(&mut self) {
        self.hist = [0; 2 * MAX_TAPS];
        self.pos = 0;
        self.phase = 0;
        self.need = 1;
    }

    /// Consumes input and produces output until one of them is exhausted.
    /// Returns (samples consumed, samples produced).
    #[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
    #[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
    #[cfg_attr(feature = "ram-hot", inline(never))]
    pub fn process(&mut self, input: &[i16], output: &mut [i16]) -> (usize, usize) {
        let Some(t) = self.table else {
            let n = input.len().min(output.len());
            output[..n].copy_from_slice(&input[..n]);
            return (n, n);
        };
        let taps = t.taps as usize;
        let (l, m) = (t.l, t.m);
        let stored = l.div_ceil(2);
        let mut pos = self.pos as usize;
        let mut phase = self.phase;
        let mut need = self.need;
        let mut i = 0;
        let mut o = 0;
        loop {
            while need > 0 {
                let Some(&s) = input.get(i) else { break };
                i += 1;
                self.hist[pos] = s;
                self.hist[pos + taps] = s;
                pos += 1;
                if pos == taps {
                    pos = 0;
                }
                need -= 1;
            }
            if need > 0 || o == output.len() {
                break;
            }
            // hist[pos..pos + taps] holds the newest `taps` samples, oldest first.
            let window = &self.hist[pos..pos + taps];
            let acc = if phase < stored {
                let c = &t.coefs[phase as usize * taps..][..taps];
                dot(window, c)
            } else {
                let c = &t.coefs[(l - 1 - phase) as usize * taps..][..taps];
                dot_rev(window, c)
            };
            output[o] = ((acc + (1 << 13)) >> 14).clamp(-32768, 32767) as i16;
            o += 1;
            phase += m;
            while phase >= l {
                phase -= l;
                need += 1;
            }
        }
        self.pos = pos as u16;
        self.phase = phase;
        self.need = need;
        (i, o)
    }
}

/// The inner loop, four taps per iteration (every table has a multiple of four taps; the
/// Xtensa back end does not unroll by itself). The coefficient sums are bounded by the
/// generator so that `i32` cannot overflow.
#[inline(always)]
fn dot(window: &[i16], coefs: &[i16]) -> i32 {
    let (w4, w_rest) = window.as_chunks::<4>();
    let (c4, c_rest) = coefs.as_chunks::<4>();
    let mut acc = 0i32;
    for (w, c) in w4.iter().zip(c4) {
        acc += i32::from(w[0]) * i32::from(c[0])
            + i32::from(w[1]) * i32::from(c[1])
            + i32::from(w[2]) * i32::from(c[2])
            + i32::from(w[3]) * i32::from(c[3]);
    }
    for (w, c) in w_rest.iter().zip(c_rest) {
        acc += i32::from(*w) * i32::from(*c);
    }
    acc
}

/// The same with the coefficients read backwards (mirrored phase).
#[inline(always)]
fn dot_rev(window: &[i16], coefs: &[i16]) -> i32 {
    let (w4, w_rest) = window.as_chunks::<4>();
    let (c_rest, c4) = coefs.as_rchunks::<4>();
    let mut acc = 0i32;
    for (w, c) in w4.iter().zip(c4.iter().rev()) {
        acc += i32::from(w[0]) * i32::from(c[3])
            + i32::from(w[1]) * i32::from(c[2])
            + i32::from(w[2]) * i32::from(c[1])
            + i32::from(w[3]) * i32::from(c[0]);
    }
    for (w, c) in w_rest.iter().zip(c_rest.iter().rev()) {
        acc += i32::from(*w) * i32::from(*c);
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn tables_are_well_formed() {
        for t in TABLES {
            assert!(t.taps as usize <= MAX_TAPS && t.taps % 4 == 0);
            assert_eq!(t.coefs.len(), (t.l as usize).div_ceil(2) * t.taps as usize);
            assert_eq!(
                u64::from(t.from_hz) * u64::from(t.l),
                u64::from(t.to_hz) * u64::from(t.m)
            );
            for phase in t.coefs.chunks(t.taps as usize) {
                assert_eq!(
                    phase.iter().map(|c| i32::from(*c)).sum::<i32>(),
                    1 << 14,
                    "unity DC gain"
                );
                assert!(
                    phase
                        .iter()
                        .map(|c| i64::from(c.unsigned_abs()))
                        .sum::<i64>()
                        * 32768
                        < i64::from(i32::MAX)
                );
            }
        }
    }

    #[test]
    fn unsupported_pairs_and_identity() {
        assert!(Resampler::new(8000, 16_000).is_none());
        assert!(Resampler::new(0, 0).is_none());
        assert!(!Resampler::supports(22_050, 16_000));
        let mut r = Resampler::new(24_000, 24_000).unwrap();
        let mut out = [0i16; 3];
        assert_eq!(r.process(&[1, 2, 3, 4], &mut out), (3, 3));
        assert_eq!(out, [1, 2, 3]);
        assert_eq!(r.max_output(10), 10);
    }

    fn run(r: &mut Resampler, input: &[i16], in_chunk: usize, out_chunk: usize) -> Vec<i16> {
        let mut out = Vec::new();
        let mut buf = vec![0i16; out_chunk];
        for piece in input.chunks(in_chunk) {
            let mut piece = piece;
            loop {
                let (used, made) = r.process(piece, &mut buf);
                out.extend_from_slice(&buf[..made]);
                piece = &piece[used..];
                if piece.is_empty() && made < buf.len() {
                    break;
                }
            }
        }
        out
    }

    #[test]
    fn output_does_not_depend_on_chunking_and_length_is_exact() {
        let input: Vec<i16> = (0..4410)
            .map(|i| ((i * 37) % 2001 - 1000) as i16 * 7)
            .collect();
        for t in TABLES {
            let mut r = Resampler::new(t.from_hz, t.to_hz).unwrap();
            let whole = run(&mut r, &input, input.len(), 8192);
            let expected = (input.len() as u64 * u64::from(t.l)).div_ceil(u64::from(t.m)) as usize;
            assert_eq!(whole.len(), expected, "{} -> {}", t.from_hz, t.to_hz);
            assert!(whole.len() <= r.max_output(input.len()));
            for (a, b) in [(1, 1), (7, 3), (160, 240), (333, 1000)] {
                r.reset();
                assert_eq!(
                    run(&mut r, &input, a, b),
                    whole,
                    "{} -> {} chunks {a}/{b}",
                    t.from_hz,
                    t.to_hz
                );
            }
        }
    }

    /// Direct evaluation with 64-bit sums and the full (unmirrored) phase set.
    fn reference(t: &Table, input: &[i16]) -> Vec<i16> {
        let (l, m, taps) = (t.l as usize, t.m as usize, t.taps as usize);
        let stored = l.div_ceil(2);
        let mut out = Vec::new();
        let mut k = 0usize; // output index: position k * m in the upsampled stream
        loop {
            let newest = (k * m) / l;
            let phase = (k * m) % l;
            if newest >= input.len() {
                return out;
            }
            let mut acc = 0i64;
            for j in 0..taps {
                // window[j] is input[newest - (taps - 1 - j)]
                let idx = newest as i64 - (taps - 1 - j) as i64;
                let w = if idx < 0 {
                    0
                } else {
                    i64::from(input[idx as usize])
                };
                let c = if phase < stored {
                    t.coefs[phase * taps + j]
                } else {
                    t.coefs[(l - 1 - phase) * taps + (taps - 1 - j)]
                };
                acc += w * i64::from(c);
            }
            out.push(((acc + (1 << 13)) >> 14).clamp(-32768, 32767) as i16);
            k += 1;
        }
    }

    #[test]
    fn dc_and_full_scale_do_not_overflow() {
        for t in TABLES {
            let mut r = Resampler::new(t.from_hz, t.to_hz).unwrap();
            let out = run(&mut r, &vec![20_000i16; 2000], 2000, 4000);
            assert!(
                out[200..].iter().all(|s| *s == 20_000),
                "DC gain is exactly 1 ({} -> {})",
                t.from_hz,
                t.to_hz
            );
            // Worst-case input for each phase (sign-matched full scale) must saturate, not
            // wrap: compare with a 64-bit reference.
            let mut x: u32 = 12345;
            let noise: Vec<i16> = (0..3000)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    if x & 1 == 0 {
                        32767
                    } else {
                        -32768
                    }
                })
                .collect();
            r.reset();
            let out = run(&mut r, &noise, 3000, 8000);
            assert_eq!(out, reference(t, &noise), "{} -> {}", t.from_hz, t.to_hz);
            assert!(out.contains(&32767) && out.contains(&-32768));
        }
    }
}
