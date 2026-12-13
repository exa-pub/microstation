//! Bot skills (`docs/decisions/grok-service.md`): list, add, update and
//! remove the skills of one bot, an idempotent [`Skills::ensure_skill`], and the helpers for
//! the chat fallback ("Learn a new skill: …").
//!
//! Nothing here was verified against production. The answers of the write RPCs repeat the
//! bot's whole plugin listing (every skill with its content, megabytes in theory), so they are
//! never buffered: the response is walked as a stream and only the stored name is kept.
//!
//! Which bots get a skill, and whether the chat fallback is used after a refusal, is decided
//! by the caller.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use embassy_time::Duration;
use grokpb::aiserver::v1 as pb;
use grokpb::connect::Code;
use grokpb::{type_names, Message};

use crate::connect::CallOpts;
use crate::error::{Error, Result};
use crate::http::Connector;
use crate::json;
use crate::pbstream::{PbReader, Wire};
use crate::session::{Session, TokenStore};
use crate::stream::ByteStream;

/// The desktop's timeout for all skill RPCs.
const TIMEOUT: Duration = Duration::from_secs(30);

const NOT_SHARED: &str = "Share the bot with your team before managing its plugins.";
const NOT_OWNER: &str = "Only this bot's owner can manage its accounts before it is shared.";
const OTHER_ORG: &str = "This bot's saved logins and accounts belong to another organization. Switch to a team in that organization.";

/// A skill of a bot, as listed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Skill {
    /// The stored name: the key update and remove take.
    pub name: String,
    pub description: String,
    /// The first bytes of the `SKILL.md` text (up to the caller's cap).
    pub content: String,
    /// The content is longer than what was kept.
    pub content_truncated: bool,
    pub updated_at_ms: i64,
}

/// Why the server will not let this client manage a bot's skills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A private bot on an account without the "own skills" gate: `failed_precondition`,
    /// "Share the bot with your team before managing its plugins." The chat route remains.
    NotShared,
    /// `permission_denied`: only the owner (or a manager of a team bot) may.
    NotOwner,
    /// The bot belongs to another organisation than the selected team.
    WrongOrganization,
    /// The backend does not have the RPC.
    Unsupported,
}

/// What [`Skills::ensure_skill`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ensured {
    /// The skill is there with this version marker: nothing was written.
    Unchanged { name: String },
    /// An older version was replaced.
    Updated { name: String },
    /// The skill was created.
    Added { name: String },
    /// The bot's skills cannot be managed by RPC; `message` is the server's text. For
    /// [`Refusal::NotShared`] the station can fall back to asking the bot in chat
    /// ([`learn_skill_message`]).
    Refused { refusal: Refusal, message: String },
}

/// The refusal an error stands for, if it is one. The text may be the Connect message or sit in
/// an `ErrorDetails` detail (title or detail); the desktop compares the trimmed text with all.
pub fn refusal_of(error: &Error) -> Option<Refusal> {
    let Error::Rpc(e) = error else { return None };
    let details = e
        .detail::<pb::ErrorDetails>(type_names::ERROR_DETAILS)
        .and_then(|d| d.details);
    let texts = [
        Some(e.message.clone()),
        details.as_ref().map(|d| d.title.clone()),
        details.as_ref().map(|d| d.detail.clone()),
    ];
    let says = |want: &str| texts.iter().flatten().any(|t| t.trim() == want);
    match e.code {
        Code::FailedPrecondition if says(NOT_SHARED) => Some(Refusal::NotShared),
        Code::FailedPrecondition if says(OTHER_ORG) => Some(Refusal::WrongOrganization),
        Code::PermissionDenied => Some(Refusal::NotOwner),
        _ if says(NOT_OWNER) => Some(Refusal::NotOwner),
        Code::Unimplemented => Some(Refusal::Unsupported),
        _ => None,
    }
}

fn message_of(error: &Error) -> String {
    match error {
        Error::Rpc(e) => e.message.clone(),
        other => format!("{other}"),
    }
}

/// The name key the desktop uses to detect collisions: trimmed, lower-case, every run of other
/// characters replaced by one dash, no dash at the ends. Use names that are their own key
/// (`microstation-ab12`), so that any slug rule of the server leaves them unchanged.
pub fn name_key(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn yaml_json_string(out: &mut String, text: &str) {
    // JSON.stringify, with the characters the desktop escapes on top of it.
    let mut raw = Vec::new();
    json::string_into(&mut raw, text.trim());
    for c in String::from_utf8_lossy(&raw).chars() {
        if matches!(c, '\u{7f}'..='\u{84}' | '\u{86}'..='\u{9f}' | '\u{fffe}' | '\u{ffff}') {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
}

/// A description as it can stand between the front matter's quotes without an escape: `"`
/// becomes `“` / `”` (alternating), `\` becomes `/`, line breaks become spaces. Production
/// stores the description exactly as it stands between the outer quotes (an escaped quote came
/// back with its backslash; live, 2026-12), so nothing that needs escaping may be in it.
pub fn plain_description(description: &str) -> String {
    let mut open = true;
    description
        .trim()
        .chars()
        .map(|c| match c {
            '"' => {
                open = !open;
                if open {
                    '”'
                } else {
                    '“'
                }
            }
            '\\' => '/',
            '\r' | '\n' | '\t' => ' ',
            c => c,
        })
        .collect()
}

/// Builds the `SKILL.md` text the way the desktop does: front matter with JSON-quoted `name`
/// and (if not empty) `description` (made plain by [`plain_description`]), a blank line, the
/// body. `version_marker` (an HTML comment
/// such as `<!-- microstation-skill rev=7 ... -->`) becomes the last line; it is how
/// [`Skills::ensure_skill`] recognises its own version later.
pub fn skill_content(name: &str, description: &str, body: &str, version_marker: &str) -> String {
    let mut out = String::with_capacity(body.len() + description.len() + 96);
    out.push_str("---\nname: ");
    yaml_json_string(&mut out, name);
    out.push('\n');
    if !description.trim().is_empty() {
        out.push_str("description: ");
        // The description stays on one line and needs no escapes.
        yaml_json_string(&mut out, &plain_description(description));
        out.push('\n');
    }
    out.push_str("---\n\n");
    out.push_str(body.trim_start_matches('\n').trim_end());
    out.push('\n');
    if !version_marker.is_empty() {
        out.push('\n');
        out.push_str(version_marker.trim());
        out.push('\n');
    }
    out
}

/// The chat message that asks a bot to store the skill itself (the route the desktop offers
/// for bots whose skills it may not edit): the product's own draft prefix, then the text
/// between markers. Send it with `SendGrokBotUserMessage` (e.g. [`crate::chats::Chats::resend`]
/// with [`rich_text_doc`] as the short visible form) — only after the user agreed, since it
/// writes into their chat.
pub fn learn_skill_message(
    name: &str,
    description: &str,
    body: &str,
    version_marker: &str,
) -> String {
    let mut text = format!(
        "Learn a new skill: save the text between the markers as a skill named \"{name}\", exactly as written, without rewriting or shortening it. \
         If a skill with this name exists, replace it. Do not run anything on the computer now; just confirm in one sentence.\n\n\
         Description: {}\n\n-----BEGIN SKILL-----\n{}\n",
        description.replace(['\r', '\n'], " ").trim(),
        body.trim_start_matches('\n').trim_end()
    );
    if !version_marker.is_empty() {
        text.push('\n');
        text.push_str(version_marker.trim());
        text.push('\n');
    }
    text.push_str("-----END SKILL-----");
    text
}

/// `rich_text` of a message whose visible form is one paragraph of plain text.
pub fn rich_text_doc(visible: &str) -> String {
    let mut out = Vec::new();
    out.extend_from_slice(
        br#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"#,
    );
    json::string_into(&mut out, visible);
    out.extend_from_slice(b"}]}]}");
    String::from_utf8_lossy(&out).into_owned()
}

/// Streaming search of `needle` in a byte stream fed in pieces.
struct Finder<'n> {
    needle: &'n [u8],
    tail: Vec<u8>,
    found: bool,
}

impl<'n> Finder<'n> {
    fn new(needle: &'n str) -> Self {
        Self {
            needle: needle.as_bytes(),
            tail: Vec::new(),
            found: needle.is_empty(),
        }
    }

    fn feed(&mut self, data: &[u8]) {
        if self.found || self.needle.is_empty() {
            return;
        }
        // Keep at most needle-1 bytes of history: enough for a match across pieces.
        self.tail.extend_from_slice(data);
        if self
            .tail
            .windows(self.needle.len())
            .any(|w| w == self.needle)
        {
            self.found = true;
            self.tail.clear();
            return;
        }
        let keep = self.needle.len() - 1;
        if self.tail.len() > keep {
            let cut = self.tail.len() - keep;
            self.tail.drain(..cut);
        }
    }
}

/// Parses one `GrokBotAgentPluginSkill`. The content is kept up to `max_content` bytes and
/// searched for `marker` as it streams by.
async fn parse_skill<S: ByteStream>(
    r: &mut PbReader<S>,
    end: u64,
    max_content: usize,
    marker: &str,
) -> Result<(Skill, bool)> {
    let mut skill = Skill::default();
    let mut finder = Finder::new(marker);
    while let Some(tag) = r.tag(Some(end)).await? {
        match (tag.field, tag.wire) {
            (1, Wire::Len) => skill.name = r.string_prefix(Some(end), 256).await?.0,
            (2, Wire::Len) => skill.description = r.string_prefix(Some(end), 512).await?.0,
            (5, Wire::Len) => {
                let content_end = r.enter(Some(end)).await?;
                let mut kept: Vec<u8> = Vec::new();
                loop {
                    let piece = r.chunk(content_end).await?;
                    let n = piece.len();
                    if n == 0 {
                        break;
                    }
                    // The finder's own history is bounded; feed it in bounded steps too.
                    for part in piece.chunks(256) {
                        finder.feed(part);
                    }
                    let room = max_content.saturating_sub(kept.len());
                    kept.extend_from_slice(&piece[..n.min(room)]);
                    skill.content_truncated |= n > room;
                    r.advance(n);
                }
                skill.content = String::from_utf8_lossy(&kept).into_owned();
                if skill.content_truncated {
                    while skill.content.ends_with('\u{FFFD}') {
                        skill.content.pop();
                    }
                }
            }
            (8, Wire::Varint) => skill.updated_at_ms = r.varint().await? as i64,
            (_, wire) => r.skip(wire, Some(end)).await?,
        }
    }
    Ok((skill, finder.found && !marker.is_empty()))
}

/// The skills API of a [`Session`].
pub struct Skills<'s, 'a, C: Connector, T: TokenStore> {
    session: &'s Session<'a, C, T>,
}

impl<'s, 'a, C: Connector, T: TokenStore> Skills<'s, 'a, C, T> {
    pub fn new(session: &'s Session<'a, C, T>) -> Self {
        Self { session }
    }

    fn opts() -> CallOpts<'static> {
        CallOpts {
            timeout: Some(TIMEOUT),
            ..CallOpts::default()
        }
    }

    /// `ListGrokBotAgentBotSkills`: the bot's own skills, each content cut to `max_content`
    /// bytes. At most 250 entries (the product's limit per bot).
    pub async fn list(&self, agent_id: &str, max_content: usize) -> Result<Vec<Skill>> {
        let mut out = Vec::new();
        self.scan(agent_id, max_content, "", |skill, _| {
            if out.len() < 250 {
                out.push(skill);
            }
        })
        .await?;
        Ok(out)
    }

    /// Walks the listing, reporting each skill and whether its content holds `marker`.
    async fn scan(
        &self,
        agent_id: &str,
        max_content: usize,
        marker: &str,
        mut each: impl FnMut(Skill, bool),
    ) -> Result<()> {
        let req = pb::ListGrokBotAgentBotSkillsRequest {
            agent_id: agent_id.into(),
        };
        let mut lease = self
            .session
            .unary_open(
                pb::grok_bot_service::LIST_GROK_BOT_AGENT_BOT_SKILLS,
                &req,
                &Self::opts(),
            )
            .await?;
        let mut r = PbReader::new(&mut *lease);
        while let Some(tag) = r.tag(None).await? {
            if tag.field == 1 && tag.wire == Wire::Len {
                let end = r.enter(None).await?;
                let (skill, has_marker) = parse_skill(&mut r, end, max_content, marker).await?;
                each(skill, has_marker);
            } else {
                r.skip(tag.wire, None).await?;
            }
        }
        Ok(())
    }

    /// Sends a write RPC and drains its answer, keeping only `skill.name` (field 3, then 1).
    async fn write<Req: Message>(&self, path: &str, req: &Req) -> Result<String> {
        let mut lease = self.session.unary_open(path, req, &Self::opts()).await?;
        let mut r = PbReader::new(&mut *lease);
        let mut name = String::new();
        while let Some(tag) = r.tag(None).await? {
            if tag.field == 3 && tag.wire == Wire::Len {
                let end = r.enter(None).await?;
                while let Some(tag) = r.tag(Some(end)).await? {
                    if tag.field == 1 && tag.wire == Wire::Len {
                        name = r.string_prefix(Some(end), 256).await?.0;
                    } else {
                        r.skip(tag.wire, Some(end)).await?;
                    }
                }
            } else {
                r.skip(tag.wire, None).await?;
            }
        }
        Ok(name)
    }

    /// `AddGrokBotAgentSkill`. Returns the stored name (authoritative: the server may slug it).
    pub async fn add(&self, agent_id: &str, name: &str, content: &str) -> Result<String> {
        let req = pb::AddGrokBotAgentSkillRequest {
            agent_id: agent_id.into(),
            name: Some(name.into()),
            description: None,
            content: content.into(),
        };
        let stored = self
            .write(pb::grok_bot_service::ADD_GROK_BOT_AGENT_SKILL, &req)
            .await?;
        Ok(if stored.is_empty() {
            name.into()
        } else {
            stored
        })
    }

    /// `UpdateGrokBotAgentSkill`. With `expected_content` the server refuses (`aborted`) if the
    /// stored text differs.
    pub async fn update(
        &self,
        agent_id: &str,
        name: &str,
        content: &str,
        expected_content: Option<&str>,
    ) -> Result<String> {
        let req = pb::UpdateGrokBotAgentSkillRequest {
            agent_id: agent_id.into(),
            name: name.into(),
            description: None,
            content: content.into(),
            expected_content: expected_content.map(String::from),
            expected_description: None,
        };
        let stored = self
            .write(pb::grok_bot_service::UPDATE_GROK_BOT_AGENT_SKILL, &req)
            .await?;
        Ok(if stored.is_empty() {
            name.into()
        } else {
            stored
        })
    }

    /// `RemoveGrokBotAgentSkill`. `Ok(false)` if there was no such skill.
    pub async fn remove_skill(&self, agent_id: &str, name: &str) -> Result<bool> {
        let req = pb::RemoveGrokBotAgentSkillRequest {
            agent_id: agent_id.into(),
            name: name.into(),
        };
        match self
            .write(pb::grok_bot_service::REMOVE_GROK_BOT_AGENT_SKILL, &req)
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if e.is_code(Code::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Makes sure the bot has the skill `name` in the version identified by `version_marker`:
    ///
    /// 1. If the listing shows the skill with this marker, nothing is written.
    /// 2. Otherwise *update, then add*: `UpdateGrokBotAgentSkill`; if the server says the
    ///    skill does not exist, `AddGrokBotAgentSkill`; if that says it exists after all, one
    ///    more update. This never creates a duplicate, whatever the server does with names.
    ///
    /// What a server answers for a missing skill is not known for sure: `not_found`, and
    /// `failed_precondition` / `invalid_argument` that are not one of the known refusals, are
    /// all taken to mean "missing". Refusals come back as [`Ensured::Refused`], not as errors.
    pub async fn ensure_skill(
        &self,
        agent_id: &str,
        name: &str,
        description: &str,
        body: &str,
        version_marker: &str,
    ) -> Result<Ensured> {
        let content = skill_content(name, description, body, version_marker);
        // Step 1 is an optimisation; if the listing is unavailable the upsert still works.
        let mut current = false;
        let listed = self
            .scan(agent_id, 0, version_marker, |skill, has_marker| {
                current |= skill.name == name && has_marker
            })
            .await;
        match listed {
            Ok(()) if current => return Ok(Ensured::Unchanged { name: name.into() }),
            Ok(()) => {}
            Err(e) if e.needs_login() => return Err(e),
            Err(e) => {
                if let Some(
                    refusal @ (Refusal::NotShared | Refusal::NotOwner | Refusal::WrongOrganization),
                ) = refusal_of(&e)
                {
                    return Ok(Ensured::Refused {
                        refusal,
                        message: message_of(&e),
                    });
                }
                log::info!("skill listing unavailable ({e}); writing without it");
            }
        }
        let missing = |e: &Error| {
            refusal_of(e).is_none()
                && matches!(
                    e.code(),
                    Some(Code::NotFound | Code::FailedPrecondition | Code::InvalidArgument)
                )
        };
        let mut added = false;
        for _ in 0..2 {
            match self.update(agent_id, name, &content, None).await {
                Ok(stored) => {
                    return Ok(if added {
                        Ensured::Added { name: stored }
                    } else {
                        Ensured::Updated { name: stored }
                    })
                }
                Err(e) if missing(&e) => {}
                Err(e) => return refused_or(e),
            }
            match self.add(agent_id, name, &content).await {
                Ok(stored) => return Ok(Ensured::Added { name: stored }),
                // It appeared meanwhile: update it once more.
                Err(e) if matches!(e.code(), Some(Code::AlreadyExists | Code::Aborted)) => {
                    added = false
                }
                Err(e) => return refused_or(e),
            }
        }
        Err(Error::Rpc(crate::error::ConnectError::new(
            Code::Aborted,
            "the skill kept changing while it was written",
        )))
    }
}

fn refused_or(e: Error) -> Result<Ensured> {
    match refusal_of(&e) {
        Some(refusal) => Ok(Ensured::Refused {
            refusal,
            message: message_of(&e),
        }),
        None => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ConnectError;

    #[test]
    fn content_is_built_like_the_desktop_does() {
        let content = skill_content(
            "microstation-ab12",
            "Use before running anything on \"MicroStation\"\nsecond line",
            "\n\n# MicroStation\nbody\n\n",
            "<!-- microstation-skill rev=7 -->",
        );
        assert_eq!(
            content,
            "---\nname: \"microstation-ab12\"\ndescription: \"Use before running anything on “MicroStation” second line\"\n---\n\n# MicroStation\nbody\n\n<!-- microstation-skill rev=7 -->\n"
        );
        assert_eq!(
            skill_content("n", " ", "b", ""),
            "---\nname: \"n\"\n---\n\nb\n"
        );
        assert!(skill_content("a\u{80}b", "", "x", "").contains("\"a\\u0080b\""));
        // Nothing in a description needs an escape: production stores it as it stands.
        assert_eq!(plain_description(" a \"b\" c\\d\n\"e\" "), "a “b” c/d “e”");
    }

    #[test]
    fn name_keys() {
        assert_eq!(name_key("  Weekly Report!! "), "weekly-report");
        assert_eq!(name_key("microstation-ab12"), "microstation-ab12");
        assert_eq!(name_key("--A__b--"), "a-b");
        assert_eq!(name_key("???"), "");
    }

    #[test]
    fn chat_fallback_text() {
        let text = learn_skill_message(
            "microstation-ab12",
            "When to\nuse",
            "# Body\n",
            "<!-- rev=1 -->",
        );
        assert!(text.starts_with("Learn a new skill: save the text between the markers as a skill named \"microstation-ab12\""));
        assert!(text.contains("\n\nDescription: When to use\n\n-----BEGIN SKILL-----\n# Body\n\n<!-- rev=1 -->\n-----END SKILL-----"));
        assert_eq!(
            rich_text_doc("Learn a new skill: \"M5\""),
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Learn a new skill: \"M5\""}]}]}"#
        );
    }

    #[test]
    fn refusals_are_recognised_in_message_and_details() {
        let rpc = |code, message: &str| Error::Rpc(ConnectError::new(code, message));
        assert_eq!(
            refusal_of(&rpc(Code::FailedPrecondition, NOT_SHARED)),
            Some(Refusal::NotShared)
        );
        assert_eq!(
            refusal_of(&rpc(
                Code::FailedPrecondition,
                "  Share the bot with your team before managing its plugins. "
            )),
            Some(Refusal::NotShared)
        );
        assert_eq!(
            refusal_of(&rpc(Code::FailedPrecondition, OTHER_ORG)),
            Some(Refusal::WrongOrganization)
        );
        assert_eq!(
            refusal_of(&rpc(Code::PermissionDenied, NOT_OWNER)),
            Some(Refusal::NotOwner)
        );
        assert_eq!(
            refusal_of(&rpc(Code::Unimplemented, "")),
            Some(Refusal::Unsupported)
        );
        assert_eq!(
            refusal_of(&rpc(Code::FailedPrecondition, "no such skill")),
            None
        );
        assert_eq!(refusal_of(&rpc(Code::NotFound, "")), None);
        assert_eq!(refusal_of(&Error::Timeout), None);
        let detailed = ConnectError::new(Code::FailedPrecondition, "refused").with_detail(
            type_names::ERROR_DETAILS,
            &pb::ErrorDetails {
                error: 0,
                details: Some(pb::CustomErrorDetails {
                    title: String::new(),
                    detail: NOT_SHARED.into(),
                }),
                is_expected: None,
            },
        );
        assert_eq!(refusal_of(&Error::Rpc(detailed)), Some(Refusal::NotShared));
    }

    #[test]
    fn finder_matches_across_pieces() {
        let hay = b"some text <!-- m5 rev=7 --> more";
        for piece in 1..hay.len() {
            let mut f = Finder::new("<!-- m5 rev=7 -->");
            for chunk in hay.chunks(piece) {
                f.feed(chunk);
            }
            assert!(f.found, "piece {piece}");
            let mut f = Finder::new("<!-- m5 rev=8 -->");
            for chunk in hay.chunks(piece) {
                f.feed(chunk);
            }
            assert!(!f.found);
            assert!(f.tail.len() < 17);
        }
    }
}
