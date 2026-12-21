//! The simulator's frontend: the screens of the board the world simulates, picked by its
//! screen and input class as the firmware picks a board's UI profile (`boarddesc`): no screen
//! `ui-headless`, a slow 1-bit screen `ui-epaper`, a fast one `ui-oled`, a round glass
//! `ui-round`, a touch screen `ui-touch-rect`, keys only `ui-compact`.

use core::convert::Infallible;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;
use uimodel::{Action, AppAreas, AppSurface, Dirty, Event, Frontend, Qr, Route, ScreenDesc};

/// One board's screens.
pub enum SimFrontend {
    /// `ui-touch-rect`.
    M5Core2(Box<ui_touch_rect::Ui>),
    /// `ui-epaper` on the boards' glasses: the 1.54", the 4.2", the 3.97" (drawn at half its
    /// resolution) and the 2.9" bar.
    WaveshareEpaper154(Box<ui_epaper::Paper>),
    Epaper400x300(Box<Epaper<400, 300>>),
    Epaper400x240(Box<Epaper<400, 240>>),
    Epaper296x128(Box<Epaper<296, 128>>),
    /// `ui-compact`.
    Compact(Box<ui_compact::Compact>),
    /// `ui-round`.
    Round(Box<ui_round::Round>),
    /// `ui-oled`.
    Oled(Box<ui_oled::Oled>),
    /// `ui-headless`.
    Headless(Box<ui_headless::Headless>),
}

type Epaper<const W: i32, const H: i32> = ui_epaper::Paper<ui_epaper::Size<W, H>>;

/// The profiles.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    TouchRect,
    Epaper,
    Epaper400x300,
    Epaper400x240,
    Epaper296x128,
    Compact,
    Round,
    Oled,
    Headless,
}

fn profile(screen: &ScreenDesc) -> Profile {
    match screen {
        s if s.headless() => Profile::Headless,
        s if s.color == uimodel::ColorClass::Mono && s.refresh == uimodel::RefreshClass::Fast => {
            Profile::Oled
        }
        s if s.color == uimodel::ColorClass::Mono => match (s.width, s.height) {
            (400, 300) => Profile::Epaper400x300,
            (400, 240) => Profile::Epaper400x240,
            (296, 128) => Profile::Epaper296x128,
            _ => Profile::Epaper,
        },
        s if s.round() => Profile::Round,
        s if s.touch => Profile::TouchRect,
        _ => Profile::Compact,
    }
}

macro_rules! each {
    ($self:expr, $f:ident => $e:expr) => {
        match $self {
            SimFrontend::M5Core2($f) => $e,
            SimFrontend::WaveshareEpaper154($f) => $e,
            SimFrontend::Epaper400x300($f) => $e,
            SimFrontend::Epaper400x240($f) => $e,
            SimFrontend::Epaper296x128($f) => $e,
            SimFrontend::Compact($f) => $e,
            SimFrontend::Round($f) => $e,
            SimFrontend::Oled($f) => $e,
            SimFrontend::Headless($f) => $e,
        }
    };
}

/// A function of the profile's type.
macro_rules! by_profile {
    ($screen:expr, $f:ident($($arg:expr),*)) => {
        match profile($screen) {
            Profile::Epaper => <ui_epaper::Paper>::$f($($arg),*),
            Profile::Epaper400x300 => Epaper::<400, 300>::$f($($arg),*),
            Profile::Epaper400x240 => Epaper::<400, 240>::$f($($arg),*),
            Profile::Epaper296x128 => Epaper::<296, 128>::$f($($arg),*),
            Profile::TouchRect => ui_touch_rect::Ui::$f($($arg),*),
            Profile::Compact => ui_compact::Compact::$f($($arg),*),
            Profile::Round => ui_round::Round::$f($($arg),*),
            Profile::Oled => ui_oled::Oled::$f($($arg),*),
            Profile::Headless => ui_headless::Headless::$f($($arg),*),
        }
    };
}

impl Frontend for SimFrontend {
    fn new(screen: &ScreenDesc) -> Self {
        match profile(screen) {
            Profile::Epaper => Self::WaveshareEpaper154(Box::new(Frontend::new(screen))),
            Profile::Epaper400x300 => Self::Epaper400x300(Box::new(Frontend::new(screen))),
            Profile::Epaper400x240 => Self::Epaper400x240(Box::new(Frontend::new(screen))),
            Profile::Epaper296x128 => Self::Epaper296x128(Box::new(Frontend::new(screen))),
            Profile::TouchRect => Self::M5Core2(Box::new(Frontend::new(screen))),
            Profile::Compact => Self::Compact(Box::new(Frontend::new(screen))),
            Profile::Round => Self::Round(Box::new(Frontend::new(screen))),
            Profile::Oled => Self::Oled(Box::new(Frontend::new(screen))),
            Profile::Headless => Self::Headless(Box::new(Frontend::new(screen))),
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
        by_profile!(screen, app_areas(screen))
    }

    fn sonic_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        by_profile!(screen, sonic_qr(url, screen))
    }

    fn signin_qr(url: &str, screen: &ScreenDesc) -> Option<Qr> {
        by_profile!(screen, signin_qr(url, screen))
    }
}
