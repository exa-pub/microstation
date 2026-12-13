//! Large accounts and long chats, and the kinds of rows a transcript can hold: time
//! separators, files, tool calls, permission cards, calls.

mod common;

use common::*;
use convo::{Config, Output, ServiceEvent};
use serde_json::{json, Value};
use uimodel::{ChatUpdate, Listing, Model, Route, RowKind};

const NOW: i64 = 1_765_000_000_000; // 2025-12-06 05:46:40 UTC
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

fn is_open(out: &Output) -> bool {
    matches!(out, Output::Ui(Model::Chat(ChatUpdate::Open { .. })))
}

#[test]
fn two_hundred_bots() {
    let server = Server::start(json!({}));
    let shapes = ["blob", "hex", "cloud", "gem"];
    let colours = ["violet", "blue", "orange", "lemon"];
    let mut agents: Vec<Value> = (0..200)
        .map(|i| {
            json!({
                "agent_id": format!("bot_{i:03}"), "name": format!("Bot {i:03}"), "title": "one of many",
                "description": "x".repeat(300),
                "avatar_shape": shapes[i % 4], "avatar_color": colours[i % 4],
                // Activity in an order that has nothing to do with the list's.
                "last_activity_at_ms": NOW - ((i as i64 * 37) % 200) * MIN,
                "unread_count": if i % 10 == 0 { 2 } else { 0 },
                "last_message_preview": format!("Preview of bot {i:03}: {}", "long ".repeat(60)),
            })
        })
        .collect();
    agents[77]["role"] = json!("main");
    server.seed(json!({"reset": true, "main_agent_id": "bot_077", "agents": agents}));
    scenario(&server, CORE2_V13, Config::default(), async |c| {
        let st = c.st;
        st.go(Route::Bots);
        st.wait_for("the bots list", |o| matches!(o, Output::Ui(Model::Bots(Listing::Items(items))) if items.len() == uimodel::MAX_LIST_ITEMS && !items[1].preview.is_empty())).await;
        st.settle(300).await;
        let bots = st.bots();
        assert_eq!(bots.len(), 64, "what the UI's list holds");
        assert_eq!(bots[0].name, "Bot 077", "the main bot first");
        // Then the 63 most recently active ones, newest first: activity is (i * 37) % 200
        // minutes ago, so the bots are those with the smallest remainders.
        let expected: Vec<String> = {
            let mut order: Vec<usize> = (0..200).filter(|i| *i != 77).collect();
            order.sort_by_key(|i| (i * 37) % 200);
            order
                .iter()
                .take(63)
                .map(|i| format!("Bot {i:03}"))
                .collect()
        };
        let shown: Vec<String> = bots[1..].iter().map(|b| b.name.clone()).collect();
        assert_eq!(shown, expected);
        assert!(
            bots.iter().all(|b| b.preview.len() <= 120),
            "previews are cut"
        );
        // Every bot's unread messages count, shown or not: 20 bots with two each.
        assert_eq!(st.unread.get(), 40);
        assert_eq!(
            st.count(|o| matches!(o, Output::Ui(Model::BotAvatar { .. }))),
            64
        );
        st.snapshot("bots_many");

        // A bot far down the account writes: it belongs on the list now.
        let quiet = (0..200usize)
            .filter(|i| *i != 77)
            .max_by_key(|i| (i * 37) % 200)
            .unwrap();
        let name = format!("Bot {quiet:03}");
        assert!(!shown.contains(&name));
        st.forget();
        c.server.say(&format!("bot_{quiet:03}"), "Remember me?");
        st.wait_for("the list with the bot that woke up", |o| match o {
            Output::Ui(Model::Bots(Listing::Items(items))) => {
                items.len() == 64
                    && items[1].name == name
                    && items[1].preview == "Remember me?"
                    && items[1].unread == 1
            }
            _ => false,
        })
        .await;
        st.wait_for("the total", |o| {
            matches!(o, Output::Service(ServiceEvent::Unread(41)))
        })
        .await;
        // The handles of bots that stayed are the same as before.
        let again = st.bots();
        for bot in &bots[..10] {
            assert_eq!(
                again.iter().find(|b| b.name == bot.name).map(|b| b.id),
                Some(bot.id)
            );
        }
        // Scrolling to the end of the list and opening the last bot works like any other.
        st.forget();
        c.convo.act(uimodel::Action::OpenBot { bot: again[63].id });
        st.wait_for("the chat", is_open).await;
    });
    server.assert_clean();
}

#[test]
fn a_chat_of_three_thousand_rows_with_very_long_ones() {
    let server = Server::start(json!({}));
    let rows: Vec<Value> = (1..=3000)
        .map(|i| {
            let t = NOW - (3000 - i) * MIN;
            if i % 2 == 1 {
                json!({"body": {"kind": "message", "role": "user", "content": format!("Question {i}"), "timestampMs": t}})
            } else if i % 500 == 0 {
                // A reply of 40 kB.
                json!({"body": {"kind": "send-message", "timestampMs": t, "message": {"type": "text", "content": format!("Answer {i}: {}", "очень длинный ответ ".repeat(1100))}}})
            } else {
                json!({"body": {"kind": "send-message", "timestampMs": t, "message": {"type": "text", "content": format!("Answer {i}")}}})
            }
        })
        .collect();
    server.seed(json!({"reset": true, "agents": [{"agent_id": "bot_long", "name": "Long", "title": "t", "role": "main", "rows": rows}]}));
    let config = Config {
        separator_gap: None,
        ..Config::default()
    };
    scenario(&server, CORE2_V13, config, async |c| {
        let st = c.st;
        // The home screen's shortcut: the main bot's chat, without the list.
        st.go(Route::Home);
        st.settle(200).await;
        st.key(uimodel::Key::B);
        st.wait_for("the chat", is_open).await;
        assert_eq!(st.route(), Route::Chat);
        let rows = st.transcript();
        assert_eq!(rows.len(), 12);
        let last = rows.last().unwrap();
        assert!(last.text.starts_with("Answer 3000: очень длинный"));
        // (whole replies are kept: one over `uimodel::MAX_ROW_BYTES`, 32 KiB, is cut there)
        assert!(
            last.text.ends_with('…')
                && last.text.len() <= uimodel::MAX_ROW_BYTES
                && last.text.len() > uimodel::MAX_ROW_BYTES - 64,
            "{} bytes",
            last.text.len()
        );
        st.settle(100).await;
        st.snapshot("chat_long_row");

        // Page far back: ten pages. The UI never holds more than its window.
        let mut before = rows[0].id;
        for page in 0..10 {
            st.forget();
            c.convo.act(uimodel::Action::ChatLoadOlder { before });
            st.wait_for("an older page", |o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Older { rows, more_older: true }) ) if rows.len() == 12)).await;
            let window = st.transcript();
            assert!(window.len() <= uimodel::MAX_CHAT_ROWS);
            before = window[0].id;
            assert_eq!(
                window[0].text,
                format!("Question {}", 3000 - 12 * (page + 2) + 1)
            );
        }
        // A reply arrives while the window is far from the end: not shown up here.
        st.forget();
        c.server.say("bot_long", "A new message at the very end");
        st.settle(400).await;
        assert!(!st
            .transcript()
            .iter()
            .any(|r| r.text.starts_with("A new message")));
        // Page forward again, to the end: every row once, in order, the new one included.
        let mut pages = 0;
        loop {
            let window = st.transcript();
            let after = window.last().unwrap().id;
            st.forget();
            c.convo.act(uimodel::Action::ChatLoadNewer { after });
            st.wait_for("a newer page", |o| {
                matches!(o, Output::Ui(Model::Chat(ChatUpdate::Newer { .. })))
            })
            .await;
            pages += 1;
            assert!(pages < 20);
            if st.saw(|o| {
                matches!(
                    o,
                    Output::Ui(Model::Chat(ChatUpdate::Newer {
                        more_newer: false,
                        ..
                    }))
                )
            }) {
                break;
            }
        }
        let window = st.transcript();
        assert_eq!(window.len(), uimodel::MAX_CHAT_ROWS);
        assert_eq!(window.last().unwrap().text, "A new message at the very end");
        let texts: Vec<&str> = window.iter().map(|r| r.text.as_str()).collect();
        assert!(
            texts[texts.len() - 3].starts_with("Question 2999"),
            "{:?}",
            &texts[texts.len() - 4..]
        );

        // A very long reply arrives live: the stream leaves its body out, the row is read
        // by itself, cut to the limit (32 KiB).
        st.forget();
        c.server
            .on(|f| {
                f.say(
                    "bot_long",
                    "",
                    fakegrok::chats::ReplyScript {
                        long_chars: Some(60_000),
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        st.wait_for("the long row", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => {
                row.kind == RowKind::Bot
                    && row.text.starts_with("All work and no play")
                    && row.text.ends_with('…')
                    && row.text.len() <= uimodel::MAX_ROW_BYTES
                    && row.text.len() > uimodel::MAX_ROW_BYTES - 64
            }
            _ => false,
        })
        .await;
        assert!(st.transcript().len() <= uimodel::MAX_CHAT_ROWS);
    });
    server.assert_clean();
}

#[test]
fn separators_files_cards_and_calls_in_a_transcript() {
    let server = Server::start(json!({}));
    let day = 24 * HOUR;
    let rows = json!([
        {"body": {"kind": "notice", "text": "Conversation started", "timestampMs": NOW - 2 * day}},
        {"body": {"kind": "message", "role": "user", "content": "Check the project on my computer", "timestampMs": NOW - day - 2 * HOUR}},
        {"body": {"kind": "tool-call", "name": "Shell", "summary": "git status --short", "status": "completed", "timestampMs": NOW - day - 2 * HOUR + 5000}},
        {"body": {"kind": "send-message", "timestampMs": NOW - day - 2 * HOUR + 9000,
                  "message": {"type": "local-tool-permission", "ask": {"requestId": "perm_1", "status": "allowed", "action": "run-command", "target": "cargo test"}}}},
        {"body": {"kind": "send-message", "timestampMs": NOW - day - 2 * HOUR + 40_000, "message": {"type": "text", "content": "Done: **3 files** changed."}}},
        {"body": {"kind": "user-attachment", "file_path": "/home/t/схема-питания.pdf", "file_name": "схема-питания.pdf", "byteSize": 482133, "timestampMs": NOW - 50 * MIN}},
        {"body": {"kind": "message", "role": "user", "content": "Вот схема питания.", "timestampMs": NOW - 50 * MIN + 2000}},
        {"body": {"kind": "send-message", "timestampMs": NOW - 47 * MIN, "message": {"type": "attachment", "url": "/box/reports/power-budget.xlsx", "file_name": "power-budget.xlsx"}}},
        {"body": {"kind": "event", "event": {"type": "something-internal"}, "timestampMs": NOW - 46 * MIN}},
        {"body": {"kind": "send-message", "timestampMs": NOW - 45 * MIN, "message": {"type": "widget", "widget": {"x": 1}}}},
        {"body": {"kind": "voice-call", "timestampMs": NOW - 10 * MIN, "call": {"callId": "call-1", "startedAtMs": NOW - 10 * MIN, "endedAtMs": NOW - 8 * MIN}}},
        {"body": {"kind": "send-message", "timestampMs": NOW - 4 * MIN, "message": {"type": "text", "content": "Примерно **310 мА·ч** в день."}}},
    ]);
    server.seed(json!({"reset": true, "agents": [{"agent_id": "bot_rich", "name": "Grok", "title": "t", "role": "main", "avatar_shape": "blob", "avatar_color": "violet", "rows": rows}]}));
    let rig = Rig::new(&server, convo::BoardCaps::HALF_DUPLEX);
    // A fixed moment in a fixed time zone (UTC+3), so that the picture does not depend on
    // the day the test runs.
    rig.wall.fixed.set(Some(NOW as u64));
    rig.wall.offset_min.set(180);
    scenario_on(&server, rig, CORE2_V13, Config::default(), async |c| {
        let st = c.st;
        st.go(Route::Bots);
        st.wait_for("the bots list", |o| {
            matches!(o, Output::Ui(Model::Bots(Listing::Items(_))))
        })
        .await;
        st.press(zone::row(0));
        st.wait_for("the chat", is_open).await;
        let rows: Vec<(RowKind, String)> = st
            .transcript()
            .into_iter()
            .map(|r| (r.kind, r.text))
            .collect();
        let expected: Vec<(RowKind, &str)> = vec![
            (RowKind::Notice, "Dec 4, 2025 8:46 AM"),
            (RowKind::Notice, "Conversation started"),
            (RowKind::Notice, "Yesterday 6:46 AM"),
            (RowKind::User, "Check the project on my computer"),
            (RowKind::Tool, "git status --short"),
            (RowKind::Notice, "Allowed: run-command: cargo test"),
            (RowKind::Bot, "Done: **3 files** changed."),
            (RowKind::Notice, "Today 7:56 AM"),
            (RowKind::UserFile, "схема-питания.pdf\nPDF"),
            (RowKind::User, "Вот схема питания."),
            (RowKind::File, "power-budget.xlsx\nXLSX"),
            (RowKind::Notice, "Today 8:36 AM"),
            (RowKind::Call, "Voice chat · 2 min"),
            (RowKind::Bot, "Примерно **310 мА·ч** в день."),
        ];
        assert_eq!(
            rows.iter()
                .map(|(k, t)| (*k, t.as_str()))
                .collect::<Vec<_>>(),
            expected
        );
        st.settle(100).await;
        st.snapshot("chat_rich");
        // A row that arrives a quarter of an hour later gets its separator; one that follows
        // at once does not.
        st.forget();
        c.rig.wall.fixed.set(Some((NOW + 20 * MIN) as u64));
        c.server.say("bot_rich", "Later.");
        st.wait_for("the late row", |o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) if row.text == "Later.")).await;
        c.server.say("bot_rich", "And at once.");
        st.wait_for("the next row", |o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) if row.text == "And at once.")).await;
        let rows = st.transcript();
        let tail: Vec<(RowKind, bool)> = rows[rows.len() - 3..]
            .iter()
            .map(|r| (r.kind, r.text.contains(" AM") || r.text.contains(" PM")))
            .collect();
        assert_eq!(
            tail,
            [
                (RowKind::Notice, true),
                (RowKind::Bot, false),
                (RowKind::Bot, false)
            ],
            "{:?}",
            &rows[rows.len() - 3..]
        );
    });
    server.assert_clean();
}
