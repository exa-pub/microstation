//! Dictation and speech synthesis (protocol spec §4.6): `TranscribeAudio`, `TextToSpeech`,
//! `GetDictationVocabulary`. `StreamStt` (the Connect bidi stream over HTTP/2) is not emulated:
//! no client of this repository uses it.
//!
//! The recognizer is fake: it answers with a scripted or canned transcript. What matters for
//! tests is that every byte of audio it receives is recorded and can be fetched as WAV.
//!
//! Nothing here was verified against production; open choices are marked `ASSUMPTION`.

use std::collections::VecDeque;

use grokpb::aiserver::v1 as pb;
use grokpb::connect::Code;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::headers::check_profile_b;
use crate::http::{Ctx, RpcError, RpcResult};
use crate::state::Inner;

/// One scripted recognition result.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SttScript {
    /// The final transcript.
    pub text: String,
    /// Fail with this Connect code instead (e.g. `resource_exhausted`).
    pub error: Option<String>,
    /// Pause before the final result.
    pub delay_ms: u64,
}

/// Audio the emulator received.
#[derive(Debug, Clone, Serialize)]
pub struct Recording {
    pub id: u64,
    /// `transcribe_audio` or `voice_call`.
    pub source: String,
    pub at_ms: i64,
    pub sample_rate: u32,
    /// PCM s16le mono; empty if the upload was not PCM/WAV (then see `raw_bytes`).
    #[serde(skip)]
    pub pcm: Vec<u8>,
    pub pcm_bytes: usize,
    pub duration_ms: u64,
    pub mime_type: String,
    /// The upload as received, for containers the emulator does not decode.
    #[serde(skip)]
    pub raw: Vec<u8>,
    pub raw_bytes: usize,
    /// What the recognizer answered.
    pub transcript: String,
    /// Language, key terms, number of chunks, how the stream ended, call id, ...
    pub meta: Value,
}

impl Recording {
    /// The recording as a WAV file (PCM16 mono).
    pub fn wav(&self) -> Vec<u8> {
        wav_file(&self.pcm, self.sample_rate)
    }
}

#[derive(Default)]
pub struct SpeechState {
    pub stt_scripts: VecDeque<SttScript>,
    pub recordings: Vec<Recording>,
    /// Every `TextToSpeech` request, as JSON.
    pub tts_requests: Vec<Value>,
    /// Clips (audio bytes, mime type) for the next `TextToSpeech` answers instead of the
    /// synthetic ones: lets a test play real encoded audio through a client.
    pub tts_clips: VecDeque<(Vec<u8>, String)>,
}

/// What [`record`] stores.
#[derive(Default)]
pub struct NewRecording<'a> {
    pub source: &'a str,
    pub sample_rate: u32,
    pub pcm: Vec<u8>,
    pub mime_type: &'a str,
    pub raw: Vec<u8>,
    pub transcript: &'a str,
    pub meta: Value,
}

/// Stores a recording and returns its id.
pub fn record(inner: &Inner, new: NewRecording<'_>) -> u64 {
    let at_ms = inner.now_ms();
    let mut st = inner.st();
    let id = st.next_id();
    let duration_ms = if new.sample_rate > 0 { new.pcm.len() as u64 * 1000 / (u64::from(new.sample_rate) * 2) } else { 0 };
    st.speech.recordings.push(Recording {
        id,
        source: new.source.to_owned(),
        at_ms,
        sample_rate: new.sample_rate,
        pcm_bytes: new.pcm.len(),
        duration_ms,
        pcm: new.pcm,
        mime_type: new.mime_type.to_owned(),
        raw_bytes: new.raw.len(),
        raw: new.raw,
        transcript: new.transcript.to_owned(),
        meta: new.meta,
    });
    drop(st);
    inner.bump();
    id
}

/// A canonical 44-byte-header WAV file around PCM s16le mono samples.
pub fn wav_file(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// What a WAV file holds.
#[derive(Debug, PartialEq, Eq)]
pub struct WavInfo {
    pub format: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
    pub data: Vec<u8>,
}

/// Parses a RIFF/WAVE file: the `fmt ` and `data` chunks, wherever they are.
pub fn parse_wav(file: &[u8]) -> Result<WavInfo, String> {
    if file.len() < 12 || &file[..4] != b"RIFF" || &file[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut pos = 12;
    let mut fmt = None;
    let mut data = None;
    while pos + 8 <= file.len() {
        let id = &file[pos..pos + 4];
        let len = u32::from_le_bytes(file[pos + 4..pos + 8].try_into().expect("4 bytes")) as usize;
        let start = pos + 8;
        // Streamed WAVs may announce a data length of 0 or 0xFFFFFFFF: take the rest.
        let end = if id == b"data" && (len == 0 || start + len > file.len()) { file.len() } else { start + len };
        if end > file.len() {
            return Err(format!("chunk {:?} runs past the end of the file", String::from_utf8_lossy(id)));
        }
        match id {
            b"fmt " if len >= 16 => {
                let c = &file[start..end];
                fmt = Some((
                    u16::from_le_bytes([c[0], c[1]]),
                    u16::from_le_bytes([c[2], c[3]]),
                    u32::from_le_bytes([c[4], c[5], c[6], c[7]]),
                    u16::from_le_bytes([c[14], c[15]]),
                ));
            }
            b"data" => data = Some(file[start..end].to_vec()),
            _ => {}
        }
        pos = end + (len & 1);
    }
    let (format, channels, sample_rate, bits) = fmt.ok_or("no fmt chunk")?;
    Ok(WavInfo { format, channels, sample_rate, bits, data: data.ok_or("no data chunk")? })
}

/// A beeping tone as PCM16 samples: 880 Hz, 160 ms on, 90 ms off.
pub fn beeps(sample_rate: u32, duration_ms: u32) -> Vec<i16> {
    let total = (u64::from(sample_rate) * u64::from(duration_ms) / 1000) as usize;
    let period = (sample_rate / 4).max(1) as usize; // 250 ms
    let on = period * 160 / 250;
    (0..total)
        .map(|i| {
            let in_period = i % period;
            if in_period >= on {
                return 0;
            }
            // Short fades avoid clicks.
            let fade = (in_period.min(on - in_period) as f64 / (f64::from(sample_rate) * 0.005)).min(1.0);
            let phase = i as f64 * 880.0 * std::f64::consts::TAU / f64::from(sample_rate);
            (phase.sin() * 9000.0 * fade) as i16
        })
        .collect()
}

pub fn samples_to_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// Silent MPEG-2 Layer III audio (24 kHz mono, 64 kbit/s): 192-byte frames of 24 ms each.
/// A real decoder plays it as silence; it exercises streaming MP3 handling without an encoder.
pub fn silent_mp3(duration_ms: u32) -> Vec<u8> {
    const FRAME: usize = 192;
    let frames = (duration_ms.div_ceil(24)).max(1) as usize;
    let mut out = vec![0u8; frames * FRAME];
    for frame in out.chunks_mut(FRAME) {
        // Sync, MPEG-2, Layer III, no CRC | 64 kbit/s, 24 kHz | mono, original.
        frame[..4].copy_from_slice(&[0xFF, 0xF3, 0x84, 0xC4]);
    }
    out
}

// -------------------------------------------------------------------------------------------
// Unary RPCs
// -------------------------------------------------------------------------------------------

fn next_script(inner: &Inner) -> SttScript {
    let default_text = inner.cfg().stt_default_text;
    inner.st().speech.stt_scripts.pop_front().unwrap_or(SttScript { text: default_text, ..Default::default() })
}

fn script_error(script: &SttScript) -> Option<RpcError> {
    script.error.as_deref().map(|code| RpcError::new(Code::parse(code).unwrap_or(Code::Unknown), "scripted speech failure"))
}

pub fn transcribe_audio(ctx: &Ctx, req: pb::TranscribeAudioRequest) -> RpcResult<pb::TranscribeAudioResponse> {
    check_profile_b(ctx)?;
    let cfg = ctx.inner.cfg();
    if req.audio.is_empty() {
        return Err(RpcError::new(Code::InvalidArgument, "audio is empty"));
    }
    if req.mime_type.contains(';') {
        ctx.violation("transcribe/mime-params", format!("mime_type {:?}: the client strips parameters before sending", req.mime_type));
    }
    let mime = req.mime_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    let mut meta = json!({"language": req.language, "upload_bytes": req.audio.len()});
    let (sample_rate, pcm, raw) = match mime.as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" => {
            if !cfg.transcribe_accepts_wav {
                // ASSUMPTION: whether production accepts WAV is unknown; this is the "it does not" switch.
                return Err(RpcError::new(Code::InvalidArgument, "unsupported audio format audio/wav"));
            }
            let wav = parse_wav(&req.audio).map_err(|e| {
                ctx.violation("transcribe/wav", e.clone());
                RpcError::new(Code::InvalidArgument, format!("cannot read the WAV file: {e}"))
            })?;
            meta["wav"] = json!({"format": wav.format, "channels": wav.channels, "sample_rate": wav.sample_rate, "bits": wav.bits});
            if wav.format != 1 || wav.channels != 1 || wav.bits != 16 {
                ctx.violation(
                    "transcribe/wav-format",
                    format!("WAV is format {} with {} channel(s) of {} bits; send PCM16 mono", wav.format, wav.channels, wav.bits),
                );
                (wav.sample_rate, Vec::new(), req.audio.clone())
            } else {
                if wav.data.len() % 2 != 0 {
                    ctx.violation("transcribe/wav-format", "odd number of PCM bytes");
                }
                (wav.sample_rate, wav.data, Vec::new())
            }
        }
        "audio/webm" | "audio/mp4" | "audio/mpeg" | "audio/ogg" => (0, Vec::new(), req.audio.clone()),
        other => {
            ctx.violation("transcribe/mime-type", format!("mime_type {other:?} is not one the desktop ever sent"));
            return Err(RpcError::new(Code::InvalidArgument, format!("unsupported audio format {other}")));
        }
    };
    let script = next_script(&ctx.inner);
    if let Some(err) = script_error(&script) {
        return Err(err);
    }
    record(&ctx.inner, NewRecording { source: "transcribe_audio", sample_rate, pcm, mime_type: &mime, raw, transcript: &script.text, meta });
    Ok(pb::TranscribeAudioResponse { text: script.text, transcription_time_ms: 120 })
}

pub fn text_to_speech(ctx: &Ctx, req: pb::TextToSpeechRequest) -> RpcResult<pb::TextToSpeechResponse> {
    check_profile_b(ctx)?;
    let cfg = ctx.inner.cfg();
    if cfg.tts_denied {
        return Err(RpcError::new(Code::PermissionDenied, "your plan does not include speech synthesis"));
    }
    let chars = req.text.chars().count();
    if req.text.trim().is_empty() {
        return Err(RpcError::new(Code::InvalidArgument, "text is empty"));
    }
    if req.text.trim() != req.text {
        ctx.violation("tts/text", "text is sent trimmed");
    }
    if chars > 1500 {
        ctx.violation("tts/text", format!("text has {chars} characters; the client cuts it to 1500"));
        return Err(RpcError::new(Code::InvalidArgument, "text is too long"));
    }
    ctx.inner.st().speech.tts_requests.push(json!({
        "text": req.text, "voice_id": req.voice_id, "language": req.language, "speed": req.speed, "with_timestamps": req.with_timestamps,
    }));
    // 60 ms per character, like unhurried speech.
    let duration_ms = (chars as u32 * 60).clamp(240, 90_000);
    let scripted = ctx.inner.st().speech.tts_clips.pop_front();
    let (audio, mime_type) = match (scripted, cfg.tts_format.as_str()) {
        (Some((audio, mime_type)), _) => (audio, mime_type),
        (None, "wav") => (wav_file(&samples_to_bytes(&beeps(24_000, duration_ms)), 24_000), "audio/wav".to_owned()),
        (None, _) => (silent_mp3(duration_ms), "audio/mpeg".to_owned()),
    };
    let (mut char_start_ms, mut char_end_ms) = (Vec::new(), Vec::new());
    if req.with_timestamps == Some(true) {
        for i in 0..chars as u32 {
            char_start_ms.push((duration_ms * i / chars as u32) as i32);
            char_end_ms.push((duration_ms * (i + 1) / chars as u32) as i32);
        }
    }
    Ok(pb::TextToSpeechResponse { audio, mime_type, synthesis_time_ms: 80, char_start_ms, char_end_ms })
}

pub fn dictation_vocabulary(ctx: &Ctx, req: pb::GetDictationVocabularyRequest) -> RpcResult<pb::GetDictationVocabularyResponse> {
    check_profile_b(ctx)?;
    Ok(pb::GetDictationVocabularyResponse { keyterms: req.dictionary_terms })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_round_trip() {
        let pcm = samples_to_bytes(&beeps(16_000, 500));
        assert_eq!(pcm.len(), 16_000);
        let file = wav_file(&pcm, 16_000);
        assert_eq!(file.len(), 44 + pcm.len());
        let info = parse_wav(&file).unwrap();
        assert_eq!((info.format, info.channels, info.sample_rate, info.bits), (1, 1, 16_000, 16));
        assert_eq!(info.data, pcm);
    }

    #[test]
    fn wav_with_extra_chunks_and_streamed_length() {
        let pcm = [1u8, 2, 3, 4];
        let mut file = wav_file(&pcm, 8000);
        // Insert a LIST chunk of odd length (padded) before "data".
        let list: &[u8] = b"LIST\x03\x00\x00\x00abc\x00";
        file.splice(36..36, list.iter().copied());
        assert_eq!(parse_wav(&file).unwrap().data, pcm);
        // A streamed file announces data length 0xFFFFFFFF.
        let mut streamed = wav_file(&pcm, 8000);
        streamed[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_wav(&streamed).unwrap().data, pcm);
        assert!(parse_wav(b"RIFFxxxxWAVE").is_err());
        assert!(parse_wav(b"OggS").is_err());
    }

    #[test]
    fn beeps_are_audible_and_bounded() {
        let s = beeps(24_000, 1000);
        assert_eq!(s.len(), 24_000);
        let peak = s.iter().map(|v| v.unsigned_abs()).max().unwrap();
        assert!((8000..=9000).contains(&peak), "peak {peak}");
        // The off part of each period is silent.
        assert!(s[5000..5900].iter().all(|v| *v == 0));
    }

    #[test]
    fn mp3_frames() {
        let clip = silent_mp3(100);
        assert_eq!(clip.len(), 192 * 5);
        assert!(clip.chunks(192).all(|f| f[..2] == [0xFF, 0xF3]));
    }
}
