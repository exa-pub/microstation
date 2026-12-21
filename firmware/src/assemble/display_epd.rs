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
//! (`board_screen_scale = "2"`) is doubled on its way to the glass.
use core::sync::atomic::Ordering::Relaxed;

use embassy_time::{Delay, Duration, Instant, Timer};
use esp_hal::{
    Async, Blocking,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
};
use halbus::{BlockingDelay, BlockingSpiBus, SpiWithCs, block_on};
use ssd16xx::{BeBytes, policy::RefreshKind};
#[cfg(board_screen_scale = "2")]
use ssd16xx::convert::Rgb565Frame;
use station::platform::{Display, Rect};

use super::{
    FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL, H, W,
    desc::{self, SCREEN_HZ},
    lines::Switch,
};
use crate::fb::FrameBuf;

pub type Panel = Epd;

/// (the Core2's count of SPI transfers whose completion was lost; none here)
pub static LCD_LOST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// (the Core2's panel transfer counters; the e-paper panel has none)
#[cfg(feature = "bringup")]
pub static LCD_XFERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(feature = "bringup")]
pub static LCD_FB_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Bytes of the picture at one bit a pixel.
const BITS: usize = W * H / 8;
/// Up to this many, the crash picture is on the panic handler's stack; a larger one is a
/// buffer set aside at start-up.
const STACK_BITS: usize = 5000;
static CRASH_BITS: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
/// The SSD2683's copy of the glass, for the crash screen's driver.
#[cfg(board_display = "ssd2683")]
static SHADOW: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

#[cfg(board_display = "ssd16xx")]
type Driver<SPI, D> = ssd16xx::Panel<SPI, Output<'static>, Output<'static>, Input<'static>, D>;
#[cfg(board_display = "ssd2683")]
type Driver<SPI, D> =
    ssd16xx::ssd2683::Panel<'static, SPI, Output<'static>, Output<'static>, Input<'static>, D>;

/// The driver on its pins, with the controller's configuration `cfg`.
#[cfg(board_display = "ssd16xx")]
fn driver<SPI: embedded_hal_async::spi::SpiDevice, D: embedded_hal_async::delay::DelayNs>(
    spi: SPI,
    dc: Output<'static>,
    rst: Output<'static>,
    busy: Input<'static>,
    delay: D,
    cfg: ssd16xx::PanelConfig,
) -> Option<Driver<SPI, D>> {
    Some(ssd16xx::Panel::new(spi, dc, rst, busy, delay, cfg))
}
#[cfg(board_display = "ssd2683")]
fn driver<SPI: embedded_hal_async::spi::SpiDevice, D: embedded_hal_async::delay::DelayNs>(
    spi: SPI,
    dc: Output<'static>,
    rst: Output<'static>,
    busy: Input<'static>,
    delay: D,
    cfg: ssd16xx::ssd2683::Config,
) -> Option<Driver<SPI, D>> {
    let p = SHADOW.swap(core::ptr::null_mut(), Relaxed);
    if p.is_null() {
        return None;
    }
    // SAFETY: the buffer was leaked at start-up for this and is handed out once.
    let shadow = unsafe { core::slice::from_raw_parts_mut(p, cfg.glass.frame_bytes()) };
    Some(ssd16xx::ssd2683::Panel::new(
        spi, dc, rst, busy, delay, cfg, shadow,
    ))
}

/// The panel on its SPI bus (no DMA: a refresh moves the changed rows once or twice), its
/// supply switched on. Nothing is sent before the first flush.
#[allow(clippy::too_many_arguments)]
pub(super) async fn init(
    spi: desc::ScreenPeriph,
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
            .with_frequency(Rate::from_hz(SCREEN_HZ))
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
    if BITS > STACK_BITS {
        CRASH_BITS.store(alloc::vec![0u8; BITS].leak().as_mut_ptr(), Relaxed);
    }
    #[cfg(board_display = "ssd2683")]
    SHADOW.store(
        alloc::vec![0u8; desc::EPD_CONFIG.glass.frame_bytes()]
            .leak()
            .as_mut_ptr(),
        Relaxed,
    );
    Epd {
        panel: driver(
            SpiWithCs::new(spi, cs),
            dc,
            rst,
            busy,
            Delay,
            desc::EPD_CONFIG,
        )
        .unwrap(),
        fb: FrameBuf::new(W, H),
        _supply: supply,
        full_next: false,
    }
}

fn busy_config() -> InputConfig {
    InputConfig::default().with_pull(if desc::SCREEN_BUSY_PULL_UP {
        Pull::Up
    } else {
        Pull::None
    })
}

type PanelSpi = SpiWithCs<Spi<'static, Async>, Output<'static>>;

pub struct Epd {
    panel: Driver<PanelSpi, Delay>,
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

/// A picture at half the glass's resolution, each pixel doubled.
#[cfg(board_screen_scale = "2")]
struct Doubled<F>(F);

#[cfg(board_screen_scale = "2")]
impl<F: Rgb565Frame> Rgb565Frame for Doubled<F> {
    fn width(&self) -> u16 {
        2 * self.0.width()
    }
    fn height(&self) -> u16 {
        2 * self.0.height()
    }
    fn pixel(&self, x: u16, y: u16) -> u16 {
        self.0.pixel(x / 2, y / 2)
    }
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
        let Some(frame) = BeBytes::new(self.fb.rows(0, H), W as u16, H as u16) else {
            return;
        };
        #[cfg(board_screen_scale = "2")]
        let frame = Doubled(frame);
        #[cfg(board_screen_scale = "2")]
        let dirty = dirty.iter().map(|r| (2 * r.x, 2 * r.y, 2 * r.w, 2 * r.h));
        #[cfg(not(board_screen_scale = "2"))]
        let dirty = dirty.iter().map(|r| (r.x, r.y, r.w, r.h));
        let now = t0.as_millis();
        let r = if core::mem::take(&mut self.full_next) {
            self.panel.refresh_full(&frame, now).await
        } else {
            self.panel.flush(&frame, dirty, now).await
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
        embedded_graphics_core::geometry::Size::new(W as u32, H as u32)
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
            if p.x < 0 || p.y < 0 || p.x as usize >= W || p.y as usize >= H {
                continue;
            }
            // (light = white: the dark red background goes black, the text white)
            let (r, g, b) = (c.r() as u32 * 8, c.g() as u32 * 4, c.b() as u32 * 8);
            let luma = (77 * r + 150 * g + 29 * b) >> 8;
            let i = p.y as usize * W + p.x as usize;
            if luma >= 128 {
                self.0[i / 8] |= 0x80 >> (i % 8);
            } else {
                self.0[i / 8] &= !(0x80 >> (i % 8));
            }
        }
        Ok(())
    }
}

impl ssd16xx::Rgb565Frame for Bits<'_> {
    fn width(&self) -> u16 {
        W as u16
    }
    fn height(&self) -> u16 {
        H as u16
    }
    fn pixel(&self, x: u16, y: u16) -> u16 {
        let i = y as usize * W + x as usize;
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
    if BITS <= STACK_BITS {
        let mut b = [0xFFu8; if BITS <= STACK_BITS { BITS } else { 0 }];
        crash_on(Bits(&mut b), title, text);
    } else {
        let p = CRASH_BITS.swap(core::ptr::null_mut(), Relaxed);
        if p.is_null() {
            return;
        }
        // SAFETY: the buffer was leaked at start-up for this and is handed out once.
        let b = unsafe { core::slice::from_raw_parts_mut(p, BITS) };
        b.fill(0xFF);
        crash_on(Bits(b), title, text);
    }
}

fn crash_on(mut bits: Bits<'_>, title: &str, text: &str) {
    let p = unsafe { esp_hal::peripherals::Peripherals::steal() };
    let Ok(spi) = Spi::<Blocking>::new(
        desc::periph!(p, screen),
        SpiConfig::default().with_frequency(Rate::from_hz(SCREEN_HZ)),
    ) else {
        return;
    };
    let spi = spi
        .with_sck(desc::pin!(p, screen_sclk))
        .with_mosi(desc::pin!(p, screen_mosi));
    let out = OutputConfig::default();
    let cs = Output::new(desc::pin!(p, screen_cs), Level::High, out);
    let dc = Output::new(desc::pin!(p, screen_dc), Level::Low, out);
    let rst = Output::new(desc::pin!(p, screen_reset), Level::High, out);
    let busy = Input::new(desc::pin!(p, screen_busy), busy_config());
    // (the supply stays on: it is the same pin level the running firmware set)
    #[cfg(board_screen_supply = "gpio")]
    let _supply = Output::new(
        desc::pin!(p, screen_supply),
        desc::SCREEN_SUPPLY_HIGH.into(),
        out,
    );
    let Some(mut panel) = driver(
        SpiWithCs::new(BlockingSpiBus(spi), cs),
        dc,
        rst,
        busy,
        BlockingDelay(esp_hal::delay::Delay::new()),
        desc::EPD_CRASH,
    ) else {
        return;
    };
    crate::fb::draw_crash_text(&mut bits, title, text);
    #[cfg(board_screen_scale = "2")]
    let bits = Doubled(&bits);
    let _ = block_on(panel.refresh_full(&bits, 0));
}
