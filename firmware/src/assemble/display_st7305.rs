//! A reflective monochrome LCD (ST7305) on SPI as the station's `Display`, and the crash
//! screen.
//!
//! The RGB565 framebuffer is the picture; a flush turns the dirty area's bounding box into
//! the 1-bit picture (light = white) and writes that area in the controller's units. The glass
//! keeps its picture without refreshes; the set-up runs once and the display is switched on
//! with the first picture.
use core::sync::atomic::Ordering::Relaxed;

use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    Blocking,
    gpio::{AnyPin, Level, Output, OutputConfig},
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
};
use station::platform::{Display, Rect};

use super::{
    FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL,
    desc::{self, board},
    h,
    panel_bus::{PanelBus, PanelDelay},
    table::{self, Screen},
    w,
};
use crate::fb::FrameBuf;

#[cfg(not(shared))]
pub type Panel = Rlcd;

/// (the Core2's count of SPI transfers whose completion was lost; none here)
#[cfg(not(shared))]
pub static LCD_LOST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// (the panel transfer counters; this panel has none)
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_XFERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_FB_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// The board's LCD.
#[inline(always)]
fn rlcd() -> &'static table::Rlcd {
    match &board().screen {
        Screen::Rlcd(r) => r,
        #[cfg(shared)]
        #[allow(unreachable_patterns)] // (an image of these only)
        _ => panic!("no reflective LCD"),
    }
}

/// The crash picture's buffer, set aside at start-up (the panic handler does not allocate).
static CRASH_BITS: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

type Driver = st7305::St7305<PanelBus, Output<'static>, Output<'static>>;

pub struct Rlcd {
    lcd: Driver,
    fb: FrameBuf,
    /// The 1-bit picture, rows of `w() / 8` bytes, 1 = white.
    bits: alloc::boxed::Box<[u8]>,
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
    spi: impl esp_hal::spi::master::Instance + 'static,
    sck: impl esp_hal::gpio::OutputPin + 'static,
    mosi: impl esp_hal::gpio::OutputPin + 'static,
    cs: impl esp_hal::gpio::OutputPin + 'static,
    dc: impl esp_hal::gpio::OutputPin + 'static,
    rst: impl esp_hal::gpio::OutputPin + 'static,
) -> Rlcd {
    let spi = Spi::new(
        spi,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(rlcd().hz))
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
    let mut lcd = Driver::new(
        PanelBus::Run(spi),
        Output::new(cs, Level::High, out),
        Output::new(dc, Level::High, out),
        &rlcd().panel,
    );
    if let Err(e) = lcd.init(rlcd().setup, &mut PanelDelay::Run).await {
        log::warn!("rlcd: set-up: {e:?}");
    }
    let len = rlcd().panel.framebuffer_len();
    CRASH_BITS.store(alloc::vec![0u8; len].leak().as_mut_ptr(), Relaxed);
    Rlcd {
        lcd,
        fb: FrameBuf::new(w(), h()),
        bits: alloc::vec![0xFF; len].into_boxed_slice(),
        on: false,
    }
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
        let stride = rlcd().panel.stride();
        let (x0, x1) = (b.x.max(0) as usize, (b.right() as usize).min(w()));
        let (y0, y1) = (b.y.max(0) as usize, (b.bottom() as usize).min(h()));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for y in y0..y1 {
            st7305::pack_row(
                &self.fb.pixels()[y * w() + x0..][..x1 - x0],
                &mut self.bits[y * stride..][..stride],
                x0,
            );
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
        if x1 - x0 == w() && y1 - y0 == h() {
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
        use embedded_graphics_core::pixelcolor::raw::{RawData, RawU16};
        let stride = rlcd().panel.stride();
        for embedded_graphics_core::Pixel(p, c) in pixels {
            if p.x < 0 || p.y < 0 || p.x as usize >= w() || p.y as usize >= h() {
                continue;
            }
            let (i, m) = (
                p.y as usize * stride + p.x as usize / 8,
                0x80u8 >> (p.x % 8),
            );
            if st7305::white(RawU16::from(c).into_inner()) {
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
    let buf = unsafe { core::slice::from_raw_parts_mut(ptr, rlcd().panel.framebuffer_len()) };
    buf.fill(0xFF);
    #[cfg(not(shared))]
    let (spi, pins) = {
        let p = unsafe { esp_hal::peripherals::Peripherals::steal() };
        let pins: [AnyPin<'static>; 4] = [
            desc::pin!(p, screen_sclk).into(),
            desc::pin!(p, screen_mosi).into(),
            desc::pin!(p, screen_cs).into(),
            desc::pin!(p, screen_dc).into(),
        ];
        (desc::periph!(p, screen), pins)
    };
    #[cfg(shared)]
    let (spi, pins) = {
        let Some((port, [sck, mosi, cs, dc, _])) = wires() else {
            return;
        };
        (desc::spi(port), [sck, mosi, cs, dc])
    };
    let [sck, mosi, cs, dc] = pins;
    let config = SpiConfig::default().with_frequency(Rate::from_hz(rlcd().hz));
    let Ok(spi) = Spi::<Blocking>::new(spi, config) else {
        return;
    };
    let spi = spi.with_sck(sck).with_mosi(mosi);
    let out = OutputConfig::default();
    let mut lcd = Driver::new(
        PanelBus::Crash(spi),
        Output::new(cs, Level::High, out),
        Output::new(dc, Level::High, out),
        &rlcd().panel,
    );
    let mut bits = Bits(buf);
    crate::fb::draw_crash_text(&mut bits, title, text);
    let _ = halbus::block_on(async {
        lcd.init(rlcd().setup, &mut PanelDelay::Crash)
            .await?;
        lcd.flush(bits.0, 0, 0, w() as u16, h() as u16).await?;
        lcd.display_on().await
    });
}

/// Where the board has the panel: the SPI port; SCLK, MOSI, CS, D/C, reset.
#[cfg(shared)]
pub(super) fn wires() -> Option<(u8, [AnyPin<'static>; 5])> {
    match *desc::screen_wires() {
        table::ScreenWires::Rlcd { port, pins } => Some((port, pins.map(desc::pin))),
        #[allow(unreachable_patterns)] // (an image of these only)
        _ => None,
    }
}
