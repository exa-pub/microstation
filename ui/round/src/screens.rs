//! Every screen, a pure function of [`Round`], laid out in the inscribed circle; and where its
//! items are, for taps.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use uifocus::content::{self, Kind, HOME, UTC_OFFSETS};
use uifocus::kit::{self, Btn, Tone};
use uifocus::transcript::PREVIEW;
use uifocus::{ChatAt, Dict, Intent, Screen};
use uikit::avatar;
use uikit::canvas::Canvas;
use uikit::font::{Font, CLOCK, CODE, MONO, SMALL, TITLE};
use uikit::icons::{self, Icon};
use uikit::strings::{nth, EN};
use uikit::text::{self, Align, Colors, Para};
use uikit::util::utc_offset;
use uikit::{Color, Rect};
use uimodel::{
    BotActivity, CallPhase, Keys, Listing, SignInModel, SkillState, SonicPhase, TalkFail,
    TalkModel, WakeAction, WifiModel,
};

use crate::geom;
use crate::layout::Lay;
use crate::Round;

// ---------------------------------------------------------------------------------- frame

/// Draw the screen (into the canvas's clip).
pub(crate) fn draw(c: &mut Canvas<'_>, p: &Round) {
    let th = c.th;
    let lay = &p.lay;
    c.fill(lay.full(), th.bg);
    let d = &p.core.data;
    if p.core.dialog() {
        backend_dialog(c, p);
    } else {
        match &p.core.screen {
            Screen::Boot => boot(c, p),
            Screen::Buttons { .. } => buttons_card(c, p),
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
            Screen::TimeZone { focus } => time_zone(c, p, *focus),
            Screen::About { focus } => about(c, p, *focus),
            Screen::SkillPage { focus } => skill_page(c, p, *focus),
            Screen::Account { focus } => {
                top(c, p, "Account");
                let who = d.settings.account.as_deref().unwrap_or("Not signed in");
                dialog(c, p, "Signed in as", who, &["Sign out"], *focus);
            }
            Screen::Ask { ask, focus } => {
                let (title, q, t) = content::ask_text(ask, d);
                top(c, p, title);
                dialog(c, p, q, t, content::ask_options(ask), *focus);
            }
            Screen::App => {
                if let Some(a) = &d.app {
                    if !a.fullscreen {
                        top(c, p, &a.name);
                    }
                }
            }
        }
    }
    if d.wake_call.is_some() {
        wake_card(c, p);
    }
    if d.toast.is_some() {
        // a pill across the middle of the lower half
        let y = lay.cy + lay.r * 45 / 100;
        let t = lay.band(y, y + lay.m.btn_h + lay.m.m);
        kit::toast(c, t, &lay.m, d);
    }
}

/// The time at the top of the circle, the status icons beside it, the title under it.
fn top(c: &mut Canvas<'_>, p: &Round, title: &str) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    let st = &d.status;
    let r = lay.clock();
    let f = lay.m.small;
    let time = st
        .time
        .map(|(h, m)| format!("{h}:{m:02}"))
        .unwrap_or_default();
    let tw = text::measure(f, &time);
    kit::line(c, r, &time, f, th.text, th.bg, Align::Center);
    let cy = r.y + r.h / 2;
    let mut left = lay.cx - tw / 2 - 6;
    if let uimodel::WifiLevel::Bars(n) = st.wifi {
        left -= icons::BARS_W;
        icons::signal_bars(
            c,
            left,
            cy - icons::BARS_H / 2,
            n,
            th.text,
            th.surface_press,
        );
    } else {
        left -= 16;
        icons::icon(c, left, cy - 8, 16, Icon::WifiOff, th.text_faint, th.bg);
    }
    if matches!(st.cloud, uimodel::CloudState::Offline) {
        icons::icon(c, left - 20, cy - 8, 16, Icon::CloudOff, th.danger, th.bg);
    }
    let mut right = lay.cx + tw / 2 + 6;
    if let Some(pct) = st.battery {
        icons::battery(c, right, cy - icons::BATTERY_H / 2, pct, st.charging, th.bg);
        right += icons::BATTERY_W + 4;
    }
    if d.ear {
        icons::icon(c, right, cy - 8, 16, Icon::Hearing, th.text_dim, th.bg);
    }
    let (title, col) = match &d.remote {
        Some(r) => (kit::remote_text(r), th.accent),
        None => (title, th.text),
    };
    if !title.is_empty() {
        kit::line(
            c,
            lay.title_r(),
            title,
            lay.title,
            col,
            th.bg,
            Align::Center,
        );
    }
}

/// Where an app draws itself.
pub(crate) fn app_area(p: &Round) -> Option<Rect> {
    let d = &p.core.data;
    match p.core.screen {
        Screen::App if !p.core.dialog() => match &d.app {
            Some(a) if a.fullscreen => Some(p.lay.full()),
            Some(_) => Some(app_window(&p.lay)),
            None => None,
        },
        Screen::Home { .. } if d.home.app.is_some() && !p.core.dialog() => {
            Some(home_app_rect(&p.lay))
        }
        _ => None,
    }
}

/// A foreground app's window: the circle's middle under the title.
pub(crate) fn app_window(lay: &Lay) -> Rect {
    let top = lay.content_top();
    lay.band(top, lay.cy + lay.r * 70 / 100)
}

/// The home app's: the middle above Home's buttons.
pub(crate) fn home_app_rect(lay: &Lay) -> Rect {
    let (b, d) = lay.arc_buttons(3);
    let top = lay.content_top();
    lay.band(top, b[0].1 - d / 2 - lay.k(6))
}

/// The partial picture of the audio levels on this screen.
pub(crate) fn meter_rect(p: &Round) -> Option<Rect> {
    let d = &p.core.data;
    if p.core.dialog() || d.wake_call.is_some() || d.toast.is_some() {
        return None;
    }
    let lay = &p.lay;
    match &p.core.screen {
        Screen::Wifi { sonic: true, .. } => Some(sonic_parts(lay).1),
        Screen::Chat(_) if matches!(d.dict, Dict::Recording(_)) => {
            Some(disc_parts(lay).2.union(&disc_line(lay)))
        }
        Screen::Talk if d.talk == Some(TalkModel::Recording) => Some(disc_parts(lay).2),
        Screen::Call { .. } if !p.core.call_over() => Some(disc_parts(lay).2),
        _ => None,
    }
}

/// The focus as shown: only where keys or a knob move it (a touch screen shows none).
fn shown(p: &Round, f: usize) -> Option<usize> {
    (p.core.keys != Keys::None).then_some(f)
}

// ------------------------------------------------------------------------------ the items

/// The option pills of a question, stacked up from the lower arc.
pub(crate) fn pills(lay: &Lay, n: usize) -> Vec<Rect> {
    let h = lay.m.btn_h;
    let gap = lay.k(6);
    let bottom = lay.cy + lay.r * 80 / 100;
    (0..n as i32)
        .map(|i| {
            let y = bottom - (n as i32 - i) * h - (n as i32 - 1 - i) * gap;
            let b = lay.band(y, y + h);
            let w = b.w.min(lay.r * 150 / 100);
            Rect::new(lay.cx - w / 2, y, w, h)
        })
        .collect()
}

/// The rows of a carousel of `n` with `focus` in the middle: (index, rectangle, distance).
pub(crate) fn carousel_rows(lay: &Lay, n: usize, focus: usize) -> Vec<(usize, Rect, i32)> {
    let (band, rh) = lay.carousel();
    let mid = band.y + band.h / 2;
    let mut out = Vec::new();
    let f = focus.min(n.saturating_sub(1)) as i32;
    for i in 0..n as i32 {
        let k = i - f;
        let y = mid - rh / 2 + k * rh;
        if y < band.y || y + rh > band.bottom() {
            continue;
        }
        let b = lay.band(y, y + rh);
        out.push((i as usize, Rect::new(b.x, y + 2, b.w, rh - 4), k.abs()));
    }
    out
}

/// A list that turns like a dial: the focused row in the middle, the others fading away
/// from it; where the list is, on the right of the rim.
fn carousel(
    c: &mut Canvas<'_>,
    p: &Round,
    n: usize,
    focus: usize,
    mut item: impl FnMut(&mut Canvas<'_>, usize, Rect, Color, Color),
) {
    let th = c.th;
    let lay = &p.lay;
    for (i, r, k) in carousel_rows(lay, n, focus) {
        let (fg, bg) = match k {
            0 => (th.text, th.surface_hi),
            1 => (th.text_dim, th.bg),
            _ => (th.text_faint, th.bg),
        };
        if k == 0 {
            c.round_rect(r, r.h / 2, bg, th.bg);
        }
        item(c, i, r.inset_xy(lay.k(12), 0), fg, bg);
    }
    if n > 1 {
        // the position: a short arc on the right of the rim
        let (from, sweep) = (60, 60);
        geom::arc(
            c,
            lay.cx,
            lay.cy,
            lay.r - 3,
            3,
            from,
            sweep,
            th.surface_hi,
            th.bg,
        );
        let thumb = (sweep / n as i32).max(6);
        let at = from + (sweep - thumb) * focus.min(n - 1) as i32 / (n as i32 - 1).max(1);
        geom::arc(
            c,
            lay.cx,
            lay.cy,
            lay.r - 3,
            3,
            at,
            thumb,
            th.text_dim,
            th.bg,
        );
    }
}

/// A list row: icon, label, the value on the right.
#[allow(clippy::too_many_arguments)]
fn row(
    c: &mut Canvas<'_>,
    p: &Round,
    r: Rect,
    ic: Option<Icon>,
    label: &str,
    value: &str,
    fg: Color,
    bg: Color,
) {
    let th = c.th;
    let m = &p.lay.m;
    let mut x = r.x;
    if let Some(ic) = ic {
        icons::icon(
            c,
            x,
            r.y + (r.h - 24) / 2,
            24,
            ic,
            if fg == th.text { th.text_dim } else { fg },
            bg,
        );
        x += 30;
    }
    let mut right = r.right();
    if !value.is_empty() {
        let vw = text::measure(m.small, value).min((right - x) / 2);
        kit::line(
            c,
            Rect::new(right - vw, r.y, vw, r.h),
            value,
            m.small,
            th.text_dim.min_by(fg),
            bg,
            Align::Right,
        );
        right -= vw + 6;
    }
    kit::line(
        c,
        Rect::new(x, r.y, right - x, r.h),
        label,
        m.font,
        fg,
        bg,
        Align::Left,
    );
}

trait Dimmer {
    fn min_by(self, o: Color) -> Color;
}

impl Dimmer for Color {
    /// The dimmer of two greys.
    fn min_by(self, o: Color) -> Color {
        if o.0 < self.0 {
            o
        } else {
            self
        }
    }
}

/// Round buttons on the lower arc.
fn arc_buttons(c: &mut Canvas<'_>, p: &Round, btns: &[(Icon, Tone)], focus: Option<usize>) {
    let (pos, d) = p.lay.arc_buttons(btns.len());
    for (i, ((x, y), (ic, tone))) in pos.iter().zip(btns).enumerate() {
        kit::icon_button(c, *x, *y, d, *ic, *tone, focus == Some(i));
    }
}

/// A question: its text in the middle, the options as pills under it.
fn dialog(c: &mut Canvas<'_>, p: &Round, title: &str, body: &str, opts: &[&str], focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let rects = pills(lay, opts.len());
    let btns: Vec<Btn<'_>> = opts.iter().map(|o| (None, *o, Tone::Plain)).collect();
    kit::buttons(c, &rects, &lay.m, &btns, shown(p, focus));
    let top = lay.content_top();
    let bottom = rects.first().map_or(lay.cy, |r| r.y) - lay.k(4);
    let area = lay.band(top, bottom);
    kit::placard(c, area, &lay.m, None, title, body, lay.title);
    let _ = th;
}

/// The targets of a tap on this screen.
pub(crate) fn targets(p: &Round) -> Vec<(Rect, Intent)> {
    let lay = &p.lay;
    let d = &p.core.data;
    let pick = |rects: Vec<Rect>| -> Vec<(Rect, Intent)> {
        rects
            .into_iter()
            .enumerate()
            .map(|(i, r)| (r, Intent::Pick(i)))
            .collect()
    };
    let arc = |n: usize| -> Vec<(Rect, Intent)> {
        let (pos, dd) = lay.arc_buttons(n);
        pos.into_iter()
            .enumerate()
            .map(|(i, (x, y))| {
                (
                    Rect::new(x - dd / 2, y - dd / 2, dd, dd).inset(-4),
                    Intent::Pick(i),
                )
            })
            .collect()
    };
    let rows = |n: usize, f: usize| -> Vec<(Rect, Intent)> {
        carousel_rows(lay, n, f)
            .into_iter()
            .map(|(i, r, _)| (r, Intent::Pick(i)))
            .collect()
    };
    if let Some((_, _, opts)) = content::backend_dialog(d) {
        return pick(pills(lay, opts.len()));
    }
    match &p.core.screen {
        Screen::Home { .. } => arc(3),
        Screen::Bots { focus } => rows(content::entries(d).len().max(1), *focus),
        Screen::Settings { focus } => rows(content::settings_rows(d, p.core.keys).len(), *focus),
        Screen::TimeZone { focus } => rows(UTC_OFFSETS.len(), *focus),
        Screen::About { focus } => rows(content::about_rows(d).len(), *focus),
        Screen::Wifi {
            focus,
            sonic: false,
        } => match &d.wifi {
            Some(WifiModel::Networks(n)) => rows(n.len() + 1, *focus),
            Some(WifiModel::Connecting { .. }) => pick(pills(lay, 1)),
            w @ Some(_) => pick(pills(lay, content::wifi_options(w.as_ref()).len())),
            None => Vec::new(),
        },
        Screen::Wifi { sonic: true, .. } => {
            alloc::vec![(sonic_cancel(lay).inset(-6), Intent::Pick(0))]
        }
        Screen::SignIn { .. } => match &d.signin {
            Some(SignInModel::Failed(_)) => pick(pills(lay, 2)),
            _ => Vec::new(),
        },
        Screen::Skill { .. } => pick(pills(lay, content::skill_offer_options(&d.skill).len())),
        Screen::SkillPage { .. } => pick(pills(lay, content::skill_options(&d.skill).len())),
        Screen::Account { .. } => pick(pills(lay, 1)),
        Screen::Ask { ask, .. } => pick(pills(lay, content::ask_options(ask).len())),
        Screen::Chat(_) => {
            let chat = &d.chat;
            if chat.rows.is_empty() && chat.preview.is_none() && d.dict == Dict::Idle {
                return alloc::vec![(lay.full(), Intent::Select)];
            }
            arc(content::chat_options(&d.dict).len())
        }
        Screen::Call { .. } => arc(content::call_options(d).len()),
        Screen::Volume | Screen::Brightness => {
            let mut v = arc(3);
            v[0].1 = Intent::Prev;
            v[1].1 = Intent::Select;
            v[2].1 = Intent::Next;
            v
        }
        Screen::Talk => alloc::vec![(lay.full(), Intent::Next)],
        _ => Vec::new(),
    }
}

// --------------------------------------------------------------------------------- setup

fn boot(c: &mut Canvas<'_>, p: &Round) {
    let th = c.th;
    let lay = &p.lay;
    let s = if p.core.data.boot.is_empty() {
        "Starting…"
    } else {
        p.core.data.boot.as_str()
    };
    let y = lay.cy - icons::LOGO_PX / 2 - lay.k(16);
    icons::logo(c, lay.cx - icons::LOGO_PX / 2, y);
    let y = y + icons::LOGO_PX + 6;
    let lh = lay.title.line_height();
    kit::line(
        c,
        lay.band(y, y + lh),
        "MicroStation",
        lay.title,
        th.text,
        th.bg,
        Align::Center,
    );
    kit::line(
        c,
        lay.band(y + lh, y + lh + 18),
        s,
        &SMALL,
        th.text_dim,
        th.bg,
        Align::Center,
    );
}

fn buttons_card(c: &mut Canvas<'_>, p: &Round) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    top(c, p, "Buttons");
    let mut y = lay.content_top() + lay.k(6);
    for (key, press, twice, held) in uifocus::input::legend(p.core.keys) {
        let mut what = String::from(*press);
        if !twice.is_empty() {
            what.push_str(" · 2×: ");
            what.push_str(twice);
        }
        if !held.is_empty() {
            what.push_str(" · hold: ");
            what.push_str(held);
        }
        let lh = m.font.line_height();
        kit::line(
            c,
            lay.band(y, y + lh),
            key,
            m.font,
            th.accent,
            th.bg,
            Align::Center,
        );
        y += lh;
        let b = lay.band(y, y + 2 * m.small.line_height());
        let h = kit::para(c, b, &what, m.small, 2, Align::Center, th.text, th.bg);
        y += h + lay.k(6);
    }
    let r = pills(lay, 1)[0];
    kit::button(c, r, m, &(None, "Continue", Tone::Plain), true);
}

fn wifi(c: &mut Canvas<'_>, p: &Round, focus: usize, sonic: bool) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    if sonic {
        return sonic_page(c, p);
    }
    top(c, p, "Wi‑Fi");
    let mid = lay.band(lay.content_top(), lay.cy + lay.r / 2);
    match d.wifi.as_ref().unwrap_or(&WifiModel::Scanning) {
        WifiModel::Scanning => kit::placard(
            c,
            mid,
            m,
            Some((Icon::Wifi, th.text_dim)),
            "Looking for networks…",
            "",
            m.font,
        ),
        WifiModel::Networks(nets) => {
            carousel(c, p, nets.len() + 1, focus, |c, i, r, fg, bg| {
                let Some(net) = nets.get(i) else {
                    icons::icon(c, r.x, r.y + (r.h - 24) / 2, 24, Icon::Refresh, fg, bg);
                    kit::line(
                        c,
                        Rect::new(r.x + 30, r.y, r.w - 30, r.h),
                        "Scan again",
                        m.font,
                        fg,
                        bg,
                        Align::Left,
                    );
                    return;
                };
                icons::signal_bars(
                    c,
                    r.x + 2,
                    r.y + (r.h - icons::BARS_H) / 2,
                    net.bars.min(4),
                    fg,
                    th.surface_press,
                );
                let mut right = r.right();
                if net.connected || net.secured {
                    right -= 16;
                    let (ic, col) = if net.connected {
                        (Icon::Check, th.accent)
                    } else {
                        (Icon::Lock, th.text_faint)
                    };
                    icons::icon(c, right, r.y + (r.h - 16) / 2, 16, ic, col, bg);
                    right -= 4;
                }
                let x = r.x + icons::BARS_W + 10;
                kit::line(
                    c,
                    Rect::new(x, r.y, right - x, r.h),
                    &net.ssid,
                    m.font,
                    fg,
                    bg,
                    Align::Left,
                );
            });
        }
        WifiModel::Connecting { ssid } => {
            dialog(c, p, "Connecting…", ssid, &["Cancel"], 0);
        }
        WifiModel::Connected { ssid } => kit::placard(
            c,
            mid,
            m,
            Some((Icon::CheckCircle, th.ok)),
            "Connected",
            ssid,
            m.font,
        ),
        WifiModel::Failed { ssid, reason } | WifiModel::Retrying { ssid, reason } => {
            let t = format!("{}: {ssid}", content::wifi_fail(*reason));
            dialog(
                c,
                p,
                "Could not connect",
                &t,
                content::wifi_options(d.wifi.as_ref()),
                focus,
            );
        }
        WifiModel::Rejected { ssid } => {
            let t = format!("{ssid} refused the saved password.");
            dialog(
                c,
                p,
                "Password rejected",
                &t,
                content::wifi_options(d.wifi.as_ref()),
                focus,
            );
        }
    }
}

/// The password page: (the QR's box, the phase line with its meter).
fn sonic_parts(lay: &Lay) -> (Rect, Rect) {
    let q = lay.sonic_qr();
    let y = q.bottom() + lay.k(2);
    let h = lay.m.font.line_height() + lay.k(9);
    (q, lay.band(y, y + h))
}

fn sonic_page(c: &mut Canvas<'_>, p: &Round) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let (q, line) = sonic_parts(lay);
    if let Some(qr) = &d.sonic_qr {
        qr.draw(c, q);
    }
    // the rim: how much of the password has arrived
    let (pct, col) = match d.sonic.unwrap_or(SonicPhase::Waiting) {
        SonicPhase::Receiving(p) => (p as i32, th.accent),
        SonicPhase::Done => (100, th.ok),
        _ => (0, th.accent),
    };
    let rw = lay.k(4);
    geom::arc(
        c,
        lay.cx,
        lay.cy,
        lay.r - 2,
        rw,
        0,
        360,
        th.surface_hi,
        th.bg,
    );
    geom::arc(
        c,
        lay.cx,
        lay.cy,
        lay.r - 2,
        rw,
        0,
        pct * 360 / 100,
        col,
        th.bg,
    );
    let (col, s): (Color, String) = match d.sonic.unwrap_or(SonicPhase::Waiting) {
        SonicPhase::Waiting => (th.text, "Listening…".into()),
        SonicPhase::Hearing => (th.accent, "Hearing it…".into()),
        SonicPhase::Receiving(pct) => (th.accent, format!("Receiving {pct} %")),
        SonicPhase::Failed => (th.warn, "Not clear: closer".into()),
        SonicPhase::Done => (th.ok, "Received".into()),
    };
    let lh = m.font.line_height();
    kit::line(
        c,
        Rect::new(line.x, line.y, line.w, lh),
        &s,
        m.font,
        col,
        th.bg,
        Align::Center,
    );
    let mw = line.w / 2;
    kit::meter(
        c,
        Rect::new(lay.cx - mw / 2, line.y + lh, mw, line.h - lh),
        &d.mic,
        th.accent,
    );
    kit::button(
        c,
        sonic_cancel(lay),
        m,
        &(None, "Cancel", Tone::Plain),
        shown(p, 0).is_some(),
    );
}

/// The password page's Cancel, under the phase.
fn sonic_cancel(lay: &Lay) -> Rect {
    let (_, line) = sonic_parts(lay);
    let h = lay.k(20);
    let w = lay.k(84);
    Rect::new(lay.cx - w / 2, line.bottom() + lay.k(2), w, h)
}

fn signin(c: &mut Canvas<'_>, p: &Round, _code_page: bool) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let mid = lay.band(lay.content_top(), lay.cy + lay.r / 2);
    match d.signin.as_ref() {
        Some(SignInModel::Code {
            code, expires_in_s, ..
        }) => {
            let q = lay.signin_qr();
            if let Some(qr) = &d.signin_qr {
                qr.draw(c, q);
            }
            let face: &'static Font = if lay.big { &CODE } else { &TITLE };
            let y = q.bottom() + lay.k(2);
            let fh = face.line_height();
            kit::line(
                c,
                lay.band(y, y + fh),
                code,
                face,
                th.text,
                th.bg,
                Align::Center,
            );
            if *expires_in_s > 0 {
                let s = format!("Expires in {} min", expires_in_s.div_ceil(60));
                let y = y + fh;
                let sh = SMALL.line_height();
                if y + sh < lay.cy + lay.r - lay.k(6) {
                    kit::line(
                        c,
                        lay.band(y, y + sh),
                        &s,
                        &SMALL,
                        th.text_faint,
                        th.bg,
                        Align::Center,
                    );
                }
            }
            // the rim, as on the password page
            geom::arc(
                c,
                lay.cx,
                lay.cy,
                lay.r - 2,
                lay.k(3),
                0,
                360,
                th.surface_hi,
                th.bg,
            );
        }
        Some(SignInModel::Failed(why)) => {
            top(c, p, "Grok sign-in");
            let (t, b) = content::signin_fail(*why);
            dialog(c, p, t, b, &content::SIGNIN_OPTIONS, 0);
        }
        Some(SignInModel::Done { account }) => {
            top(c, p, "Grok sign-in");
            kit::placard(
                c,
                mid,
                m,
                Some((Icon::CheckCircle, th.ok)),
                "Signed in",
                account,
                m.font,
            );
        }
        Some(SignInModel::Preparing) | None => {
            top(c, p, "Grok sign-in");
            kit::placard(
                c,
                mid,
                m,
                Some((Icon::Sync, th.text_dim)),
                "Getting a code…",
                "",
                m.font,
            );
        }
    }
}

fn skill_offer(c: &mut Canvas<'_>, p: &Round, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    top(c, p, "Bot skill");
    let mid = lay.band(lay.content_top(), lay.cy + lay.r / 2);
    match d.skill {
        SkillState::Installing | SkillState::Removing => kit::placard(
            c,
            mid,
            &lay.m,
            Some((Icon::Sync, th.text_dim)),
            "Adding the skill…",
            "",
            lay.m.font,
        ),
        SkillState::Installed { .. } => kit::placard(
            c,
            mid,
            &lay.m,
            Some((Icon::CheckCircle, th.ok)),
            "Skill added",
            "Your bots know what this station can do.",
            lay.m.font,
        ),
        SkillState::Failed(_) => dialog(
            c,
            p,
            "Could not add the skill",
            "The server is not responding.",
            content::skill_offer_options(&d.skill),
            focus,
        ),
        SkillState::NotInstalled => dialog(
            c,
            p,
            "Add a skill for this station?",
            "It tells your bots what this device can do.",
            content::skill_offer_options(&d.skill),
            focus,
        ),
    }
}

// ---------------------------------------------------------------------------------- home

fn home(c: &mut Canvas<'_>, p: &Round, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    let st = &d.status;
    let app = d.home.app.as_ref();
    let btns: Vec<(Icon, Tone)> = HOME.iter().map(|(ic, _)| (*ic, Tone::Plain)).collect();
    arc_buttons(c, p, &btns, shown(p, focus));
    if let Some(a) = app {
        top(c, p, &a.name);
        return;
    }
    // the status around the clock: no title
    top(c, p, "");
    let Some((h, mi)) = st.time else { return };
    let s = format!("{h}:{mi:02}");
    let face: &'static Font = &CLOCK;
    let fh = face.line_height();
    let date = st.date.map(|(wd, day, month)| {
        format!(
            "{}, {day} {}",
            nth(EN.weekdays, wd as usize),
            nth(EN.months, month.saturating_sub(1) as usize)
        )
    });
    let unread = d.unread();
    let dh = lay.m.small.line_height();
    let total = fh + if date.is_some() { dh } else { 0 } + if unread > 0 { 22 } else { 0 };
    let area = home_app_rect(lay);
    let y = area.y + (area.h - total) / 2;
    kit::line(
        c,
        lay.band(y, y + fh),
        &s,
        face,
        th.text,
        th.bg,
        Align::Center,
    );
    let mut y = y + fh;
    if let Some(date) = date {
        kit::line(
            c,
            lay.band(y, y + dh),
            &date,
            lay.m.small,
            th.text_dim,
            th.bg,
            Align::Center,
        );
        y += dh + 4;
    }
    if unread > 0 {
        let pill = format!("{unread} new");
        let w = text::measure(&SMALL, &pill) + 16;
        let r = Rect::new(lay.cx - w / 2, y, w, 18);
        c.round_rect(r, 9, th.accent, th.bg);
        kit::line(c, r, &pill, &SMALL, th.on_accent, th.accent, Align::Center);
    }
}

// ---------------------------------------------------------------------------------- lists

fn bots(c: &mut Canvas<'_>, p: &Round, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    top(c, p, "Chats");
    let mid = lay.band(lay.content_top(), lay.cy + lay.r / 2);
    match &d.bots {
        Some(Listing::Items(bots)) if !bots.is_empty() => {
            let entries = content::entries(d);
            carousel(c, p, entries.len(), focus, |c, i, r, fg, bg| {
                let e = &entries[i];
                let Some(bot) = d.bot(e.bot) else { return };
                if e.session.is_some() {
                    icons::icon(
                        c,
                        r.x + 8,
                        r.y + (r.h - 16) / 2,
                        16,
                        Icon::Chat,
                        th.text_faint,
                        bg,
                    );
                    kit::line(
                        c,
                        Rect::new(r.x + 30, r.y, r.w - 30, r.h),
                        &e.name,
                        m.small,
                        fg,
                        bg,
                        Align::Left,
                    );
                    return;
                }
                let av = 24.min(r.h - 4);
                let avatar = d.avatar(bot);
                let face = avatar::face(Some(&avatar), &bot.name, bot.color, th);
                if bot.running {
                    icons::icon(
                        c,
                        r.x + (av - 16) / 2,
                        r.y + (r.h - 16) / 2,
                        16,
                        Icon::More,
                        th.accent,
                        bg,
                    );
                } else {
                    avatar::draw(c, r.x, r.y + (r.h - av) / 2, av, &face, bg);
                }
                let mut right = r.right();
                if bot.unread > 0 {
                    right -= 8;
                    c.disc(right, r.y + r.h / 2 - 4, 8, th.dot, bg);
                    right -= 6;
                }
                let x = r.x + av + 8;
                kit::line(
                    c,
                    Rect::new(x, r.y, right - x, r.h),
                    &bot.name,
                    m.font,
                    fg,
                    bg,
                    Align::Left,
                );
            });
        }
        Some(Listing::Items(_)) => kit::placard(
            c,
            mid,
            m,
            Some((Icon::Bot, th.text_dim)),
            "No bots yet",
            "",
            m.font,
        ),
        Some(Listing::Failed(f)) => kit::placard(
            c,
            mid,
            m,
            Some((Icon::Error, th.danger)),
            content::load_fail(*f),
            "Tap to try again",
            m.font,
        ),
        Some(Listing::Loading) | None => kit::placard(
            c,
            mid,
            m,
            Some((Icon::Sync, th.text_dim)),
            "Loading…",
            "",
            m.font,
        ),
    }
}

// ----------------------------------------------------------------------------- chat, voice

/// A disc with its sound around it (dictation, push-to-talk, the call): (the disc's centre
/// and radius, the bars' length, the box of both).
fn disc_parts(lay: &Lay) -> ((i32, i32, i32), i32, Rect) {
    // (at least the 64 px avatar)
    let r0 = (lay.r * 26 / 100).max(32);
    let len = lay.r * 15 / 100;
    let cy = lay.cy - lay.k(20);
    // (the bars start a gap off the disc and have round ends)
    let out = r0 + lay.k(6) + len + lay.k(4).max(3) + 2;
    (
        (lay.cx, cy, r0),
        len,
        Rect::new(lay.cx - out, cy - out, 2 * out, 2 * out),
    )
}

/// The line under the disc (the dictation's clock, the call's state).
fn disc_line(lay: &Lay) -> Rect {
    let (_, _, b) = disc_parts(lay);
    let y = b.bottom() - lay.k(2);
    lay.band(y, y + lay.m.font.line_height())
}

/// The disc with an icon (or an avatar) in it and the recent levels around it.
fn sound_disc(
    c: &mut Canvas<'_>,
    p: &Round,
    inner: impl FnOnce(&mut Canvas<'_>, i32, i32, i32),
    levels: Option<(&uifocus::Levels, Color)>,
) {
    let th = c.th;
    let lay = &p.lay;
    let ((cx, cy, r0), len, _) = disc_parts(lay);
    if let Some((lv, col)) = levels {
        let n = (2 * 314 * r0 / 100 / lay.k(9)).clamp(16, uifocus::Levels::N as i32) as usize;
        geom::radial_meter(
            c,
            cx,
            cy,
            r0 + lay.k(6),
            len,
            lv.tail(n),
            lay.k(4).max(3),
            col,
            th.bg,
        );
    }
    inner(c, cx, cy, r0);
}

fn chat(c: &mut Canvas<'_>, p: &Round, at: ChatAt) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let chat = &d.chat;
    let title = if chat.title.is_empty() {
        "Chat"
    } else {
        chat.title.as_str()
    };
    let opts = content::chat_options(&d.dict);
    let btns: Vec<(Icon, Tone)> = opts.iter().map(|(ic, _)| (*ic, Tone::Plain)).collect();
    match &d.dict {
        Dict::Idle => {}
        Dict::Recording(t0) => {
            top(c, p, title);
            let secs = p.core.now().wrapping_sub(*t0) / 1000;
            sound_disc(
                c,
                p,
                |c, cx, cy, r0| {
                    c.disc(cx - r0, cy - r0, 2 * r0, th.danger_fill, th.bg);
                    let s = if r0 >= 48 { 48 } else { 24 };
                    icons::icon(
                        c,
                        cx - s / 2,
                        cy - s / 2,
                        s,
                        Icon::Mic,
                        th.on_danger,
                        th.danger_fill,
                    );
                },
                Some((&d.mic, th.danger)),
            );
            let tm = kit::mins_secs(secs);
            kit::line(
                c,
                disc_line(lay),
                &tm,
                m.font,
                th.text,
                th.bg,
                Align::Center,
            );
            arc_buttons(c, p, &btns, shown(p, at.focus));
            return;
        }
        Dict::Recognising | Dict::Failed(_) => {
            top(c, p, title);
            let (ic, s, col) = match &d.dict {
                Dict::Failed(f) => (Icon::MicOff, content::dict_fail(*f), th.warn),
                _ => (Icon::Hearing, "Recognising…", th.text_dim),
            };
            let mid = lay.band(lay.content_top(), lay.cy + lay.r / 2);
            kit::placard(c, mid, m, Some((ic, col)), s, "", m.font);
            arc_buttons(c, p, &btns, shown(p, at.focus));
            return;
        }
        Dict::Result(s) => {
            top(c, p, title);
            let (pos, dd) = lay.arc_buttons(btns.len());
            let r = lay.band(lay.content_top() + lay.k(6), pos[0].1 - dd / 2 - lay.k(6));
            let lines = (r.h / lay.body().line_height()).max(1) as u16;
            let h = kit::para_h(s, lay.body(), r.w, lines);
            let rr = Rect::new(r.x, r.y + (r.h - h) / 2, r.w, h);
            kit::para(c, rr, s, lay.body(), lines, Align::Center, th.text, th.bg);
            arc_buttons(c, p, &btns, shown(p, at.focus));
            return;
        }
    }
    top(c, p, title);
    if chat.rows.is_empty() && chat.preview.is_none() {
        let (ic, t, b) = match chat.failed {
            Some(f) => (
                (Icon::Error, th.danger),
                content::load_fail(f),
                "Tap to try again",
            ),
            None if chat.loading => ((Icon::Sync, th.text_dim), "Loading…", ""),
            None => ((Icon::Chat, th.text_dim), "No messages yet", ""),
        };
        let mid = lay.band(lay.content_top(), lay.cy + lay.r / 2);
        kit::placard(c, mid, m, Some(ic), t, b, m.font);
        return;
    }
    transcript_view(c, p, lay.chat_view(), at);
    let focus = at
        .view
        .is_none()
        .then_some(at.focus)
        .filter(|_| p.core.keys != Keys::None);
    arc_buttons(c, p, &btns, focus);
}

fn transcript_view(c: &mut Canvas<'_>, p: &Round, view: Rect, at: ChatAt) {
    let th = c.th;
    let lay = &p.lay;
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
    let act_h = if act.is_some() {
        SMALL.line_height() + 2
    } else {
        0
    };
    let topy = match at.view {
        None => (t.total + act_h - s.view_h).max(0),
        Some(_) => t.top(at.view),
    };
    let old = c.push_clip(view);
    for b in &t.blocks {
        let y = view.y + b.y - topy;
        if y + b.h <= view.y {
            continue;
        }
        if y >= view.bottom() {
            break;
        }
        let text: &str = if b.id == PREVIEW {
            d.chat.preview.as_deref().unwrap_or("")
        } else {
            d.chat
                .rows
                .iter()
                .find(|r| r.id == b.id)
                .map_or("", |r| r.text.as_str())
        };
        ui_block(c, s, b, view.x, y, text);
    }
    if let Some(a) = act {
        let r = Rect::new(view.x, view.bottom() - act_h, view.w, act_h);
        c.fill(r, th.bg);
        kit::line(c, r, a, &SMALL, th.accent, th.bg, Align::Center);
    }
    c.set_clip(old);
    if at.view.is_some() && t.total > s.view_h {
        // where the page is: an arc on the right of the rim
        let (from, sweep) = (45, 90);
        geom::arc(
            c,
            lay.cx,
            lay.cy,
            lay.r - 3,
            3,
            from,
            sweep,
            th.surface_hi,
            th.bg,
        );
        let thumb = (sweep * s.view_h / t.total).max(8);
        let at = from + (sweep - thumb) * topy / (t.total - s.view_h).max(1);
        geom::arc(
            c,
            lay.cx,
            lay.cy,
            lay.r - 3,
            3,
            at,
            thumb,
            th.text_dim,
            th.bg,
        );
    }
}

/// One transcript row (the compact profile's bubbles, in the round column).
fn ui_block(
    c: &mut Canvas<'_>,
    s: &uifocus::Style,
    b: &uifocus::transcript::Block,
    x0: i32,
    y: i32,
    text: &str,
) {
    use uimodel::RowKind;
    let th = c.th;
    match b.kind {
        RowKind::Notice => {
            let p = uifocus::transcript::para(s, b.kind, text);
            text::draw_para(c, x0, y, s.col, &p, &Colors::on(th, th.text_faint, th.bg));
        }
        RowKind::File | RowKind::UserFile | RowKind::Call => {
            let x = if b.kind == RowKind::UserFile {
                x0 + s.col - b.w
            } else {
                x0
            };
            let r = Rect::new(x, y, b.w, b.h);
            c.round_rect(r, 10.min(b.h / 2), th.surface, th.bg);
            let ic = if b.kind == RowKind::Call {
                Icon::Call
            } else {
                Icon::File
            };
            icons::icon(
                c,
                x + 8,
                y + (b.h - 16) / 2,
                16,
                ic,
                th.text_dim,
                th.surface,
            );
            let (name, sub) = text.split_once('\n').unwrap_or((text, ""));
            let sw = if sub.is_empty() {
                0
            } else {
                text::measure(&SMALL, sub) + 8
            };
            let tw = b.w - 34 - sw;
            let name = if b.kind == RowKind::Call {
                content::call_row(name, s.fonts.regular, tw)
            } else {
                name.into()
            };
            kit::line(
                c,
                Rect::new(x + 30, y, tw, b.h),
                &name,
                s.fonts.regular,
                th.text,
                th.surface,
                Align::Left,
            );
            if sw > 0 {
                kit::line(
                    c,
                    Rect::new(r.right() - sw - 6, y, sw, b.h),
                    sub,
                    &SMALL,
                    th.text_dim,
                    th.surface,
                    Align::Right,
                );
            }
        }
        _ => {
            let user = b.kind == RowKind::User;
            let x = if user { x0 + s.col - b.w } else { x0 };
            let bg = if user { th.accent_dim } else { th.surface };
            let fg = if b.kind == RowKind::Tool {
                th.text_dim
            } else {
                th.text
            };
            let r = Rect::new(x, y, b.w, b.h);
            c.round_rect(
                r,
                (s.pad_y + s.fonts.regular.line_height() / 2).min(16),
                bg,
                th.bg,
            );
            let p = uifocus::transcript::para(s, b.kind, text);
            let old = c.push_clip(r);
            text::draw_para_marked(
                c,
                x + s.pad_x,
                y + s.pad_y,
                b.w - 2 * s.pad_x,
                &p,
                &Colors::on(th, fg, bg),
                &b.marks,
            );
            c.set_clip(old);
        }
    }
}

fn call(c: &mut Canvas<'_>, p: &Round, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let Some(cl) = &d.call else { return };
    let (state, sub) = content::call_state(d);
    let clock = kit::mins_secs(cl.secs);
    top(c, p, &cl.name);
    if let CallPhase::Ended(_) = cl.model.phase {
        let t = if cl.secs > 0 {
            format!("Call ended · {clock}")
        } else {
            String::from(state)
        };
        let mid = lay.band(lay.content_top(), lay.cy + lay.r / 2);
        kit::placard(c, mid, m, Some((Icon::Call, th.text_dim)), &t, sub, m.font);
        return;
    }
    let speaking = cl.model.phase == CallPhase::Speaking;
    let (lv, col) = if speaking {
        (&d.spk, th.accent)
    } else {
        (&d.mic, th.text_dim)
    };
    let av = cl
        .bot
        .map(|b| d.avatar_of(b, &cl.name))
        .unwrap_or_else(|| uikit::Avatar::generated(&cl.name, "", ""));
    let live = cl.since.is_some();
    sound_disc(
        c,
        p,
        |c, cx, cy, r0| {
            let face = avatar::face(Some(&av), &cl.name, 0, th);
            avatar::draw(c, cx - r0, cy - r0, 2 * r0, &face, th.bg);
        },
        live.then_some((lv, col)),
    );
    let state = if live {
        format!("{state} · {clock}")
    } else {
        String::from(state)
    };
    let scol = if speaking || cl.model.phase == CallPhase::Thinking {
        th.accent
    } else if cl.model.muted {
        th.warn
    } else {
        th.text_dim
    };
    let sh = m.small.line_height();
    let y = disc_line(lay).y;
    kit::line(
        c,
        lay.band(y, y + sh),
        &state,
        m.small,
        scol,
        th.bg,
        Align::Center,
    );
    if let (Some(cap), true) = (&cl.caption, lay.big) {
        let y = y + sh;
        let (pos, dd) = lay.arc_buttons(2);
        let r = lay.band(y, pos[0].1 - dd / 2 - 4);
        let lines = text::wrap(&Para::plain(&cap.text, &SMALL), r.w);
        let n = (r.h / SMALL.line_height()).max(0) as usize;
        for (i, l) in lines[lines.len().saturating_sub(n)..].iter().enumerate() {
            let ly = r.y + i as i32 * SMALL.line_height();
            kit::line(
                c,
                lay.band(ly, ly + SMALL.line_height()),
                l,
                &SMALL,
                th.text_dim,
                th.bg,
                Align::Center,
            );
        }
    }
    let opts = content::call_options(d);
    let btns: Vec<(Icon, Tone)> = opts
        .iter()
        .map(|(ic, l)| {
            (
                *ic,
                if *l == "Hang up" {
                    Tone::Danger
                } else {
                    Tone::Plain
                },
            )
        })
        .collect();
    arc_buttons(c, p, &btns, shown(p, focus));
}

fn talk(c: &mut Canvas<'_>, p: &Round) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let Some(t) = &d.talk else { return };
    top(c, p, "Grok");
    let mid = lay.band(lay.content_top(), lay.cy + lay.r * 70 / 100);
    match t {
        TalkModel::Recording => {
            sound_disc(
                c,
                p,
                |c, cx, cy, r0| {
                    c.disc(cx - r0, cy - r0, 2 * r0, th.danger_fill, th.bg);
                    let s = if r0 >= 48 { 48 } else { 24 };
                    icons::icon(
                        c,
                        cx - s / 2,
                        cy - s / 2,
                        s,
                        Icon::Mic,
                        th.on_danger,
                        th.danger_fill,
                    );
                },
                Some((&d.mic, th.danger)),
            );
            let y = disc_line(lay).y;
            kit::line(
                c,
                lay.band(y, y + m.small.line_height()),
                "Let go to send",
                m.small,
                th.text_dim,
                th.bg,
                Align::Center,
            );
        }
        TalkModel::Recognising => kit::placard(
            c,
            mid,
            m,
            Some((Icon::Hearing, th.text_dim)),
            "Recognising…",
            "",
            m.font,
        ),
        TalkModel::Thinking { heard } => kit::placard(
            c,
            mid,
            m,
            Some((Icon::Hourglass, th.accent)),
            "Grok is thinking…",
            heard,
            m.font,
        ),
        TalkModel::Answering { heard, reply } | TalkModel::Answered { heard, reply } => {
            let sh = m.small.line_height();
            let y = mid.y + 2;
            kit::line(
                c,
                lay.band(y, y + sh),
                heard,
                m.small,
                th.text_dim,
                th.bg,
                Align::Center,
            );
            let r = lay.band(y + sh + 6, mid.bottom());
            let lines = (r.h / lay.body().line_height()).max(1) as u16;
            let para = Para::plain(reply, lay.body())
                .lines(lines)
                .align(Align::Center);
            let old = c.push_clip(r);
            text::draw_para(c, r.x, r.y, r.w, &para, &Colors::on(th, th.text, th.bg));
            c.set_clip(old);
        }
        TalkModel::Failed(why) => {
            let (ic, s) = match why {
                TalkFail::NoSpeech => (Icon::MicOff, "Didn't catch that"),
                TalkFail::Offline => (Icon::CloudOff, "No connection"),
            };
            kit::placard(c, mid, m, Some((ic, th.warn)), s, "", m.font);
        }
    }
}

// ------------------------------------------------------------------------------- settings

fn settings(c: &mut Canvas<'_>, p: &Round, focus: usize) {
    top(c, p, "Settings");
    let rows = content::settings_rows(&p.core.data, p.core.keys);
    carousel(c, p, rows.len(), focus, |c, i, r, fg, bg| {
        let (_, ic, label, value, kind) = &rows[i];
        let value = if *kind == Kind::Page && value.len() > 12 {
            ""
        } else {
            value.as_str()
        };
        row(c, p, r, Some(*ic), label, value, fg, bg);
    });
}

fn level(c: &mut Canvas<'_>, p: &Round, title: &str, v: u8) {
    let th = c.th;
    let lay = &p.lay;
    top(c, p, title);
    let v = v.min(100) as i32;
    // the value round the rim: from the lower left, clockwise to the lower right
    let (from, sweep) = (225, 270);
    let w = lay.k(8);
    let rr = lay.r * 64 / 100;
    let acy = lay.cy + lay.k(4);
    geom::arc(c, lay.cx, acy, rr, w, from, sweep, th.surface_hi, th.bg);
    geom::arc(
        c,
        lay.cx,
        acy,
        rr,
        w,
        from,
        sweep * v / 100,
        th.accent,
        th.bg,
    );
    let s = format!("{v}");
    let nw = text::measure(&CODE, &s);
    let pw = text::measure(&TITLE, " %");
    let x = lay.cx - (nw + pw) / 2;
    let y = lay.cy - CODE.line_height() / 2 - lay.k(10);
    kit::line(
        c,
        Rect::new(x, y, nw + 1, CODE.line_height()),
        &s,
        &CODE,
        th.text,
        th.bg,
        Align::Left,
    );
    kit::line(
        c,
        Rect::new(
            x + nw,
            y + CODE.line_height() - TITLE.line_height() - 2,
            pw + 1,
            TITLE.line_height(),
        ),
        " %",
        &TITLE,
        th.text_dim,
        th.bg,
        Align::Left,
    );
    if p.core.touch {
        arc_buttons(
            c,
            p,
            &[
                (Icon::Minus, Tone::Plain),
                (Icon::Check, Tone::Plain),
                (Icon::Plus, Tone::Plain),
            ],
            None,
        );
    }
}

fn time_zone(c: &mut Canvas<'_>, p: &Round, focus: usize) {
    let th = c.th;
    top(c, p, "Time zone");
    let cur = p.core.data.utc_offset;
    carousel(c, p, UTC_OFFSETS.len(), focus, |c, i, r, fg, bg| {
        let off = UTC_OFFSETS[i];
        kit::line(
            c,
            Rect::new(r.x, r.y, r.w - 24, r.h),
            utc_offset(off).as_str(),
            p.lay.m.font,
            fg,
            bg,
            Align::Left,
        );
        if off == cur {
            icons::icon(
                c,
                r.right() - 16,
                r.y + (r.h - 16) / 2,
                16,
                Icon::Check,
                th.accent,
                bg,
            );
        }
    });
}

fn about(c: &mut Canvas<'_>, p: &Round, focus: usize) {
    let th = c.th;
    top(c, p, "About");
    let rows = content::about_rows(&p.core.data);
    carousel(c, p, rows.len(), focus, |c, i, r, fg, bg| {
        let (t, detail, act) = &rows[i];
        let fg = if act.is_some() && fg == th.text {
            th.accent
        } else {
            fg
        };
        row(c, p, r, None, t, detail, fg, bg);
    });
}

fn skill_page(c: &mut Canvas<'_>, p: &Round, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    top(c, p, "Bot skill");
    let mut opts: Vec<&str> = content::skill_options(&d.skill).to_vec();
    if p.core.keys == Keys::One {
        opts.push("Back");
    }
    let (t, b) = match d.skill {
        SkillState::Installing | SkillState::Removing => {
            let mid = lay.band(lay.content_top(), lay.cy + lay.r / 2);
            return kit::placard(
                c,
                mid,
                &lay.m,
                Some((Icon::Sync, th.text_dim)),
                "Working on it…",
                "",
                lay.m.font,
            );
        }
        SkillState::Installed {
            update_available: true,
        } => ("Skill added", "A new version is available."),
        SkillState::Installed { .. } => ("Skill added", "Your bots know what this station can do."),
        SkillState::NotInstalled => (
            "No skill yet",
            "It tells your bots what this station can do.",
        ),
        SkillState::Failed(_) => (
            "Could not change the skill",
            "The server is not responding.",
        ),
    };
    dialog(c, p, t, b, &opts, focus);
}

// -------------------------------------------------------------------------------- overlays

fn backend_dialog(c: &mut Canvas<'_>, p: &Round) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let Some((title, text_s, opts)) = content::backend_dialog(d) else {
        return;
    };
    let f = p.core.dialog_focus.min(opts.len() - 1);
    if d.permission.is_some() {
        top(c, p, &title);
        let rects = pills(lay, opts.len());
        let btns: Vec<Btn<'_>> = opts.iter().map(|o| (None, *o, Tone::Plain)).collect();
        kit::buttons(c, &rects, m, &btns, shown(p, f));
        let y0 = lay.content_top() + lay.k(4);
        let y1 = rects[0].y - lay.k(6);
        let bx = lay.band(y0, y1);
        if bx.h > 14 {
            c.round_rect(bx, 8, th.code_bg, th.bg);
            let lines = ((bx.h - 6) / MONO.line_height()).max(1) as u16;
            kit::para(
                c,
                bx.inset_xy(6, 3),
                &text_s,
                &MONO,
                lines,
                Align::Center,
                th.ok,
                th.code_bg,
            );
        }
        return;
    }
    top(c, p, "Update");
    let (t, b) = if title.is_empty() {
        (text_s.as_str(), "")
    } else {
        (title.as_str(), text_s.as_str())
    };
    dialog(c, p, t, b, opts, f);
}

fn wake_card(c: &mut Canvas<'_>, p: &Round) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let Some(w) = &d.wake_call else { return };
    c.fill(lay.full(), th.bg);
    let (title, sub) = match w.kind {
        WakeAction::Call => (
            format!("Calling {}…", w.name),
            String::from(if p.core.touch {
                "Tap to cancel"
            } else {
                "Press a key to cancel"
            }),
        ),
        WakeAction::Message => (
            String::from("Listening…"),
            format!("Message for {}", w.name),
        ),
    };
    let av = d.avatar_of(w.bot, &w.name);
    let face = avatar::face(Some(&av), &w.name, 0, th);
    let s = 64;
    let lh = m.font.line_height();
    let y = lay.cy - (s + lh + 24) / 2;
    geom::arc(
        c,
        lay.cx,
        y + s / 2,
        s / 2 + lay.k(10),
        lay.k(3),
        0,
        360,
        th.accent,
        th.bg,
    );
    avatar::draw(c, lay.cx - s / 2, y, s, &face, th.bg);
    let y = y + s + lay.k(14);
    kit::line(
        c,
        lay.band(y, y + lh),
        &title,
        m.font,
        th.text,
        th.bg,
        Align::Center,
    );
    kit::line(
        c,
        lay.band(y + lh, y + lh + 18),
        &sub,
        &SMALL,
        th.text_dim,
        th.bg,
        Align::Center,
    );
}
