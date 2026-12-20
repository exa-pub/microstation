//! The SSD16xx controllers: one driver ([`ssd16xx`]) and what differs between the parts
//! ([`spec`]). The command bytes, the update-control values and the timing below are the
//! SSD1681's (the other parts share the commands the driver sends).
//!
//! How the SSD1681 of the 1.54" board was identified (the board documentation does not name
//! it):
//!
//! * the board's "ePaper_1.54 Datasheet" (`1.54inch_e-paper_V2_Datasheet.pdf`, linked from the
//!   board's resources page) says "DRIVE IC: SSD1681" in the mechanical drawing (p. 5, note 2) and
//!   documents the command set used here (pp. 19–24);
//! * the vendor's driver for this board (`port_display.cpp`) is Waveshare's `EPD_1in54_V2.c`
//!   ("1.54inch e-paper V2") with the same sequences and the same two waveform tables.

pub mod lut;
pub mod spec;
pub mod ssd16xx;

pub use spec::{Cmd, OldPicture, Seq, Spec, SSD1681_200X200};
pub use ssd16xx::{Error, Ram, Ssd16xx, Stage, Timeouts};

/// Command bytes of the SSD1681 (panel datasheet §5, pp. 20–24).
pub mod cmd {
    /// Driver output control: gate count and scan direction. Data: `A[7:0]`, `A[8]`, `B[2:0]`.
    pub const DRIVER_OUTPUT: u8 = 0x01;
    /// Gate driving voltage.
    pub const GATE_VOLTAGE: u8 = 0x03;
    /// Source driving voltages (VSH1, VSH2, VSL).
    pub const SOURCE_VOLTAGE: u8 = 0x04;
    /// Deep sleep mode. Data 0x01 = deep sleep mode 1; only a hardware reset wakes the chip, and
    /// BUSY stays high while asleep (datasheet p. 20).
    pub const DEEP_SLEEP: u8 = 0x10;
    /// Data entry mode. 0x03 = X increment, Y increment (power-on value).
    pub const DATA_ENTRY: u8 = 0x11;
    /// Software reset (registers to defaults, RAM untouched).
    pub const SW_RESET: u8 = 0x12;
    /// Temperature sensor selection. 0x80 = internal sensor.
    pub const TEMP_SENSOR: u8 = 0x18;
    /// Master activation: run the sequence selected with [`UPDATE_CTRL2`]. BUSY is high meanwhile.
    pub const MASTER_ACTIVATE: u8 = 0x20;
    /// Display update control 2: which stages master activation runs (see [`super::seq`]).
    pub const UPDATE_CTRL2: u8 = 0x22;
    /// Write RAM, black/white plane ("new" picture). 1 = white.
    pub const WRITE_RAM_BW: u8 = 0x24;
    /// Write RAM, red plane; on a black/white panel the "old" picture a partial update compares
    /// against.
    pub const WRITE_RAM_OLD: u8 = 0x26;
    /// VCOM register.
    pub const VCOM: u8 = 0x2C;
    /// LUT register (153 bytes).
    pub const WRITE_LUT: u8 = 0x32;
    /// Display option register (10 bytes). Byte 6, bit 6 = "RAM ping-pong" for display mode 2:
    /// after an update the controller exchanges the roles of the two RAM planes, so the picture
    /// just shown becomes the reference of the next partial update.
    pub const DISPLAY_OPTION: u8 = 0x37;
    /// Border waveform control.
    pub const BORDER: u8 = 0x3C;
    /// End option (EOPT), the 154th byte of a waveform record.
    pub const END_OPTION: u8 = 0x3F;
    /// RAM X window: start and end, in bytes (8 pixels).
    pub const RAM_X_RANGE: u8 = 0x44;
    /// RAM Y window: start and end, in rows, 9 bits each (low byte first).
    pub const RAM_Y_RANGE: u8 = 0x45;
    /// RAM X address counter.
    pub const RAM_X_COUNTER: u8 = 0x4E;
    /// RAM Y address counter.
    pub const RAM_Y_COUNTER: u8 = 0x4F;
}

/// Values for display update control 2 (command 0x22), panel datasheet pp. 21–22. Bit meaning:
/// 0x80 enable clock, 0x40 enable analog, 0x20 load temperature, 0x10 load LUT, 0x08 display
/// mode 2, 0x04 display, 0x02 disable analog, 0x01 disable oscillator.
pub mod seq {
    /// Enable clock, load the temperature value, load the LUT for display mode 1 from OTP,
    /// disable clock. Vendor: `EPD_Init`, `port_display.cpp`:237–239.
    pub const LOAD_TEMP_AND_LUT: u8 = 0xB1;
    /// Enable clock and analog (DC/DC on). Vendor: `EPD_Init_Partial`, `port_display.cpp`:294–296.
    pub const POWER_ON: u8 = 0xC0;
    /// Enable clock and analog, display with mode 1 (full), disable analog and oscillator.
    /// Vendor: `EPD_TurnOnDisplay`, `port_display.cpp`:196–198.
    pub const DISPLAY_FULL: u8 = 0xC7;
    /// Enable clock and analog, display with mode 2 (partial), disable analog and oscillator.
    /// Vendor: `EPD_TurnOnDisplayPart`, `port_display.cpp`:203–205.
    pub const DISPLAY_PARTIAL: u8 = 0xCF;
    /// Like [`DISPLAY_PARTIAL`] but leaves analog and oscillator running (0xCF without the two
    /// "disable" bits). **Not used by the vendor code**; derived from the bit table in the
    /// panel datasheet. Saves the DC/DC start-up and shut-down around every partial update at
    /// the price of keeping the booster running until [`POWER_OFF`].
    pub const DISPLAY_PARTIAL_STAY_ON: u8 = 0xCC;
    /// Disable analog, then clock (datasheet p. 21: "Disable Analog → Disable clock signal").
    /// Only needed after [`DISPLAY_PARTIAL_STAY_ON`].
    pub const POWER_OFF: u8 = 0x03;
}

/// How long things should take. **Estimates** from the waveform tables and from measurements
/// other people published for the same controller; nothing here has been measured on this board.
pub mod timing {
    use super::lut;

    /// Frame rate assumed for the waveform's "frames". The tables set the frame-rate nibbles to
    /// 2 (`0x22`); Waveshare's "2 s" full refresh and 74 frames fit ≈ 50 Hz.
    pub const FRAME_HZ_ASSUMED: u32 = 50;
    /// DC/DC start-up as measured by GxEPD2 on its SSD1681 panel (`GxEPD2_154_D67.h`:
    /// `power_on_time = 100 // ms, e.g. 95583us`).
    pub const POWER_ON_MS: u32 = 100;
    /// DC/DC shut-down, same source (`power_off_time = 150 // ms, e.g. 140621us`).
    pub const POWER_OFF_MS: u32 = 140;
    /// Driving time of the partial waveform: 17 frames.
    pub const PARTIAL_WAVEFORM_MS: u32 = lut::frames(&lut::LUT_PARTIAL) * 1000 / FRAME_HZ_ASSUMED;
    /// Driving time of the full waveform: 74 frames.
    pub const FULL_WAVEFORM_MS: u32 = lut::frames(&lut::LUT_FULL) * 1000 / FRAME_HZ_ASSUMED;
    /// A partial update the way the vendor does it (0xCF: power on, drive, power off).
    pub const PARTIAL_TYPICAL_MS: u32 = POWER_ON_MS + PARTIAL_WAVEFORM_MS + POWER_OFF_MS;
    /// A partial update with the booster kept running (0xCC).
    pub const PARTIAL_STAY_ON_MS: u32 = PARTIAL_WAVEFORM_MS;
    /// The 0xC7 full update alone.
    pub const FULL_UPDATE_MS: u32 = POWER_ON_MS + FULL_WAVEFORM_MS + POWER_OFF_MS;
    /// The reset pulse the vendor uses: 50 ms high, 20 ms low, 50 ms high
    /// (`port_display.cpp`:210–215).
    pub const RESET_MS: u32 = 120;
    /// A whole full-refresh cycle as [`crate::panel::Panel`] runs it: reset pulse, software
    /// reset and waveform load (≈ 45 ms), two RAM planes, the full update.
    pub const FULL_CYCLE_TYPICAL_MS: u32 = RESET_MS + 45 + FULL_UPDATE_MS;
    /// The first partial update after a full refresh, which includes the partial set-up: reset
    /// pulse, waveform, booster on (the update itself then skips its own power-on).
    pub const FIRST_PARTIAL_AFTER_FULL_MS: u32 = RESET_MS + 5 + PARTIAL_TYPICAL_MS;
}

/// FNV-1a hashes of the vendor's waveform tables, computed from `port_display.cpp` itself
/// (not from the arrays in [`lut`]), to catch a typo in the transcription.
#[cfg(test)]
pub(crate) mod lut_hashes {
    pub const FULL: u32 = 0x74CB_2A57;
    pub const PARTIAL: u32 = 0x2D0A_70F8;
}
