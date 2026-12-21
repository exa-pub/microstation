#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

pub mod content;
pub mod data;
pub mod gesture;
pub mod input;
pub mod kit;
mod nav;
#[cfg(feature = "scenes")]
pub mod scenes;
pub mod screen;
pub mod transcript;

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use uimodel::{Keys, ScreenDesc};

pub use data::{Call, Chat, Data, Dict, Levels};
pub use input::{Intent, Want};
pub use nav::{CALL_TICK_MS, ENDED_MS, TALK_MAX_MS, TALK_MIN_HOLD_MS, TOAST_MS};
pub use screen::{Anchor, Ask, Chat as ChatAt, Screen};
pub use transcript::{Paged, Style, Transcript};

use gesture::Recogniser;

/// What changed on the glass since the last render.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Redraw {
    /// Nothing.
    #[default]
    None,
    /// Only the audio levels (a meter or a waveform).
    Meter,
    /// The picture.
    All,
}

/// The state machine of a focus-driven profile: the backend's models, the screen and its
/// focus, the keys' gestures and the timers. A profile feeds it, maps touches to
/// [`Intent`]s and draws [`Core::data`] and [`Core::screen`].
#[derive(Debug, Clone)]
pub struct Core {
    /// What the backend said.
    pub data: Data,
    /// Where the user is.
    pub screen: Screen,
    /// The board's keys.
    pub keys: Keys,
    /// A touch panel exists.
    pub touch: bool,
    /// The focused option of a backend dialog (permission, update question).
    pub dialog_focus: usize,
    /// The chat as the profile sets it.
    pub transcript: Transcript,
    /// The sign-in's QR code and its code are two pages (a screen too small for both).
    pub signin_pages: bool,
    /// How many pages the buttons card takes (a screen too small for every key at once).
    pub buttons_pages: usize,
    /// What changed since the last render.
    pub redraw: Redraw,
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
    talk: nav::TalkHold,
    t: nav::Timers,
    /// Bots whose threads are still to be asked for.
    sessions_todo: Vec<u32>,
    /// ... and they were asked for since the list opened.
    sessions_asked: bool,
    /// Older chat rows were asked for by paging up: turn the page when they come.
    older_wanted: bool,
    /// The transcript must be laid out again.
    chat_stale: bool,
}

impl Core {
    /// Starting up, for a screen of `desc`; `style`: how the profile sets a chat; `qr_px`: the
    /// boxes of the password page's and the sign-in page's QR codes.
    pub fn new(desc: &ScreenDesc, style: Style, qr_px: (i32, i32)) -> Self {
        let mut data = Data {
            qr_px,
            ..Data::default()
        };
        data.chat.loading = true;
        Self {
            data,
            screen: Screen::Boot,
            keys: desc.keys,
            touch: desc.touch,
            dialog_focus: 0,
            transcript: Transcript {
                style,
                ..Transcript::default()
            },
            signin_pages: false,
            buttons_pages: 1,
            redraw: Redraw::All,
            stack: Vec::new(),
            rec: Recogniser::new(),
            out: VecDeque::new(),
            now: 0,
            home_ok: false,
            buttons_seen: false,
            talk: Default::default(),
            t: Default::default(),
            sessions_todo: Vec::new(),
            sessions_asked: false,
            older_wanted: false,
            chat_stale: true,
        }
    }

    /// Take a backend update as it is (no navigation, no timers: the snapshot scenes' way
    /// in; the station's goes through [`Core::handle_at`]).
    pub fn apply(&mut self, m: uimodel::Model) {
        self.data.apply(m);
        self.chat_stale = true;
        self.sync();
    }

    /// What changed since the last render, and nothing since.
    pub fn take_redraw(&mut self) -> Redraw {
        core::mem::take(&mut self.redraw)
    }

    /// The time of the last event.
    pub fn now(&self) -> u32 {
        self.now
    }

    /// Some screen is below this one.
    pub fn has_back(&self) -> bool {
        !self.stack.is_empty()
    }
}
