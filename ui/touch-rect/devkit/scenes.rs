//! The catalogue of screen scenarios, driven only through the public
//! `Event`/`Action` contract, so the same script runs on every board.

use ui_touch_rect::*;
use uikit::*;
use uimodel::*;

use super::Fb;

/// A UI plus a framebuffer and a clock: the smallest possible "station".
pub struct Sim {
    pub ui: Ui,
    pub fb: Fb,
    pub now: u32,
    pub actions: Vec<Action>,
    /// Verify after every event that incremental rendering equals a full
    /// repaint.
    pub check: bool,
    /// Pixels written by incremental renders.
    pub painted: u64,
}

impl Sim {
    pub fn new(desc: ScreenDesc, lang: Lang) -> Self {
        let mut s = Self {
            ui: Ui::new(desc, lang),
            fb: Fb::new(desc.width as usize, desc.height as usize),
            now: 1000,
            actions: Vec::new(),
            check: false,
            painted: 0,
        };
        s.ev(Event::Tick(1000));
        s
    }

    pub fn desc(&self) -> ScreenDesc {
        *self.ui.desc()
    }

    /// Feed one event and render.
    pub fn ev(&mut self, e: Event) -> Option<Action> {
        let a = self.ui.handle(e);
        if let Some(a) = &a {
            self.actions.push(a.clone());
        }
        self.render();
        a
    }

    pub fn render(&mut self) -> Dirty {
        self.fb.reset_stats();
        let dirty = self.ui.render(&mut self.fb).unwrap();
        self.painted += self.fb.written;
        if self.check {
            self.assert_consistent();
        }
        dirty
    }

    /// Full repaint into a fresh buffer must equal the incrementally
    /// maintained framebuffer.
    pub fn assert_consistent(&mut self) {
        let mut full = Fb::new(self.fb.w, self.fb.h);
        self.ui.invalidate_all();
        self.ui.render(&mut full).unwrap();
        if full.px != self.fb.px {
            let i = full
                .px
                .iter()
                .zip(&self.fb.px)
                .position(|(a, b)| a != b)
                .unwrap();
            let (x, y) = (i % self.fb.w, i / self.fb.w);
            panic!(
                "incremental render differs from full repaint at ({x}, {y}) on {:?} ({}x{}): {:#06x} vs {:#06x}",
                self.ui.route(),
                self.fb.w,
                self.fb.h,
                self.fb.px[i],
                full.px[i]
            );
        }
    }

    pub fn model(&mut self, m: Model) {
        self.ev(Event::Model(m));
    }

    pub fn go(&mut self, r: Route) -> Option<Action> {
        self.ev(Event::Go(r))
    }

    /// Advance time in steps of at most 40 ms.
    pub fn tick(&mut self, ms: u32) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(40);
            self.now += step;
            left -= step;
            self.ev(Event::Tick(self.now));
        }
    }

    pub fn touch(&mut self, phase: TouchPhase, x: i32, y: i32) -> Option<Action> {
        self.ev(Event::Touch {
            phase,
            x: x as i16,
            y: y as i16,
        })
    }

    pub fn tap(&mut self, x: i32, y: i32) -> Option<Action> {
        self.touch(TouchPhase::Down, x, y);
        self.tick(40);
        self.touch(TouchPhase::Up, x, y)
    }

    /// Drag from one point to another in `steps` moves over `ms`.
    pub fn drag(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        steps: i32,
        ms: u32,
        release: bool,
    ) -> Option<Action> {
        let mut out = self.touch(TouchPhase::Down, from.0, from.1);
        for i in 1..=steps {
            self.tick(ms / steps as u32);
            let x = from.0 + (to.0 - from.0) * i / steps;
            let y = from.1 + (to.1 - from.1) * i / steps;
            out = out.or(self.touch(TouchPhase::Move, x, y));
        }
        if release {
            self.tick(10);
            out = out.or(self.touch(TouchPhase::Up, to.0, to.1));
        }
        out
    }

    pub fn key(&mut self, key: Key) -> Option<Action> {
        let a = self.ev(Event::Key { key, down: true });
        self.tick(40);
        let b = self.ev(Event::Key { key, down: false });
        a.or(b)
    }

    pub fn long_key(&mut self, key: Key) -> Option<Action> {
        let n = self.actions.len();
        self.ev(Event::Key { key, down: true });
        self.tick(700);
        self.ev(Event::Key { key, down: false });
        self.actions.get(n).cloned()
    }

    /// Targets that can be chosen (everything but the back button).
    pub fn targets(&mut self) -> Vec<(u16, Rect)> {
        self.ui
            .targets()
            .into_iter()
            .filter(|t| t.0 != Ui::TARGET_BACK)
            .collect()
    }

    /// Activate the `n`-th target of the screen by tapping it.
    pub fn select(&mut self, n: usize) -> Option<Action> {
        let before = self.actions.len();
        let (_, r) = self.targets()[n];
        assert!(!r.is_empty(), "target {n} is not visible");
        self.tap(r.cx(), r.cy());
        self.actions.get(before).cloned()
    }

    /// Where a line of text is on screen right now (first exact match of
    /// `Ui::text_runs`, whatever the theme).
    pub fn find(&mut self, text: &str) -> Option<Rect> {
        self.ui
            .text_runs()
            .into_iter()
            .find(|r| r.text == text)
            .map(|r| r.rect)
    }

    /// True if some line on screen contains `text`.
    pub fn shows(&mut self, text: &str) -> bool {
        self.ui.text_runs().iter().any(|r| r.text.contains(text))
    }

    /// Activate the target labelled `text` — a list row or a button — the
    /// way a user would: scroll until it is in view and tap it. Rows are
    /// never addressed by position, so adding one breaks no script.
    pub fn select_text(&mut self, text: &str) -> Option<Action> {
        let before = self.actions.len();
        let (w, h) = (self.desc().width as i32, self.desc().height as i32);
        let mut guard = 0;
        let at = loop {
            match self.find(text) {
                Some(r) if r.h >= 12 => break r,
                _ => {}
            }
            if guard == 0 {
                // Not in view: start from the top of the list…
                for _ in 0..3 {
                    self.drag((w / 4, 60), (w / 4, h - 10), 5, 300, true);
                    self.tick(1500);
                }
            } else {
                // …and move down slowly (no fling).
                self.drag((w / 4, h - 40), (w / 4, h - 100), 3, 600, true);
                self.tick(600);
            }
            guard += 1;
            assert!(guard < 24, "\"{text}\" never scrolled into view");
        };
        self.tap(at.cx(), at.cy());
        self.actions.get(before).cloned()
    }

    /// Activate the target with this id: tap it.
    pub fn select_id(&mut self, id: u16) -> Option<Action> {
        let before = self.actions.len();
        let r = self.targets().into_iter().find(|t| t.0 == id).unwrap().1;
        assert!(!r.is_empty(), "target {id} is not visible");
        self.tap(r.cx(), r.cy());
        self.actions.get(before).cloned()
    }

    /// Press the minus or the plus button of the stepper labelled `text`
    /// (the two targets to the right of / around the label, in its row).
    pub fn stepper(&mut self, text: &str, plus: bool) -> Option<Action> {
        let at = self.find(text).unwrap_or_else(|| panic!("no \"{text}\""));
        let mut row: Vec<(u16, Rect)> = self
            .targets()
            .into_iter()
            .filter(|(_, r)| !r.is_empty() && r.y <= at.cy() && at.cy() < r.bottom())
            .filter(|(_, r)| !r.contains(at.cx(), at.cy()))
            .collect();
        row.sort_by_key(|(_, r)| r.x);
        assert_eq!(row.len(), 2, "\"{text}\" is not a stepper");
        self.select_id(row[plus as usize].0)
    }

    /// Open the system's app menu over the foreground app: the status-bar
    /// button (windowed) or a swipe down from the top edge (fullscreen).
    pub fn open_app_menu(&mut self) {
        if let Some((_, r)) = self.targets().last().copied() {
            self.tap(r.cx(), r.cy());
        } else {
            let w = self.desc().width as i32;
            self.drag((w / 2, 4), (w / 2, 60), 4, 100, true);
        }
    }

    /// Go back: the status-bar button.
    pub fn back(&mut self) -> Option<Action> {
        let r = self
            .ui
            .targets()
            .into_iter()
            .find(|t| t.0 == Ui::TARGET_BACK)
            .expect("no back button")
            .1;
        self.tap(r.x + 12, r.y + 12)
    }

    /// Stand-in for the home app: paint a pattern into its surface.
    /// Stand-in for a bot-written home app: a clock-and-weather widget
    /// painted into the app surface, the way a real app would draw there.
    pub fn paint_app(&mut self) {
        use uikit::canvas::{Canvas, Target};
        use uikit::font::{BODY, CLOCK, CODE, SMALL};
        use uikit::text::{label, Align};
        let Some(s) = self.ui.app_surface() else {
            return;
        };
        let r = s.rect;
        let th = self.ui.theme();
        let (bg, card) = (Color::hex(0x10151F), Color::hex(0x1B2536));
        let mut t = Target::new(&mut self.fb);
        let mut c = Canvas::new(&mut t, r, th);
        c.fill(r, bg);
        let big = r.w >= 260 && r.h >= 180;
        let font = if big { &CLOCK } else { &CODE };
        let top = r.y + r.h / 12;
        label(
            &mut c,
            Rect::new(r.x, top, r.w, font.line_height()),
            "14:32",
            font,
            th.text,
            bg,
            Align::Center,
        );
        let y = top + font.line_height() + 2;
        label(
            &mut c,
            Rect::new(r.x, y, r.w, 20),
            "Wed 9 Dec · Moscow",
            &BODY,
            th.text_dim,
            bg,
            Align::Center,
        );
        // Weather card.
        let cw = (r.w - 32).min(260);
        let card_r = Rect::new(r.cx() - cw / 2, (y + 30).min(r.bottom() - 52), cw, 44);
        c.round_rect(card_r, 12, card, bg);
        let sun = Color::hex(0xFFC857);
        c.disc(card_r.x + 12, card_r.y + 10, 24, sun, card);
        label(
            &mut c,
            Rect::new(card_r.x + 46, card_r.y + 4, 64, 36),
            "−3 °C",
            &uikit::font::TITLE,
            th.text,
            card,
            Align::Left,
        );
        if cw >= 220 {
            label(
                &mut c,
                Rect::new(card_r.x + 116, card_r.y + 6, cw - 124, 16),
                "Light snow",
                &SMALL,
                th.text,
                card,
                Align::Left,
            );
            label(
                &mut c,
                Rect::new(card_r.x + 116, card_r.y + 22, cw - 124, 16),
                "Feels like −8°",
                &SMALL,
                th.text_dim,
                card,
                Align::Left,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Sample data
// ---------------------------------------------------------------------------

pub const LOGIN_URL: &str = "https://cursor.com/loginDeepControl?challenge=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid=123e4567-e89b-42d3-a456-426614174000";
pub const SONIC_URL: &str =
    "https://microstation.example/w#Qm9vVGhpc0lzQVB1YmxpY0tleVdpdGg0M0NoYXJzQUJDREVGR0gExampleNet-5G";

pub fn status() -> Status {
    Status {
        time: Some((14, 32)),
        date: Some((2, 9, 12)),
        wifi: WifiLevel::Bars(3),
        battery: Some(78),
        charging: false,
        cloud: CloudState::Online,
        audio: AudioState::Idle,
    }
}

pub fn networks() -> Vec<WifiNet> {
    let n = |ssid: &str, bars, secured, saved, connected| WifiNet {
        ssid: ssid.into(),
        bars,
        secured,
        saved,
        connected,
    };
    vec![
        n("ExampleNet-5G", 4, true, true, true),
        n(
            "Домашняя сеть Ивановых на втором этаже",
            3,
            true,
            false,
            false,
        ),
        n("ExampleNet", 3, true, true, false),
        n("Кофейня «Зерно» Free", 2, false, false, false),
        n("OtherNet_1234", 2, true, false, false),
        n("iPhone (Гость)", 1, true, false, false),
        n("DIRECT-xy-HP LaserJet", 1, true, false, false),
    ]
}

pub fn bots() -> Vec<BotItem> {
    let b = |id, name: &str, preview: &str, age_s, unread, running| BotItem {
        id,
        name: name.into(),
        preview: preview.into(),
        age_s,
        unread,
        running,
        color: 0,
    };
    vec![
        b(
            1,
            "Грок",
            "Готово: залил новую заставку на станцию, посмотри!",
            Some(40),
            2,
            false,
        ),
        b(
            2,
            "Помощник по дому и даче",
            "Напомнил про полив помидоров в теплице",
            Some(1500),
            0,
            true,
        ),
        b(
            3,
            "Code Reviewer",
            "LGTM, but please add a test for the empty case",
            Some(8000),
            12,
            false,
        ),
        b(
            4,
            "Переводчик",
            "«Утро вечера мудренее» — sleep on it",
            Some(90_000),
            0,
            false,
        ),
        b(5, "Финансы", "", None, 0, false),
        b(
            6,
            "Тренер",
            "Сегодня отдых. Завтра — ноги.",
            Some(400_000),
            150,
            false,
        ),
    ]
}

pub fn sessions() -> Vec<SessionItem> {
    let s = |id, kind, title: &str, preview: &str, age_s, unread| SessionItem {
        id,
        kind,
        title: title.into(),
        preview: preview.into(),
        age_s,
        unread,
    };
    vec![
        s(
            0,
            SessionKind::Main,
            "",
            "Готово: залил новую заставку на станцию",
            Some(40),
            2,
        ),
        s(
            1,
            SessionKind::Direct,
            "",
            "Проверь, пожалуйста, логи сборки",
            Some(7200),
            0,
        ),
        s(
            2,
            SessionKind::Group,
            "Семейный чат и планы на выходные",
            "Мама: купите хлеб",
            Some(90_000),
            5,
        ),
        s(
            3,
            SessionKind::SlackThread,
            "#general · release plan",
            "",
            Some(300_000),
            0,
        ),
        s(
            4,
            SessionKind::SlackDm,
            "",
            "Can you summarise the thread?",
            Some(500_000),
            1,
        ),
    ]
}

pub fn chat_rows() -> Vec<ChatRow> {
    let r = |id, kind, text: &str| ChatRow {
        id,
        kind,
        text: text.into(),
        pending: false,
    };
    vec![
        r(1, RowKind::Notice, "Yesterday 9:32 PM"),
        r(2, RowKind::User, "Привет! Что умеет станция?"),
        r(
            3,
            RowKind::Bot,
            "Привет! 👋 Станция — это **настольный терминал** для ботов. Она умеет:\n\n- слушать и *распознавать* речь;\n- звонить боту голосом;\n- запускать команды, например `ls -la /apps`.\n\n## Пример\n```\n$ uname -a\nMicroStation 0.1 esp32\n```\nПодробнее — в [README](https://example.com/readme).",
        ),
        r(4, RowKind::User, "Сделай заставку с часами и погодой, пожалуйста"),
        r(5, RowKind::Tool, "build clock.rs → clock.wasm (12 КБ)"),
        r(6, RowKind::Tool, "home set clock"),
        r(7, RowKind::Notice, "Today 4:11 AM"),
        r(8, RowKind::File, "clock.wasm\n12 KB"),
        r(9, RowKind::Bot, "Готово: залил новую заставку."),
        r(10, RowKind::Bot, "Нажмите «Домой», чтобы посмотреть."),
    ]
}

pub fn settings() -> SettingsModel {
    SettingsModel {
        volume: 70,
        brightness: 60,
        permission: PermissionMode::Ask,
        wifi_ssid: Some("ExampleNet-5G".into()),
        account: Some("alexandra.sample@example.com".into()),
        version: "0.1.0 (a1b2c3d)".into(),
        ip: Some("192.168.1.57".into()),
        free_ram_kb: 46,
        free_psram_kb: 3120,
        psram_kb: 0,
        storage: "1.2 / 8 MB".into(),
    }
}

fn signed_in(s: &mut Sim) {
    s.model(Model::Status(status()));
}

/// How the sample bots look: generated characters (with and without
/// explicit fields), one uploaded picture, one with nothing known (the UI
/// derives a character from the name) and one explicit default.
pub fn avatars() -> Vec<(u32, Avatar)> {
    // A stand-in for a decoded avatar_url picture: a 32x32 gradient with a
    // light disc.
    let mut px = Vec::with_capacity(32 * 32);
    for y in 0..32i32 {
        for x in 0..32i32 {
            let d2 = (x - 12) * (x - 12) + (y - 13) * (y - 13);
            px.push(if d2 < 50 {
                Color::rgb(255, 236, 170).0
            } else {
                Color::rgb(40 + (x * 5) as u8, 90 + (y * 4) as u8, 200 - (x * 3) as u8).0
            });
        }
    }
    vec![
        (1, Avatar::generated("agent-grok", "blob", "blue")),
        (2, Avatar::generated("agent-home", "cloud", "green")),
        (3, Avatar::generated("agent-review", "", "")),
        // 4: nothing sent.
        (
            5,
            Avatar::Image(AvatarImage {
                size: 32,
                pixels: px.into(),
            }),
        ),
        (6, Avatar::Default),
    ]
}

fn open_bots(s: &mut Sim) {
    signed_in(s);
    s.go(Route::Home);
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    for (bot, avatar) in avatars() {
        s.model(Model::BotAvatar { bot, avatar });
    }
}

/// Tap the first bot: its main chat opens directly; the station also
/// reports the bot's other sessions, so the header offers the threads list.
fn open_chat(s: &mut Sim) {
    open_bots(s);
    s.select(0);
    s.model(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 0,
        title: "Грок".into(),
        rows: chat_rows(),
        more_older: true,
    }));
    s.model(Model::Sessions(Listing::Items(sessions())));
}

fn open_call(s: &mut Sim) {
    open_chat(s);
    s.select(1);
}

fn levels(s: &mut Sim, mic: bool) {
    for i in 0..40u32 {
        let v = (((i * 37) % 23) * 4 + (i % 5) * 3) as u8;
        s.model(Model::AudioLevel {
            mic: if mic { v } else { 0 },
            speaker: if mic { 0 } else { v },
        });
        s.tick(40);
    }
}

fn open_wifi(s: &mut Sim) {
    s.model(Model::Status(Status {
        wifi: WifiLevel::Off,
        cloud: CloudState::Unknown,
        ..status()
    }));
    s.go(Route::Wifi);
}

fn open_sonic(s: &mut Sim) {
    open_wifi(s);
    s.model(Model::Wifi(WifiModel::Networks(networks())));
    s.select(1);
}

fn open_settings(s: &mut Sim) {
    signed_in(s);
    s.go(Route::Home);
    s.go(Route::Settings);
    s.model(Model::Settings(settings()));
    s.model(Model::UtcOffset(180));
    s.model(Model::WakeWord(Some(WakeSettings {
        enabled: true,
        sensitivity: WakeSensitivity::Default,
        action: WakeAction::Call,
    })));
    s.model(Model::Update(Some(update(UpdateState::Idle))));
}

/// The self-update model of a station that runs 1.4.0.
pub fn update(state: UpdateState) -> UpdateModel {
    UpdateModel {
        version: "1.4.0".into(),
        board: "M5Stack Core2 v1.3".into(),
        slot: "ota_0".into(),
        mode: UpdateMode::Automatic,
        candidates: false,
        state,
        reinstall: false,
    }
}

/// "Hey Grok" was heard (no countdown: the station says when to go on).
pub fn wake(kind: WakeAction) -> Model {
    Model::WakeCall(Some(WakeCall {
        bot: 1,
        name: "Грок".into(),
        seconds: 0,
        kind,
    }))
}

/// A foreground app the bot started, shown on top of the home screen
/// (not painted yet: `Sim::paint_app` stands in for the app).
fn open_app(s: &mut Sim, fullscreen: bool) {
    signed_in(s);
    s.go(Route::Home);
    s.model(Model::App(Some(AppModel {
        name: "Snake".into(),
        fullscreen,
    })));
    s.go(Route::App);
}

pub struct Scene {
    pub name: &'static str,
    pub build: fn(&mut Sim),
}

pub const SCENES: &[Scene] = &[
    Scene {
        name: "boot",
        build: |s| s.tick(200),
    },
    Scene {
        name: "wifi_scanning",
        build: |s| {
            open_wifi(s);
            s.tick(200);
        },
    },
    Scene {
        name: "wifi_list",
        build: |s| {
            open_wifi(s);
            s.model(Model::Wifi(WifiModel::Networks(networks())));
        },
    },
    Scene {
        name: "wifi_list_scrolled",
        build: |s| {
            open_wifi(s);
            s.model(Model::Wifi(WifiModel::Networks(networks())));
            let (w, h) = (s.desc().width as i32, s.desc().height as i32);
            s.drag((w / 2, h - 50), (w / 2, h - 150), 5, 300, true);
            s.tick(1500);
        },
    },
    Scene {
        name: "wifi_empty",
        build: |s| {
            open_wifi(s);
            s.model(Model::Wifi(WifiModel::Networks(vec![])));
        },
    },
    Scene {
        name: "wifi_saved_dialog",
        build: |s| {
            open_wifi(s);
            s.model(Model::Wifi(WifiModel::Networks(networks())));
            s.select(2);
        },
    },
    Scene {
        name: "wifi_sonic_preparing",
        build: |s| open_sonic(s),
    },
    Scene {
        name: "wifi_sonic_waiting",
        build: |s| {
            open_sonic(s);
            s.model(Model::Sonic(SonicModel::Invite {
                url: SONIC_URL.into(),
                qr: None,
            }));
            levels(s, true);
        },
    },
    Scene {
        name: "wifi_sonic_hearing",
        build: |s| {
            open_sonic(s);
            s.model(Model::Sonic(SonicModel::Invite {
                url: SONIC_URL.into(),
                qr: None,
            }));
            levels(s, true);
            s.model(Model::Sonic(SonicModel::Phase(SonicPhase::Hearing)));
        },
    },
    Scene {
        name: "wifi_sonic_receiving",
        build: |s| {
            open_sonic(s);
            s.model(Model::Sonic(SonicModel::Invite {
                url: SONIC_URL.into(),
                qr: None,
            }));
            s.model(Model::Sonic(SonicModel::Phase(SonicPhase::Receiving(45))));
        },
    },
    Scene {
        name: "wifi_sonic_failed",
        build: |s| {
            open_sonic(s);
            s.model(Model::Sonic(SonicModel::Invite {
                url: SONIC_URL.into(),
                qr: None,
            }));
            levels(s, true);
            s.model(Model::Sonic(SonicModel::Phase(SonicPhase::Failed)));
        },
    },
    Scene {
        name: "wifi_sonic_done",
        build: |s| {
            open_sonic(s);
            s.model(Model::Sonic(SonicModel::Invite {
                url: SONIC_URL.into(),
                qr: None,
            }));
            s.model(Model::Sonic(SonicModel::Phase(SonicPhase::Done)));
        },
    },
    Scene {
        name: "wifi_connecting",
        build: |s| {
            open_wifi(s);
            s.model(Model::Wifi(WifiModel::Connecting {
                ssid: "Домашняя сеть Ивановых на втором этаже".into(),
            }));
            s.tick(120);
        },
    },
    Scene {
        name: "wifi_failed",
        build: |s| {
            open_wifi(s);
            s.model(Model::Wifi(WifiModel::Failed {
                ssid: "Домашняя сеть Ивановых на втором этаже".into(),
                reason: WifiFail::WrongPassword,
            }));
        },
    },
    Scene {
        name: "wifi_connected",
        build: |s| {
            open_wifi(s);
            s.model(Model::Wifi(WifiModel::Connected {
                ssid: "ExampleNet-5G".into(),
            }));
        },
    },
    Scene {
        name: "signin_preparing",
        build: |s| {
            s.model(Model::Status(Status {
                cloud: CloudState::Connecting,
                ..status()
            }));
            s.go(Route::SignIn);
            s.tick(160);
        },
    },
    Scene {
        name: "signin_code",
        build: |s| {
            s.model(Model::Status(Status {
                cloud: CloudState::Connecting,
                ..status()
            }));
            s.go(Route::SignIn);
            s.model(Model::SignIn(SignInModel::Code {
                url: LOGIN_URL.into(),
                code: "482915".into(),
                expires_in_s: 300,
                qr: None,
            }));
            s.tick(28_000);
        },
    },
    Scene {
        name: "signin_code_page2",
        build: |s| {
            s.model(Model::Status(Status {
                cloud: CloudState::Connecting,
                ..status()
            }));
            s.go(Route::SignIn);
            // A login URL long enough that its QR code needs a page of its own on this screen.
            s.model(Model::SignIn(SignInModel::Code {
                url: format!("{LOGIN_URL}&state={}", "q".repeat(160)),
                code: "482915".into(),
                expires_in_s: 300,
                qr: None,
            }));
            s.tick(28_000);
            let qr_page = s.fb.px.clone();
            assert!(
                !s.targets().is_empty(),
                "the QR page has no way to the code"
            );
            s.select(0);
            assert!(s.fb.px != qr_page, "turning the page changed nothing");
        },
    },
    Scene {
        name: "signin_done",
        build: |s| {
            s.model(Model::Status(status()));
            s.go(Route::SignIn);
            s.model(Model::SignIn(SignInModel::Done {
                account: "alexandra.sample@example.com".into(),
            }));
        },
    },
    Scene {
        name: "signin_failed",
        build: |s| {
            s.model(Model::Status(Status {
                cloud: CloudState::Offline,
                ..status()
            }));
            s.go(Route::SignIn);
            s.model(Model::SignIn(SignInModel::Failed(SignInFail::Network)));
        },
    },
    Scene {
        name: "skill_prompt",
        build: |s| {
            signed_in(s);
            s.go(Route::Skill);
        },
    },
    Scene {
        name: "skill_installing",
        build: |s| {
            signed_in(s);
            s.go(Route::Skill);
            s.select(0);
            s.tick(160);
        },
    },
    Scene {
        name: "skill_done",
        build: |s| {
            signed_in(s);
            s.go(Route::Skill);
            s.select(0);
            s.model(Model::Skill(SkillState::Installed {
                update_available: false,
            }));
        },
    },
    Scene {
        name: "skill_failed",
        build: |s| {
            signed_in(s);
            s.go(Route::Skill);
            s.select(0);
            s.model(Model::Skill(SkillState::Failed(LoadFail::Timeout)));
        },
    },
    Scene {
        name: "home_clock",
        build: |s| {
            signed_in(s);
            s.go(Route::Home);
            s.model(Model::Home(HomeModel {
                app: None,
                unread: 3,
            }));
        },
    },
    Scene {
        name: "home_app",
        build: |s| {
            signed_in(s);
            s.go(Route::Home);
            s.model(Model::Home(HomeModel {
                app: Some(HomeApp {
                    name: "Clock & weather".into(),
                    fullscreen: false,
                }),
                unread: 0,
            }));
            s.paint_app();
        },
    },
    Scene {
        name: "home_app_fullscreen",
        build: |s| {
            signed_in(s);
            s.go(Route::Home);
            s.model(Model::Home(HomeModel {
                app: Some(HomeApp {
                    name: "Clock & weather".into(),
                    fullscreen: true,
                }),
                unread: 0,
            }));
            s.paint_app();
        },
    },
    Scene {
        name: "bots_loading",
        build: |s| {
            signed_in(s);
            s.go(Route::Home);
            s.go(Route::Bots);
            s.tick(240);
        },
    },
    Scene {
        name: "bots_list",
        build: |s| open_bots(s),
    },
    Scene {
        name: "bots_list_end",
        build: |s| {
            open_bots(s);
            // The last rows: an uploaded picture and the default mark.
            let (w, h) = (s.desc().width as i32, s.desc().height as i32);
            s.drag((w / 2, h - 60), (w / 2, 40), 6, 400, true);
            s.tick(1500);
        },
    },
    Scene {
        name: "bots_pull",
        build: |s| {
            open_bots(s);
            let w = s.desc().width as i32;
            s.drag((w / 2, 60), (w / 2, 170), 6, 300, false);
        },
    },
    Scene {
        name: "bots_refreshing",
        build: |s| {
            open_bots(s);
            s.model(Model::Bots(Listing::Loading));
            s.tick(100);
        },
    },
    Scene {
        name: "bots_empty",
        build: |s| {
            signed_in(s);
            s.go(Route::Bots);
            s.model(Model::Bots(Listing::Items(vec![])));
        },
    },
    Scene {
        name: "bots_error",
        build: |s| {
            s.model(Model::Status(Status {
                cloud: CloudState::Offline,
                ..status()
            }));
            s.go(Route::Bots);
            s.model(Model::Bots(Listing::Failed(LoadFail::Offline)));
        },
    },
    Scene {
        name: "sessions_list",
        build: |s| {
            open_chat(s);
            // The threads button is the last target of the chat screen.
            let n = s.targets().len() - 1;
            s.select(n);
        },
    },
    Scene {
        name: "chat",
        build: |s| open_chat(s),
    },
    Scene {
        name: "chat_scrolled",
        build: |s| {
            open_chat(s);
            let w = s.desc().width as i32;
            s.drag((w / 2, 60), (w / 2, 160), 5, 300, true);
            s.tick(1200);
        },
    },
    Scene {
        name: "chat_streaming",
        build: |s| {
            open_chat(s);
            s.model(Model::Chat(ChatUpdate::Upsert(ChatRow {
                id: 20,
                kind: RowKind::User,
                text: "А какая погода завтра?".into(),
                pending: true,
            })));
            s.model(Model::Chat(ChatUpdate::Preview(Some(
                "Завтра в Москве **−3 °C**, небольшой снег. Одевайтесь тепл".into(),
            ))));
        },
    },
    Scene {
        name: "chat_thinking",
        build: |s| {
            open_chat(s);
            s.model(Model::Chat(ChatUpdate::Upsert(ChatRow {
                id: 20,
                kind: RowKind::User,
                text: "А какая погода завтра?".into(),
                pending: false,
            })));
            s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Thinking)));
            s.tick(400);
        },
    },
    Scene {
        name: "chat_status_tool",
        build: |s| {
            open_chat(s);
            s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Tool(
                "shell".into(),
            ))));
        },
    },
    Scene {
        name: "chat_status_typing",
        build: |s| {
            open_chat(s);
            s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Typing)));
        },
    },
    Scene {
        name: "chat_media",
        build: |s| {
            open_bots(s);
            s.select(0);
            let r = |id, kind, text: &str| ChatRow {
                id,
                kind,
                text: text.into(),
                pending: false,
            };
            s.model(Model::Chat(ChatUpdate::Open {
                bot: 1,
                session: 0,
                title: "Грок".into(),
                rows: vec![
                    r(1, RowKind::Notice, "Today 3:26 AM"),
                    r(2, RowKind::UserFile, "схема-питания.pdf\nPDF"),
                    r(3, RowKind::User, "Хватит ли тока для динамика?"),
                    r(4, RowKind::Bot, "Да, хватит: AXP192 даёт до **1.2 А**."),
                    r(5, RowKind::File, "power-budget.xlsx\nXLSX"),
                    r(6, RowKind::Call, "Voice chat · 2 min"),
                ],
                more_older: false,
            }));
        },
    },
    Scene {
        name: "chat_new_messages",
        build: |s| {
            open_chat(s);
            let w = s.desc().width as i32;
            s.drag((w / 2, 60), (w / 2, 160), 5, 300, true);
            s.tick(1200);
            for id in 30..33 {
                s.model(Model::Chat(ChatUpdate::Upsert(ChatRow {
                    id,
                    kind: RowKind::Bot,
                    text: "Ещё одна мысль по поводу заставки.".into(),
                    pending: false,
                })));
            }
        },
    },
    Scene {
        name: "chat_tool_rows",
        build: |s| {
            open_chat(s);
            s.model(Model::ShowToolRows(true));
            // The latest row is a tool's: the chat sits at the bottom, so it is in view.
            s.model(Model::Chat(ChatUpdate::Upsert(ChatRow {
                id: 11,
                kind: RowKind::Tool,
                text: "ls /apps".into(),
                pending: false,
            })));
            s.tick(400);
            assert!(s.shows("ls /apps"), "no tool row in view");
        },
    },
    Scene {
        name: "chat_empty",
        build: |s| {
            open_bots(s);
            s.select(3);
            s.model(Model::Chat(ChatUpdate::Open {
                bot: 4,
                session: 0,
                title: "Переводчик".into(),
                rows: vec![],
                more_older: false,
            }));
        },
    },
    Scene {
        name: "dictate_recording",
        build: |s| {
            open_chat(s);
            s.select(0);
            s.model(Model::Status(Status {
                audio: AudioState::Recording,
                ..status()
            }));
            levels(s, true);
            s.tick(5400);
        },
    },
    Scene {
        name: "dictate_recognising",
        build: |s| {
            open_chat(s);
            s.select(0);
            s.tick(3000);
            s.model(Model::Dictation(DictationModel::Recognising));
            s.tick(160);
        },
    },
    Scene {
        name: "dictate_result",
        build: |s| {
            open_chat(s);
            s.select(0);
            s.tick(3000);
            s.model(Model::Dictation(DictationModel::Result(
                "Поставь, пожалуйста, будильник на семь утра и напомни вечером полить цветы на балконе".into(),
            )));
        },
    },
    Scene {
        name: "dictate_failed",
        build: |s| {
            open_chat(s);
            s.select(0);
            s.tick(3000);
            s.model(Model::Dictation(DictationModel::Failed(
                DictationFail::NoSpeech,
            )));
        },
    },
    Scene {
        name: "call_connecting",
        build: |s| {
            open_call(s);
            s.tick(240);
        },
    },
    Scene {
        name: "call_listening",
        build: |s| {
            open_call(s);
            s.model(Model::Call(CallModel {
                phase: CallPhase::Listening,
                muted: false,
            }));
            s.model(Model::Status(Status {
                audio: AudioState::Recording,
                ..status()
            }));
            levels(s, true);
            s.model(Model::Caption(Caption {
                who: Speaker::User,
                text: "Расскажи, что у меня сегодня по плану".into(),
            }));
            s.tick(42_000);
            s.model(Model::AudioLevel {
                mic: 64,
                speaker: 0,
            });
        },
    },
    Scene {
        name: "call_thinking",
        build: |s| {
            open_call(s);
            s.model(Model::Call(CallModel {
                phase: CallPhase::Listening,
                muted: false,
            }));
            s.tick(8000);
            s.model(Model::Call(CallModel {
                phase: CallPhase::Thinking,
                muted: false,
            }));
        },
    },
    Scene {
        name: "call_speaking",
        build: |s| {
            open_call(s);
            s.model(Model::Call(CallModel {
                phase: CallPhase::Listening,
                muted: false,
            }));
            s.tick(63_000);
            s.model(Model::Call(CallModel {
                phase: CallPhase::Speaking,
                muted: false,
            }));
            s.model(Model::Status(Status {
                audio: AudioState::Playing,
                ..status()
            }));
            levels(s, false);
            s.model(Model::Caption(Caption {
                who: Speaker::Bot,
                text: "Сегодня у вас три встречи: в десять — созвон с командой, в час — обед с Мариной, а в шесть вечера — тренировка в зале".into(),
            }));
            s.model(Model::AudioLevel {
                mic: 0,
                speaker: 80,
            });
        },
    },
    Scene {
        name: "call_muted",
        build: |s| {
            open_call(s);
            s.model(Model::Call(CallModel {
                phase: CallPhase::Listening,
                muted: false,
            }));
            s.tick(5000);
            s.select(0);
        },
    },
    Scene {
        name: "call_ended",
        build: |s| {
            open_call(s);
            s.model(Model::Call(CallModel {
                phase: CallPhase::Listening,
                muted: false,
            }));
            s.tick(5000);
            s.model(Model::Call(CallModel {
                phase: CallPhase::Ended(CallEnd::ByBot),
                muted: false,
            }));
            s.tick(200);
        },
    },
    Scene {
        name: "remote_banner",
        build: |s| {
            open_chat(s);
            s.model(Model::Remote(RemoteActivity::Exec(
                "ls -la /apps && build clock.rs".into(),
            )));
        },
    },
    Scene {
        name: "remote_banner_dialog",
        build: |s| {
            // The banner stays inside the bar: the dialog is not covered.
            open_settings(s);
            s.select_text("Reboot");
            s.model(Model::Remote(RemoteActivity::Read(
                "/apps/clock/clock.rs".into(),
            )));
        },
    },
    Scene {
        name: "remote_banner_app",
        build: |s| {
            // Only the bar is repainted: the app keeps its picture.
            open_app(s, false);
            s.model(Model::Remote(RemoteActivity::Screen));
            s.paint_app();
        },
    },
    Scene {
        name: "toast_error",
        build: |s| {
            open_bots(s);
            s.model(Model::Toast(
                ToastKind::Error,
                "The message could not be sent".into(),
            ));
        },
    },
    Scene {
        name: "permission",
        build: |s| {
            open_chat(s);
            s.model(Model::Permission(Some(PermissionRequest {
                id: 7,
                kind: PermissionKind::Exec,
                detail: "curl -s https://wttr.in/Moscow?format=3 > /ram/weather.txt && cat /ram/weather.txt".into(),
            })));
        },
    },
    Scene {
        name: "settings",
        build: |s| open_settings(s),
    },
    Scene {
        name: "settings_scrolled",
        build: |s| {
            open_settings(s);
            let (w, h) = (s.desc().width as i32, s.desc().height as i32);
            s.drag((w / 4, h - 40), (w / 4, 40), 6, 400, true);
            s.tick(1500);
        },
    },
    Scene {
        name: "settings_permissions",
        build: |s| {
            open_settings(s);
            s.select_text("Bot access");
        },
    },
    Scene {
        name: "settings_account",
        build: |s| {
            open_settings(s);
            s.select_text("Account");
        },
    },
    Scene {
        name: "settings_about",
        build: |s| {
            // A station that cannot update itself: the plain table.
            open_settings(s);
            s.model(Model::Update(None));
            s.select_text("About");
        },
    },
    Scene {
        name: "about_update",
        build: |s| {
            open_settings(s);
            s.select_text("About");
            s.model(Model::Update(Some(update(UpdateState::Downloading {
                version: "1.5.0".into(),
                percent: 43,
            }))));
        },
    },
    Scene {
        name: "about_update_ready",
        build: |s| {
            open_settings(s);
            s.model(Model::Update(Some(update(UpdateState::Ready {
                version: "1.5.0".into(),
            }))));
            s.select_text("About");
        },
    },
    Scene {
        name: "about_update_failed",
        build: |s| {
            open_settings(s);
            s.model(Model::Update(Some(UpdateModel {
                reinstall: true,
                ..update(UpdateState::Failed(
                    "Last update failed: 1.5.0 did not start properly".into(),
                ))
            })));
            s.select_text("About");
        },
    },
    Scene {
        name: "about_candidates",
        build: |s| {
            // A release candidate that follows the candidates.
            open_settings(s);
            s.model(Model::Update(Some(UpdateModel {
                version: "1.5.0-rc.2".into(),
                candidates: true,
                ..update(UpdateState::UpToDate)
            })));
            s.select_text("About");
        },
    },
    Scene {
        name: "settings_updates",
        build: |s| {
            open_settings(s);
            s.select_text("Firmware updates");
        },
    },
    Scene {
        name: "update_restart",
        build: |s| {
            open_chat(s);
            s.model(Model::UpdateAsk(Some(UpdateQuestion::Restart {
                version: "1.5.0".into(),
            })));
        },
    },
    Scene {
        name: "update_install",
        build: |s| {
            open_chat(s);
            s.model(Model::UpdateAsk(Some(UpdateQuestion::Install {
                version: "1.3.2".into(),
                running: "1.4.0".into(),
                older: true,
            })));
        },
    },
    Scene {
        name: "update_notice",
        build: |s| {
            open_bots(s);
            s.model(Model::UpdateAsk(Some(UpdateQuestion::Notice(
                "Update 1.5.0 did not start properly. Still on 1.4.0.".into(),
            ))));
        },
    },
    Scene {
        name: "update_chip",
        build: |s| {
            // Colour boards: the download shows in the status bar.
            open_bots(s);
            s.model(Model::WakeListening(true));
            s.model(Model::Update(Some(update(UpdateState::Downloading {
                version: "1.5.0".into(),
                percent: 43,
            }))));
        },
    },
    Scene {
        name: "settings_reboot",
        build: |s| {
            open_settings(s);
            s.select_text("Reboot");
        },
    },
    Scene {
        name: "settings_skill",
        build: |s| {
            open_settings(s);
            s.model(Model::Skill(SkillState::Installed {
                update_available: true,
            }));
            s.select_text("Bot skill");
        },
    },
    Scene {
        name: "settings_home",
        build: |s| {
            open_settings(s);
            s.model(Model::Home(HomeModel {
                app: Some(HomeApp {
                    name: "Clock & weather".into(),
                    fullscreen: false,
                }),
                unread: 0,
            }));
            s.select_text("Home screen");
        },
    },
    Scene {
        name: "settings_signout",
        build: |s| {
            open_settings(s);
            s.select_text("Account");
            s.select_text("Sign out");
        },
    },
    Scene {
        name: "settings_timezone",
        build: |s| {
            open_settings(s);
            s.model(Model::UtcOffset(-330));
            s.select_text("Time zone");
        },
    },
    Scene {
        name: "settings_app",
        build: |s| {
            // A foreground app that runs hidden: Settings is where the
            // user finds it again, or stops it.
            open_settings(s);
            s.model(Model::App(Some(AppModel {
                name: "Snake".into(),
                fullscreen: true,
            })));
            s.select_text("App");
        },
    },
    Scene {
        name: "settings_wake_sensitivity",
        build: |s| {
            open_settings(s);
            s.select_text("Sensitivity");
        },
    },
    Scene {
        name: "settings_wake_action",
        build: |s| {
            // One press switches "Hey Grok" from calling to a message.
            open_settings(s);
            s.select_text("Hey Grok action");
            let (w, h) = (s.desc().width as i32, s.desc().height as i32);
            s.drag((w / 4, h - 60), (w / 4, h - 140), 4, 600, true);
            s.tick(1500);
        },
    },
    Scene {
        name: "wake_listening",
        build: |s| {
            // The ear in the status bar: the detector is armed.
            signed_in(s);
            s.go(Route::Home);
            s.model(Model::Home(HomeModel {
                app: None,
                unread: 0,
            }));
            s.model(Model::WakeListening(true));
        },
    },
    Scene {
        name: "wake_call",
        build: |s| {
            // "Hey Grok" was heard while the bots list shows.
            open_bots(s);
            s.model(Model::WakeListening(true));
            s.model(Model::WakeCall(Some(WakeCall {
                bot: 1,
                name: "Грок".into(),
                seconds: 3,
                kind: WakeAction::Call,
            })));
            s.tick(1000);
        },
    },
    Scene {
        name: "wake_call_setup",
        build: |s| {
            // No countdown: the call is being set up, the user may talk.
            open_bots(s);
            s.model(wake(WakeAction::Call));
            s.tick(1000);
        },
    },
    Scene {
        name: "wake_message",
        build: |s| {
            // "Hey Grok" in message mode: dictating for the main bot.
            open_bots(s);
            s.model(wake(WakeAction::Message));
            s.tick(1000);
        },
    },
    Scene {
        name: "wake_go",
        build: |s| {
            // The line is up: the call screen, already listening.
            open_bots(s);
            s.model(wake(WakeAction::Call));
            s.model(Model::Call(CallModel {
                phase: CallPhase::Listening,
                muted: false,
            }));
            s.model(Model::WakeProceed);
            s.tick(200);
        },
    },
    Scene {
        name: "app_windowed",
        build: |s| {
            open_app(s, false);
            s.paint_app();
        },
    },
    Scene {
        name: "app_fullscreen",
        build: |s| {
            open_app(s, true);
            s.paint_app();
        },
    },
    Scene {
        name: "app_menu",
        build: |s| {
            open_app(s, false);
            s.open_app_menu();
        },
    },
    Scene {
        name: "app_menu_fullscreen",
        build: |s| {
            open_app(s, true);
            s.open_app_menu();
        },
    },
    Scene {
        name: "en_chat",
        build: |s| {
            open_bots(s);
            s.select(2);
            s.model(Model::Chat(ChatUpdate::Open {
                bot: 3,
                session: 0,
                title: "Code Reviewer".into(),
                rows: vec![
                    ChatRow { id: 1, kind: RowKind::User, text: "Can you review the UI crate?".into(), pending: false },
                    ChatRow {
                        id: 2,
                        kind: RowKind::Bot,
                        text: "Sure. Three notes:\n1. `render` is pure — nice.\n2. Add a test for the *empty* list.\n3. Dirty rects look tight.".into(),
                        pending: false,
                    },
                ],
                more_older: false,
            }));
        },
    },
];

/// Build a scene on a board.
pub fn build(scene: &Scene, desc: ScreenDesc, check: bool) -> Sim {
    let mut sim = Sim::new(desc, Lang::En);
    sim.check = check;
    (scene.build)(&mut sim);
    sim
}
