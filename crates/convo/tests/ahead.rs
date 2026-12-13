//! The voice host's connection opened while the backend's part of a call's set-up runs
//! (`convo::CallConfig::realtime_origin`).

mod common;

use common::*;
use convo::Config;
use serde_json::json;
use uimodel::{CallEnd, CallModel, CallPhase, ChatUpdate, Model, Route};

fn phase(want: CallPhase) -> impl Fn(&convo::Output) -> bool {
    move |o| matches!(o, convo::Output::Ui(Model::Call(CallModel { phase, .. })) if *phase == want)
}

fn config(origin: &str) -> Config {
    let mut config = Config {
        separator_gap: None,
        ..Config::default()
    };
    config.call.greeting = false;
    config.call.realtime_origin = Some(origin.into());
    config
}

/// `host:port` of a URL, as the voice connector logs it.
fn host_port(url: &str) -> String {
    let u = grokvoice::Url::parse(url).expect("url");
    format!("{}:{}", u.host, u.port)
}

/// One call to the line and a hang-up; returns what the voice connector was asked for.
async fn call_once(c: &Ctx<'_>) -> Vec<String> {
    let st = c.st;
    st.go(Route::Bots);
    st.wait_for("the bots list", |o| {
        matches!(
            o,
            convo::Output::Ui(Model::Bots(uimodel::Listing::Items(_)))
        )
    })
    .await;
    st.press(zone::row(0));
    st.wait_for("the chat", |o| {
        matches!(o, convo::Output::Ui(Model::Chat(ChatUpdate::Open { .. })))
    })
    .await;
    st.settle(150).await;
    c.rig.board.say(vec![0; 16_000]);
    c.rig.voice_log.borrow_mut().clear();
    st.forget();
    st.press(zone::CHAT_CALL);
    st.wait_for("the line", phase(CallPhase::Listening)).await;
    st.press(zone::CALL_HANGUP);
    st.wait_for("the end", phase(CallPhase::Ended(CallEnd::Normal)))
        .await;
    st.settle(200).await;
    c.rig.voice_log.borrow().clone()
}

/// The origin the mint names: the connection opened ahead is the call's, nothing else is
/// dialled.
#[test]
fn the_line_opened_ahead_is_the_calls() {
    let server = Server::start(json!({}));
    let ws = server.fake.urls().xai_ws;
    scenario(&server, CORE2_V13, config(&ws), async |c| {
        let log = call_once(c).await;
        assert_eq!(
            log,
            vec![format!("{} tls=true alpn=[]", host_port(&ws))],
            "one connection, opened ahead"
        );
        assert!(
            c.server.fake.calls().iter().all(|call| !call.open),
            "no socket stays open"
        );
    });
}

/// Another origin than the one the mint names (and one where nobody answers): the call
/// connects after the mint, as without the setting.
#[test]
fn a_line_to_another_host_is_not_used() {
    let server = Server::start(json!({}));
    let urls = server.fake.urls();
    // the same listener by another name: another host to the call
    assert!(urls.xai_ws.contains("127.0.0.1"), "{}", urls.xai_ws);
    let other = urls.xai_ws.replacen("127.0.0.1", "localhost", 1);
    scenario(&server, CORE2_V13, config(&other), async |c| {
        let log = call_once(c).await;
        assert_eq!(
            log,
            vec![
                format!("{} tls=true alpn=[]", host_port(&other)),
                format!("{} tls=true alpn=[]", host_port(&urls.xai_ws)),
            ],
            "the line ahead, then the realtime host's"
        );
    });
    let server = Server::start(json!({}));
    let ws = server.fake.urls().xai_ws;
    scenario(&server, CORE2_V13, config("wss://127.0.0.1:9"), async |c| {
        let log = call_once(c).await;
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[1], format!("{} tls=true alpn=[]", host_port(&ws)));
    });
}
