//! Voice calls: minting a secret, the realtime WebSocket, server VAD turns, interruption.

mod common;

use common::*;
use fakegrok::sim::{connect_ws, BoxIo, Profile, SimDevice, Transport};
use fakegrok::speech::{beeps, parse_wav, samples_to_bytes};
use fakegrok::voice::{CallCommand, VoiceScript};
use fakegrok::Fake;
use futures_util::{SinkExt, StreamExt};
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::grok_bot_service as svc;
use grokpb::aiserver::v1::mint_sand_voice_call_secret_response::EndUserCredential;
use grokpb::b64;
use grokpb::connect::Code;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

const MAIN: &str = "bot_main_0001";
type Ws = WebSocketStream<BoxIo>;

fn server_run_request(attempt: u32) -> pb::MintSandVoiceCallSecretRequest {
    pb::MintSandVoiceCallSecretRequest {
        call_id: format!("call-{}", uuid::Uuid::new_v4()),
        agent_id: MAIN.into(),
        start_surface: pb::SandVoiceCallStartSurface::DesktopButton as i32,
        attempt: Some(attempt),
        accepts_server_run: true,
        accepts_server_run_cursor_grant: true,
        ..Default::default()
    }
}

async fn mint(d: &SimDevice, req: &pb::MintSandVoiceCallSecretRequest) -> pb::MintSandVoiceCallSecretResponse {
    d.call(Profile::User, svc::MINT_SAND_VOICE_CALL_SECRET, req).await.expect("mint")
}

fn subprotocols(m: &pb::MintSandVoiceCallSecretResponse) -> Vec<String> {
    let mut p = vec![format!("xai-client-secret.{}", m.client_secret)];
    match &m.end_user_credential {
        Some(EndUserCredential::CursorGrant(g)) => p.push(format!("xai-cursor-grant.{g}")),
        Some(EndUserCredential::XaiPartnerToken(t)) => p.push(format!("xai-partner-token.{t}")),
        None => {}
    }
    p
}

async fn dial(fake: &Fake, m: &pb::MintSandVoiceCallSecretResponse) -> Ws {
    let url = format!("{}?model={}", m.websocket_url, m.model);
    let (ws, response) = connect_ws(&url, &subprotocols(m), Some(fake.ca_der())).await.expect("dial");
    // The emulator selects the first offered subprotocol by default.
    assert!(response.headers().get("sec-websocket-protocol").unwrap().to_str().unwrap().starts_with("xai-client-secret."));
    ws
}

/// The next JSON event, skipping pings.
async fn next_event(ws: &mut Ws) -> Value {
    let deadline = tokio::time::Instant::now() + T;
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next()).await.expect("event in time").expect("socket open").expect("no error");
        if let Message::Text(text) = msg {
            let v: Value = serde_json::from_str(text.as_str()).expect("JSON event");
            if v["type"] != "ping" {
                return v;
            }
        }
    }
}

/// Reads events until one of the given type; returns all of them.
async fn until(ws: &mut Ws, ty: &str) -> Vec<Value> {
    let mut out = Vec::new();
    loop {
        let v = next_event(ws).await;
        let done = v["type"] == ty;
        out.push(v);
        if done {
            return out;
        }
    }
}

fn types(events: &[Value]) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for e in events {
        let t = e["type"].as_str().unwrap();
        if !(t.ends_with(".delta") && out.last() == Some(&t)) {
            out.push(t);
        }
    }
    out
}

/// Waits for the close frame; `None` if the connection just drops.
async fn expect_close(ws: &mut Ws) -> Option<(u16, String)> {
    let deadline = tokio::time::Instant::now() + T;
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await.expect("the socket ends in time") {
            Some(Ok(Message::Close(Some(frame)))) => return Some((u16::from(frame.code), frame.reason.to_string())),
            Some(Ok(Message::Close(None))) => return Some((1005, String::new())),
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return None,
        }
    }
}

async fn send_json(ws: &mut Ws, v: Value) {
    ws.send(Message::text(v.to_string())).await.expect("send");
}

fn session_update() -> Value {
    json!({"type": "session.update", "session": {
        "voice": "ara",
        "turn_detection": {"type": "server_vad"},
        "audio": {
            "input": {"format": {"type": "audio/pcm", "rate": 24000}, "transcription": {"model": "grok-transcribe"}},
            "output": {"format": {"type": "audio/pcm", "rate": 24000}, "speed": 1.0},
        },
    }})
}

/// Sends PCM in 40 ms appends, as a device would.
async fn send_audio(ws: &mut Ws, pcm: &[u8]) {
    for chunk in pcm.chunks(1920) {
        send_json(ws, json!({"type": "input_audio_buffer.append", "audio": b64::encode(chunk)})).await;
    }
}

fn speech_then_silence(speech_ms: u32, silence_ms: u32) -> Vec<u8> {
    // Continuous tone: beeps() pauses 90 ms in every 250 ms, which is shorter than the VAD's
    // silence window, so it counts as one utterance.
    let mut pcm = samples_to_bytes(&beeps(24_000, speech_ms));
    pcm.extend(std::iter::repeat_n(0u8, silence_ms as usize * 48));
    pcm
}

#[tokio::test]
async fn server_run_call_with_one_turn() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let minted = mint(&d, &server_run_request(0)).await;
    assert!(minted.server_run);
    assert_eq!(minted.websocket_url, format!("{}/v1/realtime/bots/{MAIN}", fake.urls().xai_ws));
    assert!(matches!(minted.end_user_credential, Some(EndUserCredential::CursorGrant(_))));
    assert!(minted.expires_at_unix_seconds > d.now_ms() / 1000);
    assert_eq!(minted.model, fake.config().voice_model);

    let mut ws = dial(&fake, &minted).await;
    assert_eq!(next_event(&mut ws).await["type"], "session.created");
    let conv = next_event(&mut ws).await;
    assert_eq!(conv["type"], "conversation.created");
    let conversation_id = conv["conversation"]["id"].as_str().unwrap().to_owned();
    send_json(&mut ws, session_update()).await;
    let updated = next_event(&mut ws).await;
    assert_eq!(updated["type"], "session.updated");
    assert_eq!(updated["session"]["audio"]["input"]["format"]["rate"], 24000);

    fake.script_voice(VoiceScript { user_transcript: Some("what time is it".into()), reply_transcript: Some("It is half past nine.".into()), reply_ms: Some(600), ..Default::default() });
    // The user speaks for 700 ms; half a second of silence lets the server VAD end the turn.
    let pcm = speech_then_silence(700, 500);
    send_audio(&mut ws, &pcm).await;
    let events = until(&mut ws, "response.done").await;
    assert_eq!(
        types(&events),
        [
            "input_audio_buffer.speech_started",
            "input_audio_buffer.speech_stopped",
            "input_audio_buffer.committed",
            "conversation.item.added",
            "conversation.item.input_audio_transcription.completed",
            "response.created",
            "response.output_audio_transcript.delta",
            "response.output_audio.delta",
            "response.output_audio_transcript.delta",
            "response.output_audio.delta",
            "response.output_audio_transcript.delta",
            "response.output_audio.delta",
            "response.output_audio_transcript.delta",
            "response.output_audio.delta",
            "response.output_audio_transcript.delta",
            "response.output_audio.delta",
            "response.output_audio_transcript.delta",
            "response.output_audio.delta",
            "response.output_audio.done",
            "response.output_audio_transcript.done",
            "response.done",
        ]
    );
    let by = |ty: &str| events.iter().filter(|e| e["type"] == ty).collect::<Vec<_>>();
    assert_eq!(by("conversation.item.input_audio_transcription.completed")[0]["transcript"], "what time is it");
    // The reply audio: PCM16 at 24 kHz, 600 ms in 100 ms deltas.
    let audio: Vec<u8> = by("response.output_audio.delta").iter().flat_map(|e| b64::decode(e["delta"].as_str().unwrap()).unwrap()).collect();
    assert_eq!(audio.len(), 600 * 48);
    assert!(audio.chunks(2).any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 5000), "it beeps");
    let text: String = by("response.output_audio_transcript.delta").iter().map(|e| e["delta"].as_str().unwrap()).collect();
    assert_eq!(text, "It is half past nine.");
    assert_eq!(by("response.output_audio_transcript.done")[0]["transcript"], "It is half past nine.");
    assert_eq!(events.last().unwrap()["response"]["status"], "completed");
    let response_id = events.last().unwrap()["response"]["id"].as_str().unwrap().to_owned();
    assert_eq!(by("response.output_audio.delta")[0]["response_id"], response_id.as_str());

    // Server-run calls report the end of playback; then the user hangs up.
    send_json(&mut ws, json!({"type": "response.audio.delta.playback_completed", "response_id": response_id})).await;
    ws.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame { code: CloseCode::Normal, reason: "".into() })).await.unwrap();
    let call = fake.inner.wait_for(T, |st| st.voice.calls.first().filter(|c| !c.open).cloned()).await.expect("call ends");
    assert_eq!((call.closed_by.as_deref(), call.close_code), (Some("client"), Some(1000)));
    assert_eq!((call.server_run, call.turns, call.playback_completed, call.conversation_id.as_str()), (true, 1, 1, conversation_id.as_str()));
    assert_eq!(call.audio_out_ms, 600);
    assert_eq!(call.session["voice"], "ara");
    // Everything the device sent was recorded.
    let rec = fake.recording(call.recording.expect("recording id")).unwrap();
    assert_eq!((rec.source.as_str(), rec.sample_rate), ("voice_call", 24_000));
    assert_eq!(rec.pcm, pcm);
    assert_eq!(parse_wav(&rec.wav()).unwrap().data, pcm);
    assert_clean(&fake);

    // A redial resumes the conversation with a new secret and a higher attempt.
    let again = mint(&d, &server_run_request(1)).await;
    let url = format!("{}?model={}&conversation_id={conversation_id}", again.websocket_url, again.model);
    let (mut ws, _) = connect_ws(&url, &subprotocols(&again), Some(fake.ca_der())).await.unwrap();
    assert_eq!(until(&mut ws, "conversation.created").await.last().unwrap()["conversation"]["id"], conversation_id.as_str());
    assert!(fake.calls()[1].resumed);
}

#[tokio::test]
async fn barge_in_interrupts_the_reply() {
    // Real-time pacing, so that the reply is still running when the user speaks.
    let fake = start_with(json!({"voice_pace": 1.0})).await;
    let d = logged_in(&fake).await;
    let minted = mint(&d, &server_run_request(0)).await;
    let mut ws = dial(&fake, &minted).await;
    until(&mut ws, "conversation.created").await;
    send_json(&mut ws, session_update()).await;
    fake.script_voice(VoiceScript { reply_ms: Some(5000), ..Default::default() });
    send_audio(&mut ws, &speech_then_silence(300, 500)).await;
    let events = until(&mut ws, "response.output_audio.delta").await;
    let item_id = events.last().unwrap()["item_id"].as_str().unwrap().to_owned();
    let response_id = events.last().unwrap()["response_id"].as_str().unwrap().to_owned();

    // The user talks over the bot: playback must stop at once.
    send_audio(&mut ws, &samples_to_bytes(&beeps(24_000, 200))).await;
    let events = until(&mut ws, "response.done").await;
    assert!(events.iter().any(|e| e["type"] == "input_audio_buffer.speech_started"));
    let done = events.last().unwrap();
    assert_eq!((done["response"]["status"].as_str(), done["response"]["id"].as_str()), (Some("cancelled"), Some(response_id.as_str())));
    // The device says how much it actually played.
    send_json(&mut ws, json!({"type": "conversation.item.truncate", "item_id": item_id, "content_index": 0, "audio_end_ms": 180})).await;
    let ack = until(&mut ws, "conversation.item.truncated").await;
    assert_eq!(ack.last().unwrap()["audio_end_ms"], 180);
    assert_eq!(fake.calls()[0].interruptions, 1);
    assert!(fake.calls()[0].audio_out_ms < 2000, "the 5 s reply was cut short");

    // Explicit cancel of a running response.
    send_audio(&mut ws, &vec![0u8; 500 * 48]).await;
    until(&mut ws, "response.output_audio.delta").await;
    send_json(&mut ws, json!({"type": "response.cancel", "event_id": "response_cancel.1"})).await;
    until(&mut ws, "response.cancelled").await;
    assert_clean(&fake);
}

#[tokio::test]
async fn app_run_call_with_tools_and_harness() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    // An empty mint request asks for an app-run call.
    let minted = mint(&d, &pb::MintSandVoiceCallSecretRequest::default()).await;
    assert!(!minted.server_run && minted.end_user_credential.is_none());
    assert_eq!(minted.websocket_url, format!("{}/v1/realtime", fake.urls().xai_ws));

    let session: pb::VoiceCallHarnessSessionResponse = d
        .call(Profile::User, svc::VOICE_CALL_HARNESS_SESSION, &pb::VoiceCallHarnessSessionRequest { agent_id: MAIN.into(), agent_name: "Grok".into(), ..Default::default() })
        .await
        .unwrap();
    assert!(session.instructions.contains("Grok"));
    assert_eq!(session.tools[0].name, "send_task");
    assert!(session.tools[0].parameters.as_ref().unwrap().fields.contains_key("properties"));
    // The desktop refuses an answer without a receipt (`{output: {receipt}, instructions}`).
    let receipt = session.receipt.as_ref().expect("receipt is required by the desktop's schema");
    assert!(!receipt.output.as_ref().unwrap().receipt.is_empty() && !receipt.instructions.is_empty());

    let mut ws = dial(&fake, &minted).await;
    until(&mut ws, "conversation.created").await;
    let mut update = session_update();
    update["session"]["instructions"] = json!(session.instructions);
    update["session"]["tools"] = json!([{"type": "function", "name": "send_task"}]);
    send_json(&mut ws, update).await;
    until(&mut ws, "session.updated").await;

    // The greeting.
    send_json(&mut ws, json!({"type": "response.create", "response": {"instructions": session.greeting.unwrap().direction}})).await;
    let greeting = until(&mut ws, "response.done").await;
    assert!(greeting.iter().any(|e| e["type"] == "response.output_audio.delta"));

    // The model calls a tool; the app runs it through the harness and feeds the result back.
    fake.script_voice(VoiceScript { tool_name: Some("send_task".into()), tool_arguments: Some(r#"{"request":"water the plants"}"#.into()), ..Default::default() });
    send_audio(&mut ws, &speech_then_silence(300, 500)).await;
    let events = until(&mut ws, "response.done").await;
    let call = events.iter().find(|e| e["type"] == "response.function_call_arguments.done").expect("tool call");
    assert_eq!((call["name"].as_str(), call["arguments"].as_str()), (Some("send_task"), Some(r#"{"request":"water the plants"}"#)));
    let input = prost_value(&serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap());
    let tool: pb::VoiceCallHarnessToolResponse = d
        .call(
            Profile::User,
            svc::VOICE_CALL_HARNESS_TOOL,
            &pb::VoiceCallHarnessToolRequest { agent_id: MAIN.into(), call_id: "call-x".into(), name: "send_task".into(), input: Some(input), ..Default::default() },
        )
        .await
        .unwrap();
    assert_eq!(tool.kind, pb::VoiceCallHarnessToolOutcomeKind::Served as i32);
    send_json(&mut ws, json!({"type": "conversation.item.create", "item": {"type": "function_call_output", "call_id": call["call_id"], "output": "{\"ok\":true}"}})).await;
    let spoken = until(&mut ws, "response.done").await;
    assert!(spoken.iter().any(|e| e["type"] == "response.output_audio.delta"), "the model speaks the result");
    assert_eq!(fake.inner.st().voice.tool_calls[0]["input"]["request"], "water the plants");

    // Hang-up as the desktop does it (ground truth §4.5): close 1000, store the record, say
    // good-bye through the harness. The chat then has its voice-call row.
    ws.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame { code: CloseCode::Normal, reason: "hang_up".into() })).await.unwrap();
    // Production enforces the desktop's record schema (live, 2026-12): a record without
    // `agentId`, `turns`, `nudges`, or with another `ending`, is `invalid_argument`.
    let events = json!([
        {"atMs": 1_796_789_580_393.0f64, "kind": "caller-speech-started"}, {"atMs": 1_796_789_580_734.0f64, "kind": "caller-speech-stopped"},
        {"atMs": 1_796_789_580_738.0f64, "kind": "agent-speech-started"}]);
    for bad in [
        json!({"startedAtMs": 1_796_789_579_822.0f64, "events": events}),
        json!({"callId": "call-x", "startedAtMs": 1.0, "endedAtMs": 2.0, "durationMs": 1.0, "ending": "caller", "events": events}),
    ] {
        let Some(grokpb::prost_types::value::Kind::StructValue(fields)) = prost_value(&bad).kind else { unreachable!() };
        let refused = d
            .call::<_, pb::RecordGrokBotVoiceCallResponse>(Profile::User, svc::RECORD_GROK_BOT_VOICE_CALL, &pb::RecordGrokBotVoiceCallRequest { agent_id: MAIN.into(), record: Some(fields) })
            .await
            .unwrap_err();
        assert_eq!(refused.code, Code::InvalidArgument);
    }
    let record = json!({
        "callId": "call-x", "agentId": MAIN, "realtimeConversationId": null,
        "startedAtMs": 1_796_789_579_822.0f64, "endedAtMs": 1_796_789_583_822.0f64, "durationMs": 4000.0, "ending": "hung-up",
        "turns": [{"id": "turn-1", "speaker": "user", "text": "water the plants", "atMs": 1_796_789_580_734.0f64}],
        "nudges": [], "events": events, "toolCalls": [], "overheard": []});
    let Some(grokpb::prost_types::value::Kind::StructValue(fields)) = prost_value(&record).kind else { unreachable!() };
    let _: pb::RecordGrokBotVoiceCallResponse =
        d.call(Profile::User, svc::RECORD_GROK_BOT_VOICE_CALL, &pb::RecordGrokBotVoiceCallRequest { agent_id: MAIN.into(), record: Some(fields) }).await.unwrap();
    let farewell: pb::VoiceCallHarnessToolResponse = d
        .call(
            Profile::User,
            svc::VOICE_CALL_HARNESS_TOOL,
            &pb::VoiceCallHarnessToolRequest {
                agent_id: MAIN.into(),
                call_id: "call-x".into(),
                name: "send_task".into(),
                input: Some(prost_value(&json!({"request": "The call ended. This channel is closed from now on, so anything still owed goes in the chat."}))),
                line: Some(pb::VoiceCallLineState { already_spoke_this_turn: true, ..Default::default() }),
                ended: Some("caller".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(farewell.kind, pb::VoiceCallHarnessToolOutcomeKind::Served as i32);
    let records = fake.voice_records();
    assert_eq!((records.len(), records[0]["agent_id"].as_str(), records[0]["record"]["events"][2]["kind"].as_str()), (1, Some(MAIN), Some("agent-speech-started")));
    let calls = fake.voice_tool_calls();
    assert_eq!((calls[1]["ended"].as_str(), calls[1]["line"]["already_spoke_this_turn"].as_bool()), (Some("caller"), Some(true)));
    // The chat: the call's row in production's shape, then the farewell as production stores
    // it — a user message of the channel `voice:<call id>`.
    let transcript = fake.transcript(MAIN, "");
    let rows = transcript["rows"].as_array().unwrap();
    let (call_row, last) = (&rows[rows.len() - 2], rows.last().unwrap());
    assert_eq!((call_row["entry_kind"].as_str(), call_row["body"]["kind"].as_str()), (Some("voice-call"), Some("voice-call")));
    assert_eq!(
        (call_row["body"]["call"]["ending"].as_str(), call_row["body"]["call"]["turnCount"].as_u64(), call_row["body"]["conversation"]["turns"][0]["speaker"].as_str()),
        (Some("hung-up"), Some(1), Some("user"))
    );
    assert_eq!(
        (last["body"]["kind"].as_str(), last["body"]["role"].as_str(), last["body"]["channel"].as_str(), last["body"]["channelSender"].as_str()),
        (Some("message"), Some("user"), Some("voice:call-x"), Some("the call"))
    );
    assert_eq!((call_row["body"]["call"]["callId"].as_str(), call_row["body"]["call"]["durationMs"].as_f64()), (Some("call-x"), Some(4000.0)));
    assert_clean(&fake);

    // A request without a record is refused and noted; an unknown bot is refused.
    let err = d
        .call::<_, pb::RecordGrokBotVoiceCallResponse>(Profile::User, svc::RECORD_GROK_BOT_VOICE_CALL, &pb::RecordGrokBotVoiceCallRequest { agent_id: MAIN.into(), record: None })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);
    assert_eq!(rules(&fake), ["voice/record"]);
    let Some(grokpb::prost_types::value::Kind::StructValue(fields)) = prost_value(&record).kind else { unreachable!() };
    let err = d
        .call::<_, pb::RecordGrokBotVoiceCallResponse>(Profile::User, svc::RECORD_GROK_BOT_VOICE_CALL, &pb::RecordGrokBotVoiceCallRequest { agent_id: "nope".into(), record: Some(fields) })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::NotFound);
}

/// The desktop only dials `wss://api.x.ai/…`: a DNS-redirect setup advertises that origin.
#[tokio::test]
async fn mint_can_advertise_the_production_origin() {
    let fake = start_with(json!({"voice_ws_base": "wss://api.x.ai/"})).await;
    let d = logged_in(&fake).await;
    // The desktop's app-run mint: every field unset.
    let minted = mint(&d, &pb::MintSandVoiceCallSecretRequest::default()).await;
    assert_eq!(minted.websocket_url, "wss://api.x.ai/v1/realtime");
    assert!(!minted.server_run);
    let mints = fake.voice_mints();
    assert_eq!((mints[0]["agent_id"].as_str(), mints[0]["call_id"].as_str(), mints[0]["accepts_server_run"].as_bool()), (Some(""), Some(""), Some(false)));
    let server_run = mint(&d, &server_run_request(0)).await;
    assert_eq!(server_run.websocket_url, format!("wss://api.x.ai/v1/realtime/bots/{MAIN}"));
    assert_clean(&fake);
}

/// After quick barge-ins the desktop truncates the item it was playing, which may be older
/// than the newest reply; only an item that is no reply of this call is a mistake.
#[tokio::test]
async fn truncating_an_older_reply_item_is_fine() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    let minted = mint(&d, &server_run_request(0)).await;
    let mut ws = dial(&fake, &minted).await;
    until(&mut ws, "conversation.created").await;
    send_json(&mut ws, session_update()).await;
    let mut items = Vec::new();
    for _ in 0..2 {
        send_audio(&mut ws, &speech_then_silence(300, 500)).await;
        let events = until(&mut ws, "response.done").await;
        let delta = events.iter().find(|e| e["type"] == "response.output_audio.delta").expect("reply audio");
        items.push(delta["item_id"].as_str().unwrap().to_owned());
    }
    assert_ne!(items[0], items[1]);
    send_json(&mut ws, json!({"type": "conversation.item.truncate", "item_id": items[0], "content_index": 0, "audio_end_ms": 100})).await;
    until(&mut ws, "conversation.item.truncated").await;
    assert_clean(&fake);
    send_json(&mut ws, json!({"type": "conversation.item.truncate", "item_id": "item_bogus", "content_index": 0, "audio_end_ms": 100})).await;
    until(&mut ws, "conversation.item.truncated").await;
    assert_eq!(rules(&fake), ["voice/truncate-item"]);
}

fn prost_value(v: &Value) -> grokpb::prost_types::Value {
    use grokpb::prost_types::value::Kind;
    use grokpb::prost_types::{ListValue, Struct};
    let kind = match v {
        Value::Null => Kind::NullValue(0),
        Value::Bool(b) => Kind::BoolValue(*b),
        Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap()),
        Value::String(s) => Kind::StringValue(s.clone()),
        Value::Array(a) => Kind::ListValue(ListValue { values: a.iter().map(prost_value).collect() }),
        Value::Object(o) => Kind::StructValue(Struct { fields: o.iter().map(|(k, v)| (k.clone(), prost_value(v))).collect() }),
    };
    grokpb::prost_types::Value { kind: Some(kind) }
}

#[tokio::test]
async fn refusals_secrets_and_closes() {
    let fake = start().await;
    let d = logged_in(&fake).await;

    // A refused mint carries the reason in response metadata.
    fake.inner.st().voice.mint_refusals.push_back("rejected_429".into());
    let reply = d.call_raw(Profile::User, svc::MINT_SAND_VOICE_CALL_SECRET, &server_run_request(0)).await.unwrap();
    assert_eq!((reply.status, reply.header("x-grok-bot-refusal")), (503, Some("voice_mint_rejected_429")));
    assert_eq!(reply.json()["code"], "unavailable");
    // No server-run for this account: the device proceeds as an app-run call.
    fake.update_config(json!({"voice_server_run": false})).unwrap();
    let downgraded = mint(&d, &server_run_request(0)).await;
    assert!(!downgraded.server_run && downgraded.websocket_url.ends_with("/v1/realtime"));
    fake.update_config(json!({"voice_server_run": true})).unwrap();
    assert_eq!(
        d.call::<_, pb::MintSandVoiceCallSecretResponse>(Profile::User, svc::MINT_SAND_VOICE_CALL_SECRET, &pb::MintSandVoiceCallSecretRequest { agent_id: "nope".into(), ..server_run_request(0) })
            .await
            .unwrap_err()
            .code,
        Code::NotFound
    );

    // A secret works once.
    let minted = mint(&d, &server_run_request(0)).await;
    let mut ws = dial(&fake, &minted).await;
    until(&mut ws, "conversation.created").await;
    let (mut second, _) = connect_ws(&format!("{}?model={}", minted.websocket_url, minted.model), &subprotocols(&minted), Some(fake.ca_der())).await.unwrap();
    let refused = next_event(&mut second).await;
    assert_eq!((refused["type"].as_str(), refused["error"]["code"].as_str()), (Some("error"), Some("unauthenticated")));
    assert_eq!(expect_close(&mut second).await, Some((4435, "unauthenticated".to_owned())));
    assert!(rules(&fake).contains(&"voice/secret-reused".to_owned()));

    // The server ends the call for policy reasons; the close reason tells which.
    fake.call_command(None, CallCommand::Close { code: 1008, reason: "session minute limit reached".into() }).unwrap();
    assert_eq!(expect_close(&mut ws).await, Some((1008, "session minute limit reached".to_owned())));

    // Secrets expire, and a wrong grant is refused.
    // (Expired by hand: a lifetime short enough to wait for would also run out between the
    // mint and the dial of the steps above whenever the machine is slow.)
    let stale = mint(&d, &server_run_request(0)).await;
    fake.expire_voice_secrets();
    let (mut ws, _) = connect_ws(&format!("{}?model={}", stale.websocket_url, stale.model), &subprotocols(&stale), Some(fake.ca_der())).await.unwrap();
    assert_eq!(next_event(&mut ws).await["error"]["code"], "unauthenticated");
    let fresh = mint(&d, &server_run_request(1)).await;
    let protocols = vec![format!("xai-client-secret.{}", fresh.client_secret), "xai-cursor-grant.wrong".to_owned()];
    let (mut ws, _) = connect_ws(&format!("{}?model={}", fresh.websocket_url, fresh.model), &protocols, Some(fake.ca_der())).await.unwrap();
    assert_eq!(next_event(&mut ws).await["error"]["code"], "permission_denied");
    // A scripted refusal, e.g. the server-run path being unavailable for this bot.
    fake.inner.st().voice.dial_refusals.push_back("bot_call_unavailable".into());
    let m = mint(&d, &server_run_request(0)).await;
    let (mut ws, _) = connect_ws(&format!("{}?model={}", m.websocket_url, m.model), &subprotocols(&m), Some(fake.ca_der())).await.unwrap();
    assert_eq!(next_event(&mut ws).await["error"]["code"], "bot_call_unavailable");
    assert_eq!(fake.calls().last().unwrap().refused.as_deref(), Some("bot_call_unavailable"));
}

#[tokio::test]
async fn protocol_mistakes_on_the_socket_are_reported() {
    let fake = start_with(json!({"voice_echo_subprotocol": "none", "voice_legacy_event_names": true, "voice_ping_interval_ms": 40})).await;
    let d = logged_in(&fake).await;
    let minted = mint(&d, &server_run_request(0)).await;
    let url = format!("{}?model={}", minted.websocket_url, minted.model);
    // A server that selects none of the offered subprotocols: a strict client (and a browser)
    // refuses the handshake, so production must be echoing one.
    let refused = connect_ws(&url, &subprotocols(&minted), Some(fake.ca_der())).await;
    assert!(refused.err().expect("handshake refused").to_lowercase().contains("subprotocol"), "the client library insists on a selected subprotocol");
    fake.update_config(json!({"voice_echo_subprotocol": "first"})).unwrap();
    let minted = mint(&d, &server_run_request(1)).await;
    let url = format!("{}?model={}", minted.websocket_url, minted.model);
    let (mut ws, _) = connect_ws(&url, &subprotocols(&minted), Some(fake.ca_der())).await.unwrap();

    // Pings keep the line alive; the client does not answer them.
    let mut saw_ping = false;
    for _ in 0..6 {
        if let Some(Ok(Message::Text(t))) = tokio::time::timeout(T, ws.next()).await.unwrap() {
            saw_ping |= serde_json::from_str::<Value>(t.as_str()).unwrap()["type"] == "ping";
        }
    }
    assert!(saw_ping);

    // Audio before session.update, a rate the service is not known to take, a manual VAD,
    // a binary frame, an unknown event; then 16 kHz input (accepted).
    send_json(&mut ws, json!({"type": "input_audio_buffer.append", "audio": b64::encode(&[0u8; 3])})).await;
    let mut update = session_update();
    update["session"]["turn_detection"] = json!({"type": "none"});
    update["session"]["audio"]["input"]["format"]["rate"] = json!(8000);
    update["session"]["instructions"] = json!("be brief");
    send_json(&mut ws, update.clone()).await;
    until(&mut ws, "session.updated").await;
    update["session"]["audio"]["input"]["format"]["rate"] = json!(16000);
    send_json(&mut ws, update).await;
    until(&mut ws, "session.updated").await;
    ws.send(Message::binary(vec![1u8, 2, 3])).await.unwrap();
    send_json(&mut ws, json!({"type": "session.reboot"})).await;
    assert_eq!(until(&mut ws, "error").await.last().unwrap()["error"]["code"], "invalid_frame");
    assert_eq!(until(&mut ws, "error").await.last().unwrap()["error"]["code"], "unknown_event");

    // Push-to-talk with an explicit commit works at the declared 16 kHz, and the old event
    // names are used when configured.
    send_audio(&mut ws, &samples_to_bytes(&beeps(16_000, 300))).await;
    send_json(&mut ws, json!({"type": "input_audio_buffer.commit"})).await;
    let events = until(&mut ws, "response.done").await;
    assert!(events.iter().any(|e| e["type"] == "response.audio.delta"));
    assert!(events.iter().any(|e| e["type"] == "response.audio_transcript.done"));
    let audio: usize = events.iter().filter(|e| e["type"] == "response.audio.delta").map(|e| b64::decode(e["delta"].as_str().unwrap()).unwrap().len()).sum();
    assert_eq!(audio, fake.config().voice_reply_ms as usize * 48, "the reply uses the declared output rate, 24 kHz here");

    let got = rules(&fake);
    for rule in ["voice/audio-before-session", "voice/odd-audio", "voice/turn-detection", "voice/sample-rate", "voice/server-run-session", "voice/binary-frame", "voice/unknown-event"] {
        assert!(got.contains(&rule.to_owned()), "missing {rule} in {got:?}");
    }

    // The reachability probe: a plain GET is not a WebSocket.
    let probe = Transport::new(&fake.urls().api, Some(fake.ca_der())).unwrap().send("GET", "/v1/realtime", &[], Vec::new()).await.unwrap();
    assert_eq!(probe.status, 426);
    // The connection is cut without a close frame.
    fake.call_command(None, CallCommand::Drop).unwrap();
    assert_eq!(expect_close(&mut ws).await, None, "a dropped connection has no close frame");
}
