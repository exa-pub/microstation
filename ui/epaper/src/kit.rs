//! The paper frontend's drawing kit: the screen grid, the status
//! bar, the hint bar, focus frames, list rows and dialogs. Everything draws with `uikit`'s
//! canvas, fonts and text layout on the 1-bit `PAPER` theme.

use core::fmt::Write as _;

use uikit::canvas::Canvas;
use uikit::font::{Font, BODY, BOLD, LABEL, MONO, SMALL};
use uikit::icons::{self, Icon};
use uikit::text::{self, Align, Colors, Para};
use uikit::util::Buf;
use uimodel::{CloudState, Rect, RemoteActivity, ToastKind, WifiLevel};

use crate::data::Data;
use crate::Glass;

/// The status bar: 0 ..= 18, its rule at 19. The content area and the hint bar are the
/// glass's ([`Glass::CONTENT`], [`Glass::HINT`]).
pub const BAR_H: i32 = 19;
/// Side margin.
pub const M: i32 = 6;
/// Height of a one-line row (6 per page).
pub const ROW1: i32 = 26;
/// Height of a two-line row (4 per page).
pub const ROW2: i32 = 40;
/// Width of the focus outline.
pub const FOCUS_W: i32 = 2;

/// Ink.
pub const INK: uikit::Color = uikit::color::BLACK;
/// Paper.
pub const PAPER: uikit::Color = uikit::color::WHITE;

/// What the right end of the status bar shows besides the icons.
#[derive(Clone, Copy)]
pub enum Right<'a> {
    /// The time.
    Time,
    /// The page of a list: "2/3".
    Page(usize, usize),
    /// Free text (a call's minutes).
    Text(&'a str),
    /// Only the icons (Home: the clock is below).
    Icons,
}

/// The hint of one key in the hint bar.
#[derive(Clone, Copy)]
pub enum Hint<'a> {
    /// Nothing.
    None,
    /// The double press: "▲ 2× Back".
    Double(&'a str),
    /// The single press where it is not navigation: "▼ Interrupt".
    Single(&'a str),
    /// The BOOT hold: "Hold [B] Talk".
    Hold(&'a str),
    /// A plain word (a held key: "Release: send").
    Plain(&'a str),
}

/// White page.
pub fn clear<G: Glass>(c: &mut Canvas<'_>) {
    c.fill(Rect::new(0, 0, G::W, G::H), PAPER);
}

/// A line of text in `r`, cut with "…".
pub fn line(c: &mut Canvas<'_>, r: Rect, s: &str, font: &'static Font, align: Align) -> i32 {
    text::label(c, r, s, font, INK, PAPER, align)
}

/// A wrapped paragraph; returns its height.
pub fn para(
    c: &mut Canvas<'_>,
    r: Rect,
    s: &str,
    font: &'static Font,
    lines: u16,
    align: Align,
) -> i32 {
    let p = Para::plain(s, font).lines(lines).align(align);
    let old = c.push_clip(r);
    let m = text::draw_para(c, r.x, r.y, r.w, &p, &Colors::on(c.th, INK, PAPER));
    c.set_clip(old);
    m.h
}

/// Height of a wrapped paragraph.
pub fn para_h(s: &str, font: &'static Font, w: i32, lines: u16) -> i32 {
    text::measure_para(&Para::plain(s, font).lines(lines), w).h
}

/// Hairline.
pub fn hrule<G: Glass>(c: &mut Canvas<'_>, y: i32) {
    c.fill(Rect::new(0, y, G::W, 1), INK);
}

/// A filled triangle pointing up or down, `w` wide (odd), centred on `cx`, top at `y`.
pub fn arrow(c: &mut Canvas<'_>, cx: i32, y: i32, w: i32, up: bool) {
    let h = w / 2 + 1;
    for i in 0..h {
        let half = if up { i } else { h - 1 - i };
        c.fill(Rect::new(cx - half, y + i, 2 * half + 1, 1), INK);
    }
}

/// The BOOT key cap: a small black key with a white "B". 13×13 at (`x`, `y`).
pub fn keycap(c: &mut Canvas<'_>, x: i32, y: i32) -> i32 {
    let r = Rect::new(x, y, 13, 13);
    c.round_rect(r, 3, INK, PAPER);
    let w = text::measure(&LABEL, "B");
    text::draw_str(c, &LABEL, x + (13 - w + 1) / 2, y - 2, "B", PAPER, INK);
    13
}

/// Width of the status bar's battery.
const BATTERY_W: i32 = 20;
/// Width of the status bar's Wi-Fi bars.
const BARS_W: i32 = 15;

/// The battery in four steps (the gauge changes only on whole steps): 20×10.
fn battery(c: &mut Canvas<'_>, x: i32, y: i32, pct: u8) {
    c.round_frame(Rect::new(x, y, 18, 10), 2, 1, INK, PAPER);
    c.fill(Rect::new(x + 18, y + 3, 2, 4), INK);
    let steps = ((pct.min(100) as i32 + 12) / 25).min(4);
    for i in 0..steps {
        c.fill(Rect::new(x + 2 + i * 4, y + 2, 3, 6), INK);
    }
}

/// Four Wi-Fi bars, 15×10; the missing ones as stubs.
fn bars(c: &mut Canvas<'_>, x: i32, y: i32, level: u8) {
    for i in 0..4 {
        let h = 4 + i * 2;
        let r = Rect::new(x + i * 4, y + 10 - h, 3, h);
        if (i as u8) < level {
            c.fill(r, INK);
        } else {
            c.fill(Rect::new(r.x, y + 9, 3, 1), INK);
        }
    }
}

/// The status bar: title (or the bot's activity on the station), then right to left the
/// battery, the Wi-Fi bars, the cloud's offline mark, the "Hey Grok" ear and the time / page.
pub fn status_bar<G: Glass>(c: &mut Canvas<'_>, d: &Data, title: &str, right: Right<'_>) {
    let st = &d.status;
    let mut x = G::W - 3;
    if let Some(pct) = st.battery {
        x -= BATTERY_W;
        battery(c, x, 5, pct);
        x -= 4;
        if st.charging {
            x -= 12;
            icons::icon(c, x - 2, 1, 16, Icon::Bolt, INK, PAPER);
            x -= 2;
        }
    }
    match st.wifi {
        WifiLevel::Bars(n) => {
            x -= BARS_W;
            bars(c, x, 4, n.min(4));
            x -= 5;
        }
        WifiLevel::Off => {
            x -= 16;
            icons::icon(c, x, 1, 16, Icon::WifiOff, INK, PAPER);
            x -= 4;
        }
        WifiLevel::Connecting => {
            x -= BARS_W;
            bars(c, x, 4, 0);
            x -= 5;
        }
    }
    if st.cloud == CloudState::Offline {
        x -= 16;
        icons::icon(c, x, 1, 16, Icon::CloudOff, INK, PAPER);
        x -= 4;
    }
    if d.ear {
        x -= 16;
        icons::icon(c, x, 1, 16, Icon::Hearing, INK, PAPER);
        x -= 3;
    }
    let mut buf: Buf<16> = Buf::new();
    match right {
        Right::Time => {
            if let Some((h, m)) = st.time {
                let _ = write!(buf, "{h}:{m:02}");
            }
        }
        Right::Page(p, n) if n > 1 => {
            let _ = write!(buf, "{}/{}", p + 1, n);
        }
        Right::Page(..) => {
            if let Some((h, m)) = st.time {
                let _ = write!(buf, "{h}:{m:02}");
            }
        }
        Right::Text(s) => {
            let _ = buf.write_str(s);
        }
        _ => {}
    }
    if !buf.as_str().is_empty() {
        let w = text::measure(&LABEL, buf.as_str());
        x -= w;
        line(
            c,
            Rect::new(x, 0, w, BAR_H),
            buf.as_str(),
            &LABEL,
            Align::Left,
        );
        x -= 6;
    }
    // While the bot works on the station its activity replaces the title.
    let mut remote: Buf<96> = Buf::new();
    let title = match &d.remote {
        Some(r) => {
            let _ = match r {
                RemoteActivity::Exec(s) => write!(remote, "Bot: {s}"),
                RemoteActivity::Read(s) => write!(remote, "Bot reads {s}"),
                RemoteActivity::Upload(s) => write!(remote, "Bot sent {s}"),
                RemoteActivity::Download(s) => write!(remote, "Bot takes {s}"),
                RemoteActivity::Screen | RemoteActivity::Idle => {
                    write!(remote, "Bot sees the screen")
                }
            };
            remote.as_str()
        }
        None => title,
    };
    if !title.is_empty() && x > M + 10 {
        let font = if d.remote.is_some() { &MONO } else { &BOLD };
        line(
            c,
            // One pixel up: descenders stay clear of the rule.
            Rect::new(M - 2, -1, x - M + 2, BAR_H + 1),
            title,
            font,
            Align::Left,
        );
    }
    hrule::<G>(c, BAR_H);
}

/// The hint bar: the upper key's cell on the left, the lower key's on the right. A toast
/// takes its place.
pub fn hint_bar<G: Glass>(c: &mut Canvas<'_>, d: &Data, upper: Hint<'_>, lower: Hint<'_>) {
    hrule::<G>(c, G::HINT.y - 1);
    if let Some((kind, msg)) = &d.toast {
        toast::<G>(c, *kind, msg);
        return;
    }
    hint::<G>(c, G::HINT.x + 4, upper, true, false);
    hint::<G>(c, G::HINT.right() - 4, lower, false, true);
}

/// One hint cell; `right` aligns it to the right edge at `x`.
fn hint<G: Glass>(c: &mut Canvas<'_>, x: i32, h: Hint<'_>, up: bool, right: bool) {
    let font = &LABEL;
    let (glyph_w, label): (i32, &str) = match h {
        Hint::None => return,
        Hint::Double(s) | Hint::Single(s) => (12, s),
        Hint::Hold(s) => (0, s),
        Hint::Plain(s) => (0, s),
    };
    let mut buf: Buf<40> = Buf::new();
    let _ = match h {
        Hint::Double(_) => write!(buf, "2× {label}"),
        Hint::Hold(_) => write!(buf, "Hold"),
        _ => write!(buf, "{label}"),
    };
    let tw = text::measure(font, buf.as_str());
    let (cap_w, tail_w) = match h {
        Hint::Hold(_) => (13 + 8, text::measure(font, label)),
        _ => (0, 0),
    };
    let total = glyph_w + tw + cap_w + tail_w;
    let mut px = if right { x - total } else { x };
    let y = G::HINT.y;
    if glyph_w > 0 {
        arrow(c, px + 4, y + 7, 9, up);
        px += glyph_w;
    }
    line(
        c,
        Rect::new(px, y, tw + 1, G::HINT.h),
        buf.as_str(),
        font,
        Align::Left,
    );
    px += tw;
    if cap_w > 0 {
        keycap(c, px + 4, y + 3);
        px += cap_w;
        line(
            c,
            Rect::new(px, y, tail_w + 1, G::HINT.h),
            label,
            font,
            Align::Left,
        );
    }
}

/// A toast in the hint bar: an icon and one line.
fn toast<G: Glass>(c: &mut Canvas<'_>, kind: ToastKind, msg: &str) {
    let ic = match kind {
        ToastKind::Info => Icon::Info,
        ToastKind::Ok => Icon::Check,
        ToastKind::Error => Icon::Error,
    };
    // A second rule makes the toast stand apart from the hints it covers.
    c.fill(Rect::new(0, G::HINT.y, G::W, 1), INK);
    let tw = text::measure(&LABEL, msg).min(G::W - 2 * M - 20);
    let x = (G::W - tw - 20) / 2;
    icons::icon(c, x, G::HINT.y + 2, 16, ic, INK, PAPER);
    line(
        c,
        Rect::new(x + 20, G::HINT.y + 1, tw, G::HINT.h - 1),
        msg,
        &LABEL,
        Align::Left,
    );
}

/// The focus: a 2 px rounded outline.
pub fn focus(c: &mut Canvas<'_>, r: Rect) {
    c.round_frame(r, 5, FOCUS_W, INK, PAPER);
}

/// The area of a list row inside which its content sits (clear of the focus outline).
pub fn row_inner(r: Rect) -> Rect {
    Rect::new(r.x + M + 1, r.y, r.w - 2 * M - 2, r.h)
}

/// The rectangle of row `i` of a list that starts at the content top.
pub fn row_rect<G: Glass>(i: usize, h: i32) -> Rect {
    Rect::new(2, G::CONTENT.y + 1 + i as i32 * h, G::W - 4, h)
}

/// Pages of a list: (page of the focus, number of pages, first index on that page).
pub fn paging(count: usize, focus: usize, per: usize) -> (usize, usize, usize) {
    let pages = count.div_ceil(per).max(1);
    let page = (focus / per).min(pages - 1);
    (page, pages, page * per)
}

/// A one-line row: an optional icon, the label, a value on the right, "›" when it opens a
/// page; bold and framed when focused.
pub fn row1(
    c: &mut Canvas<'_>,
    r: Rect,
    ic: Option<Icon>,
    label: &str,
    value: &str,
    chevron: bool,
    focused: bool,
) {
    if focused {
        focus(c, r);
    }
    let inner = row_inner(r);
    let mut x = inner.x;
    if let Some(ic) = ic {
        icons::icon(c, x, r.y + (r.h - 16) / 2, 16, ic, INK, PAPER);
        x += 24;
    }
    let mut right = inner.right();
    if chevron {
        right -= 10;
        line(
            c,
            Rect::new(right + 2, r.y, 9, r.h),
            "›",
            &BODY,
            Align::Left,
        );
    }
    let font = if focused { &BOLD } else { &BODY };
    let lw = text::measure(font, label);
    if !value.is_empty() {
        let room = (right - x - lw - 8).max((right - x) / 2);
        let vw = text::measure(&BODY, value).min(room);
        line(
            c,
            Rect::new(right - vw, r.y, vw, r.h),
            value,
            &BODY,
            Align::Right,
        );
        right -= vw + 8;
    }
    line(
        c,
        Rect::new(x, r.y, right - x, r.h),
        label,
        font,
        Align::Left,
    );
}

/// A centred state picture: a big icon, a title and a short text, in `r`.
pub fn state<G: Glass>(c: &mut Canvas<'_>, r: Rect, ic: Option<Icon>, title: &str, body: &str) {
    if G::BAR {
        return state_beside(c, r, ic, title, body);
    }
    let iw = if ic.is_some() { 48 + 8 } else { 0 };
    let th = para_h(title, &BOLD, r.w - 2 * M, 2);
    let bh = if body.is_empty() {
        0
    } else {
        6 + para_h(body, &SMALL, r.w - 2 * M, 4)
    };
    let mut y = r.y + (r.h - iw - th - bh) / 2;
    if let Some(ic) = ic {
        icons::icon(c, r.cx() - 24, y, 48, ic, INK, PAPER);
        y += iw;
    }
    let tr = Rect::new(r.x + M, y, r.w - 2 * M, th);
    para(c, tr, title, &BOLD, 2, Align::Center);
    if !body.is_empty() {
        let br = Rect::new(r.x + M, y + th + 6, r.w - 2 * M, bh);
        para(c, br, body, &SMALL, 4, Align::Center);
    }
}

/// A state picture on a bar: the icon, the title and the text beside it, the group centred.
fn state_beside(c: &mut Canvas<'_>, r: Rect, ic: Option<Icon>, title: &str, body: &str) {
    let iw = if ic.is_some() { 48 + 12 } else { 0 };
    let tw = r.w - 2 * M - iw;
    let w = text::measure(&BOLD, title)
        .max(text::measure(&SMALL, body))
        .min(tw);
    let th = para_h(title, &BOLD, w, 2);
    let bh = if body.is_empty() {
        0
    } else {
        4 + para_h(body, &SMALL, w, 3)
    };
    let x = r.x + (r.w - iw - w) / 2;
    if let Some(ic) = ic {
        icons::icon(c, x, r.cy() - 24, 48, ic, INK, PAPER);
    }
    let (x, y) = (x + iw, r.y + (r.h - th - bh) / 2);
    para(c, Rect::new(x, y, w, th), title, &BOLD, 2, Align::Left);
    if !body.is_empty() {
        para(c, Rect::new(x, y + th + 4, w, bh - 4), body, &SMALL, 3, Align::Left);
    }
}

/// Option rows of a dialog, stacked at the bottom of the content area (on a bar side by side
/// in one row); the focused one is framed. Returns the top of the first option.
pub fn options<G: Glass>(c: &mut Canvas<'_>, opts: &[&str], focused: usize) -> i32 {
    let h = ROW1;
    if G::BAR {
        let top = G::CONTENT.bottom() - 2 - h;
        let n = opts.len().max(1) as i32;
        let w = (G::W - 4) / n;
        for (i, o) in opts.iter().enumerate() {
            let r = Rect::new(2 + i as i32 * w, top, w, h);
            if i == focused {
                focus(c, r.inset_xy(0, 1));
            }
            let font = if i == focused { &BOLD } else { &BODY };
            line(c, r.inset_xy(4, 0), o, font, Align::Center);
        }
        return top;
    }
    let top = G::CONTENT.bottom() - 2 - opts.len() as i32 * h;
    for (i, o) in opts.iter().enumerate() {
        let r = Rect::new(2, top + i as i32 * h, G::W - 4, h);
        if i == focused {
            focus(c, r.inset_xy(0, 1));
        }
        let font = if i == focused { &BOLD } else { &BODY };
        line(c, r.inset_xy(M, 0), o, font, Align::Center);
    }
    top
}

/// A dialog in the content area: a question (bold, ≤ 2 lines), a text (≤ 4 lines, in
/// `text_font`) and the options. The status bar carries the dialog's subject.
pub fn dialog<G: Glass>(
    c: &mut Canvas<'_>,
    question: &str,
    text_s: &str,
    text_font: &'static Font,
    opts: &[&str],
    focused: usize,
) {
    let top = options::<G>(c, opts, focused);
    let w = G::W - 2 * M;
    let qh = if question.is_empty() {
        0
    } else {
        para_h(question, &BOLD, w, 2)
    };
    let gap = if qh > 0 && !text_s.is_empty() { 4 } else { 0 };
    let room = top - G::CONTENT.y;
    // (on a bar, the lines of text that fit under the question)
    let lines = if G::BAR {
        ((room - 4 - qh - gap) / text_font.line_height()).clamp(1, 4) as u16
    } else {
        4
    };
    let th = if text_s.is_empty() {
        0
    } else {
        para_h(text_s, text_font, w, lines)
    };
    let mut y = G::CONTENT.y + ((room - qh - gap - th) / 2).max(2);
    if qh > 0 {
        para(c, Rect::new(M, y, w, qh), question, &BOLD, 2, Align::Center);
        y += qh + gap;
    }
    if th > 0 {
        let align = if core::ptr::eq(text_font, &MONO) {
            Align::Left
        } else {
            Align::Center
        };
        para(c, Rect::new(M, y, w, th), text_s, text_font, lines, align);
    }
}
