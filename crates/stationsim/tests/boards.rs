//! The boards' generated caps against the UI's presets.
use stationsim::boards::{
    ALL, BREAD_S3_OLED32, CORE2_V11, CORE2_V13, DOIT_AIBOX, EPAPER_1IN54_V2, ESP32_S3_BOX_3,
    P4_FUNC_EV_V16, S3_AUDIO_BOARD, TOUCH_LCD_1IN83,
};

#[test]
fn presets_map_to_the_ui_presets() {
    assert_eq!(ALL.len(), 159);
    assert_eq!(CORE2_V13.screen_desc(), uimodel::ScreenDesc::CORE2_V13);
    assert_eq!(EPAPER_1IN54_V2.screen_desc(), uimodel::ScreenDesc::EPAPER_1IN54_V2);
    // full duplex needs the reference for the echo control: without it, turns
    let mut caps = EPAPER_1IN54_V2;
    assert!(caps.duplex_calls());
    caps.audio.echo_ref = false;
    assert!(!caps.duplex_calls() && !caps.screen_desc().full_duplex);
    assert!(!CORE2_V13.duplex_calls());
    // the Core2 v1.1 is the v1.3 to the UI; the board-loopback boards talk full duplex
    assert_eq!(CORE2_V11.screen_desc(), CORE2_V13.screen_desc());
    assert!(!CORE2_V11.duplex_calls());
    for b in [ESP32_S3_BOX_3, TOUCH_LCD_1IN83] {
        assert!(b.duplex_calls(), "{}", b.id);
    }
    assert_eq!(TOUCH_LCD_1IN83.screen.corner_radius, 40);
    // the P4's EK79007 and its ES8311's own reference
    assert_eq!(P4_FUNC_EV_V16.screen.width, 1024);
    assert!(P4_FUNC_EV_V16.audio.mic && P4_FUNC_EV_V16.duplex_calls());
    assert!(!P4_FUNC_EV_V16.screen_desc().headless());
    // headless: the light is the screen, a row of LEDs (a plain LED one 1-bit pixel)
    let ring = S3_AUDIO_BOARD.screen_desc();
    assert!(ring.headless() && ring.width == 7 && ring.full_duplex);
    let led = DOIT_AIBOX.screen_desc();
    assert!(led.headless() && led.width == 1 && led.color == uimodel::ColorClass::Mono);
    // an OLED: 1-bit and fast
    let oled = BREAD_S3_OLED32.screen_desc();
    assert!(!oled.headless() && oled.refresh == uimodel::RefreshClass::Fast);
}

/// The sign-in's QR code (longer than the WiFi setup's) reads on every board's screen but the
/// 128×32 OLEDs and the 160×160 round ones: those boards cannot be set up, and docs/boards.md
/// says so (`too_small` of tools/boarddesc's `list`).
#[test]
fn the_sign_in_code_reads_on_every_screen_but_the_smallest() {
    use stationsim::{decode_qr, FrameBuf, SimFrontend};
    use uimodel::{Event, Frontend, Model, Route, SignInModel};
    let url = "https://cursor.com/loginDeepControl?challenge=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid=123e4567-e89b-42d3-a456-426614174000";
    let mut unread = Vec::new();
    for b in ALL.iter().filter(|b| !b.screen_desc().headless()) {
        let mut ui = SimFrontend::new(&b.screen_desc());
        ui.handle_at(0, Event::Go(Route::SignIn));
        let code = SignInModel::Code {
            url: url.into(),
            code: "482915".into(),
            expires_in_s: 300,
            qr: None,
        };
        ui.handle_at(10, Event::Model(Model::SignIn(code)));
        let mut glass = FrameBuf::new(b.screen.width as usize, b.screen.height as usize);
        ui.render(&mut glass);
        if decode_qr(&glass).as_deref() != Some(url) {
            unread.push(b.id);
        }
    }
    let too_small = [
        "bread-s3-nt26",
        "bread-s3-oled32",
        "t-circle-s3-v10",
        "t-circle-s3-v11",
        "wk-s3-dev",
    ];
    assert_eq!(unread, too_small);
}

/// While the bot writes, "Typing…" takes a line of its own: the newest words stay above it.
#[test]
fn typing_does_not_cover_the_newest_line_of_a_chat() {
    use stationsim::boards::{BREAD_S3_OLED64, SP_BOX_1IN28, STICKS3};
    use stationsim::{find_text, FrameBuf, SimFrontend};
    use uimodel::{BotActivity, ChatRow, ChatUpdate, Event, Frontend, Model, Route, RowKind};
    for b in [SP_BOX_1IN28, STICKS3, BREAD_S3_OLED64] {
        let mut ui = SimFrontend::new(&b.screen_desc());
        ui.handle_at(0, Event::Go(Route::Chat));
        let row = |id: u32| ChatRow {
            id,
            kind: RowKind::Bot,
            text: format!("Line {id}"),
            pending: false,
        };
        let open = ChatUpdate::Open {
            bot: 1,
            session: 7,
            title: "Grok".into(),
            rows: (10..30).map(row).collect(),
            more_older: false,
        };
        ui.handle_at(10, Event::Model(Model::Chat(open)));
        let typing = ChatUpdate::Activity(BotActivity::Typing);
        ui.handle_at(20, Event::Model(Model::Chat(typing)));
        let mut glass = FrameBuf::new(b.screen.width as usize, b.screen.height as usize);
        ui.render(&mut glass);
        for text in ["Line 29", "Typing"] {
            assert!(!find_text(&glass, text).is_empty(), "{}: {text}", b.id);
        }
    }
}
