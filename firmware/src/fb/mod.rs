//! The logical framebuffer every board draws into: RGB565, stored in the panel's wire order
//! (big-endian; an RGB or DSI panel's little-endian, as LCD_CAM and the DSI bridge read it) so that a flush is a plain
//! copy. It lives wherever the allocator puts it
//! (PSRAM) and is the single source of truth for the picture (UI, later apps and screenshots).
//!
//! Also here: the picture of the crash screen, and screenshots of the framebuffer across the
//! cores. Boards and the panic handler use this module; it uses neither.
mod crash;
pub mod screen;

#[cfg_attr(board_display = "light", allow(unused_imports))] // (a light draws no crash screen)
pub use crash::draw_crash_text;

use alloc::{boxed::Box, vec};

use embedded_graphics_core::{
    Pixel,
    draw_target::DrawTarget,
    geometry::{OriginDimensions, Size},
    pixelcolor::{Rgb565, raw::RawU16},
    prelude::*,
    primitives::Rectangle,
};

/// A pixel in the panel's wire order (an RGB panel's stream takes the low byte first).
#[inline(always)]
pub const fn wire(v: u16) -> [u8; 2] {
    if cfg!(any(board_display = "rgb", board_display = "dsi")) {
        v.to_le_bytes()
    } else {
        v.to_be_bytes()
    }
}

/// A pixel from the panel's wire order.
#[inline(always)]
pub const fn from_wire(b: [u8; 2]) -> u16 {
    if cfg!(any(board_display = "rgb", board_display = "dsi")) {
        u16::from_le_bytes(b)
    } else {
        u16::from_be_bytes(b)
    }
}

pub struct FrameBuf {
    w: usize,
    h: usize,
    /// The pixels in blocks a DMA from PSRAM reads whole (an RGB panel's copies).
    blocks: Box<[Block]>,
}

/// 64 bytes, aligned as GDMA's largest external-memory block.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Block([u8; 64]);

impl FrameBuf {
    pub fn new(w: usize, h: usize) -> Self {
        let blocks = vec![Block([0; 64]); (w * h * 2).div_ceil(64)].into_boxed_slice();
        let mut fb = Self { w, h, blocks };
        // screenshots are taken from the other core through `screen`
        screen::register(fb.buf_mut().as_mut_ptr(), w, h);
        fb
    }
    #[inline]
    fn buf(&self) -> &[u8] {
        // SAFETY: the blocks' bytes, at least `w * h * 2` of them
        unsafe { core::slice::from_raw_parts(self.blocks.as_ptr().cast(), self.w * self.h * 2) }
    }
    #[inline]
    fn buf_mut(&mut self) -> &mut [u8] {
        // SAFETY: as `buf`
        unsafe {
            core::slice::from_raw_parts_mut(self.blocks.as_mut_ptr().cast(), self.w * self.h * 2)
        }
    }
    /// The picture of another framebuffer of the same size.
    #[cfg_attr(not(feature = "chip-esp32"), allow(dead_code))] // (Core2 only)
    pub fn copy_from(&mut self, other: &FrameBuf) {
        self.buf_mut().copy_from_slice(other.buf());
    }
    /// The bytes of `n` pixels starting at (x, y), in wire order.
    #[inline]
    #[cfg_attr(not(feature = "chip-esp32"), allow(dead_code))] // (Core2 only)
    pub fn row(&self, x: usize, y: usize, n: usize) -> &[u8] {
        let o = (y * self.w + x) * 2;
        &self.buf()[o..o + n * 2]
    }
    /// Whole rows `y0..y1`, in wire order.
    #[inline]
    #[cfg_attr(
        any(board_display = "light", board_display = "ssd1306", board_display = "st7305"),
        allow(dead_code)
    )]
    pub fn rows(&self, y0: usize, y1: usize) -> &[u8] {
        &self.buf()[y0 * self.w * 2..y1 * self.w * 2]
    }
    /// Pixel (x, y) as RGB565.
    #[allow(dead_code)]
    pub fn pixel(&self, x: usize, y: usize) -> u16 {
        let o = (y * self.w + x) * 2;
        from_wire([self.buf()[o], self.buf()[o + 1]])
    }
}

impl OriginDimensions for FrameBuf {
    fn size(&self) -> Size {
        Size::new(self.w as u32, self.h as u32)
    }
}

impl DrawTarget for FrameBuf {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
        &mut self,
        pixels: I,
    ) -> Result<(), Self::Error> {
        let (w, h, stride) = (self.w as i32, self.h as i32, self.w);
        let buf = self.buf_mut();
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && p.x < w && p.y < h {
                let raw = wire(RawU16::from(c).into_inner());
                let i = (p.y as usize * stride + p.x as usize) * 2;
                buf[i] = raw[0];
                buf[i + 1] = raw[1];
            }
        }
        Ok(())
    }

    // (a pixel is two byte stores: a `copy_from_slice` of two bytes is a call of `memcpy` in
    // this crate's `z` build, and these loops are the APP core's hottest code in a call;
    // docs/decisions/image-size.md)
    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        let area = area.intersection(&self.bounding_box());
        let raw = wire(RawU16::from(color).into_inner());
        let (x0, w, stride) = (area.top_left.x as usize, area.size.width as usize, self.w);
        let buf = self.buf_mut();
        for y in area.rows() {
            let o = (y as usize * stride + x0) * 2;
            for px in buf[o..o + w * 2].chunks_exact_mut(2) {
                px[0] = raw[0];
                px[1] = raw[1];
            }
        }
        Ok(())
    }

    fn fill_contiguous<I: IntoIterator<Item = Rgb565>>(
        &mut self,
        area: &Rectangle,
        colors: I,
    ) -> Result<(), Self::Error> {
        let (w, h, stride) = (self.w as i32, self.h as i32, self.w);
        let buf = self.buf_mut();
        let (x0, y0) = (area.top_left.x, area.top_left.y);
        let (aw, ah) = (area.size.width as i32, area.size.height as i32);
        let mut it = colors.into_iter();
        if x0 >= 0 && y0 >= 0 && x0 + aw <= w && y0 + ah <= h {
            // the common case: entirely on screen, no per-pixel clipping
            for y in y0..y0 + ah {
                let o = (y as usize * stride + x0 as usize) * 2;
                for px in buf[o..o + aw as usize * 2].chunks_exact_mut(2) {
                    let Some(c) = it.next() else { return Ok(()) };
                    let raw = wire(RawU16::from(c).into_inner());
                    px[0] = raw[0];
                    px[1] = raw[1];
                }
            }
        } else {
            for y in y0..y0 + ah {
                for x in x0..x0 + aw {
                    let Some(c) = it.next() else { return Ok(()) };
                    if x >= 0 && y >= 0 && x < w && y < h {
                        let i = (y as usize * stride + x as usize) * 2;
                        let raw = wire(RawU16::from(c).into_inner());
                        buf[i] = raw[0];
                        buf[i + 1] = raw[1];
                    }
                }
            }
        }
        Ok(())
    }
}
