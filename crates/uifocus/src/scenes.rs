//! The sample screens of the focus-driven profiles (feature `scenes`): one of each kind of
//! screen, driven through the contract and intents only, so the same script runs on every
//! profile and size. The profiles' snapshot tests and contact sheets are made of these.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use uikit::{Avatar, AvatarImage, Color};
use uimodel::*;

use crate::Intent;

/// What a scene drives: a profile's frontend with a clock and a framebuffer.
pub trait Driver {
    /// Feed an event (and render).
    fn ev(&mut self, e: Event);
    /// Feed an intent, as a touch on an item would.
    fn intent(&mut self, i: Intent);
    /// Let `ms` pass in small steps.
    fn tick(&mut self, ms: u32);
    /// Paint the app's surface, as an app would.
    fn paint_app(&mut self);
}

/// One sample screen.
pub struct Scene {
    pub name: &'static str,
    pub build: fn(&mut dyn Driver),
}

pub const LOGIN_URL: &str = "https://cursor.com/loginDeepControl?challenge=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid=123e4567-e89b-42d3-a456-426614174000";
pub const SONIC_URL: &str =
    "https://microstation.example/w#Qm9vVGhpc0lzQVB1YmxpY0tleVdpdGg0M0NoYXJzQUJDREVGR0gExampleNet-5G";

fn model(d: &mut dyn Driver, m: Model) {
    d.ev(Event::Model(m));
}

fn go(d: &mut dyn Driver, r: Route) {
    d.ev(Event::Go(r));
}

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
    ]
}

pub fn bots() -> Vec<BotItem> {
    let b = |id, name: &str, preview: &str, age_s, unread, running| BotItem {
        id,
        name: String::from(name),
        preview: String::from(preview),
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
    ]
}

/// How the sample bots look: generated characters, one uploaded picture, one derived from
/// the name.
pub fn avatars() -> Vec<(u32, Avatar)> {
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
        (
            5,
            Avatar::Image(AvatarImage {
                size: 32,
                pixels: px.into(),
            }),
        ),
    ]
}

pub fn chat_rows() -> Vec<ChatRow> {
    let r = |id, kind, text: &str| ChatRow {
        id,
        kind,
        text: String::from(text),
        pending: false,
    };
    vec![
        r(1, RowKind::Notice, "Yesterday 9:32 PM"),
        r(2, RowKind::User, "Привет! Что умеет станция?"),
        r(3, RowKind::Bot, "Привет! Станция — это **настольный терминал** для ботов: слушает, звонит боту голосом и запускает команды."),
        r(4, RowKind::User, "Сделай заставку с часами и погодой, пожалуйста"),
        r(5, RowKind::Tool, "build clock.rs → clock.wasm (12 КБ)"),
        r(6, RowKind::Notice, "Today 4:11 AM"),
        r(7, RowKind::File, "clock.wasm\n12 KB"),
        r(8, RowKind::Bot, "Готово: залил новую заставку."),
        r(9, RowKind::Bot, "Нажмите «Домой», чтобы посмотреть."),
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

fn signed_in(d: &mut dyn Driver) {
    model(d, Model::Status(status()));
}

fn open_bots(d: &mut dyn Driver) {
    signed_in(d);
    go(d, Route::Home);
    d.intent(Intent::Pick(0));
    model(d, Model::Bots(Listing::Items(bots())));
    for (bot, avatar) in avatars() {
        model(d, Model::BotAvatar { bot, avatar });
    }
}

fn open_chat(d: &mut dyn Driver) {
    open_bots(d);
    d.intent(Intent::Pick(0));
    model(
        d,
        Model::Chat(ChatUpdate::Open {
            bot: 1,
            session: 7,
            title: "Грок".into(),
            rows: chat_rows(),
            more_older: true,
        }),
    );
}

fn open_call(d: &mut dyn Driver) {
    open_chat(d);
    d.intent(Intent::Pick(1));
}

fn levels(d: &mut dyn Driver, mic: bool) {
    for i in 0..48u32 {
        let v = (((i * 37) % 23) * 4 + (i % 5) * 3) as u8;
        model(
            d,
            Model::AudioLevel {
                mic: if mic { v } else { 0 },
                speaker: if mic { 0 } else { v },
            },
        );
        d.tick(40);
    }
}

fn open_wifi(d: &mut dyn Driver) {
    model(
        d,
        Model::Status(Status {
            wifi: WifiLevel::Off,
            cloud: CloudState::Unknown,
            ..status()
        }),
    );
    go(d, Route::Wifi);
    // (past the keys' card of the first run, where there is one)
    go(d, Route::Wifi);
}

fn open_settings(d: &mut dyn Driver) {
    signed_in(d);
    go(d, Route::Home);
    go(d, Route::Settings);
    model(d, Model::Settings(settings()));
    model(d, Model::UtcOffset(180));
    model(
        d,
        Model::WakeWord(Some(WakeSettings {
            enabled: true,
            sensitivity: WakeSensitivity::Default,
            action: WakeAction::Call,
        })),
    );
}

/// The fifteen screens of a contact sheet: one of each kind.
pub static SCENES: &[Scene] = &[
    Scene {
        name: "home_clock",
        build: |d| {
            signed_in(d);
            go(d, Route::Home);
            model(
                d,
                Model::Home(HomeModel {
                    app: None,
                    unread: 3,
                }),
            );
        },
    },
    Scene {
        name: "home_app",
        build: |d| {
            signed_in(d);
            go(d, Route::Home);
            model(
                d,
                Model::Home(HomeModel {
                    app: Some(HomeApp {
                        name: "Clock & weather".into(),
                        fullscreen: false,
                    }),
                    unread: 0,
                }),
            );
            d.paint_app();
        },
    },
    Scene {
        name: "bots_list",
        build: |d| {
            open_bots(d);
            d.intent(Intent::Next);
        },
    },
    Scene {
        name: "chat",
        build: open_chat,
    },
    Scene {
        name: "dictate_recording",
        build: |d| {
            open_chat(d);
            d.intent(Intent::Pick(0));
            model(d, Model::Dictation(DictationModel::Recording));
            model(
                d,
                Model::Status(Status {
                    audio: AudioState::Recording,
                    ..status()
                }),
            );
            levels(d, true);
            d.tick(5000);
        },
    },
    Scene {
        name: "call_listening",
        build: |d| {
            open_call(d);
            model(
                d,
                Model::Call(CallModel {
                    phase: CallPhase::Listening,
                    muted: false,
                }),
            );
            model(
                d,
                Model::Status(Status {
                    audio: AudioState::Recording,
                    ..status()
                }),
            );
            levels(d, true);
            model(
                d,
                Model::Caption(Caption {
                    who: Speaker::User,
                    text: "Расскажи, что у меня сегодня по плану".into(),
                }),
            );
        },
    },
    Scene {
        name: "call_speaking",
        build: |d| {
            open_call(d);
            model(
                d,
                Model::Call(CallModel {
                    phase: CallPhase::Listening,
                    muted: false,
                }),
            );
            d.tick(63_000);
            model(
                d,
                Model::Call(CallModel {
                    phase: CallPhase::Speaking,
                    muted: false,
                }),
            );
            model(
                d,
                Model::Status(Status {
                    audio: AudioState::Playing,
                    ..status()
                }),
            );
            levels(d, false);
            model(
                d,
                Model::Caption(Caption {
                    who: Speaker::Bot,
                    text: "Сегодня у вас три встречи: в десять — созвон с командой, в час — обед с Мариной, а в шесть вечера — тренировка".into(),
                }),
            );
        },
    },
    Scene {
        name: "settings",
        build: |d| {
            open_settings(d);
            d.intent(Intent::Next);
        },
    },
    Scene {
        name: "wifi_list",
        build: |d| {
            open_wifi(d);
            model(d, Model::Wifi(WifiModel::Networks(networks())));
        },
    },
    Scene {
        name: "wifi_sonic_waiting",
        build: |d| {
            open_wifi(d);
            model(d, Model::Wifi(WifiModel::Networks(networks())));
            d.intent(Intent::Pick(1));
            model(
                d,
                Model::Sonic(SonicModel::Invite {
                    url: SONIC_URL.into(),
                    qr: None,
                }),
            );
            levels(d, true);
        },
    },
    Scene {
        name: "wifi_failed",
        build: |d| {
            open_wifi(d);
            model(
                d,
                Model::Wifi(WifiModel::Failed {
                    ssid: "Домашняя сеть Ивановых на втором этаже".into(),
                    reason: WifiFail::WrongPassword,
                }),
            );
        },
    },
    Scene {
        name: "signin_code",
        build: |d| {
            model(
                d,
                Model::Status(Status {
                    cloud: CloudState::Connecting,
                    ..status()
                }),
            );
            go(d, Route::SignIn);
            model(
                d,
                Model::SignIn(SignInModel::Code {
                    url: LOGIN_URL.into(),
                    code: "482915".into(),
                    expires_in_s: 300,
                    qr: None,
                }),
            );
            d.tick(28_000);
        },
    },
    Scene {
        name: "signin_failed",
        build: |d| {
            model(
                d,
                Model::Status(Status {
                    cloud: CloudState::Offline,
                    ..status()
                }),
            );
            go(d, Route::SignIn);
            model(d, Model::SignIn(SignInModel::Failed(SignInFail::Network)));
        },
    },
    Scene {
        name: "permission",
        build: |d| {
            open_chat(d);
            model(
                d,
                Model::Permission(Some(PermissionRequest {
                    id: 7,
                    kind: PermissionKind::Exec,
                    detail: "curl -s https://wttr.in/Moscow?format=3 > /ram/weather.txt && cat /ram/weather.txt".into(),
                })),
            );
        },
    },
    Scene {
        name: "update_install",
        build: |d| {
            open_chat(d);
            model(
                d,
                Model::UpdateAsk(Some(UpdateQuestion::Install {
                    version: "1.3.2".into(),
                    running: "1.4.0".into(),
                    older: true,
                })),
            );
        },
    },
];

/// More states, for the snapshot tests of one size (not on the contact sheets).
pub static MORE: &[Scene] = &[
    Scene {
        name: "boot",
        build: |d| model(d, Model::Boot(String::new())),
    },
    Scene {
        name: "buttons",
        build: |d| go(d, Route::Wifi),
    },
    Scene {
        name: "chat_reading",
        build: |d| {
            open_chat(d);
            d.intent(Intent::Prev);
            d.intent(Intent::Prev);
        },
    },
    Scene {
        name: "dictate_result",
        build: |d| {
            open_chat(d);
            d.intent(Intent::Pick(0));
            model(
                d,
                Model::Dictation(DictationModel::Result(
                    "Поставь будильник на семь утра".into(),
                )),
            );
        },
    },
    Scene {
        name: "call_connecting",
        build: open_call,
    },
    Scene {
        name: "talk_answering",
        build: |d| {
            signed_in(d);
            go(d, Route::Home);
            d.intent(Intent::Hold);
            d.tick(1_000);
            d.intent(Intent::HoldUp);
            model(
                d,
                Model::Talk(Some(TalkModel::Thinking {
                    heard: "Какая завтра погода?".into(),
                })),
            );
            model(
                d,
                Model::Talk(Some(TalkModel::Answering {
                    heard: "Какая завтра погода?".into(),
                    reply: "Завтра в Москве облачно, около нуля, к вечеру снег.".into(),
                })),
            );
        },
    },
    Scene {
        name: "settings_volume",
        build: |d| {
            open_settings(d);
            d.intent(Intent::Pick(1));
        },
    },
    Scene {
        name: "wake_call",
        build: |d| {
            signed_in(d);
            go(d, Route::Home);
            model(
                d,
                Model::WakeCall(Some(WakeCall {
                    bot: 1,
                    name: "Грок".into(),
                    seconds: 0,
                    kind: WakeAction::Call,
                })),
            );
        },
    },
    Scene {
        name: "toast",
        build: |d| {
            signed_in(d);
            go(d, Route::Home);
            model(
                d,
                Model::Toast(ToastKind::Error, "No network connection".into()),
            );
        },
    },
];
