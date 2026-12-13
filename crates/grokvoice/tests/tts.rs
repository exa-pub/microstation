//! Reading text aloud: TextToSpeech → clip (WAV or MP3) → decoder → resampler → playout.

mod common;

use std::cell::RefCell;
use std::time::Duration;

use audiokit::clip::{ClipDecoder, ClipKind};
use audiokit::playout::{Playout, PlayoutConfig};
use audiokit::resample::Resampler;
use common::*;
use fakegrok::speech::beeps;
use grokpb::connect::Code;
use grokvoice::playout::{PlayoutSink, SharedPlayout};
use grokvoice::connect::RpcError;
use grokvoice::tts::{self, TtsBuffers, TtsConfig, TtsError, TtsInfo, TtsRequest};
use grokvoice::Url;
use serde_json::json;

/// A sink that records what is queued, over a shared playout buffer that a "speaker" drains.
struct Rec<'a> {
    inner: SharedPlayout<'a, Vec<i16>>,
    pushed: Vec<i16>,
    ended: bool,
}

impl PlayoutSink for Rec<'_> {
    fn free(&self) -> usize {
        self.inner.free()
    }
    fn push(&mut self, samples: &[i16]) {
        assert!(samples.len() <= self.inner.free());
        self.pushed.extend_from_slice(samples);
        self.inner.push(samples);
    }
    fn end_of_stream(&mut self) {
        self.ended = true;
        self.inner.end_of_stream();
    }
    fn flush(&mut self) {
        self.inner.flush();
    }
    fn queued(&self) -> usize {
        self.inner.queued()
    }
    fn played(&self) -> u64 {
        self.inner.played()
    }
    fn is_idle(&self) -> bool {
        self.inner.is_idle()
    }
}

struct Played {
    info: Result<TtsInfo, TtsError>,
    /// What was queued into the sink.
    pushed: Vec<i16>,
    /// What the speaker emitted.
    speaker: Vec<i16>,
    ended: bool,
    connections: usize,
}

struct Setup<'a> {
    fake: &'a fakegrok::Fake,
    device: &'a fakegrok::sim::SimDevice,
    speaker_rate: u32,
    /// Capacity of the playout buffer in seconds, and of the spool in bytes.
    playout_s: f32,
    spool: usize,
    /// The speaker drains this many times faster than real time (keeps the tests short).
    speed: u32,
    read_chunk: usize,
}

async fn play(s: &Setup<'_>, req: TtsRequest<'_>) -> Played {
    let urls = s.fake.urls();
    let cfg = TtsConfig::new(Url::parse(&urls.api).unwrap(), s.speaker_rate);
    let mut connector = TestConnector::new(s.fake.ca_der());
    connector.read_chunk = s.read_chunk;
    let playout = RefCell::new(Playout::new(
        vec![0i16; (s.speaker_rate as f32 * s.playout_s) as usize],
        PlayoutConfig {
            sample_rate: s.speaker_rate,
            ..Default::default()
        },
    ));
    let mut sink = Rec {
        inner: SharedPlayout(&playout),
        pushed: Vec::new(),
        ended: false,
    };
    let (mut rx, mut tx, mut spool, mut pcm) = (
        vec![0u8; 1024],
        vec![0u8; 2048],
        vec![0u8; s.spool],
        vec![0i16; 1152],
    );
    let bufs = TtsBuffers {
        rx: &mut rx,
        tx: &mut tx,
        spool: &mut spool,
        pcm: &mut pcm,
    };
    let mut auth = SimAuth(s.device);
    let mut speaker = Vec::new();
    let block = (s.speaker_rate / 100) as usize;
    let prebuffer =
        (s.speaker_rate as usize) * usize::from(PlayoutConfig::default().prebuffer_ms) / 1000;
    let info = {
        let speak = tts::speak(&mut connector, &mut auth, &cfg, &req, &mut sink, bufs);
        tokio::pin!(speak);
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        loop {
            tokio::select! {
                info = &mut speak => break info,
                _ = tick.tick() => {
                    // At most `speed` times real time, and only audio that is there: a real
                    // speaker would play silence (before the prebuffer is reached) or
                    // concealment (an underrun) while the stream is behind, which here only
                    // happens when the test machine is slow. What it emits is then the same on
                    // any machine; the pacing that the tests check stays.
                    for _ in 0..s.speed {
                        let ready = {
                            let p = playout.borrow();
                            p.len() >= if p.is_playing() { block } else { prebuffer.max(block) }
                        };
                        if !ready {
                            break;
                        }
                        let mut out = vec![0i16; block];
                        playout.borrow_mut().pop(&mut out);
                        speaker.extend_from_slice(&out);
                    }
                }
            }
        }
    };
    // Play out the rest.
    while !playout.borrow().is_idle() {
        let mut out = vec![0i16; block];
        playout.borrow_mut().pop(&mut out);
        speaker.extend_from_slice(&out);
    }
    Played {
        info,
        pushed: sink.pushed,
        speaker,
        ended: sink.ended,
        connections: connector.log.len(),
    }
}

fn request(text: &str) -> TtsRequest<'_> {
    TtsRequest {
        text,
        voice_id: None,
        language: None,
        speed: None,
    }
}

#[tokio::test]
async fn wav_clip_is_played_sample_exact() {
    let fake = start_fake_with(json!({"tts_format": "wav"})).await;
    let device = logged_in(&fake).await;
    // 50 characters: the emulator makes 3 s of beeps at 24 kHz.
    let text = "The quick brown fox jumps over the lazy dog today.";
    assert_eq!(text.len(), 50);
    let want = beeps(24_000, 3000);

    // A small playout buffer and the smallest spool: the response is read at playback pace.
    let s = Setup {
        fake: &fake,
        device: &device,
        speaker_rate: 24_000,
        playout_s: 0.25,
        spool: 1024,
        speed: 4,
        read_chunk: 0,
    };
    let played = play(
        &s,
        TtsRequest {
            text: "  The quick brown fox jumps over the lazy dog today.\n",
            voice_id: Some("ara"),
            language: Some("en"),
            speed: Some(1.25),
        },
    )
    .await;
    let info = played.info.expect("played");
    assert_eq!(
        (info.kind, info.clip_rate, info.channels, info.mime.as_str()),
        (ClipKind::Wav, 24_000, 1, "audio/wav")
    );
    assert_eq!(info.clip_bytes as usize, 44 + want.len() * 2);
    assert_eq!(info.samples as usize, want.len());
    assert!(
        played.pushed == want,
        "the clip reached the sink sample-exact"
    );
    assert!(played.ended);
    assert!(
        info.queued_ms >= 500,
        "paced by the speaker: {} ms for 3 s of audio at 4x",
        info.queued_ms
    );
    // The speaker emitted it (the playout buffer fades the very start in and conceals
    // underruns, so compare by correlation).
    let (c, _) = correlation(&want, &played.speaker, 2400);
    assert!(c > 0.98, "correlation {c:.3}");
    let sent = &fake.tts_requests()[0];
    assert_eq!(
        sent,
        &json!({"text": text, "voice_id": "ara", "language": "en", "speed": 1.25, "with_timestamps": false})
    );
    assert_clean(&fake);

    // A spool as large as the clip: the download completes long before the playback.
    let s = Setup {
        spool: 200_000,
        ..s
    };
    let played = play(&s, request(text)).await;
    let info = played.info.unwrap();
    assert!(played.pushed == want);
    assert!(
        info.downloaded_ms + 300 < info.queued_ms,
        "downloaded after {} ms, queued after {} ms",
        info.downloaded_ms,
        info.queued_ms
    );

    // A 16 kHz speaker: resampled in a stream, equal to the offline conversion.
    let s = Setup {
        speaker_rate: 16_000,
        read_chunk: 7,
        speed: 20,
        ..s
    };
    let played = play(&s, request(text)).await;
    assert_eq!(played.info.unwrap().clip_rate, 24_000);
    let mut rs = Resampler::new(24_000, 16_000).unwrap();
    let mut offline = vec![0i16; want.len()];
    let (_, n) = rs.process(&want, &mut offline);
    offline.truncate(n);
    assert!(
        played.pushed == offline,
        "{} vs {} samples",
        played.pushed.len(),
        offline.len()
    );
    assert_eq!(played.connections, 1);
    assert_clean(&fake);
}

/// Decodes a whole clip offline: the reference for the streamed path.
fn decode_all(clip: &[u8]) -> (Vec<i16>, u32) {
    let mut dec = ClipDecoder::new();
    let mut out = vec![0i16; 1152];
    let mut pcm = Vec::new();
    let mut rest = clip;
    while !rest.is_empty() {
        let (used, made) = dec.decode(rest, &mut out).expect("decodable");
        pcm.extend_from_slice(&out[..made]);
        rest = &rest[used..];
    }
    loop {
        let made = dec.finish(&mut out).unwrap();
        if made == 0 {
            break;
        }
        pcm.extend_from_slice(&out[..made]);
    }
    (pcm, dec.info().unwrap().sample_rate)
}

#[cfg(feature = "mp3")]
#[tokio::test]
async fn mp3_clips_are_decoded_in_a_stream() {
    let fake = start_fake().await;
    let device = logged_in(&fake).await;

    // The emulator's default answer: silent MPEG-2 Layer III frames (24 kHz, 24 ms each).
    let s = Setup {
        fake: &fake,
        device: &device,
        speaker_rate: 24_000,
        playout_s: 0.5,
        spool: 2048,
        speed: 10,
        read_chunk: 0,
    };
    let played = play(&s, request("Twenty characters ok")).await;
    let info = played.info.expect("played");
    assert_eq!(
        (info.kind, info.clip_rate, info.channels, info.mime.as_str()),
        (ClipKind::Mp3, 24_000, 1, "audio/mpeg")
    );
    // 20 characters = 1200 ms = 50 frames of 576 samples.
    assert_eq!(info.clip_bytes, 50 * 192);
    assert!(
        (49 * 576..=50 * 576).contains(&(info.samples as usize)),
        "{} samples",
        info.samples
    );
    assert!(
        played.pushed.iter().all(|s| s.unsigned_abs() < 4),
        "silence"
    );

    // Real speech: the decoder's fixtures, served by the emulator. What reaches the sink is
    // exactly what decoding the whole file at once gives, whatever the chunking.
    let data = concat!(env!("CARGO_MANIFEST_DIR"), "/../audiokit/tests/data/");
    for (file, rate, channels, speaker_rate) in [
        ("speech_24k_mono_64k.mp3", 24_000, 1, 24_000),
        ("speech_44k1_stereo_128k.mp3", 44_100, 2, 24_000),
        ("speech_24k_mono_64k.mp3", 24_000, 1, 16_000),
    ] {
        let clip = std::fs::read(format!("{data}{file}")).expect("fixture");
        let (reference, clip_rate) = decode_all(&clip);
        assert_eq!(clip_rate, rate);
        assert!(rms(&reference) > 500.0, "the fixture is not silence");
        let want = if clip_rate == speaker_rate {
            reference.clone()
        } else {
            let mut rs = Resampler::new(clip_rate, speaker_rate).unwrap();
            let mut out = vec![0i16; rs.max_output(reference.len()) + 64];
            let (_, n) = rs.process(&reference, &mut out);
            out.truncate(n);
            out
        };
        for (spool, read_chunk) in [(1024, 0), (4096, 13), (1 << 20, 0)] {
            fake.script_tts_clip(clip.clone(), "audio/mpeg");
            let s = Setup {
                fake: &fake,
                device: &device,
                speaker_rate,
                playout_s: 0.3,
                spool,
                speed: 20,
                read_chunk,
            };
            let played = play(&s, request("Read this aloud.")).await;
            let info = played.info.expect("played");
            assert_eq!(
                (
                    info.kind,
                    info.clip_rate,
                    info.channels,
                    info.clip_bytes as usize
                ),
                (ClipKind::Mp3, rate, channels, clip.len())
            );
            assert_eq!(played.pushed.len(), want.len(), "{file} spool {spool}");
            assert!(played.pushed == want, "{file}: streamed decode equals the offline decode (spool {spool}, reads of {read_chunk})");
            // The speaker emitted all of it (it runs 20 times too fast here, so the timeline
            // has gaps; compare the energy).
            let energy = |x: &[i16]| x.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>();
            let ratio = energy(&played.speaker) / energy(&want);
            assert!(
                (0.9..=1.1).contains(&ratio),
                "{file}: speaker energy / clip energy = {ratio:.3}"
            );
        }
    }
    assert_clean(&fake);
}

#[cfg(not(feature = "mp3"))]
#[tokio::test]
async fn mp3_without_the_feature_is_refused_cleanly() {
    let fake = start_fake().await;
    let device = logged_in(&fake).await;
    let s = Setup {
        fake: &fake,
        device: &device,
        speaker_rate: 24_000,
        playout_s: 0.5,
        spool: 2048,
        speed: 10,
        read_chunk: 0,
    };
    let played = play(&s, request("Twenty characters ok")).await;
    assert_eq!(
        played.info.err(),
        Some(TtsError::Clip(audiokit::clip::ClipError::Unsupported))
    );
    assert!(played.pushed.is_empty());
}

#[tokio::test]
async fn refusals_and_bad_clips() {
    let fake = start_fake_with(json!({"tts_format": "wav"})).await;
    let device = logged_in(&fake).await;
    let s = Setup {
        fake: &fake,
        device: &device,
        speaker_rate: 24_000,
        playout_s: 0.5,
        spool: 2048,
        speed: 10,
        read_chunk: 0,
    };

    // Checked before anything is sent.
    assert_eq!(
        play(&s, request("   \n")).await.info.err(),
        Some(TtsError::EmptyText)
    );
    let long = "é".repeat(1501);
    let refused = play(&s, request(&long)).await;
    assert_eq!(
        (refused.info.err(), refused.connections),
        (Some(TtsError::TextTooLong), 0)
    );
    // 1500 characters (3000 bytes) are fine.
    let ok = play(&Setup { speed: 200, ..s }, request(&long[..3000])).await;
    assert_eq!(ok.info.unwrap().samples, 90_000 * 24);

    // The plan has no speech synthesis.
    fake.update_config(json!({"tts_denied": true})).unwrap();
    assert_eq!(
        play(&s, request("Hello")).await.info.err(),
        Some(TtsError::NotAvailable)
    );
    fake.update_config(json!({"tts_denied": false})).unwrap();

    // Not audio at all; a WAV that is not PCM16; a rate that cannot be converted.
    fake.script_tts_clip(
        b"<html>this is not audio, it is a web page of some length</html>".repeat(2000),
        "text/html",
    );
    let played = play(&s, request("Hello")).await;
    assert_eq!(
        played.info.err(),
        Some(TtsError::Clip(audiokit::clip::ClipError::UnknownFormat))
    );
    assert!(played.pushed.is_empty());
    let mut odd = fakegrok::speech::wav_file(&samples_to_bytes(&beeps(22_050, 300)), 22_050);
    fake.script_tts_clip(odd.clone(), "audio/wav");
    assert_eq!(
        play(&s, request("Hello")).await.info.err(),
        Some(TtsError::UnsupportedRate(22_050))
    );
    odd[34] = 8; // bits per sample
    fake.script_tts_clip(odd, "audio/wav");
    assert_eq!(
        play(&s, request("Hello")).await.info.err(),
        Some(TtsError::Clip(audiokit::clip::ClipError::Unsupported))
    );

    // Transport trouble.
    fake.add_fault_json(
        json!({"target": "TextToSpeech", "times": 1, "action": "truncate", "after_bytes": 5000}),
    )
    .unwrap();
    let cut = play(&s, request("A sentence that is cut off in the middle.")).await;
    assert!(
        matches!(
            cut.info,
            Err(TtsError::Rpc(RpcError::Closed | RpcError::Io(_)))
        ),
        "{:?}",
        cut.info
    );
    assert!(
        !cut.pushed.is_empty() && !cut.ended,
        "what arrived was played; the end was not announced"
    );
    fake.expire_access_tokens();
    let err = play(&s, request("Hello")).await.info.unwrap_err();
    assert!(
        matches!(&err, TtsError::Rpc(e) if e.code() == Some(Code::Unauthenticated)),
        "{err:?}"
    );
}
