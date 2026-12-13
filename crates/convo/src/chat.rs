//! The chat on screen: its newest rows, paging within the UI's window, live updates from the
//! transcript watch, sending. And, while no chat is open, the roster watch that keeps the
//! bots list current.
//!
//! The UI holds a window of at most `uimodel::MAX_CHAT_ROWS` rows and applies simple rules to the
//! updates it gets (replace a known id, append an unknown one while the window is at the live
//! end). This module keeps a mirror of the ids in that window, so that it never sends an
//! update the UI would put in the wrong place: a row older than the window is not sent, a row
//! that belongs in the middle makes the chat reload.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::convert::Infallible;
use core::future::pending;

use embassy_futures::select::{select, select3, Either, Either3};
use embassy_time::{Duration, Instant, Timer};
use grokclient::chats::{
    Activity, ChatRef, ChatUpdate, Chats, ListLimits, LiveState, Page, SendOutcome,
};
use grokclient::http::Connector;
use grokclient::session::{uuid_v4, TokenStore};
use grokclient::transcript::{Row, RowBody, RowKind, RowLimits};
use grokclient::{Code, Error};
use uimodel::{BotActivity, ChatRow, ChatUpdate as UiChat, LoadFail, Model, ToastKind};

use crate::cmds::{ChatCmd, ListCmd};
use crate::ctx::{load_fail, Conversations};
use crate::platform::{Clock as _, Platform, ServiceEvent};
use crate::roster::status_update;
use crate::rows::{self, row_id, sep_id, seq_of, LOCAL_BASE};
use crate::sync::Notify;

const WINDOW: usize = uimodel::MAX_CHAT_ROWS;
/// Rows asked for when the chat is polled after a send.
const POLL_ROWS: u32 = 5;
/// The first poll after a send comes this soon (or after `Config::send_poll`, if shorter).
const FIRST_POLL: Duration = Duration::from_millis(1000);
/// Rows whose applied version is remembered, so that a row that arrives a second time — from
/// a watch that connects after a listing had it, or from a listing that is overtaken by the
/// watch — is recognised.
const VERSIONS_KEPT: usize = 48;

/// A sent message that waits for its echo in the transcript.
struct Pending {
    local: u32,
    message_id: String,
    text: String,
    /// Set once the server accepted the message: by when the echo is expected.
    deadline: Option<Instant>,
}

/// Where a row comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Src {
    /// The transcript watch.
    Watch,
    /// Re-read because the watch delivered it without its body.
    Fetched,
    /// A listing made after a send while the watch was not connected.
    Polled,
}

/// Polling after a send (see `Config::send_poll`).
struct SendPoll {
    next: Instant,
    /// Give up then.
    until: Instant,
    /// Rows above this one are the answer.
    after_seq: u64,
    /// A reply of the bot arrived since the send.
    reply: bool,
}

/// The replies to a spoken message are to be spoken (`Conversations::send_voice`): each
/// finished message of the bot, as it comes, until the station ends it
/// (`Conversations::end_spoken`) or nothing comes for `Config::spoken_reply_wait`.
struct Spoken {
    /// Give up then.
    until: Instant,
    /// Messages above this row are spoken: the newest one handed out so far (before the
    /// first, the newest row when the message was sent).
    said_seq: u64,
}

/// What the watch delivered and the pump has not applied yet.
enum Incoming {
    Update(ChatUpdate),
    Live(LiveState),
}

/// State of the open chat.
struct Open {
    bot: u32,
    session: u32,
    chat: ChatRef,
    title: String,
    /// Mirror of the ids in the UI's window, ascending (local ids last).
    ids: Vec<u32>,
    /// The UI's window reaches the live end (it appends unknown rows).
    live: bool,
    /// Newest `seq` known of the chat.
    last_seq: u64,
    /// Time of the newest row in the window, 0 if unknown.
    newest_ts: i64,
    /// The separator at the top of the window and the time of the row below it.
    top_sep: Option<(u32, i64)>,
    generation: u32,
    cursor: u64,
    incoming: Vec<Incoming>,
    overflow: bool,
    pending: Vec<Pending>,
    next_local: u32,
    /// Re-read the newest page and open the chat again.
    reload: bool,
    /// The watch has to start again from `generation` / `cursor`.
    rewatch: bool,
    preview_on: bool,
    activity: BotActivity,
    /// Rows whose body the watch left out: read them one by one.
    fetch: Vec<u64>,
    mark_at: Option<Instant>,
    /// `last_seq` when the watch paused for a call.
    call_mark: Option<u64>,
    /// A call row of the service arrived since `call_mark`.
    call_row_seen: bool,
    /// Waiting for the service's call row: until when, and the call's length.
    call_wait: Option<(Instant, u64)>,
    local_call: Option<u32>,
    reconnects: u8,
    /// The watch has reported `Connected` and has not been lost or replaced since.
    watch_up: bool,
    /// A message was sent and the bot has not finished answering it: while the watch is not
    /// connected, the chat is polled.
    poll: Option<SendPoll>,
    /// Highest `updated_seq` applied so far: rows of a polled page above it are news.
    seen_updated: u64,
    /// `(seq, updated_seq)` of the newest rows as they were applied, whatever brought them
    /// (the opened page, the watch, a listing after a send): the same version is not
    /// applied twice, an older one never over a newer one.
    versions: Vec<(u64, u64)>,
    /// The server has no `ListGrokBotAgentStatuses`.
    no_statuses: bool,
    /// The watch has to be replaced at the next reload (it asked for it, or it is connected
    /// and failed to deliver).
    force_rewatch: bool,
    /// A spoken message waits for its replies.
    spoken: Option<Spoken>,
    /// The activity the UI shows (see `shown_activity`).
    shown: BotActivity,
}

impl Open {
    fn new(bot: u32, session: u32, chat: ChatRef, title: String) -> Self {
        Self {
            bot,
            session,
            chat,
            title,
            ids: Vec::new(),
            live: true,
            last_seq: 0,
            newest_ts: 0,
            top_sep: None,
            generation: 0,
            cursor: 0,
            incoming: Vec::new(),
            overflow: false,
            pending: Vec::new(),
            next_local: 0,
            reload: false,
            rewatch: false,
            preview_on: false,
            activity: BotActivity::Idle,
            fetch: Vec::new(),
            mark_at: None,
            call_mark: None,
            call_row_seen: false,
            call_wait: None,
            local_call: None,
            reconnects: 0,
            watch_up: false,
            poll: None,
            seen_updated: 0,
            versions: Vec::new(),
            no_statuses: false,
            force_rewatch: false,
            spoken: None,
            shown: BotActivity::Idle,
        }
    }

    fn local_id(&mut self) -> u32 {
        self.next_local += 1;
        LOCAL_BASE + self.next_local
    }

    // --- the mirror of the UI's window (the same rules as the Core2's chat screen) ---------

    fn mirror_open(&mut self, ids: impl Iterator<Item = u32>) {
        self.ids = ids.collect();
        let extra = self.ids.len().saturating_sub(WINDOW);
        self.ids.drain(..extra);
        self.live = true;
    }

    /// `true` if the UI takes the row (replaces it or appends it).
    fn mirror_upsert(&mut self, id: u32) -> bool {
        if self.ids.contains(&id) {
            return true;
        }
        if !self.live {
            return false;
        }
        self.ids.push(id);
        if self.ids.len() > WINDOW {
            self.ids.remove(0);
        }
        true
    }

    fn mirror_remove(&mut self, id: u32) -> bool {
        match self.ids.iter().position(|i| *i == id) {
            Some(at) => {
                self.ids.remove(at);
                true
            }
            None => false,
        }
    }

    fn mirror_older(&mut self, ids: impl Iterator<Item = u32>) {
        let mut all: Vec<u32> = ids.collect();
        all.append(&mut self.ids);
        if all.len() > WINDOW {
            all.truncate(WINDOW);
            self.live = false;
            self.newest_ts = 0;
        }
        self.ids = all;
    }

    fn mirror_newer(&mut self, ids: impl Iterator<Item = u32>, more_newer: bool) {
        self.ids.extend(ids);
        let extra = self.ids.len().saturating_sub(WINDOW);
        self.ids.drain(..extra);
        self.live = !more_newer;
    }

    /// First and last transcript-row id in the window.
    fn real_bounds(&self) -> Option<(u32, u32)> {
        let mut real = self.ids.iter().copied().filter(|id| *id < LOCAL_BASE);
        let first = real.next()?;
        Some((first, real.next_back().unwrap_or(first)))
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .iter()
            .filter_map(|p| p.deadline)
            .chain(self.mark_at)
            .chain(self.call_wait.map(|(at, _)| at))
            .chain(self.poll.as_ref().map(|p| p.next))
            .chain(self.spoken.as_ref().map(|s| s.until))
            .min()
    }

    /// The bot's activity as the UI shows it: while more replies to a spoken message may
    /// come, an idle bot is shown at work (it often answers in several messages, idle in
    /// between).
    fn shown_activity(&self) -> BotActivity {
        if self.activity == BotActivity::Idle && self.spoken.is_some() {
            BotActivity::Thinking
        } else {
            self.activity.clone()
        }
    }

    /// Remembers the versions of rows that are applied.
    fn note_versions(&mut self, rows: impl Iterator<Item = (u64, u64)>) {
        for (seq, updated) in rows {
            if updated == 0 {
                continue;
            }
            match self.versions.iter_mut().find(|(s, _)| *s == seq) {
                Some(known) => known.1 = known.1.max(updated),
                None => self.versions.push((seq, updated)),
            }
        }
        let extra = self.versions.len().saturating_sub(VERSIONS_KEPT);
        self.versions.drain(..extra);
    }

    /// This version of the row (or a newer one) has been applied already.
    fn is_repeat(&self, seq: u64, updated: u64) -> bool {
        updated != 0
            && self
                .versions
                .iter()
                .any(|(s, u)| *s == seq && *u >= updated)
    }
}

fn pending_row(p: &Pending) -> ChatRow {
    ChatRow {
        id: p.local,
        kind: uimodel::RowKind::User,
        text: p.text.clone(),
        pending: true,
    }
}

fn activity_of(live: &LiveState, session_id: &str) -> BotActivity {
    // A bot that works in another session is idle here.
    let here = live.session_id == session_id || live.session_id.is_empty();
    match live.status_line() {
        _ if !here => BotActivity::Idle,
        Activity::Idle => BotActivity::Idle,
        Activity::Working => BotActivity::Thinking,
        Activity::Tool => BotActivity::Tool(live.activity_tool.clone()),
        Activity::Typing => BotActivity::Typing,
    }
}

impl<'s, 'a, C: Connector, T: TokenStore, P: Platform> Conversations<'s, 'a, C, T, P> {
    fn limits(&self) -> RowLimits {
        RowLimits {
            max_text: self.cfg.row_bytes.min(uimodel::MAX_ROW_BYTES),
        }
    }

    async fn chat_ui(&self, update: UiChat) {
        self.ui(Model::Chat(update)).await
    }

    /// The next chat command; keeps the count of superseding commands right.
    async fn next_chat_cmd(&self) -> ChatCmd {
        let cmd = self.chat_cmds.receive().await;
        if cmd.supersedes() {
            self.superseding
                .set(self.superseding.get().saturating_sub(1));
        }
        cmd
    }

    /// Completes when a command is queued that replaces the current chat.
    async fn superseded(&self) {
        self.superseded
            .until(|| (self.superseding.get() > 0).then_some(()))
            .await
    }

    /// Waits until `check` holds, looking again whenever the crate's state changes.
    pub(crate) async fn until_state(&self, mut check: impl FnMut() -> bool) {
        while !check() {
            select3(
                self.state_changed.wait(),
                self.roster_changed.wait(),
                Timer::after(Duration::from_millis(400)),
            )
            .await;
        }
    }

    pub(crate) async fn chat_actor(&self) -> Infallible {
        let chats = Chats::new(self.session);
        let mut carried: Option<ChatCmd> = None;
        loop {
            let cmd = match carried.take() {
                Some(cmd) => cmd,
                // No chat on screen: the roster watch runs until a command arrives.
                None => match select(self.next_chat_cmd(), self.roster_watch(&chats)).await {
                    Either::First(cmd) => cmd,
                    Either::Second(never) => match never {},
                },
            };
            let mut first = None;
            let target = match cmd {
                ChatCmd::Open {
                    bot,
                    session,
                    threads,
                } => Some((bot, session, threads)),
                ChatCmd::OpenSend { bot, text } => {
                    first = Some(text);
                    Some((bot, 0, false))
                }
                ChatCmd::OpenMain => match self.main_bot().await {
                    Some(bot) => Some((bot, 0, true)),
                    None => {
                        if self.superseding.get() == 0 {
                            self.ui(Model::Toast(
                                ToastKind::Error,
                                "Could not open the chat".into(),
                            ))
                            .await;
                        }
                        None
                    }
                },
                // Paging, sending or closing without a chat: stale.
                _ => None,
            };
            if let Some((bot, session, threads)) = target {
                carried = self
                    .chat_session(&chats, bot, session, threads, first)
                    .await;
                self.roster.borrow_mut().open_bot = None;
                self.roster_changed.notify();
            }
        }
    }

    /// The main bot's handle, loading the bots first if need be.
    async fn main_bot(&self) -> Option<u32> {
        if !self.roster.borrow().loaded {
            self.request_list(ListCmd::Refresh);
            let loaded = async {
                self.until_state(|| self.roster.borrow().loaded).await;
            };
            let timeout = Timer::after(Duration::from_secs(25));
            if let Either3::First(()) = select3(loaded, timeout, self.superseded()).await {
            } else {
                return None;
            }
        }
        self.roster.borrow().main_bot()
    }

    /// Keeps the bots list's live state current while no chat is open: a transcript watch
    /// without a chat, as the desktop opens it.
    async fn roster_watch(&self, chats: &Chats<'s, 'a, C, T>) -> Infallible {
        loop {
            let allowed = || {
                self.cfg.live_roster
                    && self.usable()
                    && !self.in_call.get()
                    && self.roster.borrow().loaded
            };
            self.until_state(allowed).await;
            let mut watch = chats.watch_roster(self.watch_config());
            let mut failures = 0u8;
            loop {
                let step = select(
                    watch.next(|update| match update {
                        ChatUpdate::Agent(agent) => self.apply_agent(&agent),
                        ChatUpdate::Connected => {
                            failures = 0;
                            self.note(&Ok(()));
                        }
                        ChatUpdate::Reconnecting { .. } => {
                            failures = failures.saturating_add(1);
                            if failures >= 2 {
                                self.note::<()>(&Err(Error::Connect));
                            }
                        }
                        _ => {}
                    }),
                    self.until_state(|| !allowed()),
                )
                .await;
                match step {
                    Either::First(Ok(())) => {}
                    Either::First(Err(e)) => {
                        // Only the loss of the session ends a watch (revoked, or a token
                        // that is refused although it was just refreshed).
                        log::info!("convo: the roster watch ended: {e}");
                        self.session_lost();
                        self.state_changed.wait().await;
                        break;
                    }
                    Either::Second(()) => break,
                }
            }
        }
    }

    fn watch_config(&self) -> grokclient::chats::WatchConfig {
        let mut config = self.cfg.watch;
        config.rows = self.limits();
        config.preview_text = self.cfg.preview_bytes;
        config
    }

    /// One chat on screen, from opening it to the command that replaces it (returned if it
    /// still has to be acted on).
    async fn chat_session(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        bot: u32,
        session: u32,
        threads: bool,
        mut first: Option<String>,
    ) -> Option<ChatCmd> {
        let found = {
            let roster = self.roster.borrow();
            roster.find(bot).and_then(|rec| {
                Some((
                    rec.agent_id.clone(),
                    rec.name.clone(),
                    roster.session_id(bot, session)?,
                ))
            })
        };
        let Some((agent_id, title, session_id)) = found else {
            // A handle of a list that is gone.
            self.chat_ui(UiChat::Failed(LoadFail::Server)).await;
            self.not_sent(&mut first).await;
            self.superseded().await;
            return None;
        };
        self.roster.borrow_mut().open_bot = Some(bot);
        let chat = ChatRef {
            agent_id,
            session_id,
        };
        let st = RefCell::new(Open::new(bot, session, chat, title));

        // 1. The newest rows.
        let mut retry = Duration::from_secs(3);
        loop {
            if !self.usable() {
                let why = if self.online.get() {
                    LoadFail::Unauthorized
                } else {
                    LoadFail::Offline
                };
                self.chat_ui(UiChat::Failed(why)).await;
                self.not_sent(&mut first).await;
                match select(self.until_state(|| self.usable()), self.superseded()).await {
                    Either::First(()) => continue,
                    Either::Second(()) => return None,
                }
            }
            match select(self.open_page(chats, &st), self.superseded()).await {
                Either::First(Ok(())) => break,
                Either::First(Err(e)) => {
                    log::info!("convo: the chat could not be read: {e}");
                    self.chat_ui(UiChat::Failed(load_fail(&e))).await;
                    self.not_sent(&mut first).await;
                    if !e.is_transient() {
                        self.superseded().await;
                        return None;
                    }
                    // The screen stays; try again by and by.
                    if let Either::Second(()) = select(Timer::after(retry), self.superseded()).await
                    {
                        return None;
                    }
                    retry = (retry * 2).min(Duration::from_secs(30));
                }
                Either::Second(()) => return None,
            }
        }
        if threads {
            self.request_list(ListCmd::Sessions { bot, user: false });
        }
        if self.cfg.mark_read {
            self.request_list(ListCmd::MarkRead(bot));
        }
        self.roster_changed.notify();

        // 2. Live: commands and the watch side by side.
        let wake = Notify::new();
        match select(
            self.chat_control(chats, &st, &wake, first),
            self.chat_pump(chats, &st, &wake),
        )
        .await
        {
            Either::First(carried) => carried,
            Either::Second(never) => match never {},
        }
    }

    /// A message that was to be sent once the chat is open cannot be: it is not kept for
    /// later (nobody would know that it is still on its way).
    async fn not_sent(&self, first: &mut Option<String>) {
        if first.take().is_some() && self.superseding.get() == 0 {
            self.ui(Model::Toast(ToastKind::Error, "Message not sent".into()))
                .await;
        }
    }

    // --- pages ----------------------------------------------------------------------------

    /// Turns a page of transcript rows (ascending) into rows for the screen, with time
    /// separators. `prev_ts`: the time of the row before the page, 0 if unknown (the first
    /// row with a time then gets a separator). Returns the rows, the first separator and the
    /// time of the last row.
    fn screen_rows(
        &self,
        page: &[Row],
        mut prev_ts: i64,
    ) -> (Vec<ChatRow>, Option<(u32, i64)>, i64) {
        let offset = self.p.clock().utc_offset_minutes();
        let now = self.now_ms();
        let gap = self.cfg.separator_gap.map(|g| g.as_millis() as i64);
        let mut out = Vec::with_capacity(page.len() + 2);
        let mut first_sep = None;
        for row in page {
            let Some(shown) = rows::to_ui(row, &self.cfg) else {
                continue;
            };
            if let Some(gap) = gap {
                if rows::needs_separator(prev_ts, row.timestamp_ms, offset, gap) {
                    let id = sep_id(row.seq);
                    first_sep.get_or_insert((id, row.timestamp_ms));
                    out.push(ChatRow {
                        id,
                        kind: uimodel::RowKind::Notice,
                        text: rows::separator_text(row.timestamp_ms, now, offset),
                        pending: false,
                    });
                }
            }
            if row.timestamp_ms > 0 {
                prev_ts = row.timestamp_ms;
            }
            out.push(shown);
        }
        (out, first_sep, prev_ts)
    }

    /// Reads the newest page and (re)opens the chat on screen with it.
    async fn open_page(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        st: &RefCell<Open>,
    ) -> Result<(), Error> {
        let chat = st.borrow().chat.clone();
        let limits = self.limits();
        let mut before = None;
        let mut newest: Option<(u32, u64, u64)> = None;
        let (page_rows, more_older) = loop {
            let page = chats
                .list_rows(&chat, before, self.cfg.page(), &limits)
                .await;
            self.note(&page);
            let page = page?;
            newest.get_or_insert((
                page.generation,
                page.max_updated_seq(),
                page.rows.last().map_or(0, |r| r.seq),
            ));
            let more = page.next_before_seq.is_some();
            let shown = page
                .rows
                .iter()
                .any(|r| rows::to_ui(r, &self.cfg).is_some());
            // A page of nothing but hidden rows: look further back.
            if shown || !more {
                break (page.rows, more);
            }
            before = page.next_before_seq;
        };
        let (generation, cursor, last_seq) = newest.unwrap_or_default();
        let (screen, top_sep, newest_ts) = self.screen_rows(&page_rows, 0);
        let (open, again) = {
            let mut s = st.borrow_mut();
            // Messages whose echo is on the page are confirmed.
            s.pending
                .retain(|p| !page_rows.iter().any(|r| r.client_nonce == p.message_id));
            for p in &mut s.pending {
                p.deadline = None;
            }
            if page_rows.iter().any(|r| {
                r.kind == RowKind::VoiceCall && s.call_mark.is_some_and(|mark| r.seq > mark)
            }) {
                s.call_row_seen = true;
                s.call_wait = None;
            }
            // The watch is kept unless it asked to be replaced or the conversation was
            // cleared: a new one would have to be dialled from the start (3 to 16 s in
            // production). It goes on from an older cursor; what it repeats of this page is
            // recognised.
            let keep_watch = !core::mem::take(&mut s.force_rewatch) && s.generation == generation;
            s.generation = generation;
            s.cursor = cursor;
            s.last_seq = s.last_seq.max(last_seq);
            s.newest_ts = newest_ts;
            s.top_sep = top_sep;
            s.reload = false;
            s.rewatch = !keep_watch;
            s.seen_updated = cursor;
            s.versions.clear();
            s.note_versions(page_rows.iter().map(|r| (r.seq, r.updated_seq)));
            s.overflow = false;
            s.preview_on = false;
            s.local_call = None;
            s.mirror_open(screen.iter().map(|r| r.id));
            let again: Vec<ChatRow> = s.pending.iter().map(pending_row).collect();
            for row in &again {
                s.mirror_upsert(row.id);
            }
            (
                UiChat::Open {
                    bot: s.bot,
                    session: s.session,
                    title: s.title.clone(),
                    rows: screen,
                    more_older,
                },
                again,
            )
        };
        self.chat_ui(open).await;
        for row in again {
            self.chat_ui(UiChat::Upsert(row)).await;
        }
        // (the UI's chat starts idle)
        st.borrow_mut().shown = BotActivity::Idle;
        self.show_activity(st).await;
        Ok(())
    }

    /// Answers `ChatLoadOlder`.
    async fn page_older(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        st: &RefCell<Open>,
        before: u32,
    ) -> Result<(), Error> {
        let chat = st.borrow().chat.clone();
        let Some(mut before_seq) = seq_of(before) else {
            self.chat_ui(UiChat::Older {
                rows: Vec::new(),
                more_older: false,
            })
            .await;
            return Ok(());
        };
        let limits = self.limits();
        let (page_rows, more_older) = loop {
            let page = chats
                .list_rows(&chat, Some(before_seq), self.cfg.page(), &limits)
                .await;
            self.note(&page);
            let page = page?;
            let more = page.next_before_seq.is_some();
            let shown = page
                .rows
                .iter()
                .any(|r| rows::to_ui(r, &self.cfg).is_some());
            match page.next_before_seq {
                Some(next) if !shown => before_seq = next,
                _ => break (page.rows, more),
            }
        };
        let (screen, first_sep, last_ts) = self.screen_rows(&page_rows, 0);
        let offset = self.p.clock().utc_offset_minutes();
        let gap = self.cfg.separator_gap.map_or(0, |g| g.as_millis() as i64);
        let stale_sep = {
            let mut s = st.borrow_mut();
            // The separator that stood at the top of the window may have lost its reason.
            let stale = s.top_sep.filter(|(id, ts)| {
                !screen.is_empty()
                    && s.ids.contains(id)
                    && !rows::needs_separator(last_ts, *ts, offset, gap)
            });
            s.mirror_older(screen.iter().map(|r| r.id));
            if first_sep.is_some() {
                s.top_sep = first_sep;
            }
            stale.filter(|(id, _)| s.mirror_remove(*id))
        };
        self.chat_ui(UiChat::Older {
            rows: screen,
            more_older,
        })
        .await;
        if let Some((id, _)) = stale_sep {
            self.chat_ui(UiChat::Remove(id)).await;
        }
        Ok(())
    }

    /// Answers `ChatLoadNewer`: the rows right after `after`.
    ///
    /// The service only pages backwards ("the newest N below a `seq`"), so the page is asked
    /// for below `after + N + 1`: at most N rows can lie in between. Where rows were deleted
    /// the span is widened, and a page that does not reach back to `after` is followed down.
    async fn page_newer(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        st: &RefCell<Open>,
        after: u32,
    ) -> Result<(), Error> {
        let (chat, last_seq, prev_ts) = {
            let s = st.borrow();
            (s.chat.clone(), s.last_seq, s.newest_ts)
        };
        let n = u64::from(self.cfg.page());
        let limits = self.limits();
        let mut found: Vec<Row> = Vec::new();
        if let Some(mut after_seq) = (after < LOCAL_BASE).then_some(u64::from(after / 2)) {
            let mut span = n;
            let mut upper = after_seq + span + 1;
            for _ in 0..12 {
                if after_seq >= last_seq {
                    break;
                }
                let before = (upper <= last_seq).then_some(upper);
                let page = chats
                    .list_rows(&chat, before, self.cfg.page(), &limits)
                    .await;
                self.note(&page);
                let page = page?;
                // Reaches back to `after`: nothing lies between it and the page.
                let complete = page.next_before_seq.is_none()
                    || page.rows.first().is_none_or(|r| r.seq <= after_seq + 1);
                let newer: Vec<Row> = page
                    .rows
                    .into_iter()
                    .filter(|r| r.seq > after_seq)
                    .collect();
                if newer.is_empty() {
                    if before.is_none() {
                        break;
                    }
                    // A hole in the numbering: look further ahead.
                    span *= 4;
                    upper = after_seq + span + 1;
                    continue;
                }
                if !complete {
                    // More rows lie between `after` and this page: closer.
                    upper = newer[0].seq;
                    continue;
                }
                if newer.iter().any(|r| rows::to_ui(r, &self.cfg).is_some()) {
                    found = newer;
                    break;
                }
                // Only hidden rows: go on behind them.
                after_seq = newer.last().map_or(after_seq, |r| r.seq);
                span = n;
                upper = after_seq + span + 1;
            }
        }
        let more_newer = found.last().is_some_and(|r| r.seq < last_seq);
        let (screen, _, newest_ts) = self.screen_rows(&found, prev_ts);
        let again = {
            let mut s = st.borrow_mut();
            s.mirror_newer(screen.iter().map(|r| r.id), more_newer);
            s.newest_ts = newest_ts;
            // Back at the live end: messages that still wait for their echo show again.
            let again: Vec<ChatRow> = if more_newer {
                Vec::new()
            } else {
                s.pending.iter().map(pending_row).collect()
            };
            for row in &again {
                s.mirror_upsert(row.id);
            }
            again
        };
        self.chat_ui(UiChat::Newer {
            rows: screen,
            more_newer,
        })
        .await;
        for row in again {
            self.chat_ui(UiChat::Upsert(row)).await;
        }
        Ok(())
    }

    // --- commands -------------------------------------------------------------------------

    async fn chat_control(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        st: &RefCell<Open>,
        wake: &Notify,
        first: Option<String>,
    ) -> Option<ChatCmd> {
        if let Some(text) = first {
            // The message the chat was opened for.
            self.send(chats, st, text, true).await;
        }
        loop {
            let seen = wake.generation();
            let deadline = st.borrow().next_deadline();
            let timer = async {
                match deadline {
                    Some(at) => Timer::at(at).await,
                    None => pending().await,
                }
            };
            let cmd = match select3(self.next_chat_cmd(), timer, wake.changed_since(seen)).await {
                Either3::First(cmd) => cmd,
                Either3::Second(()) => {
                    self.deadlines(chats, st).await;
                    continue;
                }
                Either3::Third(()) => continue,
            };
            match cmd {
                ChatCmd::Close => return None,
                cmd @ (ChatCmd::Open { .. } | ChatCmd::OpenMain) => return Some(cmd),
                ChatCmd::Older(before) => {
                    let done = select(self.page_older(chats, st, before), self.superseded()).await;
                    if let Either::First(Err(e)) = done {
                        log::info!("convo: older rows could not be read: {e}");
                        // The UI asks again when the user scrolls.
                        self.chat_ui(UiChat::Older {
                            rows: Vec::new(),
                            more_older: true,
                        })
                        .await;
                        Timer::after(Duration::from_secs(2)).await;
                    }
                }
                ChatCmd::Newer(after) => {
                    let done = select(self.page_newer(chats, st, after), self.superseded()).await;
                    if let Either::First(Err(e)) = done {
                        log::info!("convo: newer rows could not be read: {e}");
                        self.chat_ui(UiChat::Newer {
                            rows: Vec::new(),
                            more_newer: true,
                        })
                        .await;
                        Timer::after(Duration::from_secs(2)).await;
                    }
                }
                ChatCmd::Send(text) => self.send(chats, st, text, false).await,
                ChatCmd::EndSpoken => {
                    st.borrow_mut().spoken = None;
                    self.show_activity(st).await;
                }
                ChatCmd::OpenSend { bot, text } => {
                    let here = {
                        let s = st.borrow();
                        s.bot == bot && s.session == 0
                    };
                    if !here {
                        return Some(ChatCmd::OpenSend { bot, text });
                    }
                    // The chat is on screen already: it is shown as it is now (the UI gets
                    // its `Open`), the watch stays.
                    match select(self.open_page(chats, st), self.superseded()).await {
                        Either::First(Ok(())) => self.send(chats, st, text, true).await,
                        Either::First(Err(e)) => {
                            log::info!("convo: the chat could not be re-read: {e}");
                            self.not_sent(&mut Some(text)).await;
                        }
                        Either::Second(()) => {}
                    }
                }
                ChatCmd::CallEnded {
                    duration_ms,
                    recorded,
                } => {
                    let seen = st.borrow().call_row_seen;
                    if seen {
                        // The service's row is already on screen.
                    } else if recorded {
                        st.borrow_mut().call_wait =
                            Some((Instant::now() + self.cfg.echo_timeout, duration_ms));
                    } else {
                        self.local_call_row(st, duration_ms).await;
                    }
                }
            }
        }
    }

    /// A call row of our own, for a call the service did not write into the transcript.
    async fn local_call_row(&self, st: &RefCell<Open>, duration_ms: u64) {
        let row = {
            let mut s = st.borrow_mut();
            s.call_wait = None;
            let id = s.local_id();
            s.mirror_upsert(id).then(|| {
                s.local_call = Some(id);
                ChatRow {
                    id,
                    kind: uimodel::RowKind::Call,
                    text: rows::call_text(duration_ms),
                    pending: false,
                }
            })
        };
        if let Some(row) = row {
            self.chat_ui(UiChat::Upsert(row)).await;
        }
    }

    async fn deadlines(&self, chats: &Chats<'s, 'a, C, T>, st: &RefCell<Open>) {
        let now = Instant::now();
        let (late_echo, mark, call) = {
            let mut s = st.borrow_mut();
            let mut late = false;
            for p in &mut s.pending {
                if p.deadline.is_some_and(|at| at <= now) {
                    p.deadline = None;
                    late = true;
                }
            }
            let mark = s.mark_at.is_some_and(|at| at <= now);
            if mark {
                s.mark_at = None;
            }
            let call = s.call_wait.filter(|(at, _)| *at <= now).map(|(_, d)| d);
            if late && s.watch_up {
                // A connected watch that did not deliver the echo is not to be trusted.
                s.force_rewatch = true;
            }
            (late, mark.then_some(s.bot), call)
        };
        // The replies to a spoken message: nothing came for too long.
        let unspoken = {
            let mut s = st.borrow_mut();
            let over = s.spoken.as_ref().is_some_and(|sp| sp.until <= now);
            if over {
                s.spoken = None;
            }
            over
        };
        if unspoken {
            self.show_activity(st).await;
        }
        if let Some(bot) = mark {
            self.request_list(ListCmd::MarkRead(bot));
        }
        if let Some(duration_ms) = call {
            self.local_call_row(st, duration_ms).await;
        }
        let poll_due = st.borrow().poll.as_ref().is_some_and(|p| p.next <= now);
        if poll_due {
            // A command that replaces the chat does not wait for a listing.
            select(self.poll_after_send(chats, st), self.superseded()).await;
        }
        if late_echo && self.usable() {
            // The message was accepted but its row never came: read the chat again.
            if let Either::First(Err(e)) =
                select(self.open_page(chats, st), self.superseded()).await
            {
                log::info!("convo: the chat could not be re-read: {e}");
            }
        }
    }

    /// Sends a message from the open chat. `spoken`: its reply is to be spoken.
    async fn send(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        st: &RefCell<Open>,
        text: String,
        spoken: bool,
    ) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        // Only the replies to the newest message are spoken, and only if that was a spoken one.
        st.borrow_mut().spoken = None;
        let message_id = uuid_v4(self.session.rng());
        let (chat, shown, after_seq) = {
            let mut s = st.borrow_mut();
            let local = s.local_id();
            let mut visible = String::from(text);
            rows::clip(&mut visible, self.cfg.row_bytes.min(uimodel::MAX_ROW_BYTES));
            let pending = Pending {
                local,
                message_id: message_id.clone(),
                text: visible,
                deadline: None,
            };
            let shown = s.mirror_upsert(local).then(|| pending_row(&pending));
            s.pending.push(pending);
            (s.chat.clone(), shown, s.last_seq)
        };
        if let Some(row) = shown {
            self.chat_ui(UiChat::Upsert(row)).await;
        }
        let rich = grokclient::skills::rich_text_doc(text);
        let mut attempt = 0u8;
        let began = Instant::now();
        let outcome = loop {
            let sent = chats.resend(&chat, text, &message_id, Some(&rich)).await;
            self.note(&sent);
            match sent {
                Err(e) if e.is_transient() && attempt < self.cfg.send_retries => {
                    attempt += 1;
                    log::info!("convo: sending failed ({e}); trying again");
                    Timer::after(Duration::from_millis(800 * u64::from(attempt))).await;
                }
                other => break other,
            }
        };
        log::info!(
            "convo: the message ({} bytes) was {} after {} ms",
            text.len(),
            if matches!(outcome, Ok(SendOutcome::Accepted { .. })) {
                "accepted"
            } else {
                "not accepted"
            },
            began.elapsed().as_millis()
        );
        let failure = match outcome {
            Ok(SendOutcome::Accepted { .. }) => None,
            Ok(SendOutcome::Refused { message, .. }) => Some(if message.is_empty() {
                String::from("The bot cannot take this message right now")
            } else {
                rows::one_line(&message, 150)
            }),
            Err(e) => {
                log::warn!("convo: the message was not sent: {e}");
                Some("Message not sent".into())
            }
        };
        match failure {
            None => {
                let jump = {
                    let mut s = st.borrow_mut();
                    let now = Instant::now();
                    let deadline = now + self.cfg.echo_timeout;
                    if let Some(p) = s.pending.iter_mut().find(|p| p.message_id == message_id) {
                        p.deadline = Some(deadline);
                    }
                    // The echo and the reply do not wait for the watch (see `poll_after_send`).
                    s.poll = Some(SendPoll {
                        next: now + FIRST_POLL.min(self.cfg.send_poll),
                        until: now + self.cfg.send_poll_max,
                        after_seq,
                        reply: false,
                    });
                    if spoken {
                        s.spoken = Some(Spoken {
                            until: now + self.cfg.spoken_reply_wait,
                            said_seq: after_seq,
                        });
                    }
                    // Sent from further up the transcript: show where the answer will appear.
                    !s.live
                };
                if jump {
                    if let Err(e) = self.open_page(chats, st).await {
                        log::info!("convo: the chat could not be re-read: {e}");
                    }
                }
            }
            Some(text) => {
                let gone = {
                    let mut s = st.borrow_mut();
                    let at = s.pending.iter().position(|p| p.message_id == message_id);
                    at.map(|at| s.pending.remove(at).local)
                        .filter(|local| s.mirror_remove(*local))
                };
                if let Some(local) = gone {
                    self.chat_ui(UiChat::Remove(local)).await;
                }
                self.ui(Model::Toast(ToastKind::Error, text)).await;
            }
        }
        self.show_activity(st).await;
    }

    // --- after a send: polling while the watch is not connected ---------------------------

    /// Notes what the bot is doing, and shows it if that changed.
    async fn set_activity(&self, st: &RefCell<Open>, live: &LiveState) {
        {
            let mut s = st.borrow_mut();
            s.activity = activity_of(live, &s.chat.session_id);
        }
        self.show_activity(st).await;
    }

    /// Tells the UI the activity it is to show (`Open::shown_activity`), if that changed.
    async fn show_activity(&self, st: &RefCell<Open>) {
        let changed = {
            let mut s = st.borrow_mut();
            let activity = s.shown_activity();
            (activity != s.shown).then(|| {
                s.shown = activity.clone();
                activity
            })
        };
        if let Some(activity) = changed {
            self.chat_ui(UiChat::Activity(activity)).await;
        }
    }

    /// One round of the polling that follows a send (`Config::send_poll`): while the watch
    /// of the chat is not connected, the bot's live state and the newest rows are asked for
    /// with unary calls, so that the echo, the status line and the reply do not wait for a
    /// watch that takes its time (the first dial, or a redial).
    async fn poll_after_send(&self, chats: &Chats<'s, 'a, C, T>, st: &RefCell<Open>) {
        enum Round {
            Over,
            Skip,
            Ask(ChatRef, bool),
        }
        let now = Instant::now();
        let round = {
            let mut s = st.borrow_mut();
            let answered = s.activity == BotActivity::Idle && s.pending.is_empty();
            let Some(poll) = &mut s.poll else { return };
            poll.next = now + self.cfg.send_poll;
            if now >= poll.until || (poll.reply && answered) {
                Round::Over
            } else if s.watch_up || !self.usable() || self.in_call.get() {
                // The watch delivers everything (or nothing can be asked right now); the
                // polling resumes if the watch is lost before the bot has answered.
                Round::Skip
            } else {
                Round::Ask(s.chat.clone(), s.no_statuses)
            }
        };
        let (chat, no_statuses) = match round {
            Round::Skip => return,
            Round::Over => {
                // Without a watch nobody would clear a status line that is still showing.
                let stale = {
                    let mut s = st.borrow_mut();
                    s.poll = None;
                    !s.watch_up && s.activity != BotActivity::Idle
                };
                if stale {
                    self.set_activity(st, &LiveState::default()).await;
                }
                return;
            }
            Round::Ask(chat, no_statuses) => (chat, no_statuses),
        };
        // The state first, then the rows: if the state says that the bot has finished, the
        // listing that follows holds everything it wrote.
        let mut live = None;
        if !no_statuses {
            let limits = ListLimits {
                max_items: 4,
                max_text: self.cfg.preview_bytes,
            };
            let statuses = chats
                .list_statuses(&[chat.agent_id.as_str()], &limits)
                .await;
            self.note(&statuses);
            match statuses {
                Ok(statuses) => {
                    for status in statuses {
                        if status.agent_id != chat.agent_id {
                            continue;
                        }
                        let update = status_update(status);
                        self.apply_agent(&update);
                        live = update.live;
                    }
                }
                Err(e) => {
                    log::info!("convo: the bot's state could not be read: {e}");
                    if matches!(e, Error::Http(404 | 405 | 501)) || e.is_code(Code::Unimplemented) {
                        st.borrow_mut().no_statuses = true;
                    }
                }
            }
        }
        let page = chats
            .list_rows(&chat, None, POLL_ROWS, &self.limits())
            .await;
        self.note(&page);
        match page {
            Ok(page) => {
                if let Err(e) = self.apply_polled(chats, st, page).await {
                    log::info!("convo: the chat could not be polled: {e}");
                }
            }
            Err(e) => log::info!("convo: the chat could not be polled: {e}"),
        }
        // After the rows: "idle" then means "has answered". (Not if the watch has connected
        // meanwhile: its own report of the bot's state is the newer one.)
        if let Some(live) = live.filter(|_| !st.borrow().watch_up) {
            self.set_activity(st, &live).await;
        }
        let mut s = st.borrow_mut();
        let answered = s.activity == BotActivity::Idle && s.pending.is_empty();
        match &mut s.poll {
            // The bot is idle again and its reply is on screen: that was it.
            Some(poll) if poll.reply && answered => s.poll = None,
            Some(poll) => poll.next = Instant::now() + self.cfg.send_poll,
            None => {}
        }
    }

    /// Applies the newest rows of a listing the way rows of the watch are applied: only what
    /// is new or changed, in order.
    async fn apply_polled(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        st: &RefCell<Open>,
        page: Page,
    ) -> Result<(), Error> {
        let (chat, last_seq, generation, seen) = {
            let s = st.borrow();
            (s.chat.clone(), s.last_seq, s.generation, s.seen_updated)
        };
        if page.generation != generation {
            // The conversation was cleared meanwhile.
            self.open_page(chats, st).await?;
            return Ok(());
        }
        let mut more = page.next_before_seq;
        let mut rows = page.rows;
        // More rows arrived since the last look than one small page holds: read back to the
        // rows that are known.
        for _ in 0..4 {
            let (Some(first), Some(before)) = (rows.first(), more) else {
                break;
            };
            if first.seq <= last_seq + 1 {
                break;
            }
            let older = chats
                .list_rows(&chat, Some(before), self.cfg.page(), &self.limits())
                .await;
            self.note(&older);
            let mut older = older?;
            more = older.next_before_seq;
            older.rows.append(&mut rows);
            rows = older.rows;
        }
        let gap = more.is_some() && rows.first().is_some_and(|r| r.seq > last_seq + 1);
        if gap {
            // Too far behind: the newest page as a whole.
            self.open_page(chats, st).await?;
            return Ok(());
        }
        // (Each row is looked at again when its turn comes: the watch may have connected
        // and delivered it meanwhile.)
        rows.retain(|r| r.updated_seq > seen);
        for row in rows {
            self.apply_row(st, row, Src::Polled).await;
        }
        if st.borrow().reload && self.usable() {
            self.open_page(chats, st).await?;
        }
        Ok(())
    }

    // --- the watch ------------------------------------------------------------------------

    /// Runs the transcript watch of the open chat: rows into the UI's window, the state of
    /// every bot into the roster. No connection while offline or during a call; afterwards
    /// the watch continues from its cursor, so nothing is lost and nothing comes twice.
    async fn chat_pump(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        st: &RefCell<Open>,
        wake: &Notify,
    ) -> Infallible {
        let chat = st.borrow().chat.clone();
        let config = self.watch_config();
        let start = |st: &RefCell<Open>| {
            let mut s = st.borrow_mut();
            s.rewatch = false;
            s.watch_up = false;
            (s.generation, s.cursor)
        };
        let (generation, cursor) = start(st);
        let mut watch = chats.watch_from(chat.clone(), generation, cursor, config);
        loop {
            let paused = || !self.usable() || self.in_call.get();
            if paused() {
                // A fresh watch object: its connection is closed now and the next dial does
                // not wait for an old backoff.
                {
                    let mut s = st.borrow_mut();
                    s.generation = watch.generation().max(s.generation);
                    s.cursor = watch.cursor();
                    if self.in_call.get() {
                        s.call_mark = Some(s.last_seq);
                        s.call_row_seen = false;
                    }
                }
                let (generation, cursor) = start(st);
                watch = chats.watch_from(chat.clone(), generation, cursor, config);
                self.until_state(|| !paused()).await;
                continue;
            }
            if st.borrow().rewatch {
                let (generation, cursor) = start(st);
                watch = chats.watch_from(chat.clone(), generation, cursor, config);
            }
            let frame = select(
                watch.next(|update| self.take_update(st, update)),
                self.until_state(paused),
            )
            .await;
            match frame {
                Either::First(Ok(())) => {
                    {
                        let mut s = st.borrow_mut();
                        if !s.rewatch {
                            s.cursor = watch.cursor();
                            s.generation = watch.generation().max(s.generation);
                        }
                    }
                    self.apply_incoming(chats, st).await;
                    wake.notify();
                }
                Either::First(Err(e)) => {
                    // The session is gone; the station shows the sign-in screen.
                    log::info!("convo: the chat watch ended: {e}");
                    self.session_lost();
                    self.chat_ui(UiChat::Failed(LoadFail::Unauthorized)).await;
                    pending::<()>().await;
                }
                Either::Second(()) => {}
            }
        }
    }

    /// The watch's callback: no I/O here, the frame is still being read.
    fn take_update(&self, st: &RefCell<Open>, update: ChatUpdate) {
        let mut s = st.borrow_mut();
        match update {
            ChatUpdate::Agent(agent) => {
                self.apply_agent(&agent);
                if agent.agent_id == s.chat.agent_id {
                    if let Some(live) = agent.live {
                        s.incoming.push(Incoming::Live(live));
                    }
                }
            }
            // Covered by the agent update above.
            ChatUpdate::BotState { .. } => {}
            other => {
                match other {
                    ChatUpdate::Connected => s.watch_up = true,
                    ChatUpdate::Reconnecting { .. } => s.watch_up = false,
                    _ => {}
                }
                if s.incoming.len() >= WINDOW + 8 {
                    // More than the window holds: read the newest page instead.
                    s.incoming
                        .retain(|i| !matches!(i, Incoming::Update(ChatUpdate::Row(_))));
                    s.overflow = true;
                }
                if !(s.overflow && matches!(other, ChatUpdate::Row(_))) {
                    s.incoming.push(Incoming::Update(other));
                }
            }
        }
    }

    async fn apply_incoming(&self, chats: &Chats<'s, 'a, C, T>, st: &RefCell<Open>) {
        let incoming = {
            let mut s = st.borrow_mut();
            if core::mem::take(&mut s.overflow) {
                s.reload = true;
                // Start behind the flood.
                s.force_rewatch = true;
            }
            core::mem::take(&mut s.incoming)
        };
        for item in incoming {
            match item {
                Incoming::Live(live) => self.set_activity(st, &live).await,
                Incoming::Update(update) => self.apply_update(st, update).await,
            }
        }
        // Rows whose body the watch left out.
        loop {
            let (chat, seq) = {
                let mut s = st.borrow_mut();
                match s.fetch.pop() {
                    Some(seq) if !s.reload => (s.chat.clone(), seq),
                    _ => break,
                }
            };
            let row = chats.fetch_row(&chat, seq, &self.limits()).await;
            self.note(&row);
            match row {
                Ok(Some(row)) => self.apply_row(st, row, Src::Fetched).await,
                Ok(None) => {}
                Err(e) => log::info!("convo: a long row could not be read: {e}"),
            }
        }
        if st.borrow().reload && self.usable() {
            if let Err(e) = self.open_page(chats, st).await {
                log::info!("convo: the chat could not be re-read: {e}");
                // Try again with the next frame.
                st.borrow_mut().reload = true;
            }
        }
    }

    async fn apply_update(&self, st: &RefCell<Open>, update: ChatUpdate) {
        match update {
            ChatUpdate::Connected => {
                st.borrow_mut().reconnects = 0;
                self.note(&Ok(()));
            }
            ChatUpdate::Reconnecting { .. } => {
                let failures = {
                    let mut s = st.borrow_mut();
                    s.reconnects = s.reconnects.saturating_add(1);
                    s.reconnects
                };
                if failures >= 2 {
                    self.note::<()>(&Err(Error::Connect));
                }
            }
            ChatUpdate::Row(row) => self.apply_row(st, row, Src::Watch).await,
            ChatUpdate::RowDeleted { seq } => {
                let gone: Vec<u32> = {
                    let mut s = st.borrow_mut();
                    [row_id(seq), sep_id(seq)]
                        .into_iter()
                        .filter(|id| s.mirror_remove(*id))
                        .collect()
                };
                for id in gone {
                    self.chat_ui(UiChat::Remove(id)).await;
                }
            }
            ChatUpdate::Preview {
                mut text,
                truncated,
                withdrawn,
                ..
            } => {
                if !self.cfg.previews {
                    return;
                }
                let show = {
                    let mut s = st.borrow_mut();
                    if withdrawn || text.is_empty() {
                        core::mem::take(&mut s.preview_on).then_some(None)
                    } else if s.live {
                        s.preview_on = true;
                        if truncated {
                            text.push('…');
                        }
                        Some(Some(text))
                    } else {
                        None
                    }
                };
                if let Some(preview) = show {
                    self.chat_ui(UiChat::Preview(preview)).await;
                }
            }
            ChatUpdate::Cleared { generation } => {
                let open = {
                    let mut s = st.borrow_mut();
                    s.generation = generation;
                    s.cursor = 0;
                    s.last_seq = 0;
                    s.newest_ts = 0;
                    s.top_sep = None;
                    s.pending.clear();
                    s.fetch.clear();
                    s.seen_updated = 0;
                    s.versions.clear();
                    s.poll = None;
                    s.spoken = None;
                    s.shown = BotActivity::Idle;
                    s.preview_on = false;
                    s.local_call = None;
                    s.mirror_open(core::iter::empty());
                    UiChat::Open {
                        bot: s.bot,
                        session: s.session,
                        title: s.title.clone(),
                        rows: Vec::new(),
                        more_older: false,
                    }
                };
                self.chat_ui(open).await;
                self.show_activity(st).await;
            }
            ChatUpdate::Resync => {
                let mut s = st.borrow_mut();
                s.reload = true;
                // The watch cannot go on from its cursor.
                s.force_rewatch = true;
            }
            ChatUpdate::TurnFailed { summary, .. } => {
                // Nothing (more) to speak either.
                st.borrow_mut().spoken = None;
                self.show_activity(st).await;
                let preview = core::mem::take(&mut st.borrow_mut().preview_on);
                if preview {
                    self.chat_ui(UiChat::Preview(None)).await;
                }
                let text = if summary.is_empty() {
                    String::from("The bot could not answer")
                } else {
                    rows::one_line(&summary, 150)
                };
                self.ui(Model::Toast(ToastKind::Error, text)).await;
            }
            ChatUpdate::BotState { .. } | ChatUpdate::Agent(_) => {}
        }
    }

    /// One row: from the watch, re-read after the watch delivered it without its body, or
    /// from a listing made while the watch was not connected. All of them take the same way
    /// to the screen.
    async fn apply_row(&self, st: &RefCell<Open>, row: Row, src: Src) {
        // A reply to a spoken message, to be spoken: (bot, text).
        let mut speak = None;
        enum Step {
            Skip,
            Reload,
            Show {
                gone: Vec<u32>,
                separator: Option<ChatRow>,
                row: ChatRow,
                preview_off: bool,
            },
            Hide(Vec<u32>),
        }
        let offset = self.p.clock().utc_offset_minutes();
        let now = self.now_ms();
        let step = {
            let mut s = st.borrow_mut();
            s.last_seq = s.last_seq.max(row.seq);
            s.seen_updated = s.seen_updated.max(row.updated_seq);
            // Not re-read rows: they are news.
            let live = src != Src::Fetched;
            // (A row that is re-read because the watch left its body out has the version the
            // watch named.)
            if src != Src::Fetched && s.is_repeat(row.seq, row.updated_seq) {
                // A listing was faster than the watch, or the watch faster than a listing:
                // the row is on screen in this version (or a newer one).
                Step::Skip
            } else if src == Src::Watch && row.body == RowBody::Omitted {
                if !s.fetch.contains(&row.seq) && s.fetch.len() < WINDOW {
                    s.fetch.push(row.seq);
                }
                Step::Skip
            } else {
                s.note_versions(core::iter::once((row.seq, row.updated_seq)));
                if live && row.kind == RowKind::Bot && !row.streaming {
                    log::info!(
                        "convo: a message of the bot arrived ({})",
                        if src == Src::Watch {
                            "watch"
                        } else {
                            "listing"
                        }
                    );
                }
                if let Some(poll) = &mut s.poll {
                    poll.reply |=
                        row.kind == RowKind::Bot && !row.streaming && row.seq > poll.after_seq;
                }
                let mut gone = Vec::new();
                // The echo of a message of ours replaces its placeholder.
                if row.kind == RowKind::User && !row.client_nonce.is_empty() {
                    if let Some(at) = s
                        .pending
                        .iter()
                        .position(|p| p.message_id == row.client_nonce)
                    {
                        let local = s.pending.remove(at).local;
                        if s.mirror_remove(local) {
                            gone.push(local);
                        }
                    }
                }
                if row.kind == RowKind::VoiceCall && s.call_mark.is_some_and(|m| row.seq > m) {
                    s.call_row_seen = true;
                    s.call_wait = None;
                    if let Some(local) = s.local_call.take() {
                        if s.mirror_remove(local) {
                            gone.push(local);
                        }
                    }
                }
                let id = row_id(row.seq);
                match rows::to_ui(&row, &self.cfg) {
                    None => {
                        // Not shown (any more).
                        if s.mirror_remove(id) {
                            gone.push(id);
                        }
                        if gone.is_empty() {
                            Step::Skip
                        } else {
                            Step::Hide(gone)
                        }
                    }
                    Some(shown) => {
                        // A finished message of the bot that answers a spoken message: it
                        // is spoken, each one once (not its edits) and in order.
                        if shown.kind == uimodel::RowKind::Bot
                            && !shown.pending
                            && row.body == RowBody::Inline
                        {
                            let bot = s.bot;
                            if let Some(spoken) = &mut s.spoken {
                                if row.seq > spoken.said_seq {
                                    spoken.said_seq = row.seq;
                                    spoken.until = Instant::now() + self.cfg.spoken_reply_wait;
                                    speak = Some((bot, row.text.clone()));
                                }
                            }
                        }
                        let known = s.ids.contains(&id);
                        let bounds = s.real_bounds();
                        let appends = bounds.is_none_or(|(_, last)| id > last);
                        if !known && !s.live {
                            // The UI is further up the transcript: it reads this row when
                            // it pages down.
                            if gone.is_empty() {
                                Step::Skip
                            } else {
                                Step::Hide(gone)
                            }
                        } else if !known && !appends {
                            if bounds.is_some_and(|(first, _)| id < first) {
                                // Older than the window.
                                if gone.is_empty() {
                                    Step::Skip
                                } else {
                                    Step::Hide(gone)
                                }
                            } else {
                                // Belongs between rows on screen (a placeholder that was
                                // filled after later rows arrived): read the page again.
                                Step::Reload
                            }
                        } else {
                            let mut separator = None;
                            if !known {
                                if let Some(gap) = self.cfg.separator_gap {
                                    if rows::needs_separator(
                                        s.newest_ts,
                                        row.timestamp_ms,
                                        offset,
                                        gap.as_millis() as i64,
                                    ) {
                                        let sep = sep_id(row.seq);
                                        s.mirror_upsert(sep);
                                        separator = Some(ChatRow {
                                            id: sep,
                                            kind: uimodel::RowKind::Notice,
                                            text: rows::separator_text(
                                                row.timestamp_ms,
                                                now,
                                                offset,
                                            ),
                                            pending: false,
                                        });
                                    }
                                }
                                if row.timestamp_ms > 0 {
                                    s.newest_ts = row.timestamp_ms;
                                }
                            }
                            s.mirror_upsert(id);
                            let finished = row.kind == RowKind::Bot && !row.streaming;
                            let preview_off = finished && core::mem::take(&mut s.preview_on);
                            if row.kind != RowKind::User && self.cfg.mark_read && live {
                                s.mark_at = Some(Instant::now() + Duration::from_millis(1500));
                            }
                            Step::Show {
                                gone,
                                separator,
                                row: shown,
                                preview_off,
                            }
                        }
                    }
                }
            }
        };
        match step {
            Step::Skip => {}
            Step::Reload => st.borrow_mut().reload = true,
            Step::Hide(gone) => {
                for id in gone {
                    self.chat_ui(UiChat::Remove(id)).await;
                }
            }
            Step::Show {
                gone,
                separator,
                row,
                preview_off,
            } => {
                for id in gone {
                    self.chat_ui(UiChat::Remove(id)).await;
                }
                if let Some(separator) = separator {
                    self.chat_ui(UiChat::Upsert(separator)).await;
                }
                self.chat_ui(UiChat::Upsert(row)).await;
                if preview_off {
                    self.chat_ui(UiChat::Preview(None)).await;
                }
            }
        }
        if let Some((bot, text)) = speak {
            let text = rows::speakable(&text, self.cfg.spoken_reply_bytes);
            if !text.is_empty() {
                self.service(ServiceEvent::SpokenReply { bot, text }).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> Open {
        Open::new(1, 0, ChatRef::main("bot"), "Bot".into())
    }

    #[test]
    fn the_mirror_follows_the_ui_window() {
        let mut s = open();
        s.mirror_open((1..=40).map(|i| i * 2));
        assert_eq!(s.ids.len(), WINDOW);
        assert_eq!(s.real_bounds(), Some((18, 80)));
        // A known row is replaced, a new one appended, the oldest drops out.
        assert!(s.mirror_upsert(80));
        assert!(s.mirror_upsert(82));
        assert_eq!(s.real_bounds(), Some((20, 82)));
        // Paging back: the newest rows drop out and the window leaves the live end.
        s.mirror_older([10, 12, 14, 16, 18].into_iter());
        assert_eq!((s.ids.len(), s.live), (WINDOW, false));
        assert_eq!(s.real_bounds(), Some((10, 72)));
        assert!(!s.mirror_upsert(84), "the UI ignores unknown rows up there");
        assert!(s.mirror_upsert(72), "but replaces known ones");
        // Paging forward to the end again.
        s.mirror_newer([74, 76, 78, 80, 82].into_iter(), false);
        assert!(s.live);
        assert_eq!(s.real_bounds(), Some((20, 82)));
        // Local rows sort last and do not count as transcript rows.
        let local = s.local_id();
        assert!(s.mirror_upsert(local));
        assert_eq!(s.real_bounds(), Some((22, 82)));
        assert!(s.mirror_remove(local) && !s.mirror_remove(local));
    }

    #[test]
    fn activity_in_the_desktops_words() {
        let live = |running, composing, kind: &str, session: &str| LiveState {
            is_running: running,
            is_composing: composing,
            activity_kind: kind.into(),
            session_id: session.into(),
            ..LiveState::default()
        };
        assert_eq!(
            activity_of(&live(false, false, "", ""), ""),
            BotActivity::Idle
        );
        assert_eq!(
            activity_of(&live(true, false, "", ""), ""),
            BotActivity::Thinking
        );
        assert_eq!(
            activity_of(&live(true, false, "tool", ""), ""),
            BotActivity::Tool(String::new())
        );
        assert_eq!(
            activity_of(&live(true, true, "tool", ""), ""),
            BotActivity::Typing
        );
        // Working in another session is not this chat's business.
        assert_eq!(
            activity_of(&live(true, true, "", "sess_x"), ""),
            BotActivity::Idle
        );
        assert_eq!(
            activity_of(&live(true, true, "", "sess_x"), "sess_x"),
            BotActivity::Typing
        );
    }
}
