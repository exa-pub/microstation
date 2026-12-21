#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

pub mod layout;
mod screens;

use core::convert::Infallible;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;
use uifocus::{Core, Intent, Redraw, Screen};
use uikit::canvas::{Canvas, Surface, Target};
use uimodel::{
    Action, AppAreas, AppOwner, AppSurface, Dirty, Event, Frontend, Qr, Rect, Route, ScreenDesc,
};

use layout::Lay;

/// The compact frontend.
#[derive(Debug, Clone)]
pub struct Compact {
    /// The shared state machine.
    pub core: Core,
    /// The layout frame.
    pub lay: Lay,
    /// Where the app drew last, and how often the area changed hands.
    app: Option<Rect>,
    generation: u32,
}

impl Compact {
    /// The frontend for `desc`'s screen.
    pub fn new(desc: &ScreenDesc) -> Self {
        let lay = Lay::new(desc);
        let mut core = Core::new(
            desc,
            lay.chat_style(),
            (lay.sonic_qr().w, lay.signin_qr().0.w),
        );
        core.signin_pages = !lay.signin_qr().1;
        core.buttons_pages = screens::keys_card(&lay, desc.keys).pages.len();
        Self {
            core,
            lay,
            app: None,
            generation: 0,
        }
    }

    /// An intent at `now`, as a tap on an item would give (tests and tools).
    pub fn intent_at(&mut self, now: u32, i: Intent) -> Option<Action> {
        self.core.intent_at(now, i)
    }

    /// Draw the whole frame on any surface (a recording one gives the text runs).
    pub fn draw(&self, s: &mut dyn Surface) {
        let full = self.lay.full();
        for r in self.paint_rects(full) {
            let mut c = Canvas::new(s, r, &uikit::DARK);
            screens::draw(&mut c, self);
        }
    }

    /// The parts of `r` the UI paints: all but the app's area.
    fn paint_rects(&self, r: Rect) -> alloc::vec::Vec<Rect> {
        let mut out = alloc::vec::Vec::new();
        match self.app_area() {
            None => out.push(r),
            Some(a) => {
                let a = a.intersect(&r);
                if a.is_empty() {
                    out.push(r);
                } else {
                    out.push(Rect::new(r.x, r.y, r.w, a.y - r.y));
                    out.push(Rect::new(r.x, a.y, a.x - r.x, a.h));
                    out.push(Rect::new(a.right(), a.y, r.right() - a.right(), a.h));
                    out.push(Rect::new(r.x, a.bottom(), r.w, r.bottom() - a.bottom()));
                    out.retain(|r| !r.is_empty());
                }
            }
        }
        out
    }

    /// The rectangle an app draws itself, if any.
    pub fn app_area(&self) -> Option<Rect> {
        screens::app_area(self)
    }
}

impl Frontend for Compact {
    fn new(screen: &ScreenDesc) -> Self {
        Compact::new(screen)
    }

    fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action> {
        self.core.handle_at(now_ms, ev)
    }

    fn tick(&mut self, now_ms: u32) -> Option<Action> {
        self.core.tick(now_ms)
    }

    fn needs_render(&self) -> bool {
        self.core.redraw != Redraw::None
    }

    fn render<D: DrawTarget<Color = Rgb565, Error = Infallible>>(&mut self, fb: &mut D) -> Dirty {
        let full = self.lay.full();
        let mut dirty = Dirty::new(full);
        let app = self.app_area();
        if app != self.app {
            self.app = app;
            self.generation = self.generation.wrapping_add(1);
        }
        let area = match self.core.take_redraw() {
            Redraw::None => return dirty,
            Redraw::Meter => match screens::meter_rect(self) {
                Some(r) => r,
                None => full,
            },
            Redraw::All => full,
        };
        let mut t = Target::new(fb);
        for r in self.paint_rects(area) {
            let mut c = Canvas::new(&mut t, r, &uikit::DARK);
            screens::draw(&mut c, self);
            dirty.add(r);
        }
        dirty
    }

    fn tick_interval_ms(&self) -> Option<u32> {
        self.core.tick_interval_ms()
    }

    fn route(&self) -> Route {
        self.core.route()
    }

    fn app_surface(&self) -> Option<AppSurface> {
        let rect = self.app_area()?;
        let owner = if self.core.screen == Screen::App {
            AppOwner::Foreground
        } else {
            AppOwner::Home
        };
        Some(AppSurface {
            rect,
            generation: self.generation,
            owner,
        })
    }

    fn app_areas(screen: &ScreenDesc) -> AppAreas {
        let lay = Lay::new(screen);
        AppAreas {
            window: lay.body(),
            home: Some(screens::home_app_rect(&lay)),
        }
    }

    fn sonic_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        Qr::encode(url, Lay::new(screen).sonic_qr().w)
    }

    fn signin_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        Qr::encode(url, Lay::new(screen).signin_qr().0.w)
    }
}
