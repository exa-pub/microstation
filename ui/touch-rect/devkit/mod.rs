//! Host-side development kit shared by the tests and examples: an RGB565
//! framebuffer `DrawTarget`, PNG I/O and the catalogue of screen scenarios.
#![allow(dead_code, non_snake_case)]

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{OriginDimensions, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::{Pixel, RawData};
use embedded_graphics_core::primitives::Rectangle;

pub mod scenes;

/// An RGB565 framebuffer that counts what is written to it.
#[derive(Clone)]
pub struct Fb {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u16>,
    /// Pixels written since the last `reset_stats`.
    pub written: u64,
    /// Draw calls since the last `reset_stats`.
    pub calls: u64,
}

impl Fb {
    pub fn new(w: usize, h: usize) -> Self {
        // A loud colour so that pixels a screen forgot to paint stand out.
        Self {
            w,
            h,
            px: vec![0xF81F; w * h],
            written: 0,
            calls: 0,
        }
    }

    pub fn reset_stats(&mut self) {
        self.written = 0;
        self.calls = 0;
    }

    pub fn rgb(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.w * self.h * 3);
        for &p in &self.px {
            let (r, g, b) = uikit::Color(p).to_rgb888();
            out.extend_from_slice(&[r, g, b]);
        }
        out
    }
}

impl OriginDimensions for Fb {
    fn size(&self) -> Size {
        Size::new(self.w as u32, self.h as u32)
    }
}

impl DrawTarget for Fb {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
        &mut self,
        pixels: I,
    ) -> Result<(), Self::Error> {
        self.calls += 1;
        let (W, H) = (self.w, self.h);
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && (p.x as usize) < W && (p.y as usize) < H {
                self.px[p.y as usize * W + p.x as usize] = RawU16::from(c).into_inner();
                self.written += 1;
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        self.calls += 1;
        let (W, H) = (self.w, self.h);
        let c = RawU16::from(color).into_inner();
        let x0 = area.top_left.x.max(0) as usize;
        let y0 = area.top_left.y.max(0) as usize;
        let x1 = ((area.top_left.x + area.size.width as i32).max(0) as usize).min(W);
        let y1 = ((area.top_left.y + area.size.height as i32).max(0) as usize).min(H);
        if x1 <= x0 {
            return Ok(());
        }
        for y in y0..y1 {
            self.px[y * W + x0..y * W + x1].fill(c);
            self.written += (x1 - x0) as u64;
        }
        Ok(())
    }

    fn fill_contiguous<I: IntoIterator<Item = Rgb565>>(
        &mut self,
        area: &Rectangle,
        colors: I,
    ) -> Result<(), Self::Error> {
        self.calls += 1;
        let (W, H) = (self.w, self.h);
        let mut it = colors.into_iter();
        for y in area.top_left.y..area.top_left.y + area.size.height as i32 {
            for x in area.top_left.x..area.top_left.x + area.size.width as i32 {
                let Some(c) = it.next() else { return Ok(()) };
                if x >= 0 && y >= 0 && (x as usize) < W && (y as usize) < H {
                    self.px[y as usize * W + x as usize] = RawU16::from(c).into_inner();
                    self.written += 1;
                }
            }
        }
        Ok(())
    }
}

/// Write an RGB8 image.
pub fn write_png(path: &Path, w: usize, h: usize, rgb: &[u8]) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    let file = BufWriter::new(File::create(path).unwrap());
    let mut enc = png::Encoder::new(file, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Best);
    let mut wr = enc.write_header().unwrap();
    wr.write_image_data(rgb).unwrap();
}

/// Read an RGB8 image written by [`write_png`].
pub fn read_png(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    let dec = png::Decoder::new(File::open(path).ok()?);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    Some((info.width as usize, info.height as usize, buf))
}

/// Nearest-neighbour upscale of an RGB8 image.
pub fn upscale(w: usize, h: usize, rgb: &[u8], k: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * 3 * k * k);
    for y in 0..h {
        let row = &rgb[y * w * 3..(y + 1) * w * 3];
        let mut wide = Vec::with_capacity(w * 3 * k);
        for x in 0..w {
            for _ in 0..k {
                wide.extend_from_slice(&row[x * 3..x * 3 + 3]);
            }
        }
        for _ in 0..k {
            out.extend_from_slice(&wide);
        }
    }
    out
}

pub fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn snapshot_dir() -> PathBuf {
    crate_dir().join("snapshots")
}

/// Which scenes a board's snapshot set contains.
#[derive(Clone, Copy)]
pub enum Set {
    All,
    Named(&'static [&'static str]),
}

impl Set {
    pub fn has(&self, s: &scenes::Scene) -> bool {
        match self {
            Set::All => true,
            Set::Named(names) => names.contains(&s.name),
        }
    }
}

/// What every screen class shows in its snapshot set: one of each kind of screen.
pub const CLASS_SET: &[&str] = &[
    "home_clock",
    "home_app",
    "bots_list",
    "chat",
    "dictate_recording",
    "call_listening",
    "call_speaking",
    "settings",
    "wifi_list",
    "wifi_sonic_waiting",
    "wifi_failed",
    "signin_code",
    "signin_failed",
    "permission",
    "update_install",
];

/// A touch screen without keys, its corners rounded by `radius`.
const fn touch(w: u16, h: u16, radius: u16) -> uimodel::ScreenDesc {
    uimodel::ScreenDesc {
        corner_radius: radius,
        ..uimodel::ScreenDesc::touch_only(w, h)
    }
}

/// The boards the snapshot sets are rendered for: the full set on the Core2, and one of each
/// kind of screen on the touch screens of the other classes (without keys: the S3 boards'
/// keys are BOOT and the like). (The e-paper board's screens are `ui/epaper`'s, with their
/// own snapshots.)
pub fn boards() -> Vec<(&'static str, uimodel::ScreenDesc, Set)> {
    vec![
        ("core2", uimodel::ScreenDesc::CORE2_V13, Set::All),
        // compact: 1.54" square
        ("240x240", touch(240, 240, 0), Set::Named(CLASS_SET)),
        // portrait: 1.83" with rounded corners, 2.0"/2.8"
        ("240x284-r40", touch(240, 284, 40), Set::Named(CLASS_SET)),
        ("240x320", touch(240, 320, 0), Set::Named(CLASS_SET)),
        // landscape: the S3-BOX family
        ("320x240", touch(320, 240, 0), Set::Named(CLASS_SET)),
        // large: 3.5" both ways, and a square
        ("320x480", touch(320, 480, 0), Set::Named(CLASS_SET)),
        ("480x320", touch(480, 320, 0), Set::Named(CLASS_SET)),
        ("360x360", touch(360, 360, 0), Set::Named(CLASS_SET)),
        // a bar: the 3.49" (AXS15231B)
        ("172x640", touch(172, 640, 0), Set::Named(CLASS_SET)),
    ]
}

/// Tile screenshots into one image with a caption strip under each.
pub fn contact_sheet(
    shots: &[(&str, Vec<u8>)],
    w: usize,
    h: usize,
    cols: usize,
) -> (usize, usize, Vec<u8>) {
    use uikit::canvas::{Canvas, Target};
    let pad = 10;
    let cap = 18;
    let rows = shots.len().div_ceil(cols);
    let sw = pad + cols * (w + pad);
    let sh = pad + rows * (h + cap + pad);
    let mut sheet = vec![0x30u8; sw * sh * 3];
    for (i, (name, rgb)) in shots.iter().enumerate() {
        let x0 = pad + (i % cols) * (w + pad);
        let y0 = pad + (i / cols) * (h + cap + pad);
        for y in 0..h {
            let dst = ((y0 + y) * sw + x0) * 3;
            sheet[dst..dst + w * 3].copy_from_slice(&rgb[y * w * 3..(y + 1) * w * 3]);
        }
        // Caption rendered with the UI's own small font.
        let mut fb = Fb::new(w, cap);
        {
            let mut t = Target::new(&mut fb);
            let r = uikit::Rect::new(0, 0, w as i32, cap as i32);
            let mut c = Canvas::new(&mut t, r, &uikit::DARK);
            c.fill(r, uikit::Color::hex(0x303030));
            uikit::text::draw_str(
                &mut c,
                &uikit::font::SMALL,
                2,
                1,
                name,
                uikit::Color::hex(0xE0E0E0),
                uikit::Color::hex(0x303030),
            );
        }
        let crgb = fb.rgb();
        for y in 0..cap {
            let dst = ((y0 + h + y) * sw + x0) * 3;
            sheet[dst..dst + w * 3].copy_from_slice(&crgb[y * w * 3..(y + 1) * w * 3]);
        }
    }
    (sw, sh, sheet)
}

/// Read any 8-bit PNG as RGB, compositing transparency over `bg`.
pub fn read_png_rgb(path: &Path, bg: (u8, u8, u8)) -> Option<(usize, usize, Vec<u8>)> {
    let dec = png::Decoder::new(File::open(path).ok()?);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let (w, h) = (info.width as usize, info.height as usize);
    let n = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Indexed => return None,
    };
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 3);
    for px in buf.chunks_exact(n) {
        let (r, g, b, a) = match n {
            3 => (px[0], px[1], px[2], 255),
            4 => (px[0], px[1], px[2], px[3]),
            1 => (px[0], px[0], px[0], 255),
            _ => (px[0], px[0], px[0], px[1]),
        };
        let mix =
            |c: u8, bg: u8| ((c as u32 * a as u32 + bg as u32 * (255 - a as u32)) / 255) as u8;
        out.extend_from_slice(&[mix(r, bg.0), mix(g, bg.1), mix(b, bg.2)]);
    }
    Some((w, h, out))
}

/// An RGB image to compose review sheets on.
pub struct Sheet {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

impl Sheet {
    pub fn new(w: usize, h: usize, bg: (u8, u8, u8)) -> Self {
        let mut rgb = Vec::with_capacity(w * h * 3);
        for _ in 0..w * h {
            rgb.extend_from_slice(&[bg.0, bg.1, bg.2]);
        }
        Self { w, h, rgb }
    }

    /// Paste the `sw`×`sh` crop at (`sx`, `sy`) of an RGB image, scaled to
    /// `dw`×`dh` with area averaging, at (`x`, `y`).
    #[allow(clippy::too_many_arguments)]
    pub fn paste(
        &mut self,
        src: &(usize, usize, Vec<u8>),
        sx: usize,
        sy: usize,
        sw: usize,
        sh: usize,
        x: usize,
        y: usize,
        dw: usize,
        dh: usize,
    ) {
        let (w, h, px) = (src.0, src.1, &src.2);
        for j in 0..dh {
            for i in 0..dw {
                if x + i >= self.w || y + j >= self.h {
                    continue;
                }
                let (u0, u1) = (
                    sx + i * sw / dw,
                    (sx + (i + 1) * sw / dw).max(sx + i * sw / dw + 1),
                );
                let (v0, v1) = (
                    sy + j * sh / dh,
                    (sy + (j + 1) * sh / dh).max(sy + j * sh / dh + 1),
                );
                let mut acc = [0u32; 3];
                let mut n = 0u32;
                for v in v0..v1.min(h) {
                    for u in u0..u1.min(w) {
                        for (k, a) in acc.iter_mut().enumerate() {
                            *a += px[(v * w + u) * 3 + k] as u32;
                        }
                        n += 1;
                    }
                }
                let at = ((y + j) * self.w + x + i) * 3;
                for (k, a) in acc.iter().enumerate() {
                    if let Some(avg) = a.checked_div(n) {
                        self.rgb[at + k] = avg as u8;
                    }
                }
            }
        }
    }

    /// Paste a whole image scaled to `dw`×`dh`.
    pub fn paste_all(
        &mut self,
        src: &(usize, usize, Vec<u8>),
        x: usize,
        y: usize,
        dw: usize,
        dh: usize,
    ) {
        self.paste(src, 0, 0, src.0, src.1, x, y, dw, dh);
    }

    /// Draw with the UI's own canvas into a region (for labels and our
    /// renderings): the closure gets a canvas over a framebuffer of the
    /// region's size.
    pub fn draw(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        th: &'static uikit::Theme,
        f: impl FnOnce(&mut uikit::canvas::Canvas<'_>),
    ) {
        let mut fb = Fb::new(w, h);
        {
            let mut t = uikit::canvas::Target::new(&mut fb);
            let r = uikit::Rect::new(0, 0, w as i32, h as i32);
            let mut c = uikit::canvas::Canvas::new(&mut t, r, th);
            c.fill(r, th.bg);
            f(&mut c);
        }
        self.paste_all(&(w, h, fb.rgb()), x, y, w, h);
    }

    pub fn save(&self, path: &Path) {
        write_png(path, self.w, self.h, &self.rgb);
    }
}

/// Contact sheets and other pictures for review: under the repository's build directory.
pub fn artifacts_dir() -> PathBuf {
    let dir = crate_dir().join("../../.target/artifacts");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
