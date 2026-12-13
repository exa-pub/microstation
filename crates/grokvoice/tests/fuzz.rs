//! Randomised tests of the parsers that face the network: structured inputs with a known
//! answer at random chunkings, mutated inputs and plain noise. Deterministic (fixed seeds);
//! `FUZZ_ITERS` scales the number of cases (default 1500 per parser).
//!
//! The properties: no panic, guaranteed progress (every call consumes input or yields an
//! item), bounded memory, and for well-formed input the exact expected output.

mod common;

use common::TestRng;
use grokvoice::http1::{BodyReader, ContentType, ResponseHead};
use grokvoice::json::{Token, Tokenizer};
use grokvoice::pbstream::{PbItem, PbWalker};
use grokvoice::realtime::{EventKind, EventParser, Item};
use grokvoice::ws::{FrameDecoder, WsItem};
use serde_json::{json, Value};

fn iters() -> usize {
    std::env::var("FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1500)
}

fn mutate(rng: &mut TestRng, data: &mut Vec<u8>) {
    for _ in 0..1 + rng.below(4) {
        if data.is_empty() {
            data.push(rng.next_u64() as u8);
            continue;
        }
        let at = rng.below(data.len());
        match rng.below(5) {
            0 => data[at] ^= 1 << rng.below(8),
            1 => data[at] = rng.next_u64() as u8,
            2 => {
                data.remove(at);
            }
            3 => data.insert(at, rng.next_u64() as u8),
            _ => {
                let end = (at + 1 + rng.below(16)).min(data.len());
                data.drain(at..end);
            }
        }
    }
}

fn noise(rng: &mut TestRng, max: usize) -> Vec<u8> {
    let n = rng.below(max);
    (0..n).map(|_| rng.next_u64() as u8).collect()
}

/// Splits `data` into random pieces.
fn pieces<'a>(rng: &mut TestRng, mut data: &'a [u8]) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let style = rng.below(4);
    while !data.is_empty() {
        let max = match style {
            0 => 1,
            1 => 7,
            2 => 300,
            _ => data.len(),
        };
        let n = (1 + rng.below(max)).min(data.len());
        out.push(&data[..n]);
        data = &data[n..];
    }
    out
}

// -------------------------------------------------------------------------------------------
// WebSocket frames
// -------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ws {
    Msg(bool, Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(u16, Vec<u8>),
}

fn ws_frame(out: &mut Vec<u8>, opcode: u8, fin: bool, payload: &[u8]) {
    out.push((if fin { 0x80 } else { 0 }) | opcode);
    match payload.len() {
        n if n < 126 => out.push(n as u8),
        n if n <= 0xFFFF => {
            out.push(126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
}

/// Decodes a byte stream; `Err(())` on a protocol error. Panics if the decoder stops making
/// progress.
fn ws_decode(rng: &mut TestRng, wire: &[u8]) -> Result<Vec<Ws>, ()> {
    let mut dec = FrameDecoder::new();
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for piece in pieces(rng, wire) {
        let mut rest = piece;
        let mut guard = 0;
        loop {
            guard += 1;
            assert!(guard < 4 * piece.len() + 16, "no progress");
            let (n, item) = dec.feed(rest).map_err(|_| ())?;
            assert!(n <= rest.len());
            rest = &rest[n..];
            match item {
                WsItem::NeedMore => {
                    assert!(rest.is_empty(), "NeedMore with input left");
                    break;
                }
                WsItem::Data { data, .. } => {
                    assert!(!data.is_empty());
                    cur.extend_from_slice(data);
                }
                WsItem::MessageEnd { text } => out.push(Ws::Msg(text, std::mem::take(&mut cur))),
                WsItem::Ping(p) => out.push(Ws::Ping(p.to_vec())),
                WsItem::Pong(p) => out.push(Ws::Pong(p.to_vec())),
                WsItem::Close { code, reason } => out.push(Ws::Close(code, reason.to_vec())),
            }
        }
    }
    Ok(out)
}

#[test]
fn fuzz_websocket_frames() {
    let mut rng = TestRng(0x5EED_0001);
    for case in 0..iters() {
        // A valid stream of messages, some fragmented, with control frames in between.
        let mut wire = Vec::new();
        let mut want = Vec::new();
        for _ in 0..1 + rng.below(6) {
            match rng.below(8) {
                0 => {
                    let p = noise(&mut rng, 126);
                    ws_frame(&mut wire, 0x9, true, &p);
                    want.push(Ws::Ping(p));
                }
                1 => {
                    let p = noise(&mut rng, 126);
                    ws_frame(&mut wire, 0xA, true, &p);
                    want.push(Ws::Pong(p));
                }
                _ => {
                    let len = [0, 1, 125, 126, 127, 300, 65_535, 65_536, 70_000][rng.below(9)];
                    let len = if rng.below(3) == 0 {
                        len
                    } else {
                        rng.below(len + 1)
                    };
                    let payload: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
                    let text = rng.below(2) == 0;
                    let mut rest = &payload[..];
                    let mut first = true;
                    loop {
                        let take = if rng.below(3) == 0 {
                            rest.len()
                        } else {
                            rng.below(rest.len() + 1)
                        };
                        let last = take == rest.len();
                        ws_frame(
                            &mut wire,
                            if !first {
                                0
                            } else if text {
                                1
                            } else {
                                2
                            },
                            last,
                            &rest[..take],
                        );
                        rest = &rest[take..];
                        first = false;
                        if last {
                            break;
                        }
                        if rng.below(4) == 0 {
                            ws_frame(&mut wire, 0x9, true, b"mid");
                            want.push(Ws::Ping(b"mid".to_vec()));
                        }
                    }
                    // Pings inside a fragmented message are reported before its end.
                    want.push(Ws::Msg(text, payload));
                }
            }
        }
        if rng.below(2) == 0 {
            let code = 1000 + rng.below(4000) as u16;
            let mut p = code.to_be_bytes().to_vec();
            p.extend(noise(&mut rng, 100));
            ws_frame(&mut wire, 0x8, true, &p);
            want.push(Ws::Close(code, p[2..].to_vec()));
        }
        assert_eq!(
            ws_decode(&mut rng, &wire).as_ref(),
            Ok(&want),
            "case {case}"
        );

        // The same stream damaged, and noise: any outcome but a panic or a stall.
        let mut bad = wire.clone();
        bad.truncate(4096.min(bad.len()));
        mutate(&mut rng, &mut bad);
        let _ = ws_decode(&mut rng, &bad);
        let junk = noise(&mut rng, 512);
        let _ = ws_decode(&mut rng, &junk);
    }
}

// -------------------------------------------------------------------------------------------
// JSON tokenizer and the realtime event parser
// -------------------------------------------------------------------------------------------

fn random_string(rng: &mut TestRng, max: usize) -> String {
    let n = rng.below(max + 1);
    let alphabet: Vec<char> = "abcXYZ019 _-.,:;!?\"\\/\n\t\r\u{8}\u{c}\u{1}éЖ字😀{}[]"
        .chars()
        .collect();
    (0..n)
        .map(|_| alphabet[rng.below(alphabet.len())])
        .collect()
}

fn random_value(rng: &mut TestRng, depth: usize) -> Value {
    match rng.below(if depth > 3 { 5 } else { 7 }) {
        0 => Value::Null,
        1 => Value::Bool(rng.below(2) == 0),
        2 => json!(rng.next_u64() as i64 >> rng.below(60)),
        3 => json!((rng.next_u64() % 100_000) as f64 / 8.0),
        4 => Value::String(random_string(rng, 40)),
        5 => Value::Array(
            (0..rng.below(4))
                .map(|_| random_value(rng, depth + 1))
                .collect(),
        ),
        _ => Value::Object(
            (0..rng.below(4))
                .map(|_| (random_string(rng, 8), random_value(rng, depth + 1)))
                .collect(),
        ),
    }
}

/// Rebuilds a value from the token stream (the reference is serde_json).
fn json_rebuild(rng: &mut TestRng, doc: &[u8]) -> Result<Value, ()> {
    enum Frame {
        Array(Vec<Value>),
        Object(Vec<(String, Value)>, Option<String>),
    }
    let mut tok = Tokenizer::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut result = None;
    let mut cur: Vec<u8> = Vec::new();
    let put = |stack: &mut Vec<Frame>, result: &mut Option<Value>, v: Value| match stack.last_mut()
    {
        None => *result = Some(v),
        Some(Frame::Array(items)) => items.push(v),
        Some(Frame::Object(items, key)) => items.push((key.take().expect("key before value"), v)),
    };
    for piece in pieces(rng, doc) {
        let mut rest = piece;
        let mut guard = 0;
        while !rest.is_empty() {
            guard += 1;
            assert!(guard < 4 * piece.len() + 16, "no progress");
            let fed = rest;
            let (n, token) = tok.feed(fed).map_err(|_| ())?;
            rest = &rest[n..];
            let Some(token) = token else {
                assert!(rest.is_empty());
                break;
            };
            match token {
                Token::ObjectStart => stack.push(Frame::Object(Vec::new(), None)),
                Token::ArrayStart => stack.push(Frame::Array(Vec::new())),
                Token::ObjectEnd | Token::ArrayEnd => {
                    let v = match stack.pop().ok_or(())? {
                        Frame::Array(items) => Value::Array(items),
                        Frame::Object(items, _) => Value::Object(items.into_iter().collect()),
                    };
                    put(&mut stack, &mut result, v);
                }
                Token::Key => match stack.last_mut() {
                    Some(Frame::Object(_, key)) => *key = Some(tok.key().to_owned()),
                    _ => panic!("key outside an object"),
                },
                Token::StrStart => cur.clear(),
                Token::Str { start, end } => cur.extend_from_slice(&fed[start..end]),
                Token::StrChar(p) => cur.extend_from_slice(p.as_bytes()),
                Token::StrEnd => put(
                    &mut stack,
                    &mut result,
                    Value::String(String::from_utf8_lossy(&cur).into_owned()),
                ),
                Token::Num => put(
                    &mut stack,
                    &mut result,
                    serde_json::from_str(tok.number()).map_err(|_| ())?,
                ),
                Token::Bool(b) => put(&mut stack, &mut result, Value::Bool(b)),
                Token::Null => put(&mut stack, &mut result, Value::Null),
            }
        }
    }
    tok.finish().map_err(|_| ())?;
    result.ok_or(())
}

#[test]
fn fuzz_json_tokenizer_against_serde() {
    let mut rng = TestRng(0x5EED_0002);
    for case in 0..iters() {
        let value = Value::Object(
            (0..rng.below(6))
                .map(|_| (random_string(&mut rng, 10), random_value(&mut rng, 0)))
                .collect(),
        );
        let doc = if rng.below(2) == 0 {
            serde_json::to_string(&value).unwrap()
        } else {
            serde_json::to_string_pretty(&value).unwrap()
        };
        let rebuilt = json_rebuild(&mut rng, doc.as_bytes())
            .unwrap_or_else(|_| panic!("case {case}: rejected valid JSON {doc}"));
        assert_eq!(rebuilt, value, "case {case}: {doc}");

        // Damaged documents: when the tokenizer accepts one, serde must agree on the value.
        let mut bad = doc.into_bytes();
        mutate(&mut rng, &mut bad);
        if let Ok(v) = json_rebuild(&mut rng, &bad) {
            // (Lenient points: control characters in strings, lone surrogates, long numbers.)
            if let Ok(reference) = serde_json::from_slice::<Value>(&bad) {
                if !bad.iter().any(|b| *b < 0x20) {
                    assert_eq!(
                        v,
                        reference,
                        "case {case}: {:?}",
                        String::from_utf8_lossy(&bad)
                    );
                }
            }
        }
        let junk = noise(&mut rng, 200);
        let _ = json_rebuild(&mut rng, &junk);
    }
}

const TYPES: [&str; 12] = [
    "response.output_audio.delta",
    "response.audio.delta",
    "response.output_audio_transcript.delta",
    "response.output_audio_transcript.done",
    "conversation.item.input_audio_transcription.completed",
    "input_audio_buffer.speech_started",
    "response.created",
    "response.done",
    "conversation.created",
    "error",
    "ping",
    "some.future.event",
];

/// kind, item_id, response_id, id, code, name, text, truncated
type Row = (
    EventKind,
    String,
    String,
    String,
    String,
    String,
    String,
    bool,
);

#[derive(Debug, Default)]
struct Parsed {
    audio: Vec<u8>,
    bot_text: Vec<u8>,
    events: Vec<Row>,
}

fn parse_events(
    rng: &mut TestRng,
    docs: &[Vec<u8>],
    hold: usize,
    fixed_budget: Option<usize>,
) -> Result<Parsed, ()> {
    let mut hold = vec![0u8; hold];
    let mut p = EventParser::new(&mut hold);
    let mut out = Parsed::default();
    for doc in docs {
        let mut failed = false;
        'doc: for piece in pieces(rng, doc) {
            let mut rest = piece;
            let mut guard = 0;
            loop {
                guard += 1;
                assert!(guard < 8 * piece.len() + 4096, "no progress");
                let budget = fixed_budget.unwrap_or_else(|| rng.below(40));
                let (n, item) = match p.feed(rest, budget) {
                    Ok(v) => v,
                    Err(_) => {
                        failed = true;
                        break 'doc;
                    }
                };
                rest = &rest[n..];
                match item {
                    Item::None => {
                        assert!(rest.is_empty());
                        break;
                    }
                    Item::Blocked => assert!(
                        budget == 0 && p.wants_audio(),
                        "blocked with budget {budget}"
                    ),
                    Item::Audio(a) => {
                        assert!(!a.is_empty() && a.len() <= budget);
                        out.audio.extend_from_slice(a);
                    }
                    Item::BotText(t) => {
                        assert!(!t.is_empty() && t.len() <= grokvoice::realtime::TEXT_PIECE_MAX);
                        out.bot_text.extend_from_slice(t);
                    }
                    Item::Event(e) => out.events.push((
                        e.kind,
                        e.item_id.into(),
                        e.response_id.into(),
                        e.id.into(),
                        e.code.into(),
                        e.name.into(),
                        e.text.into(),
                        e.text_truncated,
                    )),
                }
            }
        }
        // Drain what needs no more input, then end the message.
        let mut guard = 0;
        while !failed && p.has_pending() {
            guard += 1;
            assert!(guard < 100_000, "no progress at the end of a message");
            match p.feed(&[], 64) {
                Ok((_, Item::Audio(a))) => out.audio.extend_from_slice(a),
                Ok((_, Item::BotText(t))) => out.bot_text.extend_from_slice(t),
                Ok((_, Item::Event(e))) => out.events.push((
                    e.kind,
                    e.item_id.into(),
                    e.response_id.into(),
                    e.id.into(),
                    e.code.into(),
                    e.name.into(),
                    e.text.into(),
                    e.text_truncated,
                )),
                Ok((_, Item::None)) => break,
                Ok((_, Item::Blocked)) => unreachable!("budget was given"),
                Err(_) => failed = true,
            }
        }
        if failed {
            p.reset();
            return Err(());
        }
        if p.end_of_message().is_err() {
            return Err(());
        }
    }
    Ok(out)
}

#[test]
fn fuzz_realtime_events_against_serde() {
    let mut rng = TestRng(0x5EED_0003);
    let b64: Vec<char> = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .chars()
        .collect();
    for case in 0..iters() {
        let ty = TYPES[rng.below(TYPES.len())];
        let kind = EventKind::of(ty);
        let mut fields: Vec<(String, Value)> = Vec::new();
        let item_id = format!("item_{}", rng.below(100_000));
        let response_id = format!("resp_{}", rng.below(100_000));
        let mut want_audio = String::new();
        let mut want_text = String::new();
        let mut want_code = String::new();
        let mut want_id = String::new();
        let mut want_response = String::new();
        let mut want_item = String::new();
        match kind {
            EventKind::AudioDelta => {
                let n = [0, 4, 40, 400, 6000][rng.below(5)];
                want_audio = (0..n).map(|_| b64[rng.below(64)]).collect();
                fields.push(("delta".into(), json!(want_audio)));
                fields.push(("item_id".into(), json!(item_id)));
                fields.push(("response_id".into(), json!(response_id)));
                want_item = item_id.clone();
                want_response = response_id.clone();
            }
            EventKind::TranscriptDelta => {
                // Captions have a space early on (that is what tells them from base64 when the
                // type comes last).
                let max = [3, 30, 300][rng.below(3)];
                want_text = format!("Hi {}", random_string(&mut rng, max));
                fields.push(("delta".into(), json!(want_text)));
                fields.push(("item_id".into(), json!(item_id)));
                want_item = item_id.clone();
            }
            EventKind::TranscriptDone | EventKind::UserTranscript => {
                want_text = random_string(&mut rng, 200);
                fields.push((
                    if rng.below(2) == 0 {
                        "transcript"
                    } else {
                        "text"
                    }
                    .into(),
                    json!(want_text),
                ));
                fields.push(("item_id".into(), json!(item_id)));
                want_item = item_id.clone();
            }
            EventKind::ResponseCreated | EventKind::ResponseDone => {
                want_code = ["in_progress", "completed", "cancelled"][rng.below(3)].to_owned();
                fields.push(("response".into(), json!({"id": response_id, "status": want_code, "output": [{"id": "x", "status": "y"}]})));
                want_response = response_id.clone();
            }
            EventKind::ConversationCreated => {
                want_id = format!("conv_{}", rng.below(1000));
                fields.push((
                    "conversation".into(),
                    json!({"id": want_id, "object": "realtime.conversation"}),
                ));
            }
            EventKind::Error => {
                want_code = "rate_limited".into();
                want_text = random_string(&mut rng, 60);
                fields.push(("error".into(), json!({"code": want_code, "message": want_text, "type": "bot_call_error", "param": null})));
            }
            EventKind::SpeechStarted => {
                fields.push(("item_id".into(), json!(item_id)));
                fields.push(("audio_start_ms".into(), json!(rng.below(100_000))));
                want_item = item_id.clone();
            }
            _ => {}
        }
        fields.push(("type".into(), json!(ty)));
        // Unknown extras, also nested ones that reuse interesting key names.
        for _ in 0..rng.below(3) {
            fields.push((
                format!("x_{}", random_string(&mut rng, 6).replace(['"', '\\'], "")),
                random_value(&mut rng, 1),
            ));
        }
        if rng.below(3) == 0 {
            fields.push(("usage".into(), json!({"type": "inner", "delta": "inner", "nested": [{"item_id": "no", "transcript": "no"}]})));
        }
        // Any key order; serde_json::Value would sort, so write the object by hand.
        for i in (1..fields.len()).rev() {
            fields.swap(i, rng.below(i + 1));
        }
        let type_first = fields.iter().position(|(k, _)| k == "type").unwrap()
            < fields
                .iter()
                .position(|(k, _)| k == "delta")
                .unwrap_or(usize::MAX);
        let body: Vec<String> = fields
            .iter()
            .map(|(k, v)| format!("{}:{}", Value::String(k.clone()), v))
            .collect();
        let doc = format!(
            "{{{}}}",
            body.join(if rng.below(2) == 0 { "," } else { " ,\n " })
        );
        assert!(serde_json::from_str::<Value>(&doc).is_ok());

        let hold = [16, 64, 256, 1024][rng.below(4)];
        let parsed = parse_events(
            &mut rng,
            &[doc.clone().into_bytes(), br#"{"type":"ping"}"#.to_vec()],
            hold,
            None,
        )
        .unwrap_or_else(|_| panic!("case {case}: rejected {doc}"));
        assert_eq!(parsed.events.len(), 2, "case {case}: {doc}");
        assert_eq!(
            parsed.events[1].0,
            EventKind::Ping,
            "the parser is clean for the next message"
        );
        let e = &parsed.events[0];
        assert_eq!(e.0, kind, "case {case}: {doc}");
        assert_eq!(
            (&e.1, &e.2, &e.3, &e.4),
            (&want_item, &want_response, &want_id, &want_code),
            "case {case}: {doc}"
        );
        match kind {
            EventKind::AudioDelta => {
                assert_eq!(
                    String::from_utf8(parsed.audio).unwrap(),
                    want_audio,
                    "case {case} (hold {hold}, type first {type_first})"
                );
                assert!(parsed.bot_text.is_empty());
            }
            EventKind::TranscriptDelta => {
                assert!(
                    parsed.audio.is_empty(),
                    "case {case}: caption taken for audio: {doc}"
                );
                let got = String::from_utf8_lossy(&parsed.bot_text).into_owned();
                if type_first || want_text.len() <= hold - 4 {
                    assert_eq!(got, want_text, "case {case} (hold {hold})");
                } else {
                    // Came before its type and does not fit the hold buffer: cut, not lost.
                    assert!(
                        parsed.bot_text.len() >= hold - 4
                            && want_text.as_bytes().starts_with(&parsed.bot_text),
                        "case {case} (hold {hold}): {got:?}"
                    );
                }
            }
            EventKind::TranscriptDone | EventKind::UserTranscript | EventKind::Error => {
                if want_text.len() <= hold {
                    assert_eq!(e.6, want_text, "case {case} (hold {hold}): {doc}");
                    assert!(!e.7);
                } else {
                    assert!(
                        e.7 && want_text.starts_with(&e.6) && e.6.len() + 4 >= hold,
                        "case {case} (hold {hold})"
                    );
                }
            }
            _ => assert!(
                parsed.audio.is_empty() && parsed.bot_text.is_empty(),
                "case {case}: {doc}"
            ),
        }

        // Damaged events and noise.
        let mut bad = doc.into_bytes();
        mutate(&mut rng, &mut bad);
        let budget = 1 + rng.below(100);
        let _ = parse_events(&mut rng, &[bad], hold, Some(budget));
        let junk = noise(&mut rng, 300);
        let _ = parse_events(&mut rng, &[junk], hold, Some(8));
    }
}

// -------------------------------------------------------------------------------------------
// HTTP/1.1 bodies and protobuf
// -------------------------------------------------------------------------------------------

#[test]
fn fuzz_chunked_bodies_and_protobuf() {
    let mut rng = TestRng(0x5EED_0006);
    let head = ResponseHead {
        status: 200,
        content_length: None,
        chunked: true,
        close: false,
        content_type: ContentType::Proto,
        encoded: false,
    };
    for case in 0..iters() {
        // A chunked body with a known payload.
        let payload = noise(&mut rng, 3000);
        let mut wire = Vec::new();
        let mut rest = &payload[..];
        while !rest.is_empty() {
            let n = 1 + rng.below(rest.len().min(700));
            wire.extend_from_slice(
                format!("{n:x}{}\r\n", if rng.below(4) == 0 { ";ext=1" } else { "" }).as_bytes(),
            );
            wire.extend_from_slice(&rest[..n]);
            wire.extend_from_slice(b"\r\n");
            rest = &rest[n..];
        }
        wire.extend_from_slice(if rng.below(2) == 0 {
            b"0\r\n\r\n"
        } else {
            b"0\r\nx-trailer: 1\r\n\r\n"
        });
        let run = |rng: &mut TestRng, wire: &[u8]| -> Result<(Vec<u8>, bool), ()> {
            let mut reader = BodyReader::new(&head);
            let mut got = Vec::new();
            let mut out = vec![0u8; 1 + rng.below(500)];
            for piece in pieces(rng, wire) {
                let mut rest = piece;
                let mut guard = 0;
                while !rest.is_empty() && !reader.is_done() {
                    guard += 1;
                    assert!(guard < 4 * piece.len() + 16, "no progress");
                    let (used, wrote) = reader.step(rest, &mut out).map_err(|_| ())?;
                    assert!(used > 0 || wrote > 0);
                    got.extend_from_slice(&out[..wrote]);
                    rest = &rest[used..];
                }
            }
            Ok((got, reader.is_done()))
        };
        assert_eq!(
            run(&mut rng, &wire),
            Ok((payload.clone(), true)),
            "case {case}"
        );
        let mut bad = wire.clone();
        mutate(&mut rng, &mut bad);
        let _ = run(&mut rng, &bad);

        // Protobuf noise: progress and no panic; lengths never exceed the input.
        let junk = noise(&mut rng, 200);
        let mut walker = PbWalker::new();
        let mut total = 0;
        'pb: for piece in pieces(&mut rng, &junk) {
            let mut rest = piece;
            let mut guard = 0;
            loop {
                guard += 1;
                assert!(guard < 4 * piece.len() + 16, "no progress");
                match walker.feed(rest) {
                    Ok((n, item)) => {
                        rest = &rest[n..];
                        match item {
                            PbItem::NeedMore => break,
                            PbItem::Bytes { data, .. } => total += data.len(),
                            _ => {}
                        }
                    }
                    Err(_) => break 'pb,
                }
            }
        }
        assert!(total <= junk.len());
    }
}
