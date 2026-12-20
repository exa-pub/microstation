//! Solomon Systech SSD1306 and Sino Wealth SH1106: monochrome OLED controllers on I2C with a
//! page-addressed RAM (eight rows a byte, the least significant bit on top).
//!
//! Every I2C message starts with a control byte: 00h, the rest are commands; 40h, the rest are
//! RAM data (SSD1306 datasheet §8.1.5.2). The driver writes in page addressing, the one mode both
//! chips have: B0h + page, the column (00h + low nibble, 10h + high nibble), then the data, the
//! column moving one a byte.
//!
//! The chips differ in a few commands:
//! - SSD1306: 128-column RAM; the internal charge pump (8Dh 14h) must be on for the glass to
//!   light. The set-up is esp-idf's `panel_ssd1306_init` (`esp_lcd_panel_ssd1306.c` L154-173,
//!   which xiaozhi's OLED boards run), in page addressing instead of horizontal.
//! - SH1106: 132-column RAM, a 128-wide glass at column 2 (the panel's `x_offset`), DC-DC on with
//!   ADh 8Bh; 20h..22h are not its commands. The set-up is Arduino_GFX's `Arduino_SH1106::begin`
//!   (e787ef3, L34-49) without its 20h 10h (an SSD1306 command).
//!
//! What differs between boards is data, a [`Panel`]; [`sequence`] turns it into the set-up at
//! compile time.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::i2c::Operation;
use embedded_hal_async::i2c::I2c;

/// The address with SA0 low (0x3D with SA0 high).
pub const ADDR: u8 = 0x3C;

/// The control byte before commands.
pub const CONTROL_COMMANDS: u8 = 0x00;
/// The control byte before RAM data.
pub const CONTROL_DATA: u8 = 0x40;

/// Commands.
pub mod cmd {
    pub const DISPLAY_OFF: u8 = 0xAE;
    pub const DISPLAY_ON: u8 = 0xAF;
    pub const CONTRAST: u8 = 0x81;
    /// A6h normal, A7h inverse.
    pub const NORMAL: u8 = 0xA6;
    /// Show the RAM (A5h would light every pixel).
    pub const RESUME_RAM: u8 = 0xA4;
    /// A0h, A1h with the segment remap.
    pub const SEG_REMAP: u8 = 0xA0;
    /// C0h, C8h scanning from the last COM line.
    pub const COM_SCAN: u8 = 0xC0;
    pub const MULTIPLEX: u8 = 0xA8;
    pub const DISPLAY_OFFSET: u8 = 0xD3;
    /// 40h + the first RAM row shown.
    pub const START_LINE: u8 = 0x40;
    pub const COM_PINS: u8 = 0xDA;
    pub const CLOCK_DIV: u8 = 0xD5;
    pub const PRECHARGE: u8 = 0xD9;
    pub const VCOMH: u8 = 0xDB;
    /// SSD1306: 8Dh 14h, charge pump on.
    pub const CHARGE_PUMP: u8 = 0x8D;
    /// SSD1306: 20h 02h, page addressing.
    pub const ADDRESS_MODE: u8 = 0x20;
    /// SH1106: ADh 8Bh, DC-DC on.
    pub const DCDC: u8 = 0xAD;
    /// SH1106: pump voltage 9 V.
    pub const PUMP_9V: u8 = 0x33;
    /// B0h + page.
    pub const PAGE: u8 = 0xB0;
    /// 00h + the column's low nibble.
    pub const COLUMN_LOW: u8 = 0x00;
    /// 10h + the column's high nibble.
    pub const COLUMN_HIGH: u8 = 0x10;
}

/// Which controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    Ssd1306,
    Sh1106,
}

impl Chip {
    /// RAM columns.
    pub const fn ram_width(self) -> u16 {
        match self {
            Chip::Ssd1306 => 128,
            Chip::Sh1106 => 132,
        }
    }
}

/// The glass in front of the controller, as the board has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panel {
    pub chip: Chip,
    /// The glass's columns (segments) and rows (COM lines), as the controller drives them.
    pub width: u16,
    pub height: u16,
    /// The RAM column of the glass's first column (2 for a 128-wide glass on an SH1106).
    pub x_offset: u16,
    /// Segment remap (A1h): the RAM's first column drives the last segment.
    pub mirror_x: bool,
    /// COM scan from the last line (C8h).
    pub mirror_y: bool,
    /// The picture is the glass turned a quarter: its x runs down the glass's rows. Done in
    /// software, the chips have no such mode.
    pub swap_xy: bool,
    /// Contrast (81h) after the set-up.
    pub contrast: u8,
    /// Inverse display (A7h): a 0 bit lights.
    pub invert: bool,
}

impl Panel {
    /// The picture's width and height (after the quarter turn).
    pub const fn size(&self) -> (u16, u16) {
        if self.swap_xy {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    /// Bytes a row of the 1-bit framebuffer [`Oled::flush`] takes.
    pub const fn stride(&self) -> usize {
        (self.size().0 as usize).div_ceil(8)
    }

    /// Bytes of that framebuffer.
    pub const fn framebuffer_len(&self) -> usize {
        self.stride() * self.size().1 as usize
    }

    /// COM pins configuration (DAh) as esp-idf chooses it: alternative for 64 lines,
    /// sequential otherwise (L157-159).
    const fn com_pins(&self) -> u8 {
        if self.height == 64 {
            0x12
        } else {
            0x02
        }
    }
}

/// The length of a chip's set-up [`sequence`].
pub const fn sequence_len(chip: Chip) -> usize {
    match chip {
        Chip::Ssd1306 => 18,
        Chip::Sh1106 => 23,
    }
}

/// The set-up of `panel`'s controller, as command bytes (`N` = [`sequence_len`]), built at
/// compile time. The display stays off; [`Oled::display_on`] after the first picture.
#[rustfmt::skip]
pub const fn sequence<const N: usize>(panel: &Panel) -> [u8; N] {
    use cmd::*;
    let mux = (panel.height - 1) as u8;
    let seg = SEG_REMAP | panel.mirror_x as u8;
    let com = COM_SCAN | (panel.mirror_y as u8) << 3;
    let inv = NORMAL | panel.invert as u8;
    let s: &[u8] = match panel.chip {
        Chip::Ssd1306 => &[
            MULTIPLEX, mux,
            COM_PINS, panel.com_pins(),
            DISPLAY_OFF,
            ADDRESS_MODE, 0x02,
            CHARGE_PUMP, 0x14,
            seg,
            com,
            CONTRAST, panel.contrast,
            DISPLAY_OFFSET, 0x00,
            START_LINE,
            RESUME_RAM,
            inv,
        ],
        Chip::Sh1106 => &[
            DISPLAY_OFF,
            CLOCK_DIV, 0x80,
            MULTIPLEX, mux,
            DISPLAY_OFFSET, 0x00,
            START_LINE,
            DCDC, 0x8B,
            seg,
            com,
            COM_PINS, panel.com_pins(),
            CONTRAST, panel.contrast,
            PRECHARGE, 0x1F,
            VCOMH, 0x40,
            PUMP_9V,
            inv,
            RESUME_RAM,
        ],
    };
    assert!(s.len() == N, "N must be sequence_len(chip)");
    let mut out = [0u8; N];
    let mut i = 0;
    while i < N {
        out[i] = s[i];
        i += 1;
    }
    out
}

/// A failure of the bus, or a framebuffer of the wrong length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    I2c(E),
    Framebuffer,
}

/// The controller on its I2C bus.
pub struct Oled<I2C> {
    i2c: I2C,
    addr: u8,
    panel: Panel,
}

impl<I2C: I2c> Oled<I2C> {
    pub const fn new(i2c: I2C, addr: u8, panel: &Panel) -> Self {
        Self {
            i2c,
            addr,
            panel: *panel,
        }
    }

    pub fn release(self) -> I2C {
        self.i2c
    }

    /// Commands with their parameters, in one message.
    pub async fn commands(&mut self, bytes: &[u8]) -> Result<(), Error<I2C::Error>> {
        self.message(CONTROL_COMMANDS, bytes).await
    }

    /// Send the set-up ([`sequence`]).
    pub async fn init(&mut self, seq: &[u8]) -> Result<(), Error<I2C::Error>> {
        self.commands(seq).await
    }

    pub async fn display_on(&mut self) -> Result<(), Error<I2C::Error>> {
        self.commands(&[cmd::DISPLAY_ON]).await
    }

    /// Display off: the controller's sleep (the RAM is kept).
    pub async fn display_off(&mut self) -> Result<(), Error<I2C::Error>> {
        self.commands(&[cmd::DISPLAY_OFF]).await
    }

    pub async fn set_contrast(&mut self, contrast: u8) -> Result<(), Error<I2C::Error>> {
        self.commands(&[cmd::CONTRAST, contrast]).await
    }

    pub async fn set_invert(&mut self, invert: bool) -> Result<(), Error<I2C::Error>> {
        self.commands(&[cmd::NORMAL | invert as u8]).await
    }

    /// Every page of the glass's columns to 0.
    pub async fn clear(&mut self) -> Result<(), Error<I2C::Error>> {
        let zeros = [0u8; 132];
        let w = self.panel.width as usize;
        for page in 0..self.panel.height.div_ceil(8) as u8 {
            self.page(page, self.panel.x_offset).await?;
            self.message(CONTROL_DATA, &zeros[..w]).await?;
        }
        Ok(())
    }

    /// Bring the area `x, y, w, h` of the picture (clipped to it) to the glass: every page it
    /// touches, over the columns it covers. `fb` is the whole picture, 1 bit a pixel, rows of
    /// [`Panel::stride`] bytes, the leftmost pixel in the most significant bit, 1 = lit.
    pub async fn flush(
        &mut self,
        fb: &[u8],
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    ) -> Result<(), Error<I2C::Error>> {
        let p = self.panel;
        if fb.len() != p.framebuffer_len() {
            return Err(Error::Framebuffer);
        }
        let (pw, ph) = p.size();
        let (x1, y1) = ((x + w).min(pw), (y + h).min(ph));
        if x >= x1 || y >= y1 {
            return Ok(());
        }
        // the area on the glass: columns c0..c1, rows r0..r1 (exclusive ends)
        let (c0, c1, r0, r1) = if p.swap_xy {
            (y, y1, x, x1)
        } else {
            (x, x1, y, y1)
        };
        let stride = p.stride();
        let lit = |c: u16, r: u16| {
            let (x, y) = if p.swap_xy { (r, c) } else { (c, r) };
            fb[y as usize * stride + x as usize / 8] & (0x80 >> (x % 8)) != 0
        };
        let mut buf = [0u8; 132];
        for page in r0 / 8..r1.div_ceil(8) {
            for (i, c) in (c0..c1).enumerate() {
                let mut b = 0u8;
                for bit in 0..8 {
                    let r = page * 8 + bit;
                    if r < p.height && lit(c, r) {
                        b |= 1 << bit;
                    }
                }
                buf[i] = b;
            }
            self.page(page as u8, c0 + p.x_offset).await?;
            self.message(CONTROL_DATA, &buf[..(c1 - c0) as usize])
                .await?;
        }
        Ok(())
    }

    /// Put the RAM pointer on `page`, column `col`.
    async fn page(&mut self, page: u8, col: u16) -> Result<(), Error<I2C::Error>> {
        let col = col as u8;
        self.commands(&[
            cmd::PAGE | page,
            cmd::COLUMN_LOW | (col & 0x0F),
            cmd::COLUMN_HIGH | (col >> 4),
        ])
        .await
    }

    /// The control byte and `bytes` in one message.
    async fn message(&mut self, control: u8, bytes: &[u8]) -> Result<(), Error<I2C::Error>> {
        self.i2c
            .transaction(
                self.addr,
                &mut [Operation::Write(&[control]), Operation::Write(bytes)],
            )
            .await
            .map_err(Error::I2c)
    }
}
