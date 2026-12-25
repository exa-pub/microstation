//! A board as one value: the `Desc` of `firmware/src/assemble/table.rs`, as a Rust expression.
//! An image of one board has its own as a constant; a shared image has those of all its boards,
//! with their pins and peripherals as numbers (`Wires`).
use std::fmt::Write as _;

use crate::{
    chip_kind, dcs_table, dsi_chip, epd_spec, i2c_amp, line_host, qspi_chip, rail, rgb_chip, touch_driver, Battery, Bus, Key, Line, LineRef, Part, PowerStep, Board,
    SetupLine,
};

/// No such pin (`table::NO_PIN`).
const NO_PIN: u8 = 0xff;

impl Board {
    /// The board's `Desc`; `shared`: with its `Wires`.
    pub fn desc(&self, shared: bool) -> Result<String, String> {
        let mut o = String::from("Desc {\n");
        let mut field = |name: &str, value: String| {
            let _ = writeln!(o, "    {name}: {value},");
        };
        field("caps", self.caps("station::platform"));
        let ops = self.power_ops()?;
        field("power_up", format!("&[\n{}    ]", ops.iter().map(|o| format!("        {o},\n")).collect::<String>()));
        field("expanders", format!("&[{}]", self.expander_items()?.join(", ")));
        field("pmic", self.pmic_desc()?);
        field("backlight", self.backlight_desc()?);
        field("screen", self.screen_desc()?);
        field("touch", self.touch_desc()?);
        field("keys", self.keys_desc()?);
        field("audio", self.audio_desc()?);
        field("rtc", self.rtc_desc()?);
        if shared {
            field("wires", self.wires()?);
            let ui: String = self.ui_profile()?.split('-').map(rail).collect();
            field("ui", format!("Ui::{ui}"));
        }
        o.push('}');
        Ok(o)
    }

    /// A line on a part, as `lines::Remote`.
    pub(crate) fn remote(&self, name: &str, line: &Line) -> Result<String, String> {
        Ok(format!(
            "Remote {{ at: {}, high: {}, bus: {} }}",
            self.remote_at(name, line)?,
            line.active_high(),
            self.line_bus(self.line_at(line).unwrap().0)
        ))
    }

    /// The IO expanders, set up with every output line at its "off" level.
    fn expander_items(&self) -> Result<Vec<String>, String> {
        let mut items = Vec::new();
        for (ename, part) in self.expanders() {
            let (mut outputs, mut levels) = (0u16, 0u16);
            for line in self.line.values() {
                if let Some((p, pin)) = self.line_at(line) {
                    if std::ptr::eq(p, part) {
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
            items.push(format!(
                "Expander {{ chip: {chip}, addr: {addr:#04x}, outputs: {outputs:#06x}, levels: {levels:#06x}, bus: {} }}",
                self.line_bus(part)
            ));
        }
        Ok(items)
    }

    /// The power-up sequence: register steps to the PMIC, lines on parts, SoC lines after their
    /// first level, an expander's set-up before its first line.
    fn power_ops(&self) -> Result<Vec<String>, String> {
        let exps = self.expanders();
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
                        ops.push(format!("PowerOp::Line({}, {on})", self.remote(name, line)?));
                    }
                }
            }
        }
        for (k, done) in exp_done.iter().enumerate() {
            if !done {
                ops.push(format!("PowerOp::Expander({k})"));
            }
        }
        Ok(ops)
    }

    fn pmic_desc(&self) -> Result<String, String> {
        let Some(p) = &self.power.pmic else {
            return Ok("Pmic { chip: PmicChip::None, addr: 0, keep_on: 0 }".into());
        };
        let pmic = &self.part[p];
        let (chip, bit): (&str, fn(&str) -> String) = match line_host(&pmic.chip) {
            Some("axp192") => ("Axp192", |r| format!("axp192::Output::{} as u8", rail(r))),
            Some("axp2101") => ("Axp2101", |r| format!("axp2101::Rail::{}.enable().1", rail(r))),
            Some("m5pm1") => ("M5pm1", |r| format!("m5pm1::Switch::{}.bit()", rail(r))),
            _ => return Err(format!("power.pmic: {:?} is not a PMIC", pmic.chip)),
        };
        let bits: Vec<String> = self.power.keep_on.iter().map(|r| bit(r)).collect();
        Ok(format!(
            "Pmic {{ chip: PmicChip::{chip}, addr: {:#04x}, keep_on: {} }}",
            pmic.addr.ok_or("power.pmic: its address")?,
            if bits.is_empty() { "0".into() } else { bits.join(" | ") }
        ))
    }

    fn backlight_desc(&self) -> Result<String, String> {
        let kind = self.backlight_kind()?;
        let Some(name) = &self.screen.backlight else {
            return Ok(match kind {
                Some(_) => "Backlight::Panel".into(),
                None => "Backlight::None".into(),
            });
        };
        let line = &self.line[name];
        if line.mv.is_some() && kind != Some("pmic-mv") {
            return Err(format!("line.{name}: a voltage range on what is no PMIC rail"));
        }
        Ok(match kind {
            Some("pwm") => format!("Backlight::Pwm {{ high: {} }}", line.active_high()),
            Some("expander-pwm") => format!("Backlight::Part({})", self.remote(name, line)?),
            Some("pmic-mv") => {
                let (part, pin) = self.line_at(line).unwrap();
                let [lo, hi] = line.mv.unwrap();
                let r = match (line_host(&part.chip), rail(pin)) {
                    (Some("axp192"), r) if r.starts_with("Dcdc") => format!("MvRail::Dcdc(axp192::Dcdc::{r})"),
                    (Some("axp192"), _) => return Err(format!("line.{name}: a voltage range on {pin}: only DC-DC rails")),
                    (_, r) => format!("MvRail::Rail(axp2101::Rail::{r})"),
                };
                format!("Backlight::PmicMv({r}, {lo}, {hi}, {})", self.remote(name, line)?)
            }
            _ => format!("Backlight::Line({})", self.remote(name, line)?),
        })
    }

    fn screen_desc(&self) -> Result<String, String> {
        let s = &self.screen;
        let part = &self.part[&s.part];
        let bus = part.bus.as_ref().map(|b| &self.bus[b]);
        let kind = bus.map_or("", |b| b.kind.as_str());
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
            let hz = bus.and_then(|b| b.mhz).ok_or("screen: its bus needs mhz (station.bus)")? * 1_000_000;
            return Ok(format!(
                "Screen::Dcs(Dcs {{ hz: {hz}, table: dcs_spi::init::{table}, panel: dcs_spi::Panel {{ width: {}, height: {}, x_offset: {}, y_offset: {}, madctl: {}, invert: {} }}, soft_reset: {} }})",
                s.pixels[0], s.pixels[1], s.offset[0], s.offset[1],
                if madctl.is_empty() { "0".into() } else { madctl.join(" | ") },
                s.invert, part.reset.is_none()
            ));
        }
        if let Some((ctl, default)) = qspi_chip(&part.chip) {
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
            let hz = bus.and_then(|b| b.mhz).ok_or("screen: its bus needs mhz (station.bus)")? * 1_000_000;
            return Ok(format!(
                "Screen::Qspi(Qspi {{ hz: {hz}, chip: dcs_qspi::chip::{ctl}, table: dcs_qspi::init::{table}, panel: dcs_qspi::Panel {{ width: {}, height: {}, x_offset: {}, y_offset: {}, madctl: {}, invert: {} }}, rddid: {rddid}, soft_reset: {} }})",
                s.pixels[0], s.pixels[1], s.offset[0], s.offset[1],
                if madctl.is_empty() { "0".into() } else { madctl.join(" | ") },
                s.invert, part.reset.is_none()
            ));
        }
        if let c @ ("ssd1306" | "sh1106") = part.chip.as_str() {
            let [mut gw, mut gh] = s.pixels;
            if s.swap_xy {
                (gw, gh) = (gh, gw);
            }
            return Ok(format!(
                "Screen::Oled(Oled {{ addr: {:#04x}, panel: ssd1306::Panel {{ chip: ssd1306::Chip::{}, width: {gw}, height: {gh}, x_offset: {}, mirror_x: {}, mirror_y: {}, swap_xy: {}, contrast: {}, invert: {} }} }})",
                part.addr.ok_or("screen: the OLED's address")?,
                rail(c),
                s.offset[0], s.mirror_x, s.mirror_y, s.swap_xy, s.contrast, s.invert
            ));
        }
        if let Some(ctor) = epd_spec(&part.chip) {
            let hz = bus.and_then(|b| b.mhz).ok_or("screen: its bus needs mhz (station.bus)")? * 1_000_000;
            let [gw, gh] = s.pixels.map(|v| v * s.scale);
            let rotation = format!("ssd16xx::Rotation::R{}", s.rotation);
            let glass = format!("ssd16xx::Glass::of_logical({gw}, {gh}, {rotation})");
            let chip = if ctor == "ssd2683" {
                format!("Ssd2683(ssd16xx::ssd2683::Config {{ rotation: {rotation}, ..ssd16xx::ssd2683::Config::new({glass}) }})")
            } else {
                format!("Ssd16xx(ssd16xx::PanelConfig {{ rotation: {rotation}, ..ssd16xx::PanelConfig::new(&const {{ ssd16xx::Spec::{ctor}({glass}) }}) }})")
            };
            let pull_up = matches!(&part.busy, Some(LineRef::Pin(p)) if p.pull_up);
            return Ok(format!(
                "Screen::Epd(Epd {{ hz: {hz}, scale: {}, busy_pull_up: {pull_up}, chip: EpdChip::{chip} }})",
                s.scale
            ));
        }
        if part.chip == "st7305" {
            let hz = bus.and_then(|b| b.mhz).ok_or("screen: its bus needs mhz (station.bus)")? * 1_000_000;
            return Ok(format!(
                "{{ const PANEL: st7305::Panel = st7305::Panel {{ width: {}, height: {}, col_offset: {}, row_offset: {}, swap_xy: {}, mirror_x: {}, mirror_y: {}, invert: {} }}; Screen::Rlcd(Rlcd {{ hz: {hz}, panel: PANEL, setup: &const {{ st7305::sequence(&PANEL) }} }}) }}",
                s.pixels[0], s.pixels[1], s.offset[0], s.offset[1], s.swap_xy, s.mirror_x, s.mirror_y, s.invert
            ));
        }
        if kind == "dsi" {
            return self.dsi_desc();
        }
        let (ctl, default) = rgb_chip(&part.chip).ok_or_else(|| format!("screen: no driver for a {:?}", part.chip))?;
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
        let setup = match &s.setup {
            None => "RgbSetup::None".into(),
            Some(setup) => match &setup.cs {
                SetupLine::Soc(_) => "RgbSetup::Gpio".into(),
                SetupLine::At(at) => {
                    let (exp, _) = at.split_once('.').unwrap();
                    let addr = self.part[exp].addr.ok_or("screen: the set-up expander needs its address")?;
                    let bit = |l: &SetupLine| match l {
                        SetupLine::At(a) => a
                            .split_once('.')
                            .and_then(|(_, p)| p.strip_prefix('p')?.parse::<u8>().ok())
                            .filter(|&n| n < 8)
                            .ok_or_else(|| format!("screen: {a:?} is not p0..p7")),
                        SetupLine::Soc(_) => unreachable!(),
                    };
                    format!("RgbSetup::Tca9554({addr:#04x}, {}, {}, {})", bit(&setup.cs)?, bit(&setup.scl)?, bit(&setup.sda)?)
                }
            },
        };
        Ok(format!(
            "Screen::Rgb(Rgb {{ panel: rgb_panel::Panel {{ controller: rgb_panel::Controller::{ctl}, madctl: {madctl}, colmod: {colmod}, timing: rgb_panel::timing::{timing} }}, table: {table}, bounce_lines: {}, setup: {setup} }})",
            s.bounce_lines
        ))
    }

    /// A MIPI-DSI panel; its set-up is put together when the image is built.
    fn dsi_desc(&self) -> Result<String, String> {
        let s = &self.screen;
        let chip = &self.part[&s.part].chip;
        let (ctl, default) = dsi_chip(chip).ok_or_else(|| format!("screen: {chip:?} is not a MIPI-DSI panel"))?;
        let table = s
            .table
            .as_deref()
            .or(default.map(|d| d.0))
            .ok_or_else(|| format!("station.screen.table: name the {chip} set-up table (dsi_panel::init)"))?;
        let timing = s
            .timing
            .as_deref()
            .or(default.map(|d| d.1))
            .ok_or_else(|| format!("station.screen.timing: name the {chip} stream (dsi_panel::timing)"))?;
        let mbps = s.lane_mbps.ok_or("station.screen.lane_mbps: the DSI lanes' bit rate")?;
        if !(80..=1500).contains(&mbps) {
            return Err(format!("station.screen.lane_mbps {mbps}: 80 to 1500"));
        }
        if s.rddid.is_some() || s.offset != [0, 0] || s.swap_xy || s.mirror_x || s.mirror_y || s.bgr || s.invert {
            return Err("station.screen: a DSI panel takes no rddid, offset, mirror, swap, bgr or invert (its table sets them)".into());
        }
        let [w, h] = s.pixels;
        Ok(format!(
            "{{
        const PANEL: dsi_panel::Panel = dsi_panel::Panel {{ controller: dsi_panel::Controller::{ctl}, lanes: 2, lane_mbps: {mbps}, madctl: 0, timing: dsi_panel::timing::{timing} }};
        const TABLE: &[dsi_panel::Cmd] = dsi_panel::init::{table};
        const SETUP: [dsi_panel::Cmd; dsi_panel::sequence_len(PANEL.controller, TABLE)] = dsi_panel::sequence(TABLE, &PANEL);
        const _: () = assert!(PANEL.timing.h_res == {w} && PANEL.timing.v_res == {h}, \"station.screen.pixels is not the timing's picture\");
        const _: () = assert!(PANEL.timing.h_res % 2 == 0, \"two pixels a word\");
        const _: () = assert!(PANEL.lanes_carry_stream(), \"the lanes do not carry the stream\");
        Screen::Dsi(Dsi {{ panel: &PANEL, setup: &SETUP, turned: {} }})
    }}",
            s.rotation == 180
        ))
    }

    fn touch_desc(&self) -> Result<String, String> {
        let Some(t) = &self.input.touch else {
            return Ok("Touch::None".into());
        };
        let i = &self.input;
        let part = &self.part[t];
        let addr = part.addr.ok_or("input.touch: its address")?;
        let (raw, size) = self.touch_transform();
        let map = if i.touch_mirror_x || i.touch_mirror_y || i.touch_swap_xy || raw != size {
            format!(
                "Some(touchpoints::Transform {{ raw: ({}, {}), mirror_x: {}, mirror_y: {}, swap_xy: {}, size: ({}, {}) }})",
                raw[0], raw[1], i.touch_mirror_x, i.touch_mirror_y, i.touch_swap_xy, size[0], size[1]
            )
        } else {
            "None".into()
        };
        let chip = match touch_driver(&part.chip).ok_or("input.touch: not a touch chip")? {
            "gt911" => {
                let variant = if part.chip == "gt911" { "Gt911" } else { "Gt1151" };
                format!("Gt911(gt911::Variant::{variant}, {})", addr == 0x14)
            }
            c => rail(c),
        };
        Ok(format!(
            "Touch::Panel(TouchPanel {{ chip: TouchChip::{chip}, addr: {addr:#04x}, map: {map}, h: {} }})",
            size[1]
        ))
    }

    fn rtc_desc(&self) -> Result<String, String> {
        let Some((_, rtc)) = self.part_of_kind("rtc") else {
            return Ok("Rtc::None".into());
        };
        let chip = if rtc.chip == "pcf8563" { "bm8563" } else { rtc.chip.as_str() };
        Ok(format!("Rtc::{}({:#04x})", rail(chip), rtc.addr.ok_or("the clock's address")?))
    }

    /// The keys the UI reads (A, B, C; a knob's push is B), the power key.
    fn keys_desc(&self) -> Result<String, String> {
        let keys = &self.input.keys;
        let three = |f: &dyn Fn(usize, Option<&Key>) -> String| {
            (0..3).map(|i| f(i, keys.get(i))).collect::<Vec<_>>().join(", ")
        };
        let knob = self.input.knob.is_some();
        let power = self.power.off_key.as_ref().and_then(|o| keys.iter().position(|k| &k.id == o));
        let mut at = Vec::new();
        for k in keys {
            if let Some(a) = &k.at {
                let line = Line { pin: None, at: Some(a.clone()), high: k.high, mv: None };
                at.push(self.remote_at(&format!("key {}", k.id), &line)?);
            }
        }
        let cells: Vec<String> = keys
            .iter()
            .filter_map(|k| k.keypad.as_ref())
            .map(|(_, [row, col])| format!("({row}, {col})"))
            .collect();
        let windows = self.ladder_windows()?;
        let read = self.cfgs()?.iter().any(|(k, v)| *k == "board_keys" && v != "none");
        if !read {
            // (a touch board's keys are not the UI's)
            return Ok("Keys { count: 0, soc: 0, high: [false; 3], of: [Key::A, Key::B, Key::C], power: None, off_ms: 0, polled: Polled::None, pmic: None }".into());
        }
        let polled = if !at.is_empty() {
            format!("Polled::Expander(&[{}])", at.join(", "))
        } else if !windows.is_empty() {
            format!(
                "Polled::Ladder(&[{}])",
                windows.iter().map(|(lo, hi)| format!("({lo}, {hi})")).collect::<Vec<_>>().join(", ")
            )
        } else if let Some(pad) = self.keypad() {
            format!(
                "Polled::Keypad({:#04x}, &[{}])",
                self.part[pad].addr.ok_or("keypad: no address")?,
                cells.join(", ")
            )
        } else {
            "Polled::None".into()
        };
        Ok(format!(
            "Keys {{ count: {}, soc: {}, high: [{}], of: [{}], power: {power:?}, off_ms: {}, polled: {polled}, pmic: {:?} }}",
            keys.len(),
            keys.iter().filter(|k| k.pin.is_some()).count(),
            three(&|_, k| k.is_some_and(|k| k.high).to_string()),
            three(&|i, _| format!("Key::{}", if knob { "B" } else { ["A", "B", "C"][i] })),
            self.power.off_ms.unwrap_or(0),
            keys.iter().position(|k| k.pmic),
        ))
    }

    fn audio_desc(&self) -> Result<String, String> {
        const NONE: &str = "Audio { codec: Codec::None, mic: Mic::None, mic_port: MicPort::Codec, amp: Amp::Line, mclk: Mclk::I2s, slots: (2, 0, 1), dac_att_half_db: 0, mic_pga_db: 0, mic_db: 0, mic_loud_db: 0, mic_settle_ms: 0 }";
        let cfg = |name: &str| -> Result<String, String> {
            Ok(self.cfgs()?.into_iter().find(|(k, _)| *k == name).map_or(String::new(), |(_, v)| v))
        };
        let amp = self.audio.speaker.as_ref().map(|s| &self.part[s]).filter(|p| i2c_amp(&p.chip));
        let gain = self.station.codec.as_ref().and_then(|c| c.amp_gain_half_db);
        if gain.is_some() && amp.is_none_or(|p| p.chip != "aw87559") {
            return Err("station.codec.amp_gain_half_db: an AW87559's".into());
        }
        if !self.engine() {
            return Ok(NONE.into());
        }
        let tuning = self
            .station
            .codec
            .as_ref()
            .ok_or("station.codec: the I2S rate and the microphone's levels")?;
        let addr = |p: &Part, what: &str| p.addr.ok_or(format!("{what}: its address"));
        let codec = match self.audio.codec.as_ref().map(|c| &self.part[c]) {
            None => "Codec::None".into(),
            Some(c) => {
                let a = addr(c, "audio.codec")?;
                match c.chip.as_str() {
                    "es8388" => {
                        let out = match c.variant.as_deref() {
                            None | Some("out1") => "Out1",
                            Some("out2") => "Out2",
                            Some("both") => "Both",
                            Some(v) => return Err(format!("audio.codec: an es8388's variant {v:?}: out1, out2 or both")),
                        };
                        format!("Codec::Es8388({a:#04x}, es8388::Output::{out})")
                    }
                    chip => format!("Codec::{}({a:#04x})", rail(chip)),
                }
            }
        };
        let m = &self.part[self.audio.mic.as_ref().unwrap()];
        let codec_mic = self.audio.codec == self.audio.mic;
        let adc = self.station.adc.as_ref();
        let mic = match m.chip.as_str() {
            _ if codec_mic => "Mic::Codec".into(),
            "es7210" => {
                let (mut mics, mut refs) = (0u8, 0u8);
                for (k, what) in m.inputs.iter().enumerate() {
                    match what.as_str() {
                        "mic" => mics |= 1 << k,
                        "ref" => refs |= 1 << k,
                        _ => {}
                    }
                }
                let ref_db = adc.map_or(0, |a| a.ref_db);
                format!("Mic::Es7210({:#04x}, {mics:#04x}, {refs:#04x}, {ref_db})", addr(m, "audio.mic")?)
            }
            "es7243e" => format!("Mic::Es7243e({:#04x})", addr(m, "audio.mic")?),
            c if chip_kind(c) == Some("pdm-mic") => "Mic::Pdm".into(),
            _ => format!("Mic::I2s {{ right: {} }}", m.channel.as_deref() == Some("right")),
        };
        let mic_port = match cfg("board_mic_port")?.as_str() {
            "own" => "Own",
            "speaker" => "Speaker",
            _ => "Codec",
        };
        let amp = match amp {
            None => "Amp::Line".into(),
            Some(p) if p.chip == "aw88298" => format!("Amp::Aw88298({:#04x})", addr(p, "audio.speaker")?),
            Some(p) => format!(
                "Amp::Aw87559({:#04x}, {})",
                addr(p, "audio.speaker")?,
                gain.ok_or("station.codec.amp_gain_half_db: an AW87559's gain")?
            ),
        };
        let mclk = match &self.audio.mclk {
            None if cfg("board_mclk")? == "bclk" => "Mclk::Bclk".into(),
            None => "Mclk::I2s".into(),
            Some(m) => self.clock_desc(m)?,
        };
        // (the ES8311's microphone has an analog PGA in front of the gain the firmware switches)
        let es8311_mic = codec_mic && m.chip == "es8311";
        let (pga, db, loud) = match (tuning.mic_pga_db, tuning.mic_adc_db, tuning.mic_adc_loud_db, adc) {
            (pga, Some(db), Some(loud), None) if pga.is_some() == es8311_mic => (pga.unwrap_or(0), db, loud),
            (None, None, None, Some(a)) => (0, a.mic_db, a.mic_loud_db),
            _ => {
                return Err(
                    "station: the microphone's gains (codec.mic_adc_db, mic_adc_loud_db; mic_pga_db with an ES8311's microphone) or an ADC's (station.adc), not both".into(),
                )
            }
        };
        let (slots, mic_slot, ref_slot) = self.echo_slots()?;
        Ok(format!(
            "Audio {{ codec: {codec}, mic: {mic}, mic_port: MicPort::{mic_port}, amp: {amp}, mclk: {mclk}, slots: ({slots}, {mic_slot}, {ref_slot}), dac_att_half_db: {}, mic_pga_db: {pga}, mic_db: {db}, mic_loud_db: {loud}, mic_settle_ms: {} }}",
            tuning.dac_att_half_db, tuning.mic_settle_ms
        ))
    }

    /// `[station.audio] mclk`: the clock generator's address, output and crystal.
    fn clock_desc(&self, mclk: &str) -> Result<String, String> {
        let (part, out) = mclk.split_once('.').ok_or("station.audio.mclk: \"<part>.clk<n>\"")?;
        let p = self.part.get(part).filter(|p| p.chip == "si5351").ok_or("station.audio.mclk: an si5351's output")?;
        let n: u8 = out.strip_prefix("clk").and_then(|n| n.parse().ok()).filter(|n| *n < 3).ok_or("station.audio.mclk: clk0..clk2")?;
        if p.bus.as_ref() != self.main_i2c() {
            return Err("station.audio.mclk: the clock generator on the board's I2C bus".into());
        }
        if self.audio_bus().is_some_and(|b| self.bus[b].pins.iter().any(|(n, _, _)| *n == "mclk")) {
            return Err("station.audio.mclk: the I2S bus has an MCLK pin already".into());
        }
        let xtal = self.audio.mclk_xtal_hz.ok_or("station.audio.mclk_xtal_hz: the clock generator's crystal")?;
        Ok(format!("Mclk::Si5351({:#04x}, {n}, {xtal})", p.addr.ok_or("station.audio.mclk: the clock's address")?))
    }

    // --------------------------------------------------------------------------------------
    // Pins and peripherals as numbers

    fn wires(&self) -> Result<String, String> {
        let lines: Vec<String> = self
            .soc_lines()
            .iter()
            .map(|(_, pin, level)| format!("({pin}, {level})"))
            .collect();
        let mut roles = String::new();
        for (role, name) in self.role_lines()? {
            let _ = write!(roles, "{role}: {}, ", self.line_desc(name)?);
        }
        let i2c = |b: Option<&String>| self.i2c_wires(b);
        let i2s = |b: Option<&String>| {
            let b = b.map(|b| &self.bus[b]);
            let p = |n| b.map_or(NO_PIN, |b| pin(b, n));
            // (the ESP32's PDM microphone: its clock is the word select)
            let ws = if p("clk") != NO_PIN { p("clk") } else { p("ws") };
            format!(
                "I2sWires {{ port: {}, mclk: {}, bclk: {}, ws: {ws}, dout: {}, din: {} }}",
                b.and_then(|b| b.port).unwrap_or(0),
                p("mclk"), p("bclk"), p("dout"), p("din")
            )
        };
        // (the ESP32's PDM microphone and its amplifier: each has an I2S port as its bus)
        let pdm = |part: &Option<String>| part.as_ref().and_then(|p| self.part[p].bus.as_ref());
        let (audio_bus, mic_bus) = if self.engine() {
            (self.audio_bus(), self.mic_bus().filter(|b| Some(*b) != self.audio_bus()))
        } else {
            (pdm(&self.audio.speaker), pdm(&self.audio.mic))
        };
        let s = &self.screen;
        let light = s.backlight.as_ref().and_then(|b| self.line[b].pin).unwrap_or(NO_PIN);
        let keys: Vec<String> = (0..3)
            .map(|i| self.input.keys.get(i).and_then(|k| k.pin).unwrap_or(NO_PIN).to_string())
            .collect();
        let touch_int = self.input.touch.as_ref().and_then(|t| self.part[t].int.as_ref());
        let touch_int = touch_int.and_then(|r| self.soc_pin(r)).unwrap_or(NO_PIN);
        let (battery, divider) = self.battery_pad().unwrap_or((NO_PIN, 1));
        let [a, b] = self.input.knob.as_ref().map_or([NO_PIN; 2], |(_, p)| *p);
        Ok(format!(
            "Wires {{ psram_octal: {}, uart_rx: {}, lines: &[{}], {roles}i2c: {}, i2caux: {}, light: {light}, touch_int: {touch_int}, touch_bus: {}, keys: [{}], knob: [{a}, {b}], ladder: {}, battery: {battery}, battery_divider: {divider}, screen: {}, audio: {}, mic: {}{} }}",
            self.chip.psram.as_deref() == Some("octal"),
            self.console.uart.as_ref().map_or(NO_PIN, |b| pin(&self.bus[b], "rx")),
            lines.join(", "),
            i2c(self.main_i2c()),
            i2c(self.aux_i2c()),
            i2c(self.touch_bus()),
            keys.join(", "),
            self.ladder_pad().unwrap_or(NO_PIN),
            self.screen_wires()?,
            i2s(audio_bus),
            i2s(mic_bus),
            self.wifi_wires(),
        ))
    }

    /// The WiFi co-processor's bus `wifi` and its enable line.
    fn wifi_wires(&self) -> String {
        let (Some(c), Some(b)) = (&self.wiring.coprocessor, self.bus.get("wifi")) else { return String::new() };
        let data: Vec<String> = (0..4).map(|i| pin(b, &format!("d{i}")).to_string()).collect();
        format!(
            ", wifi: WifiWires {{ clk: {}, cmd: {}, data: [{}], enable: {} }}",
            pin(b, "clk"), pin(b, "cmd"), data.join(", "), c.enable
        )
    }

    fn i2c_wires(&self, bus: Option<&String>) -> String {
        match bus.map(|b| &self.bus[b]) {
            None => format!("I2cWires {{ port: 0, sda: {NO_PIN}, scl: {NO_PIN}, khz: 0 }}"),
            Some(b) => format!(
                "I2cWires {{ port: {}, sda: {}, scl: {}, khz: {} }}",
                b.port.unwrap_or(0),
                pin(b, "sda"),
                pin(b, "scl"),
                b.khz.unwrap_or(400)
            ),
        }
    }

    /// The battery's ADC pad and its divider, where no PMIC measures it.
    pub(crate) fn battery_pad(&self) -> Option<(u8, u32)> {
        match self.power.battery {
            Some(Battery::Adc { adc, divider }) => Some((adc, divider)),
            _ => None,
        }
    }

    /// A role's line, as `LineAt`.
    fn line_desc(&self, name: Option<&String>) -> Result<String, String> {
        let Some(name) = name else { return Ok("LineAt::None".into()) };
        let line = &self.line[name];
        if line.pin.is_none() {
            return Ok(format!("LineAt::Part({})", self.remote(name, line)?));
        }
        // (the PWM backlight's pin is no line)
        Ok(match self.soc_lines().iter().position(|(n, _, _)| n == name) {
            Some(i) => format!("LineAt::Soc({i}, {})", line.active_high()),
            None => "LineAt::None".into(),
        })
    }

    fn screen_wires(&self) -> Result<String, String> {
        let s = &self.screen;
        let part = &self.part[&s.part];
        let bus = &self.bus[part.bus.as_ref().ok_or("screen: no bus")?];
        let (cs, dc) = (part.cs.unwrap_or(NO_PIN), part.dc.unwrap_or(NO_PIN));
        let data = |n: usize| (0..n).map(|i| pin(bus, &format!("d{i}")).to_string()).collect::<Vec<_>>().join(", ");
        Ok(match bus.kind.as_str() {
            "spi" if dcs_table(&part.chip).is_some() => format!(
                "ScreenWires::Spi {{ port: {}, sclk: {}, mosi: {}, cs: {cs}, dc: {dc} }}",
                bus.port.unwrap_or(0),
                pin(bus, "sclk"),
                pin(bus, "mosi")
            ),
            "spi" if epd_spec(&part.chip).is_some() || part.chip == "st7305" => {
                let line = |r: Option<&LineRef>, what: &str| {
                    r.and_then(|r| self.soc_pin(r)).ok_or(format!("screen: its {what} on a SoC pin"))
                };
                let mut pins = vec![pin(bus, "sclk"), pin(bus, "mosi"), cs, dc, line(part.reset.as_ref(), "reset")?];
                let kind = if part.chip == "st7305" {
                    "Rlcd"
                } else {
                    pins.push(line(part.busy.as_ref(), "BUSY")?);
                    "Epd"
                };
                format!("ScreenWires::{kind} {{ port: {}, pins: {pins:?} }}", bus.port.unwrap_or(0))
            }
            _ if qspi_chip(&part.chip).is_some() => format!(
                "ScreenWires::Qspi {{ port: {}, sclk: {}, data: [{}], cs: {cs} }}",
                bus.port.unwrap_or(0),
                pin(bus, "sclk"),
                data(4)
            ),
            "i2c" => format!(
                "ScreenWires::I2c {{ own: {}, bus: {} }}",
                self.oled_bus().is_some(),
                self.i2c_wires(part.bus.as_ref())
            ),
            "dsi" => "ScreenWires::Dsi".into(),
            "i80" => format!("ScreenWires::I80 {{ wr: {}, data: [{}], cs: {cs}, dc: {dc} }}", pin(bus, "wr"), data(8)),
            "rgb" => {
                let set = |l: Option<&SetupLine>| match l {
                    Some(SetupLine::Soc(g)) => *g,
                    _ => NO_PIN,
                };
                let setup = s.setup.as_ref();
                format!(
                    "ScreenWires::Rgb {{ pclk: {}, de: {}, hsync: {}, vsync: {}, data: [{}], setup: [{}, {}, {}] }}",
                    pin(bus, "pclk"), pin(bus, "de"), pin(bus, "hsync"), pin(bus, "vsync"), data(16),
                    set(setup.map(|s| &s.cs)), set(setup.map(|s| &s.scl)), set(setup.map(|s| &s.sda))
                )
            }
            k => return Err(format!("screen: a shared image has no {k:?} panel with a {:?} yet", part.chip)),
        })
    }
}

/// A bus's pin by its name.
fn pin(bus: &Bus, name: &str) -> u8 {
    bus.pins.iter().find(|(n, _, _)| *n == name).map_or(NO_PIN, |(_, g, _)| *g)
}
