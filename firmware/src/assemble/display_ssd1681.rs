//! The e-paper panel as the station's `Display`, and the crash screen.
//!
//! `ssd16xx::Panel` does the work: it converts the dirty area of the RGB565 framebuffer
//! to 1-bit rows, chooses between a partial and a full refresh (its refresh policy: the first
//! picture, every 24th update and after 15 minutes of partial updates are full ones) and returns
//! when the picture is on the glass, which is the contract of `Display::flush`. The frontend's
//! `prefer_full` (the screen changed completely) makes the next flush a full refresh, which
//! clears the ghosts of the previous screen. No housekeeping runs while nothing is flushed
//! (none is needed with the policy's defaults).
use core::sync::atomic::Ordering::Relaxed;

use embassy_time::{Delay, Duration, Instant, Timer};
use esp_hal::{
    Async, Blocking,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
};
use halbus::{BlockingDelay, BlockingSpiBus, SpiWithCs, block_on};
use ssd16xx::{
    BeBytes,
    convert::{Mono, Rgb565Frame},
    panel::{Panel as EpdPanel, PanelConfig},
    policy::RefreshKind,
};
use station::platform::{Display, Rect};

use super::{
    FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL, H, W,
    desc::{self, SPI_HZ},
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

/// The panel on its SPI bus (no DMA: a refresh moves at most 2 x 5000 bytes), its supply
/// switched on. Nothing is sent before the first flush.
#[allow(clippy::too_many_arguments)]
pub(super) async fn init(
    spi: desc::SpiPeriph,
    sck: impl esp_hal::gpio::OutputPin + 'static,
    mosi: impl esp_hal::gpio::OutputPin + 'static,
    cs: impl esp_hal::gpio::OutputPin + 'static,
    dc: impl esp_hal::gpio::OutputPin + 'static,
    rst: impl esp_hal::gpio::OutputPin + 'static,
    busy: impl esp_hal::gpio::InputPin + 'static,
    mut supply: Output<'static>,
) -> Epd {
    let spi = Spi::new(
        spi,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(SPI_HZ))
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
    super::set_line(&mut supply, desc::EPD_SUPPLY_ACTIVE_HIGH, true);
    Timer::after(Duration::from_millis(10)).await;
    Epd {
        panel: EpdPanel::new(
            SpiWithCs::new(spi, cs),
            dc,
            rst,
            busy,
            Delay,
            PanelConfig::new(&ssd16xx::SSD1681_200X200),
        ),
        fb: FrameBuf::new(W, H),
        _supply: supply,
        full_next: false,
    }
}

fn busy_config() -> InputConfig {
    InputConfig::default().with_pull(if desc::EPD_BUSY_PULL_UP {
        Pull::Up
    } else {
        Pull::None
    })
}

type PanelSpi = SpiWithCs<Spi<'static, Async>, Output<'static>>;
type Driver = EpdPanel<PanelSpi, Output<'static>, Output<'static>, Input<'static>, Delay>;

pub struct Epd {
    panel: Driver,
    fb: FrameBuf,
    /// The panel supply, on for good.
    _supply: Output<'static>,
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
        let Some(frame) = BeBytes::new(self.fb.rows(0, H), W as u16, H as u16) else {
            return;
        };
        let now = t0.as_millis();
        let r = if core::mem::take(&mut self.full_next) {
            self.panel.refresh_full(&frame, now).await
        } else {
            self.panel
                .flush(&frame, dirty.iter().map(|r| (r.x, r.y, r.w, r.h)), now)
                .await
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

/// The crash picture, one bit per pixel (5 kB on the panic handler's stack).
struct Bits([u8; W * H / 8]);

impl embedded_graphics_core::geometry::OriginDimensions for Bits {
    fn size(&self) -> embedded_graphics_core::geometry::Size {
        embedded_graphics_core::geometry::Size::new(W as u32, H as u32)
    }
}

impl embedded_graphics_core::draw_target::DrawTarget for Bits {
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

impl Rgb565Frame for Bits {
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
/// busy-waiting; never allocates.
pub fn crash_screen(title: &str, text: &str) {
    let p = unsafe { esp_hal::peripherals::Peripherals::steal() };
    let Ok(spi) = Spi::<Blocking>::new(
        desc::periph!(p, spi),
        SpiConfig::default().with_frequency(Rate::from_hz(SPI_HZ)),
    ) else {
        return;
    };
    let spi = spi
        .with_sck(desc::pin!(p, spi_sclk))
        .with_mosi(desc::pin!(p, spi_mosi));
    let out = OutputConfig::default();
    let cs = Output::new(desc::pin!(p, epd_cs), Level::High, out);
    let dc = Output::new(desc::pin!(p, epd_dc), Level::Low, out);
    let rst = Output::new(desc::pin!(p, epd_reset), Level::High, out);
    let busy = Input::new(desc::pin!(p, epd_busy), busy_config());
    // (the supply stays on: it is the same pin level the running firmware set)
    let on = (desc::EPD_SUPPLY_ACTIVE_HIGH).into();
    let _supply = Output::new(desc::pin!(p, line_epd_supply), on, out);
    let mut panel = EpdPanel::new(
        SpiWithCs::new(BlockingSpiBus(spi), cs),
        dc,
        rst,
        busy,
        BlockingDelay(esp_hal::delay::Delay::new()),
        PanelConfig {
            mono: Mono::UI,
            ..PanelConfig::new(&ssd16xx::SSD1681_200X200)
        },
    );
    let mut bits = Bits([0xFF; W * H / 8]);
    crate::fb::draw_crash_text(&mut bits, title, text);
    let _ = block_on(panel.refresh_full(&bits, 0));
}
