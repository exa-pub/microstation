//! A board's descriptor, `boards/<id>/board.toml`: parsed, checked, and written out as Rust.
//!
//! Two halves (docs/decisions/board-descriptor.md): the *wiring* (`[chip]`, `[wiring]`: m5emu's
//! schema, [`format`]) says what the board is and knows nothing of MicroStation; `[station]`
//! holds the firmware's choices for it. [`Board::caps`] writes the `BoardCaps` the station sees,
//! [`Board::firmware`] the constants and macros the firmware's board runtime is built from,
//! [`Board::cfgs`] the cfg flags that pick its drivers.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde::Deserialize;

pub mod format;
pub mod list;

pub use format::{Chip, Meta};

// ------------------------------------------------------------------------------------------
// The board as the generator reads it (`format` makes it from the file)

/// A board: its wiring with the station's choices laid on it.
#[derive(Debug)]
pub struct Board {
    pub board: Meta,
    pub chip: Chip,
    /// The buses as the firmware runs them, the console's included.
    pub bus: BTreeMap<String, Bus>,
    /// GPIO number → the bus pins that share it (`"bus.pin"`).
    pub shared_pins: BTreeMap<String, Vec<String>>,
    pub part: BTreeMap<String, Part>,
    /// The named lines the firmware can switch.
    pub line: BTreeMap<String, Line>,
    /// SoC pins the board drives: (GPIO, what).
    pub driven: Vec<(u8, String)>,
    pub power: Power,
    pub screen: Option<Screen>,
    /// The status light of a board without a screen.
    pub light: Option<Light>,
    pub input: Input,
    pub audio: Audio,
    pub console: Console,
    pub station: Station,
    /// The wiring as written.
    pub wiring: format::Wiring,
}

/// A bus: its peripheral, clock and pins (name, GPIO, driven by the SoC).
#[derive(Debug)]
pub struct Bus {
    pub kind: String,
    pub port: Option<u8>,
    pub khz: Option<u32>,
    pub mhz: Option<u32>,
    pub pins: Vec<(&'static str, u8, bool)>,
}

impl Bus {
    fn pins(&self) -> Vec<(&'static str, u8, bool)> {
        self.pins.clone()
    }
}

/// A chip on the board.
#[derive(Debug)]
pub struct Part {
    /// m5emu's model (`axp192`, `es8311`); empty for a part the firmware has no model of.
    pub chip: String,
    pub bus: Option<String>,
    pub addr: Option<u8>,
    /// A second bus (a codec's I2S).
    pub i2s: Option<String>,
    /// m5emu's variant of the chip (an ES8388's output pair: `out1`, `out2`).
    pub variant: Option<String>,
    /// The pin an I2S part's data comes to the SoC on (a DSP's microphone link).
    pub din: Option<u8>,
    /// The slot an I2S part answers or plays in (`left`, `right`, `mix`).
    pub channel: Option<String>,
    pub cs: Option<u8>,
    pub dc: Option<u8>,
    pub reset: Option<LineRef>,
    pub int: Option<LineRef>,
    pub busy: Option<LineRef>,
    pub supply: Option<LineRef>,
    pub enable: Option<LineRef>,
    pub backlight: Option<LineRef>,
    /// The switched supply the chip answers on I2C behind: never switched off.
    pub bus_power: Option<LineRef>,
    /// An ADC's inputs MIC1.. in order: `mic`, `ref` (the speaker's signal) or `none`.
    pub inputs: Vec<String>,
}

/// A part's line: a named line, a SoC pin of its own, or one the firmware cannot switch.
#[derive(Debug)]
pub enum LineRef {
    Named(String),
    Pin(PinLine),
    Unusable(String),
}

#[derive(Debug)]
pub struct PinLine {
    pub pin: u8,
    pub high: bool,
    pub pull_up: bool,
}

/// A named line: a GPIO of the SoC (`pin`) or a pin of a part (`at = "part.pin"`).
#[derive(Debug)]
pub struct Line {
    pub pin: Option<u8>,
    pub at: Option<String>,
    /// The level that asserts it.
    pub high: bool,
    /// A regulated rail's range in millivolts (a backlight).
    pub mv: Option<[u16; 2]>,
}

impl Line {
    fn active_high(&self) -> bool {
        self.high
    }
}

#[derive(Debug, Default)]
pub struct Power {
    pub pmic: Option<String>,
    pub keep_on: Vec<String>,
    pub latch: Option<String>,
    /// The key whose hold drops the latch, and for how long.
    pub off_key: Option<String>,
    pub off_ms: Option<u32>,
    pub battery: Option<Battery>,
    pub up: Vec<PowerStep>,
}

#[derive(Debug)]
pub enum Battery {
    /// A part measures it (a PMIC).
    Part(String),
    /// An ADC pin behind a divider.
    Adc { adc: u8, divider: u32 },
}

/// One step of the power-up sequence.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum PowerStep {
    Write {
        part: String,
        reg: u8,
        write: u8,
    },
    Modify {
        part: String,
        reg: u8,
        clear: u8,
        set: u8,
    },
    Line {
        line: String,
        on: bool,
    },
    Delay {
        delay_ms: u32,
    },
}

#[derive(Debug)]
pub struct Screen {
    pub part: String,
    pub pixels: [u16; 2],
    pub color: String,
    pub refresh: String,
    /// The named line of the screen part's backlight.
    pub backlight: Option<String>,
    /// No backlight: the panel's own brightness (WRDISBV, an AMOLED's luminance).
    pub panel_brightness: bool,
    pub corner_radius: u16,
    /// A DCS panel: the picture's first column and row in the controller's RAM.
    pub offset: [u16; 2],
    /// A DCS panel's mounting (MADCTL MV, MX, MY) and colour filter order (BGR).
    pub swap_xy: bool,
    pub mirror_x: bool,
    pub mirror_y: bool,
    pub bgr: bool,
    /// INVON: normally-black (IPS) glass.
    pub invert: bool,
    /// A quad SPI panel's set-up table, and another for a glass RDDID tells (an RGB panel's
    /// table too).
    pub table: Option<String>,
    pub rddid: Option<Rddid>,
    /// An RGB panel: its timing, COLMOD's bits, bounce buffer lines, and the 3-wire bus its
    /// controller is set up on (none: strapped).
    pub timing: Option<String>,
    pub colmod: u8,
    pub bounce_lines: u16,
    pub setup: Option<Setup>,
    /// A MIPI-DSI panel's lane bit rate (Mbps).
    pub lane_mbps: Option<u16>,
    /// An OLED's contrast.
    pub contrast: u8,
    /// An e-paper's picture on the glass (degrees), and glass pixels per picture pixel.
    pub rotation: u16,
    pub scale: u16,
}

/// The 3-wire set-up bus of an RGB panel's controller.
#[derive(Debug)]
pub struct Setup {
    pub cs: SetupLine,
    pub scl: SetupLine,
    pub sda: SetupLine,
}

/// A 3-wire line: a SoC pin, or an expander's pin (`part.pN`).
#[derive(Debug, Clone, PartialEq)]
pub enum SetupLine {
    Soc(u8),
    At(String),
}

/// The status light: a strip of addressable LEDs, or a plain LED on a named line.
#[derive(Debug)]
pub enum Light {
    Strip {
        id: String,
        pin: u8,
        leds: u16,
        /// `ws2812` or `sk6812`.
        chip: String,
    },
    Line(String),
}

/// The set-up table of a glass that RDDID tells (the Waveshare ST77916 boards).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rddid {
    /// RDDID's four bytes (the first a dummy).
    pub id: [u8; 4],
    pub table: String,
}

#[derive(Debug, Default)]
pub struct Input {
    pub touch: Option<String>,
    /// The touch chip's range in its own axes (default: the screen's).
    pub touch_area: Option<[u16; 2]>,
    /// From the chip's axes to the screen's: mirror, then swap, then scale to `touch_size`
    /// (default: the area, swapped).
    pub touch_mirror_x: bool,
    pub touch_mirror_y: bool,
    pub touch_swap_xy: bool,
    pub touch_size: Option<[u16; 2]>,
    pub touch_keys: Vec<String>,
    /// The keys the UI reads (A, B, C; with a knob its push), on SoC pins.
    pub keys: Vec<Key>,
    /// A rotary encoder: its key id and contacts (A, B).
    pub knob: Option<(String, [u8; 2])>,
}

#[derive(Debug)]
pub struct Key {
    pub id: String,
    /// A SoC pin, an IO expander's input (`part.pN`, read by polling) or a resistor ladder's
    /// pad and the pad's voltage while the key is held (read by polling).
    pub pin: Option<u8>,
    pub at: Option<String>,
    pub ladder: Option<(u8, f32)>,
    /// A keypad part's key: the part, its [row, column] (read by polling).
    pub keypad: Option<(String, [u8; 2])>,
    /// The PMIC's power key (`"pmic"` in `[station.input] keys`): its clicks, read by polling.
    pub pmic: bool,
    /// Driven high while held (else: to ground, with the SoC's pull-up).
    pub high: bool,
}

#[derive(Debug, Default)]
pub struct Audio {
    pub codec: Option<String>,
    pub mic: Option<String>,
    pub speaker: Option<String>,
    /// `full` or `half`.
    pub duplex: Option<String>,
    /// `codec-internal`, `board-loopback`, `dsp`, `software-only` or `none`.
    pub echo_ref: Option<String>,
    /// TDM: slots per captured frame (none: a stereo pair).
    pub tdm: Option<u8>,
    /// A board-loopback reference: the captured frame's slots of the microphone and the
    /// speaker's signal.
    pub mic_slot: Option<u8>,
    pub ref_slot: Option<u8>,
    /// The codecs' MCLK from a clock generator's output (`"clock.clk1"`), and its crystal.
    pub mclk: Option<String>,
    pub mclk_xtal_hz: Option<u32>,
}

#[derive(Debug, Default)]
pub struct Console {
    pub uart: Option<String>,
    pub usb: Option<String>,
}

/// MicroStation's choices for the board.
#[derive(Debug)]
pub struct Station {
    pub id: String,
    pub name: String,
    pub mic_rates: Vec<u32>,
    pub speaker_rates: Vec<u32>,
    /// The UI profile, where the screen's and the input's class do not say it.
    pub ui: Option<String>,
    pub codec: Option<CodecTuning>,
    pub adc: Option<AdcTuning>,
}

/// The I2S engine's rate and levels (also without a codec chip).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodecTuning {
    pub rate: u32,
    /// The microphone's own port's rate where it differs (a voice DSP's 16 kHz beside its
    /// 48 kHz playback).
    pub mic_rate: Option<u32>,
    /// The codec's DAC attenuation (none without a codec).
    #[serde(default)]
    pub dac_att_half_db: u8,
    /// The microphone's gains (absent when an ADC takes the microphones): the ES8311's analog
    /// PGA, and the gain the firmware switches for a loud source (the ES8311's digital gain,
    /// the ES8388's and the ES8389's PGA, an I2S or PDM microphone's scaling).
    pub mic_pga_db: Option<u8>,
    pub mic_adc_db: Option<u8>,
    pub mic_adc_loud_db: Option<u8>,
    pub mic_settle_ms: u32,
    /// An analog amplifier's gain set over I2C (an AW87559), half decibels.
    pub amp_gain_half_db: Option<u8>,
}

/// A microphone ADC's gains (dB): the microphone's, for a loud source (the sound modem), and
/// the speaker's signal on a reference input.
#[derive(Debug)]
pub struct AdcTuning {
    pub mic_db: u8,
    pub mic_loud_db: u8,
    pub ref_db: u8,
}

// ------------------------------------------------------------------------------------------
// What the generator knows about chips

/// What a chip is for: the caps are derived from which kinds a board has.
fn chip_kind(chip: &str) -> Option<&'static str> {
    if dcs_table(chip).is_some()
        || qspi_chip(chip).is_some()
        || rgb_chip(chip).is_some()
        || dsi_chip(chip).is_some()
    {
        return Some("display");
    }
    if touch_driver(chip).is_some() {
        return Some("touch");
    }
    Some(match chip {
        "axp192" | "axp2101" | "tg28" | "m5pm1" => "pmic",
        "tca9554" | "pca9554" | "pca9557" | "tca9555" | "tca9535" | "xl9555" | "xl9535"
        | "ch32v003" | "ch32v006" | "aw9523b" | "pi4ioe5v6408" | "m5ioe1" => "expander",
        "lp5562" => "led",
        "si5351" => "clock",
        "ssd1306" | "sh1106" | "st7305" => "display",
        c if epd_spec(c).is_some() => "display",
        "bm8563" | "pcf8563" | "pcf85063a" => "rtc",
        "bmi270" | "mpu6886" | "icm_42607_p" | "qmi8658" => "imu",
        "es8311" | "es8388" | "es8389" | "es8156" => "codec",
        "es7210" | "es7243e" => "adc",
        "xu316" | "xvf3800" => "dsp",
        "tlv320aic3204" | "tlv320aic3104" | "pcm5122" => "dac",
        "ns4168" | "ns4150b" | "sc8002b" | "max98357a" | "i2s_amp" | "pcm5100a" | "pcm5101a"
        | "pcm5102a" | "aw8737a" | "aw88298" | "aw87559" | "tas2780" | "tpa6211a1" => "amp",
        "inmp441" | "ics_43434" | "msm261s4030h0r" | "sph0645lm4h_b" | "i2s_mic" => "i2s-mic",
        "microphone" | "pdm_mic" | "mp34dt05_a" | "msm261d4030h1cpm" | "msm261dhp006"
        | "spm1423" => "pdm-mic",
        "shtc3" => "env",
        "ina3221" => "monitor",
        "eta6098" => "charger",
        "sdcard" => "sd",
        _ => return None,
    })
}

/// A MIPI-DCS panel controller: its set-up table in `dcs_spi::init`.
fn dcs_table(chip: &str) -> Option<&'static str> {
    Some(match chip {
        "ili9341" => "ILI9341",
        "ili9342c" => "ILI9342C",
        "st7789" | "st7789v2" | "st7789p3" => "ST7789",
        "st7796" => "ST7796",
        "st7735s" => "ST7735S",
        "gc9107" => "GC9107",
        "gc9309na" => "GC9309NA",
        "nv3023" => "NV3023",
        "nv3030b" => "NV3030B",
        "jd9853" => "JD9853",
        "gc9a01" => "GC9A01",
        "gc9d01n" => "GC9D01N",
        _ => return None,
    })
}

/// A MIPI-DCS controller on quad SPI: its interface rules in `dcs_qspi::chip` and its default
/// set-up table in `dcs_qspi::init` (none: the board names one).
fn qspi_chip(chip: &str) -> Option<(&'static str, Option<&'static str>)> {
    Some(match chip {
        "st77916" => ("ST77916", Some("ST77916")),
        "co5300" => ("CO5300", Some("CO5300")),
        "sh8601" => ("SH8601", Some("SH8601")),
        "spd2010" => ("SPD2010", Some("SPD2010")),
        "axs15231b" => ("AXS15231B", None),
        "st77922" => ("ST77922", Some("ST77922")),
        _ => return None,
    })
}

/// An RGB-interface panel controller: its `rgb_panel::Controller` and default set-up table
/// in `rgb_panel::init` (none: strapped, no set-up).
pub fn rgb_chip(chip: &str) -> Option<(&'static str, Option<&'static str>)> {
    Some(match chip {
        "st7701s" => ("St7701s", Some("ST7701S")),
        "gc9503" => ("Gc9503", Some("GC9503")),
        "st7262" => ("St7262", None),
        _ => return None,
    })
}

/// A MIPI-DSI panel controller: its `dsi_panel::Controller`, and the default set-up table
/// (`dsi_panel::init`) and stream (`dsi_panel::timing`) where one glass is all there is.
pub fn dsi_chip(chip: &str) -> Option<(&'static str, Option<(&'static str, &'static str)>)> {
    Some(match chip {
        "ek79007" => ("Ek79007", Some(("EK79007", "EK79007_1024X600"))),
        "ili9881c" => ("Ili9881c", None),
        "jd9365" => ("Jd9365", None),
        // (on a `dsi` bus: the RGB-interface ST7701S is `rgb_chip`'s)
        "st7701s" | "st7701" => ("St7701", None),
        "hx8394" => ("Hx8394", None),
        "st7102" => ("St7102", Some(("ST7102_COREP4X", "ST7102_480X480"))),
        _ => return None,
    })
}

/// A touch chip: the firmware's module for it (`board_touch`).
fn touch_driver(chip: &str) -> Option<&'static str> {
    Some(match chip {
        "ft6336u" | "ft6206" | "ft6236" | "ft5x06" | "ft5336" | "ft3168" | "ft6146" => "ft6336u",
        "cst816" | "cst816s" | "cst816t" | "cst816d" | "cst820" => "cst816",
        "gt911" | "gt1151" => "gt911",
        "tt21100" => "tt21100",
        "spd2010" => "spd2010",
        "cst9217" | "cst9220" => "cst92xx",
        "cst3530" => "cst3530",
        // (the touch sides of these display controllers)
        "axs15231b" => "axs15231b",
        "st77922" => "st77922",
        _ => return None,
    })
}

/// An e-paper controller: its `ssd16xx` constructor (`Spec::<name>`), or `ssd2683` (a driver of
/// its own). m5emu's `ssd16xx` (the Maza AI's unnamed part) is the SSD1608 class.
fn epd_spec(chip: &str) -> Option<&'static str> {
    Some(match chip {
        "ssd1681" => "ssd1681",
        "ssd1677" => "ssd1677",
        "ssd1608" | "ssd16xx" => "ssd1608",
        "ssd2683" => "ssd2683",
        _ => return None,
    })
}

/// A display controller without a backlight: its brightness is the panel's own (WRDISBV).
fn emissive(chip: &str) -> bool {
    matches!(chip, "co5300" | "sh8601")
}

/// A chip that lines can sit on (`at = "part.pin"`): the firmware's code for it
/// (`board_lines_on`).
fn line_host(chip: &str) -> Option<&'static str> {
    Some(match chip {
        "axp192" => "axp192",
        "axp2101" | "tg28" => "axp2101",
        "tca9554" | "pca9554" | "pca9557" => "tca9554",
        "tca9555" | "tca9535" | "xl9555" | "xl9535" => "tca9555",
        "ch32v003" | "ch32v006" => "ch32v003",
        "aw9523b" => "aw9523b",
        "pi4ioe5v6408" => "pi4ioe5v6408",
        "m5ioe1" => "m5ioe1",
        "m5pm1" => "m5pm1",
        "lp5562" => "lp5562",
        "waveshare_dsi_mcu" => "waveshare_dsi_mcu",
        _ => return None,
    })
}

/// An amplifier set up over I2C (`board_amp`): the engine switches it, not a line.
fn i2c_amp(chip: &str) -> bool {
    matches!(chip, "aw88298" | "aw87559" | "tas2780")
}

/// The SoC's GPIOs: (highest, reserved for flash and PSRAM, input only).
fn soc_pins(chip: &Chip) -> Result<(u8, Vec<u8>, Vec<u8>), String> {
    Ok(match chip.soc.as_str() {
        "esp32" => (39, (6..=11).collect(), (34..=39).collect()),
        "esp32s3" => {
            let top = if chip.psram.as_deref() == Some("octal") {
                37
            } else {
                32
            };
            (48, (26..=top).collect(), vec![])
        }
        // (the flash and the in-package PSRAM have pins of their own)
        "esp32p4" => (54, vec![], vec![]),
        other => return Err(format!("chip.soc {other:?}: esp32, esp32s3 or esp32p4")),
    })
}

/// The cfg flags the firmware is compiled with, and the values each can take.
pub const CFG_VALUES: &[(&str, &[&str])] = &[
    ("board_soc", &["esp32", "esp32s3", "esp32p4"]),
    ("board_display", &["dcs-spi", "dcs-qspi", "dcs-i80", "rgb", "dsi", "ssd16xx", "ssd2683", "ssd1306", "st7305", "light"]),
    // an e-paper's picture doubled on the glass; its supply on a SoC pin
    ("board_screen_scale", &["2"]),
    ("board_screen_supply", &["gpio"]),
    // an RGB panel's 3-wire set-up: on SoC pins or on a TCA9554's
    ("board_panel_setup", &["gpio", "tca9554"]),
    // a headless board's status light: addressable LEDs, or a plain LED on a line
    ("board_light", &["ws2812", "line"]),
    ("board_screen_cs", &["none"]),
    ("board_backlight", &["pmic-mv", "pwm", "expander-pwm", "line", "panel"]),
    (
        "board_touch",
        &["ft6336u", "cst816", "gt911", "tt21100", "spd2010", "cst92xx", "axs15231b", "st77922", "cst3530"],
    ),
    ("board_touch_int", &["gpio"]),
    // the touch chip on an I2C bus of its own
    ("board_touch_bus", &["own"]),
    // the OLED on an I2C bus of its own
    ("board_screen_bus", &["own"]),
    ("board_keys", &["gpio", "gpio-expander", "gpio-ladder", "gpio-keypad"]),
    // the input device: a touch panel, keys (and a knob), or both
    ("board_input", &["touch", "keys", "both"]),
    ("board_knob", &["gpio"]),
    ("board_pmic", &["axp192", "axp2101", "m5pm1"]),
    // the power key on the PMIC is a key the UI reads
    ("board_pmic_key", &["m5pm1"]),
    (
        "board_lines_on",
        &[
            "axp192", "axp2101", "m5pm1", "tca9554", "tca9555", "ch32v003", "aw9523b",
            "pi4ioe5v6408", "m5ioe1", "lp5562", "waveshare_dsi_mcu",
        ],
    ),
    // a second I2C bus with parts lines sit on (the AtomS3R's own, beside its base's)
    ("board_i2c_aux", &["lines"]),
    ("board_rtc", &["bm8563", "pcf85063a"]),
    // the ESP32's PDM microphone and I2S amplifier, or the S3's I2S engine (codec or not)
    ("board_audio", &["pdm-i2s", "codec"]),
    ("board_codec", &["es8311", "es8388", "es8389", "es8156", "dsp"]),
    // the codec's clock from BCLK: its I2S has no MCLK
    ("board_codec_clock", &["bclk"]),
    ("board_adc", &["es7210", "es7243e"]),
    // an amplifier set up over I2C: on I2S (AW88298), or after the codec (AW87559)
    ("board_amp", &["aw88298", "aw87559", "tas2780"]),
    // a voice DSP in front of the microphones (`board_codec = "dsp"`): its chip, its control
    // bus where not I2C, the DAC behind it the board sets up, the DSP the I2S clock master
    ("board_dsp", &["xu316", "xvf3800"]),
    ("board_dsp_bus", &["spi"]),
    ("board_dac", &["tlv320aic3204", "tlv320aic3104", "pcm5122"]),
    ("board_i2s_slave", &["dsp"]),
    // the codecs' MCLK from a clock generator on the I2C bus
    ("board_mclk", &["si5351"]),
    // a microphone without a control bus on the engine: I2S MEMS or PDM
    ("board_mic", &["i2s", "pdm"]),
    // the microphone on an I2S port of its own, or an I2S microphone on the speaker's (32-bit
    // slots both ways)
    ("board_mic_port", &["own", "speaker"]),
    ("board_i2c", &["none"]),
    ("board_battery", &["pmic", "adc"]),
    ("board_console", &["uart", "usb-serial-jtag"]),
    // the WiFi: a co-processor on SDIO (`[wiring] coprocessor`, its lines the bus `wifi`)
    ("board_coprocessor", &["esp32c6"]),
    ("ui_profile", &["touch-rect", "epaper", "compact", "round", "oled", "headless"]),
];

// ------------------------------------------------------------------------------------------
// Reading and checking

impl Board {
    pub fn load(path: &Path) -> Result<Board, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Board::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Board, String> {
        let f: format::File = toml::from_str(text).map_err(|e| e.to_string())?;
        let b = f.into_board()?;
        b.check()?;
        Ok(b)
    }

    fn part_of_kind(&self, kind: &str) -> Option<(&String, &Part)> {
        self.part
            .iter()
            .find(|(_, p)| chip_kind(&p.chip) == Some(kind))
    }

    fn line_named(&self, name: &str) -> Result<&Line, String> {
        self.line
            .get(name)
            .ok_or_else(|| format!("no line {name:?}"))
    }

    /// The part a line sits on (`at = "part.pin"`) and the pin's name there.
    fn line_at<'a>(&'a self, line: &'a Line) -> Option<(&'a Part, &'a str)> {
        let (part, pin) = line.at.as_deref()?.split_once('.')?;
        Some((self.part.get(part)?, pin))
    }

    /// Every SoC pin with its user and whether the SoC drives it.
    fn soc_pin_users(&self) -> Vec<(u8, String, bool)> {
        let mut out = Vec::new();
        for (name, bus) in &self.bus {
            for (pin, gpio, drives) in bus.pins() {
                out.push((gpio, format!("{name}.{pin}"), drives));
            }
        }
        for (name, part) in &self.part {
            for (pin, gpio) in [("cs", part.cs), ("dc", part.dc)] {
                if let Some(g) = gpio {
                    out.push((g, format!("{name}.{pin}"), true));
                }
            }
            for (pin, r, drives) in [
                ("reset", &part.reset, true),
                ("int", &part.int, false),
                ("busy", &part.busy, false),
                ("supply", &part.supply, true),
                ("enable", &part.enable, true),
            ] {
                if let Some(LineRef::Pin(p)) = r {
                    out.push((p.pin, format!("{name}.{pin}"), drives));
                }
            }
        }
        for (name, line) in &self.line {
            if let Some(p) = line.pin {
                out.push((p, format!("line.{name}"), true));
            }
        }
        for key in &self.input.keys {
            if let Some(pin) = key.pin {
                out.push((pin, format!("key.{}", key.id), false));
            }
        }
        if let Some(pad) = self.ladder_pad() {
            out.push((pad, "ladder".into(), false));
        }
        if let Some((id, [a, b])) = &self.input.knob {
            out.push((*a, format!("key.{id}.a"), false));
            out.push((*b, format!("key.{id}.b"), false));
        }
        if let Some(b) = &self.wiring.battery {
            out.push((b.pin, "battery".into(), false));
        }
        for (gpio, what) in &self.driven {
            out.push((*gpio, format!("input.{what}"), false));
        }
        if let Some(setup) = self.screen.as_ref().and_then(|s| s.setup.as_ref()) {
            for (name, l) in [("cs", &setup.cs), ("scl", &setup.scl), ("sda", &setup.sda)] {
                if let SetupLine::Soc(g) = l {
                    out.push((*g, format!("screen.setup_{name}"), true));
                }
            }
        }
        if let Some(Light::Strip { id, pin, .. }) = &self.light {
            out.push((*pin, format!("strip.{id}"), true));
        }
        if let Some(c) = &self.wiring.coprocessor {
            out.push((c.enable, "coprocessor.enable".into(), true));
        }
        out
    }

    fn check(&self) -> Result<(), String> {
        let (top, reserved, input_only) = soc_pins(&self.chip)?;
        // ---- pins: on the chip, not its flash's, driven only where it can, used once
        let users = self.soc_pin_users();
        if self.wiring.coprocessor.is_some()
            && !self.bus.get("wifi").is_some_and(|b| b.kind == "sdmmc" && b.pins.len() == 6)
        {
            return Err("coprocessor: its SDIO lines are a 4-bit sdmmc bus named wifi".into());
        }
        let mut seen: BTreeMap<u8, Vec<String>> = BTreeMap::new();
        for (gpio, user, drives) in &users {
            if *gpio > top || reserved.contains(gpio) {
                return Err(format!(
                    "{user}: GPIO{gpio} is not usable on a {}",
                    self.chip.soc
                ));
            }
            if *drives && input_only.contains(gpio) {
                return Err(format!("{user}: GPIO{gpio} is input only"));
            }
            seen.entry(*gpio).or_default().push(user.clone());
        }
        for (gpio, users) in &seen {
            if users.len() > 1 {
                let mut shared = self
                    .shared_pins
                    .get(&gpio.to_string())
                    .cloned()
                    .unwrap_or_default();
                let mut users = users.clone();
                shared.sort();
                users.sort();
                if shared != users {
                    return Err(format!(
                        "GPIO{gpio} used by {users:?}"
                    ));
                }
            }
        }
        // ---- names resolve, chips are known, one address per bus
        let mut addrs: BTreeMap<(&str, u8), &str> = BTreeMap::new();
        for (name, part) in &self.part {
            for bus in [&part.bus, &part.i2s].into_iter().flatten() {
                if !self.bus.contains_key(bus) {
                    return Err(format!("part.{name}: no bus {bus:?}"));
                }
            }
            if let (Some(bus), Some(addr)) = (&part.bus, part.addr) {
                if let Some(other) = addrs.insert((bus, addr), name) {
                    return Err(format!("{bus}: {other} and {name} both at {addr:#04x}"));
                }
            }
            for r in [
                &part.reset,
                &part.int,
                &part.busy,
                &part.supply,
                &part.enable,
            ]
            .into_iter()
            .flatten()
            {
                if let LineRef::Named(n) = r {
                    self.line_named(n)
                        .map_err(|e| format!("part.{name}: {e}"))?;
                }
            }
        }
        for (name, line) in &self.line {
            match (line.pin, &line.at) {
                (Some(_), None) => {}
                (None, Some(at)) => {
                    let (part, _) = self
                        .line_at(line)
                        .ok_or_else(|| format!("line.{name}: {:?} is not part.pin", line.at))?;
                    // (a PMIC's lines go through the PMIC's register code)
                    if chip_kind(&part.chip) == Some("pmic")
                        && self.power.pmic.as_deref() != at.split_once('.').map(|(p, _)| p)
                    {
                        return Err(format!("line.{name}: on a PMIC that is not power.pmic"));
                    }
                }
                _ => return Err(format!("line.{name}: either pin or at")),
            }
        }
        for step in &self.power.up {
            match step {
                PowerStep::Write { part, .. } | PowerStep::Modify { part, .. } => {
                    if self.power.pmic.as_ref() != Some(part) {
                        return Err(format!(
                            "power.up: register steps go to the pmic, not {part:?}"
                        ));
                    }
                }
                PowerStep::Line { line, .. } => {
                    self.line_named(line)
                        .map_err(|e| format!("power.up: {e}"))?;
                }
                PowerStep::Delay { .. } => {}
            }
        }
        // a supply a chip answers on I2C behind stays on: `up` switches it on, never off
        for name in self.bus_power_lines() {
            let steps: Vec<bool> = self
                .power
                .up
                .iter()
                .filter_map(|s| match s {
                    PowerStep::Line { line, on } if line == name => Some(*on),
                    _ => None,
                })
                .collect();
            if steps != [true] {
                return Err(format!(
                    "power.up: {name:?} feeds a chip's I2C side (bus_power): switch it on once, never off"
                ));
            }
        }
        for p in [
            &self.power.pmic,
            &self.input.touch,
            &self.audio.codec,
            &self.audio.mic,
            &self.audio.speaker,
        ]
        .into_iter()
        .flatten()
        {
            if !self.part.contains_key(p) {
                return Err(format!("no part {p:?}"));
            }
        }
        if let Some(s) = &self.screen {
            let Some(part) = self.part.get(&s.part) else {
                return Err(format!("screen: no part {:?}", s.part));
            };
            // (the runtime's ADC battery is the e-paper's power: no backlight, the keys' LED)
            if (s.backlight.is_some() || s.panel_brightness)
                && matches!(self.power.battery, Some(Battery::Adc { .. }))
            {
                return Err("station.power.battery: an ADC battery with a backlight is not supported yet".into());
            }
            if s.panel_brightness && (!emissive(&part.chip) || s.backlight.is_some()) {
                return Err(format!(
                    "station.screen.backlight: \"panel\" is an AMOLED's (co5300, sh8601) without a backlight line, not a {:?}'s",
                    part.chip
                ));
            }
            // a DCS panel without a chip select (tied active, or held by a line): alone on its bus
            if dcs_table(&part.chip).is_some() && part.cs.is_none() {
                if let Some((other, _)) = self
                    .part
                    .iter()
                    .find(|(n, p)| *n != &s.part && p.bus.is_some() && p.bus == part.bus)
                {
                    return Err(format!("screen: no chip select, but {other:?} shares its bus"));
                }
            }
        }
        if self.light.is_some() && self.screen.is_some() {
            return Err("station.light: the status light of a board without a screen".into());
        }
        if let Some(s) = &self.screen {
            let part = &self.part[&s.part];
            if matches!(part.chip.as_str(), "ssd1306" | "sh1106")
                && !part.bus.as_ref().and_then(|b| self.bus.get(b)).is_some_and(|b| b.kind == "i2c")
            {
                return Err("screen: an OLED on an I2C bus".into());
            }
            let epd = epd_spec(&part.chip).is_some();
            if (s.rotation != 0 || s.scale != 1) && !epd {
                return Err("station.screen: rotation and scale are an e-paper's".into());
            }
            if !matches!(s.rotation, 0 | 90 | 180 | 270) || !matches!(s.scale, 1 | 2) {
                return Err("station.screen: rotation 0, 90, 180 or 270; scale 1 or 2".into());
            }
            if epd || part.chip == "st7305" {
                if part.cs.is_none() || part.dc.is_none() || !matches!(part.reset, Some(LineRef::Pin(_))) {
                    return Err(format!("screen: the {}'s cs, dc and reset on SoC pins", part.chip));
                }
                if epd && !matches!(part.busy, Some(LineRef::Pin(_))) {
                    return Err(format!("screen: the {}'s busy on a SoC pin", part.chip));
                }
                if part.supply.is_some() && self.screen_supply().is_none() {
                    return Err("screen: an e-paper's supply on a named SoC line".into());
                }
            }
        }
        match (&self.power.off_key, self.power.off_ms, &self.power.latch) {
            (None, None, _) => {}
            (Some(k), Some(_), Some(_)) => {
                if !self.input.keys.iter().any(|key| &key.id == k) {
                    return Err(format!("station.power.off_key: {k:?} is not a key the UI reads"));
                }
            }
            _ => return Err("station.power: off_key and off_ms drop a latch: all three".into()),
        }
        if self.input.keys.len() > 3 {
            return Err("station.input.keys: at most three".into());
        }
        if self.input.knob.is_some() && self.input.keys.len() > 1 {
            return Err("station.input.keys: with a knob, one key (its push)".into());
        }
        if self.input.keys.iter().rev().skip(1).any(|k| k.pmic) {
            return Err("station.input.keys: \"pmic\" (the PMIC's power key) last".into());
        }
        if self.input.keys.windows(2).any(|w| w[0].pin.is_none() && w[1].pin.is_some()) {
            return Err("station.input.keys: the keys on SoC pins first, then an expander's or a ladder's".into());
        }
        // ---- keys on a resistor ladder: one pad, on ADC1, the ADC not the battery's
        let pads: std::collections::BTreeSet<u8> =
            self.input.keys.iter().filter_map(|k| k.ladder.map(|l| l.0)).collect();
        if !pads.is_empty() {
            if pads.len() > 1 {
                return Err("station.input.keys: keys on one ladder (a second pad is not read)".into());
            }
            if self.input.keys.iter().any(|k| k.at.is_some()) {
                return Err("station.input.keys: keys on an expander and on a ladder at once".into());
            }
            if matches!(self.power.battery, Some(Battery::Adc { .. })) {
                return Err("station.input.keys: a ladder and an ADC battery at once".into());
            }
            self.ladder_windows()?;
        }
        // ---- keys of a keypad: one, a T-Keyboard on the board's I2C bus, after the SoC's keys
        let pads: std::collections::BTreeSet<&str> =
            self.input.keys.iter().filter_map(|k| k.keypad.as_ref().map(|p| p.0.as_str())).collect();
        if let Some(pad) = pads.first() {
            if pads.len() > 1 || self.input.keys.iter().any(|k| k.at.is_some() || k.ladder.is_some()) {
                return Err("station.input.keys: keys of one keypad, not with an expander's or a ladder's".into());
            }
            let part = self.part.get(*pad).ok_or_else(|| format!("wiring.key: no part {pad:?} for its keypad"))?;
            if part.chip != "t_keyboard" || part.bus.as_ref() != self.main_i2c() {
                return Err("station.input.keys: a keypad is a T-Keyboard on the board's I2C bus".into());
            }
        }
        // ---- the id names update packages: at most 16 of [a-z0-9_-] (fwupdate's `BoardId`)
        let id = &self.station.id;
        if id.is_empty()
            || id.len() > 16
            || !id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
        {
            return Err(format!("station.id {id:?}: at most 16 of a-z, 0-9, - and _"));
        }
        // ---- I2C buses: the board's (named `i2c`, else the one its audio parts are on), the
        // touch chip's own, one more for parts with lines (an LED driver); others hold only parts
        // the firmware leaves alone (a camera's SCCB)
        let (main, touch_bus, screen_bus) = (self.main_i2c(), self.touch_bus(), self.oled_bus());
        for (name, bus) in &self.bus {
            if bus.kind != "i2c" || Some(name) == main || Some(name) == touch_bus || Some(name) == screen_bus {
                continue;
            }
            let roles = [
                &self.power.pmic,
                &self.input.touch,
                &self.audio.codec,
                &self.audio.mic,
                &self.audio.speaker,
            ];
            for (pname, p) in self.part.iter().filter(|(_, p)| p.bus.as_ref() == Some(name)) {
                let role = roles.iter().any(|r| r.as_ref() == Some(pname));
                if role || matches!(chip_kind(&p.chip), Some("rtc" | "display" | "touch" | "clock")) {
                    return Err(format!(
                        "part.{pname}: bus.{name} is for parts with lines (an LED driver, an expander): the touch chip's or the OLED's own bus holds only it"
                    ));
                }
            }
            let lines = self.part.values().any(|p| p.bus.as_ref() == Some(name) && line_host(&p.chip).is_some());
            if lines && Some(name) != self.aux_i2c() {
                return Err(format!("bus.{name}: a third I2C bus with parts with lines"));
            }
            for k in &self.input.keys {
                let on = k.at.as_ref().and_then(|a| self.part.get(a.split_once('.')?.0));
                if on.is_some_and(|p| p.bus.as_ref() == Some(name)) {
                    return Err(format!("key {}: on an expander of bus.{name} (keys are read on the board's I2C bus)", k.id));
                }
            }
        }
        // ---- one bus per peripheral
        let mut ports: BTreeMap<(&str, u8), &String> = BTreeMap::new();
        // (an I2C bus the firmware does not run takes no port)
        let runs = |n: &String| [self.main_i2c(), self.touch_bus(), self.aux_i2c()].contains(&Some(n));
        for (name, bus) in &self.bus {
            if bus.kind == "i2c" && !runs(name) {
                continue;
            }
            if matches!(bus.kind.as_str(), "i2c" | "spi" | "i2s") {
                let port = bus.port.unwrap_or(0);
                if let Some(other) = ports.insert((bus.kind.as_str(), port), name) {
                    return Err(format!(
                        "bus.{name}: {} port {port} runs bus.{other} (station.bus.{name}.port)",
                        bus.kind
                    ));
                }
            }
        }
        // ---- an ADC's inputs, and the slots of a board-loopback reference among them
        for (name, part) in &self.part {
            if part.inputs.is_empty() {
                continue;
            }
            let most = match part.chip.as_str() {
                "es7210" => 4,
                "es7243e" | "es8388" => 2,
                _ => 0,
            };
            if part.inputs.len() > most {
                return Err(format!(
                    "part.{name}: echo_inputs, station.adc.mic_inputs: MIC1..MIC4 of an es7210, AIN1..AIN2 of an es7243e, the left and right ADC of an es8388"
                ));
            }
            if self.audio.mic.as_ref() == Some(name) && self.audio.echo_ref.as_deref() == Some("board-loopback") {
                // the ES7210's slots: TDM carries MIC1, MIC3, MIC2, MIC4; I2S MIC1 and MIC2
                let tdm = self.audio.tdm == Some(4);
                let slot = |what: &str| {
                    // (an ES8388's microphone is its left ADC's)
                    let k = if part.chip == "es8388" && what == "mic" {
                        1
                    } else {
                        part.inputs.iter().position(|i| i == what)? as u8 + 1
                    };
                    match (k, tdm) {
                        (1, _) => Some(0),
                        (3, true) => Some(1),
                        (2, true) => Some(2),
                        (4, true) => Some(3),
                        (2, false) => Some(1),
                        _ => None,
                    }
                };
                if (slot("mic"), slot("ref")) != (self.audio.mic_slot, self.audio.ref_slot) {
                    return Err(format!(
                        "audio: mic_slot and ref_slot are not where part.{name}'s inputs arrive ({:?}, {:?})",
                        slot("mic"),
                        slot("ref")
                    ));
                }
            }
        }
        // (the generator below asks for what it needs and fails on what it cannot express)
        self.cfgs()?;
        self.firmware()?;
        Ok(())
    }

    // --------------------------------------------------------------------------------------
    // What the station sees

    fn keys_class(&self) -> &'static str {
        if self.input.knob.is_some() {
            return "Knob";
        }
        let touch = self.input.touch.is_some();
        match (self.input.touch_keys.len(), self.input.keys.len()) {
            (3, _) => "Abc",
            (_, 2) => "Two",
            (_, 1) if !touch => "One",
            (_, 3) if !touch => "Three",
            _ => "None",
        }
    }

    /// The names of keys A, B and C: their ids as printed, in capitals.
    fn key_names(&self) -> [String; 3] {
        let ids: Vec<&str> = if self.input.touch_keys.len() == 3 {
            self.input.touch_keys.iter().map(String::as_str).collect()
        } else if let Some((knob, _)) = &self.input.knob {
            // (its turns are A and C, its push B)
            let push = self.input.keys.first().map_or("", |k| k.id.as_str());
            vec![knob.as_str(), push, knob.as_str()]
        } else {
            self.input.keys.iter().map(|k| k.id.as_str()).collect()
        };
        core::array::from_fn(|i| ids.get(i).map_or(String::new(), |id| id.to_uppercase()))
    }

    /// The key whose hold drops the battery latch, as a `Key` expression.
    fn off_key(&self, module: &str) -> String {
        let i = self.power.off_key.as_ref().and_then(|off| {
            self.input.keys.iter().position(|k| &k.id == off)
        });
        match i {
            Some(i) => format!("Some({module}::Key::{})", ["A", "B", "C"][i]),
            None => "None".into(),
        }
    }

    fn psram_bytes(&self) -> u32 {
        // (the ESP32 maps at most 4 MiB of external RAM)
        let mb = if self.chip.soc == "esp32" {
            self.chip.psram_mb.min(4)
        } else {
            self.chip.psram_mb
        };
        mb * 1024 * 1024
    }

    /// The `BoardCaps` as a Rust constant expression; `module` is the path of station's
    /// `platform` module (`station::platform`).
    pub fn caps(&self, module: &str) -> String {
        let s = self.screen.as_ref();
        let has = |kind| self.part_of_kind(kind).is_some();
        let rates = |v: &[u32]| {
            v.iter()
                .map(|r| r.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let echo = matches!(
            self.audio.echo_ref.as_deref(),
            Some("codec-internal" | "board-loopback")
        );
        let cancelled = self.audio.echo_ref.as_deref() == Some("dsp");
        format!(
            "{m}::BoardCaps {{
    name: {name:?},
    id: {id:?},
    chip: {chip:?},
    screen: {m}::ScreenCaps {{
        width: {w},
        height: {h},
        corner_radius: {radius},
        color: {m}::ColorClass::{color},
        refresh: {m}::RefreshClass::{refresh},
        backlight: {backlight},
    }},
    input: {m}::InputCaps {{
        touch: {touch},
        keys: {m}::KeyClass::{keys},
        key_names: {m}::KeyNames {{
            names: {key_names:?},
            off: {off_key},
        }},
    }},
    audio: {m}::AudioCaps {{
        mic: {mic},
        speaker: {speaker},
        full_duplex: {full},
        mic_rates: &[{mic_rates}],
        speaker_rates: &[{speaker_rates}],
        echo_ref: {echo},
        echo_cancelled: {cancelled},
    }},
    psram_bytes: {psram},
    flash_bytes: {flash},
    sd: {sd},
    battery: {battery},
    vibration: {vibration},
    rtc: {rtc},
    imu: {imu},
}}",
            m = module,
            name = self.station.name,
            id = self.station.id,
            chip = match self.chip.soc.as_str() {
                "esp32" => "ESP32",
                "esp32p4" => "ESP32-P4",
                _ => "ESP32-S3",
            },
            w = self.pixels()[0],
            h = self.pixels()[1],
            radius = s.map_or(0, |s| s.corner_radius),
            color = if s.is_some_and(|s| s.color == "mono") || matches!(self.light, Some(Light::Line(_))) {
                "Mono"
            } else {
                "Rgb565"
            },
            refresh = if s.is_some_and(|s| s.refresh == "slow") {
                "Slow"
            } else {
                "Fast"
            },
            backlight = s.is_some_and(|s| s.backlight.is_some() || s.panel_brightness),
            touch = self.input.touch.is_some(),
            keys = self.keys_class(),
            key_names = self.key_names(),
            off_key = self.off_key(module),
            mic = self.audio.mic.is_some(),
            speaker = self.audio.speaker.is_some(),
            full = self.audio.duplex.as_deref() == Some("full"),
            mic_rates = rates(&self.station.mic_rates),
            speaker_rates = rates(&self.station.speaker_rates),
            psram = self.psram_bytes(),
            flash = self.chip.flash_mb * 1024 * 1024,
            sd = has("sd"),
            battery = self.power.battery.is_some(),
            vibration = self.line.contains_key("vibration"),
            rtc = has("rtc"),
            imu = has("imu"),
        )
    }

    /// The screen's size as the station sees it: a headless board's status light is a row of
    /// one pixel per LED (a plain LED one pixel), 0 × 0 without a light.
    pub fn pixels(&self) -> [u16; 2] {
        match (&self.screen, &self.light) {
            (Some(s), _) => s.pixels,
            (None, Some(Light::Strip { leds, .. })) => [*leds, 1],
            (None, Some(Light::Line(_))) => [1, 1],
            (None, None) => [0, 0],
        }
    }

    /// The UI profile: `[station] ui`, or by the screen's and the input's class (a round
    /// glass: round; colour with touch: touch-rect; colour with keys only: compact; 1-bit and
    /// slow with two keys: epaper; 1-bit and fast with keys: oled); headless without a screen.
    pub fn ui_profile(&self) -> Result<&'static str, String> {
        let Some(s) = self.screen.as_ref() else {
            return Ok("headless");
        };
        if let Some(ui) = &self.station.ui {
            return ["touch-rect", "epaper", "compact", "round", "oled"]
                .into_iter()
                .find(|p| p == ui)
                .ok_or_else(|| format!("station.ui {ui:?}: touch-rect, epaper, compact, round or oled"));
        }
        let round = s.corner_radius > 0 && s.corner_radius * 2 >= s.pixels[0].min(s.pixels[1]);
        match (
            s.color.as_str(),
            s.refresh.as_str(),
            self.input.touch.is_some(),
            self.keys_class(),
        ) {
            ("rgb565", "fast", _, _) if round => Ok("round"),
            ("rgb565", "fast", true, _) => Ok("touch-rect"),
            ("rgb565", "fast", false, k) if k != "None" => Ok("compact"),
            ("mono", "slow", false, "Two") => Ok("epaper"),
            ("mono", "fast", false, k) if k != "None" => Ok("oled"),
            other => Err(format!("no UI profile for screen and input {other:?}")),
        }
    }

    /// The cfg flags: (name, value).
    pub fn cfgs(&self) -> Result<Vec<(&'static str, String)>, String> {
        let mut out = vec![("board_soc", self.chip.soc.clone())];
        let chip_of = |name: &String| self.part[name].chip.clone();
        if let Some(s) = &self.screen {
            let chip = chip_of(&s.part);
            if dcs_table(&chip).is_some() && self.part[&s.part].cs.is_none() {
                out.push(("board_screen_cs", "none".into()));
            }
            let i80 = self.part[&s.part]
                .bus
                .as_ref()
                .is_some_and(|b| self.bus[b].kind == "i80");
            let dsi = self.part[&s.part]
                .bus
                .as_ref()
                .is_some_and(|b| self.bus[b].kind == "dsi");
            out.push((
                "board_display",
                if dsi {
                    "dsi".into()
                } else if dcs_table(&chip).is_some() && i80 {
                    "dcs-i80".into()
                } else if dcs_table(&chip).is_some() {
                    "dcs-spi".into()
                } else if rgb_chip(&chip).is_some() {
                    "rgb".into()
                } else if qspi_chip(&chip).is_some() {
                    "dcs-qspi".into()
                } else if chip == "sh1106" {
                    "ssd1306".into()
                } else if epd_spec(&chip) == Some("ssd2683") {
                    "ssd2683".into()
                } else if epd_spec(&chip).is_some() {
                    "ssd16xx".into()
                } else {
                    chip
                },
            ));
            if s.scale == 2 {
                out.push(("board_screen_scale", "2".into()));
            }
            if self.screen_supply().is_some() {
                out.push(("board_screen_supply", "gpio".into()));
            }
            if let Some(kind) = self.backlight_kind()? {
                out.push(("board_backlight", kind.into()));
            }
            if let Some(setup) = &s.setup {
                let lines = [&setup.cs, &setup.scl, &setup.sda];
                if lines.iter().all(|l| matches!(l, SetupLine::Soc(_))) {
                    out.push(("board_panel_setup", "gpio".into()));
                } else {
                    // (all three on one TCA9554: one register write a clock edge)
                    let parts: Vec<&str> = lines
                        .iter()
                        .map(|l| match l {
                            SetupLine::At(a) => a.split_once('.').map_or("", |(p, _)| p),
                            SetupLine::Soc(_) => "",
                        })
                        .collect();
                    let chip = self.part.get(parts[0]).map(|p| p.chip.as_str());
                    if parts.iter().any(|p| *p != parts[0]) || chip.and_then(line_host) != Some("tca9554") {
                        return Err("screen: the 3-wire set-up lines all on SoC pins or all on one TCA9554".into());
                    }
                    out.push(("board_panel_setup", "tca9554".into()));
                }
            }
        } else {
            out.push(("board_display", "light".into()));
            match &self.light {
                Some(Light::Strip { .. }) => out.push(("board_light", "ws2812".into())),
                Some(Light::Line(_)) => out.push(("board_light", "line".into())),
                None => {}
            }
        }
        if let Some(t) = &self.input.touch {
            let chip = chip_of(t);
            out.push((
                "board_touch",
                touch_driver(&chip)
                    .ok_or_else(|| format!("input.touch: {chip:?} is not a touch chip"))?
                    .into(),
            ));
            if self.part[t].int.as_ref().and_then(|r| self.soc_pin(r)).is_some() {
                out.push(("board_touch_int", "gpio".into()));
            }
            if self.touch_bus().is_some() {
                out.push(("board_touch_bus", "own".into()));
            }
        }
        if self.oled_bus().is_some() {
            out.push(("board_screen_bus", "own".into()));
        }
        // the keys the UI reads: without a touch panel, or with it a knob and its push, or a
        // keypad's keys
        let keypad = self.keypad().is_some();
        if (self.input.touch.is_none() && !self.input.keys.is_empty()) || self.input.knob.is_some() || keypad {
            let expander = self.input.keys.iter().any(|k| k.at.is_some());
            let ladder = self.ladder_pad().is_some();
            out.push((
                "board_keys",
                if expander {
                    "gpio-expander"
                } else if ladder {
                    "gpio-ladder"
                } else if keypad {
                    "gpio-keypad"
                } else {
                    "gpio"
                }
                .into(),
            ));
            if self.input.knob.is_some() {
                out.push(("board_knob", "gpio".into()));
            }
        }
        if self.input.keys.iter().any(|k| k.pmic) && out.iter().any(|(k, _)| *k == "board_keys") {
            let pmic = self.power.pmic.as_ref().ok_or("station.input.keys: \"pmic\" without a power.pmic")?;
            if chip_of(pmic) != "m5pm1" {
                return Err(format!("station.input.keys: \"pmic\": the power key of an m5pm1, not a {:?}", chip_of(pmic)));
            }
            out.push(("board_pmic_key", "m5pm1".into()));
        }
        let keys = out.iter().any(|(k, _)| *k == "board_keys");
        match (self.input.touch.is_some(), keys) {
            (true, false) => out.push(("board_input", "touch".into())),
            (false, true) => out.push(("board_input", "keys".into())),
            (true, true) => out.push(("board_input", "both".into())),
            (false, false) => {}
        }
        if let Some(p) = &self.power.pmic {
            out.push((
                "board_pmic",
                line_host(&chip_of(p))
                    .filter(|h| chip_kind(h) == Some("pmic"))
                    .ok_or_else(|| format!("power.pmic: {:?} is not a PMIC", chip_of(p)))?
                    .into(),
            ));
        }
        let mut hosts: Vec<&str> = self
            .line
            .values()
            .filter_map(|l| self.line_at(l))
            .filter_map(|(p, _)| line_host(&p.chip))
            .collect();
        // (an expander nothing uses is set up all the same, outputs off)
        hosts.extend(self.expanders().iter().filter_map(|(_, p)| line_host(&p.chip)));
        // (and the expanders keys are read on)
        for k in &self.input.keys {
            let part = k.at.as_ref().and_then(|a| self.part.get(a.split_once('.')?.0));
            match part.and_then(|p| line_host(&p.chip)) {
                Some(h) => hosts.push(h),
                None if k.at.is_some() => return Err(format!("key {}: not on an IO expander the firmware reads", k.id)),
                None => {}
            }
        }
        hosts.sort();
        hosts.dedup();
        for h in hosts {
            out.push(("board_lines_on", h.into()));
        }
        if let Some((_, rtc)) = self.part_of_kind("rtc") {
            let chip = if rtc.chip == "pcf8563" { "bm8563".into() } else { rtc.chip.clone() };
            out.push(("board_rtc", chip));
        }
        match (&self.audio.codec, &self.audio.mic) {
            (_, Some(m)) if self.engine() => {
                out.push(("board_audio", "codec".into()));
                match &self.audio.codec {
                    Some(c) if self.audio.mic.as_ref() == Some(c) && chip_of(c) == "es8156" => {
                        return Err("audio.mic: an ES8156 is a DAC only: name the microphones' ADC".into())
                    }
                    Some(c) if chip_kind(&chip_of(c)) == Some("dsp") => {
                        if self.audio.mic.as_ref() != Some(c) || self.audio.echo_ref.as_deref() != Some("dsp") {
                            return Err("audio: a voice DSP is the codec and the microphone, echo_ref = \"dsp\"".into());
                        }
                        out.push(("board_codec", "dsp".into()));
                        out.push(("board_dsp", chip_of(c)));
                        if self.part[c].bus.as_ref().is_some_and(|b| self.bus[b].kind == "spi") {
                            out.push(("board_dsp_bus", "spi".into()));
                        }
                        if let Some((_, dac)) = self.part_of_kind("dac") {
                            out.push(("board_dac", dac.chip.clone()));
                        }
                        // the XU316 drives the I2S clocks; the XVF3800's image takes the SoC's
                        if chip_of(c) == "xu316" {
                            out.push(("board_i2s_slave", "dsp".into()));
                        }
                    }
                    Some(c) => {
                        out.push(("board_codec", chip_of(c)));
                        // without MCLK the codec clocks itself from BCLK: an ES8311 alone (32
                        // bit clocks a frame, 256 fs after its pre-multiplier)
                        // (or from a clock generator: `[station.audio] mclk`)
                        let mclk = self.audio.mclk.is_some()
                            || self.audio_bus().is_some_and(|b| {
                                self.bus[b].pins.iter().any(|(n, _, _)| *n == "mclk")
                            });
                        if !mclk {
                            if chip_of(c) != "es8311" || self.audio.mic.as_ref() != Some(c) {
                                return Err("audio: a codec without MCLK is an ES8311 that also takes the microphone".into());
                            }
                            out.push(("board_codec_clock", "bclk".into()));
                        }
                    }
                    None if self.audio_bus().is_none() => {
                        return Err("audio: without a codec the speaker is an I2S amplifier or DAC on an I2S bus".into())
                    }
                    None => {}
                }
                let chip = chip_of(m);
                let own = self.mic_bus().is_some_and(|b| Some(b) != self.audio_bus());
                match chip_kind(&chip) {
                    Some("codec" | "dsp") if self.audio.codec.as_ref() == Some(m) => {}
                    Some("adc") => out.push(("board_adc", chip)),
                    Some(k @ ("i2s-mic" | "pdm-mic")) => {
                        let bus = &self.bus[self.mic_bus().ok_or("audio.mic: no I2S bus")?];
                        let has = |pin: &str| bus.pins.iter().any(|(n, _, _)| *n == pin);
                        if !own && (k == "pdm-mic" || self.audio.codec.is_some()) {
                            return Err("audio.mic: a PDM microphone, or an I2S one beside a codec, on a port of its own".into());
                        }
                        if !own {
                            out.push(("board_mic_port", "speaker".into()));
                        }
                        if k == "pdm-mic" {
                            if self.chip.soc == "esp32s3" && bus.port.unwrap_or(0) != 0 {
                                return Err("audio.mic: a PDM microphone on I2S0, the only port with the PDM filter".into());
                            }
                            if !has("ws") || !has("din") || self.part[m].channel.as_deref() == Some("right") {
                                return Err("audio.mic: a PDM microphone's clock on `ws`, its data on `din`, the left slot".into());
                            }
                        } else if !has("bclk") || !has("ws") || !has("din") {
                            return Err("audio.mic: an I2S microphone's bus has bclk, ws and din".into());
                        }
                        out.push(("board_mic", if k == "pdm-mic" { "pdm" } else { "i2s" }.into()));
                    }
                    _ => return Err(format!("audio.mic: {chip:?} is not a microphone the firmware reads")),
                }
                if own {
                    out.push(("board_mic_port", "own".into()));
                }
                if let Some(sp) = self.audio.speaker.as_ref().map(chip_of).filter(|c| i2c_amp(c)) {
                    if self.part[self.audio.speaker.as_ref().unwrap()].bus.as_ref() != self.main_i2c() {
                        return Err("audio.speaker: an amplifier set up over I2C sits on the board's I2C bus".into());
                    }
                    out.push(("board_amp", sp));
                }
                if self.audio.mclk.is_some() {
                    out.push(("board_mclk", "si5351".into()));
                }
            }
            (None, Some(m)) if chip_kind(&self.part[m].chip) == Some("pdm-mic") => {
                out.push(("board_audio", "pdm-i2s".into()));
            }
            (None, None) => {}
            _ => return Err("audio: a codec, or a microphone and an I2S amplifier".into()),
        }
        if self.main_i2c().is_none() {
            out.push(("board_i2c", "none".into()));
        }
        if self.aux_i2c().is_some() {
            out.push(("board_i2c_aux", "lines".into()));
        }
        match &self.power.battery {
            Some(Battery::Part(_)) => out.push(("board_battery", "pmic".into())),
            Some(Battery::Adc { .. }) => out.push(("board_battery", "adc".into())),
            None => {}
        }
        if let Some(c) = &self.wiring.coprocessor {
            out.push(("board_coprocessor", c.soc.clone()));
        }
        if self.console.uart.is_some() {
            out.push(("board_console", "uart".into()));
        } else if self.console.usb.is_some() {
            out.push(("board_console", "usb-serial-jtag".into()));
        }
        out.push(("ui_profile", self.ui_profile()?.into()));
        for (k, v) in &out {
            let known = CFG_VALUES
                .iter()
                .find(|(n, _)| n == k)
                .is_some_and(|(_, vals)| vals.contains(&v.as_str()));
            if !known {
                return Err(format!(
                    "{k} = {v:?}: the firmware has no code for it (CFG_VALUES)"
                ));
            }
        }
        Ok(out)
    }

    /// The touch chip's I2C bus where it is alone on one not named `i2c`.
    fn touch_bus(&self) -> Option<&String> {
        let t = self.input.touch.as_ref()?;
        self.part[t].bus.as_ref().filter(|b| {
            *b != "i2c"
                && self.bus.get(*b).is_some_and(|b| b.kind == "i2c")
                && self.part.values().filter(|p| p.bus.as_ref() == Some(*b)).count() == 1
        })
    }

    /// The board's I2C bus: the one named `i2c`, else the one its audio parts are on, else the
    /// only one (the touch chip's own aside).
    fn main_i2c(&self) -> Option<&String> {
        if let Some((k, _)) = self.bus.get_key_value("i2c") {
            return Some(k);
        }
        let touch = self.touch_bus();
        let i2c: Vec<&String> = self
            .bus
            .iter()
            .filter(|(n, b)| b.kind == "i2c" && Some(*n) != touch)
            .map(|(n, _)| n)
            .collect();
        let audio = [&self.audio.codec, &self.audio.mic, &self.audio.speaker]
            .into_iter()
            .flatten()
            .find_map(|p| self.part[p].bus.as_ref().filter(|b| i2c.contains(b)));
        audio.or(if i2c.len() == 1 { Some(i2c[0]) } else { None })
    }

    /// A second I2C bus for parts with lines (the AtomS3R's own, beside its base's).
    fn aux_i2c(&self) -> Option<&String> {
        let main = self.main_i2c()?;
        let touch = self.touch_bus();
        self.bus
            .iter()
            .find(|(n, b)| {
                b.kind == "i2c"
                    && *n != main
                    && Some(*n) != touch
                    && self
                        .part
                        .values()
                        .any(|p| p.bus.as_ref() == Some(n) && line_host(&p.chip).is_some())
            })
            .map(|(n, _)| n)
    }

    /// The bus a part's lines go through: 0 the board's I2C bus, 1 the second one.
    fn line_bus(&self, part: &Part) -> u8 {
        u8::from(part.bus.is_some() && part.bus.as_ref() == self.aux_i2c())
    }

    /// The named SoC line that supplies an e-paper.
    fn screen_supply(&self) -> Option<&String> {
        let s = self.screen.as_ref()?;
        let part = self.part.get(&s.part)?;
        epd_spec(&part.chip)?;
        match &part.supply {
            Some(LineRef::Named(n)) if self.line.get(n).is_some_and(|l| l.pin.is_some()) => Some(n),
            _ => None,
        }
    }

    /// The OLED's I2C bus where it is alone on one that is not the board's.
    fn oled_bus(&self) -> Option<&String> {
        let s = self.screen.as_ref()?;
        let part = self.part.get(&s.part)?;
        if !matches!(part.chip.as_str(), "ssd1306" | "sh1106") {
            return None;
        }
        part.bus.as_ref().filter(|b| {
            Some(*b) != self.main_i2c()
                && self.bus.get(*b).is_some_and(|b| b.kind == "i2c")
                && self.part.values().filter(|p| p.bus.as_ref() == Some(*b)).count() == 1
        })
    }

    /// A SoC pin a part's line reference resolves to.
    fn soc_pin(&self, r: &LineRef) -> Option<u8> {
        match r {
            LineRef::Pin(p) => Some(p.pin),
            LineRef::Named(n) => self.line.get(n).and_then(|l| l.pin),
            LineRef::Unusable(_) => None,
        }
    }

    /// How the screen's backlight is driven: a SoC pin's PWM, a PMIC rail's voltage, an
    /// expander's PWM output, or a line switched on and off.
    fn backlight_kind(&self) -> Result<Option<&'static str>, String> {
        if self.screen.as_ref().is_some_and(|s| s.panel_brightness) {
            return Ok(Some("panel"));
        }
        let Some(name) = self.screen.as_ref().and_then(|s| s.backlight.as_ref()) else {
            return Ok(None);
        };
        let line = self
            .line
            .get(name)
            .ok_or_else(|| format!("screen.backlight: no line {name:?}"))?;
        if line.pin.is_some() {
            return Ok(Some("pwm"));
        }
        let (part, pin) = self.line_at(line).unwrap();
        Ok(Some(match (line_host(&part.chip), pin, line.mv) {
            (Some("ch32v003"), "pwm", _) | (Some("lp5562"), _, _) => "expander-pwm",
            (Some("m5ioe1"), p, _) if p.starts_with("pwm") => "expander-pwm",
            (Some("waveshare_dsi_mcu"), "pwm", _) => "expander-pwm",
            (Some("axp192" | "axp2101"), _, Some(_)) => "pmic-mv",
            _ => "line",
        }))
    }

    /// A line on a part, as the firmware's `lines::At`.
    fn remote_at(&self, name: &str, line: &Line) -> Result<String, String> {
        let (part, pin) = self
            .line_at(line)
            .ok_or_else(|| format!("line.{name}: not on a part"))?;
        let host = line_host(&part.chip)
            .ok_or_else(|| format!("line.{name}: no lines on a {:?}", part.chip))?;
        let addr = || {
            part.addr
                .ok_or_else(|| format!("line.{name}: its part has no address"))
        };
        let numbered = |max: u8| -> Result<u8, String> {
            pin.strip_prefix('p')
                .and_then(|n| n.parse::<u8>().ok())
                .filter(|&n| n < max)
                .ok_or_else(|| format!("line.{name}: {pin:?} is not p0..p{} on a {}", max - 1, part.chip))
        };
        Ok(match host {
            "axp192" => match pin {
                "pwm1" => "At::Axp192Pwm1".into(),
                "dcdc1" | "dcdc2" | "dcdc3" | "ldo2" | "ldo3" | "exten" => {
                    format!("At::Axp192Rail(axp192::Output::{})", rail(pin))
                }
                _ => match pin.strip_prefix("gpio").and_then(|n| n.parse::<u8>().ok()) {
                    Some(n) if n <= 4 => format!("At::Axp192Gpio({n})"),
                    _ => return Err(format!("line.{name}: {pin:?} is not an AXP192 pin or rail")),
                },
            },
            "axp2101" => match pin {
                "dcdc1" | "dcdc2" | "dcdc3" | "dcdc4" | "dcdc5" | "aldo1" | "aldo2" | "aldo3"
                | "aldo4" | "bldo1" | "bldo2" | "cpusldo" | "dldo1" | "dldo2" => {
                    format!("At::Axp2101Rail(axp2101::Rail::{})", rail(pin))
                }
                _ => return Err(format!("line.{name}: {pin:?} is not an AXP2101 rail")),
            },
            "tca9554" => format!("At::Tca9554({:#04x}, {})", addr()?, numbered(8)?),
            "tca9555" => format!("At::Tca9555({:#04x}, {})", addr()?, numbered(16)?),
            "ch32v003" if pin == "pwm" => format!("At::Ch32v003Pwm({:#04x})", addr()?),
            "ch32v003" => format!("At::Ch32v003({:#04x}, {})", addr()?, numbered(8)?),
            "aw9523b" => format!("At::Aw9523b({:#04x}, {})", addr()?, numbered(16)?),
            "pi4ioe5v6408" => format!("At::Pi4ioe({:#04x}, {})", addr()?, numbered(8)?),
            "m5ioe1" => match pin.strip_prefix("pwm").and_then(|n| n.parse::<u8>().ok()) {
                Some(ch @ 1..=4) => format!("At::M5ioe1Pwm({:#04x}, {ch})", addr()?),
                Some(_) => return Err(format!("line.{name}: {pin:?}: pwm1..pwm4 on an m5ioe1")),
                None => format!("At::M5ioe1({:#04x}, {})", addr()?, numbered(14)?),
            },
            "m5pm1" => match pin {
                "dcdc" | "ldo" | "boost" | "charge" | "led" => {
                    format!("At::M5pm1Switch(m5pm1::Switch::{})", rail(pin))
                }
                _ => format!("At::M5pm1Pin({})", numbered(5)?),
            },
            "lp5562" => match pin {
                "r" | "g" | "b" | "w" => format!(
                    "At::Lp5562({:#04x}, lp5562::Channel::{})",
                    addr()?,
                    pin.to_uppercase()
                ),
                _ => return Err(format!("line.{name}: {pin:?} is not r, g, b or w of an lp5562")),
            },
            "waveshare_dsi_mcu" => match pin {
                "panel" => format!("At::WsDsiMcuPanel({:#04x})", addr()?),
                "pwm" => format!("At::WsDsiMcuPwm({:#04x})", addr()?),
                _ => return Err(format!("line.{name}: {pin:?}: panel or pwm on a waveshare_dsi_mcu")),
            },
            _ => unreachable!(),
        })
    }

    /// The SoC lines made at power-up (the PWM backlight's pin is the backlight's), in the
    /// order of their first step, then the others: (name, GPIO, first level).
    fn soc_lines(&self) -> Vec<(String, u8, bool)> {
        let pwm = self
            .screen
            .as_ref()
            .and_then(|s| s.backlight.clone())
            .filter(|b| self.line.get(b).is_some_and(|l| l.pin.is_some()));
        let mut out: Vec<(String, u8, bool)> = Vec::new();
        for step in &self.power.up {
            if let PowerStep::Line { line: name, on } = step {
                let line = &self.line[name];
                if let Some(pin) = line.pin {
                    if !out.iter().any(|(n, _, _)| n == name) {
                        out.push((name.clone(), pin, *on == line.active_high()));
                    }
                }
            }
        }
        for (name, line) in &self.line {
            if let Some(pin) = line.pin {
                if Some(name) != pwm.as_ref() && !out.iter().any(|(n, _, _)| n == name) {
                    out.push((name.clone(), pin, !line.active_high()));
                }
            }
        }
        out
    }

    /// The parts set up before their first line (expanders, an LED driver, an M5PM1's pins):
    /// (part name, part).
    fn expanders(&self) -> Vec<(&String, &Part)> {
        self.part
            .iter()
            // (a Waveshare display's microcontroller needs no set-up)
            .filter(|(_, p)| {
                line_host(&p.chip).is_some_and(|h| !h.starts_with("axp") && h != "waveshare_dsi_mcu")
            })
            .collect()
    }

    // --------------------------------------------------------------------------------------
    // The firmware's constants

    /// The peripheral of a bus in esp-hal's `Peripherals`, and its DMA channel.
    fn periph(&self, name: &str, bus: &Bus) -> Option<(String, Option<String>)> {
        let port = bus.port.unwrap_or(0);
        let p = match bus.kind.as_str() {
            "i2c" => format!("I2C{port}"),
            "spi" => format!("SPI{port}"),
            "i2s" => format!("I2S{port}"),
            "uart" => format!("UART{port}"),
            "usb-serial-jtag" => "USB_DEVICE".into(),
            "rgb" | "i80" => "LCD_CAM".into(),
            "dsi" => "MIPI_DSI".into(),
            _ => return None,
        };
        let dma = match (self.chip.soc.as_str(), bus.kind.as_str()) {
            ("esp32", "spi" | "i2s") => Some(format!("DMA_{p}")),
            // GDMA (the P4's AHB GDMA): a channel each, the I2S ports first, in the order of
            // their names
            ("esp32s3" | "esp32p4", "spi" | "i2s" | "rgb" | "i80") => {
                let order: Vec<&String> = ["i2s", "spi", "rgb", "i80"]
                    .iter()
                    .flat_map(|k| {
                        self.bus
                            .iter()
                            .filter(move |(_, b)| b.kind == *k)
                            .map(|(n, _)| n)
                    })
                    .collect();
                order
                    .iter()
                    .position(|n| *n == name)
                    .map(|i| format!("DMA_CH{i}"))
            }
            // (the DSI host's own DMA, DW-GDMA: one channel)
            ("esp32p4", "dsi") => Some("VDMA_CH0".into()),
            _ => None,
        };
        Some((p, dma))
    }

    /// The module the firmware includes: constants, the pin and peripheral macros, the
    /// power-up sequence.
    pub fn firmware(&self) -> Result<String, String> {
        let mut o = String::new();
        let w = &mut o;
        let _ = writeln!(
            w,
            "// Generated by firmware/build.rs from boards/{}/board.toml: do not edit.\n#[allow(unused_imports)]\nuse super::lines::{{At, Expander, ExpChip, PowerOp, Remote}};",
            self.station.id
        );
        let _ = writeln!(w, "\n/// What the station learns about the board.\npub const CAPS: station::platform::BoardCaps = {};", self.caps("station::platform"));
        let _ = writeln!(
            w,
            "/// The PSRAM is an octal part.\npub const PSRAM_OCTAL: bool = {};",
            self.chip.psram.as_deref() == Some("octal")
        );
        let [pw, ph] = self.pixels();
        let _ = writeln!(w, "pub const W: usize = {pw};\npub const H: usize = {ph};");
        if let Some(Light::Strip { leds, chip, .. }) = &self.light {
            let chip = if chip == "sk6812" { "Sk6812" } else { "Ws2812" };
            let _ = writeln!(w, "/// The status light: addressable LEDs.\npub const LIGHT_LEDS: usize = {leds};\npub const LIGHT_CHIP: ws2812::Chip = ws2812::Chip::{chip};");
        }
        if let Some(s) = &self.screen {
            let part = &self.part[&s.part];
            if let c @ ("ssd1306" | "sh1106") = part.chip.as_str() {
                let (gw, gh) = if s.swap_xy {
                    (s.pixels[1], s.pixels[0])
                } else {
                    (s.pixels[0], s.pixels[1])
                };
                let chip = if c == "sh1106" { "Sh1106" } else { "Ssd1306" };
                let addr = part.addr.ok_or("screen: the OLED's address")?;
                let _ = writeln!(w, "/// The OLED: its controller, the glass, its set-up.\npub const OLED_ADDR: u8 = {addr:#04x};\npub const OLED: ssd1306::Panel = ssd1306::Panel {{ chip: ssd1306::Chip::{chip}, width: {gw}, height: {gh}, x_offset: {}, mirror_x: {}, mirror_y: {}, swap_xy: {}, contrast: {}, invert: {} }};\npub const OLED_SETUP: [u8; ssd1306::sequence_len(ssd1306::Chip::{chip})] = ssd1306::sequence(&OLED);",
                    s.offset[0], s.mirror_x, s.mirror_y, s.swap_xy, s.contrast, s.invert);
            }
            if let Some(ctor) = epd_spec(&part.chip) {
                let [gw, gh] = s.pixels.map(|v| v * s.scale);
                let _ = writeln!(w, "/// The e-paper: its glass, the picture's turn on it, the controller's configuration (and the crash screen's: plain 1-bit).\npub const EPD_ROTATION: ssd16xx::Rotation = ssd16xx::Rotation::R{};\npub const EPD_GLASS: ssd16xx::Glass = ssd16xx::Glass::of_logical({gw}, {gh}, EPD_ROTATION);", s.rotation);
                if ctor == "ssd2683" {
                    let _ = writeln!(w, "pub const EPD_CONFIG: ssd16xx::ssd2683::Config = ssd16xx::ssd2683::Config {{ rotation: EPD_ROTATION, ..ssd16xx::ssd2683::Config::new(EPD_GLASS) }};\npub const EPD_CRASH: ssd16xx::ssd2683::Config = ssd16xx::ssd2683::Config {{ mono: ssd16xx::Mono::UI, ..EPD_CONFIG }};");
                } else {
                    let _ = writeln!(w, "pub const EPD_SPEC: ssd16xx::Spec = ssd16xx::Spec::{ctor}(EPD_GLASS);\npub const EPD_CONFIG: ssd16xx::PanelConfig = ssd16xx::PanelConfig {{ rotation: EPD_ROTATION, ..ssd16xx::PanelConfig::new(&EPD_SPEC) }};\npub const EPD_CRASH: ssd16xx::PanelConfig = ssd16xx::PanelConfig {{ mono: ssd16xx::Mono::UI, ..EPD_CONFIG }};");
                }
                if let Some(LineRef::Pin(b)) = &part.busy {
                    let _ = writeln!(w, "pub const SCREEN_BUSY_PULL_UP: bool = {};", b.pull_up);
                }
                if let Some(n) = self.screen_supply() {
                    let _ = writeln!(w, "/// The e-paper's supply: high = on.\npub const SCREEN_SUPPLY_HIGH: bool = {};", self.line[n].active_high());
                }
            }
            if part.chip == "st7305" {
                let _ = writeln!(w, "/// The reflective LCD: the glass as the board mounts it, its set-up.\npub const RLCD: st7305::Panel = st7305::Panel {{ width: {}, height: {}, col_offset: {}, row_offset: {}, swap_xy: {}, mirror_x: {}, mirror_y: {}, invert: {} }};\npub const RLCD_SETUP: [st7305::Cmd; st7305::SEQUENCE_LEN] = st7305::sequence(&RLCD);",
                    s.pixels[0], s.pixels[1], s.offset[0], s.offset[1], s.swap_xy, s.mirror_x, s.mirror_y, s.invert);
            }
            if let Some(table) = dcs_table(&part.chip) {
                let mut madctl = Vec::new();
                for (on, bit) in [
                    (s.mirror_y, "MY"),
                    (s.mirror_x, "MX"),
                    (s.swap_xy, "MV"),
                    (s.bgr, "BGR"),
                ] {
                    if on {
                        madctl.push(format!("dcs_spi::madctl::{bit}"));
                    }
                }
                let _ = writeln!(w, "/// The panel: its controller's set-up table and the glass.\npub const PANEL_TABLE: &[dcs_spi::Cmd] = dcs_spi::init::{table};\npub const PANEL: dcs_spi::Panel = dcs_spi::Panel {{ width: {}, height: {}, x_offset: {}, y_offset: {}, madctl: {}, invert: {} }};\n/// No reset line: a software reset first.\npub const PANEL_SOFT_RESET: bool = {};",
                    s.pixels[0], s.pixels[1], s.offset[0], s.offset[1],
                    if madctl.is_empty() { "0".into() } else { madctl.join(" | ") },
                    s.invert, part.reset.is_none());
            }
            let dsi_bus = part.bus.as_ref().is_some_and(|b| self.bus[b].kind == "dsi");
            if dsi_bus {
                let (ctl, default) = dsi_chip(&part.chip)
                    .ok_or_else(|| format!("screen: {:?} is not a MIPI-DSI panel", part.chip))?;
                let table = s.table.as_deref().or(default.map(|d| d.0)).ok_or_else(|| {
                    format!("station.screen.table: name the {} set-up table (dsi_panel::init)", part.chip)
                })?;
                let timing = s.timing.as_deref().or(default.map(|d| d.1)).ok_or_else(|| {
                    format!("station.screen.timing: name the {} stream (dsi_panel::timing)", part.chip)
                })?;
                let mbps = s.lane_mbps.ok_or("station.screen.lane_mbps: the DSI lanes' bit rate")?;
                if !(80..=1500).contains(&mbps) {
                    return Err(format!("station.screen.lane_mbps {mbps}: 80 to 1500"));
                }
                if s.rddid.is_some() || s.offset != [0, 0] || s.swap_xy || s.mirror_x || s.mirror_y || s.bgr || s.invert {
                    return Err("station.screen: a DSI panel takes no rddid, offset, mirror, swap, bgr or invert (its table sets them)".into());
                }
                let _ = writeln!(w, "/// The MIPI-DSI panel: its controller, lanes, set-up table and stream.
pub const PANEL: dsi_panel::Panel = dsi_panel::Panel {{ controller: dsi_panel::Controller::{ctl}, lanes: 2, lane_mbps: {mbps}, madctl: 0, timing: dsi_panel::timing::{timing} }};
pub const PANEL_TABLE: &[dsi_panel::Cmd] = dsi_panel::init::{table};");
            } else if s.lane_mbps.is_some() {
                return Err("station.screen.lane_mbps: a DSI panel's".into());
            } else if let Some((ctl, default)) = qspi_chip(&part.chip) {
                let table = s.table.as_deref().or(default).ok_or_else(|| {
                    format!("station.screen.table: name the {} set-up table (dcs_qspi::init)", part.chip)
                })?;
                let mut madctl = Vec::new();
                for (on, bit) in [
                    (s.mirror_y, "MY"),
                    (s.mirror_x, "MX"),
                    (s.swap_xy, "MV"),
                    (s.bgr, "BGR"),
                ] {
                    if on {
                        madctl.push(format!("dcs_qspi::madctl::{bit}"));
                    }
                }
                let rddid = match &s.rddid {
                    Some(r) => format!("Some(({:?}, dcs_qspi::init::{}))", r.id, r.table),
                    None => "None".into(),
                };
                let _ = writeln!(w, "/// The quad SPI panel: its controller, set-up table and glass.
pub const PANEL_CHIP: dcs_qspi::Controller = dcs_qspi::chip::{ctl};
pub const PANEL_TABLE: &[dcs_qspi::Cmd] = dcs_qspi::init::{table};
/// The table of the glass whose RDDID reads these bytes.
pub const PANEL_RDDID: Option<([u8; 4], &[dcs_qspi::Cmd])> = {rddid};
pub const PANEL: dcs_qspi::Panel = dcs_qspi::Panel {{ width: {}, height: {}, x_offset: {}, y_offset: {}, madctl: {}, invert: {} }};
/// No reset line: a software reset first.
pub const PANEL_SOFT_RESET: bool = {};",
                    s.pixels[0], s.pixels[1], s.offset[0], s.offset[1],
                    if madctl.is_empty() { "0".into() } else { madctl.join(" | ") },
                    s.invert, part.reset.is_none());
            } else if let Some((ctl, default)) = rgb_chip(&part.chip) {
                let timing = s.timing.as_deref().ok_or("station.screen.timing: an RGB panel's stream (rgb_panel::timing)")?;
                let table = match s.table.as_deref().or(default) {
                    Some(t) => format!("rgb_panel::init::{t}"),
                    None => "&[]".into(),
                };
                let colmod = match s.colmod {
                    16 => "rgb_panel::COLMOD_16",
                    18 => "rgb_panel::COLMOD_18",
                    c => return Err(format!("station.screen.colmod {c}: 16 or 18")),
                };
                if s.bounce_lines == 0 || s.pixels[1] % s.bounce_lines != 0 {
                    return Err(format!("station.screen.bounce_lines {}: a divisor of the height", s.bounce_lines));
                }
                if s.rddid.is_some() || s.offset != [0, 0] || s.swap_xy || s.mirror_x || s.mirror_y || s.bgr || s.invert {
                    return Err("station.screen: an RGB panel takes no rddid, offset, mirror, swap, bgr or invert (its table sets them)".into());
                }
                let madctl = if ctl == "Gc9503" { "rgb_panel::GC9503_MADCTL_DEFAULT" } else { "0" };
                let _ = writeln!(w, "/// The RGB panel: its controller, set-up table and stream.
pub const PANEL: rgb_panel::Panel = rgb_panel::Panel {{ controller: rgb_panel::Controller::{ctl}, madctl: {madctl}, colmod: {colmod}, timing: rgb_panel::timing::{timing} }};
pub const PANEL_TABLE: &[rgb_panel::Cmd] = {table};
/// Lines in each internal-RAM bounce buffer of the stream.
pub const BOUNCE_LINES: usize = {};", s.bounce_lines);
                if let Some(setup) = &s.setup {
                    if let SetupLine::At(at) = &setup.cs {
                        let (exp, _) = at.split_once('.').unwrap();
                        let addr = self.part[exp].addr.ok_or("screen: the set-up expander needs its address")?;
                        let bit = |l: &SetupLine| -> Result<u8, String> {
                            match l {
                                SetupLine::At(a) => a
                                    .split_once('.')
                                    .and_then(|(_, p)| p.strip_prefix('p')?.parse::<u8>().ok())
                                    .filter(|&n| n < 8)
                                    .ok_or_else(|| format!("screen: {a:?} is not p0..p7")),
                                SetupLine::Soc(_) => unreachable!(),
                            }
                        };
                        let _ = writeln!(w, "/// The 3-wire set-up on a TCA9554: its address, the bits of CS, SCL and SDA.\npub const PANEL_SETUP: (u8, u8, u8, u8) = ({addr:#04x}, {}, {}, {});",
                            bit(&setup.cs)?, bit(&setup.scl)?, bit(&setup.sda)?);
                    }
                }
            } else if s.table.is_some() || s.rddid.is_some() {
                return Err("station.screen: table and rddid are a quad SPI panel's".into());
            }
            if (rgb_chip(&part.chip).is_none() || dsi_bus) && s.setup.is_some()
                || rgb_chip(&part.chip).is_none() && !dsi_bus && s.timing.is_some()
            {
                return Err("station.screen.timing: an RGB panel's".into());
            }
            if let Some(b) = &s.backlight {
                let line = &self.line[b];
                if line.pin.is_some() {
                    let _ = writeln!(w, "/// The backlight's PWM pin: high = lit.\npub const SCREEN_BACKLIGHT_HIGH: bool = {};", line.active_high());
                } else {
                    let _ = writeln!(w, "/// The backlight's line.\npub const SCREEN_BACKLIGHT: Remote = LINE_{};", b.to_uppercase());
                }
                if let Some([lo, hi]) = line.mv {
                    let (part, pin) = self
                        .line_at(line)
                        .ok_or("screen.backlight: a voltage range on a SoC pin")?;
                    let _ = writeln!(w, "/// The backlight rail's range, mV.\npub const BACKLIGHT_MV: (u16, u16) = ({lo}, {hi});");
                    match line_host(&part.chip) {
                        Some("axp192") => {
                            let dcdc = rail(pin);
                            if !dcdc.starts_with("Dcdc") {
                                return Err(format!(
                                    "line.{b}: a voltage range on {pin}: only DC-DC rails"
                                ));
                            }
                            let _ = writeln!(w, "pub const BACKLIGHT_DCDC: axp192::Dcdc = axp192::Dcdc::{dcdc};");
                        }
                        Some("axp2101") => {
                            let _ = writeln!(w, "pub const BACKLIGHT_RAIL: axp2101::Rail = axp2101::Rail::{};", rail(pin));
                        }
                        _ => return Err(format!("line.{b}: a voltage range on a {:?}", part.chip)),
                    }
                }
            }
        }
        // ---- buses
        for (name, bus) in &self.bus {
            let up = name.to_uppercase();
            if let Some(k) = bus.khz {
                let _ = writeln!(w, "pub const {up}_KHZ: u32 = {k};");
            }
            if let Some(m) = bus.mhz {
                let _ = writeln!(w, "pub const {up}_HZ: u32 = {};", m * 1_000_000);
            }
        }
        if let Some(m) = self
            .screen
            .as_ref()
            .and_then(|s| self.part[&s.part].bus.as_ref())
            .and_then(|b| self.bus[b].mhz)
        {
            let _ = writeln!(w, "/// The screen's bus clock.\npub const SCREEN_HZ: u32 = {};", m * 1_000_000);
        }
        if let Some(b) = self.touch_bus() {
            let _ = writeln!(w, "/// The touch chip's own I2C bus.\npub const TOUCHBUS_KHZ: u32 = {};", self.bus[b].khz.unwrap_or(400));
        }
        if let Some(b) = self.oled_bus() {
            let _ = writeln!(w, "/// The OLED's own I2C bus.\npub const SCREENBUS_KHZ: u32 = {};", self.bus[b].khz.unwrap_or(400));
        }
        if let Some(b) = self.main_i2c().filter(|b| *b != "i2c") {
            let _ = writeln!(w, "/// The board's I2C bus.\npub const I2C_KHZ: u32 = {};", self.bus[b].khz.unwrap_or(400));
        }
        if let Some(b) = self.aux_i2c() {
            let _ = writeln!(w, "/// The second I2C bus (parts with lines).\npub const I2CAUX_KHZ: u32 = {};", self.bus[b].khz.unwrap_or(400));
        }
        // ---- parts, and the addresses of the parts by their role
        for (name, part) in &self.part {
            if let Some(a) = part.addr {
                let _ = writeln!(w, "pub const ADDR_{}: u8 = {a:#04x};", name.to_uppercase());
            }
        }
        for (role, part) in [
            ("PMIC", &self.power.pmic),
            ("TOUCH", &self.input.touch),
            ("CODEC", &self.audio.codec),
            ("MIC", &self.audio.mic),
        ] {
            if let Some(a) = part.as_ref().and_then(|p| self.part[p].addr) {
                let _ = writeln!(w, "pub const {role}_ADDR: u8 = {a:#04x};");
            }
        }
        // ---- input
        if let Some(t) = &self.input.touch {
            let s = self.screen.as_ref().ok_or("input.touch: no screen")?;
            let tr = self.touch_transform(s);
            let _ = writeln!(w, "/// From the touch chip's coordinates to the screen's (and the strip of keys below it).\npub const TOUCH: touchpoints::Transform = touchpoints::Transform {{ raw: ({}, {}), mirror_x: {}, mirror_y: {}, swap_xy: {}, size: ({}, {}) }};",
                tr.0[0], tr.0[1], self.input.touch_mirror_x, self.input.touch_mirror_y, self.input.touch_swap_xy, tr.1[0], tr.1[1]);
            let _ = writeln!(w, "/// Touch rows down to here: below the screen, keys by equal parts.\npub const TOUCH_H: u16 = {};", tr.1[1]);
            let mapped = self.input.touch_mirror_x || self.input.touch_mirror_y || self.input.touch_swap_xy || tr.0 != tr.1;
            let _ = writeln!(w, "/// The transform changes points.\npub const TOUCH_MAPPED: bool = {mapped};");
            let part = &self.part[t];
            if part.chip == "gt911" || part.chip == "gt1151" {
                let addr = part.addr.ok_or("input.touch: a GT911 needs its address")?;
                let _ = writeln!(w, "pub const TOUCH_VARIANT: gt911::Variant = gt911::Variant::{};\n/// INT's level while the reset ends: the address the chip takes.\npub const TOUCH_STRAP_HIGH: bool = {};", if part.chip == "gt911" { "Gt911" } else { "Gt1151" }, addr == 0x14);
            }
        }
        // ---- power
        if let Some(Battery::Adc { divider, .. }) = &self.power.battery {
            let _ = writeln!(w, "/// The battery's voltage is this many times the ADC pin's.\npub const BATTERY_DIVIDER: u32 = {divider};");
        }
        if let Some(p) = &self.power.pmic {
            let pmic = &self.part[p];
            let bits: Vec<String> = match line_host(&pmic.chip) {
                Some("axp192") => self
                    .power
                    .keep_on
                    .iter()
                    .map(|r| format!("axp192::Output::{} as u8", rail(r)))
                    .collect(),
                Some("axp2101") => self
                    .power
                    .keep_on
                    .iter()
                    .map(|r| format!("axp2101::Rail::{}.enable().1", rail(r)))
                    .collect(),
                Some("m5pm1") => self
                    .power
                    .keep_on
                    .iter()
                    .map(|r| format!("m5pm1::Switch::{}.bit()", rail(r)))
                    .collect(),
                _ => return Err(format!("power.pmic: {:?} is not a PMIC", pmic.chip)),
            };
            let _ = writeln!(
                w,
                "/// Output bits of the PMIC no change clears.\npub const PMIC_KEEP_ON: u8 = {};",
                if bits.is_empty() {
                    "0".into()
                } else {
                    bits.join(" | ")
                }
            );
        }
        // lines on parts: where they are and their "on" level
        for (name, line) in &self.line {
            if line.pin.is_none() {
                let _ = writeln!(
                    w,
                    "/// `{name}`.\npub const LINE_{}: Remote = Remote {{ at: {}, high: {}, bus: {} }};",
                    name.to_uppercase(),
                    self.remote_at(name, line)?,
                    line.active_high(),
                    self.line_bus(self.line_at(line).unwrap().0)
                );
            } else {
                let _ = writeln!(
                    w,
                    "pub const {}_ACTIVE_HIGH: bool = {};",
                    name.to_uppercase(),
                    line.active_high()
                );
            }
        }
        // the expanders, set up with every output line at its "off" level
        let exps = self.expanders();
        let mut exp_items = Vec::new();
        for (ename, part) in &exps {
            let (mut outputs, mut levels) = (0u16, 0u16);
            for line in self.line.values() {
                if let Some((p, pin)) = self.line_at(line) {
                    if std::ptr::eq(p, *part) {
                        if let Some(n) = pin.strip_prefix('p').and_then(|n| n.parse::<u8>().ok()) {
                            outputs |= 1 << n;
                            if !line.active_high() {
                                levels |= 1 << n;
                            }
                        }
                    }
                }
            }
            let addr = part
                .addr
                .ok_or_else(|| format!("part.{ename}: an expander needs its address"))?;
            let chip = match (part.chip.as_str(), line_host(&part.chip)) {
                ("pca9557", _) => "ExpChip::Tca9554(tca9554::Variant::Pca9557)",
                ("tca9554" | "pca9554", _) => "ExpChip::Tca9554(tca9554::Variant::Tca9554)",
                (_, Some("tca9555")) => "ExpChip::Tca9555",
                (_, Some("aw9523b")) => "ExpChip::Aw9523b",
                (_, Some("pi4ioe5v6408")) => "ExpChip::Pi4ioe",
                (_, Some("m5ioe1")) => "ExpChip::M5ioe1",
                (_, Some("m5pm1")) => "ExpChip::M5pm1",
                (_, Some("lp5562")) => "ExpChip::Lp5562",
                _ => "ExpChip::Ch32v003",
            };
            exp_items.push(format!(
                "Expander {{ chip: {chip}, addr: {addr:#04x}, outputs: {outputs:#06x}, levels: {levels:#06x}, bus: {} }}",
                self.line_bus(part)
            ));
        }
        let _ = writeln!(w, "/// The IO expanders.\npub const EXPANDERS: &[Expander] = &[{}];", exp_items.join(", "));
        // the power-up sequence: register steps to the PMIC, lines on parts, SoC lines after
        // their first level, an expander's set-up before its first line
        let soc_lines = self.soc_lines();
        let mut ops = Vec::new();
        let mut first_seen: Vec<&str> = Vec::new();
        let mut exp_done = vec![false; exps.len()];
        // (an M5PM1 first: its set-up wakes it from its idle sleep before the register steps)
        if let Some(k) = exps.iter().position(|(n, p)| Some(*n) == self.power.pmic.as_ref() && p.chip == "m5pm1") {
            exp_done[k] = true;
            ops.push(format!("PowerOp::Expander({k})"));
        }
        for step in &self.power.up {
            match step {
                PowerStep::Write { reg, write, .. } => {
                    ops.push(format!("PowerOp::Write({reg:#04x}, {write:#04x})"))
                }
                PowerStep::Modify {
                    reg, clear, set, ..
                } => ops.push(format!(
                    "PowerOp::Modify({reg:#04x}, {clear:#04x}, {set:#04x})"
                )),
                PowerStep::Delay { delay_ms } => ops.push(format!("PowerOp::DelayMs({delay_ms})")),
                PowerStep::Line { line: name, on } => {
                    let line = &self.line[name];
                    if line.pin.is_some() {
                        let level = *on == line.active_high();
                        let i = soc_lines
                            .iter()
                            .position(|(n, _, _)| n == name)
                            .ok_or_else(|| format!("power.up: {name:?} is the PWM backlight"))?;
                        if first_seen.contains(&name.as_str()) {
                            ops.push(format!("PowerOp::Soc({i}, {level})"));
                        } else {
                            first_seen.push(name);
                        }
                    } else {
                        let (part, _) = self.line_at(line).unwrap();
                        if let Some(k) = exps.iter().position(|(_, p)| std::ptr::eq(*p, part)) {
                            if !exp_done[k] {
                                exp_done[k] = true;
                                ops.push(format!("PowerOp::Expander({k})"));
                            }
                        }
                        ops.push(format!("PowerOp::Line(LINE_{}, {on})", name.to_uppercase()));
                    }
                }
            }
        }
        for (k, done) in exp_done.iter().enumerate() {
            if !done {
                ops.push(format!("PowerOp::Expander({k})"));
            }
        }
        let _ = writeln!(w, "/// The power-up sequence, in order (the SoC's lines are at their first level before it).\npub const POWER_UP: &[PowerOp] = &[\n{}];", ops.iter().map(|o| format!("    {o},\n")).collect::<String>());
        let mut types_roles: Vec<String> = Vec::new();
        // the SoC's lines, made at their first level
        let _ = writeln!(
            w,
            "\n/// The SoC's power lines, as `power_lines!` made them.\npub struct PowerLines {{"
        );
        for (name, _, _) in &soc_lines {
            let _ = writeln!(w, "    pub {name}: esp_hal::gpio::Output<'static>,");
        }
        let _ = writeln!(w, "}}\nimpl PowerLines {{\n    /// Line `i` (in the order of the fields) to `high`.\n    pub fn set(&mut self, i: u8, high: bool) {{\n        let _ = high;\n        match i {{");
        for (i, (name, _, _)) in soc_lines.iter().enumerate() {
            let _ = writeln!(w, "            {i} => self.{name}.set_level(high.into()),");
        }
        let _ = writeln!(w, "            _ => {{}}\n        }}\n    }}\n}}\n/// The SoC's power lines, each at its first level.\nmacro_rules! power_lines {{\n    ($p:ident) => {{{{");
        for (name, pin, level) in &soc_lines {
            let _ = writeln!(w, "        let {name} = esp_hal::gpio::Output::new($p.GPIO{pin}, esp_hal::gpio::Level::{}, esp_hal::gpio::OutputConfig::default());", if *level { "High" } else { "Low" });
        }
        let _ = writeln!(w, "        $crate::assemble::desc::PowerLines {{ {} }}\n    }}}};\n}}\npub(crate) use power_lines;", soc_lines.iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>().join(", "));
        // a line by its name (one of the SoC's taken from `PowerLines`); a name the board does
        // not have is `NoLine`
        let _ = writeln!(w, "\n/// A line by its name, taken from `PowerLines` (`NoLine` when the board has none).\nmacro_rules! take_line {{");
        let mut kinds: BTreeMap<&str, &str> = BTreeMap::new();
        for (name, line) in &self.line {
            if line.pin.is_some() {
                if soc_lines.iter().any(|(n, _, _)| n == name) {
                    let _ = writeln!(w, "    ($l:ident, {name}) => {{ $crate::assemble::lines::SocLine($l.{name}, $crate::assemble::desc::{}_ACTIVE_HIGH) }};", name.to_uppercase());
                    kinds.insert(name, "SocLine");
                }
            } else {
                let _ = writeln!(w, "    ($l:ident, {name}) => {{ $crate::assemble::desc::LINE_{} }};", name.to_uppercase());
                kinds.insert(name, "Remote");
            }
        }
        let _ = writeln!(w, "    ($l:ident, $other:ident) => {{ $crate::assemble::lines::NoLine }};\n}}\npub(crate) use take_line;");
        // ... and by its role, with its type: the speaker's amplifier enable, the codec's
        // supply, the vibration motor
        let _ = writeln!(w, "/// A line by its role (`amp`, `audio_supply`, `vibration`), as `take_line!`.\nmacro_rules! role_line {{");
        for (role, line) in self.role_lines()? {
            let kind = line.and_then(|n| kinds.get(n.as_str())).copied().unwrap_or("NoLine");
            let camel = camel(role);
            let _ = writeln!(w, "    ($l:ident, {role}) => {{ $crate::assemble::desc::take_line!($l, {}) }};", line.map_or("none", |n| n.as_str()));
            types_roles.push(format!("pub type {camel}Line = super::lines::{kind};"));
        }
        let _ = writeln!(w, "}}\npub(crate) use role_line;\n/// The type of each role's line.\n{}", types_roles.join("\n"));
        // the parts' own pins: their active level and pull
        for (name, part) in &self.part {
            for (pin, r) in [
                ("reset", &part.reset),
                ("int", &part.int),
                ("busy", &part.busy),
            ] {
                if let Some(LineRef::Pin(p)) = r {
                    let up = format!("{}_{}", name.to_uppercase(), pin.to_uppercase());
                    let _ = writeln!(w, "pub const {up}_ACTIVE_HIGH: bool = {};\npub const {up}_PULL_UP: bool = {};", p.high, p.pull_up);
                }
            }
        }
        // ---- the keys the UI reads (A, B, C; a knob's push is B), the power key
        let keys = &self.input.keys;
        if !keys.is_empty() || self.input.knob.is_some() {
            let list = |f: &dyn Fn(usize, &Key) -> String| {
                keys.iter().enumerate().map(|(i, k)| f(i, k)).collect::<Vec<_>>().join(", ")
            };
            let knob = self.input.knob.is_some();
            let power = self.power.off_key.as_ref().and_then(|o| keys.iter().position(|k| &k.id == o));
            let _ = writeln!(w, "\n/// The keys the UI reads: how many, pressed high (else low, with the SoC's pull-up), the key each is.\npub const KEYS: usize = {};\npub const KEY_HIGH: [bool; KEYS] = [{}];\npub const KEY_OF: [station::platform::Key; KEYS] = [{}];\n/// The key whose hold drops the battery latch, after this long.\npub const KEY_POWER: Option<usize> = {power:?};\npub const POWER_OFF_MS: u32 = {};\n/// The keys' pins.\nmacro_rules! key_pins {{\n    ($p:ident) => {{ [{}] }};\n}}\npub(crate) use key_pins;",
                keys.len(),
                list(&|_, k| k.high.to_string()),
                list(&|i, _| format!("station::platform::Key::{}", if knob { "B" } else { ["A", "B", "C"][i] })),
                self.power.off_ms.unwrap_or(0),
                keys.iter().filter_map(|k| k.pin).map(|p| format!("esp_hal::gpio::AnyPin::from($p.GPIO{p})")).collect::<Vec<_>>().join(", "));
            let mut on_parts = Vec::new();
            for k in keys.iter().filter(|k| k.at.is_some()) {
                let at = k.at.as_ref().unwrap();
                let line = Line { pin: None, at: Some(at.clone()), high: k.high, mv: None };
                on_parts.push(self.remote_at(&format!("key {}", k.id), &line)?);
            }
            let _ = writeln!(w, "/// The keys on SoC pins (the first), and those on an expander's inputs after them (polled).\npub const SOC_KEYS: usize = {};\npub const EXP_KEYS: [At; {}] = [{}];\n/// The PMIC's power key (its clicks, polled), the last.\npub const PMIC_KEY: Option<usize> = {:?};",
                keys.iter().filter(|k| k.pin.is_some()).count(), on_parts.len(), on_parts.join(", "),
                keys.iter().position(|k| k.pmic));
            if let Some(pad) = self.keypad() {
                let cells: Vec<String> = keys.iter().filter_map(|k| k.keypad.as_ref()).map(|(_, [r, c])| format!("({r}, {c})")).collect();
                let _ = writeln!(w, "/// The keypad's address and the cells (row, column) of the keys after the SoC's (polled).\npub const KEYPAD_ADDR: u8 = {:#04x};\npub const KEYPAD_CELLS: [(u8, u8); {}] = [{}];",
                    self.part[pad].addr.ok_or("keypad: no address")?, cells.len(), cells.join(", "));
            }
            let windows = self.ladder_windows()?;
            if !windows.is_empty() {
                let _ = writeln!(w, "/// The keys on the resistor ladder after them (polled): the pad's millivolts while each is held, from and below.\npub const LADDER_KEYS: [(u16, u16); {}] = [{}];",
                    windows.len(), windows.iter().map(|(lo, hi)| format!("({lo}, {hi})")).collect::<Vec<_>>().join(", "));
            }
        }
        // ---- audio: the captured frame and the station's tuning
        if self.engine() {
            let (slots, mic, reference) = self.echo_slots()?;
            let _ = writeln!(w, "\n/// The captured frame: slots, the microphone's, the reference's.\npub const ECHO_SLOTS: (u8, u8, u8) = ({slots}, {mic}, {reference});");
            let m = &self.part[self.audio.mic.as_ref().unwrap()];
            let _ = writeln!(w, "/// An I2S microphone's L/R strap: it answers in the right slot.\npub const MIC_SLOT_RIGHT: bool = {};", m.channel.as_deref() == Some("right"));
            if self.station.codec.is_none() {
                return Err("station.codec: the I2S rate and the microphone's levels".into());
            }
        }
        if let Some(sp) = self.audio.speaker.as_ref().filter(|s| i2c_amp(&self.part[*s].chip)) {
            let p = &self.part[sp];
            let addr = p.addr.ok_or("audio.speaker: an amplifier on I2C needs its address")?;
            let _ = writeln!(w, "/// The amplifier set up over I2C.\npub const AMP_ADDR: u8 = {addr:#04x};");
            if p.chip == "aw87559" {
                let g = self.station.codec.as_ref().and_then(|c| c.amp_gain_half_db).ok_or("station.codec.amp_gain_half_db: an AW87559's gain")?;
                let _ = writeln!(w, "pub const AMP_GAIN_HALF_DB: u8 = {g};");
            }
        } else if self.station.codec.as_ref().is_some_and(|c| c.amp_gain_half_db.is_some()) {
            return Err("station.codec.amp_gain_half_db: an AW87559's".into());
        }
        if let Some(m) = &self.audio.mclk {
            let (part, out) = m.split_once('.').ok_or("station.audio.mclk: \"<part>.clk<n>\"")?;
            let p = self.part.get(part).filter(|p| p.chip == "si5351").ok_or("station.audio.mclk: an si5351's output")?;
            let n: u8 = out.strip_prefix("clk").and_then(|n| n.parse().ok()).filter(|n| *n < 3).ok_or("station.audio.mclk: clk0..clk2")?;
            if p.bus.as_ref() != self.main_i2c() {
                return Err("station.audio.mclk: the clock generator on the board's I2C bus".into());
            }
            if self.audio_bus().is_some_and(|b| self.bus[b].pins.iter().any(|(n, _, _)| *n == "mclk")) {
                return Err("station.audio.mclk: the I2S bus has an MCLK pin already".into());
            }
            let xtal = self.audio.mclk_xtal_hz.ok_or("station.audio.mclk_xtal_hz: the clock generator's crystal")?;
            let _ = writeln!(w, "/// The codecs' MCLK: the clock generator's address, output and crystal.\npub const MCLK_CLOCK: (u8, u8, u32) = ({:#04x}, {n}, {xtal});", p.addr.ok_or("station.audio.mclk: the clock's address")?);
        }
        if let Some(c) = self.audio.codec.as_ref().map(|c| &self.part[c]).filter(|c| c.chip == "es8388") {
            let out = match c.variant.as_deref() {
                None | Some("out1") => "Out1",
                Some("out2") => "Out2",
                Some("both") => "Both",
                Some(v) => return Err(format!("audio.codec: an es8388's variant {v:?}: out1, out2 or both")),
            };
            let _ = writeln!(w, "/// The ES8388's output pair the amplifier hangs on.\npub const CODEC_OUTPUT: es8388::Output = es8388::Output::{out};");
        }
        if let Some(c) = &self.station.codec {
            let _ = writeln!(w, "\n/// The codec's one rate (Hz), its DAC level, the microphone's settling time.\npub const CODEC_RATE: u32 = {};\npub const DAC_ATT_HALF_DB: u8 = {};\npub const MIC_SETTLE_MS: u32 = {};", c.rate, c.dac_att_half_db, c.mic_settle_ms);
            // (the ES8311's microphone has an analog PGA in front of the gain the firmware switches)
            let es8311_mic = self.audio.codec.is_some()
                && self.audio.codec == self.audio.mic
                && self.part[self.audio.codec.as_ref().unwrap()].chip == "es8311";
            let dsp = self.audio.codec.as_ref().is_some_and(|c| chip_kind(&self.part[c].chip) == Some("dsp"));
            let _ = writeln!(w, "/// The microphone's port's rate (its own port's may differ).\npub const MIC_PORT_RATE: u32 = {};", c.mic_rate.unwrap_or(c.rate));
            if let Some((_, dac)) = self.part_of_kind("dac") {
                let addr = dac.addr.ok_or("a DAC behind the DSP needs its address")?;
                let _ = writeln!(w, "/// The DAC the board sets up behind its DSP.\npub const DAC_ADDR: u8 = {addr:#04x};");
            }
            match (c.mic_pga_db, c.mic_adc_db, c.mic_adc_loud_db, &self.station.adc) {
                // (a DSP's microphone has no gain the firmware sets)
                (None, None, None, None) if dsp => {
                    let _ = writeln!(w, "/// A DSP's microphone: no gain the firmware sets.\npub const MIC_ADC_DB: u8 = 0;\npub const MIC_ADC_LOUD_DB: u8 = 0;");
                }
                (pga, Some(adc), Some(loud), None) if pga.is_some() == es8311_mic => {
                    if let Some(pga) = pga {
                        let _ = writeln!(w, "/// The codec's analog microphone gain.\npub const MIC_PGA_DB: u8 = {pga};");
                    }
                    let _ = writeln!(w, "/// The microphone's gain, and for a loud source.\npub const MIC_ADC_DB: u8 = {adc};\npub const MIC_ADC_LOUD_DB: u8 = {loud};");
                }
                (None, None, None, Some(a)) => {
                    let mic = self.audio.mic.as_ref().ok_or("station.adc: no audio.mic")?;
                    let (mut mics, mut refs) = (0u8, 0u8);
                    for (k, what) in self.part[mic].inputs.iter().enumerate() {
                        match what.as_str() {
                            "mic" => mics |= 1 << k,
                            "ref" => refs |= 1 << k,
                            _ => {}
                        }
                    }
                    let _ = writeln!(w, "/// The ADC: its inputs (bit n = MIC n+1) and gains.\npub const ADC_MIC_INPUTS: u8 = {mics:#04x};\npub const ADC_REF_INPUTS: u8 = {refs:#04x};\npub const ADC_MIC_DB: u8 = {};\npub const ADC_MIC_LOUD_DB: u8 = {};\npub const ADC_REF_DB: u8 = {};", a.mic_db, a.mic_loud_db, a.ref_db);
                }
                _ => {
                    return Err(
                        "station: the microphone's gains (codec.mic_adc_db, mic_adc_loud_db; mic_pga_db with an ES8311's microphone) or an ADC's (station.adc), not both".into(),
                    )
                }
            }
        }
        // ---- pins and peripherals: macros, so that each is the typed esp-hal peripheral
        let mut pins: Vec<(String, u8)> = Vec::new();
        for (name, bus) in &self.bus {
            for (pin, gpio, _) in bus.pins() {
                pins.push((format!("{name}_{pin}"), gpio));
            }
        }
        for (name, part) in &self.part {
            for (pin, gpio) in [("cs", part.cs), ("dc", part.dc)] {
                if let Some(g) = gpio {
                    pins.push((format!("{name}_{pin}"), g));
                }
            }
            for (pin, r) in [
                ("reset", &part.reset),
                ("int", &part.int),
                ("busy", &part.busy),
            ] {
                if let Some(LineRef::Pin(p)) = r {
                    pins.push((format!("{name}_{pin}"), p.pin));
                }
            }
        }
        for (name, line) in &self.line {
            if let Some(p) = line.pin {
                pins.push((format!("line_{name}"), p));
            }
        }
        for key in &self.input.keys {
            if let Some(pin) = key.pin {
                pins.push((format!("key_{}", key.id), pin));
            }
        }
        if let Some((_, [a, b])) = &self.input.knob {
            pins.push(("knob_a".into(), *a));
            pins.push(("knob_b".into(), *b));
        }
        if let Some(Battery::Adc { adc, .. }) = &self.power.battery {
            pins.push(("battery_adc".into(), *adc));
        }
        if let Some(pad) = self.ladder_pad() {
            pins.push(("ladder".into(), pad));
        }
        if let Some(Light::Strip { pin, .. }) = &self.light {
            pins.push(("light".into(), *pin));
        }
        if let Some(c) = &self.wiring.coprocessor {
            pins.push(("coprocessor_enable".into(), c.enable));
        }
        // by role: the screen's chip select and D/C, the touch chip's interrupt, the audio bus
        if let Some(s) = &self.screen {
            let part = &self.part[&s.part];
            for (pin, gpio) in [("cs", part.cs), ("dc", part.dc)] {
                if let Some(g) = gpio {
                    pins.push((format!("screen_{pin}"), g));
                }
            }
            for (pin, r) in [("reset", &part.reset), ("busy", &part.busy)] {
                if let Some(LineRef::Pin(p)) = r {
                    pins.push((format!("screen_{pin}"), p.pin));
                }
            }
            if let Some(n) = self.screen_supply() {
                pins.push(("screen_supply".into(), self.line[n].pin.unwrap()));
            }
            if let Some(b) = &part.bus {
                for (pin, gpio, _) in self.bus[b].pins() {
                    pins.push((format!("screen_{pin}"), gpio));
                }
            }
        }
        if let Some(setup) = self.screen.as_ref().and_then(|s| s.setup.as_ref()) {
            for (name, l) in [("cs", &setup.cs), ("scl", &setup.scl), ("sda", &setup.sda)] {
                if let SetupLine::Soc(g) = l {
                    pins.push((format!("setup_{name}"), *g));
                }
            }
        }
        if let Some(t) = &self.input.touch {
            if let Some(g) = self.part[t].int.as_ref().and_then(|r| self.soc_pin(r)) {
                pins.push(("touch_int".into(), g));
            }
        }
        if let Some(b) = self.touch_bus() {
            for (pin, gpio, _) in self.bus[b].pins() {
                pins.push((format!("touchbus_{pin}"), gpio));
            }
        }
        for (role, b) in [("i2c", self.main_i2c()), ("i2caux", self.aux_i2c())] {
            if let Some(b) = b.filter(|b| *b != role) {
                for (pin, gpio, _) in self.bus[b].pins() {
                    pins.push((format!("{role}_{pin}"), gpio));
                }
            }
        }
        if let Some(g) = self
            .screen
            .as_ref()
            .and_then(|s| s.backlight.as_ref())
            .and_then(|b| self.line[b].pin)
        {
            pins.push(("screen_backlight".into(), g));
        }
        let audio_bus = self.audio_bus();
        if let Some(b) = audio_bus {
            for (pin, gpio, _) in self.bus[b].pins() {
                pins.push((format!("audio_{pin}"), gpio));
            }
        }
        // (the microphone's own I2S port)
        // (a voice DSP's control port where it is SPI: its bus and chip select)
        let dsp_spi = self
            .audio
            .codec
            .as_ref()
            .map(|c| &self.part[c])
            .filter(|p| chip_kind(&p.chip) == Some("dsp"))
            .and_then(|p| p.bus.as_ref().filter(|b| self.bus[*b].kind == "spi").map(|b| (b, p.cs)));
        if let Some((b, cs)) = dsp_spi {
            for (pin, gpio, _) in self.bus[b].pins() {
                pins.push((format!("dsp_{pin}"), gpio));
            }
            pins.push(("dsp_cs".into(), cs.ok_or("audio.codec: a DSP on SPI needs its cs")?));
        }
        let mic_bus = self.mic_bus().filter(|b| self.engine() && Some(*b) != audio_bus);
        if let Some(b) = mic_bus {
            for (pin, gpio, _) in self.bus[b].pins() {
                pins.push((format!("mic_{pin}"), gpio));
            }
        }
        let _ = writeln!(w, "\n/// A pin by its name in the descriptor (`bus_pin`, `part_pin`, `line_name`, `key_id`) or its role (`screen_cs`, `touch_int`, `audio_bclk`), as the field of esp-hal's `Peripherals`.\nmacro_rules! pin {{");
        for (name, gpio) in &pins {
            let _ = writeln!(w, "    ($p:ident, {name}) => {{ $p.GPIO{gpio} }};");
        }
        let _ = writeln!(w, "}}\npub(crate) use pin;");
        let _ = writeln!(w, "/// An audio pin a part may do without (`audio_mclk`, `mic_bclk`), as an `Option<AnyPin>`.\nmacro_rules! opt_pin {{");
        for (name, gpio) in pins.iter().filter(|(n, _)| n.starts_with("audio_") || n.starts_with("mic_")) {
            let _ = writeln!(w, "    ($p:ident, {name}) => {{ Some(esp_hal::gpio::AnyPin::from($p.GPIO{gpio})) }};");
        }
        let _ = writeln!(w, "    ($p:ident, $other:ident) => {{ None::<esp_hal::gpio::AnyPin<'static>> }};\n}}\npub(crate) use opt_pin;");
        let mut types = Vec::new();
        let _ = writeln!(w, "\n/// A bus's peripheral (`name`, or the role `screen`, `audio`) and DMA channel (`name dma`).\nmacro_rules! periph {{");
        let screen_bus = self
            .screen
            .as_ref()
            .and_then(|s| self.part[&s.part].bus.clone());
        let mut named: Vec<(String, &String, &Bus)> =
            self.bus.iter().map(|(n, b)| (n.clone(), n, b)).collect();
        for (role, b) in [
            ("screen", screen_bus.as_ref()),
            ("audio", audio_bus),
            ("mic", mic_bus),
            ("touchbus", self.touch_bus()),
            ("i2c", self.main_i2c()),
            ("i2caux", self.aux_i2c()),
            ("dsp", dsp_spi.map(|(b, _)| b)),
        ] {
            let Some(b) = b else { continue };
            // (a bus named as its role is already there)
            match self.bus.get_key_value(role) {
                Some((n, _)) if n == b => {}
                Some(_) => return Err(format!("bus.{role}: the name of another bus's role")),
                None => named.push((role.into(), b, &self.bus[b])),
            }
        }
        for (alias, name, bus) in named {
            if let Some((p, dma)) = self.periph(name, bus) {
                let _ = writeln!(w, "    ($p:ident, {alias}) => {{ $p.{p} }};");
                types.push(format!(
                    "pub type {}Periph = esp_hal::peripherals::{p}<'static>;",
                    camel(&alias)
                ));
                if let Some(d) = dma {
                    let _ = writeln!(w, "    ($p:ident, {alias} dma) => {{ $p.{d} }};");
                    types.push(format!(
                        "pub type {}Dma = esp_hal::peripherals::{d}<'static>;",
                        camel(&alias)
                    ));
                    if let Some(n) = d.strip_prefix("DMA_CH") {
                        types.push(format!("pub const {}_DMA_CH: u8 = {n};", alias.to_uppercase()));
                    }
                    if let Some(n) = p.strip_prefix("I2S") {
                        types.push(format!("pub const {}_I2S_PORT: u8 = {n};", alias.to_uppercase()));
                    }
                }
            }
        }
        // an RGB panel's second channel: the copies from the framebuffer into its bounce
        // buffers (memory to memory), the first channel after the buses'
        if self.screen.as_ref().is_some_and(|s| {
            let part = &self.part[&s.part];
            rgb_chip(&part.chip).is_some() && part.bus.as_ref().is_some_and(|b| self.bus[b].kind == "rgb")
        }) {
            let used = self
                .bus
                .values()
                .filter(|b| matches!(b.kind.as_str(), "i2s" | "spi" | "rgb" | "i80"))
                .count();
            if used > 4 {
                return Err("screen: an RGB panel's copy needs a fifth GDMA channel".into());
            }
            let _ = writeln!(w, "    ($p:ident, screen copy) => {{ $p.DMA_CH{used} }};");
            types.push(format!("pub type ScreenCopyDma = esp_hal::peripherals::DMA_CH{used}<'static>;\npub const SCREEN_COPY_DMA_CH: u8 = {used};"));
        }
        if let Some(Battery::Adc { adc, .. }) = &self.power.battery {
            let unit = match (self.chip.soc.as_str(), adc) {
                ("esp32s3", 1..=10) | ("esp32", 32..=39) => "ADC1",
                _ => return Err(format!("power.battery: GPIO{adc} is not on ADC1")),
            };
            let _ = writeln!(w, "    ($p:ident, adc) => {{ $p.{unit} }};");
            types.push(format!("pub type AdcPeriph = esp_hal::peripherals::{unit}<'static>;\npub type BatteryAdcPin = esp_hal::peripherals::GPIO{adc}<'static>;"));
        }
        if let Some(pad) = self.ladder_pad() {
            let unit = match (self.chip.soc.as_str(), pad) {
                ("esp32s3", 1..=10) | ("esp32", 32..=39) => "ADC1",
                _ => return Err(format!("wiring.ladder: GPIO{pad} is not on ADC1")),
            };
            let _ = writeln!(w, "    ($p:ident, adc) => {{ $p.{unit} }};");
            types.push(format!("pub type AdcPeriph = esp_hal::peripherals::{unit}<'static>;\npub type LadderPin = esp_hal::peripherals::GPIO{pad}<'static>;"));
        }
        let _ = writeln!(w, "}}\npub(crate) use periph;");
        let _ = writeln!(
            w,
            "/// The types of the buses' peripherals and DMA channels.\n{}",
            types.join("\n")
        );
        Ok(o)
    }

    /// The keypad part the UI's keys are on.
    fn keypad(&self) -> Option<&str> {
        self.input.keys.iter().find_map(|k| k.keypad.as_ref().map(|p| p.0.as_str()))
    }

    /// The pad of the ladder the UI's keys are on.
    fn ladder_pad(&self) -> Option<u8> {
        self.input.keys.iter().find_map(|k| k.ladder.map(|l| l.0))
    }

    /// The ladder keys' windows (in the order of the UI's keys), in millivolts at the pad:
    /// halfway to the next key's voltage on each side, the top one halfway to the pad's rest.
    fn ladder_windows(&self) -> Result<Vec<(u16, u16)>, String> {
        let Some(pad) = self.ladder_pad() else {
            return Ok(vec![]);
        };
        let idle = self
            .wiring
            .ladder
            .iter()
            .find(|l| l.pin == pad)
            .ok_or_else(|| format!("wiring.ladder: no pad {pad} for the keys on it"))?
            .idle_v;
        let mut volts: Vec<f32> = self
            .wiring
            .key
            .iter()
            .filter(|k| k.ladder == Some(pad))
            .filter_map(|k| k.volts)
            .collect();
        volts.sort_by(f32::total_cmp);
        volts.push(idle);
        let mv = |v: f32| (v * 1000.0).round() as u16;
        let mut out = Vec::new();
        for k in &self.input.keys {
            let Some((_, v)) = k.ladder else { continue };
            let i = volts.iter().position(|x| *x == v).unwrap();
            if i + 1 == volts.len() || volts[i + 1] - v < 0.1 || (i > 0 && v - volts[i - 1] < 0.1) {
                return Err(format!("wiring.key.{}: its ladder voltage is too close to another or to the rest", k.id));
            }
            let lo = if i == 0 { 0 } else { mv((volts[i - 1] + v) / 2.0) };
            out.push((lo, mv((v + volts[i + 1]) / 2.0)));
        }
        Ok(out)
    }

    /// The named lines that are some part's `bus_power`.
    fn bus_power_lines(&self) -> Vec<&String> {
        let mut out: Vec<&String> = self
            .part
            .values()
            .filter_map(|p| match &p.bus_power {
                Some(LineRef::Named(n)) => Some(n),
                _ => None,
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// The lines with a role: (role, the named line). A supply that is a `bus_power` has
    /// none: it stays on.
    fn role_lines(&self) -> Result<Vec<(&'static str, Option<&String>)>, String> {
        let mut out = Vec::new();
        // the codec's supply; without a codec, the microphone's: on while the audio runs
        let supplied = self.audio.codec.as_ref().or(self.audio.mic.as_ref());
        let audio_parts = [&self.audio.codec, &self.audio.mic, &self.audio.speaker];
        // (a supply the screen or another part shares stays on: the power-up switches it)
        let shared = |l: &LineRef| {
            self.part.iter().any(|(n, p)| {
                !audio_parts.iter().any(|a| a.as_ref() == Some(n))
                    && matches!((&p.supply, l), (Some(LineRef::Named(a)), LineRef::Named(b)) if a == b)
            })
        };
        let supply = supplied
            .and_then(|p| self.part[p].supply.as_ref())
            .filter(|l| !shared(l));
        let is_supply = |l: &LineRef| {
            matches!((l, supply), (LineRef::Named(a), Some(LineRef::Named(b))) if a == b)
        };
        // (an amplifier without an enable is switched by its supply, unless that is the audio's
        // supply: then it is on with the audio; one set up over I2C switches itself)
        let amp = self.audio.speaker.as_ref().map(|p| &self.part[p]).and_then(|p| {
            p.enable.as_ref().or(p
                .supply
                .as_ref()
                .filter(|s| !is_supply(s) && !shared(s) && !i2c_amp(&p.chip)))
        });
        for (role, r) in [("amp", amp), ("audio_supply", supply)] {
            match r {
                Some(LineRef::Named(n)) if self.bus_power_lines().contains(&n) => {
                    out.push((role, None))
                }
                Some(LineRef::Named(n)) => out.push((role, Some(n))),
                Some(LineRef::Unusable(e)) => return Err(format!("audio: the {role} line: {e}")),
                Some(LineRef::Pin(_)) => {
                    return Err(format!("audio: the {role} line must be a named [line]"))
                }
                None => out.push((role, None)),
            }
        }
        out.push((
            "vibration",
            self.line.get_key_value("vibration").map(|(k, _)| k),
        ));
        // the status light's line; the LED the keys blink (not the status light), the battery
        // latch
        let light = match &self.light {
            Some(Light::Line(n)) => self.line.get_key_value(n).map(|(k, _)| k),
            _ => None,
        };
        out.push(("light", light));
        out.push((
            "led",
            self.line.get_key_value("led").map(|(k, _)| k).filter(|k| Some(*k) != light),
        ));
        out.push(("latch", self.power.latch.as_ref()));
        // a voice DSP's reset (active high)
        let dsp_reset = match self.audio.codec.as_ref().map(|c| &self.part[c]) {
            Some(p) if chip_kind(&p.chip) == Some("dsp") => match &p.reset {
                Some(LineRef::Named(n)) => Some(n),
                Some(_) => return Err("audio.codec: a DSP's reset must be a named [line]".into()),
                None => None,
            },
            _ => None,
        };
        out.push(("dsp_reset", dsp_reset));
        // an e-paper's supply, on for good
        out.push(("screen_supply", self.screen_supply()));
        Ok(out)
    }

    /// The board's audio runs on the S3's I2S engine (`audio_codec`): a codec, or a microphone
    /// and an I2S amplifier on a chip other than the ESP32 (whose PDM pair is `audio_pdm_i2s`).
    fn engine(&self) -> bool {
        self.audio.mic.is_some() && (self.audio.codec.is_some() || self.chip.soc != "esp32")
    }

    /// The speaker's I2S bus: the codec's, or the amplifier's without one.
    fn audio_bus(&self) -> Option<&String> {
        self.audio
            .codec
            .as_ref()
            .or(self.audio.speaker.as_ref())
            .and_then(|c| self.part[c].i2s.as_ref())
    }

    /// The microphone's I2S bus.
    fn mic_bus(&self) -> Option<&String> {
        let m = &self.part[self.audio.mic.as_ref()?];
        // (a DSP's microphone link may be an I2S bus of its own: the one its data comes on)
        let own = m.din.filter(|_| chip_kind(&m.chip) == Some("dsp")).and_then(|d| {
            self.bus
                .iter()
                .find(|(_, b)| b.kind == "i2s" && b.pins.iter().any(|(n, g, _)| *n == "din" && *g == d))
                .map(|(n, _)| n)
        });
        own.or(m.i2s.as_ref())
    }

    /// The touch transform: (the chip's range, the screen's size it scales to).
    fn touch_transform(&self, s: &Screen) -> ([u16; 2], [u16; 2]) {
        let i = &self.input;
        let raw = i.touch_area.unwrap_or(if i.touch_swap_xy {
            [s.pixels[1], s.pixels[0]]
        } else {
            s.pixels
        });
        let size = i.touch_size.unwrap_or(if i.touch_swap_xy {
            [raw[1], raw[0]]
        } else {
            raw
        });
        (raw, size)
    }

    /// The captured frame: (slots, the microphone's, the reference's).
    fn echo_slots(&self) -> Result<(u8, u8, u8), String> {
        let a = &self.audio;
        match (a.echo_ref.as_deref(), a.tdm, a.mic_slot, a.ref_slot) {
            (Some("board-loopback"), slots, Some(m), Some(r)) => {
                let slots = slots.unwrap_or(2);
                if m >= slots || r >= slots || m == r {
                    return Err(format!("audio: slots {m} and {r} in a frame of {slots}"));
                }
                Ok((slots, m, r))
            }
            (Some("board-loopback"), ..) => {
                Err("audio: a board-loopback reference needs mic_slot and ref_slot".into())
            }
            (_, None, None, None) => Ok((2, 0, 1)),
            _ => Err("audio: tdm, mic_slot and ref_slot are for a board-loopback reference".into()),
        }
    }
}

/// `i2s_mic` -> `I2sMic`.
fn camel(name: &str) -> String {
    name.split('_').map(rail).collect()
}

/// An AXP192 rail's name in the driver.
fn rail(name: &str) -> String {
    let mut c = name.chars();
    c.next()
        .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
        .unwrap_or_default()
}

/// Every board's descriptor below `boards/`: (id, board).
pub fn all(boards_dir: &Path) -> Result<Vec<(String, Board)>, String> {
    let mut out = Vec::new();
    let rd = std::fs::read_dir(boards_dir).map_err(|e| format!("{}: {e}", boards_dir.display()))?;
    let mut dirs: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    dirs.sort();
    for d in dirs {
        let f = d.join("board.toml");
        if f.is_file() {
            let b = Board::load(&f)?;
            let id = d.file_name().unwrap().to_string_lossy().into_owned();
            if b.station.id != id {
                return Err(format!(
                    "{}: station.id {:?} is not the directory's name",
                    f.display(),
                    b.station.id
                ));
            }
            out.push((id, b));
        }
    }
    Ok(out)
}
