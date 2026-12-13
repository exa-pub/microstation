//! An RGB565 framebuffer for the host, with PNG output.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{OriginDimensions, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::{Pixel, RawData};
use embedded_graphics_core::primitives::Rectangle;

/// A plain RGB565 framebuffer.
#[derive(Clone, PartialEq, Eq)]
pub struct FrameBuf {
    /// Width.
    pub w: usize,
    /// Height.
    pub h: usize,
    /// Pixels, row-major.
    pub px: Vec<u16>,
}

impl FrameBuf {
    /// A framebuffer filled with a loud colour, so that pixels nobody painted stand out.
    pub fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            px: vec![0xF81F; w * h],
        }
    }

    /// The picture as RGB888.
    pub fn rgb(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.w * self.h * 3);
        for &p in &self.px {
            let (r, g, b) = uikit::Color(p).to_rgb888();
            out.extend_from_slice(&[r, g, b]);
        }
        out
    }

    /// The picture as 8-bit luminance (for QR decoding).
    pub fn luma(&self) -> Vec<u8> {
        self.px
            .iter()
            .map(|&p| {
                let (r, g, b) = uikit::Color(p).to_rgb888();
                ((r as u32 * 2 + g as u32 * 5 + b as u32) / 8) as u8
            })
            .collect()
    }

    /// Write the picture as a PNG file.
    pub fn save_png(&self, path: &Path) -> std::io::Result<()> {
        write_png(path, self.w, self.h, &self.rgb())
    }

    /// Copy a rectangle from another framebuffer of the same size.
    pub fn copy_rect(&mut self, from: &FrameBuf, r: uimodel::Rect) {
        let r = r.intersect(&uimodel::Rect::new(0, 0, self.w as i32, self.h as i32));
        for y in r.y..r.bottom() {
            let a = y as usize * self.w + r.x as usize;
            let b = a + r.w as usize;
            self.px[a..b].copy_from_slice(&from.px[a..b]);
        }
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
        let (w, h) = (self.w as i32, self.h as i32);
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && p.x < w && p.y < h {
                self.px[(p.y * w + p.x) as usize] = RawU16::from(c).into_inner();
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        let r = uimodel::Rect::from(*area).intersect(&uimodel::Rect::new(
            0,
            0,
            self.w as i32,
            self.h as i32,
        ));
        let c = RawU16::from(color).into_inner();
        for y in r.y..r.bottom() {
            let a = y as usize * self.w + r.x as usize;
            self.px[a..a + r.w as usize].fill(c);
        }
        Ok(())
    }

    fn fill_contiguous<I: IntoIterator<Item = Rgb565>>(
        &mut self,
        area: &Rectangle,
        colors: I,
    ) -> Result<(), Self::Error> {
        let (w, h) = (self.w as i32, self.h as i32);
        let mut it = colors.into_iter();
        for y in area.top_left.y..area.top_left.y + area.size.height as i32 {
            for x in area.top_left.x..area.top_left.x + area.size.width as i32 {
                let Some(c) = it.next() else { return Ok(()) };
                if x >= 0 && y >= 0 && x < w && y < h {
                    self.px[(y * w + x) as usize] = RawU16::from(c).into_inner();
                }
            }
        }
        Ok(())
    }
}

/// Write an RGB888 image as PNG.
pub fn write_png(path: &Path, w: usize, h: usize, rgb: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = BufWriter::new(File::create(path)?);
    let mut enc = png::Encoder::new(file, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(std::io::Error::other)?;
    wr.write_image_data(rgb).map_err(std::io::Error::other)
}

/// Read a PNG as (width, height, RGB888). Grey and palette images are expanded; alpha is dropped.
pub fn read_png(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    let mut dec = png::Decoder::new(File::open(path).ok()?);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let (w, h) = (info.width as usize, info.height as usize);
    let rgb = match info.color_type {
        png::ColorType::Rgb => buf,
        png::ColorType::Rgba => buf
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g]).collect(),
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0]])
            .collect(),
        png::ColorType::Indexed => return None,
    };
    Some((w, h, rgb))
}
