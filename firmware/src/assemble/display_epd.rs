//! An e-paper panel as the station's `Display`, and the crash screen: an SSD16xx part
//! (`ssd16xx::Panel` with the part's `Spec`: SSD1681, SSD1677, the SSD1608 class) or the
//! SSD2683 (`ssd16xx::ssd2683::Panel`, which keeps a 1-bit copy of the glass).
//!
//! The driver does the work: it converts the dirty area of the RGB565 framebuffer to 1-bit
//! rows, chooses between a partial and a full refresh (its refresh policy: the first picture,
//! every 24th update and after 15 minutes of partial updates are full ones) and returns when
//! the picture is on the glass, which is the contract of `Display::flush`. The frontend's
//! `prefer_full` (the screen changed completely) makes the next flush a full refresh, which
//! clears the ghosts of the previous screen. No housekeeping runs while nothing is flushed
//! (none is needed with the policy's defaults). A picture drawn at half the glass's resolution
//! (`table::Epd::scale`) is doubled on its way to the glass.
use core::sync::atomic::Ordering::Relaxed;

use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    Blocking,
    gpio::{AnyPin, Input, InputConfig, Level, Output, OutputConfig, Pull},
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
};
use halbus::{SpiWithCs, block_on};
use ssd16xx::{BeWords, Rgb565Frame, policy::RefreshKind};
use station::platform::{Display, Rect};

use super::{
    FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL,
    desc::{self, board},
    h,
    lines::Switch,
    panel_bus::{PanelBus, PanelDelay},
    table::{self, EpdChip, Screen},
    w,
};
use crate::fb::FrameBuf;

#[cfg(not(shared))]
pub type Panel = Epd;

/// (the Core2's count of SPI transfers whose completion was lost; none here)
#[cfg(not(shared))]
pub static LCD_LOST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// (the Core2's panel transfer counters; the e-paper panel has none)
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_XFERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_FB_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// The board's e-paper.
#[inline(always)]
fn epd() -> &'static table::Epd {
    match &board().screen {
        Screen::Epd(e) => e,
        #[cfg(shared)]
        #[allow(unreachable_patterns)] // (an image of e-papers only)
        _ => panic!("no e-paper"),
    }
}

/// Bytes of the picture at one bit a pixel.
#[inline(always)]
fn bits_len() -> usize {
    w() * h() / 8
}
/// Up to this many, the crash picture is on the panic handler's stack; a larger one is a
/// buffer set aside at start-up.
const STACK_BITS: usize = 5000;
static CRASH_BITS: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
/// The buffer for the SSD2683's copy of the glass, for the crash screen's driver.
#[cfg(board_display = "ssd2683")]
static SHADOW: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The controller's driver.
enum Driver {
    #[cfg(board_display = "ssd16xx")]
    Ssd16xx(ssd16xx::Panel<PanelSpi, Output<'static>, Output<'static>, Input<'static>, PanelDelay>),
    #[cfg(board_display = "ssd2683")]
    Ssd2683(
        ssd16xx::ssd2683::Panel<
            'static,
            PanelSpi,
            Output<'static>,
            Output<'static>,
            Input<'static>,
            PanelDelay,
        >,
    ),
}

type PanelSpi = SpiWithCs<PanelBus, Output<'static>>;

/// The picture to show, the framebuffer or the crash screen's: one type for the driver.
type Frame<'a> = &'a dyn Rgb565Frame;

/// The driver on its pins; in the panic handler for plain black and white.
fn driver(
    spi: PanelBus,
    [cs, dc, rst]: [Output<'static>; 3],
    busy: Input<'static>,
    delay: PanelDelay,
) -> Option<Driver> {
    let crash = matches!(delay, PanelDelay::Crash);
    let spi = SpiWithCs::new(spi, cs);
    match &epd().chip {
        #[cfg(board_display = "ssd16xx")]
        EpdChip::Ssd16xx(cfg) => {
            let mut cfg = *cfg;
            if crash {
                cfg.mono = ssd16xx::Mono::UI;
            }
            Some(Driver::Ssd16xx(ssd16xx::Panel::new(
                spi, dc, rst, busy, delay, cfg,
            )))
        }
        #[cfg(board_display = "ssd2683")]
        EpdChip::Ssd2683(cfg) => {
            let mut cfg = *cfg;
            if crash {
                cfg.mono = ssd16xx::Mono::UI;
            }
            let len = cfg.glass.frame_bytes();
            let shadow = if crash {
                let p = SHADOW.swap(core::ptr::null_mut(), Relaxed);
                if p.is_null() {
                    return None;
                }
                // SAFETY: the buffer was leaked at start-up for this and is handed out once.
                unsafe { core::slice::from_raw_parts_mut(p, len) }
            } else {
                alloc::vec![0u8; len].leak()
            };
            Some(Driver::Ssd2683(ssd16xx::ssd2683::Panel::new(
                spi, dc, rst, busy, delay, cfg, shadow,
            )))
        }
    }
}

/// The panel on its SPI bus (no DMA: a refresh moves the changed rows once or twice), its
/// supply switched on. Nothing is sent before the first flush.
#[allow(clippy::too_many_arguments)]
pub(super) async fn init(
    spi: impl esp_hal::spi::master::Instance + 'static,
    sck: impl esp_hal::gpio::OutputPin + 'static,
    mosi: impl esp_hal::gpio::OutputPin + 'static,
    cs: impl esp_hal::gpio::OutputPin + 'static,
    dc: impl esp_hal::gpio::OutputPin + 'static,
    rst: impl esp_hal::gpio::OutputPin + 'static,
    busy: impl esp_hal::gpio::InputPin + 'static,
    mut supply: desc::ScreenSupplyLine,
) -> Epd {
    let spi = Spi::new(
        spi,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(epd().hz))
            .with_mode(esp_hal::spi::Mode::_0),
    )
    .unwrap()
    .with_sck(sck)
    .with_mosi(mosi)
    .into_async();
    let out = OutputConfig::default();
    let cs = Output::new(cs, Level::High, out);
    let dc = Output::new(dc, Level::Low, out);
    let rst = Output::new(rst, Level::Low, out);
    let busy = Input::new(busy, busy_config());
    supply.set(true).await;
    Timer::after(Duration::from_millis(10)).await;
    if bits_len() > STACK_BITS {
        CRASH_BITS.store(alloc::vec![0u8; bits_len()].leak().as_mut_ptr(), Relaxed);
    }
    #[cfg(board_display = "ssd2683")]
    #[allow(irrefutable_let_patterns)] // (an image of one kind)
    if let EpdChip::Ssd2683(cfg) = &epd().chip {
        let buf = alloc::vec![0u8; cfg.glass.frame_bytes()].leak();
        SHADOW.store(buf.as_mut_ptr(), Relaxed);
    }
    Epd {
        panel: driver(PanelBus::Run(spi), [cs, dc, rst], busy, PanelDelay::Run).unwrap(),
        fb: FrameBuf::new(w(), h()),
        _supply: supply,
        full_next: false,
    }
}

fn busy_config() -> InputConfig {
    InputConfig::default().with_pull(if epd().busy_pull_up {
        Pull::Up
    } else {
        Pull::None
    })
}

pub struct Epd {
    panel: Driver,
    fb: FrameBuf,
    /// The panel supply, on for good.
    _supply: desc::ScreenSupplyLine,
    /// The next flush is a full refresh (`prefer_full`).
    full_next: bool,
}

impl Epd {
    /// (The ESP32's framebuffer moves to the APP core's PSRAM half; the S3 has one PSRAM
    /// mapping.)
    pub fn renew_frame(&mut self) {}
}

impl Display for Epd {
    type Frame = FrameBuf;

    fn frame(&mut self) -> &mut FrameBuf {
        &mut self.fb
    }

    async fn flush(&mut self, dirty: &[Rect]) {
        if dirty.is_empty() {
            return;
        }
        let t0 = Instant::now();
        let Some(mut frame) = BeWords::new(self.fb.pixels(), w() as u16, h() as u16) else {
            return;
        };
        let scale = epd().scale as i32;
        if scale == 2 {
            frame = frame.doubled();
        }
        let frame: Frame = &frame;
        let dirty = dirty
            .iter()
            .map(|r| (scale * r.x, scale * r.y, scale * r.w, scale * r.h));
        let now = t0.as_millis();
        let full = core::mem::take(&mut self.full_next);
        let r = match &mut self.panel {
            #[cfg(board_display = "ssd16xx")]
            Driver::Ssd16xx(p) if full => p.refresh_full(&frame, now).await,
            #[cfg(board_display = "ssd16xx")]
            Driver::Ssd16xx(p) => p.flush(&frame, dirty, now).await,
            #[cfg(board_display = "ssd2683")]
            Driver::Ssd2683(p) if full => p.refresh_full(&frame, now).await,
            #[cfg(board_display = "ssd2683")]
            Driver::Ssd2683(p) => p.flush(&frame, dirty, now).await,
        };
        match r {
            Ok(rep) => {
                let us = t0.elapsed().as_micros() as u32;
                FLUSH_COUNT.fetch_add(1, Relaxed);
                FLUSH_US_TOTAL.fetch_add(us, Relaxed);
                FLUSH_US_MAX.fetch_max(us, Relaxed);
                if rep.kind == Some(RefreshKind::Full) {
                    FLUSH_US_FULL.store(us, Relaxed);
                }
            }
            // (the driver starts over with a reset and a full refresh at the next flush)
            Err(e) => log::warn!("epd: {e}"),
        }
    }

    fn prefer_full(&mut self) {
        self.full_next = true;
    }
}

// =============================================================================================
// Crash screen

/// The crash picture, one bit per pixel.
struct Bits<'a>(&'a mut [u8]);

impl embedded_graphics_core::geometry::OriginDimensions for Bits<'_> {
    fn size(&self) -> embedded_graphics_core::geometry::Size {
        embedded_graphics_core::geometry::Size::new(w() as u32, h() as u32)
    }
}

impl embedded_graphics_core::draw_target::DrawTarget for Bits<'_> {
    type Color = embedded_graphics_core::pixelcolor::Rgb565;
    type Error = core::convert::Infallible;
    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = embedded_graphics_core::Pixel<Self::Color>>,
    {
        use embedded_graphics_core::pixelcolor::RgbColor;
        for embedded_graphics_core::Pixel(p, c) in pixels {
            if p.x < 0 || p.y < 0 || p.x as usize >= w() || p.y as usize >= h() {
                continue;
            }
            // (light = white: the dark red background goes black, the text white)
            let (r, g, b) = (c.r() as u32 * 8, c.g() as u32 * 4, c.b() as u32 * 8);
            let luma = (77 * r + 150 * g + 29 * b) >> 8;
            let i = p.y as usize * w() + p.x as usize;
            if luma >= 128 {
                self.0[i / 8] |= 0x80 >> (i % 8);
            } else {
                self.0[i / 8] &= !(0x80 >> (i % 8));
            }
        }
        Ok(())
    }
}

impl Rgb565Frame for Bits<'_> {
    fn width(&self) -> u16 {
        w() as u16 * epd().scale as u16
    }
    fn height(&self) -> u16 {
        h() as u16 * epd().scale as u16
    }
    fn pixel(&self, x: u16, y: u16) -> u16 {
        let scale = epd().scale as usize;
        let i = y as usize / scale * w() + x as usize / scale;
        if self.0[i / 8] & (0x80 >> (i % 8)) != 0 {
            0xFFFF
        } else {
            0
        }
    }
}

/// Best effort from the panic handler: the message with a full refresh, through a blocking
/// SPI driver on stolen peripherals (whatever state the async one was in). About 2 s of
/// busy-waiting; never allocates (a picture larger than [`STACK_BITS`] is drawn into the buffer
/// set aside at start-up).
pub fn crash_screen(title: &str, text: &str) {
    let len = bits_len();
    if len <= STACK_BITS {
        let mut b = [0xFFu8; STACK_BITS];
        crash_on(Bits(&mut b[..len]), title, text);
    } else {
        let p = CRASH_BITS.swap(core::ptr::null_mut(), Relaxed);
        if p.is_null() {
            return;
        }
        // SAFETY: the buffer was leaked at start-up for this and is handed out once.
        let b = unsafe { core::slice::from_raw_parts_mut(p, len) };
        b.fill(0xFF);
        crash_on(Bits(b), title, text);
    }
}

fn crash_on(mut bits: Bits<'_>, title: &str, text: &str) {
    let out = OutputConfig::default();
    // (the supply stays on: it is the same pin level the running firmware set)
    #[cfg(not(shared))]
    let (spi, pins, _supply) = {
        let p = unsafe { esp_hal::peripherals::Peripherals::steal() };
        let pins: [AnyPin<'static>; 6] = [
            desc::pin!(p, screen_sclk).into(),
            desc::pin!(p, screen_mosi).into(),
            desc::pin!(p, screen_cs).into(),
            desc::pin!(p, screen_dc).into(),
            desc::pin!(p, screen_reset).into(),
            desc::pin!(p, screen_busy).into(),
        ];
        #[cfg(board_screen_supply = "gpio")]
        let supply = Output::new(
            desc::pin!(p, screen_supply),
            desc::SCREEN_SUPPLY_HIGH.into(),
            out,
        );
        #[cfg(not(board_screen_supply = "gpio"))]
        let supply = ();
        (desc::periph!(p, screen), pins, supply)
    };
    #[cfg(shared)]
    let (spi, pins, _supply) = {
        let Some((port, pins)) = wires() else {
            return;
        };
        let supply = match board().wires.screen_supply {
            table::LineAt::Soc(i, high) => {
                let (n, _) = board().wires.lines[i as usize];
                Some(Output::new(desc::pin(n), high.into(), out))
            }
            _ => None,
        };
        (desc::spi(port), pins, supply)
    };
    let [sck, mosi, cs, dc, rst, busy] = pins;
    let config = SpiConfig::default().with_frequency(Rate::from_hz(epd().hz));
    let Ok(spi) = Spi::<Blocking>::new(spi, config) else {
        return;
    };
    let spi = spi.with_sck(sck).with_mosi(mosi);
    let cs = Output::new(cs, Level::High, out);
    let dc = Output::new(dc, Level::Low, out);
    let rst = Output::new(rst, Level::High, out);
    let busy = Input::new(busy, busy_config());
    let Some(panel) = driver(PanelBus::Crash(spi), [cs, dc, rst], busy, PanelDelay::Crash) else {
        return;
    };
    crate::fb::draw_crash_text(&mut bits, title, text);
    let bits: Frame = &bits;
    match panel {
        #[cfg(board_display = "ssd16xx")]
        Driver::Ssd16xx(mut p) => {
            let _ = block_on(p.refresh_full(&bits, 0));
        }
        #[cfg(board_display = "ssd2683")]
        Driver::Ssd2683(mut p) => {
            let _ = block_on(p.refresh_full(&bits, 0));
        }
    }
}

/// Where the board has the panel: the SPI port; SCLK, MOSI, CS, D/C, reset, BUSY.
#[cfg(shared)]
pub(super) fn wires() -> Option<(u8, [AnyPin<'static>; 6])> {
    match *desc::screen_wires() {
        table::ScreenWires::Epd { port, pins } => Some((port, pins.map(desc::pin))),
        #[allow(unreachable_patterns)] // (an image of e-papers only)
        _ => None,
    }
}
