//! PCM16 little-endian byte streams <-> samples.

/// Converts s16le bytes to samples; an odd byte at the end of a call is kept for the next one.
#[derive(Debug, Clone, Default)]
pub struct LeDecoder {
    carry: Option<u8>,
}

impl LeDecoder {
    pub const fn new() -> Self {
        Self { carry: None }
    }

    /// Returns (bytes consumed, samples written). Stops when `out` is full.
    pub fn decode(&mut self, bytes: &[u8], out: &mut [i16]) -> (usize, usize) {
        let mut i = 0;
        let mut o = 0;
        if let Some(low) = self.carry {
            if bytes.is_empty() || out.is_empty() {
                return (0, 0);
            }
            out[0] = i16::from_le_bytes([low, bytes[0]]);
            self.carry = None;
            i = 1;
            o = 1;
        }
        let pairs = ((bytes.len() - i) / 2).min(out.len() - o);
        for (dst, src) in out[o..o + pairs]
            .iter_mut()
            .zip(bytes[i..].as_chunks::<2>().0)
        {
            *dst = i16::from_le_bytes(*src);
        }
        i += pairs * 2;
        o += pairs;
        if bytes.len() - i == 1 {
            self.carry = Some(bytes[i]);
            i += 1;
        }
        (i, o)
    }

    pub fn reset(&mut self) {
        self.carry = None;
    }

    /// True if half a sample is waiting for its second byte.
    pub fn has_carry(&self) -> bool {
        self.carry.is_some()
    }
}

/// Writes samples as s16le; returns the bytes written (`2 * min(samples, out / 2)`).
pub fn samples_to_le(samples: &[i16], out: &mut [u8]) -> usize {
    let n = samples.len().min(out.len() / 2);
    for (dst, s) in out.as_chunks_mut::<2>().0.iter_mut().zip(&samples[..n]) {
        *dst = s.to_le_bytes();
    }
    n * 2
}

/// Averages interleaved stereo frames in place into mono; returns the number of mono samples.
pub fn downmix_stereo_in_place(interleaved: &mut [i16]) -> usize {
    let frames = interleaved.len() / 2;
    for i in 0..frames {
        interleaved[i] =
            ((i32::from(interleaved[2 * i]) + i32::from(interleaved[2 * i + 1])) >> 1) as i16;
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn bytes_round_trip_in_any_chunking() {
        let samples: Vec<i16> = (0..500).map(|i| (i * 131 - 30000) as i16).collect();
        let mut bytes = vec![0u8; 1000];
        assert_eq!(samples_to_le(&samples, &mut bytes), 1000);
        for chunk in [1, 2, 3, 5, 64, 999] {
            for out_len in [1, 2, 7, 600] {
                let mut dec = LeDecoder::new();
                let mut got = Vec::new();
                let mut out = vec![0i16; out_len];
                for piece in bytes.chunks(chunk) {
                    let mut piece = piece;
                    while !piece.is_empty() {
                        let (used, n) = dec.decode(piece, &mut out);
                        got.extend_from_slice(&out[..n]);
                        piece = &piece[used..];
                        assert!(used > 0);
                    }
                }
                assert_eq!(got, samples, "chunk {chunk} out {out_len}");
                assert!(!dec.has_carry());
            }
        }
        let mut dec = LeDecoder::new();
        let mut out = [0i16; 4];
        assert_eq!(dec.decode(&[1, 2, 3], &mut out), (3, 1));
        assert!(dec.has_carry());
        dec.reset();
        assert!(!dec.has_carry());
        assert_eq!(samples_to_le(&[1, 2, 3], &mut [0u8; 5]), 4);
    }

    #[test]
    fn stereo_downmix() {
        let mut s = [100, 300, -200, -400, 32767, 32767, 7];
        assert_eq!(downmix_stereo_in_place(&mut s), 3);
        assert_eq!(&s[..3], &[200, -300, 32767]);
    }
}
