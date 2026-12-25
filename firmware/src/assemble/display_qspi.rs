//! A MIPI-DCS panel on quad SPI with DMA (`dcs-qspi`: ST77916, CO5300, SH8601, SPD2010,
//! AXS15231B, ST77922; the controller, its table and the glass from the descriptor), and the
//! crash screen.
//!
//! The bus is the SPI peripheral in half-duplex mode with a GPIO chip select (`QBus`): commands
//! and their parameters on one line, the pixels' header (opcode and address) on one line in
//! front of the first chunk, then every chunk on four lines while CS stays low. A glass that
//! RDDID tells gets its own table (`desc::PANEL_RDDID`), read at a slow clock first.
//!
//! With an AMOLED's brightness (`board_backlight = "panel"`, WRDISBV) the controller sits in a
//! lock (internal RAM) that a flush holds from its first window to its last pixel: the
//! station's power code on the other core sends it between two frames. Windows are widened to what the
//! controller takes from the framebuffer, which always holds the whole picture; the AXS15231B
//! (no RASET on this bus) gets the rows from 0 down to the lowest dirty one, full width.
#[cfg(not(shared))]
use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering::Relaxed;

use dcs_qspi::{Cmd, DcsQspi, QspiBus};
#[cfg(board_backlight = "panel")]
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, mutex::Mutex};
use embassy_time::{Duration, Instant};
use esp_hal::{
    Async,
    gpio::{Level, Output, OutputConfig},
    spi::{
        Mode,
        master::{Address, Command, Config, DataMode, Spi, SpiDma},
    },
    time::Rate,
};
use station::platform::{Display, Rect};

use crate::fb::FrameBuf;

use super::{
    FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL,
    desc::{self, board},
    h,
    table::{Desc, Qspi, Screen},
    w,
};

#[cfg(not(shared))]
pub type Panel = Lcd;

/// The panel: its controller, set-up tables and glass.
#[inline(always)]
const fn qspi_of(d: &'static Desc) -> &'static Qspi {
    match &d.screen {
        Screen::Qspi(q) => q,
        #[cfg(shared)]
        #[allow(unreachable_patterns)] // (an image of such panels only)
        _ => panic!("no quad SPI panel"),
    }
}
#[inline(always)]
fn qspi() -> &'static Qspi {
    qspi_of(board())
}

/// The set-up by the controller's table, and by the one of the glass RDDID tells: built at
/// compile time where the board is known then.
#[cfg(not(shared))]
const Q: &Qspi = qspi_of(&desc::BOARD);
#[cfg(not(shared))]
const ALT_TABLE: &[Cmd] = match Q.rddid {
    Some((_, t)) => t,
    None => &[],
};
#[cfg(not(shared))]
static SETUP: [Cmd; dcs_qspi::sequence_len(Q.table)] = setup_of(Q.table);
#[cfg(not(shared))]
static SETUP_ALT: [Cmd; dcs_qspi::sequence_len(ALT_TABLE)] = setup_of(ALT_TABLE);
#[cfg(not(shared))]
const fn setup_of<const N: usize>(table: &[Cmd]) -> [Cmd; N] {
    let mut out = [Cmd::new(0, &[]); N];
    dcs_qspi::write_sequence(&Q.chip, table, &Q.panel, &mut out);
    out
}

/// SPI DMA bounce buffer (internal RAM): the framebuffer in PSRAM goes through it.
const LCD_BOUNCE: usize = 2 * 4092;
/// RDDID's clock (xiaozhi reads it slowly before the fast one).
const ID_HZ: u32 = 3_000_000;

/// The buffer: a static, or in a shared image from the internal heap (its other panels have
/// buffers of their own instead).
#[cfg(not(shared))]
macro_rules! bounce {
    () => {
        esp_hal::dma_tx_buffer!(LCD_BOUNCE).unwrap()
    };
}
#[cfg(shared)]
macro_rules! bounce {
    () => {{
        let (descriptors, buffer) = crate::mem::dma_buffer(LCD_BOUNCE, 4092);
        esp_hal::dma::DmaTxBuf::new(descriptors, buffer).unwrap()
    }};
}

/// The panel on its quad SPI bus with DMA, set up and black. It must be out of reset and
/// supplied (the power-up sequence).
#[cfg(shared)]
pub(super) async fn init(dma: desc::ScreenDma) -> Lcd {
    #[allow(irrefutable_let_patterns)] // (an image of such panels only)
    let super::table::ScreenWires::Qspi { port, sclk, data, cs } = *desc::screen_wires() else {
        panic!("no quad SPI panel");
    };
    start(desc::spi(port), dma, desc::pin(sclk), data.map(desc::pin), desc::pin(cs)).await
}

#[cfg(not(shared))]
pub(super) use start as init;

#[inline(always)]
pub(super) async fn start(
    spi: impl esp_hal::spi::master::Instance + 'static,
    dma: desc::ScreenDma,
    sck: impl esp_hal::gpio::OutputPin + 'static,
    sio: [esp_hal::gpio::AnyPin<'static>; 4],
    cs: impl esp_hal::gpio::OutputPin + 'static,
) -> Lcd {
    let (dma_rx, dma_tx) = (
        esp_hal::dma_rx_buffer!(32).unwrap(),
        bounce!(),
    );
    let [d0, d1, d2, d3] = sio;
    let spi = Spi::new(
        spi,
        Config::default()
            .with_frequency(Rate::from_hz(ID_HZ))
            .with_mode(Mode::_0),
    )
    .unwrap()
    .with_sck(sck)
    .with_sio0(d0)
    .with_sio1(d1)
    .with_sio2(d2)
    .with_sio3(d3)
    .with_dma(dma)
    .with_buffers(dma_rx, dma_tx)
    .into_async();
    let cs = Output::new(cs, Level::High, OutputConfig::default());
    let bus = QBus {
        spi,
        cs,
        header: None,
    };
    // the glass's table (by RDDID where the board has two), then the bus's clock
    let mut delay = embassy_time::Delay;
    let mut drv = DcsQspi::new(bus, &qspi().chip, &qspi().panel);
    if qspi().soft_reset {
        let _ = drv.soft_reset(&mut delay).await;
    }
    let mut alt = false;
    if let Some((want, _)) = qspi().rddid {
        let mut id = [0u8; 4];
        let _ = drv.read(dcs_qspi::cmd::RDDID, &mut id).await;
        alt = id == want;
        log::info!(
            "lcd: RDDID {id:02x?}: the {} table",
            if alt { "glass's own" } else { "first" }
        );
    }
    #[cfg(not(shared))]
    let setup: &'static [Cmd] = if alt { &SETUP_ALT } else { &SETUP };
    #[cfg(shared)]
    let setup = {
        let table = match qspi().rddid {
            Some((_, table)) if alt => table,
            _ => qspi().table,
        };
        let mut out = alloc::vec![Cmd::new(0, &[]); dcs_qspi::sequence_len(table)];
        dcs_qspi::write_sequence(&qspi().chip, table, &qspi().panel, &mut out);
        out
    };
    #[cfg(shared)]
    let setup = &setup[..];
    let mut bus = drv.release();
    let _ = bus.spi.apply_config(
        &Config::default()
            .with_frequency(Rate::from_hz(qspi().hz))
            .with_mode(Mode::_0),
    );
    let mut drv = DcsQspi::new(bus, &qspi().chip, &qspi().panel);
    let _ = drv.init(setup, &mut delay).await;
    let fb = FrameBuf::new(w(), h());
    // black before the panel is switched on (an AMOLED shows its RAM at once)
    send(&mut drv, &fb, 0, 0, w(), h()).await;
    let _ = drv.display_on().await;
    Lcd {
        #[cfg(board_backlight = "panel")]
        drv: Ctl(crate::mk_static!(Shared, Mutex::new(drv))),
        #[cfg(not(board_backlight = "panel"))]
        drv: Ctl(drv),
        fb,
    }
}

/// The controller, locked by a flush or a command between frames.
#[cfg(board_backlight = "panel")]
type Shared = Mutex<CriticalSectionRawMutex, DcsQspi<QBus>>;

/// The controller: shared with the power code, or the display's own.
#[cfg(board_backlight = "panel")]
struct Ctl(&'static Shared);
#[cfg(not(board_backlight = "panel"))]
struct Ctl(DcsQspi<QBus>);

impl Ctl {
    #[cfg(board_backlight = "panel")]
    async fn get(
        &mut self,
    ) -> embassy_sync::mutex::MutexGuard<'static, CriticalSectionRawMutex, DcsQspi<QBus>> {
        self.0.lock().await
    }
    #[cfg(not(board_backlight = "panel"))]
    async fn get(&mut self) -> &mut DcsQspi<QBus> {
        &mut self.0
    }
}

pub struct Lcd {
    drv: Ctl,
    fb: FrameBuf,
}

/// The panel's own brightness (an AMOLED's WRDISBV, 0..=255): a command between two frames.
#[cfg(board_backlight = "panel")]
pub struct Brightness(&'static Shared);

/// WRDISBV's parameter, every value, in flash. The PRO core's app task, which sets the
/// brightness, runs in PSRAM; esp-hal's SPI DMA puts its descriptors on the caller's stack for a
/// buffer in RAM, but copies one in flash into its own internal buffer (descriptors included).
#[cfg(board_backlight = "panel")]
static LEVELS: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = i as u8;
        i += 1;
    }
    t
};

#[cfg(board_backlight = "panel")]
impl Brightness {
    /// 0..=100 % of the luminance; 0 is dark (the screen off).
    pub async fn set(&self, percent: u8) {
        let level = usize::from(percent.min(100)) * 255 / 100;
        let _ = self
            .0
            .lock()
            .await
            .command(dcs_qspi::cmd::WRDISBV, &LEVELS[level..=level])
            .await;
    }
}

/// The quad SPI bus: half-duplex transfers, CS a GPIO held low across the pixels' chunks.
struct QBus {
    spi: SpiDma<'static, Async>,
    cs: Output<'static>,
    /// `begin_quad`'s opcode and command, sent in front of the first chunk.
    header: Option<(u8, u8)>,
}

impl QBus {
    /// One half-duplex write with a deadline (see `display_dcs`'s `LcdSpi`: a lost completion
    /// must not park the UI).
    async fn send(&mut self, mode: DataMode, cmd: Command, addr: Address, data: &[u8]) {
        #[cfg(feature = "bringup")]
        LCD_XFERS.fetch_add(1, Relaxed);
        let sent = embassy_time::with_timeout(
            Duration::from_millis(100),
            self.spi.half_duplex_write_async(mode, cmd, addr, 0, data),
        )
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            LCD_LOST.fetch_add(1, Relaxed);
        }
    }

    /// The opcode and the command as the header of an access.
    fn header(op: u8, cmd: u8, quad: bool) -> (Command, Address) {
        let mode = if quad {
            DataMode::Quad
        } else {
            DataMode::Single
        };
        (
            Command::_8Bit(op as u16, DataMode::Single),
            Address::_24Bit((cmd as u32) << 8, mode),
        )
    }

    /// The pending header with the first chunk (or alone).
    async fn send_quad(&mut self, data: &[u8]) {
        let (c, a) = match self.header.take() {
            Some((op, cmd)) => Self::header(op, cmd, op == dcs_qspi::op::PIXELS_QUAD_ADDRESS),
            None => (Command::None, Address::None),
        };
        self.send(DataMode::Quad, c, a, data).await;
    }
}

impl QspiBus for QBus {
    type Error = core::convert::Infallible;

    async fn write(&mut self, op: u8, cmd: u8, data: &[u8]) -> Result<(), Self::Error> {
        let (c, a) = Self::header(op, cmd, false);
        self.cs.set_low();
        self.send(DataMode::Single, c, a, data).await;
        self.cs.set_high();
        Ok(())
    }

    async fn read(&mut self, op: u8, cmd: u8, buf: &mut [u8]) -> Result<(), Self::Error> {
        let (c, a) = Self::header(op, cmd, false);
        self.cs.set_low();
        let _ = embassy_time::with_timeout(
            Duration::from_millis(100),
            self.spi
                .half_duplex_read_async(DataMode::Single, c, a, 0, buf),
        )
        .await;
        self.cs.set_high();
        Ok(())
    }

    async fn begin_quad(&mut self, op: u8, cmd: u8) -> Result<(), Self::Error> {
        self.cs.set_low();
        self.header = Some((op, cmd));
        Ok(())
    }

    async fn write_quad(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        for chunk in data.chunks(LCD_BOUNCE) {
            self.send_quad(chunk).await;
        }
        Ok(())
    }

    async fn end(&mut self) -> Result<(), Self::Error> {
        if self.header.is_some() {
            self.send_quad(&[]).await;
        }
        self.cs.set_high();
        Ok(())
    }
}

/// Bring-up: SPI transfers to the panel, and the framebuffer bytes among them.
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_XFERS: AtomicU32 = AtomicU32::new(0);
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_FB_BYTES: AtomicU32 = AtomicU32::new(0);

/// Transfers to the panel whose completion never arrived.
#[cfg(not(shared))]
pub static LCD_LOST: AtomicU32 = AtomicU32::new(0);
#[cfg(shared)]
use super::display::LCD_LOST;
#[cfg(all(feature = "bringup", shared))]
use super::display::{LCD_FB_BYTES, LCD_XFERS};

impl Lcd {
    /// A new framebuffer, allocated by the core that calls (the APP core, at its start). The
    /// picture is kept.
    pub fn renew_frame(&mut self) {
        let mut fb = FrameBuf::new(w(), h());
        fb.copy_from(&self.fb);
        self.fb = fb;
    }

    /// The panel's brightness, for the board's power code.
    #[cfg(board_backlight = "panel")]
    pub fn brightness(&self) -> Brightness {
        Brightness(self.drv.0)
    }

    /// Send a rectangle of the framebuffer (see [`send`]).
    #[cfg(feature = "bringup")]
    async fn flush_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        send(&mut *self.drv.get().await, &self.fb, x, y, w, h).await;
    }
}

/// Send a rectangle of the framebuffer, widened to the windows the controller takes.
async fn send(drv: &mut DcsQspi<QBus>, fb: &FrameBuf, x: usize, y: usize, cols: usize, rows: usize) {
    let (x, y, cols, rows) = drv.align(x as u16, y as u16, cols as u16, rows as u16);
    let (x, y, cols, rows) = (x as usize, y as usize, cols as usize, rows as usize);
    #[cfg(feature = "bringup")]
    LCD_FB_BYTES.fetch_add(2 * (cols * rows) as u32, Relaxed);
    if drv
        .begin_pixels(x as u16, y as u16, cols as u16, rows as u16)
        .await
        .is_err()
    {
        return;
    }
    if cols == w() {
        let _ = drv.pixels(&fb.rows(0, h())[y * cols * 2..(y + rows) * cols * 2]).await;
    } else {
        for row in y..y + rows {
            let _ = drv.pixels(fb.row(x, row, cols)).await;
        }
    }
    let _ = drv.end_pixels().await;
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
                let _ = self.drv.get().await.command(b[0], &b[1..n.max(1)]).await;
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
        #[allow(unused_mut)]
        let mut drv = self.drv.get().await;
        let drv = &mut *drv;
        if qspi().chip.raset {
            for r in dirty {
                let r = r.intersect(&Rect::new(0, 0, w() as i32, h() as i32));
                if !r.is_empty() {
                    px += r.area();
                    send(drv, &self.fb, r.x as usize, r.y as usize, r.w as usize, r.h as usize).await;
                }
            }
        } else {
            // bands only: the rows from 0 down to the lowest dirty one, in one band
            let bottom = dirty.iter().map(|r| r.y + r.h).max().unwrap_or(0).clamp(0, h() as i32);
            if bottom > 0 {
                px = w() as i32 * bottom;
                send(drv, &self.fb, 0, 0, w(), bottom as usize).await;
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
/// stolen peripherals (whatever state the async one was in), band by band, the pixels on four
/// lines in FIFO-sized pieces under one chip select. Never returns an error; never allocates.
pub fn crash_screen(title: &str, text: &str) {
    use embedded_graphics_core::{draw_target::DrawTarget, pixelcolor::Rgb565, prelude::*};
    // a band of rows aligned for every controller (columns in fours, even rows)
    // (a shared image's is as wide as its widest screen)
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
    let cfg = Config::default().with_frequency(Rate::from_mhz(20));
    #[cfg(not(shared))]
    let (spi, cs) = {
        let p = unsafe { esp_hal::peripherals::Peripherals::steal() };
        let Ok(spi) = Spi::new(desc::periph!(p, screen), cfg) else {
            return;
        };
        let spi = spi
            .with_sck(desc::pin!(p, screen_sclk))
            .with_sio0(desc::pin!(p, screen_d0))
            .with_sio1(desc::pin!(p, screen_d1))
            .with_sio2(desc::pin!(p, screen_d2))
            .with_sio3(desc::pin!(p, screen_d3));
        (spi, desc::pin!(p, screen_cs))
    };
    #[cfg(shared)]
    let (spi, cs) = {
        #[allow(irrefutable_let_patterns)] // (an image of such panels only)
        let super::table::ScreenWires::Qspi { port, sclk, data, cs } = *desc::screen_wires() else {
            return;
        };
        let Ok(spi) = Spi::new(desc::spi(port), cfg) else {
            return;
        };
        let [d0, d1, d2, d3] = data.map(desc::pin);
        let spi = spi
            .with_sck(desc::pin(sclk))
            .with_sio0(d0)
            .with_sio1(d1)
            .with_sio2(d2)
            .with_sio3(d3);
        (spi, desc::pin(cs))
    };
    let mut spi = spi;
    let mut cs = Output::new(cs, Level::High, OutputConfig::default());
    #[cfg(board_soc = "esp32s3")]
    super::soc::spi_from_fifo();
    let mut strip = Strip {
        y0: 0,
        px: [0; W_MAX * BAND * 2],
    };
    fn command(spi: &mut Spi<'_, esp_hal::Blocking>, cs: &mut Output, cmd: u8, data: &[u8]) {
        let (c, a) = QBus::header(dcs_qspi::op::WRITE, cmd, false);
        cs.set_low();
        let _ = spi.half_duplex_write(DataMode::Single, c, a, 0, data);
        cs.set_high();
    }
    use dcs_qspi::cmd::{CASET, RAMWR, RAMWRC, RASET};
    let span = |s: usize, n: usize| {
        let e = s + n - 1;
        [(s >> 8) as u8, s as u8, (e >> 8) as u8, e as u8]
    };
    let (chip, panel) = (&qspi().chip, &qspi().panel);
    for band in 0..h() / BAND {
        strip.y0 = (band * BAND) as i32;
        crate::fb::draw_crash_text(&mut strip, title, text);
        command(&mut spi, &mut cs, CASET, &span(panel.x_offset as usize, w()));
        let ramwr = if chip.raset {
            command(
                &mut spi,
                &mut cs,
                RASET,
                &span(panel.y_offset as usize + band * BAND, BAND),
            );
            RAMWR
        } else if band == 0 {
            RAMWR
        } else {
            RAMWRC
        };
        // the header in front of the first piece, then the band's bytes in pieces
        cs.set_low();
        let mut first = true;
        for piece in strip.px[..w() * BAND * 2].chunks(64) {
            let (c, a) = if first {
                QBus::header(
                    chip.pixel_op,
                    ramwr,
                    chip.pixel_op == dcs_qspi::op::PIXELS_QUAD_ADDRESS,
                )
            } else {
                (Command::None, Address::None)
            };
            first = false;
            let _ = spi.half_duplex_write(DataMode::Quad, c, a, 0, piece);
        }
        cs.set_high();
    }
}
