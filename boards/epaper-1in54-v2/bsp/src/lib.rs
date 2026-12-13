//! Board support for the **Waveshare ESP32-S3-ePaper-1.54** (plain variant without touch,
//! hardware revision V2: ESP32-S3-PICO-1-N8R8, 8 MB flash, 8 MB octal PSRAM).
//!
//! Chip-independent: everything is generic over `embedded-hal` 1.0 / `embedded-hal-async` 1.0
//! (SPI device, I2C, output and input pins, delay). No `esp-hal`, no allocator, no globals.
//! `firmware/src/board/` instantiates the drivers with real peripherals.
//!
//! | Module | What |
//! | --- | --- |
//! | [`pins`] | the pin map with a source for every number |
//! | [`epd`] | SSD1681 e-paper controller: commands, waveform tables, init / refresh / sleep |
//! | [`convert`] | RGB565 frame → 1-bit rows (threshold or ordered dither), rotation, windows |
//! | [`policy`] | when to refresh partially, when fully, pacing, housekeeping |
//! | [`panel`] | the three above as one object: `flush(frame, dirty, now)` |
//! | [`es8311`] | audio codec: 16 / 24 kHz mono, gains, volume, mute, power-down |
//! | [`buttons`] | BOOT and PWR: debounce, short / long, power-off hold |
//! | [`power`] | battery latch and the panel / audio / amplifier switches |
//! | [`battery`] | divider arithmetic, state-of-charge estimate, smoothing |
//! | [`pcf85063`] | real-time clock |
//! | [`shtc3`] | temperature / humidity sensor |
//! | [`blocking`] | bus adapters: SPI bus + CS as a device, blocking buses for the async drivers (crash screen), `block_on` |
//!
//! The firmware's Waveshare board (`firmware/src/board/epaper_1in54_v2/`) runs on these
//! drivers; the host tests (`tests/`) cover their arithmetic and command sequences. Facts read
//! from the vendor's schematic and code carry their source where they are defined.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(feature = "std")]
extern crate std;

pub mod battery;
pub mod blocking;
pub mod buttons;
pub mod convert;
pub mod epd;
pub mod es8311;
pub mod panel;
pub mod pcf85063;
pub mod pins;
pub mod policy;
pub mod power;
pub mod shtc3;

pub use convert::{BeBytes, LeBytes, Mono, Rgb565Frame, Rotation, Window, Words, HEIGHT, WIDTH};
pub use panel::{FlushReport, OldRam, Panel, PanelConfig, PanelError, PartialPower};
pub use policy::{Decision, IdleAction, PolicyConfig, RefreshKind, RefreshPolicy};
