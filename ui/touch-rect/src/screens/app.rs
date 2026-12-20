//! The foreground app: its surface, the input that is forwarded to it and
//! the system's app menu (stop / hide), which never depends on the app.

use alloc::string::String;

use uikit::canvas::Canvas;
use uikit::geom::{Dirty, Rect};
use uikit::icons::Icon;
use uimodel::{Action, AppModel, TouchPhase};

use crate::widgets::{Chrome, Env, Inp, Nav, Out, Tone, Zones};

use super::{Dialog, Screen, Z_DIALOG};

/// The app menu button (status bar of a windowed app; also the target of
/// the menu gesture).
pub(crate) const Z_APP_MENU: u16 = 1;

/// Height of the strip at the top edge that belongs to the system while a
/// fullscreen app runs: a swipe down from it is never forwarded.
pub(crate) const EDGE: i32 = 14;
/// Finger travel (px) that completes the swipe.
pub(crate) const SWIPE: i32 = 24;

/// The app menu as a dialog: Cancel / Hide (or Open) / Stop app. The same
/// sheet is used by Settings → "App" for an app that runs hidden.
pub(crate) fn app_menu(name: &str, env: &Env, hidden: bool) -> Dialog {
    let t = env.t;
    Dialog {
        icon: Some(Icon::App),
        title: String::from(name),
        text: String::from(if hidden {
            t.app_menu_hidden
        } else {
            t.app_menu_text
        }),
        buttons: [
            Some((t.cancel, Tone::Secondary)),
            Some((
                if hidden { t.app_open } else { t.app_hide },
                Tone::Secondary,
            )),
            Some((t.app_stop, Tone::Danger)),
        ],
    }
}

#[derive(Default)]
pub(crate) struct AppScreen {
    pub model: Option<AppModel>,
    menu: Option<Dialog>,
    /// Start of a swipe from the top edge (fullscreen).
    swipe: Option<i32>,
    /// A touch that began inside the surface is being forwarded.
    touching: bool,
}

impl AppScreen {
    /// The route is (re)entered: no menu, no gesture in progress.
    pub fn enter(&mut self) {
        self.menu = None;
        self.swipe = None;
        self.touching = false;
    }

    /// A new model. Returns true if something changed.
    pub fn update(&mut self, m: Option<AppModel>, env: &Env, d: &mut Dirty) -> bool {
        if m == self.model {
            return false;
        }
        self.model = m;
        // The menu named the app that was.
        self.enter();
        d.add(env.lay.full);
        true
    }

    /// The rectangle owned by the app, unless the menu covers it.
    pub fn app_rect(&self, env: &Env) -> Option<Rect> {
        if self.menu.is_some() {
            return None;
        }
        self.model.as_ref().map(|a| {
            if a.fullscreen {
                env.lay.full
            } else {
                env.lay.body()
            }
        })
    }

    /// Keys and touches go to the app right now.
    pub fn forwards(&self) -> bool {
        self.model.is_some() && self.menu.is_none()
    }

    fn fullscreen(&self) -> bool {
        self.model.as_ref().is_some_and(|a| a.fullscreen)
    }

    fn name(&self) -> &str {
        self.model.as_ref().map_or("", |a| a.name.as_str())
    }

    fn open_menu(&mut self, env: &Env, d: &mut Dirty) {
        if self.model.is_some() && self.menu.is_none() {
            self.menu = Some(app_menu(self.name(), env, false));
            self.swipe = None;
            self.touching = false;
            d.add(env.lay.full);
        }
    }

    fn hide(&mut self) -> Out {
        self.enter();
        Out::both(Action::AppHide, Nav::Back)
    }
}

impl Screen for AppScreen {
    fn chrome(&self, _env: &Env) -> Chrome<'_> {
        if let Some(dlg) = &self.menu {
            return Chrome {
                back: true,
                keys: dlg.keys(),
                ..Chrome::titled(self.name())
            };
        }
        Chrome {
            bar: !self.fullscreen(),
            back: true,
            tool: Some((Icon::More, Z_APP_MENU)),
            ..Chrome::titled(self.name())
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        if let Some(dlg) = &self.menu {
            dlg.zones(env.lay.body(), env, z);
        }
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        if self.menu.is_some() {
            d.add(env.lay.full);
            self.menu = None;
            return match id.wrapping_sub(Z_DIALOG) {
                1 => self.hide(),
                2 => {
                    let name = String::from(self.name());
                    self.model = None;
                    Out::both(Action::AppStop { name }, Nav::Back)
                }
                _ => Out::HANDLED,
            };
        }
        if id == Z_APP_MENU {
            self.open_menu(env, d);
            return Out::HANDLED;
        }
        Out::NONE
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        match *inp {
            Inp::Back => {
                if self.menu.take().is_some() {
                    d.add(env.lay.full);
                    return Out::HANDLED;
                }
                self.hide()
            }
            // The rest of a touch that opened the menu, or a touch beside
            // the menu's buttons.
            Inp::Touch { .. } if self.menu.is_some() => Out::HANDLED,
            Inp::Touch { phase, x, y } => {
                let Some(area) = self.app_rect(env) else {
                    return Out::NONE;
                };
                if self.fullscreen() {
                    // Swipe down from the top edge: the app menu.
                    match phase {
                        TouchPhase::Down if y < env.lay.full.y + EDGE => {
                            self.swipe = Some(y);
                            return Out::HANDLED;
                        }
                        TouchPhase::Move if self.swipe.is_some() => {
                            if y - self.swipe.unwrap_or(y) > SWIPE {
                                self.open_menu(env, d);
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
                // Only a touch that began inside is the app's, to its end.
                let ours = match phase {
                    TouchPhase::Down => {
                        self.touching = area.contains(x, y);
                        self.touching
                    }
                    TouchPhase::Move => self.touching,
                    TouchPhase::Up | TouchPhase::Cancel => core::mem::take(&mut self.touching),
                };
                if ours {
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
        if let Some(dlg) = &self.menu {
            dlg.draw(c, env.lay.body(), env);
            return;
        }
        match self.app_rect(env) {
            // Exposed parts of the app surface are cleared; the app repaints
            // (see `Ui::app_surface`).
            Some(area) => c.fill(area, uikit::color::BLACK),
            // No app (the station is about to close the route).
            None => c.fill(env.lay.body(), c.th.bg),
        }
    }
}
