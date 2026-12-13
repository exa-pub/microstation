//! Bots list, opening a chat, live replies, paging: the conversations drive the real UI,
//! against the in-process emulator.

mod common;

use common::*;
use convo::{Config, Output, ServiceEvent};
use serde_json::{json, Value};
use uimodel::{ChatUpdate, Listing, Model, Route, RowKind};

const NOW: i64 = 1_765_000_000_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

fn user(t: i64, text: &str) -> Value {
    json!({"body": {"kind": "message", "role": "user", "content": text, "isStreaming": false, "timestampMs": t}})
}

fn bot(t: i64, text: &str) -> Value {
    json!({"body": {"kind": "send-message", "timestampMs": t, "message": {"type": "text", "content": text}}})
}

/// A roster like the one the desktop was photographed with: a main bot with a history, bots
/// with unread messages, Cyrillic names.
fn roster() -> Value {
    let mut main_rows = vec![
        json!({"body": {"kind": "notice", "text": "Conversation started", "timestampMs": NOW - 3 * DAY}}),
    ];
    for i in 0..22 {
        let t = NOW - 2 * DAY + i * 3 * MIN;
        main_rows.push(user(t, &format!("Question {}", i + 1)));
        main_rows.push(bot(
            t + 20_000,
            &format!("Answer {} — with a **bold** word.", i + 1),
        ));
    }
    json!({
        "reset": true, "main_agent_id": "bot_grok_main",
        "agents": [
            {"agent_id": "bot_research", "name": "Исследователь", "title": "Finds things out", "avatar_shape": "hex", "avatar_color": "blue",
             "unread_count": 3, "last_message_preview": "Нашёл 4 источника по теме «ESP32 half-duplex audio»", "last_activity_at_ms": NOW - 12 * MIN,
             "rows": [user(NOW - 15 * MIN, "Найди, как делают half-duplex аудио на ESP32"),
                      bot(NOW - 14 * MIN, "Ищу…"),
                      bot(NOW - 12 * MIN, "Нашёл 4 источника по теме «ESP32 half-duplex audio».")]},
            {"agent_id": "bot_finance", "name": "Финансы", "title": "Budget", "avatar_shape": "gem", "avatar_color": "lemon",
             "unread_count": 12, "last_message_preview": "Счёт №2291 оплачен, остаток 48 300 ₽", "last_activity_at_ms": NOW - 9 * DAY},
            {"agent_id": "bot_grok_main", "name": "Grok", "title": "Your main bot", "role": "main", "voice_id": "ara",
             "avatar_shape": "blob", "avatar_color": "violet",
             "last_message_preview": "Answer 22 — with a bold word.", "last_activity_at_ms": NOW - 2 * DAY + 64 * MIN,
             "rows": main_rows},
            {"agent_id": "bot_home", "name": "Домовой", "title": "Smart home", "avatar_shape": "house", "avatar_color": "orange",
             "unread_count": 1, "last_message_preview": "Свет в коридоре выключен", "last_activity_at_ms": NOW - 3 * HOUR},
            {"agent_id": "bot_box", "name": "Box Worker", "title": "Runs in the box", "harness": "", "unread_count": 4,
             "last_message_preview": "not shown", "last_activity_at_ms": NOW - MIN},
            {"agent_id": "bot_devops", "name": "DevOps Buddy", "title": "CI and deploys", "avatar_shape": "cylinder", "avatar_color": "green",
             "last_message_preview": "Deploy #812 finished in 4m 12s", "last_activity_at_ms": NOW - DAY},
        ],
    })
}

fn quiet() -> Config {
    Config {
        // Pictures must not depend on the day they are taken: no time separators here
        // (`separators.rs` has them).
        separator_gap: None,
        ..Config::default()
    }
}

fn is_bots(out: &Output) -> bool {
    matches!(out, Output::Ui(Model::Bots(Listing::Items(_))))
}

fn is_open(out: &Output) -> bool {
    matches!(out, Output::Ui(Model::Chat(ChatUpdate::Open { .. })))
}

#[test]
fn bots_with_unread_open_reply_and_paging() {
    let server = Server::start(json!({}));
    server.seed(roster());
    scenario(&server, CORE2_V13, quiet(), async |c| {
        let st = c.st;
        // The home screen knows about unread messages before anybody opens a list.
        st.go(Route::Home);
        st.wait_for("the unread count", |o| {
            matches!(o, Output::Service(ServiceEvent::Unread(16)))
        })
        .await;
        st.settle(100).await;
        st.snapshot("home_unread");

        // The bots list: the main bot first, then by last activity; the box bot is left out.
        st.go(Route::Bots);
        st.wait_for("the bots list", is_bots).await;
        st.settle(150).await;
        let bots = st.bots();
        let names: Vec<&str> = bots.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Grok",
                "Исследователь",
                "Домовой",
                "DevOps Buddy",
                "Финансы"
            ]
        );
        let unread: Vec<u16> = bots.iter().map(|b| b.unread).collect();
        assert_eq!(unread, [0, 3, 1, 0, 12]);
        assert!(bots[1].preview.starts_with("Нашёл 4 источника"));
        assert_eq!(
            st.count(|o| matches!(o, Output::Ui(Model::BotAvatar { .. }))),
            5
        );
        assert_eq!(st.unread.get(), 16);
        st.snapshot("bots_list");
        // The roster's state came from the transcript watch, as in the desktop app.
        assert_eq!(c.server.calls("ListGrokBotAgentStatuses"), 0);
        assert_eq!(c.server.calls("ListGrokBotAgentSessions"), 0);
        assert!(c.server.calls("WatchGrokBotTranscripts") >= 1);

        // A bot writes while the list is on screen: its row changes, the home count too.
        st.forget();
        c.server.say("bot_devops", "Deploy #813 is rolling out");
        st.wait_for("the new preview", |o| match o {
            Output::Ui(Model::Bots(Listing::Items(items))) => items.iter().any(|b| {
                b.name == "DevOps Buddy" && b.unread == 1 && b.preview.starts_with("Deploy #813")
            }),
            _ => false,
        })
        .await;
        st.wait_for("the unread total", |o| {
            matches!(o, Output::Service(ServiceEvent::Unread(17)))
        })
        .await;
        assert!(st.saw(|o| matches!(o, Output::Service(ServiceEvent::NewMessage { .. }))));
        let order: Vec<String> = st.bots().into_iter().map(|b| b.name).collect();
        assert_eq!(
            order[..2],
            ["Grok", "Исследователь"],
            "rows do not jump under the finger"
        );

        // Open the bot with three unread messages: its main chat, read from now on.
        st.forget();
        st.press(zone::row(1));
        assert_eq!(st.route(), Route::Chat);
        st.wait_for("the chat", is_open).await;
        st.wait_for("the chat marked read", |o| {
            matches!(o, Output::Service(ServiceEvent::Unread(14)))
        })
        .await;
        assert_eq!(
            st.texts(&[RowKind::User, RowKind::Bot]),
            [
                "Найди, как делают half-duplex аудио на ESP32",
                "Ищу…",
                "Нашёл 4 источника по теме «ESP32 half-duplex audio»."
            ]
        );
        assert_eq!(c.server.calls("SetGrokBotAgentClientState"), 1);
        st.settle(150).await;
        st.snapshot("chat_open");

        // The bot answers on its own: status line, growing text, the final row.
        st.forget();
        c.server.on(|f| {
            f.say("bot_research", "", fakegrok::chats::ReplyScript {
                text: Some("Коротко: общий тактовый вывод I2S делят между микрофоном и динамиком, переключая режим. Подробности — в **трёх** статьях.".into()),
                preview_steps: Some(6),
                ..Default::default()
            })
        })
        .unwrap();
        st.wait_for("the final row", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => {
                row.kind == RowKind::Bot && row.text.ends_with("статьях.") && !row.pending
            }
            _ => false,
        })
        .await;
        st.wait_for("the preview withdrawn", |o| {
            matches!(o, Output::Ui(Model::Chat(ChatUpdate::Preview(None))))
        })
        .await;
        let previews: Vec<String> = st
            .seen
            .borrow()
            .iter()
            .filter_map(|o| match o {
                Output::Ui(Model::Chat(ChatUpdate::Preview(Some(text)))) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(previews.len() >= 3, "{previews:?}");
        assert!(
            previews
                .windows(2)
                .all(|w| w[1].starts_with(&w[0]) && w[1].len() > w[0].len()),
            "the reply grows: {previews:?}"
        );
        assert!(st.saw(|o| matches!(
            o,
            Output::Ui(Model::Chat(ChatUpdate::Activity(
                uimodel::BotActivity::Typing
            )))
        )));
        st.wait_for("the status line cleared", |o| {
            matches!(
                o,
                Output::Ui(Model::Chat(ChatUpdate::Activity(
                    uimodel::BotActivity::Idle
                )))
            )
        })
        .await;
        assert_eq!(st.texts(&[RowKind::Bot]).len(), 3);
        st.settle(150).await;
        st.snapshot("chat_reply");
        // Read as it arrived (after a moment), so the home count does not grow.
        st.wait("the reply marked read", |_| {
            c.server.calls("SetGrokBotAgentClientState") >= 2
        })
        .await;
        assert_eq!(c.convo.unread(), 14);

        // Back to the list, then the main bot: the last page of a longer history.
        st.press(zone::BACK);
        assert_eq!(st.route(), Route::Bots);
        st.forget();
        st.press(zone::row(0));
        st.wait_for("the main chat", is_open).await;
        let opened = st.seen.borrow().iter().find_map(|o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Open {
                rows,
                more_older,
                title,
                ..
            })) => Some((rows.len(), *more_older, title.clone())),
            _ => None,
        });
        assert_eq!(opened, Some((12, true, "Grok".into())));
        assert_eq!(
            st.texts(&[RowKind::Bot]).last().unwrap(),
            "Answer 22 — with a **bold** word."
        );

        // Scroll up: older pages arrive, in order and without gaps, until the history ends.
        let mut pages = 0;
        for _ in 0..60 {
            let asked = st
                .actions
                .borrow()
                .iter()
                .filter(|a| matches!(a, uimodel::Action::ChatLoadOlder { .. }))
                .count();
            if asked > pages {
                st.wait("the older page", |s| {
                    s.count(|o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Older { .. }))))
                        > pages
                })
                .await;
                pages += 1;
                if pages == 1 {
                    st.settle(100).await;
                    st.snapshot("chat_older");
                }
            }
            if st.saw(|o| {
                matches!(
                    o,
                    Output::Ui(Model::Chat(ChatUpdate::Older {
                        more_older: false,
                        ..
                    }))
                )
            }) {
                break;
            }
            st.drag((160, 80), (160, 170));
            st.pump();
        }
        assert_eq!(pages, 3, "45 rows in pages of 12");
        let rows = st.transcript();
        assert_eq!(rows.len(), uimodel::MAX_CHAT_ROWS);
        assert_eq!(rows[0].text, "Conversation started");
        assert_eq!(rows[1].text, "Question 1");
        // Every page was asked for below the oldest row on screen.
        let log = c.server.fake.log_of("ListGrokBotTranscriptEntries");
        assert!(
            log.iter()
                .any(|e| e.request.contains("before_seq: Some(34)")),
            "{:?}",
            log.iter().map(|e| e.request.clone()).collect::<Vec<_>>()
        );

        // The window holds 32 rows: the newest dropped out. Scrolling down brings them back.
        let mut newer = 0;
        for _ in 0..60 {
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
            let asked = st
                .actions
                .borrow()
                .iter()
                .filter(|a| matches!(a, uimodel::Action::ChatLoadNewer { .. }))
                .count();
            if asked > newer {
                st.wait("the newer page", |s| {
                    s.count(|o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Newer { .. }))))
                        > newer
                })
                .await;
                newer += 1;
            }
            st.drag((160, 170), (160, 80));
            st.pump();
        }
        assert!(newer >= 1);
        let rows = st.transcript();
        assert_eq!(
            rows.last().unwrap().text,
            "Answer 22 — with a **bold** word."
        );
        assert_eq!(rows.len(), uimodel::MAX_CHAT_ROWS);

        // At the live end again: a new message appears at once.
        st.forget();
        c.server.say("bot_grok_main", "One more thing.");
        st.wait_for("the live row", |o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) => row.text == "One more thing.",
            _ => false,
        })
        .await;
        assert!(
            st.unhandled.borrow().is_empty(),
            "{:?}",
            st.unhandled.borrow()
        );
    });
    server.assert_clean();
}
