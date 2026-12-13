//! Sound for the scripts: WAV files in and out, test signals for the simulated microphone, and
//! the few measurements that tell one sound from another (level, length, pitch, and where —
//! and how well — one recording is found in another).

use std::f64::consts::{PI, TAU};
use std::path::Path;

/// The rate measurements are made at (the station's microphone and speaker rate).
pub const RATE: u32 = 16_000;

/// A sample this loud (or louder) is sound; anything quieter is silence. Well above the
/// rounding noise of a resampler, well below any signal the tests use.
const SILENCE: i32 = 64;

/// Mono 16-bit sound.
#[derive(Debug, Clone, PartialEq)]
pub struct Wav {
    pub rate: u32,
    pub pcm: Vec<i16>,
}

impl Wav {
    /// Read a 16-bit PCM WAV file; several channels are mixed down to one.
    pub fn read(path: &Path) -> Result<Wav, String> {
        let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if b.len() < 12 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
            return Err(format!("{}: not a WAV file", path.display()));
        }
        let (mut rate, mut channels, mut bits, mut format) = (0u32, 1usize, 0u16, 0u16);
        let mut data: Option<&[u8]> = None;
        let mut i = 12;
        while i + 8 <= b.len() {
            let len = u32::from_le_bytes(b[i + 4..i + 8].try_into().unwrap()) as usize;
            // (a streamed file may say 0xFFFFFFFF or too much: take what is there)
            let body = &b[i + 8..(i + 8).saturating_add(len).min(b.len())];
            match &b[i..i + 4] {
                b"fmt " if body.len() >= 16 => {
                    format = u16::from_le_bytes([body[0], body[1]]);
                    channels = u16::from_le_bytes([body[2], body[3]]).max(1) as usize;
                    rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
                    bits = u16::from_le_bytes([body[14], body[15]]);
                }
                b"data" => data = Some(body),
                _ => {}
            }
            i = (i + 8).saturating_add(len).saturating_add(len & 1);
        }
        let data = data.ok_or_else(|| format!("{}: no data chunk", path.display()))?;
        // 1 = PCM, 0xFFFE = extensible (PCM inside, for the files this reads)
        if rate == 0 || bits != 16 || !(format == 1 || format == 0xFFFE) {
            return Err(format!(
                "{}: format {format}, {bits}-bit, {rate} Hz (16-bit PCM expected)",
                path.display()
            ));
        }
        let pcm = data
            .chunks_exact(2 * channels)
            .map(|frame| {
                let sum: i32 = frame
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|s| i16::from_le_bytes(*s) as i32)
                    .sum();
                (sum / channels as i32) as i16
            })
            .collect();
        Ok(Wav { rate, pcm })
    }

    /// Write a mono 16-bit PCM WAV file.
    pub fn write(&self, path: &Path) -> Result<(), String> {
        let bytes = self.pcm.len() * 2;
        let mut out = Vec::with_capacity(44 + bytes);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + bytes as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&self.rate.to_le_bytes());
        out.extend_from_slice(&(self.rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(bytes as u32).to_le_bytes());
        out.extend(self.pcm.iter().flat_map(|s| s.to_le_bytes()));
        std::fs::write(path, out).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The same sound at another rate (linear interpolation; when the rate goes down, after a
    /// moving average over one output sample, which keeps most of what would alias out).
    pub fn at(&self, rate: u32) -> Vec<i16> {
        if rate == self.rate || self.pcm.is_empty() {
            return self.pcm.clone();
        }
        let src: Vec<f64> = if rate < self.rate {
            let width = (self.rate as f64 / rate as f64).round().max(1.0) as usize;
            let mut sum = 0.0;
            (0..self.pcm.len())
                .map(|i| {
                    sum += self.pcm[i] as f64;
                    if i >= width {
                        sum -= self.pcm[i - width] as f64;
                    }
                    sum / width.min(i + 1) as f64
                })
                .collect()
        } else {
            self.pcm.iter().map(|&s| s as f64).collect()
        };
        let n = (self.pcm.len() as u64 * rate as u64 / self.rate as u64) as usize;
        (0..n)
            .map(|k| {
                let pos = k as f64 * self.rate as f64 / rate as f64;
                let (i, frac) = (pos as usize, pos.fract());
                let a = src[i.min(src.len() - 1)];
                let b = src[(i + 1).min(src.len() - 1)];
                (a + (b - a) * frac).round() as i16
            })
            .collect()
    }

    pub fn ms(&self) -> u64 {
        self.pcm.len() as u64 * 1000 / self.rate.max(1) as u64
    }
}

/// What the station's decoder makes of an encoded clip (MP3 or WAV, as the speech service
/// sends them): the reference for what the speaker should play after `say`.
pub fn decode_clip(path: &Path) -> Result<Wav, String> {
    use audiokit::clip::ClipDecoder;
    let clip = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bad = |e| format!("{}: {e}", path.display());
    let mut decoder = ClipDecoder::new();
    let mut out = vec![0i16; ClipDecoder::MIN_OUT];
    let (mut pos, mut pcm) = (0, Vec::new());
    while pos < clip.len() {
        let (used, made) = decoder.decode(&clip[pos..], &mut out).map_err(bad)?;
        pos += used;
        pcm.extend_from_slice(&out[..made]);
        if used == 0 && made == 0 {
            break;
        }
    }
    loop {
        let made = decoder.finish(&mut out).map_err(bad)?;
        if made == 0 {
            break;
        }
        pcm.extend_from_slice(&out[..made]);
    }
    let info = decoder
        .info()
        .ok_or_else(|| format!("{}: not an audio clip", path.display()))?;
    Ok(Wav {
        rate: info.sample_rate,
        pcm,
    })
}

/// The part between the first and the last sample that is not silence.
pub fn sounding(pcm: &[i16]) -> &[i16] {
    let loud = |s: &i16| (*s as i32).abs() >= SILENCE;
    match (pcm.iter().position(loud), pcm.iter().rposition(loud)) {
        (Some(a), Some(b)) => &pcm[a..=b],
        _ => &[],
    }
}

pub fn rms(pcm: &[i16]) -> f64 {
    if pcm.is_empty() {
        return 0.0;
    }
    (pcm.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / pcm.len() as f64).sqrt()
}

pub fn peak(pcm: &[i16]) -> i32 {
    pcm.iter().map(|&s| (s as i32).abs()).max().unwrap_or(0)
}

/// In-place radix-2 FFT (`re.len()` a power of two); the inverse is not scaled.
fn fft(re: &mut [f64], im: &mut [f64], inverse: bool) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = if inverse { TAU } else { -TAU } / len as f64;
        let (wr, wi) = (angle.cos(), angle.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0, 0.0);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * cr - im[b] * ci, re[b] * ci + im[b] * cr);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                (cr, ci) = (cr * wr - ci * wi, cr * wi + ci * wr);
            }
        }
        len <<= 1;
    }
}

/// The strongest frequency in a sound, in Hz (0 for silence): the peak of the spectrum of its
/// first eight seconds, between 40 Hz and half the rate.
pub fn dominant_hz(pcm: &[i16], rate: u32) -> f64 {
    let pcm = &pcm[..pcm.len().min(8 * rate as usize)];
    if pcm.len() < 64 {
        return 0.0;
    }
    let n = pcm.len().next_power_of_two();
    let mean = pcm.iter().map(|&s| s as f64).sum::<f64>() / pcm.len() as f64;
    let mut re = vec![0.0; n];
    let mut im = vec![0.0; n];
    for (i, &s) in pcm.iter().enumerate() {
        // Hann window: the peak of a tone stays in its bin
        let w = 0.5 - 0.5 * (TAU * i as f64 / (pcm.len() - 1) as f64).cos();
        re[i] = (s as f64 - mean) * w;
    }
    fft(&mut re, &mut im, false);
    let power = |k: usize| re[k] * re[k] + im[k] * im[k];
    let hz = rate as f64 / n as f64;
    let lowest = ((40.0 / hz).ceil() as usize).max(1);
    let Some(k) = (lowest..n / 2).max_by(|&a, &b| power(a).total_cmp(&power(b))) else {
        return 0.0;
    };
    if power(k) <= 0.0 {
        return 0.0;
    }
    // parabola through the peak and its neighbours (on the log spectrum)
    let (a, b, c) = (
        power(k - 1).max(1e-9).ln(),
        power(k).ln(),
        power(k + 1).max(1e-9).ln(),
    );
    let shift = if (a - 2.0 * b + c).abs() > 1e-12 {
        (0.5 * (a - c) / (a - 2.0 * b + c)).clamp(-0.5, 0.5)
    } else {
        0.0
    };
    (k as f64 + shift) * hz
}

/// Where `needle` is found in `hay` (two sounds at the same rate), and how well: the largest
/// normalised cross-correlation over every position at which the needle lies inside the hay
/// (1.0 = the same waveform, whatever its volume), and that position in samples. `None` if the
/// needle is longer than the hay or either is silent.
pub fn find_in(hay: &[i16], needle: &[i16]) -> Option<(f64, usize)> {
    let (n, m) = (hay.len(), needle.len());
    if m == 0 || m > n {
        return None;
    }
    let size = (n + m).next_power_of_two();
    let mean = needle.iter().map(|&s| s as f64).sum::<f64>() / m as f64;
    let (mut ar, mut ai) = (vec![0.0; size], vec![0.0; size]);
    let (mut br, mut bi) = (vec![0.0; size], vec![0.0; size]);
    for (i, &s) in hay.iter().enumerate() {
        ar[i] = s as f64;
    }
    let mut needle_energy = 0.0;
    for (i, &s) in needle.iter().enumerate() {
        br[i] = s as f64 - mean;
        needle_energy += br[i] * br[i];
    }
    if needle_energy <= 0.0 {
        return None;
    }
    // correlation = inverse transform of hay × conj(needle)
    fft(&mut ar, &mut ai, false);
    fft(&mut br, &mut bi, false);
    for k in 0..size {
        let (re, im) = (ar[k] * br[k] + ai[k] * bi[k], ai[k] * br[k] - ar[k] * bi[k]);
        ar[k] = re;
        ai[k] = im;
    }
    fft(&mut ar, &mut ai, true);
    // the energy of the hay under the needle (around its mean there), at every position
    let (mut sums, mut squares) = (vec![0.0], vec![0.0]);
    for (i, &s) in hay.iter().enumerate() {
        sums.push(sums[i] + s as f64);
        squares.push(squares[i] + (s as f64) * (s as f64));
    }
    let mut best: Option<(f64, usize)> = None;
    for lag in 0..=n - m {
        let sum = sums[lag + m] - sums[lag];
        let energy = squares[lag + m] - squares[lag] - sum * sum / m as f64;
        // (a stretch of silence correlates with nothing)
        if energy < needle_energy * 1e-4 {
            continue;
        }
        let c = ar[lag] / size as f64 / (needle_energy * energy).sqrt();
        if best.is_none_or(|(b, _)| c > b) {
            best = Some((c, lag));
        }
    }
    best
}

/// One piece of a test signal for [`synth`], from its script form:
///
/// * `silence:MS`
/// * `tone:HZ:MS[:AMPLITUDE]` — a sine (default amplitude 8000 of 32767)
/// * `beeps:HZ:MS[:ON_MS:OFF_MS[:AMPLITUDE]]` — a sine that is on and off in turns (default
///   160 ms and 90 ms, amplitude 9000, 5 ms fades: with 880 Hz that is `fakegrok`'s voice)
/// * `voice:MS[:SEED]` — something speech-like (a pulse train at a wandering pitch through
///   three formant resonators, in syllables): what a voice-activity detector takes for speech
fn segment(spec: &str, rate: u32, out: &mut Vec<i16>) -> Result<(), String> {
    let mut parts = spec.split(':');
    let kind = parts.next().unwrap_or_default();
    let args: Vec<f64> = parts
        .map(|p| {
            p.parse::<f64>()
                .map_err(|_| format!("bad number in {spec:?}"))
        })
        .collect::<Result<_, _>>()?;
    let arg = |i: usize, default: Option<f64>| {
        args.get(i)
            .copied()
            .or(default)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| format!("{spec:?}: see the README for the form of a segment"))
    };
    let samples = |ms: f64| (rate as f64 * ms / 1000.0) as usize;
    let r = rate as f64;
    match kind {
        "silence" if args.len() == 1 => out.extend(std::iter::repeat_n(0, samples(arg(0, None)?))),
        "tone" if (2..=3).contains(&args.len()) => {
            let (hz, n, amp) = (arg(0, None)?, samples(arg(1, None)?), arg(2, Some(8000.0))?);
            let edge = r * 0.005;
            out.extend((0..n).map(|i| {
                let fade = (i.min(n - 1 - i) as f64 / edge).min(1.0);
                ((i as f64 * hz * TAU / r).sin() * amp.min(32767.0) * fade) as i16
            }));
        }
        "beeps" if matches!(args.len(), 2 | 4 | 5) => {
            let (hz, n) = (arg(0, None)?, samples(arg(1, None)?));
            let on = samples(arg(2, Some(160.0))?);
            let period = (on + samples(arg(3, Some(90.0))?)).max(1);
            let amp = arg(4, Some(9000.0))?.min(32767.0);
            let edge = r * 0.005;
            out.extend((0..n).map(|i| {
                let at = i % period;
                if at >= on {
                    return 0;
                }
                let fade = (at.min(on - at) as f64 / edge).min(1.0);
                ((i as f64 * hz * TAU / r).sin() * amp * fade) as i16
            }));
        }
        "voice" if (1..=2).contains(&args.len()) => {
            voice(rate, samples(arg(0, None)?), arg(1, Some(1.0))? as u64, out)
        }
        _ => {
            return Err(format!(
                "{spec:?}: a segment is silence:MS, tone:HZ:MS[:AMP], \
                 beeps:HZ:MS[:ON_MS:OFF_MS[:AMP]] or voice:MS[:SEED]"
            ))
        }
    }
    Ok(())
}

/// Speech-like sound, after the recipe of the test rig of `crates/convo`. The seed picks the
/// speaker (pitch, pace, first formant): two seeds give two sounds that do not correlate.
fn voice(rate: u32, n: usize, seed: u64, out: &mut Vec<i16>) {
    let mut rng = seed | 1;
    let mut noise = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 40) as f64 / (1u64 << 24) as f64 - 0.5
    };
    let pitch = 95.0 + 9.0 * (seed % 8) as f64;
    let pace = 3.0 + 0.5 * (seed / 8 % 4) as f64;
    let formants = [
        (600.0 + 40.0 * (seed % 5) as f64, 80.0f64),
        (1220.0, 90.0),
        (2600.0, 120.0),
    ];
    let mut state = [[0.0f64; 2]; 3];
    let mut phase = 0.0f64;
    let dt = 1.0 / rate as f64;
    let from = out.len();
    for i in 0..n {
        let t = i as f64 * dt;
        phase += (pitch + 25.0 * (t * 2.1).sin() + 10.0 * (t * 5.3).sin()) * dt;
        let mut excitation = noise() * 0.02;
        if phase >= 1.0 {
            phase -= 1.0;
            excitation += 1.0;
        }
        let syllables = (0.55 + 0.45 * (t * pace * TAU).sin()).max(0.0);
        let mut sample = 0.0;
        for (k, (hz, width)) in formants.iter().enumerate() {
            let r = (-PI * width * dt).exp();
            let c = 2.0 * r * (TAU * hz * dt).cos();
            let y = excitation + c * state[k][0] - r * r * state[k][1];
            state[k] = [y, state[k][0]];
            sample += y / (k + 1) as f64;
        }
        out.push((sample * syllables * 5000.0).clamp(-30000.0, 30000.0) as i16);
    }
    let fade = (rate as usize / 100).min(n / 2);
    for i in 0..fade {
        let g = i as f64 / fade as f64;
        for at in [from + i, from + n - 1 - i] {
            out[at] = (out[at] as f64 * g) as i16;
        }
    }
}

/// A test signal: the segments (see [`segment`]) one after the other.
pub fn synth(rate: u32, segments: &[String]) -> Result<Wav, String> {
    if !(8_000..=96_000).contains(&rate) {
        return Err(format!("bad sample rate {rate}"));
    }
    if segments.is_empty() {
        return Err("no segments".into());
    }
    let mut pcm = Vec::new();
    for s in segments {
        segment(s, rate, &mut pcm)?;
        if pcm.len() > 600 * rate as usize {
            return Err("more than ten minutes of sound".into());
        }
    }
    Ok(Wav { rate, pcm })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(rate: u32, segments: &[&str]) -> Wav {
        let s: Vec<String> = segments.iter().map(|s| s.to_string()).collect();
        synth(rate, &s).unwrap()
    }

    #[test]
    fn wav_files_round_trip() {
        let dir = std::env::temp_dir().join(format!("hostsim-audio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.wav");
        let wav = make(24_000, &["silence:10", "tone:440:100", "voice:200:3"]);
        wav.write(&path).unwrap();
        assert_eq!(Wav::read(&path).unwrap(), wav);
        assert_eq!(wav.ms(), 310);
        std::fs::write(&path, b"RIFFxxxxWAVE").unwrap();
        assert!(Wav::read(&path).unwrap_err().contains("no data chunk"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pitch_level_and_length() {
        let wav = make(16_000, &["silence:300", "beeps:880:2000", "silence:500"]);
        let sound = sounding(&wav.pcm);
        // the last beep ends 90 ms before the end of the two seconds
        assert!((1900..=1910).contains(&(sound.len() * 1000 / 16_000)));
        assert!((dominant_hz(sound, 16_000) - 880.0).abs() < 1.0);
        assert!((8900..=9000).contains(&peak(sound)));
        // a sine of 9000 that is on 64 % of the time
        assert!((rms(sound) - 9000.0 * (0.5f64 * 0.64).sqrt()).abs() < 300.0);
        assert_eq!(dominant_hz(&[0; 4000], 16_000), 0.0);
        assert!(
            (dominant_hz(&make(24_000, &["tone:1318.5:300"]).pcm, 24_000) - 1318.5).abs() < 2.0
        );
        assert!(sounding(&[0, 3, -5, 0]).is_empty());
    }

    #[test]
    fn a_sound_is_found_in_a_recording_of_it() {
        let said = make(16_000, &["voice:900:7"]);
        let room = make(
            16_000,
            &["silence:700", "voice:900:7", "silence:300", "voice:600:9"],
        );
        let (c, at) = find_in(&room.pcm, &said.pcm).unwrap();
        assert!(c > 0.999 && at == 700 * 16, "{c} at {at}");
        // through 24 kHz and back, at a third of the volume: still the same sound
        let up = Wav {
            rate: 24_000,
            pcm: room.at(24_000).iter().map(|s| s / 3).collect(),
        };
        let (c, at) = find_in(&up.at(16_000), &said.pcm).unwrap();
        assert!(c > 0.9 && at.abs_diff(700 * 16) <= 2, "{c} at {at}");
        // another voice, or a tone, is not it
        let other = make(16_000, &["voice:900:11"]);
        assert!(find_in(&room.pcm[..1600 * 16], &other.pcm).unwrap().0 < 0.5);
        let tone = make(16_000, &["tone:880:900"]);
        assert!(find_in(&room.pcm, &tone.pcm).unwrap().0 < 0.3);
        assert_eq!(find_in(&said.pcm, &room.pcm), None);
        assert_eq!(find_in(&[0; 2000], &said.pcm[..1000]), None);
    }

    #[test]
    fn bad_segments_are_refused() {
        for bad in [
            "tone:440",
            "noise:5",
            "voice",
            "beeps:880:100:5",
            "tone:a:5",
            "silence:-1",
        ] {
            assert!(synth(16_000, &[bad.to_string()]).is_err(), "{bad}");
        }
        assert!(synth(100, &["silence:1".to_string()]).is_err());
    }
}
