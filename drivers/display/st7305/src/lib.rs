//! Sitronix ST7305: a reflective monochrome LCD controller on a 4-wire SPI bus (CS, D/C: low =
//! command, high = data), as on Waveshare's ESP32-S3-RLCD-4.2.
//!
//! The RAM holds one bit a pixel. A byte is a block four source lines wide and two gate lines
//! tall, bit `7 - (2 * (source % 4) + gate % 2)`; three bytes make a column unit (12 sources),
//! which CASET counts, and two gate lines a row unit, which RASET counts (one byte each). RAMWR
//! fills the window row unit by row unit (xiaozhi 2aadcea,
//! `boards/waveshare/esp32-s3-rlcd-4.2/custom_lcd_display.cc` L127-166, L313-336).
//!
//! The 4.2" glass is 300 sources × 400 gates at column unit 12h, mounted a quarter turn: the
//! landscape picture's x runs along the gates, its y up the sources (the vendor's landscape
//! table: source = 299 - y, gate = x). What differs between glasses is data, a [`Panel`];
//! [`sequence`] adds it to the vendor's set-up at compile time.
//!
//! The vendor code does not name the chip; ST7305 is m5emu's (and the board's community's)
//! reading. A set bit is white with INVON, which the vendor sends.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::spi::SpiBus;

/// The commands the driver sends itself.
pub mod cmd {
    pub const SLPIN: u8 = 0x10;
    pub const SLPOUT: u8 = 0x11;
    pub const INVOFF: u8 = 0x20;
    pub const INVON: u8 = 0x21;
    pub const DISPOFF: u8 = 0x28;
    pub const DISPON: u8 = 0x29;
    /// Column address set, in column units (12 sources).
    pub const CASET: u8 = 0x2A;
    /// Row address set, in row units (2 gates).
    pub const RASET: u8 = 0x2B;
    pub const RAMWR: u8 = 0x2C;
}

/// Sources a column unit covers.
pub const UNIT_SOURCES: u16 = 12;
/// Gates a row unit covers.
pub const UNIT_GATES: u16 = 2;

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

const fn c(cmd: u8, data: &'static [u8]) -> Cmd {
    Cmd::new(cmd, data)
}

/// The vendor's set-up (`RLCD_Init`, `custom_lcd_display.cc` L197-311) in its order, without
/// INVON (the panel's `invert`), the full-glass window (the driver sets one per write), TEON
/// (no board reads the TE line) and DISPON ([`St7305::display_on`]).
pub const INIT: &[Cmd] = &[
    c(0xD6, &[0x17, 0x02]),             // NVM load control
    c(0xD1, &[0x01]),                   // booster enable
    c(0xC0, &[0x11, 0x04]),             // gate voltage
    c(0xC1, &[0x69, 0x69, 0x69, 0x69]), // VSHP
    c(0xC2, &[0x19, 0x19, 0x19, 0x19]), // VSLP
    c(0xC4, &[0x4B, 0x4B, 0x4B, 0x4B]), // VSHN
    c(0xC5, &[0x19, 0x19, 0x19, 0x19]), // VSLN
    c(0xD8, &[0x80, 0xE9]),             // OSC
    c(0xB2, &[0x02]),                   // frame rate
    c(
        0xB3,
        &[0xE5, 0xF6, 0x05, 0x46, 0x77, 0x77, 0x77, 0x77, 0x76, 0x45],
    ), // update period, high power
    c(0xB4, &[0x05, 0x46, 0x77, 0x77, 0x77, 0x77, 0x76, 0x45]), // update period, low power
    c(0x62, &[0x32, 0x03, 0x1F]),       // gate timing
    c(0xB7, &[0x13]),                   // source EQ
    c(0xB0, &[0x64]),                   // gate line setting
    Cmd::wait(cmd::SLPOUT, &[], 200),
    c(0xC9, &[0x00]), // source voltage select
    c(0x36, &[0x48]), // MADCTL as the vendor has it
    c(0x3A, &[0x11]), // data format
    c(0xB9, &[0x20]), // gamma mode: mono
    c(0xB8, &[0x29]), // panel setting
    c(0xD0, &[0xFF]), // auto power down
    c(0x38, &[]),     // high power mode
];

/// The length of the set-up [`sequence`].
pub const SEQUENCE_LEN: usize = INIT.len() + 1;

/// The whole set-up for `panel`, built at compile time: [`INIT`], then INVON or INVOFF.
pub const fn sequence(panel: &Panel) -> [Cmd; SEQUENCE_LEN] {
    let mut out = [Cmd::new(0, &[]); SEQUENCE_LEN];
    let mut i = 0;
    while i < INIT.len() {
        out[i] = INIT[i];
        i += 1;
    }
    out[i] = Cmd::new(
        if panel.invert {
            cmd::INVON
        } else {
            cmd::INVOFF
        },
        &[],
    );
    out
}

/// The glass in front of the controller, as the board has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panel {
    /// The picture as the caller addresses it, pixels.
    pub width: u16,
    pub height: u16,
    /// The glass's first column unit (12 sources) and row unit (2 gates) in the RAM.
    pub col_offset: u8,
    pub row_offset: u8,
    /// The picture's x runs along the gates (and y along the sources), after the mirrors.
    pub swap_xy: bool,
    /// The picture's x, y counted from its far edge before the swap.
    pub mirror_x: bool,
    pub mirror_y: bool,
    /// INVON: a set bit is white (the vendor's). Off, a set bit is black.
    pub invert: bool,
}

impl Panel {
    /// Bytes a row of the 1-bit framebuffer [`St7305::flush`] takes.
    pub const fn stride(&self) -> usize {
        (self.width as usize).div_ceil(8)
    }

    pub const fn framebuffer_len(&self) -> usize {
        self.stride() * self.height as usize
    }

    /// The glass's gate and source lines.
    const fn glass_size(&self) -> (u16, u16) {
        if self.swap_xy {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        }
    }

    /// The picture position (x, y) of a glass pixel (gate, source).
    const fn picture_of(&self, gate: u16, source: u16) -> (u16, u16) {
        let (x, y) = if self.swap_xy {
            (gate, source)
        } else {
            (source, gate)
        };
        (
            if self.mirror_x { self.width - 1 - x } else { x },
            if self.mirror_y {
                self.height - 1 - y
            } else {
                y
            },
        )
    }

    /// The glass position (gate, source) of a picture pixel.
    const fn glass_of(&self, x: u16, y: u16) -> (u16, u16) {
        let x = if self.mirror_x { self.width - 1 - x } else { x };
        let y = if self.mirror_y {
            self.height - 1 - y
        } else {
            y
        };
        if self.swap_xy {
            (x, y)
        } else {
            (y, x)
        }
    }

    /// Row unit `ru` of the RAM from column unit `cu` on, out of the picture `fb`. Units past the
    /// glass's edge are white.
    fn pack(&self, fb: &[u8], ru: u16, cu: u16, out: &mut [u8]) {
        let (gates, sources) = self.glass_size();
        let (gate, mut source) = (ru * UNIT_GATES, cu * UNIT_SOURCES);
        // Along a gate line the picture is walked at one step: where the next pixel is, in bits,
        // for each of the two gates.
        let stride = 8 * self.stride() as i32;
        let step = match (self.swap_xy, self.mirror_x, self.mirror_y) {
            (false, false, _) => 1,
            (false, true, _) => -1,
            (true, _, false) => stride,
            (true, _, true) => -stride,
        };
        let mut at = [gate, gate + 1].map(|g| {
            if g >= gates || source >= sources {
                return 0;
            }
            let (x, y) = self.picture_of(g, source);
            y as i32 * stride + x as i32
        });
        let flip = if self.invert { 0 } else { 0xFF };
        // The gates are two columns of the picture side by side in a byte of it: whole blocks of
        // four rows, as long as they are on the glass.
        let mut out = out.iter_mut();
        if self.swap_xy && !self.mirror_x && gate + 1 < gates {
            let (rows, shift) = (step / 8, 6 - (at[0] & 7));
            let whole = (sources.saturating_sub(source) / 4) as usize;
            let mut from = at[0] >> 3;
            for byte in out.by_ref().take(whole) {
                let mut b = 0u8;
                for _ in 0..4 {
                    b = b << 2 | (fb[from as usize] >> shift) & 3;
                    from += rows;
                }
                *byte = b ^ flip;
                source += 4;
                at = at.map(|a| a + 4 * step);
            }
        }
        for byte in out {
            let mut b = 0u8;
            for _ in 0..4 {
                for (g, at) in (gate..).zip(&mut at) {
                    let white = g >= gates
                        || source >= sources
                        || fb[(*at >> 3) as usize] & (0x80 >> (*at & 7)) != 0;
                    b = b << 1 | white as u8;
                    *at += step;
                }
                source += 1;
            }
            *byte = b ^ flip;
        }
    }
}

/// An RGB565 pixel is white: light, by its luminance.
pub fn white(p: u16) -> bool {
    let (r, g, b) = (
        (p >> 11) as u32 * 8,
        ((p >> 5) & 0x3F) as u32 * 4,
        (p & 0x1F) as u32 * 8,
    );
    (77 * r + 150 * g + 29 * b) >> 8 >= 128
}

/// Pixels of a row (RGB565 as big-endian words) as bits from pixel `x` of the picture's row
/// `bits` on, 1 = [`white`]. (A whole screen goes through here beside the audio, most of it
/// plain: docs/decisions/ui-frames.md.)
#[inline(never)]
pub fn pack_row(px: &[u16], bits: &mut [u8], x: usize) {
    let on = |v: u16| match v {
        0 => false,
        0xFFFF => true,
        v => white(u16::from_be(v)),
    };
    // up to a whole byte, whole bytes, the rest
    let (head, px) = px.split_at((x.wrapping_neg() % 8).min(px.len()));
    let (eights, tail) = px.as_chunks::<8>();
    let one = |bits: &mut [u8], x: usize, v: u16| {
        let mask = 0x80u8 >> (x % 8);
        if on(v) {
            bits[x / 8] |= mask;
        } else {
            bits[x / 8] &= !mask;
        }
    };
    for (i, &v) in head.iter().enumerate() {
        one(bits, x + i, v);
    }
    let x = x + head.len();
    for (byte, eight) in bits[x / 8..].iter_mut().zip(eights) {
        let any = eight.iter().fold(0, |a, v| a | v);
        let all = eight.iter().fold(0xFFFF, |a, v| a & v);
        *byte = if any == 0 {
            0
        } else if all == 0xFFFF {
            0xFF
        } else {
            eight.iter().fold(0, |b, &v| b << 1 | on(v) as u8)
        };
    }
    let x = x + 8 * eights.len();
    for (i, &v) in tail.iter().enumerate() {
        one(bits, x + i, v);
    }
}

/// A failure of the bus or a pin, or a framebuffer of the wrong length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Spi(E),
    Pin,
    Framebuffer,
}

/// Column units a row unit of one write can take: the RAM's 64.
const MAX_UNITS: usize = 64;

/// The controller on its bus, with its chip-select and data/command pins.
pub struct St7305<SPI, CS, DC> {
    spi: SPI,
    cs: CS,
    dc: DC,
    panel: Panel,
}

impl<SPI: SpiBus<u8>, CS: OutputPin, DC: OutputPin> St7305<SPI, CS, DC> {
    pub const fn new(spi: SPI, cs: CS, dc: DC, panel: &Panel) -> Self {
        Self {
            spi,
            cs,
            dc,
            panel: *panel,
        }
    }

    pub fn release(self) -> (SPI, CS, DC) {
        (self.spi, self.cs, self.dc)
    }

    /// One command in one chip select: the command byte with D/C low, then its parameters.
    pub async fn command(&mut self, cmd: u8, data: &[u8]) -> Result<(), Error<SPI::Error>> {
        let r = async {
            self.start(cmd).await?;
            if !data.is_empty() {
                self.spi.write(data).await.map_err(Error::Spi)?;
            }
            self.spi.flush().await.map_err(Error::Spi)
        }
        .await;
        self.close(r)
    }

    /// Send a set-up [`sequence`], each command then its wait (after the hardware reset). The
    /// display stays off until [`Self::display_on`].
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

    /// Bring the area `x, y, w, h` of the picture (clipped to it) to the glass, widened to whole
    /// units. `fb` is the whole picture, 1 bit a pixel, rows of [`Panel::stride`] bytes, the
    /// leftmost pixel in the most significant bit, 1 = white.
    pub async fn flush(
        &mut self,
        fb: &[u8],
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    ) -> Result<(), Error<SPI::Error>> {
        let p = self.panel;
        if fb.len() != p.framebuffer_len() {
            return Err(Error::Framebuffer);
        }
        let (x1, y1) = ((x + w).min(p.width), (y + h).min(p.height));
        if x >= x1 || y >= y1 {
            return Ok(());
        }
        let (ga, sa) = p.glass_of(x, y);
        let (gb, sb) = p.glass_of(x1 - 1, y1 - 1);
        let (ru0, ru1) = (ga.min(gb) / UNIT_GATES, ga.max(gb) / UNIT_GATES);
        let (cu0, cu1) = (sa.min(sb) / UNIT_SOURCES, sa.max(sb) / UNIT_SOURCES);
        self.command(
            cmd::CASET,
            &[p.col_offset + cu0 as u8, p.col_offset + cu1 as u8],
        )
        .await?;
        self.command(
            cmd::RASET,
            &[p.row_offset + ru0 as u8, p.row_offset + ru1 as u8],
        )
        .await?;
        let r = self.start(cmd::RAMWR).await;
        if r.is_err() {
            return self.close(r);
        }
        let mut row = [0u8; 3 * MAX_UNITS];
        let n = 3 * (cu1 - cu0 + 1) as usize;
        for ru in ru0..=ru1 {
            p.pack(fb, ru, cu0, &mut row[..n]);
            if let Err(e) = self.spi.write(&row[..n]).await {
                return self.close(Err(Error::Spi(e)));
            }
        }
        let r = self.spi.flush().await.map_err(Error::Spi);
        self.close(r)
    }

    /// CS low, D/C low, the command byte, D/C high.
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
