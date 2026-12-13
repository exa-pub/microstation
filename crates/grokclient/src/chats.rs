//! Chats (spec §4.1–§4.5): bots, their statuses and sessions, transcript pages, the transcript
//! watch stream and sending messages.
//!
//! Everything that can be large is stream-parsed: the bot list (each `GrokBotAgent` drags
//! avatar animation data and suggestions along), transcript pages and watch frames (a row body
//! can be hundreds of kilobytes). What comes out is compact: a [`Bot`], a [`Row`] with its text
//! cut to a caller-given cap. [`ChatWindow`] is a ready-made bounded view model: "the last N
//! rows", kept current from a [`TranscriptWatch`].
//!
//! What the official desktop client (1.9.0) does, and this module follows
//! (`docs/decisions/grok-service.md`):
//!
//! * The roster's live data (unread, last-message preview, "typing") comes from the
//!   **transcript watch**: its first frame after `connected` is an `agent_state` snapshot of
//!   every bot, and changes follow as they happen ([`ChatUpdate::Agent`]). A watch may be
//!   opened without any chat for exactly that ([`Chats::watch_roster`]). The desktop never
//!   calls `ListGrokBotAgentStatuses` or `ListGrokBotAgentSessions`; [`Chats::list_statuses`]
//!   and [`Chats::list_sessions`] remain for servers that have them.
//! * Transcript pages arrive **newest first**, and "one row more than asked for" means "older
//!   rows exist" ([`Chats::list_rows`] asks for one more and hides the convention).
//! * A sent message leaves `initiator` and `send_source` unset and carries the text as a
//!   `rich_text` document too.
//! * `reply_preview` frames are optional: the desktop shows only its status line ("Typing…")
//!   until the final row arrives. A device may show the growing text when previews come, but
//!   must not depend on them.
//! * `tool-call` rows are not drawn; work shows as the status line ([`Activity`]).

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use embassy_time::{with_timeout, Duration, Instant, Timer};
use grokpb::aiserver::v1 as pb;
use grokpb::connect::Code;
use grokpb::Message;

use crate::connect::{self, Auth, CallOpts};
use crate::error::{Error, ProtocolError, Result};
use crate::http::{ConnConfig, ConnRole, Connector, HttpConn};
use crate::pbstream::{PbReader, Wire};
use crate::session::{uuid_v4, Session, TokenStore};
use crate::stream::{ByteStream, Take};
use crate::transcript::{Row, RowBody, RowLimits, RowReader};

const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// Longest `avatar_url` kept. Production sends presigned object-store URLs of 1882 bytes
/// (2026-12); they are different in every answer and expire, so the URL is neither a cache key
/// (`avatar_version` is) nor worth storing.
pub const MAX_AVATAR_URL: usize = 4096;

/// How long a transcript watch waits for the response head. Production sends nothing at all
/// until its first frame is ready, and that took 0.4 s at a quiet hour and 3 to 16 s at a busy
/// one (2026-12): a shorter limit turns a slow server into an endless series of redials.
pub const WATCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

/// A bot, reduced to what the device shows and needs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Bot {
    /// The id every chat RPC takes.
    pub agent_id: String,
    pub name: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    /// `"temporal"` for bots that run server-side (the ones whose transcripts are served).
    pub harness: String,
    pub role: String,
    /// 1 = agent, 2 = room.
    pub kind: i32,
    /// 1 = owner only, 2 = team.
    pub visibility: i32,
    pub viewer_is_owner: Option<bool>,
    pub avatar_shape: String,
    pub avatar_color: String,
    /// Changes when the avatar does (as sent: a number or a text).
    pub avatar_version: String,
    pub avatar_url: Option<String>,
    pub voice_id: Option<String>,
    pub voice_speed: Option<f32>,
    pub voice_language: Option<String>,
    pub updated_at_ms: i64,
}

impl Bot {
    pub fn is_server_run(&self) -> bool {
        self.harness == "temporal"
    }
}

/// Live and per-user state of a bot: the chat list without reading transcripts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BotStatus {
    pub agent_id: String,
    pub is_running: bool,
    pub is_composing: bool,
    /// What it is doing (`activity.kind`, `activity.tool`), if anything.
    pub activity: String,
    pub unread_count: u32,
    pub last_message_preview: String,
    pub last_activity_at_ms: i64,
    /// The user removed the bot from the sidebar.
    pub hidden_from_sidebar: bool,
}

impl BotStatus {
    /// The status line the desktop shows for this state.
    pub fn status_line(&self) -> Activity {
        Activity::of(
            self.is_running,
            self.is_composing,
            self.activity.split(' ').next().unwrap_or(""),
        )
    }
}

/// The desktop's status line under a transcript (and the pose of the avatar in the bots list):
/// what a bot is doing right now, in the client's own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Activity {
    /// Nothing is shown.
    #[default]
    Idle,
    /// `is_running`: "Putting it together" (three dots).
    Working,
    /// `activity.kind == "tool"`: "Jotting it down" (a pencil).
    Tool,
    /// `is_composing_message`: "Typing…".
    Typing,
}

impl Activity {
    /// From the fields of a live state. Composing wins over tool work, tool work over plain
    /// running.
    pub fn of(running: bool, composing: bool, activity_kind: &str) -> Self {
        if composing {
            Activity::Typing
        } else if activity_kind == "tool" {
            Activity::Tool
        } else if running {
            Activity::Working
        } else {
            Activity::Idle
        }
    }

    /// The desktop's wording (empty for [`Activity::Idle`]).
    pub fn label(self) -> &'static str {
        match self {
            Activity::Idle => "",
            Activity::Working => "Putting it together",
            Activity::Tool => "Jotting it down",
            Activity::Typing => "Typing…",
        }
    }
}

/// Live state of a bot as the transcript watch reports it (`GrokBotAgentLiveState`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveState {
    pub is_running: bool,
    pub is_composing: bool,
    /// `activity.kind` (`"tool"`, ...), empty if there is none.
    pub activity_kind: String,
    /// `activity.tool`, if any (the desktop does not show it).
    pub activity_tool: String,
    /// The session the bot is working in (`""` = the main one).
    pub session_id: String,
}

impl LiveState {
    /// The status line the desktop shows for this state.
    pub fn status_line(&self) -> Activity {
        Activity::of(self.is_running, self.is_composing, &self.activity_kind)
    }
}

/// Per-user state of a bot as the transcript watch reports it (`GrokBotAgentClientState`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientState {
    /// The desktop shows any non-zero count as one unread dot.
    pub unread_count: u32,
    pub last_message_preview: String,
    pub last_activity_at_ms: i64,
    pub hidden_from_sidebar: bool,
}

/// One entry of an `agent_state` frame: the live state or the per-user state of one bot (the
/// two travel in separate lists, so an update carries one of them).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentUpdate {
    pub agent_id: String,
    pub live: Option<LiveState>,
    pub client: Option<ClientState>,
}

/// A chat: a bot and one of its sessions (`""` = the main session).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatRef {
    pub agent_id: String,
    pub session_id: String,
}

impl ChatRef {
    /// The main session of a bot.
    pub fn main(agent_id: &str) -> Self {
        Self {
            agent_id: agent_id.into(),
            session_id: String::new(),
        }
    }
}

/// One page of a transcript: rows in ascending `seq` order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Page {
    pub rows: Vec<Row>,
    /// Increases when the conversation is cleared.
    pub generation: u32,
    /// Pass as `before_seq` to get the next older page; `None` = this is the oldest.
    pub next_before_seq: Option<u64>,
}

impl Page {
    /// The watch cursor that continues after this page.
    pub fn max_updated_seq(&self) -> u64 {
        self.rows.iter().map(|r| r.updated_seq).max().unwrap_or(0)
    }
}

/// What the server did with a sent message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// Accepted (also when the server had seen this `message_id` before).
    Accepted { message_id: String, duplicate: bool },
    /// Refused by the bot's harness, with its message.
    Refused { message_id: String, message: String },
}

/// Limits for list answers.
#[derive(Debug, Clone, Copy)]
pub struct ListLimits {
    /// Entries kept (further ones are skipped).
    pub max_items: usize,
    /// Bytes kept of descriptions and previews.
    pub max_text: usize,
}

impl Default for ListLimits {
    fn default() -> Self {
        Self {
            max_items: 64,
            max_text: 160,
        }
    }
}

/// The chat API of a [`Session`].
pub struct Chats<'s, 'a, C: Connector, T: TokenStore> {
    session: &'s Session<'a, C, T>,
}

async fn small<S: ByteStream>(r: &mut PbReader<S>, end: u64) -> Result<String> {
    Ok(r.string_prefix(Some(end), 128).await?.0)
}

async fn parse_bot<S: ByteStream>(r: &mut PbReader<S>, end: u64, max_text: usize) -> Result<Bot> {
    let mut bot = Bot::default();
    while let Some(tag) = r.tag(Some(end)).await? {
        match (tag.field, tag.wire) {
            (3, Wire::Len) => bot.name = small(r, end).await?,
            (4, Wire::Len) => bot.description = r.string_prefix(Some(end), max_text).await?.0,
            (5, Wire::Len) => bot.title = small(r, end).await?,
            (6, Wire::Len) => bot.avatar_shape = small(r, end).await?,
            (7, Wire::Len) => bot.avatar_color = small(r, end).await?,
            (8, Wire::Len) => bot.avatar_version = small(r, end).await?,
            (8, Wire::Varint) => bot.avatar_version = r.varint().await?.to_string(),
            (9, Wire::Len) => {
                // Production: a presigned S3 URL of about 1.9 kB. A cut one is useless (the
                // signature is at its end), so it is dropped rather than fetched.
                let (url, cut) = r.string_prefix(Some(end), MAX_AVATAR_URL).await?;
                bot.avatar_url = (!cut && !url.is_empty()).then_some(url);
            }
            (11, Wire::Varint) => bot.updated_at_ms = r.varint().await? as i64,
            (12, Wire::Len) => bot.agent_id = small(r, end).await?,
            (13, Wire::Len) => bot.harness = small(r, end).await?,
            (14, Wire::Len) => bot.role = small(r, end).await?,
            (15, Wire::Varint) => bot.visibility = r.varint().await? as i32,
            (17, Wire::Varint) => bot.viewer_is_owner = Some(r.boolean().await?),
            (19, Wire::Varint) => bot.kind = r.varint().await? as i32,
            (25, Wire::Len) => bot.voice_id = Some(small(r, end).await?),
            (26, Wire::Fixed32) => {
                let mut raw = [0u8; 4];
                let field_end = r.pos() + 4;
                let mut at = 0;
                while at < 4 {
                    let piece = r.chunk(field_end).await?;
                    let n = piece.len().min(4 - at);
                    if n == 0 {
                        return Err(ProtocolError::Truncated.into());
                    }
                    raw[at..at + n].copy_from_slice(&piece[..n]);
                    r.advance(n);
                    at += n;
                }
                bot.voice_speed = Some(f32::from_le_bytes(raw));
            }
            (27, Wire::Len) => bot.voice_language = Some(small(r, end).await?),
            (43, Wire::Len) => bot.subtitle = small(r, end).await?,
            (_, wire) => r.skip(wire, Some(end)).await?,
        }
    }
    Ok(bot)
}

async fn parse_status<S: ByteStream>(
    r: &mut PbReader<S>,
    end: u64,
    max_text: usize,
) -> Result<BotStatus> {
    let mut status = BotStatus::default();
    while let Some(tag) = r.tag(Some(end)).await? {
        match (tag.field, tag.wire) {
            (1, Wire::Len) => status.agent_id = small(r, end).await?,
            (4, Wire::Varint) => status.is_running |= r.boolean().await?,
            // live
            (2, Wire::Len) => {
                let live_end = r.enter(Some(end)).await?;
                while let Some(tag) = r.tag(Some(live_end)).await? {
                    match (tag.field, tag.wire) {
                        (2, Wire::Varint) => status.is_running |= r.boolean().await?,
                        (3, Wire::Varint) => status.is_composing = r.boolean().await?,
                        (5, Wire::Len) => {
                            let act_end = r.enter(Some(live_end)).await?;
                            while let Some(tag) = r.tag(Some(act_end)).await? {
                                match (tag.field, tag.wire) {
                                    (1 | 2, Wire::Len) => {
                                        let part = small(r, act_end).await?;
                                        if !part.is_empty() {
                                            if !status.activity.is_empty() {
                                                status.activity.push(' ');
                                            }
                                            status.activity.push_str(&part);
                                        }
                                    }
                                    (_, wire) => r.skip(wire, Some(act_end)).await?,
                                }
                            }
                        }
                        (_, wire) => r.skip(wire, Some(live_end)).await?,
                    }
                }
            }
            // client
            (3, Wire::Len) => {
                let client_end = r.enter(Some(end)).await?;
                let (_, client) = parse_client(r, client_end, max_text).await?;
                status.unread_count = client.unread_count;
                status.last_activity_at_ms = client.last_activity_at_ms;
                status.last_message_preview = client.last_message_preview;
                status.hidden_from_sidebar = client.hidden_from_sidebar;
            }
            (_, wire) => r.skip(wire, Some(end)).await?,
        }
    }
    Ok(status)
}

/// Parses one `GrokBotAgentClientState`; returns its `agent_id` too.
async fn parse_client<S: ByteStream>(
    r: &mut PbReader<S>,
    end: u64,
    max_text: usize,
) -> Result<(String, ClientState)> {
    let (mut agent, mut client) = (String::new(), ClientState::default());
    while let Some(tag) = r.tag(Some(end)).await? {
        match (tag.field, tag.wire) {
            (1, Wire::Len) => agent = small(r, end).await?,
            (3, Wire::Varint) => client.unread_count = r.varint().await? as u32,
            (4, Wire::Varint) => client.last_activity_at_ms = r.varint().await? as i64,
            (8, Wire::Len) => {
                client.last_message_preview = r.string_prefix(Some(end), max_text).await?.0
            }
            (11, Wire::Varint) => client.hidden_from_sidebar = r.boolean().await?,
            (_, wire) => r.skip(wire, Some(end)).await?,
        }
    }
    Ok((agent, client))
}

/// Parses one `GrokBotAgentLiveState`; returns its `agent_id` too.
async fn parse_live<S: ByteStream>(r: &mut PbReader<S>, end: u64) -> Result<(String, LiveState)> {
    let (mut agent, mut live) = (String::new(), LiveState::default());
    while let Some(tag) = r.tag(Some(end)).await? {
        match (tag.field, tag.wire) {
            (1, Wire::Len) => agent = small(r, end).await?,
            (2, Wire::Varint) => live.is_running = r.boolean().await?,
            (3, Wire::Varint) => live.is_composing = r.boolean().await?,
            (5, Wire::Len) => {
                let act_end = r.enter(Some(end)).await?;
                while let Some(tag) = r.tag(Some(act_end)).await? {
                    match (tag.field, tag.wire) {
                        (1, Wire::Len) => live.activity_kind = small(r, act_end).await?,
                        (2, Wire::Len) => live.activity_tool = small(r, act_end).await?,
                        (_, wire) => r.skip(wire, Some(act_end)).await?,
                    }
                }
            }
            (11, Wire::Len) => live.session_id = small(r, end).await?,
            (_, wire) => r.skip(wire, Some(end)).await?,
        }
    }
    Ok((agent, live))
}

/// Parses one `GrokBotTranscriptEntry`, streaming its JSON body through a [`RowReader`].
async fn parse_entry<S: ByteStream>(
    r: &mut PbReader<S>,
    end: u64,
    limits: &RowLimits,
) -> Result<Row> {
    let mut reader = RowReader::new(limits);
    let (mut seq, mut updated_seq) = (0u64, 0u64);
    let mut entry_kind = String::new();
    let mut entry_id = String::new();
    let mut body = RowBody::Omitted;
    while let Some(tag) = r.tag(Some(end)).await? {
        match (tag.field, tag.wire) {
            (1, Wire::Varint) => seq = r.varint().await?,
            (2, Wire::Len) => entry_kind = small(r, end).await?,
            (3, Wire::Len) => {
                let body_end = r.enter(Some(end)).await?;
                body = RowBody::Inline;
                loop {
                    let piece = r.chunk(body_end).await?;
                    let n = piece.len();
                    if n == 0 {
                        break;
                    }
                    reader.feed(piece);
                    r.advance(n);
                }
            }
            (4, Wire::Len) => {
                r.skip(Wire::Len, Some(end)).await?;
                body = RowBody::Blob;
            }
            (5, Wire::Varint) => updated_seq = r.varint().await?,
            (6, Wire::Len) => entry_id = small(r, end).await?,
            (7, Wire::Varint) => {
                if r.boolean().await? {
                    body = RowBody::Omitted;
                }
            }
            (_, wire) => r.skip(wire, Some(end)).await?,
        }
    }
    let mut row = if body == RowBody::Inline {
        reader.finish(&entry_kind, &entry_id)
    } else {
        Row {
            id: entry_id,
            entry_kind: entry_kind.clone(),
            text: "[long message]".into(),
            kind: kind_of(&entry_kind),
            ..Row::default()
        }
    };
    row.seq = seq;
    row.updated_seq = updated_seq;
    row.body = body;
    Ok(row)
}

fn kind_of(entry_kind: &str) -> crate::transcript::RowKind {
    use crate::transcript::RowKind;
    match entry_kind {
        "send-message" => RowKind::Bot,
        "tool-call" | "mcp-app" => RowKind::Tool,
        "notice" => RowKind::Notice,
        _ => RowKind::Other,
    }
}

impl<'s, 'a, C: Connector, T: TokenStore> Chats<'s, 'a, C, T> {
    pub fn new(session: &'s Session<'a, C, T>) -> Self {
        Self { session }
    }

    /// `ListGrokBotAgents`: the user's bots (team bots included).
    pub async fn list_bots(&self, limits: &ListLimits) -> Result<Vec<Bot>> {
        let mut bots = Vec::new();
        self.for_each_bot(limits, |bot| bots.push(bot)).await?;
        Ok(bots)
    }

    /// As [`Chats::list_bots`], handing out the bots one by one while the answer is being
    /// read, in the server's order: for accounts with many bots, of which a small device
    /// keeps a few (the answer is never held as a whole). Returns how many were handed out
    /// (at most `limits.max_items`).
    pub async fn for_each_bot(
        &self,
        limits: &ListLimits,
        mut each: impl FnMut(Bot),
    ) -> Result<usize> {
        let req = pb::ListGrokBotAgentsRequest {
            include_team_agents: Some(true),
            ..Default::default()
        };
        let opts = CallOpts {
            timeout: Some(LIST_TIMEOUT),
            ..CallOpts::default()
        };
        let mut lease = self
            .session
            .unary_open(pb::grok_bot_service::LIST_GROK_BOT_AGENTS, &req, &opts)
            .await?;
        let mut r = PbReader::new(&mut *lease);
        let mut count = 0;
        while let Some(tag) = r.tag(None).await? {
            if tag.field == 1 && tag.wire == Wire::Len && count < limits.max_items {
                let end = r.enter(None).await?;
                let bot = parse_bot(&mut r, end, limits.max_text).await?;
                if !bot.agent_id.is_empty() {
                    count += 1;
                    each(bot);
                }
            } else {
                r.skip(tag.wire, None).await?;
            }
        }
        Ok(count)
    }

    /// `ListGrokBotAgentStatuses`: running flag, unread count and last-message preview of the
    /// given bots (all bots if the list is empty).
    pub async fn list_statuses(
        &self,
        agent_ids: &[&str],
        limits: &ListLimits,
    ) -> Result<Vec<BotStatus>> {
        let req = pb::ListGrokBotAgentStatusesRequest {
            agent_ids: agent_ids.iter().map(|s| (*s).to_string()).collect(),
        };
        let opts = CallOpts {
            timeout: Some(LIST_TIMEOUT),
            ..CallOpts::default()
        };
        let mut lease = self
            .session
            .unary_open(
                pb::grok_bot_service::LIST_GROK_BOT_AGENT_STATUSES,
                &req,
                &opts,
            )
            .await?;
        let mut r = PbReader::new(&mut *lease);
        let mut out = Vec::new();
        while let Some(tag) = r.tag(None).await? {
            if tag.field == 1 && tag.wire == Wire::Len && out.len() < limits.max_items {
                let end = r.enter(None).await?;
                out.push(parse_status(&mut r, end, limits.max_text).await?);
            } else {
                r.skip(tag.wire, None).await?;
            }
        }
        Ok(out)
    }

    /// `ListGrokBotAgentSessions`: the chats of one bot. Most devices only need the main
    /// session ([`ChatRef::main`]) and can skip this call.
    pub async fn list_sessions(&self, agent_id: &str) -> Result<Vec<pb::GrokBotAgentSession>> {
        let req = pb::ListGrokBotAgentSessionsRequest {
            agent_id: agent_id.into(),
        };
        let resp: pb::ListGrokBotAgentSessionsResponse = self
            .session
            .unary(
                pb::grok_bot_service::LIST_GROK_BOT_AGENT_SESSIONS,
                &req,
                LIST_TIMEOUT,
            )
            .await?;
        Ok(resp.sessions)
    }

    /// `ListGrokBotTranscriptEntries`: the last `limit` rows before `before_seq` (`None`: the
    /// newest rows), in ascending order whatever order the server used.
    ///
    /// The server sends a page newest first, and the desktop's convention for "older rows
    /// exist" is to ask for one row more than it shows. This call does the same: it asks for
    /// `limit + 1`, returns the newest `limit`, and sets [`Page::next_before_seq`] (to the
    /// oldest `seq` returned) when the extra row came back or the server named a cursor itself.
    pub async fn list_rows(
        &self,
        chat: &ChatRef,
        before_seq: Option<u64>,
        limit: u32,
        limits: &RowLimits,
    ) -> Result<Page> {
        let limit = limit.max(1);
        let req = pb::ListGrokBotTranscriptEntriesRequest {
            agent_id: chat.agent_id.clone(),
            before_seq,
            limit: limit.saturating_add(1),
            session_id: chat.session_id.clone(),
            ..Default::default()
        };
        let opts = CallOpts {
            timeout: Some(Duration::from_secs(15)),
            ..CallOpts::default()
        };
        let mut lease = self
            .session
            .unary_open(
                pb::grok_bot_service::LIST_GROK_BOT_TRANSCRIPT_ENTRIES,
                &req,
                &opts,
            )
            .await?;
        let mut r = PbReader::new(&mut *lease);
        let mut page = Page::default();
        let mut dropped = false;
        while let Some(tag) = r.tag(None).await? {
            match (tag.field, tag.wire) {
                (1, Wire::Len) => {
                    let end = r.enter(None).await?;
                    let row = parse_entry(&mut r, end, limits).await?;
                    // Never more than asked for, whatever the server sends: of what arrives,
                    // the newest `limit + 1` rows are kept (the page is newest first, but an
                    // ascending one is handled too).
                    page.rows.push(row);
                    if page.rows.len() as u32 > limit + 1 {
                        let oldest = page
                            .rows
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, row)| row.seq)
                            .map(|(at, _)| at);
                        if let Some(at) = oldest {
                            page.rows.swap_remove(at);
                            dropped = true;
                        }
                    }
                }
                (2, Wire::Varint) => page.generation = r.varint().await? as u32,
                (8, Wire::Varint) => page.next_before_seq = Some(r.varint().await?),
                (_, wire) => r.skip(wire, None).await?,
            }
        }
        page.rows.sort_by_key(|row| row.seq);
        // The extra row only says that older rows exist.
        if page.rows.len() as u32 > limit {
            page.rows.remove(0);
            dropped = true;
        }
        if dropped || page.next_before_seq.is_some() {
            page.next_before_seq = page.rows.first().map(|row| row.seq);
        }
        Ok(page)
    }

    /// Re-reads one row (for one that arrived with [`RowBody::Omitted`]).
    pub async fn fetch_row(
        &self,
        chat: &ChatRef,
        seq: u64,
        limits: &RowLimits,
    ) -> Result<Option<Row>> {
        let page = self
            .list_rows(chat, Some(seq.saturating_add(1)), 1, limits)
            .await?;
        Ok(page.rows.into_iter().find(|r| r.seq == seq))
    }

    /// `SendGrokBotUserMessage`. The reply arrives as transcript rows, not here. After a
    /// transport error call [`Chats::resend`] with the same `message_id` (the server answers a
    /// repeat with "duplicate") instead of sending a new message.
    ///
    /// As the desktop does, the text also travels as a one-paragraph `rich_text` document.
    pub async fn send(&self, chat: &ChatRef, text: &str) -> Result<SendOutcome> {
        let message_id = uuid_v4(self.session.rng());
        let rich = crate::skills::rich_text_doc(text);
        self.resend(chat, text, &message_id, Some(&rich)).await
    }

    /// As [`Chats::send`] with a caller-chosen `message_id` (a UUIDv4; reuse it when retrying)
    /// and an optional `rich_text` (the short visible form of a long model text).
    pub async fn resend(
        &self,
        chat: &ChatRef,
        text: &str,
        message_id: &str,
        rich_text: Option<&str>,
    ) -> Result<SendOutcome> {
        let req = pb::SendGrokBotUserMessageRequest {
            agent_id: chat.agent_id.clone(),
            message_id: message_id.into(),
            text: text.into(),
            sent_at_ms: self.session.time().now_ms_or_zero() as i64,
            rich_text: rich_text.map(String::from),
            source: pb::GrokBotClientSurface::Desktop as i32,
            session_id: chat.session_id.clone(),
            // So that the bot knows which computer the user is at.
            machine_id: self
                .session
                .machine_registered()
                .then(|| self.session.machine_id()),
            // `initiator` and `send_source` stay unset, and no `x-cursor-timezone` header is
            // sent: that is what the desktop (1.9.0) does for a message typed into its
            // composer (ground truth §4.3).
            ..Default::default()
        };
        let opts = CallOpts {
            timeout: Some(Duration::from_secs(20)),
            ..CallOpts::default()
        };
        let body = req.encode_to_vec();
        let raw = self
            .session
            .unary_raw(
                pb::grok_bot_service::SEND_GROK_BOT_USER_MESSAGE,
                &mut body.as_slice(),
                &opts,
                &mut Default::default(),
            )
            .await?;
        let resp = pb::SendGrokBotUserMessageResponse::decode(raw.as_slice())
            .map_err(|_| Error::Protocol(ProtocolError::BadProto))?;
        // Delivery 1, 2 and 3 mean accepted; 4 is a refusal with a message.
        if resp.delivery == pb::GrokBotUserMessageDelivery::Refused as i32 {
            let message = resp.refusal.map(|r| r.message).unwrap_or_default();
            return Ok(SendOutcome::Refused {
                message_id: message_id.into(),
                message,
            });
        }
        Ok(SendOutcome::Accepted {
            message_id: message_id.into(),
            duplicate: resp.delivery == pb::GrokBotUserMessageDelivery::Duplicate as i32,
        })
    }

    /// `GetGrokBotSendStatus`: what became of a send whose answer was lost.
    pub async fn send_status(
        &self,
        chat: &ChatRef,
        message_id: &str,
    ) -> Result<pb::GetGrokBotSendStatusResponse> {
        let req = pb::GetGrokBotSendStatusRequest {
            agent_id: chat.agent_id.clone(),
            message_id: message_id.into(),
            session_id: chat.session_id.clone(),
            ..Default::default()
        };
        self.session
            .unary(
                pb::grok_bot_service::GET_GROK_BOT_SEND_STATUS,
                &req,
                LIST_TIMEOUT,
            )
            .await
    }

    /// Marks a chat as read.
    pub async fn mark_read(&self, agent_id: &str) -> Result<()> {
        let req = pb::SetGrokBotAgentClientStateRequest {
            agent_id: agent_id.into(),
            mark_read: Some(true),
            ..Default::default()
        };
        let _: pb::SetGrokBotAgentClientStateResponse = self
            .session
            .unary(
                pb::grok_bot_service::SET_GROK_BOT_AGENT_CLIENT_STATE,
                &req,
                LIST_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    /// Stops the bot's current run. Returns whether one was active.
    pub async fn interrupt(&self, chat: &ChatRef) -> Result<bool> {
        let req = pb::InterruptGrokBotAgentRunRequest {
            agent_id: chat.agent_id.clone(),
            reason: "user_interrupt".into(),
            session_id: (!chat.session_id.is_empty()).then(|| chat.session_id.clone()),
        };
        let resp: pb::InterruptGrokBotAgentRunResponse = self
            .session
            .unary(
                pb::grok_bot_service::INTERRUPT_GROK_BOT_AGENT_RUN,
                &req,
                LIST_TIMEOUT,
            )
            .await?;
        Ok(resp.had_active_run)
    }

    /// Starts a new conversation (watchers get [`ChatUpdate::Cleared`]).
    pub async fn start_fresh(&self, chat: &ChatRef) -> Result<()> {
        let req = pb::StartFreshGrokBotConversationRequest {
            agent_id: chat.agent_id.clone(),
            session_id: (!chat.session_id.is_empty()).then(|| chat.session_id.clone()),
        };
        let _: pb::StartFreshGrokBotConversationResponse = self
            .session
            .unary(
                pb::grok_bot_service::START_FRESH_GROK_BOT_CONVERSATION,
                &req,
                LIST_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    /// Opens a transcript watch for one chat, continuing after `page` (or replaying the chat if
    /// `None`). It costs one more long-lived connection: open it while a chat is on screen and
    /// drop it when the user leaves (or during a voice call).
    ///
    /// The stream also carries the state of every bot of the account
    /// ([`ChatUpdate::Agent`]), beginning with a snapshot: unread counts, previews, who is
    /// typing.
    pub fn watch(
        &self,
        chat: ChatRef,
        page: Option<&Page>,
        config: WatchConfig,
    ) -> TranscriptWatch<'s, 'a, C, T> {
        self.watch_at(
            Some(chat),
            page.map_or(0, |p| p.generation),
            page.map_or(0, Page::max_updated_seq),
            config,
        )
    }

    /// As [`Chats::watch`], continuing from a remembered position ([`TranscriptWatch::cursor`]
    /// and [`TranscriptWatch::generation`] of an earlier watch of this chat) instead of a page.
    pub fn watch_from(
        &self,
        chat: ChatRef,
        generation: u32,
        cursor: u64,
        config: WatchConfig,
    ) -> TranscriptWatch<'s, 'a, C, T> {
        self.watch_at(Some(chat), generation, cursor, config)
    }

    /// Opens a transcript watch **without a chat**: what the desktop opens first
    /// (`include_unlisted_agents`, no cursor). It reports only [`ChatUpdate::Agent`] — a
    /// snapshot of every bot's live and per-user state right after [`ChatUpdate::Connected`],
    /// then changes — and the connection events. This is where the bots list gets its unread
    /// marks, previews and "typing" from.
    pub fn watch_roster(&self, config: WatchConfig) -> TranscriptWatch<'s, 'a, C, T> {
        self.watch_at(None, 0, 0, config)
    }

    fn watch_at(
        &self,
        chat: Option<ChatRef>,
        generation: u32,
        cursor: u64,
        config: WatchConfig,
    ) -> TranscriptWatch<'s, 'a, C, T> {
        let pool = self.session.pool();
        TranscriptWatch {
            session: self.session,
            conn: HttpConn::new(
                pool.connector(),
                pool.origin().clone(),
                ConnRole::ChatWatch,
                config.conn,
            ),
            chat,
            generation,
            cursor,
            config,
            open: false,
            failures: 0,
            last_dial: None,
            token_seq: 0,
            busy: false,
        }
    }
}

/// One change of a watched chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatUpdate {
    /// The stream is (again) connected.
    Connected,
    /// A new row, or a new version of a row (same `seq`): a streaming reply grows this way.
    Row(Row),
    RowDeleted {
        seq: u64,
    },
    /// The text of the reply being written, so far (cut to the row text cap). `withdrawn`: the
    /// preview is void, the final row follows or the turn failed.
    Preview {
        entry_id: String,
        text: String,
        truncated: bool,
        withdrawn: bool,
    },
    /// The conversation was cleared: drop all rows.
    Cleared {
        generation: u32,
    },
    /// The cursor is too old to continue from: reload the last page and call
    /// [`TranscriptWatch::resync`].
    Resync,
    /// The watched chat's bot started or stopped working / composing. (The same change is
    /// also reported, with more detail and for every bot, as [`ChatUpdate::Agent`].)
    BotState {
        running: bool,
        composing: bool,
    },
    /// Live or per-user state of one bot of the account, whichever chat is watched: first a
    /// snapshot of all bots (right after [`ChatUpdate::Connected`]), then changes. The roster's
    /// unread marks, previews and status lines come from here.
    Agent(AgentUpdate),
    /// The bot's turn failed (usage limit, timeout, ...).
    TurnFailed {
        code: i32,
        summary: String,
    },
    /// The stream was lost; the next call dials again after `delay_ms`.
    Reconnecting {
        delay_ms: u64,
    },
}

/// Settings of a [`TranscriptWatch`].
#[derive(Debug, Clone, Copy)]
pub struct WatchConfig {
    /// The server is asked to leave out row bodies larger than this (they arrive as
    /// [`RowBody::Omitted`]).
    pub inline_body_max_bytes: u32,
    pub rows: RowLimits,
    /// Bytes kept of a bot's last-message preview ([`ClientState::last_message_preview`]).
    pub preview_text: usize,
    /// No frame for this long: the stream is dead (the server sends heartbeats).
    pub stall: Duration,
    /// Redial backoff: first value and cap.
    pub backoff: (Duration, Duration),
    /// Buffers of the stream's connection.
    pub conn: ConnConfig,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            inline_body_max_bytes: 8192,
            rows: RowLimits::default(),
            preview_text: 160,
            stall: Duration::from_secs(60),
            backoff: (Duration::from_secs(1), Duration::from_secs(30)),
            conn: ConnConfig {
                rx_buf: 2048,
                tx_buf: 2048,
                ..ConnConfig::default()
            },
        }
    }
}

/// The `WatchGrokBotTranscripts` stream of one chat, with reconnects. Call
/// [`TranscriptWatch::next`] in a loop; each call handles one frame of the stream and reports
/// what changed.
pub struct TranscriptWatch<'s, 'a, C: Connector, T: TokenStore> {
    session: &'s Session<'a, C, T>,
    conn: HttpConn<'a, C>,
    /// `None`: a roster watch (no cursor).
    chat: Option<ChatRef>,
    generation: u32,
    cursor: u64,
    config: WatchConfig,
    open: bool,
    failures: u32,
    last_dial: Option<Instant>,
    /// Sequence number of the access token the stream was opened with.
    token_seq: u32,
    /// A call of `next` is in a part that cannot be resumed (dialling, or inside a frame). Still
    /// set at the start of a call: the previous one was dropped there.
    busy: bool,
}

impl<C: Connector, T: TokenStore> TranscriptWatch<'_, '_, C, T> {
    /// The highest `updated_seq` applied so far.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// Restarts the stream after `page` (the answer to [`ChatUpdate::Resync`]).
    pub fn resync(&mut self, page: &Page) {
        self.generation = page.generation;
        self.cursor = page.max_updated_seq();
        self.close();
    }

    /// Closes the stream's connection; the next [`TranscriptWatch::next`] dials again.
    pub fn close(&mut self) {
        self.conn.close();
        self.open = false;
    }

    async fn dial(&mut self, headers: (crate::connect::UserHeaders, u32)) -> Result<()> {
        let req = pb::WatchGrokBotTranscriptsRequest {
            cursors: self
                .chat
                .iter()
                .map(|chat| pb::GrokBotTranscriptCursor {
                    agent_id: chat.agent_id.clone(),
                    generation: self.generation,
                    after_updated_seq: self.cursor,
                    session_id: chat.session_id.clone(),
                })
                .collect(),
            include_unlisted_agents: Some(true),
            inline_body_max_bytes: self.config.inline_body_max_bytes,
            accept_reply_previews: Some(true),
        };
        let path = pb::grok_bot_service::WATCH_GROK_BOT_TRANSCRIPTS;
        self.token_seq = headers.1;
        self.session
            .rpc()
            .open_stream(
                &mut self.conn,
                &Auth::User(&headers.0),
                path,
                &req,
                WATCH_CONNECT_TIMEOUT,
            )
            .await
    }

    /// Waits for the next frame of the stream and calls `on_update` for every change it
    /// carries (none for a heartbeat). Connection trouble is handled inside: the call reports
    /// [`ChatUpdate::Reconnecting`], and the following call dials again after the backoff,
    /// continuing from the cursor. Only the loss of the session is an error (or an access
    /// token that the server keeps rejecting although it was just refreshed).
    ///
    /// **Keep the returned future until it completes.** Opening the stream can take many
    /// seconds (the server answers nothing before its first frame, see
    /// [`WATCH_CONNECT_TIMEOUT`]), and a call that is dropped while it dials or while it reads
    /// a frame cannot be resumed: the next call closes the connection, counts a failed attempt
    /// (so the redial waits for the backoff) and reports [`ChatUpdate::Reconnecting`]. A caller
    /// that polls with a short timeout around `next` would therefore never get connected to a
    /// slow server. Dropping the future while it only waits for the next frame is harmless.
    /// To stop watching, drop the whole [`TranscriptWatch`] (or call
    /// [`TranscriptWatch::close`]).
    pub async fn next(&mut self, mut on_update: impl FnMut(ChatUpdate)) -> Result<()> {
        if core::mem::replace(&mut self.busy, false) {
            // The previous call was abandoned half-way: what is on the connection (a request
            // without its answer, or part of a frame) cannot be continued.
            log::info!("transcript watch: the previous call was dropped half-way; reconnecting");
            self.failed(&Error::Cancelled, &mut on_update);
            return Ok(());
        }
        if !self.open {
            if let Some(at) = self.last_dial {
                // Rate limit: never dial more often than the backoff allows.
                let (first, cap) = self.config.backoff;
                let mut delay = first;
                for _ in 1..self.failures.min(16) {
                    delay = (delay * 2).min(cap);
                }
                if self.failures > 0 {
                    Timer::at(at + delay).await;
                }
            }
            self.last_dial = Some(Instant::now());
            // Without a usable token there is nothing to dial with: that is the caller's call.
            let headers = match self.session.user_headers_for_stream().await {
                Ok(h) => Ok(h),
                Err(e) if e.needs_login() || e.is_code(Code::Unauthenticated) => return Err(e),
                Err(e) => Err(e),
            };
            let dialled = match headers {
                Ok(h) => {
                    self.busy = true;
                    let dialled = self.dial(h).await;
                    self.busy = false;
                    dialled
                }
                Err(e) => Err(e),
            };
            match dialled {
                Ok(()) => self.open = true,
                Err(e) => {
                    log::info!("transcript watch could not connect: {e}");
                    self.failed(&e, &mut on_update);
                    return Ok(());
                }
            }
        }
        // Waiting for a frame can be abandoned (nothing is consumed); reading one cannot.
        let stall = self.config.stall;
        let read = with_timeout(stall, async {
            self.conn.fill().await?;
            self.busy = true;
            let more = self.frame(&mut on_update).await;
            self.busy = false;
            more
        })
        .await;
        // A frame cut off by the stall timeout leaves nothing to resume either.
        self.busy = false;
        match read {
            Ok(Ok(true)) => {}
            // The server ended the stream at its lifetime: dial again at once.
            Ok(Ok(false)) => self.close(),
            Ok(Err(e)) => {
                log::info!("transcript watch failed: {e}");
                self.failed(&e, &mut on_update);
            }
            Err(_) => {
                log::info!("transcript watch stalled");
                self.failed(&Error::Timeout, &mut on_update);
            }
        }
        Ok(())
    }

    fn failed(&mut self, error: &Error, on_update: &mut impl FnMut(ChatUpdate)) {
        if error.is_code(Code::Unauthenticated) {
            // The next dial refreshes the token first (a stream may be refused in its head or
            // in its trailer).
            self.session.note_rejected(self.token_seq);
        }
        self.close();
        self.failures += 1;
        let (first, cap) = self.config.backoff;
        let mut delay = first;
        for _ in 1..self.failures.min(16) {
            delay = (delay * 2).min(cap);
        }
        on_update(ChatUpdate::Reconnecting {
            delay_ms: delay.as_millis(),
        });
    }

    /// Reads one envelope. `Ok(false)`: the stream ended cleanly.
    async fn frame(&mut self, on_update: &mut impl FnMut(ChatUpdate)) -> Result<bool> {
        let head = connect::next_envelope(&mut self.conn).await?;
        if head.is_end() {
            connect::read_end(&mut self.conn, head.len).await?;
            return Ok(false);
        }
        let limits = self.config.rows;
        let mine = |agent: &str, session: &str, chat: &Option<ChatRef>| {
            chat.as_ref()
                .is_some_and(|chat| agent == chat.agent_id && session == chat.session_id)
        };
        let my_agent = self
            .chat
            .as_ref()
            .map(|chat| chat.agent_id.clone())
            .unwrap_or_default();
        let watching = self.chat.is_some();
        let mut payload = Take::new(&mut self.conn, u64::from(head.len));
        let mut r = PbReader::new(&mut payload);
        let mut max_seen = self.cursor;
        while let Some(tag) = r.tag(None).await? {
            if tag.wire != Wire::Len {
                r.skip(tag.wire, None).await?;
                continue;
            }
            let end = r.enter(None).await?;
            match tag.field {
                // connected
                1 => {
                    r.skip_to(end).await?;
                    self.failures = 0;
                    on_update(ChatUpdate::Connected);
                }
                // rows
                2 => {
                    let (mut agent, mut session, mut generation) =
                        (String::new(), String::new(), 0u32);
                    // agent_id and generation precede the entries on the wire; rows of other
                    // chats (none are asked for) would be dropped by the check below.
                    while let Some(tag) = r.tag(Some(end)).await? {
                        match (tag.field, tag.wire) {
                            (1, Wire::Len) => agent = small(&mut r, end).await?,
                            (2, Wire::Varint) => generation = r.varint().await? as u32,
                            (3, Wire::Len) => {
                                let entry_end = r.enter(Some(end)).await?;
                                let row = parse_entry(&mut r, entry_end, &limits).await?;
                                if watching && agent == my_agent {
                                    max_seen = max_seen.max(row.updated_seq);
                                    on_update(ChatUpdate::Row(row));
                                }
                            }
                            (4, Wire::Len) => {
                                let del_end = r.enter(Some(end)).await?;
                                let (mut seq, mut updated) = (0u64, 0u64);
                                while let Some(tag) = r.tag(Some(del_end)).await? {
                                    match (tag.field, tag.wire) {
                                        (1, Wire::Varint) => seq = r.varint().await?,
                                        (2, Wire::Varint) => updated = r.varint().await?,
                                        (_, wire) => r.skip(wire, Some(del_end)).await?,
                                    }
                                }
                                if watching && agent == my_agent {
                                    max_seen = max_seen.max(updated);
                                    on_update(ChatUpdate::RowDeleted { seq });
                                }
                            }
                            (6, Wire::Len) => session = small(&mut r, end).await?,
                            (_, wire) => r.skip(wire, Some(end)).await?,
                        }
                    }
                    let _ = session;
                    if watching && agent == my_agent && generation != 0 {
                        self.generation = generation;
                    }
                }
                // cleared {agent_id=1, new_generation=2, session_id=3}
                3 | 4 => {
                    let (mut agent, mut session, mut generation) =
                        (String::new(), String::new(), 0u32);
                    while let Some(tag) = r.tag(Some(end)).await? {
                        match (tag.field, tag.wire) {
                            (1, Wire::Len) => agent = small(&mut r, end).await?,
                            (2, Wire::Varint) => generation = r.varint().await? as u32,
                            (3, Wire::Len) => session = small(&mut r, end).await?,
                            (_, wire) => r.skip(wire, Some(end)).await?,
                        }
                    }
                    if mine(&agent, &session, &self.chat) {
                        if tag.field == 3 {
                            self.generation = generation;
                            self.cursor = 0;
                            max_seen = 0;
                            on_update(ChatUpdate::Cleared { generation });
                        } else {
                            // cursor_too_old: the caller re-lists and resyncs.
                            self.cursor = 0;
                            max_seen = 0;
                            on_update(ChatUpdate::Resync);
                        }
                    }
                }
                // agent_state {live repeated = 1 {agent_id=1, is_running=2, is_composing_message=3,
                // activity=5, session_id=11}, snapshot = 2, client repeated = 3 {agent_id=1,
                // unread_count=3, last_activity_at_ms=4, last_message_preview=8, ...}}
                6 => {
                    while let Some(tag) = r.tag(Some(end)).await? {
                        match (tag.field, tag.wire) {
                            (1, Wire::Len) => {
                                let live_end = r.enter(Some(end)).await?;
                                let (agent_id, live) = parse_live(&mut r, live_end).await?;
                                if watching && agent_id == my_agent {
                                    on_update(ChatUpdate::BotState {
                                        running: live.is_running,
                                        composing: live.is_composing,
                                    });
                                }
                                on_update(ChatUpdate::Agent(AgentUpdate {
                                    agent_id,
                                    live: Some(live),
                                    client: None,
                                }));
                            }
                            (3, Wire::Len) => {
                                let client_end = r.enter(Some(end)).await?;
                                let (agent_id, client) =
                                    parse_client(&mut r, client_end, self.config.preview_text)
                                        .await?;
                                on_update(ChatUpdate::Agent(AgentUpdate {
                                    agent_id,
                                    live: None,
                                    client: Some(client),
                                }));
                            }
                            (_, wire) => r.skip(wire, Some(end)).await?,
                        }
                    }
                }
                // turn_failed {agent_id=1, session_id=2, code=4, summary=5}
                9 => {
                    let (mut agent, mut session, mut code, mut summary) =
                        (String::new(), String::new(), 0i32, String::new());
                    while let Some(tag) = r.tag(Some(end)).await? {
                        match (tag.field, tag.wire) {
                            (1, Wire::Len) => agent = small(&mut r, end).await?,
                            (2, Wire::Len) => session = small(&mut r, end).await?,
                            (4, Wire::Varint) => code = r.varint().await? as i32,
                            (5, Wire::Len) => summary = r.string_prefix(Some(end), 200).await?.0,
                            (_, wire) => r.skip(wire, Some(end)).await?,
                        }
                    }
                    if mine(&agent, &session, &self.chat) {
                        on_update(ChatUpdate::TurnFailed { code, summary });
                    }
                }
                // reply_preview {agent_id=1, session_id=2, entry_id=3, text=5, withdrawn=6}
                14 => {
                    let (mut agent, mut session, mut entry_id) =
                        (String::new(), String::new(), String::new());
                    let (mut text, mut truncated, mut withdrawn) = (String::new(), false, false);
                    while let Some(tag) = r.tag(Some(end)).await? {
                        match (tag.field, tag.wire) {
                            (1, Wire::Len) => agent = small(&mut r, end).await?,
                            (2, Wire::Len) => session = small(&mut r, end).await?,
                            (3, Wire::Len) => entry_id = small(&mut r, end).await?,
                            (5, Wire::Len) => {
                                (text, truncated) =
                                    r.string_prefix(Some(end), limits.max_text).await?
                            }
                            (6, Wire::Varint) => withdrawn = r.boolean().await?,
                            (_, wire) => r.skip(wire, Some(end)).await?,
                        }
                    }
                    if mine(&agent, &session, &self.chat) {
                        on_update(ChatUpdate::Preview {
                            entry_id,
                            text,
                            truncated,
                            withdrawn,
                        });
                    }
                }
                // heartbeat and everything this client does not show
                _ => r.skip_to(end).await?,
            }
        }
        self.cursor = max_seen;
        Ok(true)
    }
}

/// A bounded view model of one chat for a small screen: at most `capacity` rows (the newest
/// ones), the reply being written, and whether the bot is busy. Feed it pages and watch
/// updates; ask [`ChatWindow::older_cursor`] when the user scrolls up.
#[derive(Debug, Clone, Default)]
pub struct ChatWindow {
    capacity: usize,
    rows: Vec<Row>,
    /// Text of the reply being written (from previews), if any.
    pub preview: Option<String>,
    pub bot_running: bool,
    pub generation: u32,
    /// Where the next older page starts; `None` = the oldest row is loaded.
    older: Option<u64>,
    /// Set by [`ChatUpdate::Resync`]: reload the newest page.
    pub needs_reload: bool,
    pub connected: bool,
}

impl ChatWindow {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            ..Self::default()
        }
    }

    /// The rows on screen, oldest first: what the desktop draws. Empty streaming placeholders
    /// and `tool-call` rows are left out ([`Row::is_hidden`]).
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().filter(|r| !r.is_hidden())
    }

    /// Every row held, the hidden ones included.
    pub fn all_rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// `before_seq` for loading the page above the window, if there is one.
    pub fn older_cursor(&self) -> Option<u64> {
        self.older
    }

    /// Replaces the window by the newest page.
    pub fn load(&mut self, page: Page) {
        self.generation = page.generation;
        self.older = page.next_before_seq;
        self.rows = page.rows;
        self.needs_reload = false;
        self.trim_front();
    }

    /// Scrolls up: replaces the window by an older page (the caller keeps the position and
    /// loads the newest page again to return).
    pub fn load_older(&mut self, page: Page) {
        self.older = page.next_before_seq;
        self.rows = page.rows;
        self.trim_front();
    }

    fn trim_front(&mut self) {
        if self.rows.len() > self.capacity {
            let cut = self.rows.len() - self.capacity;
            // Rows above the window can be fetched again from here.
            self.older = self.rows.get(cut).map(|r| r.seq);
            self.rows.drain(..cut);
        }
    }

    /// Applies one watch update.
    pub fn apply(&mut self, update: ChatUpdate) {
        match update {
            ChatUpdate::Connected => self.connected = true,
            ChatUpdate::Reconnecting { .. } => self.connected = false,
            ChatUpdate::Row(row) => {
                if row.kind == crate::transcript::RowKind::Bot && !row.streaming {
                    // The final reply replaces its preview.
                    self.preview = None;
                }
                match self.rows.binary_search_by_key(&row.seq, |r| r.seq) {
                    Ok(at) => self.rows[at] = row,
                    Err(at) => {
                        // Rows older than the window belong to a page that is not loaded.
                        if at > 0 || self.rows.len() < self.capacity || self.older.is_none() {
                            self.rows.insert(at, row);
                            self.trim_front();
                        }
                    }
                }
            }
            ChatUpdate::RowDeleted { seq } => self.rows.retain(|r| r.seq != seq),
            ChatUpdate::Preview {
                text, withdrawn, ..
            } => self.preview = (!withdrawn).then_some(text),
            ChatUpdate::Cleared { generation } => {
                self.rows.clear();
                self.preview = None;
                self.older = None;
                self.generation = generation;
            }
            ChatUpdate::Resync => self.needs_reload = true,
            ChatUpdate::BotState { running, .. } => {
                self.bot_running = running;
                if !running {
                    self.preview = None;
                }
            }
            ChatUpdate::TurnFailed { .. } => {
                self.bot_running = false;
                self.preview = None;
            }
            // The roster's business.
            ChatUpdate::Agent(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pbstream::{put_bytes, put_str, put_tag, put_uint, put_varint};
    use crate::stream::SliceStream;
    use crate::testutil::block_on;

    #[test]
    fn bot_fields_are_read_and_bulky_ones_skipped() {
        let mut agent = Vec::new();
        put_str(&mut agent, 1, "row-id");
        put_str(&mut agent, 3, "Grok");
        put_str(&mut agent, 4, &"long description ".repeat(40));
        put_str(&mut agent, 6, "squircle");
        put_str(&mut agent, 7, "#3b82f6");
        put_uint(&mut agent, 8, 17);
        put_str(&mut agent, 9, "https://cdn.example/avatars/grok.png?v=17");
        put_str(&mut agent, 12, "bot_1");
        put_str(&mut agent, 13, "temporal");
        put_uint(&mut agent, 15, 1);
        put_uint(&mut agent, 17, 1);
        put_uint(&mut agent, 19, 1);
        put_tag(&mut agent, 26, 5);
        agent.extend_from_slice(&1.25f32.to_le_bytes());
        // Avatar animation data and other bulk the device has no use for.
        put_bytes(&mut agent, 30, &[7u8; 20_000]);
        put_str(&mut agent, 43, "Your main bot");
        put_tag(&mut agent, 47, 0);
        put_varint(&mut agent, 99);
        for piece in [1usize, 13, 4096] {
            let bot = block_on(async {
                let mut r = PbReader::new(SliceStream::pieces(&agent, piece));
                parse_bot(&mut r, agent.len() as u64, 32).await
            })
            .unwrap();
            assert_eq!(
                (
                    bot.agent_id.as_str(),
                    bot.name.as_str(),
                    bot.harness.as_str(),
                    bot.kind,
                    bot.visibility,
                    bot.viewer_is_owner
                ),
                ("bot_1", "Grok", "temporal", 1, 1, Some(true))
            );
            assert_eq!(
                (
                    bot.avatar_shape.as_str(),
                    bot.avatar_color.as_str(),
                    bot.avatar_version.as_str()
                ),
                ("squircle", "#3b82f6", "17")
            );
            assert_eq!(
                bot.avatar_url.as_deref(),
                Some("https://cdn.example/avatars/grok.png?v=17")
            );
            assert_eq!(
                (
                    bot.voice_speed,
                    bot.subtitle.as_str(),
                    bot.description.len()
                ),
                (Some(1.25), "Your main bot", 32)
            );
        }
    }

    #[test]
    fn status_line_follows_the_desktop() {
        assert_eq!(Activity::of(false, false, ""), Activity::Idle);
        assert_eq!(Activity::of(true, false, "thinking"), Activity::Working);
        assert_eq!(Activity::of(true, false, "tool"), Activity::Tool);
        // Composing wins: the desktop shows "Typing…" as soon as the reply is being written.
        assert_eq!(Activity::of(true, true, "tool"), Activity::Typing);
        assert_eq!(
            [
                Activity::Working,
                Activity::Tool,
                Activity::Typing,
                Activity::Idle
            ]
            .map(Activity::label),
            ["Putting it together", "Jotting it down", "Typing…", ""]
        );
        let status = BotStatus {
            is_running: true,
            activity: "tool Shell".into(),
            ..BotStatus::default()
        };
        assert_eq!(status.status_line(), Activity::Tool);
    }

    #[test]
    fn window_stays_bounded_and_ordered() {
        let row = |seq: u64, text: &str| Row {
            seq,
            updated_seq: seq,
            text: text.into(),
            kind: crate::transcript::RowKind::Bot,
            ..Row::default()
        };
        let mut window = ChatWindow::new(3);
        window.load(Page {
            rows: (1..=5).map(|i| row(i, "old")).collect(),
            generation: 1,
            next_before_seq: None,
        });
        assert_eq!(window.rows().map(|r| r.seq).collect::<Vec<_>>(), [3, 4, 5]);
        assert_eq!(window.older_cursor(), Some(3));
        window.apply(ChatUpdate::Row(row(6, "new")));
        window.apply(ChatUpdate::Row(row(5, "edited")));
        window.apply(ChatUpdate::Row(row(1, "too old to show")));
        assert_eq!(
            window
                .rows()
                .map(|r| (r.seq, r.text.as_str()))
                .collect::<Vec<_>>(),
            [(4, "old"), (5, "edited"), (6, "new")]
        );
        window.apply(ChatUpdate::Preview {
            entry_id: "e".into(),
            text: "typing".into(),
            truncated: false,
            withdrawn: false,
        });
        assert_eq!(window.preview.as_deref(), Some("typing"));
        window.apply(ChatUpdate::Row(row(7, "final")));
        assert_eq!(window.preview, None);
        window.apply(ChatUpdate::RowDeleted { seq: 6 });
        assert_eq!(window.len(), 2);
        window.apply(ChatUpdate::Cleared { generation: 2 });
        assert!(window.is_empty() && window.generation == 2 && window.older_cursor().is_none());
    }
}
