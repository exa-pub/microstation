//! The updater's corner of the hub ([`UpdHub`]): what every side reaches without the updater
//! itself (`crate::update`).

use alloc::string::String;
use core::cell::{Cell, RefCell};
use core::fmt::Write as _;

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant};
use fwupdate::{
    Channel, Failed, LastCheck, Mode, Origin, Phase, Progress, Relation, State, StatusText,
    UpdateError, Version,
};
use uimodel::{Action, Model, UpdateModel};

use crate::{Shared, UiMsg};

/// A snapshot of the updater for whoever cannot wait for it: `/proc/fwupdate`, `fwupdate
/// status`, the About page.
#[derive(Clone, Copy)]
pub(crate) struct View {
    pub board: &'static str,
    /// The running firmware's version as built (`0.3.1`, `0.3.1-g1a2b3c4`).
    pub version: &'static str,
    pub progress: Progress,
    pub last_check: LastCheck,
    /// What the last "Check now" found on offer.
    pub offer: Option<(Version, Relation)>,
    /// A check asked for by hand has not been answered yet.
    pub checking: bool,
    /// Flash is being written right now.
    pub active: bool,
    /// Why the last check or download failed.
    pub error: Option<UpdateError>,
}

/// The question the UI shows for the updater.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Shown {
    None,
    Restart(Version),
    Notice,
    Install,
}

/// The updater's corner of the hub.
pub(crate) struct UpdHub {
    /// `None`: this station cannot update itself.
    pub view: Cell<Option<View>>,
    /// The Settings choice.
    pub mode: Cell<Mode>,
    /// "Release candidates": which manifest the next check reads.
    pub channel: Cell<Channel>,
    /// "Look again": a setting changed, the user asked for something.
    pub poke: Signal<NoopRawMutex, ()>,
    /// Finished ticks that did something (a check answered, a download ended, …).
    pub events: Cell<u32>,
    pub check_now: Cell<bool>,
    pub reinstall: Cell<bool>,
    pub restart: Cell<Option<bool>>,
    /// The owner said "restart" (or "install") on the device: do not wait for quiet input.
    pub owner_go: Cell<bool>,
    /// The answer to "Install firmware … from the bot?".
    pub install_answer: Signal<NoopRawMutex, bool>,
    /// Requests of the bot in flight, when the first of them began and when the last ended.
    pub bot_busy: Cell<u16>,
    pub bot_since: Cell<Instant>,
    pub bot_last: Cell<Option<Instant>>,
    /// An authenticated exchange with the backend succeeded since boot.
    pub backend_seen: Cell<bool>,
    /// A foreground app is on screen.
    pub fg_app: Cell<bool>,
    pub shown: Cell<Shown>,
    pub notice: Cell<Option<Failed>>,
    pub restart_q: Cell<Option<Version>>,
    /// The restart question stays away until then (the wake word's card is up).
    pub hold_until: Cell<Instant>,
    /// A withdrawal that did not fit into the UI queue.
    pub stale: Cell<bool>,
    /// A file installation was dropped half way: forget its target.
    pub abort: Cell<bool>,
    pub sent: RefCell<Option<UpdateModel>>,
}

impl UpdHub {
    pub fn new() -> Self {
        Self {
            view: Cell::new(None),
            mode: Cell::new(Mode::Automatic),
            channel: Cell::new(Channel::Stable),
            poke: Signal::new(),
            events: Cell::new(0),
            check_now: Cell::new(false),
            reinstall: Cell::new(false),
            restart: Cell::new(None),
            owner_go: Cell::new(false),
            install_answer: Signal::new(),
            bot_busy: Cell::new(0),
            bot_since: Cell::new(Instant::from_ticks(0)),
            bot_last: Cell::new(None),
            backend_seen: Cell::new(false),
            fg_app: Cell::new(false),
            shown: Cell::new(Shown::None),
            notice: Cell::new(None),
            restart_q: Cell::new(None),
            hold_until: Cell::new(Instant::from_ticks(0)),
            stale: Cell::new(false),
            abort: Cell::new(false),
            sent: RefCell::new(None),
        }
    }

    /// The user's actions that belong to the updater; true if `action` was one.
    pub fn on_action(&self, action: &Action) -> bool {
        match action {
            Action::UpdateCheckNow => self.check_now.set(true),
            Action::UpdateReinstall => self.reinstall.set(true),
            Action::UpdateRestart(yes) => {
                self.restart_q.set(None);
                if matches!(self.shown.get(), Shown::Restart(_)) {
                    self.shown.set(Shown::None);
                }
                self.restart.set(Some(*yes));
                if *yes {
                    self.owner_go.set(true);
                }
            }
            Action::InstallAnswer(yes) => {
                if *yes {
                    self.owner_go.set(true);
                }
                self.install_answer.signal(*yes);
            }
            Action::UpdateNoticeSeen => {
                self.notice.set(None);
                if self.shown.get() == Shown::Notice {
                    self.shown.set(Shown::None);
                }
            }
            Action::SetUpdateMode(m) => self.mode.set(match m {
                uimodel::UpdateMode::Automatic => Mode::Automatic,
                uimodel::UpdateMode::Ask => Mode::Ask,
                uimodel::UpdateMode::Off => Mode::Off,
            }),
            Action::SetUpdateCandidates(on) => self.channel.set(Channel::from_candidates(*on)),
            _ => return false,
        }
        self.poke.signal(());
        true
    }

    /// A request of the bot began (`true`) or ended.
    pub fn bot_request(&self, started: bool) {
        let n = self.bot_busy.get();
        if started {
            if n == 0 {
                self.bot_since.set(Instant::now());
            }
            self.bot_busy.set(n.saturating_add(1));
        } else {
            self.bot_busy.set(n.saturating_sub(1));
        }
        self.bot_last.set(Some(Instant::now()));
    }

    /// The network is in use for a bot (a request of its is in flight) or for an update (a
    /// check that was asked for or a download is running).
    pub fn net_busy(&self) -> bool {
        self.bot_busy.get() > 0 || self.view.get().is_some_and(|v| v.checking || v.active)
    }

    /// The computer channel is gone, and its requests with it.
    pub fn bot_reset(&self) {
        self.bot_busy.set(0);
    }

    /// An authenticated exchange with the backend succeeded.
    pub fn backend_ok(&self) {
        self.backend_seen.set(true);
    }

    /// A foreground app came on screen or left it.
    pub fn set_fg_app(&self, on: bool) {
        self.fg_app.set(on);
    }

    /// The microphone goes to dictation, a call or the wake word's card: "Restart to
    /// update?" must not be in the way (the UI refuses the wake overlay under it). It is asked
    /// again when the audio devices are free.
    pub fn withdraw_for_voice(&self, shared: &Shared) {
        self.hold_until
            .set(Instant::now() + Duration::from_secs(20));
        if matches!(self.shown.get(), Shown::Restart(_)) {
            self.shown.set(Shown::None);
            // (not through `UiPort`: callers cannot wait)
            if !shared.try_send_ui(UiMsg::Model(Model::UpdateAsk(None))) {
                self.stale.set(true);
                self.poke.signal(());
            }
        }
    }

    /// The record the updater just stored: phase and target of a transfer in progress.
    pub fn note_state(&self, s: &State) {
        if let Some(mut v) = self.view.get() {
            v.progress.phase = s.phase;
            v.progress.target = s.target.map(|t| t.version);
            v.progress.written = s.written;
            v.progress.total = s.target.map_or(0, |t| t.image_len);
            v.progress.failed = s.failed;
            if let (Phase::Downloading, Some(t)) = (s.phase, s.target) {
                if t.origin != Origin::Bot && v.checking {
                    v.last_check = LastCheck::Available(t.version);
                }
            }
            self.view.set(Some(v));
        }
    }

    /// The text of `/proc/fwupdate` and `fwupdate status`.
    pub fn status_text(&self, out: &mut String) {
        match self.view.get() {
            Some(v) => {
                let _ = write!(
                    out,
                    "{}",
                    StatusText {
                        board: v.board,
                        progress: v.progress,
                        mode: self.mode.get(),
                        channel: self.channel.get(),
                        last_check: v.last_check,
                    }
                );
            }
            None => out.push_str("state: not available (this station cannot update itself)\n"),
        }
    }

    /// ` slot ota_0` for `/proc/version`; empty without the feature.
    pub fn slot_label(&self) -> Option<&'static str> {
        self.view.get().map(|v| v.progress.slot.label())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use uimodel::UpdateQuestion;

    use super::*;

    fn asks(shared: &Shared) -> Vec<Option<UpdateQuestion>> {
        let mut out = Vec::new();
        while let Ok(msg) = shared.to_ui.try_receive() {
            if let UiMsg::Model(Model::UpdateAsk(q)) = msg.receive() {
                out.push(q);
            }
        }
        out
    }

    #[test]
    fn the_restart_question_gives_way_to_voice() {
        let shared: &'static Shared = Box::leak(Box::new(Shared::new()));
        let u = UpdHub::new();
        // nothing on screen: nothing to withdraw, but the question is held back for a while
        u.withdraw_for_voice(shared);
        assert!(asks(shared).is_empty());
        assert!(u.hold_until.get() > Instant::now());
        // "Restart to update to 1.5.0?" is up when the microphone goes to a call
        let v = Version::new(1, 5, 0);
        u.restart_q.set(Some(v));
        u.shown.set(Shown::Restart(v));
        u.withdraw_for_voice(shared);
        assert_eq!(asks(shared), [None]);
        assert_eq!(u.shown.get(), Shown::None);
        // ... and stays to be asked again: the answer has not been given
        assert_eq!(u.restart_q.get(), Some(v));
        assert!(!u.stale.get());
        // other questions are not the wake word's business
        u.shown.set(Shown::Install);
        u.withdraw_for_voice(shared);
        assert!(asks(shared).is_empty());
        assert_eq!(u.shown.get(), Shown::Install);
    }

    #[test]
    fn the_users_answers_reach_the_service() {
        let u = UpdHub::new();
        assert!(!u.on_action(&Action::Reboot));
        assert!(u.on_action(&Action::UpdateCheckNow) && u.check_now.get());
        assert!(u.poke.signaled());
        let v = Version::new(1, 5, 0);
        u.restart_q.set(Some(v));
        u.shown.set(Shown::Restart(v));
        assert!(u.on_action(&Action::UpdateRestart(false)));
        assert_eq!(
            (u.restart.get(), u.shown.get(), u.owner_go.get()),
            (Some(false), Shown::None, false)
        );
        assert!(u.on_action(&Action::UpdateRestart(true)));
        assert_eq!((u.restart.get(), u.owner_go.get()), (Some(true), true));
        assert!(u.on_action(&Action::SetUpdateMode(uimodel::UpdateMode::Off)));
        assert_eq!(u.mode.get(), Mode::Off);
        assert_eq!(u.channel.get(), Channel::Stable);
        assert!(u.on_action(&Action::SetUpdateCandidates(true)));
        assert_eq!(u.channel.get(), Channel::Candidates);
        // requests of the bot: in flight until the last one has ended
        u.bot_request(true);
        u.bot_request(true);
        u.bot_request(false);
        assert_eq!(u.bot_busy.get(), 1);
        u.bot_request(false);
        u.bot_request(false);
        assert_eq!(u.bot_busy.get(), 0);
        assert!(u.bot_last.get().is_some());
    }
}
