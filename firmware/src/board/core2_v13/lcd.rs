//! ILI9342C: the LCD on SPI3 with DMA, and the crash screen.
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use embassy_time::{Duration, Instant};
use esp_hal::{
    Async,
    gpio::{Level, Output, OutputConfig},
    peripherals::Peripherals,
    spi::master::{Spi, SpiDma},
    time::Rate,
};
use ili9342c::Ili9342c;
use station::platform::{Display, Rect};

use crate::fb::FrameBuf;

use super::{W, H, LCD_BOUNCE};

pub struct Lcd {
    pub(super) drv: Ili9342c<LcdSpi, Output<'static>, Output<'static>>,
    pub(super) fb: FrameBuf,
}

/// The panel's SPI bus with DMA: every write goes out one DMA buffer at a time, each with a
/// deadline.
///
/// On the ESP32 the "transfer done" flag and its interrupt enable share one register, and
/// the driver enables the interrupt with a read-modify-write. A transfer that finishes
/// between that read and that write has its flag written back as 0: the interrupt never
/// comes and the future waits for ever. The window is a few instructions wide, but this
/// core is stopped at an arbitrary instruction for 5 to 20 ms whenever the other core
/// erases or programs flash (`platform::flash`), and then the transfer (1.6 ms at most)
/// always finishes inside the window. Seen on the board: the UI froze for good within two
/// seconds of flash writes while a spinner was on the screen (SPI3 idle, done flag clear,
/// interrupt enabled). When the deadline passes the bytes have long been sent: go on.
pub(super) struct LcdSpi(pub(super) SpiDma<'static, Async>);

impl embedded_hal_async::spi::ErrorType for LcdSpi {
    type Error = core::convert::Infallible;
}

impl embedded_hal_async::spi::SpiBus for LcdSpi {
    async fn write(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        for chunk in data.chunks(LCD_BOUNCE) {
            #[cfg(feature = "bringup")]
            LCD_XFERS.fetch_add(1, Relaxed);
            let sent =
                embassy_time::with_timeout(Duration::from_millis(100), self.0.write_async(chunk))
                    .await;
            if sent.is_err() {
                LCD_LOST.fetch_add(1, Relaxed);
            }
        }
        Ok(())
    }
    // (write-only: the panel is never read)
    async fn read(&mut self, _: &mut [u8]) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn transfer(&mut self, _: &mut [u8], _: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn transfer_in_place(&mut self, _: &mut [u8]) -> Result<(), Self::Error> {
        Ok(())
    }
    /// (a write has completed when it returns)
    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Flush statistics for the status report: count, pixels, total and longest time in microseconds.
pub static FLUSH_COUNT: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_TOTAL: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_MAX: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_FULL: AtomicU32 = AtomicU32::new(0);

/// Bring-up: SPI transfers to the panel, and the framebuffer bytes among them (the CPU copies
/// them from PSRAM into the driver's DMA buffer).
#[cfg(feature = "bringup")]
pub static LCD_XFERS: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "bringup")]
pub static LCD_FB_BYTES: AtomicU32 = AtomicU32::new(0);

/// SPI transfers of the panel whose completion never arrived (see [`Lcd::send`]).
pub static LCD_LOST: AtomicU32 = AtomicU32::new(0);

impl Lcd {
    /// A new framebuffer, allocated by the core that calls (the APP core, at its start: then it
    /// is in the PSRAM half that the APP CPU's cache serves; `mem`). The picture is kept.
    pub fn renew_frame(&mut self) {
        let mut fb = FrameBuf::new(W, H);
        fb.copy_from(&self.fb);
        self.fb = fb;
    }

    /// Panel init as M5GFX does it for the Core2 (IPS glass: inversion on, BGR order).
    /// The panel must be out of reset (AXP192 GPIO4) and supplied (LDO2).
    pub(super) async fn init(&mut self) {
        let _ = self.drv.init(&mut embassy_time::Delay).await;
        // black before the panel is switched on (no flash of random memory)
        self.flush_rect(0, 0, W, H).await;
        let _ = self.drv.display_on().await;
    }

    /// Send a rectangle of the framebuffer to the panel. The pixels travel through the SPI
    /// driver's internal DMA buffer (`LCD_BOUNCE` bytes at a time).
    async fn flush_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        #[cfg(feature = "bringup")]
        LCD_FB_BYTES.fetch_add(2 * (w * h) as u32, Relaxed);
        let (xu, yu, wu, hu) = (x as u16, y as u16, w as u16, h as u16);
        let _ = if w == W {
            // one slice: the bus sends it a DMA buffer at a time
            self.drv
                .write_pixels(xu, yu, wu, hu, [&self.fb.rows(0, H)[y * W * 2..(y + h) * W * 2]])
                .await
        } else {
            let fb = &self.fb;
            self.drv
                .write_pixels(xu, yu, wu, hu, (y..y + h).map(|row| fb.row(x, row, w)))
                .await
        };
    }
}

#[cfg(feature = "bringup")]
impl Lcd {
    /// Serve a request of the bring-up console. True: the panel shows the colour test and
    /// the UI's flushes are held back.
    async fn bringup(&mut self) -> bool {
        use crate::probe::lcd::{CMD, CMD_LEN, HOLD, REQ};
        match REQ.swap(0, Relaxed) {
            1 => {
                crate::probe::lcd::draw(&mut self.fb);
                self.flush_rect(0, 0, W, H).await;
                HOLD.store(true, Relaxed);
                log::info!("lcd: colour test on the panel (and in the framebuffer: `shot`)");
            }
            2 => {
                HOLD.store(false, Relaxed);
                self.flush_rect(0, 0, W, H).await;
                log::info!("lcd: colour test ended");
            }
            3 => {
                let n = CMD_LEN.load(Relaxed) as usize;
                let mut b = [0u8; 17];
                for (d, s) in b.iter_mut().zip(CMD.iter()) {
                    *d = s.load(Relaxed);
                }
                let _ = self.drv.command(b[0], &b[1..n.max(1)]).await;
                log::info!("lcd: sent command {:02x?}", &b[..n.max(1)]);
            }
            _ => {}
        }
        HOLD.load(Relaxed)
    }
}

impl Display for Lcd {
    type Frame = FrameBuf;

    fn frame(&mut self) -> &mut FrameBuf {
        &mut self.fb
    }

    async fn flush(&mut self, dirty: &[Rect]) {
        #[cfg(feature = "bringup")]
        if self.bringup().await {
            return;
        }
        if dirty.is_empty() {
            return;
        }
        let t0 = Instant::now();
        let mut px = 0;
        for r in dirty {
            let r = r.intersect(&Rect::new(0, 0, W as i32, H as i32));
            if !r.is_empty() {
                px += r.area();
                self.flush_rect(r.x as usize, r.y as usize, r.w as usize, r.h as usize)
                    .await;
            }
        }
        let us = t0.elapsed().as_micros() as u32;
        FLUSH_COUNT.fetch_add(1, Relaxed);
        FLUSH_US_TOTAL.fetch_add(us, Relaxed);
        FLUSH_US_MAX.fetch_max(us, Relaxed);
        if px as usize == W * H {
            FLUSH_US_FULL.store(us, Relaxed);
        }
    }
}

// =============================================================================================
// Crash screen

/// Best effort from the panic handler: paint the message with a blocking SPI driver built on
/// stolen peripherals (whatever state the async one was in). Never returns an error; never
/// allocates.
pub fn crash_screen(title: &str, text: &str) {
    use embedded_graphics_core::{draw_target::DrawTarget, pixelcolor::Rgb565, prelude::*};
    // a small strip framebuffer on the stack (big-endian RGB565, as the panel takes it), drawn
    // and sent band by band
    const BAND: usize = 8;
    struct Strip {
        y0: i32,
        px: [u8; W * BAND * 2],
    }
    impl OriginDimensions for Strip {
        fn size(&self) -> Size {
            Size::new(W as u32, H as u32)
        }
    }
    impl DrawTarget for Strip {
        type Color = Rgb565;
        type Error = core::convert::Infallible;
        fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
            &mut self,
            pixels: I,
        ) -> Result<(), Self::Error> {
            for Pixel(p, c) in pixels {
                let y = p.y - self.y0;
                if p.x >= 0 && (p.x as usize) < W && y >= 0 && (y as usize) < BAND {
                    let i = 2 * (y as usize * W + p.x as usize);
                    let v = embedded_graphics_core::pixelcolor::raw::RawU16::from(c).into_inner();
                    self.px[i..i + 2].copy_from_slice(&v.to_be_bytes());
                }
            }
            Ok(())
        }
    }
    let p = unsafe { Peripherals::steal() };
    let Ok(spi) = Spi::new(
        p.SPI3,
        esp_hal::spi::master::Config::default().with_frequency(Rate::from_mhz(20)),
    ) else {
        return;
    };
    let spi = spi.with_sck(p.GPIO18).with_mosi(p.GPIO23);
    let cs = Output::new(p.GPIO5, Level::High, OutputConfig::default());
    let dc = Output::new(p.GPIO15, Level::High, OutputConfig::default());
    let mut lcd = Ili9342c::new(halbus::BlockingSpiBus(spi), cs, dc);
    let mut strip = Strip {
        y0: 0,
        px: [0; W * BAND * 2],
    };
    for band in 0..H / BAND {
        strip.y0 = (band * BAND) as i32;
        crate::fb::draw_crash_text(&mut strip, title, text);
        // the window, then RAMWR and the band's rows in one chip-select
        let rows = strip.px.chunks_exact(W * 2);
        let _ = halbus::block_on(lcd.write_pixels(0, (band * BAND) as u16, W as u16, BAND as u16, rows));
    }
}
