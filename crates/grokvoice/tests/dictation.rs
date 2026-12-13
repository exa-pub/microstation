//! Dictation against the in-process emulator.

mod common;

use std::time::Duration;

use common::*;
use fakegrok::speech::SttScript;
use grokpb::connect::Code;
use grokvoice::connect::RpcError;
use grokvoice::dictation::{
    Dictation, DictationBuffers, DictationConfig, DictationError, DictationEvent, DictationPath,
    Grow, Recording,
};
use grokvoice::Url;
use serde_json::json;

/// Speech, then enough silence for the end-of-utterance detector.
fn utterance(ms: u32, seed: u64) -> Vec<i16> {
    let mut pcm = vec![0i16; 3200];
    pcm.extend(
        speech_like(16_000, ms, seed)
            .into_iter()
            .map(|s| s.saturating_mul(2)),
    );
    pcm.extend(std::iter::repeat_n(0i16, 16 * 1600));
    pcm
}

/// Feeds the audio in 20 ms frames, like a microphone task (but as fast as it goes), handling
/// events in between as an embedder would. Stops feeding at `EndOfSpeech`.
async fn dictate<C: grokvoice::Connector, A: grokvoice::AuthProvider, S: Recording>(
    d: &mut Dictation<'_, C, A, S>,
    pcm: &[i16],
    stop_at_eos: bool,
) -> (Vec<DictationEvent>, usize) {
    let mut events = Vec::new();
    let mut fed = 0;
    for frame in pcm.chunks(320) {
        match d.push_audio(frame).await {
            Ok(()) => fed += frame.len(),
            Err(_) => break,
        }
        // Whatever is ready, without waiting.
        while let Ok(e) = tokio::time::timeout(Duration::from_millis(1), d.next_event()).await {
            events.push(e);
        }
        if stop_at_eos && events.contains(&DictationEvent::EndOfSpeech) {
            break;
        }
    }
    (events, fed)
}

#[tokio::test]
async fn unary_dictation_with_a_wav_upload() {
    let fake = start_fake().await;
    let device = logged_in(&fake).await;
    fake.script_stt(SttScript {
        text: "напомни мне завтра".into(),
        ..Default::default()
    });
    let urls = fake.urls();
    let mut cfg = DictationConfig::new(Url::parse(&urls.api).unwrap(), DictationPath::Unary);
    cfg.language = Some("ru");
    let mut connector = TestConnector::new(fake.ca_der());
    // Tiny reads and writes on the client side, too.
    connector.read_chunk = 5;
    connector.write_chunk = 700;
    // Room for ten seconds.
    let (mut rx, mut tx, mut audio) = (vec![0u8; 1024], vec![0u8; 2048], vec![0u8; 320_000]);
    let bufs = DictationBuffers {
        rx: &mut rx,
        tx: &mut tx,
        audio: &mut audio,
    };
    let mut d = Dictation::start(&mut connector, SimAuth(&device), &cfg, bufs)
        .await
        .expect("start");
    let pcm = utterance(1800, 4);
    let (events, fed) = dictate(&mut d, &pcm, true).await;
    assert_eq!(
        events,
        [DictationEvent::SpeechStarted, DictationEvent::EndOfSpeech],
        "only the local VAD speaks on this path"
    );
    let text = d.finish().await.expect("transcript").to_owned();
    assert_eq!(text, "напомни мне завтра");
    drop(d);
    assert_eq!(connector.log.len(), 1, "one connection");
    assert!(connector.log[0].ends_with("tls=true alpn=[]"));

    let rec = fake
        .wait_recording("transcribe_audio", T)
        .await
        .expect("recording");
    assert_eq!(
        (rec.sample_rate, rec.mime_type.as_str()),
        (16_000, "audio/wav")
    );
    assert!(rec.pcm == samples_to_bytes(&pcm[..fed]), "sample-exact");
    assert_eq!(rec.meta["language"], "ru");
    assert_eq!(
        rec.meta["wav"],
        json!({"format": 1, "channels": 1, "sample_rate": 16_000, "bits": 16})
    );
    assert_eq!(
        rec.meta["upload_bytes"].as_u64().unwrap() as usize,
        44 + fed * 2
    );
    assert_clean(&fake);
}

/// A speaker across the room (the microphone has no gain of its own): the end of speech is
/// found in the recording as it is, and what is uploaded has a normal level.
#[tokio::test]
async fn a_quiet_speakers_recording_is_uploaded_at_a_normal_level() {
    let fake = start_fake().await;
    let device = logged_in(&fake).await;
    fake.script_stt(SttScript {
        text: "from far away".into(),
        ..Default::default()
    });
    let urls = fake.urls();
    let cfg = DictationConfig::new(Url::parse(&urls.api).unwrap(), DictationPath::Unary);
    let mut connector = TestConnector::new(fake.ca_der());
    let (mut rx, mut tx, mut audio) = (vec![0u8; 1024], vec![0u8; 2048], vec![0u8; 320_000]);
    let bufs = DictationBuffers {
        rx: &mut rx,
        tx: &mut tx,
        audio: &mut audio,
    };
    let mut d = Dictation::start(&mut connector, SimAuth(&device), &cfg, bufs)
        .await
        .expect("start");
    // -56 dBFS or so: a hundredth of the usual test utterance, in a room 20 dB below it
    let mut seed = 12345u32;
    let pcm: Vec<i16> = utterance(1800, 4)
        .into_iter()
        .map(|s| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            s / 100 + (seed % 9) as i16 - 4
        })
        .collect();
    let quiet_peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
    assert!(quiet_peak < 400, "{quiet_peak}");
    let (events, fed) = dictate(&mut d, &pcm, true).await;
    assert_eq!(events, [DictationEvent::SpeechStarted, DictationEvent::EndOfSpeech]);
    assert!(fed < pcm.len(), "the recording ended by itself");
    assert_eq!(d.finish().await.expect("transcript"), "from far away");
    let rec = fake
        .wait_recording("transcribe_audio", T)
        .await
        .expect("recording");
    let sent: Vec<i16> = rec
        .pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    assert_eq!(sent.len(), fed);
    let peak = sent.iter().map(|s| s.unsigned_abs()).max().unwrap();
    // one gain for all of it: 30 dB at most, the loudest sample at half of full scale at most
    assert!(
        peak > 20 * quiet_peak && peak <= 16_500,
        "peak {peak} from {quiet_peak}"
    );
    assert_clean(&fake);
}

/// Counts the connections that have been opened, for a test that wants to look while the
/// dictation holds the connector.
struct Counting<'a>(&'a mut TestConnector, std::rc::Rc<std::cell::Cell<usize>>);

impl grokvoice::Connector for Counting<'_> {
    type Stream = <TestConnector as grokvoice::Connector>::Stream;
    type Error = String;

    async fn connect(&mut self, target: &grokvoice::Target<'_>) -> Result<Self::Stream, String> {
        let stream = self.0.connect(target).await?;
        self.1.set(self.1.get() + 1);
        Ok(stream)
    }
}

#[tokio::test]
async fn the_upload_uses_a_connection_opened_while_the_user_speaks() {
    let fake = start_fake().await;
    let device = logged_in(&fake).await;
    let urls = fake.urls();
    let cfg = DictationConfig::new(Url::parse(&urls.api).unwrap(), DictationPath::Unary);
    let mut connector = TestConnector::new(fake.ca_der());
    let opened = std::rc::Rc::new(std::cell::Cell::new(0));
    let pcm = utterance(1500, 9);
    for (round, text) in ["the first one", "the second one"].into_iter().enumerate() {
        fake.script_stt(SttScript {
            text: text.into(),
            ..Default::default()
        });
        if round == 1 {
            // the server drops the connection that was opened ahead when the request comes
            // (it went stale while the user spoke): the request is made once more
            fake.add_fault_json(
                json!({"target": "TranscribeAudio", "times": 1, "action": "close"}),
            )
            .unwrap();
        }
        opened.set(0);
        let (mut rx, mut tx, mut audio) = (vec![0u8; 1024], vec![0u8; 2048], vec![0u8; 320_000]);
        let bufs = DictationBuffers {
            rx: &mut rx,
            tx: &mut tx,
            audio: &mut audio,
        };
        let counting = Counting(&mut connector, opened.clone());
        let mut d = Dictation::start(counting, SimAuth(&device), &cfg, bufs)
            .await
            .expect("start");
        // (nothing is connected by `start`: it must not keep the first words waiting)
        assert_eq!(opened.get(), 0);
        let (events, _) = dictate(&mut d, &pcm, true).await;
        assert!(events.contains(&DictationEvent::EndOfSpeech));
        assert_eq!(opened.get(), 1, "connected while the recording ran");
        assert_eq!(d.finish().await.expect("transcript"), text);
        assert_eq!(opened.get(), 1 + round, "round {round}");
    }
}

#[tokio::test]
async fn one_shot_transcription_of_a_recording_in_pieces() {
    let fake = start_fake().await;
    let device = logged_in(&fake).await;
    fake.script_stt(SttScript {
        text: "hey grok what time is it".into(),
        ..Default::default()
    });
    let urls = fake.urls();
    let mut cfg = DictationConfig::new(Url::parse(&urls.api).unwrap(), DictationPath::Unary);
    cfg.language = Some("en");
    let mut connector = TestConnector::new(fake.ca_der());
    connector.read_chunk = 7;
    connector.write_chunk = 900;
    // A wake clip and the utterance that followed it, from two ring buffers (one of which
    // had wrapped): four pieces, one of them empty, odd lengths.
    let clip = speech_like(16_000, 700, 21);
    let rest = utterance(1500, 22);
    let pieces: [&[i16]; 4] = [&clip[..4001], &clip[4001..], &[], &rest];
    let (mut rx, mut tx) = (vec![0u8; 1024], vec![0u8; 2048]);
    let text = grokvoice::dictation::transcribe(
        &mut connector,
        SimAuth(&device),
        &cfg,
        &pieces,
        &mut rx,
        &mut tx,
    )
    .await
    .expect("transcript");
    assert_eq!(text, "hey grok what time is it");
    assert_eq!(connector.log.len(), 1, "one connection");
    assert!(connector.log[0].ends_with("tls=true alpn=[]"), "no HTTP/2");

    // One request with one WAV: the pieces back to back, sample for sample.
    let rec = fake
        .wait_recording("transcribe_audio", T)
        .await
        .expect("recording");
    let mut whole = clip.clone();
    whole.extend_from_slice(&rest);
    assert_eq!(
        (rec.sample_rate, rec.mime_type.as_str()),
        (16_000, "audio/wav")
    );
    assert!(rec.pcm == samples_to_bytes(&whole), "sample-exact");
    assert_eq!(rec.meta["language"], "en");
    assert_eq!(
        rec.meta["wav"],
        json!({"format": 1, "channels": 1, "sample_rate": 16_000, "bits": 16})
    );
    assert_eq!(
        rec.meta["upload_bytes"].as_u64().unwrap() as usize,
        44 + whole.len() * 2
    );
    assert_eq!(fake.recordings().len(), 1);

    // Nothing to send: no request. Buffers that cannot hold the heads: refused at once.
    let mut connector = TestConnector::new(fake.ca_der());
    let none: [&[i16]; 2] = [&[], &[]];
    let err = grokvoice::dictation::transcribe(
        &mut connector,
        SimAuth(&device),
        &cfg,
        &none,
        &mut rx,
        &mut tx,
    )
    .await;
    assert_eq!(err.err(), Some(DictationError::NoAudio));
    let err = grokvoice::dictation::transcribe(
        &mut connector,
        SimAuth(&device),
        &cfg,
        &pieces,
        &mut rx[..100],
        &mut tx,
    )
    .await;
    assert_eq!(err.err(), Some(DictationError::BufferTooSmall));
    assert!(connector.log.is_empty());

    // A server that refuses is reported as it is for a dictation.
    fake.update_config(json!({"transcribe_accepts_wav": false}))
        .unwrap();
    let err = grokvoice::dictation::transcribe(
        &mut connector,
        SimAuth(&device),
        &cfg,
        &pieces,
        &mut rx,
        &mut tx,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            &err,
            DictationError::Rpc(RpcError::Status {
                code: Code::InvalidArgument,
                ..
            })
        ),
        "{err:?}"
    );
    fake.update_config(json!({"transcribe_accepts_wav": true}))
        .unwrap();
    assert_clean(&fake);
}

#[tokio::test]
async fn unary_path_failures_and_limits() {
    let fake = start_fake().await;
    let device = logged_in(&fake).await;
    let urls = fake.urls();
    let cfg = DictationConfig::new(Url::parse(&urls.api).unwrap(), DictationPath::Unary);
    let pcm = utterance(600, 5);

    // The recording buffer is the limit: when it is full the dictation ends itself.
    {
        let mut connector = TestConnector::new(fake.ca_der());
        let (mut rx, mut tx, mut audio) = (vec![0u8; 1024], vec![0u8; 2048], vec![0u8; 16_000]);
        let mut d = Dictation::start(
            &mut connector,
            SimAuth(&device),
            &cfg,
            DictationBuffers {
                rx: &mut rx,
                tx: &mut tx,
                audio: &mut audio,
            },
        )
        .await
        .unwrap();
        let (events, _) = dictate(&mut d, &pcm, false).await;
        assert!(d.is_full());
        assert_eq!(events.iter().filter(|e| **e == DictationEvent::EndOfSpeech).count(), 1);
        d.finish()
            .await
            .expect("the part that fitted is transcribed");
        let rec = fake.wait_recording("transcribe_audio", T).await.unwrap();
        assert!(rec.pcm == samples_to_bytes(&pcm[..8000]));
    }

    // Nothing recorded: no request at all.
    {
        let mut connector = TestConnector::new(fake.ca_der());
        let (mut rx, mut tx, mut audio) = (vec![0u8; 1024], vec![0u8; 2048], vec![0u8; 16_000]);
        let mut d = Dictation::start(
            &mut connector,
            SimAuth(&device),
            &cfg,
            DictationBuffers {
                rx: &mut rx,
                tx: &mut tx,
                audio: &mut audio,
            },
        )
        .await
        .unwrap();
        assert_eq!(d.finish().await.err(), Some(DictationError::NoAudio));
        drop(d);
        assert!(connector.log.is_empty());
    }

    let run = |patch: serde_json::Value| {
        fake.update_config(patch).unwrap();
        let fake = &fake;
        let device = &device;
        let cfg = cfg.clone();
        let pcm = &pcm;
        async move {
            let mut connector = TestConnector::new(fake.ca_der());
            let (mut rx, mut tx, mut audio) = (vec![0u8; 1024], vec![0u8; 2048], vec![0u8; 64_000]);
            let mut d = Dictation::start(
                &mut connector,
                SimAuth(device),
                &cfg,
                DictationBuffers {
                    rx: &mut rx,
                    tx: &mut tx,
                    audio: &mut audio,
                },
            )
            .await
            .unwrap();
            dictate(&mut d, pcm, false).await;
            d.finish().await.map(str::to_owned)
        }
    };
    // Production might not take WAV: the error says so.
    let err = run(json!({"transcribe_accepts_wav": false}))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, DictationError::Rpc(RpcError::Status { code: Code::InvalidArgument, http: 400, message }) if message.as_str().contains("audio/wav")),
        "{err:?}"
    );
    fake.update_config(json!({"transcribe_accepts_wav": true}))
        .unwrap();

    // A scripted recognizer failure, a load balancer's 502, a dropped connection, a response
    // cut short.
    fake.script_stt(SttScript {
        error: Some("resource_exhausted".into()),
        ..Default::default()
    });
    let err = run(json!({})).await.unwrap_err();
    assert_eq!(
        match &err {
            DictationError::Rpc(e) => e.code(),
            _ => None,
        },
        Some(Code::ResourceExhausted)
    );
    fake.add_fault_json(json!({"target": "TranscribeAudio", "times": 1, "action": "http", "status": 502, "body": "<html>bad gateway</html>", "content_type": "text/html"})).unwrap();
    let err = run(json!({})).await.unwrap_err();
    assert!(
        matches!(
            &err,
            DictationError::Rpc(RpcError::Status {
                code: Code::Unavailable,
                http: 502,
                ..
            })
        ),
        "{err:?}"
    );
    // (twice: a request that fails this way on the connection opened ahead is made once more)
    fake.add_fault_json(json!({"target": "TranscribeAudio", "times": 2, "action": "close"}))
        .unwrap();
    let err = run(json!({})).await.unwrap_err();
    assert!(
        matches!(
            &err,
            DictationError::Rpc(RpcError::Closed | RpcError::Io(_))
        ),
        "{err:?}"
    );
    fake.add_fault_json(
        json!({"target": "TranscribeAudio", "times": 2, "action": "truncate", "after_bytes": 3}),
    )
    .unwrap();
    let err = run(json!({})).await.unwrap_err();
    assert!(
        matches!(
            &err,
            DictationError::Rpc(RpcError::Closed | RpcError::Io(_) | RpcError::Protocol(_))
        ),
        "{err:?}"
    );

    // An expired access token is reported as such, so that the embedder refreshes and retries.
    fake.expire_access_tokens();
    let err = run(json!({})).await.unwrap_err();
    assert!(
        matches!(&err, DictationError::Rpc(e) if e.is_unauthenticated()),
        "{err:?}"
    );
}

/// The recording buffer need not be zeroed (`Grow`: a vector's spare capacity, written for the
/// first time as the recording arrives): the upload is the same as from a zeroed buffer, the
/// vector is filled in place (never reallocated), and a full one ends the dictation as a full
/// slice does.
#[tokio::test]
async fn a_recording_buffer_that_is_not_zeroed_records_the_same() {
    let fake = start_fake().await;
    let device = logged_in(&fake).await;
    let urls = fake.urls();
    let cfg = DictationConfig::new(Url::parse(&urls.api).unwrap(), DictationPath::Unary);
    let pcm = utterance(600, 7);
    for (cap, full) in [(100_000, false), (16_000, true)] {
        let mut uploads = Vec::new();
        for grow in [false, true] {
            let mut connector = TestConnector::new(fake.ca_der());
            let (mut rx, mut tx) = (vec![0u8; 1024], vec![0u8; 2048]);
            let mut zeroed = vec![0u8; cap];
            let mut lazy: Vec<u8> = Vec::with_capacity(cap);
            let at = lazy.as_ptr();
            if grow {
                let mut d = Dictation::start(
                    &mut connector,
                    SimAuth(&device),
                    &cfg,
                    DictationBuffers {
                        rx: &mut rx,
                        tx: &mut tx,
                        audio: Grow::new(&mut lazy),
                    },
                )
                .await
                .unwrap();
                dictate(&mut d, &pcm, false).await;
                assert_eq!(d.is_full(), full);
                d.finish().await.expect("transcribed");
            } else {
                let mut d = Dictation::start(
                    &mut connector,
                    SimAuth(&device),
                    &cfg,
                    DictationBuffers {
                        rx: &mut rx,
                        tx: &mut tx,
                        audio: &mut zeroed[..],
                    },
                )
                .await
                .unwrap();
                dictate(&mut d, &pcm, false).await;
                assert_eq!(d.is_full(), full);
                d.finish().await.expect("transcribed");
            }
            if grow {
                assert_eq!(lazy.as_ptr(), at, "reallocated");
                assert_eq!(lazy.capacity(), cap);
                assert_eq!(lazy.len(), (pcm.len() * 2).min(cap));
            }
            let rec = fake.wait_recording("transcribe_audio", T).await.unwrap();
            uploads.push(rec.pcm);
        }
        assert_eq!(uploads[0], uploads[1], "capacity {cap}");
        let kept = (cap / 2).min(pcm.len());
        assert_eq!(uploads[1], samples_to_bytes(&pcm[..kept]));
    }
    assert_clean(&fake);
}
