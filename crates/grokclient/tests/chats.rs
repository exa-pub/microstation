//! Chats and skills against the in-process emulator.

mod common;

use common::{Rig, T};
use fakegrok::chats::ReplyScript;
use fakegrok::skills::SkillsMode;
use grokclient::chats::{
    Activity, AgentUpdate, ChatRef, ChatUpdate, ChatWindow, Chats, ListLimits, SendOutcome,
    TranscriptWatch, WatchConfig,
};
use grokclient::fetch::FetchOpts;
use grokclient::skills::{learn_skill_message, rich_text_doc, Ensured, Refusal, Skills};
use grokclient::transcript::{RowBody, RowKind, RowLimits};
use grokclient::{Code, Error};
use serde_json::json;
use std::time::Duration;

const MAIN: &str = "bot_main_0001";

type Watch<'s, 'a> = TranscriptWatch<'s, 'a, common::TokioConnector, common::MemStore>;

/// Pumps the watch into the window until `done` holds; returns every update seen.
async fn pump(
    watch: &mut Watch<'_, '_>,
    window: &mut ChatWindow,
    mut done: impl FnMut(&ChatWindow) -> bool,
) -> Vec<ChatUpdate> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + T;
    while !done(window) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out; window: {window:#?}\nupdates: {seen:#?}"
        );
        let mut batch = Vec::new();
        tokio::time::timeout(T, watch.next(|u| batch.push(u)))
            .await
            .expect("a frame arrives")
            .expect("the session is alive");
        for update in batch {
            window.apply(update.clone());
            seen.push(update);
        }
    }
    seen
}

/// Runs the watch until it reports an error.
async fn give_up(watch: &mut Watch<'_, '_>) -> Error {
    tokio::time::timeout(T, async {
        loop {
            if let Err(e) = watch.next(|_| {}).await {
                break e;
            }
        }
    })
    .await
    .expect("the watch gives up")
}

fn fast_watch() -> WatchConfig {
    WatchConfig {
        backoff: (
            embassy_time::Duration::from_millis(30),
            embassy_time::Duration::from_millis(200),
        ),
        ..WatchConfig::default()
    }
}

#[tokio::test]
async fn bots_statuses_sessions_and_pages() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    let chats = Chats::new(&session);

    let bots = chats.list_bots(&ListLimits::default()).await.unwrap();
    assert_eq!(bots.len(), 3);
    let main = &bots[0];
    assert_eq!(
        (
            main.agent_id.as_str(),
            main.name.as_str(),
            main.title.as_str(),
            main.harness.as_str(),
            main.kind
        ),
        (MAIN, "Grok", "Your main bot", "temporal", 1)
    );
    assert!(main.is_server_run());
    assert_eq!(
        (
            main.avatar_shape.as_str(),
            main.avatar_color.as_str(),
            main.avatar_url.as_deref()
        ),
        ("hex", "blue", None)
    );
    assert_eq!(
        (
            main.voice_id.as_deref(),
            main.voice_speed,
            main.voice_language.as_deref()
        ),
        (Some("ara"), Some(1.0), Some("auto"))
    );
    assert_eq!(main.subtitle, "Your main bot");
    assert!(!bots[2].is_server_run());
    // Limits: fewer entries, shorter texts.
    let few = chats
        .list_bots(&ListLimits {
            max_items: 2,
            max_text: 10,
        })
        .await
        .unwrap();
    assert_eq!(few.len(), 2);
    assert_eq!(few[0].description, "Grok: a fi");
    // One by one, without the whole list.
    let mut names = Vec::new();
    let handed = chats
        .for_each_bot(&ListLimits::default(), |bot| names.push(bot.name))
        .await
        .unwrap();
    assert_eq!((handed, names.len(), names[0].as_str()), (3, 3, "Grok"));

    let statuses = chats
        .list_statuses(&[MAIN], &ListLimits::default())
        .await
        .unwrap();
    assert_eq!(statuses.len(), 1);
    assert_eq!(
        (
            statuses[0].agent_id.as_str(),
            statuses[0].is_running,
            statuses[0].unread_count
        ),
        (MAIN, false, 0)
    );
    assert_eq!(
        statuses[0].last_message_preview,
        "I can chat, run things on your computer and talk to you."
    );
    assert_eq!(
        chats
            .list_statuses(&[], &ListLimits::default())
            .await
            .unwrap()
            .len(),
        3
    );

    let sessions = chats.list_sessions(MAIN).await.unwrap();
    assert_eq!(
        sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        ["", "sess_dm_0001"]
    );
    let err = chats.list_sessions("no-such-bot").await.unwrap_err();
    assert!(err.is_code(Code::NotFound));

    // "The last N rows before cursor X", oldest first.
    let chat = ChatRef::main(MAIN);
    let newest = chats
        .list_rows(&chat, None, 2, &RowLimits::default())
        .await
        .unwrap();
    assert_eq!(newest.rows.len(), 2);
    assert_eq!(
        (newest.rows[0].kind, newest.rows[0].text.as_str()),
        (RowKind::User, "What can you do?")
    );
    assert_eq!(newest.rows[1].kind, RowKind::Bot);
    assert!(newest.rows[1].text.ends_with("**Try me.**"));
    assert_eq!(newest.generation, 1);
    assert!(newest.max_updated_seq() >= 3);
    let before = newest.next_before_seq.expect("an older page exists");
    let older = chats
        .list_rows(&chat, Some(before), 2, &RowLimits::default())
        .await
        .unwrap();
    assert_eq!(older.rows.len(), 1);
    assert_eq!(
        (
            older.rows[0].kind,
            older.rows[0].text.as_str(),
            older.next_before_seq
        ),
        (RowKind::Notice, "Conversation started", None)
    );
    // A small text cap.
    let cut = chats
        .list_rows(&chat, None, 1, &RowLimits { max_text: 12 })
        .await
        .unwrap();
    assert_eq!(
        (cut.rows[0].text.as_str(), cut.rows[0].truncated),
        ("I can chat, ", true)
    );
    let row = chats
        .fetch_row(&chat, newest.rows[0].seq, &RowLimits::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.text, "What can you do?");
    assert_eq!(
        chats
            .fetch_row(&chat, 999, &RowLimits::default())
            .await
            .unwrap(),
        None
    );

    // The window keeps the newest rows and knows where the older ones start.
    let mut window = ChatWindow::new(2);
    window.load(
        chats
            .list_rows(&chat, None, 10, &RowLimits::default())
            .await
            .unwrap(),
    );
    assert_eq!(window.rows().count(), 2);
    let older = chats
        .list_rows(&chat, window.older_cursor(), 2, &RowLimits::default())
        .await
        .unwrap();
    assert_eq!(older.rows.len(), 1);
    rig.assert_clean();
}

#[tokio::test]
async fn send_and_watch_a_streamed_reply() {
    let rig = Rig::start(json!({"reply_delay_ms": 40, "reply_chunk_delay_ms": 15})).await;
    let mut cfg = rig.config();
    cfg.timezone = Some("Europe/Berlin".into());
    let session = rig.session_with(cfg);
    rig.login(&session).await;
    let chats = Chats::new(&session);
    let chat = ChatRef::main(MAIN);
    let page = chats
        .list_rows(&chat, None, 5, &RowLimits::default())
        .await
        .unwrap();
    let mut window = ChatWindow::new(5);
    window.load(page.clone());
    let mut watch = chats.watch(chat.clone(), Some(&page), fast_watch());
    pump(&mut watch, &mut window, |w| w.connected).await;
    assert_eq!(
        window.rows().count(),
        3,
        "nothing is replayed after the page"
    );

    rig.fake.script_reply(
        MAIN,
        ReplyScript {
            text: Some(
                "Here is a **long** answer that arrives in several pieces, word by word.".into(),
            ),
            preview_steps: Some(5),
            ..Default::default()
        },
    );
    let SendOutcome::Accepted {
        message_id,
        duplicate,
    } = chats.send(&chat, "Tell me something").await.unwrap()
    else {
        panic!("refused")
    };
    assert!(!duplicate);
    let seen = pump(&mut watch, &mut window, |w| {
        w.rows()
            .last()
            .is_some_and(|r| r.kind == RowKind::Bot && r.text.ends_with("word by word."))
            && !w.bot_running
    })
    .await;

    // The user's own message came back as a row, tied to the send by its nonce.
    let mine = window
        .rows()
        .find(|r| r.kind == RowKind::User && r.text == "Tell me something")
        .expect("echo row");
    assert_eq!(mine.client_nonce, message_id);
    // The bot was seen working, and the reply grew through previews before the final row.
    assert!(
        seen.contains(&ChatUpdate::BotState {
            running: true,
            composing: false
        }) || seen.contains(&ChatUpdate::BotState {
            running: true,
            composing: true
        })
    );
    let previews: Vec<&str> = seen
        .iter()
        .filter_map(|u| match u {
            ChatUpdate::Preview {
                text,
                withdrawn: false,
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(previews.len() >= 3, "{previews:?}");
    assert!(
        previews
            .windows(2)
            .all(|w| w[1].starts_with(w[0]) && w[1].len() > w[0].len()),
        "previews grow: {previews:?}"
    );
    assert_eq!(window.preview, None, "the final row replaced the preview");
    assert_eq!(window.rows().count(), 5);
    assert!(watch.cursor() > page.max_updated_seq());

    // What the server received.
    let sent = rig.fake.sent_messages();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (
            sent[0]["text"].as_str(),
            sent[0]["machine_id"].as_str(),
            sent[0]["timezone"].as_str()
        ),
        (Some("Tell me something"), None, None),
        "no x-cursor-timezone on a send, although the zone is configured (as the desktop)"
    );
    // As the desktop: the surface is set, `initiator` and `send_source` are not, and the text
    // travels as a rich-text document too.
    assert_eq!(
        (
            &sent[0]["source"],
            &sent[0]["initiator"],
            &sent[0]["send_source"]
        ),
        (&json!(1), &json!(0), &json!(0))
    );
    assert_eq!(
        sent[0]["rich_text"].as_str(),
        Some(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Tell me something"}]}]}"#
        )
    );
    // A retry with the same id is a duplicate, not a second message.
    let again = chats
        .resend(&chat, "Tell me something", &message_id, None)
        .await
        .unwrap();
    assert_eq!(
        again,
        SendOutcome::Accepted {
            message_id: message_id.clone(),
            duplicate: true
        }
    );
    assert_eq!(
        chats.send_status(&chat, &message_id).await.unwrap().status,
        2
    );

    // The stream is cut: the watch reconnects from its cursor and misses nothing.
    rig.fake.drop_transcript_watch(false);
    rig.fake
        .say(
            MAIN,
            "",
            ReplyScript {
                text: Some("While you were away.".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let seen = pump(&mut watch, &mut window, |w| {
        w.rows()
            .last()
            .is_some_and(|r| r.text == "While you were away.")
    })
    .await;
    assert!(seen
        .iter()
        .any(|u| matches!(u, ChatUpdate::Reconnecting { .. })));
    assert!(seen.contains(&ChatUpdate::Connected));
    let texts: Vec<&str> = window.rows().map(|r| r.text.as_str()).collect();
    assert_eq!(
        texts
            .iter()
            .filter(|t| **t == "While you were away.")
            .count(),
        1
    );
    assert_eq!(window.len(), 5, "the window stays bounded");

    // A failed turn and a refused send.
    rig.fake.script_reply(
        MAIN,
        ReplyScript {
            fail_code: Some(3),
            fail_summary: Some("Usage limit reached".into()),
            ..Default::default()
        },
    );
    chats.send(&chat, "one more").await.unwrap();
    let seen = pump(&mut watch, &mut window, |w| {
        !w.bot_running && w.rows().any(|r| r.text == "one more")
    })
    .await;
    let _ = seen;
    let mut failed = None;
    let deadline = tokio::time::Instant::now() + T;
    while failed.is_none() && tokio::time::Instant::now() < deadline {
        watch
            .next(|u| {
                if let ChatUpdate::TurnFailed { code, summary } = u {
                    failed = Some((code, summary));
                }
            })
            .await
            .unwrap();
    }
    assert_eq!(failed, Some((3, "Usage limit reached".into())));
    rig.fake.script_reply(
        MAIN,
        ReplyScript {
            refuse_code: Some("usage_limit".into()),
            refuse_message: Some("Not now.".into()),
            ..Default::default()
        },
    );
    assert!(
        matches!(chats.send(&chat, "refused?").await.unwrap(), SendOutcome::Refused { message, .. } if message == "Not now.")
    );

    // A new conversation clears the window.
    chats.start_fresh(&chat).await.unwrap();
    pump(&mut watch, &mut window, |w| {
        w.is_empty() && w.generation == 2
    })
    .await;
    chats.mark_read(MAIN).await.unwrap();
    assert!(!chats.interrupt(&chat).await.unwrap());
    rig.assert_clean();
}

#[tokio::test]
async fn streaming_rows_long_replies_and_stale_cursors() {
    let rig = Rig::start(json!({"reply_delay_ms": 20, "reply_chunk_delay_ms": 5, "reply_streaming_row": true, "reply_previews": false})).await;
    let session = rig.signed_in().await;
    let chats = Chats::new(&session);
    let chat = ChatRef::main("bot_research_0002");
    let mut window = ChatWindow::new(4);
    // No page: the chat is replayed from the start.
    let mut config = fast_watch();
    config.inline_body_max_bytes = 2000;
    config.rows = RowLimits { max_text: 300 };
    let mut watch = chats.watch(chat.clone(), None, config);
    pump(&mut watch, &mut window, |w| w.connected).await;

    // The reply row appears first as an empty streaming placeholder (hidden), then with text.
    rig.fake.script_reply(
        "bot_research_0002",
        ReplyScript {
            text: Some("Short answer.".into()),
            ..Default::default()
        },
    );
    chats.send(&chat, "q1").await.unwrap();
    let seen = pump(&mut watch, &mut window, |w| {
        w.rows().any(|r| r.text == "Short answer." && !r.streaming)
    })
    .await;
    assert!(
        seen.iter()
            .any(|u| matches!(u, ChatUpdate::Row(r) if r.is_empty_placeholder())),
        "the placeholder row was delivered"
    );
    assert_eq!(window.rows().count(), 2);

    // A reply larger than the inline limit arrives without its body; it is fetched on demand,
    // stream-parsed, and cut to the text cap.
    rig.fake.script_reply(
        "bot_research_0002",
        ReplyScript {
            long_chars: Some(60_000),
            ..Default::default()
        },
    );
    chats.send(&chat, "q2").await.unwrap();
    pump(&mut watch, &mut window, |w| {
        w.rows().any(|r| r.body == RowBody::Omitted)
    })
    .await;
    let omitted = window
        .rows()
        .find(|r| r.body == RowBody::Omitted)
        .unwrap()
        .clone();
    assert_eq!(
        (omitted.kind, omitted.text.as_str()),
        (RowKind::Bot, "[long message]")
    );
    let full = chats
        .fetch_row(&chat, omitted.seq, &RowLimits { max_text: 300 })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (full.kind, full.text.len(), full.truncated, full.body),
        (RowKind::Bot, 300, true, RowBody::Inline)
    );

    // A cursor from the future (another conversation's) is refused: reload and resync.
    drop(watch);
    let mut stale = chats
        .list_rows(&chat, None, 4, &RowLimits::default())
        .await
        .unwrap();
    stale.rows.last_mut().unwrap().updated_seq += 1000;
    let mut watch = chats.watch(chat.clone(), Some(&stale), fast_watch());
    let mut window = ChatWindow::new(4);
    pump(&mut watch, &mut window, |w| w.needs_reload).await;
    let page = chats
        .list_rows(&chat, None, 4, &RowLimits::default())
        .await
        .unwrap();
    watch.resync(&page);
    window.load(page);
    pump(&mut watch, &mut window, |w| w.connected && !w.needs_reload).await;
    assert_eq!(window.rows().count(), 4);
    rig.assert_clean();
}

#[tokio::test]
async fn watch_survives_an_expired_token_and_reports_a_lost_session() {
    let rig = Rig::start(json!({"reply_delay_ms": 20})).await;
    let session = rig.signed_in().await;
    let chats = Chats::new(&session);
    let chat = ChatRef::main(MAIN);
    let mut window = ChatWindow::new(8);
    let mut watch = chats.watch(chat.clone(), None, fast_watch());
    pump(&mut watch, &mut window, |w| w.connected).await;
    // The access token dies and the stream is cut: the redial is refused once, the token is
    // refreshed, and the stream comes back.
    rig.fake.expire_access_tokens();
    rig.fake.drop_transcript_watch(true);
    window.connected = false;
    let refreshes = rig.fake.log_of("/oauth/token").len();
    pump(&mut watch, &mut window, |w| w.connected).await;
    assert_eq!(rig.fake.log_of("/oauth/token").len(), refreshes + 1);
    // The server keeps rejecting the fresh token: the watch says so instead of dialling on.
    rig.fake.expire_access_tokens();
    rig.fake.drop_transcript_watch(true);
    assert!(give_up(&mut watch).await.is_code(Code::Unauthenticated));
    drop(watch);

    // A revoked session ends the watch with the session error.
    let rig2 = Rig::start(json!({})).await;
    let session = rig2.signed_in().await;
    let chats = Chats::new(&session);
    let mut watch = chats.watch(chat, None, fast_watch());
    pump(&mut watch, &mut window, |w| w.connected).await;
    rig2.fake.revoke_sessions();
    rig2.fake.expire_access_tokens();
    rig2.fake.drop_transcript_watch(true);
    assert_eq!(give_up(&mut watch).await, Error::SessionRevoked);
    rig2.assert_clean();
    rig.assert_clean();
}

const SKILL: &str = "microstation-ab12";
const DESCRIPTION: &str = "Read before using the computer \"MicroStation ab12\" (M5Stack Core2, ESP32). It is not a Linux host.";
const BODY: &str =
    "# MicroStation\n\nRun `help` first. Files are small. There is a screen and a speaker.\n";

#[tokio::test]
async fn skills_add_update_idempotent_ensure_and_remove() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    let skills = Skills::new(&session);
    assert!(skills.list(MAIN, 4096).await.unwrap().is_empty());

    // First ensure: update says "missing", add creates it.
    let marker7 = "<!-- microstation-skill rev=7 id=ab12 -->";
    assert_eq!(
        skills
            .ensure_skill(MAIN, SKILL, DESCRIPTION, BODY, marker7)
            .await
            .unwrap(),
        Ensured::Added { name: SKILL.into() }
    );
    let stored = rig.fake.skills(MAIN);
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].name, SKILL);
    // As production: stored exactly as it stands between the front matter's quotes, which is
    // why `skill_content` leaves nothing in it that would need an escape.
    let description = DESCRIPTION.replacen('"', "“", 1).replacen('"', "”", 1);
    assert_eq!(
        stored[0].description, description,
        "the description travels in the front matter"
    );
    assert_eq!(
        stored[0].content,
        grokclient::skills::skill_content(SKILL, DESCRIPTION, BODY, marker7),
        "byte for byte"
    );
    assert!(stored[0]
        .content
        .ends_with("speaker.\n\n<!-- microstation-skill rev=7 id=ab12 -->\n"));

    // Same version again (every boot): nothing is written, nothing duplicated.
    let calls = rig.fake.skill_calls();
    assert_eq!(
        skills
            .ensure_skill(MAIN, SKILL, DESCRIPTION, BODY, marker7)
            .await
            .unwrap(),
        Ensured::Unchanged { name: SKILL.into() }
    );
    let after = rig.fake.skill_calls();
    assert_eq!(
        (after.get("add"), after.get("update")),
        (calls.get("add"), calls.get("update"))
    );
    assert_eq!(rig.fake.skills(MAIN)[0].writes, 1);

    // A new version replaces the old one in place.
    let marker8 = "<!-- microstation-skill rev=8 id=ab12 -->";
    let body8 = format!("{BODY}\nNew in this version: `screenshot`.\n");
    assert_eq!(
        skills
            .ensure_skill(MAIN, SKILL, DESCRIPTION, &body8, marker8)
            .await
            .unwrap(),
        Ensured::Updated { name: SKILL.into() }
    );
    let stored = rig.fake.skills(MAIN);
    assert_eq!((stored.len(), stored[0].writes), (1, 2));
    assert!(
        stored[0].content.contains("screenshot")
            && stored[0].content.contains("rev=8")
            && !stored[0].content.contains("rev=7")
    );

    // The listing is cut to the caller's cap; plain add/update/remove work on their own.
    let listed = skills.list(MAIN, 40).await.unwrap();
    assert_eq!(
        (
            listed.len(),
            listed[0].name.as_str(),
            listed[0].content.len(),
            listed[0].content_truncated
        ),
        (1, SKILL, 40, true)
    );
    assert_eq!(listed[0].description, description);
    assert_eq!(
        skills
            .add(
                MAIN,
                "second-skill",
                "---\nname: \"second-skill\"\n---\n\nbody\n"
            )
            .await
            .unwrap(),
        "second-skill"
    );
    // Production accepts an add of an existing name and replaces the skill (live, 2026-12);
    // a server that refuses it is handled too.
    assert_eq!(
        skills
            .add(
                MAIN,
                "second-skill",
                "---\nname: \"second-skill\"\n---\n\nbody 2\n"
            )
            .await
            .unwrap(),
        "second-skill"
    );
    assert_eq!(skills.list(MAIN, 4096).await.unwrap().len(), 2);
    rig.fake
        .set_skills_switches(json!({"add_existing": "already_exists"}))
        .unwrap();
    assert!(skills
        .add(MAIN, "second-skill", "x")
        .await
        .unwrap_err()
        .is_code(Code::AlreadyExists));
    rig.fake
        .set_skills_switches(json!({"add_existing": "replace"}))
        .unwrap();
    assert!(skills
        .update(MAIN, "second-skill", "new text", Some("not what is stored"))
        .await
        .unwrap_err()
        .is_code(Code::Aborted));
    skills
        .update(
            MAIN,
            "second-skill",
            "new text",
            Some("---\nname: \"second-skill\"\n---\n\nbody 2\n"),
        )
        .await
        .unwrap();
    assert_eq!(rig.fake.skills(MAIN).len(), 2);
    assert!(skills.remove_skill(MAIN, "second-skill").await.unwrap());
    assert!(
        !skills.remove_skill(MAIN, "second-skill").await.unwrap(),
        "removing a missing skill is not an error"
    );
    assert!(skills.remove_skill(MAIN, SKILL).await.unwrap());
    assert!(rig.fake.skills(MAIN).is_empty());
    assert!(skills
        .list("no-such-bot", 10)
        .await
        .unwrap_err()
        .is_code(Code::NotFound));
    rig.assert_clean();
}

#[tokio::test]
async fn skills_tolerate_the_uncertain_server_reactions() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    let skills = Skills::new(&session);
    let marker = "<!-- rev=1 -->";
    // A backend without the listing RPC, that answers `failed_precondition` for an update of a
    // missing skill, and whose answers are megabytes long: still one skill, never two.
    rig.fake.set_skills_switches(json!({"list_unimplemented": true, "update_missing": "failed_precondition", "pad_response_bytes": 2_000_000})).unwrap();
    assert_eq!(
        skills
            .ensure_skill(MAIN, SKILL, DESCRIPTION, BODY, marker)
            .await
            .unwrap(),
        Ensured::Added { name: SKILL.into() }
    );
    assert_eq!(
        skills
            .ensure_skill(MAIN, SKILL, DESCRIPTION, BODY, marker)
            .await
            .unwrap(),
        Ensured::Updated { name: SKILL.into() },
        "without a listing the text is simply written again"
    );
    assert_eq!(rig.fake.skills(MAIN).len(), 1);
    // A server that renames duplicates instead of refusing them is never asked to add twice.
    rig.fake.set_skills_switches(json!({"list_unimplemented": false, "update_missing": "not_found", "add_existing": "suffix", "pad_response_bytes": 0})).unwrap();
    for _ in 0..3 {
        skills
            .ensure_skill(MAIN, SKILL, DESCRIPTION, BODY, "<!-- rev=2 -->")
            .await
            .unwrap();
    }
    let stored = rig.fake.skills(MAIN);
    assert_eq!(
        stored.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        [SKILL]
    );
    // Transient failures are errors (the caller retries later), not refusals.
    rig.fake.add_fault_json(json!({"target": "GrokBotAgentSkill", "times": 4, "action": "connect", "code": "unavailable"})).unwrap();
    rig.fake.add_fault_json(json!({"target": "ListGrokBotAgentBotSkills", "times": 1, "action": "connect", "code": "unavailable"})).unwrap();
    let err = skills
        .ensure_skill(MAIN, SKILL, DESCRIPTION, BODY, "<!-- rev=3 -->")
        .await
        .unwrap_err();
    assert!(err.is_code(Code::Unavailable) && err.is_transient());
    rig.assert_clean();
}

#[tokio::test]
async fn refused_skill_falls_back_to_asking_the_bot_in_chat() {
    let rig = Rig::start(json!({"reply_delay_ms": 10})).await;
    let session = rig.signed_in().await;
    let skills = Skills::new(&session);
    let marker = "<!-- microstation-skill rev=7 id=ab12 -->";
    // A private bot on an account without the gate: the typed refusal, not an error.
    rig.fake.set_skills_mode(MAIN, SkillsMode::RefusedPrivate);
    let outcome = skills
        .ensure_skill(MAIN, SKILL, DESCRIPTION, BODY, marker)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        Ensured::Refused {
            refusal: Refusal::NotShared,
            message: "Share the bot with your team before managing its plugins.".into()
        }
    );
    assert!(rig.fake.skills(MAIN).is_empty());
    assert!(skills
        .remove_skill(MAIN, SKILL)
        .await
        .unwrap_err()
        .is_code(Code::FailedPrecondition));
    rig.fake
        .set_skills_mode("bot_research_0002", SkillsMode::NotOwner);
    let outcome = skills
        .ensure_skill("bot_research_0002", SKILL, DESCRIPTION, BODY, marker)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        Ensured::Refused {
            refusal: Refusal::NotOwner,
            ..
        }
    ));

    // The station (after asking the user) sends the product's own "Learn a new skill" draft.
    let chats = Chats::new(&session);
    let text = learn_skill_message(SKILL, DESCRIPTION, BODY, marker);
    let visible = rich_text_doc("Learn a new skill: how to use my MicroStation");
    let id = grokclient::session::uuid_v4(&rig.rng);
    let sent = chats
        .resend(&ChatRef::main(MAIN), &text, &id, Some(&visible))
        .await
        .unwrap();
    assert!(matches!(
        sent,
        SendOutcome::Accepted {
            duplicate: false,
            ..
        }
    ));
    let received = rig.fake.sent_messages();
    let got = received[0]["text"].as_str().unwrap();
    assert!(got.starts_with(
        "Learn a new skill: save the text between the markers as a skill named \"microstation-ab12\""
    ));
    assert!(
        got.contains("-----BEGIN SKILL-----\n# MicroStation")
            && got.ends_with("<!-- microstation-skill rev=7 id=ab12 -->\n-----END SKILL-----")
    );
    assert_eq!(
        received[0]["machine_id"].as_str(),
        None,
        "the machine id is named only once the computer is registered"
    );
    rig.assert_clean();
}

#[tokio::test]
async fn bounded_get_keeps_the_token_at_home() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    rig.fake.clear_log();
    // The login site's index page, fetched from the same origin as the API: authenticated.
    let mut body = Vec::new();
    let info = session
        .http_get(
            &format!("{}/", rig.fake.urls().website),
            &FetchOpts::default(),
            &mut body,
        )
        .await
        .unwrap();
    assert_eq!(
        (info.status, info.received as usize, info.redirects),
        (200, body.len(), 0)
    );
    assert!(info.content_type.unwrap().starts_with("text/html"));
    // The same page on another origin (the plain listener plays the third-party CDN): no token.
    let mut other = Vec::new();
    session
        .http_get(
            &format!("{}/", rig.fake.urls().website_plain),
            &FetchOpts::default(),
            &mut other,
        )
        .await
        .unwrap();
    assert!(!other.is_empty());
    let log = rig.fake.log();
    let auth = |i: usize| log[i].headers.iter().any(|(n, _)| n == "authorization");
    assert_eq!((log.len(), auth(0), auth(1)), (2, true, false));
    // Size cap and error statuses.
    let small = FetchOpts {
        max_bytes: 10,
        ..FetchOpts::default()
    };
    assert_eq!(
        session
            .http_get(
                &format!("{}/", rig.fake.urls().website),
                &small,
                &mut Vec::new()
            )
            .await
            .unwrap_err(),
        Error::TooLarge
    );
    assert_eq!(
        session
            .http_get(
                &format!("{}/blobs/nothing", rig.fake.urls().api),
                &FetchOpts::default(),
                &mut Vec::new()
            )
            .await
            .unwrap_err(),
        Error::Http(404)
    );
    assert!(matches!(
        session
            .http_get(
                "ftp://example.invalid/x",
                &FetchOpts::default(),
                &mut Vec::new()
            )
            .await
            .unwrap_err(),
        Error::Config(_)
    ));
}

/// Runs the watch until `done` accepts the updates seen so far; returns them.
async fn collect(
    watch: &mut Watch<'_, '_>,
    mut done: impl FnMut(&[ChatUpdate]) -> bool,
) -> Vec<ChatUpdate> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + T;
    while !done(&seen) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out; updates: {seen:#?}"
        );
        tokio::time::timeout(T, watch.next(|u| seen.push(u)))
            .await
            .expect("a frame arrives")
            .expect("the session is alive");
    }
    seen
}

fn agents(seen: &[ChatUpdate]) -> Vec<&AgentUpdate> {
    seen.iter()
        .filter_map(|u| match u {
            ChatUpdate::Agent(a) => Some(a),
            _ => None,
        })
        .collect()
}

/// What the desktop does (ground truth §4.1): the roster's unread marks, previews and status
/// lines come from a transcript watch without cursors, not from `ListGrokBotAgentStatuses`.
#[tokio::test]
async fn roster_state_comes_from_the_watch() {
    let rig = Rig::start(json!({"reply_delay_ms": 30, "reply_chunk_delay_ms": 10})).await;
    rig.fake
        .seed_chats(
            serde_json::from_value(json!({
                "reset": true, "main_agent_id": "bot_a",
                "agents": [
                    {"agent_id": "bot_a", "name": "A", "title": "Main", "role": "main"},
                    {"agent_id": "bot_b", "name": "B", "title": "Other", "avatar_shape": "hex", "avatar_color": "lemon",
                     "avatar_version": "7", "avatar_url": "https://example.invalid/b.png",
                     "unread_count": 3, "last_message_preview": "three new messages, the last of which is rather long",
                     "last_activity_at_ms": 1_765_000_000_000i64},
                ],
            }))
            .unwrap(),
        )
        .unwrap();
    let session = rig.signed_in().await;
    let chats = Chats::new(&session);
    let bots = chats.list_bots(&ListLimits::default()).await.unwrap();
    assert_eq!(
        (
            bots[1].avatar_color.as_str(),
            bots[1].avatar_version.as_str()
        ),
        ("lemon", "7")
    );
    // The emulator signs avatar URLs as production does (about 1.9 kB, a new signature in
    // every listing): the whole URL must survive, its end is the signature.
    let url = bots[1].avatar_url.clone().expect("the picture's URL");
    assert!(
        url.starts_with("https://example.invalid/b.png?X-Amz-Algorithm=")
            && url.ends_with("&x-id=GetObject")
            && url.len() > 1700,
        "{} bytes",
        url.len()
    );

    let mut watch = chats.watch_roster(WatchConfig {
        preview_text: 15,
        ..fast_watch()
    });
    // The snapshot: live and per-user state of every bot.
    let seen = collect(&mut watch, |seen| agents(seen).len() >= 4).await;
    assert_eq!(seen[0], ChatUpdate::Connected);
    let b_client = agents(&seen)
        .into_iter()
        .find_map(|a| {
            (a.agent_id == "bot_b")
                .then_some(a.client.as_ref())
                .flatten()
        })
        .expect("client state of the unread bot")
        .clone();
    assert_eq!(
        (
            b_client.unread_count,
            b_client.last_message_preview.as_str(),
            b_client.last_activity_at_ms,
            b_client.hidden_from_sidebar
        ),
        (3, "three new messa", 1_765_000_000_000, false)
    );
    let a_live = agents(&seen)
        .into_iter()
        .find_map(|a| (a.agent_id == "bot_a").then_some(a.live.as_ref()).flatten())
        .expect("live state of the main bot")
        .clone();
    assert_eq!(a_live.status_line(), Activity::Idle);
    assert!(
        !seen
            .iter()
            .any(|u| matches!(u, ChatUpdate::Row(_) | ChatUpdate::BotState { .. })),
        "a roster watch has no chat: {seen:#?}"
    );

    // The status line follows the live state, in the desktop's words.
    for (spec, line, label) in [
        (
            json!({"agent_id": "bot_b", "is_running": true}),
            Activity::Working,
            "Putting it together",
        ),
        (
            json!({"agent_id": "bot_b", "is_running": true, "activity_kind": "tool", "activity_tool": "Shell"}),
            Activity::Tool,
            "Jotting it down",
        ),
        (
            json!({"agent_id": "bot_b", "is_running": true, "is_composing": true}),
            Activity::Typing,
            "Typing…",
        ),
        (json!({"agent_id": "bot_b"}), Activity::Idle, ""),
    ] {
        rig.fake
            .set_live_state(serde_json::from_value(spec).unwrap())
            .unwrap();
        let seen = collect(&mut watch, |seen| !agents(seen).is_empty()).await;
        let update = agents(&seen)[0].clone();
        let live = update.live.expect("a live update");
        assert_eq!(
            (update.agent_id.as_str(), live.status_line()),
            ("bot_b", line)
        );
        assert_eq!(live.status_line().label(), label);
    }

    // The bot writes while nobody watches its chat: unread and preview change, no rows arrive.
    rig.fake
        .say(
            "bot_a",
            "",
            ReplyScript {
                text: Some("News from the main bot".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let seen = collect(&mut watch, |seen| {
        agents(seen)
            .iter()
            .any(|a| a.client.as_ref().is_some_and(|c| c.unread_count == 1))
    })
    .await;
    let client = agents(&seen)
        .into_iter()
        .find_map(|a| a.client.clone().filter(|c| c.unread_count == 1))
        .unwrap();
    assert_eq!(client.last_message_preview, "News from the m");
    assert!(agents(&seen).iter().any(|a| a
        .live
        .as_ref()
        .is_some_and(|l| l.status_line() == Activity::Typing)));
    assert!(!seen.iter().any(|u| matches!(u, ChatUpdate::Row(_))));

    // Marking read comes back the same way.
    chats.mark_read("bot_a").await.unwrap();
    collect(&mut watch, |seen| {
        agents(seen).iter().any(|a| {
            a.agent_id == "bot_a" && a.client.as_ref().is_some_and(|c| c.unread_count == 0)
        })
    })
    .await;

    // The stream survives a cut and starts with a fresh snapshot.
    rig.fake.drop_transcript_watch(false);
    let seen = collect(&mut watch, |seen| {
        seen.contains(&ChatUpdate::Connected) && agents(seen).len() >= 4
    })
    .await;
    assert!(seen
        .iter()
        .any(|u| matches!(u, ChatUpdate::Reconnecting { .. })));
    // Nothing of this used the status RPCs the desktop never calls.
    assert!(rig.fake.log_of("ListGrokBotAgentStatuses").is_empty());
    assert!(rig.fake.log_of("ListGrokBotAgentSessions").is_empty());
    rig.assert_clean();
}

/// Pages come newest first; one row more than asked for says that older rows exist.
#[tokio::test]
async fn pages_newest_first_with_one_extra_row() {
    let rig = Rig::start(json!({})).await;
    let rows: Vec<serde_json::Value> = (1..=25)
        .map(
            |i| json!({"body": {"kind": "message", "role": "user", "content": format!("row {i}")}}),
        )
        .collect();
    rig.fake
        .seed_chats(
            serde_json::from_value(
                json!({"reset": true, "agents": [{"agent_id": "bot_p", "name": "P", "title": "t", "rows": rows}]}),
            )
            .unwrap(),
        )
        .unwrap();
    let session = rig.signed_in().await;
    let chats = Chats::new(&session);
    let chat = ChatRef::main("bot_p");
    let limits = RowLimits::default();
    let newest = chats.list_rows(&chat, None, 10, &limits).await.unwrap();
    assert_eq!(
        newest.rows.iter().map(|r| r.seq).collect::<Vec<_>>(),
        (16..=25).collect::<Vec<_>>(),
        "the newest ten, in ascending order"
    );
    assert_eq!(newest.next_before_seq, Some(16));
    // The request asked for one more row, as the desktop does.
    let log = rig.fake.log_of("ListGrokBotTranscriptEntries");
    assert!(
        log.last().unwrap().request.contains("limit: 11"),
        "{:?}",
        log.last()
    );
    let older = chats
        .list_rows(&chat, newest.next_before_seq, 10, &limits)
        .await
        .unwrap();
    assert_eq!(
        older.rows.iter().map(|r| r.seq).collect::<Vec<_>>(),
        (6..=15).collect::<Vec<_>>()
    );
    assert_eq!(older.next_before_seq, Some(6));
    let oldest = chats
        .list_rows(&chat, older.next_before_seq, 10, &limits)
        .await
        .unwrap();
    assert_eq!(
        oldest.rows.iter().map(|r| r.seq).collect::<Vec<_>>(),
        (1..=5).collect::<Vec<_>>()
    );
    assert_eq!(oldest.next_before_seq, None, "this is the oldest page");
    // Exactly one page: no extra row, no cursor.
    let exact = chats.list_rows(&chat, Some(6), 5, &limits).await.unwrap();
    assert_eq!((exact.rows.len(), exact.next_before_seq), (5, None));
    // One row re-read.
    let one = chats.fetch_row(&chat, 12, &limits).await.unwrap().unwrap();
    assert_eq!((one.seq, one.text.as_str()), (12, "row 12"));
    rig.assert_clean();
}

/// The final row is what counts: a server that sends no previews at all still delivers the
/// reply, with "Typing…" in between; tool rows are kept but not shown.
#[tokio::test]
async fn reply_without_previews_and_hidden_tool_rows() {
    let rig = Rig::start(
        json!({"reply_delay_ms": 30, "reply_chunk_delay_ms": 10, "reply_previews": false}),
    )
    .await;
    let session = rig.signed_in().await;
    let chats = Chats::new(&session);
    let chat = ChatRef::main(MAIN);
    let page = chats
        .list_rows(&chat, None, 8, &RowLimits::default())
        .await
        .unwrap();
    let mut window = ChatWindow::new(8);
    window.load(page.clone());
    let mut watch = chats.watch(chat.clone(), Some(&page), fast_watch());
    pump(&mut watch, &mut window, |w| w.connected).await;
    rig.fake.script_reply(
        MAIN,
        ReplyScript {
            text: Some("Done: three files changed.".into()),
            extra_rows: vec![
                json!({"kind": "tool-call", "name": "Shell", "summary": "git status --short", "status": "completed"}),
                json!({"kind": "send-message", "message": {"type": "attachment", "url": "/box/report.pdf", "file_name": "report.pdf"}}),
            ],
            ..Default::default()
        },
    );
    chats.send(&chat, "What changed?").await.unwrap();
    let seen = pump(&mut watch, &mut window, |w| {
        w.rows().last().is_some_and(|r| r.text.starts_with("Done:")) && !w.bot_running
    })
    .await;
    assert!(
        !seen.iter().any(|u| matches!(u, ChatUpdate::Preview { .. })),
        "no previews were sent"
    );
    assert!(agents(&seen).iter().any(|a| {
        a.agent_id == MAIN
            && a.live
                .as_ref()
                .is_some_and(|l| l.status_line() == Activity::Typing)
    }));
    let shown: Vec<(RowKind, &str)> = window.rows().map(|r| (r.kind, r.text.as_str())).collect();
    assert_eq!(
        &shown[shown.len() - 3..],
        [
            (RowKind::User, "What changed?"),
            (RowKind::Bot, "report.pdf"),
            (RowKind::Bot, "Done: three files changed.")
        ],
        "the tool row is not shown"
    );
    let tool = window
        .all_rows()
        .find(|r| r.kind == RowKind::Tool)
        .expect("the tool row is still held");
    assert!(tool.is_hidden() && tool.status == "completed");
    assert!(window.rows().any(|r| r.is_file() && r.text == "report.pdf"));
    rig.assert_clean();
}

/// Production answers a transcript watch with nothing at all (no response head) until its first
/// frame is ready: 0.4 s at a quiet hour, 3 to 16 s at a busy one (live, 2026-12). A watch that
/// is waited for connects; nothing is redialled meanwhile.
#[tokio::test]
async fn a_watch_that_answers_slowly_connects() {
    let rig = Rig::start(json!({"transcript_watch_delay_ms": 1500})).await;
    let session = rig.signed_in().await;
    let chats = Chats::new(&session);
    let mut watch = chats.watch(ChatRef::main(MAIN), None, fast_watch());
    let started = std::time::Instant::now();
    let mut updates = Vec::new();
    while !updates.iter().any(|u| matches!(u, ChatUpdate::Connected)) {
        watch.next(|u| updates.push(u)).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "{updates:?}");
    }
    assert!(started.elapsed() >= Duration::from_millis(1400));
    assert!(!updates
        .iter()
        .any(|u| matches!(u, ChatUpdate::Reconnecting { .. })));
    assert_eq!(rig.fake.log_of("WatchGrokBotTranscripts").len(), 1);
    rig.assert_clean();
}

/// The mistake a caller can make with such a server: polling `next` with a short timeout. A
/// call abandoned while it dials is not resumed (it cannot be), but it counts as a failed
/// attempt, so the server is not dialled again and again without pause; a caller that then
/// waits gets connected.
#[tokio::test]
async fn an_abandoned_dial_backs_off_instead_of_hammering() {
    let rig = Rig::start(json!({"transcript_watch_delay_ms": 800})).await;
    let session = rig.signed_in().await;
    let chats = Chats::new(&session);
    let config = WatchConfig {
        backoff: (
            embassy_time::Duration::from_millis(300),
            embassy_time::Duration::from_secs(2),
        ),
        ..WatchConfig::default()
    };
    let mut watch = chats.watch(ChatRef::main(MAIN), None, config);
    let mut updates = Vec::new();
    // Seven impatient calls, 1.4 s in all: none can see the answer, which takes 0.8 s.
    for _ in 0..7 {
        let _ =
            tokio::time::timeout(Duration::from_millis(200), watch.next(|u| updates.push(u))).await;
    }
    assert!(!updates.iter().any(|u| matches!(u, ChatUpdate::Connected)));
    assert!(
        updates
            .iter()
            .any(|u| matches!(u, ChatUpdate::Reconnecting { .. })),
        "an abandoned dial is reported: {updates:?}"
    );
    let dials = rig.fake.log_of("WatchGrokBotTranscripts").len();
    assert!(
        (1..=3).contains(&dials),
        "{dials} dials in 1.4 s: the backoff (0.3 s, 0.6 s, ...) must hold them back"
    );
    // Patience connects.
    let started = std::time::Instant::now();
    while !updates.iter().any(|u| matches!(u, ChatUpdate::Connected)) {
        watch.next(|u| updates.push(u)).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(15), "{updates:?}");
    }
}
