//! Host-side kit shared by the tests and the example: an RGB565 framebuffer, PNG files, the
//! scene driver and the contact sheets.
#![allow(dead_code)]

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{OriginDimensions, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::{Pixel, RawData};
use embedded_graphics_core::primitives::Rectangle;

use uifocus::scenes::{Driver, Scene};
use uifocus::Intent;
use uimodel::{Action, Event, Frontend, Keys, ScreenDesc};

use ui_compact::Compact as Ui;

/// An RGB565 framebuffer.
#[derive(Clone)]
pub struct Fb {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u16>,
}

impl Fb {
    pub fn new(w: usize, h: usize) -> Self {
        // magenta: a pixel nobody painted stands out
        Self {
            w,
            h,
            px: vec![0xF81F; w * h],
        }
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
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && (p.x as usize) < self.w && (p.y as usize) < self.h {
                self.px[p.y as usize * self.w + p.x as usize] = RawU16::from(c).into_inner();
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        let c = RawU16::from(color).into_inner();
        let x0 = area.top_left.x.max(0) as usize;
        let y0 = area.top_left.y.max(0) as usize;
        let x1 = ((area.top_left.x + area.size.width as i32).max(0) as usize).min(self.w);
        let y1 = ((area.top_left.y + area.size.height as i32).max(0) as usize).min(self.h);
        if x1 <= x0 {
            return Ok(());
        }
        for y in y0..y1 {
            self.px[y * self.w + x0..y * self.w + x1].fill(c);
        }
        Ok(())
    }

    fn fill_contiguous<I: IntoIterator<Item = Rgb565>>(
        &mut self,
        area: &Rectangle,
        colors: I,
    ) -> Result<(), Self::Error> {
        let mut it = colors.into_iter();
        for y in area.top_left.y..area.top_left.y + area.size.height as i32 {
            for x in area.top_left.x..area.top_left.x + area.size.width as i32 {
                let Some(c) = it.next() else { return Ok(()) };
                if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
                    self.px[y as usize * self.w + x as usize] = RawU16::from(c).into_inner();
                }
            }
        }
        Ok(())
    }
}

pub fn write_png(path: &Path, w: usize, h: usize, rgb: &[u8]) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    let file = BufWriter::new(File::create(path).unwrap());
    let mut enc = png::Encoder::new(file, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Best);
    enc.write_header().unwrap().write_image_data(rgb).unwrap();
}

pub fn read_png(path: &Path) -> Option<(usize, usize, Vec<u8>)> {
    let dec = png::Decoder::new(File::open(path).ok()?);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    Some((info.width as usize, info.height as usize, buf))
}

pub fn snapshot_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("snapshots")
}

/// Where the contact sheets go: the repository's `.target/ui-shots/compact`.
pub fn shots_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.target/ui-shots/compact");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A screen without touch of this size and keys.
pub const fn screen(w: u16, h: u16, keys: Keys) -> ScreenDesc {
    ScreenDesc {
        width: w,
        height: h,
        corner_radius: 0,
        color: uimodel::ColorClass::Rgb565,
        refresh: uimodel::RefreshClass::Fast,
        touch: false,
        keys,
        key_names: uimodel::KeyNames::NONE,
        full_duplex: true,
    }
}

/// The sizes the profile is drawn for, each with the keys of a board of that size.
pub fn boards() -> Vec<(&'static str, ScreenDesc)> {
    vec![
        // AtomS3R, xingzhi cube 0.85", magiclick
        ("128x128", screen(128, 128, Keys::One)),
        // ATK-DNESP32S3M
        ("160x80", screen(160, 80, Keys::Three)),
        // du-chatx
        ("128x160", screen(128, 160, Keys::One)),
        // T-Display-like, freenove 1.14"
        ("240x135", screen(240, 135, Keys::Two)),
        // StickS3
        ("135x240", screen(135, 240, Keys::Two)),
        // the xiaozhi 1.54" boards: BOOT and two keys
        ("240x240", screen(240, 240, Keys::Three)),
        // assistantcore 1.83"-like
        ("280x240", screen(280, 240, Keys::Three)),
        // a bar
        ("284x76", screen(284, 76, Keys::Two)),
    ]
}

/// The buttons card of each key count, page by page, but the size's own first page (the
/// `buttons` scene): (name, frontend).
pub fn buttons_cards(desc: ScreenDesc) -> Vec<(String, Sim)> {
    let mut out = Vec::new();
    for (n, keys) in [(1, Keys::One), (2, Keys::Two), (3, Keys::Three)] {
        let mut sim = Sim::new(ScreenDesc { keys, ..desc }, true);
        sim.ev(Event::Go(uimodel::Route::Wifi));
        for page in 0..sim.ui.core.buttons_pages {
            if page > 0 {
                sim.intent(Intent::Next);
            }
            if keys == desc.keys && page == 0 {
                continue;
            }
            let name = match (n, page) {
                (1, 0) => String::from("buttons_1key"),
                (_, 0) => format!("buttons_{n}keys"),
                (1, _) => format!("buttons_1key_p{}", page + 1),
                _ => format!("buttons_{n}keys_p{}", page + 1),
            };
            out.push((name, sim.clone()));
        }
    }
    out
}

/// A surface that only records the lines of text drawn.
#[derive(Default)]
pub struct Texts(pub Vec<uikit::canvas::TextRun>);

impl uikit::canvas::Surface for Texts {
    fn fill(&mut self, _r: uikit::Rect, _c: uikit::Color) {}
    fn run(&mut self, _x: i32, _y: i32, _px: &[uikit::Color]) {}
    fn wants_text(&self) -> bool {
        true
    }
    fn text(&mut self, run: uikit::canvas::TextRun) {
        self.0.push(run);
    }
}

/// The frontend with a clock and a framebuffer.
#[derive(Clone)]
pub struct Sim {
    pub ui: Ui,
    pub fb: Fb,
    pub now: u32,
    pub actions: Vec<Action>,
    /// Check after every event that what was drawn equals a full repaint.
    pub check: bool,
}

impl Sim {
    pub fn new(desc: ScreenDesc, check: bool) -> Self {
        let mut s = Self {
            ui: <Ui as Frontend>::new(&desc),
            fb: Fb::new(desc.width as usize, desc.height as usize),
            now: 1000,
            actions: Vec::new(),
            check,
        };
        s.ev(Event::Tick(1000));
        s
    }

    fn drain(&mut self, a: Option<Action>) {
        self.actions.extend(a);
        while let Some(a) = Frontend::tick(&mut self.ui, self.now) {
            self.actions.push(a);
        }
        // (a full repaint is consistent by itself: the partial ones are checked)
        let partial = self.ui.core.redraw == uifocus::Redraw::Meter;
        Frontend::render(&mut self.ui, &mut self.fb);
        if self.check && partial {
            self.assert_consistent();
        }
    }

    /// A full repaint into a fresh buffer equals what the frontend drew (but the app's area).
    pub fn assert_consistent(&self) {
        let mut ui = self.ui.clone();
        ui.core.redraw = uifocus::Redraw::All;
        let mut full = self.fb.clone();
        Frontend::render(&mut ui, &mut full);
        if let Some(i) = full.px.iter().zip(&self.fb.px).position(|(a, b)| a != b) {
            panic!(
                "what was drawn differs from a full repaint at ({}, {}) on {:?}",
                i % self.fb.w,
                i / self.fb.w,
                self.ui.core.screen
            );
        }
    }

    pub fn scene(desc: ScreenDesc, scene: &Scene, check: bool) -> Self {
        let mut s = Self::new(desc, check);
        (scene.build)(&mut s);
        s
    }
}

impl Driver for Sim {
    fn ev(&mut self, e: Event) {
        let a = Frontend::handle_at(&mut self.ui, self.now, e);
        self.drain(a);
    }

    fn intent(&mut self, i: Intent) {
        let a = self.ui.intent_at(self.now, i);
        self.drain(a);
    }

    fn tick(&mut self, ms: u32) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(40);
            self.now += step;
            left -= step;
            self.ev(Event::Tick(self.now));
        }
    }

    fn paint_app(&mut self) {
        let Some(s) = Frontend::app_surface(&self.ui) else {
            return;
        };
        let r = s.rect;
        let mut t = uikit::canvas::Target::new(&mut self.fb);
        let mut c = uikit::canvas::Canvas::new(&mut t, r, &uikit::DARK);
        // a stand-in for the app: a sky and the time
        for y in r.y..r.bottom() {
            let k = ((y - r.y) * 255 / r.h.max(1)) as u8;
            c.fill(
                uikit::Rect::new(r.x, y, r.w, 1),
                uikit::Color::rgb(20, 40 + k / 4, 90 + k / 3),
            );
        }
        let f: &'static uikit::font::Font = if r.h >= 60 {
            &uikit::font::TITLE
        } else {
            &uikit::font::LABEL
        };
        uikit::text::label(
            &mut c,
            r,
            "−3 °C  ☁",
            f,
            uikit::Color::hex(0xF5F5F5),
            uikit::Color::rgb(20, 70, 130),
            uikit::text::Align::Center,
        );
    }
}

/// Tile screenshots into one image, a caption under each.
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
    let sw = pad + cols * (w.max(90) + pad);
    let sh = pad + rows * (h + cap + pad);
    let mut sheet = vec![0x30u8; sw * sh * 3];
    for (i, (name, rgb)) in shots.iter().enumerate() {
        let x0 = pad + (i % cols) * (w.max(90) + pad);
        let y0 = pad + (i / cols) * (h + cap + pad);
        for y in 0..h {
            let dst = ((y0 + y) * sw + x0) * 3;
            sheet[dst..dst + w * 3].copy_from_slice(&rgb[y * w * 3..(y + 1) * w * 3]);
        }
        let cw = w.max(90);
        let mut fb = Fb::new(cw, cap);
        {
            let mut t = Target::new(&mut fb);
            let r = uikit::Rect::new(0, 0, cw as i32, cap as i32);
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
            sheet[dst..dst + cw * 3].copy_from_slice(&crgb[y * cw * 3..(y + 1) * cw * 3]);
        }
    }
    (sw, sh, sheet)
}
