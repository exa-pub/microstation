//! Sending by dictation: a clip as the microphone, the dictation sheet of the real UI, the
//! emulator's speech recognition.

mod common;

use audiokit::filter::DcBlocker;
use common::*;
use convo::{Config, DictationPath, Output, ServiceEvent};
use fakegrok::speech::SttScript;
use serde_json::json;
use uimodel::{AudioState, ChatUpdate, DictationFail, DictationModel, Model, Route, RowKind, TouchPhase};

const MAIN: &str = "bot_main_0001";

fn config(path: DictationPath) -> Config {
    let mut config = Config {
        separator_gap: None,
        ..Config::default()
    };
    config.dictation.path = path;
    config
}

fn dictation(model: impl Fn(&DictationModel) -> bool) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Dictation(m)) if model(m))
}

fn recording() -> impl Fn(&Output) -> bool {
    |o| {
        matches!(
            o,
            Output::Service(ServiceEvent::Audio(AudioState::Recording))
        )
    }
}

/// What the recogniser must have received: the microphone's samples through the front end's
/// high-pass, sample for sample.
fn expected(heard: &[i16]) -> Vec<i16> {
    let mut out = heard.to_vec();
    DcBlocker::new(16_000, 80).process(&mut out);
    out
}

async fn open_main_chat(c: &Ctx<'_>) {
    c.st.go(Route::Bots);
    c.st.wait_for("the bots list", |o| {
        matches!(o, Output::Ui(Model::Bots(uimodel::Listing::Items(_))))
    })
    .await;
    c.st.press(zone::row(0));
    c.st.wait_for("the chat", |o| {
        matches!(o, Output::Ui(Model::Chat(ChatUpdate::Open { .. })))
    })
    .await;
    c.st.settle(100).await;
}

fn script(server: &Server, text: &str) {
    server.fake.script_stt(SttScript {
        text: text.into(),
        ..Default::default()
    });
}

/// The sheet's flows: redo, send, a failing recogniser, hold to talk, a busy microphone, too
/// short, cancelled.
#[test]
fn dictate_redo_send_and_failures() {
    let server = Server::start(json!({}));
    scenario(&server, CORE2_V13, config(DictationPath::Unary), async |c| {
        let (st, board) = (c.st, &c.rig.board);
        open_main_chat(c).await;

        // Tap "Dictate": the recording runs until the speaker has finished (local VAD).
        script(c.server, "Привет, как дела?");
        board.say(utterance(16_000, 300, 1300, 4000, 7));
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("the microphone", recording()).await;
        assert!(board.mic_is_open());
        st.settle(900).await;
        st.advance(3000);
        st.calm(45, 0);
        st.snapshot("dictate_recording");
        st.live_levels.set(true);
        st.wait_for(
            "recognising by itself",
            dictation(|m| *m == DictationModel::Recognising),
        )
        .await;
        st.wait_for(
            "the text",
            dictation(|m| matches!(m, DictationModel::Result(t) if t == "Привет, как дела?")),
        )
        .await;
        assert!(
            !board.mic_is_open(),
            "the microphone is released before the result is shown"
        );
        assert!(st.saw(|o| matches!(o, Output::Service(ServiceEvent::Audio(AudioState::Idle)))));
        assert!(
            c.rig.out.max_mic_level.get() > 40,
            "the meter moved: {}",
            c.rig.out.max_mic_level.get()
        );
        st.settle(100).await;
        st.snapshot("dictate_result");
        // The recogniser got the microphone's audio, all of it and nothing else: about
        // 0.3 s + 1.3 s of speech + the 0.8 s of silence that ended it.
        let first = c.server.fake.recordings().pop().expect("a recording");
        assert_eq!(
            (first.source.as_str(), first.sample_rate),
            ("transcribe_audio", 16_000)
        );
        let heard = board.heard.borrow().clone();
        assert_eq!(
            bytes_to_samples(&first.pcm),
            expected(&heard),
            "sample-exact"
        );
        assert!(
            (2200..3000).contains(&first.duration_ms),
            "{} ms",
            first.duration_ms
        );
        assert!(std::fs::write(
            std::env::temp_dir().join("convo-dictation.wav"),
            first.wav()
        )
        .is_ok());

        // "Redo": a second take, ended by hand.
        script(c.server, "Что нового на станции?");
        board.say(utterance(16_000, 200, 900, 5000, 11));
        board.heard.borrow_mut().clear();
        st.forget();
        st.press(zone::SHEET_REDO);
        st.wait_for("the microphone again", recording()).await;
        st.settle(1500).await;
        st.press(zone::SHEET_STOP);
        st.wait_for(
            "the second text",
            dictation(|m| matches!(m, DictationModel::Result(t) if t == "Что нового на станции?")),
        )
        .await;
        let second = c.server.fake.recordings().pop().unwrap();
        assert_eq!(
            bytes_to_samples(&second.pcm),
            expected(&board.heard.borrow())
        );
        assert!(
            (1300..2100).contains(&second.duration_ms),
            "{} ms",
            second.duration_ms
        );

        // "Send": the message appears at once, is confirmed by its echo, and is answered.
        st.forget();
        st.press(zone::SHEET_SEND);
        st.wait_for("the pending bubble", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => {
                row.pending && row.kind == RowKind::User && row.text == "Что нового на станции?"
            }
            _ => false,
        })
        .await;
        st.wait_for("the answer", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => {
                row.kind == RowKind::Bot && row.text == "You said: Что нового на станции?"
            }
            _ => false,
        })
        .await;
        st.settle(200).await;
        let rows = st.transcript();
        let tail: Vec<(RowKind, &str, bool)> = rows[rows.len() - 2..]
            .iter()
            .map(|r| (r.kind, r.text.as_str(), r.pending))
            .collect();
        assert_eq!(
            tail,
            [
                (RowKind::User, "Что нового на станции?", false),
                (RowKind::Bot, "You said: Что нового на станции?", false)
            ],
            "the placeholder was replaced by the transcript's row"
        );
        let sent = c.server.fake.sent_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            (sent[0]["text"].as_str(), sent[0]["agent_id"].as_str()),
            (Some("Что нового на станции?"), Some(MAIN))
        );
        assert_eq!(
            (&sent[0]["initiator"], &sent[0]["send_source"]),
            (&json!(0), &json!(0)),
            "as the desktop sends"
        );
        assert!(sent[0]["rich_text"]
            .as_str()
            .unwrap()
            .contains("Что нового на станции?"));
        st.snapshot("dictate_sent");

        // The recogniser fails.
        c.server.fake.script_stt(SttScript {
            error: Some("unavailable".into()),
            ..Default::default()
        });
        board.say(utterance(16_000, 100, 600, 3000, 13));
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("the microphone", recording()).await;
        st.wait_for(
            "the failure",
            dictation(|m| *m == DictationModel::Failed(DictationFail::Network)),
        )
        .await;
        st.wait("the microphone released", |_| !board.mic_is_open())
            .await;
        st.settle(100).await;
        st.snapshot("dictate_failed");
        st.press(zone::SHEET_CANCEL);

        // Hold to talk: recording while the finger is down.
        script(c.server, "Коротко.");
        board.say(utterance(16_000, 50, 700, 3000, 17));
        st.forget();
        let dictate = st
            .ui
            .borrow_mut()
            .targets()
            .iter()
            .find(|(id, _)| *id == zone::CHAT_DICTATE)
            .map(|(_, r)| *r)
            .unwrap();
        let (x, y) = (
            (dictate.x + dictate.w / 2) as i16,
            (dictate.y + dictate.h / 2) as i16,
        );
        st.touch(TouchPhase::Down, x, y);
        st.wait_for("the microphone", recording()).await;
        st.settle(900).await;
        st.advance(900);
        st.touch(TouchPhase::Up, x, y);
        st.wait_for(
            "the text",
            dictation(|m| matches!(m, DictationModel::Result(t) if t == "Коротко.")),
        )
        .await;
        st.press(zone::SHEET_CANCEL);

        // Something else holds the microphone.
        board.mic_busy.set(1);
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for(
            "the refusal",
            dictation(|m| *m == DictationModel::Failed(DictationFail::Other)),
        )
        .await;
        assert!(st.saw(|o| matches!(o, Output::Ui(Model::Toast(uimodel::ToastKind::Error, text)) if text.contains("microphone"))));
        st.press(zone::SHEET_CANCEL);

        // A tap and an immediate "Done": too short to be anything.
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("the microphone", recording()).await;
        st.press(zone::SHEET_STOP);
        st.wait_for(
            "nothing heard",
            dictation(|m| *m == DictationModel::Failed(DictationFail::NoSpeech)),
        )
        .await;
        st.press(zone::SHEET_CANCEL);

        // Cancelled while recording: the microphone is released, nothing is recognised.
        let before = c.server.fake.recordings().len();
        board.say(utterance(16_000, 100, 2000, 3000, 19));
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("the microphone", recording()).await;
        st.settle(500).await;
        st.press(zone::SHEET_CANCEL);
        st.wait("the microphone released", |_| !board.mic_is_open())
            .await;
        st.settle(300).await;
        assert_eq!(c.server.fake.recordings().len(), before);
        assert!(st.saw(dictation(|m| *m == DictationModel::Idle)));
        assert_eq!(board.refusals.get(), 0);
        assert!(
            c.rig
                .voice_log
                .borrow()
                .iter()
                .all(|l| l.contains("alpn=[]")),
            "{:?}",
            c.rig.voice_log.borrow()
        );
        assert!(st.unhandled.borrow().is_empty());
    });
    server.assert_clean();
}

#[test]
fn dictate_over_the_unary_path_with_a_slow_microphone_rate() {
    let server = Server::start(json!({}));
    let mut rig = Rig::new(&server, convo::BoardCaps::HALF_DUPLEX);
    // A board whose microphone only captures at 24 kHz: resampled to 16 kHz for recognition.
    rig.board.mic_rates = vec![24_000];
    let mut cfg = config(DictationPath::Unary);
    cfg.dictation.max_duration = embassy_time::Duration::from_secs(4);
    scenario_on(&server, rig, CORE2_V13, cfg, async |c| {
        let (st, board) = (c.st, &c.rig.board);
        open_main_chat(c).await;
        script(c.server, "Запиши это");
        board.say(utterance(24_000, 300, 1200, 4000, 23));
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("the microphone", recording()).await;
        // Ends by itself after the speaker stopped.
        st.wait_for(
            "the text",
            dictation(|m| matches!(m, DictationModel::Result(t) if t == "Запиши это")),
        )
        .await;
        let rec = c.server.fake.recordings().pop().unwrap();
        assert_eq!(
            (rec.source.as_str(), rec.sample_rate, rec.mime_type.as_str()),
            ("transcribe_audio", 16_000, "audio/wav")
        );
        assert!(
            (2100..2900).contains(&rec.duration_ms),
            "{} ms",
            rec.duration_ms
        );
        // The same speech, at the recogniser's rate.
        let heard = board.heard.borrow().clone();
        let mut down = audiokit::resample::Resampler::new(24_000, 16_000).unwrap();
        let mut reference = vec![0i16; heard.len()];
        let n = down.process(&heard, &mut reference).1;
        let (similarity, _) = correlation(&bytes_to_samples(&rec.pcm), &reference[..n], 80);
        assert!(similarity > 0.98, "correlation {similarity}");
        assert!(
            c.rig
                .voice_log
                .borrow()
                .iter()
                .all(|l| l.contains("alpn=[]")),
            "plain HTTP/1.1: {:?}",
            c.rig.voice_log.borrow()
        );

        // Nobody stops and nobody stops talking: the longest duration ends it.
        script(c.server, "Очень длинная речь");
        board.say(speech_like(24_000, 8000, 29));
        st.forget();
        st.press(zone::SHEET_REDO);
        st.wait_for("the microphone", recording()).await;
        st.wait_for(
            "the text",
            dictation(|m| matches!(m, DictationModel::Result(t) if t == "Очень длинная речь")),
        )
        .await;
        let rec = c.server.fake.recordings().pop().unwrap();
        assert!(
            (3700..4300).contains(&rec.duration_ms),
            "{} ms",
            rec.duration_ms
        );
        assert_eq!(board.refusals.get(), 0);
    });
    server.assert_clean();
}

/// The production path, end to end: `TranscribeAudio` with a WAV of what the microphone
/// heard — all of it, from the first sample. Ended by the speaker's silence, by hand, and by
/// the recording buffer; then sent as a message.
#[test]
fn dictate_stop_send_and_a_full_buffer_over_the_unary_path() {
    let server = Server::start(json!({}));
    let rig = Rig::new(&server, convo::BoardCaps::HALF_DUPLEX);
    // Room for three seconds; the longest dictation would be a minute.
    rig.audio_bytes.set(3 * 32_000);
    let cfg = config(DictationPath::Unary);
    assert_eq!(
        Config::default().dictation.path,
        DictationPath::Unary,
        "the default path"
    );
    scenario_on(&server, rig, CORE2_V13, cfg, async |c| {
        let (st, board) = (c.st, &c.rig.board);
        open_main_chat(c).await;

        // Ends by itself when the speaker has finished.
        script(c.server, "Сколько времени?");
        board.say(utterance(16_000, 150, 800, 4000, 31));
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("the microphone", recording()).await;
        st.wait_for(
            "recognising by itself",
            dictation(|m| *m == DictationModel::Recognising),
        )
        .await;
        st.wait_for(
            "the text",
            dictation(|m| matches!(m, DictationModel::Result(t) if t == "Сколько времени?")),
        )
        .await;
        assert!(!board.mic_is_open());
        let first = c.server.fake.recordings().pop().expect("a recording");
        assert_eq!(
            (
                first.source.as_str(),
                first.sample_rate,
                first.mime_type.as_str()
            ),
            ("transcribe_audio", 16_000, "audio/wav")
        );
        // Everything the microphone handed out, from its first sample.
        assert_eq!(
            bytes_to_samples(&first.pcm),
            expected(&board.heard.borrow()),
            "sample-exact"
        );
        assert!(
            (1500..2200).contains(&first.duration_ms),
            "{} ms",
            first.duration_ms
        );

        // "Redo", ended by hand.
        script(c.server, "Что нового?");
        board.say(utterance(16_000, 200, 900, 5000, 33));
        board.heard.borrow_mut().clear();
        st.forget();
        st.press(zone::SHEET_REDO);
        st.wait_for("the microphone again", recording()).await;
        st.settle(1400).await;
        st.press(zone::SHEET_STOP);
        st.wait_for(
            "the second text",
            dictation(|m| matches!(m, DictationModel::Result(t) if t == "Что нового?")),
        )
        .await;
        let second = c.server.fake.recordings().pop().unwrap();
        assert_eq!(
            bytes_to_samples(&second.pcm),
            expected(&board.heard.borrow())
        );
        assert!(
            (1200..2000).contains(&second.duration_ms),
            "{} ms",
            second.duration_ms
        );

        // "Send": the text becomes a message.
        st.forget();
        st.press(zone::SHEET_SEND);
        st.wait_for("the answer", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => {
                row.kind == RowKind::Bot && row.text == "You said: Что нового?"
            }
            _ => false,
        })
        .await;
        let sent = c.server.fake.sent_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            (sent[0]["text"].as_str(), sent[0]["agent_id"].as_str()),
            (Some("Что нового?"), Some(MAIN))
        );

        // Somebody who does not stop talking: the recording buffer (three seconds) ends the
        // recording. The UI is told that recognition has begun, and what was recorded is
        // recognised — not thrown away.
        script(c.server, "Очень длинная речь без конца");
        board.say(speech_like(16_000, 9000, 35));
        board.heard.borrow_mut().clear();
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("the microphone", recording()).await;
        let began = std::time::Instant::now();
        st.wait_for(
            "recognising when the buffer is full",
            dictation(|m| *m == DictationModel::Recognising),
        )
        .await;
        let took = began.elapsed().as_millis();
        assert!((2700..3600).contains(&took), "ended after {took} ms");
        st.wait_for(
            "the text",
            dictation(
                |m| matches!(m, DictationModel::Result(t) if t == "Очень длинная речь без конца"),
            ),
        )
        .await;
        assert!(!st.saw(dictation(|m| matches!(m, DictationModel::Failed(_)))));
        assert!(!board.mic_is_open());
        let third = c.server.fake.recordings().pop().unwrap();
        assert_eq!(third.pcm.len(), 3 * 32_000, "the whole buffer");
        let heard = expected(&board.heard.borrow());
        assert_eq!(
            bytes_to_samples(&third.pcm),
            heard[..3 * 16_000],
            "its first three seconds, sample-exact"
        );
        assert_eq!(c.server.fake.recordings().len(), 3);
        // Plain HTTP/1.1 throughout: no connection asked for `h2`.
        assert!(
            c.rig
                .voice_log
                .borrow()
                .iter()
                .all(|l| l.contains("alpn=[]")),
            "{:?}",
            c.rig.voice_log.borrow()
        );
        assert_eq!(board.refusals.get(), 0);
        assert!(st.unhandled.borrow().is_empty());
    });
    server.assert_clean();
}
