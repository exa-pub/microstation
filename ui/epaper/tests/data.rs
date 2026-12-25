//! `Data::apply`: the backend's models are kept as the screens need them.

use uimodel::*;
use ui_epaper::Paper;

fn row(id: u32, text: &str) -> ChatRow {
    ChatRow {
        id,
        kind: RowKind::Bot,
        text: text.into(),
        pending: false,
    }
}

#[test]
fn chat_window_opens_pages_and_upserts() {
    let mut p = Paper::new();
    p.apply(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 2,
        title: "Грок".into(),
        rows: vec![row(5, "a"), row(6, "b")],
        more_older: true,
    }));
    p.apply(Model::Chat(ChatUpdate::Older {
        rows: vec![row(3, "x"), row(4, "y")],
        more_older: false,
    }));
    p.apply(Model::Chat(ChatUpdate::Upsert(row(6, "b2"))));
    p.apply(Model::Chat(ChatUpdate::Upsert(row(7, "c"))));
    p.apply(Model::Chat(ChatUpdate::Activity(BotActivity::Typing)));
    let ids: Vec<u32> = p.data.chat.rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, [3, 4, 5, 6, 7]);
    assert_eq!(p.data.chat.rows[3].text, "b2");
    assert!(!p.data.chat.more_older);
    assert_eq!(p.data.chat.activity, Some(BotActivity::Typing));
    p.apply(Model::Chat(ChatUpdate::Activity(BotActivity::Idle)));
    assert_eq!(p.data.chat.activity, None);
    // The window stays bounded.
    for id in 10..100 {
        p.apply(Model::Chat(ChatUpdate::Upsert(row(id, "n"))));
    }
    assert_eq!(p.data.chat.rows.len(), MAX_CHAT_ROWS);
    assert_eq!(p.data.chat.rows.last().unwrap().id, 99);
    // (and the rows that made room can be loaded again)
    assert!(p.data.chat.more_older);
}

#[test]
fn older_rows_in_a_full_window_push_out_the_newest() {
    let mut p = Paper::new();
    let rows = |ids: core::ops::Range<u32>| ids.map(|id| row(id, "r")).collect::<Vec<_>>();
    let ids = |p: &Paper| p.data.chat.rows.iter().map(|r| r.id).collect::<Vec<_>>();
    p.apply(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 2,
        title: "Грок".into(),
        rows: rows(88..100),
        more_older: true,
    }));
    // Three pages up: the third no longer fits the window of 32.
    for start in [76, 64, 52] {
        p.apply(Model::Chat(ChatUpdate::Older {
            rows: rows(start..start + 12),
            more_older: true,
        }));
    }
    assert_eq!(
        ids(&p),
        (52..84).collect::<Vec<_>>(),
        "the rows just loaded stay"
    );
    assert!(p.data.chat.more_older && p.data.chat.more_newer);
    // A new row at the live end is not part of this window.
    p.apply(Model::Chat(ChatUpdate::Upsert(row(100, "new"))));
    assert_eq!(p.data.chat.rows.last().unwrap().id, 83);
    // Newer rows come back at the bottom; the oldest make room.
    p.apply(Model::Chat(ChatUpdate::Newer {
        rows: rows(84..96),
        more_newer: true,
    }));
    assert_eq!(ids(&p), (64..96).collect::<Vec<_>>());
    p.apply(Model::Chat(ChatUpdate::Newer {
        rows: rows(96..101),
        more_newer: false,
    }));
    assert_eq!(ids(&p), (69..101).collect::<Vec<_>>());
    assert!(!p.data.chat.more_newer && p.data.chat.more_older);
    p.apply(Model::Chat(ChatUpdate::Upsert(row(101, "live"))));
    assert_eq!(p.data.chat.rows.last().unwrap().id, 101);
}

#[test]
fn sessions_go_to_the_bot_asked_and_single_chats_have_no_threads() {
    let s = |id| SessionItem {
        id,
        kind: SessionKind::Main,
        title: String::new(),
        preview: String::new(),
        age_s: None,
        unread: 0,
    };
    let mut p = Paper::new();
    p.apply(Model::Sessions(Listing::Items(vec![s(1), s(2)])));
    assert!(p.data.sessions.is_empty(), "nobody asked");
    p.data.sessions_for = Some(7);
    p.apply(Model::Sessions(Listing::Items(vec![s(1), s(2)])));
    p.data.sessions_for = Some(8);
    p.apply(Model::Sessions(Listing::Items(vec![s(3)])));
    assert_eq!(p.data.threads(7).len(), 2);
    assert!(p.data.threads(8).is_empty());
}

#[test]
fn call_keeps_the_bots_caption_and_clears_interrupted_on_speaking() {
    let mut p = Paper::new();
    p.apply(Model::Call(CallModel {
        phase: CallPhase::Speaking,
        muted: false,
    }));
    p.apply(Model::Caption(Caption {
        who: Speaker::Bot,
        text: "Привет".into(),
    }));
    p.apply(Model::Caption(Caption {
        who: Speaker::User,
        text: "ignored".into(),
    }));
    let call = p.data.call.as_ref().unwrap();
    assert_eq!(call.caption.as_ref().unwrap().text, "Привет");
    p.apply(Model::CallCut);
    assert!(p.data.call.as_ref().unwrap().interrupted);
    p.apply(Model::Call(CallModel {
        phase: CallPhase::Speaking,
        muted: false,
    }));
    assert!(!p.data.call.as_ref().unwrap().interrupted);
}

#[test]
fn only_the_stations_cut_marks_the_call_interrupted() {
    let mut p = Paper::new();
    // (no call: nothing to mark)
    p.apply(Model::CallCut);
    assert!(p.data.call.is_none());
    for phase in [
        CallPhase::Listening,
        CallPhase::Thinking,
        CallPhase::Speaking,
        CallPhase::Listening,
        CallPhase::Speaking,
        CallPhase::Thinking,
        CallPhase::Listening,
    ] {
        p.apply(Model::Call(CallModel {
            phase,
            muted: false,
        }));
        assert!(!p.data.call.as_ref().unwrap().interrupted, "{phase:?}");
    }
}

#[test]
fn remote_idle_clears_the_title() {
    let mut p = Paper::new();
    p.apply(Model::Remote(RemoteActivity::Exec("ls".into())));
    assert!(p.data.remote.is_some());
    p.apply(Model::Remote(RemoteActivity::Idle));
    assert!(p.data.remote.is_none());
}

#[test]
fn sonic_qr_is_encoded_once_per_session() {
    // The password page is redrawn at every step of the receiver's progress; the QR code must
    // not be encoded again each time (0.2 s on the core that drains the microphone: the
    // board lost samples and the frame failed, crates/sonic/README.md).
    const URL: &str =
        "https://microstation.example/w#gmxsFUqCud3pCLEWVH-LxkTkQvvK6NbNDbDz2ZPSHUcTestNet";
    let mut p = Paper::new();
    // the sender's code is taken as it is (when its modules are as large on this page)
    let sent = Qr::encode("https://example.invalid/other", 120).unwrap();
    assert!(sent.fit(140).scale >= 3);
    p.apply(Model::Sonic(SonicModel::Invite {
        url: URL.into(),
        qr: Some(sent.clone()),
    }));
    assert_eq!(p.data.sonic_qr.as_ref(), Some(&sent));
    // without one it is encoded here, once, and kept through the phases
    p.apply(Model::Sonic(SonicModel::Invite {
        url: URL.into(),
        qr: None,
    }));
    let own = p.data.sonic_qr.clone().expect("encoded on the invitation");
    assert_ne!(own, sent);
    for pct in (0..=100).step_by(5) {
        p.apply(Model::Sonic(SonicModel::Phase(SonicPhase::Receiving(pct))));
        assert_eq!(p.data.sonic_qr.as_ref(), Some(&own));
    }
}

#[test]
fn sonic_qr_has_3px_modules_up_to_a_32_byte_ssid() {
    // the page's address, the key, an SSID of up to 32 ASCII bytes (a few escaped): the code
    // the page encodes itself, or the one the station sends
    // (with the protocol version, `?v=2`, that tells the page the station decodes both sounds)
    let base = "https://wifi.microstation.ai/?v=2#gmxsFUqCud3pCLEWVH-LxkTkQvvK6NbNDbDz2ZPSHUc";
    for ssid in [
        "",
        "ExampleNet-2",
        "MagentaWLAN-ABCD1234",
        &"A".repeat(32),
        "My%20Home%20Network%205G%20Floor%202%20Bed%20X",
    ] {
        let url = format!("{base}{ssid}");
        let mut p = Paper::new();
        p.apply(Model::Sonic(SonicModel::Invite {
            url: url.clone(),
            qr: None,
        }));
        let qr = p.data.sonic_qr.as_ref().expect("a code");
        assert!(qr.fit(140).scale >= 3, "{url}: {} px", qr.fit(140).scale);
        // what the station sends for this board is taken as it is: not encoded again here
        let station = ui_epaper::screens::sonic_qr(ui_epaper::Glass::SQUARE, &url).unwrap();
        p.apply(Model::Sonic(SonicModel::Invite {
            url: url.clone(),
            qr: Some(station.clone()),
        }));
        assert_eq!(p.data.sonic_qr.as_ref(), Some(&station));
    }
}
