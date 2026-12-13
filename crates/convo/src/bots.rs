//! The bots list: loads and refreshes the roster, reads the bots' statuses and sessions, and
//! shows the list (the roster itself: `roster`).

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::convert::Infallible;

use embassy_futures::select::{select3, Either3};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use grokclient::chats::{AgentUpdate, Chats, ListLimits};
use grokclient::grokpb::aiserver::v1 as pb;
use grokclient::http::Connector;
use grokclient::session::TokenStore;
use grokclient::{Code, Error};
use uimodel::{Avatar, Listing, Model, SessionItem, SessionKind};

use crate::cmds::ListCmd;
use crate::ctx::{load_fail, Conversations};
use crate::platform::{Platform, ServiceEvent};
use crate::roster::{id_hash, status_update, STATUS_WAIT};

/// Kind and default title of a session.
pub(crate) fn session_kind(kind: i32) -> SessionKind {
    use pb::GrokBotAgentSessionKind as K;
    match K::try_from(kind) {
        Ok(K::Main) => SessionKind::Main,
        Ok(K::SlackDm) => SessionKind::SlackDm,
        Ok(K::SlackThread) => SessionKind::SlackThread,
        Ok(K::Dm) => SessionKind::Direct,
        Ok(K::Group) => SessionKind::Group,
        Ok(K::TeamsDm) => SessionKind::TeamsDm,
        Ok(K::TeamsThread) => SessionKind::TeamsThread,
        Ok(K::TeamsGroupChat) => SessionKind::TeamsGroup,
        _ => SessionKind::External,
    }
}

impl<'s, 'a, C: Connector, T: TokenStore, P: Platform> Conversations<'s, 'a, C, T, P> {
    /// Applies an agent-state entry and wakes whoever shows the roster.
    pub(crate) fn apply_agent(&self, update: &AgentUpdate) {
        let effect = self.roster.borrow_mut().apply(
            update,
            self.cfg.scan_bots.max(self.cfg.shown_bots()),
            self.cfg.preview_bytes,
        );
        if effect.dirty || effect.reload || effect.new_message.is_some() {
            self.roster_changed.notify();
        }
    }

    /// Loads the bots, keeps the list current and answers the list commands.
    pub(crate) async fn lists_actor(&self) -> Infallible {
        let chats = Chats::new(self.session);
        let mut next_bots = Instant::now();
        let mut next_status = Instant::now();
        loop {
            let seen = self.roster_changed.generation();
            let mut wake = match self.cfg.status_poll {
                Some(_) => next_bots.min(next_status),
                None => next_bots,
            };
            if let Some(deadline) = self.roster.borrow().provisional {
                wake = wake.min(deadline);
            }
            let event = select3(
                self.list_cmds.receive(),
                Timer::at(wake),
                self.roster_changed.changed_since(seen),
            )
            .await;
            match event {
                Either3::First(ListCmd::Load) => {
                    if self.load_bots(&chats, true).await {
                        next_status = Instant::now() + self.status_period();
                    }
                    next_bots = Instant::now() + self.refresh_period();
                }
                Either3::First(ListCmd::Refresh) => {
                    if self.usable() && !self.in_call.get() {
                        if self.load_bots(&chats, false).await {
                            next_status = Instant::now() + self.status_period();
                        }
                        next_bots = Instant::now() + self.refresh_period();
                    }
                }
                Either3::First(ListCmd::Sessions { bot, user }) => {
                    self.load_sessions(&chats, bot, user).await
                }
                Either3::First(ListCmd::MarkRead(bot)) => self.mark_read(&chats, bot).await,
                Either3::Second(()) => {
                    let now = Instant::now();
                    let background = self.usable() && !self.in_call.get();
                    // A list that was held back for statuses that did not come.
                    self.publish(false).await;
                    if now >= next_bots {
                        if background && self.load_bots(&chats, false).await {
                            next_status = Instant::now() + self.status_period();
                        }
                        next_bots = Instant::now() + self.refresh_period();
                    }
                    if let Some(period) = self.cfg.status_poll {
                        if now >= next_status {
                            if background {
                                self.poll_statuses(&chats).await;
                            }
                            next_status = Instant::now() + period;
                        }
                    }
                }
                Either3::Third(()) => {
                    // Status frames come in bursts (a snapshot is one entry per bot): let
                    // them settle, then show the result once.
                    Timer::after(Duration::from_millis(60)).await;
                    if self.roster.borrow().needs_reload && self.usable() && !self.in_call.get() {
                        if self.load_bots(&chats, false).await {
                            next_status = Instant::now() + self.status_period();
                        }
                        next_bots = Instant::now() + self.refresh_period();
                    } else {
                        self.roster.borrow_mut().rank_late();
                        self.publish(false).await;
                    }
                }
            }
        }
    }

    fn refresh_period(&self) -> Duration {
        if self.idle.get() {
            self.cfg.idle_refresh
        } else {
            self.cfg.bots_refresh
        }
    }

    fn status_period(&self) -> Duration {
        self.cfg.status_poll.unwrap_or(Duration::from_secs(60))
    }

    /// Reads the bots and shows them. `true`: the statuses were asked for as well (the
    /// first list with a status poll configured).
    async fn load_bots(&self, chats: &Chats<'s, 'a, C, T>, user: bool) -> bool {
        if !self.usable() {
            if user {
                let known = self.roster.borrow().loaded;
                if known {
                    self.publish(true).await;
                } else {
                    let why = if self.online.get() {
                        uimodel::LoadFail::Unauthorized
                    } else {
                        uimodel::LoadFail::Offline
                    };
                    self.ui(Model::Bots(Listing::Failed(why))).await;
                }
            }
            return false;
        }
        // Which bot is the main one: the account's setting, else the bot's own role.
        let need_main = self.roster.borrow().main_agent_id.is_empty() || user;
        let main = if need_main {
            self.session
                .unary::<_, pb::GetGrokBotUserRuntimeSettingsResponse>(
                    pb::grok_bot_service::GET_GROK_BOT_USER_RUNTIME_SETTINGS,
                    &pb::GetGrokBotUserRuntimeSettingsRequest::default(),
                    embassy_time::Duration::from_secs(10),
                )
                .await
                .ok()
                .and_then(|r| r.settings)
                .and_then(|s| s.main_agent_id)
        } else {
            None
        };
        let limits = ListLimits {
            max_items: self.cfg.scan_bots.max(self.cfg.shown_bots()),
            max_text: 0,
        };
        // The answer is taken bot by bot: of a large account only the bots that will be
        // shown are ever held. (Statuses that arrive meanwhile are applied to the roster as
        // usual; the roster is not borrowed across the request.)
        let merge = RefCell::new(self.roster.borrow_mut().merge_begin(main));
        let listed = chats
            .for_each_bot(&limits, |bot| {
                self.roster
                    .borrow_mut()
                    .merge_bot(&mut merge.borrow_mut(), bot, &self.cfg)
            })
            .await;
        self.note(&listed);
        if let Err(e) = listed {
            log::info!("convo: the bots list could not be read: {e}");
            // A list that is already on screen stays; only a first load shows the failure.
            let known = self.roster.borrow().loaded;
            if user && !known {
                self.ui(Model::Bots(Listing::Failed(load_fail(&e)))).await;
            } else if user {
                self.publish(true).await;
            }
            return false;
        }
        self.roster
            .borrow_mut()
            .merge_end(merge.into_inner(), &self.cfg);
        self.roster_changed.notify();
        self.publish(user).await;
        // With a status poll configured the unread marks and previews follow the first list
        // at once: one unary call instead of the snapshot of a transcript watch that may
        // take many seconds to open.
        if self.cfg.status_poll.is_none() || self.roster.borrow().status_seen {
            return false;
        }
        // (Bounded like the wait for the snapshot was: a list that is held back because it
        // was picked blindly is shown after that at the latest.)
        let asked = with_timeout(STATUS_WAIT, self.poll_statuses(chats)).await;
        if asked.is_err() {
            log::info!("convo: the bots' statuses are slow");
        }
        let again = {
            let roster = self.roster.borrow();
            roster.needs_reload && roster.status_seen
        };
        if again && self.usable() {
            // The statuses say that other bots belong on screen: pick again, knowing them.
            let merge = RefCell::new(self.roster.borrow_mut().merge_begin(None));
            let listed = chats
                .for_each_bot(&limits, |bot| {
                    self.roster
                        .borrow_mut()
                        .merge_bot(&mut merge.borrow_mut(), bot, &self.cfg)
                })
                .await;
            self.note(&listed);
            match listed {
                Ok(_) => {
                    self.roster
                        .borrow_mut()
                        .merge_end(merge.into_inner(), &self.cfg);
                    // Previews of the bots that are new on screen.
                    let _ = with_timeout(STATUS_WAIT, self.poll_statuses(chats)).await;
                }
                Err(e) => log::info!("convo: the bots list could not be read again: {e}"),
            }
        }
        {
            let mut roster = self.roster.borrow_mut();
            // Whatever came of it: nothing waits for the snapshot of a watch now.
            roster.provisional = None;
            roster.rank_late();
        }
        self.roster_changed.notify();
        self.publish(false).await;
        true
    }

    /// Fallback for servers with `ListGrokBotAgentStatuses`: the same state the watch gives.
    async fn poll_statuses(&self, chats: &Chats<'s, 'a, C, T>) {
        let limits = ListLimits {
            max_items: self.cfg.scan_bots.max(self.cfg.shown_bots()),
            max_text: self.cfg.preview_bytes,
        };
        let statuses = chats.list_statuses(&[], &limits).await;
        self.note(&statuses);
        let Ok(statuses) = statuses else { return };
        for status in statuses {
            self.apply_agent(&status_update(status));
        }
    }

    /// Sends what changed to the UI and the station: the list, avatars, the unread total,
    /// news.
    pub(crate) async fn publish(&self, force: bool) {
        let now = self.now_ms();
        let (items, avatars, total, news) = {
            let mut roster = self.roster.borrow_mut();
            if !roster.loaded {
                return;
            }
            // Picked blindly: wait for the statuses (which may ask for another pick).
            if let Some(deadline) = roster.provisional {
                let settled = roster.status_seen && !roster.needs_reload;
                if !settled && Instant::now() < deadline {
                    roster.owed |= force;
                    return;
                }
                roster.provisional = None;
            }
            let force = force || core::mem::take(&mut roster.owed);
            let signature = roster.signature(now);
            let items = (force || signature != roster.last_signature).then(|| roster.items(now));
            roster.last_signature = signature;
            let avatars: Vec<(u32, Avatar)> = roster
                .bots
                .iter_mut()
                .filter(|b| !b.announced)
                .map(|b| {
                    b.announced = true;
                    (
                        b.handle,
                        Avatar::generated(&b.agent_id, &b.avatar_shape, &b.avatar_color),
                    )
                })
                .collect();
            let total = roster.unread_total();
            let total = (roster.last_total != Some(total)).then(|| {
                roster.last_total = Some(total);
                total
            });
            (
                items,
                avatars,
                total,
                core::mem::take(&mut roster.pending_news),
            )
        };
        for (bot, avatar) in avatars {
            self.ui(Model::BotAvatar { bot, avatar }).await;
        }
        if let Some(items) = items {
            self.ui(Model::Bots(Listing::Items(items))).await;
        }
        if let Some(total) = total {
            self.service(ServiceEvent::Unread(total)).await;
        }
        for bot in news {
            self.service(ServiceEvent::NewMessage { bot }).await;
        }
    }

    async fn load_sessions(&self, chats: &Chats<'s, 'a, C, T>, bot: u32, user: bool) {
        let agent_id = self.roster.borrow().find(bot).map(|b| b.agent_id.clone());
        let Some(agent_id) = agent_id else {
            if user {
                self.ui(Model::Sessions(Listing::Failed(uimodel::LoadFail::Server)))
                    .await;
            }
            return;
        };
        if !user && (!self.cfg.sessions || self.roster.borrow().sessions_unavailable) {
            return;
        }
        if !self.usable() {
            if user {
                self.ui(Model::Sessions(Listing::Failed(uimodel::LoadFail::Offline)))
                    .await;
            }
            return;
        }
        let sessions = chats.list_sessions(&agent_id).await;
        self.note(&sessions);
        let mut sessions = match sessions {
            Ok(sessions) => sessions,
            Err(e) => {
                // The desktop never calls this RPC: a server without it is asked only once.
                let missing = matches!(e, Error::Http(404 | 405 | 501))
                    || e.is_code(Code::Unimplemented)
                    || e.is_code(Code::NotFound);
                if missing {
                    self.roster.borrow_mut().sessions_unavailable = true;
                }
                log::info!("convo: sessions of the bot could not be read: {e}");
                if user {
                    self.ui(Model::Sessions(Listing::Failed(load_fail(&e))))
                        .await;
                }
                return;
            }
        };
        // The main chat first, then the most recently used.
        sessions.sort_by_key(|s| {
            (
                !s.session_id.is_empty(),
                core::cmp::Reverse(s.last_activity_at_ms.unwrap_or(s.updated_at_ms)),
            )
        });
        sessions.truncate(uimodel::MAX_LIST_ITEMS);
        if !user && sessions.len() < 2 {
            // Nothing to choose from: no threads button.
            return;
        }
        let now = self.now_ms();
        let items: Vec<SessionItem> = {
            let mut roster = self.roster.borrow_mut();
            sessions
                .iter()
                .map(|s| SessionItem {
                    id: roster.session_handle(bot, &s.session_id),
                    kind: if s.session_id.is_empty() {
                        SessionKind::Main
                    } else {
                        session_kind(s.kind)
                    },
                    title: String::new(),
                    preview: String::new(),
                    age_s: match (now, s.last_activity_at_ms) {
                        (Some(now), Some(at)) if at > 0 => {
                            Some(((now as i64 - at).max(0) / 1000).min(i64::from(u32::MAX)) as u32)
                        }
                        _ => None,
                    },
                    unread: 0,
                })
                .collect()
        };
        self.ui(Model::Sessions(Listing::Items(items))).await;
    }

    async fn mark_read(&self, chats: &Chats<'s, 'a, C, T>, bot: u32) {
        let agent_id = self.roster.borrow().find(bot).map(|b| b.agent_id.clone());
        let Some(agent_id) = agent_id else { return };
        if !self.usable() {
            return;
        }
        let done = chats.mark_read(&agent_id).await;
        self.note(&done);
        if let Err(e) = done {
            log::info!("convo: marking the chat read failed: {e}");
            return;
        }
        {
            let mut roster = self.roster.borrow_mut();
            let id = id_hash(&agent_id);
            if let Some(slim) = roster.slim.iter_mut().find(|s| s.id == id) {
                slim.unread = 0;
            }
            if let Some(rec) = roster.find_mut(bot) {
                rec.unread = 0;
            }
        }
        self.publish(false).await;
    }
}
