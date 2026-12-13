//! Offer to add the station's skill to the user's Grok Bot (right after
//! sign-in, and later from Settings: install / update / remove).

use uikit::canvas::Canvas;
use uikit::geom::Dirty;
use uikit::icons::Icon;
use uimodel::{Action, SkillState};

use crate::widgets::{
    button_in, icon_row, label_font, placard, placard_spinner, Chrome, Env, Inp, Nav, Out, Placard,
    Tone, Zones, SPIN_MS,
};

use super::{load_fail_text, Screen};

const Z_LEFT: u16 = 1;
const Z_RIGHT: u16 = 2;

pub(crate) struct Skill {
    pub state: SkillState,
    /// Shown as a step of the setup flow (root screen) rather than opened
    /// from Settings.
    pub onboarding: bool,
}

impl Default for Skill {
    fn default() -> Self {
        Self {
            state: SkillState::NotInstalled,
            onboarding: true,
        }
    }
}

impl Skill {
    pub fn update(&mut self, st: SkillState, env: &Env, d: &mut Dirty) {
        if st != self.state {
            self.state = st;
            d.add(env.lay.body());
        }
    }

    fn busy(&self) -> bool {
        matches!(self.state, SkillState::Installing | SkillState::Removing)
    }

    /// Labels and tones of the two buttons (left, right), if any.
    fn buttons(&self, env: &Env) -> Option<[(&'static str, Tone); 2]> {
        let t = env.t;
        match self.state {
            SkillState::NotInstalled => {
                Some([(t.skill_later, Tone::Secondary), (t.yes, Tone::Primary)])
            }
            SkillState::Failed(_) => {
                Some([(t.skill_skip, Tone::Secondary), (t.retry, Tone::Primary)])
            }
            SkillState::Installed { update_available } if !self.onboarding => Some([
                (t.skill_remove, Tone::Secondary),
                (
                    t.skill_update,
                    if update_available {
                        Tone::Primary
                    } else {
                        Tone::Secondary
                    },
                ),
            ]),
            _ => None,
        }
    }

    fn placard<'a>(&self, env: &Env) -> Placard<'a> {
        let t = env.t;
        let th = env.th;
        let narrow = env.lay.safe.w < 260;
        match self.state {
            SkillState::NotInstalled => Placard {
                icon: Some((Icon::Bot, th.accent)),
                spinner: false,
                title: if narrow { t.skill_q_short } else { t.skill_q },
                text: t.skill_what,
            },
            SkillState::Installing => Placard {
                icon: None,
                spinner: true,
                title: t.skill_installing,
                text: "",
            },
            SkillState::Removing => Placard {
                icon: None,
                spinner: true,
                title: t.skill_removing,
                text: "",
            },
            SkillState::Installed { update_available } => Placard {
                icon: Some((Icon::CheckCircle, th.ok)),
                spinner: false,
                title: t.skill_done,
                text: if update_available {
                    t.skill_update_hint
                } else {
                    t.skill_done_hint
                },
            },
            SkillState::Failed(f) => Placard {
                icon: Some((Icon::Error, th.danger)),
                spinner: false,
                title: t.skill_failed,
                text: load_fail_text(env, f),
            },
        }
    }
}

impl Screen for Skill {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        let keys = if self.buttons(env).is_some() {
            [("", Z_LEFT), ("", 0), ("", Z_RIGHT)]
        } else {
            [("", 0); 3]
        };
        Chrome {
            keys,
            ..Chrome::titled(env.t.skill_title)
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        if self.buttons(env).is_some() {
            let (_, r) = icon_row(env.lay.body(), 2, &env.lay);
            z.add(Z_RIGHT, r[1]);
            z.add(Z_LEFT, r[0]);
        }
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        if self.buttons(env).is_none() {
            return Out::NONE;
        }
        d.add(env.lay.body());
        match (self.state, id) {
            (SkillState::NotInstalled | SkillState::Failed(_), Z_RIGHT)
            | (SkillState::Installed { .. }, Z_RIGHT) => {
                self.state = SkillState::Installing;
                Out::act(Action::SkillInstall)
            }
            (SkillState::NotInstalled | SkillState::Failed(_), Z_LEFT) => {
                Out::both(Action::SkillSkip, Nav::Back)
            }
            (SkillState::Installed { .. }, Z_LEFT) => {
                self.state = SkillState::Removing;
                Out::act(Action::SkillRemove)
            }
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        match inp {
            Inp::Back => Out::nav(Nav::Back),
            Inp::Tick if self.busy() && env.stepped(SPIN_MS) => {
                d.add(placard_spinner(env.lay.body(), &self.placard(env)));
                Out::NONE
            }
            _ => Out::NONE,
        }
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        let a = env.lay.body();
        c.fill(a, th.bg);
        match self.buttons(env) {
            Some(b) => {
                let (content, r) = icon_row(a, 2, &env.lay);
                placard(c, content, &self.placard(env), env);
                let font = label_font(b.iter().map(|x| x.0), r[0].w);
                button_in(
                    c,
                    r[0],
                    b[0].0,
                    None,
                    b[0].1,
                    env.held(Z_LEFT),
                    th.bg,
                    Some(font),
                );
                button_in(
                    c,
                    r[1],
                    b[1].0,
                    None,
                    b[1].1,
                    env.held(Z_RIGHT),
                    th.bg,
                    Some(font),
                );
            }
            None => placard(c, a, &self.placard(env), env),
        }
    }

    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        self.busy().then_some(SPIN_MS)
    }
}
