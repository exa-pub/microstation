//! Home, and the two flat lists of bots and their threads: Chats (select calls) and Messages
//! (select opens the chat) — §4.5–4.7.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use uikit::canvas::Canvas;
use uikit::font::{BODY, BOLD, CODE, SMALL};
use uikit::icons::{self, Icon};
use uikit::strings::{nth, EN};
use uikit::text::Align;
use uimodel::{BotItem, Listing, LoadFail, Rect, SessionItem, SessionKind};

use crate::kit::{self, Hint, Right, INK, M, PAPER, ROW1, ROW2};
use crate::{Glass, Paper};


/// Top of Home's first row and the row height.
const HOME_ROWS_Y: i32 = 64;
const HOME_ROW_H: i32 = 28;

/// Home: the clock (or a home app's strip) and four rows.
pub fn home<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, focus: usize) {
    let d = &p.data;
    let st = &d.status;
    if d.home.app.is_some() || G::BAR {
        // The app draws the strip; the time moves to the status bar (as on a bar, which has
        // no room for the clock).
        kit::status_bar::<G>(c, d, "", Right::Time);
        if d.home.app.is_some() {
            c.fill(Rect::new(0, G::CONTENT.y + G::HOME_STRIP_H, G::W, 1), INK);
        }
    } else {
        kit::status_bar::<G>(c, d, "", Right::Icons);
        if let Some((h, m)) = st.time {
            let s = format!("{h}:{m:02}");
            kit::line(c, Rect::new(M, G::DY + 21, 120, 40), &s, &CODE, Align::Left);
        }
        if let Some((wd, day, month)) = st.date {
            let s = format!(
                "{} {day} {}",
                &nth(EN.weekdays, wd as usize)[..3],
                &nth(EN.months, month.saturating_sub(1) as usize)[..3]
            );
            // On the clock's baseline.
            kit::line(
                c,
                Rect::new(G::W - M - 90, G::DY + 39, 90, 20),
                &s,
                &SMALL,
                Align::Right,
            );
        }
    }
    let unread: u16 = match &d.bots {
        Some(Listing::Items(b)) => b.iter().map(|b| b.unread).sum(),
        _ => 0,
    };
    let new = if unread > 0 {
        format!("{unread} new")
    } else {
        String::new()
    };
    let rows: [(Icon, &str, &str, bool); 4] = [
        (Icon::Call, "Call Grok", "", false),
        (Icon::Bot, "Chats", "", true),
        (Icon::Chat, "Messages", &new, true),
        (Icon::Settings, "Settings", "", true),
    ];
    // (on a bar two by two, under the app's strip or centred)
    let top = match (G::BAR, d.home.app.is_some()) {
        // (the clock and the rows centred on a taller glass)
        (false, false) => G::DY + HOME_ROWS_Y,
        (false, true) => HOME_ROWS_Y,
        (true, true) => G::CONTENT.y + G::HOME_STRIP_H + 1,
        (true, false) => G::CONTENT.y + (G::CONTENT.h - 2 * HOME_ROW_H) / 2,
    };
    for (i, (ic, label, value, chevron)) in rows.iter().enumerate() {
        let r = if G::BAR {
            let w = (G::W - 4) / 2;
            let (col, row) = (i as i32 % 2, i as i32 / 2);
            Rect::new(2 + col * w, top + row * HOME_ROW_H, w, HOME_ROW_H)
        } else {
            Rect::new(2, top + i as i32 * HOME_ROW_H, G::W - 4, HOME_ROW_H)
        };
        // (a bar's half-width rows have no room for the chevrons)
        kit::row1(c, r, Some(*ic), label, value, *chevron && !G::BAR, i == focus);
    }
    let sel = if focus == 0 { "Call" } else { "Open" };
    kit::hint_bar::<G>(c, d, Hint::Hold("Talk"), Hint::Double(sel));
}

/// The rows of Chats and Messages: (bot, the thread's session or `None` for the bot's row,
/// the name for a call screen). Empty while the bots load.
pub(crate) fn entries(d: &crate::Data) -> Vec<(u32, Option<u32>, String)> {
    let mut v = Vec::new();
    if let Some(Listing::Items(bots)) = &d.bots {
        for b in bots {
            v.push((b.id, None, b.name.clone()));
            for s in d.threads(b.id) {
                let name = if s.title.is_empty() {
                    b.name.clone()
                } else {
                    s.title.clone()
                };
                v.push((b.id, Some(s.id), name));
            }
        }
    }
    v
}

/// One entry of the flat list.
enum Entry<'a> {
    Bot(&'a BotItem),
    Thread(&'a SessionItem, bool),
}

impl Entry<'_> {
    fn h(&self) -> i32 {
        match self {
            Entry::Bot(_) => ROW2,
            Entry::Thread(..) => ROW1,
        }
    }
}

/// Chats (`reading == false`: select calls) or Messages (select opens the chat).
pub fn chats<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, focus: usize, reading: bool) {
    let d = &p.data;
    let title = if reading { "Messages" } else { "Chats" };
    let bots = match &d.bots {
        Some(Listing::Items(b)) => b,
        Some(Listing::Failed(why)) => {
            kit::status_bar::<G>(c, d, title, Right::Time);
            let t = match why {
                LoadFail::Offline => "No connection.",
                LoadFail::Timeout => "The server did not answer.",
                LoadFail::Unauthorized => "Sign in again in Settings.",
                LoadFail::Server => "The server had a problem.",
            };
            kit::dialog::<G>(c, "Could not load the chats", t, &SMALL, &["Retry"], 0);
            kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::Double("Retry"));
            return;
        }
        _ => {
            kit::status_bar::<G>(c, d, title, Right::Time);
            kit::state::<G>(c, G::CONTENT, Some(Icon::Sync), "Loading…", "");
            kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::None);
            return;
        }
    };
    let mut entries = Vec::new();
    for b in bots {
        entries.push(Entry::Bot(b));
        let threads = d.threads(b.id);
        for (i, s) in threads.iter().enumerate() {
            entries.push(Entry::Thread(s, i + 1 == threads.len()));
        }
    }
    // Pages of whole rows; the focus decides the page.
    let room = G::CONTENT.h - 2;
    let mut pages: Vec<usize> = Vec::from([0]);
    let mut used = 0;
    for (i, e) in entries.iter().enumerate() {
        if used + e.h() > room {
            pages.push(i);
            used = 0;
        }
        used += e.h();
    }
    let page = pages.iter().rposition(|&s| s <= focus).unwrap_or(0);
    let end = pages.get(page + 1).copied().unwrap_or(entries.len());
    kit::status_bar::<G>(c, d, title, Right::Page(page, pages.len()));
    let mut y = G::CONTENT.y + 1;
    for (i, e) in entries.iter().enumerate().take(end).skip(pages[page]) {
        let r = Rect::new(2, y, G::W - 4, e.h());
        let focused = i == focus;
        match e {
            Entry::Bot(b) => bot_row(c, p, r, b, focused, reading),
            Entry::Thread(s, last) => thread_row(c, r, s, *last, focused, reading),
        }
        y += e.h();
    }
    let sel = if reading { "Open" } else { "Call" };
    kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::Double(sel));
}

/// The right end of a focused row: what select does there.
/// `line` is the rectangle of the row's first line.
fn select_mark(c: &mut Canvas<'_>, r: Rect, line: Rect, reading: bool) -> i32 {
    let inner = kit::row_inner(r);
    if reading {
        kit::line(
            c,
            Rect::new(inner.right() - 8, line.y, 9, line.h),
            "›",
            &BODY,
            Align::Left,
        );
        inner.right() - 12
    } else {
        icons::icon(
            c,
            inner.right() - 16,
            line.cy() - 8,
            16,
            Icon::Call,
            INK,
            PAPER,
        );
        inner.right() - 20
    }
}

/// The unread dot, right-aligned at `right`, centred on `cy`.
fn dot(c: &mut Canvas<'_>, right: i32, cy: i32) -> i32 {
    c.disc(right - 8, cy - 4, 8, INK, PAPER);
    right - 12
}

/// A bot: avatar (or "…" while it works), name, last message.
fn bot_row<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, r: Rect, b: &BotItem, focused: bool, reading: bool) {
    if focused {
        kit::focus(c, r);
    }
    let inner = kit::row_inner(r);
    if b.running {
        icons::icon(c, inner.x, r.y + 8, 24, Icon::More, INK, PAPER);
    } else {
        uikit::avatar::paint(c, inner.x, r.y + 8, 24, &p.data.avatar(b), PAPER);
    }
    let mut right = inner.right();
    if focused {
        right = select_mark(c, r, Rect::new(r.x, r.y + 2, r.w, 20), reading);
    }
    if b.unread > 0 {
        right = dot(c, right, r.y + 12);
    }
    let x = inner.x + 32;
    let font = if focused { &BOLD } else { &BODY };
    kit::line(
        c,
        Rect::new(x, r.y + 2, right - x, 20),
        &b.name,
        font,
        Align::Left,
    );
    let preview = if b.running {
        "Working…"
    } else {
        b.preview.as_str()
    };
    kit::line(
        c,
        Rect::new(x, r.y + 21, inner.right() - x, 16),
        preview,
        &SMALL,
        Align::Left,
    );
}

/// A thread of the bot above, indented, one line; a rule ties it to its bot.
fn thread_row(
    c: &mut Canvas<'_>,
    r: Rect,
    s: &SessionItem,
    last: bool,
    focused: bool,
    reading: bool,
) {
    let inner = kit::row_inner(r);
    let lx = inner.x + 11;
    let h = if last { r.h / 2 } else { r.h };
    c.fill(Rect::new(lx, r.y - 6, 1, h + 6), INK);
    c.fill(Rect::new(lx, r.y + r.h / 2, 8, 1), INK);
    let fr = Rect::new(inner.x + 22, r.y, r.right() - inner.x - 22, r.h);
    if focused {
        kit::focus(c, fr);
    }
    let ic = match s.kind {
        SessionKind::Main => Icon::Chat,
        SessionKind::Direct | SessionKind::SlackDm | SessionKind::TeamsDm => Icon::Person,
        SessionKind::Group | SessionKind::TeamsGroup => Icon::Group,
        SessionKind::SlackThread | SessionKind::TeamsThread => Icon::Tag,
        SessionKind::External => Icon::At,
    };
    let x = fr.x + 6;
    icons::icon(c, x, r.y + 5, 16, ic, INK, PAPER);
    let mut right = inner.right();
    if focused {
        right = select_mark(c, r, r, reading);
    }
    if s.unread > 0 {
        right = dot(c, right, r.cy());
    }
    let title = if s.title.is_empty() {
        match s.kind {
            SessionKind::Main => "Main chat",
            SessionKind::Direct => "Direct messages",
            SessionKind::Group => "Group chat",
            SessionKind::External => "External chat",
            SessionKind::SlackDm => "Slack DM",
            SessionKind::SlackThread => "Slack thread",
            SessionKind::TeamsDm => "Teams chat",
            SessionKind::TeamsThread => "Teams thread",
            SessionKind::TeamsGroup => "Teams group",
        }
    } else {
        s.title.as_str()
    };
    let font = if focused { &BOLD } else { &BODY };
    kit::line(
        c,
        Rect::new(x + 22, r.y, right - x - 24, r.h),
        title,
        font,
        Align::Left,
    );
}
