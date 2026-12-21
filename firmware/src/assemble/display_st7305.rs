//! A reflective monochrome LCD (ST7305) on SPI as the station's `Display`, and the crash
//! screen.
//!
//! The RGB565 framebuffer is the picture; a flush turns the dirty area's bounding box into
//! the 1-bit picture (light = white) and writes that area in the controller's units. The glass
//! keeps its picture without refreshes; the set-up runs once and the display is switched on
//! with the first picture.
use core::sync::atomic::Ordering::Relaxed;

use embassy_time::{Delay, Duration, Instant, Timer};
use esp_hal::{
    Async, Blocking,
    gpio::{Level, Output, OutputConfig},
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
};
use station::platform::{Display, Rect};

use super::{FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL, H, W, desc};
use crate::fb::FrameBuf;

pub type Panel = Rlcd;

/// (the Core2's count of SPI transfers whose completion was lost; none here)
pub static LCD_LOST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// (the panel transfer counters; this panel has none)
#[cfg(feature = "bringup")]
pub static LCD_XFERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(feature = "bringup")]
pub static LCD_FB_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Bytes of the 1-bit picture.
const BITS: usize = W.div_ceil(8) * H;

/// The crash picture's buffer, set aside at start-up (the panic handler does not allocate).
static CRASH_BITS: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

type Driver = st7305::St7305<Spi<'static, Async>, Output<'static>, Output<'static>>;

pub struct Rlcd {
    lcd: Driver,
    fb: FrameBuf,
    /// The 1-bit picture, rows of `W / 8` bytes, 1 = white.
    bits: alloc::boxed::Box<[u8; BITS]>,
    /// The display is on (after the first picture).
    on: bool,
}

/// The vendor's reset pulse: 50 ms high, 20 ms low, 50 ms high.
async fn reset(rst: &mut Output<'static>) {
    rst.set_high();
    Timer::after(Duration::from_millis(50)).await;
    rst.set_low();
    Timer::after(Duration::from_millis(20)).await;
    rst.set_high();
    Timer::after(Duration::from_millis(50)).await;
}

/// The controller reset and set up, the display still off.
pub(super) async fn init(
    spi: desc::ScreenPeriph,
    sck: impl esp_hal::gpio::OutputPin + 'static,
    mosi: impl esp_hal::gpio::OutputPin + 'static,
    cs: impl esp_hal::gpio::OutputPin + 'static,
    dc: impl esp_hal::gpio::OutputPin + 'static,
    rst: impl esp_hal::gpio::OutputPin + 'static,
) -> Rlcd {
    let spi = Spi::new(
        spi,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(desc::SCREEN_HZ))
            .with_mode(esp_hal::spi::Mode::_0),
    )
    .unwrap()
    .with_sck(sck)
    .with_mosi(mosi)
    .into_async();
    let out = OutputConfig::default();
    let mut rst = Output::new(rst, Level::High, out);
    reset(&mut rst).await;
    // (the reset line stays high for good)
    core::mem::forget(rst);
    let mut lcd = st7305::St7305::new(
        spi,
        Output::new(cs, Level::High, out),
        Output::new(dc, Level::High, out),
        &desc::RLCD,
    );
    if let Err(e) = lcd.init(&desc::RLCD_SETUP, &mut Delay).await {
        log::warn!("rlcd: set-up: {e:?}");
    }
    CRASH_BITS.store(alloc::vec![0u8; BITS].leak().as_mut_ptr(), Relaxed);
    Rlcd {
        lcd,
        fb: FrameBuf::new(W, H),
        bits: alloc::boxed::Box::new([0xFF; BITS]),
        on: false,
    }
}

/// An RGB565 pixel is white: light, by its luminance.
fn white(p: u16) -> bool {
    let (r, g, b) = (
        (p >> 11) as u32 * 8,
        ((p >> 5) & 0x3F) as u32 * 4,
        (p & 0x1F) as u32 * 8,
    );
    (77 * r + 150 * g + 29 * b) >> 8 >= 128
}

impl Rlcd {
    /// (The ESP32's framebuffer moves to the APP core's PSRAM half; the S3 has one mapping.)
    pub fn renew_frame(&mut self) {}
}

impl Display for Rlcd {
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
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                let (i, m) = (y * stride + x / 8, 0x80u8 >> (x % 8));
                if white(self.fb.pixel(x, y)) {
                    self.bits[i] |= m;
                } else {
                    self.bits[i] &= !m;
                }
            }
        }
        let r = self
            .lcd
            .flush(
                &self.bits[..],
                x0 as u16,
                y0 as u16,
                (x1 - x0) as u16,
                (y1 - y0) as u16,
            )
            .await;
        if let Err(e) = r {
            log::warn!("rlcd: {e:?}");
            return;
        }
        if !self.on {
            self.on = self.lcd.display_on().await.is_ok();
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

/// The crash picture, one bit per pixel, 1 = white.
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
            if white(RawU16::from(c).into_inner()) {
                self.0[i] |= m;
            } else {
                self.0[i] &= !m;
            }
        }
        Ok(())
    }
}

/// Best effort from the panic handler: the message, through a blocking SPI driver on stolen
/// peripherals (whatever state the async one was in), into the buffer set aside at start-up.
pub fn crash_screen(title: &str, text: &str) {
    let ptr = CRASH_BITS.swap(core::ptr::null_mut(), Relaxed);
    if ptr.is_null() {
        return;
    }
    // SAFETY: the buffer was leaked at start-up for this and is handed out once.
    let buf = unsafe { core::slice::from_raw_parts_mut(ptr, BITS) };
    buf.fill(0xFF);
    let p = unsafe { esp_hal::peripherals::Peripherals::steal() };
    let Ok(spi) = Spi::<Blocking>::new(
        desc::periph!(p, screen),
        SpiConfig::default().with_frequency(Rate::from_hz(desc::SCREEN_HZ)),
    ) else {
        return;
    };
    let spi = spi
        .with_sck(desc::pin!(p, screen_sclk))
        .with_mosi(desc::pin!(p, screen_mosi));
    let out = OutputConfig::default();
    let mut lcd = st7305::St7305::new(
        halbus::BlockingSpiBus(spi),
        Output::new(desc::pin!(p, screen_cs), Level::High, out),
        Output::new(desc::pin!(p, screen_dc), Level::High, out),
        &desc::RLCD,
    );
    let mut bits = Bits(buf);
    crate::fb::draw_crash_text(&mut bits, title, text);
    let _ = halbus::block_on(async {
        lcd.init(&desc::RLCD_SETUP, &mut halbus::BlockingDelay(esp_hal::delay::Delay::new()))
            .await?;
        lcd.flush(bits.0, 0, 0, W as u16, H as u16).await?;
        lcd.display_on().await
    });
}
