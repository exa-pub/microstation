//! Splash shown while the station starts.

use alloc::string::String;

use uikit::canvas::Canvas;
use uikit::font::{SMALL, TITLE};
use uikit::geom::{Dirty, Rect};
use uikit::icons::{logo, LOGO_PX};
use uikit::text::{label, Align};

use crate::widgets::{spinner, spinner_rect, Chrome, Env, Inp, Out, Zones, SPIN_MS};

use super::Screen;

#[derive(Default)]
pub(crate) struct Boot {
    msg: String,
}

struct Parts {
    disc: Rect,
    title: Rect,
    tag: Rect,
    spin: (i32, i32),
    msg: Rect,
}

impl Boot {
    pub fn set_message(&mut self, msg: String, env: &Env, d: &mut Dirty) {
        self.msg = msg;
        d.add(self.parts(env).msg);
    }

    fn parts(&self, env: &Env) -> Parts {
        let a = env.lay.safe;
        let dd = LOGO_PX;
        let total = dd + 10 + 28 + 16 + 14 + 26 + 4 + 16;
        let y = a.y + (a.h - total).max(0) / 2;
        Parts {
            disc: Rect::new(a.cx() - dd / 2, y, dd, dd),
            title: Rect::new(a.x, y + dd + 10, a.w, 28),
            tag: Rect::new(a.x, y + dd + 38, a.w, 16),
            spin: (a.cx(), y + dd + 68 + 13),
            msg: Rect::new(a.x + 8, y + dd + 98, a.w - 16, 16),
        }
    }
}

impl Screen for Boot {
    fn chrome(&self, _env: &Env) -> Chrome<'_> {
        Chrome {
            bar: false,
            ..Chrome::titled("")
        }
    }

    fn zones(&self, _env: &Env, _z: &mut Zones) {}

    fn activate(&mut self, _id: u16, _env: &Env, _d: &mut Dirty) -> Out {
        Out::NONE
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        if matches!(inp, Inp::Tick) && env.stepped(SPIN_MS) {
            let p = self.parts(env);
            d.add(spinner_rect(p.spin.0, p.spin.1));
        }
        Out::NONE
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        c.fill(env.lay.safe, th.bg);
        let p = self.parts(env);
        logo(c, p.disc.cx() - LOGO_PX / 2, p.disc.cy() - LOGO_PX / 2);
        label(
            c,
            p.title,
            env.t.app_name,
            &TITLE,
            th.text,
            th.bg,
            Align::Center,
        );
        label(
            c,
            p.tag,
            env.t.app_tagline,
            &SMALL,
            th.text_dim,
            th.bg,
            Align::Center,
        );
        spinner(c, p.spin.0, p.spin.1, env, th.bg);
        let msg = if self.msg.is_empty() {
            env.t.boot_starting
        } else {
            &self.msg
        };
        label(c, p.msg, msg, &SMALL, th.text_faint, th.bg, Align::Center);
    }

    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        Some(SPIN_MS)
    }
}
