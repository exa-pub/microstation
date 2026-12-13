//! Robustness tests: random, truncated and mutated server data must end in an error or a
//! degraded result, never in a panic, a hang or unbounded memory.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use embassy_time::Duration;
use grokpb::aiserver::v1 as pb;
use grokpb::connect::{self as wire, Code, ConnectError, EndStream};
use grokpb::Message;

use crate::computer::exec::parse_exec;
use crate::computer::poll::tests::{sample, Collect};
use crate::computer::poll::{walk_poll, PollLimits};
use crate::computer::MachineRecord;
use crate::connect::{
    next_envelope, read_end, read_message, Auth, CallMeta, CallOpts, ClientInfo, Rpc,
};
use crate::http::{ConnConfig, ConnRole, HeadWriter, HttpConn, Method, NoBody, Origin, Request};
use crate::json::{self, JsonHandler};
use crate::pbstream::{PbReader, Wire};
use crate::session::StoredSession;
use crate::stream::SliceStream;
use crate::testutil::{block_on, MockConnector, NoClock, Script};
use crate::time::TimeBase;
use crate::transcript::{parse_row, RowLimits};

/// xorshift64*: deterministic, so a failure can be reproduced from its round number.
struct Rand(u64);

impl Rand {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let len = self.below(max + 1);
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// A damaged copy of `good`: truncated, with flipped, inserted or removed bytes, or
    /// replaced by noise.
    fn damage(&mut self, good: &[u8]) -> Vec<u8> {
        let mut out = good.to_vec();
        match self.below(6) {
            0 => out.truncate(self.below(out.len() + 1)),
            1 => {
                for _ in 0..1 + self.below(4) {
                    if !out.is_empty() {
                        let at = self.below(out.len());
                        out[at] ^= 1 << self.below(8);
                    }
                }
            }
            2 => {
                let at = self.below(out.len() + 1);
                let extra = self.bytes(12);
                out.splice(at..at, extra);
            }
            3 => {
                if !out.is_empty() {
                    let at = self.below(out.len());
                    let n = 1 + self.below(8.min(out.len() - at));
                    out.drain(at..at + n);
                }
            }
            4 => {
                if !out.is_empty() {
                    let at = self.below(out.len());
                    out[at] = [0u8, 0xff, b'\r', b'\n', b'"', b'{', 0x80][self.below(7)];
                }
            }
            _ => out = self.bytes(good.len().max(16)),
        }
        out
    }
}

struct Sink(usize);

impl JsonHandler for Sink {
    fn key(&mut self, key: &str) {
        self.0 += key.len();
    }
    fn string_chunk(&mut self, chunk: &str) {
        assert!(!chunk.is_empty());
        self.0 += chunk.len();
    }
    fn number(&mut self, text: &str) {
        self.0 += text.len();
    }
}

#[test]
fn json_parser_survives_anything() {
    let mut rand = Rand(1);
    let good =
        br#"{"a":[1,-2.5e3,true,null,"x\ny \u00e9 \ud83d\ude00"],"b":{"c":"d","":{}},"e":[[],{}]}"#;
    for round in 0..4000 {
        let doc = rand.damage(good);
        let piece = 1 + rand.below(9);
        let mut parser = json::JsonParser::new();
        let mut sink = Sink(0);
        let mut failed = false;
        for chunk in doc.chunks(piece) {
            if parser.feed(chunk, &mut sink).is_err() {
                failed = true;
                break;
            }
        }
        if !failed {
            let _ = parser.finish(&mut sink);
        }
        // Whatever was delivered is bounded by the input.
        assert!(sink.0 <= doc.len() * 3 + 8, "round {round}");
        let _ = json::extract(&doc, &["a", "b"], 16);
    }
}

#[test]
fn transcript_rows_survive_anything() {
    let mut rand = Rand(2);
    let bodies: [&[u8]; 3] = [
        br#"{"kind":"message","id":"m","role":"user","content":"What can you do?","isStreaming":false,"clientNonce":"n","timestampMs":1765240000000}"#,
        br#"{"kind":"send-message","id":"b","timestampMs":1,"message":{"type":"text","content":"**markdown** \"quoted\" \u00e9"},"streaming":true}"#,
        br#"{"kind":"tool-call","title":"Shell","status":"done","tool":{"name":"x"},"input":{"a":[1,{"b":null}]}}"#,
    ];
    for round in 0..3000 {
        let body = rand.damage(bodies[round % 3]);
        let kinds = ["", "message", "send-message", "notice", "weird"];
        let row = parse_row(
            &body,
            kinds[rand.below(5)],
            "",
            &RowLimits {
                max_text: 1 + rand.below(64),
            },
        );
        assert!(
            row.text.len() <= 64 + 32,
            "round {round}: {}",
            row.text.len()
        );
    }
}

#[test]
fn exec_requests_and_stored_records_survive_anything() {
    let mut rand = Rand(3);
    let good = br#"{"id":7,"execId":"e","shellStreamArgs":{"command":"ls -la","workingDirectory":"/sd","timeout":30000,"adminCommandDenylist":["rm"],"requestedSandboxPolicy":{"type":"TYPE_INSECURE_NONE"}}}"#;
    let session = StoredSession {
        access_token: "a".into(),
        refresh_token: "r".into(),
        dpop_key: Some([1; 32]),
        auth_id: Some("u".into()),
        team_id: Some(2),
        email: None,
        expires_at_ms: Some(3),
    }
    .to_bytes();
    let machine = MachineRecord {
        machine_id: "m".into(),
        credential: None,
    }
    .to_bytes();
    for _ in 0..3000 {
        let _ = parse_exec(&rand.damage(good));
        let _ = StoredSession::from_bytes(&rand.damage(&session));
        let _ = MachineRecord::from_bytes(&rand.damage(&machine));
    }
}

#[test]
fn streaming_protobuf_reader_survives_anything() {
    let mut rand = Rand(4);
    let (good, _) = sample();
    for round in 0..3000 {
        let wire = rand.damage(&good);
        let piece = 1 + rand.below(300);
        let mut handler = Collect {
            refuse_uploads: round % 5 == 0,
            ..Default::default()
        };
        let limits = PollLimits {
            max_json: 1 + rand.below(200),
            max_text: 1 + rand.below(40),
        };
        let result = block_on(walk_poll(
            SliceStream::pieces(&wire, piece),
            &limits,
            &mut handler,
        ));
        // Never more is handed to the handler than the input holds, whatever lengths the
        // message claims.
        let received: usize = handler.uploads.iter().map(|u| u.4.len()).sum();
        assert!(received <= wire.len(), "round {round}");
        for request in &handler.requests {
            assert!(
                request.queue_id.len() <= 40 && request.request_id.len() <= 40,
                "round {round}"
            );
        }
        let _ = result;
        // The generic reader on pure noise.
        let noise = rand.bytes(64);
        let _ = block_on(async {
            let mut r = PbReader::new(SliceStream::pieces(&noise, 1 + round % 7));
            let mut out = Vec::new();
            while let Some(tag) = r.tag(None).await? {
                match tag.wire {
                    Wire::Len if round % 2 == 0 => {
                        r.bytes(None, 16, &mut out).await?;
                    }
                    wire => r.skip(wire, None).await?,
                }
                assert!(out.len() <= 16);
            }
            crate::error::Result::Ok(())
        });
    }
}

fn http_blob(status: &str, headers: &str, body: &[u8], chunk: Option<usize>) -> Vec<u8> {
    let mut out = alloc::format!("HTTP/1.1 {status}\r\n{headers}").into_bytes();
    match chunk {
        Some(size) => {
            out.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
            for c in body.chunks(size.max(1)) {
                out.extend_from_slice(alloc::format!("{:x}\r\n", c.len()).as_bytes());
                out.extend_from_slice(c);
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"0\r\n\r\n");
        }
        None => {
            out.extend_from_slice(
                alloc::format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes(),
            );
            out.extend_from_slice(body);
        }
    }
    out
}

fn not_empty(mut blob: Vec<u8>) -> Vec<u8> {
    // An empty blob means "never answers" to the mock; a fuzzed answer is at least one byte.
    if blob.is_empty() {
        blob.push(b'H');
    }
    blob
}

#[test]
fn http_response_parser_survives_anything() {
    let mut rand = Rand(5);
    let body: Vec<u8> = (0..700u32).map(|i| (i % 251) as u8).collect();
    let good = [
        http_blob(
            "200 OK",
            "Content-Type: application/proto\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\n",
            &body,
            None,
        ),
        http_blob(
            "200 OK",
            "Content-Type: application/proto\r\nConnection: keep-alive\r\n",
            &body,
            Some(97),
        ),
        http_blob(
            "503 Service Unavailable",
            "Content-Type: application/json\r\nRetry-After: 3\r\n",
            br#"{"code":"unavailable","message":"later"}"#,
            None,
        ),
        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nclose delimited body".to_vec(),
    ];
    let cfg = ConnConfig {
        rx_buf: 512,
        tx_buf: 512,
        io_timeout: Duration::from_millis(200),
        ..ConnConfig::default()
    };
    for round in 0..2500 {
        let blob = not_empty(rand.damage(&good[round % good.len()]));
        let connector = MockConnector::new(Script::new(&[&blob]), 1 + rand.below(600));
        block_on(async {
            let mut conn = HttpConn::new(
                &connector,
                Origin::parse("http://fuzz.test").unwrap(),
                ConnRole::Unary,
                cfg,
            );
            let none = |_: &mut HeadWriter<'_>| {};
            let request = Request {
                method: Method::Get,
                path: "/",
                headers: &none,
                capture: ["retry-after", "x-none"],
            };
            if let Ok(head) = conn.request(&request, &mut NoBody).await {
                assert!(
                    (200..1000).contains(&head.status) || head.status < 200,
                    "round {round}: status {}",
                    head.status
                );
                let mut total = 0usize;
                loop {
                    match conn.fill().await {
                        Ok([]) | Err(_) => break,
                        Ok(piece) => {
                            let n = piece.len();
                            assert!(n <= 512, "round {round}");
                            total += n;
                            conn.consume(n);
                        }
                    }
                    assert!(
                        total <= blob.len(),
                        "round {round}: body longer than the input"
                    );
                }
            }
        });
    }
}

#[test]
fn connect_unary_and_stream_handling_survive_anything() {
    let mut rand = Rand(6);
    let clock = NoClock;
    let time = TimeBase::new(&clock);
    let info = ClientInfo::new("1.9.0", "linux");
    let rpc = Rpc {
        info: &info,
        time: &time,
    };
    let me = pb::GetMeResponse {
        auth_id: "user".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let error = ConnectError::new(Code::Unauthenticated, "no")
        .with_error_details(46)
        .to_json();
    use pb::watch_grok_bot_user_computer_requests_event::Event;
    let mut stream = Vec::new();
    for event in [
        Event::Connected(pb::WatchGrokBotUserComputerConnected {
            pending_request_count: 2,
        }),
        Event::Notify(pb::WatchGrokBotUserComputerNotify {}),
        Event::Heartbeat(pb::WatchGrokBotUserComputerHeartbeat {
            pending_request_count: 0,
        }),
    ] {
        wire::encode_message(
            &pb::WatchGrokBotUserComputerRequestsEvent { event: Some(event) },
            &mut stream,
        );
    }
    wire::encode_end_stream(
        &EndStream::error(ConnectError::new(Code::Unavailable, "restart")),
        &mut stream,
    );
    let cfg = ConnConfig {
        rx_buf: 512,
        tx_buf: 1024,
        io_timeout: Duration::from_millis(200),
        ..ConnConfig::default()
    };
    let origin = Origin::parse("http://fuzz.test").unwrap();
    for round in 0..1500 {
        // Unary: success and error bodies, damaged at the HTTP or at the payload level.
        let payload = if round % 2 == 0 {
            rand.damage(&me)
        } else {
            me.clone()
        };
        let unary = match round % 3 {
            0 => http_blob(
                "200 OK",
                "Content-Type: application/proto\r\n",
                &payload,
                None,
            ),
            1 => http_blob(
                "401 Unauthorized",
                "Content-Type: application/json\r\n",
                &rand.damage(error.as_bytes()),
                Some(7),
            ),
            _ => rand.damage(&http_blob(
                "200 OK",
                "Content-Type: application/proto\r\n",
                &me,
                Some(5),
            )),
        };
        let connector = MockConnector::new(Script::new(&[&not_empty(unary)]), 1 + rand.below(300));
        block_on(async {
            let mut conn = HttpConn::new(&connector, origin.clone(), ConnRole::Unary, cfg);
            let opts = CallOpts {
                max_response: 2048,
                ..CallOpts::default()
            };
            let _ = rpc
                .unary::<_, _, pb::GetMeResponse>(
                    &mut conn,
                    &Auth::Computer,
                    "/x",
                    &pb::GetMeRequest::default(),
                    &opts,
                    &mut CallMeta::default(),
                )
                .await;
        });
        // Server stream: envelopes damaged before or after chunking.
        let body = if round % 2 == 0 {
            rand.damage(&stream)
        } else {
            stream.clone()
        };
        let mut blob = http_blob(
            "200 OK",
            "Content-Type: application/connect+proto\r\n",
            &body,
            Some(1 + rand.below(40)),
        );
        if round % 4 == 3 {
            blob = rand.damage(&blob);
        }
        let connector = MockConnector::new(Script::new(&[&not_empty(blob)]), 1 + rand.below(300));
        block_on(async {
            let mut conn = HttpConn::new(&connector, origin.clone(), ConnRole::Watch, cfg);
            let req = pb::WatchGrokBotUserComputerRequestsRequest::default();
            if rpc
                .open_stream(
                    &mut conn,
                    &Auth::Computer,
                    "/w",
                    &req,
                    Duration::from_secs(1),
                )
                .await
                .is_err()
            {
                return;
            }
            // A stream of garbage ends in an error within a bounded number of envelopes.
            for _ in 0..body.len() + 8 {
                let Ok(head) = next_envelope(&mut conn).await else {
                    return;
                };
                if head.is_end() {
                    let _ = read_end(&mut conn, head.len).await;
                    return;
                }
                if read_message::<_, pb::WatchGrokBotUserComputerRequestsEvent>(
                    &mut conn, head.len, 256,
                )
                .await
                .is_err()
                {
                    return;
                }
            }
            panic!("round {round}: the stream never ended");
        });
    }
    let _ = (vec![0u8; 0], String::new());
}
