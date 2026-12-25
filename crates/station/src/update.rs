//! Firmware self-update: the station's side of `crates/fwupdate` (see its `README.md` and `docs/decisions/ota-rollback.md`).
//!
//! ```text
//! AppParts::update ─► Ctl::open ─► run()  every few seconds, or when poked:
//!   (flash, slot,       │            Service::tick ─► check / download / verify / switch / confirm
//!    boot report)       │            events ─► Model::Update, Model::UpdateAsk, toasts, the restart
//!                       └─► FwCommand (`fwupdate` in the bot's shell: Origin::Bot)
//!                           Shared::console (`fwupdate …` typed by the owner: Origin::Owner)
//! ```
//!
//! * `UpdHub` (`crate::hub::upd`) is the part every side reaches through the hub: the snapshot behind
//!   `/proc/fwupdate` and the About page, the user's answers, what the station knows about
//!   "idle" and "how far up".
//! * [`Ctl`] holds the updater, the service state and the page buffer behind one mutex. The
//!   service task and the shell command take it with `try_lock`: a download or an installation
//!   keeps it for minutes, and whoever comes meanwhile is told "busy".
//! * The HTTP client ([`UpdateHttp`], `update/http.rs`) is a pull-style GET over [`Net`]:
//!   range, redirects (GitHub's release downloads), a read time-out, `http://` and `https://`.

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt::Write as _;
use core::sync::atomic::Ordering;

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use fwupdate::status::percent;
use fwupdate::{
    BoardId, BootReport, Channel, Command, ConfirmInstall, Event, FlashOp, Identity,
    InstallRequest, LastCheck, Layout, Level, Mode, Now, Origin, Pacer, Phase, Relation, Restart,
    Service, Slot, State, StateStore, Step, UpdateError, Updater, Version, STATE_LEN,
};
use shell::{ByteSink, ExtArgs, ExternalCommand};
use uimodel::{Action, Model, ToastKind, UpdateModel, UpdateQuestion, UpdateState};
use vfs::{async_trait, OpenFlags, SeekFrom, Vfs};

use crate::hub::upd::{Shown, UpdHub, View};
use crate::hub::Hub;
use crate::platform::{KvError, KvStore, LinkStatus, Platform, Rng};
use crate::settings::Permission;
use crate::ui_port::UiPort;
use crate::{Shared, UiMsg};

mod http;

pub(crate) use http::UpdateHttp;

/// The key of the updater's record in the settings store (device state, not account state:
/// sign-out leaves it alone).
pub const KEY_STATE: &str = "fwupd";
/// The shell command.
pub const COMMAND: &str = "fwupdate";
/// Its line for `help`.
pub const COMMAND_HELP: &str =
    "fwupdate [status|check|apply|cancel|FILE]   firmware version and update";

/// What a platform that can update itself hands to the station ([`crate::AppParts::update`];
/// `None` there = the feature is absent: a development flash layout, a board without A/B
/// slots).
pub struct UpdateParts<P: Platform> {
    /// The flash chip (absolute offsets).
    pub flash: P::UpdateFlash,
    /// The updater's working buffer.
    pub buf: P::PageBuf,
    /// Where the slots and the boot selection are.
    pub layout: Layout,
    /// The slot this firmware runs from.
    pub slot: Slot,
    /// What `fwupdate::boot_check` found at the start of this boot.
    pub report: BootReport,
    /// The running image's id, which packages must carry (`s3-compact`).
    pub image: &'static str,
    /// The board's (`core2-v13`), which the manifest's releases name.
    pub board: &'static str,
    /// The chip id application images must carry.
    pub chip_id: u16,
    /// The running firmware.
    pub version: Version,
    /// The same as built, with a development build's suffix (`0.3.1-g1a2b3c4`): what About
    /// shows.
    pub version_text: &'static str,
    /// Stable bytes of this station (the MAC address), for staged rollouts.
    pub device_id: [u8; 6],
}

/// `board_name`: what the About page shows (`BoardCaps.name`; packages carry the id).
fn model_of(v: &View, mode: Mode, channel: Channel, board_name: &str) -> UpdateModel {
    let p = &v.progress;
    let target = p.target.unwrap_or(Version::NONE);
    let state = if p.trial.is_some() {
        UpdateState::Verifying
    } else if p.phase == Phase::Downloading && v.active {
        UpdateState::Downloading {
            version: target.to_string(),
            percent: percent(p.written, p.total),
        }
    } else if matches!(p.phase, Phase::Staged | Phase::Activated) {
        UpdateState::Ready {
            version: target.to_string(),
        }
    } else if v.checking {
        UpdateState::Checking
    } else if let Some(e) = v.error {
        UpdateState::Failed(format!("Update check failed: {e}"))
    } else if v.last_check == LastCheck::UpToDate {
        UpdateState::UpToDate
    } else if let Some(f) = p.failed {
        UpdateState::Failed(format!(
            "Last update failed: {} {}",
            f.version,
            f.reason.text()
        ))
    } else {
        UpdateState::Idle
    };
    UpdateModel {
        version: String::from(v.version),
        board: String::from(board_name),
        slot: String::from(p.slot.label()),
        mode: match mode {
            Mode::Automatic => uimodel::UpdateMode::Automatic,
            Mode::Ask => uimodel::UpdateMode::Ask,
            Mode::Off => uimodel::UpdateMode::Off,
        },
        candidates: channel == Channel::Candidates,
        state,
        // (the button's label names the running version: it is offered for that one only)
        reinstall: p.trial.is_none()
            && p.phase == Phase::Idle
            && !v.checking
            && matches!(v.offer, Some((_, Relation::Same))),
    }
}

/// Tell the UI what the updater is doing, if that changed.
async fn publish<P: Platform>(hub: &Hub<P>) {
    let Some(v) = hub.upd.view.get() else { return };
    let model = model_of(&v, hub.upd.mode.get(), hub.upd.channel.get(), hub.caps.name);
    if hub.upd.sent.borrow().as_ref() == Some(&model) {
        return;
    }
    *hub.upd.sent.borrow_mut() = Some(model.clone());
    UiPort::new(hub.shared)
        .model(Model::Update(Some(model)))
        .await;
}

/// How far the station is up (the health evidence of a firmware on trial, and what the next
/// one is expected to reach).
fn level<P: Platform>(hub: &Hub<P>) -> Option<Level> {
    if !hub.shared.ui_ready.load(Ordering::Acquire) {
        return None;
    }
    let up = matches!(hub.view.borrow().link, LinkStatus::Up(_));
    Some(match (up, hub.upd.backend_seen.get()) {
        (true, true) => Level::Backend,
        (true, false) => Level::Wifi,
        (false, _) => Level::Ui,
    })
}

/// The station is not in the middle of being set up: it has no cloud side, or that is online
/// (signed in, the skill question answered).
fn settled<P: Platform>(hub: &Hub<P>) -> bool {
    hub.cfg.cloud.is_none() || hub.view.borrow().cloud == uimodel::CloudState::Online
}

/// Would a restart interrupt nothing and nobody?
fn idle<P: Platform>(hub: &Hub<P>) -> bool {
    let u = &hub.upd;
    let cfg = &hub.cfg.update.idle;
    let now = Instant::now();
    let uptime = now.as_secs() as u32;
    // (a request that never ended is not believed for ever)
    let bot_busy = u.bot_busy.get() > 0 && now - u.bot_since.get() < Duration::from_secs(15 * 60);
    let bot_recent = u
        .bot_last
        .get()
        .is_some_and(|t| now - t < Duration::from_secs(cfg.after_bot_s as u64));
    let quiet_for = match hub.shared.last_input.load(Ordering::Acquire) {
        0 => u32::MAX,
        at => uptime.saturating_sub(at - 1),
    };
    let quiet = if u.fg_app.get() {
        cfg.after_app_input_s.max(cfg.after_input_s)
    } else {
        cfg.after_input_s
    };
    let (quiet, after_boot) = if settled(hub) {
        (quiet, cfg.after_boot_s)
    } else {
        (
            quiet.max(cfg.unsettled_s),
            cfg.after_boot_s.max(cfg.unsettled_s),
        )
    };
    // the owner's own "restart" on the device is not held up by the tap that said so
    let patient = !u.owner_go.get();
    !hub.in_call.get()
        && !hub.audio_busy()
        && !bot_busy
        && !bot_recent
        && u.shown.get() == Shown::None
        && (!patient || (quiet_for >= quiet && uptime >= after_boot))
}

// ------------------------------------------------------------------------------------------
// The state record, the pacer, the on-device question

/// The updater's record as one key of the settings store (a `set` there is atomic).
pub(crate) struct KvState<P: Platform>(Rc<Hub<P>>);

impl<P: Platform> StateStore for KvState<P> {
    type Error = KvError;

    async fn load(&mut self, buf: &mut [u8; STATE_LEN]) -> Result<bool, KvError> {
        Ok(self.0.kv.lock().await.get(KEY_STATE, buf).await? == Some(STATE_LEN))
    }

    async fn store(&mut self, record: &[u8; STATE_LEN]) -> Result<(), KvError> {
        self.0.kv.lock().await.set(KEY_STATE, record).await?;
        if let Some(state) = State::decode(record) {
            self.0.upd.note_state(&state);
        }
        Ok(())
    }
}

/// Between two flash operations: let the rest of the station run, show progress, and hold
/// the update back while the user needs the device.
struct StationPacer<'a, P: Platform> {
    hub: &'a Hub<P>,
    shown: Option<u8>,
}

impl<P: Platform> Pacer for StationPacer<'_, P> {
    async fn pause(&mut self, step: Step) {
        if step.op == FlashOp::Read {
            // reading back stalls nobody
            embassy_futures::yield_now().await;
            return;
        }
        let hub = self.hub;
        hub.net_wanted();
        if let Some(mut v) = hub.upd.view.get() {
            v.active = true;
            v.progress.written = step.done;
            v.progress.total = step.total;
            hub.upd.view.set(Some(v));
        }
        let pct = percent(step.done, step.total);
        if self.shown.is_none() {
            log::info!("update: writing {} bytes to the other slot", step.total);
        }
        if self.shown != Some(pct) {
            self.shown = Some(pct);
            publish(hub).await;
        }
        // both cores stood still for the operation that just ended: let the network stack,
        // the UI and the audio path run
        Timer::after(Duration::from_millis(3)).await;
        // nobody wants flash stalls in a call, a dictation or the acoustic WiFi setup
        while hub.in_call.get() || hub.audio_busy() {
            Timer::after(Duration::from_millis(500)).await;
        }
    }
}

/// Takes the question off the screen when the asking ends, however it ends.
struct AskGuard<'a>(&'a UpdHub, &'static Shared);

impl Drop for AskGuard<'_> {
    fn drop(&mut self) {
        if self.0.shown.get() == Shown::Install {
            self.0.shown.set(Shown::None);
            if !self.1.try_send_ui(UiMsg::Model(Model::UpdateAsk(None))) {
                self.0.stale.set(true);
            }
            self.0.poke.signal(());
        }
    }
}

/// "Install firmware 1.5.0 from the bot?" — unless the owner has set "Bot access: Always".
struct Gate<'a, P: Platform> {
    hub: &'a Hub<P>,
}

impl<P: Platform> ConfirmInstall for Gate<'_, P> {
    async fn confirm_install(&mut self, r: &InstallRequest) -> bool {
        let hub = self.hub;
        if hub.view.borrow().permission == Permission::Always {
            log::info!(
                "update: the bot installs firmware {} (Bot access: Always, not asked)",
                r.version
            );
            return true;
        }
        log::info!(
            "update: asking the owner: install firmware {} from the bot? (running {})",
            r.version,
            r.running
        );
        hub.upd.install_answer.reset();
        hub.upd.shown.set(Shown::Install);
        let _guard = AskGuard(&hub.upd, hub.shared);
        UiPort::new(hub.shared)
            .model(Model::UpdateAsk(Some(UpdateQuestion::Install {
                version: r.version.to_string(),
                running: r.running.to_string(),
                older: r.relation == Relation::Older,
            })))
            .await;
        let answer = with_timeout(
            hub.cfg.update.confirm_timeout,
            hub.upd.install_answer.wait(),
        )
        .await;
        match answer {
            Ok(yes) => {
                log::info!(
                    "update: the owner {} the installation",
                    if yes { "allowed" } else { "declined" }
                );
                yes
            }
            Err(_) => {
                log::info!("update: the question was not answered: no");
                false
            }
        }
    }
}

/// Marks a file installation that was dropped half way (the command was cancelled).
struct AbortGuard<'a>(&'a UpdHub, bool);

impl Drop for AbortGuard<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.abort.set(true);
            self.0.poke.signal(());
        }
    }
}

// ------------------------------------------------------------------------------------------
// The updater and its service

struct Core<P: Platform> {
    up: Updater<P::UpdateFlash, KvState<P>>,
    svc: Service,
    buf: P::PageBuf,
}

/// The updater, the service state and the page buffer in one cell: the service task and the
/// shell command take turns.
pub(crate) struct Ctl<P: Platform> {
    hub: Rc<Hub<P>>,
    core: Mutex<NoopRawMutex, Core<P>>,
    image: BoardId,
    device_id: [u8; 6],
    /// The source is asked on the schedule (Automatic and Ask). Not for a development build
    /// (`Version::is_development`): whoever flashed it did so on purpose; only "Check now"
    /// asks.
    auto_check: bool,
    /// The shell's file tree, once there is one (for `fwupdate FILE` on the console).
    pub vfs: RefCell<Option<Rc<Vfs>>>,
}

/// A package file as the byte stream the installer reads.
struct FileSource(vfs::File);

#[derive(Debug)]
struct FileError;

impl embedded_io_async::Error for FileError {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        embedded_io_async::ErrorKind::Other
    }
}

impl core::fmt::Display for FileError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("file read failed")
    }
}

impl core::error::Error for FileError {}

impl embedded_io_async::ErrorType for FileSource {
    type Error = FileError;
}

impl embedded_io_async::Read for FileSource {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, FileError> {
        self.0.read(buf).await.map_err(|_| FileError)
    }
}

/// Console output: one log line per line of text.
struct LogSink;

#[async_trait(?Send)]
impl ByteSink for LogSink {
    async fn write_all(&mut self, data: &[u8]) -> shell::IoResult<()> {
        for line in String::from_utf8_lossy(data).lines() {
            log::info!("console: {line}");
        }
        Ok(())
    }
}

fn uptime_s() -> u32 {
    Instant::now().as_secs() as u32
}

impl<P: Platform> Ctl<P> {
    /// Start the updater from what the platform found at boot. `None` in, `None` out: the
    /// station then has no self-update.
    pub async fn open(hub: &Rc<Hub<P>>, parts: Option<UpdateParts<P>>) -> Option<Rc<Self>> {
        let p = parts?;
        let (Some(image), Some(board)) = (BoardId::new(p.image), BoardId::new(p.board)) else {
            log::error!("update: bad id {:?} {:?}", p.image, p.board);
            return None;
        };
        let cfg = fwupdate::Config::new(Identity {
            image,
            board,
            chip_id: p.chip_id,
            running: p.version,
        });
        let store = KvState(hub.clone());
        let up = Updater::open(p.flash, store, p.layout, cfg, p.slot, p.report).await;
        let mut seed = [0u8; 4];
        hub.rng.borrow_mut().fill(&mut seed);
        let u = &hub.cfg.update;
        let auto_check = !p.version.is_development();
        let svc = Service::new(u.schedule, u.health, u32::from_le_bytes(seed), uptime_s());
        hub.upd.view.set(Some(View {
            board: p.board,
            version: p.version_text,
            progress: up.progress(),
            last_check: LastCheck::Never,
            offer: None,
            checking: false,
            active: false,
            error: None,
        }));
        log::info!(
            "update: firmware {} ({}) for {} in {}; source {}{}",
            p.version_text,
            p.image,
            p.board,
            p.slot.label(),
            if u.url.is_empty() { "none" } else { u.url },
            if auto_check {
                ""
            } else {
                " (a development build: no automatic check)"
            }
        );
        Some(Rc::new(Ctl {
            hub: hub.clone(),
            core: Mutex::new(Core {
                up,
                svc,
                buf: p.buf,
            }),
            image,
            device_id: p.device_id,
            auto_check,
            vfs: RefCell::new(None),
        }))
    }

    /// Bring the snapshot in line with the updater. `error`: `Some(e)` = what just failed,
    /// `None` = keep what was there (`clear` forgets it).
    fn snapshot(&self, c: &Core<P>, error: Option<UpdateError>, clear: bool) {
        let u = &self.hub.upd;
        let Some(old) = u.view.get() else { return };
        u.view.set(Some(View {
            board: old.board,
            version: old.version,
            progress: c.up.progress(),
            last_check: c.svc.last_check(),
            offer: c.svc.offer().map(|o| (o.release.version, o.relation)),
            checking: false,
            active: false,
            error: if clear { None } else { error.or(old.error) },
        }));
        // a question about a firmware that is no longer staged is void
        if u.restart_q.get().is_some() && c.up.staged() != u.restart_q.get() {
            u.restart_q.set(None);
        }
    }

    /// The updater, unless the service (a download) or another command keeps it: a check
    /// that is just being answered is waited for.
    async fn take(&self) -> Option<embassy_sync::mutex::MutexGuard<'_, NoopRawMutex, Core<P>>> {
        with_timeout(Duration::from_secs(2), self.core.lock())
            .await
            .ok()
    }

    async fn busy(&self, err: &mut dyn ByteSink) -> i32 {
        let mut text = String::from("fwupdate: busy");
        if let Some(v) = self.hub.upd.view.get() {
            let p = v.progress;
            if let (Phase::Downloading, Some(t)) = (p.phase, p.target) {
                let _ = write!(text, " (downloading {t}, {}%)", percent(p.written, p.total));
            }
        }
        text.push('\n');
        let _ = err.write_all(text.as_bytes()).await;
        1
    }

    /// `fwupdate ARGS…` (without the command's own name): the exit status. 0 done, 1 failed
    /// (the reason on `err`), 2 usage.
    pub async fn command(
        &self,
        args: &[&str],
        origin: Origin,
        vfs: Option<&Vfs>,
        cwd: &str,
        out: &mut dyn ByteSink,
        err: &mut dyn ByteSink,
    ) -> i32 {
        let hub = &*self.hub;
        let u = &hub.upd;
        let command = match fwupdate::parse_command(args) {
            Ok(c) => c,
            Err(message) => {
                let _ = err.write_all(format!("{message}\n").as_bytes()).await;
                return 2;
            }
        };
        match command {
            Command::Help => {
                let _ = out.write_all(fwupdate::USAGE.as_bytes()).await;
                0
            }
            Command::Status => {
                let mut text = String::new();
                u.status_text(&mut text);
                let _ = out.write_all(text.as_bytes()).await;
                0
            }
            Command::Check => {
                if hub.cfg.update.url.is_empty() {
                    let _ = err
                        .write_all(b"fwupdate: this firmware has no update source\n")
                        .await;
                    return 1;
                }
                if self.take().await.is_none() {
                    return self.busy(err).await;
                }
                let before = u.events.get();
                u.check_now.set(true);
                u.poke.signal(());
                // the answer, or the download it started (which takes minutes)
                let end = Instant::now() + Duration::from_secs(20);
                loop {
                    Timer::after(Duration::from_millis(100)).await;
                    let downloading = u.view.get().is_some_and(|v| v.active);
                    if u.events.get() != before || downloading || Instant::now() >= end {
                        break;
                    }
                }
                let Some(v) = u.view.get() else { return 1 };
                let answered = u.events.get() != before;
                let text = match (v.progress.phase, v.last_check) {
                    (Phase::Downloading, LastCheck::Available(t)) if v.active => {
                        format!("update {t} available, downloading\n")
                    }
                    (Phase::Staged, LastCheck::Available(t)) if answered => {
                        format!("update {t} downloaded; the station restarts when idle (or run: fwupdate apply)\n")
                    }
                    (_, LastCheck::UpToDate) if answered => String::from("up to date\n"),
                    _ if answered => {
                        let why = v.error.map_or(String::from("failed"), |e| e.to_string());
                        let _ = err
                            .write_all(format!("fwupdate: check failed: {why}\n").as_bytes())
                            .await;
                        return 1;
                    }
                    _ => String::from("the check is still running (see: fwupdate status)\n"),
                };
                let _ = out.write_all(text.as_bytes()).await;
                0
            }
            Command::Apply => {
                let Some(mut core) = self.take().await else {
                    return self.busy(err).await;
                };
                match core.up.staged() {
                    Some(v) => {
                        core.svc.approve_restart();
                        if origin == Origin::Owner {
                            u.owner_go.set(true);
                        }
                        u.restart_q.set(None);
                        u.poke.signal(());
                        let text = format!("restarting into {v} when idle\n");
                        let _ = out.write_all(text.as_bytes()).await;
                        0
                    }
                    None => {
                        let text = format!("fwupdate: {}\n", UpdateError::NothingStaged);
                        let _ = err.write_all(text.as_bytes()).await;
                        1
                    }
                }
            }
            Command::Cancel => {
                let Some(mut core) = self.take().await else {
                    return self.busy(err).await;
                };
                let r = core.up.cancel().await;
                self.snapshot(&core, None, true);
                u.poke.signal(());
                match r {
                    Ok(()) => {
                        let _ = out.write_all(b"cancelled\n").await;
                        0
                    }
                    Err(e) => {
                        let _ = err.write_all(format!("fwupdate: {e}\n").as_bytes()).await;
                        1
                    }
                }
            }
            Command::Install(file) => {
                let Some(vfs) = vfs else {
                    let _ = err.write_all(b"fwupdate: no file system yet\n").await;
                    return 1;
                };
                let path = vfs::path::resolve(cwd, file);
                let source = match vfs.open(&path, OpenFlags::READ).await {
                    Ok(f) => f,
                    Err(e) => {
                        let text = format!("fwupdate: {file}: {}\n", e.as_str());
                        let _ = err.write_all(text.as_bytes()).await;
                        return 1;
                    }
                };
                // a file shorter than its header says is not worth a question on the screen
                let mut head = [0u8; fwupdate::package::HEADER_LEN];
                let size = source.stat().await.map_or(0, |m| m.size);
                let short = match source.read_full(&mut head).await {
                    // (a package of another image is refused as that, whatever its length)
                    Ok(n) => fwupdate::Header::parse(&head[..n]).is_ok_and(|h| {
                        h.image == self.image && size > 0 && size < h.package_len()
                    }),
                    Err(_) => false,
                };
                if short || source.seek(SeekFrom::Start(0)).await.is_err() {
                    let text = format!("fwupdate: {}\n", UpdateError::Truncated);
                    let _ = err.write_all(text.as_bytes()).await;
                    return 1;
                }
                let Some(mut core) = self.take().await else {
                    return self.busy(err).await;
                };
                let c = &mut *core;
                log::info!("update: installing {path} ({origin:?})");
                let mut source = FileSource(source);
                let mut gate = Gate { hub };
                let mut pacer = StationPacer { hub, shown: None };
                let mut dropped = AbortGuard(u, true);
                let r =
                    c.up.install(&mut source, origin, &mut gate, &mut c.buf, &mut pacer)
                        .await;
                dropped.1 = false;
                let status = match r {
                    Ok(header) => {
                        // the owner's yes (or "Bot access: Always") is also the consent to
                        // restart; the owner at the console typed the command himself
                        c.svc.approve_restart();
                        let text = format!(
                            "firmware {} staged; the station restarts when idle (or run: fwupdate apply)\n",
                            header.version
                        );
                        let _ = out.write_all(text.as_bytes()).await;
                        0
                    }
                    Err(e) => {
                        // a file that broke off is not resumed
                        let state = c.up.state();
                        if state.phase == Phase::Downloading
                            && state.target.is_some_and(|t| t.origin != Origin::Auto)
                        {
                            let _ = c.up.cancel().await;
                        }
                        log::warn!("update: {path} not installed: {e}");
                        let _ = err.write_all(format!("fwupdate: {e}\n").as_bytes()).await;
                        1
                    }
                };
                self.snapshot(c, None, false);
                let _ = source.0.close().await;
                u.poke.signal(());
                status
            }
        }
    }

    /// A line the owner typed on the console (`fwupdate …`).
    async fn console(&self, line: &str) {
        let mut words = line.split_ascii_whitespace();
        if words.next() != Some(COMMAND) {
            log::warn!("console: unknown command for the station: {line}");
            return;
        }
        let args: Vec<&str> = words.collect();
        let vfs = self.vfs.borrow().clone();
        let status = self
            .command(
                &args,
                Origin::Owner,
                vfs.as_deref(),
                "/home",
                &mut LogSink,
                &mut LogSink,
            )
            .await;
        log::info!("console: fwupdate: exit {status}");
    }
}

/// Which question is on screen, if any: the notice of an undone update first, then "Restart
/// to update?" (not while the audio devices are with dictation, a call or the wake word).
async fn questions<P: Platform>(hub: &Hub<P>, running: Version) {
    let u = &hub.upd;
    if u.shown.get() == Shown::Install {
        return;
    }
    // (and not over the sign-in code or the skill question, unless they have been there long)
    let setup = !settled(hub) && uptime_s() < hub.cfg.update.idle.unsettled_s;
    let voice =
        setup || hub.in_call.get() || hub.audio_busy() || Instant::now() < u.hold_until.get();
    let (want, question) = if let Some(f) = u.notice.get() {
        let text = format!(
            "Update {} {}. Still on {running}.",
            f.version,
            f.reason.text()
        );
        (Shown::Notice, Some(UpdateQuestion::Notice(text)))
    } else if let Some(v) = u.restart_q.get().filter(|_| !voice) {
        let version = v.to_string();
        (Shown::Restart(v), Some(UpdateQuestion::Restart { version }))
    } else {
        (Shown::None, None)
    };
    let stale = u.stale.replace(false);
    if want != u.shown.get() || (stale && want == Shown::None) {
        u.shown.set(want);
        UiPort::new(hub.shared)
            .model(Model::UpdateAsk(question))
            .await;
    }
}

/// The update service: runs for the life of the station. Without the feature it only
/// answers the console.
pub(crate) async fn run<P: Platform>(hub: Rc<Hub<P>>, ctl: Option<Rc<Ctl<P>>>) -> ! {
    let Some(ctl) = ctl else {
        loop {
            let line = hub.shared.console.receive().await;
            log::warn!("console: {line}: this station cannot update itself");
        }
    };
    // the owner's console beside the service: `fwupdate check` waits for the service's answer
    match embassy_futures::select::select(service(&hub, &ctl), console(&hub, &ctl)).await {
        embassy_futures::select::Either::First(never) => never,
        embassy_futures::select::Either::Second(never) => never,
    }
}

async fn console<P: Platform>(hub: &Hub<P>, ctl: &Ctl<P>) -> ! {
    loop {
        let line = hub.shared.console.receive().await;
        ctl.console(&line).await;
    }
}

async fn service<P: Platform>(hub: &Rc<Hub<P>>, ctl: &Ctl<P>) -> ! {
    let ui = UiPort::new(hub.shared);
    let cfg = &hub.cfg.update;
    let u = &hub.upd;
    let running = match u.view.get() {
        Some(v) => v.progress.running,
        None => Version::NONE,
    };
    let mut http = UpdateHttp {
        net: &hub.net,
        wanted: &|| hub.net_wanted(),
        timeout: cfg.read_timeout,
    };
    loop {
        publish(hub).await;
        questions(hub, running).await;
        embassy_futures::select::select(Timer::after(cfg.tick), u.poke.wait()).await;
        // (an installation from a file has the updater: it tells the UI itself)
        let Ok(mut core) = ctl.core.try_lock() else {
            continue;
        };
        let c = &mut *core;
        if u.abort.replace(false) {
            let state = c.up.state();
            if state.phase == Phase::Downloading
                && state.target.is_some_and(|t| t.origin != Origin::Auto)
            {
                log::info!("update: the installation was abandoned");
                let _ = c.up.cancel().await;
            }
        }
        let mut by_hand = false;
        if u.check_now.replace(false) {
            if cfg.url.is_empty() {
                ui.toast(ToastKind::Info, "No update address configured")
                    .await;
            } else {
                c.svc.check_now();
                by_hand = true;
            }
        }
        if u.reinstall.replace(false) {
            c.svc.install_offer();
            by_hand = true;
        }
        if u.restart.take() == Some(true) {
            c.svc.approve_restart();
        }
        if by_hand {
            if let Some(mut v) = u.view.get() {
                v.checking = true;
                v.error = None;
                u.view.set(Some(v));
            }
            publish(hub).await;
        }
        // "Release candidates" counts from the next check
        let url = cfg.manifest(u.channel.get());
        // Without a source, or without the wall clock that certificate dates are checked
        // against, the periodic check stays away; a staged firmware is still switched to.
        let no_source = url.is_empty() || (url.starts_with("https://") && hub.now_unix().is_none());
        let mode = match u.mode.get() {
            Mode::Automatic if no_source && c.up.staged().is_none() => Mode::Off,
            Mode::Automatic | Mode::Ask if !ctl.auto_check && c.up.staged().is_none() => Mode::Off,
            mode => mode,
        };
        let now = Now {
            uptime_s: uptime_s(),
            mode,
            idle: idle(hub),
            level: level(hub),
        };
        let mut pacer = StationPacer { hub, shown: None };
        let event = c
            .svc
            .tick(
                &mut c.up,
                &now,
                &mut http,
                url,
                &ctl.device_id,
                &mut c.buf,
                &mut pacer,
            )
            .await;
        let failed = match event {
            Event::Failed(e) => Some(e),
            _ => None,
        };
        let answered = matches!(
            event,
            Event::Checked(_) | Event::Staged(_) | Event::Confirmed(_)
        );
        ctl.snapshot(c, failed, answered);
        drop(core);
        if !matches!(event, Event::Nothing) {
            u.events.set(u.events.get().wrapping_add(1));
        }
        match event {
            Event::Nothing | Event::Checked(_) => {}
            Event::Staged(v) => log::info!("update: firmware {v} is ready"),
            Event::Failed(e) => log::warn!("update: {e}"),
            Event::AskRestart(v) => {
                log::info!("update: asking the owner: restart to update to {v}?");
                u.restart_q.set(Some(v));
            }
            Event::Confirmed(v) => {
                ui.toast(ToastKind::Info, &format!("Updated to {v}")).await;
            }
            Event::RolledBack(f) => {
                log::warn!(
                    "update: firmware {} {}; still on {running}",
                    f.version,
                    f.reason.text()
                );
                u.notice.set(Some(f));
            }
            Event::Restart(why) => {
                let text = match why {
                    Restart::Update(v) => {
                        log::info!("update: restarting into {v}");
                        "Restarting to update"
                    }
                    Restart::RollBack => {
                        log::warn!("update: restarting into the previous firmware");
                        "Restarting"
                    }
                };
                publish(hub).await;
                ui.toast(ToastKind::Info, text).await;
                Timer::after(cfg.restart_notice).await;
                // the app task saves what is pending and restarts the station
                hub.shared.actions.send(Action::Reboot).await;
                loop {
                    core::future::pending::<()>().await;
                }
            }
        }
    }
}

/// The `fwupdate` command as a station without self-update registers it: for tools and tests
/// that build a shell of their own and want its `help` to be the station's.
pub fn command_stub<P: Platform>() -> Rc<dyn ExternalCommand> {
    Rc::new(FwCommand::<P>(None))
}

/// `fwupdate` in the bot's shell: everything that arrives through the computer channel is
/// the bot's ([`Origin::Bot`]).
pub(crate) struct FwCommand<P: Platform>(pub Option<Rc<Ctl<P>>>);

#[async_trait(?Send)]
impl<P: Platform> ExternalCommand for FwCommand<P> {
    fn name(&self) -> &str {
        COMMAND
    }

    fn help(&self) -> &str {
        COMMAND_HELP
    }

    async fn run(&self, a: ExtArgs<'_>) -> i32 {
        let args: Vec<&str> = a.argv.iter().skip(1).map(String::as_str).collect();
        match &self.0 {
            Some(ctl) => {
                ctl.command(&args, Origin::Bot, Some(a.vfs), a.cwd, a.stdout, a.stderr)
                    .await
            }
            None => {
                let _ = a
                    .stderr
                    .write_all(b"fwupdate: this station cannot update itself\n")
                    .await;
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fwupdate::{Failed, Progress};

    #[test]
    fn what_about_shows() {
        let mut view = View {
            board: "core2-v13",
            version: "1.4.0",
            progress: Progress {
                running: Version::new(1, 4, 0),
                slot: Slot::OTA0,
                trial: None,
                phase: Phase::Idle,
                target: None,
                written: 0,
                total: 0,
                failed: None,
            },
            last_check: LastCheck::Never,
            offer: None,
            checking: false,
            active: false,
            error: None,
        };
        let state = |v: &View| model_of(v, Mode::Ask, Channel::Stable, "M5Stack Core2 v1.3").state;
        let model = model_of(&view, Mode::Ask, Channel::Stable, "M5Stack Core2 v1.3");
        assert!(!model.candidates);
        assert!(model_of(&view, Mode::Ask, Channel::Candidates, "").candidates);
        assert_eq!(
            (
                model.version.as_str(),
                model.board.as_str(),
                model.slot.as_str()
            ),
            ("1.4.0", "M5Stack Core2 v1.3", "ota_0")
        );
        assert_eq!(
            (model.mode, model.state, model.reinstall),
            (uimodel::UpdateMode::Ask, UpdateState::Idle, false)
        );
        view.checking = true;
        assert_eq!(state(&view), UpdateState::Checking);
        view.checking = false;
        view.last_check = LastCheck::UpToDate;
        view.offer = Some((Version::new(1, 4, 0), Relation::Same));
        assert_eq!(state(&view), UpdateState::UpToDate);
        assert!(model_of(&view, Mode::Ask, Channel::Stable, "").reinstall);
        // (the button names the running version: an older release on offer is not it)
        view.offer = Some((Version::new(1, 3, 0), Relation::Older));
        assert!(!model_of(&view, Mode::Ask, Channel::Stable, "").reinstall);
        view.progress.phase = Phase::Downloading;
        view.progress.target = Some(Version::new(1, 5, 0));
        (view.progress.written, view.progress.total) = (430, 1000);
        // a download that waits to be resumed is not "downloading"
        assert_eq!(state(&view), UpdateState::UpToDate);
        view.active = true;
        assert_eq!(
            state(&view),
            UpdateState::Downloading {
                version: "1.5.0".into(),
                percent: 43
            }
        );
        view.progress.phase = Phase::Staged;
        assert_eq!(
            state(&view),
            UpdateState::Ready {
                version: "1.5.0".into()
            }
        );
        view.progress.phase = Phase::Idle;
        view.last_check = LastCheck::Failed;
        view.error = Some(UpdateError::HttpStatus(404));
        assert_eq!(
            state(&view),
            UpdateState::Failed("Update check failed: update server answered 404".into())
        );
        view.error = None;
        view.progress.failed = Some(Failed {
            version: Version::new(1, 5, 0),
            sha8: [0; 8],
            reason: fwupdate::RejectReason::TriesExhausted,
            count: 1,
        });
        assert_eq!(
            state(&view),
            UpdateState::Failed("Last update failed: 1.5.0 did not start properly".into())
        );
        view.progress.trial = Some(fwupdate::TrialInfo {
            attempt: 1,
            of: 3,
            expect: 2,
        });
        assert_eq!(state(&view), UpdateState::Verifying);
    }
}
