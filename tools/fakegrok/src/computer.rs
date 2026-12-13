//! The computer ("remote control") channel (protocol spec §3): credential issuance, the Watch
//! server stream, Poll with acknowledgements, Submit, Withdraw, and the "agent side": queueing
//! requests for a computer and assembling what it answers.
//!
//! The emulator also judges what a computer sends: frames are parsed against the `agent.v1`
//! schema and checked for ordering and kind, and every problem is recorded as a violation.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::grok_bot_user_computer_request_frame::Frame as ReqFrame;
use grokpb::aiserver::v1::grok_bot_user_computer_response_frame::Frame as RespFrame;
use grokpb::aiserver::v1::watch_grok_bot_user_computer_requests_event::Event as WatchEvent;
use grokpb::connect::{Code, ConnectError, EndStream};
use grokpb::{agent::v1 as agent, type_names};
use http::Response;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::headers::{check_profile_a, check_profile_b};
use crate::http::{decode_stream_request, stream_error_response, stream_response, Body, Ctx, RpcError, RpcResult};
use crate::state::{clip, random_token, Inner, State};

const MAX_EVENTS: usize = 4000;

// -------------------------------------------------------------------------------------------
// State
// -------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Credential {
    #[serde(skip)]
    pub value: String,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub revoked: bool,
    /// A Watch stream connected with it.
    pub proven: bool,
}

/// How a Watch stream is ended from the server side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchEnd {
    /// End-of-stream envelope with `unavailable` (a backend restart).
    Unavailable,
    /// Clean end `{}` (server-side stream lifetime): the client redials at once.
    Clean,
    /// End-of-stream envelope with `unauthenticated` (credential rejected).
    Unauthenticated,
    /// Connection cut without an end-of-stream envelope.
    Abort,
}

enum WatchCmd {
    Notify,
    End(WatchEnd),
}

struct StreamHandle {
    id: u64,
    presence_token: String,
    credential: String,
    connected: bool,
    opened_ms: i64,
    tx: mpsc::UnboundedSender<WatchCmd>,
}

#[derive(Debug, Clone)]
struct QueueItem {
    id: String,
    frame: pb::GrokBotUserComputerRequestFrame,
    enqueued_at_ms: i64,
}

struct Delivered {
    item: QueueItem,
    delivered_at_ms: i64,
    deliveries: u32,
}

pub struct Machine {
    pub machine_id: String,
    pub owner: String,
    pub label: String,
    pub kind: String,
    /// The machine's permission setting on the server: ask | always | never.
    pub permission: Option<String>,
    pub permission_updates: u32,
    pub registered: bool,
    pub registered_at_ms: i64,
    pub register_count: u32,
    /// The user removed the computer from the account.
    pub removed: bool,
    pub credentials: Vec<Credential>,
    pub hello: Option<pb::GrokBotUserComputerHello>,
    pub last_seen_ms: i64,
    pub polls: u64,
    pub submits: u64,
    pub watches: u64,
    pub acked: u64,
    pub redeliveries: u64,
    pub withdrawn: u32,
    queue: VecDeque<QueueItem>,
    unacked: Vec<Delivered>,
    streams: Vec<StreamHandle>,
}

impl Machine {
    pub fn new(machine_id: &str) -> Self {
        Self {
            machine_id: machine_id.to_owned(),
            owner: String::new(),
            label: String::new(),
            kind: String::new(),
            permission: None,
            permission_updates: 0,
            registered: false,
            registered_at_ms: 0,
            register_count: 0,
            removed: false,
            credentials: Vec::new(),
            hello: None,
            last_seen_ms: 0,
            polls: 0,
            submits: 0,
            watches: 0,
            acked: 0,
            redeliveries: 0,
            withdrawn: 0,
            queue: VecDeque::new(),
            unacked: Vec::new(),
            streams: Vec::new(),
        }
    }

    pub fn has_valid_credential(&self, now_ms: i64) -> bool {
        self.credentials.iter().any(|c| !c.revoked && c.expires_at_ms > now_ms)
    }

    /// Online means: a Watch stream is open and got its `connected` event.
    pub fn online(&self) -> bool {
        self.streams.iter().any(|s| s.connected)
    }

    pub fn pending(&self) -> u32 {
        (self.queue.len() + self.unacked.len()) as u32
    }

    pub fn to_proto(&self) -> pb::SandMachine {
        pb::SandMachine {
            machine_id: self.machine_id.clone(),
            label: self.label.clone(),
            local_tool_permission: self.permission.clone(),
            messages_enabled: false,
            kind: self.kind.clone(),
            connected: self.online(),
            last_heartbeat_at_ms: (self.last_seen_ms > 0).then_some(self.last_seen_ms),
            last_registered_at_ms: self.registered_at_ms,
        }
    }

    /// JSON view for the control API.
    pub fn to_json(&self, now_ms: i64) -> Value {
        let hello = self.hello.as_ref().map(|h| {
            let caps = h.capabilities.clone().unwrap_or_default();
            json!({
                "label": h.label, "local_root": h.local_root, "terminals_folder": h.terminals_folder,
                "standing": h.standing, "supervised": h.supervised, "variant": h.variant,
                "server_authoritative": h.server_authoritative, "kind": h.kind,
                "capabilities": {
                    "messages_op": caps.messages_op, "messages_op_generation": caps.messages_op_generation,
                    "local_standing_grants": caps.local_standing_grants, "ai_tool_setup": caps.ai_tool_setup,
                    "shell": caps.shell, "url_file_transfer": caps.url_file_transfer,
                    "local_tool_image_uploads": caps.local_tool_image_uploads, "desktop_mcp": caps.desktop_mcp,
                    "mobile_local_tools": caps.mobile_local_tools.iter().map(|t| t.tool_id.clone()).collect::<Vec<_>>(),
                },
            })
        });
        json!({
            "machine_id": self.machine_id,
            "label": self.label,
            "kind": self.kind,
            "permission": self.permission,
            "permission_updates": self.permission_updates,
            "registered": self.registered,
            "register_count": self.register_count,
            "removed": self.removed,
            "online": self.online(),
            "streams": self.streams.iter().map(|s| json!({
                "id": s.id, "connected": s.connected, "presence_token": s.presence_token, "opened_ms": s.opened_ms,
            })).collect::<Vec<_>>(),
            "credentials": self.credentials.iter().map(|c| json!({
                "issued_at_ms": c.issued_at_ms, "expires_at_ms": c.expires_at_ms, "revoked": c.revoked,
                "proven": c.proven, "valid": !c.revoked && c.expires_at_ms > now_ms,
            })).collect::<Vec<_>>(),
            "queued": self.queue.len(),
            "unacked": self.unacked.len(),
            "polls": self.polls,
            "submits": self.submits,
            "watches": self.watches,
            "acked": self.acked,
            "redeliveries": self.redeliveries,
            "withdrawn": self.withdrawn,
            "last_seen_ms": self.last_seen_ms,
            "hello": hello,
        })
    }

    fn notify(&self) {
        for s in &self.streams {
            let _ = s.tx.send(WatchCmd::Notify);
        }
    }

    /// Ends the machine's Watch streams. Returns how many were open.
    pub fn end_streams(&mut self, how: WatchEnd) -> usize {
        let n = self.streams.len();
        for s in self.streams.drain(..) {
            let _ = s.tx.send(WatchCmd::End(how));
        }
        n
    }
}

/// What a request is, for bookkeeping and for judging the answer frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    Exec,
    /// upload, download, discover_ai_tool: answered with file / file_error.
    File,
    Messages,
    LocalTool,
    DesktopMcp,
    /// put_file_to_url / get_file_from_url / empty frame: a control throw or url_transfer.
    Other,
}

/// One request sent to a computer and everything it answered.
#[derive(Debug, Clone, Serialize)]
pub struct RequestRecord {
    pub request_id: String,
    pub machine_id: String,
    /// `exec/shell`, `exec/read`, `exec/ls`, `exec/background`, `exec/other`, `upload`,
    /// `download`, `messages_op`, `local_tool`, `discover_ai_tool`, `put_file_to_url`,
    /// `get_file_from_url`, `desktop_mcp_op`, `retire_approval`, `empty`.
    pub kind: String,
    pub family: Family,
    /// queued | delivered | answering | done
    pub state: String,
    /// ok | error, once done.
    pub outcome: Option<String>,
    pub enqueued_at_ms: i64,
    pub delivered_at_ms: Option<i64>,
    pub done_at_ms: Option<i64>,
    pub cancel_requested: bool,
    pub frames: u32,
    /// `messages_accepted` keep-alive frames.
    pub keepalives: u32,
    /// Exec heartbeat control frames.
    pub heartbeats: u32,
    /// The exec id the computer assigned.
    pub exec_id: Option<u64>,
    pub stdout: String,
    pub stderr: String,
    /// `shellStream.exit`, if one came.
    pub exit: Option<Value>,
    pub exit_code: Option<i64>,
    /// The result message: readResult / lsResult / backgroundShellSpawnResult, or the
    /// shellStream event that ended a shell without running it (rejected, backgrounded, ...).
    pub result: Option<Value>,
    /// throw.error, file_error, messages_error, failed local tool, MCP error.
    pub error: Option<String>,
    pub cwd_state: Option<String>,
    pub file_bytes: u64,
    pub file_chunks: u32,
    pub file_sha256: Option<String>,
    /// For uploads: what was sent.
    pub upload_bytes: Option<u64>,
    pub upload_sha256: Option<String>,
    /// Every answer frame as JSON, in order (file data elided).
    pub events: Vec<Value>,
    #[serde(skip)]
    pub file: Vec<u8>,
    #[serde(skip)]
    next_seq: u32,
    #[serde(skip)]
    thrown: bool,
}

impl RequestRecord {
    fn new(request_id: &str, machine_id: &str, kind: &str, family: Family, now_ms: i64) -> Self {
        Self {
            request_id: request_id.to_owned(),
            machine_id: machine_id.to_owned(),
            kind: kind.to_owned(),
            family,
            state: "queued".into(),
            outcome: None,
            enqueued_at_ms: now_ms,
            delivered_at_ms: None,
            done_at_ms: None,
            cancel_requested: false,
            frames: 0,
            keepalives: 0,
            heartbeats: 0,
            exec_id: None,
            stdout: String::new(),
            stderr: String::new(),
            exit: None,
            exit_code: None,
            result: None,
            error: None,
            cwd_state: None,
            file_bytes: 0,
            file_chunks: 0,
            file_sha256: None,
            upload_bytes: None,
            upload_sha256: None,
            events: Vec::new(),
            file: Vec::new(),
            next_seq: 0,
            thrown: false,
        }
    }

    pub fn is_done(&self) -> bool {
        self.state == "done"
    }

    fn finish(&mut self, ok: bool, now_ms: i64) {
        if !self.is_done() {
            self.state = "done".into();
            self.done_at_ms = Some(now_ms);
            self.outcome = Some(if ok && self.error.is_none() { "ok" } else { "error" }.into());
        }
    }

    fn event(&mut self, value: Value) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(value);
        }
    }

    /// Applies one answer frame. Returns the violations it shows (rule, detail).
    fn apply(&mut self, frame: &RespFrame, now_ms: i64) -> Vec<(&'static str, String)> {
        let mut bad = Vec::new();
        self.frames += 1;
        if self.state == "queued" {
            bad.push(("submit/answer-before-delivery", "answer frame for a request that no poll has handed out yet".to_owned()));
        }
        // The keep-alive is valid for every request kind and never changes its state.
        if matches!(frame, RespFrame::MessagesAccepted(_)) && self.family != Family::Messages {
            self.keepalives += 1;
            self.event(json!({"keepalive": true}));
            return bad;
        }
        if self.is_done() {
            let close_after_throw = self.thrown
                && matches!(frame, RespFrame::Control(c) if c.message_json.contains("streamClose") || c.message_json.contains("stream_close"));
            if !close_after_throw {
                bad.push(("submit/frame-after-close", format!("{} frame after the request was closed", frame_name(frame))));
            }
        } else {
            self.state = "answering".into();
        }
        let family_ok = match frame {
            RespFrame::Client(_) => self.family == Family::Exec,
            RespFrame::Control(_) => matches!(self.family, Family::Exec | Family::Other),
            RespFrame::File(_) | RespFrame::FileError(_) => self.family == Family::File,
            RespFrame::MessagesResult(_) | RespFrame::MessagesError(_) | RespFrame::MessagesConsentResult(_) | RespFrame::MessagesAccepted(_) => {
                self.family == Family::Messages
            }
            RespFrame::LocalToolAccepted(_) | RespFrame::LocalToolResult(_) | RespFrame::LocalToolPermissionPending(_) => {
                self.family == Family::LocalTool
            }
            RespFrame::UrlTransfer(_) => self.family == Family::Other,
            RespFrame::DesktopMcpResult(_) => self.family == Family::DesktopMcp,
        };
        if !family_ok {
            bad.push(("submit/frame-kind-mismatch", format!("{} frame answers a {} request", frame_name(frame), self.kind)));
        }
        match frame {
            RespFrame::Client(c) => self.apply_client(&c.message_json, &mut bad),
            RespFrame::Control(c) => self.apply_control(c, now_ms, &mut bad),
            RespFrame::File(f) => {
                if f.seq != self.next_seq {
                    bad.push(("submit/file-seq", format!("file chunk seq {}, want {}", f.seq, self.next_seq)));
                }
                self.next_seq = f.seq.wrapping_add(1);
                self.file.extend_from_slice(&f.data);
                self.file_bytes += f.data.len() as u64;
                self.file_chunks += 1;
                self.event(json!({"file": {"seq": f.seq, "last": f.last, "bytes": f.data.len()}}));
                if f.last {
                    self.file_sha256 = Some(hex(&Sha256::digest(&self.file)));
                    self.finish(true, now_ms);
                }
            }
            RespFrame::FileError(e) => {
                self.error = Some(e.error.clone());
                self.event(json!({"file_error": {"error": e.error}}));
                self.finish(false, now_ms);
            }
            RespFrame::MessagesResult(r) => {
                self.result = serde_json::from_str(&r.result_json).ok();
                self.event(json!({"messages_result": {"result_json": r.result_json}}));
                self.finish(true, now_ms);
            }
            RespFrame::MessagesError(e) => {
                self.error = Some(e.error.clone());
                self.event(json!({"messages_error": {"error": e.error, "error_code": e.error_code}}));
                self.finish(false, now_ms);
            }
            RespFrame::MessagesConsentResult(r) => {
                self.event(json!({"messages_consent_result": {"verdict": r.verdict, "reason": r.reason}}));
                self.finish(true, now_ms);
            }
            RespFrame::MessagesAccepted(_) => {
                self.keepalives += 1;
                self.event(json!({"messages_accepted": true}));
            }
            RespFrame::LocalToolAccepted(a) => {
                self.event(json!({"local_tool_accepted": {"permission_granted": a.permission_granted}}));
            }
            RespFrame::LocalToolPermissionPending(p) => {
                self.event(json!({"local_tool_permission_pending": {"reason": p.reason}}));
            }
            RespFrame::LocalToolResult(r) => {
                self.event(json!({"local_tool_result": {
                    "status": r.status, "output_json": r.output_json, "error": r.error, "reason_code": r.reason_code,
                }}));
                self.result = serde_json::from_str(&r.output_json).ok();
                let failed = r.status != "ok" && r.status != "succeeded" && r.status != "success";
                if failed {
                    self.error = Some(r.error.clone());
                }
                self.finish(!failed, now_ms);
            }
            RespFrame::UrlTransfer(t) => {
                self.event(json!({"url_transfer": {"sha256": t.sha256, "size_bytes": t.size_bytes}}));
                self.finish(true, now_ms);
            }
            RespFrame::DesktopMcpResult(r) => {
                let parsed: Option<Value> = serde_json::from_str(&r.result_json).ok();
                if parsed.is_none() {
                    bad.push(("submit/mcp-json", "desktop_mcp_result.result_json is not JSON".to_owned()));
                }
                self.event(json!({"desktop_mcp_result": parsed.clone().unwrap_or(Value::Null)}));
                let failed = parsed.as_ref().is_some_and(|v| v["kind"] == "error");
                if failed {
                    self.error = parsed.as_ref().and_then(|v| v["error"].as_str()).map(str::to_owned);
                }
                self.result = parsed;
                self.finish(!failed, now_ms);
            }
        }
        bad
    }

    fn note_exec_id(&mut self, id: u64, what: &str, bad: &mut Vec<(&'static str, String)>) {
        match self.exec_id {
            None if id != 0 => self.exec_id = Some(id),
            Some(have) if have != id && id != 0 => {
                bad.push(("submit/exec-id", format!("{what} carries exec id {id}, earlier frames of the request had {have}")));
            }
            _ => {}
        }
    }

    fn apply_client(&mut self, message_json: &str, bad: &mut Vec<(&'static str, String)>) {
        let raw: Value = match serde_json::from_str(message_json) {
            Ok(v) => v,
            Err(e) => {
                bad.push(("submit/client-json", format!("client.message_json is not JSON: {e}")));
                self.event(json!({"client_invalid": clip(message_json, 400)}));
                return;
            }
        };
        if let Err(e) = serde_json::from_str::<agent::ExecClientMessage>(message_json) {
            bad.push(("submit/client-schema", format!("client.message_json is not an agent.v1.ExecClientMessage: {e}")));
        }
        check_json_style(&raw, "", bad);
        let id = raw["id"].as_u64().unwrap_or(0);
        if id == 0 {
            bad.push(("submit/exec-id", "client message without an exec id (ids start at 1)".to_owned()));
        }
        self.note_exec_id(id, "client message", bad);
        if let Some(stream) = raw.get("shellStream") {
            if let Some(data) = stream["stdout"]["data"].as_str() {
                self.stdout.push_str(data);
                if data.len() > 16 * 1024 {
                    bad.push(("submit/output-piece", format!("stdout piece of {} bytes; pieces are at most 16 kB", data.len())));
                }
            } else if let Some(data) = stream["stderr"]["data"].as_str() {
                self.stderr.push_str(data);
            } else if let Some(exit) = stream.get("exit") {
                self.exit = Some(exit.clone());
                // proto3 JSON omits a zero code.
                self.exit_code = Some(exit["code"].as_i64().unwrap_or(0));
            } else if stream.get("start").is_none() {
                // rejected, permissionDenied, backgrounded, sandboxUnsupported, hookContext
                self.result = Some(stream.clone());
            }
        } else {
            for case in ["readResult", "lsResult", "backgroundShellSpawnResult"] {
                if let Some(v) = raw.get(case) {
                    self.result = Some(json!({ case: v }));
                }
            }
        }
        self.event(json!({"client": raw}));
    }

    fn apply_control(&mut self, c: &pb::GrokBotUserComputerControlMessage, now_ms: i64, bad: &mut Vec<(&'static str, String)>) {
        let raw: Value = match serde_json::from_str(&c.message_json) {
            Ok(v) => v,
            Err(e) => {
                bad.push(("submit/control-json", format!("control.message_json is not JSON: {e}")));
                self.event(json!({"control_invalid": clip(&c.message_json, 400)}));
                return;
            }
        };
        if let Err(e) = serde_json::from_str::<agent::ExecClientControlMessage>(&c.message_json) {
            bad.push(("submit/control-schema", format!("control.message_json is not an agent.v1.ExecClientControlMessage: {e}")));
        }
        check_json_style(&raw, "", bad);
        if let Some(state) = &c.cwd_state {
            if !matches!(state.as_str(), "exists" | "missing" | "unset") {
                bad.push(("submit/cwd-state", format!("cwd_state {state:?}, want exists, missing or unset")));
            }
            self.cwd_state = Some(state.clone());
        }
        let mut event = json!({"control": raw});
        if let Some(state) = &c.cwd_state {
            event["cwd_state"] = json!(state);
        }
        self.event(event);
        if let Some(hb) = raw.get("heartbeat") {
            self.heartbeats += 1;
            self.note_exec_id(hb["id"].as_u64().unwrap_or(0), "heartbeat", bad);
        } else if let Some(close) = raw.get("streamClose").or_else(|| raw.get("stream_close")) {
            self.note_exec_id(close["id"].as_u64().unwrap_or(0), "streamClose", bad);
            self.finish(true, now_ms);
        } else if let Some(throw) = raw.get("throw") {
            self.note_exec_id(throw["id"].as_u64().unwrap_or(0), "throw", bad);
            self.error = Some(throw["error"].as_str().unwrap_or_default().to_owned());
            self.thrown = true;
            self.finish(false, now_ms);
        } else {
            bad.push(("submit/control-empty", "control message with none of streamClose, throw, heartbeat".to_owned()));
        }
    }
}

fn frame_name(frame: &RespFrame) -> &'static str {
    match frame {
        RespFrame::Client(_) => "client",
        RespFrame::Control(_) => "control",
        RespFrame::File(_) => "file",
        RespFrame::FileError(_) => "file_error",
        RespFrame::MessagesResult(_) => "messages_result",
        RespFrame::MessagesError(_) => "messages_error",
        RespFrame::MessagesConsentResult(_) => "messages_consent_result",
        RespFrame::MessagesAccepted(_) => "messages_accepted",
        RespFrame::LocalToolAccepted(_) => "local_tool_accepted",
        RespFrame::LocalToolResult(_) => "local_tool_result",
        RespFrame::LocalToolPermissionPending(_) => "local_tool_permission_pending",
        RespFrame::UrlTransfer(_) => "url_transfer",
        RespFrame::DesktopMcpResult(_) => "desktop_mcp_result",
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// proto3 JSON as the desktop writes it: lowerCamelCase names, 64-bit integers as strings.
fn check_json_style(value: &Value, key: &str, bad: &mut Vec<(&'static str, String)>) {
    const INT64_FIELDS: [&str; 5] = ["fileSize", "sizeBytes", "lineCount", "timestampMs", "durationMs"];
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                // Map fields have free-form keys.
                if key == "fullSubtreeExtensionCounts" {
                    continue;
                }
                if k.contains('_') {
                    bad.push(("submit/json-field-name", format!("JSON field {k:?} is snake_case; proto3 JSON uses lowerCamelCase")));
                }
                if INT64_FIELDS.contains(&k.as_str()) && v.is_number() {
                    bad.push(("submit/json-int64", format!("JSON field {k:?} is a number; proto3 JSON writes 64-bit integers as decimal strings")));
                }
                check_json_style(v, k, bad);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| check_json_style(v, key, bad)),
        _ => {}
    }
}

#[derive(Default)]
pub struct ComputerState {
    pub machines: BTreeMap<String, Machine>,
    pub requests: BTreeMap<String, RequestRecord>,
    /// Request ids in the order they were queued.
    pub order: Vec<String>,
    next_queue: u64,
    next_request: u64,
    next_stream: u64,
    next_exec: u64,
}

impl ComputerState {
    /// Resolves a machine selector of the control API: a machine id, or `first` / `only` / `_`
    /// for the one registered machine.
    pub fn resolve(&self, selector: &str) -> Result<String, String> {
        if self.machines.contains_key(selector) {
            return Ok(selector.to_owned());
        }
        if matches!(selector, "first" | "only" | "_" | "") {
            let mut live = self.machines.values().filter(|m| !m.removed);
            return match (live.next(), live.next()) {
                (Some(m), None) => Ok(m.machine_id.clone()),
                (None, _) => Err("no computer has registered yet".into()),
                (Some(_), Some(_)) => {
                    // Prefer the one that is online.
                    let mut online = self.machines.values().filter(|m| !m.removed && m.online());
                    match (online.next(), online.next()) {
                        (Some(m), None) => Ok(m.machine_id.clone()),
                        _ => Err("several computers are registered; name one by machine id".into()),
                    }
                }
            };
        }
        Err(format!("no computer {selector:?}"))
    }
}

// -------------------------------------------------------------------------------------------
// The agent side: queueing requests
// -------------------------------------------------------------------------------------------

fn default_generate_seed() -> u64 {
    1
}

/// Deterministic test data for large uploads.
#[derive(Debug, Clone, Deserialize)]
pub struct Generate {
    pub size: usize,
    #[serde(default = "default_generate_seed")]
    pub seed: u64,
}

/// Pseudo-random bytes (xorshift64*), reproducible from the seed.
pub fn generate_bytes(size: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(size + 8);
    while out.len() < size {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(size);
    out
}

/// What to ask a computer to do.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestKind {
    /// exec `shellStreamArgs`.
    Shell {
        command: String,
        #[serde(default)]
        working_directory: String,
        /// Soft timeout in ms (0 = the computer's default of 30 s).
        #[serde(default)]
        timeout_ms: i32,
        #[serde(default)]
        hard_timeout_ms: Option<i32>,
        /// `cancel` or `background`.
        #[serde(default)]
        timeout_behavior: Option<String>,
        #[serde(default)]
        is_background: bool,
        #[serde(default)]
        skip_approval: bool,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        admin_command_denylist: Vec<String>,
        /// `insecure_none`, `workspace_readwrite` or `workspace_readonly`.
        #[serde(default)]
        sandbox: Option<String>,
        #[serde(default)]
        file_output_threshold_bytes: Option<u64>,
    },
    /// exec `backgroundShellSpawnArgs`.
    BackgroundShell {
        command: String,
        #[serde(default)]
        working_directory: String,
        #[serde(default)]
        description: Option<String>,
    },
    /// exec `readArgs`.
    Read {
        path: String,
        #[serde(default)]
        offset: Option<i32>,
        #[serde(default)]
        limit: Option<u32>,
        #[serde(default)]
        max_chars: Option<u32>,
    },
    /// exec `lsArgs`.
    Ls {
        path: String,
        #[serde(default)]
        ignore: Vec<String>,
        #[serde(default)]
        timeout_ms: Option<u32>,
    },
    /// exec with an arbitrary `ExecServerMessage` JSON (a string or an object), e.g. a case the
    /// daemon does not support: `{"writeArgs": {...}}`.
    Exec { server_message: Value },
    /// Whole-file upload. Exactly one of `text`, `data_b64`, `generate`.
    Upload {
        path: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        data_b64: Option<String>,
        #[serde(default)]
        generate: Option<Generate>,
    },
    Download { path: String },
    /// Cancels the request with this id.
    Cancel { target: String },
    RetireApproval {
        #[serde(default)]
        approval: String,
    },
    MessagesOp {
        #[serde(default)]
        op_json: String,
    },
    LocalTool {
        tool_id: String,
        #[serde(default)]
        input_json: String,
    },
    DiscoverAiTool {
        #[serde(default)]
        source: String,
    },
    PutFileToUrl { path: String, url: String },
    GetFileFromUrl {
        path: String,
        url: String,
        #[serde(default)]
        sha256: String,
        #[serde(default)]
        size_bytes: u64,
    },
    DesktopMcpOp {
        #[serde(default)]
        op_json: String,
    },
    /// A frame with a request id and no payload (unknown to the client).
    Empty,
}

/// A request to queue, with the authorisation flags the server would set.
#[derive(Debug, Clone, Deserialize)]
pub struct EnqueueSpec {
    /// Request id; generated if absent.
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(flatten)]
    pub kind: RequestKind,
    /// Default: true iff the machine's permission on the server is `always`.
    #[serde(default)]
    pub authorized_by_standing: Option<bool>,
    /// Default: false. `true` plays "the user approved this in the app".
    #[serde(default)]
    pub authorized_by_approval: Option<bool>,
    #[serde(default)]
    pub approval_id: Option<String>,
}

impl EnqueueSpec {
    pub fn new(kind: RequestKind) -> Self {
        Self { request_id: None, kind, authorized_by_standing: None, authorized_by_approval: None, approval_id: None }
    }

    pub fn shell(command: &str) -> Self {
        Self::new(RequestKind::Shell {
            command: command.to_owned(),
            working_directory: String::new(),
            timeout_ms: 0,
            hard_timeout_ms: None,
            timeout_behavior: None,
            is_background: false,
            skip_approval: false,
            description: None,
            admin_command_denylist: Vec::new(),
            sandbox: None,
            file_output_threshold_bytes: None,
        })
    }

    pub fn read(path: &str) -> Self {
        Self::new(RequestKind::Read { path: path.to_owned(), offset: None, limit: None, max_chars: None })
    }

    pub fn ls(path: &str) -> Self {
        Self::new(RequestKind::Ls { path: path.to_owned(), ignore: Vec::new(), timeout_ms: None })
    }

    pub fn upload(path: &str, data: &[u8]) -> Self {
        Self::new(RequestKind::Upload { path: path.to_owned(), text: None, data_b64: Some(grokpb::b64::encode(data)), generate: None })
    }

    pub fn download(path: &str) -> Self {
        Self::new(RequestKind::Download { path: path.to_owned() })
    }

    pub fn cancel(target: &str) -> Self {
        Self::new(RequestKind::Cancel { target: target.to_owned() })
    }

    pub fn with_id(mut self, id: &str) -> Self {
        self.request_id = Some(id.to_owned());
        self
    }

    pub fn authorized(mut self, standing: bool, approval: bool) -> Self {
        self.authorized_by_standing = Some(standing);
        self.authorized_by_approval = Some(approval);
        self
    }
}

struct Auth {
    standing: bool,
    approval: bool,
    approval_id: Option<String>,
}

fn sandbox_policy(name: &str) -> Value {
    let ty = match name {
        "workspace_readwrite" => "TYPE_WORKSPACE_READWRITE",
        "workspace_readonly" => "TYPE_WORKSPACE_READONLY",
        _ => "TYPE_INSECURE_NONE",
    };
    json!({"type": ty})
}

/// A request frame, the name and family of its kind, and for uploads the data sent.
type BuiltFrame = (ReqFrame, &'static str, Family, Option<Vec<u8>>);

fn build_frame(kind: &RequestKind, auth: &Auth, exec_seq: u64) -> Result<BuiltFrame, String> {
    let exec = |case: &str, args: Value| {
        let message = json!({"id": exec_seq, "execId": uuid::Uuid::new_v4().to_string(), case: args});
        ReqFrame::Exec(pb::GrokBotUserComputerExec {
            server_message_json: message.to_string(),
            approval_id: auth.approval_id.clone(),
            authorized_by_standing: auth.standing,
            authorized_by_approval: auth.approval,
        })
    };
    Ok(match kind {
        RequestKind::Shell {
            command,
            working_directory,
            timeout_ms,
            hard_timeout_ms,
            timeout_behavior,
            is_background,
            skip_approval,
            description,
            admin_command_denylist,
            sandbox,
            file_output_threshold_bytes,
        } => {
            let mut args = json!({"command": command});
            if !working_directory.is_empty() {
                args["workingDirectory"] = json!(working_directory);
            }
            if *timeout_ms != 0 {
                args["timeout"] = json!(timeout_ms);
            }
            if let Some(ms) = hard_timeout_ms {
                args["hardTimeout"] = json!(ms);
            }
            match timeout_behavior.as_deref() {
                Some("cancel") => args["timeoutBehavior"] = json!("TIMEOUT_BEHAVIOR_CANCEL"),
                Some("background") => args["timeoutBehavior"] = json!("TIMEOUT_BEHAVIOR_BACKGROUND"),
                Some(other) => return Err(format!("timeout_behavior {other:?}, want cancel or background")),
                None => {}
            }
            if *is_background {
                args["isBackground"] = json!(true);
            }
            if *skip_approval {
                args["skipApproval"] = json!(true);
            }
            if let Some(d) = description {
                args["description"] = json!(d);
            }
            if !admin_command_denylist.is_empty() {
                args["adminCommandDenylist"] = json!(admin_command_denylist);
            }
            if let Some(s) = sandbox {
                args["requestedSandboxPolicy"] = sandbox_policy(s);
            }
            if let Some(n) = file_output_threshold_bytes {
                args["fileOutputThresholdBytes"] = json!(n.to_string());
            }
            (exec("shellStreamArgs", args), "exec/shell", Family::Exec, None)
        }
        RequestKind::BackgroundShell { command, working_directory, description } => {
            let mut args = json!({"command": command});
            if !working_directory.is_empty() {
                args["workingDirectory"] = json!(working_directory);
            }
            if let Some(d) = description {
                args["description"] = json!(d);
            }
            (exec("backgroundShellSpawnArgs", args), "exec/background", Family::Exec, None)
        }
        RequestKind::Read { path, offset, limit, max_chars } => {
            let mut args = json!({"path": path, "toolCallId": format!("call_{}", random_token(12))});
            if let Some(v) = offset {
                args["offset"] = json!(v);
            }
            if let Some(v) = limit {
                args["limit"] = json!(v);
            }
            if let Some(v) = max_chars {
                args["maxChars"] = json!(v);
            }
            (exec("readArgs", args), "exec/read", Family::Exec, None)
        }
        RequestKind::Ls { path, ignore, timeout_ms } => {
            let mut args = json!({"path": path});
            if !ignore.is_empty() {
                args["ignore"] = json!(ignore);
            }
            if let Some(v) = timeout_ms {
                args["timeoutMs"] = json!(v);
            }
            (exec("lsArgs", args), "exec/ls", Family::Exec, None)
        }
        RequestKind::Exec { server_message } => {
            let text = match server_message {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let known = ["shellStreamArgs", "backgroundShellSpawnArgs", "readArgs", "lsArgs"];
            let kind = match known.iter().position(|k| text.contains(k)) {
                Some(0) => "exec/shell",
                Some(1) => "exec/background",
                Some(2) => "exec/read",
                Some(3) => "exec/ls",
                _ => "exec/other",
            };
            let frame = ReqFrame::Exec(pb::GrokBotUserComputerExec {
                server_message_json: text,
                approval_id: auth.approval_id.clone(),
                authorized_by_standing: auth.standing,
                authorized_by_approval: auth.approval,
            });
            (frame, kind, Family::Exec, None)
        }
        RequestKind::Upload { path, text, data_b64, generate } => {
            let data = match (text, data_b64, generate) {
                (Some(t), None, None) => t.clone().into_bytes(),
                (None, Some(b), None) => grokpb::b64::decode(b).ok_or("data_b64 is not base64")?,
                (None, None, Some(g)) => generate_bytes(g.size, g.seed),
                (None, None, None) => Vec::new(),
                _ => return Err("upload takes exactly one of text, data_b64, generate".into()),
            };
            let frame = ReqFrame::Upload(pb::GrokBotUserComputerUpload {
                path: path.clone(),
                approval_id: auth.approval_id.clone(),
                data: data.clone(),
                authorized_by_standing: auth.standing,
                authorized_by_approval: auth.approval,
            });
            (frame, "upload", Family::File, Some(data))
        }
        RequestKind::Download { path } => (
            ReqFrame::Download(pb::GrokBotUserComputerDownload {
                path: path.clone(),
                approval_id: auth.approval_id.clone(),
                authorized_by_standing: auth.standing,
                authorized_by_approval: auth.approval,
            }),
            "download",
            Family::File,
            None,
        ),
        RequestKind::Cancel { .. } => (ReqFrame::Cancel(pb::GrokBotUserComputerCancel {}), "cancel", Family::Other, None),
        RequestKind::RetireApproval { approval } => (
            ReqFrame::RetireApproval(pb::GrokBotUserComputerRetireApproval { approval_id: approval.clone() }),
            "retire_approval",
            Family::Other,
            None,
        ),
        RequestKind::MessagesOp { op_json } => (
            ReqFrame::MessagesOp(pb::GrokBotUserComputerMessagesOp {
                op_json: if op_json.is_empty() { r#"{"op":"list_chats"}"#.into() } else { op_json.clone() },
                approval_id: auth.approval_id.clone(),
                send_key: None,
                draft_card: None,
                authorized_by_approval: auth.approval,
            }),
            "messages_op",
            Family::Messages,
            None,
        ),
        RequestKind::LocalTool { tool_id, input_json } => (
            ReqFrame::LocalTool(pb::GrokBotUserComputerLocalToolCall {
                tool_id: tool_id.clone(),
                input_json: if input_json.is_empty() { "{}".into() } else { input_json.clone() },
                approval_id: auth.approval_id.clone(),
                conversation_id: uuid::Uuid::new_v4().to_string(),
                image_uploads: Vec::new(),
            }),
            "local_tool",
            Family::LocalTool,
            None,
        ),
        RequestKind::DiscoverAiTool { source } => (
            ReqFrame::DiscoverAiTool(pb::GrokBotUserComputerDiscoverAiTool {
                source: if source.is_empty() { "claude_code".into() } else { source.clone() },
                approval_id: auth.approval_id.clone(),
                authorized_by_standing: auth.standing,
                authorized_by_approval: auth.approval,
            }),
            "discover_ai_tool",
            Family::File,
            None,
        ),
        RequestKind::PutFileToUrl { path, url } => (
            ReqFrame::PutFileToUrl(pb::GrokBotUserComputerPutFileToUrl {
                path: path.clone(),
                url: url.clone(),
                headers: BTreeMap::new(),
                approval_id: auth.approval_id.clone(),
                authorized_by_standing: auth.standing,
                authorized_by_approval: auth.approval,
            }),
            "put_file_to_url",
            Family::Other,
            None,
        ),
        RequestKind::GetFileFromUrl { path, url, sha256, size_bytes } => (
            ReqFrame::GetFileFromUrl(pb::GrokBotUserComputerGetFileFromUrl {
                path: path.clone(),
                url: url.clone(),
                sha256: sha256.clone(),
                size_bytes: *size_bytes,
                approval_id: auth.approval_id.clone(),
                authorized_by_standing: auth.standing,
                authorized_by_approval: auth.approval,
            }),
            "get_file_from_url",
            Family::Other,
            None,
        ),
        RequestKind::DesktopMcpOp { op_json } => (
            ReqFrame::DesktopMcpOp(pb::GrokBotUserComputerDesktopMcpOp {
                // The smallest operation the desktop parses as valid.
                op_json: if op_json.is_empty() { r#"{"kind":"load_and_list","servers":{},"serverIdentifiers":[]}"#.into() } else { op_json.clone() },
                approval_id: auth.approval_id.clone(),
                authorized_by_standing: auth.standing,
                authorized_by_approval: auth.approval,
            }),
            "desktop_mcp_op",
            Family::DesktopMcp,
            None,
        ),
        RequestKind::Empty => return Err("internal: empty frame has no oneof".into()),
    })
}

/// Queues a request for a computer and wakes its Watch streams. Returns the request id.
pub fn enqueue(inner: &Inner, machine: &str, spec: EnqueueSpec) -> Result<String, String> {
    let now = inner.now_ms();
    let mut st = inner.st();
    let machine_id = st.computer.resolve(machine)?;
    let cs = &mut st.computer;
    let permission = cs.machines[&machine_id].permission.clone();
    let auth = Auth {
        standing: spec.authorized_by_standing.unwrap_or(permission.as_deref() == Some("always")),
        approval: spec.authorized_by_approval.unwrap_or(false),
        approval_id: spec.approval_id.clone().or_else(|| spec.authorized_by_approval.filter(|a| *a).map(|_| format!("approval-{}", random_token(10)))),
    };

    let (request_id, frame, record) = match &spec.kind {
        RequestKind::Cancel { target } => {
            if let Some(r) = cs.requests.get_mut(target) {
                r.cancel_requested = true;
            }
            (target.clone(), Some(ReqFrame::Cancel(pb::GrokBotUserComputerCancel {})), None)
        }
        RequestKind::Empty => {
            cs.next_request += 1;
            let id = spec.request_id.clone().unwrap_or_else(|| format!("req-{}", cs.next_request));
            let record = RequestRecord::new(&id, &machine_id, "empty", Family::Other, now);
            (id, None, Some(record))
        }
        kind => {
            cs.next_exec += 1;
            cs.next_request += 1;
            let (frame, name, family, upload) = build_frame(kind, &auth, cs.next_exec)?;
            let id = spec.request_id.clone().unwrap_or_else(|| format!("req-{}", cs.next_request));
            let mut record = RequestRecord::new(&id, &machine_id, name, family, now);
            if let Some(data) = upload {
                record.upload_bytes = Some(data.len() as u64);
                record.upload_sha256 = Some(hex(&Sha256::digest(&data)));
            }
            // A retired approval gets no answer at all.
            let record = (name != "retire_approval").then_some(record);
            (id, Some(frame), record)
        }
    };
    if let Some(record) = record {
        if cs.requests.contains_key(&request_id) {
            return Err(format!("request id {request_id:?} is already in use"));
        }
        cs.order.push(request_id.clone());
        cs.requests.insert(request_id.clone(), record);
    }
    cs.next_queue += 1;
    let item = QueueItem {
        // The backend gives every queued frame an id of its own: a cancel has the request id
        // of what it cancels.
        id: format!("q{}-{}", cs.next_queue, request_id),
        frame: pb::GrokBotUserComputerRequestFrame { request_id: request_id.clone(), frame },
        enqueued_at_ms: now,
    };
    let m = cs.machines.get_mut(&machine_id).expect("resolved machine");
    m.queue.push_back(item);
    m.notify();
    drop(st);
    inner.bump();
    Ok(request_id)
}

// -------------------------------------------------------------------------------------------
// RPC handlers
// -------------------------------------------------------------------------------------------

fn rejected() -> RpcError {
    RpcError::new(Code::Unauthenticated, "computer credential rejected")
}

/// Finds the machine a credential-authenticated call is for.
fn authorize<'a>(st: &'a mut State, machine_id: &str, credential: &str, now_ms: i64) -> RpcResult<&'a mut Machine> {
    let machine = st.computer.machines.get_mut(machine_id).ok_or_else(rejected)?;
    if machine.removed || credential.is_empty() {
        return Err(rejected());
    }
    if !machine.credentials.iter().any(|c| c.value == credential && !c.revoked && c.expires_at_ms > now_ms) {
        return Err(rejected());
    }
    machine.last_seen_ms = now_ms;
    Ok(machine)
}

pub fn issue_credential(
    ctx: &Ctx,
    req: pb::IssueGrokBotUserComputerCredentialRequest,
) -> RpcResult<pb::IssueGrokBotUserComputerCredentialResponse> {
    let call = check_profile_b(ctx)?;
    if uuid::Uuid::parse_str(&req.machine_id).is_err() {
        ctx.violation("issue/machine-id", format!("machine_id {:?} is not a UUID", req.machine_id));
        return Err(RpcError::new(Code::InvalidArgument, "machine_id is required"));
    }
    if call.machine_id.as_deref().is_some_and(|m| m != req.machine_id) {
        ctx.violation("issue/machine-id-mismatch", "machine_id differs from the machine id in x-cursor-checksum");
    }
    let cfg = ctx.inner.cfg();
    let now = ctx.inner.now_ms();
    let mut st = ctx.inner.st();
    let known = st.computer.machines.get(&req.machine_id).map(|m| (m.registered, m.removed));
    match known {
        Some((_, true)) => {
            return Err(ConnectError::new(Code::FailedPrecondition, "this computer was removed from the account")
                .with_detail(type_names::COMPUTER_REMOVED, &pb::GrokBotUserComputerRemovedDetail {})
                .into());
        }
        Some((true, false)) => {}
        _ if cfg.require_registration => {
            // ASSUMPTION: production's answer for a machine that never registered is unknown
            // ("the server may then refuse the computer").
            return Err(RpcError::new(Code::FailedPrecondition, "this computer is not registered"));
        }
        _ => {}
    }
    let machine = st.computer.machines.entry(req.machine_id.clone()).or_insert_with(|| Machine::new(&req.machine_id));
    if machine.owner.is_empty() {
        machine.owner = call.user.auth_id;
    }
    let credential = random_token(48);
    let expires_at_ms = now + (cfg.credential_ttl_secs * 1000.0) as i64;
    machine.credentials.push(Credential { value: credential.clone(), issued_at_ms: now, expires_at_ms, revoked: false, proven: false });
    Ok(pb::IssueGrokBotUserComputerCredentialResponse { credential, expires_at_ms, server_authoritative: cfg.server_authoritative })
}

fn check_hello(ctx: &Ctx, req: &pb::WatchGrokBotUserComputerRequestsRequest) {
    let Some(hello) = &req.hello else {
        ctx.violation("watch/hello", "the Watch request has no hello");
        return;
    };
    let cfg = ctx.inner.cfg();
    let chars = hello.label.chars().count();
    if hello.label.trim() != hello.label || chars == 0 || chars > 100 {
        ctx.violation("watch/hello-label", format!("label {:?} must be trimmed, non-empty and at most 100 code points", hello.label));
    }
    if !hello.local_root.starts_with('/') {
        ctx.violation("watch/hello-local-root", format!("local_root {:?} must be an absolute path", hello.local_root));
    }
    let want_terminals = format!("{}/terminals", hello.local_root.trim_end_matches('/'));
    if hello.terminals_folder != want_terminals {
        ctx.violation("watch/hello-terminals-folder", format!("terminals_folder {:?}, want {want_terminals:?}", hello.terminals_folder));
    }
    if hello.server_authoritative != cfg.server_authoritative {
        ctx.violation(
            "watch/hello-server-authoritative",
            format!("hello.server_authoritative is {}, the credential says {}", hello.server_authoritative, cfg.server_authoritative),
        );
    }
    let standing_ok = if hello.server_authoritative { hello.standing.is_empty() } else { matches!(hello.standing.as_str(), "ask" | "always" | "never") };
    if !standing_ok {
        ctx.violation(
            "watch/hello-standing",
            format!("standing {:?}: must be \"\" under a server-authoritative credential, else ask, always or never", hello.standing),
        );
    }
    if hello.variant != "sand" {
        ctx.violation("watch/hello-variant", format!("variant {:?}, want \"sand\"", hello.variant));
    }
    if hello.capabilities.is_none() {
        ctx.violation("watch/hello-capabilities", "hello without capabilities (the known-good hello sets messages_op_generation: 4)");
    }
    if uuid::Uuid::parse_str(&req.presence_token).is_err() {
        ctx.violation("watch/presence-token", format!("presence_token {:?} is not a UUID", req.presence_token));
    }
}

/// `WatchGrokBotUserComputerRequests`: `connected`, then `notify` per queued request and
/// periodic `heartbeat`s, until the client goes away or the server ends the stream.
pub fn watch(ctx: &Ctx, body: &Bytes) -> Response<Body> {
    let req = match decode_stream_request::<pb::WatchGrokBotUserComputerRequestsRequest>(ctx, body) {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    if let Err(e) = check_profile_a(ctx) {
        return stream_error_response(ctx, e);
    }
    let now = ctx.inner.now_ms();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let stream_id = {
        let mut st = ctx.inner.st();
        st.computer.next_stream += 1;
        let stream_id = st.computer.next_stream;
        let machine = match authorize(&mut st, &req.machine_id, &req.credential, now) {
            Ok(m) => m,
            Err(e) => {
                drop(st);
                return stream_error_response(ctx, e);
            }
        };
        machine.watches += 1;
        machine.hello = req.hello.clone();
        machine.streams.push(StreamHandle {
            id: stream_id,
            presence_token: req.presence_token.clone(),
            credential: req.credential.clone(),
            connected: false,
            opened_ms: now,
            tx: cmd_tx,
        });
        stream_id
    };
    check_hello(ctx, &req);
    ctx.inner.bump();

    let (resp, tx) = stream_response(ctx);
    let inner = ctx.inner.clone();
    let machine_id = req.machine_id.clone();
    tokio::spawn(watch_task(inner, machine_id, stream_id, tx, cmd_rx));
    resp
}

fn watch_event(event: WatchEvent) -> pb::WatchGrokBotUserComputerRequestsEvent {
    pb::WatchGrokBotUserComputerRequestsEvent { event: Some(event) }
}

async fn watch_task(
    inner: Arc<Inner>,
    machine_id: String,
    stream_id: u64,
    tx: crate::http::StreamTx,
    mut cmd_rx: mpsc::UnboundedReceiver<WatchCmd>,
) {
    let opened = tokio::time::Instant::now();
    let mut version = inner.version.subscribe();
    let mut connected = false;
    let mut last_beat = tokio::time::Instant::now();
    let reason;
    loop {
        let cfg = inner.cfg();
        // What the stream's own credential and machine look like now.
        let (alive, pending) = {
            let now = inner.now_ms();
            let st = inner.st();
            match st.computer.machines.get(&machine_id) {
                Some(m) => {
                    let cred_ok = m.streams.iter().find(|s| s.id == stream_id).is_some_and(|s| {
                        m.credentials.iter().any(|c| c.value == s.credential && !c.revoked && c.expires_at_ms > now)
                    });
                    (cred_ok && !m.removed, m.pending())
                }
                None => (false, 0),
            }
        };
        if !alive {
            // Removed from the registry means a control operation already decided how the
            // stream ends and sent the command; otherwise the credential ran out.
            match cmd_rx.try_recv() {
                Ok(WatchCmd::End(how)) => {
                    reason = end_stream(tx, how).await;
                    break;
                }
                _ => {
                    reason = end_stream(tx, WatchEnd::Unauthenticated).await;
                    break;
                }
            }
        }
        if !connected && !cfg.hold_connected {
            if !tx.send(&watch_event(WatchEvent::Connected(pb::WatchGrokBotUserComputerConnected { pending_request_count: pending }))).await {
                reason = "client closed the stream";
                break;
            }
            connected = true;
            last_beat = tokio::time::Instant::now();
            let mut st = inner.st();
            if let Some(m) = st.computer.machines.get_mut(&machine_id) {
                let mut cred = None;
                if let Some(s) = m.streams.iter_mut().find(|s| s.id == stream_id) {
                    s.connected = true;
                    cred = Some(s.credential.clone());
                }
                if let Some(c) = m.credentials.iter_mut().find(|c| Some(&c.value) == cred.as_ref()) {
                    c.proven = true;
                }
            }
            drop(st);
            inner.bump();
        }
        if let Some(ms) = cfg.watch_lifetime_ms {
            if opened.elapsed() >= Duration::from_millis(ms) {
                reason = end_stream(tx, WatchEnd::Clean).await;
                break;
            }
        }
        let beat_due = if connected && cfg.heartbeat_interval_ms > 0 {
            last_beat + Duration::from_millis(cfg.heartbeat_interval_ms)
        } else {
            tokio::time::Instant::now() + Duration::from_secs(3600)
        };
        let lifetime_due = match cfg.watch_lifetime_ms {
            Some(ms) => opened + Duration::from_millis(ms),
            None => tokio::time::Instant::now() + Duration::from_secs(3600),
        };
        tokio::select! {
            () = tx.closed() => {
                reason = "client closed the stream";
                break;
            }
            cmd = cmd_rx.recv() => match cmd {
                Some(WatchCmd::Notify) => {
                    if connected && !tx.send(&watch_event(WatchEvent::Notify(pb::WatchGrokBotUserComputerNotify {}))).await {
                        reason = "client closed the stream";
                        break;
                    }
                }
                Some(WatchCmd::End(how)) => {
                    reason = end_stream(tx, how).await;
                    break;
                }
                None => {
                    reason = end_stream(tx, WatchEnd::Unavailable).await;
                    break;
                }
            },
            () = tokio::time::sleep_until(beat_due) => {
                last_beat = tokio::time::Instant::now();
                let event = WatchEvent::Heartbeat(pb::WatchGrokBotUserComputerHeartbeat { pending_request_count: pending });
                if !tx.send(&watch_event(event)).await {
                    reason = "client closed the stream";
                    break;
                }
            }
            () = tokio::time::sleep_until(lifetime_due) => {}
            // Config or state changed (hold_connected released, credential revoked, ...).
            _ = version.changed() => {}
        }
    }
    let mut st = inner.st();
    if let Some(m) = st.computer.machines.get_mut(&machine_id) {
        m.streams.retain(|s| s.id != stream_id);
    }
    drop(st);
    if inner.verbose {
        eprintln!("fakegrok: watch stream {stream_id} of {machine_id} ended: {reason}");
    }
    inner.bump();
}

async fn end_stream(tx: crate::http::StreamTx, how: WatchEnd) -> &'static str {
    match how {
        WatchEnd::Unavailable => {
            tx.end(EndStream::error(ConnectError::new(Code::Unavailable, "the backend is restarting"))).await;
            "ended with unavailable"
        }
        WatchEnd::Clean => {
            tx.end(EndStream::ok()).await;
            "ended cleanly (stream lifetime)"
        }
        WatchEnd::Unauthenticated => {
            tx.end(EndStream::error(ConnectError::new(Code::Unauthenticated, "computer credential rejected"))).await;
            "ended with unauthenticated"
        }
        WatchEnd::Abort => {
            tx.abort().await;
            "connection cut without end-of-stream"
        }
    }
}

/// `PollGrokBotUserComputerRequests`: acknowledges the previous poll's queue ids and hands
/// out queued frames, oldest first, up to `limit` (0 = no limit).
pub fn poll(ctx: &Ctx, req: pb::PollGrokBotUserComputerRequestsRequest) -> RpcResult<pb::PollGrokBotUserComputerRequestsResponse> {
    check_profile_a(ctx)?;
    let cfg = ctx.inner.cfg();
    let now = ctx.inner.now_ms();
    let mut violations: Vec<(&str, String)> = Vec::new();
    let mut st = ctx.inner.st();
    let machine = authorize(&mut st, &req.machine_id, &req.credential, now)?;
    machine.polls += 1;

    for ack in &req.ack_ids {
        match machine.unacked.iter().position(|d| &d.item.id == ack) {
            Some(i) => {
                machine.unacked.remove(i);
                machine.acked += 1;
            }
            None => violations.push((
                "poll/unknown-ack",
                format!("ack id {ack:?} is not an unacknowledged queue id (acks are QueuedRequest.id of the previous poll, not request ids, and are sent once)"),
            )),
        }
    }

    let limit = if req.limit == 0 { usize::MAX } else { req.limit as usize };
    let mut out = Vec::new();
    let mut delivered_requests = Vec::new();
    // Unacknowledged items first: they are handed out again with the same queue id.
    for d in &mut machine.unacked {
        if out.len() >= limit {
            break;
        }
        if now - d.delivered_at_ms >= cfg.redelivery_delay_ms as i64 {
            d.delivered_at_ms = now;
            d.deliveries += 1;
            machine.redeliveries += 1;
            violations.push((
                "poll/redelivered",
                format!("queue item {:?} was not acknowledged by this poll and is delivered again (delivery {})", d.item.id, d.deliveries),
            ));
            out.push(d.item.clone());
        }
    }
    while out.len() < limit {
        let Some(item) = machine.queue.pop_front() else { break };
        delivered_requests.push((item.frame.request_id.clone(), matches!(item.frame.frame, Some(ReqFrame::Cancel(_)))));
        out.push(item.clone());
        machine.unacked.push(Delivered { item, delivered_at_ms: now, deliveries: 1 });
    }
    for (request_id, is_cancel) in delivered_requests {
        if is_cancel {
            continue;
        }
        if let Some(r) = st.computer.requests.get_mut(&request_id) {
            if r.state == "queued" {
                r.state = "delivered".into();
                r.delivered_at_ms = Some(now);
            }
        }
    }
    drop(st);
    for (rule, detail) in violations {
        ctx.violation(rule, detail);
    }
    ctx.note(format!("acks={} handed out={}", req.ack_ids.len(), out.len()));
    Ok(pb::PollGrokBotUserComputerRequestsResponse {
        requests: out
            .into_iter()
            .map(|item| pb::GrokBotUserComputerQueuedRequest { id: item.id, frame: Some(item.frame), enqueued_at_ms: item.enqueued_at_ms })
            .collect(),
    })
}

/// `SubmitGrokBotUserComputerResponses`: records answer frames.
pub fn submit(
    ctx: &Ctx,
    req: pb::SubmitGrokBotUserComputerResponsesRequest,
) -> RpcResult<pb::SubmitGrokBotUserComputerResponsesResponse> {
    check_profile_a(ctx)?;
    let cfg = ctx.inner.cfg();
    let now = ctx.inner.now_ms();
    let mut violations: Vec<(&str, String)> = Vec::new();
    let mut st = ctx.inner.st();
    let machine = authorize(&mut st, &req.machine_id, &req.credential, now)?;
    machine.submits += 1;

    if req.frames.is_empty() {
        violations.push(("submit/empty", "Submit without frames".to_owned()));
    }
    if req.frames.len() > 256 {
        violations.push(("submit/batch-frames", format!("{} frames in one Submit; the limit is 256", req.frames.len())));
    }
    let file_bytes: usize = req.frames.iter().map(|f| match &f.frame { Some(RespFrame::File(f)) => f.data.len(), _ => 0 }).sum();
    if file_bytes > 1024 * 1024 {
        violations.push(("submit/batch-file-bytes", format!("{file_bytes} bytes of file data in one Submit; the limit is 1 MiB")));
    }
    let only_keepalives = req.frames.iter().all(|f| matches!(f.frame, Some(RespFrame::MessagesAccepted(_))));

    let accept = cfg.submit_accept_limit.map_or(req.frames.len(), |n| (n as usize).min(req.frames.len()));
    for frame in req.frames.iter().take(accept) {
        let Some(body) = &frame.frame else {
            violations.push(("submit/empty-frame", format!("response frame for {:?} with no payload", frame.request_id)));
            continue;
        };
        match st.computer.requests.get_mut(&frame.request_id) {
            Some(record) => {
                if record.machine_id != req.machine_id {
                    violations.push(("submit/foreign-request", format!("request {:?} belongs to another computer", frame.request_id)));
                }
                violations.extend(record.apply(body, now));
            }
            None => violations.push((
                "submit/unknown-request",
                format!("{} frame for request id {:?}, which the server never sent", frame_name(body), frame.request_id),
            )),
        }
    }
    drop(st);
    for (rule, detail) in violations {
        ctx.violation(rule, detail);
    }
    ctx.note(format!("frames={} accepted={}{}", req.frames.len(), accept, if only_keepalives { " (keep-alive)" } else { "" }));
    ctx.inner.bump();
    Ok(pb::SubmitGrokBotUserComputerResponsesResponse { accepted_count: accept as u32 })
}

/// `WithdrawGrokBotUserComputerPresence`: the computer shows offline at once.
pub fn withdraw(
    ctx: &Ctx,
    req: pb::WithdrawGrokBotUserComputerPresenceRequest,
) -> RpcResult<pb::WithdrawGrokBotUserComputerPresenceResponse> {
    check_profile_a(ctx)?;
    let now = ctx.inner.now_ms();
    let mut st = ctx.inner.st();
    let machine = authorize(&mut st, &req.machine_id, &req.credential, now)?;
    machine.withdrawn += 1;
    let mut withdrawn = false;
    let mut kept = Vec::new();
    for s in machine.streams.drain(..) {
        if s.presence_token == req.presence_token {
            withdrawn = true;
            let _ = s.tx.send(WatchCmd::End(WatchEnd::Clean));
        } else {
            kept.push(s);
        }
    }
    machine.streams = kept;
    drop(st);
    ctx.inner.bump();
    // A withdrawal for a presence that is already gone is still fine.
    let _ = withdrawn;
    Ok(pb::WithdrawGrokBotUserComputerPresenceResponse { withdrawn: true })
}

// -------------------------------------------------------------------------------------------
// Control operations
// -------------------------------------------------------------------------------------------

/// Ends Watch streams of one machine (or of all, for `None`).
pub fn drop_watch(inner: &Inner, machine: Option<&str>, how: WatchEnd) -> usize {
    let mut st = inner.st();
    let mut n = 0;
    for m in st.computer.machines.values_mut() {
        if machine.is_none_or(|id| id == m.machine_id) {
            n += m.end_streams(how);
        }
    }
    drop(st);
    inner.bump();
    n
}

/// Revokes every credential of a machine; its streams end with `unauthenticated` and the
/// next Poll/Submit are refused until a new credential is issued.
pub fn revoke_credentials(inner: &Inner, machine: &str) -> Result<usize, String> {
    let mut st = inner.st();
    let id = st.computer.resolve(machine)?;
    let m = st.computer.machines.get_mut(&id).expect("resolved machine");
    let mut n = 0;
    for c in &mut m.credentials {
        if !c.revoked {
            c.revoked = true;
            n += 1;
        }
    }
    m.end_streams(WatchEnd::Unauthenticated);
    drop(st);
    inner.bump();
    Ok(n)
}

/// Plays "the user removed this computer from the account".
pub fn remove_machine(inner: &Inner, machine: &str) -> Result<(), String> {
    let mut st = inner.st();
    let id = st.computer.resolve(machine)?;
    let m = st.computer.machines.get_mut(&id).expect("resolved machine");
    m.removed = true;
    m.registered = false;
    for c in &mut m.credentials {
        c.revoked = true;
    }
    m.end_streams(WatchEnd::Unauthenticated);
    drop(st);
    inner.bump();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: &str, family: Family) -> RequestRecord {
        let mut r = RequestRecord::new("r1", "m1", kind, family, 0);
        r.state = "delivered".into();
        r
    }

    fn client(json: &str) -> RespFrame {
        RespFrame::Client(pb::GrokBotUserComputerClientMessage { message_json: json.to_owned() })
    }

    fn control(json: &str, cwd: Option<&str>) -> RespFrame {
        RespFrame::Control(pb::GrokBotUserComputerControlMessage { message_json: json.to_owned(), cwd_state: cwd.map(str::to_owned) })
    }

    #[test]
    fn shell_stream_is_assembled() {
        let mut r = record("exec/shell", Family::Exec);
        let frames = [
            client(r#"{"id":1,"localExecutionTimeMs":2,"shellStream":{"start":{"sandboxPolicy":{"type":"TYPE_INSECURE_NONE"}}}}"#),
            client(r#"{"id":1,"localExecutionTimeMs":9,"shellStream":{"stdout":{"data":"hello\n"}}}"#),
            client(r#"{"id":1,"localExecutionTimeMs":11,"shellStream":{"stderr":{"data":"warn\n"}}}"#),
            control(r#"{"heartbeat":{"id":1}}"#, None),
            client(r#"{"id":1,"localExecutionTimeMs":12,"shellStream":{"exit":{"cwd":"/root","localExecutionTimeMs":10}}}"#),
            control(r#"{"streamClose":{"id":1}}"#, None),
        ];
        for f in &frames {
            let bad = r.apply(f, 5);
            assert!(bad.is_empty(), "{bad:?}");
        }
        assert!(r.is_done());
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        assert_eq!((r.stdout.as_str(), r.stderr.as_str()), ("hello\n", "warn\n"));
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.exec_id, Some(1));
        assert_eq!(r.heartbeats, 1);
        assert_eq!(r.events.len(), 6);
    }

    #[test]
    fn throw_then_stream_close_is_allowed() {
        let mut r = record("exec/other", Family::Exec);
        assert!(r.apply(&control(r#"{"throw":{"id":3,"error":"No handler found for server message of type writeArgs"}}"#, Some("unset")), 1).is_empty());
        assert!(r.is_done());
        assert_eq!(r.outcome.as_deref(), Some("error"));
        assert!(r.apply(&control(r#"{"streamClose":{"id":3}}"#, None), 2).is_empty());
        // Anything else after the close is a bug.
        let bad = r.apply(&client(r#"{"id":3,"shellStream":{"stdout":{"data":"x"}}}"#), 3);
        assert!(bad.iter().any(|(rule, _)| *rule == "submit/frame-after-close"), "{bad:?}");
    }

    #[test]
    fn refusal_throw_has_no_exec_id() {
        let mut r = record("exec/shell", Family::Exec);
        let bad = r.apply(&control(r#"{"throw":{"error":"That action was not approved"}}"#, None), 1);
        assert!(bad.is_empty(), "{bad:?}");
        assert_eq!(r.error.as_deref(), Some("That action was not approved"));
        assert_eq!(r.exec_id, None);
    }

    #[test]
    fn client_bugs_are_reported() {
        let rules = |frames: &[RespFrame], kind: &str, family: Family| -> Vec<&'static str> {
            let mut r = record(kind, family);
            frames.iter().flat_map(|f| r.apply(f, 1)).map(|(rule, _)| rule).collect()
        };
        // Not JSON.
        assert_eq!(rules(&[client("{")], "exec/shell", Family::Exec), ["submit/client-json"]);
        // Unknown field: the schema is strict.
        assert!(rules(&[client(r#"{"id":1,"shellStream":{"stdout":{"text":"x"}}}"#)], "exec/shell", Family::Exec)
            .contains(&"submit/client-schema"));
        // snake_case names and numeric int64.
        let r = rules(
            &[client(r#"{"id":1,"read_result":{"success":{"path":"/a","content":"x","total_lines":1,"file_size":3}}}"#)],
            "exec/read",
            Family::Exec,
        );
        assert!(r.contains(&"submit/json-field-name"), "{r:?}");
        let r = rules(&[client(r#"{"id":1,"readResult":{"success":{"path":"/a","content":"x","totalLines":1,"fileSize":3}}}"#)], "exec/read", Family::Exec);
        assert_eq!(r, ["submit/json-int64"]);
        let r = rules(&[client(r#"{"id":1,"readResult":{"success":{"path":"/a","content":"x","totalLines":1,"fileSize":"3"}}}"#)], "exec/read", Family::Exec);
        assert!(r.is_empty(), "{r:?}");
        // Changing exec id mid-request.
        let r = rules(
            &[client(r#"{"id":1,"shellStream":{"stdout":{"data":"a"}}}"#), client(r#"{"id":2,"shellStream":{"stdout":{"data":"b"}}}"#)],
            "exec/shell",
            Family::Exec,
        );
        assert_eq!(r, ["submit/exec-id"]);
        // A file frame answering an exec request; file chunks out of order.
        assert!(rules(&[RespFrame::File(pb::GrokBotUserComputerFile { data: vec![1], seq: 0, last: true })], "exec/shell", Family::Exec)
            .contains(&"submit/frame-kind-mismatch"));
        let r = rules(
            &[
                RespFrame::File(pb::GrokBotUserComputerFile { data: vec![1], seq: 0, last: false }),
                RespFrame::File(pb::GrokBotUserComputerFile { data: vec![2], seq: 2, last: true }),
            ],
            "download",
            Family::File,
        );
        assert_eq!(r, ["submit/file-seq"]);
        assert!(rules(&[control(r#"{"streamClose":{"id":1}}"#, Some("maybe"))], "exec/shell", Family::Exec).contains(&"submit/cwd-state"));
    }

    #[test]
    fn download_is_assembled_and_keepalives_do_not_close() {
        let mut r = record("download", Family::File);
        assert!(r.apply(&RespFrame::MessagesAccepted(pb::GrokBotUserComputerMessagesAccepted {}), 1).is_empty());
        assert_eq!((r.keepalives, r.state.as_str()), (1, "delivered"));
        for (seq, last) in [(0u32, false), (1, false), (2, true)] {
            let f = RespFrame::File(pb::GrokBotUserComputerFile { data: vec![seq as u8; 3], seq, last });
            assert!(r.apply(&f, 2).is_empty());
        }
        assert!(r.is_done());
        assert_eq!(r.file, [0, 0, 0, 1, 1, 1, 2, 2, 2]);
        assert_eq!(r.file_chunks, 3);
        assert_eq!(r.file_sha256.as_deref().map(str::len), Some(64));
    }

    #[test]
    fn generated_data_is_reproducible() {
        assert_eq!(generate_bytes(1000, 7), generate_bytes(1000, 7));
        assert_ne!(generate_bytes(1000, 7), generate_bytes(1000, 8));
        assert_eq!(generate_bytes(13, 1).len(), 13);
        assert!(generate_bytes(0, 1).is_empty());
    }

    #[test]
    fn enqueue_spec_json() {
        let spec: EnqueueSpec = serde_json::from_str(r#"{"kind":"shell","command":"ls -la","timeout_ms":5000}"#).unwrap();
        assert!(matches!(spec.kind, RequestKind::Shell { ref command, timeout_ms: 5000, .. } if command == "ls -la"));
        let spec: EnqueueSpec =
            serde_json::from_str(r#"{"kind":"upload","path":"a.bin","generate":{"size":10},"authorized_by_approval":true,"request_id":"up1"}"#).unwrap();
        assert_eq!(spec.request_id.as_deref(), Some("up1"));
        assert_eq!(spec.authorized_by_approval, Some(true));
        assert!(serde_json::from_str::<EnqueueSpec>(r#"{"kind":"teleport"}"#).is_err());

        let auth = Auth { standing: true, approval: false, approval_id: None };
        let (frame, kind, family, _) = build_frame(&EnqueueSpec::read("/tmp/x").kind, &auth, 9).unwrap();
        assert_eq!((kind, family), ("exec/read", Family::Exec));
        let ReqFrame::Exec(exec) = frame else { panic!("exec frame") };
        assert!(exec.authorized_by_standing && !exec.authorized_by_approval);
        // What we send must itself be valid proto3 JSON of ExecServerMessage.
        let parsed: agent::ExecServerMessage = serde_json::from_str(&exec.server_message_json).unwrap();
        assert_eq!(parsed.id, 9);
        assert!(matches!(parsed.message, Some(agent::exec_server_message::Message::ReadArgs(ref a)) if a.path == "/tmp/x"));
        let (frame, ..) = build_frame(&EnqueueSpec::shell("echo hi").kind, &auth, 1).unwrap();
        let ReqFrame::Exec(exec) = frame else { panic!("exec frame") };
        serde_json::from_str::<agent::ExecServerMessage>(&exec.server_message_json).unwrap();
    }
}
