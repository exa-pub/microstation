//! Home: the surface of the running app (screensaver), or a clock when no
//! app runs.

use core::fmt::Write;

use uikit::canvas::Canvas;
use uikit::font::{BODY, CLOCK, CODE, SMALL};
use uikit::geom::{Dirty, Rect};
use uikit::icons::Icon;
use uikit::strings::nth;
use uikit::text::{label, measure, Align};
use uikit::util::Buf;
use uimodel::{Action, HomeModel, Route, Status, TouchPhase};

use crate::layout::M;
use crate::widgets::{button, icon_row, Chrome, Env, Inp, Nav, Out, Tone, Zones, Z_GEAR};

use super::Screen;

const Z_CHATS: u16 = 1;
const Z_MAIN: u16 = 2;

/// Height of the strip at the top edge reserved for the system gesture
/// while a fullscreen app runs.
const EDGE: i32 = 14;

#[derive(Default)]
pub(crate) struct Home {
    model: HomeModel,
    /// Start of a swipe from the top edge.
    swipe: Option<i32>,
    /// Copy of the status values the clock face shows.
    time: Option<(u8, u8)>,
    date: Option<(u8, u8, u8)>,
}

impl Home {
    pub fn update(&mut self, m: HomeModel, env: &Env, d: &mut Dirty) {
        if m != self.model {
            self.model = m;
            d.add(env.lay.full);
        }
    }

    /// The status changed: repaint the clock face if it shows something else.
    pub fn status(&mut self, st: &Status, env: &Env, d: &mut Dirty) {
        if (st.time, st.date) != (self.time, self.date) {
            self.time = st.time;
            self.date = st.date;
            if self.model.app.is_none() {
                d.add(self.face(env));
            }
        }
    }

    /// The rectangle owned by the running app, if any.
    pub fn app_rect(&self, env: &Env) -> Option<Rect> {
        self.model.app.as_ref().map(|a| {
            if a.fullscreen {
                env.lay.full
            } else {
                env.lay.body()
            }
        })
    }

    fn fullscreen(&self) -> bool {
        self.model.app.as_ref().is_some_and(|a| a.fullscreen)
    }

    /// Buttons are drawn where there are no labelled keys to do the job.
    fn buttons(&self, env: &Env) -> bool {
        !env.lay.abc
    }

    fn face(&self, env: &Env) -> Rect {
        let b = env.body(true);
        if self.buttons(env) {
            icon_row(b, 1, &env.lay).0
        } else {
            b
        }
    }

    fn open_chats() -> Out {
        Out::both(Action::LoadBots, Nav::Push(Route::Bots))
    }
}

impl Screen for Home {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        let t = env.t;
        match &self.model.app {
            Some(app) => Chrome {
                bar: !app.fullscreen,
                gear: true,
                keys: [("", Z_CHATS), ("", Z_MAIN), ("", Z_GEAR)],
                ..Chrome::titled(&app.name)
            },
            None => Chrome {
                gear: true,
                keys: [
                    (t.home_chats, Z_CHATS),
                    (t.home_bot, Z_MAIN),
                    (t.settings, Z_GEAR),
                ],
                ..Chrome::titled("")
            },
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        match &self.model.app {
            Some(app) => {
                if !app.fullscreen {
                    // Tapping the status bar (left of the settings button) opens the chats.
                    let b = env.lay.bar();
                    z.add(Z_CHATS, Rect::new(b.x, b.y, b.w - 48, b.h));
                }
            }
            None => {
                if self.buttons(env) {
                    let (_, r) = icon_row(env.body(true), 1, &env.lay);
                    z.add(Z_CHATS, r[0]);
                } else {
                    z.add(Z_CHATS, self.face(env));
                }
            }
        }
    }

    fn activate(&mut self, id: u16, _env: &Env, _d: &mut Dirty) -> Out {
        match id {
            Z_CHATS => Self::open_chats(),
            Z_MAIN => Out::act(Action::OpenMainChat),
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, _d: &mut Dirty) -> Out {
        match *inp {
            Inp::Touch { phase, x, y } => {
                let Some(area) = self.app_rect(env) else {
                    return Out::NONE;
                };
                if self.fullscreen() {
                    // Swipe down from the top edge: system gesture.
                    match phase {
                        TouchPhase::Down if y < env.lay.full.y + EDGE => {
                            self.swipe = Some(y);
                            return Out::HANDLED;
                        }
                        TouchPhase::Move if self.swipe.is_some() => {
                            if y - self.swipe.unwrap_or(y) > 24 {
                                self.swipe = None;
                                return Self::open_chats();
                            }
                            return Out::HANDLED;
                        }
                        TouchPhase::Up | TouchPhase::Cancel if self.swipe.is_some() => {
                            self.swipe = None;
                            return Out::HANDLED;
                        }
                        _ => {}
                    }
                }
                if area.contains(x, y) || phase != TouchPhase::Down {
                    return Out::act(Action::AppTouch {
                        phase,
                        x: x as i16,
                        y: y as i16,
                    });
                }
                Out::NONE
            }
            _ => Out::NONE,
        }
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        if let Some(area) = self.app_rect(env) {
            // Exposed parts of the app surface are cleared; the app repaints
            // (see `Ui::app_surface`).
            c.fill(area, uikit::color::BLACK);
            return;
        }
        let t = env.t;
        let body = env.body(true);
        c.fill(body, th.bg);
        let face = self.face(env);
        let mut time: Buf<8> = Buf::new();
        let _ = match self.time {
            Some((h, m)) => write!(time, "{h}:{m:02}"),
            None => write!(time, "--:--"),
        };
        let font = if measure(&CLOCK, time.as_str()) <= face.w - 2 * M && face.h >= 120 {
            &CLOCK
        } else {
            &CODE
        };
        let mut date: Buf<64> = Buf::new();
        if let Some((wd, day, month)) = self.date {
            let _ = write!(
                date,
                "{}, {} {}",
                nth(t.weekdays, wd as usize),
                day,
                nth(t.months, month.saturating_sub(1) as usize)
            );
        }
        let mut unread: Buf<48> = Buf::new();
        if self.model.unread > 0 {
            let _ = write!(unread, "{} {}", t.home_unread, self.model.unread);
        }
        // The clock glyphs sit on a tight box: cap height plus a little air.
        let clock_h = font.x_height() + 12;
        let date_h = if date.as_str().is_empty() { 0 } else { 26 };
        let unread_h = if unread.as_str().is_empty() { 0 } else { 30 };
        let total = clock_h + date_h + unread_h;
        let mut y = face.y + (face.h - total).max(0) / 2;
        let line = Rect::new(
            face.x,
            y + (clock_h - font.line_height()) / 2,
            face.w,
            font.line_height(),
        );
        label(c, line, time.as_str(), font, th.text, th.bg, Align::Center);
        y += clock_h;
        if date_h > 0 {
            label(
                c,
                Rect::new(face.x + M, y + 4, face.w - 2 * M, 20),
                date.as_str(),
                if measure(&BODY, date.as_str()) <= face.w - 2 * M {
                    &BODY
                } else {
                    &SMALL
                },
                th.text_dim,
                th.bg,
                Align::Center,
            );
            y += date_h;
        }
        if unread_h > 0 {
            let w = (measure(&SMALL, unread.as_str()) + 24).min(face.w - 2 * M);
            let pill = Rect::new(face.cx() - w / 2, y + 6, w, 22);
            c.round_rect(pill, 11, th.accent, th.bg);
            label(
                c,
                pill.inset_xy(8, 0),
                unread.as_str(),
                &SMALL,
                th.on_accent,
                th.accent,
                Align::Center,
            );
        }
        if self.buttons(env) {
            // One obvious way in.
            let (_, r) = icon_row(body, 1, &env.lay);
            button(
                c,
                r[0],
                t.home_chats,
                Some(Icon::Chat),
                Tone::Primary,
                env.held(Z_CHATS),
                th.bg,
            );
        }
    }
}
