//! The headless profile through the contract: what the light shows, what the key does, the
//! questions it answers for a board without a screen.

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{OriginDimensions, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::{Pixel, RawData};
use ui_headless::{Headless, Light};
use uimodel::{
    Action, CallEnd, CallModel, CallPhase, CloudState, ColorClass, Event, Frontend, Key, KeyNames, Keys,
    Model, PermissionKind, PermissionReply, PermissionRequest, RefreshClass, Route, ScreenDesc,
    SignInModel, SonicModel, SonicPhase, Status, TalkModel, UpdateQuestion, WakeAction, WakeCall,
    WifiModel,
};

/// A row of LEDs.
struct Leds(Vec<u16>);

impl OriginDimensions for Leds {
    fn size(&self) -> Size {
        Size::new(self.0.len() as u32, 1)
    }
}

impl DrawTarget for Leds {
    type Color = Rgb565;
    type Error = core::convert::Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
        &mut self,
        px: I,
    ) -> Result<(), Self::Error> {
        for Pixel(p, c) in px {
            if p.y == 0 && p.x >= 0 && (p.x as usize) < self.0.len() {
                self.0[p.x as usize] = RawU16::from(c).into_inner();
            }
        }
        Ok(())
    }
}

fn light(n: u16, color: ColorClass, keys: Keys, duplex: bool) -> ScreenDesc {
    ScreenDesc {
        width: n,
        height: if n == 0 { 0 } else { 1 },
        corner_radius: 0,
        color,
        refresh: RefreshClass::Fast,
        touch: false,
        keys,
        key_names: KeyNames::NONE,
        full_duplex: duplex,
    }
}

struct Sim {
    ui: Headless,
    leds: Leds,
    now: u32,
    actions: Vec<Action>,
}

impl Sim {
    fn new(desc: ScreenDesc) -> Self {
        let mut s = Sim {
            ui: Headless::new(&desc),
            leds: Leds(vec![0xF81F; desc.width as usize]),
            now: 1000,
            actions: vec![],
        };
        s.ev(Event::Tick(1000));
        s
    }

    fn ring() -> Self {
        Self::new(light(12, ColorClass::Rgb565, Keys::One, true))
    }

    fn ev(&mut self, e: Event) {
        let a = self.ui.handle_at(self.now, e);
        self.actions.extend(a);
        self.drain();
    }

    fn drain(&mut self) {
        while let Some(a) = Frontend::tick(&mut self.ui, self.now) {
            self.actions.push(a);
        }
        if self.ui.needs_render() {
            self.ui.render(&mut self.leds);
        }
    }

    fn model(&mut self, m: Model) {
        self.ev(Event::Model(m));
    }

    fn wait(&mut self, ms: u32) {
        let end = self.now + ms;
        while self.now < end {
            self.now = (self.now + 20).min(end);
            self.ev(Event::Tick(self.now));
        }
    }

    fn key(&mut self, down: bool) {
        self.ev(Event::Key { key: Key::A, down });
    }

    fn press(&mut self) {
        self.key(true);
        self.wait(100);
        self.key(false);
        self.wait(400);
    }

    fn online(&mut self) {
        self.ev(Event::Go(Route::Home));
        self.model(Model::Status(Status {
            cloud: CloudState::Online,
            ..Status::default()
        }));
    }

    fn take(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }
}

#[test]
fn the_light_shows_setup_and_its_progress() {
    let mut s = Sim::ring();
    assert_eq!(s.ui.light(), Light::Boot);
    s.ev(Event::Go(Route::Wifi));
    s.model(Model::Wifi(WifiModel::Networks(vec![])));
    assert_eq!(s.ui.light(), Light::Setup);
    s.model(Model::Sonic(SonicModel::Invite {
        url: "u".into(),
        qr: None,
    }));
    s.model(Model::Sonic(SonicModel::Phase(SonicPhase::Receiving(50))));
    assert_eq!(s.ui.light(), Light::Hearing(Some(50)));
    // half the ring is lit
    let lit = s.leds.0.iter().filter(|&&c| c > 0x2000).count();
    assert!((5..=7).contains(&lit), "{:04x?}", s.leds.0);
    s.model(Model::Wifi(WifiModel::Connecting { ssid: "n".into() }));
    s.model(Model::Sonic(SonicModel::Phase(SonicPhase::Done)));
    assert_eq!(s.ui.light(), Light::Connecting);
    s.ev(Event::Go(Route::SignIn));
    s.model(Model::SignIn(SignInModel::Preparing));
    assert_eq!(s.ui.light(), Light::Connecting);
    s.model(Model::SignIn(SignInModel::Code {
        url: "u".into(),
        code: "c".into(),
        expires_in_s: 0,
        qr: None,
    }));
    assert_eq!(s.ui.light(), Light::Setup);
    // the key cannot do anything now: it says so
    s.key(true);
    s.wait(100);
    s.key(false);
    assert!(s.take().is_empty());
    assert_eq!(s.ui.light(), Light::Error);
    assert!(
        s.leds.0.iter().all(|&c| c == 0xF1A8),
        "red from the start: {:04x?}",
        s.leds.0
    );
    s.online();
    s.wait(1600);
    assert_eq!(s.ui.light(), Light::Off);
    assert!(s.leds.0.iter().all(|&c| c == 0));
}

#[test]
fn a_moving_light_asks_for_frames_and_a_still_one_does_not() {
    let mut s = Sim::ring();
    s.ev(Event::Go(Route::Wifi));
    let a = s.leds.0.clone();
    s.wait(500);
    assert_ne!(a, s.leds.0, "setup breathes");
    assert!(s.ui.tick_interval_ms().is_some());
    s.online();
    assert_eq!(s.ui.tick_interval_ms(), None);
}

#[test]
fn held_the_key_talks_and_a_press_calls() {
    let mut s = Sim::ring();
    s.online();
    s.key(true);
    s.wait(1500);
    assert_eq!(s.take(), [Action::TalkStart]);
    assert_eq!(s.ui.light(), Light::Listening);
    s.key(false);
    assert_eq!(s.take(), [Action::TalkEnd]);
    assert_eq!(s.ui.light(), Light::Thinking);
    s.model(Model::Talk(Some(TalkModel::Answering {
        heard: "h".into(),
        reply: "r".into(),
    })));
    assert_eq!(s.ui.light(), Light::Speaking);
    // a press stops the speech
    s.press();
    assert_eq!(s.take(), [Action::TalkCancel]);
    s.model(Model::Talk(None));
    // a press calls the main bot, the next hangs up
    s.press();
    assert_eq!(s.take(), [Action::CallBot { bot: None }]);
    assert_eq!(s.ui.light(), Light::Thinking);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    assert_eq!(s.ui.light(), Light::Listening);
    s.press();
    assert_eq!(s.take(), [Action::CallHangUp]);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Ended(CallEnd::Normal),
        muted: false,
    }));
    assert_eq!(s.ui.light(), Light::Off);
}

#[test]
fn a_short_hold_is_dropped_and_offline_shows_an_error() {
    let mut s = Sim::ring();
    s.online();
    s.key(true);
    s.wait(700);
    s.key(false);
    assert_eq!(s.take(), [Action::TalkStart, Action::TalkCancel]);
    s.model(Model::Status(Status {
        cloud: CloudState::Offline,
        ..Status::default()
    }));
    assert_eq!(s.ui.light(), Light::Offline);
    s.press();
    assert!(s.take().is_empty());
    assert_eq!(s.ui.light(), Light::Error);
    s.wait(1600);
    assert_eq!(s.ui.light(), Light::Offline);
}

#[test]
fn calls_in_turns_interrupt_and_full_duplex_hangs_up() {
    for (duplex, want) in [(false, Action::CallInterrupt), (true, Action::CallHangUp)] {
        let mut s = Sim::new(light(7, ColorClass::Rgb565, Keys::Three, duplex));
        s.online();
        s.press();
        s.take();
        s.model(Model::Call(CallModel {
            phase: CallPhase::Speaking,
            muted: false,
        }));
        s.model(Model::AudioLevel {
            mic: 0,
            speaker: 100,
        });
        assert_eq!(s.ui.light(), Light::Speaking);
        // (keys B and C mean nothing)
        s.ev(Event::Key {
            key: Key::B,
            down: true,
        });
        s.ev(Event::Key {
            key: Key::B,
            down: false,
        });
        s.press();
        assert_eq!(s.take(), [want]);
    }
}

#[test]
fn the_wake_overlay_listens_and_counts_down() {
    let mut s = Sim::ring();
    s.online();
    s.model(Model::WakeCall(Some(WakeCall {
        bot: 1,
        name: "Grok".into(),
        seconds: 2,
        kind: WakeAction::Call,
    })));
    assert_eq!(s.ui.light(), Light::Listening);
    s.wait(2100);
    assert_eq!(s.take(), [Action::WakeCallGo]);
    assert_eq!(s.ui.light(), Light::Thinking);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Ended(CallEnd::Lost),
        muted: false,
    }));
    assert_eq!(s.ui.light(), Light::Error);
    s.wait(1600);
    s.model(Model::WakeCall(Some(WakeCall {
        bot: 1,
        name: "Grok".into(),
        seconds: 0,
        kind: WakeAction::Call,
    })));
    s.press();
    assert_eq!(s.take(), [Action::WakeCallCancel]);
}

#[test]
fn questions_that_need_a_screen_get_their_safe_answer() {
    let mut s = Sim::ring();
    s.online();
    s.model(Model::Permission(Some(PermissionRequest {
        id: 7,
        kind: PermissionKind::Exec,
        detail: "rm".into(),
    })));
    s.model(Model::UpdateAsk(Some(UpdateQuestion::Install {
        version: "9".into(),
        running: "1".into(),
        older: false,
    })));
    s.model(Model::UpdateAsk(Some(UpdateQuestion::Restart {
        version: "9".into(),
    })));
    s.model(Model::UpdateAsk(Some(UpdateQuestion::Notice("n".into()))));
    // (the station says the skill's state, then goes to the offer)
    s.model(Model::Skill(uimodel::SkillState::NotInstalled));
    s.ev(Event::Go(Route::Skill));
    assert_eq!(
        s.take(),
        [
            Action::PermissionReply {
                id: 7,
                reply: PermissionReply::Deny
            },
            Action::InstallAnswer(false),
            Action::UpdateRestart(false),
            Action::UpdateNoticeSeen,
            Action::SkillSkip,
        ]
    );
}

#[test]
fn a_plain_led_blinks_its_states() {
    let mut s = Sim::new(light(1, ColorClass::Mono, Keys::Three, false));
    assert_eq!(s.leds.0, [0xFFFF], "on while starting");
    s.ev(Event::Go(Route::Wifi));
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..20 {
        s.wait(150);
        seen.insert(s.leds.0[0]);
    }
    assert_eq!(seen.len(), 2, "setup blinks");
    assert!(s.leds.0.iter().all(|&c| c == 0 || c == 0xFFFF));
    s.online();
    assert_eq!(s.leds.0, [0]);
}

#[test]
fn without_a_light_the_key_still_works() {
    let mut s = Sim::new(light(0, ColorClass::Rgb565, Keys::One, true));
    s.online();
    s.press();
    assert_eq!(s.take(), [Action::CallBot { bot: None }]);
    assert!(s.ui.frame().is_empty());
}
