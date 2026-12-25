//! The screens of a shared image with boards of two UI profiles (the ESP32-P4's: rectangular and
//! round touch screens): the board's, asked once per event and frame.
use core::convert::Infallible;

use embedded_graphics_core::{draw_target::DrawTarget, pixelcolor::Rgb565};
use uimodel::{Action, AppAreas, AppSurface, Dirty, Event, Qr, Route, ScreenDesc};

use super::{desc::board, table::Ui};

pub enum Frontend {
    TouchRect(ui_touch_rect::Ui),
    Round(ui_round::Round),
}

macro_rules! each {
    ($self:expr, $f:ident => $e:expr) => {
        match $self {
            Frontend::TouchRect($f) => $e,
            Frontend::Round($f) => $e,
        }
    };
}

/// A function of the profile's type.
macro_rules! of_board {
    ($f:ident($($arg:expr),*)) => {
        match board().ui {
            Ui::TouchRect => <ui_touch_rect::Ui as uimodel::Frontend>::$f($($arg),*),
            Ui::Round => <ui_round::Round as uimodel::Frontend>::$f($($arg),*),
        }
    };
}

impl uimodel::Frontend for Frontend {
    fn new(screen: &ScreenDesc) -> Self {
        match board().ui {
            Ui::TouchRect => Self::TouchRect(uimodel::Frontend::new(screen)),
            Ui::Round => Self::Round(uimodel::Frontend::new(screen)),
        }
    }
    fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action> {
        each!(self, f => uimodel::Frontend::handle_at(f, now_ms, ev))
    }
    fn tick(&mut self, now_ms: u32) -> Option<Action> {
        each!(self, f => uimodel::Frontend::tick(f, now_ms))
    }
    fn needs_render(&self) -> bool {
        each!(self, f => uimodel::Frontend::needs_render(f))
    }
    fn render<D: DrawTarget<Color = Rgb565, Error = Infallible>>(&mut self, fb: &mut D) -> Dirty {
        each!(self, f => uimodel::Frontend::render(f, fb))
    }
    fn tick_interval_ms(&self) -> Option<u32> {
        each!(self, f => uimodel::Frontend::tick_interval_ms(f))
    }
    fn route(&self) -> Route {
        each!(self, f => uimodel::Frontend::route(f))
    }
    fn app_surface(&self) -> Option<AppSurface> {
        each!(self, f => uimodel::Frontend::app_surface(f))
    }
    fn screen_changed(&mut self) -> bool {
        each!(self, f => uimodel::Frontend::screen_changed(f))
    }
    fn app_areas(screen: &ScreenDesc) -> AppAreas {
        of_board!(app_areas(screen))
    }
    fn sonic_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        of_board!(sonic_qr(url, screen))
    }
    fn signin_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        of_board!(signin_qr(url, screen))
    }
}
