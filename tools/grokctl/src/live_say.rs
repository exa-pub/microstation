//! `grokctl live say` / `live memo-tts`: what a "/say" message does on the wire.
//!
//! Research steps (see `docs/decisions/grok-service.md`). `say` sends ONE chat
//! message to the run's pinned target bot — typed text, exactly as `Chats::send` sends any
//! message, without registering the computer — and records every frame of a raw transcript
//! watch around it: frame names, row kinds, JSON key paths and value types, the flags that
//! matter (`streaming`, `message.voice_memo`, `channel`), sizes and timings. `--look N` sends
//! nothing and reports the newest N rows the same way. `memo-tts` repeats the request the
//! desktop makes to play a voice memo (`TextToSpeech {text, with_timestamps: true, voice_id}`
//! with the bot's voice) and measures how the answer arrives.
//!
//! As everywhere in `live`: no id, name or chat text is printed or stored. The only texts are
//! the test sentence this tool sends; of the bot's reply only lengths and whether it is (or
//! contains) the test sentence.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use embassy_time::{with_timeout, Duration, Instant};
use grokclient::chats::{ChatRef, Chats, SendOutcome, WatchConfig};
use grokclient::connect::{self, Auth, CallOpts, Rpc};
use grokclient::grokpb::aiserver::v1 as pb;
use grokclient::grokpb::prost::Message;
use grokclient::http::{ConnRole, HttpConn};
use serde_json::Value;

use crate::live::{target, Run, Sess};
use crate::probe::{
    all_bytes, bytes_of, describe, fields, json_shape, show, text_of, token, user_headers,
    varint_of, Val, FRAME_NAMES,
};

/// The most messages the `say` step sends from one run directory.
const MAX_SAY: u64 = 5;
/// The most syntheses `memo-tts` asks for from one run directory.
const MAX_MEMO_TTS: u64 = 4;

/// Lower-case letters and digits only: how the reply is compared with the test sentence.
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A row's JSON with every value that could be content replaced by its size.
fn skeleton(value: &Value, key: &str) -> Value {
    const CONSTANTS: &[&str] = &["kind", "type", "role", "status", "tool", "toolName"];
    match value {
        Value::String(s) => match token(s).filter(|_| CONSTANTS.contains(&key)) {
            Some(t) => Value::String(t.to_owned()),
            None => Value::String(format!("<{} chars>", s.chars().count())),
        },
        Value::Number(_) => Value::String("<number>".into()),
        Value::Array(items) => {
            let mut out: Vec<Value> = items.iter().take(2).map(|v| skeleton(v, key)).collect();
            if items.len() > 2 {
                out.push(Value::String(format!("<{} more>", items.len() - 2)));
            }
            Value::Array(out)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let name = if k.len() <= 40
                        && k.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'$'))
                        && k.bytes().filter(u8::is_ascii_digit).count() < 4
                    {
                        k.clone()
                    } else {
                        "<key>".to_owned()
                    };
                    (name, skeleton(v, k))
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// What one transcript entry is, without its content. `ours` is the nonce of the message this
/// step sent, `said` the test sentence (the text after "/say ", or the whole message).
fn entry_line(raw: &[u8], ours: &str, said: &str, with_skeleton: bool) -> (String, RowFacts) {
    let mut facts = RowFacts::default();
    let Some(f) = fields(raw) else {
        return ("an entry that is not a message".into(), facts);
    };
    let seq = varint_of(&f, 1).unwrap_or(0);
    facts.seq = seq;
    let mut line = format!(
        "seq {seq} updated_seq {} entry_kind {}",
        varint_of(&f, 5).unwrap_or(0),
        show(text_of(&f, 2))
    );
    if text_of(&f, 4).is_some_and(|h| !h.is_empty()) {
        line.push_str(" body: BLOB");
    }
    if varint_of(&f, 7) == Some(1) {
        line.push_str(" body: OMITTED");
    }
    let Some(body) = bytes_of(&f, 3) else {
        return (line, facts);
    };
    line.push_str(&format!(" body {} bytes", body.len()));
    let Ok(doc) = serde_json::from_slice::<Value>(body) else {
        line.push_str(" (not JSON)");
        return (line, facts);
    };
    let text_at = |v: &Value| v.as_str().and_then(token).map(String::from);
    let kind = text_at(&doc["kind"]).unwrap_or_else(|| "?".into());
    line.push_str(&format!(" kind {kind}"));
    if let Some(role) = text_at(&doc["role"]) {
        line.push_str(&format!(" role {role}"));
    }
    if let Some(t) = text_at(&doc["message"]["type"]) {
        line.push_str(&format!(" message.type {t}"));
    }
    for (name, v) in [
        ("streaming", &doc["streaming"]),
        ("isStreaming", &doc["isStreaming"]),
        ("message.voice_memo", &doc["message"]["voice_memo"]),
        ("voice_memo", &doc["voice_memo"]),
    ] {
        if !v.is_null() {
            line.push_str(&format!(" {name} {v}"));
        }
    }
    for (name, v) in [
        ("channel", &doc["channel"]),
        ("message.channel", &doc["message"]["channel"]),
        ("author", &doc["author"]),
        ("attachments", &doc["attachments"]),
        ("message.attachments", &doc["message"]["attachments"]),
        ("message.images", &doc["message"]["images"]),
        ("message.audio", &doc["message"]["audio"]),
        ("audio", &doc["audio"]),
    ] {
        if !v.is_null() {
            line.push_str(&format!(
                " {name}: present ({})",
                match v {
                    Value::String(s) => format!("string, {} bytes", s.len()),
                    Value::Array(a) => format!("array of {}", a.len()),
                    Value::Object(o) => format!("object with {} members", o.len()),
                    Value::Bool(b) => b.to_string(),
                    _ => "number".into(),
                }
            ));
        }
    }
    if kind == "tool-call" {
        // A tool's name is a protocol constant; nothing else of the row is shown.
        for path in [
            &doc["name"],
            &doc["tool"],
            &doc["toolName"],
            &doc["toolCall"]["name"],
            &doc["call"]["name"],
            &doc["tool_call"]["name"],
        ] {
            if let Some(name) = text_at(path) {
                line.push_str(&format!(" tool {name}"));
                break;
            }
        }
    }
    let text = doc["message"]["content"]
        .as_str()
        .or_else(|| doc["content"].as_str())
        .or_else(|| doc["text"].as_str());
    let is_user = doc["role"].as_str() == Some("user");
    facts.mine = !ours.is_empty() && doc["clientNonce"].as_str() == Some(ours);
    facts.bot_text = kind == "send-message" && doc["streaming"].as_bool() != Some(true);
    facts.voice_memo = doc["message"]["voice_memo"].as_bool() == Some(true);
    if let Some(text) = text {
        line.push_str(&format!(
            " text {} bytes / {} chars",
            text.len(),
            text.chars().count()
        ));
        if is_user {
            // Only whether the user's text begins with a slash command, and which.
            let first = text.split_whitespace().next().unwrap_or("");
            let command = first.strip_prefix('/').filter(|w| {
                !w.is_empty()
                    && w.len() <= 20
                    && w.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
            });
            if let Some(command) = command {
                line.push_str(&format!(" (begins with the slash command /{command})"));
            }
        } else if !said.is_empty() {
            let (a, b) = (plain(text), plain(said));
            let relation = if a == b {
                "IS the test sentence"
            } else if a.contains(&b) {
                "CONTAINS the test sentence"
            } else {
                "is another text"
            };
            line.push_str(&format!(" ({relation})"));
            facts.relation = relation;
        }
    }
    if facts.mine {
        line.push_str(" (the echo of our message)");
    }
    let mut paths = BTreeMap::new();
    json_shape(&doc, "$", &mut paths);
    let shape: Vec<String> = paths
        .iter()
        .map(|(path, kinds): (&String, &BTreeSet<String>)| {
            format!(
                "{path}: {}",
                kinds.iter().cloned().collect::<Vec<_>>().join(" | ")
            )
        })
        .collect();
    line.push_str(&format!("\n        shape: {}", shape.join("; ")));
    if with_skeleton {
        line.push_str(&format!("\n        skeleton: {}", skeleton(&doc, "")));
    }
    (line, facts)
}

#[derive(Default, Clone)]
struct RowFacts {
    seq: u64,
    mine: bool,
    /// A `send-message` row that is not marked as still streaming.
    bot_text: bool,
    voice_memo: bool,
    relation: &'static str,
}

/// The newest rows of the target, oldest first, as raw entries.
async fn newest(
    session: &Sess<'_>,
    agent_id: &str,
    limit: u32,
) -> Result<pb::ListGrokBotTranscriptEntriesResponse, String> {
    let req = pb::ListGrokBotTranscriptEntriesRequest {
        agent_id: agent_id.to_owned(),
        limit,
        ..Default::default()
    };
    session
        .unary(
            pb::grok_bot_service::LIST_GROK_BOT_TRANSCRIPT_ENTRIES,
            &req,
            Duration::from_secs(15),
        )
        .await
        .map_err(|e| describe(&e))
}

/// `--look`: the newest rows of the target as they are, nothing sent.
async fn look(session: &Sess<'_>, run: &Run, agent_id: &str, limit: u32) -> Result<(), String> {
    let page = newest(session, agent_id, limit).await?;
    let mut entries = page.entries.clone();
    entries.sort_by_key(|e| e.seq);
    let (mut memos, mut commands) = (0, 0);
    run.say(&format!(
        "the newest {} rows of the target (generation {}), oldest first:",
        entries.len(),
        page.generation
    ));
    for entry in &entries {
        let raw = entry.encode_to_vec();
        let (line, facts) = entry_line(&raw, "", "", false);
        memos += u32::from(facts.voice_memo);
        commands += u32::from(line.contains("begins with the slash command"));
        // The shapes of ordinary rows are known; show the full line for the interesting ones.
        let short = line
            .split("\n        shape:")
            .next()
            .unwrap_or("")
            .to_owned();
        if facts.voice_memo || line.contains("slash command") {
            let (full, _) = entry_line(&raw, "", "", true);
            run.say(&format!("  {full}"));
        } else {
            run.say(&format!("  {short}"));
        }
    }
    run.say(&format!(
        "rows with message.voice_memo true: {memos}; user rows that begin with a slash command: {commands}"
    ));
    run.say("look: ok");
    Ok(())
}

/// `--skills`: is "/say" a skill the service lists for the target (read-only)? Only counts,
/// sources and whether a skill is called `say` are reported.
async fn skills(session: &Sess<'_>, run: &Run, agent_id: &str) -> Result<(), String> {
    let by_id = crate::probe::field_text(1, agent_id);
    for (what, path, body, name_field, source_field) in [
        (
            "agent skills (the composer's \"/\" menu)",
            "/aiserver.v1.GrokBotService/ListGrokBotAgentSkills",
            by_id.clone(),
            2u32,
            Some(5u32),
        ),
        (
            "user skills",
            "/aiserver.v1.GrokBotService/ListGrokBotUserSkills",
            Vec::new(),
            2,
            Some(5),
        ),
        (
            "bot skills",
            pb::grok_bot_service::LIST_GROK_BOT_AGENT_BOT_SKILLS,
            by_id.clone(),
            1,
            None,
        ),
    ] {
        let answer = session
            .unary_raw(
                path,
                &mut body.as_slice(),
                &CallOpts {
                    timeout: Some(Duration::from_secs(20)),
                    max_response: 4 * 1024 * 1024,
                    ..CallOpts::default()
                },
                &mut Default::default(),
            )
            .await;
        let out = match answer {
            Ok(raw) => raw,
            Err(e) => {
                run.say(&format!("{what}: {}", describe(&e)));
                continue;
            }
        };
        let f = fields(&out).unwrap_or_default();
        let list: Vec<_> = all_bytes(&f, 1).into_iter().filter_map(fields).collect();
        let sources: BTreeSet<String> = match source_field {
            Some(n) => list.iter().map(|s| show(text_of(s, n))).collect(),
            None => BTreeSet::new(),
        };
        let named = |want: &[&str]| {
            list.iter()
                .filter(|s| {
                    text_of(s, name_field).is_some_and(|n| {
                        want.contains(&n.trim_start_matches('/').to_lowercase().as_str())
                    })
                })
                .count()
        };
        run.say(&format!(
            "{what}: {} listed; sources {sources:?}; called \"say\": {}; called \"speak\", \"voice\", \"voice-memo\" or \"tts\": {}",
            list.len(),
            named(&["say"]),
            named(&["speak", "voice", "voice-memo", "voice_memo", "tts"]),
        ));
    }
    run.say("skills: ok");
    Ok(())
}

pub async fn say(
    session: &Sess<'_>,
    run: &Run,
    text: Option<String>,
    wait: u64,
    look_rows: Option<u32>,
    list_skills: bool,
    origin: (Option<i32>, Option<i32>),
) -> Result<(), String> {
    run.begin("5-say")?;
    run.guard()?;
    let target = target(session, run).await?;
    if list_skills {
        return skills(session, run, &target.agent_id).await;
    }
    if let Some(limit) = look_rows {
        return look(session, run, &target.agent_id, limit.clamp(1, 100)).await;
    }
    let text = text.ok_or("give the message with --text (or --look N to only read)")?;
    if run.used("say") >= MAX_SAY {
        return Err(format!("this run has sent its {MAX_SAY} say-messages"));
    }
    let said = text
        .strip_prefix("/say ")
        .unwrap_or(text.as_str())
        .to_owned();
    run.say(&format!(
        "the message: {text:?} ({} bytes); the bot's voice: {}",
        text.len(),
        if target.voice_id.as_deref().is_some_and(|v| !v.is_empty()) {
            "a voice_id is set"
        } else {
            "no voice_id"
        }
    ));

    // Where the chat ends now.
    let page = newest(session, &target.agent_id, 5).await?;
    let last_seq = page.entries.iter().map(|e| e.seq).max().unwrap_or(0);
    let after = page
        .entries
        .iter()
        .map(|e| e.updated_seq)
        .max()
        .unwrap_or(0);
    let req = pb::WatchGrokBotTranscriptsRequest {
        cursors: vec![pb::GrokBotTranscriptCursor {
            agent_id: target.agent_id.clone(),
            generation: page.generation,
            after_updated_seq: after,
            session_id: String::new(),
        }],
        include_unlisted_agents: Some(true),
        // As the desktop: bodies inline, previews wanted.
        inline_body_max_bytes: 262_144,
        accept_reply_previews: Some(true),
    };
    let pool = session.pool();
    let mut conn = HttpConn::new(
        pool.connector(),
        pool.origin().clone(),
        ConnRole::ChatWatch,
        WatchConfig::default().conn,
    );
    let headers = user_headers(session).await?;
    let rpc = Rpc {
        info: session.client_info(),
        time: session.time(),
    };

    let begun = Instant::now();
    let sent_at: Cell<Option<Instant>> = Cell::new(None);
    let nonce: RefCell<String> = RefCell::new(String::new());
    let connected = Cell::new(false);
    let unread_before: Cell<Option<u64>> = Cell::new(None);
    let last_frame = Cell::new(Instant::now());
    let running = Cell::new(false);
    let rows: RefCell<Vec<(f64, RowFacts)>> = RefCell::new(Vec::new());
    let previews = Cell::new(0u32);
    let stamp = || match sent_at.get() {
        Some(at) => format!("+{:7.2}s", at.elapsed().as_millis() as f64 / 1000.0),
        None => format!("pre {:5.2}s", begun.elapsed().as_millis() as f64 / 1000.0),
    };

    let watch = async {
        rpc.open_stream(
            &mut conn,
            &Auth::User(&headers),
            pb::grok_bot_service::WATCH_GROK_BOT_TRANSCRIPTS,
            &req,
            Duration::from_secs(45),
        )
        .await
        .map_err(|e| format!("the watch was refused: {}", describe(&e)))?;
        run.say(&format!(
            "transcript watch: stream open after {} ms",
            begun.elapsed().as_millis()
        ));
        loop {
            let head = connect::next_envelope(&mut conn)
                .await
                .map_err(|e| format!("the watch failed: {}", describe(&e)))?;
            if head.is_end() {
                let _ = connect::read_end(&mut conn, head.len).await;
                return Err::<(), String>("the watch ended".into());
            }
            let mut payload = Vec::new();
            let mut remaining = head.len as usize;
            while remaining > 0 {
                let piece = conn.fill().await.map_err(|e| describe(&e))?;
                if piece.is_empty() {
                    return Err("the watch was cut inside a frame".into());
                }
                let n = piece.len().min(remaining);
                payload.extend_from_slice(&piece[..n]);
                conn.consume(n);
                remaining -= n;
            }
            let Some(frame) = fields(&payload) else {
                continue;
            };
            let Some((number, Val::Len(inner))) = frame.first().copied() else {
                continue;
            };
            let name = FRAME_NAMES
                .get(number as usize)
                .copied()
                .unwrap_or("unknown");
            let f = fields(inner).unwrap_or_default();
            let about_target = |id: Option<&str>| id == Some(target.agent_id.as_str());
            match number {
                1 => {
                    connected.set(true);
                    run.say(&format!("{} connected", stamp()));
                }
                5 => continue, // heartbeat: not activity
                6 => {
                    for live in all_bytes(&f, 1) {
                        let Some(l) = fields(live) else { continue };
                        if !about_target(text_of(&l, 1)) {
                            continue;
                        }
                        let activity = bytes_of(&l, 5).and_then(fields);
                        let is_running = varint_of(&l, 2) == Some(1);
                        running.set(is_running);
                        run.say(&format!(
                            "{} agent_state live: running {} composing {} retrying {} activity kind {} tool {} detail {} bytes target {} bytes",
                            stamp(),
                            is_running,
                            varint_of(&l, 3) == Some(1),
                            varint_of(&l, 4) == Some(1),
                            show(activity.as_ref().and_then(|a| text_of(a, 1))),
                            show(activity.as_ref().and_then(|a| text_of(a, 2))),
                            activity
                                .as_ref()
                                .and_then(|a| text_of(a, 3))
                                .map_or(0, str::len),
                            activity
                                .as_ref()
                                .and_then(|a| text_of(a, 4))
                                .map_or(0, str::len),
                        ));
                    }
                    for client in all_bytes(&f, 3) {
                        let Some(c) = fields(client) else { continue };
                        if !about_target(text_of(&c, 1)) {
                            continue;
                        }
                        let unread = varint_of(&c, 3).unwrap_or(0);
                        if sent_at.get().is_none() && unread_before.get().is_none() {
                            unread_before.set(Some(unread));
                        }
                        run.say(&format!(
                            "{} agent_state client: unread {unread} last_entry_kind {} preview {} bytes",
                            stamp(),
                            show(text_of(&c, 6)),
                            text_of(&c, 8).map_or(0, str::len)
                        ));
                    }
                }
                2 => {
                    if !about_target(text_of(&f, 1)) {
                        continue;
                    }
                    let entries = all_bytes(&f, 3);
                    run.say(&format!(
                        "{} rows frame: {} entries, {} deletes, replay {:?}, {} bytes",
                        stamp(),
                        entries.len(),
                        all_bytes(&f, 4).len(),
                        varint_of(&f, 5),
                        payload.len()
                    ));
                    for raw in entries {
                        let (line, facts) = entry_line(raw, &nonce.borrow(), &said, true);
                        run.say(&format!("      {line}"));
                        if let Some(at) = sent_at.get() {
                            rows.borrow_mut()
                                .push((at.elapsed().as_millis() as f64 / 1000.0, facts));
                        }
                    }
                }
                14 => {
                    if !about_target(text_of(&f, 1)) {
                        continue;
                    }
                    previews.set(previews.get() + 1);
                    run.say(&format!(
                        "{} reply_preview: seq {:?} text {} bytes withdrawn {:?} entry_id {} bytes",
                        stamp(),
                        varint_of(&f, 4),
                        text_of(&f, 5).map_or(0, str::len),
                        varint_of(&f, 6),
                        text_of(&f, 3).map_or(0, str::len)
                    ));
                }
                9 => {
                    if !about_target(text_of(&f, 1)) {
                        continue;
                    }
                    run.say(&format!(
                        "{} turn_failed: code {:?} summary {} bytes",
                        stamp(),
                        varint_of(&f, 4),
                        text_of(&f, 5).map_or(0, str::len)
                    ));
                }
                _ => {
                    // Frames about the roster, the box, client events: name and size only.
                    run.note(&format!("{} {name}: {} bytes", stamp(), payload.len()));
                    continue;
                }
            }
            last_frame.set(Instant::now());
        }
    };

    let script = async {
        while !connected.get() {
            if begun.elapsed() > Duration::from_secs(60) {
                return Err(
                    "the transcript watch did not connect within 60 s; nothing was sent".to_owned(),
                );
            }
            run.guard()?;
            embassy_time::Timer::after(Duration::from_millis(100)).await;
        }
        // Let the snapshot (live and per-user state) arrive first.
        embassy_time::Timer::after(Duration::from_millis(1500)).await;
        let chats = Chats::new(session);
        let chat = ChatRef::main(&target.agent_id);
        let nth = run.spend("say", MAX_SAY)?;
        let started = Instant::now();
        sent_at.set(Some(started));
        let outcome = match origin {
            // As a message typed into the desktop's composer.
            (None, None) => chats
                .send(&chat, &text)
                .await
                .map_err(|e| format!("SendGrokBotUserMessage: {}", describe(&e)))?,
            // The same request with another surface and / or send source (untried variants:
            // does the service treat a dictated message, or a voice-first surface, differently?).
            (surface, send_source) => {
                let message_id = grokclient::session::uuid_v4(session.rng());
                let request = pb::SendGrokBotUserMessageRequest {
                    agent_id: target.agent_id.clone(),
                    message_id: message_id.clone(),
                    text: text.clone(),
                    sent_at_ms: session.time().now_ms_or_zero() as i64,
                    rich_text: Some(grokclient::skills::rich_text_doc(&text)),
                    source: surface.unwrap_or(pb::GrokBotClientSurface::Desktop as i32),
                    initiator: if send_source.is_some() {
                        pb::GrokBotUserMessageInitiator::User as i32
                    } else {
                        0
                    },
                    send_source: send_source.unwrap_or(0),
                    ..Default::default()
                };
                let resp: pb::SendGrokBotUserMessageResponse = session
                    .unary(
                        pb::grok_bot_service::SEND_GROK_BOT_USER_MESSAGE,
                        &request,
                        Duration::from_secs(20),
                    )
                    .await
                    .map_err(|e| format!("SendGrokBotUserMessage: {}", describe(&e)))?;
                if resp.delivery == pb::GrokBotUserMessageDelivery::Refused as i32 {
                    SendOutcome::Refused {
                        message_id,
                        message: resp.refusal.map(|r| r.message).unwrap_or_default(),
                    }
                } else {
                    SendOutcome::Accepted {
                        message_id,
                        duplicate: resp.delivery
                            == pb::GrokBotUserMessageDelivery::Duplicate as i32,
                    }
                }
            }
        };
        match outcome {
            SendOutcome::Accepted {
                message_id,
                duplicate,
            } => {
                *nonce.borrow_mut() = message_id;
                run.say(&format!(
                    "{} say-message {nth} of at most {MAX_SAY} sent: accepted in {} ms, duplicate {duplicate} (text + one-paragraph rich_text, no machine_id; {})",
                    stamp(),
                    started.elapsed().as_millis(),
                    match origin {
                        (None, None) =>
                            "source DESKTOP, initiator and send_source unset".to_owned(),
                        (surface, send_source) => format!(
                            "source {}, initiator {}, send_source {}",
                            surface.unwrap_or(1),
                            if send_source.is_some() { "USER" } else { "unset" },
                            send_source.unwrap_or(0)
                        ),
                    }
                ));
            }
            SendOutcome::Refused { message, .. } => {
                return Err(format!(
                    "the bot refused the message: {:?}",
                    crate::probe::sanitize(&message)
                ));
            }
        }
        // Until the bot has answered and has been quiet and idle for a while.
        loop {
            run.guard()?;
            embassy_time::Timer::after(Duration::from_millis(100)).await;
            let answered = rows
                .borrow()
                .iter()
                .any(|(_, r)| r.bot_text && r.seq > last_seq);
            let quiet = last_frame.get().elapsed() > Duration::from_secs(12);
            if (answered && quiet && !running.get())
                || started.elapsed() > Duration::from_secs(wait)
            {
                break;
            }
        }
        Ok(started)
    };

    let started = match embassy_futures::select::select(watch, script).await {
        embassy_futures::select::Either::First(ended) => {
            return Err(ended.err().unwrap_or_else(|| "the watch ended".into()));
        }
        embassy_futures::select::Either::Second(done) => done?,
    };
    conn.close();

    // The rows as the chat holds them now (a re-read, as a client that missed the watch would).
    let page = newest(session, &target.agent_id, 12).await?;
    let mut fresh: Vec<&pb::GrokBotTranscriptEntry> =
        page.entries.iter().filter(|e| e.seq > last_seq).collect();
    fresh.sort_by_key(|e| e.seq);
    run.say(&format!(
        "re-read after {:.1} s: {} new rows since the send",
        started.elapsed().as_millis() as f64 / 1000.0,
        fresh.len()
    ));
    for entry in &fresh {
        let (line, _) = entry_line(&entry.encode_to_vec(), &nonce.borrow(), &said, true);
        run.say(&format!("      {line}"));
    }
    let seen = rows.borrow().clone();
    let first = |pick: &dyn Fn(&RowFacts) -> bool| {
        seen.iter()
            .find(|(_, r)| r.seq > last_seq && pick(r))
            .map(|(at, _)| *at)
    };
    run.say(&format!(
        "summary: echo after {:?} s; first bot text row after {:?} s; first row with message.voice_memo true after {:?} s; bot text rows {}, of them voice memos {}; relation of the bot's texts to the test sentence {:?}; reply_preview frames {}",
        first(&|r| r.mine),
        first(&|r| r.bot_text),
        first(&|r| r.voice_memo),
        seen.iter().filter(|(_, r)| r.seq > last_seq && r.bot_text).count(),
        seen.iter().filter(|(_, r)| r.seq > last_seq && r.voice_memo).count(),
        seen.iter()
            .filter(|(_, r)| r.seq > last_seq && r.bot_text)
            .map(|(_, r)| r.relation)
            .collect::<Vec<_>>(),
        previews.get()
    ));
    // Leave the unread mark as it was: only a chat that was read before is marked read again.
    match unread_before.get() {
        Some(0) => {
            let marked = Chats::new(session).mark_read(&target.agent_id).await;
            run.say(&format!(
                "mark read (the chat had no unread rows before): {}",
                match &marked {
                    Ok(()) => "ok".to_owned(),
                    Err(e) => describe(e),
                }
            ));
        }
        other => run.say(&format!(
            "not marked read (unread before the send: {other:?})"
        )),
    }
    run.guard()?;
    run.say("say: ok");
    Ok(())
}

/// `memo-tts`: the desktop's request for a voice memo, measured.
pub async fn memo_tts(
    session: &Sess<'_>,
    run: &Run,
    text: &str,
    bot_voice: bool,
    timestamps: bool,
    save: Option<&std::path::Path>,
) -> Result<(), String> {
    run.begin("6-memo-tts")?;
    run.guard()?;
    let target = target(session, run).await?;
    let voice_id = if bot_voice {
        target.voice_id.clone().filter(|v| !v.is_empty())
    } else {
        None
    };
    run.spend("memo_tts", MAX_MEMO_TTS)?;
    let request = pb::TextToSpeechRequest {
        text: text.trim().to_owned(),
        voice_id: voice_id.clone(),
        language: None,
        speed: None,
        with_timestamps: Some(timestamps),
    };
    run.say(&format!(
        "TextToSpeech: {} characters ({} bytes), with_timestamps {timestamps}, voice_id {}",
        text.trim().chars().count(),
        text.trim().len(),
        match (&voice_id, bot_voice) {
            (Some(v), _) => format!("the target bot's ({})", show(Some(v))),
            (None, true) => "wanted, but the bot has none: unset".to_owned(),
            (None, false) => "unset".to_owned(),
        }
    ));
    let started = Instant::now();
    let mut lease = with_timeout(
        Duration::from_secs(60),
        session.unary_open(
            pb::ai_service::TEXT_TO_SPEECH,
            &request,
            &CallOpts {
                timeout: Some(Duration::from_secs(60)),
                ..CallOpts::default()
            },
        ),
    )
    .await
    .map_err(|_| "TextToSpeech: no answer within 60 s".to_owned())?
    .map_err(|e| {
        let text = format!(
            "TextToSpeech: {} after {} ms",
            describe(&e),
            started.elapsed().as_millis()
        );
        run.say(&text);
        let _ = run.guard();
        text
    })?;
    let head_ms = started.elapsed().as_millis();
    let mut body = Vec::new();
    // (milliseconds since the request, bytes so far) at every read.
    let mut arrivals: Vec<(u64, usize)> = Vec::new();
    loop {
        let piece = lease.fill().await.map_err(|e| describe(&e))?;
        let n = piece.len();
        if n == 0 {
            break;
        }
        if body.len() + n > 16 * 1024 * 1024 {
            return Err("the clip is larger than 16 MiB".into());
        }
        body.extend_from_slice(piece);
        lease.consume(n);
        arrivals.push((started.elapsed().as_millis(), body.len()));
    }
    drop(lease);
    let total_ms = started.elapsed().as_millis();
    let resp = pb::TextToSpeechResponse::decode(body.as_slice())
        .map_err(|_| "the answer does not decode")?;
    let (what, _) = crate::live_voice::describe_clip(&resp.audio);
    // Is the audio the first member of the message (a station can then decode while it reads)?
    let top = fields(&body).unwrap_or_default();
    let order: Vec<u32> = {
        let mut seen = Vec::new();
        for (n, _) in &top {
            if seen.last() != Some(n) {
                seen.push(*n);
            }
        }
        seen
    };
    let at_share = |share: f64| {
        let want = (body.len() as f64 * share) as usize;
        arrivals
            .iter()
            .find(|(_, bytes)| *bytes >= want)
            .map_or(0, |(ms, _)| *ms)
    };
    run.say(&format!(
        "answer: head after {head_ms} ms; body {} bytes in {} reads, first read at {} ms, 25 % at {} ms, 50 % at {} ms, 75 % at {} ms, complete at {total_ms} ms",
        body.len(),
        arrivals.len(),
        arrivals.first().map_or(0, |a| a.0),
        at_share(0.25),
        at_share(0.5),
        at_share(0.75),
    ));
    // (what a fast reader saw arrive, per 100 ms since the request: bytes, and reads)
    let mut slots: Vec<(usize, usize)> = Vec::new();
    let mut before = 0usize;
    for &(ms, bytes) in &arrivals {
        let at = (ms / 100) as usize;
        if slots.len() <= at {
            slots.resize(at + 1, (0, 0));
        }
        slots[at].0 += bytes - before;
        slots[at].1 += 1;
        before = bytes;
    }
    let first = slots.iter().position(|s| s.0 > 0).unwrap_or(0);
    run.say(&format!(
        "arrival per 100 ms from {} ms on (bytes/reads): {}",
        first * 100,
        slots[first..]
            .iter()
            .map(|(b, r)| format!("{b}/{r}"))
            .collect::<Vec<_>>()
            .join(" ")
    ));
    let gaps: Vec<u64> = arrivals.windows(2).map(|w| w[1].0 - w[0].0).collect();
    run.say(&format!(
        "reads: {} of {} B on average; the longest pause between two reads {} ms",
        arrivals.len(),
        body.len() / arrivals.len().max(1),
        gaps.iter().max().copied().unwrap_or(0)
    ));
    run.say(&format!(
        "message: members in wire order {order:?} (1 audio, 2 mime_type, 3 synthesis_time_ms, 4 char_start_ms, 5 char_end_ms); mime_type {:?}; synthesis_time_ms {}; char_start_ms x{}, char_end_ms x{} (text: {} chars); last char ends at {:?} ms; everything but the audio: {} bytes",
        resp.mime_type,
        resp.synthesis_time_ms,
        resp.char_start_ms.len(),
        resp.char_end_ms.len(),
        text.trim().chars().count(),
        resp.char_end_ms.last(),
        body.len() - resp.audio.len()
    ));
    run.say(&format!("clip: {} bytes: {what}", resp.audio.len()));
    if let Some(path) = save {
        std::fs::write(path, &resp.audio).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    run.guard()?;
    if resp.audio.is_empty() {
        return Err("the answer holds no audio".into());
    }
    run.say("memo-tts: ok");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skeleton_keeps_no_content() {
        let doc: Value = serde_json::from_str(
            r#"{"kind":"send-message","id":"abc-123","timestampMs":1765240001000,
                "message":{"type":"text","content":"Hello there","voice_memo":true}}"#,
        )
        .unwrap();
        let text = skeleton(&doc, "").to_string();
        assert!(text.contains(r#""kind":"send-message""#), "{text}");
        assert!(text.contains(r#""voice_memo":true"#), "{text}");
        assert!(text.contains(r#""content":"<11 chars>""#), "{text}");
        assert!(!text.contains("Hello") && !text.contains("abc-123") && !text.contains("1765"));
    }

    #[test]
    fn replies_are_compared_without_punctuation() {
        assert_eq!(plain("Hello, from a Test."), plain("hello from a test"));
    }
}
