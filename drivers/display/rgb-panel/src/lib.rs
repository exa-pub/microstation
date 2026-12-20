//! RGB-interface TFT panels: the controller's set-up over 3-wire serial, and the timing of the
//! parallel RGB stream the SoC sends it. ST7701S and GC9503 take their set-up as nine-bit words
//! (a D/C bit, then the byte, MSB first; esp-iot-solution's 3-wire panel IO); the ST7262 takes
//! no commands at all (its mode is strapped).
//!
//! The 3-wire lines are often an IO expander's pins, or GPIOs the RGB bus takes over after the
//! set-up, so the bus is bit-banged here through [`Lines`]: one call per clock edge, the data
//! line set with the clock low and taken on its rising edge (mode 0), chip select low for one
//! command and its parameters.
//!
//! What differs between panels is data: the controller's vendor table ([`init`]), the prefix the
//! esp_lcd drivers send before it (MADCTL and COLMOD, [`sequence`]), and the stream's
//! [`Timing`] ([`timing`]). The picture itself, RGB565 from a frame buffer through LCD_CAM, is
//! the board runtime's (README).
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;

pub mod init;
pub mod timing;

/// The DCS commands the driver sends itself.
pub mod cmd {
    /// Sleep out.
    pub const SLPOUT: u8 = 0x11;
    /// Display off / on.
    pub const DISPOFF: u8 = 0x28;
    pub const DISPON: u8 = 0x29;
    /// Memory access control (ST7701S; ML bit 4 reverses the gate scan, BGR bit 3).
    pub const MADCTL: u8 = 0x36;
    /// Pixel format: 50h RGB565, 60h RGB666, 70h RGB888 on the RGB interface.
    pub const COLMOD: u8 = 0x3A;
    /// ST7701S Command2 bank select: `FF 77 01 00 00 xx`, 00h leaves Command2.
    pub const ST7701S_CND2BKXSEL: u8 = 0xFF;
    /// GC9503 memory access control, a vendor register (SS bit 0, GS bit 1, BGR bit 5).
    pub const GC9503_MADCTL: u8 = 0xB1;
}

/// COLMOD on the RGB interface (esp_lcd_st7701 / esp_lcd_gc9503 `bits_per_pixel`).
pub const COLMOD_16: u8 = 0x50;
pub const COLMOD_18: u8 = 0x60;
/// GC9503's MADCTL (B1h) default, esp_lcd_gc9503 `GC9503_CMD_MADCTL_DEFAULT`.
pub const GC9503_MADCTL_DEFAULT: u8 = 0x10;

/// One command of a set-up table: the code, its parameters, then a wait in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cmd {
    pub cmd: u8,
    pub ms: u8,
    pub data: &'static [u8],
}

impl Cmd {
    pub const fn new(cmd: u8, data: &'static [u8]) -> Self {
        Self { cmd, ms: 0, data }
    }
    pub const fn wait(cmd: u8, data: &'static [u8], ms: u8) -> Self {
        Self { cmd, ms, data }
    }
}

/// The controller behind the glass, which picks the prefix of the set-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Controller {
    /// Sitronix ST7701S: Command2 left, then MADCTL (36h) and COLMOD.
    St7701s,
    /// GalaxyCore GC9503(CV): MADCTL as vendor register B1h, then COLMOD.
    Gc9503,
    /// Sitronix ST7262: strapped, no set-up.
    St7262,
}

/// The panel as a board has it: the controller, the two set-up bytes the esp_lcd drivers send
/// before the vendor table, and the RGB stream's timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panel {
    pub controller: Controller,
    /// MADCTL: 00h (ST7701S, RGB order) or [`GC9503_MADCTL_DEFAULT`]; a table that sets it
    /// again wins, as in esp_lcd.
    pub madctl: u8,
    /// [`COLMOD_16`] or [`COLMOD_18`] (a 16-bit bus can drive an 18-bit glass, the LSBs tied).
    pub colmod: u8,
    pub timing: Timing,
}

/// The RGB stream, as esp-idf's `esp_lcd_rgb_timing_t` gives it: pixel clock, the visible
/// picture, and per axis the sync pulse and the porches, in clocks (horizontal) or lines
/// (vertical); then the idle levels and the clock edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub pclk_hz: u32,
    pub h_res: u16,
    pub v_res: u16,
    pub hsync_pulse: u16,
    pub hsync_back_porch: u16,
    pub hsync_front_porch: u16,
    pub vsync_pulse: u16,
    pub vsync_back_porch: u16,
    pub vsync_front_porch: u16,
    pub hsync_idle_low: bool,
    pub vsync_idle_low: bool,
    pub de_idle_high: bool,
    /// Data changes on the rising edge, the panel takes it on the falling one.
    pub pclk_active_neg: bool,
    pub pclk_idle_high: bool,
}

impl Timing {
    /// Clocks per line, sync and porches included.
    pub const fn h_total(&self) -> u32 {
        (self.h_res + self.hsync_pulse + self.hsync_back_porch + self.hsync_front_porch) as u32
    }
    /// Lines per frame.
    pub const fn v_total(&self) -> u32 {
        (self.v_res + self.vsync_pulse + self.vsync_back_porch + self.vsync_front_porch) as u32
    }
    /// From the start of a line (or frame) to its first visible pixel (or line): sync plus
    /// back porch, what esp-hal's `FrameTiming` calls the blank front porch.
    pub const fn h_blank_front(&self) -> u32 {
        (self.hsync_pulse + self.hsync_back_porch) as u32
    }
    pub const fn v_blank_front(&self) -> u32 {
        (self.vsync_pulse + self.vsync_back_porch) as u32
    }
    /// Frames per second, in millihertz.
    pub const fn refresh_mhz(&self) -> u32 {
        (self.pclk_hz as u64 * 1000 / (self.h_total() as u64 * self.v_total() as u64)) as u32
    }
    /// One RGB565 frame buffer, bytes.
    pub const fn frame_bytes(&self) -> u32 {
        self.h_res as u32 * self.v_res as u32 * 2
    }
    /// What streaming RGB565 reads from the frame buffer while a line is visible, bytes per
    /// second: two bytes a clock (the porches read nothing, the average is lower).
    pub const fn peak_read_bytes_per_s(&self) -> u32 {
        self.pclk_hz * 2
    }
}

/// The length of the set-up [`sequence`] for `controller` with `table`.
pub const fn sequence_len(controller: Controller, table: &[Cmd]) -> usize {
    table.len() + prefix_len(controller)
}

const fn prefix_len(c: Controller) -> usize {
    match c {
        Controller::St7701s => 3,
        Controller::Gc9503 => 2,
        Controller::St7262 => 0,
    }
}

/// The whole set-up of `panel` with its vendor `table`, built at compile time (`N` =
/// [`sequence_len`]), in esp_lcd's order: for the ST7701S `FF 77 01 00 00 00` (Command2 off),
/// MADCTL, COLMOD (esp_lcd_st7701_rgb.c `panel_st7701_send_init_cmds`); for the GC9503 B1h,
/// COLMOD (esp_lcd_gc9503.c `panel_gc9503_send_init_cmds`); then the table, which ends with
/// sleep out and display on.
pub const fn sequence<const N: usize>(table: &[Cmd], panel: &'static Panel) -> [Cmd; N] {
    let mut out = [Cmd::new(0, &[]); N];
    let n = write_sequence(table, panel, &mut out);
    assert!(n == N, "N must be sequence_len(controller, table)");
    out
}

/// [`sequence`] into `out` (at least [`sequence_len`] long); returns its length.
pub const fn write_sequence(table: &[Cmd], panel: &'static Panel, out: &mut [Cmd]) -> usize {
    let mut i = 0;
    match panel.controller {
        Controller::St7701s => {
            out[0] = Cmd::new(cmd::ST7701S_CND2BKXSEL, &[0x77, 0x01, 0x00, 0x00, 0x00]);
            out[1] = Cmd::new(cmd::MADCTL, core::slice::from_ref(&panel.madctl));
            out[2] = Cmd::new(cmd::COLMOD, core::slice::from_ref(&panel.colmod));
            i = 3;
        }
        Controller::Gc9503 => {
            out[0] = Cmd::new(cmd::GC9503_MADCTL, core::slice::from_ref(&panel.madctl));
            out[1] = Cmd::new(cmd::COLMOD, core::slice::from_ref(&panel.colmod));
            i = 2;
        }
        Controller::St7262 => {}
    }
    let mut t = 0;
    while t < table.len() {
        out[i] = table[t];
        i += 1;
        t += 1;
    }
    i
}

#[allow(async_fn_in_trait)]
/// The three lines of the 3-wire bus. `set` drives all three at once (an expander writes its
/// output register once); the driver calls it once per clock edge.
pub trait Lines {
    type Error;
    async fn set(&mut self, cs: bool, scl: bool, sda: bool) -> Result<(), Self::Error>;
}

/// [`Lines`] on three output pins (GPIOs).
pub struct PinLines<CS, SCL, SDA> {
    pub cs: CS,
    pub scl: SCL,
    pub sda: SDA,
}

impl<CS: OutputPin, SCL: OutputPin, SDA: OutputPin> Lines for PinLines<CS, SCL, SDA> {
    type Error = ();
    async fn set(&mut self, cs: bool, scl: bool, sda: bool) -> Result<(), ()> {
        // the data line first, the clock last: a rising edge sees the new bit
        self.sda.set_state(sda.into()).map_err(|_| ())?;
        self.cs.set_state(cs.into()).map_err(|_| ())?;
        self.scl.set_state(scl.into()).map_err(|_| ())
    }
}

/// The controller's 3-wire set-up bus.
pub struct RgbPanel<L> {
    lines: L,
}

impl<L: Lines> RgbPanel<L> {
    pub const fn new(lines: L) -> Self {
        Self { lines }
    }

    pub fn release(self) -> L {
        self.lines
    }

    /// The lines idle: chip select high, clock low, data low.
    pub async fn idle(&mut self) -> Result<(), L::Error> {
        self.lines.set(true, false, false).await
    }

    /// One command in one chip select: the command word (D/C 0), then each parameter word
    /// (D/C 1), each bit set with the clock low and taken on its rising edge; then the clock
    /// low and chip select high. Chip select is raised on an error too.
    pub async fn command(&mut self, cmd: u8, data: &[u8]) -> Result<(), L::Error> {
        let r = self.words(cmd, data).await;
        let idle = self.idle().await;
        r.and(idle)
    }

    async fn words(&mut self, cmd: u8, data: &[u8]) -> Result<(), L::Error> {
        self.word(false, cmd).await?;
        for &b in data {
            self.word(true, b).await?;
        }
        Ok(())
    }

    async fn word(&mut self, dc: bool, byte: u8) -> Result<(), L::Error> {
        let bits = (dc as u16) << 8 | byte as u16;
        for i in (0..9).rev() {
            let bit = bits >> i & 1 != 0;
            self.lines.set(false, false, bit).await?;
            self.lines.set(false, true, bit).await?;
        }
        Ok(())
    }

    /// Send a set-up [`sequence`]: each command, then its wait.
    pub async fn init(&mut self, seq: &[Cmd], delay: &mut impl DelayNs) -> Result<(), L::Error> {
        self.idle().await?;
        for c in seq {
            self.command(c.cmd, c.data).await?;
            if c.ms != 0 {
                delay.delay_ms(c.ms as u32).await;
            }
        }
        Ok(())
    }
}
