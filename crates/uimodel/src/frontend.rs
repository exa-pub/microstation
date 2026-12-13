//! The seam between the station and a board's screens: what the UI task needs of a frontend.
//!
//! A frontend is a state machine fed with events (input, view-model updates, time) that draws
//! into the framebuffer when its picture changed. Each board assembles its own (`boards/<id>/ui`)
//! and names it in its board module (`pub type Frontend = …`).

use core::convert::Infallible;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;

use crate::{Action, AppSurface, Dirty, Event, Qr, Rect, Route, ScreenDesc};

/// What the UI task drives, and what the station prepares for it on its other core.
pub trait Frontend {
    /// The frontend for this screen.
    fn new(screen: &ScreenDesc) -> Self;
    /// Feed one event stamped with the time it happened; at most one action back.
    fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action>;
    /// Let time pass (the tick the frontend asked for with [`Frontend::tick_interval_ms`]).
    fn tick(&mut self, now_ms: u32) -> Option<Action>;
    /// Something changed on screen since the last render.
    fn needs_render(&self) -> bool;
    /// Draw what changed; returns the rectangles to flush.
    fn render<D: DrawTarget<Color = Rgb565, Error = Infallible>>(&mut self, fb: &mut D) -> Dirty;
    /// When the frontend wants a tick (timers, animations), or `None`.
    fn tick_interval_ms(&self) -> Option<u32>;
    /// The screen on top.
    fn route(&self) -> Route;
    /// Where an app may draw right now.
    fn app_surface(&self) -> Option<AppSurface>;
    /// The last render replaced the whole picture: a good moment for a slow panel's full
    /// refresh (`Display::prefer_full`).
    fn screen_changed(&mut self) -> bool {
        false
    }

    /// Where this frontend puts apps on `screen` (the app service lays them out before any
    /// frontend exists).
    fn app_areas(screen: &ScreenDesc) -> AppAreas;
    /// The QR code of the sound receiver's page as this frontend shows it
    /// ([`crate::SonicModel::Invite`]), encoded by the station where it does not hold up the
    /// UI's task.
    fn sonic_qr(url: &str, screen: &ScreenDesc) -> Option<Qr>;
    /// The QR code of the sign-in page as this frontend shows it ([`crate::SignInModel::Code`]),
    /// encoded likewise; `None` when the frontend encodes its own.
    fn signin_qr(url: &str, screen: &ScreenDesc) -> Option<Qr>;
}

/// Where a frontend puts apps that are not fullscreen (a fullscreen app has the whole screen).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppAreas {
    /// A foreground app.
    pub window: Rect,
    /// The home app, when the frontend has a place of its own for it (whatever the app's
    /// manifest asks for); `None`: where any other app would go.
    pub home: Option<Rect>,
}
