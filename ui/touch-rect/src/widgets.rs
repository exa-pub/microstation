//! Widgets: stateless painters (buttons, rows, status bar, spinner, meter,
//! progress, placards) and the small state machines for scrolling and lists.
//!
//! There is no retained widget tree. A screen is a pure function of its
//! state: `draw` repaints whatever intersects the canvas clip, and input
//! handlers add the rectangles they changed to the dirty set. Interactive
//! targets are published as [`Zone`]s, which gives touch hit-testing and key
//! shortcuts one common mechanism.

use alloc::vec::Vec;

use uikit::avatar::{self, Face};
use uikit::canvas::Canvas;
use uikit::color::{Color, Theme};
use uikit::font::{Font, BODY, BOLD, LABEL, MEDIUM, SMALL};
use uikit::geom::{Dirty, Rect};
use uikit::icons::{self, icon, icon_in, Icon};
use uikit::strings::Strings;
use uikit::text::{self, draw_para, label, measure, measure_para, Align, Colors, Para};
use uikit::util::Buf;
use uimodel::{Action, AudioState, CloudState, Key, Route, Status, TouchPhase, WifiLevel};

use crate::layout::{columns, title_lines, Lay, M};

/// Per-event/per-frame environment shared by all screens.
#[derive(Clone, Copy)]
pub(crate) struct Env {
    /// Current time (ms).
    pub now: u32,
    /// Time of the previous tick (ms).
    pub prev: u32,
    pub lay: Lay,
    pub t: &'static Strings,
    pub th: &'static Theme,
    /// Full-duplex audio.
    pub duplex: bool,
    /// Zone under the finger.
    pub pressed: Option<u16>,
}

impl Env {
    /// True if `id` is being pressed.
    pub fn held(&self, id: u16) -> bool {
        self.pressed == Some(id)
    }

    /// True if the animation frame of the given period advanced with this tick.
    pub fn stepped(&self, period_ms: u32) -> bool {
        self.now / period_ms != self.prev / period_ms
    }

    /// Body rectangle, optionally leaving room for the key hint strip.
    pub fn body(&self, hints: bool) -> Rect {
        if hints {
            self.lay.body_hinted()
        } else {
            self.lay.body()
        }
    }

    /// Seconds shown by a running timer.
    pub fn timer_secs(&self, ms: u32) -> u32 {
        ms / 1000
    }
}

/// Zone id of the status-bar back button.
pub(crate) const Z_BACK: u16 = 0xFFFF;
/// Zone id of the status-bar settings button.
pub(crate) const Z_GEAR: u16 = 0xFFFE;
/// First zone id of list rows (`Z_ROW + index`).
pub(crate) const Z_ROW: u16 = 0x100;

/// An interactive target.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Zone {
    pub id: u16,
    pub r: Rect,
    /// The screen handles touches here itself (scrollables: drag vs tap;
    /// hold-to-talk), instead of the generic press handling.
    pub raw: bool,
}

/// Collector for the zones of a screen.
#[derive(Default)]
pub(crate) struct Zones {
    pub v: Vec<Zone>,
}

impl Zones {
    /// A zone handled by the generic press logic. Zones scrolled out of
    /// view are published with an empty rectangle: they cannot be touched.
    pub fn add(&mut self, id: u16, r: Rect) {
        self.v.push(Zone { id, r, raw: false });
    }

    /// A zone whose touches the screen handles itself.
    pub fn add_raw(&mut self, id: u16, r: Rect) {
        self.v.push(Zone { id, r, raw: true });
    }

    pub fn get(&self, id: u16) -> Option<Zone> {
        self.v.iter().copied().find(|z| z.id == id)
    }
}

/// Raw input handed to a screen.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Inp {
    Touch { phase: TouchPhase, x: i32, y: i32 },
    Key { key: Key, down: bool },
    Tick,
    Back,
}

/// Navigation request of a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nav {
    None,
    Back,
    Push(Route),
}

/// Result of handling an input.
pub(crate) struct Out {
    pub action: Option<Action>,
    pub nav: Nav,
    /// The input was consumed (suppresses generic key handling).
    pub handled: bool,
}

impl Out {
    pub const NONE: Out = Out {
        action: None,
        nav: Nav::None,
        handled: false,
    };
    pub const HANDLED: Out = Out {
        action: None,
        nav: Nav::None,
        handled: true,
    };

    pub fn act(a: Action) -> Out {
        Out {
            action: Some(a),
            nav: Nav::None,
            handled: true,
        }
    }

    pub fn nav(n: Nav) -> Out {
        Out {
            action: None,
            nav: n,
            handled: true,
        }
    }

    pub fn both(a: Action, n: Nav) -> Out {
        Out {
            action: Some(a),
            nav: n,
            handled: true,
        }
    }
}

/// What a screen wants around its body.
pub(crate) struct Chrome<'a> {
    /// Status bar title.
    pub title: &'a str,
    /// Draw the status bar at all (false = the screen owns the whole display).
    pub bar: bool,
    /// Show a back button (the screen has somewhere to go back to by itself;
    /// the UI adds one when the navigation stack is deeper than one).
    pub back: bool,
    /// Show the settings button.
    pub gear: bool,
    /// Another button at the right end of the bar instead: icon and zone id.
    pub tool: Option<(Icon, u16)>,
    /// Labels and zone ids for keys A/B/C (empty label = unused).
    pub keys: [(&'a str, u16); 3],
    /// The bot the screen is about (drawn before the title).
    pub avatar: Option<Face<'a>>,
}

impl<'a> Chrome<'a> {
    pub fn titled(title: &'a str) -> Self {
        Chrome {
            title,
            bar: true,
            back: false,
            gear: false,
            tool: None,
            keys: [("", 0); 3],
            avatar: None,
        }
    }

    pub fn has_hints(&self) -> bool {
        self.keys.iter().any(|k| !k.0.is_empty())
    }
}

// ---------------------------------------------------------------------------
// Buttons
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Primary,
    Secondary,
    Danger,
    /// Text only (the app's low-emphasis choice, e.g. "Never").
    Quiet,
}

/// A push button: rounded rectangle with an optional icon and a label.
pub(crate) fn button(
    c: &mut Canvas<'_>,
    r: Rect,
    text: &str,
    ic: Option<Icon>,
    tone: Tone,
    held: bool,
    bg: Color,
) {
    button_in(c, r, text, ic, tone, held, bg, None);
}

/// The face in which all `labels` fit buttons of width `w` (so that the
/// buttons of one row match).
pub(crate) fn label_font<'a>(labels: impl Iterator<Item = &'a str>, w: i32) -> &'static Font {
    let mut labels = labels;
    if labels.all(|t| measure(&MEDIUM, t) <= w - 12) {
        &MEDIUM
    } else {
        &LABEL
    }
}

/// [`button`] with the label face given (`None` = the largest that fits).
#[allow(clippy::too_many_arguments)]
pub(crate) fn button_in(
    c: &mut Canvas<'_>,
    r: Rect,
    text: &str,
    ic: Option<Icon>,
    tone: Tone,
    held: bool,
    bg: Color,
    font: Option<&'static Font>,
) {
    if !c.visible(r) {
        return;
    }
    let th = c.th;
    let (fill, fg) = match (tone, held) {
        (Tone::Primary, false) => (th.primary, th.on_primary),
        (Tone::Primary, true) => (th.primary_press, th.on_primary),
        (Tone::Secondary, false) => (th.surface_hi, th.text),
        (Tone::Secondary, true) => (th.surface_press, th.text),
        (Tone::Danger, false) => (th.danger_fill, th.on_danger),
        (Tone::Danger, true) => (th.danger_press, th.on_danger),
        (Tone::Quiet, false) => (bg, th.text_dim),
        (Tone::Quiet, true) => (th.surface_hi, th.text),
    };
    // The app's buttons are pills.
    let rad = r.h / 2;
    c.round_rect(r, rad, fill, bg);
    let inner = r.w - 12;
    // Labels shrink to the compact face before they are cut.
    let font = match font {
        Some(f) => f,
        None if measure(&MEDIUM, text) <= inner - if ic.is_some() { 30 } else { 0 } => &MEDIUM,
        None => &LABEL,
    };
    let tw = measure(font, text);
    match ic {
        // An icon button drops its label rather than truncating it.
        Some(ic) if text.is_empty() || inner < 30 + tw => icon_in(c, r, 24, ic, fg, fill),
        Some(ic) => {
            let x = r.x + (r.w - (30 + tw)) / 2;
            icon(c, x, r.y + (r.h - 24) / 2, 24, ic, fg, fill);
            label(
                c,
                Rect::new(x + 30, r.y, tw, r.h),
                text,
                font,
                fg,
                fill,
                Align::Left,
            );
        }
        None => {
            label(c, r.inset_xy(4, 0), text, font, fg, fill, Align::Center);
        }
    }
}

/// Lay out `n` (≤ 3) buttons at the bottom of `area`: side by side if they
/// are wide enough, stacked otherwise. Returns the remaining content area
/// and the button rectangles.
pub(crate) fn button_row(area: Rect, n: usize, lay: &Lay) -> (Rect, [Rect; 3]) {
    let inner_w = area.w - 2 * M;
    let n32 = n as i32;
    button_rows(area, n, lay, inner_w >= n32 * 92 + (n32 - 1) * M)
}

/// [`button_row`] for buttons with these labels: stacked where side by side would cut one.
pub(crate) fn button_row_fit(area: Rect, labels: &[&str], lay: &Lay) -> (Rect, [Rect; 3]) {
    let n = labels.len();
    let row = button_row(area, n, lay);
    // (a label is cut below its width plus the button's padding, and wants some air)
    if labels
        .iter()
        .zip(&row.1)
        .all(|(l, r)| measure(&LABEL, l) + 16 <= r.w)
    {
        row
    } else {
        button_rows(area, n, lay, false)
    }
}

fn button_rows(area: Rect, n: usize, lay: &Lay, side: bool) -> (Rect, [Rect; 3]) {
    let mut out = [Rect::EMPTY; 3];
    if n == 0 {
        return (area, out);
    }
    let h = lay.button_h();
    let n32 = n as i32;
    let inner = Rect::new(area.x + M, area.y, area.w - 2 * M, area.h);
    if side {
        let row = Rect::new(inner.x, area.bottom() - h - M, inner.w, h);
        for (i, o) in out.iter_mut().enumerate().take(n) {
            *o = columns(row, n32, M, i as i32);
        }
        (Rect::new(area.x, area.y, area.w, area.h - h - 2 * M), out)
    } else {
        let gap = 6;
        let total = n32 * h + (n32 - 1) * gap;
        let top = area.bottom() - total - M;
        for (i, o) in out.iter_mut().enumerate().take(n) {
            *o = Rect::new(inner.x, top + i as i32 * (h + gap), inner.w, h);
        }
        (Rect::new(area.x, area.y, area.w, top - M - area.y), out)
    }
}

/// Like [`button_row`], but always side by side: for buttons that carry an
/// icon and can drop their label on narrow screens.
pub(crate) fn icon_row(area: Rect, n: usize, lay: &Lay) -> (Rect, [Rect; 3]) {
    let mut out = [Rect::EMPTY; 3];
    let h = lay.button_h();
    let row = Rect::new(area.x + M, area.bottom() - h - M, area.w - 2 * M, h);
    for (i, o) in out.iter_mut().enumerate().take(n) {
        *o = columns(row, n as i32, M, i as i32);
    }
    (Rect::new(area.x, area.y, area.w, area.h - h - 2 * M), out)
}

// ---------------------------------------------------------------------------
// Activity indicators
// ---------------------------------------------------------------------------

/// Bounding box of a spinner centred at (`cx`, `cy`).
pub(crate) fn spinner_rect(cx: i32, cy: i32) -> Rect {
    Rect::new(cx - 13, cy - 13, 26, 26)
}

/// Animation period of the spinner in ms per step.
pub(crate) const SPIN_MS: u32 = 80;

/// Eight fading dots.
pub(crate) fn spinner(c: &mut Canvas<'_>, cx: i32, cy: i32, env: &Env, bg: Color) {
    let r = spinner_rect(cx, cy);
    if !c.visible(r) {
        return;
    }
    let th = c.th;
    const POS: [(i32, i32); 8] = [
        (0, -10),
        (7, -7),
        (10, 0),
        (7, 7),
        (0, 10),
        (-7, 7),
        (-10, 0),
        (-7, -7),
    ];
    const FADE: [u32; 8] = [32, 23, 16, 10, 5, 2, 0, 0];
    let frame = (env.now / SPIN_MS) as usize;
    for (i, (dx, dy)) in POS.iter().enumerate() {
        let age = (frame + 8 - i) % 8;
        let col = th.surface_hi.mix(th.accent, FADE[age]);
        c.disc(cx + dx - 3, cy + dy - 3, 5, col, bg);
    }
}

/// Recent audio levels, drawn as a scrolling bar graph.
#[derive(Debug, Clone)]
pub(crate) struct Meter {
    hist: [u8; Meter::N],
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            hist: [0; Meter::N],
        }
    }
}

impl Meter {
    const N: usize = 32;

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Latest level 0 ..= 100.
    pub fn level(&self) -> u8 {
        self.hist[Self::N - 1]
    }

    /// Record a level. The picture changes with every one.
    pub fn push(&mut self, level: u8) {
        self.hist.copy_within(1.., 0);
        self.hist[Self::N - 1] = level.min(100);
    }

    pub fn draw(&self, c: &mut Canvas<'_>, r: Rect, col: Color, bg: Color) {
        if !c.visible(r) {
            return;
        }
        c.fill(r, bg);
        // The app's call waveform: thin rounded bars that shrink to dots
        // when it is quiet.
        let n = ((r.w + 3) / 6).clamp(1, Self::N as i32);
        let x0 = r.x + (r.w - (n * 6 - 3)) / 2;
        for i in 0..n {
            let v = self.hist[Self::N - n as usize + i as usize] as i32;
            let h = (3 + v * (r.h - 3) / 100).min(r.h);
            let quiet = v < 4;
            let b = Rect::new(x0 + i * 6, r.y + (r.h - h) / 2, 3, h);
            let tint = if quiet { bg.mix(col, 12) } else { col };
            c.round_rect(b, 1, tint, bg);
        }
    }
}

/// Progress bar. `pct = None` is indeterminate (a sliding segment).
pub(crate) fn progress(c: &mut Canvas<'_>, r: Rect, pct: Option<u8>, env: &Env, bg: Color) {
    if !c.visible(r) {
        return;
    }
    let th = c.th;
    let rad = r.h / 2;
    c.round_rect(r, rad, th.surface_hi, bg);
    match pct {
        Some(p) => {
            let w = (r.w * p.min(100) as i32 / 100).max(if p > 0 { r.h } else { 0 });
            if w > 0 {
                c.round_rect(Rect::new(r.x, r.y, w, r.h), rad, th.accent, th.surface_hi);
            }
        }
        None => {
            let seg = r.w / 3;
            let span = r.w + seg;
            // Quantised to the 40 ms animation step the screens invalidate on.
            let pos = (env.now / 40 * 10 % span as u32) as i32 - seg;
            let x0 = (r.x + pos).max(r.x);
            let x1 = (r.x + pos + seg).min(r.right());
            if x1 > x0 {
                c.fill(Rect::new(x0, r.y, x1 - x0, r.h), th.accent);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Status bar and key hints
// ---------------------------------------------------------------------------

/// From this bar width on the title stays beside the remote-activity
/// banner (up to 30 % of the bar); narrower bars show the banner alone.
const BANNER_KEEPS_TITLE: i32 = 260;

/// Touch target of the back button.
pub(crate) fn bar_back_rect(lay: &Lay) -> Rect {
    let b = lay.bar();
    Rect::new(b.x, b.y, 48.min(b.w / 4), b.h + 8)
}

/// Touch target of the settings button.
pub(crate) fn bar_gear_rect(lay: &Lay) -> Rect {
    let b = lay.bar();
    Rect::new(b.right() - 44, b.y, 44, b.h + 8)
}

/// The status bar: optional back button and title on the left; activity
/// indicators, connectivity, battery, clock and the optional settings button
/// on the right. Items are dropped by priority when the bar is narrow.
///
/// With a `banner` (what the bot is doing on the station right now: icon
/// and text) the strip between the title and the right-hand button shows
/// that instead of the clock and the connectivity cluster; a bar too
/// narrow for both drops the title as well. Nothing outside the bar is
/// ever painted for it.
///
/// `wake`: the wake-word detector is listening (a small ear). `chip`:
/// progress of a firmware download ("43 %" beside a download arrow; empty
/// = none), dropped like the other items when the bar is narrow.
#[allow(clippy::too_many_arguments)]
pub(crate) fn status_bar(
    c: &mut Canvas<'_>,
    env: &Env,
    st: &Status,
    ch: &Chrome<'_>,
    back: bool,
    remote: bool,
    banner: Option<(Icon, &str)>,
    wake: bool,
    chip: &str,
) {
    let bar = env.lay.bar();
    if !c.visible(bar) {
        return;
    }
    let th = c.th;
    let bg = th.bg;
    c.fill(bar, bg);
    let cy = bar.y + bar.h / 2;
    let mut left = bar.x + 10;
    if back {
        let held = env.held(Z_BACK);
        icon(
            c,
            bar.x + 6,
            cy - 12,
            24,
            Icon::Back,
            if held { th.accent } else { th.text },
            bg,
        );
        left = bar.x + 36;
    }
    // A narrow bar gives everything left of the buttons to the banner.
    let titled = banner.is_none() || bar.w >= BANNER_KEEPS_TITLE;
    if let (Some(face), true) = (&ch.avatar, titled) {
        let d = if bar.h >= 26 { 24 } else { 16 };
        avatar::draw(c, left, cy - d / 2, d, face, bg);
        left += d + 7;
    }
    let mut right = bar.right() - 8;
    let tool = if ch.gear {
        Some((Icon::Settings, Z_GEAR))
    } else {
        ch.tool
    };
    if let Some((ic, id)) = tool {
        let held = env.held(id);
        icon(
            c,
            right - 24,
            cy - 12,
            24,
            ic,
            if held { th.accent } else { th.text_dim },
            bg,
        );
        right -= 32;
    }

    if let Some((ic, text)) = banner {
        // The microphone / speaker indicator stays: it is the one the
        // user must always be able to see.
        if st.audio != AudioState::Idle {
            right -= 16;
            let (aic, col) = match st.audio {
                AudioState::Recording => (Icon::Mic, th.danger),
                _ => (Icon::Speaker, th.accent),
            };
            icon(c, right, cy - 8, 16, aic, col, bg);
            right -= 7;
        }
        let h = cy * 2 - bar.y * 2;
        if !ch.title.is_empty() && titled {
            let w = measure(&MEDIUM, ch.title).min(bar.w * 3 / 10);
            label(
                c,
                Rect::new(left, bar.y, w, h),
                ch.title,
                &MEDIUM,
                th.text,
                bg,
                Align::Left,
            );
            left += w + 8;
        }
        if right - left < 48 {
            return;
        }
        // In a chip.
        let chip = Rect::new(left, cy - 11, right - left, 22).intersect(&bar);
        let fill = th.surface_hi;
        let pad = 7;
        c.round_rect(chip, chip.h / 2, fill, bg);
        icon(c, chip.x + pad, cy - 8, 16, ic, th.accent, fill);
        label(
            c,
            Rect::new(chip.x + pad + 21, chip.y, chip.w - 2 * pad - 21, chip.h),
            text,
            &SMALL,
            th.text,
            fill,
            Align::Left,
        );
        return;
    }

    // Right cluster, chosen by priority within the width left of the title.
    let mut time: Buf<8> = Buf::new();
    if let Some((h, m)) = st.time {
        use core::fmt::Write;
        let _ = write!(time, "{h}:{m:02}");
    }
    let time_w = measure(&BODY, time.as_str());
    // Narrow bars give the title what it needs, up to 70 % of the width
    // (the clock goes first).
    let title_min = if ch.title.is_empty() {
        0
    } else if bar.w < 260 {
        (measure(&MEDIUM, ch.title) + 8).min(bar.w * 7 / 10)
    } else {
        72
    };
    let mut budget = right - left - title_min;
    let mut take = |w: i32, want: bool| -> bool {
        if want && budget >= w + 7 {
            budget -= w + 7;
            true
        } else {
            false
        }
    };
    let cloud_bad = matches!(st.cloud, CloudState::Offline | CloudState::Connecting);
    let show_audio = take(16, st.audio != AudioState::Idle);
    let show_wifi = take(icons::BARS_W, true);
    let show_wake = take(16, wake);
    let show_cloud_bad = take(16, cloud_bad);
    let show_remote = take(16, remote);
    let chip_w = measure(&SMALL, chip) + 19;
    let show_chip = take(chip_w, !chip.is_empty());
    let show_time = take(time_w, st.time.is_some());
    let show_batt = take(icons::BATTERY_W, st.battery.is_some());

    if show_time {
        right -= time_w;
        text::draw_str(
            c,
            &BODY,
            right,
            cy - BODY.line_height() / 2,
            time.as_str(),
            th.text,
            bg,
        );
        right -= 7;
    }
    if show_batt {
        right -= icons::BATTERY_W;
        icons::battery(
            c,
            right,
            cy - icons::BATTERY_H / 2,
            st.battery.unwrap_or(0),
            st.charging,
            bg,
        );
        right -= 7;
    }
    if show_wifi {
        right -= icons::BARS_W;
        match st.wifi {
            WifiLevel::Bars(n) => icons::signal_bars(
                c,
                right,
                cy - icons::BARS_H / 2,
                n.min(4),
                th.text,
                th.text_faint,
            ),
            WifiLevel::Connecting => {
                icons::signal_bars(c, right, cy - icons::BARS_H / 2, 0, th.text, th.text_faint)
            }
            WifiLevel::Off => icon(c, right + 1, cy - 8, 16, Icon::WifiOff, th.text_faint, bg),
        }
        right -= 7;
    }
    if show_wake {
        right -= 16;
        icon(c, right, cy - 8, 16, Icon::Hearing, th.text_dim, bg);
        right -= 7;
    }
    if show_cloud_bad {
        right -= 16;
        let (ic, col) = match st.cloud {
            CloudState::Offline => (Icon::CloudOff, th.danger),
            CloudState::Connecting => (Icon::Sync, th.warn),
            _ => (Icon::Cloud, th.text_dim),
        };
        icon(c, right, cy - 8, 16, ic, col, bg);
        right -= 7;
    }
    if show_remote {
        right -= 16;
        icon(c, right, cy - 8, 16, Icon::Terminal, th.accent, bg);
        right -= 7;
    }
    if show_audio {
        right -= 16;
        let (ic, col) = match st.audio {
            AudioState::Recording => (Icon::Mic, th.danger),
            _ => (Icon::Speaker, th.accent),
        };
        icon(c, right, cy - 8, 16, ic, col, bg);
        right -= 7;
    }
    if show_chip {
        right -= chip_w;
        icon(c, right, cy - 8, 16, Icon::Download, th.accent, bg);
        let y = cy - SMALL.line_height() / 2;
        text::draw_str(c, &SMALL, right + 19, y, chip, th.text, bg);
        right -= 7;
    }
    if !ch.title.is_empty() && right - left > 20 {
        label(
            c,
            Rect::new(left, bar.y, right - left, cy * 2 - bar.y * 2),
            ch.title,
            &MEDIUM,
            th.text,
            bg,
            Align::Left,
        );
    }
}

/// Hint labels above the keys A/B/C.
pub(crate) fn key_hints(c: &mut Canvas<'_>, env: &Env, keys: &[(&str, u16); 3]) {
    let r = env.lay.hints();
    if r.is_empty() || !c.visible(r) {
        return;
    }
    let th = c.th;
    c.fill(r, th.bg);
    let cell = r.w / 3;
    for (i, (text, id)) in keys.iter().enumerate() {
        if text.is_empty() {
            continue;
        }
        let cx = env.lay.key_x(i as i32);
        let held = env.held(*id);
        let col = if held { th.accent } else { th.text_dim };
        label(
            c,
            Rect::new(cx - cell / 2 + 4, r.y, cell - 8, r.h - 4),
            text,
            &SMALL,
            col,
            th.bg,
            Align::Center,
        );
        c.round_rect(
            Rect::new(cx - 10, r.bottom() - 3, 20, 2),
            1,
            if held { th.accent } else { th.text_faint },
            th.bg,
        );
    }
}

// ---------------------------------------------------------------------------
// Placards (empty / error / progress states)
// ---------------------------------------------------------------------------

pub(crate) struct Placard<'a> {
    pub icon: Option<(Icon, Color)>,
    pub spinner: bool,
    pub title: &'a str,
    pub text: &'a str,
}

/// Centre of the placard's spinner for a given area (for invalidation).
pub(crate) fn placard_spinner(area: Rect, p: &Placard<'_>) -> Rect {
    let (y, _) = placard_metrics(area, p);
    spinner_rect(area.cx(), y + 13)
}

fn placard_metrics(area: Rect, p: &Placard<'_>) -> (i32, i32) {
    let w = area.w - 2 * M - 8;
    let title_h = if p.title.is_empty() {
        0
    } else {
        measure_para(
            &Para::plain(p.title, &BOLD)
                .lines(title_lines(area.w))
                .align(Align::Center),
            w,
        )
        .h
    };
    let text_h = if p.text.is_empty() {
        0
    } else {
        4 + measure_para(
            &Para::plain(p.text, &SMALL).lines(3).align(Align::Center),
            w,
        )
        .h
    };
    // The icon shrinks, then goes, before any text is clipped.
    let mut icon_h = if p.spinner {
        26 + 10
    } else if p.icon.is_some() {
        if area.h >= 150 && area.w >= 150 {
            48 + 8
        } else {
            24 + 6
        }
    } else {
        0
    };
    if !p.spinner && icon_h > 40 && icon_h + title_h + text_h > area.h {
        icon_h = 24 + 6;
    }
    if !p.spinner && icon_h + title_h + text_h > area.h {
        icon_h = 0;
    }
    let total = icon_h + title_h + text_h;
    (area.y + (area.h - total).max(0) / 2, icon_h)
}

/// Icon (or spinner), title and explanatory text, centred in `area`.
pub(crate) fn placard(c: &mut Canvas<'_>, area: Rect, p: &Placard<'_>, env: &Env) {
    if !c.visible(area) {
        return;
    }
    let th = c.th;
    let w = area.w - 2 * M - 8;
    let x = area.x + (area.w - w) / 2;
    let (mut y, icon_h) = placard_metrics(area, p);
    let old = c.push_clip(area);
    if p.spinner {
        spinner(c, area.cx(), y + 13, env, th.bg);
    } else if let (Some((ic, tint)), true) = (p.icon, icon_h > 0) {
        let size = if icon_h > 40 { 48 } else { 24 };
        icon(c, area.cx() - size / 2, y, size, ic, tint, th.bg);
    }
    y += icon_h;
    if !p.title.is_empty() {
        let m = draw_para(
            c,
            x,
            y,
            w,
            &Para::plain(p.title, &BOLD)
                .lines(title_lines(area.w))
                .align(Align::Center),
            &Colors::on(th, th.text, th.bg),
        );
        y += m.h;
    }
    if !p.text.is_empty() {
        draw_para(
            c,
            x,
            y + 4,
            w,
            &Para::plain(p.text, &SMALL).lines(3).align(Align::Center),
            &Colors::on(th, th.text_dim, th.bg),
        );
    }
    c.set_clip(old);
}

/// A placard for "label: value" statements — icon, the small label, then
/// the value in bold ("Signed in as" / the account). Same metrics as
/// [`placard`].
pub(crate) fn placard_labeled(
    c: &mut Canvas<'_>,
    area: Rect,
    ic: (Icon, Color),
    name: &str,
    value: &str,
) {
    if !c.visible(area) {
        return;
    }
    let th = c.th;
    let w = area.w - 2 * M - 8;
    let x = area.x + (area.w - w) / 2;
    let p = Placard {
        icon: Some(ic),
        spinner: false,
        title: value,
        text: name,
    };
    let (mut y, icon_h) = placard_metrics(area, &p);
    let old = c.push_clip(area);
    if icon_h > 0 {
        let size = if icon_h > 40 { 48 } else { 24 };
        icon(c, area.cx() - size / 2, y, size, ic.0, ic.1, th.bg);
    }
    y += icon_h;
    if !name.is_empty() {
        let m = draw_para(
            c,
            x,
            y,
            w,
            &Para::plain(name, &SMALL).lines(3).align(Align::Center),
            &Colors::on(th, th.text_dim, th.bg),
        );
        y += m.h + 4;
    }
    draw_para(
        c,
        x,
        y,
        w,
        &Para::plain(value, &BOLD).lines(2).align(Align::Center),
        &Colors::on(th, th.text, th.bg),
    );
    c.set_clip(old);
}

// ---------------------------------------------------------------------------
// Scrolling
// ---------------------------------------------------------------------------

/// Finger travel (px) that turns a touch into a drag.
const SLOP: i32 = 8;
/// Pull distance (px) that triggers a refresh on release.
const PULL_TRIGGER: i32 = 44;

#[derive(Debug, Clone, Copy)]
struct Drag {
    y0: i32,
    off0: i32,
    last_y: i32,
    last_t: u32,
    v: i32,
    moved: bool,
}

/// What a touch did to a scroller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrollEv {
    None,
    /// Finger went down (not a drag yet).
    Press(i32, i32),
    /// The offset or pull distance changed, or a press turned into a drag.
    Moved,
    /// Finger lifted without dragging.
    Tap(i32, i32),
    /// Pulled past the threshold and released.
    Refresh,
    /// Lifted after a drag / cancelled.
    End,
}

/// Vertical scroll position with drag, kinetic fling and pull-to-refresh.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scroll {
    /// Pixels scrolled from the top.
    pub off: i32,
    /// Maximum offset (content height − view height).
    pub max: i32,
    /// Overscroll at the top while pulling (px).
    pub pull: i32,
    vel: i32,
    drag: Option<Drag>,
}

impl Scroll {
    pub fn set_extent(&mut self, content: i32, view: i32) {
        self.max = (content - view).max(0);
        self.off = self.off.clamp(0, self.max);
    }

    pub fn at_end(&self) -> bool {
        self.off >= self.max - 2
    }

    pub fn jump_to_end(&mut self) {
        self.off = self.max;
        self.vel = 0;
    }

    /// Needs ticks (fling or pull spring-back in progress).
    pub fn animating(&self) -> bool {
        self.vel != 0 || (self.pull > 0 && self.drag.is_none())
    }

    pub fn pull_armed(&self) -> bool {
        self.pull >= PULL_TRIGGER
    }

    pub fn touch(
        &mut self,
        phase: TouchPhase,
        x: i32,
        y: i32,
        now: u32,
        can_pull: bool,
    ) -> ScrollEv {
        match phase {
            TouchPhase::Down => {
                self.vel = 0;
                self.drag = Some(Drag {
                    y0: y,
                    off0: self.off,
                    last_y: y,
                    last_t: now,
                    v: 0,
                    moved: false,
                });
                ScrollEv::Press(x, y)
            }
            TouchPhase::Move => {
                let Some(d) = self.drag.as_mut() else {
                    return ScrollEv::None;
                };
                let dy = y - d.y0;
                if !d.moved {
                    if dy.abs() < SLOP {
                        return ScrollEv::None;
                    }
                    d.moved = true;
                    // Start from here so the content does not jump by the slop.
                    d.y0 = y;
                    d.last_y = y;
                    d.last_t = now;
                    return ScrollEv::Moved;
                }
                let dt = now.wrapping_sub(d.last_t);
                if dt > 0 {
                    let inst = (y - d.last_y) * 1000 / dt.min(200) as i32;
                    d.v = (d.v + inst) / 2;
                    d.last_y = y;
                    d.last_t = now;
                }
                let want = d.off0 - dy;
                let (old_off, old_pull) = (self.off, self.pull);
                self.off = want.clamp(0, self.max);
                self.pull = if can_pull && want < 0 {
                    (-want / 2).min(64)
                } else {
                    0
                };
                if self.off != old_off || self.pull != old_pull {
                    ScrollEv::Moved
                } else {
                    ScrollEv::None
                }
            }
            TouchPhase::Up | TouchPhase::Cancel => {
                let Some(d) = self.drag.take() else {
                    return ScrollEv::None;
                };
                if !d.moved {
                    return if phase == TouchPhase::Up {
                        ScrollEv::Tap(x, y)
                    } else {
                        ScrollEv::End
                    };
                }
                if self.pull_armed() && phase == TouchPhase::Up {
                    return ScrollEv::Refresh;
                }
                // A finger that rested before lifting does not fling.
                if now.wrapping_sub(d.last_t) < 120 && d.v.abs() > 80 && self.pull == 0 {
                    self.vel = (-d.v).clamp(-2500, 2500);
                }
                ScrollEv::End
            }
        }
    }

    /// Advance animations. Returns true if something moved.
    pub fn tick(&mut self, env: &Env) -> bool {
        let dt = env.now.wrapping_sub(env.prev).min(100) as i32;
        let mut changed = false;
        if self.pull > 0 && self.drag.is_none() {
            self.pull = (self.pull - (self.pull * dt / 60 + 3)).max(0);
            changed = true;
        }
        if self.vel != 0 {
            let old = self.off;
            self.off = (self.off + self.vel * dt / 1000).clamp(0, self.max);
            let decay = self.vel * dt / 320;
            self.vel -= if decay == 0 { self.vel.signum() } else { decay };
            if self.vel.abs() < 40 || self.off == 0 || self.off == self.max {
                self.vel = 0;
            }
            changed |= self.off != old;
        }
        changed
    }
}

// ---------------------------------------------------------------------------
// Lists
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListEv {
    None,
    Tap(usize, i32),
    Refresh,
}

/// A scrolling list of equal-height rows.
#[derive(Debug, Clone, Default)]
pub(crate) struct List {
    pub scroll: Scroll,
    press: Option<usize>,
}

impl List {
    /// The effective offset for `n` rows in `view` (the stored offset may
    /// be stale after the list shrank; drawing must not depend on that).
    fn off(&self, view: Rect, n: usize, row_h: i32) -> i32 {
        self.scroll.off.clamp(0, (n as i32 * row_h - view.h).max(0))
    }

    fn row_at(&self, view: Rect, n: usize, row_h: i32, y: i32) -> Option<usize> {
        let rel = y - view.y - self.scroll.pull + self.off(view, n, row_h);
        if rel < 0 || y < view.y || y >= view.bottom() {
            return None;
        }
        let i = (rel / row_h) as usize;
        (i < n).then_some(i)
    }

    pub fn row_rect(&self, view: Rect, n: usize, row_h: i32, i: usize) -> Rect {
        Rect::new(
            view.x,
            view.y + self.scroll.pull + i as i32 * row_h - self.off(view, n, row_h),
            view.w,
            row_h,
        )
    }

    /// Publish the rows as scroll zones.
    pub fn zones(&self, view: Rect, n: usize, row_h: i32, z: &mut Zones) {
        for i in 0..n {
            z.add_raw(
                Z_ROW + i as u16,
                self.row_rect(view, n, row_h, i).intersect(&view),
            );
        }
    }

    pub fn animating(&self) -> bool {
        self.scroll.animating()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn input(
        &mut self,
        inp: &Inp,
        view: Rect,
        n: usize,
        row_h: i32,
        can_pull: bool,
        env: &Env,
        dirty: &mut Dirty,
    ) -> ListEv {
        self.scroll.set_extent(n as i32 * row_h, view.h);
        match *inp {
            Inp::Touch { phase, x, y } => {
                if phase == TouchPhase::Down && !view.contains(x, y) {
                    return ListEv::None;
                }
                match self.scroll.touch(phase, x, y, env.now, can_pull) {
                    ScrollEv::Press(_, py) => {
                        if let Some(i) = self.press.take() {
                            dirty.add(self.row_rect(view, n, row_h, i).intersect(&view));
                        }
                        self.press = self.row_at(view, n, row_h, py);
                        if let Some(i) = self.press {
                            dirty.add(self.row_rect(view, n, row_h, i).intersect(&view));
                        }
                    }
                    ScrollEv::Moved => {
                        self.press = None;
                        dirty.add(view);
                    }
                    ScrollEv::Tap(tx, ty) => {
                        if let Some(i) = self.press.take() {
                            dirty.add(self.row_rect(view, n, row_h, i).intersect(&view));
                        }
                        if let Some(i) = self.row_at(view, n, row_h, ty) {
                            return ListEv::Tap(i, tx);
                        }
                    }
                    ScrollEv::Refresh => return ListEv::Refresh,
                    ScrollEv::End => {
                        if let Some(i) = self.press.take() {
                            dirty.add(self.row_rect(view, n, row_h, i).intersect(&view));
                        }
                    }
                    ScrollEv::None => {}
                }
            }
            Inp::Tick if self.scroll.animating() && self.scroll.tick(env) => dirty.add(view),
            _ => {}
        }
        ListEv::None
    }

    /// Draw the visible rows. The caller has already filled the background.
    pub fn draw(
        &self,
        c: &mut Canvas<'_>,
        view: Rect,
        n: usize,
        row_h: i32,
        env: &Env,
        mut row: impl FnMut(&mut Canvas<'_>, usize, Rect, bool),
    ) {
        if !c.visible(view) {
            return;
        }
        let th = c.th;
        let old = c.push_clip(view);
        let clip = c.clip();
        if self.scroll.pull > 0 {
            let gap = Rect::new(view.x, view.y, view.w, self.scroll.pull);
            let armed = self.scroll.pull_armed();
            let text = if armed {
                env.t.release_to_refresh
            } else {
                env.t.pull_to_refresh
            };
            let col = if armed { th.accent } else { th.text_faint };
            if gap.h >= 18 {
                label(
                    c,
                    Rect::new(gap.x, gap.bottom() - 20, gap.w, 16),
                    text,
                    &SMALL,
                    col,
                    th.bg,
                    Align::Center,
                );
            }
        }
        let off = self.off(view, n, row_h);
        let max = (n as i32 * row_h - view.h).max(0);
        let first = ((clip.y - view.y - self.scroll.pull + off) / row_h).max(0) as usize;
        for i in first..n {
            let r = self.row_rect(view, n, row_h, i);
            if r.y >= clip.bottom() {
                break;
            }
            let held = self.press == Some(i) || env.held(Z_ROW + i as u16);
            if held {
                // The app's selected row: a rounded fill inset from the edges.
                c.round_rect(row_fill(r), 12, th.surface_hi, th.bg);
            }
            row(c, i, r, held);
        }
        if max > 0 {
            let total = n as i32 * row_h;
            let h = (view.h * view.h / total).max(16);
            let y = view.y + (view.h - h) * off / max;
            c.round_rect(
                Rect::new(view.right() - 4, y, 3, h),
                1,
                th.surface_press,
                th.bg,
            );
        }
        c.set_clip(old);
    }
}

/// The rounded highlight of a pressed row.
fn row_fill(r: Rect) -> Rect {
    Rect::new(r.x + 4, r.y + 1, r.w - 8, r.h - 2)
}

/// What leads a list row.
pub(crate) enum Lead<'a> {
    None,
    Icon(Icon, Color),
    /// Initial on a coloured disc: name and `0xRRGGBB` (0 = derived).
    Bot(Face<'a>),
    /// A bot that is working: three dots in its colour instead of the face.
    Busy(Color),
    Bars(u8),
}

/// Content of a standard list row.
pub(crate) struct Row<'a> {
    pub lead: Lead<'a>,
    pub title: &'a str,
    pub bold: bool,
    pub sub: &'a str,
    pub sub_tint: Option<Color>,
    /// Small text in the top right corner (age).
    pub right: &'a str,
    /// Unread marker (0 = none; any other value draws the dot).
    pub badge: u16,
    /// Value text before the trailing icon.
    pub value: &'a str,
    pub trail: Option<(Icon, Color)>,
}

impl<'a> Row<'a> {
    pub fn new(title: &'a str) -> Self {
        Row {
            lead: Lead::None,
            title,
            bold: false,
            sub: "",
            sub_tint: None,
            right: "",
            badge: 0,
            value: "",
            trail: None,
        }
    }
}

/// Paint a standard list row.
pub(crate) fn row(c: &mut Canvas<'_>, r: Rect, row: &Row<'_>, held: bool) {
    let th = c.th;
    let bg = if held { th.surface_hi } else { th.bg };
    let mut x = r.x + 12;
    match row.lead {
        Lead::None => {}
        Lead::Icon(ic, tint) => {
            icon(c, x, r.cy() - 12, 24, ic, tint, bg);
            x += 36;
        }
        Lead::Bot(face) => {
            avatar::draw(c, x - 2, r.cy() - 16, 32, &face, bg);
            x += 40;
        }
        Lead::Busy(col) => {
            for i in 0..3 {
                c.disc(x + 2 + i * 10, r.cy() - 3, 7, col, bg);
            }
            x += 40;
        }
        Lead::Bars(n) => {
            icons::signal_bars(
                c,
                x + 2,
                r.cy() - icons::BARS_H / 2,
                n.min(4),
                th.text,
                th.text_faint,
            );
            x += 34;
        }
    }
    let mut right = r.right() - 12;
    if let Some((ic, tint)) = row.trail {
        right -= 24;
        icon(c, right, r.cy() - 12, 24, ic, tint, bg);
        right -= 4;
    }
    let two = !row.sub.is_empty();
    let (ty, sy) = if two {
        (r.cy() - 19, r.cy() + 2)
    } else {
        (r.cy() - 10, 0)
    };
    let mut title_right = right;
    let mut sub_right = right;
    if !row.value.is_empty() {
        // The title keeps its room; the value gets the rest (at least a third).
        let room = right - x;
        let font = if row.bold { &MEDIUM } else { &BODY };
        let max = (room - measure(font, row.title) - 10).max(room / 3);
        let w = measure(&BODY, row.value).min(max);
        label(
            c,
            Rect::new(right - w, r.y, w, r.h),
            row.value,
            &BODY,
            th.text_dim,
            bg,
            Align::Right,
        );
        title_right = right - w - 8;
        sub_right = title_right;
    }
    if !row.right.is_empty() {
        let w = measure(&SMALL, row.right);
        text::draw_str(c, &SMALL, right - w, ty + 3, row.right, th.text_faint, bg);
        title_right = title_right.min(right - w - 8);
    }
    if row.badge > 0 {
        // Unread: a plain dot, no count (as in the app).
        // Beside a right-hand note it moves down to the second line.
        let beside = two && !row.right.is_empty();
        let dy = if beside { sy + 5 } else { r.cy() - 4 };
        let dot = Rect::new(right - 8, dy, 8, 8);
        c.disc(dot.x, dot.y, 8, th.dot, bg);
        if !beside {
            title_right = title_right.min(dot.x - 10);
        }
        sub_right = sub_right.min(dot.x - 10);
    }
    let font = if row.bold { &MEDIUM } else { &BODY };
    label(
        c,
        Rect::new(x, ty, title_right - x, 20),
        row.title,
        font,
        th.text,
        bg,
        Align::Left,
    );
    if two {
        label(
            c,
            Rect::new(x, sy, sub_right - x, 16),
            row.sub,
            &SMALL,
            row.sub_tint.unwrap_or(th.text_dim),
            bg,
            Align::Left,
        );
    }
}

/// A transient message pill.
pub(crate) fn toast_rect(lay: &Lay, text: &str) -> Rect {
    let w = lay.safe.w - 2 * M;
    let lines = measure_para(&Para::plain(text, &SMALL).lines(2), w - 46)
        .lines
        .max(1) as i32;
    let y = if lay.safe.h < 220 {
        lay.safe.y + 2
    } else {
        lay.bar().bottom() + 4
    };
    Rect::new(lay.safe.x + M, y, w, 14 + lines * 16)
}

pub(crate) fn toast(c: &mut Canvas<'_>, r: Rect, ic: Icon, tint: Color, text: &str) {
    if !c.visible(r) {
        return;
    }
    let th = c.th;
    let fill = th.surface_hi;
    c.round_rect(r, 10, fill, th.bg);
    icon(c, r.x + 10, r.cy() - 12, 24, ic, tint, fill);
    draw_para(
        c,
        r.x + 40,
        r.y + 7,
        r.w - 46,
        &Para::plain(text, &SMALL).lines(2),
        &Colors::on(th, th.text, fill),
    );
}
