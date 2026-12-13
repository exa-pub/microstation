//! Boot, WiFi and settings: the app task's own flow (the rest of the task is `crate::run`).
//!
//! An event loop over four sources — the user's [`Action`]s, [`WifiEvent`]s, [`SonicEvent`]s and
//! a handful of deadlines — with explicit state. Nothing here blocks on the radio or the
//! network: scans and connection attempts are commands whose results come back as events, the
//! wall-clock fetch runs as a job beside the loop.
//!
//! ```text
//! boot ── saved network in range ──► connecting ──► online ──► cloud (or offline home)
//!   │            │ fails (retries with backoff, next candidate)      ▲
//!   └── none ────┴──► WiFi setup: list ⇄ sonic ⇄ connecting ⇄ failed ─┘
//! link lost while online: reconnect at once, then scan-driven auto-join with backoff
//! ```
//!
//! A network whose password is stored is never given up: when it does not connect the screen
//! says so ("trying again", with "Retry now") and the scans go on joining it with back-off.
//! The password is asked for again only when the access point has refused the stored one
//! [`KEY_REJECTS`] times in a row — and then next to "Try again".

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use embassy_futures::select::{select3, select4, Either3, Either4};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use uimodel::{
    Action, Frontend, Model, Route, SonicModel, SonicPhase, ToastKind, WifiFail, WifiModel, WifiNet,
};

use crate::hub::{CloudCmd, Hub};
use crate::platform::{
    BoardCaps, Credentials, LinkError, LinkInfo, LinkStatus, Net, Platform, Power, RefreshClass,
    Rng, ScanEntry, SysInfo, Wifi, WifiAuth, WifiEvent,
};
use crate::settings::{Permission, Settings};
use crate::ui_port::UiPort;
use crate::time::{civil_from_unix, fetch_http_date};
use crate::{AudioCmd, Config, Phase, Shared, SonicEvent};

/// Why the app task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// A reboot was requested and [`Power::reboot`] returned (simulation).
    Reboot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Started by the station (boot, reconnect, a saved network appearing).
    Auto,
    /// Started by the user (a tap, or a password received by sound).
    User,
}

enum Link {
    Down,
    Connecting { creds: Credentials, origin: Origin },
    Up(LinkInfo),
}

/// How often in a row an access point must refuse a stored password before the station
/// offers to enter it again. (One refusal proves nothing: an access point that still holds
/// the association from before a reset answers the first attempt with "authentication
/// expired", and a handshake can time out on a bad link.)
pub const KEY_REJECTS: u8 = 3;

/// The radio may sleep between beacons ([`Wifi::set_power_save`]) when nothing has happened
/// on the station for this long, and is woken the moment something does. "Happening" is:
/// a touch or a key; whoever has the microphone or the speaker (a dictation, a call, the
/// wake word from the moment it is heard, a reply that is spoken); a bot at work on the
/// station (a request through the computer channel, a file transfer); a chat that loads or
/// grows and a message on its way; the updater checking or downloading; and everything up to
/// "online and signed in". (Measured on a Core2: 673 mW idle, 440 to 500 mW with the radio
/// asleep; a call that starts with a sleeping radio is a second slower to its first
/// "Listening", a TLS handshake takes 0.9 s instead of 0.7 s: hence awake at the touch and
/// at the wake word, before anything is connected.)
pub const POWER_SAVE_AFTER: Duration = Duration::from_secs(10);

/// Failure history of the attempts with a stored password for one network.
struct AutoState {
    ssid: String,
    /// Failed automatic attempts (the back-off).
    fails: u8,
    /// Refusals of the stored password in a row, whoever started the attempt.
    rejects: u8,
    not_before: Instant,
    last: LinkError,
}

impl AutoState {
    fn key_rejected(&self) -> bool {
        self.rejects >= KEY_REJECTS
    }
}

struct Sonic {
    id: u32,
    ssid: String,
}

#[derive(Default)]
struct Timers {
    scan: Option<Instant>,
    scan_failed: Option<Instant>,
    boot_retry: Option<Instant>,
    reconnect: Option<Instant>,
    guard: Option<Instant>,
    connect_after: Option<Instant>,
    /// (not before, not after)
    handover: Option<(Instant, Instant)>,
    save: Option<Instant>,
    status: Option<Instant>,
    sonic_limit: Option<Instant>,
    resync: Option<Instant>,
    /// When the radio may sleep if nothing happens until then.
    power_save: Option<Instant>,
}

impl Timers {
    fn next(&self) -> Option<Instant> {
        [
            self.scan,
            self.scan_failed,
            self.boot_retry,
            self.reconnect,
            self.guard,
            self.connect_after,
            self.handover.map(|h| h.0),
            self.save,
            self.status,
            self.sonic_limit,
            self.resync,
            self.power_save,
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

fn due(t: &mut Option<Instant>, now: Instant) -> bool {
    match *t {
        Some(at) if at <= now => {
            *t = None;
            true
        }
        _ => false,
    }
}

/// Signal bars 0..=4 from dBm.
pub fn bars(rssi: i8) -> u8 {
    match rssi {
        -55..=i8::MAX => 4,
        -66..=-56 => 3,
        -77..=-67 => 2,
        -88..=-78 => 1,
        _ => 0,
    }
}

fn fail_reason(e: LinkError) -> WifiFail {
    match e {
        LinkError::AuthFailed => WifiFail::WrongPassword,
        LinkError::NotFound => WifiFail::NotFound,
        LinkError::Timeout => WifiFail::Timeout,
        LinkError::NoAddress => WifiFail::NoAddress,
        LinkError::Lost | LinkError::Requested | LinkError::Other(_) => WifiFail::Other,
    }
}

/// Clean up a scan: drop hidden and enterprise networks, keep the strongest entry per SSID,
/// strongest first.
pub fn tidy_scan(mut raw: Vec<ScanEntry>) -> Vec<ScanEntry> {
    raw.retain(|e| !e.ssid.is_empty() && e.auth != WifiAuth::Enterprise);
    raw.sort_by(|a, b| b.rssi.cmp(&a.rssi).then_with(|| a.ssid.cmp(&b.ssid)));
    let mut out: Vec<ScanEntry> = Vec::with_capacity(raw.len());
    for e in raw {
        if !out.iter().any(|o| o.ssid == e.ssid) {
            out.push(e);
        }
    }
    out
}

pub(crate) struct App<P: Platform> {
    shared: &'static Shared,
    caps: &'static BoardCaps,
    cfg: &'static Config,
    ui: UiPort<'static>,
    hub: Rc<Hub<P>>,
    wifi: P::Wifi,

    settings: Settings,
    phase: Phase,
    stage_started: bool,
    link: Link,
    scanning: bool,
    scan_wanted: bool,
    boot_scans: u8,
    nets: Vec<ScanEntry>,
    sent_nets: Option<Vec<WifiNet>>,
    browsing: bool,
    browse_left: u8,
    sonic: Option<Sonic>,
    sonic_seq: u32,
    /// Credentials waiting for `Timers::connect_after`.
    connect_next: Option<Credentials>,
    auto: Vec<AutoState>,
    quiet_until: Instant,
    status: Option<uimodel::Status>,
    battery: Option<crate::platform::Battery>,
    cfg_dirty: bool,
    /// When something that keeps the radio awake was last seen going on, and whether the
    /// radio has been told that it may sleep between beacons ([`Wifi::set_power_save`]).
    busy_seen: Instant,
    power_save: bool,
    connect_refused: bool,
    t: Timers,
    exit: Option<Exit>,
}

enum Ev {
    Action(Action),
    Wifi(WifiEvent),
    Sonic(SonicEvent),
    Time(u64),
    Timer,
    /// Credentials from the debug console (bring-up builds; never produced otherwise).
    Join(Credentials),
    /// The cloud side or the shell changed something in the hub's view.
    Poke,
}

impl<P: Platform> App<P> {
    pub(crate) fn new(
        shared: &'static Shared,
        caps: &'static BoardCaps,
        cfg: &'static Config,
        hub: Rc<Hub<P>>,
        wifi: P::Wifi,
    ) -> Self {
        let now = Instant::now();
        App {
            shared,
            caps,
            cfg,
            ui: UiPort::new(shared),
            hub,
            wifi,
            settings: Settings::default(),
            phase: Phase::Boot,
            stage_started: false,
            link: Link::Down,
            scanning: false,
            scan_wanted: false,
            boot_scans: 0,
            nets: Vec::new(),
            sent_nets: None,
            browsing: false,
            browse_left: 0,
            sonic: None,
            sonic_seq: 0,
            connect_next: None,
            auto: Vec::new(),
            quiet_until: now,
            status: None,
            battery: None,
            cfg_dirty: false,
            busy_seen: Instant::now(),
            power_save: false,
            connect_refused: false,
            t: Timers::default(),
            exit: None,
        }
    }
}

/// The backlight for the user's brightness and the level the UI task asks for.
async fn set_backlight<P: Platform>(hub: &Hub<P>) {
    let user = hub.view.borrow().brightness;
    let level = crate::dim::Level::from_u8(
        hub.shared
            .screen_level
            .load(core::sync::atomic::Ordering::Relaxed),
    );
    hub.power
        .lock()
        .await
        .set_backlight(level.backlight(user))
        .await;
}

/// Follows the UI task's wish for the backlight ([`crate::dim`]).
pub(crate) async fn dim_job<P: Platform>(hub: &Hub<P>) -> ! {
    loop {
        hub.shared.screen_level_changed.wait().await;
        if hub.caps.screen.backlight {
            set_backlight(hub).await;
        }
    }
}

/// Fetches the wall-clock time whenever asked, with a few retries.
pub(crate) async fn time_job<N: Net>(shared: &Shared, net: &N, cfg: &Config) -> ! {
    loop {
        shared.time_request.wait().await;
        for attempt in 0..4u32 {
            let fetch = fetch_http_date(net, cfg.time_host, cfg.time_port, cfg.time_path);
            match with_timeout(Duration::from_secs(8), fetch).await {
                Ok(Ok(unix)) => {
                    shared.time_result.signal(unix);
                    break;
                }
                Ok(Err(e)) => log::warn!("time: {}:{}: {e}", cfg.time_host, cfg.time_port),
                Err(_) => log::warn!("time: {}:{}: no answer", cfg.time_host, cfg.time_port),
            }
            if shared.time_request.signaled() {
                break;
            }
            Timer::after(Duration::from_secs(2 << attempt)).await;
        }
    }
}

impl<P: Platform> App<P> {
    pub(crate) async fn run(&mut self) -> Exit {
        self.boot().await;
        loop {
            self.plan_scan();
            if let Some(exit) = self.exit.take() {
                return exit;
            }
            let deadline = self.t.next();
            let ev = {
                let timer = async {
                    match deadline {
                        Some(at) => Timer::at(at).await,
                        None => core::future::pending().await,
                    }
                };
                let sources = select4(
                    self.shared.actions.receive(),
                    self.wifi.next_event(),
                    self.shared.sonic_events.receive(),
                    self.shared.time_result.wait(),
                );
                // (bring-up builds only: credentials typed on the debug console)
                #[cfg(feature = "bringup")]
                let timer = async {
                    match embassy_futures::select::select(timer, self.shared.bringup_join.wait())
                        .await
                    {
                        embassy_futures::select::Either::First(()) => None,
                        embassy_futures::select::Either::Second(creds) => Some(creds),
                    }
                };
                #[cfg(not(feature = "bringup"))]
                let timer = async {
                    timer.await;
                    None::<Credentials>
                };
                // (a touch or a key while the radio sleeps: nothing to do but to wake it)
                let poke = embassy_futures::select::select(
                    self.hub.poke.wait(),
                    self.shared.input_wake.wait(),
                );
                match select3(sources, timer, poke).await {
                    Either3::First(Either4::First(a)) => Ev::Action(a),
                    Either3::First(Either4::Second(w)) => Ev::Wifi(w),
                    Either3::First(Either4::Third(s)) => Ev::Sonic(s),
                    Either3::First(Either4::Fourth(t)) => Ev::Time(t),
                    Either3::Second(None) => Ev::Timer,
                    Either3::Second(Some(creds)) => Ev::Join(creds),
                    Either3::Third(embassy_futures::select::Either::First(())) => Ev::Poke,
                    Either3::Third(embassy_futures::select::Either::Second(())) => Ev::Timer,
                }
            };
            // (first of all: what the event asks for finds the radio awake)
            self.follow_power_save(Instant::now());
            match ev {
                Ev::Action(a) => {
                    #[cfg(feature = "trace")]
                    self.shared
                        .trace
                        .push(crate::trace::TraceItem::Action(a.clone()));
                    self.on_action(a).await
                }
                Ev::Wifi(w) => self.on_wifi(w).await,
                Ev::Sonic(s) => self.on_sonic(s).await,
                Ev::Time(unix) => self.on_time(unix).await,
                Ev::Timer => {}
                Ev::Join(creds) => {
                    // as if the user had picked the network and its password had arrived
                    self.user_touched_wifi();
                    self.stop_sonic().await;
                    self.abort_connect().await;
                    self.start_connect(creds, Origin::User).await;
                }
                Ev::Poke => self.on_poke().await,
            }
            self.on_timers().await;
        }
    }

    async fn apply_backlight(&mut self) {
        let b = self.settings.brightness;
        self.hub.view.borrow_mut().brightness = b;
        set_backlight(&self.hub).await;
    }

    fn cloud(&self) -> bool {
        self.cfg.cloud.is_some()
    }

    /// Online for the first time since boot, or WiFi setup has just finished: the cloud side
    /// takes over the screen; without a cloud configuration the home screen with the clock.
    async fn stage_start(&mut self) {
        if self.cloud() {
            self.hub.cloud_cmd.send(CloudCmd::Start).await;
        } else {
            self.ui.model(Model::Home(uimodel::HomeModel::default())).await;
            self.ui.go(Route::Home).await;
        }
    }

    /// The link came up or went away after `stage_start`.
    async fn stage_link(&mut self, up: bool) {
        if self.cloud() {
            self.hub.cloud_cmd.send(CloudCmd::Link(up)).await;
        }
    }

    /// An action the app task does not handle itself (sign-in, chats, calls, …). Without a
    /// cloud configuration everything that needs the cloud answers "not available".
    async fn stage_action(&mut self, action: Action) {
        if !self.cloud() {
            match action {
                Action::LoadBots => {
                    self.ui
                        .model(Model::Bots(uimodel::Listing::Failed(
                            uimodel::LoadFail::Unauthorized,
                        )))
                        .await;
                }
                Action::AppTouch { .. } | Action::CloseChat => {}
                other => {
                    log::info!("stage: not available yet: {other:?}");
                    self.ui
                        .toast(ToastKind::Info, "Sign-in is not available yet")
                        .await;
                }
            }
        } else if self
            .hub
            .cloud_cmd
            .try_send(CloudCmd::Action(action))
            .is_err()
        {
            log::warn!("station: the cloud side is busy, action dropped");
        }
    }

    /// The hub's view changed: a scan is wanted by the shell, or the status bar is stale.
    async fn on_poke(&mut self) {
        let (scan, brightness) = {
            let mut v = self.hub.view.borrow_mut();
            (core::mem::take(&mut v.scan_wanted), v.brightness)
        };
        if brightness != self.settings.brightness {
            // the shell set the backlight (`backlight 40`): there is one brightness setting
            self.settings.brightness = brightness;
            self.cfg_changed();
        }
        if scan {
            self.start_scan().await;
        }
        self.push_status().await;
    }

    /// Publish link and scan results for the shell (`wifi`, `/proc/wifi`).
    fn publish_wifi(&self) {
        let mut v = self.hub.view.borrow_mut();
        v.link = match &self.link {
            Link::Up(info) => LinkStatus::Up(info.clone()),
            Link::Connecting { .. } => LinkStatus::Connecting,
            Link::Down => LinkStatus::Down,
        };
        v.nets.clone_from(&self.nets);
    }

    fn set_phase(&mut self, phase: Phase) {
        if self.phase != phase {
            self.phase = phase;
            log::info!("station: phase {phase:?}");
            #[cfg(feature = "trace")]
            self.shared.trace.push(crate::trace::TraceItem::Phase(phase));
        }
    }

    // -------------------------------------------------------------------------------- boot

    async fn boot(&mut self) {
        log::info!(
            "station: {} ({}), version {}",
            self.caps.name,
            self.caps.chip,
            self.hub.sys.version()
        );
        self.settings = Settings::load(&mut *self.hub.kv.lock().await).await;
        log::info!(
            "station: settings loaded: volume {} brightness {} saved networks {}",
            self.settings.volume,
            self.settings.brightness,
            self.settings.networks.len()
        );
        {
            let mut v = self.hub.view.borrow_mut();
            v.permission = self.settings.permission;
            v.utc_offset_min = self.settings.utc_offset_min;
            v.brightness = self.settings.brightness;
            v.wake = self.settings.wake;
        }
        self.hub
            .upd
            .mode
            .set(fwupdate::Mode::from_u8(self.settings.update_mode));
        self.hub.upd.channel.set(fwupdate::Channel::from_candidates(
            self.settings.update_candidates,
        ));
        self.shared
            .volume
            .store(self.settings.volume, core::sync::atomic::Ordering::Relaxed);
        if self.caps.screen.backlight {
            self.apply_backlight().await;
        }
        self.ui.model(Model::Boot(String::new())).await;
        self.refresh_battery().await;
        self.push_status().await;
        self.t.status = Some(Instant::now() + self.cfg.tuning.status_period);
        if self.settings.networks.is_empty() {
            self.enter_setup(None).await;
        } else {
            self.start_scan().await;
        }
    }

    /// One step of the boot-time search for a saved network. Called after every scan and
    /// failure while in [`Phase::Boot`].
    async fn boot_step(&mut self) {
        let now = Instant::now();
        let limit = self.cfg.tuning.boot_attempts;
        // saved networks in range, strongest first, that boot has not given up on
        let mut wait: Option<Instant> = None;
        let mut pick: Option<Credentials> = None;
        for e in &self.nets {
            let Some(saved) = self.settings.network(&e.ssid) else {
                continue;
            };
            match self.auto.iter().find(|a| a.ssid == e.ssid) {
                Some(a) if a.key_rejected() || a.fails >= limit => continue,
                Some(a) if a.not_before > now => {
                    wait = Some(wait.map_or(a.not_before, |w| w.min(a.not_before)));
                }
                _ => {
                    pick = Some(Credentials {
                        ssid: saved.ssid.clone(),
                        password: saved.password.clone(),
                    });
                    break;
                }
            }
        }
        if let Some(creds) = pick {
            self.ui
                .model(Model::Boot(format!("Wi\u{2011}Fi: {}", creds.ssid)))
                .await;
            self.start_connect(creds, Origin::Auto).await;
        } else if let Some(at) = wait {
            self.t.boot_retry = Some(at);
        } else if self.auto.is_empty() && self.boot_scans < 2 {
            // nothing saved is in range: one scan can miss an access point, look once more
            self.start_scan().await;
        } else {
            // show why, for the network tried first
            let fail = self
                .auto
                .iter()
                .max_by_key(|a| (a.key_rejected(), a.fails))
                .map(|a| (a.ssid.clone(), a.last));
            self.enter_setup(fail).await;
        }
    }

    async fn enter_setup(&mut self, fail: Option<(String, LinkError)>) {
        self.set_phase(Phase::WifiSetup);
        // the UI answers Go(Wifi) with Action::WifiScan, which starts the list
        self.ui.go(Route::Wifi).await;
        if let Some((ssid, e)) = fail {
            let m = self.failure_model(ssid, e);
            self.ui.model(Model::Wifi(m)).await;
        }
    }

    /// What the WiFi screen shows when `ssid` did not connect: a network whose password is
    /// stored is being retried (or its password was refused for good); any other failed.
    fn failure_model(&self, ssid: String, error: LinkError) -> WifiModel {
        if self.settings.network(&ssid).is_none() {
            let reason = fail_reason(error);
            return WifiModel::Failed { ssid, reason };
        }
        match self.auto.iter().find(|a| a.ssid == ssid) {
            Some(a) if a.key_rejected() => WifiModel::Rejected { ssid },
            _ => WifiModel::Retrying {
                ssid,
                reason: fail_reason(error),
            },
        }
    }

    // -------------------------------------------------------------------------------- scans

    async fn start_scan(&mut self) {
        self.t.scan = None;
        if self.scanning {
            return;
        }
        if matches!(self.link, Link::Connecting { .. }) {
            self.scan_wanted = true;
            return;
        }
        match self.wifi.scan().await {
            Ok(()) => {
                self.scanning = true;
                self.scan_wanted = false;
                if self.phase == Phase::Boot {
                    self.boot_scans += 1;
                }
            }
            Err(e) => {
                // reported through the timer path (keeps the futures non-recursive)
                log::warn!("wifi: scan refused: {e}");
                self.t.scan_failed = Some(Instant::now());
            }
        }
    }

    async fn on_scan_failed(&mut self) {
        if self.phase == Phase::Boot {
            self.boot_step().await;
        } else if self.browsing {
            // take the "scanning" bar away
            self.send_networks(true).await;
        }
    }

    /// Keep a background scan scheduled whenever it could help: while there is no link (a saved
    /// network may appear) and for a while after the user asked for the list.
    fn plan_scan(&mut self) {
        let idle = !self.scanning
            && self.sonic.is_none()
            && self.connect_next.is_none()
            && self.phase != Phase::Boot;
        let wanted = match self.link {
            Link::Down => true,
            Link::Connecting { .. } => false,
            Link::Up(_) => self.browsing && self.browse_left > 0,
        };
        if idle && wanted {
            if self.t.scan.is_none() {
                let period = match self.caps.screen.refresh {
                    RefreshClass::Fast => self.cfg.tuning.rescan_period,
                    RefreshClass::Slow => self.cfg.tuning.rescan_period_slow,
                };
                self.t.scan = Some(Instant::now() + period);
            }
        } else {
            self.t.scan = None;
        }
    }

    fn net_models(&self) -> Vec<WifiNet> {
        let connected = match &self.link {
            Link::Up(info) => Some(info.ssid.as_str()),
            _ => None,
        };
        let mut v: Vec<WifiNet> = self
            .nets
            .iter()
            .map(|e| WifiNet {
                ssid: e.ssid.clone(),
                bars: bars(e.rssi),
                secured: e.auth != WifiAuth::Open,
                saved: self.settings.network(&e.ssid).is_some(),
                connected: connected == Some(e.ssid.as_str()),
            })
            .collect();
        // the network in use leads; the rest stays strongest first
        v.sort_by_key(|n| !n.connected);
        v
    }

    async fn send_networks(&mut self, force: bool) {
        let v = self.net_models();
        if force || self.sent_nets.as_ref() != Some(&v) {
            self.sent_nets = Some(v.clone());
            self.ui.model(Model::Wifi(WifiModel::Networks(v))).await;
        }
    }

    /// A saved network that is in range and not in backoff.
    fn auto_candidate(&self, now: Instant) -> Option<Credentials> {
        self.nets.iter().find_map(|e| {
            let saved = self.settings.network(&e.ssid)?;
            let ready = self
                .auto
                .iter()
                .find(|a| a.ssid == e.ssid)
                .is_none_or(|a| a.not_before <= now);
            ready.then(|| Credentials {
                ssid: saved.ssid.clone(),
                password: saved.password.clone(),
            })
        })
    }

    // -------------------------------------------------------------------------------- connecting

    async fn start_connect(&mut self, creds: Credentials, origin: Origin) {
        log::info!("wifi: connecting to {:?} ({origin:?})", creds.ssid);
        self.t.reconnect = None;
        self.t.boot_retry = None;
        self.t.connect_after = None;
        self.connect_next = None;
        self.t.handover = None;
        self.connect_refused = false;
        let show = origin == Origin::User || self.phase == Phase::WifiSetup;
        if show {
            let ssid = creds.ssid.clone();
            self.ui
                .model(Model::Wifi(WifiModel::Connecting { ssid }))
                .await;
        }
        let was_up = matches!(self.link, Link::Up(_));
        let r = self.wifi.connect(&creds).await;
        self.link = Link::Connecting { creds, origin };
        if was_up && self.stage_started {
            self.stage_link(false).await;
        }
        match r {
            Ok(()) => self.t.guard = Some(Instant::now() + self.cfg.tuning.connect_guard),
            Err(e) => {
                // reported through the timer path (keeps the futures non-recursive)
                log::warn!("wifi: connect refused: {e}");
                self.connect_refused = true;
                self.t.guard = Some(Instant::now());
            }
        }
        self.push_status().await;
    }

    async fn on_connected(&mut self, info: LinkInfo) {
        let Link::Connecting { creds, origin } = core::mem::replace(&mut self.link, Link::Down)
        else {
            // not asked for (should not happen): take it as it is
            self.link = Link::Up(info);
            self.push_status().await;
            return;
        };
        self.t.guard = None;
        log::info!(
            "wifi: connected ssid={:?} ip={}.{}.{}.{} rssi={} ch={}",
            info.ssid,
            info.ip[0],
            info.ip[1],
            info.ip[2],
            info.ip[3],
            info.rssi,
            info.channel
        );
        self.auto.retain(|a| a.ssid != creds.ssid);
        // what the user wanted has happened: automatic joins are welcome again
        self.quiet_until = Instant::now();
        if self.settings.remember(&creds.ssid, &creds.password) {
            match self
                .settings
                .save_networks(&mut *self.hub.kv.lock().await)
                .await
            {
                Ok(()) => log::info!(
                    "wifi: network saved ({} stored)",
                    self.settings.networks.len()
                ),
                Err(e) => log::warn!("wifi: could not save the network: {e}"),
            }
        }
        let ssid = info.ssid.clone();
        self.link = Link::Up(info);
        self.browsing = false;
        self.push_status().await;
        // ask for the wall-clock time on every new link
        self.shared.time_request.signal(());
        self.t.resync = Some(Instant::now() + self.cfg.tuning.time_resync);

        let now = Instant::now();
        let tun = &self.cfg.tuning;
        match (self.phase, origin) {
            (Phase::Online, Origin::Auto) => {
                // a reconnect behind whatever the stage shows
                self.stage_link(true).await;
                self.send_networks(true).await;
            }
            (Phase::Boot, _) => {
                // straight from the splash: no "connected" page, only wait briefly for the clock
                self.t.handover = Some((now, now + tun.time_wait));
            }
            _ => {
                self.ui
                    .model(Model::Wifi(WifiModel::Connected { ssid }))
                    .await;
                let first = now + tun.connected_hold;
                self.t.handover = Some((first, first + tun.time_wait));
            }
        }
        if self.scan_wanted {
            self.start_scan().await;
        }
    }

    async fn on_connect_failed(&mut self, error: LinkError) {
        let Link::Connecting { creds, origin } = core::mem::replace(&mut self.link, Link::Down)
        else {
            return;
        };
        self.t.guard = None;
        log::info!("wifi: could not connect to {:?}: {error}", creds.ssid);
        self.push_status().await;
        let now = Instant::now();
        // the history of a stored password: refusals in a row (whoever asked), and the
        // back-off of the automatic attempts
        let stored = self
            .settings
            .network(&creds.ssid)
            .is_some_and(|n| n.password == creds.password);
        if stored {
            let tun = &self.cfg.tuning;
            let idx = match self.auto.iter().position(|a| a.ssid == creds.ssid) {
                Some(i) => i,
                None => {
                    self.auto.push(AutoState {
                        ssid: creds.ssid.clone(),
                        fails: 0,
                        rejects: 0,
                        not_before: now,
                        last: error,
                    });
                    self.auto.len() - 1
                }
            };
            let a = &mut self.auto[idx];
            a.last = error;
            a.rejects = if error == LinkError::AuthFailed {
                a.rejects.saturating_add(1)
            } else {
                0
            };
            if origin == Origin::Auto {
                a.fails = a.fails.saturating_add(1);
                let mut delay = tun.retry_base * (1u32 << (a.fails - 1).min(8));
                if a.key_rejected() {
                    // most likely a changed password: do not hammer the access point
                    delay *= 4;
                }
                a.not_before = now + delay.min(tun.retry_max);
            }
        }
        match (self.phase, origin) {
            (Phase::Boot, _) => self.boot_step().await,
            (Phase::Online, Origin::Auto) => {}
            _ => {
                let m = if stored {
                    self.failure_model(creds.ssid.clone(), error)
                } else {
                    // a password that was just entered (or none at all): say what was wrong
                    WifiModel::Failed {
                        ssid: creds.ssid.clone(),
                        reason: fail_reason(error),
                    }
                };
                self.ui.model(Model::Wifi(m)).await;
            }
        }
        if self.scan_wanted {
            self.start_scan().await;
        }
    }

    async fn on_link_lost(&mut self, error: LinkError) {
        let Link::Up(info) = core::mem::replace(&mut self.link, Link::Down) else {
            return;
        };
        log::info!("wifi: link to {:?} lost: {error}", info.ssid);
        self.t.resync = None;
        self.push_status().await;
        if self.t.handover.take().is_some() || self.phase == Phase::WifiSetup {
            // lost before the next stage took over: back to the setup screens
            if self.phase == Phase::Boot {
                self.enter_setup(Some((info.ssid, error))).await;
            } else {
                let m = self.failure_model(info.ssid, error);
                self.ui.model(Model::Wifi(m)).await;
            }
            return;
        }
        if self.stage_started {
            self.stage_link(false).await;
        }
        self.send_networks(false).await;
        // try the same network again at once; after that scans drive the reconnects
        if self.settings.network(&info.ssid).is_some() {
            self.t.reconnect = Some(Instant::now() + Duration::from_secs(1));
        }
    }

    async fn on_wifi(&mut self, ev: WifiEvent) {
        match ev {
            WifiEvent::ScanDone(Ok(raw)) => {
                self.scanning = false;
                self.hub.scan_done.signal(());
                let found = raw.len();
                self.nets = tidy_scan(raw);
                log::info!(
                    "wifi: scan done, {} networks ({} listed)",
                    found,
                    self.nets.len()
                );
                for e in &self.nets {
                    log::info!(
                        "wifi:   {:?} {} dBm ch {} {:?}",
                        e.ssid,
                        e.rssi,
                        e.channel,
                        e.auth
                    );
                }
                if self.phase == Phase::Boot {
                    if matches!(self.link, Link::Down) {
                        self.boot_step().await;
                    }
                    return;
                }
                if self.browsing {
                    self.send_networks(true).await;
                    if matches!(self.link, Link::Up(_)) {
                        self.browse_left = self.browse_left.saturating_sub(1);
                    }
                }
                let now = Instant::now();
                let free = matches!(self.link, Link::Down)
                    && self.sonic.is_none()
                    && self.connect_next.is_none()
                    && now >= self.quiet_until;
                if free {
                    if let Some(creds) = self.auto_candidate(now) {
                        self.start_connect(creds, Origin::Auto).await;
                    }
                }
            }
            WifiEvent::ScanDone(Err(e)) => {
                self.scanning = false;
                self.hub.scan_done.signal(());
                log::warn!("wifi: scan failed: {e}");
                self.on_scan_failed().await;
            }
            WifiEvent::Connected(info) => self.on_connected(info).await,
            WifiEvent::ConnectFailed(e) => self.on_connect_failed(e).await,
            WifiEvent::Disconnected(LinkError::Requested) => {}
            WifiEvent::Disconnected(e) => self.on_link_lost(e).await,
        }
    }

    // -------------------------------------------------------------------------------- sonic

    async fn stop_sonic(&mut self) {
        if self.sonic.take().is_some() {
            self.t.sonic_limit = None;
            self.shared.audio_cmd.send(AudioCmd::Stop).await;
            self.push_status().await;
        }
    }

    async fn start_sonic(&mut self, ssid: String) {
        self.stop_sonic().await;
        if !self.caps.audio.mic {
            let reason = WifiFail::Other;
            self.ui
                .model(Model::Wifi(WifiModel::Failed { ssid, reason }))
                .await;
            return;
        }
        self.abort_connect().await;
        let mut secret = [0u8; 32];
        self.hub.rng.borrow_mut().fill(&mut secret);
        self.sonic_seq = self.sonic_seq.wrapping_add(1);
        let id = self.sonic_seq;
        log::info!("sonic: starting session {id} for {ssid:?}");
        self.sonic = Some(Sonic {
            id,
            ssid: ssid.clone(),
        });
        self.t.sonic_limit = Some(Instant::now() + self.cfg.tuning.sonic_session_limit);
        self.browsing = false;
        self.shared
            .audio_cmd
            .send(AudioCmd::SonicStart { id, secret, ssid })
            .await;
        secret.fill(0);
        self.push_status().await;
    }

    async fn on_sonic(&mut self, ev: SonicEvent) {
        let current = self.sonic.as_ref().map(|s| s.id);
        match ev {
            SonicEvent::Ready { id, url } if Some(id) == current => {
                // encoded here, on the network core: it takes 0.1-0.2 s on the chip, and the
                // UI's task shares its core with the receiver that is listening by now (for
                // the board's frontend, which knows its box)
                let qr = P::Frontend::sonic_qr(&url, &self.caps.screen_desc());
                self.ui
                    .model(Model::Sonic(SonicModel::Invite { url, qr }))
                    .await;
            }
            SonicEvent::Phase { id, phase } if Some(id) == current => {
                self.ui.model(Model::Sonic(SonicModel::Phase(phase))).await;
            }
            SonicEvent::Password { id, password } if Some(id) == current => {
                let Some(s) = self.sonic.take() else { return };
                self.t.sonic_limit = None;
                self.ui
                    .model(Model::Sonic(SonicModel::Phase(SonicPhase::Done)))
                    .await;
                // let "password received" be seen, then connect
                self.connect_next = Some(Credentials {
                    ssid: s.ssid,
                    password: password.as_bytes().to_vec(),
                });
                self.t.connect_after = Some(Instant::now() + self.cfg.tuning.sonic_done_hold);
                self.push_status().await;
            }
            SonicEvent::Failed { id, error } if Some(id) == current => {
                log::warn!("sonic: session {id} failed: {error}");
                self.sonic = None;
                self.t.sonic_limit = None;
                self.push_status().await;
                self.ui.go(Route::Wifi).await;
                #[cfg(not(feature = "bringup"))]
                let text = "Microphone unavailable";
                // (bring-up builds say why: there may be no serial cable to read the log from)
                #[cfg(feature = "bringup")]
                let text = &alloc::format!("Microphone: {error}");
                self.ui.toast(ToastKind::Error, text).await;
            }
            // anything from a session that was cancelled meanwhile
            _ => {}
        }
    }

    // -------------------------------------------------------------------------------- actions

    /// Abort a connection attempt in progress (not an established link).
    async fn abort_connect(&mut self) {
        self.t.connect_after = None;
        self.connect_next = None;
        if matches!(self.link, Link::Connecting { .. }) {
            self.wifi.disconnect().await;
            self.link = Link::Down;
            self.t.guard = None;
            self.push_status().await;
        }
    }

    fn user_touched_wifi(&mut self) {
        self.quiet_until = Instant::now() + self.cfg.tuning.user_quiet;
    }

    async fn on_action(&mut self, action: Action) {
        match action {
            Action::WifiScan => {
                self.browsing = true;
                self.browse_left = self.cfg.tuning.browse_rescans;
                if !self.nets.is_empty() {
                    self.send_networks(true).await;
                }
                self.ui.model(Model::Wifi(WifiModel::Scanning)).await;
                self.start_scan().await;
            }
            Action::WifiConnect { ssid } => {
                let password = match self.settings.network(&ssid) {
                    Some(n) => n.password.clone(),
                    None => Vec::new(),
                };
                // ("Retry now" on a network whose password is stored hurries the automatic
                // attempts up; it is no reason to hold them back afterwards)
                if self.settings.network(&ssid).is_none() {
                    self.user_touched_wifi();
                }
                self.stop_sonic().await;
                self.abort_connect().await;
                self.start_connect(Credentials { ssid, password }, Origin::User)
                    .await;
            }
            Action::WifiPasswordBySound { ssid } => {
                self.user_touched_wifi();
                self.start_sonic(ssid).await;
            }
            Action::WifiCancel => {
                self.user_touched_wifi();
                self.stop_sonic().await;
                self.abort_connect().await;
                // the UI is back on the list
                self.browsing = true;
                self.browse_left = self.cfg.tuning.browse_rescans;
                self.send_networks(true).await;
            }
            Action::WifiForget { ssid } => {
                self.user_touched_wifi();
                if self.settings.forget(&ssid) {
                    log::info!("wifi: forgot {ssid:?}");
                    if let Err(e) = self
                        .settings
                        .save_networks(&mut *self.hub.kv.lock().await)
                        .await
                    {
                        log::warn!("wifi: could not save: {e}");
                    }
                }
                self.auto.retain(|a| a.ssid != ssid);
                let using = match &self.link {
                    Link::Up(info) => info.ssid == ssid,
                    Link::Connecting { creds, .. } => creds.ssid == ssid,
                    Link::Down => false,
                };
                if using {
                    self.wifi.disconnect().await;
                    let was_up = matches!(self.link, Link::Up(_));
                    self.link = Link::Down;
                    self.t.guard = None;
                    self.t.handover = None;
                    self.t.resync = None;
                    if was_up && self.stage_started {
                        self.stage_link(false).await;
                    }
                    self.push_status().await;
                }
                self.send_networks(true).await;
            }
            Action::LoadSettings => self.send_settings().await,
            Action::SetVolume(v) => {
                self.settings.volume = v.min(100);
                self.shared
                    .volume
                    .store(self.settings.volume, core::sync::atomic::Ordering::Relaxed);
                self.cfg_changed();
            }
            Action::SetUtcOffset(minutes) => {
                // shown at once (status bar clock, chat time separators); saved with the
                // other settings a moment after the last change
                self.settings.utc_offset_min = minutes.clamp(-720, 840);
                self.hub.view.borrow_mut().utc_offset_min = self.settings.utc_offset_min;
                self.cfg_changed();
                self.push_status().await;
            }
            Action::SetWakeWord(on) => {
                self.settings.wake.enabled = on;
                self.wake_changed();
            }
            Action::SetWakeAction(a) => {
                self.settings.wake.message = a == uimodel::WakeAction::Message;
                self.wake_changed();
            }
            Action::SetWakeSensitivity(s) => {
                self.settings.wake.sensitivity = match s {
                    uimodel::WakeSensitivity::Relaxed => 0,
                    uimodel::WakeSensitivity::Default => 1,
                    uimodel::WakeSensitivity::Strict => 2,
                };
                self.wake_changed();
            }
            Action::SetBrightness(b) => {
                self.settings.brightness = b.min(100);
                if self.caps.screen.backlight {
                    self.apply_backlight().await;
                }
                self.cfg_changed();
            }
            Action::SetPermissionMode(m) => {
                self.settings.permission = match m {
                    uimodel::PermissionMode::Ask => Permission::Ask,
                    uimodel::PermissionMode::Always => Permission::Always,
                    uimodel::PermissionMode::Never => Permission::Never,
                };
                self.hub.view.borrow_mut().permission = self.settings.permission;
                self.cfg_changed();
                // the broker's standing permission follows
                if self.cloud() {
                    self.stage_action(Action::SetPermissionMode(m)).await;
                }
            }
            Action::Reboot => {
                log::info!("station: reboot requested");
                self.stop_sonic().await;
                self.save_cfg().await;
                self.hub.power.lock().await.reboot().await;
                self.exit = Some(Exit::Reboot);
            }
            // the updater's: answered by its service (which runs with or without the cloud)
            Action::SetUpdateMode(_) | Action::SetUpdateCandidates(_) => {
                self.hub.upd.on_action(&action);
                self.settings.update_mode = self.hub.upd.mode.get().to_u8();
                self.settings.update_candidates =
                    self.hub.upd.channel.get() == fwupdate::Channel::Candidates;
                self.cfg_changed();
            }
            other if self.hub.upd.on_action(&other) => {}
            other => self.stage_action(other).await,
        }
    }

    fn cfg_changed(&mut self) {
        self.cfg_dirty = true;
        self.t.save = Some(Instant::now() + self.cfg.tuning.save_delay);
    }

    async fn save_cfg(&mut self) {
        self.t.save = None;
        if core::mem::take(&mut self.cfg_dirty) {
            match self.settings.save_cfg(&mut *self.hub.kv.lock().await).await {
                Ok(()) => log::info!("station: settings saved"),
                Err(e) => log::warn!("station: could not save settings: {e}"),
            }
        }
    }

    async fn send_settings(&mut self) {
        let mem = self.hub.sys.mem();
        let (wifi_ssid, ip) = match &self.link {
            Link::Up(i) => (
                Some(i.ssid.clone()),
                Some(format!("{}.{}.{}.{}", i.ip[0], i.ip[1], i.ip[2], i.ip[3])),
            ),
            _ => (None, None),
        };
        log::info!(
            "station: about: version {} internal free {} B (min {}), psram free {} B (min {})",
            self.hub.sys.version(),
            mem.internal_free,
            mem.internal_min_free,
            mem.psram_free,
            mem.psram_min_free
        );
        let model = uimodel::SettingsModel {
            volume: self.settings.volume,
            brightness: self.settings.brightness,
            permission: match self.settings.permission {
                Permission::Ask => uimodel::PermissionMode::Ask,
                Permission::Always => uimodel::PermissionMode::Always,
                Permission::Never => uimodel::PermissionMode::Never,
            },
            wifi_ssid,
            account: self.hub.view.borrow().account.clone(),
            version: match self.hub.sys.last_reset() {
                "" => String::from(self.hub.sys.version()),
                why => format!("{} (restarted: {why})", self.hub.sys.version()),
            },
            ip,
            free_ram_kb: mem.internal_free / 1024,
            free_psram_kb: mem.psram_free / 1024,
            psram_kb: mem.psram_total / 1024,
            storage: String::new(),
        };
        self.ui.model(Model::Settings(model)).await;
        self.ui
            .model(Model::UtcOffset(self.settings.utc_offset_min))
            .await;
        // "Hey Grok" needs a microphone, a speaker and somebody to call
        let has_wake = self.caps.audio.mic && self.caps.audio.speaker && self.cfg.cloud.is_some();
        let wake = has_wake.then_some(uimodel::WakeSettings {
            enabled: self.settings.wake.enabled,
            sensitivity: match self.settings.wake.sensitivity {
                0 => uimodel::WakeSensitivity::Relaxed,
                1 => uimodel::WakeSensitivity::Default,
                _ => uimodel::WakeSensitivity::Strict,
            },
            action: if self.settings.wake.message {
                uimodel::WakeAction::Message
            } else {
                uimodel::WakeAction::Call
            },
        });
        self.ui.model(Model::WakeWord(wake)).await;
        let skill = self.hub.view.borrow().skill;
        self.ui.model(Model::Skill(skill)).await;
    }

    // -------------------------------------------------------------------------------- time, status

    async fn on_time(&mut self, unix: u64) {
        if !crate::time::plausible(unix, self.cfg.build_unix) {
            log::warn!("time: the time source says it is before this firmware was built: ignored");
            return;
        }
        let before = self.hub.now_unix();
        self.hub.set_unix(unix).await;
        let c = civil_from_unix(unix, 0);
        log::info!(
            "time: set {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC (was {})",
            c.year,
            c.month,
            c.day,
            c.hour,
            c.minute,
            c.second,
            match before {
                Some(b) => format!("{:+} s off", b as i64 - unix as i64),
                None => String::from("unset"),
            }
        );
        self.push_status().await;
    }

    async fn refresh_battery(&mut self) {
        if self.caps.battery {
            self.battery = self.hub.power.lock().await.battery().await;
            self.hub.view.borrow_mut().battery = self.battery;
        }
    }

    /// "Hey Grok" was switched or tuned in Settings: listen (or stop) at once, save soon.
    fn wake_changed(&mut self) {
        self.hub.view.borrow_mut().wake = self.settings.wake;
        self.hub.rearm_wake();
        self.cfg_changed();
    }

    async fn push_status(&mut self) {
        self.publish_wifi();
        let (time, date) = match self.hub.now_unix() {
            Some(t) => {
                let c = civil_from_unix(t, self.settings.utc_offset_min);
                (Some((c.hour, c.minute)), Some((c.weekday, c.day, c.month)))
            }
            None => (None, None),
        };
        let wifi = match &self.link {
            Link::Down => uimodel::WifiLevel::Off,
            Link::Connecting { .. } => uimodel::WifiLevel::Connecting,
            Link::Up(info) => match self.wifi.status() {
                LinkStatus::Up(now) => uimodel::WifiLevel::Bars(bars(now.rssi)),
                _ => uimodel::WifiLevel::Bars(bars(info.rssi)),
            },
        };
        let status = uimodel::Status {
            time,
            date,
            wifi,
            battery: self.battery.map(|b| b.percent),
            charging: self.battery.is_some_and(|b| b.charging),
            cloud: self.hub.view.borrow().cloud,
            audio: if self.sonic.is_some() {
                uimodel::AudioState::Recording
            } else {
                self.hub.view.borrow().audio
            },
        };
        if self.status != Some(status) {
            self.status = Some(status);
            self.ui.model(Model::Status(status)).await;
        }
    }

    /// Something is going on right now that the radio stays awake for: the station is not
    /// online and signed in yet (set-up, sign-in, a lost link), a call, somebody has the
    /// microphone or the speaker, a request of a bot is in flight (file transfers are
    /// requests), the updater checks or downloads. What comes and goes in a moment leaves
    /// its time instead: [`Hub::net_wanted`], [`Shared::last_input`].
    fn net_busy(&self) -> bool {
        let hub = &self.hub;
        let online = matches!(self.link, Link::Up(_))
            && self.phase == Phase::Online
            && (!self.cloud() || hub.view.borrow().cloud == uimodel::CloudState::Online);
        !online || hub.in_call.get() || hub.audio_busy() || hub.upd.net_busy()
    }

    /// Lets the radio sleep between beacons when nothing has happened for
    /// [`POWER_SAVE_AFTER`], and wakes it the moment something does.
    fn follow_power_save(&mut self, now: Instant) {
        if self.net_busy() {
            self.busy_seen = now;
        }
        // (the second in which the last touch or key came, to its end)
        let input = self
            .shared
            .last_input
            .load(core::sync::atomic::Ordering::Acquire);
        let last = self
            .busy_seen
            .max(self.hub.net_wanted_at())
            .max(Instant::from_secs(u64::from(input)));
        let at = last + POWER_SAVE_AFTER;
        let want = now >= at;
        // (while something is going on this looks again every ten seconds)
        self.t.power_save = (!want).then_some(at);
        if want != self.power_save {
            self.power_save = want;
            self.shared
                .radio_dozes
                .store(want, core::sync::atomic::Ordering::Relaxed);
            self.wifi.set_power_save(want);
        }
    }

    async fn on_timers(&mut self) {
        let now = Instant::now();
        self.follow_power_save(now);
        if due(&mut self.t.connect_after, now) {
            if let Some(creds) = self.connect_next.take() {
                self.start_connect(creds, Origin::User).await;
            }
        }
        if due(&mut self.t.guard, now) && matches!(self.link, Link::Connecting { .. }) {
            if core::mem::take(&mut self.connect_refused) {
                self.on_connect_failed(LinkError::Other(0)).await;
            } else {
                log::warn!("wifi: no answer to the connection attempt");
                self.wifi.disconnect().await;
                self.on_connect_failed(LinkError::Timeout).await;
            }
        }
        if due(&mut self.t.scan_failed, now) {
            self.on_scan_failed().await;
        }
        if due(&mut self.t.boot_retry, now)
            && self.phase == Phase::Boot
            && matches!(self.link, Link::Down)
        {
            self.boot_step().await;
        }
        if due(&mut self.t.reconnect, now)
            && matches!(self.link, Link::Down)
            && self.sonic.is_none()
            && self.connect_next.is_none()
        {
            // the network used last (most recently used is first)
            if let Some(n) = self.settings.networks.first() {
                let creds = Credentials {
                    ssid: n.ssid.clone(),
                    password: n.password.clone(),
                };
                self.start_connect(creds, Origin::Auto).await;
            }
        }
        if due(&mut self.t.scan, now) {
            self.start_scan().await;
        }
        if let Some((first, last)) = self.t.handover {
            if now >= first && (self.hub.now_unix().is_some() || now >= last) {
                self.t.handover = None;
                if matches!(self.link, Link::Up(_)) {
                    self.set_phase(Phase::Online);
                    self.stage_started = true;
                    self.stage_start().await;
                }
            } else if now >= first {
                // waiting for the clock: look again shortly (or when it arrives)
                self.t.handover = Some((now + Duration::from_millis(100), last));
            }
        }
        if due(&mut self.t.save, now) {
            self.save_cfg().await;
        }
        if due(&mut self.t.status, now) {
            self.refresh_battery().await;
            self.push_status().await;
            self.t.status = Some(now + self.cfg.tuning.status_period);
        }
        if due(&mut self.t.sonic_limit, now) && self.sonic.is_some() {
            log::info!("sonic: session timed out");
            self.stop_sonic().await;
            self.ui.go(Route::Wifi).await;
            self.ui
                .toast(ToastKind::Info, "Password entry timed out")
                .await;
        }
        if due(&mut self.t.resync, now) && matches!(self.link, Link::Up(_)) {
            self.shared.time_request.signal(());
            self.t.resync = Some(now + self.cfg.tuning.time_resync);
        }
    }
}
