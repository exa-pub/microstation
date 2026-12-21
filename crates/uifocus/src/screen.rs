//! Where the user is: the screen and its focus. The navigation (`crate::nav`) moves it; the
//! profiles draw from it.

use alloc::string::String;

/// The screen on the glass. Backend dialogs (permission, update questions), the "Hey Grok"
/// card and the toast come from [`crate::Data`] and are drawn on top of any screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    /// Starting.
    Boot,
    /// What the keys do (first run, Settings → Buttons); where they do not fit, pages.
    Buttons {
        /// The page shown (`Core::buttons_pages`).
        page: usize,
    },
    /// Wi-Fi: scanning, the list, password by sound, connecting, failed (by `Data::wifi`).
    /// `focus` is the list row, or the option of a failure.
    Wifi {
        /// Focused row.
        focus: usize,
        /// The password page is up (`Data::sonic_url`).
        sonic: bool,
    },
    /// Sign-in: the code with its QR (`Data::signin`); where both do not fit, two pages.
    SignIn {
        /// The code page rather than the QR.
        code_page: bool,
    },
    /// Skill offer during setup (`Data::skill`).
    Skill {
        /// Focused option.
        focus: usize,
    },
    /// Home: the clock (or the home app), Chats, the main bot, Settings.
    Home {
        /// Focused item ([`crate::content::HOME`]).
        focus: usize,
    },
    /// The bots and their threads.
    Bots {
        /// Focused row.
        focus: usize,
    },
    /// A chat: its actions, or the transcript read page by page ([`Chat`]).
    Chat(Chat),
    /// The call (`Data::call`).
    Call {
        /// Focused control ([`crate::content::call_options`]).
        focus: usize,
    },
    /// Push-to-talk over Home (`Data::talk`).
    Talk,
    /// Settings.
    Settings {
        /// Focused row.
        focus: usize,
    },
    /// Settings → Volume.
    Volume,
    /// Settings → Brightness.
    Brightness,
    /// Settings → Time zone.
    TimeZone {
        /// Focused offset (index into [`crate::content::UTC_OFFSETS`]).
        focus: usize,
    },
    /// Settings → About.
    About {
        /// Focused row.
        focus: usize,
    },
    /// Settings → Bot skill.
    SkillPage {
        /// Focused option.
        focus: usize,
    },
    /// Settings → Account.
    Account {
        /// Focused option.
        focus: usize,
    },
    /// A question of the frontend's own (confirmations, the saved-network dialog).
    Ask {
        /// Which.
        ask: Ask,
        /// Focused option.
        focus: usize,
    },
    /// The foreground app (`Data::app`).
    App,
}

/// Where the user is in a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Chat {
    /// The focused action ([`crate::content::chat_options`]); while reading, none.
    pub focus: usize,
    /// The transcript's top, or `None` at the newest end (the live chat).
    pub view: Option<Anchor>,
}

/// A place in the transcript: a row and pixels into it (stable when rows come and go around
/// it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    /// Row handle.
    pub row: u32,
    /// Pixels below the row's top.
    pub dy: i32,
}

/// The frontend's own dialogs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// A saved network: Cancel / Connect / Forget.
    SavedNetwork(String),
    /// Settings → Bot access → Always: "Let the bot run anything without asking?"
    AllowAlways,
    /// Account → Sign out.
    SignOut,
    /// Settings → Restart.
    Restart,
    /// Settings → Home screen (while a home app is set).
    HomeScreen,
    /// Settings → App (while a foreground app runs or is hidden).
    App,
}

impl Screen {
    /// The focus of the screen, if it has one.
    pub fn focus(&self) -> Option<usize> {
        match self {
            Screen::Wifi { focus, .. }
            | Screen::Skill { focus }
            | Screen::Home { focus }
            | Screen::Bots { focus }
            | Screen::Call { focus }
            | Screen::Settings { focus }
            | Screen::TimeZone { focus }
            | Screen::About { focus }
            | Screen::SkillPage { focus }
            | Screen::Account { focus }
            | Screen::Ask { focus, .. } => Some(*focus),
            Screen::Chat(c) if c.view.is_none() => Some(c.focus),
            _ => None,
        }
    }

    pub(crate) fn focus_mut(&mut self) -> Option<&mut usize> {
        match self {
            Screen::Wifi { focus, .. }
            | Screen::Skill { focus }
            | Screen::Home { focus }
            | Screen::Bots { focus }
            | Screen::Call { focus }
            | Screen::Settings { focus }
            | Screen::TimeZone { focus }
            | Screen::About { focus }
            | Screen::SkillPage { focus }
            | Screen::Account { focus }
            | Screen::Ask { focus, .. } => Some(focus),
            Screen::Chat(c) => Some(&mut c.focus),
            _ => None,
        }
    }
}
