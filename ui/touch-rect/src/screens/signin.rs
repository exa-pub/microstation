//! Grok sign-in: QR code, verification code, countdown.

use alloc::string::String;

use uikit::canvas::Canvas;
use uikit::font::{Font, BOLD, CODE, SMALL, TITLE};
use uikit::geom::{Dirty, Rect};
use uikit::icons::Icon;
use uikit::qr::{fit, Qr};
use uikit::text::{draw_para, label, measure, Align, Colors, Para};
use uikit::util::clock;
use uimodel::{Action, Route, SignInFail, SignInModel};

use crate::layout::M;
use crate::widgets::{
    button, button_row, button_row_fit, placard, placard_spinner, spinner, spinner_rect, Chrome,
    Env, Inp, Nav, Out, Placard, Tone, Zones, SPIN_MS,
};

use super::Screen;

const Z_NEW: u16 = 1;
const Z_WIFI: u16 = 2;
const Z_PAGE: u16 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
enum St {
    Preparing,
    Code,
    Done,
    Failed(SignInFail),
}

pub(crate) struct SignIn {
    st: St,
    url: String,
    code: String,
    account: String,
    qr: Option<Qr>,
    /// Absolute time (ms) at which the code expires.
    deadline: Option<u32>,
    /// On small screens the QR and the code are separate pages.
    show_code: bool,
}

impl Default for SignIn {
    fn default() -> Self {
        Self {
            st: St::Preparing,
            url: String::new(),
            code: String::new(),
            account: String::new(),
            qr: None,
            deadline: None,
            show_code: false,
        }
    }
}

/// Modules of the QR version that holds a typical login URL at level M.
const TYPICAL_MODULES: i32 = 57;

struct Parts {
    card: Rect,
    info: Rect,
    wide: bool,
}

impl SignIn {
    pub fn update(&mut self, m: SignInModel, env: &Env, d: &mut Dirty) {
        d.add(env.lay.full);
        match m {
            SignInModel::Preparing => self.st = St::Preparing,
            SignInModel::Code {
                url,
                code,
                expires_in_s,
                qr,
            } => {
                self.qr = qr.or_else(|| Qr::encode(&url, self.qr_box(env)));
                self.url = url;
                self.code = code;
                self.deadline =
                    (expires_in_s > 0).then(|| env.now.wrapping_add(expires_in_s as u32 * 1000));
                self.show_code = false;
                self.st = St::Code;
            }
            SignInModel::Done { account } => {
                self.account = account;
                self.qr = None;
                self.st = St::Done;
            }
            SignInModel::Failed(f) => {
                self.qr = None;
                self.st = St::Failed(f);
            }
        }
    }

    /// Two pages (QR / code) are used when one page cannot give the QR at
    /// least 3 px per module.
    fn paged(&self, env: &Env) -> bool {
        let n = self.qr.as_ref().map_or(TYPICAL_MODULES, Qr::modules);
        paged(&env.lay, n)
    }

    fn qr_box(&self, env: &Env) -> i32 {
        let n = self.qr.as_ref().map_or(TYPICAL_MODULES, Qr::modules);
        qr_box(&env.lay, n)
    }

    fn parts(&self, env: &Env) -> Parts {
        let a = env.lay.body();
        let side = match &self.qr {
            Some(q) => q.fit(self.qr_box(env)).side,
            None => self.qr_box(env),
        };
        if env.lay.wide(a) {
            let card = Rect::new(a.x + M, a.y + (a.h - side) / 2, side, side);
            let x = card.right() + 10;
            Parts {
                card,
                info: Rect::new(x, card.y, a.right() - M - x, side),
                wide: true,
            }
        } else {
            let card = Rect::new(a.cx() - side / 2, a.y + 2, side, side);
            Parts {
                card,
                info: Rect::new(
                    a.x + M,
                    card.bottom() + 2,
                    a.w - 2 * M,
                    a.bottom() - card.bottom() - 2,
                ),
                wide: false,
            }
        }
    }

    fn remaining(&self, env: &Env) -> Option<u32> {
        self.deadline.map(|t| {
            let left = t.wrapping_sub(env.now);
            if left > u32::MAX / 2 {
                0
            } else {
                left
            }
        })
    }

    /// Rectangle of the countdown row (spinner + time left).
    fn status_rect(&self, env: &Env) -> Rect {
        if self.paged(env) {
            let a = env.lay.body();
            return Rect::new(
                a.x + M,
                a.bottom() - env.lay.button_h() - 2 * M - 30,
                a.w - 2 * M,
                26,
            );
        }
        let p = self.parts(env);
        if p.wide {
            Rect::new(p.info.x, p.info.bottom() - 26, p.info.w, 26)
        } else {
            Rect::new(p.info.x, p.info.bottom() - 24, p.info.w, 24)
        }
    }

    fn draw_status(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        let r = self.status_rect(env);
        c.fill(r, th.bg);
        spinner(c, r.x + 13, r.cy(), env, th.bg);
        let tx = r.x + 32;
        match self.remaining(env) {
            Some(ms) => {
                let secs = env.timer_secs(ms + 999);
                label(
                    c,
                    Rect::new(tx, r.y, r.right() - tx, r.h),
                    clock(secs).as_str(),
                    &BOLD,
                    th.text_dim,
                    th.bg,
                    Align::Left,
                );
            }
            None => {
                label(
                    c,
                    Rect::new(tx, r.y, r.right() - tx, r.h),
                    env.t.signin_waiting,
                    &SMALL,
                    th.text_dim,
                    th.bg,
                    Align::Left,
                );
            }
        }
    }

    /// The code split for display: explicit groups (`ABCD-1234`, `123 456`)
    /// stay as they are; an unbroken code of six or more characters (the
    /// product uses six digits) is halved, `123456` → `123` `456`.
    fn code_parts(&self) -> (&str, &str) {
        let code = self.code.trim();
        if let Some(i) = code
            .find(['-', ' '])
            .filter(|&i| i > 0 && i + 1 < code.len())
        {
            return (&code[..i], &code[i + 1..]);
        }
        let n = code.chars().count();
        if n >= 6 {
            let mid = code
                .char_indices()
                .nth(n.div_ceil(2))
                .map_or(code.len(), |c| c.0);
            return (&code[..mid], &code[mid..]);
        }
        (code, "")
    }

    /// Draw the code as large as fits into `r`: on one line with a gap
    /// between the groups, or one group per line. Returns the height used.
    fn draw_code(&self, c: &mut Canvas<'_>, r: Rect, align: Align) -> i32 {
        let th = c.th;
        let (a, b) = self.code_parts();
        let faces: [&'static Font; 3] = [&CODE, &TITLE, &BOLD];
        for f in faces {
            let step = f.line_height() - if core::ptr::eq(f, &CODE) { 4 } else { 0 };
            let gap = f.advance('0') / 2;
            let (wa, wb) = (measure(f, a), measure(f, b));
            let one = wa + if b.is_empty() { 0 } else { gap + wb };
            if one <= r.w {
                let x = match align {
                    Align::Left => r.x,
                    Align::Center => r.x + (r.w - one) / 2,
                    Align::Right => r.right() - one,
                };
                label(
                    c,
                    Rect::new(x, r.y, wa, step),
                    a,
                    f,
                    th.text,
                    th.bg,
                    Align::Left,
                );
                label(
                    c,
                    Rect::new(x + wa + gap, r.y, wb, step),
                    b,
                    f,
                    th.text,
                    th.bg,
                    Align::Left,
                );
                return step;
            }
            if !b.is_empty() && wa <= r.w && wb <= r.w && 2 * step <= r.h {
                label(
                    c,
                    Rect::new(r.x, r.y, r.w, step),
                    a,
                    f,
                    th.text,
                    th.bg,
                    align,
                );
                label(
                    c,
                    Rect::new(r.x, r.y + step, r.w, step),
                    b,
                    f,
                    th.text,
                    th.bg,
                    align,
                );
                return 2 * step;
            }
        }
        // Nothing fits: one line, cut with an ellipsis.
        label(
            c,
            Rect::new(r.x, r.y, r.w, 20),
            self.code.trim(),
            &BOLD,
            th.text,
            th.bg,
            align,
        );
        20
    }

    fn fail_text(&self, env: &Env, f: SignInFail) -> &'static str {
        match f {
            SignInFail::Expired => env.t.signin_fail_expired,
            SignInFail::Network => env.t.signin_fail_network,
            SignInFail::Denied => env.t.signin_fail_denied,
            SignInFail::Other => env.t.signin_fail_other,
        }
    }

    /// The failure page's buttons: a new code, and Wi-Fi when the network failed.
    fn fail_rects(&self, a: Rect, env: &Env, f: SignInFail) -> (Rect, [Rect; 3]) {
        let labels = [env.t.signin_new_code, env.t.wifi];
        button_row_fit(a, &labels[..self.fail_buttons(f)], &env.lay)
    }

    fn fail_buttons(&self, f: SignInFail) -> usize {
        if f == SignInFail::Network {
            2
        } else {
            1
        }
    }
}

impl Screen for SignIn {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        let t = env.t;
        match self.st {
            St::Code if self.paged(env) && !self.show_code => Chrome {
                bar: false,
                ..Chrome::titled("")
            },
            St::Failed(SignInFail::Network) => Chrome {
                keys: [("", Z_NEW), ("", 0), ("", Z_WIFI)],
                ..Chrome::titled(t.signin_title)
            },
            St::Failed(_) => Chrome {
                keys: [("", 0), ("", Z_NEW), ("", 0)],
                ..Chrome::titled(t.signin_title)
            },
            _ => Chrome::titled(t.signin_title),
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        match self.st {
            St::Code if self.paged(env) => {
                if self.show_code {
                    let (_, r) = button_row(env.lay.body(), 1, &env.lay);
                    z.add(Z_PAGE, r[0]);
                } else {
                    z.add(Z_PAGE, env.lay.full);
                }
            }
            St::Failed(f) => {
                let n = self.fail_buttons(f);
                let (_, r) = self.fail_rects(env.lay.body(), env, f);
                z.add(Z_NEW, r[0]);
                if n == 2 {
                    z.add(Z_WIFI, r[1]);
                }
            }
            _ => {}
        }
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        d.add(env.lay.full);
        match id {
            Z_NEW => {
                self.st = St::Preparing;
                Out::act(Action::SignInStart)
            }
            Z_WIFI => Out::nav(Nav::Push(Route::Wifi)),
            Z_PAGE => {
                self.show_code = !self.show_code;
                Out::HANDLED
            }
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        match inp {
            Inp::Back => Out::nav(Nav::Back),
            Inp::Tick => {
                match self.st {
                    St::Preparing if env.stepped(SPIN_MS) => {
                        let p = Placard {
                            icon: None,
                            spinner: true,
                            title: env.t.signin_preparing,
                            text: "",
                        };
                        d.add(placard_spinner(env.lay.body(), &p));
                    }
                    St::Code => {
                        let left = self.remaining(env);
                        if left == Some(0) {
                            self.st = St::Failed(SignInFail::Expired);
                            self.qr = None;
                            d.add(env.lay.full);
                            return Out::NONE;
                        }
                        if !self.paged(env) || self.show_code {
                            let r = self.status_rect(env);
                            if env.stepped(SPIN_MS) {
                                d.add(spinner_rect(r.x + 13, r.cy()));
                            }
                            if let Some(ms) = left {
                                let before = ms.saturating_add(env.now.wrapping_sub(env.prev));
                                if env.timer_secs(ms + 999) != env.timer_secs(before + 999) {
                                    d.add(r);
                                }
                            }
                        }
                    }
                    _ => {}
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
        match &self.st {
            St::Preparing => {
                c.fill(a, th.bg);
                placard(
                    c,
                    a,
                    &Placard {
                        icon: None,
                        spinner: true,
                        title: t.signin_preparing,
                        text: "",
                    },
                    env,
                );
            }
            St::Done => {
                c.fill(a, th.bg);
                placard(
                    c,
                    a,
                    &Placard {
                        icon: Some((Icon::CheckCircle, th.ok)),
                        spinner: false,
                        title: t.signin_done,
                        text: &self.account,
                    },
                    env,
                );
            }
            St::Failed(f) => {
                c.fill(a, th.bg);
                let n = self.fail_buttons(*f);
                let (content, r) = self.fail_rects(a, env, *f);
                placard(
                    c,
                    content,
                    &Placard {
                        icon: Some((Icon::Error, th.danger)),
                        spinner: false,
                        title: self.fail_text(env, *f),
                        text: "",
                    },
                    env,
                );
                button(
                    c,
                    r[0],
                    t.signin_new_code,
                    None,
                    Tone::Primary,
                    env.held(Z_NEW),
                    th.bg,
                );
                if n == 2 {
                    button(
                        c,
                        r[1],
                        t.wifi,
                        None,
                        Tone::Secondary,
                        env.held(Z_WIFI),
                        th.bg,
                    );
                }
            }
            St::Code if self.paged(env) => {
                if !self.show_code {
                    c.fill(env.lay.safe, th.bg);
                    if let Some(q) = &self.qr {
                        q.draw(c, env.lay.safe);
                    }
                    return;
                }
                c.fill(a, th.bg);
                let (content, r) = button_row(a, 1, &env.lay);
                let w = content.w - 2 * M;
                label(
                    c,
                    Rect::new(content.x + M, content.y + 4, w, 16),
                    t.signin_code,
                    &SMALL,
                    th.text_dim,
                    th.bg,
                    Align::Center,
                );
                let used = self.draw_code(
                    c,
                    Rect::new(content.x + M, content.y + 22, w, 80),
                    Align::Center,
                );
                let y = content.y + 26 + used;
                let bottom = self.status_rect(env).y;
                howto(
                    c,
                    env,
                    Rect::new(content.x + M, y, w, bottom - y),
                    1,
                    3,
                    Align::Center,
                );
                self.draw_status(c, env);
                button(
                    c,
                    r[0],
                    t.signin_show_qr,
                    Some(Icon::QrCode),
                    Tone::Secondary,
                    env.held(Z_PAGE),
                    th.bg,
                );
            }
            St::Code => {
                c.fill(a, th.bg);
                let p = self.parts(env);
                if let Some(q) = &self.qr {
                    q.draw(c, p.card);
                }
                if p.wide {
                    label(
                        c,
                        Rect::new(p.info.x, p.info.y, p.info.w, 16),
                        t.signin_code,
                        &SMALL,
                        th.text_dim,
                        th.bg,
                        Align::Left,
                    );
                    let used = self.draw_code(
                        c,
                        Rect::new(p.info.x, p.info.y + 18, p.info.w, 80),
                        Align::Left,
                    );
                    let y = p.info.y + 24 + used;
                    let bottom = self.status_rect(env).y - 4;
                    let r = Rect::new(p.info.x, y, p.info.w, bottom - y);
                    howto(c, env, r, 2, i32::MAX, Align::Left);
                } else {
                    // A tall screen has the code under the QR and how to use it below.
                    let i = p.info;
                    let bottom = self.status_rect(env).y;
                    let code_h = CODE.line_height() + 4;
                    let tall = bottom - i.y - code_h - 8 >= 2 * SMALL.line_height();
                    let h = if tall { code_h } else { bottom - i.y };
                    let used = self.draw_code(c, Rect::new(i.x, i.y, i.w, h), Align::Center);
                    if tall {
                        let y = i.y + used + 8;
                        howto(
                            c,
                            env,
                            Rect::new(i.x, y, i.w, bottom - y),
                            2,
                            3,
                            Align::Center,
                        );
                    }
                }
                self.draw_status(c, env);
            }
        }
    }

    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        match self.st {
            St::Preparing | St::Code => Some(SPIN_MS),
            _ => None,
        }
    }
}

/// How to use the code, in as many lines of `r` as there are (`min` ..= `max`).
fn howto(c: &mut Canvas<'_>, env: &Env, r: Rect, min: i32, max: i32, align: Align) {
    let th = c.th;
    let room = r.h / SMALL.line_height();
    if room >= min {
        let p = Para::plain(env.t.signin_howto, &SMALL)
            .lines(room.min(max) as u16)
            .align(align);
        draw_para(c, r.x, r.y, r.w, &p, &Colors::on(th, th.text_dim, th.bg));
    }
}

/// QR box on a single page (beside or above the code).
fn single_box(lay: &crate::layout::Lay) -> i32 {
    let a = lay.body();
    if lay.wide(a) {
        (a.h - M).min(a.w - 108)
    } else if bar(lay) {
        a.w
    } else {
        (a.w - 2 * M).min(a.h - 66)
    }
}

/// A bar (at least twice as tall as wide): the QR code across the width, its quiet zone the
/// margin, and the code under it. A page of its own would not make it larger.
fn bar(lay: &crate::layout::Lay) -> bool {
    let a = lay.body();
    !lay.wide(a) && a.h >= 2 * a.w
}

/// A code of `modules` gets a page of its own.
fn paged(lay: &crate::layout::Lay, modules: i32) -> bool {
    !bar(lay) && fit(modules, single_box(lay)).scale < 3
}

fn qr_box(lay: &crate::layout::Lay, modules: i32) -> i32 {
    if paged(lay, modules) {
        lay.safe.w.min(lay.safe.h)
    } else {
        single_box(lay)
    }
}

/// The QR code of the sign-in page as the sign-in screen will show it on a screen like `d`:
/// for [`SignInModel::Code`], encoded where it does not hold up the UI's task.
pub fn signin_qr(url: &str, d: &uimodel::ScreenDesc) -> Option<Qr> {
    Qr::encode(url, qr_box(&crate::layout::Lay::new(d), TYPICAL_MODULES))
}
