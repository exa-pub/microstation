//! All screens as pure state machines: `input`/`activate`/`update` mutate
//! state and report dirty rectangles and actions; `draw` is a pure function
//! of the state. No I/O.

use alloc::string::String;

use uikit::canvas::Canvas;
use uikit::geom::{Dirty, Rect};
use uikit::icons::Icon;

use crate::widgets::{
    button_in, button_row, label_font, placard, Chrome, Env, Inp, Out, Placard, Tone, Zones,
};

pub(crate) mod app;
pub(crate) mod boot;
pub(crate) mod call;
pub(crate) mod chat;
pub(crate) mod home;
pub(crate) mod lists;
pub(crate) mod settings;
pub(crate) mod signin;
pub(crate) mod skill;
pub(crate) mod wifi;

/// The interface every screen offers to [`crate::Ui`].
pub(crate) trait Screen {
    /// Title, back/settings buttons and key mapping.
    fn chrome(&self, env: &Env) -> Chrome<'_>;
    /// Interactive targets.
    fn zones(&self, env: &Env, z: &mut Zones);
    /// A zone was tapped or chosen with a key.
    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out;
    /// Raw input: touches on raw zones and empty space, key edges (before
    /// the generic key mapping), ticks and the back request.
    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out;
    /// Paint everything that intersects the clip.
    fn draw(&self, c: &mut Canvas<'_>, env: &Env);
    /// Tick interval this screen needs right now (animations, timers).
    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        None
    }
}

/// First zone id of dialog buttons.
pub(crate) const Z_DIALOG: u16 = 0xE0;

/// A modal sheet replacing the body of a screen: icon, title, text and up
/// to three buttons (mapped to keys A/B/C where those exist).
pub(crate) struct Dialog {
    pub icon: Option<Icon>,
    pub title: String,
    pub text: String,
    pub buttons: [Option<(&'static str, Tone)>; 3],
}

impl Dialog {
    fn count(&self) -> usize {
        self.buttons.iter().flatten().count()
    }

    pub fn zones(&self, area: Rect, env: &Env, z: &mut Zones) {
        let (_, rects) = button_row(area, self.count(), &env.lay);
        for (i, r) in rects.iter().enumerate().take(self.count()) {
            z.add(Z_DIALOG + i as u16, *r);
        }
    }

    /// Key mapping: one button → B; two → A and C; three → A, B, C.
    pub fn keys(&self) -> [(&'static str, u16); 3] {
        match self.count() {
            1 => [("", 0), ("", Z_DIALOG), ("", 0)],
            2 => [("", Z_DIALOG), ("", 0), ("", Z_DIALOG + 1)],
            _ => [("", Z_DIALOG), ("", Z_DIALOG + 1), ("", Z_DIALOG + 2)],
        }
    }

    pub fn draw(&self, c: &mut Canvas<'_>, area: Rect, env: &Env) {
        let th = c.th;
        c.fill(area, th.bg);
        let (content, rects) = button_row(area, self.count(), &env.lay);
        placard(
            c,
            content,
            &Placard {
                icon: self.icon.map(|i| (i, th.accent)),
                spinner: false,
                title: &self.title,
                text: &self.text,
            },
            env,
        );
        let font = label_font(self.buttons.iter().flatten().map(|b| b.0), rects[0].w);
        for (i, b) in self.buttons.iter().flatten().enumerate() {
            button_in(
                c,
                rects[i],
                b.0,
                None,
                b.1,
                env.held(Z_DIALOG + i as u16),
                th.bg,
                Some(font),
            );
        }
    }
}

/// Human text for a load failure.
pub(crate) fn load_fail_text(env: &Env, f: uimodel::LoadFail) -> &'static str {
    use uimodel::LoadFail::*;
    match f {
        Offline => env.t.err_offline,
        Timeout => env.t.err_timeout,
        Unauthorized => env.t.err_unauthorized,
        Server => env.t.err_server,
    }
}
