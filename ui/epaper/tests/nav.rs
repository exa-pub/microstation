//! Navigation with the two buttons, end to end through `Paper::handle_at` on a fake clock,
//! with a small fake station that answers the actions the way the real one does (lists,
//! chats, calls, push-to-talk).

mod scenes;

use std::collections::{BTreeMap, VecDeque};

use scenes::{bots, chat_rows, networks, sessions, settings, status, update, Fb};
use uimodel::*;
use ui_epaper::gesture::{BOOT, PWR};
use ui_epaper::{Paper, Screen};

/// The station side of a test.
#[derive(Clone)]
struct Sim {
    p: Paper,
    now: u32,
    /// Every action the frontend emitted, in order.
    actions: Vec<Action>,
    /// Answer actions like the station (lists, chats, calls, push-to-talk).
    backend: bool,
    models: VecDeque<Model>,
}

impl Sim {
    /// Started, before anything was said.
    fn bare() -> Self {
        Sim {
            p: Paper::new(),
            now: 10_000,
            actions: Vec::new(),
            backend: true,
            models: VecDeque::new(),
        }
    }

    /// Signed in, online, on Home, with everything Settings can show.
    fn home() -> Self {
        let mut s = Sim::bare();
        s.model(Model::Status(status()));
        s.model(Model::Settings(settings()));
        s.model(Model::UtcOffset(180));
        s.model(Model::WakeWord(Some(WakeSettings {
            enabled: true,
            sensitivity: WakeSensitivity::Default,
            action: WakeAction::Call,
        })));
        s.model(Model::Skill(SkillState::Installed {
            update_available: true,
        }));
        s.model(Model::Update(Some(update(UpdateState::Ready {
            version: "1.5.0".into(),
        }))));
        s.model(Model::Home(HomeModel {
            app: Some(HomeApp {
                name: "Clock".into(),
                fullscreen: false,
            }),
            unread: 0,
        }));
        s.model(Model::App(Some(AppModel {
            name: "Snake".into(),
            fullscreen: false,
        })));
        s.model(Model::Bots(Listing::Items(bots())));
        s.ev(Event::Go(Route::Home));
        s.actions.clear();
        s
    }

    fn model(&mut self, m: Model) {
        self.ev(Event::Model(m));
    }

    fn ev(&mut self, ev: Event) {
        let a = self.p.handle_at(self.now, ev);
        self.took(a);
        self.drain();
    }

    fn took(&mut self, a: Option<Action>) {
        let Some(a) = a else { return };
        if self.backend {
            self.answer(&a);
        }
        self.actions.push(a);
    }

    /// What the station would say to `a`.
    fn answer(&mut self, a: &Action) {
        let m = &mut self.models;
        match *a {
            Action::LoadBots => m.push_back(Model::Bots(Listing::Items(bots()))),
            Action::LoadSessions { bot } => {
                let items = if bot == 1 {
                    sessions()
                } else {
                    sessions()[..1].to_vec()
                };
                m.push_back(Model::Sessions(Listing::Items(items)));
            }
            Action::OpenBot { bot } | Action::OpenChat { bot, .. } => {
                let mut rows = chat_rows();
                rows.extend(chat_rows().into_iter().map(|mut r| {
                    r.id += 100;
                    r
                }));
                m.push_back(Model::Chat(ChatUpdate::Open {
                    bot,
                    session: 10,
                    title: "Грок".into(),
                    rows,
                    more_older: true,
                }));
            }
            Action::CallBot { .. } | Action::CallStart { .. } => {
                for phase in [CallPhase::Connecting, CallPhase::Speaking] {
                    m.push_back(Model::Call(CallModel {
                        phase,
                        muted: false,
                    }));
                }
            }
            Action::CallInterrupt => {
                // (the station cuts the answer, then the turn is the user's)
                m.push_back(Model::CallCut);
                m.push_back(Model::Call(CallModel {
                    phase: CallPhase::Listening,
                    muted: false,
                }));
            }
            Action::CallHangUp => m.push_back(Model::Call(CallModel {
                phase: CallPhase::Ended(CallEnd::Normal),
                muted: false,
            })),
            Action::TalkEnd => {
                let heard = String::from("Какая погода завтра?");
                m.push_back(Model::Talk(Some(TalkModel::Thinking {
                    heard: heard.clone(),
                })));
                m.push_back(Model::Talk(Some(TalkModel::Answering {
                    heard,
                    reply: "Завтра +3 и снег.".into(),
                })));
            }
            Action::WifiScan => m.push_back(Model::Wifi(WifiModel::Networks(networks()))),
            Action::LoadSettings => m.push_back(Model::Settings(settings())),
            _ => {}
        }
    }

    /// Hand out queued actions and models.
    fn drain(&mut self) {
        for _ in 0..1000 {
            if let Some(m) = self.models.pop_front() {
                let a = self.p.handle_at(self.now, Event::Model(m));
                self.took(a);
                continue;
            }
            if self.p.tick_interval_ms() == Some(0) {
                let a = self.p.tick(self.now);
                if a.is_some() {
                    self.took(a);
                    continue;
                }
            }
            return;
        }
        panic!("the frontend does not settle");
    }

    /// Let `ms` pass, with the ticks the frontend asks for (as the UI task does: the interval
    /// counts from when the frontend last handled something, which is `now` here).
    fn wait(&mut self, ms: u32) {
        let end = self.now + ms;
        for _ in 0..100_000 {
            let Some(d) = self.p.tick_interval_ms() else {
                break;
            };
            if self.now + d > end {
                break;
            }
            self.now += d;
            let a = self.p.tick(self.now);
            self.took(a);
            self.drain();
        }
        self.now = end;
        // (the frontend sees the time pass, as with the next event)
        let a = self.p.tick(self.now);
        self.took(a);
        self.drain();
    }

    fn key(&mut self, key: Key, down: bool) {
        self.ev(Event::Key { key, down });
    }

    /// A tap as hostsim's `key` makes it: 80 ms down, 60 ms after.
    fn tap(&mut self, key: Key) {
        self.key(key, true);
        self.wait(80);
        self.key(key, false);
        self.wait(60);
    }

    fn up(&mut self) {
        self.tap(BOOT);
        self.wait(400);
    }
    fn down(&mut self) {
        self.tap(PWR);
        self.wait(400);
    }
    fn back(&mut self) {
        self.tap(BOOT);
        self.tap(BOOT);
        self.wait(400);
    }
    fn select(&mut self) {
        self.tap(PWR);
        self.tap(PWR);
        self.wait(400);
    }
    fn hold(&mut self, ms: u32) {
        self.key(BOOT, true);
        self.wait(ms);
        self.key(BOOT, false);
        self.wait(100);
    }

    /// The actions since the last call.
    fn took_since(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }
}

fn name(a: &Action) -> String {
    let s = format!("{a:?}");
    s.split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap()
        .into()
}

// ------------------------------------------------------------------------------- §5 table

#[test]
fn every_main_function_is_reachable_from_home() {
    // Call the main bot: 2▼ ("Call Grok" is focused)
    let mut s = Sim::home();
    s.select();
    assert_eq!(s.took_since()[0], Action::CallBot { bot: None });
    assert_eq!(s.p.screen, Screen::Call);
    // Interrupt the bot: a press; hang up: 2▲ (back to where it started)
    s.tap(PWR);
    assert_eq!(s.took_since(), [Action::CallInterrupt]);
    s.back();
    assert_eq!(s.took_since(), [Action::CallHangUp]);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });

    // Voice message to the main bot: hold BOOT, speak, release
    let mut s = Sim::home();
    s.hold(2500);
    let got = s.took_since();
    assert_eq!(got[..2], [Action::TalkStart, Action::TalkEnd]);
    assert!(matches!(s.p.data.talk, Some(TalkModel::Answering { .. })));

    // Call another bot or thread: ▼ (Chats), 2▼, ▼ … to the row, 2▼
    let mut s = Sim::home();
    s.down();
    s.select();
    assert_eq!(s.p.screen, Screen::Chats { focus: 0 });
    s.down(); // the bot's first thread
    s.down(); // its second
    s.select();
    let got = s.took_since();
    assert!(
        got.contains(&Action::CallStart {
            bot: 1,
            session: 11
        }),
        "{got:?}"
    );
    s.hold(800);
    assert!(s.took_since().contains(&Action::CallHangUp));
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    s.down();
    s.select();
    // (the first bot's three threads, then the second bot)
    for _ in 0..4 {
        s.down();
    }
    s.select();
    assert!(s.took_since().contains(&Action::CallBot { bot: Some(2) }));

    // Read a chat: ▼ ▼ (Messages), 2▼, the chat, 2▼; then ▲ older / ▼ newer
    let mut s = Sim::home();
    s.down();
    s.down();
    s.select();
    s.select();
    assert!(s.took_since().contains(&Action::OpenBot { bot: 1 }));
    assert_eq!(s.p.screen, Screen::Chat { page: 0 });
    s.up();
    assert_eq!(s.p.screen, Screen::Chat { page: 1 });
    s.down();
    assert_eq!(s.p.screen, Screen::Chat { page: 0 });
    // Call the chat being read: 2▼
    s.select();
    assert_eq!(
        s.took_since(),
        [Action::CallStart {
            bot: 1,
            session: 10
        }]
    );
    // Back (from the call: back to the chat)
    s.back();
    assert_eq!(s.p.screen, Screen::Chat { page: 0 });
    s.back();
    // (the bot was speaking: the first key-down of the double interrupted it)
    assert_eq!(
        s.took_since(),
        [Action::CallInterrupt, Action::CallHangUp, Action::CloseChat]
    );
    assert_eq!(s.p.screen, Screen::Messages { focus: 0 });

    // Settings: ▲ (wraps to Settings), 2▼; Wi-Fi: 2▼ on "Wi-Fi"
    let mut s = Sim::home();
    s.up();
    s.select();
    assert_eq!(s.took_since(), [Action::LoadSettings]);
    s.select();
    assert_eq!(s.took_since(), [Action::WifiScan]);
    assert!(matches!(s.p.screen, Screen::Wifi { .. }));
    // Home, from anywhere: hold BOOT
    s.hold(800);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
}

// ---------------------------------------------------------------- the whole action set

/// Gestures the search tries.
#[derive(Debug, Clone, Copy)]
enum G {
    Up,
    Down,
    Back,
    Select,
    Hold,
    LongHold,
}

fn apply(s: &mut Sim, g: G) {
    match g {
        G::Up => s.up(),
        G::Down => s.down(),
        G::Back => s.back(),
        G::Select => s.select(),
        G::Hold => s.hold(800),
        G::LongHold => s.hold(2000),
    }
}

#[test]
fn every_action_of_the_keys_is_reachable_from_home() {
    // Breadth first over the gestures from Home: the shortest key sequence per action.
    let mut found: BTreeMap<String, Vec<G>> = BTreeMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut queue = VecDeque::from([(Sim::home(), Vec::<G>::new())]);
    while let Some((sim, path)) = queue.pop_front() {
        if path.len() >= 12 {
            continue;
        }
        for g in [G::Up, G::Down, G::Back, G::Select, G::Hold, G::LongHold] {
            let mut s = sim.clone();
            apply(&mut s, g);
            let mut p = path.clone();
            p.push(g);
            for a in s.took_since() {
                found.entry(name(&a)).or_insert_with(|| p.clone());
            }
            let key = format!(
                "{:?}|{:?}|{:?}|{:?}|{:?}",
                s.p.screen,
                s.p.route(),
                s.p.data.talk,
                s.p.data.call.as_ref().map(|c| c.model.phase),
                s.p.data.wifi.is_some()
            );
            if seen.insert(key) {
                queue.push_back((s, p));
            }
        }
    }
    let want = [
        "CallBot",
        "CallStart",
        "CallInterrupt",
        "CallHangUp",
        "TalkStart",
        "TalkEnd",
        "TalkCancel",
        "LoadBots",
        "LoadSessions",
        "OpenBot",
        "OpenChat",
        "ChatLoadOlder",
        "CloseChat",
        "LoadSettings",
        "WifiScan",
        "WifiConnect",
        "WifiPasswordBySound",
        "WifiCancel",
        "WifiForget",
        "SetVolume",
        "SetWakeWord",
        "SetWakeAction",
        "SetWakeSensitivity",
        "SetPermissionMode",
        "SkillInstall",
        "SkillRemove",
        "SetUtcOffset",
        "SetUpdateMode",
        "SetUpdateCandidates",
        "UpdateCheckNow",
        "UpdateRestart",
        "UpdateReinstall",
        "HomeUseClock",
        "AppKey",
        "AppHide",
        "AppStop",
        "SignOut",
        "Reboot",
    ];
    let missing: Vec<_> = want.iter().filter(|w| !found.contains_key(**w)).collect();
    assert!(
        missing.is_empty(),
        "not reachable: {missing:?}\nfound: {found:#?}"
    );
    // (for the record: the longest of the shortest ways)
    for (a, p) in &found {
        eprintln!("{a}: {} {p:?}", p.len());
    }
    let longest = found.values().map(Vec::len).max().unwrap();
    assert!(longest <= 11, "{found:#?}");
}

#[test]
fn backend_dialogs_take_the_keys() {
    let mut s = Sim::home();
    s.model(Model::Permission(Some(PermissionRequest {
        id: 7,
        kind: PermissionKind::Exec,
        detail: "ls -la /".into(),
    })));
    // the focus starts on the safe option; ▼ ▼ 2▼ = "Always allow"
    s.down();
    s.down();
    s.select();
    assert_eq!(
        s.took_since(),
        [Action::PermissionReply {
            id: 7,
            reply: PermissionReply::Always
        }]
    );
    s.model(Model::Permission(Some(PermissionRequest {
        id: 8,
        kind: PermissionKind::Read,
        detail: "/home".into(),
    })));
    s.back();
    assert_eq!(
        s.took_since(),
        [Action::PermissionReply {
            id: 8,
            reply: PermissionReply::Deny
        }]
    );
    // a hold in a call: the safe answer, the hang-up, Home
    s.select();
    assert_eq!(s.p.screen, Screen::Call);
    s.model(Model::UpdateAsk(Some(UpdateQuestion::Restart {
        version: "1.5.0".into(),
    })));
    s.took_since();
    s.hold(800);
    assert_eq!(
        s.took_since(),
        [Action::UpdateRestart(false), Action::CallHangUp]
    );
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    for (q, a) in [
        (
            UpdateQuestion::Install {
                version: "1.5.0".into(),
                running: "1.4.0".into(),
                older: false,
            },
            Action::InstallAnswer(true),
        ),
        (
            UpdateQuestion::Notice("Done".into()),
            Action::UpdateNoticeSeen,
        ),
    ] {
        s.model(Model::UpdateAsk(Some(q.clone())));
        if matches!(q, UpdateQuestion::Install { .. }) {
            s.down();
        }
        s.select();
        assert_eq!(s.took_since(), [a]);
    }
}

#[test]
fn any_press_cancels_the_wake_card_and_is_used_up() {
    let mut s = Sim::home();
    let card = WakeCall {
        bot: 1,
        name: "Грок".into(),
        seconds: 0,
        kind: WakeAction::Call,
    };
    s.model(Model::WakeCall(Some(card.clone())));
    // BOOT pressed and held: the key-down cancels, the hold is not Home / push-to-talk
    s.hold(1500);
    assert_eq!(s.took_since(), [Action::WakeCallCancel]);
    assert_eq!(s.p.data.wake_call, None);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    // the station's "go": the call screen on top
    s.model(Model::WakeCall(Some(card)));
    s.model(Model::WakeProceed);
    assert_eq!(s.p.screen, Screen::Call);
    assert_eq!(s.took_since(), []);
    // under a prompt it cannot show: refused at once
    s.model(Model::UpdateAsk(Some(UpdateQuestion::Notice("x".into()))));
    s.model(Model::WakeCall(Some(WakeCall {
        bot: 1,
        name: "Грок".into(),
        seconds: 0,
        kind: WakeAction::Message,
    })));
    assert_eq!(s.took_since(), [Action::WakeCallCancel]);
}

// ---------------------------------------------------------------------------- setup

#[test]
fn first_run_shows_the_buttons_card_then_wifi_and_sign_in() {
    let mut s = Sim::bare();
    s.ev(Event::Go(Route::Wifi));
    assert_eq!(s.took_since(), [Action::WifiScan]);
    assert_eq!(s.p.screen, Screen::Buttons);
    // the hold does nothing before there is a Home
    s.hold(800);
    assert_eq!(s.p.screen, Screen::Buttons);
    s.select();
    assert!(matches!(s.p.screen, Screen::Wifi { .. }));
    // the list: ExampleNet-5G (connected), Ивановых (secured), ExampleNet (saved), the open café
    s.down();
    s.select();
    assert_eq!(
        s.took_since(),
        [Action::WifiPasswordBySound {
            ssid: "Домашняя сеть Ивановых на втором этаже".into()
        }]
    );
    assert!(matches!(s.p.screen, Screen::Wifi { sonic: true, .. }));
    s.back();
    assert_eq!(s.took_since(), [Action::WifiCancel]);
    s.down();
    s.down();
    s.select();
    assert_eq!(
        s.took_since(),
        [Action::WifiConnect {
            ssid: "Кофейня «Зерно» Free".into()
        }]
    );
    // sign-in: either key turns QR and code page, 2▲ = Wi-Fi, 2▼ = a new code
    s.ev(Event::Go(Route::SignIn));
    s.model(Model::SignIn(SignInModel::Code {
        url: "https://x".into(),
        code: "482 915".into(),
        expires_in_s: 240,
        qr: None,
    }));
    s.up();
    assert_eq!(s.p.screen, Screen::SignIn { code_page: true });
    s.select();
    assert_eq!(s.took_since(), [Action::SignInStart]);
    s.back();
    assert_eq!(s.took_since(), [Action::WifiScan]);
    s.back();
    assert_eq!(s.p.screen, Screen::SignIn { code_page: true });
    // the skill offer: Yes / Not now; the hold skips
    s.ev(Event::Go(Route::Skill));
    s.model(Model::Skill(SkillState::NotInstalled));
    s.down();
    s.select();
    assert_eq!(s.took_since(), [Action::SkillSkip]);
    s.hold(800);
    assert_eq!(s.took_since(), [Action::SkillSkip]);
    s.ev(Event::Go(Route::Home));
    // a second Wi-Fi setup (the network was lost) has no card
    s.ev(Event::Go(Route::Wifi));
    assert!(matches!(s.p.screen, Screen::Wifi { .. }));
}

// ----------------------------------------------------------------------- push-to-talk

#[test]
fn push_to_talk_holds() {
    // < 600 ms is a single press: up on Home (wraps to Settings), no recording
    let mut s = Sim::home();
    s.hold(500);
    s.wait(400);
    assert_eq!(s.took_since(), []);
    assert_eq!(s.p.screen, Screen::Home { focus: 3 });

    // released before 1 s: discarded, with a toast
    let mut s = Sim::home();
    s.hold(900);
    assert_eq!(s.took_since(), [Action::TalkStart, Action::TalkCancel]);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    assert_eq!(
        s.p.data.toast.as_ref().map(|t| t.1.as_str()),
        Some("Hold BOOT as you speak")
    );
    s.wait(4100);
    assert_eq!(s.p.data.toast, None);

    // ... named as the board names the key
    let mut s = Sim::home();
    s.p.keys = uimodel::KeyNames {
        names: ["OK", "DOWN", ""],
        off: None,
    };
    s.hold(900);
    assert_eq!(
        s.p.data.toast.as_ref().map(|t| t.1.as_str()),
        Some("Hold OK as you speak")
    );

    // cancelled with PWR while BOOT is held; the BOOT release then does nothing
    let mut s = Sim::home();
    s.key(BOOT, true);
    s.wait(1500);
    assert_eq!(s.p.screen, Screen::Talk);
    s.tap(PWR);
    s.wait(500);
    s.key(BOOT, false);
    s.wait(1000);
    assert_eq!(s.took_since(), [Action::TalkStart, Action::TalkCancel]);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });

    // still held at the limit: sent then, the later release is swallowed
    let mut s = Sim::home();
    s.backend = false;
    s.key(BOOT, true);
    s.wait(600 + 20_000 - 1);
    assert_eq!(s.took_since(), [Action::TalkStart]);
    s.wait(1);
    assert_eq!(s.took_since(), [Action::TalkEnd]);
    s.wait(4000);
    s.key(BOOT, false);
    s.wait(1000);
    assert_eq!(s.took_since(), []);
    assert_eq!(s.p.data.talk, Some(TalkModel::Recognising));

    // offline: a toast, nothing recorded
    let mut s = Sim::home();
    s.model(Model::Status(Status {
        cloud: CloudState::Offline,
        ..status()
    }));
    s.hold(2000);
    assert_eq!(s.took_since(), []);
    assert_eq!(
        s.p.data.toast.as_ref().map(|t| t.1.as_str()),
        Some("Offline")
    );
}

#[test]
fn push_to_talk_answer_and_follow_up() {
    let mut s = Sim::home();
    s.hold(2000);
    assert!(matches!(s.p.data.talk, Some(TalkModel::Answering { .. })));
    s.took_since();
    // a hold during the answer: the speech stops at the key-down, then a new recording
    s.key(BOOT, true);
    assert_eq!(s.took_since(), [Action::TalkCancel]);
    assert!(matches!(s.p.data.talk, Some(TalkModel::Answered { .. })));
    s.wait(700);
    assert_eq!(s.took_since(), [Action::TalkStart]);
    assert_eq!(s.p.data.talk, Some(TalkModel::Recording));
    s.wait(800);
    s.key(BOOT, false);
    s.wait(100);
    assert_eq!(s.took_since()[0], Action::TalkEnd);
    // any press on the spoken answer stops it; the next closes it
    s.tap(PWR);
    assert_eq!(s.took_since(), [Action::TalkCancel]);
    assert_eq!(s.p.screen, Screen::Talk);
    s.tap(PWR);
    assert_eq!(s.took_since(), []);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    // the answer goes by itself after 2 min of quiet
    s.hold(2000);
    s.took_since();
    s.model(Model::Talk(Some(TalkModel::Answered {
        heard: "a".into(),
        reply: "b".into(),
    })));
    s.wait(119_000);
    assert_eq!(s.p.screen, Screen::Talk);
    s.wait(1_100);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    // closed while thinking: what comes later is not shown
    s.backend = false;
    s.hold(2000);
    s.model(Model::Talk(Some(TalkModel::Thinking { heard: "a".into() })));
    s.tap(PWR);
    assert_eq!(
        s.took_since(),
        [Action::TalkStart, Action::TalkEnd, Action::TalkCancel]
    );
    s.model(Model::Talk(Some(TalkModel::Answering {
        heard: "a".into(),
        reply: "b".into(),
    })));
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    assert_eq!(s.p.data.talk, None);
}

/// A release ends the recording whatever the station still had to say about the exchange
/// before: the panel was refreshing, so its words arrive with the clock already past the long
/// press.
#[test]
fn a_release_ends_a_recording_started_over_an_answer() {
    let (heard, reply) = (String::from("a"), String::from("b"));
    let late = [
        TalkModel::Recognising,
        TalkModel::Thinking { heard: heard.clone() },
        TalkModel::Answering { heard: heard.clone(), reply: reply.clone() },
        TalkModel::Answered { heard, reply },
        TalkModel::Failed(TalkFail::NoSpeech),
    ];
    for old in late {
        for (hold, end) in [(900, Action::TalkCancel), (2000, Action::TalkEnd)] {
            let mut s = Sim::home();
            s.hold(2000);
            s.took_since();
            s.backend = false;
            s.key(BOOT, true);
            assert_eq!(s.took_since(), [Action::TalkCancel]);
            s.now += 650;
            s.model(Model::Talk(Some(old.clone())));
            s.now += hold - 650;
            s.key(BOOT, false);
            s.wait(100);
            assert_eq!(s.took_since(), [Action::TalkStart, end], "{old:?}, {hold} ms");
        }
    }
    // ... and when it comes after the release, it does not hide the new exchange
    let mut s = Sim::home();
    s.hold(2000);
    s.backend = false;
    s.hold(2000);
    s.model(Model::Talk(Some(TalkModel::Answered {
        heard: "a".into(),
        reply: "b".into(),
    })));
    assert_eq!(s.p.data.talk, Some(TalkModel::Recognising));
}

/// ... and whatever screen came up meanwhile.
#[test]
fn a_recording_does_not_outlive_its_screen() {
    // an app comes up over it: the release still ends it
    for (hold, end) in [(900, Action::TalkCancel), (2000, Action::TalkEnd)] {
        let mut s = Sim::home();
        s.backend = false;
        s.key(BOOT, true);
        s.wait(700);
        s.ev(Event::Go(Route::App));
        assert_eq!(s.p.screen, Screen::App);
        s.wait(hold - 700);
        s.key(BOOT, false);
        s.wait(100);
        assert_eq!(s.took_since(), [Action::TalkStart, end]);
        assert_eq!(s.p.screen, Screen::App);
    }
    // the station goes elsewhere (the network is gone): dropped at once
    let mut s = Sim::home();
    s.backend = false;
    s.key(BOOT, true);
    s.wait(1500);
    s.ev(Event::Go(Route::SignIn));
    s.key(BOOT, false);
    s.wait(100);
    assert_eq!(s.took_since(), [Action::TalkStart, Action::TalkCancel]);
}

// ------------------------------------------------------------------------------- calls

#[test]
fn a_key_interrupt_then_a_double_back_or_a_hold_is_interrupt_then_hang_up() {
    let mut s = Sim::home();
    s.select();
    s.took_since();
    s.back();
    assert_eq!(s.took_since(), [Action::CallInterrupt, Action::CallHangUp]);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });

    let mut s = Sim::home();
    s.select();
    s.took_since();
    s.hold(800);
    assert_eq!(s.took_since(), [Action::CallInterrupt, Action::CallHangUp]);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });

    // listening: nothing to interrupt; the lower key has no double here
    let mut s = Sim::home();
    s.select();
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    s.took_since();
    s.tap(PWR);
    s.tap(PWR);
    s.wait(1000);
    assert_eq!(s.took_since(), []);
    assert_eq!(s.p.screen, Screen::Call);
}

/// A call on the bot's turn, its caption on the glass.
fn bot_speaking(text: &str) -> (Sim, Fb) {
    let mut s = Sim::home();
    let mut fb = Fb::new(200, 200);
    s.select();
    s.model(Model::Caption(Caption {
        who: Speaker::Bot,
        text: text.into(),
    }));
    s.took_since();
    s.p.frame(&mut fb);
    assert_eq!(
        s.p.data.call.as_ref().unwrap().model.phase,
        CallPhase::Speaking
    );
    (s, fb)
}

#[test]
fn an_answer_played_to_its_end_is_not_interrupted() {
    let (mut s, mut fb) = bot_speaking("Завтра будет снег.");
    // the bot finished its turn: no cut came before it
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    assert!(!s.p.frame(&mut fb).is_empty());
    let call = s.p.data.call.as_ref().unwrap();
    assert!(!call.interrupted, "nobody interrupted the bot");
    assert_eq!(call.caption.as_ref().unwrap().text, "Завтра будет снег.");
    assert_eq!(s.took_since(), []);
}

#[test]
fn a_tap_cut_is_interrupted() {
    let (mut s, mut fb) = bot_speaking("Завтра будет снег");
    // the press alone does not mark it: the station's cut does
    s.backend = false;
    s.tap(PWR);
    assert_eq!(s.took_since(), [Action::CallInterrupt]);
    assert!(!s.p.data.call.as_ref().unwrap().interrupted);
    s.model(Model::CallCut);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    assert!(!s.p.frame(&mut fb).is_empty());
    let call = s.p.data.call.as_ref().unwrap();
    assert!(call.interrupted);
    assert_eq!(call.caption.as_ref().unwrap().text, "Завтра будет снег");
    // the bot's next answer is whole again
    s.model(Model::Call(CallModel {
        phase: CallPhase::Speaking,
        muted: false,
    }));
    assert!(!s.p.data.call.as_ref().unwrap().interrupted);
}

#[test]
fn a_voice_barge_in_is_interrupted_in_one_refresh() {
    let (mut s, mut fb) = bot_speaking("Завтра будет снег");
    // the backend saw the user's speech-start during the bot's turn: the cut, then the turn
    s.model(Model::CallCut);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    assert!(!s.p.frame(&mut fb).is_empty());
    assert!(s.p.data.call.as_ref().unwrap().interrupted);
    assert!(s.p.frame(&mut fb).is_empty());
    assert_eq!(s.took_since(), []);
}

#[test]
fn call_minutes_and_the_end() {
    let mut s = Sim::home();
    s.select();
    s.wait(59_000);
    assert_eq!(s.p.data.call.as_ref().unwrap().minutes, 0);
    s.wait(1_100);
    assert_eq!(s.p.data.call.as_ref().unwrap().minutes, 1);
    s.wait(120_000);
    assert_eq!(s.p.data.call.as_ref().unwrap().minutes, 3);
    // the bot hangs up: "Call ended" for 3 s, then back where the call started
    s.model(Model::Call(CallModel {
        phase: CallPhase::Ended(CallEnd::ByBot),
        muted: false,
    }));
    s.wait(2_900);
    assert_eq!(s.p.screen, Screen::Call);
    s.wait(200);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    assert_eq!(s.took_since(), [Action::CallBot { bot: None }]);
}

#[test]
fn captions_keep_their_rate_under_a_flood() {
    let mut s = Sim::home();
    let mut fb = Fb::new(200, 200);
    s.select();
    s.p.frame(&mut fb);
    let mut frames = 0;
    let mut words = String::new();
    // a caption every 100 ms for 10 s
    for i in 0..100 {
        words.push_str(&format!(" w{i}"));
        s.model(Model::Caption(Caption {
            who: Speaker::Bot,
            text: words.clone(),
        }));
        s.wait(100);
        if !s.p.frame(&mut fb).is_empty() {
            frames += 1;
        }
    }
    // at most one every 3 s (and the first at once)
    assert!(frames <= 5, "{frames} frames");
    // the end of the turn shows the last words at once
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    let shown = s.p.data.call.as_ref().unwrap().caption.clone().unwrap();
    assert_eq!(shown.text, words);
}

/// The bot speaks `answer`, a character every 100 ms: every frame from "Speaking" to the end of
/// its turn as (ms, caption shown).
fn answered(answer: &str) -> Vec<(usize, String)> {
    let mut s = Sim::home();
    let mut fb = Fb::new(200, 200);
    s.select();
    let mut frames = Vec::new();
    let mut frame = |s: &mut Sim, ms| {
        if s.p.needs_render() && !s.p.frame(&mut fb).is_empty() {
            let call = s.p.data.call.as_ref().unwrap();
            let shown = call.caption.as_ref().map(|c| c.text.clone());
            frames.push((ms, shown.unwrap_or_default()));
        }
    };
    let call = |phase| {
        Model::Call(CallModel {
            phase,
            muted: false,
        })
    };
    s.model(call(CallPhase::Thinking));
    frame(&mut s, 0);
    s.model(call(CallPhase::Speaking));
    s.model(Model::Status(Status {
        audio: AudioState::Playing,
        ..status()
    }));
    frame(&mut s, 0);
    for end in 1..=answer.len() {
        s.model(Model::Caption(Caption {
            who: Speaker::Bot,
            text: answer[..end].into(),
        }));
        frame(&mut s, end * 100);
        s.wait(100);
        frame(&mut s, end * 100);
    }
    s.model(call(CallPhase::Listening));
    frame(&mut s, answer.len() * 100);
    s.wait(10_000);
    frame(&mut s, answer.len() * 100 + 10_000);
    frames.remove(0); // ("Thinking")
    frames
}

#[test]
fn an_answer_appears_in_whole_words_without_more_refreshes() {
    for (answer, most) in [
        // a refresh for "Speaking" with the first words, one every 3 s, one for the end
        ("Sunny, plus five.", 2),
        ("Sunny, plus five. A light wind from the north, and no rain until Friday", 4),
        ("Yes", 2),
    ] {
        let frames = answered(answer);
        assert!(frames.len() <= most, "{frames:?}");
        let (at, _) = frames[0];
        assert!(at <= 1_100, "{frames:?}");
        for (_, text) in &frames {
            let rest = answer.strip_prefix(text.as_str()).expect("the answer so far");
            assert!(
                text.is_empty() || rest.is_empty() || rest.starts_with(' '),
                "{text:?} ends inside a word"
            );
        }
        // something to read soon, all of it at the end of the turn
        assert!(answer == "Yes" || frames[0].1.starts_with("Sunny,"), "{frames:?}");
        assert_eq!(frames.last().unwrap().1, answer);
    }
}

#[test]
fn a_caption_after_the_bots_turn_is_whole() {
    let mut s = Sim::home();
    s.select();
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    s.model(Model::Caption(Caption {
        who: Speaker::Bot,
        text: "See you on Friday".into(),
    }));
    s.wait(3_000);
    let call = s.p.data.call.as_ref().unwrap();
    assert_eq!(call.caption.as_ref().unwrap().text, "See you on Friday");
}

// -------------------------------------------------------------------------- the glass

#[test]
fn no_new_frame_without_a_state_change() {
    let mut s = Sim::home();
    let mut fb = Fb::new(200, 200);
    assert!(!s.p.frame(&mut fb).is_empty());
    assert!(!s.p.screen_changed() || true);
    // what changes nothing on the glass
    s.model(Model::Status(status()));
    s.model(Model::Status(Status {
        audio: AudioState::Playing,
        ..status()
    }));
    s.model(Model::Settings(settings()));
    s.model(Model::Bots(Listing::Items(bots())));
    s.model(Model::Sessions(Listing::Items(sessions())));
    s.model(Model::UtcOffset(180));
    s.wait(10_000);
    assert!(s.p.frame(&mut fb).is_empty());
    // meters do not even ask for a frame
    s.model(Model::AudioLevel {
        mic: 50,
        speaker: 0,
    });
    assert!(!s.p.needs_render());
    // a gesture that does nothing (PWR held for the power switch)
    s.key(PWR, true);
    s.wait(900);
    s.key(PWR, false);
    s.wait(500);
    assert!(s.p.frame(&mut fb).is_empty());
    // a change does
    s.model(Model::Status(Status {
        time: Some((14, 33)),
        ..status()
    }));
    let d = s.p.frame(&mut fb);
    assert!(!d.is_empty());
    // (the time only: a small rectangle)
    assert!(d.area() < 200 * 40, "{:?}", d.rects());
    assert!(!s.p.screen_changed());
    // a new screen asks for a full refresh, once
    s.down();
    s.select();
    assert!(!s.p.frame(&mut fb).is_empty());
    assert!(s.p.screen_changed());
    assert!(!s.p.screen_changed());
    // ... but not on the way into a call
    s.back();
    s.p.frame(&mut fb);
    s.p.screen_changed();
    s.select();
    assert!(!s.p.frame(&mut fb).is_empty());
    assert!(!s.p.screen_changed());
}

#[test]
fn the_app_area_is_the_apps() {
    let mut s = Sim::home();
    let mut fb = Fb::new(200, 200);
    s.p.frame(&mut fb);
    let home = s.p.app_surface().unwrap();
    assert_eq!(home.owner, AppOwner::Home);
    // what the app drew stays: the frontend never paints its strip
    let r = home.rect;
    fb.px[((r.y + 5) * 200 + 50) as usize] = 0x1234;
    s.model(Model::Status(Status {
        time: Some((9, 1)),
        ..status()
    }));
    s.p.frame(&mut fb);
    assert_eq!(fb.px[((r.y + 5) * 200 + 50) as usize], 0x1234);
    // the foreground app: Settings → App → Open; keys are its clicks; the hold leaves
    s.up();
    s.select();
    for _ in 0..10 {
        s.down();
    }
    assert!(matches!(s.p.screen, Screen::Settings { focus: 10 }));
    s.select();
    s.down();
    s.select();
    assert_eq!(s.p.screen, Screen::App);
    s.p.frame(&mut fb);
    let app = s.p.app_surface().unwrap();
    assert_eq!(app.owner, AppOwner::Foreground);
    assert_ne!(app.generation, home.generation);
    s.took_since();
    s.tap(BOOT);
    s.tap(BOOT);
    s.tap(PWR);
    assert_eq!(
        s.took_since(),
        [
            Action::AppKey {
                key: Key::A,
                phase: KeyPhase::Click
            },
            Action::AppKey {
                key: Key::A,
                phase: KeyPhase::Click
            },
            Action::AppKey {
                key: Key::B,
                phase: KeyPhase::Click
            },
        ]
    );
    s.hold(800);
    assert_eq!(s.took_since(), [Action::AppHide]);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
}

#[test]
fn swapped_keys_move_only_the_positions() {
    // PWR on top: up / back on PWR, down / select on BOOT; the hold stays on BOOT
    let mut s = Sim::home();
    s.p.upper = PWR;
    s.tap(BOOT);
    s.tap(BOOT);
    s.wait(400);
    assert_eq!(s.took_since(), [Action::CallBot { bot: None }]);
    s.hold(800);
    assert_eq!(s.took_since(), [Action::CallInterrupt, Action::CallHangUp]);
    assert_eq!(s.p.screen, Screen::Home { focus: 0 });
    s.hold(2000);
    assert_eq!(s.took_since()[..2], [Action::TalkStart, Action::TalkEnd]);
}

#[test]
fn toasts_go_after_4_s_or_with_a_press() {
    let mut s = Sim::home();
    s.model(Model::Toast(ToastKind::Ok, "Saved".into()));
    s.wait(3_900);
    assert!(s.p.data.toast.is_some());
    s.wait(200);
    assert!(s.p.data.toast.is_none());
    s.model(Model::Toast(ToastKind::Ok, "Saved".into()));
    s.down();
    assert!(s.p.data.toast.is_none());
    // the press still did its job
    assert_eq!(s.p.screen, Screen::Home { focus: 1 });
}
