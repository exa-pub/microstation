//! The words around the updater: the Settings choice, the `fwupdate` shell command's
//! arguments and help, and the text of `/proc/fwupdate`.

use core::fmt;

use crate::state::Phase;
use crate::updater::Progress;
use crate::{Channel, Version};

/// The Settings choice "Firmware updates".
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    /// Check periodically, download, install, restart when idle.
    #[default]
    Automatic,
    /// Check periodically and download; ask before restarting into the new firmware.
    Ask,
    /// No periodic check. "Check now" and `fwupdate` still work.
    Off,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Automatic, Mode::Ask, Mode::Off];

    /// For the settings record. Unknown numbers read as the default.
    pub const fn from_u8(n: u8) -> Mode {
        match n {
            1 => Mode::Ask,
            2 => Mode::Off,
            _ => Mode::Automatic,
        }
    }

    pub const fn to_u8(self) -> u8 {
        match self {
            Mode::Automatic => 0,
            Mode::Ask => 1,
            Mode::Off => 2,
        }
    }

    /// The label in Settings.
    pub const fn label(self) -> &'static str {
        match self {
            Mode::Automatic => "Automatic",
            Mode::Ask => "Ask",
            Mode::Off => "Off",
        }
    }

    /// The periodic check runs.
    pub const fn checks(self) -> bool {
        !matches!(self, Mode::Off)
    }
}

/// `fwupdate` as the shell sees it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command<'a> {
    /// `fwupdate` / `fwupdate status`: print [`StatusText`].
    Status,
    /// `fwupdate check`: ask the update source now; download what it offers.
    Check,
    /// `fwupdate apply`: restart into the staged firmware (when the station is idle).
    Apply,
    /// `fwupdate cancel`: drop a download or a staged firmware.
    Cancel,
    /// `fwupdate FILE`: install the package in `FILE`.
    Install(&'a str),
    /// `fwupdate --help`.
    Help,
}

/// The help text of the builtin.
pub const USAGE: &str = "\
usage: fwupdate [status]     show firmware version and update state
       fwupdate check        ask the update source now and download a newer firmware
       fwupdate apply        restart into the downloaded firmware (when the station is idle)
       fwupdate cancel       drop a download or a downloaded firmware
       fwupdate FILE         install the firmware package FILE (*.gbfw) for this board;
                             any version; the owner may be asked on the device
The station verifies a package (board, checksum, SHA-256) before it switches, keeps the
previous firmware in the other slot and returns to it by itself if the new one does not
come up. State is also in /proc/fwupdate.
";

/// Parse the arguments after `fwupdate`. `Err`: a one-line message for stderr (exit status 2).
pub fn parse_command<'a>(args: &[&'a str]) -> Result<Command<'a>, &'static str> {
    match args {
        [] | ["status"] => Ok(Command::Status),
        ["check"] => Ok(Command::Check),
        ["apply"] => Ok(Command::Apply),
        ["cancel"] => Ok(Command::Cancel),
        ["-h" | "--help" | "help"] => Ok(Command::Help),
        [flag] if flag.starts_with('-') => Err("fwupdate: unknown option (see fwupdate --help)"),
        [file] => Ok(Command::Install(file)),
        _ => Err("fwupdate: too many arguments (see fwupdate --help)"),
    }
}

/// What the last contact with the update source gave.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum LastCheck {
    /// Not asked since boot.
    #[default]
    Never,
    /// The running firmware is the newest for this station.
    UpToDate,
    /// This version is offered.
    Available(Version),
    /// The check failed (no network, server error, bad manifest).
    Failed,
}

/// Everything `/proc/fwupdate` and `fwupdate status` print: `key: value` lines, stable for
/// the bot to read.
///
/// ```text
/// version: 1.4.0
/// board: core2-v13
/// slot: ota_0
/// mode: automatic
/// channel: stable
/// state: downloading 1.5.0 (43%)
/// last_check: update 1.5.0 available
/// last_failed: 1.4.9 did not start properly
/// ```
#[derive(Clone, Copy, Debug)]
pub struct StatusText<'a> {
    pub board: &'a str,
    pub progress: Progress,
    pub mode: Mode,
    pub channel: Channel,
    pub last_check: LastCheck,
}

/// Percentage of `done` in `total`, 0..=100.
pub fn percent(done: u32, total: u32) -> u8 {
    if total == 0 {
        0
    } else {
        (done as u64 * 100 / total as u64).min(100) as u8
    }
}

impl fmt::Display for StatusText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = &self.progress;
        writeln!(f, "version: {}", p.running)?;
        writeln!(f, "board: {}", self.board)?;
        writeln!(f, "slot: {}", p.slot.label())?;
        writeln!(
            f,
            "mode: {}",
            match self.mode {
                Mode::Automatic => "automatic",
                Mode::Ask => "ask",
                Mode::Off => "off",
            }
        )?;
        writeln!(f, "channel: {}", self.channel.label())?;
        f.write_str("state: ")?;
        let target = p.target.unwrap_or(Version::NONE);
        match (p.trial, p.phase) {
            (Some(t), _) => writeln!(
                f,
                "verifying the new firmware (boot {} of {})",
                t.attempt, t.of
            )?,
            (None, Phase::Idle) => writeln!(f, "idle")?,
            (None, Phase::Downloading) => {
                writeln!(f, "downloading {target} ({}%)", percent(p.written, p.total))?
            }
            (None, Phase::Staged) => writeln!(f, "ready to install {target} (restart needed)")?,
            (None, Phase::Activated) => writeln!(f, "restarting into {target}")?,
        }
        match self.last_check {
            LastCheck::Never => writeln!(f, "last_check: none yet")?,
            LastCheck::UpToDate => writeln!(f, "last_check: up to date")?,
            LastCheck::Available(v) => writeln!(f, "last_check: update {v} available")?,
            LastCheck::Failed => writeln!(f, "last_check: failed")?,
        }
        if let Some(failed) = p.failed {
            writeln!(
                f,
                "last_failed: {} {}",
                failed.version,
                failed.reason.text()
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::otadata::RejectReason;
    use crate::partition::Slot;
    use crate::state::Failed;
    use crate::updater::TrialInfo;
    use std::string::ToString;

    #[test]
    fn commands() {
        assert_eq!(parse_command(&[]), Ok(Command::Status));
        assert_eq!(parse_command(&["status"]), Ok(Command::Status));
        assert_eq!(parse_command(&["check"]), Ok(Command::Check));
        assert_eq!(parse_command(&["apply"]), Ok(Command::Apply));
        assert_eq!(parse_command(&["cancel"]), Ok(Command::Cancel));
        assert_eq!(parse_command(&["--help"]), Ok(Command::Help));
        assert_eq!(
            parse_command(&["/home/fw/core2-v13-1.5.0.gbfw"]),
            Ok(Command::Install("/home/fw/core2-v13-1.5.0.gbfw"))
        );
        assert!(parse_command(&["--force"]).is_err());
        assert!(parse_command(&["a.gbfw", "b.gbfw"]).is_err());
        for word in ["status", "check", "apply", "cancel", "FILE"] {
            assert!(USAGE.contains(word));
        }
    }

    #[test]
    fn mode_round_trip() {
        for m in Mode::ALL {
            assert_eq!(Mode::from_u8(m.to_u8()), m);
        }
        assert_eq!(Mode::from_u8(0xFF), Mode::Automatic);
        assert_eq!(Mode::default().label(), "Automatic");
        assert!(Mode::Ask.checks() && !Mode::Off.checks());
    }

    #[test]
    fn status_text() {
        let mut s = StatusText {
            board: "core2-v13",
            progress: Progress {
                running: Version::new(1, 4, 0),
                slot: Slot::OTA0,
                trial: None,
                phase: Phase::Downloading,
                target: Some(Version::new(1, 5, 0)),
                written: 430,
                total: 1000,
                failed: Some(Failed {
                    version: Version::new(1, 4, 9),
                    sha8: [0; 8],
                    reason: RejectReason::TriesExhausted,
                    count: 1,
                }),
            },
            mode: Mode::Automatic,
            channel: Channel::Stable,
            last_check: LastCheck::Available(Version::new(1, 5, 0)),
        };
        assert_eq!(
            s.to_string(),
            "version: 1.4.0\nboard: core2-v13\nslot: ota_0\nmode: automatic\nchannel: stable\n\
             state: downloading 1.5.0 (43%)\nlast_check: update 1.5.0 available\n\
             last_failed: 1.4.9 did not start properly\n"
        );
        s.progress.phase = Phase::Staged;
        assert!(s.to_string().contains("state: ready to install 1.5.0"));
        s.progress.trial = Some(TrialInfo {
            attempt: 1,
            of: 3,
            expect: 2,
        });
        s.progress.failed = None;
        s.mode = Mode::Off;
        s.channel = Channel::Candidates;
        s.progress.running = Version::rc(1, 5, 0, 2);
        s.last_check = LastCheck::Never;
        let text = s.to_string();
        assert!(text.contains("state: verifying the new firmware (boot 1 of 3)"));
        assert!(text.contains("mode: off") && !text.contains("last_failed"));
        assert!(text.contains("version: 1.5.0-rc.2\n") && text.contains("channel: candidates\n"));
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(4_000_000, 4_000_000), 100);
        assert_eq!(percent(u32::MAX, u32::MAX), 100);
    }
}
