#![cfg_attr(not(test), no_std)]
#![doc = include_str!("../README.md")]

extern crate alloc;

mod apps;
mod bus;
pub mod audio;
pub mod cloud;
pub mod config;
pub mod crosscore;
pub mod dim;
mod files;
mod hub;
pub mod platform;
mod run;
pub mod settings;
pub mod side;
pub mod skill_text;
pub mod strip;
pub mod time;
pub mod ui_port;
pub mod ui_task;
pub mod update;
mod voice;
mod url;
pub mod wake;
pub mod wifi;

// (the unit tests run on the simulator's clock)
#[cfg(test)]
use stationsim as _;

pub use run::{app_task, AppParts};
pub use bus::{
    AudioCmd, AudioState, Cs, Handover, PcmBlock, Phase, Shared, SonicEvent, UiMsg, SONIC_RATE,
};
#[cfg(feature = "trace")]
pub use bus::trace;
#[cfg(feature = "hooks")]
pub use bus::Hook;
pub use wifi::Exit;
pub use audio::audio_task;
/// What apps see of a board (`tests/apps.rs` checks it against the app service's presets).
#[doc(hidden)]
pub use apps::board as app_board;
pub use config::{CloudConfig, Config, IdleConfig, Tuning, UpdateConfig};
/// The last call's turn record (the console's `lastcall`).
pub use grokvoice::turnlog;
pub use ui_port::UiPort;
pub use ui_task::ui_task;
pub use update::UpdateParts;
