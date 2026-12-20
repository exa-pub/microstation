//! ILI9342C: a 320x240 TFT controller on a 4-wire SPI bus (CS, DC: low = command, high = data).
//!
//! Every command is one chip select: the command byte with DC low, then its parameters with DC
//! high. Pixels are RGB565, big-endian, written after RAMWR into the window set by CASET and
//! RASET (inclusive bounds). [`INIT`] is an IPS panel set-up (inversion on, BGR order, 16 bit
//! per pixel) ending with sleep out, after which the controller needs 120 ms; the display stays
//! off until [`Ili9342c::display_on`].
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::spi::SpiBus;

/// Command codes.
pub mod cmd {
    /// Sleep out.
    pub const SLPOUT: u8 = 0x11;
    /// Display inversion on.
    pub const INVON: u8 = 0x21;
    /// Display on.
    pub const DISPON: u8 = 0x29;
    /// Column address set.
    pub const CASET: u8 = 0x2A;
    /// Row (page) address set.
    pub const RASET: u8 = 0x2B;
    /// Memory write.
    pub const RAMWR: u8 = 0x2C;
    /// Memory access control (orientation, RGB/BGR).
    pub const MADCTL: u8 = 0x36;
    /// Pixel format.
    pub const COLMOD: u8 = 0x3A;
    /// RGB interface signal control.
    pub const IFMODE: u8 = 0xB0;
    /// Display function control.
    pub const DFC: u8 = 0xB6;
    /// Power control 1.
    pub const PWCTR1: u8 = 0xC0;
    /// Power control 2.
    pub const PWCTR2: u8 = 0xC1;
    /// VCOM control 1.
    pub const VMCTR1: u8 = 0xC5;
    /// Extended command set enable (parameters FF 93 42).
    pub const SETEXTC: u8 = 0xC8;
    /// Positive gamma correction.
    pub const PGAMCTRL: u8 = 0xE0;
    /// Negative gamma correction.
    pub const NGAMCTRL: u8 = 0xE1;
    /// Interface control.
    pub const IFCTL: u8 = 0xF6;
}

/// The set-up commands with their parameters, in order; the last one is sleep out.
pub const INIT: &[(u8, &[u8])] = &[
    (cmd::SETEXTC, &[0xFF, 0x93, 0x42]),
    (cmd::PWCTR1, &[0x12, 0x12]),
    (cmd::PWCTR2, &[0x03]),
    (cmd::VMCTR1, &[0xF2]),
    (cmd::IFMODE, &[0xE0]),
    (cmd::IFCTL, &[0x01, 0x00, 0x00]),
    (
        cmd::PGAMCTRL,
        &[
            0x00, 0x0C, 0x11, 0x04, 0x11, 0x08, 0x37, 0x89, 0x4C, 0x06, 0x0C, 0x0A, 0x2E, 0x34,
            0x0F,
        ],
    ),
    (
        cmd::NGAMCTRL,
        &[
            0x00, 0x0B, 0x11, 0x05, 0x13, 0x09, 0x33, 0x67, 0x48, 0x07, 0x0E, 0x0B, 0x2E, 0x33,
            0x0F,
        ],
    ),
    (cmd::DFC, &[0x08, 0x82, 0x1D, 0x04]),
    (cmd::COLMOD, &[0x55]), // 16 bit per pixel
    (cmd::MADCTL, &[0x08]), // BGR
    (cmd::INVON, &[]),
    (cmd::SLPOUT, &[]),
];

/// The wait after sleep out.
pub const SLPOUT_MS: u32 = 120;

/// A failure of the bus or of a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Spi(E),
    Pin,
}

/// The controller on its bus, with its chip-select and data/command pins.
pub struct Ili9342c<SPI, CS, DC> {
    spi: SPI,
    cs: CS,
    dc: DC,
}

impl<SPI: SpiBus<u8>, CS: OutputPin, DC: OutputPin> Ili9342c<SPI, CS, DC> {
    pub const fn new(spi: SPI, cs: CS, dc: DC) -> Self {
        Self { spi, cs, dc }
    }

    pub fn release(self) -> (SPI, CS, DC) {
        (self.spi, self.cs, self.dc)
    }

    /// One command in one chip select: CS low, DC low, the command byte, DC high, the
    /// parameters (if any) in one write, flush, CS high. CS is raised on an error too.
    pub async fn command(&mut self, cmd: u8, data: &[u8]) -> Result<(), Error<SPI::Error>> {
        let r = self.command_open(cmd, data).await;
        self.close(r)
    }

    /// The commands of [`INIT`], then [`SLPOUT_MS`]. The display stays off.
    pub async fn init(&mut self, delay: &mut impl DelayNs) -> Result<(), Error<SPI::Error>> {
        for (c, data) in INIT {
            self.command(*c, data).await?;
        }
        delay.delay_ms(SLPOUT_MS).await;
        Ok(())
    }

    pub async fn display_on(&mut self) -> Result<(), Error<SPI::Error>> {
        self.command(cmd::DISPON, &[]).await
    }

    /// Fill the window `x..x+w`, `y..y+h` (`w`, `h` at least 1): CASET and RASET as commands,
    /// then RAMWR and every chunk in order, one write each, in one chip select. The chunks are
    /// RGB565 big-endian, `w * h * 2` bytes in all.
    pub async fn write_pixels<'a>(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        chunks: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<(), Error<SPI::Error>> {
        self.begin_pixels(x, y, w, h).await?;
        for chunk in chunks {
            self.pixels(chunk).await?;
        }
        self.end_pixels().await
    }

    /// [`Self::write_pixels`] in three steps, for a caller that keeps no iterator: the window
    /// and RAMWR, leaving CS low. On an error CS is raised.
    pub async fn begin_pixels(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    ) -> Result<(), Error<SPI::Error>> {
        let (x1, y1) = (x + w - 1, y + h - 1);
        let [xh, xl] = x.to_be_bytes();
        let [x1h, x1l] = x1.to_be_bytes();
        self.command(cmd::CASET, &[xh, xl, x1h, x1l]).await?;
        let [yh, yl] = y.to_be_bytes();
        let [y1h, y1l] = y1.to_be_bytes();
        self.command(cmd::RASET, &[yh, yl, y1h, y1l]).await?;
        let r = self.start(cmd::RAMWR).await;
        if r.is_err() {
            return self.close(r);
        }
        Ok(())
    }

    /// Pixel bytes after [`Self::begin_pixels`], in one write. On an error CS is raised.
    pub async fn pixels(&mut self, bytes: &[u8]) -> Result<(), Error<SPI::Error>> {
        match self.spi.write(bytes).await {
            Ok(()) => Ok(()),
            Err(e) => self.close(Err(Error::Spi(e))),
        }
    }

    /// The end of the pixels: flush, CS high.
    pub async fn end_pixels(&mut self) -> Result<(), Error<SPI::Error>> {
        let r = self.spi.flush().await.map_err(Error::Spi);
        self.close(r)
    }

    async fn command_open(&mut self, cmd: u8, data: &[u8]) -> Result<(), Error<SPI::Error>> {
        self.start(cmd).await?;
        if !data.is_empty() {
            self.spi.write(data).await.map_err(Error::Spi)?;
        }
        self.spi.flush().await.map_err(Error::Spi)
    }

    /// CS low, DC low, the command byte, DC high.
    async fn start(&mut self, cmd: u8) -> Result<(), Error<SPI::Error>> {
        self.cs.set_low().map_err(|_| Error::Pin)?;
        self.dc.set_low().map_err(|_| Error::Pin)?;
        self.spi.write(&[cmd]).await.map_err(Error::Spi)?;
        self.dc.set_high().map_err(|_| Error::Pin)
    }

    /// Raise CS whatever happened; the first error wins.
    fn close(&mut self, r: Result<(), Error<SPI::Error>>) -> Result<(), Error<SPI::Error>> {
        let cs = self.cs.set_high().map_err(|_| Error::Pin);
        r.and(cs)
    }
}
