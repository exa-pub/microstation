//! A monochrome OLED (SSD1306, SH1106) on the board's I2C bus, or on one of its own, as the
//! station's `Display`, and the crash screen.
//!
//! The RGB565 framebuffer is the picture; a flush turns the dirty area's bounding box into
//! the controller's 1-bit pages (light = lit) and writes the pages it touches. The set-up runs
//! once; the display is switched on with the first picture.
use core::sync::atomic::Ordering::Relaxed;

use embassy_time::Instant;
use station::platform::{Display, Rect};

use super::{FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL, H, I2cDev, W, desc};
use crate::fb::FrameBuf;

pub type Panel = Oled;

/// (the Core2's count of SPI transfers whose completion was lost; none here)
pub static LCD_LOST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// (the panel transfer counters; an I2C OLED has none)
#[cfg(feature = "bringup")]
pub static LCD_XFERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(feature = "bringup")]
pub static LCD_FB_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Bytes of the 1-bit picture.
const BITS: usize = W.div_ceil(8) * H;

pub struct Oled {
    oled: ssd1306::Oled<I2cDev>,
    fb: FrameBuf,
    /// The 1-bit picture, rows of `W / 8` bytes.
    bits: alloc::boxed::Box<[u8; BITS]>,
    /// The display is on (after the first picture).
    on: bool,
}

/// The controller set up, its RAM cleared, the display still off.
pub(super) async fn init(bus: I2cDev) -> Oled {
    let mut oled = ssd1306::Oled::new(bus, desc::OLED_ADDR, &desc::OLED);
    if let Err(e) = oled.init(&desc::OLED_SETUP).await {
        log::warn!("oled: set-up: {e:?}");
    }
    if let Err(e) = oled.clear().await {
        log::warn!("oled: clear: {e:?}");
    }
    Oled {
        oled,
        fb: FrameBuf::new(W, H),
        bits: alloc::boxed::Box::new([0; BITS]),
        on: false,
    }
}

/// An RGB565 pixel is lit: light, by its luminance.
fn lit(p: u16) -> bool {
    let (r, g, b) = (
        (p >> 11) as u32 * 8,
        ((p >> 5) & 0x3F) as u32 * 4,
        (p & 0x1F) as u32 * 8,
    );
    (77 * r + 150 * g + 29 * b) >> 8 >= 128
}

impl Oled {
    /// (The ESP32's framebuffer moves to the APP core's PSRAM half; the S3 has one mapping.)
    pub fn renew_frame(&mut self) {}
}

impl Display for Oled {
    type Frame = FrameBuf;

    fn frame(&mut self) -> &mut FrameBuf {
        &mut self.fb
    }

    async fn flush(&mut self, dirty: &[Rect]) {
        let Some(b) = dirty.iter().copied().reduce(|a, r| a.union(&r)) else {
            return;
        };
        let t0 = Instant::now();
        let stride = W.div_ceil(8);
        let (x0, x1) = (b.x.max(0) as usize, (b.right() as usize).min(W));
        let (y0, y1) = (b.y.max(0) as usize, (b.bottom() as usize).min(H));
        for y in y0..y1 {
            for x in x0..x1 {
                let (i, m) = (y * stride + x / 8, 0x80u8 >> (x % 8));
                if lit(self.fb.pixel(x, y)) {
                    self.bits[i] |= m;
                } else {
                    self.bits[i] &= !m;
                }
            }
        }
        let r = self
            .oled
            .flush(
                &self.bits[..],
                x0 as u16,
                y0 as u16,
                (x1 - x0) as u16,
                (y1 - y0) as u16,
            )
            .await;
        if let Err(e) = r {
            log::warn!("oled: {e:?}");
            return;
        }
        if !self.on {
            self.on = self.oled.display_on().await.is_ok();
        }
        let us = t0.elapsed().as_micros() as u32;
        FLUSH_COUNT.fetch_add(1, Relaxed);
        FLUSH_US_TOTAL.fetch_add(us, Relaxed);
        FLUSH_US_MAX.fetch_max(us, Relaxed);
        if x1 - x0 == W && y1 - y0 == H {
            FLUSH_US_FULL.store(us, Relaxed);
        }
    }
}

// =============================================================================================
// Crash screen

/// The crash picture, one bit per pixel (on the panic handler's stack).
struct Bits([u8; BITS]);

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
        use embedded_graphics_core::pixelcolor::raw::{RawData, RawU16};
        let stride = W.div_ceil(8);
        for embedded_graphics_core::Pixel(p, c) in pixels {
            if p.x < 0 || p.y < 0 || p.x as usize >= W || p.y as usize >= H {
                continue;
            }
            let (i, m) = (
                p.y as usize * stride + p.x as usize / 8,
                0x80u8 >> (p.x % 8),
            );
            if lit(RawU16::from(c).into_inner()) {
                self.0[i] |= m;
            } else {
                self.0[i] &= !m;
            }
        }
        Ok(())
    }
}

/// Best effort from the panic handler: the message, through a blocking I2C driver on stolen
/// peripherals (whatever state the async one was in). Never allocates.
pub fn crash_screen(title: &str, text: &str) {
    use esp_hal::i2c::master::{Config, I2c};
    let p = unsafe { esp_hal::peripherals::Peripherals::steal() };
    let Ok(i2c) = I2c::new(desc::periph!(p, screen), Config::default()) else {
        return;
    };
    let i2c = i2c
        .with_sda(desc::pin!(p, screen_sda))
        .with_scl(desc::pin!(p, screen_scl));
    let mut oled = ssd1306::Oled::new(halbus::BlockingI2c(i2c), desc::OLED_ADDR, &desc::OLED);
    let mut bits = Bits([0; BITS]);
    crate::fb::draw_crash_text(&mut bits, title, text);
    let _ = halbus::block_on(async {
        oled.init(&desc::OLED_SETUP).await?;
        oled.flush(&bits.0, 0, 0, W as u16, H as u16).await?;
        oled.display_on().await
    });
}
