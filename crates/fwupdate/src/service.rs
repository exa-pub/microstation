//! The update service: what the station does about updates as time passes. One call of
//! [`Service::tick`] every few seconds (and right after anything it should react to) drives
//! the whole life of an update; the station supplies the facts ([`Now`]) and acts on the
//! returned [`Event`] (restart, ask the owner, show a notice).
//!
//! ```text
//! on trial      health reached -> confirm          deadline passed -> reject, restart when idle
//! staged        Automatic: apply + restart when idle        Ask: AskRestart once, wait for
//!                                                           approve_restart()
//! otherwise     check when due (and online, mode not Off) or when asked; download what is
//!               offered; back off after failures
//! ```
//!
//! Nothing here waits: a tick does at most one thing and returns. The long thing it can do
//! is a download, during which the [`Pacer`] is called between flash operations.

use embedded_storage::nor_flash::MultiwriteNorFlash;

use crate::health::{HealthConfig, HealthMonitor, Level, Verdict};
use crate::install::{Pacer, PageBuf};
use crate::otadata::RejectReason;
use crate::package::{Origin, Relation};
use crate::schedule::{ScheduleConfig, Scheduler};
use crate::state::{Failed, StateStore};
use crate::status::{LastCheck, Mode};
use crate::updater::{HttpClient, Offer, UpdateError, Updater};
use crate::{Phase, Version};

/// The facts a tick needs.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    /// Seconds since boot.
    pub uptime_s: u32,
    /// The Settings choice.
    pub mode: Mode,
    /// Nothing would be interrupted by a restart or disturbed by flash writes: no call, no
    /// dictation, no foreground app taking input, no bot request in flight, no file transfer,
    /// no recent touch.
    pub idle: bool,
    /// How far the station is up: `None` until the first screen is drawn and input is
    /// served; then the highest of [`Level::Ui`], [`Level::Wifi`] (joined, has an address),
    /// [`Level::Backend`] (an authenticated exchange succeeded since boot and the link is
    /// still up).
    pub level: Option<Level>,
}

/// Why the station should restart now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Restart {
    /// The staged firmware has been selected: restart into it.
    Update(Version),
    /// The firmware on trial has been given up: restart into the previous one.
    RollBack,
}

/// What a tick did or wants.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    Nothing,
    /// Restart the station now (it is idle).
    Restart(Restart),
    /// Ask the owner "Restart to update to …?"; on yes call [`Service::approve_restart`].
    /// Reported once per staged version.
    AskRestart(Version),
    /// The firmware that was on trial is now the established one.
    Confirmed(Version),
    /// An update was undone in an earlier boot (reported once, at the first tick): tell the
    /// owner.
    RolledBack(Failed),
    /// A check finished: [`Service::last_check`] and [`Service::offer`] are up to date.
    Checked(LastCheck),
    /// A download finished: the firmware is staged.
    Staged(Version),
    /// A check, download or switch failed; the service carries on (and backs off).
    Failed(UpdateError),
}

/// The update service's own state (a few dozen bytes).
#[derive(Debug)]
pub struct Service {
    sched: Scheduler,
    health_cfg: HealthConfig,
    health: Option<HealthMonitor>,
    last_check: LastCheck,
    offer: Option<Offer>,
    check_now: bool,
    fetch_offer: bool,
    restart_ok: bool,
    asked: Option<Version>,
    rejected: bool,
    told_rollback: bool,
}

impl Service {
    /// `seed`: differs between stations (hardware random number). `now_s`: uptime.
    pub fn new(schedule: ScheduleConfig, health: HealthConfig, seed: u32, now_s: u32) -> Self {
        Service {
            sched: Scheduler::new(schedule, seed, now_s),
            health_cfg: health,
            health: None,
            last_check: LastCheck::Never,
            offer: None,
            check_now: false,
            fetch_offer: false,
            restart_ok: false,
            asked: None,
            rejected: false,
            told_rollback: false,
        }
    }

    /// "Check now" (About page, `fwupdate check`): ask the update source at the next tick
    /// whatever the mode and the schedule. A newer release is downloaded at once; the same or
    /// an older one is only reported ([`Service::offer`]) and can be taken with
    /// [`Service::install_offer`].
    pub fn check_now(&mut self) {
        self.check_now = true;
    }

    /// The owner wants the release the last "Check now" found even though it is not newer
    /// (re-install, downgrade): download it at the next tick.
    pub fn install_offer(&mut self) {
        self.fetch_offer = self.offer.is_some();
    }

    /// The owner agreed to restart into the staged firmware ("Restart to update": yes;
    /// `fwupdate apply`). The restart happens at the next idle tick.
    pub fn approve_restart(&mut self) {
        self.restart_ok = true;
    }

    /// What the last check found.
    pub fn last_check(&self) -> LastCheck {
        self.last_check
    }

    /// The release the last check offered, with its relation to the running firmware.
    pub fn offer(&self) -> Option<&Offer> {
        self.offer.as_ref()
    }

    /// Uptime second of the next periodic check.
    pub fn next_check_s(&self) -> u32 {
        self.sched.next_s()
    }

    /// One step. `url`: the manifest. `device_id`: stable bytes of this station (MAC).
    #[allow(clippy::too_many_arguments)]
    pub async fn tick<F, S, H, P>(
        &mut self,
        up: &mut Updater<F, S>,
        now: &Now,
        http: &mut H,
        url: &str,
        device_id: &[u8],
        buf: &mut PageBuf,
        pacer: &mut P,
    ) -> Event
    where
        F: MultiwriteNorFlash,
        S: StateStore,
        H: HttpClient,
        P: Pacer,
    {
        if !self.told_rollback {
            self.told_rollback = true;
            if let Some(failed) = up.rolled_back() {
                return Event::RolledBack(failed);
            }
        }
        // ---- the running firmware is on trial: nothing else until that is settled
        if let Some(trial) = up.trial() {
            let health = self
                .health
                .get_or_insert_with(|| HealthMonitor::new(trial.expect, self.health_cfg));
            if let Some(level) = now.level {
                health.reached(Level::Ui);
                health.reached(level);
            }
            let verdict = if self.rejected {
                Verdict::Reject
            } else {
                health.poll(now.uptime_s)
            };
            return match verdict {
                Verdict::Wait => Event::Nothing,
                Verdict::Confirm => match up.confirm().await {
                    Ok(()) => Event::Confirmed(up.config().me.running),
                    Err(e) => Event::Failed(e),
                },
                Verdict::Reject => {
                    if !self.rejected {
                        match up.reject(RejectReason::Unhealthy).await {
                            Ok(_) => self.rejected = true,
                            Err(e) => return Event::Failed(e),
                        }
                    }
                    if now.idle {
                        Event::Restart(Restart::RollBack)
                    } else {
                        Event::Nothing
                    }
                }
            };
        }
        // ---- a firmware is staged: switch when allowed and idle
        if let Some(version) = up.staged() {
            let allowed = self.restart_ok || now.mode == Mode::Automatic;
            if !allowed {
                if self.asked != Some(version) {
                    self.asked = Some(version);
                    return Event::AskRestart(version);
                }
            } else if now.idle {
                let expect = now.level.unwrap_or(Level::Ui);
                return match up.apply(expect, buf, pacer).await {
                    Ok(v) => Event::Restart(Restart::Update(v)),
                    Err(e) => Event::Failed(e),
                };
            }
            if !self.check_now {
                return Event::Nothing;
            }
        }
        if up.state().phase == Phase::Activated {
            // selected, the restart is the station's next move
            return if now.idle {
                Event::Restart(Restart::Update(
                    up.state().target.map_or(Version::NONE, |t| t.version),
                ))
            } else {
                Event::Nothing
            };
        }
        // ---- ask the update source
        let online = now.level.is_some_and(|l| l >= Level::Wifi);
        if !online {
            if self.check_now || self.fetch_offer {
                // asked by hand while offline: say so instead of waiting silently
                self.check_now = false;
                self.fetch_offer = false;
                self.last_check = LastCheck::Failed;
                return Event::Failed(UpdateError::Transfer);
            }
            return Event::Nothing;
        }
        if self.fetch_offer {
            self.fetch_offer = false;
            if let Some(offer) = self.offer {
                return self
                    .fetch(up, http, &offer, Origin::Owner, buf, pacer, now)
                    .await;
            }
        }
        let by_hand = self.check_now;
        if !(by_hand || now.mode.checks() && self.sched.due(now.uptime_s)) {
            return Event::Nothing;
        }
        self.check_now = false;
        let origin = if by_hand { Origin::Owner } else { Origin::Auto };
        match up.check(http, url, origin, device_id, buf).await {
            Err(e) => {
                self.last_check = LastCheck::Failed;
                self.sched.on_failure(now.uptime_s);
                Event::Failed(e)
            }
            Ok(None) => {
                self.offer = None;
                self.last_check = LastCheck::UpToDate;
                self.sched.on_success(now.uptime_s);
                Event::Checked(self.last_check)
            }
            Ok(Some(offer)) => {
                self.offer = Some(offer);
                if offer.relation != Relation::Newer {
                    // only "Check now" gets here: nothing newer; a re-install is on offer
                    self.last_check = LastCheck::UpToDate;
                    self.sched.on_success(now.uptime_s);
                    return Event::Checked(self.last_check);
                }
                self.last_check = LastCheck::Available(offer.release.version);
                self.fetch(up, http, &offer, origin, buf, pacer, now).await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch<F, S, H, P>(
        &mut self,
        up: &mut Updater<F, S>,
        http: &mut H,
        offer: &Offer,
        origin: Origin,
        buf: &mut PageBuf,
        pacer: &mut P,
        now: &Now,
    ) -> Event
    where
        F: MultiwriteNorFlash,
        S: StateStore,
        H: HttpClient,
        P: Pacer,
    {
        match up.download(http, &offer.release, origin, buf, pacer).await {
            Ok(()) => {
                self.sched.on_success(now.uptime_s);
                // consent to restart is per staged firmware
                self.restart_ok = false;
                self.asked = None;
                Event::Staged(offer.release.version)
            }
            Err(e) => {
                self.sched.on_failure(now.uptime_s);
                Event::Failed(e)
            }
        }
    }
}
