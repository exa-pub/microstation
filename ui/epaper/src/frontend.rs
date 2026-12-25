//! The board's screens as the station drives them (`uimodel::Frontend`).

use core::convert::Infallible;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;
use uimodel::{Action, AppAreas, AppSurface, Dirty, Event, Frontend, Qr, Route, ScreenDesc};

use crate::{Glass, Paper};

impl Frontend for Paper {
    fn new(screen: &ScreenDesc) -> Self {
        Paper {
            keys: screen.key_names,
            ..Paper::on_glass(Glass::of(screen))
        }
    }

    fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action> {
        Paper::handle_at(self, now_ms, ev)
    }

    fn tick(&mut self, now_ms: u32) -> Option<Action> {
        Paper::tick(self, now_ms)
    }

    fn needs_render(&self) -> bool {
        Paper::needs_render(self)
    }

    fn render<D: DrawTarget<Color = Rgb565, Error = Infallible>>(&mut self, fb: &mut D) -> Dirty {
        Paper::frame(self, fb)
    }

    fn tick_interval_ms(&self) -> Option<u32> {
        Paper::tick_interval_ms(self)
    }

    fn route(&self) -> Route {
        Paper::route(self)
    }

    fn app_surface(&self) -> Option<AppSurface> {
        Paper::app_surface(self)
    }

    fn screen_changed(&mut self) -> bool {
        Paper::screen_changed(self)
    }

    /// A foreground app between the status bar and the hint bar; the home app in the strip
    /// above Home's rows.
    fn app_areas(screen: &ScreenDesc) -> AppAreas {
        let g = Glass::of(screen);
        AppAreas {
            window: g.content(),
            home: Some(g.home_strip()),
        }
    }

    fn sonic_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        crate::screens::sonic_qr(Glass::of(screen), url)
    }

    /// The sign-in page encodes its own code, for its own box.
    fn signin_qr(_url: &str, _screen: &ScreenDesc) -> Option<Qr> {
        None
    }
}
