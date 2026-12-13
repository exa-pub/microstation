//! Chats (protocol spec §4.1–§4.5): bots, sessions, transcripts, the transcript watch stream,
//! sending messages, and a scripted or echoing bot that writes the replies.
//!
//! Nothing here was verified against production: the spec for this part
//! comes from static analysis of the desktop app. Choices the spec leaves open are marked
//! `ASSUMPTION` and listed in the README, so they are easy to find after a live capture.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::grok_bot_transcript_watch_frame::Frame as WatchFrame;
use grokpb::connect::{Code, ConnectError, EndStream};
use http::Response;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::headers::check_profile_b;
use crate::http::{bytes_response, decode_stream_request, stream_error_response, stream_response, text_response, Body, Ctx, RpcError, RpcResult, StreamTx};
use crate::state::Inner;

/// ASSUMPTION: the server's limit on message text is unknown; this one is arbitrary.
pub const MAX_MESSAGE_CHARS: usize = 16_000;

// -------------------------------------------------------------------------------------------
// State
// -------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Row {
    pub seq: u64,
    pub updated_seq: u64,
    pub entry_kind: String,
    pub entry_id: String,
    pub body: Vec<u8>,
}

impl Row {
    fn to_json(&self) -> Value {
        json!({
            "seq": self.seq, "updated_seq": self.updated_seq, "entry_kind": self.entry_kind, "entry_id": self.entry_id,
            "body": serde_json::from_slice::<Value>(&self.body).unwrap_or(Value::Null),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Chat {
    pub generation: u32,
    pub rows: Vec<Row>,
    next_seq: u64,
    updated_seq: u64,
    /// message_id of a send -> (entry id of the echo row, accepted at).
    sends: BTreeMap<String, (String, i64)>,
}

impl Default for Chat {
    /// An empty conversation: generation 1, the first row gets seq 1.
    fn default() -> Self {
        Self { generation: 1, rows: Vec::new(), next_seq: 1, updated_seq: 0, sends: BTreeMap::new() }
    }
}

impl Chat {
    /// Adds a row or, if a row with this entry id exists, replaces its body.
    fn upsert(&mut self, entry_kind: &str, entry_id: &str, body: &Value) -> Row {
        self.updated_seq += 1;
        let bytes = body.to_string().into_bytes();
        if let Some(row) = self.rows.iter_mut().find(|r| r.entry_id == entry_id) {
            row.body = bytes;
            row.updated_seq = self.updated_seq;
            return row.clone();
        }
        let row = Row { seq: self.next_seq, updated_seq: self.updated_seq, entry_kind: entry_kind.to_owned(), entry_id: entry_id.to_owned(), body: bytes };
        self.next_seq += 1;
        self.rows.push(row.clone());
        row
    }
}

#[derive(Debug, Clone, Default)]
struct Live {
    is_running: bool,
    is_composing: bool,
    session_id: String,
    updated_at_ms: i64,
    /// Set by the control API (`chats/live`): the activity to report instead of the default
    /// "thinking"/"composing".
    activity: Option<pb::GrokBotAgentLiveActivity>,
}

struct Run {
    turn: u64,
    cancel: Arc<AtomicBool>,
}

pub struct AgentRec {
    pub agent: pb::GrokBotAgent,
    pub sessions: Vec<pb::GrokBotAgentSession>,
    live: Live,
    client: pb::GrokBotAgentClientState,
    run: Option<Run>,
}

impl AgentRec {
    fn live_proto(&self) -> pb::GrokBotAgentLiveState {
        pb::GrokBotAgentLiveState {
            agent_id: self.agent.agent_id.clone(),
            is_running: self.live.is_running,
            is_composing_message: self.live.is_composing,
            is_retrying: false,
            activity: self.live.activity.clone().or_else(|| {
                self.live.is_running.then(|| pb::GrokBotAgentLiveActivity {
                    kind: if self.live.is_composing { "composing".into() } else { "thinking".into() },
                    ..Default::default()
                })
            }),
            updated_at_ms: self.live.updated_at_ms,
            stale_after_ms: self.live.updated_at_ms + 60_000,
            session_id: self.live.session_id.clone(),
        }
    }
}

/// One scripted bot turn.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReplyScript {
    /// The reply text (markdown). Absent: echo "You said: ...".
    pub text: Option<String>,
    /// Generate a reply of this many characters instead (long-message tests).
    pub long_chars: Option<usize>,
    /// Overrides `reply_delay_ms` for this turn.
    pub delay_ms: Option<u64>,
    /// Number of reply-preview steps (default: one per few words, at most 12).
    pub preview_steps: Option<usize>,
    /// Fail the turn instead of replying: `GrokBotTurnFailureCode` number and summary.
    pub fail_code: Option<i32>,
    pub fail_summary: Option<String>,
    /// Refuse the send itself (`delivery = REFUSED`): failure code and message.
    pub refuse_code: Option<String>,
    pub refuse_message: Option<String>,
    /// Extra rows added before the reply: raw JSON bodies with at least `kind`
    /// (e.g. `{"kind":"tool-call",...}`, `{"kind":"notice","text":"..."}`).
    pub extra_rows: Vec<Value>,
}

/// `POST /control/chats/seed`: replace or extend the bots, their sessions and transcripts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedSpec {
    /// Drop the fixture bots and every transcript first.
    pub reset: bool,
    pub main_agent_id: Option<String>,
    pub agents: Vec<SeedAgent>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedAgent {
    pub agent_id: String,
    pub name: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub description: String,
    /// A shape id (`blob`, `hex`, ...) and a palette id (`violet`, ...); empty = the client's
    /// default for the id.
    pub avatar_shape: String,
    pub avatar_color: String,
    /// Changes when the picture does (the clients' cache key).
    pub avatar_version: Option<String>,
    pub avatar_url: Option<String>,
    /// Default `temporal` (server-run; the only bots the desktop lists from the server).
    pub harness: Option<String>,
    pub role: Option<String>,
    /// `GrokBotAgentKind`: 1 = bot (default), 2 = room.
    pub kind: Option<i32>,
    /// 1 = private to its owner, 2 = shared with the team. Production sends 1 and
    /// `viewer_is_owner = true` for a user's own bots; unset here unless seeded.
    pub visibility: Option<i32>,
    pub viewer_is_owner: Option<bool>,
    pub voice_id: Option<String>,
    pub created_at_ms: Option<i64>,
    pub unread_count: u32,
    pub last_message_preview: Option<String>,
    pub last_activity_at_ms: Option<i64>,
    pub hidden_from_sidebar: bool,
    pub sessions: Vec<SeedSession>,
    pub rows: Vec<SeedRow>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedSession {
    pub session_id: String,
    /// `GrokBotAgentSessionKind` number (2 Slack DM, 3 Slack thread, 4 DM, 5 group, ...).
    pub kind: i32,
    pub created_at_ms: Option<i64>,
    pub updated_at_ms: Option<i64>,
    pub last_activity_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedRow {
    pub session_id: String,
    /// Default: the body's `kind`.
    pub entry_kind: Option<String>,
    pub entry_id: Option<String>,
    pub body: Value,
}

/// `POST /control/chats/live`: what a bot is doing right now, as the status RPC and the watch
/// stream report it. The desktop (1.9.0) turns it into its status line: running = "Putting it
/// together", `activity_kind = "tool"` = "Jotting it down", composing = "Typing…".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LiveSpec {
    pub agent_id: String,
    pub session_id: String,
    pub is_running: bool,
    pub is_composing: bool,
    /// `GrokBotAgentLiveActivity`: kind, tool, detail, target.
    pub activity_kind: Option<String>,
    pub activity_tool: String,
    pub activity_detail: String,
    pub activity_target: String,
}

/// What the transcript watch streams are told.
// The variants differ in size, but events are few and short-lived; boxing would only add noise.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum ChatEvent {
    Rows { agent_id: String, session_id: String, generation: u32, rows: Vec<Row> },
    Cleared { agent_id: String, session_id: String, new_generation: u32 },
    AgentState { live: pb::GrokBotAgentLiveState, client: Option<pb::GrokBotAgentClientState> },
    ReplyPreview(pb::GrokBotTranscriptWatchReplyPreview),
    TurnFailed(pb::GrokBotTranscriptWatchTurnFailed),
    /// Control: end every transcript watch stream (`true`: with `unavailable`, `false`: cut).
    Drop { graceful: bool },
}

#[derive(Default)]
pub struct ChatState {
    pub agents: Vec<AgentRec>,
    pub main_agent_id: String,
    pub chats: BTreeMap<(String, String), Chat>,
    /// Every accepted `SendGrokBotUserMessage`, as JSON.
    pub sent: Vec<Value>,
    pub scripts: BTreeMap<String, VecDeque<ReplyScript>>,
    pub blobs: BTreeMap<String, Vec<u8>>,
    /// Every `ReportGrokBotClientPresence`, as JSON.
    pub presence: Vec<Value>,
    /// Every `ResolveGrokBotLocalToolPermission`, as JSON.
    pub resolutions: Vec<Value>,
    next_entry: u64,
    next_turn: u64,
    next_stream: u64,
    pub watchers: u32,
}

fn fixture_agent(n: u32, agent_id: &str, name: &str, title: &str, harness: &str, voice: Option<&str>) -> AgentRec {
    let created = 1_760_000_000_000 + i64::from(n) * 86_400_000;
    AgentRec {
        agent: pb::GrokBotAgent {
            id: format!("agentrow_{n:04}"),
            name: name.into(),
            description: format!("{name}: a fixture bot of the fake backend"),
            title: title.into(),
            // Shape and palette ids, as the clients know them (anything else is ignored and
            // replaced by a default derived from the id).
            avatar_shape: ["blob", "hex", "cloud"][n as usize % 3].into(),
            avatar_color: ["violet", "blue", "orange"][n as usize % 3].into(),
            avatar_version: None,
            avatar_url: None,
            created_at_ms: created,
            updated_at_ms: created,
            agent_id: agent_id.into(),
            harness: harness.into(),
            role: if n == 1 { "main".into() } else { "specialist".into() },
            visibility: 0,
            viewer_is_owner: None,
            team_id: None,
            viewer_session_id: String::new(),
            kind: pb::GrokBotAgentKind::Agent as i32,
            voice_id: voice.map(str::to_owned),
            voice_speed: voice.map(|_| 1.0),
            voice_language: voice.map(|_| "auto".into()),
            subtitle: Some(title.into()),
        },
        sessions: vec![pb::GrokBotAgentSession {
            agent_id: agent_id.into(),
            session_id: String::new(),
            kind: pb::GrokBotAgentSessionKind::Main as i32,
            created_at_ms: created,
            updated_at_ms: created,
            last_activity_at_ms: None,
        }],
        live: Live::default(),
        client: pb::GrokBotAgentClientState { agent_id: agent_id.into(), notifications_enabled: true, ..Default::default() },
        run: None,
    }
}

impl ChatState {
    /// Three bots: a main one with a voice and some history, a second server-run one, and one
    /// on the "box" harness.
    pub fn with_fixtures() -> Self {
        let mut s = Self::default();
        s.agents.push(fixture_agent(1, "bot_main_0001", "Grok", "Your main bot", "temporal", Some("ara")));
        s.agents.push(fixture_agent(2, "bot_research_0002", "Research Helper", "Finds things out", "temporal", None));
        s.agents.push(fixture_agent(3, "bot_box_0003", "Box Worker", "Runs in the cloud box", "", Some("rex")));
        s.main_agent_id = "bot_main_0001".into();
        s.agents[0].sessions.push(pb::GrokBotAgentSession {
            agent_id: "bot_main_0001".into(),
            session_id: "sess_dm_0001".into(),
            kind: pb::GrokBotAgentSessionKind::Dm as i32,
            created_at_ms: 1_760_100_000_000,
            updated_at_ms: 1_760_100_000_000,
            last_activity_at_ms: None,
        });
        let t0 = 1_765_000_000_000i64;
        let history = [
            ("notice", json!({"kind": "notice", "text": "Conversation started"})),
            ("message", json!({"kind": "message", "role": "user", "content": "What can you do?", "isStreaming": false, "timestampMs": t0})),
            ("send-message", json!({"kind": "send-message", "timestampMs": t0 + 2000,
                "message": {"type": "text", "content": "I can chat, run things on your computer and talk to you. **Try me.**"}})),
        ];
        for (kind, body) in history {
            s.add_row("bot_main_0001", "", kind, None, body);
        }
        s.agents[0].client.last_message_preview = Some("I can chat, run things on your computer and talk to you.".into());
        s.agents[0].client.last_activity_at_ms = Some(t0 + 2000);
        s
    }

    /// Applies a seed (control API). Rows are appended in order; watchers are not told, so seed
    /// before the client connects (or drop the watch streams afterwards).
    pub fn seed(&mut self, spec: SeedSpec) -> Result<usize, String> {
        if spec.reset {
            let (next_entry, next_turn, next_stream) = (self.next_entry, self.next_turn, self.next_stream);
            *self = Self { next_entry, next_turn, next_stream, sent: std::mem::take(&mut self.sent), watchers: self.watchers, ..Self::default() };
        }
        let count = spec.agents.len();
        for (n, a) in spec.agents.into_iter().enumerate() {
            if a.agent_id.is_empty() {
                return Err("a seeded bot needs an agent_id".into());
            }
            let created = a.created_at_ms.unwrap_or(1_760_000_000_000 + n as i64 * 86_400_000);
            let mut rec = fixture_agent(n as u32 + 1, &a.agent_id, &a.name, &a.title, a.harness.as_deref().unwrap_or("temporal"), a.voice_id.as_deref());
            rec.agent.description = a.description;
            rec.agent.subtitle = a.subtitle;
            rec.agent.avatar_shape = a.avatar_shape;
            rec.agent.avatar_color = a.avatar_color;
            rec.agent.avatar_version = a.avatar_version;
            rec.agent.avatar_url = a.avatar_url;
            rec.agent.created_at_ms = created;
            rec.agent.updated_at_ms = created;
            rec.agent.role = a.role.unwrap_or_else(|| "specialist".into());
            if let Some(kind) = a.kind {
                rec.agent.kind = kind;
            }
            rec.agent.visibility = a.visibility.unwrap_or(0);
            rec.agent.viewer_is_owner = a.viewer_is_owner;
            rec.sessions[0].created_at_ms = created;
            rec.sessions[0].updated_at_ms = created;
            for s in a.sessions {
                rec.sessions.push(pb::GrokBotAgentSession {
                    agent_id: a.agent_id.clone(),
                    session_id: s.session_id,
                    kind: s.kind,
                    created_at_ms: s.created_at_ms.unwrap_or(created),
                    updated_at_ms: s.updated_at_ms.or(s.last_activity_at_ms).unwrap_or(created),
                    last_activity_at_ms: s.last_activity_at_ms,
                });
            }
            rec.client.unread_count = a.unread_count;
            rec.client.last_message_preview = a.last_message_preview;
            rec.client.last_activity_at_ms = a.last_activity_at_ms;
            rec.client.hidden_from_sidebar = a.hidden_from_sidebar;
            rec.client.updated_at_ms = a.last_activity_at_ms.unwrap_or(created);
            self.agents.retain(|old| old.agent.agent_id != a.agent_id);
            self.agents.push(rec);
            for row in a.rows {
                let kind = row.entry_kind.clone().or_else(|| row.body["kind"].as_str().map(str::to_owned)).unwrap_or_else(|| "event".into());
                let added = self.add_row(&a.agent_id, &row.session_id, &kind, row.entry_id.as_deref(), row.body);
                if let Some(agent) = self.agent_mut(&a.agent_id) {
                    agent.client.last_entry_id = Some(added.entry_id);
                    agent.client.last_entry_kind = Some(kind);
                }
            }
        }
        if let Some(main) = spec.main_agent_id {
            self.main_agent_id = main;
        } else if self.main_agent_id.is_empty() {
            self.main_agent_id = self.agents.first().map(|a| a.agent.agent_id.clone()).unwrap_or_default();
        }
        Ok(count)
    }

    fn agent(&self, agent_id: &str) -> Option<&AgentRec> {
        self.agents.iter().find(|a| a.agent.agent_id == agent_id)
    }

    fn agent_mut(&mut self, agent_id: &str) -> Option<&mut AgentRec> {
        self.agents.iter_mut().find(|a| a.agent.agent_id == agent_id)
    }

    fn chat_mut(&mut self, agent_id: &str, session_id: &str) -> &mut Chat {
        self.chats.entry((agent_id.to_owned(), session_id.to_owned())).or_default()
    }

    fn new_entry_id(&mut self) -> String {
        self.next_entry += 1;
        format!("ent_{:06}", self.next_entry)
    }

    /// Adds (or with `entry_id` of an existing row: updates) a transcript row. The body gets
    /// its `id`.
    fn add_row(&mut self, agent_id: &str, session_id: &str, kind: &str, entry_id: Option<&str>, mut body: Value) -> Row {
        let entry_id = match entry_id {
            Some(id) => id.to_owned(),
            None => self.new_entry_id(),
        };
        body["id"] = json!(entry_id);
        if body.get("kind").is_none() {
            body["kind"] = json!(kind);
        }
        self.chat_mut(agent_id, session_id).upsert(kind, &entry_id, &body)
    }

    /// JSON view of a transcript for the control API.
    pub fn transcript_json(&self, agent_id: &str, session_id: &str) -> Value {
        match self.chats.get(&(agent_id.to_owned(), session_id.to_owned())) {
            Some(chat) => json!({
                "agent_id": agent_id, "session_id": session_id, "generation": chat.generation,
                "rows": chat.rows.iter().map(Row::to_json).collect::<Vec<_>>(),
            }),
            None => json!({"agent_id": agent_id, "session_id": session_id, "generation": 1, "rows": []}),
        }
    }

    pub fn agents_json(&self) -> Value {
        Value::Array(
            self.agents
                .iter()
                .map(|a| {
                    json!({
                        "agent_id": a.agent.agent_id, "name": a.agent.name, "harness": a.agent.harness,
                        "voice_id": a.agent.voice_id, "is_running": a.live.is_running,
                        "unread_count": a.client.unread_count, "last_message_preview": a.client.last_message_preview,
                        "sessions": a.sessions.iter().map(|s| s.session_id.clone()).collect::<Vec<_>>(),
                        "scripted_replies": self.scripts.get(&a.agent.agent_id).map_or(0, VecDeque::len),
                    })
                })
                .collect(),
        )
    }
}

fn entry_proto(row: &Row, inline_max: u32, blob_threshold: u32, blobs: Option<&mut BTreeMap<String, Vec<u8>>>) -> pb::GrokBotTranscriptEntry {
    let mut entry = pb::GrokBotTranscriptEntry {
        seq: row.seq,
        entry_kind: row.entry_kind.clone(),
        body: None,
        blob_hash: None,
        updated_seq: row.updated_seq,
        entry_id: Some(row.entry_id.clone()),
        body_omitted: false,
        task_numbers: Vec::new(),
    };
    // Exactly one of body, blob_hash, body_omitted.
    if inline_max > 0 && row.body.len() > inline_max as usize {
        // ASSUMPTION: a row over the watcher's inline limit comes as body_omitted.
        entry.body_omitted = true;
    } else if row.body.len() > blob_threshold as usize {
        let hash: String = Sha256::digest(&row.body).iter().map(|b| format!("{b:02x}")).collect();
        if let Some(blobs) = blobs {
            blobs.insert(hash.clone(), row.body.clone());
        }
        entry.blob_hash = Some(hash);
    } else {
        entry.body = Some(row.body.clone());
    }
    entry
}

fn not_found(agent_id: &str) -> RpcError {
    RpcError::new(Code::NotFound, format!("no bot {agent_id:?}"))
}

// -------------------------------------------------------------------------------------------
// Unary RPCs
// -------------------------------------------------------------------------------------------

/// Query of a presigned object-store URL as production appends it to avatar URLs: the same
/// parameter names, a fresh signature every time, about 1.8 kB in all.
fn presign_query(now_ms: i64) -> String {
    format!(
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Content-Sha256=UNSIGNED-PAYLOAD\
         &X-Amz-Credential=FAKEGROK{}%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date={now_ms}&X-Amz-Expires=4500\
         &X-Amz-Security-Token={}&X-Amz-Signature={}&X-Amz-SignedHeaders=host\
         &response-cache-control=private%2C%20max-age%3D3600%2C%20immutable&x-amz-checksum-mode=ENABLED&x-id=GetObject",
        crate::state::random_token(12),
        crate::state::random_token(1400),
        crate::state::random_token(64),
    )
}

/// An avatar URL with a fresh signature. A query the seed already has stays in front.
pub(crate) fn sign_avatar_url(url: &str, now_ms: i64) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}{}", presign_query(now_ms))
}

pub fn list_agents(ctx: &Ctx, _req: pb::ListGrokBotAgentsRequest) -> RpcResult<pb::ListGrokBotAgentsResponse> {
    check_profile_b(ctx)?;
    let signed = ctx.inner.cfg().avatar_url_signed;
    let now_ms = ctx.inner.now_ms();
    let st = ctx.inner.st();
    let agents = st
        .chats
        .agents
        .iter()
        .map(|a| {
            let mut agent = a.agent.clone();
            if signed {
                if let Some(url) = agent.avatar_url.as_mut().filter(|u| !u.is_empty()) {
                    *url = sign_avatar_url(url, now_ms);
                }
            }
            agent
        })
        .collect();
    Ok(pb::ListGrokBotAgentsResponse { agents, truncated: false })
}

pub fn list_statuses(ctx: &Ctx, req: pb::ListGrokBotAgentStatusesRequest) -> RpcResult<pb::ListGrokBotAgentStatusesResponse> {
    check_profile_b(ctx)?;
    let st = ctx.inner.st();
    let statuses = st
        .chats
        .agents
        .iter()
        .filter(|a| req.agent_ids.is_empty() || req.agent_ids.contains(&a.agent.agent_id))
        .map(|a| pb::GrokBotAgentStatus {
            agent_id: a.agent.agent_id.clone(),
            live: Some(a.live_proto()),
            client: Some(a.client.clone()),
            is_running: a.live.is_running,
        })
        .collect();
    Ok(pb::ListGrokBotAgentStatusesResponse { statuses })
}

pub fn list_sessions(ctx: &Ctx, req: pb::ListGrokBotAgentSessionsRequest) -> RpcResult<pb::ListGrokBotAgentSessionsResponse> {
    check_profile_b(ctx)?;
    let st = ctx.inner.st();
    let agent = st.chats.agent(&req.agent_id).ok_or_else(|| not_found(&req.agent_id))?;
    Ok(pb::ListGrokBotAgentSessionsResponse { sessions: agent.sessions.clone() })
}

pub fn set_client_state(ctx: &Ctx, req: pb::SetGrokBotAgentClientStateRequest) -> RpcResult<pb::SetGrokBotAgentClientStateResponse> {
    check_profile_b(ctx)?;
    let now = ctx.inner.now_ms();
    let mut st = ctx.inner.st();
    let agent = st.chats.agent_mut(&req.agent_id).ok_or_else(|| not_found(&req.agent_id))?;
    if req.mark_read == Some(true) {
        agent.client.unread_count = 0;
        agent.client.last_viewed_at_ms = Some(now);
    }
    if req.mark_unread == Some(true) {
        agent.client.unread_count = agent.client.unread_count.max(1);
    }
    if let Some(v) = req.notifications_enabled {
        agent.client.notifications_enabled = v;
    }
    if let Some(v) = req.hidden_from_sidebar {
        agent.client.hidden_from_sidebar = v;
    }
    agent.client.updated_at_ms = now;
    let (live, client) = (agent.live_proto(), agent.client.clone());
    drop(st);
    let _ = ctx.inner.chat_events.send(ChatEvent::AgentState { live, client: Some(client.clone()) });
    Ok(pb::SetGrokBotAgentClientStateResponse { state: Some(client) })
}

pub fn runtime_settings(ctx: &Ctx, _req: pb::GetGrokBotUserRuntimeSettingsRequest) -> RpcResult<pb::GetGrokBotUserRuntimeSettingsResponse> {
    check_profile_b(ctx)?;
    let st = ctx.inner.st();
    Ok(pb::GetGrokBotUserRuntimeSettingsResponse {
        settings: Some(pb::GrokBotUserRuntimeSettings {
            updated_at_ms: 1_765_000_000_000,
            main_agent_id: Some(st.chats.main_agent_id.clone()),
            user_time_zone_override: None,
        }),
    })
}

pub fn ensure_main_agent(ctx: &Ctx, _req: pb::EnsureGrokBotDefaultMainAgentRequest) -> RpcResult<pb::EnsureGrokBotDefaultMainAgentResponse> {
    check_profile_b(ctx)?;
    let st = ctx.inner.st();
    Ok(pb::EnsureGrokBotDefaultMainAgentResponse {
        agent_id: st.chats.main_agent_id.clone(),
        outcome: pb::ensure_grok_bot_default_main_agent_response::Outcome::HasMainAgent as i32,
    })
}

/// `ListGrokBotTranscriptEntries`: the newest `limit` rows below `before_seq`.
///
/// Rows of a page come **newest first** (descending `seq`): the desktop (1.9.0) asks for
/// `limit = N + 1`, keeps `entries.slice(0, N)` as the newest N, takes "more than N came back"
/// as "older rows exist" and reverses the page for display (an ascending page makes it show
/// the transcript upside down; ground truth §4.2). `next_before_seq` is the smallest `seq` of
/// the page while older rows exist (the desktop computes that itself and never sends
/// `before_seq` on its own pages). The desktop asks for up to 501 rows; the server's own cap
/// is unknown.
pub fn list_entries(ctx: &Ctx, req: pb::ListGrokBotTranscriptEntriesRequest) -> RpcResult<pb::ListGrokBotTranscriptEntriesResponse> {
    check_profile_b(ctx)?;
    let cfg = ctx.inner.cfg();
    let mut st = ctx.inner.st();
    if st.chats.agent(&req.agent_id).is_none() {
        return Err(not_found(&req.agent_id));
    }
    let chat = st.chats.chat_mut(&req.agent_id, &req.session_id).clone();
    let limit = match req.limit {
        0 => 50,
        n => n.min(1000) as usize,
    };
    let below: Vec<&Row> = chat.rows.iter().filter(|r| req.before_seq.is_none_or(|b| r.seq < b)).collect();
    let start = below.len().saturating_sub(limit);
    let page = &below[start..];
    let entries = page.iter().rev().map(|r| entry_proto(r, 0, cfg.blob_threshold_bytes, Some(&mut st.chats.blobs))).collect();
    Ok(pb::ListGrokBotTranscriptEntriesResponse {
        entries,
        generation: chat.generation,
        unread_anchor: None,
        next_before_seq: (start > 0).then(|| page[0].seq),
    })
}

/// `PresignSandBoxStoreReads`: URLs for `blobs/<hash>` (rows listed with `blob_hash`).
pub fn presign_reads(ctx: &Ctx, req: pb::PresignSandBoxStoreReadsRequest) -> RpcResult<pb::PresignSandBoxStoreReadsResponse> {
    check_profile_b(ctx)?;
    let expires_at_ms = ctx.inner.now_ms() + 300_000;
    let st = ctx.inner.st();
    let mut instructions = Vec::new();
    for rel_path in req.rel_paths {
        let Some(hash) = rel_path.strip_prefix("blobs/") else {
            return Err(RpcError::new(Code::InvalidArgument, format!("unsupported path {rel_path:?}")));
        };
        if !st.chats.blobs.contains_key(hash) {
            return Err(RpcError::new(Code::NotFound, format!("no blob {hash:?}")));
        }
        let url = format!("{}/blobs/{hash}?X-Fake-Expires={expires_at_ms}", ctx.origin());
        instructions.push(pb::SandBoxStoreReadInstruction { rel_path, url, expires_at_ms });
    }
    Ok(pb::PresignSandBoxStoreReadsResponse { instructions })
}

/// `GET /blobs/<hash>`: the presigned download. No client headers are needed.
pub fn blob(ctx: &Ctx) -> Response<Body> {
    let hash = ctx.path.trim_start_matches("/blobs/");
    match ctx.inner.st().chats.blobs.get(hash) {
        Some(data) => bytes_response("application/octet-stream", data.clone()),
        None => text_response(404, "no such blob"),
    }
}

pub fn send_message(ctx: &Ctx, req: pb::SendGrokBotUserMessageRequest) -> RpcResult<pb::SendGrokBotUserMessageResponse> {
    let call = check_profile_b(ctx)?;
    let now = ctx.inner.now_ms();
    if uuid::Uuid::parse_str(&req.message_id).is_err() {
        ctx.violation("send/message-id", format!("message_id {:?} must be a fresh UUIDv4 (reused only for retries)", req.message_id));
        if req.message_id.is_empty() {
            return Err(RpcError::new(Code::InvalidArgument, "message_id is required"));
        }
    }
    if req.text.trim().is_empty() {
        return Err(RpcError::new(Code::InvalidArgument, "message text is empty"));
    }
    if req.text.chars().count() > MAX_MESSAGE_CHARS {
        return Err(RpcError::new(Code::InvalidArgument, "message is too long"));
    }
    if req.sent_at_ms <= 0 {
        ctx.violation("send/sent-at", "sent_at_ms must be the client's clock in Unix milliseconds");
    }
    if req.source == 0 {
        ctx.violation("send/source", "source is unset (the desktop sends GROK_BOT_CLIENT_SURFACE_DESKTOP = 1)");
    }
    // The desktop (1.9.0) leaves `initiator` and `send_source` unset for a message typed into the
    // composer, so neither can be required. Only values that make no sense are recorded.
    if req.initiator != 0 && req.initiator != pb::GrokBotUserMessageInitiator::User as i32 {
        ctx.violation("send/initiator", "initiator, if set, must be GROK_BOT_USER_MESSAGE_INITIATOR_USER = 1");
    }
    if let Some(tz) = ctx.header("x-cursor-timezone") {
        if !tz.contains('/') && tz != "UTC" {
            ctx.violation("send/timezone", format!("x-cursor-timezone {tz:?} is not an IANA zone name"));
        }
    }

    let mut st = ctx.inner.st();
    if let Some(machine) = &req.machine_id {
        if !st.computer.machines.contains_key(machine) {
            drop(st);
            ctx.violation("send/machine-id", format!("machine_id {machine:?} is not a registered computer"));
            st = ctx.inner.st();
        }
    }
    let Some(agent) = st.chats.agent(&req.agent_id) else {
        return Err(not_found(&req.agent_id));
    };
    let temporal = agent.agent.harness == "temporal";
    if !agent.sessions.iter().any(|s| s.session_id == req.session_id) {
        return Err(RpcError::new(Code::NotFound, format!("no session {:?}", req.session_id)));
    }
    let mode = if temporal { pb::GrokBotTemporalHarnessMode::Live } else { pb::GrokBotTemporalHarnessMode::Box } as i32;
    if st.chats.chat_mut(&req.agent_id, &req.session_id).sends.contains_key(&req.message_id) {
        return Ok(pb::SendGrokBotUserMessageResponse {
            dispatched: false,
            mode,
            workflow_id: None,
            delivery: pb::GrokBotUserMessageDelivery::Duplicate as i32,
            refusal: None,
            task_id: None,
        });
    }
    let script = st.chats.scripts.get_mut(&req.agent_id).and_then(VecDeque::pop_front).unwrap_or_default();
    if let Some(code) = &script.refuse_code {
        return Ok(pb::SendGrokBotUserMessageResponse {
            dispatched: false,
            mode,
            workflow_id: None,
            delivery: pb::GrokBotUserMessageDelivery::Refused as i32,
            refusal: Some(pb::GrokBotHarnessRefusal {
                failure_code: code.clone(),
                message: script.refuse_message.clone().unwrap_or_else(|| "The bot cannot take this message right now.".into()),
            }),
            task_id: None,
        });
    }

    let row = st.chats.add_row(
        &req.agent_id,
        &req.session_id,
        "message",
        None,
        json!({
            "kind": "message", "role": "user", "content": req.text, "isStreaming": false,
            "clientNonce": req.message_id, "timestampMs": req.sent_at_ms,
        }),
    );
    let generation = {
        let chat = st.chats.chat_mut(&req.agent_id, &req.session_id);
        chat.sends.insert(req.message_id.clone(), (row.entry_id.clone(), now));
        chat.generation
    };
    st.chats.sent.push(json!({
        "agent_id": req.agent_id, "session_id": req.session_id, "message_id": req.message_id, "text": req.text,
        "sent_at_ms": req.sent_at_ms, "source": req.source, "initiator": req.initiator, "send_source": req.send_source,
        "machine_id": req.machine_id, "language": req.language, "reply_to_id": req.reply_to_id, "rich_text": req.rich_text,
        "auth_id": call.user.auth_id, "received_at_ms": now, "timezone": ctx.header("x-cursor-timezone"),
    }));
    drop(st);
    let _ = ctx.inner.chat_events.send(ChatEvent::Rows {
        agent_id: req.agent_id.clone(),
        session_id: req.session_id.clone(),
        generation,
        rows: vec![row],
    });
    start_turn(&ctx.inner, &req.agent_id, &req.session_id, Some(req.text.clone()), script);
    Ok(pb::SendGrokBotUserMessageResponse {
        dispatched: true,
        mode,
        workflow_id: Some(format!("wf-{}", uuid::Uuid::new_v4())),
        delivery: if temporal { pb::GrokBotUserMessageDelivery::AcceptedTemporal } else { pb::GrokBotUserMessageDelivery::AcceptedBox } as i32,
        refusal: None,
        task_id: None,
    })
}

pub fn send_status(ctx: &Ctx, req: pb::GetGrokBotSendStatusRequest) -> RpcResult<pb::GetGrokBotSendStatusResponse> {
    check_profile_b(ctx)?;
    let mut st = ctx.inner.st();
    if st.chats.agent(&req.agent_id).is_none() {
        return Err(not_found(&req.agent_id));
    }
    let found = st.chats.chat_mut(&req.agent_id, &req.session_id).sends.get(&req.message_id).cloned();
    Ok(match found {
        Some((entry_id, at)) => pb::GetGrokBotSendStatusResponse {
            status: pb::GrokBotSendStatus::Accepted as i32,
            echo_entry_id: Some(entry_id),
            rejection_code: None,
            accepted_at_ms: Some(at),
        },
        None => pb::GetGrokBotSendStatusResponse { status: pb::GrokBotSendStatus::NotFound as i32, ..Default::default() },
    })
}

pub fn interrupt(ctx: &Ctx, req: pb::InterruptGrokBotAgentRunRequest) -> RpcResult<pb::InterruptGrokBotAgentRunResponse> {
    check_profile_b(ctx)?;
    let now = ctx.inner.now_ms();
    let mut st = ctx.inner.st();
    let agent = st.chats.agent_mut(&req.agent_id).ok_or_else(|| not_found(&req.agent_id))?;
    let had_active_run = match agent.run.take() {
        Some(run) => {
            run.cancel.store(true, Ordering::SeqCst);
            agent.live = Live { updated_at_ms: now, ..Default::default() };
            true
        }
        None => false,
    };
    let live = agent.live_proto();
    drop(st);
    if had_active_run {
        let _ = ctx.inner.chat_events.send(ChatEvent::AgentState { live, client: None });
    }
    Ok(pb::InterruptGrokBotAgentRunResponse { had_active_run })
}

pub fn start_fresh(ctx: &Ctx, req: pb::StartFreshGrokBotConversationRequest) -> RpcResult<pb::StartFreshGrokBotConversationResponse> {
    check_profile_b(ctx)?;
    let session_id = req.session_id.unwrap_or_default();
    let mut st = ctx.inner.st();
    if st.chats.agent(&req.agent_id).is_none() {
        return Err(not_found(&req.agent_id));
    }
    let chat = st.chats.chat_mut(&req.agent_id, &session_id);
    chat.generation += 1;
    chat.rows.clear();
    chat.next_seq = 1;
    chat.updated_seq = 0;
    let new_generation = chat.generation;
    drop(st);
    let _ = ctx.inner.chat_events.send(ChatEvent::Cleared { agent_id: req.agent_id, session_id, new_generation });
    Ok(pb::StartFreshGrokBotConversationResponse {})
}

// -------------------------------------------------------------------------------------------
// The bot
// -------------------------------------------------------------------------------------------

fn set_live(inner: &Inner, agent_id: &str, turn: u64, update: impl FnOnce(&mut Live)) -> bool {
    let now = inner.now_ms();
    let mut st = inner.st();
    let Some(agent) = st.chats.agent_mut(agent_id) else { return false };
    if agent.run.as_ref().map(|r| r.turn) != Some(turn) {
        return false;
    }
    update(&mut agent.live);
    agent.live.updated_at_ms = now;
    let live = agent.live_proto();
    drop(st);
    let _ = inner.chat_events.send(ChatEvent::AgentState { live, client: None });
    true
}

/// Control API: sets a bot's live state and tells the watchers.
pub fn set_live_state(inner: &Inner, spec: LiveSpec) -> Result<(), String> {
    let now = inner.now_ms();
    let mut st = inner.st();
    let agent = st.chats.agent_mut(&spec.agent_id).ok_or_else(|| format!("no bot {:?}", spec.agent_id))?;
    agent.live = Live {
        is_running: spec.is_running,
        is_composing: spec.is_composing,
        session_id: spec.session_id,
        updated_at_ms: now,
        activity: spec.activity_kind.map(|kind| pb::GrokBotAgentLiveActivity {
            kind,
            tool: spec.activity_tool,
            detail: spec.activity_detail,
            target: spec.activity_target,
            ..Default::default()
        }),
    };
    let live = agent.live_proto();
    drop(st);
    let _ = inner.chat_events.send(ChatEvent::AgentState { live, client: None });
    inner.bump();
    Ok(())
}

/// A finished voice call shows up in the bot's main chat as a `voice-call` row.
///
/// ASSUMPTION: the row is written by the server when the client stores the call record
/// (`RecordGrokBotVoiceCall`); its body is `{kind, call: {callId, ...record}}` (the spec only
/// knows `call.callId`).
pub fn add_voice_call_row(inner: &Inner, agent_id: &str, call_id: &str, record: &Value) -> bool {
    if inner.st().chats.agent(agent_id).is_none() {
        return false;
    }
    // As production's rows (live, 2026-12): a summary under `call`, the rest under
    // `conversation`.
    let list = |key: &str| record.get(key).filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([]));
    let nudges = list("nudges");
    let answered = nudges.as_array().map_or(0, |n| n.iter().filter(|x| x.get("answeredAtMs").is_some_and(Value::is_number)).count());
    let call = json!({
        "callId": call_id,
        "realtimeConversationId": record.get("realtimeConversationId").cloned().unwrap_or(Value::Null),
        "durationMs": record.get("durationMs").cloned().unwrap_or(json!(0)),
        "endedAtMs": record.get("endedAtMs").cloned().unwrap_or(json!(0)),
        "ending": record.get("ending").cloned().unwrap_or(json!("hung-up")),
        "turnCount": list("turns").as_array().map_or(0, Vec::len),
        "nudgeCount": nudges.as_array().map_or(0, Vec::len),
        "answeredNudgeCount": answered,
    });
    let conversation = json!({"turns": list("turns"), "nudges": nudges, "events": list("events"), "toolCalls": list("toolCalls"), "overheard": list("overheard")});
    add_and_announce(inner, agent_id, "", "voice-call", None, json!({"kind": "voice-call", "timestampMs": inner.now_ms(), "call": call, "conversation": conversation}));
    true
}

/// What a call passed on to the bot (here: the farewell after the hang-up) as production
/// stores it: a `message` row with the user's role in the channel `voice:<call id>`.
pub fn add_voice_task_row(inner: &Inner, agent_id: &str, call_id: &str, text: &str) {
    if inner.st().chats.agent(agent_id).is_none() {
        return;
    }
    let body = json!({
        "kind": "message", "role": "user", "content": text, "isStreaming": false,
        "clientNonce": uuid::Uuid::new_v4().to_string(), "requestId": uuid::Uuid::new_v4().to_string(),
        "channel": format!("voice:{call_id}"), "channelSender": "the call",
        "author": {"kind": "cursor_user", "id": "user", "name": "User"}, "timestampMs": inner.now_ms(),
    });
    add_and_announce(inner, agent_id, "", "message", None, body);
}

/// What the bot sends to a channel of its main chat (`send-message`, `message.type` text): to
/// `voice:<call id>` it is the answer to work handed on in that call. `entry_id`: the row's id
/// (the same id again replaces the row: an update, as the server sends it); `None`: a new one.
pub fn add_channel_message(inner: &Inner, agent_id: &str, channel: &str, text: &str, entry_id: Option<&str>) {
    if inner.st().chats.agent(agent_id).is_none() {
        return;
    }
    let body = json!({
        "kind": "send-message", "message": {"type": "text", "channel": channel, "content": text},
        "isStreaming": false, "timestampMs": inner.now_ms(),
    });
    add_and_announce(inner, agent_id, "", "send-message", entry_id, body);
}

/// `ReportGrokBotClientPresence`: the client says which chat is on screen (and that the user is
/// typing). Recorded; the answer is a default.
pub fn report_presence(ctx: &Ctx, req: pb::ReportGrokBotClientPresenceRequest) -> RpcResult<pb::ReportGrokBotClientPresenceResponse> {
    check_profile_b(ctx)?;
    let mut st = ctx.inner.st();
    if st.chats.agent(&req.agent_id).is_none() {
        return Err(not_found(&req.agent_id));
    }
    st.chats.presence.push(json!({
        "agent_id": req.agent_id, "viewing": req.viewing, "surface": req.surface, "trigger": req.trigger,
        "intent": req.intent, "install_id": req.install_id,
    }));
    Ok(pb::ReportGrokBotClientPresenceResponse { presence_ttl_ms: 60_000, intro_turn_started: false })
}

/// `ResolveGrokBotLocalToolPermission`: the user answered a permission card (a `send-message`
/// row of type `local-tool-permission`). The row's `ask.status` follows the answer.
pub fn resolve_permission(ctx: &Ctx, req: pb::ResolveGrokBotLocalToolPermissionRequest) -> RpcResult<pb::ResolveGrokBotLocalToolPermissionResponse> {
    check_profile_b(ctx)?;
    use pb::GrokBotLocalToolPermissionCardResolution as R;
    let status = match R::try_from(req.resolution) {
        Ok(R::AllowOnce) => "allowed",
        Ok(R::Always) => "always",
        Ok(R::Deny) => "denied",
        Ok(R::Never) => "never",
        _ => return Err(RpcError::new(Code::InvalidArgument, "resolution is required")),
    };
    let session_id = req.session_id.clone().unwrap_or_default();
    let mut st = ctx.inner.st();
    if st.chats.agent(&req.agent_id).is_none() {
        return Err(not_found(&req.agent_id));
    }
    st.chats.resolutions.push(json!({
        "agent_id": req.agent_id, "session_id": session_id, "entry_id": req.entry_id, "request_id": req.request_id,
        "resolution": status,
    }));
    let chat = st.chats.chat_mut(&req.agent_id, &session_id);
    let found = chat.rows.iter().find(|r| r.entry_id == req.entry_id).and_then(|r| serde_json::from_slice::<Value>(&r.body).ok());
    let Some(mut body) = found else {
        return Err(RpcError::new(Code::NotFound, format!("no permission card {:?}", req.entry_id)));
    };
    if body["message"]["ask"]["requestId"].as_str() != Some(req.request_id.as_str()) {
        return Err(RpcError::new(Code::FailedPrecondition, "the card does not carry this request"));
    }
    body["message"]["ask"]["status"] = json!(status);
    let row = chat.upsert("send-message", &req.entry_id, &body);
    let generation = chat.generation;
    drop(st);
    let _ = ctx.inner.chat_events.send(ChatEvent::Rows { agent_id: req.agent_id, session_id, generation, rows: vec![row] });
    Ok(pb::ResolveGrokBotLocalToolPermissionResponse { dispatched: true, workflow_id: None })
}

fn preview_prefixes(text: &str, steps: Option<usize>) -> Vec<String> {
    let words: Vec<&str> = text.split_inclusive(char::is_whitespace).collect();
    if words.len() <= 1 {
        return Vec::new();
    }
    let steps = steps.unwrap_or_else(|| words.len().div_ceil(3)).clamp(1, 12).min(words.len() - 1);
    (1..=steps).map(|i| words[..words.len() * i / (steps + 1)].concat()).filter(|p| !p.is_empty()).collect()
}

/// Starts a bot turn: optional pause, previews, the reply row. `user_text` is `None` for a
/// message the bot sends on its own (control: "say").
pub fn start_turn(inner: &Arc<Inner>, agent_id: &str, session_id: &str, user_text: Option<String>, script: ReplyScript) {
    let cancel = Arc::new(AtomicBool::new(false));
    let turn = {
        let mut st = inner.st();
        st.chats.next_turn += 1;
        let turn = st.chats.next_turn;
        if let Some(agent) = st.chats.agent_mut(agent_id) {
            if let Some(old) = agent.run.replace(Run { turn, cancel: cancel.clone() }) {
                old.cancel.store(true, Ordering::SeqCst);
            }
        }
        turn
    };
    let (inner, agent_id, session_id) = (inner.clone(), agent_id.to_owned(), session_id.to_owned());
    tokio::spawn(async move {
        run_turn(&inner, &agent_id, &session_id, turn, &cancel, user_text, script).await;
        inner.bump();
    });
}

async fn run_turn(inner: &Arc<Inner>, agent_id: &str, session_id: &str, turn: u64, cancel: &AtomicBool, user_text: Option<String>, script: ReplyScript) {
    let cfg = inner.cfg();
    let cancelled = || cancel.load(Ordering::SeqCst);
    if !set_live(inner, agent_id, turn, |l| {
        l.is_running = true;
        l.is_composing = false;
        l.session_id = session_id.to_owned();
    }) {
        return;
    }
    tokio::time::sleep(Duration::from_millis(script.delay_ms.unwrap_or(cfg.reply_delay_ms))).await;
    if cancelled() {
        return;
    }

    if let Some(code) = script.fail_code {
        let failed = pb::GrokBotTranscriptWatchTurnFailed {
            agent_id: agent_id.to_owned(),
            session_id: session_id.to_owned(),
            turn_id: format!("turn-{turn}"),
            code,
            summary: script.fail_summary.clone().unwrap_or_else(|| "The bot could not finish this turn.".into()),
            failed_at_ms: inner.now_ms(),
        };
        let _ = inner.chat_events.send(ChatEvent::TurnFailed(failed));
        finish_turn(inner, agent_id, turn, None);
        return;
    }

    let text = match (&script.text, script.long_chars, &user_text) {
        (Some(t), _, _) => t.clone(),
        (None, Some(n), _) => "All work and no play makes the station a dull toy. ".chars().cycle().take(n).collect(),
        (None, None, Some(user)) => format!("You said: {user}"),
        (None, None, None) => "Hello from the fake bot.".to_owned(),
    };

    for body in &script.extra_rows {
        let kind = body["kind"].as_str().unwrap_or("event").to_owned();
        add_and_announce(inner, agent_id, session_id, &kind, None, body.clone());
    }

    set_live(inner, agent_id, turn, |l| l.is_composing = true);
    let entry_id = inner.st().chats.new_entry_id();
    if cfg.reply_streaming_row {
        // The desktop hides such a row until content arrives.
        add_and_announce(
            inner,
            agent_id,
            session_id,
            "send-message",
            Some(&entry_id),
            json!({"kind": "send-message", "timestampMs": inner.now_ms(), "message": {"type": "text", "content": ""}, "streaming": true}),
        );
    }
    if cfg.reply_previews {
        for (i, prefix) in preview_prefixes(&text, script.preview_steps).into_iter().enumerate() {
            if cancelled() {
                break;
            }
            let now = inner.now_ms();
            let _ = inner.chat_events.send(ChatEvent::ReplyPreview(pb::GrokBotTranscriptWatchReplyPreview {
                agent_id: agent_id.to_owned(),
                session_id: session_id.to_owned(),
                entry_id: entry_id.clone(),
                seq: i as u32 + 1,
                text: prefix,
                withdrawn: false,
                timestamp_ms: now,
                expires_at_ms: now + 30_000,
            }));
            tokio::time::sleep(Duration::from_millis(cfg.reply_chunk_delay_ms)).await;
        }
    }
    if cancelled() {
        // The reply was interrupted: take the preview back.
        let now = inner.now_ms();
        let _ = inner.chat_events.send(ChatEvent::ReplyPreview(pb::GrokBotTranscriptWatchReplyPreview {
            agent_id: agent_id.to_owned(),
            session_id: session_id.to_owned(),
            entry_id,
            seq: u32::MAX,
            text: String::new(),
            withdrawn: true,
            timestamp_ms: now,
            expires_at_ms: now,
        }));
        return;
    }
    add_and_announce(
        inner,
        agent_id,
        session_id,
        "send-message",
        Some(&entry_id),
        json!({"kind": "send-message", "timestampMs": inner.now_ms(), "message": {"type": "text", "content": text}}),
    );
    finish_turn(inner, agent_id, turn, Some((entry_id, text)));
}

fn add_and_announce(inner: &Inner, agent_id: &str, session_id: &str, kind: &str, entry_id: Option<&str>, body: Value) {
    let (row, generation) = {
        let mut st = inner.st();
        let row = st.chats.add_row(agent_id, session_id, kind, entry_id, body);
        (row, st.chats.chat_mut(agent_id, session_id).generation)
    };
    let _ = inner.chat_events.send(ChatEvent::Rows { agent_id: agent_id.to_owned(), session_id: session_id.to_owned(), generation, rows: vec![row] });
}

fn finish_turn(inner: &Inner, agent_id: &str, turn: u64, reply: Option<(String, String)>) {
    let now = inner.now_ms();
    let mut st = inner.st();
    let Some(agent) = st.chats.agent_mut(agent_id) else { return };
    if agent.run.as_ref().map(|r| r.turn) == Some(turn) {
        agent.run = None;
        agent.live = Live { updated_at_ms: now, ..Default::default() };
    }
    if let Some((entry_id, text)) = reply {
        agent.client.unread_count += 1;
        agent.client.last_activity_at_ms = Some(now);
        agent.client.last_entry_id = Some(entry_id);
        agent.client.last_entry_kind = Some("send-message".into());
        agent.client.last_message_preview = Some(text.chars().take(140).collect());
        agent.client.updated_at_ms = now;
    }
    let (live, client) = (agent.live_proto(), agent.client.clone());
    drop(st);
    let _ = inner.chat_events.send(ChatEvent::AgentState { live, client: Some(client) });
}

// -------------------------------------------------------------------------------------------
// WatchGrokBotTranscripts
// -------------------------------------------------------------------------------------------

fn frame(f: WatchFrame) -> pb::GrokBotTranscriptWatchFrame {
    pb::GrokBotTranscriptWatchFrame { frame: Some(f) }
}

struct WatchParams {
    cursors: Vec<pb::GrokBotTranscriptCursor>,
    all_agents: bool,
    inline_max: u32,
    previews: bool,
}

impl WatchParams {
    fn watches(&self, agent_id: &str, session_id: &str) -> bool {
        self.cursors.iter().any(|c| c.agent_id == agent_id && c.session_id == session_id)
    }

    fn watches_agent(&self, agent_id: &str) -> bool {
        self.all_agents || self.cursors.iter().any(|c| c.agent_id == agent_id)
    }
}

/// `WatchGrokBotTranscripts`: `connected`, an agent-state snapshot, a replay of the rows after
/// each cursor, then live frames and heartbeats until the stream's lifetime ends.
pub fn watch(ctx: &Ctx, body: &Bytes) -> Response<Body> {
    let req = match decode_stream_request::<pb::WatchGrokBotTranscriptsRequest>(ctx, body) {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = check_profile_b(ctx) {
        return stream_error_response(ctx, e);
    }
    if req.cursors.len() > 256 {
        ctx.violation("transcripts/cursors", format!("{} cursors; one stream covers at most 256 chats", req.cursors.len()));
        return stream_error_response(ctx, RpcError::new(Code::InvalidArgument, "too many cursors"));
    }
    // A watch without cursors is what the desktop opens first (`include_unlisted_agents: true`,
    // no cursors): it wants the agent-state snapshot and live frames of every bot. Only a watch
    // that names nothing at all is pointless.
    if req.cursors.is_empty() && req.include_unlisted_agents != Some(true) {
        ctx.violation("transcripts/cursors", "watch without cursors and without include_unlisted_agents");
    }
    let params = WatchParams {
        cursors: req.cursors,
        all_agents: req.include_unlisted_agents.unwrap_or(false),
        inline_max: req.inline_body_max_bytes,
        previews: req.accept_reply_previews.unwrap_or(false),
    };
    // Subscribe before the replay is computed, so that no row falls between the two.
    let events = ctx.inner.chat_events.subscribe();
    let (resp, tx) = stream_response(ctx);
    tokio::spawn(watch_task(ctx.inner.clone(), params, events, tx));
    resp
}

async fn watch_task(inner: Arc<Inner>, params: WatchParams, mut events: broadcast::Receiver<ChatEvent>, tx: StreamTx) {
    let cfg = inner.cfg();
    let opened = tokio::time::Instant::now();
    let stream_id = {
        let mut st = inner.st();
        st.chats.next_stream += 1;
        st.chats.watchers += 1;
        format!("tw-{}", st.chats.next_stream)
    };
    inner.bump();
    let end = run_watch(&inner, &cfg, &params, &mut events, &tx, &stream_id, opened).await;
    match end {
        Some(Ok(())) => tx.end(EndStream::ok()).await,
        Some(Err(e)) => tx.end(EndStream::error(e)).await,
        None => tx.abort().await,
    }
    inner.st().chats.watchers -= 1;
    inner.bump();
}

/// Returns how to end the stream: `Some(Ok)` cleanly, `Some(Err)` with an error trailer,
/// `None` by cutting the connection (also used when the client is already gone).
async fn run_watch(
    inner: &Inner,
    cfg: &crate::config::Config,
    params: &WatchParams,
    events: &mut broadcast::Receiver<ChatEvent>,
    tx: &StreamTx,
    stream_id: &str,
    opened: tokio::time::Instant,
) -> Option<Result<(), ConnectError>> {
    let connected = pb::GrokBotTranscriptWatchConnected {
        stream_id: stream_id.to_owned(),
        server_time_ms: inner.now_ms(),
        absolute_lifetime_ms: cfg.transcript_lifetime_ms as i64,
    };
    if !tx.send(&frame(WatchFrame::Connected(connected))).await {
        return None;
    }

    // Snapshot of the bots' state, then the replay per cursor.
    let mut first = Vec::new();
    {
        let mut st = inner.st();
        let agents: Vec<&AgentRec> = st.chats.agents.iter().filter(|a| params.watches_agent(&a.agent.agent_id)).collect();
        // ASSUMPTION: the stream starts with a snapshot of live and client state.
        first.push(frame(WatchFrame::AgentState(pb::GrokBotTranscriptWatchAgentState {
            live: agents.iter().map(|a| a.live_proto()).collect(),
            snapshot: true,
            client: agents.iter().map(|a| a.client.clone()).collect(),
        })));
        for cursor in &params.cursors {
            if st.chats.agent(&cursor.agent_id).is_none() {
                continue;
            }
            let chat = st.chats.chat_mut(&cursor.agent_id, &cursor.session_id).clone();
            let mut after = cursor.after_updated_seq;
            if cursor.generation != chat.generation && cursor.generation != 0 {
                // The conversation was cleared while the client was away.
                first.push(frame(WatchFrame::Cleared(pb::GrokBotTranscriptWatchCleared {
                    agent_id: cursor.agent_id.clone(),
                    new_generation: chat.generation,
                    session_id: cursor.session_id.clone(),
                })));
                after = 0;
            } else if after > chat.updated_seq {
                // A cursor the server cannot serve: the client re-reads the chat.
                first.push(frame(WatchFrame::CursorTooOld(pb::GrokBotTranscriptWatchCursorTooOld {
                    agent_id: cursor.agent_id.clone(),
                    generation: chat.generation,
                    session_id: cursor.session_id.clone(),
                })));
                continue;
            }
            let mut rows: Vec<&Row> = chat.rows.iter().filter(|r| r.updated_seq > after).collect();
            rows.sort_by_key(|r| r.updated_seq);
            for batch in rows.chunks(50) {
                first.push(frame(WatchFrame::Rows(pb::GrokBotTranscriptWatchRows {
                    agent_id: cursor.agent_id.clone(),
                    generation: chat.generation,
                    entries: batch.iter().map(|r| entry_proto(r, params.inline_max, u32::MAX, None)).collect(),
                    deletes: Vec::new(),
                    replay: true,
                    session_id: cursor.session_id.clone(),
                })));
            }
        }
    }
    for f in &first {
        if !tx.send(f).await {
            return None;
        }
    }

    let lifetime = opened + Duration::from_millis(cfg.transcript_lifetime_ms);
    let mut beat = tokio::time::interval(Duration::from_millis(cfg.transcript_heartbeat_ms.max(10)));
    beat.tick().await;
    loop {
        let out = tokio::select! {
            () = tx.closed() => return None,
            () = tokio::time::sleep_until(lifetime) => return Some(Ok(())),
            _ = beat.tick() => Some(frame(WatchFrame::Heartbeat(pb::GrokBotTranscriptWatchHeartbeat { server_time_ms: inner.now_ms() }))),
            event = events.recv() => match event {
                Ok(ChatEvent::Rows { agent_id, session_id, generation, rows }) => params.watches(&agent_id, &session_id).then(|| {
                    frame(WatchFrame::Rows(pb::GrokBotTranscriptWatchRows {
                        entries: rows.iter().map(|r| entry_proto(r, params.inline_max, u32::MAX, None)).collect(),
                        agent_id,
                        generation,
                        deletes: Vec::new(),
                        replay: false,
                        session_id,
                    }))
                }),
                Ok(ChatEvent::Cleared { agent_id, session_id, new_generation }) => params
                    .watches(&agent_id, &session_id)
                    .then(|| frame(WatchFrame::Cleared(pb::GrokBotTranscriptWatchCleared { agent_id, new_generation, session_id }))),
                Ok(ChatEvent::AgentState { live, client }) => params.watches_agent(&live.agent_id).then(|| {
                    frame(WatchFrame::AgentState(pb::GrokBotTranscriptWatchAgentState {
                        live: vec![live],
                        snapshot: false,
                        client: client.into_iter().collect(),
                    }))
                }),
                Ok(ChatEvent::ReplyPreview(p)) => {
                    (params.previews && params.watches(&p.agent_id, &p.session_id)).then(|| frame(WatchFrame::ReplyPreview(p)))
                }
                Ok(ChatEvent::TurnFailed(t)) => params.watches(&t.agent_id, &t.session_id).then(|| frame(WatchFrame::TurnFailed(t))),
                Ok(ChatEvent::Drop { graceful: true }) => return Some(Err(ConnectError::new(Code::Unavailable, "the backend is restarting"))),
                Ok(ChatEvent::Drop { graceful: false }) => return None,
                // Fell behind: make the client reconnect with its cursors.
                Err(broadcast::error::RecvError::Lagged(_)) => return Some(Err(ConnectError::new(Code::Unavailable, "watch stream fell behind"))),
                Err(broadcast::error::RecvError::Closed) => return Some(Ok(())),
            },
        };
        if let Some(f) = out {
            if !tx.send(&f).await {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_get_sequence_numbers_and_updates_bump_updated_seq() {
        let mut s = ChatState::with_fixtures();
        let chat = s.chats.get(&("bot_main_0001".to_owned(), String::new())).unwrap().clone();
        assert_eq!(chat.rows.iter().map(|r| r.seq).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(chat.rows.iter().map(|r| r.updated_seq).collect::<Vec<_>>(), [1, 2, 3]);
        let row = s.add_row("bot_main_0001", "", "send-message", None, json!({"message": {"type": "text", "content": ""}, "streaming": true}));
        assert_eq!((row.seq, row.updated_seq), (4, 4));
        // Updating the same entry keeps seq and raises updated_seq.
        let again = s.add_row("bot_main_0001", "", "send-message", Some(&row.entry_id), json!({"message": {"type": "text", "content": "done"}}));
        assert_eq!((again.seq, again.updated_seq), (4, 5));
        let body: Value = serde_json::from_slice(&again.body).unwrap();
        assert_eq!(body["id"], row.entry_id.as_str());
        assert_eq!(body["kind"], "send-message");
        assert_eq!(s.chats[&("bot_main_0001".to_owned(), String::new())].rows.len(), 4);
    }

    #[test]
    fn entry_has_exactly_one_body_form() {
        let row = Row { seq: 1, updated_seq: 1, entry_kind: "message".into(), entry_id: "e".into(), body: vec![b'x'; 1000] };
        let mut blobs = BTreeMap::new();
        let inline = entry_proto(&row, 0, 4096, Some(&mut blobs));
        assert!(inline.body.is_some() && inline.blob_hash.is_none() && !inline.body_omitted);
        let omitted = entry_proto(&row, 512, 4096, Some(&mut blobs));
        assert!(omitted.body.is_none() && omitted.blob_hash.is_none() && omitted.body_omitted);
        let blob = entry_proto(&row, 0, 100, Some(&mut blobs));
        assert!(blob.body.is_none() && !blob.body_omitted);
        assert_eq!(blobs.get(blob.blob_hash.as_deref().unwrap()).map(Vec::len), Some(1000));
    }

    #[test]
    fn previews_grow_and_never_equal_the_full_text() {
        let text = "one two three four five six seven eight nine ten";
        let prefixes = preview_prefixes(text, None);
        assert!(!prefixes.is_empty());
        for pair in prefixes.windows(2) {
            assert!(pair[1].len() > pair[0].len() && pair[1].starts_with(&pair[0]));
        }
        assert!(prefixes.iter().all(|p| text.starts_with(p.as_str()) && p.len() < text.len()));
        assert_eq!(preview_prefixes(text, Some(2)).len(), 2);
        assert!(preview_prefixes("word", None).is_empty());
    }
}
