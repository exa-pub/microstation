//! Build-time configuration: what the firmware (or a test) chooses, as plain data.

use embassy_time::Duration;
use fwupdate::{HealthConfig, ScheduleConfig};
use grokclient::computer::BrokerConfig;

/// Build-time configuration of the core.
#[derive(Debug, Clone)]
pub struct Config {
    /// Base URL of the password page (the QR code is `base#key+ssid`).
    pub sonic_base_url: &'static str,
    /// Host for the HTTP `Date` time bootstrap (plain HTTP).
    pub time_host: &'static str,
    /// Its port.
    pub time_port: u16,
    /// Path to request (`HEAD`).
    pub time_path: &'static str,
    /// When this firmware was built (Unix seconds; 0 = unknown). No clock source is believed
    /// when it says "before the build": not the RTC after a dead battery, not an HTTP `Date`
    /// header from the local network. With certificate dates checked, an attacker who can
    /// answer the plain-HTTP time request can then at worst move the clock forward, inside
    /// the lifetime of the certificates.
    pub build_unix: u64,
    /// The cloud side (sign-in, skill, remote computer); `None` = stop at the home screen.
    pub cloud: Option<CloudConfig>,
    /// Firmware self-update (used when the platform provides [`crate::UpdateParts`]).
    pub update: UpdateConfig,
    /// Timing knobs.
    pub tuning: Tuning,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            sonic_base_url: sonic::DEFAULT_BASE_URL,
            time_host: "connectivitycheck.gstatic.com",
            time_port: 80,
            time_path: "/generate_204",
            build_unix: 0,
            cloud: None,
            update: UpdateConfig::default(),
            tuning: Tuning::default(),
        }
    }
}

/// Timing of the WiFi flow. The defaults suit hardware; tests may shorten them.
#[derive(Debug, Clone)]
pub struct Tuning {
    /// Time between background scans while there is no link (and while the list is browsed).
    pub rescan_period: Duration,
    /// The same on slow (e-paper) panels, where every new list costs a refresh.
    pub rescan_period_slow: Duration,
    /// How many periodic rescans follow a user's scan request while a link is up.
    pub browse_rescans: u8,
    /// Give up on a connection attempt the platform never answers.
    pub connect_guard: Duration,
    /// Attempts per saved network at boot before the setup screen appears.
    pub boot_attempts: u8,
    /// First retry delay for automatic attempts; doubles per failure.
    pub retry_base: Duration,
    /// Longest retry delay.
    pub retry_max: Duration,
    /// After the user did something on the WiFi screen, leave automatic joins alone this long.
    pub user_quiet: Duration,
    /// "Password received" stays on screen this long before connecting.
    pub sonic_done_hold: Duration,
    /// A sonic session ends by itself after this long without a password.
    pub sonic_session_limit: Duration,
    /// "Connected" stays on screen at least this long before the next stage takes over …
    pub connected_hold: Duration,
    /// … and at most this much longer while waiting for the wall-clock time.
    pub time_wait: Duration,
    /// Changed settings are written after this much quiet (steppers fire in bursts).
    pub save_delay: Duration,
    /// The backlight is turned down when nobody uses the station ([`crate::dim`]).
    pub dim: bool,
    /// Status bar refresh (clock, battery, signal).
    pub status_period: Duration,
    /// Re-fetch the time this often while online.
    pub time_resync: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            rescan_period: Duration::from_secs(15),
            rescan_period_slow: Duration::from_secs(45),
            browse_rescans: 8,
            connect_guard: Duration::from_secs(40),
            boot_attempts: 3,
            retry_base: Duration::from_secs(2),
            retry_max: Duration::from_secs(120),
            user_quiet: Duration::from_secs(120),
            sonic_done_hold: Duration::from_millis(700),
            sonic_session_limit: Duration::from_secs(600),
            connected_hold: Duration::from_millis(1500),
            time_wait: Duration::from_secs(4),
            save_delay: Duration::from_secs(2),
            dim: true,
            status_period: Duration::from_secs(5),
            time_resync: Duration::from_secs(12 * 3600),
        }
    }
}

/// Build-time configuration of the cloud side.
#[derive(Debug, Clone)]
pub struct CloudConfig {
    /// Backend base URL (production: `https://api2.cursor.sh`).
    pub api_base: &'static str,
    /// Website base URL of the login page (production: `https://cursor.com`).
    pub website_base: &'static str,
    /// Value of the client-version header; `None` = the protocol crate's default.
    pub client_version: Option<&'static str>,
    /// Size of the `/tmp` RAM disk.
    pub tmp_bytes: usize,
    /// Nesting limit of the shell (each level costs stack).
    pub shell_depth: u32,
    /// Largest upload accepted.
    pub max_upload_bytes: u64,
    /// A permission prompt left unanswered this long is a "deny".
    pub prompt_timeout: Duration,
    /// A sign-in code is replaced after this long.
    pub login_lifetime: Duration,
    /// Last word on the broker's configuration (tests shorten its timing).
    pub tune: Option<fn(&mut BrokerConfig)>,
    /// Playout buffer of a call, in seconds of bot speech (48 kB of PSRAM each, while a call
    /// is on). The service sends an answer far faster than real time; beyond this buffer the
    /// call stops reading the socket until the speaker has made room.
    pub playout_seconds: u8,
    /// Longest dictation, in seconds (32 kB of PSRAM each, while a dictation is on): the
    /// recording is sent as one request when the user has finished.
    pub dictation_seconds: u8,
    /// Last word on the conversations' configuration (tests shorten its timing).
    pub tune_chat: Option<fn(&mut convo::Config)>,
    /// The most the station holds of a clip it speaks (`say`, a spoken reply) before it is
    /// decoded: 8 kB per second of speech, in PSRAM, while it speaks. A longer clip is read
    /// from the socket at the pace of the playback.
    pub speech_spool_bytes: usize,
    /// The replies to a spoken message end when the bot has said nothing more for this long
    /// after the last one was spoken ([`REPLY_QUIET`]; tests shorten it).
    pub reply_quiet: Duration,
    /// How long an idle request connection to the backend is kept for the next request.
    pub conn_idle: Duration,
    /// The platform's TLS checks certificate dates: wait for a wall clock before the first
    /// connection.
    pub needs_clock: bool,
    /// Bring what the conversations read from the microphone to a normal level
    /// (`callaudio::uplink`). Off only where samples are compared with what the microphone
    /// delivered (tests).
    pub uplink_level: bool,
    /// Run the app service (`build`, `run`, `stop`, `home`, the home-screen app).
    pub apps: bool,
    /// The build server (`http://host:port`) when the setting `build.url` is absent; `None`
    /// (the product) = none: `build` then points the bot to the SDK (`appsvc::SDK_URL`).
    pub build_url: Option<&'static str>,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            api_base: "https://api2.cursor.sh",
            website_base: "https://cursor.com",
            client_version: None,
            tmp_bytes: 512 * 1024,
            shell_depth: 12,
            max_upload_bytes: 4 * 1024 * 1024,
            prompt_timeout: Duration::from_secs(60),
            login_lifetime: Duration::from_secs(600),
            tune: None,
            playout_seconds: 6,
            dictation_seconds: 20,
            tune_chat: None,
            uplink_level: true,
            speech_spool_bytes: SPOOL_MAX_BYTES,
            reply_quiet: REPLY_QUIET,
            apps: true,
            build_url: None,
            conn_idle: Duration::from_secs(200),
            needs_clock: false,
        }
    }
}

/// Speak the bot's reply to a message the user spoke (`convo::ServiceEvent::SpokenReply`).
pub const SPEAK_REPLIES: bool = true;

/// **The cap of the spool** (encoded audio that has arrived and waits for the decoder;
/// [`CloudConfig::speech_spool_bytes`]): the service's MP3 is 8 kB per second of speech, so this
/// holds 32 s. A longer clip is read from the socket at the pace of the playback.
pub const SPOOL_MAX_BYTES: usize = 256 * 1024;
/// The replies to a spoken message end when no new one has come for this long after the last
/// one was spoken ([`CloudConfig::reply_quiet`]).
pub const REPLY_QUIET: Duration = Duration::from_secs(30);

/// When a restart would interrupt nobody (seconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleConfig {
    /// Not this soon after boot.
    pub after_boot_s: u32,
    /// Not this soon after a touch or a key.
    pub after_input_s: u32,
    /// The same while a foreground app is on screen.
    pub after_app_input_s: u32,
    /// Not this soon after a request of the bot (it must have its answer first).
    pub after_bot_s: u32,
    /// While the station is set up or cannot reach its backend (the cloud side is configured
    /// but not online: WiFi setup, the sign-in code, the skill question): not before it has
    /// been up and untouched for this long. Somebody may be in the middle of signing in.
    pub unsettled_s: u32,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            after_boot_s: 60,
            after_input_s: 60,
            after_app_input_s: 120,
            after_bot_s: 30,
            unsettled_s: 600,
        }
    }
}

/// Build-time configuration of the self-update ([`Config::update`]). It only matters
/// on a station whose platform hands over [`crate::UpdateParts`].
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    /// The update manifest of stable releases (`https://…/manifest.json`); empty = no update
    /// source (packages can still be installed from a file).
    pub url: &'static str,
    /// The manifest of release candidates ("Release candidates" on); empty = `url` whatever
    /// the setting.
    pub candidates_url: &'static str,
    /// When the update source is asked.
    pub schedule: ScheduleConfig,
    /// When a new firmware counts as healthy.
    pub health: HealthConfig,
    /// When the station may restart.
    pub idle: IdleConfig,
    /// The service looks at the station this often.
    pub tick: Duration,
    /// A connection to the update source that stays silent this long is given up.
    pub read_timeout: Duration,
    /// "Install firmware … from the bot?" left unanswered this long is a no.
    pub confirm_timeout: Duration,
    /// "Restarting to update" stays on screen this long before the restart.
    pub restart_notice: Duration,
}

impl UpdateConfig {
    /// The manifest the station reads on `channel`.
    pub fn manifest(&self, channel: fwupdate::Channel) -> &'static str {
        match channel {
            fwupdate::Channel::Candidates if !self.candidates_url.is_empty() => self.candidates_url,
            _ => self.url,
        }
    }
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            url: "",
            candidates_url: "",
            schedule: ScheduleConfig::default(),
            health: HealthConfig::default(),
            idle: IdleConfig::default(),
            tick: Duration::from_secs(5),
            read_timeout: Duration::from_secs(30),
            confirm_timeout: Duration::from_secs(60),
            restart_notice: Duration::from_secs(2),
        }
    }
}
