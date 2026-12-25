//! A monochrome OLED (SSD1306, SH1106) on the board's I2C bus, or on one of its own, as the
//! station's `Display`, and the crash screen.
//!
//! The RGB565 framebuffer is the picture; a flush turns the dirty area's bounding box into
//! the controller's 1-bit pages (light = lit) and writes the pages it touches. The set-up runs
//! once; the display is switched on with the first picture.
use core::sync::atomic::Ordering::Relaxed;

use embassy_time::Instant;
use station::platform::{Display, Rect};

#[allow(unused_imports)]
use super::{
    FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL, I2cDev,
    desc::{self, board},
    h, table,
    table::Screen,
    w,
};
use crate::fb::FrameBuf;

#[cfg(not(shared))]
pub type Panel = Oled;

/// The board's OLED: its address and glass.
fn oled() -> &'static table::Oled {
    match &board().screen {
        Screen::Oled(o) => o,
        #[cfg(shared)]
        #[allow(unreachable_patterns)] // (an image of OLEDs only)
        _ => panic!("no OLED"),
    }
}

/// The controller's set-up for the glass.
async fn set_up<I: embedded_hal_async::i2c::I2c>(
    o: &mut ssd1306::Oled<I>,
) -> Result<(), ssd1306::Error<I::Error>> {
    use ssd1306::{Chip, sequence, sequence_len};
    let panel = &oled().panel;
    match panel.chip {
        Chip::Ssd1306 => o.init(&sequence::<{ sequence_len(Chip::Ssd1306) }>(panel)).await,
        Chip::Sh1106 => o.init(&sequence::<{ sequence_len(Chip::Sh1106) }>(panel)).await,
    }
}

/// (the Core2's count of SPI transfers whose completion was lost; none here)
#[cfg(not(shared))]
pub static LCD_LOST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// (the panel transfer counters; an I2C OLED has none)
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_XFERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_FB_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Bytes of the 1-bit picture (a shared image: of the largest).
#[cfg(not(shared))]
const BITS: usize = super::W.div_ceil(8) * super::H;
#[cfg(shared)]
const BITS: usize = desc::OLED_BITS;

pub struct Oled {
    oled: ssd1306::Oled<I2cDev>,
    fb: FrameBuf,
    /// The 1-bit picture, rows of `w() / 8` bytes.
    bits: alloc::boxed::Box<[u8]>,
    /// The display is on (after the first picture).
    on: bool,
}

/// The controller set up, its RAM cleared, the display still off.
pub(super) async fn init(bus: I2cDev) -> Oled {
    let mut oled = ssd1306::Oled::new(bus, oled().addr, &oled().panel);
    if let Err(e) = set_up(&mut oled).await {
        log::warn!("oled: set-up: {e:?}");
    }
    if let Err(e) = oled.clear().await {
        log::warn!("oled: clear: {e:?}");
    }
    Oled {
        oled,
        fb: FrameBuf::new(w(), h()),
        bits: alloc::vec![0; w().div_ceil(8) * h()].into_boxed_slice(),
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
        let stride = w().div_ceil(8);
        let (x0, x1) = (b.x.max(0) as usize, (b.right() as usize).min(w()));
        let (y0, y1) = (b.y.max(0) as usize, (b.bottom() as usize).min(h()));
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
        if x1 - x0 == w() && y1 - y0 == h() {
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
        embedded_graphics_core::geometry::Size::new(w() as u32, h() as u32)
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
        let stride = w().div_ceil(8);
        for embedded_graphics_core::Pixel(p, c) in pixels {
            if p.x < 0 || p.y < 0 || p.x as usize >= w() || p.y as usize >= h() {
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
    #[cfg(not(shared))]
    let i2c = {
        let p = unsafe { esp_hal::peripherals::Peripherals::steal() };
        let Ok(i2c) = I2c::new(desc::periph!(p, screen), Config::default()) else {
            return;
        };
        i2c.with_sda(desc::pin!(p, screen_sda))
            .with_scl(desc::pin!(p, screen_scl))
    };
    #[cfg(shared)]
    let i2c = {
        #[allow(irrefutable_let_patterns)] // (an image of OLEDs only)
        let table::ScreenWires::I2c { bus, .. } = *desc::screen_wires() else {
            return;
        };
        let Ok(i2c) = I2c::new(desc::i2c(bus.port), Config::default()) else {
            return;
        };
        i2c.with_sda(desc::pin(bus.sda)).with_scl(desc::pin(bus.scl))
    };
    let mut panel = ssd1306::Oled::new(halbus::BlockingI2c(i2c), oled().addr, &oled().panel);
    let mut bits = Bits([0; BITS]);
    crate::fb::draw_crash_text(&mut bits, title, text);
    let bits = &bits.0[..w().div_ceil(8) * h()];
    let _ = halbus::block_on(async {
        set_up(&mut panel).await?;
        panel.flush(bits, 0, 0, w() as u16, h() as u16).await?;
        panel.display_on().await
    });
}
