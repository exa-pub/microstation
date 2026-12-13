//! Dirty-rectangle correctness under random input: after every event the
//! incrementally maintained framebuffer must equal a full repaint, on every
//! board class. (`tests/snapshots.rs` checks the same for all scripted
//! scenes.)

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::scenes::*;
use uikit::*;
use uimodel::*;

/// Small deterministic PRNG (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }
}

fn random_model(r: &mut Rng) -> Model {
    let rows = |n: u32, base: u32| -> Vec<ChatRow> {
        (0..n)
            .map(|i| ChatRow {
                id: base + i,
                kind: [
                    RowKind::User,
                    RowKind::Bot,
                    RowKind::Tool,
                    RowKind::Notice,
                    RowKind::File,
                    RowKind::UserFile,
                    RowKind::Call,
                    RowKind::Bot,
                    RowKind::User,
                ][(i % 9) as usize],
                text: chat_rows()[(i as usize * 3 + 2) % 7].text.clone(),
                pending: i % 5 == 0,
            })
            .collect()
    };
    match r.below(42) {
        0 => Model::Status(Status {
            time: Some((r.below(24) as u8, r.below(60) as u8)),
            battery: Some(r.below(101) as u8),
            ..status()
        }),
        1 => Model::Status(Status {
            audio: AudioState::Recording,
            cloud: CloudState::Offline,
            wifi: WifiLevel::Off,
            ..status()
        }),
        2 => Model::AudioLevel {
            mic: r.below(101) as u8,
            speaker: r.below(101) as u8,
        },
        3 => Model::Wifi(WifiModel::Networks(
            networks().into_iter().take(r.below(8) as usize).collect(),
        )),
        4 => Model::Wifi(WifiModel::Scanning),
        5 => Model::Wifi(WifiModel::Failed {
            ssid: "сеть".into(),
            reason: WifiFail::NoAddress,
        }),
        6 => Model::Sonic(SonicModel::Invite {
            url: SONIC_URL.into(),
            qr: None,
        }),
        7 => Model::Sonic(SonicModel::Phase(
            [
                SonicPhase::Waiting,
                SonicPhase::Hearing,
                SonicPhase::Receiving(r.below(101) as u8),
                SonicPhase::Failed,
                SonicPhase::Done,
            ][r.below(5) as usize],
        )),
        8 => Model::SignIn(SignInModel::Code {
            url: LOGIN_URL.into(),
            code: "QWER-7788".into(),
            expires_in_s: r.below(5) as u16,
            qr: None,
        }),
        9 => Model::SignIn(SignInModel::Failed(SignInFail::Denied)),
        10 => Model::Home(HomeModel {
            app: (r.below(2) == 0).then(|| HomeApp {
                name: "Приложение".into(),
                fullscreen: r.below(2) == 0,
            }),
            unread: r.below(3) as u16,
        }),
        11 => Model::Bots(Listing::Items(
            bots().into_iter().take(r.below(7) as usize).collect(),
        )),
        12 => Model::Bots(Listing::Loading),
        13 => Model::Sessions(Listing::Items(sessions())),
        14 => Model::Sessions(Listing::Failed(LoadFail::Timeout)),
        15 => Model::Chat(ChatUpdate::Open {
            bot: 1,
            session: 0,
            title: "Бот".into(),
            rows: rows(r.below(12), 100),
            more_older: r.below(2) == 0,
        }),
        16 => Model::Chat(ChatUpdate::Upsert(rows(1, 100 + r.below(40)).remove(0))),
        17 => Model::Chat(ChatUpdate::Preview((r.below(3) > 0).then(|| {
            chat_rows()[2]
                .text
                .chars()
                .take(r.below(180) as usize)
                .collect()
        }))),
        18 => Model::Chat(ChatUpdate::Activity(
            [
                BotActivity::Idle,
                BotActivity::Thinking,
                BotActivity::Tool("ls -la".into()),
            ][r.below(3) as usize]
                .clone(),
        )),
        19 => Model::Chat(ChatUpdate::Older {
            rows: rows(r.below(30), 10),
            more_older: false,
        }),
        20 => Model::Chat(ChatUpdate::Remove(100 + r.below(12))),
        21 => Model::Dictation(
            [
                DictationModel::Idle,
                DictationModel::Recording,
                DictationModel::Recognising,
                DictationModel::Result(
                    "распознанный текст, довольно длинный, чтобы занять пару строк".into(),
                ),
                DictationModel::Failed(DictationFail::Network),
            ][r.below(5) as usize]
                .clone(),
        ),
        22 => Model::Call(CallModel {
            phase: [
                CallPhase::Connecting,
                CallPhase::Listening,
                CallPhase::Thinking,
                CallPhase::Speaking,
                CallPhase::Ended(CallEnd::Lost),
            ][r.below(5) as usize],
            muted: r.below(4) == 0,
        }),
        23 => Model::Caption(Caption {
            who: if r.below(2) == 0 {
                Speaker::User
            } else {
                Speaker::Bot
            },
            text: chat_rows()[2]
                .text
                .chars()
                .take(r.below(150) as usize)
                .collect(),
        }),
        24 => Model::Remote(
            [
                RemoteActivity::Idle,
                RemoteActivity::Exec("uname -a".into()),
                RemoteActivity::Screen,
                RemoteActivity::Upload("/sd/фото.jpg".into()),
            ][r.below(4) as usize]
                .clone(),
        ),
        25 => Model::Permission((r.below(3) == 0).then(|| PermissionRequest {
            id: 9,
            kind: PermissionKind::Write,
            detail: "/sd/notes.txt".into(),
        })),
        26 => Model::Settings(SettingsModel {
            volume: r.below(101) as u8,
            ..settings()
        }),
        27 => Model::Toast(ToastKind::Ok, "Сохранено".into()),
        31 => Model::BotAvatar {
            bot: 1 + r.below(7),
            avatar: match r.below(4) {
                0 => Avatar::Default,
                1 => Avatar::Image(AvatarImage {
                    size: 8,
                    pixels: vec![(r.next() & 0xFFFF) as u16; 64].into(),
                }),
                _ => Avatar::Generated {
                    shape: AvatarShape::ALL[r.below(26) as usize],
                    color: AvatarColor::ALL[r.below(12) as usize],
                },
            },
        },
        32 => Model::ShowToolRows(r.below(2) == 0),
        34 => Model::App((r.below(4) > 0).then(|| AppModel {
            name: ["Snake", "Погода"][r.below(2) as usize].into(),
            fullscreen: r.below(2) == 0,
        })),
        35 => Model::UtcOffset(r.below(1700) as i16 - 800),
        36 => Model::WakeWord((r.below(3) > 0).then(|| WakeSettings {
            enabled: r.below(2) == 0,
            sensitivity: [
                WakeSensitivity::Relaxed,
                WakeSensitivity::Default,
                WakeSensitivity::Strict,
            ][r.below(3) as usize],
            action: [WakeAction::Call, WakeAction::Message][r.below(2) as usize],
        })),
        37 => Model::WakeListening(r.below(2) == 0),
        38 => Model::WakeCall((r.below(4) > 0).then(|| WakeCall {
            bot: 1 + r.below(7),
            name: "Грок".into(),
            seconds: r.below(3) as u8,
            kind: [WakeAction::Call, WakeAction::Message][r.below(2) as usize],
        })),
        39 => Model::WakeProceed,
        40 => Model::Update((r.below(5) > 0).then(|| {
            UpdateModel {
                mode: [UpdateMode::Automatic, UpdateMode::Ask, UpdateMode::Off]
                    [r.below(3) as usize],
                reinstall: r.below(2) == 0,
                candidates: r.below(2) == 0,
                ..update(
                    [
                        UpdateState::Idle,
                        UpdateState::Checking,
                        UpdateState::UpToDate,
                        UpdateState::Downloading {
                            version: "1.5.0".into(),
                            percent: r.below(101) as u8,
                        },
                        UpdateState::Ready {
                            version: "1.5.0".into(),
                        },
                        UpdateState::Verifying,
                        UpdateState::Failed(
                            "Last update failed: 1.5.0 did not start properly".into(),
                        ),
                    ][r.below(7) as usize]
                        .clone(),
                )
            }
        })),
        41 => Model::UpdateAsk(
            [
                None,
                Some(UpdateQuestion::Restart {
                    version: "1.5.0".into(),
                }),
                Some(UpdateQuestion::Install {
                    version: "1.3.2".into(),
                    running: "1.4.0".into(),
                    older: r.below(2) == 0,
                }),
                Some(UpdateQuestion::Notice(
                    "Update 1.5.0 did not start properly. Still on 1.4.0.".into(),
                )),
            ][r.below(4) as usize]
                .clone(),
        ),
        33 => Model::Chat(ChatUpdate::Activity(BotActivity::Typing)),
        28 => Model::Boot("Проверка обновлений…".into()),
        30 => Model::Skill(
            [
                SkillState::NotInstalled,
                SkillState::Installing,
                SkillState::Removing,
                SkillState::Installed {
                    update_available: true,
                },
                SkillState::Installed {
                    update_available: false,
                },
                SkillState::Failed(LoadFail::Server),
            ][r.below(6) as usize],
        ),
        _ => Model::Chat(ChatUpdate::Newer {
            rows: rows(r.below(10), 200),
            more_newer: r.below(2) == 0,
        }),
    }
}

fn fuzz(desc: ScreenDesc, seed: u64, steps: usize) {
    const ROUTES: [Route; 12] = [
        Route::Boot,
        Route::Wifi,
        Route::SignIn,
        Route::Home,
        Route::Bots,
        Route::Sessions,
        Route::Chat,
        Route::Call,
        Route::Settings,
        Route::Skill,
        // Twice as likely: it is only shown while an app is set.
        Route::App,
        Route::App,
    ];
    let mut r = Rng(seed);
    let mut s = Sim::new(desc, Lang::En);
    s.check = true;
    let (w, h) = (desc.width as u32, desc.height as u32);
    let mut down = false;
    for _ in 0..steps {
        match r.below(100) {
            0..=3 => {
                s.go(ROUTES[r.below(12) as usize]);
            }
            4..=28 => s.model(random_model(&mut r)),
            29..=48 => s.tick(1 + r.below(300)),
            49..=58 => {
                let key = [Key::A, Key::B, Key::C][r.below(3) as usize];
                if r.below(8) == 0 {
                    s.long_key(key);
                } else {
                    s.key(key);
                }
            }
            59..=69 => {
                // Tap one of the live targets (or a random point).
                let t = s.targets();
                if !t.is_empty() && r.below(4) > 0 {
                    let z = t[r.below(t.len() as u32) as usize].1;
                    if !z.is_empty() {
                        s.tap(z.cx(), z.cy());
                    }
                } else {
                    s.tap(r.below(w) as i32, r.below(h) as i32);
                }
            }
            70..=79 => {
                let from = (r.below(w) as i32, r.below(h) as i32);
                let to = (from.0 + r.below(40) as i32 - 20, r.below(h) as i32);
                s.drag(
                    from,
                    to,
                    1 + r.below(6) as i32,
                    30 + r.below(300),
                    r.below(5) > 0,
                );
                down = false;
            }
            _ => {
                // Raw, possibly inconsistent touch phases.
                let phase = [
                    TouchPhase::Down,
                    TouchPhase::Move,
                    TouchPhase::Move,
                    TouchPhase::Up,
                    TouchPhase::Cancel,
                ][r.below(5) as usize];
                down = matches!(phase, TouchPhase::Down | TouchPhase::Move)
                    && (down || phase == TouchPhase::Down);
                s.touch(
                    phase,
                    r.below(w + 20) as i32 - 10,
                    r.below(h + 20) as i32 - 10,
                );
            }
        }
    }
}

#[test]
fn fuzz_core2() {
    for seed in 1..=6 {
        fuzz(ScreenDesc::CORE2_V13, seed * 0x9E37_79B9, 1500);
    }
}

#[test]
fn fuzz_other_sizes() {
    fuzz(ScreenDesc::touch_only(480, 320), 7, 1200);
    fuzz(ScreenDesc::touch_only(240, 320), 8, 1200);
    fuzz(
        ScreenDesc {
            corner_radius: 36,
            ..ScreenDesc::touch_only(240, 280)
        },
        9,
        1200,
    );
}
