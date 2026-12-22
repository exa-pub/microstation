//! The boards' generated caps against the UI's presets.
use stationsim::boards::{
    ALL, BREAD_S3_OLED32, CORE2_V11, CORE2_V13, EPAPER_1IN54_V2, ESP32_S3_BOX_3,
    P4_FUNC_EV_V16, TOUCH_LCD_1IN83,
};

#[test]
fn presets_map_to_the_ui_presets() {
    assert_eq!(ALL.len(), 145);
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
    // an OLED: 1-bit and fast
    assert_eq!(BREAD_S3_OLED32.screen_desc().refresh, uimodel::RefreshClass::Fast);
}

/// The sign-in's QR code (longer than the WiFi setup's) reads on every board's screen but the
/// 128×32 OLEDs and the 160×160 round ones: those boards cannot be set up, and docs/catalog.md
/// says so (`too_small` of tools/boarddesc's `list`).
#[test]
fn the_sign_in_code_reads_on_every_screen_but_the_smallest() {
    use stationsim::{decode_qr, FrameBuf, SimFrontend};
    use uimodel::{Event, Frontend, Model, Route, SignInModel};
    let url = "https://cursor.com/loginDeepControl?challenge=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid=123e4567-e89b-42d3-a456-426614174000";
    let mut unread = Vec::new();
    for b in ALL {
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

/// The row of a finished call says how long it was, on every size of screen (each once; a panel
/// larger than 480 × 480 has room to spare and takes long to search).
#[test]
fn a_calls_row_shows_its_length_on_every_screen() {
    use stationsim::{find_text, FrameBuf, SimFrontend};
    use uimodel::{ChatRow, ChatUpdate, Event, Frontend, Model, Route, RowKind};
    let (mut seen, mut cut) = (Vec::new(), Vec::new());
    for b in ALL {
        let s = b.screen_desc();
        let size = (s.width, s.height, s.round(), s.touch, s.refresh);
        if s.width as u32 * s.height as u32 > 480 * 480 || seen.contains(&size) {
            continue;
        }
        seen.push(size);
        let mut ui = SimFrontend::new(&s);
        ui.handle_at(0, Event::Go(Route::Chat));
        let open = ChatUpdate::Open {
            bot: 1,
            session: 7,
            title: "Grok".into(),
            rows: vec![ChatRow {
                id: 1,
                kind: RowKind::Call,
                text: "Voice chat · 48 min".into(),
                pending: false,
            }],
            more_older: false,
        };
        ui.handle_at(10, Event::Model(Model::Chat(open)));
        let mut glass = FrameBuf::new(s.width as usize, s.height as usize);
        ui.render(&mut glass);
        if find_text(&glass, "48 min").is_empty() {
            cut.push((s.width, s.height));
        }
    }
    // (touch-rect's pill on its narrowest screen, the 3.49" bar, still cuts it)
    assert_eq!(cut, [(172, 640)]);
}
