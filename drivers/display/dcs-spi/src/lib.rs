//! A TFT controller with the MIPI DCS command set on a 4-wire SPI bus (CS, DC: low = command,
//! high = data): ILI9341, ILI9342C, ST7789 (V, V2, P, P3), ST7796, ST7735S, GC9107, GC9309NA,
//! GC9A01, GC9D01N, NV3023, NV3030B, JD9853.
//!
//! Every command is one chip select: the command byte with DC low, then its parameters with DC
//! high. Pixels are RGB565, big-endian, written after RAMWR into the window set by CASET and
//! RASET (inclusive bounds), shifted by the panel's offsets.
//!
//! What differs between panels is data, from the caller: the controller's set-up table
//! ([`init`]) and the glass, a [`Panel`]: the picture's size, its offsets in the controller's
//! RAM, MADCTL (rotation, mirroring, colour order) and inversion. [`sequence`] turns both into
//! the whole set-up at compile time.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::spi::SpiBus;

pub mod init;

/// The DCS commands the driver sends itself.
pub mod cmd {
    /// Software reset.
    pub const SWRESET: u8 = 0x01;
    /// Sleep out.
    pub const SLPOUT: u8 = 0x11;
    /// Normal display mode on.
    pub const NORON: u8 = 0x13;
    /// Display inversion off.
    pub const INVOFF: u8 = 0x20;
    /// Display inversion on.
    pub const INVON: u8 = 0x21;
    /// Display off.
    pub const DISPOFF: u8 = 0x28;
    /// Display on.
    pub const DISPON: u8 = 0x29;
    /// Column address set.
    pub const CASET: u8 = 0x2A;
    /// Row (page) address set.
    pub const RASET: u8 = 0x2B;
    /// Memory write.
    pub const RAMWR: u8 = 0x2C;
    /// Tearing effect line on.
    pub const TEON: u8 = 0x35;
    /// Memory access control (orientation, RGB/BGR).
    pub const MADCTL: u8 = 0x36;
    /// Pixel format.
    pub const COLMOD: u8 = 0x3A;
}

/// MADCTL bits.
pub mod madctl {
    /// Row address order: rows bottom to top.
    pub const MY: u8 = 0x80;
    /// Column address order: columns right to left.
    pub const MX: u8 = 0x40;
    /// Row/column exchange: the window's columns are RAM rows.
    pub const MV: u8 = 0x20;
    /// Vertical refresh order.
    pub const ML: u8 = 0x10;
    /// Colour order BGR.
    pub const BGR: u8 = 0x08;
    /// Horizontal refresh order.
    pub const MH: u8 = 0x04;
}

/// COLMOD: 16 bits per pixel on both interfaces.
pub const COLMOD_RGB565: u8 = 0x55;

/// The wait after sleep out, and after a software reset before the next command may wake it.
pub const SLPOUT_MS: u32 = 120;
pub const SWRESET_MS: u32 = 120;

/// One command of a set-up table: the code, its parameters, then a wait in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cmd {
    pub cmd: u8,
    pub ms: u8,
    pub data: &'static [u8],
}

impl Cmd {
    pub const fn new(cmd: u8, data: &'static [u8]) -> Self {
        Self { cmd, ms: 0, data }
    }
    pub const fn wait(cmd: u8, data: &'static [u8], ms: u8) -> Self {
        Self { cmd, ms, data }
    }
}

/// The glass in front of the controller, as the board has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panel {
    /// The picture as the caller addresses it (after MADCTL's exchange), pixels.
    pub width: u16,
    pub height: u16,
    /// Added to every window: where the picture starts in the controller's RAM, in the
    /// addresses CASET and RASET take under this MADCTL (a mirrored axis counts from the
    /// other end of the RAM).
    pub x_offset: u16,
    pub y_offset: u16,
    /// [`madctl`] bits: rotation, mirroring and colour order.
    pub madctl: u8,
    /// INVON (IPS glass) or INVOFF.
    pub invert: bool,
}

/// The length of the set-up [`sequence`] of a controller with this `table`.
pub const fn sequence_len(table: &[Cmd]) -> usize {
    table.len() + 3 + !wakes(table) as usize
}

/// The whole set-up of a controller (its `table`, [`init`]) behind `panel`, built at compile
/// time (`N` = [`sequence_len`]): the table, COLMOD (RGB565), MADCTL, the inversion, then
/// sleep out and its wait unless the table woke the controller already. One plain list keeps
/// [`DcsSpi::init`] a loop over data.
pub const fn sequence<const N: usize>(table: &[Cmd], panel: &'static Panel) -> [Cmd; N] {
    let mut out = [Cmd::new(0, &[]); N];
    let n = write_sequence(table, panel, &mut out);
    assert!(n == N, "N must be sequence_len(table)");
    out
}

/// [`sequence`] into `out` (at least [`sequence_len`] long); returns its length.
pub const fn write_sequence(table: &[Cmd], panel: &'static Panel, out: &mut [Cmd]) -> usize {
    let mut i = 0;
    while i < table.len() {
        out[i] = table[i];
        i += 1;
    }
    out[i] = Cmd::new(cmd::COLMOD, &[COLMOD_RGB565]);
    // MADCTL's parameter is the panel's own field; the panel holds no reference to the
    // table, so a board's image keeps only this sequence
    out[i + 1] = Cmd::new(cmd::MADCTL, core::slice::from_ref(&panel.madctl));
    out[i + 2] = Cmd::new(
        if panel.invert {
            cmd::INVON
        } else {
            cmd::INVOFF
        },
        &[],
    );
    i += 3;
    if !wakes(table) {
        out[i] = Cmd::wait(cmd::SLPOUT, &[], SLPOUT_MS as u8);
        i += 1;
    }
    i
}

/// Whether a table sends sleep out itself.
const fn wakes(t: &[Cmd]) -> bool {
    let mut i = 0;
    while i < t.len() {
        if t[i].cmd == cmd::SLPOUT {
            return true;
        }
        i += 1;
    }
    false
}

/// A failure of the bus or of a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Spi(E),
    Pin,
}

/// The controller on its bus, with its chip-select and data/command pins.
pub struct DcsSpi<SPI, CS, DC> {
    spi: SPI,
    cs: CS,
    dc: DC,
    x_offset: u16,
    y_offset: u16,
}

impl<SPI: SpiBus<u8>, CS: OutputPin, DC: OutputPin> DcsSpi<SPI, CS, DC> {
    /// The driver for `panel` (which gives the window's offsets).
    pub const fn new(spi: SPI, cs: CS, dc: DC, panel: &Panel) -> Self {
        Self {
            spi,
            cs,
            dc,
            x_offset: panel.x_offset,
            y_offset: panel.y_offset,
        }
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

    /// SWRESET and its wait, for a panel without a reset line (before [`Self::init`]).
    pub async fn soft_reset(&mut self, delay: &mut impl DelayNs) -> Result<(), Error<SPI::Error>> {
        self.command(cmd::SWRESET, &[]).await?;
        delay.delay_ms(SWRESET_MS).await;
        Ok(())
    }

    /// Send a set-up sequence ([`sequence`]): each command, then its wait. The display stays
    /// off until [`Self::display_on`].
    pub async fn init(
        &mut self,
        seq: &[Cmd],
        delay: &mut impl DelayNs,
    ) -> Result<(), Error<SPI::Error>> {
        for c in seq {
            self.command(c.cmd, c.data).await?;
            if c.ms != 0 {
                delay.delay_ms(c.ms as u32).await;
            }
        }
        Ok(())
    }

    pub async fn display_on(&mut self) -> Result<(), Error<SPI::Error>> {
        self.command(cmd::DISPON, &[]).await
    }

    pub async fn display_off(&mut self) -> Result<(), Error<SPI::Error>> {
        self.command(cmd::DISPOFF, &[]).await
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
    /// (with the panel's offsets) and RAMWR, leaving CS low. On an error CS is raised.
    pub async fn begin_pixels(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    ) -> Result<(), Error<SPI::Error>> {
        let (x, y) = (x + self.x_offset, y + self.y_offset);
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
