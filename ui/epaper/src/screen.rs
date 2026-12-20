//! Where the user is: the screen, its focus and its page. The navigation (`crate::nav`) moves
//! it; the screens draw from it.

use alloc::string::String;

/// The screen on the glass. Backend dialogs (permission, update questions), the "Hey Grok"
/// card and the toast come from [`crate::Data`] and are drawn on top of any screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    /// Starting.
    Boot,
    /// The buttons card (first run, Settings → Buttons).
    Buttons,
    /// Wi-Fi: scanning, the list, password by sound, connecting, failed, connected (by
    /// `Data::wifi` and `Data::sonic_url`). `focus` is the list row, or the option of the
    /// "failed" card.
    Wifi {
        /// Focused row.
        focus: usize,
        /// The password page is up (`Data::sonic_url`).
        sonic: bool,
    },
    /// Sign-in: the QR page or the code page (`Data::signin`).
    SignIn {
        /// The code page rather than the QR.
        code_page: bool,
    },
    /// Skill offer during setup (`Data::skill`).
    Skill {
        /// Focused option.
        focus: usize,
    },
    /// Home: Call Grok, Chats, Messages, Settings.
    Home {
        /// Focused row (0 = Call Grok).
        focus: usize,
    },
    /// Chats: the call list (bots, their threads indented).
    Chats {
        /// Focused row.
        focus: usize,
    },
    /// Messages: the same list, for reading.
    Messages {
        /// Focused row.
        focus: usize,
    },
    /// A chat, read in pages.
    Chat {
        /// 0 = the newest page, 1 = the one before, …
        page: usize,
    },
    /// The call (`Data::call`).
    Call,
    /// Push-to-talk over Home (`Data::talk`).
    Talk,
    /// Settings.
    Settings {
        /// Focused row.
        focus: usize,
    },
    /// Settings → Volume.
    Volume,
    /// Settings → Time zone.
    TimeZone {
        /// Focused offset (index into [`crate::screens::UTC_OFFSETS`]).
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
