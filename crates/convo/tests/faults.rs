//! Network trouble: a watch that drops in the middle of a reply, a slow and a failing
//! server, an access token that expires mid-chat, the network going away and coming back, a
//! revoked session.

mod common;

use common::*;
use convo::{Config, Output, ServiceEvent};
use embassy_time::Duration;
use fakegrok::chats::ReplyScript;
use serde_json::json;
use uimodel::{ChatUpdate, Listing, LoadFail, Model, Route, RowKind};

const MAIN: &str = "bot_main_0001";
const OTHER: &str = "bot_research_0002";

fn config() -> Config {
    let mut config = Config {
        separator_gap: None,
        ..Config::default()
    };
    config.watch.backoff = (Duration::from_millis(80), Duration::from_millis(400));
    config
}

fn is_open(out: &Output) -> bool {
    matches!(out, Output::Ui(Model::Chat(ChatUpdate::Open { .. })))
}

fn row(text: &'static str) -> impl Fn(&Output) -> bool {
    move |o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Upsert(row))) if row.text == text && !row.pending)
}

async fn bots(c: &Ctx<'_>) {
    c.st.go(Route::Bots);
    c.st.wait_for("the bots list", |o| {
        matches!(o, Output::Ui(Model::Bots(Listing::Items(_))))
    })
    .await;
}

#[test]
fn a_watch_that_drops_mid_reply_loses_and_repeats_nothing() {
    let server = Server::start(json!({"reply_chunk_delay_ms": 70}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let st = c.st;
        bots(c).await;
        st.press(zone::row(0));
        st.wait_for("the chat", is_open).await;
        st.forget();
        c.server.on(|f| {
            f.say(MAIN, "", ReplyScript {
                text: Some("A reply that takes its time: one, two, three, four, five, six, seven, eight, nine, ten.".into()),
                preview_steps: Some(10),
                extra_rows: vec![json!({"kind": "notice", "text": "The bot looked something up"})],
                ..Default::default()
            })
        })
        .unwrap();
        // In the middle of the growing reply the stream is cut, twice.
        st.wait("a few previews", |s| {
            s.count(|o| matches!(o, Output::Ui(Model::Chat(ChatUpdate::Preview(Some(_)))))) >= 2
        })
        .await;
        c.server.fake.drop_transcript_watch(false);
        st.settle(120).await;
        c.server.fake.drop_transcript_watch(true);
        // A message the bot wrote while nobody was connected.
        st.wait_for("the final row", row("A reply that takes its time: one, two, three, four, five, six, seven, eight, nine, ten.")).await;
        st.settle(400).await;
        let texts = st.texts(&[RowKind::Bot, RowKind::Notice]);
        assert_eq!(
            texts[texts.len() - 2..],
            ["The bot looked something up", "A reply that takes its time: one, two, three, four, five, six, seven, eight, nine, ten."],
            "each row once, in order"
        );
        assert_eq!(st.transcript().len(), 5);
        assert!(
            c.rig.connector.count(grokclient::http::ConnRole::ChatWatch) >= 3,
            "the watch was dialled again"
        );
        // The preview is gone and the status line is clear.
        let last_preview = st.seen.borrow().iter().rev().find_map(|o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Preview(p))) => Some(p.is_none()),
            _ => None,
        });
        assert_eq!(last_preview, Some(true));

        // Three messages while the stream is down for longer: they arrive once it is back.
        c.server.fake.add_fault_json(json!({"target": "WatchGrokBotTranscripts", "times": 3, "action": "connect", "code": "unavailable"})).unwrap();
        c.server.fake.drop_transcript_watch(false);
        st.forget();
        for text in ["first", "second", "third"] {
            c.server.say(MAIN, text);
            st.settle(120).await;
        }
        st.wait_for("the last of them", row("third")).await;
        let texts = st.texts(&[RowKind::Bot]);
        assert_eq!(texts[texts.len() - 3..], ["first", "second", "third"]);
        assert_eq!(st.count(row("first")), 1);
        // The status bar heard about the outage and the recovery.
        assert!(st.saw(|o| matches!(o, Output::Service(ServiceEvent::Reachable(false)))));
        st.wait_for("reachable again", |o| {
            matches!(o, Output::Service(ServiceEvent::Reachable(true)))
        })
        .await;
    });
}

#[test]
fn slow_and_failing_servers() {
    let server = Server::start(json!({}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let st = c.st;
        bots(c).await;
        // The chat takes two seconds to load; the user does not wait, goes back and opens
        // another bot. The slow answer must not end up on screen.
        c.server.fake.add_fault_json(json!({"target": "ListGrokBotTranscriptEntries", "times": 1, "delay_ms": 2000, "action": "pass"})).unwrap();
        st.forget();
        st.press(zone::row(0));
        st.settle(300).await;
        assert!(!st.saw(is_open), "still loading");
        st.snapshot("chat_loading");
        st.press(zone::BACK);
        assert_eq!(st.route(), Route::Bots);
        st.press(zone::row(1));
        st.wait_for("the second bot's chat", is_open).await;
        let title = st.seen.borrow().iter().find_map(|o| match o {
            Output::Ui(Model::Chat(ChatUpdate::Open { title, .. })) => Some(title.clone()),
            _ => None,
        });
        assert_eq!(title.as_deref(), Some("Research Helper"));
        st.settle(2200).await;
        assert_eq!(st.count(is_open), 1, "the abandoned load was dropped");
        assert!(st.transcript().is_empty(), "an empty chat");
        st.snapshot("chat_empty");

        // The server answers with an error: the screen says so, and the chat opens by itself
        // once the server is back.
        st.press(zone::BACK);
        c.server.fake.add_fault_json(json!({"target": "ListGrokBotTranscriptEntries", "times": 1, "action": "connect", "code": "internal"})).unwrap();
        st.forget();
        st.press(zone::row(0));
        st.wait_for("the failure", |o| {
            matches!(
                o,
                Output::Ui(Model::Chat(ChatUpdate::Failed(LoadFail::Server)))
            )
        })
        .await;
        st.settle(100).await;
        st.snapshot("chat_failed");
        st.wait_for("the chat after the retry", is_open).await;
        assert_eq!(st.transcript().len(), 3);

        // A message that the server first refuses to take (a load balancer's 502): sent
        // again with the same id, delivered once.
        c.server.fake.add_fault_json(json!({"target": "SendGrokBotUserMessage", "times": 1, "action": "http", "status": 502})).unwrap();
        st.forget();
        st.event(uimodel::Event::Model(Model::Dictation(
            uimodel::DictationModel::Result("Доставь это".into()),
        )));
        st.press(zone::SHEET_SEND);
        st.wait_for("the answer", row("You said: Доставь это"))
            .await;
        assert_eq!(c.server.fake.sent_messages().len(), 1);
        assert_eq!(c.server.calls("SendGrokBotUserMessage"), 2);
        let users = st.texts(&[RowKind::User]);
        assert_eq!(users.iter().filter(|t| *t == "Доставь это").count(), 1);

        // The bot refuses a message: the bubble goes away, the reason is shown.
        c.server.fake.script_reply(
            MAIN,
            ReplyScript {
                refuse_code: Some("busy".into()),
                refuse_message: Some("The bot is updating, try again in a minute.".into()),
                ..Default::default()
            },
        );
        st.forget();
        st.event(uimodel::Event::Model(Model::Dictation(
            uimodel::DictationModel::Result("А это не примут".into()),
        )));
        st.press(zone::SHEET_SEND);
        st.wait_for("the reason", |o| matches!(o, Output::Ui(Model::Toast(uimodel::ToastKind::Error, text)) if text.starts_with("The bot is updating"))).await;
        assert!(st
            .texts(&[RowKind::User])
            .iter()
            .all(|t| t != "А это не примут"));
        st.settle(100).await;
        st.snapshot("send_refused");
    });
}

#[test]
fn token_expiry_offline_and_a_revoked_session() {
    let server = Server::start(json!({}));
    scenario(&server, CORE2_V13, config(), async |c| {
        let st = c.st;
        bots(c).await;
        st.press(zone::row(0));
        st.wait_for("the chat", is_open).await;
        st.settle(200).await;

        // The access token stops being accepted in the middle of the chat: the next request
        // and the next dial of the watch refresh it; the user notices nothing.
        let refreshes = c.server.calls("/oauth/token");
        c.server.fake.expire_access_tokens();
        c.server.fake.drop_transcript_watch(false);
        st.forget();
        st.event(uimodel::Event::Model(Model::Dictation(
            uimodel::DictationModel::Result("Ты ещё тут?".into()),
        )));
        st.press(zone::SHEET_SEND);
        st.wait_for("the answer", row("You said: Ты ещё тут?"))
            .await;
        assert!(
            c.server.calls("/oauth/token") > refreshes,
            "the token was refreshed"
        );
        assert_eq!(c.server.fake.sent_messages().len(), 1);
        assert!(!st.saw(|o| matches!(o, Output::Service(ServiceEvent::NeedsLogin))));
        assert!(!st.saw(|o| matches!(o, Output::Ui(Model::Toast(..)))));

        // The network goes away. Messages keep arriving on the server.
        c.network(false);
        st.wait_for("unreachable", |o| {
            matches!(o, Output::Service(ServiceEvent::Reachable(false)))
        })
        .await;
        c.server.say(MAIN, "Пока тебя не было, раз");
        st.settle(150).await;
        c.server.say(MAIN, "Пока тебя не было, два");
        st.settle(300).await;
        assert!(!st.saw(row("Пока тебя не было, раз")));
        // A message sent now fails after its retries, and says so.
        st.forget();
        st.event(uimodel::Event::Model(Model::Dictation(
            uimodel::DictationModel::Result("В пустоту".into()),
        )));
        st.press(zone::SHEET_SEND);
        st.wait_for("the failure", |o| matches!(o, Output::Ui(Model::Toast(uimodel::ToastKind::Error, text)) if text == "Message not sent")).await;
        assert!(st.texts(&[RowKind::User]).iter().all(|t| t != "В пустоту"));
        // Leaving and coming back while offline: the list from memory, the chat says why not.
        st.press(zone::BACK);
        st.forget();
        st.key(uimodel::Key::B);
        st.wait_for(
            "the remembered list",
            |o| matches!(o, Output::Ui(Model::Bots(Listing::Items(items))) if items.len() == 2),
        )
        .await;
        st.press(zone::row(0));
        st.wait_for("offline", |o| {
            matches!(
                o,
                Output::Ui(Model::Chat(ChatUpdate::Failed(LoadFail::Offline)))
            )
        })
        .await;
        st.settle(100).await;
        st.snapshot("chat_offline");

        // Back online: the chat opens by itself, with what was missed, each row once.
        st.forget();
        c.network(true);
        st.wait_for("the chat", is_open).await;
        st.wait_for("reachable", |o| {
            matches!(o, Output::Service(ServiceEvent::Reachable(true)))
        })
        .await;
        let texts = st.texts(&[RowKind::Bot]);
        assert_eq!(
            texts[texts.len() - 2..],
            ["Пока тебя не было, раз", "Пока тебя не было, два"]
        );
        c.server.say(MAIN, "С возвращением");
        st.wait_for("live again", row("С возвращением")).await;
        assert_eq!(
            st.texts(&[RowKind::Bot])
                .iter()
                .filter(|t| t.starts_with("Пока тебя не было"))
                .count(),
            2
        );

        // The session is revoked (signed out elsewhere): the station is told to show the
        // sign-in screen.
        c.server.fake.revoke_sessions();
        c.server.fake.expire_access_tokens();
        c.server.fake.drop_transcript_watch(false);
        st.wait_for("the lost session", |o| {
            matches!(o, Output::Service(ServiceEvent::NeedsLogin))
        })
        .await;
        // After the station's reset nothing of the old account is left.
        c.convo.reset();
        st.settle(200).await;
        assert_eq!(c.convo.unread(), 0);
    });
    let _ = OTHER;
}
