//! Black/white e-paper panels with a Solomon Systech controller, on `embedded-hal` 1.0 /
//! `embedded-hal-async` 1.0 (SPI device, D/C, reset and BUSY pins, delay): the SSD16xx family
//! (SSD1681, SSD1677, the SSD1608 class) and the SSD2683, which speaks the UC81xx command set.
//!
//! | Module | What |
//! | --- | --- |
//! | [`epd`] | the SSD16xx controllers: commands, waveform tables, a [`epd::Spec`] per part, init / refresh / sleep |
//! | [`convert`] | RGB565 frame → 1-bit rows (threshold or ordered dither), rotation, windows |
//! | [`policy`] | when to refresh partially, when fully, pacing, housekeeping |
//! | [`panel`] | the three above as one object: `flush(frame, dirty, now)` |
//! | [`ssd2683`] | the SSD2683: its controller and its panel object, on `convert` and `policy` |
//!
//! The host tests (`tests/`) check the command sequences against a model of the controller and
//! against the vendors' code. Facts from datasheets and vendor drivers carry their source where
//! they are defined.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod convert;
pub mod epd;
pub mod panel;
pub mod policy;
pub mod ssd2683;

pub use convert::{BeWords, Glass, LeBytes, Mono, Rgb565Frame, Rotation, Window, Words};
pub use epd::{Spec, SSD1681_200X200};
pub use panel::{FlushReport, OldRam, Panel, PanelConfig, PanelError, PartialPower};
pub use policy::{Decision, IdleAction, PolicyConfig, RefreshKind, RefreshPolicy};
