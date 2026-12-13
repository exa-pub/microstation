//! Dictation and speech synthesis: TranscribeAudio, TextToSpeech.

mod common;

use common::*;
use fakegrok::sim::Profile;
use fakegrok::speech::{beeps, parse_wav, samples_to_bytes, wav_file, SttScript};
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::{ai_service, grok_bot_service};
use grokpb::connect::Code;
use serde_json::json;

#[tokio::test]
async fn unary_transcription_of_a_wav() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let pcm = samples_to_bytes(&beeps(16_000, 700));
    let req = pb::TranscribeAudioRequest { audio: wav_file(&pcm, 16_000), mime_type: "audio/wav".into(), language: Some("ru".into()) };
    fake.script_stt(SttScript { text: "привет".into(), ..Default::default() });
    let resp: pb::TranscribeAudioResponse = d.call(Profile::User, ai_service::TRANSCRIBE_AUDIO, &req).await.unwrap();
    assert_eq!(resp.text, "привет");
    let rec = fake.wait_recording("transcribe_audio", T).await.unwrap();
    assert_eq!((rec.pcm.as_slice(), rec.sample_rate, rec.mime_type.as_str()), (pcm.as_slice(), 16_000, "audio/wav"));
    assert_eq!(rec.meta["language"], "ru");
    assert_clean(&fake);

    // Without a script the canned text is used; other containers are stored as they came.
    let webm = pb::TranscribeAudioRequest { audio: vec![0x1a, 0x45, 0xdf, 0xa3, 1, 2, 3], mime_type: "audio/webm".into(), language: None };
    let resp: pb::TranscribeAudioResponse = d.call(Profile::User, ai_service::TRANSCRIBE_AUDIO, &webm).await.unwrap();
    assert_eq!(resp.text, fake.config().stt_default_text);
    let rec = fake.recordings().pop().unwrap();
    assert_eq!((rec.raw.len(), rec.pcm.len()), (7, 0));

    // The "production does not take WAV" switch, and bad input.
    fake.update_config(json!({"transcribe_accepts_wav": false})).unwrap();
    assert_eq!(d.call::<_, pb::TranscribeAudioResponse>(Profile::User, ai_service::TRANSCRIBE_AUDIO, &req).await.unwrap_err().code, Code::InvalidArgument);
    fake.update_config(json!({"transcribe_accepts_wav": true})).unwrap();
    let stereo = {
        let mut f = wav_file(&pcm, 16_000);
        f[22] = 2;
        pb::TranscribeAudioRequest { audio: f, mime_type: "audio/wav;codecs=1".into(), language: None }
    };
    d.call::<_, pb::TranscribeAudioResponse>(Profile::User, ai_service::TRANSCRIBE_AUDIO, &stereo).await.unwrap();
    assert_eq!(rules(&fake), ["transcribe/mime-params", "transcribe/wav-format"]);
    let empty = pb::TranscribeAudioRequest { audio: vec![], mime_type: "audio/wav".into(), language: None };
    assert_eq!(d.call::<_, pb::TranscribeAudioResponse>(Profile::User, ai_service::TRANSCRIBE_AUDIO, &empty).await.unwrap_err().code, Code::InvalidArgument);
}

#[tokio::test]
async fn speech_synthesis() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let req = pb::TextToSpeechRequest { text: "Hello there, station.".into(), with_timestamps: Some(true), voice_id: Some("ara".into()), ..Default::default() };
    let resp: pb::TextToSpeechResponse = d.call(Profile::User, ai_service::TEXT_TO_SPEECH, &req).await.unwrap();
    assert_eq!(resp.mime_type, "audio/mpeg");
    assert_eq!(&resp.audio[..2], [0xFF, 0xF3], "MPEG-2 Layer III frame sync");
    assert_eq!(resp.audio.len() % 192, 0);
    assert_eq!(resp.char_start_ms.len(), 21);
    assert_eq!(resp.char_end_ms.len(), 21);
    assert!(resp.char_start_ms.windows(2).all(|w| w[0] <= w[1]));
    assert_eq!(fake.inner.st().speech.tts_requests[0]["voice_id"], "ara");

    // PCM for a firmware without an MP3 decoder.
    fake.update_config(json!({"tts_format": "wav"})).unwrap();
    let resp: pb::TextToSpeechResponse =
        d.call(Profile::User, ai_service::TEXT_TO_SPEECH, &pb::TextToSpeechRequest { text: "Short.".into(), ..Default::default() }).await.unwrap();
    assert_eq!(resp.mime_type, "audio/wav");
    let wav = parse_wav(&resp.audio).unwrap();
    assert_eq!((wav.sample_rate, wav.channels, wav.bits), (24_000, 1, 16));
    assert!(resp.char_start_ms.is_empty(), "no timestamps unless asked");

    let long = pb::TextToSpeechRequest { text: "a".repeat(1501), ..Default::default() };
    assert_eq!(d.call::<_, pb::TextToSpeechResponse>(Profile::User, ai_service::TEXT_TO_SPEECH, &long).await.unwrap_err().code, Code::InvalidArgument);
    fake.update_config(json!({"tts_denied": true})).unwrap();
    assert_eq!(d.call::<_, pb::TextToSpeechResponse>(Profile::User, ai_service::TEXT_TO_SPEECH, &req).await.unwrap_err().code, Code::PermissionDenied);

    let vocab: pb::GetDictationVocabularyResponse = d
        .call(Profile::User, grok_bot_service::GET_DICTATION_VOCABULARY, &pb::GetDictationVocabularyRequest { dictionary_terms: vec!["Core2".into()] })
        .await
        .unwrap();
    assert_eq!(vocab.keyterms, ["Core2"]);
}

#[tokio::test]
async fn scripted_tts_clip() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    // A test supplies real encoded audio; it is served once, then the synthetic clip is back.
    fake.script_tts_clip(b"ID3 not really an mp3".to_vec(), "audio/mpeg");
    let req = pb::TextToSpeechRequest { text: "Hello.".into(), ..Default::default() };
    let resp: pb::TextToSpeechResponse = d.call(Profile::User, ai_service::TEXT_TO_SPEECH, &req).await.unwrap();
    assert_eq!((resp.audio.as_slice(), resp.mime_type.as_str()), (&b"ID3 not really an mp3"[..], "audio/mpeg"));
    let resp: pb::TextToSpeechResponse = d.call(Profile::User, ai_service::TEXT_TO_SPEECH, &req).await.unwrap();
    assert_eq!(&resp.audio[..2], [0xFF, 0xF3]);
    assert_eq!(fake.tts_requests().len(), 2);
    assert_clean(&fake);
}
