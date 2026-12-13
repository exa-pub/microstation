//! The roster: which bots exist, what the list shows for each, and their sessions.
//!
//! Membership (names, avatars, voices) comes from `ListGrokBotAgents`; the live part (unread,
//! preview, "typing") from the transcript watch's agent-state frames, as in the desktop app.
//! Only the bots on screen are kept in full; for the rest of a large account a few bytes each
//! remember activity and unread state, so that the right ones are shown and the unread total
//! is complete.

use alloc::string::String;
use alloc::vec::Vec;

use embassy_time::{Duration, Instant};
use grokclient::chats::{AgentUpdate, Bot, BotStatus, ClientState, LiveState};
use uimodel::BotItem;

/// State of a bot's picture avatar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Picture {
    /// The bot has no picture (or pictures are off, or the budget is used up).
    None,
    Wanted,
    Done,
    Failed(Instant),
}

/// A bot on screen.
pub(crate) struct BotRec {
    pub handle: u32,
    pub agent_id: String,
    pub name: String,
    pub preview: String,
    pub last_activity_ms: i64,
    pub unread: u16,
    pub live: LiveState,
    pub main: bool,
    pub avatar_shape: String,
    pub avatar_color: String,
    pub avatar_version: String,
    pub avatar_url: Option<String>,
    pub voice_id: Option<String>,
    pub voice_speed: Option<f32>,
    pub voice_language: Option<String>,
    /// The generated character was sent to the UI.
    pub(crate) announced: bool,
    pub picture: Picture,
}

/// How long the first list waits for the bots' statuses when it cannot be shown without
/// them (an account with more bots than fit on screen).
pub(crate) const STATUS_WAIT: Duration = Duration::from_millis(1500);

/// What is remembered of every bot of the account, shown or not.
#[derive(Clone, Copy, Default)]
pub(crate) struct Slim {
    pub(crate) id: u64,
    last_activity_ms: i64,
    pub(crate) unread: u16,
    hidden: bool,
    /// Part of the last `ListGrokBotAgents` answer.
    listed: bool,
    /// Listed but not shown on purpose (not server-run).
    excluded: bool,
    /// The `ListGrokBotAgents` answer that last named the bot.
    listing: u8,
}

/// What a status update means for the rest of the crate.
#[derive(Default)]
pub(crate) struct Effect {
    /// The list on screen changed.
    pub dirty: bool,
    /// A bot that is not shown should be: read the bots again.
    pub reload: bool,
    /// A shown bot got a new message.
    pub new_message: Option<u32>,
}

/// Where a bot stands in the list; smaller is further up: not the main bot, last activity
/// (newest first), the server's order.
type Rank = (bool, core::cmp::Reverse<i64>, usize);

/// A `ListGrokBotAgents` answer being taken in: the best bots so far.
pub(crate) struct Merge {
    best: Vec<(Rank, Bot)>,
    /// Bots that could be shown, kept or not.
    candidates: usize,
    order: usize,
}

#[derive(Default)]
pub(crate) struct Roster {
    pub bots: Vec<BotRec>,
    pub(crate) slim: Vec<Slim>,
    next_handle: u32,
    /// A list was loaded at least once.
    pub loaded: bool,
    pub(crate) main_agent_id: String,
    /// The bot whose chat is on screen: its messages are read as they arrive.
    pub open_bot: Option<u32>,
    sessions_bot: u32,
    sessions: Vec<String>,
    /// The server has no `ListGrokBotAgentSessions`.
    pub sessions_unavailable: bool,
    pub(crate) last_signature: u64,
    pub(crate) last_total: Option<u16>,
    pub needs_reload: bool,
    /// Messages to announce: handles of bots that got one.
    pub(crate) pending_news: Vec<u32>,
    /// A status (unread, activity) was seen for some bot.
    pub(crate) status_seen: bool,
    /// The shown bots were picked without knowing who was active last (an account with more
    /// bots than fit, read before the first status arrived): the list is held back until
    /// then, at most until this moment.
    pub(crate) provisional: Option<Instant>,
    /// A list the user asked for was held back.
    pub(crate) owed: bool,
    /// Counts the `ListGrokBotAgents` answers taken in.
    listing: u8,
    /// The shown bots are in the server's order because nothing was known about their
    /// activity when they were listed: put them in order once the statuses are there.
    unranked: bool,
    /// Previews of bots that are about to be shown (their status arrived while they were
    /// not): a few, by id.
    stash: Vec<(u64, String)>,
}

fn fnv(data: &[u8], mut hash: u64) -> u64 {
    for b in data {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

pub(crate) fn id_hash(agent_id: &str) -> u64 {
    fnv(agent_id.as_bytes(), FNV_START)
}

/// Whether two avatar URLs name the same stored picture: they are compared without their
/// query, which in production is a signature that differs in every listing.
fn same_object(a: Option<&str>, b: Option<&str>) -> bool {
    let object = |url: &str| -> usize { url.find(['?', '#']).unwrap_or(url.len()) };
    match (a, b) {
        (Some(a), Some(b)) => a[..object(a)] == b[..object(b)],
        (None, None) => true,
        _ => false,
    }
}

fn cut(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].into()
}

impl Roster {
    pub(crate) fn find(&self, handle: u32) -> Option<&BotRec> {
        self.bots.iter().find(|b| b.handle == handle)
    }

    pub(crate) fn find_mut(&mut self, handle: u32) -> Option<&mut BotRec> {
        self.bots.iter_mut().find(|b| b.handle == handle)
    }

    pub(crate) fn main_bot(&self) -> Option<u32> {
        self.bots
            .iter()
            .find(|b| b.main)
            .or(self.bots.first())
            .map(|b| b.handle)
    }

    fn slim_mut(&mut self, id: u64, room: usize) -> Option<&mut Slim> {
        match self.slim.iter().position(|s| s.id == id) {
            Some(at) => self.slim.get_mut(at),
            None if self.slim.len() < room => {
                self.slim.push(Slim {
                    id,
                    ..Slim::default()
                });
                self.slim.last_mut()
            }
            None => None,
        }
    }

    /// Unread messages over every listed bot, the one on screen excepted.
    pub(crate) fn unread_total(&self) -> u16 {
        let open = self
            .open_bot
            .and_then(|h| self.find(h))
            .map(|b| id_hash(&b.agent_id));
        let total: u32 = self
            .slim
            .iter()
            .filter(|s| s.listed && !s.excluded && !s.hidden && Some(s.id) != open)
            .map(|s| u32::from(s.unread))
            .sum();
        total.min(u32::from(u16::MAX)) as u16
    }

    /// Applies one agent-state entry of the transcript watch (or of the status RPC).
    pub(crate) fn apply(&mut self, update: &AgentUpdate, room: usize, preview: usize) -> Effect {
        let mut effect = Effect::default();
        let id = id_hash(&update.agent_id);
        let shown = self.bots.iter().position(|b| b.agent_id == update.agent_id);
        if let Some(client) = &update.client {
            self.status_seen = true;
            let unread = client.unread_count.min(u32::from(u16::MAX)) as u16;
            if let Some(slim) = self.slim_mut(id, room) {
                slim.unread = unread;
                slim.hidden = client.hidden_from_sidebar;
                if client.last_activity_at_ms > 0 {
                    slim.last_activity_ms = client.last_activity_at_ms;
                }
            }
            match shown {
                Some(at) => {
                    let is_open = self.open_bot == Some(self.bots[at].handle);
                    let bot = &mut self.bots[at];
                    if client.hidden_from_sidebar {
                        effect.reload = true;
                    }
                    if unread > bot.unread && !is_open {
                        effect.new_message = Some(bot.handle);
                    }
                    let preview = cut(&client.last_message_preview, preview);
                    effect.dirty |= bot.unread != unread || bot.preview != preview;
                    bot.unread = unread;
                    bot.preview = preview;
                    if client.last_activity_at_ms > 0 {
                        bot.last_activity_ms = client.last_activity_at_ms;
                    }
                }
                None => {
                    // A listed bot that is not on screen moved: it may belong there now.
                    let oldest_shown = self
                        .bots
                        .iter()
                        .filter(|b| !b.main)
                        .map(|b| b.last_activity_ms)
                        .min()
                        .unwrap_or(0);
                    let candidate = self.slim.iter().any(|s| {
                        s.id == id
                            && s.listed
                            && !s.excluded
                            && !s.hidden
                            && s.last_activity_ms > oldest_shown
                    });
                    effect.reload |= candidate;
                    if candidate {
                        self.stash.retain(|(other, _)| *other != id);
                        if self.stash.len() >= 8 {
                            self.stash.remove(0);
                        }
                        self.stash
                            .push((id, cut(&client.last_message_preview, preview)));
                    }
                }
            }
        }
        if let (Some(live), Some(at)) = (&update.live, shown) {
            let bot = &mut self.bots[at];
            let was = bot.live.is_running || bot.live.is_composing;
            let now = live.is_running || live.is_composing;
            effect.dirty |= was != now;
            bot.live = live.clone();
        }
        if let Some(handle) = effect.new_message {
            if !self.pending_news.contains(&handle) && self.pending_news.len() < 8 {
                self.pending_news.push(handle);
            }
        }
        self.needs_reload |= effect.reload;
        effect
    }

    /// Starts taking a fresh `ListGrokBotAgents` answer.
    pub(crate) fn merge_begin(&mut self, main_id: Option<String>) -> Merge {
        if let Some(main) = main_id.filter(|m| !m.is_empty()) {
            self.main_agent_id = main;
        }
        self.listing = self.listing.wrapping_add(1);
        Merge {
            best: Vec::new(),
            candidates: 0,
            order: 0,
        }
    }

    /// One bot of the answer, in the server's order. Only the best `shown` are kept: the main
    /// bot, then by last activity, then in the server's order — so the memory a refresh
    /// takes does not grow with the account.
    pub(crate) fn merge_bot(&mut self, merge: &mut Merge, bot: Bot, cfg: &crate::Config) {
        let order = merge.order;
        merge.order += 1;
        let room = cfg.scan_bots.max(cfg.shown_bots());
        let excluded = cfg.server_run_only && !bot.is_server_run();
        let id = id_hash(&bot.agent_id);
        let listing = self.listing;
        let (activity, hidden) = match self.slim_mut(id, room) {
            Some(slim) => {
                slim.listed = true;
                slim.excluded = excluded;
                slim.listing = listing;
                (slim.last_activity_ms, slim.hidden)
            }
            None => (0, false),
        };
        if excluded || hidden {
            return;
        }
        let main = if self.main_agent_id.is_empty() {
            bot.role == "main"
        } else {
            bot.agent_id == self.main_agent_id
        };
        merge.candidates += 1;
        // Smaller is better.
        let key = (!main, core::cmp::Reverse(activity), order);
        let at = merge.best.partition_point(|(k, _)| *k < key);
        if at < cfg.shown_bots() {
            merge.best.insert(at, (key, bot));
            merge.best.truncate(cfg.shown_bots());
        }
    }

    /// The answer is complete: the kept bots become the shown ones. Handles, live state and
    /// pictures of bots that stay are kept.
    pub(crate) fn merge_end(&mut self, merge: Merge, cfg: &crate::Config) {
        // Bots that left the account are forgotten.
        let listing = self.listing;
        self.slim.retain(|s| s.listed && s.listing == listing);
        let expects_status = cfg.live_roster || cfg.status_poll.is_some();
        self.provisional =
            (merge.candidates > cfg.shown_bots() && !self.status_seen && expects_status)
                .then(|| Instant::now() + STATUS_WAIT);
        let candidates = merge
            .best
            .into_iter()
            .map(|((not_main, activity, _), bot)| (!not_main, activity.0, bot));
        // Only one main bot.
        let mut main_seen = false;
        let mut old = core::mem::take(&mut self.bots);
        let mut pictures = 0usize;
        for (main, activity, bot) in candidates {
            let main = main && !core::mem::replace(&mut main_seen, true);
            let wants_picture = cfg.avatars.px > 0
                && bot.avatar_url.as_deref().is_some_and(|u| !u.is_empty())
                && pictures < cfg.avatars.max_pictures;
            pictures += usize::from(wants_picture);
            let kept = old
                .iter()
                .position(|b| b.agent_id == bot.agent_id)
                .map(|at| old.swap_remove(at));
            let rec = match kept {
                Some(mut rec) => {
                    let same_look = rec.avatar_shape == bot.avatar_shape
                        && rec.avatar_color == bot.avatar_color;
                    // Production hands out a freshly signed URL in every listing: the picture
                    // is the same as long as its version and the URL without its query are.
                    let same_picture = rec.avatar_version == bot.avatar_version
                        && same_object(rec.avatar_url.as_deref(), bot.avatar_url.as_deref());
                    rec.announced &= same_look;
                    rec.picture = match (wants_picture, rec.picture) {
                        (false, _) => {
                            // A picture that went away: back to the character.
                            rec.announced &= rec.picture != Picture::Done;
                            Picture::None
                        }
                        (true, state) if same_picture && state != Picture::None => state,
                        (true, _) => Picture::Wanted,
                    };
                    rec.name = bot.name;
                    rec.main = main;
                    rec.avatar_shape = bot.avatar_shape;
                    rec.avatar_color = bot.avatar_color;
                    rec.avatar_version = bot.avatar_version;
                    rec.avatar_url = bot.avatar_url;
                    rec.voice_id = bot.voice_id;
                    rec.voice_speed = bot.voice_speed;
                    rec.voice_language = bot.voice_language;
                    rec
                }
                None => {
                    self.next_handle += 1;
                    let id = id_hash(&bot.agent_id);
                    let preview = self
                        .stash
                        .iter()
                        .position(|(other, _)| *other == id)
                        .map(|at| self.stash.swap_remove(at).1)
                        .unwrap_or_default();
                    BotRec {
                        handle: self.next_handle,
                        agent_id: bot.agent_id,
                        name: bot.name,
                        preview,
                        last_activity_ms: activity,
                        unread: 0,
                        live: LiveState::default(),
                        main,
                        avatar_shape: bot.avatar_shape,
                        avatar_color: bot.avatar_color,
                        avatar_version: bot.avatar_version,
                        avatar_url: bot.avatar_url,
                        voice_id: bot.voice_id,
                        voice_speed: bot.voice_speed,
                        voice_language: bot.voice_language,
                        announced: false,
                        picture: if wants_picture {
                            Picture::Wanted
                        } else {
                            Picture::None
                        },
                    }
                }
            };
            self.bots.push(rec);
        }
        // Unread counts known from before the bot was shown.
        for i in 0..self.bots.len() {
            let id = id_hash(&self.bots[i].agent_id);
            if let Some(slim) = self.slim.iter().find(|s| s.id == id) {
                if self.bots[i].unread == 0 {
                    self.bots[i].unread = slim.unread;
                }
            }
        }
        if self.open_bot.is_some_and(|h| self.find(h).is_none()) {
            self.open_bot = None;
        }
        self.stash.clear();
        self.loaded = true;
        self.needs_reload = false;
        self.unranked = !self.status_seen;
    }

    /// Orders a list that was shown before any status was known, once: the main bot, then by
    /// last activity. (Later status changes do not move rows; the next list read does.)
    pub(crate) fn rank_late(&mut self) {
        if self.unranked && self.status_seen {
            self.unranked = false;
            self.bots
                .sort_by_key(|b| (!b.main, core::cmp::Reverse(b.last_activity_ms)));
        }
    }

    pub(crate) fn signature(&self, now_ms: Option<u64>) -> u64 {
        let _ = now_ms;
        let mut hash = FNV_START;
        for bot in &self.bots {
            hash = fnv(&bot.handle.to_le_bytes(), hash);
            hash = fnv(bot.name.as_bytes(), hash);
            hash = fnv(bot.preview.as_bytes(), hash);
            let unread = if self.open_bot == Some(bot.handle) {
                0
            } else {
                bot.unread
            };
            hash = fnv(&unread.to_le_bytes(), hash);
            hash = fnv(
                &[u8::from(bot.live.is_running || bot.live.is_composing)],
                hash,
            );
        }
        hash
    }

    pub(crate) fn items(&self, now_ms: Option<u64>) -> Vec<BotItem> {
        self.bots
            .iter()
            .map(|bot| BotItem {
                id: bot.handle,
                name: bot.name.clone(),
                preview: bot.preview.clone(),
                age_s: match (now_ms, bot.last_activity_ms) {
                    (Some(now), at) if at > 0 => {
                        Some(((now as i64 - at).max(0) / 1000).min(i64::from(u32::MAX)) as u32)
                    }
                    _ => None,
                },
                unread: if self.open_bot == Some(bot.handle) {
                    0
                } else {
                    bot.unread
                },
                running: bot.live.is_running || bot.live.is_composing,
                color: 0,
            })
            .collect()
    }

    /// The next picture to fetch: `(handle, agent id, version, url)`.
    pub(crate) fn next_picture(&self, retry: Duration) -> Option<(u32, String, String, String)> {
        let now = Instant::now();
        self.bots
            .iter()
            .find(|b| match b.picture {
                Picture::Wanted => true,
                Picture::Failed(at) => now.saturating_duration_since(at) >= retry,
                _ => false,
            })
            .and_then(|b| {
                Some((
                    b.handle,
                    b.agent_id.clone(),
                    b.avatar_version.clone(),
                    b.avatar_url.clone()?,
                ))
            })
    }

    /// Notes how the fetch of a picture ended, if the bot still has that picture.
    pub(crate) fn picture_done(&mut self, handle: u32, url: &str, ok: bool) -> bool {
        match self.find_mut(handle) {
            Some(bot) if same_object(bot.avatar_url.as_deref(), Some(url)) => {
                bot.picture = if ok {
                    Picture::Done
                } else {
                    Picture::Failed(Instant::now())
                };
                true
            }
            _ => false,
        }
    }

    // --- sessions -------------------------------------------------------------------------

    /// The handle of a session of `bot` (0 = the main session).
    pub(crate) fn session_handle(&mut self, bot: u32, session_id: &str) -> u32 {
        if session_id.is_empty() {
            return 0;
        }
        if self.sessions_bot != bot {
            self.sessions_bot = bot;
            self.sessions.clear();
        }
        match self.sessions.iter().position(|s| s == session_id) {
            Some(at) => at as u32 + 1,
            None => {
                self.sessions.push(session_id.into());
                self.sessions.len() as u32
            }
        }
    }

    /// The session id behind a handle; `None` if the handle is not one of `bot`'s.
    pub(crate) fn session_id(&self, bot: u32, handle: u32) -> Option<String> {
        if handle == 0 {
            return Some(String::new());
        }
        (self.sessions_bot == bot)
            .then(|| self.sessions.get(handle as usize - 1).cloned())
            .flatten()
    }
}

/// An entry of `ListGrokBotAgentStatuses` in the words of the transcript watch: live state
/// (running, composing, what it is doing) and per-user state (unread, preview) of one bot.
pub(crate) fn status_update(status: BotStatus) -> AgentUpdate {
    // `activity` is "<kind>" or "<kind> <tool>".
    let (kind, tool) = match status.activity.split_once(' ') {
        Some((kind, tool)) => (kind, tool),
        None => (status.activity.as_str(), ""),
    };
    AgentUpdate {
        live: Some(LiveState {
            is_running: status.is_running,
            is_composing: status.is_composing,
            activity_kind: kind.into(),
            activity_tool: tool.into(),
            ..LiveState::default()
        }),
        client: Some(ClientState {
            unread_count: status.unread_count,
            last_message_preview: status.last_message_preview,
            last_activity_at_ms: status.last_activity_at_ms,
            hidden_from_sidebar: status.hidden_from_sidebar,
        }),
        agent_id: status.agent_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    #[test]
    fn a_resigned_avatar_url_is_the_same_picture() {
        let a = Some("https://store.example/p/bot-1/avatar.png?X-Amz-Signature=aaaa");
        let b = Some("https://store.example/p/bot-1/avatar.png?X-Amz-Signature=bbbb");
        let other = Some("https://store.example/p/bot-2/avatar.png?X-Amz-Signature=aaaa");
        assert!(same_object(a, b));
        assert!(same_object(
            a,
            Some("https://store.example/p/bot-1/avatar.png")
        ));
        assert!(!same_object(a, other));
        assert!(!same_object(a, None));
        assert!(same_object(None, None));
    }

    fn bot(id: &str, harness: &str) -> Bot {
        Bot {
            agent_id: id.into(),
            name: format!("Bot {id}"),
            harness: harness.into(),
            ..Bot::default()
        }
    }

    fn merge(roster: &mut Roster, bots: Vec<Bot>, main: Option<String>, cfg: &crate::Config) {
        let mut merge = roster.merge_begin(main);
        for bot in bots {
            roster.merge_bot(&mut merge, bot, cfg);
        }
        roster.merge_end(merge, cfg);
    }

    fn client(id: &str, unread: u32, activity: i64, preview: &str) -> AgentUpdate {
        AgentUpdate {
            agent_id: id.into(),
            live: None,
            client: Some(ClientState {
                unread_count: unread,
                last_message_preview: preview.into(),
                last_activity_at_ms: activity,
                hidden_from_sidebar: false,
            }),
        }
    }

    #[test]
    fn the_main_bot_first_then_by_activity_with_stable_handles() {
        let cfg = crate::Config {
            max_bots: 3,
            ..crate::Config::default()
        };
        let mut roster = Roster::default();
        // Statuses first (a snapshot that arrives before the list).
        for (id, unread, at) in [
            ("a", 0, 10),
            ("b", 2, 50),
            ("c", 0, 30),
            ("d", 1, 40),
            ("box", 5, 99),
        ] {
            roster.apply(&client(id, unread, at, "p"), 16, 8);
        }
        let list = alloc::vec![
            bot("a", "temporal"),
            bot("b", "temporal"),
            bot("c", "temporal"),
            bot("d", "temporal"),
            bot("box", ""),
        ];
        merge(&mut roster, list, Some("c".into()), &cfg);
        let shown: Vec<&str> = roster.bots.iter().map(|b| b.agent_id.as_str()).collect();
        assert_eq!(
            shown,
            ["c", "b", "d"],
            "main, then newest activity; the box bot is not shown"
        );
        assert_eq!(
            roster.unread_total(),
            3,
            "all listed server-run bots count, shown or not"
        );
        assert!(roster.bots[0].main && !roster.bots[1].main);
        let handles: Vec<u32> = roster.bots.iter().map(|b| b.handle).collect();
        // A shown bot gets a message: dirty, announced once.
        let effect = roster.apply(&client("b", 3, 60, "new text"), 16, 8);
        assert!(effect.dirty && !effect.reload);
        assert_eq!(effect.new_message, Some(handles[1]));
        assert_eq!(roster.bots[1].preview, "new text");
        // A bot that is not shown becomes the most recent: the list must be read again.
        let effect = roster.apply(&client("a", 1, 70, "x"), 16, 8);
        assert!(effect.reload && roster.needs_reload);
        merge(
            &mut roster,
            alloc::vec![
                bot("a", "temporal"),
                bot("b", "temporal"),
                bot("c", "temporal"),
                bot("d", "temporal")
            ],
            None,
            &cfg,
        );
        let shown: Vec<(&str, u32)> = roster
            .bots
            .iter()
            .map(|b| (b.agent_id.as_str(), b.handle))
            .collect();
        assert_eq!(shown[0], ("c", handles[0]));
        assert_eq!(shown[1].0, "a");
        assert_eq!(
            shown[2],
            ("b", handles[1]),
            "a bot that stays keeps its handle"
        );
        assert_eq!(
            roster.bots[1].unread, 1,
            "the unread count was known before it was shown"
        );
        // The open chat's bot does not count as unread.
        roster.open_bot = Some(handles[1]);
        assert_eq!(roster.unread_total(), 2);
        assert_eq!(roster.items(None)[2].unread, 0);
    }

    #[test]
    fn sessions_get_handles_per_bot() {
        let mut roster = Roster::default();
        assert_eq!(roster.session_handle(1, ""), 0);
        assert_eq!(roster.session_handle(1, "s1"), 1);
        assert_eq!(roster.session_handle(1, "s2"), 2);
        assert_eq!(roster.session_handle(1, "s1"), 1);
        assert_eq!(roster.session_id(1, 2).as_deref(), Some("s2"));
        assert_eq!(roster.session_id(1, 0).as_deref(), Some(""));
        assert_eq!(roster.session_id(2, 1), None, "another bot's handle");
        assert_eq!(roster.session_handle(2, "t1"), 1);
        assert_eq!(roster.session_id(1, 1), None);
    }
}
