//! Nothing spins: the controllers wake up when there is something to do — a microphone
//! frame, an event of the call, a tick of the level meter — and sleep in between. A loop that
//! wakes itself (a timer whose deadline lies in the past) polls the whole of
//! `Conversations::run` hundreds of thousands of times a second and keeps a core busy.

mod common;

use std::time::Duration;

use common::*;
use convo::{Config, DictationPath, Output, ServiceEvent};
use fakegrok::voice::VoiceScript;
use serde_json::json;
use uimodel::{AudioState, CallEnd, CallModel, CallPhase, ChatUpdate, Model, Route};

fn phase(want: CallPhase) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Call(CallModel { phase, .. })) if *phase == want)
}

/// Polls of `Conversations::run` while nothing but the conversations runs for `ms` (the
/// script sleeps in one piece, so every poll is one the conversations asked for).
async fn polls_in(c: &Ctx<'_>, ms: u64) -> u64 {
    c.st.pump();
    let before = c.polls.get();
    tokio::time::sleep(Duration::from_millis(ms)).await;
    let polls = c.polls.get() - before;
    c.st.pump();
    polls
}

/// The most a second may cost: microphone frames (50), speaker blocks (50), level reports
/// (20), the realtime socket's and the watch's own traffic, with room to spare. A spinning
/// loop is three orders of magnitude above it.
const PER_SECOND: u64 = 600;

fn calm(what: &str, polls: u64, ms: u64) {
    println!("polls of Conversations::run, {what}: {polls} in {ms} ms");
    assert!(
        polls < PER_SECOND * ms / 1000,
        "{what}: {polls} polls in {ms} ms: something wakes itself"
    );
}

fn quiet_call(board: (&'static str, uimodel::ScreenDesc), greeting: bool) {
    let server = Server::start(json!({"voice_pace": 1.0}));
    let mut config = Config {
        separator_gap: None,
        ..Config::default()
    };
    config.call.greeting = greeting;
    config.dictation.path = DictationPath::Unary;
    scenario(&server, board, config, async |c| {
        let (st, rig) = (c.st, c.rig);
        st.go(Route::Bots);
        st.wait_for("the bots list", |o| {
            matches!(o, Output::Ui(Model::Bots(uimodel::Listing::Items(_))))
        })
        .await;
        st.settle(300).await;
        calm("the bots list on screen", polls_in(c, 2000).await, 2000);
        st.press(zone::row(0));
        st.wait_for("the chat", |o| {
            matches!(o, Output::Ui(Model::Chat(ChatUpdate::Open { .. })))
        })
        .await;
        st.settle(300).await;
        calm("a chat open", polls_in(c, 2000).await, 2000);

        // A dictation that records silence.
        rig.board.say(vec![0; 16_000 * 6]);
        st.forget();
        st.press(zone::CHAT_DICTATE);
        st.wait_for("recording", |o| {
            matches!(
                o,
                Output::Service(ServiceEvent::Audio(AudioState::Recording))
            )
        })
        .await;
        calm("dictating", polls_in(c, 2000).await, 2000);
        st.press(zone::SHEET_CANCEL);
        st.wait("the microphone released", |_| !rig.board.mic_is_open())
            .await;
        st.settle(300).await;

        // A call in which nobody says anything: the line is up, the microphone is open.
        c.server.fake.script_voice(VoiceScript {
            user_transcript: Some("Hello".into()),
            reply_transcript: Some("A long answer.".into()),
            reply_ms: Some(6000),
            ..Default::default()
        });
        rig.board.say(vec![0; 16_000 * 4]);
        st.forget();
        st.press(zone::CHAT_CALL);
        st.wait_for("the line", phase(CallPhase::Listening)).await;
        st.wait("the microphone", |_| rig.board.mic_is_open()).await;
        st.settle(200).await;
        if greeting {
            // The greeting wait runs (1.5 s in all): a timer in the future, not a spin.
            calm("a call waiting to greet", polls_in(c, 1000).await, 1000);
            st.wait_for("the bot greets", phase(CallPhase::Speaking))
                .await;
        } else {
            calm("a call listening", polls_in(c, 2000).await, 2000);
            // The caller speaks, the bot answers at length.
            let say = fakegrok::voice::CallCommand::Say {
                text: None,
                ms: Some(6000),
            };
            c.server.fake.call_command(None, say).unwrap();
            st.wait_for("the bot speaks", phase(CallPhase::Speaking))
                .await;
        }
        st.wait("the speaker", |_| rig.board.speaker_is_open())
            .await;
        st.settle(300).await;
        calm(
            "a call with the bot speaking",
            polls_in(c, 2000).await,
            2000,
        );
        st.press(zone::CALL_HANGUP);
        st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
            .await;
        st.settle(500).await;
        calm("after the call", polls_in(c, 1000).await, 1000);
    });
}

#[test]
fn a_quiet_half_duplex_call_does_not_spin() {
    quiet_call(CORE2_V13, false);
}

#[test]
fn a_quiet_full_duplex_call_and_the_greeting_wait_do_not_spin() {
    quiet_call(DUPLEX, false);
    quiet_call(CORE2_V13, true);
}
