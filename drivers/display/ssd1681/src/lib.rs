//! A 1.54" 200×200 black/white e-paper panel with an **SSD1681** controller, on
//! `embedded-hal` 1.0 / `embedded-hal-async` 1.0 (SPI device, D/C, reset and BUSY pins, delay).
//!
//! | Module | What |
//! | --- | --- |
//! | [`epd`] | the controller: commands, waveform tables, init / refresh / sleep |
//! | [`convert`] | RGB565 frame → 1-bit rows (threshold or ordered dither), rotation, windows |
//! | [`policy`] | when to refresh partially, when fully, pacing, housekeeping |
//! | [`panel`] | the three above as one object: `flush(frame, dirty, now)` |
//!
//! The host tests (`tests/`) check the command sequences against a model of the controller and
//! against the vendor's code. Facts from the panel's datasheet and the vendor's driver carry
//! their source where they are defined.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod convert;
pub mod epd;
pub mod panel;
pub mod policy;

pub use convert::{BeBytes, LeBytes, Mono, Rgb565Frame, Rotation, Window, Words, HEIGHT, WIDTH};
pub use panel::{FlushReport, OldRam, Panel, PanelConfig, PanelError, PartialPower};
pub use policy::{Decision, IdleAction, PolicyConfig, RefreshKind, RefreshPolicy};
