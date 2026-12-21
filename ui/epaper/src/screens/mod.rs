//! The screens, each a pure function of [`Paper`].

pub(crate) mod chat;
pub(crate) mod lists;
pub(crate) mod settings;
pub(crate) mod setup;
mod voice;

use alloc::format;

use uikit::canvas::Canvas;
use uikit::font::{BOLD, MONO, SMALL};
use uikit::icons::{self, Icon};
use uikit::text::Align;
use uimodel::{PermissionKind, Rect, UpdateQuestion, WakeAction};

use crate::kit::{self, Hint, Right, INK, M, PAPER};
use crate::{Glass, Paper, Screen};

pub use settings::UTC_OFFSETS;

/// The password page's QR code for `url`, as the page shows it: for
/// [`uimodel::SonicModel::Invite`], encoded where it does not hold up the UI's task (the code
/// the Core2's layout asks for can come out a version larger, 2 px here).
pub fn sonic_qr<G: Glass>(url: &str) -> Option<uikit::qr::Qr> {
    uikit::qr::Qr::encode(url, setup::sonic_qr_px::<G>())
}


/// Draw the frame.
pub fn draw<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>) {
    kit::clear::<G>(c);
    // The backend's dialogs are modal: the permission prompt wins over the updater's question.
    if p.data.permission.is_some() || p.data.update_ask.is_some() {
        backend_dialog(c, p);
        return;
    }
    match &p.screen {
        Screen::Boot => setup::boot(c, p),
        Screen::Buttons => setup::buttons(c, p),
        Screen::Wifi { focus, sonic } => setup::wifi(c, p, *focus, *sonic),
        Screen::SignIn { code_page } => setup::signin(c, p, *code_page),
        Screen::Skill { focus } => setup::skill(c, p, *focus),
        Screen::Home { focus } => lists::home(c, p, *focus),
        Screen::Chats { focus } => lists::chats(c, p, *focus, false),
        Screen::Messages { focus } => lists::chats(c, p, *focus, true),
        Screen::Chat { page } => chat::chat(c, p, *page),
        Screen::Call => voice::call(c, p),
        Screen::Talk => voice::talk(c, p),
        Screen::Settings { focus } => settings::settings(c, p, *focus),
        Screen::Volume => settings::volume(c, p),
        Screen::TimeZone { focus } => settings::time_zone(c, p, *focus),
        Screen::About { focus } => settings::about(c, p, *focus),
        Screen::SkillPage { focus } => settings::skill_page(c, p, *focus),
        Screen::Account { focus } => settings::account(c, p, *focus),
        Screen::Ask { ask, focus } => settings::ask(c, p, ask, *focus),
        Screen::App => app(c, p),
    }
    if p.data.wake_call.is_some() {
        wake_card(c, p);
    }
}

/// The rectangle an app draws itself.
pub fn app_area<G: Glass>(p: &Paper<G>) -> Option<Rect> {
    match p.screen {
        Screen::App => match &p.data.app {
            Some(a) if a.fullscreen => Some(Rect::new(0, 0, G::W, G::H)),
            Some(_) => Some(G::APP_WINDOW),
            None => None,
        },
        Screen::Home { .. } if p.data.home.app.is_some() => Some(G::HOME_STRIP),
        _ => None,
    }
}

/// A foreground app: status bar and the app's area, or the whole glass. The app draws its
/// area itself; the keys are its clicks, the BOOT hold leaves.
fn app<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>) {
    let Some(a) = &p.data.app else { return };
    if a.fullscreen {
        return;
    }
    kit::status_bar::<G>(c, &p.data, &a.name, Right::Time);
    kit::hint_bar::<G>(c, &p.data, Hint::Hold("Home"), Hint::None);
}

/// Permission prompt or the updater's question, with the dialog's subject in the status bar.
fn backend_dialog<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>) {
    let d = &p.data;
    let f = p.dialog_focus;
    if let Some(req) = &d.permission {
        let title = match req.kind {
            PermissionKind::Exec => "Run command?",
            PermissionKind::Read => "Read files?",
            PermissionKind::Write => "Write files?",
            PermissionKind::Screen => "See the screen?",
            PermissionKind::Audio => "Use the microphone?",
        };
        kit::status_bar::<G>(c, d, title, Right::Icons);
        let top = kit::options::<G>(c, &["Deny", "Allow once", "Always allow"], f);
        // The command in a framed box, as it will run.
        let bx = Rect::new(M, G::CONTENT.y + 5, G::W - 2 * M, top - G::CONTENT.y - 10);
        c.round_frame(bx, 4, 1, INK, PAPER);
        kit::para(c, bx.inset_xy(6, 4), &req.detail, &MONO, 4, Align::Left);
        kit::hint_bar::<G>(c, d, Hint::Double("Deny"), Hint::Double("Choose"));
        return;
    }
    let Some(q) = &d.update_ask else { return };
    kit::status_bar::<G>(c, d, "Update", Right::Time);
    match q {
        UpdateQuestion::Restart { version } => {
            let s = format!("Restart to update to {version}?");
            kit::dialog::<G>(
                c,
                &s,
                "Takes about a minute.",
                &SMALL,
                &["Later", "Restart"],
                f,
            );
            kit::hint_bar::<G>(c, d, Hint::Double("Later"), Hint::Double("Choose"));
        }
        UpdateQuestion::Install {
            version,
            running,
            older,
        } => {
            let s = format!("Install firmware {version} from the bot?");
            let t = if *older {
                format!("Running {running}: this one is older.")
            } else {
                format!("Running {running}.")
            };
            kit::dialog::<G>(c, &s, &t, &SMALL, &["Cancel", "Install"], f);
            kit::hint_bar::<G>(c, d, Hint::Double("Cancel"), Hint::Double("Choose"));
        }
        UpdateQuestion::Notice(text) => {
            kit::dialog::<G>(c, "", text, &uikit::font::BODY, &["OK"], 0);
            kit::hint_bar::<G>(c, d, Hint::Double("OK"), Hint::Double("OK"));
        }
    }
}

/// The "Hey Grok" card over the current screen; any press cancels it.
fn wake_card<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>) {
    let Some(w) = &p.data.wake_call else { return };
    // The card covers the content: a half-covered screen reads badly in one bit.
    let r = G::CONTENT.inset(4);
    c.fill(G::CONTENT, PAPER);
    c.round_frame(r, 8, 2, INK, PAPER);
    let (ic, title, sub) = match w.kind {
        WakeAction::Call => (
            Icon::Call,
            format!("Calling {}…", w.name),
            "Keep talking".into(),
        ),
        WakeAction::Message => (
            Icon::Hearing,
            alloc::string::String::from("Listening…"),
            format!("Message for {}", w.name),
        ),
    };
    if G::BAR {
        // the icon beside the words
        let x = r.x + 16;
        icons::icon(c, x, r.cy() - 24, 48, ic, INK, PAPER);
        let tx = x + 60;
        let w = r.right() - 8 - tx;
        let y = r.cy() - 32;
        kit::line(c, Rect::new(tx, y, w, 22), &title, &BOLD, Align::Left);
        kit::line(c, Rect::new(tx, y + 22, w, 18), &sub, &SMALL, Align::Left);
        kit::line(c, Rect::new(tx, y + 44, w, 20), "Press a key to cancel", &SMALL, Align::Left);
    } else {
        // (the card's picture centred: it is measured on the 1.54")
        let r = Rect::new(r.x, r.y + (r.h - 152) / 2, r.w, 152);
        icons::icon(c, r.cx() - 24, r.y + 10, 48, ic, INK, PAPER);
        let inner = Rect::new(r.x + 8, 0, r.w - 16, 0);
        kit::line(
            c,
            Rect::new(inner.x, r.y + 62, inner.w, 22),
            &title,
            &BOLD,
            Align::Center,
        );
        kit::line(
            c,
            Rect::new(inner.x, r.y + 84, inner.w, 18),
            &sub,
            &SMALL,
            Align::Center,
        );
        c.fill(Rect::new(r.x + 16, r.y + 110, r.w - 32, 1), INK);
        kit::line(
            c,
            Rect::new(inner.x, r.y + 116, inner.w, 20),
            "Press a key to cancel",
            &SMALL,
            Align::Center,
        );
    }
    c.fill(G::HINT, PAPER);
    kit::hint_bar::<G>(c, &p.data, Hint::Single("Cancel"), Hint::Single("Cancel"));
}
