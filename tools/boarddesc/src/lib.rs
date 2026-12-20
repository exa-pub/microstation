//! A board's descriptor, `boards/<id>/board.toml`: parsed, checked, and written out as Rust.
//!
//! Two halves (docs/decisions/board-descriptor.md): the *wiring* (SoC, buses, parts, lines,
//! power-up, screen, input, audio, console) says what the board is and knows nothing of
//! MicroStation; `[station]` holds the firmware's choices for it. [`Board::caps`] writes the
//! `BoardCaps` the station sees, [`Board::firmware`] the constants and macros the firmware's
//! board runtime is built from, [`Board::cfgs`] the cfg flags that pick its drivers.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde::Deserialize;

// ------------------------------------------------------------------------------------------
// The format

/// The whole descriptor.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Board {
    pub board: Meta,
    pub chip: Chip,
    #[serde(default)]
    pub bus: BTreeMap<String, Bus>,
    /// GPIO number → the bus pins that share it (`"bus.pin"`).
    #[serde(default)]
    pub shared_pins: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub part: BTreeMap<String, Part>,
    #[serde(default)]
    pub line: BTreeMap<String, Line>,
    #[serde(default)]
    pub power: Power,
    pub screen: Option<Screen>,
    #[serde(default)]
    pub input: Input,
    #[serde(default)]
    pub audio: Audio,
    #[serde(default)]
    pub console: Console,
    pub station: Station,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    pub vendor: String,
    pub title: String,
    /// The device's id in m5emu's catalog.
    pub m5emu: Option<String>,
}

/// m5emu's `chip` table.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chip {
    pub soc: String,
    pub package: String,
    pub module: Option<String>,
    pub flash_mb: u32,
    #[serde(default)]
    pub psram_mb: u32,
    pub psram: Option<String>,
}

/// A bus and its pins. Which fields a kind has: i2c `sda scl khz`, spi `sck mosi miso mhz`,
/// i2s `mode mclk bclk ws dout din clk`, uart `tx rx`, sdmmc `width clk cmd d0`,
/// usb-serial-jtag `dm dp`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bus {
    pub kind: String,
    pub port: Option<u8>,
    pub mode: Option<String>,
    pub khz: Option<u32>,
    pub mhz: Option<u32>,
    pub width: Option<u8>,
    pub sda: Option<u8>,
    pub scl: Option<u8>,
    pub sck: Option<u8>,
    pub mosi: Option<u8>,
    pub miso: Option<u8>,
    pub mclk: Option<u8>,
    pub bclk: Option<u8>,
    pub ws: Option<u8>,
    pub dout: Option<u8>,
    pub din: Option<u8>,
    pub clk: Option<u8>,
    pub cmd: Option<u8>,
    pub d0: Option<u8>,
    pub tx: Option<u8>,
    pub rx: Option<u8>,
    pub dm: Option<u8>,
    pub dp: Option<u8>,
}

impl Bus {
    /// (name, GPIO, driven by the SoC) of every pin.
    fn pins(&self) -> Vec<(&'static str, u8, bool)> {
        let all = [
            ("sda", self.sda, true),
            ("scl", self.scl, true),
            ("sck", self.sck, true),
            ("mosi", self.mosi, true),
            ("miso", self.miso, false),
            ("mclk", self.mclk, true),
            ("bclk", self.bclk, true),
            ("ws", self.ws, true),
            ("dout", self.dout, true),
            ("din", self.din, false),
            ("clk", self.clk, true),
            ("cmd", self.cmd, true),
            ("d0", self.d0, true),
            ("tx", self.tx, true),
            ("rx", self.rx, false),
            ("dm", self.dm, true),
            ("dp", self.dp, true),
        ];
        all.into_iter()
            .filter_map(|(n, p, o)| p.map(|p| (n, p, o)))
            .collect()
    }
}

/// A chip on the board.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    /// The chip's id, as m5emu names it (`axp192`, `es8311`).
    pub chip: String,
    pub bus: Option<String>,
    pub addr: Option<u8>,
    /// A second bus (a codec's I2S).
    pub i2s: Option<String>,
    pub cs: Option<u8>,
    pub dc: Option<u8>,
    pub reset: Option<LineRef>,
    pub int: Option<LineRef>,
    pub busy: Option<LineRef>,
    pub supply: Option<LineRef>,
    pub enable: Option<LineRef>,
}

/// A line by name (`[line]`) or a GPIO given in place.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum LineRef {
    Named(String),
    Pin(PinLine),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinLine {
    pub pin: u8,
    pub active: String,
    pub pull: Option<String>,
}

/// A named line: a GPIO of the SoC (`pin`) or a pin of a part (`at = "part.pin"`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub pin: Option<u8>,
    pub at: Option<String>,
    /// The level that means "on": `high` (default) or `low`.
    pub active: Option<String>,
    /// A regulated rail's range in millivolts (a backlight).
    pub mv: Option<[u16; 2]>,
}

impl Line {
    fn active_high(&self) -> bool {
        self.active.as_deref() != Some("low")
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Power {
    pub pmic: Option<String>,
    #[serde(default)]
    pub keep_on: Vec<String>,
    pub latch: Option<String>,
    pub battery: Option<Battery>,
    #[serde(default)]
    pub up: Vec<PowerStep>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Battery {
    /// A part measures it (a PMIC).
    Part(String),
    /// An ADC pin behind a divider.
    Adc { adc: u8, divider: u32 },
}

/// One step of the power-up sequence.
#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Screen {
    pub part: String,
    pub pixels: [u16; 2],
    pub color: String,
    pub refresh: String,
    pub backlight: Option<String>,
    #[serde(default)]
    pub corner_radius: u16,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub touch: Option<String>,
    pub touch_area: Option<[u16; 2]>,
    #[serde(default)]
    pub touch_keys: Vec<String>,
    #[serde(default)]
    pub keys: Vec<Key>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub id: String,
    pub pin: u8,
    pub active: String,
    pub pull: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audio {
    pub codec: Option<String>,
    pub mic: Option<String>,
    pub speaker: Option<String>,
    /// `full` or `half`.
    pub duplex: Option<String>,
    /// `codec-internal`, `board-loopback`, `dsp`, `software-only` or `none`.
    pub echo_ref: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Console {
    pub uart: Option<String>,
    pub usb: Option<String>,
}

/// MicroStation's choices for the board.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Station {
    pub id: String,
    pub name: String,
    pub mic_rates: Vec<u32>,
    pub speaker_rates: Vec<u32>,
    pub keys: Option<KeyRoles>,
    pub power_off_ms: Option<u32>,
    pub codec: Option<CodecTuning>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyRoles {
    pub nav: String,
    pub power: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodecTuning {
    pub rate: u32,
    pub dac_att_half_db: u8,
    pub mic_pga_db: u8,
    pub mic_adc_db: u8,
    pub mic_adc_loud_db: u8,
    pub mic_settle_ms: u32,
}

// ------------------------------------------------------------------------------------------
// What the generator knows about chips

/// What a chip is for: the caps are derived from which kinds a board has.
fn chip_kind(chip: &str) -> Option<&'static str> {
    Some(match chip {
        "axp192" => "pmic",
        "ili9342c" | "ssd1681" => "display",
        "ft6336u" => "touch",
        "bm8563" | "pcf85063a" => "rtc",
        "bmi270" | "mpu6886" => "imu",
        "es8311" => "codec",
        "ns4168" | "ns4150b" => "amp",
        "spm1423" => "pdm-mic",
        "shtc3" => "env",
        "eta6098" => "charger",
        "sdcard" => "sd",
        _ => return None,
    })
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
    ("board_display", &["ili9342c", "ssd1681"]),
    ("board_touch", &["ft6336u"]),
    ("board_keys", &["gpio"]),
    ("board_pmic", &["axp192"]),
    ("board_rtc", &["bm8563", "pcf85063a"]),
    ("board_audio", &["pdm-i2s", "codec"]),
    ("board_codec", &["es8311"]),
    ("board_battery", &["pmic", "adc"]),
    ("board_console", &["uart", "usb-serial-jtag"]),
    (
        "board_line",
        &[
            "latch",
            "led",
            "epd_supply",
            "audio_supply",
            "amp_enable",
            "lcd_reset",
            "speaker_enable",
            "lcd_supply",
            "backlight",
            "vibration",
        ],
    ),
    // ("none": no screen the firmware drives; such a board builds only the bring-up image)
    ("ui_profile", &["touch-rect", "epaper", "none"]),
];

// ------------------------------------------------------------------------------------------
// Reading and checking

impl Board {
    pub fn load(path: &Path) -> Result<Board, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Board::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Board, String> {
        let b: Board = toml::from_str(text).map_err(|e| e.to_string())?;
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
            out.push((key.pin, format!("key.{}", key.id), false));
        }
        if let Some(Battery::Adc { adc, .. }) = &self.power.battery {
            out.push((*adc, "battery.adc".into(), false));
        }
        out
    }

    fn check(&self) -> Result<(), String> {
        let (top, reserved, input_only) = soc_pins(&self.chip)?;
        // ---- pins: on the chip, not its flash's, driven only where it can, used once
        let users = self.soc_pin_users();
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
                        "GPIO{gpio} used by {users:?}: list them in [shared_pins] if they share it"
                    ));
                }
            }
        }
        // ---- names resolve, chips are known, one address per bus
        let mut addrs: BTreeMap<(&str, u8), &str> = BTreeMap::new();
        for (name, part) in &self.part {
            chip_kind(&part.chip)
                .ok_or_else(|| format!("part.{name}: unknown chip {:?}", part.chip))?;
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
                (None, Some(_)) => {
                    self.line_at(line)
                        .ok_or_else(|| format!("line.{name}: {:?} is not part.pin", line.at))?;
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
            if !self.part.contains_key(&s.part) {
                return Err(format!("screen: no part {:?}", s.part));
            }
        }
        if let Some(k) = &self.station.keys {
            for id in [&k.nav, &k.power] {
                if !self.input.keys.iter().any(|key| &key.id == id) {
                    return Err(format!("station.keys: no key {id:?}"));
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
        match (self.input.touch_keys.len(), self.input.keys.len()) {
            (3, _) => "Abc",
            (_, 2) => "Two",
            _ => "None",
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
            Some("codec-internal" | "board-loopback" | "dsp")
        );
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
    }},
    audio: {m}::AudioCaps {{
        mic: {mic},
        speaker: {speaker},
        full_duplex: {full},
        mic_rates: &[{mic_rates}],
        speaker_rates: &[{speaker_rates}],
        echo_ref: {echo},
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
            w = s.map_or(0, |s| s.pixels[0]),
            h = s.map_or(0, |s| s.pixels[1]),
            radius = s.map_or(0, |s| s.corner_radius),
            color = if s.is_some_and(|s| s.color == "mono") {
                "Mono"
            } else {
                "Rgb565"
            },
            refresh = if s.is_some_and(|s| s.refresh == "slow") {
                "Slow"
            } else {
                "Fast"
            },
            backlight = s.is_some_and(|s| s.backlight.is_some()),
            touch = self.input.touch.is_some(),
            keys = self.keys_class(),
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

    /// The UI profile, by the screen's and the input's class; `none` without a screen.
    pub fn ui_profile(&self) -> Result<&'static str, String> {
        let Some(s) = self.screen.as_ref() else {
            return Ok("none");
        };
        match (
            s.color.as_str(),
            s.refresh.as_str(),
            self.input.touch.is_some(),
            self.keys_class(),
        ) {
            ("rgb565", "fast", true, _) => Ok("touch-rect"),
            ("mono", "slow", false, "Two") => Ok("epaper"),
            other => Err(format!("no UI profile for screen and input {other:?}")),
        }
    }

    /// The cfg flags: (name, value).
    pub fn cfgs(&self) -> Result<Vec<(&'static str, String)>, String> {
        let mut out = vec![("board_soc", self.chip.soc.clone())];
        let chip_of = |name: &String| self.part[name].chip.clone();
        if let Some(s) = &self.screen {
            out.push(("board_display", chip_of(&s.part)));
        }
        if let Some(t) = &self.input.touch {
            out.push(("board_touch", chip_of(t)));
        }
        if !self.input.keys.is_empty() {
            out.push(("board_keys", "gpio".into()));
        }
        if let Some(p) = &self.power.pmic {
            out.push(("board_pmic", chip_of(p)));
        }
        if let Some((_, rtc)) = self.part_of_kind("rtc") {
            out.push(("board_rtc", rtc.chip.clone()));
        }
        match (&self.audio.codec, &self.audio.mic) {
            (Some(c), _) => {
                out.push(("board_audio", "codec".into()));
                out.push(("board_codec", chip_of(c)));
            }
            (None, Some(m)) if chip_kind(&self.part[m].chip) == Some("pdm-mic") => {
                out.push(("board_audio", "pdm-i2s".into()));
            }
            (None, None) => {}
            _ => return Err("audio: a codec, or a PDM microphone and an I2S amplifier".into()),
        }
        match &self.power.battery {
            Some(Battery::Part(_)) => out.push(("board_battery", "pmic".into())),
            Some(Battery::Adc { .. }) => out.push(("board_battery", "adc".into())),
            None => {}
        }
        if self.console.uart.is_some() {
            out.push(("board_console", "uart".into()));
        } else if self.console.usb.is_some() {
            out.push(("board_console", "usb-serial-jtag".into()));
        }
        for name in self.line.keys() {
            out.push(("board_line", name.clone()));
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
            _ => return None,
        };
        let dma = match (self.chip.soc.as_str(), bus.kind.as_str()) {
            ("esp32", "spi" | "i2s") => Some(format!("DMA_{p}")),
            // GDMA: a channel each, the I2S ports first, in the order of their names
            ("esp32s3", "spi" | "i2s") => {
                let order: Vec<&String> = ["i2s", "spi"]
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
            "// Generated by firmware/build.rs from boards/{}/board.toml: do not edit.",
            self.station.id
        );
        let _ = writeln!(w, "\n/// What the station learns about the board.\npub const CAPS: station::platform::BoardCaps = {};", self.caps("station::platform"));
        let _ = writeln!(
            w,
            "/// The PSRAM is an octal part.\npub const PSRAM_OCTAL: bool = {};",
            self.chip.psram.as_deref() == Some("octal")
        );
        if let Some(s) = &self.screen {
            let _ = writeln!(
                w,
                "pub const W: usize = {};\npub const H: usize = {};",
                s.pixels[0], s.pixels[1]
            );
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
        // ---- parts
        for (name, part) in &self.part {
            if let Some(a) = part.addr {
                let _ = writeln!(w, "pub const ADDR_{}: u8 = {a:#04x};", name.to_uppercase());
            }
        }
        // ---- input
        if let Some([_, th]) = self.input.touch_area {
            let _ = writeln!(w, "/// Touch rows down to here: below the screen, keys by equal parts.\npub const TOUCH_H: u16 = {th};");
        }
        if let Some(ms) = self.station.power_off_ms {
            let _ = writeln!(w, "pub const POWER_OFF_MS: u32 = {ms};");
        }
        // ---- power
        if let Some(Battery::Adc { divider, .. }) = &self.power.battery {
            let _ = writeln!(w, "/// The battery's voltage is this many times the ADC pin's.\npub const BATTERY_DIVIDER: u32 = {divider};");
        }
        let pmic = self.power.pmic.as_ref().map(|p| &self.part[p]);
        if let Some(pmic) = pmic {
            if pmic.chip != "axp192" {
                return Err(format!("pmic {:?}: only axp192 is written out", pmic.chip));
            }
            let bits: Vec<String> = self
                .power
                .keep_on
                .iter()
                .map(|r| format!("axp192::Output::{} as u8", rail(r)))
                .collect();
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
        // the PMIC's lines: what they are on the chip
        for (name, line) in &self.line {
            let Some((part, pin)) = self.line_at(line) else {
                continue;
            };
            if part.chip != "axp192" {
                return Err(format!(
                    "line.{name}: lines on {:?} are not written out",
                    part.chip
                ));
            }
            let up = name.to_uppercase();
            let high = line.active_high();
            if let Some(n) = pin.strip_prefix("gpio") {
                let _ = writeln!(w, "/// `{name}`: PMIC GPIO{n}, on = {}.\npub const {up}_GPIO: u8 = {n};\npub const {up}_ACTIVE_HIGH: bool = {high};", if high { "high" } else { "low" });
            } else if pin == "pwm1" {
                let _ = writeln!(w, "/// `{name}`: PMIC PWM1 duty when on and off.\npub const {up}_DUTY: (u8, u8) = {};", if high { "(0xff, 0)" } else { "(0, 0xff)" });
            } else {
                let _ = writeln!(w, "/// `{name}`: a PMIC rail.\npub const {up}_RAIL: axp192::Output = axp192::Output::{};", rail(pin));
                if let Some([lo, hi]) = line.mv {
                    let dcdc = rail(pin);
                    if !dcdc.starts_with("Dcdc") {
                        return Err(format!(
                            "line.{name}: a voltage range on {pin}: only DC-DC rails"
                        ));
                    }
                    let _ = writeln!(w, "pub const {up}_DCDC: axp192::Dcdc = axp192::Dcdc::{dcdc};\npub const {up}_MV: (u16, u16) = ({lo}, {hi});");
                }
            }
        }
        let _ = writeln!(w, "\n/// A step of the PMIC's power-up sequence.\n#[derive(Clone, Copy)]\npub enum PowerOp {{\n    Write(u8, u8),\n    Modify(u8, u8, u8),\n    Gpio(u8, bool),\n    Pwm1(u8),\n    DelayMs(u32),\n}}");
        let mut ops = Vec::new();
        let mut soc_lines = Vec::new();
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
                    let level = *on == line.active_high();
                    match (line.pin, self.line_at(line)) {
                        (Some(pin), _) => soc_lines.push((name.clone(), pin, level)),
                        (None, Some((_, pin))) => {
                            if let Some(n) = pin.strip_prefix("gpio") {
                                ops.push(format!("PowerOp::Gpio({n}, {level})"));
                            } else if pin == "pwm1" {
                                ops.push(format!(
                                    "PowerOp::Pwm1({})",
                                    if level { "0xff" } else { "0" }
                                ));
                            } else {
                                return Err(format!("power.up: line {name:?} on {pin}"));
                            }
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }
        if !ops.is_empty() && !soc_lines.is_empty() {
            return Err(
                "power.up: PMIC steps and SoC lines in one sequence are not written out yet".into(),
            );
        }
        let _ = writeln!(w, "/// The PMIC's power-up sequence, in order.\npub const POWER_UP: &[PowerOp] = &[\n{}];", ops.iter().map(|o| format!("    {o},\n")).collect::<String>());
        // the SoC's lines, made in the power-up order at their first level
        let _ = writeln!(
            w,
            "\n/// The SoC's power lines, as `power_lines!` made them.\npub struct PowerLines {{"
        );
        for (name, _, _) in &soc_lines {
            let _ = writeln!(w, "    pub {name}: esp_hal::gpio::Output<'static>,");
        }
        let _ = writeln!(w, "}}\n/// The SoC's power lines in the power-up order, each at its first level.\nmacro_rules! power_lines {{\n    ($p:ident) => {{{{");
        for (name, pin, level) in &soc_lines {
            let _ = writeln!(w, "        let {name} = esp_hal::gpio::Output::new($p.GPIO{pin}, esp_hal::gpio::Level::{}, esp_hal::gpio::OutputConfig::default());", if *level { "High" } else { "Low" });
        }
        let _ = writeln!(w, "        $crate::assemble::desc::PowerLines {{ {} }}\n    }}}};\n}}\npub(crate) use power_lines;", soc_lines.iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>().join(", "));
        for (name, line) in &self.line {
            if line.pin.is_some() {
                let _ = writeln!(
                    w,
                    "pub const {}_ACTIVE_HIGH: bool = {};",
                    name.to_uppercase(),
                    line.active_high()
                );
            }
        }
        // the parts' own pins: their active level and pull
        for (name, part) in &self.part {
            for (pin, r) in [
                ("reset", &part.reset),
                ("int", &part.int),
                ("busy", &part.busy),
            ] {
                if let Some(LineRef::Pin(p)) = r {
                    let up = format!("{}_{}", name.to_uppercase(), pin.to_uppercase());
                    let _ = writeln!(w, "pub const {up}_ACTIVE_HIGH: bool = {};\npub const {up}_PULL_UP: bool = {};", p.active != "low", p.pull.as_deref() == Some("up"));
                }
            }
        }
        if let Some(k) = &self.station.keys {
            for (role, id) in [("NAV", &k.nav), ("POWER", &k.power)] {
                let key = self.input.keys.iter().find(|key| &key.id == id).unwrap();
                if key.active != "low" {
                    return Err(format!("input.keys: {id:?} is active high: the firmware reads keys as low = pressed"));
                }
                let _ = writeln!(
                    w,
                    "pub const KEY_{role}_PULL_UP: bool = {};",
                    key.pull.as_deref() == Some("up")
                );
            }
        }
        // ---- the station's tuning
        if let Some(c) = &self.station.codec {
            let _ = writeln!(w, "\n/// The codec's one rate (Hz), its levels, the microphone's settling time.\npub const CODEC_RATE: u32 = {};\npub const DAC_ATT_HALF_DB: u8 = {};\npub const MIC_PGA_DB: u8 = {};\npub const MIC_ADC_DB: u8 = {};\npub const MIC_ADC_LOUD_DB: u8 = {};\npub const MIC_SETTLE_MS: u32 = {};", c.rate, c.dac_att_half_db, c.mic_pga_db, c.mic_adc_db, c.mic_adc_loud_db, c.mic_settle_ms);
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
            pins.push((format!("key_{}", key.id), key.pin));
        }
        if let Some(k) = &self.station.keys {
            for (role, id) in [("nav", &k.nav), ("power", &k.power)] {
                let pin = self
                    .input
                    .keys
                    .iter()
                    .find(|key| &key.id == id)
                    .map(|k| k.pin)
                    .unwrap();
                pins.push((format!("key_{role}"), pin));
            }
        }
        if let Some(Battery::Adc { adc, .. }) = &self.power.battery {
            pins.push(("battery_adc".into(), *adc));
        }
        let _ = writeln!(w, "\n/// A pin by its name in the descriptor (`bus_pin`, `part_pin`, `line_name`, `key_id`), as the field of esp-hal's `Peripherals`.\nmacro_rules! pin {{");
        for (name, gpio) in &pins {
            let _ = writeln!(w, "    ($p:ident, {name}) => {{ $p.GPIO{gpio} }};");
        }
        let _ = writeln!(w, "}}\npub(crate) use pin;");
        let mut types = Vec::new();
        let _ = writeln!(w, "\n/// A bus's peripheral (`name`) and DMA channel (`name dma`).\nmacro_rules! periph {{");
        for (name, bus) in &self.bus {
            if let Some((p, dma)) = self.periph(name, bus) {
                let _ = writeln!(w, "    ($p:ident, {name}) => {{ $p.{p} }};");
                types.push(format!(
                    "pub type {}Periph = esp_hal::peripherals::{p}<'static>;",
                    camel(name)
                ));
                if let Some(d) = dma {
                    let _ = writeln!(w, "    ($p:ident, {name} dma) => {{ $p.{d} }};");
                    types.push(format!(
                        "pub type {}Dma = esp_hal::peripherals::{d}<'static>;",
                        camel(name)
                    ));
                }
            }
        }
        if let Some(Battery::Adc { adc, .. }) = &self.power.battery {
            let unit = match (self.chip.soc.as_str(), adc) {
                ("esp32s3", 1..=10) | ("esp32", 32..=39) => "ADC1",
                _ => return Err(format!("power.battery: GPIO{adc} is not on ADC1")),
            };
            let _ = writeln!(w, "    ($p:ident, adc) => {{ $p.{unit} }};");
            types.push(format!("pub type AdcPeriph = esp_hal::peripherals::{unit}<'static>;\npub type BatteryAdcPin = esp_hal::peripherals::GPIO{adc}<'static>;"));
        }
        let _ = writeln!(w, "}}\npub(crate) use periph;");
        let _ = writeln!(
            w,
            "/// The types of the buses' peripherals and DMA channels.\n{}",
            types.join("\n")
        );
        Ok(o)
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
