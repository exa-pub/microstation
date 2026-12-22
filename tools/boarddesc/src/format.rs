//! The file: `boards/<id>/board.toml` as written, and how it becomes the [`Board`] the
//! generator reads.
//!
//! The wiring half (`[chip]`, `[wiring]`) has m5emu's schema (its `docs/wiring.md`): the keys
//! the firmware reads, with m5emu's names and line syntax, so that `tools/boarddesc/m5emu.py
//! import` can write it from `m5emu --wiring`. `[station]` holds MicroStation's choices.
use std::collections::BTreeMap;

use serde::Deserialize;

use crate::{
    chip_kind, line_host, Audio, Battery, Board, Bus, Console, Input, Key, Line as Named, LineRef,
    Part, PinLine, Power, Screen, Setup, SetupLine, Station,
};

/// The whole file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub board: Meta,
    pub chip: Chip,
    #[serde(default)]
    pub wiring: Wiring,
    pub station: StationFile,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    pub vendor: String,
    pub title: String,
    /// The device's id in m5emu's catalog.
    pub m5emu: Option<String>,
    /// The touch panel's range (m5emu's look `touch`): what a touch part without `size` reports.
    pub touch: Option<[u16; 2]>,
    /// Where the board was tested: `hardware` (it gets release files) or `emulator`.
    pub verified: Option<String>,
    /// What does not work and stops a normal use, for people (docs/boards.md): "USB power only".
    pub limit: Option<String>,
}

/// m5emu's `chip` table.
#[derive(Clone, Debug, Deserialize)]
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

/// m5emu's `wiring`, the keys the firmware reads.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wiring {
    #[serde(default)]
    pub bus: Vec<WBus>,
    #[serde(default)]
    pub part: Vec<WPart>,
    #[serde(default)]
    pub lines: BTreeMap<String, Line>,
    #[serde(default)]
    pub key: Vec<WKey>,
    /// Levels the board drives into SoC pins (an RTC's INT): pins the firmware leaves alone.
    #[serde(default)]
    pub input: Vec<WInput>,
    pub battery: Option<WBattery>,
    /// Resistor ladders: keys that pull one analog pad to their own voltages.
    #[serde(default)]
    pub ladder: Vec<WLadder>,
    /// Pin numbers from 100 on that stand for an expander's pins (m5emu's `expander_line`).
    #[serde(default)]
    pub expander_line: Vec<WExpanderLine>,
    /// Addressable LEDs (WS2812, SK6812) on one data pin.
    #[serde(default)]
    pub strip: Vec<WStrip>,
    /// A second chip that is the board's WiFi (an ESP32-C6 on SDIO, ESP-Hosted).
    pub coprocessor: Option<WCoprocessor>,
}

/// m5emu's `coprocessor`: its SoC, the SoC pin on its enable (reset) input, the SD host slot
/// its SDIO slave is on, its flash. Its SDIO lines are a `sdmmc` bus named `wifi`.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WCoprocessor {
    pub soc: String,
    pub enable: u8,
    pub sdio_slot: u8,
    pub flash_mb: u32,
}

/// An expander's pin (`from`) written as pin number `line` (100 and up).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WExpanderLine {
    pub from: String,
    pub line: u8,
}

/// A string of addressable LEDs.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WStrip {
    pub id: String,
    pub pin: u8,
    pub leds: u16,
}

/// A ladder's analog pad and its voltage while no key is held.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WLadder {
    pub pin: u8,
    pub idle_v: f32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WBus {
    pub id: String,
    pub kind: String,
    pub sda: Option<u8>,
    pub scl: Option<u8>,
    pub sclk: Option<u8>,
    pub mosi: Option<u8>,
    pub miso: Option<u8>,
    pub mclk: Option<u8>,
    pub bclk: Option<u8>,
    pub ws: Option<u8>,
    pub dout: Option<u8>,
    pub din: Option<u8>,
    pub tx: Option<u8>,
    pub rx: Option<u8>,
    pub clk: Option<u8>,
    pub cmd: Option<u8>,
    /// sdmmc DAT0..3 (255: not wired); on an `spi` bus SIO0..3 of a quad (QSPI) panel; on an
    /// `rgb` bus D0..D15 (B0 first), on an `i80` bus D0..D7.
    #[serde(default)]
    pub data: Vec<u8>,
    /// An i80 bus's write strobe.
    pub wr: Option<u8>,
    /// An RGB bus's pixel clock, data enable and syncs.
    pub pclk: Option<u8>,
    pub de: Option<u8>,
    pub hsync: Option<u8>,
    pub vsync: Option<u8>,
    /// Bus pins on a part (an expander's), by name (`sclk`, `mosi`).
    #[serde(default)]
    pub lines: BTreeMap<String, Line>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WPart {
    pub id: String,
    /// m5emu's model (`axp192`, `es8311`; `microphone` for a PDM microphone).
    pub chip: Option<String>,
    /// The part on the board where `chip` is a generic model (`spm1423`).
    pub part: Option<String>,
    pub variant: Option<String>,
    /// A part m5emu writes in Rust (a flip-flop): the firmware has nothing to do with it.
    pub hook: Option<String>,
    pub bus: Option<String>,
    pub address: Option<u8>,
    /// A chip that takes one of several addresses (a GT911: by INT during its reset).
    #[serde(default)]
    pub addresses: Vec<u8>,
    pub cs: Option<Line>,
    pub dc: Option<u8>,
    pub busy: Option<u8>,
    pub int: Option<u8>,
    pub reset: Option<Line>,
    pub supply: Option<Line>,
    pub enable: Option<Line>,
    pub backlight: Option<Line>,
    /// The switched supply an I2C chip answers behind (m5emu's `bus_power`).
    pub bus_power: Option<Line>,
    pub i2s: Option<String>,
    pub din: Option<u8>,
    pub dout: Option<u8>,
    /// An analog stage after another part (an amplifier after the codec).
    pub after: Option<String>,
    /// An ADC whose inputs `echo_inputs` (from 1) hear part `echo_of`'s output.
    pub echo_of: Option<String>,
    #[serde(default)]
    pub echo_inputs: Vec<u8>,
    pub channel: Option<String>,
    /// A touch panel's range in its own axes, and how it is mounted.
    pub size: Option<[u16; 2]>,
    pub mount: Option<Mount>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    #[serde(default)]
    pub swap_xy: bool,
    #[serde(default)]
    pub mirror_x: bool,
    #[serde(default)]
    pub mirror_y: bool,
}

/// A line: a SoC pin (a number), a named line or a source (`gpioN`, `high`, `low`,
/// `<part>.<output>`), or a table.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Line {
    Pin(u8),
    Name(String),
    Spec(LineSpec),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineSpec {
    pub from: Option<String>,
    /// The level that asserts it (default high); a rail is high while on.
    pub active: Option<Level>,
    /// The level while nothing drives it.
    pub pull: Option<Level>,
    /// Asserted while all of these are.
    #[serde(default)]
    pub all: Vec<Line>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    #[serde(alias = "up")]
    High,
    #[serde(alias = "down")]
    Low,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WKey {
    pub id: String,
    /// Between the pin and ground, or `active = "high"`: driven high while held.
    pub pin: Option<u8>,
    pub active: Option<Level>,
    pub touch_key: Option<u8>,
    pub hook: Option<String>,
    /// A rotary encoder's contacts: [A (CLK), B (DT)], to ground.
    pub encoder: Option<[u8; 2]>,
    /// A key on an IO expander's input `input`.
    pub expander: Option<String>,
    pub input: Option<u8>,
    /// A key on the resistor ladder of pad `ladder`: the pad's voltage while it is held.
    pub ladder: Option<u8>,
    pub volts: Option<f32>,
    /// A key of a keypad part (`keypad`, a keyboard controller on I2C): its `cell`, [row, column].
    pub keypad: Option<String>,
    pub cell: Option<[u8; 2]>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WInput {
    pub to: String,
    pub from: Line,
}

/// A cell's voltage on an ADC pad: the pad's share of it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WBattery {
    pub pin: u8,
    pub ratio: f32,
}

// ------------------------------------------------------------------------------------------
// MicroStation's half

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StationFile {
    pub id: String,
    pub name: String,
    pub mic_rates: Vec<u32>,
    pub speaker_rates: Vec<u32>,
    /// `uart` (UART0 on the SoC's default pins) or `usb-serial-jtag`.
    pub console: Option<String>,
    /// The UI profile, where the screen's and the input's class do not say it.
    pub ui: Option<String>,
    /// How the firmware runs each bus: its peripheral and clock.
    #[serde(default)]
    pub bus: BTreeMap<String, BusUse>,
    #[serde(default)]
    pub power: PowerFile,
    pub screen: Option<ScreenFile>,
    /// The status light of a board without a screen.
    pub light: Option<LightFile>,
    #[serde(default)]
    pub input: InputFile,
    #[serde(default)]
    pub audio: AudioFile,
    pub codec: Option<crate::CodecTuning>,
    pub adc: Option<AdcFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusUse {
    pub port: Option<u8>,
    pub khz: Option<u32>,
    pub mhz: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerFile {
    pub pmic: Option<String>,
    #[serde(default)]
    pub keep_on: Vec<String>,
    pub latch: Option<String>,
    /// The key whose hold for `off_ms` drops the latch.
    pub off_key: Option<String>,
    pub off_ms: Option<u32>,
    /// `pmic` (its gauge) or `adc` (the wiring's `battery`).
    pub battery: Option<String>,
    #[serde(default)]
    pub up: Vec<crate::PowerStep>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenFile {
    pub part: String,
    pub pixels: [u16; 2],
    pub color: String,
    pub refresh: String,
    #[serde(default)]
    pub corner_radius: u16,
    #[serde(default)]
    pub offset: [u16; 2],
    #[serde(default)]
    pub swap_xy: bool,
    #[serde(default)]
    pub mirror_x: bool,
    #[serde(default)]
    pub mirror_y: bool,
    #[serde(default)]
    pub bgr: bool,
    #[serde(default)]
    pub invert: bool,
    /// A backlight on a PMIC rail: the voltages the firmware dims it across (mV).
    pub backlight_mv: Option<[u16; 2]>,
    /// `panel`: no backlight, the panel's own brightness (an AMOLED's WRDISBV).
    pub backlight: Option<String>,
    /// A quad SPI panel's set-up table (`dcs_qspi::init`; default: the controller's), or an
    /// RGB panel's (`rgb_panel::init`).
    pub table: Option<String>,
    /// ... and the one taken where RDDID reads `id` (the glass's revision).
    pub rddid: Option<crate::Rddid>,
    /// An RGB panel: its stream's timing (`rgb_panel::timing`), COLMOD's bits a pixel (16 or
    /// 18), the lines each internal-RAM bounce buffer holds.
    pub timing: Option<String>,
    pub colmod: Option<u8>,
    pub bounce_lines: Option<u16>,
    /// A MIPI-DSI panel's lane bit rate, Mbps (its table and timing name `dsi_panel`'s).
    pub lane_mbps: Option<u16>,
    /// An OLED's contrast (81h; default 127).
    pub contrast: Option<u8>,
    /// An e-paper's picture on the glass: 0, 90, 180 or 270 (a quarter turn counter-clockwise).
    #[serde(default)]
    pub rotation: u16,
    /// An e-paper's glass pixels per picture pixel, along each side (1 or 2).
    pub scale: Option<u16>,
}

/// The status light: a strip of the wiring, or a named line with a plain LED on it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LightFile {
    pub strip: Option<String>,
    pub line: Option<String>,
    /// The strip's LEDs: `ws2812` (the default) or `sk6812`.
    pub chip: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputFile {
    pub touch: Option<String>,
    pub touch_size: Option<[u16; 2]>,
    #[serde(default)]
    pub touch_keys: Vec<String>,
    /// The keys the UI reads, as A, B, C (default: every key on a SoC pin, in the wiring's
    /// order). With a knob the one key is its push.
    pub keys: Option<Vec<String>>,
    /// The encoder that is the knob, where the wiring has more than one.
    pub knob: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioFile {
    pub codec: Option<String>,
    pub mic: Option<String>,
    pub speaker: Option<String>,
    pub duplex: Option<String>,
    pub echo_ref: Option<String>,
    pub tdm: Option<u8>,
    pub mic_slot: Option<u8>,
    pub ref_slot: Option<u8>,
    /// The codecs' MCLK from a clock generator: `"<part>.clk<n>"`, and the part's crystal.
    pub mclk: Option<String>,
    pub mclk_xtal_hz: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdcFile {
    /// The ADC's inputs (from 1) with a microphone on them.
    pub mic_inputs: Vec<u8>,
    pub mic_db: u8,
    pub mic_loud_db: u8,
    pub ref_db: u8,
}

// ------------------------------------------------------------------------------------------
// Lines as the firmware takes them

/// What a line comes to: a SoC pin, a pin or rail of a part, or a fixed level; `high` is the
/// level that asserts it.
#[derive(Clone, Debug, PartialEq)]
pub enum Resolved {
    Soc { pin: u8, high: bool },
    At { at: String, high: bool },
    Fixed(bool),
}

impl Wiring {
    /// A line down to one thing the firmware can switch. In `all`, a power chip's `on` and
    /// `high` are dropped: they hold while the firmware runs.
    pub fn resolve(&self, line: &Line) -> Result<Resolved, String> {
        self.resolve_in(line, 0)
    }

    fn resolve_in(&self, line: &Line, depth: u8) -> Result<Resolved, String> {
        if depth > 8 {
            return Err("lines name each other in a loop".into());
        }
        match line {
            Line::Pin(p) => match self.expander_line.iter().find(|e| e.line == *p) {
                Some(e) => self.source(&e.from, depth),
                None => Ok(Resolved::Soc {
                    pin: *p,
                    high: true,
                }),
            },
            Line::Name(n) => self.source(n, depth),
            Line::Spec(s) => {
                let inner = match (&s.from, s.all.as_slice()) {
                    (Some(f), []) => self.source(f, depth)?,
                    (None, all) if !all.is_empty() => {
                        let mut terms = Vec::new();
                        for l in all {
                            match self.resolve_in(l, depth + 1)? {
                                Resolved::Fixed(true) => {}
                                r => terms.push(r),
                            }
                        }
                        match terms.len() {
                            0 => Resolved::Fixed(true),
                            1 => terms.remove(0),
                            _ => {
                                return Err(
                                    "all of several lines: name each one the firmware switches"
                                        .into(),
                                )
                            }
                        }
                    }
                    _ => return Err("a line table has `from` or `all`".into()),
                };
                Ok(if s.active == Some(Level::Low) {
                    invert(inner)
                } else {
                    inner
                })
            }
        }
    }

    fn source(&self, name: &str, depth: u8) -> Result<Resolved, String> {
        if let Some(l) = self.lines.get(name) {
            return self.resolve_in(l, depth + 1);
        }
        if let Some(n) = name.strip_prefix("gpio").and_then(|n| n.parse::<u8>().ok()) {
            return Ok(Resolved::Soc { pin: n, high: true });
        }
        match name {
            "high" => return Ok(Resolved::Fixed(true)),
            "low" => return Ok(Resolved::Fixed(false)),
            _ => {}
        }
        let (part, out) = name
            .split_once('.')
            .ok_or_else(|| format!("no line {name:?}"))?;
        let p = self
            .part
            .iter()
            .find(|p| p.id == part)
            .ok_or_else(|| format!("{name:?}: no part {part:?}"))?;
        // (the SoC runs only while its power chip is on)
        if out == "on"
            && p.chip
                .as_deref()
                .is_some_and(|c| chip_kind(c) == Some("pmic"))
        {
            return Ok(Resolved::Fixed(true));
        }
        Ok(Resolved::At {
            at: name.into(),
            high: true,
        })
    }
}

fn invert(r: Resolved) -> Resolved {
    match r {
        Resolved::Soc { pin, high } => Resolved::Soc { pin, high: !high },
        Resolved::At { at, high } => Resolved::At { at, high: !high },
        Resolved::Fixed(v) => Resolved::Fixed(!v),
    }
}

// ------------------------------------------------------------------------------------------
// From the file to the generator's board

/// UART0's pins, the SoC's own (its USB bridge), and the USB Serial/JTAG's.
fn console_pins(soc: &str, console: &str) -> Result<Vec<(&'static str, u8, bool)>, String> {
    Ok(match (soc, console) {
        ("esp32", "uart") => vec![("tx", 1, true), ("rx", 3, false)],
        ("esp32s3", "uart") => vec![("tx", 43, true), ("rx", 44, false)],
        ("esp32p4", "uart") => vec![("tx", 37, true), ("rx", 38, false)],
        ("esp32s3", "usb-serial-jtag") => vec![("dm", 19, true), ("dp", 20, true)],
        _ => return Err(format!("station.console {console:?} on a {soc}")),
    })
}

impl File {
    pub fn into_board(self) -> Result<Board, String> {
        let File {
            board,
            chip,
            wiring,
            station,
        } = self;
        if let Some(v) = &board.verified {
            if v != "hardware" && v != "emulator" {
                return Err(format!("board.verified {v:?}: hardware or emulator"));
            }
        }
        let st = &station;
        // ---- buses: the wiring's, run as the station says; a PDM microphone and an amplifier
        // on one I2S bus are two of the ESP32's ports (PDM input only on I2S0)
        let mut bus = BTreeMap::new();
        let mut shared_pins: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for id in st.bus.keys() {
            if !wiring.bus.iter().any(|b| &b.id == id) {
                return Err(format!("station.bus.{id}: no bus {id:?} in the wiring"));
            }
        }
        // an RGB panel's controller: its set-up bus (bit-banged lines, no peripheral) and the
        // bus of its pixels
        let rgb_part = wiring
            .part
            .iter()
            .find(|p| p.chip.as_deref().and_then(crate::rgb_chip).is_some());
        let rgb_bus = wiring.bus.iter().find(|b| b.kind == "rgb").map(|b| b.id.clone());
        let setup_bus = rgb_part
            .and_then(|p| p.bus.as_ref())
            .filter(|b| wiring.bus.iter().any(|w| &w.id == *b && w.kind == "spi"));
        let setup_line = |l: &Line| -> Result<SetupLine, String> {
            match wiring.resolve(l)? {
                Resolved::Soc { pin, .. } => Ok(SetupLine::Soc(pin)),
                Resolved::At { at, .. } => Ok(SetupLine::At(at)),
                Resolved::Fixed(_) => Err("an RGB panel's set-up line is fixed".into()),
            }
        };
        let mut setup_pins: (Option<SetupLine>, Option<SetupLine>) = (None, None);
        for b in &wiring.bus {
            let use_ = st.bus.get(&b.id);
            if Some(&b.id) == setup_bus {
                let pin = |n: &str, p: Option<u8>| -> Result<Option<SetupLine>, String> {
                    match (p, b.lines.get(n)) {
                        (Some(p), _) => setup_line(&Line::Pin(p)).map(Some),
                        (None, Some(l)) => setup_line(l).map(Some),
                        (None, None) => Ok(None),
                    }
                };
                setup_pins = (pin("sclk", b.sclk)?, pin("mosi", b.mosi)?);
                continue;
            }
            if !b.lines.is_empty() {
                return Err(format!("bus {}: lines on a part only on an RGB panel's set-up bus", b.id));
            }
            let mut pins: Vec<(&'static str, u8, bool)> = Vec::new();
            let mut add = |name, pin: Option<u8>, drives| {
                if let Some(p) = pin {
                    pins.push((name, p, drives));
                }
            };
            let pdm = wiring
                .part
                .iter()
                .find(|p| p.i2s.as_ref() == Some(&b.id) && p.chip.as_deref() == Some("microphone"));
            if b.kind == "i2s" {
                if let Some(mic) = pdm {
                    let ws =
                        b.ws.ok_or_else(|| format!("bus {}: a PDM clock needs ws", b.id))?;
                    let din = mic
                        .din
                        .or(b.din)
                        .ok_or_else(|| format!("part.{}: no din", mic.id))?;
                    let (m, s) = (format!("{}_mic", b.id), format!("{}_spk", b.id));
                    bus.insert(
                        m.clone(),
                        Bus {
                            kind: "i2s".into(),
                            port: Some(0),
                            khz: None,
                            mhz: None,
                            pins: vec![("clk", ws, true), ("din", din, false)],
                        },
                    );
                    let mut spk = Vec::new();
                    for (n, p) in [("bclk", b.bclk), ("ws", b.ws), ("dout", b.dout)] {
                        if let Some(p) = p {
                            spk.push((n, p, true));
                        }
                    }
                    bus.insert(
                        s.clone(),
                        Bus {
                            kind: "i2s".into(),
                            port: Some(1),
                            khz: None,
                            mhz: None,
                            pins: spk,
                        },
                    );
                    shared_pins.insert(ws.to_string(), vec![format!("{m}.clk"), format!("{s}.ws")]);
                    continue;
                }
            }
            add("sda", b.sda, true);
            add("scl", b.scl, true);
            add("sclk", b.sclk, true);
            add("mosi", b.mosi, true);
            add("miso", b.miso, false);
            add("mclk", b.mclk, true);
            add("bclk", b.bclk, true);
            add("ws", b.ws, true);
            add("dout", b.dout, true);
            add("din", b.din, false);
            add("tx", b.tx, true);
            add("rx", b.rx, false);
            add("clk", b.clk, true);
            add("cmd", b.cmd, true);
            add("wr", b.wr, true);
            add("pclk", b.pclk, true);
            add("de", b.de, true);
            add("hsync", b.hsync, true);
            add("vsync", b.vsync, true);
            const D: [&str; 16] = [
                "d0", "d1", "d2", "d3", "d4", "d5", "d6", "d7", "d8", "d9", "d10", "d11", "d12",
                "d13", "d14", "d15",
            ];
            let most = match b.kind.as_str() {
                "rgb" => 16,
                "i80" => 8,
                _ => 4,
            };
            if b.data.len() > most {
                return Err(format!("bus {}: at most {most} data lines on a {} bus", b.id, b.kind));
            }
            for (k, d) in b.data.iter().enumerate() {
                if *d != 255 {
                    add(D[k], Some(*d), true);
                }
            }
            bus.insert(
                b.id.clone(),
                Bus {
                    kind: b.kind.clone(),
                    port: use_.and_then(|u| u.port),
                    khz: use_.and_then(|u| u.khz),
                    mhz: use_.and_then(|u| u.mhz),
                    pins,
                },
            );
        }
        let mut console = Console::default();
        if let Some(c) = &st.console {
            let name = if c == "uart" { "uart" } else { "usb" };
            if bus.contains_key(name) {
                return Err(format!(
                    "station.console: the wiring has a bus {name:?} already"
                ));
            }
            bus.insert(
                name.into(),
                Bus {
                    kind: c.clone(),
                    port: Some(0),
                    khz: None,
                    mhz: None,
                    pins: console_pins(&chip.soc, c)?,
                },
            );
            if name == "uart" {
                console.uart = Some(name.into());
            } else {
                console.usb = Some(name.into());
            }
        }
        // ---- named lines: those the firmware can switch; the others only if nothing it uses
        // names them
        let mut line: BTreeMap<String, Named> = BTreeMap::new();
        let mut unusable: BTreeMap<String, String> = BTreeMap::new();
        let take = |name: &str,
                    l: &Line,
                    line: &mut BTreeMap<String, Named>,
                    unusable: &mut BTreeMap<String, String>| {
            match wiring
                .resolve(l)
                .and_then(|r| usable(&wiring, &r).map(|_| r))
            {
                Ok(Resolved::Soc { pin, high }) => {
                    line.insert(
                        name.into(),
                        Named {
                            pin: Some(pin),
                            at: None,
                            high,
                            mv: None,
                        },
                    );
                }
                Ok(Resolved::At { at, high }) => {
                    line.insert(
                        name.into(),
                        Named {
                            pin: None,
                            at: Some(at),
                            high,
                            mv: None,
                        },
                    );
                }
                Ok(Resolved::Fixed(v)) => {
                    unusable.insert(
                        name.into(),
                        format!("always {}", if v { "on" } else { "off" }),
                    );
                }
                Err(e) => {
                    unusable.insert(name.into(), e);
                }
            }
        };
        for (name, l) in &wiring.lines {
            take(name, l, &mut line, &mut unusable);
        }
        // ---- parts; a line written in place on a part: its own pin (the part's driver
        // drives it), or a line the board switches
        let mut part = BTreeMap::new();
        for p in &wiring.part {
            let mut lref = |field: &str, l: &Option<Line>| -> Result<Option<LineRef>, String> {
                let Some(l) = l.as_ref() else { return Ok(None) };
                if let Line::Name(n) = l {
                    if line.contains_key(n) {
                        return Ok(Some(LineRef::Named(n.clone())));
                    }
                    if let Some(e) = unusable.get(n) {
                        return Ok(Some(LineRef::Unusable(format!("line {n:?}: {e}"))));
                    }
                }
                let at = format!("part.{}.{field}", p.id);
                Ok(match wiring.resolve(l) {
                    Ok(Resolved::Soc { pin, high }) if field != "backlight" => {
                        Some(LineRef::Pin(PinLine {
                            pin,
                            high,
                            pull_up: false,
                        }))
                    }
                    Ok(Resolved::Fixed(true)) => None,
                    Ok(Resolved::Fixed(false)) if field == "backlight" => None,
                    Err(e) if matches!(l, Line::Name(_)) => return Err(format!("{at}: {e}")),
                    _ => {
                        // (a line in place the board switches: named after the part's pin)
                        let name = format!("{}_{field}", p.id);
                        if line.contains_key(&name) || unusable.contains_key(&name) {
                            return Err(format!("{at}: name it, or rename the line {name:?}"));
                        }
                        take(&name, l, &mut line, &mut unusable);
                        Some(match unusable.get(&name) {
                            Some(e) => LineRef::Unusable(format!("{at}: {e}")),
                            None => LineRef::Named(name),
                        })
                    }
                })
            };
            // (an ST7701S on a DSI bus is a MIPI-DSI panel, not an RGB one)
            let on_dsi = p.bus.as_ref().is_some_and(|b| bus.get(b).is_some_and(|b| b.kind == "dsi"));
            let rgb = p.chip.as_deref().and_then(crate::rgb_chip).is_some() && !on_dsi;
            let cs = match &p.cs {
                // (an RGB panel's chip select is a line of its set-up bus)
                _ if rgb => None,
                None => None,
                Some(Line::Pin(n)) => Some(*n),
                Some(_) => return Err(format!("part.{}: cs on a SoC pin only", p.id)),
            };
            let reset = lref("reset", &p.reset)?;
            let supply = lref("supply", &p.supply)?;
            let enable = lref("enable", &p.enable)?;
            let backlight = lref("backlight", &p.backlight)?;
            let bus_power = lref("bus_power", &p.bus_power)?;
            // an ES7210's inputs: the microphones the station names, the reference the wiring's
            let mut inputs = Vec::new();
            let mics = match (&st.adc, &st.audio.mic) {
                (Some(a), Some(m)) if m == &p.id => a.mic_inputs.clone(),
                _ => vec![],
            };
            let top = mics
                .iter()
                .chain(&p.echo_inputs)
                .copied()
                .max()
                .unwrap_or(0);
            for k in 1..=top {
                inputs.push(
                    if p.echo_inputs.contains(&k) {
                        "ref"
                    } else if mics.contains(&k) {
                        "mic"
                    } else {
                        "none"
                    }
                    .to_string(),
                );
            }
            let pdm_bus = |dir: &str| {
                p.i2s
                    .as_ref()
                    .filter(|b| bus.contains_key(&format!("{b}_{dir}")))
                    .map(|b| format!("{b}_{dir}"))
            };
            let (pbus, i2s) = match p.chip.as_deref() {
                Some("microphone") => (pdm_bus("mic"), None),
                _ if p.dout.is_some() && p.bus.is_none() && pdm_bus("spk").is_some() => {
                    (pdm_bus("spk"), None)
                }
                _ if rgb => (
                    Some(rgb_bus.clone().ok_or_else(|| {
                        format!("part.{}: an RGB panel needs a bus of kind rgb (its pixels' pins)", p.id)
                    })?),
                    None,
                ),
                _ => (p.bus.clone(), p.i2s.clone()),
            };
            part.insert(
                p.id.clone(),
                Part {
                    chip: p.chip.clone().unwrap_or_default(),
                    bus: pbus,
                    addr: p.address,
                    i2s,
                    variant: p.variant.clone(),
                    din: p.din,
                    channel: p.channel.clone(),
                    cs,
                    dc: p.dc,
                    reset,
                    // a chip's INT is low while asserted; BUSY gets the SoC's pull-up (a panel
                    // without power reads busy)
                    int: p.int.map(|pin| {
                        LineRef::Pin(PinLine {
                            pin,
                            high: false,
                            pull_up: false,
                        })
                    }),
                    busy: p.busy.map(|pin| {
                        LineRef::Pin(PinLine {
                            pin,
                            high: true,
                            pull_up: true,
                        })
                    }),
                    supply,
                    enable,
                    backlight,
                    bus_power,
                    inputs,
                },
            );
        }
        // ---- the power-up's lines: named, or a source written in place
        for step in &st.power.up {
            if let crate::PowerStep::Line { line: n, .. } = step {
                if !line.contains_key(n) && !wiring.lines.contains_key(n) {
                    take(
                        &n.replace('.', "_"),
                        &Line::Name(n.clone()),
                        &mut line,
                        &mut unusable,
                    );
                }
            }
        }
        let up = st
            .power
            .up
            .iter()
            .map(|s| match s {
                crate::PowerStep::Line { line: n, on } if !wiring.lines.contains_key(n) => {
                    crate::PowerStep::Line {
                        line: n.replace('.', "_"),
                        on: *on,
                    }
                }
                other => other.clone(),
            })
            .collect::<Vec<_>>();
        for s in &up {
            if let crate::PowerStep::Line { line: n, .. } = s {
                if let Some(e) = unusable.get(n) {
                    return Err(format!("station.power.up: line {n:?}: {e}"));
                }
            }
        }
        // ---- an RGB panel's set-up lines: SoC pins shared with its pixels are taken by the
        // stream only after the set-up
        let setup = match (rgb_part, setup_bus) {
            (Some(p), Some(_)) => {
                let cs = p.cs.as_ref().map(&setup_line).transpose()?;
                match (cs, setup_pins.0.clone(), setup_pins.1.clone()) {
                    (Some(cs), Some(scl), Some(sda)) => Some(Setup { cs, scl, sda }),
                    _ => return Err(format!("part.{}: the 3-wire set-up needs cs, and the bus's sclk and mosi", p.id)),
                }
            }
            (Some(p), None) if p.cs.is_some() => {
                return Err(format!("part.{}: a chip select without a set-up bus", p.id))
            }
            _ => None,
        };
        if let (Some(s), Some(rb)) = (&setup, &rgb_bus) {
            for (name, l) in [("cs", &s.cs), ("scl", &s.scl), ("sda", &s.sda)] {
                if let SetupLine::Soc(g) = l {
                    if let Some((d, _, _)) = bus[rb].pins.iter().find(|(_, p, _)| p == g) {
                        shared_pins.insert(g.to_string(), vec![format!("{rb}.{d}"), format!("screen.setup_{name}")]);
                    }
                }
            }
        }
        // ---- the screen and its backlight
        let screen = match &st.screen {
            None => None,
            Some(s) => {
                let p = part
                    .get(&s.part)
                    .ok_or_else(|| format!("station.screen: no part {:?}", s.part))?;
                let backlight = match &p.backlight {
                    None => None,
                    Some(LineRef::Named(n)) => Some(n.clone()),
                    Some(LineRef::Unusable(e)) => {
                        return Err(format!("the screen's backlight: {e}"))
                    }
                    Some(LineRef::Pin(_)) => unreachable!(),
                };
                let panel_brightness = match s.backlight.as_deref() {
                    None => false,
                    Some("panel") => true,
                    Some(other) => {
                        return Err(format!("station.screen.backlight {other:?}: \"panel\" (else the wiring's backlight line)"))
                    }
                };
                match (&backlight, s.backlight_mv) {
                    (Some(n), Some(mv)) => line.get_mut(n).unwrap().mv = Some(mv),
                    (None, Some(_)) => {
                        return Err("station.screen.backlight_mv: no backlight".into())
                    }
                    _ => {}
                }
                Some(Screen {
                    part: s.part.clone(),
                    pixels: s.pixels,
                    color: s.color.clone(),
                    refresh: s.refresh.clone(),
                    backlight,
                    panel_brightness,
                    corner_radius: s.corner_radius,
                    offset: s.offset,
                    swap_xy: s.swap_xy,
                    mirror_x: s.mirror_x,
                    mirror_y: s.mirror_y,
                    bgr: s.bgr,
                    invert: s.invert,
                    table: s.table.clone(),
                    rddid: s.rddid.clone(),
                    timing: s.timing.clone(),
                    colmod: s.colmod.unwrap_or(16),
                    bounce_lines: s.bounce_lines.unwrap_or(10),
                    lane_mbps: s.lane_mbps,
                    setup,
                    contrast: s.contrast.unwrap_or(127),
                    rotation: s.rotation,
                    scale: s.scale.unwrap_or(1),
                })
            }
        };
        // ---- the status light
        let light = match &st.light {
            None => None,
            Some(l) => Some(match (&l.strip, &l.line) {
                (Some(id), None) => {
                    let s =
                        wiring.strip.iter().find(|s| &s.id == id).ok_or_else(|| {
                            format!("station.light: no strip {id:?} in the wiring")
                        })?;
                    let chip = l.chip.clone().unwrap_or_else(|| "ws2812".into());
                    if chip != "ws2812" && chip != "sk6812" {
                        return Err(format!("station.light.chip {chip:?}: ws2812 or sk6812"));
                    }
                    crate::Light::Strip {
                        id: id.clone(),
                        pin: s.pin,
                        leds: s.leds,
                        chip,
                    }
                }
                (None, Some(n)) if l.chip.is_none() => {
                    if !line.contains_key(n) {
                        return Err(match unusable.get(n) {
                            Some(e) => format!("station.light: line {n:?}: {e}"),
                            None => format!("station.light: no line {n:?}"),
                        });
                    }
                    crate::Light::Line(n.clone())
                }
                _ => return Err("station.light: a strip (and its chip) or a line".into()),
            }),
        };
        // ---- input: the touch panel's range and mounting are the wiring's
        let mut input = Input::default();
        if let Some(t) = &st.input.touch {
            let wp = wiring
                .part
                .iter()
                .find(|p| &p.id == t)
                .ok_or_else(|| format!("station.input: no part {t:?}"))?;
            let mount = wp.mount.as_ref();
            input = Input {
                touch: Some(t.clone()),
                touch_area: wp.size.or(board.touch),
                touch_mirror_x: mount.is_some_and(|m| m.mirror_x),
                touch_mirror_y: mount.is_some_and(|m| m.mirror_y),
                touch_swap_xy: mount.is_some_and(|m| m.swap_xy),
                touch_size: st.input.touch_size,
                touch_keys: st.input.touch_keys.clone(),
                keys: vec![],
                knob: None,
            };
        } else if st.input.touch_size.is_some() || !st.input.touch_keys.is_empty() {
            return Err("station.input: touch keys without a touch panel".into());
        }
        // the keys the UI reads: those named (on a SoC pin or an expander's input), else every
        // key on a SoC pin; the knob
        // (`pmic`: the PMIC's power key, the last)
        let pmic_key = st.input.keys.as_ref().is_some_and(|k| k.last().is_some_and(|k| k == "pmic"));
        let keys: Vec<&WKey> = match &st.input.keys {
            Some(ids) => ids
                .iter()
                .filter(|id| !(pmic_key && *id == "pmic"))
                .map(|id| {
                    wiring
                        .key
                        .iter()
                        .find(|k| {
                            &k.id == id
                                && (k.pin.is_some()
                                    || k.expander.is_some()
                                    || k.ladder.is_some()
                                    || k.keypad.is_some())
                        })
                        .ok_or_else(|| format!("station.input.keys: no key {id:?} on a pin, an expander, a ladder or a keypad"))
                })
                .collect::<Result<_, _>>()?,
            None => wiring.key.iter().filter(|k| k.pin.is_some()).collect(),
        };
        for k in keys {
            let at = match (&k.expander, k.input) {
                (Some(e), Some(i)) => Some(format!("{e}.p{i}")),
                (None, None) => None,
                _ => return Err(format!("wiring.key.{}: expander and input", k.id)),
            };
            let ladder = match (k.ladder, k.volts) {
                (Some(pad), Some(v)) => Some((pad, v)),
                (None, None) => None,
                _ => return Err(format!("wiring.key.{}: ladder and volts", k.id)),
            };
            let keypad = match (&k.keypad, k.cell) {
                (Some(part), Some(cell)) => Some((part.clone(), cell)),
                (None, None) => None,
                _ => return Err(format!("wiring.key.{}: keypad and cell", k.id)),
            };
            // (a key to ground gets the SoC's pull-up)
            input.keys.push(Key {
                id: k.id.clone(),
                pin: k.pin,
                at,
                ladder,
                keypad,
                pmic: false,
                high: k.active == Some(Level::High),
            });
        }
        if pmic_key {
            input.keys.push(Key {
                id: "pmic".into(),
                pin: None,
                at: None,
                ladder: None,
                keypad: None,
                pmic: true,
                high: true,
            });
        }
        let mut knobs = wiring
            .key
            .iter()
            .filter_map(|k| Some((k.id.clone(), k.encoder?)))
            .filter(|(id, _)| st.input.knob.as_ref().is_none_or(|k| k == id));
        input.knob = knobs.next();
        if knobs.next().is_some() {
            return Err("wiring.key: two encoders: name the knob (station.input.knob)".into());
        }
        if st.input.knob.is_some() && input.knob.is_none() {
            return Err("station.input.knob: no such encoder".into());
        }
        // ---- power
        let battery = match st.power.battery.as_deref() {
            None => None,
            Some("pmic") => Some(Battery::Part(
                st.power
                    .pmic
                    .clone()
                    .ok_or("station.power.battery: no pmic")?,
            )),
            Some("adc") => {
                let b = wiring
                    .battery
                    .as_ref()
                    .ok_or("station.power.battery: no battery in the wiring")?;
                Some(Battery::Adc {
                    adc: b.pin,
                    divider: (1.0 / b.ratio).round() as u32,
                })
            }
            Some(other) => return Err(format!("station.power.battery {other:?}: pmic or adc")),
        };
        let power = Power {
            pmic: st.power.pmic.clone(),
            keep_on: st.power.keep_on.clone(),
            latch: st.power.latch.clone(),
            off_key: st.power.off_key.clone(),
            off_ms: st.power.off_ms,
            battery,
            up,
        };
        let a = &st.audio;
        let audio = Audio {
            codec: a.codec.clone(),
            mic: a.mic.clone(),
            speaker: a.speaker.clone(),
            duplex: a.duplex.clone(),
            echo_ref: a.echo_ref.clone(),
            tdm: a.tdm,
            mic_slot: a.mic_slot,
            ref_slot: a.ref_slot,
            mclk: a.mclk.clone(),
            mclk_xtal_hz: a.mclk_xtal_hz,
        };
        let driven: Vec<(u8, String)> = wiring
            .input
            .iter()
            .filter_map(|i| Some((i.to.strip_prefix("gpio")?.parse().ok()?, i.to.clone())))
            .collect();
        let station = Station {
            id: station.id,
            name: station.name,
            mic_rates: station.mic_rates,
            speaker_rates: station.speaker_rates,
            ui: station.ui,
            codec: station.codec,
            adc: station.adc.map(|a| crate::AdcTuning {
                mic_db: a.mic_db,
                mic_loud_db: a.mic_loud_db,
                ref_db: a.ref_db,
            }),
        };
        Ok(Board {
            board,
            chip,
            bus,
            shared_pins,
            part,
            line,
            driven,
            power,
            screen,
            light,
            input,
            audio,
            console,
            station,
            wiring,
        })
    }
}

/// A line on a part the firmware has code for (`<pmic>.on` and a hook's outputs are not).
fn usable(w: &Wiring, r: &Resolved) -> Result<(), String> {
    if let Resolved::At { at, .. } = r {
        let (part, _) = at.split_once('.').unwrap();
        let chip = w
            .part
            .iter()
            .find(|p| p.id == part)
            .and_then(|p| p.chip.as_deref());
        if chip.and_then(line_host).is_none() {
            return Err(format!(
                "{at:?}: the firmware switches no lines on {part:?}"
            ));
        }
    }
    Ok(())
}
