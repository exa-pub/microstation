//! What the PRO-core side of the station shares: the platform parts that its services (WiFi
//! and settings, the session, the voice features, the shell, the apps, the updater) use, and
//! the little state they tell each other. One executor, so plain `Rc`, `RefCell` and no-op mutexes.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::Instant;
use uimodel::Action;

mod audio;
pub(crate) mod speech;
pub(crate) mod upd;

pub(crate) use audio::AudioOwner;

use crate::platform::{
    Battery, BoardCaps, Clock, LinkStatus, Platform, Power, ScanEntry,
};
use crate::settings::Permission;
use crate::{Config, Shared};

/// What the app task asks of the cloud side.
pub(crate) enum CloudCmd {
    /// The station is online: take over the screen (sign-in, or home).
    Start,
    /// The link came up or went away.
    Link(bool),
    /// A UI action the app task does not handle itself.
    Action(Action),
}

/// State one side publishes for the other (and for `/proc`).
pub(crate) struct View {
    pub link: LinkStatus,
    pub nets: Vec<ScanEntry>,
    pub battery: Option<Battery>,
    pub brightness: u8,
    pub permission: Permission,
    pub utc_offset_min: i16,
    /// Who is signed in.
    pub account: Option<String>,
    pub skill: uimodel::SkillState,
    pub cloud: uimodel::CloudState,
    /// "Hey Grok" as set in Settings.
    pub wake: crate::wake::WakeSettings,
    /// The shell asked for a fresh scan.
    pub scan_wanted: bool,
    /// Microphone / speaker activity of the conversations (status bar).
    pub audio: uimodel::AudioState,
    /// The home screen: the app that draws it (if any) and the unread count.
    pub home: uimodel::HomeModel,
}

/// What the station counts about the wake word (shown in `/proc/wake`).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct WakeStats {
    /// Detections of the local detector.
    pub heard: u32,
    /// ... ignored because no call was possible (not signed in, offline, a call is on).
    pub ignored: u32,
    /// Clips sent to speech-to-text.
    pub sent: u32,
    /// ... that the service heard as the phrase.
    pub confirmed: u32,
    /// ... that it heard as something else (the countdown was withdrawn).
    pub rejected: u32,
    /// ... that got no answer in time (the call went ahead).
    pub unanswered: u32,
    /// Detections not sent because of the rate limit.
    pub unsent: u32,
    /// "Calling …" / "Listening …" the user cancelled.
    pub cancelled: u32,
    /// Calls that went live.
    pub calls: u32,
    /// Messages sent to the bot.
    pub messages: u32,
    /// Nothing (intelligible) was said behind the phrase.
    pub empty: u32,
    /// Milliseconds of buffered speech handed to the last call.
    pub last_buffered_ms: u32,
}

pub(crate) struct Hub<P: Platform> {
    pub shared: &'static Shared,
    pub caps: &'static BoardCaps,
    pub cfg: &'static Config,
    pub kv: Mutex<NoopRawMutex, P::Kv>,
    clock: Mutex<NoopRawMutex, P::Clock>,
    /// (Unix milliseconds, when): the wall clock, readable without waiting.
    wall: Cell<Option<(u64, Instant)>>,
    pub rng: RefCell<P::Rng>,
    pub power: Mutex<NoopRawMutex, P::Power>,
    pub net: P::Net,
    pub sys: P::Sys,
    pub screen: P::Screen,
    pub inject: P::Inject,
    pub view: RefCell<View>,
    pub cloud_cmd: Channel<NoopRawMutex, CloudCmd, 8>,
    /// "Look at `view` again": status changed, or a scan is wanted.
    pub poke: Signal<NoopRawMutex, ()>,
    /// A scan finished (for the shell's `wifi scan`).
    pub scan_done: Signal<NoopRawMutex, ()>,
    /// Who uses the microphone or the speaker.
    audio_owner: Cell<AudioOwner>,
    /// A call is on: the audio devices stay with it between its turns.
    pub in_call: Cell<bool>,
    /// The audio task has been given its detector.
    wake_built: Cell<bool>,
    pub wake_stats: RefCell<WakeStats>,
    /// Dictation or a call wants or has the audio devices.
    voice_busy: Cell<bool>,
    /// Streams the voice features hold (`voice/chat.rs`: a microphone and a speaker lease).
    pub voice_leases: Cell<u8>,
    /// When something that the radio must be awake for began, went on or ended last
    /// ([`Hub::net_wanted`]).
    net_last: Cell<Instant>,
    /// ... and when that changes (for the app service: its apps lose their sound meanwhile).
    pub voice_changed: Signal<NoopRawMutex, bool>,
    /// What the station is asked to say (`voice/speech.rs`).
    pub speech: speech::SpeechPort,
    /// Firmware self-update: the snapshot, the user's answers, what "idle" needs to know.
    pub upd: upd::UpdHub,
}

impl<P: Platform> Hub<P> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        shared: &'static Shared,
        caps: &'static BoardCaps,
        cfg: &'static Config,
        kv: P::Kv,
        clock: P::Clock,
        rng: P::Rng,
        power: P::Power,
        net: P::Net,
        sys: P::Sys,
        screen: P::Screen,
        inject: P::Inject,
    ) -> Rc<Self> {
        // an RTC that says "before this firmware was built" lost its time: unknown
        let rtc = clock.now_unix();
        if rtc.is_some_and(|t| !crate::time::plausible(t, cfg.build_unix)) {
            log::warn!("time: the RTC is behind the build date, not used");
        }
        let wall = rtc
            .filter(|t| crate::time::plausible(*t, cfg.build_unix))
            .map(|s| (s * 1000, Instant::now()));
        Rc::new(Self {
            shared,
            caps,
            cfg,
            kv: Mutex::new(kv),
            clock: Mutex::new(clock),
            wall: Cell::new(wall),
            rng: RefCell::new(rng),
            power: Mutex::new(power),
            net,
            sys,
            screen,
            inject,
            view: RefCell::new(View {
                link: LinkStatus::Down,
                nets: Vec::new(),
                battery: None,
                brightness: 80,
                permission: Permission::Ask,
                utc_offset_min: 0,
                account: None,
                skill: uimodel::SkillState::NotInstalled,
                cloud: uimodel::CloudState::Unknown,
                wake: crate::wake::WakeSettings::default(),
                scan_wanted: false,
                audio: uimodel::AudioState::Idle,
                home: uimodel::HomeModel::default(),
            }),
            cloud_cmd: Channel::new(),
            poke: Signal::new(),
            scan_done: Signal::new(),
            audio_owner: Cell::new(AudioOwner::Free),
            in_call: Cell::new(false),
            wake_built: Cell::new(false),
            wake_stats: RefCell::new(Default::default()),
            voice_busy: Cell::new(false),
            voice_leases: Cell::new(0),
            net_last: Cell::new(Instant::now()),
            voice_changed: Signal::new(),
            speech: speech::SpeechPort::new(),
            upd: upd::UpdHub::new(),
        })
    }

    /// Something is happening on the station: the radio must not sleep now, nor for
    /// [`crate::wifi::POWER_SAVE_AFTER`] from here. Said when it begins, as it goes on and when
    /// it ends by a bot's request, the audio devices' users (a dictation, a call, the wake
    /// word, a reply that is spoken), a chat that loads or grows, the updater. The app task
    /// counts the quiet time from the last of these, and wakes the radio at once if it had
    /// been allowed to sleep.
    pub fn net_wanted(&self) {
        self.net_last.set(Instant::now());
        if self
            .shared
            .radio_dozes
            .load(core::sync::atomic::Ordering::Relaxed)
        {
            self.poke.signal(());
        }
    }

    /// When [`Hub::net_wanted`] was said last.
    pub fn net_wanted_at(&self) -> Instant {
        self.net_last.get()
    }

    /// [`Hub::net_wanted`] for somebody who opens a connection next: the app task gets its
    /// turn first, so the radio has been told to wake before the connection is opened.
    pub async fn net_wanted_first(&self) {
        self.net_wanted();
        for _ in 0..8 {
            if !self
                .shared
                .radio_dozes
                .load(core::sync::atomic::Ordering::Relaxed)
            {
                break;
            }
            embassy_futures::yield_now().await;
        }
    }

    /// A view model for the UI from code that cannot wait (the queue is long; a full one
    /// loses it, with a line in the log).
    pub fn tell_ui(&self, model: uimodel::Model) {
        if !self.shared.try_send_ui(crate::UiMsg::Model(model)) {
            log::warn!("ui: a view model was lost (queue full)");
        }
    }

    /// The board's short physical acknowledgement (`Power::nudge`: the vibration motor on the
    /// Core2).
    pub async fn nudge(&self) {
        self.power.lock().await.nudge().await;
        log::info!(
            "{}",
            if self.caps.vibration {
                "haptic: buzz"
            } else {
                "nudge"
            }
        );
    }

    /// Unix time in milliseconds, if known.
    pub fn now_unix_ms(&self) -> Option<u64> {
        self.wall
            .get()
            .map(|(ms, at)| ms + at.elapsed().as_millis())
    }

    /// Unix time in seconds, if known.
    pub fn now_unix(&self) -> Option<u64> {
        self.now_unix_ms().map(|ms| ms / 1000)
    }

    /// Set the wall clock now (cheap, synchronous); the RTC follows through [`Hub::set_unix`].
    pub fn note_unix_ms(&self, ms: u64) {
        if crate::time::plausible(ms / 1000, self.cfg.build_unix) {
            self.wall.set(Some((ms, Instant::now())));
        } else {
            log::warn!("time: a clock source says it is before the build date, ignored");
        }
    }

    /// Set the wall clock and the board's RTC.
    pub async fn set_unix(&self, unix_s: u64) {
        if crate::time::plausible(unix_s, self.cfg.build_unix) {
            self.note_unix_ms(unix_s * 1000);
            self.clock.lock().await.set_unix(unix_s).await;
        }
    }

    /// Change what the status bar and Settings show about the cloud.
    pub fn set_cloud(&self, state: uimodel::CloudState) {
        if state == uimodel::CloudState::Online {
            // (the health evidence of a firmware on trial)
            self.upd.backend_ok();
        }
        if self.view.borrow().cloud != state {
            self.view.borrow_mut().cloud = state;
            self.poke.signal(());
            self.rearm_wake();
        }
    }

    /// Tell the audio task whether to listen for the wake word: only when the user wants it,
    /// the board has a microphone and a call could be made (signed in, online).
    pub fn rearm_wake(&self) {
        let view = self.view.borrow();
        // (not during a call: between its turns the devices are free for moments only)
        let armed = self.caps.audio.mic
            && self.caps.audio.speaker
            && view.account.is_some()
            && view.cloud == uimodel::CloudState::Online
            && !self.in_call.get();
        let mode = crate::wake::wake_mode(view.wake, armed, crate::wake::CLOUD_CONFIRM);
        let was = self
            .shared
            .wake_mode
            .swap(mode, core::sync::atomic::Ordering::AcqRel);
        if was != mode {
            log::info!("wake: listening mode {mode}");
            if mode != 0 && !self.wake_built.replace(true) {
                // (built here: this core's stack has room for it)
                self.shared
                    .wake_state
                    .signal(crate::wake::WakeState::boxed());
            }
            self.shared.wake_poke.signal(());
        }
    }

    /// The signed-in account's display name.
    pub fn set_account(&self, account: Option<String>) {
        self.view.borrow_mut().account = account;
        self.rearm_wake();
    }
}

/// What the services need of the conversations (`convo::Conversations` without its type
/// parameters).
pub(crate) trait ChatPort {
    /// Offer a UI action; `Some` = not a conversation action.
    fn action(&self, action: Action) -> Option<Action>;
    /// The backend can be reached with a signed-in session, or not.
    fn set_online(&self, online: bool);
    /// The account changed.
    fn reset(&self);
    /// End a call that is being set up or is up, without a trace (no record, no row).
    fn abort_call(&self);
    /// Open the bot's chat and send `text` as a message whose replies will be spoken.
    fn send_voice(&self, bot: u32, text: String);
    /// No more replies to that message are spoken.
    fn end_spoken(&self);
}

impl<C, T, Q> ChatPort for convo::Conversations<'_, '_, C, T, Q>
where
    C: grokclient::http::Connector,
    T: grokclient::session::TokenStore,
    Q: convo::Platform,
{
    fn action(&self, action: Action) -> Option<Action> {
        convo::Conversations::action(self, action)
    }

    fn set_online(&self, online: bool) {
        convo::Conversations::set_online(self, online)
    }

    fn reset(&self) {
        convo::Conversations::reset(self)
    }

    fn abort_call(&self) {
        convo::Conversations::abort_call(self)
    }

    fn send_voice(&self, bot: u32, text: String) {
        convo::Conversations::send_voice(self, bot, text)
    }

    fn end_spoken(&self) {
        convo::Conversations::end_spoken(self)
    }
}
