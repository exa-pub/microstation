//! The backend's part of an **app-run** voice call, as the desktop client (1.9.0) performs it
//! (`docs/decisions/grok-service.md`, `docs/decisions/grok-service.md`):
//!
//! 1. `GrokBotService/VoiceCallHarnessSession` ([`session_request`]) answers with the prompt and
//!    the tools of the call; [`session_tools_json`] turns the tools into what
//!    [`crate::call::CallConfig::tools_json`] takes.
//! 2. `GrokBotService/MintSandVoiceCallSecret` with an **empty** request ([`mint_request`]).
//! 3. The realtime socket ([`crate::call::CallSession`]). Every
//!    [`crate::call::CallEvent::ToolCall`] goes to `GrokBotService/VoiceCallHarnessTool`
//!    ([`tool_request`]) and its answer back into the call ([`tool_output`] →
//!    [`crate::call::CallSession::send_tool_result`]).
//! 4. After the hang-up: `GrokBotService/RecordGrokBotVoiceCall` ([`CallRecorder`]) — the chat
//!    then shows its voice-call row — and a last `VoiceCallHarnessTool` that tells the bot the
//!    line is closed ([`farewell_request`]).
//!
//! This module only builds and reads the messages. The RPCs themselves are ordinary unary
//! calls of the signed-in user: the embedder sends them through `grokclient`
//! (`Session::unary`), on the connection it already has.
//!
//! A **server-run** call needs none of this: mint with [`server_run_mint_request`]; if the
//! answer says `server_run`, dial and move audio.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use grokpb::aiserver::v1 as pb;
use grokpb::prost_types::value::Kind;
use grokpb::prost_types::{ListValue, Struct, Value};

/// What the desktop tells the bot when the caller hangs up.
pub const FAREWELL: &str =
    "The call ended. This channel is closed from now on, so anything still owed goes in the chat.";

/// The tool that hands work to the bot (the desktop's own handling: [`task_request`],
/// [`receipt`], [`relay_request`], [`relay_outcome`]).
pub const SEND_TASK: &str = "send_task";

/// The tool with which the voice model ends the call: the client tells the harness, lets the
/// good-bye play out and hangs up itself (close 1000). Nothing goes back into the call.
pub const END_THE_CALL: &str = "end_the_call";

/// `async_update.add` topic of news for the call (the outcome of handed-on work).
pub const WORK_LANDED: &str = "work_landed";

/// What the model is told when a hand-off could not be delivered (the desktop's words).
pub const RELAY_UNREACHABLE: &str =
    "That did not come back. Say you could not get to it, and offer to try again.";

/// The longest `send_task` request the desktop passes on, in characters.
pub const TASK_REQUEST_MAX: usize = 2000;

/// The chat channel of a call: what the bot writes to it is meant to be said in the call.
pub fn call_channel(call_id: &str) -> String {
    let mut out = String::from("voice:");
    out.push_str(call_id);
    out
}

/// `MintSandVoiceCallSecretRequest` of an app-run call: every field unset, as the desktop
/// sends it.
pub fn mint_request() -> pb::MintSandVoiceCallSecretRequest {
    pb::MintSandVoiceCallSecretRequest::default()
}

/// `MintSandVoiceCallSecretRequest` that asks for a server-run call (`call_id`:
/// `call-<uuidv4>`; `attempt` counts the mints of one call from 0). If the answer does not say
/// `server_run`, the call is app-run after all.
pub fn server_run_mint_request(
    agent_id: &str,
    call_id: &str,
    attempt: u32,
) -> pb::MintSandVoiceCallSecretRequest {
    pb::MintSandVoiceCallSecretRequest {
        model: String::new(),
        call_id: call_id.into(),
        agent_id: agent_id.into(),
        start_surface: pb::SandVoiceCallStartSurface::DesktopButton as i32,
        attempt: Some(attempt),
        accepts_server_run: true,
        accepts_server_run_cursor_grant: true,
    }
}

/// `VoiceCallHarnessSessionRequest` as the desktop sends it: the bot, its name and
/// description, the user's name if known, and `has_speed_setting`. (The desktop adds the
/// header `x-cursor-timezone` to this call.)
pub fn session_request(
    agent_id: &str,
    agent_name: &str,
    user_name: Option<&str>,
    description: Option<&str>,
) -> pb::VoiceCallHarnessSessionRequest {
    pb::VoiceCallHarnessSessionRequest {
        agent_id: agent_id.into(),
        agent_name: agent_name.into(),
        user_name: user_name.filter(|n| !n.is_empty()).map(String::from),
        description: description.filter(|d| !d.is_empty()).map(String::from),
        has_speed_setting: Some(true),
        ..Default::default()
    }
}

/// Why a harness session answer cannot be used. The desktop validates the answer against a
/// schema and refuses to dial otherwise; a device can be more forgiving, but an answer
/// without a prompt is not a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionProblem {
    /// `instructions` is empty.
    NoInstructions,
    /// A tool has no name.
    UnnamedTool,
}

/// Checks a `VoiceCallHarnessSessionResponse`. (`receipt`, which the desktop's schema
/// requires, is not needed by this client: see [`tool_output`].)
pub fn check_session(resp: &pb::VoiceCallHarnessSessionResponse) -> Result<(), SessionProblem> {
    if resp.instructions.trim().is_empty() {
        return Err(SessionProblem::NoInstructions);
    }
    if resp.tools.iter().any(|t| t.name.is_empty()) {
        return Err(SessionProblem::UnnamedTool);
    }
    Ok(())
}

/// The `tools` array of `session.update` as JSON text, from the harness session's tools:
/// `[{"type":"function","name":…,"description":…,"parameters":{…}}, …]`.
pub fn session_tools_json(tools: &[pb::VoiceCallToolDescriptor]) -> String {
    let mut out = String::from("[");
    for (i, tool) in tools.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"type\":");
        json_string(
            if tool.r#type.is_empty() {
                "function"
            } else {
                &tool.r#type
            },
            &mut out,
        );
        out.push_str(",\"name\":");
        json_string(&tool.name, &mut out);
        if !tool.description.is_empty() {
            out.push_str(",\"description\":");
            json_string(&tool.description, &mut out);
        }
        out.push_str(",\"parameters\":");
        match &tool.parameters {
            Some(fields) => struct_to_json(fields, &mut out),
            None => out.push_str("{\"type\":\"object\",\"properties\":{}}"),
        }
        out.push('}');
    }
    out.push(']');
    out
}

/// What the line looked like when a tool was called (`VoiceCallLineState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Line {
    /// The caller spoke last.
    pub they_just_talked: bool,
    /// The bot already said something in this turn.
    pub already_spoke_this_turn: bool,
    /// News of handed-on work was passed into the call and has not been spoken yet.
    pub news_owed: bool,
    /// The receipt of a hand-off was asked to be spoken and has not been yet.
    pub receipt_owed: bool,
}

impl Line {
    fn proto(self) -> pb::VoiceCallLineState {
        pb::VoiceCallLineState {
            they_just_talked: self.they_just_talked,
            news_owed: self.news_owed,
            receipt_owed: self.receipt_owed,
            already_spoke_this_turn: self.already_spoke_this_turn,
        }
    }
}

/// The `request` of a `send_task` call, checked as the desktop checks it (a non-empty string,
/// trimmed, at most [`TASK_REQUEST_MAX`] characters). `Err`: what to answer the model instead
/// (`{"error": …}`, [`error_output`]).
pub fn task_request(arguments: &str) -> Result<String, &'static str> {
    let request = match json_to_value(arguments).and_then(|v| match v.kind {
        Some(Kind::StructValue(mut fields)) => fields.fields.remove("request"),
        _ => None,
    }) {
        Some(Value {
            kind: Some(Kind::StringValue(text)),
        }) => text,
        _ => return Err("missing request"),
    };
    let request = request.trim();
    if request.is_empty() {
        return Err("missing request");
    }
    if request.chars().count() > TASK_REQUEST_MAX {
        return Err("The task was not sent: request exceeds 2000 characters. Reformulate it within the limit while preserving every constraint, especially prohibitions and approval requirements. Do not drop constraints or split the task into executable pieces. Ask the caller to clarify if it cannot fit safely.");
    }
    Ok(request.into())
}

/// The session's receipt of a hand-off: the `function_call_output` that closes a `send_task`
/// at once (`{"receipt": …}`), and the instructions of the response that speaks it (`None`:
/// none given). Without a receipt in the session: the desktop's "under way".
pub fn receipt(session: &pb::VoiceCallHarnessSessionResponse) -> (String, Option<String>) {
    let mut output = String::from("{\"receipt\":");
    let receipt = session.receipt.as_ref();
    let text = receipt
        .and_then(|r| r.output.as_ref())
        .map(|o| o.receipt.as_str())
        .filter(|t| !t.is_empty())
        .unwrap_or("under way");
    json_string(text, &mut output);
    output.push('}');
    let instructions = receipt
        .map(|r| r.instructions.clone())
        .filter(|i| !i.trim().is_empty());
    (output, instructions)
}

/// `VoiceCallHarnessToolRequest` that relays a checked `send_task` request to the bot.
pub fn relay_request(
    agent_id: &str,
    call_id: &str,
    request: &str,
    line: Line,
) -> pb::VoiceCallHarnessToolRequest {
    let mut fields = BTreeMap::new();
    fields.insert(
        "request".to_string(),
        Value {
            kind: Some(Kind::StringValue(request.into())),
        },
    );
    pb::VoiceCallHarnessToolRequest {
        agent_id: agent_id.into(),
        call_id: call_id.into(),
        name: SEND_TASK.into(),
        input: Some(Value {
            kind: Some(Kind::StructValue(Struct { fields })),
        }),
        line: Some(line.proto()),
        ended: None,
    }
}

/// What became of a relayed request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relay {
    /// The bot has it: its answer comes later, in the chat (channel [`call_channel`]).
    Accepted,
    /// It did not get through: this is to be said in the call (news, [`WORK_LANDED`]).
    Declined(String),
}

/// Reads the harness's answer to a relay (`{"relay": "accepted" | "refused" | …, "spoken": …}`).
/// Anything but a served acceptance is declined, with the harness's `spoken` text or
/// [`RELAY_UNREACHABLE`].
pub fn relay_outcome(resp: &pb::VoiceCallHarnessToolResponse) -> Relay {
    let fields = match (&resp.output, resp.kind) {
        (
            Some(Value {
                kind: Some(Kind::StructValue(fields)),
            }),
            k,
        ) if k == pb::VoiceCallHarnessToolOutcomeKind::Served as i32 => Some(fields),
        _ => None,
    };
    let text = |key: &str| match fields.and_then(|f| f.fields.get(key)) {
        Some(Value {
            kind: Some(Kind::StringValue(s)),
        }) => Some(s.as_str()),
        _ => None,
    };
    if text("relay") == Some("accepted") {
        return Relay::Accepted;
    }
    Relay::Declined(
        text("spoken")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(RELAY_UNREACHABLE)
            .into(),
    )
}

/// `VoiceCallHarnessToolRequest` for a tool the voice model called. `arguments` is the JSON
/// text of [`crate::call::CallEvent::ToolCall`]; text that is not JSON is passed on as a
/// string (the harness answers `INVALID_INPUT`).
pub fn tool_request(
    agent_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
    line: Line,
) -> pb::VoiceCallHarnessToolRequest {
    pb::VoiceCallHarnessToolRequest {
        agent_id: agent_id.into(),
        call_id: call_id.into(),
        name: name.into(),
        input: Some(json_to_value(arguments).unwrap_or(Value {
            kind: Some(Kind::StringValue(arguments.into())),
        })),
        line: Some(line.proto()),
        ended: None,
    }
}

/// The `output` of a `function_call_output` item for a harness answer: its `output` value as
/// JSON text (what the desktop does with `JSON.stringify`). An answer without output — or a
/// failed RPC, see [`tool_failure_output`] — still has to close the tool call.
pub fn tool_output(resp: &pb::VoiceCallHarnessToolResponse) -> String {
    let mut out = String::new();
    match &resp.output {
        Some(value) => value_to_json(value, &mut out),
        None => out.push_str("null"),
    }
    out
}

/// The `output` to give the voice model when the harness could not be reached.
pub fn tool_failure_output(reason: &str) -> String {
    let mut out = String::from("{\"ok\":false,\"error\":");
    json_string(reason, &mut out);
    out.push('}');
    out
}

/// `{"error": …}`: the `output` of a tool call the client itself refuses (the desktop's form).
pub fn error_output(reason: &str) -> String {
    let mut out = String::from("{\"error\":");
    json_string(reason, &mut out);
    out.push('}');
    out
}

/// The last `VoiceCallHarnessTool` of a call, sent after the caller hung up: `send_task` with
/// [`FAREWELL`] and `ended: "caller"`.
pub fn farewell_request(
    agent_id: &str,
    call_id: &str,
    already_spoke_this_turn: bool,
) -> pb::VoiceCallHarnessToolRequest {
    let mut fields = BTreeMap::new();
    fields.insert(
        "request".to_string(),
        Value {
            kind: Some(Kind::StringValue(FAREWELL.into())),
        },
    );
    pb::VoiceCallHarnessToolRequest {
        agent_id: agent_id.into(),
        call_id: call_id.into(),
        name: "send_task".into(),
        input: Some(Value {
            kind: Some(Kind::StructValue(Struct { fields })),
        }),
        line: Some(
            Line {
                already_spoke_this_turn,
                ..Line::default()
            }
            .proto(),
        ),
        ended: Some("caller".into()),
    }
}

/// What happened on the line, in the words of the desktop's call record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordEvent {
    CallerSpeechStarted,
    CallerSpeechStopped,
    AgentSpeechStarted,
    AgentSpeechStopped,
    CallerInterrupted,
}

impl RecordEvent {
    pub fn kind(self) -> &'static str {
        match self {
            RecordEvent::CallerSpeechStarted => "caller-speech-started",
            RecordEvent::CallerSpeechStopped => "caller-speech-stopped",
            RecordEvent::AgentSpeechStarted => "agent-speech-started",
            RecordEvent::AgentSpeechStopped => "agent-speech-stopped",
            RecordEvent::CallerInterrupted => "caller-interrupted",
        }
    }
}

/// Collects the record of a call for `RecordGrokBotVoiceCall`, in the form of the desktop's
/// record schema (`SandVoiceCallRecords.isRecord`), which production enforces — a record
/// without `agentId`, `turns` or `nudges`, or with another `ending`, is refused with
/// `invalid_argument` (live, 2026-12):
///
/// ```text
/// {callId, agentId, realtimeConversationId: string | null, startedAtMs, endedAtMs, durationMs,
///  ending: "hung-up" | "disconnected" | "failed",
///  turns: [{id, speaker: "user" | "assistant", text, atMs}], nudges: [],
///  events: [{atMs, kind}], toolCalls: [], overheard: []}
/// ```
///
/// Bounded: after `max_events` events (and as many turns) further ones are dropped.
///
/// Feed it from the call's events: [`crate::call::CallEvent::TurnState`] through
/// [`CallRecorder::turn`], [`crate::call::CallEvent::Interrupted`] through
/// [`CallRecorder::interrupted`]; optionally what was said through [`CallRecorder::said`] and
/// the conversation's id through [`CallRecorder::set_conversation_id`].
#[derive(Debug, Clone)]
pub struct CallRecorder {
    started_at_ms: u64,
    /// `conversation.created`'s id, if the embedder passed it on.
    conversation_id: Option<String>,
    /// What was said: (time, by the caller, text).
    turns: Vec<(u64, bool, String)>,
    events: Vec<(u64, RecordEvent)>,
    max_events: usize,
    caller_speaking: bool,
    agent_speaking: bool,
    /// The bot spoke since the caller last did.
    agent_spoke: bool,
}

impl CallRecorder {
    /// `started_at_ms`: Unix time at which the line came up.
    pub fn new(started_at_ms: u64, max_events: usize) -> Self {
        Self {
            started_at_ms,
            conversation_id: None,
            turns: Vec::new(),
            events: Vec::new(),
            max_events,
            caller_speaking: false,
            agent_speaking: false,
            agent_spoke: false,
        }
    }

    fn push(&mut self, at_ms: u64, event: RecordEvent) {
        if self.events.len() < self.max_events {
            self.events.push((at_ms, event));
        }
    }

    /// A turn change of the call (Unix time in milliseconds).
    pub fn turn(&mut self, at_ms: u64, state: audiokit::turn::TurnState) {
        use audiokit::turn::TurnState as T;
        let (caller, agent) = match state {
            T::UserSpeaking => (true, false),
            T::BotSpeaking => (false, true),
            T::Idle | T::Listening | T::Thinking => (false, false),
        };
        if self.agent_speaking && !agent {
            self.agent_speaking = false;
            self.push(at_ms, RecordEvent::AgentSpeechStopped);
        }
        if caller && !self.caller_speaking {
            self.caller_speaking = true;
            self.agent_spoke = false;
            self.push(at_ms, RecordEvent::CallerSpeechStarted);
        }
        if !caller && self.caller_speaking {
            self.caller_speaking = false;
            self.push(at_ms, RecordEvent::CallerSpeechStopped);
        }
        if agent && !self.agent_speaking {
            self.agent_speaking = true;
            self.agent_spoke = true;
            self.push(at_ms, RecordEvent::AgentSpeechStarted);
        }
    }

    /// The id of the realtime conversation ([`crate::call::CallSession::conversation_id`]);
    /// the record says `null` without it.
    pub fn set_conversation_id(&mut self, id: &str) {
        self.conversation_id = (!id.is_empty()).then(|| id.into());
    }

    /// Something that was said, for the record's `turns` (the desktop stores the captions of
    /// both sides; the chat's call card shows them). `text` is cut to 500 bytes. Optional: a
    /// record without turns is accepted.
    pub fn said(&mut self, at_ms: u64, by_caller: bool, text: &str) {
        if self.turns.len() < self.max_events && !text.trim().is_empty() {
            let mut end = text.len().min(500);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.turns.push((at_ms, by_caller, text[..end].into()));
        }
    }

    /// The caller cut the bot off (tap or barge-in).
    pub fn interrupted(&mut self, at_ms: u64) {
        self.push(at_ms, RecordEvent::CallerInterrupted);
    }

    /// The bot said something since the caller last spoke (`already_spoke_this_turn` of the
    /// farewell).
    pub fn agent_spoke_this_turn(&self) -> bool {
        self.agent_spoke
    }

    pub fn events(&self) -> &[(u64, RecordEvent)] {
        &self.events
    }

    /// The record as a protobuf `Struct`, without `agentId` ([`CallRecorder::request`] adds
    /// it). `call_id`: the client's id of the call (`call-<uuidv4>`), `ended_at_ms`: Unix time
    /// of the end, `ending`: how it ended — `"hung-up"`, `"disconnected"` or `"failed"`; the
    /// words of the farewell (`"caller"`, `"agent"`) and anything unknown count as
    /// `"hung-up"`, `"dropped"` as `"disconnected"`.
    pub fn record(&self, call_id: &str, ended_at_ms: u64, ending: &str) -> Struct {
        let number = |n: u64| Value {
            kind: Some(Kind::NumberValue(n as f64)),
        };
        let text = |s: &str| Value {
            kind: Some(Kind::StringValue(s.into())),
        };
        let list = |values: Vec<Value>| Value {
            kind: Some(Kind::ListValue(ListValue { values })),
        };
        let object = |fields: BTreeMap<String, Value>| Value {
            kind: Some(Kind::StructValue(Struct { fields })),
        };
        let events = self
            .events
            .iter()
            .map(|(at, event)| {
                let mut fields = BTreeMap::new();
                fields.insert("atMs".to_string(), number(*at));
                fields.insert("kind".to_string(), text(event.kind()));
                object(fields)
            })
            .collect();
        let turns = self
            .turns
            .iter()
            .enumerate()
            .map(|(n, (at, by_caller, said))| {
                let mut fields = BTreeMap::new();
                fields.insert("id".to_string(), text(&alloc::format!("turn-{}", n + 1)));
                fields.insert(
                    "speaker".to_string(),
                    text(if *by_caller { "user" } else { "assistant" }),
                );
                fields.insert("text".to_string(), text(said));
                fields.insert("atMs".to_string(), number(*at));
                object(fields)
            })
            .collect();
        let ending = match ending {
            "dropped" | "disconnected" => "disconnected",
            "failed" => "failed",
            _ => "hung-up",
        };
        let mut fields = BTreeMap::new();
        fields.insert("callId".to_string(), text(call_id));
        fields.insert(
            "realtimeConversationId".to_string(),
            match &self.conversation_id {
                Some(id) => text(id),
                None => Value {
                    kind: Some(Kind::NullValue(0)),
                },
            },
        );
        fields.insert("startedAtMs".to_string(), number(self.started_at_ms));
        fields.insert("endedAtMs".to_string(), number(ended_at_ms));
        fields.insert(
            "durationMs".to_string(),
            number(ended_at_ms.saturating_sub(self.started_at_ms)),
        );
        fields.insert("ending".to_string(), text(ending));
        fields.insert("turns".to_string(), list(turns));
        fields.insert("nudges".to_string(), list(Vec::new()));
        fields.insert("events".to_string(), list(events));
        fields.insert("toolCalls".to_string(), list(Vec::new()));
        fields.insert("overheard".to_string(), list(Vec::new()));
        Struct { fields }
    }

    /// The `RecordGrokBotVoiceCallRequest` of this call.
    pub fn request(
        &self,
        agent_id: &str,
        call_id: &str,
        ended_at_ms: u64,
        ending: &str,
    ) -> pb::RecordGrokBotVoiceCallRequest {
        let mut record = self.record(call_id, ended_at_ms, ending);
        record.fields.insert(
            "agentId".to_string(),
            Value {
                kind: Some(Kind::StringValue(agent_id.into())),
            },
        );
        pb::RecordGrokBotVoiceCallRequest {
            agent_id: agent_id.into(),
            record: Some(record),
        }
    }
}

// --- JSON <-> google.protobuf.Value ------------------------------------------------------------

fn json_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push_str("\\u00");
                out.push(HEX[(c as usize) >> 4] as char);
                out.push(HEX[(c as usize) & 15] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn struct_to_json(fields: &Struct, out: &mut String) {
    out.push('{');
    for (i, (key, value)) in fields.fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_string(key, out);
        out.push(':');
        value_to_json(value, out);
    }
    out.push('}');
}

/// Writes a protobuf `Value` as JSON text (numbers that are whole print without a fraction;
/// NaN and infinities, which JSON does not have, as `null`).
pub fn value_to_json(value: &Value, out: &mut String) {
    use core::fmt::Write as _;
    match &value.kind {
        None | Some(Kind::NullValue(_)) => out.push_str("null"),
        Some(Kind::BoolValue(b)) => out.push_str(if *b { "true" } else { "false" }),
        Some(Kind::NumberValue(n)) => {
            if !n.is_finite() {
                out.push_str("null");
            } else if *n == (*n as i64) as f64 && n.abs() < 9.0e15 {
                let _ = write!(out, "{}", *n as i64);
            } else {
                let _ = write!(out, "{n}");
            }
        }
        Some(Kind::StringValue(s)) => json_string(s, out),
        Some(Kind::ListValue(list)) => {
            out.push('[');
            for (i, v) in list.values.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                value_to_json(v, out);
            }
            out.push(']');
        }
        Some(Kind::StructValue(fields)) => struct_to_json(fields, out),
    }
}

/// Parses JSON text into a protobuf `Value`. `None`: not (one complete piece of) JSON, or
/// nested deeper than 32 levels.
pub fn json_to_value(text: &str) -> Option<Value> {
    let mut p = Parser {
        s: text.as_bytes(),
        at: 0,
    };
    let value = p.value(0)?;
    p.space();
    (p.at == p.s.len()).then_some(value)
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn space(&mut self) {
        while matches!(self.s.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, word: &[u8]) -> Option<()> {
        self.s[self.at..].starts_with(word).then(|| {
            self.at += word.len();
        })
    }

    fn value(&mut self, depth: u8) -> Option<Value> {
        if depth > 32 {
            return None;
        }
        self.space();
        let kind = match *self.s.get(self.at)? {
            b'n' => {
                self.eat(b"null")?;
                Kind::NullValue(0)
            }
            b't' => {
                self.eat(b"true")?;
                Kind::BoolValue(true)
            }
            b'f' => {
                self.eat(b"false")?;
                Kind::BoolValue(false)
            }
            b'"' => Kind::StringValue(self.string()?),
            b'[' => {
                self.at += 1;
                let mut values = Vec::new();
                self.space();
                if self.s.get(self.at) == Some(&b']') {
                    self.at += 1;
                } else {
                    loop {
                        values.push(self.value(depth + 1)?);
                        self.space();
                        match *self.s.get(self.at)? {
                            b',' => self.at += 1,
                            b']' => {
                                self.at += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                Kind::ListValue(ListValue { values })
            }
            b'{' => {
                self.at += 1;
                let mut fields = BTreeMap::new();
                self.space();
                if self.s.get(self.at) == Some(&b'}') {
                    self.at += 1;
                } else {
                    loop {
                        self.space();
                        let key = self.string()?;
                        self.space();
                        self.eat(b":")?;
                        let value = self.value(depth + 1)?;
                        fields.insert(key, value);
                        self.space();
                        match *self.s.get(self.at)? {
                            b',' => self.at += 1,
                            b'}' => {
                                self.at += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                Kind::StructValue(Struct { fields })
            }
            b'-' | b'0'..=b'9' => {
                let start = self.at;
                while matches!(
                    self.s.get(self.at),
                    Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                ) {
                    self.at += 1;
                }
                let text = core::str::from_utf8(&self.s[start..self.at]).ok()?;
                Kind::NumberValue(text.parse::<f64>().ok().filter(|n| n.is_finite())?)
            }
            _ => return None,
        };
        Some(Value { kind: Some(kind) })
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.s.get(self.at..self.at + 4)?;
        let text = core::str::from_utf8(digits).ok()?;
        self.at += 4;
        u32::from_str_radix(text, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        if self.s.get(self.at) != Some(&b'"') {
            return None;
        }
        self.at += 1;
        let mut out = Vec::new();
        loop {
            let b = *self.s.get(self.at)?;
            self.at += 1;
            match b {
                b'"' => break,
                b'\\' => {
                    let e = *self.s.get(self.at)?;
                    self.at += 1;
                    let c = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let mut code = self.hex4()?;
                            if (0xD800..0xDC00).contains(&code) {
                                // A surrogate pair.
                                self.eat(b"\\u")?;
                                let low = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&low) {
                                    return None;
                                }
                                code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                            }
                            char::from_u32(code)?
                        }
                        _ => return None,
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                0..=0x1f => return None,
                b => out.push(b),
            }
        }
        String::from_utf8(out).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiokit::turn::TurnState;

    fn round_trip(json: &str) -> String {
        let mut out = String::new();
        value_to_json(&json_to_value(json).expect("valid JSON"), &mut out);
        out
    }

    #[test]
    fn json_and_protobuf_values_convert_both_ways() {
        // Object members come out sorted (a protobuf Struct is a map).
        assert_eq!(
            round_trip(
                r#" { "task" : "water the plants", "n": [1, -2.5, 1e3, true, false, null], "o": {} , "a": [] } "#
            ),
            r#"{"a":[],"n":[1,-2.5,1000,true,false,null],"o":{},"task":"water the plants"}"#
        );
        assert_eq!(
            round_trip(r#""line1\nline2 \"q\" \\ \u00e9 \ud83d\ude00 \u0001 /""#),
            "\"line1\\nline2 \\\"q\\\" \\\\ é 😀 \\u0001 /\""
        );
        assert_eq!(round_trip("12345678901234"), "12345678901234");
        assert_eq!(round_trip("0.1"), "0.1");
        for bad in [
            "",
            "{",
            "[1,]",
            r#"{"a":1,}"#,
            r#"{"a" 1}"#,
            "tru",
            "1 2",
            "\"open",
            "\"bad \\x\"",
            "\"\\ud83d\"",
            "nan",
            "1e999",
        ] {
            assert!(json_to_value(bad).is_none(), "{bad:?}");
        }
        assert!(
            json_to_value(&"[".repeat(100)).is_none(),
            "depth is bounded"
        );
    }

    #[test]
    fn tools_and_tool_messages() {
        let parameters = json_to_value(
            r#"{"type":"object","properties":{"task":{"type":"string","description":"What the bot should do"}},"required":["task"]}"#,
        )
        .unwrap();
        let Some(Kind::StructValue(parameters)) = parameters.kind else {
            unreachable!()
        };
        let tools = [
            pb::VoiceCallToolDescriptor {
                r#type: "function".into(),
                name: "send_task".into(),
                description: "Hand a \"task\" to the bot.".into(),
                parameters: Some(parameters),
            },
            pb::VoiceCallToolDescriptor {
                name: "hang_up".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            session_tools_json(&tools),
            concat!(
                r#"[{"type":"function","name":"send_task","description":"Hand a \"task\" to the bot.","parameters":"#,
                r#"{"properties":{"task":{"description":"What the bot should do","type":"string"}},"required":["task"],"type":"object"}},"#,
                r#"{"type":"function","name":"hang_up","parameters":{"type":"object","properties":{}}}]"#
            )
        );
        assert_eq!(session_tools_json(&[]), "[]");

        let req = tool_request(
            "bot_1",
            "call-1",
            "send_task",
            r#"{"task":"water the plants"}"#,
            Line {
                they_just_talked: true,
                ..Line::default()
            },
        );
        let mut input = String::new();
        value_to_json(req.input.as_ref().unwrap(), &mut input);
        assert_eq!(input, r#"{"task":"water the plants"}"#);
        assert!(req.line.unwrap().they_just_talked && req.ended.is_none());
        // Arguments that are not JSON travel as a string.
        let odd = tool_request("bot_1", "call-1", "send_task", "not json", Line::default());
        assert_eq!(
            odd.input.unwrap().kind,
            Some(Kind::StringValue("not json".into()))
        );

        let resp = pb::VoiceCallHarnessToolResponse {
            kind: pb::VoiceCallHarnessToolOutcomeKind::Served as i32,
            output: json_to_value(r#"{"ok":true,"status":"The task was handed to the bot."}"#),
        };
        assert_eq!(
            tool_output(&resp),
            r#"{"ok":true,"status":"The task was handed to the bot."}"#
        );
        assert_eq!(
            tool_output(&pb::VoiceCallHarnessToolResponse::default()),
            "null"
        );
        assert_eq!(
            tool_failure_output("the bot's \"harness\" did not answer"),
            r#"{"ok":false,"error":"the bot's \"harness\" did not answer"}"#
        );
    }

    #[test]
    fn hand_offs_as_the_desktop_makes_them() {
        assert_eq!(
            task_request(r#"{"request":"  water the plants "}"#),
            Ok("water the plants".into())
        );
        for bad in [r#"{"task":"x"}"#, r#"{"request":"  "}"#, r#"{"request":5}"#, "[]", "{"] {
            assert_eq!(task_request(bad), Err("missing request"), "{bad}");
        }
        let long = alloc::format!(r#"{{"request":"{}"}}"#, "я".repeat(TASK_REQUEST_MAX));
        assert!(task_request(&long).is_ok(), "characters, not bytes");
        let longer = alloc::format!(r#"{{"request":"{}"}}"#, "я".repeat(TASK_REQUEST_MAX + 1));
        assert!(task_request(&longer).unwrap_err().contains("2000 characters"));

        let session = pb::VoiceCallHarnessSessionResponse {
            receipt: Some(pb::VoiceCallReceipt {
                output: Some(pb::VoiceCallReceiptOutput {
                    receipt: "The task is \"under way\".".into(),
                }),
                instructions: "Say that it started.".into(),
            }),
            ..Default::default()
        };
        assert_eq!(
            receipt(&session),
            (
                r#"{"receipt":"The task is \"under way\"."}"#.into(),
                Some("Say that it started.".into())
            )
        );
        assert_eq!(
            receipt(&pb::VoiceCallHarnessSessionResponse::default()),
            (r#"{"receipt":"under way"}"#.into(), None)
        );

        let req = relay_request(
            "bot_1",
            "call-1",
            "water the plants",
            Line {
                receipt_owed: true,
                ..Line::default()
            },
        );
        let mut input = String::new();
        value_to_json(req.input.as_ref().unwrap(), &mut input);
        assert_eq!(
            (req.name.as_str(), input.as_str()),
            ("send_task", r#"{"request":"water the plants"}"#)
        );
        let line = req.line.unwrap();
        assert!(line.receipt_owed && !line.news_owed && !line.they_just_talked);

        let answer = |kind: pb::VoiceCallHarnessToolOutcomeKind, json: &str| {
            relay_outcome(&pb::VoiceCallHarnessToolResponse {
                kind: kind as i32,
                output: json_to_value(json),
            })
        };
        use pb::VoiceCallHarnessToolOutcomeKind as K;
        assert_eq!(answer(K::Served, r#"{"relay":"accepted"}"#), Relay::Accepted);
        assert_eq!(
            answer(K::Served, r#"{"relay":"refused","spoken":"The bot is busy."}"#),
            Relay::Declined("The bot is busy.".into())
        );
        assert_eq!(
            answer(K::Served, r#"{"relay":"refused"}"#),
            Relay::Declined(RELAY_UNREACHABLE.into())
        );
        assert_eq!(
            answer(K::InvalidInput, r#"{"relay":"accepted"}"#),
            Relay::Declined(RELAY_UNREACHABLE.into())
        );
        assert_eq!(error_output("missing request"), r#"{"error":"missing request"}"#);
        assert_eq!(call_channel("call-1"), "voice:call-1");
    }

    #[test]
    fn requests_as_the_desktop_sends_them() {
        // App-run mint: every field unset (an empty message on the wire).
        use grokpb::Message as _;
        assert!(mint_request().encode_to_vec().is_empty());
        let server_run = server_run_mint_request("bot_1", "call-x", 2);
        assert!(server_run.accepts_server_run && server_run.accepts_server_run_cursor_grant);
        assert_eq!(
            (server_run.agent_id.as_str(), server_run.attempt),
            ("bot_1", Some(2))
        );

        let session = session_request("bot_1", "Grok", Some("Station Tester"), Some(""));
        assert_eq!(
            (
                session.agent_name.as_str(),
                session.user_name.as_deref(),
                session.description.as_deref(),
                session.has_speed_setting
            ),
            ("Grok", Some("Station Tester"), None, Some(true))
        );
        assert_eq!(
            check_session(&pb::VoiceCallHarnessSessionResponse::default()),
            Err(SessionProblem::NoInstructions)
        );
        assert_eq!(
            check_session(&pb::VoiceCallHarnessSessionResponse {
                instructions: "You are Grok.".into(),
                tools: alloc::vec![pb::VoiceCallToolDescriptor::default()],
                ..Default::default()
            }),
            Err(SessionProblem::UnnamedTool)
        );

        let bye = farewell_request("bot_1", "call-x", true);
        let mut input = String::new();
        value_to_json(bye.input.as_ref().unwrap(), &mut input);
        assert_eq!(
            input,
            r#"{"request":"The call ended. This channel is closed from now on, so anything still owed goes in the chat."}"#
        );
        assert_eq!(
            (bye.name.as_str(), bye.ended.as_deref()),
            ("send_task", Some("caller"))
        );
        assert!(bye.line.unwrap().already_spoke_this_turn);
    }

    #[test]
    fn the_record_of_a_call() {
        let mut rec = CallRecorder::new(1_000_000, 6);
        rec.turn(1_000_100, TurnState::Listening);
        rec.turn(1_000_500, TurnState::UserSpeaking);
        assert!(!rec.agent_spoke_this_turn());
        rec.turn(1_000_900, TurnState::Thinking);
        rec.turn(1_001_000, TurnState::BotSpeaking);
        assert!(rec.agent_spoke_this_turn());
        // The caller taps: the bot stops, the microphone is live again.
        rec.interrupted(1_001_400);
        rec.turn(1_001_400, TurnState::Listening);
        rec.turn(1_001_600, TurnState::UserSpeaking);
        // Over the bound: dropped.
        rec.turn(1_001_900, TurnState::Thinking);
        let kinds: Vec<&str> = rec.events().iter().map(|(_, e)| e.kind()).collect();
        assert_eq!(
            kinds,
            [
                "caller-speech-started",
                "caller-speech-stopped",
                "agent-speech-started",
                "caller-interrupted",
                "agent-speech-stopped",
                "caller-speech-started"
            ]
        );
        rec.said(1_000_800, true, "What is two plus two?");
        rec.said(1_001_300, false, "Four.");
        rec.set_conversation_id("conv_1");
        let req = rec.request("bot_1", "call-x", 1_003_000, "caller");
        assert_eq!(req.agent_id, "bot_1");
        let mut json = String::new();
        struct_to_json(req.record.as_ref().unwrap(), &mut json);
        // Every member the desktop's schema requires, and its words for the ending.
        assert!(
            json.starts_with(
                r#"{"agentId":"bot_1","callId":"call-x","durationMs":3000,"endedAtMs":1003000,"ending":"hung-up","events":[{"atMs":1000500,"kind":"caller-speech-started"},"#
            ),
            "{json}"
        );
        assert!(
            json.ends_with(
                r#""nudges":[],"overheard":[],"realtimeConversationId":"conv_1","startedAtMs":1000000,"toolCalls":[],"turns":[{"atMs":1000800,"id":"turn-1","speaker":"user","text":"What is two plus two?"},{"atMs":1001300,"id":"turn-2","speaker":"assistant","text":"Four."}]}"#
            ),
            "{json}"
        );
        let dropped = CallRecorder::new(5, 4).record("call-y", 9, "dropped");
        let mut json = String::new();
        struct_to_json(&dropped, &mut json);
        assert!(
            json.contains(r#""ending":"disconnected""#)
                && json.contains(r#""realtimeConversationId":null"#)
                && json.contains(r#""turns":[]"#),
            "{json}"
        );
    }
}
