//! `apprt`: the sandboxed app runtime of MicroStation.
//!
//! Apps are small `.wasm` programs (written in Rust or C against the `m5app` SDK, built by
//! `tools/buildsrv`) that talk to the device only through the imports of the `m5_v1` module.
//! This crate loads them with enforced limits, runs them in fuel-limited slices on a cooperative
//! executor, and maps every import onto the embedder-implemented [`Host`] trait.
//!
//! ```ignore
//! let info = apprt::inspect(wasm)?;                       // cheap: manifest, memory request
//! let mut app = apprt::App::load(wasm, apprt::LoadOptions::default())?;
//! let reason = app.run(&mut host, &control).await;        // until exit / kill / trap
//! ```
//!
//! The imports an app sees: `sdk/API.md`. Why wasmi: `docs/decisions/wasm-runtime.md`.
#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

extern crate alloc;
#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod abi;
pub mod api;
mod control;
pub mod datetime;
#[cfg(feature = "eg")]
pub mod eg;
mod engine;
mod error;
mod host;
pub mod json;
mod limits;
#[cfg(feature = "test-host")]
pub mod testhost;
pub mod wasm;
pub mod wav;

/// Coordinates, sizes and radii coming from a guest are clamped to this magnitude before they
/// reach the [`Host`], so that host-side drawing arithmetic cannot overflow.
pub const COORD_MAX: i32 = 4096;

pub use abi::{Errno, Event, Font, Key, LogLevel, Method, OpenFlags, SeekFrom, Stat, API_VERSION};
pub use control::Control;
pub use engine::{check_limits, estimate_heap_bytes, App, AppStats, LoadOptions};
pub use error::{ExitReason, Fault, FaultKind, LoadError, Trap};
pub use host::{Battery, Blit, Caps, Host, HttpRequest, HttpResponse, Shape, WallClock};
pub use limits::{Limits, MAX_HANDLES};
pub use wasm::{inspect, Manifest, MemoryInfo, ModuleInfo};
