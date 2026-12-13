//! Voice calls (protocol spec §4.7): `MintSandVoiceCallSecret`, the app-run harness RPCs, and
//! the WebSocket that stands in for `wss://api.x.ai/v1/realtime`.
//!
//! The realtime endpoint is a small state machine: session events, input audio (recorded),
//! an energy-based server VAD, and replies made of synthetic PCM16 beeps with a transcript.
//!
//! Nothing here was verified against production; open choices are marked `ASSUMPTION`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::mint_sand_voice_call_secret_response::EndUserCredential;
use grokpb::connect::Code;
use grokpb::{b64, prost_types};
use http::header::HeaderValue;
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::WebSocketStream;

use crate::config::EchoSubprotocol;
use crate::headers::check_profile_b;
use crate::http::{empty, json_response, Body, Ctx, RpcError, RpcResult};
use crate::speech::{beeps, record, samples_to_bytes, NewRecording};
use crate::state::{random_token, Inner};

/// One scripted turn of the voice bot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceScript {
    /// What the "recognizer" says the user said.
    pub user_transcript: Option<String>,
    /// What the bot says.
    pub reply_transcript: Option<String>,
    /// Length of the reply audio.
    pub reply_ms: Option<u32>,
    /// Emit a tool call instead of audio (app-run): tool name and JSON arguments.
    pub tool_name: Option<String>,
    pub tool_arguments: Option<String>,
    /// Send an `error` event instead of a reply: its code.
    pub error_code: Option<String>,
    /// With `tool_name`: the reply (`reply_ms`, `reply_transcript`) is spoken first and the
    /// tool called at its end, in the same response (a good-bye before `end_the_call`).
    pub speak_then_call: bool,
    /// The response never ends: no `response.done` (a lost event).
    pub no_done: bool,
}

/// What the harness makes of the next `send_task` relay (`VoiceCallHarnessTool`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskScript {
    /// Refuse the relay: `{"relay": "refused", "spoken": …}` with this text.
    pub refuse: Option<String>,
    /// Accepted: the bot's answer arrives in the chat this much later, as a `send-message` to
    /// the call's channel `voice:<call id>`, with this text.
    pub outcome_ms: Option<u64>,
    pub outcome: Option<String>,
}

struct Secret {
    call_id: String,
    agent_id: String,
    model: String,
    expires_at_secs: i64,
    used: bool,
    server_run: bool,
    grant: Option<String>,
}

/// Control commands for a live call.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CallCommand {
    /// Close the socket with this code and reason (4435 = the bot ended the call, 1008 with
    /// "minute limit" or "concurrent" = policy).
    Close {
        code: u16,
        #[serde(default)]
        reason: String,
    },
    /// Cut the TCP connection without a close frame.
    Drop,
    /// The bot speaks on its own.
    Say {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        ms: Option<u32>,
    },
    /// Send an `error` event.
    Error {
        code: String,
        #[serde(default)]
        message: String,
    },
}

/// What happened on one realtime socket.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CallRecord {
    pub id: u64,
    pub call_id: String,
    pub agent_id: String,
    pub server_run: bool,
    pub path: String,
    pub model: String,
    pub conversation_id: String,
    pub resumed: bool,
    pub subprotocols_offered: Vec<String>,
    pub subprotocol_selected: Option<String>,
    pub opened_ms: i64,
    pub open: bool,
    /// Refusal code, if the call was refused at the door.
    pub refused: Option<String>,
    /// How the socket ended: who closed, code, reason.
    pub closed_by: Option<String>,
    pub close_code: Option<u16>,
    pub close_reason: Option<String>,
    /// When the close came (Unix time, ms).
    pub closed_ms: Option<i64>,
    /// The last `session.update` the client sent.
    pub session: Value,
    /// Client events in order (audio appends are counted, not listed).
    pub client_events: Vec<Value>,
    /// Types of the events sent to the client, in order (audio deltas collapsed).
    pub server_events: Vec<String>,
    pub audio_appends: u32,
    pub audio_in_ms: u64,
    pub audio_out_ms: u64,
    pub turns: u32,
    pub interruptions: u32,
    pub playback_completed: u32,
    pub truncations: Vec<Value>,
    /// Id of the recording of everything the client sent (see `/control/audio`).
    pub recording: Option<u64>,
}

#[derive(Default)]
pub struct VoiceState {
    secrets: BTreeMap<String, Secret>,
    pub calls: Vec<CallRecord>,
    pub scripts: VecDeque<VoiceScript>,
    /// What the next `send_task` relays come to (unscripted: accepted, no answer).
    pub tasks: VecDeque<TaskScript>,
    /// `search_conversations`' answer (unscripted: no matches).
    pub search_output: Option<Value>,
    /// Every `async_update.add` received, as JSON.
    pub async_updates: Vec<Value>,
    /// Refusal reasons for the next mints (`rejected_429`, `not_configured`, ...).
    pub mint_refusals: VecDeque<String>,
    /// Refusal codes for the next dials (`bot_call_unavailable`, ...).
    pub dial_refusals: VecDeque<String>,
    /// Every mint request, as JSON.
    pub mints: Vec<Value>,
    /// Every harness tool call, as JSON.
    pub tool_calls: Vec<Value>,
    /// Every `RecordGrokBotVoiceCall`, as JSON: `{agent_id, call_id, record}`.
    pub records: Vec<Value>,
    conversations: Vec<String>,
    live: BTreeMap<u64, mpsc::UnboundedSender<CallCommand>>,
}

impl VoiceState {
    /// Sends a command to a live call (`None`: the most recent one).
    pub fn command(&self, call: Option<u64>, cmd: CallCommand) -> Result<u64, String> {
        let (id, tx) = match call {
            Some(id) => (id, self.live.get(&id).ok_or_else(|| format!("call {id} is not live"))?),
            None => self.live.iter().next_back().map(|(id, tx)| (*id, tx)).ok_or("no live call")?,
        };
        tx.send(cmd).map_err(|_| "the call just ended".to_owned())?;
        Ok(id)
    }

    /// Lets every secret minted so far expire now; returns how many were still valid.
    pub fn expire_secrets(&mut self, now_secs: i64) -> usize {
        let valid = self.secrets.values_mut().filter(|s| s.expires_at_secs > now_secs);
        valid.map(|s| s.expires_at_secs = now_secs).count()
    }
}

// -------------------------------------------------------------------------------------------
// Unary RPCs
// -------------------------------------------------------------------------------------------

pub fn mint(ctx: &Ctx, req: pb::MintSandVoiceCallSecretRequest) -> RpcResult<pb::MintSandVoiceCallSecretResponse> {
    check_profile_b(ctx)?;
    let cfg = ctx.inner.cfg();
    let urls = ctx.inner.urls();
    let now = ctx.inner.now_secs();
    let wants_server_run = req.accepts_server_run;
    if wants_server_run {
        let id_ok = req.call_id.strip_prefix("call-").is_some_and(|u| uuid::Uuid::parse_str(u).is_ok());
        if !id_ok {
            ctx.violation("voice/call-id", format!("call_id {:?}, want \"call-<uuidv4>\"", req.call_id));
        }
        if req.attempt.is_none() {
            ctx.violation("voice/attempt", "attempt is unset; send 0 for the first mint of a call and count up");
        }
        if req.agent_id.is_empty() {
            return Err(RpcError::new(Code::InvalidArgument, "agent_id is required for a server-run call"));
        }
    }
    let mut st = ctx.inner.st();
    st.voice.mints.push(json!({
        "model": req.model, "call_id": req.call_id, "agent_id": req.agent_id, "start_surface": req.start_surface,
        "attempt": req.attempt, "accepts_server_run": req.accepts_server_run,
        "accepts_server_run_cursor_grant": req.accepts_server_run_cursor_grant,
    }));
    if let Some(reason) = st.voice.mint_refusals.pop_front() {
        return Err(RpcError::new(Code::Unavailable, "voice calls are not available right now")
            .with_header("x-grok-bot-refusal", format!("voice_mint_{reason}")));
    }
    if !req.agent_id.is_empty() && !st.chats.agents.iter().any(|a| a.agent.agent_id == req.agent_id) {
        return Err(RpcError::new(Code::NotFound, format!("no bot {:?}", req.agent_id)));
    }
    let server_run = wants_server_run && cfg.voice_server_run;
    let client_secret = format!("xai-realtime-client-secret-{}", random_token(32));
    // The desktop dials only URLs that start with `wss://api.x.ai/` (`DIALABLE_ORIGIN`); a
    // DNS-redirect setup therefore has to advertise the production origin (`voice_ws_base`).
    let base = match cfg.voice_ws_base.clone() {
        Some(base) => base.trim_end_matches('/').to_owned(),
        None if ctx.listener.tls => urls.xai_ws,
        None => urls.xai_ws_plain,
    };
    let websocket_url = if server_run { format!("{base}/v1/realtime/bots/{}", req.agent_id) } else { format!("{base}/v1/realtime") };
    let model = if req.model.is_empty() { cfg.voice_model.clone() } else { req.model.clone() };
    let grant = server_run.then(|| format!("grant-{}", random_token(40)));
    let end_user_credential = grant.clone().map(|g| {
        if req.accepts_server_run_cursor_grant {
            EndUserCredential::CursorGrant(g)
        } else {
            EndUserCredential::XaiPartnerToken(g)
        }
    });
    let expires_at_unix_seconds = now + cfg.voice_secret_ttl_secs;
    st.voice.secrets.insert(
        client_secret.clone(),
        Secret {
            call_id: req.call_id,
            agent_id: req.agent_id,
            model: model.clone(),
            expires_at_secs: expires_at_unix_seconds,
            used: false,
            server_run,
            grant,
        },
    );
    Ok(pb::MintSandVoiceCallSecretResponse { client_secret, expires_at_unix_seconds, model, websocket_url, end_user_credential, server_run })
}

fn to_proto_value(v: &Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match v {
        Value::Null => Kind::NullValue(0),
        Value::Bool(b) => Kind::BoolValue(*b),
        Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => Kind::StringValue(s.clone()),
        Value::Array(a) => Kind::ListValue(prost_types::ListValue { values: a.iter().map(to_proto_value).collect() }),
        Value::Object(o) => Kind::StructValue(prost_types::Struct { fields: o.iter().map(|(k, v)| (k.clone(), to_proto_value(v))).collect() }),
    };
    prost_types::Value { kind: Some(kind) }
}

fn from_proto_value(v: &prost_types::Value) -> Value {
    use prost_types::value::Kind;
    match &v.kind {
        None | Some(Kind::NullValue(_)) => Value::Null,
        Some(Kind::BoolValue(b)) => json!(b),
        Some(Kind::NumberValue(n)) => json!(n),
        Some(Kind::StringValue(s)) => json!(s),
        Some(Kind::ListValue(l)) => Value::Array(l.values.iter().map(from_proto_value).collect()),
        Some(Kind::StructValue(s)) => Value::Object(s.fields.iter().map(|(k, v)| (k.clone(), from_proto_value(v))).collect()),
    }
}

/// `VoiceCallHarnessSession` (app-run calls): prompt, tools and greeting for the realtime model.
pub fn harness_session(ctx: &Ctx, req: pb::VoiceCallHarnessSessionRequest) -> RpcResult<pb::VoiceCallHarnessSessionResponse> {
    check_profile_b(ctx)?;
    // The three tools production offers (live, 2026-12), with the parameters the desktop reads.
    let tool = |name: &str, description: &str, parameters: Value| {
        let Some(prost_types::value::Kind::StructValue(parameters)) = to_proto_value(&parameters).kind else {
            unreachable!("object converts to a struct")
        };
        pb::VoiceCallToolDescriptor { r#type: "function".into(), name: name.into(), description: description.into(), parameters: Some(parameters) }
    };
    let tools = vec![
        tool(
            "send_task",
            "Hand work to the bot; its answer comes back into the call later.",
            json!({"type": "object", "properties": {"request": {"type": "string", "description": "What the bot should do"}}, "required": ["request"]}),
        ),
        tool(
            "search_conversations",
            "Search the earlier conversations with this caller.",
            json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}),
        ),
        tool("end_the_call", "End the call after saying good-bye.", json!({"type": "object", "properties": {}})),
    ];
    let mut instructions = format!(
        "You are {}, a voice assistant of the fake backend. Keep answers short.",
        if req.agent_name.is_empty() { "the bot" } else { &req.agent_name }
    );
    // A prompt of production's size, with what a real one has: line breaks, quotes, non-ASCII.
    let want = ctx.inner.cfg().voice_instructions_bytes as usize;
    let mut line = 0;
    while instructions.len() < want {
        line += 1;
        instructions.push_str(&format!("\n{line}. When the caller says \"hello\", answer briefly — never read a list aloud; say \u{201c}one moment\u{201d} while a task runs."));
    }
    Ok(pb::VoiceCallHarnessSessionResponse {
        instructions,
        tools,
        has_overheard: false,
        greeting: Some(pb::VoiceCallGreeting { direction: "Greet the user in one short sentence.".into(), with_landed_work: String::new() }),
        // Required: the desktop (1.9.0) validates the answer with a schema in which `receipt`
        // `{output: {receipt}, instructions}` is not optional and refuses the call without it
        // ("answered an unreadable body: receipt: expected object").
        receipt: Some(pb::VoiceCallReceipt {
            output: Some(pb::VoiceCallReceiptOutput { receipt: "The task is under way.".into() }),
            instructions: "Tell the user in one short sentence that the work has started.".into(),
        }),
        user_first_grace_ms: Some(ctx.inner.cfg().voice_first_grace_ms),
        sound_cancels_greeting: true,
    })
}

/// `VoiceCallHarnessTool` (app-run calls): runs a tool the voice model called.
pub fn harness_tool(ctx: &Ctx, req: pb::VoiceCallHarnessToolRequest) -> RpcResult<pb::VoiceCallHarnessToolResponse> {
    check_profile_b(ctx)?;
    let input = req.input.as_ref().map(from_proto_value).unwrap_or(Value::Null);
    let line = req.line.as_ref().map(|l| {
        json!({"they_just_talked": l.they_just_talked, "news_owed": l.news_owed, "receipt_owed": l.receipt_owed, "already_spoke_this_turn": l.already_spoke_this_turn})
    });
    ctx.inner.st().voice.tool_calls.push(json!({"agent_id": req.agent_id, "call_id": req.call_id, "name": req.name, "input": input, "ended": req.ended, "line": line}));
    use pb::VoiceCallHarnessToolOutcomeKind as Kind;
    let (kind, output) = match req.name.as_str() {
        // The desktop's farewell after a hang-up: `send_task {request: "The call ended. ..."}`
        // with `ended: "caller"` (ground truth §4.5). Nothing is owed in return.
        "send_task" if req.ended.is_some() => {
            // Production stores what a call passes to the bot as a user message of the
            // channel `voice:<call id>` (live, 2026-12): the farewell shows up in the chat.
            if let Some(text) = input.get("request").and_then(Value::as_str) {
                crate::chats::add_voice_task_row(&ctx.inner, &req.agent_id, &req.call_id, text);
            }
            (Kind::Served, json!({"ok": true}))
        }
        // A relay: accepted (the bot's answer may follow in the chat, `TaskScript`) or refused
        // with something to say. The desktop checks `request` before it relays.
        "send_task" => match input.get("request").and_then(Value::as_str).filter(|r| !r.trim().is_empty()) {
            None => {
                ctx.violation("voice/send-task", "send_task relayed without a request: the client checks it first");
                (Kind::InvalidInput, json!({"error": "missing request"}))
            }
            Some(_) => {
                let script = ctx.inner.st().voice.tasks.pop_front().unwrap_or_default();
                match script.refuse {
                    Some(spoken) => (Kind::Served, json!({"relay": "refused", "spoken": spoken})),
                    None => {
                        if let (Some(ms), Some(text)) = (script.outcome_ms, script.outcome) {
                            let (inner, agent, call) = (ctx.inner.clone(), req.agent_id.clone(), req.call_id.clone());
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(ms)).await;
                                crate::chats::add_channel_message(&inner, &agent, &format!("voice:{call}"), &text, None);
                            });
                        }
                        (Kind::Served, json!({"relay": "accepted"}))
                    }
                }
            }
        },
        "search_conversations" => {
            let output = ctx.inner.st().voice.search_output.clone().unwrap_or_else(|| json!({"matches": []}));
            (Kind::Served, output)
        }
        "end_the_call" => (Kind::Served, json!({"ok": true})),
        _ => (Kind::UnknownTool, json!({"ok": false, "error": "unknown tool"})),
    };
    Ok(pb::VoiceCallHarnessToolResponse { kind: kind as i32, output: Some(to_proto_value(&output)) })
}

/// What is wrong with a call record, by the rules of the desktop's schema:
/// `{callId, agentId, realtimeConversationId?: string | null, startedAtMs, endedAtMs, durationMs,
/// ending: hung-up | disconnected | failed, turns: [{id, speaker: user | assistant, text, atMs}],
/// nudges: [{id, request, atMs, answer: string | null, ...}], events?: [{kind, atMs}],
/// toolCalls?: [...], overheard?: [...]}`.
pub fn record_problem(record: &Value) -> Option<&'static str> {
    const EVENTS: [&str; 7] = [
        "caller-speech-started", "caller-speech-stopped", "caller-interrupted", "agent-speech-started",
        "agent-speech-stopped", "response-create", "protocol-error",
    ];
    let text = |v: &Value, key: &str| v.get(key).is_some_and(Value::is_string);
    let number = |v: &Value, key: &str| v.get(key).is_some_and(Value::is_number);
    let list_of = |key: &str, required: bool, ok: &dyn Fn(&Value) -> bool| match record.get(key) {
        None => !required,
        Some(Value::Array(items)) => items.iter().all(ok),
        Some(_) => false,
    };
    if !record.is_object() {
        return Some("the record is not an object");
    }
    if !text(record, "callId") {
        return Some("callId must be a string");
    }
    if !record.get("agentId").and_then(Value::as_str).is_some_and(|id| !id.is_empty()) {
        return Some("agentId must be the bot's id");
    }
    if !record.get("realtimeConversationId").is_none_or(|v| v.is_null() || v.is_string()) {
        return Some("realtimeConversationId must be a string or null");
    }
    if !(number(record, "startedAtMs") && number(record, "endedAtMs") && number(record, "durationMs")) {
        return Some("startedAtMs, endedAtMs and durationMs must be numbers");
    }
    if !matches!(record.get("ending").and_then(Value::as_str), Some("hung-up" | "disconnected" | "failed")) {
        return Some("ending must be hung-up, disconnected or failed");
    }
    let turn = |t: &Value| text(t, "id") && text(t, "text") && number(t, "atMs") && matches!(t.get("speaker").and_then(Value::as_str), Some("user" | "assistant"));
    if !list_of("turns", true, &turn) {
        return Some("turns must be a list of {id, speaker, text, atMs}");
    }
    let nudge = |n: &Value| text(n, "id") && text(n, "request") && number(n, "atMs") && n.get("answer").is_some_and(|a| a.is_null() || a.is_string());
    if !list_of("nudges", true, &nudge) {
        return Some("nudges must be a list of {id, request, atMs, answer}");
    }
    let event = |e: &Value| number(e, "atMs") && e.get("kind").and_then(Value::as_str).is_some_and(|k| EVENTS.contains(&k));
    if !list_of("events", false, &event) {
        return Some("events must be a list of {atMs, kind} with a known kind");
    }
    let tool = |t: &Value| text(t, "id") && text(t, "name") && text(t, "argumentsJson") && number(t, "atMs");
    if !list_of("toolCalls", false, &tool) {
        return Some("toolCalls must be a list of {id, name, argumentsJson, atMs, result}");
    }
    let heard = |o: &Value| text(o, "id") && text(o, "text") && number(o, "atMs");
    if !list_of("overheard", false, &heard) {
        return Some("overheard must be a list of {id, text, atMs}");
    }
    None
}

/// `RecordGrokBotVoiceCall`: the client stores what happened in a call after it ended
/// (`record`: `{startedAtMs, events: [{atMs, kind}], ...}`, ground truth §4.5). The record is
/// kept (`/control/voice/records`) and the bot's chat gets its `voice-call` row.
pub fn record_call(ctx: &Ctx, req: pb::RecordGrokBotVoiceCallRequest) -> RpcResult<pb::RecordGrokBotVoiceCallResponse> {
    check_profile_b(ctx)?;
    let record = match req.record {
        Some(fields) => from_proto_value(&prost_types::Value { kind: Some(prost_types::value::Kind::StructValue(fields)) }),
        None => {
            ctx.violation("voice/record", "RecordGrokBotVoiceCall without a record");
            Value::Null
        }
    };
    // Production enforces the desktop's record schema (`SandVoiceCallRecords.isRecord`) and
    // answers anything else with `invalid_argument` (live, 2026-12).
    if let Some(problem) = record_problem(&record) {
        ctx.note(format!("call record refused: {problem}"));
        return Err(RpcError::new(Code::InvalidArgument, "Error"));
    }
    // The desktop's record carries no call id; the row gets the one of the account's last
    // realtime call, or a fresh one.
    let call_id = {
        let mut st = ctx.inner.st();
        let call_id = record
            .get("callId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| st.voice.calls.last().map(|c| c.call_id.clone()).filter(|id| !id.is_empty()))
            .unwrap_or_else(|| format!("call-{}", uuid::Uuid::new_v4()));
        st.voice.records.push(json!({"agent_id": req.agent_id, "call_id": call_id, "record": record}));
        call_id
    };
    if !crate::chats::add_voice_call_row(&ctx.inner, &req.agent_id, &call_id, &record) {
        return Err(RpcError::new(Code::NotFound, format!("no bot {:?}", req.agent_id)));
    }
    ctx.inner.bump();
    Ok(pb::RecordGrokBotVoiceCallResponse {})
}

// -------------------------------------------------------------------------------------------
// The realtime WebSocket
// -------------------------------------------------------------------------------------------

fn is_upgrade(ctx: &Ctx) -> bool {
    let has = |name: &str, token: &str| ctx.header(name).is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)));
    has("connection", "upgrade") && has("upgrade", "websocket")
}

/// `GET /v1/realtime[/bots/<agent>]` with a WebSocket upgrade.
pub async fn realtime(ctx: &Ctx, req: Request<Incoming>) -> Response<Body> {
    if !is_upgrade(ctx) {
        // The desktop probes this URL for reachability with a plain request.
        return json_response(426, &json!({"error": "this endpoint speaks WebSocket"}));
    }
    let Some(key) = ctx.header("sec-websocket-key").map(str::to_owned) else {
        return json_response(400, &json!({"error": "missing Sec-WebSocket-Key"}));
    };
    let cfg = ctx.inner.cfg();
    let offered: Vec<String> =
        ctx.header("sec-websocket-protocol").unwrap_or_default().split(',').map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect();
    let pick = |prefix: &str| offered.iter().find_map(|p| p.strip_prefix(prefix)).map(str::to_owned);
    let secret = pick("xai-client-secret.");
    let partner = pick("xai-partner-token.");
    let grant = pick("xai-cursor-grant.");
    let bots_path = ctx.path.strip_prefix("/v1/realtime/bots/").map(str::to_owned);
    if bots_path.is_none() && ctx.path != "/v1/realtime" {
        return json_response(404, &json!({"error": "not found"}));
    }
    for name in ["authorization", "x-cursor-checksum", "x-cursor-client-version"] {
        if ctx.headers.contains_key(name) {
            ctx.violation("voice/foreign-header", format!("the realtime socket belongs to another host and must not carry {name}"));
        }
    }
    if grant.is_some() && bots_path.is_none() {
        ctx.violation("voice/cursor-grant-path", "xai-cursor-grant is only allowed when the URL path starts with /v1/realtime/bots/");
    }

    let now_secs = ctx.inner.now_secs();
    let now_ms = ctx.inner.now_ms();
    let model = ctx.query_param("model").unwrap_or_default();
    let resume = ctx.query_param("conversation_id");
    let mut record = CallRecord {
        path: ctx.path.clone(),
        model: model.clone(),
        subprotocols_offered: offered.iter().map(|p| p.split('.').next().unwrap_or_default().to_owned() + ".<redacted>").collect(),
        opened_ms: now_ms,
        open: true,
        ..Default::default()
    };
    let mut refusal: Option<String> = None;
    let mut violations: Vec<(&str, String)> = Vec::new();
    let (call_idx, cmd_rx) = {
        let mut st = ctx.inner.st();
        let scripted = st.voice.dial_refusals.pop_front();
        match secret.as_ref().and_then(|s| st.voice.secrets.get_mut(s)) {
            None => refusal = Some("unauthenticated".into()),
            Some(s) if s.expires_at_secs <= now_secs => refusal = Some("unauthenticated".into()),
            Some(s) if s.used => {
                violations.push(("voice/secret-reused", "the client secret was used before; mint a new one for every dial".into()));
                refusal = Some("unauthenticated".into());
            }
            Some(s) => {
                s.used = true;
                record.call_id = s.call_id.clone();
                record.agent_id = s.agent_id.clone();
                record.server_run = s.server_run;
                if model != s.model {
                    violations.push(("voice/model", format!("query model={model:?}, the mint answered {:?}", s.model)));
                }
                if s.server_run {
                    let credential = grant.as_ref().or(partner.as_ref());
                    match &bots_path {
                        None => refusal = Some("call_not_found".into()),
                        Some(bot) if *bot != s.agent_id => refusal = Some("call_bot_mismatch".into()),
                        Some(_) if credential != s.grant.as_ref() => refusal = Some("permission_denied".into()),
                        Some(_) => {}
                    }
                } else if bots_path.is_some() {
                    refusal = Some("bot_call_not_enabled".into());
                }
            }
        }
        if let Some(code) = scripted {
            refusal = Some(code);
        }
        record.conversation_id = match &resume {
            Some(id) if st.voice.conversations.contains(id) => {
                record.resumed = true;
                id.clone()
            }
            Some(id) => {
                violations.push(("voice/conversation-id", format!("conversation_id {id:?} is not a conversation this server created")));
                id.clone()
            }
            None => format!("conv_{}", random_token(20)),
        };
        if !st.voice.conversations.contains(&record.conversation_id) {
            st.voice.conversations.push(record.conversation_id.clone());
        }
        record.refused = refusal.clone();
        record.subprotocol_selected = match cfg.voice_echo_subprotocol {
            EchoSubprotocol::First => offered.first().cloned(),
            EchoSubprotocol::None => None,
        };
        let idx = st.next_id();
        record.id = idx;
        let (tx, rx) = mpsc::unbounded_channel();
        // A refused dial is not a call that control commands could address.
        if refusal.is_none() {
            st.voice.live.insert(idx, tx);
        }
        let mut stored = record.clone();
        stored.subprotocol_selected = stored.subprotocol_selected.map(|p| p.split('.').next().unwrap_or_default().to_owned() + ".<redacted>");
        st.voice.calls.push(stored);
        (idx, rx)
    };
    for (rule, detail) in violations {
        ctx.violation(rule, detail);
    }

    let inner = ctx.inner.clone();
    let selected = record.subprotocol_selected.clone();
    let (log_id, path) = (ctx.id, ctx.path.clone());
    let conversation_id = record.conversation_id.clone();
    let server_run = record.server_run;
    tokio::spawn(async move {
        match hyper::upgrade::on(req).await {
            Ok(upgraded) => {
                let ws = WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
                let call = Call::new(inner.clone(), call_idx, log_id, path, conversation_id, server_run);
                call.run(ws, cmd_rx, refusal).await;
            }
            Err(e) => {
                if inner.verbose {
                    eprintln!("fakegrok: websocket upgrade failed: {e}");
                }
            }
        }
        let mut st = inner.st();
        st.voice.live.remove(&call_idx);
        if let Some(c) = st.voice.calls.iter_mut().find(|c| c.id == call_idx) {
            c.open = false;
        }
        drop(st);
        inner.bump();
    });

    let mut resp = Response::new(empty());
    *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let h = resp.headers_mut();
    h.insert(http::header::CONNECTION, HeaderValue::from_static("Upgrade"));
    h.insert(http::header::UPGRADE, HeaderValue::from_static("websocket"));
    h.insert("sec-websocket-accept", HeaderValue::from_str(&derive_accept_key(key.as_bytes())).expect("accept key"));
    if let Some(p) = selected.and_then(|p| HeaderValue::from_str(&p).ok()) {
        h.insert("sec-websocket-protocol", p);
    }
    resp
}

/// Energy-based voice activity detection over 20 ms blocks.
struct Vad {
    rate: u32,
    threshold: u32,
    min_speech_ms: u32,
    silence_ms: u32,
    carry: Vec<i16>,
    speaking: bool,
    speech_run_ms: u32,
    silence_run_ms: u32,
    /// Position in the input stream.
    pub at_ms: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum VadEvent {
    Started { at_ms: u64 },
    Stopped { at_ms: u64 },
}

impl Vad {
    fn new(rate: u32, threshold: u32, min_speech_ms: u32, silence_ms: u32) -> Self {
        Self { rate, threshold, min_speech_ms, silence_ms, carry: Vec::new(), speaking: false, speech_run_ms: 0, silence_run_ms: 0, at_ms: 0 }
    }

    fn feed(&mut self, samples: &[i16]) -> Vec<VadEvent> {
        let block = (self.rate / 50).max(1) as usize;
        self.carry.extend_from_slice(samples);
        let mut events = Vec::new();
        let mut pos = 0;
        while self.carry.len() - pos >= block {
            let chunk = &self.carry[pos..pos + block];
            pos += block;
            let level = chunk.iter().map(|s| u64::from(s.unsigned_abs())).sum::<u64>() / block as u64;
            self.at_ms += 20;
            if level >= u64::from(self.threshold) {
                self.speech_run_ms += 20;
                self.silence_run_ms = 0;
                if !self.speaking && self.speech_run_ms >= self.min_speech_ms {
                    self.speaking = true;
                    events.push(VadEvent::Started { at_ms: self.at_ms.saturating_sub(u64::from(self.speech_run_ms)) });
                }
            } else {
                self.silence_run_ms += 20;
                self.speech_run_ms = 0;
                if self.speaking && self.silence_run_ms >= self.silence_ms {
                    self.speaking = false;
                    events.push(VadEvent::Stopped { at_ms: self.at_ms.saturating_sub(u64::from(self.silence_run_ms)) });
                }
            }
        }
        self.carry.drain(..pos);
        events
    }
}

/// Serialises an event object with its `type` key first, the rest in the usual order.
fn type_first(event: &Value) -> String {
    let Some(map) = event.as_object() else { return event.to_string() };
    let mut out = String::from("{");
    if let Some(ty) = map.get("type") {
        out.push_str("\"type\":");
        out.push_str(&ty.to_string());
    }
    for (key, value) in map.iter().filter(|(k, _)| k.as_str() != "type") {
        if out.len() > 1 {
            out.push(',');
        }
        out.push_str(&Value::String(key.clone()).to_string());
        out.push(':');
        out.push_str(&value.to_string());
    }
    out.push('}');
    out
}

struct Reply {
    response_id: String,
    item_id: String,
    audio: Vec<u8>,
    sent: usize,
    transcript: String,
    transcript_sent: usize,
    next: tokio::time::Instant,
    /// Called at the end of the audio (`VoiceScript::speak_then_call`): name, arguments.
    tool: Option<(String, String)>,
    no_done: bool,
}

struct Call {
    inner: Arc<Inner>,
    idx: u64,
    log_id: u64,
    path: String,
    conversation_id: String,
    server_run: bool,
    session_seen: bool,
    in_rate: u32,
    out_rate: u32,
    vad: Vad,
    pcm_in: Vec<u8>,
    turn_start: usize,
    reply: Option<Reply>,
    last_item: Option<String>,
    /// Every reply item of this call.
    reply_items: Vec<String>,
    turn_item: Option<String>,
    response_ids: Vec<String>,
    counter: u32,
    /// News (`async_update.add`) that arrived while a reply was going: spoken after it.
    pending_news: VecDeque<String>,
}

type Ws = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

impl Call {
    fn new(inner: Arc<Inner>, idx: u64, log_id: u64, path: String, conversation_id: String, server_run: bool) -> Self {
        let cfg = inner.cfg();
        Self {
            vad: Vad::new(24_000, cfg.voice_vad_threshold, cfg.voice_vad_min_speech_ms, cfg.voice_vad_silence_ms),
            inner,
            idx,
            log_id,
            path,
            conversation_id,
            server_run,
            session_seen: false,
            in_rate: 24_000,
            out_rate: 24_000,
            pcm_in: Vec::new(),
            turn_start: 0,
            reply: None,
            last_item: None,
            reply_items: Vec::new(),
            turn_item: None,
            response_ids: Vec::new(),
            counter: 0,
            pending_news: VecDeque::new(),
        }
    }

    fn violation(&self, rule: &str, detail: impl Into<String>) {
        self.inner.violation(self.log_id, &self.path, rule, detail);
    }

    fn with_record(&self, f: impl FnOnce(&mut CallRecord)) {
        let mut st = self.inner.st();
        if let Some(c) = st.voice.calls.iter_mut().find(|c| c.id == self.idx) {
            f(c);
        }
    }

    fn id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}_{:04}{}", self.counter, random_token(8))
    }

    /// Sends one server event. `false` if the socket is gone.
    async fn send(&self, ws: &mut Ws, mut event: Value) -> bool {
        let ty = event["type"].as_str().unwrap_or_default().to_owned();
        event["event_id"] = json!(format!("event_{}", random_token(12)));
        self.with_record(|c| {
            let is_delta = ty.ends_with("audio.delta") || ty.ends_with("transcript.delta");
            if !(is_delta && c.server_events.last() == Some(&ty)) {
                c.server_events.push(ty.clone());
            }
        });
        let text = if self.inner.cfg().voice_type_first { type_first(&event) } else { event.to_string() };
        ws.send(WsMessage::text(text)).await.is_ok()
    }

    fn names(&self) -> (&'static str, &'static str) {
        // Both spellings are handled by the desktop; the newer one is the default.
        if self.inner.cfg().voice_legacy_event_names {
            ("response.audio", "response.audio_transcript")
        } else {
            ("response.output_audio", "response.output_audio_transcript")
        }
    }

    async fn run(mut self, mut ws: Ws, mut cmd_rx: mpsc::UnboundedReceiver<CallCommand>, refusal: Option<String>) {
        if let Some(code) = refusal {
            // ASSUMPTION: a refused dial gets an error event and close code 4435 with the
            // refusal code as reason.
            self.send(&mut ws, json!({"type": "error", "error": {"type": "bot_call_error", "code": code, "message": format!("call refused: {code}")}})).await;
            self.close(&mut ws, 4435, &code, "server").await;
            return;
        }
        let cfg = self.inner.cfg();
        let session_id = format!("sess_{}", random_token(16));
        let hello = [
            json!({"type": "session.created", "session": {"id": session_id, "object": "realtime.session", "model": cfg.voice_model}}),
            json!({"type": "conversation.created", "conversation": {"id": self.conversation_id, "object": "realtime.conversation"}}),
        ];
        for event in hello {
            if !self.send(&mut ws, event).await {
                return;
            }
        }
        let mut ping = tokio::time::interval(Duration::from_millis(cfg.voice_ping_interval_ms.max(50)));
        ping.tick().await;
        let far = Duration::from_secs(3600);
        loop {
            let reply_due = self.reply.as_ref().map_or_else(|| tokio::time::Instant::now() + far, |r| r.next);
            tokio::select! {
                msg = ws.next() => match msg {
                    Some(Ok(WsMessage::Text(text))) => {
                        if !self.on_text(&mut ws, text.as_str()).await {
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Binary(_))) => {
                        self.violation("voice/binary-frame", "binary WebSocket frame; the protocol is JSON text frames");
                        self.send(&mut ws, json!({"type": "error", "error": {"type": "invalid_request_error", "code": "invalid_frame", "message": "binary frames are not supported"}})).await;
                    }
                    Some(Ok(WsMessage::Close(frame))) => {
                        let (code, reason) = frame.map_or((1005, String::new()), |f| (u16::from(f.code), f.reason.to_string()));
                        let now = self.inner.now_ms();
                        self.with_record(|c| {
                            c.closed_by = Some("client".into());
                            c.close_code = Some(code);
                            c.close_reason = Some(reason);
                            c.closed_ms = Some(now);
                        });
                        let _ = ws.close(None).await;
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        self.with_record(|c| {
                            if c.closed_by.is_none() {
                                c.closed_by = Some("client (connection dropped)".into());
                            }
                        });
                        break;
                    }
                },
                cmd = cmd_rx.recv() => match cmd {
                    Some(CallCommand::Close { code, reason }) => {
                        self.close(&mut ws, code, &reason, "server").await;
                        break;
                    }
                    Some(CallCommand::Drop) => {
                        self.with_record(|c| c.closed_by = Some("server (connection dropped)".into()));
                        break;
                    }
                    Some(CallCommand::Say { text, ms }) => {
                        let script = VoiceScript { reply_transcript: text, reply_ms: ms, ..Default::default() };
                        if !self.start_reply(&mut ws, script, Some("async_update")).await {
                            break;
                        }
                    }
                    Some(CallCommand::Error { code, message }) => {
                        let ty = if code == "usage_exhausted" { "bot_call_error" } else { "server_error" };
                        if !self.send(&mut ws, json!({"type": "error", "error": {"type": ty, "code": code, "message": message}})).await {
                            break;
                        }
                    }
                    None => break,
                },
                () = tokio::time::sleep_until(reply_due) => {
                    if !self.pump_reply(&mut ws).await {
                        break;
                    }
                }
                _ = ping.tick(), if cfg.voice_ping_interval_ms > 0 => {
                    if !self.send(&mut ws, json!({"type": "ping", "timestamp": self.inner.now_ms()})).await {
                        break;
                    }
                }
            }
        }
        self.finish();
    }

    async fn close(&self, ws: &mut Ws, code: u16, reason: &str, by: &str) {
        self.with_record(|c| {
            c.closed_by = Some(by.to_owned());
            c.close_code = Some(code);
            c.close_reason = Some(reason.to_owned());
        });
        let frame = CloseFrame { code: CloseCode::from(code), reason: reason.to_owned().into() };
        let _ = ws.close(Some(frame)).await;
        // Let the close handshake finish.
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            while let Some(Ok(_)) = ws.next().await {}
        })
        .await;
    }

    fn finish(&mut self) {
        let pcm = std::mem::take(&mut self.pcm_in);
        let recording = (!pcm.is_empty()).then(|| {
            let meta = json!({"call": self.idx, "conversation_id": self.conversation_id, "server_run": self.server_run});
            record(&self.inner, NewRecording { source: "voice_call", sample_rate: self.in_rate, pcm, mime_type: "audio/pcm", meta, ..Default::default() })
        });
        self.with_record(|c| c.recording = recording);
    }

    /// Handles one client event. `false` ends the call.
    async fn on_text(&mut self, ws: &mut Ws, text: &str) -> bool {
        let Ok(event) = serde_json::from_str::<Value>(text) else {
            self.violation("voice/not-json", "text frame that is not JSON");
            return self.send(ws, json!({"type": "error", "error": {"type": "invalid_request_error", "code": "invalid_json", "message": "frame is not JSON"}})).await;
        };
        let ty = event["type"].as_str().unwrap_or_default().to_owned();
        if ty == "input_audio_buffer.append" {
            return self.on_audio(ws, &event).await;
        }
        self.with_record(|c| c.client_events.push(event.clone()));
        match ty.as_str() {
            "session.update" => {
                let session = event["session"].clone();
                if session["turn_detection"]["type"] != "server_vad" {
                    self.violation("voice/turn-detection", "session.turn_detection.type must be \"server_vad\" (the only mode known to work)");
                }
                for (dir, rate) in [("input", &mut self.in_rate), ("output", &mut self.out_rate)] {
                    let format = &session["audio"][dir]["format"];
                    if format["type"] != "audio/pcm" {
                        self.inner.violation(self.log_id, &self.path, "voice/audio-format", format!("session.audio.{dir}.format.type must be \"audio/pcm\""));
                    }
                    match format["rate"].as_u64() {
                        Some(24_000) => *rate = 24_000,
                        // the caller's audio at 16 kHz: accepted by the service and
                        // recognised as at 24 kHz (two live calls, 2026-12-10)
                        Some(16_000) if dir == "input" => *rate = 16_000,
                        Some(other) => {
                            self.inner.violation(
                                self.log_id,
                                &self.path,
                                "voice/sample-rate",
                                format!("session.audio.{dir}.format.rate is {other}; only 24000 (and 16000 for the input) are known to work (the emulator honours it)"),
                            );
                            *rate = (other as u32).clamp(8000, 48_000);
                        }
                        None => self.inner.violation(self.log_id, &self.path, "voice/sample-rate", format!("session.audio.{dir}.format.rate is missing")),
                    }
                }
                if self.server_run && (session.get("instructions").is_some() || session.get("tools").is_some()) {
                    self.violation("voice/server-run-session", "a server-run call sends the short session.update: no instructions, no tools");
                }
                let cfg = self.inner.cfg();
                self.vad = Vad::new(self.in_rate, cfg.voice_vad_threshold, cfg.voice_vad_min_speech_ms, cfg.voice_vad_silence_ms);
                self.session_seen = true;
                self.with_record(|c| c.session = session.clone());
                self.send(ws, json!({"type": "session.updated", "session": session})).await
            }
            "input_audio_buffer.commit" => {
                // Not used by the desktop (turn taking is server VAD); a push-to-talk client may.
                self.vad.speaking = false;
                self.end_turn(ws, self.vad.at_ms).await
            }
            "input_audio_buffer.clear" => {
                self.turn_start = self.pcm_in.len();
                self.send(ws, json!({"type": "input_audio_buffer.cleared"})).await
            }
            "response.create" => {
                if let Some(r) = &self.reply {
                    // As the service does: one response at a time.
                    let id = r.response_id.clone();
                    return self.send(ws, json!({"type": "error", "error": {"type": "invalid_request_error", "code": "conversation_already_has_active_response", "message": format!("Conversation already has an active response in progress: {id}")}})).await;
                }
                let script = self.next_script();
                self.start_reply(ws, script, None).await
            }
            "response.cancel" => {
                if let Some(r) = self.reply.take() {
                    return self.send(ws, json!({"type": "response.cancelled", "response_id": r.response_id})).await;
                }
                true
            }
            "conversation.item.truncate" => {
                // After quick barge-ins the desktop truncates the item it was *playing*, which
                // can be older than the newest reply: any reply item of this call is fine.
                if !event["item_id"].as_str().is_some_and(|id| self.reply_items.iter().any(|i| i == id)) {
                    self.violation("voice/truncate-item", format!("truncate names item {:?}, which is not a reply item of this call (the last one is {:?})", event["item_id"], self.last_item));
                }
                if !event["audio_end_ms"].is_u64() {
                    self.violation("voice/truncate-audio-end", "conversation.item.truncate needs audio_end_ms (how much of the reply was played)");
                }
                self.with_record(|c| c.truncations.push(event.clone()));
                self.send(ws, json!({"type": "conversation.item.truncated", "item_id": event["item_id"], "content_index": 0, "audio_end_ms": event["audio_end_ms"]})).await
            }
            "conversation.item.create" => {
                let id = self.id("item");
                let mut item = event["item"].clone();
                item["id"] = json!(id);
                if !self.send(ws, json!({"type": "conversation.item.added", "item": item})).await {
                    return false;
                }
                // A tool result is followed by the model's spoken answer — unless the service is
                // strict (`voice_strict_tools`): then the client asks for it.
                if event["item"]["type"] == "function_call_output" && !self.inner.cfg().voice_strict_tools {
                    let script = self.next_script();
                    return self.start_reply(ws, script, None).await;
                }
                true
            }
            "response.audio.delta.playback_completed" => {
                if !self.server_run {
                    self.violation("voice/playback-completed", "response.audio.delta.playback_completed is for server-run calls only");
                }
                let known = event["response_id"].as_str().is_some_and(|id| self.response_ids.iter().any(|r| r == id));
                if !known {
                    self.violation("voice/playback-completed", format!("playback_completed for unknown response {:?}", event["response_id"]));
                }
                self.with_record(|c| c.playback_completed += 1);
                true
            }
            "async_update.add" => {
                // The desktop's news for the model (`{event_id, async_update: {topic, payload:
                // [{message: {type: "text", content}, timestampMs}]}}`): the service decides
                // when to speak it and begins that response itself.
                let update = &event["async_update"];
                let texts: Vec<String> = update["payload"]
                    .as_array()
                    .map(|items| items.iter().filter_map(|i| i["message"]["content"].as_str().map(str::to_owned)).collect())
                    .unwrap_or_default();
                let well_formed = event["event_id"].as_str().is_some_and(|id| !id.is_empty())
                    && update["topic"].is_string()
                    && !texts.is_empty()
                    && update["payload"].as_array().is_some_and(|items| {
                        items.iter().all(|i| i["message"]["type"] == "text" && i["timestampMs"].is_u64())
                    });
                if !well_formed {
                    self.violation("voice/async-update", format!("malformed async_update.add: {event}"));
                    return true;
                }
                self.inner.st().voice.async_updates.push(event.clone());
                if update["trigger_response"] == false {
                    return true;
                }
                let text = texts.join(" ");
                if self.reply.is_some() {
                    self.pending_news.push_back(text);
                    return true;
                }
                self.speak_news(ws, text).await
            }
            other => {
                self.violation("voice/unknown-event", format!("client event type {other:?}"));
                self.send(ws, json!({"type": "error", "error": {"type": "invalid_request_error", "code": "unknown_event", "message": format!("unknown event type {other:?}")}})).await
            }
        }
    }

    async fn on_audio(&mut self, ws: &mut Ws, event: &Value) -> bool {
        let Some(bytes) = event["audio"].as_str().and_then(b64::decode) else {
            self.violation("voice/audio-base64", "input_audio_buffer.append without base64 audio");
            return true;
        };
        if !self.session_seen {
            self.violation("voice/audio-before-session", "audio before session.update");
            self.session_seen = true;
        }
        if bytes.len() % 2 != 0 {
            self.violation("voice/odd-audio", format!("audio append of {} bytes; PCM16 samples are 2 bytes", bytes.len()));
        }
        let samples: Vec<i16> = bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        self.pcm_in.extend_from_slice(&bytes[..samples.len() * 2]);
        let in_ms = self.pcm_in.len() as u64 * 1000 / (u64::from(self.in_rate) * 2);
        self.with_record(|c| {
            c.audio_appends += 1;
            c.audio_in_ms = in_ms;
        });
        for vad_event in self.vad.feed(&samples) {
            let ok = match vad_event {
                VadEvent::Started { at_ms } => self.on_speech_started(ws, at_ms).await,
                VadEvent::Stopped { at_ms } => self.end_turn(ws, at_ms).await,
            };
            if !ok {
                return false;
            }
        }
        true
    }

    async fn on_speech_started(&mut self, ws: &mut Ws, at_ms: u64) -> bool {
        let item = self.id("item");
        self.last_user_item(&item);
        if !self.send(ws, json!({"type": "input_audio_buffer.speech_started", "audio_start_ms": at_ms, "item_id": item})).await {
            return false;
        }
        // Barge-in: the user talks over the reply.
        if let Some(r) = self.reply.take() {
            self.with_record(|c| c.interruptions += 1);
            // ASSUMPTION: an interrupted response ends with response.done, status "cancelled".
            return self.send(ws, json!({"type": "response.done", "response": {"id": r.response_id, "status": "cancelled"}})).await;
        }
        true
    }

    fn last_user_item(&mut self, item: &str) {
        self.turn_item = Some(item.to_owned());
    }

    async fn end_turn(&mut self, ws: &mut Ws, at_ms: u64) -> bool {
        let heard_bytes = self.pcm_in.len() - self.turn_start;
        self.turn_start = self.pcm_in.len();
        if heard_bytes == 0 {
            return true;
        }
        let item = match self.turn_item.take() {
            Some(i) => i,
            None => self.id("item"),
        };
        let script = self.next_script();
        let heard_ms = heard_bytes as u64 * 1000 / (u64::from(self.in_rate) * 2);
        let transcript = script.user_transcript.clone().unwrap_or_else(|| format!("({:.1} s of speech)", heard_ms as f64 / 1000.0));
        self.with_record(|c| c.turns += 1);
        let events = [
            json!({"type": "input_audio_buffer.speech_stopped", "audio_end_ms": at_ms, "item_id": item}),
            json!({"type": "input_audio_buffer.committed", "item_id": item}),
            json!({"type": "conversation.item.added", "item": {"id": item, "type": "message", "role": "user", "content": [{"type": "input_audio", "transcript": null}]}}),
            json!({"type": "conversation.item.input_audio_transcription.completed", "item_id": item, "content_index": 0, "transcript": transcript}),
        ];
        for event in events {
            if !self.send(ws, event).await {
                return false;
            }
        }
        self.start_reply(ws, script, None).await
    }

    fn next_script(&self) -> VoiceScript {
        self.inner.st().voice.scripts.pop_front().unwrap_or_default()
    }

    async fn start_reply(&mut self, ws: &mut Ws, script: VoiceScript, trigger: Option<&str>) -> bool {
        let cfg = self.inner.cfg();
        if let Some(code) = script.error_code {
            let ty = if code == "usage_exhausted" { "bot_call_error" } else { "server_error" };
            return self.send(ws, json!({"type": "error", "error": {"type": ty, "code": code, "message": "scripted error"}})).await;
        }
        if let Some(old) = self.reply.take() {
            if !self.send(ws, json!({"type": "response.done", "response": {"id": old.response_id, "status": "cancelled"}})).await {
                return false;
            }
        }
        let response_id = self.id("resp");
        let item_id = self.id("item");
        self.response_ids.push(response_id.clone());
        let mut created = json!({"type": "response.created", "response": {"id": response_id, "status": "in_progress"}});
        if let Some(t) = trigger {
            created["response"]["metadata"] = json!({"trigger": t});
        }
        if !self.send(ws, created).await {
            return false;
        }
        let tool = script.tool_name.map(|name| (name, script.tool_arguments.unwrap_or_else(|| r#"{"request":"check the weather"}"#.into())));
        if let Some((name, arguments)) = tool.clone().filter(|_| !script.speak_then_call) {
            let call_id = self.id("call");
            return self
                .send(ws, json!({"type": "response.function_call_arguments.done", "response_id": response_id, "item_id": item_id, "call_id": call_id, "name": name, "arguments": arguments}))
                .await
                && (script.no_done || self.send(ws, json!({"type": "response.done", "response": {"id": response_id, "status": "completed"}})).await);
        }
        let ms = script.reply_ms.unwrap_or(cfg.voice_reply_ms);
        let transcript = script.reply_transcript.unwrap_or_else(|| "This is the fake voice bot speaking.".into());
        self.last_item = Some(item_id.clone());
        self.reply_items.push(item_id.clone());
        self.reply = Some(Reply {
            response_id,
            item_id,
            audio: samples_to_bytes(&beeps(self.out_rate, ms)),
            sent: 0,
            transcript,
            transcript_sent: 0,
            next: tokio::time::Instant::now(),
            tool,
            no_done: script.no_done,
        });
        true
    }

    /// The model speaks news it was given (`async_update.add`): a response of its own.
    async fn speak_news(&mut self, ws: &mut Ws, text: String) -> bool {
        let script = VoiceScript { reply_transcript: Some(text), ..Default::default() };
        self.start_reply(ws, script, Some("async_update")).await
    }

    /// Sends the next slice of the reply, or finishes it.
    async fn pump_reply(&mut self, ws: &mut Ws) -> bool {
        let cfg = self.inner.cfg();
        let (audio_name, text_name) = self.names();
        let Some(mut r) = self.reply.take() else { return true };
        let slice_bytes = (self.out_rate as usize * 2 * cfg.voice_delta_ms.max(10) as usize / 1000) & !1;
        if r.sent < r.audio.len() {
            let end = (r.sent + slice_bytes).min(r.audio.len());
            // The transcript advances in step with the audio.
            let text_end = if end == r.audio.len() { r.transcript.len() } else { r.transcript.len() * end / r.audio.len() };
            let mut text_end = text_end.max(r.transcript_sent);
            while !r.transcript.is_char_boundary(text_end) {
                text_end += 1;
            }
            if text_end > r.transcript_sent {
                let delta = &r.transcript[r.transcript_sent..text_end];
                if !self.send(ws, json!({"type": format!("{text_name}.delta"), "response_id": r.response_id, "item_id": r.item_id, "output_index": 0, "content_index": 0, "delta": delta})).await {
                    return false;
                }
                r.transcript_sent = text_end;
            }
            let delta = b64::encode(&r.audio[r.sent..end]);
            if !self.send(ws, json!({"type": format!("{audio_name}.delta"), "response_id": r.response_id, "item_id": r.item_id, "output_index": 0, "content_index": 0, "delta": delta})).await {
                return false;
            }
            let out_ms = (end - r.sent) as u64 * 1000 / (u64::from(self.out_rate) * 2);
            self.with_record(|c| c.audio_out_ms += out_ms);
            r.sent = end;
            r.next += Duration::from_secs_f64(f64::from(cfg.voice_delta_ms.max(10)) / 1000.0 / cfg.voice_pace.max(0.1));
            self.reply = Some(r);
            return true;
        }
        let mut done = vec![
            json!({"type": format!("{audio_name}.done"), "response_id": r.response_id, "item_id": r.item_id}),
            json!({"type": format!("{text_name}.done"), "response_id": r.response_id, "item_id": r.item_id, "transcript": r.transcript}),
        ];
        if let Some((name, arguments)) = r.tool.take() {
            let (item_id, call_id) = (self.id("item"), self.id("call"));
            done.push(json!({"type": "response.function_call_arguments.done", "response_id": r.response_id, "item_id": item_id, "call_id": call_id, "name": name, "arguments": arguments}));
        }
        if !r.no_done {
            done.push(json!({"type": "response.done", "response": {"id": r.response_id, "status": "completed"}}));
        }
        for event in done {
            if !self.send(ws, event).await {
                return false;
            }
        }
        match self.pending_news.pop_front() {
            Some(text) => self.speak_news(ws, text).await,
            None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_detects_a_turn() {
        let mut vad = Vad::new(24_000, 600, 60, 300);
        let silence = vec![0i16; 24_000 / 2]; // 500 ms
        let speech = beeps(24_000, 160); // one beep: 160 ms of tone
        assert!(vad.feed(&silence).is_empty());
        let started = vad.feed(&speech);
        assert!(matches!(started[..], [VadEvent::Started { at_ms }] if (480..=560).contains(&at_ms)), "{started:?}");
        // Short gaps inside speech do not end the turn.
        assert!(vad.feed(&vec![0i16; 24_000 / 10]).is_empty());
        assert!(vad.feed(&speech).is_empty());
        let stopped = vad.feed(&silence);
        assert!(matches!(stopped[..], [VadEvent::Stopped { .. }]), "{stopped:?}");
        assert!(vad.feed(&silence).is_empty());
    }

    #[test]
    fn vad_handles_odd_block_sizes() {
        let mut vad = Vad::new(24_000, 600, 60, 300);
        let speech = beeps(24_000, 160);
        let mut events = Vec::new();
        for chunk in speech.chunks(77) {
            events.extend(vad.feed(chunk));
        }
        for chunk in vec![0i16; 12_000].chunks(333) {
            events.extend(vad.feed(chunk));
        }
        assert_eq!(events.len(), 2, "{events:?}");
    }

    #[test]
    fn type_first_serialisation() {
        let event = json!({"delta": "QUJD", "type": "response.output_audio.delta", "a": {"type": "x", "b": [1, null]}});
        let text = type_first(&event);
        assert!(text.starts_with(r#"{"type":"response.output_audio.delta","#), "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), event);
        assert_eq!(type_first(&json!({})), "{}");
        assert_eq!(type_first(&json!({"x": 1})), r#"{"x":1}"#);
    }

    #[test]
    fn struct_values_round_trip() {
        let v = json!({"a": [1.0, "x", null, true], "b": {"c": 2.5}});
        assert_eq!(from_proto_value(&to_proto_value(&v)), v);
    }
}
