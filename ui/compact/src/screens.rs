//! Every screen, a pure function of [`Compact`]: the state machine's data and screen, laid
//! out by [`Lay`].

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use uifocus::content::{self, Kind, HOME, UTC_OFFSETS};
use uifocus::kit::{self, Btn, Tone};
use uifocus::transcript::{self, PREVIEW};
use uifocus::{ChatAt, Dict, Screen};
use uikit::avatar;
use uikit::canvas::Canvas;
use uikit::font::{Font, BOLD, CLOCK, CODE, MEDIUM, MONO, SMALL, TITLE};
use uikit::icons::{self, Icon};
use uikit::strings::{nth, EN};
use uikit::text::{self, Align, Colors, Para};
use uikit::util::utc_offset;
use uikit::{Color, Rect};
use uimodel::{
    BotActivity, CallPhase, Keys, Listing, RowKind, SignInModel, SkillState, SonicPhase, TalkFail,
    TalkModel, WakeAction, WifiModel,
};

use crate::layout::{Class, Lay};
use crate::Compact;

// ---------------------------------------------------------------------------------- frame

/// Draw the screen (into the canvas's clip).
pub(crate) fn draw(c: &mut Canvas<'_>, p: &Compact) {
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
            Screen::Skill { focus } => {
                bar(c, p, "Bot skill");
                skill_offer(c, p, *focus)
            }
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
            Screen::Account { focus } => account(c, p, *focus),
            Screen::Ask { ask, focus } => {
                let (title, q, t) = content::ask_text(ask, d);
                bar(c, p, title);
                dialog(c, p, lay.body(), q, t, content::ask_options(ask), *focus);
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
    toast(c, lay, d);
}

/// The toast: `kit::toast`'s pill; two lines in a rounded box where one does not fit.
fn toast(c: &mut Canvas<'_>, lay: &Lay, d: &uifocus::Data) {
    let m = &lay.m;
    let r = lay.full();
    let Some((kind, s)) = &d.toast else { return };
    if text::measure(m.font, s) + 24 <= r.w - 2 * m.m {
        return kit::toast(c, r, m, d);
    }
    let th = c.th;
    let col = match kind {
        uimodel::ToastKind::Info => th.surface_press,
        uimodel::ToastKind::Ok => th.ok,
        uimodel::ToastKind::Error => th.danger_fill,
    };
    let w = r.w - 2 * m.m;
    let th_h = kit::para_h(s, m.font, w - 20, 2);
    let h = th_h + 8;
    let t = Rect::new(m.m, r.bottom() - h - m.m, w, h);
    c.round_rect(t, m.btn_h / 2, col, th.bg);
    kit::para(
        c,
        Rect::new(t.x + 10, t.y + 4, t.w - 20, th_h),
        s,
        m.font,
        2,
        Align::Center,
        th.text,
        col,
    );
}

fn bar(c: &mut Canvas<'_>, p: &Compact, title: &str) {
    let lay = &p.lay;
    kit::status_bar(c, lay.bar(), &p.core.data, title, lay.bar_font);
}

/// What the app draws itself.
pub(crate) fn app_area(p: &Compact) -> Option<Rect> {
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

/// The partial picture of the audio levels on this screen.
pub(crate) fn meter_rect(p: &Compact) -> Option<Rect> {
    if p.core.dialog() || p.core.data.wake_call.is_some() || p.core.data.toast.is_some() {
        return None;
    }
    match &p.core.screen {
        Screen::Wifi { sonic: true, .. } => Some(sonic_parts(&p.lay).1),
        Screen::Chat(_) if matches!(p.core.data.dict, Dict::Recording(_)) => {
            Some(sheet_parts(&p.lay, 3).1)
        }
        Screen::Call { .. } => Some(call_parts(&p.lay).meter),
        Screen::Talk if p.core.data.talk == Some(TalkModel::Recording) => Some(talk_meter(&p.lay)),
        _ => None,
    }
}

/// A question with its options as buttons under it.
#[allow(clippy::too_many_arguments)]
fn dialog(
    c: &mut Canvas<'_>,
    p: &Compact,
    area: Rect,
    title: &str,
    body: &str,
    opts: &[&str],
    focus: usize,
) {
    let lay = &p.lay;
    let m = &lay.m;
    let btns: Vec<Btn<'_>> = opts.iter().map(|o| (None, *o, Tone::Plain)).collect();
    let inner = Rect::new(area.x + m.m, area.y, area.w - 2 * m.m, area.h - m.m);
    let tf: &'static Font = if lay.class == Class::Normal {
        &BOLD
    } else {
        &uikit::font::LABEL
    };
    let mut rects = kit::button_rects(inner, m, &btns);
    let stacked = rects.len() > 1 && rects[0].y != rects[1].y;
    let text_r = |top: i32| Rect::new(inner.x, inner.y, inner.w, top - inner.y - 2);
    let top = rects.iter().map(|r| r.y).min().unwrap_or(inner.bottom());
    if stacked && (lay.class == Class::Strip || !placard_fits(text_r(top), m, title, body, tf)) {
        // too many to stack on a strip, or above what they say: the focused one only
        let r = Rect::new(inner.x, inner.bottom() - m.btn_h, inner.w, m.btn_h);
        let f = focus.min(opts.len() - 1);
        let label = format!("{} ({}/{})", opts[f], f + 1, opts.len());
        kit::button(c, r, m, &(None, &label, Tone::Plain), true);
        rects = alloc::vec![r];
    } else {
        kit::buttons(c, &rects, m, &btns, Some(focus));
    }
    let top = rects.iter().map(|r| r.y).min().unwrap_or(inner.bottom());
    let r = text_r(top);
    // a long question in small type, to the margins, where that shows it all
    let wide = Rect::new(r.x - m.m, r.y, r.w + 2 * m.m, r.h);
    let (r, tf) =
        if !placard_fits(r, m, title, body, tf) && placard_fits(wide, m, title, body, &SMALL) {
            (wide, &SMALL)
        } else {
            (r, tf)
        };
    kit::placard(c, r, m, None, title, body, tf);
}

/// `kit::placard` (without an icon) shows all of `title` and `body` in `r`.
fn placard_fits(r: Rect, m: &kit::Metrics, title: &str, body: &str, tf: &'static Font) -> bool {
    let tw = r.w - 2 * m.m;
    let th_h = kit::para_h(title, tf, tw, 2);
    let lines = ((r.h - th_h) / m.small.line_height()).clamp(0, 4) as u16;
    (title.is_empty() || th_h == kit::para_h(title, tf, tw, 0))
        && (body.is_empty()
            || lines > 0
                && kit::para_h(body, m.small, tw, lines) == kit::para_h(body, m.small, tw, 0))
}

// --------------------------------------------------------------------------------- setup

fn boot(c: &mut Canvas<'_>, p: &Compact) {
    let th = c.th;
    let lay = &p.lay;
    let s = if p.core.data.boot.is_empty() {
        "Starting…"
    } else {
        p.core.data.boot.as_str()
    };
    let name_f: &'static Font = if lay.class == Class::Normal {
        &TITLE
    } else {
        &BOLD
    };
    let lh = name_f.line_height();
    if lay.h >= 160 {
        let y = (lay.h - icons::LOGO_PX - lh - 24) / 2;
        icons::logo(c, (lay.w - icons::LOGO_PX) / 2, y);
        let y = y + icons::LOGO_PX + 6;
        kit::line(
            c,
            Rect::new(0, y, lay.w, lh),
            "MicroStation",
            name_f,
            th.text,
            th.bg,
            Align::Center,
        );
        kit::line(
            c,
            Rect::new(0, y + lh, lay.w, 18),
            s,
            &SMALL,
            th.text_dim,
            th.bg,
            Align::Center,
        );
    } else {
        let y = (lay.h - lh - 18) / 2;
        kit::line(
            c,
            Rect::new(0, y, lay.w, lh),
            "MicroStation",
            name_f,
            th.text,
            th.bg,
            Align::Center,
        );
        kit::line(
            c,
            Rect::new(0, y + lh, lay.w, 18),
            s,
            &SMALL,
            th.text_dim,
            th.bg,
            Align::Center,
        );
    }
}

/// What each key does, in words: (key, what).
fn legend(keys: Keys) -> Vec<(&'static str, String)> {
    uifocus::input::legend(keys)
        .iter()
        .map(|(key, press, twice, held)| {
            let mut what = String::from(*press);
            if !twice.is_empty() {
                what.push_str(" · 2×: ");
                what.push_str(twice);
            }
            if !held.is_empty() {
                what.push_str(" · hold: ");
                what.push_str(held);
            }
            (*key, what)
        })
        .collect()
}

/// How the buttons card is set: the regular rows; where they do not fit, tight rows; where
/// those do not fit either, as many pages of tight rows as it takes (`ranges` of the legend).
pub(crate) struct KeysCard {
    tight: bool,
    pub(crate) pages: Vec<core::ops::Range<usize>>,
}

/// The gap between tight rows.
const TIGHT_GAP: i32 = 3;

pub(crate) fn keys_card(lay: &Lay, keys: Keys) -> KeysCard {
    let m = &lay.m;
    let i = lay.inner();
    let a = lay.actions();
    let rows = legend(keys);
    // regular: rows of `row_h`, at most three lines each
    let mut y = i.y + 2;
    let mut fits = true;
    for (key, what) in &rows {
        let kw = text::measure(m.font, key) + 8;
        let tw = i.w - kw;
        let h = kit::para_h(what, m.small, tw, 3);
        fits &= h == kit::para_h(what, m.small, tw, 0)
            && y + (m.row_h - m.small.line_height()) / 2 + h <= a.y;
        y += (h + 6).max(m.row_h);
    }
    if fits || rows.is_empty() {
        return KeysCard {
            tight: false,
            pages: alloc::vec![0..rows.len()],
        };
    }
    // tight: line by line, packed into pages
    let (top, bottom) = (i.y + 1, a.y - 1);
    let mut pages = Vec::new();
    let mut first = 0;
    let mut y = top;
    for (n, h) in tight_heights(lay, &rows).into_iter().enumerate() {
        if y + h > bottom && n > first {
            pages.push(first..n);
            first = n;
            y = top;
        }
        y += h + TIGHT_GAP;
    }
    pages.push(first..rows.len());
    KeysCard { tight: true, pages }
}

/// The key names' column of the tight rows.
fn tight_kw(lay: &Lay, rows: &[(&str, String)]) -> i32 {
    rows.iter()
        .map(|(k, _)| text::measure(lay.m.font, k) + 6)
        .max()
        .unwrap_or(0)
}

/// The heights of the tight rows.
fn tight_heights(lay: &Lay, rows: &[(&str, String)]) -> Vec<i32> {
    let m = &lay.m;
    let tw = lay.inner().w - tight_kw(lay, rows);
    let off = (m.font.line_height() - m.small.line_height()) / 2;
    rows.iter()
        .map(|(_, what)| (off + kit::para_h(what, m.small, tw, 0)).max(m.font.line_height()))
        .collect()
}

fn buttons_card(c: &mut Canvas<'_>, p: &Compact, page: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let card = keys_card(lay, p.core.keys);
    let rows = legend(p.core.keys);
    let i = lay.inner();
    let a = lay.actions();
    if card.pages.len() > 1 {
        let page = page.min(card.pages.len() - 1);
        bar(c, p, &format!("Buttons {}/{}", page + 1, card.pages.len()));
    } else {
        bar(c, p, "Buttons");
    }
    if card.tight {
        let kw = tight_kw(lay, &rows);
        let heights = tight_heights(lay, &rows);
        let off = (m.font.line_height() - m.small.line_height()) / 2;
        let mut y = i.y + 1;
        for n in card.pages[page.min(card.pages.len() - 1)].clone() {
            let (key, what) = &rows[n];
            kit::line(
                c,
                Rect::new(i.x, y, kw, m.font.line_height()),
                key,
                m.font,
                th.accent,
                th.bg,
                Align::Left,
            );
            kit::para(
                c,
                Rect::new(i.x + kw, y + off, i.w - kw, heights[n] - off),
                what,
                m.small,
                0,
                Align::Left,
                th.text,
                th.bg,
            );
            y += heights[n] + TIGHT_GAP;
        }
    } else {
        let mut y = i.y + 2;
        for (key, what) in &rows {
            let kw = text::measure(m.font, key) + 8;
            kit::line(
                c,
                Rect::new(i.x, y, kw, m.row_h),
                key,
                m.font,
                th.accent,
                th.bg,
                Align::Left,
            );
            let h = kit::para(
                c,
                Rect::new(
                    i.x + kw,
                    y + (m.row_h - m.small.line_height()) / 2,
                    i.w - kw,
                    a.y - y,
                ),
                what,
                m.small,
                3,
                Align::Left,
                th.text,
                th.bg,
            );
            y += (h + 6).max(m.row_h);
        }
    }
    let btn: Btn<'_> = (None, "Continue", Tone::Plain);
    kit::button(c, a, m, &btn, true);
}

fn wifi(c: &mut Canvas<'_>, p: &Compact, focus: usize, sonic: bool) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    if sonic {
        return sonic_page(c, p);
    }
    bar(c, p, "Wi‑Fi");
    let body = lay.body();
    match d.wifi.as_ref().unwrap_or(&WifiModel::Scanning) {
        WifiModel::Scanning => kit::placard(
            c,
            body,
            m,
            Some((Icon::Wifi, th.text_dim)),
            "Looking for networks…",
            "",
            m.font,
        ),
        WifiModel::Networks(nets) => {
            let list = Rect::new(body.x + 2, body.y + 1, body.w - 4, body.h - 2);
            kit::list(
                c,
                list,
                nets.len() + 1,
                m.row_h,
                Some(focus),
                |c, i, r, f| {
                    let bg = if f { th.surface_hi } else { th.bg };
                    let x = r.x + m.m + 2;
                    let Some(net) = nets.get(i) else {
                        icons::icon(
                            c,
                            x,
                            r.y + (r.h - 16) / 2,
                            16,
                            Icon::Refresh,
                            th.text_dim,
                            bg,
                        );
                        kit::line(
                            c,
                            Rect::new(x + 24, r.y, r.w - 30, r.h),
                            "Scan again",
                            m.font,
                            th.text,
                            bg,
                            Align::Left,
                        );
                        return;
                    };
                    icons::signal_bars(
                        c,
                        x,
                        r.y + (r.h - icons::BARS_H) / 2,
                        net.bars.min(4),
                        th.text,
                        th.surface_press,
                    );
                    let mut right = r.right() - m.m;
                    let ic = if net.connected {
                        Some((Icon::Check, th.accent))
                    } else if net.secured {
                        Some((Icon::Lock, th.text_faint))
                    } else {
                        None
                    };
                    if let Some((ic, col)) = ic {
                        right -= 16;
                        icons::icon(c, right, r.y + (r.h - 16) / 2, 16, ic, col, bg);
                        right -= 4;
                    }
                    let tx = x + icons::BARS_W + 6;
                    kit::line(
                        c,
                        Rect::new(tx, r.y, right - tx, r.h),
                        &net.ssid,
                        m.font,
                        th.text,
                        bg,
                        Align::Left,
                    );
                },
            );
        }
        WifiModel::Connecting { ssid } => {
            let a = lay.actions();
            kit::placard(
                c,
                Rect::new(body.x, body.y, body.w, a.y - body.y),
                m,
                Some((Icon::Wifi, th.accent)),
                "Connecting…",
                ssid,
                m.font,
            );
            kit::button(c, a, m, &(None, "Cancel", Tone::Plain), true);
        }
        WifiModel::Connected { ssid } => kit::placard(
            c,
            body,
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
                body,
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
                body,
                "Password rejected",
                &t,
                content::wifi_options(d.wifi.as_ref()),
                focus,
            );
        }
    }
}

/// The password page: (the QR's box, the meter, the phase line).
fn sonic_parts(lay: &Lay) -> (Rect, Rect, Rect) {
    let q = lay.sonic_qr();
    let lh = lay.m.font.line_height();
    if lay.wide {
        let x = q.right() + lay.m.m;
        let w = lay.w - x - lay.m.m;
        let cy = q.cy();
        (
            q,
            Rect::new(x, cy + 2, w, 14),
            Rect::new(x, cy - lh - 2, w, lh),
        )
    } else {
        let y = q.bottom() + 2;
        let line = Rect::new(lay.m.m, y, lay.w - 2 * lay.m.m, lh);
        let meter = Rect::new(
            lay.w / 4,
            line.bottom(),
            lay.w / 2,
            (lay.h - line.bottom() - 2).clamp(0, 14),
        );
        (q, meter, line)
    }
}

fn sonic_page(c: &mut Canvas<'_>, p: &Compact) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    let ssid = match &d.networks.get(p.core.screen.focus().unwrap_or(0)) {
        Some(n) => n.ssid.as_str(),
        None => "Wi‑Fi",
    };
    bar(c, p, ssid);
    let (q, meter, line) = sonic_parts(lay);
    if let Some(qr) = &d.sonic_qr {
        qr.draw(c, q);
    }
    let (col, s): (Color, String) = match d.sonic.unwrap_or(SonicPhase::Waiting) {
        SonicPhase::Waiting => (th.text, "Listening…".into()),
        SonicPhase::Hearing => (th.accent, "Hearing it…".into()),
        SonicPhase::Receiving(pct) => (th.accent, format!("Receiving {pct} %")),
        SonicPhase::Failed => (th.warn, "Not clear: closer".into()),
        SonicPhase::Done => (th.ok, "Received".into()),
    };
    let a = if lay.wide { Align::Left } else { Align::Center };
    kit::line(c, line, &s, lay.m.font, col, th.bg, a);
    kit::meter(c, meter, &d.mic, th.accent);
}

fn signin(c: &mut Canvas<'_>, p: &Compact, code_page: bool) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    match d.signin.as_ref() {
        Some(SignInModel::Code {
            code, expires_in_s, ..
        }) => {
            let (q, shared) = lay.signin_qr();
            let mins = (*expires_in_s > 0)
                .then(|| format!("Expires in {} min", expires_in_s.div_ceil(60)));
            if shared || !code_page {
                if let Some(qr) = &d.signin_qr {
                    qr.draw(c, q);
                }
                if !shared {
                    return;
                }
                // the code beside (or under) the code
                let r = if lay.wide {
                    let x = q.right() + m.m;
                    Rect::new(x, 0, lay.w - x - m.m, lay.h)
                } else {
                    Rect::new(m.m, q.bottom(), lay.w - 2 * m.m, lay.h - q.bottom())
                };
                code_block(c, p, r, code, mins.as_deref());
                return;
            }
            bar(c, p, "Sign in");
            code_block(c, p, lay.inner(), code, mins.as_deref());
        }
        Some(SignInModel::Failed(why)) => {
            bar(c, p, "Grok sign-in");
            let (t, b) = content::signin_fail(*why);
            dialog(c, p, lay.body(), t, b, &content::SIGNIN_OPTIONS, 0);
        }
        Some(SignInModel::Done { account }) => {
            bar(c, p, "Grok sign-in");
            kit::placard(
                c,
                lay.body(),
                m,
                Some((Icon::CheckCircle, th.ok)),
                "Signed in",
                account,
                m.font,
            );
        }
        Some(SignInModel::Preparing) | None => {
            bar(c, p, "Grok sign-in");
            kit::placard(
                c,
                lay.body(),
                m,
                Some((Icon::Sync, th.text_dim)),
                "Getting a code…",
                "",
                m.font,
            );
        }
    }
}

/// The sign-in code in large digits, what to do, when it expires: centred in `r`.
fn code_block(c: &mut Canvas<'_>, p: &Compact, r: Rect, code: &str, mins: Option<&str>) {
    let th = c.th;
    let lay = &p.lay;
    let faces: [&'static Font; 4] = [&CODE, &TITLE, &BOLD, &uikit::font::LABEL];
    let face = faces
        .into_iter()
        .find(|f| text::measure(f, code) <= r.w && (r.h >= 90 || !core::ptr::eq(*f, &CODE)))
        .unwrap_or(&SMALL);
    let hint = if lay.class != Class::Strip && (lay.wide || lay.class == Class::Normal || r.h >= 80)
    {
        "Scan, then check the code"
    } else {
        ""
    };
    let lines: Vec<(&str, &'static Font, Color)> = [
        (code, face, th.text),
        (hint, &SMALL, th.text_dim),
        (mins.unwrap_or(""), &SMALL, th.text_faint),
    ]
    .into_iter()
    .filter(|l| !l.0.is_empty())
    .collect();
    // (what does not fit under the code is left out)
    let mut lines = lines;
    while lines.len() > 1 && lines.iter().map(|l| l.1.line_height()).sum::<i32>() > r.h {
        lines.pop();
    }
    let h: i32 = lines.iter().map(|l| l.1.line_height()).sum();
    let mut y = r.y + (r.h - h).max(0) / 2;
    for (s, f, col) in lines {
        if core::ptr::eq(f, &SMALL) && text::measure(f, s) > r.w {
            let lh = kit::para_h(s, f, r.w, 2);
            kit::para(
                c,
                Rect::new(r.x, y, r.w, lh),
                s,
                f,
                2,
                Align::Center,
                col,
                th.bg,
            );
            y += lh;
            continue;
        }
        kit::line(
            c,
            Rect::new(r.x, y, r.w, f.line_height()),
            s,
            f,
            col,
            th.bg,
            Align::Center,
        );
        y += f.line_height();
    }
}

fn skill_offer(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    let body = lay.body();
    match d.skill {
        SkillState::Installing | SkillState::Removing => kit::placard(
            c,
            body,
            &lay.m,
            Some((Icon::Sync, th.text_dim)),
            "Adding the skill…",
            "",
            lay.m.font,
        ),
        SkillState::Installed { .. } => kit::placard(
            c,
            body,
            &lay.m,
            Some((Icon::CheckCircle, th.ok)),
            "Skill added",
            "Your bots know what this station can do.",
            lay.m.font,
        ),
        SkillState::Failed(_) => dialog(
            c,
            p,
            body,
            "Could not add the skill",
            "The server is not responding.",
            content::skill_offer_options(&d.skill),
            focus,
        ),
        SkillState::NotInstalled => dialog(
            c,
            p,
            body,
            "Add a skill for this station?",
            "It tells your bots what this device can do.",
            content::skill_offer_options(&d.skill),
            focus,
        ),
    }
}

// ---------------------------------------------------------------------------------- home

/// Home's three items: (their rectangles, labels shown).
fn home_parts(lay: &Lay) -> ([Rect; 3], bool) {
    let m = &lay.m;
    let b = lay.body();
    if lay.class == Class::Strip {
        let bw = 34;
        let gap = 3;
        let h = (b.h - 2 * gap - m.m) / 3;
        let x = lay.w - m.m - bw;
        let r = |i: i32| Rect::new(x, b.y + i * (h + gap), bw, h);
        return ([r(0), r(1), r(2)], false);
    }
    let a = lay.actions();
    let gap = m.m.max(4);
    // the gear is a round icon button; the two others share the rest
    let g = a.h;
    let w = (a.w - g - 2 * gap) / 2;
    let labels = w >= 64;
    if !labels {
        let w = (a.w - 2 * gap) / 3;
        let r = |i: i32| Rect::new(a.x + i * (w + gap), a.y, w, a.h);
        return ([r(0), r(1), r(2)], false);
    }
    (
        [
            Rect::new(a.x, a.y, w, a.h),
            Rect::new(a.x + w + gap, a.y, w, a.h),
            Rect::new(a.right() - g, a.y, g, a.h),
        ],
        true,
    )
}

/// Where a home app draws: the body above Home's items.
pub(crate) fn home_app_rect(lay: &Lay) -> Rect {
    let (r, _) = home_parts(lay);
    let b = lay.body();
    if lay.class == Class::Strip {
        Rect::new(0, b.y, r[0].x - lay.m.m, b.h)
    } else {
        Rect::new(0, b.y, lay.w, r[0].y - b.y - lay.m.m)
    }
}

fn home(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let st = &d.status;
    let (rects, labels) = home_parts(lay);
    let app = d.home.app.as_ref();
    bar(c, p, app.map_or("", |a| a.name.as_str()));
    for (i, r) in rects.iter().enumerate() {
        let (ic, label) = HOME[i];
        let label = if labels && i < 2 { label } else { "" };
        kit::button(c, *r, m, &(Some(ic), label, Tone::Plain), focus == i);
    }
    if app.is_some() {
        return;
    }
    // the clock above the items
    let area = home_app_rect(lay);
    let Some((h, mi)) = st.time else { return };
    let s = format!("{h}:{mi:02}");
    let face: &'static Font = if area.w >= 220 && area.h >= 130 {
        &CLOCK
    } else {
        &CODE
    };
    let date = st.date.map(|(wd, day, month)| {
        let wd = nth(EN.weekdays, wd as usize);
        let mo = nth(EN.months, month.saturating_sub(1) as usize);
        if area.w >= 200 {
            format!("{wd}, {day} {mo}")
        } else {
            format!("{} {day} {}", &wd[..3], &mo[..3])
        }
    });
    let unread = d.unread();
    let pill = (unread > 0).then(|| format!("{unread} new"));
    let fh = face.line_height();
    let dh = if date.is_some() {
        SMALL.line_height()
    } else {
        0
    };
    let ph = if pill.is_some() && area.h >= fh + dh + 24 {
        20
    } else {
        0
    };
    let total = fh + dh + ph;
    let mut y = area.y + (area.h - total).max(0) / 2;
    kit::line(
        c,
        Rect::new(area.x, y, area.w, fh),
        &s,
        face,
        th.text,
        th.bg,
        Align::Center,
    );
    y += fh;
    if let Some(date) = date {
        kit::line(
            c,
            Rect::new(area.x, y, area.w, dh),
            &date,
            &SMALL,
            th.text_dim,
            th.bg,
            Align::Center,
        );
        y += dh;
    }
    if let (Some(pill), true) = (pill, ph > 0) {
        let w = text::measure(&SMALL, &pill) + 16;
        let r = Rect::new(area.cx() - w / 2, y + 2, w, 18);
        c.round_rect(r, 9, th.accent, th.bg);
        kit::line(c, r, &pill, &SMALL, th.on_accent, th.accent, Align::Center);
    }
}

// ---------------------------------------------------------------------------------- lists

fn bots(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    bar(c, p, "Chats");
    let body = lay.body();
    match &d.bots {
        Some(Listing::Items(bots)) if !bots.is_empty() => {
            let entries = content::entries(d);
            let two = lay.class == Class::Normal;
            let row_h = if two { 44 } else { m.row_h };
            let list = Rect::new(body.x + 2, body.y + 1, body.w - 4, body.h - 2);
            kit::list(c, list, entries.len(), row_h, Some(focus), |c, i, r, f| {
                let bg = if f { th.surface_hi } else { th.bg };
                let e = &entries[i];
                let Some(bot) = d.bot(e.bot) else { return };
                if e.session.is_some() {
                    let x = r.x + m.m + 12;
                    icons::icon(
                        c,
                        x,
                        r.y + (r.h - 16) / 2,
                        16,
                        Icon::Chat,
                        th.text_faint,
                        bg,
                    );
                    kit::line(
                        c,
                        Rect::new(x + 22, r.y, r.right() - x - 26, r.h),
                        &e.name,
                        m.small,
                        th.text_dim,
                        bg,
                        Align::Left,
                    );
                    return;
                }
                let av = if two { 32 } else { 16.max(r.h - 6).min(24) };
                let x = r.x + m.m + 2;
                let avatar = d.avatar(bot);
                let face = avatar::face(Some(&avatar), &bot.name, bot.color, th);
                if bot.running {
                    icons::icon(
                        c,
                        x + (av - 16) / 2,
                        r.y + (r.h - 16) / 2,
                        16,
                        Icon::More,
                        th.accent,
                        bg,
                    );
                } else {
                    avatar::draw(c, x, r.y + (r.h - av) / 2, av, &face, bg);
                }
                let tx = x + av + m.m + 2;
                let mut right = r.right() - m.m;
                if bot.unread > 0 {
                    right -= 8;
                    c.disc(right, r.y + r.h / 2 - 4, 8, th.dot, bg);
                    right -= 6;
                }
                if two && !bot.preview.is_empty() {
                    kit::line(
                        c,
                        Rect::new(tx, r.y + 3, right - tx, 20),
                        &bot.name,
                        &MEDIUM,
                        th.text,
                        bg,
                        Align::Left,
                    );
                    kit::line(
                        c,
                        Rect::new(tx, r.y + 23, right - tx, 17),
                        &bot.preview,
                        &SMALL,
                        th.text_dim,
                        bg,
                        Align::Left,
                    );
                } else {
                    kit::line(
                        c,
                        Rect::new(tx, r.y, right - tx, r.h),
                        &bot.name,
                        m.font,
                        th.text,
                        bg,
                        Align::Left,
                    );
                }
            });
        }
        Some(Listing::Items(_)) => kit::placard(
            c,
            body,
            m,
            Some((Icon::Bot, th.text_dim)),
            "No bots yet",
            "",
            m.font,
        ),
        Some(Listing::Failed(f)) => kit::placard(
            c,
            body,
            m,
            Some((Icon::Error, th.danger)),
            content::load_fail(*f),
            "Select to try again",
            m.font,
        ),
        Some(Listing::Loading) | None => kit::placard(
            c,
            body,
            m,
            Some((Icon::Sync, th.text_dim)),
            "Loading…",
            "",
            m.font,
        ),
    }
}

// ---------------------------------------------------------------------------------- chat

/// The dictation sheet with `n` buttons: (the sheet, its meter or text line, the buttons'
/// row).
fn sheet_parts(lay: &Lay, n: usize) -> (Rect, Rect, Rect) {
    let a = lay.actions();
    let m = &lay.m;
    let _ = n;
    let line_h = if lay.class == Class::Strip { 14 } else { 24 };
    let line = Rect::new(a.x, a.y - line_h - m.m.min(4), a.w, line_h);
    let top = if lay.class == Class::Strip {
        lay.body().y
    } else {
        line.y - m.m
    };
    (Rect::new(0, top, lay.w, lay.h - top), line, a)
}

fn chat(c: &mut Canvas<'_>, p: &Compact, at: ChatAt) {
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
    bar(c, p, title);
    let body = lay.body();
    if chat.rows.is_empty() && chat.preview.is_none() && d.dict == Dict::Idle {
        let (ic, t, b) = match chat.failed {
            Some(f) => (
                (Icon::Error, th.danger),
                content::load_fail(f),
                "Select to try again",
            ),
            None if chat.loading => ((Icon::Sync, th.text_dim), "Loading…", ""),
            None => ((Icon::Chat, th.text_dim), "No messages yet", ""),
        };
        kit::placard(c, body, m, Some(ic), t, b, m.font);
        return;
    }
    let mut view = lay.chat_view();
    if d.dict != Dict::Idle {
        let (sheet, _, _) = sheet_parts(lay, 0);
        view.h = (sheet.y - view.y).max(0);
    }
    transcript_view(c, p, view, at);
    let opts = content::chat_options(&d.dict);
    let btns: Vec<Btn<'_>> = opts
        .iter()
        .map(|(ic, l)| (Some(*ic), *l, Tone::Plain))
        .collect();
    if d.dict == Dict::Idle {
        let a = lay.actions();
        let rects = kit::button_rects(a, m, &btns);
        let focus = at.view.is_none().then_some(at.focus);
        kit::buttons(c, &rects, m, &btns, focus);
        return;
    }
    let (sheet, line, a) = sheet_parts(lay, opts.len());
    c.fill(Rect::new(0, sheet.y, lay.w, 1), th.divider);
    match &d.dict {
        Dict::Recording(t0) => {
            let secs = p.core.now().wrapping_sub(*t0) / 1000;
            let tm = kit::mins_secs(secs);
            let tw = text::measure(m.font, &tm) + 4;
            kit::meter(
                c,
                Rect::new(line.x, line.y, line.w - tw - 4, line.h),
                &d.mic,
                th.danger,
            );
            kit::line(
                c,
                Rect::new(line.right() - tw, line.y, tw, line.h),
                &tm,
                m.font,
                th.text,
                th.bg,
                Align::Right,
            );
        }
        Dict::Recognising => {
            kit::line(
                c,
                line,
                "Recognising…",
                m.font,
                th.text_dim,
                th.bg,
                Align::Center,
            );
        }
        Dict::Result(s) => {
            let top = if lay.class == Class::Strip {
                sheet.y + 1
            } else {
                body.y + 2
            };
            let r = Rect::new(line.x, top, line.w, line.bottom() - top);
            if lay.class != Class::Strip {
                c.fill(Rect::new(0, r.y - 2, lay.w, line.y - r.y), th.bg);
            }
            let lines = (r.h / m.font.line_height()).max(1) as u16;
            kit::para(c, r, s, m.font, lines, Align::Left, th.text, th.bg);
        }
        Dict::Failed(f) => {
            kit::line(
                c,
                line,
                content::dict_fail(*f),
                m.font,
                th.warn,
                th.bg,
                Align::Center,
            );
        }
        Dict::Idle => {}
    }
    let rects = kit::button_rects(a, m, &btns);
    kit::buttons(c, &rects, m, &btns, Some(at.focus));
}

/// The transcript in `view`, its top at `at.view` (or the newest end).
fn transcript_view(c: &mut Canvas<'_>, p: &Compact, view: Rect, at: ChatAt) {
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
    // (the newest end sits on the view's bottom, whatever covers the rest)
    let top = match at.view {
        None => (t.total + act_h - view.h).max(0),
        Some(_) => t.top(at.view),
    };
    let x0 = lay.inner().x;
    let old = c.push_clip(view);
    for b in &t.blocks {
        let y = view.y + b.y - top;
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
        draw_block(c, s, b, x0, y, text);
    }
    if let Some(a) = act {
        let r = Rect::new(view.x, view.bottom() - act_h, view.w, act_h);
        c.fill(r, th.bg);
        kit::line(
            c,
            r.inset_xy(lay.m.m, 0),
            a,
            &SMALL,
            th.accent,
            th.bg,
            Align::Left,
        );
    }
    if at.view.is_some() && t.total > s.view_h {
        // where the page is in the chat
        let track = Rect::new(view.right() - 3, view.y + 2, 2, view.h - 4);
        c.fill(track, th.surface_hi);
        let h = (track.h * s.view_h / t.total).max(6);
        let y = track.y + (track.h - h) * top / (t.total - s.view_h).max(1);
        c.fill(Rect::new(track.x, y, 2, h), th.text_dim);
    }
    c.set_clip(old);
}

/// One transcript row at `y` of the screen; the column starts at `x0`.
pub(crate) fn draw_block(
    c: &mut Canvas<'_>,
    s: &uifocus::Style,
    b: &transcript::Block,
    x0: i32,
    y: i32,
    text: &str,
) {
    let th = c.th;
    match b.kind {
        RowKind::Notice => {
            let p = transcript::para(s, b.kind, text);
            text::draw_para(c, x0, y, s.col, &p, &Colors::on(th, th.text_faint, th.bg));
        }
        RowKind::File | RowKind::UserFile | RowKind::Call => {
            let right = b.kind == RowKind::UserFile;
            let x = if right { x0 + s.col - b.w } else { x0 };
            let r = Rect::new(x, y, b.w, b.h);
            c.round_rect(r, 8.min(b.h / 2), th.surface, th.bg);
            let ic = if b.kind == RowKind::Call {
                Icon::Call
            } else {
                Icon::File
            };
            icons::icon(
                c,
                x + 6,
                y + (b.h - 16) / 2,
                16,
                ic,
                th.text_dim,
                th.surface,
            );
            let (name, sub) = text.split_once('\n').unwrap_or((text, ""));
            let tx = x + 28;
            let sw = if sub.is_empty() {
                0
            } else {
                text::measure(&SMALL, sub) + 8
            };
            let tw = r.right() - tx - sw - 4;
            let name = if b.kind == RowKind::Call {
                content::call_row(name, s.fonts.regular, tw)
            } else {
                name.into()
            };
            kit::line(
                c,
                Rect::new(tx, y, tw, b.h),
                &name,
                s.fonts.regular,
                th.text,
                th.surface,
                Align::Left,
            );
            if sw > 0 {
                kit::line(
                    c,
                    Rect::new(r.right() - sw - 4, y, sw, b.h),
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
            let rad = (s.pad_y + s.fonts.regular.line_height() / 2).min(14);
            c.round_rect(r, rad, bg, th.bg);
            let p = transcript::para(s, b.kind, text);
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

// ---------------------------------------------------------------------------------- calls

/// The call screen's parts.
struct CallParts {
    avatar: Rect,
    name: Rect,
    state: Rect,
    meter: Rect,
    caption: Rect,
    actions: Rect,
}

fn call_parts(lay: &Lay) -> CallParts {
    let m = &lay.m;
    let b = lay.body();
    let a = lay.actions();
    let lh = m.font.line_height();
    let sh = SMALL.line_height();
    match lay.class {
        Class::Strip => {
            // name and state on one line, the meter, the buttons
            let y = b.y;
            CallParts {
                avatar: Rect::EMPTY,
                name: Rect::new(m.m, y, lay.w / 2 - m.m, sh),
                state: Rect::new(lay.w / 2, y, lay.w / 2 - m.m, sh),
                meter: Rect::new(m.m, y + sh + 1, lay.w - 2 * m.m, a.y - y - sh - 3),
                caption: Rect::EMPTY,
                actions: a,
            }
        }
        _ if lay.wide => {
            let av = (a.y - b.y - 2 * m.m).clamp(16, 64);
            let av = avatar::fit(av);
            let x = m.m + av + 2 * m.m;
            let w = lay.w - x - m.m;
            let y = b.y + m.m;
            CallParts {
                avatar: Rect::new(m.m, y, av, av),
                name: Rect::new(x, y, w, lh),
                state: Rect::new(x, y + lh, w, sh),
                meter: Rect::new(x, y + lh + sh + 2, w, (a.y - y - lh - sh - 6).clamp(8, 24)),
                caption: Rect::EMPTY,
                actions: a,
            }
        }
        _ => {
            let av = if b.h >= 180 { 64 } else { 32 };
            let y = b.y + m.m;
            let caption_h = if b.h >= 170 { 2 * sh } else { 0 };
            let meter_y = y + av + 4 + lh + sh + 2;
            let meter_h = (a.y - caption_h - m.m - meter_y).clamp(8, 28);
            CallParts {
                avatar: Rect::new((lay.w - av) / 2, y, av, av),
                name: Rect::new(m.m, y + av + 2, lay.w - 2 * m.m, lh),
                state: Rect::new(m.m, y + av + 2 + lh, lay.w - 2 * m.m, sh),
                meter: Rect::new(lay.w / 8, meter_y, lay.w * 3 / 4, meter_h),
                caption: Rect::new(m.m, a.y - caption_h - m.m, lay.w - 2 * m.m, caption_h),
                actions: a,
            }
        }
    }
}

fn call(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let Some(cl) = &d.call else { return };
    let (state, sub) = content::call_state(d);
    let live = cl.since.is_some() && !p.core.call_over();
    let clock = kit::mins_secs(cl.secs);
    bar(c, p, "Call");
    let parts = call_parts(lay);
    if let CallPhase::Ended(_) = cl.model.phase {
        let t = if cl.secs > 0 {
            format!("Call ended · {clock}")
        } else {
            String::from(state)
        };
        kit::placard(
            c,
            lay.body(),
            m,
            Some((Icon::Call, th.text_dim)),
            &t,
            sub,
            m.font,
        );
        return;
    }
    if !parts.avatar.is_empty() {
        let av = cl
            .bot
            .map(|b| d.avatar_of(b, &cl.name))
            .unwrap_or_else(|| uikit::Avatar::generated(&cl.name, "", ""));
        let face = avatar::face(Some(&av), &cl.name, 0, th);
        avatar::draw(
            c,
            parts.avatar.x,
            parts.avatar.y,
            parts.avatar.w,
            &face,
            th.bg,
        );
    }
    let a = if lay.wide || lay.class == Class::Strip {
        Align::Left
    } else {
        Align::Center
    };
    let state = if live {
        format!("{state} · {clock}")
    } else {
        String::from(state)
    };
    let (mut name_r, mut state_r) = (parts.name, parts.state);
    if lay.class == Class::Strip {
        // one line: the state whole, the name in the rest
        let w = (text::measure(&SMALL, &state) + 1).min(state_r.right() - name_r.x - 40);
        state_r = Rect::new(state_r.right() - w, state_r.y, w, state_r.h);
        name_r.w = state_r.x - 6 - name_r.x;
    }
    kit::line(c, name_r, &cl.name, m.font, th.text, th.bg, a);
    let speaking = cl.model.phase == CallPhase::Speaking;
    let scol = match cl.model.phase {
        CallPhase::Speaking | CallPhase::Thinking => th.accent,
        _ if cl.model.muted => th.warn,
        _ => th.text_dim,
    };
    kit::line(
        c,
        state_r,
        &state,
        &SMALL,
        scol,
        th.bg,
        if lay.class == Class::Strip {
            Align::Right
        } else {
            a
        },
    );
    let (lv, col) = if speaking {
        (&d.spk, th.accent)
    } else {
        (&d.mic, th.text)
    };
    kit::meter(c, parts.meter, lv, col);
    if !parts.caption.is_empty() {
        if let Some(cap) = &cl.caption {
            let mut s = cap.text.clone();
            if cl.interrupted && speaking {
                s.push('…');
            }
            caption(c, parts.caption, &s);
        }
    }
    let opts = content::call_options(d);
    let btns: Vec<Btn<'_>> = opts
        .iter()
        .map(|(ic, l)| {
            (
                Some(*ic),
                *l,
                if *l == "Hang up" {
                    Tone::Danger
                } else {
                    Tone::Plain
                },
            )
        })
        .collect();
    let rects = kit::button_rects(parts.actions, m, &btns);
    kit::buttons(c, &rects, m, &btns, Some(focus));
}

/// The last lines of a caption in `r`.
fn caption(c: &mut Canvas<'_>, r: Rect, s: &str) {
    let th = c.th;
    let lines = text::wrap(&Para::plain(s, &SMALL), r.w);
    let n = (r.h / SMALL.line_height()).max(1) as usize;
    let shown = &lines[lines.len().saturating_sub(n)..];
    let y0 = r.bottom() - shown.len() as i32 * SMALL.line_height();
    for (i, l) in shown.iter().enumerate() {
        let y = y0 + i as i32 * SMALL.line_height();
        kit::line(
            c,
            Rect::new(r.x, y, r.w, SMALL.line_height()),
            l,
            &SMALL,
            th.text_dim,
            th.bg,
            Align::Center,
        );
    }
}

fn talk_meter(lay: &Lay) -> Rect {
    let b = lay.body();
    Rect::new(
        lay.w / 6,
        b.bottom() - 30.min(b.h / 4) - lay.m.m,
        lay.w * 2 / 3,
        24.min(b.h / 4),
    )
}

fn talk(c: &mut Canvas<'_>, p: &Compact) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let Some(t) = &d.talk else { return };
    bar(c, p, "Grok");
    let body = lay.body();
    match t {
        TalkModel::Recording => {
            let mr = talk_meter(lay);
            let r = Rect::new(body.x, body.y, body.w, mr.y - body.y);
            kit::placard(
                c,
                r,
                m,
                Some((Icon::Mic, th.danger)),
                "Listening…",
                "Let go to send",
                m.font,
            );
            kit::meter(c, mr, &d.mic, th.danger);
        }
        TalkModel::Recognising => kit::placard(
            c,
            body,
            m,
            Some((Icon::Hearing, th.text_dim)),
            "Recognising…",
            "",
            m.font,
        ),
        TalkModel::Thinking { heard } => {
            let i = lay.inner();
            let h = kit::para(
                c,
                Rect::new(i.x, i.y + 2, i.w, i.h / 2),
                heard,
                m.small,
                3,
                Align::Left,
                th.text_dim,
                th.bg,
            );
            kit::line(
                c,
                Rect::new(i.x, i.y + h + 8, i.w, m.font.line_height()),
                "Grok is thinking…",
                m.font,
                th.accent,
                th.bg,
                Align::Left,
            );
        }
        TalkModel::Answering { heard, reply } | TalkModel::Answered { heard, reply } => {
            let i = lay.inner();
            let lh = m.small.line_height();
            kit::line(
                c,
                Rect::new(i.x, i.y + 1, i.w, lh),
                heard,
                m.small,
                th.text_dim,
                th.bg,
                Align::Left,
            );
            let y = i.y + lh + 4;
            let r = Rect::new(i.x, y, i.w, i.bottom() - y);
            let fonts = if lay.class == Class::Normal {
                text::Fonts::BODY
            } else {
                text::Fonts::SMALL
            };
            let lines = (r.h / fonts.regular.line_height()).max(1) as u16;
            let para = Para {
                fonts,
                ..Para::markdown(reply)
            }
            .lines(lines);
            let old = c.push_clip(r);
            text::draw_para(c, r.x, r.y, r.w, &para, &Colors::on(th, th.text, th.bg));
            c.set_clip(old);
        }
        TalkModel::Failed(why) => {
            let (ic, s) = match why {
                TalkFail::NoSpeech => (Icon::MicOff, "Didn't catch that"),
                TalkFail::Offline => (Icon::CloudOff, "No connection"),
            };
            kit::placard(c, body, m, Some((ic, th.warn)), s, "", m.font);
        }
    }
}

// ------------------------------------------------------------------------------- settings

fn settings(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    bar(c, p, "Settings");
    let rows = content::settings_rows(&p.core.data, p.core.keys);
    let b = lay.body();
    let list = Rect::new(b.x + 2, b.y + 1, b.w - 4, b.h - 2);
    let icons_shown = lay.w >= 160;
    kit::list(c, list, rows.len(), m.row_h, Some(focus), |c, i, r, f| {
        let (_, ic, label, value, kind) = &rows[i];
        let value = if lay.w < 180 && *kind == Kind::Page {
            ""
        } else {
            value.as_str()
        };
        kit::row(
            c,
            r,
            m,
            icons_shown.then_some(*ic),
            label,
            value,
            *kind == Kind::Page,
            f,
        );
    });
    let _ = th;
}

fn level(c: &mut Canvas<'_>, p: &Compact, title: &str, v: u8) {
    let th = c.th;
    let lay = &p.lay;
    bar(c, p, title);
    let i = lay.inner();
    let v = v.min(100) as i32;
    let face: &'static Font = if i.h >= 90 { &CODE } else { &TITLE };
    let s = format!("{v}");
    let fh = face.line_height();
    let seg_h = if lay.class == Class::Strip { 10 } else { 16 };
    let total = fh + 8 + seg_h;
    let y = i.y + (i.h - total).max(0) / 2;
    // (the digit faces have no "%": it is set in the title face beside them)
    let nw = text::measure(face, &s);
    let pw = text::measure(&TITLE, " %");
    let x = i.x + (i.w - nw - pw) / 2;
    kit::line(
        c,
        Rect::new(x, y, nw + 1, fh),
        &s,
        face,
        th.text,
        th.bg,
        Align::Left,
    );
    kit::line(
        c,
        Rect::new(
            x + nw,
            y + fh - TITLE.line_height() - 2,
            pw + 1,
            TITLE.line_height(),
        ),
        " %",
        &TITLE,
        th.text_dim,
        th.bg,
        Align::Left,
    );
    let gap = 3;
    let seg = (i.w - 9 * gap) / 10;
    let x0 = i.x + (i.w - (10 * seg + 9 * gap)) / 2;
    for k in 0..10 {
        let r = Rect::new(x0 + k * (seg + gap), y + fh + 8, seg, seg_h);
        let on = k < (v + 5) / 10;
        c.round_rect(r, 3, if on { th.accent } else { th.surface_hi }, th.bg);
    }
}

fn time_zone(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    bar(c, p, "Time zone");
    let b = lay.body();
    let list = Rect::new(b.x + 2, b.y + 1, b.w - 4, b.h - 2);
    let cur = p.core.data.utc_offset;
    kit::list(
        c,
        list,
        UTC_OFFSETS.len(),
        m.row_h,
        Some(focus),
        |c, i, r, f| {
            let bg = if f { th.surface_hi } else { th.bg };
            let off = UTC_OFFSETS[i];
            kit::line(
                c,
                Rect::new(r.x + m.m + 2, r.y, r.w - 30, r.h),
                utc_offset(off).as_str(),
                m.font,
                th.text,
                bg,
                Align::Left,
            );
            if off == cur {
                icons::icon(
                    c,
                    r.right() - m.m - 16,
                    r.y + (r.h - 16) / 2,
                    16,
                    Icon::Check,
                    th.accent,
                    bg,
                );
            }
        },
    );
}

fn about(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    bar(c, p, "About");
    let rows = content::about_rows(&p.core.data);
    let b = lay.body();
    let list = Rect::new(b.x + 2, b.y + 1, b.w - 4, b.h - 2);
    let two = lay.class == Class::Normal;
    let row_h = if two { 40 } else { m.row_h };
    kit::list(c, list, rows.len(), row_h, Some(focus), |c, i, r, f| {
        let bg = if f { th.surface_hi } else { th.bg };
        let (t, detail, act) = &rows[i];
        let col = if act.is_some() { th.accent } else { th.text };
        let x = r.x + m.m + 2;
        let w = r.w - 2 * m.m - 2;
        if two && !detail.is_empty() {
            kit::line(
                c,
                Rect::new(x, r.y + 2, w, 20),
                t,
                m.font,
                col,
                bg,
                Align::Left,
            );
            kit::line(
                c,
                Rect::new(x, r.y + 21, w, 17),
                detail,
                &SMALL,
                th.text_dim,
                bg,
                Align::Left,
            );
        } else {
            kit::row(c, r, m, None, t, detail, false, f);
            if act.is_some() {
                kit::line(
                    c,
                    Rect::new(x, r.y, w / 2, r.h),
                    t,
                    m.font,
                    col,
                    bg,
                    Align::Left,
                );
            }
        }
    });
}

fn skill_page(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let th = c.th;
    let lay = &p.lay;
    let d = &p.core.data;
    bar(c, p, "Bot skill");
    let mut opts: Vec<&str> = content::skill_options(&d.skill).to_vec();
    if p.core.keys == uimodel::Keys::One {
        opts.push("Back");
    }
    let (t, b) = match d.skill {
        SkillState::Installing | SkillState::Removing => {
            return kit::placard(
                c,
                lay.body(),
                &lay.m,
                Some((Icon::Sync, th.text_dim)),
                "Working on it…",
                "",
                lay.m.font,
            )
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
    dialog(c, p, lay.body(), t, b, &opts, focus);
}

fn account(c: &mut Canvas<'_>, p: &Compact, focus: usize) {
    let lay = &p.lay;
    bar(c, p, "Account");
    let who = p
        .core
        .data
        .settings
        .account
        .as_deref()
        .unwrap_or("Not signed in");
    dialog(c, p, lay.body(), "Signed in as", who, &["Sign out"], focus);
}

// -------------------------------------------------------------------------------- overlays

fn backend_dialog(c: &mut Canvas<'_>, p: &Compact) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let Some((title, text_s, opts)) = content::backend_dialog(d) else {
        return;
    };
    let f = p.core.dialog_focus.min(opts.len() - 1);
    if d.permission.is_some() {
        bar(c, p, &title);
        // the command as it will run, in a box above the answers
        let body = lay.inner();
        let btns: Vec<Btn<'_>> = opts.iter().map(|o| (None, *o, Tone::Plain)).collect();
        let one = alloc::vec![Rect::new(body.x, body.bottom() - m.btn_h, body.w, m.btn_h)];
        let code_box = |rects: &[Rect]| {
            let top = rects.iter().map(|r| r.y).min().unwrap_or(body.bottom());
            if lay.class == Class::Strip {
                // two lines of it
                Rect::new(body.x, body.y + 1, body.w, top - body.y - 3)
            } else {
                Rect::new(body.x, body.y + 2, body.w, top - body.y - 6)
            }
        };
        let rects = if lay.class == Class::Strip {
            one
        } else {
            // all the answers where the command shows whole beside them, else the focused one
            let all = kit::button_rects(body, m, &btns);
            let bx = code_box(&all);
            let need = kit::para_h(&text_s, &MONO, bx.w - 10, 0) + 6;
            if need <= bx.h {
                all
            } else {
                one
            }
        };
        let bx = code_box(&rects);
        if bx.h > 12 {
            c.round_rect(bx, 6, th.code_bg, th.bg);
            let lines = ((bx.h - 6) / MONO.line_height()).max(1) as u16;
            kit::para(
                c,
                bx.inset_xy(5, 3),
                &text_s,
                &MONO,
                lines,
                Align::Left,
                th.ok,
                th.code_bg,
            );
        }
        if rects.len() == 1 {
            let label = format!("{} ({}/{})", opts[f], f + 1, opts.len());
            kit::button(c, rects[0], m, &(None, &label, Tone::Plain), true);
        } else {
            kit::buttons(c, &rects, m, &btns, Some(f));
        }
        return;
    }
    bar(c, p, "Update");
    let (t, b) = if title.is_empty() {
        (text_s.as_str(), "")
    } else {
        (title.as_str(), text_s.as_str())
    };
    dialog(c, p, lay.body(), t, b, opts, f);
}

fn wake_card(c: &mut Canvas<'_>, p: &Compact) {
    let th = c.th;
    let lay = &p.lay;
    let m = &lay.m;
    let d = &p.core.data;
    let Some(w) = &d.wake_call else { return };
    let body = lay.body();
    c.fill(body, th.bg);
    let (title, sub) = match w.kind {
        WakeAction::Call => (
            format!("Calling {}…", w.name),
            // the same, shorter where the long one does not fit
            String::from(
                if text::measure(&SMALL, "Press a key to cancel") <= lay.w - 2 * m.m {
                    "Press a key to cancel"
                } else {
                    "Any key cancels"
                },
            ),
        ),
        WakeAction::Message => (
            String::from("Listening…"),
            format!("Message for {}", w.name),
        ),
    };
    let av = d.avatar_of(w.bot, &w.name);
    let face = avatar::face(Some(&av), &w.name, 0, th);
    let s = if lay.class == Class::Normal {
        64
    } else if lay.class == Class::Small {
        32
    } else {
        0
    };
    let lh = m.font.line_height();
    let total = s + 6 + lh + SMALL.line_height();
    let y = body.y + (body.h - total).max(0) / 2;
    if s > 0 {
        avatar::draw(c, (lay.w - s) / 2, y, s, &face, th.bg);
    }
    let y = y + s + if s > 0 { 6 } else { 0 };
    kit::line(
        c,
        Rect::new(m.m, y, lay.w - 2 * m.m, lh),
        &title,
        m.font,
        th.text,
        th.bg,
        Align::Center,
    );
    kit::line(
        c,
        Rect::new(m.m, y + lh, lay.w - 2 * m.m, SMALL.line_height()),
        &sub,
        &SMALL,
        th.text_dim,
        th.bg,
        Align::Center,
    );
}
