//! A MIPI-DCS panel on SPI with DMA (`dcs-spi`), or on an 8-bit i80 bus through LCD_CAM
//! (`dcs-i80`; chip select and D/C on GPIOs as on SPI), the controller's table and the glass
//! from the descriptor (`table::Dcs`); and the crash screen. A shared image has both buses, and
//! `Bus` picks one a transfer.
#[cfg(not(shared))]
use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering::Relaxed;

use dcs_spi::DcsSpi;
use embassy_time::{Duration, Instant};
#[cfg(board_display = "dcs-spi")]
use esp_hal::spi::master::{Spi, SpiDma};
use esp_hal::{
    Async,
    gpio::{Level, Output, OutputConfig},
    time::Rate,
};
#[cfg(not(shared))]
use esp_hal::peripherals::Peripherals;
#[cfg(board_display = "dcs-i80")]
use esp_hal::{
    dma::DmaTxBuf,
    gpio::AnyPin,
    lcd_cam::{
        LcdCam,
        lcd::i8080::{self, I8080},
    },
};
use station::platform::{Display, Rect};

use crate::fb::FrameBuf;

#[allow(unused_imports)]
use super::{
    FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL,
    desc::{self, board},
    h,
    table::{Dcs, Screen},
    w,
};

#[cfg(not(shared))]
pub type Panel = Lcd;

/// The panel; the power-up sequence resets the controller (without a reset line the set-up
/// starts with a software reset).
#[inline(always)]
const fn dcs_of(d: &'static super::table::Desc) -> &'static Dcs {
    match &d.screen {
        Screen::Dcs(d) => d,
        #[cfg(shared)]
        #[allow(unreachable_patterns)] // (an image of such panels only)
        _ => panic!("no DCS panel"),
    }
}
#[inline(always)]
fn dcs() -> &'static Dcs {
    dcs_of(board())
}

/// The length of a panel's set-up, and the set-up: a software reset where it has no reset line,
/// the controller's table, the glass.
const fn setup_len(d: &Dcs) -> usize {
    dcs_spi::sequence_len(d.table) + d.soft_reset as usize
}
const fn write_setup(d: &'static Dcs, out: &mut [dcs_spi::Cmd]) {
    let (reset, rest) = out.split_at_mut(d.soft_reset as usize);
    if let [first] = reset {
        *first = dcs_spi::Cmd::wait(dcs_spi::cmd::SWRESET, &[], dcs_spi::SWRESET_MS as u8);
    }
    dcs_spi::write_sequence(d.table, &d.panel, rest);
}

/// Built at compile time where the board is known then.
#[cfg(not(shared))]
const SETUP: [dcs_spi::Cmd; setup_len(dcs_of(&desc::BOARD))] = {
    let mut out = [dcs_spi::Cmd::new(0, &[]); setup_len(dcs_of(&desc::BOARD))];
    write_setup(dcs_of(&desc::BOARD), &mut out);
    out
};

/// The panel's chip select: a GPIO, or none where the board ties it active or a line holds it
/// (the panel alone on its bus: `board_screen_cs = "none"`).
#[cfg(not(any(board_screen_cs = "none", shared)))]
pub type Cs = Output<'static>;
#[cfg(all(board_screen_cs = "none", not(shared)))]
pub type Cs = NoCs;
/// (a shared image: either)
#[cfg(shared)]
pub type Cs = MaybeCs;

/// The chip select of `pin`, inactive.
#[cfg(not(any(board_screen_cs = "none", shared)))]
pub(super) fn cs(pin: impl esp_hal::gpio::OutputPin + 'static) -> Cs {
    Output::new(pin, Level::High, OutputConfig::default())
}

/// No chip select pin: the panel is selected whenever the bus carries anything.
#[cfg(all(board_screen_cs = "none", not(shared)))]
pub struct NoCs;
#[cfg(all(board_screen_cs = "none", not(shared)))]
impl embedded_hal::digital::ErrorType for NoCs {
    type Error = core::convert::Infallible;
}
#[cfg(all(board_screen_cs = "none", not(shared)))]
impl embedded_hal::digital::OutputPin for NoCs {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// The chip select where the board has one.
#[cfg(shared)]
pub struct MaybeCs(Option<Output<'static>>);
#[cfg(shared)]
pub(super) fn cs(pin: u8) -> Cs {
    MaybeCs(desc::opt_pin(pin).map(|p| Output::new(p, Level::High, OutputConfig::default())))
}
#[cfg(shared)]
impl embedded_hal::digital::ErrorType for MaybeCs {
    type Error = core::convert::Infallible;
}
#[cfg(shared)]
impl embedded_hal::digital::OutputPin for MaybeCs {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        if let Some(cs) = &mut self.0 {
            cs.set_low();
        }
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        if let Some(cs) = &mut self.0 {
            cs.set_high();
        }
        Ok(())
    }
}

/// SPI DMA bounce buffer (internal RAM; DMA cannot read PSRAM on the ESP32): two descriptors
const LCD_BOUNCE: usize = 2 * 4092;

/// The buffer: a static, or in a shared image from the internal heap (its RGB panel has buffers
/// of its own instead; no board of the ESP32 has another panel).
#[cfg(any(not(shared), board_soc = "esp32"))]
macro_rules! bounce {
    () => {
        esp_hal::dma_tx_buffer!(LCD_BOUNCE).unwrap()
    };
}
#[cfg(all(shared, not(board_soc = "esp32")))]
macro_rules! bounce {
    () => {{
        let (descriptors, buffer) = crate::mem::dma_buffer(LCD_BOUNCE, 4092);
        esp_hal::dma::DmaTxBuf::new(descriptors, buffer).unwrap()
    }};
}

/// The panel on its SPI bus with DMA (the DMA buffers are statics in internal RAM), set up
/// and black. It must be out of reset and supplied (the power-up sequence).
#[cfg(all(board_display = "dcs-spi", not(shared)))]
pub(super) async fn init(
    spi: desc::ScreenPeriph,
    dma: desc::ScreenDma,
    sck: impl esp_hal::gpio::OutputPin + 'static,
    mosi: impl esp_hal::gpio::OutputPin + 'static,
    cs: Cs,
    dc: impl esp_hal::gpio::OutputPin + 'static,
) -> Lcd {
    let bus = spi_bus(spi, dma, sck, mosi);
    let dc = Output::new(dc, Level::High, OutputConfig::default());
    let mut lcd = Lcd::new(bus, cs, dc);
    lcd.init().await;
    lcd
}

/// The panel on the bus the board has it on, set up and black.
#[cfg(shared)]
pub(super) async fn init(dma: desc::ScreenDma) -> Lcd {
    use super::table::ScreenWires;
    let (bus, cs_pin, dc) = match *desc::screen_wires() {
        #[cfg(board_display = "dcs-spi")]
        ScreenWires::Spi { port, sclk, mosi, cs, dc } => (
            Bus::Spi(spi_bus(desc::spi(port), dma, desc::pin(sclk), desc::pin(mosi))),
            cs,
            dc,
        ),
        #[cfg(board_display = "dcs-i80")]
        ScreenWires::I80 { wr, data, cs, dc } => {
            // SAFETY: the screen's, taken here only
            let lcd_cam = unsafe { esp_hal::peripherals::LCD_CAM::steal() };
            let bus = I80Bus::new(lcd_cam, dma, desc::pin(wr), data.map(desc::pin), dcs().hz);
            (Bus::I80(bus), cs, dc)
        }
        #[allow(unreachable_patterns)]
        _ => panic!("no DCS panel"),
    };
    let dc = Output::new(desc::pin(dc), Level::High, OutputConfig::default());
    let mut lcd = Lcd::new(bus, cs(cs_pin), dc);
    lcd.init().await;
    lcd
}

#[cfg(board_display = "dcs-spi")]
#[inline(always)]
fn spi_bus(
    spi: impl esp_hal::spi::master::Instance + 'static,
    dma: desc::ScreenDma,
    sck: impl esp_hal::gpio::OutputPin + 'static,
    mosi: impl esp_hal::gpio::OutputPin + 'static,
) -> LcdSpi {
    let (dma_rx, dma_tx) = (esp_hal::dma_rx_buffer!(4).unwrap(), bounce!());
    let spi = Spi::new(
        spi,
        esp_hal::spi::master::Config::default().with_frequency(Rate::from_hz(dcs().hz)),
    )
    .unwrap()
    .with_sck(sck)
    .with_mosi(mosi)
    .with_dma(dma)
    .with_buffers(dma_rx, dma_tx)
    .into_async();
    LcdSpi(spi)
}

/// The panel's bus.
#[cfg(all(board_display = "dcs-spi", not(shared)))]
type Bus = LcdSpi;
#[cfg(all(board_display = "dcs-i80", not(shared)))]
type Bus = I80Bus;
#[cfg(shared)]
pub(super) enum Bus {
    #[cfg(board_display = "dcs-spi")]
    Spi(LcdSpi),
    #[cfg(board_display = "dcs-i80")]
    I80(I80Bus),
}

#[cfg(shared)]
impl embedded_hal_async::spi::ErrorType for Bus {
    type Error = core::convert::Infallible;
}

#[cfg(shared)]
impl embedded_hal_async::spi::SpiBus for Bus {
    async fn write(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        match self {
            #[cfg(board_display = "dcs-spi")]
            Bus::Spi(b) => b.write(data).await,
            #[cfg(board_display = "dcs-i80")]
            Bus::I80(b) => b.write(data).await,
        }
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

pub struct Lcd {
    pub(super) drv: DcsSpi<Bus, Cs, Output<'static>>,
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
#[cfg(board_display = "dcs-spi")]
pub(super) struct LcdSpi(pub(super) SpiDma<'static, Async>);

/// The panel on its i80 bus (LCD_CAM, eight data lines and WR), set up and black.
#[cfg(all(board_display = "dcs-i80", not(shared)))]
pub(super) async fn init(
    lcd_cam: desc::ScreenPeriph,
    dma: desc::ScreenDma,
    wr: AnyPin<'static>,
    data: [AnyPin<'static>; 8],
    cs: Cs,
    dc: impl esp_hal::gpio::OutputPin + 'static,
) -> Lcd {
    let dc = Output::new(dc, Level::High, OutputConfig::default());
    let bus = I80Bus::new(lcd_cam, dma, wr, data, dcs().hz);
    let mut lcd = Lcd::new(bus, cs, dc);
    lcd.init().await;
    lcd
}

/// The i80 bus as the DCS driver's SPI bus: every write goes out one DMA buffer at a time, each
/// with a deadline (as `LcdSpi`); D/C and chip select stay GPIOs the driver sets.
#[cfg(board_display = "dcs-i80")]
pub(super) struct I80Bus {
    i80: Option<I8080<'static, Async>>,
    buf: Option<DmaTxBuf>,
}

#[cfg(board_display = "dcs-i80")]
impl I80Bus {
    fn new(
        lcd_cam: esp_hal::peripherals::LCD_CAM<'static>,
        dma: desc::ScreenDma,
        wr: AnyPin<'static>,
        data: [AnyPin<'static>; 8],
        hz: u32,
    ) -> Self {
        let buf = bounce!();
        let lcd = LcdCam::new(lcd_cam).into_async().lcd;
        let [d0, d1, d2, d3, d4, d5, d6, d7] = data;
        let i80 = I8080::new(
            lcd,
            dma,
            i8080::Config::default().with_frequency(Rate::from_hz(hz)),
        )
        .unwrap()
        .with_wrx(wr)
        .with_data0(d0)
        .with_data1(d1)
        .with_data2(d2)
        .with_data3(d3)
        .with_data4(d4)
        .with_data5(d5)
        .with_data6(d6)
        .with_data7(d7);
        Self {
            i80: Some(i80),
            buf: Some(buf),
        }
    }
}

#[cfg(board_display = "dcs-i80")]
impl embedded_hal_async::spi::ErrorType for I80Bus {
    type Error = core::convert::Infallible;
}

#[cfg(board_display = "dcs-i80")]
impl embedded_hal_async::spi::SpiBus for I80Bus {
    async fn write(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        for chunk in data.chunks(LCD_BOUNCE) {
            #[cfg(feature = "bringup")]
            LCD_XFERS.fetch_add(1, Relaxed);
            let (Some(i80), Some(mut buf)) = (self.i80.take(), self.buf.take()) else {
                return Ok(());
            };
            buf.as_mut_slice()[..chunk.len()].copy_from_slice(chunk);
            buf.set_length(chunk.len());
            match i80.send(i8080::Command::<u8>::None, 0, buf) {
                Ok(mut t) => {
                    let done =
                        embassy_time::with_timeout(Duration::from_millis(100), t.wait_for_done())
                            .await;
                    let (i80, buf) = if done.is_ok() {
                        let (_, i80, buf) = t.wait();
                        (i80, buf)
                    } else {
                        LCD_LOST.fetch_add(1, Relaxed);
                        t.cancel()
                    };
                    self.i80 = Some(i80);
                    self.buf = Some(buf);
                }
                Err((_, i80, buf)) => {
                    LCD_LOST.fetch_add(1, Relaxed);
                    self.i80 = Some(i80);
                    self.buf = Some(buf);
                }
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
    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[cfg(board_display = "dcs-spi")]
impl embedded_hal_async::spi::ErrorType for LcdSpi {
    type Error = core::convert::Infallible;
}

#[cfg(board_display = "dcs-spi")]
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

/// Bring-up: SPI transfers to the panel, and the framebuffer bytes among them (the CPU copies
/// them from PSRAM into the driver's DMA buffer).
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_XFERS: AtomicU32 = AtomicU32::new(0);
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_FB_BYTES: AtomicU32 = AtomicU32::new(0);

/// SPI transfers of the panel whose completion never arrived (see [`Lcd::send`]).
#[cfg(not(shared))]
pub static LCD_LOST: AtomicU32 = AtomicU32::new(0);
#[cfg(shared)]
use super::display::LCD_LOST;
#[cfg(all(feature = "bringup", shared))]
use super::display::{LCD_FB_BYTES, LCD_XFERS};

impl Lcd {
    /// The panel on `bus`, not yet set up.
    #[inline(always)]
    fn new(bus: Bus, cs: Cs, dc: Output<'static>) -> Lcd {
        Lcd {
            drv: DcsSpi::new(bus, cs, dc, &dcs().panel),
            fb: FrameBuf::new(w(), h()),
        }
    }

    /// A new framebuffer, allocated by the core that calls (the APP core, at its start: then it
    /// is in the PSRAM half that the APP CPU's cache serves; `mem`). The picture is kept.
    pub fn renew_frame(&mut self) {
        let mut fb = FrameBuf::new(w(), h());
        fb.copy_from(&self.fb);
        self.fb = fb;
    }

    /// The controller's set-up for the glass; black, then on.
    async fn init(&mut self) {
        #[cfg(not(shared))]
        let _ = self.drv.init(&SETUP, &mut embassy_time::Delay).await;
        #[cfg(shared)]
        {
            let mut setup = alloc::vec![dcs_spi::Cmd::new(0, &[]); setup_len(dcs())];
            write_setup(dcs(), &mut setup);
            let _ = self.drv.init(&setup, &mut embassy_time::Delay).await;
        }
        // black before the panel is switched on (no flash of random memory)
        self.flush_rect(0, 0, w(), h()).await;
        let _ = self.drv.display_on().await;
    }

    /// Send a rectangle of the framebuffer to the panel. The pixels travel through the SPI
    /// driver's internal DMA buffer (`LCD_BOUNCE` bytes at a time).
    async fn flush_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        #[cfg(feature = "bringup")]
        LCD_FB_BYTES.fetch_add(2 * (w * h) as u32, Relaxed);
        let _ = self
            .drv
            .begin_pixels(x as u16, y as u16, w as u16, h as u16)
            .await;
        if w == super::w() {
            // one slice: the bus sends it a DMA buffer at a time
            let _ = self
                .drv
                .pixels(&self.fb.rows(0, super::h())[y * w * 2..(y + h) * w * 2])
                .await;
        } else {
            for row in y..y + h {
                let _ = self.drv.pixels(self.fb.row(x, row, w)).await;
            }
        }
        let _ = self.drv.end_pixels().await;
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
                self.flush_rect(0, 0, w(), h()).await;
                HOLD.store(true, Relaxed);
                log::info!("lcd: colour test on the panel (and in the framebuffer: `shot`)");
            }
            2 => {
                HOLD.store(false, Relaxed);
                self.flush_rect(0, 0, w(), h()).await;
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
            let r = r.intersect(&Rect::new(0, 0, w() as i32, h() as i32));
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
        if px as usize == w() * h() {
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
    #[cfg(any(board_screen_cs = "none", shared))]
    use embedded_hal::digital::OutputPin as _;
    // a small strip framebuffer on the stack (big-endian RGB565, as the panel takes it), drawn
    // and sent band by band
    // (a shared image's strip is as wide as its widest screen)
    #[cfg(not(shared))]
    use super::W as W_MAX;
    #[cfg(shared)]
    use desc::W_MAX;
    const BAND: usize = if cfg!(shared) { 4 } else { 8 };
    struct Strip {
        y0: i32,
        px: [u8; W_MAX * BAND * 2],
    }
    impl OriginDimensions for Strip {
        fn size(&self) -> Size {
            Size::new(w() as u32, h() as u32)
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
                if p.x >= 0 && (p.x as usize) < w() && y >= 0 && (y as usize) < BAND {
                    let i = 2 * (y as usize * w() + p.x as usize);
                    let v = embedded_graphics_core::pixelcolor::raw::RawU16::from(c).into_inner();
                    [self.px[i], self.px[i + 1]] = v.to_be_bytes();
                }
            }
            Ok(())
        }
    }
    #[cfg(not(shared))]
    let p = unsafe { Peripherals::steal() };
    #[cfg(all(board_display = "dcs-spi", not(shared)))]
    let Ok(spi) = Spi::new(
        desc::periph!(p, screen),
        esp_hal::spi::master::Config::default().with_frequency(Rate::from_mhz(20)),
    ) else {
        return;
    };
    #[cfg(all(board_display = "dcs-spi", not(shared)))]
    let mut spi = spi
        .with_sck(desc::pin!(p, screen_sclk))
        .with_mosi(desc::pin!(p, screen_mosi));
    #[cfg(all(board_display = "dcs-i80", not(shared)))]
    let mut spi = CrashI80 {
        i80: I8080::new(
            LcdCam::new(desc::periph!(p, screen)).lcd,
            desc::periph!(p, screen dma),
            i8080::Config::default().with_frequency(Rate::from_mhz(10)),
        )
        .ok()
        .map(|i| {
            i.with_wrx(desc::pin!(p, screen_wr))
                .with_data0(desc::pin!(p, screen_d0))
                .with_data1(desc::pin!(p, screen_d1))
                .with_data2(desc::pin!(p, screen_d2))
                .with_data3(desc::pin!(p, screen_d3))
                .with_data4(desc::pin!(p, screen_d4))
                .with_data5(desc::pin!(p, screen_d5))
                .with_data6(desc::pin!(p, screen_d6))
                .with_data7(desc::pin!(p, screen_d7))
        }),
        buf: esp_hal::dma_tx_buffer!(1024).ok(),
    };
    #[cfg(not(any(board_screen_cs = "none", shared)))]
    let mut cs = cs(desc::pin!(p, screen_cs));
    #[cfg(all(board_screen_cs = "none", not(shared)))]
    let mut cs = NoCs;
    #[cfg(not(shared))]
    let mut dc = Output::new(
        desc::pin!(p, screen_dc),
        Level::High,
        OutputConfig::default(),
    );
    #[cfg(shared)]
    let Some((mut spi, mut cs, mut dc)) = CrashBus::new() else {
        return;
    };
    #[cfg(board_soc = "esp32s3")]
    super::soc::spi_from_fifo();
    let mut strip = Strip {
        y0: 0,
        px: [0; W_MAX * BAND * 2],
    };
    // (plain blocking writes in the driver's order: no second instance of the async driver)
    use dcs_spi::cmd::{CASET, RAMWR, RASET};
    for band in 0..h() / BAND {
        strip.y0 = (band * BAND) as i32;
        crate::fb::draw_crash_text(&mut strip, title, text);
        let panel = &dcs().panel;
        let (x0, x1) = (panel.x_offset as usize, panel.x_offset as usize + w() - 1);
        let y0 = panel.y_offset as usize + band * BAND;
        let y1 = y0 + BAND - 1;
        let window = [
            (
                CASET,
                [(x0 >> 8) as u8, x0 as u8, (x1 >> 8) as u8, x1 as u8],
            ),
            (
                RASET,
                [(y0 >> 8) as u8, y0 as u8, (y1 >> 8) as u8, y1 as u8],
            ),
        ];
        for (c, data) in window {
            let _ = cs.set_low();
            dc.set_low();
            let _ = spi.write(&[c]);
            dc.set_high();
            let _ = spi.write(&data);
            let _ = cs.set_high();
        }
        // RAMWR, then the band's rows in one chip-select
        let _ = cs.set_low();
        dc.set_low();
        let _ = spi.write(&[RAMWR]);
        dc.set_high();
        for row in strip.px[..w() * BAND * 2].chunks_exact(w() * 2) {
            let _ = spi.write(row);
        }
        let _ = cs.set_high();
    }
}

/// The panel's bus for the crash screen: blocking, on stolen peripherals.
#[cfg(shared)]
enum CrashBus {
    #[cfg(board_display = "dcs-spi")]
    Spi(Spi<'static, esp_hal::Blocking>),
    #[cfg(board_display = "dcs-i80")]
    I80(CrashI80),
}

#[cfg(shared)]
impl CrashBus {
    fn new() -> Option<(Self, Cs, Output<'static>)> {
        use super::table::ScreenWires;
        let (bus, cs_pin, dc) = match *desc::screen_wires() {
            #[cfg(board_display = "dcs-spi")]
            ScreenWires::Spi { port, sclk, mosi, cs, dc } => {
                let spi = Spi::new(
                    desc::spi(port),
                    esp_hal::spi::master::Config::default().with_frequency(Rate::from_mhz(20)),
                )
                .ok()?;
                let spi = spi.with_sck(desc::pin(sclk)).with_mosi(desc::pin(mosi));
                (CrashBus::Spi(spi), cs, dc)
            }
            #[cfg(board_display = "dcs-i80")]
            ScreenWires::I80 { wr, data, cs, dc } => {
                // SAFETY: whatever state the driver left them in: nothing else runs any more
                let (lcd_cam, dma) = unsafe {
                    (
                        esp_hal::peripherals::LCD_CAM::steal(),
                        esp_hal::peripherals::DMA_CH2::steal(),
                    )
                };
                let [d0, d1, d2, d3, d4, d5, d6, d7] = data.map(desc::pin);
                let i80 = I8080::new(
                    LcdCam::new(lcd_cam).lcd,
                    dma,
                    i8080::Config::default().with_frequency(Rate::from_mhz(10)),
                )
                .ok()?
                .with_wrx(desc::pin(wr))
                .with_data0(d0)
                .with_data1(d1)
                .with_data2(d2)
                .with_data3(d3)
                .with_data4(d4)
                .with_data5(d5)
                .with_data6(d6)
                .with_data7(d7);
                let buf = esp_hal::dma_tx_buffer!(256).ok();
                (CrashBus::I80(CrashI80 { i80: Some(i80), buf }), cs, dc)
            }
            #[allow(unreachable_patterns)]
            _ => return None,
        };
        let dc = Output::new(desc::pin(dc), Level::High, OutputConfig::default());
        Some((bus, cs(cs_pin), dc))
    }

    fn write(&mut self, data: &[u8]) -> Result<(), ()> {
        match self {
            #[cfg(board_display = "dcs-spi")]
            CrashBus::Spi(s) => s.write(data).map_err(|_| ()),
            #[cfg(board_display = "dcs-i80")]
            CrashBus::I80(b) => {
                b.write(data);
                Ok(())
            }
        }
    }
}

/// The i80 bus for the crash screen: blocking, on stolen peripherals, its own DMA buffer.
#[cfg(board_display = "dcs-i80")]
struct CrashI80 {
    i80: Option<I8080<'static, esp_hal::Blocking>>,
    buf: Option<DmaTxBuf>,
}

#[cfg(board_display = "dcs-i80")]
impl CrashI80 {
    fn write(&mut self, data: &[u8]) {
        for chunk in data.chunks(if cfg!(shared) { 256 } else { 1024 }) {
            let (Some(i80), Some(mut buf)) = (self.i80.take(), self.buf.take()) else {
                return;
            };
            buf.as_mut_slice()[..chunk.len()].copy_from_slice(chunk);
            buf.set_length(chunk.len());
            let (i80, buf) = match i80.send(i8080::Command::<u8>::None, 0, buf) {
                Ok(t) => {
                    let (_, i80, buf) = t.wait();
                    (i80, buf)
                }
                Err((_, i80, buf)) => (i80, buf),
            };
            self.i80 = Some(i80);
            self.buf = Some(buf);
        }
    }
}
