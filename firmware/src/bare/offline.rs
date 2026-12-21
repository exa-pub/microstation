//! What the bring-up image has none of: radio, network, power controller, screen. Each says
//! so the way the station expects of a device that is absent (`Offline`, no battery, an empty
//! picture), and the UI is a frontend that only remembers the route the station asked for: the
//! UI task logs it.
use core::convert::Infallible;

use embedded_graphics_core::{
    Pixel,
    draw_target::DrawTarget,
    geometry::{OriginDimensions, Size},
    pixelcolor::Rgb565,
};
use station::platform::{
    Battery, Connection, Credentials, Display, Endpoint, LinkStatus, Net, NetError, Power,
    Screen, Wifi, WifiError, WifiEvent,
};
use uimodel::{
    Action, AppAreas, AppSurface, Dirty, Event, Frontend, Qr, Rect, Route, ScreenDesc,
};

/// No radio: the link is down for good; a scan or a join is refused.
pub struct NoWifi;

/// The driver error of a radio that is not there.
const NO_RADIO: i32 = -1;

impl Wifi for NoWifi {
    async fn scan(&mut self) -> Result<(), WifiError> {
        Err(WifiError::Driver(NO_RADIO))
    }
    async fn connect(&mut self, _creds: &Credentials) -> Result<(), WifiError> {
        Err(WifiError::Driver(NO_RADIO))
    }
    async fn disconnect(&mut self) {}
    fn status(&self) -> LinkStatus {
        LinkStatus::Down
    }
    async fn next_event(&mut self) -> WifiEvent {
        core::future::pending().await
    }
}

/// No network: every connection is refused as offline.
pub struct NoNet;

/// A connection that cannot exist.
pub enum NoConn {}

impl embedded_io_async::ErrorType for NoConn {
    type Error = NetError;
}

impl embedded_io_async::Read for NoConn {
    async fn read(&mut self, _buf: &mut [u8]) -> Result<usize, NetError> {
        match *self {}
    }
}

impl embedded_io_async::Write for NoConn {
    async fn write(&mut self, _buf: &[u8]) -> Result<usize, NetError> {
        match *self {}
    }
    async fn flush(&mut self) -> Result<(), NetError> {
        match *self {}
    }
}

impl grokvoice::RxOffload for NoConn {}

impl Connection for NoConn {
    async fn close(&mut self) {
        match *self {}
    }
}

impl Net for NoNet {
    type Conn = NoConn;
    async fn connect(&self, _to: &Endpoint<'_>) -> Result<NoConn, NetError> {
        Err(NetError::Offline)
    }
}

/// No backlight, motor or battery; a reboot is a software reset.
pub struct NoPower;

impl Power for NoPower {
    async fn set_backlight(&mut self, _percent: u8) {}
    async fn set_vibration(&mut self, _on: bool) {}
    async fn battery(&mut self) -> Option<Battery> {
        None
    }
    async fn reboot(&mut self) {
        esp_hal::system::software_reset()
    }
}

/// No picture to read.
pub struct NoScreen;

impl Screen for NoScreen {
    fn freeze(&self) {}
    fn thaw(&self) {}
    fn read(&self, _x: u16, _y: u16, out: &mut [u16]) {
        out.fill(0);
    }
}

/// A framebuffer of no pixels.
pub struct NoFrame;

impl OriginDimensions for NoFrame {
    fn size(&self) -> Size {
        Size::zero()
    }
}

impl DrawTarget for NoFrame {
    type Color = Rgb565;
    type Error = Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, _pixels: I) -> Result<(), Infallible> {
        Ok(())
    }
}

/// A display that shows nothing.
pub struct NoDisplay;

impl Display for NoDisplay {
    type Frame = NoFrame;
    fn frame(&mut self) -> &mut NoFrame {
        // (a zero-sized value: one for every caller is the same)
        static mut FRAME: NoFrame = NoFrame;
        // SAFETY: a zero-sized type has no data to race on
        unsafe { &mut *core::ptr::addr_of_mut!(FRAME) }
    }
    async fn flush(&mut self, _dirty: &[Rect]) {}
}

/// The UI without a screen: the route the station asked for, nothing drawn. Its one empty
/// frame tells the station that the UI runs (a firmware on trial needs that to be confirmed).
pub struct LogUi {
    route: Route,
    drawn: bool,
}

impl Frontend for LogUi {
    fn new(_screen: &ScreenDesc) -> Self {
        Self {
            route: Route::Boot,
            drawn: false,
        }
    }
    fn handle_at(&mut self, _now_ms: u32, ev: Event) -> Option<Action> {
        if let Event::Go(route) = ev {
            self.route = route;
        }
        None
    }
    fn tick(&mut self, _now_ms: u32) -> Option<Action> {
        None
    }
    fn needs_render(&self) -> bool {
        !self.drawn
    }
    fn render<D: DrawTarget<Color = Rgb565, Error = Infallible>>(&mut self, _fb: &mut D) -> Dirty {
        self.drawn = true;
        Dirty::new(Rect::EMPTY)
    }
    fn tick_interval_ms(&self) -> Option<u32> {
        None
    }
    fn route(&self) -> Route {
        self.route
    }
    fn app_surface(&self) -> Option<AppSurface> {
        None
    }
    fn app_areas(_screen: &ScreenDesc) -> AppAreas {
        AppAreas {
            window: Rect::EMPTY,
            home: None,
        }
    }
    fn sonic_qr(_url: &str, _screen: &ScreenDesc) -> Option<Qr> {
        None
    }
    fn signin_qr(_url: &str, _screen: &ScreenDesc) -> Option<Qr> {
        None
    }
}
