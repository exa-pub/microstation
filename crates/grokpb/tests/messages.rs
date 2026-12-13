//! Wire-level checks of the trimmed messages: field numbers and skipping of unknown fields.

use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::{ai_service, dashboard_service, grok_bot_service};
use grokpb::Message;

#[test]
fn method_paths() {
    assert_eq!(dashboard_service::GET_ME, "/aiserver.v1.DashboardService/GetMe");
    assert_eq!(grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, "/aiserver.v1.GrokBotService/PollGrokBotUserComputerRequests");
    assert_eq!(grok_bot_service::WATCH_GROK_BOT_TRANSCRIPTS, "/aiserver.v1.GrokBotService/WatchGrokBotTranscripts");
    assert_eq!(grok_bot_service::MINT_SAND_VOICE_CALL_SECRET, "/aiserver.v1.GrokBotService/MintSandVoiceCallSecret");
    assert_eq!(ai_service::STREAM_STT, "/aiserver.v1.AiService/StreamStt");
    assert_eq!(grok_bot_service::SERVICE_NAME, "aiserver.v1.GrokBotService");
}

#[test]
fn field_numbers_match_the_spec() {
    // Poll request: machine_id = 1, credential = 2, ack_ids = 3 (repeated), limit = 4.
    let req = pb::PollGrokBotUserComputerRequestsRequest { machine_id: "m".into(), credential: "c".into(), ack_ids: vec!["q1".into()], limit: 64 };
    assert_eq!(req.encode_to_vec(), [0x0a, 1, b'm', 0x12, 1, b'c', 0x1a, 2, b'q', b'1', 0x20, 64]);
    // Watch events: connected = 1 { pending_request_count = 1 }, notify = 2 {}, heartbeat = 3.
    use pb::watch_grok_bot_user_computer_requests_event::Event;
    let decode = |bytes: &[u8]| pb::WatchGrokBotUserComputerRequestsEvent::decode(bytes).unwrap().event;
    assert_eq!(decode(&[0x0a, 2, 0x08, 5]), Some(Event::Connected(pb::WatchGrokBotUserComputerConnected { pending_request_count: 5 })));
    assert_eq!(decode(&[0x12, 0]), Some(Event::Notify(pb::WatchGrokBotUserComputerNotify {})));
    assert_eq!(decode(&[0x1a, 0]), Some(Event::Heartbeat(pb::WatchGrokBotUserComputerHeartbeat { pending_request_count: 0 })));
    // Response frame: request_id = 1, file = 4 { data = 1, seq = 2, last = 3 }, keep-alive = 9.
    use pb::grok_bot_user_computer_response_frame::Frame;
    let file = pb::GrokBotUserComputerResponseFrame { request_id: "r".into(), frame: Some(Frame::File(pb::GrokBotUserComputerFile { data: vec![7], seq: 2, last: true })) };
    assert_eq!(file.encode_to_vec(), [0x0a, 1, b'r', 0x22, 7, 0x0a, 1, 7, 0x10, 2, 0x18, 1]);
    let keepalive = pb::GrokBotUserComputerResponseFrame { request_id: "r".into(), frame: Some(Frame::MessagesAccepted(pb::GrokBotUserComputerMessagesAccepted {})) };
    assert_eq!(keepalive.encode_to_vec(), [0x0a, 1, b'r', 0x4a, 0]);
    // Send: agent_id = 1, message_id = 2, text = 3, source = 13, initiator = 18, send_source = 21.
    let send = pb::SendGrokBotUserMessageRequest { agent_id: "a".into(), source: 1, initiator: 1, send_source: 1, ..Default::default() };
    assert_eq!(send.encode_to_vec(), [0x0a, 1, b'a', 0x68, 1, 0x90, 0x01, 1, 0xa8, 0x01, 1]);
    // Mint response: the credential oneof is 5 / 6, server_run = 7.
    use pb::mint_sand_voice_call_secret_response::EndUserCredential;
    let mint = pb::MintSandVoiceCallSecretResponse { end_user_credential: Some(EndUserCredential::CursorGrant("g".into())), server_run: true, ..Default::default() };
    assert_eq!(mint.encode_to_vec(), [0x32, 1, b'g', 0x38, 1]);
}

#[test]
fn trimmed_messages_skip_what_they_do_not_declare() {
    // GetMeResponse with upstream fields this crate dropped: 6 (workos_id), 23 (bool), 28.
    let mut wire = pb::GetMeResponse { auth_id: "acct".into(), email: Some("a@b.c".into()), ..Default::default() }.encode_to_vec();
    wire.extend_from_slice(&[0x32, 3, b'w', b'o', b's']); // field 6, string
    wire.extend_from_slice(&[0xb8, 0x01, 1]); // field 23, varint
    wire.extend_from_slice(&[0xe2, 0x01, 2, b'u', b'c']); // field 28, string
    let me = pb::GetMeResponse::decode(wire.as_slice()).unwrap();
    assert_eq!((me.auth_id.as_str(), me.email.as_deref()), ("acct", Some("a@b.c")));

    // A transcript watch frame of an undeclared kind (13 = client_event) decodes as "no frame".
    let frame = pb::GrokBotTranscriptWatchFrame::decode([0x6a, 2, 0x0a, 0].as_slice()).unwrap();
    assert!(frame.frame.is_none());
    // A request frame with an unknown oneof member keeps its request id: the device answers
    // "does not understand".
    let unknown = pb::GrokBotUserComputerRequestFrame::decode([0x0a, 2, b'r', b'9', 0x82, 0x01, 0].as_slice()).unwrap();
    assert_eq!((unknown.request_id.as_str(), unknown.frame.is_none()), ("r9", true));
}
