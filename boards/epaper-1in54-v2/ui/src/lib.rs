//! The screens of MicroStation on the
//! Waveshare ESP32-S3-ePaper-1.54 (200x200, 1 bit, two buttons, slow refresh).
//!
//! `#![no_std]` + `alloc`. Speaks `uimodel`'s contract (`uimodel::Model`, `uimodel::Action`)
//! and draws with `uikit`: canvas, fonts, text layout, icons, QR codes, avatars and the 1-bit
//! `PAPER` theme.
//!
//! [`Paper`] holds what the backend said ([`Data`], fed with `uimodel::Model` updates) and
//! where the user is ([`Screen`]), and draws the whole 200x200 frame from them. The two
//! buttons' gestures ([`gesture`]) move the screen and emit `uimodel::Action`s
//! ([`Paper::handle_at`], the `nav` module); [`Paper::frame`] draws into the board's
//! framebuffer only what changed. The station drives it through `uimodel::Frontend`.
//!
//! ```rust,ignore
//! let mut paper = epaper_1in54_v2_ui::Paper::new();
//! paper.apply(uimodel::Model::Status(status));
//! paper.screen = epaper_1in54_v2_ui::Screen::Home { focus: 0 };
//! paper.render(&mut framebuffer)?;          // any DrawTarget<Color = Rgb565>, 200x200
//! ```

#![no_std]

extern crate alloc;

pub mod data;
mod frame;
mod frontend;
pub mod gesture;
pub mod kit;
mod nav;
pub mod screen;
pub mod screens;

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;
use uikit::canvas::{Canvas, Surface, Target};
use uimodel::{Caption, Key, Rect};

pub use data::{Call, Chat, Data};
pub use gesture::{Bind, Gesture, Recogniser, DOUBLE_MS, LONG_MS};
pub use screen::{Ask, Screen};

/// Width and height of the glass.
pub const SIZE: i32 = 200;

/// The e-paper frontend.
#[derive(Debug, Clone)]
pub struct Paper {
    /// What the backend said.
    pub data: Data,
    /// Where the user is.
    pub screen: Screen,
    /// The focused option of a backend dialog (permission, update question).
    pub dialog_focus: usize,
    /// The button on top: BOOT (`Key::A`) unless the board says PWR is (`swap_keys`, §2.1).
    /// Up / down and back / select follow the position; the long press stays on BOOT.
    pub upper: Key,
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
    /// Starting up.
    pub fn new() -> Self {
        Self {
            data: Data::default(),
            screen: Screen::Boot,
            dialog_focus: 0,
            upper: gesture::BOOT,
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
        let mut c = Canvas::new(s, Rect::new(0, 0, SIZE, SIZE), &uikit::PAPER);
        screens::draw(&mut c, self);
    }

    /// The rectangle an app draws itself (a home app's strip, the foreground app), if any.
    pub fn app_area(&self) -> Option<Rect> {
        screens::app_area(self)
    }
}
