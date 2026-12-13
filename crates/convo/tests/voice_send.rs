//! A message the user spoke to a bot ("Hey Grok, ..."): the chat opens, the message is sent,
//! and each finished message the bot writes after it is handed out to be spoken — once and in
//! order, as it comes, through the watch or, while that is still dialling, through polling —
//! until the station ends that (`end_spoken`). Meanwhile an idle bot shows as at work.

mod common;

use std::time::{Duration, Instant};

use common::*;
use convo::{Config, Output, ServiceEvent};
use fakegrok::chats::ReplyScript;
use grokclient::http::ConnRole;
use serde_json::json;
use uimodel::{
    Action, BotActivity, ChatUpdate, Listing, LoadFail, Model, Route, RowKind, ToastKind,
};

const MAIN: &str = "bot_main_0001";

fn config() -> Config {
    Config {
        separator_gap: None,
        ..Config::default()
    }
}

fn is_bots(out: &Output) -> bool {
    matches!(out, Output::Ui(Model::Bots(Listing::Items(_))))
}

fn opened(bot: u32) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Open { bot: b, session: 0, .. })) if *b == bot)
}

fn row(kind: RowKind, text: &'static str) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) if row.kind == kind && row.text == text && !row.pending)
}

fn idle(out: &Output) -> bool {
    matches!(
        out,
        Output::Ui(Model::Chat(ChatUpdate::Activity(BotActivity::Idle)))
    )
}

/// The activity the chat shows now.
fn activity(st: &Station<'_>) -> Option<BotActivity> {
    st.seen.borrow().iter().rev().find_map(|o| match o {
        Output::Ui(Model::Chat(ChatUpdate::Activity(a))) => Some(a.clone()),
        _ => None,
    })
}

/// Everything that was handed out to be spoken.
fn spoken(st: &Station<'_>) -> Vec<(u32, String)> {
    st.seen
        .borrow()
        .iter()
        .filter_map(|o| match o {
            Output::Service(ServiceEvent::SpokenReply { bot, text }) => Some((*bot, text.clone())),
            _ => None,
        })
        .collect()
}

fn position(st: &Station<'_>, check: impl Fn(&Output) -> bool) -> usize {
    st.seen
        .borrow()
        .iter()
        .position(check)
        .expect("the output was seen")
}

/// A turn with a tool call, an interim message and — after a while of "typing" — the answer.
fn turn(interim: &str, answer: &str) -> ReplyScript {
    ReplyScript {
        text: Some(answer.into()),
        delay_ms: Some(500),
        preview_steps: Some(8),
        extra_rows: vec![
            json!({"kind": "tool-call", "name": "Weather", "summary": "lookup: weather today", "status": "completed"}),
            json!({"kind": "send-message", "message": {"type": "text", "content": interim}}),
            json!({"kind": "notice", "text": "The bot looked something up"}),
        ],
        ..Default::default()
    }
}

async fn main_bot(c: &Ctx<'_>) -> u32 {
    c.st.go(Route::Bots);
    c.st.wait_for("the bots list", is_bots).await;
    c.st.bots()[0].id
}

#[test]
fn a_spoken_message_is_sent_and_its_answers_spoken_once_each() {
    let server = Server::start(json!({"reply_chunk_delay_ms": 120}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, fake) = (c.st, &c.server.fake);
        let bot = main_bot(c).await;

        // From the bots list: the chat opens as if it had been tapped, the message goes out.
        fake.script_reply(
            MAIN,
            turn(
                "Let me look that up.",
                "It is **sunny**, five degrees. Take a scarf!",
            ),
        );
        st.forget();
        c.convo.send_voice(bot, "  What is the weather like?  ");
        st.wait_for("the chat", opened(bot)).await;
        st.wait_for(
            "the message",
            row(RowKind::User, "What is the weather like?"),
        )
        .await;
        assert!(
            position(st, opened(bot))
                < position(st, |o| {
                    matches!(o, Output::Ui(Model::Chat(ChatUpdate::Upsert(r))) if r.pending)
                })
        );
        st.wait_for(
            "the interim message",
            row(RowKind::Bot, "Let me look that up."),
        )
        .await;
        // Handed out as it comes, while the bot goes on.
        st.wait("the interim message handed out", |s| !spoken(s).is_empty())
            .await;
        assert_eq!(spoken(st), [(bot, "Let me look that up.".to_owned())]);
        st.wait_for(
            "the answer",
            row(RowKind::Bot, "It is **sunny**, five degrees. Take a scarf!"),
        )
        .await;
        st.wait("the answer handed out", |s| spoken(s).len() == 2)
            .await;
        // Each message as plain text, in order.
        assert_eq!(
            spoken(st)[1],
            (bot, "It is sunny, five degrees. Take a scarf!".to_owned())
        );
        st.settle(800).await;
        assert_eq!(spoken(st).len(), 2, "once each");
        // The bot is idle, but more may come: the chat shows it at work.
        assert!(st.count(idle) == 0, "never shown idle since the message");
        assert_eq!(activity(st), Some(BotActivity::Thinking));

        // It writes again by itself: that is spoken too.
        c.server.say(MAIN, "And bring an umbrella.");
        st.wait("the next one handed out", |s| spoken(s).len() == 3)
            .await;
        assert_eq!(spoken(st)[2], (bot, "And bring an umbrella.".to_owned()));
        // The station has finished with the replies: the chat shows the bot idle, and what
        // it writes later is not handed out.
        c.convo.end_spoken();
        st.wait_for("idle", idle).await;
        c.server.say(MAIN, "One more thing.");
        st.wait_for("the late message", row(RowKind::Bot, "One more thing."))
            .await;
        st.settle(800).await;
        assert_eq!(spoken(st).len(), 3);
        let sent = fake.sent_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["text"], "What is the weather like?");
        assert_eq!(sent[0]["agent_id"], MAIN);
        assert_eq!(st.route(), Route::Chat, "the UI shows the chat");

        // Again, with the chat on screen: it is shown anew, the watch stays where it is.
        let watches = c.rig.connector.count(ConnRole::ChatWatch);
        let long: String = (1..=40)
            .map(|i| format!("Sentence number {i} of a long answer. "))
            .collect();
        fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some(long.clone()),
                delay_ms: Some(300),
                ..Default::default()
            },
        );
        st.forget();
        c.convo.send_voice(bot, "Tell me more");
        st.wait_for("the chat again", opened(bot)).await;
        st.wait("the long answer handed out", |s| !spoken(s).is_empty())
            .await;
        st.settle(500).await;
        let said = spoken(st);
        assert_eq!(said.len(), 1);
        let text = &said[0].1;
        // Cut at the end of a sentence, no ellipsis.
        assert!(
            text.len() <= 600 && text.len() > 500,
            "{} bytes",
            text.len()
        );
        assert!(
            long.starts_with(text.as_str()) && text.ends_with("of a long answer."),
            "{text:?}"
        );
        assert_eq!(fake.sent_messages().len(), 2);
        assert_eq!(c.rig.connector.count(ConnRole::ChatWatch), watches);
        assert_eq!(st.count(row(RowKind::User, "Tell me more")), 1);

        // A typed message: its reply is shown, not spoken.
        fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("A typed question, a silent answer.".into()),
                delay_ms: Some(300),
                ..Default::default()
            },
        );
        st.forget();
        assert!(c.convo.act(Action::SendText("typed".into())).is_none());
        st.wait_for(
            "the reply",
            row(RowKind::Bot, "A typed question, a silent answer."),
        )
        .await;
        st.wait_for("idle", idle).await;
        st.settle(800).await;
        assert!(spoken(st).is_empty());

        // A spoken message that is followed by a typed one before the bot has answered:
        // nothing is spoken for either.
        fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("Never shown.".into()),
                delay_ms: Some(1500),
                ..Default::default()
            },
        );
        fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("The answer to the typed one.".into()),
                delay_ms: Some(300),
                ..Default::default()
            },
        );
        st.forget();
        c.convo.send_voice(bot, "A spoken one");
        st.wait_for("the spoken message", row(RowKind::User, "A spoken one"))
            .await;
        assert!(c.convo.act(Action::SendText("never mind".into())).is_none());
        st.wait_for(
            "the reply",
            row(RowKind::Bot, "The answer to the typed one."),
        )
        .await;
        st.wait_for("idle", idle).await;
        st.settle(800).await;
        assert!(spoken(st).is_empty());

        // The chat is closed while the bot works: nothing is spoken later.
        fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("Too late.".into()),
                delay_ms: Some(700),
                ..Default::default()
            },
        );
        st.forget();
        c.convo.send_voice(bot, "Wait for it");
        st.wait_for("the message", row(RowKind::User, "Wait for it"))
            .await;
        assert!(c.convo.act(Action::CloseChat).is_none());
        st.settle(1800).await;
        assert!(spoken(st).is_empty());
        assert_eq!(fake.sent_messages().len(), 6);
        c.server.assert_clean();
    });
}

#[test]
fn the_replies_end_when_the_bot_says_nothing_more_for_a_while() {
    let server = Server::start(json!({"reply_chunk_delay_ms": 60}));
    let cfg = Config {
        spoken_reply_wait: embassy_time::Duration::from_millis(2500),
        ..config()
    };
    scenario(&server, CORE2_V13, cfg, async |c| {
        let (st, fake) = (c.st, &c.server.fake);
        let bot = main_bot(c).await;
        fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("On it.".into()),
                delay_ms: Some(300),
                ..Default::default()
            },
        );
        st.forget();
        c.convo.send_voice(bot, "Remind me later");
        st.wait("the reply handed out", |s| spoken(s).len() == 1)
            .await;
        // nothing more for the wait: the chat shows the bot idle, a later message is not
        // handed out
        st.wait_for("idle", idle).await;
        c.server.say(MAIN, "Too late now.");
        st.wait_for("the late message", row(RowKind::Bot, "Too late now."))
            .await;
        st.settle(800).await;
        assert_eq!(spoken(st), [(bot, "On it.".to_owned())]);
        c.server.assert_clean();
    });
}

#[test]
fn a_spoken_message_is_answered_while_the_watch_dials() {
    // The chat is opened for the message, so its watch is being dialled when it is sent —
    // for eight seconds, as in production on a busy afternoon.
    let server =
        Server::start(json!({"transcript_watch_delay_ms": 8000, "reply_chunk_delay_ms": 300}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, fake) = (c.st, &c.server.fake);
        let bot = main_bot(c).await;
        fake.script_reply(
            MAIN,
            turn(
                "One moment.",
                "Here is what I found: nothing to worry about.",
            ),
        );
        st.forget();
        let begun = Instant::now();
        c.convo.send_voice(bot, "Anything new?");
        st.wait_for("the chat", opened(bot)).await;
        st.wait_for("the message", row(RowKind::User, "Anything new?"))
            .await;
        st.wait("the answers handed out", |s| spoken(s).len() == 2)
            .await;
        assert!(
            begun.elapsed() < Duration::from_millis(7500),
            "spoken after {:?}: before the watch was up",
            begun.elapsed()
        );
        assert_eq!(
            spoken(st),
            [
                (bot, "One moment.".to_owned()),
                (
                    bot,
                    "Here is what I found: nothing to worry about.".to_owned()
                )
            ],
            "both messages, in order"
        );
        assert_eq!(
            st.texts(&[RowKind::Bot])
                .iter()
                .rev()
                .take(2)
                .collect::<Vec<_>>(),
            [
                "Here is what I found: nothing to worry about.",
                "One moment."
            ]
        );
        // The watch connects and replays the turn: nothing is spoken twice.
        let left = Duration::from_millis(9500).saturating_sub(begun.elapsed());
        st.settle(left.as_millis() as u64).await;
        assert_eq!(spoken(st).len(), 2);
        assert_eq!(st.count(row(RowKind::Bot, "One moment.")), 1);
        assert_eq!(fake.sent_messages().len(), 1);
        c.server.assert_clean();
    });
}

#[test]
fn a_spoken_message_that_cannot_be_sent_is_dropped_with_a_note() {
    let server = Server::start(json!({}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let (st, fake) = (c.st, &c.server.fake);
        let bot = main_bot(c).await;
        let not_sent = |o: &Output| matches!(o, Output::Ui(Model::Toast(ToastKind::Error, text)) if text == "Message not sent");

        // Offline: the chat says so, the message is not kept for later.
        c.network(false);
        st.forget();
        c.convo.send_voice(bot, "Into the void");
        st.wait_for("the chat fails", |o| {
            matches!(
                o,
                Output::Ui(Model::Chat(ChatUpdate::Failed(LoadFail::Offline)))
            )
        })
        .await;
        st.wait_for("the note", not_sent).await;
        c.network(true);
        st.wait_for("the chat after all", opened(bot)).await;
        st.settle(1500).await;
        assert!(fake.sent_messages().is_empty(), "nothing is sent late");
        assert_eq!(st.count(not_sent), 1);
        assert!(spoken(st).is_empty());

        // A bot that is not on the list.
        st.forget();
        c.convo.send_voice(4711, "Nobody home");
        st.wait_for("the note", not_sent).await;
        st.settle(300).await;
        assert!(fake.sent_messages().is_empty());

        // The bot's turn fails: a toast, nothing to speak.
        fake.script_reply(
            MAIN,
            ReplyScript {
                fail_code: Some(1),
                fail_summary: Some("Out of credits".into()),
                delay_ms: Some(300),
                ..Default::default()
            },
        );
        st.forget();
        c.convo.send_voice(bot, "This will fail");
        st.wait_for("the failure", |o| {
            matches!(o, Output::Ui(Model::Toast(ToastKind::Error, text)) if text == "Out of credits")
        })
        .await;
        st.settle(1000).await;
        assert!(spoken(st).is_empty());
        assert_eq!(fake.sent_messages().len(), 1);
    });
}
