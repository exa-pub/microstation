//! What differs between the SSD16xx parts and their glasses: data, a [`Spec`]. The driver
//! ([`super::Ssd16xx`]) runs the same steps for every part and takes from the spec the glass,
//! how X addresses and rows are counted, the register set-up, the waveforms, the update
//! sequences and how the "old" picture of a partial update is kept.
//!
//! | Part | Glass, board | Source of the sequences |
//! | --- | --- | --- |
//! | SSD1681 | 200 × 200, Waveshare ESP32-S3-ePaper-1.54 | factory program `port_display.cpp` (see [`super::ssd16xx`]) |
//! | SSD1677 | 800 × 480, Waveshare ESP32-S3-ePaper-3.97 | xiaozhi 2aadcea `boards/waveshare/esp32-s3-epaper-3.97/custom_lcd_display.cc` L249-378 |
//! | SSD1608 class | 128 × 296, Maza AI (IC unverified) | xiaozhi 2aadcea `display/epd_display/epd_display.cc` L224-309, `epd_display_2_9.cc` |

use super::lut::{self, Lut};
use super::ssd16xx::Stage;
use crate::convert::Glass;

/// One command of a set-up table: the code, its parameters, then (if given) a wait for BUSY
/// low, reported as that stage when it times out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cmd<'a> {
    /// Command byte.
    pub cmd: u8,
    /// Parameters.
    pub data: &'a [u8],
    /// Wait for BUSY afterwards.
    pub wait: Option<Stage>,
}

/// Driver output control for `glass` with scan options `scan`.
const fn driver_output(glass: Glass, scan: u8) -> [u8; 3] {
    let [lo, hi] = (glass.height - 1).to_le_bytes();
    [lo, hi, scan]
}

pub(crate) const fn c(cmd: u8, data: &[u8]) -> Cmd<'_> {
    Cmd {
        cmd,
        data,
        wait: None,
    }
}

/// How the picture a partial update compares against is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldPicture {
    /// Two RAM planes, the old one written with 0x26, and the display option 0x37 with "RAM
    /// ping-pong" (SSD1681): either strategy of [`crate::panel::OldRam`].
    Selectable,
    /// The controller keeps the reference itself after an update (the SSD1608 class: no 0x26,
    /// no 0x37; Waveshare's 2.9" V1 code writes every frame twice for it): the ping-pong
    /// strategy, without the option byte.
    Kept,
    /// The old plane is written with 0x26 after each update (no ping-pong used).
    Written,
}

/// Values for display update control 2 (0x22) of the update sequences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seq {
    /// A full update, the booster switched off at its end.
    pub full: u8,
    /// A partial update, the booster switched off at its end.
    pub partial: u8,
    /// A partial update leaving the booster on.
    pub partial_stay_on: u8,
    /// Booster on (the end of the partial set-up).
    pub power_on: u8,
    /// Booster and oscillator off.
    pub power_off: u8,
}

/// One part behind one glass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec {
    /// The glass in RAM order.
    pub glass: Glass,
    /// X addresses (0x44, 0x4E) in pixels, two bytes each (SSD1677), instead of bytes of 8
    /// pixels.
    pub x_pixels: bool,
    /// The glass's first gate line is at the bottom: RAM row `height - 1 - y` holds panel row
    /// `y`, written with Y decrementing (data entry 0x01).
    pub flip_y: bool,
    /// Driver output control (0x01): the gate count less one (low byte first) and the scan
    /// options (GD, SM, TB).
    pub driver_output: [u8; 3],
    /// Data entry mode (0x11): X increment; Y increment, or decrement from the last row on a
    /// flipped glass (see D1 in [`super::ssd16xx`]).
    pub data_entry: u8,
    /// A software reset after the hardware one, in the full set-up.
    pub sw_reset: bool,
    /// Registers after driver output control, before the data entry mode.
    pub setup: &'static [Cmd<'static>],
    /// The full set-up's steps after the RAM window, before the address counter.
    pub after_window: &'static [Cmd<'static>],
    /// The full waveform (empty: the one in OTP, loaded by the update sequence).
    pub full_lut: &'static [Cmd<'static>],
    /// The partial waveform.
    pub partial_lut: &'static [Cmd<'static>],
    /// The partial set-up repeats driver output control, [`Self::setup`] and the data entry
    /// mode (a hardware reset puts them back to the power-on values).
    pub partial_setup: bool,
    /// How the old picture is kept.
    pub old_picture: OldPicture,
    /// Update sequences.
    pub seq: Seq,
}

/// The SSD1681's 159-byte waveform record as commands (`EPD_SetLut`, `port_display.cpp`:175-193):
/// the LUT register (then BUSY), end option, gate voltage, source voltages, VCOM.
pub const fn ssd1681_lut(l: &'static Lut) -> [Cmd<'static>; 5] {
    let (reg, rest) = l.split_at(lut::LUT_REGISTER_LEN);
    let (eopt, rest) = rest.split_at(1);
    let (gate, rest) = rest.split_at(1);
    let (source, vcom) = rest.split_at(3);
    [
        Cmd {
            cmd: 0x32,
            data: reg,
            wait: Some(Stage::LutWrite),
        },
        c(0x3F, eopt),
        c(0x03, gate),
        c(0x04, source),
        c(0x2C, vcom),
    ]
}

const SSD1681_FULL_LUT: [Cmd<'static>; 5] = ssd1681_lut(&lut::LUT_FULL);
const SSD1681_PARTIAL_LUT: [Cmd<'static>; 5] = ssd1681_lut(&lut::LUT_PARTIAL);

/// The SSD1681's steps after the window: border, internal temperature sensor, load the
/// temperature and the OTP waveform (`EPD_Init` L231-242).
const SSD1681_AFTER_WINDOW: [Cmd<'static>; 4] = [
    c(0x3C, &[0x01]),
    c(0x18, &[0x80]),
    c(0x22, &[0xB1]),
    Cmd {
        cmd: 0x20,
        data: &[],
        wait: Some(Stage::LoadWaveform),
    },
];

/// The SSD1677's registers (`EPD_Init` L275-291): internal temperature sensor, booster soft
/// start, border.
const SSD1677_SETUP: [Cmd<'static>; 3] = [
    c(0x18, &[0x80]),
    c(0x0C, &[0xAE, 0xC7, 0xC3, 0xC0, 0x80]),
    c(0x3C, &[0x01]),
];

/// The SSD1608 class's registers (`EPD_Init` L249-266): soft start, VCOM, dummy line, gate
/// time, border.
const SSD1608_SETUP: [Cmd<'static>; 5] = [
    c(0x0C, &[0xD7, 0xD6, 0x9D]),
    c(0x2C, &[0x9A]),
    c(0x3A, &[0x1A]),
    c(0x3B, &[0x08]),
    c(0x3C, &[0x33]),
];
const SSD1608_FULL_LUT: [Cmd<'static>; 1] = [c(0x32, &lut::SSD1608_FULL)];
const SSD1608_PARTIAL_LUT: [Cmd<'static>; 1] = [c(0x32, &lut::SSD1608_PARTIAL)];

impl Spec {
    /// SSD1681 (the 1.54" V2 of Waveshare's ESP32-S3-ePaper-1.54): the vendor's waveform
    /// tables, the power-on RAM orientation (D1 in [`super::ssd16xx`]).
    pub const fn ssd1681(glass: Glass) -> Spec {
        Spec {
            glass,
            x_pixels: false,
            flip_y: false,
            driver_output: driver_output(glass, 0x00),
            data_entry: 0x03,
            sw_reset: true,
            setup: &[],
            after_window: &SSD1681_AFTER_WINDOW,
            full_lut: &SSD1681_FULL_LUT,
            partial_lut: &SSD1681_PARTIAL_LUT,
            partial_setup: false,
            old_picture: OldPicture::Selectable,
            seq: Seq {
                full: 0xC7,
                partial: 0xCF,
                partial_stay_on: 0xCC,
                power_on: 0xC0,
                power_off: 0x03,
            },
        }
    }

    /// SSD1677 (the 3.97" 800 × 480 of Waveshare's ESP32-S3-ePaper-3.97, whose first gate line
    /// is at the bottom: `flip_y`, as the vendor's Y-decrementing window has it). Both
    /// waveforms come from OTP: 0xF7 (load temperature and LUT, display mode 1) and 0xFF (mode
    /// 2), the vendor's `EPD_TurnOnDisplay` / `EPD_TurnOnDisplayPart`; the stay-on variant 0xFC
    /// is derived from the same bit table.
    ///
    /// Differences from the vendor code: windows and the counter in one orientation for both
    /// modes (its partial set-up sends garbled ones: `EPD_SetWindows(0, Width - 1, Height - 1,
    /// 0)` with its parameters in another order); the partial set-up repeats the registers a
    /// hardware reset clears; the old plane is written after each partial update (the vendor
    /// writes it once with the base image).
    pub const fn ssd1677(glass: Glass) -> Spec {
        Spec {
            glass,
            x_pixels: true,
            flip_y: true,
            driver_output: driver_output(glass, 0x02),
            data_entry: 0x01,
            sw_reset: true,
            setup: &SSD1677_SETUP,
            after_window: &[],
            full_lut: &[],
            partial_lut: &[],
            partial_setup: true,
            old_picture: OldPicture::Written,
            seq: Seq {
                full: 0xF7,
                partial: 0xFF,
                partial_stay_on: 0xFC,
                power_on: 0xC0,
                power_off: 0x03,
            },
        }
    }

    /// The SSD1608 class (IL3820): the 2.9" 128 × 296 of the Maza AI boards, whose exact IC is
    /// not published; its commands (soft start 0x0C, dummy line 0x3A, gate time 0x3B, a 30-byte
    /// LUT) are this class's. Register waveforms [`lut::SSD1608_FULL`] and
    /// [`lut::SSD1608_PARTIAL`].
    ///
    /// Differences from the vendor code: the full update switches the booster off at its end
    /// (0xC7; the vendor's 0xC4 leaves it on); the default partial update does the same (0xC7
    /// with the partial waveform), the stay-on one is the vendor's 0x04.
    pub const fn ssd1608(glass: Glass) -> Spec {
        Spec {
            glass,
            x_pixels: false,
            flip_y: false,
            driver_output: driver_output(glass, 0x00),
            data_entry: 0x03,
            sw_reset: false,
            setup: &SSD1608_SETUP,
            after_window: &[],
            full_lut: &SSD1608_FULL_LUT,
            partial_lut: &SSD1608_PARTIAL_LUT,
            partial_setup: true,
            old_picture: OldPicture::Kept,
            seq: Seq {
                full: 0xC7,
                partial: 0xC7,
                partial_stay_on: 0x04,
                power_on: 0xC0,
                power_off: 0x03,
            },
        }
    }
}

/// Waveshare ESP32-S3-ePaper-1.54 (V2): 200 × 200, SSD1681.
pub const SSD1681_200X200: Spec = Spec::ssd1681(Glass {
    width: 200,
    height: 200,
});
