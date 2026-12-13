//! Chats: bots, sessions, transcripts, the watch stream, sending, the scripted bot.

mod common;

use std::time::Duration;

use common::*;
use fakegrok::chats::ReplyScript;
use fakegrok::sim::{Profile, ServerStream, SimDevice, StreamItem, Transport};
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::grok_bot_service as svc;
use grokpb::aiserver::v1::grok_bot_transcript_watch_frame::Frame;
use grokpb::connect::Code;
use serde_json::{json, Value};

const MAIN: &str = "bot_main_0001";

fn send_request(text: &str) -> pb::SendGrokBotUserMessageRequest {
    pb::SendGrokBotUserMessageRequest {
        agent_id: MAIN.into(),
        message_id: uuid::Uuid::new_v4().to_string(),
        text: text.into(),
        sent_at_ms: fakegrok::state::host_now_ms(),
        source: pb::GrokBotClientSurface::Desktop as i32,
        initiator: pb::GrokBotUserMessageInitiator::User as i32,
        send_source: pb::GrokBotSendSource::Chat as i32,
        ..Default::default()
    }
}

async fn send(d: &SimDevice, req: &pb::SendGrokBotUserMessageRequest) -> pb::SendGrokBotUserMessageResponse {
    d.call(Profile::User, svc::SEND_GROK_BOT_USER_MESSAGE, req).await.expect("send")
}

async fn list(d: &SimDevice, req: pb::ListGrokBotTranscriptEntriesRequest) -> pb::ListGrokBotTranscriptEntriesResponse {
    d.call(Profile::User, svc::LIST_GROK_BOT_TRANSCRIPT_ENTRIES, &req).await.expect("list")
}

async fn watch(d: &SimDevice, generation: u32, after: u64, inline_max: u32) -> ServerStream<pb::GrokBotTranscriptWatchFrame> {
    let req = pb::WatchGrokBotTranscriptsRequest {
        cursors: vec![pb::GrokBotTranscriptCursor { agent_id: MAIN.into(), generation, after_updated_seq: after, session_id: String::new() }],
        include_unlisted_agents: Some(true),
        inline_body_max_bytes: inline_max,
        accept_reply_previews: Some(true),
    };
    d.stream(Profile::User, svc::WATCH_GROK_BOT_TRANSCRIPTS, &req).await.expect("watch")
}

fn body(entry: &pb::GrokBotTranscriptEntry) -> Value {
    serde_json::from_slice(entry.body.as_deref().expect("inline body")).expect("JSON body")
}

/// Reads frames until `stop` accepts one; returns everything read (heartbeats dropped).
async fn collect(stream: &mut ServerStream<pb::GrokBotTranscriptWatchFrame>, mut stop: impl FnMut(&Frame) -> bool) -> Vec<Frame> {
    let mut out = Vec::new();
    loop {
        let frame = stream.message(T).await.frame.expect("frame set");
        if matches!(frame, Frame::Heartbeat(_)) {
            continue;
        }
        let done = stop(&frame);
        out.push(frame);
        if done {
            return out;
        }
    }
}

#[tokio::test]
async fn bots_statuses_and_sessions() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let agents: pb::ListGrokBotAgentsResponse =
        d.call(Profile::User, svc::LIST_GROK_BOT_AGENTS, &pb::ListGrokBotAgentsRequest { include_team_agents: Some(true), ..Default::default() }).await.unwrap();
    assert_eq!(agents.agents.len(), 3);
    let main = &agents.agents[0];
    assert_eq!((main.agent_id.as_str(), main.name.as_str(), main.harness.as_str()), (MAIN, "Grok", "temporal"));
    assert_eq!((main.voice_id.as_deref(), main.voice_language.as_deref()), (Some("ara"), Some("auto")));
    assert_eq!(agents.agents[2].harness, "", "a box-harness bot");

    let ids: Vec<String> = agents.agents.iter().map(|a| a.agent_id.clone()).collect();
    let statuses: pb::ListGrokBotAgentStatusesResponse =
        d.call(Profile::User, svc::LIST_GROK_BOT_AGENT_STATUSES, &pb::ListGrokBotAgentStatusesRequest { agent_ids: ids[..2].to_vec() }).await.unwrap();
    assert_eq!(statuses.statuses.len(), 2);
    assert!(!statuses.statuses[0].is_running);
    assert!(statuses.statuses[0].client.as_ref().unwrap().last_message_preview.as_deref().unwrap().starts_with("I can chat"));

    let sessions: pb::ListGrokBotAgentSessionsResponse =
        d.call(Profile::User, svc::LIST_GROK_BOT_AGENT_SESSIONS, &pb::ListGrokBotAgentSessionsRequest { agent_id: MAIN.into() }).await.unwrap();
    assert_eq!(sessions.sessions.len(), 2);
    assert_eq!((sessions.sessions[0].session_id.as_str(), sessions.sessions[0].kind), ("", pb::GrokBotAgentSessionKind::Main as i32));
    assert_eq!(sessions.sessions[1].kind, pb::GrokBotAgentSessionKind::Dm as i32);

    let settings: pb::GetGrokBotUserRuntimeSettingsResponse =
        d.call(Profile::User, svc::GET_GROK_BOT_USER_RUNTIME_SETTINGS, &pb::GetGrokBotUserRuntimeSettingsRequest::default()).await.unwrap();
    assert_eq!(settings.settings.unwrap().main_agent_id.as_deref(), Some(MAIN));
    let ensured: pb::EnsureGrokBotDefaultMainAgentResponse =
        d.call(Profile::User, svc::ENSURE_GROK_BOT_DEFAULT_MAIN_AGENT, &pb::EnsureGrokBotDefaultMainAgentRequest {}).await.unwrap();
    assert_eq!(ensured.agent_id, MAIN);

    let err = d
        .call::<_, pb::ListGrokBotAgentSessionsResponse>(Profile::User, svc::LIST_GROK_BOT_AGENT_SESSIONS, &pb::ListGrokBotAgentSessionsRequest { agent_id: "nope".into() })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::NotFound);
    assert_clean(&fake);
}

#[tokio::test]
async fn history_pages() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let page = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 10, ..Default::default() }).await;
    assert_eq!(page.generation, 1);
    assert_eq!(page.entries.iter().map(|e| e.seq).collect::<Vec<_>>(), [3, 2, 1], "newest first within a page (what the desktop expects)");
    assert_eq!(page.next_before_seq, None);
    assert_eq!(page.entries.iter().map(|e| e.entry_kind.as_str()).collect::<Vec<_>>(), ["send-message", "message", "notice"]);
    let user = body(&page.entries[1]);
    assert_eq!((user["kind"].as_str(), user["role"].as_str(), user["content"].as_str()), (Some("message"), Some("user"), Some("What can you do?")));
    assert_eq!(body(&page.entries[0])["message"]["type"], "text");
    assert_eq!(body(&page.entries[2])["id"].as_str(), page.entries[2].entry_id.as_deref());

    // The newest page first, then older ones through next_before_seq.
    let newest = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 2, ..Default::default() }).await;
    assert_eq!(newest.entries.iter().map(|e| e.seq).collect::<Vec<_>>(), [3, 2]);
    assert_eq!(newest.next_before_seq, Some(2));
    let older = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 2, before_seq: newest.next_before_seq, ..Default::default() }).await;
    assert_eq!(older.entries.iter().map(|e| e.seq).collect::<Vec<_>>(), [1]);
    assert_eq!(older.next_before_seq, None);
    // Re-reading a single row, as the desktop does.
    let one = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 1, before_seq: Some(3), ..Default::default() }).await;
    assert_eq!(one.entries.iter().map(|e| e.seq).collect::<Vec<_>>(), [2]);
    // An empty chat.
    let empty = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: "bot_research_0002".into(), limit: 10, ..Default::default() }).await;
    assert!(empty.entries.is_empty());
}

#[tokio::test]
async fn streamed_reply_over_the_watch_stream() {
    let fake = start_with(json!({"reply_delay_ms": 60, "reply_chunk_delay_ms": 15})).await;
    let d = logged_in(&fake).await;
    let mut stream = watch(&d, 1, 0, 8192).await;

    // connected, a state snapshot, then the replay of the three history rows.
    let first = collect(&mut stream, |f| matches!(f, Frame::Rows(_))).await;
    assert!(matches!(&first[0], Frame::Connected(c) if c.absolute_lifetime_ms > 0 && !c.stream_id.is_empty()));
    assert!(matches!(&first[1], Frame::AgentState(s) if s.snapshot && s.live.len() == 3));
    let Frame::Rows(replay) = &first[2] else { panic!("{first:?}") };
    assert!(replay.replay);
    assert_eq!(replay.entries.iter().map(|e| e.updated_seq).collect::<Vec<_>>(), [1, 2, 3]);

    fake.script_reply(MAIN, ReplyScript { text: Some("The answer is **42**, as it has always been and will be.".into()), ..Default::default() });
    let req = send_request("What is the answer?");
    let resp = send(&d, &req).await;
    assert!(resp.dispatched);
    assert_eq!(resp.delivery, pb::GrokBotUserMessageDelivery::AcceptedTemporal as i32);
    assert_eq!(resp.mode, pb::GrokBotTemporalHarnessMode::Live as i32);

    // Everything up to the state frame that says the bot is idle again with an unread reply.
    let frames = collect(&mut stream, |f| matches!(f, Frame::AgentState(s) if !s.live[0].is_running && !s.client.is_empty())).await;
    let mut kinds = Vec::new();
    let mut previews = Vec::new();
    let mut rows = Vec::new();
    for f in &frames {
        match f {
            Frame::Rows(r) => {
                assert!(!r.replay);
                assert_eq!((r.agent_id.as_str(), r.generation), (MAIN, 1));
                rows.extend(r.entries.iter().cloned());
                kinds.push("rows");
            }
            Frame::AgentState(s) => kinds.push(if s.live[0].is_composing_message { "composing" } else if s.live[0].is_running { "running" } else { "idle" }),
            Frame::ReplyPreview(p) => {
                previews.push(p.clone());
                if kinds.last() != Some(&"preview") {
                    kinds.push("preview");
                }
            }
            other => panic!("unexpected frame {other:?}"),
        }
    }
    assert_eq!(kinds, ["rows", "running", "composing", "preview", "rows", "idle"]);
    // The user's own message comes back as a row with the send's message_id as clientNonce.
    let user = body(&rows[0]);
    assert_eq!((user["role"].as_str(), user["content"].as_str(), user["clientNonce"].as_str()), (Some("user"), Some("What is the answer?"), Some(req.message_id.as_str())));
    // Previews grow, share the entry id of the final row, and never hold the whole text.
    assert!(previews.len() >= 2);
    for pair in previews.windows(2) {
        assert!(pair[1].seq > pair[0].seq && pair[1].text.starts_with(&pair[0].text) && pair[1].text.len() > pair[0].text.len());
    }
    let reply = body(&rows[1]);
    assert_eq!(reply["kind"], "send-message");
    assert_eq!(reply["message"]["content"], "The answer is **42**, as it has always been and will be.");
    assert!(reply.get("streaming").is_none());
    assert_eq!(previews[0].entry_id.as_str(), rows[1].entry_id.as_deref().unwrap());
    assert_eq!((rows[0].seq, rows[1].seq), (4, 5));
    let Frame::AgentState(last) = frames.last().unwrap() else { unreachable!() };
    assert_eq!(last.client[0].unread_count, 1);
    assert!(last.client[0].last_message_preview.as_deref().unwrap().starts_with("The answer is"));

    // Marking the chat read is announced too.
    let _: pb::SetGrokBotAgentClientStateResponse = d
        .call(Profile::User, svc::SET_GROK_BOT_AGENT_CLIENT_STATE, &pb::SetGrokBotAgentClientStateRequest { agent_id: MAIN.into(), mark_read: Some(true), ..Default::default() })
        .await
        .unwrap();
    let frames = collect(&mut stream, |f| matches!(f, Frame::AgentState(_))).await;
    assert!(matches!(frames.last(), Some(Frame::AgentState(s)) if s.client[0].unread_count == 0));
    assert_eq!(fake.sent_messages()[0]["text"], "What is the answer?");
    assert_clean(&fake);
}

#[tokio::test]
async fn reply_by_polling_and_reconnect_with_cursor() {
    let fake = start_with(json!({"reply_delay_ms": 80, "reply_previews": false})).await;
    let d = logged_in(&fake).await;
    let before = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 10, ..Default::default() }).await;
    let cursor = before.entries.iter().map(|e| e.updated_seq).max().unwrap();

    send(&d, &send_request("ping")).await;
    // Poll the status until the bot is done; no long-lived connection needed.
    let status_req = pb::ListGrokBotAgentStatusesRequest { agent_ids: vec![MAIN.into()] };
    let mut saw_running = false;
    for _ in 0..200 {
        let s: pb::ListGrokBotAgentStatusesResponse = d.call(Profile::User, svc::LIST_GROK_BOT_AGENT_STATUSES, &status_req).await.unwrap();
        saw_running |= s.statuses[0].is_running;
        if saw_running && !s.statuses[0].is_running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(saw_running);
    let after = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 2, ..Default::default() }).await;
    assert_eq!(body(&after.entries[0])["message"]["content"], "You said: ping", "the default bot echoes");

    // A watch that starts from the old cursor replays exactly the two new rows.
    let mut stream = watch(&d, 1, cursor, 0).await;
    let frames = collect(&mut stream, |f| matches!(f, Frame::Rows(_))).await;
    let Some(Frame::Rows(replay)) = frames.last() else { unreachable!() };
    assert!(replay.replay);
    assert_eq!(replay.entries.iter().map(|e| e.seq).collect::<Vec<_>>(), [4, 5]);
    // A cursor from the future cannot be served.
    let mut stream = watch(&d, 1, 9999, 0).await;
    let frames = collect(&mut stream, |f| matches!(f, Frame::CursorTooOld(_))).await;
    assert!(matches!(frames.last(), Some(Frame::CursorTooOld(c)) if c.generation == 1));
}

#[tokio::test]
async fn duplicates_status_refusal_and_validation() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let req = send_request("once");
    assert!(send(&d, &req).await.dispatched);
    // A retry with the same message_id is recognised.
    let again = send(&d, &req).await;
    assert_eq!((again.dispatched, again.delivery), (false, pb::GrokBotUserMessageDelivery::Duplicate as i32));
    assert_eq!(fake.sent_messages().len(), 1);

    let status = |message_id: String| {
        let d = &d;
        async move {
            d.call::<_, pb::GetGrokBotSendStatusResponse>(
                Profile::User,
                svc::GET_GROK_BOT_SEND_STATUS,
                &pb::GetGrokBotSendStatusRequest { agent_id: MAIN.into(), message_id, ..Default::default() },
            )
            .await
            .unwrap()
        }
    };
    let known = status(req.message_id.clone()).await;
    assert_eq!(known.status, pb::GrokBotSendStatus::Accepted as i32);
    assert!(known.echo_entry_id.is_some() && known.accepted_at_ms.is_some());
    assert_eq!(status(uuid::Uuid::new_v4().to_string()).await.status, pb::GrokBotSendStatus::NotFound as i32);

    fake.script_reply(MAIN, ReplyScript { refuse_code: Some("usage_limit".into()), refuse_message: Some("Out of credits.".into()), ..Default::default() });
    let refused = send(&d, &send_request("please")).await;
    assert_eq!(refused.delivery, pb::GrokBotUserMessageDelivery::Refused as i32);
    assert_eq!(refused.refusal.unwrap().message, "Out of credits.");

    let call = |req: pb::SendGrokBotUserMessageRequest| {
        let d = &d;
        async move { d.call::<_, pb::SendGrokBotUserMessageResponse>(Profile::User, svc::SEND_GROK_BOT_USER_MESSAGE, &req).await }
    };
    assert_eq!(call(pb::SendGrokBotUserMessageRequest { text: "x".repeat(20_000), ..send_request("") }).await.unwrap_err().code, Code::InvalidArgument);
    assert_eq!(call(pb::SendGrokBotUserMessageRequest { agent_id: "nope".into(), ..send_request("hi") }).await.unwrap_err().code, Code::NotFound);
    assert_eq!(call(pb::SendGrokBotUserMessageRequest { session_id: "nope".into(), ..send_request("hi") }).await.unwrap_err().code, Code::NotFound);
    fake.clear_violations();
    // The fields of the minimal request are checked.
    // `initiator` and `send_source` may stay unset (the desktop does not set them for a typed
    // message); `source` is always set by it.
    call(pb::SendGrokBotUserMessageRequest { source: 0, initiator: 0, send_source: 0, ..send_request("sloppy") }).await.unwrap();
    assert_eq!(rules(&fake), ["send/source"]);
    fake.clear_violations();
    call(pb::SendGrokBotUserMessageRequest { initiator: 7, ..send_request("odd") }).await.unwrap();
    assert_eq!(rules(&fake), ["send/initiator"]);
}

#[tokio::test]
async fn failed_turn_interrupt_and_fresh_conversation() {
    let fake = start_with(json!({"reply_delay_ms": 30})).await;
    let d = logged_in(&fake).await;
    let mut stream = watch(&d, 1, 3, 0).await;

    fake.script_reply(MAIN, ReplyScript { fail_code: Some(pb::GrokBotTurnFailureCode::UsageLimit as i32), fail_summary: Some("Usage limit reached.".into()), ..Default::default() });
    send(&d, &send_request("fail please")).await;
    let frames = collect(&mut stream, |f| matches!(f, Frame::TurnFailed(_))).await;
    assert!(matches!(frames.last(), Some(Frame::TurnFailed(t)) if t.code == 3 && t.summary == "Usage limit reached."));

    // A long turn is interrupted.
    fake.script_reply(MAIN, ReplyScript { delay_ms: Some(5000), ..Default::default() });
    send(&d, &send_request("think long")).await;
    collect(&mut stream, |f| matches!(f, Frame::AgentState(s) if s.live[0].is_running)).await;
    let stop = pb::InterruptGrokBotAgentRunRequest { agent_id: MAIN.into(), reason: "user_interrupt".into(), session_id: None };
    let r: pb::InterruptGrokBotAgentRunResponse = d.call(Profile::User, svc::INTERRUPT_GROK_BOT_AGENT_RUN, &stop).await.unwrap();
    assert!(r.had_active_run);
    collect(&mut stream, |f| matches!(f, Frame::AgentState(s) if !s.live[0].is_running)).await;
    let r: pb::InterruptGrokBotAgentRunResponse = d.call(Profile::User, svc::INTERRUPT_GROK_BOT_AGENT_RUN, &stop).await.unwrap();
    assert!(!r.had_active_run);

    // A fresh conversation raises the generation; watchers are told.
    let _: pb::StartFreshGrokBotConversationResponse = d
        .call(Profile::User, svc::START_FRESH_GROK_BOT_CONVERSATION, &pb::StartFreshGrokBotConversationRequest { agent_id: MAIN.into(), session_id: None })
        .await
        .unwrap();
    let frames = collect(&mut stream, |f| matches!(f, Frame::Cleared(_))).await;
    assert!(matches!(frames.last(), Some(Frame::Cleared(c)) if c.new_generation == 2));
    let page = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 10, ..Default::default() }).await;
    assert_eq!((page.generation, page.entries.len()), (2, 0));
    // A client that reconnects with the old generation learns about it first.
    let mut late = watch(&d, 1, 5, 0).await;
    let frames = collect(&mut late, |f| matches!(f, Frame::Cleared(_))).await;
    assert!(matches!(frames.last(), Some(Frame::Cleared(c)) if c.new_generation == 2));
}

#[tokio::test]
async fn long_rows_come_omitted_or_as_blobs() {
    let fake = start_with(json!({"reply_delay_ms": 10, "reply_previews": false, "blob_threshold_bytes": 4000})).await;
    let d = logged_in(&fake).await;
    // A watcher with a small inline limit, as recommended for the device.
    let mut stream = watch(&d, 1, 3, 512).await;
    fake.script_reply(MAIN, ReplyScript { long_chars: Some(2000), extra_rows: vec![json!({"kind": "tool-call", "name": "Shell"})], ..Default::default() });
    send(&d, &send_request("long one")).await;
    let frames = collect(&mut stream, |f| matches!(f, Frame::Rows(r) if r.entries.iter().any(|e| e.body_omitted))).await;
    let Some(Frame::Rows(rows)) = frames.last() else { unreachable!() };
    let omitted = &rows.entries[0];
    assert!(omitted.body.is_none() && omitted.blob_hash.is_none(), "exactly one of body, blob_hash, body_omitted");
    // Rows of kinds the device does not render arrive too.
    assert!(frames.iter().any(|f| matches!(f, Frame::Rows(r) if r.entries[0].entry_kind == "tool-call")));
    // The device re-reads that row.
    let one = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 1, before_seq: Some(omitted.seq + 1), ..Default::default() }).await;
    assert_eq!(body(&one.entries[0])["message"]["content"].as_str().unwrap().len(), 2000);

    // Above the blob threshold a listed row is a blob with a presigned URL.
    fake.say(MAIN, "", ReplyScript { long_chars: Some(6000), ..Default::default() }).unwrap();
    fake.inner.wait_for(T, |st| (st.chats.agents[0].agent.agent_id == MAIN && fake_reply_count(st) >= 2).then_some(())).await.expect("second reply");
    let page = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: MAIN.into(), limit: 1, ..Default::default() }).await;
    let entry = &page.entries[0];
    assert!(entry.body.is_none() && !entry.body_omitted);
    let hash = entry.blob_hash.clone().expect("blob hash");
    let presigned: pb::PresignSandBoxStoreReadsResponse = d
        .call(Profile::User, svc::PRESIGN_SAND_BOX_STORE_READS, &pb::PresignSandBoxStoreReadsRequest { rel_paths: vec![format!("blobs/{hash}")] })
        .await
        .unwrap();
    let url = &presigned.instructions[0].url;
    assert!(url.starts_with(&fake.urls().api));
    // A plain GET, without any client header.
    let blob = Transport::new(&fake.urls().api, Some(fake.ca_der())).unwrap().send("GET", url.strip_prefix(&fake.urls().api).unwrap(), &[], Vec::new()).await.unwrap();
    assert_eq!(blob.status, 200);
    assert_eq!(blob.json()["message"]["content"].as_str().unwrap().len(), 6000);
}

fn fake_reply_count(st: &fakegrok::state::State) -> usize {
    st.chats.chats.get(&(MAIN.to_owned(), String::new())).map_or(0, |c| c.rows.iter().filter(|r| r.entry_kind == "send-message").count()) - 1
}

#[tokio::test]
async fn streaming_row_variant_and_stream_endings() {
    let fake = start_with(json!({"reply_delay_ms": 10, "reply_streaming_row": true, "reply_previews": false, "transcript_heartbeat_ms": 50})).await;
    let d = logged_in(&fake).await;
    let mut stream = watch(&d, 1, 3, 0).await;
    send(&d, &send_request("hi")).await;
    // The reply row first appears with "streaming": true and no content, then is updated in
    // place: same seq and entry id, higher updated_seq.
    let frames = collect(&mut stream, |f| matches!(f, Frame::Rows(r) if r.entries[0].entry_kind == "send-message" && body(&r.entries[0]).get("streaming").is_none())).await;
    let replies: Vec<&pb::GrokBotTranscriptEntry> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::Rows(r) if r.entries[0].entry_kind == "send-message" => Some(&r.entries[0]),
            _ => None,
        })
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(body(replies[0])["streaming"], true);
    assert_eq!(body(replies[0])["message"]["content"], "");
    assert_eq!((replies[0].seq, &replies[0].entry_id), (replies[1].seq, &replies[1].entry_id));
    assert!(replies[1].updated_seq > replies[0].updated_seq);

    // Heartbeats while idle.
    loop {
        if let Some(Frame::Heartbeat(h)) = stream.message(T).await.frame {
            assert!(h.server_time_ms > 0);
            break;
        }
    }
    // The backend restarts.
    fake.drop_transcript_watch(true);
    loop {
        match stream.next(T).await {
            StreamItem::Message(_) => {}
            StreamItem::End(end) => {
                assert_eq!(end.error.unwrap().code, Code::Unavailable);
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    // The stream's own lifetime: a clean end.
    fake.update_config(json!({"transcript_lifetime_ms": 150})).unwrap();
    let mut short = watch(&d, 1, 99, 0).await;
    loop {
        match short.next(T).await {
            StreamItem::Message(m) => {
                if let Some(Frame::Connected(c)) = m.frame {
                    assert_eq!(c.absolute_lifetime_ms, 150);
                }
            }
            StreamItem::End(end) => {
                assert!(end.error.is_none());
                break;
            }
            other => panic!("{other:?}"),
        }
    }
}

/// What the desktop does at start-up (ground truth §4.1): a watch without cursors whose
/// `agent_state` snapshot is the roster's unread / preview / live state, then live frames for
/// every bot.
#[tokio::test]
async fn cursorless_watch_gives_the_roster_state() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    fake.seed_chats(
        serde_json::from_value(json!({
            "reset": true, "main_agent_id": "bot_a",
            "agents": [
                {"agent_id": "bot_a", "name": "A", "title": "Main", "role": "main", "avatar_shape": "blob", "avatar_color": "violet"},
                {"agent_id": "bot_b", "name": "B", "title": "Other", "avatar_shape": "hex", "avatar_color": "lemon",
                 "avatar_url": "https://example.invalid/b.png", "avatar_version": "7",
                 "unread_count": 3, "last_message_preview": "three new", "last_activity_at_ms": 1_765_000_000_000i64,
                 "sessions": [{"session_id": "sess_slack", "kind": 3}],
                 "rows": [{"body": {"kind": "message", "role": "user", "content": "hi"}},
                          {"body": {"kind": "send-message", "message": {"type": "text", "content": "three new"}}},
                          {"session_id": "sess_slack", "body": {"kind": "notice", "text": "in a thread"}}]},
            ],
        }))
        .unwrap(),
    )
    .unwrap();
    let agents: pb::ListGrokBotAgentsResponse = d.call(Profile::User, svc::LIST_GROK_BOT_AGENTS, &pb::ListGrokBotAgentsRequest::default()).await.unwrap();
    assert_eq!(agents.agents.iter().map(|a| a.agent_id.as_str()).collect::<Vec<_>>(), ["bot_a", "bot_b"]);
    let b = &agents.agents[1];
    assert_eq!((b.avatar_shape.as_str(), b.avatar_color.as_str(), b.avatar_version.as_deref()), ("hex", "lemon", Some("7")));
    assert_eq!((b.harness.as_str(), b.role.as_str()), ("temporal", "specialist"));
    // As in production: a presigned URL of about 1.9 kB, signed anew in every listing.
    let url = b.avatar_url.clone().unwrap();
    assert!(url.starts_with("https://example.invalid/b.png?X-Amz-Algorithm=") && url.contains("&X-Amz-Signature="), "{url}");
    assert!((1700..2100).contains(&url.len()), "{}", url.len());
    let again: pb::ListGrokBotAgentsResponse = d.call(Profile::User, svc::LIST_GROK_BOT_AGENTS, &pb::ListGrokBotAgentsRequest::default()).await.unwrap();
    let second = again.agents[1].avatar_url.clone().unwrap();
    assert_ne!(second, url);
    assert_eq!(second.split('?').next(), url.split('?').next());
    let page = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: "bot_b".into(), limit: 10, ..Default::default() }).await;
    assert_eq!(page.entries.len(), 2, "the main session's rows");
    let thread = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: "bot_b".into(), session_id: "sess_slack".into(), limit: 10, ..Default::default() }).await;
    assert_eq!(body(&thread.entries[0])["text"], "in a thread");

    let req = pb::WatchGrokBotTranscriptsRequest { cursors: Vec::new(), include_unlisted_agents: Some(true), inline_body_max_bytes: 262_144, accept_reply_previews: Some(true) };
    let mut stream: ServerStream<pb::GrokBotTranscriptWatchFrame> = d.stream(Profile::User, svc::WATCH_GROK_BOT_TRANSCRIPTS, &req).await.expect("watch");
    let first = collect(&mut stream, |f| matches!(f, Frame::AgentState(_))).await;
    assert!(matches!(first[0], Frame::Connected(_)));
    let Frame::AgentState(snapshot) = first.last().unwrap() else { unreachable!() };
    assert!(snapshot.snapshot);
    assert_eq!(snapshot.live.iter().map(|l| l.agent_id.as_str()).collect::<Vec<_>>(), ["bot_a", "bot_b"]);
    let client_b = snapshot.client.iter().find(|c| c.unread_count == 3).expect("the unread bot's client state");
    assert_eq!((client_b.last_message_preview.as_deref(), client_b.last_activity_at_ms), (Some("three new"), Some(1_765_000_000_000)));

    // Live state with an activity (what the desktop turns into "Jotting it down").
    fake.set_live_state(serde_json::from_value(json!({"agent_id": "bot_b", "is_running": true, "activity_kind": "tool", "activity_tool": "Shell", "activity_detail": "ls"})).unwrap())
        .unwrap();
    let frames = collect(&mut stream, |f| matches!(f, Frame::AgentState(_))).await;
    let Frame::AgentState(state) = frames.last().unwrap() else { unreachable!() };
    let live = &state.live[0];
    assert_eq!((live.agent_id.as_str(), live.is_running, live.is_composing_message), ("bot_b", true, false));
    let activity = live.activity.as_ref().unwrap();
    assert_eq!((activity.kind.as_str(), activity.tool.as_str(), activity.detail.as_str()), ("tool", "Shell", "ls"));
    assert!(fake.set_live_state(serde_json::from_value(json!({"agent_id": "nope"})).unwrap()).is_err());

    // Marking read reaches the stream as client state; a reply in an unwatched chat does not
    // send rows, only state.
    let _: pb::SetGrokBotAgentClientStateResponse = d
        .call(Profile::User, svc::SET_GROK_BOT_AGENT_CLIENT_STATE, &pb::SetGrokBotAgentClientStateRequest { agent_id: "bot_b".into(), mark_read: Some(true), ..Default::default() })
        .await
        .unwrap();
    let frames = collect(&mut stream, |f| matches!(f, Frame::AgentState(s) if s.client.iter().any(|c| c.agent_id == "bot_b" && c.unread_count == 0))).await;
    assert!(frames.iter().all(|f| !matches!(f, Frame::Rows(_))));
    assert_clean(&fake);

    // A watch that names nothing at all is still a mistake.
    let req = pb::WatchGrokBotTranscriptsRequest { cursors: Vec::new(), include_unlisted_agents: None, inline_body_max_bytes: 0, accept_reply_previews: None };
    let _stream: ServerStream<pb::GrokBotTranscriptWatchFrame> = d.stream(Profile::User, svc::WATCH_GROK_BOT_TRANSCRIPTS, &req).await.expect("watch");
    assert_eq!(rules(&fake), ["transcripts/cursors"]);
}

/// The desktop's page convention: ask for N + 1, newest first; "more than N" = older rows exist.
#[tokio::test]
async fn pages_are_newest_first_and_large_limits_are_served() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let rows: Vec<Value> = (1..=600).map(|i| json!({"body": {"kind": "message", "role": "user", "content": format!("row {i}")}})).collect();
    fake.seed_chats(serde_json::from_value(json!({"reset": true, "agents": [{"agent_id": "bot_big", "name": "Big", "title": "t", "rows": rows}]})).unwrap()).unwrap();
    let page = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: "bot_big".into(), limit: 501, ..Default::default() }).await;
    assert_eq!(page.entries.len(), 501);
    assert_eq!((page.entries[0].seq, page.entries[500].seq), (600, 100));
    assert_eq!(page.next_before_seq, Some(100));
    let rest = list(&d, pb::ListGrokBotTranscriptEntriesRequest { agent_id: "bot_big".into(), limit: 501, before_seq: Some(101), ..Default::default() }).await;
    assert_eq!((rest.entries.len(), rest.entries[0].seq, rest.next_before_seq), (100, 100, None));
    assert_clean(&fake);
}

#[tokio::test]
async fn presence_and_permission_cards() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let presence: pb::ReportGrokBotClientPresenceResponse = d
        .call(Profile::User, svc::REPORT_GROK_BOT_CLIENT_PRESENCE, &pb::ReportGrokBotClientPresenceRequest { agent_id: MAIN.into(), viewing: true, surface: "desktop".into(), ..Default::default() })
        .await
        .unwrap();
    assert!(presence.presence_ttl_ms > 0);
    assert_eq!(fake.inner.st().chats.presence[0]["viewing"], true);

    // A permission card is a send-message row; resolving it flips its status for every watcher.
    fake.say(MAIN, "", ReplyScript {
        text: Some("May I?".into()),
        extra_rows: vec![json!({"kind": "send-message", "message": {"type": "local-tool-permission",
            "ask": {"requestId": "perm_1", "status": "pending", "action": "run-command", "target": "ls /sd"}}})],
        ..Default::default()
    })
    .unwrap();
    let mut stream = watch(&d, 1, 3, 0).await;
    let frames = collect(&mut stream, |f| matches!(f, Frame::Rows(r) if r.entries.iter().any(|e| body(e)["message"]["type"] == "local-tool-permission"))).await;
    let Frame::Rows(rows) = frames.last().unwrap() else { unreachable!() };
    let card = rows.entries.iter().find(|e| body(e)["message"]["type"] == "local-tool-permission").unwrap().clone();
    let entry_id = card.entry_id.clone().unwrap();
    let resolve = |request_id: &str, resolution: i32| {
        let req = pb::ResolveGrokBotLocalToolPermissionRequest { agent_id: MAIN.into(), entry_id: entry_id.clone(), request_id: request_id.into(), resolution, session_id: None };
        let d = &d;
        async move { d.call::<_, pb::ResolveGrokBotLocalToolPermissionResponse>(Profile::User, svc::RESOLVE_GROK_BOT_LOCAL_TOOL_PERMISSION, &req).await }
    };
    assert_eq!(resolve("other", 1).await.unwrap_err().code, Code::FailedPrecondition);
    assert_eq!(resolve("perm_1", 0).await.unwrap_err().code, Code::InvalidArgument);
    assert!(resolve("perm_1", pb::GrokBotLocalToolPermissionCardResolution::AllowOnce as i32).await.unwrap().dispatched);
    let frames = collect(&mut stream, |f| matches!(f, Frame::Rows(r) if r.entries.iter().any(|e| e.seq == card.seq && body(e)["message"]["ask"]["status"] == "allowed"))).await;
    assert!(!frames.is_empty());
    assert_eq!(fake.inner.st().chats.resolutions[0]["resolution"], "allowed");
    assert_clean(&fake);
}

