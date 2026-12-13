//! ILI9342C: the LCD on SPI3 with DMA, and the crash screen.
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    Async,
    gpio::{Level, Output, OutputConfig},
    peripherals::Peripherals,
    spi::master::{Spi, SpiDma},
    time::Rate,
};
use station::platform::{Display, Rect};

use crate::fb::FrameBuf;

use super::{W, H, LCD_BOUNCE};

pub struct Lcd {
    pub(super) spi: SpiDma<'static, Async>,
    pub(super) cs: Output<'static>,
    pub(super) dc: Output<'static>,
    pub(super) fb: FrameBuf,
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

    /// Send bytes to the panel, one DMA buffer at a time, each with a deadline.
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
    async fn send(&mut self, data: &[u8]) {
        for chunk in data.chunks(LCD_BOUNCE) {
            #[cfg(feature = "bringup")]
            LCD_XFERS.fetch_add(1, Relaxed);
            let sent =
                embassy_time::with_timeout(Duration::from_millis(100), self.spi.write_async(chunk))
                    .await;
            if sent.is_err() {
                LCD_LOST.fetch_add(1, Relaxed);
            }
        }
    }

    async fn cmd(&mut self, cmd: u8, data: &[u8]) {
        self.cs.set_low();
        self.dc.set_low();
        self.send(&[cmd]).await;
        self.dc.set_high();
        if !data.is_empty() {
            self.send(data).await;
        }
        self.cs.set_high();
    }

    /// Panel init as M5GFX does it for the Core2 (IPS glass: inversion on, BGR order).
    /// The panel must be out of reset (AXP192 GPIO4) and supplied (LDO2).
    pub(super) async fn init(&mut self) {
        self.cmd(0xC8, &[0xFF, 0x93, 0x42]).await;
        self.cmd(0xC0, &[0x12, 0x12]).await;
        self.cmd(0xC1, &[0x03]).await;
        self.cmd(0xC5, &[0xF2]).await;
        self.cmd(0xB0, &[0xE0]).await;
        self.cmd(0xF6, &[0x01, 0x00, 0x00]).await;
        self.cmd(
            0xE0,
            &[
                0x00, 0x0C, 0x11, 0x04, 0x11, 0x08, 0x37, 0x89, 0x4C, 0x06, 0x0C, 0x0A, 0x2E, 0x34,
                0x0F,
            ],
        )
        .await;
        self.cmd(
            0xE1,
            &[
                0x00, 0x0B, 0x11, 0x05, 0x13, 0x09, 0x33, 0x67, 0x48, 0x07, 0x0E, 0x0B, 0x2E, 0x33,
                0x0F,
            ],
        )
        .await;
        self.cmd(0xB6, &[0x08, 0x82, 0x1D, 0x04]).await;
        self.cmd(0x3A, &[0x55]).await; // 16 bit per pixel
        self.cmd(0x36, &[0x08]).await; // landscape, BGR
        self.cmd(0x21, &[]).await; // inversion on
        self.cmd(0x11, &[]).await; // sleep out
        Timer::after(Duration::from_millis(120)).await;
        // black before the panel is switched on (no flash of random memory)
        self.flush_rect(0, 0, W, H).await;
        self.cmd(0x29, &[]).await; // display on
    }

    /// Send a rectangle of the framebuffer to the panel. The pixels travel through the SPI
    /// driver's internal DMA buffer (`LCD_BOUNCE` bytes at a time).
    async fn flush_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let (x1, y1) = (x + w - 1, y + h - 1);
        self.cmd(0x2A, &[(x >> 8) as u8, x as u8, (x1 >> 8) as u8, x1 as u8])
            .await;
        self.cmd(0x2B, &[(y >> 8) as u8, y as u8, (y1 >> 8) as u8, y1 as u8])
            .await;
        self.cs.set_low();
        self.dc.set_low();
        self.send(&[0x2C]).await;
        self.dc.set_high();
        if w == W {
            // (the framebuffer is borrowed for the transfer: `send` wants all of `self`)
            let (lo, hi) = (y * W * 2, (y + h) * W * 2);
            let mut at = lo;
            while at < hi {
                let n = (hi - at).min(LCD_BOUNCE);
                #[cfg(feature = "bringup")]
                {
                    LCD_XFERS.fetch_add(1, Relaxed);
                    LCD_FB_BYTES.fetch_add(n as u32, Relaxed);
                }
                let sent = embassy_time::with_timeout(
                    Duration::from_millis(100),
                    self.spi.write_async(&self.fb.rows(0, H)[at..at + n]),
                )
                .await;
                if sent.is_err() {
                    LCD_LOST.fetch_add(1, Relaxed);
                }
                at += n;
            }
        } else {
            for row in y..y + h {
                #[cfg(feature = "bringup")]
                {
                    LCD_XFERS.fetch_add(1, Relaxed);
                    LCD_FB_BYTES.fetch_add(2 * w as u32, Relaxed);
                }
                let sent = embassy_time::with_timeout(
                    Duration::from_millis(100),
                    self.spi.write_async(self.fb.row(x, row, w)),
                )
                .await;
                if sent.is_err() {
                    LCD_LOST.fetch_add(1, Relaxed);
                }
            }
        }
        self.cs.set_high();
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
                self.cmd(b[0], &b[1..n.max(1)]).await;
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
    // a small strip framebuffer on the stack, drawn and sent band by band
    const BAND: usize = 8;
    struct Strip {
        y0: i32,
        px: [u16; W * BAND],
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
                    self.px[y as usize * W + p.x as usize] =
                        embedded_graphics_core::pixelcolor::raw::RawU16::from(c).into_inner();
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
    let mut spi = spi.with_sck(p.GPIO18).with_mosi(p.GPIO23);
    let mut cs = Output::new(p.GPIO5, Level::High, OutputConfig::default());
    let mut dc = Output::new(p.GPIO15, Level::High, OutputConfig::default());
    let mut strip = Strip {
        y0: 0,
        px: [0; W * BAND],
    };
    let mut bytes = [0u8; W * 2];
    for band in 0..H / BAND {
        strip.y0 = (band * BAND) as i32;
        crate::fb::draw_crash_text(&mut strip, title, text);
        let (y0, y1) = (band * BAND, band * BAND + BAND - 1);
        let window = [
            (0x2A, [0, 0, ((W - 1) >> 8) as u8, (W - 1) as u8]),
            (0x2B, [(y0 >> 8) as u8, y0 as u8, (y1 >> 8) as u8, y1 as u8]),
        ];
        for (c, data) in window {
            cs.set_low();
            dc.set_low();
            let _ = spi.write(&[c]);
            dc.set_high();
            let _ = spi.write(&data);
            cs.set_high();
        }
        // RAMWR, then the band's rows in one chip-select
        cs.set_low();
        dc.set_low();
        let _ = spi.write(&[0x2C]);
        dc.set_high();
        for row in strip.px.chunks_exact(W) {
            for (b, px) in bytes.chunks_exact_mut(2).zip(row) {
                b.copy_from_slice(&px.to_be_bytes());
            }
            let _ = spi.write(&bytes);
        }
        cs.set_high();
    }
}
