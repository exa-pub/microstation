//! A MIPI-DSI panel on the ESP32-P4's DSI host (`dsi`: EK79007, ILI9881C, JD9365, ST7701,
//! HX8394, ST7102; the controller, its table, lanes and stream from the descriptor), and the
//! crash screen.
//!
//! The controller is set up first in command mode (DCS packets, `dsi_panel`); then the host
//! streams the framebuffer in video mode, frame after frame, for ever: its VDMA reads the
//! picture from PSRAM, past the CPU's caches, so a flush writes the dirty rows back. The
//! framebuffer is the one picture (RGB565, low byte first, as the bridge reads it). On a glass
//! mounted upside down (`rotation = 180`) the stream reads a second buffer, into which a flush
//! copies the dirty rows turned: the host can only read a picture forwards.
//!
//! The stream starts when the APP core takes the framebuffer ([`Lcd::renew_frame`]): its
//! interrupts (the VDMA's block-done, which re-arms the descriptor ring) run there, beside the
//! UI. Until then the panel is set up and waits for video.
#[cfg(not(shared))]
use core::sync::atomic::AtomicU32;
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};

use esp_hal::mipi_dsi::{
    Config, DataLanes, MipiDsi,
    dpi::{ColorFormat, DpiClockSource, DpiConfig, DsiDpi, FrameTiming},
};
use station::platform::{Display, Rect};

use crate::fb::FrameBuf;

use super::{
    FLUSH_COUNT,
    desc::board,
    h,
    table::{Dsi, Screen},
    w,
};

#[allow(dead_code)] // (a shared image: `display_any`'s)
pub type Panel = Lcd;

/// The DSI host and its DMA.
pub type Host = esp_hal::peripherals::MIPI_DSI<'static>;
pub type Vdma = esp_hal::peripherals::VDMA_CH0<'static>;

/// The board's panel.
#[inline(always)]
fn dsi() -> &'static Dsi {
    #[allow(irrefutable_let_patterns)]
    let Screen::Dsi(d) = &board().screen else {
        unreachable!()
    };
    d
}

/// The framebuffer the stream reads (null: not started yet).
static FB: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

/// Bring-up: frames streamed are the host's; flushes write back rows.
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_XFERS: AtomicU32 = AtomicU32::new(0);
#[cfg(all(feature = "bringup", not(shared)))]
pub static LCD_FB_BYTES: AtomicU32 = AtomicU32::new(0);
#[cfg(all(feature = "bringup", shared))]
use super::display::{LCD_FB_BYTES, LCD_XFERS};
/// Frames the stream lost (none known: the host has no underrun count read here).
#[cfg(not(shared))]
pub static LCD_LOST: AtomicU32 = AtomicU32::new(0);

/// The DSI host's command mode as `dsi_panel`'s link.
struct Dbi<'a, 'd>(esp_hal::mipi_dsi::dbi::DsiDbi<'a, 'd>);

impl dsi_panel::Link for Dbi<'_, '_> {
    type Error = esp_hal::mipi_dsi::dbi::Error;
    fn write(&mut self, cmd: u8, data: &[u8]) -> Result<(), Self::Error> {
        self.0.write_cmd(cmd, data)
    }
}

/// Bring the D-PHY up and set the controller up (its reset is the power-up's, `up`).
pub(super) async fn init(host: Host, vdma: Vdma) -> Lcd {
    let Dsi { panel, setup, .. } = dsi();
    let lanes = match panel.lanes {
        1 => DataLanes::_1,
        _ => DataLanes::_2,
    };
    let mut bus = MipiDsi::new(
        host,
        vdma,
        Config::default()
            .with_num_data_lanes(lanes)
            .with_lane_bit_rate_mbps(panel.lane_mbps as f32),
    )
    .unwrap();
    let r = dsi_panel::send(&mut Dbi(bus.dbi(0)), setup, &mut embassy_time::Delay).await;
    if r.is_err() {
        log::warn!("lcd: the panel's set-up did not go out");
    }
    log::info!(
        "lcd: {:?} set up, {} commands, {} lanes at {} Mbps",
        panel.controller,
        setup.len(),
        panel.lanes,
        panel.lane_mbps
    );
    Lcd {
        fb: FrameBuf::new(w(), h()),
        bus: Some(bus),
        dpi: None,
    }
}

/// Write the rows `y0..y1` of the framebuffer back from the caches to PSRAM.
fn write_back(fb: *const u8, y0: usize, y1: usize) {
    const CACHE_MAP_L1_DCACHE: u32 = 1 << 4;
    const CACHE_MAP_L2_CACHE: u32 = 1 << 5;
    unsafe extern "C" {
        fn Cache_WriteBack_Addr(bus: u32, addr: u32, size: u32);
    }
    // SAFETY: a ROM function on an address range of the framebuffer
    unsafe {
        Cache_WriteBack_Addr(
            CACHE_MAP_L1_DCACHE | CACHE_MAP_L2_CACHE,
            fb.add(y0 * w() * 2) as u32,
            ((y1 - y0) * w() * 2) as u32,
        );
    }
    #[cfg(feature = "bringup")]
    LCD_FB_BYTES.fetch_add(((y1 - y0) * w() * 2) as u32, Relaxed);
}

/// The rows `y0..y1` of the picture into the turned one, and back to PSRAM.
fn turn(fb: &FrameBuf, glass: *mut u8, y0: usize, y1: usize) {
    let (w, h) = (w(), h());
    let n = (y1 - y0) * w / 2;
    // SAFETY: both buffers are whole pictures of aligned words (two pixels each), and only this
    // task writes the glass's
    let (from, to) = unsafe {
        (
            core::slice::from_raw_parts(fb.rows(y0, y1).as_ptr().cast::<u32>(), n),
            core::slice::from_raw_parts_mut(glass.add((h - y1) * w * 2).cast::<u32>(), n),
        )
    };
    // (a loop without calls: docs/decisions/image-size.md)
    for (i, two) in from.iter().enumerate() {
        to[n - 1 - i] = two.rotate_left(16);
    }
    write_back(glass, h - y1, h - y0);
}

pub struct Lcd {
    fb: FrameBuf,
    /// The host in command mode, until the stream starts.
    bus: Option<MipiDsi<'static>>,
    dpi: Option<DsiDpi<'static>>,
}

impl Lcd {
    /// On the APP core: a framebuffer of its own, the picture so far in it, and the stream
    /// started from it (its interrupts on this core).
    pub fn renew_frame(&mut self) {
        let (w, h, t) = (w(), h(), &dsi().panel.timing);
        // (first: the framebuffer made last is the one screenshots read)
        let glass = dsi().turned.then(|| FrameBuf::new(w, h));
        let mut fb = FrameBuf::new(w, h);
        fb.copy_from(&self.fb);
        self.fb = fb;
        let p = match glass {
            // (for ever, as the stream)
            Some(g) => alloc::boxed::Box::leak(alloc::boxed::Box::new(g))
                .rows(0, h)
                .as_ptr()
                .cast_mut(),
            None => self.fb.rows(0, h).as_ptr().cast_mut(),
        };
        FB.store(p, Relaxed);
        self.show(0, h);
        let Some(bus) = self.bus.take() else {
            return;
        };
        // SAFETY: the buffer lives as long as the panel (for ever); the stream only reads it,
        // the UI writes it through `fb` or `turn`
        let frame: &'static mut [u8] = unsafe { core::slice::from_raw_parts_mut(p, w * h * 2) };
        let config = DpiConfig {
            virtual_channel: 0,
            pixel_clock_mhz: t.pclk_mhz as f32,
            dpi_clk_src: DpiClockSource::PllF240m,
            in_color_format: ColorFormat::Rgb565,
            out_color_format: ColorFormat::Rgb565,
            timing: FrameTiming {
                h_active: t.h_res as u32,
                hsw: t.hsync_pulse as u32,
                hbp: t.hsync_back_porch as u32,
                hfp: t.hsync_front_porch as u32,
                v_active: t.v_res as u32,
                vsw: t.vsync_pulse as u32,
                vbp: t.vsync_back_porch as u32,
                vfp: t.vsync_front_porch as u32,
            },
        };
        match bus.dpi(config, &[frame]) {
            Ok(dpi) => self.dpi = Some(dpi),
            Err(e) => log::warn!("lcd: the stream did not start: {e:?}"),
        }
        log::info!(
            "lcd: DSI {}x{} at {} MHz, {} Hz",
            w,
            h,
            t.pclk_mhz,
            t.refresh_mhz() / 1000
        );
    }

    /// The rows `y0..y1` of the picture where the stream reads them.
    fn show(&self, y0: usize, y1: usize) {
        let p = FB.load(Relaxed);
        if p.is_null() {
            return;
        }
        if dsi().turned {
            turn(&self.fb, p, y0, y1);
        } else {
            write_back(p, y0, y1);
        }
    }

    #[cfg(feature = "bringup")]
    fn bringup(&mut self) {
        use crate::probe::lcd::REQ;
        match REQ.swap(0, Relaxed) {
            1 => {
                crate::probe::lcd::draw(&mut self.fb);
                self.show(0, h());
                log::info!("lcd: colour test in the framebuffer (the UI draws over it)");
            }
            3 => log::info!("lcd: the DSI panel takes no commands after its set-up"),
            _ => {}
        }
    }
}

impl Display for Lcd {
    type Frame = FrameBuf;

    fn frame(&mut self) -> &mut FrameBuf {
        &mut self.fb
    }

    async fn flush(&mut self, dirty: &[Rect]) {
        #[cfg(feature = "bringup")]
        self.bringup();
        for r in dirty {
            let r = r.intersect(&Rect::new(0, 0, w() as i32, h() as i32));
            if !r.is_empty() {
                self.show(r.y as usize, (r.y + r.h) as usize);
            }
        }
        if !dirty.is_empty() {
            FLUSH_COUNT.fetch_add(1, Relaxed);
            #[cfg(feature = "bringup")]
            LCD_XFERS.fetch_add(1, Relaxed);
        }
    }
}

/// The crash screen: drawn straight into the framebuffer the stream shows.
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
            let (w, h, turned) = (w(), h(), dsi().turned);
            for Pixel(p, c) in pixels {
                if p.x >= 0 && (p.x as usize) < w && p.y >= 0 && (p.y as usize) < h {
                    let at = p.y as usize * w + p.x as usize;
                    let i = 2 * if turned { w * h - 1 - at } else { at };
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
