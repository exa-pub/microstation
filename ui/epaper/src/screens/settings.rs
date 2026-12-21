//! Settings and its pages (§4.11), and the frontend's own confirmations.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use uikit::canvas::Canvas;
use uikit::font::{BODY, BOLD, CODE, SMALL, TITLE};
use uikit::icons::{self, Icon};
use uikit::text::Align;
use uikit::util::utc_offset;
use uimodel::{
    PermissionMode, Rect, SkillState, UpdateMode, UpdateState, WakeAction, WakeSensitivity,
};

use crate::Glass;
use crate::kit::{self, Hint, Right, INK, M, PAPER, ROW1, ROW2};
use crate::{Ask, Paper};

/// The UTC offsets in use (minutes), the time zone list.
pub const UTC_OFFSETS: [i16; 38] = [
    -720, -660, -600, -570, -540, -480, -420, -360, -300, -240, -210, -180, -120, -60, 0, 60, 120,
    180, 210, 240, 270, 300, 330, 345, 360, 390, 420, 480, 525, 540, 570, 600, 630, 660, 720, 765,
    780, 840,
];

/// What 2× Select does on a settings row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Opens a page ("›").
    Page,
    /// Changes the value in place.
    Toggle,
    /// Asks, then acts.
    Act,
}

/// The settings rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Row {
    Wifi,
    Volume,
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

/// The settings rows as the data allows them.
pub(crate) fn rows<G: Glass>(p: &Paper<G>) -> Vec<(Row, &'static str, String, Kind)> {
    let d = &p.data;
    let s = &d.settings;
    let mut v = Vec::new();
    let ssid = s.wifi_ssid.clone().unwrap_or_else(|| "Off".into());
    v.push((Row::Wifi, "Wi‑Fi", ssid, Kind::Page));
    v.push((Row::Volume, "Volume", format!("{} %", s.volume), Kind::Page));
    if let Some(w) = &d.wake {
        let on = if w.enabled { "On" } else { "Off" };
        v.push((Row::Wake, "Hey Grok", on.into(), Kind::Toggle));
        if w.enabled {
            let a = match w.action {
                WakeAction::Call => "Call",
                WakeAction::Message => "Message",
            };
            v.push((Row::WakeAction, "Hey Grok does", a.into(), Kind::Toggle));
            let s = match w.sensitivity {
                WakeSensitivity::Relaxed => "Relaxed",
                WakeSensitivity::Default => "Default",
                WakeSensitivity::Strict => "Strict",
            };
            v.push((Row::Sensitivity, "Sensitivity", s.into(), Kind::Toggle));
        }
    }
    let perm = match s.permission {
        PermissionMode::Ask => "Ask",
        PermissionMode::Always => "Always",
        PermissionMode::Never => "Never",
    };
    v.push((Row::Access, "Bot access", perm.into(), Kind::Toggle));
    let skill = match d.skill {
        SkillState::Installed {
            update_available: true,
        } => "Update",
        SkillState::Installed { .. } => "Added",
        SkillState::Failed(_) => "Failed",
        _ => "Not added",
    };
    v.push((Row::Skill, "Bot skill", skill.into(), Kind::Page));
    v.push((
        Row::TimeZone,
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
        v.push((Row::Updates, "Updates", m.into(), Kind::Toggle));
    }
    if let Some(app) = &d.home.app {
        v.push((Row::HomeScreen, "Home screen", app.name.clone(), Kind::Page));
    }
    if let Some(app) = &d.app {
        v.push((Row::App, "App", app.name.clone(), Kind::Page));
    }
    let account = s.account.clone().unwrap_or_default();
    v.push((Row::Account, "Account", account, Kind::Page));
    v.push((Row::Buttons, "Buttons", String::new(), Kind::Page));
    v.push((Row::About, "About", String::new(), Kind::Page));
    v.push((Row::Restart, "Restart", String::new(), Kind::Act));
    v
}

/// Settings: one-line rows, six a page.
pub fn settings<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, focus: usize) {
    let d = &p.data;
    let rows = rows(p);
    let (page, pages, first) = kit::paging(rows.len(), focus, G::ROWS1);
    kit::status_bar::<G>(c, d, "Settings", Right::Page(page, pages));
    for (i, (_, label, value, kind)) in rows.iter().enumerate().skip(first).take(G::ROWS1) {
        let r = kit::row_rect::<G>(i - first, ROW1);
        kit::row1(c, r, None, label, value, *kind == Kind::Page, i == focus);
    }
    let sel = match rows.get(focus).map(|r| r.3) {
        Some(Kind::Toggle) => "Change",
        Some(Kind::Act) => "Restart",
        _ => "Open",
    };
    kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::Double(sel));
}

/// Volume: the value large, ten segments; the keys step it.
pub fn volume<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>) {
    let d = &p.data;
    kit::status_bar::<G>(c, d, "Volume", Right::Time);
    let v = d.settings.volume.min(100) as i32;
    let num = format!("{v}");
    let nw = uikit::text::measure(&CODE, &num);
    let pw = uikit::text::measure(&TITLE, " %");
    // (the picture centred; on a bar closer together)
    let [y0, y1, y2] = if G::BAR {
        [22, 64, 88]
    } else {
        [G::DY + 34, G::DY + 92, G::DY + 130]
    };
    let x = (G::W - nw - pw) / 2;
    kit::line(c, Rect::new(x, y0, nw + 1, 40), &num, &CODE, Align::Left);
    kit::line(
        c,
        Rect::new(x + nw, y0 + 9, pw + 1, 28),
        " %",
        &TITLE,
        Align::Left,
    );
    let (seg, gap) = (16, 2);
    let x0 = (G::W - 10 * seg - 9 * gap) / 2;
    for i in 0..10 {
        let r = Rect::new(x0 + i * (seg + gap), y1, seg, 22);
        if i < (v + 5) / 10 {
            c.fill(r, INK);
        } else {
            c.round_frame(r, 0, 1, INK, PAPER);
        }
    }
    kit::line(
        c,
        Rect::new(M, y2, G::W - 2 * M, 18),
        "2× either key: done",
        &SMALL,
        Align::Center,
    );
    kit::hint_bar::<G>(c, d, Hint::Single("Louder"), Hint::Single("Quieter"));
}

/// Time zone: the offsets in use, the current one checked.
pub fn time_zone<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, focus: usize) {
    let d = &p.data;
    let (page, pages, first) = kit::paging(UTC_OFFSETS.len(), focus, G::ROWS1);
    kit::status_bar::<G>(c, d, "Time zone", Right::Page(page, pages));
    for (i, off) in UTC_OFFSETS.iter().enumerate().skip(first).take(G::ROWS1) {
        let r = kit::row_rect::<G>(i - first, ROW1);
        let label = utc_offset(*off);
        kit::row1(c, r, None, label.as_str(), "", false, i == focus);
        if *off == d.utc_offset {
            let inner = kit::row_inner(r);
            icons::icon(c, inner.right() - 16, r.y + 5, 16, Icon::Check, INK, PAPER);
        }
    }
    kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::Double("Set"));
}

/// The rows of About: (title, detail, action word when actionable). A row without a detail
/// may wrap its title over both lines (the board's name).
pub(crate) fn about_rows<G: Glass>(p: &Paper<G>) -> Vec<(String, String, Option<&'static str>)> {
    let d = &p.data;
    let s = &d.settings;
    let mut rows: Vec<(String, String, Option<&'static str>)> = Vec::new();
    match &d.update {
        Some(u) => {
            rows.push((u.board.clone(), String::new(), None));
            rows.push((format!("Version {}", u.version), u.slot.clone(), None));
            let state = match &u.state {
                UpdateState::Idle => String::new(),
                UpdateState::Checking => "Checking…".into(),
                UpdateState::UpToDate => "Up to date".into(),
                UpdateState::Downloading { version, percent } => {
                    format!("Downloading {version} · {}0 %", percent / 10)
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

/// About: two-line rows; only the actionable ones take the focus.
pub fn about<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, focus: usize) {
    let d = &p.data;
    let rows = about_rows(p);
    let (page, pages, first) = kit::paging(rows.len(), focus, G::ROWS2);
    kit::status_bar::<G>(c, d, "About", Right::Page(page, pages));
    for (i, (t, detail, act)) in rows.iter().enumerate().skip(first).take(G::ROWS2) {
        let r = kit::row_rect::<G>(i - first, ROW2);
        let focused = i == focus && act.is_some();
        if focused {
            kit::focus(c, r);
        }
        let inner = kit::row_inner(r);
        let font = if focused { &BOLD } else { &BODY };
        if detail.is_empty() {
            kit::para(
                c,
                Rect::new(inner.x, r.y + 2, inner.w, r.h - 2),
                t,
                font,
                2,
                Align::Left,
            );
            continue;
        }
        kit::line(
            c,
            Rect::new(inner.x, r.y + 2, inner.w, 20),
            t,
            font,
            Align::Left,
        );
        kit::line(
            c,
            Rect::new(inner.x, r.y + 21, inner.w, 16),
            detail,
            &SMALL,
            Align::Left,
        );
    }
    let sel = rows
        .get(focus)
        .and_then(|r| r.2)
        .map_or(Hint::None, Hint::Double);
    kit::hint_bar::<G>(c, d, Hint::Double("Back"), sel);
}

/// The options of Settings → Bot skill.
pub(crate) fn skill_options(state: &SkillState) -> &'static [&'static str] {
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

/// Settings → Bot skill.
pub fn skill_page<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, focus: usize) {
    let d = &p.data;
    kit::status_bar::<G>(c, d, "Bot skill", Right::Time);
    match d.skill {
        SkillState::Installing | SkillState::Removing => {
            kit::state::<G>(c, G::CONTENT, Some(Icon::Sync), "Working on it…", "");
        }
        SkillState::Installed { update_available } => {
            let t = if update_available {
                "A new version of the skill is available."
            } else {
                "Your bots know what this station can do."
            };
            kit::dialog::<G>(c, "Skill added", t, &SMALL, skill_options(&d.skill), focus);
        }
        SkillState::NotInstalled => kit::dialog::<G>(
            c,
            "No skill yet",
            "The skill tells your bots what this station can do.",
            &SMALL,
            skill_options(&d.skill),
            focus,
        ),
        SkillState::Failed(_) => kit::dialog::<G>(
            c,
            "Could not change the skill",
            "The server is not responding.",
            &SMALL,
            skill_options(&d.skill),
            focus,
        ),
    }
    kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::Double("Choose"));
}

/// Settings → Account.
pub fn account<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, focus: usize) {
    let d = &p.data;
    kit::status_bar::<G>(c, d, "Account", Right::Time);
    let who = d.settings.account.as_deref().unwrap_or("Not signed in");
    let top = kit::options::<G>(c, &["Sign out"], focus);
    // Wrapping would break an address anywhere: if it is too long, break it before the "@".
    let w = G::W - 2 * M;
    let lines: Vec<&str> = match who.find('@') {
        Some(at) if uikit::text::measure(&SMALL, who) > w => alloc::vec![&who[..at], &who[at..]],
        _ => alloc::vec![who],
    };
    let h = 24 + 18 * lines.len() as i32;
    let y = G::CONTENT.y + (top - G::CONTENT.y - h) / 2;
    kit::line(
        c,
        Rect::new(M, y, w, 22),
        "Signed in as",
        &BOLD,
        Align::Center,
    );
    for (i, l) in lines.iter().enumerate() {
        let r = Rect::new(M, y + 24 + 18 * i as i32, w, 18);
        kit::line(c, r, l, &SMALL, Align::Center);
    }
    kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::Double("Choose"));
}

/// The options of the frontend's own questions; the first is the safe one.
pub(crate) fn ask_options(ask: &Ask) -> &'static [&'static str] {
    match ask {
        Ask::SavedNetwork(_) => &["Cancel", "Connect", "Forget"],
        Ask::AllowAlways => &["Cancel", "Allow"],
        Ask::SignOut => &["Cancel", "Sign out"],
        Ask::Restart => &["Cancel", "Restart"],
        Ask::HomeScreen => &["Cancel", "Use clock"],
        Ask::App => &["Cancel", "Open", "Stop app"],
    }
}

/// The frontend's own questions.
pub fn ask<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, ask: &Ask, focus: usize) {
    let d = &p.data;
    let app_name = d.app.as_ref().map_or("App", |a| a.name.as_str());
    let (title, q, t): (&str, &str, &str) = match ask {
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
        Ask::App => (app_name, app_name, "Hidden apps keep running."),
    };
    let opts = ask_options(ask);
    kit::status_bar::<G>(c, d, title, Right::Icons);
    kit::dialog::<G>(c, q, t, &SMALL, opts, focus);
    kit::hint_bar::<G>(c, d, Hint::Double("Cancel"), Hint::Double("Choose"));
}
