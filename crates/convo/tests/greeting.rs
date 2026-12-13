//! The start and the silent end of a call: the bot greets a caller who says nothing (as the
//! desktop app does), a call that should not have been made is aborted without a trace, and
//! the voice memory is only held while a call or a dictation runs.

mod common;

use std::time::{Duration, Instant};

use common::*;
use convo::{Config, MemUse, Output, ServiceEvent};
use fakegrok::voice::VoiceScript;
use serde_json::{json, Value};
use uimodel::{CallEnd, CallModel, CallPhase, ChatUpdate, DictationModel, Model, Route, RowKind};

fn config() -> Config {
    Config {
        separator_gap: None,
        ..Config::default()
    }
}

fn phase(want: CallPhase) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Call(CallModel { phase, .. })) if *phase == want)
}

fn call_over(out: &Output) -> bool {
    matches!(out, Output::Service(ServiceEvent::CallActive(false)))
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

fn says(reply: &str, reply_ms: u32) -> VoiceScript {
    VoiceScript {
        user_transcript: Some("Hello there".into()),
        reply_transcript: Some(reply.into()),
        reply_ms: Some(reply_ms),
        ..Default::default()
    }
}

/// The `response.create` events the client sent in the newest call.
fn asked_to_speak(server: &Server) -> Vec<Value> {
    let calls = server.fake.calls();
    let call = calls.last().expect("a call was dialled");
    call.client_events
        .iter()
        .filter(|e| e["type"] == "response.create")
        .cloned()
        .collect()
}

async fn hang_up(c: &Ctx<'_>) {
    c.st.forget();
    c.st.press(zone::CALL_HANGUP);
    c.st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
        .await;
    c.st.wait_for("the call is over", call_over).await;
    c.st.settle(300).await;
}

/// The emulator's harness session grants 1500 ms to speak first.
const GRACE: Duration = Duration::from_millis(1500);

#[test]
fn the_bot_greets_a_caller_who_says_nothing() {
    let server = Server::start(json!({"voice_pace": 2.0}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;
        fake.script_voice(says("Hi! What can I do for you?", 1200));
        // Nobody says anything.
        board.say(vec![0; 16_000 * 8]);
        board.say(vec![0; 16_000 * 8]);
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        let up = Instant::now();
        st.settle(GRACE.as_millis() as u64 - 400).await;
        assert!(
            asked_to_speak(c.server).is_empty(),
            "the caller gets time to speak first"
        );
        st.wait("the greeting asked for", |_| {
            !asked_to_speak(c.server).is_empty()
        })
        .await;
        let waited = up.elapsed();
        assert!(
            waited >= GRACE - Duration::from_millis(100)
                && waited < GRACE + Duration::from_millis(700),
            "asked after {waited:?}"
        );
        // With the harness's direction as instructions; and the bot speaks.
        let asked = asked_to_speak(c.server);
        assert_eq!(asked.len(), 1);
        assert_eq!(
            asked[0]["response"]["instructions"],
            "Greet the user in one short sentence."
        );
        st.wait_for("the bot speaks", phase(CallPhase::Speaking))
            .await;
        st.wait_for("the greeting's caption", |o| {
            matches!(o, Output::Ui(Model::Caption(cap)) if cap.text == "Hi! What can I do for you?")
        })
        .await;
        st.wait("the greeting played", |_| {
            board.played.borrow().len() > 12_000
        })
        .await;
        // Once per call: the silence after the greeting does not bring another.
        st.wait_for("the caller's turn", phase(CallPhase::Listening))
            .await;
        st.settle(2 * GRACE.as_millis() as u64).await;
        assert_eq!(asked_to_speak(c.server).len(), 1);
        hang_up(c).await;
        assert_eq!(board.refusals.get(), 0);
        c.server.assert_clean();
    });
}

#[test]
fn a_caller_who_speaks_is_not_greeted() {
    let server = Server::start(json!({"voice_pace": 2.0}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;

        // The caller speaks within the grace period: the bot answers, nobody greets.
        fake.script_voice(says("Hello yourself.", 1000));
        board.say(utterance(16_000, 500, 900, 8000, 7));
        board.say(vec![0; 16_000 * 8]);
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        st.wait_for("the answer", phase(CallPhase::Speaking)).await;
        st.forget();
        st.wait_for("the caller's turn again", phase(CallPhase::Listening))
            .await;
        // Silence after a turn is not a reason to greet either.
        st.settle(2 * GRACE.as_millis() as u64).await;
        assert!(asked_to_speak(c.server).is_empty());
        assert_eq!(fake.calls().last().unwrap().turns, 1);
        hang_up(c).await;

        // The station hands over a microphone that begins with speech it recorded before the
        // line was up. As long as that has not been read, nobody greets, however long it
        // takes; then the server hears the speech.
        fake.script_voice(says("Good that you ask.", 1000));
        let mut clip = vec![0i16; 16_000 * 3];
        clip.extend(utterance(16_000, 0, 900, 8000, 9));
        board.say_with_pending(clip, 16_000 * 3);
        board.say(vec![0; 16_000 * 8]);
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        let up = Instant::now();
        st.wait_for("the answer", phase(CallPhase::Speaking)).await;
        assert!(
            up.elapsed() > Duration::from_millis(3200),
            "the bot spoke {:?} after the line came up: only after the caller",
            up.elapsed()
        );
        st.forget();
        st.wait_for("the caller's turn again", phase(CallPhase::Listening))
            .await;
        st.settle(GRACE.as_millis() as u64 + 500).await;
        assert!(
            asked_to_speak(c.server).is_empty(),
            "no greeting in between"
        );
        assert_eq!(fake.calls().last().unwrap().turns, 1);
        hang_up(c).await;

        // Greeting switched off: a silent call stays silent.
        assert_eq!(board.refusals.get(), 0);
        c.server.assert_clean();
    });

    let server = Server::start(json!({"voice_pace": 2.0}));
    let mut quiet = config();
    quiet.call.greeting = false;
    scenario(&server, CORE2_V13, quiet, async |c| {
        let st = c.st;
        open_main_chat(c).await;
        c.rig.board.say(vec![0; 16_000 * 8]);
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        st.settle(2 * GRACE.as_millis() as u64).await;
        assert!(asked_to_speak(c.server).is_empty());
        assert!(!st.saw(phase(CallPhase::Speaking)));
        hang_up(c).await;
    });
}

/// Nothing of an aborted call reaches the backend or the chat.
fn assert_no_trace(c: &Ctx<'_>, rows_before: usize) {
    let fake = &c.server.fake;
    assert!(fake.voice_records().is_empty(), "no call record");
    assert!(
        fake.voice_tool_calls().is_empty(),
        "no farewell: {:?}",
        fake.voice_tool_calls()
    );
    assert!(
        fake.calls().iter().all(|call| !call.open),
        "no socket stays open"
    );
    assert_eq!(c.st.texts(&[RowKind::Call]), Vec::<String>::new());
    assert_eq!(c.st.transcript().len(), rows_before, "no row for the call");
    assert!(
        !c.st.saw(|o| matches!(o, Output::Ui(Model::Toast(..)))),
        "no message"
    );
    assert_eq!(c.server.calls("RecordGrokBotVoiceCall"), 0);
}

#[test]
fn an_aborted_call_leaves_no_trace() {
    let server = Server::start(json!({"voice_pace": 2.0}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, board, fake) = (c.st, &c.rig.board, &c.server.fake);
        open_main_chat(c).await;
        let rows = st.transcript().len();
        // Without a call: nothing happens.
        st.forget();
        c.convo.abort_call();
        st.settle(200).await;
        assert!(st.seen.borrow().is_empty());

        // During the set-up (the mint takes its time).
        fake.add_fault_json(json!({"target": "MintSandVoiceCallSecret", "times": 1, "delay_ms": 900, "action": "pass"}))
            .unwrap();
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the call being set up", phase(CallPhase::Connecting))
            .await;
        st.wait("the set-up under way", |_| {
            c.server.calls("VoiceCallHarnessSession") == 1
        })
        .await;
        st.settle(200).await;
        c.convo.abort_call();
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
            .await;
        st.wait_for("the call is over", call_over).await;
        st.settle(1200).await;
        assert!(fake.calls().is_empty(), "nothing was dialled");
        assert_no_trace(c, rows);
        assert!(!c.pool.out.get(), "the memory is back");
        st.advance(2500);
        assert_eq!(st.route(), Route::Chat);

        // 300 ms after the line came up.
        board.say(vec![0; 16_000 * 4]);
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        st.wait("the microphone", |_| board.mic_is_open()).await;
        assert!(c.pool.out.get(), "the call holds the memory");
        st.settle(300).await;
        c.convo.abort_call();
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
            .await;
        st.wait_for("the call is over", call_over).await;
        st.wait("the devices released", |_| {
            !board.mic_is_open() && !board.speaker_is_open()
        })
        .await;
        // (Longer than the chat would wait for the service's call row.)
        st.settle(1500).await;
        assert_eq!(fake.calls().len(), 1);
        assert_eq!(fake.calls()[0].close_code, Some(1000));
        assert_no_trace(c, rows);
        st.advance(2500);
        assert_eq!(st.route(), Route::Chat);

        // The next call is an ordinary one: hung up, it is recorded and shown.
        board.say(vec![0; 16_000 * 4]);
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        st.settle(300).await;
        hang_up(c).await;
        st.wait("the call's row", |s| s.texts(&[RowKind::Call]).len() == 1)
            .await;
        assert_eq!(fake.voice_records().len(), 1);
        assert_eq!(c.server.calls("RecordGrokBotVoiceCall"), 1);
        assert_eq!(board.refusals.get(), 0);
    });
}

#[test]
fn the_voice_memory_is_held_only_while_it_is_needed() {
    let server = Server::start(json!({"voice_pace": 2.0}));
    let mut config = config();
    config.dictation.path = convo::DictationPath::Unary;
    scenario(&server, CORE2_V13, config, async |c| {
        let (st, board, pool) = (c.st, &c.rig.board, c.pool);
        open_main_chat(c).await;
        // Lists and chats need none of it.
        assert_eq!(
            (pool.takes.get(), pool.gives.get(), pool.out.get()),
            (0, 0, false)
        );

        // A dictation: taken when it starts, given back when the text is there.
        board.say(utterance(16_000, 300, 900, 4000, 11));
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("recording", |o| {
            matches!(
                o,
                Output::Service(ServiceEvent::Audio(uimodel::AudioState::Recording))
            )
        })
        .await;
        assert_eq!(
            (pool.takes.get(), pool.gives.get(), pool.out.get()),
            (1, 0, true)
        );
        st.wait_for("the text", |o| {
            matches!(o, Output::Ui(Model::Dictation(DictationModel::Result(_))))
        })
        .await;
        st.wait("the memory back", |_| !pool.out.get()).await;
        assert_eq!((pool.takes.get(), pool.gives.get()), (1, 1));
        st.press(zone::SHEET_CANCEL);
        st.settle(200).await;

        // A call: taken for its length; the record and the farewell come after it was
        // given back.
        board.say(vec![0; 16_000 * 4]);
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        assert_eq!(
            (pool.takes.get(), pool.gives.get(), pool.out.get()),
            (2, 1, true)
        );
        c.server
            .fake
            .add_fault_json(json!({"target": "RecordGrokBotVoiceCall", "times": 1, "delay_ms": 700, "action": "pass"}))
            .unwrap();
        st.press(zone::CALL_HANGUP);
        st.wait_for("the call is over", call_over).await;
        st.wait("the memory back", |_| !pool.out.get()).await;
        assert_eq!(
            c.server.fake.voice_records().len(),
            0,
            "the memory came back before the record was stored"
        );
        st.wait("the record", |_| c.server.fake.voice_records().len() == 1)
            .await;
        assert_eq!(
            (pool.takes.get(), pool.gives.get(), pool.out.get()),
            (2, 2, false)
        );

        // A call that is refused before it starts gives it back too.
        c.server
            .fake
            .inner
            .st()
            .voice
            .mint_refusals
            .push_back("rejected_429".into());
        st.settle(300).await;
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the refusal", phase(CallPhase::Ended(CallEnd::Refused)))
            .await;
        st.wait("the memory back", |_| !pool.out.get()).await;
        assert_eq!(pool.takes.get(), pool.gives.get());
        // Each time for what was about to happen (the rig's pool hands out only the buffers
        // that use reads: no recording buffer for a call, no playout and no hold buffer for
        // a dictation).
        assert_eq!(
            *pool.uses.borrow(),
            [MemUse::Dictation, MemUse::Call, MemUse::Call]
        );
    });
}
