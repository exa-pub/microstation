//! An RGB (DPI) panel on the S3's LCD_CAM (`rgb`: ST7701S, GC9503, ST7262; the controller,
//! its table and the stream's timing from the descriptor), and the crash screen.
//!
//! The controller is set up first over its 3-wire bus, bit-banged on SoC pins or on a
//! TCA9554's (`board_panel_setup`; SoC pins the stream takes over afterwards); a strapped
//! ST7262 has none. Then LCD_CAM sends the framebuffer, frame after frame, for ever.
//!
//! The framebuffer is in PSRAM; the stream never reads it. A busy PSRAM bus would starve the
//! stream and shift the picture, and while the flash is written the cache is off and PSRAM
//! cannot be read at all. The stream runs from bounce buffers in internal RAM instead,
//! `bounce_lines` lines each: its descriptors cover one whole frame segment by segment, the
//! segments taking the buffers in turn, in a ring. The end of each segment raises the stream's
//! EOF interrupt on the APP core (which owns the framebuffer); its handler starts a second GDMA
//! channel, memory to memory, copying the lines of the segment `BUFS - 1` further on from the
//! framebuffer into the buffer just sent. The CPU only starts the copy.
//!
//! Which segment ended is read from GDMA (the EOF descriptor's address), never counted. While
//! a flash write holds both cores, or the copy is slow, the stream goes on from internal RAM
//! and shows the buffers as they are (bands of the picture repeated, for the write's
//! milliseconds); the next interrupt copies the right lines again. The stream never underruns,
//! so it needs no restart at VSYNC.
//!
//! The copy reads PSRAM past the cache: a flush writes the dirty rows back first.
use core::cell::UnsafeCell;
#[cfg(any(not(shared), feature = "bringup"))]
use core::sync::atomic::AtomicU32;
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering::Relaxed};

use esp_hal::{
    dma::{BurstConfig, DmaDescriptor, DmaTxBuffer, InternalBurstConfig, Owner, Preparation},
    gpio::{AnyPin, Level},
    handler,
    interrupt::Priority,
    lcd_cam::{
        ByteOrder, LcdCam,
        lcd::{
            ClockMode, Phase, Polarity,
            dpi::{Config, Dpi, Format, FrameTiming},
        },
    },
    peripherals::{DMA, Interrupt},
    ram,
    time::Rate,
};
use station::platform::{Display, Rect};

use crate::fb::FrameBuf;

use super::{
    FLUSH_COUNT,
    desc::{self, board},
    h,
    table::{Rgb, Screen},
    w,
};

#[cfg(not(shared))]
pub type Panel = Lcd;

/// The panel: controller, set-up table and stream.
fn rgb() -> &'static Rgb {
    match &board().screen {
        Screen::Rgb(r) => r,
        #[cfg(shared)]
        #[allow(unreachable_patterns)] // (an image of such panels only)
        _ => panic!("no RGB panel"),
    }
}
#[cfg(not(shared))]
const _: () = {
    let Screen::Rgb(r) = &desc::BOARD.screen;
    let t = &r.panel.timing;
    assert!(
        t.h_res as usize == super::W && t.v_res as usize == super::H,
        "station.screen.pixels is not the timing's picture"
    );
};

/// The bounce buffers: the handler fills a segment `BUFS - 1` ahead of the one being sent.
const BUFS: usize = 2;
/// A stream descriptor's most bytes (12 bits, a multiple of four), and a copy's (a multiple
/// of the 32-byte blocks GDMA reads PSRAM in).
const CHUNK: usize = 4092;
const COPY_CHUNK: usize = 4064;

/// The stream's buffers and descriptors, in internal RAM from the heap, for good. The DMA reads
/// them and the handler writes (never both at one place at once).
struct Stream {
    /// Bytes of a segment, segments a frame, the descriptors a segment takes: the stream's, a
    /// copy's.
    seg: usize,
    segs: usize,
    per_seg: usize,
    copy_per_seg: usize,
    /// The bounce buffers one after the other.
    bounce: *mut u8,
    /// The whole frame as a ring of descriptors over them.
    ring: *mut DmaDescriptor,
    /// The copies: from each segment of the framebuffer (made by `renew_frame`), into each
    /// buffer.
    from: *mut DmaDescriptor,
    into: *mut DmaDescriptor,
}

struct StreamCell(UnsafeCell<Stream>);
// SAFETY: written at set-up, before the stream starts; read from then on
unsafe impl Sync for StreamCell {}

static STREAM: StreamCell = StreamCell(UnsafeCell::new(Stream {
    seg: 0,
    segs: 0,
    per_seg: 0,
    copy_per_seg: 0,
    bounce: core::ptr::null_mut(),
    ring: core::ptr::null_mut(),
    from: core::ptr::null_mut(),
    into: core::ptr::null_mut(),
}));

#[inline(always)]
fn stream() -> &'static Stream {
    // SAFETY: as `StreamCell`
    unsafe { &*STREAM.0.get() }
}

impl Stream {
    fn new(lines: usize) -> Self {
        let seg = w() * lines * 2;
        let (segs, per_seg, copy_per_seg) =
            (h() / lines, seg.div_ceil(CHUNK), seg.div_ceil(COPY_CHUNK));
        // (whole 32-byte blocks: GDMA reads PSRAM in them)
        assert!(seg % 32 == 0 && segs >= BUFS);
        let descriptors = |n: usize| crate::mem::internal_slice(n, DmaDescriptor::EMPTY).as_mut_ptr();
        Self {
            seg,
            segs,
            per_seg,
            copy_per_seg,
            bounce: crate::mem::internal_slice(seg * BUFS / 4, 0u32).as_mut_ptr().cast(),
            ring: descriptors(segs * per_seg),
            from: descriptors(segs * copy_per_seg),
            into: descriptors(BUFS * copy_per_seg),
        }
    }

    /// Bounce buffer `b`.
    fn buffer(&self, b: usize) -> *mut u8 {
        // SAFETY: within the allocation
        unsafe { self.bounce.add(b * self.seg) }
    }

    /// One segment's descriptors, the `i`th of `chains`, over the segment at `at`: a chain, EOF
    /// on its last (`eof`: the copy's source side, which ends the copy).
    ///
    /// # Safety
    /// `chains` is `from` or `into` and has chain `i`, which no copy uses; `at` has `seg` bytes.
    unsafe fn chain(&self, chains: *mut DmaDescriptor, i: usize, at: *mut u8, eof: bool) {
        // SAFETY: the caller's
        let chain = unsafe { chains.add(i * self.copy_per_seg) };
        for k in 0..self.copy_per_seg {
            let len = COPY_CHUNK.min(self.seg - k * COPY_CHUNK);
            // SAFETY: within the chain
            let d = unsafe { &mut *chain.add(k) };
            // SAFETY: within the segment
            d.buffer = unsafe { at.add(k * COPY_CHUNK) };
            d.set_size(len);
            d.set_length(if eof { len } else { 0 });
            d.set_suc_eof(eof && k == self.copy_per_seg - 1);
            d.set_owner(Owner::Dma);
            d.next = if k + 1 < self.copy_per_seg {
                // SAFETY: within the chain
                unsafe { chain.add(k + 1) }
            } else {
                core::ptr::null_mut()
            };
        }
    }
}

/// The framebuffer (null: none yet, no copies, the buffers stay as they are).
static FB: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

/// The GDMA channels of the stream (its interrupt) and of the copies.
const CH: usize = desc::SCREEN_DMA_CH as usize;
const COPY: usize = desc::SCREEN_COPY_DMA_CH as usize;
/// A peripheral id no peripheral has, for the copy channel (IDF's `GDMA_LL_M2M_FREE_PERIPH_ID_MASK`).
const COPY_PERI: u8 = 10;
const IRQ: Interrupt = match CH {
    0 => Interrupt::DMA_OUT_CH0,
    1 => Interrupt::DMA_OUT_CH1,
    2 => Interrupt::DMA_OUT_CH2,
    3 => Interrupt::DMA_OUT_CH3,
    _ => Interrupt::DMA_OUT_CH4,
};

/// Bring-up: copies started, and their bytes; the handler's CPU cycles.
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_XFERS: AtomicU32 = AtomicU32::new(0);
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_FB_BYTES: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "bringup")]
pub static LCD_BOUNCE_CYCLES: AtomicU32 = AtomicU32::new(0);
/// Copies not finished when the next one was due (the stream showed old lines).
#[cfg(not(shared))]
pub static LCD_LOST: AtomicU32 = AtomicU32::new(0);
#[cfg(shared)]
use super::display::LCD_LOST;
#[cfg(all(feature = "bringup", shared))]
use super::display::{LCD_FB_BYTES, LCD_XFERS};
/// A copy has been started (the first has no predecessor to check).
static LCD_STARTED: AtomicBool = AtomicBool::new(false);

/// The whole frame as a ring of descriptors over the bounce buffers.
struct Ring;

// SAFETY: the descriptors and buffers are never freed; nothing else touches them
// while the stream runs but the handler, which only rewrites buffer contents
unsafe impl DmaTxBuffer for Ring {
    type View = Ring;
    type Final = Ring;

    fn prepare(&mut self) -> Preparation {
        Preparation {
            start: stream().ring.cast(),
            accesses_psram: false,
            burst_transfer: BurstConfig {
                internal_memory: InternalBurstConfig::Enabled,
                ..BurstConfig::default()
            },
            // (a ring: the owner bits are never given back)
            check_owner: Some(false),
            auto_write_back: false,
        }
    }

    fn into_view(self) -> Ring {
        self
    }

    fn from_view(view: Ring) -> Ring {
        view
    }
}

/// The three lines on SoC pins, idle (chip select high); borrowed: the stream may take the
/// pins after the set-up.
#[cfg(board_panel_setup = "gpio")]
pub(super) fn pin_lines<'a>(
    cs: impl esp_hal::gpio::OutputPin + 'a,
    scl: impl esp_hal::gpio::OutputPin + 'a,
    sda: impl esp_hal::gpio::OutputPin + 'a,
) -> rgb_panel::PinLines<
    esp_hal::gpio::Output<'a>,
    esp_hal::gpio::Output<'a>,
    esp_hal::gpio::Output<'a>,
> {
    use esp_hal::gpio::{Output, OutputConfig};
    let cfg = OutputConfig::default();
    rgb_panel::PinLines {
        cs: Output::new(cs, Level::High, cfg),
        scl: Output::new(scl, Level::Low, cfg),
        sda: Output::new(sda, Level::Low, cfg),
    }
}

/// The three lines on a TCA9554: its output register written once a clock edge, the other
/// pins (an amplifier's enable, a reset) kept as they are.
#[cfg(board_panel_setup = "tca9554")]
pub struct ExpLines {
    bus: &'static super::I2cBus,
    addr: u8,
    /// The bits of CS, SCL and SDA.
    bits: (u8, u8, u8),
    out: u8,
}

#[cfg(board_panel_setup = "tca9554")]
impl ExpLines {
    /// The three pins made outputs, idle.
    pub(super) async fn new(bus: &'static super::I2cBus, addr: u8, bits: (u8, u8, u8)) -> Self {
        let mask = 1 << bits.0 | 1 << bits.1 | 1 << bits.2;
        let mut b = bus.lock().await;
        let mut x =
            tca9554::Tca9554::new(super::Locked(&mut b), addr, tca9554::Variant::Tca9554);
        let out = (x.read(tca9554::reg::OUTPUT).await.unwrap_or(0) & !mask) | 1 << bits.0;
        let _ = x.write(tca9554::reg::OUTPUT, out).await;
        let cfg = x.read(tca9554::reg::CONFIG).await.unwrap_or(0xff);
        let _ = x.write(tca9554::reg::CONFIG, cfg & !mask).await;
        drop(b);
        Self {
            bus,
            addr,
            bits,
            out,
        }
    }
}

#[cfg(board_panel_setup = "tca9554")]
impl rgb_panel::Lines for ExpLines {
    type Error = ();
    async fn set(&mut self, cs: bool, scl: bool, sda: bool) -> Result<(), ()> {
        let (c, k, d) = self.bits;
        let mut out = self.out & !(1 << c | 1 << k | 1 << d);
        out |= (cs as u8) << c | (scl as u8) << k | (sda as u8) << d;
        if out == self.out {
            return Ok(());
        }
        self.out = out;
        let mut b = self.bus.lock().await;
        tca9554::Tca9554::new(super::Locked(&mut b), self.addr, tca9554::Variant::Tca9554)
            .write(tca9554::reg::OUTPUT, out)
            .await
            .map_err(|_| ())
    }
}

/// The controller's set-up over its 3-wire bus (it must be out of reset and supplied).
#[allow(dead_code)] // (a strapped ST7262 has none)
pub(super) async fn setup<L: rgb_panel::Lines>(lines: L) {
    let r = rgb();
    let len = rgb_panel::sequence_len(r.panel.controller, r.table);
    let mut setup = alloc::vec![rgb_panel::Cmd::new(0, &[]); len];
    rgb_panel::write_sequence(r.table, &r.panel, &mut setup);
    let mut drv = rgb_panel::RgbPanel::new(lines);
    if drv.init(&setup, &mut embassy_time::Delay).await.is_err() {
        log::warn!("lcd: the panel's set-up did not go out");
    }
    log::info!(
        "lcd: {:?} set up, {} commands",
        r.panel.controller,
        len
    );
}

/// The board's panel from its description: the controller's set-up, then the stream.
#[cfg(shared)]
pub(super) async fn start(
    r: &'static Rgb,
    #[allow(unused)] bus: &'static super::I2cBus,
    dma: desc::ScreenDma,
    copy: desc::ScreenCopyDma,
) -> Lcd {
    use super::table::{RgbSetup, ScreenWires};
    let ScreenWires::Rgb {
        pclk,
        de,
        hsync,
        vsync,
        data,
        setup: [cs, scl, sda],
    } = *desc::screen_wires()
    else {
        panic!("no RGB panel")
    };
    match r.setup {
        #[cfg(board_panel_setup = "none")]
        RgbSetup::None => {}
        #[cfg(board_panel_setup = "gpio")]
        RgbSetup::Gpio => setup(pin_lines(desc::pin(cs), desc::pin(scl), desc::pin(sda))).await,
        #[cfg(board_panel_setup = "tca9554")]
        RgbSetup::Tca9554(addr, cs, scl, sda) => {
            setup(ExpLines::new(bus, addr, (cs, scl, sda)).await).await
        }
    }
    let _ = (cs, scl, sda);
    let pins = Pins {
        pclk: desc::pin(pclk),
        de: desc::pin(de),
        hsync: desc::pin(hsync),
        vsync: desc::pin(vsync),
        data: data.map(desc::pin),
    };
    // SAFETY: the screen's, taken here only
    let lcd_cam = unsafe { esp_hal::peripherals::LCD_CAM::steal() };
    init(lcd_cam, dma, copy, pins)
}

/// The stream's pins.
pub(super) struct Pins {
    pub pclk: AnyPin<'static>,
    pub de: AnyPin<'static>,
    pub hsync: AnyPin<'static>,
    pub vsync: AnyPin<'static>,
    /// D0..D15, blue's lowest bit first.
    pub data: [AnyPin<'static>; 16],
}

/// Start the stream (black until the APP core takes the framebuffer: [`Lcd::renew_frame`]).
pub(super) fn init(
    lcd_cam: esp_hal::peripherals::LCD_CAM<'static>,
    dma: desc::ScreenDma,
    _copy: desc::ScreenCopyDma,
    pins: Pins,
) -> Lcd {
    let t = rgb().panel.timing;
    let lines = rgb().bounce_lines as usize;
    let st = Stream::new(lines);
    // the ring: segment s in buffer s % BUFS, its last descriptor raises EOF
    let n = st.segs * st.per_seg;
    for i in 0..n {
        let (s, k) = (i / st.per_seg, i % st.per_seg);
        let len = CHUNK.min(st.seg - k * CHUNK);
        // SAFETY: within the ring and the buffer; the stream has not started
        unsafe {
            let d = &mut *st.ring.add(i);
            d.buffer = st.buffer(s % BUFS).add(k * CHUNK);
            d.set_size(len);
            d.set_length(len);
            d.set_suc_eof(k == st.per_seg - 1);
            d.set_owner(Owner::Dma);
            d.next = st.ring.add((i + 1) % n);
        }
    }
    for b in 0..BUFS {
        // SAFETY: no copy runs yet
        unsafe { st.chain(st.into, b, st.buffer(b), false) };
    }
    // SAFETY: the stream has not started: nobody reads it
    unsafe { *STREAM.0.get() = st };
    // the copy channel: memory to memory, PSRAM read in 32-byte blocks, no owner checks
    let c = DMA::regs().ch(COPY);
    c.in_conf0().modify(|_, w| {
        w.mem_trans_en().set_bit();
        w.indscr_burst_en().set_bit();
        w.in_data_burst_en().set_bit()
    });
    c.out_conf0().modify(|_, w| {
        w.outdscr_burst_en().set_bit();
        w.out_data_burst_en().set_bit();
        w.out_auto_wrback().clear_bit()
    });
    // SAFETY: field values from the TRM (block size 1 = 32 bytes; a free peripheral id)
    unsafe {
        c.in_conf1().modify(|_, w| w.in_check_owner().clear_bit());
        c.out_conf1().modify(|_, w| {
            w.out_check_owner().clear_bit();
            w.out_ext_mem_bk_size().bits(1)
        });
        c.in_peri_sel()
            .modify(|_, w| w.peri_in_sel().bits(COPY_PERI));
        c.out_peri_sel()
            .modify(|_, w| w.peri_out_sel().bits(COPY_PERI));
    }
    let config = Config::default()
        .with_frequency(Rate::from_hz(t.pclk_hz))
        .with_clock_mode(ClockMode {
            polarity: if t.pclk_idle_high {
                Polarity::IdleHigh
            } else {
                Polarity::IdleLow
            },
            // (esp_lcd's `pclk_active_neg`: data out on the rising edge, taken on the falling)
            phase: if t.pclk_active_neg {
                Phase::ShiftHigh
            } else {
                Phase::ShiftLow
            },
        })
        .with_format(Format {
            enable_2byte_mode: true,
            // (a shared image's framebuffer has a pixel's high byte first, as its other panels
            // take it: LCD_CAM turns the pair)
            byte_order: if cfg!(shared) {
                ByteOrder::Inverted
            } else {
                ByteOrder::Native
            },
            ..Default::default()
        })
        .with_timing(FrameTiming {
            horizontal_active_width: w(),
            horizontal_total_width: t.h_total() as usize,
            horizontal_blank_front_porch: t.h_blank_front() as usize,
            vertical_active_height: h(),
            vertical_total_height: t.v_total() as usize,
            vertical_blank_front_porch: t.v_blank_front() as usize,
            hsync_width: t.hsync_pulse as usize,
            vsync_width: t.vsync_pulse as usize,
            hsync_position: 0,
        })
        .with_hsync_idle_level(if t.hsync_idle_low {
            Level::Low
        } else {
            Level::High
        })
        .with_vsync_idle_level(if t.vsync_idle_low {
            Level::Low
        } else {
            Level::High
        })
        .with_de_idle_level(if t.de_idle_high {
            Level::High
        } else {
            Level::Low
        });
    let lcd_cam = LcdCam::new(lcd_cam);
    let [
        d0,
        d1,
        d2,
        d3,
        d4,
        d5,
        d6,
        d7,
        d8,
        d9,
        d10,
        d11,
        d12,
        d13,
        d14,
        d15,
    ] = pins.data;
    let dpi = Dpi::new(lcd_cam.lcd, dma, config)
        .unwrap()
        .with_pclk(pins.pclk)
        .with_de(pins.de)
        .with_hsync(pins.hsync)
        .with_vsync(pins.vsync)
        .with_data0(d0)
        .with_data1(d1)
        .with_data2(d2)
        .with_data3(d3)
        .with_data4(d4)
        .with_data5(d5)
        .with_data6(d6)
        .with_data7(d7)
        .with_data8(d8)
        .with_data9(d9)
        .with_data10(d10)
        .with_data11(d11)
        .with_data12(d12)
        .with_data13(d13)
        .with_data14(d14)
        .with_data15(d15);
    match dpi.send(true, Ring) {
        // (the stream runs for ever: the transfer is never waited for nor dropped)
        Ok(t) => core::mem::forget(t),
        Err((e, ..)) => log::warn!("lcd: the stream did not start: {e:?}"),
    }
    // the EOF interrupt at the source; it reaches a core once the APP core binds it
    DMA::regs()
        .ch(CH)
        .out_int()
        .ena()
        .modify(|_, w| w.out_eof().set_bit());
    log::info!(
        "lcd: RGB {}x{} at {} kHz, {} Hz, {} bounce buffers of {} lines",
        w(),
        h(),
        t.pclk_hz / 1000,
        t.refresh_mhz() / 1000,
        BUFS,
        lines
    );
    Lcd {
        fb: FrameBuf::new(w(), h()),
    }
}

/// The segment's EOF: copy the segment `BUFS - 1` further on into its buffer.
#[handler(priority = Priority::Priority3)]
#[ram]
fn bounce() {
    let st = stream();
    #[cfg(feature = "bringup")]
    let t0 = ccount();
    let dma = DMA::regs();
    let ch = dma.ch(CH);
    ch.out_int().clr().write(|w| w.out_eof().clear_bit_by_one());
    if FB.load(Relaxed).is_null() {
        return;
    }
    let at = ch.out_eof_des_addr().read().bits() as usize;
    let i = at.wrapping_sub(st.ring as usize) / core::mem::size_of::<DmaDescriptor>();
    if i >= st.segs * st.per_seg {
        return;
    }
    let s = i / st.per_seg;
    let (buf, next) = (s % BUFS, (s + BUFS) % st.segs);
    let c = dma.ch(COPY);
    // the last copy not done yet: it is cut off (its lines were shown old)
    if c.in_int().raw().read().in_suc_eof().bit_is_clear() && LCD_STARTED.load(Relaxed) {
        LCD_LOST.fetch_add(1, Relaxed);
    }
    LCD_STARTED.store(true, Relaxed);
    c.in_int()
        .clr()
        .write(|w| w.in_suc_eof().clear_bit_by_one());
    c.out_link().modify(|_, w| w.outlink_stop().set_bit());
    c.in_link().modify(|_, w| w.inlink_stop().set_bit());
    c.in_conf0().modify(|_, w| w.in_rst().set_bit());
    c.in_conf0().modify(|_, w| w.in_rst().clear_bit());
    c.out_conf0().modify(|_, w| w.out_rst().set_bit());
    c.out_conf0().modify(|_, w| w.out_rst().clear_bit());
    // SAFETY: the stream is sending the buffers of the segments after `s`, not this one; the
    // receiving side's descriptors were written back by the last copy into it: theirs again
    unsafe {
        let into = st.into.add(buf * st.copy_per_seg);
        for k in 0..st.copy_per_seg {
            let d = &mut *into.add(k);
            d.set_owner(Owner::Dma);
            d.set_length(0);
            d.set_suc_eof(false);
        }
        let from = st.from.add(next * st.copy_per_seg);
        c.in_link().modify(|_, w| w.inlink_addr().bits(into as u32));
        c.out_link()
            .modify(|_, w| w.outlink_addr().bits(from as u32));
    }
    c.in_link().modify(|_, w| w.inlink_start().set_bit());
    c.out_link().modify(|_, w| w.outlink_start().set_bit());
    #[cfg(feature = "bringup")]
    {
        LCD_XFERS.fetch_add(1, Relaxed);
        LCD_FB_BYTES.fetch_add(st.seg as u32, Relaxed);
        LCD_BOUNCE_CYCLES.fetch_add(ccount().wrapping_sub(t0), Relaxed);
    }
}

#[cfg(feature = "bringup")]
#[inline(always)]
fn ccount() -> u32 {
    let c: u32;
    // SAFETY: reads the core's cycle counter
    unsafe { core::arch::asm!("rsr.ccount {0}", out(reg) c, options(nomem, nostack)) };
    c
}

/// Write the framebuffer's rows `y0..y1` from the cache to PSRAM, where the copies read them.
fn write_back(fb: *const u8, y0: usize, y1: usize) {
    unsafe extern "C" {
        fn rom_Cache_WriteBack_Addr(addr: u32, size: u32);
        fn Cache_Suspend_DCache_Autoload() -> u32;
        fn Cache_Resume_DCache_Autoload(value: u32);
    }
    // SAFETY: the ROM's cache routines on this core's own data (as esp-hal's DMA does it)
    unsafe {
        let autoload = Cache_Suspend_DCache_Autoload();
        let row = w() * 2;
        rom_Cache_WriteBack_Addr(fb.add(y0 * row) as u32, ((y1 - y0) * row) as u32);
        Cache_Resume_DCache_Autoload(autoload);
    }
}

pub struct Lcd {
    fb: FrameBuf,
}

impl Lcd {
    /// A new framebuffer, allocated by the core that calls (the APP core, at its start): the
    /// stream's handler is bound to this core and copies from it from now on.
    pub fn renew_frame(&mut self) {
        let mut fb = FrameBuf::new(w(), h());
        fb.copy_from(&self.fb);
        self.fb = fb;
        let p = self.fb.rows(0, h()).as_ptr().cast_mut();
        // the copies' sources, a segment each (the framebuffer is in whole 64-byte blocks)
        let st = stream();
        for i in 0..st.segs {
            // SAFETY: no copy runs before FB is set; within the framebuffer
            unsafe { st.chain(st.from, i, p.add(i * st.seg), true) };
        }
        write_back(p, 0, h());
        FB.store(p, Relaxed);
        esp_hal::interrupt::bind_handler(IRQ, bounce);
    }

    #[cfg(feature = "bringup")]
    fn bringup(&mut self) {
        use crate::probe::lcd::REQ;
        match REQ.swap(0, Relaxed) {
            1 => {
                crate::probe::lcd::draw(&mut self.fb);
                write_back(FB.load(Relaxed), 0, h());
                log::info!("lcd: colour test in the framebuffer (the UI draws over it)");
            }
            3 => log::info!("lcd: the RGB panel takes no commands after its set-up"),
            _ => {}
        }
    }
}

impl Display for Lcd {
    type Frame = FrameBuf;

    fn frame(&mut self) -> &mut FrameBuf {
        &mut self.fb
    }

    /// The dirty rows from the cache to PSRAM: the stream's copies show them from there.
    async fn flush(&mut self, dirty: &[Rect]) {
        #[cfg(feature = "bringup")]
        self.bringup();
        let fb = self.fb.rows(0, h()).as_ptr();
        for r in dirty {
            let r = r.intersect(&Rect::new(0, 0, w() as i32, h() as i32));
            if !r.is_empty() {
                write_back(fb, r.y as usize, (r.y + r.h) as usize);
            }
        }
        if !dirty.is_empty() {
            FLUSH_COUNT.fetch_add(1, Relaxed);
        }
    }
}

// =============================================================================================
// Crash screen

/// Best effort from the panic handler: the message into the framebuffer the stream shows
/// (while the APP core still takes the stream's interrupt), written back to PSRAM. Never allocates.
pub fn crash_screen(title: &str, text: &str) {
    use embedded_graphics_core::{draw_target::DrawTarget, pixelcolor::Rgb565, prelude::*};
    struct Raw(*mut u8);
    impl OriginDimensions for Raw {
        fn size(&self) -> Size {
            Size::new(w() as u32, h() as u32)
        }
    }
    impl DrawTarget for Raw {
        type Color = Rgb565;
        type Error = core::convert::Infallible;
        fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
            &mut self,
            pixels: I,
        ) -> Result<(), Self::Error> {
            for Pixel(p, c) in pixels {
                if p.x >= 0 && (p.x as usize) < w() && p.y >= 0 && (p.y as usize) < h() {
                    let i = 2 * (p.y as usize * w() + p.x as usize);
                    let v = embedded_graphics_core::pixelcolor::raw::RawU16::from(c).into_inner();
                    let [a, b] = crate::fb::wire(v);
                    // SAFETY: within the framebuffer
                    unsafe {
                        self.0.add(i).write_volatile(a);
                        self.0.add(i + 1).write_volatile(b);
                    }
                }
            }
            Ok(())
        }
    }
    let fb = FB.load(Relaxed);
    if !fb.is_null() {
        crate::fb::draw_crash_text(&mut Raw(fb), title, text);
        write_back(fb, 0, h());
    }
}
