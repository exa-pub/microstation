//! The bench tooling (feature `bringup`; never in an image that ships): the bench console's
//! commands, the measurements and experiments behind them, and the tasks they need.
//!
//! The top of the firmware: it may use everything (`board`, `platform`, `mem`, `stack` and the
//! instruments of [`crate::probe`]); nothing but `main` uses it. `main` starts its tasks and
//! hands its commands to the console ([`exec`]).
//!
//! * [`bringup`]: the hardware bring-up commands (input, screen, audio, I2C, PSRAM, flash, WiFi
//!   credentials, …) and the trace's commands;
//! * [`net`], [`callsim`], [`netstat`]: the network's commands, a call without the service, the
//!   `NET` lines;
//! * [`cryptobench`]: the record ciphers of TLS and the copies around them.
pub mod bringup;
pub mod callsim;
pub mod cryptobench;
pub mod net;
pub mod netstat;

pub use bringup::{Ctx, core1_task, init, lag0_task, lag1_task, warns};

use crate::net::tls::EspNet;

/// Runs a console line if it is a bench command.
pub async fn exec(line: &str, net: &EspNet) -> bool {
    bringup::exec(line).await || net::exec(line, net).await
}
