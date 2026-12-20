//! Scripted interactions through the public contract: taps, drags and keys
//! in, actions and screen changes out.

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::scenes::*;
use uikit::*;
use uimodel::*;

fn core2() -> Sim {
    let mut s = Sim::new(ScreenDesc::CORE2_V13, Lang::En);
    s.check = true;
    s
}

fn open_chat(s: &mut Sim) {
    s.go(Route::Home);
    assert_eq!(s.go(Route::Bots), Some(Action::LoadBots));
    s.model(Model::Bots(Listing::Items(bots())));
    // Tapping a bot goes straight to its main chat.
    assert_eq!(s.select(0), Some(Action::OpenBot { bot: 1 }));
    assert_eq!(s.ui.route(), Route::Chat);
    s.model(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 0,
        title: "Грок".into(),
        rows: chat_rows(),
        more_older: true,
    }));
}

#[test]
fn wifi_setup_flow_by_touch() {
    let mut s = core2();
    assert_eq!(s.go(Route::Wifi), Some(Action::WifiScan));
    s.model(Model::Wifi(WifiModel::Networks(networks())));
    // A secured, unsaved network starts the acoustic transfer.
    assert_eq!(
        s.tap(160, 28 + 48 + 24),
        Some(Action::WifiPasswordBySound {
            ssid: "Домашняя сеть Ивановых на втором этаже".into()
        })
    );
    s.model(Model::Sonic(SonicModel::Invite {
        url: SONIC_URL.into(),
        qr: None,
    }));
    s.model(Model::Sonic(SonicModel::Phase(SonicPhase::Receiving(50))));
    // Back cancels listening and returns to the list.
    assert_eq!(s.back(), Some(Action::WifiCancel));
    // An open network connects directly.
    assert_eq!(
        s.tap(160, 28 + 3 * 48 + 20),
        Some(Action::WifiConnect {
            ssid: "Кофейня «Зерно» Free".into()
        })
    );
    s.model(Model::Wifi(WifiModel::Failed {
        ssid: "Кофейня «Зерно» Free".into(),
        reason: WifiFail::Timeout,
    }));
    // Key A = first button (retry), key C = other network.
    assert_eq!(
        s.key(Key::A),
        Some(Action::WifiConnect {
            ssid: "Кофейня «Зерно» Free".into()
        })
    );
    s.model(Model::Wifi(WifiModel::Failed {
        ssid: "x".into(),
        reason: WifiFail::WrongPassword,
    }));
    assert_eq!(
        s.key(Key::A),
        Some(Action::WifiPasswordBySound { ssid: "x".into() })
    );
    assert_eq!(s.back(), Some(Action::WifiCancel));
    // A saved network asks: forget / cancel / connect.
    s.model(Model::Wifi(WifiModel::Networks(networks())));
    assert_eq!(s.tap(160, 28 + 2 * 48 + 24), None);
    assert_eq!(
        s.key(Key::A),
        Some(Action::WifiForget {
            ssid: "ExampleNet".into()
        })
    );
    assert_eq!(s.tap(160, 28 + 2 * 48 + 24), None);
    assert_eq!(
        s.key(Key::C),
        Some(Action::WifiConnect {
            ssid: "ExampleNet".into()
        })
    );
    // Connected: the station normally navigates on; a fresh scan result
    // shows the list again, where key B rescans.
    s.model(Model::Wifi(WifiModel::Connected {
        ssid: "ExampleNet".into(),
    }));
    s.model(Model::Wifi(WifiModel::Networks(networks())));
    assert_eq!(s.key(Key::B), Some(Action::WifiScan));
}

#[test]
fn tap_versus_drag_and_kinetic_scroll() {
    let mut s = core2();
    s.go(Route::Wifi);
    s.model(Model::Wifi(WifiModel::Networks(networks())));
    s.actions.clear();
    // A drag scrolls and never selects a row.
    assert_eq!(s.drag((160, 190), (160, 80), 6, 120, true), None);
    assert!(s.actions.is_empty());
    // The fling keeps the list moving after the finger is gone.
    assert!(s.ui.tick_interval_ms().is_some_and(|ms| ms <= 40));
    let before = s.fb.px.clone();
    s.tick(200);
    assert_ne!(before, s.fb.px, "list did not coast");
    s.tick(3000);
    assert_eq!(s.ui.tick_interval_ms(), None, "animation never settled");
    // Small jitter (< slop) is still a tap: the last row is visible now.
    s.touch(TouchPhase::Down, 160, 190);
    s.touch(TouchPhase::Move, 162, 193);
    let a = s.touch(TouchPhase::Up, 162, 193);
    assert!(
        matches!(a, Some(Action::WifiPasswordBySound { .. })),
        "{a:?}"
    );
}

#[test]
fn pull_to_refresh() {
    let mut s = core2();
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    // A short pull does nothing…
    assert_eq!(s.drag((160, 60), (160, 100), 4, 200, true), None);
    s.tick(600);
    // …a long one reloads.
    assert_eq!(
        s.drag((160, 60), (160, 200), 6, 300, true),
        Some(Action::LoadBots)
    );
}

#[test]
fn sign_in_countdown_and_expiry() {
    let mut s = core2();
    s.go(Route::SignIn);
    s.model(Model::SignIn(SignInModel::Code {
        url: LOGIN_URL.into(),
        code: "ABCD-1234".into(),
        expires_in_s: 3,
        qr: None,
    }));
    assert_eq!(s.ui.tick_interval_ms(), Some(80));
    s.tick(3200);
    // Expired locally: a new code can be requested with key B or the button.
    assert_eq!(s.key(Key::B), Some(Action::SignInStart));
    s.model(Model::SignIn(SignInModel::Failed(SignInFail::Network)));
    assert_eq!(s.select(0), Some(Action::SignInStart));
    s.model(Model::SignIn(SignInModel::Failed(SignInFail::Network)));
    // "Wi‑Fi" leads to the network list (and scans).
    assert_eq!(s.select(1), Some(Action::WifiScan));
    assert_eq!(s.ui.route(), Route::Wifi);
    assert_eq!(s.back(), None);
    assert_eq!(s.ui.route(), Route::SignIn);
}

#[test]
fn home_shortcuts_and_app_surface() {
    let mut s = core2();
    s.go(Route::Home);
    assert_eq!(s.ui.app_surface(), None);
    assert_eq!(s.key(Key::B), Some(Action::OpenMainChat));
    // The station answers with the chat: the UI follows.
    s.model(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 0,
        title: "Грок".into(),
        rows: chat_rows(),
        more_older: false,
    }));
    assert_eq!(s.ui.route(), Route::Chat);
    assert_eq!(s.back(), Some(Action::CloseChat));
    assert_eq!(s.ui.route(), Route::Home);
    assert_eq!(s.key(Key::C), Some(Action::LoadSettings));
    s.back();
    // A windowed app owns the body; touches inside go to the app.
    s.model(Model::Home(HomeModel {
        app: Some(HomeApp {
            name: "Часы".into(),
            fullscreen: false,
        }),
        unread: 0,
    }));
    let surf = s.ui.app_surface().unwrap();
    assert_eq!(surf.rect, Rect::new(0, 28, 320, 212));
    assert_eq!(
        s.touch(TouchPhase::Down, 100, 120),
        Some(Action::AppTouch {
            phase: TouchPhase::Down,
            x: 100,
            y: 120
        })
    );
    assert_eq!(
        s.touch(TouchPhase::Up, 100, 120),
        Some(Action::AppTouch {
            phase: TouchPhase::Up,
            x: 100,
            y: 120
        })
    );
    // A toast covers the surface: it is withdrawn, and handed back with a
    // new generation when the toast is gone.
    s.model(Model::Toast(ToastKind::Info, "привет".into()));
    assert_eq!(s.ui.app_surface(), None);
    s.tick(4000);
    let again = s.ui.app_surface().unwrap();
    assert_ne!(again.generation, surf.generation);
    // Fullscreen: the UI draws nothing; a swipe from the top edge opens the chats.
    s.model(Model::Home(HomeModel {
        app: Some(HomeApp {
            name: "Часы".into(),
            fullscreen: true,
        }),
        unread: 0,
    }));
    assert_eq!(s.ui.app_surface().unwrap().rect, Rect::new(0, 0, 320, 240));
    assert_eq!(
        s.drag((160, 4), (160, 60), 4, 100, true),
        Some(Action::LoadBots)
    );
    assert_eq!(s.ui.route(), Route::Bots);
}

#[test]
fn chat_dictation_tap_and_hold() {
    let mut s = core2();
    open_chat(&mut s);
    // Tap latches recording; "Done" stops it.
    assert_eq!(s.select(0), Some(Action::DictateStart));
    s.tick(2000);
    assert_eq!(s.select(1), Some(Action::DictateStop));
    s.model(Model::Dictation(DictationModel::Result(
        "привет бот".into(),
    )));
    // Redo, then cancel while recording.
    assert_eq!(s.select(1), Some(Action::DictateStart));
    assert_eq!(s.select(0), Some(Action::DictateCancel));
    // Hold-to-talk with the finger: release stops.
    let r = s.targets()[0].1;
    assert_eq!(
        s.touch(TouchPhase::Down, r.cx(), r.cy()),
        Some(Action::DictateStart)
    );
    s.tick(900);
    assert_eq!(
        s.touch(TouchPhase::Up, r.cx(), r.cy()),
        Some(Action::DictateStop)
    );
    s.model(Model::Dictation(DictationModel::Result(
        "привет бот".into(),
    )));
    assert_eq!(s.key(Key::C), Some(Action::SendText("привет бот".into())));
    // Hold-to-talk with key B.
    assert_eq!(
        s.ev(Event::Key {
            key: Key::B,
            down: true
        }),
        Some(Action::DictateStart)
    );
    s.tick(700);
    assert_eq!(
        s.ev(Event::Key {
            key: Key::B,
            down: false
        }),
        Some(Action::DictateStop)
    );
    s.model(Model::Dictation(DictationModel::Failed(
        DictationFail::NoSpeech,
    )));
    assert_eq!(s.key(Key::A), None);
    assert_eq!(s.back(), Some(Action::CloseChat));
}

#[test]
fn chat_pages_older_rows_on_demand() {
    let mut s = core2();
    open_chat(&mut s);
    s.actions.clear();
    // Scroll to the top: the UI asks once for older rows.
    for _ in 0..6 {
        s.drag((160, 60), (160, 170), 4, 200, true);
        s.tick(400);
    }
    let asks: Vec<_> = s
        .actions
        .iter()
        .filter(|a| matches!(a, Action::ChatLoadOlder { .. }))
        .collect();
    assert_eq!(asks, [&Action::ChatLoadOlder { before: 1 }]);
    // More than a window of older rows: the window stays bounded and the
    // newest rows are dropped, to be fetched again on the way down.
    let older: Vec<ChatRow> = (0..40)
        .map(|i| ChatRow {
            id: 100 + i,
            kind: RowKind::User,
            text: format!("старое сообщение №{i}"),
            pending: false,
        })
        .collect();
    s.model(Model::Chat(ChatUpdate::Older {
        rows: older,
        more_older: false,
    }));
    s.actions.clear();
    for _ in 0..40 {
        s.drag((160, 170), (160, 50), 4, 100, true);
        s.tick(300);
    }
    assert!(
        s.actions
            .iter()
            .any(|a| matches!(a, Action::ChatLoadNewer { .. })),
        "{:?}",
        s.actions
    );
}

#[test]
fn call_half_duplex_controls() {
    let mut s = core2();
    open_chat(&mut s);
    assert_eq!(
        s.key(Key::C),
        Some(Action::CallStart { bot: 1, session: 0 })
    );
    assert_eq!(s.ui.route(), Route::Call);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    // Nothing to interrupt while it is the user's turn.
    assert_eq!(s.tap(160, 80), None);
    assert_eq!(s.key(Key::A), Some(Action::CallMute(true)));
    assert_eq!(s.key(Key::A), Some(Action::CallMute(false)));
    s.model(Model::Call(CallModel {
        phase: CallPhase::Speaking,
        muted: false,
    }));
    assert_eq!(s.tap(160, 80), Some(Action::CallInterrupt));
    assert_eq!(s.key(Key::B), Some(Action::CallInterrupt));
    assert_eq!(s.key(Key::C), Some(Action::CallHangUp));
    assert_eq!(s.ui.route(), Route::Chat);
    // A call ended by the other side returns to the chat by itself.
    s.key(Key::C);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Ended(CallEnd::ByBot),
        muted: false,
    }));
    s.tick(2500);
    assert_eq!(s.ui.route(), Route::Chat);
}

#[test]
fn without_keys_the_dock_does_their_work() {
    let desc = ScreenDesc::touch_only(240, 320);
    let mut s = Sim::new(desc, Lang::En);
    s.check = true;
    s.go(Route::Home);
    let bot = s.find("Bot").expect("the dock's bot button");
    assert_eq!(s.tap(bot.cx(), bot.cy()), Some(Action::OpenMainChat));
    let chats = s.find("Chats").expect("the dock's chats button");
    assert_eq!(s.tap(chats.cx(), chats.cy()), Some(Action::LoadBots));
    assert_eq!(s.ui.route(), Route::Bots);
    s.back();
    // The home app sits above the dock, whatever its manifest asks for: where the
    // frontend says it does.
    s.model(Model::Home(HomeModel {
        app: Some(HomeApp {
            name: "Часы".into(),
            fullscreen: true,
        }),
        unread: 0,
    }));
    let surf = s.ui.app_surface().unwrap();
    assert_eq!(
        Some(surf.rect),
        <ui_touch_rect::Ui as Frontend>::app_areas(&desc).home
    );
    assert_eq!(surf.rect, Rect::new(0, 28, 240, 232));
    let bot = s.find("Bot").expect("the dock stays");
    assert_eq!(s.tap(bot.cx(), bot.cy()), Some(Action::OpenMainChat));
    // The status bar over the app opens the chats, as on the Core2.
    assert_eq!(s.tap(60, 14), Some(Action::LoadBots));
}

#[test]
fn call_full_duplex_has_no_interrupt() {
    let mut s = Sim::new(ScreenDesc::touch_only(480, 320), Lang::En);
    s.check = true;
    open_chat(&mut s);
    assert_eq!(s.select(1), Some(Action::CallStart { bot: 1, session: 0 }));
    s.model(Model::Call(CallModel {
        phase: CallPhase::Speaking,
        muted: false,
    }));
    assert_eq!(s.targets().len(), 2);
    assert_eq!(s.tap(240, 100), None);
    assert_eq!(s.select(1), Some(Action::CallHangUp));
}

#[test]
fn permission_prompt_blocks_and_replies() {
    let mut s = core2();
    open_chat(&mut s);
    let req = PermissionRequest {
        id: 42,
        kind: PermissionKind::Exec,
        detail: "rm -rf /sd/tmp".into(),
    };
    s.model(Model::Permission(Some(req.clone())));
    // The chat underneath does not react.
    assert_eq!(s.targets().len(), 3);
    assert_eq!(
        s.key(Key::B),
        Some(Action::PermissionReply {
            id: 42,
            reply: PermissionReply::Once
        })
    );
    s.model(Model::Permission(Some(req.clone())));
    assert_eq!(
        s.select(0),
        Some(Action::PermissionReply {
            id: 42,
            reply: PermissionReply::Deny
        })
    );
    s.model(Model::Permission(Some(req)));
    assert_eq!(
        s.select(2),
        Some(Action::PermissionReply {
            id: 42,
            reply: PermissionReply::Always
        })
    );
    // Withdrawn by the station.
    s.model(Model::Permission(Some(PermissionRequest {
        id: 43,
        kind: PermissionKind::Screen,
        detail: String::new(),
    })));
    s.model(Model::Permission(None));
    assert_eq!(s.select(1), Some(Action::CallStart { bot: 1, session: 0 }));
}

#[test]
fn settings_actions() {
    let mut s = core2();
    s.go(Route::Home);
    assert_eq!(s.key(Key::C), Some(Action::LoadSettings));
    s.model(Model::Settings(settings()));
    // Rows are found by what they say, never by position.
    assert_eq!(s.stepper("Volume", true), Some(Action::SetVolume(80)));
    assert_eq!(s.stepper("Volume", false), Some(Action::SetVolume(70)));
    assert_eq!(
        s.stepper("Brightness", false),
        Some(Action::SetBrightness(50))
    );
    assert_eq!(s.select_text("Bot access"), None);
    assert_eq!(
        s.key(Key::B),
        Some(Action::SetPermissionMode(PermissionMode::Always))
    );
    assert_eq!(s.ui.lang(), Lang::En);
    // Home screen: nothing to switch while the built-in clock is active…
    assert_eq!(s.select_text("Home screen"), None);
    assert!(s.shows("Home screen"), "no dialog for the clock");
    // …with a home app set, the row leads back to the clock.
    s.model(Model::Home(HomeModel {
        app: Some(HomeApp {
            name: "Clock & weather".into(),
            fullscreen: true,
        }),
        unread: 0,
    }));
    assert_eq!(s.select_text("Home screen"), None);
    assert_eq!(s.key(Key::A), None, "keep the app");
    assert_eq!(s.select_text("Home screen"), None);
    assert_eq!(s.key(Key::C), Some(Action::HomeUseClock));
    s.model(Model::Home(HomeModel::default()));
    assert_eq!(s.select_text("Reboot"), None);
    assert_eq!(s.key(Key::A), None, "cancel");
    assert_eq!(s.select_text("Reboot"), None);
    assert_eq!(s.key(Key::C), Some(Action::Reboot));
    // Account page: the label comes first, then the address.
    assert_eq!(s.select_text("Account"), None);
    let label = s.find("Signed in as").unwrap();
    let who = s.find("alexandra.sample@example.com").unwrap();
    assert!(label.bottom() <= who.y, "label first: {label:?} {who:?}");
    // Sign out needs a confirmation, which has a title of its own under
    // the title of the page it belongs to.
    assert_eq!(s.select_text("Sign out"), None);
    assert!(s.find("Sign out?").is_some());
    assert!(s.find("Account").is_some() && s.find("Settings").is_none());
    assert_eq!(s.select_text("Cancel"), None);
    assert_eq!(s.select_text("Sign out"), None);
    assert_eq!(s.key(Key::C), Some(Action::SignOut));
    // Back from the account page, then out of settings.
    s.back();
    assert_eq!(s.ui.route(), Route::Settings);
    s.back();
    assert_eq!(s.ui.route(), Route::Home);
}

#[test]
fn skill_offer_after_sign_in() {
    let mut s = core2();
    assert_eq!(s.go(Route::Skill), None);
    // Key A / left button = not now, key C / right button = yes.
    assert_eq!(s.key(Key::C), Some(Action::SkillInstall));
    assert_eq!(s.key(Key::C), None, "busy");
    assert!(s.ui.tick_interval_ms().is_some(), "spinner");
    s.model(Model::Skill(SkillState::Failed(LoadFail::Server)));
    assert_eq!(s.key(Key::C), Some(Action::SkillInstall));
    s.model(Model::Skill(SkillState::Installed {
        update_available: false,
    }));
    // During setup the confirmation has no buttons; the station moves on.
    assert!(s.targets().is_empty());
    assert_eq!(s.ui.tick_interval_ms(), None);
    s.go(Route::Home);
    // Declining.
    s.model(Model::Skill(SkillState::NotInstalled));
    s.go(Route::Skill);
    assert_eq!(s.key(Key::A), Some(Action::SkillSkip));
    // From settings the row shows the state and opens the same page;
    // "not now" simply returns.
    s.go(Route::Home);
    s.key(Key::C);
    s.model(Model::Settings(settings()));
    assert_eq!(s.select_text("Bot skill"), None);
    assert_eq!(s.ui.route(), Route::Skill);
    assert_eq!(s.select_text("Not now"), Some(Action::SkillSkip));
    assert_eq!(s.ui.route(), Route::Settings);
    s.model(Model::Skill(SkillState::Installed {
        update_available: false,
    }));
    s.select_text("Bot skill");
    assert_eq!(s.select_text("Remove"), Some(Action::SkillRemove));
    assert_eq!(s.back(), None);
    assert_eq!(s.ui.route(), Route::Settings);
}

#[test]
fn bot_avatars_arrive_separately_and_repaint_only_what_shows_them() {
    let mut s = core2();
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    // Without any avatar the list already shows name-derived characters.
    let before = s.fb.px.clone();
    // A generated avatar for the first bot: only the list body repaints.
    s.ui.handle(Event::Model(Model::BotAvatar {
        bot: 1,
        avatar: Avatar::generated("agent-1", "star", "red"),
    }));
    let d = s.render();
    assert_eq!(d.rects(), &[Rect::new(0, 28, 320, 212)]);
    assert_ne!(before, s.fb.px);
    // The same avatar again changes nothing.
    s.ui.handle(Event::Model(Model::BotAvatar {
        bot: 1,
        avatar: Avatar::generated("agent-1", "star", "red"),
    }));
    assert!(!s.ui.needs_render());
    // An avatar for a bot that is not on screen (or not listed yet) is kept quietly…
    s.go(Route::Home);
    s.render();
    s.painted = 0;
    s.model(Model::BotAvatar {
        bot: 2,
        avatar: Avatar::Default,
    });
    s.model(Model::BotAvatar {
        bot: 77,
        avatar: Avatar::generated("x", "", ""),
    });
    assert_eq!(s.painted, 0);
    // …and the chat header and the call screen show the bot's face: a late
    // image for the open chat repaints it.
    s.go(Route::Bots);
    s.select(0);
    s.model(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 0,
        title: "Грок".into(),
        rows: chat_rows(),
        more_older: false,
    }));
    let with_star = s.fb.px.clone();
    let px: Vec<u16> = vec![0x07E0; 16 * 16];
    s.model(Model::BotAvatar {
        bot: 1,
        avatar: Avatar::Image(AvatarImage {
            size: 16,
            pixels: px.into(),
        }),
    });
    assert_ne!(
        with_star, s.fb.px,
        "chat header did not pick up the new avatar"
    );
    // The header avatar sits left of the title and is green now.
    let green = (30..60).any(|x| (4..24).any(|y| s.fb.px[y * 320 + x] == 0x07E0));
    assert!(green);
    // A malformed image (wrong pixel count) falls back to the mark instead of panicking.
    s.model(Model::BotAvatar {
        bot: 1,
        avatar: Avatar::Image(AvatarImage {
            size: 40,
            pixels: vec![0u16; 7].into(),
        }),
    });
    s.select(1);
    assert_eq!(s.ui.route(), Route::Call);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Speaking,
        muted: false,
    }));
}

#[test]
fn threads_are_reached_from_the_chat_header() {
    let mut s = core2();
    open_chat(&mut s);
    // One session only: dictate and call, nothing else.
    assert_eq!(s.targets().len(), 2);
    // The station reports more sessions: the header gains the threads button.
    s.model(Model::Sessions(Listing::Items(sessions())));
    assert_eq!(s.targets().len(), 3);
    assert_eq!(s.select(2), None);
    assert_eq!(s.ui.route(), Route::Sessions);
    // Pull to refresh reloads the sessions of this bot.
    assert_eq!(
        s.drag((160, 60), (160, 200), 6, 300, true),
        Some(Action::LoadSessions { bot: 1 })
    );
    s.model(Model::Sessions(Listing::Items(sessions())));
    s.tick(600);
    // Choosing a thread returns to the chat screen with that session.
    assert_eq!(s.select(3), Some(Action::OpenChat { bot: 1, session: 3 }));
    assert_eq!(s.ui.route(), Route::Chat);
    s.model(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 3,
        title: "#general".into(),
        rows: chat_rows(),
        more_older: false,
    }));
    // Back leaves the chat for the bots list (not the threads list).
    assert_eq!(s.back(), Some(Action::CloseChat));
    assert_eq!(s.ui.route(), Route::Bots);
    // Back from the threads list returns to the chat without an action.
    s.select(0);
    s.model(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 0,
        title: "Грок".into(),
        rows: chat_rows(),
        more_older: false,
    }));
    s.model(Model::Sessions(Listing::Items(sessions())));
    s.select(2);
    assert_eq!(s.back(), None);
    assert_eq!(s.ui.route(), Route::Chat);
}

#[test]
fn a_station_that_answers_open_bot_with_sessions_still_works() {
    let mut s = core2();
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    assert_eq!(s.select(0), Some(Action::OpenBot { bot: 1 }));
    // Old-style answer: the session list. The UI asks for the main one.
    let a = s.ev(Event::Model(Model::Sessions(Listing::Items(sessions()))));
    assert_eq!(a, Some(Action::OpenChat { bot: 1, session: 0 }));
    s.model(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 0,
        title: "Грок".into(),
        rows: chat_rows(),
        more_older: false,
    }));
    // Once the chat is open, further session updates ask for nothing.
    assert_eq!(
        s.ev(Event::Model(Model::Sessions(Listing::Items(sessions())))),
        None
    );
}

#[test]
fn sign_in_codes_of_any_shape_fit() {
    for desc in [ScreenDesc::CORE2_V13, ScreenDesc::touch_only(240, 320)] {
        for code in [
            "482915",
            "123 456",
            "ABCD-1234",
            "12345678",
            "A1B2C3D4E",
            "7",
            "",
        ] {
            let mut s = Sim::new(desc, Lang::En);
            s.check = true;
            s.go(Route::SignIn);
            s.model(Model::SignIn(SignInModel::Code {
                url: LOGIN_URL.into(),
                code: code.into(),
                expires_in_s: 60,
                qr: None,
            }));
            // On paged layouts also look at the code page.
            if !s.targets().is_empty() {
                s.select(0);
            }
            assert!(!s.fb.px.contains(&0xF81F));
        }
    }
}

#[test]
fn new_messages_pill_appears_when_scrolled_up_and_jumps_to_the_end() {
    let mut s = core2();
    open_chat(&mut s);
    let has_pill = |s: &mut Sim| s.targets().iter().any(|t| t.0 == 10);
    let bot = |id| {
        Model::Chat(ChatUpdate::Upsert(ChatRow {
            id,
            kind: RowKind::Bot,
            text: "ещё одно сообщение".into(),
            pending: false,
        }))
    };
    // At the end new rows simply appear.
    s.model(bot(50));
    assert!(!has_pill(&mut s));
    // Scrolled up, they are announced instead of moving the text.
    s.drag((160, 60), (160, 160), 5, 300, true);
    s.tick(1200);
    s.model(bot(51));
    s.model(bot(52));
    // Tool rows are not part of the transcript and are not counted.
    s.model(Model::Chat(ChatUpdate::Upsert(ChatRow {
        id: 53,
        kind: RowKind::Tool,
        text: "ls".into(),
        pending: false,
    })));
    let pill = s.targets().into_iter().find(|t| t.0 == 10).expect("pill").1;
    s.actions.clear();
    assert_eq!(s.tap(pill.cx(), pill.cy()), None);
    assert!(!has_pill(&mut s));
    assert!(s.actions.is_empty(), "{:?}", s.actions);
    // Scrolling down by hand clears it as well.
    s.drag((160, 60), (160, 160), 5, 300, true);
    s.tick(1200);
    s.model(bot(54));
    assert!(has_pill(&mut s));
    for _ in 0..4 {
        // (beside the pill: a touch that starts on it presses it)
        s.drag((30, 160), (30, 50), 5, 200, true);
        s.tick(600);
    }
    assert!(!has_pill(&mut s));
}

#[test]
fn tool_rows_are_hidden_unless_asked_for() {
    let open = |rows: Vec<ChatRow>| {
        let mut s = core2();
        open_chat(&mut s);
        s.model(Model::Chat(ChatUpdate::Open {
            bot: 1,
            session: 0,
            title: "Грок".into(),
            rows,
            more_older: false,
        }));
        s
    };
    let mut with = open(chat_rows());
    let mut without = open(
        chat_rows()
            .into_iter()
            .filter(|r| r.kind != RowKind::Tool)
            .collect(),
    );
    with.render();
    without.render();
    assert!(with.fb.px == without.fb.px, "tool rows must not be drawn");
    with.model(Model::ShowToolRows(true));
    with.drag((160, 60), (160, 160), 5, 300, true);
    with.tick(1200);
    without.drag((160, 60), (160, 160), 5, 300, true);
    without.tick(1200);
    with.render();
    without.render();
    assert!(with.fb.px != without.fb.px, "the debug switch shows them");
}

#[test]
fn touch_targets_are_large_enough_on_core2() {
    for scene in SCENES {
        let mut sim = build(scene, ScreenDesc::CORE2_V13, false);
        for (id, r) in sim.ui.targets() {
            if r.is_empty() || r.h < 30 && r.y <= 28 + 190 && r.bottom() >= 218 {
                continue; // scrolled out or clipped by the list viewport
            }
            assert!(
                r.w >= 40 && r.h >= 36 || r.bottom() >= 216 || r.y <= 30,
                "{}: target {id:#x} is only {}x{}",
                scene.name,
                r.w,
                r.h
            );
        }
    }
}

#[test]
fn hidden_screens_update_without_repainting() {
    let mut s = core2();
    s.go(Route::Home);
    s.render();
    s.painted = 0;
    s.model(Model::Bots(Listing::Items(bots())));
    s.model(Model::Wifi(WifiModel::Networks(networks())));
    s.model(Model::Settings(settings()));
    s.model(Model::AudioLevel {
        mic: 50,
        speaker: 0,
    });
    assert_eq!(s.painted, 0);
    assert!(!s.ui.needs_render());
    // The data is there when the screen opens.
    s.go(Route::Bots);
    assert_eq!(s.select(0), Some(Action::OpenBot { bot: 1 }));
}

#[test]
fn status_change_repaints_only_the_bar() {
    let mut s = core2();
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    s.model(Model::Status(status()));
    let a = s.ui.handle(Event::Model(Model::Status(Status {
        time: Some((14, 33)),
        ..status()
    })));
    assert_eq!(a, None);
    let dirty = s.render();
    assert_eq!(dirty.rects(), &[Rect::new(0, 0, 320, 28)]);
    // The same status again: nothing to do.
    s.ui.handle(Event::Model(Model::Status(Status {
        time: Some((14, 33)),
        ..status()
    })));
    assert!(!s.ui.needs_render());
}

#[test]
fn animation_regions_are_small() {
    // Spinner: one 26x26 rectangle per frame.
    let mut s = core2();
    s.go(Route::Bots);
    s.tick(400);
    s.ui.handle(Event::Tick(s.now + 80));
    s.now += 80;
    let d = s.render();
    assert_eq!(d.rects().len(), 1);
    assert!(d.area() <= 26 * 26, "{:?}", d.rects());
    // Level meter while dictating.
    let mut s = core2();
    open_chat(&mut s);
    s.select(0);
    s.tick(500);
    s.ui.handle(Event::Model(Model::AudioLevel {
        mic: 70,
        speaker: 0,
    }));
    let d = s.render();
    assert!(d.area() <= 240 * 32, "{:?}", d.rects());
    // Call ring.
    s.select(0);
    s.select(1);
    assert_eq!(s.ui.route(), Route::Call);
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    s.ui.handle(Event::Model(Model::AudioLevel {
        mic: 90,
        speaker: 0,
    }));
    let d = s.render();
    assert!(d.area() <= 104 * 104, "{:?}", d.rects());
}

// ---------------------------------------------------------------------------
// Foreground apps
// ---------------------------------------------------------------------------

fn snake(fullscreen: bool) -> Model {
    Model::App(Some(AppModel {
        name: "Snake".into(),
        fullscreen,
    }))
}

fn key_edge(s: &mut Sim, key: Key, down: bool) -> Option<Action> {
    s.ev(Event::Key { key, down })
}

fn app_key(key: Key, phase: KeyPhase) -> Option<Action> {
    Some(Action::AppKey { key, phase })
}

#[test]
fn foreground_app_route_surface_and_input() {
    let mut s = core2();
    s.go(Route::Home);
    assert!(s.ui.home_visible(), "with or without a home app");
    s.go(Route::Bots);
    assert!(!s.ui.home_visible());
    s.model(Model::Bots(Listing::Items(bots())));
    // Without an app there is nothing to show.
    assert_eq!(s.go(Route::App), None);
    assert_eq!(s.ui.route(), Route::Bots);
    // Naming the app does not navigate; `Go(App)` puts it on top of what shows.
    s.model(snake(false));
    assert_eq!(s.ui.route(), Route::Bots);
    assert_eq!(s.ui.app_surface(), None);
    assert_eq!(s.go(Route::App), None);
    assert_eq!(s.ui.route(), Route::App);
    let surf = s.ui.app_surface().unwrap();
    assert_eq!(surf.rect, Rect::new(0, 28, 320, 212));
    assert_eq!(surf.owner, AppOwner::Foreground);
    assert!(s.find("Snake").is_some(), "the status bar names the app");
    // Touches inside the surface are the app's.
    for phase in [TouchPhase::Down, TouchPhase::Move, TouchPhase::Up] {
        assert_eq!(
            s.touch(phase, 100, 120),
            Some(Action::AppTouch {
                phase,
                x: 100,
                y: 120
            })
        );
    }
    // A touch that began on the status bar is not the app's.
    assert_eq!(s.touch(TouchPhase::Down, 160, 10), None);
    assert_eq!(s.touch(TouchPhase::Move, 160, 100), None);
    assert_eq!(s.touch(TouchPhase::Up, 160, 100), None);
    // Keys A and B go edge by edge, however long they are held.
    assert_eq!(
        key_edge(&mut s, Key::A, true),
        app_key(Key::A, KeyPhase::Down)
    );
    let n = s.actions.len();
    s.tick(2000);
    assert_eq!(s.actions.len(), n, "no long press on A");
    assert_eq!(s.ui.route(), Route::App);
    assert_eq!(
        key_edge(&mut s, Key::A, false),
        app_key(Key::A, KeyPhase::Up)
    );
    assert_eq!(
        key_edge(&mut s, Key::B, true),
        app_key(Key::B, KeyPhase::Down)
    );
    assert_eq!(
        key_edge(&mut s, Key::B, false),
        app_key(Key::B, KeyPhase::Up)
    );
    // Key C has a system long press: a short press arrives as a click
    // when it is released, never earlier.
    assert_eq!(key_edge(&mut s, Key::C, true), None);
    s.tick(120);
    assert_eq!(
        key_edge(&mut s, Key::C, false),
        app_key(Key::C, KeyPhase::Click)
    );
    // A toast covers the surface; afterwards the app repaints.
    s.model(Model::Toast(ToastKind::Info, "hello".into()));
    assert_eq!(s.ui.app_surface(), None);
    s.tick(4000);
    assert_ne!(s.ui.app_surface().unwrap().generation, surf.generation);
    // Fullscreen: the whole screen, and nothing of the UI on it.
    s.model(snake(true));
    let full = s.ui.app_surface().unwrap();
    assert_eq!(full.rect, Rect::new(0, 0, 320, 240));
    assert!(s.ui.text_runs().is_empty() && s.targets().is_empty());
    // Leaving returns to where the user was; the app stays known and can
    // be shown again.
    s.model(snake(false));
    assert_eq!(s.back(), Some(Action::AppHide));
    assert_eq!(s.ui.route(), Route::Bots);
    assert_eq!(s.ui.app_surface(), None);
    s.go(Route::App);
    assert_eq!(s.ui.route(), Route::App);
    // The app ended: the route closes by itself.
    s.model(Model::App(None));
    assert_eq!(s.ui.route(), Route::Bots);
    assert_eq!(s.go(Route::App), None);
    assert_eq!(s.ui.route(), Route::Bots);
    // The same surface call tells a home app apart.
    s.go(Route::Home);
    s.model(Model::Home(HomeModel {
        app: Some(HomeApp {
            name: "Clock".into(),
            fullscreen: false,
        }),
        unread: 0,
    }));
    assert_eq!(s.ui.app_surface().unwrap().owner, AppOwner::Home);
    // An app shown as the only screen still has somewhere to go back to.
    s.model(snake(true));
    s.go(Route::App);
    s.model(Model::App(None));
    assert_eq!(s.ui.route(), Route::Home);
}

#[test]
fn the_user_can_always_leave_or_stop_an_app_on_the_core2() {
    // The app in these tests never reacts to anything.
    let stop = Some(Action::AppStop {
        name: "Snake".into(),
    });
    let mut s = core2();
    s.go(Route::Home);
    s.model(snake(false));
    s.go(Route::App);
    // Windowed: the status bar is the system's — back, and the app menu.
    s.open_app_menu();
    assert!(s.shows("Stop app") && s.shows("Hide"));
    assert_eq!(s.ui.app_surface(), None, "the menu covers the app");
    assert_eq!(s.select_text("Cancel"), None);
    assert!(s.ui.app_surface().is_some());
    s.open_app_menu();
    assert_eq!(s.select_text("Stop app"), stop);
    assert_eq!(s.ui.route(), Route::Home);
    assert_eq!(s.go(Route::App), None, "the stopped app is forgotten");
    assert_eq!(s.ui.route(), Route::Home);

    // Fullscreen: a swipe down from the top edge is the system's and is
    // never forwarded.
    s.model(snake(true));
    s.go(Route::App);
    let n = s.actions.len();
    s.drag((160, 4), (160, 60), 4, 100, true);
    assert_eq!(s.actions.len(), n, "no part of the swipe reaches the app");
    assert!(s.shows("Stop app"));
    assert!(s.find("Snake").is_some(), "the menu brings the bar along");
    assert_eq!(s.select_text("Hide"), Some(Action::AppHide));
    assert_eq!(s.ui.route(), Route::Home);
    // Holding C opens the same menu; the app sees nothing of that press.
    s.go(Route::App);
    let n = s.actions.len();
    s.long_key(Key::C);
    assert_eq!(s.actions.len(), n);
    assert!(s.shows("Stop app"));
    // In the menu the keys are under their buttons: A cancel, B hide, C stop.
    assert_eq!(s.key(Key::A), None);
    assert!(s.ui.app_surface().is_some());
    s.long_key(Key::C);
    assert_eq!(s.key(Key::C), stop);
    assert_eq!(s.ui.route(), Route::Home);
    // A key the app held when the menu came is still released for it.
    s.model(snake(true));
    s.go(Route::App);
    assert_eq!(
        key_edge(&mut s, Key::A, true),
        app_key(Key::A, KeyPhase::Down)
    );
    s.drag((160, 4), (160, 60), 4, 100, true);
    assert!(s.shows("Stop app"));
    assert_eq!(
        key_edge(&mut s, Key::A, false),
        app_key(Key::A, KeyPhase::Up)
    );
}

#[test]
fn the_home_keys_stay_the_systems_with_a_home_app() {
    let mut s = core2();
    s.go(Route::Home);
    s.model(Model::Home(HomeModel {
        app: Some(HomeApp {
            name: "Часы".into(),
            fullscreen: false,
        }),
        unread: 0,
    }));
    assert_eq!(s.key(Key::B), Some(Action::OpenMainChat));
}

#[test]
fn a_hidden_app_is_found_and_stopped_from_settings() {
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Settings);
    s.model(Model::Settings(settings()));
    let rows = s.targets().len();
    s.model(snake(true));
    assert_eq!(s.targets().len(), rows + 1, "the App row appears");
    assert_eq!(s.select_text("App"), None);
    assert!(s.shows("Running in the background."));
    assert_eq!(s.select_text("Open"), None);
    assert_eq!(s.ui.route(), Route::App);
    assert!(s.ui.app_surface().is_some());
    // Leaving returns to Settings.
    s.open_app_menu();
    assert_eq!(s.select_text("Hide"), Some(Action::AppHide));
    assert_eq!(s.ui.route(), Route::Settings);
    assert_eq!(s.select_text("App"), None);
    assert_eq!(
        s.select_text("Stop app"),
        Some(Action::AppStop {
            name: "Snake".into()
        })
    );
    assert_eq!(s.targets().len(), rows, "the row is gone with the app");
    assert_eq!(s.go(Route::App), None);
    assert_eq!(s.ui.route(), Route::Settings);
}

// ---------------------------------------------------------------------------
// Time zone, wake word
// ---------------------------------------------------------------------------

#[test]
fn time_zone_editor_reaches_every_zone_in_a_few_presses() {
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Settings);
    s.model(Model::Settings(settings()));
    s.model(Model::UtcOffset(180));
    assert_eq!(s.select_text("Time zone"), None);
    assert!(s.find("UTC+3").is_some());
    // The station's value is shown as it comes (clamped to the range).
    s.model(Model::UtcOffset(-5000));
    assert!(s.find("UTC−12").is_some());
    assert_eq!(s.stepper("1 hour", false), None, "already at the end");
    s.model(Model::UtcOffset(0));
    assert!(s.find("UTC+0").is_some());
    let mut cur = 0i16;
    // Real zones, including the odd ones and both ends.
    for (target, text) in [
        (840, "UTC+14"),
        (-720, "UTC−12"),
        (345, "UTC+5:45"),
        (-570, "UTC−9:30"),
        (765, "UTC+12:45"),
        (-210, "UTC−3:30"),
        (330, "UTC+5:30"),
        (0, "UTC+0"),
    ] {
        let mut presses = 0;
        while cur != target {
            let d = target - cur;
            let (label, step) = if d.abs() >= 60 {
                ("1 hour", 60 * d.signum())
            } else {
                ("15 min", 15 * d.signum())
            };
            cur = (cur + step).clamp(-720, 840);
            assert_eq!(
                s.stepper(label, step > 0),
                Some(Action::SetUtcOffset(cur)),
                "towards {text}"
            );
            presses += 1;
        }
        assert!(presses <= 29, "{text}: {presses} presses");
        assert!(s.find(text).is_some(), "{text}");
    }
    // Back on the list the row shows the value.
    s.model(Model::UtcOffset(-330));
    s.back();
    assert_eq!(s.select_text("Time zone"), None);
    assert!(s.find("UTC−5:30").is_some());
}

#[test]
fn wake_word_rows_are_optional() {
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Settings);
    s.model(Model::Settings(settings()));
    let rows = s.targets().len();
    s.model(Model::WakeWord(Some(WakeSettings {
        enabled: false,
        sensitivity: WakeSensitivity::Default,
        action: WakeAction::Call,
    })));
    assert_eq!(s.targets().len(), rows + 3);
    // Switching it on asks first, and says what leaves the device.
    assert_eq!(s.select_text("Hey Grok"), None);
    assert!(s.find("speech service").is_some() || s.shows("Turn on"));
    assert_eq!(s.select_text("Cancel"), None);
    assert_eq!(s.select_text("Hey Grok"), None);
    assert_eq!(s.select_text("Turn on"), Some(Action::SetWakeWord(true)));
    // Switching it off needs no question.
    assert_eq!(s.select_text("Hey Grok"), Some(Action::SetWakeWord(false)));
    assert_eq!(s.select_text("Sensitivity"), None);
    assert_eq!(
        s.select_text("Strict"),
        Some(Action::SetWakeSensitivity(WakeSensitivity::Strict))
    );
    // Back on the list, with the new value in the row.
    assert_eq!(s.select_text("Sensitivity"), None);
    assert_eq!(
        s.select_text("Relaxed"),
        Some(Action::SetWakeSensitivity(WakeSensitivity::Relaxed))
    );
    // No wake word on this station: no rows.
    s.model(Model::WakeWord(None));
    assert_eq!(s.targets().len(), rows);
}

fn wake_call() -> Model {
    Model::WakeCall(Some(WakeCall {
        bot: 1,
        name: "Грок".into(),
        seconds: 3,
        kind: WakeAction::Call,
    }))
}

#[test]
fn wake_call_countdown_cancels_or_calls() {
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    // The listening indicator costs the status bar, nothing else.
    s.ui.handle(Event::Model(Model::WakeListening(true)));
    let dirty = s.ui.render(&mut s.fb).unwrap();
    assert!(!dirty.is_empty() && dirty.rects().iter().all(|r| r.bottom() <= 28));
    // The countdown shows on top of whatever is there and is modal.
    assert_eq!(s.ev(Event::Model(wake_call())), None);
    assert!(s.shows("Calling Грок…") && s.shows("Tap to cancel"));
    assert_eq!(s.ui.tick_interval_ms(), Some(100));
    let n = s.actions.len();
    s.tick(2000);
    assert_eq!(s.actions.len(), n);
    // A touch anywhere cancels and does nothing else (a bot row is there).
    assert_eq!(
        s.touch(TouchPhase::Down, 160, 60),
        Some(Action::WakeCallCancel)
    );
    assert_eq!(s.touch(TouchPhase::Up, 160, 60), None);
    assert_eq!(s.ui.route(), Route::Bots);
    assert!(!s.shows("Calling"));
    s.tick(5000);
    assert_eq!(s.actions.len(), n + 1, "a cancelled countdown never calls");
    // So does any key.
    s.model(wake_call());
    assert_eq!(s.key(Key::B), Some(Action::WakeCallCancel));
    assert_eq!(s.ui.route(), Route::Bots);
    // Left alone it runs out: one action, and the call screen is up.
    s.model(wake_call());
    let n = s.actions.len();
    s.tick(2900);
    assert_eq!(s.actions.len(), n);
    s.tick(400);
    assert_eq!(s.actions[n..], [Action::WakeCallGo]);
    assert_eq!(s.ui.route(), Route::Call);
    assert!(s.find("Грок").is_some() && !s.shows("Calling Грок…"));
    // Hanging up returns to where the user was.
    s.model(Model::Call(CallModel {
        phase: CallPhase::Listening,
        muted: false,
    }));
    assert_eq!(s.back(), Some(Action::CallHangUp));
    assert_eq!(s.ui.route(), Route::Bots);
    // The station may withdraw it: no action then or later.
    s.model(wake_call());
    let n = s.actions.len();
    assert_eq!(s.ev(Event::Model(Model::WakeCall(None))), None);
    s.tick(5000);
    assert_eq!(s.actions.len(), n);
    // A permission prompt wins: a running countdown is over at once…
    s.model(wake_call());
    let ask = Model::Permission(Some(PermissionRequest {
        id: 3,
        kind: PermissionKind::Exec,
        detail: "ls".into(),
    }));
    assert_eq!(s.ev(Event::Model(ask)), Some(Action::WakeCallCancel));
    assert!(s.shows("Allow once") && !s.shows("Calling"));
    // …and one that arrives under the prompt is refused the same way.
    assert_eq!(
        s.ev(Event::Model(wake_call())),
        Some(Action::WakeCallCancel)
    );
    let n = s.actions.len();
    s.tick(5000);
    assert_eq!(s.actions.len(), n);
    assert_eq!(
        s.key(Key::B),
        Some(Action::PermissionReply {
            id: 3,
            reply: PermissionReply::Once
        })
    );
    // Over an app the surface is withdrawn for the time of the countdown.
    s.model(snake(true));
    s.go(Route::App);
    let surf = s.ui.app_surface().unwrap();
    s.model(wake_call());
    assert_eq!(s.ui.app_surface(), None);
    assert_eq!(
        key_edge(&mut s, Key::A, true),
        Some(Action::WakeCallCancel),
        "the key cancels; the app does not get it"
    );
    assert_eq!(key_edge(&mut s, Key::A, false), None);
    assert_ne!(s.ui.app_surface().unwrap().generation, surf.generation);
}

// ---------------------------------------------------------------------------
// Remote-activity banner, text runs
// ---------------------------------------------------------------------------

#[test]
fn remote_banner_lives_in_the_status_bar_and_covers_nothing() {
    let mut s = core2();
    open_chat(&mut s);
    let before = s.fb.px.clone();
    let below_bar = 28 * 320;
    s.model(Model::Remote(RemoteActivity::Exec("ls -la /apps".into())));
    assert_eq!(
        before[below_bar..],
        s.fb.px[below_bar..],
        "nothing below the bar changes"
    );
    let runs = s.ui.text_runs();
    let banner = runs
        .iter()
        .find(|r| r.text.starts_with("Bot runs: ls"))
        .expect("banner");
    assert!(banner.rect.bottom() <= 28);
    assert!(s.find("Грок").is_some(), "the title stays beside it");
    assert_eq!(s.ui.tick_interval_ms(), Some(250));
    // It lingers 1.5 s after the activity ended, then the bar is as before.
    s.model(Model::Remote(RemoteActivity::Idle));
    s.tick(1000);
    assert!(s.shows("Bot runs:"));
    s.tick(1000);
    assert!(!s.shows("Bot runs:"));
    assert_eq!(before, s.fb.px);
    assert_eq!(s.ui.tick_interval_ms(), None);
    // A long activity: the text goes after 10 s, the page is itself again.
    s.model(Model::Remote(RemoteActivity::Screen));
    assert!(s.shows("Bot is controlling"));
    s.tick(10_500);
    assert!(!s.shows("Bot is controlling"));
    s.model(Model::Remote(RemoteActivity::Idle));

    // A dialog is not touched.
    s.go(Route::Home);
    s.go(Route::Settings);
    s.model(Model::Settings(settings()));
    s.select_text("Reboot");
    let before = s.fb.px.clone();
    s.model(Model::Remote(RemoteActivity::Read("/etc/motd".into())));
    assert_eq!(before[below_bar..], s.fb.px[below_bar..]);
    assert!(s.shows("Bot reads:") && s.shows("Reboot the station?"));
    // The permission card keeps its own bar: no banner there.
    s.model(Model::Permission(Some(PermissionRequest {
        id: 1,
        kind: PermissionKind::Read,
        detail: "/etc/motd".into(),
    })));
    assert!(s.find("Allow the bot?").is_some() && !s.shows("Bot reads:"));
    s.model(Model::Permission(None));
    s.model(Model::Remote(RemoteActivity::Idle));
    s.tick(2000);

    // A windowed app keeps its surface, generation and all. (The
    // harness' own full-repaint check would count as a repaint.)
    s.check = false;
    s.go(Route::Home);
    s.model(snake(false));
    s.go(Route::App);
    let surf = s.ui.app_surface().unwrap();
    s.model(Model::Remote(RemoteActivity::Exec("screenshot".into())));
    assert!(s.shows("Bot runs:"));
    assert_eq!(s.ui.app_surface(), Some(surf));
    s.model(Model::Remote(RemoteActivity::Idle));
    s.tick(2000);
    assert_eq!(s.ui.app_surface(), Some(surf));
    // A fullscreen app shows no banner at all: nothing is painted.
    s.model(snake(true));
    let surf = s.ui.app_surface().unwrap();
    s.ui.handle(Event::Model(Model::Remote(RemoteActivity::Exec(
        "screenshot".into(),
    ))));
    assert!(!s.ui.needs_render());
    assert!(s.ui.text_runs().is_empty());
    s.tick(12_000);
    s.model(Model::Remote(RemoteActivity::Idle));
    s.tick(2000);
    assert_eq!(s.ui.app_surface(), Some(surf));

    // A narrow bar gives the banner the title's place.
    let mut s = Sim::new(ScreenDesc::touch_only(200, 200), Lang::En);
    s.check = true;
    open_chat(&mut s);
    let before = s.fb.px.clone();
    s.model(Model::Remote(RemoteActivity::Exec("ls".into())));
    assert_eq!(before[22 * 200..], s.fb.px[22 * 200..]);
    assert!(s.find("Bot runs: ls").is_some() && s.find("Грок").is_none());
}

#[test]
fn text_runs_tell_what_is_on_screen() {
    for desc in [ScreenDesc::CORE2_V13, ScreenDesc::touch_only(200, 200)] {
        let mut s = Sim::new(desc, Lang::En);
        s.go(Route::Home);
        s.go(Route::Settings);
        s.model(Model::Settings(settings()));
        let runs = s.ui.text_runs();
        let screen = desc.bounds();
        // The strings as the UI has them — "Wi‑Fi" is written with U+2011.
        let wifi = runs
            .iter()
            .find(|r| r.text == "Wi\u{2011}Fi")
            .expect("Wi‑Fi");
        assert_eq!(wifi.face, "body");
        assert!(runs
            .iter()
            .any(|r| r.text == "Settings" && r.face == "medium"));
        for r in &runs {
            assert!(!r.rect.is_empty() && r.rect.intersect(&screen) == r.rect);
            assert!(!r.text.is_empty() && !r.text.ends_with(' '));
        }
        // A value that does not fit is reported as drawn: cut, with `…`.
        if desc.width < 260 {
            assert!(runs
                .iter()
                .any(|r| r.text.starts_with("alexand") && r.text.ends_with('…')));
        }
        // What a dialog replaced is not reported any more.
        s.select_text("Reboot");
        assert!(s.find("Reboot the station?").is_some() && s.find("Volume").is_none());
        // The sign-in code is drawn as two groups.
        s.go(Route::SignIn);
        s.model(Model::SignIn(SignInModel::Code {
            url: LOGIN_URL.into(),
            code: "482915".into(),
            expires_in_s: 300,
            qr: None,
        }));
        if s.find("482").is_none() {
            // Boards that put the code on a second page.
            s.select(0);
        }
        let (a, b) = (s.find("482").unwrap(), s.find("915").unwrap());
        assert!(a.x < b.x || a.y < b.y);
        assert!(s.find("482915").is_none() && s.find("482 915").is_none());
    }
}

#[test]
fn the_contract_types_cross_cores() {
    // View-models are handed from the network core to the UI core by value.
    fn is_send<T: Send>() {}
    is_send::<Model>();
    is_send::<Event>();
    is_send::<Action>();
}

// ---------------------------------------------------------------------------
// "Hey Grok" action, the wake overlay without a countdown
// ---------------------------------------------------------------------------

fn wake_settings(action: WakeAction) -> Model {
    Model::WakeWord(Some(WakeSettings {
        enabled: true,
        sensitivity: WakeSensitivity::Default,
        action,
    }))
}

fn call(phase: CallPhase) -> Model {
    Model::Call(CallModel {
        phase,
        muted: false,
    })
}

/// Cancel the wake overlay with a touch.
fn cancel_wake(s: &mut Sim) -> Option<Action> {
    let a = s.touch(TouchPhase::Down, 100, 100);
    assert_eq!(s.touch(TouchPhase::Up, 100, 100), None);
    a
}

#[test]
fn hey_grok_action_row() {
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Settings);
    s.model(Model::Settings(settings()));
    assert!(s.find("Hey Grok action").is_none());
    s.model(wake_settings(WakeAction::Call));
    // One press switches; the row shows the new value at once.
    assert_eq!(
        s.select_text("Hey Grok action"),
        Some(Action::SetWakeAction(WakeAction::Message))
    );
    assert!(s.find("Message").is_some() && s.find("Call").is_none());
    assert_eq!(
        s.select_text("Hey Grok action"),
        Some(Action::SetWakeAction(WakeAction::Call))
    );
    assert!(s.find("Call").is_some() && s.find("Message").is_none());
    // The station's value is what shows.
    s.model(wake_settings(WakeAction::Message));
    assert!(s.find("Message").is_some());
    // The neighbours are untouched.
    assert_eq!(s.select_text("Hey Grok"), Some(Action::SetWakeWord(false)));
    assert_eq!(s.select_text("Sensitivity"), None);
    assert_eq!(
        s.select_text("Strict"),
        Some(Action::SetWakeSensitivity(WakeSensitivity::Strict))
    );
    s.model(Model::WakeWord(None));
    assert!(s.find("Hey Grok action").is_none());
}

#[test]
fn wake_overlay_without_countdown_waits_for_the_station() {
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));

    // It stays: no countdown, no ticks of its own, no action.
    let idle = s.ui.tick_interval_ms();
    assert_eq!(s.ev(Event::Model(wake(WakeAction::Call))), None);
    assert!(s.shows("Calling Грок…") && s.shows("Keep talking") && s.shows("Tap to cancel"));
    assert_eq!(s.ui.tick_interval_ms(), idle);
    let n = s.actions.len();
    s.tick(20_000);
    assert!(s.shows("Calling Грок…") && s.ui.route() == Route::Bots);
    // The call being set up behind it navigates nowhere.
    assert_eq!(s.ev(Event::Model(call(CallPhase::Connecting))), None);
    assert_eq!(s.ui.route(), Route::Bots);
    // Cancel: one action, the user stays where they were.
    assert_eq!(cancel_wake(&mut s), Some(Action::WakeCallCancel));
    assert!(!s.shows("Calling") && s.ui.route() == Route::Bots);
    // The line that never came up ends unseen: no screen, no toast.
    let before = s.fb.px.clone();
    assert_eq!(
        s.ev(Event::Model(call(CallPhase::Ended(CallEnd::Normal)))),
        None
    );
    s.tick(3000);
    assert!(s.fb.px == before && s.ui.route() == Route::Bots);
    assert_eq!(s.actions.len(), n + 1);

    // Withdrawn by the station: silently.
    s.model(wake(WakeAction::Call));
    assert_eq!(s.ev(Event::Model(Model::WakeCall(None))), None);
    s.model(call(CallPhase::Ended(CallEnd::Lost)));
    s.tick(3000);
    assert!(s.fb.px == before && s.ui.route() == Route::Bots);
    assert_eq!(s.actions.len(), n + 1);
    // Nothing to proceed with: ignored.
    assert_eq!(s.ev(Event::Model(Model::WakeProceed)), None);
    assert_eq!(s.ui.route(), Route::Bots);

    // The line is up: the call screen, as the station reported it
    // while the card showed — and no `CallStart`, no `WakeCallGo`.
    s.model(wake(WakeAction::Call));
    s.model(call(CallPhase::Connecting));
    s.model(call(CallPhase::Listening));
    assert_eq!(s.ui.route(), Route::Bots);
    assert_eq!(s.ev(Event::Model(Model::WakeProceed)), None);
    assert_eq!(s.ui.route(), Route::Call);
    assert!(!s.shows("Calling") && s.find("Грок").is_some());
    // "You are live", for a second.
    assert!(s.find("Go ahead").is_some());
    s.tick(1500);
    assert!(s.find("Go ahead").is_none() && s.find("Listening").is_some());
    s.tick(3000);
    assert_eq!(s.actions.len(), n + 1, "the station started the call");
    s.model(call(CallPhase::Speaking));
    assert!(s.shows("speak") || s.find("On the call").is_some());
    // Leaving the call returns to where the user was.
    assert_eq!(s.back(), Some(Action::CallHangUp));
    assert_eq!(s.ui.route(), Route::Bots);
    // A second one starts from a clean call screen.
    s.model(wake(WakeAction::Call));
    s.model(Model::WakeProceed);
    assert!(s.ui.route() == Route::Call && s.find("Calling…").is_some());
    s.model(call(CallPhase::Ended(CallEnd::Refused)));
    s.tick(2500);
    assert_eq!(s.ui.route(), Route::Bots);
}

#[test]
fn wake_overlay_in_message_mode_leads_to_the_chat() {
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    let n = s.actions.len();
    let open = || {
        Model::Chat(ChatUpdate::Open {
            bot: 1,
            session: 0,
            title: "Грок".into(),
            rows: chat_rows(),
            more_older: false,
        })
    };
    let last = chat_rows().last().unwrap().text.clone();

    assert_eq!(s.ev(Event::Model(wake(WakeAction::Message))), None);
    assert!(s.shows("Listening…") && s.shows("Message for Грок"));
    s.tick(10_000);
    assert!(s.shows("Listening…") && s.ui.route() == Route::Bots);
    assert_eq!(cancel_wake(&mut s), Some(Action::WakeCallCancel));
    assert!(!s.shows("Listening…") && s.ui.route() == Route::Bots);
    s.model(wake(WakeAction::Message));
    assert_eq!(s.ev(Event::Model(Model::WakeCall(None))), None);
    assert_eq!(s.ui.route(), Route::Bots);
    assert_eq!(s.actions.len(), n + 1);

    // The chat the station opened while the card showed is kept, and
    // nothing navigates before the station says so.
    s.model(wake(WakeAction::Message));
    assert_eq!(s.ev(Event::Model(open())), None);
    assert_eq!(s.ui.route(), Route::Bots);
    assert_eq!(s.ev(Event::Model(Model::WakeProceed)), None);
    assert_eq!(s.ui.route(), Route::Chat);
    assert!(s.find("Грок").is_some() && s.shows(&last[..last.len().min(12)]));
    assert_eq!(s.actions.len(), n + 1, "no OpenChat: the station did it");
    // Leaving is as from any chat.
    assert_eq!(s.back(), Some(Action::CloseChat));
    assert_eq!(s.ui.route(), Route::Bots);

    // The other order: the chat screen first (loading), rows after.
    s.model(wake(WakeAction::Message));
    assert_eq!(s.ev(Event::Model(Model::WakeProceed)), None);
    assert_eq!(s.ui.route(), Route::Chat);
    assert!(s.find("Грок").is_some() && !s.shows(&last[..last.len().min(12)]));
    assert_eq!(s.ev(Event::Model(open())), None);
    assert!(s.shows(&last[..last.len().min(12)]));
    assert_eq!(s.actions.len(), n + 2);
    // Heard again inside that chat: it simply stays.
    s.model(wake(WakeAction::Message));
    s.model(Model::WakeProceed);
    assert_eq!(s.ui.route(), Route::Chat);
    assert_eq!(s.back(), Some(Action::CloseChat));
    assert_eq!(s.ui.route(), Route::Bots);
}

// ---------------------------------------------------------------------------
// Self-update
// ---------------------------------------------------------------------------

/// Activate the row whose (possibly wrapped) text starts with `prefix`.
fn select_starting(s: &mut Sim, prefix: &str) -> Option<Action> {
    let line =
        s.ui.text_runs()
            .into_iter()
            .find(|r| r.text.starts_with(prefix))
            .unwrap_or_else(|| panic!("no line starts with \"{prefix}\""))
            .text;
    s.select_text(&line)
}

#[test]
fn update_rows_states_and_actions() {
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Settings);
    s.model(Model::Settings(settings()));
    // A station that cannot update itself: nothing of it shows.
    assert!(s.find("Firmware updates").is_none());
    assert_eq!(s.select_text("About"), None);
    assert!(s.shows("0.1.0") && !s.shows("Check now"));
    s.back();

    // The mode row and its dialog.
    s.model(Model::Update(Some(update(UpdateState::Idle))));
    assert_eq!(s.select_text("Firmware updates"), None);
    assert_eq!(
        s.select_text("Ask"),
        Some(Action::SetUpdateMode(UpdateMode::Ask))
    );
    assert_eq!(s.select_text("Firmware updates"), None);
    assert_eq!(
        s.select_text("Off"),
        Some(Action::SetUpdateMode(UpdateMode::Off))
    );
    assert_eq!(s.select_text("Firmware updates"), None);
    assert_eq!(
        s.select_text("Automatic"),
        Some(Action::SetUpdateMode(UpdateMode::Automatic))
    );
    assert_eq!(s.select_text("Firmware updates"), None);
    s.back();

    // About: version, board and slot; "Check now".
    assert_eq!(s.select_text("About"), None);
    assert!(s.find("M5Stack Core2 v1.3").is_some());
    assert!(s.find("Version 1.4.0 · ota_0").is_some());
    assert!(!s.shows("0.1.0"));
    assert_eq!(s.select_text("Check now"), Some(Action::UpdateCheckNow));
    // Every state has its line; idle has none.
    let failed = "Last update failed: 1.5.0 did not start properly";
    let states = [
        (UpdateState::Checking, "Checking…"),
        (UpdateState::UpToDate, "Up to date"),
        (
            UpdateState::Downloading {
                version: "1.5.0".into(),
                percent: 43,
            },
            "Downloading 1.5.0 · 43 %",
        ),
        (
            UpdateState::Ready {
                version: "1.5.0".into(),
            },
            "Ready: restart to update",
        ),
        (UpdateState::Verifying, "Verifying new firmware"),
        (UpdateState::Failed(failed.into()), failed),
    ];
    let lines = |s: &mut Sim| {
        let mut all = String::new();
        for r in s.ui.text_runs() {
            all.push_str(&r.text);
            all.push(' ');
        }
        all
    };
    let rows = s.targets().len();
    for (state, text) in &states {
        s.model(Model::Update(Some(update(state.clone()))));
        // (a long line wraps: compare word by word)
        let all = lines(&mut s);
        let mut at = 0;
        for word in text.split(' ') {
            at += all[at..]
                .find(word)
                .unwrap_or_else(|| panic!("{text}: {word} is missing in {all}"));
        }
        assert_eq!(s.targets().len(), rows + 1);
        // Only a staged update makes the line a button.
        let n = s.actions.len();
        let first = text.split(' ').next().unwrap();
        let a = select_starting(&mut s, first);
        if matches!(state, UpdateState::Ready { .. }) {
            assert_eq!(a, Some(Action::UpdateRestart(true)));
        } else {
            assert_eq!(a, None, "{text}");
        }
        assert_eq!(s.actions.len(), n + a.is_some() as usize);
    }
    s.model(Model::Update(Some(update(UpdateState::Idle))));
    assert_eq!(s.targets().len(), rows);
    for (_, text) in &states {
        assert!(!s.shows(text.split(' ').next().unwrap()), "{text}");
    }
    // "Re-install" only when the station offers it.
    assert!(!s.shows("Re-install"));
    s.model(Model::Update(Some(UpdateModel {
        reinstall: true,
        ..update(UpdateState::UpToDate)
    })));
    assert_eq!(
        s.select_text("Re-install 1.4.0"),
        Some(Action::UpdateReinstall)
    );
    assert_eq!(s.select_text("Check now"), Some(Action::UpdateCheckNow));
    // "Release candidates": off, switched on and off in place.
    assert!(s.shows("Release candidates"));
    assert_eq!(
        s.select_text("Release candidates"),
        Some(Action::SetUpdateCandidates(true))
    );
    assert!(s.shows("On"));
    assert_eq!(
        s.select_text("Release candidates"),
        Some(Action::SetUpdateCandidates(false))
    );
    assert!(s.shows("Off"));
    // The rest of the page is still there (scrolled to on small screens).
    assert_eq!(s.select_text("Storage"), None);
    assert!(s.shows("1.2 / 8 MB"));
    // Withdrawn while the page shows: the plain page again.
    s.model(Model::Update(None));
    assert!(s.shows("0.1.0") && !s.shows("Check now"));
    s.back();
    assert!(s.find("Firmware updates").is_none());
}

#[test]
fn update_progress_shows_in_the_bar() {
    let downloading = |percent| {
        Model::Update(Some(update(UpdateState::Downloading {
            version: "1.5.0".into(),
            percent,
        })))
    };
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    s.ui.handle(Event::Model(downloading(43)));
    let dirty = s.ui.render(&mut s.fb).unwrap();
    assert!(!dirty.is_empty() && dirty.rects().iter().all(|r| r.bottom() <= 28));
    assert!(s.find("43 %").is_some());
    s.model(downloading(44));
    assert!(s.find("44 %").is_some() && s.find("43 %").is_none());
    s.model(Model::Update(Some(update(UpdateState::Verifying))));
    assert!(!s.shows(" %"));
}

#[test]
fn update_questions_are_modal_and_answered_once() {
    let restart = || UpdateQuestion::Restart {
        version: "1.5.0".into(),
    };
    let install = |older| UpdateQuestion::Install {
        version: "1.5.0".into(),
        running: "1.4.0".into(),
        older,
    };
    let notice =
        || UpdateQuestion::Notice("Update 1.5.0 did not start properly. Still on 1.4.0.".into());
    let ask = |q: UpdateQuestion| Event::Model(Model::UpdateAsk(Some(q)));
    let mut s = core2();
    s.go(Route::Home);
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    let n = s.actions.len();
    let mut expect = Vec::new();
    for (q, shows, no, yes) in [
        (restart(), "Restart to update", "Later", "Restart"),
        (
            install(false),
            "Install firmware 1.5.0",
            "Cancel",
            "Install",
        ),
    ] {
        let (a_no, a_yes) = match q {
            UpdateQuestion::Restart { .. } => {
                (Action::UpdateRestart(false), Action::UpdateRestart(true))
            }
            _ => (Action::InstallAnswer(false), Action::InstallAnswer(true)),
        };
        // On top of whatever shows; nothing under it reacts.
        assert_eq!(s.ev(ask(q.clone())), None);
        assert!(s.shows(shows) && s.find("Update").is_some());
        assert!(s.find("Chats").is_none() && s.ui.route() == Route::Bots);
        assert_eq!(s.targets().len(), 2);
        s.tap(160, 60);
        s.tick(60_000);
        assert!(s.shows(shows), "no time-out, no way around");
        assert_eq!(s.actions.len(), n + expect.len());
        // The same question again changes nothing.
        assert_eq!(s.ev(ask(q.clone())), None);
        assert_eq!(s.select_text(no), Some(a_no.clone()));
        assert!(!s.shows(shows) && s.find("Chats").is_some());
        assert_eq!(s.ev(ask(q.clone())), None);
        assert_eq!(s.select_text(yes), Some(a_yes.clone()));
        assert!(!s.shows(shows));
        expect.extend([a_no, a_yes]);
        // Withdrawn: gone without an answer.
        assert_eq!(s.ev(ask(q.clone())), None);
        assert_eq!(s.ev(Event::Model(Model::UpdateAsk(None))), None);
        assert!(!s.shows(shows) && s.find("Chats").is_some());
        s.tick(5000);
        assert_eq!(s.actions[n..], expect[..]);
    }
    // What the package is measured against.
    s.ev(ask(install(true)));
    assert!(s.shows("running 1.4.0") && s.shows("older"));
    s.ev(ask(install(false)));
    assert!(s.shows("running 1.4.0") && !s.shows("older"));
    s.model(Model::UpdateAsk(None));
    // A notice has one answer.
    assert_eq!(s.ev(ask(notice())), None);
    assert!(s.shows("did not") && s.shows("Still on 1.4.0."));
    assert_eq!(s.targets().len(), 1);
    assert_eq!(s.select_text("OK"), Some(Action::UpdateNoticeSeen));
    assert!(s.find("Chats").is_some());

    // A permission prompt wins while both are up; the question is
    // there again afterwards.
    s.ev(ask(restart()));
    s.model(Model::Permission(Some(PermissionRequest {
        id: 5,
        kind: PermissionKind::Exec,
        detail: "ls".into(),
    })));
    assert!(s.shows("Allow once") && !s.shows("Restart to update"));
    assert_eq!(
        s.select_text("Deny"),
        Some(Action::PermissionReply {
            id: 5,
            reply: PermissionReply::Deny
        })
    );
    assert!(s.shows("Restart to update"));
    // The wake overlay cannot cover it, and it ends one that shows.
    assert_eq!(
        s.ev(Event::Model(wake(WakeAction::Call))),
        Some(Action::WakeCallCancel)
    );
    assert_eq!(s.select_text("Later"), Some(Action::UpdateRestart(false)));
    s.model(wake(WakeAction::Message));
    assert_eq!(s.ev(ask(notice())), Some(Action::WakeCallCancel));
    assert!(!s.shows("Listening…"));
    assert_eq!(s.select_text("OK"), Some(Action::UpdateNoticeSeen));
    // The Core2's keys sit under the buttons.
    let mut s = core2();
    s.go(Route::Home);
    s.ev(ask(restart()));
    assert_eq!(s.key(Key::B), None);
    assert_eq!(s.key(Key::A), Some(Action::UpdateRestart(false)));
    s.ev(ask(install(true)));
    assert_eq!(s.key(Key::C), Some(Action::InstallAnswer(true)));
    s.ev(ask(notice()));
    assert_eq!(s.key(Key::A), None);
    assert_eq!(s.key(Key::B), Some(Action::UpdateNoticeSeen));
}
