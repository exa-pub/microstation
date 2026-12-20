//! Voice call: turn indicator (half-duplex) or two level meters
//! (full-duplex), live captions, mute and hang-up.

use alloc::string::String;

use uikit::avatar::{self, Portrait};
use uikit::canvas::Canvas;
use uikit::font::{BODY, BOLD, SMALL, TITLE};
use uikit::geom::{Dirty, Rect};
use uikit::icons::{icon, Icon};
use uikit::text::{draw_para, label, measure_para, Align, Colors, Para};
use uikit::util::{clock, truncate};
use uimodel::{Action, CallEnd, CallModel, CallPhase, Caption, Speaker};

use crate::layout::{is_wide, M};
use crate::widgets::{
    button, icon_row, spinner, spinner_rect, Chrome, Env, Inp, Meter, Nav, Out, Tone, Zones,
    SPIN_MS,
};

use super::Screen;

const Z_MUTE: u16 = 1;
const Z_HANGUP: u16 = 2;
const Z_INTERRUPT: u16 = 3;

/// How long the "call ended" state stays before returning to the chat.
const ENDED_MS: u32 = 1800;

pub(crate) struct Call {
    title: String,
    /// The bot on the line.
    pub who: Portrait,
    phase: CallPhase,
    muted: bool,
    /// When the line came up (for the duration).
    t0: Option<u32>,
    /// When the call ended.
    ended: Option<u32>,
    caption: Option<Caption>,
    mic: Meter,
    spk: Meter,
    /// Ring size last drawn (to skip redraws that change nothing).
    ring: i32,
    /// Until when the state line reads "Go ahead" (a call the wake word
    /// started has come up).
    pub go: Option<u32>,
}

impl Default for Call {
    fn default() -> Self {
        Self {
            title: String::new(),
            who: Portrait::default(),
            phase: CallPhase::Connecting,
            muted: false,
            t0: None,
            ended: None,
            caption: None,
            mic: Meter::default(),
            spk: Meter::default(),
            ring: 0,
            go: None,
        }
    }
}

struct Parts {
    /// Square holding the state indicator.
    ind: Rect,
    /// State label.
    state: Rect,
    /// Hint / duration line.
    hint: Rect,
    /// Duration.
    time: Rect,
    /// Captions (or the two meters in full-duplex mode).
    cap: Rect,
    buttons: [Rect; 3],
}

impl Call {
    pub fn begin(&mut self, title: String) {
        *self = Self {
            title,
            ..Self::default()
        };
    }

    pub fn update(&mut self, m: CallModel, env: &Env, d: &mut Dirty) {
        if m.phase == self.phase && m.muted == self.muted {
            return;
        }
        if self.t0.is_none() && !matches!(m.phase, CallPhase::Connecting | CallPhase::Ended(_)) {
            self.t0 = Some(env.now);
            // (shown from the moment the line is up)
            self.go = self.go.map(|_| env.now.wrapping_add(1000));
        }
        if matches!(m.phase, CallPhase::Ended(_)) && self.ended.is_none() {
            self.ended = Some(env.now);
        }
        self.phase = m.phase;
        self.muted = m.muted;
        self.ring = self.ring_size(env);
        d.add(env.lay.body());
    }

    pub fn caption(&mut self, mut cap: Caption, env: &Env, d: &mut Dirty) {
        truncate(&mut cap.text, 600);
        self.caption = Some(cap);
        d.add(self.parts(env).cap);
    }

    pub fn level(&mut self, mic: u8, spk: u8, env: &Env, d: &mut Dirty) {
        self.mic.push(mic);
        self.spk.push(spk);
        let p = self.parts(env);
        if env.duplex {
            if self.live() {
                d.add(self.meters_rect(&p));
            }
        } else {
            let ring = self.ring_size(env);
            if ring != self.ring {
                self.ring = ring;
                d.add(p.ind);
            }
        }
    }

    fn live(&self) -> bool {
        !matches!(self.phase, CallPhase::Connecting | CallPhase::Ended(_))
    }

    /// Extra diameter of the level ring (0 = no ring).
    fn ring_size(&self, env: &Env) -> i32 {
        if env.duplex {
            return 0;
        }
        let level = match self.phase {
            CallPhase::Listening if !self.muted => self.mic.level(),
            CallPhase::Speaking => self.spk.level(),
            _ => return 0,
        } as i32;
        // Even steps keep the ring centred.
        6 + (level * 22 / 100) / 2 * 2
    }

    fn parts(&self, env: &Env) -> Parts {
        let a = env.lay.body();
        let (content, buttons) = icon_row(a, 2, &env.lay);
        if is_wide(content) {
            let side = (content.h - 52).clamp(64, 104);
            let ind = Rect::new(content.x + M + 2, content.y + 2, side, side);
            let tx = ind.right() + 12;
            let tw = content.right() - M - tx;
            let ty = ind.y + (side - 72) / 2;
            Parts {
                ind,
                state: Rect::new(tx, ty, tw, 28),
                hint: Rect::new(tx, ty + 30, tw, 18),
                time: Rect::new(tx, ty + 52, tw, 18),
                cap: Rect::new(
                    content.x + M + 2,
                    ind.bottom() + 2,
                    content.w - 2 * M - 4,
                    content.bottom() - ind.bottom() - 2,
                ),
                buttons,
            }
        } else {
            let side = (content.h / 3).clamp(48, 104);
            let ind = Rect::new(content.cx() - side / 2, content.y + 2, side, side);
            let w = content.w - 2 * M;
            let y = ind.bottom() + 2;
            Parts {
                ind,
                state: Rect::new(content.x + M, y, w, 24),
                hint: Rect::new(content.x + M, y + 24, w, 18),
                time: Rect::new(content.x + M, y + 42, w, 0),
                cap: Rect::new(content.x + M, y + 44, w, (content.bottom() - y - 44).max(0)),
                buttons,
            }
        }
    }

    fn meters_rect(&self, p: &Parts) -> Rect {
        Rect::new(p.cap.x, p.cap.y, p.cap.w, p.cap.h.min(52))
    }

    fn end_text(&self, env: &Env, e: CallEnd) -> &'static str {
        match e {
            CallEnd::Normal => env.t.call_ended,
            CallEnd::ByBot => env.t.call_end_bot,
            CallEnd::Refused => env.t.call_end_refused,
            CallEnd::Lost => env.t.call_end_lost,
            CallEnd::Limit => env.t.call_end_limit,
        }
    }

    /// The colour of the bot's character (the app draws the call waveform in it).
    fn bot_color(&self, th: &'static uikit::color::Theme) -> uikit::color::Color {
        match self.who.face(th) {
            avatar::Face::Shape(_, col) => col,
            _ => th.text,
        }
    }

    fn can_interrupt(&self, env: &Env) -> bool {
        !env.duplex && self.phase == CallPhase::Speaking
    }

    fn draw_indicator(&self, c: &mut Canvas<'_>, p: &Parts, env: &Env) {
        let th = c.th;
        let r = p.ind;
        if !c.visible(r) {
            return;
        }
        c.fill(r, th.bg);
        let ring = self.ring_size(env);
        let core = (r.w - 30).max(40);
        let (x, y) = (r.cx() - core / 2, r.cy() - core / 2);
        let isz = if core >= 56 { 48 } else { 24 };
        let glyph = |c: &mut Canvas<'_>, ic: Icon, fg, fill| {
            c.disc(x, y, core, fill, th.bg);
            icon(c, r.cx() - isz / 2, r.cy() - isz / 2, isz, ic, fg, fill);
        };
        // The bot itself, as large as fits the indicator.
        let portrait = |c: &mut Canvas<'_>| {
            let d = avatar::fit(r.w.min(r.h));
            avatar::draw(
                c,
                r.cx() - d / 2,
                r.cy() - d / 2,
                d,
                &self.who.face(th),
                th.bg,
            );
        };
        if env.duplex {
            match self.phase {
                CallPhase::Connecting => {
                    glyph(c, Icon::Call, th.text_dim, th.surface_hi);
                }
                CallPhase::Ended(_) => glyph(c, Icon::HangUp, th.text_dim, th.surface_hi),
                _ => portrait(c),
            }
            return;
        }
        match self.phase {
            CallPhase::Connecting => {
                c.disc(x, y, core, th.surface_hi, th.bg);
                spinner(c, r.cx(), r.cy(), env, th.surface_hi);
            }
            CallPhase::Listening if self.muted => {
                glyph(c, Icon::MicOff, th.text_dim, th.surface_hi)
            }
            CallPhase::Listening => {
                if ring > 0 {
                    let d = core + ring;
                    c.ring(r.cx() - d / 2, r.cy() - d / 2, d, 3, th.accent, th.bg);
                }
                glyph(c, Icon::Mic, th.on_accent, th.accent);
            }
            CallPhase::Thinking => glyph(c, Icon::More, th.text_dim, th.surface_hi),
            CallPhase::Speaking => {
                if ring > 0 {
                    let d = core + ring;
                    c.ring(
                        r.cx() - d / 2,
                        r.cy() - d / 2,
                        d,
                        3,
                        self.bot_color(th),
                        th.bg,
                    );
                }
                // The bot's turn: its own face inside a level ring of its colour.
                portrait(c);
            }
            CallPhase::Ended(_) => glyph(c, Icon::HangUp, th.text_dim, th.surface_hi),
        }
    }
}

impl Screen for Call {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        Chrome {
            keys: [("", Z_MUTE), ("", Z_INTERRUPT), ("", Z_HANGUP)],
            avatar: Some(self.who.face(env.th)),
            ..Chrome::titled(&self.title)
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        let p = self.parts(env);
        z.add(Z_MUTE, p.buttons[0]);
        z.add(Z_HANGUP, p.buttons[1]);
        if self.can_interrupt(env) {
            // The whole area above the buttons interrupts the bot.
            let a = env.lay.body();
            z.add(
                Z_INTERRUPT,
                Rect::new(a.x, a.y, a.w, p.buttons[0].y - a.y - 4),
            );
        }
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        match id {
            Z_MUTE if self.live() => {
                self.muted = !self.muted;
                self.ring = self.ring_size(env);
                d.add(env.lay.body());
                Out::act(Action::CallMute(self.muted))
            }
            Z_HANGUP => {
                if matches!(self.phase, CallPhase::Ended(_)) {
                    return Out::nav(Nav::Back);
                }
                Out::both(Action::CallHangUp, Nav::Back)
            }
            Z_INTERRUPT if self.can_interrupt(env) => Out::act(Action::CallInterrupt),
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        match inp {
            Inp::Back => self.activate(Z_HANGUP, env, d),
            Inp::Tick => {
                let p = self.parts(env);
                if let Some(t) = self.ended {
                    if env.now.wrapping_sub(t) >= ENDED_MS {
                        return Out::nav(Nav::Back);
                    }
                }
                if self
                    .go
                    .is_some_and(|t| env.now.wrapping_sub(t) < u32::MAX / 2)
                {
                    self.go = None;
                    d.add(p.state);
                }
                if self.phase == CallPhase::Connecting && !env.duplex && env.stepped(SPIN_MS) {
                    d.add(spinner_rect(p.ind.cx(), p.ind.cy()));
                }
                if let (Some(t0), true) = (self.t0, self.live()) {
                    let el = env.now.wrapping_sub(t0);
                    let before = el.saturating_sub(env.now.wrapping_sub(env.prev));
                    if env.timer_secs(el) != env.timer_secs(before) {
                        d.add(if p.time.h > 0 { p.time } else { p.hint });
                    }
                }
                Out::NONE
            }
            _ => Out::NONE,
        }
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        let t = env.t;
        let a = env.lay.body();
        let p = self.parts(env);
        // Background everywhere except the indicator, which paints itself.
        if c.visible(a) && c.clip().intersect(&p.ind) != c.clip() {
            c.fill(Rect::new(a.x, a.y, a.w, p.ind.y - a.y), th.bg);
            c.fill(Rect::new(a.x, p.ind.y, p.ind.x - a.x, p.ind.h), th.bg);
            c.fill(
                Rect::new(p.ind.right(), p.ind.y, a.right() - p.ind.right(), p.ind.h),
                th.bg,
            );
            c.fill(
                Rect::new(a.x, p.ind.bottom(), a.w, a.bottom() - p.ind.bottom()),
                th.bg,
            );
        }
        self.draw_indicator(c, &p, env);

        let (state, tint, hint) = if env.duplex {
            match self.phase {
                CallPhase::Connecting => (t.call_connecting, th.text_dim, ""),
                CallPhase::Ended(e) => (self.end_text(env, e), th.text_dim, ""),
                CallPhase::Thinking => (t.call_live, th.text, t.call_thinking),
                _ if self.muted => (t.call_live, th.text, t.call_muted),
                _ => (t.call_live, th.text, ""),
            }
        } else {
            match self.phase {
                CallPhase::Connecting => (t.call_connecting, th.text_dim, ""),
                CallPhase::Listening if self.muted => (t.call_muted, th.text_dim, ""),
                CallPhase::Listening => (t.call_listening, th.accent, t.call_listening_hint),
                CallPhase::Thinking => (t.call_thinking, th.text_dim, ""),
                CallPhase::Speaking => (
                    // (the long form does not fit the state line of a small screen)
                    if env.lay.full.w < 260 {
                        t.call_speaking_short
                    } else {
                        t.call_speaking
                    },
                    th.text,
                    t.call_interrupt,
                ),
                CallPhase::Ended(e) => (self.end_text(env, e), th.text_dim, ""),
            }
        };
        let (state, tint) = if self.go.is_some() && self.live() {
            (t.wake_go, th.accent)
        } else {
            (state, tint)
        };
        let wide = p.time.h > 0;
        let align = if wide { Align::Left } else { Align::Center };
        let font = if wide && uikit::text::measure(&TITLE, state) <= p.state.w {
            &TITLE
        } else {
            &BOLD
        };
        label(c, p.state, state, font, tint, th.bg, align);
        let dur = self
            .t0
            .filter(|_| self.live())
            .map(|t0| clock(env.timer_secs(env.now.wrapping_sub(t0))));
        if wide {
            label(c, p.hint, hint, &SMALL, th.text_dim, th.bg, align);
            if let Some(dur) = &dur {
                label(c, p.time, dur.as_str(), &SMALL, th.text_faint, th.bg, align);
            }
        } else {
            // One line: the duration, or the hint when there is something to say.
            let line = match &dur {
                Some(dur) if hint.is_empty() || env.duplex => dur.as_str(),
                _ => hint,
            };
            label(c, p.hint, line, &SMALL, th.text_dim, th.bg, align);
        }

        if env.duplex && self.live() && p.cap.h >= 44 {
            // Two labelled meters: you and the bot.
            let m = self.meters_rect(&p);
            let lw = 34;
            for (i, (who, meter, col)) in [
                (t.call_you, &self.mic, th.text),
                (t.home_bot, &self.spk, self.bot_color(th)),
            ]
            .into_iter()
            .enumerate()
            {
                let row = Rect::new(m.x, m.y + i as i32 * 26, m.w, 24);
                label(
                    c,
                    Rect::new(row.x, row.y, lw, row.h),
                    who,
                    &SMALL,
                    th.text_dim,
                    th.bg,
                    Align::Left,
                );
                let col = if i == 0 && self.muted {
                    th.text_faint
                } else {
                    col
                };
                meter.draw(
                    c,
                    Rect::new(row.x + lw + 4, row.y + 2, row.w - lw - 4, 20),
                    col,
                    th.bg,
                );
            }
        }
        let cap_area = if env.duplex && self.live() {
            Rect::new(p.cap.x, p.cap.y + 54, p.cap.w, p.cap.h - 54)
        } else {
            p.cap
        };
        if let Some(cap) = &self.caption {
            let lines = cap_area.h / BODY.line_height();
            if lines >= 1 && c.visible(cap_area) {
                // Show the tail of long captions: skip leading lines.
                let para = Para::plain(&cap.text, &BODY);
                let total = measure_para(&para, cap_area.w).lines as i32;
                let skip = (total - lines).max(0);
                let old = c.push_clip(Rect::new(
                    cap_area.x,
                    cap_area.y,
                    cap_area.w,
                    lines * BODY.line_height(),
                ));
                let fg = if cap.who == Speaker::User {
                    th.text_dim
                } else {
                    th.text
                };
                draw_para(
                    c,
                    cap_area.x,
                    cap_area.y - skip * BODY.line_height(),
                    cap_area.w,
                    &para,
                    &Colors::on(th, fg, th.bg),
                );
                c.set_clip(old);
            }
        }

        let (mic_ic, mic_tone) = if self.muted {
            (Icon::MicOff, Tone::Primary)
        } else {
            (Icon::Mic, Tone::Secondary)
        };
        button(
            c,
            p.buttons[0],
            if self.muted {
                t.call_unmute
            } else {
                t.call_mute
            },
            Some(mic_ic),
            mic_tone,
            env.held(Z_MUTE),
            th.bg,
        );
        button(
            c,
            p.buttons[1],
            t.call_hangup,
            Some(Icon::HangUp),
            Tone::Danger,
            env.held(Z_HANGUP),
            th.bg,
        );
    }

    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        if self.ended.is_some() {
            Some(250)
        } else if self.phase == CallPhase::Connecting {
            Some(SPIN_MS)
        } else {
            Some(250)
        }
    }
}
