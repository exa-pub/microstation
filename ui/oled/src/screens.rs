//! Every screen, a pure function of [`Oled`]: the state machine's data and screen as rows of
//! text. A screen is a list (rows, the focused one inverted), a card (what it says, then its
//! options, the focused one inverted), or a QR code with its text beside it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use uifocus::content::{self, Kind, HOME, UTC_OFFSETS};
use uifocus::transcript::{self, PREVIEW};
use uifocus::{ChatAt, Dict, Screen};
use uikit::canvas::Canvas;
use uikit::font::{Font, BOLD, SMALL, TITLE};
use uikit::strings::{nth, EN};
use uikit::text::{self, Align, Colors};
use uikit::util::utc_offset;
use uikit::Rect;
use uimodel::{
    BotActivity, Keys, Listing, RowKind, SignInModel, SkillState, SonicPhase, TalkFail, TalkModel,
    WakeAction, WifiModel,
};

use crate::layout::{Lay, ROW};
use crate::Oled;

// ---------------------------------------------------------------------------------- frame

/// Draw the screen (into the canvas's clip).
pub(crate) fn draw(c: &mut Canvas<'_>, p: &Oled) {
    let th = c.th;
    let lay = &p.lay;
    c.fill(lay.full(), th.bg);
    let d = &p.core.data;
    if p.core.dialog() {
        backend_dialog(c, p);
    } else {
        match &p.core.screen {
            Screen::Boot => boot(c, p),
            Screen::Buttons { page } => buttons_card(c, p, *page),
            Screen::Wifi { focus, sonic } => wifi(c, p, *focus, *sonic),
            Screen::SignIn { code_page } => signin(c, p, *code_page),
            Screen::Skill { focus } => skill_offer(c, p, *focus),
            Screen::Home { focus } => home(c, p, *focus),
            Screen::Bots { focus } => bots(c, p, *focus),
            Screen::Chat(at) => chat(c, p, *at),
            Screen::Call { focus } => call(c, p, *focus),
            Screen::Talk => talk(c, p),
            Screen::Settings { focus } => settings(c, p, *focus),
            Screen::Volume => level(c, p, "Volume", d.settings.volume),
            Screen::Brightness => level(c, p, "Brightness", d.settings.brightness),
            Screen::TimeZone { focus } => {
                let cur = d.utc_offset;
                let rows: Vec<(String, String)> = UTC_OFFSETS
                    .iter()
                    .map(|&o| {
                        let mark = if o == cur { "✓" } else { "" };
                        (utc_offset(o).as_str().into(), mark.into())
                    })
                    .collect();
                list(c, p, "Time zone", &rows, Some(*focus));
            }
            Screen::About { focus } => {
                let rows: Vec<(String, String)> = content::about_rows(d)
                    .into_iter()
                    .map(|(t, detail, _)| (t, detail))
                    .collect();
                list(c, p, "About", &rows, Some(*focus));
            }
            Screen::SkillPage { focus } => skill_page(c, p, *focus),
            Screen::Account { focus } => {
                let who = d.settings.account.as_deref().unwrap_or("Not signed in");
                card(c, p, "Account", "Signed in as", who, &["Sign out"], *focus);
            }
            Screen::Ask { ask, focus } => {
                let (title, q, t) = content::ask_text(ask, d);
                card(c, p, title, q, t, content::ask_options(ask), *focus);
            }
            Screen::App => {
                if let Some(a) = &d.app {
                    if !a.fullscreen {
                        bar(c, p, &a.name);
                    }
                }
            }
        }
    }
    if d.wake_call.is_some() {
        wake_card(c, p);
    }
    toast(c, p);
}

/// The title line and the rule under it (where the screen has one): the bot at work on the
/// station takes the title's place; the time on the right.
fn bar(c: &mut Canvas<'_>, p: &Oled, title: &str) {
    bar_with(c, p, title, true)
}

/// The title line, with the time on its right or not.
fn bar_with(c: &mut Canvas<'_>, p: &Oled, title: &str, time: bool) {
    let lay = &p.lay;
    if !lay.title {
        return;
    }
    let th = c.th;
    let d = &p.core.data;
    let r = lay.bar();
    let title = match d.remote.as_ref() {
        Some(r) => uifocus::kit::remote_text(r),
        None => title,
    };
    let clock = d
        .status
        .time
        .filter(|_| time)
        .map(|(h, m)| format!("{h}:{m:02}"));
    let cw = clock.as_deref().map_or(0, |s| text::measure(&SMALL, s) + 4);
    line(
        c,
        Rect::new(1, r.y, r.w - cw - 2, r.h),
        title,
        th.text,
        Align::Left,
    );
    if let Some(s) = clock {
        line(
            c,
            Rect::new(r.right() - cw, r.y, cw - 1, r.h),
            &s,
            th.text,
            Align::Right,
        );
    }
    c.fill(Rect::new(0, r.bottom() - 1, lay.w, 1), th.divider);
}

/// A line of small text in `r`, cut with "…" where it is too long.
fn line(c: &mut Canvas<'_>, r: Rect, s: &str, fg: uikit::Color, a: Align) {
    let bg = c.th.bg;
    text::label(c, r, s, &SMALL, fg, bg, a);
}

/// A row: the label left, the value right; inverted when focused.
fn row(c: &mut Canvas<'_>, r: Rect, label: &str, value: &str, focused: bool, a: Align) {
    let th = c.th;
    let (fg, bg) = if focused {
        (th.on_primary, th.primary)
    } else {
        (th.text, th.bg)
    };
    c.fill(r, bg);
    let inner = Rect::new(r.x + 3, r.y, r.w - 6, r.h);
    let vw = if value.is_empty() {
        0
    } else {
        (text::measure(&SMALL, value) + 6).min(inner.w / 2)
    };
    text::label(
        c,
        Rect::new(inner.x, inner.y, inner.w - vw, inner.h),
        label,
        &SMALL,
        fg,
        bg,
        a,
    );
    if vw > 0 {
        text::label(
            c,
            Rect::new(inner.right() - vw, inner.y, vw, inner.h),
            value,
            &SMALL,
            fg,
            bg,
            Align::Right,
        );
    }
}

/// A list under its title: the rows around the focused one.
fn list(
    c: &mut Canvas<'_>,
    p: &Oled,
    title: &str,
    rows: &[(String, String)],
    focus: Option<usize>,
) {
    let lay = &p.lay;
    bar(c, p, title);
    let vis = lay.rows() as usize;
    let first = uifocus::kit::window(rows.len(), vis, focus.unwrap_or(0));
    for (k, (label, value)) in rows.iter().skip(first).take(vis).enumerate() {
        let r = lay.row(k as i32);
        row(c, r, label, value, focus == Some(first + k), Align::Left);
    }
    // more above or below: a tick on the right edge
    if rows.len() > vis {
        let th = c.th;
        let b = lay.body();
        let h = (b.h * vis as i32 / rows.len() as i32).max(3);
        let y = b.y + (b.h - h) * first as i32 / (rows.len() - vis).max(1) as i32;
        c.fill(Rect::new(lay.w - 1, y, 1, h), th.divider);
    }
}

/// The option row at the bottom: the focused option, inverted, with its place among them.
fn options(c: &mut Canvas<'_>, p: &Oled, opts: &[&str], focus: usize) {
    if opts.is_empty() {
        return;
    }
    let lay = &p.lay;
    let r = lay.row(lay.rows() - 1);
    let f = focus.min(opts.len() - 1);
    let place = if opts.len() > 1 {
        format!("{}/{}", f + 1, opts.len())
    } else {
        String::new()
    };
    row(c, r, opts[f], &place, true, Align::Left);
}

/// What a card says: `head` on the first row, `body` wrapped under it, in `rows` rows from
/// the body's top.
fn say(c: &mut Canvas<'_>, p: &Oled, head: &str, body: &str, rows: i32) {
    let th = c.th;
    let lay = &p.lay;
    if rows <= 0 {
        return;
    }
    let mut at = 0;
    if !head.is_empty() {
        line(c, inset(lay.row(0)), head, th.text, Align::Left);
        at = 1;
    }
    if !body.is_empty() && at < rows {
        let r = lay.row(at);
        let r = Rect::new(r.x + 3, r.y, r.w - 6, (rows - at) * ROW);
        uifocus::kit::para(
            c,
            r,
            body,
            &SMALL,
            (rows - at) as u16,
            Align::Left,
            th.text,
            th.bg,
        );
    }
}

fn inset(r: Rect) -> Rect {
    Rect::new(r.x + 3, r.y, r.w - 6, r.h)
}

/// A card: the title on the title line, what it says, its options.
fn card(
    c: &mut Canvas<'_>,
    p: &Oled,
    title: &str,
    head: &str,
    body: &str,
    opts: &[&str],
    focus: usize,
) {
    let lay = &p.lay;
    bar(c, p, title);
    let rows = lay.rows() - i32::from(!opts.is_empty());
    // (without a title line, the title only where the card says nothing else)
    let head = if head.is_empty() && body.is_empty() && !lay.title {
        title
    } else {
        head
    };
    say(c, p, head, body, rows);
    options(c, p, opts, focus);
}

/// What the app draws itself.
pub(crate) fn app_area(p: &Oled) -> Option<Rect> {
    let d = &p.core.data;
    match p.core.screen {
        Screen::App if !p.core.dialog() => match &d.app {
            Some(a) if a.fullscreen => Some(p.lay.full()),
            Some(_) => Some(p.lay.body()),
            None => None,
        },
        Screen::Home { .. } if d.home.app.is_some() && !p.core.dialog() => {
            Some(home_app_rect(&p.lay))
        }
        _ => None,
    }
}

/// The partial picture of the audio levels on this screen: the meter's row.
pub(crate) fn meter_rect(p: &Oled) -> Option<Rect> {
    let d = &p.core.data;
    if p.core.dialog() || d.wake_call.is_some() || d.toast.is_some() {
        return None;
    }
    let lay = &p.lay;
    match &p.core.screen {
        Screen::Wifi { sonic: true, .. } if d.sonic_qr.is_some() => {
            let b = lay.beside_qr();
            Some(Rect::new(b.x, b.bottom() - 8, b.w, 8))
        }
        Screen::Wifi { sonic: true, .. } => Some(meter_row(lay)),
        Screen::Chat(_) if matches!(d.dict, Dict::Recording(_)) => Some(meter_row(lay)),
        Screen::Call { .. } => Some(meter_row(lay)),
        Screen::Talk if d.talk == Some(TalkModel::Recording) => Some(meter_row(lay)),
        _ => None,
    }
}

/// The row a meter takes: the one above the options (the last without them).
fn meter_row(lay: &Lay) -> Rect {
    lay.row((lay.rows() - 2).max(0))
}

/// The newest audio levels as bars in `r`.
fn meter(c: &mut Canvas<'_>, r: Rect, levels: &uifocus::Levels) {
    let th = c.th;
    c.fill(r, th.bg);
    let n = ((r.w - 6) / 3).max(1) as usize;
    let x0 = r.x + 3;
    for (k, &v) in levels.tail(n).iter().enumerate() {
        let h = ((v as i32 * (r.h - 2)) / 100).max(1);
        let y = r.y + (r.h - h) / 2;
        c.fill(Rect::new(x0 + k as i32 * 3, y, 2, h), th.text);
    }
}

/// The toast: the bottom row, inverted.
fn toast(c: &mut Canvas<'_>, p: &Oled) {
    let Some((_, s)) = &p.core.data.toast else {
        return;
    };
    let lay = &p.lay;
    row(
        c,
        Rect::new(0, lay.h - ROW, lay.w, ROW),
        s,
        "",
        true,
        Align::Center,
    );
}

// --------------------------------------------------------------------------------- setup

fn boot(c: &mut Canvas<'_>, p: &Oled) {
    let th = c.th;
    let lay = &p.lay;
    let s = if p.core.data.boot.is_empty() {
        "Starting…"
    } else {
        p.core.data.boot.as_str()
    };
    let name: &'static Font = if lay.title { &BOLD } else { &SMALL };
    let nh = name.line_height();
    let y = (lay.h - nh - ROW) / 2;
    text::label(
        c,
        Rect::new(0, y, lay.w, nh),
        "MicroStation",
        name,
        th.text,
        th.bg,
        Align::Center,
    );
    line(
        c,
        Rect::new(2, y + nh, lay.w - 4, ROW),
        s,
        th.text,
        Align::Center,
    );
}

/// The legend's lines: what each key does, one gesture a line, worded to fit a row.
fn legend(keys: Keys) -> Vec<String> {
    let mut out = Vec::new();
    for (key, press, twice, held) in uifocus::input::legend(keys) {
        let press = if *press == "Next · Previous" {
            "Next · Prev"
        } else {
            press
        };
        out.push(format!("{key}: {press}"));
        if !twice.is_empty() {
            out.push(format!("{key} 2×: {twice}"));
        }
        if !held.is_empty() {
            match key.strip_prefix("Key ") {
                Some(n) => out.push(format!("Hold {n}: {held}")),
                None => out.push(format!("Hold: {held}")),
            }
        }
    }
    out
}

/// How many pages the buttons card takes: the rows above "Continue" each.
pub(crate) fn buttons_pages(lay: &Lay, keys: Keys) -> usize {
    let per = (lay.rows() - 1).max(1) as usize;
    legend(keys).len().div_ceil(per).max(1)
}

fn buttons_card(c: &mut Canvas<'_>, p: &Oled, page: usize) {
    let th = c.th;
    let lay = &p.lay;
    let pages = buttons_pages(lay, p.core.keys);
    let page = page.min(pages - 1);
    if pages > 1 {
        bar(c, p, &format!("Buttons {}/{}", page + 1, pages));
    } else {
        bar(c, p, "Buttons");
    }
    let per = (lay.rows() - 1).max(1) as usize;
    for (k, s) in legend(p.core.keys)
        .iter()
        .skip(page * per)
        .take(per)
        .enumerate()
    {
        let r = lay.row(k as i32);
        line(
            c,
            Rect::new(r.x + 2, r.y, r.w - 4, r.h),
            s,
            th.text,
            Align::Left,
        );
    }
    options(c, p, &["Continue"], 0);
}

fn wifi(c: &mut Canvas<'_>, p: &Oled, focus: usize, sonic: bool) {
    let d = &p.core.data;
    if sonic {
        return sonic_page(c, p);
    }
    match d.wifi.as_ref().unwrap_or(&WifiModel::Scanning) {
        WifiModel::Scanning => card(c, p, "Wi‑Fi", "Looking for networks…", "", &[], 0),
        WifiModel::Networks(nets) => {
            let mut rows: Vec<(String, String)> = nets
                .iter()
                .map(|n| {
                    let mark = if n.connected {
                        "✓"
                    } else if n.secured {
                        "*"
                    } else {
                        ""
                    };
                    (n.ssid.clone(), mark.into())
                })
                .collect();
            rows.push(("Scan again".into(), String::new()));
            list(c, p, "Wi‑Fi", &rows, Some(focus));
        }
        WifiModel::Connecting { ssid } => card(c, p, "Wi‑Fi", "Connecting…", ssid, &["Cancel"], 0),
        WifiModel::Connected { ssid } => card(c, p, "Wi‑Fi", "Connected", ssid, &[], 0),
        WifiModel::Failed { ssid, reason } | WifiModel::Retrying { ssid, reason } => {
            let t = format!("{}: {ssid}", content::wifi_fail(*reason));
            let opts = content::wifi_options(d.wifi.as_ref());
            card(c, p, "Wi‑Fi", "Could not connect", &t, opts, focus);
        }
        WifiModel::Rejected { ssid } => {
            let t = format!("{ssid} refused the saved password.");
            let opts = content::wifi_options(d.wifi.as_ref());
            card(c, p, "Wi‑Fi", "Password rejected", &t, opts, focus);
        }
    }
}

/// The receiver's phase in words.
fn sonic_phase(phase: Option<SonicPhase>) -> String {
    match phase.unwrap_or(SonicPhase::Waiting) {
        SonicPhase::Waiting => "Listening…".into(),
        SonicPhase::Hearing => "Hearing it…".into(),
        SonicPhase::Receiving(pct) => format!("Receiving {pct} %"),
        SonicPhase::Failed => "Not clear: closer".into(),
        SonicPhase::Done => "Received".into(),
    }
}

/// The password page: the QR code, the phase and the microphone beside it; without room for
/// the code, the phase alone.
fn sonic_page(c: &mut Canvas<'_>, p: &Oled) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    let phase = sonic_phase(d.sonic);
    let Some(qr) = d.sonic_qr.as_ref().filter(|q| q.fit(lay.qr().w).scale > 0) else {
        card(c, p, "Wi‑Fi", "Password by sound", &phase, &[], 0);
        let r = meter_row(lay);
        if lay.rows() > 2 {
            meter(c, Rect::new(r.x, r.y + ROW, r.w, ROW), &d.mic);
        }
        return;
    };
    qr.draw(c, lay.qr());
    let b = lay.beside_qr();
    line(
        c,
        Rect::new(b.x, b.y, b.w, ROW),
        "Scan it",
        th.text,
        Align::Left,
    );
    uifocus::kit::para(
        c,
        Rect::new(b.x, b.y + ROW, b.w, 2 * ROW),
        &phase,
        &SMALL,
        2,
        Align::Left,
        th.text,
        th.bg,
    );
    meter(c, Rect::new(b.x, b.bottom() - 8, b.w, 8), &d.mic);
}

fn signin(c: &mut Canvas<'_>, p: &Oled, _code_page: bool) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    match d.signin.as_ref() {
        Some(SignInModel::Code {
            code, expires_in_s, ..
        }) => {
            let mins = (*expires_in_s > 0).then(|| format!("{} min", expires_in_s.div_ceil(60)));
            if let Some(qr) = d.signin_qr.as_ref().filter(|q| q.fit(lay.qr().w).scale > 0) {
                qr.draw(c, lay.qr());
                let b = lay.beside_qr();
                let f: &'static Font = if text::measure(&BOLD, code) <= b.w {
                    &BOLD
                } else {
                    &SMALL
                };
                line(
                    c,
                    Rect::new(b.x, b.y, b.w, ROW),
                    "Code",
                    th.text,
                    Align::Left,
                );
                text::label(
                    c,
                    Rect::new(b.x, b.y + ROW, b.w, f.line_height()),
                    code,
                    f,
                    th.text,
                    th.bg,
                    Align::Left,
                );
                if let Some(m) = mins {
                    line(
                        c,
                        Rect::new(b.x, b.bottom() - ROW, b.w, ROW),
                        &m,
                        th.text,
                        Align::Left,
                    );
                }
                return;
            }
            // no room for the code: the code alone
            bar(c, p, "Sign in");
            let b = lay.body();
            let f: &'static Font = if lay.title { &TITLE } else { &BOLD };
            let y = b.y + (b.h - f.line_height()).max(0) / 2;
            text::label(
                c,
                Rect::new(0, y, lay.w, f.line_height()),
                code,
                f,
                th.text,
                th.bg,
                Align::Center,
            );
        }
        Some(SignInModel::Failed(why)) => {
            let (t, b) = content::signin_fail(*why);
            card(c, p, "Sign in", t, b, &content::SIGNIN_OPTIONS, 0);
        }
        Some(SignInModel::Done { account }) => card(c, p, "Sign in", "Signed in", account, &[], 0),
        Some(SignInModel::Preparing) | None => card(c, p, "Sign in", "Getting a code…", "", &[], 0),
    }
}

fn skill_offer(c: &mut Canvas<'_>, p: &Oled, focus: usize) {
    let d = &p.core.data;
    let opts = content::skill_offer_options(&d.skill);
    let (h, b) = match d.skill {
        SkillState::Installing | SkillState::Removing => ("Adding the skill…", ""),
        SkillState::Installed { .. } => ("Skill added", "Your bots know this station."),
        SkillState::Failed(_) => ("Could not add it", "The server is not responding."),
        SkillState::NotInstalled => ("Add a bot skill?", "It tells your bots what this does."),
    };
    card(c, p, "Bot skill", h, b, opts, focus);
}

fn skill_page(c: &mut Canvas<'_>, p: &Oled, focus: usize) {
    let d = &p.core.data;
    let mut opts: Vec<&str> = content::skill_options(&d.skill).to_vec();
    if p.core.keys == Keys::One {
        opts.push("Back");
    }
    let (h, b) = match d.skill {
        SkillState::Installing | SkillState::Removing => ("Working on it…", ""),
        SkillState::Installed {
            update_available: true,
        } => ("Skill added", "A new version is available."),
        SkillState::Installed { .. } => ("Skill added", "Your bots know this station."),
        SkillState::NotInstalled => ("No skill yet", "It tells your bots what this does."),
        SkillState::Failed(_) => ("Could not change it", "The server is not responding."),
    };
    card(c, p, "Bot skill", h, b, &opts, focus);
}

// ---------------------------------------------------------------------------------- home

/// Home's row of items: the last row.
fn home_row(lay: &Lay) -> Rect {
    lay.row(lay.rows() - 1)
}

/// Where a home app draws: the body above Home's items.
pub(crate) fn home_app_rect(lay: &Lay) -> Rect {
    let b = lay.body();
    Rect::new(0, b.y, lay.w, home_row(lay).y - b.y)
}

fn home(c: &mut Canvas<'_>, p: &Oled, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    let st = &d.status;
    let app = d.home.app.as_ref();
    let time = st.time.map(|(h, mi)| format!("{h}:{mi:02}"));
    let date = st.date.map(|(wd, day, month)| {
        let wd = nth(EN.weekdays, wd as usize);
        let mo = nth(EN.months, month.saturating_sub(1) as usize);
        format!("{} {day} {}", &wd[..3], &mo[..3])
    });
    let unread = d.unread();
    let news = (unread > 0).then(|| format!("{unread} new"));
    match app {
        Some(a) => bar(c, p, &a.name),
        // the clock's own: the date and what is new (the time is large below)
        None => {
            let t: Vec<&str> = [date.as_deref(), news.as_deref()]
                .into_iter()
                .flatten()
                .collect();
            bar_with(c, p, &t.join(" · "), false);
        }
    }
    // the three items side by side, the focused one inverted
    // (each as wide as its label, the room left shared out)
    let r = home_row(lay);
    let widths: Vec<i32> = HOME
        .iter()
        .map(|(_, l)| text::measure(&SMALL, l) + 2)
        .collect();
    let spare = (lay.w - widths.iter().sum::<i32>()).max(0) / 3;
    let mut x = 0;
    for (i, (_, label)) in HOME.iter().enumerate() {
        let w = if i == 2 { lay.w - x } else { widths[i] + spare };
        let cell = Rect::new(x, r.y, w, r.h);
        let (fg, bg) = if focus == i {
            (th.on_primary, th.primary)
        } else {
            (th.text, th.bg)
        };
        c.fill(cell, bg);
        text::label(c, cell, label, &SMALL, fg, bg, Align::Center);
        x += w;
    }
    if app.is_some() {
        return;
    }
    let area = home_app_rect(lay);
    let Some(time) = time else { return };
    if lay.title {
        let f: &'static Font = &TITLE;
        let y = area.y + (area.h - f.line_height()) / 2;
        text::label(
            c,
            Rect::new(0, y, lay.w, f.line_height()),
            &time,
            f,
            th.text,
            th.bg,
            Align::Center,
        );
    } else {
        // the time, and the date and what is new as far as they fit
        let mut t = time;
        for more in [date, news].into_iter().flatten() {
            let longer = format!("{t}  {more}");
            if text::measure(&SMALL, &longer) > area.w - 6 {
                break;
            }
            t = longer;
        }
        line(c, inset(area), &t, th.text, Align::Center);
    }
}

// ---------------------------------------------------------------------------------- lists

fn bots(c: &mut Canvas<'_>, p: &Oled, focus: usize) {
    let d = &p.core.data;
    match &d.bots {
        Some(Listing::Items(bots)) if !bots.is_empty() => {
            let rows: Vec<(String, String)> = content::entries(d)
                .into_iter()
                .map(|e| {
                    let unread = e.session.is_none() && d.bot(e.bot).is_some_and(|b| b.unread > 0);
                    let name = if e.session.is_some() {
                        format!("  {}", e.name)
                    } else {
                        e.name
                    };
                    (name, if unread { "•".into() } else { String::new() })
                })
                .collect();
            list(c, p, "Chats", &rows, Some(focus));
        }
        Some(Listing::Items(_)) => card(c, p, "Chats", "No bots yet", "", &[], 0),
        Some(Listing::Failed(f)) => card(
            c,
            p,
            "Chats",
            content::load_fail(*f),
            "Select to try again",
            &[],
            0,
        ),
        Some(Listing::Loading) | None => card(c, p, "Chats", "Loading…", "", &[], 0),
    }
}

fn chat(c: &mut Canvas<'_>, p: &Oled, at: ChatAt) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    let ch = &d.chat;
    let title = if ch.title.is_empty() {
        "Chat"
    } else {
        ch.title.as_str()
    };
    let opts: Vec<&str> = content::chat_options(&d.dict)
        .iter()
        .map(|(_, l)| *l)
        .collect();
    let focus = at.view.is_none().then_some(at.focus);
    if ch.rows.is_empty() && ch.preview.is_none() && d.dict == Dict::Idle {
        let (h, b) = match ch.failed {
            Some(f) => (content::load_fail(f), "Select to try again"),
            None if ch.loading => ("Loading…", ""),
            None => ("No messages yet", ""),
        };
        return card(c, p, title, h, b, &opts, at.focus);
    }
    if let Dict::Recording(t0) = d.dict {
        // (the time runs on the meter's row: what a level update repaints)
        let tm = uifocus::kit::mins_secs(p.core.now().wrapping_sub(t0) / 1000);
        if lay.rows() > 2 {
            card(c, p, title, "Recording", "", &opts, at.focus);
            let r = meter_row(lay);
            let tw = text::measure(&SMALL, &tm) + 6;
            meter(c, Rect::new(r.x, r.y, r.w - tw, r.h), &d.mic);
            line(
                c,
                Rect::new(r.right() - tw, r.y, tw - 3, r.h),
                &tm,
                th.text,
                Align::Right,
            );
        } else {
            card(c, p, title, &format!("Recording {tm}"), "", &opts, at.focus);
        }
        return;
    }
    if d.dict != Dict::Idle {
        let s = match &d.dict {
            Dict::Recognising => "Recognising…".into(),
            Dict::Result(s) => s.clone(),
            Dict::Failed(f) => String::from(content::dict_fail(*f)),
            Dict::Recording(_) | Dict::Idle => String::new(),
        };
        return card(c, p, title, "", &s, &opts, at.focus);
    }
    bar(c, p, title);
    transcript_view(c, p, lay.chat_view(), at);
    match focus {
        Some(f) => options(c, p, &opts, f),
        None => {
            // reading: the actions' row says how to get back
            let r = lay.row(lay.rows() - 1);
            line(c, inset(r), "Back: the actions", th.text, Align::Center);
        }
    }
}

/// The transcript in `view`, its top at `at.view` (or the newest end): plain text, the
/// user's messages framed on the right.
fn transcript_view(c: &mut Canvas<'_>, p: &Oled, view: Rect, at: ChatAt) {
    let th = c.th;
    let d = &p.core.data;
    let t = &p.core.transcript;
    let s = &t.style;
    // what the bot is doing takes the view's last line
    let act = match &d.chat.activity {
        Some(BotActivity::Thinking) => Some("Thinking…"),
        Some(BotActivity::Tool(_)) => Some("Jotting it down…"),
        Some(BotActivity::Typing) => Some("Typing…"),
        _ => None,
    };
    let act_h = if act.is_some() { ROW } else { 0 };
    let top = match at.view {
        None => (t.total + act_h - view.h).max(0),
        Some(_) => t.top(at.view),
    };
    let x0 = view.x + 2;
    let old = c.push_clip(view);
    for b in &t.blocks {
        let y = view.y + b.y - top;
        if y + b.h <= view.y {
            continue;
        }
        if y >= view.bottom() {
            break;
        }
        let text_s: &str = if b.id == PREVIEW {
            d.chat.preview.as_deref().unwrap_or("")
        } else {
            d.chat
                .rows
                .iter()
                .find(|r| r.id == b.id)
                .map_or("", |r| r.text.as_str())
        };
        let user = matches!(b.kind, RowKind::User | RowKind::UserFile);
        let x = if user { x0 + s.col - b.w } else { x0 };
        let para = transcript::para(s, b.kind, text_s);
        if user {
            let r = Rect::new(x, y, b.w, b.h);
            for e in [
                Rect::new(r.x, r.y, r.w, 1),
                Rect::new(r.x, r.bottom() - 1, r.w, 1),
                Rect::new(r.x, r.y, 1, r.h),
                Rect::new(r.right() - 1, r.y, 1, r.h),
            ] {
                c.fill(e, th.text);
            }
        }
        if matches!(b.kind, RowKind::File | RowKind::UserFile | RowKind::Call) {
            // a card is one line: the name, a file's size on the right
            let r = Rect::new(x + s.pad_x, y, b.w - 2 * s.pad_x, b.h);
            let (name, size) = text_s.split_once('\n').unwrap_or((text_s, ""));
            let sw = if size.is_empty() {
                0
            } else {
                text::measure(&SMALL, size) + 6
            };
            let name = if b.kind == RowKind::Call {
                content::call_row(name, &SMALL, r.w)
            } else {
                name.into()
            };
            line(
                c,
                Rect::new(r.x, r.y, r.w - sw, r.h),
                &name,
                th.text,
                Align::Left,
            );
            line(c, r, size, th.text, Align::Right);
            continue;
        }
        text::draw_para_marked(
            c,
            x + s.pad_x,
            y + s.pad_y,
            b.w - 2 * s.pad_x,
            &para,
            &Colors::on(th, th.text, th.bg),
            &b.marks,
        );
    }
    if let Some(a) = act {
        let r = Rect::new(view.x, view.bottom() - act_h, view.w, act_h);
        c.fill(r, th.bg);
        line(c, inset(r), a, th.text, Align::Left);
    }
    c.set_clip(old);
}

// ---------------------------------------------------------------------------------- calls

fn call(c: &mut Canvas<'_>, p: &Oled, focus: usize) {
    let lay = &p.lay;
    let d = &p.core.data;
    let name = d.call.as_ref().map_or("Call", |c| c.name.as_str());
    let (state, hint) = content::call_state(d);
    let mut head = String::from(state);
    if let Some(call) = d.call.as_ref().filter(|c| c.since.is_some()) {
        head = format!("{state} {}", uifocus::kit::mins_secs(call.secs));
    }
    let caption = d
        .call
        .as_ref()
        .and_then(|c| c.caption.as_ref())
        .map_or(hint, |c| c.text.as_str());
    let opts: Vec<&str> = content::call_options(d).iter().map(|(_, l)| *l).collect();
    let speaking = d.call.as_ref().is_some_and(|c| {
        matches!(
            c.model.phase,
            uimodel::CallPhase::Listening | uimodel::CallPhase::Speaking
        )
    });
    if lay.rows() > 2 && speaking {
        // the name, the state, the sound, the controls
        card(c, p, name, &head, "", &opts, focus);
        let levels = match d.call.as_ref().map(|c| c.model.phase) {
            Some(uimodel::CallPhase::Speaking) => &d.spk,
            _ => &d.mic,
        };
        meter(c, meter_row(lay), levels);
        return;
    }
    card(c, p, name, &head, caption, &opts, focus);
}

fn talk(c: &mut Canvas<'_>, p: &Oled) {
    let lay = &p.lay;
    let d = &p.core.data;
    let Some(t) = &d.talk else { return };
    match t {
        TalkModel::Recording => {
            card(c, p, "Grok", "Listening…", "Let go to send", &[], 0);
            if lay.rows() > 2 {
                meter(c, meter_row(lay), &d.mic);
            }
        }
        TalkModel::Recognising => card(c, p, "Grok", "Recognising…", "", &[], 0),
        TalkModel::Thinking { heard } => card(c, p, "Grok", "Thinking…", heard, &[], 0),
        TalkModel::Answering { reply, .. } | TalkModel::Answered { reply, .. } => {
            card(c, p, "Grok", "", reply, &[], 0)
        }
        TalkModel::Failed(why) => {
            let s = match why {
                TalkFail::NoSpeech => "Didn't catch that",
                TalkFail::Offline => "No connection",
            };
            card(c, p, "Grok", s, "", &[], 0)
        }
    }
}

// ------------------------------------------------------------------------------- settings

fn settings(c: &mut Canvas<'_>, p: &Oled, focus: usize) {
    let rows: Vec<(String, String)> = content::settings_rows(&p.core.data, p.core.keys)
        .into_iter()
        .map(|(_, _, label, value, kind)| {
            let value = if kind == Kind::Page && value.len() > 8 {
                String::from("›")
            } else {
                value
            };
            (String::from(label), value)
        })
        .collect();
    list(c, p, "Settings", &rows, Some(focus));
}

fn level(c: &mut Canvas<'_>, p: &Oled, title: &str, v: u8) {
    let th = c.th;
    let lay = &p.lay;
    bar(c, p, title);
    let v = v.min(100) as i32;
    let b = lay.body();
    let s = format!("{v} %");
    let (f, bar_h): (&'static Font, i32) = if lay.title { (&BOLD, 8) } else { (&SMALL, 6) };
    let fh = f.line_height();
    let y = b.y + (b.h - fh - bar_h - 2).max(0) / 2;
    text::label(
        c,
        Rect::new(0, y, lay.w, fh),
        &s,
        f,
        th.text,
        th.bg,
        Align::Center,
    );
    // ten segments
    let gap = 2;
    let seg = (lay.w - 16 - 9 * gap) / 10;
    let x0 = (lay.w - (10 * seg + 9 * gap)) / 2;
    for k in 0..10 {
        let r = Rect::new(x0 + k * (seg + gap), y + fh + 1, seg, bar_h);
        if k < (v + 5) / 10 {
            c.fill(r, th.text);
        } else {
            c.fill(Rect::new(r.x, r.bottom() - 1, r.w, 1), th.text);
        }
    }
}

// -------------------------------------------------------------------------------- overlays

fn backend_dialog(c: &mut Canvas<'_>, p: &Oled) {
    let d = &p.core.data;
    let Some((title, body, opts)) = content::backend_dialog(d) else {
        return;
    };
    let f = p.core.dialog_focus.min(opts.len() - 1);
    let head = if d.permission.is_some() {
        "Bot asks"
    } else {
        "Update"
    };
    card(c, p, head, &title, &body, opts, f);
}

fn wake_card(c: &mut Canvas<'_>, p: &Oled) {
    let th = c.th;
    let lay = &p.lay;
    let Some(w) = &p.core.data.wake_call else {
        return;
    };
    c.fill(lay.full(), th.bg);
    let head = match w.kind {
        WakeAction::Call => format!("Calling {}…", w.name),
        WakeAction::Message => format!("Message for {}", w.name),
    };
    card(c, p, "Hey Grok", &head, "", &["Cancel"], 0);
}
