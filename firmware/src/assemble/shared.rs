//! A shared image (`cfg(shared)`): the descriptions of all its boards, the choice of one at boot
//! by the id on the flash, and its pins and peripherals from data.
//!
//! The macros have the names `boarddesc` gives an image of one board, so `init` reads the same.
use core::sync::atomic::{AtomicPtr, Ordering};

use embedded_storage::nor_flash::ReadNorFlash;
#[cfg(board_soc = "esp32s3")]
use esp_hal::efuse;
#[cfg(not(board_soc = "esp32"))]
use esp_hal::i2s::AnyI2s;
use esp_hal::{
    gpio::{AnyPin, Level, Output, OutputConfig},
    i2c::master::AnyI2c,
    spi::master::AnySpi,
};

use super::{
    desc::{BOARDS, WITHOUT_ID},
    lines::{Remote, Switch},
    table::{Desc, LineAt, NO_PIN, ScreenWires},
};
#[cfg(all(board_pmic = "axp192", board_pmic = "axp2101"))]
use super::{I2cBus, Locked, table::PmicChip};

static BOARD: AtomicPtr<Desc> = AtomicPtr::new(core::ptr::null_mut());

/// The board this is. Only after [`choose`] found one: `main` goes no further without.
#[inline]
pub fn board() -> &'static Desc {
    // SAFETY: null, or one of `BOARDS`
    match unsafe { BOARD.load(Ordering::Relaxed).as_ref() } {
        Some(b) => b,
        None => no_board(),
    }
}

/// [`board`] before there is one (the panic screen of a panic that early).
pub fn chosen() -> bool {
    !BOARD.load(Ordering::Relaxed).is_null()
}

#[cold]
#[inline(never)]
fn no_board() -> ! {
    panic!("no board chosen")
}

/// Why there is no board.
pub enum Unknown {
    /// No id on the flash, and no board of the image goes without.
    NoId,
    /// None of this image's boards.
    NotHere(fwupdate::BoardId),
    /// The chip is not the board's.
    WrongChip(fwupdate::BoardId),
}

/// Find the board by the id on the flash. Drives nothing.
pub fn choose(flash: &mut impl ReadNorFlash) -> Result<(), Unknown> {
    let mut record = [0u8; fwupdate::BOARD_LEN];
    let id = match flash.read(fwupdate::BOARD_AT, &mut record) {
        Ok(()) => fwupdate::read_board(&record),
        Err(_) => None,
    };
    let b = match (&id, WITHOUT_ID) {
        (Some(id), _) => BOARDS
            .iter()
            .find(|b| b.caps.id == id.as_str())
            .ok_or(Unknown::NotHere(*id))?,
        // (released before there were ids: the one board of the image with this flash)
        (None, Some((i, bytes))) if bytes.is_none_or(|n| n == flash.capacity()) => &BOARDS[i],
        _ => return Err(Unknown::NoId),
    };
    if !fits(b) {
        return Err(id.map_or(Unknown::NoId, Unknown::WrongChip));
    }
    set(b);
    Ok(())
}

fn set(b: &'static Desc) {
    BOARD.store(b as *const Desc as *mut Desc, Ordering::Relaxed);
}

/// The Core2s' power chips, an AXP192 or an AXP2101, answer at the same address, and what sets up
/// the one sets wrong voltages in the other (the ESP32's own supply among them). So before the
/// first write the chip says which it is, and the board becomes the image's one with that chip,
/// whatever the id on the flash says. False: it does not say; then it must not be set up.
#[cfg(all(board_pmic = "axp192", board_pmic = "axp2101"))]
pub(super) async fn know_power_chip(bus: &I2cBus) -> bool {
    let b = board();
    let mut found = None;
    // (tried twice, as the drivers' reads before a change: a failed transfer frees the bus)
    for _ in 0..2 {
        // (one register on both chips)
        let mut bus = bus.lock().await;
        found = match axp2101::Axp2101::new(Locked(&mut bus), b.pmic.addr).chip_id().await {
            Ok(axp192::CHIP_ID) => Some(PmicChip::Axp192),
            Ok(axp2101::CHIP_ID) => Some(PmicChip::Axp2101),
            _ => None,
        };
        if found.is_some() {
            break;
        }
    }
    let Some(chip) = found else {
        log::error!("board: no power chip known here: not set up");
        return false;
    };
    if b.pmic.chip == chip {
        return true;
    }
    let Some(other) = BOARDS.iter().find(|b| b.pmic.chip == chip) else {
        return false;
    };
    log::warn!("board: {} by its power chip, not {}", other.caps.id, b.caps.id);
    set(other);
    true
}

/// The chip can be the board's. An octal PSRAM in the package holds GPIO33 to GPIO37, which a
/// board with a quad one may drive; the other way round the PSRAM's set-up would drive them.
/// (That a board's pins are free, and each used once, is checked when the image is built.)
#[cfg(board_soc = "esp32s3")]
fn fits(b: &Desc) -> bool {
    // (the eFuse: 0 none in the package, 1 8 MB, 2 2 MB, 3 16 MB)
    match efuse::read_field_le::<u8>(efuse::PSRAM_CAP) {
        1 | 3 => b.wires.psram_octal,
        2 => !b.wires.psram_octal,
        _ => true,
    }
}

/// (another chip's PSRAM has pins of its own, or the same on every board)
#[cfg(not(board_soc = "esp32s3"))]
fn fits(_: &Desc) -> bool {
    true
}

// ---------------------------------------------------------------------------------------------
// pins and peripherals

/// The pin of GPIO `n`.
pub fn pin(n: u8) -> AnyPin<'static> {
    // SAFETY: the descriptions use each pin once (or name it shared); `init` takes each once
    unsafe { AnyPin::steal(n) }
}

/// The same, where a board may do without.
pub fn opt_pin(n: u8) -> Option<AnyPin<'static>> {
    (n != NO_PIN).then(|| pin(n))
}

// (SAFETY of the three: a board's buses are on different ports, checked by `boarddesc`)
pub fn i2c(port: u8) -> AnyI2c<'static> {
    use esp_hal::peripherals::{I2C0, I2C1};
    match port {
        0 => unsafe { I2C0::steal() }.into(),
        _ => unsafe { I2C1::steal() }.into(),
    }
}

#[cfg(not(board_soc = "esp32"))]
pub fn i2s(port: u8) -> AnyI2s<'static> {
    use esp_hal::peripherals::{I2S0, I2S1};
    match port {
        0 => unsafe { I2S0::steal() }.into(),
        _ => unsafe { I2S1::steal() }.into(),
    }
}

#[allow(dead_code)] // (an image of OLEDs only)
pub fn spi(port: u8) -> AnySpi<'static> {
    use esp_hal::peripherals::{SPI2, SPI3};
    match port {
        2 => unsafe { SPI2::steal() }.into(),
        _ => unsafe { SPI3::steal() }.into(),
    }
}

/// Reads an ADC pad: its millivolts.
#[allow(dead_code)]
pub type AdcRead = alloc::boxed::Box<dyn FnMut() -> Option<u16>>;

/// ADC1's pad `n` at 11 dB, calibrated; `None`: no board of the image has one there. A closure,
/// as the pin is part of esp-hal's types. (A board has one such pad: the ladder's or the
/// battery's, checked by `boarddesc`.)
#[allow(dead_code)]
pub fn adc_pad(n: u8) -> Option<AdcRead> {
    #[allow(unused_macros)]
    macro_rules! on {
        ($n:literal, $gpio:ident) => {
            if n == $n {
                use esp_hal::{
                    analog::adc::{Adc, AdcCalCurve, AdcConfig, Attenuation},
                    peripherals::{self, ADC1},
                };
                // SAFETY: the pad and the ADC are this reader's alone
                let (adc, pin) = unsafe { (ADC1::steal(), peripherals::$gpio::steal()) };
                let mut cfg = AdcConfig::new();
                let mut pin = cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(pin, Attenuation::_11dB);
                let mut adc = Adc::new(adc, cfg);
                return Some(alloc::boxed::Box::new(move || {
                    nb::block!(adc.read_oneshot(&mut pin)).ok()
                }));
            }
        };
    }
    super::desc::adc_pads!(on);
    let _ = n;
    None
}

// DMA channels by role, the same on every board (a DSI panel's stream has a DMA of its own). The
// ESP32's belong to the ports: the screen's is SPI3's (checked by `boarddesc`), its audio has the
// two I2S ports' own (`audio_pdm_i2s`).
#[cfg(board_soc = "esp32")]
pub type ScreenDma = esp_hal::peripherals::DMA_SPI3<'static>;
#[cfg(not(board_soc = "esp32"))]
pub type AudioPeriph = AnyI2s<'static>;
#[cfg(not(board_soc = "esp32"))]
pub type AudioDma = esp_hal::peripherals::DMA_CH0<'static>;
#[cfg(not(board_soc = "esp32"))]
#[allow(dead_code)] // (a microphone on a port of its own)
pub type MicPeriph = AnyI2s<'static>;
#[cfg(not(board_soc = "esp32"))]
#[allow(dead_code)] // (a microphone on a port of its own)
pub type MicDma = esp_hal::peripherals::DMA_CH1<'static>;
#[cfg(board_soc = "esp32s3")]
pub type ScreenDma = esp_hal::peripherals::DMA_CH2<'static>;
#[cfg(board_soc = "esp32s3")]
#[allow(dead_code)]
pub const SCREEN_DMA_CH: u8 = 2;
/// (an RGB panel's copies into its bounce buffers)
#[cfg(board_soc = "esp32s3")]
#[allow(dead_code)]
pub type ScreenCopyDma = esp_hal::peripherals::DMA_CH3<'static>;
#[cfg(board_soc = "esp32s3")]
#[allow(dead_code)]
pub const SCREEN_COPY_DMA_CH: u8 = 3;

/// The screen's bus.
pub fn screen_wires() -> &'static ScreenWires {
    &board().wires.screen
}

// ---------------------------------------------------------------------------------------------
// lines

/// The most lines on SoC pins (`boarddesc`'s `MAX_LINES`).
const LINES: usize = 8;

/// The SoC's power lines, until a driver takes them.
pub struct PowerLines([Option<Output<'static>>; LINES]);

impl PowerLines {
    /// Every line at its first level.
    pub fn new() -> Self {
        let mut lines = [const { None }; LINES];
        for (l, &(n, high)) in lines.iter_mut().zip(board().wires.lines) {
            let level = if high { Level::High } else { Level::Low };
            *l = Some(Output::new(pin(n), level, OutputConfig::default()));
        }
        Self(lines)
    }

    /// Line `i` to `high`.
    pub fn set(&mut self, i: u8, high: bool) {
        if let Some(Some(l)) = self.0.get_mut(i as usize) {
            l.set_level(high.into());
        }
    }

    /// The line a driver switches.
    pub fn take(&mut self, at: LineAt) -> AnyLine {
        match at {
            LineAt::None => AnyLine::None,
            LineAt::Soc(i, high) => match self.0.get_mut(i as usize).and_then(Option::take) {
                Some(l) => AnyLine::Soc(l, high),
                None => AnyLine::None,
            },
            LineAt::Part(r) => AnyLine::Part(r),
        }
    }
}

/// A line by where the board has it.
pub enum AnyLine {
    None,
    Soc(Output<'static>, bool),
    Part(Remote),
}

impl Switch for AnyLine {
    async fn set(&mut self, on: bool) {
        match self {
            AnyLine::None => {}
            AnyLine::Soc(l, high) => l.set_level((on == *high).into()),
            AnyLine::Part(r) => r.set(on).await,
        }
    }
}

pub type AmpLine = AnyLine;
#[allow(dead_code)] // (an image without keys or an audio engine)
pub type AudioSupplyLine = AnyLine;
pub type VibrationLine = AnyLine;
#[allow(dead_code)]
pub type LedLine = AnyLine;
#[allow(dead_code)]
pub type LatchLine = AnyLine;
#[allow(dead_code)] // (an e-paper's)
pub type ScreenSupplyLine = AnyLine;

/// The SoC's power lines, each at its first level.
macro_rules! power_lines {
    ($p:ident) => {
        $crate::assemble::shared::PowerLines::new()
    };
}
/// A line by its role.
macro_rules! role_line {
    ($l:ident, $role:ident) => {
        $l.take($crate::assemble::desc::board().wires.$role)
    };
}
pub(crate) use {power_lines, role_line};
