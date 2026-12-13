//! Turns of an app-run call with tools, in simulated time: a response that only calls a tool
//! (no audio) and the answer that comes much later — a tool's result, or news of work handed
//! on. The deadlines stay as they are (`reply_timeout_ms`, six times that once a response has
//! begun); what they must not do is lose a late answer or invent a turn of the caller's.

use audiokit::turn::{Duplex, TurnConfig, TurnEvent, TurnManager, TurnState};

const RATE: u32 = 16_000;

fn events(t: &mut TurnManager) -> Vec<TurnEvent> {
    std::iter::from_fn(|| t.poll()).collect()
}

/// Quiet line from `from` to `to` (ms): the caller is not heard, nothing plays.
fn quiet(t: &mut TurnManager, from: u64, to: u64) {
    for now in (from..to).step_by(20) {
        t.caller(now, false);
        t.playback(now, 0, true, 0);
    }
}

/// A turn whose reply is late — none at all (10 s), or one that began without audio (60 s):
/// `NoReply`, back to listening, and the answer that comes after the deadline is still played.
/// (Regression for the probe of the call diagnosis of 2026-12-12.)
#[test]
fn an_answer_after_the_deadline_is_still_heard() {
    for duplex in [Duplex::Half, Duplex::Full] {
        for created in [false, true] {
            let mut t = TurnManager::new(TurnConfig::new(duplex, RATE));
            t.start(0);
            t.user_speech_started(2000);
            t.caller(2100, true);
            t.user_speech_stopped(2200);
            if created {
                t.reply_started(2300);
            }
            events(&mut t);
            let deadline = if created { 62_300 } else { 12_200 };
            quiet(&mut t, 2300, deadline);
            assert!(events(&mut t).is_empty(), "nothing before the deadline");
            t.playback(deadline, 0, true, 0);
            assert_eq!(
                events(&mut t),
                [TurnEvent::NoReply, TurnEvent::State(TurnState::Listening)]
            );
            t.bot_audio(deadline + 500);
            assert_eq!(t.state(), TurnState::BotSpeaking);
        }
    }
}

/// The caller asks, the voice model only calls a tool (`response.created`, no audio,
/// `response.done`): the call listens again at once — no `NoReply`, no forced end of a turn.
/// The tool's answer (a response the client asks for, or the service begins for news) comes
/// 30 s later, and 70 s later, and is played like any other.
#[test]
fn a_tool_only_response_and_its_late_answer() {
    for duplex in [Duplex::Half, Duplex::Full] {
        let mut t = TurnManager::new(TurnConfig::new(duplex, RATE));
        t.start(0);
        events(&mut t);
        t.user_speech_started(1000);
        t.caller(1000, true);
        t.caller(1500, true);
        t.user_speech_stopped(1800);
        t.reply_started(2000);
        t.bot_done(2100);
        assert_eq!(
            events(&mut t),
            [
                TurnEvent::State(TurnState::UserSpeaking),
                TurnEvent::State(TurnState::Thinking),
                TurnEvent::State(TurnState::Listening)
            ]
        );
        let mut at = 2100;
        for later in [30_000, 70_000] {
            quiet(&mut t, at, at + later);
            assert!(events(&mut t).is_empty(), "no deadline while listening");
            at += later;
            t.reply_started(at);
            t.bot_audio(at + 300);
            assert_eq!(t.state(), TurnState::BotSpeaking);
            t.bot_done(at + 400);
            // played out: listening again
            for now in (at + 400..at + 3000).step_by(20) {
                t.caller(now, false);
                t.playback(now, 0, true, 0);
            }
            assert_eq!(t.state(), TurnState::Listening);
            assert!(!events(&mut t).contains(&TurnEvent::EndTurn));
            at += 3000;
        }
    }
}
