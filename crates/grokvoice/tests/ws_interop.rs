//! The WebSocket client and the call session against an independent WebSocket implementation
//! (tungstenite as the server): handshake details, masking, fragmented messages, WebSocket
//! pings, the close handshake, and the silence watchdog.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use audiokit::playout::{Playout, PlayoutConfig};
use audiokit::turn::Duplex;
use common::*;
use futures_util::{SinkExt, StreamExt};
use grokvoice::call::{
    CallBuffers, CallConfig, CallEvent, CallSession, EndReason, EndUserCredential, VoiceSecret,
};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
struct Seen {
    path: String,
    protocols: String,
    origin: String,
    texts: Vec<String>,
    pongs: Vec<Vec<u8>>,
    close: Option<(u16, String)>,
}

/// What the test server does after the handshake.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Fragmented audio, a WebSocket ping, then wait for the client's close.
    Talk,
    /// A JSON `ping` event, then silence (the connection stays open).
    GoSilent,
}

async fn server(mode: Mode, select_protocol: bool) -> (u16, Arc<Mutex<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let seen = seen2;
        let seen_hs = seen.clone();
        let callback = move |req: &Request, mut resp: Response| {
            let mut s = seen_hs.lock().unwrap();
            s.path = req.uri().to_string();
            let header = |name: &str| {
                req.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned()
            };
            s.protocols = header("sec-websocket-protocol");
            s.origin = header("origin");
            if select_protocol {
                // Select the *second* offered protocol: the client must accept the server's choice.
                let second = s
                    .protocols
                    .split(',')
                    .nth(1)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                resp.headers_mut()
                    .insert("sec-websocket-protocol", second.parse().unwrap());
            }
            Ok(resp)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(socket, callback)
            .await
            .expect("server handshake");
        ws.send(Message::text(
            r#"{"type":"session.created","session":{"id":"s1"}}"#,
        ))
        .await
        .unwrap();
        ws.send(Message::text(
            r#"{"type":"conversation.created","conversation":{"id":"conv_interop"}}"#,
        ))
        .await
        .unwrap();
        match mode {
            Mode::GoSilent => {
                ws.send(Message::text(r#"{"type":"ping","timestamp":1}"#))
                    .await
                    .unwrap();
                // Keep reading (and so keep the socket open) but never send again.
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(t) = msg {
                        seen.lock().unwrap().texts.push(t.to_string());
                    }
                }
            }
            Mode::Talk => {
                ws.send(Message::Ping(b"hb-1".to_vec().into()))
                    .await
                    .unwrap();
                // One audio delta of 3000 samples as three fragments, with a ping in between.
                let pcm: Vec<u8> = (0..3000i32)
                    .flat_map(|i| ((i * 7 % 2000 - 1000) as i16).to_le_bytes())
                    .collect();
                let event = format!(
                    r#"{{"type":"response.output_audio.delta","item_id":"item_1","response_id":"resp_1","delta":"{}"}}"#,
                    grokpb::b64::encode(&pcm)
                );
                let bytes = event.into_bytes();
                let (a, rest) = bytes.split_at(100);
                let (b, c) = rest.split_at(4001);
                ws.send(Message::Frame(Frame::message(
                    a.to_vec(),
                    OpCode::Data(Data::Text),
                    false,
                )))
                .await
                .unwrap();
                ws.send(Message::Frame(Frame::message(
                    b.to_vec(),
                    OpCode::Data(Data::Continue),
                    false,
                )))
                .await
                .unwrap();
                ws.send(Message::Ping(b"hb-2".to_vec().into()))
                    .await
                    .unwrap();
                ws.send(Message::Frame(Frame::message(
                    c.to_vec(),
                    OpCode::Data(Data::Continue),
                    true,
                )))
                .await
                .unwrap();
                ws.send(Message::text(
                    r#"{"type":"response.done","response":{"id":"resp_1","status":"completed"}}"#,
                ))
                .await
                .unwrap();
                while let Some(Ok(msg)) = ws.next().await {
                    let mut s = seen.lock().unwrap();
                    match msg {
                        Message::Text(t) => s.texts.push(t.to_string()),
                        Message::Pong(p) => s.pongs.push(p.to_vec()),
                        Message::Close(frame) => {
                            s.close = Some(frame.map_or((1005, String::new()), |f| {
                                (u16::from(f.code), f.reason.to_string())
                            }));
                            // tungstenite answers the close itself.
                        }
                        _ => {}
                    }
                }
            }
        }
    });
    (port, seen)
}

type Sink = Playout<Vec<i16>>;

fn sink() -> Sink {
    Playout::new(vec![0i16; 24_000], PlayoutConfig::default())
}

#[tokio::test]
async fn call_session_against_tungstenite() {
    let (port, seen) = server(Mode::Talk, true).await;
    let url = format!("ws://127.0.0.1:{port}/v1/realtime/bots/b1?region=eu");
    let secret = VoiceSecret {
        websocket_url: &url,
        model: "grok-voice",
        client_secret: "secret-abc",
        credential: EndUserCredential::PartnerToken("partner-xyz"),
        expires_at_unix_seconds: 0,
        server_run: true,
    };
    let mut connector = TestConnector::new(&[]);
    connector.read_chunk = 11;
    let (mut rx, mut tx, mut hold) = (vec![0u8; 512], vec![0u8; 2048], vec![0u8; 128]);
    let mut cfg = CallConfig::new(Duplex::Full, 24_000, 24_000);
    cfg.extra_headers = &[("Origin", "app://station")];
    cfg.local_barge_in = false;
    let bufs = CallBuffers {
        rx: &mut rx,
        tx: &mut tx,
        hold: &mut hold,
    };
    let mut call = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        bufs,
        TestRng(77),
        sink(),
        &SystemClock,
    )
    .await
    .expect("dial");

    let mut got_audio = 0;
    let mut ready = false;
    let deadline = tokio::time::Instant::now() + T;
    while got_audio < 3000 {
        match tokio::time::timeout_at(deadline, call.next_event())
            .await
            .expect("event in time")
        {
            CallEvent::Ready => ready = true,
            CallEvent::BotAudio { samples } => got_audio += samples,
            CallEvent::Ended { reason, detail, .. } => panic!("ended: {reason:?} {detail}"),
            _ => {}
        }
    }
    assert!(ready);
    assert_eq!(call.conversation_id(), "conv_interop");
    // The fragmented delta arrived whole and in order.
    let mut played = vec![0i16; 3000];
    let mut out = vec![0i16; 4000];
    // (the playout buffer fades in: compare what was queued through its length and tail)
    assert_eq!(call.sink().len(), 3000);
    call.sink().end_of_stream();
    let real = call.sink().pop(&mut out);
    assert_eq!(real, 3000);
    played.copy_from_slice(&out[..3000]);
    let want: Vec<i16> = (0..3000i32).map(|i| (i * 7 % 2000 - 1000) as i16).collect();
    assert_eq!(&played[1000..], &want[1000..]);

    // Our audio reaches the server unharmed through masking.
    let mic: Vec<i16> = (0..2400).map(|i| ((i * 37) % 3000 - 1500) as i16).collect();
    call.push_mic(&mic).await.unwrap();
    // Let the pongs go out and the server's response.done come in.
    let _ = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            call.next_event().await;
        }
    })
    .await;
    call.hang_up().await;
    assert!(matches!(
        call.next_event().await,
        CallEvent::Ended {
            reason: EndReason::HungUp,
            code: 1000,
            ..
        }
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let s = seen.lock().unwrap();
    assert_eq!(s.path, "/v1/realtime/bots/b1?region=eu&model=grok-voice");
    assert_eq!(
        s.protocols,
        "xai-client-secret.secret-abc, xai-partner-token.partner-xyz"
    );
    assert_eq!(s.origin, "app://station");
    assert_eq!(s.close, Some((1000, String::new())));
    let first: serde_json::Value = serde_json::from_str(&s.texts[0]).unwrap();
    assert_eq!(first["type"], "session.update");
    assert_eq!(first["session"]["turn_detection"]["type"], "server_vad");
    assert_eq!(
        first["session"]["audio"]["output"]["format"],
        serde_json::json!({"type": "audio/pcm", "rate": 24000})
    );
    assert_eq!(first["session"]["audio"]["output"]["speed"], 1.0);
    let mut uplink = Vec::new();
    for text in &s.texts[1..] {
        let v: serde_json::Value = serde_json::from_str(text).expect("client frames are JSON");
        match v["type"].as_str().unwrap() {
            "input_audio_buffer.append" => uplink.extend(bytes_to_samples(
                &grokpb::b64::decode(v["audio"].as_str().unwrap()).unwrap(),
            )),
            "response.audio.delta.playback_completed" => assert_eq!(v["response_id"], "resp_1"),
            other => panic!("unexpected client event {other}"),
        }
    }
    // The last, unfinished 40 ms frame is not sent at hang-up.
    assert!(
        uplink.len() >= 1920 && uplink == mic[..uplink.len()],
        "{} samples",
        uplink.len()
    );
    assert_eq!(
        s.pongs,
        [b"hb-1".to_vec(), b"hb-2".to_vec()],
        "WebSocket pings are answered with their payload"
    );
}

#[tokio::test]
async fn a_silent_path_is_detected_and_no_subprotocol_is_fine() {
    let (port, _seen) = server(Mode::GoSilent, false).await;
    let url = format!("ws://127.0.0.1:{port}/v1/realtime");
    let secret = VoiceSecret {
        websocket_url: &url,
        model: "m",
        client_secret: "s",
        credential: EndUserCredential::None,
        expires_at_unix_seconds: 0,
        server_run: false,
    };
    let mut connector = TestConnector::new(&[]);
    let (mut rx, mut tx, mut hold) = (vec![0u8; 512], vec![0u8; 2048], vec![0u8; 128]);
    let mut cfg = CallConfig::new(Duplex::Half, 16_000, 24_000);
    cfg.silence_timeout = embassy_time::Duration::from_millis(600);
    let bufs = CallBuffers {
        rx: &mut rx,
        tx: &mut tx,
        hold: &mut hold,
    };
    let mut call = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        bufs,
        TestRng(78),
        sink(),
        &SystemClock,
    )
    .await
    .expect("dial without a selected subprotocol");
    let started = std::time::Instant::now();
    loop {
        if let CallEvent::Ended {
            reason,
            code,
            detail,
        } = tokio::time::timeout(T, call.next_event())
            .await
            .expect("the watchdog fires")
        {
            assert_eq!(
                (reason, code, detail),
                (EndReason::Dropped, 0, "no frames from the server")
            );
            break;
        }
    }
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(600) && waited < Duration::from_secs(4),
        "{waited:?}"
    );
}
