//! Home: the surface of the running app (screensaver), or a clock when no
//! app runs. Without labelled keys a dock below does the keys' work: the chats
//! and the main bot (the settings are in the status bar).

use core::fmt::Write;

use uikit::canvas::Canvas;
use uikit::font::{BODY, CLOCK, CODE, SMALL};
use uikit::geom::{Dirty, Rect};
use uikit::icons::Icon;
use uikit::strings::nth;
use uikit::text::{label, measure, Align};
use uikit::util::Buf;
use uimodel::{Action, HomeModel, Route, Status, TouchPhase};

use crate::layout::{Lay, M};
use crate::widgets::{button, icon_row, Chrome, Env, Inp, Nav, Out, Tone, Zones, Z_GEAR};

use super::Screen;

const Z_CHATS: u16 = 1;
const Z_MAIN: u16 = 2;
/// The status bar over an app (opens the chats as well).
const Z_BAR: u16 = 3;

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

    /// The rectangle owned by the running app, if any. Above the dock the
    /// app has the body, whatever its manifest asks for (`Ui::app_areas`).
    pub fn app_rect(&self, env: &Env) -> Option<Rect> {
        self.model.app.as_ref().map(|a| {
            if !env.lay.dock().is_empty() {
                Self::above_dock(&env.lay)
            } else if a.fullscreen {
                env.lay.full
            } else {
                env.lay.body()
            }
        })
    }

    /// The app has the whole screen (never above the dock).
    fn fullscreen(&self, env: &Env) -> bool {
        self.model.app.as_ref().is_some_and(|a| a.fullscreen) && env.lay.dock().is_empty()
    }

    /// The body above the dock.
    pub fn above_dock(lay: &Lay) -> Rect {
        let b = lay.body();
        Rect::new(b.x, b.y, b.w, b.h - lay.dock().h)
    }

    /// The dock's two buttons: the chats and the main bot.
    fn dock_buttons(env: &Env) -> [Rect; 3] {
        icon_row(env.lay.body(), 2, &env.lay).1
    }

    fn face(&self, env: &Env) -> Rect {
        if env.lay.dock().is_empty() {
            env.body(true)
        } else {
            Self::above_dock(&env.lay)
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
                bar: !self.fullscreen(env),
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
            Some(_) => {
                if !self.fullscreen(env) {
                    // Tapping the status bar (left of the settings button) opens the chats.
                    let b = env.lay.bar();
                    let id = if env.lay.dock().is_empty() {
                        Z_CHATS
                    } else {
                        Z_BAR
                    };
                    z.add(id, Rect::new(b.x, b.y, b.w - 48, b.h));
                }
            }
            None if env.lay.dock().is_empty() => z.add(Z_CHATS, self.face(env)),
            None => {}
        }
        if !env.lay.dock().is_empty() {
            let r = Self::dock_buttons(env);
            z.add(Z_CHATS, r[0]);
            z.add(Z_MAIN, r[1]);
        }
    }

    fn activate(&mut self, id: u16, _env: &Env, _d: &mut Dirty) -> Out {
        match id {
            Z_CHATS | Z_BAR => Self::open_chats(),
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
                if self.fullscreen(env) {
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
        self.draw_dock(c, env);
        if let Some(area) = self.app_rect(env) {
            // Exposed parts of the app surface are cleared; the app repaints
            // (see `Ui::app_surface`).
            c.fill(area, uikit::color::BLACK);
            return;
        }
        let t = env.t;
        c.fill(self.face(env), th.bg);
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
        let mut weekday = "";
        let mut day_month: Buf<32> = Buf::new();
        if let Some((wd, day, month)) = self.date {
            weekday = nth(t.weekdays, wd as usize);
            let _ = write!(
                day_month,
                "{} {}",
                day,
                nth(t.months, month.saturating_sub(1) as usize)
            );
            let _ = write!(date, "{}, {}", weekday, day_month.as_str());
        }
        // (on a bar the weekday over the day)
        let two = measure(&SMALL, date.as_str()) > face.w - 2 * M;
        let mut unread: Buf<48> = Buf::new();
        if self.model.unread > 0 {
            let _ = write!(unread, "{} {}", t.home_unread, self.model.unread);
        }
        // The clock glyphs sit on a tight box: cap height plus a little air.
        let clock_h = font.x_height() + 12;
        let date_h = match (date.as_str().is_empty(), two) {
            (true, _) => 0,
            (false, false) => 26,
            (false, true) => 46,
        };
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
        if two {
            for (i, l) in [weekday, day_month.as_str()].into_iter().enumerate() {
                label(
                    c,
                    Rect::new(face.x + M, y + 4 + 20 * i as i32, face.w - 2 * M, 20),
                    l,
                    &BODY,
                    th.text_dim,
                    th.bg,
                    Align::Center,
                );
            }
            y += date_h;
        } else if date_h > 0 {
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
    }
}

impl Home {
    fn draw_dock(&self, c: &mut Canvas<'_>, env: &Env) {
        let dock = env.lay.dock();
        if dock.is_empty() || !c.visible(dock) {
            return;
        }
        let (th, t) = (c.th, env.t);
        c.fill(dock, th.bg);
        let r = Self::dock_buttons(env);
        let chats = (t.home_chats, Icon::Chat, Tone::Primary, Z_CHATS);
        let bot = (t.home_bot, Icon::Bot, Tone::Secondary, Z_MAIN);
        for (r, (text, ic, tone, id)) in r.iter().zip([chats, bot]) {
            button(c, *r, text, Some(ic), tone, env.held(id), th.bg);
        }
    }
}
