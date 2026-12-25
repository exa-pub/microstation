//! The panels of the image's boards behind one: which it is, is asked once a flush.
use core::sync::atomic::AtomicU32;

use station::platform::{Display, Rect};

#[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
use super::dcs;
#[cfg(board_display = "dsi")]
use super::dsi;
#[cfg(board_display = "ssd1306")]
use super::oled;
#[cfg(board_display = "dcs-qspi")]
use super::qspi;
#[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
use super::epd;
#[cfg(board_display = "st7305")]
use super::rlcd;
#[cfg(board_display = "rgb")]
use super::rgb;
use super::{I2cBus, desc, desc::board, table::Screen};
use crate::fb::FrameBuf;

pub enum Panel {
    #[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
    Dcs(dcs::Lcd),
    #[cfg(board_display = "rgb")]
    Rgb(rgb::Lcd),
    #[cfg(board_display = "ssd1306")]
    Oled(oled::Oled),
    #[cfg(board_display = "dcs-qspi")]
    Qspi(qspi::Lcd),
    #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
    Epd(epd::Epd),
    #[cfg(board_display = "st7305")]
    Rlcd(rlcd::Rlcd),
    #[cfg(board_display = "dsi")]
    Dsi(dsi::Lcd),
}

/// Transfers lost (`display_dcs`, `display_qspi`), copies not finished in time (`display_rgb`).
pub static LCD_LOST: AtomicU32 = AtomicU32::new(0);
/// Bring-up: transfers to the panel, and the framebuffer bytes among them.
#[cfg(feature = "bringup")]
pub static LCD_XFERS: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "bringup")]
pub static LCD_FB_BYTES: AtomicU32 = AtomicU32::new(0);
#[cfg(all(feature = "bringup", board_display = "rgb"))]
pub use rgb::LCD_BOUNCE_CYCLES;

/// The board's panel, set up and black. (Not boxed: the SPI driver's DMA descriptors are in its
/// future, and a box this large would be in PSRAM.)
pub(super) async fn init(
    #[allow(unused)] bus: &'static I2cBus,
    #[cfg(any(board_soc = "esp32", board_soc = "esp32s3"))]
    #[allow(unused)]
    dma: desc::ScreenDma,
    #[cfg(board_soc = "esp32s3")]
    #[allow(unused)]
    copy: desc::ScreenCopyDma,
    #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
    supply: desc::ScreenSupplyLine,
    #[cfg(board_display = "dsi")] host: (dsi::Host, dsi::Vdma),
) -> Panel {
    match &board().screen {
        #[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
        Screen::Dcs(_) => Panel::Dcs(dcs::init(dma).await),
        #[cfg(board_display = "rgb")]
        Screen::Rgb(r) => Panel::Rgb(rgb::start(r, bus, dma, copy).await),
        #[cfg(board_display = "ssd1306")]
        Screen::Oled(_) => Panel::Oled(oled::init(oled_bus(bus)).await),
        #[cfg(board_display = "dcs-qspi")]
        Screen::Qspi(_) => Panel::Qspi(qspi::init(dma).await),
        #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
        Screen::Epd(_) => {
            let (port, [sclk, mosi, cs, dc, rst, busy]) = epd::wires().unwrap();
            Panel::Epd(epd::init(desc::spi(port), sclk, mosi, cs, dc, rst, busy, supply).await)
        }
        #[cfg(board_display = "st7305")]
        Screen::Rlcd(_) => {
            let (port, [sclk, mosi, cs, dc, rst]) = rlcd::wires().unwrap();
            Panel::Rlcd(rlcd::init(desc::spi(port), sclk, mosi, cs, dc, rst).await)
        }
        #[cfg(board_display = "dsi")]
        Screen::Dsi(_) => Panel::Dsi(dsi::init(host.0, host.1).await),
    }
}

/// The OLED's I2C bus: the board's, or one it has to itself.
#[cfg(board_display = "ssd1306")]
#[allow(irrefutable_let_patterns)] // (an image of OLEDs only)
fn oled_bus(board: &'static I2cBus) -> super::I2cDev {
    use embassy_sync::mutex::Mutex;
    if let super::table::ScreenWires::I2c { own: true, bus } = desc::screen_wires() {
        super::I2cDev(crate::mk_static!(I2cBus, Mutex::new(super::i2c_bus(bus))))
    } else {
        super::I2cDev(board)
    }
}

/// The panel's picture from the panic handler.
pub fn crash_screen(title: &str, text: &str) {
    if !desc::chosen() {
        return;
    }
    match &board().screen {
        #[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
        Screen::Dcs(_) => dcs::crash_screen(title, text),
        #[cfg(board_display = "rgb")]
        Screen::Rgb(_) => rgb::crash_screen(title, text),
        #[cfg(board_display = "ssd1306")]
        Screen::Oled(_) => oled::crash_screen(title, text),
        #[cfg(board_display = "dcs-qspi")]
        Screen::Qspi(_) => qspi::crash_screen(title, text),
        #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
        Screen::Epd(_) => epd::crash_screen(title, text),
        #[cfg(board_display = "st7305")]
        Screen::Rlcd(_) => rlcd::crash_screen(title, text),
        #[cfg(board_display = "dsi")]
        Screen::Dsi(_) => dsi::crash_screen(title, text),
    }
}

impl Panel {
    /// A new framebuffer, allocated by the core that calls.
    pub fn renew_frame(&mut self) {
        match self {
            #[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
            Panel::Dcs(p) => p.renew_frame(),
            #[cfg(board_display = "rgb")]
            Panel::Rgb(p) => p.renew_frame(),
            #[cfg(board_display = "ssd1306")]
            Panel::Oled(p) => p.renew_frame(),
            #[cfg(board_display = "dcs-qspi")]
            Panel::Qspi(p) => p.renew_frame(),
            #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
            Panel::Epd(p) => p.renew_frame(),
            #[cfg(board_display = "st7305")]
            Panel::Rlcd(p) => p.renew_frame(),
            #[cfg(board_display = "dsi")]
            Panel::Dsi(p) => p.renew_frame(),
        }
    }
}

/// An AMOLED's own brightness.
#[cfg(board_backlight = "panel")]
pub use qspi::Brightness;
#[cfg(board_backlight = "panel")]
impl Panel {
    pub fn brightness(&self) -> Option<Brightness> {
        match self {
            Panel::Qspi(p) => Some(p.brightness()),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }
}

impl Display for Panel {
    type Frame = FrameBuf;

    fn frame(&mut self) -> &mut FrameBuf {
        match self {
            #[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
            Panel::Dcs(p) => p.frame(),
            #[cfg(board_display = "rgb")]
            Panel::Rgb(p) => p.frame(),
            #[cfg(board_display = "ssd1306")]
            Panel::Oled(p) => p.frame(),
            #[cfg(board_display = "dcs-qspi")]
            Panel::Qspi(p) => p.frame(),
            #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
            Panel::Epd(p) => p.frame(),
            #[cfg(board_display = "st7305")]
            Panel::Rlcd(p) => p.frame(),
            #[cfg(board_display = "dsi")]
            Panel::Dsi(p) => p.frame(),
        }
    }

    async fn flush(&mut self, dirty: &[Rect]) {
        match self {
            #[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
            Panel::Dcs(p) => p.flush(dirty).await,
            #[cfg(board_display = "rgb")]
            Panel::Rgb(p) => p.flush(dirty).await,
            #[cfg(board_display = "ssd1306")]
            Panel::Oled(p) => p.flush(dirty).await,
            #[cfg(board_display = "dcs-qspi")]
            Panel::Qspi(p) => p.flush(dirty).await,
            #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
            Panel::Epd(p) => p.flush(dirty).await,
            #[cfg(board_display = "st7305")]
            Panel::Rlcd(p) => p.flush(dirty).await,
            #[cfg(board_display = "dsi")]
            Panel::Dsi(p) => p.flush(dirty).await,
        }
    }

    fn prefer_full(&mut self) {
        match self {
            #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
            Panel::Epd(p) => p.prefer_full(),
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }
}
