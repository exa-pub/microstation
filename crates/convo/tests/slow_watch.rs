//! A transcript watch that takes its time, as production's does (3 to 16 s before it answers
//! at all): nothing on screen waits for it. A sent message gets its echo, the status line and
//! the reply from unary calls; the roster gets its unread marks from the status listing; the
//! reply needs no preview frames.

mod common;

use std::time::{Duration, Instant};

use common::*;
use convo::{Config, Output, ServiceEvent};
use fakegrok::chats::{LiveSpec, ReplyScript};
use serde_json::json;
use uimodel::{Action, BotActivity, ChatUpdate, Listing, Model, Route, RowKind};

const MAIN: &str = "bot_main_0001";

const ROWS: &str = "ListGrokBotTranscriptEntries";
const STATUSES: &str = "ListGrokBotAgentStatuses";

fn config() -> Config {
    Config {
        separator_gap: None,
        ..Config::default()
    }
}

fn is_open(out: &Output) -> bool {
    matches!(out, Output::Ui(Model::Chat(ChatUpdate::Open { .. })))
}

fn is_bots(out: &Output) -> bool {
    matches!(out, Output::Ui(Model::Bots(Listing::Items(_))))
}

/// A confirmed row with this text.
fn row(kind: RowKind, text: &'static str) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) if row.kind == kind && row.text == text && !row.pending)
}

fn activity(want: BotActivity) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Activity(a))) if *a == want)
}

fn reply(text: &str, delay_ms: u64) -> ReplyScript {
    ReplyScript {
        text: Some(text.into()),
        delay_ms: Some(delay_ms),
        ..Default::default()
    }
}

/// The bot is running a tool.
fn tool_state(tool: &str) -> LiveSpec {
    LiveSpec {
        agent_id: MAIN.into(),
        session_id: String::new(),
        is_running: true,
        is_composing: false,
        activity_kind: Some("tool".into()),
        activity_tool: tool.into(),
        activity_detail: String::new(),
        activity_target: String::new(),
    }
}

/// The status lines and rows of a chat, in the order the UI got them.
fn story(st: &Station<'_>) -> Vec<String> {
    st.seen
        .borrow()
        .iter()
        .filter_map(|o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Activity(a))) => Some(format!("{a:?}")),
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) if !row.pending => {
                Some(format!("{:?}: {}", row.kind, row.text))
            }
            Output::Ui(Model::Chat(ChatUpdate::Preview(p))) => {
                Some(format!("preview: {}", p.is_some()))
            }
            _ => None,
        })
        .collect()
}

/// Send → pending bubble → echo → status line → the whole reply, all before a watch that
/// answers after `delay_ms` is up; nothing twice once it is.
fn send_while_the_watch_dials(delay_ms: u64, second_message: bool) {
    let server =
        Server::start(json!({"transcript_watch_delay_ms": delay_ms, "reply_previews": false}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let st = c.st;
        // The list and the chat are unary listings: neither waits for the watch.
        let begun = Instant::now();
        st.go(Route::Bots);
        st.wait_for("the bots list", is_bots).await;
        st.press(zone::row(0));
        st.wait_for("the chat", is_open).await;
        let opened = Instant::now();
        assert!(
            begun.elapsed() < Duration::from_secs(3),
            "list and chat took {:?}",
            begun.elapsed()
        );
        let rows_before = st.transcript().len();

        let mut expect = Vec::new();
        let messages: &[(&'static str, &'static str)] = if second_message {
            &[
                ("ping one", "The whole first reply."),
                ("ping two", "The whole second reply."),
            ]
        } else {
            &[("ping one", "The whole first reply.")]
        };
        for (i, (text, answer)) in messages.iter().copied().enumerate() {
            let delay = if second_message { 1500 } else { 4000 };
            c.server.fake.script_reply(MAIN, reply(answer, delay));
            st.forget();
            let sent = Instant::now();
            assert!(c.convo.act(Action::SendText(text.into())).is_none());
            st.wait_for("the pending bubble", |o| {
                matches!(o, Output::Ui(Model::Chat(ChatUpdate::Upsert(r))) if r.pending && r.text == text)
            })
            .await;
            // The echo replaces the bubble long before the watch is there.
            st.wait_for("the echo", row(RowKind::User, text)).await;
            assert!(
                sent.elapsed() < Duration::from_millis(3500),
                "the echo took {:?}",
                sent.elapsed()
            );
            // The status line comes from the bot's polled state.
            st.wait_for("the status line", activity(BotActivity::Thinking))
                .await;
            if !second_message {
                // ... with the name of the tool the bot is using.
                c.server
                    .fake
                    .set_live_state(tool_state("SetStatus"))
                    .unwrap();
                st.wait_for(
                    "the tool on the status line",
                    activity(BotActivity::Tool("SetStatus".into())),
                )
                .await;
            }
            st.wait_for("the reply", row(RowKind::Bot, answer)).await;
            st.wait_for("the status line cleared", activity(BotActivity::Idle))
                .await;
            assert!(
                opened.elapsed() < Duration::from_millis(delay_ms),
                "message {i}: the reply was on screen {:?} after the chat opened: before the watch",
                opened.elapsed()
            );
            // Exactly once each: the bubble is replaced by its echo, the reply appended.
            assert_eq!(st.count(row(RowKind::User, text)), 1);
            assert_eq!(st.count(row(RowKind::Bot, answer)), 1);
            assert_eq!(
                st.count(|o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Remove(_))))),
                1,
                "the bubble was taken away once"
            );
            expect.push(text);
            expect.push(answer);
        }
        let texts = st.texts(&[RowKind::User, RowKind::Bot]);
        assert_eq!(texts[texts.len() - expect.len()..], expect[..], "in order");
        assert_eq!(st.transcript().len(), rows_before + expect.len());
        assert!(c.server.calls(STATUSES) >= 1, "the bot's state was polled");
        assert_eq!(c.server.fake.sent_messages().len(), messages.len());

        // The bot is idle and its reply is here: the polling is over.
        let (rows, statuses) = (c.server.calls(ROWS), c.server.calls(STATUSES));
        st.forget();
        let left = Duration::from_millis(delay_ms + 1200).saturating_sub(opened.elapsed());
        st.settle(left.as_millis() as u64).await;
        // The watch is up by now and has replayed what was polled: nothing came twice.
        assert_eq!(story(st), Vec::<String>::new(), "nothing new on screen");
        assert_eq!(
            (c.server.calls(ROWS), c.server.calls(STATUSES)),
            (rows, statuses),
            "no polling without a send"
        );
        // And it works: a message of the bot arrives through it, once.
        c.server.say(MAIN, "Through the watch");
        st.wait_for("a live row", row(RowKind::Bot, "Through the watch"))
            .await;
        st.settle(300).await;
        assert_eq!(st.count(row(RowKind::Bot, "Through the watch")), 1);
        assert_eq!(st.transcript().len(), rows_before + expect.len() + 1);
        assert_eq!(c.server.calls(ROWS), rows);
        c.server.assert_clean();
    });
}

#[test]
fn a_send_is_echoed_and_answered_while_the_watch_takes_eight_seconds() {
    send_while_the_watch_dials(8000, false);
}

#[test]
fn two_sends_are_answered_in_order_while_the_watch_takes_fifteen_seconds() {
    send_while_the_watch_dials(15_000, true);
}

#[test]
fn a_connected_watch_is_not_helped_by_polling() {
    let server = Server::start(json!({}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let st = c.st;
        st.go(Route::Bots);
        st.wait_for("the bots list", is_bots).await;
        st.press(zone::row(0));
        st.wait_for("the chat", is_open).await;
        st.settle(400).await;
        let (rows, statuses) = (c.server.calls(ROWS), c.server.calls(STATUSES));
        assert_eq!(statuses, 0);
        // A turn that is still running when the first poll would be due.
        c.server
            .fake
            .script_reply(MAIN, reply("Answered through the watch.", 1600));
        st.forget();
        assert!(c.convo.act(Action::SendText("ping".into())).is_none());
        st.wait_for("the echo", row(RowKind::User, "ping")).await;
        st.wait_for(
            "the reply",
            row(RowKind::Bot, "Answered through the watch."),
        )
        .await;
        st.wait_for("the status line cleared", activity(BotActivity::Idle))
            .await;
        st.settle(3200).await;
        assert_eq!(
            (c.server.calls(ROWS), c.server.calls(STATUSES)),
            (rows, statuses),
            "the watch delivered everything: no listing, no status request"
        );
        assert_eq!(st.count(row(RowKind::User, "ping")), 1);
        assert_eq!(
            st.count(row(RowKind::Bot, "Answered through the watch.")),
            1
        );
        c.server.assert_clean();
    });
}

const NOW: i64 = 1_765_000_000_000;
const MIN: i64 = 60_000;

/// Five bots that could be shown, with unread messages and previews.
fn roster() -> serde_json::Value {
    let bot = |id: &str, name: &str, unread: u32, preview: &str, minutes_ago: i64| {
        json!({"agent_id": id, "name": name, "unread_count": unread, "last_message_preview": preview,
               "last_activity_at_ms": NOW - minutes_ago * MIN})
    };
    json!({
        "reset": true, "main_agent_id": "bot_a",
        "agents": [
            bot("bot_a", "Main", 0, "Nothing new", 600),
            bot("bot_b", "Stale", 0, "Long ago", 5000),
            bot("bot_c", "Older", 2, "Two things to look at", 90),
            bot("bot_d", "Quiet", 0, "Done", 3000),
            bot("bot_e", "Newest", 5, "Five messages wait", 3),
        ],
    })
}

fn marks(st: &Station<'_>) -> Vec<(String, u16, String)> {
    st.bots()
        .into_iter()
        .map(|b| (b.name, b.unread, b.preview))
        .collect()
}

#[test]
fn unread_marks_and_previews_follow_the_list_without_the_watch() {
    let server = Server::start(json!({"transcript_watch_delay_ms": 10_000}));
    server.seed(roster());
    let config = Config {
        status_poll: Some(embassy_time::Duration::from_secs(60)),
        ..config()
    };
    scenario(&server, CORE2_V13, config, async |c| {
        let st = c.st;
        let begun = Instant::now();
        st.go(Route::Bots);
        st.wait_for("the bots list", is_bots).await;
        let listed = Instant::now();
        st.wait_for("the unread total", |o| {
            matches!(o, Output::Service(ServiceEvent::Unread(7)))
        })
        .await;
        st.wait("unread marks and previews", |s| {
            s.bots()
                .iter()
                .any(|b| b.name == "Newest" && b.unread == 5 && b.preview == "Five messages wait")
        })
        .await;
        assert!(
            listed.elapsed() < Duration::from_millis(1000),
            "the marks came {:?} after the list",
            listed.elapsed()
        );
        assert!(begun.elapsed() < Duration::from_millis(2000));
        st.settle(200).await;
        // In order once the statuses are known: the main bot, then by last activity.
        assert_eq!(
            marks(st),
            [
                ("Main".to_owned(), 0, "Nothing new".to_owned()),
                ("Newest".to_owned(), 5, "Five messages wait".to_owned()),
                ("Older".to_owned(), 2, "Two things to look at".to_owned()),
                ("Quiet".to_owned(), 0, "Done".to_owned()),
                ("Stale".to_owned(), 0, "Long ago".to_owned()),
            ]
        );
        assert_eq!(st.unread.get(), 7);
        assert_eq!(c.convo.unread(), 7);
        // One status request at once; the next one is a status poll period away.
        st.settle(1500).await;
        assert_eq!(c.server.calls(STATUSES), 1);
        assert_eq!(c.server.calls("ListGrokBotAgents"), 1);
        c.server.assert_clean();
    });
}

#[test]
fn a_list_that_needs_the_statuses_is_not_held_back_for_the_watch() {
    // More bots than are shown: which ones belong on screen is only known with their
    // statuses. They are asked for at once instead of waiting for the watch's snapshot.
    let server = Server::start(json!({"transcript_watch_delay_ms": 10_000}));
    server.seed(roster());
    let config = Config {
        status_poll: Some(embassy_time::Duration::from_secs(60)),
        max_bots: 3,
        ..config()
    };
    scenario(&server, CORE2_V13, config, async |c| {
        let st = c.st;
        let begun = Instant::now();
        st.go(Route::Bots);
        st.wait_for("the bots list", is_bots).await;
        assert!(
            begun.elapsed() < Duration::from_millis(1000),
            "the list took {:?}",
            begun.elapsed()
        );
        // The first list on screen is the right one, marks and previews included.
        let first = st.seen.borrow().iter().find_map(|o| match o {
            Output::Ui(Model::Bots(Listing::Items(items))) => Some(
                items
                    .iter()
                    .map(|b| (b.name.clone(), b.unread, b.preview.clone()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        });
        assert_eq!(
            first.unwrap(),
            [
                ("Main".to_owned(), 0, "Nothing new".to_owned()),
                ("Newest".to_owned(), 5, "Five messages wait".to_owned()),
                ("Older".to_owned(), 2, "Two things to look at".to_owned()),
            ]
        );
        st.wait_for("the unread total", |o| {
            matches!(o, Output::Service(ServiceEvent::Unread(7)))
        })
        .await;
        assert!(begun.elapsed() < Duration::from_millis(1200));
        st.settle(300).await;
        assert_eq!(
            st.count(is_bots),
            1,
            "the list did not change under the finger"
        );
        c.server.assert_clean();
    });
}

#[test]
fn a_reply_needs_no_preview_frames() {
    // Production sent no `reply_preview` and no streaming row: the status line follows the
    // bot's live state, then the whole row arrives.
    let server = Server::start(json!({"reply_previews": false, "reply_streaming_row": false}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let st = c.st;
        st.go(Route::Bots);
        st.wait_for("the bots list", is_bots).await;
        st.press(zone::row(0));
        st.wait_for("the chat", is_open).await;
        st.settle(300).await;
        c.server
            .fake
            .script_reply(MAIN, reply("The answer, all at once.", 1200));
        st.forget();
        assert!(c.convo.act(Action::SendText("ping".into())).is_none());
        st.wait_for("thinking", activity(BotActivity::Thinking))
            .await;
        c.server
            .fake
            .set_live_state(tool_state("SetStatus"))
            .unwrap();
        st.wait_for("the reply", row(RowKind::Bot, "The answer, all at once."))
            .await;
        st.wait_for("the status line cleared", activity(BotActivity::Idle))
            .await;
        st.settle(300).await;
        let story: Vec<String> = story(st)
            .into_iter()
            .filter(|line| !line.starts_with("User"))
            .collect();
        assert_eq!(
            story,
            [
                "Thinking",
                "Tool(\"SetStatus\")",
                "Typing",
                "Bot: The answer, all at once.",
                "Idle"
            ]
        );
        assert_eq!(st.count(row(RowKind::User, "ping")), 1);
        assert_eq!(c.server.calls(STATUSES), 0, "the watch is connected");
        c.server.assert_clean();
    });

    // A server that does send previews and a streaming row: the reply grows, as before.
    let server = Server::start(
        json!({"reply_previews": true, "reply_streaming_row": true, "reply_chunk_delay_ms": 40}),
    );
    scenario(&server, CORE2_V13, config(), async |c| {
        let st = c.st;
        st.go(Route::Bots);
        st.wait_for("the bots list", is_bots).await;
        st.press(zone::row(0));
        st.wait_for("the chat", is_open).await;
        st.settle(300).await;
        c.server.fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("One two three four five six seven eight nine ten.".into()),
                preview_steps: Some(5),
                ..Default::default()
            },
        );
        st.forget();
        assert!(c.convo.act(Action::SendText("count".into())).is_none());
        st.wait_for(
            "the reply",
            row(
                RowKind::Bot,
                "One two three four five six seven eight nine ten.",
            ),
        )
        .await;
        st.wait_for("the status line cleared", activity(BotActivity::Idle))
            .await;
        st.settle(200).await;
        let story = story(st);
        assert!(
            story.iter().filter(|l| *l == "preview: true").count() >= 3,
            "{story:?}"
        );
        assert_eq!(
            story
                .iter()
                .rev()
                .find(|l| l.starts_with("preview"))
                .unwrap(),
            "preview: false"
        );
        assert_eq!(
            st.texts(&[RowKind::Bot]).last().unwrap(),
            "One two three four five six seven eight nine ten."
        );
    });
}
