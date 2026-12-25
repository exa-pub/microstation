//! The screens of MicroStation on a 1-bit screen with two buttons and a slow refresh: the
//! Waveshare ESP32-S3-ePaper-1.54 (200x200), and the other glasses of [`Glass`].
//!
//! `#![no_std]` + `alloc`. Speaks `uimodel`'s contract (`uimodel::Model`, `uimodel::Action`)
//! and draws with `uikit`: canvas, fonts, text layout, icons, QR codes, avatars and the 1-bit
//! `PAPER` theme.
//!
//! [`Paper`] holds what the backend said ([`Data`], fed with `uimodel::Model` updates) and
//! where the user is ([`Screen`]), and draws the whole frame from them. The two
//! buttons' gestures ([`gesture`]) move the screen and emit `uimodel::Action`s
//! ([`Paper::handle_at`], the `nav` module); [`Paper::frame`] draws into the board's
//! framebuffer only what changed. The station drives it through `uimodel::Frontend`.
//!
//! ```rust,ignore
//! let mut paper = ui_epaper::Paper::new();
//! paper.apply(uimodel::Model::Status(status));
//! paper.screen = ui_epaper::Screen::Home { focus: 0 };
//! paper.render(&mut framebuffer)?;          // any DrawTarget<Color = Rgb565>, the glass's size
//! ```

#![no_std]

extern crate alloc;

pub mod data;
mod frame;
mod frontend;
pub mod gesture;
pub mod glass;
pub mod kit;
mod nav;
pub mod screen;
pub mod screens;

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;
use uikit::canvas::{Canvas, Surface, Target};
use uimodel::{Caption, Key, KeyNames, Rect};

pub use data::{Call, Chat, Data};
pub use gesture::{Bind, Gesture, Recogniser, DOUBLE_MS, LONG_MS};
pub use glass::Glass;
pub use screen::{Ask, Screen};

/// The e-paper frontend.
#[derive(Debug, Clone)]
pub struct Paper {
    /// The screen it is laid out for.
    pub glass: Glass,
    /// What the backend said.
    pub data: Data,
    /// Where the user is.
    pub screen: Screen,
    /// The focused option of a backend dialog (permission, update question).
    pub dialog_focus: usize,
    /// The button on top: BOOT (`Key::A`) unless the board says PWR is (`swap_keys`, §2.1).
    /// Up / down and back / select follow the position; the long press stays on BOOT.
    pub upper: Key,
    /// The keys' names as printed on the board (the 1.54"'s BOOT and PWR by default).
    pub keys: KeyNames,
    /// The screens under this one (Back returns to the last).
    stack: Vec<Screen>,
    rec: Recogniser,
    /// Actions not yet handed out (one per event; the rest at the next tick).
    out: VecDeque<uimodel::Action>,
    /// The time of the last event.
    now: u32,
    /// There is a Home: the user got there since the last sign-in page.
    home_ok: bool,
    /// The buttons card was shown at the first Wi-Fi setup of this run.
    buttons_seen: bool,
    talk: TalkHold,
    t: Timers,
    /// The bot's newest caption, held back by the caption rate.
    caption: Option<Caption>,
    caption_shown: Option<u32>,
    /// The call's line came up at.
    call_since: Option<u32>,
    /// Bots whose threads are still to be asked for (Chats / Messages).
    sessions_todo: Vec<u32>,
    /// ... and they were asked for since the list opened.
    sessions_asked: bool,
    /// Older chat rows were asked for by turning the page: turn it when they come.
    older_wanted: bool,
    /// Newer chat rows were asked for by turning the page down: turn it when they come.
    newer_wanted: bool,
    /// The chat's rows as last laid out (drawing takes `&self`).
    laid: core::cell::RefCell<screens::chat::Laid>,
    f: frame::Frame,
}

/// Push-to-talk from the frontend's side.
#[derive(Debug, Clone, Copy, Default)]
struct TalkHold {
    /// An exchange is on the glass: backend updates are shown.
    open: bool,
    /// The key-down of the hold that records.
    down_at: Option<u32>,
}

/// When something happens by time alone (each `None` or a deadline).
#[derive(Debug, Clone, Copy, Default)]
struct Timers {
    /// The toast goes.
    toast: Option<u32>,
    /// The call's minute count steps.
    minute: Option<u32>,
    /// A held-back caption is shown.
    caption: Option<u32>,
    /// The "Call ended" card goes back.
    ended: Option<u32>,
    /// The recording reaches its limit.
    talk_limit: Option<u32>,
    /// The answer (or the failure) has been on the glass long enough.
    talk_quiet: Option<u32>,
    /// A "Hey Grok" countdown runs out.
    wake_go: Option<u32>,
}

impl Default for Paper {
    fn default() -> Self {
        Self::new()
    }
}

impl Paper {
    /// Starting up, on the 1.54".
    pub fn new() -> Self {
        Self::on_glass(Glass::SQUARE)
    }

    /// Starting up, on `glass`.
    pub fn on_glass(glass: Glass) -> Self {
        Self {
            glass,
            data: Data {
                sonic_qr_px: screens::setup::sonic_qr_px(glass),
                ..Data::default()
            },
            screen: Screen::Boot,
            dialog_focus: 0,
            upper: gesture::BOOT,
            keys: KeyNames::BOOT_PWR,
            stack: Vec::new(),
            rec: Recogniser::new(),
            out: VecDeque::new(),
            now: 0,
            home_ok: false,
            buttons_seen: false,
            talk: TalkHold::default(),
            t: Timers::default(),
            caption: None,
            caption_shown: None,
            call_since: None,
            sessions_todo: Vec::new(),
            sessions_asked: false,
            older_wanted: false,
            newer_wanted: false,
            laid: Default::default(),
            f: frame::Frame::default(),
        }
    }

    /// The same state on another glass (tests and tools: a scene on every size).
    pub fn into_glass(mut self, glass: Glass) -> Paper {
        self.glass = glass;
        let px = screens::setup::sonic_qr_px(glass);
        let url = self.data.sonic_url.as_ref();
        if let Some(qr) = url.and_then(|u| uikit::qr::Qr::encode(u, px)) {
            self.data.sonic_qr = Some(qr);
        }
        self.data.sonic_qr_px = px;
        self.laid = Default::default();
        self.f = frame::Frame::default();
        self
    }

    /// Take a backend update as it is (no navigation, no timers: the snapshot scenes'
    /// way in; the station's goes through [`Paper::handle_at`]).
    pub fn apply(&mut self, m: uimodel::Model) {
        self.data.apply(m);
    }

    /// Draw the whole frame.
    pub fn render<D: DrawTarget<Color = Rgb565>>(&self, target: &mut D) -> Result<(), D::Error> {
        let mut t = Target::new(target);
        self.draw(&mut t);
        t.finish()
    }

    /// Draw the whole frame on any surface (a recording one gives the text runs).
    pub fn draw(&self, s: &mut dyn Surface) {
        let mut c = Canvas::new(s, Rect::new(0, 0, self.glass.w, self.glass.h), &uikit::PAPER);
        screens::draw(&mut c, self);
    }

    /// The rectangle an app draws itself (a home app's strip, the foreground app), if any.
    pub fn app_area(&self) -> Option<Rect> {
        screens::app_area(self)
    }
}
