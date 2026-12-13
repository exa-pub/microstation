//! The cloud side of the station: sign-in, the skill, and the station as the bot's remote
//! computer. It runs beside the app task on the same executor and takes over the screen when
//! the app task says the station is online.
//!
//! ```text
//! Start ─► session restored? ─ no ─► sign-in screen (QR + code) ─► "signed in as …"
//!              │ yes                                                   │ first time
//!              ▼                                                       ▼
//!          home screen ◄────────────────────────────────────── skill consent (Yes / Not now)
//!              │
//!              ├─ token upkeep (`Session::maintain`)
//!              ├─ the computer channel (`Broker::run`) ─► shell + filesystem (`shell`, `vfs`)
//!              └─ actions: sign out, skill install / remove, permission mode and prompts,
//!                 everything else ─► the voice features, the conversations, the apps
//! ```

mod adapters;
mod computer;


use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_futures::select::{select, select3, Either, Either3};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{with_timeout, Duration, Timer};
use grokclient::chats::{Bot, ChatRef, Chats, ListLimits};
use grokclient::computer::{
    Broker, BrokerConfig, BrokerEvent, BrokerEvents, Decision,
    PermissionPrompt, PermissionRequest, RequestKind,
};
use grokclient::session::{ClientConfig, Session};
use grokclient::skills::{learn_skill_message, rich_text_doc, Ensured, Skills};
use grokclient::Error as GError;
use uimodel::{Action, Frontend, LoadFail, Model, Route, SignInFail, SignInModel, SkillState};

use crate::config::CloudConfig;
use crate::hub::{ChatPort, CloudCmd, Hub};
use crate::platform::Platform;
use crate::settings::Permission;
use crate::skill_text;
use crate::ui_port::UiPort;
use crate::UiMsg;

pub(crate) use adapters::{HubClock, HubRng, NetConnector, Store};

pub(crate) use computer::FsStation;

// ------------------------------------------------------------------------------------------
// The skill: which bots get it, and what the station remembers about it

/// **The scope policy**: which of the user's bots the station's skill is added to. Today: every
/// bot the user owns that is not shared with a team (at most eight). Change it here.
pub fn skill_targets(bots: &[Bot]) -> impl Iterator<Item = &Bot> {
    const TEAM: i32 = 2;
    bots.iter()
        .filter(|b| b.viewer_is_owner != Some(false) && b.visibility != TEAM)
        .take(8)
}

pub(crate) const KEY_SKILL: &str = "skill";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BotSkill {
    /// Added or updated through the skills RPC.
    Installed = 1,
    /// The bot refuses the RPC; it was asked in its chat to learn the skill.
    AskedInChat = 2,
}

/// What the station remembers about its skill.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SkillRecord {
    /// The consent question has been answered.
    asked: bool,
    /// ... with yes.
    opted_in: bool,
    /// Version of the text that was installed.
    version: u32,
    bots: Vec<(String, BotSkill)>,
    /// Whose answer and bots these are: a digest of the account (`Session::account_scope`),
    /// empty if unknown. A record of another account is not this user's.
    owner: String,
}

impl SkillRecord {
    fn to_bytes(&self) -> Vec<u8> {
        let mut out = alloc::vec![1u8, self.asked as u8 | (self.opted_in as u8) << 1];
        out.extend_from_slice(&self.version.to_le_bytes());
        out.push(self.bots.len() as u8);
        for (id, state) in &self.bots {
            out.push(id.len() as u8);
            out.extend_from_slice(id.as_bytes());
            out.push(*state as u8);
        }
        out.push(self.owner.len() as u8);
        out.extend_from_slice(self.owner.as_bytes());
        out
    }

    pub(crate) fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < 7 || b[0] != 1 {
            return None;
        }
        let mut rec = SkillRecord {
            asked: b[1] & 1 != 0,
            opted_in: b[1] & 2 != 0,
            version: u32::from_le_bytes(b[2..6].try_into().ok()?),
            bots: Vec::new(),
            owner: String::new(),
        };
        let mut i = 7;
        for _ in 0..b[6] {
            let n = *b.get(i)? as usize;
            let id = core::str::from_utf8(b.get(i + 1..i + 1 + n)?).ok()?;
            let state = match *b.get(i + 1 + n)? {
                1 => BotSkill::Installed,
                _ => BotSkill::AskedInChat,
            };
            rec.bots.push((id.into(), state));
            i += n + 2;
        }
        // (records written before the owner existed end here)
        if let Some(&n) = b.get(i) {
            let owner = b.get(i + 1..i + 1 + n as usize)?;
            rec.owner = core::str::from_utf8(owner).ok()?.into();
        }
        Some(rec)
    }

    fn state(&self) -> SkillState {
        if self.opted_in {
            SkillState::Installed {
                update_available: self.version < skill_text::SKILL_VERSION,
            }
        } else {
            SkillState::NotInstalled
        }
    }
}

// ------------------------------------------------------------------------------------------
// Broker callbacks

pub(crate) struct Events {
    queue: Channel<NoopRawMutex, BrokerEvent, 16>,
}

impl Events {
    pub(crate) fn new() -> Self {
        Self {
            queue: Channel::new(),
        }
    }
}

impl BrokerEvents for Events {
    fn event(&self, event: BrokerEvent) {
        // never blocks the broker: a full queue drops the oldest kind of news (progress)
        let _ = self.queue.try_send(event);
    }
}

/// The permission dialog. The broker adds the time-out and drops the future when the request
/// is cancelled; either way the dialog is withdrawn.
pub(crate) struct Prompt {
    shared: &'static crate::Shared,
    next: Cell<u32>,
    reply: Signal<NoopRawMutex, (u32, Decision)>,
    /// The dialog is up (or about to be).
    asking: Cell<bool>,
    /// The "bot runs …" banner of the request being asked about: shown only once it is allowed.
    deferred: RefCell<Option<uimodel::RemoteActivity>>,
    /// A withdrawal that did not fit into the UI queue: `pump_events` delivers it.
    stale: Signal<NoopRawMutex, ()>,
}

struct Withdraw<'a>(&'a Prompt, bool);

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.0.asking.set(false);
        if self.1 {
            self.0.deferred.borrow_mut().take();
            // (not through `UiPort`: a destructor cannot wait)
            if !self.0.shared.try_send_ui(UiMsg::Model(Model::Permission(None))) {
                self.0.stale.signal(());
            }
        }
    }
}

impl Prompt {
    pub(crate) fn new(shared: &'static crate::Shared) -> Self {
        Self {
            shared,
            next: Cell::new(0),
            reply: Signal::new(),
            asking: Cell::new(false),
            deferred: RefCell::new(None),
            stale: Signal::new(),
        }
    }
}

impl PermissionPrompt for Prompt {
    async fn ask(&self, request: &PermissionRequest<'_>) -> Decision {
        // from here on the request's banner waits for the answer (see `pump_events`)
        self.asking.set(true);
        let id = self.next.get().wrapping_add(1);
        self.next.set(id);
        let kind = match request.kind {
            RequestKind::Shell | RequestKind::BackgroundShell | RequestKind::Other => {
                uimodel::PermissionKind::Exec
            }
            RequestKind::Read | RequestKind::List | RequestKind::Download => {
                uimodel::PermissionKind::Read
            }
            RequestKind::Upload => uimodel::PermissionKind::Write,
        };
        log::info!(
            "cloud: asking permission {id} ({:?}): {}",
            request.kind,
            request.description
        );
        self.reply.reset();
        UiPort::new(self.shared)
            .model(Model::Permission(Some(uimodel::PermissionRequest {
                id,
                kind,
                detail: String::from(request.description),
            })))
            .await;
        let mut guard = Withdraw(self, true);
        loop {
            let (answered, decision) = self.reply.wait().await;
            if answered == id {
                guard.1 = false;
                log::info!("cloud: permission {id}: {decision:?}");
                let banner = self.deferred.borrow_mut().take();
                if let (Some(what), true) = (banner, decision != Decision::Deny) {
                    UiPort::new(self.shared).model(Model::Remote(what)).await;
                }
                return decision;
            }
        }
    }
}

// ------------------------------------------------------------------------------------------

enum Leave {
    /// The user signed out.
    SignedOut,
    /// The session is gone (revoked, or the computer was removed).
    Lost,
}

/// The session's side of the station: sign-in, the skill, the station as the bot's computer,
/// and the router of the actions the app task passes on.
pub(crate) struct Cloud<'a, P: Platform> {
    hub: Rc<Hub<P>>,
    ui: UiPort<'static>,
    cc: &'static CloudConfig,
    session: &'a Session<'a, NetConnector<P>, Store<P>>,
    store: &'a Store<P>,
    prompt: &'a Prompt,
    events: &'a Events,
    chat: &'a dyn ChatPort,
    /// Who takes the actions the cloud side does not (the voice features, the conversations,
    /// the apps); `Some`: nobody.
    others: &'a dyn Fn(Action) -> Option<Action>,
    machine_id: String,
    label: String,
    skill: RefCell<SkillRecord>,
    /// The broker's standing permission, to set when it changes in Settings.
    permission: Signal<NoopRawMutex, Permission>,
    link_up: Cell<bool>,
}

/// The protocol client's configuration.
pub(crate) fn client_config<P: Platform>(hub: &Hub<P>, cc: &CloudConfig) -> ClientConfig {
    let mut client = ClientConfig {
        api_base: cc.api_base.into(),
        website_base: cc.website_base.into(),
        device_name: hub.caps.name.into(),
        ..ClientConfig::default()
    };
    if let Some(v) = cc.client_version {
        client.client_version = v.into();
    }
    // The backend has no TLS session resumption (every connection is a full RSA handshake,
    // seconds on this chip) and keeps an idle connection for at least four minutes: hold the
    // request connection that long instead of the protocol crate's 45 s.
    client.conn.max_idle = cc.conn_idle;
    client
}

impl<'a, P: Platform> Cloud<'a, P> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        hub: Rc<Hub<P>>,
        cc: &'static CloudConfig,
        session: &'a Session<'a, NetConnector<P>, Store<P>>,
        store: &'a Store<P>,
        prompt: &'a Prompt,
        events: &'a Events,
        chat: &'a dyn ChatPort,
        others: &'a dyn Fn(Action) -> Option<Action>,
        machine_id: String,
        label: String,
        skill: SkillRecord,
    ) -> Self {
        let ui = UiPort::new(hub.shared);
        Self {
            hub,
            ui,
            cc,
            session,
            store,
            prompt,
            events,
            chat,
            others,
            machine_id,
            label,
            skill: RefCell::new(skill),
            permission: Signal::new(),
            link_up: Cell::new(false),
        }
    }
}

fn permission_of(p: Permission) -> grokclient::computer::Permission {
    match p {
        Permission::Ask => grokclient::computer::Permission::Ask,
        Permission::Always => grokclient::computer::Permission::Always,
        Permission::Never => grokclient::computer::Permission::Never,
    }
}

impl<'a, P: Platform> Cloud<'a, P> {
    pub(crate) async fn main(&self, station: &'a FsStation) -> ! {
        // nothing to do until the station is online for the first time
        loop {
            match self.hub.cloud_cmd.receive().await {
                CloudCmd::Start => break,
                CloudCmd::Link(up) => self.link_up.set(up),
                CloudCmd::Action(a) => log::info!("cloud: not online yet, ignored {a:?}"),
            }
        }
        self.link_up.set(true);
        loop {
            // ---- who is using the station
            self.hub.set_cloud(uimodel::CloudState::Connecting);
            if self.cc.needs_clock {
                self.wait_for_clock().await;
            }
            let restored = match self.session.restore().await {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("cloud: stored session unreadable: {e:?}");
                    false
                }
            };
            if !restored {
                self.sign_in().await;
            }
            let name = self.who().await;
            // (who it is stays out of the log: a serial log gets passed on)
            log::info!("cloud: signed in");
            self.hub.set_account(Some(name.clone()));
            if !restored {
                self.ui
                    .model(Model::SignIn(SignInModel::Done { account: name }))
                    .await;
                Timer::after(Duration::from_millis(1500)).await;
            }
            // a record left behind by another account (its session was lost, not signed out)
            // says nothing about this one
            let stale = {
                let rec = self.skill.borrow();
                !rec.owner.is_empty() && rec.owner != self.owner()
            };
            if stale {
                log::info!("skill: the stored answer belongs to another account, forgotten");
                self.save_skill(SkillRecord::default()).await;
            }
            // the question is asked until it has been answered (also after a power cut on it)
            if !self.skill.borrow().asked {
                self.skill_consent().await;
            }
            self.hub.view.borrow_mut().skill = self.skill.borrow().state();
            let home = self.hub.view.borrow().home.clone();
            self.ui.model(Model::Home(home)).await;
            self.ui.go(Route::Home).await;

            // ---- be a computer until signed out
            let mut cfg = BrokerConfig {
                label: self.label.clone(),
                local_root: "/".into(),
                permission: permission_of(self.hub.view.borrow().permission),
                // "Deny" on the device is absolute, whatever the backend marks as approved
                never_is_final: true,
                max_upload_bytes: self.cc.max_upload_bytes,
                prompt_timeout: self.cc.prompt_timeout,
                ..BrokerConfig::default()
            };
            if let Some(tune) = self.cc.tune {
                tune(&mut cfg);
            }
            let broker = Broker::new(
                self.session,
                self.store,
                station,
                self.prompt,
                self.events,
                cfg,
            );
            let serve = async {
                let r = broker.run().await;
                log::warn!("cloud: the computer channel ended: {r:?}");
                // without a session there is nothing to retry with; otherwise wait and let
                // the outer loop decide (the token task reports a lost session)
                Timer::after(Duration::from_secs(5)).await;
            };
            let upkeep = async {
                let e = self.session.maintain().await;
                log::warn!("cloud: session lost: {e:?}");
            };
            // bots and chats belong to this account from here on
            self.chat.reset();
            self.chat.set_online(self.link_up.get());
            let leave = match select3(self.commands(&broker), upkeep, serve).await {
                Either3::First(leave) => leave,
                Either3::Second(()) | Either3::Third(()) => Leave::Lost,
            };
            self.chat.set_online(false);
            self.chat.reset();
            // (the conversations forget without a word: what the screens hold of this
            // account's bots — the unread count, the list — goes here)
            let home = {
                let mut view = self.hub.view.borrow_mut();
                view.home.unread = 0;
                view.home.clone()
            };
            self.ui.model(Model::Home(home)).await;
            self.ui
                .model(Model::Bots(uimodel::Listing::Items(Vec::new())))
                .await;
            drop(broker);
            self.ui
                .model(Model::Remote(uimodel::RemoteActivity::Idle))
                .await;
            let signed_out = matches!(leave, Leave::SignedOut);
            if signed_out {
                self.sign_out().await;
            }
            self.hub.set_account(None);
            self.hub.set_cloud(uimodel::CloudState::Unknown);
            if signed_out {
                log::info!("cloud: signed out");
            } else {
                log::info!("cloud: the session ended, sign-in again");
            }
        }
    }

    /// An action the station does not handle itself: the conversations take theirs.
    fn pass(&self, action: Action) {
        if let Some(other) = (self.others)(action) {
            log::debug!("cloud: no handler for {other:?}");
        }
    }

    /// With certificate dates checked no TLS connection can be made before the station knows
    /// the time: wait for the RTC's or the plain-HTTP time source's answer (the app task asks
    /// at every connect; ask again while waiting).
    async fn wait_for_clock(&self) {
        let mut waits = 0u32;
        while self.hub.now_unix().is_none() {
            if waits == 0 {
                log::warn!("cloud: no wall clock yet (certificates cannot be checked): waiting");
            }
            if waits == 2 {
                // tell the user as much as the station knows: the network does not answer
                self.ui.go(Route::SignIn).await;
                self.ui
                    .model(Model::SignIn(SignInModel::Failed(SignInFail::Network)))
                    .await;
            }
            waits += 1;
            self.hub.shared.time_request.signal(());
            Timer::after(Duration::from_secs(3)).await;
        }
    }

    /// The account's display name.
    async fn who(&self) -> String {
        match self.session.get_me().await {
            Ok(me) => me
                .email
                .filter(|e| !e.is_empty())
                .or(me.first_name.filter(|n| !n.is_empty()))
                .unwrap_or(me.auth_id),
            Err(e) => {
                log::warn!("cloud: GetMe: {e:?}");
                self.session
                    .account()
                    .and_then(|a| a.email)
                    .unwrap_or_else(|| String::from("your account"))
            }
        }
    }

    // ---------------------------------------------------------------------------- sign-in

    /// Show the sign-in screen until someone has signed in.
    async fn sign_in(&self) {
        self.hub.set_account(None);
        self.ui.go(Route::SignIn).await;
        loop {
            self.ui.model(Model::SignIn(SignInModel::Preparing)).await;
            // `begin_login` does not fail without a network: it falls back to a login without
            // a code, whose polls then fail. Show "no connection" instead of that code.
            if !self.reachable().await {
                self.ui
                    .model(Model::SignIn(SignInModel::Failed(SignInFail::Network)))
                    .await;
                // again when asked, when the link returns, or after a while
                let _ = with_timeout(Duration::from_secs(15), self.wait_restart()).await;
                continue;
            }
            let mut login = match self.session.begin_login().await {
                Ok(l) => l,
                Err(e) => {
                    // the device policy refused the login before it started
                    log::warn!("signin: cannot start: {e:?}");
                    self.ui
                        .model(Model::SignIn(SignInModel::Failed(SignInFail::Denied)))
                        .await;
                    self.wait_restart().await;
                    continue;
                }
            };
            log::info!("signin: code ready: {}", login.url);
            // (the QR code is encoded here and not by the UI's task: 0.4 s on the core that
            // also runs the audio)
            let qr = P::Frontend::signin_qr(&login.url, &self.hub.caps.screen_desc());
            self.ui
                .model(Model::SignIn(SignInModel::Code {
                    url: login.url.clone(),
                    code: login.short_code.clone().unwrap_or_default(),
                    expires_in_s: self.cc.login_lifetime.as_secs().min(u16::MAX as u64) as u16,
                    qr,
                }))
                .await;
            let waited = with_timeout(
                self.cc.login_lifetime,
                select(self.session.wait_login(&mut login), self.wait_restart()),
            )
            .await;
            let fail = match waited {
                Ok(Either::First(Ok(_account))) => return,
                Ok(Either::First(Err(GError::LoginDenied))) => SignInFail::Denied,
                Ok(Either::First(Err(e))) => {
                    log::warn!("signin: {e:?}");
                    match e {
                        GError::Connect | GError::Io | GError::Timeout => SignInFail::Network,
                        _ => SignInFail::Other,
                    }
                }
                Ok(Either::Second(())) => continue, // a new code was asked for
                Err(_) => SignInFail::Expired,
            };
            // polls that fail three times in a row end a login as "failed": if that was the
            // network, say so and try again without being asked
            let fail = match fail {
                SignInFail::Other if !self.reachable().await => SignInFail::Network,
                other => other,
            };
            self.ui
                .model(Model::SignIn(SignInModel::Failed(fail)))
                .await;
            if fail == SignInFail::Network {
                let _ = with_timeout(Duration::from_secs(15), self.wait_restart()).await;
            } else {
                self.wait_restart().await;
            }
        }
    }

    /// True if the backend answers (which also gives a station without a clock the time).
    async fn reachable(&self) -> bool {
        match self.session.sync_time().await {
            Err(e @ (GError::Connect | GError::Io | GError::Timeout)) => {
                log::warn!("signin: the server does not answer: {e:?}");
                false
            }
            _ => true,
        }
    }

    /// Wait until the user asks for a new code (or the link comes back).
    async fn wait_restart(&self) {
        loop {
            match self.hub.cloud_cmd.receive().await {
                CloudCmd::Action(Action::SignInStart) => return,
                CloudCmd::Link(up) => {
                    let was = self.link_up.replace(up);
                    if up && !was {
                        return;
                    }
                }
                CloudCmd::Start => {}
                CloudCmd::Action(other) => self.pass(other),
            }
        }
    }

    async fn sign_out(&self) {
        // take the skill away from the bots it was added to, then forget the account
        if self.skill.borrow().opted_in {
            self.remove_skill().await;
        }
        self.save_skill(SkillRecord::default()).await;
        if let Err(e) = self.session.logout().await {
            log::warn!("cloud: logout: {e:?}");
        }
    }

    // ---------------------------------------------------------------------------- skill

    /// A short digest that tells accounts apart (not the address, not the id).
    fn owner(&self) -> String {
        let mut scope = self.session.account_scope().unwrap_or_default();
        scope.truncate(16);
        scope
    }

    async fn save_skill(&self, mut rec: SkillRecord) {
        rec.owner = if rec.asked {
            self.owner()
        } else {
            String::new()
        };
        if let Err(e) = self.store.put(KEY_SKILL, &rec.to_bytes()).await {
            log::warn!("skill: cannot save state: {e:?}");
        }
        self.hub.view.borrow_mut().skill = rec.state();
        *self.skill.borrow_mut() = rec;
    }

    /// The question after the first sign-in: "add a skill for this station?".
    async fn skill_consent(&self) {
        self.ui.model(Model::Skill(SkillState::NotInstalled)).await;
        self.ui.go(Route::Skill).await;
        loop {
            match self.hub.cloud_cmd.receive().await {
                CloudCmd::Action(Action::SkillInstall) => {
                    if self.install_skill().await {
                        Timer::after(Duration::from_millis(1500)).await;
                        return;
                    }
                }
                CloudCmd::Action(Action::SkillSkip) => {
                    log::info!("skill: declined");
                    let mut rec = self.skill.borrow().clone();
                    rec.asked = true;
                    self.save_skill(rec).await;
                    return;
                }
                CloudCmd::Link(up) => self.link_up.set(up),
                CloudCmd::Start => {}
                CloudCmd::Action(other) => log::info!("skill: ignored {other:?}"),
            }
        }
    }

    /// Add (or update) the skill on every target bot. The user said yes, which also covers
    /// the fallback for a bot that refuses the skills RPC: asking it in its chat to learn the
    /// skill. Returns false (and shows the failure) if nothing could be done.
    async fn install_skill(&self) -> bool {
        self.ui.model(Model::Skill(SkillState::Installing)).await;
        let name = skill_text::skill_name(&self.machine_id);
        let description = skill_text::skill_description(self.hub.caps, &self.label);
        let marker = skill_text::version_marker();
        // the protocol helpers append the marker themselves
        let body = skill_text::skill_body(self.hub.caps, &self.label);
        let body = String::from(
            body.strip_suffix(marker.as_str())
                .unwrap_or(&body)
                .trim_end(),
        );
        let chats = Chats::new(self.session);
        let bots = match chats
            .list_bots(&ListLimits {
                max_items: 16,
                max_text: 0,
            })
            .await
        {
            Ok(b) => b,
            Err(e) => {
                log::warn!("skill: cannot list the bots: {e:?}");
                self.ui
                    .model(Model::Skill(SkillState::Failed(load_fail(&e))))
                    .await;
                return false;
            }
        };
        let skills = Skills::new(self.session);
        let mut rec = SkillRecord {
            asked: true,
            opted_in: true,
            version: skill_text::SKILL_VERSION,
            bots: Vec::new(),
            owner: String::new(),
        };
        let mut failed = None;
        for bot in skill_targets(&bots) {
            match skills
                .ensure_skill(&bot.agent_id, &name, &description, &body, &marker)
                .await
            {
                Ok(Ensured::Refused { refusal, .. }) => {
                    log::info!(
                        "skill: bot {} refuses the skills RPC ({refusal:?}): asking it in chat",
                        bot.name
                    );
                    let text = learn_skill_message(&name, &description, &body, &marker);
                    let rich = rich_text_doc("Learn a new skill: how to use my MicroStation");
                    let id = grokclient::session::uuid_v4(self.session.rng());
                    match chats
                        .resend(&ChatRef::main(&bot.agent_id), &text, &id, Some(&rich))
                        .await
                    {
                        Ok(_) => rec.bots.push((bot.agent_id.clone(), BotSkill::AskedInChat)),
                        Err(e) => failed = Some(e),
                    }
                }
                Ok(outcome) => {
                    log::info!("skill: bot {}: {outcome:?}", bot.name);
                    rec.bots.push((bot.agent_id.clone(), BotSkill::Installed));
                }
                Err(e) => {
                    log::warn!("skill: bot {}: {e:?}", bot.name);
                    failed = Some(e);
                }
            }
        }
        if let (Some(e), true) = (&failed, rec.bots.is_empty()) {
            self.ui
                .model(Model::Skill(SkillState::Failed(load_fail(e))))
                .await;
            return false;
        }
        log::info!(
            "skill: {name} v{} on {} bot(s)",
            rec.version,
            rec.bots.len()
        );
        self.save_skill(rec).await;
        let state = self.skill.borrow().state();
        self.ui.model(Model::Skill(state)).await;
        true
    }

    async fn remove_skill(&self) {
        let name = skill_text::skill_name(&self.machine_id);
        let skills = Skills::new(self.session);
        let bots = self.skill.borrow().bots.clone();
        for (agent, state) in bots {
            if state == BotSkill::Installed {
                match skills.remove_skill(&agent, &name).await {
                    Ok(found) => log::info!("skill: removed from {agent} (was there: {found})"),
                    Err(e) => log::warn!("skill: removing from {agent}: {e:?}"),
                }
            }
        }
        self.save_skill(SkillRecord {
            asked: true,
            ..SkillRecord::default()
        })
        .await;
    }

    // ---------------------------------------------------------------------------- online

    /// Serve the app task's commands while the broker runs.
    async fn commands<C, T, M, S, Q>(&self, broker: &Broker<'_, C, T, M, S, Q>) -> Leave
    where
        C: grokclient::http::Connector,
        T: grokclient::session::TokenStore,
        M: grokclient::computer::MachineStore,
        S: grokclient::computer::Station,
        Q: PermissionPrompt,
    {
        loop {
            let cmd = match select(self.hub.cloud_cmd.receive(), self.permission.wait()).await {
                Either::First(cmd) => cmd,
                Either::Second(p) => {
                    broker.set_permission(permission_of(p));
                    continue;
                }
            };
            match cmd {
                CloudCmd::Start => {}
                CloudCmd::Link(up) => {
                    self.link_up.set(up);
                    self.chat.set_online(up);
                    if !up {
                        self.hub.set_cloud(uimodel::CloudState::Offline);
                    }
                }
                CloudCmd::Action(action) => match action {
                    Action::SignOut => return Leave::SignedOut,
                    Action::SignInStart => {}
                    Action::SetPermissionMode(m) => broker.set_permission(match m {
                        uimodel::PermissionMode::Ask => grokclient::computer::Permission::Ask,
                        uimodel::PermissionMode::Always => grokclient::computer::Permission::Always,
                        uimodel::PermissionMode::Never => grokclient::computer::Permission::Never,
                    }),
                    Action::PermissionReply { id, reply } => self.prompt.reply.signal((
                        id,
                        match reply {
                            uimodel::PermissionReply::Once => Decision::AllowOnce,
                            uimodel::PermissionReply::Always => Decision::AllowAlways,
                            uimodel::PermissionReply::Deny => Decision::Deny,
                        },
                    )),
                    Action::SkillInstall => {
                        self.install_skill().await;
                    }
                    Action::SkillRemove => {
                        self.ui.model(Model::Skill(SkillState::Removing)).await;
                        self.remove_skill().await;
                        self.ui.model(Model::Skill(SkillState::NotInstalled)).await;
                    }
                    Action::SkillSkip => {}
                    other => self.pass(other),
                },
            }
        }
    }

    /// Turn the broker's events into what the user sees.
    pub(crate) async fn pump_events(&self) -> ! {
        loop {
            let event = match select(self.events.queue.receive(), self.prompt.stale.wait()).await {
                Either::First(event) => event,
                Either::Second(()) => {
                    // unless the next question is already up
                    if !self.prompt.asking.get() {
                        self.ui.model(Model::Permission(None)).await;
                    }
                    continue;
                }
            };
            match event {
                BrokerEvent::Connecting => self.hub.set_cloud(uimodel::CloudState::Connecting),
                BrokerEvent::Connected => {
                    log::info!("cloud: online as a computer");
                    self.hub.set_cloud(uimodel::CloudState::Online);
                }
                BrokerEvent::Reconnecting { delay_ms, reason } => {
                    log::info!("cloud: reconnecting in {delay_ms} ms ({reason})");
                    self.hub.set_cloud(if self.link_up.get() {
                        uimodel::CloudState::Connecting
                    } else {
                        uimodel::CloudState::Offline
                    });
                }
                BrokerEvent::RequestStarted {
                    id,
                    kind,
                    description,
                } => {
                    log::info!("cloud: request {id} {kind:?}: {description}");
                    self.hub.upd.bot_request(true);
                    self.hub.net_wanted();
                    // the banner has its own verb ("Bot runs: …"): give it the command or path
                    let subject = quoted(&description);
                    let what = match kind {
                        RequestKind::Read | RequestKind::List => {
                            uimodel::RemoteActivity::Read(subject)
                        }
                        RequestKind::Upload => uimodel::RemoteActivity::Upload(subject),
                        RequestKind::Download => uimodel::RemoteActivity::Download(subject),
                        _ => uimodel::RemoteActivity::Exec(subject),
                    };
                    if self.prompt.asking.get() {
                        // not allowed yet: no "bot runs …" over the question
                        *self.prompt.deferred.borrow_mut() = Some(what);
                    } else {
                        self.ui.model(Model::Remote(what)).await;
                    }
                }
                BrokerEvent::RequestFinished { id, ok } => {
                    log::info!("cloud: request {id} finished (ok: {ok})");
                    self.hub.upd.bot_request(false);
                    self.hub.net_wanted();
                    self.ui
                        .model(Model::Remote(uimodel::RemoteActivity::Idle))
                        .await;
                }
                BrokerEvent::PermissionChanged(p) => {
                    // "Always" from the dialog: Settings and the store follow
                    let mode = match p {
                        grokclient::computer::Permission::Ask => uimodel::PermissionMode::Ask,
                        grokclient::computer::Permission::Always => uimodel::PermissionMode::Always,
                        grokclient::computer::Permission::Never => uimodel::PermissionMode::Never,
                    };
                    let _ = self
                        .hub
                        .shared
                        .actions
                        .try_send(Action::SetPermissionMode(mode));
                }
                BrokerEvent::Stopped => {
                    self.hub.upd.bot_reset();
                    self.hub.set_cloud(uimodel::CloudState::Offline)
                }
                BrokerEvent::UploadProgress { .. } | BrokerEvent::DownloadProgress { .. } => {}
            }
        }
    }
}

/// What a request is about, from the broker's description of it (`Run "ls -la" in "/home"`,
/// `Read "/README.md"`, `Write "/home/a.bin" (2.0 MiB)`): the text between the first pair of
/// quotes, unescaped, on one line. A description without quotes is returned as it is.
fn quoted(description: &str) -> String {
    let Some(start) = description.find('"') else {
        return String::from(description);
    };
    let mut out = String::new();
    let mut chars = description[start + 1..].chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => break,
            '\\' => match chars.next() {
                Some('n' | 'r' | 't') => out.push(' '),
                Some(other) => out.push(other),
                None => break,
            },
            other => out.push(other),
        }
    }
    out
}

fn load_fail(e: &GError) -> LoadFail {
    match e {
        GError::Connect | GError::Io => LoadFail::Offline,
        GError::Timeout => LoadFail::Timeout,
        GError::NotLoggedIn | GError::SessionRevoked => LoadFail::Unauthorized,
        _ => LoadFail::Server,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_record_round_trip_and_the_form_without_an_owner() {
        let rec = SkillRecord {
            asked: true,
            opted_in: true,
            version: 3,
            bots: alloc::vec![
                ("bot-1".into(), BotSkill::Installed),
                ("bot-2".into(), BotSkill::AskedInChat),
            ],
            owner: "0123456789abcdef".into(),
        };
        let bytes = rec.to_bytes();
        assert_eq!(SkillRecord::from_bytes(&bytes), Some(rec.clone()));
        // as written before the owner was recorded
        let old = &bytes[..bytes.len() - 17];
        assert_eq!(
            SkillRecord::from_bytes(old),
            Some(SkillRecord {
                owner: String::new(),
                ..rec
            })
        );
        assert_eq!(SkillRecord::from_bytes(&bytes[..bytes.len() - 3]), None);
        assert_eq!(
            SkillRecord::from_bytes(&SkillRecord::default().to_bytes()),
            Some(SkillRecord::default())
        );
    }

    #[test]
    fn banner_subject_is_the_quoted_part_of_a_description() {
        assert_eq!(quoted(r#"Run "ls -la" in "/home""#), "ls -la");
        assert_eq!(
            quoted(r#"Run "echo \"a b\" > c\\d" in """#),
            r#"echo "a b" > c\d"#
        );
        assert_eq!(
            quoted(r#"Run "cat <<EOF\nline\nEOF" in "/""#),
            "cat <<EOF line EOF"
        );
        assert_eq!(quoted(r#"Write "/home/a.bin" (2.0 MiB)"#), "/home/a.bin");
        // cut by the broker's length limit, or not quoted at all
        assert_eq!(
            quoted(r#"Run "sleep 1; echo a very long comma…"#),
            "sleep 1; echo a very long comma…"
        );
        assert_eq!(quoted("Desktop automation"), "Desktop automation");
        assert_eq!(quoted(r#"Read "\"#), "");
    }
}
