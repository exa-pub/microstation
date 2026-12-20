#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

pub mod geom;
pub mod layout;
mod screens;

use core::convert::Infallible;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;
use uifocus::{Core, Intent, Redraw, Screen};
use uikit::canvas::{Canvas, Surface, Target};
use uimodel::{
    Action, AppAreas, AppOwner, AppSurface, Dirty, Event, Frontend, Qr, Rect, Route, ScreenDesc,
    TouchPhase,
};

use layout::Lay;

/// A finger is down.
#[derive(Debug, Clone, Copy)]
struct Finger {
    x0: i32,
    y0: i32,
    /// Where the last step of a swipe was taken.
    y: i32,
    /// It moved: not a tap.
    moved: bool,
    /// It went down on an app's area: everything of it is the app's.
    app: bool,
}

/// A swipe this far turns a list by a row.
const STEP_MIN: i32 = 24;
/// A finger that moved less than this tapped.
const SLOP: i32 = 10;

/// The round frontend.
#[derive(Debug, Clone)]
pub struct Round {
    /// The shared state machine.
    pub core: Core,
    /// The layout.
    pub lay: Lay,
    finger: Option<Finger>,
    /// Where the app drew last, and how often the area changed hands.
    app: Option<Rect>,
    generation: u32,
}

impl Round {
    /// The frontend for `desc`'s screen.
    pub fn new(desc: &ScreenDesc) -> Self {
        let lay = Lay::new(desc);
        let core = Core::new(
            desc,
            lay.chat_style(),
            (lay.sonic_qr().w, lay.signin_qr().w),
        );
        Self {
            core,
            lay,
            finger: None,
            app: None,
            generation: 0,
        }
    }

    /// An intent at `now`, as a tap on an item gives it.
    pub fn intent_at(&mut self, now: u32, i: Intent) -> Option<Action> {
        self.core.intent_at(now, i)
    }

    /// Draw the whole frame on any surface.
    pub fn draw(&self, s: &mut dyn Surface) {
        for r in self.paint_rects(self.lay.full()) {
            let mut c = Canvas::new(s, r, &uikit::DARK);
            screens::draw(&mut c, self);
        }
    }

    /// The parts of `r` the UI paints: all but the app's area.
    fn paint_rects(&self, r: Rect) -> alloc::vec::Vec<Rect> {
        let mut out = alloc::vec::Vec::new();
        match self
            .app_area()
            .map(|a| a.intersect(&r))
            .filter(|a| !a.is_empty())
        {
            None => out.push(r),
            Some(a) => {
                out.push(Rect::new(r.x, r.y, r.w, a.y - r.y));
                out.push(Rect::new(r.x, a.y, a.x - r.x, a.h));
                out.push(Rect::new(a.right(), a.y, r.right() - a.right(), a.h));
                out.push(Rect::new(r.x, a.bottom(), r.w, r.bottom() - a.bottom()));
                out.retain(|r| !r.is_empty());
            }
        }
        out
    }

    /// The rectangle an app draws itself, if any.
    pub fn app_area(&self) -> Option<Rect> {
        screens::app_area(self)
    }

    /// Lists and the chat turn with a vertical swipe.
    fn swipes(&self) -> bool {
        !self.core.dialog()
            && matches!(
                self.core.screen,
                Screen::Wifi { sonic: false, .. }
                    | Screen::Bots { .. }
                    | Screen::Settings { .. }
                    | Screen::TimeZone { .. }
                    | Screen::About { .. }
                    | Screen::Chat(_)
            )
    }

    fn touch(&mut self, now: u32, phase: TouchPhase, x: i32, y: i32) -> Option<Action> {
        match phase {
            TouchPhase::Down => {
                let app = self.app_area().is_some_and(|a| a.contains(x, y));
                self.finger = Some(Finger {
                    x0: x,
                    y0: y,
                    y,
                    moved: false,
                    app,
                });
                if app {
                    return self.app_touch(now, phase, x, y);
                }
                // (a touch cancels the "Hey Grok" card)
                if self.core.data.wake_call.is_some() {
                    self.finger = None;
                    return self.core.intent_at(now, Intent::Select);
                }
                None
            }
            TouchPhase::Move => {
                let swipes = self.swipes();
                let f = self.finger.as_mut()?;
                if f.app {
                    return self.app_touch(now, phase, x, y);
                }
                if (x - f.x0).abs() > SLOP || (y - f.y0).abs() > SLOP {
                    f.moved = true;
                }
                let step = (self.lay.carousel().1).max(STEP_MIN);
                let dy = y - f.y;
                if swipes && dy.abs() >= step && (x - f.x0).abs() < (y - f.y0).abs() {
                    f.y += step * dy.signum();
                    // the finger pulls the list: down shows what is above
                    let i = if dy > 0 { Intent::Prev } else { Intent::Next };
                    return self.core.intent_at(now, i);
                }
                None
            }
            TouchPhase::Up | TouchPhase::Cancel => {
                let f = self.finger.take()?;
                if f.app {
                    return self.app_touch(now, phase, x, y);
                }
                if phase == TouchPhase::Cancel {
                    return None;
                }
                let (dx, dy) = (x - f.x0, y - f.y0);
                if f.moved {
                    // a swipe to the right goes back
                    if dx > self.lay.r / 3 && dy.abs() < dx / 2 {
                        return self.core.intent_at(now, Intent::Back);
                    }
                    return None;
                }
                let hit = screens::targets(self)
                    .into_iter()
                    .find(|(r, _)| r.contains(x, y))
                    .map(|(_, i)| i);
                match hit {
                    Some(i) => self.core.intent_at(now, i),
                    // (a tap elsewhere during a call cuts the bot short)
                    None if matches!(self.core.screen, Screen::Call { .. }) => {
                        self.core.intent_at(now, Intent::Next)
                    }
                    None => None,
                }
            }
        }
    }

    fn app_touch(&mut self, now: u32, phase: TouchPhase, x: i32, y: i32) -> Option<Action> {
        self.core.emit(Action::AppTouch {
            phase,
            x: x as i16,
            y: y as i16,
        });
        self.core.tick(now)
    }
}

impl Frontend for Round {
    fn new(screen: &ScreenDesc) -> Self {
        Round::new(screen)
    }

    fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action> {
        match ev {
            Event::Touch { phase, x, y } => {
                let a = self.touch(now_ms, phase, x as i32, y as i32);
                a.or_else(|| self.core.tick(now_ms))
            }
            ev => self.core.handle_at(now_ms, ev),
        }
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
            Redraw::Meter => screens::meter_rect(self).unwrap_or(full),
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
            window: screens::app_window(&lay),
            home: Some(screens::home_app_rect(&lay)),
        }
    }

    fn sonic_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        Qr::encode(url, Lay::new(screen).sonic_qr().w)
    }

    fn signin_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        Qr::encode(url, Lay::new(screen).signin_qr().w)
    }
}
