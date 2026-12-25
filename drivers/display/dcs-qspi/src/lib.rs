//! A display controller with the MIPI DCS command set on a quad SPI bus: ST77916, CO5300,
//! SH8601, SPD2010, AXS15231B, ST77922.
//!
//! Every access is one chip select that starts with an 8-bit opcode and a 24-bit address
//! carrying the DCS command, `cmd << 8`: opcode 02h writes the command and its parameters on
//! one line, 32h writes pixels on four lines, 0Bh or 03h reads on one line (esp-iot-solution
//! `esp_lcd_st77916_spi.c` L24-26, `esp_lcd_co5300_spi.c` L23-25). [`QspiBus`] is what the
//! driver needs from the bus. Pixels are RGB565, big-endian, written after RAMWR into the
//! window CASET and RASET set (inclusive bounds), shifted by the panel's offsets.
//!
//! What differs between panels is data: the controller's interface rules (a [`Controller`],
//! [`chip`]), its set-up table ([`init`]) and the glass (a [`Panel`]). [`sequence`] turns
//! them into the whole set-up at compile time.
//!
//! **Windows.** Some controllers take only aligned windows, in the addresses CASET and RASET
//! take (after the offsets): the AMOLEDs (CO5300, SH8601) even starts and sizes in both axes,
//! SPD2010 and ST77922 columns in fours (xiaozhi's LVGL rounders for these boards).
//! [`DcsQspi::align`] widens a window to them. The AXS15231B takes no RASET on this bus:
//! a frame goes as full-width bands from row 0 down, the first with RAMWR, the rest with
//! RAMWRC (esp-iot-solution `esp_lcd_axs15231b.c` L321-342).
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::delay::DelayNs;

pub mod init;

/// The DCS commands the driver sends itself.
pub mod cmd {
    /// Software reset.
    pub const SWRESET: u8 = 0x01;
    /// Read display ID (the ST77916 boards tell their glass by it).
    pub const RDDID: u8 = 0x04;
    /// Sleep in.
    pub const SLPIN: u8 = 0x10;
    /// Sleep out.
    pub const SLPOUT: u8 = 0x11;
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
    /// Memory write from the window's start.
    pub const RAMWR: u8 = 0x2C;
    /// Memory access control (orientation, RGB/BGR).
    pub const MADCTL: u8 = 0x36;
    /// Pixel format.
    pub const COLMOD: u8 = 0x3A;
    /// Memory write, continuing where the last one stopped.
    pub const RAMWRC: u8 = 0x3C;
    /// Display brightness (AMOLED: the luminance itself).
    pub const WRDISBV: u8 = 0x51;
}

/// The opcodes in front of every access.
pub mod op {
    /// Command and parameters, one line.
    pub const WRITE: u8 = 0x02;
    /// Read, one line (CO5300, SH8601).
    pub const READ: u8 = 0x03;
    /// Read, one line (ST77916, SPD2010, AXS15231B, ST77922).
    pub const FAST_READ: u8 = 0x0B;
    /// Pixels on four lines, the address on one.
    pub const PIXELS: u8 = 0x32;
    /// Pixels on four lines, the address on four too.
    pub const PIXELS_QUAD_ADDRESS: u8 = 0x12;
}

/// MADCTL bits.
pub mod madctl {
    /// Row address order: rows bottom to top.
    pub const MY: u8 = 0x80;
    /// Column address order: columns right to left.
    pub const MX: u8 = 0x40;
    /// Row/column exchange: the window's columns are RAM rows.
    pub const MV: u8 = 0x20;
    /// Colour order BGR.
    pub const BGR: u8 = 0x08;
}

/// COLMOD: 16 bits per pixel.
pub const COLMOD_RGB565: u8 = 0x55;

/// The wait after a software reset before the next command.
pub const SWRESET_MS: u32 = 120;

/// One command of a set-up table: the code, its parameters, then a wait in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cmd {
    pub cmd: u8,
    pub ms: u16,
    pub data: &'static [u8],
}

impl Cmd {
    pub const fn new(cmd: u8, data: &'static [u8]) -> Self {
        Self { cmd, ms: 0, data }
    }
    pub const fn wait(cmd: u8, data: &'static [u8], ms: u16) -> Self {
        Self { cmd, ms, data }
    }
}

/// A controller's interface rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Controller {
    /// [`op::PIXELS`] or [`op::PIXELS_QUAD_ADDRESS`].
    pub pixel_op: u8,
    /// [`op::READ`] or [`op::FAST_READ`].
    pub read_op: u8,
    /// What the set-up sends as COLMOD.
    pub colmod: u8,
    /// Window starts and sizes in RAM addresses are multiples of these (1: any).
    pub align_x: u16,
    pub align_y: u16,
    /// False: RASET does not work on this bus; frames go as bands (AXS15231B).
    pub raset: bool,
}

/// The controllers, with their sources.
pub mod chip {
    use crate::{op, Controller, COLMOD_RGB565};

    const fn qspi(read_op: u8, align_x: u16, align_y: u16) -> Controller {
        Controller {
            pixel_op: op::PIXELS,
            read_op,
            colmod: COLMOD_RGB565,
            align_x,
            align_y,
            raset: true,
        }
    }

    /// Sitronix ST77916 (esp-iot-solution `esp_lcd_st77916_spi.c`).
    pub const ST77916: Controller = qspi(op::FAST_READ, 1, 1);
    /// Chipone CO5300 AMOLED (`esp_lcd_co5300_spi.c`; even windows: xiaozhi's Waveshare
    /// AMOLED rounders, LovyanGFX `Panel_AMOLED`).
    pub const CO5300: Controller = qspi(op::READ, 2, 2);
    /// Sino Wealth SH8601 AMOLED (`esp_lcd_sh8601.c`), windows as the CO5300.
    pub const SH8601: Controller = qspi(op::READ, 2, 2);
    /// Solomon SPD2010 (`esp_lcd_spd2010.c`; columns in fours: xiaozhi's
    /// `waveshare/esp32-s3-touch-lcd-1.46` and `sensecap-watcher` rounders).
    pub const SPD2010: Controller = qspi(op::FAST_READ, 4, 1);
    /// AXS15231B (`esp_lcd_axs15231b.c`): bands, no RASET.
    pub const AXS15231B: Controller = Controller {
        raset: false,
        ..qspi(op::FAST_READ, 1, 1)
    };
    /// Sitronix ST77922 (espressif `esp_lcd_st77922`; COLMOD 01h and columns in fours from
    /// xiaozhi's `lcdwiki-es3c35p`).
    pub const ST77922: Controller = Controller {
        colmod: 0x01,
        ..qspi(op::FAST_READ, 4, 1)
    };
}

/// The glass in front of the controller, as the board has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panel {
    /// The picture as the caller addresses it (after MADCTL's exchange), pixels.
    pub width: u16,
    pub height: u16,
    /// Added to every window: where the picture starts in the controller's RAM, in the
    /// addresses CASET and RASET take under this MADCTL.
    pub x_offset: u16,
    pub y_offset: u16,
    /// [`madctl`] bits: rotation, mirroring and colour order.
    pub madctl: u8,
    /// INVON (IPS glass) or INVOFF.
    pub invert: bool,
}

/// The length of the set-up [`sequence`] with this `table`.
pub const fn sequence_len(table: &[Cmd]) -> usize {
    table.len() + 3
}

/// The whole set-up (`N` = [`sequence_len`]), built at compile time: the `table` ([`init`]),
/// then the controller's COLMOD, the panel's MADCTL and inversion. Every table wakes the
/// controller itself; the display stays off until [`DcsQspi::display_on`].
pub const fn sequence<const N: usize>(
    chip: &'static Controller,
    table: &[Cmd],
    panel: &'static Panel,
) -> [Cmd; N] {
    let mut out = [Cmd::new(0, &[]); N];
    write_sequence(chip, table, panel, &mut out);
    out
}

/// [`sequence`] into `out` ([`sequence_len`] long), for a panel known at run time.
pub const fn write_sequence(
    chip: &'static Controller,
    table: &[Cmd],
    panel: &'static Panel,
    out: &mut [Cmd],
) {
    assert!(out.len() == sequence_len(table), "sequence_len(table) commands");
    let mut i = 0;
    while i < table.len() {
        out[i] = table[i];
        i += 1;
    }
    // the parameters are fields of the statics, so a board's image keeps only this sequence
    out[i] = Cmd::new(cmd::COLMOD, core::slice::from_ref(&chip.colmod));
    out[i + 1] = Cmd::new(cmd::MADCTL, core::slice::from_ref(&panel.madctl));
    out[i + 2] = Cmd::new(
        if panel.invert {
            cmd::INVON
        } else {
            cmd::INVOFF
        },
        &[],
    );
}

/// What the driver needs from the bus. Every call but the pixel ones is one chip select. The
/// opcode is 8 bits and the address 24 bits (`cmd << 8`), both on one line unless said
/// otherwise.
#[allow(async_fn_in_trait)]
pub trait QspiBus {
    type Error;
    /// CS low; the opcode, the address and `data` on one line; CS high.
    async fn write(&mut self, opcode: u8, cmd: u8, data: &[u8]) -> Result<(), Self::Error>;
    /// CS low; the opcode and the address on one line, then `buf.len()` bytes in on one line,
    /// without dummy cycles; CS high.
    async fn read(&mut self, opcode: u8, cmd: u8, buf: &mut [u8]) -> Result<(), Self::Error>;
    /// CS low; the opcode on one line, the address on one line ([`op::PIXELS`]) or four
    /// ([`op::PIXELS_QUAD_ADDRESS`]). CS stays low.
    async fn begin_quad(&mut self, opcode: u8, cmd: u8) -> Result<(), Self::Error>;
    /// `data` on four lines, CS still low.
    async fn write_quad(&mut self, data: &[u8]) -> Result<(), Self::Error>;
    /// The last transfer done, CS high (after an error too).
    async fn end(&mut self) -> Result<(), Self::Error>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Bus(E),
    /// A window the controller does not take: empty, outside the panel, not aligned
    /// ([`DcsQspi::align`]), or on the AXS15231B not the next full-width band.
    Window,
}

/// The controller on its bus.
pub struct DcsQspi<B> {
    bus: B,
    chip: Controller,
    panel: Panel,
    /// AXS15231B: the row the next band starts at.
    next_row: u16,
}

impl<B: QspiBus> DcsQspi<B> {
    pub const fn new(bus: B, chip: &Controller, panel: &Panel) -> Self {
        Self {
            bus,
            chip: *chip,
            panel: *panel,
            next_row: 0,
        }
    }

    pub fn release(self) -> B {
        self.bus
    }

    /// One command with its parameters.
    pub async fn command(&mut self, cmd: u8, data: &[u8]) -> Result<(), Error<B::Error>> {
        self.bus
            .write(op::WRITE, cmd, data)
            .await
            .map_err(Error::Bus)
    }

    /// Read `buf.len()` bytes after `cmd` (RDDID: four, the first a dummy byte).
    pub async fn read(&mut self, cmd: u8, buf: &mut [u8]) -> Result<(), Error<B::Error>> {
        let op = self.chip.read_op;
        self.bus.read(op, cmd, buf).await.map_err(Error::Bus)
    }

    /// SWRESET and its wait, for a panel without a reset line (before [`Self::init`]).
    pub async fn soft_reset(&mut self, delay: &mut impl DelayNs) -> Result<(), Error<B::Error>> {
        self.command(cmd::SWRESET, &[]).await?;
        delay.delay_ms(SWRESET_MS).await;
        Ok(())
    }

    /// Send a set-up sequence ([`sequence`]): each command, then its wait.
    pub async fn init(
        &mut self,
        seq: &[Cmd],
        delay: &mut impl DelayNs,
    ) -> Result<(), Error<B::Error>> {
        for c in seq {
            self.command(c.cmd, c.data).await?;
            if c.ms != 0 {
                delay.delay_ms(c.ms as u32).await;
            }
        }
        Ok(())
    }

    /// DISPON. An AMOLED shows its RAM at once: write the first frame before.
    pub async fn display_on(&mut self) -> Result<(), Error<B::Error>> {
        self.command(cmd::DISPON, &[]).await
    }

    pub async fn display_off(&mut self) -> Result<(), Error<B::Error>> {
        self.command(cmd::DISPOFF, &[]).await
    }

    /// WRDISBV: on an AMOLED the luminance, 0 (dark) to 255.
    pub async fn set_brightness(&mut self, level: u8) -> Result<(), Error<B::Error>> {
        self.command(cmd::WRDISBV, &[level]).await
    }

    /// The smallest window around `x..x+w`, `y..y+h` the controller takes, clipped to the
    /// panel (whose offsets and size are aligned on every board). On the AXS15231B: the full
    /// width, the rows unchanged.
    pub fn align(&self, x: u16, y: u16, w: u16, h: u16) -> (u16, u16, u16, u16) {
        let p = &self.panel;
        if !self.chip.raset {
            return (0, y, p.width, h);
        }
        let (x0, x1) = widen(x, w, p.x_offset, self.chip.align_x, p.width);
        let (y0, y1) = widen(y, h, p.y_offset, self.chip.align_y, p.height);
        (x0, y0, x1 - x0, y1 - y0)
    }

    /// Fill the window `x..x+w`, `y..y+h`: the window, then RAMWR and every chunk in order on
    /// four lines, in one chip select. The chunks are RGB565 big-endian, `w * h * 2` bytes.
    pub async fn write_pixels<'a>(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        chunks: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<(), Error<B::Error>> {
        self.begin_pixels(x, y, w, h).await?;
        for chunk in chunks {
            self.pixels(chunk).await?;
        }
        self.end_pixels().await
    }

    /// [`Self::write_pixels`] in three steps, for a caller that keeps no iterator: the window
    /// (with the panel's offsets) and the memory write, leaving CS low. On the AXS15231B the
    /// window is a band: full width, starting at row 0 (RAMWR) or where the last band ended
    /// (RAMWRC).
    pub async fn begin_pixels(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    ) -> Result<(), Error<B::Error>> {
        let p = self.panel;
        let c = self.chip;
        let fits = w > 0 && h > 0 && x + w <= p.width && y + h <= p.height;
        let (rx, ry) = (x + p.x_offset, y + p.y_offset);
        let aligned = rx.is_multiple_of(c.align_x)
            && w.is_multiple_of(c.align_x)
            && ry.is_multiple_of(c.align_y)
            && h.is_multiple_of(c.align_y);
        let band = c.raset || (x == 0 && w == p.width && (y == 0 || y == self.next_row));
        if !(fits && aligned && band) {
            return Err(Error::Window);
        }
        self.command(cmd::CASET, &span(rx, w)).await?;
        let ramwr = if c.raset {
            self.command(cmd::RASET, &span(ry, h)).await?;
            cmd::RAMWR
        } else {
            self.next_row = y + h;
            if y == 0 {
                cmd::RAMWR
            } else {
                cmd::RAMWRC
            }
        };
        match self.bus.begin_quad(c.pixel_op, ramwr).await {
            Ok(()) => Ok(()),
            Err(e) => self.close(Error::Bus(e)).await,
        }
    }

    /// Pixel bytes after [`Self::begin_pixels`]. On an error CS is raised.
    pub async fn pixels(&mut self, bytes: &[u8]) -> Result<(), Error<B::Error>> {
        match self.bus.write_quad(bytes).await {
            Ok(()) => Ok(()),
            Err(e) => self.close(Error::Bus(e)).await,
        }
    }

    /// The end of the pixels: CS high.
    pub async fn end_pixels(&mut self) -> Result<(), Error<B::Error>> {
        self.bus.end().await.map_err(Error::Bus)
    }

    /// Raise CS after an error; the first error wins.
    async fn close(&mut self, e: Error<B::Error>) -> Result<(), Error<B::Error>> {
        let _ = self.bus.end().await;
        Err(e)
    }
}

/// CASET / RASET parameters: first and last address, big-endian.
fn span(start: u16, len: u16) -> [u8; 4] {
    let [sh, sl] = start.to_be_bytes();
    let [eh, el] = (start + len - 1).to_be_bytes();
    [sh, sl, eh, el]
}

/// `start..start+len` widened to multiples of `align` in RAM addresses (`offset` added),
/// clipped to `0..size`; returns the panel's first and end coordinate.
fn widen(start: u16, len: u16, offset: u16, align: u16, size: u16) -> (u16, u16) {
    let s = (start + offset) / align * align;
    let e = (start + len + offset).div_ceil(align) * align;
    (s.saturating_sub(offset), e.saturating_sub(offset).min(size))
}
