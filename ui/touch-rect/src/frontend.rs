//! The screens as the station drives them (`uimodel::Frontend`).

use core::convert::Infallible;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;
use uimodel::{Action, AppAreas, AppSurface, Dirty, Event, Frontend, Lang, Qr, Route, ScreenDesc};

use crate::layout::Lay;
use crate::Ui;

impl Frontend for Ui {
    fn new(screen: &ScreenDesc) -> Self {
        Ui::new(*screen, Lang::En)
    }

    fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action> {
        Ui::handle_at(self, now_ms, ev)
    }

    fn tick(&mut self, now_ms: u32) -> Option<Action> {
        self.handle(Event::Tick(now_ms))
    }

    fn needs_render(&self) -> bool {
        Ui::needs_render(self)
    }

    fn render<D: DrawTarget<Color = Rgb565, Error = Infallible>>(&mut self, fb: &mut D) -> Dirty {
        let Ok(dirty) = Ui::render(self, fb);
        dirty
    }

    fn tick_interval_ms(&self) -> Option<u32> {
        Ui::tick_interval_ms(self)
    }

    fn route(&self) -> Route {
        Ui::route(self)
    }

    fn app_surface(&self) -> Option<AppSurface> {
        Ui::app_surface(self)
    }

    /// A non-fullscreen app has the body below the status bar; so has the home app, minus
    /// the dock where there is one.
    fn app_areas(screen: &ScreenDesc) -> AppAreas {
        let lay = Lay::new(screen);
        AppAreas {
            window: lay.body(),
            home: (!lay.dock().is_empty()).then(|| crate::screens::home::Home::above_dock(&lay)),
        }
    }

    fn sonic_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        crate::sonic_qr(url, screen)
    }

    fn signin_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        crate::signin_qr(url, screen)
    }
}
