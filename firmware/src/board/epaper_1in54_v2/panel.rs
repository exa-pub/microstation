//! The e-paper panel as the station's `Display`, and the crash screen.
//!
//! `epaper_1in54_v2_bsp::Panel` does the work: it converts the dirty area of the RGB565 framebuffer
//! to 1-bit rows, chooses between a partial and a full refresh (its refresh policy: the first
//! picture, every 24th update and after 15 minutes of partial updates are full ones) and returns
//! when the picture is on the glass, which is the contract of `Display::flush`. The frontend's
//! `prefer_full` (the screen changed completely) makes the next flush a full refresh, which
//! clears the ghosts of the previous screen. No housekeeping runs while nothing is flushed
//! (none is needed with the policy's defaults; `boards/epaper-1in54-v2/bsp/README.md`).
use core::sync::atomic::Ordering::Relaxed;

use epaper_1in54_v2_bsp::{
    BeBytes,
    blocking::{BlockingDelay, SpiWithCs, block_on},
    convert::{Mono, Rgb565Frame},
    panel::{Panel as EpdPanel, PanelConfig},
    policy::RefreshKind,
};
use embassy_time::{Delay, Instant};
use esp_hal::{
    Async, Blocking,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
};
use station::platform::{Display, Rect};

use super::{EPD_SPI_HZ, FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL, H, W};
use crate::fb::FrameBuf;

type PanelSpi = SpiWithCs<Spi<'static, Async>, Output<'static>>;
type Driver = EpdPanel<PanelSpi, Output<'static>, Output<'static>, Input<'static>, Delay>;

pub struct Epd {
    panel: Driver,
    fb: FrameBuf,
    /// The panel supply (low = on), on for good.
    _supply: Output<'static>,
    /// The next flush is a full refresh (`prefer_full`).
    full_next: bool,
}

impl Epd {
    pub(super) fn new(panel: Driver, fb: FrameBuf, supply: Output<'static>) -> Self {
        Self {
            panel,
            fb,
            _supply: supply,
            full_next: false,
        }
    }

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

/// An esp-hal blocking SPI bus as an async one whose futures are ready at once (for
/// `epaper_1in54_v2_bsp::blocking::block_on` in the panic handler).
struct BusNow<T>(T);

impl<T: embedded_hal::spi::ErrorType> embedded_hal_async::spi::ErrorType for BusNow<T> {
    type Error = T::Error;
}

impl<T: embedded_hal::spi::SpiBus> embedded_hal_async::spi::SpiBus for BusNow<T> {
    async fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(words)
    }
    async fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.0.write(words)
    }
    async fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), Self::Error> {
        self.0.transfer(read, write)
    }
    async fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        self.0.transfer_in_place(words)
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush()
    }
}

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
        p.SPI2,
        SpiConfig::default().with_frequency(Rate::from_hz(EPD_SPI_HZ)),
    ) else {
        return;
    };
    let spi = spi.with_sck(p.GPIO12).with_mosi(p.GPIO13);
    let out = OutputConfig::default();
    let cs = Output::new(p.GPIO11, Level::High, out);
    let dc = Output::new(p.GPIO10, Level::Low, out);
    let rst = Output::new(p.GPIO9, Level::High, out);
    let busy = Input::new(p.GPIO8, InputConfig::default().with_pull(Pull::Up));
    // (the supply stays on: it is the same pin level the running firmware set)
    let _supply = Output::new(p.GPIO6, Level::Low, out);
    let mut panel = EpdPanel::new(
        SpiWithCs::new(BusNow(spi), cs),
        dc,
        rst,
        busy,
        BlockingDelay(esp_hal::delay::Delay::new()),
        PanelConfig {
            mono: Mono::UI,
            ..PanelConfig::default()
        },
    );
    let mut bits = Bits([0xFF; W * H / 8]);
    crate::fb::draw_crash_text(&mut bits, title, text);
    let _ = block_on(panel.refresh_full(&bits, 0));
}
