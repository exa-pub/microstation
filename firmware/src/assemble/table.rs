//! A board's description as the runtime reads it: one [`Desc`], written by `tools/boarddesc`
//! from `boards/<id>/board.toml`.
//!
//! An image of one board holds its own as a constant: every enum below then has the one variant
//! the board uses, so a `match` on it is no code. A shared image (`cfg(shared)`: one image for
//! all boards of a chip and a UI) holds those of all its boards ([`super::shared`]), and each
//! enum has the variants any of them uses.
// (an image reads what its boards' parts need)
#![allow(dead_code)]
#![allow(unused_imports)]
use station::platform::{BoardCaps, Key};

use super::lines::{At, Expander, PowerOp, Remote};

pub struct Desc {
    pub caps: BoardCaps,
    /// The power-up sequence, in order (the SoC's lines are at their first level before it).
    pub power_up: &'static [PowerOp],
    pub expanders: &'static [Expander],
    pub pmic: Pmic,
    pub backlight: Backlight,
    pub screen: Screen,
    pub touch: Touch,
    pub keys: Keys,
    pub audio: Audio,
    pub rtc: Rtc,
    /// Pins and peripherals as numbers (an image of one board takes them typed: `desc::pin!`,
    /// `desc::periph!`).
    #[cfg(shared)]
    pub wires: Wires,
    /// Its screens (a shared image's boards may have different ones).
    #[cfg(shared)]
    pub ui: Ui,
}

/// The UI profiles.
#[cfg(shared)]
#[derive(Clone, Copy)]
pub enum Ui {
    #[cfg(ui_profile = "touch-rect")]
    TouchRect,
    #[cfg(ui_profile = "epaper")]
    Epaper,
    #[cfg(ui_profile = "compact")]
    Compact,
    #[cfg(ui_profile = "round")]
    Round,
    #[cfg(ui_profile = "oled")]
    Oled,
}

pub struct Pmic {
    pub chip: PmicChip,
    pub addr: u8,
    /// Output bits no change clears.
    pub keep_on: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PmicChip {
    #[cfg(board_pmic = "none")]
    None,
    #[cfg(board_pmic = "axp192")]
    Axp192,
    #[cfg(board_pmic = "axp2101")]
    Axp2101,
    #[cfg(board_pmic = "m5pm1")]
    M5pm1,
}

/// How the screen's light is set.
pub enum Backlight {
    #[cfg(board_backlight = "none")]
    None,
    /// A PMIC rail's voltage across its range (mV), and its switch.
    #[cfg(board_backlight = "pmic-mv")]
    PmicMv(MvRail, u16, u16, Remote),
    /// A SoC pin's PWM: lit while high.
    #[cfg(board_backlight = "pwm")]
    Pwm { high: bool },
    /// The PWM output of a part.
    #[cfg(board_backlight = "expander-pwm")]
    Part(Remote),
    /// On and off.
    #[cfg(board_backlight = "line")]
    Line(Remote),
    /// An AMOLED's own brightness.
    #[cfg(board_backlight = "panel")]
    Panel,
}

#[cfg(board_backlight = "pmic-mv")]
#[derive(Clone, Copy)]
pub enum MvRail {
    #[cfg(board_pmic = "axp192")]
    Dcdc(axp192::Dcdc),
    #[cfg(board_pmic = "axp2101")]
    Rail(axp2101::Rail),
}

pub enum Screen {
    #[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
    Dcs(Dcs),
    #[cfg(board_display = "rgb")]
    Rgb(Rgb),
    #[cfg(board_display = "dcs-qspi")]
    Qspi(Qspi),
    #[cfg(board_display = "ssd1306")]
    Oled(Oled),
    #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
    Epd(Epd),
    #[cfg(board_display = "st7305")]
    Rlcd(Rlcd),
    #[cfg(board_display = "dsi")]
    Dsi(Dsi),
}

/// A MIPI-DCS panel on SPI or on an 8-bit i80 bus.
#[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
pub struct Dcs {
    pub hz: u32,
    /// The controller's set-up table and the glass.
    pub table: &'static [dcs_spi::Cmd],
    pub panel: dcs_spi::Panel,
    /// No reset line: a software reset first.
    pub soft_reset: bool,
}

/// A MIPI-DCS panel on quad SPI.
#[cfg(board_display = "dcs-qspi")]
pub struct Qspi {
    pub hz: u32,
    pub chip: dcs_qspi::Controller,
    /// The controller's set-up table and the glass.
    pub table: &'static [dcs_qspi::Cmd],
    pub panel: dcs_qspi::Panel,
    /// The table of the glass whose RDDID reads these bytes.
    pub rddid: Option<([u8; 4], &'static [dcs_qspi::Cmd])>,
    /// No reset line: a software reset first.
    pub soft_reset: bool,
}

/// A monochrome OLED at its I2C address.
#[cfg(board_display = "ssd1306")]
pub struct Oled {
    pub addr: u8,
    pub panel: ssd1306::Panel,
}

/// An e-paper on SPI.
#[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
pub struct Epd {
    pub hz: u32,
    /// The glass's pixels to one of the picture, each way: 1 or 2.
    pub scale: u8,
    pub busy_pull_up: bool,
    pub chip: EpdChip,
}

/// Its controller, with the glass and how the picture sits on it.
#[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
pub enum EpdChip {
    #[cfg(board_display = "ssd16xx")]
    Ssd16xx(ssd16xx::PanelConfig),
    #[cfg(board_display = "ssd2683")]
    Ssd2683(ssd16xx::ssd2683::Config),
}

/// A reflective LCD (ST7305) on SPI.
#[cfg(board_display = "st7305")]
pub struct Rlcd {
    pub hz: u32,
    pub panel: st7305::Panel,
    pub setup: &'static [st7305::Cmd],
}

/// An RGB panel.
#[cfg(board_display = "rgb")]
pub struct Rgb {
    pub panel: rgb_panel::Panel,
    pub table: &'static [rgb_panel::Cmd],
    /// Lines in each internal-RAM bounce buffer of the stream.
    pub bounce_lines: u16,
    /// Where the 3-wire set-up runs.
    pub setup: RgbSetup,
}

#[cfg(board_display = "rgb")]
#[derive(Clone, Copy)]
pub enum RgbSetup {
    /// (strapped)
    #[cfg(board_panel_setup = "none")]
    None,
    #[cfg(board_panel_setup = "gpio")]
    Gpio,
    /// A TCA9554's address, the bits of CS, SCL and SDA.
    #[cfg(board_panel_setup = "tca9554")]
    Tca9554(u8, u8, u8, u8),
}

/// A MIPI-DSI panel.
#[cfg(board_display = "dsi")]
pub struct Dsi {
    /// Its controller, lanes and stream.
    pub panel: &'static dsi_panel::Panel,
    /// The whole set-up: the controller's prefix, the glass's table.
    pub setup: &'static [dsi_panel::Cmd],
    /// The glass is mounted upside down: the stream carries the picture turned by 180 degrees.
    pub turned: bool,
}

/// The touch panel.
pub enum Touch {
    None,
    #[cfg(any(board_input = "touch", board_input = "both"))]
    Panel(TouchPanel),
}

#[cfg(any(board_input = "touch", board_input = "both"))]
pub struct TouchPanel {
    pub chip: TouchChip,
    pub addr: u8,
    /// From its coordinates to the screen's (and the strip of keys below it), where they differ.
    pub map: Option<touchpoints::Transform>,
    /// Touch rows down to here: below the screen, keys by equal parts.
    pub h: u16,
}

#[cfg(any(board_input = "touch", board_input = "both"))]
#[derive(Clone, Copy)]
pub enum TouchChip {
    #[cfg(board_touch = "ft6336u")]
    Ft6336u,
    #[cfg(board_touch = "cst816")]
    Cst816,
    /// INT's level while its reset ends picks its address.
    #[cfg(board_touch = "gt911")]
    Gt911(gt911::Variant, bool),
    #[cfg(board_touch = "tt21100")]
    Tt21100,
    #[cfg(board_touch = "spd2010")]
    Spd2010,
    #[cfg(board_touch = "axs15231b")]
    Axs15231b,
    #[cfg(board_touch = "st77922")]
    St77922,
    #[cfg(board_touch = "cst92xx")]
    Cst92xx,
    #[cfg(board_touch = "cst3530")]
    Cst3530,
}

/// The real-time clock, at its address.
#[derive(Clone, Copy)]
pub enum Rtc {
    None,
    #[cfg(board_rtc = "bm8563")]
    Bm8563(u8),
    #[cfg(board_rtc = "pcf85063a")]
    Pcf85063a(u8),
}

/// The keys the UI reads.
pub struct Keys {
    /// How many, and how many of them (the first) are on SoC pins.
    pub count: u8,
    pub soc: u8,
    /// Pressed while high (else low, with the SoC's pull-up).
    pub high: [bool; 3],
    pub of: [Key; 3],
    /// The key whose hold drops the battery latch, after this long.
    pub power: Option<usize>,
    pub off_ms: u32,
    /// The keys after the SoC's.
    pub polled: Polled,
    /// The PMIC's power key.
    pub pmic: Option<u8>,
}

/// Keys read by polling.
#[derive(Clone, Copy)]
pub enum Polled {
    #[cfg(any(board_keys = "gpio", board_keys = "none"))]
    None,
    /// Inputs of IO expanders.
    #[cfg(board_keys = "gpio-expander")]
    Expander(&'static [At]),
    /// A resistor ladder: the pad's millivolts while each is held, from and below.
    #[cfg(board_keys = "gpio-ladder")]
    Ladder(&'static [(u16, u16)]),
    /// A keypad's address and the cells (row, column) of the keys.
    #[cfg(board_keys = "gpio-keypad")]
    Keypad(u8, &'static [(u8, u8)]),
}

/// The I2S engine's parts and levels (`audio_codec`).
pub struct Audio {
    pub codec: Codec,
    pub mic: Mic,
    pub mic_port: MicPort,
    pub amp: Amp,
    pub mclk: Mclk,
    /// The captured frame: slots, the microphone's, the reference's.
    pub slots: (u8, u8, u8),
    /// The codec's DAC level, half decibels down.
    pub dac_att_half_db: u8,
    /// The microphone's gains: an ES8311's analog PGA, and the one the firmware switches, as
    /// it is and for a loud source.
    pub mic_pga_db: u8,
    pub mic_db: u8,
    pub mic_loud_db: u8,
    pub mic_settle_ms: u16,
}

/// The codec, at its address.
#[derive(Clone, Copy)]
pub enum Codec {
    #[cfg(board_codec = "none")]
    None,
    #[cfg(board_codec = "es8311")]
    Es8311(u8),
    /// The output pair the amplifier hangs on.
    #[cfg(board_codec = "es8388")]
    Es8388(u8, es8388::Output),
    #[cfg(board_codec = "es8389")]
    Es8389(u8),
    #[cfg(board_codec = "es8156")]
    Es8156(u8),
}

/// Who hears.
#[derive(Clone, Copy)]
pub enum Mic {
    /// (a board without the engine's audio)
    #[cfg(board_mic = "none")]
    None,
    #[cfg(board_mic = "codec")]
    Codec,
    /// Its address, the inputs (bit n = MIC n+1) of the microphones and of the speaker's signal,
    /// and that one's gain (dB).
    #[cfg(board_mic = "es7210")]
    Es7210(u8, u8, u8, u8),
    #[cfg(board_mic = "es7243e")]
    Es7243e(u8),
    /// A MEMS microphone, in the right slot (its L/R strap) or the left.
    #[cfg(board_mic = "i2s")]
    I2s { right: bool },
    #[cfg(board_mic = "pdm")]
    Pdm,
}

/// The microphone's I2S port.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MicPort {
    /// The codec's.
    #[cfg(board_mic_port = "codec")]
    Codec,
    #[cfg(board_mic_port = "own")]
    Own,
    /// The amplifier's: 32-bit slots both ways.
    #[cfg(board_mic_port = "speaker")]
    Speaker,
}

/// The amplifier.
#[derive(Clone, Copy)]
pub enum Amp {
    /// Switched by its line, or not at all.
    #[cfg(board_amp = "line")]
    Line,
    /// Set up over I2C.
    #[cfg(board_amp = "aw88298")]
    Aw88298(u8),
    /// (address, gain in half decibels)
    #[cfg(board_amp = "aw87559")]
    Aw87559(u8, u8),
}

/// The codecs' master clock.
#[derive(Clone, Copy)]
pub enum Mclk {
    /// The I2S's (or none is needed).
    #[cfg(board_mclk = "i2s")]
    I2s,
    /// The codec multiplies its BCLK.
    #[cfg(board_mclk = "bclk")]
    Bclk,
    /// A clock generator's address, output and crystal.
    #[cfg(board_mclk = "si5351")]
    Si5351(u8, u8, u32),
}

// ---------------------------------------------------------------------------------------------
// a shared image: pins and peripherals as numbers

/// No such pin.
#[cfg(shared)]
pub const NO_PIN: u8 = 0xff;

/// Where the parts are wired (GPIO numbers, [`NO_PIN`]; peripheral numbers).
#[cfg(shared)]
pub struct Wires {
    /// The PSRAM is an octal part.
    pub psram_octal: bool,
    /// The log and the console: UART0 with this receive pin, else USB-Serial-JTAG.
    pub uart_rx: u8,
    /// The SoC's power lines: the pin, its first level.
    pub lines: &'static [(u8, bool)],
    /// The lines the drivers switch.
    pub amp: LineAt,
    pub audio_supply: LineAt,
    pub vibration: LineAt,
    pub led: LineAt,
    pub latch: LineAt,
    pub screen_supply: LineAt,
    pub i2c: I2cWires,
    pub i2caux: I2cWires,
    /// The backlight's PWM pin.
    pub light: u8,
    /// The touch chip's interrupt, and its I2C bus where it has one to itself.
    pub touch_int: u8,
    pub touch_bus: I2cWires,
    pub keys: [u8; 3],
    pub knob: [u8; 2],
    /// The resistor ladder's pad.
    pub ladder: u8,
    /// The battery's pad behind a divider, and how many times the pad's voltage it has.
    pub battery: u8,
    pub battery_divider: u8,
    pub screen: ScreenWires,
    pub audio: I2sWires,
    /// The microphone's own port.
    pub mic: I2sWires,
    #[cfg(board_coprocessor = "esp32c6")]
    pub wifi: WifiWires,
}

/// The WiFi co-processor's SDIO lines and its enable.
#[cfg(all(shared, board_coprocessor = "esp32c6"))]
pub struct WifiWires {
    pub clk: u8,
    pub cmd: u8,
    pub data: [u8; 4],
    pub enable: u8,
}

/// A line by where it is: one of `Wires::lines` with the level that means "on", or on a part.
#[cfg(shared)]
#[derive(Clone, Copy)]
pub enum LineAt {
    None,
    Soc(u8, bool),
    Part(Remote),
}

/// An I2C bus (`khz` 0: the board has none).
#[cfg(shared)]
#[derive(Clone, Copy)]
pub struct I2cWires {
    pub port: u8,
    pub sda: u8,
    pub scl: u8,
    pub khz: u16,
}

#[cfg(shared)]
pub struct I2sWires {
    pub port: u8,
    pub mclk: u8,
    pub bclk: u8,
    pub ws: u8,
    pub dout: u8,
    pub din: u8,
}

/// The screen's bus, by its kind.
#[cfg(shared)]
pub enum ScreenWires {
    #[cfg(board_display = "dcs-spi")]
    Spi { port: u8, sclk: u8, mosi: u8, cs: u8, dc: u8 },
    #[cfg(board_display = "dcs-i80")]
    I80 { wr: u8, data: [u8; 8], cs: u8, dc: u8 },
    #[cfg(board_display = "dcs-qspi")]
    Qspi { port: u8, sclk: u8, data: [u8; 4], cs: u8 },
    /// An OLED's I2C bus: its own, or the board's.
    #[cfg(board_display = "ssd1306")]
    I2c { own: bool, bus: I2cWires },
    /// SCLK, MOSI, CS, D/C, reset, BUSY.
    #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
    Epd { port: u8, pins: [u8; 6] },
    /// SCLK, MOSI, CS, D/C, reset.
    #[cfg(board_display = "st7305")]
    Rlcd { port: u8, pins: [u8; 5] },
    #[cfg(board_display = "rgb")]
    Rgb {
        pclk: u8,
        de: u8,
        hsync: u8,
        vsync: u8,
        data: [u8; 16],
        /// CS, SCL, SDA of a set-up on SoC pins.
        setup: [u8; 3],
    },
    /// (the P4's one DSI host, on pins of its own)
    #[cfg(board_display = "dsi")]
    Dsi,
}
