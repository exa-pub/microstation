//! The picture on the glass: the whole frame is drawn into a 1-bit
//! picture of its own and compared with the last one handed out. Only a picture that differs
//! reaches the board's framebuffer, as the rectangle around what changed: no state change, no
//! new frame, whatever the events said. A screen change asks the panel for a full refresh.
//! The app's area (a home app's strip, the foreground app) is the app's: never painted here.

use alloc::vec;
use alloc::vec::Vec;
use core::mem::Discriminant;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{Point, Size};
use embedded_graphics_core::pixelcolor::{Rgb565, RgbColor};
use embedded_graphics_core::primitives::Rectangle;
use uikit::canvas::Surface;
use uikit::Color;
use uimodel::{AppOwner, AppSurface, Dirty, Rect};

use crate::{Paper, Screen};

/// The picture, one bit a pixel (1 = ink), rows of `w` pixels.
struct Bits {
    bits: Vec<u8>,
    w: i32,
    h: i32,
}

impl Bits {
    fn new(w: i32, h: i32) -> Self {
        Self {
            bits: vec![0; (w * h) as usize / 8],
            w,
            h,
        }
    }

    // (whole pages go through these two in one step beside the audio: by the byte, as most of a
    // page is plain)

    /// Pixels `from..to` (not empty): ink or paper.
    fn put(&mut self, from: usize, to: usize, ink: bool) {
        let fill = if ink { 0xFF } else { 0 };
        let (a, b) = (from / 8, to / 8);
        // (the first byte's bits from `from` on, the last one's before `to`)
        let (head, tail) = (0xFFu8 << (from % 8), !(0xFFu8 << (to % 8)));
        let mut set = |at: usize, mask: u8| {
            let v = &mut self.bits[at];
            *v = *v & !mask | fill & mask;
        };
        if a == b {
            return set(a, head & tail);
        }
        set(a, head);
        if tail != 0 {
            set(b, tail);
        }
        self.bits[a + 1..b].fill(fill);
    }

    /// Where the run of one colour that starts at pixel `from` ends, at most `to`; is it ink.
    fn run_from(&self, from: usize, to: usize) -> (usize, bool) {
        let ink = self.bits[from / 8] & (1 << (from % 8)) != 0;
        let same = if ink { 0xFF } else { 0 };
        let mut i = from;
        while i < to {
            let other = (self.bits[i / 8] ^ same) >> (i % 8);
            if other != 0 {
                return ((i + other.trailing_zeros() as usize).min(to), ink);
            }
            i = (i / 8 + 1) * 8;
        }
        (to, ink)
    }

    fn span(&mut self, x: i32, y: i32, w: i32, ink: bool) {
        if !(0..self.h).contains(&y) {
            return;
        }
        let (x0, x1) = (x.max(0), (x + w).min(self.w));
        if x0 < x1 {
            let row = y * self.w;
            self.put((row + x0) as usize, (row + x1) as usize, ink);
        }
    }
}

fn ink(c: Color) -> bool {
    let (r, g, b) = c.to_rgb888();
    u32::from(r) + u32::from(g) + u32::from(b) < 384
}

impl Surface for Bits {
    fn fill(&mut self, r: Rect, c: Color) {
        let ink = ink(c);
        for y in r.y..r.bottom() {
            self.span(r.x, y, r.w, ink);
        }
    }

    fn run(&mut self, x: i32, y: i32, px: &[Color]) {
        for (i, &c) in px.iter().enumerate() {
            self.span(x + i as i32, y, 1, ink(c));
        }
    }
}

/// What the last picture was, for "a new screen".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Kind {
    screen: Discriminant<Screen>,
    /// A backend dialog or the "Hey Grok" card covers it.
    overlay: bool,
}

/// The frame's state in [`Paper`].
#[derive(Debug, Clone, Default)]
pub(crate) struct Frame {
    /// The picture last handed out.
    shown: Option<Vec<u8>>,
    /// Something may have changed since.
    pub dirty: bool,
    kind: Option<Kind>,
    /// The last frame showed a new screen.
    changed: bool,
    /// Where the app drew last, and how often the area changed hands.
    app: Option<Rect>,
    generation: u32,
}

impl Paper {
    /// Something may have changed on the glass since the last [`Paper::frame`].
    pub fn needs_render(&self) -> bool {
        self.f.dirty || self.f.shown.is_none()
    }

    /// Draw what changed into the board's framebuffer (the glass's size); the rectangle to
    /// flush, or none when the picture is what it was.
    pub fn frame<D: DrawTarget<Color = Rgb565>>(&mut self, fb: &mut D) -> Dirty {
        let g = self.glass;
        let bounds = Rect::new(0, 0, g.w, g.h);
        let mut dirty = Dirty::new(bounds);
        self.f.dirty = false;
        let mut bits = Bits::new(g.w, g.h);
        self.draw(&mut bits);
        let app = self.app_area();
        let app_moved = app != self.f.app;
        if app_moved {
            self.f.app = app;
            self.f.generation = self.f.generation.wrapping_add(1);
        }
        // What changed (the whole picture where the app's area moved: what the app left there
        // is in the framebuffer, not in the last picture).
        let changed = match &self.f.shown {
            Some(old) if !app_moved => changed_box(old, &bits.bits, g.w, g.h),
            _ => Some(bounds),
        };
        let Some(r) = changed else {
            return dirty;
        };
        let kind = Kind {
            screen: core::mem::discriminant(&self.screen),
            overlay: self.dialog() || self.data.wake_call.is_some(),
        };
        // A new screen is the moment for a full refresh, but not on the way into a call or
        // push-to-talk: those are read at once (their way out gets one).
        self.f.changed = self.f.kind.is_some_and(|k| k != kind)
            && !matches!(self.screen, Screen::Call | Screen::Talk);
        self.f.kind = Some(kind);
        blit(fb, &bits, r, app);
        self.f.shown = Some(bits.bits);
        dirty.add(r);
        dirty
    }

    /// The last [`Paper::frame`] showed a new screen (once).
    pub fn screen_changed(&mut self) -> bool {
        core::mem::take(&mut self.f.changed)
    }

    /// Where an app may draw right now.
    pub fn app_surface(&self) -> Option<AppSurface> {
        let rect = self.app_area()?;
        let owner = if self.screen == Screen::App {
            AppOwner::Foreground
        } else {
            AppOwner::Home
        };
        Some(AppSurface {
            rect,
            generation: self.f.generation,
            owner,
        })
    }
}

/// The rectangle around the pixels that differ.
fn changed_box(old: &[u8], new: &[u8], w: i32, h: i32) -> Option<Rect> {
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, -1, -1);
    for (byte, (a, b)) in old.iter().zip(new).enumerate() {
        let diff = a ^ b;
        if diff == 0 {
            continue;
        }
        for bit in 0..8 {
            if diff & (1 << bit) != 0 {
                let i = (byte * 8 + bit) as i32;
                let (x, y) = (i % w, i / w);
                (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
            }
        }
    }
    (x1 >= 0).then(|| Rect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1))
}

/// Copy `r` of the picture into the framebuffer, around the app's area.
fn blit<D: DrawTarget<Color = Rgb565>>(fb: &mut D, bits: &Bits, r: Rect, app: Option<Rect>) {
    for y in r.y..r.bottom() {
        let mut spans = [(r.x, r.right()), (0, 0)];
        if let Some(a) = app.filter(|a| y >= a.y && y < a.bottom()) {
            spans = [(r.x, r.right().min(a.x)), (r.x.max(a.right()), r.right())];
        }
        for (x0, x1) in spans {
            let row = y * bits.w;
            let mut x = x0;
            while x < x1 {
                let (end, ink) = bits.run_from((row + x) as usize, (row + x1) as usize);
                let end = end as i32 - row;
                let run = Rectangle::new(Point::new(x, y), Size::new((end - x) as u32, 1));
                let color = if ink { Rgb565::BLACK } else { Rgb565::WHITE };
                let _ = fb.fill_solid(&run, color);
                x = end;
            }
        }
    }
}
