//! MIPI-DSI panels in video mode: the controller's set-up, sent as DCS packets in command mode,
//! and the DPI stream's timing per glass. After the set-up the SoC's DSI host streams the
//! picture (the board runtime's: `firmware/src/assemble/display_dsi.rs`).
//!
//! What differs between panels is data: the controller's prefix (the lane count, MADCTL, COLMOD,
//! page selects, as each esp_lcd driver sends them before its vendor table, [`sequence`]), the
//! vendor table of the glass ([`init`]), and the stream ([`timing`]).
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::delay::DelayNs;

pub mod init;
pub mod timing;

/// One command of a set-up: the code, its parameters, then a wait in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cmd {
    pub cmd: u8,
    pub ms: u16,
    pub data: &'static [u8],
}

impl Cmd {
    pub const fn new(cmd: u8, data: &'static [u8]) -> Self {
        Self { cmd, ms: 0, data }
    }
    pub const fn wait(cmd: u8, data: &'static [u8], ms: u16) -> Self {
        Self { cmd, ms, data }
    }
}

/// COLMOD for RGB565 on the DPI interface (every controller here).
pub const COLMOD_RGB565: u8 = 0x55;

/// The controller behind the glass, which picks the prefix of the set-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Controller {
    /// Fitipower EK79007: the pad control (B2h) picks two or four lanes.
    Ek79007,
    /// Ilitek ILI9881C: page 1's pad control (B7h), page 0, sleep out, MADCTL, COLMOD.
    Ili9881c,
    /// Jadard JD9365: page 0 (E0h), MADCTL, COLMOD, the lane count (80h).
    Jd9365,
    /// Sitronix ST7701 on DSI: Command2 left, MADCTL, COLMOD.
    St7701,
    /// Himax HX8394: sleep out, MADCTL, COLMOD, the lane count (BAh).
    Hx8394,
    /// Sitronix ST7102: the vendor table alone.
    St7102,
}

/// The panel as a board has it: the controller, its lanes, the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panel {
    pub controller: Controller,
    /// Data lanes (the P4's host has two).
    pub lanes: u8,
    /// Each lane's bit rate, Mbps.
    pub lane_mbps: u16,
    /// MADCTL as the driver sends it before the table (00h: RGB order); a table that sets it
    /// again wins, as in esp_lcd.
    pub madctl: u8,
    pub timing: Timing,
}

/// The DPI stream, as esp-idf's `esp_lcd_dpi_panel_config_t` gives it: the pixel clock, the
/// picture, and per axis the sync pulse and the porches, in pixels (horizontal) or lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub pclk_mhz: u16,
    pub h_res: u16,
    pub v_res: u16,
    pub hsync_pulse: u16,
    pub hsync_back_porch: u16,
    pub hsync_front_porch: u16,
    pub vsync_pulse: u16,
    pub vsync_back_porch: u16,
    pub vsync_front_porch: u16,
}

impl Timing {
    /// Pixels per line, sync and porches included.
    pub const fn h_total(&self) -> u32 {
        (self.h_res + self.hsync_pulse + self.hsync_back_porch + self.hsync_front_porch) as u32
    }
    /// Lines per frame.
    pub const fn v_total(&self) -> u32 {
        (self.v_res + self.vsync_pulse + self.vsync_back_porch + self.vsync_front_porch) as u32
    }
    /// Frames per second, in millihertz.
    pub const fn refresh_mhz(&self) -> u32 {
        (self.pclk_mhz as u64 * 1_000_000_000 / (self.h_total() as u64 * self.v_total() as u64))
            as u32
    }
    /// One RGB565 frame, bytes.
    pub const fn frame_bytes(&self) -> u32 {
        self.h_res as u32 * self.v_res as u32 * 2
    }
    /// What the stream reads from the frame buffer, bytes per second (RGB565, every frame).
    pub const fn read_bytes_per_s(&self) -> u32 {
        (self.frame_bytes() as u64 * self.refresh_mhz() as u64 / 1000) as u32
    }
}

impl Panel {
    /// The stream fits the lanes: RGB565 at the pixel clock is 16 bits a pixel, which with the
    /// packets' overhead must stay below the lanes' rate.
    pub const fn lanes_carry_stream(&self) -> bool {
        (self.timing.pclk_mhz as u32) * 16 * 11 / 10 <= self.lanes as u32 * self.lane_mbps as u32
    }
}

/// The length of the set-up [`sequence`] for `controller` with `table`.
pub const fn sequence_len(controller: Controller, table: &[Cmd]) -> usize {
    table.len() + prefix_len(controller)
}

const fn prefix_len(c: Controller) -> usize {
    match c {
        Controller::Ek79007 => 1,
        Controller::Ili9881c => 6,
        Controller::Jd9365 => 4,
        Controller::St7701 => 3,
        Controller::Hx8394 => 4,
        Controller::St7102 => 0,
    }
}

/// The lane count as each controller's register takes it (esp_lcd drivers' `*_DSI_*_LANE`).
const fn lane_byte(c: Controller, lanes: u8) -> &'static [u8] {
    match (c, lanes) {
        (Controller::Ek79007, 4) => &[0x00],
        (Controller::Ek79007, _) => &[0x10],
        (Controller::Ili9881c, 2) => &[0x03],
        (Controller::Ili9881c, _) => &[0x02],
        (Controller::Jd9365, 1) => &[0x00],
        (Controller::Jd9365, 3) => &[0x10],
        (Controller::Jd9365, 4) => &[0x11],
        (Controller::Jd9365, _) => &[0x01],
        (Controller::Hx8394, 1) => &[0x60],
        (Controller::Hx8394, 3) => &[0x62],
        (Controller::Hx8394, 4) => &[0x63],
        (Controller::Hx8394, _) => &[0x61],
        _ => &[],
    }
}

/// The whole set-up of `panel` with its vendor `table`, built at compile time (`N` =
/// [`sequence_len`]), in esp_lcd's order (the drivers' `panel_*_init`): the controller's
/// prefix, then the table.
pub const fn sequence<const N: usize>(table: &[Cmd], panel: &'static Panel) -> [Cmd; N] {
    let mut out = [Cmd::new(0, &[]); N];
    let n = write_sequence(table, panel, &mut out);
    assert!(n == N, "N must be sequence_len(controller, table)");
    out
}

/// [`sequence`] into `out` (at least [`sequence_len`] long); returns its length.
pub const fn write_sequence(table: &[Cmd], panel: &'static Panel, out: &mut [Cmd]) -> usize {
    let madctl = core::slice::from_ref(&panel.madctl);
    let colmod: &[u8] = &[COLMOD_RGB565];
    let lanes = lane_byte(panel.controller, panel.lanes);
    let prefix: &[Cmd] = match panel.controller {
        Controller::Ek79007 => &[Cmd::new(0xB2, lanes)],
        Controller::Ili9881c => &[
            Cmd::new(0xFF, &[0x98, 0x81, 0x01]),
            Cmd::new(0xB7, lanes),
            Cmd::new(0xFF, &[0x98, 0x81, 0x00]),
            Cmd::wait(cmd::SLPOUT, &[], 120),
            Cmd::new(cmd::MADCTL, madctl),
            Cmd::new(cmd::COLMOD, colmod),
        ],
        Controller::Jd9365 => &[
            Cmd::new(0xE0, &[0x00]),
            Cmd::new(cmd::MADCTL, madctl),
            Cmd::new(cmd::COLMOD, colmod),
            Cmd::new(0x80, lanes),
        ],
        Controller::St7701 => &[
            Cmd::new(0xFF, &[0x77, 0x01, 0x00, 0x00, 0x00]),
            Cmd::new(cmd::MADCTL, madctl),
            Cmd::new(cmd::COLMOD, colmod),
        ],
        Controller::Hx8394 => &[
            Cmd::wait(cmd::SLPOUT, &[], 120),
            Cmd::new(cmd::MADCTL, madctl),
            Cmd::new(cmd::COLMOD, colmod),
            Cmd::new(0xBA, lanes),
        ],
        Controller::St7102 => &[],
    };
    let mut i = 0;
    while i < prefix.len() {
        out[i] = prefix[i];
        i += 1;
    }
    let mut t = 0;
    while t < table.len() {
        out[i] = table[t];
        i += 1;
        t += 1;
    }
    i
}

/// The DCS commands the driver sends itself.
pub mod cmd {
    pub const SLPOUT: u8 = 0x11;
    pub const DISPON: u8 = 0x29;
    pub const MADCTL: u8 = 0x36;
    pub const COLMOD: u8 = 0x3A;
}

/// The DSI host's command mode: one DCS write a call (short without or with one parameter,
/// long with more).
pub trait Link {
    type Error;
    fn write(&mut self, cmd: u8, data: &[u8]) -> Result<(), Self::Error>;
}

/// Send a set-up [`sequence`]: each command, then its wait.
pub async fn send<L: Link>(
    link: &mut L,
    seq: &[Cmd],
    delay: &mut impl DelayNs,
) -> Result<(), L::Error> {
    for c in seq {
        link.write(c.cmd, c.data)?;
        if c.ms != 0 {
            delay.delay_ms(c.ms as u32).await;
        }
    }
    Ok(())
}
