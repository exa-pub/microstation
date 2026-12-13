//! The typed model of a transcript row and the reader of its JSON body (spec §4.4).
//!
//! **The row schema is the least certain part of the protocol** (it comes from the desktop's
//! validator and from rows the real desktop 1.9.0 was seen to render — see
//! `docs/decisions/grok-service.md` —, not from a production
//! capture). Everything that depends on it lives in this file: the list of member names in
//! [`slot_for`] and the mapping from the raw members to a [`Row`] in [`RowReader::finish`].
//!
//! Shapes the desktop was seen to render: `message` (user text), `send-message` with
//! `message.type` = `text` (markdown), `attachment` (`message.file_name`, `message.url`: a file
//! card) or `local-tool-permission` (`message.ask {requestId, status, action, target}`: a
//! permission card), `user-attachment` (`file_name`, `file_path`, `byteSize`: a file card) and
//! `notice` (`text`). `tool-call` rows exist (`name`, `summary`, `status`) but are **not
//! drawn**: the desktop shows work only as its live status line. Unknown kinds and members are tolerated; a row never fails to parse,
//! it only degrades to [`RowKind::Other`] with a placeholder text.
//!
//! Bodies are read incrementally: a row can be hundreds of kilobytes of markdown, of which a
//! small screen shows the first few hundred bytes, so text is kept only up to a caller-given
//! cap and the rest is dropped as it streams by.

use alloc::format;
use alloc::string::String;

use crate::json::{push_capped, JsonError, JsonHandler, JsonParser};

/// What a row is, as far as a small screen cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowKind {
    /// The user's message.
    User,
    /// The bot's reply. [`Row::detail`] holds the message type when it is not plain text
    /// (`widget`, `user-form`, ...), in which case [`Row::text`] is a placeholder.
    Bot,
    /// Tool activity; [`Row::text`] is a one-line summary, [`Row::detail`] its status.
    Tool,
    /// A notice from the system.
    Notice,
    Event,
    VoiceCall,
    Attachment,
    /// Anything else; [`Row::text`] is the best text found or `[<kind>]`.
    #[default]
    Other,
}

/// Where the body of a row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowBody {
    /// It was inline and has been read.
    #[default]
    Inline,
    /// The server left it out of this frame (too large): re-read the row with
    /// [`crate::chats::Chats::fetch_row`], or show `[long message]`.
    Omitted,
    /// Stored as a blob on another host; shown as `[long message]`.
    Blob,
}

/// One row of a chat transcript, reduced to what a tiny UI shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    /// Position in the chat; rows are ordered by it.
    pub seq: u64,
    /// Grows whenever any row of the chat changes: the watch cursor.
    pub updated_seq: u64,
    /// The entry id (or the body's `id`).
    pub id: String,
    pub kind: RowKind,
    /// The raw kind of the entry (`message`, `send-message`, `tool-call`, ...).
    pub entry_kind: String,
    /// User text, bot markdown, notice text or a summary, cut to the caller's cap.
    pub text: String,
    /// Message type, tool status or event type.
    pub detail: String,
    pub timestamp_ms: i64,
    /// Status of a tool call (`completed`, `failed`, ...) or of a permission card (`pending`,
    /// `allowed`, `always`, `expired`, ...); empty otherwise.
    pub status: String,
    /// Length of a voice call (`call.durationMs`, or `endedAtMs - startedAtMs`), 0 if unknown.
    pub duration_ms: u64,
    /// The reply is still being written.
    pub streaming: bool,
    /// [`Row::text`] was cut.
    pub truncated: bool,
    pub body: RowBody,
    /// `clientNonce` of a user message: the `message_id` of the send that produced it.
    pub client_nonce: String,
    /// The channel of the message (`voice:<call id>`, ...): a `message`'s own `channel`, a
    /// `send-message`'s `message.channel`; empty if it has none. (What the bot sends to the
    /// channel of a running call is meant to be said in that call.)
    pub channel: String,
}

impl Row {
    /// True for a reply row that exists only as an empty streaming placeholder (the desktop
    /// hides those).
    pub fn is_empty_placeholder(&self) -> bool {
        self.kind == RowKind::Bot && self.streaming && self.text.is_empty()
    }

    /// True for rows the desktop does not draw: empty streaming placeholders and `tool-call`
    /// rows (tool work shows only as the live status line, see
    /// [`crate::chats::Activity`]).
    pub fn is_hidden(&self) -> bool {
        self.is_empty_placeholder() || self.kind == RowKind::Tool
    }

    /// True for a file card: a `user-attachment` row or a reply of type `attachment`;
    /// [`Row::text`] is the file name.
    pub fn is_file(&self) -> bool {
        self.kind == RowKind::Attachment
            || (self.kind == RowKind::Bot && self.detail == "attachment")
    }

    /// True for a `message` row that a voice call left in the chat (channel `voice:<call id>`):
    /// a task the voice model passed to the bot, or the farewell sent after the hang-up. It has
    /// the user's role but was not typed by the user.
    pub fn is_from_call(&self) -> bool {
        self.detail == "voice" && matches!(self.kind, RowKind::User | RowKind::Bot)
    }

    /// True for a permission card (a reply of type `local-tool-permission`): [`Row::text`] is
    /// `"<action>: <target>"`, [`Row::status`] its state, [`Row::id`] the `entry_id` that
    /// `ResolveGrokBotLocalToolPermission` takes.
    pub fn is_permission_card(&self) -> bool {
        self.kind == RowKind::Bot && self.detail == "local-tool-permission"
    }
}

/// Limits for reading rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowLimits {
    /// Bytes of text kept per row.
    pub max_text: usize,
}

impl Default for RowLimits {
    fn default() -> Self {
        Self { max_text: 2048 }
    }
}

const SMALL: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parent {
    Top,
    Message,
    Event,
    Call,
    Tool,
    /// `message.ask` of a permission card.
    Ask,
    /// An object or array whose members are not looked at.
    Opaque,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    None,
    Kind,
    Id,
    Role,
    Content,
    Text,
    Name,
    Status,
    Nonce,
    Channel,
    MsgChannel,
    Timestamp,
    Streaming,
    MsgType,
    MsgContent,
    EventType,
    CallId,
    ToolName,
    MsgFile,
    MsgUrl,
    AskAction,
    AskTarget,
    AskStatus,
    AskRequest,
    CallDuration,
    CallStarted,
    CallEnded,
}

/// The one place that knows the member names of a row body.
fn slot_for(parent: Parent, key: &str) -> Slot {
    match (parent, key) {
        (Parent::Top, "kind") => Slot::Kind,
        (Parent::Top, "id") => Slot::Id,
        (Parent::Top, "role") => Slot::Role,
        (Parent::Top, "content") => Slot::Content,
        (Parent::Top, "text") => Slot::Text,
        (Parent::Top, "title" | "name" | "toolName" | "summary" | "fileName" | "file_name") => {
            Slot::Name
        }
        (Parent::Top, "status" | "state") => Slot::Status,
        (Parent::Top, "clientNonce") => Slot::Nonce,
        (Parent::Top, "channel") => Slot::Channel,
        (Parent::Top, "timestampMs") => Slot::Timestamp,
        (Parent::Top, "streaming" | "isStreaming") => Slot::Streaming,
        (Parent::Message, "type") => Slot::MsgType,
        (Parent::Message, "content" | "text") => Slot::MsgContent,
        (Parent::Message, "file_name" | "fileName" | "name") => Slot::MsgFile,
        (Parent::Message, "url" | "path" | "file_path") => Slot::MsgUrl,
        (Parent::Message, "channel") => Slot::MsgChannel,
        (Parent::Ask, "action") => Slot::AskAction,
        (Parent::Ask, "target") => Slot::AskTarget,
        (Parent::Ask, "status") => Slot::AskStatus,
        (Parent::Ask, "requestId") => Slot::AskRequest,
        (Parent::Event, "type") => Slot::EventType,
        (Parent::Call, "callId") => Slot::CallId,
        (Parent::Call, "durationMs") => Slot::CallDuration,
        (Parent::Call, "startedAtMs") => Slot::CallStarted,
        (Parent::Call, "endedAtMs") => Slot::CallEnded,
        (Parent::Tool, "name" | "title" | "toolName") => Slot::ToolName,
        (Parent::Tool, "status" | "state") => Slot::Status,
        _ => Slot::None,
    }
}

fn parent_for(key: &str) -> Parent {
    match key {
        "message" => Parent::Message,
        "event" => Parent::Event,
        "call" => Parent::Call,
        "tool" | "toolCall" | "tool_call" => Parent::Tool,
        _ => Parent::Opaque,
    }
}

/// Reads the JSON body of one row, fed in pieces.
pub struct RowReader {
    parser: JsonParser,
    state: Extract,
    failed: bool,
}

struct Extract {
    max_text: usize,
    depth: u8,
    parent: Parent,
    /// What the container at depth 2 is (a member of the top-level object).
    child: Parent,
    /// The parent the next object at depth 2 will have (named by the last top-level key).
    next_parent: Parent,
    /// What the container at depth 3 is, and what the next one will be (`message.ask`).
    grand: Parent,
    next_grand: Parent,
    slot: Slot,
    truncated: bool,
    kind: String,
    id: String,
    role: String,
    content: String,
    text: String,
    name: String,
    status: String,
    nonce: String,
    channel: String,
    msg_channel: String,
    msg_type: String,
    msg_content: String,
    event_type: String,
    call_id: String,
    tool_name: String,
    msg_file: String,
    msg_url: String,
    ask_action: String,
    ask_target: String,
    ask_status: String,
    ask_request: String,
    call_ms: [i64; 3],
    timestamp_ms: i64,
    streaming: bool,
}

impl Extract {
    fn target(&mut self) -> Option<(&mut String, usize, bool)> {
        let max = self.max_text;
        Some(match self.slot {
            Slot::Kind => (&mut self.kind, SMALL, false),
            Slot::Id => (&mut self.id, SMALL, false),
            Slot::Role => (&mut self.role, SMALL, false),
            Slot::Content => (&mut self.content, max, true),
            Slot::Text => (&mut self.text, max, true),
            Slot::Name => (&mut self.name, 160, false),
            Slot::Status => (&mut self.status, SMALL, false),
            Slot::Nonce => (&mut self.nonce, SMALL, false),
            Slot::Channel => (&mut self.channel, SMALL, false),
            Slot::MsgChannel => (&mut self.msg_channel, SMALL, false),
            Slot::MsgType => (&mut self.msg_type, SMALL, false),
            Slot::MsgContent => (&mut self.msg_content, max, true),
            Slot::EventType => (&mut self.event_type, SMALL, false),
            Slot::CallId => (&mut self.call_id, SMALL, false),
            Slot::ToolName => (&mut self.tool_name, 160, false),
            Slot::MsgFile => (&mut self.msg_file, 160, false),
            Slot::MsgUrl => (&mut self.msg_url, 256, false),
            Slot::AskAction => (&mut self.ask_action, SMALL, false),
            Slot::AskTarget => (&mut self.ask_target, 256, false),
            Slot::AskStatus => (&mut self.ask_status, SMALL, false),
            Slot::AskRequest => (&mut self.ask_request, SMALL, false),
            Slot::None
            | Slot::Timestamp
            | Slot::Streaming
            | Slot::CallDuration
            | Slot::CallStarted
            | Slot::CallEnded => return None,
        })
    }

    fn value_done(&mut self) {
        self.slot = Slot::None;
        if self.depth == 1 {
            self.next_parent = Parent::Opaque;
        }
        if self.depth == 2 {
            self.next_grand = Parent::Opaque;
        }
    }
}

impl JsonHandler for Extract {
    fn begin_object(&mut self) {
        self.depth = self.depth.saturating_add(1);
        self.parent = match self.depth {
            1 => Parent::Top,
            2 => {
                self.child = self.next_parent;
                self.child
            }
            3 => {
                self.grand = self.next_grand;
                self.grand
            }
            _ => Parent::Opaque,
        };
        self.slot = Slot::None;
    }

    fn end_object(&mut self) {
        self.depth = self.depth.saturating_sub(1);
        self.parent = match self.depth {
            1 => Parent::Top,
            2 => self.child,
            3 => self.grand,
            _ => Parent::Opaque,
        };
        self.value_done();
    }

    fn begin_array(&mut self) {
        self.depth = self.depth.saturating_add(1);
        if self.depth == 2 {
            self.child = Parent::Opaque;
        }
        if self.depth == 3 {
            self.grand = Parent::Opaque;
        }
        self.parent = Parent::Opaque;
        self.slot = Slot::None;
    }

    fn end_array(&mut self) {
        self.end_object();
    }

    fn key(&mut self, key: &str) {
        self.slot = slot_for(self.parent, key);
        if self.depth == 1 {
            self.next_parent = parent_for(key);
        }
        if self.depth == 2 {
            self.next_grand = if self.parent == Parent::Message && key == "ask" {
                Parent::Ask
            } else {
                Parent::Opaque
            };
        }
    }

    fn string_begin(&mut self) {
        // A member that appears twice: the last one wins.
        if let Some((target, _, _)) = self.target() {
            target.clear();
        }
    }

    fn string_chunk(&mut self, chunk: &str) {
        if let Some((target, max, is_text)) = self.target() {
            if !push_capped(target, chunk, max) && is_text {
                self.truncated = true;
            }
        }
    }

    fn string_end(&mut self) {
        self.value_done();
    }

    fn number(&mut self, text: &str) {
        let value = || {
            text.parse::<i64>()
                .ok()
                .or_else(|| text.parse::<f64>().ok().map(|f| f as i64))
                .unwrap_or(0)
        };
        match self.slot {
            Slot::Timestamp => self.timestamp_ms = value(),
            Slot::CallDuration => self.call_ms[0] = value(),
            Slot::CallStarted => self.call_ms[1] = value(),
            Slot::CallEnded => self.call_ms[2] = value(),
            _ => {}
        }
        self.value_done();
    }

    fn boolean(&mut self, value: bool) {
        if self.slot == Slot::Streaming {
            self.streaming = value;
        }
        self.value_done();
    }

    fn null(&mut self) {
        self.value_done();
    }
}

impl RowReader {
    pub fn new(limits: &RowLimits) -> Self {
        Self {
            parser: JsonParser::new(),
            state: Extract {
                max_text: limits.max_text,
                depth: 0,
                parent: Parent::Opaque,
                child: Parent::Opaque,
                next_parent: Parent::Opaque,
                grand: Parent::Opaque,
                next_grand: Parent::Opaque,
                slot: Slot::None,
                truncated: false,
                kind: String::new(),
                id: String::new(),
                role: String::new(),
                content: String::new(),
                text: String::new(),
                name: String::new(),
                status: String::new(),
                nonce: String::new(),
                channel: String::new(),
                msg_channel: String::new(),
                msg_type: String::new(),
                msg_content: String::new(),
                event_type: String::new(),
                call_id: String::new(),
                tool_name: String::new(),
                msg_file: String::new(),
                msg_url: String::new(),
                ask_action: String::new(),
                ask_target: String::new(),
                ask_status: String::new(),
                ask_request: String::new(),
                call_ms: [0; 3],
                timestamp_ms: 0,
                streaming: false,
            },
            failed: false,
        }
    }

    /// Feeds the next piece of the body. Malformed JSON is remembered, not reported: what was
    /// read up to there is still used.
    pub fn feed(&mut self, data: &[u8]) {
        if !self.failed && self.parser.feed(data, &mut self.state).is_err() {
            self.failed = true;
        }
    }

    /// Completes the row. `entry_kind` and `entry_id` are the protobuf fields of the entry;
    /// they take precedence over (and stand in for) the body's `kind` and `id`.
    pub fn finish(mut self, entry_kind: &str, entry_id: &str) -> Row {
        let complete: Result<(), JsonError> = if self.failed {
            Err(JsonError::Syntax)
        } else {
            self.parser.finish(&mut self.state)
        };
        let s = self.state;
        let kind_name = if entry_kind.is_empty() {
            s.kind.as_str()
        } else {
            entry_kind
        };
        let mut row = Row {
            id: if entry_id.is_empty() {
                s.id
            } else {
                entry_id.into()
            },
            entry_kind: kind_name.chars().take(32).collect(),
            timestamp_ms: s.timestamp_ms,
            streaming: s.streaming,
            truncated: s.truncated,
            client_nonce: s.nonce,
            ..Row::default()
        };
        let first = |options: &[&String]| {
            options
                .iter()
                .find(|o| !o.is_empty())
                .map(|o| (*o).clone())
                .unwrap_or_default()
        };
        match kind_name {
            "message" => {
                row.kind = if s.role == "user" {
                    RowKind::User
                } else {
                    RowKind::Bot
                };
                row.text = first(&[&s.content, &s.text, &s.msg_content]);
                // What a voice call passed on to the bot (tasks of the voice model, and the
                // desktop's farewell after the hang-up) is stored as a user message of the
                // channel `voice:<call id>`: not something the user typed.
                if s.channel.starts_with("voice:") {
                    row.detail = "voice".into();
                }
                row.channel = s.channel;
            }
            "send-message" => {
                row.kind = RowKind::Bot;
                row.channel = s.msg_channel;
                if s.msg_type.is_empty() || s.msg_type == "text" {
                    row.text = first(&[&s.msg_content, &s.content, &s.text]);
                } else if s.msg_type == "attachment" {
                    // A file card: the name, or the last segment of where it lives.
                    row.text = if s.msg_file.is_empty() {
                        let path = s.msg_url.split(['?', '#']).next().unwrap_or("");
                        path.rsplit('/').next().unwrap_or("").into()
                    } else {
                        s.msg_file
                    };
                    if row.text.is_empty() {
                        row.text = "[attachment]".into();
                    }
                    row.detail = s.msg_type;
                } else if s.msg_type == "local-tool-permission" {
                    // A permission card.
                    row.text = match (s.ask_action.is_empty(), s.ask_target.is_empty()) {
                        (false, false) => format!("{}: {}", s.ask_action, s.ask_target),
                        (true, false) => s.ask_target,
                        (false, true) => s.ask_action,
                        (true, true) => "[local-tool-permission]".into(),
                    };
                    row.status = s.ask_status;
                    row.detail = s.msg_type;
                } else {
                    row.text = format!("[{}]", s.msg_type);
                    row.detail = s.msg_type;
                }
            }
            "tool-call" | "mcp-app" => {
                row.kind = RowKind::Tool;
                row.text = first(&[&s.name, &s.tool_name, &s.text]);
                if row.text.is_empty() {
                    row.text = "[tool]".into();
                }
                row.status = s.status.clone();
                row.detail = s.status;
            }
            "notice" => {
                row.kind = RowKind::Notice;
                row.text = first(&[&s.text, &s.content]);
            }
            "event" => {
                row.kind = RowKind::Event;
                row.text = if s.event_type.is_empty() {
                    "[event]".into()
                } else {
                    s.event_type.clone()
                };
                row.detail = s.event_type;
            }
            "voice-call" => {
                row.kind = RowKind::VoiceCall;
                row.text = "[voice call]".into();
                row.detail = s.call_id;
                let [duration, started, ended] = s.call_ms;
                row.duration_ms = if duration > 0 {
                    duration as u64
                } else if started > 0 && ended > started {
                    (ended - started) as u64
                } else {
                    0
                };
                if row.timestamp_ms == 0 {
                    row.timestamp_ms = started;
                }
            }
            "user-attachment" => {
                row.kind = RowKind::Attachment;
                row.text = first(&[&s.name, &s.text]);
                if row.text.is_empty() {
                    row.text = "[attachment]".into();
                }
            }
            other => {
                row.kind = RowKind::Other;
                row.text = first(&[&s.text, &s.content, &s.msg_content, &s.name]);
                if row.text.is_empty() {
                    row.text = format!("[{}]", if other.is_empty() { "?" } else { other });
                }
            }
        }
        if complete.is_err() && row.text.is_empty() {
            row.text = "[unreadable message]".into();
        }
        row
    }
}

/// Parses a complete row body held in memory.
pub fn parse_row(body: &[u8], entry_kind: &str, entry_id: &str, limits: &RowLimits) -> Row {
    let mut reader = RowReader::new(limits);
    reader.feed(body);
    reader.finish(entry_kind, entry_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_left_by_a_voice_call_is_marked() {
        // As production stores the desktop's farewell after a call (live, 2026-12).
        let body = br#"{"kind":"message","id":"m9","role":"user","content":"The call ended.","isStreaming":false,"clientNonce":"n","channel":"voice:call-0000","channelSender":"the call","author":{"kind":"cursor_user","id":"u","name":"N"},"timestampMs":5}"#;
        let row = parse_row(body, "message", "e9", &RowLimits::default());
        assert_eq!(
            (row.kind, row.detail.as_str(), row.text.as_str()),
            (RowKind::User, "voice", "The call ended.")
        );
        assert!(row.is_from_call());
        // A typed message has a channel too, of another kind.
        let typed = br#"{"kind":"message","id":"m8","role":"user","content":"hi","channel":"sand:abc","clientNonce":"n"}"#;
        let row = parse_row(typed, "message", "e8", &RowLimits::default());
        assert!(row.detail.is_empty() && !row.is_from_call());
        assert_eq!(row.channel, "sand:abc");
    }

    #[test]
    fn what_the_bot_says_into_a_call_keeps_its_channel() {
        // The bot's answer to work handed on in a call: a `send-message` to the call's channel.
        let body = br#"{"kind":"send-message","id":"s1","message":{"type":"text","channel":"voice:call-1234","content":"The answer is 42."},"timestampMs":7}"#;
        let row = parse_row(body, "send-message", "e1", &RowLimits::default());
        assert_eq!(
            (row.kind, row.channel.as_str(), row.text.as_str(), row.id.as_str()),
            (RowKind::Bot, "voice:call-1234", "The answer is 42.", "e1")
        );
        // The member order does not matter, and a channel elsewhere in the body is not it.
        let body = br#"{"message":{"content":"x","channel":"voice:call-9","type":"text"},"kind":"send-message","meta":{"channel":"other"}}"#;
        assert_eq!(parse_row(body, "", "", &RowLimits::default()).channel, "voice:call-9");
        // An ordinary reply has none.
        let body = br#"{"kind":"send-message","message":{"type":"text","content":"hi"}}"#;
        assert!(parse_row(body, "", "", &RowLimits::default()).channel.is_empty());
    }
    use alloc::string::ToString;
    use alloc::vec::Vec;

    fn row(body: &str) -> Row {
        // Feed in awkward pieces: the result must not depend on the split.
        let whole = parse_row(body.as_bytes(), "", "", &RowLimits::default());
        for piece in [1usize, 3, 7] {
            let mut reader = RowReader::new(&RowLimits::default());
            for chunk in body.as_bytes().chunks(piece) {
                reader.feed(chunk);
            }
            assert_eq!(reader.finish("", ""), whole, "piece {piece}");
        }
        whole
    }

    #[test]
    fn the_two_kinds_that_matter() {
        let user = row(
            r#"{"kind":"message","id":"m1","role":"user","content":"What can you do?","isStreaming":false,"clientNonce":"nonce-1",
               "timestampMs":1765240000000,"richText":"<p>…</p>","task_ids":["t1"],"unknown":{"content":"not this"}}"#,
        );
        assert_eq!(
            (
                user.kind,
                user.text.as_str(),
                user.id.as_str(),
                user.timestamp_ms,
                user.streaming,
                user.client_nonce.as_str()
            ),
            (
                RowKind::User,
                "What can you do?",
                "m1",
                1_765_240_000_000,
                false,
                "nonce-1"
            )
        );
        let bot = row(
            r#"{"kind":"send-message","id":"b1","timestampMs":1765240001000,"message":{"type":"text","content":"**Try me.**"},"streaming":true}"#,
        );
        assert_eq!(
            (
                bot.kind,
                bot.text.as_str(),
                bot.streaming,
                bot.detail.as_str()
            ),
            (RowKind::Bot, "**Try me.**", true, "")
        );
        assert!(!bot.is_empty_placeholder());
        let placeholder = row(
            r#"{"kind":"send-message","message":{"type":"text","content":""},"streaming":true}"#,
        );
        assert!(placeholder.is_empty_placeholder());
        // The entry's own kind and id win over the body's.
        let r = parse_row(
            br#"{"kind":"message","id":"body-id","role":"user","content":"x"}"#,
            "notice",
            "entry-id",
            &RowLimits::default(),
        );
        assert_eq!(
            (r.kind, r.id.as_str(), r.entry_kind.as_str()),
            (RowKind::Notice, "entry-id", "notice")
        );
    }

    #[test]
    fn other_kinds_degrade_gracefully() {
        assert_eq!(
            row(r#"{"kind":"notice","text":"Conversation started"}"#).text,
            "Conversation started"
        );
        let nested = row(
            r#"{"kind":"send-message","message":{"meta":{"type":"no","content":"no"},"list":[{"content":"no"}],"type":"text","content":"after"}}"#,
        );
        assert_eq!(nested.text, "after");
        let widget = row(
            r#"{"kind":"send-message","message":{"type":"widget","widget":{"content":"deep"}}}"#,
        );
        assert_eq!(
            (widget.kind, widget.text.as_str(), widget.detail.as_str()),
            (RowKind::Bot, "[widget]", "widget")
        );
        let tool = row(
            r#"{"kind":"tool-call","id":"t","title":"Shell: ls -la","status":"completed","input":{"command":"ls"}}"#,
        );
        assert_eq!(
            (tool.kind, tool.text.as_str(), tool.detail.as_str()),
            (RowKind::Tool, "Shell: ls -la", "completed")
        );
        let tool = row(r#"{"kind":"tool-call","tool":{"name":"Read","state":"running"}}"#);
        assert_eq!(
            (tool.text.as_str(), tool.detail.as_str()),
            ("Read", "running")
        );
        assert_eq!(row(r#"{"kind":"tool-call"}"#).text, "[tool]");
        let event = row(r#"{"kind":"event","event":{"type":"conversation-cleared"}}"#);
        assert_eq!(
            (event.kind, event.text.as_str()),
            (RowKind::Event, "conversation-cleared")
        );
        let call = row(r#"{"kind":"voice-call","call":{"callId":"call-123","durationMs":5000}}"#);
        assert_eq!(
            (call.kind, call.text.as_str(), call.detail.as_str()),
            (RowKind::VoiceCall, "[voice call]", "call-123")
        );
        assert_eq!(call.duration_ms, 5000);
        // The record as the desktop stores it has no duration: start and end give it.
        let call = row(
            r#"{"kind":"voice-call","call":{"callId":"call-9","startedAtMs":1796789579822.0,"endedAtMs":1796789699822.0,"events":[{"atMs":1.0,"kind":"x"}]}}"#,
        );
        assert_eq!(
            (call.duration_ms, call.timestamp_ms),
            (120_000, 1_796_789_579_822)
        );
        assert_eq!(
            row(r#"{"kind":"user-attachment","fileName":"photo.png"}"#).text,
            "photo.png"
        );
        let unknown = row(r#"{"kind":"labeler-question","question":{"text":"nested"}}"#);
        assert_eq!(
            (
                unknown.kind,
                unknown.text.as_str(),
                unknown.entry_kind.as_str()
            ),
            (RowKind::Other, "[labeler-question]", "labeler-question")
        );
        assert_eq!(row(r#"{"kind":"feedback","text":"thanks"}"#).text, "thanks");
        assert_eq!(row(r#"{}"#).text, "[?]");
    }

    /// Rows the real desktop (1.9.0) was seen to render, or not to render (ground truth §2.3,
    /// §4.6).
    #[test]
    fn shapes_the_desktop_renders() {
        // A file from the bot: a card with the name.
        let file = row(
            r#"{"kind":"send-message","timestampMs":5,"message":{"type":"attachment","url":"/home/box/agent-data/reports/power-budget.xlsx","file_name":"power-budget.xlsx"}}"#,
        );
        assert_eq!(
            (file.kind, file.text.as_str(), file.detail.as_str()),
            (RowKind::Bot, "power-budget.xlsx", "attachment")
        );
        assert!(file.is_file() && !file.is_hidden() && !file.is_permission_card());
        // Without a name, the last segment of the path.
        let file = row(
            r#"{"kind":"send-message","message":{"type":"attachment","url":"https://files.example/a/b/report%20v2.pdf?sig=1"}}"#,
        );
        assert_eq!(file.text, "report%20v2.pdf");
        assert_eq!(
            row(r#"{"kind":"send-message","message":{"type":"attachment"}}"#).text,
            "[attachment]"
        );
        // A file from the user.
        let file = row(
            r#"{"kind":"user-attachment","file_path":"/home/tester/Documents/схема-питания.pdf","file_name":"схема-питания.pdf","byteSize":482133,"timestampMs":7}"#,
        );
        assert_eq!(
            (file.kind, file.text.as_str()),
            (RowKind::Attachment, "схема-питания.pdf")
        );
        assert!(file.is_file());
        // A permission card: action, target and state; other members of `ask` are ignored.
        let card = row(
            r#"{"kind":"send-message","id":"ent_9","message":{"type":"local-tool-permission","ask":{"requestId":"perm_req_0004","status":"pending",
               "action":"run-command","target":"systemctl restart nginx","workingDirectory":"/etc/nginx","machineId":"m","machineLabel":"MicroStation"}}}"#,
        );
        assert_eq!(
            (
                card.kind,
                card.text.as_str(),
                card.status.as_str(),
                card.detail.as_str(),
                card.id.as_str()
            ),
            (
                RowKind::Bot,
                "run-command: systemctl restart nginx",
                "pending",
                "local-tool-permission",
                "ent_9"
            )
        );
        assert!(card.is_permission_card() && !card.is_file());
        // An `ask` outside a message, or `target` outside an `ask`, is not a card.
        let not_card = row(
            r#"{"kind":"send-message","ask":{"target":"no"},"message":{"type":"local-tool-permission","target":"no","other":{"ask":{"target":"no"}}}}"#,
        );
        assert_eq!(not_card.text, "[local-tool-permission]");
        // Tool rows exist but the desktop does not draw them.
        let tool = row(
            r#"{"kind":"tool-call","name":"Shell","summary":"cargo test --quiet","status":"failed","timestampMs":9}"#,
        );
        assert_eq!(
            (tool.kind, tool.status.as_str(), tool.is_hidden()),
            (RowKind::Tool, "failed", true)
        );
        assert!(!row(r#"{"kind":"notice","text":"Conversation started"}"#).is_hidden());
    }

    #[test]
    fn long_text_is_cut_at_a_character_boundary() {
        let long = "é".repeat(5000);
        let body = format!(
            r#"{{"kind":"send-message","message":{{"type":"text","content":"{long}"}},"timestampMs":5}}"#
        );
        let r = parse_row(body.as_bytes(), "", "", &RowLimits { max_text: 101 });
        assert_eq!(r.text.len(), 100);
        assert!(r.truncated);
        assert_eq!(
            r.timestamp_ms, 5,
            "members after the long text are still read"
        );
    }

    #[test]
    fn malformed_bodies_never_fail() {
        let cases: [&[u8]; 7] = [
            b"",
            b"not json",
            b"[1,2,3]",
            b"\"just a string\"",
            br#"{"kind":"message","role":"user","content":"cut of"#,
            br#"{"kind":42,"id":null,"timestampMs":"soon","streaming":"yes"}"#,
            b"{\"kind\":\"message\",\"content\":\"bad \xff utf8\"}",
        ];
        for body in cases {
            let r = parse_row(body, "", "", &RowLimits::default());
            assert!(!r.text.is_empty(), "{:?}", String::from_utf8_lossy(body));
        }
        let odd = parse_row(
            br#"{"kind":"send-message","message":"not an object"}"#,
            "",
            "",
            &RowLimits::default(),
        );
        assert_eq!((odd.kind, odd.text.as_str()), (RowKind::Bot, ""));
        let cut = parse_row(
            br#"{"kind":"message","role":"user","content":"cut of"#,
            "",
            "",
            &RowLimits::default(),
        );
        assert_eq!((cut.kind, cut.text.as_str()), (RowKind::User, "cut of"));
        // Every prefix and every single-byte mutation of a real body: no panic.
        let body = br#"{"kind":"send-message","id":"b","message":{"type":"text","content":"a \"q\" \u00e9 \ud83d\ude00"},"streaming":true,"list":[{"x":1},[2]]}"#.to_vec();
        for cut in 0..body.len() {
            let _ = parse_row(&body[..cut], "", "", &RowLimits::default());
            let mut mutated: Vec<u8> = body.clone();
            mutated[cut] = mutated[cut].wrapping_add(13);
            let _ = parse_row(&mutated, "send-message", "e", &RowLimits::default())
                .text
                .to_string();
        }
    }
}
