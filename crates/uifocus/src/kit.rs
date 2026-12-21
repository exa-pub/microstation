//! The widgets both focus profiles draw with, in touch-rect's visual language (the dark theme,
//! Inter, Material icons): the focused item is the light "primary" pill or a raised row, the
//! others sit on the raised grey; danger is red. Sizes come from a [`Metrics`].

use alloc::format;
use alloc::vec::Vec;

use uikit::canvas::Canvas;
use uikit::font::{Font, LABEL, MEDIUM, SMALL};
use uikit::icons::{self, Icon};
use uikit::text::{self, Align, Colors, Para};
use uikit::{Color, Rect};
use uimodel::{CloudState, ToastKind, WifiLevel};

use crate::Data;

/// The sizes of one profile on one screen.
#[derive(Clone, Copy)]
pub struct Metrics {
    /// The outer margin.
    pub m: i32,
    /// Height of a list row.
    pub row_h: i32,
    /// Height of a button.
    pub btn_h: i32,
    /// List rows and buttons.
    pub font: &'static Font,
    /// Secondary lines.
    pub small: &'static Font,
    /// Icons in rows and buttons (16 or 24).
    pub icon: i32,
}

impl core::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Metrics(m {}, row {}, button {})",
            self.m, self.row_h, self.btn_h
        )
    }
}

impl Metrics {
    /// For a screen whose short side is `short` pixels.
    pub fn for_short_side(short: i32) -> Self {
        if short < 100 {
            Self {
                m: 3,
                row_h: 20,
                btn_h: 20,
                font: &LABEL,
                small: &SMALL,
                icon: 16,
            }
        } else if short < 170 {
            Self {
                m: 4,
                row_h: 24,
                btn_h: 24,
                font: &LABEL,
                small: &SMALL,
                icon: 16,
            }
        } else {
            Self {
                m: 8,
                row_h: 34,
                btn_h: 34,
                font: &MEDIUM,
                small: &SMALL,
                icon: 24,
            }
        }
    }
}

/// How a button looks when it does not have the focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Raised grey.
    Plain,
    /// The light primary pill.
    Primary,
    /// Red (hang up).
    Danger,
}

/// A button: icon, label, tone.
pub type Btn<'a> = (Option<Icon>, &'a str, Tone);

/// A single line in `r`, vertically centred, cut with "…".
pub fn line(
    c: &mut Canvas<'_>,
    r: Rect,
    s: &str,
    font: &'static Font,
    fg: Color,
    bg: Color,
    a: Align,
) -> i32 {
    text::label(c, r, s, font, fg, bg, a)
}

/// A paragraph of plain text in `r`, at most `lines` lines; its height.
#[allow(clippy::too_many_arguments)]
pub fn para(
    c: &mut Canvas<'_>,
    r: Rect,
    s: &str,
    font: &'static Font,
    lines: u16,
    a: Align,
    fg: Color,
    bg: Color,
) -> i32 {
    let p = Para::plain(s, font).lines(lines).align(a);
    let old = c.push_clip(r);
    let m = text::draw_para(c, r.x, r.y, r.w, &p, &Colors::on(c.th, fg, bg));
    c.set_clip(old);
    m.h
}

/// Height of a paragraph of plain text.
pub fn para_h(s: &str, font: &'static Font, w: i32, lines: u16) -> i32 {
    text::measure_para(&Para::plain(s, font).lines(lines), w).h
}

/// The status bar: the title (or the remote activity) on the left; Wi-Fi, battery and the
/// time on the right, as room allows. A title that would be cut takes the icons' room, then
/// the time's, where that lets it show whole.
pub fn status_bar(c: &mut Canvas<'_>, r: Rect, d: &Data, title: &str, font: &'static Font) {
    let th = c.th;
    c.fill(r, th.bg);
    let (title, col) = match &d.remote {
        Some(r) => (remote_text(r), th.accent),
        None => (title, th.text),
    };
    let want = text::measure(font, title);
    let fits = |right: i32| want <= right - r.x - 2;
    let (time, icons) = if fits(indicators(None, r, d, font, true, true)) {
        (true, true)
    } else if fits(indicators(None, r, d, font, true, false)) {
        (true, false)
    } else if fits(r.right()) {
        (false, false)
    } else {
        (true, true)
    };
    let right = indicators(Some(c), r, d, font, time, icons);
    line(
        c,
        Rect::new(r.x, r.y, right - r.x - 2, r.h),
        title,
        font,
        col,
        th.bg,
        Align::Left,
    );
}

/// The status bar's right side (the time, the icons, as asked and as room allows): where it
/// begins. Draws on `c` if given.
fn indicators(
    mut c: Option<&mut Canvas<'_>>,
    r: Rect,
    d: &Data,
    font: &'static Font,
    time: bool,
    icons: bool,
) -> i32 {
    let st = &d.status;
    let mut right = r.right();
    let cy = r.y + r.h / 2;
    if let (Some((h, m)), true) = (st.time, time) {
        let s = format!("{h}:{m:02}");
        let w = text::measure(font, &s);
        right -= w;
        if let Some(c) = c.as_deref_mut() {
            let th = c.th;
            line(
                c,
                Rect::new(right, r.y, w + 1, r.h),
                &s,
                font,
                th.text,
                th.bg,
                Align::Left,
            );
        }
        right -= 6;
    }
    if !icons {
        return right;
    }
    if let Some(p) = st.battery {
        if r.w >= 200 {
            right -= icons::BATTERY_W;
            if let Some(c) = c.as_deref_mut() {
                let bg = c.th.bg;
                icons::battery(c, right, cy - icons::BATTERY_H / 2, p, st.charging, bg);
            }
            right -= 6;
        }
    }
    match st.wifi {
        WifiLevel::Bars(n) => {
            right -= icons::BARS_W;
            if let Some(c) = c.as_deref_mut() {
                let th = c.th;
                icons::signal_bars(
                    c,
                    right,
                    cy - icons::BARS_H / 2,
                    n,
                    th.text,
                    th.surface_press,
                );
            }
            right -= 6;
        }
        WifiLevel::Off | WifiLevel::Connecting if r.w >= 200 => {
            right -= 16;
            if let Some(c) = c.as_deref_mut() {
                let th = c.th;
                icons::icon(c, right, cy - 8, 16, Icon::WifiOff, th.text_faint, th.bg);
            }
            right -= 6;
        }
        _ => {}
    }
    if matches!(st.cloud, CloudState::Offline) && r.w >= 160 {
        right -= 16;
        if let Some(c) = c.as_deref_mut() {
            let th = c.th;
            icons::icon(c, right, cy - 8, 16, Icon::CloudOff, th.danger, th.bg);
        }
        right -= 6;
    }
    if d.ear && r.w >= 200 {
        right -= 16;
        if let Some(c) = c.as_deref_mut() {
            let th = c.th;
            icons::icon(c, right, cy - 8, 16, Icon::Hearing, th.text_dim, th.bg);
        }
        right -= 4;
    }
    right
}

/// What the bot does on the station, as a title.
pub fn remote_text(r: &uimodel::RemoteActivity) -> &'static str {
    use uimodel::RemoteActivity::*;
    match r {
        Idle => "",
        Exec(_) => "Running a command",
        Read(_) => "Reading files",
        Upload(_) => "Receiving a file",
        Download(_) => "Sending a file",
        Screen => "Watching the screen",
    }
}

/// Which rows of `n` show in `vis` slots so that `focus` is among them: the first row.
pub fn window(n: usize, vis: usize, focus: usize) -> usize {
    if n <= vis || vis == 0 {
        return 0;
    }
    // the focus stays one row from the edge where it can
    let f = focus.min(n - 1);
    let first = f.saturating_sub(vis.saturating_sub(2).max(vis / 2));
    first.min(n - vis)
}

/// A list of `n` rows of height `row_h` in `r`, scrolled to show `focus`; `item` draws row
/// `i` in its rectangle (focused or not). Returns the rows' rectangles (for taps).
pub fn list(
    c: &mut Canvas<'_>,
    r: Rect,
    n: usize,
    row_h: i32,
    focus: Option<usize>,
    mut item: impl FnMut(&mut Canvas<'_>, usize, Rect, bool),
) -> Vec<(usize, Rect)> {
    let th = c.th;
    let vis = (r.h / row_h).max(1) as usize;
    let first = window(n, vis, focus.unwrap_or(0));
    let mut out = Vec::new();
    let bar = n > vis;
    let w = if bar { r.w - 4 } else { r.w };
    for (k, i) in (first..n).take(vis).enumerate() {
        let rr = Rect::new(r.x, r.y + k as i32 * row_h, w, row_h);
        let focused = focus == Some(i);
        if focused {
            c.round_rect(rr, 6.min(row_h / 3), th.surface_hi, th.bg);
            c.fill(Rect::new(rr.x, rr.y + 4, 3, rr.h - 8), th.accent);
        }
        item(c, i, rr, focused);
        out.push((i, rr));
    }
    if bar {
        // the scroll bar: where the window is in the list
        let track = Rect::new(r.right() - 2, r.y + 2, 2, r.h - 4);
        c.fill(track, th.surface_hi);
        let h = (track.h * vis as i32 / n as i32).max(6);
        let y = track.y + (track.h - h) * first as i32 / (n - vis) as i32;
        c.fill(Rect::new(track.x, y, 2, h), th.text_faint);
    }
    out
}

/// One row: icon, label, the value on the right, "›" for a page.
#[allow(clippy::too_many_arguments)]
pub fn row(
    c: &mut Canvas<'_>,
    r: Rect,
    m: &Metrics,
    ic: Option<Icon>,
    label: &str,
    value: &str,
    chevron: bool,
    focused: bool,
) {
    let th = c.th;
    let bg = if focused { th.surface_hi } else { th.bg };
    let mut x = r.x + m.m + 2;
    if let Some(ic) = ic {
        icons::icon(c, x, r.y + (r.h - m.icon) / 2, m.icon, ic, th.text_dim, bg);
        x += m.icon + m.m + 2;
    }
    let mut right = r.right() - m.m;
    if chevron {
        right -= 16;
        icons::icon(
            c,
            right,
            r.y + (r.h - 16) / 2,
            16,
            Icon::Chevron,
            th.text_faint,
            bg,
        );
        right -= 2;
    }
    if !value.is_empty() {
        // the value takes up to half of the row; the label what is left
        let room = (right - x) / 2;
        let vw = text::measure(m.small, value).min(room);
        line(
            c,
            Rect::new(right - vw, r.y, vw, r.h),
            value,
            m.small,
            th.text_dim,
            bg,
            Align::Right,
        );
        right -= vw + 6;
    }
    line(
        c,
        Rect::new(x, r.y, right - x, r.h),
        label,
        m.font,
        th.text,
        bg,
        Align::Left,
    );
}

/// Lay out `n` buttons in `r`: side by side when their labels fit, else stacked from the
/// bottom.
pub fn button_rects(r: Rect, m: &Metrics, btns: &[Btn<'_>]) -> Vec<Rect> {
    let n = btns.len() as i32;
    if n == 0 {
        return Vec::new();
    }
    let gap = m.m.max(4);
    let w = (r.w - gap * (n - 1)) / n;
    let fits = btns.iter().all(|b| {
        let iw = if b.0.is_some() { 16 + 4 } else { 0 };
        text::measure(m.font, b.1) + iw + 12 <= w
    });
    if fits || r.h < 2 * m.btn_h + gap {
        let y = r.bottom() - m.btn_h;
        (0..n)
            .map(|i| {
                let x = r.x + i * (w + gap);
                let w = if i == n - 1 { r.right() - x } else { w };
                Rect::new(x, y, w, m.btn_h)
            })
            .collect()
    } else {
        let rows = n.min((r.h + gap) / (m.btn_h + gap)).max(1);
        let top = r.bottom() - rows * m.btn_h - (rows - 1) * gap;
        (0..n)
            .map(|i| Rect::new(r.x, top + i.min(rows - 1) * (m.btn_h + gap), r.w, m.btn_h))
            .collect()
    }
}

/// The buttons in their rectangles; the focused one light (or ringed, when red).
pub fn buttons(
    c: &mut Canvas<'_>,
    rects: &[Rect],
    m: &Metrics,
    btns: &[Btn<'_>],
    focus: Option<usize>,
) {
    for (i, (r, b)) in rects.iter().zip(btns).enumerate() {
        button(c, *r, m, b, focus == Some(i));
    }
}

/// One button.
pub fn button(c: &mut Canvas<'_>, r: Rect, m: &Metrics, b: &Btn<'_>, focused: bool) {
    let th = c.th;
    let bg = th.bg;
    let (fill, fg) = match (b.2, focused) {
        (Tone::Danger, _) => (th.danger_fill, th.on_danger),
        (_, true) | (Tone::Primary, _) => (th.primary, th.on_primary),
        (Tone::Plain, false) => (th.surface_hi, th.text),
    };
    let rad = r.h / 2;
    let r = if focused && b.2 == Tone::Danger {
        // the focus: a light ring around the red
        c.round_rect(r, rad, th.text, bg);
        let i = r.inset(2);
        c.round_rect(i, i.h / 2, fill, th.text);
        i
    } else {
        c.round_rect(r, rad, fill, bg);
        r
    };
    let iw = if b.0.is_some() {
        m.icon.min(r.h - 4)
    } else {
        0
    };
    let iw = if iw >= 24 {
        24
    } else if iw > 0 {
        16
    } else {
        0
    };
    let mut tw = if b.1.is_empty() {
        0
    } else {
        text::measure(m.font, b.1)
    };
    if iw > 0 && iw + 4 + tw > r.w - 12 {
        // (no room for the label: the icon says it)
        tw = 0;
    }
    let gap = if iw > 0 && tw > 0 { 4 } else { 0 };
    let room = r.w - 12;
    let total = (iw + gap + tw).min(room);
    let mut x = r.x + (r.w - total) / 2;
    if let Some(ic) = b.0 {
        icons::icon(c, x, r.y + (r.h - iw) / 2, iw, ic, fg, fill);
        x += iw + gap;
    }
    if tw > 0 {
        line(
            c,
            Rect::new(x, r.y, r.x + r.w - 6 - x, r.h),
            b.1,
            m.font,
            fg,
            fill,
            Align::Left,
        );
    }
}

/// A round icon button (the call's controls on a round screen, Home's items on a small one).
pub fn icon_button(
    c: &mut Canvas<'_>,
    cx: i32,
    cy: i32,
    d: i32,
    ic: Icon,
    tone: Tone,
    focused: bool,
) {
    let th = c.th;
    let bg = th.bg;
    let (fill, fg) = match (tone, focused) {
        (Tone::Danger, _) => (th.danger_fill, th.on_danger),
        (_, true) | (Tone::Primary, _) => (th.primary, th.on_primary),
        (Tone::Plain, false) => (th.surface_hi, th.text),
    };
    let (x, y) = (cx - d / 2, cy - d / 2);
    if focused && tone == Tone::Danger {
        c.disc(x - 3, y - 3, d + 6, th.text, bg);
        c.disc(x - 1, y - 1, d + 2, bg, th.text);
        c.disc(x, y, d, fill, bg);
    } else {
        c.disc(x, y, d, fill, bg);
    }
    let s = if d >= 44 { 24 } else { 16 };
    icons::icon(c, cx - s / 2, cy - s / 2, s, ic, fg, fill);
}

/// An icon (optional), a title and a line or two under it, centred in `r`.
#[allow(clippy::too_many_arguments)]
pub fn placard(
    c: &mut Canvas<'_>,
    r: Rect,
    m: &Metrics,
    ic: Option<(Icon, Color)>,
    title: &str,
    body: &str,
    title_font: &'static Font,
) {
    let th = c.th;
    let big = if r.h >= 150 && r.w >= 150 {
        48
    } else if r.h >= 70 {
        24
    } else {
        0
    };
    let ih = if ic.is_some() && big > 0 { big + 6 } else { 0 };
    let tw = r.w - 2 * m.m;
    let th_h = if title.is_empty() {
        0
    } else {
        para_h(title, title_font, tw, 2)
    };
    let lines = ((r.h - ih - th_h) / m.small.line_height()).clamp(0, 4) as u16;
    let bh = if body.is_empty() || lines == 0 {
        0
    } else {
        para_h(body, m.small, tw, lines) + 2
    };
    let mut y = r.y + (r.h - ih - th_h - bh).max(0) / 2;
    if let (Some((ic, col)), true) = (ic, big > 0) {
        icons::icon(c, r.cx() - big / 2, y, big, ic, col, th.bg);
        y += ih;
    }
    if th_h > 0 {
        para(
            c,
            Rect::new(r.x + m.m, y, tw, th_h),
            title,
            title_font,
            2,
            Align::Center,
            th.text,
            th.bg,
        );
        y += th_h + 2;
    }
    if bh > 0 {
        para(
            c,
            Rect::new(r.x + m.m, y, tw, bh),
            body,
            m.small,
            lines,
            Align::Center,
            th.text_dim,
            th.bg,
        );
    }
}

/// The recent levels as thin rounded bars that shrink to dots when it is quiet (the app's
/// call waveform).
pub fn meter(c: &mut Canvas<'_>, r: Rect, levels: &crate::Levels, col: Color) {
    if !c.visible(r) {
        return;
    }
    let th = c.th;
    let bg = th.bg;
    c.fill(r, bg);
    let pitch = if r.w >= 160 { 6 } else { 4 };
    let bw = pitch / 2;
    let n = ((r.w + bw) / pitch).clamp(1, crate::Levels::N as i32);
    let x0 = r.x + (r.w - (n * pitch - bw)) / 2;
    for (i, &v) in levels.tail(n as usize).iter().enumerate() {
        let v = v as i32;
        let h = (bw + v * (r.h - bw) / 100).min(r.h);
        let quiet = v < 4;
        let b = Rect::new(x0 + i as i32 * pitch, r.y + (r.h - h) / 2, bw, h);
        let tint = if quiet { bg.mix(col, 12) } else { col };
        c.round_rect(b, bw / 2, tint, bg);
    }
}

/// The transient message: a pill at the bottom of `r`.
pub fn toast(c: &mut Canvas<'_>, r: Rect, m: &Metrics, d: &Data) {
    let Some((kind, s)) = &d.toast else { return };
    let th = c.th;
    let col = match kind {
        ToastKind::Info => th.surface_press,
        ToastKind::Ok => th.ok,
        ToastKind::Error => th.danger_fill,
    };
    let h = m.btn_h;
    let w = (text::measure(m.font, s) + 24).min(r.w - 2 * m.m);
    let t = Rect::new(r.cx() - w / 2, r.bottom() - h - m.m, w, h);
    c.round_rect(t, h / 2, col, th.bg);
    line(c, t.inset_xy(10, 0), s, m.font, th.text, col, Align::Center);
}

/// The time on a call's clock: "1:04".
pub fn mins_secs(secs: u32) -> alloc::string::String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_follows_the_focus() {
        assert_eq!(window(3, 5, 2), 0);
        assert_eq!(window(10, 4, 0), 0);
        assert_eq!(window(10, 4, 3), 1);
        assert_eq!(window(10, 4, 9), 6);
    }
}
