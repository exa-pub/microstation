//! Test doubles shared by the integration tests.
//!
//! * [`Sim`]: a behavioural model of the SSD1681 as the panel datasheet describes it (RAM planes,
//!   window and address counter, scan direction, the update sequences of command 0x22, BUSY
//!   timing, deep sleep), with the glass as a 200×200 bitmap. It also records everything that
//!   crosses the bus so that sequences can be compared with the vendor's code.
//! * [`RegI2c`] / [`ScriptI2c`]: I2C devices with a register file, or with scripted answers.
//!
//! The model is this crate's reading of the data sheets, not the silicon: it proves that the
//! driver is consistent with that reading (and with the vendor's sequences), nothing more.
#![allow(dead_code, unused_imports)]

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use epaper_1in54_v2_bsp::epd::lut::{frames, LUT_FULL, LUT_PARTIAL};

pub use epaper_1in54_v2_bsp::blocking::block_on;

// ----------------------------------------------------------------------------------------------
// The bus log

/// Raw bus activity, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    Rst(bool),
    DelayNs(u64),
    BusyRead(bool),
    Cmd(u8),
    Data(Vec<u8>),
}

/// The log folded into the units the vendor's code is written in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// RST driven to this level.
    Rst(bool),
    /// A plain delay in milliseconds.
    Delay(u32),
    /// `read_busy()`: BUSY sampled until low (any number of polls).
    WaitBusy,
    /// A command and the data bytes that followed it.
    Cmd(u8, Vec<u8>),
}

/// Fold raw events: data bytes join their command, BUSY polls (with their poll delays) become
/// one `WaitBusy`, adjacent delays add up.
pub fn normalize(log: &[Ev]) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    let mut polling = false;
    for ev in log {
        match ev {
            Ev::BusyRead(level) => {
                if !polling {
                    out.push(Step::WaitBusy);
                }
                polling = *level;
            }
            Ev::DelayNs(_) if polling => {}
            Ev::DelayNs(ns) => {
                let ms = (*ns / 1_000_000) as u32;
                if let Some(Step::Delay(d)) = out.last_mut() {
                    *d += ms;
                } else {
                    out.push(Step::Delay(ms));
                }
            }
            Ev::Rst(l) => {
                polling = false;
                out.push(Step::Rst(*l));
            }
            Ev::Cmd(c) => {
                polling = false;
                out.push(Step::Cmd(*c, Vec::new()));
            }
            Ev::Data(d) => {
                polling = false;
                match out.last_mut() {
                    Some(Step::Cmd(_, data)) => data.extend_from_slice(d),
                    _ => out.push(Step::Cmd(0xFF, d.clone())), // data without a command
                }
            }
        }
    }
    out
}

// ----------------------------------------------------------------------------------------------
// The controller model

/// What "RAM ping-pong" does after a mode-2 update (the data sheet at hand does not say).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PingPong {
    /// The planes exchange roles; a hardware reset keeps the current roles.
    Swap,
    /// The planes exchange roles; a hardware reset restores the original roles.
    SwapResetRestores,
    /// The new plane is copied to the old plane.
    Copy,
}

/// How long the model keeps BUSY high.
#[derive(Debug, Clone, Copy)]
pub struct SimTiming {
    pub after_reset_ms: u64,
    pub sw_reset_ms: u64,
    pub load_ms: u64,
    pub lut_write_ms: u64,
    pub power_on_ms: u64,
    pub power_off_ms: u64,
    pub frame_ms: u64,
}

impl Default for SimTiming {
    fn default() -> Self {
        Self {
            after_reset_ms: 1,
            sw_reset_ms: 10,
            load_ms: 30,
            lut_write_ms: 1,
            power_on_ms: 100,
            power_off_ms: 140,
            frame_ms: 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    Full,
    Partial,
}

/// One display update as the model saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Update {
    pub kind: UpdateKind,
    pub at_ms: u64,
    pub busy_ms: u64,
    /// Pixels whose colour on the glass changed.
    pub changed: u32,
    /// Pixels that were driven (all for a full update; old != new for a partial one).
    pub driven: u32,
}

pub const W: usize = 200;
pub const H: usize = 200;
pub const RB: usize = 25;

pub struct SimState {
    pub clock_ns: u64,
    pub log: Vec<Ev>,
    pub violations: Vec<String>,
    pub updates: Vec<Update>,
    pub timing: SimTiming,
    pub ping_pong: PingPong,
    /// BUSY never goes low (broken panel / wrong pin).
    pub stuck_busy: bool,
    /// The next SPI transactions fail (counted down).
    pub fail_spi_after: Option<usize>,
    /// Panel supply.
    pub powered: bool,

    rst: bool,
    dc: bool,
    asleep: bool,
    busy_until_ns: u64,
    cur: Option<u8>,
    idx: usize,
    tb: bool,
    entry: u8,
    xs: usize,
    xe: usize,
    ys: usize,
    ye: usize,
    xc: usize,
    yc: usize,
    ram: Vec<[[u8; RB]; H]>,
    new_plane: usize,
    option: [u8; 10],
    ctrl2: u8,
    lut: Vec<u8>,
    pub lut_tail: BTreeMap<u8, Vec<u8>>,
    pub border: u8,
    pub temp_sensor: u8,
    analog_on: bool,
    /// `glass[gate][source]`, true = white.
    pub glass: Vec<[bool; W]>,
    pub spi_bytes: usize,
    pub spi_transactions: usize,
}

impl SimState {
    fn new() -> Self {
        Self {
            clock_ns: 0,
            log: Vec::new(),
            violations: Vec::new(),
            updates: Vec::new(),
            timing: SimTiming::default(),
            ping_pong: PingPong::Swap,
            stuck_busy: false,
            fail_spi_after: None,
            powered: true,
            rst: true,
            dc: false,
            asleep: false,
            busy_until_ns: 0,
            cur: None,
            idx: 0,
            tb: false,
            entry: 3,
            xs: 0,
            xe: RB - 1,
            ys: 0,
            ye: H - 1,
            xc: 0,
            yc: 0,
            // power-on RAM content is undefined: fill with a pattern that is neither picture
            ram: vec![[[0xA5; RB]; H]; 2],
            new_plane: 0,
            option: [0; 10],
            ctrl2: 0xFF,
            lut: Vec::new(),
            lut_tail: BTreeMap::new(),
            border: 0,
            temp_sensor: 0,
            analog_on: false,
            glass: vec![[true; W]; H],
            spi_bytes: 0,
            spi_transactions: 0,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.clock_ns / 1_000_000
    }

    pub fn is_busy(&self) -> bool {
        !self.powered || self.asleep || self.stuck_busy || self.clock_ns < self.busy_until_ns
    }

    pub fn asleep(&self) -> bool {
        self.asleep
    }

    pub fn analog_on(&self) -> bool {
        self.analog_on
    }

    pub fn ping_pong_enabled(&self) -> bool {
        self.option[5] & 0x40 != 0
    }

    fn violation(&mut self, what: String) {
        let at = self.now_ms();
        self.violations.push(format!("@{at} ms: {what}"));
    }

    fn busy_for_ms(&mut self, ms: u64) {
        self.busy_until_ns = self.clock_ns + ms * 1_000_000;
    }

    fn por_registers(&mut self, restore_planes: bool) {
        self.cur = None;
        self.idx = 0;
        self.tb = false;
        self.entry = 3;
        self.xs = 0;
        self.xe = RB - 1;
        self.ys = 0;
        self.ye = H - 1;
        self.xc = 0;
        self.yc = 0;
        self.option = [0; 10];
        self.ctrl2 = 0xFF;
        self.lut.clear();
        self.lut_tail.clear();
        self.border = 0;
        self.analog_on = false;
        if restore_planes {
            self.new_plane = 0;
        }
    }

    fn set_rst(&mut self, level: bool) {
        self.log.push(Ev::Rst(level));
        if self.rst && !level && self.powered {
            // falling edge: reset; RAM is kept, deep sleep ends
            self.asleep = false;
            let restore = self.ping_pong == PingPong::SwapResetRestores;
            self.por_registers(restore);
            self.busy_until_ns = 0;
        }
        if !self.rst && level && self.powered {
            let ms = self.timing.after_reset_ms;
            self.busy_for_ms(ms);
        }
        self.rst = level;
    }

    /// Cut or restore the panel supply. Cutting it loses the RAM and all registers.
    pub fn set_power(&mut self, on: bool) {
        if self.powered && !on {
            self.ram = vec![[[0x5A; RB]; H]; 2];
            self.por_registers(true);
            self.asleep = false;
        }
        self.powered = on;
    }

    fn spi_write(&mut self, bytes: &[u8]) -> Result<(), BusFault> {
        if let Some(n) = self.fail_spi_after {
            if n == 0 {
                return Err(BusFault);
            }
            self.fail_spi_after = Some(n - 1);
        }
        self.spi_transactions += 1;
        self.spi_bytes += bytes.len();
        if self.dc {
            self.log.push(Ev::Data(bytes.to_vec()));
        } else {
            for b in bytes {
                self.log.push(Ev::Cmd(*b));
            }
        }
        if !self.powered {
            return Ok(());
        }
        if !self.rst {
            self.violation("SPI traffic while RST is low".into());
            return Ok(());
        }
        if self.is_busy() {
            let what = if self.asleep {
                "in deep sleep"
            } else {
                "while BUSY"
            };
            let first = bytes.first().copied().unwrap_or(0);
            let kind = if self.dc { "data" } else { "command" };
            self.violation(format!("{kind} 0x{first:02X}.. sent {what}"));
            if self.asleep {
                return Ok(());
            }
        }
        for &b in bytes {
            if self.dc {
                self.data(b);
            } else {
                self.command(b);
            }
        }
        // 10 MHz bus
        self.clock_ns += bytes.len() as u64 * 800;
        Ok(())
    }

    fn command(&mut self, c: u8) {
        self.cur = Some(c);
        self.idx = 0;
        match c {
            0x12 => {
                // software reset: registers, not RAM, not the plane roles
                self.por_registers(false);
                let ms = self.timing.sw_reset_ms;
                self.busy_for_ms(ms);
            }
            0x20 => self.activate(),
            0x32 => self.lut.clear(),
            0x01 | 0x03 | 0x04 | 0x10 | 0x11 | 0x18 | 0x22 | 0x24 | 0x26 | 0x2C | 0x37 | 0x3C
            | 0x3F | 0x44 | 0x45 | 0x4E | 0x4F => {}
            other => self.violation(format!("unknown command 0x{other:02X}")),
        }
    }

    fn data(&mut self, b: u8) {
        let i = self.idx;
        self.idx += 1;
        match self.cur {
            Some(0x01) => match i {
                0 if b != 0xC7 => self.violation(format!("gate count low byte 0x{b:02X}")),
                1 if b != 0x00 => self.violation(format!("gate count high byte 0x{b:02X}")),
                2 => {
                    if b & 0x06 != 0 {
                        self.violation("GD / SM scan options are not modelled".into());
                    }
                    self.tb = b & 1 != 0;
                }
                _ => {}
            },
            Some(0x11) => {
                if b & 0x04 != 0 {
                    self.violation("AM = 1 (Y-first addressing) is not modelled".into());
                }
                self.entry = b & 0x03;
            }
            Some(0x44) => match i {
                0 => self.xs = b as usize,
                1 => self.xe = b as usize,
                _ => self.violation("too many bytes for 0x44".into()),
            },
            Some(0x45) => match i {
                0 => self.ys = b as usize,
                1 => self.ys |= (b as usize & 1) << 8,
                2 => self.ye = b as usize,
                3 => self.ye |= (b as usize & 1) << 8,
                _ => self.violation("too many bytes for 0x45".into()),
            },
            Some(0x4E) => self.xc = b as usize,
            Some(0x4F) => match i {
                0 => self.yc = b as usize,
                1 => self.yc |= (b as usize & 1) << 8,
                _ => self.violation("too many bytes for 0x4F".into()),
            },
            Some(0x24) => self.ram_write(self.new_plane, b),
            Some(0x26) => self.ram_write(1 - self.new_plane, b),
            Some(0x32) => {
                self.lut.push(b);
                if self.lut.len() == 153 {
                    let ms = self.timing.lut_write_ms;
                    self.busy_for_ms(ms);
                }
                if self.lut.len() > 153 {
                    self.violation("more than 153 LUT bytes".into());
                }
            }
            Some(c @ (0x3F | 0x03 | 0x04 | 0x2C)) => {
                self.lut_tail.entry(c).or_default().push(b);
            }
            Some(0x37) => {
                if i < 10 {
                    self.option[i] = b;
                } else {
                    self.violation("too many bytes for 0x37".into());
                }
            }
            Some(0x3C) => self.border = b,
            Some(0x18) => self.temp_sensor = b,
            Some(0x22) => self.ctrl2 = b,
            Some(0x10) => {
                if b & 0x03 == 0x01 {
                    self.asleep = true;
                    self.analog_on = false;
                }
            }
            Some(c) => self.violation(format!("data 0x{b:02X} for command 0x{c:02X}")),
            None => self.violation(format!("data 0x{b:02X} without a command")),
        }
    }

    fn ram_write(&mut self, plane: usize, b: u8) {
        let (x_lo, x_hi) = (self.xs.min(self.xe), self.xs.max(self.xe));
        let (y_lo, y_hi) = (self.ys.min(self.ye), self.ys.max(self.ye));
        if self.xc < x_lo || self.xc > x_hi || self.yc < y_lo || self.yc > y_hi {
            self.violation(format!(
                "RAM write at ({}, {}) outside the window",
                self.xc, self.yc
            ));
            return;
        }
        if self.xc >= RB || self.yc >= H {
            self.violation(format!(
                "RAM write at ({}, {}) off the panel",
                self.xc, self.yc
            ));
            return;
        }
        self.ram[plane][self.yc][self.xc] = b;
        let x_inc = self.entry & 1 != 0;
        let y_inc = self.entry & 2 != 0;
        let wrapped = if x_inc {
            if self.xc == x_hi {
                self.xc = x_lo;
                true
            } else {
                self.xc += 1;
                false
            }
        } else if self.xc == x_lo {
            self.xc = x_hi;
            true
        } else {
            self.xc -= 1;
            false
        };
        if wrapped {
            if y_inc {
                self.yc = if self.yc == y_hi { y_lo } else { self.yc + 1 };
            } else {
                self.yc = if self.yc == y_lo { y_hi } else { self.yc - 1 };
            }
        }
    }

    fn pixel(&self, plane: usize, gate: usize, source: usize) -> bool {
        // with reversed scan (TB = 1) RAM row y drives gate 199 - y
        let y = if self.tb { H - 1 - gate } else { gate };
        self.ram[plane][y][source / 8] & (0x80 >> (source % 8)) != 0
    }

    fn activate(&mut self) {
        let t = self.timing;
        let on_ms = if self.analog_on { 0 } else { t.power_on_ms };
        match self.ctrl2 {
            0xB1 => self.busy_for_ms(t.load_ms),
            0xC0 => {
                self.analog_on = true;
                self.busy_for_ms(on_ms);
            }
            0x03 => {
                self.analog_on = false;
                self.busy_for_ms(t.power_off_ms);
            }
            0xC7 => {
                let ms = on_ms + frames(&LUT_FULL) as u64 * t.frame_ms + t.power_off_ms;
                self.display(UpdateKind::Full, ms);
                self.analog_on = false;
            }
            0xCF => {
                let ms = on_ms + frames(&LUT_PARTIAL) as u64 * t.frame_ms + t.power_off_ms;
                self.display(UpdateKind::Partial, ms);
                self.analog_on = false;
            }
            0xCC => {
                let ms = on_ms + frames(&LUT_PARTIAL) as u64 * t.frame_ms;
                self.display(UpdateKind::Partial, ms);
                self.analog_on = true;
            }
            other => self.violation(format!("update sequence 0x{other:02X} is not modelled")),
        }
    }

    fn display(&mut self, kind: UpdateKind, busy_ms: u64) {
        let want: &[u8] = match kind {
            UpdateKind::Full => &LUT_FULL[..153],
            UpdateKind::Partial => &LUT_PARTIAL[..153],
        };
        if self.lut != want {
            self.violation(format!("{kind:?} update with the wrong waveform loaded"));
        }
        let (new, old) = (self.new_plane, 1 - self.new_plane);
        let mut changed = 0;
        let mut driven = 0;
        for g in 0..H {
            for s in 0..W {
                let n = self.pixel(new, g, s);
                let drive = match kind {
                    UpdateKind::Full => true,
                    UpdateKind::Partial => n != self.pixel(old, g, s),
                };
                if drive {
                    driven += 1;
                    if self.glass[g][s] != n {
                        changed += 1;
                        self.glass[g][s] = n;
                    }
                }
            }
        }
        if kind == UpdateKind::Partial && self.ping_pong_enabled() {
            match self.ping_pong {
                PingPong::Swap | PingPong::SwapResetRestores => self.new_plane = old,
                PingPong::Copy => self.ram[old] = self.ram[new],
            }
        }
        self.updates.push(Update {
            kind,
            at_ms: self.now_ms(),
            busy_ms,
            changed,
            driven,
        });
        self.busy_for_ms(busy_ms);
    }

    /// The glass as 5000 bytes in the layout `pack_window(Window::FULL)` produces (row = gate,
    /// MSB = source 0, 1 = white).
    pub fn glass_bytes(&self) -> Vec<u8> {
        let mut out = vec![0u8; RB * H];
        for g in 0..H {
            for s in 0..W {
                if self.glass[g][s] {
                    out[g * RB + s / 8] |= 0x80 >> (s % 8);
                }
            }
        }
        out
    }
}

/// Handle to the simulated panel; clone-able, hands out the bus and pin objects.
#[derive(Clone)]
pub struct Sim(pub Rc<RefCell<SimState>>);

impl Default for Sim {
    fn default() -> Self {
        Self::new()
    }
}

impl Sim {
    pub fn new() -> Self {
        Sim(Rc::new(RefCell::new(SimState::new())))
    }

    pub fn with_ping_pong(p: PingPong) -> Self {
        let s = Self::new();
        s.0.borrow_mut().ping_pong = p;
        s
    }

    pub fn spi(&self) -> SimSpi {
        SimSpi(self.0.clone())
    }
    pub fn dc(&self) -> SimDc {
        SimDc(self.0.clone())
    }
    pub fn rst(&self) -> SimRst {
        SimRst(self.0.clone())
    }
    pub fn busy(&self) -> SimBusy {
        SimBusy(self.0.clone())
    }
    pub fn delay(&self) -> SimDelay {
        SimDelay(self.0.clone())
    }

    pub fn now_ms(&self) -> u64 {
        self.0.borrow().now_ms()
    }

    /// Let time pass without any bus activity.
    pub fn advance_ms(&self, ms: u64) {
        self.0.borrow_mut().clock_ns += ms * 1_000_000;
    }

    pub fn take_log(&self) -> Vec<Ev> {
        std::mem::take(&mut self.0.borrow_mut().log)
    }

    pub fn steps(&self) -> Vec<Step> {
        normalize(&self.take_log())
    }

    pub fn violations(&self) -> Vec<String> {
        self.0.borrow().violations.clone()
    }

    pub fn assert_clean(&self) {
        let v = self.violations();
        assert!(v.is_empty(), "controller model violations: {v:#?}");
    }

    pub fn glass_bytes(&self) -> Vec<u8> {
        self.0.borrow().glass_bytes()
    }

    pub fn updates(&self) -> Vec<Update> {
        self.0.borrow().updates.clone()
    }
}

/// A bus error for fault injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusFault;

impl embedded_hal::spi::Error for BusFault {
    fn kind(&self) -> embedded_hal::spi::ErrorKind {
        embedded_hal::spi::ErrorKind::Other
    }
}

impl embedded_hal::i2c::Error for BusFault {
    fn kind(&self) -> embedded_hal::i2c::ErrorKind {
        embedded_hal::i2c::ErrorKind::NoAcknowledge(embedded_hal::i2c::NoAcknowledgeSource::Address)
    }
}

pub struct SimSpi(Rc<RefCell<SimState>>);

impl embedded_hal_async::spi::ErrorType for SimSpi {
    type Error = BusFault;
}

impl embedded_hal_async::spi::SpiDevice for SimSpi {
    async fn transaction(
        &mut self,
        operations: &mut [embedded_hal::spi::Operation<'_, u8>],
    ) -> Result<(), BusFault> {
        use embedded_hal::spi::Operation;
        for op in operations {
            match op {
                Operation::Write(bytes) => self.0.borrow_mut().spi_write(bytes)?,
                Operation::DelayNs(ns) => self.0.borrow_mut().clock_ns += *ns as u64,
                _ => panic!("the panel is write-only (no MISO on this board)"),
            }
        }
        Ok(())
    }
}

pub struct SimDc(Rc<RefCell<SimState>>);
pub struct SimRst(Rc<RefCell<SimState>>);
pub struct SimBusy(Rc<RefCell<SimState>>);
pub struct SimDelay(Rc<RefCell<SimState>>);

impl embedded_hal::digital::ErrorType for SimDc {
    type Error = core::convert::Infallible;
}
impl embedded_hal::digital::OutputPin for SimDc {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().dc = false;
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().dc = true;
        Ok(())
    }
}

impl embedded_hal::digital::ErrorType for SimRst {
    type Error = core::convert::Infallible;
}
impl embedded_hal::digital::OutputPin for SimRst {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().set_rst(false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().set_rst(true);
        Ok(())
    }
}

impl embedded_hal::digital::ErrorType for SimBusy {
    type Error = core::convert::Infallible;
}
impl embedded_hal::digital::InputPin for SimBusy {
    fn is_high(&mut self) -> Result<bool, Self::Error> {
        let mut s = self.0.borrow_mut();
        let level = s.is_busy();
        s.log.push(Ev::BusyRead(level));
        Ok(level)
    }
    fn is_low(&mut self) -> Result<bool, Self::Error> {
        self.is_high().map(|h| !h)
    }
}

impl embedded_hal_async::delay::DelayNs for SimDelay {
    async fn delay_ns(&mut self, ns: u32) {
        let mut s = self.0.borrow_mut();
        s.clock_ns += ns as u64;
        s.log.push(Ev::DelayNs(ns as u64));
    }
}

// ----------------------------------------------------------------------------------------------
// I2C doubles

/// An I2C bus with register-file devices (one byte of register address, auto-increment).
#[derive(Clone, Default)]
pub struct RegI2c(pub Rc<RefCell<RegI2cState>>);

#[derive(Default)]
pub struct RegI2cState {
    pub devices: BTreeMap<u8, Vec<u8>>,
    /// Every register write: (device, register, value).
    pub writes: Vec<(u8, u8, u8)>,
    /// Every transaction, for framing checks: (device, bytes written, bytes read).
    pub transactions: Vec<(u8, Vec<u8>, usize)>,
}

impl RegI2c {
    pub fn with_device(addr: u8) -> Self {
        let s = Self::default();
        s.0.borrow_mut().devices.insert(addr, vec![0u8; 256]);
        s
    }

    pub fn set(&self, addr: u8, reg: u8, value: u8) {
        self.0.borrow_mut().devices.get_mut(&addr).unwrap()[reg as usize] = value;
    }

    pub fn get(&self, addr: u8, reg: u8) -> u8 {
        self.0.borrow().devices[&addr][reg as usize]
    }

    pub fn image(&self, addr: u8) -> Vec<u8> {
        self.0.borrow().devices[&addr].clone()
    }

    /// The register writes to one device as (register, value).
    pub fn writes_to(&self, addr: u8) -> Vec<(u8, u8)> {
        self.0
            .borrow()
            .writes
            .iter()
            .filter(|w| w.0 == addr)
            .map(|w| (w.1, w.2))
            .collect()
    }

    pub fn clear_log(&self) {
        let mut s = self.0.borrow_mut();
        s.writes.clear();
        s.transactions.clear();
    }
}

impl embedded_hal_async::i2c::ErrorType for RegI2c {
    type Error = BusFault;
}

impl embedded_hal_async::i2c::I2c for RegI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [embedded_hal::i2c::Operation<'_>],
    ) -> Result<(), BusFault> {
        use embedded_hal::i2c::Operation;
        let mut st = self.0.borrow_mut();
        if !st.devices.contains_key(&address) {
            return Err(BusFault);
        }
        let mut pointer = 0usize;
        let mut written = Vec::new();
        let mut read = 0usize;
        for op in operations.iter_mut() {
            match op {
                Operation::Write(bytes) => {
                    written.extend_from_slice(bytes);
                    let Some((reg, values)) = bytes.split_first() else {
                        continue;
                    };
                    pointer = *reg as usize;
                    for v in values {
                        st.devices.get_mut(&address).unwrap()[pointer & 0xFF] = *v;
                        st.writes.push((address, pointer as u8, *v));
                        pointer += 1;
                    }
                }
                Operation::Read(buf) => {
                    read += buf.len();
                    for b in buf.iter_mut() {
                        *b = st.devices[&address][pointer & 0xFF];
                        pointer += 1;
                    }
                }
            }
        }
        st.transactions.push((address, written, read));
        Ok(())
    }
}

/// An I2C bus that records what is written and answers reads from a queue.
#[derive(Clone, Default)]
pub struct ScriptI2c(pub Rc<RefCell<ScriptState>>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum I2cOp {
    Write(u8, Vec<u8>),
    Read(u8, usize),
}

#[derive(Default)]
pub struct ScriptState {
    pub ops: Vec<I2cOp>,
    pub answers: VecDeque<Vec<u8>>,
    /// Fail the n-th transaction from now (0 = the next one).
    pub fail_at: Option<usize>,
}

impl ScriptI2c {
    pub fn answer(&self, bytes: &[u8]) {
        self.0.borrow_mut().answers.push_back(bytes.to_vec());
    }
    pub fn ops(&self) -> Vec<I2cOp> {
        self.0.borrow().ops.clone()
    }
}

impl embedded_hal_async::i2c::ErrorType for ScriptI2c {
    type Error = BusFault;
}

impl embedded_hal_async::i2c::I2c for ScriptI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [embedded_hal::i2c::Operation<'_>],
    ) -> Result<(), BusFault> {
        use embedded_hal::i2c::Operation;
        let mut st = self.0.borrow_mut();
        if let Some(n) = st.fail_at {
            if n == 0 {
                st.fail_at = None;
                return Err(BusFault);
            }
            st.fail_at = Some(n - 1);
        }
        for op in operations.iter_mut() {
            match op {
                Operation::Write(bytes) => st.ops.push(I2cOp::Write(address, bytes.to_vec())),
                Operation::Read(buf) => {
                    st.ops.push(I2cOp::Read(address, buf.len()));
                    let a = st.answers.pop_front().expect("unexpected I2C read");
                    assert_eq!(a.len(), buf.len(), "scripted answer has the wrong length");
                    buf.copy_from_slice(&a);
                }
            }
        }
        Ok(())
    }
}

/// A delay that only counts.
#[derive(Clone, Default)]
pub struct CountDelay(pub Rc<RefCell<u64>>);

impl CountDelay {
    pub fn total_ms(&self) -> u64 {
        *self.0.borrow() / 1_000_000
    }
}

impl embedded_hal_async::delay::DelayNs for CountDelay {
    async fn delay_ns(&mut self, ns: u32) {
        *self.0.borrow_mut() += ns as u64;
    }
}

// ----------------------------------------------------------------------------------------------
// Pictures

/// A 200×200 RGB565 frame for tests.
#[derive(Clone)]
pub struct Frame(pub Vec<u16>);

pub const BLACK: u16 = 0x0000;
pub const WHITE: u16 = 0xFFFF;

impl Frame {
    pub fn filled(c: u16) -> Self {
        Frame(vec![c; W * H])
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: u16) {
        for yy in y.max(0)..(y + h).min(H as i32) {
            for xx in x.max(0)..(x + w).min(W as i32) {
                self.0[yy as usize * W + xx as usize] = c;
            }
        }
    }

    pub fn view(&self) -> epaper_1in54_v2_bsp::Words<'_> {
        epaper_1in54_v2_bsp::Words::new(&self.0, W as u16, H as u16).unwrap()
    }

    /// The 1-bit picture this frame should give on the glass.
    pub fn expected(
        &self,
        rotation: epaper_1in54_v2_bsp::Rotation,
        mono: epaper_1in54_v2_bsp::Mono,
    ) -> Vec<u8> {
        let mut out = vec![0u8; RB * H];
        epaper_1in54_v2_bsp::convert::pack_window(
            &self.view(),
            rotation,
            mono,
            epaper_1in54_v2_bsp::Window::FULL,
            &mut out,
        );
        out
    }
}

/// Deterministic pseudo-random numbers (xorshift64*), so that failures reproduce.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Write an 8-bit greyscale PNG (for goldens and artifacts).
pub fn write_png_gray(path: &std::path::Path, w: u32, h: u32, data: &[u8]) {
    let file = std::fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Grayscale);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(data).unwrap();
}

/// Read a PNG as RGB8 triples (grey, palette and alpha are expanded / dropped).
pub fn read_png_rgb(path: &std::path::Path) -> Option<(u32, u32, Vec<[u8; 3]>)> {
    let file = std::fs::File::open(path).ok()?;
    let mut dec = png::Decoder::new(std::io::BufReader::new(file));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let px: Vec<[u8; 3]> = match info.color_type {
        png::ColorType::Rgb => bytes.as_chunks::<3>().0.to_vec(),
        png::ColorType::Rgba => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| [c[0], c[1], c[2]])
            .collect(),
        png::ColorType::Grayscale => bytes.iter().map(|g| [*g, *g, *g]).collect(),
        png::ColorType::GrayscaleAlpha => {
            bytes.as_chunks::<2>().0.iter().map(|c| [c[0]; 3]).collect()
        }
        png::ColorType::Indexed => return None,
    };
    Some((info.width, info.height, px))
}

/// RGB888 → RGB565.
pub fn rgb565(c: [u8; 3]) -> u16 {
    ((c[0] as u16 >> 3) << 11) | ((c[1] as u16 >> 2) << 5) | (c[2] as u16 >> 3)
}

/// RGB888 → RGB565 from components.
pub fn rgb(r: u32, g: u32, b: u32) -> u16 {
    rgb565([r.min(255) as u8, g.min(255) as u8, b.min(255) as u8])
}

/// A 200×200 test card: grey ramp, colour bars, a shaded disc (stands in for an avatar),
/// grey steps, fine line patterns and solid blocks.
pub fn test_card() -> Vec<u16> {
    let mut px = vec![WHITE; W * H];
    for y in 0..H {
        for x in 0..W {
            let (xu, yu) = (x as u32, y as u32);
            let c = match y {
                // horizontal grey ramp
                0..=39 => {
                    let v = xu * 255 / 199;
                    rgb(v, v, v)
                }
                // colour bars
                40..=69 => {
                    const BARS: [(u32, u32, u32); 8] = [
                        (255, 255, 255),
                        (255, 255, 0),
                        (0, 255, 255),
                        (0, 255, 0),
                        (255, 0, 255),
                        (255, 0, 0),
                        (0, 0, 255),
                        (0, 0, 0),
                    ];
                    let (r, g, b) = BARS[x / 25];
                    rgb(r, g, b)
                }
                70..=149 => {
                    if x < 100 {
                        // a shaded disc on a light background
                        let (dx, dy) = (x as i32 - 50, y as i32 - 110);
                        let d2 = (dx * dx + dy * dy) as u32;
                        if d2 <= 36 * 36 {
                            let light = 255 - d2 * 200 / (36 * 36);
                            let shade = ((dx + dy + 72) as u32) * 80 / 144;
                            rgb(
                                light.saturating_sub(shade),
                                light.saturating_sub(shade / 2),
                                light,
                            )
                        } else {
                            rgb(230, 230, 230)
                        }
                    } else {
                        // 16 grey steps, vertical gradient inside each
                        let step = (xu - 100) / 25 + 4 * ((yu - 70) / 20);
                        let v = step * 17;
                        rgb(v, v, v)
                    }
                }
                // line patterns: 1 px and 2 px stripes, a checkerboard, solid black, solid white
                _ => match x / 40 {
                    0 => {
                        if x % 2 == 0 {
                            BLACK
                        } else {
                            WHITE
                        }
                    }
                    1 => {
                        if (y / 2) % 2 == 0 {
                            BLACK
                        } else {
                            WHITE
                        }
                    }
                    2 => {
                        if (x + y) % 2 == 0 {
                            BLACK
                        } else {
                            WHITE
                        }
                    }
                    3 => BLACK,
                    _ => WHITE,
                },
            };
            px[y * W + x] = c;
        }
    }
    px
}
