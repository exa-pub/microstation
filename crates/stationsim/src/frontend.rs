//! The simulator's frontend: the screens of the board the world simulates, picked by its
//! screen as the firmware's board module picks them by type (two keys: the Waveshare
//! e-paper board's; anything else: the Core2's).

use core::convert::Infallible;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;
use uimodel::{Action, AppAreas, AppSurface, Dirty, Event, Frontend, Keys, Qr, Route, ScreenDesc};

/// One board's screens.
pub enum SimFrontend {
    /// `ui-touch-rect`.
    M5Core2(Box<ui_touch_rect::Ui>),
    /// `ui-epaper`.
    WaveshareEpaper154(Box<ui_epaper::Paper>),
}

fn paper(screen: &ScreenDesc) -> bool {
    screen.keys == Keys::Two
}

macro_rules! each {
    ($self:expr, $f:ident => $e:expr) => {
        match $self {
            SimFrontend::M5Core2($f) => $e,
            SimFrontend::WaveshareEpaper154($f) => $e,
        }
    };
}

impl Frontend for SimFrontend {
    fn new(screen: &ScreenDesc) -> Self {
        if paper(screen) {
            Self::WaveshareEpaper154(Box::new(Frontend::new(screen)))
        } else {
            Self::M5Core2(Box::new(Frontend::new(screen)))
        }
    }

    fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action> {
        each!(self, f => Frontend::handle_at(&mut **f, now_ms, ev))
    }

    fn tick(&mut self, now_ms: u32) -> Option<Action> {
        each!(self, f => Frontend::tick(&mut **f, now_ms))
    }

    fn needs_render(&self) -> bool {
        each!(self, f => Frontend::needs_render(&**f))
    }

    fn render<D: DrawTarget<Color = Rgb565, Error = Infallible>>(&mut self, fb: &mut D) -> Dirty {
        each!(self, f => Frontend::render(&mut **f, fb))
    }

    fn tick_interval_ms(&self) -> Option<u32> {
        each!(self, f => Frontend::tick_interval_ms(&**f))
    }

    fn route(&self) -> Route {
        each!(self, f => Frontend::route(&**f))
    }

    fn app_surface(&self) -> Option<AppSurface> {
        each!(self, f => Frontend::app_surface(&**f))
    }

    fn screen_changed(&mut self) -> bool {
        each!(self, f => Frontend::screen_changed(&mut **f))
    }

    fn app_areas(screen: &ScreenDesc) -> AppAreas {
        if paper(screen) {
            ui_epaper::Paper::app_areas(screen)
        } else {
            ui_touch_rect::Ui::app_areas(screen)
        }
    }

    fn sonic_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        if paper(screen) {
            ui_epaper::Paper::sonic_qr(url, screen)
        } else {
            ui_touch_rect::Ui::sonic_qr(url, screen)
        }
    }

    fn signin_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        if paper(screen) {
            ui_epaper::Paper::signin_qr(url, screen)
        } else {
            ui_touch_rect::Ui::signin_qr(url, screen)
        }
    }
}
