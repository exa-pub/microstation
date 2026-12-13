//! The contract with `crates/station`: input [`Event`]s (touch, keys, ticks
//! and typed view-model updates) and output [`Action`]s.
//!
//! A frontend never performs I/O. The station feeds events into
//! [`crate::Frontend::handle_at`], executes the returned actions, and answers with
//! model updates. Bots, sessions, transcript rows and permission requests are
//! referred to by opaque `u32` handles chosen by the station.

use alloc::string::String;
use alloc::vec::Vec;

/// Hardware keys. On the Core2 these are the three capacitive buttons
/// below the screen; on the e-paper board BOOT is `A` and PWR is `B`. See
/// [`crate::Keys`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// Left (or first) key.
    A,
    /// Middle (or second) key.
    B,
    /// Right key.
    C,
}

/// Phase of a touch contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    /// Finger moved while down.
    Move,
    /// Finger lifted.
    Up,
    /// Contact lost (treated as a lift without a tap).
    Cancel,
}

/// Top-level screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Splash while the station starts.
    Boot,
    /// WiFi setup (list, password by sound, connecting, failure).
    Wifi,
    /// Grok sign-in (QR and verification code).
    SignIn,
    /// Offer to add the station's skill to the user's Grok Bot (setup step
    /// after sign-in; also opened from Settings).
    Skill,
    /// Home: the app/screensaver surface.
    Home,
    Bots,
    /// Chats (sessions) of one bot.
    Sessions,
    /// Chat transcript with dictation.
    Chat,
    Call,
    /// Settings (with account and about pages).
    Settings,
    /// A foreground app ([`Model::App`]): the app surface with the system
    /// status bar (windowed) or nothing of the UI at all (fullscreen).
    /// [`Event::Go`]`(Route::App)` puts it **on top of** the current screen
    /// (the one exception to "resets the back stack"), so leaving the app
    /// returns to where the user was.
    App,
}

/// Everything the UI reacts to.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Monotonic time in milliseconds (wrapping). Drives animations, kinetic
    /// scrolling, timers and countdowns; see [`crate::Frontend::tick_interval_ms`].
    Tick(u32),
    /// Touch sample in screen coordinates.
    Touch {
        phase: TouchPhase,
        x: i16,
        y: i16,
    },
    /// Key edge. Long presses are detected by the UI from the edges and ticks.
    Key {
        key: Key,
        /// True on press, false on release.
        down: bool,
    },
    /// Station-driven navigation: makes `Route` the root screen (the back
    /// stack is reset). Used for the setup flow (Boot → Wifi → SignIn → Home).
    ///
    /// [`Route::App`] is different: it is shown on top of the current
    /// screen and the back stack is kept; it is ignored while no foreground
    /// app is set with [`Model::App`].
    Go(Route),
    Model(Model),
}

/// Typed view-model updates. Sending an update for a screen that is not
/// visible is fine: the state is kept (bounded) and shown when it is.
#[derive(Debug, Clone, PartialEq)]
pub enum Model {
    /// Status bar contents.
    Status(Status),
    /// Current audio levels 0 ..= 100. Send at 15–25 Hz while the WiFi
    /// password is awaited, during dictation and during a call (on
    /// half-duplex boards the inactive side is simply 0).
    AudioLevel {
        mic: u8,
        speaker: u8,
    },
    /// Boot progress line (free text, already localised by the station, or
    /// empty for the default).
    Boot(String),
    /// WiFi scan/connection state.
    Wifi(WifiModel),
    /// Acoustic password transfer state.
    Sonic(SonicModel),
    SignIn(SignInModel),
    /// State of the station's skill in the user's Grok Bot.
    Skill(SkillState),
    /// Home screen contents.
    Home(HomeModel),
    Bots(Listing<BotItem>),
    /// How a bot is pictured (generated character or uploaded image). May
    /// arrive at any time, before or after the bots list; kept for up to
    /// [`crate::MAX_LIST_ITEMS`] bots. Without it the UI derives a
    /// character from the bot's name.
    BotAvatar {
        /// Bot handle (as in [`BotItem::id`]).
        bot: u32,
        avatar: crate::Avatar,
    },
    /// Sessions of the bot opened last.
    Sessions(Listing<SessionItem>),
    /// Chat transcript window updates.
    Chat(ChatUpdate),
    /// Dictation progress.
    Dictation(DictationModel),
    /// Voice call state.
    Call(CallModel),
    /// Live caption of a call.
    Caption(Caption),
    /// The bot's answer was cut off: by a tap ([`Action::CallInterrupt`]) or because the
    /// user talked over it (barge-in, heard by the station or by the service). It comes
    /// before the [`Model::Call`] of the phase that follows. An answer that is played to its
    /// end sends none: `Speaking` → `Listening` alone is the bot finishing its turn.
    CallCut,
    /// What the bot is doing on the station right now.
    Remote(RemoteActivity),
    /// A permission prompt to show (`None` withdraws the current one).
    Permission(Option<PermissionRequest>),
    /// Settings values.
    Settings(SettingsModel),
    /// Debug switch: draw [`RowKind::Tool`] rows in the transcript
    /// (default off).
    ShowToolRows(bool),
    /// A transient message.
    Toast(ToastKind, String),
    /// The foreground app (`None` = there is none any more: the app route
    /// is closed if it is open, and the user is back where they were).
    /// Setting an app does not show it: follow with [`Event::Go`]`(`[`Route::App`]`)`.
    App(Option<AppModel>),
    /// The station's UTC offset in minutes (default 0), shown in Settings
    /// → "Time zone". Send it with the settings and after it changed.
    UtcOffset(i16),
    /// Wake word settings for Settings → "Hey Grok", "Hey Grok action" and
    /// "Sensitivity": `Some(..)` shows the rows, `None` (the default) hides
    /// them (the station has no wake word).
    WakeWord(Option<WakeSettings>),
    /// The wake-word detector is armed (listening for "Hey Grok") or not:
    /// a small ear in the status bar. Default `false`. It toggles whenever
    /// something else takes the microphone; only the bar is repainted.
    WakeListening(bool),
    /// The wake word was heard: show the cancellable overlay on top of
    /// whatever is showing — "Calling <bot>…" or "Listening…", by
    /// [`WakeCall::kind`] (`None` withdraws it without an action and
    /// without leaving the current screen).
    ///
    /// With [`WakeCall::seconds`]` == 0` (the normal case) it stays until
    /// the station withdraws it or sends [`Model::WakeProceed`], or the
    /// user cancels ([`Action::WakeCallCancel`]). With `seconds > 0` the UI
    /// counts down by itself and answers with exactly one of
    /// [`Action::WakeCallCancel`] and [`Action::WakeCallGo`], unless it is
    /// withdrawn first.
    WakeCall(Option<WakeCall>),
    /// What the wake overlay announced is ready (ignored while no overlay
    /// shows): the overlay closes and, by its [`WakeCall::kind`], the call
    /// screen or the bot's chat comes up **on top of the current screen**.
    /// No action is emitted — the station has already started the call
    /// ([`Model::Call`] updates received while the overlay showed are what
    /// the call screen shows) or opens the chat itself
    /// ([`ChatUpdate::Open`], before or after this).
    WakeProceed,
    /// Self-update: `Some(..)` shows the update rows on Settings → About
    /// and Settings → "Firmware updates"; `None` (the default) hides them
    /// (the station cannot update itself).
    Update(Option<UpdateModel>),
    /// A question or notice of the updater: a modal dialog on top of
    /// everything, like the permission prompt (which wins while both are
    /// up). `None` withdraws it without an action. Every `Some(..)` is
    /// answered with exactly one action unless it is withdrawn first; the
    /// UI has no time-out.
    UpdateAsk(Option<UpdateQuestion>),
    /// Push-to-talk to the main bot ([`Action::TalkStart`]): where the
    /// exchange is. `None`: over (the frontend returns to where it was).
    /// The touch UI ignores it.
    Talk(Option<TalkModel>),
}

/// A push-to-talk exchange ([`Model::Talk`]): the user holds a key and
/// speaks, the release sends it, the bot's reply is spoken and shown. Each
/// update carries what the screen needs (what was heard, the reply).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TalkModel {
    /// The key is held: recording.
    Recording,
    /// Released: the speech service is recognising.
    Recognising,
    /// The message went out; the bot works on it.
    Thinking {
        /// What was recognised (and sent).
        heard: String,
    },
    /// The replies are being spoken (the bot often answers in several
    /// messages): shown with the one being spoken, and kept between them
    /// while more may come.
    Answering {
        /// What was recognised.
        heard: String,
        /// The bot's reply being spoken (or the last one).
        reply: String,
    },
    /// The replies are over (the bot fell silent, or the user stopped the
    /// speech): the last one's text stays.
    Answered {
        /// What was recognised.
        heard: String,
        /// The bot's reply.
        reply: String,
    },
    /// Nothing recognised, or no connection.
    Failed(TalkFail),
}

/// Why push-to-talk produced nothing ([`TalkModel::Failed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TalkFail {
    /// "Didn't catch that": no speech, or nothing recognisable.
    NoSpeech,
    /// "No connection": offline, signed out, or the service did not answer.
    Offline,
}

/// WiFi indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WifiLevel {
    /// Not connected.
    #[default]
    Off,
    /// Associating / waiting for an address.
    Connecting,
    /// Connected with 0 ..= 4 bars.
    Bars(u8),
}

/// Connection to the Grok backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloudState {
    /// Not signed in or not applicable: nothing is shown.
    #[default]
    Unknown,
    /// No connection.
    Offline,
    /// Connecting or reconnecting.
    Connecting,
    /// Registered and reachable.
    Online,
}

/// Audio activity indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioState {
    /// Neither.
    #[default]
    Idle,
    /// The microphone is live.
    Recording,
    /// The speaker is playing.
    Playing,
}

/// Status bar model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Status {
    /// Wall clock (hour, minute), if known.
    pub time: Option<(u8, u8)>,
    /// Date as (weekday 0 = Monday ..= 6, day 1..=31, month 1..=12), if known.
    pub date: Option<(u8, u8, u8)>,
    pub wifi: WifiLevel,
    /// Battery percentage, if a battery is present.
    pub battery: Option<u8>,
    /// External power connected.
    pub charging: bool,
    /// Backend connection.
    pub cloud: CloudState,
    /// Microphone/speaker activity.
    pub audio: AudioState,
}

/// One scanned network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiNet {
    /// SSID (UTF-8, lossy).
    pub ssid: String,
    /// Signal 0 ..= 4.
    pub bars: u8,
    /// Needs a password.
    pub secured: bool,
    /// Credentials are stored.
    pub saved: bool,
    /// Currently connected to it.
    pub connected: bool,
}

/// Why a connection attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiFail {
    /// Authentication failed.
    WrongPassword,
    /// The network disappeared.
    NotFound,
    /// No response in time.
    Timeout,
    /// Associated but got no address.
    NoAddress,
    /// Anything else.
    Other,
}

/// WiFi state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WifiModel {
    /// A scan is running (the previous list stays visible).
    Scanning,
    /// Scan results, strongest first (at most [`crate::MAX_LIST_ITEMS`] are kept).
    Networks(Vec<WifiNet>),
    /// Connecting to a network.
    Connecting { ssid: String },
    /// Connected. The station then usually navigates on with [`Event::Go`].
    Connected { ssid: String },
    /// The attempt failed.
    Failed { ssid: String, reason: WifiFail },
    /// A saved network could not be joined; the station goes on trying by itself. Offers
    /// "Retry now" and "Other network", never the password.
    Retrying {
        ssid: String,
        /// What the last attempt ended with.
        reason: WifiFail,
    },
    /// The access point refused the stored password several times in a row. Offers "Try
    /// again" next to "Enter password".
    Rejected { ssid: String },
}

/// Phase of the acoustic receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SonicPhase {
    /// Listening, nothing detected yet.
    Waiting,
    /// Preamble found (sync).
    Hearing,
    /// Receiving data: progress 0 ..= 100.
    Receiving(u8),
    /// A frame arrived but could not be decoded or decrypted; still listening.
    Failed,
    /// The password was received and decrypted.
    Done,
}

/// Acoustic password transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SonicModel {
    /// The session is ready: show this URL as a QR code and start listening.
    Invite {
        /// URL of the password page (60–100 characters).
        url: String,
        /// The code for `url`, encoded by the sender ([`crate::Frontend::sonic_qr`]):
        /// encoding takes 0.1 s on an ESP32, and the UI's task shares its core with the
        /// audio. `None` = the UI encodes it itself.
        qr: Option<crate::Qr>,
    },
    /// Receiver progress.
    Phase(SonicPhase),
}

/// Why sign-in failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInFail {
    /// The code expired before it was confirmed.
    Expired,
    /// No connection to the backend.
    Network,
    /// The login was rejected.
    Denied,
    /// Anything else.
    Other,
}

/// Sign-in state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInModel {
    /// Registering the login intent.
    Preparing,
    /// Show the QR and the code and poll.
    Code {
        /// Login URL for the QR code (about 190 bytes).
        url: String,
        /// Short verification code, e.g. `ABCD-1234`.
        code: String,
        /// Seconds until the code expires (0 = no countdown).
        expires_in_s: u16,
        /// The code for `url`, encoded by the sender ([`crate::Frontend::signin_qr`]; 0.4 s
        /// on an ESP32). `None` = the UI encodes it itself.
        qr: Option<crate::Qr>,
    },
    /// Signed in.
    Done {
        /// Account name or e-mail.
        account: String,
    },
    Failed(SignInFail),
}

/// State of the skill that teaches the user's bots what this station can
/// do. Send it when it becomes known, whenever it changes, and along with
/// [`SettingsModel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillState {
    /// The skill is not installed (the default): the screen asks.
    #[default]
    NotInstalled,
    /// Installation or update in progress.
    Installing,
    /// Removal in progress.
    Removing,
    Installed {
        /// A newer version of the skill can be installed.
        update_available: bool,
    },
    /// Installing, updating or removing failed.
    Failed(LoadFail),
}

/// Home screen model.
///
/// Home is the idle screen: the station returns to it with
/// [`Event::Go`]`(`[`Route::Home`]`)` (after inactivity, or when the user
/// backs out of everything). By default it shows the built-in clock. When
/// the bot — or the user — has set a home app, that app draws the home area
/// instead; Settings → "Home screen" shows which one is active and leads
/// back to the clock ([`Action::HomeUseClock`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HomeModel {
    /// The running home app, if any. Without one the UI draws a clock.
    pub app: Option<HomeApp>,
    /// Total unread messages (shown on the clock face).
    pub unread: u16,
}

/// A running home/screensaver app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeApp {
    /// Its name (status bar title).
    pub name: String,
    /// Fullscreen: the UI draws nothing. Otherwise the app owns the area
    /// below the status bar.
    pub fullscreen: bool,
}

/// A foreground app: a program the bot or the user started with `run`,
/// shown on [`Route::App`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppModel {
    /// Its name (status bar title, app menu; echoed in [`Action::AppStop`]).
    pub name: String,
    /// Fullscreen: the UI draws nothing. Otherwise the UI draws the status
    /// bar and the app owns the area below it.
    pub fullscreen: bool,
}

/// Whose turn the app surface is ([`crate::AppSurface::owner`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppOwner {
    /// The home app ([`HomeModel::app`]) on [`Route::Home`].
    Home,
    /// The foreground app ([`Model::App`]) on [`Route::App`].
    Foreground,
}

/// How a key press reaches an app ([`Action::AppKey`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPhase {
    /// The key went down (keys without a system long-press: edges are
    /// forwarded as they happen).
    Down,
    /// The key was released.
    Up,
    /// A complete short press, reported when the key is released: deliver
    /// a press immediately followed by a release. Used for keys whose long
    /// press belongs to the system, so that the beginning of a system
    /// gesture never reaches the app.
    Click,
}

/// How easily the wake word triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WakeSensitivity {
    /// Triggers easily (more false alarms).
    Relaxed,
    /// The balanced default.
    #[default]
    Default,
    /// Only on a clear "Hey Grok" (may need repeating).
    Strict,
}

/// What "Hey Grok" does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WakeAction {
    /// Call the main bot.
    #[default]
    Call,
    /// Dictate a message for the main bot.
    Message,
}

/// Wake word settings ([`Model::WakeWord`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WakeSettings {
    /// Listening for the wake word is switched on.
    pub enabled: bool,
    /// Detection threshold.
    pub sensitivity: WakeSensitivity,
    /// What happens when it is heard.
    pub action: WakeAction,
}

/// What the wake word started ([`Model::WakeCall`]): a call that is being
/// set up, or a message that is being dictated.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WakeCall {
    /// Handle of the bot (as in [`BotItem::id`]; picks the avatar).
    pub bot: u32,
    /// Its name ("Calling <name>…" / "Message for <name>", then the title
    /// of the call screen or the chat).
    pub name: String,
    /// 0: no countdown — the overlay stays until [`Model::WakeProceed`],
    /// a withdrawal or the user's cancel. Otherwise the length of a
    /// countdown in seconds that ends in [`Action::WakeCallGo`]; it starts
    /// with the first [`Event::Tick`] after the model arrived.
    pub seconds: u8,
    /// What is starting: selects the text and what
    /// [`Model::WakeProceed`] shows.
    pub kind: WakeAction,
}

/// When new firmware is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateMode {
    /// Download and restart by itself.
    #[default]
    Automatic,
    /// Download, then ask before restarting.
    Ask,
    /// Never check.
    Off,
}

/// What the updater is doing (the line under "Check now" on About).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateState {
    /// Nothing to say.
    #[default]
    Idle,
    /// "Checking…"
    Checking,
    /// "Up to date"
    UpToDate,
    /// "Downloading 1.5.0 · 43 %" (and the "Updating 43 %" chip in the
    /// status bar of colour boards).
    Downloading {
        /// Version being downloaded.
        version: String,
        /// Progress 0 ..= 100.
        percent: u8,
    },
    /// "Ready: restart to update" — activating the line emits
    /// [`Action::UpdateRestart`]`(true)`.
    Ready {
        /// Version that is staged.
        version: String,
    },
    /// "Verifying new firmware" (the running image is on trial).
    Verifying,
    /// Shown verbatim, e.g. "Last update failed: 1.5.0 did not start
    /// properly" (two lines at most).
    Failed(String),
}

/// Self-update state and settings ([`Model::Update`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateModel {
    /// Running firmware, e.g. "1.4.0".
    pub version: String,
    /// The board's name, e.g. "M5Stack Core2 v1.3".
    pub board: String,
    /// Running slot, e.g. "ota_0".
    pub slot: String,
    /// When updates are installed (Settings → "Firmware updates").
    pub mode: UpdateMode,
    /// "Release candidates": the station also takes pre-releases (off by default).
    pub candidates: bool,
    /// What the updater is doing.
    pub state: UpdateState,
    /// Offer "Re-install <version>" on About (a check found nothing newer).
    pub reinstall: bool,
}

/// A question or notice of the updater ([`Model::UpdateAsk`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateQuestion {
    /// Ask mode: "Restart to update to 1.5.0?" — Later / Restart →
    /// [`Action::UpdateRestart`].
    Restart {
        /// Version that is staged.
        version: String,
    },
    /// A bot wants to install a package: "Install firmware 1.5.0 from the
    /// bot?", "running 1.4.0" and, with `older`, "older than the running
    /// version" — Cancel / Install → [`Action::InstallAnswer`].
    Install {
        /// Version of the package.
        version: String,
        /// Running version.
        running: String,
        /// The package is older than what runs.
        older: bool,
    },
    /// A notice, shown verbatim ("Update 1.5.0 did not start properly.
    /// Still on 1.4.0.") — OK → [`Action::UpdateNoticeSeen`].
    Notice(String),
}

/// Why a list or chat could not be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadFail {
    /// No network.
    Offline,
    /// The request timed out.
    Timeout,
    /// The session is no longer valid.
    Unauthorized,
    /// Server-side error.
    Server,
}

/// A list in one of its states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing<T> {
    /// Loading (an already shown list stays visible with a progress bar).
    Loading,
    /// The items (at most [`crate::MAX_LIST_ITEMS`] are kept).
    Items(Vec<T>),
    /// Loading failed.
    Failed(LoadFail),
}

/// A bot in the bots list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotItem {
    /// Station handle.
    pub id: u32,
    /// Display name.
    pub name: String,
    /// Last message preview (one line; may be empty).
    pub preview: String,
    /// Seconds since the last activity, if known.
    pub age_s: Option<u32>,
    /// Unread messages (any value above zero shows the unread dot; the
    /// number itself is not displayed, as in the app).
    pub unread: u16,
    /// The bot is working on a reply right now (its avatar turns into
    /// three dots).
    pub running: bool,
    /// Colour hint as `0xRRGGBB` for the fallback character drawn while no
    /// [`Model::BotAvatar`] is known for this bot (0 = derive from the name).
    pub color: u32,
}

/// Kind of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// The bot's main chat.
    Main,
    /// Direct chat.
    Direct,
    /// Group chat.
    Group,
    /// Any other external conversation.
    External,
    /// Slack direct message with the bot.
    SlackDm,
    /// Thread in a Slack channel.
    SlackThread,
    /// Microsoft Teams direct message.
    TeamsDm,
    /// Thread in a Microsoft Teams channel.
    TeamsThread,
    /// Microsoft Teams group chat.
    TeamsGroup,
}

/// A chat (session) of a bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionItem {
    /// Station handle.
    pub id: u32,
    /// Kind (icon and default title).
    pub kind: SessionKind,
    /// Title (empty = default for the kind).
    pub title: String,
    /// Last message preview (may be empty).
    pub preview: String,
    /// Seconds since the last activity, if known.
    pub age_s: Option<u32>,
    /// Unread messages.
    pub unread: u16,
}

/// Kind of a transcript row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// The user's message (plain text, right-aligned bubble).
    User,
    /// The bot's reply (markdown, left-aligned bubble).
    Bot,
    /// Tool activity, one line. **Not drawn by default** — the app does
    /// not show tool calls in the transcript either, only the live status
    /// line; send [`Model::ShowToolRows`]`(true)` to see them (debugging).
    Tool,
    /// System notice or time separator ("Today 4:11 AM"): centred, small.
    Notice,
    /// A file sent by the bot: a one-line card on the left. `text` is the
    /// file name, optionally followed by `\n` and a short type or status
    /// line ("PDF", "Couldn't read file").
    File,
    /// A file sent by the user: the same card on the right.
    UserFile,
    /// A finished voice chat, left in the transcript as a compact row
    /// (`text` e.g. "Voice chat · 2 min").
    Call,
}

/// One transcript row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRow {
    /// Station handle, increasing with transcript order (e.g. `seq`).
    pub id: u32,
    pub kind: RowKind,
    /// Text (at most [`crate::MAX_ROW_BYTES`] are kept).
    pub text: String,
    /// Not yet confirmed by the server (user rows) / still streaming (bot rows).
    pub pending: bool,
}

/// What the bot is doing in the open chat.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BotActivity {
    /// Nothing.
    #[default]
    Idle,
    /// Working on a reply (`is_running`): the status line reads "Putting
    /// it together".
    Thinking,
    /// Running a tool (`activity.kind = "tool"`): "Jotting it down". The
    /// description is not shown, as in the app.
    Tool(String),
    /// Writing the reply (`is_composing_message`): "Typing…".
    Typing,
}

/// Updates of the chat transcript window. The UI keeps at most
/// [`crate::MAX_CHAT_ROWS`] rows and asks for more with
/// [`Action::ChatLoadOlder`] / [`Action::ChatLoadNewer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatUpdate {
    /// Open (or reset) a chat with its newest rows. Navigates to the chat
    /// screen when it arrives while the bots or sessions list is showing.
    Open {
        /// Bot handle.
        bot: u32,
        /// Session handle.
        session: u32,
        /// Title for the status bar.
        title: String,
        /// Newest rows, oldest first.
        rows: Vec<ChatRow>,
        /// Older rows exist.
        more_older: bool,
    },
    /// Rows older than the window (answer to [`Action::ChatLoadOlder`]).
    Older {
        /// Oldest first.
        rows: Vec<ChatRow>,
        /// Even older rows exist.
        more_older: bool,
    },
    /// Rows newer than the window (answer to [`Action::ChatLoadNewer`]).
    Newer {
        /// Oldest first.
        rows: Vec<ChatRow>,
        /// Even newer rows exist.
        more_newer: bool,
    },
    /// Append a new row or replace the row with the same id. Ignored while
    /// the window is not at the live end (after paging back).
    Upsert(ChatRow),
    /// Remove a row.
    Remove(u32),
    /// Streaming text of the reply being written (`None` withdraws it; the
    /// final row then arrives with `Upsert`).
    Preview(Option<String>),
    /// Bot activity indicator.
    Activity(BotActivity),
    /// Loading the chat failed.
    Failed(LoadFail),
}

/// Why dictation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationFail {
    /// Nothing was recognised.
    NoSpeech,
    /// The recognition request failed.
    Network,
    /// Anything else.
    Other,
}

/// Dictation state as seen by the station. The UI moves to `Recording` and
/// `Recognising` on its own when it emits the matching actions; the station
/// confirms or corrects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationModel {
    /// Not dictating.
    Idle,
    Recording,
    /// Waiting for speech-to-text.
    Recognising,
    /// Recognised text, to be confirmed by the user.
    Result(String),
    Failed(DictationFail),
}

/// Why a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEnd {
    /// Hung up locally or ended normally.
    Normal,
    /// The bot ended the call.
    ByBot,
    /// The call was refused or is unavailable for this bot.
    Refused,
    /// The connection was lost.
    Lost,
    /// A usage or time limit was reached.
    Limit,
}

/// Call phase. The Core2 is half-duplex, so exactly one side has the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallPhase {
    /// Dialling.
    Connecting,
    /// The user's turn: the microphone is live.
    Listening,
    /// The bot is preparing its answer.
    Thinking,
    /// The bot's turn: the speaker is playing.
    Speaking,
    /// The call is over.
    Ended(CallEnd),
}

/// Call state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallModel {
    pub phase: CallPhase,
    /// Microphone muted.
    pub muted: bool,
}

/// Who a caption belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speaker {
    /// The user.
    User,
    /// The bot.
    Bot,
}

/// Live caption: replaces the caption currently shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caption {
    /// Speaker.
    pub who: Speaker,
    /// Text so far (the tail is shown if it is long).
    pub text: String,
}

/// Remote-control activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteActivity {
    /// Nothing is going on.
    Idle,
    /// The bot runs a shell command.
    Exec(String),
    /// The bot reads a file or lists a directory.
    Read(String),
    /// The bot uploaded a file to the station.
    Upload(String),
    /// The bot downloads a file from the station.
    Download(String),
    /// The bot takes screenshots or injects touches.
    Screen,
}

/// What a permission request is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    /// Run a command.
    Exec,
    /// Read files.
    Read,
    /// Write files.
    Write,
    /// See or control the screen.
    Screen,
    /// Use the microphone or speaker.
    Audio,
}

/// A permission prompt (ask-mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    /// Station handle, echoed in [`Action::PermissionReply`].
    pub id: u32,
    pub kind: PermissionKind,
    /// Command line, path or description.
    pub detail: String,
}

/// The user's answer to a permission prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionReply {
    /// Allow this request.
    Once,
    /// Allow this kind of request from now on.
    Always,
    /// Refuse.
    Deny,
}

/// How remote requests are authorised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionMode {
    /// Ask on screen.
    #[default]
    Ask,
    /// Allow everything.
    Always,
    /// Refuse everything.
    Never,
}

/// Settings values shown on the settings pages.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsModel {
    /// Speaker volume 0 ..= 100.
    pub volume: u8,
    /// Backlight 0 ..= 100.
    pub brightness: u8,
    /// Permission mode.
    pub permission: PermissionMode,
    /// Connected network, if any.
    pub wifi_ssid: Option<String>,
    /// Signed-in account, if any.
    pub account: Option<String>,
    /// Firmware version.
    pub version: String,
    /// IP address, if connected.
    pub ip: Option<String>,
    /// Free internal RAM in KiB.
    pub free_ram_kb: u32,
    /// Free PSRAM in KiB.
    pub free_psram_kb: u32,
    /// PSRAM the firmware found and uses, in KiB (0 = not known: only the free amount is
    /// shown; otherwise the About page reads "3654 / 4096 KB").
    pub psram_kb: u32,
    /// Storage summary, e.g. `"1.2 / 8 MB"` (shown verbatim).
    pub storage: String,
}

/// Toast flavour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Neutral.
    Info,
    /// Success.
    Ok,
    Error,
}

/// What the station should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start a WiFi scan; answer with [`WifiModel`].
    WifiScan,
    /// Connect to an open or saved network.
    WifiConnect { ssid: String },
    /// Start the acoustic password transfer for a secured network; answer
    /// with [`SonicModel::Invite`], then phases, then [`WifiModel::Connecting`].
    WifiPasswordBySound { ssid: String },
    /// Stop listening for the password / abort connecting.
    WifiCancel,
    /// Forget stored credentials.
    WifiForget { ssid: String },
    /// (Re)start sign-in; answer with [`SignInModel`].
    SignInStart,
    /// Sign out (confirmed by the user).
    SignOut,
    /// Install (or update, or retry installing) the station's skill; answer
    /// with [`Model::Skill`]: `Installing`, then `Installed` or `Failed`.
    SkillInstall,
    /// The user declined the skill ("Not now" / "Skip"). During setup the
    /// station navigates on with [`Event::Go`]; when the screen was opened
    /// from Settings the UI has already returned there.
    SkillSkip,
    /// Remove the skill; answer with [`Model::Skill`]: `Removing`, then
    /// `NotInstalled` or `Failed`.
    SkillRemove,
    /// Load the bots list; answer with [`Model::Bots`].
    LoadBots,
    /// A bot was tapped: the UI is already on the chat screen (loading).
    /// Answer with [`ChatUpdate::Open`] for the bot's **main chat**. If the
    /// bot has more than one session, also send [`Model::Sessions`]: the
    /// chat header then offers a "threads" button that lists them. (A
    /// station that answers with [`Model::Sessions`] only still works: the
    /// UI then asks for the main session with [`Action::OpenChat`].)
    OpenBot {
        /// Bot handle.
        bot: u32,
    },
    /// Open a chat; answer with [`ChatUpdate::Open`].
    OpenChat {
        /// Bot handle.
        bot: u32,
        /// Session handle.
        session: u32,
    },
    /// Open the main chat of the default bot (home screen shortcut).
    OpenMainChat,
    /// Reload the sessions of a bot (threads list refresh, or the list was
    /// opened before any [`Model::Sessions`] arrived); answer with
    /// [`Model::Sessions`].
    LoadSessions {
        /// Bot handle.
        bot: u32,
    },
    /// Go back to the built-in clock on the home screen: stop/unset the
    /// home app and answer with [`Model::Home`] (`app: None`).
    HomeUseClock,
    /// The chat was closed (stop watching the transcript).
    CloseChat,
    /// Rows older than `before` are wanted; answer with [`ChatUpdate::Older`].
    ChatLoadOlder {
        /// Oldest row id in the window.
        before: u32,
    },
    /// Rows newer than `after` are wanted; answer with [`ChatUpdate::Newer`].
    ChatLoadNewer {
        /// Newest row id in the window.
        after: u32,
    },
    /// Start recording for dictation.
    DictateStart,
    /// Stop recording and recognise; answer with [`DictationModel`].
    DictateStop,
    /// Abort recording or recognition.
    DictateCancel,
    /// Send a message to the open chat.
    SendText(String),
    /// Call this bot's main chat without opening the chat first (`None`:
    /// the main bot, the one "Hey Grok" calls). Drive the call screen with
    /// [`Model::Call`] as after [`Action::CallStart`].
    CallBot {
        /// Bot handle, or `None` for the main bot.
        bot: Option<u32>,
    },
    /// Push-to-talk began (the key has been held long enough): record for
    /// a message to the main bot. Answer with [`Model::Talk`]. A reply still
    /// being spoken from an earlier exchange stops.
    TalkStart,
    /// The key was released (or the recording reached its limit): send
    /// what was recorded; the reply is spoken.
    TalkEnd,
    /// Drop the recording or the recognition, close the exchange (the
    /// replies are then not spoken, they still land in the chat), or stop
    /// the replies being spoken.
    TalkCancel,
    /// Start a voice call with the bot of the open chat.
    CallStart {
        /// Bot handle.
        bot: u32,
        /// Session handle.
        session: u32,
    },
    /// Interrupt the bot (barge-in): stop playback and listen.
    CallInterrupt,
    /// Mute or unmute the microphone.
    CallMute(bool),
    /// Hang up.
    CallHangUp,
    /// Answer a permission prompt.
    PermissionReply {
        /// Request handle.
        id: u32,
        /// The decision.
        reply: PermissionReply,
    },
    /// Set the volume (0 ..= 100) and persist it.
    SetVolume(u8),
    /// Set the backlight (0 ..= 100) and persist it.
    SetBrightness(u8),
    /// Change the permission mode.
    SetPermissionMode(PermissionMode),
    /// The settings screen opened: send a fresh [`SettingsModel`].
    LoadSettings,
    /// Reboot (confirmed by the user).
    Reboot,
    /// Touch inside the app surface (home app or foreground app), to be
    /// forwarded to the app that owns it.
    AppTouch {
        phase: TouchPhase,
        /// X in screen coordinates.
        x: i16,
        /// Y in screen coordinates.
        y: i16,
    },
    /// A key press for the app that owns the surface: `Down` → `key(key,
    /// true)`, `Up` → `key(key, false)`, `Click` → both, in that order.
    /// System gestures (long presses, menu and back keys) never arrive here.
    AppKey {
        key: Key,
        /// Edge or complete short press.
        phase: KeyPhase,
    },
    /// The user left the foreground app (back, or "Hide" in the app menu).
    /// The UI has already returned to the screen below; the app may keep
    /// running hidden — [`Model::App`] stays as it is until the station
    /// says otherwise.
    AppHide,
    /// The user chose "Stop app" (app menu, or Settings → "App"): stop the
    /// foreground app. The UI has already closed the app route and dropped
    /// its copy of the model.
    AppStop {
        /// [`AppModel::name`] of the app to stop.
        name: String,
    },
    /// Set the UTC offset in minutes (−720 ..= 840, multiples of 15):
    /// apply and persist it. The UI already shows the new value.
    SetUtcOffset(i16),
    /// Switch the wake word on or off: apply and persist it. The UI
    /// already shows the new value.
    SetWakeWord(bool),
    /// Change the wake word sensitivity: apply and persist it. The UI
    /// already shows the new value.
    SetWakeSensitivity(WakeSensitivity),
    /// The user cancelled the wake overlay (touch or any key), or it could
    /// not be shown because a permission prompt or an update question is
    /// up: do not call / drop the dictation. The overlay is gone.
    WakeCallCancel,
    /// The countdown ran out: start the call with the bot of the
    /// [`WakeCall`]. The UI is already on [`Route::Call`] (connecting, on
    /// top of the screen that was showing); drive it with [`Model::Call`]
    /// as after [`Action::CallStart`]. Only with [`WakeCall::seconds`]` > 0`.
    WakeCallGo,
    /// Change what "Hey Grok" does: apply and persist it. The UI already
    /// shows the new value.
    SetWakeAction(WakeAction),
    /// "Check now" on About: look for an update; answer with
    /// [`Model::Update`].
    UpdateCheckNow,
    /// "Re-install <version>" on About.
    UpdateReinstall,
    /// Answer to [`UpdateQuestion::Restart`] (`true` = restart now, `false`
    /// = later); also emitted with `true` when "Ready: restart to update"
    /// is activated on About.
    UpdateRestart(bool),
    /// Change when updates are installed: apply and persist it. The UI
    /// already shows the new value.
    SetUpdateMode(UpdateMode),
    /// Switch "Release candidates": apply and persist it; it counts from
    /// the next check. The UI already shows the new value.
    SetUpdateCandidates(bool),
    /// Answer to [`UpdateQuestion::Install`] (`true` = install).
    InstallAnswer(bool),
    /// "OK" on an [`UpdateQuestion::Notice`].
    UpdateNoticeSeen,
}
