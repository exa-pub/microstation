//! Bot skills (`docs/decisions/grok-service.md`): the four
//! management RPCs of `GrokBotService` a client can call, with the uncertain server reactions
//! as switches.
//!
//! Nothing here was verified against production; every open choice is marked `ASSUMPTION`.
//! State: per bot an ordered list of skills, and a mode that plays the refusals.

use std::collections::BTreeMap;

use grokpb::aiserver::v1 as pb;
use grokpb::connect::{Code, ConnectError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::headers::check_profile_b;
use crate::http::{Ctx, RpcError, RpcResult};
use crate::Api;

/// The private-bot refusal, word for word (research §2.6).
pub const NOT_SHARED: &str = "Share the bot with your team before managing its plugins.";
pub const NOT_OWNER: &str = "Only this bot's owner can manage its accounts before it is shared.";

/// Whether a bot's skills can be managed by RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillsMode {
    #[default]
    Open,
    /// A private bot on an account without the gate: `failed_precondition` + [`NOT_SHARED`].
    RefusedPrivate,
    /// `permission_denied` + [`NOT_OWNER`].
    NotOwner,
}

/// The server reactions that were unknown when the emulator was written. The defaults are what
/// production did on 2026-12-09: updating a missing skill is `not_found`, adding an existing
/// name replaces the skill, removing a missing one is `not_found`, names are stored in key form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsSwitches {
    /// Update of a missing skill: `not_found` (default) or `failed_precondition`.
    pub update_missing: String,
    /// Add of an existing name: `replace` (default, as production), `already_exists` or
    /// `suffix` (stored as `<name>-2`).
    pub add_existing: String,
    /// Store names in key form (lower case, other characters as single dashes), as production.
    pub slug_names: bool,
    /// Remove of a missing skill: `not_found` (default) or `ok`.
    pub remove_missing: String,
    /// `ListGrokBotAgentBotSkills` answers `unimplemented` (an old backend).
    pub list_unimplemented: bool,
    /// Extra bytes in every write answer (a second plugin with a long description), to test
    /// that clients drain large answers instead of buffering them.
    pub pad_response_bytes: usize,
}

impl Default for SkillsSwitches {
    fn default() -> Self {
        Self { update_missing: "not_found".into(), add_existing: "replace".into(), slug_names: true, remove_missing: "not_found".into(), list_unimplemented: false, pad_response_bytes: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredSkill {
    pub name: String,
    pub description: String,
    pub content: String,
    pub added_at_ms: i64,
    pub updated_at_ms: i64,
    /// How many times it was written (1 = only added).
    pub writes: u32,
}

#[derive(Default)]
pub struct SkillsState {
    pub by_agent: BTreeMap<String, Vec<StoredSkill>>,
    pub modes: BTreeMap<String, SkillsMode>,
    pub switches: SkillsSwitches,
    /// Calls per RPC name, refused ones included.
    pub calls: BTreeMap<String, u32>,
}

/// `description` from the front matter of a SKILL.md text, as the desktop reads it back.
/// A name in key form: lower case, every run of other characters one dash, none at the ends.
fn name_key(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn front_matter_description(content: &str) -> String {
    let Some(rest) = content.strip_prefix("---\n") else { return String::new() };
    let Some(end) = rest.find("\n---") else { return String::new() };
    for line in rest[..end].lines() {
        if let Some(value) = line.strip_prefix("description:") {
            let value = value.trim();
            // Production keeps what stands between the outer quotes as it is: a description
            // with quotes inside comes back with their backslashes (live, 2026-12).
            let inner = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
            return inner.map_or_else(|| value.trim_matches('\'').to_owned(), str::to_owned);
        }
    }
    String::new()
}

fn skill_proto(s: &StoredSkill) -> pb::GrokBotAgentPluginSkill {
    pb::GrokBotAgentPluginSkill {
        name: s.name.clone(),
        description: s.description.clone(),
        source_path: format!("skills/{}/SKILL.md", s.name),
        source_url: None,
        content: Some(s.content.clone()),
        environments: Vec::new(),
        updated_at_ms: Some(s.updated_at_ms),
        last_used_at_ms: None,
        added: Some(pb::GrokBotAgentSkillAuthor { display_name: "You".into(), by_bot: false, at_ms: s.added_at_ms }),
        changed: (s.writes > 1).then(|| pb::GrokBotAgentSkillAuthor { display_name: "You".into(), by_bot: false, at_ms: s.updated_at_ms }),
    }
}

/// The listing every write answer repeats: the pseudo-plugin with the bot's own skills.
fn listing(state: &SkillsState, agent_id: &str) -> Vec<pb::GrokBotAgentPlugin> {
    let skills = state.by_agent.get(agent_id).map(|v| v.iter().map(skill_proto).collect()).unwrap_or_default();
    let mut plugins = Vec::new();
    if state.switches.pad_response_bytes > 0 {
        plugins.push(pb::GrokBotAgentPlugin {
            plugin_id: 1,
            name: "padding".into(),
            display_name: "Padding".into(),
            description: "x".repeat(state.switches.pad_response_bytes),
            skills: Vec::new(),
            is_bot_skills: false,
        });
    }
    plugins.push(pb::GrokBotAgentPlugin { plugin_id: 0, name: "bot-skills".into(), display_name: "Skills on this Bot".into(), description: String::new(), skills, is_bot_skills: true });
    plugins
}

/// Profile check, bookkeeping, the bot must exist, and the refusal modes.
fn enter(ctx: &Ctx, rpc: &str, agent_id: &str) -> RpcResult<()> {
    check_profile_b(ctx)?;
    let mut st = ctx.inner.st();
    *st.skills.calls.entry(rpc.to_owned()).or_default() += 1;
    if !st.chats.agents.iter().any(|a| a.agent.agent_id == agent_id) {
        return Err(RpcError::new(Code::NotFound, format!("no bot {agent_id:?}")));
    }
    match st.skills.modes.get(agent_id).copied().unwrap_or_default() {
        SkillsMode::Open => Ok(()),
        SkillsMode::RefusedPrivate => Err(ConnectError::new(Code::FailedPrecondition, NOT_SHARED).into()),
        SkillsMode::NotOwner => Err(ConnectError::new(Code::PermissionDenied, NOT_OWNER).into()),
    }
}

pub fn add(ctx: &Ctx, req: pb::AddGrokBotAgentSkillRequest) -> RpcResult<pb::AddGrokBotAgentSkillResponse> {
    enter(ctx, "add", &req.agent_id)?;
    if req.content.trim().is_empty() {
        return Err(RpcError::new(Code::InvalidArgument, "skill content is empty"));
    }
    let mut name = req.name.clone().unwrap_or_default().trim().to_owned();
    if name.is_empty() {
        ctx.violation("skills/name", "AddGrokBotAgentSkill without a name");
        return Err(RpcError::new(Code::InvalidArgument, "skill name is required"));
    }
    let now = ctx.inner.now_ms();
    let mut st = ctx.inner.st();
    let state = &mut st.skills;
    if state.switches.slug_names {
        name = name_key(&name);
        if name.is_empty() {
            return Err(RpcError::new(Code::InvalidArgument, "skill name is required"));
        }
    }
    let list = state.by_agent.entry(req.agent_id.clone()).or_default();
    if let Some(at) = list.iter().position(|s| s.name == name) {
        match state.switches.add_existing.as_str() {
            "suffix" => {
                let mut n = 2;
                while list.iter().any(|s| s.name == format!("{name}-{n}")) {
                    n += 1;
                }
                name = format!("{name}-{n}");
            }
            "already_exists" => return Err(RpcError::new(Code::AlreadyExists, format!("skill {name:?} already exists"))),
            // Production: the add is accepted and the skill replaced (live, 2026-12).
            _ => {
                let skill = &mut list[at];
                skill.description = req.description.clone().unwrap_or_else(|| front_matter_description(&req.content));
                skill.content = req.content;
                skill.updated_at_ms = now;
                skill.writes += 1;
                let stored = skill.clone();
                let plugins = listing(state, &req.agent_id);
                drop(st);
                ctx.inner.bump();
                return Ok(pb::AddGrokBotAgentSkillResponse { marketplace: None, plugins, skill: Some(skill_proto(&stored)) });
            }
        }
    }
    if list.len() >= 250 {
        return Err(RpcError::new(Code::ResourceExhausted, "a bot holds at most 250 skills"));
    }
    let description = req.description.clone().unwrap_or_else(|| front_matter_description(&req.content));
    let stored = StoredSkill { name, description, content: req.content, added_at_ms: now, updated_at_ms: now, writes: 1 };
    list.push(stored.clone());
    let plugins = listing(state, &req.agent_id);
    drop(st);
    ctx.inner.bump();
    Ok(pb::AddGrokBotAgentSkillResponse { marketplace: None, plugins, skill: Some(skill_proto(&stored)) })
}

pub fn update(ctx: &Ctx, req: pb::UpdateGrokBotAgentSkillRequest) -> RpcResult<pb::UpdateGrokBotAgentSkillResponse> {
    enter(ctx, "update", &req.agent_id)?;
    if req.content.trim().is_empty() {
        return Err(RpcError::new(Code::InvalidArgument, "skill content is empty"));
    }
    let now = ctx.inner.now_ms();
    let mut st = ctx.inner.st();
    let state = &mut st.skills;
    let found = state.by_agent.get_mut(&req.agent_id).and_then(|list| list.iter_mut().find(|s| s.name == req.name));
    let Some(skill) = found else {
        // ASSUMPTION: updating a missing skill is `not_found` (research T2).
        let code = if state.switches.update_missing == "failed_precondition" { Code::FailedPrecondition } else { Code::NotFound };
        return Err(RpcError::new(code, format!("no skill {:?}", req.name)));
    };
    if req.expected_content.as_ref().is_some_and(|e| *e != skill.content) {
        return Err(RpcError::new(Code::Aborted, "The skill changed since it was read."));
    }
    skill.description = req.description.clone().unwrap_or_else(|| front_matter_description(&req.content));
    skill.content = req.content;
    skill.updated_at_ms = now;
    skill.writes += 1;
    let stored = skill.clone();
    let plugins = listing(state, &req.agent_id);
    drop(st);
    ctx.inner.bump();
    Ok(pb::UpdateGrokBotAgentSkillResponse { marketplace: None, plugins, skill: Some(skill_proto(&stored)) })
}

pub fn remove(ctx: &Ctx, req: pb::RemoveGrokBotAgentSkillRequest) -> RpcResult<pb::RemoveGrokBotAgentSkillResponse> {
    enter(ctx, "remove", &req.agent_id)?;
    let mut st = ctx.inner.st();
    let state = &mut st.skills;
    let list = state.by_agent.entry(req.agent_id.clone()).or_default();
    let before = list.len();
    list.retain(|s| s.name != req.name);
    if list.len() == before && state.switches.remove_missing != "ok" {
        // ASSUMPTION: removing a missing skill is `not_found`.
        return Err(RpcError::new(Code::NotFound, format!("no skill {:?}", req.name)));
    }
    let plugins = listing(state, &req.agent_id);
    drop(st);
    ctx.inner.bump();
    Ok(pb::RemoveGrokBotAgentSkillResponse { marketplace: None, plugins })
}

pub fn list(ctx: &Ctx, req: pb::ListGrokBotAgentBotSkillsRequest) -> RpcResult<pb::ListGrokBotAgentBotSkillsResponse> {
    enter(ctx, "list", &req.agent_id)?;
    let st = ctx.inner.st();
    if st.skills.switches.list_unimplemented {
        return Err(RpcError::new(Code::Unimplemented, "unknown method ListGrokBotAgentBotSkills"));
    }
    let skills = st.skills.by_agent.get(&req.agent_id).map(|v| v.iter().map(skill_proto).collect()).unwrap_or_default();
    Ok(pb::ListGrokBotAgentBotSkillsResponse { skills, marks_reference_removals: false })
}

/// The control operations for skills.
impl Api {
    /// The skills stored for a bot, in the order they were added.
    pub fn skills(&self, agent_id: &str) -> Vec<StoredSkill> {
        self.inner.st().skills.by_agent.get(agent_id).cloned().unwrap_or_default()
    }

    /// Plays (or lifts) a refusal for one bot's skill RPCs.
    pub fn set_skills_mode(&self, agent_id: &str, mode: SkillsMode) {
        self.inner.st().skills.modes.insert(agent_id.to_owned(), mode);
    }

    /// Changes the switches for unobserved server reactions, e.g.
    /// `json!({"update_missing": "failed_precondition"})`.
    pub fn set_skills_switches(&self, patch: Value) -> Result<SkillsSwitches, String> {
        let mut st = self.inner.st();
        let mut value = serde_json::to_value(&st.skills.switches).map_err(|e| e.to_string())?;
        let (Some(target), Some(patch)) = (value.as_object_mut(), patch.as_object()) else {
            return Err("skills switches patch must be a JSON object".into());
        };
        for (k, v) in patch {
            target.insert(k.clone(), v.clone());
        }
        st.skills.switches = serde_json::from_value(value).map_err(|e| e.to_string())?;
        Ok(st.skills.switches.clone())
    }

    /// How often each skill RPC (`add`, `update`, `remove`, `list`) was called.
    pub fn skill_calls(&self) -> BTreeMap<String, u32> {
        self.inner.st().skills.calls.clone()
    }

    /// Everything about skills as JSON (control API).
    pub fn skills_json(&self, agent_id: Option<&str>) -> Value {
        let st = self.inner.st();
        let agents: BTreeMap<&String, &Vec<StoredSkill>> = st.skills.by_agent.iter().filter(|(a, _)| agent_id.is_none_or(|want| want == a.as_str())).collect();
        json!({"skills": agents, "modes": st.skills.modes, "switches": st.skills.switches, "calls": st.skills.calls})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_comes_from_the_front_matter() {
        // Kept as it stands between the outer quotes, as production does: escapes are not undone.
        assert_eq!(front_matter_description("---\nname: \"x\"\ndescription: \"When \\\"M5\\\" is used\"\n---\n\nbody"), "When \\\"M5\\\" is used");
        assert_eq!(front_matter_description("---\nname: x\ndescription: 'plain'\n---\n"), "plain");
        assert_eq!(front_matter_description("no front matter"), "");
        assert_eq!(front_matter_description("---\nname: x\n---\nbody"), "");
    }
}
