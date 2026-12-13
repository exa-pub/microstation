//! Minimal WAV (RIFF) header parsing for `play_wav`.

/// Location of the PCM data of a WAV image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WavInfo {
    pub rate_hz: u32,
    pub channels: u16,
    pub bits: u16,
    /// Byte range of the sample data inside the image.
    pub data_start: usize,
    pub data_len: usize,
}

/// Parses a RIFF/WAVE image holding integer PCM. Returns `None` for anything else.
pub fn parse(bytes: &[u8]) -> Option<WavInfo> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let u16_at = |o: usize| Some(u16::from_le_bytes(bytes.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(bytes.get(o..o + 4)?.try_into().ok()?));
    let mut pos = 12usize;
    let mut fmt = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32_at(pos + 4)? as usize;
        let body = pos + 8;
        if id == b"fmt " {
            if size < 16 {
                return None;
            }
            let format = u16_at(body)?;
            if format != 1 {
                return None;
            }
            fmt = Some((u16_at(body + 2)?, u32_at(body + 4)?, u16_at(body + 14)?));
        } else if id == b"data" {
            let (channels, rate_hz, bits) = fmt?;
            // Streamed files may carry a bogus size; clip to what is there.
            let data_len = size.min(bytes.len() - body);
            return Some(WavInfo {
                rate_hz,
                channels,
                bits,
                data_start: body,
                data_len,
            });
        }
        pos = body.checked_add(size)?.checked_add(size & 1)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn wav(rate: u32, ch: u16, samples: &[i16]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + samples.len() as u32 * 2).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&ch.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * 2 * ch as u32).to_le_bytes());
        v.extend_from_slice(&(2 * ch).to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(samples.len() as u32 * 2).to_le_bytes());
        for s in samples {
            v.extend_from_slice(&s.to_le_bytes());
        }
        v
    }

    #[test]
    fn parses_pcm16() {
        let w = wav(16000, 1, &[1, 2, 3]);
        let i = parse(&w).unwrap();
        assert_eq!((i.rate_hz, i.channels, i.bits), (16000, 1, 16));
        assert_eq!((i.data_start, i.data_len), (44, 6));
        assert!(parse(&w[..20]).is_none());
        assert!(parse(b"RIFFxxxxWAVEdata\xff\xff\xff\xff").is_none());
        // Truncated data chunk is clipped.
        assert_eq!(parse(&w[..46]).unwrap().data_len, 2);
    }
}
