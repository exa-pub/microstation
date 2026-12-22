//! What each screen offers, as the data allows it: the items the focus moves over and the
//! words both profiles show. The navigation acts on these; the profiles lay them out.

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use uikit::font::Font;
use uikit::icons::Icon;
use uikit::text::measure;
use uikit::util::utc_offset;
use uimodel::{
    CallEnd, CallPhase, DictationFail, Keys, Listing, LoadFail, PermissionKind, PermissionMode,
    SignInFail, SkillState, UpdateMode, UpdateQuestion, UpdateState, WakeAction, WakeSensitivity,
    WifiFail, WifiModel,
};

use crate::{Ask, Data, Dict};

/// The UTC offsets in use (minutes), the time zone list.
pub const UTC_OFFSETS: [i16; 38] = [
    -720, -660, -600, -570, -540, -480, -420, -360, -300, -240, -210, -180, -120, -60, 0, 60, 120,
    180, 210, 240, 270, 300, 330, 345, 360, 390, 420, 480, 525, 540, 570, 600, 630, 660, 720, 765,
    780, 840,
];

/// Home's items: Chats, the main bot's chat, Settings.
pub const HOME: [(Icon, &str); 3] = [
    (Icon::Chat, "Chats"),
    (Icon::Bot, "Grok"),
    (Icon::Settings, "Settings"),
];

/// The options of the Wi-Fi failure cards (none elsewhere).
pub fn wifi_options(w: Option<&WifiModel>) -> &'static [&'static str] {
    match w {
        Some(WifiModel::Failed { .. } | WifiModel::Retrying { .. }) => &["Retry", "Other network"],
        Some(WifiModel::Rejected { .. }) => &["Try again", "New password", "Other network"],
        _ => &[],
    }
}

/// Why a connection failed, in words.
pub fn wifi_fail(f: WifiFail) -> &'static str {
    match f {
        WifiFail::WrongPassword => "Wrong password",
        WifiFail::NotFound => "Network not found",
        WifiFail::Timeout => "No answer from the router",
        WifiFail::NoAddress => "No address from the router",
        WifiFail::Other => "Something went wrong",
    }
}

/// A failed sign-in: (title, what to do).
pub fn signin_fail(f: SignInFail) -> (&'static str, &'static str) {
    match f {
        SignInFail::Expired => ("Code expired", "Get a new one and try again."),
        SignInFail::Network => ("Cannot reach the server", "Check the Wi‑Fi and try again."),
        SignInFail::Denied => ("Sign-in refused", "The account did not allow it."),
        SignInFail::Other => ("Sign-in failed", "Try again with a new code."),
    }
}

/// The options of a sign-in page.
pub const SIGNIN_OPTIONS: [&str; 2] = ["New code", "Wi‑Fi"];

/// A list or chat that did not load.
pub fn load_fail(f: LoadFail) -> &'static str {
    match f {
        LoadFail::Offline => "No network connection",
        LoadFail::Timeout => "The server is not responding",
        LoadFail::Unauthorized => "Please sign in again",
        LoadFail::Server => "Server error",
    }
}

/// The options of the skill offer during setup.
pub fn skill_offer_options(state: &SkillState) -> &'static [&'static str] {
    match state {
        SkillState::NotInstalled => &["Yes", "Not now"],
        SkillState::Failed(_) => &["Retry", "Skip"],
        _ => &[],
    }
}

/// The options of Settings → Bot skill.
pub fn skill_options(state: &SkillState) -> &'static [&'static str] {
    match state {
        SkillState::Installing | SkillState::Removing => &[],
        SkillState::Installed {
            update_available: true,
        } => &["Update", "Remove"],
        SkillState::Installed { .. } => &["Remove"],
        SkillState::NotInstalled => &["Add the skill"],
        SkillState::Failed(_) => &["Retry"],
    }
}

/// The options of the frontend's own questions; the first is the safe one.
pub fn ask_options(ask: &Ask) -> &'static [&'static str] {
    match ask {
        Ask::SavedNetwork(_) => &["Cancel", "Connect", "Forget"],
        Ask::AllowAlways => &["Cancel", "Allow"],
        Ask::SignOut => &["Cancel", "Sign out"],
        Ask::Restart => &["Cancel", "Restart"],
        Ask::HomeScreen => &["Cancel", "Use clock"],
        Ask::App => &["Cancel", "Open", "Stop app"],
    }
}

/// A question of the frontend's own: (title, question, text).
pub fn ask_text<'a>(ask: &'a Ask, d: &'a Data) -> (&'a str, &'a str, &'static str) {
    let app = d.app.as_ref().map_or("App", |a| a.name.as_str());
    match ask {
        Ask::SavedNetwork(ssid) => ("Wi‑Fi", ssid.as_str(), "Saved network"),
        Ask::AllowAlways => ("Bot access", "Let the bot run anything without asking?", ""),
        Ask::SignOut => (
            "Account",
            "Sign out?",
            "The station will disconnect from your bots.",
        ),
        Ask::Restart => ("Restart", "Restart the station?", ""),
        Ask::HomeScreen => (
            "Home screen",
            "Back to the clock?",
            "The home screen shows an app now.",
        ),
        Ask::App => (app, app, "Hidden apps keep running."),
    }
}

/// The actions of a chat, by the state of its dictation.
pub fn chat_options(dict: &Dict) -> &'static [(Icon, &'static str)] {
    match dict {
        Dict::Idle => &[(Icon::Dictate, "Dictate"), (Icon::Call, "Call")],
        Dict::Recording(_) => &[(Icon::Check, "Done"), (Icon::Close, "Cancel")],
        Dict::Recognising => &[(Icon::Close, "Cancel")],
        Dict::Result(_) => &[
            (Icon::Send, "Send"),
            (Icon::Redo, "Again"),
            (Icon::Close, "Cancel"),
        ],
        Dict::Failed(_) => &[(Icon::Redo, "Again"), (Icon::Close, "Cancel")],
    }
}

/// The text of a call's row in `w` pixels: how long the call was matters most, so "Voice chat"
/// gives way ("Call · 12 min", then "12 min").
pub fn call_row<'a>(text: &'a str, font: &'static Font, w: i32) -> Cow<'a, str> {
    let Some((_, len)) = text.split_once(" · ") else {
        return Cow::Borrowed(text);
    };
    if measure(font, text) <= w {
        return Cow::Borrowed(text);
    }
    let short = format!("Call · {len}");
    if measure(font, &short) <= w {
        Cow::Owned(short)
    } else {
        Cow::Borrowed(len)
    }
}

/// Why dictation produced nothing.
pub fn dict_fail(f: DictationFail) -> &'static str {
    match f {
        DictationFail::NoSpeech => "Didn't catch that",
        DictationFail::Network => "No connection",
        DictationFail::Other => "Something went wrong",
    }
}

/// The controls of the call screen.
pub fn call_options(d: &Data) -> &'static [(Icon, &'static str)] {
    match d.call.as_ref().map(|c| (c.model.phase, c.model.muted)) {
        None | Some((CallPhase::Ended(_), _)) => &[(Icon::Back, "Back")],
        Some((CallPhase::Connecting, _)) => &[(Icon::HangUp, "Hang up")],
        Some((_, false)) => &[(Icon::Mic, "Mute"), (Icon::HangUp, "Hang up")],
        Some((_, true)) => &[(Icon::MicOff, "Unmute"), (Icon::HangUp, "Hang up")],
    }
}

/// A call's state in words: (title, line under it).
pub fn call_state(d: &Data) -> (&'static str, &'static str) {
    let Some(call) = &d.call else {
        return ("Calling…", "");
    };
    match call.model.phase {
        CallPhase::Connecting => ("Calling…", ""),
        CallPhase::Listening if call.model.muted => ("Muted", "Unmute to talk"),
        CallPhase::Listening if call.interrupted => ("Listening", "Interrupted. Your turn"),
        CallPhase::Listening => ("Listening", "Your turn: just talk"),
        CallPhase::Thinking => ("Thinking…", "Press to drop the answer"),
        CallPhase::Speaking => ("Speaking", "Talk or press to interrupt"),
        CallPhase::Ended(why) => (
            "Call ended",
            match why {
                CallEnd::Normal => "",
                CallEnd::ByBot => "The bot hung up.",
                CallEnd::Refused => "The bot could not take the call.",
                CallEnd::Lost => "The connection was lost.",
                CallEnd::Limit => "The call reached its time limit.",
            },
        ),
    }
}

/// The modal dialog of the backend: (title, text, options; the first is the safe answer).
pub fn backend_dialog(d: &Data) -> Option<(String, String, &'static [&'static str])> {
    if let Some(req) = &d.permission {
        let title = match req.kind {
            PermissionKind::Exec => "Run a command?",
            PermissionKind::Read => "Read files?",
            PermissionKind::Write => "Write files?",
            PermissionKind::Screen => "See the screen?",
            PermissionKind::Audio => "Use the microphone?",
        };
        return Some((
            title.into(),
            req.detail.clone(),
            &["Deny", "Allow once", "Always allow"],
        ));
    }
    Some(match d.update_ask.as_ref()? {
        UpdateQuestion::Restart { version } => (
            format!("Restart to update to {version}?"),
            "Takes about a minute.".into(),
            &["Later", "Restart"],
        ),
        UpdateQuestion::Install {
            version,
            running,
            older,
        } => (
            format!("Install firmware {version} from the bot?"),
            if *older {
                format!("Running {running}: this one is older.")
            } else {
                format!("Running {running}.")
            },
            &["Cancel", "Install"],
        ),
        UpdateQuestion::Notice(text) => (String::new(), text.clone(), &["OK"]),
    })
}

/// What Select does on a settings row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Opens a page ("›").
    Page,
    /// Changes the value in place.
    Toggle,
    /// Asks, then acts.
    Act,
}

/// The settings rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Wifi,
    Volume,
    Brightness,
    Wake,
    WakeAction,
    Sensitivity,
    Access,
    Skill,
    TimeZone,
    Updates,
    HomeScreen,
    App,
    Account,
    Buttons,
    About,
    Restart,
}

/// One settings row: (row, icon, label, value, kind).
pub type SettingsRow = (Row, Icon, &'static str, String, Kind);

/// The settings rows as the data allows them (`keys`: the board's keys, for "Buttons").
pub fn settings_rows(d: &Data, keys: Keys) -> Vec<SettingsRow> {
    let s = &d.settings;
    let mut v = Vec::new();
    let ssid = s.wifi_ssid.clone().unwrap_or_else(|| "Off".into());
    v.push((Row::Wifi, Icon::Wifi, "Wi‑Fi", ssid, Kind::Page));
    v.push((
        Row::Volume,
        Icon::Speaker,
        "Volume",
        format!("{} %", s.volume),
        Kind::Page,
    ));
    v.push((
        Row::Brightness,
        Icon::Brightness,
        "Brightness",
        format!("{} %", s.brightness),
        Kind::Page,
    ));
    if let Some(w) = &d.wake {
        let on = if w.enabled { "On" } else { "Off" };
        v.push((
            Row::Wake,
            Icon::Hearing,
            "Hey Grok",
            on.into(),
            Kind::Toggle,
        ));
        if w.enabled {
            let a = match w.action {
                WakeAction::Call => "Call",
                WakeAction::Message => "Message",
            };
            v.push((
                Row::WakeAction,
                Icon::Call,
                "Hey Grok does",
                a.into(),
                Kind::Toggle,
            ));
            let s = match w.sensitivity {
                WakeSensitivity::Relaxed => "Relaxed",
                WakeSensitivity::Default => "Default",
                WakeSensitivity::Strict => "Strict",
            };
            v.push((
                Row::Sensitivity,
                Icon::Hearing,
                "Sensitivity",
                s.into(),
                Kind::Toggle,
            ));
        }
    }
    let perm = match s.permission {
        PermissionMode::Ask => "Ask",
        PermissionMode::Always => "Always",
        PermissionMode::Never => "Never",
    };
    v.push((
        Row::Access,
        Icon::Shield,
        "Bot access",
        perm.into(),
        Kind::Toggle,
    ));
    let skill = match d.skill {
        SkillState::Installed {
            update_available: true,
        } => "Update",
        SkillState::Installed { .. } => "Added",
        SkillState::Failed(_) => "Failed",
        _ => "Not added",
    };
    v.push((
        Row::Skill,
        Icon::Bolt,
        "Bot skill",
        skill.into(),
        Kind::Page,
    ));
    v.push((
        Row::TimeZone,
        Icon::Language,
        "Time zone",
        utc_offset(d.utc_offset).as_str().into(),
        Kind::Page,
    ));
    if let Some(u) = &d.update {
        let m = match u.mode {
            UpdateMode::Automatic => "Auto",
            UpdateMode::Ask => "Ask",
            UpdateMode::Off => "Off",
        };
        v.push((
            Row::Updates,
            Icon::Download,
            "Updates",
            m.into(),
            Kind::Toggle,
        ));
    }
    if let Some(app) = &d.home.app {
        v.push((
            Row::HomeScreen,
            Icon::Home,
            "Home screen",
            app.name.clone(),
            Kind::Page,
        ));
    }
    if let Some(app) = &d.app {
        v.push((Row::App, Icon::App, "App", app.name.clone(), Kind::Page));
    }
    let account = s.account.clone().unwrap_or_default();
    v.push((Row::Account, Icon::Person, "Account", account, Kind::Page));
    if keys != Keys::None {
        v.push((
            Row::Buttons,
            Icon::Touch,
            "Buttons",
            String::new(),
            Kind::Page,
        ));
    }
    v.push((Row::About, Icon::Info, "About", String::new(), Kind::Page));
    v.push((
        Row::Restart,
        Icon::Restart,
        "Restart",
        String::new(),
        Kind::Act,
    ));
    v
}

/// One row of About: (title, detail, action when it has one).
pub type AboutRow = (String, String, Option<&'static str>);

/// The rows of About.
pub fn about_rows(d: &Data) -> Vec<AboutRow> {
    let s = &d.settings;
    let mut rows: Vec<AboutRow> = Vec::new();
    match &d.update {
        Some(u) => {
            rows.push((u.board.clone(), String::new(), None));
            rows.push((format!("Version {}", u.version), u.slot.clone(), None));
            let state = match &u.state {
                UpdateState::Idle => String::new(),
                UpdateState::Checking => "Checking…".into(),
                UpdateState::UpToDate => "Up to date".into(),
                UpdateState::Downloading { version, percent } => {
                    format!("Downloading {version} · {percent} %")
                }
                UpdateState::Ready { version } => format!("{version} is ready"),
                UpdateState::Verifying => "Verifying new firmware".into(),
                UpdateState::Failed(f) => f.clone(),
            };
            rows.push(("Check now".into(), state, Some("Check")));
            if let UpdateState::Ready { version } = &u.state {
                rows.push((
                    "Restart to update".into(),
                    format!("to {version}"),
                    Some("Restart"),
                ));
            }
            if u.reinstall {
                rows.push((
                    format!("Re-install {}", u.version),
                    "The same version again".into(),
                    Some("Install"),
                ));
            }
            let on = if u.candidates { "On" } else { "Off" };
            rows.push(("Release candidates".into(), on.into(), Some("Change")));
        }
        None => rows.push((format!("Version {}", s.version), String::new(), None)),
    }
    if let Some(ip) = &s.ip {
        rows.push(("IP address".into(), ip.clone(), None));
    }
    rows.push(("Free RAM".into(), format!("{} KB", s.free_ram_kb), None));
    let psram = if s.psram_kb > 0 {
        format!("{} / {} KB", s.free_psram_kb, s.psram_kb)
    } else {
        format!("{} KB", s.free_psram_kb)
    };
    rows.push(("Free PSRAM".into(), psram, None));
    if !s.storage.is_empty() {
        rows.push(("Storage".into(), s.storage.clone(), None));
    }
    rows
}

/// One row of the bots list: a bot (`session: None`) or one of its threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Bot handle.
    pub bot: u32,
    /// The thread's session.
    pub session: Option<u32>,
    /// What the row and the chat are called.
    pub name: String,
}

/// The rows of the bots list: each bot, its threads under it. Empty while the bots load.
pub fn entries(d: &Data) -> Vec<Entry> {
    let mut v = Vec::new();
    if let Some(Listing::Items(bots)) = &d.bots {
        for b in bots {
            v.push(Entry {
                bot: b.id,
                session: None,
                name: b.name.clone(),
            });
            for s in d.threads(b.id) {
                let name = if s.title.is_empty() {
                    b.name.clone()
                } else {
                    s.title.clone()
                };
                v.push(Entry {
                    bot: b.id,
                    session: Some(s.id),
                    name,
                });
            }
        }
    }
    v
}
