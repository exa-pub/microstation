//! `appsvc`: the service that makes apps real on MicroStation.
//!
//! * [`Service`] loads `.wasm` apps from the station's file tree with admission control, runs
//!   at most one foreground app and the home app, ties their lives to the UI's app surface,
//!   contains everything they can do wrong, and reports to the UI.
//! * The `apprt::Host` behind every app is implemented here over consumer-defined platform
//!   traits ([`platform`]): surface, audio, HTTP, system, settings, plus `vfs::Vfs`.
//! * [`AppService`] is the object-safe facade the station holds; its shell methods have the
//!   signatures of `shell::ShellEnv`.
//!
//! See the crate README for the lifecycle contract, the policies and how it is tested.
#![no_std]

extern crate alloc;
#[cfg(any(test, feature = "std"))]
extern crate std;

mod audio;
mod build;
mod canvas;
pub mod config;
mod fsmap;
mod host;
mod manager;
pub mod platform;
mod service;
mod shared;
mod text;

#[cfg(feature = "testkit")]
pub mod testkit;

/// The capability bits apps see (`sys::caps()`, `info()`), for whoever builds a [`Board`].
pub use apprt::Caps;
pub use build::summary as module_summary;
pub use config::{Budget, Config, Policy, DEFAULT_BUILD_URL, SDK_URL};
pub use manager::{AppEvent, ScreenApp, Service, SurfaceState, KEY_BUILD_URL, KEY_HOME};
pub use platform::{AppAreas, Board, Parts, Platform, Rect};
pub use service::AppService;
pub use shared::{MemUse, Slot};
