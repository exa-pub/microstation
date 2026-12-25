//! Over-the-air firmware self-update for MicroStation.
//!
//! The portable part: package format, update manifest, the A/B slot state machine on the
//! ESP-IDF second-stage bootloader's `otadata` (with a rollback the firmware does itself,
//! because the stock bootloader has none), resumable streaming installation with bounded RAM,
//! the health rule, the check schedule and the words for shell and UI. No `alloc`, no
//! esp-hal: generic over `embedded-storage` NOR flash, an `embedded-io-async` byte stream,
//! an HTTP GET trait and a 96-byte state record. See `README.md` for the API tour and
//! the firmware side, and `docs/decisions/ota-rollback.md` for the design.
//!
//! Integrity only: a package carries a checksum and a SHA-256, **no signature** (owner
//! decision: open firmware). What that does and does not protect against is in the README.
#![no_std]
#![allow(async_fn_in_trait)]

#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod board;
pub mod channel;
pub mod crc;
pub mod health;
pub mod image;
pub mod install;
pub mod manifest;
pub mod otadata;
pub mod package;
pub mod partition;
pub mod schedule;
pub mod service;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod state;
pub mod status;
pub mod updater;
pub mod version;

pub use board::{BOARD_AT, BOARD_LEN, board_record, read_board};
pub use channel::{Channel, RC_RELEASE};
pub use health::{HealthConfig, HealthMonitor, Level, Verdict};
pub use install::{FlashOp, NoPacing, Pacer, PageBuf, Step};
pub use manifest::{ManifestError, Release, Url, rollout_bucket};
pub use otadata::{BootReport, RejectReason, Rollback, SlotError, boot_check};
pub use package::{BoardId, Header, HeaderError, Holds, Identity, Origin, Refusal, Relation};
pub use partition::{Layout, LayoutError, Region, Slot};
pub use schedule::{ScheduleConfig, Scheduler};
pub use service::{Event, Now, Restart, Service};
pub use state::{Failed, Phase, STATE_LEN, State, StateStore};
pub use status::{Command, LastCheck, Mode, StatusText, USAGE, parse_command};
pub use updater::{
    Approved, Config, ConfirmInstall, HttpClient, InstallRequest, Offer, Progress, Response,
    TrialInfo, UpdateError, Updater,
};
pub use version::{Rank, Version};

#[cfg(feature = "std")]
mod std_errors {
    impl std::error::Error for crate::UpdateError {}
    impl std::error::Error for crate::HeaderError {}
    impl std::error::Error for crate::ManifestError {}
    impl std::error::Error for crate::SlotError {}
    impl std::error::Error for crate::LayoutError {}
    impl std::error::Error for crate::image::ImageError {}
    impl std::error::Error for crate::Refusal {}
}
