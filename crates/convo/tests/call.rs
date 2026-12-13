//! Voice calls end to end: the call screen of the real UI, a simulated board (scripted
//! microphone, recording speaker, lease rules) and the emulator's realtime endpoint.

mod common;

use common::*;
use convo::{Config, Output, ServiceEvent};
use fakegrok::speech::beeps;
use fakegrok::voice::{CallCommand, TaskScript, VoiceScript};
use serde_json::json;
use uimodel::{
    AudioState, CallEnd, CallModel, CallPhase, ChatUpdate, Model, Route, RowKind, Speaker,
};

const MAIN: &str = "bot_main_0001";

fn config() -> Config {
    let mut config = Config {
        separator_gap: None,
        ..Config::default()
    };
    // These callers take their time before they speak (`tests/greeting.rs` has the bot's
    // greeting for a silent caller).
    config.call.greeting = false;
    config
}

fn phase(want: CallPhase) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Call(CallModel { phase, .. })) if *phase == want)
}

fn cut(o: &Output) -> bool {
    matches!(o, Output::Ui(Model::CallCut))
}

fn caption(who: Speaker, text: &'static str) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Caption(c)) if c.who == who && c.text == text)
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
    c.st.settle(150).await;
}

fn turn(user: &str, reply: &str, reply_ms: u32) -> VoiceScript {
    VoiceScript {
        user_transcript: Some(user.into()),
        reply_transcript: Some(reply.into()),
        reply_ms: Some(reply_ms),
        ..Default::default()
    }
}

/// The Core2: half-duplex. The user speaks, the bot answers with audio and captions, the
/// user speaks again and cuts the long answer short with a tap, then hangs up.
#[test]
fn half_duplex_call_with_interrupt_and_hang_up() {
    let server = Server::start(json!({"voice_pace": 2.0}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;
        assert_eq!(
            fake.inner.st().chats.watchers,
            1,
            "the chat is being watched"
        );

        fake.script_voice(turn(
            "Какая сегодня погода?",
            "Сегодня солнечно, до плюс пяти.",
            2000,
        ));
        fake.script_voice(turn(
            "Расскажи подробнее",
            "Очень длинный рассказ о погоде на всю неделю.",
            8000,
        ));
        // What the microphone hears, one clip per time it is opened.
        board.say(utterance(16_000, 1800, 900, 8000, 3));
        board.say(utterance(16_000, 600, 800, 8000, 5));
        board.say(vec![0; 16_000]);

        st.forget();
        st.press(zone::CHAT_CALL);
        assert_eq!(st.route(), Route::Call);
        st.snapshot("call_connecting");
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        assert!(st.saw(|o| matches!(o, Output::Service(ServiceEvent::CallActive(true)))));
        st.wait("the microphone", |_| board.mic_is_open()).await;
        st.wait("the transcript watch making room for the call", |_| {
            fake.inner.st().chats.watchers == 0
        })
        .await;
        st.settle(300).await;
        st.advance(2000);
        st.calm(35, 0);
        st.snapshot("call_listening");
        // Mute and unmute (before anybody has said anything).
        st.press(zone::CALL_MUTE);
        st.wait_for("muted", |o| {
            matches!(o, Output::Ui(Model::Call(CallModel { muted: true, .. })))
        })
        .await;
        st.calm(0, 0);
        st.snapshot("call_muted");
        st.forget();
        st.press(zone::CALL_MUTE);
        st.wait_for("unmuted", |o| {
            matches!(o, Output::Ui(Model::Call(CallModel { muted: false, .. })))
        })
        .await;
        st.live_levels.set(true);

        // First turn: the bot answers; the board switches from microphone to speaker.
        st.wait_for("the bot's turn", phase(CallPhase::Speaking))
            .await;
        assert!(st.saw(phase(CallPhase::Thinking)));
        st.wait_for(
            "what the user said",
            caption(Speaker::User, "Какая сегодня погода?"),
        )
        .await;
        st.wait("the speaker", |_| board.speaker_is_open()).await;
        assert!(!board.mic_is_open(), "never both on this board");
        st.wait_for(
            "the caption",
            caption(Speaker::Bot, "Сегодня солнечно, до плюс пяти."),
        )
        .await;
        st.settle(200).await;
        st.advance(1000);
        st.calm(0, 55);
        st.snapshot("call_speaking");
        st.live_levels.set(true);
        assert!(st.saw(|o| matches!(o, Output::Service(ServiceEvent::Audio(AudioState::Playing)))));

        // The answer is played out, then it is the user's turn again.
        st.forget();
        st.wait_for("the user's turn", phase(CallPhase::Listening))
            .await;
        st.wait("the microphone again", |_| board.mic_is_open())
            .await;
        assert!(!board.speaker_is_open());
        assert!(!st.saw(cut), "an answer played to its end was not cut");
        let played = board.played.borrow().clone();
        let reply = beeps(24_000, 2000);
        assert!(
            played.len() >= reply.len(),
            "{} of {} samples played",
            played.len(),
            reply.len()
        );
        let (similarity, _) = correlation(&reply[..24_000], &played, 4800);
        assert!(
            similarity > 0.9,
            "the speaker played the bot's audio: {similarity}"
        );
        assert!(c.rig.out.max_speaker_level.get() > 40);

        // Second turn: a long answer, cut short by a tap.
        st.wait_for("the second answer", phase(CallPhase::Speaking))
            .await;
        st.wait("the speaker", |_| board.speaker_is_open()).await;
        st.settle(900).await;
        st.forget();
        let before = board.played.borrow().len();
        st.press(zone::CALL_INTERRUPT);
        st.wait_for("the cut", cut).await;
        st.wait_for(
            "the microphone's turn after the tap",
            phase(CallPhase::Listening),
        )
        .await;
        st.wait("the microphone", |_| board.mic_is_open()).await;
        assert!(board.flushes.get() >= 1, "queued audio was dropped");
        let cut = board.played.borrow().len() - before;
        assert!(
            cut < 24_000,
            "playback stopped at the tap ({cut} more samples)"
        );

        // Hang up: back in the chat, which shows the call.
        st.forget();
        st.press(zone::CALL_HANGUP);
        assert_eq!(st.route(), Route::Chat);
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
            .await;
        st.wait_for("the call is over", |o| {
            matches!(o, Output::Service(ServiceEvent::CallActive(false)))
        })
        .await;
        st.wait("the devices released", |_| {
            !board.mic_is_open() && !board.speaker_is_open()
        })
        .await;
        st.wait_for("the call's row", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => {
                row.kind == RowKind::Call && row.text.starts_with("Voice chat")
            }
            _ => false,
        })
        .await;
        st.wait("the chat watched again", |_| {
            fake.inner.st().chats.watchers == 1
        })
        .await;
        st.settle(300).await;
        let calls: Vec<String> = st.texts(&[RowKind::Call]);
        assert_eq!(calls.len(), 1, "one row for the call: {calls:?}");
        // The chat is alive: a message arrives as usual.
        c.server.say(MAIN, "Хорошего дня!");
        st.wait_for("a message after the call", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => row.text == "Хорошего дня!",
            _ => false,
        })
        .await;

        // What the board did.
        assert_eq!(
            board.refusals.get(),
            0,
            "microphone and speaker were never asked for together"
        );
        assert!(board.mic_leases.get() >= 3 && board.speaker_leases.get() >= 2);
        // What the emulator saw: the desktop's app-run sequence.
        let mints = fake.voice_mints();
        assert_eq!(
            (
                mints.len(),
                mints[0]["agent_id"].as_str(),
                mints[0]["accepts_server_run"].as_bool()
            ),
            (1, Some(""), Some(false))
        );
        assert_eq!(c.server.calls("VoiceCallHarnessSession"), 1);
        let call = fake.calls().pop().unwrap();
        assert!(!call.server_run);
        assert!(call.session["instructions"]
            .as_str()
            .unwrap()
            .contains("Grok"));
        assert_eq!(
            (
                call.session["voice"].as_str(),
                call.session["tools"][0]["name"].as_str()
            ),
            (Some("ara"), Some("send_task"))
        );
        assert_eq!(call.turns, 2);
        assert!(
            call.client_events
                .iter()
                .any(|e| e["type"] == "response.cancel"),
            "the tap cancelled the reply"
        );
        assert_eq!(
            (call.close_code, call.closed_by.as_deref()),
            (Some(1000), Some("client"))
        );
        assert_eq!(call.truncations.len(), 1, "{:?}", call.truncations);
        let heard_ms = call.truncations[0]["audio_end_ms"].as_u64().unwrap();
        assert!(
            (500..2500).contains(&heard_ms),
            "truncated at {heard_ms} ms"
        );
        // The call record and the farewell.
        let records = fake.voice_records();
        assert_eq!(records.len(), 1);
        let kinds: Vec<&str> = records[0]["record"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert!(
            kinds.starts_with(&[
                "caller-speech-started",
                "caller-speech-stopped",
                "agent-speech-started",
                "agent-speech-stopped"
            ]),
            "{kinds:?}"
        );
        assert!(kinds.contains(&"caller-interrupted"));
        assert_eq!(records[0]["record"]["ending"], "hung-up");
        let farewell = fake.voice_tool_calls().pop().unwrap();
        assert_eq!(
            (farewell["ended"].as_str(), farewell["name"].as_str()),
            (Some("caller"), Some("send_task"))
        );
        assert_eq!(farewell["call_id"], records[0]["call_id"]);
        // The audio the emulator received is the microphone's (16 kHz, sent as it is).
        let received = fake
            .recordings()
            .into_iter()
            .rev()
            .find(|r| r.source == "voice_call")
            .expect("the call's audio");
        assert_eq!(received.sample_rate, 16_000);
        let first = utterance(16_000, 0, 900, 0, 3);
        let (similarity, _) = correlation(&first, &bytes_to_samples(&received.pcm), 4 * 16_000);
        assert!(
            similarity > 0.9,
            "the user's voice reached the endpoint: {similarity}"
        );
        assert!(std::fs::write(
            std::env::temp_dir().join("convo-call-uplink.wav"),
            received.wav()
        )
        .is_ok());
        assert!(st.unhandled.borrow().is_empty());
    });
    server.assert_clean();
}

/// A tap on a long answer. The service has sent all of it long before it has been played
/// (here: fifty times faster than speech), so there is nothing left to cancel and the rest
/// still has to be read: until then the call screen waits instead of saying "Listening" —
/// and what the user says after the tap is answered.
#[test]
fn a_tap_on_a_long_answer_waits_for_its_rest_and_then_hears() {
    let server = Server::start(json!({"voice_pace": 50.0, "voice_delta_ms": 1000}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;
        // (its captions come in pieces of a hundred characters and more)
        let story =
            "And then the station told another chapter of its very long story, word for word. "
                .repeat(40);
        fake.script_voice(turn("Tell me everything", &story, 30_000));
        fake.script_voice(turn("Stop, what time is it", "Half past nine.", 1000));
        board.say(utterance(16_000, 600, 900, 8000, 3));
        board.say(utterance(16_000, 400, 900, 8000, 5));
        board.say(vec![0; 16_000 * 8]);

        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        st.wait_for("the long answer", phase(CallPhase::Speaking))
            .await;
        st.wait("the speaker", |_| board.speaker_is_open()).await;
        st.settle(1200).await;
        st.forget();
        st.press(zone::CALL_INTERRUPT);
        // Not "Listening" at once: first the rest of the answer. (Here the rest is read
        // within milliseconds, both can come between two looks of the test: the order counts.)
        st.wait_for("the wait for the rest", phase(CallPhase::Thinking))
            .await;
        st.wait_for("the user's turn", phase(CallPhase::Listening))
            .await;
        let first = |p| st.seen.borrow().iter().position(phase(p));
        assert!(
            first(CallPhase::Thinking) < first(CallPhase::Listening),
            "listening too early"
        );
        // (and nothing of that rest was shown: the user has cut it off)
        assert!(
            !st.saw(|o| matches!(o, Output::Ui(Model::Caption(c)) if c.who == Speaker::Bot)),
            "captions of the answer that was cut off"
        );
        st.wait("the microphone", |_| board.mic_is_open()).await;
        // What is said now is heard and answered.
        st.forget();
        st.wait_for(
            "what the user said after the tap",
            caption(Speaker::User, "Stop, what time is it"),
        )
        .await;
        st.wait_for("the next answer", caption(Speaker::Bot, "Half past nine."))
            .await;
        st.wait_for("the user's turn again", phase(CallPhase::Listening))
            .await;
        st.press(zone::CALL_HANGUP);
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
            .await;
        let call = fake.calls().pop().unwrap();
        assert_eq!(call.turns, 2);
        // (all thirty seconds were sent; the tap came when the answer was complete)
        assert_eq!(call.truncations.len(), 1, "{:?}", call.truncations);
        assert!(st.unhandled.borrow().is_empty());
    });
    server.assert_clean();
}

/// A service that does not react to the caller at all (here: its voice detection never
/// opens): after eight seconds of speech the call ends, and says why. It does not go on
/// looking as if somebody listened.
#[test]
fn a_call_that_does_not_hear_the_caller_ends_and_says_so() {
    let server = Server::start(json!({"voice_vad_threshold": 100_000}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;
        board.say(utterance(16_000, 500, 15_000, 4000, 3));
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        let began = std::time::Instant::now();
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Lost)))
            .await;
        let after = began.elapsed().as_millis();
        assert!((7_500..12_000).contains(&after), "ended after {after} ms");
        st.wait_for("the reason", |o| {
            matches!(o, Output::Ui(Model::Toast(_, text)) if text == "The bot does not hear you")
        })
        .await;
        st.wait("the devices released", |_| {
            !board.mic_is_open() && !board.speaker_is_open()
        })
        .await;
        assert_eq!(fake.calls().pop().unwrap().turns, 0);
        assert!(st.unhandled.borrow().is_empty());
    });
    server.assert_clean();
}

/// A full-duplex board without echo cancellation (the e-paper board's class). Microphone
/// and speaker stay open together; talking over the bot stops it; a tool call goes through
/// the harness.
#[test]
fn full_duplex_call() {
    let server = Server::start(json!({"voice_pace": 2.0}));
    scenario(&server, DUPLEX, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;
        fake.script_voice(turn(
            "Расскажи сказку",
            "Жили-были дед да баба, и была у них станция.",
            8000,
        ));
        fake.script_voice(VoiceScript {
            user_transcript: Some("Хватит, полей цветы".into()),
            tool_name: Some("send_task".into()),
            tool_arguments: Some(r#"{"request":"полить цветы"}"#.into()),
            ..Default::default()
        });
        fake.script_voice(turn("", "Передал боту.", 600));
        // One long lease: a question, then — while the bot tells its tale — a loud "stop".
        let mut voice = utterance(16_000, 500, 900, 2600, 31);
        voice.extend(
            speech_like(16_000, 1200, 37)
                .into_iter()
                .map(|s| s.saturating_mul(4)),
        );
        voice.extend(std::iter::repeat_n(0, 16_000 * 20));
        board.say(voice);

        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        st.wait("both devices", |_| {
            board.mic_is_open() && board.speaker_is_open()
        })
        .await;
        st.wait_for("the bot speaks", phase(CallPhase::Speaking))
            .await;
        st.wait_for(
            "what the user said",
            caption(Speaker::User, "Расскажи сказку"),
        )
        .await;
        st.settle(300).await;
        st.calm(0, 60);
        st.live_levels.set(true);
        // The user talks over the bot: playback stops without a tap.
        st.forget();
        st.wait("the barge-in", |_| board.flushes.get() >= 1).await;
        st.wait_for("the cut", cut).await;
        st.wait_for(
            "the user's second turn",
            caption(Speaker::User, "Хватит, полей цветы"),
        )
        .await;
        // The voice model hands work on: the receipt, the relay to the bot.
        st.wait_for("the bot's report", caption(Speaker::Bot, "Передал боту."))
            .await;
        let tool = fake.voice_tool_calls();
        assert_eq!(tool[0]["input"]["request"], "полить цветы");
        assert_eq!(tool[0]["line"]["they_just_talked"], true);
        st.wait_for("listening again", phase(CallPhase::Listening))
            .await;

        // Hang up.
        st.forget();
        st.press(zone::CALL_HANGUP);
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
            .await;
        st.wait("the devices released", |_| {
            !board.mic_is_open() && !board.speaker_is_open()
        })
        .await;
        assert_eq!(st.route(), Route::Chat);
        assert_eq!(
            (board.mic_leases.get(), board.speaker_leases.get()),
            (1, 1),
            "both held for the whole call"
        );
        assert_eq!(board.refusals.get(), 0);
        let call = fake.calls().pop().unwrap();
        assert!(
            call.turns >= 2 && !call.truncations.is_empty(),
            "{:?}",
            call.truncations
        );
        assert!(
            call.client_events
                .iter()
                .any(|e| e["type"] == "response.cancel"),
            "the barge-in was the device's decision"
        );
        let output = call
            .client_events
            .iter()
            .find(|e| e["type"] == "conversation.item.create")
            .expect("the tool result");
        // `send_task` is answered at once with the session's receipt; the request goes to
        // the bot by itself.
        assert_eq!(
            output["item"]["output"],
            r#"{"receipt":"The task is under way."}"#
        );
        st.wait_for("the call's row", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => row.kind == RowKind::Call,
            _ => false,
        })
        .await;
    });
    server.assert_clean();
}

/// Things that go wrong: a refused call, a connection that drops mid-call, a hang-up while
/// dialling, the network going away.
#[test]
fn refused_dropped_and_abandoned_calls() {
    let server = Server::start(json!({"voice_pace": 2.0}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;

        // The backend refuses to mint a secret.
        fake.inner
            .st()
            .voice
            .mint_refusals
            .push_back("rejected_429".into());
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the refusal", phase(CallPhase::Ended(CallEnd::Refused)))
            .await;
        st.settle(100).await;
        st.snapshot("call_refused");
        assert!(fake.calls().is_empty(), "nothing was dialled");
        // The screen goes back to the chat by itself.
        st.advance(2500);
        assert_eq!(st.route(), Route::Chat);
        assert!(st.saw(|o| matches!(o, Output::Service(ServiceEvent::CallActive(false)))));

        // The connection is cut while the bot speaks.
        fake.script_voice(turn("Алло", "Слушаю вас внимательно и долго.", 6000));
        board.say(utterance(16_000, 400, 700, 8000, 41));
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the bot speaks", phase(CallPhase::Speaking))
            .await;
        st.wait("the speaker", |_| board.speaker_is_open()).await;
        fake.call_command(None, CallCommand::Drop).unwrap();
        st.wait_for("the loss", phase(CallPhase::Ended(CallEnd::Lost)))
            .await;
        st.wait("the devices released", |_| {
            !board.mic_is_open() && !board.speaker_is_open()
        })
        .await;
        st.advance(2500);
        assert_eq!(st.route(), Route::Chat);
        // The chat goes on: the watch is back, a message arrives.
        st.wait("the chat watched again", |_| {
            fake.inner.st().chats.watchers == 1
        })
        .await;
        c.server.say(MAIN, "Связь прервалась?");
        st.wait_for("a message after the lost call", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => row.text == "Связь прервалась?",
            _ => false,
        })
        .await;
        // No farewell after a call that was not hung up; the record says how it ended.
        let records = fake.voice_records();
        assert_eq!(records.last().unwrap()["record"]["ending"], "disconnected");
        assert!(fake.voice_tool_calls().iter().all(|t| t["ended"].is_null()));

        // Hung up before the line is there: nothing lingers.
        st.forget();
        st.press(zone::CHAT_CALL);
        st.press(zone::CALL_HANGUP);
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
            .await;
        st.wait_for("the call is over", |o| {
            matches!(o, Output::Service(ServiceEvent::CallActive(false)))
        })
        .await;
        st.settle(300).await;
        assert!(
            fake.calls().iter().all(|call| !call.open),
            "no socket stays open"
        );

        // The network goes away in the middle of a call: a clean end, not a wait for the
        // watchdog.
        board.say(utterance(16_000, 400, 700, 8000, 43));
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        c.network(false);
        st.wait_for("the loss", phase(CallPhase::Ended(CallEnd::Lost)))
            .await;
        st.wait("the devices released", |_| {
            !board.mic_is_open() && !board.speaker_is_open()
        })
        .await;
        c.network(true);
        st.advance(2500);
        assert_eq!(st.route(), Route::Chat);
        st.wait("the chat watched again", |_| {
            fake.inner.st().chats.watchers == 1
        })
        .await;
        assert_eq!(board.refusals.get(), 0);
    });
}

/// Waits up to `secs` for an output (the waits of `Station` give up after 20 s).
async fn wait_long(st: &Station<'_>, what: &str, secs: u64, check: impl Fn(&Output) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while !st.saw(&check) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        st.settle(200).await;
    }
}

/// Work handed on in a call comes back late, at the real service's pace: one answer after
/// 12 s, another after 65 s. The line stays up meanwhile (the service's pings), each answer
/// is news once, and the bot speaks it — long after the turns that asked for it.
#[test]
fn hand_offs_that_take_a_minute() {
    let server = Server::start(json!({"voice_pace": 4.0, "voice_strict_tools": true}));
    scenario(&server, DUPLEX, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;
        for (user, request, receipt) in [
            ("Найди первое", "первое", "Ищу первое."),
            ("И второе", "второе", "Ищу второе."),
        ] {
            fake.script_voice(VoiceScript {
                user_transcript: Some(user.into()),
                tool_name: Some("send_task".into()),
                tool_arguments: Some(format!(r#"{{"request":"{request}"}}"#)),
                ..Default::default()
            });
            fake.script_voice(turn("", receipt, 500));
        }
        for (ms, text) in [(12_000, "Первый ответ."), (65_000, "Второй ответ.")]
        {
            fake.script_task(TaskScript {
                outcome_ms: Some(ms),
                outcome: Some(text.into()),
                ..Default::default()
            });
        }
        let mut voice = utterance(16_000, 500, 900, 4000, 31);
        voice.extend(utterance(16_000, 0, 900, 100_000, 37));
        board.say(voice);
        st.press(zone::CHAT_CALL);
        wait_long(
            st,
            "the second receipt",
            30,
            caption(Speaker::Bot, "Ищу второе."),
        )
        .await;
        wait_long(
            st,
            "the first answer",
            30,
            caption(Speaker::Bot, "Первый ответ."),
        )
        .await;
        wait_long(
            st,
            "the second answer",
            80,
            caption(Speaker::Bot, "Второй ответ."),
        )
        .await;
        st.settle(500).await;
        let rec = fake.calls().pop().unwrap();
        assert!(rec.open, "the line stayed up");
        let asked = rec
            .client_events
            .iter()
            .filter(|e| e["type"] == "response.create")
            .count();
        assert_eq!(asked, 2, "the receipts only");
        let news: Vec<String> = fake
            .inner
            .st()
            .voice
            .async_updates
            .iter()
            .map(|u| {
                u["async_update"]["payload"][0]["message"]["content"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(news, ["Первый ответ.", "Второй ответ."]);
        st.forget();
        st.press(zone::CALL_HANGUP);
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
            .await;
    });
    server.assert_clean();
}

/// The bot ends the call and its response never ends (a lost `response.done`): the good-bye
/// is waited for 15 s at most, then the line is closed all the same.
#[test]
fn a_good_bye_that_does_not_end() {
    let server = Server::start(json!({"voice_pace": 4.0, "voice_strict_tools": true}));
    scenario(&server, DUPLEX, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;
        fake.script_voice(VoiceScript {
            user_transcript: Some("Клади трубку".into()),
            reply_transcript: Some("Пока!".into()),
            reply_ms: Some(800),
            tool_name: Some("end_the_call".into()),
            tool_arguments: Some("{}".into()),
            speak_then_call: true,
            no_done: true,
            ..Default::default()
        });
        board.say(utterance(16_000, 500, 900, 30_000, 31));
        st.press(zone::CHAT_CALL);
        st.wait("the tool call", |_| !fake.voice_tool_calls().is_empty())
            .await;
        let called = std::time::Instant::now();
        wait_long(st, "the end", 25, phase(CallPhase::Ended(CallEnd::ByBot))).await;
        let took = called.elapsed().as_millis();
        assert!((14_000..17_000).contains(&took), "hung up after {took} ms");
        let rec = fake.calls().pop().unwrap();
        assert_eq!(
            (rec.closed_by.as_deref(), rec.close_code),
            (Some("client"), Some(1000))
        );
    });
    server.assert_clean();
}
