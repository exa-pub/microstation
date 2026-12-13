//! Clip decoding: WAV and MP3 through `ClipDecoder`, in every chunking, checked against the
//! source signal and against an independent MP3 decoder.
//!
//! The MP3 fixtures in `tests/data` were produced by `tools/mkfixtures` from signals that the
//! tests regenerate from the same seeds.

use audiokit::clip::{ClipDecoder, ClipError, ClipInfo, ClipKind};
use audiokit::synth::speech;
use audiokit::wav;

const MONO_24K: &[u8] = include_bytes!("data/speech_24k_mono_64k.mp3");
const STEREO_44K: &[u8] = include_bytes!("data/speech_44k1_stereo_128k.mp3");

fn decode_all(data: &[u8], chunk: usize) -> Result<(Option<ClipInfo>, Vec<i16>), ClipError> {
    let mut dec = ClipDecoder::new();
    let mut out = Vec::new();
    let mut buf = vec![0i16; ClipDecoder::MIN_OUT];
    for piece in data.chunks(chunk.max(1)) {
        let mut piece = piece;
        while !piece.is_empty() {
            let (used, made) = dec.decode(piece, &mut buf)?;
            assert!(used > 0 || made > 0, "no progress");
            out.extend_from_slice(&buf[..made]);
            piece = &piece[used..];
        }
    }
    loop {
        let made = dec.finish(&mut buf)?;
        if made == 0 {
            break;
        }
        out.extend_from_slice(&buf[..made]);
    }
    Ok((dec.info(), out))
}

/// Finds the lag (0..max_lag) at which `b` best matches `a`, and the SNR of `a` against the
/// gain-matched `b` at that lag.
fn align(a: &[i16], b: &[i16], max_lag: usize) -> (usize, f64) {
    let n = a.len().min(b.len() - max_lag) - 2000;
    let mut best = (0, f64::MIN);
    for lag in 0..max_lag {
        let mut dot = 0.0;
        for i in (1000..n).step_by(3) {
            dot += f64::from(a[i]) * f64::from(b[i + lag]);
        }
        if dot > best.1 {
            best = (lag, dot);
        }
    }
    let lag = best.0;
    let (mut ab, mut bb, mut aa) = (0.0, 0.0, 0.0);
    for i in 1000..n {
        let (x, y) = (f64::from(a[i]), f64::from(b[i + lag]));
        ab += x * y;
        bb += y * y;
        aa += x * x;
    }
    let g = ab / bb;
    let err = aa - 2.0 * g * ab + g * g * bb;
    (lag, 10.0 * (aa / err).log10())
}

#[test]
fn wav_clip_mono_and_stereo_in_any_chunking() {
    let samples: Vec<i16> = (0..5000)
        .map(|i| ((i * 37) % 20_001 - 10_000) as i16)
        .collect();
    let mut bytes = wav::header(24_000, 10_000).to_vec();
    bytes.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    for chunk in [1, 3, 44, 45, 1000, 100_000] {
        let (info, out) = decode_all(&bytes, chunk).unwrap();
        assert_eq!(
            info,
            Some(ClipInfo {
                kind: ClipKind::Wav,
                sample_rate: 24_000,
                channels: 1
            })
        );
        assert_eq!(out, samples, "chunk {chunk}");
    }
    // Stereo with a streaming length: mixed down.
    let mut st = wav::header_with(16_000, 2, wav::STREAMING).to_vec();
    for s in &samples {
        st.extend_from_slice(&s.to_le_bytes());
        st.extend_from_slice(&(s / 2).to_le_bytes());
    }
    for chunk in [1, 2, 3, 5, 4096] {
        let (info, out) = decode_all(&st, chunk).unwrap();
        assert_eq!(info.unwrap().channels, 2);
        assert_eq!(out.len(), samples.len());
        assert!(
            out.iter()
                .zip(&samples)
                .all(|(o, s)| *o == ((i32::from(*s) + i32::from(*s / 2)) >> 1) as i16),
            "chunk {chunk}"
        );
    }
}

#[test]
fn unsupported_and_unknown_inputs() {
    let mut buf = vec![0i16; ClipDecoder::MIN_OUT];
    // 8-bit WAV.
    let mut h = wav::header(8000, 4).to_vec();
    h[34] = 8;
    h.extend_from_slice(&[1, 2, 3, 4]);
    assert_eq!(decode_all(&h, 7).unwrap_err(), ClipError::Unsupported);
    // Random bytes: no MPEG frame anywhere.
    let mut x: u32 = 7;
    let junk: Vec<u8> = (0..100_000)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            // Never 0xFF, so that no frame sync can appear.
            ((x >> 24) as u8).min(0xFE)
        })
        .collect();
    assert_eq!(
        decode_all(&junk, 999).unwrap_err(),
        ClipError::UnknownFormat
    );
    // Too small an output buffer, and too little data to tell.
    let mut dec = ClipDecoder::new();
    assert_eq!(
        dec.decode(b"RIFF", &mut [0i16; 100]).unwrap_err(),
        ClipError::OutputTooSmall
    );
    assert_eq!(dec.decode(b"RI", &mut buf).unwrap(), (2, 0));
    assert_eq!(dec.finish(&mut buf).unwrap_err(), ClipError::UnknownFormat);
    assert_eq!(
        dec.decode(b"more", &mut buf).unwrap_err(),
        ClipError::UnknownFormat,
        "errors are sticky"
    );
    // Nothing at all is an empty clip.
    assert_eq!(ClipDecoder::new().finish(&mut buf).unwrap(), 0);
    assert_eq!(decode_all(b"", 1).unwrap(), (None, vec![]));
}

#[test]
fn silent_mpeg2_frames_as_the_emulator_sends_them() {
    // fakegrok's TextToSpeech: 192-byte MPEG-2 Layer III frames (24 kHz, mono, 64 kbit/s),
    // header only, everything else zero. 576 samples each.
    let mut clip = vec![0u8; 192 * 25];
    for frame in clip.chunks_mut(192) {
        frame[..4].copy_from_slice(&[0xFF, 0xF3, 0x84, 0xC4]);
    }
    for chunk in [1, 191, 192, 193, 1000, 100_000] {
        let (info, out) = decode_all(&clip, chunk).unwrap();
        assert_eq!(
            info,
            Some(ClipInfo {
                kind: ClipKind::Mp3,
                sample_rate: 24_000,
                channels: 1
            }),
            "chunk {chunk}"
        );
        assert_eq!(out.len(), 25 * 576, "chunk {chunk}");
        assert!(out.iter().all(|s| *s == 0));
    }
}

#[test]
fn mp3_speech_24k_mono_matches_the_source_and_another_decoder() {
    let source = speech(24_000, 4242, 5, 5000, 150, 150).samples;
    let (info, reference) = decode_all(MONO_24K, 100_000).unwrap();
    assert_eq!(
        info,
        Some(ClipInfo {
            kind: ClipKind::Mp3,
            sample_rate: 24_000,
            channels: 1
        })
    );
    // Whole frames; at least the source length.
    assert_eq!(reference.len() % 576, 0);
    assert!(
        reference.len() >= source.len() && reference.len() < source.len() + 4 * 576,
        "{} vs {}",
        reference.len(),
        source.len()
    );
    // Any chunking gives the same samples.
    for chunk in [1, 7, 191, 192, 500, 4096, 5000] {
        let (_, out) = decode_all(MONO_24K, chunk).unwrap();
        assert_eq!(out.len(), reference.len(), "chunk {chunk}");
        assert!(out == reference, "chunk {chunk}");
    }
    // Against the source: the codec delay (encoder + decoder) and a lossy-codec SNR.
    let (lag, snr) = align(&source, &reference, 3000);
    println!(
        "24 kHz mono 64 kbit/s: codec delay {lag} samples, SNR against the source {snr:.1} dB"
    );
    assert!(snr > 15.0, "{snr:.1} dB at lag {lag}");
    // Against sori-mp3 (independent implementation, ISO-compliance tested by its authors).
    let other = sori_mp3::decode_all(MONO_24K, sori_mp3::DecoderOptions::default());
    assert_eq!(other.format.unwrap().sample_rate, 24_000);
    let other: Vec<i16> = other
        .pcm
        .iter()
        .map(|v| (v * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
        .collect();
    let (lag2, snr2) = align(&other, &reference, 3000);
    println!("24 kHz mono 64 kbit/s: against sori-mp3: offset {lag2} samples, SNR {snr2:.1} dB");
    assert!(snr2 > 80.0, "{snr2:.1} dB at offset {lag2}");
}

#[test]
fn mp3_44k1_stereo_with_info_tag_is_mixed_down() {
    let left = speech(44_100, 777, 4, 3000, 100, 100).samples;
    let mono: Vec<i16> = left
        .iter()
        .enumerate()
        .map(|(i, l)| {
            ((i32::from(*l) + i32::from(if i >= 40 { left[i - 40] / 2 } else { 0 })) >> 1) as i16
        })
        .collect();
    let (info, reference) = decode_all(STEREO_44K, 1441).unwrap();
    assert_eq!(
        info,
        Some(ClipInfo {
            kind: ClipKind::Mp3,
            sample_rate: 44_100,
            channels: 2
        })
    );
    for chunk in [1, 333, 3000, 100_000] {
        assert!(
            decode_all(STEREO_44K, chunk).unwrap().1 == reference,
            "chunk {chunk}"
        );
    }
    let (lag, snr) = align(&mono, &reference, 4000);
    println!("44.1 kHz stereo 128 kbit/s: delay {lag} samples (includes the silent Info frame), SNR against the source {snr:.1} dB");
    assert!(snr > 12.0, "{snr:.1} dB at lag {lag}");
    let other = sori_mp3::decode_all(STEREO_44K, sori_mp3::DecoderOptions::default());
    let other: Vec<i16> = other
        .pcm
        .chunks(2)
        .map(|p| (((p[0] + p[1]) * 16384.0).round()).clamp(-32768.0, 32767.0) as i16)
        .collect();
    let (lag2, snr2) = align(&other, &reference, 4000);
    println!(
        "44.1 kHz stereo 128 kbit/s: against sori-mp3: offset {lag2} samples, SNR {snr2:.1} dB"
    );
    assert!(snr2 > 60.0, "{snr2:.1} dB at offset {lag2}");
}

#[test]
fn id3_tags_junk_and_damage_are_survived() {
    let (_, reference) = decode_all(MONO_24K, 100_000).unwrap();
    // ID3v2 tag in front (size is 7 bits per byte: 300 = 2 * 128 + 44), ID3v1 tag behind.
    let mut tagged = b"ID3\x04\x00\x00\x00\x00\x02\x2C".to_vec();
    tagged.extend((0..300).map(|i| if i % 50 == 0 { 0xFF } else { 0xF3 }));
    tagged.extend_from_slice(MONO_24K);
    tagged.extend_from_slice(b"TAG");
    tagged.extend_from_slice(&[b' '; 125]);
    for chunk in [1, 100, 5000, 1_000_000] {
        let (_, out) = decode_all(&tagged, chunk).unwrap();
        assert!(
            out == reference,
            "chunk {chunk}: {} vs {}",
            out.len(),
            reference.len()
        );
    }
    // A hole in the middle (lost bytes): decoding resumes, most of the audio survives.
    let mut holed = MONO_24K[..8000].to_vec();
    holed.extend_from_slice(&MONO_24K[8300..]);
    let (_, out) = decode_all(&holed, 777).unwrap();
    assert!(
        out.len() + 6 * 576 >= reference.len() && out.len() <= reference.len(),
        "{} of {}",
        out.len(),
        reference.len()
    );
    // The tail after the hole is the same audio.
    let tail = 20_000;
    assert!(out[out.len() - tail..] == reference[reference.len() - tail..]);
    // Truncated in the middle of a frame: everything before decodes.
    let (_, cut) = decode_all(&MONO_24K[..10_000], 512).unwrap();
    assert_eq!(cut.len(), (10_000 / 192) * 576);
    assert!(cut[..] == reference[..cut.len()]);
}

#[test]
fn mp3_decoding_fits_a_small_stack() {
    // The decoder state is boxed; decoding must not need much stack on top (a firmware task
    // has a few tens of kB). Run the whole decode on a 20 kB thread: building the 31 kB state on
    // the stack before boxing it, for instance, would overflow it.
    let handle = std::thread::Builder::new()
        .stack_size(20 * 1024)
        .spawn(|| decode_all(STEREO_44K, 1024).unwrap().1.len())
        .unwrap();
    assert!(handle.join().unwrap() > 100_000);
}
